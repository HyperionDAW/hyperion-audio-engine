//! Legacy-compatible SMF import view and project export.
//!
//! * [`import_tracks`] turns a parsed file into one [`NoteTrack`] per (MIDI track x channel)
//!   that has notes. Positions are quarter-note beats (`tick / PPQ`, tempo map deliberately
//!   ignored, like the old importer). Error texts are the legacy ones.
//! * [`build_project_file`] / [`write_project_file`] reproduce the old project exporter: type 1,
//!   960 PPQ, a conductor track, one track per non-empty source track with a distinct MIDI port
//!   meta, the legacy limits, and a verify-after-write step before the atomic commit.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "ticks and counts are range-checked before every narrowing cast"
)]

use core::fmt;
use std::path::Path;

use crate::smf::{Division, Format, MidiFile, Track, TrackEventKind, meta};

/// One note in quarter-note beats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Note {
    /// Start in beats.
    pub beat: f64,
    /// Length in beats.
    pub length: f64,
    /// Key 0..=127.
    pub key: u8,
    /// Velocity 1..=127.
    pub velocity: u8,
    /// MIDI channel 1..=16 (as shown to users, not the 0-based wire value).
    pub channel: u8,
}

/// Notes of one track on one channel.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NoteTrack {
    /// Display name.
    pub name: String,
    /// MIDI channel 1..=16.
    pub channel: u8,
    /// Notes.
    pub notes: Vec<Note>,
    /// First program change seen on the channel.
    pub program: Option<u8>,
}

/// Import failures; `Display` is the user-facing legacy text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImportError {
    /// The file could not be parsed.
    Unreadable,
    /// SMPTE time division.
    SmpteTiming,
    /// A note-on never got a note-off.
    UnterminatedNote,
    /// Zero/negative length or absurd position.
    InvalidNoteTiming,
    /// No notes at all.
    NoNotes,
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreadable => "Could not read the MIDI file.",
            Self::SmpteTiming => {
                "This file uses SMPTE timing. Convert it to musical PPQ MIDI before importing."
            }
            Self::UnterminatedNote => {
                "MIDI contains an unterminated note; repair the file before importing."
            }
            Self::InvalidNoteTiming => "MIDI contains invalid note timing.",
            Self::NoNotes => "The MIDI file contains no notes.",
        })
    }
}

impl std::error::Error for ImportError {}

/// Maximum beat position accepted by import and export.
pub const MAX_BEAT: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy)]
struct Raw {
    tick: u64,
    channel: u8,
    key: u8,
    velocity: u8,
    on: bool,
}

fn channel_notes(file: &MidiFile, track: &Track, ppq: f64) -> Result<Vec<Note>, ImportError> {
    // Collect note events, then order like the old reader: by tick, with note-offs ahead of
    // note-ons that share a tick.
    let mut raw: Vec<Raw> = track
        .events
        .iter()
        .filter_map(|e| match e.kind {
            TrackEventKind::Midi {
                status,
                data1,
                data2,
            } if matches!(status & 0xF0, 0x80 | 0x90) => Some(Raw {
                tick: e.tick,
                channel: status & 0x0F,
                key: data1,
                velocity: data2,
                on: status & 0xF0 == 0x90 && data2 > 0,
            }),
            _ => None,
        })
        .collect();
    let _ = file;
    raw.sort_by_key(|r| (r.tick, r.on));

    let mut notes = Vec::new();
    for i in 0..raw.len() {
        let r = raw[i];
        if !r.on {
            continue;
        }
        let end = raw[i + 1..]
            .iter()
            .find(|n| n.key == r.key && n.channel == r.channel)
            .map(|n| n.tick)
            .ok_or(ImportError::UnterminatedNote)?;
        let start = r.tick as f64 / ppq;
        let end = end as f64 / ppq;
        if end <= start || end > MAX_BEAT {
            return Err(ImportError::InvalidNoteTiming);
        }
        notes.push((
            r.channel,
            Note {
                beat: start,
                length: end - start,
                key: r.key,
                velocity: r.velocity,
                channel: r.channel + 1,
            },
        ));
    }
    // Stable: keep the per-channel file order.
    let mut by_channel: Vec<Note> = Vec::with_capacity(notes.len());
    for ch in 0..16u8 {
        by_channel.extend(notes.iter().filter(|(c, _)| *c == ch).map(|(_, n)| *n));
    }
    Ok(by_channel)
}

