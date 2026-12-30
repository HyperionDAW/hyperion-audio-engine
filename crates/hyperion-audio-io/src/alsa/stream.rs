//! ALSA stream (Linux).
//!
//! * Opening (caller's thread): each PCM is opened non-blocking with read/write interleaved
//!   access, the first format of [`PcmFormat::PREFERENCE`] it takes, the planned channel count
//!   and rate, and the period and ring buffer nearest the plan. Software parameters wake the
//!   thread once a period is free (`avail_min`) and start playback when the ring is full. Capture
//!   is linked to playback when both sit on one card and the link succeeds.
//! * Start (caller's thread): prepare, fill the playback ring with silence, start; then one device
//!   thread, promoted with `hyperion-rt`, runs the loop until stop or a fatal error. The thread
//!   owns the PCMs while it runs and hands them back when `stop` joins it, so `stop` returns
//!   after the last callback.
//! * Loop: `poll` on a wake socket plus the pacing PCM (playback, or capture for input-only
//!   streams). For every free period: read one capture period without blocking (a short read is
//!   zero-filled), run the callback, write one playback period. Nothing in the loop allocates or
//!   locks; the conversions and the callback run inside an `RtScope`.
//! * Errors: `EPIPE` / `ESTRPIPE` count an xrun, raise `StreamEvent::Xrun`, recover with
//!   `snd_pcm_recover` and restart; `ENODEV` (or a disconnected PCM) ends the stream with
//!   `StreamEvent::DeviceLost`; any other failure with `StreamEvent::ResetRequested`.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use alsa::pcm::{Access, Format, Frames, HwParams, IO, PCM, State};
use alsa::poll::{Flags, pollfd};
use alsa::{Direction, PollDescriptors, ValueOr};
use hyperion_core::AudioBuffer;
use hyperion_rt::{AtomicF32, HostTime, RtScope};

use super::model::{
    DirectionPlan, ErrorClass, PcmFormat, StreamPlan, classify_error, errno, poll_timeout_ms,
};
use super::sys::alsa_error;
use crate::convert::{SampleCodec, Scaling};
use crate::events::{EventDispatcher, EventHub, RtFlag};
use crate::rt_support::DeviceThread;
use crate::{
    AudioCallback, AudioIo, AudioIoError, AudioStream, BackendKind, StreamEventHandler, StreamInfo,
    StreamTime,
};

/// Time constant of the DSP-load average.
const LOAD_TIME_CONSTANT_S: f64 = 0.1;
/// Short input shortfalls right after a start are not xruns (the streams are still aligning).
const STARTUP_SETTLE_NS: u64 = 300_000_000;
/// Partial reads or writes tried per period before the rest is zero-filled or dropped.
const MAX_PARTIAL: usize = 4;
/// Periods handled per wake-up at most (then the loop polls again and checks for stop).
const MAX_PERIODS_PER_WAKE: usize = 8;
/// Silence writes when the playback ring is filled at most.
const MAX_PREFILL_WRITES: usize = 64;

/// State shared by the stream handle and its device thread.
#[derive(Debug)]
struct Control {
    stop: AtomicBool,
    running: AtomicBool,
    invalidated: AtomicBool,
    promoted: AtomicBool,
    periods: AtomicU64,
    input_xruns: AtomicU64,
    output_xruns: AtomicU64,
    input_shortfalls: AtomicU64,
    timeouts: AtomicU64,
    max_callback_ns: AtomicU64,
    load: AtomicF32,
}

impl Control {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            running: AtomicBool::new(false),
            invalidated: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
            periods: AtomicU64::new(0),
            input_xruns: AtomicU64::new(0),
            output_xruns: AtomicU64::new(0),
            input_shortfalls: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
            max_callback_ns: AtomicU64::new(0),
            load: AtomicF32::new(0.0),
        }
    }
}

/// Which side of the stream an error came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Input,
    Output,
}

/// How the loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    Stop,
    Lost,
    Failed,
}

/// Conversion state and the period buffer of one PCM.
struct Port {
    codec: SampleCodec,
    /// Interleaved channels the PCM runs with.
    channels: usize,
    /// Device channel of each planar callback channel.
    map: Vec<u16>,
    frame_bytes: usize,
    /// One stream period of interleaved device samples.
    bytes: Vec<u8>,
    /// Ring buffer granted (frames).
    buffer_frames: u32,
}

/// An opened PCM with its port.
struct Pcm {
    pcm: PCM,
    port: Port,
}

impl Pcm {
    /// The PCM, its byte I/O handle and its port, as the running loop uses them.
    fn loop_side(&mut self) -> (&PCM, IO<'_, u8>, &mut Port) {
        let Self { pcm, port } = self;
        let pcm: &PCM = pcm;
        (pcm, pcm.io_bytes(), port)
    }
}

