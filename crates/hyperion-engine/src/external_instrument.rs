//! External instrument: a hardware synth played as a track (design note).
//!
//! An [`ExternalInstrument`] is the instrument (first insert) of an instrument track. It sends
//! the track's MIDI to a MIDI output port and channel and brings a pair of device inputs (the
//! synth's audio) back into the track's chain, in place of an instrument's output:
//!
//! ```text
//! track MIDI (clips, patterns, live) ─▶ ExternalInstrument ─▶ ExternalPort::send_midi  ─▶ synth
//!                                              ▲                                          │
//! track chain (inserts, fader, routes) ◀───────┴──── ExternalPort::read_return ◀─ device inputs
//! ```
//!
//! * **Time stamps.** Every message carries the engine frame it belongs to
//!   ([`ExternalMidi::frame`]: `TransportInfo::continuous_frames` of the segment plus the
//!   event's frame) and the host time of that frame, so the port can send it sample-accurately.
//! * **Latency.** The loop from a MIDI message to its sound on the return is the track's
//!   offset: the measured ping ([`ExternalShared::set_measured_offset_frames`]) plus a manual
//!   value in milliseconds ([`ExternalShared::set_manual_offset_ms`]). The processor reports it
//!   as its latency ([`Processor::latency_frames`]), so the plan's plug-in delay compensation
//!   holds every other path back by as much and the return meets the timeline at the output.
//!   After the offset changes, tell the compiler
//!   ([`SessionCompiler::set_insert_latency`](crate::SessionCompiler::set_insert_latency)) and
//!   compile again.
//! * **Ping** ([`ExternalShared::start_ping`]): the processor mutes the track, listens to the
//!   return's noise floor, plays [`PING_NOTES`] short notes and notes, per note, the first
//!   frame where the return rises above the floor. [`ExternalShared::poll_ping`] turns the
//!   delays into one offset ([`analyse_ping`]).
//! * **Offline.** A render that is not real time cannot reach hardware: the track sends nothing,
//!   plays silence, reports no latency and says so ([`ExternalStatus::RealtimeRenderRequired`]).
//!   Export plays the track from a print instead (a real-time take of its return, aligned with
//!   [`align_print`] and played as a [`FrozenTrack`](crate::session::FrozenTrack)), or renders
//!   in real time ([`export_mode`]).
//!
//! * **Awake.** While the transport rolls, MIDI goes out, notes are held or a ping runs, and
//!   for the offset plus [`RETURN_TAIL_SECONDS`] after, the processor raises its wake flag
//!   ([`ExternalShared::editor_wake`], given to the track's
//!   [`TrackDesc::editor_wakes`](crate::session::TrackDesc::editor_wakes)): the engine's idle
//!   gate keeps running the session, so the return's tail is heard without the application
//!   calling `EngineShared::wake`. [`ExternalShared::start_ping`]
//!   raises it too.
//! * **Port contract and reference port** ([`RingExternalPort`], [`CaptureRing`]): see
//!   `port.rs` and the design note.
//! * **Print tap** ([`PrintTap`], [`PrintTake`]): records the return during a real-time pass
//!   for the track's print.
//!
//! Real-time side: [`Processor::process`] and [`Processor::reset`] touch only atomics, the
//! scratch buffers allocated in `prepare`, the print tap and the port; the port's methods must
//! be real-time safe too (a lock-free queue to a MIDI sender thread, the device capture of the
//! block).

mod port;
mod print;

pub use port::{
    CaptureReader, CaptureRing, CaptureWriter, PortStats, RingExternalPort, TimedMidi,
    capture_ring, midi_queue,
};
pub use print::{PrintTake, PrintTap};

use core::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering,
};
use std::sync::Arc;

use hyperion_core::event::scale;
use hyperion_core::{
    AudioBuffer, EventBody, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor,
    ProcessorError, Tail,
};
use hyperion_rt::{AtomicF32, AtomicF64};

use crate::session::{EditorWake, SessionDesc, TrackId};

/// Notes played by one ping.
pub const PING_NOTES: usize = 4;
/// Pings that must find their note for a measure.
pub const PING_MIN_FOUND: usize = 3;
/// Seconds the ping listens to the return's noise floor before the first note.
pub const PING_PREROLL_SECONDS: f64 = 0.2;
/// Seconds from one ping note to the next; also the longest loop a ping can measure.
pub const PING_SPACING_SECONDS: f64 = 0.4;
/// Seconds a ping note is held.
pub const PING_NOTE_SECONDS: f64 = 0.05;
/// The return must rise this many times above the pre-roll's loudest sample (12 dB).
pub const PING_NOISE_MARGIN: f32 = 4.0;
/// ...and above this level (-60 dBFS) to count as the note's sound.
pub const PING_MIN_LEVEL: f32 = 1.0e-3;
/// Found delays may differ by at most this many seconds (MIDI jitter) ...
pub const PING_SPREAD_SECONDS: f64 = 0.001;
/// ... or this many frames, whichever is more.
pub const PING_SPREAD_MIN_FRAMES: u32 = 2;
/// Manual offset limits in milliseconds.
pub const MANUAL_OFFSET_MS: (f64, f64) = (-500.0, 500.0);
/// The offset (measured plus manual) never exceeds this many seconds.
pub const MAX_OFFSET_SECONDS: f64 = 1.0;
/// Key and velocity of the ping notes by default (middle C, full velocity).
pub const DEFAULT_PING_NOTE: (u8, u8) = (60, 127);
/// Seconds the track keeps the engine awake after its last activity (MIDI sent, a held note,
/// a ping, the transport rolling), on top of its offset: the synth's release on the return.
pub const RETURN_TAIL_SECONDS: f64 = 2.0;
/// Limits of [`ExternalShared::set_return_tail_seconds`].
pub const RETURN_TAIL_LIMITS: (f64, f64) = (0.0, 30.0);

