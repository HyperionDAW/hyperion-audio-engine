#![allow(
    clippy::cast_possible_truncation,
    reason = "test fixtures convert small, known-range values"
)]

use hyperion_core::event::scale;
use hyperion_core::{EventBody, EventBuffer, TimeSignature};

use super::*;
use crate::tempo::{TempoMap, TempoPoint, TempoShape};

const SR: f64 = 48_000.0;
/// Samples per beat at 120 bpm / 48 kHz.
const SPB: i64 = 24_000;

fn map120() -> TempoMap {
    TempoMap::constant(SR, 120.0, TimeSignature::COMMON)
}

fn ramp_map() -> TempoMap {
    TempoMap::build(
        SR,
        120.0,
        TimeSignature::COMMON,
        &[
            TempoPoint {
                beat: 0.0,
                bpm: 120.0,
                shape: TempoShape::Ramp,
            },
            TempoPoint {
                beat: 12.0,
                bpm: 70.0,
                shape: TempoShape::Step,
            },
            TempoPoint {
                beat: 20.0,
                bpm: 133.0,
                shape: TempoShape::Step,
            },
        ],
        &[],
    )
}

fn note(start: f64, length: f64, key: u8) -> MidiNoteDesc {
    MidiNoteDesc {
        start_beats: start,
        length_beats: length,
        key,
        ..MidiNoteDesc::default()
    }
}

fn note_ch(start: f64, length: f64, key: u8, channel: u8) -> MidiNoteDesc {
    MidiNoteDesc {
        channel,
        ..note(start, length, key)
    }
}

fn clip(id: u64, start: f64, length: f64, notes: Vec<MidiNoteDesc>) -> MidiClipDesc {
    MidiClipDesc {
        id,
        start_beats: start,
        length_beats: length,
        notes,
        ..MidiClipDesc::default()
    }
}

/// Simplified event for comparisons (velocity as 0..=127 integer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Ev {
    On { ch: u8, key: u8, vel: u8 },
    Off { ch: u8, key: u8 },
    Cc { ch: u8, num: u8, value: u8 },
    Pc { ch: u8, program: u8 },
}

fn classify(body: &EventBody) -> Ev {
    match *body {
        EventBody::NoteOn {
            channel,
            key,
            velocity,
            note_id,
            ..
        } => {
            assert_eq!(note_id, -1);
            Ev::On {
                ch: channel,
                key,
                vel: (velocity * 127.0).round() as u8,
            }
        }
        EventBody::NoteOff {
            channel,
            key,
            note_id,
            ..
        } => {
            assert_eq!(note_id, -1);
            Ev::Off { ch: channel, key }
        }
        EventBody::ControlChange {
            channel,
            controller,
            value,
        } => Ev::Cc {
            ch: channel,
            num: controller,
            value: scale::down7(value),
        },
        EventBody::ProgramChange {
            channel,
            program,
            bank: None,
        } => Ev::Pc {
            ch: channel,
            program,
        },
        ref other => panic!("unexpected event {other:?}"),
    }
}

/// Renders one segment and returns `(timeline sample, event)` pairs.
fn segment(
    player: &mut MidiClipPlayer,
    clips: &CompiledMidiClips,
    start: i64,
    frames: u32,
    frame_offset: u32,
    discontinuity: bool,
    out: &mut EventBuffer,
) -> Vec<(i64, Ev)> {
    out.clear();
    player.render(clips, start, frames, frame_offset, discontinuity, out);
    assert!(out.is_sorted_by_frame());
    out.as_slice()
        .iter()
        .map(|e| {
            assert!(e.frame >= frame_offset && e.frame < frame_offset + frames);
            (start + i64::from(e.frame - frame_offset), classify(&e.body))
        })
        .collect()
}

/// Renders `[start, end)` continuously in blocks from `sizes` (first block is a discontinuity).
fn render_range(
    player: &mut MidiClipPlayer,
    clips: &CompiledMidiClips,
    start: i64,
    end: i64,
    mut sizes: impl FnMut() -> u32,
    capacity: usize,
) -> Vec<(i64, Ev)> {
    let mut out = EventBuffer::with_capacity(capacity);
    let mut events = Vec::new();
    let mut pos = start;
    let mut first = true;
    while pos < end {
        let n = u32::try_from((end - pos).min(i64::from(sizes().max(1)))).unwrap();
        events.extend(segment(player, clips, pos, n, 0, first, &mut out));
        first = false;
        pos += i64::from(n);
    }
    events
}

/// Continues `[start, end)` in blocks of `block` without any discontinuity flag.
fn continue_range(
    player: &mut MidiClipPlayer,
    clips: &CompiledMidiClips,
    start: i64,
    end: i64,
    block: u32,
) -> Vec<(i64, Ev)> {
    let mut out = EventBuffer::with_capacity(4096);
    let mut events = Vec::new();
    let mut pos = start;
    while pos < end {
        let n = u32::try_from((end - pos).min(i64::from(block))).unwrap();
        events.extend(segment(player, clips, pos, n, 0, false, &mut out));
        pos += i64::from(n);
    }
    events
}

fn without_controls(events: &[(i64, Ev)]) -> Vec<(i64, Ev)> {
    events
        .iter()
        .copied()
        .filter(|(_, e)| !matches!(e, Ev::Cc { .. }))
        .collect()
}

/// Deterministic xorshift for test data.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Instrument model: counts held notes per (channel, key) from the event stream.
struct Synth {
    held: Vec<u32>,
    strict_cc: bool,
}

impl Synth {
    fn new(strict_cc: bool) -> Self {
        Self {
            held: vec![0; 16 * 128],
            strict_cc,
        }
    }

    fn feed(&mut self, ev: Ev) {
        match ev {
            Ev::On { ch, key, vel } => {
                assert!(vel > 0, "note-on with velocity 0");
                self.held[usize::from(ch) * 128 + usize::from(key)] += 1;
            }
            Ev::Off { ch, key } => {
                let slot = &mut self.held[usize::from(ch) * 128 + usize::from(key)];
                assert!(*slot > 0, "note-off without note-on: ch {ch} key {key}");
                *slot -= 1;
            }
            Ev::Cc { ch, num: 123, .. } if self.strict_cc => {
                let held: u32 = self.held[usize::from(ch) * 128..][..128].iter().sum();
                assert_eq!(held, 0, "CC 123 while explicit notes are still held");
            }
            Ev::Cc { .. } | Ev::Pc { .. } => {}
        }
    }

    fn total(&self) -> u32 {
        self.held.iter().sum()
    }
}

#[test]
fn chase_query_matches_brute_force() {
    let map = ramp_map();
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let compiled = compile(&map, &random_clips(&mut rng, 12, 120));
    let end = map.beats_to_samples(28.0);
    for _ in 0..500 {
        let t = rng.below(end as u64) as i64 - 1000;
        let mut found = Vec::new();
        compiled.for_each_sounding(compiled.first_note_at_or_after(t), t, &mut |n| {
            found.push(*n);
        });
        let expected: Vec<ScheduledNote> = compiled
            .notes()
            .iter()
            .filter(|n| n.start < t && n.end > t)
            .copied()
            .collect();
        assert_eq!(found, expected, "sample {t}");
    }
    let empty = compile(&map, &[]);
    let mut count = 0;
    empty.for_each_sounding(0, 0, &mut |_| count += 1);
    assert_eq!(count, 0);
}

#[test]
fn note_positions_follow_the_tempo_map_with_ramps() {
    let map = ramp_map();
    let clip_start = 2.5;
    let notes: Vec<MidiNoteDesc> = (0..40)
        .map(|i| {
            note(
                f64::from(i) * 0.37 - 0.2,
                0.9 + f64::from(i % 5) * 0.31,
                40 + i as u8,
            )
        })
        .collect();
    let clips = [clip(1, clip_start, 14.0, notes.clone())];
    let compiled = compile(&map, &clips);
    assert!(map.has_tempo_changes());

    let clip_start_sample = map.beats_to_samples(clip_start);
    let clip_end_sample = map.beats_to_samples(clip_start + 14.0);
    let mut expected: Vec<ScheduledNote> = notes
        .iter()
        .filter_map(|n| {
            let s = clip_start + n.start_beats;
            let start = map.beats_to_samples(s).max(clip_start_sample);
            let end = map
                .beats_to_samples(s + n.length_beats)
                .min(clip_end_sample);
            (end > start).then_some(ScheduledNote {
                start,
                end,
                channel: 0,
                key: n.key,
                velocity: 100.0 / 127.0,
            })
        })
        .collect();
    expected.sort_by_key(|n| n.start);
    assert_eq!(compiled.notes(), expected.as_slice());
    assert!(compiled.len() > 30);
    // The ramp really moves notes off the constant-tempo grid.
    let constant = compile(&map120(), &clips);
    assert_ne!(compiled.notes(), constant.notes());
}

#[test]
fn notes_are_clipped_and_culled_at_clip_bounds_in_samples() {
    let map = map120();
    let clips = [clip(
        1,
        4.0,
        2.0,
        vec![
            note(-1.0, 2.0, 60), // starts before the clip: starts at the clip start
            note(1.5, 2.0, 61),  // ends after the clip: ends at the clip end
            note(-2.0, 1.0, 62), // entirely before the clip
            note(2.0, 1.0, 63),  // starts at the clip end
            note(0.5, 0.0, 64),  // zero length
            note(1.0, 0.5, 65),  // inside
        ],
    )];
    let compiled = compile(&map, &clips);
    let spans: Vec<(i64, i64, u8)> = compiled
        .notes()
        .iter()
        .map(|n| (n.start, n.end, n.key))
        .collect();
    assert_eq!(
        spans,
        [
            (4 * SPB, 5 * SPB, 60),
            (5 * SPB, 5 * SPB + SPB / 2, 65),
            (5 * SPB + SPB / 2, 6 * SPB, 61),
        ]
    );
    assert_eq!(compiled.stats().culled, 3);
    assert_eq!(compiled.stats().scheduled, 3);

    // Rendering never leaks events outside the clip.
    let mut player = MidiClipPlayer::new();
    let events = without_controls(&render_range(
        &mut player,
        &compiled,
        0,
        8 * SPB,
        || 1000,
        256,
    ));
    assert!(events.iter().all(|(t, _)| (4 * SPB..=6 * SPB).contains(t)));
    assert_eq!(events.len(), 6);
}

