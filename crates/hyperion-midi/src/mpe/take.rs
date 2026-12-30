//! Per-note MPE expression captured while recording.
//!
//! [`ExpressionTake`] pairs notes by key (128 fixed slots) and records, per note, the pitch wheel,
//! channel pressure and CC74 of its channel as a light curve: at most
//! [`MAX_RECORDED_POINTS`] points, a point only when the value moved by at least 1/32 and at least
//! 1/32 beat passed (jumps of 1/4 or more always). Expression on channel 0 (the master) reaches
//! every held note. A note starts from its channel's last known values. No allocation.
//!
//! Units are the curve units playback uses: pitch `-1..=1` = ±4 semitones (wheel read as ±48
//! semitones on member channels, ±2 on channel 0), pressure and timbre bipolar `-1..=1`.

use hyperion_core::event::{EventBody, scale};

use super::{MASTER_BEND_RANGE, MEMBER_BEND_RANGE, PITCH_CURVE_SEMITONES};
use crate::record_take::{MIN_NOTE_LENGTH, MIN_STOP_LENGTH, SHORT_NOTE_LENGTH};

/// Most points one note keeps.
pub const MAX_RECORDED_POINTS: usize = 24;

/// A recorded expression point.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExpressionPoint {
    /// Beats since the note-on.
    pub beat: f32,
    /// Curve value.
    pub value: f32,
    /// 0 pitch, 1 pressure, 2 timbre (the legacy curve target).
    pub target: u8,
}

/// A note's recorded expression (fixed size).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecordedExpression {
    points: [ExpressionPoint; MAX_RECORDED_POINTS],
    count: usize,
    full: bool,
    last_value: [f32; 3],
    last_beat: [f32; 3],
}

impl Default for RecordedExpression {
    fn default() -> Self {
        Self {
            points: [ExpressionPoint::default(); MAX_RECORDED_POINTS],
            count: 0,
            full: false,
            last_value: [0.0; 3],
            last_beat: [-1.0; 3],
        }
    }
}

impl RecordedExpression {
    /// The points, in capture order.
    pub fn points(&self) -> &[ExpressionPoint] {
        &self.points[..self.count]
    }

    /// A point had no room: the curve ends before the note's movement did.
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Adds a point unless it is too close to the previous one of its target.
    pub fn capture(&mut self, target: u8, value: f32, beat: f32) {
        if target > 2 {
            return;
        }
        let t = usize::from(target);
        let beat = beat.max(0.0);
        let last_beat = self.last_beat[t];
        let delta = (value - self.last_value[t]).abs();
        if last_beat >= 0.0
            && (delta < 1.0 / 32.0 || (beat - last_beat < 1.0 / 32.0 && delta < 0.25))
        {
            return;
        }
        if self.count >= MAX_RECORDED_POINTS {
            self.full = true;
            return;
        }
        self.points[self.count] = ExpressionPoint {
            beat,
            value,
            target,
        };
        self.count += 1;
        self.last_value[t] = value;
        self.last_beat[t] = beat;
    }
}

/// Curve target and value of an expression message, if it is one: a bend is read over the
/// default range of its channel and held to the curve's ±4 semitones.
pub fn expression_of(body: &EventBody) -> Option<(u8, u8, f32)> {
    expression_over(body, None).map(|(channel, target, v)| (channel, target, v.clamp(-1.0, 1.0)))
}

/// [`expression_of`] with the bend read over `bend_range` semitones (`None`: ±2 on channel 0,
/// ±48 on the others) and not limited: a value of 1 is 4 semitones, an octave is 3.
pub fn expression_over(body: &EventBody, bend_range: Option<f64>) -> Option<(u8, u8, f32)> {
    match *body {
        EventBody::PitchBend { channel, value } => {
            let range = bend_range.unwrap_or(if channel == 0 {
                MASTER_BEND_RANGE
            } else {
                MEMBER_BEND_RANGE
            });
            let semitones = (f64::from(scale::down14(value)) - 8192.0) / 8192.0 * range;
            #[allow(clippy::cast_possible_truncation, reason = "curve values are f32")]
            let v = (semitones / PITCH_CURVE_SEMITONES) as f32;
            Some((channel & 0xF, 0, v))
        }
        EventBody::ChannelPressure { channel, value } => Some((
            channel & 0xF,
            1,
            f32::from(scale::down7(value)) / 127.0 * 2.0 - 1.0,
        )),
        EventBody::ControlChange {
            channel,
            controller: crate::cc::BRIGHTNESS,
            value,
        } => Some((
            channel & 0xF,
            2,
            f32::from(scale::down7(value)) / 127.0 * 2.0 - 1.0,
        )),
        _ => None,
    }
}

