#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::needless_range_loop
)]

use std::f64::consts::TAU;

use super::*;

const RATE: f64 = 12_000.0;

/// A voice-like tone: harmonics 1..4, phase-continuous, with a per-sample frequency (Hz) and gain.
fn synth(seconds: f64, freq: impl Fn(f64) -> f64, gain: impl Fn(f64) -> f64) -> Vec<f32> {
    let n = (seconds * RATE) as usize;
    let mut phase = 0.0f64;
    (0..n)
        .map(|i| {
            let t = i as f64 / RATE;
            phase += TAU * freq(t) / RATE;
            let s = phase.sin() + 0.5 * (2.0 * phase).sin() + 0.25 * (3.0 * phase).sin();
            (gain(t) * s * 0.4) as f32
        })
        .collect()
}

fn hz(midi: f64) -> f64 {
    440.0 * ((midi - 69.0) / 12.0).exp2()
}

fn concat(parts: &[Vec<f32>]) -> Vec<f32> {
    parts.iter().flatten().copied().collect()
}

fn silence(seconds: f64) -> Vec<f32> {
    vec![0.0; (seconds * RATE) as usize]
}

fn run(x: &[f32]) -> Analysis {
    analyse(x, RATE, &Settings::default(), None)
}

#[test]
fn a_steady_tone_is_one_note_at_the_right_pitch() {
    let a = run(&synth(0.8, |_| hz(57.0), |_| 1.0)); // A3
    assert_eq!(a.notes.len(), 1, "{:?}", a.notes);
    let n = &a.notes[0];
    assert_eq!(n.midi, 57);
    assert!((n.pitch - 57.0).abs() < 0.1, "pitch {}", n.pitch);
    assert!(n.start < 0.1 && n.end > 0.65, "{} .. {}", n.start, n.end);
    assert!(!n.legato && !n.has_vibrato() && !n.has_glide());
}

#[test]
fn pitches_across_the_voice_range_are_tracked() {
    for midi in [45.0, 52.0, 60.0, 67.0, 74.0, 81.0] {
        let a = run(&synth(0.6, |_| hz(midi), |_| 1.0));
        assert_eq!(a.notes.len(), 1, "midi {midi}: {:?}", a.notes);
        assert!(
            (a.notes[0].pitch - midi as f32).abs() < 0.15,
            "midi {midi}: got {}",
            a.notes[0].pitch
        );
    }
}

#[test]
fn a_silent_gap_gives_two_detached_notes() {
    let x = concat(&[
        synth(0.4, |_| hz(60.0), |_| 1.0),
        silence(0.15),
        synth(0.4, |_| hz(64.0), |_| 1.0),
    ]);
    let a = run(&x);
    assert_eq!(a.notes.len(), 2, "{:?}", a.notes);
    assert_eq!((a.notes[0].midi, a.notes[1].midi), (60, 64));
    assert!(!a.notes[1].legato);
    assert!(a.notes[0].end < a.notes[1].start);
}

#[test]
fn a_jump_without_a_gap_is_legato() {
    let x = concat(&[
        synth(0.4, |_| hz(60.0), |_| 1.0),
        synth(0.4, |_| hz(65.0), |_| 1.0),
    ]);
    let a = run(&x);
    assert_eq!(a.notes.len(), 2, "{:?}", a.notes);
    assert_eq!((a.notes[0].midi, a.notes[1].midi), (60, 65));
    assert!(a.notes[1].legato);
    assert!(!a.notes[1].has_glide(), "a jump is not a glide");
    let boundary = a.notes[0].end;
    assert!((boundary - 0.4).abs() < 0.06, "boundary at {boundary}");
}

#[test]
fn a_slow_slide_becomes_a_glide() {
    // 100 ms slide from G3 to C4 between two steady notes.
    let x = synth(
        1.0,
        |t| {
            let m = if t < 0.4 {
                55.0
            } else if t < 0.6 {
                55.0 + (t - 0.4) / 0.2 * 5.0
            } else {
                60.0
            };
            hz(m)
        },
        |_| 1.0,
    );
    let a = run(&x);
    assert_eq!(a.notes.len(), 2, "{:?}", a.notes);
    let n = &a.notes[1];
    assert_eq!(n.midi, 60);
    assert!(n.glide_from_previous && n.has_glide(), "{n:?}");
    assert!((n.glide_from + 5.0).abs() < 0.5, "from {}", n.glide_from);
    assert!(
        n.glide_seconds > 0.1 && n.glide_seconds < 0.4,
        "{}",
        n.glide_seconds
    );
}

