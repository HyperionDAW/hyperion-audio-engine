#![allow(clippy::unwrap_used, clippy::cast_precision_loss)]
//! 1.x `--hyperion-std-audio-test` "Known similar / different pairs from real recordings"
//! Kicks, snares and closed hats from the CC0 kits
//! (`Assets/Default Samples/Mixpit`, `Assets/FactorySamples/Drums`). A sound's closest
//! match should be the same kind, and same-kind sounds should rank above other kinds.
//! Fingerprint and distance: `hyperion_dsp::similar_features`. Skipped when the assets are not on
//! disk
//! (`HYP_ASSETS` names their folder).

use std::path::{Path, PathBuf};

use hyperion_audio_file::{ResidentAudio, open};
use hyperion_dsp::similar_features::{FEATURES, Features, distance, mean_std, measure_samples};

fn assets() -> Option<PathBuf> {
    std::env::var_os("HYP_ASSETS").map(PathBuf::from)
}

/// The 1.x probe's files: every kit's kick, snare and closed hat, and the factory drums it names.
fn one_shots(root: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut out = Vec::new();
    let mut kits: Vec<PathBuf> = std::fs::read_dir(root.join("Default Samples").join("Mixpit"))
        .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
        .unwrap_or_default();
    kits.sort();
    for kit in kits.iter().filter(|k| k.is_dir()) {
        let mut files: Vec<PathBuf> = std::fs::read_dir(kit)
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default();
        files.sort();
        for f in files {
            let name = f.file_name().unwrap().to_string_lossy().to_string();
            let kind = if name.starts_with("1. Kick") {
                "kick"
            } else if name.starts_with("2. Snare") {
                "snare"
            } else if name.starts_with("3. Hat Closed") {
                "hat"
            } else {
                continue;
            };
            out.push((f, kind));
        }
    }
    let drums = root.join("FactorySamples").join("Drums");
    let named: [(&str, &[&str], &str); 3] = [
        (
            "Kicks/Standard Kicks",
            &[
                "HYP_Kick_1",
                "HYP_Kick_2",
                "HYP_Kick_9",
                "HYP_Kick_3",
                "HYP_Kick_7",
                "HYP_Kick_11",
            ],
            "kick",
        ),
        (
            "Snares/Standard Snares",
            &[
                "HYP_Snare",
                "HYP_Snare_5",
                "HYP_Snare_8",
                "HYP_Snare_9",
                "HYP_Snare_4",
                "HYP_Snare_6",
            ],
            "snare",
        ),
        (
            "Hats_Closed/Closed Hihats",
            &[
                "HYP_Hihat_Closed",
                "HYP_Hihat_Closed_1",
                "HYP_Hihat_Closed_9",
                "HYP_Hihat_Closed_2",
                "HYP_Hihat_Closed_5",
                "HYP_Hihat_Closed_8",
                "HYP_Hihat_Closed_4",
            ],
            "hat",
        ),
    ];
    for (dir, names, kind) in named {
        for n in names {
            let f = drums.join(dir).join(format!("{n}.mp3"));
            if f.is_file() {
                out.push((f, kind));
            }
        }
    }
    out
}

/// The index's measurement: mono mix of the first 10 s at the file's rate.
fn measure(path: &Path) -> Option<Features> {
    let audio = ResidentAudio::decode(open(path).ok()?).ok()?;
    let channels = usize::from(audio.info().channels).max(1);
    let rate = audio.info().sample_rate;
    let frames = audio.frames();
    let take = frames.min(rate as usize * 10);
    let mono: Vec<f32> = (0..take)
        .map(|i| (0..channels).map(|c| audio.channel(c)[i]).sum::<f32>() / channels as f32)
        .collect();
    measure_samples(&mono, rate, frames as f64 / f64::from(rate))
}

#[test]
fn real_drums_rank_the_same_kind_closest() {
    let Some(root) = assets() else {
        eprintln!("CC0 drum kits not found (HYP_ASSETS): skipped");
        return;
    };
    let sounds: Vec<(&str, Features)> = one_shots(&root)
        .into_iter()
        .filter_map(|(p, kind)| measure(&p).map(|f| (kind, f)))
        .collect();
    assert!(
        sounds.len() >= 40,
        "real one-shots for the pair test: {}",
        sounds.len()
    );

    let mut spread = [1.0_f32; FEATURES];
    for (i, s) in spread.iter_mut().enumerate() {
        let v: Vec<f32> = sounds.iter().map(|(_, f)| f.0[i]).collect();
        *s = mean_std(&v).1.max(1e-4);
    }
    let (mut top1, mut anchors) = (0usize, 0usize);
    let (mut ordered, mut pairs) = (0.0_f64, 0.0_f64);
    for (a, (kind, features)) in sounds.iter().enumerate() {
        let mut ranked: Vec<(f32, &str)> = sounds
            .iter()
            .enumerate()
            .filter(|(b, _)| *b != a)
            .map(|(_, (k, f))| (distance(features, f, &spread), *k))
            .collect();
        ranked.sort_by(|x, y| x.0.total_cmp(&y.0));
        anchors += 1;
        top1 += usize::from(ranked[0].1 == *kind);
        // Share of (same kind, other kind) pairs where the same kind ranks closer (1.x formula).
        let same_total = ranked.iter().filter(|r| r.1 == *kind).count();
        let mut same_seen = 0;
        for r in &ranked {
            if r.1 == *kind {
                same_seen += 1;
            } else {
                ordered += (same_total - same_seen) as f64;
                pairs += same_total as f64;
            }
        }
    }
    let top1_rate = top1 as f64 / anchors as f64;
    let pair_rate = if pairs > 0.0 {
        1.0 - ordered / pairs
    } else {
        0.0
    };
    eprintln!(
        "{} sounds: real closest is same kind {:.1} %, same-kind ranked above other-kind {:.1} %",
        sounds.len(),
        100.0 * top1_rate,
        100.0 * pair_rate
    );
    assert!(
        top1_rate >= 0.85,
        "closest is the same kind: {top1_rate:.3}"
    );
    assert!(
        pair_rate >= 0.85,
        "same kind ranks above other kinds: {pair_rate:.3}"
    );
}
