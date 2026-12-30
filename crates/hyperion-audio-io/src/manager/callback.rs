//! The engine callback outlives the streams the manager opens: every stream gets a thin
//! [`Forwarder`] that measures timing and calls the one shared callback.
//!
//! Exclusive access is enforced with a flag rather than trusted: a forwarder that finds the
//! callback in use (an old stream that has not quite stopped, which the backends do not allow,
//! or a callback that panicked inside the backend's unwind guard and never released it) writes
//! silence instead. That keeps the cell sound without a lock on the real-time path, and a
//! panicked callback stays poisoned: it is never called again.
//!
//! The owner takes the callback back with [`CallbackSlot::take`] before it lets go of the slot,
//! so the engine callback (and the processors it owns) is dropped on the owner's control thread,
//! not by whichever stream thread or handle held the last reference.
//!
//! The forwarder also feeds the Hardware Insert bridge ([`HardwareIo`]: inputs captured before
//! the engine callback, sends added after it) and adds the Audio Settings test sound
//! ([`TestToneRequest`]) to the output, like legacy's extra device callback.
//!
//! Last, [`OutputMute`] fades everything above out when the application closes, so the driver
//! holds silence however long the rest of the shutdown (and the device's own stop) takes.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use hyperion_rt::{Clock, HostTime};

use super::telemetry::CallbackTelemetry;
use crate::hwio::HardwareIo;
use crate::{AudioCallback, AudioIo};

/// The engine callback, shared by every stream the manager opens.
pub(crate) struct CallbackSlot {
    busy: AtomicBool,
    callback: UnsafeCell<Box<dyn AudioCallback>>,
}

// SAFETY: the callback is `Send`; the `busy` flag hands it to one thread at a time (acquire on
// entry, release on exit), so it is never accessed concurrently.
unsafe impl Sync for CallbackSlot {}

impl CallbackSlot {
    pub(crate) fn new(callback: Box<dyn AudioCallback>) -> Arc<Self> {
        Arc::new(Self {
            busy: AtomicBool::new(false),
            callback: UnsafeCell::new(callback),
        })
    }

    /// Takes the callback back, leaving the slot claimed for good: forwarders that are still
    /// alive write silence from then on. `None` while the callback runs or after it panicked.
    pub(crate) fn take(&self) -> Option<Box<dyn AudioCallback>> {
        if self
            .busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        // SAFETY: winning the flag grants exclusive access, and it is never released again.
        let callback = unsafe { &mut *self.callback.get() };
        Some(core::mem::replace(callback, Box::new(Released)))
    }

    /// Runs the callback, or returns `false` when it is claimed.
    fn run(&self, io: &mut AudioIo<'_>) -> bool {
        if self
            .busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        // SAFETY: winning the flag grants exclusive access until it is released below.
        let callback = unsafe { &mut *self.callback.get() };
        callback.process(io);
        self.busy.store(false, Ordering::Release);
        true
    }
}

impl core::fmt::Debug for CallbackSlot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CallbackSlot")
            .field("busy", &self.busy)
            .finish_non_exhaustive()
    }
}

/// Placeholder left in a slot whose callback was taken back (zero-sized: boxing it does not
/// allocate). Never called, since the slot stays claimed.
struct Released;

impl AudioCallback for Released {
    fn process(&mut self, io: &mut AudioIo<'_>) {
        io.output.clear();
    }
}

/// Test sound frequency: 1 kHz, the usual line-up reference tone.
pub(crate) const TEST_TONE_HZ: f64 = 1_000.0;
/// Default test sound peak: -12 dBFS, clearly audible without being loud.
pub(crate) const TEST_TONE_AMPLITUDE: f32 = 0.25;
/// Highest test sound peak a caller may ask for (-6 dBFS).
pub(crate) const TEST_TONE_MAX_AMPLITUDE: f32 = 0.5;
/// Test sound length.
const TEST_TONE_MS: u64 = 750;
/// Length of each raised-cosine fade, enough to start and stop without a click.
const TEST_TONE_FADE_MS: u64 = 15;

/// Frames of `ms` milliseconds at `sample_rate`.
fn frames_of(ms: u64, sample_rate: u32) -> u32 {
    u32::try_from(u64::from(sample_rate) * ms / 1000).unwrap_or(u32::MAX)
}

