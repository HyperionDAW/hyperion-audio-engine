//! Project MIDI export helpers beyond the single file:
//! flattening an arrangement clip into the exported track ([`append_clip`]) and the optional
//! bundle of self-contained files per track/channel and per pattern ([`plan_bundle`]).
//!
//! The bundle plan is deterministic and does no I/O: the caller creates the folders, applies its
//! overwrite policy and writes each entry with [`crate::interchange::build_project_file`] +
//! [`crate::interchange::write_verified`].

#![allow(
    clippy::cast_possible_truncation,
    reason = "repeat counts are bounded by MAX_BEAT / period"
)]

use core::fmt;
use std::path::{Path, PathBuf};

use hyperion_compat::text::legal_file_name_1x;

use crate::interchange::{ExportSnapshot, MAX_BEAT, MAX_NOTES, Note, NoteTrack};

/// Clip flattening failures; `Display` is the legacy text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClipError {
    /// Start, length, offset or loop period out of range.
    InvalidTiming,
    /// A source note is out of range.
    InvalidNote,
    /// The export would exceed [`MAX_NOTES`].
    TooManyNotes,
}

impl fmt::Display for ClipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidTiming => "Invalid arrangement clip timing.",
            Self::InvalidNote => "Invalid MIDI note in the project.",
            Self::TooManyNotes => "Project MIDI exceeds 500,000 notes.",
        })
    }
}

impl std::error::Error for ClipError {}

/// A source note for [`append_clip`]. Velocity 0 notes are skipped (unlike [`Note`], which
/// requires 1..=127).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipNote {
    /// Start in source beats (may be negative for ordinary clips).
    pub beat: f64,
    /// Length in beats.
    pub length: f64,
    /// Key 0..=127.
    pub key: u8,
    /// Velocity 0..=127.
    pub velocity: u8,
    /// MIDI channel 1..=16.
    pub channel: u8,
}

/// Appends one arrangement clip to `track`: the clip starts at song beat `start`, lasts `length`
/// beats and plays its source from `offset`. `period > 0` is a looping pattern source of that
/// many beats (notes are trimmed at the period and repeated); `0` plays the source once. Notes are
/// cut to the clip window. `note_count` is the running total across the export.
///
/// # Errors
/// [`ClipError`] for bad timing or notes, or more than [`MAX_NOTES`] notes.
#[allow(
    clippy::too_many_arguments,
    reason = "the legacy clip window parameters"
)]
pub fn append_clip(
    track: &mut NoteTrack,
    source: &[ClipNote],
    start: f64,
    length: f64,
    period: f64,
    offset: f64,
    note_count: &mut usize,
) -> Result<(), ClipError> {
    let finite =
        start.is_finite() && length.is_finite() && offset.is_finite() && period.is_finite();
    if !finite
        || start < 0.0
        || length <= 0.0
        || start + length > MAX_BEAT
        || !(0.0..=MAX_BEAT).contains(&offset)
        || period < 0.0
        || (period > 0.0 && period < 1.0 / 960.0)
    {
        return Err(ClipError::InvalidTiming);
    }
    for note in source {
        if !note.beat.is_finite()
            || !note.length.is_finite()
            || note.length <= 0.0
            || note.beat.abs() > MAX_BEAT
            || note.length > MAX_BEAT
            || !(1..=16).contains(&note.channel)
            || note.key > 127
            || note.velocity > 127
        {
            return Err(ClipError::InvalidNote);
        }
        if note.velocity == 0 {
            continue;
        }
        let source_end = if period > 0.0 {
            period.min(note.beat + note.length)
        } else {
            note.beat + note.length
        };
        if source_end <= note.beat || (period > 0.0 && note.beat < 0.0) {
            continue;
        }
        let (first, last) = if period > 0.0 {
            (
                (((offset - source_end) / period).floor() as i64 + 1).max(0),
                ((offset + length - note.beat) / period).ceil() as i64,
            )
        } else {
            (0, 1)
        };
        for repeat in first..last {
            let shift = repeat as f64 * period - offset;
            let a = (note.beat + shift).max(0.0);
            let b = length.min(source_end + shift);
            if b <= a {
                continue;
            }
            if *note_count >= MAX_NOTES {
                return Err(ClipError::TooManyNotes);
            }
            track.notes.push(Note {
                beat: start + a,
                length: b - a,
                key: note.key,
                velocity: note.velocity,
                channel: note.channel,
            });
            *note_count += 1;
        }
    }
    Ok(())
}

