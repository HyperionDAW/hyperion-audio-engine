//! A check of HyperION 1.x: a looped, bent and vibrato guitar riff is never taken for a singer. Over drums and bass (the
//! drums drop out for a section) it gives no vocal layer; under the demo singers the female
//! lead and male backing are still found and less than a quarter of the guitar's energy lands
//! in the vocal layers.

use super::*;
use crate::spectral_edit::demo::{DemoParts, demo_band};

/// The guitar loop of that check: an eight-second riff of eight plucked notes (16 partials, fast
/// decay, a soft clip) with bends and vibrato, looped; mono, panned slightly right.
fn guitar_loop(seconds: f64) -> Planar {
    let n = (SR * seconds) as usize;
    let period = (SR * 8.0) as usize;
    let mut riff = vec![0f64; period];
    // (start s, length s, Hz, bend cents, vibrato cents)
    let notes: [(f64, f64, f64, f64, f64); 8] = [
        (0.0, 0.9, 329.63, 0.0, 25.0),
        (1.0, 0.45, 392.0, 200.0, 0.0),
        (1.5, 1.4, 440.0, 0.0, 35.0),
        (3.0, 0.5, 392.0, 0.0, 0.0),
        (3.5, 0.5, 329.63, -100.0, 0.0),
        (4.0, 1.5, 293.66, 200.0, 30.0),
        (5.75, 0.5, 261.63, 0.0, 0.0),
        (6.25, 1.6, 246.94, 100.0, 40.0),
    ];
    for &(start, len, hz, bend, vibrato) in &notes {
        let mut ph = [0f64; 16];
        let s0 = (start * SR) as usize;
        let s1 = period.min(((start + len) * SR) as usize);
        for (i, out) in riff.iter_mut().enumerate().take(s1).skip(s0) {
            let tn = (i - s0) as f64 / SR;
            let mut cents = bend * ((tn - 0.08) / 0.12).clamp(0.0, 1.0);
            if tn > 0.2 {
                cents += vibrato * (TAU * 5.5 * (tn - 0.2)).sin() * ((tn - 0.2) / 0.15).min(1.0);
            }
            let f = hz * (cents / 1200.0).exp2();
            let mut v = 0.0;
            for h in 1..=16usize {
                let hf = f * h as f64;
                if hf >= SR * 0.45 {
                    break;
                }
                ph[h - 1] += hf / SR;
                v += (tn / 0.002).min(1.0) * (-tn * (1.2 + 0.35 * h as f64)).exp()
                    / (h as f64).powf(0.9)
                    * (TAU * ph[h - 1]).sin();
            }
            *out += 0.12 * (2.2 * v).tanh() * ((s1 - i) as f64 / (0.01 * SR)).min(1.0);
        }
    }
    let right: Vec<f32> = (0..n).map(|i| riff[i % period] as f32).collect();
    let left: Vec<f32> = right.iter().map(|v| 0.8 * v).collect();
    vec![left, right]
}

fn add(to: &mut Planar, from: &Planar) {
    for (a, b) in to.iter_mut().zip(from) {
        for (x, y) in a.iter_mut().zip(b) {
            *x += *y;
        }
    }
}

fn poly_off() -> LayerOptions {
    LayerOptions {
        poly_notes: false,
        ..LayerOptions::default()
    }
}

/// #73: the looped guitar over drums and bass (drums out for 16-24 s) is not a voice.
#[test]
fn a_looped_guitar_riff_over_a_beat_is_not_a_voice() {
    let secs = 32.0;
    let parts = DemoParts::KICK | DemoParts::SNARE | DemoParts::HATS | DemoParts::BASS;
    let (mut beat, _) = demo_band(SR, parts, secs);
    let (bass, _) = demo_band(SR, DemoParts::BASS, secs);
    let (a, b) = ((16.0 * SR) as usize, (24.0 * SR) as usize);
    for (ch, lane) in beat.iter_mut().enumerate() {
        lane[a..b].copy_from_slice(&bass[ch][a..b]);
    }
    add(&mut beat, &guitar_loop(secs));
    let an = analyse(&beat, &poly_off());
    let voices: Vec<(&str, f64)> = an
        .layers
        .iter()
        .filter(|l| l.kind == LayerKind::Vocal)
        .map(|l| (l.name.as_str(), l.active_seconds))
        .collect();
    assert!(
        voices.is_empty(),
        "#73 the looped guitar is not a voice: {voices:?} ({})",
        an.summary
    );
}

/// #74-75 with the backing line across the male range (19 to 25 semitones down; 22 above).
#[test]
fn the_singers_keep_the_guitar_out_across_the_male_range() {
    for shift in [-19.0, -20.0, -21.0, -23.0, -24.0, -25.0] {
        eprintln!("backing {shift} semitones down");
        crate::spectral_edit::demo::with_backing_shift(
            shift,
            the_demo_singers_are_found_over_the_guitar_and_keep_it_out,
        );
    }
}

/// #74-75: the same guitar under the demo singers: the female lead and the male backing are
/// still found, and under 25 % of the guitar's energy lands in the vocal layers.
#[test]
fn the_demo_singers_are_found_over_the_guitar_and_keep_it_out() {
    let secs = 20.0;
    let parts = DemoParts::KICK
        | DemoParts::SNARE
        | DemoParts::HATS
        | DemoParts::BASS
        | DemoParts::LEAD
        | DemoParts::BACKING;
    let (mut song, _) = demo_band(SR, parts, secs);
    let guitar = guitar_loop(secs);
    add(&mut song, &guitar);
    let an = analyse(&song, &poly_off());
    let vocal = |ty: &str, role: &str| {
        an.layers
            .iter()
            .position(|l| l.kind == LayerKind::Vocal && l.voice_type == ty && l.role == role)
    };
    assert!(
        vocal("Female", "Lead").is_some() && vocal("Male", "Backing").is_some(),
        "#74 female lead and the backing singer still found: {}",
        an.summary
    );
    let len = song[0].len();
    let gp = super::spectra::row_power(&guitar, len, SR, &an.layout, an.rows, &Job::new())
        .unwrap_or_else(|e| panic!("{e:?}"));
    let (mut in_voice, mut all) = (0.0f64, 1e-20f64);
    for (i, p) in gp.iter().enumerate() {
        let v: u32 = an
            .layers
            .iter()
            .filter(|l| l.kind == LayerKind::Vocal)
            .map(|l| u32::from(l.mask.get(i).copied().unwrap_or(0)))
            .sum();
        in_voice += f64::from(*p) * f64::from(v.min(255)) / 255.0;
        all += f64::from(*p);
    }
    let share = 100.0 * in_voice / all;
    eprintln!("guitar energy in vocal layers {share:.1} %");
    assert!(
        share < 25.0,
        "#75 the guitar stays out of the vocal layers (1.x < 25 %): {share:.1} %"
    );
}
