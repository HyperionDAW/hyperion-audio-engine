//! The small MIDI file writers of the legacy editors ("Other writers"):
//! Pattern and Piano Roll export, Score
//! export and Chord Pads.
//!
//! Each builder returns a [`MidiFile`] at 960 PPQ; commit it with
//! [`crate::interchange::write_verified`]. Model types stay with their
//! owners: callers pass plain note lists. Pattern lanes are passed with their note repeats already
//! expanded (the old exporter wrote one note per repeat occurrence; the occurrence rule belongs to
//! the pattern model).
//!
//! Event order inside a track: by tick, note-offs before note-ons at the same tick (the order
//! the old files read back in), metas first at tick 0. Every note lasts at least one tick, so
//! its own note-off never sorts before its note-on, and every event lies within
//! [`MAX_EXPORT_TICK`] (`MAX_BEAT` beats); a note starting later is left out.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "ticks, keys and velocities are clamped before every narrowing cast"
)]

use core::fmt;

use crate::convert::encode_event;
use crate::interchange::{EXPORT_PPQ, MAX_BEAT, NoteTrack};
use crate::mpe::{
    Dimension, MpeZone, PITCH_CURVE_SEMITONES, ZoneKind, dimension_event, zone_setup_messages,
};
use crate::smf::{Division, Format, MidiFile, Track, TrackEventKind};

const PPQ: f64 = EXPORT_PPQ as f64;

/// One pattern note occurrence (after note-repeat expansion), in quarter-note beats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LaneNote {
    /// Start in beats.
    pub beat: f64,
    /// Length in beats.
    pub length: f64,
    /// Key 0..=127.
    pub key: u8,
    /// Velocity (rounded and clamped to 1..=127 on export).
    pub velocity: f64,
}

/// One pattern lane.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PatternLane {
    /// The lane's channel id; `<= 0` means channel 1. Clamped to 1..=16.
    pub channel_id: i32,
    /// Note occurrences.
    pub notes: Vec<LaneNote>,
}

fn tempo_event(bpm: f64, min: f64, max: f64) -> TrackEventKind {
    let bpm = if bpm.is_nan() {
        min
    } else {
        bpm.clamp(min, max)
    };
    TrackEventKind::tempo((60_000_000.0 / bpm).round() as u32)
}

/// Latest tick a writer puts an event at: [`MAX_BEAT`] beats, the project export's limit. A note
/// starting there or later (a corrupt or hand-edited position) is left out; a note running past
/// it ends there.
pub const MAX_EXPORT_TICK: u64 = MAX_BEAT as u64 * EXPORT_PPQ as u64;

/// Most expression points the MPE export writes for one note; a longer note is sampled more
/// coarsely than [`MPE_EXPORT_RATE_HZ`].
pub const MAX_CURVE_POINTS: u64 = 65_536;

/// Tick of a beat position: 0 for negative or non-finite, saturating above.
fn tick_of(beat: f64) -> u64 {
    if beat.is_finite() && beat > 0.0 {
        (beat * PPQ).round() as u64
    } else {
        0
    }
}

/// Ticks of a length, at most [`MAX_EXPORT_TICK`]; 0 for zero, negative or non-finite.
fn length_ticks(length: f64) -> u64 {
    if length.is_finite() && length > 0.0 {
        (length * PPQ).round().min(MAX_EXPORT_TICK as f64) as u64
    } else {
        0
    }
}

/// Pushes note on/off pairs `(on_tick, off_tick, channel 0..=15, key, velocity)` in the export
/// order. Every note-off comes at least one tick after its note-on (a zero-tick note would
/// otherwise be closed before it opens and hang), and no later than [`MAX_EXPORT_TICK`]; a note
/// starting at or after [`MAX_EXPORT_TICK`] is left out.
fn push_notes(track: &mut Track, mut notes: Vec<(u64, u64, u8, u8, u8)>) {
    let mut events: Vec<(u64, bool, u8, u8, u8)> = Vec::with_capacity(notes.len() * 2);
    for (on, off, ch, key, vel) in notes.drain(..) {
        if on >= MAX_EXPORT_TICK {
            continue;
        }
        events.push((on, false, ch, key, vel));
        events.push((off.clamp(on + 1, MAX_EXPORT_TICK), true, ch, key, 0));
    }
    events.sort_by_key(|e| (e.0, !e.1));
    for (tick, off, ch, key, vel) in events {
        track.push(
            tick,
            TrackEventKind::Midi {
                status: if off { 0x80 } else { 0x90 } | ch,
                data1: key,
                data2: vel,
            },
        );
    }
}