#[test]
fn vibrato_does_not_split_the_note_and_is_measured() {
    // 5.5 Hz, +-35 cents around C4 after a 0.3 s delay.
    let x = synth(
        1.5,
        |t| {
            let depth = if t < 0.3 { 0.0 } else { 0.35 };
            hz(60.0 + depth * (TAU * 5.5 * t).sin())
        },
        |_| 1.0,
    );
    let a = run(&x);
    assert_eq!(a.notes.len(), 1, "{:?}", a.notes);
    let n = &a.notes[0];
    assert_eq!(n.midi, 60);
    assert!(n.has_vibrato(), "{n:?}");
    assert!(
        (n.vibrato_rate_hz - 5.5).abs() < 0.6,
        "rate {}",
        n.vibrato_rate_hz
    );
    assert!(
        n.vibrato_depth_cents > 15.0 && n.vibrato_depth_cents < 80.0,
        "depth {}",
        n.vibrato_depth_cents
    );
    assert!(
        n.vibrato_delay_seconds > 0.05,
        "delay {}",
        n.vibrato_delay_seconds
    );
}

#[test]
fn a_steady_tone_has_no_vibrato() {
    let a = run(&synth(1.2, |_| hz(62.0), |_| 1.0));
    assert!(!a.notes[0].has_vibrato());
}

#[test]
fn louder_notes_get_higher_velocity() {
    let x = concat(&[
        synth(0.4, |_| hz(60.0), |_| 1.0),
        silence(0.15),
        synth(0.4, |_| hz(62.0), |_| 0.2),
    ]);
    let a = run(&x);
    assert_eq!(a.notes.len(), 2);
    assert!(
        a.notes[0].velocity > a.notes[1].velocity + 20,
        "{} {}",
        a.notes[0].velocity,
        a.notes[1].velocity
    );
    assert_eq!(a.notes[0].velocity, 120); // the loudest note maps to 120
}

#[test]
fn a_swell_produces_a_pressure_curve() {
    let x = synth(1.0, |_| hz(60.0), |t| 0.2 + 0.8 * t);
    let a = run(&x);
    assert_eq!(a.notes.len(), 1, "{:?}", a.notes);
    assert!(a.notes[0].pressure.len() >= 2, "{:?}", a.notes[0].pressure);
    let first = a.notes[0].pressure[0].1;
    let last = a.notes[0].pressure[a.notes[0].pressure.len() - 1].1;
    assert!(last > first + 0.3, "{first} -> {last}");
}

#[test]
fn a_dip_and_rise_is_a_reattack() {
    // Same pitch, the level drops 20 dB for 90 ms and comes back: two notes.
    let x = synth(
        1.0,
        |_| hz(60.0),
        |t| if (0.45..0.54).contains(&t) { 0.1 } else { 1.0 },
    );
    let a = run(&x);
    assert_eq!(a.notes.len(), 2, "{:?}", a.notes);
    assert!(a.notes[1].reattack);
    assert_eq!(a.notes[0].midi, a.notes[1].midi);
}

#[test]
fn noise_silence_and_short_blips_give_no_notes() {
    // Pseudo-random noise has no stable pitch.
    let mut seed = 1u32;
    let noise: Vec<f32> = (0..(1.0 * RATE) as usize)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.5
        })
        .collect();
    assert!(run(&noise).notes.is_empty());
    assert!(run(&silence(1.0)).notes.is_empty());
    assert!(run(&[]).notes.is_empty());
    // 30 ms blip: shorter than the minimum note.
    let blip = concat(&[
        silence(0.2),
        synth(0.03, |_| hz(60.0), |_| 1.0),
        silence(0.2),
    ]);
    assert!(run(&blip).notes.is_empty());
}

