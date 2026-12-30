use super::*;
use crate::spectral_edit::Job;
use crate::spectral_edit::layers::{
    LayerKind, LayerOptions, analyse_layers, analyse_layers_from_stems,
};

mod mutes;
mod shifts;

const SR: f64 = 22_050.0;

const EACH: [DemoParts; 11] = [
    DemoParts::KICK,
    DemoParts::SNARE,
    DemoParts::HATS,
    DemoParts::BASS,
    DemoParts::PAD,
    DemoParts::PIANO,
    DemoParts::GUITAR,
    DemoParts::SYNTH,
    DemoParts::LEAD,
    DemoParts::BACKING,
    DemoParts::TAG,
];

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn span(x: &[f32], a: f64, b: f64) -> &[f32] {
    let (i, j) = ((a * SR) as usize, ((b * SR) as usize).min(x.len()));
    &x[i.min(j)..j]
}

#[test]
fn the_same_arguments_give_the_same_song_and_the_parts_add_up_to_it() {
    let (mix, info) = demo_band(SR, DemoParts::ALL, 6.0);
    let (again, _) = demo_band(SR, DemoParts::ALL, 6.0);
    assert_eq!(mix, again);
    assert_eq!(mix.len(), 2);
    assert_eq!(mix[0].len(), (6.0 * SR) as usize);
    assert!(info.bpm > 0.0);

    let mut sum = vec![vec![0f32; mix[0].len()]; 2];
    for part in EACH {
        let (one, _) = demo_band(SR, part, 6.0);
        for (s, o) in sum.iter_mut().zip(&one) {
            for (a, b) in s.iter_mut().zip(o) {
                *a += b;
            }
        }
    }
    for (s, m) in sum.iter().zip(&mix) {
        let err = s
            .iter()
            .zip(m)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(err < 1e-5, "{err}");
    }
    let peak = mix.iter().flatten().fold(0f32, |p, v| p.max(v.abs()));
    assert!(peak > 0.2 && peak < 1.0, "peak {peak}");
}

#[test]
fn every_part_sounds_and_the_backing_singer_sits_right() {
    for part in EACH {
        let (one, _) = demo_band(SR, part, 20.0);
        assert!(rms(&one[0]) + rms(&one[1]) > 2e-3, "{part:?} is silent");
    }
    let (backing, _) = demo_band(SR, DemoParts::BACKING, 20.0);
    assert!(rms(&backing[1]) > 2.0 * rms(&backing[0]));
    let (lead, info) = demo_band(SR, DemoParts::LEAD, 20.0);
    let ratio = rms(&lead[1]) / rms(&lead[0]);
    assert!((0.8..1.0).contains(&ratio), "{ratio}");
    // The lead is louder than the backing singer.
    assert!(rms(&lead[0]) + rms(&lead[1]) > 1.2 * (rms(&backing[0]) + rms(&backing[1])));
    // The lead-only stretch has no backing singer, and the backing-only one has no lead.
    let (a, b) = info.lead_only;
    assert_eq!(rms(span(&backing[1], a, b)), 0.0);
    assert!(rms(span(&lead[0], a, b)) > 0.01);
    let (a, b) = info.backing_only;
    assert_eq!(rms(span(&lead[0], a, b)), 0.0);
    assert!(rms(span(&backing[1], a, b)) > 0.01);
}

#[test]
fn the_tag_copies_are_sample_identical_and_sit_in_quiet_vocal_gaps() {
    let (tag, info) = demo_band(SR, DemoParts::TAG, 20.0);
    assert_eq!(info.tag_times.len(), 3);
    let n = (info.tag_seconds * SR) as usize;
    let copy = |t: f64| &tag[0][(t * SR) as usize..(t * SR) as usize + n];
    let first = copy(info.tag_times[0]);
    assert!(rms(first) > 0.02);
    for &t in &info.tag_times[1..] {
        assert_eq!(copy(t), first);
    }
    // Nothing between the copies.
    assert_eq!(rms(span(&tag[0], 2.0, 8.0)), 0.0);
    // No singer while the tag talks.
    let (voices, _) = demo_band(SR, DemoParts::LEAD | DemoParts::BACKING, 20.0);
    for &t in &info.tag_times {
        assert_eq!(rms(span(&voices[0], t, t + info.tag_seconds)), 0.0, "{t}");
    }
}

