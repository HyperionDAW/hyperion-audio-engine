//! The layer and band checks of HyperION 1.x on the 2.0 demo song: layer counts and names, and every mute measured against the ground truth (the
//! same song rendered without the muted part).
//!
//! Each case prints its number and is asserted at the 1.x bar (the band mutes of the mix are
//! measured only, as in 1.x).

use super::*;
use crate::spectral_edit::layers::{LayerAnalysis, apply_layer_gains};

const SONG_SECONDS: f64 = 20.0;

/// `x` against `reference` over `a..b` s, both channels: error power over reference power, dB.
fn window_db(x: &Planar, reference: &Planar, a: f64, b: f64) -> f64 {
    let (mut e, mut r) = (0.0f64, 0.0f64);
    for (p, q) in x.iter().zip(reference) {
        for (u, v) in span(p, a, b).iter().zip(span(q, a, b)) {
            e += (f64::from(*u) - f64::from(*v)).powi(2);
            r += f64::from(*v).powi(2);
        }
    }
    10.0 * ((e + 1e-20) / (r + 1e-20)).log10()
}

/// Mean error power per sample of `x` against `reference`, dB.
fn error_power_db(x: &Planar, reference: &Planar) -> f64 {
    let (mut e, mut n) = (0.0f64, 0usize);
    for (p, q) in x.iter().zip(reference) {
        for (u, v) in p.iter().zip(q) {
            e += (f64::from(*u) - f64::from(*v)).powi(2);
            n += 1;
        }
    }
    10.0 * (e / n.max(1) as f64 + 1e-30).log10()
}

/// `audio` with layer `layer` muted and every other layer at unity.
fn muted(audio: &Planar, a: &LayerAnalysis, layer: usize) -> Planar {
    let mut gains = vec![1.0; a.layers.len()];
    gains[layer] = 0.0;
    apply_layer_gains(audio, 0, a, &gains, &mut Job::new()).unwrap_or_else(|e| panic!("{e:?}"))
}

fn names(a: &LayerAnalysis) -> Vec<String> {
    a.layers
        .iter()
        .map(|l| {
            format!(
                "{} [{:?} {} {} {}x]",
                l.name, l.kind, l.instrument, l.role, l.occurrences
            )
        })
        .collect()
}

fn find(a: &LayerAnalysis, instrument: &str) -> Option<usize> {
    a.layers.iter().position(|l| l.instrument == instrument)
}

fn vocal(a: &LayerAnalysis, role: &str) -> Option<usize> {
    a.layers
        .iter()
        .position(|l| l.kind == LayerKind::Vocal && l.role == role)
}

fn tag(a: &LayerAnalysis) -> Option<usize> {
    a.layers.iter().position(|l| l.kind == LayerKind::Tag)
}

/// Ground truth: the song without `part`.
fn without(part: DemoParts) -> Planar {
    demo_band(SR, DemoParts::ALL.without(part), SONG_SECONDS).0
}

/// How much closer to the mix without `part` muting `layer` brings the song, dB (the error of the
/// mix minus the error of the result, both against the song without `part`).
fn mute_gain(song: &Planar, a: &LayerAnalysis, layer: usize, part: DemoParts) -> f64 {
    let truth = without(part);
    error_power_db(song, &truth) - error_power_db(&muted(song, a, layer), &truth)
}

