use super::instruments::{find_hits, nmf_kl};
use super::*;
use crate::random::XorShift32;
use core::f64::consts::TAU;

mod guitar;
mod other;

const SR: f64 = 22_050.0;

/// A sung line: a melody with vibrato and vowel-like formants.
fn voice(seconds: f64, from: f64, to: f64) -> Vec<f32> {
    let n = (seconds * SR) as usize;
    let notes = [220.0, 247.0, 196.0, 262.0, 233.0, 208.0, 247.0, 220.0];
    let mut phase = 0.0f64;
    // Vibrato rate drifts around 5.5 Hz like a singer's, so no two notes line up exactly.
    let mut vib = 0.0f64;
    let mut out = vec![0f32; n];
    for (i, o) in out.iter_mut().enumerate() {
        let t = i as f64 / SR;
        if t < from || t >= to {
            continue;
        }
        let note = notes[((t - from) / 1.0) as usize % notes.len()];
        let rate = 5.5 + 0.4 * (TAU * 0.13 * t).sin() + 0.25 * (TAU * 0.31 * t + 1.0).sin();
        vib += TAU * rate / SR;
        // And the pitch wanders a few cents, so a note sung twice is never the same audio.
        let wander = 8.0 * ((TAU * 0.7 * t).sin() + (TAU * 1.9 * t + 2.0).sin()) / 2.0;
        let f0 = note * ((50.0 * vib.sin() + wander) / 1200.0).exp2();
        phase += TAU * f0 / SR;
        let mut s = 0.0;
        for h in 1..=24 {
            let hz = f0 * f64::from(h);
            if hz > 7000.0 {
                break;
            }
            let formant = [(700.0, 1.0), (1200.0, 0.7), (2600.0, 0.4)]
                .iter()
                .map(|&(c, a): &(f64, f64)| a * (-0.5 * ((hz - c) / 250.0).powi(2)).exp())
                .sum::<f64>()
                + 0.3;
            s += formant / f64::from(h).sqrt() * (phase * f64::from(h)).sin();
        }
        let edge = ((t - from) / 0.05).min((to - t) / 0.05).clamp(0.0, 1.0);
        *o = (0.12 * s * edge) as f32;
    }
    out
}

/// A one-bar drum loop (kick on the beat, hats between) repeated, and a held bass.
fn backing(seconds: f64) -> (Vec<f32>, Vec<f32>) {
    let n = (seconds * SR) as usize;
    let mut rng = XorShift32::new(7);
    let hat_noise: Vec<f32> = (0..(0.05 * SR) as usize)
        .map(|_| rng.next_bipolar())
        .collect();
    let mut drums = vec![0f32; n];
    let mut bass = vec![0f32; n];
    let beat = 0.5;
    for (i, (d, b)) in drums.iter_mut().zip(bass.iter_mut()).enumerate() {
        let t = i as f64 / SR;
        let tb = t % beat;
        let kick_f = 50.0 + 60.0 * (-tb / 0.03).exp();
        let kick = 0.6 * (-tb / 0.12).exp() * (TAU * kick_f * tb).sin();
        let th = (t + beat / 2.0) % beat;
        let k = (th * SR) as usize;
        let hat = if k + 1 < hat_noise.len() {
            0.25 * (-th / 0.015).exp() as f32 * (hat_noise[k + 1] - hat_noise[k])
        } else {
            0.0
        };
        *d = kick as f32 + hat;
        let bf = [55.0, 55.0, 49.0, 65.4][(t / 2.0) as usize % 4];
        *b = (0.2 * (TAU * bf * t).sin() + 0.08 * (TAU * 2.0 * bf * t).sin()) as f32;
    }
    (drums, bass)
}

fn song() -> (Planar, Vec<f32>) {
    let secs = 10.0;
    let v = voice(secs, 1.0, 9.0);
    let (d, b) = backing(secs);
    let left: Vec<f32> = (0..v.len()).map(|i| v[i] + d[i] + b[i]).collect();
    (vec![left.clone(), left], v)
}

fn analyse(audio: &Planar, opts: &LayerOptions) -> LayerAnalysis {
    let mut job = Job::new();
    analyse_layers(audio, SR, opts, &mut job).unwrap_or_else(|e| panic!("analysis failed: {e:?}"))
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn max_err(a: &[f32], b: &[f32]) -> f32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f32::max)
}

#[test]
fn finds_voice_drums_bass_and_the_rest() {
    let (audio, _) = song();
    let a = analyse(&audio, &LayerOptions::default());
    let names: Vec<(&str, f32, LayerKind)> = a
        .layers
        .iter()
        .map(|l| (l.name.as_str(), l.median_f0, l.kind))
        .collect();
    assert_eq!(
        a.layers.last().map(|l| l.name.as_str()),
        Some("Everything else"),
        "{names:?}"
    );
    let vocals = a
        .layers
        .iter()
        .filter(|l| l.kind == LayerKind::Vocal)
        .count();
    assert_eq!(vocals, 1, "{names:?}");
    assert_eq!(a.layers[0].role, "Lead");
    assert!(
        (180.0..280.0).contains(&a.layers[0].median_f0),
        "{}",
        a.layers[0].median_f0
    );
    assert!(
        a.layers.iter().any(|l| l.kind == LayerKind::Bass),
        "{names:?}"
    );
    assert!(a.layers.iter().any(|l| l.instrument == "Kick"), "{names:?}");
    assert!(a.summary.starts_with("1 voice"), "{}", a.summary);
    assert!(tag_layers(&a).is_empty(), "{names:?}");
    for l in &a.layers {
        assert_eq!(l.mask.len(), a.frames * a.rows);
    }
}

/// A single 220 Hz tone (steady, and pulsed twice a second) is one sound: Quick analysis must
/// not name a bass, or keys and guitar side by side, for it (it once found five layers on a tone).
#[test]
fn a_single_tone_is_not_a_band() {
    let n = (8.0 * SR) as usize;
    for pulsed in [false, true] {
        let x: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                let env = if pulsed {
                    (-(t % 0.5) * 6.0).exp()
                } else {
                    1.0
                };
                let tone: f64 = (1..=6)
                    .map(|h| (TAU * 220.0 * f64::from(h) * t).sin() / f64::from(h))
                    .sum();
                (0.2 * env * tone) as f32
            })
            .collect();
        let a = analyse(&vec![x.clone(), x], &LayerOptions::default());
        let names: Vec<&str> = a.layers.iter().map(|l| l.name.as_str()).collect();
        assert!(
            !a.layers.iter().any(|l| l.kind == LayerKind::Bass),
            "pulsed {pulsed}: {names:?}"
        );
        let instruments = a
            .layers
            .iter()
            .filter(|l| l.kind == LayerKind::Instrument)
            .count();
        assert!(instruments <= 1, "pulsed {pulsed}: {names:?}");
        if !pulsed {
            assert!(
                !a.layers.iter().any(|l| l.kind == LayerKind::Drums),
                "steady: {names:?}"
            );
        }
    }
}

