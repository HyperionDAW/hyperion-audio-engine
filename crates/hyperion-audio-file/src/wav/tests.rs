#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::manual_is_multiple_of,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]

use std::io::Cursor;

use hyperion_core::AudioBuffer;

use crate::wav::{WavDecoder, WavEncoder};
use crate::{
    AudioDecoder, AudioEncoder, AudioFileError, CuePoint, Dither, EncoderConfig, FileFormat,
    LoopRegion, Metadata, SampleEncoding,
};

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

/// Test signal whose values are exactly representable at every integer depth up to 24 bits.
fn signal(channels: usize, frames: usize) -> AudioBuffer {
    let mut buf = AudioBuffer::new(channels, frames);
    for ch in 0..channels {
        for (i, s) in buf.channel_mut(ch).iter_mut().enumerate() {
            let k = ((i * 7919 + ch * 104_729) % 65_536) as i32 - 32_768;
            *s = k as f32 / 32_768.0;
        }
    }
    buf
}

fn encode(cfg: &EncoderConfig, buf: &AudioBuffer, block: usize) -> Vec<u8> {
    let mut cur = Cursor::new(Vec::new());
    {
        let mut enc = WavEncoder::new(&mut cur, cfg).unwrap();
        let view = buf.view();
        let mut at = 0;
        while at < view.frames() {
            let n = block.min(view.frames() - at);
            enc.write(&view.slice(at..at + n)).unwrap();
            at += n;
        }
        Box::new(enc).finish().unwrap();
    }
    cur.into_inner()
}

fn decode_all(bytes: Vec<u8>, channels: usize) -> (AudioBuffer, crate::AudioFileInfo) {
    let mut dec = WavDecoder::new(Cursor::new(bytes)).unwrap();
    let info = dec.info().clone();
    let total = info.frames.unwrap() as usize;
    let mut out = AudioBuffer::new(channels, total.max(1));
    out.set_frames(total);
    let mut done = 0;
    while done < total {
        let mut view = out.view_mut();
        let mut part = view.slice_mut(done..total);
        let n = dec.read(&mut part).unwrap();
        assert!(n > 0, "decoder stalled at {done}/{total}");
        done += n;
    }
    assert_eq!(dec.read(&mut out.view_mut().slice_mut(0..0)).unwrap(), 0);
    (out, info)
}

#[test]
fn pcm_round_trip_is_bit_exact() {
    for (bits, channels) in [(16u16, 2usize), (24, 2), (24, 1), (32, 2), (16, 6)] {
        let src = signal(channels, 10_000);
        let c = cfg(
            FileFormat::Wav,
            u16::try_from(channels).unwrap(),
            SampleEncoding::Int { bits },
        );
        let (out, info) = decode_all(encode(&c, &src, 777), channels);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels as usize, channels);
        assert_eq!(info.encoding, SampleEncoding::Int { bits });
        for ch in 0..channels {
            assert_eq!(
                out.channel(ch),
                src.channel(ch),
                "{bits}-bit {channels}ch ch{ch}"
            );
        }
    }
}

#[test]
fn float_round_trip_is_bit_exact() {
    let mut src = signal(2, 5_000);
    src.channel_mut(0)[10] = 1.5; // floats are not clamped
    src.channel_mut(1)[11] = -3.25e-7;
    for bits in [32u16, 64] {
        let c = cfg(FileFormat::Wav, 2, SampleEncoding::Float { bits });
        let (out, info) = decode_all(encode(&c, &src, 4096), 2);
        assert_eq!(info.encoding, SampleEncoding::Float { bits });
        assert_eq!(out.channel(0), src.channel(0));
        assert_eq!(out.channel(1), src.channel(1));
    }
}

#[test]
fn full_scale_quantization_and_clipping() {
    let mut src = AudioBuffer::new(1, 4);
    src.channel_mut(0).copy_from_slice(&[1.0, -1.0, 2.0, 0.0]);
    let c = cfg(FileFormat::Wav, 1, SampleEncoding::Int { bits: 16 });
    let mut cur = Cursor::new(Vec::new());
    let mut enc = WavEncoder::new(&mut cur, &c).unwrap();
    enc.write(&src.view()).unwrap();
    let boxed = Box::new(enc);
    boxed.finish().unwrap();
    let (out, _) = decode_all(cur.into_inner(), 1);
    // +1.0 maps to 32767/32768 (two's complement asymmetry), as in the legacy quantizer.
    assert_eq!(
        out.channel(0),
        &[32_767.0 / 32_768.0, -1.0, 32_767.0 / 32_768.0, 0.0]
    );
}

