//! Shared input capture: one recording of a device input that lands sample-exact against the
//! arrangement, with zero-latency monitoring (1.x: Hum to MIDI, Beatbox to Drums and the studio
//! recorder all record through it).
//!
//! Alignment: an input sample reaches the device callback after the device input latency, and
//! what the performer played along to left the callback the output latency (plus the master
//! plug-in delay) earlier. [`build`] drops that sum ([`CaptureLatency::compensation`]) from the
//! front, so frame 0 of [`CaptureAudio`] is the moment the arrangement played the start beat.
//!
//! The parts:
//!
//! 1. Control thread: [`plan_capture`] checks the request and returns the preallocated
//!    [`CaptureSession`] and a [`CapturePlan`] that says what the caller does with the
//!    transport (position, count-in, metronome, play).
//! 2. Audio thread: [`CaptureTap::process`] runs once per device callback after the block is
//!    rendered, with the raw device input. It writes the session, plays the session's own
//!    click when the arrangement does not run, and adds the monitored input to the output of
//!    the same callback (device latency only: no extra block, no plug-ins).
//! 3. Control thread: when [`CaptureSession::state`] is [`CaptureState::Finished`] (or on
//!    stop) the caller detaches the session (the engine handle's `detach_capture` switches
//!    monitoring Off, as the legacy recorder does), restores the transport and calls
//!    [`build`].
//!
//! Real-time rules: the tap never allocates, frees, locks or waits. The session's samples are
//! atomic words, so the control thread may read them while the audio thread still writes.
//! [`CaptureTap::detach`] hands the session back instead of dropping it; the caller must free
//! it off the audio thread.
//!
//! Not here: the loopback calibration (use `hyperion-audio-io`'s latency probe and pass the
//! round trip in [`CaptureLatency::calibrated_round_trip`]) and the calibration file.

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

use hyperion_core::{AudioView, AudioViewMut};
use hyperion_rt::AtomicF32;

/// Largest monitoring gain (linear).
pub const MAX_MONITOR_GAIN: f32 = 4.0;
/// Corner of the monitor tone tilt in Hz.
const TONE_HZ: f64 = 800.0;
/// "No right channel" in the monitor's channel words.
const MONO: u32 = u32::MAX;
/// "No playhead seen yet".
const NO_PLAYHEAD: i64 = i64::MIN;

/// When the captured input is heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MonitoringMode {
    /// Never.
    Off,
    /// Always.
    On,
    /// During count-in and recording of the attached session.
    #[default]
    Auto,
}

impl MonitoringMode {
    const fn code(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::On => 1,
            Self::Auto => 2,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::On,
            2 => Self::Auto,
            _ => Self::Off,
        }
    }
}

/// Latencies of the running device setup, in frames.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureLatency {
    /// Device sample rate.
    pub sample_rate: f64,
    /// Device block size.
    pub block_frames: u32,
    /// Reported device input latency.
    pub device_input: u32,
    /// Reported device output latency.
    pub device_output: u32,
    /// Master plug-in delay.
    pub plugin: u32,
    /// Loopback-measured round trip; replaces the reported device latencies.
    pub calibrated_round_trip: Option<u32>,
}

impl Default for CaptureLatency {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            block_frames: 512,
            device_input: 0,
            device_output: 0,
            plugin: 0,
            calibrated_round_trip: None,
        }
    }
}

/// What to tell the user about monitoring latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyAdvice {
    /// The setup is fine.
    None,
    /// Already on a low-latency driver: choose a buffer of 128 frames or less, or use the
    /// interface's direct monitoring.
    SmallerBuffer,
    /// Use WASAPI Exclusive with a buffer of 128 frames or less, or direct monitoring.
    LowLatencyDriver,
}

impl CaptureLatency {
    /// Input to output round trip: the calibrated value, or the reported device latencies.
    #[must_use]
    pub fn round_trip(&self) -> u32 {
        self.calibrated_round_trip
            .unwrap_or_else(|| self.device_input.saturating_add(self.device_output))
    }

    /// Frames dropped from the front of a recording: round trip plus master plug-in delay.
    #[must_use]
    pub fn compensation(&self) -> u32 {
        self.round_trip().saturating_add(self.plugin)
    }

    /// [`compensation`](Self::compensation) in milliseconds.
    #[must_use]
    pub fn compensation_ms(&self) -> f64 {
        f64::from(self.compensation()) * 1000.0 / self.sample_rate.max(1.0)
    }

    /// What the performer hears through zero-latency monitoring, in milliseconds.
    #[must_use]
    pub fn monitor_ms(&self) -> f64 {
        f64::from(self.round_trip()) * 1000.0 / self.sample_rate.max(1.0)
    }

    /// Advice for the driver type `device_type` (for example `"WASAPI Shared"`): none when
    /// monitoring is at most 12 ms with a block of at most 256 frames.
    #[must_use]
    pub fn advice(&self, device_type: &str) -> LatencyAdvice {
        if self.monitor_ms() <= 12.0 && self.block_frames <= 256 {
            return LatencyAdvice::None;
        }
        let kind = device_type.to_ascii_lowercase();
        if ["exclusive", "coreaudio", "jack"]
            .iter()
            .any(|name| kind.contains(name))
        {
            LatencyAdvice::SmallerBuffer
        } else {
            LatencyAdvice::LowLatencyDriver
        }
    }
}

/// Key of a device setup, `type|name|rate|block`: calibrations are stored per setup.
#[must_use]
pub fn device_key(
    type_name: &str,
    device_name: &str,
    sample_rate: f64,
    block_frames: u32,
) -> String {
    format!(
        "{type_name}|{device_name}|{:.0}|{block_frames}",
        sample_rate.round()
    )
}

/// One capture request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureOptions {
    /// Device input channel (the left one of a stereo input).
    pub input_left: u16,
    /// Right device input channel; `None` records mono.
    pub input_right: Option<u16>,
    /// Play the project while recording.
    pub play_arrangement: bool,
    /// Count-in before recording, in bars.
    pub count_in_bars: u32,
    /// Click during count-in and recording.
    pub metronome: bool,
    /// Record the loop once, then stop.
    pub loop_only: bool,
    /// Start beat; `None` is the playhead (with `loop_only`: the loop start).
    pub start_beat: Option<f64>,
    /// Longest recording in seconds (clamped to `1..=3600`); the memory is taken up front.
    pub max_seconds: f64,
    /// Monitoring during the capture.
    pub monitoring: MonitoringMode,
    /// Monitoring level.
    pub monitor_gain: f32,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            input_left: 0,
            input_right: Some(1),
            play_arrangement: true,
            count_in_bars: 0,
            metronome: true,
            loop_only: false,
            start_beat: None,
            max_seconds: 300.0,
            monitoring: MonitoringMode::Auto,
            monitor_gain: 1.0,
        }
    }
}

