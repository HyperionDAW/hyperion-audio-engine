//! Master loudness: ITU-R BS.1770-4 / EBU R128 measurement of the master while the transport
//! rolls, read by the control side as one consistent [`LoudnessSnapshot`] (1.x, the master header,
//! loudness cards and status bar read it; behaviour reference only).
//!
//! What is measured: the song programme as it reaches the master, with the master gain,
//! before the metronome click, previews and the monitor routes join it (legacy: the analyser
//! hears graph and patterns only), frames of rolling segments only (legacy: while the
//! transport plays), and nothing while the control side pauses the meter. The loop seam's
//! short cross-fade is not in it. The measurement runs since the last [`MasterLoudness::reset`]
//! (or since the engine started): momentary (400 ms) and short-term (3 s) loudness, gated
//! integrated loudness and loudness range ([`hyperion_dsp::meter::LoudnessMeter`]), the held
//! true peak and sample peak, the RMS level of everything measured, and the stereo correlation
//! and side share of the last 400 ms. Besides, [`MasterLoudness::play_peak_db`] holds the sample
//! peak since the transport last started from Stop (the top bar's peak): it clears on every start
//! from Stop and on a reset, and stays through
//! Stop, loop wraps, seeks while playing and a paused (frozen) meter.
//!
//! Real-time rules: the audio thread feeds the meter (allocated with the engine) and publishes
//! once per block through a sequence lock; it never waits. [`MasterLoudness::snapshot`] retries
//! until it read the values of one block, so every field belongs to the same moment. A reset is
//! a generation counter: the snapshot is empty from the moment it is asked for, the audio
//! thread clears the meter at its next block.
//!
//! Deliberate differences from legacy: the integrated loudness is computed on the audio thread
//! from a fixed histogram (0.1 LU bins, exact energies per bin) instead of a worker thread with
//! a growing list, so there is no worker and nothing is lost after 100 s; true peak and loudness
//! range are added; a non-finite sample marks the snapshot invalid and counts as silence, as in
//! legacy. Offline engines do not measure (their snapshot stays empty).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};

use hyperion_dsp::meter::LoudnessMeter;
use hyperion_rt::{AtomicF32, AtomicF64};

/// Values at or below this are "not measured" (the meter's floor).
const FLOOR: f32 = -100.0;
/// Length of the momentary window and of the correlation window, in seconds.
const MOMENTARY_SECONDS: f64 = 0.4;
/// Length of the short-term window, in seconds.
const SHORT_TERM_SECONDS: f64 = 3.0;
/// Hops of 100 ms in the correlation window.
const CORRELATION_HOPS: usize = 4;
/// Read attempts before a snapshot settles for the last values it read.
const READ_ATTEMPTS: u32 = 64;

/// One reading of the master loudness. `None` is "not measured (yet)": nothing measured since
/// the reset, too little for the window, or below the meter's floor (silence).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LoudnessSnapshot {
    /// Momentary loudness (400 ms), LUFS.
    pub momentary: Option<f32>,
    /// Short-term loudness (3 s), LUFS.
    pub short_term: Option<f32>,
    /// Gated integrated loudness since the reset, LUFS.
    pub integrated: Option<f32>,
    /// Loudness range since the reset (EBU Tech 3342), LU.
    pub range: Option<f32>,
    /// Held true peak since the reset (4x/8x oversampled), dBTP.
    pub true_peak_db: Option<f32>,
    /// Held sample peak since the reset, dBFS.
    pub sample_peak_db: Option<f32>,
    /// RMS level of everything measured since the reset, dBFS.
    pub rms_db: Option<f32>,
    /// Stereo correlation of the last 400 ms (`-1..=1`; 0 before or in silence).
    pub correlation: f32,
    /// Share of the side signal in the last 400 ms (`0..=1`).
    pub side: f32,
    /// Seconds measured since the reset.
    pub seconds: f64,
    /// The meter is paused.
    pub paused: bool,
    /// No non-finite sample reached the meter since the reset.
    pub valid: bool,
}

