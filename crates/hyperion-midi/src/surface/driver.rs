//! The control surface driver: surface state, input handling and change-only feedback.
//!
//! Matches HyperION 1.x behaviour. The driver owns no ports and no engine: the
//! app opens the ports (and registers the input in [`OwnedInput`](super::owned::OwnedInput)),
//! feeds input through [`input_queue`] and calls the driver on its control thread:
//!
//! * [`SurfaceDriver::drain`] (or [`handle_incoming`](SurfaceDriver::handle_incoming)) applies
//!   the queued surface moves to the [`SurfaceHost`];
//! * [`SurfaceDriver::tick`] runs at 30 Hz: it ends V-Pot / untouched-fader gestures after
//!   600 ms and sends feedback (only values that changed; meters at most every 100 ms; HUI ping
//!   every second);
//! * [`SurfaceDriver::attach`] / [`SurfaceDriver::close`] when the output port opens / closes
//!   (MCU: LCD reset on attach, faders down on close).
//!
//! Every surface edit is one undo step: a fader touch or V-Pot burst becomes one
//! [`SurfaceUndo::Move`] when the gesture ends, a button press one [`SurfaceUndo::Flag`].
//!
//! Strip order (what [`SurfaceHost::track_at`] returns) is the mixer order: audio and instrument
//! tracks, then buses and aux; the master is separate ([`SurfaceHost::master`]).

use hyperion_rt::spsc::{self, Consumer, Producer};

use super::hui::{self, HuiDecoder};
use super::scale::{UNITY_POSITION, fader_to_gain, gain_to_fader, peak_to_meter, round_half_even};
use super::{MASTER_STRIP, Protocol, STRIPS, StripButton, SurfaceEvent, TransportCommand, mcu};

/// Mixer node id of a track.
pub type TrackId = u64;

/// Driver status text: driver off.
pub const STATUS_OFF: &str = "Off";
/// Driver status text: ports open.
pub const STATUS_CONNECTED: &str = "Connected";
/// Driver status text: the input port could not be opened.
pub const STATUS_INPUT_UNAVAILABLE: &str =
    "The input port is in use or missing. Turn it off under MIDI inputs, then try again.";
/// Driver status text: the output port could not be opened.
pub const STATUS_OUTPUT_UNAVAILABLE: &str = "The output port is in use or missing.";

/// Feedback rate of the legacy timer.
pub const FEEDBACK_HZ: u32 = 30;
/// A V-Pot burst or an untouched fader move ends (one undo step) after this long.
pub const GESTURE_TIMEOUT_MS: u32 = 600;
/// Meters are sent at most this often.
pub const METER_INTERVAL_MS: u32 = 100;
/// HUI ping interval.
pub const HUI_PING_INTERVAL_MS: u32 = 1000;
/// Pan change per V-Pot tick.
pub const PAN_PER_TICK: f32 = 0.02;
/// A fader this close to the unity position snaps to exactly 0 dB.
pub const UNITY_DETENT: f32 = 0.004;
/// Default capacity of the MIDI-thread input queue (legacy FIFO size).
pub const DEFAULT_QUEUE_CAPACITY: usize = 512;

/// A per-track state the surface shows and toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackFlag {
    /// Mute.
    Mute,
    /// Solo.
    Solo,
    /// Record arm (the legacy app also turns input monitoring on when arming).
    Arm,
    /// Selected.
    Selected,
}

/// Transport state shown on the surface LEDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransportState {
    /// Playing.
    pub playing: bool,
    /// Recording.
    pub recording: bool,
    /// Loop on.
    pub loop_enabled: bool,
}

/// One undo step made by the surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SurfaceUndo {
    /// A fader / V-Pot gesture: volume and pan before and after.
    Move {
        /// Track.
        track: TrackId,
        /// Volume (gain) before.
        volume_before: f32,
        /// Pan before.
        pan_before: f32,
        /// Volume (gain) after.
        volume_after: f32,
        /// Pan after.
        pan_after: f32,
    },
    /// A mute / solo / arm button: undo sets `flag` back to `before`, redo to `!before`.
    Flag {
        /// Track.
        track: TrackId,
        /// Mute, solo or arm.
        flag: TrackFlag,
        /// Value before the press.
        before: bool,
    },
}