/// The callback side: planar buffers, timing, load.
struct Engine {
    callback: Box<dyn AudioCallback>,
    input: AudioBuffer,
    output: AudioBuffer,
    period: u32,
    period_ns: u64,
    buffer_ns: u64,
    load: f32,
    load_alpha: f32,
    position: u64,
    discontinuity: bool,
    panicked: bool,
    settle_until_ns: u64,
    counting: bool,
}

/// Everything the device thread owns while it runs.
struct Device {
    playback: Option<Pcm>,
    capture: Option<Pcm>,
    linked: bool,
    engine: Engine,
    /// Read end of the wake socket.
    wake: UnixStream,
    /// Wake socket, then the pacing PCM's descriptors.
    fds: Vec<pollfd>,
    timeout_ms: i32,
}

fn state_is(pcm: &PCM, state: State) -> bool {
    pcm.state_raw() as isize == state as isize
}

fn alsa_format(format: PcmFormat) -> Format {
    match format {
        PcmFormat::F32Le => Format::FloatLE,
        PcmFormat::S32Le => Format::S32LE,
        PcmFormat::S24Packed => Format::S243LE,
        PcmFormat::S24Le => Format::S24LE,
        PcmFormat::S16Le => Format::S16LE,
    }
}

fn frames_u32(value: Frames) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

/// Opens and configures one PCM. Returns it with the granted period (frames) and the format.
fn open_pcm(
    side: &DirectionPlan,
    direction: Direction,
    sample_rate: u32,
) -> Result<(PCM, u32, u32, PcmFormat), AudioIoError> {
    let name = &side.pcm;
    if name.contains('\0') {
        return Err(AudioIoError::DeviceNotFound(name.clone()));
    }
    let pcm = PCM::new(name, direction, true).map_err(|err| match err.errno() {
        errno::EBUSY => AudioIoError::DeviceBusy(name.clone()),
        errno::ENOENT | errno::ENODEV => AudioIoError::DeviceNotFound(name.clone()),
        _ => alsa_error("snd_pcm_open", &err),
    })?;
    let plan = &side.plan;
    let format = {
        let hw = HwParams::any(&pcm).map_err(|e| alsa_error("hw_params_any", &e))?;
        hw.set_access(Access::RWInterleaved)
            .map_err(|e| alsa_error("interleaved access", &e))?;
        let format =
            PcmFormat::pick(|f| hw.test_format(alsa_format(f)).is_ok()).ok_or_else(|| {
                AudioIoError::InvalidConfig(format!("{name}: no supported sample format"))
            })?;
        hw.set_format(alsa_format(format))
            .map_err(|e| alsa_error("set_format", &e))?;
        hw.set_channels(u32::from(plan.channels)).map_err(|_| {
            AudioIoError::InvalidConfig(format!("{name}: {} channels refused", plan.channels))
        })?;
        hw.set_rate(sample_rate, ValueOr::Nearest).map_err(|_| {
            AudioIoError::InvalidConfig(format!("{name}: {sample_rate} Hz refused"))
        })?;
        let period = hw
            .set_period_size_near(Frames::from(plan.layout.period_frames), ValueOr::Nearest)
            .map_err(|e| alsa_error("set_period_size_near", &e))?;
        hw.set_buffer_size_near(period.saturating_mul(Frames::from(plan.layout.periods)))
            .map_err(|e| alsa_error("set_buffer_size_near", &e))?;
        pcm.hw_params(&hw)
            .map_err(|e| alsa_error("snd_pcm_hw_params", &e))?;
        format
    };
    let (rate, period, buffer) = {
        let hw = pcm
            .hw_params_current()
            .map_err(|e| alsa_error("hw_params_current", &e))?;
        let read = || -> Result<_, alsa::Error> {
            Ok((
                hw.get_rate()?,
                frames_u32(hw.get_period_size()?),
                frames_u32(hw.get_buffer_size()?),
            ))
        };
        read().map_err(|e| alsa_error("granted hw params", &e))?
    };
    if rate != sample_rate {
        return Err(AudioIoError::InvalidConfig(format!(
            "{name}: runs at {rate} Hz, not {sample_rate} Hz"
        )));
    }
    if period == 0 || buffer < period {
        return Err(AudioIoError::InvalidConfig(format!(
            "{name}: period {period} in a {buffer}-frame buffer"
        )));
    }
    {
        let sw = pcm
            .sw_params_current()
            .map_err(|e| alsa_error("sw_params_current", &e))?;
        sw.set_avail_min(Frames::from(period))
            .map_err(|e| alsa_error("avail_min", &e))?;
        if direction == Direction::Playback {
            sw.set_start_threshold(Frames::from(buffer))
                .map_err(|e| alsa_error("start_threshold", &e))?;
        }
        pcm.sw_params(&sw)
            .map_err(|e| alsa_error("snd_pcm_sw_params", &e))?;
    }
    Ok((pcm, period, buffer, format))
}