/// A pattern frozen for the bundle export (unarranged patterns stay out of the song file).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PatternSnapshot {
    /// Pattern slot, 0-based (file names count from 1).
    pub slot: usize,
    /// Pattern name.
    pub name: String,
    /// One track per step lane.
    pub lanes: Vec<NoteTrack>,
}

/// One file of the bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct BundleFile {
    /// Where to write it.
    pub output: PathBuf,
    /// What to write (same tempo and meter as the project).
    pub snapshot: ExportSnapshot,
}

/// `"NN - <name>"`: the index zero-padded to two digits, then the trimmed name through the 1.x
/// file-name rule ([`legal_file_name_1x`]: 1.x named bundle files this way, so a project
/// re-exported from 1.x gets the same file names), control characters (tab, newline, NUL, ...;
/// Windows refuses 0x00-0x1F) turned into spaces, trimmed and cut to 72 characters, without
/// trailing dots or spaces (Windows drops them, so a folder `01 - Verse.` would not keep its
/// planned name); `fallback` when nothing is left.
pub fn bundle_name(index: usize, name: &str, fallback: &str) -> String {
    let cleaned: String = legal_file_name_1x(name.trim())
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cut: String = cleaned.trim().chars().take(72).collect();
    let safe = cut
        .trim()
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let safe = if safe.is_empty() { fallback } else { safe };
    format!("{index:02} - {safe}")
}

fn subset(source: &ExportSnapshot, tracks: Vec<NoteTrack>) -> ExportSnapshot {
    ExportSnapshot {
        bpm: source.bpm,
        numerator: source.numerator,
        denominator: source.denominator,
        tracks,
    }
}

