use super::*;
use crate::{Dither, EncoderConfig, EncoderOptions, FileFormat, Metadata, SampleEncoding};

fn sine(rate: f64, hz: f64, amp: f32, seconds: f64) -> Vec<f32> {
    (0..(rate * seconds) as usize)
        .map(|i| amp * (std::f64::consts::TAU * hz * i as f64 / rate).sin() as f32)
        .collect()
}

fn db(x: f32) -> f32 {
    10f32.powf(x / 20.0)
}

#[test]
fn stereo_997hz_minus_23_dbfs_reads_minus_23_lufs() {
    // EBU Tech 3341 case 1: stereo 997 Hz sine at -23 dBFS = -23.0 LUFS.
    let s = sine(48_000.0, 997.0, db(-23.0), 20.0);
    let r = analyse(&[&s, &s], 48_000.0);
    assert!((r.integrated_lufs + 23.0).abs() < 0.1, "{r:?}");
    assert!((r.short_term_max_lufs + 23.0).abs() < 0.1, "{r:?}");
    assert!((r.sample_peak_dbfs + 23.0).abs() < 0.05, "{r:?}");
    assert!(r.range_lu < 0.5, "{r:?}");
    assert!((r.seconds - 20.0).abs() < 0.01);
}

#[test]
fn mono_is_three_db_below_dual_mono() {
    let s = sine(44_100.0, 1000.0, db(-20.0), 10.0);
    let mono = analyse(&[&s], 44_100.0);
    let stereo = analyse(&[&s, &s], 44_100.0);
    assert!((stereo.integrated_lufs - mono.integrated_lufs - 3.01).abs() < 0.05);
}

#[test]
fn true_peak_exceeds_sample_peak_between_samples() {
    // fs/4 sine with a 45 degree phase: samples sit at -3 dB, the crest between them is 0 dB.
    let s: Vec<f32> = (0..48_000 * 3)
        .map(|i| {
            let phase = std::f64::consts::TAU * 12_000.0 * i as f64 / 48_000.0;
            (phase + std::f64::consts::FRAC_PI_4).sin() as f32
        })
        .collect();
    let r = analyse(&[&s, &s], 48_000.0);
    assert!(r.true_peak_dbtp > r.sample_peak_dbfs + 2.0, "{r:?}");
    assert!(r.true_peak_dbtp < 0.5, "{r:?}");
}

#[test]
fn silence_is_unmeasurable_and_gain_is_zero() {
    let z = vec![0.0f32; 48_000 * 5];
    let r = analyse(&[&z, &z], 48_000.0);
    assert!(r.integrated_lufs <= -99.0);
    assert!(r.normalise_gain_db(-14.0, None).abs() < 1e-6);
}

#[test]
fn normalise_gain_respects_the_true_peak_ceiling() {
    let s = sine(48_000.0, 997.0, db(-23.0), 10.0);
    let r = analyse(&[&s, &s], 48_000.0);
    assert!((r.normalise_gain_db(-14.0, None) - 9.0).abs() < 0.2);
    assert!((r.normalise_gain_db(-14.0, Some(-10.0)) - 9.0).abs() < 0.2);
    assert!(r.normalise_gain_db(-14.0, Some(-20.0)) < 3.5);
}

#[test]
fn chunked_push_matches_one_shot() {
    let s = sine(44_100.0, 440.0, 0.3, 8.0);
    let whole = analyse(&[&s, &s], 44_100.0);
    let mut a = LoudnessAnalyser::new(44_100.0, 2);
    for c in s.chunks(777) {
        a.push(&[c, c]);
    }
    let r = a.finish();
    assert!((r.integrated_lufs - whole.integrated_lufs).abs() < 0.01);
}

#[test]
fn file_analysis_and_cancel() {
    let dir = std::env::temp_dir().join(format!("hyp_loud_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("t.wav");
    let s = sine(48_000.0, 997.0, db(-23.0), 6.0);
    let cfg = EncoderConfig {
        format: FileFormat::Wav,
        sample_rate: 48_000,
        channels: 2,
        encoding: SampleEncoding::Float { bits: 32 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut enc = crate::create_encoder(&p, &cfg, &EncoderOptions::default()).unwrap();
    let mut buf = hyperion_core::AudioBuffer::new(2, s.len());
    buf.channel_mut(0).copy_from_slice(&s);
    buf.channel_mut(1).copy_from_slice(&s);
    enc.write(&buf.view()).unwrap();
    enc.finish().unwrap();
    let r = analyse_file(&p, None).unwrap().unwrap();
    assert!((r.integrated_lufs + 23.0).abs() < 0.2, "{r:?}");
    let c = AtomicBool::new(true);
    assert!(analyse_file(&p, Some(&c)).unwrap().is_none());
    let _ = std::fs::remove_dir_all(dir);
}