#[test]
fn clipped_samples_are_counted() {
    let mut src = AudioBuffer::new(1, 3);
    src.channel_mut(0).copy_from_slice(&[1.5, 0.5, -2.0]);
    let c = cfg(FileFormat::Wav, 1, SampleEncoding::Int { bits: 24 });
    let mut enc = WavEncoder::new(Cursor::new(Vec::new()), &c).unwrap();
    enc.write(&src.view()).unwrap();
    // Counted when the staging block is flushed.
    let mut boxed = Box::new(enc);
    boxed.flush_for_test();
    assert_eq!(boxed.clipped_samples(), 2);
}

#[test]
fn seek_and_partial_reads() {
    let src = signal(2, 20_000);
    let c = cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits: 24 });
    let mut dec = WavDecoder::new(Cursor::new(encode(&c, &src, 1000))).unwrap();
    let mut buf = AudioBuffer::new(2, 5000);
    for start in [0u64, 12_345, 19_990, 4_096, 0] {
        dec.seek(start).unwrap();
        let n = dec.read(&mut buf.view_mut()).unwrap();
        let expect = (20_000 - start as usize).min(5000);
        assert_eq!(n, expect);
        for ch in 0..2 {
            assert_eq!(
                &buf.channel(ch)[..n],
                &src.channel(ch)[start as usize..start as usize + n]
            );
        }
    }
    assert_eq!(
        dec.seek(20_001),
        Err(AudioFileError::SeekOutOfRange(20_001))
    );
    dec.seek(20_000).unwrap();
    assert_eq!(dec.read(&mut buf.view_mut()).unwrap(), 0);
}

#[test]
fn rf64_forced_round_trip() {
    let src = signal(2, 3_000);
    let c = cfg(FileFormat::Rf64, 2, SampleEncoding::Int { bits: 24 });
    let bytes = encode(&c, &src, 1024);
    assert_eq!(&bytes[0..4], b"RF64");
    assert_eq!(&bytes[12..16], b"ds64");
    let (out, info) = decode_all(bytes, 2);
    assert_eq!(info.format, FileFormat::Rf64);
    assert_eq!(out.channel(1), src.channel(1));
}

#[test]
fn small_wav_stays_riff() {
    let src = signal(1, 100);
    let c = cfg(FileFormat::Wav, 1, SampleEncoding::Int { bits: 16 });
    let bytes = encode(&c, &src, 100);
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[12..16], b"JUNK");
    // RIFF size field equals file length - 8.
    let riff = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    assert_eq!(riff, bytes.len() - 8);
}

#[test]
fn odd_data_length_is_padded() {
    let src = signal(1, 3);
    let c = cfg(FileFormat::Wav, 1, SampleEncoding::Int { bits: 24 });
    let bytes = encode(&c, &src, 3);
    assert_eq!(bytes.len() % 2, 0);
    let (out, _) = decode_all(bytes, 1);
    assert_eq!(out.channel(0), src.channel(0));
}

