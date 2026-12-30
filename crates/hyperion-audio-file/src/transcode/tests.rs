#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp
)]

use super::*;
use crate::{Dither, FileFormat, Metadata, SampleEncoding};
use hyperion_core::AudioBuffer;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("hyperion_transcode_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn cfg(format: FileFormat, channels: u16, encoding: SampleEncoding) -> EncoderConfig {
    EncoderConfig {
        format,
        sample_rate: 48_000,
        channels,
        encoding,
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    }
}

fn source_wav(path: &Path, channels: usize, frames: usize) {
    let mut sig = AudioBuffer::new(channels, frames);
    for ch in 0..channels {
        for (i, s) in sig.channel_mut(ch).iter_mut().enumerate() {
            *s = ((i * (ch + 3)) % 2000) as f32 / 2000.0 - 0.5;
        }
    }
    let mut enc = crate::WavEncoder::create(
        path,
        &cfg(
            FileFormat::Wav,
            channels as u16,
            SampleEncoding::Float { bits: 32 },
        ),
    )
    .unwrap();
    enc.write(&sig.view()).unwrap();
    Box::new(enc).finish().unwrap();
}

fn read_all(path: &Path) -> AudioBuffer {
    let mut d = crate::open(path).unwrap();
    let ch = usize::from(d.info().channels);
    let frames = usize::try_from(d.info().frames.unwrap()).unwrap();
    let mut b = AudioBuffer::new(ch, frames);
    let mut got = 0;
    while got < frames {
        let mut v = b.view_mut();
        let mut part = v.slice_mut(got..frames);
        let n = d.read(&mut part).unwrap();
        assert!(n > 0);
        got += n;
    }
    b
}

fn target(path: PathBuf, config: EncoderConfig, required: bool) -> TranscodeTarget {
    TranscodeTarget {
        path,
        config,
        required,
    }
}

