//! Track pitch stage: a held pitch bend and a vibrato on a whole track's signal, driven by
//! automation lanes on the reserved chain slot [`SLOT`] (behaviour reference: 1.x track pitch).
//!
//! The lanes are stored like plug-in parameter lanes of slot `-2` (parameter [`BEND`],
//! [`DEPTH`], [`RATE`]), so 1.x projects play as saved. Lane values are normalised `0..=1`:
//!
//! * Bend: `0..=1` is `-12..=+12` semitones, 0.5 is no bend ([`bend_semitones`]).
//! * Vibrato depth: `0..=1` is `0..=100` cents of peak deviation ([`vibrato_cents`]).
//! * Vibrato rate: `0..=1` is `0.5..=12` Hz ([`vibrato_hz`]).
//!
//! Where it sits: behind the insert chain's output levels, in front of the console's EQ and
//! dynamics, the pre-fader taps, the mono switch and the fader. A freeze render therefore
//! holds it and a frozen track does not run it again. The lanes are read at the start of each
//! segment where the chain's output sits on the timeline, while the transport rolls (live or
//! offline) and the track's automation mode is not Off; otherwise the stage glides to neutral.
//!
//! How it sounds:
//!
//! * The bend is a two-head rotating delay over a 50 ms window, the heads cross-faded by
//!   `sin²`. It is faded in over 25 ms only while a bend is set and faded out when it goes
//!   back to neutral.
//! * The vibrato is a delay that swings between zero and twice its depth along
//!   `1 - cos(phase)`, sized so that its peak pitch deviation is the depth in cents. Its rest
//!   point is no delay, so it adds no latency.
//! * Bend, rate and depth follow their targets through a 12 ms one-pole glide.
//!
//! Neutral values are an exact bypass: once the bend has faded out and the depth has settled,
//! the signal passes bit for bit and only the history lines are written (so a bend that starts
//! in the middle of a note has material). The stage adds no latency.
//!
//! Real-time: the lines are allocated in [`TrackPitchRt::new`] (plan compile); processing
//! neither allocates nor locks.

use crate::automation::AutomationLane;
use hyperion_core::AudioViewMut;

/// The reserved chain slot of the track pitch lanes (1.x saved the same sentinel).
pub const SLOT: i32 = -2;
/// Parameter index of the pitch bend lane.
pub const BEND: i32 = 0;
/// Parameter index of the vibrato depth lane.
pub const DEPTH: i32 = 1;
/// Parameter index of the vibrato rate lane.
pub const RATE: i32 = 2;
/// Number of track pitch parameters.
pub const COUNT: usize = 3;

/// Normalised values of no bend, no vibrato and the default 5.5 Hz rate.
pub const NEUTRAL: [f32; COUNT] = [0.5, 0.0, (5.5 - 0.5) / 11.5];

/// `true` for a lane of the track pitch stage (slot [`SLOT`], parameter `0..3`).
pub const fn is_track_pitch_lane(slot: i32, parameter: i32) -> bool {
    slot == SLOT && parameter >= BEND && parameter <= RATE
}

/// Semitones of a normalised bend value.
pub fn bend_semitones(value: f32) -> f32 {
    (value.clamp(0.0, 1.0) - 0.5) * 24.0
}

/// Cents of a normalised vibrato depth value.
pub fn vibrato_cents(value: f32) -> f32 {
    value.clamp(0.0, 1.0) * 100.0
}

/// Hertz of a normalised vibrato rate value.
pub fn vibrato_hz(value: f32) -> f32 {
    0.5 + value.clamp(0.0, 1.0) * 11.5
}

/// The track pitch lanes of a track ([`TrackDesc::track_pitch`](crate::session::TrackDesc::track_pitch)),
/// normalised values. A missing or empty lane holds its parameter at [`NEUTRAL`].
#[derive(Debug, Clone, Default)]
pub struct TrackPitchLanes {
    /// Pitch bend ([`BEND`]).
    pub bend: Option<AutomationLane>,
    /// Vibrato depth ([`DEPTH`]).
    pub depth: Option<AutomationLane>,
    /// Vibrato rate ([`RATE`]).
    pub rate: Option<AutomationLane>,
}

impl TrackPitchLanes {
    /// The lane of `parameter` ([`BEND`], [`DEPTH`] or [`RATE`]), `None` for any other index.
    pub const fn lane_mut(&mut self, parameter: i32) -> Option<&mut Option<AutomationLane>> {
        match parameter {
            BEND => Some(&mut self.bend),
            DEPTH => Some(&mut self.depth),
            RATE => Some(&mut self.rate),
            _ => None,
        }
    }