#[test]
fn metadata_round_trip() {
    let meta = Metadata {
        tags: vec![
            ("title".to_owned(), "Kick".to_owned()),
            ("artist".to_owned(), "KOS".to_owned()),
            ("bwf.description".to_owned(), "desc".to_owned()),
            ("bwf.originator".to_owned(), "HyperION".to_owned()),
            ("bwf.coding_history".to_owned(), "A=PCM".to_owned()),
        ],
        tempo_bpm: Some(128.0),
        root_key: Some(48),
        loops: vec![LoopRegion {
            start: 100,
            end: 900,
        }],
        cues: vec![
            CuePoint {
                frame: 10,
                label: "intro".to_owned(),
            },
            CuePoint {
                frame: 500,
                label: String::new(),
            },
        ],
        bwf_time_reference: Some(0x1_0000_0002),
    };
    let src = signal(2, 1000);
    let mut c = cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits: 24 });
    c.metadata = meta.clone();
    let (_, info) = decode_all(encode(&c, &src, 1000), 2);
    let got = info.metadata;
    assert_eq!(got.loops, meta.loops);
    assert_eq!(got.cues, meta.cues);
    assert_eq!(got.tempo_bpm, Some(128.0));
    assert_eq!(got.root_key, Some(48));
    assert_eq!(got.bwf_time_reference, meta.bwf_time_reference);
    for (k, v) in &meta.tags {
        assert!(
            got.tags.contains(&(k.clone(), v.clone())),
            "missing tag {k}"
        );
    }
}

/// Builds a minimal RIFF WAVE by hand (independent of the writer).
fn handmade(tag: u16, bits: u16, channels: u16, payload: &[u8], extra: &[u8]) -> Vec<u8> {
    let block = channels * bits.div_ceil(8);
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&tag.to_le_bytes());
    fmt.extend_from_slice(&channels.to_le_bytes());
    fmt.extend_from_slice(&44_100u32.to_le_bytes());
    fmt.extend_from_slice(&(44_100 * u32::from(block)).to_le_bytes());
    fmt.extend_from_slice(&block.to_le_bytes());
    fmt.extend_from_slice(&bits.to_le_bytes());
    let mut body = b"WAVE".to_vec();
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
    body.extend_from_slice(&fmt);
    body.extend_from_slice(b"data");
    body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    body.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        body.push(0);
    }
    body.extend_from_slice(extra);
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

#[test]
fn eight_bit_unsigned_scales_like_legacy() {
    let wav = handmade(1, 8, 1, &[0, 64, 128, 192, 255], &[]);
    let (out, info) = decode_all(wav, 1);
    assert_eq!(info.encoding, SampleEncoding::Int { bits: 8 });
    assert_eq!(out.channel(0), &[-1.0, -0.5, 0.0, 0.5, 127.0 / 128.0]);
}

#[test]
fn thirty_two_bit_int_scaling_matches_float_conversion() {
    let values: [i32; 4] = [i32::MIN, -1, 123_456_789, i32::MAX];
    let payload: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    let (out, _) = decode_all(handmade(1, 32, 1, &payload, &[]), 1);
    for (o, v) in out.channel(0).iter().zip(values) {
        assert_eq!(*o, v as f32 * (1.0 / 2_147_483_648.0));
    }
}

#[test]
fn truncated_data_keeps_complete_frames() {
    let mut wav = handmade(1, 16, 2, &[1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0], &[]);
    // Cut in the middle of the last frame.
    wav.truncate(wav.len() - 3);
    let (out, info) = decode_all(wav, 2);
    assert_eq!(info.frames, Some(2));
    assert_eq!(out.channel(0), &[1.0 / 32_768.0, 3.0 / 32_768.0]);
}

#[test]
fn streaming_header_with_zero_data_size_uses_rest_of_file() {
    let mut wav = handmade(1, 16, 1, &[1, 0, 2, 0, 3, 0], &[]);
    // data size field is at offset 40 for this layout.
    wav[40..44].copy_from_slice(&0u32.to_le_bytes());
    let (out, _) = decode_all(wav, 1);
    assert_eq!(out.frames(), 3);
}

/// A finished file whose audio is empty keeps the chunks behind it: they are not played as audio.
/// A streamed file (sizes never filled in) still gives everything up to its end.
#[test]
fn an_empty_data_chunk_followed_by_chunks_is_empty() {
    let mut extra = b"LIST".to_vec();
    extra.extend_from_slice(&16u32.to_le_bytes());
    extra.extend_from_slice(b"INFOINAM\x04\0\0\0Kick");
    extra.extend_from_slice(b"junk\x03\0\0\0abc");
    for pad in [true, false] {
        if pad {
            extra.push(0);
        }
        let (out, info) = decode_all(handmade(1, 16, 1, &[], &extra), 1);
        assert_eq!((info.frames, out.frames()), (Some(0), 0), "pad {pad}");
        assert!(info.metadata.tags.iter().any(|(_, v)| v == "Kick"));
        extra.truncate(24 + 11);
    }
    // Not chunks to the end of the file: audio of a writer that never filled the size in.
    for audio in [&extra[..30], b"abcdefgh", &[0; 24], &[0x41; 64]] {
        let (_, info) = decode_all(handmade(1, 16, 1, &[], audio), 1);
        assert_eq!(info.frames, Some(audio.len() as u64 / 2));
    }
}