/// What the transport is doing when a capture starts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportFacts {
    /// The arrangement is playing.
    pub playing: bool,
    /// Playhead in beats.
    pub beat: f64,
    /// Tempo at the playhead.
    pub bpm: f64,
    /// Time signature numerator.
    pub beats_per_bar: u32,
    /// Loop start and end in beats when the loop is on.
    pub loop_beats: Option<(f64, f64)>,
}

/// Why a capture did not start or gave nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureError {
    /// No audio input, or the requested channel is not open.
    NoInput,
    /// `loop_only` without a loop.
    NoLoop,
    /// Another session is attached.
    Busy,
    /// Nothing was recorded.
    NothingRecorded,
}

impl core::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::NoInput => "no audio input",
            Self::NoLoop => "no loop to record inside",
            Self::Busy => "a recording is already running",
            Self::NothingRecorded => "nothing was recorded",
        })
    }
}

impl std::error::Error for CaptureError {}

/// Where a session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureState {
    /// Attached, the arrangement does not move yet.
    Waiting,
    /// Count-in runs.
    CountIn,
    /// Recording.
    Recording,
    /// Done: target reached or memory full.
    Finished,
}

/// How a session's clock runs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Clock {
    /// Records while the arrangement rolls; with a loop end (timeline frame) it stops there
    /// plus the latency tail.
    Transport { loop_end: Option<i64> },
    /// Own clock from the first callback.
    Own {
        count_in: i64,
        target: Option<i64>,
        frames_per_beat: f64,
        sample_rate: f64,
        beats_per_bar: u32,
        click: bool,
    },
}

/// One recording: its plan, its preallocated samples and what the audio thread reports.
#[derive(Debug)]
pub struct CaptureSession {
    audio: [Box<[AtomicU32]>; 2],
    left: u16,
    right: Option<u16>,
    clock: Clock,
    tail: i64,
    state: AtomicU8,
    written: AtomicUsize,
    first_playhead: AtomicI64,
    peak: AtomicF32,
    live_peak: AtomicF32,
    missed_blocks: AtomicU32,
    full: AtomicBool,
}

impl CaptureSession {
    fn new(capacity: usize, left: u16, right: Option<u16>, clock: Clock, tail: i64) -> Self {
        let channel = || {
            (0..capacity)
                .map(|_| AtomicU32::new(0))
                .collect::<Box<[_]>>()
        };
        Self {
            audio: [channel(), channel()],
            left,
            right,
            clock,
            tail,
            state: AtomicU8::new(0),
            written: AtomicUsize::new(0),
            first_playhead: AtomicI64::new(NO_PLAYHEAD),
            peak: AtomicF32::new(0.0),
            live_peak: AtomicF32::new(0.0),
            missed_blocks: AtomicU32::new(0),
            full: AtomicBool::new(false),
        }
    }

    /// Frames the session can hold.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.audio[0].len()
    }

    /// Where the session is.
    #[must_use]
    pub fn state(&self) -> CaptureState {
        match self.state.load(Ordering::Acquire) {
            1 => CaptureState::CountIn,
            2 => CaptureState::Recording,
            3 => CaptureState::Finished,
            _ => CaptureState::Waiting,
        }
    }

    fn set_state(&self, state: CaptureState) {
        let code = match state {
            CaptureState::Waiting => 0,
            CaptureState::CountIn => 1,
            CaptureState::Recording => 2,
            CaptureState::Finished => 3,
        };
        self.state.store(code, Ordering::Release);
    }

    /// Frames written so far (count-in and latency lead included).
    #[must_use]
    pub fn written(&self) -> usize {
        self.written.load(Ordering::Acquire)
    }

    /// Seconds recorded so far, the session's own count-in left out.
    #[must_use]
    pub fn recorded_seconds(&self, sample_rate: f64) -> f64 {
        let skip = match self.clock {
            Clock::Transport { .. } => 0,
            Clock::Own { count_in, .. } => usize::try_from(count_in).unwrap_or(0),
        };
        #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
        let frames = self.written().saturating_sub(skip) as f64;
        frames / sample_rate.max(1.0)
    }

    /// Highest input peak so far.
    #[must_use]
    pub fn input_peak(&self) -> f32 {
        self.peak.load(Ordering::Relaxed)
    }

    /// Peak since the last call (a live level meter).
    pub fn take_peak(&self) -> f32 {
        self.live_peak.swap(0.0, Ordering::Relaxed)
    }

    /// Callbacks skipped because the engine did not render them (the arrangement stood still).
    #[must_use]
    pub fn missed_blocks(&self) -> u32 {
        self.missed_blocks.load(Ordering::Relaxed)
    }

    /// The recording ran into its maximum length.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }

    /// The device input channels the session records.
    #[must_use]
    pub fn inputs(&self) -> (u16, Option<u16>) {
        (self.left, self.right)
    }

    fn sample(&self, channel: usize, frame: usize) -> f32 {
        self.audio
            .get(channel)
            .and_then(|c| c.get(frame))
            .map_or(0.0, |s| f32::from_bits(s.load(Ordering::Relaxed)))
    }
}

/// What the caller does around a session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapturePlan {
    /// Timeline frame of the start beat; `None` joins the running arrangement (the first
    /// recorded callback is the start). `Some(0)` on the session's own clock.
    pub start_sample: Option<i64>,
    /// Start beat as requested; for a joined recording [`CaptureAudio::start_sample`] replaces
    /// it.
    pub start_beat: f64,
    /// Loop length in frames with `loop_only`.
    pub loop_frames: Option<i64>,
    /// The caller starts the transport: remember the metronome switch, set it to
    /// `metronome`, song mode, position `start_beat`, count in `count_in_beats`, play; and
    /// stops it and restores the metronome when the capture ends.
    pub start_transport: bool,
    /// Metronome switch while the capture runs (with `start_transport`).
    pub metronome: bool,
    /// Count-in length in beats.
    pub count_in_beats: u32,
    /// Monitoring to set on the tap's [`CaptureMonitor`] after attaching.
    pub monitoring: MonitoringMode,
    /// Monitoring level.
    pub monitor_gain: f32,
    /// Latency the plan was made with.
    pub latency: CaptureLatency,
}