/// Converts a parsed file into per-track, per-channel note lists.
///
/// `file_stem` names tracks that have no name meta (`"<stem> T<n>"`, 1-based).
pub fn import_tracks(file: &MidiFile, file_stem: &str) -> Result<Vec<NoteTrack>, ImportError> {
    let ppq = match file.division {
        Division::Ppq(p) if p > 0 => f64::from(p),
        _ => return Err(ImportError::SmpteTiming),
    };
    let mut result = Vec::new();
    for (t, track) in file.tracks.iter().enumerate() {
        let name = track
            .name()
            .unwrap_or_else(|| format!("{file_stem} T{}", t + 1));
        let all = channel_notes(file, track, ppq)?;
        for channel in 1..=16u8 {
            let notes: Vec<Note> = all
                .iter()
                .filter(|n| n.channel == channel)
                .copied()
                .collect();
            if notes.is_empty() {
                continue;
            }
            let program = track.events.iter().find_map(|e| match e.kind {
                TrackEventKind::Midi { status, data1, .. }
                    if status & 0xF0 == 0xC0 && (status & 0x0F) + 1 == channel =>
                {
                    Some(data1)
                }
                _ => None,
            });
            result.push(NoteTrack {
                name: name.clone(),
                channel,
                notes,
                program,
            });
        }
    }
    if result.is_empty() {
        Err(ImportError::NoNotes)
    } else {
        Ok(result)
    }
}

/// Parses SMF bytes and imports them.
pub fn import_bytes(data: &[u8], file_stem: &str) -> Result<Vec<NoteTrack>, ImportError> {
    let file = MidiFile::read(data).map_err(|_| ImportError::Unreadable)?;
    import_tracks(&file, file_stem)
}

// ---------------------------------------------------------------------------------------------
// Project export
// ---------------------------------------------------------------------------------------------

/// Exporter ticks per quarter note.
pub const EXPORT_PPQ: u16 = 960;
/// Maximum number of exported notes.
pub const MAX_NOTES: usize = 500_000;
/// Maximum number of non-empty tracks.
pub const MAX_TRACKS: usize = 128;

/// Frozen project data handed to the exporter.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportSnapshot {
    /// Tempo, 4..=1000 BPM.
    pub bpm: f64,
    /// Time signature numerator 1..=255.
    pub numerator: u16,
    /// Time signature denominator: power of two, 1..=128.
    pub denominator: u16,
    /// Source tracks (empty ones are skipped).
    pub tracks: Vec<NoteTrack>,
}

/// Export failures; `Display` is the user-facing legacy text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExportError {
    /// Tempo or time signature out of range.
    InvalidTempoOrMeter,
    /// More than [`MAX_TRACKS`] non-empty tracks.
    TooManyTracks,
    /// Bad note data or more than [`MAX_NOTES`] notes.
    InvalidData,
    /// No notes to write.
    NothingToExport,
    /// The caller's cancel callback fired.
    Cancelled,
    /// Writing or verifying the file failed; existing files were left alone.
    WriteFailed,
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidTempoOrMeter => "Invalid project tempo or time signature.",
            Self::TooManyTracks => "Project MIDI supports up to 128 non-empty tracks.",
            Self::InvalidData => "Invalid or oversized project MIDI data.",
            Self::NothingToExport => {
                "No arranged MIDI or pattern notes to export. Audio clips cannot be stored as MIDI."
            }
            Self::Cancelled => "Export cancelled.",
            Self::WriteFailed => {
                "Could not write and verify the MIDI file. Existing files were retained."
            }
        })
    }
}

impl std::error::Error for ExportError {}

/// Options of the project exporter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExportOptions {
    /// Write the time signature meta with the bytes the old app wrote (`01 60`) instead of the
    /// standard `18 08` (24 MIDI clocks per click, 8 thirty-seconds per quarter). Only the
    /// legacy parity tests need this.
    pub legacy_time_signature_bytes: bool,
}

