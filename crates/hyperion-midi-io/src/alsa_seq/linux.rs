//! The ALSA sequencer backend proper (Linux only); the design is in the parent module's docs.
//!
//! Threads: every input connection, every virtual port that receives, and the hot-plug watcher
//! has one reader thread (`hyperion-alsa-in`, `hyperion-alsa-virtual`, `hyperion-alsa-hotplug`)
//! that polls its client's descriptors with a short timeout and stops when its owner is
//! dropped. Output connections have no thread: `send` runs on the caller's thread and future
//! messages wait in the kernel's queue.

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use alsa::seq::{
    Addr, ClientIter, EvCtrl, EvNote, EvQueueControl, Event, EventType, PortCap, PortInfo,
    PortIter, PortSubscribe, PortType, Seq,
};
use alsa::{Direction, PollDescriptors};
use hyperion_midi::ump::Sysex7Reassembler;

use super::{
    CLIENT_NAME, QueueClock, SYSEX_CHUNK, SeqMessage, SysexAssembler, SysexPush, duration_ns,
    errno_error, format_port_id, listed_directions, match_port_id, parse_port_id, seq_name,
    ump_to_midi1,
};
use crate::host_clock::HostClock;
use crate::port_poller::diff_ports;
use crate::{
    MidiBackend, MidiBackendKind, MidiData, MidiDirection, MidiHotplug, MidiInputConnection,
    MidiInputHandler, MidiIoError, MidiOutputConnection, MidiPortId, MidiPortInfo, TimestampedMidi,
};

const EAGAIN: i32 = 11;
const ENOSPC: i32 = 28;
const ENOTSUP: i32 = 95;

/// Longest wait of a reader thread before it checks whether it should stop.
const POLL_MS: i32 = 50;

/// Most events a reader handles before it polls again.
const EVENTS_PER_WAKE: usize = 1024;

fn alsa_error(e: &alsa::Error, what: &str, port: Option<&str>) -> MidiIoError {
    errno_error(e.errno(), &format!("{what}: {e}"), port)
}

fn c_name(name: &str) -> CString {
    CString::new(name.replace('\0', "")).unwrap_or_default()
}

fn lock(seq: &Mutex<Seq>) -> Result<MutexGuard<'_, Seq>, MidiIoError> {
    seq.lock().map_err(|_| MidiIoError::Backend {
        code: 0,
        message: "ALSA sequencer client lock poisoned".into(),
    })
}

/// Whether the ALSA sequencer can be opened (the kernel module is loaded and `/dev/snd/seq`
/// exists).
#[must_use]
pub fn is_available() -> bool {
    std::path::Path::new("/dev/snd/seq").exists() && Seq::open(None, None, true).is_ok()
}

/// Opens a sequencer client (duplex) named `name`.
fn open_client(name: &str, nonblock: bool) -> Result<Seq, MidiIoError> {
    let seq = Seq::open(None, None, nonblock)
        .map_err(|e| alsa_error(&e, "cannot open the ALSA sequencer", None))?;
    seq.set_client_name(&c_name(&seq_name(name, CLIENT_NAME)))
        .map_err(|e| alsa_error(&e, "snd_seq_set_client_name", None))?;
    Ok(seq)
}

fn client_id(seq: &Seq) -> Result<i32, MidiIoError> {
    seq.client_id()
        .map_err(|e| alsa_error(&e, "snd_seq_client_id", None))
}

/// Allocates a queue and starts it; its real time runs from now.
fn start_queue(seq: &Seq) -> Result<i32, MidiIoError> {
    let queue = seq
        .alloc_queue()
        .map_err(|e| alsa_error(&e, "snd_seq_alloc_queue", None))?;
    seq.control_queue(queue, EventType::Start, 0, None)
        .map_err(|e| alsa_error(&e, "snd_seq_control_queue", None))?;
    seq.drain_output()
        .map_err(|e| alsa_error(&e, "snd_seq_drain_output", None))?;
    Ok(queue)
}

/// Reads the queue's real time between two host clock readings.
fn anchor(seq: &Seq, queue: i32, clock: &dyn HostClock) -> Option<QueueClock> {
    let before = clock.now_ns();
    let status = seq.get_queue_status(queue).ok()?;
    let after = clock.now_ns();
    Some(QueueClock::from_readings(
        before,
        duration_ns(status.get_real_time()),
        after,
    ))
}