#[test]
fn release_rounding_onto_a_block_start_is_not_lost() {
    // End at 999.6 samples rounds to sample 1000: the first sample of the second block.
    let map = map120();
    let length = 999.6 / SPB as f64;
    let compiled = compile(&map, &[clip(1, 0.0, 4.0, vec![note(0.0, length, 60)])]);
    assert_eq!(compiled.notes()[0].end, 1000);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(64);
    let first = without_controls(&segment(&mut player, &compiled, 0, 1000, 0, true, &mut out));
    assert_eq!(
        first,
        [(
            0,
            Ev::On {
                ch: 0,
                key: 60,
                vel: 100
            }
        )]
    );
    let second = segment(&mut player, &compiled, 1000, 1000, 0, false, &mut out);
    assert_eq!(second, [(1000, Ev::Off { ch: 0, key: 60 })]);
    assert_eq!(player.active_notes(), 0);
}

#[test]
fn releases_precede_onsets_at_the_same_sample() {
    let map = map120();
    // Clip order deliberately unsorted; within clip 3 the later note is listed first.
    let clips = [
        clip(2, 1.0, 1.0, vec![note(0.0, 1.0, 60)]),
        clip(1, 0.0, 1.0, vec![note(0.0, 1.0, 60)]),
        clip(3, 0.0, 4.0, vec![note(2.0, 1.0, 62), note(1.0, 1.0, 62)]),
    ];
    let compiled = compile(&map, &clips);
    let expected = vec![
        (
            0,
            Ev::On {
                ch: 0,
                key: 60,
                vel: 100,
            },
        ),
        (SPB, Ev::Off { ch: 0, key: 60 }),
        (
            SPB,
            Ev::On {
                ch: 0,
                key: 60,
                vel: 100,
            },
        ),
        (
            SPB,
            Ev::On {
                ch: 0,
                key: 62,
                vel: 100,
            },
        ),
        (2 * SPB, Ev::Off { ch: 0, key: 60 }),
        (2 * SPB, Ev::Off { ch: 0, key: 62 }),
        (
            2 * SPB,
            Ev::On {
                ch: 0,
                key: 62,
                vel: 100,
            },
        ),
        (3 * SPB, Ev::Off { ch: 0, key: 62 }),
    ];
    for block in [1_u32, 1000, 24_000, 100_000] {
        let mut player = MidiClipPlayer::new();
        let events = render_range(&mut player, &compiled, 0, 4 * SPB, || block, 256);
        assert_eq!(without_controls(&events), expected, "block {block}");
        assert_eq!(player.active_notes(), 0);
    }
}

#[test]
fn scrubbing_starts_no_notes_and_its_end_chases_them() {
    // A ruler drag strikes nothing, releases still go out,
    // and letting go chases the notes under the playhead.
    let map = map120();
    let clips = [clip(
        1,
        0.0,
        8.0,
        vec![note(0.0, 4.0, 60), note(1.0, 1.0, 62)],
    )];
    let compiled = compile(&map, &clips);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(256);
    render_range(&mut player, &compiled, 0, 512, || 512, 256);
    assert!(player.is_sounding(0, 60));

    player.set_scrubbing(true);
    // A drag locates into beat 1.5: the sounding note is released, nothing is struck.
    let events = segment(&mut player, &compiled, 36_000, 512, 0, true, &mut out);
    assert_eq!(events, [(36_000, Ev::Off { ch: 0, key: 60 })]);
    // Moving on over a note start strikes nothing either.
    let events = segment(&mut player, &compiled, 23_900, 512, 0, true, &mut out);
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(player.active_notes(), 0);

    // Let go at beat 1.5: both notes under the playhead are chased on the next render.
    player.set_scrubbing(false);
    let events = segment(&mut player, &compiled, 36_000, 512, 0, false, &mut out);
    let struck: Vec<u8> = events
        .iter()
        .filter_map(|(_, e)| match e {
            Ev::On { key, .. } => Some(*key),
            _ => None,
        })
        .collect();
    assert_eq!(struck, [60, 62]);
}

#[test]
fn locate_releases_sounding_notes_and_chases() {
    let map = map120();
    let clips = [clip(
        1,
        0.0,
        8.0,
        vec![
            note(0.0, 4.0, 60),
            note(1.0, 1.0, 62),
            note(2.0, 1.0, 64),
            note_ch(2.0, 4.0, 65, 2),
        ],
    )];
    let compiled = compile(&map, &clips);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(256);
    render_range(&mut player, &compiled, 0, 30_000, || 512, 256);
    assert!(player.is_sounding(0, 60) && player.is_sounding(0, 62));
    assert_eq!(player.active_notes(), 2);

    // Locate into the middle of notes (beat 2.5).
    let events = segment(&mut player, &compiled, 60_000, 512, 0, true, &mut out);
    assert_eq!(
        events,
        [
            (60_000, Ev::Off { ch: 0, key: 60 }),
            (60_000, Ev::Off { ch: 0, key: 62 }),
            (
                60_000,
                Ev::On {
                    ch: 0,
                    key: 60,
                    vel: 100
                }
            ),
            (
                60_000,
                Ev::On {
                    ch: 0,
                    key: 64,
                    vel: 100
                }
            ),
            (
                60_000,
                Ev::On {
                    ch: 1,
                    key: 65,
                    vel: 100
                }
            ),
        ]
    );

    // Locate exactly onto onsets (beat 2): chase only what started before, then the onsets; the
    // note ending exactly here is neither chased nor released again.
    let events = segment(&mut player, &compiled, 2 * SPB, 512, 0, true, &mut out);
    assert_eq!(
        events,
        [
            (2 * SPB, Ev::Off { ch: 0, key: 60 }),
            (2 * SPB, Ev::Off { ch: 0, key: 64 }),
            (2 * SPB, Ev::Off { ch: 1, key: 65 }),
            (
                2 * SPB,
                Ev::On {
                    ch: 0,
                    key: 60,
                    vel: 100
                }
            ),
            (
                2 * SPB,
                Ev::On {
                    ch: 0,
                    key: 64,
                    vel: 100
                }
            ),
            (
                2 * SPB,
                Ev::On {
                    ch: 1,
                    key: 65,
                    vel: 100
                }
            ),
        ]
    );

    // A segment that does not continue the previous one is a discontinuity even unflagged.
    let events = segment(&mut player, &compiled, 7 * SPB, 512, 0, false, &mut out);
    assert_eq!(
        events,
        [
            (7 * SPB, Ev::Off { ch: 0, key: 60 }),
            (7 * SPB, Ev::Off { ch: 0, key: 64 }),
            (7 * SPB, Ev::Off { ch: 1, key: 65 }),
        ]
    );
    assert_eq!(player.active_notes(), 0);
}

#[test]
fn loop_wrap_inside_a_block_uses_the_frame_offset() {
    let map = map120();
    let compiled = compile(
        &map,
        &[clip(
            1,
            0.0,
            8.0,
            vec![note(0.0, 4.0, 60), note(1.5, 1.0, 70), note(0.0, 0.5, 72)],
        )],
    );
    let mut player = MidiClipPlayer::new();
    let loop_end = 2 * SPB;
    render_range(&mut player, &compiled, 0, loop_end - 100, || 512, 256);
    assert_eq!(player.active_notes(), 2);

    let mut out = EventBuffer::with_capacity(64);
    player.render(&compiled, loop_end - 100, 100, 0, false, &mut out);
    assert!(out.is_empty());
    player.render(&compiled, 0, 156, 100, true, &mut out);
    let frames: Vec<(u32, Ev)> = out
        .as_slice()
        .iter()
        .map(|e| (e.frame, classify(&e.body)))
        .collect();
    assert_eq!(
        frames,
        [
            (100, Ev::Off { ch: 0, key: 60 }),
            (100, Ev::Off { ch: 0, key: 70 }),
            (
                100,
                Ev::On {
                    ch: 0,
                    key: 60,
                    vel: 100
                }
            ),
            (
                100,
                Ev::On {
                    ch: 0,
                    key: 72,
                    vel: 100
                }
            ),
        ]
    );
}

fn random_clips(rng: &mut Rng, clip_count: u64, notes_per_clip: u64) -> Vec<MidiClipDesc> {
    (0..clip_count)
        .map(|c| {
            let start = rng.unit() * 16.0;
            let length = 1.0 + rng.unit() * 8.0;
            let notes = (0..notes_per_clip)
                .map(|_| {
                    // Quarter-beat grid with some off-grid notes: plenty of exact hand-offs.
                    let start = if rng.below(4) == 0 {
                        rng.unit() * length - 0.5
                    } else {
                        (rng.below(40) as f64) * 0.25 - 0.5
                    };
                    let length = if rng.below(3) == 0 {
                        rng.unit() * 3.0
                    } else {
                        (1 + rng.below(8)) as f64 * 0.25
                    };
                    MidiNoteDesc {
                        start_beats: start,
                        length_beats: length,
                        key: 60 + rng.below(6) as u8,
                        velocity: 1 + rng.below(127) as u8,
                        channel: 1 + rng.below(3) as u8,
                        ..MidiNoteDesc::default()
                    }
                })
                .collect();
            MidiClipDesc {
                id: c,
                start_beats: start,
                length_beats: length,
                notes,
                ..MidiClipDesc::default()
            }
        })
        .collect()
}

#[test]
fn output_is_independent_of_the_block_partition() {
    let map = ramp_map();
    let mut rng = Rng(0x5eed_1234_abcd_9876);
    let clips = random_clips(&mut rng, 8, 100);
    let compiled = compile(&map, &clips);
    assert!(compiled.len() > 250, "only {} notes", compiled.len());
    let end = map.beats_to_samples(26.0);

    let mut reference_player = MidiClipPlayer::new();
    let reference = render_range(&mut reference_player, &compiled, 0, end, || 512, 4096);
    assert!(reference.len() > 600);
    let mut synth = Synth::new(true);
    for (_, ev) in &reference {
        synth.feed(*ev);
    }
    assert_eq!(synth.total(), reference_player.active_notes());
    // Same samples: every release before every onset (chase at sample 0 aside).
    for pair in reference.windows(2) {
        let ((t0, e0), (t1, e1)) = (pair[0], pair[1]);
        assert!(t0 <= t1);
        if t0 == t1 && t0 > 0 {
            assert!(
                !(matches!(e0, Ev::On { .. }) && matches!(e1, Ev::Off { .. })),
                "onset before release at sample {t0}"
            );
        }
    }

    for block in [1_u32, 7, 32, 64, 512, 4096] {
        let mut player = MidiClipPlayer::new();
        let events = render_range(&mut player, &compiled, 0, end, || block, 4096);
        assert!(events == reference, "block size {block} differs");
    }
    for seed in 1..=4_u64 {
        let mut sizes = Rng(seed * 0x9e37_79b9);
        let mut player = MidiClipPlayer::new();
        let events = render_range(
            &mut player,
            &compiled,
            0,
            end,
            || 1 + sizes.below(2048) as u32,
            4096,
        );
        assert!(events == reference, "random partition {seed} differs");
    }
    assert_eq!(reference_player.overflow_stats(), OverflowStats::default());
}

