//! One simulated device period: input generation, callback, output checks and capture.
//!
//! Everything here except [`PeriodEngine::new`] and [`PeriodEngine::captured`] is real-time safe:
//! buffers, rings and capture storage are allocated when the stream is opened.

use std::panic::{AssertUnwindSafe, catch_unwind};

use hyperion_core::AudioBuffer;

use super::device::{SampleFn, SimInput};
use crate::{AudioCallback, AudioIo, StreamTime};
use hyperion_rt::RtScope;

/// Output captured by a simulated device, one `Vec` per active output channel.
///
/// Frame `i` of every channel is the `i`-th frame the device played since the stream was opened;
/// frames lost to xruns are recorded as silence, so indices stay aligned with device time.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CapturedAudio {
    /// Sample rate of the stream (Hz).
    pub sample_rate: u32,
    /// Captured samples per active output channel.
    pub channels: Vec<Vec<f32>>,
}

impl CapturedAudio {
    /// Number of captured frames.
    pub fn frames(&self) -> usize {
        self.channels.first().map_or(0, Vec::len)
    }

    /// Channel `index`. Panics if out of range.
    pub fn channel(&self, index: usize) -> &[f32] {
        &self.channels[index]
    }
}

/// What happened during one period.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct PeriodOutcome {
    /// The callback panicked (output was silenced).
    pub panicked: bool,
    /// Output samples left unwritten by the callback (only detected with output poisoning).
    pub unwritten: u64,
    /// Non-finite samples written by the callback.
    pub non_finite: u64,
    /// Largest absolute finite output sample.
    pub peak: f32,
}

/// Simulated device state for one open stream.
pub(crate) struct PeriodEngine {
    sample_rate: u32,
    frames: u32,
    input: AudioBuffer,
    output: AudioBuffer,
    source: InputSource,
    capture: Capture,
    poison: bool,
    position: u64,
    discontinuity: bool,
}

impl PeriodEngine {
    /// Allocates all buffers for a stream. Not real-time safe.
    pub(crate) fn new(
        sample_rate: u32,
        frames: u32,
        inputs: usize,
        outputs: usize,
        signal: &SimInput,
        capture_frames: usize,
        poison: bool,
    ) -> Self {
        let period = frames as usize;
        Self {
            sample_rate,
            frames,
            input: AudioBuffer::new(inputs, period),
            output: AudioBuffer::new(outputs, period),
            source: InputSource::new(signal, frames, outputs),
            capture: Capture::new(outputs, capture_frames),
            poison,
            position: 0,
            discontinuity: false,
        }
    }

    /// Period size in frames.
    pub(crate) fn frames(&self) -> u32 {
        self.frames
    }

    /// Sample rate in Hz.
    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Device frame position of the next period.
    pub(crate) fn position(&self) -> u64 {
        self.position
    }

    /// Flags the next period as discontinuous (stream restart).
    pub(crate) fn mark_discontinuity(&mut self) {
        self.discontinuity = true;
    }

    /// Lets `frames` device frames pass without calling the callback (an xrun): the position
    /// advances, the capture records silence and the next period is flagged discontinuous.
    pub(crate) fn skip(&mut self, frames: u64) {
        if frames == 0 {
            return;
        }
        self.source.skip(self.position, frames);
        self.capture.write_silence(frames);
        self.position += frames;
        self.discontinuity = true;
    }