/// Lists the ports of every client except `own_client` (see [`listed_directions`]).
fn list_ports(seq: &Seq, own_client: i32) -> Vec<MidiPortInfo> {
    let mut out = Vec::new();
    for client in ClientIter::new(seq) {
        let number = client.get_client();
        let client_name = client.get_name().unwrap_or("").to_owned();
        for port in PortIter::new(seq, number) {
            let (input, output) =
                listed_directions(number, own_client, port.get_capability().bits());
            if !input && !output {
                continue;
            }
            let id = MidiPortId(format_port_id(number, port.get_port(), &client_name));
            let name = port
                .get_name()
                .map_or_else(|_| client_name.clone(), str::to_owned);
            let is_virtual = !port.get_type().contains(PortType::HARDWARE);
            for (listed, direction) in [
                (input, MidiDirection::Input),
                (output, MidiDirection::Output),
            ] {
                if listed {
                    out.push(MidiPortInfo {
                        id: id.clone(),
                        name: name.clone(),
                        direction,
                        backend: MidiBackendKind::AlsaSeq,
                        manufacturer: None,
                        supports_midi2: false,
                        is_virtual,
                    });
                }
            }
        }
    }
    out
}

/// Finds the port `id` refers to (see [`match_port_id`]) and its address.
fn find_port(
    seq: &Seq,
    own_client: i32,
    direction: MidiDirection,
    id: &MidiPortId,
) -> Result<(Addr, MidiPortInfo), MidiIoError> {
    let mut ports: Vec<MidiPortInfo> = list_ports(seq, own_client)
        .into_iter()
        .filter(|p| p.direction == direction)
        .collect();
    let ids: Vec<&str> = ports.iter().map(|p| p.id.0.as_str()).collect();
    let not_found = || MidiIoError::PortNotFound(id.0.clone());
    let index = match_port_id(&id.0, &ids).ok_or_else(not_found)?;
    let info = ports.swap_remove(index);
    let parsed = parse_port_id(&info.id.0).ok_or_else(not_found)?;
    Ok((
        Addr {
            client: parsed.client,
            port: parsed.port,
        },
        info,
    ))
}

fn subscribe(
    seq: &Seq,
    sender: Addr,
    dest: Addr,
    stamp_queue: Option<i32>,
    port: &str,
) -> Result<(), MidiIoError> {
    let subs =
        PortSubscribe::empty().map_err(|e| alsa_error(&e, "snd_seq_port_subscribe", None))?;
    subs.set_sender(sender);
    subs.set_dest(dest);
    if let Some(queue) = stamp_queue {
        subs.set_queue(queue);
        subs.set_time_update(true);
        subs.set_time_real(true);
    }
    seq.subscribe_port(&subs)
        .map_err(|e| alsa_error(&e, "snd_seq_subscribe_port", Some(port)))
}

// ---------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------

fn message_of(event: &Event<'_>) -> Option<SeqMessage> {
    let note = || event.get_data::<EvNote>();
    let ctrl = || event.get_data::<EvCtrl>();
    Some(match event.get_type() {
        EventType::Noteon | EventType::Note => {
            let n = note()?;
            SeqMessage::NoteOn {
                channel: n.channel,
                note: n.note,
                velocity: n.velocity,
            }
        }
        EventType::Noteoff => {
            let n = note()?;
            SeqMessage::NoteOff {
                channel: n.channel,
                note: n.note,
                velocity: n.velocity,
            }
        }
        EventType::Keypress => {
            let n = note()?;
            SeqMessage::KeyPressure {
                channel: n.channel,
                note: n.note,
                pressure: n.velocity,
            }
        }
        EventType::Controller => {
            let c = ctrl()?;
            SeqMessage::Controller {
                channel: c.channel,
                param: c.param,
                value: c.value,
            }
        }
        EventType::Control14 => {
            let c = ctrl()?;
            SeqMessage::Control14 {
                channel: c.channel,
                param: c.param,
                value: c.value,
            }
        }
        EventType::Regparam => {
            let c = ctrl()?;
            SeqMessage::Rpn {
                channel: c.channel,
                param: c.param,
                value: c.value,
            }
        }
        EventType::Nonregparam => {
            let c = ctrl()?;
            SeqMessage::Nrpn {
                channel: c.channel,
                param: c.param,
                value: c.value,
            }
        }
        EventType::Pgmchange => {
            let c = ctrl()?;
            SeqMessage::ProgramChange {
                channel: c.channel,
                program: c.value,
            }
        }
        EventType::Chanpress => {
            let c = ctrl()?;
            SeqMessage::ChannelPressure {
                channel: c.channel,
                value: c.value,
            }
        }
        EventType::Pitchbend => {
            let c = ctrl()?;
            SeqMessage::PitchBend {
                channel: c.channel,
                value: c.value,
            }
        }
        EventType::Songpos => SeqMessage::SongPosition(ctrl()?.value),
        EventType::Songsel => SeqMessage::SongSelect(ctrl()?.value),
        EventType::Qframe => SeqMessage::QuarterFrame(ctrl()?.value),
        EventType::TuneRequest => SeqMessage::TuneRequest,
        EventType::Clock => SeqMessage::Clock,
        EventType::Start => SeqMessage::Start,
        EventType::Continue => SeqMessage::Continue,
        EventType::Stop => SeqMessage::Stop,
        EventType::Sensing => SeqMessage::ActiveSensing,
        EventType::Reset => SeqMessage::Reset,
        _ => return None,
    })
}