/// One short MIDI message for the port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalMidi {
    /// Output port: an index into the application's table of open MIDI outputs.
    pub port: u16,
    /// Engine frame the message belongs to (`TransportInfo::continuous_frames` of the segment
    /// plus the event's frame).
    pub frame: u64,
    /// Host time of that frame (ns, `TransportInfo::host_time_ns` plus the frame offset); 0 in
    /// tests and when the device gives none.
    pub host_time_ns: u64,
    /// Message bytes; channel voice messages carry the track's output channel.
    pub bytes: [u8; 3],
    /// Valid bytes (1..=3).
    pub len: u8,
}

/// The device side of an external instrument: MIDI outputs and the captured device inputs.
///
/// Contract (design note, "Port adapter contract"; [`RingExternalPort`] is the reference):
///
/// * Every method runs on the audio thread: no allocation, no lock, no blocking, no system
///   call that may wait. Bounded work per call.
/// * [`send_midi`](Self::send_midi) queues the message for output [`ExternalMidi::port`] and
///   returns at once. Due time: `host_time_ns + send_ahead_ns` (a fixed margin of at least
///   one device block), or "now" when `host_time_ns` is 0. Messages of one output keep their
///   queue order; the sender sends by due time, ties in queue order (a ping's notes may be
///   queued after a later release of the same block). `false` = dropped: the output is not
///   open or its sender is gone, or its queue is full (an overrun). Never blocks to make room.
/// * [`read_return`](Self::read_return) reads by engine frame
///   (`TransportInfo::continuous_frames`), not by device block: the frames of the block being
///   processed must be there (the capture of a device block is written before the engine
///   processes it). `false` = no return: the input is not on the running device, there is no
///   device, or the frames are not captured (late, lost, overwritten). The processor then
///   plays silence and reports [`ExternalStatus::NoReturn`].
/// * [`midi_output_present`](Self::midi_output_present): whether the output is open now (for
///   the status; [`ExternalStatus::NoMidiOutput`]).
pub trait ExternalPort: Send {
    /// Queues `message`. `false` when it was dropped (no such port, the queue is full).
    fn send_midi(&mut self, message: ExternalMidi) -> bool;

    /// Copies device input `channel`, engine frames `first_frame..first_frame +
    /// destination.len()`, into `destination`. `false` (the caller silences the destination)
    /// when the input does not exist or the frames are not captured.
    fn read_return(&mut self, channel: u16, first_frame: u64, destination: &mut [f32]) -> bool;

    /// Whether MIDI output `port` is open (a sender takes its messages). Real-time safe.
    fn midi_output_present(&self, port: u16) -> bool {
        let _ = port;
        true
    }
}

/// Where the track's MIDI goes and where its sound comes back, and its offset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExternalInstrumentConfig {
    /// MIDI output port (index into the application's output table).
    pub midi_port: u16,
    /// MIDI channel on that port, 0..=15 (shown as 1..=16).
    pub midi_channel: u8,
    /// Device input of the return's left side.
    pub return_left: u16,
    /// Device input of the right side; `None` for a mono return (heard on both sides).
    pub return_right: Option<u16>,
    /// Measured loop in frames at the engine rate (the last ping).
    pub measured_offset_frames: u32,
    /// Manual offset in milliseconds, added to the measured one (within [`MANUAL_OFFSET_MS`]).
    pub manual_offset_ms: f64,
}

impl Default for ExternalInstrumentConfig {
    fn default() -> Self {
        Self {
            midi_port: 0,
            midi_channel: 0,
            return_left: 0,
            return_right: Some(1),
            measured_offset_frames: 0,
            manual_offset_ms: 0.0,
        }
    }
}

impl ExternalInstrumentConfig {
    /// The track's offset in frames at `sample_rate`: measured plus manual (rounded to the
    /// nearest frame), within `0..=MAX_OFFSET_SECONDS * sample_rate`.
    #[must_use]
    pub fn offset_frames(&self, sample_rate: f64) -> u32 {
        offset_frames(
            self.measured_offset_frames,
            self.manual_offset_ms,
            sample_rate,
        )
    }
}

fn offset_frames(measured: u32, manual_ms: f64, sample_rate: f64) -> u32 {
    let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
        sample_rate
    } else {
        48_000.0
    };
    let ms = if manual_ms.is_finite() {
        manual_ms.clamp(MANUAL_OFFSET_MS.0, MANUAL_OFFSET_MS.1)
    } else {
        0.0
    };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "at most half a second of frames at any audio rate"
    )]
    let manual = (ms * rate / 1000.0).round() as i64;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a second of frames at an audio rate fits u32"
    )]
    let ceiling = (MAX_OFFSET_SECONDS * rate) as i64;
    let total = (i64::from(measured) + manual).clamp(0, ceiling);
    u32::try_from(total).unwrap_or(0)
}

/// What the track does now, for the mixer's status field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalStatus {
    /// Not prepared yet.
    Idle,
    /// Sending and returning.
    Ready,
    /// A ping is running (the track is muted).
    Pinging,
    /// The return inputs are not on the running device (the track plays silence).
    NoReturn,
    /// An offline render: hardware cannot be reached (the track plays silence).
    RealtimeRenderRequired,
    /// The return is there but the MIDI output is not open (nothing reaches the synth).
    NoMidiOutput,
}

impl ExternalStatus {
    fn code(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Ready => 1,
            Self::Pinging => 2,
            Self::NoReturn => 3,
            Self::RealtimeRenderRequired => 4,
            Self::NoMidiOutput => 5,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Ready,
            2 => Self::Pinging,
            3 => Self::NoReturn,
            4 => Self::RealtimeRenderRequired,
            5 => Self::NoMidiOutput,
            _ => Self::Idle,
        }
    }
}

/// A finished ping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingMeasure {
    /// The loop from a MIDI message to its sound on the return, in frames (the median of the
    /// found notes).
    pub offset_frames: u32,
    /// Notes found (at least [`PING_MIN_FOUND`]).
    pub found: u8,
    /// Largest difference between two found delays, in frames.
    pub spread_frames: u32,
}

