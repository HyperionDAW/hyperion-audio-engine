//! MIDI take assembly (control side): captured note-on/off and note expression events ->
//! clips in beats.

use hyperion_midi::mpe::{ExpressionTake, RecordedExpression, RecordedMpeNote};

use crate::midi_clip::{
    DEFAULT_PITCH_RANGE_SEMITONES, MidiClipDesc, MidiNoteDesc, NoteExpressionDesc,
    NoteExpressionPoint,
};
use crate::pattern::expr::ExprShape;
use crate::tempo::TempoMap;

use super::note_curve::{BendTrust, ChannelValues, Heard};
use super::types::RecordedMidiTake;
use super::writer::{RawExpression, RawMidiRun, RawMidiTake, RawNote};

/// How recorded MIDI runs become clips.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MidiTakeOptions {
    /// Notes shorter than this many beats are lengthened (legacy: 0.1).
    pub short_note_beats: f64,
    /// ... to this many beats, clamped to the clip end (legacy: 0.25).
    pub short_note_length_beats: f64,
}

impl Default for MidiTakeOptions {
    /// The legacy rule (a note shorter than 0.1 beats becomes 0.25 long).
    fn default() -> Self {
        Self {
            short_note_beats: 0.1,
            short_note_length_beats: 0.25,
        }
    }
}

impl MidiTakeOptions {
    /// Keeps every note exactly as played.
    pub const EXACT: Self = Self {
        short_note_beats: 0.0,
        short_note_length_beats: 0.0,
    };
}

/// Turns a captured take into one clip per run (loop pass / punch window).
///
/// Pairing: per key, whatever the channel (legacy), in timeline order; a note-on on a sounding
/// key ends the sounding note there (retrigger); a note-off without a sounding note is ignored;
/// notes still sounding at the run end (transport stop, punch-out, loop wrap) end there.
///
/// Pitch bend, channel pressure and CC 74 played while a note sounds become that note's
/// expression curves ([`MidiClipDesc::expressions`]); such a note is flagged expressive. A note
/// that bent further than 4 semitones or moved longer than the 1.x recorder's 24 points gets its
/// whole curve ([`super::note_curve`]); every other note is recorded as in 1.x.
pub(crate) fn assemble(
    raw: &RawMidiTake,
    tempo: &TempoMap,
    options: &MidiTakeOptions,
) -> Vec<RecordedMidiTake> {
    let trust = BendTrust::of(&raw.runs);
    // Channels keep their values over the runs of a take: a bend held through a loop wrap sends
    // nothing new.
    let mut values = ChannelValues::new();
    raw.runs
        .iter()
        .filter(|run| run.end > run.start)
        .map(|run| RecordedMidiTake {
            track: raw.track,
            pass: run.pass,
            timeline_start: run.start,
            frames: u64::try_from(run.end - run.start).unwrap_or(0),
            clip: clip(run, tempo, options, &trust, &mut values),
            damaged: raw.damaged,
            dropped_events: raw.dropped_events,
        })
        .collect()
}

/// A paired note: timeline span, channel 0..=15, key, velocity and its expression.
struct Span {
    start: i64,
    end: i64,
    channel: u8,
    key: u8,
    velocity: u8,
    /// As the 1.x recorder keeps it.
    expression: RecordedExpression,
    /// Everything the note was told.
    heard: Heard,
}

impl Span {
    /// The note `take` finished, from `start` to `end` on the timeline (the take's own beat
    /// length and short-note rule are not used: [`clip`] applies the take options).
    fn of(note: &RecordedMpeNote, held: Heard, end: i64) -> Self {
        Self {
            start: held.start(),
            end,
            channel: note.channel & 0x0F,
            key: note.pitch & 0x7F,
            velocity: note.velocity,
            expression: note.expression,
            heard: held.end(end),
        }
    }

    /// The 1.x curve does not hold this note's movement.
    fn outgrew(&self) -> bool {
        self.expression.is_full() || self.heard.is_wide()
    }
}