/// A finished note with its expression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecordedMpeNote {
    /// Key.
    pub pitch: u8,
    /// Note-on velocity 1..=127.
    pub velocity: u8,
    /// Channel of the note-on (its member channel).
    pub channel: u8,
    /// Start (beats).
    pub start_beat: f64,
    /// Length (beats; shorter than 0.1 becomes 0.25).
    pub length_beats: f64,
    /// Captured expression.
    pub expression: RecordedExpression,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    active: bool,
    velocity: u8,
    channel: u8,
    start_beat: f64,
    expression: RecordedExpression,
}

impl Default for Pending {
    fn default() -> Self {
        Self {
            active: false,
            velocity: 100,
            channel: 0,
            start_beat: 0.0,
            expression: RecordedExpression::default(),
        }
    }
}

/// Records notes with per-note expression (audio thread; see the module docs).
#[derive(Debug, Clone)]
pub struct ExpressionTake {
    pending: Box<[Pending]>,
    channel_state: [[f32; 3]; 16],
}

impl Default for ExpressionTake {
    fn default() -> Self {
        Self::new()
    }
}

impl ExpressionTake {
    /// An empty take; every channel value unknown. Allocates the 128 note slots (construct it
    /// off the audio thread).
    pub fn new() -> Self {
        Self {
            pending: vec![Pending::default(); 128].into_boxed_slice(),
            channel_state: [[f32::NAN; 3]; 16],
        }
    }

    /// Forgets held notes and channel values (a new take). Real-time safe.
    pub fn reset(&mut self) {
        self.pending.fill(Pending::default());
        self.channel_state = [[f32::NAN; 3]; 16];
    }

    /// Notes held now.
    pub fn held(&self) -> usize {
        self.pending.iter().filter(|p| p.active).count()
    }

    /// A note-on at `beat` (`velocity` 1..=127). The note starts from its channel's known values
    /// (pitch only when off centre).
    pub fn note_on(&mut self, pitch: u8, velocity: u8, channel: u8, beat: f64) {
        let channel = channel & 0xF;
        let mut expression = RecordedExpression::default();
        for target in 0..3u8 {
            let v = self.channel_state[usize::from(channel)][usize::from(target)];
            if v.is_finite() && (target != 0 || v.abs() > 1.0e-4) {
                expression.capture(target, v, 0.0);
            }
        }
        self.pending[usize::from(pitch & 0x7F)] = Pending {
            active: true,
            velocity,
            channel,
            start_beat: beat,
            expression,
        };
    }

    /// An expression value (`target` 0..=2, curve units) on `channel` at `beat`: remembered for
    /// the channel and captured on every held note of that channel (channel 0: every held note).
    pub fn expression(&mut self, channel: u8, target: u8, value: f32, beat: f64) {
        let channel = channel & 0xF;
        if target > 2 {
            return;
        }
        self.channel_state[usize::from(channel)][usize::from(target)] = value;
        for p in &mut self.pending {
            if p.active && (channel == 0 || p.channel == channel) {
                #[allow(clippy::cast_possible_truncation, reason = "curve beats are f32")]
                let at = (beat - p.start_beat) as f32;
                p.expression.capture(target, value, at);
            }
        }
    }

    /// A note-off at `beat`: the held note with this key, if any.
    pub fn note_off(&mut self, pitch: u8, beat: f64) -> Option<RecordedMpeNote> {
        let p = &mut self.pending[usize::from(pitch & 0x7F)];
        if !p.active {
            return None;
        }
        p.active = false;
        let mut length = beat - p.start_beat;
        if length < MIN_NOTE_LENGTH {
            length = SHORT_NOTE_LENGTH;
        }
        Some(RecordedMpeNote {
            pitch: pitch & 0x7F,
            velocity: p.velocity,
            channel: p.channel,
            start_beat: p.start_beat,
            length_beats: length,
            expression: p.expression,
        })
    }

