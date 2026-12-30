//! Per-note MPE expression of MIDI clip notes: the saved curves, glide and vibrato of a note,
//! evaluated while it sounds.
//!
//! Matches HyperION 1.x behaviour: seed values at note start, expression events while the note
//! sounds, reset events at its end, and the same pitch modulation. The wire encoding is
//! `hyperion_midi::mpe`; the segment shapes are the ones pattern notes use
//! ([`crate::pattern::expr`]). Unlike a pattern note's curve, a clip note's points are split by
//! target (pitch, pressure, timbre, CC 11, CC 1) and a flat segment stays flat.

use core::cmp::Ordering;
use core::f64::consts::TAU;

use hyperion_core::EventBody;
use hyperion_midi::mpe::{Dimension, Seed, dimension_event, reset_events, seed_events, wire_value};

use crate::pattern::expr::{ExprShape, SegmentParams, evaluate_segment, segment_shape};

/// Samples between two evaluations of a sounding note's expression.
/// The grid starts at the note's first sample.
pub const EXPRESSION_STEP_SAMPLES: i64 = 32;

/// Semitones of a pitch curve value of 1 (legacy: ±1 = ±4 semitones).
const PITCH_CURVE_SEMITONES: f64 = hyperion_midi::mpe::PITCH_CURVE_SEMITONES;

/// Default [`NoteExpressionDesc::pitch_range_semitones`] (legacy: ±1 = ±4 semitones).
#[allow(clippy::cast_possible_truncation, reason = "4.0 is exact in f32")]
pub const DEFAULT_PITCH_RANGE_SEMITONES: f32 = PITCH_CURVE_SEMITONES as f32;

/// The pitch range a note's values scale by: `range` when it is a usable number of
/// semitones, the legacy 4 otherwise, at most the member channel bend range.
fn pitch_range(range: f32) -> f64 {
    let range = f64::from(range);
    if range.is_finite() && range > 0.0 {
        range.min(hyperion_midi::mpe::MEMBER_BEND_RANGE)
    } else {
        PITCH_CURVE_SEMITONES
    }
}

/// Expression targets in legacy numbering: 0 pitch, 1 pressure, 2 timbre (CC 74), 3 CC 11,
/// 4 CC 1.
const TARGETS: [(u8, Dimension); 5] = [
    (0, Dimension::Pitch),
    (1, Dimension::Pressure),
    (2, Dimension::Timbre),
    (3, Dimension::Expression),
    (4, Dimension::ModWheel),
];

/// One point of a note's expression curves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoteExpressionPoint {
    /// Position in the note, `0..=1`.
    pub time: f64,
    /// Bipolar value `-1..=1`.
    pub value: f32,
    /// Target (0 pitch, 1 pressure, 2 timbre, 3 CC 11, 4 CC 1); other values are never played.
    pub target: u8,
    /// Shape of the segment from this point to the next point of the same target.
    pub shape: ExprShape,
    /// Oscillator parameters of that segment (`None`: the plain shape with the note's
    /// tension).
    pub segment: Option<SegmentParams>,
}

/// A note that glides in from another pitch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoteGlide {
    /// Pitch offset at the note start, in semitones.
    pub from_semitones: f32,
    /// Glide length in beats.
    pub beats: f64,
    /// Curve tension `0..=1`.
    pub tension: f32,
}

/// A note's vibrato.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NoteVibrato {
    /// Rate in Hz (limited to 0.1..=16 when played).
    pub rate_hz: f32,
    /// Delay after the note start, in beats.
    pub delay_beats: f64,
    /// Rate and depth wander `0..=1`.
    pub drift: f32,
    /// Depth over the note: `(position 0..=1, cents)`.
    pub depth_points: Vec<(f64, f32)>,
}