/// Chunk sizes near 2^64 (a damaged Wave64 file) end the search instead of running over the end
/// of the number range and around again for ever.
#[test]
fn a_chunk_size_past_the_number_range_ends_the_search() {
    use crate::wav::{W64_RIFF, W64_TAIL, W64_WAVE};
    // The size that leads from the chunk at 40 back to 40, and other sizes past the end.
    for size in [u64::MAX - 7, u64::MAX, u64::MAX - 63, 1 << 63] {
        let mut file = W64_RIFF.to_vec();
        file.extend_from_slice(&200u64.to_le_bytes());
        file.extend_from_slice(&W64_WAVE);
        file.extend_from_slice(b"junk");
        file.extend_from_slice(&W64_TAIL);
        file.extend_from_slice(&size.to_le_bytes());
        file.resize(200, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(WavDecoder::new(Cursor::new(file)).is_err()));
        let refused = rx.recv_timeout(std::time::Duration::from_secs(60));
        assert_eq!(refused, Ok(true), "size {size:#x}");
    }
}

/// A damaged channel count must not make the reader claim gigabytes; a file with a zero block
/// size, which some writers leave, still opens.
#[test]
fn an_absurd_channel_count_is_refused_and_a_zero_block_size_is_not() {
    let zero_block = |channels: u16, payload: &[u8]| {
        let mut wav = handmade(1, 16, 1, payload, &[]);
        wav[22..24].copy_from_slice(&channels.to_le_bytes());
        wav[32..34].copy_from_slice(&0u16.to_le_bytes());
        wav
    };
    for channels in [1025, 30_000, u16::MAX] {
        assert!(
            matches!(
                WavDecoder::new(Cursor::new(zero_block(channels, &[0; 64]))),
                Err(AudioFileError::Corrupt(_))
            ),
            "{channels} channels"
        );
    }
    let (out, _) = decode_all(zero_block(2, &[1, 0, 2, 0, 3, 0, 4, 0]), 2);
    assert_eq!(out.frames(), 2);
    let (_, info) = decode_all(zero_block(1024, &[0; 4096]), 1024);
    assert_eq!((info.channels, info.frames), (1024, Some(2)));
}

#[test]
fn extensible_float_with_trailing_chunks() {
    // fmt: tag 0xFFFE, 2 ch, 32-bit float subformat.
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&0xFFFEu16.to_le_bytes());
    fmt.extend_from_slice(&2u16.to_le_bytes());
    fmt.extend_from_slice(&96_000u32.to_le_bytes());
    fmt.extend_from_slice(&(96_000u32 * 8).to_le_bytes());
    fmt.extend_from_slice(&8u16.to_le_bytes());
    fmt.extend_from_slice(&32u16.to_le_bytes());
    fmt.extend_from_slice(&22u16.to_le_bytes());
    fmt.extend_from_slice(&32u16.to_le_bytes());
    fmt.extend_from_slice(&3u32.to_le_bytes());
    fmt.extend_from_slice(&3u16.to_le_bytes());
    fmt.extend_from_slice(&crate::wav::SUBFORMAT_TAIL);
    let samples = [0.25f32, -0.5, 0.75, -1.0];
    let payload: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut body = b"WAVEfmt ".to_vec();
    body.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
    body.extend_from_slice(&fmt);
    body.extend_from_slice(b"data");
    body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    body.extend_from_slice(&payload);
    body.extend_from_slice(b"junk\x03\x00\x00\x00abc\x00"); // odd-sized chunk with pad byte
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(body.len() as u32).to_le_bytes());
    wav.extend_from_slice(&body);
    let (out, info) = decode_all(wav, 2);
    assert_eq!(info.sample_rate, 96_000);
    assert_eq!(out.channel(0), &[0.25, 0.75]);
    assert_eq!(out.channel(1), &[-0.5, -1.0]);
}