/// As in 1.x, on the mix: the analysis finds at least
/// eight layers, the lead singer and backing, and muting the lead keeps the backing.
#[test]
pub(super) fn song_layers_and_vocal_mutes() {
    let (song, info) = demo_band(SR, DemoParts::ALL, SONG_SECONDS);
    let a = analyse_layers(&song, SR, &LayerOptions::default(), &mut Job::new())
        .unwrap_or_else(|e| panic!("{e:?}"));
    eprintln!("song layers {}: {:?}", a.layers.len(), names(&a));
    assert!(
        a.layers.len() >= 8,
        "#76 band finds 8 layers: {:?}",
        names(&a)
    );

    let lead = vocal(&a, "Lead").expect("#67 lead singer found");
    let truth = without(DemoParts::LEAD);
    let out = muted(&song, &a, lead);
    let (x, y) = info.lead_only;
    let (p, q) = info.backing_only;
    let lead_gain = window_db(&song, &truth, x, y) - window_db(&out, &truth, x, y);
    let keep = window_db(&out, &song, p, q);
    let backing = vocal(&a, "Backing").expect("#69 backing found");
    let truth = without(DemoParts::BACKING);
    let out = muted(&song, &a, backing);
    let back_gain = window_db(&song, &truth, p, q) - window_db(&out, &truth, p, q);
    eprintln!("lead mute {lead_gain:.1} keep {keep:.1}, backing mute {back_gain:.1}");
    assert!(
        keep < -30.0,
        "#68 muting the lead keeps the backing: {keep:.1}"
    );
    // 1.x bars: lead 3.5, backing 1.5 dB.
    assert!(lead_gain > 3.5, "#67 lead mute (1.x 3.5): {lead_gain:.1}");
    assert!(
        back_gain > 1.5,
        "#70 backing mute (1.x 1.5): {back_gain:.1}"
    );

    // #65: the drop-in tag is found in the full mix too, three times at its true places,
    // although the beat repeats every bar as well.
    let t = tag(&a).expect("#65 tag found in the full mix");
    assert_eq!(a.layers[t].occurrences, 3, "#65 tag x3: {:?}", names(&a));
    let segs = &a.layers[t].segments;
    for &at in &info.tag_times {
        assert!(
            segs.iter().any(|&(s, _)| (s - at).abs() < 0.2),
            "#65 a tag starts at {at} s in the mix: {segs:?}"
        );
    }
    let kick = find(&a, "Kick").expect("#77 kick found");
    let kick_gain = mute_gain(&song, &a, kick, DemoParts::KICK);
    eprintln!(
        "band kick {}x mute {kick_gain:.1}",
        a.layers[kick].occurrences
    );
    // 1.x measures the band mutes only (kick 4 dB); 2.0 pins its value.
    assert!(
        kick_gain > 3.5,
        "#77 band kick mute (1.x goal 4, measure only; 3.7 measured): {kick_gain:.1}"
    );
    for (inst, part) in [
        ("Snare", DemoParts::SNARE),
        ("Hi-hat", DemoParts::HATS),
        ("Bass", DemoParts::BASS),
        ("Piano", DemoParts::PIANO),
        ("Guitar", DemoParts::GUITAR),
        ("Melody", DemoParts::SYNTH),
    ] {
        match find(&a, inst) {
            Some(l) => eprintln!(
                "band {inst} mute {:.1} (measure only)",
                mute_gain(&song, &a, l, part)
            ),
            None => eprintln!("band {inst} not found (measure only)"),
        }
    }
}