impl SurfaceUndo {
    /// The legacy history label.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Move { .. } => "Control surface move",
            Self::Flag {
                flag: TrackFlag::Mute,
                ..
            } => "Control surface mute",
            Self::Flag {
                flag: TrackFlag::Solo,
                ..
            } => "Control surface solo",
            Self::Flag { .. } => "Control surface arm",
        }
    }
}

/// What the app gives the driver: the mixer, the transport and the history.
pub trait SurfaceHost {
    /// Number of strip tracks (mixer order: tracks, then buses/aux; no master).
    fn track_count(&self) -> usize;
    /// The strip track at `index` in mixer order.
    fn track_at(&self, index: usize) -> Option<TrackId>;
    /// The master track.
    fn master(&self) -> Option<TrackId>;
    /// Track volume (linear gain); `None` when the track no longer exists.
    fn volume(&self, track: TrackId) -> Option<f32>;
    /// Sets the track volume (linear gain).
    fn set_volume(&mut self, track: TrackId, gain: f32);
    /// Track pan -1..=1; `None` when the track no longer exists.
    fn pan(&self, track: TrackId) -> Option<f32>;
    /// Sets the track pan.
    fn set_pan(&mut self, track: TrackId, pan: f32);
    /// Reads a track flag.
    fn flag(&self, track: TrackId, flag: TrackFlag) -> bool;
    /// Sets mute, solo or arm.
    fn set_flag(&mut self, track: TrackId, flag: TrackFlag, on: bool);
    /// Selects `track` and deselects every other track.
    fn select_only(&mut self, track: TrackId);
    /// Current peak magnitude (linear) for the meter.
    fn magnitude(&self, track: TrackId) -> f32;
    /// Track name.
    fn name(&self, track: TrackId) -> String;
    /// Transport LEDs.
    fn transport_state(&self) -> TransportState;
    /// Transport position in beats.
    fn beat_position(&self) -> f64;
    /// Moves the transport.
    fn set_beat_position(&mut self, beat: f64);
    /// Beats per bar (`numerator * 4 / denominator`, see [`bar_beats`]).
    fn bar_beats(&self) -> f64;
    /// A transport button.
    fn transport(&mut self, command: TransportCommand);
    /// Records one undo step.
    fn push_undo(&mut self, step: SurfaceUndo);
    /// Something changed: repaint mixer / arrangement.
    fn changed(&mut self);
}

/// Beats per bar of a time signature (`numerator * 4 / max(1, denominator)`).
#[must_use]
pub fn bar_beats(numerator: u32, denominator: u32) -> f64 {
    f64::from(numerator) * 4.0 / f64::from(denominator.max(1))
}

/// Creates the MIDI-thread input queue (allocates; control thread).
#[must_use]
pub fn input_queue(capacity: usize) -> (SurfaceInputSender, SurfaceInputReceiver) {
    let (tx, rx) = spsc::channel(capacity.max(1));
    (SurfaceInputSender { tx }, SurfaceInputReceiver { rx })
}

/// MIDI-thread side of the surface input queue (owned by the surface port's callback).
#[derive(Debug)]
pub struct SurfaceInputSender {
    tx: Producer<[u8; 4]>,
}

impl SurfaceInputSender {
    /// Queues a short message (1..=3 bytes). SysEx from the surface (identity, LCD echo) and
    /// messages arriving while the queue is full are dropped (`false`); the next move resends.
    /// RT-safe.
    pub fn push(&mut self, bytes: &[u8]) -> bool {
        let len = bytes.len();
        if len == 0 || len > 3 {
            return false;
        }
        let mut slot = [0u8; 4];
        slot[0] = u8::try_from(len).unwrap_or(0);
        slot[1..=len].copy_from_slice(bytes);
        self.tx.push(slot).is_ok()
    }
}

/// Control-thread side of the surface input queue.
#[derive(Debug)]
pub struct SurfaceInputReceiver {
    rx: Consumer<[u8; 4]>,
}

impl SurfaceInputReceiver {
    /// Discards everything queued (after the input was closed).
    pub fn clear(&mut self) {
        while self.rx.pop().is_some() {}
    }

    /// Messages waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rx.len()
    }

    /// `true` when nothing is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Gesture {
    track: TrackId,
    volume: f32,
    pan: f32,
    last_ms: u32,
    active: bool,
}

#[derive(Debug, Clone)]
struct Sent {
    fader: [i32; STRIPS + 1],
    led: [[u8; 4]; STRIPS],
    ring: [i32; STRIPS],
    meter: [u8; STRIPS],
    transport: [u8; 4],
    names: [String; STRIPS],
    meter_ms: u32,
}