/// Plans the bundle under `root`. With `separate_tracks`, `Tracks/NN - <track>.mid` per
/// non-empty track, split per channel (`... - Ch NN.mid`) when it uses more than one. With
/// `separate_patterns`, per pattern with lanes: `Patterns/NN - <pattern>/NN - <pattern> - All
/// Lanes.mid` (one track per lane) and `.../Steps/NN - <lane>.mid` per non-empty lane.
pub fn plan_bundle(
    source: &ExportSnapshot,
    patterns: &[PatternSnapshot],
    root: &Path,
    separate_tracks: bool,
    separate_patterns: bool,
) -> Vec<BundleFile> {
    let mut files = Vec::new();
    if separate_tracks {
        let folder = root.join("Tracks");
        for (i, track) in source.tracks.iter().enumerate() {
            if track.notes.is_empty() {
                continue;
            }
            let mut channels: [Vec<Note>; 17] = Default::default();
            for note in &track.notes {
                if (1..=16).contains(&note.channel) {
                    channels[usize::from(note.channel)].push(*note);
                }
            }
            let name = bundle_name(i + 1, &track.name, "Track");
            let used = channels.iter().filter(|c| !c.is_empty()).count();
            for (channel, notes) in channels.into_iter().enumerate().skip(1) {
                if notes.is_empty() {
                    continue;
                }
                let suffix = if used > 1 {
                    format!(" - Ch {channel:02}")
                } else {
                    String::new()
                };
                files.push(BundleFile {
                    output: folder.join(format!("{name}{suffix}.mid")),
                    snapshot: subset(
                        source,
                        vec![NoteTrack {
                            name: format!("{}{suffix}", track.name),
                            channel: channel as u8,
                            notes,
                            program: None,
                        }],
                    ),
                });
            }
        }
    }
    if separate_patterns {
        let folder = root.join("Patterns");
        for pattern in patterns {
            if pattern.lanes.is_empty() {
                continue;
            }
            let name = bundle_name(pattern.slot + 1, &pattern.name, "Pattern");
            let pattern_folder = folder.join(&name);
            files.push(BundleFile {
                output: pattern_folder.join(format!("{name} - All Lanes.mid")),
                snapshot: subset(source, pattern.lanes.clone()),
            });
            for (i, lane) in pattern.lanes.iter().enumerate() {
                if lane.notes.is_empty() {
                    continue;
                }
                files.push(BundleFile {
                    output: pattern_folder
                        .join("Steps")
                        .join(format!("{}.mid", bundle_name(i + 1, &lane.name, "Lane"))),
                    snapshot: subset(source, vec![lane.clone()]),
                });
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cn(beat: f64, length: f64, velocity: u8) -> ClipNote {
        ClipNote {
            beat,
            length,
            key: 60,
            velocity,
            channel: 1,
        }
    }

    fn spans(track: &NoteTrack) -> Vec<(f64, f64)> {
        track.notes.iter().map(|n| (n.beat, n.length)).collect()
    }

    #[test]
    fn ordinary_clip_plays_once_cut_to_the_window() {
        let mut track = NoteTrack::default();
        let mut count = 0;
        let source = [cn(-1.0, 2.0, 100), cn(1.0, 1.0, 0), cn(3.0, 4.0, 90)];
        append_clip(&mut track, &source, 8.0, 4.0, 0.0, 0.0, &mut count).unwrap();
        assert_eq!(spans(&track), vec![(8.0, 1.0), (11.0, 1.0)]);
        assert_eq!(count, 2);
    }

    #[test]
    fn looping_clip_repeats_the_trimmed_source_from_the_offset() {
        let mut track = NoteTrack::default();
        let mut count = 0;
        // Period 2: note 1.5..2.5 trimmed to 1.5..2.0. Offset 1, window 4 beats at song 10.
        let source = [cn(0.0, 0.5, 100), cn(1.5, 1.0, 100)];
        append_clip(&mut track, &source, 10.0, 4.0, 2.0, 1.0, &mut count).unwrap();
        let mut got = spans(&track);
        got.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(
            got,
            vec![(10.5, 0.5), (11.0, 0.5), (12.5, 0.5), (13.0, 0.5)]
        );
    }

    #[test]
    fn clip_errors_use_legacy_texts() {
        let mut track = NoteTrack::default();
        let mut count = 0;
        let e = append_clip(&mut track, &[], 0.0, 1.0, 0.0005, 0.0, &mut count).unwrap_err();
        assert_eq!(e.to_string(), "Invalid arrangement clip timing.");
        let bad = [ClipNote {
            channel: 0,
            ..cn(0.0, 1.0, 1)
        }];
        let e = append_clip(&mut track, &bad, 0.0, 1.0, 0.0, 0.0, &mut count).unwrap_err();
        assert_eq!(e, ClipError::InvalidNote);
        let mut count = MAX_NOTES;
        let e = append_clip(
            &mut track,
            &[cn(0.0, 1.0, 1)],
            0.0,
            1.0,
            0.0,
            0.0,
            &mut count,
        )
        .unwrap_err();
        assert_eq!(e.to_string(), "Project MIDI exceeds 500,000 notes.");
    }

    #[test]
    fn bundle_names_and_plan() {
        assert_eq!(bundle_name(3, "  Lead: A/B?  ", "Track"), "03 - Lead AB");
        assert_eq!(bundle_name(12, " .. ", "Lane"), "12 - Lane");
        assert_eq!(bundle_name(1, &"x".repeat(100), "T").len(), 5 + 72);
    }

    /// 1.x built bundle names as `index padded to 2 + " - " + rule(trimmed name), cut to 72,
    /// trimmed`; a 1.x project re-exported here must give the same file names. Names are 1.x
    /// Duck Designer program names, used as track names.
    #[test]
    fn bundle_names_match_the_1x_names() {
        assert_eq!(
            bundle_name(1, "Hat Bounce 1/16", "Track"),
            "01 - Hat Bounce 116"
        );
        assert_eq!(
            bundle_name(9, " Gate Chop 1/16 ", "Track"),
            "09 - Gate Chop 116"
        );
        assert_eq!(
            bundle_name(10, "Kick #1, Snare @2; Hat ^3", "Lane"),
            "10 - Kick 1 Snare 2 Hat 3"
        );
        // The rule is the shared one: nothing it keeps is dropped here, nothing it drops stays.
        let all: String = (' '..='~').collect();
        assert_eq!(
            bundle_name(2, &all, "T"),
            format!(
                "02 - {}",
                legal_file_name_1x(all.trim())
                    .chars()
                    .take(72)
                    .collect::<String>()
            )
        );
    }

    #[test]
    fn bundle_names_are_legal_windows_file_names() {
        // Control characters (from an imported track name) become spaces.
        assert_eq!(bundle_name(3, "Tab\there", "Track"), "03 - Tab here");
        assert_eq!(bundle_name(4, "a\nb\r\nc\0d", "Track"), "04 - a b  c d");
        assert_eq!(bundle_name(5, "\0\t\n", "Track"), "05 - Track");
        assert_eq!(bundle_name(6, "\u{7f}x\u{85}", "Track"), "06 - x");
        // Windows drops trailing dots and spaces, so they never end a name.
        assert_eq!(bundle_name(1, "Verse.", "Pattern"), "01 - Verse");
        assert_eq!(bundle_name(1, "Verse . . ", "Pattern"), "01 - Verse");
        assert_eq!(bundle_name(2, "...", "Pattern"), "02 - Pattern");
        assert_eq!(bundle_name(2, "v1.2 mix", "Pattern"), "02 - v1.2 mix");
        // Cut first, then trimmed: a dot landing at character 72 goes too.
        let long = format!("{}.{}", "x".repeat(71), "y".repeat(10));
        assert_eq!(
            bundle_name(7, &long, "T"),
            format!("07 - {}", "x".repeat(71))
        );

        let hostile = ["\0", "\t", "\n", "a.", "b ", "c\u{1f}", " .\t", "Ünïcødé…"];
        for (i, name) in hostile.iter().enumerate() {
            let out = bundle_name(i, name, "Fallback");
            assert!(!out.chars().any(char::is_control), "{out:?}");
            assert!(!out.ends_with('.') && !out.ends_with(' '), "{out:?}");
            assert!(
                !out.chars()
                    .any(hyperion_compat::text::dropped_from_1x_file_name),
                "{out:?}"
            );
        }
    }

    #[test]
    fn bundle_plan() {
        let note = |channel| Note {
            beat: 0.0,
            length: 1.0,
            key: 60,
            velocity: 100,
            channel,
        };
        let track = |name: &str, notes| NoteTrack {
            name: name.into(),
            channel: 1,
            notes,
            program: None,
        };
        let snapshot = ExportSnapshot {
            bpm: 120.0,
            numerator: 4,
            denominator: 4,
            tracks: vec![
                track("Keys", vec![note(1), note(2)]),
                track("Empty", vec![]),
                track("Bass", vec![note(3)]),
            ],
        };
        let patterns = [
            PatternSnapshot {
                slot: 0,
                name: "Beat".into(),
                lanes: vec![track("Kick", vec![note(10)]), track("Snare", vec![])],
            },
            PatternSnapshot {
                slot: 1,
                name: String::new(),
                lanes: vec![],
            },
        ];
        let root = Path::new("out");
        let plan = plan_bundle(&snapshot, &patterns, root, true, true);
        let paths: Vec<PathBuf> = plan.iter().map(|f| f.output.clone()).collect();
        assert_eq!(
            paths,
            vec![
                root.join("Tracks").join("01 - Keys - Ch 01.mid"),
                root.join("Tracks").join("01 - Keys - Ch 02.mid"),
                root.join("Tracks").join("03 - Bass.mid"),
                root.join("Patterns")
                    .join("01 - Beat")
                    .join("01 - Beat - All Lanes.mid"),
                root.join("Patterns")
                    .join("01 - Beat")
                    .join("Steps")
                    .join("01 - Kick.mid"),
            ]
        );
        assert_eq!(plan[1].snapshot.tracks[0].name, "Keys - Ch 02");
        assert_eq!(plan[1].snapshot.tracks[0].channel, 2);
        assert_eq!(plan[3].snapshot.tracks.len(), 2);
        assert!(plan_bundle(&snapshot, &patterns, root, false, false).is_empty());
    }
}