fn make_port(
    side: &DirectionPlan,
    format: PcmFormat,
    buffer_frames: u32,
    period: u32,
) -> Result<Port, AudioIoError> {
    let codec = SampleCodec::new(format.sample_format(), Scaling::Wasapi)?;
    let channels = usize::from(side.plan.channels);
    let frame_bytes = channels * codec.bytes_per_sample();
    Ok(Port {
        codec,
        channels,
        map: side.map.clone(),
        frame_bytes,
        bytes: vec![0; frame_bytes * period as usize],
        buffer_frames,
    })
}

/// Fills the playback ring with silence and starts it (and a linked capture). Not called while
/// a period is being processed; allocation-free.
fn prefill(pcm: &PCM, io: &IO<'_, u8>, port: &mut Port, period: u32) -> Result<(), alsa::Error> {
    if state_is(pcm, State::XRun) || state_is(pcm, State::Setup) {
        pcm.prepare()?;
    }
    if !state_is(pcm, State::Prepared) {
        return Ok(());
    }
    port.bytes.fill(0);
    for _ in 0..MAX_PREFILL_WRITES {
        let room = frames_u32(pcm.avail_update()?);
        let frames = room.min(period) as usize;
        if frames == 0 {
            break;
        }
        let bytes = port.bytes.get(..frames * port.frame_bytes).unwrap_or(&[]);
        match io.writei(bytes) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) if classify_error(err.errno()) == ErrorClass::Retry => break,
            Err(err) => return Err(err),
        }
    }
    if state_is(pcm, State::Prepared) {
        pcm.start()?;
    }
    Ok(())
}

/// Prepares and starts a capture PCM that is not linked to playback.
fn start_capture(pcm: &PCM) -> Result<(), alsa::Error> {
    if state_is(pcm, State::XRun) || state_is(pcm, State::Setup) {
        pcm.prepare()?;
    }
    if state_is(pcm, State::Prepared) {
        pcm.start()?;
    }
    Ok(())
}

fn exit_for(err: &alsa::Error, pcm: &PCM) -> Exit {
    if classify_error(err.errno()) == ErrorClass::Lost || state_is(pcm, State::Disconnected) {
        Exit::Lost
    } else {
        Exit::Failed
    }
}

impl Engine {
    /// Runs the callback for one period: input from `self.input`, output into `self.output`.
    fn process(&mut self, control: &Control, hub: &EventHub, host_ns: u64) {
        let _rt = RtScope::enter();
        let time = StreamTime {
            sample_position: self.position,
            host_time_ns: host_ns,
            discontinuity: core::mem::take(&mut self.discontinuity),
        };
        let begin = HostTime::now();
        if !self.panicked {
            let callback = &mut self.callback;
            let input = &self.input;
            let output = &mut self.output;
            let frames = self.period;
            let result = catch_unwind(AssertUnwindSafe(|| {
                let mut io = AudioIo {
                    frames,
                    input: input.view(),
                    output: output.view_mut(),
                    time,
                };
                callback.process(&mut io);
            }));
            if result.is_err() {
                self.panicked = true;
                control.invalidated.store(true, Ordering::Release);
                hub.rt_panicked();
            }
        }
        if self.panicked {
            self.output.view_mut().clear();
        }
        let elapsed_ns = u64::try_from(begin.elapsed().as_nanos()).unwrap_or(u64::MAX);
        control
            .max_callback_ns
            .fetch_max(elapsed_ns, Ordering::Relaxed);
        #[allow(clippy::cast_precision_loss)]
        let ratio = elapsed_ns as f32 / self.period_ns.max(1) as f32;
        self.load += self.load_alpha * (ratio - self.load);
        control.load.store(self.load, Ordering::Relaxed);
        control.periods.fetch_add(1, Ordering::Relaxed);
        self.position += u64::from(self.period);
    }
}