/// Why a ping gave no offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PingError {
    /// No note rose above the floor: nothing came back (cable, input pair, synth volume,
    /// MIDI port or channel).
    ReturnSilent,
    /// Fewer than [`PING_MIN_FOUND`] notes were found.
    TooFewFound {
        /// Notes found.
        found: u8,
    },
    /// The found delays disagree (MIDI jitter, a patch with a slow or random attack).
    Inconsistent {
        /// Largest difference in frames.
        spread_frames: u32,
    },
    /// The return inputs were missing during the ping.
    NoReturn,
    /// The ping was asked for in an offline render.
    NotRealtime,
}

impl core::fmt::Display for PingError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ReturnSilent => f.write_str("nothing came back on the return"),
            Self::TooFewFound { found } => {
                write!(f, "only {found} of {PING_NOTES} ping notes came back")
            }
            Self::Inconsistent { spread_frames } => {
                write!(f, "the ping notes disagree by {spread_frames} frames")
            }
            Self::NoReturn => f.write_str("the return inputs are not on the device"),
            Self::NotRealtime => f.write_str("a ping needs the running device"),
        }
    }
}

impl std::error::Error for PingError {}

/// Where a ping stands ([`ExternalShared::poll_ping`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PingPoll {
    /// None asked for, or its result was taken.
    Idle,
    /// Asked for or running.
    Running,
    /// Done; handed out once.
    Finished(Result<PingMeasure, PingError>),
}

/// The control half of an external instrument: its live settings, status, counters and ping.
/// Shared (`Arc`) between the control thread and the processor; atomics only.
#[derive(Debug)]
pub struct ExternalShared {
    midi_port: AtomicU16,
    midi_channel: AtomicU8,
    return_left: AtomicU16,
    /// -1: mono.
    return_right: AtomicI32,
    measured: AtomicU32,
    manual_ms: AtomicF64,
    ping_note: AtomicU16,
    status: AtomicU8,
    sent: AtomicU64,
    dropped: AtomicU64,
    return_peak: AtomicF32,
    /// Ping requests made (the processor runs one per new value).
    ping_requests: AtomicU32,
    /// 0 idle, 1 running, 2 done, 3 failed (no return), 4 failed (offline).
    ping_state: AtomicU8,
    /// Delay per ping note in frames, -1 when not found.
    ping_delays: [AtomicI64; PING_NOTES],
    ping_floor: AtomicF32,
    /// Raised while the track needs the engine awake; the idle gate clears it.
    wake: Arc<AtomicBool>,
    return_tail_seconds: AtomicF64,
    /// The engine frame after the last block the processor ran.
    processed_until: AtomicU64,
}

const PING_IDLE: u8 = 0;
const PING_RUNNING: u8 = 1;
const PING_DONE: u8 = 2;
const PING_NO_RETURN: u8 = 3;
const PING_OFFLINE: u8 = 4;

impl ExternalShared {
    /// Settings from `config`.
    #[must_use]
    pub fn new(config: &ExternalInstrumentConfig) -> Arc<Self> {
        let shared = Arc::new(Self {
            midi_port: AtomicU16::new(0),
            midi_channel: AtomicU8::new(0),
            return_left: AtomicU16::new(0),
            return_right: AtomicI32::new(-1),
            measured: AtomicU32::new(0),
            manual_ms: AtomicF64::new(0.0),
            ping_note: AtomicU16::new(
                u16::from(DEFAULT_PING_NOTE.0) << 8 | u16::from(DEFAULT_PING_NOTE.1),
            ),
            status: AtomicU8::new(ExternalStatus::Idle.code()),
            sent: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            return_peak: AtomicF32::new(0.0),
            ping_requests: AtomicU32::new(0),
            ping_state: AtomicU8::new(PING_IDLE),
            ping_delays: core::array::from_fn(|_| AtomicI64::new(-1)),
            ping_floor: AtomicF32::new(0.0),
            wake: Arc::new(AtomicBool::new(false)),
            return_tail_seconds: AtomicF64::new(RETURN_TAIL_SECONDS),
            processed_until: AtomicU64::new(0),
        });
        shared.apply(config);
        shared
    }

    /// Takes every setting of `config` (port, channel and return apply from the next block;
    /// the offset needs a new compile, see the module documentation).
    pub fn apply(&self, config: &ExternalInstrumentConfig) {
        self.midi_port.store(config.midi_port, Ordering::Relaxed);
        self.midi_channel
            .store(config.midi_channel & 0x0f, Ordering::Relaxed);
        self.return_left
            .store(config.return_left, Ordering::Relaxed);
        self.return_right
            .store(config.return_right.map_or(-1, i32::from), Ordering::Relaxed);
        self.measured
            .store(config.measured_offset_frames, Ordering::Relaxed);
        self.set_manual_offset_ms(config.manual_offset_ms);
    }

    /// The settings now.
    #[must_use]
    pub fn config(&self) -> ExternalInstrumentConfig {
        ExternalInstrumentConfig {
            midi_port: self.midi_port.load(Ordering::Relaxed),
            midi_channel: self.midi_channel.load(Ordering::Relaxed),
            return_left: self.return_left.load(Ordering::Relaxed),
            return_right: u16::try_from(self.return_right.load(Ordering::Relaxed)).ok(),
            measured_offset_frames: self.measured.load(Ordering::Relaxed),
            manual_offset_ms: self.manual_ms.load(Ordering::Relaxed),
        }
    }

    /// Stores a measured loop (a ping result or a restored project value).
    pub fn set_measured_offset_frames(&self, frames: u32) {
        self.measured.store(frames, Ordering::Relaxed);
    }

    /// Stores the manual offset (clamped to [`MANUAL_OFFSET_MS`]; not finite counts as 0).
    pub fn set_manual_offset_ms(&self, ms: f64) {
        let ms = if ms.is_finite() {
            ms.clamp(MANUAL_OFFSET_MS.0, MANUAL_OFFSET_MS.1)
        } else {
            0.0
        };
        self.manual_ms.store(ms, Ordering::Relaxed);
    }