fn event_of(message: &SeqMessage) -> Event<'static> {
    let note = |t: EventType, channel: u8, note: u8, velocity: u8| {
        Event::new(
            t,
            &EvNote {
                channel,
                note,
                velocity,
                off_velocity: 0,
                duration: 0,
            },
        )
    };
    let ctrl = |t: EventType, channel: u8, param: u32, value: i32| {
        Event::new(
            t,
            &EvCtrl {
                channel,
                param,
                value,
            },
        )
    };
    let realtime = |t: EventType| {
        Event::new(
            t,
            &EvQueueControl {
                queue: 0,
                value: (),
            },
        )
    };
    match *message {
        SeqMessage::NoteOn {
            channel,
            note: key,
            velocity,
        } => note(EventType::Noteon, channel, key, velocity),
        SeqMessage::NoteOff {
            channel,
            note: key,
            velocity,
        } => note(EventType::Noteoff, channel, key, velocity),
        SeqMessage::KeyPressure {
            channel,
            note: key,
            pressure,
        } => note(EventType::Keypress, channel, key, pressure),
        SeqMessage::Controller {
            channel,
            param,
            value,
        } => ctrl(EventType::Controller, channel, param, value),
        SeqMessage::Control14 {
            channel,
            param,
            value,
        } => ctrl(EventType::Control14, channel, param, value),
        SeqMessage::Rpn {
            channel,
            param,
            value,
        } => ctrl(EventType::Regparam, channel, param, value),
        SeqMessage::Nrpn {
            channel,
            param,
            value,
        } => ctrl(EventType::Nonregparam, channel, param, value),
        SeqMessage::ProgramChange { channel, program } => {
            ctrl(EventType::Pgmchange, channel, 0, program)
        }
        SeqMessage::ChannelPressure { channel, value } => {
            ctrl(EventType::Chanpress, channel, 0, value)
        }
        SeqMessage::PitchBend { channel, value } => ctrl(EventType::Pitchbend, channel, 0, value),
        SeqMessage::SongPosition(value) => ctrl(EventType::Songpos, 0, 0, value),
        SeqMessage::SongSelect(value) => ctrl(EventType::Songsel, 0, 0, value),
        SeqMessage::QuarterFrame(value) => ctrl(EventType::Qframe, 0, 0, value),
        SeqMessage::TuneRequest => Event::new(EventType::TuneRequest, &()),
        SeqMessage::ActiveSensing => Event::new(EventType::Sensing, &()),
        SeqMessage::Reset => Event::new(EventType::Reset, &()),
        SeqMessage::Clock => realtime(EventType::Clock),
        SeqMessage::Start => realtime(EventType::Start),
        SeqMessage::Continue => realtime(EventType::Continue),
        SeqMessage::Stop => realtime(EventType::Stop),
    }
}

// ---------------------------------------------------------------------------------------------
// Reader thread
// ---------------------------------------------------------------------------------------------

/// What a reader thread does with its client's input.
trait SeqSink: Send + 'static {
    /// One event (the client lock is held).
    fn on_event(&mut self, seq: &Seq, event: &Event<'_>);
    /// A read error (overrun, unreadable event).
    fn on_error(&mut self, _error: MidiIoError) {}
    /// After each wake-up, with or without events (the client lock is held).
    fn on_wake(&mut self, _seq: &Seq) {}
}

