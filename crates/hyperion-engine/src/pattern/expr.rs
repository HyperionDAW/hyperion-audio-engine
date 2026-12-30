//! Note expression curves, connection transition shapes and vibrato.
//!
//! Matches HyperION 1.x behaviour: the same segment and transition shapes, auto shapes and
//! pitch modulation. The arithmetic stays in `f32` so curves are bit-equal with 1.x projects.
//! Everything here is allocation-free.

use core::f32::consts::PI;

/// Shape of an expression segment or connection (the discriminants are
/// the project-file integers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExprShape {
    /// Straight line.
    #[default]
    Straight = 0,
    /// Smoothstep / power curve by tension.
    Curve = 1,
    /// `t^1.65`.
    Ramp = 2,
    /// Raised cosine.
    Wave = 3,
    /// Step at the half.
    Step = 4,
    /// Line plus a 4-cycle wobble.
    Wobble = 5,
    /// Line bent towards a triangle.
    Triangle = 6,
    /// Four rising teeth.
    Sawtooth = 7,
    /// Four stairs.
    Square = 8,
}

impl ExprShape {
    fn index(self) -> i32 {
        self as i32
    }
}

/// Target of a note expression curve or a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExprTarget {
    /// Pitch (the only target lane voices apply).
    #[default]
    Pitch,
    /// Pressure.
    Pressure,
    /// Timbre (CC 74).
    Timbre,
    /// Velocity (CC 11).
    Velocity,
    /// CC 1.
    Cc,
}

/// How a note's expression curve is generated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExprMode {
    /// Plain points (none by default).
    #[default]
    None,
    /// Generated from the AutoShape parameters.
    AutoShape,
    /// User-drawn points.
    ManualPoints,
}

/// Per-segment oscillator parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SegmentParams {
    /// Cycles per segment (0.0001..=256).
    pub cycles: f32,
    /// Oscillator depth (0..=1).
    pub depth: f32,
    /// Oscillator phase in radians.
    pub phase: f32,
    /// Curve tension (0..=1).
    pub tension: f32,
}

impl Default for SegmentParams {
    fn default() -> Self {
        Self {
            cycles: 4.0,
            depth: 0.15,
            phase: 0.0,
            tension: 0.5,
        }
    }
}

impl SegmentParams {
    fn sanitised(self) -> Self {
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            cycles: finite(self.cycles, 4.0).clamp(0.0001, 256.0),
            depth: finite(self.depth, 0.15).clamp(0.0, 1.0),
            phase: finite(self.phase, 0.0).clamp(0.0, core::f32::consts::TAU),
            tension: finite(self.tension, 0.5).clamp(0.0, 1.0),
        }
    }
}

/// One point of a note expression curve.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExprPoint {
    /// Normalised time in the note (0..=1).
    pub time: f64,
    /// Value (-1..=1 for pitch).
    pub value: f32,
    /// Shape of the segment that starts here.
    pub shape: ExprShape,
    /// Segment oscillator parameters; `None` uses the legacy shape evaluator.
    pub segment: Option<SegmentParams>,
    /// What the curve drives from this point on;
    /// `None` is the note's own target. See [`ExprCurve::target_at`].
    pub target: Option<ExprTarget>,
}

/// AutoShape parameters of a note.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoShape {
    /// Shape.
    pub shape: ExprShape,
    /// Depth.
    pub depth: f32,
    /// Cycles over the note.
    pub frequency: f32,
    /// Phase in radians.
    pub phase: f32,
    /// Offset added to oscillating shapes.
    pub bias: f32,
    /// Curve tension (0.5 = neutral).
    pub tension: f32,
    /// Triangle blend / wobble randomness.
    pub smoothing: f32,
    /// Start value of ramps.
    pub start_value: f32,
    /// End value of ramps.
    pub end_value: f32,
    /// Step count of the Step shape.
    pub step_count: i32,
}