impl Default for Sent {
    fn default() -> Self {
        Self {
            fader: [-1; STRIPS + 1],
            led: [[0; 4]; STRIPS],
            ring: [0; STRIPS],
            meter: [0; STRIPS],
            transport: [0; 4],
            names: Default::default(),
            meter_ms: 0,
        }
    }
}

/// Printable ASCII of `text` (others become `?`), cut and space-padded to `N` bytes.
fn ascii_only<const N: usize>(text: &str) -> [u8; N] {
    let mut out = [b' '; N];
    for (slot, c) in out.iter_mut().zip(text.chars()) {
        *slot = if (' '..'\u{7F}').contains(&c) {
            u8::try_from(c).unwrap_or(b'?')
        } else {
            b'?'
        };
    }
    out
}

/// The surface state machine for one MCU or HUI surface.
#[derive(Debug, Clone)]
pub struct SurfaceDriver {
    protocol: Protocol,
    output: bool,
    online: bool,
    touched: [bool; STRIPS + 1],
    hui: HuiDecoder,
    bank_offset: usize,
    last_ping_ms: u32,
    last_activity_ms: u32,
    meter_round: bool,
    gestures: [Gesture; STRIPS + 1],
    sent: Sent,
}

impl SurfaceDriver {
    /// A driver for `protocol` with no output attached.
    #[must_use]
    pub fn new(protocol: Protocol) -> Self {
        Self {
            protocol,
            output: false,
            online: false,
            touched: [false; STRIPS + 1],
            hui: HuiDecoder::new(),
            bank_offset: 0,
            last_ping_ms: 0,
            last_activity_ms: 0,
            meter_round: false,
            gestures: [Gesture::default(); STRIPS + 1],
            sent: Sent::default(),
        }
    }

    /// The protocol.
    #[must_use]
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Changes the protocol (tests; the app reopens the driver instead).
    pub fn set_protocol(&mut self, protocol: Protocol) {
        self.protocol = protocol;
    }

    /// `true` when an output is attached.
    #[must_use]
    pub fn has_output(&self) -> bool {
        self.output
    }

    /// MCU: always once attached. HUI: once the surface answered a ping.
    #[must_use]
    pub fn is_online(&self) -> bool {
        self.online
    }

    /// First visible strip track.
    #[must_use]
    pub fn bank_offset(&self) -> usize {
        self.bank_offset
    }

    /// `now_ms` of the last surface input.
    #[must_use]
    pub fn last_activity_ms(&self) -> u32 {
        self.last_activity_ms
    }

    /// `true` while the fader of `strip` (0..=8) is touched.
    #[must_use]
    pub fn is_touched(&self, strip: usize) -> bool {
        self.touched.get(strip).copied().unwrap_or(false)
    }

    /// Starts a session: forgets what was sent, and with an output on MCU clears the LCD.
    /// `has_output` is `false` when only the input is open.
    pub fn attach(&mut self, has_output: bool, out: &mut dyn FnMut(&[u8])) {
        self.output = has_output;
        self.sent = Sent::default();
        self.last_activity_ms = 0;
        self.online = self.protocol == Protocol::MackieControl;
        if has_output && self.protocol == Protocol::MackieControl {
            out(&mcu::reset_sysex());
        }
    }

    /// Ends the session: MCU faders go down, open gestures become undo steps, the output is
    /// detached. The app closes the ports and clears the owned input.
    pub fn close(&mut self, host: &mut dyn SurfaceHost, out: &mut dyn FnMut(&[u8])) {
        if self.output && self.protocol == Protocol::MackieControl {
            for strip in 0..=MASTER_STRIP {
                out(&mcu::fader(strip, 0));
            }
        }
        self.output = false;
        self.flush_gestures(host);
    }

    /// Applies everything queued by the input port.
    pub fn drain(
        &mut self,
        rx: &mut SurfaceInputReceiver,
        now_ms: u32,
        host: &mut dyn SurfaceHost,
    ) {
        while let Some(q) = rx.rx.pop() {
            let len = usize::from(q[0]).min(3);
            self.handle_incoming(&q[1..=len], now_ms, host);
        }
    }