/// The running loop's view of the device: the PCMs with their I/O handles.
struct Loop<'a> {
    out: Option<(&'a PCM, IO<'a, u8>, &'a mut Port)>,
    cap: Option<(&'a PCM, IO<'a, u8>, &'a mut Port)>,
    linked: bool,
    engine: &'a mut Engine,
    control: &'a Control,
    hub: &'a EventHub,
}

impl Loop<'_> {
    fn pacing_pcm(&self) -> Option<&PCM> {
        self.out
            .as_ref()
            .map(|(pcm, _, _)| *pcm)
            .or_else(|| self.cap.as_ref().map(|(pcm, _, _)| *pcm))
    }

    /// Reads one period of capture without blocking; zero-fills what is missing.
    fn read_input(&mut self) -> Result<(), (Side, alsa::Error)> {
        let period = self.engine.period as usize;
        let Some((_, io, port)) = &mut self.cap else {
            return Ok(());
        };
        let fb = port.frame_bytes;
        let mut got = 0usize;
        let mut failure = None;
        for _ in 0..MAX_PARTIAL {
            if got >= period {
                break;
            }
            let Some(dst) = port.bytes.get_mut(got * fb..period * fb) else {
                break;
            };
            match io.readi(dst) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(err) if classify_error(err.errno()) == ErrorClass::Retry => break,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            }
        }
        if got < period {
            if let Some(rest) = port.bytes.get_mut(got.min(period) * fb..period * fb) {
                rest.fill(0);
            }
            if failure.is_none() && self.engine.counting {
                self.engine.discontinuity = true;
                self.control
                    .input_shortfalls
                    .fetch_add(1, Ordering::Relaxed);
                self.control.input_xruns.fetch_add(1, Ordering::Relaxed);
                self.hub.rt_xrun(true, false);
            }
        }
        {
            let _rt = RtScope::enter();
            let src = port.bytes.get(..period * fb).unwrap_or(&[]);
            port.codec.decode_interleaved(
                src,
                port.channels,
                &port.map,
                &mut self.engine.input.view_mut(),
            );
        }
        failure.map_or(Ok(()), |err| Err((Side::Input, err)))
    }

    /// Encodes and writes one period of playback.
    fn write_output(&mut self) -> Result<(), (Side, alsa::Error)> {
        let period = self.engine.period as usize;
        let Some((_, io, port)) = &mut self.out else {
            return Ok(());
        };
        let fb = port.frame_bytes;
        {
            let _rt = RtScope::enter();
            port.codec.encode_interleaved(
                &self.engine.output.view(),
                &port.map,
                port.channels,
                &mut port.bytes,
                period,
            );
        }
        let mut done = 0usize;
        for _ in 0..MAX_PARTIAL {
            if done >= period {
                break;
            }
            let Some(src) = port.bytes.get(done * fb..period * fb) else {
                break;
            };
            match io.writei(src) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(err) if classify_error(err.errno()) == ErrorClass::Retry => break,
                Err(err) => return Err((Side::Output, err)),
            }
        }
        Ok(())
    }

    /// Recovers from an error of one side: counts and restarts after an xrun, ends the loop
    /// otherwise.
    fn recover(&mut self, side: Side, err: &alsa::Error) -> Result<(), Exit> {
        let pcm = match side {
            Side::Input => self.cap.as_ref().map(|(pcm, _, _)| *pcm),
            Side::Output => self.out.as_ref().map(|(pcm, _, _)| *pcm),
        };
        let Some(pcm) = pcm else {
            return Err(Exit::Failed);
        };
        match classify_error(err.errno()) {
            ErrorClass::Retry => return Ok(()),
            ErrorClass::Lost => return Err(Exit::Lost),
            ErrorClass::Fatal => return Err(exit_for(err, pcm)),
            ErrorClass::Xrun | ErrorClass::Suspended => {}
        }
        let (input, output) = (side == Side::Input, side == Side::Output);
        let counter = if input {
            &self.control.input_xruns
        } else {
            &self.control.output_xruns
        };
        counter.fetch_add(1, Ordering::Relaxed);
        self.hub.rt_xrun(input, output);
        self.engine.discontinuity = true;
        // `snd_pcm_recover` prepares the PCM (and resumes a suspended one).
        if let Err(again) = pcm.try_recover(*err, true) {
            return Err(exit_for(&again, pcm));
        }
        self.restart()
    }

    /// Restarts whatever an xrun left prepared or stopped. Allocation-free.
    fn restart(&mut self) -> Result<(), Exit> {
        let period = self.engine.period;
        if let Some((pcm, io, port)) = &mut self.out {
            prefill(pcm, io, port, period).map_err(|e| exit_for(&e, pcm))?;
        }
        if let Some((pcm, _, _)) = &self.cap
            && !(self.linked && self.out.is_some())
        {
            start_capture(pcm).map_err(|e| exit_for(&e, pcm))?;
        }
        Ok(())
    }

    /// Handles every period the pacing PCM has room or data for.
    fn pump(&mut self) -> Result<(), Exit> {
        let host_ns = HostTime::now().as_nanos();
        self.engine.counting = host_ns >= self.engine.settle_until_ns;
        let period = Frames::from(self.engine.period);
        let pacing_side = if self.out.is_some() {
            Side::Output
        } else {
            Side::Input
        };
        for _ in 0..MAX_PERIODS_PER_WAKE {
            let Some(pacing) = self.pacing_pcm() else {
                return Err(Exit::Failed);
            };
            let avail = match pacing.avail_update() {
                Ok(avail) => avail,
                Err(err) => return self.recover(pacing_side, &err),
            };
            if avail < period {
                return Ok(());
            }
            if let Err((side, err)) = self.read_input() {
                // The period still runs (its input is partly silent); the capture restarts.
                self.recover(side, &err)?;
            }
            self.engine.process(self.control, self.hub, host_ns);
            if let Err((side, err)) = self.write_output() {
                return self.recover(side, &err);
            }
        }
        Ok(())
    }
}