impl Default for AutoShape {
    fn default() -> Self {
        Self {
            shape: ExprShape::Straight,
            depth: 0.7,
            frequency: 4.0,
            phase: 0.0,
            bias: 0.0,
            tension: 0.5,
            smoothing: 0.0,
            start_value: 0.0,
            end_value: 0.0,
            step_count: 8,
        }
    }
}

/// The progress `0..=1` of a segment of `shape` at `t` (`0..=1`), bent by its tension.
#[allow(
    clippy::float_cmp,
    reason = "the legacy code compares the tension with exactly 0.5"
)]
pub fn segment_shape(shape: ExprShape, t: f32, tension: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    match shape {
        ExprShape::Straight => t,
        ExprShape::Curve => {
            if tension == 0.5 {
                t * t * (3.0 - 2.0 * t)
            } else if tension > 0.5 {
                t.powf(1.0 + (tension - 0.5) * 6.0)
            } else {
                1.0 - (1.0 - t).powf(1.0 + (0.5 - tension) * 6.0)
            }
        }
        ExprShape::Ramp => t.powf(1.65),
        ExprShape::Wave => 0.5 * (1.0 - (t * PI).cos()),
        ExprShape::Step => {
            if t >= 0.5 {
                1.0
            } else {
                0.0
            }
        }
        ExprShape::Wobble => (t + 0.085 * (t * 2.0 * PI * 4.0).sin()).clamp(0.0, 1.0),
        ExprShape::Triangle => {
            let bend = (1.0 - (2.0 * t - 1.0).abs()) * 0.18;
            (t + if t < 0.5 { bend } else { -bend }).clamp(0.0, 1.0)
        }
        ExprShape::Sawtooth => {
            if t >= 1.0 {
                1.0
            } else {
                let steps = 4.0f32;
                let cell = (t * steps).floor() / steps;
                let frac = (t * steps) % 1.0 / steps;
                (cell + frac * 0.62).clamp(0.0, 1.0)
            }
        }
        ExprShape::Square => {
            if t >= 1.0 {
                1.0
            } else {
                (t * 4.0).floor() / 4.0
            }
        }
    }
}

/// Parameters of a connection transition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransitionShape {
    /// Shape.
    pub shape: ExprShape,
    /// Curve tension.
    pub tension: f32,
    /// Oscillation frequency (Wave / Wobble).
    pub frequency: f32,
    /// Oscillation phase.
    pub phase: f32,
    /// Oscillation depth.
    pub depth: f32,
}

impl Default for TransitionShape {
    fn default() -> Self {
        Self {
            shape: ExprShape::Curve,
            tension: 0.5,
            frequency: 4.0,
            phase: 0.0,
            depth: 0.5,
        }
    }
}

/// 0..=1 progress of a glide.
pub fn transition_shape(s: &TransitionShape, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let mut value = segment_shape(s.shape, t, s.tension);
    let envelope = (t * PI).sin();
    match s.shape {
        ExprShape::Wave => {
            let cycles = s.frequency.max(0.25);
            value = t
                + (t * 2.0 * PI * cycles + s.phase).sin()
                    * s.depth.clamp(0.0, 1.0)
                    * 0.22
                    * envelope;
        }
        ExprShape::Wobble => {
            let cycles = (s.frequency * 2.0).max(1.0);
            let square = if (t * cycles) % 1.0 < 0.5 { 1.0 } else { -1.0 };
            value = t + square * s.depth.clamp(0.0, 1.0) * 0.14 * envelope;
        }
        _ => {}
    }
    value.clamp(0.0, 1.0)
}