#[test]
fn masks_never_claim_more_than_the_cell() {
    let (audio, _) = song();
    let a = analyse(&audio, &LayerOptions::default());
    for i in 0..a.frames * a.rows {
        let sum: u32 = a.layers.iter().map(|l| u32::from(l.mask[i])).sum();
        // Each mask is rounded on its own, so the sum may pass 255 by a step per layer.
        assert!(sum <= 255 + a.layers.len() as u32, "cell {i}: {sum}");
        assert!(sum >= 255, "cell {i}: {sum}");
    }
}

#[test]
fn unity_gains_give_back_the_input_and_zero_gains_silence_it() {
    let (audio, _) = song();
    let a = analyse(&audio, &LayerOptions::default());
    let mut job = Job::new();
    let same = apply_layer_gains(&audio, 0, &a, &[], &mut job).unwrap_or_default();
    for (o, i) in same.iter().zip(&audio) {
        assert!(max_err(o, i) < 1e-3, "{}", max_err(o, i));
    }
    let zeros = vec![0.0; a.layers.len()];
    let silent = apply_layer_gains(&audio, 0, &a, &zeros, &mut job).unwrap_or_default();
    assert!(
        rms(&silent[0]) < 0.02 * rms(&audio[0]),
        "{} vs {}",
        rms(&silent[0]),
        rms(&audio[0])
    );
}

#[test]
fn muting_the_voice_removes_mostly_the_voice() {
    let (audio, voice) = song();
    let a = analyse(&audio, &LayerOptions::default());
    let v = a
        .layers
        .iter()
        .position(|l| l.kind == LayerKind::Vocal)
        .unwrap_or(0);
    let mut gains = vec![1.0; a.layers.len()];
    gains[v] = 0.0;
    let mut job = Job::new();
    let muted = apply_layer_gains(&audio, 0, &a, &gains, &mut job).unwrap_or_default();
    let removed: Vec<f32> = audio[0].iter().zip(&muted[0]).map(|(x, y)| x - y).collect();
    // What was taken out is mostly the voice, and most of the voice was taken out.
    let dot: f32 = removed.iter().zip(&voice).map(|(x, y)| x * y).sum();
    let corr = dot / (rms(&removed) * rms(&voice) * removed.len() as f32).max(1e-12);
    assert!(corr > 0.7, "correlation {corr}");
    assert!(
        rms(&removed) > 0.5 * rms(&voice),
        "{} vs {}",
        rms(&removed),
        rms(&voice)
    );
}

#[test]
fn parts_mix_to_the_same_rebalance() {
    let (audio, _) = song();
    let a = analyse(&audio, &LayerOptions::default());
    let mut job = Job::new();
    let parts = render_layer_parts(&audio, 0, &a, &mut job).unwrap_or_default();
    assert_eq!(parts.parts.len(), a.layers.len());
    let mut gains = vec![1.0; a.layers.len()];
    gains[0] = 0.25;
    if gains.len() > 2 {
        gains[2] = 0.0;
    }
    let direct = apply_layer_gains(&audio, 0, &a, &gains, &mut job).unwrap_or_default();
    let mixed = mix_layer_parts(&parts, &gains);
    for (x, y) in direct.iter().zip(&mixed) {
        assert!(max_err(x, y) < 1e-4, "{}", max_err(x, y));
    }
}

#[test]
fn a_region_render_matches_the_whole_file_render() {
    let (audio, _) = song();
    let a = analyse(&audio, &LayerOptions::default());
    let mut gains = vec![1.0; a.layers.len()];
    gains[0] = 0.0;
    let mut job = Job::new();
    let whole = apply_layer_gains(&audio, 0, &a, &gains, &mut job).unwrap_or_default();
    let hop = a.layout.hop();
    let (start, len) = (40 * hop, 60 * hop);
    let region: Planar = audio
        .iter()
        .map(|c| c[start..start + len].to_vec())
        .collect();
    let part = apply_layer_gains(&region, start, &a, &gains, &mut job).unwrap_or_default();
    // Away from the region edges, where the STFT sees the same audio, the renders agree.
    let edge = a.layout.size();
    let err = max_err(
        &part[0][edge..len - edge],
        &whole[0][start + edge..start + len - edge],
    );
    assert!(err < 1e-3, "{err}");
}

#[test]
fn notes_follow_the_sung_melody() {
    let (audio, _) = song();
    let a = analyse(&audio, &LayerOptions::default());
    let sung: Vec<&LayerNote> = a.notes.iter().filter(|n| n.layer == Some(0)).collect();
    assert!(sung.len() >= 4, "{} notes", sung.len());
    for n in &sung {
        let hz = hz_of_cents(n.median_cents);
        assert!((180.0..290.0).contains(&hz), "{hz}");
        assert_eq!(n.cents.len(), n.level_db.len());
    }
    let starts: Vec<usize> = a.notes.iter().map(|n| n.start_frame).collect();
    assert!(starts.windows(2).all(|w| w[0] <= w[1]));
}

#[test]
fn unity_gain_map_is_one_everywhere() {
    let (audio, _) = song();
    let a = analyse(&audio, &LayerOptions::default());
    for &(t, hz) in &[(0.5, 60.0), (3.3, 440.0), (7.9, 2500.0), (9.5, 9000.0)] {
        let g = a.gain_at(&[], t, hz);
        assert!((g - 1.0).abs() < 0.03, "{t} s {hz} Hz: {g}");
    }
    assert!(a.mask_at(a.layers.len(), 1.0, 440.0).abs() < 1e-9);
    let f = a.seconds_to_frame(4.2);
    assert!((a.frame_seconds(f) - 4.2).abs() < 1e-9);
    assert!((a.hz_for_row(a.row_for_hz(1234.0)) - 1234.0).abs() < 1e-6);
}

#[test]
fn without_instrument_layers_only_voices_and_the_rest_remain() {
    let (audio, _) = song();
    let opts = LayerOptions {
        instrument_layers: false,
        ..LayerOptions::default()
    };
    let a = analyse(&audio, &opts);
    assert!(
        a.layers
            .iter()
            .all(|l| matches!(l.kind, LayerKind::Vocal | LayerKind::Music))
    );
    assert_eq!(a.summary, "1 voice");
}

#[test]
fn a_drum_stem_has_no_bass_or_music_layers() {
    let (drums, _) = backing(6.0);
    let audio = vec![drums];
    let opts = LayerOptions {
        isolated_stem: true,
        drum_stem: true,
        ..LayerOptions::default()
    };
    let a = analyse(&audio, &opts);
    assert!(a.layers.iter().any(|l| l.kind == LayerKind::Drums));
    assert!(
        a.layers
            .iter()
            .all(|l| !matches!(l.kind, LayerKind::Bass | LayerKind::Instrument))
    );
}