/// A running reader thread; dropping it stops and joins the thread, which then drops its
/// reference to the client.
#[derive(Debug)]
struct Reader {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            // Dropped by its own handler: the thread cannot wait for itself. It ends after the call.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

/// Reads what is pending. Returns `true` when events may be left (the per-wake limit was hit).
fn read_pending(seq: &Seq, sink: &mut impl SeqSink) -> bool {
    let mut input = seq.input();
    for _ in 0..EVENTS_PER_WAKE {
        match input.event_input() {
            Ok(event) => sink.on_event(seq, &event),
            Err(e) if e.errno() == EAGAIN => return false,
            Err(e) if e.errno() == ENOSPC => sink.on_error(MidiIoError::Backend {
                code: -i64::from(ENOSPC),
                message: "ALSA sequencer input overrun: events were lost".into(),
            }),
            // An event type the crate does not know (it was consumed); skip it.
            Err(e) if e.errno() == ENOTSUP => {}
            Err(e) => {
                sink.on_error(alsa_error(&e, "snd_seq_event_input", None));
                return false;
            }
        }
    }
    true
}

/// Starts a reader thread for `seq` (opened non-blocking).
fn spawn_reader(
    name: &str,
    seq: Arc<Mutex<Seq>>,
    mut sink: impl SeqSink,
) -> Result<Reader, MidiIoError> {
    let mut fds = {
        let guard = lock(&seq)?;
        (&*guard, Some(Direction::Capture))
            .get()
            .map_err(|e| alsa_error(&e, "snd_seq_poll_descriptors", None))?
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                let more = {
                    let Ok(guard) = seq.lock() else { return };
                    let more = read_pending(&guard, &mut sink);
                    sink.on_wake(&guard);
                    more
                };
                if !more {
                    for fd in &mut fds {
                        fd.revents = 0;
                    }
                    let _ = alsa::poll::poll(&mut fds, POLL_MS);
                }
            }
        })
        .map_err(|e| MidiIoError::Backend {
            code: i64::from(e.raw_os_error().unwrap_or(0)),
            message: format!("cannot start the {name} thread"),
        })?;
    Ok(Reader {
        stop,
        thread: Some(thread),
    })
}

/// Delivers MIDI input to a handler.
struct InputSink {
    handler: Box<dyn MidiInputHandler>,
    clock: Arc<dyn HostClock>,
    queue: i32,
    queue_clock: Option<QueueClock>,
    sysex: SysexAssembler,
}

impl SeqSink for InputSink {
    fn on_event(&mut self, _seq: &Seq, event: &Event<'_>) {
        let now = self.clock.now_ns();
        let stamp = event
            .get_time()
            .filter(|_| event.get_queue() == self.queue && !event.get_relative());
        let host_time_ns = match (stamp, self.queue_clock) {
            (Some(stamp), Some(clock)) => clock.input_time(duration_ns(stamp), now),
            _ => now,
        };
        if event.get_type() == EventType::Sysex {
            let Some(piece) = event.get_ext() else { return };
            match self.sysex.push(piece) {
                SysexPush::Complete(message) => self.handler.on_message(TimestampedMidi {
                    host_time_ns,
                    data: MidiData::Midi1(message),
                }),
                SysexPush::Invalid => self.handler.on_error(MidiIoError::InvalidMessage),
                SysexPush::Pending => {}
            }
        } else if let Some(message) = message_of(event) {
            message.to_midi1(&mut |bytes| {
                self.handler.on_message(TimestampedMidi {
                    host_time_ns,
                    data: MidiData::Midi1(bytes),
                });
            });
        }
    }

    fn on_error(&mut self, error: MidiIoError) {
        self.handler.on_error(error);
    }

    fn on_wake(&mut self, seq: &Seq) {
        if self
            .queue_clock
            .is_none_or(|c| c.is_stale(self.clock.now_ns()))
        {
            self.queue_clock = anchor(seq, self.queue, &*self.clock).or(self.queue_clock);
        }
    }
}

/// Reports port changes announced by the System client.
struct HotplugSink {
    handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    own_client: i32,
    known: Vec<MidiPortInfo>,
    changed: bool,
}

impl SeqSink for HotplugSink {
    fn on_event(&mut self, _seq: &Seq, event: &Event<'_>) {
        if matches!(
            event.get_type(),
            EventType::PortStart
                | EventType::PortExit
                | EventType::PortChange
                | EventType::ClientStart
                | EventType::ClientExit
                | EventType::ClientChange
        ) {
            self.changed = true;
        }
    }

