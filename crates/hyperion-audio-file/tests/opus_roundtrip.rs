//! Ogg Opus encode/decode round trip (needs the `opus` feature and a C toolchain for libopus).
#![cfg(feature = "opus")]
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::needless_range_loop
)]

use std::io::Cursor;

use hyperion_audio_file::{
    AudioDecoder, AudioEncoder, Dither, EncoderConfig, FileFormat, LoopRegion, Metadata,
    OpusDecoder, OpusEncoder, SampleEncoding, opus_bitrate_for_quality,
};
use hyperion_core::AudioBuffer;

fn config(channels: u16) -> EncoderConfig {
    EncoderConfig {
        format: FileFormat::Opus,
        sample_rate: 48_000,
        channels,
        encoding: SampleEncoding::Compressed,
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    }
}

fn tone(channels: usize, frames: usize) -> AudioBuffer {
    let mut b = AudioBuffer::new(channels, frames);
    for ch in 0..channels {
        for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
            let t = i as f64 / 48_000.0;
            *s =
                (0.4 * (2.0 * std::f64::consts::PI * (440.0 + 110.0 * ch as f64) * t).sin()) as f32;
        }
    }
    b
}

fn encode(cfg: &EncoderConfig, src: &AudioBuffer) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let mut enc = OpusEncoder::new(&mut out, cfg).unwrap();
    let view = src.view();
    let mut at = 0;
    while at < view.frames() {
        let n = 1777.min(view.frames() - at);
        enc.write(&view.slice(at..at + n)).unwrap();
        at += n;
    }
    Box::new(enc).finish().unwrap();
    out.into_inner()
}

fn decode_all(
    bytes: Vec<u8>,
    channels: usize,
) -> (AudioBuffer, hyperion_audio_file::AudioFileInfo) {
    let mut dec = OpusDecoder::new(Cursor::new(bytes)).unwrap();
    let info = dec.info().clone();
    let total = info.frames.unwrap() as usize;
    let mut out = AudioBuffer::new(channels, total.max(1));
    out.set_frames(total);
    let mut done = 0;
    while done < total {
        let mut v = out.view_mut();
        let mut part = v.slice_mut(done..total);
        let n = dec.read(&mut part).unwrap();
        assert!(n > 0, "stalled at {done}/{total}");
        done += n;
    }
    (out, info)
}

#[test]
fn decoded_length_equals_input_length_and_signal_matches() {
    for (channels, frames) in [(2usize, 100_000usize), (1, 48_000), (2, 959), (2, 1)] {
        let src = tone(channels, frames);
        let bytes = encode(&config(u16::try_from(channels).unwrap()), &src);
        assert_eq!(&bytes[0..4], b"OggS");
        let (out, info) = decode_all(bytes, channels);
        assert_eq!(info.format, FileFormat::Opus);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.frames, Some(frames as u64), "{channels}ch {frames}");
        if frames >= 20_000 {
            // Compare with the original after the codec's start-up: SNR must be decent.
            for ch in 0..channels {
                let (mut sig, mut err) = (0.0f64, 0.0f64);
                for i in 5_000..frames - 5_000 {
                    let a = f64::from(src.channel(ch)[i]);
                    let b = f64::from(out.channel(ch)[i]);
                    sig += a * a;
                    err += (a - b) * (a - b);
                }
                let snr = 10.0 * (sig / err).log10();
                assert!(snr > 20.0, "{channels}ch ch{ch} SNR {snr:.1} dB");
            }
        }
    }
}

#[test]
fn seeking_matches_sequential_decoding_to_the_noise_floor() {
    let src = tone(2, 200_000);
    let bytes = encode(&config(2), &src);
    let (all, _) = decode_all(bytes.clone(), 2);
    let mut dec = OpusDecoder::new(Cursor::new(bytes)).unwrap();
    let mut buf = AudioBuffer::new(2, 1500);
    for start in [0u64, 123_456, 4_000, 199_000, 77_777, 0] {
        dec.seek(start).unwrap();
        let n = dec.read(&mut buf.view_mut()).unwrap();
        assert_eq!(n, (200_000 - start as usize).min(1500));
        for ch in 0..2 {
            let got = &buf.channel(ch)[..n];
            let want = &all.channel(ch)[start as usize..start as usize + n];
            // libopus state needs a few frames to converge after a reset, so seeking is accurate
            // to the codec's own noise floor rather than bit-exact: the difference to sequential
            // decoding must be at least 40 dB below the signal.
            let (mut sig, mut err) = (0.0f64, 0.0f64);
            for (a, b) in got.iter().zip(want) {
                sig += f64::from(*b) * f64::from(*b);
                err += f64::from(a - b) * f64::from(a - b);
            }
            let db = 10.0 * ((err + 1e-30) / (sig + 1e-30)).log10();
            assert!(db < -40.0, "seek {start} ch{ch}: difference {db:.1} dB");
        }
    }
}

#[test]
fn metadata_loop_tags_and_open_dispatch() {
    let mut cfg = config(2);
    cfg.metadata
        .tags
        .push(("title".to_owned(), "Loop".to_owned()));
    cfg.metadata.loops.push(LoopRegion {
        start: 1000,
        end: 4000,
    });
    let bytes = encode(&cfg, &tone(2, 10_000));
    let dec = hyperion_audio_file::open_reader(Cursor::new(bytes), Some("ogg")).unwrap();
    let info = dec.info();
    assert_eq!(info.format, FileFormat::Opus);
    assert_eq!(
        info.metadata.loops,
        vec![LoopRegion {
            start: 1000,
            end: 4000
        }]
    );
    assert!(
        info.metadata
            .tags
            .contains(&("TITLE".to_owned(), "Loop".to_owned()))
    );
}

#[test]
fn rejects_wrong_rate_and_channels() {
    let mut cfg = config(2);
    cfg.sample_rate = 44_100;
    assert!(OpusEncoder::new(Cursor::new(Vec::new()), &cfg).is_err());
    assert!(OpusEncoder::new(Cursor::new(Vec::new()), &config(6)).is_err());
}

#[test]
fn bitrate_mapping_follows_the_legacy_list() {
    assert_eq!(opus_bitrate_for_quality(None), 192);
    assert_eq!(opus_bitrate_for_quality(Some(0.0)), 96);
    assert_eq!(opus_bitrate_for_quality(Some(1.0)), 320);
}