/// The expression of one note of a [`MidiClipDesc`](super::MidiClipDesc). Only notes flagged
/// [`expressive`](super::MidiNoteDesc::expressive) play it.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteExpressionDesc {
    /// Index of the note in the clip's notes.
    pub note: usize,
    /// Static pitch offset, bipolar (±1 = ±[`pitch_range_semitones`](Self::pitch_range_semitones)).
    pub pitch_bend: f32,
    /// Semitones of a pitch value of ±1, static or curve (legacy and default 4; the Alt pen
    /// writes wider ranges such as 24 or 48). Non-finite or not positive = 4, above 48 = 48:
    /// the member channel bend range is 48.
    pub pitch_range_semitones: f32,
    /// Static pressure, bipolar (0 = 64).
    pub pressure: f32,
    /// Static timbre (CC 74), bipolar.
    pub timbre: f32,
    /// The curves play.
    pub curves_enabled: bool,
    /// The note's own curve target.
    pub curve_target: u8,
    /// Tension of plain segments `0..=1`.
    pub tension: f32,
    /// Curve points of all targets.
    pub points: Vec<NoteExpressionPoint>,
    /// Glide into the note.
    pub glide: Option<NoteGlide>,
    /// Vibrato.
    pub vibrato: Option<NoteVibrato>,
}

impl Default for NoteExpressionDesc {
    fn default() -> Self {
        Self {
            note: 0,
            pitch_bend: 0.0,
            pitch_range_semitones: DEFAULT_PITCH_RANGE_SEMITONES,
            pressure: 0.0,
            timbre: 0.0,
            curves_enabled: false,
            curve_target: 0,
            tension: 0.5,
            points: Vec::new(),
            glide: None,
            vibrato: None,
        }
    }
}

/// A compiled note expression: the note's sample span and what to evaluate over it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ScheduledExpression {
    /// First sample of the (clip-bounded) note.
    pub(super) start: i64,
    /// One past its last sample.
    pub(super) end: i64,
    /// Channel 0..=15 the note plays on.
    pub(super) channel: u8,
    desc: NoteExpressionDesc,
    /// Seconds of the note's authored length (glide and vibrato run on it, not on the
    /// clip-bounded span).
    note_seconds: f64,
    seconds_per_beat: f64,
    /// Vibrato phase seed.
    seed: f64,
    /// Semitones from the key the note's legato voice plays to the note's own key, part of its
    /// pitch.
    voice_offset: f64,
}