fn hammer_transport(capacity: usize) {
    let map = ramp_map();
    let mut rng = Rng(0xdead_beef_0bad_f00d ^ capacity as u64);
    let set_a = compile(&map, &random_clips(&mut rng, 6, 40));
    let set_b = compile(&map, &random_clips(&mut rng, 4, 30));
    let set_a_retimed = compile_with(
        &map.scaled_to_bpm(97.0),
        &random_clips(&mut Rng(1), 1, 1),
        &CompileOptions {
            content_revision: Some(set_a.content_revision()),
            ..CompileOptions::default()
        },
    );
    let sets = [&set_a, &set_b, &set_a_retimed];
    let song_end = map.beats_to_samples(26.0);

    let mut player = MidiClipPlayer::new();
    let mut synth = Synth::new(capacity >= 1024);
    let mut out = EventBuffer::with_capacity(capacity);
    let mut pos = 0_i64;
    let mut set = 0_usize;
    let mut playing = false;
    let feed = |out: &EventBuffer, synth: &mut Synth| {
        for e in out.as_slice() {
            synth.feed(classify(&e.body));
        }
    };

    for _ in 0..1000 {
        match rng.below(10) {
            // Locate (play start when stopped).
            0 | 1 => {
                pos = rng.below(song_end as u64) as i64;
                out.clear();
                player.render(sets[set], pos, 64, 0, true, &mut out);
                feed(&out, &mut synth);
                pos += 64;
                playing = true;
            }
            // Stop.
            2 => {
                out.clear();
                player.stop(rng.below(64) as u32, &mut out);
                feed(&out, &mut synth);
                playing = false;
            }
            // Loop wrap inside a block.
            3 if playing => {
                let split = 1 + rng.below(255) as u32;
                out.clear();
                player.render(sets[set], pos, split, 0, false, &mut out);
                let loop_start = rng.below(song_end as u64) as i64;
                player.render(sets[set], loop_start, 256 - split, split, true, &mut out);
                feed(&out, &mut synth);
                pos = loop_start + i64::from(256 - split);
            }
            // Snapshot change (new content, or same content retimed).
            4 => set = rng.below(3) as usize,
            // Keep playing for a while.
            _ if playing => {
                for _ in 0..1 + rng.below(40) {
                    let frames = 1 + rng.below(1024) as u32;
                    out.clear();
                    player.render(sets[set], pos, frames, 0, false, &mut out);
                    feed(&out, &mut synth);
                    pos += i64::from(frames);
                }
            }
            _ => {}
        }
        assert_eq!(synth.total(), player.active_notes());
    }

    // Final stop: with a small buffer the owed releases drain over several calls.
    for _ in 0..4096 {
        out.clear();
        player.all_notes_off(0, &mut out);
        feed(&out, &mut synth);
        if player.active_notes() == 0 {
            break;
        }
    }
    assert_eq!(player.active_notes(), 0);
    assert_eq!(synth.total(), 0, "hanging notes");
    for channel in 0..16 {
        for key in 0..128 {
            assert!(!player.is_sounding(channel, key));
        }
    }
    if capacity < 64 {
        assert!(player.overflow_stats().total() > 0);
    }
}

#[test]
fn no_hanging_notes_after_random_locate_stop_loop_and_snapshot_changes() {
    hammer_transport(4096);
}

#[test]
fn no_hanging_notes_with_a_tiny_event_buffer() {
    hammer_transport(6);
}

#[test]
fn overflow_drops_onsets_and_defers_releases() {
    let map = map120();
    let notes = (0..10).map(|k| note(0.0, 1.0, 60 + k)).collect();
    let compiled = compile(&map, &[clip(1, 0.0, 4.0, notes)]);
    let mut player = MidiClipPlayer::new();
    // Consume the snapshot change (CC 120/123) before the clip starts.
    let mut big = EventBuffer::with_capacity(256);
    player.render(&compiled, -512, 512, 0, true, &mut big);
    assert_eq!(big.len(), 32);

    // Ten onsets, room for four.
    let mut small = EventBuffer::with_capacity(4);
    player.render(&compiled, 0, 512, 0, false, &mut small);
    assert_eq!(small.len(), 4);
    assert_eq!(player.active_notes(), 4);
    assert_eq!(player.overflow_stats().dropped_note_ons, 6);

    // Ten releases due, four sounding, room for two: two sent, two deferred.
    assert!(continue_range(&mut player, &compiled, 512, SPB, 4096).is_empty());
    let mut tiny = EventBuffer::with_capacity(2);
    player.render(&compiled, SPB, 512, 0, false, &mut tiny);
    assert_eq!(tiny.len(), 2);
    assert!(
        tiny.as_slice()
            .iter()
            .all(|e| matches!(e.body, EventBody::NoteOff { .. }))
    );
    assert_eq!(player.active_notes(), 2);
    assert_eq!(player.overflow_stats().deferred_note_offs, 2);

    // The deferred releases go out first in the next segment.
    tiny.clear();
    player.render(&compiled, SPB + 512, 512, 0, false, &mut tiny);
    assert_eq!(tiny.len(), 2);
    assert!(tiny.as_slice().iter().all(|e| e.frame == 0));
    assert_eq!(player.active_notes(), 0);
}

#[test]
fn onsets_never_take_the_room_of_due_releases() {
    let map = map120();
    let two_notes = |second_start: f64| {
        compile(
            &map,
            &[clip(
                1,
                0.0,
                4.0,
                vec![note(0.0, 1.0, 60), note(second_start, 1.0, 61)],
            )],
        )
    };

    // Hand-off at one sample with room for one event: the release wins (two-phase order).
    let compiled = two_notes(1.0);
    let mut player = MidiClipPlayer::new();
    render_range(&mut player, &compiled, 0, SPB - 10, || 4096, 64);
    assert!(player.is_sounding(0, 60));
    let mut one = EventBuffer::with_capacity(1);
    player.render(&compiled, SPB - 10, 20, 0, false, &mut one);
    assert_eq!(one.len(), 1);
    assert!(matches!(
        one.as_slice()[0].body,
        EventBody::NoteOff { key: 60, .. }
    ));
    assert_eq!(player.overflow_stats().dropped_note_ons, 1);
    assert_eq!(player.active_notes(), 0);

    // An onset earlier in the segment than a due release is dropped so the release fits.
    let compiled = two_notes(0.999);
    let mut player = MidiClipPlayer::new();
    render_range(&mut player, &compiled, 0, SPB - 100, || 4096, 64);
    let mut one = EventBuffer::with_capacity(1);
    player.render(&compiled, SPB - 100, 200, 0, false, &mut one);
    assert_eq!(one.len(), 1);
    assert!(matches!(
        one.as_slice()[0].body,
        EventBody::NoteOff { key: 60, .. }
    ));
    assert_eq!(player.overflow_stats().dropped_note_ons, 1);
    assert_eq!(player.active_notes(), 0);
    // The dropped note's release is not sent either.
    let mut out = EventBuffer::with_capacity(64);
    let rest = segment(
        &mut player,
        &compiled,
        SPB + 100,
        3 * SPB as u32,
        0,
        false,
        &mut out,
    );
    assert!(rest.is_empty());
}

#[test]
fn snapshot_change_releases_and_resets_controllers() {
    let map = map120();
    let set_a = compile(&map, &[clip(1, 0.0, 4.0, vec![note(0.0, 4.0, 60)])]);
    let set_b = compile(&map, &[clip(2, 0.0, 4.0, vec![note(0.0, 4.0, 62)])]);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(256);

    // The first render of a fresh player is a snapshot change too (legacy identity check).
    let first = segment(&mut player, &set_a, 0, 512, 0, true, &mut out);
    let resets: Vec<(i64, Ev)> = (0..16)
        .flat_map(|ch| {
            [
                (
                    0,
                    Ev::Cc {
                        ch,
                        num: 120,
                        value: 0,
                    },
                ),
                (
                    0,
                    Ev::Cc {
                        ch,
                        num: 123,
                        value: 0,
                    },
                ),
            ]
        })
        .collect();
    assert_eq!(&first[..32], resets.as_slice());
    assert_eq!(
        first[32..],
        [(
            0,
            Ev::On {
                ch: 0,
                key: 60,
                vel: 100
            }
        )]
    );

    // New content while playing (an edit): the note that is gone is released and the new one
    // under the playhead starts; no controller reset.
    let events = segment(&mut player, &set_b, 512, 512, 0, false, &mut out);
    assert_eq!(
        events,
        [
            (512, Ev::Off { ch: 0, key: 60 }),
            (
                512,
                Ev::On {
                    ch: 0,
                    key: 62,
                    vel: 100
                }
            ),
        ]
    );

    // Same content recompiled (tempo change) while playing: the note goes on.
    let set_b_retimed = compile_with(
        &map.scaled_to_bpm(100.0),
        &[clip(2, 0.0, 4.0, vec![note(0.0, 4.0, 62)])],
        &CompileOptions {
            content_revision: Some(set_b.content_revision()),
            ..CompileOptions::default()
        },
    );
    let events = segment(&mut player, &set_b_retimed, 1024, 512, 0, false, &mut out);
    assert!(events.is_empty());
    assert!(player.is_sounding(0, 62));

    // Clip removed: the note is released, nothing else.
    let empty = compile(&map, &[]);
    let events = segment(&mut player, &empty, 1536, 512, 0, false, &mut out);
    assert_eq!(events, [(1536, Ev::Off { ch: 0, key: 62 })]);
    assert_eq!(player.active_notes(), 0);

    // New content together with a locate: release, CC 120/123, chase.
    let events = segment(&mut player, &set_a, 0, 512, 0, true, &mut out);
    assert_eq!(&events[..32], resets.as_slice());
    assert_eq!(events.len(), 33);

    // Continuing on the same set sends nothing more.
    let events = segment(&mut player, &set_a, 512, 512, 0, false, &mut out);
    assert!(events.is_empty());
}