/// Length of the test sound in frames at `sample_rate`.
pub(crate) fn test_tone_frames(sample_rate: u32) -> u32 {
    frames_of(TEST_TONE_MS, sample_rate)
}

/// Requests the test sound from the control thread ([`test_tone_sample`] at the stream rate).
/// Lock-free; each [`TestToneRequest::trigger`] restarts the sound.
#[derive(Debug, Default)]
pub(crate) struct TestToneRequest {
    serial: AtomicU64,
    rate: AtomicU32,
    amplitude: AtomicU32,
}

impl TestToneRequest {
    pub(crate) fn trigger(&self, sample_rate: u32, amplitude: f32) {
        self.rate.store(sample_rate, Ordering::Relaxed);
        self.amplitude.store(amplitude.to_bits(), Ordering::Relaxed);
        self.serial.fetch_add(1, Ordering::Release);
    }
}

/// Sample `position` of the test sound at `sample_rate`: a [`TEST_TONE_HZ`] sine at
/// `amplitude`, [`test_tone_frames`] long, with a raised-cosine fade at each end. Silence past
/// the end. Runs on the audio thread: arithmetic only.
pub(crate) fn test_tone_sample(position: u32, sample_rate: u32, amplitude: f32) -> f32 {
    let length = test_tone_frames(sample_rate);
    if position >= length {
        return 0.0;
    }
    let fade = frames_of(TEST_TONE_FADE_MS, sample_rate).max(1);
    let from_edge = position.min(length - 1 - position);
    let envelope = if from_edge < fade {
        0.5 - 0.5 * (core::f64::consts::PI * f64::from(from_edge) / f64::from(fade)).cos()
    } else {
        1.0
    };
    let seconds = f64::from(position) / f64::from(sample_rate);
    let wave = (core::f64::consts::TAU * TEST_TONE_HZ * seconds).sin();
    // Narrowing to the f32 sample format is intended.
    #[allow(clippy::cast_possible_truncation)]
    let sample = (f64::from(amplitude) * envelope * wave) as f32;
    sample
}

/// The forwarder's side of the test sound.
#[derive(Debug)]
struct TonePlayer {
    request: Arc<TestToneRequest>,
    seen: u64,
    position: u32,
    rate: u32,
    amplitude: f32,
}

impl TonePlayer {
    fn new(request: Arc<TestToneRequest>) -> Self {
        // A request made before this stream existed is not replayed.
        let seen = request.serial.load(Ordering::Acquire);
        Self {
            request,
            seen,
            position: 0,
            rate: 0,
            amplitude: 0.0,
        }
    }

    /// Adds the sound, mono, to every output channel.
    fn mix(&mut self, io: &mut AudioIo<'_>) {
        let serial = self.request.serial.load(Ordering::Acquire);
        if serial != self.seen {
            self.seen = serial;
            self.position = 0;
            self.rate = self.request.rate.load(Ordering::Relaxed);
            self.amplitude = f32::from_bits(self.request.amplitude.load(Ordering::Relaxed));
        }
        if self.position >= test_tone_frames(self.rate) {
            return;
        }
        let frames = u32::try_from(io.output.frames()).unwrap_or(u32::MAX);
        for ch in 0..io.output.num_channels() {
            let out = io.output.channel_mut(ch);
            for (i, sample) in (0u32..).zip(out.iter_mut()) {
                *sample +=
                    test_tone_sample(self.position.saturating_add(i), self.rate, self.amplitude);
            }
        }
        self.position = self.position.saturating_add(frames);
    }
}

/// Length of the closing fade in frames: 21 ms at 48 kHz, and still 5 ms at 192 kHz. A fixed
/// length needs no sample rate on the audio thread.
const MUTE_FADE_FRAMES: u32 = 1024;

/// Silences the device output for good, from any thread: the application closes and nothing
/// may sound during its shutdown. Every stream of the [`DeviceManager`](super::DeviceManager)
/// it is given to ([`DeviceManager::set_output_mute`](super::DeviceManager::set_output_mute))
/// fades out over 1024 frames and writes zeros from then on; one opened later starts silent.
/// The audio thread only reads one flag: no lock, wait or allocation.
#[derive(Debug, Clone, Default)]
pub struct OutputMute(Arc<AtomicBool>);