/// As in 1.x: from stems the analysis finds every part, the
/// tag three times at its true places, and each mute meets the 1.x bar.
#[test]
pub(super) fn stems_find_every_part_and_mute_it() {
    let (song, info) = demo_band(SR, DemoParts::ALL, SONG_SECONDS);
    for kit in [false, true] {
        let mut job = Job::new();
        let stems = demo_stems(SR, SONG_SECONDS, kit);
        let s = analyse_layers_from_stems(&song, SR, &stems, &LayerOptions::default(), &mut job)
            .unwrap_or_else(|e| panic!("{e:?}"));
        let all = names(&s);
        eprintln!("stems kit={kit} layers {}: {all:?}", s.layers.len());
        assert!(
            s.layers.len() >= 9,
            "#78 stems find 9 layers (kit={kit}): {all:?}"
        );
        let unity = apply_layer_gains(&song, 0, &s, &vec![1.0; s.layers.len()], &mut job)
            .unwrap_or_else(|e| panic!("{e:?}"));
        let unity = error_power_db(&unity, &song);
        assert!(unity < -80.0, "#79 unity gains are transparent: {unity:.1}");

        let female = s
            .layers
            .iter()
            .position(|l| l.kind == LayerKind::Vocal && l.voice_type == "Female")
            .expect("#71 female singer found");
        assert_eq!(
            s.layers[female].role, "Lead",
            "#71 the female singer leads: {all:?}"
        );
        let t = tag(&s).expect("#65 tag found in the vocal stem");
        assert_eq!(s.layers[t].occurrences, 3, "#65 tag x3: {all:?}");
        let segs = &s.layers[t].segments;
        for &at in &info.tag_times {
            assert!(
                segs.iter().any(|&(a, _)| (a - at).abs() < 0.15),
                "#65 a tag starts at {at} s: {segs:?}"
            );
        }
        let need =
            |inst: &str| find(&s, inst).unwrap_or_else(|| panic!("#80 {inst} found: {all:?}"));
        let kick = need("Kick");
        if !kit {
            let n = s.layers[kick].occurrences;
            assert!(n.abs_diff(40) <= 4, "#80 kick 40 hits: {n}");
        }
        let cases = vec![
            (kick, DemoParts::KICK, "kick", 6.0),
            (need("Bass"), DemoParts::BASS, "bass", 8.0),
            (t, DemoParts::TAG, "tag", 4.0),
            (female, DemoParts::LEAD, "female (1.x 5)", 5.0),
            (need("Melody"), DemoParts::SYNTH, "melody (1.x 5)", 5.0),
            (
                vocal(&s, "Backing").expect("#72 backing found in the vocal stem"),
                DemoParts::BACKING,
                "backing (1.x 3)",
                3.0,
            ),
            // Layers of a given stem scale their part of that stem, so piano and guitar come
            // out whole although they share the pad's chord tones cell for cell.
            (need("Piano"), DemoParts::PIANO, "piano", 8.0),
            (need("Guitar"), DemoParts::GUITAR, "guitar", 4.0),
            // With a kit the pieces are given; without one they are found inside the drum
            // stem, the snare from its hits less the kick it lands on.
            (need("Snare"), DemoParts::SNARE, "snare", 5.0),
            (need("Hi-hat"), DemoParts::HATS, "hats", 5.0),
        ];
        for (layer, part, what, bar) in cases {
            let gain = mute_gain(&song, &s, layer, part);
            eprintln!("stem {what} mute {gain:.1} (needs {bar})");
            assert!(
                gain > bar,
                "#81-83 stem {what} mute (kit={kit}): {gain:.1} vs {bar}"
            );
        }
    }
}

/// Real separators leak: here the piano and guitar stems each carry a tenth of the pad (taken
/// out of "other", so the stems still add up to the mix). Muting them removes that leak too;
/// the mutes still meet the 1.x bars.
#[test]
fn stem_mutes_hold_with_bleed() {
    let (song, _) = demo_band(SR, DemoParts::ALL, SONG_SECONDS);
    let pad = demo_band(SR, DemoParts::PAD, SONG_SECONDS).0;
    let mut stems = demo_stems(SR, SONG_SECONDS, false);
    let add = |audio: &mut Planar, k: f32| {
        for (ch, p) in audio.iter_mut().zip(&pad) {
            for (x, y) in ch.iter_mut().zip(p) {
                *x += k * y;
            }
        }
    };
    for (name, audio) in &mut stems.stems {
        match name.as_str() {
            "piano" | "guitar" => add(std::sync::Arc::make_mut(audio), 0.1),
            "other" => add(std::sync::Arc::make_mut(audio), -0.2),
            _ => {}
        }
    }
    let s = analyse_layers_from_stems(&song, SR, &stems, &LayerOptions::default(), &mut Job::new())
        .unwrap_or_else(|e| panic!("{e:?}"));
    for (inst, part, bar) in [
        ("Piano", DemoParts::PIANO, 8.0),
        ("Guitar", DemoParts::GUITAR, 4.0),
    ] {
        let l = find(&s, inst).unwrap_or_else(|| panic!("{inst} found"));
        let gain = mute_gain(&song, &s, l, part);
        eprintln!("bleed {inst} mute {gain:.1} (needs {bar})");
        assert!(gain > bar, "{inst} mute with bleed: {gain:.1} vs {bar}");
    }
}