/// Builds the SMF for a project snapshot (type 1, 960 PPQ) with the standard time signature
/// bytes. `cancelled` is polled between tracks and every 1024 notes.
pub fn build_project_file(
    snapshot: &ExportSnapshot,
    cancelled: &dyn Fn() -> bool,
) -> Result<MidiFile, ExportError> {
    build_project_file_with(snapshot, ExportOptions::default(), cancelled)
}

/// [`build_project_file`] with explicit [`ExportOptions`].
pub fn build_project_file_with(
    snapshot: &ExportSnapshot,
    options: ExportOptions,
    cancelled: &dyn Fn() -> bool,
) -> Result<MidiFile, ExportError> {
    let valid_meter = (1..=255).contains(&snapshot.numerator)
        && (1..=128).contains(&snapshot.denominator)
        && snapshot.denominator.is_power_of_two();
    if !snapshot.bpm.is_finite() || !(4.0..=1000.0).contains(&snapshot.bpm) || !valid_meter {
        return Err(ExportError::InvalidTempoOrMeter);
    }
    let ppq = f64::from(EXPORT_PPQ);
    let mut file = MidiFile::new(Format::MultiTrack, Division::Ppq(EXPORT_PPQ));

    let mut conductor = Track::default();
    conductor.push(0, TrackEventKind::track_name("HyperION - Tempo & Meter"));
    conductor.push(
        0,
        TrackEventKind::tempo((60_000_000.0 / snapshot.bpm).round() as u32),
    );
    let numerator = snapshot.numerator as u8;
    conductor.push(
        0,
        if options.legacy_time_signature_bytes {
            TrackEventKind::time_signature_legacy(numerator, snapshot.denominator)
        } else {
            TrackEventKind::time_signature(numerator, snapshot.denominator)
        },
    );
    file.tracks.push(conductor);

    let mut count = 0usize;
    let mut track_index = 0usize;
    for source in &snapshot.tracks {
        if source.notes.is_empty() {
            continue;
        }
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        if track_index >= MAX_TRACKS {
            return Err(ExportError::TooManyTracks);
        }
        let mut track = Track::default();
        track.push(0, TrackEventKind::track_name(&source.name));
        track.push(0, TrackEventKind::port(track_index as u8));
        track_index += 1;

        // (tick, is_off, channel, key, velocity)
        let mut events: Vec<(u64, bool, u8, u8, u8)> = Vec::with_capacity(source.notes.len() * 2);
        for note in &source.notes {
            if count.is_multiple_of(1024) && cancelled() {
                return Err(ExportError::Cancelled);
            }
            count += 1;
            let end = note.beat + note.length;
            if count > MAX_NOTES
                || !note.beat.is_finite()
                || !note.length.is_finite()
                || note.beat < 0.0
                || note.length <= 0.0
                || end > MAX_BEAT
                || note.key > 127
                || !(1..=16).contains(&note.channel)
                || !(1..=127).contains(&note.velocity)
            {
                return Err(ExportError::InvalidData);
            }
            let tick = (note.beat * ppq).round() as u64;
            let off_tick = (tick + 1).max((end * ppq).round() as u64);
            events.push((tick, false, note.channel - 1, note.key, note.velocity));
            events.push((off_tick, true, note.channel - 1, note.key, 0));
        }
        // Stable: by tick, note-offs before note-ons at equal ticks.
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
        file.tracks.push(track);
    }
    if count == 0 {
        return Err(ExportError::NothingToExport);
    }
    Ok(file)
}

fn strip_eot(file: &MidiFile) -> MidiFile {
    let mut f = file.clone();
    for t in &mut f.tracks {
        // The writer splits gaps longer than one variable-length quantity with empty text
        // metas; they carry nothing, so they are not part of the comparison.
        t.events
            .retain(|e| !e.kind.is_end_of_track() && !e.kind.is_gap_filler());
    }
    f
}

fn staging_path(destination: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".part-{:x}-{:x}-{:x}",
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    destination.with_file_name(name)
}