#[test]
fn one_pass_writes_every_format_with_identical_audio() {
    let d = dir("all");
    let src = d.join("render.wav");
    let frames = 40_000; // not a multiple of the block size
    source_wav(&src, 2, frames);
    let targets = vec![
        target(
            d.join("Song.wav"),
            cfg(FileFormat::Wav, 2, SampleEncoding::Float { bits: 32 }),
            true,
        ),
        target(
            d.join("Song.flac"),
            cfg(FileFormat::Flac, 2, SampleEncoding::Int { bits: 24 }),
            false,
        ),
    ];
    let mut blocks = Vec::new();
    let mut fractions = Vec::new();
    let mut dec = crate::open(&src).unwrap();
    let report = transcode(
        dec.as_mut(),
        &targets,
        &EncoderOptions::default(),
        |b, pos| blocks.push((pos, b.frames())),
        |f| {
            fractions.push(f);
            Progress::Continue
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(report.frames, frames as u64);
    assert_eq!(
        report.written,
        vec![d.join("Song.wav"), d.join("Song.flac")]
    );
    assert!(report.skipped.is_empty());
    assert_eq!(blocks, vec![(0, 16_384), (16_384, 16_384), (32_768, 7232)]);
    assert_eq!(fractions.last().copied(), Some(1.0));
    // No temporary file is left behind.
    assert!(!part_path(&d.join("Song.wav")).exists());
    assert!(!part_path(&d.join("Song.flac")).exists());

    let original = read_all(&src);
    let wav = read_all(&d.join("Song.wav"));
    assert_eq!(wav.channel(0), original.channel(0));
    assert_eq!(wav.channel(1), original.channel(1));
    let flac = read_all(&d.join("Song.flac"));
    for ch in 0..2 {
        for (a, b) in flac.channel(ch).iter().zip(original.channel(ch)) {
            assert!((a - b).abs() <= 1.0 / 8_388_608.0, "{a} vs {b}");
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn mono_sources_fill_both_channels_and_process_sees_the_block() {
    let d = dir("mono");
    let src = d.join("mono.wav");
    source_wav(&src, 1, 20_000);
    let targets = vec![target(
        d.join("out.wav"),
        cfg(FileFormat::Wav, 2, SampleEncoding::Float { bits: 32 }),
        true,
    )];
    let mut dec = crate::open(&src).unwrap();
    transcode(
        dec.as_mut(),
        &targets,
        &EncoderOptions::default(),
        |b, _| b.scale(0.5),
        |_| Progress::Continue,
    )
    .unwrap()
    .unwrap();
    let original = read_all(&src);
    let out = read_all(&d.join("out.wav"));
    assert_eq!(out.num_channels(), 2);
    for i in 0..20_000 {
        let want = original.channel(0)[i] * 0.5;
        assert_eq!(out.channel(0)[i], want);
        assert_eq!(out.channel(1)[i], want);
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// A mono target of a stereo source: `process` sees both source channels (so it can fold them
/// into the first), and the file takes the first channel of the processed block.
#[test]
fn stereo_sources_reach_process_whole_for_a_mono_target() {
    let d = dir("fold");
    let src = d.join("stereo.wav");
    source_wav(&src, 2, 20_000);
    let targets = vec![target(
        d.join("out.wav"),
        cfg(FileFormat::Wav, 1, SampleEncoding::Float { bits: 32 }),
        true,
    )];
    let mut widths = Vec::new();
    let mut dec = crate::open(&src).unwrap();
    transcode(
        dec.as_mut(),
        &targets,
        &EncoderOptions::default(),
        |b, _| {
            widths.push(b.num_channels());
            let right = b.channel(1).to_vec();
            for (l, r) in b.channel_mut(0).iter_mut().zip(right) {
                *l = 0.5 * (*l + r);
            }
        },
        |_| Progress::Continue,
    )
    .unwrap()
    .unwrap();
    assert!(widths.iter().all(|&w| w == 2), "{widths:?}");
    let original = read_all(&src);
    let out = read_all(&d.join("out.wav"));
    assert_eq!(out.num_channels(), 1);
    for i in 0..20_000 {
        let want = 0.5 * (original.channel(0)[i] + original.channel(1)[i]);
        assert_eq!(out.channel(0)[i], want);
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn optional_targets_that_cannot_be_created_are_skipped() {
    let d = dir("skip");
    let src = d.join("s.wav");
    source_wav(&src, 2, 5000);
    let targets = vec![
        target(
            d.join("a.wav"),
            cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits: 24 }),
            true,
        ),
        // MP3 without a LAME back end cannot be created.
        target(
            d.join("a.mp3"),
            cfg(FileFormat::Mp3, 2, SampleEncoding::Compressed),
            false,
        ),
    ];
    let mut dec = crate::open(&src).unwrap();
    let report = transcode(
        dec.as_mut(),
        &targets,
        &EncoderOptions::default(),
        |_, _| {},
        |_| Progress::Continue,
    )
    .unwrap()
    .unwrap();
    assert_eq!(report.written, vec![d.join("a.wav")]);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].0, d.join("a.mp3"));
    assert!(!d.join("a.mp3").exists());
    assert!(!part_path(&d.join("a.mp3")).exists());

    // The same target marked required fails the whole pass and leaves nothing behind.
    let mut required = targets.clone();
    required[1].required = true;
    std::fs::remove_file(d.join("a.wav")).unwrap();
    let mut dec = crate::open(&src).unwrap();
    assert!(
        transcode(
            dec.as_mut(),
            &required,
            &EncoderOptions::default(),
            |_, _| {},
            |_| Progress::Continue,
        )
        .is_err()
    );
    assert!(!d.join("a.wav").exists());
    assert!(!part_path(&d.join("a.wav")).exists());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn cancel_removes_temporary_files_and_keeps_existing_outputs() {
    let d = dir("cancel");
    let src = d.join("s.wav");
    source_wav(&src, 2, 60_000);
    let dest = d.join("keep.wav");
    std::fs::write(&dest, b"previous export").unwrap();
    let targets = vec![target(
        dest.clone(),
        cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits: 16 }),
        true,
    )];
    let mut calls = 0;
    let mut dec = crate::open(&src).unwrap();
    let r = transcode(
        dec.as_mut(),
        &targets,
        &EncoderOptions::default(),
        |_, _| {},
        |_| {
            calls += 1;
            if calls == 2 {
                Progress::Cancel
            } else {
                Progress::Continue
            }
        },
    )
    .unwrap();
    assert!(r.is_none());
    assert_eq!(std::fs::read(&dest).unwrap(), b"previous export");
    assert!(!part_path(&dest).exists());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn empty_targets_and_empty_sources() {
    let d = dir("empty");
    let src = d.join("e.wav");
    source_wav(&src, 2, 0);
    let mut dec = crate::open(&src).unwrap();
    assert!(matches!(
        transcode(
            dec.as_mut(),
            &[],
            &EncoderOptions::default(),
            |_, _| {},
            |_| Progress::Continue
        ),
        Err(AudioFileError::InvalidConfig(_))
    ));
    let targets = vec![target(
        d.join("o.wav"),
        cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits: 24 }),
        true,
    )];
    let report = transcode(
        dec.as_mut(),
        &targets,
        &EncoderOptions::default(),
        |_, _| panic!("no blocks for an empty source"),
        |_| Progress::Continue,
    )
    .unwrap()
    .unwrap();
    assert_eq!(report.frames, 0);
    assert_eq!(read_all(&d.join("o.wav")).frames(), 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn part_paths_are_hidden_siblings() {
    assert_eq!(
        part_path(Path::new("dir/Song.flac")),
        Path::new("dir/.Song.flac.part")
    );
}

#[test]
fn two_outputs_on_one_path_are_refused_before_anything_is_written() {
    let d = dir("twice");
    let src = d.join("render.wav");
    source_wav(&src, 2, 1000);
    let out = d.join("Song.wav");
    std::fs::write(&out, b"keep").unwrap();
    let wav = |bits| cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits });
    let mut second = vec![out.clone()];
    if cfg!(any(windows, target_os = "macos")) {
        second.push(d.join("song.WAV"));
    }
    for other in second {
        for required in [true, false] {
            let targets = vec![
                target(out.clone(), wav(24), true),
                target(other.clone(), wav(16), required),
            ];
            let mut dec = crate::open(&src).unwrap();
            let result = transcode(
                dec.as_mut(),
                &targets,
                &EncoderOptions::default(),
                |_, _| {},
                |_| Progress::Continue,
            );
            assert!(
                matches!(result, Err(AudioFileError::InvalidConfig(_))),
                "{result:?}"
            );
            assert_eq!(std::fs::read(&out).unwrap(), b"keep");
            assert!(!part_path(&out).exists());
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}