#[test]
fn short_and_empty_input_give_no_layers() {
    let a = analyse(&vec![vec![0.0; 100]], &LayerOptions::default());
    assert!(a.layers.is_empty());
    assert_eq!(a.summary, "0 voices");
    let a = analyse(&Vec::new(), &LayerOptions::default());
    assert!(a.layers.is_empty());
    let mut job = Job::new();
    let x = vec![vec![0.5f32; 64]];
    assert_eq!(
        apply_layer_gains(&x, 0, &a, &[0.0], &mut job).unwrap_or_default(),
        x
    );
}

#[test]
fn cancel_stops_the_analysis() {
    let (audio, _) = song();
    let flag = AtomicBool::new(true);
    let mut job = Job::new().with_cancel(&flag);
    let r = analyse_layers(&audio, SR, &LayerOptions::default(), &mut job);
    assert!(matches!(r, Err(SpectralError::Cancelled)));
}

#[test]
fn hits_are_found_on_a_pulse_train() {
    let mut act = vec![0.01f32; 200];
    for p in (10..200).step_by(20) {
        for k in 0..6 {
            if p + k < act.len() {
                act[p + k] = 1.0 * 0.6f32.powi(k as i32);
            }
        }
    }
    let hits = find_hits(&act, 50.0, 0.25);
    assert_eq!(hits.len(), 10);
    assert!(hits.iter().all(|h| h.onset <= h.peak && h.peak <= h.end));
    assert!(hits.iter().all(|h| h.decay < 0.5));
}

#[test]
fn factorisation_rebuilds_two_alternating_patterns() {
    let (frames, rows, k) = (60, 16, 2);
    let a: Vec<f32> = (0..rows).map(|r| if r < 8 { 1.0 } else { 0.05 }).collect();
    let b: Vec<f32> = (0..rows).map(|r| if r >= 8 { 1.0 } else { 0.05 }).collect();
    let mut v = vec![0f32; frames * rows];
    for f in 0..frames {
        let (ga, gb) = if f % 2 == 0 { (2.0, 0.1) } else { (0.1, 3.0) };
        for r in 0..rows {
            v[f * rows + r] = ga * a[r] + gb * b[r];
        }
    }
    let mut w: Vec<f32> = (0..rows * k).map(|i| 0.5 + 0.1 * (i % 3) as f32).collect();
    let h = nmf_kl(&v, frames, rows, &mut w, k, 80, 1, 40, 0.0);
    let mut err = 0f32;
    let mut total = 0f32;
    for f in 0..frames {
        for r in 0..rows {
            let x: f32 = (0..k).map(|c| w[r * k + c] * h[c * frames + f]).sum();
            err += (x - v[f * rows + r]).abs();
            total += v[f * rows + r];
        }
    }
    assert!(err / total < 0.05, "relative error {}", err / total);
    for c in 0..k {
        let s: f32 = (0..rows).map(|r| w[r * k + c]).sum();
        assert!((s - 1.0).abs() < 1e-3);
    }
}

/// Harmonic tone of `midi` from `from` to `to` seconds.
fn tone(n: usize, midi: f64, from: f64, to: f64, amp: f64) -> Vec<f32> {
    let f0 = 440.0 * ((midi - 69.0) / 12.0).exp2();
    (0..n)
        .map(|i| {
            let t = i as f64 / SR;
            if t < from || t >= to {
                return 0.0;
            }
            let edge = ((t - from) / 0.01).min((to - t) / 0.01).clamp(0.0, 1.0);
            let s: f64 = (1..=8)
                .map(|h| (TAU * f0 * f64::from(h) * t).sin() / f64::from(h))
                .sum();
            (amp * edge * s) as f32
        })
        .collect()
}

#[test]
fn poly_tracker_finds_the_notes_of_two_chords() {
    let n = (2.0 * SR) as usize;
    let chords = [
        (0.0, 1.0, [60.0, 64.0, 67.0]),
        (1.0, 2.0, [65.0, 69.0, 72.0]),
    ];
    let mut mix = vec![0f32; n];
    for (from, to, notes) in chords {
        for m in notes {
            for (x, y) in mix.iter_mut().zip(tone(n, m, from, to, 0.1)) {
                *x += y;
            }
        }
    }
    let audio = vec![mix];
    let grid = analyse(
        &audio,
        &LayerOptions {
            poly_notes: false,
            ..LayerOptions::default()
        },
    );
    let mut job = Job::new();
    let notes =
        track_poly_notes(&audio, &grid, &PolyNoteOptions::default(), &mut job).unwrap_or_default();
    let midi: Vec<f32> = notes
        .iter()
        .map(|n| (n.median_cents - note_cents(440.0)) / 100.0 + 69.0)
        .collect();
    for (from, _, chord) in chords {
        for m in chord {
            let found = notes.iter().zip(&midi).any(|(n, &x)| {
                let t = grid.frame_seconds(n.start_frame as f64);
                (x - m as f32).abs() < 0.5 && (t - from).abs() < 0.15
            });
            assert!(found, "midi {m} at {from} s missing: {midi:?}");
        }
    }
    assert!(notes.len() <= 8, "{midi:?}");
}

#[test]
fn duplicates_and_dominant_layers() {
    let a = LayerNote {
        layer: None,
        start_frame: 10,
        cents: vec![note_cents(220.0); 20],
        level_db: vec![-20.0; 20],
        median_cents: note_cents(220.0),
    };
    let mut b = a.clone();
    b.median_cents = note_cents(440.0);
    assert!(!notes_duplicate(&a, &b, false));
    assert!(notes_duplicate(&a, &b, true));
    b.start_frame = 25;
    assert!(!notes_duplicate(&a, &b, true));

    let (audio, _) = song();
    let g = analyse(&audio, &LayerOptions::default());
    let v = g.layers.iter().position(|l| l.kind == LayerKind::Vocal);
    let sung = g.notes.iter().find(|n| n.layer.is_some() && n.layer == v);
    if let (Some(v), Some(n)) = (v, sung) {
        let (best, share) = dominant_layer_of(n, &g, None).unwrap_or((usize::MAX, 0.0));
        assert_eq!(best, v);
        assert!(share > 0.5, "{share}");
        let other = g.layers.len() - 1;
        assert_eq!(
            dominant_layer_of(n, &g, Some(&[other])).map(|x| x.0),
            Some(other)
        );
    } else {
        panic!("no sung note");
    }
}