/// Checks a request and prepares its session. `input_channels` is the number of open device
/// inputs (`None` when unknown); `beats_to_frames` maps a beat to its timeline frame.
///
/// Not real-time safe (allocates the recording memory).
///
/// # Errors
/// [`CaptureError::NoInput`] when no input is open or `input_left` is not one of them,
/// [`CaptureError::NoLoop`] for `loop_only` without a loop.
pub fn plan_capture(
    options: &CaptureOptions,
    latency: &CaptureLatency,
    transport: &TransportFacts,
    input_channels: Option<u32>,
    beats_to_frames: impl Fn(f64) -> i64,
) -> Result<(Arc<CaptureSession>, CapturePlan), CaptureError> {
    if input_channels.is_some_and(|n| n == 0 || u32::from(options.input_left) >= n) {
        return Err(CaptureError::NoInput);
    }
    let loop_beats = transport.loop_beats.filter(|(start, end)| end > start);
    if options.loop_only && loop_beats.is_none() {
        return Err(CaptureError::NoLoop);
    }
    let rate = latency.sample_rate.max(1.0);
    let bpm = transport.bpm.max(1.0);
    let beats_per_bar = transport.beats_per_bar.max(1);
    let count_in_beats = options.count_in_bars.saturating_mul(beats_per_bar);
    let compensation = i64::from(latency.compensation());
    let loop_only = if options.loop_only { loop_beats } else { None };
    let loop_frames = loop_only.map(|(start, end)| beats_to_frames(end) - beats_to_frames(start));

    let count_in_seconds = f64::from(count_in_beats) * 60.0 / bpm;
    let seconds = options.max_seconds.clamp(1.0, 3600.0) + count_in_seconds + 1.0;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "at most 3600 s plus a count-in of frames, positive"
    )]
    let capacity = ((seconds * rate).ceil() as usize)
        .saturating_add(usize::try_from(compensation).unwrap_or(0));

    let (clock, start_sample, start_beat) = if options.play_arrangement {
        let (start_sample, start_beat) = if transport.playing {
            (None, transport.beat)
        } else {
            let beat = options
                .start_beat
                .filter(|b| *b >= 0.0)
                .or(loop_only.map(|(start, _)| start))
                .unwrap_or(transport.beat);
            (Some(beats_to_frames(beat)), beat)
        };
        let loop_end = loop_only.map(|(_, end)| beats_to_frames(end));
        (Clock::Transport { loop_end }, start_sample, start_beat)
    } else {
        let frames_per_beat = rate * 60.0 / bpm;
        #[allow(clippy::cast_possible_truncation, reason = "a count-in of frames")]
        let count_in = (f64::from(count_in_beats) * frames_per_beat).round() as i64;
        let target = loop_frames
            .filter(|frames| *frames > 0)
            .map(|frames| count_in + frames + compensation);
        let clock = Clock::Own {
            count_in,
            target,
            frames_per_beat,
            sample_rate: rate,
            beats_per_bar,
            click: options.metronome,
        };
        let beat = options
            .start_beat
            .filter(|b| *b >= 0.0)
            .unwrap_or(transport.beat);
        (clock, Some(0), beat)
    };

    let session = Arc::new(CaptureSession::new(
        capacity,
        options.input_left,
        options.input_right,
        clock,
        compensation,
    ));
    let plan = CapturePlan {
        start_sample,
        start_beat,
        loop_frames,
        start_transport: options.play_arrangement && !transport.playing,
        metronome: options.metronome,
        count_in_beats,
        monitoring: options.monitoring,
        monitor_gain: options.monitor_gain,
        latency: *latency,
    };
    Ok((session, plan))
}

/// Monitoring switches, shared between the control thread and the tap.
#[derive(Debug)]
pub struct CaptureMonitor {
    mode: AtomicU8,
    gain: AtomicF32,
    tone: AtomicF32,
    left: AtomicU32,
    right: AtomicU32,
    audible: AtomicBool,
}

impl Default for CaptureMonitor {
    fn default() -> Self {
        Self {
            mode: AtomicU8::new(MonitoringMode::Off.code()),
            gain: AtomicF32::new(1.0),
            tone: AtomicF32::new(0.0),
            left: AtomicU32::new(0),
            right: AtomicU32::new(1),
            audible: AtomicBool::new(false),
        }
    }
}

impl CaptureMonitor {
    /// Sets mode, level (clamped to `0..=`[`MAX_MONITOR_GAIN`]) and the monitored input.
    pub fn set(&self, mode: MonitoringMode, gain: f32, left: u16, right: Option<u16>) {
        self.left.store(u32::from(left), Ordering::Relaxed);
        self.right
            .store(right.map_or(MONO, u32::from), Ordering::Relaxed);
        let gain = if gain.is_finite() { gain } else { 1.0 };
        self.gain
            .store(gain.clamp(0.0, MAX_MONITOR_GAIN), Ordering::Relaxed);
        self.mode.store(mode.code(), Ordering::Relaxed);
    }

    /// Switches monitoring Off and keeps the level and inputs (the end of a recording).
    pub fn switch_off(&self) {
        self.mode
            .store(MonitoringMode::Off.code(), Ordering::Relaxed);
    }

    /// Tone tilt around 800 Hz: -1 darker, 0 flat, +1 brighter.
    pub fn set_tone(&self, tone: f32) {
        let tone = if tone.is_finite() { tone } else { 0.0 };
        self.tone.store(tone.clamp(-1.0, 1.0), Ordering::Relaxed);
    }

    /// Current mode.
    #[must_use]
    pub fn mode(&self) -> MonitoringMode {
        MonitoringMode::from_code(self.mode.load(Ordering::Relaxed))
    }

    /// Current level.
    #[must_use]
    pub fn gain(&self) -> f32 {
        self.gain.load(Ordering::Relaxed)
    }

    /// The input is being heard right now.
    #[must_use]
    pub fn is_audible(&self) -> bool {
        self.audible.load(Ordering::Relaxed)
    }
}

/// What the engine knows about one device callback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureBlock {
    /// Timeline frame of the callback's first frame: the playhead before this callback, or,
    /// when the arrangement starts rolling inside the callback (a count-in ends there), the
    /// first rolling frame minus its offset in the callback. Input frame `i` of a rolling
    /// callback was played along to timeline frame `playhead + i` (before latency).
    pub playhead: i64,
    /// The arrangement advanced through this callback (count-in excluded).
    pub rolling: bool,
    /// The transport's count-in runs.
    pub counting_in: bool,
    /// Device sample rate.
    pub sample_rate: f64,
    /// False when the engine skipped this callback, so the arrangement did not move.
    pub rendered: bool,
}

/// The attached session and its audio-thread state.
#[derive(Debug)]
struct Active {
    session: Arc<CaptureSession>,
    clock: i64,
    target: Option<i64>,
}

/// The audio-thread half: captures into the attached session and monitors the input.
#[derive(Debug)]
pub struct CaptureTap {
    monitor: Arc<CaptureMonitor>,
    active: Option<Active>,
    last_gain: f32,
    low: [f32; 2],
}

impl CaptureTap {
    /// A tap that reads its monitoring switches from `monitor`.
    #[must_use]
    pub fn new(monitor: Arc<CaptureMonitor>) -> Self {
        Self {
            monitor,
            active: None,
            last_gain: 0.0,
            low: [0.0; 2],
        }
    }

    /// Attaches `session`. Real-time safe.
    ///
    /// # Errors
    /// Hands the session back when another one is attached.
    pub fn attach(&mut self, session: Arc<CaptureSession>) -> Result<(), Arc<CaptureSession>> {
        if self.active.is_some() {
            return Err(session);
        }
        self.active = Some(Active {
            session,
            clock: 0,
            target: None,
        });
        Ok(())
    }