/// A captured event in playing order.
#[derive(Clone, Copy)]
enum Captured {
    Expression(RawExpression),
    Note(RawNote),
}

impl Captured {
    fn timeline(&self) -> i64 {
        match self {
            Self::Expression(e) => e.timeline,
            Self::Note(n) => n.timeline,
        }
    }
}

/// Pairs the notes of `run` and gives each the expression played while it was held, through
/// [`ExpressionTake`] (as in 1.x): notes pair per key; a
/// pitch bend, channel pressure or CC 74 message lands on every held note of its channel (on
/// all of them from channel 1, the MPE master), a new note starts from what its channel last
/// said, and each note keeps at most
/// [`MAX_RECORDED_POINTS`](hyperion_midi::mpe::MAX_RECORDED_POINTS) points that differ enough
/// from the one before. Unlike the legacy recorder, a note-on on a held key first ends the held
/// note (the legacy one lost it).
fn spans(
    run: &RawMidiRun,
    tempo: &TempoMap,
    trust: &BendTrust,
    values: &mut ChannelValues,
) -> Vec<Span> {
    // On the same sample an expression message comes first: MPE controllers send a note's
    // starting bend, pressure and timbre right in front of its note-on.
    let mut events: Vec<Captured> = run
        .expressions
        .iter()
        .map(|e| Captured::Expression(*e))
        .chain(run.notes.iter().map(|n| Captured::Note(*n)))
        .collect();
    events.sort_by_key(Captured::timeline);
    let mut take = ExpressionTake::new();
    // The note held on each key: its channel and what it heard.
    let mut held: Vec<Option<(u8, Heard)>> = vec![None; 128];
    let mut spans: Vec<Span> = Vec::new();
    for event in &events {
        let timeline = event.timeline().clamp(run.start, run.end);
        let beat = tempo.samples_to_beats(timeline);
        match *event {
            Captured::Expression(e) => {
                let value = trust.value(&e);
                if !value.is_finite() {
                    continue;
                }
                let channel = e.channel & 0x0F;
                if e.coarse {
                    take.expression(channel, e.target, value.clamp(-1.0, 1.0), beat);
                }
                values.set(channel, e.target, value);
                for (own, heard) in held.iter_mut().flatten() {
                    if channel == 0 || *own == channel {
                        heard.message(timeline, e.target, value, *own, values);
                    }
                }
            }
            Captured::Note(n) => {
                let key = n.key & 0x7F;
                let slot = usize::from(key);
                if let Some(done) = take.note_off(key, beat)
                    && let Some((_, heard)) = held[slot].take()
                {
                    spans.push(Span::of(&done, heard, timeline));
                }
                if n.velocity > 0 {
                    let channel = n.channel & 0x0F;
                    take.note_on(key, n.velocity, channel, beat);
                    held[slot] = Some((channel, Heard::begin(timeline, channel, values)));
                }
            }
        }
    }
    take.stop(tempo.samples_to_beats(run.end), |done| {
        if let Some((_, heard)) = held[usize::from(done.pitch & 0x7F)].take() {
            spans.push(Span::of(&done, heard, run.end));
        }
    });
    spans.sort_by_key(|s| s.start);
    spans
}