    fn on_wake(&mut self, seq: &Seq) {
        if std::mem::take(&mut self.changed) {
            let now = list_ports(seq, self.own_client);
            diff_ports(&self.known, &now, &mut |e| (self.handler)(e));
            self.known = now;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Sending
// ---------------------------------------------------------------------------------------------

/// Sends from one of our ports to its subscribers, direct or through the client's queue.
struct SendState {
    port: i32,
    queue: i32,
    clock: Arc<dyn HostClock>,
    queue_clock: Option<QueueClock>,
    ump_sysex: Sysex7Reassembler,
}

impl SendState {
    fn new(seq: &Seq, port: i32, queue: i32, clock: Arc<dyn HostClock>) -> Self {
        Self {
            port,
            queue,
            queue_clock: anchor(seq, queue, &*clock),
            clock,
            ump_sysex: Sysex7Reassembler::new(64 * 1024),
        }
    }

    fn send(
        &mut self,
        seq: &Seq,
        data: MidiData<'_>,
        at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        let now = self.clock.now_ns();
        if self.queue_clock.is_none_or(|c| c.is_stale(now)) {
            self.queue_clock = anchor(seq, self.queue, &*self.clock).or(self.queue_clock);
        }
        // Without a queue reading a future message goes out now: late rather than lost.
        let when = self
            .queue_clock
            .and_then(|c| c.schedule(at_host_time_ns, now));
        let (port, queue) = (self.port, self.queue);
        let mut result = Ok(());
        let mut send_one = |bytes: &[u8]| {
            if let Err(e) = output_message(seq, port, queue, bytes, when) {
                result = Err(e);
            }
        };
        match data {
            MidiData::Midi1(bytes) => send_one(bytes),
            MidiData::Ump(words) => ump_to_midi1(words, &mut self.ump_sysex, &mut send_one),
        }
        seq.drain_output()
            .map_err(|e| alsa_error(&e, "snd_seq_drain_output", None))?;
        result
    }
}

fn output_message(
    seq: &Seq,
    port: i32,
    queue: i32,
    bytes: &[u8],
    when: Option<u64>,
) -> Result<(), MidiIoError> {
    if bytes.first() == Some(&0xF0) {
        for piece in bytes.chunks(SYSEX_CHUNK) {
            let mut event = Event::new_ext(EventType::Sysex, piece);
            output_event(seq, port, queue, &mut event, when)?;
        }
        return Ok(());
    }
    let message = SeqMessage::from_midi1(bytes).ok_or(MidiIoError::InvalidMessage)?;
    output_event(seq, port, queue, &mut event_of(&message), when)
}

fn output_event(
    seq: &Seq,
    port: i32,
    queue: i32,
    event: &mut Event<'_>,
    when: Option<u64>,
) -> Result<(), MidiIoError> {
    event.set_source(port);
    event.set_subs();
    match when {
        Some(queue_ns) => event.schedule_real(queue, false, Duration::from_nanos(queue_ns)),
        None => event.set_direct(),
    }
    seq.event_output(event)
        .map(|_| ())
        .map_err(|e| alsa_error(&e, "snd_seq_event_output", None))
}

// ---------------------------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------------------------

struct AlsaInput {
    info: MidiPortInfo,
    _reader: Reader,
}

impl MidiInputConnection for AlsaInput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }
}

/// An output connection. Dropping it closes its client; messages still waiting in its queue
/// are discarded.
struct AlsaOutput {
    info: MidiPortInfo,
    state: SendState,
    seq: Seq,
}

impl MidiOutputConnection for AlsaOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    fn send(
        &mut self,
        data: MidiData<'_>,
        at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        self.state.send(&self.seq, data, at_host_time_ns)
    }
}

/// The capabilities of a private connection port: subscribed only by its own client, so not
/// exported and not listed.
fn private_caps(readable: bool) -> PortCap {
    let caps = if readable {
        PortCap::READ | PortCap::SUBS_READ
    } else {
        PortCap::WRITE | PortCap::SUBS_WRITE
    };
    caps | PortCap::NO_EXPORT
}

// ---------------------------------------------------------------------------------------------
// Virtual ports
// ---------------------------------------------------------------------------------------------

pub use crate::virtual_port_config::VirtualPortConfig;

/// The client and port name of `config`: trimmed and cut to the ALSA limit; `"HyperION"` when
/// empty.
#[must_use]
pub fn port_name(config: &VirtualPortConfig) -> String {
    seq_name(&config.name, CLIENT_NAME)
}

/// An open virtual port. Sends like an output port to whoever subscribed to it; what other
/// applications send to it arrives at the handler given to
/// [`AlsaSeqBackend::create_virtual_port`]. Dropping it removes the port and its client.
pub struct VirtualPort {
    // Declared first: the reader thread stops before the client closes.
    reader: Option<Reader>,
    info: MidiPortInfo,
    client: MidiPortId,
    sends: bool,
    state: SendState,
    seq: Arc<Mutex<Seq>>,
}

impl std::fmt::Debug for VirtualPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualPort")
            .field("info", &self.info)
            .field("client", &self.client)
            .field("receives", &self.reader.is_some())
            .finish_non_exhaustive()
    }
}

impl VirtualPort {
    /// Id of the port as other applications (and [`AlsaSeqBackend::open_input`] /
    /// [`AlsaSeqBackend::open_output`]) see it.
    #[must_use]
    pub fn client_port_id(&self) -> &MidiPortId {
        &self.client
    }
}