    /// Detaches the session and hands it back; free it off the audio thread. Real-time safe.
    pub fn detach(&mut self) -> Option<Arc<CaptureSession>> {
        self.active.take().map(|active| active.session)
    }

    /// A session is attached.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.active.is_some()
    }

    /// Once per device callback, after the block is rendered: `input` is the raw device input,
    /// `output` the rendered device output (click and monitored input are added to it).
    /// Real-time safe.
    pub fn process(
        &mut self,
        input: &AudioView<'_>,
        output: &mut AudioViewMut<'_>,
        block: &CaptureBlock,
    ) {
        let frames = output.frames();
        if frames > 0
            && let Some(active) = self.active.as_mut()
        {
            capture(active, input, output, frames, block);
        }
        self.monitor(input, output, frames, block.sample_rate);
    }

    fn monitor(
        &mut self,
        input: &AudioView<'_>,
        output: &mut AudioViewMut<'_>,
        frames: usize,
        sample_rate: f64,
    ) {
        let on = match self.monitor.mode() {
            MonitoringMode::Off => false,
            MonitoringMode::On => true,
            MonitoringMode::Auto => self.active.as_ref().is_some_and(|active| {
                matches!(
                    active.session.state(),
                    CaptureState::CountIn | CaptureState::Recording
                )
            }),
        };
        let target = if on { self.monitor.gain() } else { 0.0 };
        let from = self.last_gain;
        self.last_gain = target;
        self.monitor.audible.store(target > 0.0, Ordering::Relaxed);
        if from <= 0.0 && target <= 0.0 {
            self.low = [0.0; 2];
            return;
        }
        if frames == 0 {
            return;
        }
        let left = channel(input, self.monitor.left.load(Ordering::Relaxed), frames);
        let right = match self.monitor.right.load(Ordering::Relaxed) {
            MONO => left,
            index => channel(input, index, frames),
        };
        let tone = self.monitor.tone.load(Ordering::Relaxed);
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a filter coefficient below 1"
        )]
        let a = (-core::f64::consts::TAU * TONE_HZ / sample_rate.max(8000.0)).exp() as f32;
        #[allow(clippy::cast_precision_loss, reason = "block sizes far below 2^24")]
        let step = (target - from) / frames as f32;
        for c in 0..output.num_channels().min(2) {
            let source = if c == 0 {
                left.or(right)
            } else {
                right.or(left)
            };
            let Some(source) = source else {
                return;
            };
            let mut low = self.low[c];
            let mut gain = from;
            for (out, &x) in output.channel_mut(c).iter_mut().zip(source) {
                // Ramp across the block so switching monitoring never clicks.
                gain += step;
                let mut x = x;
                if tone != 0.0 {
                    low = x + a * (low - x);
                    x += if tone > 0.0 {
                        tone * (x - low)
                    } else {
                        tone * (x - low) * 0.8
                    };
                }
                *out += gain * x;
            }
            self.low[c] = low;
        }
    }
}

/// The first `frames` samples of device input channel `index`, if it is there.
fn channel<'a>(input: &AudioView<'a>, index: u32, frames: usize) -> Option<&'a [f32]> {
    input
        .get_channel(usize::try_from(index).ok()?)
        .and_then(|c| c.get(..frames))
}

fn capture(
    active: &mut Active,
    input: &AudioView<'_>,
    output: &mut AudioViewMut<'_>,
    frames: usize,
    block: &CaptureBlock,
) {
    let session = &*active.session;
    if session.state() == CaptureState::Finished {
        return;
    }
    let block_frames = i64::try_from(frames).unwrap_or(i64::MAX);
    match session.clock {
        Clock::Transport { loop_end } => {
            if !block.rendered {
                // The arrangement stood still for this block: recording it would shift
                // everything after it by one block.
                session.missed_blocks.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if !block.rolling {
                session.set_state(if block.counting_in {
                    CaptureState::CountIn
                } else {
                    CaptureState::Waiting
                });
                return;
            }
            if session.first_playhead.load(Ordering::Relaxed) == NO_PLAYHEAD {
                session
                    .first_playhead
                    .store(block.playhead, Ordering::Release);
                active.target = loop_end.map(|end| (end - block.playhead).max(0) + session.tail);
                session.set_state(CaptureState::Recording);
            }
        }
        Clock::Own {
            count_in,
            target,
            frames_per_beat,
            sample_rate,
            beats_per_bar,
            click,
        } => {
            if active.target.is_none() {
                active.target = target;
            }
            if click {
                own_click(
                    output,
                    active.clock,
                    frames_per_beat,
                    sample_rate,
                    beats_per_bar,
                );
            }
            active.clock += block_frames;
            session.set_state(if active.clock <= count_in {
                CaptureState::CountIn
            } else {
                CaptureState::Recording
            });
        }
    }
    let at = session.written.load(Ordering::Relaxed);
    let count = match active.target {
        Some(target) => {
            let left = target - i64::try_from(at).unwrap_or(i64::MAX);
            usize::try_from(left.clamp(0, block_frames)).unwrap_or(0)
        }
        None => frames,
    };
    write(session, input, count);
    if active.target.is_some_and(|target| {
        i64::try_from(session.written.load(Ordering::Relaxed)).unwrap_or(i64::MAX) >= target
    }) {
        session.set_state(CaptureState::Finished);
    }
}

/// Appends the first `count` input frames to the session.
fn write(session: &CaptureSession, input: &AudioView<'_>, count: usize) {
    if count == 0 {
        return;
    }
    let at = session.written.load(Ordering::Relaxed);
    let room = session.capacity().saturating_sub(at);
    if room == 0 {
        session.full.store(true, Ordering::Relaxed);
        session.set_state(CaptureState::Finished);
        return;
    }
    let count = count.min(room);
    let left = channel(input, u32::from(session.left), count);
    let right = match session.right {
        Some(index) => channel(input, u32::from(index), count),
        None => left,
    };
    let mut peak = 0.0f32;
    for (store, source) in session.audio.iter().zip([left, right]) {
        let Some(store) = store.get(at..at + count) else {
            continue;
        };
        match source {
            Some(source) => {
                for (slot, &x) in store.iter().zip(source) {
                    slot.store(x.to_bits(), Ordering::Relaxed);
                    peak = peak.max(x.abs());
                }
            }
            None => {
                for slot in store {
                    slot.store(0, Ordering::Relaxed);
                }
            }
        }
    }
    if peak > session.peak.load(Ordering::Relaxed) {
        session.peak.store(peak, Ordering::Relaxed);
    }
    if peak > session.live_peak.load(Ordering::Relaxed) {
        session.live_peak.store(peak, Ordering::Relaxed);
    }
    session.written.store(at + count, Ordering::Release);
    if at + count >= session.capacity() {
        session.full.store(true, Ordering::Relaxed);
        session.set_state(CaptureState::Finished);
    }
}

/// The session's own metronome: a 60 ms decaying sine on every beat (1760 Hz at 0.45 on the
/// bar, 1320 Hz at 0.3 elsewhere), added to every output channel.
fn own_click(
    output: &mut AudioViewMut<'_>,
    clock: i64,
    frames_per_beat: f64,
    sample_rate: f64,
    beats_per_bar: u32,
) {
    let per_beat = frames_per_beat.max(1.0);
    #[allow(clippy::cast_possible_truncation, reason = "a click length of frames")]
    let length = ((per_beat * 0.06) as i64).max(1);
    let bar = i64::from(beats_per_bar.max(1));
    for i in 0..output.frames() {
        let position = clock + i64::try_from(i).unwrap_or(0);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "stream positions far below 2^52"
        )]
        let (beat, offset) = {
            let beat = (position as f64 / per_beat).floor() as i64;
            (beat, position - (beat as f64 * per_beat).round() as i64)
        };
        if offset < 0 || offset >= length {
            continue;
        }
        let down = beat % bar == 0;
        #[allow(clippy::cast_precision_loss, reason = "offsets below one beat")]
        let (envelope, phase) = (
            1.0 - offset as f64 / length as f64,
            offset as f64 / sample_rate.max(1.0),
        );
        let (level, hz) = if down { (0.45, 1760.0) } else { (0.3, 1320.0) };
        #[allow(clippy::cast_possible_truncation, reason = "audio sample")]
        let value =
            (level * envelope * envelope * (core::f64::consts::TAU * hz * phase).sin()) as f32;
        for c in 0..output.num_channels() {
            if let Some(out) = output.channel_mut(c).get_mut(i) {
                *out += value;
            }
        }
    }
}