    /// Dispatches one event at `beat`: note-ons, note-offs (and note-on velocity 0) and
    /// expression; returns a finished note. Other events are ignored.
    pub fn process(&mut self, body: &EventBody, beat: f64) -> Option<RecordedMpeNote> {
        match *body {
            EventBody::NoteOn {
                channel,
                key,
                velocity,
                ..
            } => {
                let v = (f64::from(velocity) * 127.0).round().clamp(0.0, 127.0);
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped"
                )]
                let v = v as u8;
                if v == 0 {
                    return self.note_off(key, beat);
                }
                self.note_on(key, v, channel, beat);
                None
            }
            EventBody::NoteOff { key, .. } => self.note_off(key, beat),
            _ => {
                if let Some((channel, target, value)) = expression_of(body) {
                    self.expression(channel, target, value, beat);
                }
                None
            }
        }
    }

    /// Stop: closes every held note at `stop_beat` (at least 0.1 beat), in key order.
    pub fn stop(&mut self, stop_beat: f64, mut out: impl FnMut(RecordedMpeNote)) {
        for (pitch, p) in self.pending.iter_mut().enumerate() {
            if !p.active {
                continue;
            }
            p.active = false;
            #[allow(clippy::cast_possible_truncation, reason = "index below 128")]
            out(RecordedMpeNote {
                pitch: pitch as u8,
                velocity: p.velocity,
                channel: p.channel,
                start_beat: p.start_beat,
                length_beats: MIN_STOP_LENGTH.max(stop_beat - p.start_beat),
                expression: p.expression,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bend(channel: u8, v14: u16) -> EventBody {
        EventBody::PitchBend {
            channel,
            value: scale::up14(v14),
        }
    }

    fn on(channel: u8, key: u8) -> EventBody {
        EventBody::NoteOn {
            channel,
            key,
            velocity: 100.0 / 127.0,
            note_id: -1,
            tuning: 0.0,
        }
    }

    fn off(channel: u8, key: u8) -> EventBody {
        EventBody::NoteOff {
            channel,
            key,
            velocity: 0.0,
            note_id: -1,
        }
    }

    #[test]
    fn conversions_match_legacy_units() {
        // Member +12 st = 3 curve units clamped to 1; master full scale = ±2 st = 0.5.
        let (_, t, v) = expression_of(&bend(2, 8192 + 2048)).unwrap();
        assert_eq!(t, 0);
        assert!((v - 1.0).abs() < 1e-6);
        let (_, _, v) = expression_of(&bend(0, 16383)).unwrap();
        assert!((v - 0.499_939).abs() < 1e-5);
        let p = EventBody::ChannelPressure {
            channel: 3,
            value: scale::up7(127),
        };
        assert_eq!(expression_of(&p), Some((3, 1, 1.0)));
        // Not limited, and over the range the controller announced.
        let (_, _, v) = expression_over(&bend(2, 8192 + 2048), None).unwrap();
        assert!((v - 3.0).abs() < 1e-6);
        let (_, _, v) = expression_over(&bend(2, 8192 + 2048), Some(24.0)).unwrap();
        assert!((v - 1.5).abs() < 1e-6);
    }

    #[test]
    fn thinning_keeps_a_light_curve() {
        let mut e = RecordedExpression::default();
        e.capture(1, 0.0, 0.0);
        e.capture(1, 0.01, 0.5); // too small a move
        e.capture(1, 0.1, 0.51); // moved, and 0.51 beat after the last point
        e.capture(1, 0.2, 0.52); // within 1/32 beat, small jump: skipped
        e.capture(1, 0.6, 0.53); // big jump: kept
        let beats: Vec<f32> = e.points().iter().map(|p| p.beat).collect();
        assert_eq!(beats, vec![0.0, 0.51, 0.53]);
        assert!(!e.is_full());
        for i in 0..40 {
            e.capture(0, if i % 2 == 0 { 1.0 } else { -1.0 }, i as f32);
        }
        assert_eq!(e.points().len(), MAX_RECORDED_POINTS);
        assert!(e.is_full());
    }

    #[test]
    fn notes_capture_their_channel_and_the_master() {
        let mut take = ExpressionTake::new();
        // Channel 2 is already bent before the note: the note starts from it.
        take.process(&bend(2, 8192 + 256), 0.0); // 0.375 curve units
        take.process(&on(2, 60), 1.0);
        take.process(&on(3, 64), 1.0);
        take.process(&bend(2, 8192 + 512), 1.5); // 0.75
        take.process(
            &EventBody::ControlChange {
                channel: 0,
                controller: 74,
                value: scale::up7(127),
            },
            1.75,
        );
        let a = take.process(&off(2, 60), 2.0).unwrap();
        assert_eq!((a.channel, a.velocity), (2, 100));
        assert!((a.length_beats - 1.0).abs() < 1e-12);
        let pts: Vec<(f32, u8)> = a
            .expression
            .points()
            .iter()
            .map(|p| (p.beat, p.target))
            .collect();
        assert_eq!(pts, vec![(0.0, 0), (0.5, 0), (0.75, 2)]);
        // The other note got only the master's CC74.
        assert_eq!(take.held(), 1);
        let mut rest = Vec::new();
        take.stop(1.05, |n| rest.push(n));
        assert_eq!(rest.len(), 1);
        assert!((rest[0].length_beats - 0.1).abs() < 1e-12);
        assert_eq!(rest[0].expression.points().len(), 1);
        assert_eq!(rest[0].expression.points()[0].target, 2);
        assert!(take.note_off(64, 3.0).is_none());
    }
}