/// The value at `fraction` (`0..=1`) of the segment between the values `from` and `to`.
pub fn evaluate_segment(
    shape: ExprShape,
    fraction: f32,
    from: f32,
    to: f32,
    params: SegmentParams,
) -> f32 {
    let p = params.sanitised();
    let t = if fraction.is_finite() { fraction } else { 0.0 }.clamp(0.0, 1.0);
    let from = if from.is_finite() { from } else { 0.0 }.clamp(-1.0, 1.0);
    let to = if to.is_finite() { to } else { 0.0 }.clamp(-1.0, 1.0);
    if t <= 0.0 {
        return from;
    }
    if t >= 1.0 {
        return to;
    }
    // The legacy literal 3.14159265359f rounds to `f32::consts::PI`.
    let pi = PI;
    let index = shape.index();
    let mut position = t;
    if index == 1 || index == 2 {
        let power = 1.0 + (p.tension - 0.5).abs() * 6.0;
        position = if p.tension < 0.5 {
            t.powf(power)
        } else {
            1.0 - (1.0 - t).powf(power)
        };
        if index == 1 && (p.tension - 0.5).abs() < 0.0001 {
            position = t * t * (3.0 - 2.0 * t);
        }
    }
    if index == 4 {
        position = (t * p.cycles.max(1.0)).floor() / p.cycles.max(1.0);
    }
    let mut result = from + (to - from) * position;
    if index == 3 || index >= 5 {
        let angle = t * 2.0 * pi * p.cycles + p.phase;
        let cycle = angle / (2.0 * pi);
        let phase01 = cycle - cycle.floor();
        let wave = match index {
            5 => (angle + 0.45 * (angle * 0.5).sin()).sin(),
            6 => 1.0 - 4.0 * (phase01 - 0.5).abs(),
            7 => 2.0 * phase01 - 1.0,
            8 => {
                if angle.sin() >= 0.0 {
                    1.0
                } else {
                    -1.0
                }
            }
            _ => angle.sin(),
        };
        result += wave * p.depth * (pi * t).sin();
    }
    result.clamp(-1.0, 1.0)
}

/// Expression curve of a note, evaluated by the live sample path.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExprCurve {
    /// Generation mode.
    pub mode: ExprMode,
    /// AutoShape parameters (also the tension of plain point segments).
    pub auto: AutoShape,
    /// Points sorted by time (non-finite points removed at build time).
    pub points: Box<[ExprPoint]>,
}

impl ExprCurve {
    /// The target the points give the curve at normalised time `t`: the one of the last point at or
    /// before `t`, without such a point the one of the first point at or after `t`. `None` when
    /// that point has no target of its own, when there is no point, and for an AutoShape curve: the
    /// note's target counts then.
    pub fn target_at(&self, t: f64) -> Option<ExprTarget> {
        if self.mode == ExprMode::AutoShape {
            return None;
        }
        let before = self.points.iter().rfind(|point| point.time <= t);
        let after = || self.points.iter().find(|point| point.time >= t);
        before.or_else(after).and_then(|point| point.target)
    }

    /// `true` if [`value_at`](Self::value_at) can be non-zero.
    pub fn is_active(&self) -> bool {
        self.mode == ExprMode::AutoShape || !self.points.is_empty()
    }