/// Writes `file` next to `destination`, reads it back and compares every event, then commits:
/// replacing an existing file when `replace_existing`, otherwise failing if it exists. On any
/// failure the staging file is removed and existing files are untouched.
pub fn write_verified(
    file: &MidiFile,
    destination: &Path,
    replace_existing: bool,
) -> Result<(), ExportError> {
    let staging = staging_path(destination);
    let result = (|| {
        let bytes = file.try_write().map_err(|_| ExportError::WriteFailed)?;
        std::fs::write(&staging, &bytes).map_err(|_| ExportError::WriteFailed)?;
        let read = std::fs::read(&staging).map_err(|_| ExportError::WriteFailed)?;
        let verified = MidiFile::read(&read).map_err(|_| ExportError::WriteFailed)?;
        if strip_eot(&verified) != strip_eot(file) || verified.tracks.len() != file.tracks.len() {
            return Err(ExportError::WriteFailed);
        }
        if replace_existing {
            std::fs::rename(&staging, destination).map_err(|_| ExportError::WriteFailed)
        } else if destination.exists() {
            Err(ExportError::WriteFailed)
        } else {
            std::fs::rename(&staging, destination).map_err(|_| ExportError::WriteFailed)
        }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

/// Builds, writes, verifies and commits a project export.
pub fn write_project_file(
    snapshot: &ExportSnapshot,
    destination: &Path,
    cancelled: &dyn Fn() -> bool,
    replace_existing: bool,
) -> Result<(), ExportError> {
    let file = build_project_file(snapshot, cancelled)?;
    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    write_verified(&file, destination, replace_existing)
}

/// Reads the MPE/GM-agnostic text of a track name meta (`FF 03`) from raw event data.
pub fn track_name_of(track: &Track) -> Option<String> {
    track
        .events
        .iter()
        .rev()
        .find_map(|e| e.kind.as_text(meta::TRACK_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(beat: f64, length: f64, key: u8, vel: u8, ch: u8) -> Note {
        Note {
            beat,
            length,
            key,
            velocity: vel,
            channel: ch,
        }
    }

    fn snapshot(tracks: Vec<NoteTrack>) -> ExportSnapshot {
        ExportSnapshot {
            bpm: 120.0,
            numerator: 4,
            denominator: 4,
            tracks,
        }
    }

    fn lead() -> NoteTrack {
        NoteTrack {
            name: "Lead".into(),
            channel: 1,
            notes: vec![note(0.0, 1.0, 60, 100, 1), note(1.0, 0.5, 64, 90, 10)],
            program: None,
        }
    }

    #[test]
    fn a_note_beyond_one_vlq_of_ticks_exports_and_imports() {
        // 280,000 beats at 960 PPQ is past 0x0FFF_FFFF ticks: the writer splits the gap.
        for beat in [279_000.0, 280_000.0, MAX_BEAT - 1.0] {
            let track = NoteTrack {
                name: "Far".into(),
                channel: 1,
                notes: vec![note(0.0, 1.0, 60, 100, 1), note(beat, 1.0, 62, 100, 1)],
                program: None,
            };
            let file = build_project_file(&snapshot(vec![track]), &|| false).unwrap();
            let imported = import_bytes(&file.write(), "x").unwrap();
            assert_eq!(imported[0].notes.len(), 2, "beat {beat}");
            assert_eq!(imported[0].notes[1], note(beat, 1.0, 62, 100, 1));
            let dir = std::env::temp_dir().join(format!(
                "hyperion-midi-far-{}-{}",
                std::process::id(),
                beat as u64
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let dest = dir.join("far.mid");
            write_verified(&file, &dest, true).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn export_then_import_round_trips() {
        let file = build_project_file(&snapshot(vec![lead()]), &|| false).unwrap();
        let bytes = file.write();
        let imported = import_bytes(&bytes, "x").unwrap();
        assert_eq!(imported.len(), 2); // channel 1 and channel 10
        assert_eq!(imported[0].name, "Lead");
        assert_eq!(imported[0].channel, 1);
        assert_eq!(imported[0].notes[0], note(0.0, 1.0, 60, 100, 1));
        assert_eq!(imported[1].channel, 10);
        assert_eq!(imported[1].notes[0], note(1.0, 0.5, 64, 90, 10));
    }

    #[test]
    fn export_structure_matches_legacy() {
        let legacy = ExportOptions {
            legacy_time_signature_bytes: true,
        };
        let file =
            build_project_file_with(&snapshot(vec![lead(), lead()]), legacy, &|| false).unwrap();
        // The default writes the standard bytes; only the parity option keeps the old `01 60`.
        let standard = build_project_file(&snapshot(vec![lead()]), &|| false).unwrap();
        assert_eq!(
            standard.tracks[0].events[2].kind,
            TrackEventKind::Meta {
                kind: meta::TIME_SIGNATURE,
                data: vec![4, 2, 24, 8]
            }
        );
        assert_eq!(file.format, Format::MultiTrack);
        assert_eq!(file.division, Division::Ppq(960));
        assert_eq!(file.tracks.len(), 3);
        let c = &file.tracks[0].events;
        assert_eq!(
            c[0].kind.as_text(meta::TRACK_NAME).unwrap(),
            "HyperION - Tempo & Meter"
        );
        assert_eq!(c[1].kind.as_tempo(), Some(500_000));
        assert_eq!(
            c[2].kind,
            TrackEventKind::Meta {
                kind: meta::TIME_SIGNATURE,
                data: vec![4, 2, 1, 96]
            }
        );
        // Distinct port per source track.
        let port = |t: usize| match &file.tracks[t].events[1].kind {
            TrackEventKind::Meta { kind, data } if *kind == meta::PORT => data[0],
            other => panic!("{other:?}"),
        };
        assert_eq!((port(1), port(2)), (0, 1));
        // Note-offs sort before note-ons at equal ticks; off tick >= on tick + 1.
        let mut t = lead();
        t.notes = vec![note(0.0, 1.0, 60, 100, 1), note(1.0, 1.0, 60, 100, 1)];
        let f = build_project_file(&snapshot(vec![t]), &|| false).unwrap();
        let ev: Vec<(u64, u8)> = f.tracks[1].events[2..]
            .iter()
            .map(|e| match e.kind {
                TrackEventKind::Midi { status, .. } => (e.tick, status),
                _ => panic!(),
            })
            .collect();
        assert_eq!(ev, [(0, 0x90), (960, 0x80), (960, 0x90), (1920, 0x80)]);
    }

    #[test]
    fn export_limits_and_errors() {
        let mut s = snapshot(vec![lead()]);
        s.bpm = 3.0;
        assert_eq!(
            build_project_file(&s, &|| false).unwrap_err(),
            ExportError::InvalidTempoOrMeter
        );
        s.bpm = 120.0;
        s.denominator = 6;
        assert_eq!(
            build_project_file(&s, &|| false).unwrap_err(),
            ExportError::InvalidTempoOrMeter
        );
        s.denominator = 4;
        s.tracks[0].notes[0].velocity = 0;
        assert_eq!(
            build_project_file(&s, &|| false).unwrap_err(),
            ExportError::InvalidData
        );
        assert_eq!(
            build_project_file(&snapshot(vec![]), &|| false).unwrap_err(),
            ExportError::NothingToExport
        );
        let many: Vec<NoteTrack> = (0..129).map(|_| lead()).collect();
        assert_eq!(
            build_project_file(&snapshot(many), &|| false).unwrap_err(),
            ExportError::TooManyTracks
        );
        assert_eq!(
            build_project_file(&snapshot(vec![lead()]), &|| true).unwrap_err(),
            ExportError::Cancelled
        );
        assert_eq!(
            ExportError::NothingToExport.to_string(),
            "No arranged MIDI or pattern notes to export. Audio clips cannot be stored as MIDI."
        );
    }

    #[test]
    fn import_rules() {
        let mut f = MidiFile::new(Format::MultiTrack, Division::Ppq(480));
        let mut t = Track::default();
        let ev = |status, d1, d2| TrackEventKind::Midi {
            status,
            data1: d1,
            data2: d2,
        };
        t.push(0, ev(0xC0, 7, 0));
        t.push(0, ev(0x90, 60, 100));
        t.push(480, ev(0x90, 60, 0)); // velocity-0 note-on ends the note
        t.push(480, ev(0x90, 62, 80)); // starts at the same tick as the off
        t.push(960, ev(0x80, 62, 0));
        t.push(960, ev(0x91, 40, 50));
        t.push(1440, ev(0x81, 40, 0));
        f.tracks.push(t);
        let got = import_tracks(&f, "song").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "song T1");
        assert_eq!(got[0].program, Some(7));
        assert_eq!(got[0].notes.len(), 2);
        assert!((got[0].notes[1].beat - 1.0).abs() < 1e-12);
        assert_eq!(got[1].channel, 2);
        assert_eq!(got[1].program, None);
    }

    #[test]
    fn import_errors() {
        let ev = |status, d1, d2| TrackEventKind::Midi {
            status,
            data1: d1,
            data2: d2,
        };
        let mut smpte = MidiFile::new(
            Format::SingleTrack,
            Division::Smpte {
                fps: 25,
                ticks_per_frame: 40,
            },
        );
        smpte.tracks.push(Track::default());
        assert_eq!(
            import_tracks(&smpte, "x").unwrap_err(),
            ImportError::SmpteTiming
        );

        let mut f = MidiFile::new(Format::SingleTrack, Division::Ppq(480));
        let mut t = Track::default();
        t.push(0, ev(0x90, 60, 100));
        f.tracks.push(t);
        assert_eq!(
            import_tracks(&f, "x").unwrap_err(),
            ImportError::UnterminatedNote
        );

        f.tracks[0].push(480 * 1_000_001, ev(0x80, 60, 0));
        assert_eq!(
            import_tracks(&f, "x").unwrap_err(),
            ImportError::InvalidNoteTiming
        );

        let empty = MidiFile::new(Format::SingleTrack, Division::Ppq(480));
        assert_eq!(
            import_tracks(&empty, "x").unwrap_err(),
            ImportError::NoNotes
        );
        assert_eq!(
            import_bytes(b"junk", "x").unwrap_err(),
            ImportError::Unreadable
        );
        assert_eq!(
            ImportError::SmpteTiming.to_string(),
            "This file uses SMPTE timing. Convert it to musical PPQ MIDI before importing."
        );
    }

    #[test]
    fn overlapping_same_pitch_notes_get_synthesised_off() {
        let ev = |status, d1, d2| TrackEventKind::Midi {
            status,
            data1: d1,
            data2: d2,
        };
        let mut f = MidiFile::new(Format::SingleTrack, Division::Ppq(480));
        let mut t = Track::default();
        t.push(0, ev(0x90, 60, 100));
        t.push(480, ev(0x90, 60, 100));
        t.push(960, ev(0x80, 60, 0));
        f.tracks.push(t);
        let got = import_tracks(&f, "x").unwrap();
        assert_eq!(got[0].notes.len(), 2);
        assert!((got[0].notes[0].length - 1.0).abs() < 1e-12);
        assert!((got[0].notes[1].length - 1.0).abs() < 1e-12);
    }

    #[test]
    fn verified_write_commits_atomically() {
        let dir = std::env::temp_dir().join(format!("hyperion-midi-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("out.mid");
        let s = snapshot(vec![lead()]);
        write_project_file(&s, &dest, &|| false, false).unwrap();
        let first = std::fs::read(&dest).unwrap();
        assert!(import_bytes(&first, "out").is_ok());
        // Create-new must not clobber.
        assert_eq!(
            write_project_file(&s, &dest, &|| false, false).unwrap_err(),
            ExportError::WriteFailed
        );
        write_project_file(&s, &dest, &|| false, true).unwrap();
        // No staging files left behind.
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".part-")
            })
            .count();
        assert_eq!(leftovers, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hyperion-midi-{tag}-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn song_at_94_in_7_8() -> ExportSnapshot {
        ExportSnapshot {
            bpm: 94.0,
            numerator: 7,
            denominator: 8,
            tracks: vec![
                NoteTrack {
                    name: "Melody / verse".into(),
                    channel: 2,
                    notes: vec![note(12.0, 0.5, 60, 90, 2), note(14.0, 2.0, 67, 80, 2)],
                    program: None,
                },
                NoteTrack {
                    name: "Drum pattern".into(),
                    channel: 10,
                    notes: vec![
                        note(20.5, 0.25, 36, 100, 10),
                        note(21.5, 0.25, 38, 75, 10),
                        note(22.5, 0.25, 36, 100, 10),
                    ],
                    program: None,
                },
            ],
        }
    }

    #[test]
    fn a_94_bpm_project_keeps_its_beat_positions_after_a_round_trip() {
        let dir = scratch_dir("tempo");
        let dest = dir.join("song.mid");
        let song = song_at_94_in_7_8();
        write_project_file(&song, &dest, &|| false, false).unwrap();
        let read = import_bytes(&std::fs::read(&dest).unwrap(), "song").unwrap();
        assert_eq!(read.len(), 2);
        // Positions are musical beats: the tempo does not stretch them.
        for (got, sent) in read.iter().zip(&song.tracks) {
            assert_eq!(got.notes, sent.notes);
        }
        assert!((read[1].notes[0].beat - 20.5).abs() < 1e-9);
        let file = build_project_file(&song, &|| false).unwrap();
        let on_ticks: Vec<u64> = file.tracks[2]
            .events
            .iter()
            .filter(
                |e| matches!(e.kind, TrackEventKind::Midi { status, .. } if status & 0xF0 == 0x90),
            )
            .map(|e| e.tick)
            .collect();
        assert_eq!(on_ticks, [19_680, 20_640, 21_600]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_conductor_keeps_94_bpm_and_seven_eight_at_960_ppq() {
        let dir = scratch_dir("conductor");
        let dest = dir.join("song.mid");
        write_project_file(&song_at_94_in_7_8(), &dest, &|| false, false).unwrap();
        let file = MidiFile::read(&std::fs::read(&dest).unwrap()).unwrap();
        assert_eq!(file.division, Division::Ppq(960));
        let conductor = &file.tracks[0].events;
        let tempo = conductor.iter().find_map(|e| e.kind.as_tempo()).unwrap();
        // 60 000 000 / 94 = 638 297.87 microseconds per quarter.
        assert_eq!(tempo, 638_298);
        assert!((f64::from(tempo) / 1.0e6 - 60.0 / 94.0).abs() < 1.0e-6);
        assert_eq!(
            conductor.iter().find_map(|e| e.kind.as_time_signature()),
            Some((7, 8))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_export_leaves_the_existing_file_byte_for_byte() {
        let dir = scratch_dir("retain");
        let dest = dir.join("song.mid");
        let song = song_at_94_in_7_8();
        write_project_file(&song, &dest, &|| false, false).unwrap();
        let before = std::fs::read(&dest).unwrap();
        let retained = || std::fs::read(&dest).unwrap() == before;

        // A NaN note length is refused.
        let mut invalid = song.clone();
        invalid.tracks[0].notes[0].length = f64::NAN;
        assert_eq!(
            write_project_file(&invalid, &dest, &|| false, true).unwrap_err(),
            ExportError::InvalidData
        );
        assert!(retained());

        // A cancelled export fails.
        assert_eq!(
            write_project_file(&song, &dest, &|| true, true).unwrap_err(),
            ExportError::Cancelled
        );
        assert!(retained());

        // An empty or audio-only arrangement has nothing to write.
        let empty = snapshot(vec![]);
        let audio_only = snapshot(vec![NoteTrack {
            name: "Audio".into(),
            channel: 1,
            notes: vec![],
            program: None,
        }]);
        for nothing in [&empty, &audio_only] {
            assert_eq!(
                write_project_file(nothing, &dest, &|| false, true).unwrap_err(),
                ExportError::NothingToExport
            );
            assert!(retained());
        }
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["song.mid"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overlapping_and_retriggered_same_pitch_notes_export_without_extra_note_offs() {
        let mut song = song_at_94_in_7_8();
        song.tracks[0].notes = vec![
            note(0.0, 4.0, 60, 100, 2),
            note(1.0, 1.0, 60, 80, 2),
            note(4.0, 0.001, 60, 75, 2),
        ];
        let file = build_project_file(&song, &|| false).unwrap();
        let events: Vec<(u64, u8, u8)> = file.tracks[1]
            .events
            .iter()
            .filter_map(|e| match e.kind {
                TrackEventKind::Midi { status, data2, .. } => Some((e.tick, status, data2)),
                _ => None,
            })
            .collect();
        // One on and one off per note: nothing ends the held note when the second one starts,
        // and the 0.001-beat retrigger at beat 4 still gets a one-tick note.
        assert_eq!(
            events,
            [
                (0, 0x91, 100),
                (960, 0x91, 80),
                (1920, 0x81, 0),
                (3840, 0x81, 0),
                (3840, 0x91, 75),
                (3841, 0x81, 0),
            ]
        );
        let dir = scratch_dir("overlap");
        write_project_file(&song, &dir.join("overlap.mid"), &|| false, false).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