/// The control side of the master loudness meter: shared with the audio thread, all lock-free.
/// Get it from [`EngineHandle::master_loudness`](crate::engine::EngineHandle::master_loudness).
#[derive(Debug)]
pub struct MasterLoudness {
    /// Odd while the audio thread writes the values.
    sequence: AtomicU32,
    /// Reset generation the control side asked for.
    requested: AtomicU32,
    /// Generation the published values belong to.
    published: AtomicU32,
    paused: AtomicBool,
    momentary: AtomicF32,
    short_term: AtomicF32,
    integrated: AtomicF32,
    range: AtomicF32,
    true_peak: AtomicF32,
    sample_peak: AtomicF32,
    /// Held sample peak since the last start from Stop, dBFS ([`Self::play_peak_db`]).
    play_peak: AtomicF32,
    rms: AtomicF32,
    correlation: AtomicF32,
    side: AtomicF32,
    seconds: AtomicF64,
    valid: AtomicBool,
}

impl Default for MasterLoudness {
    fn default() -> Self {
        Self {
            sequence: AtomicU32::new(0),
            requested: AtomicU32::new(0),
            published: AtomicU32::new(0),
            paused: AtomicBool::new(false),
            momentary: AtomicF32::new(f32::NEG_INFINITY),
            short_term: AtomicF32::new(f32::NEG_INFINITY),
            integrated: AtomicF32::new(f32::NEG_INFINITY),
            range: AtomicF32::new(f32::NEG_INFINITY),
            true_peak: AtomicF32::new(f32::NEG_INFINITY),
            sample_peak: AtomicF32::new(f32::NEG_INFINITY),
            play_peak: AtomicF32::new(f32::NEG_INFINITY),
            rms: AtomicF32::new(f32::NEG_INFINITY),
            correlation: AtomicF32::new(0.0),
            side: AtomicF32::new(0.0),
            seconds: AtomicF64::new(0.0),
            valid: AtomicBool::new(true),
        }
    }
}

fn measured(value: f32) -> Option<f32> {
    (value.is_finite() && value > FLOOR).then_some(value)
}

fn stored(value: Option<f32>) -> f32 {
    value.unwrap_or(f32::NEG_INFINITY)
}

impl MasterLoudness {
    /// The current reading, every field from the same audio block. Lock-free; the audio thread
    /// never waits for it.
    pub fn snapshot(&self) -> LoudnessSnapshot {
        let paused = self.paused.load(Ordering::Acquire);
        let mut reading = LoudnessSnapshot {
            paused,
            valid: true,
            ..LoudnessSnapshot::default()
        };
        for _ in 0..READ_ATTEMPTS {
            let before = self.sequence.load(Ordering::Acquire);
            if before % 2 == 1 {
                core::hint::spin_loop();
                continue;
            }
            let requested = self.requested.load(Ordering::Acquire);
            let fresh = self.published.load(Ordering::Relaxed) == requested;
            let integrated = measured(self.integrated.load(Ordering::Relaxed));
            // The range is a spread, not a level: known once the integrated loudness is.
            let range = Some(self.range.load(Ordering::Relaxed))
                .filter(|r| integrated.is_some() && r.is_finite());
            reading = LoudnessSnapshot {
                momentary: measured(self.momentary.load(Ordering::Relaxed)),
                short_term: measured(self.short_term.load(Ordering::Relaxed)),
                integrated,
                range,
                true_peak_db: measured(self.true_peak.load(Ordering::Relaxed)),
                sample_peak_db: measured(self.sample_peak.load(Ordering::Relaxed)),
                rms_db: measured(self.rms.load(Ordering::Relaxed)),
                correlation: self.correlation.load(Ordering::Relaxed),
                side: self.side.load(Ordering::Relaxed),
                seconds: self.seconds.load(Ordering::Relaxed),
                paused,
                valid: self.valid.load(Ordering::Relaxed),
            };
            fence(Ordering::Acquire);
            if self.sequence.load(Ordering::Relaxed) == before {
                if !fresh {
                    // A reset is under way: nothing is measured yet.
                    return LoudnessSnapshot {
                        paused,
                        valid: true,
                        ..LoudnessSnapshot::default()
                    };
                }
                return reading;
            }
        }
        reading
    }

    /// The held sample peak since the transport last started from Stop, dBFS (`None`: nothing
    /// above the floor yet, or a reset is under way). The top bar's peak reading: a new
    /// playback from Stop clears it at its first rolling block; Stop, loop wraps, seeks while
    /// playing and a paused meter keep it; [`reset`](Self::reset) clears it too. Lock-free.
    pub fn play_peak_db(&self) -> Option<f32> {
        if self.published.load(Ordering::Acquire) != self.requested.load(Ordering::Acquire) {
            return None;
        }
        measured(self.play_peak.load(Ordering::Relaxed))
    }

