//! The volume gate of a mixer strip: a freely drawn volume curve that repeats in
//! time with the song. It is part of the Advanced Mixer's console strip and runs right behind
//! the console's EQ and dynamics, before the fader, on tracks and on pattern mixer channels.
//!
//! The curve is an [`AutomationLane`], read by the same evaluator every volume lane uses
//! ([`AutomationLane::fill`]), over one cycle: position 0 is the start of the cycle, 1 its end.
//! The cycle is locked to the song's beat 0, sample by sample, so an export plays exactly what
//! the transport plays at any block size. While the transport stands the cycle runs on at the
//! tempo under the playhead (for live inputs and ringing tails).
//!
//! The gain is `1 - depth * (1 - curve)`, followed by a one-pole glide of `smooth_ms`: a drawn
//! vertical edge then ends in a short fade, not in a click. A strip without a gate has no state
//! and no work; a gate that is off glides to exactly 1 and then leaves the signal untouched.

use hyperion_core::AudioViewMut;

use crate::automation::{AutomationLane, AutomationPoint, LaneCursor, fill_sample_beats};
use crate::tempo::TempoMap;

/// Shortest cycle in beats (a 1/64 note).
pub const CYCLE_MIN: f64 = 0.0625;
/// Longest cycle in beats (16 bars of 4/4).
pub const CYCLE_MAX: f64 = 64.0;
/// Longest glide in milliseconds.
pub const SMOOTH_MAX_MS: f32 = 50.0;
/// Frames evaluated at a time (the scratch lives on the stack).
const CHUNK: usize = 64;
/// A glide this close to its end has arrived.
const SETTLED: f32 = 1e-5;

/// The volume gate of one strip.
#[derive(Debug, Clone, PartialEq)]
pub struct VolumeGateDesc {
    /// The gate runs. Off, the signal passes untouched.
    pub on: bool,
    /// Length of one cycle in quarter-note beats ([`CYCLE_MIN`]..=[`CYCLE_MAX`]).
    pub cycle_beats: f64,
    /// How far the curve pulls the level down, 0 (not at all) ..= 1 (to silence).
    pub depth: f32,
    /// Time constant of the glide behind the curve in ms, 0..=[`SMOOTH_MAX_MS`].
    pub smooth_ms: f32,
    /// The curve over one cycle: [`AutomationPoint::beat`] is the place in the cycle, 0..=1,
    /// [`AutomationPoint::value`] the level, 0..=1. Without points the level stays at 1.
    pub points: Vec<AutomationPoint>,
}

/// Where the block sits in time.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GateTime<'a> {
    pub(crate) tempo: &'a TempoMap,
    /// Timeline sample of the first frame.
    pub(crate) position: i64,
    /// The timeline moves with the block.
    pub(crate) rolling: bool,
}

/// The running gate of one strip.
#[derive(Debug)]
pub(crate) struct VolumeGateRt {
    curve: AutomationLane,
    cursor: LaneCursor,
    on: bool,
    cycle: f64,
    depth: f32,
    /// Share of the way to the target covered per sample.
    glide: f32,
    sample_rate: f64,
    /// The gain now.
    gain: f32,
    /// The next block starts at the curve's own value, without a glide.
    snap: bool,
    /// Beat position the cycle goes on from while the transport stands.
    beat: f64,
}