fn clip(
    run: &RawMidiRun,
    tempo: &TempoMap,
    options: &MidiTakeOptions,
    trust: &BendTrust,
    values: &mut ChannelValues,
) -> MidiClipDesc {
    let clip_start = tempo.samples_to_beats(run.start);
    let clip_length = tempo.samples_to_beats(run.end) - clip_start;
    let mut notes = Vec::new();
    let mut expressions = Vec::new();
    for span in spans(run, tempo, trust, values) {
        let start_beats = tempo.samples_to_beats(span.start) - clip_start;
        let mut length = tempo.samples_to_beats(span.end) - clip_start - start_beats;
        if length < options.short_note_beats {
            length = length.max(options.short_note_length_beats);
        }
        let length_beats = length.min(clip_length - start_beats).max(0.0);
        // Curve times are fractions of the note length.
        let length = length_beats.max(1.0e-6);
        let (pitch_range_semitones, points) = if span.outgrew() {
            let start = clip_start + start_beats;
            span.heard.curve(tempo.sample_rate(), |at| {
                (tempo.samples_to_beats(at) - start) / length
            })
        } else {
            let points = span
                .expression
                .points()
                .iter()
                .map(|point| NoteExpressionPoint {
                    time: (f64::from(point.beat) / length).clamp(0.0, 1.0),
                    value: point.value,
                    target: point.target,
                    shape: ExprShape::Straight,
                    segment: None,
                })
                .collect();
            (DEFAULT_PITCH_RANGE_SEMITONES, points)
        };
        let expressive = !points.is_empty();
        if let Some(first) = points.first() {
            expressions.push(NoteExpressionDesc {
                note: notes.len(),
                curves_enabled: true,
                curve_target: first.target,
                pitch_range_semitones,
                points,
                ..NoteExpressionDesc::default()
            });
        }
        notes.push(MidiNoteDesc {
            start_beats,
            length_beats,
            key: span.key,
            velocity: span.velocity,
            channel: span.channel + 1,
            probability: 1.0,
            expressive,
            ..MidiNoteDesc::default()
        });
    }
    MidiClipDesc {
        id: 0,
        start_beats: clip_start,
        length_beats: clip_length,
        notes,
        expressions,
        ..MidiClipDesc::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::writer::{RawExpression, RawNote};
    use crate::session::TrackId;
    use hyperion_core::TimeSignature;

    fn tempo() -> TempoMap {
        // 120 bpm at 48 kHz: 24_000 samples per beat.
        TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON)
    }

    fn note(timeline: i64, key: u8, velocity: u8) -> RawNote {
        RawNote {
            timeline,
            channel: 0,
            key,
            velocity,
        }
    }

    fn take(runs: Vec<RawMidiRun>) -> RawMidiTake {
        RawMidiTake {
            track: TrackId(5),
            damaged: false,
            dropped_events: 0,
            runs,
        }
    }

    #[test]
    fn pairs_notes_and_closes_hanging_ones() {
        let run = RawMidiRun {
            pass: 0,
            expressions: Vec::new(),
            start: 48_000,
            end: 144_000,
            notes: vec![
                note(48_000, 60, 100),
                note(72_000, 62, 90),
                note(96_000, 60, 0),
                // Retrigger of 62: ends the first 62 at 120_000.
                note(120_000, 62, 80),
                // Off without on: ignored.
                note(130_000, 70, 0),
            ],
        };
        let out = assemble(&take(vec![run]), &tempo(), &MidiTakeOptions::EXACT);
        assert_eq!(out.len(), 1);
        let clip = &out[0].clip;
        assert!((clip.start_beats - 2.0).abs() < 1e-12);
        assert!((clip.length_beats - 4.0).abs() < 1e-12);
        let expected = [
            (0.0, 2.0, 60, 100),
            (1.0, 2.0, 62, 90),
            (3.0, 1.0, 62, 80), // hanging: closed at the run end
        ];
        assert_eq!(clip.notes.len(), expected.len());
        for (n, (start, length, key, velocity)) in clip.notes.iter().zip(expected) {
            assert!((n.start_beats - start).abs() < 1e-12);
            assert!((n.length_beats - length).abs() < 1e-12);
            assert_eq!((n.key, n.velocity), (key, velocity));
        }
        assert!(clip.notes.iter().all(|n| n.channel == 1));
    }

    #[test]
    fn legacy_short_note_rule_is_clamped_to_the_clip() {
        let run = RawMidiRun {
            pass: 2,
            expressions: Vec::new(),
            start: 0,
            end: 48_000,
            notes: vec![
                note(0, 60, 100),
                note(1_000, 60, 0),
                note(42_000, 61, 100),
                note(42_100, 61, 0),
            ],
        };
        let out = assemble(&take(vec![run]), &tempo(), &MidiTakeOptions::default());
        let n = &out[0].clip.notes;
        assert_eq!(out[0].pass, 2);
        assert!((n[0].length_beats - 0.25).abs() < 1e-12);
        // 42_000 = 1.75 beats; 0.25 would end exactly at the clip end (2 beats).
        assert!((n[1].length_beats - 0.25).abs() < 1e-12);
        let exact = assemble(
            &take(vec![RawMidiRun {
                pass: 0,
                expressions: Vec::new(),
                start: 0,
                end: 48_000,
                notes: vec![note(47_000, 64, 100), note(47_100, 64, 0)],
            }]),
            &tempo(),
            &MidiTakeOptions::default(),
        );
        let n = &exact[0].clip.notes[0];
        assert!(n.start_beats + n.length_beats <= 2.0 + 1e-12);
    }

    #[test]
    fn empty_runs_still_make_clips() {
        let run = RawMidiRun {
            pass: 1,
            expressions: Vec::new(),
            start: 24_000,
            end: 48_000,
            notes: Vec::new(),
        };
        let out = assemble(&take(vec![run]), &tempo(), &MidiTakeOptions::EXACT);
        assert_eq!(out.len(), 1);
        assert!(out[0].clip.notes.is_empty());
        assert_eq!(out[0].frames, 24_000);
    }

    fn expression(timeline: i64, channel: u8, target: u8, value: f32) -> RawExpression {
        RawExpression {
            timeline,
            channel,
            target,
            value_bits: value.to_bits(),
            coarse: true,
            announced: false,
        }
    }

    #[test]
    fn expression_lands_on_the_held_notes_of_its_channel() {
        // Two notes on member channels 1 and 2 (0-based), one beat each from beat 0.
        let run = RawMidiRun {
            pass: 0,
            expressions: vec![
                // In front of the first note-on: its starting timbre.
                expression(0, 1, 2, 0.5),
                // While both sound: pressure on channel 1 only, then a master bend.
                expression(12_000, 1, 1, 0.75),
                expression(18_000, 0, 0, -0.5),
                // After the notes: lost.
                expression(40_000, 1, 1, -1.0),
            ],
            start: 0,
            end: 48_000,
            notes: vec![
                RawNote {
                    timeline: 0,
                    channel: 1,
                    key: 60,
                    velocity: 100,
                },
                RawNote {
                    timeline: 0,
                    channel: 2,
                    key: 64,
                    velocity: 90,
                },
                RawNote {
                    timeline: 24_000,
                    channel: 1,
                    key: 60,
                    velocity: 0,
                },
                RawNote {
                    timeline: 24_000,
                    channel: 2,
                    key: 64,
                    velocity: 0,
                },
                // A later note on channel 3 that nobody bent: plain.
                RawNote {
                    timeline: 30_000,
                    channel: 3,
                    key: 67,
                    velocity: 80,
                },
                RawNote {
                    timeline: 36_000,
                    channel: 3,
                    key: 67,
                    velocity: 0,
                },
            ],
        };
        let out = assemble(&take(vec![run]), &tempo(), &MidiTakeOptions::EXACT);
        let clip = &out[0].clip;
        assert_eq!(clip.notes.len(), 3);
        let flags: Vec<bool> = clip.notes.iter().map(|n| n.expressive).collect();
        assert_eq!(flags, [true, true, false]);
        assert_eq!(clip.expressions.len(), 2);

        let first = &clip.expressions[0];
        assert_eq!(clip.notes[first.note].key, 60);
        assert!(first.curves_enabled);
        assert_eq!(first.curve_target, 2);
        let points: Vec<(u8, f32, f64)> = first
            .points
            .iter()
            .map(|p| (p.target, p.value, p.time))
            .collect();
        assert_eq!(points.len(), 3);
        assert_eq!((points[0].0, points[0].1), (2, 0.5));
        assert!(points[0].2.abs() < 1e-9);
        assert_eq!((points[1].0, points[1].1), (1, 0.75));
        assert!((points[1].2 - 0.5).abs() < 1e-6);
        assert_eq!((points[2].0, points[2].1), (0, -0.5));
        assert!((points[2].2 - 0.75).abs() < 1e-6);

        // The other channel hears only the master bend.
        let second = &clip.expressions[1];
        assert_eq!(clip.notes[second.note].key, 64);
        assert_eq!(second.points.len(), 1);
        assert_eq!(second.points[0].target, 0);
    }

    #[test]
    fn a_new_note_starts_from_what_its_channel_last_said() {
        let run = RawMidiRun {
            pass: 0,
            expressions: vec![
                // A centred wheel and a pressure value, both before any note.
                expression(1_000, 0, 0, 0.0),
                expression(2_000, 0, 1, -0.25),
            ],
            start: 0,
            end: 48_000,
            notes: vec![
                RawNote {
                    timeline: 12_000,
                    channel: 0,
                    key: 60,
                    velocity: 100,
                },
                RawNote {
                    timeline: 24_000,
                    channel: 0,
                    key: 60,
                    velocity: 0,
                },
            ],
        };
        let out = assemble(&take(vec![run]), &tempo(), &MidiTakeOptions::EXACT);
        let clip = &out[0].clip;
        assert!(clip.notes[0].expressive);
        let points = &clip.expressions[0].points;
        // The pressure seeds the note; the centred pitch wheel does not.
        assert_eq!(points.len(), 1);
        assert_eq!((points[0].target, points[0].value), (1, -0.25));
        assert!(points[0].time.abs() < 1e-12);
    }

    #[test]
    fn notes_pair_per_key_whatever_the_channel() {
        // On channel 2, off on channel 3 (legacy pairs by key): one note of one beat.
        let run = RawMidiRun {
            pass: 0,
            expressions: vec![expression(6_000, 2, 1, 0.5)],
            start: 0,
            end: 48_000,
            notes: vec![
                RawNote {
                    timeline: 0,
                    channel: 2,
                    key: 60,
                    velocity: 100,
                },
                RawNote {
                    timeline: 24_000,
                    channel: 3,
                    key: 60,
                    velocity: 0,
                },
            ],
        };
        let out = assemble(&take(vec![run]), &tempo(), &MidiTakeOptions::EXACT);
        let clip = &out[0].clip;
        assert_eq!(clip.notes.len(), 1);
        let n = &clip.notes[0];
        assert_eq!((n.key, n.channel, n.velocity), (60, 3, 100));
        assert!(n.start_beats.abs() < 1e-12 && (n.length_beats - 1.0).abs() < 1e-12);
        // The pressure of its own channel reached it.
        assert_eq!(clip.expressions.len(), 1);
        assert_eq!(clip.expressions[0].points[0].target, 1);

        // The same key on two channels at once is one note: the second note-on ends the
        // first (retrigger) and takes the key.
        let run = RawMidiRun {
            pass: 0,
            expressions: Vec::new(),
            start: 0,
            end: 48_000,
            notes: vec![
                RawNote {
                    timeline: 0,
                    channel: 1,
                    key: 62,
                    velocity: 100,
                },
                RawNote {
                    timeline: 12_000,
                    channel: 4,
                    key: 62,
                    velocity: 70,
                },
                RawNote {
                    timeline: 24_000,
                    channel: 1,
                    key: 62,
                    velocity: 0,
                },
            ],
        };
        let out = assemble(&take(vec![run]), &tempo(), &MidiTakeOptions::EXACT);
        let notes: Vec<(f64, f64, u8, u8)> = out[0]
            .clip
            .notes
            .iter()
            .map(|n| (n.start_beats, n.length_beats, n.channel, n.velocity))
            .collect();
        assert_eq!(notes, [(0.0, 0.5, 2, 100), (0.5, 0.5, 5, 70)]);
    }
}