impl ScheduledExpression {
    /// `desc` for a note from `start` to `end` on `channel`; `length_beats` and `start_beats`
    /// are the note's authored length and clip-relative start, `seconds_per_beat` the tempo
    /// at its start, `voice_offset` the semitones its legato voice is bent by.
    #[allow(
        clippy::too_many_arguments,
        reason = "the note fields an expression is evaluated from"
    )]
    pub(super) fn new(
        mut desc: NoteExpressionDesc,
        span: (i64, i64),
        channel: u8,
        key: u8,
        start_beats: f64,
        length_beats: f64,
        seconds_per_beat: f64,
        voice_offset: f32,
    ) -> Self {
        desc.points
            .retain(|p| p.time.is_finite() && p.value.is_finite());
        // By target, then time (points at one time keep their order): a recorded note can have
        // thousands of points and the audio thread looks one up several times per step.
        desc.points.sort_by(|a, b| {
            a.target
                .cmp(&b.target)
                .then(a.time.partial_cmp(&b.time).unwrap_or(Ordering::Equal))
        });
        if let Some(vibrato) = desc.vibrato.as_mut() {
            vibrato
                .depth_points
                .retain(|(time, cents)| time.is_finite() && cents.is_finite());
        }
        let seconds_per_beat = if seconds_per_beat.is_finite() && seconds_per_beat > 0.0 {
            seconds_per_beat
        } else {
            0.5
        };
        Self {
            start: span.0,
            end: span.1,
            channel,
            note_seconds: length_beats.max(0.0) * seconds_per_beat,
            seconds_per_beat,
            seed: f64::from(key) * 0.731 + start_beats * 1.618,
            voice_offset: if voice_offset.is_finite() {
                f64::from(voice_offset)
            } else {
                0.0
            },
            desc,
        }
    }

    /// Position `0..=1` of timeline `sample` in the note.
    #[allow(clippy::cast_precision_loss, reason = "sample spans of notes")]
    pub(super) fn position(&self, sample: i64) -> f64 {
        let span = (self.end - self.start).max(1);
        ((sample - self.start) as f64 / span as f64).clamp(0.0, 1.0)
    }

    /// The points of `target` in time order.
    fn points(&self, target: u8) -> &[NoteExpressionPoint] {
        let points = &self.desc.points;
        let from = points.partition_point(|p| p.target < target);
        let to = points.partition_point(|p| p.target <= target);
        points.get(from..to).unwrap_or(&[])
    }

    /// True when the note has a curve for `target`: one of its own points or the drawn curve.
    fn expresses(&self, target: u8) -> bool {
        self.desc.curves_enabled
            && (self.desc.curve_target == target || !self.points(target).is_empty())
    }

    /// The curve of `target` at `t`, `None` without points of
    /// that target. Before the first and after the last point the curve holds their value.
    fn evaluate(&self, target: u8, t: f64) -> Option<f32> {
        let t = t.clamp(0.0, 1.0);
        let points = self.points(target);
        // The last of the points at or before `t`, the first of those at or after it.
        let before = points
            .partition_point(|p| p.time <= t)
            .checked_sub(1)
            .and_then(|i| points.get(i));
        let after = points.get(points.partition_point(|p| p.time < t));
        match (before, after) {
            (Some(a), Some(b)) if !core::ptr::eq(a, b) => {
                let span = b.time - a.time;
                #[allow(clippy::cast_possible_truncation, reason = "a 0..=1 fraction")]
                let w = if span > 0.0 {
                    ((t - a.time) / span) as f32
                } else {
                    0.0
                };
                Some(match a.segment {
                    Some(params) => evaluate_segment(a.shape, w, a.value, b.value, params),
                    None => {
                        a.value + segment_shape(a.shape, w, self.desc.tension) * (b.value - a.value)
                    }
                })
            }
            (Some(point), _) | (None, Some(point)) => Some(point.value),
            (None, None) => None,
        }
    }

    /// Glide or vibrato shapes the pitch (it is then sent as a total in semitones).
    fn modulated(&self) -> bool {
        let glide = self
            .desc
            .glide
            .is_some_and(|g| g.beats > 1e-6 && g.from_semitones.abs() > 1e-3);
        let vibrato = self.desc.vibrato.as_ref().is_some_and(|v| {
            v.rate_hz > 0.0 && v.depth_points.iter().any(|(_, cents)| cents.abs() > 0.01)
        });
        glide || vibrato
    }

    /// Glide plus vibrato at `t`.
    fn pitch_modulation(&self, t: f64) -> f64 {
        let seconds = t * self.note_seconds;
        let mut semitones = 0.0;
        if let Some(glide) = self.desc.glide
            && glide.beats > 1e-6
            && glide.from_semitones.abs() > 1e-3
        {
            let beats = seconds / self.seconds_per_beat;
            if beats < glide.beats {
                let x = (beats / glide.beats).clamp(0.0, 1.0);
                let power = 1.0 + 3.0 * f64::from(glide.tension.clamp(0.0, 1.0));
                let curved = 1.0 - (1.0 - x).powf(power);
                semitones += f64::from(glide.from_semitones) * (1.0 - curved);
            }
        }
        if let Some(vibrato) = self.desc.vibrato.as_ref() {
            let cents = f64::from(vibrato_cents(&vibrato.depth_points, t));
            let since = seconds - vibrato.delay_beats.max(0.0) * self.seconds_per_beat;
            if vibrato.rate_hz > 0.0 && cents.abs() > 0.01 && since > 0.0 {
                let drift = f64::from(vibrato.drift.clamp(0.0, 1.0));
                let rate = f64::from(vibrato.rate_hz.clamp(0.1, 16.0));
                let wander = TAU * 0.37;
                let phase = TAU
                    * rate
                    * (since + drift * 0.06 * (1.0 - (wander * since + self.seed).cos()) / wander);
                let depth = 1.0 + drift * 0.15 * (TAU * 0.53 * since + self.seed * 1.3).sin();
                let onset = (since / 0.3).clamp(0.0, 1.0);
                let ease = onset * onset * (3.0 - 2.0 * onset);
                semitones += phase.sin() * cents * 0.01 * depth * ease;
            }
        }
        semitones
    }

    /// The curve or static value of `target` (0..=2) at `t`.
    fn value(&self, target: u8, t: f64) -> f64 {
        let fixed = match target {
            0 => self.desc.pitch_bend,
            1 => self.desc.pressure,
            _ => self.desc.timbre,
        };
        let value = if self.expresses(target) {
            self.evaluate(target, t).unwrap_or(fixed)
        } else {
            fixed
        };
        f64::from(value.clamp(-1.0, 1.0))
    }

    /// Semitones of a pitch value of ±1.
    fn semitones(&self) -> f64 {
        pitch_range(self.desc.pitch_range_semitones)
    }

    /// The legato voice offset plus curve (or static) pitch,
    /// glide and vibrato.
    fn total_pitch(&self, t: f64) -> f64 {
        (self.voice_offset + self.value(0, t) * self.semitones() + self.pitch_modulation(t))
            .clamp(-48.0, 48.0)
    }

    /// The seed sent in front of the note-on (or of a chased note-on) at position `t`: bend
    /// range, pitch, pressure and timbre, and CC 11 / CC 1 when a curve drives them.
    pub(super) fn seed(&self, t: f64, out: &mut impl FnMut(EventBody)) {
        let curve = |target: u8| {
            self.expresses(target)
                .then(|| self.evaluate(target, t))
                .flatten()
                .map(|v| f64::from(v.clamp(-1.0, 1.0)))
        };
        let seed = Seed {
            pitch_semitones: if self.modulated() {
                self.total_pitch(t)
            } else {
                self.value(0, t) * self.semitones()
            },
            pressure: self.value(1, t),
            timbre: self.value(2, t),
            expression: curve(3),
            mod_wheel: curve(4),
        };
        seed_events(self.channel, &seed, out);
    }

    /// The reset sent behind the note-off: pressure 0, CC 1 0, CC 11 127, each only when the
    /// note used it. Pitch and timbre stay (the release tail keeps them; the next note on the
    /// channel seeds everything).
    pub(super) fn reset(&self, out: &mut impl FnMut(EventBody)) {
        let (pressure, mod_wheel, expression) = self.resets();
        reset_events(self.channel, pressure, mod_wheel, expression, out);
    }

    /// What [`Self::reset`] sends: (pressure, CC 1, CC 11).
    pub(super) fn resets(&self) -> (bool, bool, bool) {
        let uses_pressure = self.desc.pressure.abs() > 0.001 || self.expresses(1);
        (uses_pressure, self.expresses(4), self.expresses(3))
    }

    /// One grid step at position `t`: every dimension whose
    /// wire value differs from the one at `previous` (the grid position before; `None` at the
    /// note's first step, where everything is sent).
    pub(super) fn step(&self, t: f64, previous: Option<f64>, out: &mut impl FnMut(EventBody)) {
        let modulated = self.modulated();
        if modulated {
            let pitch = self.total_pitch(t);
            let changed = previous.is_none_or(|p| {
                wire_value(Dimension::Pitch, self.total_pitch(p))
                    != wire_value(Dimension::Pitch, pitch)
            });
            if changed {
                out(dimension_event(self.channel, Dimension::Pitch, pitch));
            }
        }
        if !self.desc.curves_enabled || self.desc.points.is_empty() {
            return;
        }
        for (target, dimension) in TARGETS {
            if target == 0 && modulated {
                continue;
            }
            let Some(value) = self.evaluate(target, t) else {
                continue;
            };
            let wire = |v: f32| {
                let v = f64::from(v.clamp(-1.0, 1.0));
                match dimension {
                    Dimension::Pitch => v * self.semitones(),
                    _ => v,
                }
            };
            let unchanged = previous
                .and_then(|p| self.evaluate(target, p))
                .is_some_and(|before| {
                    wire_value(dimension, wire(before)) == wire_value(dimension, wire(value))
                });
            if !unchanged {
                out(dimension_event(self.channel, dimension, wire(value)));
            }
        }
    }

    /// `true` when the note sends anything while it sounds (curves, glide or vibrato).
    pub(super) fn has_steps(&self) -> bool {
        self.modulated() || (self.desc.curves_enabled && !self.desc.points.is_empty())
    }
}