    /// Key and velocity of the ping notes (a patch with a sharp attack measures best).
    pub fn set_ping_note(&self, key: u8, velocity: u8) {
        let velocity = velocity.clamp(1, 127);
        self.ping_note.store(
            u16::from(key & 0x7f) << 8 | u16::from(velocity),
            Ordering::Relaxed,
        );
    }

    /// The offset the processor reports at `sample_rate` (measured plus manual).
    #[must_use]
    pub fn offset_frames(&self, sample_rate: f64) -> u32 {
        self.config().offset_frames(sample_rate)
    }

    /// What the track does now.
    #[must_use]
    pub fn status(&self) -> ExternalStatus {
        ExternalStatus::from_code(self.status.load(Ordering::Relaxed))
    }

    /// MIDI messages the port took.
    #[must_use]
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// MIDI messages the port dropped (port missing, queue full).
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Peak of the return over the last block (linear), for a meter.
    #[must_use]
    pub fn return_peak(&self) -> f32 {
        self.return_peak.load(Ordering::Relaxed)
    }

    /// The return's loudest pre-roll sample of the last ping (its noise floor).
    #[must_use]
    pub fn ping_floor(&self) -> f32 {
        self.ping_floor.load(Ordering::Relaxed)
    }

    /// The track's wake flag for [`TrackDesc::editor_wakes`](crate::session::TrackDesc::editor_wakes):
    /// raised while the track needs the engine awake (see the module documentation).
    #[must_use]
    pub fn editor_wake(&self) -> EditorWake {
        let flag = Arc::clone(&self.wake);
        EditorWake(Arc::new(move || Some(Arc::clone(&flag))))
    }

    /// Seconds the track keeps the engine awake after its last activity, on top of its
    /// offset (clamped to [`RETURN_TAIL_LIMITS`]; not finite: [`RETURN_TAIL_SECONDS`]).
    pub fn set_return_tail_seconds(&self, seconds: f64) {
        let seconds = if seconds.is_finite() {
            seconds.clamp(RETURN_TAIL_LIMITS.0, RETURN_TAIL_LIMITS.1)
        } else {
            RETURN_TAIL_SECONDS
        };
        self.return_tail_seconds.store(seconds, Ordering::Relaxed);
    }

    /// See [`set_return_tail_seconds`](Self::set_return_tail_seconds).
    #[must_use]
    pub fn return_tail_seconds(&self) -> f64 {
        self.return_tail_seconds.load(Ordering::Relaxed)
    }

    /// The engine frame after the last block the processor ran (it advances while the
    /// session runs; it stands still while the engine rests).
    #[must_use]
    pub fn processed_until(&self) -> u64 {
        self.processed_until.load(Ordering::Relaxed)
    }

    /// Asks for a ping; the processor starts it at its next block (the track's wake flag
    /// wakes a resting engine for it). `false` while one runs.
    pub fn start_ping(&self) -> bool {
        if self.ping_state.load(Ordering::Acquire) == PING_RUNNING {
            return false;
        }
        for d in &self.ping_delays {
            d.store(-1, Ordering::Relaxed);
        }
        self.ping_state.store(PING_RUNNING, Ordering::Release);
        self.ping_requests.fetch_add(1, Ordering::AcqRel);
        self.wake.store(true, Ordering::Release);
        true
    }

    /// Where the ping stands; a finished one is handed out once. The result is not applied:
    /// store it with [`set_measured_offset_frames`](Self::set_measured_offset_frames) (the
    /// project keeps it, see the design note).
    pub fn poll_ping(&self, sample_rate: f64) -> PingPoll {
        match self.ping_state.load(Ordering::Acquire) {
            PING_RUNNING => PingPoll::Running,
            PING_DONE => {
                self.ping_state.store(PING_IDLE, Ordering::Release);
                let delays: [Option<u32>; PING_NOTES] = core::array::from_fn(|k| {
                    u32::try_from(self.ping_delays[k].load(Ordering::Relaxed)).ok()
                });
                PingPoll::Finished(analyse_ping(&delays, sample_rate))
            }
            PING_NO_RETURN => {
                self.ping_state.store(PING_IDLE, Ordering::Release);
                PingPoll::Finished(Err(PingError::NoReturn))
            }
            PING_OFFLINE => {
                self.ping_state.store(PING_IDLE, Ordering::Release);
                PingPoll::Finished(Err(PingError::NotRealtime))
            }
            _ => PingPoll::Idle,
        }
    }
}

/// Turns the per-note delays of a ping into one offset: the median of the found ones, when at
/// least [`PING_MIN_FOUND`] were found and they lie within the jitter limit
/// ([`PING_SPREAD_SECONDS`], at least [`PING_SPREAD_MIN_FRAMES`]).
///
/// # Errors
/// [`PingError::ReturnSilent`], [`PingError::TooFewFound`] or [`PingError::Inconsistent`].
pub fn analyse_ping(delays: &[Option<u32>], sample_rate: f64) -> Result<PingMeasure, PingError> {
    let mut found = [0u32; PING_NOTES];
    let mut n = 0usize;
    for d in delays.iter().flatten() {
        if n < PING_NOTES {
            found[n] = *d;
            n += 1;
        }
    }
    let count = u8::try_from(n).unwrap_or(u8::MAX);
    if n == 0 {
        return Err(PingError::ReturnSilent);
    }
    if n < PING_MIN_FOUND {
        return Err(PingError::TooFewFound { found: count });
    }
    let found = &mut found[..n];
    found.sort_unstable();
    let spread = found[n - 1] - found[0];
    let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
        sample_rate
    } else {
        48_000.0
    };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a millisecond of frames"
    )]
    let limit = ((PING_SPREAD_SECONDS * rate).round() as u32).max(PING_SPREAD_MIN_FRAMES);
    if spread > limit {
        return Err(PingError::Inconsistent {
            spread_frames: spread,
        });
    }
    // The lower median: with an even count it is one of the measured values.
    Ok(PingMeasure {
        offset_frames: found[(n - 1) / 2],
        found: count,
        spread_frames: spread,
    })
}