#[test]
fn info_follows_the_length_and_odd_arguments_stay_safe() {
    let short = demo_info(10.0);
    assert_eq!(short.tag_times, vec![0.4, 8.4]);
    assert_eq!(short.lead_phrases, vec![(2.0, 7.5)]);
    assert_eq!(short.backing_phrases, vec![(5.0, 7.5)]);
    assert!(short.lead_hz > 2.0 * short.backing_hz);

    let (empty, _) = demo_band(SR, DemoParts::ALL, -3.0);
    assert!(empty.iter().all(Vec::is_empty));
    let (none, _) = demo_band(SR, DemoParts::NONE, 1.0);
    assert!(none.iter().flatten().all(|v| *v == 0.0));
    let (fallback, _) = demo_band(f64::NAN, DemoParts::KICK, 0.5);
    assert_eq!(fallback[0].len(), 24_000);
    assert!(DemoParts::ALL.contains(DemoParts::VOICES));
    assert!(
        !DemoParts::ALL
            .without(DemoParts::TAG)
            .contains(DemoParts::TAG)
    );
}

#[test]
fn the_layer_view_reads_the_beat_and_the_song_without_false_repeats() {
    // The tag over drums and bass. The bars are not copies of each other, so any repeating
    // sound found must be the tag. (The detector does not yet prove this short spoken tag;
    // it is read as a voice. Known limit.)
    let parts = DemoParts::DRUMS | DemoParts::BASS | DemoParts::TAG;
    let (beat, info) = demo_band(SR, parts, 20.0);
    let mut job = Job::new();
    let a = analyse_layers(&beat, SR, &LayerOptions::default(), &mut job)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let kinds: Vec<(&str, LayerKind, u32)> = a
        .layers
        .iter()
        .map(|l| (l.name.as_str(), l.kind, l.occurrences))
        .collect();
    let tags: Vec<_> = a
        .layers
        .iter()
        .filter(|l| l.kind == LayerKind::Tag)
        .collect();
    assert!(tags.len() <= 1, "{kinds:?}");
    for seg in tags.iter().flat_map(|l| &l.segments) {
        assert!(
            info.tag_times
                .iter()
                .any(|at| (seg.0 - at).abs() < 0.2 && seg.1 - seg.0 < 1.5),
            "{seg:?} in {kinds:?}"
        );
    }
    assert!(
        a.layers.iter().any(|l| l.kind == LayerKind::Drums),
        "{kinds:?}"
    );

    // The whole song: singers, drums and bass are found.
    let (mix, _) = demo_band(SR, DemoParts::ALL, 20.0);
    let a = analyse_layers(&mix, SR, &LayerOptions::default(), &mut job)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let kinds: Vec<(&str, LayerKind)> =
        a.layers.iter().map(|l| (l.name.as_str(), l.kind)).collect();
    for kind in [LayerKind::Vocal, LayerKind::Drums, LayerKind::Bass] {
        assert!(
            a.layers.iter().any(|l| l.kind == kind),
            "{kind:?} in {kinds:?}"
        );
    }
    // The 1.x check "unity layer gains are transparent": every layer at 1.0, < -60 dB error.
    let gains = vec![1.0; a.layers.len()];
    let same = crate::spectral_edit::layers::apply_layer_gains(&mix, 0, &a, &gains, &mut job)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let (mut err, mut reference) = (0.0f64, 0.0f64);
    for (o, i) in same.iter().zip(&mix) {
        for (p, q) in o.iter().zip(i) {
            err += (f64::from(*p) - f64::from(*q)).powi(2);
            reference += f64::from(*q).powi(2);
        }
    }
    let error_db = 10.0 * ((err + 1e-20) / (reference + 1e-20)).log10();
    assert!(error_db < -60.0, "unity gains {error_db:.1} dB");
}

#[test]
fn the_demo_stems_feed_the_stem_analysis() {
    let (mix, _) = demo_band(SR, DemoParts::ALL, 8.0);
    let stems = demo_stems(SR, 8.0, true);
    let names: Vec<&str> = stems.stems.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "vocals", "kick", "snare", "hihat", "bass", "guitar", "piano", "other"
        ]
    );
    let mut job = Job::new();
    let a = analyse_layers_from_stems(&mix, SR, &stems, &LayerOptions::default(), &mut job)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let kinds: Vec<(&str, LayerKind)> =
        a.layers.iter().map(|l| (l.name.as_str(), l.kind)).collect();
    assert!(
        a.layers.iter().any(|l| l.kind == LayerKind::Vocal),
        "{kinds:?}"
    );
    assert!(
        a.layers.iter().any(|l| l.kind == LayerKind::Bass),
        "{kinds:?}"
    );
    assert!(
        a.layers
            .iter()
            .filter(|l| l.kind == LayerKind::Drums)
            .count()
            >= 2,
        "{kinds:?}"
    );
    assert!(a.summary.contains("Demo stems"), "{}", a.summary);
    let drums = demo_stems(SR, 1.0, false);
    assert_eq!(drums.stems[1].0, "drums");
}