impl MidiOutputConnection for VirtualPort {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    fn send(
        &mut self,
        data: MidiData<'_>,
        at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        if !self.sends {
            return Err(MidiIoError::Unsupported);
        }
        let seq = lock(&self.seq)?;
        self.state.send(&seq, data, at_host_time_ns)
    }
}

// ---------------------------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------------------------

/// The ALSA sequencer backend.
pub struct AlsaSeqBackend {
    /// The client used for listing ports ("HyperION", no ports of its own).
    seq: Mutex<Seq>,
    own_client: i32,
    clock: Arc<dyn HostClock>,
    hotplug: Mutex<Option<Reader>>,
}

impl std::fmt::Debug for AlsaSeqBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlsaSeqBackend")
            .field("client", &self.own_client)
            .finish_non_exhaustive()
    }
}

impl AlsaSeqBackend {
    /// Opens the listing client. Inputs without a queue stamp are timestamped with `clock`,
    /// and queue stamps are converted to it.
    ///
    /// # Errors
    /// [`MidiIoError::Backend`] when the sequencer cannot be opened (no `/dev/snd/seq`).
    pub fn new(clock: Arc<dyn HostClock>) -> Result<Self, MidiIoError> {
        let seq = open_client(CLIENT_NAME, false)?;
        let own_client = client_id(&seq)?;
        Ok(Self {
            seq: Mutex::new(seq),
            own_client,
            clock,
            hotplug: Mutex::new(None),
        })
    }

    fn find(
        &self,
        direction: MidiDirection,
        id: &MidiPortId,
    ) -> Result<(Addr, MidiPortInfo), MidiIoError> {
        let seq = lock(&self.seq)?;
        find_port(&seq, self.own_client, direction, id)
    }

    /// Creates a port other applications can subscribe to. Control thread.
    ///
    /// # Errors
    /// [`MidiIoError::Unsupported`] when the configuration offers neither direction;
    /// [`MidiIoError::Backend`] when the sequencer refuses the client, port or queue.
    pub fn create_virtual_port(
        &self,
        config: &VirtualPortConfig,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<VirtualPort, MidiIoError> {
        if !config.inputs && !config.outputs {
            return Err(MidiIoError::Unsupported);
        }
        let name = port_name(config);
        let seq = open_client(&name, true)?;
        let queue = start_queue(&seq)?;
        let mut caps = PortCap::empty();
        if config.outputs {
            caps |= PortCap::READ | PortCap::SUBS_READ;
        }
        if config.inputs {
            caps |= PortCap::WRITE | PortCap::SUBS_WRITE;
        }
        let mut info = PortInfo::empty().map_err(|e| alsa_error(&e, "snd_seq_port_info", None))?;
        info.set_name(&c_name(&name));
        info.set_capability(caps);
        info.set_type(PortType::MIDI_GENERIC | PortType::SOFTWARE | PortType::APPLICATION);
        info.set_midi_channels(16);
        // Events other applications send are stamped with our queue's real time.
        info.set_timestamping(true);
        info.set_timestamp_real(true);
        info.set_timestamp_queue(queue);
        seq.create_port(&info)
            .map_err(|e| alsa_error(&e, "snd_seq_create_port", None))?;
        let port = info.get_port();
        let client = client_id(&seq)?;
        let id = MidiPortId(format_port_id(client, port, &name));
        let state = SendState::new(&seq, port, queue, self.clock.clone());
        let queue_clock = state.queue_clock;
        let seq = Arc::new(Mutex::new(seq));
        let reader = if config.inputs {
            Some(spawn_reader(
                "hyperion-alsa-virtual",
                seq.clone(),
                InputSink {
                    handler,
                    clock: self.clock.clone(),
                    queue,
                    queue_clock,
                    sysex: SysexAssembler::default(),
                },
            )?)
        } else {
            None
        };
        Ok(VirtualPort {
            reader,
            info: MidiPortInfo {
                id: id.clone(),
                name,
                direction: MidiDirection::Output,
                backend: MidiBackendKind::AlsaSeq,
                manufacturer: Some(CLIENT_NAME.into()),
                supports_midi2: false,
                is_virtual: true,
            },
            client: id,
            sends: config.outputs,
            state,
            seq,
        })
    }
}

impl MidiBackend for AlsaSeqBackend {
    fn kind(&self) -> MidiBackendKind {
        MidiBackendKind::AlsaSeq
    }