impl Device {
    /// Prepares, prefills and starts the PCMs. Caller's thread.
    fn begin(&mut self) -> Result<(), AudioIoError> {
        let engine = &mut self.engine;
        engine.discontinuity = engine.position > 0;
        engine.settle_until_ns = HostTime::now()
            .as_nanos()
            .saturating_add(STARTUP_SETTLE_NS.max(engine.buffer_ns.saturating_mul(4)));
        engine.counting = false;
        // Drop wake-ups left from an earlier stop.
        let mut sink = [0u8; 16];
        while matches!(self.wake.read(&mut sink), Ok(n) if n > 0) {}
        let period = engine.period;
        if let Some(play) = &mut self.playback {
            play.pcm
                .prepare()
                .map_err(|e| alsa_error("snd_pcm_prepare", &e))?;
        }
        if let Some(cap) = &self.capture
            && !(self.linked && self.playback.is_some())
        {
            cap.pcm
                .prepare()
                .map_err(|e| alsa_error("snd_pcm_prepare", &e))?;
        }
        if let Some(play) = &mut self.playback {
            let io = play.pcm.io_bytes();
            prefill(&play.pcm, &io, &mut play.port, period)
                .map_err(|e| alsa_error("start playback", &e))?;
        }
        if let Some(cap) = &self.capture
            && !(self.linked && self.playback.is_some())
        {
            start_capture(&cap.pcm).map_err(|e| alsa_error("start capture", &e))?;
        }
        // The pacing PCM's descriptors after the start (plug-ins may change them).
        // Playback paces, capture for input-only streams. Field access keeps `self.fds` free.
        let Some(pacing) = self.playback.as_ref().or(self.capture.as_ref()) else {
            return Err(AudioIoError::InvalidConfig("no PCM".into()));
        };
        // Caller's thread: the descriptor list may be resized here.
        self.fds.resize(
            pacing.pcm.count() + 1,
            pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
        );
        let filled = pacing
            .pcm
            .fill(self.fds.get_mut(1..).unwrap_or(&mut []))
            .map_err(|e| alsa_error("snd_pcm_poll_descriptors", &e))?;
        if filled + 1 != self.fds.len() {
            return Err(AudioIoError::Backend {
                code: -1,
                message: "ALSA: poll descriptor count changed".into(),
            });
        }
        Ok(())
    }

    /// Stops the PCMs, dropping pending frames. Errors are ignored: the stream is ending.
    fn halt(&self) {
        if let Some(play) = &self.playback {
            let _ = play.pcm.drop();
        }
        if let Some(cap) = &self.capture {
            let _ = cap.pcm.drop();
        }
    }