fn stems_song() -> (Planar, LayerStems) {
    let secs = 8.0;
    let v = voice(secs, 0.5, 7.5);
    let (d, b) = backing(secs);
    let mix: Vec<f32> = (0..v.len()).map(|i| v[i] + d[i] + b[i]).collect();
    let stems = LayerStems {
        stems: vec![
            ("Vocals".into(), Arc::new(vec![v])),
            ("drums".into(), Arc::new(vec![d])),
            ("bass".into(), Arc::new(vec![b])),
            ("piano".into(), Arc::new(vec![vec![0.0; mix.len()]])),
        ],
        ..LayerStems::default()
    };
    (vec![mix], stems)
}

#[test]
fn stems_become_layers() {
    let (mix, stems) = stems_song();
    let mut job = Job::new();
    let a = analyse_layers_from_stems(&mix, SR, &stems, &LayerOptions::default(), &mut job)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let names: Vec<(&str, &str)> = a
        .layers
        .iter()
        .map(|l| (l.name.as_str(), l.detail.as_str()))
        .collect();
    assert_eq!(
        a.layers.last().map(|l| l.name.as_str()),
        Some("Everything else")
    );
    assert!(
        a.layers.iter().any(|l| l.kind == LayerKind::Vocal),
        "{names:?}"
    );
    assert!(
        a.layers.iter().any(|l| l.kind == LayerKind::Drums),
        "{names:?}"
    );
    let bass = a.layers.iter().position(|l| l.name == "Bass");
    assert!(bass.is_some(), "{names:?}");
    // The silent piano stem is ignored.
    assert!(
        a.layers.iter().all(|l| l.instrument != "Piano"),
        "{names:?}"
    );
    assert!(
        a.layers[..a.layers.len() - 1]
            .iter()
            .all(|l| l.detail.ends_with("AI stems")),
        "{names:?}"
    );
    assert!(a.summary.ends_with("(AI stems)"), "{}", a.summary);
    assert!(a.summary.starts_with("1 voice"), "{}", a.summary);
    for i in 0..a.frames * a.rows {
        let sum: u32 = a.layers.iter().map(|l| u32::from(l.mask[i])).sum();
        assert!(
            (255..=255 + a.layers.len() as u32).contains(&sum),
            "cell {i}: {sum}"
        );
    }
    // Unity gains give back the mix; the bass notes land on the bass layer.
    let same = apply_layer_gains(&mix, 0, &a, &[], &mut job).unwrap_or_default();
    assert!(max_err(&same[0], &mix[0]) < 1e-3);
    let bass_notes: Vec<f32> = a
        .notes
        .iter()
        .filter(|n| n.layer == bass)
        .map(|n| hz_of_cents(n.median_cents) as f32)
        .collect();
    assert!(!bass_notes.is_empty());
    assert!(
        bass_notes.iter().all(|&hz| (45.0..70.0).contains(&hz)),
        "{bass_notes:?}"
    );
}

#[test]
fn kit_stems_replace_the_drum_stem() {
    let (mix, mut stems) = stems_song();
    let n = mix[0].len();
    let kick: Vec<f32> = (0..n)
        .map(|i| {
            let t = (i as f64 / SR) % 0.5;
            (0.6 * (-t / 0.12).exp() * (TAU * 55.0 * t).sin()) as f32
        })
        .collect();
    let mut rng = XorShift32::new(3);
    let hat: Vec<f32> = (0..n)
        .map(|i| {
            let t = (i as f64 / SR + 0.25) % 0.5;
            0.2 * (-t / 0.015).exp() as f32 * rng.next_bipolar()
        })
        .collect();
    stems.stems.push(("kick".into(), Arc::new(vec![kick])));
    stems.stems.push(("hihat".into(), Arc::new(vec![hat])));
    let mut job = Job::new();
    let opts = LayerOptions {
        poly_notes: false,
        ..LayerOptions::default()
    };
    let a = analyse_layers_from_stems(&mix, SR, &stems, &opts, &mut job)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let names: Vec<&str> = a.layers.iter().map(|l| l.name.as_str()).collect();
    assert!(
        names.contains(&"Kick") && names.contains(&"Hi-hat"),
        "{names:?}"
    );
    assert!(!names.iter().any(|n| n.starts_with("Drums")), "{names:?}");
    assert_eq!(
        a.layers
            .iter()
            .filter(|l| l.kind == LayerKind::Drums)
            .count(),
        2
    );
}

/// `audio` times `gain`, as a stem.
fn part_of(audio: &[f32], gain: f32) -> Arc<Planar> {
    Arc::new(vec![audio.iter().map(|x| x * gain).collect()])
}

fn layers_of(mix: &Planar, stems: &LayerStems) -> LayerAnalysis {
    let opts = LayerOptions {
        poly_notes: false,
        ..LayerOptions::default()
    };
    analyse_layers_from_stems(mix, SR, stems, &opts, &mut Job::new())
        .unwrap_or_else(|e| panic!("{e:?}"))
}

fn names_of(a: &LayerAnalysis) -> Vec<&str> {
    a.layers.iter().map(|l| l.name.as_str()).collect()
}

/// A separation has a stem for every instrument it knows and leaves a trace of the song in
/// those the song does not have.
#[test]
fn a_trace_of_the_song_in_the_stem_of_an_absent_instrument_is_no_layer() {
    let (mix, mut stems) = stems_song();
    let before = names_of(&layers_of(&mix, &stems)).join(", ");
    stems.stems.retain(|s| s.0 != "piano");
    for (name, gain) in [("piano", 0.006), ("guitar", 0.003), ("other", 0.004)] {
        stems.stems.push((name.into(), part_of(&mix[0], gain)));
    }
    assert_eq!(names_of(&layers_of(&mix, &stems)).join(", "), before);
}

/// The kit model puts a shadow of the kick into the toms, the stem model one of a violin into
/// the voice. What a stem plays and does not own goes back to where it belongs.
#[test]
fn a_shadow_of_another_sound_goes_back_to_it() {
    let (mix, mut stems) = stems_song();
    let bass = stems.stems[2].1[0].clone();
    stems.stems[2].1 = part_of(&bass, 0.85);
    stems.stems[3] = ("guitar".into(), part_of(&bass, 0.15));
    let a = layers_of(&mix, &stems);
    let names = names_of(&a);
    assert!(!names.contains(&"Guitar"), "{names:?}");
    let i = names.iter().position(|n| *n == "Bass").expect("the bass");
    let stem = &a.stems[a.layers[i].stem.expect("a stem of its own")];
    assert!(max_err(&stem[0], &bass) < 1e-5);
    // The given stem is not written to.
    assert!((stems.stems[2].1[0][1_000] - 0.85 * bass[1_000]).abs() < 1e-6);
}

