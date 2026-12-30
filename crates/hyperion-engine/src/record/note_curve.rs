//! The whole movement of a recorded note (control side, never the audio thread).
//!
//! The 1.x recorder keeps at most 24 points per note and bends of at most 4 semitones; a note
//! inside both limits is still saved exactly that way ([`super::midi`]). A note that moved
//! further or longer gets its curve from here: every message the audio thread kept, thinned to
//! straight lines that stay within [`PITCH_TOLERANCE`] (pressure and timbre
//! [`CONTROL_TOLERANCE`]) of what was played, over the narrowest of the pitch ranges the Piano
//! Roll's pen writes (4, 24 or 48 semitones).

use crate::midi_clip::{DEFAULT_PITCH_RANGE_SEMITONES, NoteExpressionPoint};
use crate::pattern::expr::ExprShape;

use super::writer::{RawExpression, RawMidiRun};

/// Furthest a thinned bend is from the played one, in curve units of 4 semitones (2 cents).
const PITCH_TOLERANCE: f64 = 0.02 / 4.0;
/// The same for pressure and timbre (half a step of the 1.x recorder).
const CONTROL_TOLERANCE: f64 = 1.0 / 64.0;
/// Two messages further apart than this (seconds) are a hold and then a move, not a slope.
const HOLD_SECONDS: f64 = 0.03;
/// How long the move at the end of a hold takes (seconds).
const MOVE_SECONDS: f64 = 0.003;
/// The pitch ranges a note is given, in semitones (the Piano Roll pen's).
const RANGES: [f32; 3] = [DEFAULT_PITCH_RANGE_SEMITONES, 24.0, 48.0];

/// Which channels bend over their full range.
///
/// A member channel of an MPE controller is read over 48 semitones even when the controller
/// never said so during this session. An ordinary keyboard on channel 2 to 16 looks the same
/// until the whole take is read: an MPE controller spreads its notes over several member
/// channels and sends pressure or timbre on them, or sends both on the only one it used. A take
/// without that keeps its wheel as before, inside 4 semitones.
#[derive(Debug, Clone, Copy)]
pub(super) struct BendTrust([bool; 16]);

impl BendTrust {
    pub(super) fn of(runs: &[RawMidiRun]) -> Self {
        let mut members = [false; 16];
        let mut trust = [false; 16];
        trust[0] = true;
        // Pressure, timbre heard per channel.
        let mut touched = [[false; 2]; 16];
        for run in runs {
            for n in run.notes.iter().filter(|n| n.velocity > 0) {
                members[usize::from(n.channel & 0x0F)] = true;
            }
            for e in &run.expressions {
                let channel = usize::from(e.channel & 0x0F);
                trust[channel] |= e.announced && e.target == 0;
                if let Some(t) = usize::from(e.target)
                    .checked_sub(1)
                    .and_then(|t| touched[channel].get_mut(t))
                {
                    *t = true;
                }
            }
        }
        let spread = members[1..].iter().filter(|m| **m).count() > 1;
        let mpe = touched[1..]
            .iter()
            .any(|t| if spread { t[0] || t[1] } else { t[0] && t[1] });
        Self(trust.map(|t| t || mpe))
    }

    /// The curve value of `e`: unlimited on a trusted channel, else inside the 1.x range.
    pub(super) fn value(&self, e: &RawExpression) -> f32 {
        let value = f32::from_bits(e.value_bits);
        if e.target == 0 && !self.0[usize::from(e.channel & 0x0F)] {
            value.clamp(-1.0, 1.0)
        } else {
            value
        }
    }
}

/// The last value of each channel and target; NaN before the first message.
#[derive(Debug, Clone, Copy)]
pub(super) struct ChannelValues([[f32; 3]; 16]);

impl ChannelValues {
    pub(super) const fn new() -> Self {
        Self([[f32::NAN; 3]; 16])
    }

    pub(super) fn set(&mut self, channel: u8, target: u8, value: f32) {
        if let Some(v) = self.0[usize::from(channel & 0x0F)].get_mut(usize::from(target)) {
            *v = value;
        }
    }

    /// The bend a note of `channel` hears: its own plus the master channel's.
    fn bend(&self, channel: u8) -> Option<f32> {
        let own = self.0[usize::from(channel & 0x0F)][0];
        let master = if channel & 0x0F == 0 {
            f32::NAN
        } else {
            self.0[0][0]
        };
        match (own.is_finite(), master.is_finite()) {
            (true, true) => Some(own + master),
            (true, false) => Some(own),
            (false, true) => Some(master),
            (false, false) => None,
        }
    }
}

/// Everything a held note was told: `(timeline sample, value)` per target, pitch in units of 4
/// semitones without a limit.
#[derive(Debug, Clone, Default)]
pub(super) struct Heard {
    start: i64,
    messages: [Vec<(i64, f32)>; 3],
}