fn lane_channel(channel_id: i32) -> u8 {
    (if channel_id > 0 { channel_id } else { 1 }).clamp(1, 16) as u8 - 1
}

fn lane_velocity(v: f64) -> u8 {
    if v.is_nan() {
        1
    } else {
        v.round().clamp(1.0, 127.0) as u8
    }
}

/// Pattern export: a tempo-only first track (BPM clamped 20..=400), then one track per lane
/// (empty lanes too) on the lane's channel, no time signature and no track names. Lengths are at
/// least one tick.
pub fn build_pattern_file(bpm: f64, lanes: &[PatternLane]) -> MidiFile {
    let mut file = MidiFile::new(Format::MultiTrack, Division::Ppq(EXPORT_PPQ));
    let mut tempo = Track::default();
    tempo.push(0, tempo_event(bpm, 20.0, 400.0));
    file.tracks.push(tempo);
    for lane in lanes {
        let ch = lane_channel(lane.channel_id);
        let notes = lane
            .notes
            .iter()
            .map(|n| {
                let on = tick_of(n.beat);
                let len = length_ticks(n.length).max(1);
                (
                    on,
                    on.saturating_add(len),
                    ch,
                    n.key.min(127),
                    lane_velocity(n.velocity),
                )
            })
            .collect();
        let mut track = Track::default();
        push_notes(&mut track, notes);
        file.tracks.push(track);
    }
    file
}

/// Piano Roll export: the active lane alone, laid out like [`build_pattern_file`].
pub fn build_piano_roll_file(bpm: f64, lane: &PatternLane) -> MidiFile {
    build_pattern_file(bpm, core::slice::from_ref(lane))
}

/// Largest score the score writer accepts.
pub const MAX_SCORE_NOTES: usize = 100_000;
/// Latest note end of a score (beats).
pub const MAX_SCORE_BEAT: f64 = 16_384.0;

/// Score export failures; `Display` is the user-facing legacy text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScoreError {
    /// Tempo outside 1..=999 BPM or a bad time signature.
    InvalidTempoOrMeter,
    /// A note is out of range.
    InvalidNote,
    /// No notes.
    NothingToExport,
    /// More than [`MAX_SCORE_NOTES`] notes.
    TooLarge,
    /// Writing failed (returned by the caller's commit step).
    WriteFailed,
}

impl fmt::Display for ScoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidTempoOrMeter => "The score tempo or time signature is invalid.",
            Self::InvalidNote => "The score contains invalid or out-of-range note data.",
            Self::NothingToExport => "There are no notes to export.",
            Self::TooLarge => "Split scores larger than 100,000 notes before exporting.",
            Self::WriteFailed => "Could not write the MIDI score.",
        })
    }
}

impl std::error::Error for ScoreError {}