    /// The value of the automatic shape at normalised note time `t`.
    #[allow(
        clippy::float_cmp,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "legacy arithmetic: exact tension comparison and float step indices"
    )]
    fn auto_value_at(&self, t: f64) -> f32 {
        let a = &self.auto;
        let nt = t as f32;
        let val = match a.shape {
            ExprShape::Straight => (a.start_value + nt * (a.end_value - a.start_value)) * a.depth,
            ExprShape::Ramp => {
                let mut n = nt;
                if a.tension != 0.5 {
                    if a.tension < 0.5 {
                        n = n.powf(1.0 + (0.5 - a.tension) * 4.0);
                    } else {
                        n = 1.0 - (1.0 - n).powf(1.0 + (a.tension - 0.5) * 4.0);
                    }
                }
                (a.start_value + n * (a.end_value - a.start_value)) * a.depth
            }
            ExprShape::Curve => {
                let mut n = nt;
                if a.tension == 0.5 {
                    n = n * n * (3.0 - 2.0 * n);
                } else {
                    let power = 1.0 + (a.tension - 0.5).abs() * 6.0;
                    n = if a.tension < 0.5 {
                        n.powf(power)
                    } else {
                        1.0 - (1.0 - n).powf(power)
                    };
                }
                (a.start_value + n * (a.end_value - a.start_value)) * a.depth
            }
            ExprShape::Wave => {
                let angle = nt * a.frequency * 2.0 * PI + a.phase;
                let mut v = angle.sin() * a.depth + a.bias;
                if a.smoothing > 0.0 {
                    let tri = ((angle / PI) % 2.0 - 1.0).abs() * 2.0 - 1.0;
                    v = v * (1.0 - a.smoothing) + tri * a.depth * a.smoothing;
                }
                v
            }
            ExprShape::Step => {
                let steps = if a.step_count > 0 { a.step_count } else { 8 };
                let mut index = (t * f64::from(steps)).floor() as i32;
                if index >= steps {
                    index = steps - 1;
                }
                (if index % 2 == 0 { -a.depth } else { a.depth }) + a.bias
            }
            ExprShape::Wobble => {
                let angle = nt * a.frequency * 2.0 * PI;
                let random = (angle * 2.7).sin() * 0.3 * a.smoothing;
                (angle + random).sin() * a.depth + a.bias
            }
            _ => 0.0,
        };
        val.clamp(-1.0, 1.0)
    }

    /// The value of the curve at normalised note time `t`.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::float_cmp,
        reason = "legacy arithmetic in float"
    )]
    pub fn value_at(&self, t: f64) -> f32 {
        if self.mode == ExprMode::AutoShape {
            return self.auto_value_at(t);
        }
        let points = &self.points;
        match points.len() {
            0 => return 0.0,
            1 => return points[0].value,
            _ => {}
        }
        let mut left: Option<&ExprPoint> = None;
        let mut right: Option<&ExprPoint> = None;
        for p in points.iter() {
            if p.time <= t && left.is_none_or(|l| p.time > l.time) {
                left = Some(p);
            }
            if p.time >= t && right.is_none_or(|r| p.time < r.time) {
                right = Some(p);
            }
        }
        let (left, right) = match (left, right) {
            (None, r) => return r.map_or(0.0, |r| r.value),
            (Some(l), None) => return l.value,
            (Some(l), Some(r)) => (l, r),
        };
        let diff = right.time - left.time;
        if diff == 0.0 {
            return left.value;
        }
        let factor = (t - left.time) / diff;
        if let Some(segment) = left.segment {
            return evaluate_segment(left.shape, factor as f32, left.value, right.value, segment);
        }
        let f = factor as f32;
        let shaped = segment_shape(left.shape, f, self.auto.tension);
        let value_diff = right.value - left.value;
        if value_diff.abs() < 0.0001 {
            let amp = 0.25f32;
            let offset = match left.shape {
                ExprShape::Straight => 0.0,
                ExprShape::Curve | ExprShape::Ramp | ExprShape::Wave => (f * PI).sin() * amp,
                ExprShape::Step | ExprShape::Square => {
                    if (0.25..0.75).contains(&factor) {
                        amp
                    } else {
                        0.0
                    }
                }
                ExprShape::Wobble => (f * 2.0 * PI * 4.0).sin() * (f * PI).sin() * amp,
                ExprShape::Triangle => (1.0 - (2.0 * f - 1.0).abs()) * amp,
                ExprShape::Sawtooth => (f * 4.0) % 1.0 * (f * PI).sin() * amp,
            };
            left.value + offset
        } else {
            left.value + shaped * value_diff
        }
    }
}

/// Pitch-curve value (-1..=1) in semitones: full scale is +-4 st.
pub fn curve_semitones(value: f32) -> f32 {
    value.clamp(-1.0, 1.0) * 4.0
}

/// Vibrato of a note (legacy `pitchmod::Params` vibrato part plus its depth table).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vibrato {
    /// Rate in Hz (clamped to 0.1..=16 when used).
    pub rate_hz: f32,
    /// Onset delay in beats.
    pub delay_beats: f64,
    /// Natural drift 0..=1.
    pub drift: f32,
    /// Per-note phase of the drift (`midi * 0.731 + beat * 1.618`).
    pub seed: f64,
    /// Depth in cents sampled at 17 points over the note.
    pub cents: [f32; 17],
}