/// Two stems that play the same are told apart badly, and their layers say so.
#[test]
fn a_layer_is_as_sure_as_the_part_of_its_place_it_owns() {
    let (mix, mut stems) = stems_song();
    let bass = stems.stems[2].1[0].clone();
    let sure = |a: &LayerAnalysis, name: &str| {
        let found = a.layers.iter().find(|l| l.name == name);
        found.map(|l| l.confidence).unwrap_or_default()
    };
    let alone = sure(&layers_of(&mix, &stems), "Bass");
    stems.stems[2].1 = part_of(&bass, 0.5);
    stems.stems[3] = ("guitar".into(), part_of(&bass, 0.5));
    let a = layers_of(&mix, &stems);
    let (low, guitar) = (sure(&a, "Bass"), sure(&a, "Guitar"));
    assert!(alone > 0.75, "alone {alone}");
    assert!((0.4..0.65).contains(&low), "shared {low}");
    assert!((0.4..0.65).contains(&guitar), "shared {guitar}");
}

/// The drum model's own four parts: its cymbals hold the hats, its toms all other hits.
#[test]
fn cymbals_without_hats_of_their_own_are_named_for_both() {
    let (mix, mut stems) = stems_song();
    let drums = stems.stems[1].1[0].clone();
    stems.stems[1] = ("cymbals".into(), Arc::new(vec![drums.clone()]));
    let names = names_of(&layers_of(&mix, &stems)).join(", ");
    assert!(names.contains("Hi-hat & cymbals"), "{names}");
    stems.stems[3] = ("hihat".into(), part_of(&drums, 0.8));
    let names = names_of(&layers_of(&mix, &stems)).join(", ");
    assert!(names.contains("Hi-hat, Cymbals"), "{names}");
}