#[test]
fn the_two_singers_are_two_vocal_layers() {
    // Lead in the middle, backing panned right and sometimes a twelfth below the lead, where
    // half of its partials sit under the lead's: still two singers, each in its place.
    let (mix, info) = demo_band(SR, DemoParts::LEAD | DemoParts::BACKING, 20.0);
    let mut job = Job::new();
    let a = analyse_layers(&mix, SR, &LayerOptions::default(), &mut job)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let vocals: Vec<_> = a
        .layers
        .iter()
        .filter(|l| l.kind == LayerKind::Vocal)
        .collect();
    let seen: Vec<(&str, f32, f32)> = vocals
        .iter()
        .map(|l| (l.name.as_str(), l.median_f0, l.pan))
        .collect();
    assert_eq!(vocals.len(), 2, "{seen:?}");
    let (high, low) = if vocals[0].median_f0 > vocals[1].median_f0 {
        (vocals[0], vocals[1])
    } else {
        (vocals[1], vocals[0])
    };
    assert!(
        f64::from(high.median_f0) > 0.8 * info.lead_hz && high.pan.abs() < 0.15,
        "{seen:?}"
    );
    assert!(low.pan > 0.35, "{seen:?}");
    // The 1.x checks "finds a female and a male voice", "female voice is the lead", "male voice
    // is a right-panned backing vocal".
    let named: Vec<(&str, &str, &str)> = vocals
        .iter()
        .map(|l| (l.name.as_str(), l.voice_type.as_str(), l.role.as_str()))
        .collect();
    assert_eq!(
        (high.voice_type.as_str(), high.role.as_str()),
        ("Female", "Lead"),
        "{named:?}"
    );
    // 1.x: the low singer (104-139 Hz) reads "Male"; 2.0's demo sings 92-185 Hz.
    assert_eq!(
        (low.voice_type.as_str(), low.role.as_str()),
        ("Male", "Backing"),
        "{named:?}"
    );
    // The backing-only stretch belongs to the low singer.
    let (a0, b0) = info.backing_only;
    assert!(
        low.segments
            .iter()
            .any(|s| s.0 < b0 - 1.0 && s.1 > a0 + 1.0),
        "{:?}",
        low.segments
    );
}

/// Drums and bass as an exact two-second loop (one rendered bar tiled), with the tag on top:
/// the way loop-based songs are made.
fn exact_loop_song() -> (Planar, DemoInfo) {
    let (bar, _) = demo_band(SR, DemoParts::DRUMS | DemoParts::BASS, 2.0);
    let (tag, info) = demo_band(SR, DemoParts::TAG, 20.0);
    let song = tag
        .iter()
        .zip(&bar)
        .map(|(t, b)| {
            t.iter()
                .enumerate()
                .map(|(i, v)| v + b[i % b.len()])
                .collect()
        })
        .collect();
    (song, info)
}

#[test]
fn over_an_exact_loop_only_the_tag_repeats() {
    // The loop comes back sample for sample every bar; what is dropped on top of it is the
    // repeating sound, and its copies stop where the loop alone goes on.
    let (song, info) = exact_loop_song();
    let mut job = Job::new();
    let a = analyse_layers(&song, SR, &LayerOptions::default(), &mut job)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let tags: Vec<_> = a
        .layers
        .iter()
        .filter(|l| l.kind == LayerKind::Tag)
        .collect();
    let seen: Vec<_> = tags.iter().map(|l| &l.segments).collect();
    assert_eq!(tags.len(), 1, "{seen:?}");
    assert_eq!(tags[0].occurrences, 3, "{seen:?}");
    for (seg, &at) in tags[0].segments.iter().zip(&info.tag_times) {
        assert!((seg.0 - at).abs() < 0.15, "{seen:?}");
        assert!((seg.1 - at - info.tag_seconds).abs() < 0.2, "{seen:?}");
    }
}

/// The 1.x checks "notes: the lead voice is cut into notes" (at least 10) and
/// "notes: a note in the lead-only phrase" (a sung note wholly inside it).
#[test]
fn the_demo_lead_is_cut_into_notes_and_one_lies_in_the_lead_only_phrase() {
    let (mix, info) = demo_band(SR, DemoParts::LEAD, 20.0);
    let a = analyse_layers(&mix, SR, &LayerOptions::default(), &mut Job::new())
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(a.notes.len() >= 10, "{} notes", a.notes.len());
    let (from, to) = info.lead_only;
    let inside = a.notes.iter().any(|n| {
        let t0 = a.frame_seconds(n.start_frame as f64);
        let t1 = a.frame_seconds(n.end_frame() as f64);
        t0 >= from
            && t1 <= to
            && n.layer
                .is_some_and(|l| a.layers[l].kind == LayerKind::Vocal)
    });
    assert!(inside, "no sung note inside {from}..{to} s");
}
