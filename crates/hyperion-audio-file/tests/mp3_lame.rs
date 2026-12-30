//! MP3 export through LAME. The tests need a LAME build that is not part of this repository
//! (LGPL, never statically linked): point `HYPERION_LAME_LIB` at a `libmp3lame` shared library
//! (feature `lame`) and/or `HYPERION_LAME_EXE` at a `lame` executable. Without them the tests
//! skip themselves.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::print_stderr,
    clippy::needless_range_loop
)]

use std::path::PathBuf;

use hyperion_audio_file::{
    AudioEncoder, Dither, EncoderConfig, FileFormat, Metadata, Mp3Backend, Mp3Encoder, Mp3Options,
    SampleEncoding,
};
use hyperion_core::AudioBuffer;

fn config(channels: u16, rate: u32) -> EncoderConfig {
    EncoderConfig {
        format: FileFormat::Mp3,
        sample_rate: rate,
        channels,
        encoding: SampleEncoding::Compressed,
        quality: None,
        dither: Dither::Tpdf,
        metadata: Metadata {
            tags: vec![("title".to_owned(), "Kick".to_owned())],
            tempo_bpm: Some(128.0),
            ..Metadata::default()
        },
    }
}

fn tone(channels: usize, frames: usize, rate: u32) -> AudioBuffer {
    let mut b = AudioBuffer::new(channels, frames);
    for ch in 0..channels {
        for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
            let t = i as f64 / f64::from(rate);
            *s =
                (0.4 * (2.0 * std::f64::consts::PI * (600.0 + 100.0 * ch as f64) * t).sin()) as f32;
        }
    }
    b
}

fn run(backend: Mp3Backend, name: &str) {
    let (channels, rate, frames) = (2usize, 44_100u32, 100_000usize);
    let src = tone(channels, frames, rate);
    let path: PathBuf =
        std::env::temp_dir().join(format!("hyperion_mp3_{}_{name}.mp3", std::process::id()));
    let opts = Mp3Options {
        backend,
        vbr_quality: None,
    };
    let mut enc = Box::new(Mp3Encoder::create(&path, &config(2, rate), &opts).unwrap());
    let v = src.view();
    let mut at = 0;
    while at < frames {
        let n = 7000.min(frames - at);
        enc.write(&v.slice(at..at + n)).unwrap();
        at += n;
    }
    enc.finish().unwrap();

    let mut dec = hyperion_audio_file::open(&path).unwrap();
    let info = dec.info().clone();
    assert_eq!(info.sample_rate, rate);
    assert_eq!(info.channels, 2);
    // The LAME/Xing tag makes the decode gapless: the length equals the input length within one
    // MP3 frame (1152) of encoder rounding.
    let decoded = info.frames.unwrap_or(0);
    assert!(
        (decoded as i64 - frames as i64).abs() <= 1152,
        "decoded {decoded} frames for {frames} input frames"
    );
    let mut out = AudioBuffer::new(channels, 8192);
    let n = dec.read(&mut out.view_mut()).unwrap();
    assert!(n > 0);
    assert!(
        info.metadata
            .tags
            .iter()
            .any(|(k, v)| k.contains("TIT2") || (k.eq_ignore_ascii_case("title") && v == "Kick"))
    );
    let _ = std::fs::remove_file(&path);
}

#[cfg(feature = "lame")]
#[test]
fn dynamic_library_backend_round_trip() {
    let Some(lib) = std::env::var_os("HYPERION_LAME_LIB") else {
        eprintln!("skipping: HYPERION_LAME_LIB is not set");
        return;
    };
    run(Mp3Backend::Library(Some(PathBuf::from(lib))), "lib");
}

#[test]
fn external_process_backend_round_trip() {
    let Some(exe) = std::env::var_os("HYPERION_LAME_EXE") else {
        eprintln!("skipping: HYPERION_LAME_EXE is not set");
        return;
    };
    run(Mp3Backend::Process(PathBuf::from(exe)), "exe");
}
