#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::expect_used,
    clippy::float_cmp
)]
//! Decoder checks against real MP3/Ogg files in the folder `HYPERION_AUDIO_FIXTURES` (skipped
//! when it is not set). The invariants checked are format independent: declared length equals decoded
//! length, and seeking is sample-exact relative to sequential decoding.

use std::path::{Path, PathBuf};

use hyperion_audio_file::{FileFormat, open};
use hyperion_core::AudioBuffer;

fn pool_files(ext: &str) -> Vec<PathBuf> {
    let Some(dir) = std::env::var_os("HYPERION_AUDIO_FIXTURES") else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)))
        .collect();
    v.sort();
    v
}

fn decode_all(path: &Path) -> (AudioBuffer, hyperion_audio_file::AudioFileInfo) {
    let mut dec = open(path).unwrap();
    let info = dec.info().clone();
    let ch = usize::from(info.channels);
    let mut chunks: Vec<Vec<f32>> = vec![Vec::new(); ch];
    let mut buf = AudioBuffer::new(ch, 4096);
    loop {
        let n = dec.read(&mut buf.view_mut()).unwrap();
        if n == 0 {
            break;
        }
        for (c, out) in chunks.iter_mut().enumerate() {
            out.extend_from_slice(&buf.channel(c)[..n]);
        }
    }
    let frames = chunks[0].len();
    let mut all = AudioBuffer::new(ch, frames.max(1));
    all.set_frames(frames);
    for (c, data) in chunks.iter().enumerate() {
        all.channel_mut(c).copy_from_slice(data);
    }
    (all, info)
}

fn check_seek_exactness(path: &Path, reference: &AudioBuffer) {
    let total = reference.frames();
    let mut dec = open(path).unwrap();
    let ch = usize::from(dec.info().channels);
    let mut buf = AudioBuffer::new(ch, 1500);
    let mut seed = 0x1234_5678_u64;
    for _ in 0..12 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let start = usize::try_from(seed >> 33).unwrap() % total.max(1);
        dec.seek(start as u64).unwrap();
        let n = dec.read(&mut buf.view_mut()).unwrap();
        assert_eq!(
            n,
            (total - start).min(1500),
            "{} seek {start}",
            path.display()
        );
        for c in 0..ch {
            let got = &buf.channel(c)[..n];
            let want = &reference.channel(c)[start..start + n];
            if let Some(i) = got
                .iter()
                .zip(want)
                .position(|(a, b)| a.to_bits() != b.to_bits())
            {
                panic!(
                    "{} seek {start} ch{c}: first mismatch at +{i}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn mp3_files_decode_gapless_and_seek_exactly() {
    let files = pool_files("mp3");
    for path in &files {
        let (all, info) = decode_all(path);
        assert_eq!(info.format, FileFormat::Mp3, "{}", path.display());
        assert!(all.frames() > 0);
        if let Some(declared) = info.frames {
            assert_eq!(declared as usize, all.frames(), "{} length", path.display());
        }
        check_seek_exactness(path, &all);
    }
}

#[test]
fn ogg_vorbis_files_decode_and_seek_exactly() {
    let files = pool_files("ogg");
    for path in &files {
        let (all, info) = decode_all(path);
        assert!(
            matches!(info.format, FileFormat::OggVorbis | FileFormat::Opus),
            "{}",
            path.display()
        );
        assert!(all.frames() > 0);
        if let Some(declared) = info.frames {
            assert_eq!(declared as usize, all.frames(), "{} length", path.display());
        }
        check_seek_exactness(path, &all);
    }
}