impl Heard {
    /// A note starting at `start` on `channel`, from what its channel last said.
    pub(super) fn begin(start: i64, channel: u8, values: &ChannelValues) -> Self {
        let mut heard = Self {
            start,
            messages: Default::default(),
        };
        if let Some(bend) = values.bend(channel) {
            heard.push(0, start, bend);
        }
        for target in [1u8, 2] {
            let v = values.0[usize::from(channel & 0x0F)][usize::from(target)];
            if v.is_finite() {
                heard.push(target, start, v);
            }
        }
        heard
    }

    /// A message for `target` reached the note at `timeline`; `values` already holds it.
    pub(super) fn message(
        &mut self,
        timeline: i64,
        target: u8,
        value: f32,
        channel: u8,
        values: &ChannelValues,
    ) {
        let value = if target == 0 {
            values.bend(channel).unwrap_or(value)
        } else {
            value
        };
        self.push(target, timeline, value);
    }

    fn push(&mut self, target: u8, timeline: i64, value: f32) {
        let Some(list) = self.messages.get_mut(usize::from(target)) else {
            return;
        };
        match list.last_mut() {
            Some(last) if last.0 >= timeline => last.1 = value,
            _ => list.push((timeline, value)),
        }
    }

    /// The furthest bend, in units of 4 semitones.
    fn reach(&self) -> f32 {
        self.messages[0].iter().fold(0.0, |m, p| p.1.abs().max(m))
    }

    /// Timeline sample of the note-on.
    pub(super) fn start(&self) -> i64 {
        self.start
    }

    /// The note ends at `end`: what its channel said from there on is not its own (a controller
    /// centres the bend right behind the note-off, often on the same sample).
    pub(super) fn end(mut self, end: i64) -> Self {
        let start = self.start;
        for list in &mut self.messages {
            list.retain(|m| m.0 < end || m.0 == start);
        }
        self
    }

    /// Whether the note bent out of the 1.x range.
    pub(super) fn is_wide(&self) -> bool {
        self.reach() > 1.0 + 1.0e-4
    }

    /// The note's pitch range in semitones and its points; `position` is the place `0..=1` in
    /// the note of a timeline sample (at `sample_rate`).
    pub(super) fn curve(
        mut self,
        sample_rate: f64,
        position: impl Fn(i64) -> f64,
    ) -> (f32, Vec<NoteExpressionPoint>) {
        let reach = self.reach() * DEFAULT_PITCH_RANGE_SEMITONES;
        let range = RANGES
            .into_iter()
            .find(|r| reach <= r * 1.0001)
            .unwrap_or(RANGES[2]);
        // A bend nobody set before the note is centred until its first message.
        if let Some(first) = self.messages[0].first().copied()
            && first.0 > self.start
        {
            self.messages[0].insert(0, (self.start, 0.0));
        }
        let mut points = Vec::new();
        for (target, messages) in (0u8..).zip(&self.messages) {
            let (tolerance, scale) = if target == 0 {
                (PITCH_TOLERANCE, DEFAULT_PITCH_RANGE_SEMITONES / range)
            } else {
                (CONTROL_TOLERANCE, 1.0)
            };
            let held = with_holds(messages, tolerance, sample_rate);
            points.extend(thin(&held, tolerance).into_iter().map(|(at, value)| {
                NoteExpressionPoint {
                    time: position(at).clamp(0.0, 1.0),
                    value: (value * scale).clamp(-1.0, 1.0),
                    target,
                    shape: ExprShape::Straight,
                    segment: None,
                }
            }));
        }
        points.sort_by(|a, b| a.time.total_cmp(&b.time));
        (range, points)
    }
}

/// `messages` with the end of every hold marked: a controller that says nothing keeps its value,
/// so the line stays level until just before the next message instead of sloping towards it.
fn with_holds(messages: &[(i64, f32)], tolerance: f64, sample_rate: f64) -> Vec<(i64, f32)> {
    #[allow(clippy::cast_possible_truncation, reason = "a few milliseconds")]
    let samples = |seconds: f64| ((seconds * sample_rate) as i64).max(1);
    let (hold, travel) = (samples(HOLD_SECONDS), samples(MOVE_SECONDS));
    let mut out: Vec<(i64, f32)> = Vec::with_capacity(messages.len());
    for &(at, value) in messages {
        if let Some(&(before, held)) = out.last()
            && at - before > hold
            && f64::from((value - held).abs()) > tolerance
        {
            out.push((at - travel, held));
        }
        out.push((at, value));
    }
    out
}