#[test]
fn wave64_is_read() {
    use crate::wav::{W64_RIFF, W64_TAIL, W64_WAVE};
    fn chunk(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut c = tag.to_vec();
        c.extend_from_slice(&W64_TAIL);
        c.extend_from_slice(&((body.len() + 24) as u64).to_le_bytes());
        c.extend_from_slice(body);
        while c.len() % 8 != 0 {
            c.push(0);
        }
        c
    }
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&1u16.to_le_bytes());
    fmt.extend_from_slice(&1u16.to_le_bytes());
    fmt.extend_from_slice(&44_100u32.to_le_bytes());
    fmt.extend_from_slice(&88_200u32.to_le_bytes());
    fmt.extend_from_slice(&2u16.to_le_bytes());
    fmt.extend_from_slice(&16u16.to_le_bytes());
    let payload: Vec<u8> = [100i16, -200, 300]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let mut body = W64_WAVE.to_vec();
    body.extend_from_slice(&chunk(b"fmt ", &fmt));
    body.extend_from_slice(&chunk(b"data", &payload));
    let mut file = W64_RIFF.to_vec();
    file.extend_from_slice(&((body.len() + 24) as u64).to_le_bytes());
    file.extend_from_slice(&body);
    let (out, info) = decode_all(file, 1);
    assert_eq!(info.format, FileFormat::W64);
    assert_eq!(
        out.channel(0),
        &[100.0 / 32_768.0, -200.0 / 32_768.0, 300.0 / 32_768.0]
    );
}

#[test]
fn unsupported_and_garbage_inputs_fail_cleanly() {
    assert!(matches!(
        WavDecoder::new(Cursor::new(b"not a wav file at all".to_vec())),
        Err(AudioFileError::UnsupportedFormat(_))
    ));
    assert!(WavDecoder::new(Cursor::new(Vec::new())).is_err());
    let mut wav = handmade(1, 16, 1, &[0, 0], &[]);
    wav.truncate(20); // cuts through the fmt chunk
    assert!(WavDecoder::new(Cursor::new(wav)).is_err());
    // A-law is not handled natively (open() hands such files to symphonia).
    let alaw = handmade(6, 8, 1, &[1, 2, 3], &[]);
    assert!(matches!(
        WavDecoder::new(Cursor::new(alaw)),
        Err(AudioFileError::UnsupportedFormat(_))
    ));
}

#[test]
fn writer_rejects_bad_configs() {
    let bad = [
        cfg(FileFormat::Flac, 2, SampleEncoding::Int { bits: 16 }),
        cfg(FileFormat::Wav, 0, SampleEncoding::Int { bits: 16 }),
        cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits: 12 }),
        cfg(FileFormat::Wav, 2, SampleEncoding::Compressed),
    ];
    for c in bad {
        assert!(matches!(
            WavEncoder::new(Cursor::new(Vec::new()), &c),
            Err(AudioFileError::InvalidConfig(_))
        ));
    }
}

#[test]
fn tpdf_output_matches_legacy_algorithm() {
    // Reimplements the legacy loop (8192-frame blocks, channel-major, shared generator) from the
    // documented formula and compares with the writer.
    let frames = 8192 + 100;
    let mut src = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, s) in src.channel_mut(ch).iter_mut().enumerate() {
            *s = ((i as f32 + ch as f32 * 3.0) * 0.001).sin() * 0.7;
        }
    }
    let mut c = cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits: 16 });
    c.dither = Dither::Tpdf;
    let (out, _) = decode_all(encode(&c, &src, 3000), 2);

    let mut state: u64 = crate::quant::LEGACY_DITHER_SEED as u64;
    let mut next = || {
        state = state.wrapping_mul(0x5_DEEC_E66D).wrapping_add(11) & 0xFFFF_FFFF_FFFF;
        let r = (state >> 16) as u32 as f32 / (u32::MAX as f32 + 1.0);
        r.min(1.0 - f32::EPSILON)
    };
    let step = 2f32.powi(1 - 16);
    for block_start in (0..frames).step_by(8192) {
        let n = 8192.min(frames - block_start);
        for ch in 0..2 {
            for i in block_start..block_start + n {
                let mut v = src.channel(ch)[i];
                v += (next() - next()) * step;
                let v = v.clamp(-1.0, 1.0);
                let q = ((f64::from(v) * 32768.0).round()).clamp(-32768.0, 32767.0);
                assert_eq!(
                    out.channel(ch)[i],
                    q as f32 / 32768.0,
                    "block {block_start} ch{ch} i{i}"
                );
            }
        }
    }
}

