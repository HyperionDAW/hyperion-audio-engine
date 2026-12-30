#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::needless_range_loop,
    clippy::identity_op
)]

use super::*;
use crate::AudioEncoder;

fn test_signal(frames: usize) -> Vec<f32> {
    // Mostly small values with rare spikes so that missing a bin shows up in min/max.
    let mut seed = 12345u32;
    (0..frames)
        .map(|i| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
            if i % 9_973 == 17 {
                noise * 8.0
            } else {
                noise * 0.2
            }
        })
        .collect()
}

fn build(planes: &[Vec<f32>]) -> PeakPyramid {
    let mut b = PeakBuilder::new(48_000, planes.len());
    // Push in odd-sized pieces to exercise bin boundaries.
    let n = planes[0].len();
    let mut at = 0;
    let mut step = 1;
    while at < n {
        let take = (step * 997).min(n - at);
        let slices: Vec<&[f32]> = planes.iter().map(|p| &p[at..at + take]).collect();
        b.push(&slices);
        at += take;
        step += 1;
    }
    b.finish()
}

#[test]
fn extents_are_exact_for_arbitrary_ranges() {
    let frames = 600_000;
    let planes = vec![
        test_signal(frames),
        test_signal(frames + 0).iter().map(|v| -v).collect(),
    ];
    let p = build(&planes);
    assert_eq!(p.frames(), frames as u64);
    assert_eq!(p.channels(), 2);
    let mut seed = 99u64;
    for _ in 0..300 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let a = (seed >> 20) as usize % frames;
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let len = 1 + (seed >> 20) as usize % 300_000;
        let b = (a + len).min(frames);
        for ch in 0..2 {
            let got = p.extents(ch, a as u64, b as u64, |s, e| {
                Extents::of(&planes[ch][s as usize..e as usize])
            });
            let want = Extents::of(&planes[ch][a..b]);
            assert_eq!(got, want, "ch{ch} [{a}, {b})");
        }
    }
}

#[test]
fn extents_clamp_and_empty_ranges() {
    let planes = vec![test_signal(1000)];
    let p = build(&planes);
    let raw = |s: u64, e: u64| Extents::of(&planes[0][s as usize..e as usize]);
    assert!(p.extents(0, 500, 500, raw).is_empty());
    assert!(p.extents(0, 2000, 3000, raw).is_empty());
    assert_eq!(p.extents(0, 0, 99_999, raw), Extents::of(&planes[0]));
}

#[test]
fn columns_are_a_superset_of_the_exact_extents() {
    let frames = 400_000;
    let planes = vec![test_signal(frames)];
    let p = build(&planes);
    for columns in [10usize, 333, 2000] {
        let mut out = vec![Extents::EMPTY; columns];
        p.columns(0, 1000, 391_000, &mut out);
        for (i, e) in out.iter().enumerate() {
            let a = 1000 + 390_000 * i / columns;
            let b = 1000 + 390_000 * (i + 1) / columns;
            let exact = Extents::of(&planes[0][a..b.max(a + 1)]);
            assert!(
                e.min <= exact.min && e.max >= exact.max,
                "column {i} of {columns}"
            );
        }
    }
}