    /// Applies one surface message.
    pub fn handle_incoming(&mut self, bytes: &[u8], now_ms: u32, host: &mut dyn SurfaceHost) {
        self.last_activity_ms = now_ms;
        let event = match self.protocol {
            Protocol::MackieControl => mcu::decode(bytes),
            Protocol::Hui => self.hui.decode(bytes),
        };
        if let Some(event) = event {
            self.apply(event, now_ms, host);
        }
    }

    /// Applies one decoded event.
    pub fn apply(&mut self, event: SurfaceEvent, now_ms: u32, host: &mut dyn SurfaceHost) {
        match event {
            SurfaceEvent::PingReply => self.online = true,
            SurfaceEvent::Fader { strip, position } => {
                self.set_fader(strip, position, now_ms, host)
            }
            SurfaceEvent::Touch { strip, down } => {
                if let Some(t) = self.touched.get_mut(strip) {
                    *t = down;
                    if !down {
                        self.end_gesture(strip, host);
                    }
                }
            }
            SurfaceEvent::VPot { strip, ticks } => self.turn_pan(strip, ticks, now_ms, host),
            SurfaceEvent::Jog { ticks } => self.nudge(f64::from(ticks), host),
            SurfaceEvent::Button { strip, button } => match button {
                StripButton::Arm => self.toggle(strip, TrackFlag::Arm, host),
                StripButton::Solo => self.toggle(strip, TrackFlag::Solo, host),
                StripButton::Mute => self.toggle(strip, TrackFlag::Mute, host),
                StripButton::Select => {
                    if let Some(t) = self.strip(strip, host) {
                        host.select_only(t);
                        host.changed();
                    }
                }
                StripButton::PanCentre => self.centre_pan(strip, now_ms, host),
            },
            SurfaceEvent::Bank { delta } => self.bank(delta, host),
            SurfaceEvent::NudgeBars { bars } => {
                let beats = f64::from(bars) * host.bar_beats();
                self.nudge(beats, host);
            }
            SurfaceEvent::Transport(command) => {
                host.transport(command);
                host.changed();
            }
        }
    }

    /// The 30 Hz timer: ends expired gestures, then sends feedback.
    pub fn tick(&mut self, now_ms: u32, host: &mut dyn SurfaceHost, out: &mut dyn FnMut(&[u8])) {
        for s in 0..=MASTER_STRIP {
            let g = self.gestures[s];
            if g.active && !self.touched[s] && now_ms.wrapping_sub(g.last_ms) > GESTURE_TIMEOUT_MS {
                self.end_gesture(s, host);
            }
        }
        self.send_feedback(now_ms, host, out);
    }

    /// One feedback pass: every strip (fader unless touched, arm/solo/mute/select LEDs, pan
    /// ring, meter, name), the master fader, the transport LEDs and (HUI) the ping. Only changed
    /// values are sent. Nothing happens without an output.
    pub fn send_feedback(
        &mut self,
        now_ms: u32,
        host: &mut dyn SurfaceHost,
        out: &mut dyn FnMut(&[u8]),
    ) {
        if !self.output {
            return;
        }
        for s in 0..STRIPS {
            let t = self.strip(s, host);
            let fader = t
                .and_then(|t| host.volume(t))
                .map_or(0, |v| round_half_even(gain_to_fader(v) * 16383.0));
            if !self.touched[s] {
                self.send_fader(s, fader, out);
            }
            let flag = |f| t.is_some_and(|t| host.flag(t, f));
            let leds = [
                flag(TrackFlag::Arm),
                flag(TrackFlag::Solo),
                flag(TrackFlag::Mute),
                flag(TrackFlag::Selected),
            ];
            for (kind, on) in leds.into_iter().enumerate() {
                self.send_led(s, kind, on, out);
            }
            let pan = t.and_then(|t| host.pan(t)).unwrap_or(0.0);
            self.send_pan_ring(s, pan, t.is_some(), out);
            self.send_meter(s, t.map_or(0.0, |t| host.magnitude(t)), now_ms, out);
            let name = t.map(|t| host.name(t)).unwrap_or_default();
            self.send_name(s, name, out);
        }
        if let Some(m) = host.master()
            && !self.touched[MASTER_STRIP]
        {
            let v = host.volume(m).unwrap_or(0.0);
            self.send_fader(
                MASTER_STRIP,
                round_half_even(gain_to_fader(v) * 16383.0),
                out,
            );
        }
        let tr = host.transport_state();
        let leds = [tr.playing, !tr.playing, tr.recording, tr.loop_enabled];
        for (which, on) in leds.into_iter().enumerate() {
            self.send_transport_led(which, on, out);
        }
        if self.protocol == Protocol::Hui
            && now_ms.wrapping_sub(self.last_ping_ms) > HUI_PING_INTERVAL_MS
        {
            self.last_ping_ms = now_ms;
            out(&hui::PING);
        }
    }