/// A finished, latency-compensated recording.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CaptureAudio {
    /// One or two channels of equal length; frame 0 is the start beat as played.
    pub channels: Vec<Vec<f32>>,
    /// Timeline frame of frame 0 for a recording that followed the arrangement (convert it to
    /// the start beat); `None` on the session's own clock, where the plan's start beat holds.
    pub start_sample: Option<i64>,
    /// The recording ran into its maximum length.
    pub reached_limit: bool,
    /// Callbacks the engine skipped while the session was attached.
    pub missed_blocks: u32,
}

/// Builds the compensated recording of a detached (or finished) session. A recording that
/// began after its start beat (joined late) is padded with silence at the front.
///
/// Not real-time safe (allocates).
///
/// # Errors
/// [`CaptureError::NothingRecorded`] when nothing lies behind the compensated start.
pub fn build(session: &CaptureSession, plan: &CapturePlan) -> Result<CaptureAudio, CaptureError> {
    let written = i64::try_from(session.written()).unwrap_or(i64::MAX);
    let compensation = i64::from(plan.latency.compensation());
    let (drop, start_sample) = match session.clock {
        Clock::Transport { .. } => {
            let first = session.first_playhead.load(Ordering::Acquire);
            if first == NO_PLAYHEAD || written <= 0 {
                return Err(CaptureError::NothingRecorded);
            }
            let start = plan.start_sample.unwrap_or(first);
            // Stream frame i was played along to timeline frame first + i - compensation.
            (start - first + compensation, Some(start))
        }
        Clock::Own { count_in, .. } => (count_in + compensation, None),
    };
    let mut length = written - drop;
    if let Some(frames) = plan.loop_frames.filter(|frames| *frames > 0) {
        length = length.min(frames);
    }
    if length <= 0 {
        return Err(CaptureError::NothingRecorded);
    }
    let source_start = drop.max(0);
    let target_start = (-drop).max(0);
    let count = (length - target_start).min(written - source_start).max(0);
    let (length, source_start, target_start, count) = (
        usize::try_from(length).unwrap_or(0),
        usize::try_from(source_start).unwrap_or(0),
        usize::try_from(target_start).unwrap_or(0),
        usize::try_from(count).unwrap_or(0),
    );
    let channels = (0..if session.right.is_some() { 2 } else { 1 })
        .map(|c| {
            let mut out = vec![0.0f32; length];
            for (i, slot) in out.iter_mut().skip(target_start).take(count).enumerate() {
                *slot = session.sample(c, source_start + i);
            }
            out
        })
        .collect();
    Ok(CaptureAudio {
        channels,
        start_sample,
        reached_limit: session.is_full(),
        missed_blocks: session.missed_blocks(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "tests")]

    use hyperion_core::AudioBuffer;

    use super::*;

    const RATE: f64 = 48_000.0;

    fn latency(input: u32, output: u32, plugin: u32) -> CaptureLatency {
        CaptureLatency {
            device_input: input,
            device_output: output,
            plugin,
            ..CaptureLatency::default()
        }
    }

    fn stopped(beat: f64) -> TransportFacts {
        TransportFacts {
            playing: false,
            beat,
            bpm: 120.0,
            beats_per_bar: 4,
            loop_beats: None,
        }
    }

    /// 120 bpm at 48 kHz: 24000 frames per beat.
    #[allow(clippy::cast_possible_truncation, reason = "small test values")]
    fn frames(beat: f64) -> i64 {
        (beat * 24_000.0).round() as i64
    }

    /// Runs `blocks` callbacks of `size` frames. The input is a ramp that counts stream frames
    /// from `*stream` (left) and its negative (right); returns the output's left channel.
    fn run(
        tap: &mut CaptureTap,
        stream: &mut i64,
        blocks: usize,
        size: usize,
        mut block: impl FnMut(i64) -> CaptureBlock,
    ) -> Vec<f32> {
        let mut input = AudioBuffer::new(2, size);
        let mut output = AudioBuffer::new(2, size);
        let mut heard = Vec::new();
        for _ in 0..blocks {
            for i in 0..size {
                #[allow(clippy::cast_precision_loss, reason = "small test values")]
                let value = (*stream + i64::try_from(i).unwrap()) as f32;
                input.channel_mut(0)[i] = value;
                input.channel_mut(1)[i] = -value;
            }
            output.clear();
            tap.process(&input.view(), &mut output.view_mut(), &block(*stream));
            heard.extend_from_slice(output.channel(0));
            *stream += i64::try_from(size).unwrap();
        }
        heard
    }

    fn rolling(playhead: i64) -> CaptureBlock {
        CaptureBlock {
            playhead,
            rolling: true,
            counting_in: false,
            sample_rate: RATE,
            rendered: true,
        }
    }

    #[test]
    fn latency_sums_and_advice() {
        let reported = latency(100, 200, 50);
        assert_eq!(reported.round_trip(), 300);
        assert_eq!(reported.compensation(), 350);
        assert!((reported.monitor_ms() - 6.25).abs() < 1e-9);
        let calibrated = CaptureLatency {
            calibrated_round_trip: Some(480),
            ..reported
        };
        assert_eq!(calibrated.compensation(), 530);
        assert!((calibrated.compensation_ms() - 530.0 / 48.0).abs() < 1e-9);
        // 6.25 ms but a block of 512: advice depends on the driver.
        assert_eq!(
            reported.advice("Windows Audio"),
            LatencyAdvice::LowLatencyDriver
        );
        assert_eq!(reported.advice("JACK"), LatencyAdvice::SmallerBuffer);
        assert_eq!(
            reported.advice("Windows Audio (Exclusive Mode)"),
            LatencyAdvice::SmallerBuffer
        );
        let small = CaptureLatency {
            block_frames: 128,
            ..reported
        };
        assert_eq!(small.advice("Windows Audio"), LatencyAdvice::None);
        assert_eq!(
            device_key("JACK", "Box", 44_100.0, 256),
            "JACK|Box|44100|256"
        );
    }

    #[test]
    fn plan_rejects_missing_inputs_and_loops() {
        let options = CaptureOptions {
            input_left: 2,
            ..CaptureOptions::default()
        };
        let lat = latency(0, 0, 0);
        let plan = |options: &CaptureOptions, facts: &TransportFacts, inputs| {
            plan_capture(options, &lat, facts, inputs, frames).map(|(_, plan)| plan)
        };
        assert_eq!(
            plan(&options, &stopped(0.0), Some(0)),
            Err(CaptureError::NoInput)
        );
        assert_eq!(
            plan(&options, &stopped(0.0), Some(2)),
            Err(CaptureError::NoInput)
        );
        assert!(plan(&options, &stopped(0.0), Some(3)).is_ok());
        // An unknown input count does not stop the capture.
        assert!(plan(&options, &stopped(0.0), None).is_ok());
        let looped = CaptureOptions {
            loop_only: true,
            ..CaptureOptions::default()
        };
        assert_eq!(
            plan(&looped, &stopped(0.0), None),
            Err(CaptureError::NoLoop)
        );
        let backwards = TransportFacts {
            loop_beats: Some((8.0, 8.0)),
            ..stopped(0.0)
        };
        assert_eq!(plan(&looped, &backwards, None), Err(CaptureError::NoLoop));
    }

    #[test]
    fn plan_of_a_stopped_and_a_running_arrangement() {
        let lat = latency(100, 200, 50);
        let options = CaptureOptions {
            count_in_bars: 1,
            max_seconds: 2.0,
            ..CaptureOptions::default()
        };
        let (session, plan) = plan_capture(&options, &lat, &stopped(4.0), Some(2), frames).unwrap();
        assert_eq!(plan.start_sample, Some(96_000));
        assert_eq!(plan.start_beat, 4.0);
        assert!(plan.start_transport);
        assert_eq!(plan.count_in_beats, 4);
        assert_eq!(plan.loop_frames, None);
        // 2 s + 2 s count-in + 1 s, plus the compensation.
        assert_eq!(session.capacity(), 5 * 48_000 + 350);
        assert_eq!(session.state(), CaptureState::Waiting);

        let playing = TransportFacts {
            playing: true,
            loop_beats: Some((8.0, 12.0)),
            ..stopped(6.5)
        };
        let (_, plan) = plan_capture(&options, &lat, &playing, Some(2), frames).unwrap();
        assert_eq!(plan.start_sample, None);
        assert_eq!(plan.start_beat, 6.5);
        assert!(!plan.start_transport);
        // The loop matters only with `loop_only`.
        assert_eq!(plan.loop_frames, None);

        let looped = CaptureOptions {
            loop_only: true,
            ..options
        };
        let facts = TransportFacts {
            loop_beats: Some((8.0, 12.0)),
            ..stopped(1.0)
        };
        let (_, plan) = plan_capture(&looped, &lat, &facts, Some(2), frames).unwrap();
        assert_eq!(plan.start_beat, 8.0);
        assert_eq!(plan.start_sample, Some(192_000));
        assert_eq!(plan.loop_frames, Some(96_000));
        // An explicit start beat wins over the loop start.
        let explicit = CaptureOptions {
            start_beat: Some(2.0),
            ..looped
        };
        let (_, plan) = plan_capture(&explicit, &lat, &facts, Some(2), frames).unwrap();
        assert_eq!(plan.start_beat, 2.0);
    }

    #[test]
    fn a_recording_is_shifted_by_the_latency() {
        let lat = latency(100, 200, 50);
        let options = CaptureOptions {
            max_seconds: 1.0,
            ..CaptureOptions::default()
        };
        let (session, plan) = plan_capture(&options, &lat, &stopped(1.0), Some(2), frames).unwrap();
        let mut tap = CaptureTap::new(Arc::new(CaptureMonitor::default()));
        assert!(tap.attach(session.clone()).is_ok());
        assert!(tap.attach(session.clone()).is_err());
        let mut stream = 0;
        // Two callbacks before the transport moves, two of count-in: nothing is written.
        run(&mut tap, &mut stream, 2, 256, |_| CaptureBlock {
            rolling: false,
            ..rolling(24_000)
        });
        assert_eq!(session.state(), CaptureState::Waiting);
        run(&mut tap, &mut stream, 2, 256, |_| CaptureBlock {
            rolling: false,
            counting_in: true,
            ..rolling(24_000)
        });
        assert_eq!(session.state(), CaptureState::CountIn);
        assert_eq!(session.written(), 0);
        // A callback the engine skipped is counted, not recorded.
        run(&mut tap, &mut stream, 1, 256, |_| CaptureBlock {
            rendered: false,
            ..rolling(24_000)
        });
        assert_eq!(session.missed_blocks(), 1);
        // The arrangement rolls from beat 1 (frame 24000) at stream frame 1280.
        let origin = stream;
        run(&mut tap, &mut stream, 8, 256, |s| {
            rolling(24_000 + s - origin)
        });
        assert_eq!(session.state(), CaptureState::Recording);
        assert_eq!(session.written(), 2048);
        assert!((session.recorded_seconds(RATE) - 2048.0 / RATE).abs() < 1e-12);
        assert_eq!(session.input_peak(), 3327.0);
        assert_eq!(session.take_peak(), 3327.0);
        assert_eq!(session.take_peak(), 0.0);

        let detached = tap.detach().unwrap();
        assert!(!tap.is_attached());
        let audio = build(&detached, &plan).unwrap();
        assert_eq!(audio.start_sample, Some(24_000));
        assert_eq!(audio.missed_blocks, 1);
        assert!(!audio.reached_limit);
        // 350 frames of latency are dropped: frame 0 is stream frame 1280 + 350.
        assert_eq!(audio.channels.len(), 2);
        assert_eq!(audio.channels[0].len(), 2048 - 350);
        assert_eq!(audio.channels[0][0], 1630.0);
        assert_eq!(audio.channels[1][0], -1630.0);
        assert_eq!(audio.channels[0][1697], 3327.0);
    }

    #[test]
    fn joining_a_running_arrangement_starts_at_the_first_block() {
        let lat = latency(0, 64, 0);
        let options = CaptureOptions {
            input_right: None,
            max_seconds: 1.0,
            ..CaptureOptions::default()
        };
        let facts = TransportFacts {
            playing: true,
            ..stopped(3.0)
        };
        let (session, plan) = plan_capture(&options, &lat, &facts, Some(1), frames).unwrap();
        let mut tap = CaptureTap::new(Arc::new(CaptureMonitor::default()));
        assert!(tap.attach(session.clone()).is_ok());
        let mut stream = 0;
        run(&mut tap, &mut stream, 4, 128, |s| rolling(72_500 + s));
        let audio = build(&session, &plan).unwrap();
        assert_eq!(audio.start_sample, Some(72_500));
        assert_eq!(audio.channels.len(), 1);
        assert_eq!(audio.channels[0].len(), 512 - 64);
        assert_eq!(audio.channels[0][0], 64.0);

        // A start beat ahead of the first recorded block pads the front with silence.
        let late = CapturePlan {
            start_sample: Some(72_500 - 100),
            ..plan
        };
        let audio = build(&session, &late).unwrap();
        // drop = -100 + 64 = -36: 36 frames of silence, then the stream from its start.
        assert_eq!(audio.channels[0].len(), 512 + 36);
        assert!(audio.channels[0][..36].iter().all(|s| *s == 0.0));
        assert_eq!(audio.channels[0][36], 0.0);
        assert_eq!(audio.channels[0][37], 1.0);
        assert_eq!(audio.channels[0][547], 511.0);
    }

    #[test]
    fn loop_only_stops_after_the_loop_and_its_tail() {
        let lat = latency(40, 60, 0);
        let options = CaptureOptions {
            loop_only: true,
            max_seconds: 5.0,
            ..CaptureOptions::default()
        };
        let facts = TransportFacts {
            loop_beats: Some((1.0, 1.5)),
            ..stopped(0.0)
        };
        let (session, plan) = plan_capture(&options, &lat, &facts, Some(2), frames).unwrap();
        assert_eq!(plan.loop_frames, Some(12_000));
        let mut tap = CaptureTap::new(Arc::new(CaptureMonitor::default()));
        assert!(tap.attach(session.clone()).is_ok());
        let mut stream = 0;
        run(&mut tap, &mut stream, 60, 256, |s| rolling(24_000 + s));
        // The loop's 12000 frames plus 100 of tail, then the session is done.
        assert_eq!(session.state(), CaptureState::Finished);
        assert_eq!(session.written(), 12_100);
        let audio = build(&session, &plan).unwrap();
        assert_eq!(audio.channels[0].len(), 12_000);
        assert_eq!(audio.channels[0][0], 100.0);
        assert_eq!(audio.channels[0][11_999], 12_099.0);
        assert!(!audio.reached_limit);
    }

    #[test]
    fn own_clock_counts_in_clicks_and_records() {
        let lat = latency(10, 20, 0);
        let options = CaptureOptions {
            play_arrangement: false,
            count_in_bars: 1,
            loop_only: true,
            max_seconds: 5.0,
            ..CaptureOptions::default()
        };
        let facts = TransportFacts {
            loop_beats: Some((0.0, 1.0)),
            ..stopped(2.0)
        };
        let (session, plan) = plan_capture(&options, &lat, &facts, Some(2), frames).unwrap();
        assert_eq!(plan.start_sample, Some(0));
        assert_eq!(plan.start_beat, 2.0);
        assert!(!plan.start_transport);
        let mut tap = CaptureTap::new(Arc::new(CaptureMonitor::default()));
        assert!(tap.attach(session.clone()).is_ok());
        let mut stream = 0;
        let still = |_| CaptureBlock {
            rolling: false,
            ..rolling(0)
        };
        let heard = run(&mut tap, &mut stream, 100, 480, still);
        assert_eq!(session.state(), CaptureState::CountIn);
        // The click: a bar accent at frame 0, plain beats after it, silence between them.
        let peak =
            |from: usize, to: usize| heard[from..to].iter().fold(0.0f32, |a, s| a.max(s.abs()));
        assert!(peak(0, 1440) > 0.35 && peak(0, 1440) <= 0.45);
        assert!(peak(24_000, 25_440) > 0.2 && peak(24_000, 25_440) <= 0.3);
        assert_eq!(peak(1440, 24_000), 0.0);
        assert_eq!(heard[0], 0.0);
        // Count-in of 96000 frames, one beat of loop, 30 of latency.
        let heard = run(&mut tap, &mut stream, 200, 480, still);
        assert_eq!(session.state(), CaptureState::Finished);
        assert_eq!(session.written(), 96_000 + 24_000 + 30);
        assert!((session.recorded_seconds(RATE) - 24_030.0 / RATE).abs() < 1e-12);
        // The bar after the count-in is accented again.
        assert!(heard[48_000..49_440].iter().any(|s| s.abs() > 0.35));
        let audio = build(&session, &plan).unwrap();
        assert_eq!(audio.start_sample, None);
        assert_eq!(audio.channels[0].len(), 24_000);
        assert_eq!(audio.channels[0][0], 96_030.0);

        // Without the metronome the tap adds nothing.
        let quiet = CaptureOptions {
            metronome: false,
            ..options
        };
        let (session, _) = plan_capture(&quiet, &lat, &facts, Some(2), frames).unwrap();
        assert!(tap.detach().is_some());
        assert!(tap.attach(session).is_ok());
        let heard = run(&mut tap, &mut stream, 10, 480, still);
        assert!(heard.iter().all(|s| *s == 0.0));
    }

    /// 1.x: recording on the session's own clock with a
    /// one-bar count-in and its click, the click looped back into the input through the
    /// device round trip. The count-in is left out of the take (the legacy recorder's
    /// "count-in skipped": both count in, both drop it) and the clicks of beats 1 to 3 land on
    /// their beats in the take within two samples (the click's first sample is 0).
    #[test]
    fn own_clock_clicks_land_on_their_beats_through_a_loopback() {
        // A round trip longer than a callback, as every real one is.
        let lat = latency(200, 400, 0);
        let options = CaptureOptions {
            input_right: None,
            play_arrangement: false,
            count_in_bars: 1,
            max_seconds: 5.0,
            ..CaptureOptions::default()
        };
        let (session, plan) = plan_capture(&options, &lat, &stopped(0.0), Some(1), frames).unwrap();
        assert!(!plan.start_transport);
        let mut tap = CaptureTap::new(Arc::new(CaptureMonitor::default()));
        assert!(tap.attach(session.clone()).is_ok());
        let still = CaptureBlock {
            rolling: false,
            ..rolling(0)
        };
        // What the speaker played reaches the input 600 frames later.
        let mut heard: Vec<f32> = Vec::new();
        let (mut input, mut output) = (AudioBuffer::new(1, 480), AudioBuffer::new(2, 480));
        for block in 0..400usize {
            for i in 0..480 {
                let from = (block * 480 + i).checked_sub(600);
                input.channel_mut(0)[i] = from.and_then(|f| heard.get(f)).copied().unwrap_or(0.0);
            }
            output.clear();
            tap.process(&input.view(), &mut output.view_mut(), &still);
            heard.extend_from_slice(output.channel(0));
        }
        assert!(tap.detach().is_some());
        let audio = build(&session, &plan).unwrap();
        let take = &audio.channels[0];
        // Eight beats at 24000 frames, the first four the count-in.
        assert_eq!(take.len(), 400 * 480 - 96_000 - 600);
        for beat in 0..=3usize {
            let expected = beat * 24_000;
            let onset = (expected.saturating_sub(480)..expected + 480)
                .find(|i| take[*i].abs() > 0.02)
                .unwrap();
            assert!(
                onset >= expected && onset - expected <= 2,
                "beat {beat}: {onset}"
            );
        }
    }

    #[test]
    fn a_full_session_finishes_and_says_so() {
        let lat = latency(0, 0, 0);
        let options = CaptureOptions {
            max_seconds: 1.0,
            ..CaptureOptions::default()
        };
        let facts = TransportFacts {
            playing: true,
            ..stopped(0.0)
        };
        let (session, plan) = plan_capture(&options, &lat, &facts, Some(2), frames).unwrap();
        assert_eq!(session.capacity(), 96_000);
        let mut tap = CaptureTap::new(Arc::new(CaptureMonitor::default()));
        assert!(tap.attach(session.clone()).is_ok());
        let mut stream = 0;
        run(&mut tap, &mut stream, 100, 1000, rolling);
        assert_eq!(session.state(), CaptureState::Finished);
        assert!(session.is_full());
        assert_eq!(session.written(), 96_000);
        let audio = build(&session, &plan).unwrap();
        assert!(audio.reached_limit);
        assert_eq!(audio.channels[0].len(), 96_000);

        // Nothing behind the compensated start is an error, not an empty take.
        let (empty, plan) = plan_capture(&options, &lat, &facts, Some(2), frames).unwrap();
        assert_eq!(build(&empty, &plan), Err(CaptureError::NothingRecorded));
    }

    #[test]
    fn monitoring_follows_its_mode_and_ramps() {
        let monitor = Arc::new(CaptureMonitor::default());
        let mut tap = CaptureTap::new(monitor.clone());
        let mut input = AudioBuffer::new(2, 100);
        let mut output = AudioBuffer::new(2, 100);
        input.channel_mut(0).fill(1.0);
        input.channel_mut(1).fill(-1.0);
        let mut pass = |tap: &mut CaptureTap| {
            output.clear();
            tap.process(&input.view(), &mut output.view_mut(), &rolling(0));
            (output.channel(0).to_vec(), output.channel(1).to_vec())
        };
        // Off: silence.
        let (left, _) = pass(&mut tap);
        assert!(left.iter().all(|s| *s == 0.0));
        assert!(!monitor.is_audible());
        // On: the first block ramps in, the next ones are steady.
        monitor.set(MonitoringMode::On, 0.5, 0, Some(1));
        let (left, right) = pass(&mut tap);
        assert!((left[0] - 0.005).abs() < 1e-6 && (left[99] - 0.5).abs() < 1e-6);
        assert!((right[99] + 0.5).abs() < 1e-6);
        assert!(monitor.is_audible());
        let (left, _) = pass(&mut tap);
        assert!(left.iter().all(|s| (s - 0.5).abs() < 1e-6));
        // A mono input is heard on both sides; the gain is limited to 4.
        monitor.set(MonitoringMode::On, 9.0, 1, None);
        assert_eq!(monitor.gain(), 4.0);
        pass(&mut tap);
        let (left, right) = pass(&mut tap);
        assert!(left.iter().chain(&right).all(|s| (s + 4.0).abs() < 1e-5));
        // A missing channel is not heard.
        monitor.set(MonitoringMode::On, 1.0, 7, None);
        pass(&mut tap);
        let (left, _) = pass(&mut tap);
        assert!(left.iter().all(|s| *s == 0.0));
        // Off again: one block of ramp down, then silence.
        monitor.set(MonitoringMode::Off, 1.0, 0, Some(1));
        let (left, _) = pass(&mut tap);
        assert!(left[0] > 0.9 && left[99].abs() < 1e-6);
        assert!(!monitor.is_audible());

        // Auto: heard only while a session counts in or records.
        monitor.set(MonitoringMode::Auto, 1.0, 0, Some(1));
        let (left, _) = pass(&mut tap);
        assert!(left.iter().all(|s| *s == 0.0));
        let facts = TransportFacts {
            playing: true,
            ..stopped(0.0)
        };
        let (session, _) = plan_capture(
            &CaptureOptions::default(),
            &latency(0, 0, 0),
            &facts,
            Some(2),
            frames,
        )
        .unwrap();
        assert!(tap.attach(session).is_ok());
        pass(&mut tap);
        let (left, _) = pass(&mut tap);
        assert!(left.iter().all(|s| (s - 1.0).abs() < 1e-6));
        assert!(tap.detach().is_some());
        pass(&mut tap);
        let (left, _) = pass(&mut tap);
        assert!(left.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn monitor_tone_tilts_around_its_corner() {
        let monitor = Arc::new(CaptureMonitor::default());
        let mut tap = CaptureTap::new(monitor.clone());
        monitor.set(MonitoringMode::On, 1.0, 0, None);
        // The level of a sine of `hz` heard through the monitor with `tone`.
        let mut level = |hz: f64, tone: f32| {
            monitor.set_tone(tone);
            let mut input = AudioBuffer::new(1, 4800);
            let mut output = AudioBuffer::new(2, 4800);
            for (i, s) in input.channel_mut(0).iter_mut().enumerate() {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_precision_loss,
                    reason = "small test values"
                )]
                let value = (core::f64::consts::TAU * hz * i as f64 / RATE).sin() as f32;
                *s = value;
            }
            let mut peak = 0.0f32;
            for _ in 0..3 {
                output.clear();
                tap.process(&input.view(), &mut output.view_mut(), &rolling(0));
                peak = output.channel(0)[2400..]
                    .iter()
                    .fold(0.0, |a: f32, s| a.max(s.abs()));
            }
            peak
        };
        assert!((level(3000.0, 0.0) - 1.0).abs() < 0.01);
        // Brighter lifts the highs, darker cuts them; the lows barely move.
        assert!(level(3000.0, 1.0) > 1.7);
        assert!(level(3000.0, -1.0) < 0.4);
        assert!((level(50.0, 1.0) - 1.0).abs() < 0.1);
        assert!((level(50.0, -1.0) - 1.0).abs() < 0.1);
        monitor.set_tone(f32::NAN);
        assert!((level(3000.0, f32::NAN) - 1.0).abs() < 0.01);
    }
}