    /// Clears the measurement: the snapshot is empty from now on, the audio thread starts over
    /// at its next block.
    pub fn reset(&self) {
        self.requested.fetch_add(1, Ordering::AcqRel);
    }

    /// Pauses or resumes the measurement; the values stay while it is paused.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    /// Whether the measurement is paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
}

/// Raw sums of one 100 ms hop for the correlation.
#[derive(Debug, Clone, Copy, Default)]
struct Hop {
    left: f64,
    right: f64,
    cross: f64,
}

/// The audio thread's side of the meter.
#[derive(Debug)]
pub(crate) struct LoudnessRt {
    meter: LoudnessMeter,
    shared: Arc<MasterLoudness>,
    sample_rate: f64,
    generation: u32,
    hop_frames: u64,
    in_hop: u64,
    current: Hop,
    hops: [Hop; CORRELATION_HOPS],
    hop_write: usize,
    hop_count: usize,
    raw_energy: f64,
    raw_samples: u64,
    frames: u64,
    invalid: bool,
    correlation: f32,
    side: f32,
    /// Linear sample peak since the last start from Stop (with the master gain).
    play_peak: f32,
    /// The previous block measured rolling frames.
    rolled_before: bool,
    /// This block measured rolling frames.
    rolling_now: bool,
    /// Something changed since the last publication.
    dirty: bool,
}