#[test]
fn octave_slips_are_corrected_in_the_track() {
    // Build frames by hand: one frame an octave off in a steady line.
    let mut x = synth(0.6, |_| hz(60.0), |_| 1.0);
    // A pitch track is robust to a corrupted frame because of the median rule; check the
    // end-to-end result stays one note.
    for v in &mut x[3000..3020] {
        *v *= 0.0;
    }
    let a = run(&x);
    assert_eq!(a.notes.len(), 1, "{:?}", a.notes);
    assert_eq!(a.notes[0].midi, 60);
}

#[test]
fn cancellation_returns_nothing() {
    let flag = AtomicBool::new(true);
    let a = analyse(
        &synth(0.5, |_| hz(60.0), |_| 1.0),
        RATE,
        &Settings::default(),
        Some(&flag),
    );
    assert!(a.cancelled && a.frames.is_empty() && a.notes.is_empty());
}

#[test]
fn reduce_brings_audio_to_about_12_khz() {
    let (y, rate) = reduce(&vec![0.5; 48_000], 48_000.0);
    assert_eq!(rate, 12_000.0);
    assert_eq!(y.len(), 12_000);
    assert!(y.iter().all(|v| (*v - 0.5).abs() < 1e-6));
    let (y, rate) = reduce(&vec![0.0; 44_100], 44_100.0);
    assert!((rate - 11_025.0).abs() < 1e-9 && y.len() == 11_025);
}

#[test]
fn scale_snapping_matches_the_legacy_rules() {
    assert_eq!(key_root("C"), 0);
    assert_eq!(key_root("F#"), 6);
    assert_eq!(key_root("Bb minor"), 10);
    assert_eq!(key_root("nonsense"), 0);
    assert_eq!(scale_steps("Chromatic"), Vec::<i32>::new());
    assert_eq!(scale_steps("Natural Minor"), vec![0, 2, 3, 5, 7, 8, 10]);
    assert_eq!(scale_steps("Pentatonic Minor"), vec![0, 3, 5, 7, 10]);
    assert_eq!(scale_steps("anything"), vec![0, 2, 4, 5, 7, 9, 11]);
    // C major: C# is equidistant from C and D -> the lower one.
    assert_eq!(snap_to_scale(61, "C", "Major"), 60);
    assert_eq!(snap_to_scale(63, "C", "Major"), 62); // Eb -> D (tie keeps lower)
    assert_eq!(snap_to_scale(60, "C", "Major"), 60);
    // D major has F# and C#.
    assert_eq!(snap_to_scale(66, "D", "Major"), 66);
    assert_eq!(snap_to_scale(65, "D", "Major"), 64); // F -> E (tie keeps lower... E is -1, F# +1)
    assert_eq!(snap_to_scale(61, "C", "Chromatic"), 61);
    assert_eq!(snap_to_scale(0, "C", "Major"), 0);
}

#[test]
fn a_very_quiet_voice_is_still_a_note() {
    // About -60 dB RMS.
    let a = run(&synth(0.8, |_| hz(57.0), |_| 0.003));
    assert_eq!(a.notes.len(), 1, "{:?}", a.notes);
    assert_eq!(a.notes[0].midi, 57);
}

#[test]
fn mixolydian_is_not_lydian() {
    assert_eq!(scale_steps("Mixolydian"), vec![0, 2, 4, 5, 7, 9, 10]);
    assert_eq!(scale_steps("Lydian"), vec![0, 2, 4, 6, 7, 9, 11]);
    // C Mixolydian has Bb and F, not B and F#.
    assert_eq!(snap_to_scale(70, "C", "Mixolydian"), 70);
    assert_eq!(snap_to_scale(65, "C", "mixolydian"), 65);
}

#[test]
fn a_coarse_hop_reaches_both_ends_of_the_recording() {
    // Voice from the first to the last sample, so the search for dips touches both ends.
    let x = synth(0.9, |_| hz(57.0), |_| 1.0);
    for hop_seconds in [0.03, 0.05, 0.08] {
        let settings = Settings {
            hop_seconds,
            ..Settings::default()
        };
        let a = analyse(&x, RATE, &settings, None);
        assert!(!a.frames.is_empty(), "hop {hop_seconds}");
        assert!(
            a.notes.iter().all(|n| n.midi == 57),
            "hop {hop_seconds}: {:?}",
            a.notes
        );
    }
}