/// Encodes `buf` in `block`-frame writes, checkpointing after every write listed in `at`
/// (write indices); returns the finished bytes and the snapshot taken at each checkpoint.
fn encode_with_checkpoints(
    cfg: &EncoderConfig,
    buf: &AudioBuffer,
    block: usize,
    at: &[usize],
) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut cur = Cursor::new(Vec::new());
    let mut snaps = Vec::new();
    {
        let mut enc = WavEncoder::new(&mut cur, cfg).unwrap();
        let view = buf.view();
        let mut pos = 0;
        let mut i = 0;
        while pos < view.frames() {
            let n = block.min(view.frames() - pos);
            enc.write(&view.slice(pos..pos + n)).unwrap();
            pos += n;
            if at.contains(&i) {
                enc.checkpoint().unwrap();
                snaps.push(enc.sink().get_ref().clone());
            }
            i += 1;
        }
        Box::new(enc).finish().unwrap();
    }
    (cur.into_inner(), snaps)
}

#[test]
fn checkpoints_do_not_change_the_finished_file() {
    let encodings = [
        (
            FileFormat::Wav,
            SampleEncoding::Int { bits: 16 },
            Dither::Tpdf,
        ),
        (
            FileFormat::Wav,
            SampleEncoding::Int { bits: 24 },
            Dither::NoiseShaped,
        ),
        (
            FileFormat::Wav,
            SampleEncoding::Int { bits: 24 },
            Dither::None,
        ),
        (
            FileFormat::Wav,
            SampleEncoding::Float { bits: 32 },
            Dither::None,
        ),
        (
            FileFormat::Rf64,
            SampleEncoding::Int { bits: 24 },
            Dither::Tpdf,
        ),
    ];
    for (format, encoding, dither) in encodings {
        for channels in [1_u16, 2] {
            let mut c = cfg(format, channels, encoding);
            c.dither = dither;
            c.metadata.loops.push(LoopRegion {
                start: 10,
                end: 900,
            });
            // Not exactly representable, so dither and noise shaping do real work.
            let mut src = signal(usize::from(channels), 30_001);
            for ch in 0..usize::from(channels) {
                for s in src.channel_mut(ch) {
                    *s *= 0.731;
                }
            }
            let plain = encode(&c, &src, 1_000);
            // Mid-block, block-aligned (write 8 ends at 9000, not a multiple of 8192) and last.
            let (with, _) = encode_with_checkpoints(&c, &src, 1_000, &[0, 3, 8, 16, 29, 30]);
            assert!(
                plain == with,
                "{format:?} {encoding:?} {dither:?} x{channels}"
            );
        }
    }
}

#[test]
fn a_checkpointed_file_decodes_up_to_the_checkpoint() {
    for (format, encoding) in [
        (FileFormat::Wav, SampleEncoding::Int { bits: 16 }),
        (FileFormat::Wav, SampleEncoding::Int { bits: 24 }),
        (FileFormat::Wav, SampleEncoding::Float { bits: 32 }),
        (FileFormat::Rf64, SampleEncoding::Float { bits: 32 }),
    ] {
        let c = cfg(format, 2, encoding);
        let src = signal(2, 20_000);
        // After write 4: 5000 frames, all still staged (block is 8192).
        // After write 11: 12000 frames, 8192 flushed + 3808 staged.
        let (_, snaps) = encode_with_checkpoints(&c, &src, 1_000, &[4, 11]);
        for (snap, frames) in snaps.into_iter().zip([5_000_usize, 12_000]) {
            let (out, info) = decode_all(snap, 2);
            assert_eq!(info.frames, Some(frames as u64), "{format:?} {encoding:?}");
            assert_eq!(
                info.format,
                if format == FileFormat::Rf64 {
                    FileFormat::Rf64
                } else {
                    FileFormat::Wav
                }
            );
            for ch in 0..2 {
                assert_eq!(out.channel(ch), &src.channel(ch)[..frames]);
            }
        }
    }
}