fn finite(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

impl VolumeGateRt {
    /// The gate of `desc`; it starts at the curve's value. Allocates.
    pub(crate) fn new(desc: &VolumeGateDesc, sample_rate: f64) -> Self {
        let smooth = f64::from(finite(desc.smooth_ms, 0.0).clamp(0.0, SMOOTH_MAX_MS)) / 1000.0;
        #[allow(clippy::cast_possible_truncation, reason = "a share of 0..=1")]
        let glide = if smooth * sample_rate > 0.0 {
            (1.0 - (-1.0 / (smooth * sample_rate)).exp()) as f32
        } else {
            1.0
        };
        let cycle = if desc.cycle_beats.is_finite() {
            desc.cycle_beats.clamp(CYCLE_MIN, CYCLE_MAX)
        } else {
            1.0
        };
        Self {
            curve: AutomationLane::from_points(desc.points.iter().map(|p| AutomationPoint {
                beat: p.beat.clamp(0.0, 1.0),
                value: finite(p.value, 1.0).clamp(0.0, 1.0),
                curve: finite(p.curve, 0.0).clamp(-1.0, 1.0),
                shape: p.shape,
            })),
            cursor: LaneCursor::new(),
            on: desc.on,
            cycle,
            depth: finite(desc.depth, 1.0).clamp(0.0, 1.0),
            glide,
            sample_rate,
            gain: 1.0,
            snap: true,
            beat: 0.0,
        }
    }

    /// Goes on where `old` is: its gain and its clock. Real-time safe.
    pub(crate) fn adopt(&mut self, old: &Self) {
        self.gain = old.gain;
        self.snap = old.snap;
        self.beat = old.beat;
    }

    /// The strip's first gate on a playing track: glides in from the plain signal.
    pub(crate) fn glide_in(&mut self) {
        self.gain = 1.0;
        self.snap = false;
    }

    /// The strip has no gate any more: glides back to the plain signal.
    pub(crate) fn release(&mut self) {
        self.on = false;
        self.snap = false;
    }

    /// Nothing left to do: off and back at the plain signal.
    pub(crate) fn idle(&self) -> bool {
        !self.on && self.gain.to_bits() == 1.0f32.to_bits()
    }

    /// The timeline jumped: the next block starts at the curve's value there.
    pub(crate) fn located(&mut self) {
        self.snap = true;
    }

    /// Shapes `main`, whose first frame sits at `time`. Real-time safe.
    pub(crate) fn process(&mut self, main: &mut AudioViewMut<'_>, time: GateTime<'_>) {
        if self.idle() {
            // Switched on from here it glides in.
            self.snap = false;
            return;
        }
        let frames = main.frames();
        let mut beats = [0.0f64; CHUNK];
        let mut gains = [0.0f32; CHUNK];
        let step = time.tempo.bpm_at_sample(time.position) / (60.0 * self.sample_rate);
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(CHUNK);
            let (beats, gains) = (&mut beats[..n], &mut gains[..n]);
            if time.rolling {
                let start = time
                    .position
                    .saturating_add(i64::try_from(done).unwrap_or(i64::MAX));
                fill_sample_beats(time.tempo, start, beats);
                self.beat = beats[n - 1] + step;
            } else {
                for b in beats.iter_mut() {
                    *b = self.beat;
                    self.beat += step;
                }
                // The free clock stays small, so it keeps its precision.
                self.beat = self.beat.rem_euclid(self.cycle);
            }
            self.gains(beats, gains);
            for channel in main.channels_mut() {
                for (s, g) in channel[done..done + n].iter_mut().zip(gains.iter()) {
                    *s *= g;
                }
            }
            done += n;
        }
    }

    /// The gains at `beats` into `gains`; `beats` is left in cycle positions.
    fn gains(&mut self, beats: &mut [f64], gains: &mut [f32]) {
        if self.on {
            for b in beats.iter_mut() {
                *b = (*b / self.cycle).rem_euclid(1.0);
            }
            // An empty curve leaves the level alone.
            gains.fill(1.0);
            let _ = self.curve.fill(beats, &mut self.cursor, gains);
            for g in gains.iter_mut() {
                *g = 1.0 - self.depth * (1.0 - *g);
            }
        } else {
            gains.fill(1.0);
        }
        if core::mem::take(&mut self.snap)
            && let Some(first) = gains.first()
        {
            self.gain = *first;
        }
        let mut gain = self.gain;
        for g in gains.iter_mut() {
            let way = *g - gain;
            gain = if way.abs() < SETTLED {
                *g
            } else {
                gain + way * self.glide
            };
            *g = gain;
        }
        self.gain = gain;
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::float_cmp,
        clippy::cast_precision_loss,
        reason = "test code"
    )]

    use hyperion_core::{AudioBuffer, TimeSignature};

    use super::*;

    const SR: f64 = 48_000.0;
    /// 120 bpm: one beat.
    const BEAT: usize = 24_000;

    fn tempo() -> TempoMap {
        TempoMap::constant(SR, 120.0, TimeSignature::COMMON)
    }

    /// The user's picture: up from silence, steeper and steeper, then a vertical drop.
    fn pump() -> VolumeGateDesc {
        let mut start = AutomationPoint::new(0.0, 0.0);
        start.curve = 0.5;
        VolumeGateDesc {
            on: true,
            cycle_beats: 1.0,
            depth: 1.0,
            smooth_ms: 0.0,
            points: vec![start, AutomationPoint::new(1.0, 1.0)],
        }
    }

    fn play(rt: &mut VolumeGateRt, from: i64, frames: usize, block: usize) -> Vec<f32> {
        let tempo = tempo();
        let mut out = Vec::with_capacity(frames);
        let mut buffer = AudioBuffer::new(2, block);
        while out.len() < frames {
            let n = block.min(frames - out.len());
            buffer.set_frames(n);
            for ch in 0..2 {
                buffer.channel_mut(ch)[..n].fill(1.0);
            }
            let position = from + i64::try_from(out.len()).unwrap();
            rt.process(
                &mut buffer.view_mut(),
                GateTime {
                    tempo: &tempo,
                    position,
                    rolling: true,
                },
            );
            assert_eq!(buffer.channel(0)[..n], buffer.channel(1)[..n]);
            out.extend_from_slice(&buffer.channel(0)[..n]);
        }
        out
    }

    #[test]
    fn the_drawn_curve_repeats_on_every_beat_with_a_vertical_drop() {
        let out = play(&mut VolumeGateRt::new(&pump(), SR), 0, 2 * BEAT, 256);
        for beat in 0..2 {
            for part in [0.0f64, 0.25, 0.5, 0.75, 0.9] {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let at = beat * BEAT + (part * BEAT as f64) as usize;
                let want = part.powi(3);
                assert!(
                    (f64::from(out[at]) - want).abs() < 1e-4,
                    "beat {beat} at {part}: {} instead of {want}",
                    out[at]
                );
            }
        }
        assert!(out[BEAT - 1] > 0.999, "{}", out[BEAT - 1]);
        assert_eq!(out[BEAT], 0.0, "the drop is one sample wide");
    }

    #[test]
    fn the_block_size_changes_no_sample() {
        let mut desc = pump();
        desc.smooth_ms = 2.0;
        desc.cycle_beats = 0.75;
        let whole = play(&mut VolumeGateRt::new(&desc, SR), 1_234, 60_000, 512);
        for block in [1, 31, 64, 65, 480] {
            let parts = play(&mut VolumeGateRt::new(&desc, SR), 1_234, 60_000, block);
            assert_eq!(whole, parts, "block {block}");
        }
    }

    #[test]
    fn off_no_depth_and_no_points_leave_the_signal_bit_exact() {
        let mut off = pump();
        off.on = false;
        let mut flat = pump();
        flat.depth = 0.0;
        let mut empty = pump();
        empty.points.clear();
        for desc in [off, flat, empty] {
            let out = play(&mut VolumeGateRt::new(&desc, SR), 100, BEAT, 256);
            assert!(out.iter().all(|s| s.to_bits() == 1.0f32.to_bits()));
        }
    }

    #[test]
    fn depth_lifts_the_floor_and_the_glide_bounds_the_step() {
        let mut desc = pump();
        desc.depth = 0.5;
        let out = play(&mut VolumeGateRt::new(&desc, SR), 0, BEAT, 256);
        assert_eq!(out[0], 0.5);
        assert!((out[BEAT / 2] - (0.5 + 0.5 * 0.125)).abs() < 1e-4);
        desc.depth = 1.0;
        desc.smooth_ms = 2.0;
        let out = play(&mut VolumeGateRt::new(&desc, SR), 0, 2 * BEAT, 256);
        let step = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        // 2 ms at 48 kHz: 1/96 of the way per sample.
        assert!(step < 0.011, "{step}");
        // And 10 ms behind the drop the level is down.
        assert!(out[BEAT + 480] < 0.01, "{}", out[BEAT + 480]);
    }

    #[test]
    fn a_new_plan_goes_on_and_a_removed_gate_glides_back_to_the_plain_signal() {
        let mut desc = pump();
        desc.smooth_ms = 2.0;
        let mut rt = VolumeGateRt::new(&desc, SR);
        let before = play(&mut rt, 0, 1_000, 256);
        let mut next = VolumeGateRt::new(&desc, SR);
        next.adopt(&rt);
        let after = play(&mut next, 1_000, 1_000, 256);
        assert!((after[0] - before[999]).abs() < 1e-3);
        next.release();
        let out = play(&mut next, 2_000, 4_800, 256);
        assert!(out[0] < 0.02, "no jump: {}", out[0]);
        assert_eq!(out[4_799], 1.0);
        assert!(next.idle());
        // The first gate on a playing strip comes in from the plain signal.
        let mut first = VolumeGateRt::new(&desc, SR);
        first.glide_in();
        let out = play(&mut first, 0, 4_800, 256);
        assert!(out[0] > 0.98, "{}", out[0]);
        assert!(out[1_000] < 0.01, "{}", out[1_000]);
    }

    #[test]
    fn a_standing_transport_keeps_the_cycle_running_at_the_tempo() {
        let tempo = tempo();
        let mut rt = VolumeGateRt::new(&pump(), SR);
        let _ = play(&mut rt, 0, BEAT / 2, 256);
        let mut buffer = AudioBuffer::new(2, BEAT);
        buffer.view_mut().fill(1.0);
        rt.process(
            &mut buffer.view_mut(),
            GateTime {
                tempo: &tempo,
                position: i64::try_from(BEAT / 2).unwrap(),
                rolling: false,
            },
        );
        let out = buffer.channel(0);
        assert!((out[0] - 0.125).abs() < 1e-3, "{}", out[0]);
        assert!(out[BEAT / 2 - 10] > 0.99);
        assert!(out[BEAT / 2 + 10] < 0.01);
    }

    #[test]
    fn wild_numbers_are_held_in_range() {
        let desc = VolumeGateDesc {
            on: true,
            cycle_beats: f64::NAN,
            depth: 9.0,
            smooth_ms: f32::NAN,
            points: vec![
                AutomationPoint::new(-3.0, 7.0),
                AutomationPoint::new(f64::NAN, 0.0),
                AutomationPoint::new(2.0, f32::NAN),
            ],
        };
        let out = play(&mut VolumeGateRt::new(&desc, SR), -5_000, BEAT, 256);
        assert!(out.iter().all(|s| (0.0..=1.0).contains(s)));
    }
}