    /// Runs one period: generate input, call the callback, check and capture the output.
    pub(crate) fn run(
        &mut self,
        callback: &mut dyn AudioCallback,
        host_time_ns: u64,
    ) -> PeriodOutcome {
        let _rt = RtScope::enter();
        let position = self.position;
        self.source
            .fill(&mut self.input, position, self.sample_rate);
        if self.poison {
            self.output.view_mut().fill(f32::NAN);
        }
        let time = StreamTime {
            sample_position: position,
            host_time_ns,
            discontinuity: core::mem::take(&mut self.discontinuity),
        };
        let panicked = {
            let mut io = AudioIo {
                frames: self.frames,
                input: self.input.view(),
                output: self.output.view_mut(),
                time,
            };
            catch_unwind(AssertUnwindSafe(|| callback.process(&mut io))).is_err()
        };
        let mut outcome = PeriodOutcome {
            panicked,
            ..PeriodOutcome::default()
        };
        if panicked {
            self.output.clear();
        } else {
            scan_output(&mut self.output, self.poison, &mut outcome);
        }
        self.capture.write(&self.output);
        self.source.record_output(&self.output, position);
        self.position += u64::from(self.frames);
        outcome
    }

    /// Copy of the captured output. Not real-time safe.
    pub(crate) fn captured(&self) -> CapturedAudio {
        CapturedAudio {
            sample_rate: self.sample_rate,
            channels: self
                .capture
                .channels
                .iter()
                .map(|ch| ch[..self.capture.len].to_vec())
                .collect(),
        }
    }
}

/// Counts unwritten (poisoned NaN) and non-finite samples, zeroes the unwritten ones and measures
/// the peak.
fn scan_output(output: &mut AudioBuffer, poison: bool, outcome: &mut PeriodOutcome) {
    for ch in 0..output.num_channels() {
        for sample in output.channel_mut(ch) {
            if sample.is_nan() {
                if poison {
                    outcome.unwritten += 1;
                    *sample = 0.0;
                } else {
                    outcome.non_finite += 1;
                }
            } else if sample.is_infinite() {
                outcome.non_finite += 1;
            } else {
                outcome.peak = outcome.peak.max(sample.abs());
            }
        }
    }
}

/// Fixed-capacity capture of the first `capacity` output frames.
struct Capture {
    channels: Vec<Box<[f32]>>,
    len: usize,
    capacity: usize,
}

impl Capture {
    fn new(outputs: usize, capacity: usize) -> Self {
        Self {
            channels: (0..outputs)
                .map(|_| vec![0.0; capacity].into_boxed_slice())
                .collect(),
            len: 0,
            capacity,
        }
    }

    fn room(&self, frames: usize) -> usize {
        frames.min(self.capacity - self.len)
    }

    fn write(&mut self, output: &AudioBuffer) {
        let n = self.room(output.frames());
        if n == 0 {
            return;
        }
        for (ch, dst) in self.channels.iter_mut().enumerate() {
            dst[self.len..self.len + n].copy_from_slice(&output.channel(ch)[..n]);
        }
        self.len += n;
    }

    fn write_silence(&mut self, frames: u64) {
        let n = self.room(usize::try_from(frames).unwrap_or(usize::MAX));
        // Storage is zero-initialized and only ever appended to, so silence needs no writes.
        self.len += n;
    }
}

/// Real-time input generator built from a [`SimInput`].
enum InputSource {
    Silence,
    Constant(f32),
    Sine { frequency: f64, amplitude: f32 },
    Impulse { interval: u64, amplitude: f32 },
    FrameIndex,
    Loopback(LoopbackRing),
    Custom(SampleFn),
}

impl InputSource {
    fn new(signal: &SimInput, frames: u32, outputs: usize) -> Self {
        match signal {
            SimInput::Silence => Self::Silence,
            SimInput::Constant(value) => Self::Constant(*value),
            SimInput::Sine {
                frequency,
                amplitude,
            } => Self::Sine {
                frequency: *frequency,
                amplitude: *amplitude,
            },
            SimInput::Impulse {
                interval,
                amplitude,
            } => Self::Impulse {
                interval: *interval,
                amplitude: *amplitude,
            },
            SimInput::FrameIndex => Self::FrameIndex,
            SimInput::Loopback { latency } => {
                Self::Loopback(LoopbackRing::new(outputs, frames, *latency))
            }
            SimInput::Custom(f) => Self::Custom(f.clone()),
        }
    }