    /// The device loop. Runs on the device thread.
    fn run(&mut self, control: &Control, hub: &EventHub) -> Exit {
        let Self {
            playback,
            capture,
            linked,
            engine,
            wake,
            fds,
            timeout_ms,
        } = self;
        let mut state = Loop {
            out: playback.as_mut().map(Pcm::loop_side),
            cap: capture.as_mut().map(Pcm::loop_side),
            linked: *linked,
            engine,
            control,
            hub,
        };
        let wake_events = Flags::IN.bits();
        loop {
            if control.stop.load(Ordering::Acquire) {
                return Exit::Stop;
            }
            for fd in fds.iter_mut() {
                fd.revents = 0;
            }
            if let Some(first) = fds.first_mut() {
                first.events = wake_events;
            }
            // The thread waits here between periods, outside the callback's RtScope.
            hyperion_rt::no_alloc::note_blocking_call();
            match alsa::poll::poll(fds, *timeout_ms) {
                Ok(0) => {
                    control.timeouts.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                Ok(_) => {}
                Err(err) if classify_error(err.errno()) == ErrorClass::Retry => continue,
                Err(_) => return Exit::Failed,
            }
            if fds.first().is_some_and(|fd| fd.revents != 0) {
                let mut sink = [0u8; 16];
                while matches!(wake.read(&mut sink), Ok(n) if n > 0) {}
                continue;
            }
            let Some(pacing) = state.pacing_pcm() else {
                return Exit::Failed;
            };
            let flags = match pacing.revents(fds.get(1..).unwrap_or(&[])) {
                Ok(flags) => flags,
                Err(err) => return exit_for(&err, pacing),
            };
            if flags.intersects(Flags::NVAL | Flags::HUP) && state_is(pacing, State::Disconnected) {
                return Exit::Lost;
            }
            if let Err(exit) = state.pump() {
                return exit;
            }
        }
    }
}

/// The device thread: promotion, the loop, then the PCMs stop. Returns the device to the handle.
fn device_thread(mut device: Device, control: &Control, hub: &EventHub) -> Device {
    let scope = DeviceThread::enter(device.engine.period_ns, true);
    control.promoted.store(scope.promoted, Ordering::Release);
    let exit = device.run(control, hub);
    device.halt();
    match exit {
        Exit::Stop => {}
        Exit::Lost => {
            control.invalidated.store(true, Ordering::Release);
            hub.rt_flag(RtFlag::DeviceLost);
        }
        Exit::Failed => {
            control.invalidated.store(true, Ordering::Release);
            hub.rt_flag(RtFlag::ResetRequested);
        }
    }
    control.running.store(false, Ordering::Release);
    drop(scope);
    device
}

/// An ALSA stream. Dropping it stops the device and closes the PCMs.
pub(super) struct AlsaStream {
    info: StreamInfo,
    control: Arc<Control>,
    hub: Arc<EventHub>,
    /// The device while stopped.
    device: Option<Device>,
    /// The device thread while running; it returns the device.
    thread: Option<JoinHandle<Device>>,
    /// Write end of the wake socket.
    wake: UnixStream,
    _events: EventDispatcher,
}

impl AlsaStream {
    /// Opens the PCMs of `plan` (stopped).
    pub(super) fn open(
        plan: &StreamPlan,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Self, AudioIoError> {
        let rate = plan.sample_rate;
        let playback = plan
            .output
            .as_ref()
            .map(|side| open_pcm(side, Direction::Playback, rate))
            .transpose()?;
        let capture = plan
            .input
            .as_ref()
            .map(|side| open_pcm(side, Direction::Capture, rate))
            .transpose()?;
        // The pacing PCM's period is the callback period.
        let period = match (&playback, &capture) {
            (Some((_, period, _, _)), _) | (None, Some((_, period, _, _))) => *period,
            (None, None) => return Err(AudioIoError::InvalidConfig("no device".into())),
        };
        let linked = match (&playback, &capture) {
            (Some((play, ..)), Some((cap, ..))) if plan.link => cap.link(play).is_ok(),
            _ => false,
        };
        let make = |side: &Option<DirectionPlan>,
                    opened: Option<(PCM, u32, u32, PcmFormat)>|
         -> Result<Option<Pcm>, AudioIoError> {
            match (side, opened) {
                (Some(side), Some((pcm, _, buffer, format))) => Ok(Some(Pcm {
                    pcm,
                    port: make_port(side, format, buffer, period)?,
                })),
                _ => Ok(None),
            }
        };
        let playback = make(&plan.output, playback)?;
        let capture = make(&plan.input, capture)?;
        let in_channels = plan.input.as_ref().map_or(0, |s| s.map.len());
        let out_channels = plan.output.as_ref().map_or(0, |s| s.map.len());
        let output_buffer = playback.as_ref().map_or(0, |p| p.port.buffer_frames);
        let pacing_buffer = playback
            .as_ref()
            .or(capture.as_ref())
            .map_or(period, |p| p.port.buffer_frames);

        let (wake_rx, wake_tx) = UnixStream::pair().map_err(|err| AudioIoError::Backend {
            code: i64::from(err.raw_os_error().unwrap_or(-1)),
            message: format!("ALSA wake socket: {err}"),
        })?;
        for end in [&wake_rx, &wake_tx] {
            end.set_nonblocking(true)
                .map_err(|err| AudioIoError::Backend {
                    code: i64::from(err.raw_os_error().unwrap_or(-1)),
                    message: format!("ALSA wake socket: {err}"),
                })?;
        }
        // The wake socket; `begin` appends the pacing PCM's descriptors.
        let fds = vec![pollfd {
            fd: wake_rx.as_raw_fd(),
            events: Flags::IN.bits(),
            revents: 0,
        }];

        let period_ns = u64::from(period) * 1_000_000_000 / u64::from(rate.max(1));
        let buffer_ns = u64::from(pacing_buffer) * 1_000_000_000 / u64::from(rate.max(1));
        #[allow(clippy::cast_precision_loss)]
        let period_s = period_ns as f64 / 1e9;
        #[allow(clippy::cast_possible_truncation)]
        let load_alpha = (1.0 - (-period_s / LOAD_TIME_CONSTANT_S).exp()) as f32;
        let device = Device {
            playback,
            capture,
            linked,
            engine: Engine {
                callback,
                input: AudioBuffer::new(in_channels, period as usize),
                output: AudioBuffer::new(out_channels, period as usize),
                period,
                period_ns,
                buffer_ns,
                load: 0.0,
                load_alpha,
                position: 0,
                discontinuity: false,
                panicked: false,
                settle_until_ns: 0,
                counting: false,
            },
            wake: wake_rx,
            fds,
            timeout_ms: poll_timeout_ms(pacing_buffer, rate),
        };
        let info = StreamInfo {
            backend: BackendKind::Alsa,
            sample_rate: rate,
            buffer_frames: period,
            input_channels: plan.input.as_ref().map_or_else(Vec::new, |s| s.map.clone()),
            output_channels: plan
                .output
                .as_ref()
                .map_or_else(Vec::new, |s| s.map.clone()),
            input_latency_frames: if device.capture.is_some() { period } else { 0 },
            output_latency_frames: output_buffer,
        };
        let hub = Arc::new(EventHub::default());
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), events)?;
        Ok(Self {
            info,
            control: Arc::new(Control::new()),
            hub,
            device: Some(device),
            thread: None,
            wake: wake_tx,
            _events: dispatcher,
        })
    }