impl LoudnessRt {
    /// A stereo meter at `sample_rate` publishing to `shared`. Allocates (control thread).
    pub(crate) fn new(sample_rate: f64, shared: Arc<MasterLoudness>) -> Self {
        let sample_rate = if sample_rate.is_finite() && sample_rate >= 8000.0 {
            sample_rate
        } else {
            48_000.0
        };
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a tenth of a sample rate"
        )]
        let hop_frames = ((sample_rate * 0.1).round() as u64).max(1);
        Self {
            meter: LoudnessMeter::stereo(sample_rate),
            generation: shared.requested.load(Ordering::Acquire),
            shared,
            sample_rate,
            hop_frames,
            in_hop: 0,
            current: Hop::default(),
            hops: [Hop::default(); CORRELATION_HOPS],
            hop_write: 0,
            hop_count: 0,
            raw_energy: 0.0,
            raw_samples: 0,
            frames: 0,
            invalid: false,
            correlation: 0.0,
            side: 0.0,
            play_peak: 0.0,
            rolled_before: false,
            rolling_now: false,
            dirty: true,
        }
    }

    /// Starts a block: a reset the control side asked for clears the meter. Real-time safe.
    pub(crate) fn begin(&mut self) {
        self.rolled_before = core::mem::take(&mut self.rolling_now);
        let requested = self.shared.requested.load(Ordering::Acquire);
        if requested != self.generation {
            self.meter.reset();
            self.in_hop = 0;
            self.current = Hop::default();
            self.hops = [Hop::default(); CORRELATION_HOPS];
            self.hop_write = 0;
            self.hop_count = 0;
            self.raw_energy = 0.0;
            self.raw_samples = 0;
            self.frames = 0;
            self.invalid = false;
            self.correlation = 0.0;
            self.side = 0.0;
            self.play_peak = 0.0;
            self.generation = requested;
            self.dirty = true;
        }
    }

    /// Measures rolling frames of the master (the two channels of equal length), scaled by
    /// the master `gain`. Nothing while the meter is paused. The first rolling frames after a
    /// block without any (a start from Stop) clear the play peak. Real-time safe.
    pub(crate) fn measure(&mut self, left: &[f32], right: &[f32], gain: f32) {
        let starting = !self.rolled_before && !self.rolling_now;
        self.rolling_now = true;
        if self.shared.paused.load(Ordering::Relaxed) {
            return;
        }
        if starting {
            self.play_peak = 0.0;
            self.dirty = true;
        }
        let gain = if gain.is_finite() { gain } else { 1.0 };
        let frames = left.len().min(right.len());
        for (l, r) in left.iter().zip(right).take(frames) {
            if !(l.is_finite() && r.is_finite()) {
                self.invalid = true;
            }
            let (l, r) = (finite(*l) * gain, finite(*r) * gain);
            self.play_peak = self.play_peak.max(l.abs()).max(r.abs());
            self.meter.push_frame(&[l, r]);
            let (l, r) = (f64::from(l), f64::from(r));
            self.raw_energy += l * l + r * r;
            self.current.left += l * l;
            self.current.right += r * r;
            self.current.cross += l * r;
            self.in_hop += 1;
            if self.in_hop == self.hop_frames {
                self.finish_hop();
            }
        }
        self.raw_samples += 2 * frames as u64;
        self.frames += frames as u64;
        self.dirty |= frames > 0;
    }

    fn finish_hop(&mut self) {
        if let Some(slot) = self.hops.get_mut(self.hop_write) {
            *slot = self.current;
        }
        self.hop_write = (self.hop_write + 1) % CORRELATION_HOPS;
        self.hop_count = (self.hop_count + 1).min(CORRELATION_HOPS);
        if self.hop_count == CORRELATION_HOPS {
            let recent = self.hops.iter().fold(Hop::default(), |sum, hop| Hop {
                left: sum.left + hop.left,
                right: sum.right + hop.right,
                cross: sum.cross + hop.cross,
            });
            let denominator = (recent.left * recent.right).sqrt();
            #[allow(clippy::cast_possible_truncation, reason = "a ratio within -1..=1")]
            {
                self.correlation = if denominator > 0.0 {
                    (recent.cross / denominator).clamp(-1.0, 1.0) as f32
                } else {
                    0.0
                };
                let total = recent.left + recent.right;
                self.side = if total > 0.0 {
                    ((total - 2.0 * recent.cross) / (2.0 * total)).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
            }
        }
        self.current = Hop::default();
        self.in_hop = 0;
    }

    /// Publishes the block's values when something changed. Real-time safe (never waits).
    pub(crate) fn publish(&mut self) {
        if !core::mem::take(&mut self.dirty) {
            return;
        }
        #[allow(clippy::cast_precision_loss, reason = "frame counts")]
        let seconds = self.frames as f64 / self.sample_rate;
        let window =
            |length: f64, value: f32| measured(value).filter(|_| seconds + 1.0e-9 >= length);
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "a level"
        )]
        let rms = (self.raw_energy > 0.0 && self.raw_samples > 0)
            .then(|| (10.0 * (self.raw_energy / self.raw_samples as f64).log10()) as f32);
        let shared = &*self.shared;
        let sequence = shared.sequence.load(Ordering::Relaxed);
        shared
            .sequence
            .store(sequence.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        let values = [
            (
                &shared.momentary,
                stored(window(MOMENTARY_SECONDS, self.meter.momentary())),
            ),
            (
                &shared.short_term,
                stored(window(SHORT_TERM_SECONDS, self.meter.short_term())),
            ),
            (
                &shared.integrated,
                stored(measured(self.meter.integrated())),
            ),
            (&shared.range, self.meter.range()),
            (
                &shared.true_peak,
                stored(measured(self.meter.true_peak_db())),
            ),
            (
                &shared.sample_peak,
                stored(measured(self.meter.sample_peak_db())),
            ),
            (
                &shared.play_peak,
                stored(
                    (self.play_peak > 0.0)
                        .then(|| 20.0 * self.play_peak.log10())
                        .and_then(measured),
                ),
            ),
            (&shared.rms, stored(rms.and_then(measured))),
            (&shared.correlation, self.correlation),
            (&shared.side, self.side),
        ];
        for (slot, value) in values {
            slot.store(value, Ordering::Relaxed);
        }
        shared.seconds.store(seconds, Ordering::Relaxed);
        shared.valid.store(!self.invalid, Ordering::Relaxed);
        shared.published.store(self.generation, Ordering::Relaxed);
        shared
            .sequence
            .store(sequence.wrapping_add(2), Ordering::Release);
    }
}