    // The sine phase is computed in f64 for long-run accuracy; narrowing the result is intended.
    #[allow(clippy::cast_possible_truncation)]
    fn fill(&mut self, input: &mut AudioBuffer, position: u64, sample_rate: u32) {
        for ch in 0..input.num_channels() {
            let buf = input.channel_mut(ch);
            match self {
                Self::Silence => buf.fill(0.0),
                Self::Constant(value) => buf.fill(*value),
                Self::Sine {
                    frequency,
                    amplitude,
                } => {
                    let cycles_per_frame = *frequency / f64::from(sample_rate);
                    for (i, sample) in buf.iter_mut().enumerate() {
                        let frame = position + i as u64;
                        let phase = (frame as f64 * cycles_per_frame).fract();
                        *sample = (phase * core::f64::consts::TAU).sin() as f32 * *amplitude;
                    }
                }
                Self::Impulse {
                    interval,
                    amplitude,
                } => {
                    for (i, sample) in buf.iter_mut().enumerate() {
                        let frame = position + i as u64;
                        let hit = if *interval == 0 {
                            frame == 0
                        } else {
                            frame.is_multiple_of(*interval)
                        };
                        *sample = if hit { *amplitude } else { 0.0 };
                    }
                }
                Self::FrameIndex => {
                    for (i, sample) in buf.iter_mut().enumerate() {
                        *sample = ((position + i as u64) & FRAME_INDEX_MASK) as f32;
                    }
                }
                Self::Loopback(ring) => ring.read(ch, position, buf),
                Self::Custom(f) => {
                    for (i, sample) in buf.iter_mut().enumerate() {
                        *sample = f(ch, position + i as u64);
                    }
                }
            }
        }
    }

    fn record_output(&mut self, output: &AudioBuffer, position: u64) {
        if let Self::Loopback(ring) = self {
            ring.write(output, position);
        }
    }

    fn skip(&mut self, position: u64, frames: u64) {
        if let Self::Loopback(ring) = self {
            ring.write_silence(position, frames);
        }
    }
}

/// Largest frame index [`SimInput::FrameIndex`] reproduces exactly in `f32` (2^24 - 1).
const FRAME_INDEX_MASK: u64 = (1 << 24) - 1;

/// Per-output-channel history used to feed outputs back into inputs.
struct LoopbackRing {
    rings: Vec<Box<[f32]>>,
    capacity: u64,
    latency: u64,
}

impl LoopbackRing {
    fn new(outputs: usize, frames: u32, latency: u32) -> Self {
        // An output frame can come back at the earliest one period later (causality).
        let latency = u64::from(latency.max(frames));
        let capacity = latency + u64::from(frames);
        let len = usize::try_from(capacity).unwrap_or(usize::MAX);
        Self {
            rings: (0..outputs)
                .map(|_| vec![0.0; len].into_boxed_slice())
                .collect(),
            capacity,
            latency,
        }
    }

    fn slot(&self, frame: u64) -> usize {
        // `capacity` came from a `usize` allocation length, so the remainder fits.
        usize::try_from(frame % self.capacity).unwrap_or(0)
    }

    fn read(&self, channel: usize, position: u64, dst: &mut [f32]) {
        let Some(ring) = self.rings.get(channel) else {
            dst.fill(0.0);
            return;
        };
        for (i, sample) in dst.iter_mut().enumerate() {
            let frame = position + i as u64;
            *sample = match frame.checked_sub(self.latency) {
                Some(source) => ring[self.slot(source)],
                None => 0.0,
            };
        }
    }

    fn write(&mut self, output: &AudioBuffer, position: u64) {
        for ch in 0..self.rings.len().min(output.num_channels()) {
            let src = output.channel(ch);
            for (i, &sample) in src.iter().enumerate() {
                let slot = self.slot(position + i as u64);
                self.rings[ch][slot] = sample;
            }
        }
    }