    /// Joins a device thread that has ended and takes the device back.
    fn reap(&mut self) {
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(device) => self.device = Some(device),
                Err(_) => {
                    // The thread panicked outside the callback guard: the PCMs are closed.
                    self.control.invalidated.store(true, Ordering::Release);
                    self.hub.rt_flag(RtFlag::ResetRequested);
                }
            }
        }
        self.control.running.store(false, Ordering::Release);
    }
}

impl AudioStream for AlsaStream {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn start(&mut self) -> Result<(), AudioIoError> {
        if self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return Ok(());
        }
        self.reap();
        if self.control.invalidated.load(Ordering::Acquire) {
            return Err(AudioIoError::StreamInvalidated);
        }
        let mut device = self.device.take().ok_or(AudioIoError::StreamInvalidated)?;
        self.control.stop.store(false, Ordering::Release);
        if let Err(err) = device.begin() {
            device.halt();
            self.device = Some(device);
            return Err(err);
        }
        self.control.running.store(true, Ordering::Release);
        let control = Arc::clone(&self.control);
        let hub = Arc::clone(&self.hub);
        let spawned = thread::Builder::new()
            .name("hyperion-alsa".into())
            .spawn(move || device_thread(device, &control, &hub));
        match spawned {
            Ok(thread) => {
                self.thread = Some(thread);
                Ok(())
            }
            Err(err) => {
                // The closure (and the device in it) is gone with the failed spawn.
                self.control.running.store(false, Ordering::Release);
                self.control.invalidated.store(true, Ordering::Release);
                Err(AudioIoError::Backend {
                    code: i64::from(err.raw_os_error().unwrap_or(-1)),
                    message: format!("cannot start the ALSA device thread: {err}"),
                })
            }
        }
    }

    fn stop(&mut self) -> Result<(), AudioIoError> {
        self.control.stop.store(true, Ordering::Release);
        let _ = (&self.wake).write(&[1]);
        self.reap();
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.control.running.load(Ordering::Acquire)
    }

    fn dsp_load(&self) -> f32 {
        self.control.load.load(Ordering::Acquire)
    }

    fn xrun_count(&self) -> Option<u64> {
        Some(
            self.control.input_xruns.load(Ordering::Acquire)
                + self.control.output_xruns.load(Ordering::Acquire),
        )
    }
}