/// Sink that counts write calls and can be told to fail.
struct Sink {
    inner: Cursor<Vec<u8>>,
    writes: usize,
    fail: bool,
}

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.fail {
            return Err(std::io::Error::other("disk full"));
        }
        self.writes += 1;
        std::io::Write::write(&mut self.inner, buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if self.fail {
            return Err(std::io::Error::other("disk full"));
        }
        Ok(())
    }
}

impl std::io::Seek for Sink {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[test]
fn checkpoint_without_new_frames_is_a_no_op_and_sink_errors_are_returned() {
    let c = cfg(FileFormat::Wav, 2, SampleEncoding::Int { bits: 16 });
    let src = signal(2, 3_000);
    let sink = Sink {
        inner: Cursor::new(Vec::new()),
        writes: 0,
        fail: false,
    };
    let mut enc = WavEncoder::new(sink, &c).unwrap();
    // An empty take becomes a valid, empty WAV.
    enc.checkpoint().unwrap();
    let (_, info) = decode_all(enc.sink().inner.get_ref().clone(), 2);
    assert_eq!(info.frames, Some(0));
    enc.write(&src.view()).unwrap();
    enc.checkpoint().unwrap();
    let writes = enc.sink().writes;
    enc.checkpoint().unwrap();
    assert_eq!(enc.sink().writes, writes, "nothing new: no I/O");
    enc.write(&src.view().slice(0..10)).unwrap();
    enc.sink_mut().fail = true;
    assert!(matches!(enc.checkpoint(), Err(AudioFileError::Io(_))));
    assert!(matches!(Box::new(enc).finish(), Err(AudioFileError::Io(_))));
}

/// The file so far and the write calls its disk still takes (`None`: all).
type DiskState = (Cursor<Vec<u8>>, Option<usize>);

/// A shared file whose disk fills up after `room` write calls: the last one writes half its
/// bytes, later ones fail, until `room` is set again.
#[derive(Clone)]
struct Disk(std::sync::Arc<std::sync::Mutex<DiskState>>);

impl Disk {
    fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new((
            Cursor::new(Vec::new()),
            None,
        ))))
    }
    fn room(&self, calls: Option<usize>) {
        self.0.lock().unwrap().1 = calls;
    }
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().0.get_ref().clone()
    }
}

impl std::io::Write for Disk {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let (file, room) = &mut *self.0.lock().unwrap();
        let n = match room {
            None => buf.len(),
            Some(0) => return Err(std::io::Error::other("disk full")),
            Some(left) => {
                *left -= 1;
                if *left == 0 {
                    buf.len().div_ceil(2)
                } else {
                    buf.len()
                }
            }
        };
        std::io::Write::write(file, &buf[..n])
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl std::io::Seek for Disk {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.lock().unwrap().0.seek(pos)
    }
}

/// The disk fills up during a checkpoint, at any of its writes, and space is made again: the
/// take goes on and the finished file is the one a take without trouble gives, byte for byte.
#[test]
fn a_failed_checkpoint_does_not_damage_the_take() {
    let src = signal(2, 21_001);
    let v = src.view();
    for (format, encoding) in [
        (FileFormat::Wav, SampleEncoding::Int { bits: 16 }),
        (FileFormat::Wav, SampleEncoding::Int { bits: 24 }),
        (FileFormat::Rf64, SampleEncoding::Float { bits: 32 }),
    ] {
        let mut c = cfg(format, 2, encoding);
        c.dither = Dither::Tpdf;
        let want = encode(&c, &src, 21_001);
        let mut failures = 0;
        for room in 0..8 {
            for buffered in [false, true] {
                let disk = Disk::new();
                let size = if buffered { 1 << 12 } else { 0 };
                let sink = std::io::BufWriter::with_capacity(size, disk.clone());
                let mut enc = WavEncoder::new(sink, &c).unwrap();
                let mut at = 0;
                for end in [3_000, 11_000, 20_000, 21_001] {
                    enc.write(&v.slice(at..end)).unwrap();
                    at = end;
                    disk.room(Some(room));
                    failures += usize::from(enc.checkpoint().is_err());
                    disk.room(None);
                }
                // One that works after the trouble leaves a readable file.
                enc.checkpoint().unwrap();
                let (_, info) = decode_all(disk.bytes(), 2);
                assert_eq!(info.frames, Some(21_001));
                Box::new(enc).finish().unwrap();
                assert!(
                    disk.bytes() == want,
                    "{format:?} {encoding:?} room {room} buffered {buffered}"
                );
            }
        }
        assert!(failures > 20, "the disk must have filled up: {failures}");
    }
}