#[test]
fn an_edit_while_playing_releases_only_the_removed_note() {
    let map = map120();
    let beat = map.beats_to_samples(1.0);
    let both = compile(
        &map,
        &[clip(
            1,
            0.0,
            8.0,
            vec![note(0.0, 4.0, 60), note(0.0, 4.0, 64)],
        )],
    );
    let only_c = compile(&map, &[clip(1, 0.0, 8.0, vec![note(0.0, 4.0, 60)])]);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(256);
    let start = segment(&mut player, &both, 0, 512, 0, true, &mut out);
    assert_eq!(start.len(), 34);
    let mut pos = 512;
    while pos + 512 <= 2 * beat {
        assert!(segment(&mut player, &both, pos, 512, 0, false, &mut out).is_empty());
        pos += 512;
    }

    // E4 deleted at beat 2: only its release; C4 goes on and ends at beat 4.
    let edit = segment(&mut player, &only_c, pos, 512, 0, false, &mut out);
    assert_eq!(edit, [(pos, Ev::Off { ch: 0, key: 64 })]);
    assert!(player.is_sounding(0, 60));
    let rest = segment(
        &mut player,
        &only_c,
        pos + 512,
        u32::try_from(4 * beat - pos).unwrap(),
        0,
        false,
        &mut out,
    );
    assert_eq!(rest, [(4 * beat, Ev::Off { ch: 0, key: 60 })]);

    // A note added under the playhead starts at once; a moved note is released and restarts.
    let mut player = MidiClipPlayer::new();
    segment(&mut player, &only_c, 0, 512, 0, true, &mut out);
    let added = compile(
        &map,
        &[clip(
            1,
            0.0,
            8.0,
            vec![note(0.0, 4.0, 60), note(0.0, 3.0, 67)],
        )],
    );
    let edit = segment(&mut player, &added, 512, 512, 0, false, &mut out);
    assert_eq!(
        edit,
        [(
            512,
            Ev::On {
                ch: 0,
                key: 67,
                vel: 100
            }
        )]
    );
    let moved = compile(
        &map,
        &[clip(
            1,
            0.0,
            8.0,
            vec![note(0.0, 4.0, 60), note(0.0, 3.0, 67 + 2)],
        )],
    );
    let edit = segment(&mut player, &moved, 1024, 512, 0, false, &mut out);
    assert_eq!(
        edit,
        [
            (1024, Ev::Off { ch: 0, key: 67 }),
            (
                1024,
                Ev::On {
                    ch: 0,
                    key: 69,
                    vel: 100
                }
            ),
        ]
    );
    assert_eq!(player.overflow_stats(), OverflowStats::default());
}

#[test]
fn stop_releases_everything_and_the_next_render_chases() {
    let map = map120();
    let compiled = compile(
        &map,
        &[clip(
            1,
            0.0,
            4.0,
            vec![note(0.0, 4.0, 60), note(0.0, 4.0, 60)],
        )],
    );
    let mut player = MidiClipPlayer::new();
    render_range(&mut player, &compiled, 0, 1000, || 512, 64);
    assert_eq!(player.active_notes(), 2);
    let mut out = EventBuffer::with_capacity(64);
    assert_eq!(player.stop(7, &mut out), 2);
    assert!(out.as_slice().iter().all(|e| e.frame == 7
        && matches!(
            e.body,
            EventBody::NoteOff {
                channel: 0,
                key: 60,
                ..
            }
        )));
    assert_eq!(player.active_notes(), 0);
    out.clear();
    assert_eq!(player.all_notes_off(0, &mut out), 0);

    // Play again from the same position: chased, although the segment looks continuous.
    let events = segment(&mut player, &compiled, 1000, 64, 0, false, &mut out);
    assert_eq!(
        events,
        [
            (
                1000,
                Ev::On {
                    ch: 0,
                    key: 60,
                    vel: 100
                }
            ),
            (
                1000,
                Ev::On {
                    ch: 0,
                    key: 60,
                    vel: 100
                }
            ),
        ]
    );

    // Zero frames: nothing happens.
    out.clear();
    player.render(&compiled, 5000, 0, 0, true, &mut out);
    assert!(out.is_empty());
    assert_eq!(player.active_notes(), 2);

    // Reset forgets without sending; the next render is a fresh start.
    player.reset();
    assert_eq!(player.active_notes(), 0);
    let events = segment(&mut player, &compiled, 1064, 64, 0, false, &mut out);
    assert_eq!(events.len(), 34);
}

#[test]
fn probability_is_deterministic_and_seeded() {
    let map = map120();
    let notes: Vec<MidiNoteDesc> = (0..1000)
        .map(|i| MidiNoteDesc {
            probability: 0.5,
            ..note(f64::from(i) * 0.25, 0.25, 36 + (i % 40) as u8)
        })
        .collect();
    let clips = [clip(7, 0.0, 300.0, notes.clone())];
    let a = compile(&map, &clips);
    let b = compile(&map, &clips);
    assert_eq!(a.notes(), b.notes());
    assert!((400..600).contains(&a.len()), "kept {}", a.len());
    assert_eq!(a.stats().probability_dropped, 1000 - a.len());

    // Another seed or another clip id rolls differently.
    let seeded = compile_with(
        &map,
        &clips,
        &CompileOptions {
            probability_seed: 99,
            ..CompileOptions::default()
        },
    );
    assert_ne!(a.notes(), seeded.notes());
    let other_clip = compile(&map, &[clip(8, 0.0, 300.0, notes.clone())]);
    assert_ne!(a.notes(), other_clip.notes());

    // Editing other notes does not re-roll a note.
    let mut edited = notes.clone();
    edited.remove(500);
    let edited = compile(&map, &[clip(7, 0.0, 300.0, edited)]);
    let removed_start = map.beats_to_samples(500.0 * 0.25);
    let kept: Vec<&ScheduledNote> = a
        .notes()
        .iter()
        .filter(|n| n.start != removed_start)
        .collect();
    assert_eq!(kept, edited.notes().iter().collect::<Vec<_>>());

    // Legacy parity: probability ignored.
    let legacy = compile_with(
        &map,
        &clips,
        &CompileOptions {
            honour_probability: false,
            ..CompileOptions::default()
        },
    );
    assert_eq!(legacy.len(), 1000);

    let never = compile(
        &map,
        &[clip(
            1,
            0.0,
            4.0,
            vec![MidiNoteDesc {
                probability: 0.0,
                ..note(0.0, 1.0, 60)
            }],
        )],
    );
    assert!(never.is_empty());
}

#[test]
fn clip_gain_and_fades_scale_onset_velocity() {
    let map = map120();
    let vel = |n: &ScheduledNote| (n.velocity * 127.0).round() as u8;
    let with_velocity = |start: f64, velocity: u8| MidiNoteDesc {
        velocity,
        ..note(start, 0.25, 60)
    };

    // Gain 0.5: 101 * 0.5 = 50.5 rounds to even (50); 3 * 0.5 = 1.5 -> 2; 1 * 0.5 -> 0 (silent).
    let half = MidiClipDesc {
        gain: 0.5,
        ..clip(
            1,
            0.0,
            4.0,
            vec![
                with_velocity(0.0, 101),
                with_velocity(1.0, 3),
                with_velocity(2.0, 1),
            ],
        )
    };
    let compiled = compile(&map, &[half]);
    assert_eq!(
        compiled.notes().iter().map(vel).collect::<Vec<_>>(),
        [50, 2]
    );
    assert_eq!(compiled.stats().silent, 1);

    // Gain is clamped to 4 and the velocity to 127.
    let loud = MidiClipDesc {
        gain: 10.0,
        ..clip(1, 0.0, 4.0, vec![with_velocity(0.0, 100)])
    };
    assert_eq!(vel(&compile(&map, &[loud]).notes()[0]), 127);

    // Linear default fades: 2-beat fade-in, 1-beat fade-out in a 4-beat clip.
    let faded = MidiClipDesc {
        fade_in_beats: 2.0,
        fade_out_beats: 1.0,
        ..clip(
            1,
            0.0,
            4.0,
            vec![
                with_velocity(0.0, 100), // fade-in start: silent
                with_velocity(1.0, 100), // half way in
                with_velocity(2.0, 100), // fade-in done
                with_velocity(3.5, 100), // half way out
            ],
        )
    };
    let compiled = compile(&map, std::slice::from_ref(&faded));
    assert_eq!(
        compiled.notes().iter().map(vel).collect::<Vec<_>>(),
        [50, 100, 50]
    );

    // A custom fade shape receives the clip index, edge and progress.
    let shape = |clip_index: usize, edge: FadeEdge, t: f32| {
        assert_eq!(clip_index, 0);
        match edge {
            FadeEdge::In => t * t,
            FadeEdge::Out => 1.0 - t * t,
        }
    };
    let compiled = compile_with(
        &map,
        &[faded],
        &CompileOptions {
            fade_gain: Some(&shape),
            ..CompileOptions::default()
        },
    );
    assert_eq!(
        compiled.notes().iter().map(vel).collect::<Vec<_>>(),
        [25, 100, 75]
    );
}

#[test]
fn muted_clips_and_invalid_notes_are_skipped() {
    let map = map120();
    let muted = MidiClipDesc {
        muted: true,
        ..clip(1, 0.0, 4.0, vec![note(0.0, 1.0, 60)])
    };
    let invalid = clip(
        2,
        0.0,
        4.0,
        vec![
            note(0.0, 1.0, 128),
            note_ch(0.0, 1.0, 60, 0),
            note_ch(0.0, 1.0, 60, 17),
            note(f64::NAN, 1.0, 60),
            note_ch(1.0, 1.0, 61, 16),
        ],
    );
    let nan_clip = clip(3, f64::INFINITY, 4.0, vec![note(0.0, 1.0, 60)]);
    let compiled = compile(&map, &[muted, invalid, nan_clip]);
    let stats = compiled.stats();
    assert_eq!(stats.muted_clips, 1);
    assert_eq!(stats.invalid, 5);
    assert_eq!(stats.scheduled, 1);
    assert_eq!(compiled.notes()[0].channel, 15);
}

