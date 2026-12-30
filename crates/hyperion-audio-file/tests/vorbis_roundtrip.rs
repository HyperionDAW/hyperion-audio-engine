//! Ogg Vorbis encode/decode round trip (needs the `vorbis` feature).
#![cfg(feature = "vorbis")]
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::needless_range_loop
)]

use std::io::Cursor;

use hyperion_audio_file::{
    AudioEncoder, Dither, EncoderConfig, FileFormat, LoopRegion, Metadata, SampleEncoding,
    VorbisFileEncoder,
};
use hyperion_core::AudioBuffer;

fn config(channels: u16, rate: u32) -> EncoderConfig {
    EncoderConfig {
        format: FileFormat::OggVorbis,
        sample_rate: rate,
        channels,
        encoding: SampleEncoding::Compressed,
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    }
}

fn tone(channels: usize, frames: usize, rate: u32) -> AudioBuffer {
    let mut b = AudioBuffer::new(channels, frames);
    for ch in 0..channels {
        for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
            let t = i as f64 / f64::from(rate);
            *s =
                (0.4 * (2.0 * std::f64::consts::PI * (500.0 + 150.0 * ch as f64) * t).sin()) as f32;
        }
    }
    b
}

fn encode(cfg: &EncoderConfig, src: &AudioBuffer) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let mut enc = VorbisFileEncoder::new(&mut out, cfg).unwrap();
    let v = src.view();
    let mut at = 0;
    while at < v.frames() {
        let n = 3001.min(v.frames() - at);
        enc.write(&v.slice(at..at + n)).unwrap();
        at += n;
    }
    Box::new(enc).finish().unwrap();
    out.into_inner()
}

#[test]
fn decoded_length_and_signal_match() {
    for (channels, rate, frames) in [
        (2usize, 44_100u32, 100_000usize),
        (1, 48_000, 30_000),
        (2, 96_000, 50_000),
    ] {
        let src = tone(channels, frames, rate);
        let bytes = encode(&config(u16::try_from(channels).unwrap(), rate), &src);
        let mut dec = hyperion_audio_file::open_reader(Cursor::new(bytes), Some("ogg")).unwrap();
        let info = dec.info().clone();
        assert_eq!(info.format, FileFormat::OggVorbis);
        assert_eq!(info.sample_rate, rate);
        assert_eq!(info.frames, Some(frames as u64), "{channels}ch {rate}");
        let mut out = AudioBuffer::new(channels, frames);
        let mut done = 0;
        while done < frames {
            let mut v = out.view_mut();
            let mut part = v.slice_mut(done..frames);
            let n = dec.read(&mut part).unwrap();
            assert!(n > 0);
            done += n;
        }
        for ch in 0..channels {
            let (mut sig, mut err) = (0.0f64, 0.0f64);
            for i in 4_000..frames - 4_000 {
                let a = f64::from(src.channel(ch)[i]);
                let b = f64::from(out.channel(ch)[i]);
                sig += a * a;
                err += (a - b) * (a - b);
            }
            let snr = 10.0 * (sig / err).log10();
            assert!(snr > 25.0, "{channels}ch {rate} ch{ch}: SNR {snr:.1} dB");
        }
    }
}

#[test]
fn loop_comments_round_trip_like_the_game_export() {
    let mut cfg = config(2, 44_100);
    cfg.metadata.loops.push(LoopRegion {
        start: 2_000,
        end: 9_000,
    });
    cfg.metadata
        .tags
        .push(("title".to_owned(), "Loop".to_owned()));
    let bytes = encode(&cfg, &tone(2, 20_000, 44_100));
    let dec = hyperion_audio_file::open_reader(Cursor::new(bytes), Some("ogg")).unwrap();
    assert_eq!(
        dec.info().metadata.loops,
        vec![LoopRegion {
            start: 2_000,
            end: 9_000
        }]
    );
    assert!(
        dec.info()
            .metadata
            .tags
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("title") && v == "Loop")
    );
}

#[test]
fn higher_quality_makes_bigger_files() {
    let src = tone(2, 60_000, 44_100);
    let size = |q: f32| {
        let mut c = config(2, 44_100);
        c.quality = Some(q);
        encode(&c, &src).len()
    };
    assert!(size(0.9) > size(0.2));
}

#[test]
fn comments_can_be_rewritten_in_place_without_touching_the_audio() {
    let path = std::env::temp_dir().join(format!("hyperion_rewrite_{}.ogg", std::process::id()));
    std::fs::write(&path, encode(&config(2, 44_100), &tone(2, 30_000, 44_100))).unwrap();
    let decode = |p: &std::path::Path| {
        let mut dec = hyperion_audio_file::open(p).unwrap();
        let info = dec.info().clone();
        let mut buf = AudioBuffer::new(2, 4096);
        let mut all = Vec::new();
        loop {
            let n = dec.read(&mut buf.view_mut()).unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf.channel(0)[..n]);
        }
        (all, info)
    };
    let (before, _) = decode(&path);
    hyperion_audio_file::rewrite_ogg_comments(
        &path,
        &[("LOOPSTART", Some("1000")), ("LOOPLENGTH", Some("5000"))],
    )
    .unwrap();
    let (after, info) = decode(&path);
    assert_eq!(before, after);
    assert_eq!(
        info.metadata.loops,
        vec![LoopRegion {
            start: 1_000,
            end: 6_000
        }]
    );
    let _ = std::fs::remove_file(&path);
}