/// The same for a full block that could not be written: it is written once space is back, with
/// the samples (and dither) it had.
#[test]
fn a_block_that_could_not_be_written_is_written_later() {
    let block = crate::quant::LEGACY_DITHER_BLOCK;
    let src = signal(2, 2 * block + 77);
    let v = src.view();
    for encoding in [
        SampleEncoding::Int { bits: 16 },
        SampleEncoding::Float { bits: 32 },
    ] {
        let mut c = cfg(FileFormat::Wav, 2, encoding);
        c.dither = Dither::Tpdf;
        let want = encode(&c, &src, block);
        for room in 0..2 {
            let disk = Disk::new();
            let mut enc = WavEncoder::new(disk.clone(), &c).unwrap();
            disk.room(Some(room));
            assert!(enc.write(&v.slice(0..block)).is_err());
            assert!(enc.checkpoint().is_err());
            disk.room(None);
            enc.checkpoint().unwrap();
            let (_, info) = decode_all(disk.bytes(), 2);
            assert_eq!(info.frames, Some(block as u64));
            enc.write(&v.slice(block..2 * block + 77)).unwrap();
            Box::new(enc).finish().unwrap();
            assert!(disk.bytes() == want, "{encoding:?} room {room}");
        }
    }
}

/// The `smpl` chunk of a written file.
fn smpl_chunk(bytes: &[u8]) -> Vec<u8> {
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        if &bytes[at..at + 4] == b"smpl" {
            return bytes[at..at + 8 + size].to_vec();
        }
        at += 8 + size + (size & 1);
    }
    Vec::new()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// The game export's forward loop: the `smpl` chunk is byte-identical to the one the legacy game
/// export wrote, black-box output of that build on Linux:
/// sample period `round(1e9 / rate)`, unity note 60, one forward endless loop ending on its last
/// frame.
#[test]
fn a_forward_loop_writes_the_legacy_smpl_chunk() {
    let cases = [
        (
            48_000,
            2,
            SampleEncoding::Int { bits: 16 },
            100,
            (10, 90),
            "736d706c3c0000000000000000000000615100003c000000000000000000000000000000010000000000000000000000000000000a000000590000000000000000000000",
        ),
        (
            44_100,
            1,
            SampleEncoding::Int { bits: 24 },
            37,
            (0, 37),
            "736d706c3c0000000000000000000000945800003c0000000000000000000000000000000100000000000000000000000000000000000000240000000000000000000000",
        ),
        (
            96_000,
            2,
            SampleEncoding::Float { bits: 32 },
            20,
            (3, 17),
            "736d706c3c0000000000000000000000b12800003c0000000000000000000000000000000100000000000000000000000000000003000000100000000000000000000000",
        ),
    ];
    for (rate, channels, encoding, frames, (start, end), legacy) in cases {
        let mut c = cfg(FileFormat::Wav, channels, encoding);
        c.sample_rate = rate;
        c.metadata.loops = vec![LoopRegion { start, end }];
        let bytes = encode(&c, &signal(usize::from(channels), frames), frames);
        assert_eq!(smpl_chunk(&bytes), unhex(legacy), "{rate} Hz");
        let (_, info) = decode_all(bytes, usize::from(channels));
        assert_eq!(info.metadata.loops, [LoopRegion { start, end }]);
    }
}