    /// `true` when no lane has a point: the track needs no stage.
    pub fn is_empty(&self) -> bool {
        [&self.bend, &self.depth, &self.rate]
            .iter()
            .all(|lane| lane.as_ref().is_none_or(AutomationLane::is_empty))
    }

    /// The normalised values at `beat` (neutral where a lane is missing or empty).
    /// Real-time safe.
    pub fn values_at(&self, beat: f64) -> [f32; COUNT] {
        let at = |lane: &Option<AutomationLane>, neutral: f32| {
            lane.as_ref()
                .and_then(|l| l.value_at(beat))
                .filter(|v| v.is_finite())
                .map_or(neutral, |v| v.clamp(0.0, 1.0))
        };
        [
            at(&self.bend, NEUTRAL[0]),
            at(&self.depth, NEUTRAL[1]),
            at(&self.rate, NEUTRAL[2]),
        ]
    }
}

/// A bend smaller than this (semitones) counts as none.
const BEND_THRESHOLD: f32 = 0.004;
/// A vibrato smaller than this (cents) counts as none.
const DEPTH_THRESHOLD: f32 = 0.01;
/// A settled depth below this (samples) snaps to zero.
const DEPTH_SNAP: f32 = 1.0e-4;
/// Width of the rotating window, seconds (at least [`MIN_WINDOW`] samples).
const WINDOW_SECONDS: f64 = 0.05;
const MIN_WINDOW: f64 = 256.0;
/// Longest vibrato delay line, seconds.
const VIBRATO_SECONDS: f64 = 0.045;
/// Glide time of bend, rate and depth, seconds.
const GLIDE_SECONDS: f64 = 0.012;
/// Fade time of the bend heads in and out, seconds.
const ENGAGE_SECONDS: f64 = 0.025;
/// Channels the stage runs (left and right).
const CHANNELS: usize = 2;

/// Running state of one track's pitch stage (allocated at plan compile, carried across plans).
#[derive(Debug)]
pub(crate) struct TrackPitchRt {
    sample_rate: f64,
    /// Rotating window, samples.
    window: f64,
    bend_mask: usize,
    vib_mask: usize,
    /// `CHANNELS` lines of `bend_mask + 1` samples each.
    bend_lines: Vec<f32>,
    /// `CHANNELS` lines of `vib_mask + 1` samples each.
    vib_lines: Vec<f32>,
    bend_write: usize,
    vib_write: usize,
    /// Delay of the first head, `0..window`.
    head: f64,
    /// Bend heads' share of the output, `0..=1`.
    engage: f32,
    bend: f32,
    rate: f32,
    /// Vibrato delay amplitude, samples.
    depth: f32,
    phase: f64,
    target: [f32; COUNT],
    glide: f32,
    engage_step: f32,
}

impl TrackPitchRt {
    /// A stage for `sample_rate` at rest (allocates its lines).
    pub(crate) fn new(sample_rate: f64) -> Self {
        let sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let window = (sample_rate * WINDOW_SECONDS).max(MIN_WINDOW);
        let bend_len = line_len(window + 16.0);
        let vib_len = line_len(sample_rate * VIBRATO_SECONDS + 16.0);
        #[allow(clippy::cast_possible_truncation, reason = "coefficients fit f32")]
        let (glide, engage_step) = (
            (1.0 - (-1.0 / (GLIDE_SECONDS * sample_rate)).exp()) as f32,
            (1.0 / (ENGAGE_SECONDS * sample_rate)) as f32,
        );
        Self {
            sample_rate,
            window,
            bend_mask: bend_len - 1,
            vib_mask: vib_len - 1,
            bend_lines: vec![0.0; CHANNELS * bend_len],
            vib_lines: vec![0.0; CHANNELS * vib_len],
            bend_write: 0,
            vib_write: 0,
            head: window * 0.5,
            engage: 0.0,
            bend: 0.0,
            rate: vibrato_hz(NEUTRAL[2]),
            depth: 0.0,
            phase: 0.0,
            target: NEUTRAL,
            glide,
            engage_step,
        }
    }

    /// The sample rate the lines were sized for.
    pub(crate) const fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Sets the normalised targets ([`TrackPitchLanes::values_at`], or [`NEUTRAL`]).
    pub(crate) fn set_targets(&mut self, values: [f32; COUNT]) {
        for (target, value) in self.target.iter_mut().zip(values) {
            if value.is_finite() {
                *target = value.clamp(0.0, 1.0);
            }
        }
    }