/// The vibrato seed of a note, from its key and its start; the same note always sounds the same.
pub fn vibrato_seed(note: i32, start_beat: f64) -> f64 {
    f64::from(note) * 0.731 + start_beat * 1.618
}

/// The linearly interpolated value of an even table over `0..=1` at `t`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "index of a small fixed table, clamped first"
)]
fn table_at<const N: usize>(table: &[f32; N], t: f64) -> f32 {
    let x = t.clamp(0.0, 1.0) * (N - 1) as f64;
    let i = x.floor().min((N - 2) as f64) as usize;
    let w = (x - i as f64) as f32;
    let (Some(a), Some(b)) = (table.get(i), table.get(i + 1)) else {
        return 0.0;
    };
    a + (b - a) * w
}

impl Vibrato {
    /// Samples the depth envelope (`(time, cents)` points) into the 17-point table.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "legacy float arithmetic"
    )]
    pub fn table_from_points(points: &[(f64, f32)]) -> [f32; 17] {
        let mut table = [0.0f32; 17];
        for (i, slot) in table.iter_mut().enumerate() {
            let t = i as f64 / 16.0;
            let mut a: Option<(f64, f32)> = None;
            let mut b: Option<(f64, f32)> = None;
            for &(pt, pv) in points {
                if pt <= t && a.is_none_or(|(at, _)| pt >= at) {
                    a = Some((pt, pv));
                }
                if pt >= t && b.is_none_or(|(bt, _)| pt < bt) {
                    b = Some((pt, pv));
                }
            }
            *slot = match (a, b) {
                (Some((at, av)), Some((bt, bv))) if at.to_bits() != bt.to_bits() => {
                    av + (bv - av) * ((t - at) / (bt - at).max(1.0e-9)) as f32
                }
                (Some((_, v)), _) | (None, Some((_, v))) => v,
                (None, None) => 0.0,
            };
        }
        table
    }

    /// Vibrato in semitones `seconds` after the note started (without the glide, as in live
    /// playback of 1.x).
    #[allow(clippy::cast_possible_truncation, reason = "legacy float result")]
    pub fn semitones_at(&self, seconds: f64, note_seconds: f64, seconds_per_beat: f64) -> f32 {
        let cents = table_at(&self.cents, seconds / note_seconds.max(1.0e-6));
        let seconds = seconds.max(0.0);
        if self.rate_hz <= 0.0 || cents.abs() <= 0.01 {
            return 0.0;
        }
        let spb = seconds_per_beat.max(1.0e-9);
        let since = seconds - self.delay_beats.max(0.0) * spb;
        if since <= 0.0 {
            return 0.0;
        }
        let two_pi = core::f64::consts::TAU;
        let drift = f64::from(self.drift).clamp(0.0, 1.0);
        let (wander_rate, wander_depth) = (0.37, 0.53);
        let rate = f64::from(self.rate_hz).clamp(0.1, 16.0);
        let phase = two_pi
            * rate
            * (since
                + drift * 0.06 * (1.0 - (two_pi * wander_rate * since + self.seed).cos())
                    / (two_pi * wander_rate));
        let depth = 1.0 + drift * 0.15 * (two_pi * wander_depth * since + self.seed * 1.3).sin();
        let onset = (since / 0.3).clamp(0.0, 1.0);
        let ease = onset * onset * (3.0 - 2.0 * onset);
        (phase.sin() * f64::from(cents) * 0.01 * depth * ease) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_endpoints_are_exact() {
        for shape in [
            ExprShape::Straight,
            ExprShape::Curve,
            ExprShape::Ramp,
            ExprShape::Wave,
            ExprShape::Wobble,
            ExprShape::Triangle,
        ] {
            let s = TransitionShape {
                shape,
                ..TransitionShape::default()
            };
            assert!(transition_shape(&s, 0.0).abs() < 1e-6, "{shape:?}");
            assert!((transition_shape(&s, 1.0) - 1.0).abs() < 1e-6, "{shape:?}");
        }
        let curve = TransitionShape::default();
        assert!((transition_shape(&curve, 0.5) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn segment_keeps_endpoints() {
        for index in 0..9 {
            let shape = [
                ExprShape::Straight,
                ExprShape::Curve,
                ExprShape::Ramp,
                ExprShape::Wave,
                ExprShape::Step,
                ExprShape::Wobble,
                ExprShape::Triangle,
                ExprShape::Sawtooth,
                ExprShape::Square,
            ][index];
            let p = SegmentParams::default();
            assert!((evaluate_segment(shape, 0.0, -0.2, 0.3, p) + 0.2).abs() < 1e-7);
            assert!((evaluate_segment(shape, 1.0, -0.2, 0.3, p) - 0.3).abs() < 1e-7);
            for k in 0..=1000u16 {
                let v = evaluate_segment(shape, f32::from(k) / 1000.0, -0.2, 0.3, p);
                assert!((-1.0..=1.0).contains(&v));
            }
        }
    }

    /// 1.x over the whole parameter range: every shape
    /// at every edge of its cycles, depth, phase and tension, between rising, falling and equal
    /// anchors, starts and ends exactly on them and stays finite inside +-1.
    #[test]
    fn every_shape_keeps_its_endpoints_and_range_at_every_parameter_edge() {
        let shapes = [
            ExprShape::Straight,
            ExprShape::Curve,
            ExprShape::Ramp,
            ExprShape::Wave,
            ExprShape::Step,
            ExprShape::Wobble,
            ExprShape::Triangle,
            ExprShape::Sawtooth,
            ExprShape::Square,
        ];
        let anchors = [
            (-1.0, 1.0),
            (1.0, -1.0),
            (-0.2, 0.3),
            (0.5, 0.5),
            (-1.0, -1.0),
        ];
        for shape in shapes {
            for cycles in [0.0001, 1.0, 3.25, 256.0] {
                for depth in [0.0, 0.34, 1.0] {
                    for phase in [0.0, 0.71, core::f32::consts::TAU] {
                        for tension in [0.0, 0.5, 1.0] {
                            let p = SegmentParams {
                                cycles,
                                depth,
                                phase,
                                tension,
                            };
                            for (a, b) in anchors {
                                let what = format!("{shape:?} {p:?} {a}..{b}");
                                let start = evaluate_segment(shape, 0.0, a, b, p);
                                let end = evaluate_segment(shape, 1.0, a, b, p);
                                assert!((start - a).abs() < 1e-6, "{what}: starts at {start}");
                                assert!((end - b).abs() < 1e-6, "{what}: ends at {end}");
                                for k in 0..=1000u16 {
                                    let v = evaluate_segment(shape, f32::from(k) / 1000.0, a, b, p);
                                    assert!(
                                        v.is_finite() && (-1.0..=1.0).contains(&v),
                                        "{what}: {v} at {k}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn points_name_the_target_of_the_curve() {
        let point = |time: f64, target: Option<ExprTarget>| ExprPoint {
            time,
            target,
            ..ExprPoint::default()
        };
        let mut curve = ExprCurve {
            mode: ExprMode::ManualPoints,
            auto: AutoShape::default(),
            points: vec![
                point(0.25, Some(ExprTarget::Pressure)),
                point(0.5, None),
                point(0.75, Some(ExprTarget::Timbre)),
            ]
            .into_boxed_slice(),
        };
        // In front of the first point: the first point at or after.
        assert_eq!(curve.target_at(0.0), Some(ExprTarget::Pressure));
        assert_eq!(curve.target_at(0.25), Some(ExprTarget::Pressure));
        assert_eq!(curve.target_at(0.4), Some(ExprTarget::Pressure));
        // A point without a target of its own leaves the note's.
        assert_eq!(curve.target_at(0.5), None);
        assert_eq!(curve.target_at(0.6), None);
        assert_eq!(curve.target_at(1.0), Some(ExprTarget::Timbre));
        // An AutoShape curve always has the note's target.
        curve.mode = ExprMode::AutoShape;
        assert_eq!(curve.target_at(0.3), None);
        assert_eq!(ExprCurve::default().target_at(0.3), None);
    }

    /// As in 1.x: a pitch curve's full scale is +-4 semitones,
    /// clamped beyond it.
    #[test]
    fn a_pitch_curve_spans_four_semitones_and_clamps() {
        for (value, semitones) in [
            (1.0, 4.0),
            (-1.0, -4.0),
            (2.0, 4.0),
            (-3.0, -4.0),
            (0.75, 3.0),
        ] {
            assert!(
                (curve_semitones(value) - semitones).abs() < 1e-6,
                "{value} -> {semitones}"
            );
        }
    }

    #[test]
    fn point_curve_interpolates() {
        let curve = ExprCurve {
            mode: ExprMode::ManualPoints,
            auto: AutoShape::default(),
            points: vec![
                ExprPoint {
                    time: 0.0,
                    value: 0.0,
                    ..ExprPoint::default()
                },
                ExprPoint {
                    time: 1.0,
                    value: 1.0,
                    ..ExprPoint::default()
                },
            ]
            .into_boxed_slice(),
        };
        assert!((curve.value_at(0.25) - 0.25).abs() < 1e-6);
        assert!((curve_semitones(curve.value_at(0.75)) - 3.0).abs() < 1e-5);
    }

    #[test]
    fn d19_vibrato_depth_and_rate() {
        let v = Vibrato {
            rate_hz: 6.0,
            delay_beats: 0.0,
            drift: 0.0,
            seed: vibrato_seed(60, 0.0),
            cents: [50.0; 17],
        };
        let sr = 48_000.0;
        let mut peak = 0.0f32;
        let mut crossings = 0;
        let mut prev = 0.0f32;
        // One second after the 0.3 s onset ease.
        for i in 0..48_000u32 {
            let s = 0.3 + f64::from(i) / sr;
            let st = v.semitones_at(s, 2.0, 0.5);
            peak = peak.max(st.abs());
            if i > 0 && (prev < 0.0) != (st < 0.0) {
                crossings += 1;
            }
            prev = st;
        }
        assert!((peak - 0.5).abs() <= 0.03, "peak {peak}");
        // 6 Hz: 12 zero crossings per second (5-7 periods).
        assert!((10..=14).contains(&crossings), "crossings {crossings}");
    }

    /// 1.x: malformed segment settings (infinite
    /// cycles, NaN depth, a wild phase) still give a finite value.
    #[test]
    fn non_finite_segment_parameters_give_a_finite_value() {
        let invalid = SegmentParams {
            cycles: f32::INFINITY,
            depth: f32::NAN,
            phase: -100.0,
            tension: 0.72,
        };
        for shape in [ExprShape::Wave, ExprShape::Wobble, ExprShape::Triangle] {
            assert!(evaluate_segment(shape, 0.33, 0.0, 0.0, invalid).is_finite());
        }
    }

    /// 1.x: between two anchors of the same value a wave
    /// segment still modulates, its frequency changes the value inside the segment and nothing
    /// outside it.
    #[test]
    fn a_wave_segment_on_equal_anchors_modulates_only_inside_itself() {
        let parameters = SegmentParams {
            cycles: 3.25,
            depth: 0.34,
            phase: 0.71,
            tension: 0.72,
        };
        let point = |time: f64| ExprPoint {
            time,
            value: 0.0,
            ..ExprPoint::default()
        };
        let curve = |cycles: f32| ExprCurve {
            mode: ExprMode::ManualPoints,
            points: vec![
                point(0.0),
                ExprPoint {
                    shape: ExprShape::Wave,
                    segment: Some(SegmentParams {
                        cycles,
                        ..parameters
                    }),
                    ..point(0.25)
                },
                point(0.75),
                point(1.0),
            ]
            .into_boxed_slice(),
            ..ExprCurve::default()
        };
        let reference = curve(3.25);
        let inside = reference.value_at(0.38);
        assert!(inside.abs() > 0.001, "{inside}");
        let edited = curve(7.0);
        assert!((edited.value_at(0.38) - inside).abs() > 0.005);
        assert_eq!(
            edited.value_at(0.90).to_bits(),
            reference.value_at(0.90).to_bits()
        );
    }
}