/// Score export (MIDI form): a conductor track with tempo and time signature, then one track per
/// score track with its name meta. Validation and messages are the legacy ones (tempo 1..=999,
/// numerator 1..=32, denominator a power of two 1..=64, notes inside 0..=16384 beats, keys
/// 0..=127, channels 1..=16, at most 100 000 notes). `legacy_time_signature_bytes` writes the old
/// `01 60` clocks/32nds bytes instead of the standard `18 08`.
///
/// The SMF tempo field holds at most 16 777 215 µs per quarter (24 bits), about 3.58 BPM. A
/// slower accepted tempo (1 to ~3.58 BPM) is written as that slowest representable tempo, so the
/// file plays at ~3.58 BPM. The legacy writer passed the value on unchecked and the low 24 bits
/// were kept (1 BPM became 0x938700 = 9 668 352 µs, ~6.21 BPM); that wrap is a legacy bug and is not copied.
///
/// # Errors
/// [`ScoreError`] as listed above.
pub fn build_score_file(
    tracks: &[NoteTrack],
    bpm: f64,
    numerator: u8,
    denominator: u16,
    legacy_time_signature_bytes: bool,
) -> Result<MidiFile, ScoreError> {
    if !bpm.is_finite()
        || !(1.0..=999.0).contains(&bpm)
        || !(1..=32).contains(&numerator)
        || !(1..=64).contains(&denominator)
        || !denominator.is_power_of_two()
    {
        return Err(ScoreError::InvalidTempoOrMeter);
    }
    let mut count = 0usize;
    for n in tracks.iter().flat_map(|t| &t.notes) {
        count += 1;
        if !n.beat.is_finite()
            || !n.length.is_finite()
            || n.beat < 0.0
            || n.length <= 0.0
            || n.beat + n.length > MAX_SCORE_BEAT
            || n.key > 127
            || !(1..=16).contains(&n.channel)
        {
            return Err(ScoreError::InvalidNote);
        }
    }
    if count == 0 {
        return Err(ScoreError::NothingToExport);
    }
    if count > MAX_SCORE_NOTES {
        return Err(ScoreError::TooLarge);
    }
    let mut file = MidiFile::new(Format::MultiTrack, Division::Ppq(EXPORT_PPQ));
    let mut conductor = Track::default();
    conductor.push(0, tempo_event(bpm, 1.0, 999.0));
    conductor.push(
        0,
        if legacy_time_signature_bytes {
            TrackEventKind::time_signature_legacy(numerator, denominator)
        } else {
            TrackEventKind::time_signature(numerator, denominator)
        },
    );
    file.tracks.push(conductor);
    for t in tracks {
        let mut track = Track::default();
        track.push(0, TrackEventKind::track_name(&t.name));
        let notes = t
            .notes
            .iter()
            .map(|n| {
                (
                    tick_of(n.beat),
                    tick_of(n.beat + n.length),
                    n.channel - 1,
                    n.key,
                    n.velocity.clamp(1, 127),
                )
            })
            .collect();
        push_notes(&mut track, notes);
        file.tracks.push(track);
    }
    Ok(file)
}

/// One chord pad note.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChordNote {
    /// Key (clamped to 0..=127).
    pub key: i32,
    /// Velocity (clamped to 1..=127).
    pub velocity: i32,
    /// Start in beats.
    pub start_beat: f64,
    /// Length in beats (at least 1/64 beat on export).
    pub length_beats: f64,
}

/// Chord Pads export: one track with the name meta, the tempo (clamped 20..=400) and every note
/// on channel 1.
pub fn build_chord_pads_file(notes: &[ChordNote], bpm: f64, name: &str) -> MidiFile {
    let mut file = MidiFile::new(Format::MultiTrack, Division::Ppq(EXPORT_PPQ));
    let mut track = Track::default();
    track.push(0, TrackEventKind::track_name(name));
    track.push(0, tempo_event(bpm, 20.0, 400.0));
    let list = notes
        .iter()
        .map(|n| {
            let length = if n.length_beats.is_finite() {
                n.length_beats.max(1.0 / 64.0)
            } else {
                1.0 / 64.0
            };
            (
                tick_of(n.start_beat),
                tick_of(n.start_beat + length),
                0,
                n.key.clamp(0, 127) as u8,
                n.velocity.clamp(1, 127) as u8,
            )
        })
        .collect();
    push_notes(&mut track, list);
    file.tracks.push(track);
    file
}

/// One pattern note for the MPE export.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MpeNote {
    /// Start in beats.
    pub beat: f64,
    /// Length in beats.
    pub length: f64,
    /// Key 0..=127.
    pub key: u8,
    /// Velocity (rounded and clamped to 1..=127).
    pub velocity: f64,
    /// The dimension the note's curve drives (pitch, pressure or timbre), if any.
    pub target: Option<Dimension>,
}