#[test]
fn stems_cancel_and_empty_input() {
    let (mix, stems) = stems_song();
    let flag = AtomicBool::new(true);
    let mut job = Job::new().with_cancel(&flag);
    let r = analyse_layers_from_stems(&mix, SR, &stems, &LayerOptions::default(), &mut job);
    assert!(matches!(r, Err(SpectralError::Cancelled)));
    let mut job = Job::new();
    let a = analyse_layers_from_stems(
        &[vec![0.0; 10]],
        SR,
        &stems,
        &LayerOptions::default(),
        &mut job,
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(a.layers.is_empty());
}

/// Power of `hz` in `x[from..to]` (seconds), Hann-weighted single-bin DFT, dB.
fn band_db(x: &[f32], hz: f64, from: f64, to: f64) -> f32 {
    let (a, b) = ((from * SR) as usize, (to * SR) as usize);
    let n = (b - a) as f64;
    let (mut re, mut im) = (0f64, 0f64);
    for (i, &v) in x[a..b].iter().enumerate() {
        let w = 0.5 - 0.5 * (TAU * i as f64 / n).cos();
        let ph = TAU * hz * (a + i) as f64 / SR;
        re += f64::from(v) * w * ph.cos();
        im -= f64::from(v) * w * ph.sin();
    }
    (10.0 * ((re * re + im * im) / (n * n)).max(1e-30).log10()) as f32
}

/// A steady harmonic tone and a hand-made note over `note_from..note_to` on its grid.
fn steady(
    hz: f64,
    from: f64,
    to: f64,
    note_from: f64,
    note_to: f64,
    right: f32,
) -> (Planar, LayerAnalysis, LayerNote) {
    let n = (2.0 * SR) as usize;
    let midi = 69.0 + 12.0 * (hz / 440.0).log2();
    let left = tone(n, midi, from, to, 0.2);
    let audio = vec![left.clone(), left.iter().map(|x| x * right).collect()];
    let grid = analyse(
        &audio,
        &LayerOptions {
            instrument_layers: false,
            poly_notes: false,
            ..LayerOptions::default()
        },
    );
    let start = grid.seconds_to_frame(note_from).round() as usize;
    let end = grid.seconds_to_frame(note_to).round() as usize;
    let note = LayerNote {
        layer: None,
        start_frame: start,
        cents: vec![note_cents(hz); end - start],
        level_db: vec![-20.0; end - start],
        median_cents: note_cents(hz),
    };
    (audio, grid, note)
}

fn render(audio: &Planar, grid: &LayerAnalysis, note: &LayerNote, edit: NoteEdit) -> Planar {
    let mut job = Job::new();
    render_note_edits(
        audio,
        grid,
        std::slice::from_ref(note),
        &[(0, edit)],
        &mut job,
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

#[test]
fn identity_edits_leave_the_audio_alone() {
    let (audio, grid, note) = steady(220.0, 0.0, 2.0, 0.5, 1.5, 1.0);
    let edit = NoteEdit {
        vibrato_rate_hz: 7.0,
        ..NoteEdit::default()
    };
    assert!(edit.is_identity());
    assert_eq!(render(&audio, &grid, &note, edit), audio);
    let mut job = Job::new();
    let out = render_note_edits(
        &audio,
        &grid,
        &[],
        &[(
            3,
            NoteEdit {
                deleted: true,
                ..NoteEdit::default()
            },
        )],
        &mut job,
    )
    .unwrap_or_default();
    assert_eq!(out, audio);
}

#[test]
fn deleting_a_note_removes_it_and_nothing_else() {
    let (audio, grid, note) = steady(220.0, 0.0, 2.0, 0.6, 1.4, 1.0);
    let out = render(
        &audio,
        &grid,
        &note,
        NoteEdit {
            deleted: true,
            ..NoteEdit::default()
        },
    );
    let before = band_db(&audio[0], 220.0, 0.8, 1.2);
    let after = band_db(&out[0], 220.0, 0.8, 1.2);
    assert!(before - after > 20.0, "{before} -> {after}");
    // Well away from the note the audio is untouched.
    let edge = (0.25 * SR) as usize;
    let err = max_err(&out[0][..edge], &audio[0][..edge]);
    assert!(err < 1e-4, "{err}");
}

#[test]
fn a_level_change_alone_keeps_pitch_and_scales_the_note() {
    let (audio, grid, note) = steady(220.0, 0.0, 2.0, 0.5, 1.5, 1.0);
    let out = render(
        &audio,
        &grid,
        &note,
        NoteEdit {
            gain_db: -6.0,
            ..NoteEdit::default()
        },
    );
    let before = band_db(&audio[0], 220.0, 0.8, 1.2);
    let after = band_db(&out[0], 220.0, 0.8, 1.2);
    assert!((before - after - 6.0).abs() < 1.5, "{before} -> {after}");
    let third_before = band_db(&audio[0], 660.0, 0.8, 1.2);
    let third_after = band_db(&out[0], 660.0, 0.8, 1.2);
    assert!(
        (third_before - third_after - 6.0).abs() < 1.5,
        "{third_before} -> {third_after}"
    );
}

#[test]
fn transposing_moves_the_note_and_keeps_its_place() {
    let (audio, grid, note) = steady(220.0, 0.0, 2.0, 0.5, 1.5, 0.3);
    let out = render(
        &audio,
        &grid,
        &note,
        NoteEdit {
            pitch_cents: 300.0,
            ..NoteEdit::default()
        },
    );
    let new_hz = 220.0 * 0.25f64.exp2();
    let old_before = band_db(&audio[0], 220.0, 0.8, 1.2);
    let old_after = band_db(&out[0], 220.0, 0.8, 1.2);
    let new_after = band_db(&out[0], new_hz, 0.8, 1.2);
    assert!(old_before - old_after > 15.0, "{old_before} -> {old_after}");
    assert!(
        (new_after - old_before).abs() < 3.0,
        "{old_before} vs {new_after}"
    );
    // The quiet right channel stays about 10 dB below the left.
    let right = band_db(&out[1], new_hz, 0.8, 1.2);
    let expect = 20.0 * 0.3f32.log10();
    assert!(
        (right - new_after - expect).abs() < 1.0,
        "{} vs {expect}",
        right - new_after
    );
}

#[test]
fn shifting_in_time_moves_the_note() {
    let (audio, grid, note) = steady(220.0, 0.5, 1.3, 0.5, 1.3, 1.0);
    let out = render(
        &audio,
        &grid,
        &note,
        NoteEdit {
            time_shift: 0.4,
            ..NoteEdit::default()
        },
    );
    let early = band_db(&out[0], 220.0, 0.55, 0.85);
    let late = band_db(&out[0], 220.0, 1.35, 1.65);
    let orig = band_db(&audio[0], 220.0, 0.55, 0.85);
    assert!(orig - early > 15.0, "{orig} -> {early}");
    assert!((late - orig).abs() < 3.0, "{orig} vs {late}");
}

#[test]
fn the_edited_curve_scales_vibrato_flattens_drift_and_keeps_gaps() {
    let fr = 50.0;
    let n = 150;
    let median = note_cents(220.0);
    let cents: Vec<f32> = (0..n)
        .map(|i| {
            if (60..63).contains(&i) {
                return -1.0;
            }
            let t = i as f64 / fr;
            median + 60.0 * (t as f32 - 1.5) + 40.0 * (TAU * 5.5 * t).sin() as f32
        })
        .collect();
    let note = LayerNote {
        layer: None,
        start_frame: 0,
        cents,
        level_db: vec![-20.0; n],
        median_cents: median,
    };
    let flat = edited_curve(
        &note,
        fr,
        &NoteEdit {
            vibrato_scale: 0.0,
            drift_flatten: 1.0,
            pitch_cents: 100.0,
            ..NoteEdit::default()
        },
    );
    assert!(flat[61] < 0.0);
    for (i, &c) in flat.iter().enumerate() {
        if (15..n - 15).contains(&i) && c > 0.0 {
            assert!(
                (c - median - 100.0).abs() < 6.0,
                "frame {i}: {}",
                c - median - 100.0
            );
        }
    }
    let same = edited_curve(&note, fr, &NoteEdit::default());
    for (a, b) in same.iter().zip(&note.cents) {
        assert!((a - b).abs() < 1e-3);
    }
    let deeper = edited_curve(
        &note,
        fr,
        &NoteEdit {
            vibrato_add_cents: 40.0,
            ..NoteEdit::default()
        },
    );
    let swing = |v: &[f32]| {
        let d: Vec<f32> = v
            .iter()
            .zip(&note.cents)
            .skip(20)
            .take(30)
            .map(|(a, b)| a - b)
            .collect();
        d.iter().copied().fold(f32::MIN, f32::max) - d.iter().copied().fold(f32::MAX, f32::min)
    };
    // The added vibrato has the requested depth on both sides.
    assert!((swing(&deeper) - 80.0).abs() < 8.0, "{}", swing(&deeper));
}

/// `base` with `sound` added at each of `times` (seconds); also returns the added part.
fn drop_in(base: &[f32], sound: &[f32], times: &[f64]) -> (Planar, Vec<f32>) {
    let mut added = vec![0f32; base.len()];
    for &t in times {
        let at = (t * SR) as usize;
        for (o, s) in added[at..].iter_mut().zip(sound) {
            *o += s;
        }
    }
    let mix: Vec<f32> = base.iter().zip(&added).map(|(x, y)| x + y).collect();
    (vec![mix.clone(), mix], added)
}

fn tag_layers(a: &LayerAnalysis) -> Vec<usize> {
    (0..a.layers.len())
        .filter(|&i| a.layers[i].kind == LayerKind::Tag)
        .collect()
}

/// The backing with a sung one-second chop dropped in three times; also returns the chop
/// part and where each copy sounds (seconds).
fn chop_song() -> (Planar, Vec<f32>, [f64; 3]) {
    let (d, b) = backing(10.0);
    let base: Vec<f32> = d.iter().zip(&b).map(|(x, y)| x + y).collect();
    let chop = voice(1.0, 0.05, 0.95);
    let times = [1.0, 4.4, 7.9];
    let (audio, added) = drop_in(&base, &chop, &times);
    (audio, added, times.map(|t| t + 0.05))
}

#[test]
fn a_repeated_vocal_chop_is_a_tag_not_a_singer() {
    let (audio, added, heard) = chop_song();
    let a = analyse(&audio, &LayerOptions::default());
    let names: Vec<(&str, LayerKind)> =
        a.layers.iter().map(|l| (l.name.as_str(), l.kind)).collect();
    let tags = tag_layers(&a);
    assert_eq!(tags.len(), 1, "{names:?}");
    assert!(
        a.layers.iter().all(|l| l.kind != LayerKind::Vocal),
        "{names:?}"
    );
    let t = &a.layers[tags[0]];
    assert_eq!(t.name, "Repeating sound A");
    assert_eq!(t.role, "Repeat");
    assert_eq!(t.occurrences, 3, "{:?}", t.segments);
    assert!(t.detail.starts_with("Repeats x3"), "{}", t.detail);
    for (seg, &at) in t.segments.iter().zip(&heard) {
        assert!((seg.0 - at).abs() < 0.15, "{:?} vs {heard:?}", t.segments);
        assert!(
            (seg.1 - at - 0.9).abs() < 0.3,
            "{:?} vs {heard:?}",
            t.segments
        );
    }
    assert!(a.summary.ends_with("1 repeating sound"), "{}", a.summary);

    // Muting it takes out mostly the chop, and nothing away from it.
    let mut gains = vec![1.0; a.layers.len()];
    gains[tags[0]] = 0.0;
    let mut job = Job::new();
    let muted = apply_layer_gains(&audio, 0, &a, &gains, &mut job).unwrap_or_default();
    let removed: Vec<f32> = audio[0].iter().zip(&muted[0]).map(|(x, y)| x - y).collect();
    let dot: f32 = removed.iter().zip(&added).map(|(x, y)| x * y).sum();
    let corr = dot / (rms(&removed) * rms(&added) * removed.len() as f32).max(1e-12);
    assert!(corr > 0.7, "correlation {corr}");
    assert!(
        rms(&removed) > 0.5 * rms(&added),
        "{} vs {}",
        rms(&removed),
        rms(&added)
    );
    let (q0, q1) = ((2.5 * SR) as usize, (4.0 * SR) as usize);
    let err = max_err(&muted[0][q0..q1], &audio[0][q0..q1]);
    assert!(err < 1e-3, "{err}");
}

#[test]
fn tags_can_be_switched_off_and_time_text_reads_minutes() {
    let (audio, _, _) = chop_song();
    let a = analyse(
        &audio,
        &LayerOptions {
            detect_tags: false,
            ..LayerOptions::default()
        },
    );
    assert!(tag_layers(&a).is_empty());
    assert_eq!(super::tags::time_text(65.33), "1:05.3");
    assert_eq!(super::tags::time_text(9.96), "0:10.0");
}

#[test]
fn a_sampled_melodic_loop_is_not_a_singer() {
    let secs = 10.0;
    let (d, b) = backing(secs);
    let bar = voice(2.0, 0.0, 2.0);
    let n = d.len();
    let mix: Vec<f32> = (0..n)
        .map(|i| {
            d[i] + b[i]
                + if i >= (SR as usize) / 2 {
                    bar[(i - (SR as usize) / 2) % bar.len()]
                } else {
                    0.0
                }
        })
        .collect();
    let audio = vec![mix.clone(), mix];
    let a = analyse(&audio, &LayerOptions::default());
    let names: Vec<(&str, LayerKind)> =
        a.layers.iter().map(|l| (l.name.as_str(), l.kind)).collect();
    assert!(
        a.layers.iter().all(|l| l.kind != LayerKind::Vocal),
        "{names:?}"
    );
    assert!(tag_layers(&a).is_empty(), "{names:?}");
}

#[test]
fn a_faint_passing_line_is_not_a_singer() {
    // A steady tone: its power is -13.5 dB from end to end.
    let tone: Vec<f32> = (0..(10.0 * SR) as usize)
        .map(|i| (0.3 * (TAU * 440.0 * i as f64 / SR).sin()) as f32)
        .collect();
    let audio = vec![tone.clone(), tone];
    let len = audio[0].len();
    let layout = grid_layout(SR);
    let sp = analyse_spectra(&audio, len, SR, &layout, LAYER_ROWS, &mut Job::new())
        .unwrap_or_else(|e| panic!("{e:?}"));
    // Voices from the start on: share of the time, dB below the audio.
    let passing = |lines: &[(f32, f32)]| {
        let (voices, phrases): (Vec<_>, Vec<_>) = lines
            .iter()
            .enumerate()
            .map(|(i, &(share, below))| {
                let end = (share * sp.frames as f32) as usize;
                let mut track = vec![0f32; sp.frames];
                track[..end].fill(5700.0);
                let phrase = voices::Phrase {
                    end,
                    level_db: -13.5 - below,
                    weight: end as f32,
                    ..voices::Phrase::default()
                };
                let phrases = vec![i];
                (Voice { phrases, track }, phrase)
            })
            .unzip();
        only_passing_voices(&voices, &phrases, &audio, len, &sp)
    };
    assert!(passing(&[(0.1, 18.0)]), "faint and passing");
    assert!(!passing(&[(0.8, 18.0)]), "as faint, but there all along");
    assert!(!passing(&[(0.1, 14.0)]), "short, but in front");
    // The strongest line decides: a faint second voice stays with its lead.
    assert!(!passing(&[(0.1, 18.0), (0.1, 10.0)]));
    assert!(!passing(&[]));
}

#[test]
fn a_short_verse_keeps_its_singer() {
    let v = voice(10.0, 3.0, 6.0);
    let (d, b) = backing(10.0);
    let mix: Vec<f32> = (0..v.len()).map(|i| v[i] + d[i] + b[i]).collect();
    let a = analyse(&vec![mix.clone(), mix], &LayerOptions::default());
    let names: Vec<(&str, LayerKind)> =
        a.layers.iter().map(|l| (l.name.as_str(), l.kind)).collect();
    assert_eq!(
        names.iter().filter(|n| n.1 == LayerKind::Vocal).count(),
        1,
        "{names:?}"
    );
}

/// RMS of `x[from..to]` (seconds), dB.
fn rms_db(x: &[f32], from: f64, to: f64) -> f32 {
    let part = &x[(from * SR) as usize..(to * SR) as usize];
    let energy: f64 = part.iter().map(|v| f64::from(*v) * f64::from(*v)).sum();
    (10.0 * (energy / part.len() as f64).max(1e-30).log10()) as f32
}

/// A sung-like note: 8 harmonics (1/h) or 12 of equal level (`flat`), a vibrato of
/// `depth_cents` at 5.5 Hz around `hz`, and a note
/// whose tracked pitch follows the vibrato `error_cents` off (as a real tracker is).
fn sung(
    hz: f64,
    error_cents: f32,
    depth_cents: f64,
    flat: bool,
) -> (Planar, LayerAnalysis, LayerNote) {
    let n = (2.0 * SR) as usize;
    let f0_at = |t: f64| hz * (depth_cents * (TAU * 5.5 * t).sin() / 1200.0).exp2();
    let partials = if flat { 12 } else { 8 };
    let mut phase = 0f64;
    let left: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f64 / SR;
            phase += TAU * f0_at(t) / SR;
            let edge = ((t - 0.2) / 0.01).min((1.8 - t) / 0.01).clamp(0.0, 1.0);
            let s: f64 = (1..=partials)
                .map(|h| {
                    let weight = if flat { 0.3 } else { 1.0 / f64::from(h) };
                    (phase * f64::from(h)).sin() * weight
                })
                .sum();
            (0.2 * edge * s) as f32
        })
        .collect();
    let audio = vec![left.clone(), left];
    let grid = analyse(
        &audio,
        &LayerOptions {
            instrument_layers: false,
            poly_notes: false,
            ..LayerOptions::default()
        },
    );
    let start = grid.seconds_to_frame(0.3).round() as usize;
    let end = grid.seconds_to_frame(1.7).round() as usize;
    let cents: Vec<f32> = (start..end)
        .map(|f| note_cents(f0_at(grid.frame_seconds(f as f64))) + error_cents)
        .collect();
    let note = LayerNote {
        layer: None,
        start_frame: start,
        median_cents: note_cents(hz) + error_cents,
        level_db: vec![-20.0; cents.len()],
        cents,
    };
    (audio, grid, note)
}

#[test]
fn a_resynthesised_sung_note_keeps_its_level_unmoved_and_transposed() {
    let mut report = String::new();
    let mut worst = 0f32;
    for (hz, depth, flat) in [(220.0, 50.0, false), (330.0, 80.0, true)] {
        let (audio, grid, note) = sung(hz, 15.0, depth, flat);
        let before = rms_db(&audio[0], 0.5, 1.5);
        // Nearly unmoved (a level change too small to hear): the direct partial path.
        let same = render(
            &audio,
            &grid,
            &note,
            NoteEdit {
                gain_db: 0.02,
                ..NoteEdit::default()
            },
        );
        let up = render(
            &audio,
            &grid,
            &note,
            NoteEdit {
                pitch_cents: 200.0,
                ..NoteEdit::default()
            },
        );
        let (same_db, up_db) = (rms_db(&same[0], 0.5, 1.5), rms_db(&up[0], 0.5, 1.5));
        worst = worst
            .max((same_db - before).abs())
            .max((up_db - before).abs());
        report.push_str(&format!(
            "[{hz} Hz ±{depth} c] in {before:.2} dB, 0 st {same_db:.2} dB, +2 st {up_db:.2} dB; "
        ));
    }
    assert!(worst < 1.0, "{report}");
}

fn stems_analysis() -> (Planar, LayerStems, LayerAnalysis) {
    let (mix, stems) = stems_song();
    let a = analyse_layers_from_stems(&mix, SR, &stems, &LayerOptions::default(), &mut Job::new())
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(a.uses_stems(), "{}", a.summary);
    (mix, stems, a)
}

/// The analysis keeps the caller's stem buffers, not copies of them (a 4-minute stereo stem
/// at 44.1 kHz is about 85 MB).
#[test]
fn stem_audio_is_shared_with_the_analysis_not_copied() {
    let (_, stems, a) = stems_analysis();
    assert!(!a.stems.is_empty());
    let copied: usize = a
        .stems
        .iter()
        .filter(|s| !stems.stems.iter().any(|g| Arc::ptr_eq(&g.1, s)))
        .map(|s| s.iter().map(Vec::len).sum::<usize>() * std::mem::size_of::<f32>())
        .sum();
    assert_eq!(copied, 0, "bytes copied");
}

/// The live preview mixes per-layer parts: with stems they add up to the same rebalance as
/// the apply, over the whole file and over a region.
#[test]
fn stem_layer_parts_and_regions_give_the_apply_result() {
    let (mix, _, a) = stems_analysis();
    let mut gains = vec![1.0; a.layers.len()];
    let voice = a
        .layers
        .iter()
        .position(|l| l.kind == LayerKind::Vocal && l.stem.is_some())
        .expect("a voice from the vocal stem");
    gains[voice] = 0.0;
    if let Some(bass) = a.layers.iter().position(|l| l.name == "Bass") {
        gains[bass] = 0.5;
    }
    let mut job = Job::new();
    let direct = apply_layer_gains(&mix, 0, &a, &gains, &mut job).unwrap_or_default();
    let parts = render_layer_parts(&mix, 0, &a, &mut job).unwrap_or_default();
    let mixed = mix_layer_parts(&parts, &gains);
    assert!(max_err(&direct[0], &mixed[0]) < 1e-4);
    let hop = a.layout.hop();
    let (start, len) = (40 * hop, 60 * hop);
    let region: Planar = mix.iter().map(|c| c[start..start + len].to_vec()).collect();
    let part = apply_layer_gains(&region, start, &a, &gains, &mut job).unwrap_or_default();
    let edge = a.layout.size();
    let err = max_err(
        &part[0][edge..len - edge],
        &direct[0][start + edge..start + len - edge],
    );
    assert!(err < 1e-3, "{err}");
}

/// When the audio changed after the analysis (here the voice is already gone), the stems no
/// longer add up to it: muting the voice with its stem would put an inverted voice in.
/// [`LayerAnalysis::drop_stems`] turns the stem pass off, so nothing that is not there is
/// taken out.
#[test]
fn dropped_stems_never_take_out_a_stem_the_audio_no_longer_has() {
    let (mix, stems, mut a) = stems_analysis();
    let voice_audio = &stems.stems[0].1[0];
    let edited: Planar = vec![mix[0].iter().zip(voice_audio).map(|(m, v)| m - v).collect()];
    let voice = a
        .layers
        .iter()
        .position(|l| l.kind == LayerKind::Vocal && l.stem.is_some())
        .expect("a voice from the vocal stem");
    let mut gains = vec![1.0; a.layers.len()];
    gains[voice] = 0.0;
    // How much voice the render puts in, against the voice itself (-1: an inverted voice).
    let voice_in = |out: &Planar| -> f64 {
        let (mut dot, mut vv) = (0f64, 0f64);
        for ((o, e), v) in out[0].iter().zip(&edited[0]).zip(voice_audio.iter()) {
            dot += f64::from(o - e) * f64::from(*v);
            vv += f64::from(*v) * f64::from(*v);
        }
        dot / vv.max(1e-12)
    };
    let mut job = Job::new();
    let stale = apply_layer_gains(&edited, 0, &a, &gains, &mut job).unwrap_or_default();
    assert!(voice_in(&stale) < -0.5, "stale stems: {}", voice_in(&stale));
    a.drop_stems();
    assert!(!a.uses_stems());
    let after = apply_layer_gains(&edited, 0, &a, &gains, &mut job).unwrap_or_default();
    assert!(
        voice_in(&after).abs() < 0.1,
        "dropped: {}",
        voice_in(&after)
    );
    assert!(rms(&after[0]) <= rms(&edited[0]) * 1.01);
}

#[test]
fn an_edit_with_a_number_that_is_not_finite_leaves_the_audio_alone() {
    let (audio, grid, note) = steady(220.0, 0.0, 2.0, 0.6, 1.4, 1.0);
    let whole = NoteEdit::default();
    for bad in [f32::NAN, f32::INFINITY] {
        for edit in [
            NoteEdit {
                pitch_cents: bad,
                ..whole
            },
            NoteEdit {
                formant_semis: bad,
                ..whole
            },
            NoteEdit {
                vibrato_scale: bad,
                ..whole
            },
            NoteEdit {
                vibrato_add_cents: bad,
                ..whole
            },
            NoteEdit {
                vibrato_add_cents: 20.0,
                vibrato_rate_hz: bad,
                ..whole
            },
            NoteEdit {
                drift_flatten: bad,
                ..whole
            },
            NoteEdit {
                gain_db: bad,
                ..whole
            },
            NoteEdit {
                time_shift: f64::from(bad),
                ..whole
            },
        ] {
            let out = render(&audio, &grid, &note, edit);
            assert!(out == audio, "{edit:?}");
        }
    }
    // A deleted note uses none of these numbers and still goes.
    let edit = NoteEdit {
        deleted: true,
        pitch_cents: f32::NAN,
        ..whole
    };
    assert!(render(&audio, &grid, &note, edit) != audio);
}