/// One short MIDI 1.0 message.
type Short = ([u8; 3], u8);

/// The MIDI 1.0 messages for `body` on `channel` (a program change with a bank is three);
/// returns how many were written. Events with no MIDI 1.0 form (parameters, SysEx, UMP, note
/// expression) give none.
fn to_midi1(body: &EventBody, channel: u8, out: &mut [Short; 3]) -> usize {
    let ch = channel & 0x0f;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a velocity in 0..=127"
    )]
    let velocity = |v: f32, min: u8| -> u8 {
        let v = if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            1.0
        };
        ((v * 127.0).round() as u8).max(min)
    };
    match *body {
        EventBody::NoteOn {
            key, velocity: v, ..
        } => {
            out[0] = ([0x90 | ch, key & 0x7f, velocity(v, 1)], 3);
            1
        }
        EventBody::NoteOff {
            key, velocity: v, ..
        } => {
            out[0] = ([0x80 | ch, key & 0x7f, velocity(v, 0)], 3);
            1
        }
        EventBody::NoteChoke { key, .. } => {
            out[0] = ([0x80 | ch, key & 0x7f, 0], 3);
            1
        }
        EventBody::PolyPressure { key, value, .. } => {
            out[0] = ([0xa0 | ch, key & 0x7f, scale::down7(value)], 3);
            1
        }
        EventBody::ControlChange {
            controller, value, ..
        } => {
            out[0] = ([0xb0 | ch, controller & 0x7f, scale::down7(value)], 3);
            1
        }
        EventBody::ChannelPressure { value, .. } => {
            out[0] = ([0xd0 | ch, scale::down7(value), 0], 2);
            1
        }
        EventBody::PitchBend { value, .. } => {
            let v = scale::down14(value);
            #[allow(clippy::cast_possible_truncation, reason = "7-bit halves")]
            let (lsb, msb) = ((v & 0x7f) as u8, ((v >> 7) & 0x7f) as u8);
            out[0] = ([0xe0 | ch, lsb, msb], 3);
            1
        }
        EventBody::ProgramChange { program, bank, .. } => {
            let mut n = 0;
            if let Some((msb, lsb)) = bank {
                out[0] = ([0xb0 | ch, 0, msb & 0x7f], 3);
                out[1] = ([0xb0 | ch, 32, lsb & 0x7f], 3);
                n = 2;
            }
            out[n] = ([0xc0 | ch, program & 0x7f, 0], 2);
            n + 1
        }
        EventBody::Midi1 { bytes, len } => {
            let len = len.clamp(1, 3);
            let mut bytes = bytes;
            if (0x80..0xf0).contains(&bytes[0]) {
                bytes[0] = (bytes[0] & 0xf0) | ch;
            }
            out[0] = (bytes, len);
            1
        }
        _ => 0,
    }
}

/// The audio-thread state of a running ping (frames relative to its start).
#[derive(Debug, Clone, Copy)]
struct PingRun {
    start: u64,
    floor: f32,
    /// Set when the pre-roll ends.
    threshold: Option<f32>,
    key: u8,
    velocity: u8,
    found: [Option<u32>; PING_NOTES],
    saw_no_return: bool,
}

/// The external instrument processor (see the module documentation).
pub struct ExternalInstrument {
    shared: Arc<ExternalShared>,
    port: Box<dyn ExternalPort>,
    sample_rate: f64,
    realtime: bool,
    scratch: [Vec<f32>; 2],
    /// Keys held on `held_port` / `held_channel`.
    held: u128,
    held_port: u16,
    held_channel: u8,
    /// The engine frame after the last processed block.
    next_frame: u64,
    ping_seen: u32,
    ping: Option<PingRun>,
    preroll: u64,
    spacing: u64,
    note_frames: u64,
    /// Something went out to the synth since the last block ended.
    sent_since: bool,
    /// The engine frame up to which the track keeps the engine awake.
    awake_until: u64,
    print: Option<Arc<PrintTap>>,
}

impl core::fmt::Debug for ExternalInstrument {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ExternalInstrument")
            .field("shared", &self.shared)
            .field("sample_rate", &self.sample_rate)
            .field("realtime", &self.realtime)
            .finish_non_exhaustive()
    }
}

impl ExternalInstrument {
    /// A processor on `port`, run by `shared`'s settings.
    #[must_use]
    pub fn new(shared: Arc<ExternalShared>, port: Box<dyn ExternalPort>) -> Self {
        // A ping asked for before this instance existed (a recompile while it was pending) is
        // still this track's to run.
        let requests = shared.ping_requests.load(Ordering::Acquire);
        let ping_seen = if shared.ping_state.load(Ordering::Acquire) == PING_RUNNING {
            requests.wrapping_sub(1)
        } else {
            requests
        };
        Self {
            shared,
            port,
            sample_rate: 48_000.0,
            realtime: false,
            scratch: [Vec::new(), Vec::new()],
            held: 0,
            held_port: 0,
            held_channel: 0,
            next_frame: 0,
            ping_seen,
            ping: None,
            preroll: 0,
            spacing: 1,
            note_frames: 1,
            sent_since: false,
            awake_until: 0,
            print: None,
        }
    }

    /// Records the return into `tap` while it is armed and the transport rolls (see
    /// [`PrintTap`]). Give every instance of the track the same tap.
    #[must_use]
    pub fn with_print_tap(mut self, tap: Arc<PrintTap>) -> Self {
        self.print = Some(tap);
        self
    }