    // ----------------------------------------------------------------- tracks --

    fn strip(&self, s: usize, host: &dyn SurfaceHost) -> Option<TrackId> {
        if s >= STRIPS {
            return None;
        }
        let index = self.bank_offset + s;
        if index < host.track_count() {
            host.track_at(index)
        } else {
            None
        }
    }

    fn bank(&mut self, delta: i32, host: &dyn SurfaceHost) {
        let max_offset = i64::try_from(host.track_count().saturating_sub(1)).unwrap_or(i64::MAX);
        let current = i64::try_from(self.bank_offset).unwrap_or(0);
        let next = (current + i64::from(delta)).clamp(0, max_offset);
        self.bank_offset = usize::try_from(next).unwrap_or(0);
        self.sent.names = Default::default(); // rewrite the scribble strips
    }

    // ------------------------------------------------------------- gestures --

    fn begin_gesture(&mut self, s: usize, track: TrackId, now_ms: u32, host: &mut dyn SurfaceHost) {
        let g = self.gestures[s];
        if g.active && g.track == track {
            self.gestures[s].last_ms = now_ms;
            return;
        }
        self.end_gesture(s, host);
        self.gestures[s] = Gesture {
            track,
            volume: host.volume(track).unwrap_or(0.0),
            pan: host.pan(track).unwrap_or(0.0),
            last_ms: now_ms,
            active: true,
        };
    }