#[test]
fn mpe_zone_is_configured_on_discontinuities() {
    let map = map120();
    let expressive = |channel| MidiNoteDesc {
        expressive: true,
        ..note_ch(0.0, 4.0, 60, channel)
    };
    assert!(!compile(&map, &[clip(1, 0.0, 4.0, vec![expressive(1)])]).uses_mpe());
    assert!(!compile(&map, &[clip(1, 0.0, 4.0, vec![expressive(10)])]).uses_mpe());
    let compiled = compile(&map, &[clip(1, 0.0, 4.0, vec![expressive(2)])]);
    assert!(compiled.uses_mpe());

    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(256);
    let events = segment(&mut player, &compiled, 100, 64, 0, true, &mut out);
    let zone = [
        Ev::Cc {
            ch: 0,
            num: 101,
            value: 0,
        },
        Ev::Cc {
            ch: 0,
            num: 100,
            value: 6,
        },
        Ev::Cc {
            ch: 0,
            num: 6,
            value: 15,
        },
        Ev::Cc {
            ch: 0,
            num: 101,
            value: 127,
        },
        Ev::Cc {
            ch: 0,
            num: 100,
            value: 127,
        },
    ];
    let after_reset: Vec<Ev> = events[32..].iter().map(|(_, e)| *e).collect();
    assert_eq!(after_reset[..5], zone);
    assert_eq!(
        after_reset[5],
        Ev::On {
            ch: 1,
            key: 60,
            vel: 100
        }
    );
    // Continuous segments do not repeat it.
    assert!(segment(&mut player, &compiled, 164, 64, 0, false, &mut out).is_empty());
}

#[test]
fn clip_fade_curves_shape_the_velocity() {
    use crate::fade::{FadeCurve, FadeShape};
    let map = map120();
    let vel = |n: &ScheduledNote| (n.velocity * 127.0).round() as u8;
    let with_velocity = |start: f64, velocity: u8| MidiNoteDesc {
        velocity,
        ..note(start, 0.25, 60)
    };
    let curve = FadeCurve {
        shape: FadeShape::EqualPower,
        tension: crate::fade::NEUTRAL_TENSION,
    };
    let faded = MidiClipDesc {
        fade_in_beats: 2.0,
        fade_out_beats: 2.0,
        fade_in_curve: Some(curve),
        fade_out_curve: Some(curve),
        ..clip(
            1,
            0.0,
            4.0,
            vec![with_velocity(1.0, 100), with_velocity(3.0, 100)],
        )
    };
    let compiled = compile(&map, &[faded]);
    let got: Vec<u8> = compiled.notes().iter().map(vel).collect();
    // Equal power at the midpoint: 100 * sin(pi / 4) = 70.7 -> 71 (linear would give 50).
    assert_eq!(got, [71, 71]);
}

// ---------------------------------------------------------------------------------------------
// Per-note expression.

/// A clip with one expressive note on member channel 3 (beat 1, one beat long) whose pressure
/// rises from the bottom to the top.
fn expressive_clip() -> MidiClipDesc {
    let mut c = clip(
        1,
        0.0,
        4.0,
        vec![MidiNoteDesc {
            expressive: true,
            ..note_ch(1.0, 1.0, 60, 3)
        }],
    );
    c.expressions.push(NoteExpressionDesc {
        note: 0,
        curves_enabled: true,
        curve_target: 1,
        points: vec![
            NoteExpressionPoint {
                time: 0.0,
                value: -1.0,
                target: 1,
                shape: crate::pattern::expr::ExprShape::Straight,
                segment: None,
            },
            NoteExpressionPoint {
                time: 1.0,
                value: 1.0,
                target: 1,
                shape: crate::pattern::expr::ExprShape::Straight,
                segment: None,
            },
        ],
        ..NoteExpressionDesc::default()
    });
    c
}

/// Renders `[start, end)` in blocks of `block` frames: `(timeline sample, event)`.
fn render_bodies(
    clips: &CompiledMidiClips,
    start: i64,
    end: i64,
    block: u32,
) -> Vec<(i64, EventBody)> {
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(4096);
    let mut events = Vec::new();
    let mut position = start;
    while position < end {
        let frames = block.min(u32::try_from(end - position).unwrap());
        out.clear();
        player.render(clips, position, frames, 0, position == start, &mut out);
        assert!(out.is_sorted_by_frame());
        events.extend(
            out.as_slice()
                .iter()
                .map(|e| (position + i64::from(e.frame), e.body)),
        );
        position += i64::from(frames);
    }
    assert_eq!(player.overflow_stats().total(), 0);
    events
}

fn pressure_of(body: &EventBody) -> Option<u8> {
    match *body {
        EventBody::ChannelPressure { channel, value } => {
            assert_eq!(channel, 2);
            Some(scale::down7(value))
        }
        _ => None,
    }
}

#[test]
fn an_expressive_note_is_seeded_curved_and_reset() {
    let compiled = compile(&map120(), &[expressive_clip()]);
    let events = render_bodies(&compiled, 0, 3 * SPB, 512);

    // At the note's first sample, behind the zone setup of the start: bend range (six
    // controllers), bend, pressure, timbre, then the note-on, then the curve's first step.
    let at_start: Vec<&EventBody> = events
        .iter()
        .filter(|(sample, _)| *sample == SPB)
        .map(|(_, body)| body)
        .collect();
    assert_eq!(at_start.len(), 11, "{at_start:?}");
    assert!(
        at_start[..6]
            .iter()
            .all(|b| matches!(b, EventBody::ControlChange { channel: 2, .. }))
    );
    assert!(matches!(
        at_start[6],
        EventBody::PitchBend { channel: 2, .. }
    ));
    assert_eq!(pressure_of(at_start[7]), Some(0));
    assert!(matches!(
        at_start[8],
        EventBody::ControlChange {
            channel: 2,
            controller: 74,
            ..
        }
    ));
    assert!(matches!(
        at_start[9],
        EventBody::NoteOn {
            channel: 2,
            key: 60,
            ..
        }
    ));
    assert_eq!(pressure_of(at_start[10]), Some(0));

    // While the note sounds the pressure climbs one wire step at a time, on the 32-sample
    // grid of the note, and never repeats a value.
    let curve: Vec<(i64, u8)> = events
        .iter()
        .filter(|(sample, _)| *sample > SPB && *sample < 2 * SPB)
        .filter_map(|(sample, body)| pressure_of(body).map(|v| (*sample, v)))
        .collect();
    assert_eq!(curve.len(), 127, "{}", curve.len());
    assert!(curve.windows(2).all(|w| w[1].1 == w[0].1 + 1));
    assert!(curve.iter().all(|(sample, _)| (sample - SPB) % 32 == 0));
    assert_eq!(curve.last().unwrap().1, 127);

    // The note-off is followed by the pressure reset at the same sample.
    let at_end: Vec<&EventBody> = events
        .iter()
        .filter(|(sample, _)| *sample == 2 * SPB)
        .map(|(_, body)| body)
        .collect();
    assert_eq!(at_end.len(), 2, "{at_end:?}");
    assert!(matches!(
        at_end[0],
        EventBody::NoteOff {
            channel: 2,
            key: 60,
            ..
        }
    ));
    assert_eq!(pressure_of(at_end[1]), Some(0));
    assert!(events.iter().all(|(sample, _)| *sample <= 2 * SPB));

    // Block sizes do not matter.
    for block in [1u32, 37, 4096] {
        assert_eq!(
            render_bodies(&compiled, 0, 3 * SPB, block),
            events,
            "block {block}"
        );
    }
}

/// As in 1.x: a note whose only curve is pitch (0 to +0.1) does not
/// leave its bend on the channel. The bend stays through the release tail (no snap, 1.x
/// 268-270); the next note on the channel without a curve of its own is re-centred right before
/// its note-on, and only once. Checked for a 0.01-beat note (1.x) and a one-beat note whose
/// curve has moved the bend.
#[test]
fn a_pitch_only_curve_leaves_no_bend_for_the_next_note_on_its_channel() {
    for length in [0.01, 1.0] {
        let mut c = clip(
            1,
            0.0,
            4.0,
            vec![
                MidiNoteDesc {
                    expressive: true,
                    ..note_ch(1.0, length, 64, 3)
                },
                note_ch(2.5, 0.25, 67, 3),
                note_ch(3.0, 0.25, 69, 3),
            ],
        );
        let point = |time: f64, value: f32| NoteExpressionPoint {
            time,
            value,
            target: 0,
            shape: crate::pattern::expr::ExprShape::Straight,
            segment: None,
        };
        c.expressions.push(NoteExpressionDesc {
            note: 0,
            curves_enabled: true,
            curve_target: 0,
            points: vec![point(0.0, 0.0), point(1.0, 0.1)],
            ..NoteExpressionDesc::default()
        });
        let compiled = compile(&map120(), &[c]);
        let events = render_bodies(&compiled, 0, 4 * SPB, 512);
        let index_of = |key: u8, on: bool| {
            events
                .iter()
                .position(|(_, b)| match *b {
                    EventBody::NoteOn { key: k, .. } => on && k == key,
                    EventBody::NoteOff { key: k, .. } => !on && k == key,
                    _ => false,
                })
                .expect("note event")
        };
        let off = index_of(64, false);
        let next_on = index_of(67, true);
        let bends: Vec<(usize, i64, u16)> = events
            .iter()
            .enumerate()
            .filter_map(|(i, (sample, b))| match *b {
                EventBody::PitchBend { channel: 2, value } => {
                    Some((i, *sample, scale::down14(value)))
                }
                _ => None,
            })
            .collect();
        if length >= 1.0 {
            assert!(
                bends.iter().any(|(i, _, v)| *i < off && *v > 8192),
                "length {length}: the curve never bent: {bends:?}"
            );
        }
        // Nothing snaps the bend between the note-off and the next note-on; the centre goes
        // out right before it, at its sample, and the note after it needs none.
        let after: Vec<&(usize, i64, u16)> = bends.iter().filter(|(i, _, _)| *i > off).collect();
        assert_eq!(after.len(), 1, "length {length}: {bends:?}");
        assert_eq!(after[0].0, next_on - 1, "length {length}: {bends:?}");
        assert_eq!(after[0].1, events[next_on].0, "length {length}: {bends:?}");
        assert_eq!(after[0].2, 8192, "length {length}: {bends:?}");
        for block in [1u32, 37, 4096] {
            assert_eq!(
                render_bodies(&compiled, 0, 4 * SPB, block),
                events,
                "block {block}"
            );
        }
    }
}

/// [`expressive_clip`] with CC 11 and CC 1 curves besides pressure: its note owes all three
/// resets (pressure 0, CC 1 0, CC 11 127) at its note-off.
fn expressive_cc_clip() -> MidiClipDesc {
    let mut c = expressive_clip();
    let points = &mut c.expressions[0].points;
    // Pressure stays above 0 while the note sounds, so a pressure of 0 is only the reset.
    points[0].value = 0.2;
    points[1].value = 0.9;
    for target in [3u8, 4] {
        for (time, value) in [(0.0, 0.2), (1.0, 0.9)] {
            points.push(NoteExpressionPoint {
                time,
                value,
                target,
                shape: crate::pattern::expr::ExprShape::Straight,
                segment: None,
            });
        }
    }
    c
}