    /// Frames the track stays awake after its last activity: its offset plus the return tail.
    fn awake_window(&self) -> u64 {
        let tail = self.shared.return_tail_seconds() * self.sample_rate;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "at most half a minute of frames"
        )]
        let tail = tail.max(0.0).round() as u64;
        u64::from(self.shared.offset_frames(self.sample_rate)) + tail
    }

    fn send(&mut self, port: u16, frame: u64, host_time_ns: u64, (bytes, len): Short) {
        let message = ExternalMidi {
            port,
            frame,
            host_time_ns,
            bytes,
            len,
        };
        self.sent_since = true;
        if self.port.send_midi(message) {
            self.shared.sent.fetch_add(1, Ordering::Relaxed);
        } else {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Ends every held note on the port and channel it started on.
    fn release_held(&mut self, frame: u64, host_time_ns: u64) {
        let (port, ch) = (self.held_port, self.held_channel);
        while self.held != 0 {
            let key = self.held.trailing_zeros();
            self.held &= !(1u128 << key);
            #[allow(clippy::cast_possible_truncation, reason = "a key below 128")]
            let key = key as u8;
            self.send(port, frame, host_time_ns, ([0x80 | ch, key, 0], 3));
        }
    }

    fn track_held(&mut self, (bytes, _): Short) {
        let key = u32::from(bytes[1] & 0x7f);
        match bytes[0] & 0xf0 {
            0x90 if bytes[2] > 0 => self.held |= 1u128 << key,
            0x80 | 0x90 => self.held &= !(1u128 << key),
            _ => {}
        }
    }

    fn host_ns(&self, base: u64, offset: u64) -> u64 {
        if base == 0 {
            return 0;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a block of frames in nanoseconds"
        )]
        let ns = (offset as f64 * 1.0e9 / self.sample_rate) as u64;
        base.saturating_add(ns)
    }

    /// Sends the ping notes that fall in `first..first + frames`.
    fn ping_notes(&mut self, run: &PingRun, first: u64, frames: u64, host: u64) {
        let (port, ch) = (self.held_port, self.held_channel);
        for k in 0..PING_NOTES as u64 {
            let on = run.start + self.preroll + k * self.spacing;
            for (at, message) in [
                (on, ([0x90 | ch, run.key, run.velocity], 3)),
                (on + self.note_frames, ([0x80 | ch, run.key, 0], 3)),
            ] {
                if (first..first + frames).contains(&at) {
                    let ns = self.host_ns(host, at - first);
                    self.send(port, at, ns, message);
                }
            }
        }
    }

    /// Looks for each ping note's sound in the block's return (`scratch`, `frames` long).
    fn ping_listen(&self, run: &mut PingRun, first: u64, frames: usize) {
        let [left, right] = &self.scratch;
        for (i, (l, r)) in left[..frames].iter().zip(&right[..frames]).enumerate() {
            let at = first + i as u64 - run.start;
            let level = l.abs().max(r.abs());
            if at < self.preroll {
                run.floor = run.floor.max(level);
                continue;
            }
            let floor = run.floor;
            let threshold = *run
                .threshold
                .get_or_insert_with(|| (floor * PING_NOISE_MARGIN).max(PING_MIN_LEVEL));
            let since = at - self.preroll;
            let k = usize::try_from(since / self.spacing).unwrap_or(usize::MAX);
            if k < PING_NOTES && run.found[k].is_none() && level > threshold {
                run.found[k] = u32::try_from(since % self.spacing).ok();
            }
        }
    }

    fn ping_end(&self) -> u64 {
        self.preroll + PING_NOTES as u64 * self.spacing
    }
}