    /// `true` while the stage changes the signal (else it only records history).
    pub(crate) fn active(&self) -> bool {
        self.engage > 0.0
            || self.depth > DEPTH_SNAP
            || bend_semitones(self.target[0]).abs() > BEND_THRESHOLD
            || vibrato_cents(self.target[1]) > DEPTH_THRESHOLD
    }

    /// Runs the stage over the first two channels of `main` (a mono track: the first one).
    pub(crate) fn process(&mut self, main: &mut AudioViewMut<'_>) {
        match main.num_channels() {
            0 => {}
            1 => self.run(main.channel_mut(0), None),
            _ => {
                let (left, right) = main.channel_pair_mut(0, 1);
                self.run(left, Some(right));
            }
        }
    }

    fn run(&mut self, left: &mut [f32], mut right: Option<&mut [f32]>) {
        let frames = right
            .as_deref()
            .map_or(left.len(), |r| r.len().min(left.len()));
        let bend_len = self.bend_mask + 1;
        let vib_len = self.vib_mask + 1;
        if !self.active() {
            for i in 0..frames {
                let r = right.as_deref().map_or(0.0, |r| r[i]);
                for (ch, x) in [left[i], r].into_iter().enumerate() {
                    self.bend_lines[ch * bend_len + self.bend_write] = x;
                    self.vib_lines[ch * vib_len + self.vib_write] = x;
                }
                self.bend_write = (self.bend_write + 1) & self.bend_mask;
                self.vib_write = (self.vib_write + 1) & self.vib_mask;
            }
            return;
        }

        let bend_target = bend_semitones(self.target[0]);
        let engage_target = if bend_target.abs() > BEND_THRESHOLD {
            1.0
        } else {
            0.0
        };
        let rate_target = vibrato_hz(self.target[2]);
        // Peak pitch ratio minus one; the delay amplitude that gives it at the current rate.
        let deviation = (f64::from(vibrato_cents(self.target[1])) / 1200.0).exp2() - 1.0;
        #[allow(clippy::cast_precision_loss, reason = "line length is small")]
        let max_depth = (vib_len / 2 - 4) as f32;
        let tau = core::f64::consts::TAU;

        for i in 0..frames {
            self.bend += (bend_target - self.bend) * self.glide;
            self.rate += (rate_target - self.rate) * self.glide;
            self.engage = if engage_target > self.engage {
                (self.engage + self.engage_step).min(engage_target)
            } else {
                (self.engage - self.engage_step).max(engage_target)
            };
            let omega = tau * f64::from(self.rate) / self.sample_rate;
            #[allow(clippy::cast_possible_truncation, reason = "a delay in samples")]
            let depth_target = ((deviation / omega.max(1.0e-9)) as f32).clamp(0.0, max_depth);
            self.depth += (depth_target - self.depth) * self.glide;
            if depth_target <= 0.0 && self.depth < DEPTH_SNAP {
                self.depth = 0.0;
            }

            // The heads drift through the window at (1 - ratio) samples per sample.
            let (mut d1, mut d2, mut g1, mut g2) = (0.0, 0.0, 0.0_f32, 0.0_f32);
            if self.engage > 0.0 {
                let ratio = (f64::from(self.bend) / 12.0).exp2();
                self.head = (self.head + 1.0 - ratio).rem_euclid(self.window);
                d1 = self.head;
                d2 = (self.head + self.window * 0.5).rem_euclid(self.window);
                let s = (core::f64::consts::PI * d1 / self.window).sin();
                #[allow(clippy::cast_possible_truncation, reason = "a gain")]
                {
                    g1 = (s * s) as f32;
                }
                g2 = 1.0 - g1;
            }
            let vib_delay = if self.depth > 0.0 {
                f64::from(self.depth) * (1.0 - self.phase.cos())
            } else {
                0.0
            };
            self.phase += omega;
            if self.phase >= tau {
                self.phase -= tau;
            }

            for ch in 0..CHANNELS {
                let sample = match (ch, right.as_deref_mut()) {
                    (0, _) => &mut left[i],
                    (_, Some(r)) => &mut r[i],
                    (_, None) => break,
                };
                let dry = *sample;
                let bend_line = &mut self.bend_lines[ch * bend_len..(ch + 1) * bend_len];
                bend_line[self.bend_write] = dry;
                let mut y = dry;
                if self.engage > 0.0 {
                    let shifted = g1 * read(bend_line, self.bend_mask, self.bend_write, d1)
                        + g2 * read(bend_line, self.bend_mask, self.bend_write, d2);
                    y = dry + (shifted - dry) * self.engage;
                }
                let vib_line = &mut self.vib_lines[ch * vib_len..(ch + 1) * vib_len];
                vib_line[self.vib_write] = y;
                if vib_delay > 0.0 {
                    y = read(vib_line, self.vib_mask, self.vib_write, vib_delay);
                }
                *sample = y;
            }
            // A mono track keeps the right line silent.
            if right.is_none() {
                self.bend_lines[bend_len + self.bend_write] = 0.0;
                self.vib_lines[vib_len + self.vib_write] = 0.0;
            }
            self.bend_write = (self.bend_write + 1) & self.bend_mask;
            self.vib_write = (self.vib_write + 1) & self.vib_mask;
        }
        if self.engage <= 0.0 {
            self.head = self.window * 0.5;
        }
    }
}