    fn end_gesture(&mut self, s: usize, host: &mut dyn SurfaceHost) {
        let Some(g) = self.gestures.get_mut(s) else {
            return;
        };
        if !g.active {
            return;
        }
        g.active = false;
        let g = *g;
        let (Some(volume), Some(pan)) = (host.volume(g.track), host.pan(g.track)) else {
            return;
        };
        #[allow(
            clippy::float_cmp,
            reason = "legacy compares the stored values exactly"
        )]
        let unchanged = volume == g.volume && pan == g.pan;
        if unchanged {
            return;
        }
        host.push_undo(SurfaceUndo::Move {
            track: g.track,
            volume_before: g.volume,
            pan_before: g.pan,
            volume_after: volume,
            pan_after: pan,
        });
    }

    fn flush_gestures(&mut self, host: &mut dyn SurfaceHost) {
        for s in 0..=MASTER_STRIP {
            self.end_gesture(s, host);
        }
    }

    // ---------------------------------------------------------------- edits --

    fn toggle(&mut self, s: usize, flag: TrackFlag, host: &mut dyn SurfaceHost) {
        let Some(t) = self.strip(s, host) else {
            return;
        };
        let before = host.flag(t, flag);
        host.set_flag(t, flag, !before);
        host.push_undo(SurfaceUndo::Flag {
            track: t,
            flag,
            before,
        });
        host.changed();
    }

    fn set_fader(&mut self, s: usize, position: f32, now_ms: u32, host: &mut dyn SurfaceHost) {
        let t = if s == MASTER_STRIP {
            host.master()
        } else {
            self.strip(s, host)
        };
        let Some(t) = t else {
            return;
        };
        self.begin_gesture(s, t, now_ms, host);
        let mut gain = fader_to_gain(position.clamp(0.0, 1.0));
        if (position - UNITY_POSITION).abs() < UNITY_DETENT {
            gain = 1.0; // 0 dB detent
        }
        host.set_volume(t, gain);
        host.changed();
    }

    fn turn_pan(&mut self, s: usize, ticks: i32, now_ms: u32, host: &mut dyn SurfaceHost) {
        let Some(t) = self.strip(s, host) else {
            return;
        };
        if ticks == 0 {
            return;
        }
        self.begin_gesture(s, t, now_ms, host);
        let pan = host.pan(t).unwrap_or(0.0);
        #[allow(clippy::cast_precision_loss, reason = "ticks are at most 63")]
        let delta = ticks as f32 * PAN_PER_TICK;
        host.set_pan(t, (pan + delta).clamp(-1.0, 1.0));
        host.changed();
    }

    fn centre_pan(&mut self, s: usize, now_ms: u32, host: &mut dyn SurfaceHost) {
        let Some(t) = self.strip(s, host) else {
            return;
        };
        self.begin_gesture(s, t, now_ms, host);
        host.set_pan(t, 0.0);
        self.end_gesture(s, host);
        host.changed();
    }

    fn nudge(&mut self, beats: f64, host: &mut dyn SurfaceHost) {
        let next = (host.beat_position() + beats).max(0.0);
        host.set_beat_position(next);
        host.changed();
    }

    // ------------------------------------------------------------- feedback --

    fn send_fader(&mut self, s: usize, value: i32, out: &mut dyn FnMut(&[u8])) {
        if self.sent.fader[s] == value {
            return;
        }
        self.sent.fader[s] = value;
        let v = u16::try_from(value.clamp(0, 16383)).unwrap_or(0);
        match self.protocol {
            Protocol::Hui => {
                if s >= STRIPS {
                    return; // HUI has no master fader
                }
                for m in hui::fader(s, v) {
                    out(&m);
                }
            }
            Protocol::MackieControl => out(&mcu::fader(s, v)),
        }
    }

    fn send_led(&mut self, s: usize, kind: usize, on: bool, out: &mut dyn FnMut(&[u8])) {
        let value = if on { 2 } else { 1 };
        let slot = &mut self.sent.led[s][kind];
        if *slot == value {
            return;
        }
        *slot = value;
        match self.protocol {
            Protocol::Hui => {
                for m in hui::led(s, kind, on) {
                    out(&m);
                }
            }
            Protocol::MackieControl => out(&mcu::led(s, kind, on)),
        }
    }

    fn send_transport_led(&mut self, which: usize, on: bool, out: &mut dyn FnMut(&[u8])) {
        let value = if on { 2 } else { 1 };
        let slot = &mut self.sent.transport[which];
        if *slot == value {
            return;
        }
        *slot = value;
        match self.protocol {
            Protocol::Hui => {
                for m in hui::transport_led(which, on) {
                    out(&m);
                }
            }
            Protocol::MackieControl => out(&mcu::transport_led(which, on)),
        }
    }

    fn send_pan_ring(&mut self, s: usize, pan: f32, present: bool, out: &mut dyn FnMut(&[u8])) {
        let position = (6 + round_half_even(pan * 5.0)).clamp(1, 11);
        let value = if present { 0x10 | position } else { 0 };
        if self.sent.ring[s] == value + 1 {
            return;
        }
        self.sent.ring[s] = value + 1;
        let byte = |v: i32| u8::try_from(v).unwrap_or(0);
        match self.protocol {
            Protocol::Hui => out(&hui::pan_ring(s, if present { byte(position) } else { 0 })),
            Protocol::MackieControl => out(&mcu::pan_ring(s, byte(value))),
        }
    }

    fn send_meter(&mut self, s: usize, magnitude: f32, now_ms: u32, out: &mut dyn FnMut(&[u8])) {
        if s == 0 {
            if now_ms.wrapping_sub(self.sent.meter_ms) < METER_INTERVAL_MS {
                self.meter_round = false;
                return;
            }
            self.sent.meter_ms = now_ms;
            self.meter_round = true;
        }
        if !self.meter_round {
            return;
        }
        // 0..12 over -60..+6 dBFS.
        let level = u8::try_from(round_half_even(peak_to_meter(magnitude) * 13.2).clamp(0, 12))
            .unwrap_or(0);
        if level == 0 && self.sent.meter[s] == 0 {
            return;
        }
        self.sent.meter[s] = level;
        match self.protocol {
            Protocol::Hui => {
                for m in hui::meter(s, level) {
                    out(&m);
                }
            }
            Protocol::MackieControl => out(&mcu::meter(s, level)),
        }
    }

    fn send_name(&mut self, s: usize, name: String, out: &mut dyn FnMut(&[u8])) {
        // An empty name is re-sent on every pass (legacy behaviour).
        if self.sent.names[s] == name && !name.is_empty() {
            return;
        }
        match self.protocol {
            Protocol::Hui => out(&hui::name_sysex(s, &ascii_only::<4>(&name))),
            Protocol::MackieControl => {
                let six = ascii_only::<6>(&name);
                let mut text = [b' '; 7];
                text[..6].copy_from_slice(&six);
                out(&mcu::name_sysex(s, &text));
            }
        }
        self.sent.names[s] = name;
    }
}