impl Processor for ExternalInstrument {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.sample_rate = if info.sample_rate.is_finite() && info.sample_rate > 0.0 {
            info.sample_rate
        } else {
            48_000.0
        };
        self.realtime = info.mode == ProcessMode::Realtime;
        let frames = usize::try_from(info.max_block_frames.max(1)).unwrap_or(1);
        self.scratch = [vec![0.0; frames], vec![0.0; frames]];
        let rate = self.sample_rate;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "fractions of a second at an audio rate"
        )]
        let to_frames = |s: f64| ((s * rate).round() as u64).max(1);
        self.preroll = to_frames(PING_PREROLL_SECONDS);
        self.spacing = to_frames(PING_SPACING_SECONDS);
        self.note_frames = to_frames(PING_NOTE_SECONDS);
        let status = if self.realtime {
            ExternalStatus::Ready
        } else {
            ExternalStatus::RealtimeRenderRequired
        };
        self.shared.status.store(status.code(), Ordering::Relaxed);
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        if !self.realtime {
            // Hardware cannot follow an offline render: nothing goes out, silence comes back.
            ctx.main.fill(0.0);
            self.shared.status.store(
                ExternalStatus::RealtimeRenderRequired.code(),
                Ordering::Relaxed,
            );
            if self.shared.ping_requests.load(Ordering::Acquire) != self.ping_seen {
                self.ping_seen = self.shared.ping_requests.load(Ordering::Acquire);
                self.shared
                    .ping_state
                    .store(PING_OFFLINE, Ordering::Release);
            }
            return ProcessStatus::Continue;
        }
        let first = ctx.transport.continuous_frames;
        let host = ctx.transport.host_time_ns;
        self.next_frame = first + u64::from(ctx.frames);
        let port = self.shared.midi_port.load(Ordering::Relaxed);
        let channel = self.shared.midi_channel.load(Ordering::Relaxed);
        if (port, channel) != (self.held_port, self.held_channel) {
            // Moved to another port or channel: the notes held on the old one end there.
            self.release_held(first, host);
            self.held_port = port;
            self.held_channel = channel;
        }

        // A new ping request: held notes end, the track goes quiet while it runs.
        let requests = self.shared.ping_requests.load(Ordering::Acquire);
        if requests != self.ping_seen {
            self.ping_seen = requests;
            self.release_held(first, host);
            let note = self.shared.ping_note.load(Ordering::Relaxed);
            #[allow(clippy::cast_possible_truncation, reason = "two packed bytes")]
            let (key, velocity) = ((note >> 8) as u8, note as u8);
            self.ping = Some(PingRun {
                start: first,
                floor: 0.0,
                threshold: None,
                key,
                velocity,
                found: [None; PING_NOTES],
                saw_no_return: false,
            });
        }

        // The track's MIDI, sample-accurate (held back during a ping, except releases).
        let mut messages = [([0u8; 3], 0u8); 3];
        // Channel mode messages (CC 120..=127) go out once per block: the transport's "all notes
        // off" on every source channel lands on the one output channel.
        let mut modes_sent = 0u8;
        for event in ctx.events_in {
            let n = to_midi1(&event.body, channel, &mut messages);
            let at = first + u64::from(event.frame);
            let ns = self.host_ns(host, u64::from(event.frame));
            for &message in &messages[..n] {
                let release = message.0[0] & 0xf0 == 0x80;
                if self.ping.is_some() && !release {
                    continue;
                }
                if message.0[0] & 0xf0 == 0xb0 && message.0[1] >= 120 {
                    let bit = 1u8 << (message.0[1] - 120);
                    if modes_sent & bit != 0 {
                        continue;
                    }
                    modes_sent |= bit;
                }
                self.track_held(message);
                self.send(port, at, ns, message);
            }
        }
        let mut run = self.ping;
        // Muted for the whole block a ping ran in, its last one included.
        let muted = run.is_some();
        if let Some(run) = &run {
            self.ping_notes(run, first, u64::from(ctx.frames), host);
        }

        // The return.
        let left = self.shared.return_left.load(Ordering::Relaxed);
        let right = u16::try_from(self.shared.return_right.load(Ordering::Relaxed)).unwrap_or(left);
        let fits = frames <= self.scratch[0].len();
        let got = fits && {
            let [l, r] = &mut self.scratch;
            let a = self.port.read_return(left, first, &mut l[..frames]);
            let b = self.port.read_return(right, first, &mut r[..frames]);
            a && b
        };
        if !got && fits {
            self.scratch[0][..frames].fill(0.0);
            self.scratch[1][..frames].fill(0.0);
        }
        let mut peak = 0.0f32;
        if fits {
            for s in self.scratch[0][..frames]
                .iter()
                .chain(&self.scratch[1][..frames])
            {
                peak = peak.max(s.abs());
            }
        }
        self.shared.return_peak.store(peak, Ordering::Relaxed);

        if let Some(r) = &mut run {
            if !got {
                r.saw_no_return = true;
            }
            if fits {
                self.ping_listen(r, first, frames);
            }
            if self.next_frame >= r.start + self.ping_end() {
                for (slot, found) in self.shared.ping_delays.iter().zip(r.found) {
                    slot.store(found.map_or(-1, i64::from), Ordering::Relaxed);
                }
                self.shared.ping_floor.store(r.floor, Ordering::Relaxed);
                let state = if r.saw_no_return {
                    PING_NO_RETURN
                } else {
                    PING_DONE
                };
                self.shared.ping_state.store(state, Ordering::Release);
                run = None;
            }
        }
        self.ping = run;

        let status = if self.ping.is_some() {
            ExternalStatus::Pinging
        } else if !got {
            ExternalStatus::NoReturn
        } else if !self.port.midi_output_present(port) {
            ExternalStatus::NoMidiOutput
        } else {
            ExternalStatus::Ready
        };
        self.shared.status.store(status.code(), Ordering::Relaxed);

        // The print tap takes the return as the chain gets it, with the position it was heard
        // at and the offset it is late by.
        if let Some(tap) = &self.print
            && ctx.transport.playing
            && fits
        {
            let silent = muted || !got;
            if silent {
                self.scratch[0][..frames].fill(0.0);
                self.scratch[1][..frames].fill(0.0);
            }
            tap.write(
                ctx.transport.position.0,
                self.shared.offset_frames(self.sample_rate),
                &self.scratch[0][..frames],
                &self.scratch[1][..frames],
            );
        }

        // Awake: activity in this block extends the window; inside it the wake flag stays up.
        if core::mem::take(&mut self.sent_since)
            || ctx.transport.playing
            || self.held != 0
            || self.ping.is_some()
        {
            self.awake_until = self.next_frame + self.awake_window();
        }
        if self.next_frame < self.awake_until {
            self.shared.wake.store(true, Ordering::Release);
        }
        self.shared
            .processed_until
            .store(self.next_frame, Ordering::Relaxed);

        // Into the track's chain (muted while a ping runs).
        let channels = ctx.main.num_channels();
        for ch in 0..channels {
            let out = ctx.main.channel_mut(ch);
            if muted || !got {
                out.fill(0.0);
            } else {
                let source = &self.scratch[ch.min(1)][..frames];
                for (o, s) in out.iter_mut().zip(source) {
                    *o = *s;
                }
            }
        }
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        // A locate or a stop: nothing may hang on the synth. The note-offs count as activity:
        // the release on the return keeps the engine awake (next block).
        self.release_held(self.next_frame, 0);
        if core::mem::take(&mut self.sent_since) && self.realtime {
            self.awake_until = self.next_frame + self.awake_window();
            self.shared.wake.store(true, Ordering::Release);
        }
    }

    fn release(&mut self) {
        self.release_held(self.next_frame, 0);
    }

    fn latency_frames(&self) -> u32 {
        if self.realtime {
            self.shared.offset_frames(self.sample_rate)
        } else {
            0
        }
    }

    fn tail(&self) -> Tail {
        if self.realtime {
            Tail::Frames(u32::try_from(self.awake_window()).unwrap_or(u32::MAX))
        } else {
            Tail::None
        }
    }
}