impl Drop for AlsaStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    //! Tests against the system `libasound`. Without a sound card (CI, WSL) they print a skip
    //! line and pass. The playback test is `#[ignore]`d: it makes sound and needs a free device.
    //! Run it on a Linux machine with a card:
    //! `cargo test -p hyperion-audio-io --lib alsa::stream::tests -- --ignored --nocapture`
    //! (`HYPERION_ALSA_DEVICE=hw:CARD=...,DEV=0` picks the device; default: `default`, else the
    //! first device with outputs). On WSL, `HYPERION_ALSA_DEVICE=default` runs it through the
    //! PulseAudio plug-in (WSLg) without a card.

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::alsa::AlsaBackend;
    use crate::events::lock;
    use crate::{AudioBackend, CallbackFn, DeviceInfo, ShareMode, StreamConfig, StreamEvent};

    /// `true` when `libasound` sees at least one card; prints a skip line otherwise.
    fn have_card(test: &str) -> bool {
        let present = alsa::card::Iter::new().next().is_some();
        if !present {
            println!("skip {test}: no ALSA sound card");
        }
        present
    }

    #[test]
    fn listing_works_with_or_without_cards() {
        let backend = AlsaBackend::new();
        let devices = backend.devices().expect("ALSA device list");
        for device in &devices {
            assert_eq!(device.backend, BackendKind::Alsa);
            assert!(!device.inputs.is_empty() || !device.outputs.is_empty());
            assert!(!device.sample_rates.is_empty(), "{device:?}");
        }
        // The watcher starts (and stops with the backend) whether or not a card exists.
        backend
            .watch_devices(Box::new(|_| {}))
            .expect("card watcher");
        if !have_card("listing_works_with_or_without_cards (device checks)") {
            return;
        }
        println!("{} ALSA devices", devices.len());
    }

    fn pick_output(devices: &[DeviceInfo]) -> Option<DeviceInfo> {
        if let Ok(wanted) = std::env::var("HYPERION_ALSA_DEVICE") {
            return devices.iter().find(|d| d.id.0 == wanted).cloned();
        }
        devices
            .iter()
            .find(|d| d.id.0 == crate::alsa::model::DEFAULT_PCM && !d.outputs.is_empty())
            .or_else(|| devices.iter().find(|d| !d.outputs.is_empty()))
            .cloned()
    }

    /// Opens a stream on the device, runs it for `run`, and checks the callback count and that
    /// no xrun happened.
    fn run_on_device(device: &DeviceInfo, with_input: bool, run: Duration) {
        let output_channels: Vec<u16> = (0u16..).take(device.outputs.len().min(2)).collect();
        let input_channels: Vec<u16> = if with_input {
            (0u16..).take(device.inputs.len().min(1)).collect()
        } else {
            Vec::new()
        };
        let config = StreamConfig {
            input_device: (!input_channels.is_empty()).then(|| device.id.clone()),
            output_device: Some(device.id.clone()),
            sample_rate: device.default_sample_rate,
            buffer_frames: 512,
            input_channels,
            output_channels,
            share_mode: ShareMode::Shared,
        };
        let calls = Arc::new(AtomicU64::new(0));
        let frames = Arc::new(AtomicU64::new(0));
        let (cb_calls, cb_frames) = (Arc::clone(&calls), Arc::clone(&frames));
        let rate = config.sample_rate as f32;
        let mut phase = 0.0f32;
        let callback = CallbackFn(move |io: &mut AudioIo<'_>| {
            let step = 440.0 * core::f32::consts::TAU / rate;
            let start = phase;
            for channel in io.output.channels_mut() {
                phase = start;
                for s in channel.iter_mut() {
                    *s = 0.1 * phase.sin();
                    phase = (phase + step) % core::f32::consts::TAU;
                }
            }
            cb_calls.fetch_add(1, Ordering::Relaxed);
            cb_frames.fetch_add(u64::from(io.frames), Ordering::Relaxed);
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let mut stream = AlsaBackend::new()
            .open_stream(
                &config,
                Box::new(callback),
                Box::new(move |event| lock(&sink).push(event)),
            )
            .expect("open the ALSA stream");
        let info = stream.info().clone();
        println!("{}: {info:?}", device.id.0);
        stream.start().expect("start");
        assert!(stream.is_running());
        let begin = Instant::now();
        std::thread::sleep(run);
        stream.stop().expect("stop");
        let elapsed = begin.elapsed().as_secs_f64();
        assert!(!stream.is_running());
        let calls = calls.load(Ordering::Relaxed);
        let expected = elapsed * f64::from(info.sample_rate) / f64::from(info.buffer_frames);
        println!(
            "{:.2} s: {calls} callbacks (expected about {expected:.0}), {} frames, xruns {:?}, \
             load {:.3}, events {:?}",
            elapsed,
            frames.load(Ordering::Relaxed),
            stream.xrun_count(),
            stream.dsp_load(),
            lock(&events)
        );
        assert!(calls > 0, "the callback never ran");
        #[allow(clippy::cast_precision_loss)]
        let ratio = calls as f64 / expected;
        assert!(
            ratio > 0.5,
            "too few callbacks: {calls} of about {expected:.0}"
        );
        assert_eq!(stream.xrun_count(), Some(0));
        let bad: Vec<StreamEvent> = lock(&events)
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    StreamEvent::Xrun { .. }
                        | StreamEvent::DeviceLost
                        | StreamEvent::ResetRequested
                        | StreamEvent::CallbackPanicked
                )
            })
            .cloned()
            .collect();
        assert!(bad.is_empty(), "{bad:?}");
        // A stopped stream starts again.
        stream.start().expect("restart");
        std::thread::sleep(Duration::from_millis(100));
        stream.stop().expect("stop again");
    }

    #[test]
    #[ignore = "hardware: plays a quiet 440 Hz tone for 0.5 s on a real ALSA device"]
    fn hardware_plays_and_records_without_xruns() {
        // A named device (`HYPERION_ALSA_DEVICE=default` on WSL, where `default` is the
        // PulseAudio plug-in bridged to Windows and no card exists) runs without the card check.
        if std::env::var_os("HYPERION_ALSA_DEVICE").is_none()
            && !have_card("hardware_plays_and_records_without_xruns")
        {
            return;
        }
        let devices = AlsaBackend::new().devices().expect("ALSA device list");
        let Some(device) = pick_output(&devices) else {
            println!("skip hardware_plays_and_records_without_xruns: no ALSA output device");
            return;
        };
        run_on_device(&device, false, Duration::from_millis(500));
        if device.inputs.is_empty() {
            println!("{}: no capture, duplex part skipped", device.id.0);
        } else {
            run_on_device(&device, true, Duration::from_millis(500));
        }
    }
}