impl OutputMute {
    /// Starts the fade. There is no way back; asking again changes nothing.
    pub fn mute(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// True once [`OutputMute::mute`] was called.
    pub fn is_muted(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// The forwarder's side of [`OutputMute`].
#[derive(Debug)]
struct MuteFade {
    request: OutputMute,
    /// Frames faded so far; [`MUTE_FADE_FRAMES`]: silent.
    position: u32,
}

impl MuteFade {
    fn new(request: OutputMute) -> Self {
        // A stream opened after the request has nothing to fade.
        let position = if request.is_muted() {
            MUTE_FADE_FRAMES
        } else {
            0
        };
        Self { request, position }
    }

    /// Fades or silences every output channel once asked to. Runs on the audio thread:
    /// arithmetic only.
    fn apply(&mut self, io: &mut AudioIo<'_>) {
        if !self.request.is_muted() {
            return;
        }
        if self.position >= MUTE_FADE_FRAMES {
            io.output.clear();
            return;
        }
        for ch in 0..io.output.num_channels() {
            for (i, sample) in (0u32..).zip(io.output.channel_mut(ch).iter_mut()) {
                *sample *= mute_gain(self.position.saturating_add(i));
            }
        }
        let frames = u32::try_from(io.output.frames()).unwrap_or(u32::MAX);
        self.position = self.position.saturating_add(frames);
    }
}

/// The closing fade's gain at frame `position`: a raised cosine from 1 to 0.
fn mute_gain(position: u32) -> f32 {
    if position >= MUTE_FADE_FRAMES {
        return 0.0;
    }
    let phase = f64::from(position) / f64::from(MUTE_FADE_FRAMES);
    // Narrowing to the f32 sample format is intended.
    #[allow(clippy::cast_possible_truncation)]
    let gain = (0.5 + 0.5 * (core::f64::consts::PI * phase).cos()) as f32;
    gain
}

/// Per-stream adapter handed to [`crate::AudioBackend::open_stream`].
pub(crate) struct Forwarder {
    slot: Arc<CallbackSlot>,
    telemetry: Arc<CallbackTelemetry>,
    clock: Arc<dyn Clock>,
    last_start: Option<HostTime>,
    tone: TonePlayer,
    hardware_io: Option<Arc<HardwareIo>>,
    mute: MuteFade,
}

impl Forwarder {
    pub(crate) fn new(
        slot: Arc<CallbackSlot>,
        telemetry: Arc<CallbackTelemetry>,
        clock: Arc<dyn Clock>,
        tone: Arc<TestToneRequest>,
        hardware_io: Option<Arc<HardwareIo>>,
        mute: OutputMute,
    ) -> Self {
        Self {
            slot,
            telemetry,
            clock,
            last_start: None,
            tone: TonePlayer::new(tone),
            hardware_io,
            mute: MuteFade::new(mute),
        }
    }
}

impl AudioCallback for Forwarder {
    fn process(&mut self, io: &mut AudioIo<'_>) {
        let token = self
            .telemetry
            .begin(io.frames, self.clock.now(), &mut self.last_start);
        if let Some(hardware_io) = &self.hardware_io {
            hardware_io.begin_block(&io.input, io.output.frames());
        }
        if !self.slot.run(io) {
            io.output.clear();
        }
        if let Some(hardware_io) = &self.hardware_io {
            hardware_io.end_block(&mut io.output);
        }
        self.tone.mix(io);
        // After everything that writes to the output.
        self.mute.apply(io);
        self.telemetry.end(token, self.clock.now());
    }
}

impl core::fmt::Debug for Forwarder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Forwarder").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StreamTime;
    use hyperion_core::AudioBuffer;

    fn run(player: &mut TonePlayer, output: &mut AudioBuffer, input: &AudioBuffer) {
        let frames = u32::try_from(output.frames()).unwrap();
        let mut io = AudioIo {
            frames,
            input: input.view(),
            output: output.view_mut(),
            time: StreamTime::default(),
        };
        player.mix(&mut io);
    }

    #[test]
    fn test_tone_shape() {
        let rate = 48_000;
        let length = test_tone_frames(rate);
        assert_eq!(length, 36_000, "0.75 s");
        let sample = |p| test_tone_sample(p, rate, TEST_TONE_AMPLITUDE);
        assert!(sample(0).abs() < 1e-9, "fades in from silence");
        // Full level in the middle: a 1 kHz peak a quarter cycle (12 frames) past a whole cycle.
        assert!((sample(18_000 + 12) - TEST_TONE_AMPLITUDE).abs() < 1e-4);
        assert!((test_tone_sample(18_012, rate, 0.01) - 0.01).abs() < 1e-5);
        // The 15 ms (720-frame) fade-in stays below full level and nearly reaches it.
        let peak_in_fade = (0..720).map(|p| sample(p).abs()).fold(0f32, f32::max);
        assert!(
            peak_in_fade < TEST_TONE_AMPLITUDE && peak_in_fade > 0.95 * TEST_TONE_AMPLITUDE,
            "{peak_in_fade}"
        );
        // Symmetric fade-out to silence, nothing after the end.
        assert!(sample(length - 1).abs() < 1e-9);
        assert!(sample(length).abs() < f32::EPSILON);
        assert!(
            test_tone_sample(0, 0, 1.0).abs() < f32::EPSILON,
            "no rate, no sound"
        );
    }

    #[test]
    fn mute_fades_without_a_step_and_stays_silent() {
        let request = OutputMute::default();
        let input = AudioBuffer::new(0, 300);
        let mut fade = MuteFade::new(request.clone());
        let mut heard: Vec<f32> = Vec::new();
        for block in 0..8 {
            if block == 2 {
                request.mute();
                request.mute();
            }
            let mut output = AudioBuffer::new(2, 300);
            output.view_mut().fill(1.0);
            let mut io = AudioIo {
                frames: 300,
                input: input.view(),
                output: output.view_mut(),
                time: StreamTime::default(),
            };
            fade.apply(&mut io);
            assert_eq!(output.channel(0), output.channel(1));
            heard.extend(output.channel(0));
        }
        assert!(
            heard[..600].iter().all(|s| (*s - 1.0).abs() < f32::EPSILON),
            "untouched until asked"
        );
        let step = heard
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0f32, f32::max);
        assert!(step < 0.002, "no click, also across blocks: {step}");
        assert!(heard[600 + 1000] > 0.0, "a fade, not a cut");
        assert!(heard[600 + 1024..].iter().all(|s| *s == 0.0));

        // A stream opened after the request starts silent.
        let mut output = AudioBuffer::new(1, 300);
        output.view_mut().fill(1.0);
        MuteFade::new(request).apply(&mut AudioIo {
            frames: 300,
            input: input.view(),
            output: output.view_mut(),
            time: StreamTime::default(),
        });
        assert!(output.channel(0).iter().all(|s| *s == 0.0));
    }

    #[test]
    fn tone_is_added_to_every_output_and_stops_at_its_end() {
        let request = Arc::new(TestToneRequest::default());
        // A request made before the stream existed is not played.
        request.trigger(48_000, TEST_TONE_AMPLITUDE);
        let mut player = TonePlayer::new(Arc::clone(&request));
        let input = AudioBuffer::new(0, 512);
        let mut output = AudioBuffer::new(2, 512);
        run(&mut player, &mut output, &input);
        assert!(output.channel(0).iter().all(|s| *s == 0.0));

        request.trigger(48_000, TEST_TONE_AMPLITUDE);
        let mut played = 0usize;
        let mut peak = 0f32;
        for _ in 0..100 {
            output.view_mut().fill(0.25);
            run(&mut player, &mut output, &input);
            assert_eq!(output.channel(0), output.channel(1));
            let block_peak = output
                .channel(0)
                .iter()
                .map(|s| (s - 0.25).abs())
                .fold(0f32, f32::max);
            if block_peak > 0.0 {
                played += 512;
            }
            peak = peak.max(block_peak);
        }
        // 36000 frames span 71 blocks of 512 (the last one partly).
        assert_eq!(played, 71 * 512);
        assert!(
            peak > 0.99 * TEST_TONE_AMPLITUDE && peak <= TEST_TONE_AMPLITUDE + 1e-6,
            "{peak}"
        );
    }
}