/// The power of two at or above `samples`.
fn line_len(samples: f64) -> usize {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a positive line length of well under a second"
    )]
    let samples = samples.ceil().max(1.0) as usize;
    samples.next_power_of_two()
}

/// Cubic (Catmull-Rom) read of `line` `delay` samples behind `newest`.
fn read(line: &[f32], mask: usize, newest: usize, delay: f64) -> f32 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "delay is non-negative and shorter than the line"
    )]
    let whole = delay.max(0.0) as usize;
    #[allow(clippy::cast_possible_truncation, reason = "fraction in 0..1")]
    let t = 1.0 - (delay - whole as f64) as f32;
    let back = |n: usize| line[newest.wrapping_sub(n) & mask];
    // From the older sample (back `whole + 1`) at t = 0 to the newer (back `whole`) at t = 1.
    let p0 = back(whole + 2);
    let p1 = back(whole + 1);
    let p2 = back(whole);
    let p3 = back(whole.saturating_sub(1));
    p1 + 0.5
        * t
        * ((p2 - p0)
            + t * ((2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) + t * (3.0 * (p1 - p2) + p3 - p0)))
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bit-exact bypass is the point; test signal lengths from seconds"
)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    const SR: f64 = 48_000.0;
    const BLOCK: usize = 256;

    fn noise(frames: usize, seed: u32) -> Vec<f32> {
        let mut state = seed.wrapping_mul(2_654_435_761).max(1);
        (0..frames)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                #[allow(clippy::cast_precision_loss, reason = "test noise")]
                let v = (state as f32 / u32::MAX as f32) * 2.0 - 1.0;
                v * 0.5
            })
            .collect()
    }

    fn sine(frames: usize, hz: f64) -> Vec<f32> {
        #[allow(clippy::cast_possible_truncation, reason = "test signal")]
        (0..frames)
            .map(|i| {
                #[allow(clippy::cast_precision_loss, reason = "test signal")]
                let t = i as f64 / SR;
                (0.5 * (core::f64::consts::TAU * hz * t).sin()) as f32
            })
            .collect()
    }

    /// Runs `left`/`right` through `stage` in blocks, `targets(block)` set before each.
    fn run(
        stage: &mut TrackPitchRt,
        left: &[f32],
        right: &[f32],
        targets: impl Fn(usize) -> [f32; COUNT],
    ) -> (Vec<f32>, Vec<f32>) {
        let mut out = (Vec::new(), Vec::new());
        for (b, (l, r)) in left.chunks(BLOCK).zip(right.chunks(BLOCK)).enumerate() {
            let mut buffer = AudioBuffer::new(2, l.len());
            buffer.channel_mut(0).copy_from_slice(l);
            buffer.channel_mut(1).copy_from_slice(r);
            stage.set_targets(targets(b));
            stage.process(&mut buffer.view_mut());
            out.0.extend_from_slice(buffer.channel(0));
            out.1.extend_from_slice(buffer.channel(1));
        }
        out
    }

    /// Mean frequency from rising zero crossings over `signal`.
    fn frequency(signal: &[f32]) -> f64 {
        let crossings: Vec<usize> = signal
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[0] <= 0.0 && w[1] > 0.0)
            .map(|(i, _)| i)
            .collect();
        let (first, last) = (crossings[0], crossings[crossings.len() - 1]);
        #[allow(clippy::cast_precision_loss, reason = "test measure")]
        let periods = (crossings.len() - 1) as f64;
        #[allow(clippy::cast_precision_loss, reason = "test measure")]
        let span = (last - first) as f64;
        periods * SR / span
    }

    #[test]
    fn the_value_maps_match_the_lane_ranges() {
        assert_eq!(bend_semitones(0.0), -12.0);
        assert_eq!(bend_semitones(0.5), 0.0);
        assert_eq!(bend_semitones(1.0), 12.0);
        assert_eq!(vibrato_cents(1.0), 100.0);
        assert_eq!(vibrato_hz(0.0), 0.5);
        assert_eq!(vibrato_hz(1.0), 12.0);
        assert!((vibrato_hz(NEUTRAL[2]) - 5.5).abs() < 1e-6);
        assert!(is_track_pitch_lane(-2, 0) && is_track_pitch_lane(-2, 2));
        assert!(!is_track_pitch_lane(-2, 3) && !is_track_pitch_lane(-1, 0));
        let lanes = TrackPitchLanes::default();
        assert!(lanes.is_empty());
        assert_eq!(lanes.values_at(3.0), NEUTRAL);
    }

    #[test]
    fn neutral_values_pass_the_signal_bit_for_bit() {
        let left = noise(SR as usize, 1);
        let right = noise(SR as usize, 2);
        let mut stage = TrackPitchRt::new(SR);
        let (l, r) = run(&mut stage, &left, &right, |_| NEUTRAL);
        assert_eq!(l, left);
        assert_eq!(r, right);
    }

    #[test]
    fn a_bend_shifts_the_pitch_and_neutral_returns_to_an_exact_bypass() {
        let frames = 2 * SR as usize;
        let left = sine(frames, 440.0);
        let right = left.clone();
        let mut stage = TrackPitchRt::new(SR);
        // +12 for the first second, neutral after.
        let half = frames / BLOCK / 2;
        let (l, _) = run(&mut stage, &left, &right, |b| {
            if b < half {
                [1.0, 0.0, NEUTRAL[2]]
            } else {
                NEUTRAL
            }
        });
        // Settled octave up between 0.2 s and 0.9 s.
        let up = frequency(&l[(0.2 * SR) as usize..(0.9 * SR) as usize]);
        assert!((up / 880.0 - 1.0).abs() < 0.02, "{up} Hz");
        // A down bend of 7 semitones.
        let mut stage = TrackPitchRt::new(SR);
        let down = (0.5 - 7.0 / 24.0) as f32;
        let (d, _) = run(&mut stage, &left, &right, |_| [down, 0.0, NEUTRAL[2]]);
        let want = 440.0 * (-7.0_f64 / 12.0).exp2();
        let got = frequency(&d[(0.2 * SR) as usize..(0.9 * SR) as usize]);
        assert!((got / want - 1.0).abs() < 0.02, "{got} Hz vs {want}");
        // 25 ms fade out after the change (one block late at most): exact again after 40 ms.
        let back = half * BLOCK + (0.04 * SR) as usize;
        assert_eq!(&l[back..], &left[back..]);
    }

    #[test]
    fn the_vibrato_swings_by_its_depth_and_rests_at_no_delay() {
        let frames = 2 * SR as usize;
        let left = sine(frames, 1000.0);
        let right = left.clone();
        let mut stage = TrackPitchRt::new(SR);
        // 100 cents at 4 Hz (rate 0.304...).
        let rate = (4.0 - 0.5) / 11.5;
        let (l, _) = run(&mut stage, &left, &right, |_| [0.5, 1.0, rate]);
        // Local frequency over 10 ms windows from 0.5 s on.
        let start = (0.5 * SR) as usize;
        let mut lo = f64::MAX;
        let mut hi = 0.0_f64;
        for chunk in l[start..].chunks((0.01 * SR) as usize) {
            let f = frequency(chunk);
            lo = lo.min(f);
            hi = hi.max(f);
        }
        let peak = (100.0_f64 / 1200.0).exp2();
        assert!(hi / 1000.0 > 1.0 + (peak - 1.0) * 0.8, "{hi}");
        assert!(hi / 1000.0 < 1.0 + (peak - 1.0) * 1.2, "{hi}");
        assert!(lo / 1000.0 < 1.0 - (peak - 1.0) * 0.8, "{lo}");
        // Depth back to 0: the delay glides out and the signal is exact again.
        let (tail, _) = run(&mut stage, &left, &right, |_| NEUTRAL);
        assert!(!stage.active());
        let settled = (0.5 * SR) as usize;
        assert_eq!(&tail[settled..], &left[settled..]);
    }

    #[test]
    fn a_mono_track_runs_its_one_channel() {
        let left = sine(SR as usize, 440.0);
        let mut stage = TrackPitchRt::new(SR);
        for chunk in left.chunks(BLOCK) {
            let mut buffer = AudioBuffer::new(1, chunk.len());
            buffer.channel_mut(0).copy_from_slice(chunk);
            stage.set_targets([1.0, 0.0, NEUTRAL[2]]);
            stage.process(&mut buffer.view_mut());
            assert!(buffer.channel(0).iter().all(|v| v.is_finite()));
        }
        assert!(stage.active());
    }
}