/// Linear between the depth points, holding the end values.
fn vibrato_cents(points: &[(f64, f32)], t: f64) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let mut before: Option<(f64, f32)> = None;
    let mut after: Option<(f64, f32)> = None;
    for &(time, cents) in points {
        if time <= t && before.is_none_or(|(b, _)| time >= b) {
            before = Some((time, cents));
        }
        if time >= t && after.is_none_or(|(a, _)| time < a) {
            after = Some((time, cents));
        }
    }
    match (before, after) {
        (Some((a, from)), Some((b, to))) if b > a => {
            #[allow(clippy::cast_possible_truncation, reason = "a 0..=1 fraction")]
            let w = ((t - a) / (b - a)) as f32;
            from + (to - from) * w
        }
        (Some((_, cents)), _) | (None, Some((_, cents))) => cents,
        (None, None) => 0.0,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "tests")]

    use super::*;

    fn point(time: f64, value: f32, target: u8) -> NoteExpressionPoint {
        NoteExpressionPoint {
            time,
            value,
            target,
            shape: ExprShape::Straight,
            segment: None,
        }
    }

    fn scheduled(desc: NoteExpressionDesc) -> ScheduledExpression {
        ScheduledExpression::new(desc, (0, 48_000), 3, 60, 0.0, 2.0, 0.5, 0.0)
    }

    fn collect(f: impl FnOnce(&mut dyn FnMut(EventBody))) -> Vec<EventBody> {
        let mut events = Vec::new();
        f(&mut |body| events.push(body));
        events
    }

    #[test]
    fn curves_are_split_by_target_and_hold_outside_their_points() {
        let e = scheduled(NoteExpressionDesc {
            curves_enabled: true,
            points: vec![
                point(0.25, 0.0, 1),
                point(0.75, 1.0, 1),
                point(0.5, -0.5, 2),
            ],
            ..NoteExpressionDesc::default()
        });
        assert_eq!(e.evaluate(1, 0.0), Some(0.0));
        assert_eq!(e.evaluate(1, 0.5), Some(0.5));
        assert_eq!(e.evaluate(1, 1.0), Some(1.0));
        assert_eq!(e.evaluate(2, 0.1), Some(-0.5));
        assert_eq!(e.evaluate(0, 0.5), None);
        assert!(e.expresses(1) && e.expresses(2) && e.expresses(0) && !e.expresses(3));
    }

    #[test]
    fn the_pitch_range_scales_static_and_curve_pitch() {
        let wide = |range: f32| {
            scheduled(NoteExpressionDesc {
                pitch_bend: 0.5,
                pitch_range_semitones: range,
                curves_enabled: true,
                points: vec![point(0.0, -0.25, 0), point(1.0, -0.25, 0)],
                ..NoteExpressionDesc::default()
            })
        };
        // A 24-semitone range: the static seed and a curve step are six times the legacy 4.
        let e = wide(24.0);
        let seed = collect(|out| e.seed(0.0, &mut |b| out(b)));
        assert_eq!(seed[6], dimension_event(3, Dimension::Pitch, -0.25 * 24.0));
        let step = collect(|out| e.step(0.5, None, &mut |b| out(b)));
        assert!(step.contains(&dimension_event(3, Dimension::Pitch, -0.25 * 24.0)));
        // Unusable ranges fall back to 4, wide ones stop at the member bend range.
        for (range, semitones) in [(f32::NAN, 4.0), (0.0, 4.0), (-3.0, 4.0), (96.0, 48.0)] {
            let seed = collect(|out| wide(range).seed(0.0, &mut |b| out(b)));
            assert_eq!(
                seed[6],
                dimension_event(3, Dimension::Pitch, -0.25 * semitones),
                "{range}"
            );
        }
        assert_eq!(
            NoteExpressionDesc::default().pitch_range_semitones,
            DEFAULT_PITCH_RANGE_SEMITONES
        );
    }

    #[test]
    fn the_seed_carries_the_range_and_the_three_dimensions() {
        let e = scheduled(NoteExpressionDesc {
            pitch_bend: 0.5,
            pressure: -1.0,
            ..NoteExpressionDesc::default()
        });
        let events = collect(|out| e.seed(0.0, &mut |b| out(b)));
        // RPN 0 = 48 (six controllers), then bend, pressure, timbre.
        assert_eq!(events.len(), 9);
        assert!(events.iter().all(|body| match body {
            EventBody::ControlChange { channel, .. }
            | EventBody::PitchBend { channel, .. }
            | EventBody::ChannelPressure { channel, .. } => *channel == 3,
            _ => false,
        }));
        assert_eq!(
            events[6],
            dimension_event(3, Dimension::Pitch, 0.5 * PITCH_CURVE_SEMITONES)
        );
        assert_eq!(events[7], dimension_event(3, Dimension::Pressure, -1.0));
        // A static pressure is reset at the end; nothing else was used.
        let reset = collect(|out| e.reset(&mut |b| out(b)));
        assert_eq!(reset.len(), 1);
        // Static values send nothing while the note sounds.
        assert!(!e.has_steps());
    }

    #[test]
    fn a_step_sends_only_what_changed_on_the_wire() {
        let e = scheduled(NoteExpressionDesc {
            curves_enabled: true,
            curve_target: 1,
            points: vec![point(0.0, 0.0, 1), point(1.0, 1.0, 1)],
            ..NoteExpressionDesc::default()
        });
        assert!(e.has_steps());
        // The first step sends the value; a step that moves less than one 7-bit unit is
        // silent; a larger move is sent.
        assert_eq!(collect(|out| e.step(0.0, None, &mut |b| out(b))).len(), 1);
        assert!(collect(|out| e.step(0.001, Some(0.0), &mut |b| out(b))).is_empty());
        let moved = collect(|out| e.step(0.5, Some(0.4), &mut |b| out(b)));
        assert_eq!(moved, vec![dimension_event(3, Dimension::Pressure, 0.5)]);
    }

    #[test]
    fn glide_and_vibrato_bend_the_pitch() {
        let glide = scheduled(NoteExpressionDesc {
            glide: Some(NoteGlide {
                from_semitones: -12.0,
                beats: 1.0,
                tension: 0.0,
            }),
            ..NoteExpressionDesc::default()
        });
        assert!(glide.modulated());
        // Two beats of note: the glide covers its first half, linearly at tension 0.
        assert!((glide.total_pitch(0.0) + 12.0).abs() < 1e-9);
        assert!((glide.total_pitch(0.25) + 6.0).abs() < 1e-9);
        assert_eq!(glide.total_pitch(0.5), 0.0);

        let vibrato = scheduled(NoteExpressionDesc {
            vibrato: Some(NoteVibrato {
                rate_hz: 5.0,
                delay_beats: 0.0,
                drift: 0.0,
                depth_points: vec![(0.0, 50.0), (1.0, 50.0)],
            }),
            ..NoteExpressionDesc::default()
        });
        assert!(vibrato.modulated());
        assert_eq!(vibrato.total_pitch(0.0), 0.0);
        // After the 0.3 s onset the swing reaches its 50 cents.
        let peak = (0..2_000)
            .map(|i| vibrato.total_pitch(0.5 + f64::from(i) * 1e-4).abs())
            .fold(0.0, f64::max);
        assert!((peak - 0.5).abs() < 1e-3, "{peak}");
        assert_eq!(vibrato_cents(&[(0.0, 0.0), (1.0, 100.0)], 0.25), 25.0);
    }
}
