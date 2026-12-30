//! What the stem of all that is no voice, drum, bass, guitar or piano becomes: the line in it
//! and one layer of the rest, with nothing of the stem lost between them.

use super::*;

const SECS: f64 = 8.0;

/// A song of drums, a bass and `other`, separated.
fn song_with(other: &[f32]) -> (Planar, LayerStems) {
    let (d, b) = backing(SECS);
    let mix: Vec<f32> = (0..other.len()).map(|i| other[i] + d[i] + b[i]).collect();
    let stems = LayerStems {
        stems: vec![
            ("drums".into(), Arc::new(vec![d])),
            ("bass".into(), Arc::new(vec![b])),
            ("other".into(), Arc::new(vec![other.to_vec()])),
        ],
        ..LayerStems::default()
    };
    (vec![mix], stems)
}

/// Three held notes at a time, another chord every two seconds.
fn chords(amp: f64) -> Vec<f32> {
    let n = (SECS * SR) as usize;
    let mut out = vec![0f32; n];
    for (k, root) in [48.0, 53.0, 55.0, 48.0].into_iter().enumerate() {
        let from = 2.0 * k as f64;
        for step in [0.0, 4.0, 7.0] {
            for (o, x) in out
                .iter_mut()
                .zip(tone(n, root + step, from, from + 2.0, amp))
            {
                *o += x;
            }
        }
    }
    out
}

/// The layers the stem of `other` gave.
fn of_other(a: &LayerAnalysis) -> Vec<usize> {
    (0..a.layers.len())
        .filter(|&i| matches!(a.layers[i].instrument.as_str(), "Melody" | "Pad" | "Other"))
        .collect()
}

/// How far `mix` with the layers `muted` is from the drums and the bass alone.
fn left_of_other(mix: &Planar, stems: &LayerStems, a: &LayerAnalysis, muted: &[usize]) -> f32 {
    let gains: Vec<f32> = (0..a.layers.len())
        .map(|i| if muted.contains(&i) { 0.0 } else { 1.0 })
        .collect();
    let out = apply_layer_gains(mix, 0, a, &gains, &mut Job::new()).unwrap_or_default();
    let rest: Vec<f32> = stems.stems[0].1[0]
        .iter()
        .zip(&stems.stems[1].1[0])
        .map(|(d, b)| d + b)
        .collect();
    max_err(&out[0], &rest)
}

/// A violin alone in the stem sounds sung as far as the finder can tell. The stem is all its
/// own, with the bow and the room the line finder does not see.
#[test]
fn a_line_with_nothing_under_it_is_the_whole_stem() {
    let (mix, stems) = song_with(&voice(SECS, 0.5, 7.5));
    let a = layers_of(&mix, &stems);
    let (names, found) = (names_of(&a), of_other(&a));
    assert!(
        a.layers.iter().all(|l| l.kind != LayerKind::Vocal),
        "{names:?}"
    );
    assert_eq!(found.len(), 1, "{names:?}");
    let line = &a.layers[found[0]];
    assert_eq!(line.name, "Lead melody");
    assert!((190.0..270.0).contains(&line.median_f0), "{}", line.detail);
    let left = left_of_other(&mix, &stems, &a, &found);
    assert!(left < 1e-3, "{left}");
}

/// Chords under a line are a layer of their own, and the two together are the stem.
#[test]
fn chords_under_a_line_are_the_other_layer() {
    let (line, held) = (voice(SECS, 0.5, 7.5), chords(0.08));
    let both: Vec<f32> = line.iter().zip(&held).map(|(l, h)| l + h).collect();
    let (mix, stems) = song_with(&both);
    let a = layers_of(&mix, &stems);
    let (names, found) = (names_of(&a), of_other(&a));
    assert_eq!(found.len(), 2, "{names:?}");
    assert_eq!(names[found[0]], "Lead melody", "{names:?}");
    let left = left_of_other(&mix, &stems, &a, &found);
    assert!(left < 1e-3, "{left}");
    // The line starts half a second in; its layer holds little of what sounds before.
    let gains: Vec<f32> = (0..a.layers.len())
        .map(|i| if i == found[1] { 0.0 } else { 1.0 })
        .collect();
    let out = apply_layer_gains(&mix, 0, &a, &gains, &mut Job::new()).unwrap_or_default();
    let taken: Vec<f32> = mix[0].iter().zip(&out[0]).map(|(m, o)| m - o).collect();
    let gone = rms_db(&taken, 0.05, 0.4) - rms_db(&held, 0.05, 0.4);
    assert!(gone.abs() < 1.0, "{gone} dB of the chords before the line");
}

/// Wind, surf or a noise riser: no line, one layer.
#[test]
fn a_stem_without_a_line_is_one_layer() {
    let mut rng = XorShift32::new(11);
    let mut low = 0f32;
    let wind: Vec<f32> = (0..(SECS * SR) as usize)
        .map(|i| {
            low += 0.2 * (rng.next_bipolar() - low);
            let swell = 0.6 + 0.4 * (TAU * 0.25 * i as f64 / SR).sin();
            0.3 * low * swell as f32
        })
        .collect();
    let (mix, stems) = song_with(&wind);
    let a = layers_of(&mix, &stems);
    let (names, found) = (names_of(&a), of_other(&a));
    assert_eq!(found.len(), 1, "{names:?}");
    assert_ne!(names[found[0]], "Lead melody");
    let left = left_of_other(&mix, &stems, &a, &found);
    assert!(left < 1e-3, "{left}");
}

#[test]
fn without_voices_to_look_for_a_sung_line_is_an_instrument() {
    let (audio, _) = song();
    let vocal = |a: &LayerAnalysis| a.layers.iter().any(|l| l.kind == LayerKind::Vocal);
    assert!(vocal(&analyse(&audio, &LayerOptions::default())));
    let played = analyse(
        &audio,
        &LayerOptions {
            find_voices: false,
            ..LayerOptions::default()
        },
    );
    let names = names_of(&played);
    assert!(!vocal(&played), "{names:?}");
    assert!(names.contains(&"Lead melody"), "{names:?}");
}