fn finite(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp, reason = "test code")]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    fn sine(frames: usize, amplitude: f32) -> Vec<f32> {
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "test"
        )]
        (0..frames)
            .map(|i| amplitude * (core::f64::consts::TAU * 1000.0 * i as f64 / SR).sin() as f32)
            .collect()
    }

    fn rig() -> (Arc<MasterLoudness>, LoudnessRt) {
        let shared = Arc::new(MasterLoudness::default());
        let rt = LoudnessRt::new(SR, Arc::clone(&shared));
        (shared, rt)
    }

    fn feed(rt: &mut LoudnessRt, left: &[f32], right: &[f32], block: usize) {
        for (l, r) in left.chunks(block).zip(right.chunks(block)) {
            rt.begin();
            rt.measure(l, r, 1.0);
            rt.publish();
        }
    }

    #[test]
    fn nothing_is_measured_before_the_windows_fill() {
        let (shared, mut rt) = rig();
        rt.begin();
        rt.publish();
        let empty = shared.snapshot();
        assert_eq!(empty.momentary, None);
        assert_eq!(empty.integrated, None);
        assert_eq!(empty.rms_db, None);
        assert!(empty.valid && !empty.paused);
        // 300 ms of a tone: peaks and RMS are known, the 400 ms window not yet.
        let tone = sine(14_400, 0.5);
        feed(&mut rt, &tone, &tone, 512);
        let early = shared.snapshot();
        assert_eq!(early.momentary, None);
        assert!(early.sample_peak_db.is_some() && early.rms_db.is_some());
    }

    #[test]
    fn a_stereo_tone_reads_its_loudness_and_correlation() {
        let (shared, mut rt) = rig();
        // A 1 kHz sine at -20 dBFS on both channels reads about -20 LUFS (stereo sum +3 dB,
        // K-weighting about +0.7 dB at 1 kHz, offset -0.691).
        let amplitude = 0.1 * core::f32::consts::SQRT_2;
        let tone = sine(4 * 48_000, amplitude);
        feed(&mut rt, &tone, &tone, 480);
        let s = shared.snapshot();
        for value in [s.momentary, s.short_term, s.integrated] {
            let value = value.unwrap();
            assert!((value + 17.0).abs() < 0.5, "{value}");
        }
        assert!((s.correlation - 1.0).abs() < 1.0e-3);
        assert!(s.side < 1.0e-3);
        assert!((s.sample_peak_db.unwrap() + 17.0).abs() < 0.1);
        assert!(s.true_peak_db.unwrap() >= s.sample_peak_db.unwrap() - 0.01);
        assert!((s.rms_db.unwrap() + 20.0).abs() < 0.1);
        assert!((s.seconds - 4.0).abs() < 1.0e-6);
        assert!(s.range.is_some());

        // Opposite phase: correlation -1, all side.
        let inverted: Vec<f32> = tone.iter().map(|s| -s).collect();
        feed(&mut rt, &tone[..48_000], &inverted[..48_000], 480);
        let s = shared.snapshot();
        assert!((s.correlation + 1.0).abs() < 1.0e-3);
        assert!((s.side - 1.0).abs() < 1.0e-3);
    }

    #[test]
    fn a_reset_empties_the_snapshot_at_once_and_the_meter_starts_over() {
        let (shared, mut rt) = rig();
        let tone = sine(48_000, 0.5);
        feed(&mut rt, &tone, &tone, 512);
        assert!(shared.snapshot().momentary.is_some());
        shared.reset();
        assert_eq!(shared.snapshot().momentary, None);
        assert_eq!(shared.snapshot().seconds, 0.0);
        feed(&mut rt, &tone[..9600], &tone[..9600], 512);
        let s = shared.snapshot();
        assert!((s.seconds - 0.2).abs() < 1.0e-6, "{}", s.seconds);
        assert_eq!(s.momentary, None);
    }

    /// As in 1.x: right after a reset a few samples already
    /// show their peak, but there is no integrated loudness yet.
    #[test]
    fn a_reset_meter_shows_a_short_burst_peak_but_no_integrated_loudness() {
        let (shared, mut rt) = rig();
        let tone = sine(96_000, 0.9);
        feed(&mut rt, &tone, &tone, 512);
        assert!(shared.snapshot().integrated.is_some());
        shared.reset();
        let burst = [0.5f32; 17];
        feed(&mut rt, &burst, &burst, 512);
        let s = shared.snapshot();
        let peak = s.sample_peak_db.unwrap();
        assert!((peak + 6.0206).abs() < 0.01, "{peak}");
        assert_eq!(s.integrated, None);
    }

    #[test]
    fn a_paused_meter_keeps_its_values_and_a_bad_sample_marks_the_reading() {
        let (shared, mut rt) = rig();
        let tone = sine(48_000, 0.5);
        feed(&mut rt, &tone, &tone, 512);
        let before = shared.snapshot();
        shared.set_paused(true);
        feed(&mut rt, &tone, &tone, 512);
        let paused = shared.snapshot();
        assert!(paused.paused);
        assert_eq!(paused.seconds, before.seconds);
        shared.set_paused(false);
        let mut bad = tone[..512].to_vec();
        bad[7] = f32::NAN;
        feed(&mut rt, &bad, &tone[..512], 512);
        let s = shared.snapshot();
        assert!(!s.valid);
        assert!(s.momentary.unwrap().is_finite());
    }
}