/// Note-offs of key 60 and the resets on member channel 2 (index 2 of `ch`): (note-offs,
/// pressure 0, CC 1 0, CC 11 127).
fn ends_and_resets<'a>(
    events: impl IntoIterator<Item = &'a EventBody>,
) -> (usize, usize, usize, usize) {
    let mut counts = (0, 0, 0, 0);
    for body in events {
        match *body {
            EventBody::NoteOff {
                channel: 2,
                key: 60,
                ..
            } => counts.0 += 1,
            EventBody::ChannelPressure { channel: 2, value } if scale::down7(value) == 0 => {
                counts.1 += 1;
            }
            EventBody::ControlChange {
                channel: 2,
                controller: 1,
                value,
            } if scale::down7(value) == 0 => counts.2 += 1,
            EventBody::ControlChange {
                channel: 2,
                controller: 11,
                value,
            } if scale::down7(value) == 127 => counts.3 += 1,
            _ => {}
        }
    }
    counts
}

/// Plays `[0, end)` from a start in blocks of `block`; every event body, in order.
fn play_bodies(
    player: &mut MidiClipPlayer,
    clips: &CompiledMidiClips,
    end: i64,
    block: u32,
) -> Vec<EventBody> {
    let mut out = EventBuffer::with_capacity(4096);
    let mut bodies = Vec::new();
    let mut position = 0;
    while position < end {
        let frames = block.min(u32::try_from(end - position).unwrap());
        out.clear();
        player.render(clips, position, frames, 0, position == 0, &mut out);
        bodies.extend(out.as_slice().iter().map(|e| e.body));
        position += i64::from(frames);
    }
    bodies
}

#[test]
fn a_note_ending_on_the_loop_end_still_resets_its_channel_at_the_wrap() {
    // The note runs from beat 1 to beat 2 and the loop ends on beat 2: its release is not
    // inside the last segment, so the wrap ends it (A-E1: the next note on the member channel
    // must not start with its pressure, CC 1 and CC 11).
    let compiled = compile(&map120(), &[expressive_cc_clip()]);
    let loop_end = 2 * SPB;
    for block in [64u32, 512, 1000] {
        let mut player = MidiClipPlayer::new();
        let mut out = EventBuffer::with_capacity(4096);
        let first_pass = play_bodies(&mut player, &compiled, loop_end, block);
        assert_eq!(ends_and_resets(&first_pass), (0, 0, 0, 0), "block {block}");
        assert_eq!(player.active_notes(), 1);

        // The wrap: segment at the loop start, flagged as a discontinuity, at frame 17.
        out.clear();
        player.render(&compiled, 0, 64, 17, true, &mut out);
        let wrap: Vec<&EventBody> = out
            .as_slice()
            .iter()
            .filter(|e| e.frame == 17)
            .map(|e| &e.body)
            .collect();
        assert_eq!(
            ends_and_resets(wrap.iter().copied()),
            (1, 1, 1, 1),
            "block {block}: {wrap:?}"
        );
        // The resets come behind the note-off.
        let off = wrap
            .iter()
            .position(|b| matches!(b, EventBody::NoteOff { .. }))
            .unwrap();
        let first_reset = wrap
            .iter()
            .position(|b| matches!(b, EventBody::ChannelPressure { .. }))
            .unwrap();
        assert!(off < first_reset);
        assert_eq!(player.active_notes(), 0);
        assert_eq!(player.overflow_stats().total(), 0);

        // A second wrap with nothing sounding owes nothing.
        out.clear();
        player.render(&compiled, 0, 64, 0, true, &mut out);
        assert_eq!(
            ends_and_resets(out.as_slice().iter().map(|e| &e.body)),
            (0, 0, 0, 0)
        );
    }
}

#[test]
fn stop_resets_the_controllers_of_a_sounding_note_and_never_twice() {
    let compiled = compile(&map120(), &[expressive_cc_clip()]);
    let mut out = EventBuffer::with_capacity(4096);

    // Stop in the middle of the note: one note-off and the three resets, at the stop frame.
    let mut player = MidiClipPlayer::new();
    play_bodies(&mut player, &compiled, SPB + SPB / 2, 512);
    assert_eq!(player.active_notes(), 1);
    out.clear();
    assert_eq!(player.stop(5, &mut out), 1);
    assert!(out.as_slice().iter().all(|e| e.frame == 5));
    assert_eq!(
        ends_and_resets(out.as_slice().iter().map(|e| &e.body)),
        (1, 1, 1, 1)
    );
    // A second stop sends nothing.
    out.clear();
    assert_eq!(player.stop(0, &mut out), 0);
    assert!(out.is_empty(), "{:?}", out.as_slice());

    // Stop after the scheduled release already sent the resets: nothing more.
    let mut player = MidiClipPlayer::new();
    let played = play_bodies(&mut player, &compiled, 3 * SPB, 512);
    assert_eq!(ends_and_resets(&played), (1, 1, 1, 1));
    assert_eq!(player.active_notes(), 0);
    out.clear();
    assert_eq!(player.stop(0, &mut out), 0);
    assert!(out.is_empty(), "{:?}", out.as_slice());

    // Plain notes owe no controller reset: stop sends only their note-offs.
    let plain = compile(
        &map120(),
        &[clip(
            1,
            0.0,
            4.0,
            vec![note(0.0, 2.0, 60), note(0.0, 2.0, 64)],
        )],
    );
    let mut player = MidiClipPlayer::new();
    render_range(&mut player, &plain, 0, SPB, || 512, 256);
    out.clear();
    assert_eq!(player.stop(0, &mut out), 2);
    assert!(
        out.as_slice()
            .iter()
            .all(|e| matches!(e.body, EventBody::NoteOff { .. }))
    );
}

#[test]
fn a_chased_expressive_note_is_seeded_at_its_position() {
    let compiled = compile(&map120(), &[expressive_clip()]);
    // Playback starts in the middle of the note: the seed carries the curve's value there.
    let middle = SPB + SPB / 2;
    let events = render_bodies(&compiled, middle, 3 * SPB, 256);
    let seeded = events
        .iter()
        .filter(|(sample, _)| *sample == middle)
        .find_map(|(_, body)| pressure_of(body))
        .unwrap();
    assert_eq!(seeded, 64);
    assert!(
        events
            .iter()
            .any(|(sample, body)| *sample == middle && matches!(body, EventBody::NoteOn { .. }))
    );
    // The curve goes on from there on the note's own grid.
    let next = events
        .iter()
        .filter(|(sample, _)| *sample > middle)
        .find_map(|(sample, body)| pressure_of(body).map(|v| (*sample, v)))
        .unwrap();
    assert_eq!((next.0 - SPB) % 32, 0);
    assert_eq!(next.1, 65);
}

/// 1.x: a member-channel note whose pitch curve has
/// a wave segment between two equal points; after a seek into the note the bend in front of
/// the chased note-on and the last bend at every sample equal the curve there within one
/// unit, over at least 4 sustained events.
#[test]
fn a_wave_segment_plays_its_curve_after_a_seek_within_one_unit() {
    use crate::pattern::expr::{ExprShape, SegmentParams, evaluate_segment};
    let params = SegmentParams {
        cycles: 3.25,
        depth: 0.34,
        phase: 0.71,
        tension: 0.72,
    };
    let point = |time: f64, shape: ExprShape, segment: Option<SegmentParams>| NoteExpressionPoint {
        time,
        value: 0.0,
        target: 0,
        shape,
        segment,
    };
    let mut c = clip(
        1,
        0.0,
        1.0,
        vec![MidiNoteDesc {
            expressive: true,
            ..note_ch(0.0, 1.0, 60, 2)
        }],
    );
    c.expressions.push(NoteExpressionDesc {
        note: 0,
        curves_enabled: true,
        curve_target: 0,
        points: vec![
            point(0.0, ExprShape::Straight, None),
            point(0.25, ExprShape::Wave, Some(params)),
            point(0.75, ExprShape::Straight, None),
            point(1.0, ExprShape::Straight, None),
        ],
        ..NoteExpressionDesc::default()
    });
    // At 60 BPM the note lasts 48000 samples: its position is the sample / 48000.
    let compiled = compile(&TempoMap::constant(SR, 60.0, TimeSignature::COMMON), &[c]);
    #[allow(clippy::cast_possible_truncation, reason = "a 0..=1 fraction")]
    let expected = |sample: i64| {
        let t = sample as f64 / 48_000.0;
        let value = if (0.25..0.75).contains(&t) {
            evaluate_segment(ExprShape::Wave, ((t - 0.25) / 0.5) as f32, 0.0, 0.0, params)
        } else {
            0.0
        };
        let bend = 8192.0 + (value * (4.0 / 48.0) * 8191.0).round();
        bend as i32
    };
    assert!(
        expected(18_240) != 8192,
        "the segment does not move the curve"
    );

    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(512);
    player.render(&compiled, 0, 512, 0, true, &mut out);
    let block_start = 18_048i64;
    out.clear();
    player.render(&compiled, block_start, 512, 0, true, &mut out);
    let mut last_by_sample = std::collections::BTreeMap::new();
    let mut before_on = None;
    let mut ons = 0;
    for event in out.as_slice() {
        match event.body {
            EventBody::PitchBend { channel: 1, value } => {
                let bend = i32::from(scale::down14(value));
                before_on = Some(bend);
                last_by_sample.insert(block_start + i64::from(event.frame), bend);
            }
            EventBody::NoteOn { .. } => {
                ons += 1;
                let bend = before_on.expect("no bend in front of the chased note-on");
                let want = expected(block_start + i64::from(event.frame));
                assert!(
                    (bend - want).abs() <= 1,
                    "note-on latched {bend}, curve {want}"
                );
            }
            _ => {}
        }
    }
    assert_eq!(ons, 1, "the note was not chased");
    for (&sample, &bend) in &last_by_sample {
        let want = expected(sample);
        assert!(
            (bend - want).abs() <= 1,
            "sample {sample}: {bend}, curve {want}"
        );
    }
    assert!(last_by_sample.len() >= 4, "{last_by_sample:?}");
}