    fn ports(&self) -> Result<Vec<MidiPortInfo>, MidiIoError> {
        let seq = lock(&self.seq)?;
        Ok(list_ports(&seq, self.own_client))
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<Box<dyn MidiInputConnection>, MidiIoError> {
        let (source, info) = self.find(MidiDirection::Input, port)?;
        let seq = open_client(CLIENT_NAME, true)?;
        let own = seq
            .create_simple_port(
                &c_name("HyperION in"),
                private_caps(false),
                PortType::MIDI_GENERIC | PortType::APPLICATION,
            )
            .map_err(|e| alsa_error(&e, "snd_seq_create_simple_port", None))?;
        let queue = start_queue(&seq)?;
        let dest = Addr {
            client: client_id(&seq)?,
            port: own,
        };
        subscribe(&seq, source, dest, Some(queue), &info.id.0)?;
        let queue_clock = anchor(&seq, queue, &*self.clock);
        let reader = spawn_reader(
            "hyperion-alsa-in",
            Arc::new(Mutex::new(seq)),
            InputSink {
                handler,
                clock: self.clock.clone(),
                queue,
                queue_clock,
                sysex: SysexAssembler::default(),
            },
        )?;
        Ok(Box::new(AlsaInput {
            info,
            _reader: reader,
        }))
    }

    fn open_output(&self, port: &MidiPortId) -> Result<Box<dyn MidiOutputConnection>, MidiIoError> {
        let (dest, info) = self.find(MidiDirection::Output, port)?;
        let seq = open_client(CLIENT_NAME, false)?;
        let own = seq
            .create_simple_port(
                &c_name("HyperION out"),
                private_caps(true),
                PortType::MIDI_GENERIC | PortType::APPLICATION,
            )
            .map_err(|e| alsa_error(&e, "snd_seq_create_simple_port", None))?;
        let sender = Addr {
            client: client_id(&seq)?,
            port: own,
        };
        subscribe(&seq, sender, dest, None, &info.id.0)?;
        let queue = start_queue(&seq)?;
        let state = SendState::new(&seq, own, queue, self.clock.clone());
        Ok(Box::new(AlsaOutput { info, state, seq }))
    }

    fn set_hotplug_handler(
        &self,
        handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    ) -> Result<(), MidiIoError> {
        let seq = open_client(CLIENT_NAME, true)?;
        let own_client = client_id(&seq)?;
        let port = seq
            .create_simple_port(
                &c_name("HyperION hot-plug"),
                private_caps(false),
                PortType::APPLICATION,
            )
            .map_err(|e| alsa_error(&e, "snd_seq_create_simple_port", None))?;
        subscribe(
            &seq,
            Addr::system_announce(),
            Addr {
                client: own_client,
                port,
            },
            None,
            "0:1 System announce",
        )?;
        let known = list_ports(&seq, own_client);
        let reader = spawn_reader(
            "hyperion-alsa-hotplug",
            Arc::new(Mutex::new(seq)),
            HotplugSink {
                handler,
                own_client,
                known,
                changed: false,
            },
        )?;
        // The previous watcher (if any) is stopped outside the lock.
        let previous = lock_hotplug(&self.hotplug)?.replace(reader);
        drop(previous);
        Ok(())
    }
}

fn lock_hotplug(
    slot: &Mutex<Option<Reader>>,
) -> Result<MutexGuard<'_, Option<Reader>>, MidiIoError> {
    slot.lock().map_err(|_| MidiIoError::Backend {
        code: 0,
        message: "hot-plug slot lock poisoned".into(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::print_stderr,
        reason = "test helpers; the skip notice goes to the test log"
    )]

    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Instant;

    use super::*;
    use crate::host_clock::SystemClock;

    fn backend() -> Option<AlsaSeqBackend> {
        if !is_available() {
            eprintln!("skipped: no ALSA sequencer (/dev/snd/seq)");
            return None;
        }
        Some(AlsaSeqBackend::new(Arc::new(SystemClock)).expect("sequencer opens"))
    }

    /// A received message: host timestamp and bytes.
    type Got = (u64, Vec<u8>);

    struct ToChannel(Mutex<Sender<Got>>);

    impl MidiInputHandler for ToChannel {
        fn on_message(&mut self, message: TimestampedMidi<'_>) {
            if let MidiData::Midi1(bytes) = message.data
                && let Ok(tx) = self.0.lock()
            {
                let _ = tx.send((message.host_time_ns, bytes.to_vec()));
            }
        }
    }

    fn channel_handler() -> (Box<dyn MidiInputHandler>, Receiver<Got>) {
        let (tx, rx) = channel();
        (Box::new(ToChannel(Mutex::new(tx))), rx)
    }

    fn config(name: &str, inputs: bool, outputs: bool) -> VirtualPortConfig {
        VirtualPortConfig {
            name: name.into(),
            product_instance_id: "test".into(),
            inputs,
            outputs,
        }
    }

    fn recv(rx: &Receiver<Got>) -> Got {
        rx.recv_timeout(Duration::from_secs(2))
            .expect("message arrives")
    }

    #[test]
    fn listing_skips_our_own_and_system_ports() {
        let Some(backend) = backend() else { return };
        let ports = backend.ports().expect("ports");
        for p in &ports {
            let parsed = parse_port_id(&p.id.0).expect("ids parse");
            assert_ne!(parsed.client, 0, "{p:?}");
            assert_ne!(parsed.client, backend.own_client, "{p:?}");
            assert_eq!(p.backend, MidiBackendKind::AlsaSeq);
        }
    }

    #[test]
    fn opening_a_missing_port_reports_not_found() {
        let Some(backend) = backend() else { return };
        let (handler, _rx) = channel_handler();
        assert!(matches!(
            backend.open_input(&MidiPortId("250:9 No Such Client".into()), handler),
            Err(MidiIoError::PortNotFound(_))
        ));
        assert!(matches!(
            backend.open_output(&MidiPortId("250:9 No Such Client".into())),
            Err(MidiIoError::PortNotFound(_))
        ));
        let (handler, _rx) = channel_handler();
        assert!(matches!(
            backend.create_virtual_port(&config("x", false, false), handler),
            Err(MidiIoError::Unsupported)
        ));
    }

    #[test]
    fn virtual_port_round_trip_direct_scheduled_and_sysex() {
        let Some(backend) = backend() else { return };
        let (port_handler, port_rx) = channel_handler();
        let mut port = backend
            .create_virtual_port(&config("HyperION Seq Test", true, true), port_handler)
            .expect("virtual port");
        let id = port.client_port_id().clone();
        let ports = backend.ports().expect("ports");
        assert!(
            ports
                .iter()
                .any(|p| p.id == id && p.direction == MidiDirection::Input && p.is_virtual)
        );
        assert!(
            ports
                .iter()
                .any(|p| p.id == id && p.direction == MidiDirection::Output)
        );

        // Virtual port -> input connection, direct.
        let (in_handler, in_rx) = channel_handler();
        let _input = backend.open_input(&id, in_handler).expect("input");
        port.send(MidiData::Midi1(&[0x90, 60, 100]), None)
            .expect("send");
        assert_eq!(recv(&in_rx).1, [0x90, 60, 100]);

        // Scheduled 100 ms ahead: arrives on time, stamped on time.
        let clock = SystemClock;
        let due = clock.now_ns() + 100_000_000;
        port.send(MidiData::Midi1(&[0xB0, 7, 99]), Some(due))
            .expect("scheduled send");
        let (stamp, bytes) = recv(&in_rx);
        let arrived = clock.now_ns();
        assert_eq!(bytes, [0xB0, 7, 99]);
        assert!(arrived + 2_000_000 >= due, "arrived {arrived} due {due}");
        assert!(
            stamp.abs_diff(due) < 5_000_000,
            "stamp {stamp} due {due} ({} ns off)",
            stamp.abs_diff(due)
        );

        // Output connection -> virtual port, with a SysEx longer than one piece.
        let mut output = backend.open_output(&id).expect("output");
        let mut sysex = vec![0xF0, 0x7D];
        sysex.extend((0u8..=127).cycle().take(700));
        sysex.push(0xF7);
        output
            .send(MidiData::Midi1(&sysex), None)
            .expect("sysex send");
        assert_eq!(recv(&port_rx).1, sysex);
        output
            .send(MidiData::Ump(&[0x20E0_0040]), None)
            .expect("ump send");
        assert_eq!(recv(&port_rx).1, [0xE0, 0x00, 0x40]);
    }

    #[test]
    fn hotplug_reports_a_virtual_port_coming_and_going() {
        let Some(backend) = backend() else { return };
        let (tx, rx) = channel::<MidiHotplug>();
        let tx = Mutex::new(tx);
        backend
            .set_hotplug_handler(Box::new(move |e| {
                if let Ok(tx) = tx.lock() {
                    let _ = tx.send(e);
                }
            }))
            .expect("hot-plug");
        let (handler, _rx) = channel_handler();
        let port = backend
            .create_virtual_port(&config("HyperION Hotplug Test", false, true), handler)
            .expect("virtual port");
        let id = port.client_port_id().clone();
        let wait = |want: &dyn Fn(&MidiHotplug) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok(e) if want(&e) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        };
        assert!(wait(&|e| matches!(e, MidiHotplug::Added(p) if p.id == id)));
        drop(port);
        assert!(wait(&|e| matches!(e, MidiHotplug::Removed(p) if *p == id)));
    }
}