/// Lines a real-time print of an external track up with the timeline: frame `i` of `capture`
/// was heard at transport position `first_position + i` and is `latency_frames` late there
/// (the plan's [`latency_frames`](crate::SessionPlan::latency_frames) for a capture of the
/// output, the track's offset for a capture of the track before the output's compensation).
/// Frame `t` of the result is timeline frame `t`; positions the capture did not cover are
/// silent. Control thread (allocates). Play the result as the track's
/// [`FrozenTrack`](crate::session::FrozenTrack).
#[must_use]
pub fn align_print(capture: [&[f32]; 2], first_position: i64, latency_frames: u32) -> AudioBuffer {
    let len = capture[0].len().min(capture[1].len());
    let shift = first_position - i64::from(latency_frames);
    let end = usize::try_from(shift + i64::try_from(len).unwrap_or(0)).unwrap_or(0);
    let mut out = AudioBuffer::new(2, end);
    for (ch, source) in capture.iter().enumerate() {
        let dest = out.channel_mut(ch);
        for (i, s) in source[..len].iter().enumerate() {
            let Ok(t) = usize::try_from(shift + i64::try_from(i).unwrap_or(0)) else {
                continue;
            };
            if let Some(d) = dest.get_mut(t) {
                *d = *s;
            }
        }
    }
    out
}

/// How a session with external instrument tracks exports ([`export_mode`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalExport {
    /// Every external track plays a print (or there is none): an offline render is exact.
    Offline,
    /// These external tracks have no print: render in real time through the device, or print
    /// them first.
    NeedsRealtime(Vec<TrackId>),
}

/// Whether `desc` can export offline, given the ids of its external instrument tracks (the
/// project knows them; the session only sees an instrument): a track that is in the session,
/// not muted and not playing a freeze render needs the hardware, so a real-time render.
#[must_use]
pub fn export_mode(desc: &SessionDesc, external: &[TrackId]) -> ExternalExport {
    let live: Vec<TrackId> = desc
        .tracks
        .iter()
        .filter(|t| external.contains(&t.id) && !t.mute)
        .filter(|t| t.frozen.is_none() || desc.freeze_breaks_link(t.id))
        .map(|t| t.id)
        .collect();
    if live.is_empty() {
        ExternalExport::Offline
    } else {
        ExternalExport::NeedsRealtime(live)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact copied samples")]
    use super::*;

    #[test]
    fn offset_is_measured_plus_manual_within_limits() {
        let c = |measured, ms| ExternalInstrumentConfig {
            measured_offset_frames: measured,
            manual_offset_ms: ms,
            ..ExternalInstrumentConfig::default()
        };
        assert_eq!(c(600, 0.0).offset_frames(48_000.0), 600);
        assert_eq!(c(600, 2.5).offset_frames(48_000.0), 720);
        assert_eq!(c(600, -1.0).offset_frames(48_000.0), 552);
        assert_eq!(c(100, -10.0).offset_frames(48_000.0), 0);
        assert_eq!(c(600, 9_999.0).offset_frames(48_000.0), 24_600);
        assert_eq!(c(47_000, 500.0).offset_frames(48_000.0), 48_000);
        assert_eq!(c(600, f64::NAN).offset_frames(48_000.0), 600);
        assert_eq!(c(441, 1.0).offset_frames(44_100.0), 485);
    }

    #[test]
    fn ping_analysis_takes_the_median_and_rejects_disagreement() {
        let ok = analyse_ping(&[Some(600), Some(601), Some(600), Some(599)], 48_000.0);
        assert_eq!(
            ok,
            Ok(PingMeasure {
                offset_frames: 600,
                found: 4,
                spread_frames: 2
            })
        );
        assert_eq!(
            analyse_ping(&[Some(600), None, Some(600), Some(600)], 48_000.0)
                .map(|m| m.offset_frames),
            Ok(600)
        );
        assert_eq!(
            analyse_ping(&[None; 4], 48_000.0),
            Err(PingError::ReturnSilent)
        );
        assert_eq!(
            analyse_ping(&[Some(5), None, None, Some(5)], 48_000.0),
            Err(PingError::TooFewFound { found: 2 })
        );
        assert_eq!(
            analyse_ping(&[Some(600), Some(700), Some(600), Some(600)], 48_000.0),
            Err(PingError::Inconsistent { spread_frames: 100 })
        );
    }

    #[test]
    fn events_become_midi1_on_the_output_channel() {
        let mut out = [([0u8; 3], 0u8); 3];
        let on = EventBody::NoteOn {
            channel: 3,
            key: 64,
            velocity: 1.0,
            note_id: -1,
            tuning: 0.0,
        };
        assert_eq!(to_midi1(&on, 9, &mut out), 1);
        assert_eq!(out[0], ([0x99, 64, 127], 3));
        let bend = EventBody::PitchBend {
            channel: 0,
            value: 0x8000_0000,
        };
        to_midi1(&bend, 1, &mut out);
        assert_eq!(out[0], ([0xe1, 0x00, 0x40], 3));
        let pc = EventBody::ProgramChange {
            channel: 0,
            program: 5,
            bank: Some((1, 2)),
        };
        assert_eq!(to_midi1(&pc, 2, &mut out), 3);
        assert_eq!(
            out,
            [([0xb2, 0, 1], 3), ([0xb2, 32, 2], 3), ([0xc2, 5, 0], 2)]
        );
        let raw = EventBody::Midi1 {
            bytes: [0xb5, 7, 100],
            len: 3,
        };
        to_midi1(&raw, 0, &mut out);
        assert_eq!(out[0], ([0xb0, 7, 100], 3));
        let clock = EventBody::Midi1 {
            bytes: [0xf8, 0, 0],
            len: 1,
        };
        to_midi1(&clock, 4, &mut out);
        assert_eq!(out[0], ([0xf8, 0, 0], 1));
    }

    #[test]
    fn align_print_drops_the_latency() {
        let left = [0.0, 0.0, 0.0, 1.0, 0.0];
        let right = [0.0, 0.0, 0.0, 0.5, 0.0];
        let out = align_print([&left, &right], 0, 2);
        assert_eq!(out.frames(), 3);
        assert_eq!(out.channel(0)[1], 1.0);
        assert_eq!(out.channel(1)[1], 0.5);
        let out = align_print([&left, &right], 10, 2);
        assert_eq!(out.frames(), 13);
        assert_eq!(out.channel(0)[11], 1.0);
    }
}