#[test]
fn a_note_that_is_not_flagged_expressive_plays_plain() {
    let mut c = expressive_clip();
    c.notes[0].expressive = false;
    let compiled = compile(&map120(), &[c]);
    let events = render_bodies(&compiled, 0, 3 * SPB, 512);
    // Behind the all-sound-off of the start: the note-on and the note-off, nothing else.
    let played: Vec<_> = events.iter().filter(|(sample, _)| *sample > 0).collect();
    assert_eq!(played.len(), 2, "{played:?}");
}

/// A string-library style articulation: key switch C0, CC 32 = 5, program 7, on channel 3.
fn spiccato() -> ArticulationDesc {
    ArticulationDesc {
        channel: Some(3),
        actions: vec![
            ArticulationAction::KeySwitch {
                key: 24,
                velocity: 0,
            },
            ArticulationAction::Controller {
                number: 32,
                value: 5,
            },
            ArticulationAction::Program { program: 7 },
        ],
        ..ArticulationDesc::default()
    }
}

fn articulated(start: f64, length: f64, key: u8, articulation: u16) -> MidiNoteDesc {
    MidiNoteDesc {
        articulation: Some(articulation),
        ..note(start, length, key)
    }
}

/// The events `spiccato()` sends at `sample` before a note-on of `key` (velocity 100): the key
/// switch's velocity 0 plays as 1 and the actions keep their saved order.
fn spiccato_onset(sample: i64, key: u8) -> [(i64, Ev); 5] {
    [
        (
            sample,
            Ev::On {
                ch: 2,
                key: 24,
                vel: 1,
            },
        ),
        (sample, Ev::Off { ch: 2, key: 24 }),
        (
            sample,
            Ev::Cc {
                ch: 2,
                num: 32,
                value: 5,
            },
        ),
        (sample, Ev::Pc { ch: 2, program: 7 }),
        (
            sample,
            Ev::On {
                ch: 2,
                key,
                vel: 100,
            },
        ),
    ]
}

fn without_resets(events: Vec<(i64, Ev)>) -> Vec<(i64, Ev)> {
    events
        .into_iter()
        .filter(|(_, e)| !matches!(e, Ev::Cc { num: 120 | 123, .. }))
        .collect()
}

#[test]
fn an_articulation_changes_the_notes_channel_and_velocity() {
    let map = map120();
    let shaped = ArticulationDesc {
        channel: Some(5),
        velocity_factor: 0.5,
        actions: Vec::new(),
    };
    let clip = MidiClipDesc {
        gain: 0.5,
        articulations: vec![shaped],
        ..clip(
            1,
            0.0,
            8.0,
            vec![
                // 101 * 0.5 (gain) * 0.5 = 25.25 -> 25, on channel 5; key and length as given.
                MidiNoteDesc {
                    velocity: 101,
                    ..articulated(0.0, 1.0, 60, 0)
                },
                // An index past the end plays the note as written.
                articulated(4.0, 1.0, 60, 9),
            ],
        )
    };
    let compiled = compile(&map, &[clip]);
    let notes = compiled.notes();
    assert_eq!(notes.len(), 2);
    assert_eq!(
        (
            notes[0].channel,
            notes[0].key,
            notes[0].end - notes[0].start
        ),
        (4, 60, SPB)
    );
    assert_eq!((notes[0].velocity * 127.0).round() as u8, 25);
    assert_eq!((notes[1].channel, notes[1].key), (0, 60));
    assert_eq!((notes[1].velocity * 127.0).round() as u8, 50);
    // Only notes whose articulation sends something count.
    assert_eq!(compiled.stats().articulated, 0);
}

#[test]
fn an_expression_follows_its_note_onto_the_articulation_channel() {
    let map = map120();
    let mut remapped = expressive_clip();
    remapped.articulations = vec![ArticulationDesc {
        channel: Some(6),
        velocity_factor: 1.0,
        actions: Vec::new(),
    }];
    remapped.notes[0].articulation = Some(0);
    let compiled = compile(&map, &[remapped]);
    assert_eq!(compiled.notes()[0].channel, 5);
    let events = render_bodies(&compiled, 0, 3 * SPB, 256);
    let pressure: Vec<u32> = events
        .iter()
        .filter_map(|(_, body)| match *body {
            EventBody::ChannelPressure { channel, value } => {
                assert_eq!(channel, 5, "pressure on the channel the note plays on");
                Some(value)
            }
            _ => None,
        })
        .collect();
    assert!(!pressure.is_empty());
    // Without the remap the clip renders as before: on its own member channel.
    let plain = compile(&map, &[expressive_clip()]);
    assert!(
        render_bodies(&plain, 0, 3 * SPB, 256)
            .iter()
            .filter_map(|(_, b)| pressure_of(b))
            .count()
            > 0
    );
}

#[test]
fn articulation_actions_precede_the_note_on_its_channel() {
    let map = map120();
    let clip = MidiClipDesc {
        articulations: vec![spiccato()],
        ..clip(
            1,
            0.0,
            4.0,
            vec![articulated(1.0, 1.0, 60, 0), note(2.0, 1.0, 62)],
        )
    };
    let compiled = compile(&map, &[clip]);
    assert_eq!(compiled.stats().articulated, 1);
    let mut player = MidiClipPlayer::new();
    let events = without_resets(render_range(&mut player, &compiled, 0, 4 * SPB, || 512, 64));
    let mut expected = spiccato_onset(SPB, 60).to_vec();
    expected.extend([
        (2 * SPB, Ev::Off { ch: 2, key: 60 }),
        (
            2 * SPB,
            Ev::On {
                ch: 0,
                key: 62,
                vel: 100,
            },
        ),
        (3 * SPB, Ev::Off { ch: 0, key: 62 }),
    ]);
    assert_eq!(events, expected);
}

#[test]
fn a_chased_note_sends_its_articulation_again() {
    let map = map120();
    let clip = MidiClipDesc {
        articulations: vec![spiccato()],
        ..clip(1, 0.0, 4.0, vec![articulated(0.0, 4.0, 60, 0)])
    };
    let compiled = compile(&map, &[clip]);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(128);
    let start = SPB + 100;
    let events = without_resets(segment(
        &mut player,
        &compiled,
        start,
        256,
        0,
        true,
        &mut out,
    ));
    assert_eq!(events, spiccato_onset(start, 60));
}

#[test]
fn an_articulated_onset_that_does_not_fit_is_dropped_whole() {
    let map = map120();
    let clip = MidiClipDesc {
        articulations: vec![spiccato()],
        ..clip(1, 0.0, 4.0, vec![articulated(0.0, 1.0, 60, 0)])
    };
    let compiled = compile(&map, &[clip]);
    let mut player = MidiClipPlayer::new();
    // The first render sends CC 120/123 on 16 channels (32 events); 5 more slots would hold
    // the actions and the note-on, but the note's release in this segment stays reserved.
    let mut out = EventBuffer::with_capacity(32 + 5);
    let frames = u32::try_from(2 * SPB).unwrap();
    let events = segment(&mut player, &compiled, 0, frames, 0, true, &mut out);
    assert!(
        events
            .iter()
            .all(|(_, e)| matches!(e, Ev::Cc { num: 120 | 123, .. }))
    );
    assert_eq!(player.overflow_stats().dropped_note_ons, 1);
}

#[test]
fn a_note_started_by_an_edit_while_playing_sends_its_articulation() {
    let map = map120();
    let before = compile(&map, &[clip(1, 0.0, 4.0, vec![note(0.0, 4.0, 62)])]);
    let after = compile(
        &map,
        &[MidiClipDesc {
            articulations: vec![spiccato()],
            ..clip(
                1,
                0.0,
                4.0,
                vec![note(0.0, 4.0, 62), articulated(0.0, 4.0, 60, 0)],
            )
        }],
    );
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(128);
    let _ = segment(&mut player, &before, 0, 512, 0, true, &mut out);
    let events = segment(&mut player, &after, 512, 512, 0, false, &mut out);
    assert_eq!(events, spiccato_onset(512, 60));
}

/// A legato pair: note 60 from beat 0 hands its voice to a gliding 62 at beat 1, which plays
/// as a bend of +2 on the voice of 60 and ends it at beat 2.
fn legato_pair() -> MidiClipDesc {
    let first = MidiNoteDesc {
        holds_voice: true,
        ..note(0.0, 1.0, 60)
    };
    let second = MidiNoteDesc {
        voice_key: Some(60),
        voice_offset: 2.0,
        ..note(1.0, 1.0, 62)
    };
    clip(1, 0.0, 4.0, vec![first, second])
}

#[test]
fn a_legato_continuation_plays_on_the_voice_it_continues() {
    let map = map120();
    let compiled = compile(&map, &[legato_pair()]);
    assert_eq!(compiled.stats().legato_links, 2);
    let mut player = MidiClipPlayer::new();
    let events = without_resets(render_range(&mut player, &compiled, 0, 3 * SPB, || 512, 64));
    // One note-on (the voice's key) and one note-off, at the end of the chain.
    assert_eq!(
        events,
        [
            (
                0,
                Ev::On {
                    ch: 0,
                    key: 60,
                    vel: 100
                }
            ),
            (2 * SPB, Ev::Off { ch: 0, key: 60 }),
        ]
    );
    assert_eq!(player.active_notes(), 0);
}

#[test]
fn a_held_voice_ends_when_its_continuation_is_not_there() {
    let map = map120();
    // Trimmed off with the clip's right edge, invalid, and on the channel of an articulation.
    let trimmed = MidiClipDesc {
        length_beats: 1.0,
        ..legato_pair()
    };
    let mut invalid = legato_pair();
    invalid.notes[1].channel = 17;
    let mut elsewhere = legato_pair();
    elsewhere.notes[1].articulation = Some(0);
    elsewhere.articulations = vec![ArticulationDesc {
        channel: Some(5),
        velocity_factor: 1.0,
        actions: Vec::new(),
    }];
    // The chain breaks at its third note: the second one ends the voice.
    let mut broken = legato_pair();
    broken.notes[1].holds_voice = true;
    // A later chain on the same key does not take the lost voice over.
    let mut again = legato_pair();
    again.notes.remove(1);
    for mut n in legato_pair().notes {
        n.start_beats += 2.0;
        again.notes.push(n);
    }
    let on = |beat: i64| {
        (
            beat * SPB,
            Ev::On {
                ch: 0,
                key: 60,
                vel: 100,
            },
        )
    };
    let off = |beat: i64| (beat * SPB, Ev::Off { ch: 0, key: 60 });
    for (name, clip, expected) in [
        ("trimmed", trimmed, vec![on(0), off(1)]),
        ("invalid", invalid, vec![on(0), off(1)]),
        ("elsewhere", elsewhere, vec![on(0), off(1)]),
        ("broken", broken, vec![on(0), off(2)]),
        ("again", again, vec![on(0), off(1), on(2), off(4)]),
    ] {
        let compiled = compile(&map, &[clip]);
        let mut player = MidiClipPlayer::new();
        let events = without_resets(render_range(&mut player, &compiled, 0, 6 * SPB, || 512, 64));
        assert_eq!(events, expected, "{name}");
        assert_eq!(player.active_notes(), 0, "{name}");
    }
}