/// The points of `line` that straight lines need to stay within `tolerance` of all of them; the
/// first and the last stay. One pass: from each kept point a cone of slopes narrows with every
/// point passed, and the point before the first one outside it is kept.
fn thin(line: &[(i64, f32)], tolerance: f64) -> Vec<(i64, f32)> {
    let mut out: Vec<(i64, f32)> = Vec::new();
    let Some(&first) = line.first() else {
        return out;
    };
    out.push(first);
    let mut anchor = first;
    let (mut low, mut high) = (f64::NEG_INFINITY, f64::INFINITY);
    let mut previous = first;
    let run = |anchor: (i64, f32), to: (i64, f32)| {
        #[allow(clippy::cast_precision_loss, reason = "note spans")]
        let run = (to.0 - anchor.0).max(1) as f64;
        (run, f64::from(to.1) - f64::from(anchor.1))
    };
    for &point in &line[1..] {
        let (mut along, mut rise) = run(anchor, point);
        if rise / along < low || rise / along > high {
            out.push(previous);
            anchor = previous;
            (low, high) = (f64::NEG_INFINITY, f64::INFINITY);
            (along, rise) = run(anchor, point);
        }
        low = low.max((rise - tolerance) / along);
        high = high.min((rise + tolerance) / along);
        previous = point;
    }
    if previous.0 > anchor.0 {
        out.push(previous);
    }
    out
}

#[cfg(test)]
#[allow(
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "small test numbers"
)]
mod tests {
    use super::*;

    fn at(line: &[(i64, f32)], t: i64) -> f64 {
        let i = line.partition_point(|p| p.0 <= t);
        if i == 0 {
            return f64::from(line[0].1);
        }
        let a = line[i - 1];
        let Some(b) = line.get(i) else {
            return f64::from(a.1);
        };
        let w = (t - a.0) as f64 / (b.0 - a.0) as f64;
        f64::from(a.1) + w * (f64::from(b.1) - f64::from(a.1))
    }

    #[test]
    fn thinned_lines_stay_within_the_tolerance_and_a_straight_slide_is_two_points() {
        let slide: Vec<(i64, f32)> = (0..500).map(|i| (i * 100, i as f32 * 0.01)).collect();
        assert_eq!(thin(&slide, PITCH_TOLERANCE).len(), 2);
        let vibrato: Vec<(i64, f32)> = (0..4000)
            .map(|i| (i * 100, (i as f32 * 0.03).sin() * 0.4))
            .collect();
        let thinned = thin(&vibrato, PITCH_TOLERANCE);
        assert!(thinned.len() < vibrato.len() / 4, "{}", thinned.len());
        for &(t, v) in &vibrato {
            let off = (at(&thinned, t) - f64::from(v)).abs();
            assert!(off <= PITCH_TOLERANCE + 1.0e-6, "{off} at {t}");
        }
        assert_eq!(thinned.first(), vibrato.first());
        assert_eq!(thinned.last(), vibrato.last());
        assert!(thin(&[], PITCH_TOLERANCE).is_empty());
        assert_eq!(thin(&[(5, 0.5)], PITCH_TOLERANCE), [(5, 0.5)]);
    }

    #[test]
    fn a_wide_note_takes_the_narrowest_range_that_holds_it() {
        let slide = |to: f32| {
            let mut values = ChannelValues::new();
            let mut heard = Heard::begin(0, 3, &values);
            for i in 0..=100i64 {
                let v = to / 4.0 * i as f32 / 100.0;
                values.set(3, 0, v);
                heard.message(i * 480, 0, v, 3, &values);
            }
            // The controller centres the bend with the note-off.
            values.set(3, 0, 0.0);
            heard.message(48_480, 0, 0.0, 3, &values);
            heard.end(48_480)
        };
        assert!(!slide(3.9).is_wide());
        assert!(slide(-12.0).is_wide());
        for (to, range) in [(3.9, 4.0), (-12.0, 24.0), (24.0, 24.0), (47.5, 48.0)] {
            let (got, points) = slide(to).curve(48_000.0, |at| at as f64 / 48_480.0);
            assert_eq!(got, range, "{to}");
            let last = points.last().unwrap();
            assert!((last.value * range - to).abs() < 0.02, "{to}: {last:?}");
            assert!(points.len() < 6, "{points:?}");
        }
    }

    #[test]
    fn a_member_hears_its_own_bend_and_the_masters() {
        let mut values = ChannelValues::new();
        values.set(2, 0, 3.0);
        let mut heard = Heard::begin(100, 2, &values);
        values.set(0, 0, 0.5);
        heard.message(5_000, 0, 0.5, 2, &values);
        assert_eq!(heard.messages[0], [(100, 3.0), (5_000, 3.5)]);
    }

    #[test]
    fn a_hold_stays_level_until_the_next_message() {
        let line = with_holds(&[(0, 0.0), (48_000, 1.0)], PITCH_TOLERANCE, 48_000.0);
        assert_eq!(line, [(0, 0.0), (47_856, 0.0), (48_000, 1.0)]);
        // Messages close together are one movement.
        let line = with_holds(&[(0, 0.0), (480, 0.1)], PITCH_TOLERANCE, 48_000.0);
        assert_eq!(line.len(), 2);
    }
}