#[test]
fn cache_round_trip_and_identity() {
    let dir = std::env::temp_dir().join(format!("hyperion_peaks_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // A real audio file to build from.
    let wav = dir.join("a.wav");
    {
        let frames = 150_000usize;
        let mut sig = hyperion_core::AudioBuffer::new(2, frames);
        for ch in 0..2 {
            sig.channel_mut(ch).copy_from_slice(&test_signal(frames));
        }
        let cfg = crate::EncoderConfig {
            format: crate::FileFormat::Wav,
            sample_rate: 44_100,
            channels: 2,
            encoding: crate::SampleEncoding::Float { bits: 32 },
            quality: None,
            dither: crate::Dither::None,
            metadata: crate::Metadata::default(),
        };
        let mut enc = crate::WavEncoder::create(&wav, &cfg).unwrap();
        crate::AudioEncoder::write(&mut enc, &sig.view()).unwrap();
        Box::new(enc).finish().unwrap();
    }
    let cache = PeakCache::new(dir.join("cache"));
    assert!(cache.lookup(&wav).is_none());
    let control = BuildControl::default();
    let first = cache.get_or_build(&wav, &control).unwrap().unwrap();
    assert_eq!(first.frames(), 150_000);
    assert_eq!(first.sample_rate(), 44_100);
    assert!(
        matches!(first.levels[0], Store::Mapped { .. }),
        "cached pyramids are memory-mapped"
    );
    let again = cache.lookup(&wav).expect("cache hit");

    // Same results from the mapped copy.
    let dec_signal = test_signal(150_000);
    let raw = |s: u64, e: u64| Extents::of(&dec_signal[s as usize..e as usize]);
    assert_eq!(
        again.extents(1, 700, 140_000, raw),
        Extents::of(&dec_signal[700..140_000])
    );

    // Renaming keeps the cache; editing invalidates it.
    let moved = dir.join("moved.wav");
    std::fs::rename(&wav, &moved).unwrap();
    assert!(cache.lookup(&moved).is_some());
    let mut bytes = std::fs::read(&moved).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    std::fs::write(&moved, &bytes).unwrap();
    assert!(cache.lookup(&moved).is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_cache_files_are_ignored() {
    let dir = std::env::temp_dir().join(format!("hyperion_peaks_bad_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("x.hpk");
    std::fs::write(&f, b"HPK1garbage").unwrap();
    assert!(open_cached(&f).is_none());
    std::fs::write(&f, b"").unwrap();
    assert!(open_cached(&f).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn background_build_can_be_cancelled_and_joined() {
    let dir = std::env::temp_dir().join(format!("hyperion_peaks_job_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("job.wav");
    {
        let cfg = crate::EncoderConfig {
            format: crate::FileFormat::Wav,
            sample_rate: 48_000,
            channels: 1,
            encoding: crate::SampleEncoding::Int { bits: 16 },
            quality: None,
            dither: crate::Dither::None,
            metadata: crate::Metadata::default(),
        };
        let mut enc = crate::WavEncoder::create(&wav, &cfg).unwrap();
        let sig = hyperion_core::AudioBuffer::new(1, 100_000);
        crate::AudioEncoder::write(&mut enc, &sig.view()).unwrap();
        Box::new(enc).finish().unwrap();
    }
    let cache = PeakCache::new(dir.join("cache"));
    let job = cache.spawn(wav.clone());
    let p = job.join().unwrap().unwrap();
    assert_eq!(p.frames(), 100_000);

    // A job dropped while it runs is cancelled and its thread is joined later,
    // not left detached.
    let dropped = PeakCache::new(dir.join("cache2")).spawn(wav);
    let control = Arc::clone(&dropped.control);
    drop(dropped);
    assert!(control.cancel.load(Ordering::Relaxed));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while late_builds_running() > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(late_builds_running(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn overview_bounds_the_true_peaks() {
    let planes = vec![
        test_signal(100_000),
        test_signal(100_000).iter().map(|v| v * 0.5).collect(),
    ];
    let p = build(&planes);
    let ov = p.overview(96);
    assert_eq!(ov.len(), 96);
    for (i, v) in ov.iter().enumerate() {
        let a = 100_000 * i / 96;
        let b = 100_000 * (i + 1) / 96;
        let exact = planes[0][a..b].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(*v >= exact, "bin {i}");
    }
}

fn mixed(planes: &[Vec<f32>]) -> Vec<f32> {
    (0..planes[0].len())
        .map(|i| mix_sample(planes.iter().map(|p| p[i])))
        .collect()
}

#[test]
fn mix_sample_matches_the_legacy_formula() {
    // `(sum in channel order) / channels`, as the legacy arrangement waveform computed it.
    assert_eq!(mix_sample([0.5, -0.25]), (0.0 + 0.5 - 0.25) / 2.0);
    assert_eq!(mix_sample([1.0, 1.0, -1.0]), 1.0 / 3.0);
    assert_eq!(mix_sample([0.3]), 0.3);
    assert_eq!(mix_sample(std::iter::empty()), 0.0);
}

#[test]
fn mix_plane_extents_are_exact_and_differ_from_per_channel_bounds() {
    // Out-of-phase channels: each channel is loud, the mono mix is near silent. Combining
    // per-channel extents would draw a full waveform; the mix plane draws what the legacy did.
    let frames = 300_000;
    let a = test_signal(frames);
    let b: Vec<f32> = a.iter().map(|v| -v * 0.75).collect();
    let planes = vec![a, b];
    let p = build(&planes);
    assert_eq!(p.mix_plane(), 2);
    let mix = mixed(&planes);
    let raw = |s: u64, e: u64| Extents::of(&mix[s as usize..e as usize]);
    let mut seed = 7u64;
    for _ in 0..200 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let s = (seed >> 20) as usize % frames;
        let e = (s + 1 + (seed >> 40) as usize % 150_000).min(frames);
        let got = p.extents(p.mix_plane(), s as u64, e as u64, raw);
        assert_eq!(got, Extents::of(&mix[s..e]), "[{s}, {e})");
    }
    let whole = p.extents(p.mix_plane(), 0, frames as u64, raw);
    let ch0 = p.extents(0, 0, frames as u64, |s, e| {
        Extents::of(&planes[0][s as usize..e as usize])
    });
    assert!(
        whole.max < ch0.max * 0.2,
        "mix {whole:?} vs channel {ch0:?}"
    );

    // Columns over the mix plane are a superset of the exact mixed extents.
    let mut out = vec![Extents::EMPTY; 777];
    p.columns(p.mix_plane(), 0, frames as u64, &mut out);
    for (i, c) in out.iter().enumerate() {
        let s = frames * i / 777;
        let e = frames * (i + 1) / 777;
        let exact = Extents::of(&mix[s..e]);
        assert!(c.min <= exact.min && c.max >= exact.max, "column {i}");
    }
}

#[test]
fn mono_sources_use_their_channel_as_the_mix() {
    let planes = vec![test_signal(5000)];
    let p = build(&planes);
    assert_eq!(p.mix_plane(), 0);
    assert_eq!(p.levels[0].as_slice().len(), 5000usize.div_ceil(256) * 2);
}

#[test]
fn builder_tolerates_fewer_planes_than_channels() {
    // A short push (missing planes) must not panic; missing channels count as silence.
    let mut b = PeakBuilder::new(48_000, 2);
    b.push(&[&[0.5f32; 300][..]]);
    let p = b.finish();
    let e = p.extents(p.mix_plane(), 0, 300, |_, _| Extents::EMPTY);
    assert_eq!(
        e,
        Extents {
            min: 0.25,
            max: 0.25
        }
    );
}

#[test]
fn cache_files_keep_the_mix_plane_and_reject_old_versions() {
    let dir = std::env::temp_dir().join(format!("hyperion_peaks_mix_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let planes = vec![
        test_signal(70_000),
        test_signal(70_000).iter().map(|v| v * -0.5).collect(),
        test_signal(70_000).iter().map(|v| v * 0.25).collect(),
    ];
    let p = build(&planes);
    let f = dir.join("m.hpk");
    write_cache(&f, &p).unwrap();
    let mapped = open_cached(&f).expect("valid cache");
    assert_eq!(mapped.mix_plane(), 3);
    let mix = mixed(&planes);
    let raw = |s: u64, e: u64| Extents::of(&mix[s as usize..e as usize]);
    assert_eq!(
        mapped.extents(3, 100, 69_000, raw),
        Extents::of(&mix[100..69_000])
    );

    // Windows refuses to rewrite a file while it is mapped.
    drop(mapped);
    let good = std::fs::read(&f).unwrap();
    // Version 1 (no mix plane) is rebuilt, not misread.
    let mut v1 = good.clone();
    v1[4..8].copy_from_slice(&1u32.to_le_bytes());
    std::fs::write(&f, &v1).unwrap();
    assert!(open_cached(&f).is_none());
    // A plane count that does not match the channel count is rejected.
    let mut bad_planes = good.clone();
    bad_planes[28..32].copy_from_slice(&3u32.to_le_bytes());
    std::fs::write(&f, &bad_planes).unwrap();
    assert!(open_cached(&f).is_none());
    // Truncated data and trailing garbage are rejected.
    std::fs::write(&f, &good[..good.len() - 4]).unwrap();
    assert!(open_cached(&f).is_none());
    let mut long = good.clone();
    long.extend_from_slice(&[0; 8]);
    std::fs::write(&f, &long).unwrap();
    assert!(open_cached(&f).is_none());
    // Absurd frame counts cannot overflow the size computation.
    let mut huge = good;
    huge[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
    std::fs::write(&f, &huge).unwrap();
    assert!(open_cached(&f).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn builds_of_one_source_do_not_share_a_temporary_file() {
    let dir = std::env::temp_dir().join(format!("hyperion_peaks_tmp_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = build(&[test_signal(70_000)]);
    let f = dir.join("m.hpk");
    // Another build is at work on the same cache file.
    let theirs = dir.join("m.hpk.tmp");
    std::fs::write(&theirs, b"theirs").unwrap();
    write_cache(&f, &p).unwrap();
    assert!(open_cached(&f).is_some());
    assert_eq!(std::fs::read(&theirs).unwrap(), b"theirs");
    // A cache file that cannot be put in place leaves nothing behind.
    let blocked = dir.join("blocked.hpk");
    std::fs::create_dir_all(blocked.join("in the way")).unwrap();
    assert!(write_cache(&blocked, &p).is_err());
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["blocked.hpk", "m.hpk", "m.hpk.tmp"]);
    let _ = std::fs::remove_dir_all(&dir);
}