#[test]
fn a_chased_continuation_starts_its_voice() {
    let map = map120();
    let compiled = compile(&map, &[legato_pair()]);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(128);
    let start = SPB + 100;
    let events = without_resets(segment(
        &mut player,
        &compiled,
        start,
        256,
        0,
        true,
        &mut out,
    ));
    assert_eq!(
        events,
        [(
            start,
            Ev::On {
                ch: 0,
                key: 60,
                vel: 100
            }
        )]
    );
}

#[test]
fn a_continuation_ends_its_voice_even_when_silent_or_rolled_out() {
    let map = map120();
    let mut clip = legato_pair();
    clip.notes[1].velocity = 0;
    clip.notes[1].probability = 0.0;
    let compiled = compile(&map, &[clip]);
    assert_eq!(compiled.len(), 2);
    let mut player = MidiClipPlayer::new();
    let events = without_resets(render_range(&mut player, &compiled, 0, 3 * SPB, || 512, 64));
    assert_eq!(events.last(), Some(&(2 * SPB, Ev::Off { ch: 0, key: 60 })));
    assert_eq!(player.active_notes(), 0);
}

#[test]
fn a_portamento_note_turns_portamento_on_and_off_around_itself() {
    let map = map120();
    let glide = MidiNoteDesc {
        // Half a beat at 120 bpm: 0.25 s -> CC 5 = 32 (31.75 rounded).
        portamento_beats: Some(0.5),
        ..note(1.0, 1.0, 72)
    };
    let compiled = compile(&map, &[clip(1, 0.0, 4.0, vec![glide])]);
    let mut player = MidiClipPlayer::new();
    let events = without_resets(render_range(&mut player, &compiled, 0, 3 * SPB, || 512, 64));
    assert_eq!(
        events,
        [
            (
                SPB,
                Ev::Cc {
                    ch: 0,
                    num: 5,
                    value: 32
                }
            ),
            (
                SPB,
                Ev::Cc {
                    ch: 0,
                    num: 65,
                    value: 127
                }
            ),
            (
                SPB,
                Ev::On {
                    ch: 0,
                    key: 72,
                    vel: 100
                }
            ),
            (2 * SPB, Ev::Off { ch: 0, key: 72 }),
            (
                2 * SPB,
                Ev::Cc {
                    ch: 0,
                    num: 65,
                    value: 0
                }
            ),
        ]
    );
}

#[test]
fn an_edit_to_a_set_with_legato_links_restarts_the_voices() {
    let map = map120();
    let linked = compile(&map, &[legato_pair()]);
    let plain = compile(&map, &[clip(1, 0.0, 4.0, vec![note(0.0, 4.0, 60)])]);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(128);
    let _ = segment(&mut player, &linked, 0, 512, 0, true, &mut out);
    // Not carried over: the linked voice is released and the new note chased.
    let events = segment(&mut player, &plain, 512, 512, 0, false, &mut out);
    assert_eq!(events.first(), Some(&(512, Ev::Off { ch: 0, key: 60 })));
    assert!(events.contains(&(
        512,
        Ev::On {
            ch: 0,
            key: 60,
            vel: 100
        }
    )));
}

/// One clip note seen by the MPE member allocator.
struct Alloc<'a>(&'a mut MidiNoteDesc, &'a mut bool);

impl hyperion_midi::mpe::MpeAllocNote for Alloc<'_> {
    fn start_beat(&self) -> f64 {
        self.0.start_beats
    }
    fn length_beats(&self) -> f64 {
        self.0.length_beats
    }
    fn pitch(&self) -> u8 {
        self.0.key
    }
    fn channel(&self) -> u8 {
        self.0.channel - 1
    }
    fn has_expression(&self) -> bool {
        // Every note but the ordinary one (key 40) carries an expression entry here.
        self.0.key != 40
    }
    fn set_channel(&mut self, channel: u8) {
        self.0.channel = channel + 1;
    }
    fn set_expression_suppressed(&mut self, suppressed: bool) {
        *self.1 = suppressed;
        if self.0.key != 40 {
            self.0.expressive = !suppressed;
        }
    }
}

/// Places the clip's notes on member channels; returns the suppressed flags.
fn allocate(clip: &mut MidiClipDesc) -> Vec<bool> {
    let mut suppressed = vec![false; clip.notes.len()];
    let mut wrapped: Vec<Alloc<'_>> = clip
        .notes
        .iter_mut()
        .zip(suppressed.iter_mut())
        .map(|(n, s)| Alloc(n, s))
        .collect();
    hyperion_midi::mpe::allocate_member_channels(&mut wrapped);
    drop(wrapped);
    suppressed
}

/// Compiled notes that play an expression.
fn linked(compiled: &CompiledMidiClips) -> usize {
    (0..compiled.len())
        .filter(|&i| compiled.note_expression(i).is_some())
        .count()
}

/// 1.x: 17 overlapping expressive notes and an ordinary one on
/// legacy channel 3 leave 4 notes without a member channel. They play on the master channel
/// without their expression, but their authored expression is kept: compiling does not drop
/// it from the clip, and once a member channel is free again it plays.
#[test]
fn an_mpe_overflow_note_keeps_its_authored_expression() {
    let mut c = clip(1, 0.0, 8.0, Vec::new());
    for i in 0..17u8 {
        c.notes.push(MidiNoteDesc {
            expressive: true,
            ..note_ch(0.0, 0.5, 48 + i, 2)
        });
        c.expressions.push(NoteExpressionDesc {
            note: usize::from(i),
            pitch_bend: 0.5,
            pressure: 0.7,
            ..NoteExpressionDesc::default()
        });
    }
    c.notes.push(note_ch(0.0, 0.5, 40, 3));
    let authored = c.expressions.clone();

    let suppressed = allocate(&mut c);
    assert_eq!(suppressed.iter().filter(|s| **s).count(), 4);
    for (note, off) in c.notes[..17].iter().zip(&suppressed) {
        if *off {
            assert_eq!(note.channel, 1, "overflow left the master channel");
            assert!(!note.expressive);
        }
    }
    let compiled = compile(&map120(), core::slice::from_ref(&c));
    assert_eq!(compiled.len(), 18, "an overflow note was dropped");
    assert_eq!(
        linked(&compiled),
        13,
        "only the member notes play expression"
    );
    assert_eq!(
        c.expressions, authored,
        "the overflow erased authored curves"
    );

    // The four move behind the others: members are free, their kept expression plays.
    for (note, off) in c.notes.iter_mut().zip(&suppressed) {
        if *off {
            note.start_beats = 1.0;
            note.channel = 2;
            note.expressive = true;
        }
    }
    assert!(allocate(&mut c).iter().all(|s| !s));
    let compiled = compile(&map120(), core::slice::from_ref(&c));
    assert_eq!(linked(&compiled), 17);
}

/// As in 1.x: a note or clip end at a fractional sample near a block
/// start gives exactly one note-on at 0 and one note-off at the rounded end, for 2 rates,
/// 2 tempos, 2 block sizes, 7 fractions and both kinds of end.
#[test]
fn a_fractional_note_or_clip_end_releases_once_at_its_rounded_sample() {
    for rate in [44_100.0, 48_000.0] {
        for bpm in [60.0, 123.45] {
            let map = TempoMap::constant(rate, bpm, TimeSignature::COMMON);
            let beats = |samples: f64| samples * bpm / (60.0 * rate);
            for block in [64u32, 512] {
                for fraction in [-0.51, -0.49, -0.25, 0.0, 0.25, 0.49, 0.51] {
                    for clip_bound in [false, true] {
                        let endpoint = f64::from(block) + fraction;
                        let long = beats(4.0 * f64::from(block));
                        let end = beats(endpoint);
                        let c = if clip_bound {
                            clip(1, 0.0, end, vec![note(0.0, long, 60)])
                        } else {
                            clip(1, 0.0, long, vec![note(0.0, end, 60)])
                        };
                        let compiled = compile(&map, &[c]);
                        let mut player = MidiClipPlayer::new();
                        let events: Vec<(i64, bool)> = render_range(
                            &mut player,
                            &compiled,
                            0,
                            3 * i64::from(block),
                            || block,
                            64,
                        )
                        .into_iter()
                        .filter_map(|(at, e)| match e {
                            Ev::On { .. } => Some((at, true)),
                            Ev::Off { .. } => Some((at, false)),
                            _ => None,
                        })
                        .collect();
                        let rounded = endpoint.round() as i64;
                        assert_eq!(
                            events,
                            [(0, true), (rounded, false)],
                            "{rate} {bpm} {block} {fraction} clip end {clip_bound}"
                        );
                    }
                }
            }
        }
    }
}

/// As in 1.x: a repeated pitch handed over at 511.75 samples plays
/// only its first note-on in block 1, then the release before the new attack at sample 0 of
/// block 2.
#[test]
fn a_repeated_pitch_handed_over_at_a_fractional_sample_releases_before_it_restarts() {
    let map = map120();
    let beats = |samples: f64| samples / SPB as f64;
    let handoff = beats(511.75);
    // Listed out of order, as in the 1.x check.
    let compiled = compile(
        &map,
        &[clip(
            1,
            0.0,
            beats(2048.0),
            vec![note(handoff, beats(512.0), 60), note(0.0, handoff, 60)],
        )],
    );
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(64);
    let first = without_controls(&segment(&mut player, &compiled, 0, 512, 0, true, &mut out));
    assert_eq!(
        first,
        [(
            0,
            Ev::On {
                ch: 0,
                key: 60,
                vel: 100
            }
        )]
    );
    let second = without_controls(&segment(
        &mut player,
        &compiled,
        512,
        512,
        0,
        false,
        &mut out,
    ));
    let at_start: Vec<Ev> = second
        .iter()
        .filter(|(at, _)| *at == 512)
        .map(|(_, e)| *e)
        .collect();
    assert_eq!(
        at_start,
        [
            Ev::Off { ch: 0, key: 60 },
            Ev::On {
                ch: 0,
                key: 60,
                vel: 100
            }
        ]
    );
}