    fn write_silence(&mut self, position: u64, frames: u64) {
        let frames = frames.min(self.capacity);
        let end = position + frames;
        for frame in end - frames..end {
            let slot = self.slot(frame);
            for ring in &mut self.rings {
                ring[slot] = 0.0;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact sample values are the point of these tests
mod tests {
    use super::*;
    use crate::CallbackFn;

    fn engine(signal: SimInput, frames: u32, capture: usize, poison: bool) -> PeriodEngine {
        PeriodEngine::new(48_000, frames, 2, 2, &signal, capture, poison)
    }

    #[test]
    fn frame_index_input_is_contiguous_and_reaches_the_callback() {
        let mut eng = engine(SimInput::FrameIndex, 8, 0, false);
        let mut seen = Vec::new();
        let mut cb = CallbackFn(|io: &mut AudioIo<'_>| io.output.clear());
        for _ in 0..3 {
            eng.run(&mut cb, 0);
            seen.extend_from_slice(eng.input.channel(1));
        }
        let expected: Vec<f32> = (0..24).map(|i| i as f32).collect();
        assert_eq!(seen, expected);
        assert_eq!(eng.position(), 24);
    }

    #[test]
    fn stream_time_and_discontinuity() {
        let mut eng = engine(SimInput::Silence, 16, 0, false);
        let times = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = times.clone();
        let mut cb = CallbackFn(move |io: &mut AudioIo<'_>| {
            io.output.clear();
            sink.lock().unwrap().push(io.time);
        });
        eng.run(&mut cb, 10);
        eng.skip(32);
        eng.run(&mut cb, 20);
        eng.run(&mut cb, 30);
        let times = times.lock().unwrap();
        assert_eq!(times[0].sample_position, 0);
        assert!(!times[0].discontinuity);
        assert_eq!(times[1].sample_position, 48);
        assert!(times[1].discontinuity);
        assert_eq!(times[1].host_time_ns, 20);
        assert!(!times[2].discontinuity);
        assert_eq!(times[2].sample_position, 64);
    }

    #[test]
    fn capture_aligns_with_device_time_across_skips() {
        let mut eng = engine(SimInput::Silence, 4, 16, false);
        let mut cb = CallbackFn(|io: &mut AudioIo<'_>| io.output.fill(1.0));
        eng.run(&mut cb, 0);
        eng.skip(4);
        eng.run(&mut cb, 0);
        eng.run(&mut cb, 0);
        eng.run(&mut cb, 0); // capture is full after 16 frames
        let cap = eng.captured();
        assert_eq!(cap.frames(), 16);
        assert_eq!(
            cap.channel(0),
            &[
                1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0
            ]
        );
        assert_eq!(cap.channel(1), cap.channel(0));
    }

    #[test]
    fn poisoning_counts_unwritten_samples() {
        let mut eng = engine(SimInput::Silence, 8, 8, true);
        // Writes only channel 0.
        let mut cb = CallbackFn(|io: &mut AudioIo<'_>| io.output.channel_mut(0).fill(0.5));
        let outcome = eng.run(&mut cb, 0);
        assert_eq!(outcome.unwritten, 8);
        assert_eq!(outcome.non_finite, 0);
        assert_eq!(outcome.peak, 0.5);
        // Unwritten samples are zeroed before capture.
        assert!(eng.captured().channel(1).iter().all(|s| *s == 0.0));
    }

    #[test]
    fn non_finite_output_is_counted() {
        let mut eng = engine(SimInput::Silence, 4, 0, false);
        let mut cb = CallbackFn(|io: &mut AudioIo<'_>| {
            io.output.clear();
            io.output.channel_mut(0)[1] = f32::INFINITY;
            io.output.channel_mut(1)[2] = f32::NAN;
        });
        assert_eq!(eng.run(&mut cb, 0).non_finite, 2);
    }

    #[test]
    fn panicking_callback_is_contained_and_silenced() {
        let mut eng = engine(SimInput::Silence, 4, 8, false);
        let mut ok = CallbackFn(|io: &mut AudioIo<'_>| io.output.fill(0.25));
        eng.run(&mut ok, 0);
        let mut bad = CallbackFn(|io: &mut AudioIo<'_>| {
            io.output.fill(0.75);
            panic!("callback bug");
        });
        let outcome = eng.run(&mut bad, 0);
        assert!(outcome.panicked);
        assert_eq!(&eng.captured().channel(0)[4..], &[0.0; 4]);
    }

    #[test]
    fn impulse_and_constant_inputs() {
        let mut eng = engine(
            SimInput::Impulse {
                interval: 5,
                amplitude: 0.5,
            },
            8,
            0,
            false,
        );
        let mut cb = CallbackFn(|io: &mut AudioIo<'_>| io.output.clear());
        eng.run(&mut cb, 0);
        assert_eq!(
            eng.input.channel(0),
            &[0.5, 0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0]
        );
        let mut eng = engine(SimInput::Constant(-0.25), 4, 0, false);
        eng.run(&mut cb, 0);
        assert_eq!(eng.input.channel(1), &[-0.25; 4]);
    }

    #[test]
    fn sine_phase_follows_absolute_position() {
        let signal = SimInput::Sine {
            frequency: 1_000.0,
            amplitude: 1.0,
        };
        let mut a = engine(signal.clone(), 48, 0, false);
        let mut b = engine(signal, 48, 0, false);
        let mut cb = CallbackFn(|io: &mut AudioIo<'_>| io.output.clear());
        a.run(&mut cb, 0);
        a.run(&mut cb, 0);
        b.skip(48);
        b.run(&mut cb, 0);
        assert_eq!(a.input.channel(0), b.input.channel(0));
        // 1 kHz at 48 kHz: frame 60 is a quarter cycle past frame 48 (a full cycle).
        assert!((a.input.channel(0)[12] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn custom_input_receives_channel_and_frame() {
        let signal = SimInput::Custom(std::sync::Arc::new(|ch, frame| {
            ch as f32 * 1000.0 + frame as f32
        }));
        let mut eng = engine(signal, 4, 0, false);
        let mut cb = CallbackFn(|io: &mut AudioIo<'_>| io.output.clear());
        eng.run(&mut cb, 0);
        eng.run(&mut cb, 0);
        assert_eq!(eng.input.channel(1), &[1004.0, 1005.0, 1006.0, 1007.0]);
    }

    #[test]
    fn loopback_returns_output_after_latency() {
        let latency = 20;
        let mut eng = engine(SimInput::Loopback { latency }, 8, 0, false);
        let mut out_frame = 0u64;
        let first_input = std::sync::Arc::new(std::sync::Mutex::new(None));
        let sink = first_input.clone();
        let mut cb = CallbackFn(move |io: &mut AudioIo<'_>| {
            // Impulse on output frame 3 of channel 1 only.
            io.output.clear();
            for (i, sample) in io.output.channel_mut(1).iter_mut().enumerate() {
                if out_frame + i as u64 == 3 {
                    *sample = 1.0;
                }
            }
            for (i, s) in io.input.channel(1).iter().enumerate() {
                if *s == 1.0 && sink.lock().unwrap().is_none() {
                    *sink.lock().unwrap() = Some(io.time.sample_position + i as u64);
                }
            }
            assert!(io.input.channel(0).iter().all(|s| *s == 0.0));
            out_frame += u64::from(io.frames);
        });
        for _ in 0..6 {
            eng.run(&mut cb, 0);
        }
        assert_eq!(*first_input.lock().unwrap(), Some(3 + u64::from(latency)));
    }

    #[test]
    fn loopback_latency_is_at_least_one_period() {
        let ring = LoopbackRing::new(1, 64, 10);
        assert_eq!(ring.latency, 64);
        assert_eq!(ring.capacity, 128);
    }
}