/// Expression sampling rate of the MPE export (points per second).
pub const MPE_EXPORT_RATE_HZ: f64 = 200.0;

/// Pattern export as MPE MIDI: one track per lane, each starting
/// with Reset All Controllers and the MPE zone announcement on channel 0; notes take the first
/// free member channel (1..=15) for their duration, and the note's curve is sampled every
/// `960 * bpm / (60 * 200)` ticks (200 per second; BPM clamped 20..=400) from its start to its
/// end. `value_at(lane, note, t)` returns the curve value (`-1..=1`) at normalised note time `t`;
/// pitch is written as `value * 4` semitones over ±48. No tempo track, like the old file.
///
/// Deliberate differences from the old exporter: the zone announcement is the one playback sends
/// ([`zone_setup_messages`]: 15 members, then RPN null) instead of 14 members without RPN null,
/// and when every member channel is busy the note takes the one that frees first instead of
/// piling onto the first member channel.
pub fn build_mpe_pattern_file(
    bpm: f64,
    lanes: &[Vec<MpeNote>],
    value_at: impl Fn(usize, usize, f64) -> f64,
) -> MidiFile {
    let bpm = if bpm.is_nan() {
        120.0
    } else {
        bpm.clamp(20.0, 400.0)
    };
    let step = ((PPQ * bpm / (60.0 * MPE_EXPORT_RATE_HZ)).round() as u64).max(1);
    let mut file = MidiFile::new(Format::MultiTrack, Division::Ppq(EXPORT_PPQ));
    let zone = MpeZone {
        kind: ZoneKind::Lower,
        members: 15,
    };
    for (lane_index, lane) in lanes.iter().enumerate() {
        // (tick, class: 0 = note-off first, 1 = the rest in insertion order, seq, bytes)
        let mut events: Vec<(u64, u8, usize, [u8; 3])> = Vec::new();
        let push = |events: &mut Vec<(u64, u8, usize, [u8; 3])>, tick: u64, class: u8, bytes| {
            let seq = events.len();
            events.push((tick, class, seq, bytes));
        };
        push(&mut events, 0, 1, [0xB0, 121, 0]);
        for message in zone_setup_messages(zone) {
            push(&mut events, 0, 1, message);
        }
        let mut order: Vec<usize> = (0..lane.len()).collect();
        order.sort_by(|&a, &b| lane[a].beat.total_cmp(&lane[b].beat));
        let mut busy_until = [f64::NEG_INFINITY; 16];
        for note_index in order {
            let n = lane[note_index];
            let start = tick_of(n.beat);
            if start >= MAX_EXPORT_TICK {
                continue;
            }
            let channel = (1..=15u8)
                .find(|&c| busy_until[usize::from(c)] <= n.beat)
                .unwrap_or_else(|| {
                    (1..=15u8)
                        .min_by(|&a, &b| {
                            busy_until[usize::from(a)].total_cmp(&busy_until[usize::from(b)])
                        })
                        .unwrap_or(1)
                });
            busy_until[usize::from(channel)] = n.beat + n.length;
            // At least one tick (the note-off sorts before a note-on at the same tick), ending
            // by MAX_EXPORT_TICK.
            let len = length_ticks(n.length).clamp(1, MAX_EXPORT_TICK - start);
            let end = start + len;
            let step = step.max(len.div_ceil(MAX_CURVE_POINTS));
            push(
                &mut events,
                start,
                1,
                [0x90 | channel, n.key.min(127), lane_velocity(n.velocity)],
            );
            if let Some(dimension @ (Dimension::Pitch | Dimension::Pressure | Dimension::Timbre)) =
                n.target
            {
                let mut tick = start;
                while tick < end {
                    let t = (tick - start) as f64 / len as f64;
                    let v = value_at(lane_index, note_index, t).clamp(-1.0, 1.0);
                    let v = if dimension == Dimension::Pitch {
                        v * PITCH_CURVE_SEMITONES
                    } else {
                        v
                    };
                    let body = dimension_event(channel, dimension, v);
                    if let Some(bytes) = encode_event(&body).iter().next() {
                        let mut b = [0u8; 3];
                        let n = bytes.len().min(3);
                        b[..n].copy_from_slice(&bytes[..n]);
                        push(&mut events, tick, 1, b);
                    }
                    tick += step;
                }
            }
            push(&mut events, end, 0, [0x80 | channel, n.key.min(127), 0]);
        }
        events.sort_by_key(|e| (e.0, e.1, e.2));
        let mut track = Track::default();
        for (tick, _, _, bytes) in events {
            let len = if bytes[0] & 0xF0 == 0xD0 { 2 } else { 3 };
            if let Some(kind) = TrackEventKind::midi(&bytes[..len]) {
                track.push(tick, kind);
            }
        }
        file.tracks.push(track);
    }
    file
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interchange::{Note, write_verified};
    use crate::smf::meta;

    fn midi(file: &MidiFile, track: usize) -> Vec<(u64, [u8; 3])> {
        file.tracks[track]
            .events
            .iter()
            .filter_map(|e| e.kind.midi_bytes().map(|(b, _)| (e.tick, b)))
            .collect()
    }

    #[test]
    fn pattern_file_layout() {
        let lanes = [
            PatternLane {
                channel_id: 0,
                notes: vec![
                    LaneNote {
                        beat: 0.5,
                        length: 0.25,
                        key: 36,
                        velocity: 127.6,
                    },
                    LaneNote {
                        beat: 0.25,
                        length: 0.25,
                        key: 38,
                        velocity: 0.2,
                    },
                    LaneNote {
                        beat: 1.0,
                        length: 0.0,
                        key: 42,
                        velocity: 90.0,
                    },
                ],
            },
            PatternLane {
                channel_id: 22,
                notes: Vec::new(),
            },
        ];
        let file = build_pattern_file(500.0, &lanes);
        assert_eq!(file.format, Format::MultiTrack);
        assert_eq!(file.division, Division::Ppq(960));
        assert_eq!(file.tracks.len(), 3);
        // Tempo only, clamped to 400 BPM; no names, no time signature.
        let t0 = &file.tracks[0].events;
        assert_eq!(t0.len(), 1);
        assert_eq!(t0[0].kind.as_tempo(), Some(150_000));
        assert!(file.tracks[1].name().is_none());
        assert_eq!(
            midi(&file, 1),
            vec![
                (240, [0x90, 38, 1]),
                (480, [0x80, 38, 0]),
                (480, [0x90, 36, 127]),
                (720, [0x80, 36, 0]),
                (960, [0x90, 42, 90]),
                (961, [0x80, 42, 0]), // at least one tick
            ]
        );
        assert!(midi(&file, 2).is_empty());

        let roll = build_piano_roll_file(
            10.0,
            &PatternLane {
                channel_id: 3,
                notes: vec![lanes[0].notes[0]],
            },
        );
        assert_eq!(roll.tracks.len(), 2);
        assert_eq!(roll.tracks[0].events[0].kind.as_tempo(), Some(3_000_000));
        assert_eq!(midi(&roll, 1)[0], (480, [0x92, 36, 127]));
    }

    fn score_track(name: &str, notes: Vec<Note>) -> NoteTrack {
        NoteTrack {
            name: name.into(),
            channel: 1,
            notes,
            program: None,
        }
    }

    fn note(beat: f64, length: f64, key: u8, channel: u8) -> Note {
        Note {
            beat,
            length,
            key,
            velocity: 100,
            channel,
        }
    }

    /// Tempos slower than the 24-bit field allows are written as the slowest representable
    /// tempo, not wrapped like the legacy writer did (request item 5).
    #[test]
    fn score_tempo_below_the_24_bit_field_is_clamped_not_wrapped() {
        let tracks = [score_track("Piano", vec![note(0.0, 1.0, 60, 1)])];
        let tempo = |bpm| {
            build_score_file(&tracks, bpm, 4, 4, false).unwrap().tracks[0].events[0]
                .kind
                .as_tempo()
        };
        assert_eq!(tempo(1.0), Some(0x00FF_FFFF));
        assert_eq!(tempo(3.0), Some(0x00FF_FFFF));
        // Just above the limit the exact value is kept.
        assert_eq!(tempo(3.6), Some(16_666_667));
        assert_eq!(tempo(999.0), Some(60_060));
    }

    #[test]
    fn score_file_layout_and_errors() {
        let tracks = [
            score_track("Violin", vec![note(0.0, 1.0, 76, 1)]),
            score_track("Cello", vec![note(1.5, 0.5, 48, 2)]),
        ];
        let file = build_score_file(&tracks, 90.0, 3, 4, false).unwrap();
        assert_eq!(file.tracks.len(), 3);
        let c = &file.tracks[0].events;
        assert_eq!(c[0].kind.as_tempo(), Some(666_667));
        assert_eq!(c[1].kind.as_time_signature(), Some((3, 4)));
        assert_eq!(file.tracks[1].name().as_deref(), Some("Violin"));
        assert_eq!(
            midi(&file, 2),
            vec![(1440, [0x91, 48, 100]), (1920, [0x81, 48, 0])]
        );
        let legacy = build_score_file(&tracks, 90.0, 3, 4, true).unwrap();
        assert_eq!(
            legacy.tracks[0].events[1].kind,
            TrackEventKind::Meta {
                kind: meta::TIME_SIGNATURE,
                data: vec![3, 2, 1, 96]
            }
        );

        let err =
            |t: &[NoteTrack], bpm, num, den| build_score_file(t, bpm, num, den, false).unwrap_err();
        assert_eq!(err(&tracks, 1000.0, 4, 4), ScoreError::InvalidTempoOrMeter);
        assert_eq!(err(&tracks, 120.0, 4, 6), ScoreError::InvalidTempoOrMeter);
        assert_eq!(err(&tracks, 120.0, 33, 4), ScoreError::InvalidTempoOrMeter);
        assert_eq!(
            err(
                &[score_track("x", vec![note(16_384.0, 1.0, 60, 1)])],
                120.0,
                4,
                4
            ),
            ScoreError::InvalidNote
        );
        assert_eq!(
            err(
                &[score_track("x", vec![note(0.0, 1.0, 60, 17)])],
                120.0,
                4,
                4
            ),
            ScoreError::InvalidNote
        );
        assert_eq!(
            err(&[score_track("x", vec![])], 120.0, 4, 4),
            ScoreError::NothingToExport
        );
        let many = vec![note(0.0, 1.0, 60, 1); MAX_SCORE_NOTES + 1];
        assert_eq!(
            err(&[score_track("x", many)], 120.0, 4, 4),
            ScoreError::TooLarge
        );
        assert_eq!(
            ScoreError::TooLarge.to_string(),
            "Split scores larger than 100,000 notes before exporting."
        );
    }

    #[test]
    fn chord_pads_file_layout_and_verified_write() {
        let notes = [
            ChordNote {
                key: 60,
                velocity: 94,
                start_beat: 0.0,
                length_beats: 2.0,
            },
            ChordNote {
                key: 200,
                velocity: 0,
                start_beat: 2.0,
                length_beats: 0.0,
            },
        ];
        let file = build_chord_pads_file(&notes, 128.0, "Chords");
        assert_eq!(file.tracks.len(), 1);
        let t = &file.tracks[0].events;
        assert_eq!(
            t[0].kind.as_text(meta::TRACK_NAME).as_deref(),
            Some("Chords")
        );
        assert_eq!(t[1].kind.as_tempo(), Some(468_750));
        assert_eq!(
            midi(&file, 0),
            vec![
                (0, [0x90, 60, 94]),
                (1920, [0x80, 60, 0]),
                (1920, [0x90, 127, 1]),
                (1935, [0x80, 127, 0]), // 1/64 beat minimum
            ]
        );
        let dir = std::env::temp_dir().join(format!("hyp-midi-writers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chords.mid");
        write_verified(&file, &path, true).unwrap();
        let back = MidiFile::read(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(midi(&back, 0), midi(&file, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mpe_pattern_file_allocates_members_and_samples_curves() {
        let note = |beat, length, key, target| MpeNote {
            beat,
            length,
            key,
            velocity: 100.0,
            target,
        };
        let lanes = vec![vec![
            note(0.5, 0.5, 64, None),
            note(0.0, 1.0, 60, Some(Dimension::Pitch)),
            note(1.0, 0.25, 62, Some(Dimension::Timbre)),
        ]];
        // 120 BPM: a point every 10 ticks (round(9.6); 200 per second).
        let file = build_mpe_pattern_file(120.0, &lanes, |_, n, t| if n == 1 { t } else { -1.0 });
        assert_eq!(file.tracks.len(), 1);
        let ev = midi(&file, 0);
        assert_eq!(
            ev[..6],
            [
                (0, [0xB0, 121, 0]),
                (0, [0xB0, 101, 0]),
                (0, [0xB0, 100, 6]),
                (0, [0xB0, 6, 15]),
                (0, [0xB0, 101, 127]),
                (0, [0xB0, 100, 127]),
            ]
        );
        assert_eq!(ev[6], (0, [0x91, 60, 100]));
        assert_eq!(ev[7], (0, [0xE1, 0x00, 0x40])); // t = 0: centre
        let bends = ev.iter().filter(|e| e.1[0] == 0xE1).count();
        assert_eq!(bends, 96); // ticks 0, 10, .. 950
        // The second note overlaps the first: channel 2. The third reuses channel 1 at 1.0.
        assert!(ev.contains(&(480, [0x92, 64, 100])));
        assert!(ev.contains(&(960, [0x91, 62, 100])));
        // At 960 channel 1's note-off comes before the next note-on.
        let off = ev.iter().position(|e| *e == (960, [0x81, 60, 0])).unwrap();
        let on = ev
            .iter()
            .position(|e| *e == (960, [0x91, 62, 100]))
            .unwrap();
        assert!(off < on);
        assert!(ev.contains(&(960, [0xB1, 74, 0])));
    }

    /// Plays every track like a device would: each note-off must close a sounding note and no
    /// note may sound at the end. Returns the problems found.
    fn hanging_notes(file: &MidiFile) -> Vec<String> {
        let mut problems = Vec::new();
        for t in 0..file.tracks.len() {
            let mut sounding = std::collections::HashMap::<(u8, u8), u32>::new();
            for (tick, b) in midi(file, t) {
                let key = (b[0] & 0x0F, b[1]);
                match b[0] & 0xF0 {
                    0x90 if b[2] > 0 => *sounding.entry(key).or_default() += 1,
                    0x80 | 0x90 => match sounding.get_mut(&key) {
                        Some(n) if *n > 0 => *n -= 1,
                        _ => problems.push(format!("track {t}: off before on {key:?} @{tick}")),
                    },
                    _ => {}
                }
            }
            for (key, n) in sounding {
                if n > 0 {
                    problems.push(format!("track {t}: {key:?} still sounding"));
                }
            }
        }
        problems
    }

    fn max_tick(file: &MidiFile) -> u64 {
        file.tracks
            .iter()
            .flat_map(|t| t.events.iter().map(|e| e.tick))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn far_positions_and_lengths_stay_inside_the_export_range() {
        let lane = |notes: Vec<(f64, f64, u8)>| PatternLane {
            channel_id: 1,
            notes: notes
                .into_iter()
                .map(|(beat, length, key)| LaneNote {
                    beat,
                    length,
                    key,
                    velocity: 100.0,
                })
                .collect(),
        };
        let file = build_pattern_file(
            120.0,
            &[lane(vec![
                (1e30, 1.0, 60),
                (f64::MAX, f64::MAX, 61),
                (2e6, 1.0, 62),
                (0.0, f64::MAX, 63),
                (1.0, 1e30, 64),
                (999_999.5, 10.0, 65),
            ])],
        );
        assert!(max_tick(&file) <= MAX_EXPORT_TICK, "{}", max_tick(&file));
        let keys: Vec<u8> = midi(&file, 1)
            .iter()
            .filter(|e| e.1[0] == 0x90)
            .map(|e| e.1[1])
            .collect();
        assert_eq!(
            keys,
            [63, 64, 65],
            "notes starting past MAX_BEAT are left out"
        );
        assert!(
            hanging_notes(&file).is_empty(),
            "{:?}",
            hanging_notes(&file)
        );
        // Fits a handful of gap fillers instead of billions.
        let bytes = file.try_write().expect("writable");
        assert!(bytes.len() < 4096, "{} bytes", bytes.len());

        let pads = build_chord_pads_file(
            &[ChordNote {
                key: 60,
                velocity: 100,
                start_beat: 1e30,
                length_beats: f64::MAX,
            }],
            120.0,
            "far",
        );
        assert!(midi(&pads, 0).is_empty());

        let mpe = build_mpe_pattern_file(
            120.0,
            &[vec![
                MpeNote {
                    beat: 0.0,
                    length: 1e30,
                    key: 60,
                    velocity: 100.0,
                    target: Some(Dimension::Pitch),
                },
                MpeNote {
                    beat: f64::MAX,
                    length: 1.0,
                    key: 61,
                    velocity: 100.0,
                    target: None,
                },
            ]],
            |_, _, t| t,
        );
        assert!(max_tick(&mpe) <= MAX_EXPORT_TICK);
        let bends = midi(&mpe, 0)
            .iter()
            .filter(|e| e.1[0] & 0xF0 == 0xE0)
            .count();
        assert!(bends as u64 <= MAX_CURVE_POINTS, "{bends}");
        assert!(hanging_notes(&mpe).is_empty(), "{:?}", hanging_notes(&mpe));
    }

    #[test]
    fn notes_shorter_than_a_tick_still_end_after_they_start() {
        let tracks = [score_track(
            "short",
            vec![note(1.0, 1e-4, 60, 1), note(2.0, 1.0 / 3000.0, 62, 1)],
        )];
        let score = build_score_file(&tracks, 120.0, 4, 4, false).unwrap();
        assert!(
            hanging_notes(&score).is_empty(),
            "{:?}",
            hanging_notes(&score)
        );
        assert_eq!(
            midi(&score, 1)[..2],
            [(960, [0x90, 60, 100]), (961, [0x80, 60, 0])]
        );

        let chord = |start_beat, length_beats, key| ChordNote {
            key,
            velocity: 100,
            start_beat,
            length_beats,
        };
        let pads = build_chord_pads_file(
            &[
                chord(-2.0, 0.5, 60),
                chord(1.0, f64::INFINITY, 62),
                chord(f64::NAN, 1.0, 64),
                chord(3.0, f64::NEG_INFINITY, 65),
            ],
            120.0,
            "edge",
        );
        assert!(
            hanging_notes(&pads).is_empty(),
            "{:?}",
            hanging_notes(&pads)
        );
        // An infinite length is the 1/64 beat minimum.
        assert!(midi(&pads, 0).contains(&(975, [0x80, 62, 0])));

        let mpe_note = |beat, length, key| MpeNote {
            beat,
            length,
            key,
            velocity: 100.0,
            target: Some(Dimension::Pressure),
        };
        let mpe = build_mpe_pattern_file(
            120.0,
            &[vec![
                mpe_note(0.0, 0.0, 60),
                mpe_note(1.0, -1.0, 61),
                mpe_note(2.0, f64::NAN, 62),
                mpe_note(3.0, 1e-5, 63),
            ]],
            |_, _, _| 0.5,
        );
        assert!(hanging_notes(&mpe).is_empty(), "{:?}", hanging_notes(&mpe));
    }
}
