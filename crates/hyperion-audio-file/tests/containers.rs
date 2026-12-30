//! Pure-Rust container paths (Matroska/WebM, CAF) through symphonia. This is the default decode
//! path on every platform (on macOS/Linux there is no OS-codec fallback), so these tests run
//! the same code on Windows that ships elsewhere.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp
)]

use std::io::Cursor;

use hyperion_audio_file::{AudioDecoder, AudioFileError, FileFormat, open_reader};
use hyperion_core::AudioBuffer;

// ---- minimal EBML / Matroska writer ------------------------------------------------------

fn vint_size(n: usize) -> Vec<u8> {
    // 8-byte size vint: 0x01 followed by 7 bytes.
    let mut v = vec![0x01];
    v.extend_from_slice(&(n as u64).to_be_bytes()[1..]);
    v
}

fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend(vint_size(body.len()));
    v.extend_from_slice(body);
    v
}

fn uint(id: &[u8], x: u64) -> Vec<u8> {
    el(id, &x.to_be_bytes())
}

fn float(id: &[u8], x: f64) -> Vec<u8> {
    el(id, &x.to_be_bytes())
}

/// Test signal: channel `ch`, frame `i`, as 16-bit integers.
fn sample(ch: usize, i: usize) -> i16 {
    (((i * 37 + ch * 1000) % 4000) as i32 - 2000) as i16
}

/// EBML header + Segment(Info, Tracks(`track`), `clusters`), 1 ms timestamp scale.
fn mkv_wrap(doc_type: &str, duration_ms: f64, track: Vec<u8>, clusters: Vec<u8>) -> Vec<u8> {
    let header = [
        uint(&[0x42, 0x86], 1),
        uint(&[0x42, 0xF7], 1),
        uint(&[0x42, 0xF2], 4),
        uint(&[0x42, 0xF3], 8),
        el(&[0x42, 0x82], doc_type.as_bytes()),
        uint(&[0x42, 0x87], 4),
        uint(&[0x42, 0x85], 2),
    ]
    .concat();
    let ebml = el(&[0x1A, 0x45, 0xDF, 0xA3], &header);
    let info = el(
        &[0x15, 0x49, 0xA9, 0x66],
        &[
            uint(&[0x2A, 0xD7, 0xB1], 1_000_000),
            float(&[0x44, 0x89], duration_ms),
            el(&[0x4D, 0x80], b"hyperion-test"),
            el(&[0x57, 0x41], b"hyperion-test"),
        ]
        .concat(),
    );
    let tracks = el(&[0x16, 0x54, 0xAE, 0x6B], &track);
    let segment = el(
        &[0x18, 0x53, 0x80, 0x67],
        &[info, tracks, clusters].concat(),
    );
    [ebml, segment].concat()
}

/// A Matroska (or WebM) file with one 16-bit little-endian PCM track, `frames` frames, cut into
/// clusters of 4800 frames (100 ms at 48 kHz).
fn mkv_pcm(doc_type: &str, channels: usize, frames: usize) -> Vec<u8> {
    const RATE: usize = 48_000;
    const PER_CLUSTER: usize = 4800;
    let audio = el(
        &[0xE1],
        &[
            float(&[0xB5], RATE as f64),
            uint(&[0x9F], channels as u64),
            uint(&[0x62, 0x64], 16),
        ]
        .concat(),
    );
    let track = el(
        &[0xAE],
        &[
            uint(&[0xD7], 1),
            uint(&[0x73, 0xC5], 1),
            uint(&[0x83], 2),
            el(&[0x86], b"A_PCM/INT/LIT"),
            audio,
        ]
        .concat(),
    );
    let mut clusters = Vec::new();
    let mut at = 0;
    while at < frames {
        let n = PER_CLUSTER.min(frames - at);
        let mut block = vec![0x81, 0x00, 0x00, 0x80]; // track 1, relative time 0, keyframe
        for i in at..at + n {
            for ch in 0..channels {
                block.extend_from_slice(&sample(ch, i).to_le_bytes());
            }
        }
        let ms = (at * 1000 / RATE) as u64;
        clusters.extend(el(
            &[0x1F, 0x43, 0xB6, 0x75],
            &[uint(&[0xE7], ms), el(&[0xA3], &block)].concat(),
        ));
        at += n;
    }
    mkv_wrap(
        doc_type,
        frames as f64 * 1000.0 / RATE as f64,
        track,
        clusters,
    )
}

// ---- minimal CAF writer --------------------------------------------------------------------

fn caf_pcm(channels: usize, frames: usize) -> Vec<u8> {
    let mut v = b"caff".to_vec();
    v.extend_from_slice(&1u16.to_be_bytes());
    v.extend_from_slice(&0u16.to_be_bytes());
    let mut desc = Vec::new();
    desc.extend_from_slice(&44_100f64.to_be_bytes());
    desc.extend_from_slice(b"lpcm");
    desc.extend_from_slice(&2u32.to_be_bytes()); // little-endian integer
    desc.extend_from_slice(&((2 * channels) as u32).to_be_bytes());
    desc.extend_from_slice(&1u32.to_be_bytes());
    desc.extend_from_slice(&(channels as u32).to_be_bytes());
    desc.extend_from_slice(&16u32.to_be_bytes());
    v.extend_from_slice(b"desc");
    v.extend_from_slice(&(desc.len() as i64).to_be_bytes());
    v.extend(desc);
    let mut data = 0u32.to_be_bytes().to_vec(); // edit count
    for i in 0..frames {
        for ch in 0..channels {
            data.extend_from_slice(&sample(ch, i).to_le_bytes());
        }
    }
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(data.len() as i64).to_be_bytes());
    v.extend(data);
    v
}

// ---- helpers ---------------------------------------------------------------------------------

fn decode_all(dec: &mut dyn AudioDecoder, channels: usize, max: usize) -> AudioBuffer {
    let mut buf = AudioBuffer::new(channels, max);
    let mut got = 0;
    while got < max {
        let mut v = buf.view_mut();
        let mut part = v.slice_mut(got..(got + 1000).min(max));
        let n = dec.read(&mut part).unwrap();
        if n == 0 {
            break;
        }
        got += n;
    }
    buf.set_frames(got);
    buf
}

fn assert_signal(buf: &AudioBuffer, from: usize) {
    for ch in 0..buf.num_channels() {
        for (k, s) in buf.channel(ch).iter().enumerate() {
            let want = f32::from(sample(ch, from + k)) / 32_768.0;
            assert_eq!(*s, want, "ch{ch} frame {}", from + k);
        }
    }
}

// ---- tests -----------------------------------------------------------------------------------

#[test]
fn matroska_pcm_decodes_bit_exact() {
    let frames = 20_000;
    let bytes = mkv_pcm("matroska", 2, frames);
    let mut dec = open_reader(Cursor::new(bytes), Some("mka")).unwrap();
    assert_eq!(dec.info().sample_rate, 48_000);
    assert_eq!(dec.info().channels, 2);
    assert_eq!(dec.info().format, FileFormat::Wav);
    let all = decode_all(dec.as_mut(), 2, frames + 1000);
    assert_eq!(all.frames(), frames);
    assert_signal(&all, 0);
}

#[test]
fn webm_doctype_and_multichannel_decode() {
    let frames = 9_600;
    let bytes = mkv_pcm("webm", 6, frames);
    // The extension is only a hint: a wrong one does not matter.
    let mut dec = open_reader(Cursor::new(bytes), Some("wav")).unwrap();
    assert_eq!(dec.info().channels, 6);
    let all = decode_all(dec.as_mut(), 6, frames + 1000);
    assert_eq!(all.frames(), frames);
    assert_signal(&all, 0);
}

#[test]
fn matroska_seek_lands_on_the_right_frame() {
    let frames = 48_000;
    let bytes = mkv_pcm("matroska", 1, frames);
    let mut dec = open_reader(Cursor::new(bytes), None).unwrap();
    for target in [24_000usize, 4_801, 100, 47_000, 0] {
        dec.seek(target as u64).unwrap();
        let mut buf = AudioBuffer::new(1, 500);
        let n = dec.read(&mut buf.view_mut()).unwrap();
        assert_eq!(n, 500.min(frames - target), "seek {target}");
        buf.set_frames(n);
        assert_signal(&buf, target);
    }
}

#[test]
fn caf_pcm_decodes_bit_exact() {
    let frames = 5000;
    let bytes = caf_pcm(2, frames);
    let mut dec = open_reader(Cursor::new(bytes), Some("caf")).unwrap();
    assert_eq!(dec.info().sample_rate, 44_100);
    assert_eq!(dec.info().format, FileFormat::Wav);
    let all = decode_all(dec.as_mut(), 2, frames + 1000);
    assert_eq!(all.frames(), frames);
    assert_signal(&all, 0);
}

#[test]
fn truncated_and_corrupted_containers_never_panic() {
    let mkv = mkv_pcm("matroska", 2, 9_600);
    let caf = caf_pcm(2, 2000);
    for bytes in [&mkv, &caf] {
        let mut cuts: Vec<usize> = (0..64.min(bytes.len())).collect();
        cuts.extend([bytes.len() / 3, bytes.len() / 2, bytes.len() - 5]);
        for cut in cuts {
            if let Ok(mut dec) = open_reader(Cursor::new(bytes[..cut].to_vec()), None) {
                let mut buf = AudioBuffer::new(2, 4096);
                for _ in 0..16 {
                    match dec.read(&mut buf.view_mut()) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        }
        // Flip bytes across the header region.
        let mut seed = 0x1234_5678u32;
        for _ in 0..200 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let mut b = bytes.clone();
            let at = (seed as usize >> 8) % 256.min(b.len());
            b[at] ^= (seed >> 24) as u8 | 1;
            if let Ok(mut dec) = open_reader(Cursor::new(b), None) {
                let mut buf = AudioBuffer::new(2, 4096);
                for _ in 0..16 {
                    match dec.read(&mut buf.view_mut()) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        }
    }
}

#[test]
fn an_unknown_codec_in_matroska_is_unsupported_not_corrupt() {
    // Same file with a codec symphonia does not decode.
    let bytes = mkv_pcm("matroska", 2, 4800);
    let needle = b"A_PCM/INT/LIT";
    let at = bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .unwrap();
    let mut b = bytes.clone();
    b[at..at + needle.len()].copy_from_slice(b"A_TTA1\0\0\0\0\0\0\0");
    match open_reader(Cursor::new(b), None) {
        Err(AudioFileError::UnsupportedFormat(_)) => {}
        Err(e) => panic!("expected UnsupportedFormat, got {e}"),
        Ok(_) => panic!("TTA is not decodable"),
    }
}

// ---- Opus in Matroska/WebM (libopus, `opus` feature) ---------------------------------------

#[cfg(feature = "opus")]
mod opus_in_matroska {
    use super::*;

    const FRAME: usize = 960; // 20 ms
    const PRE_SKIP: usize = 312;

    fn opus_head(channels: u8) -> Vec<u8> {
        let mut h = b"OpusHead".to_vec();
        h.push(1);
        h.push(channels);
        h.extend_from_slice(&(PRE_SKIP as u16).to_le_bytes());
        h.extend_from_slice(&48_000u32.to_le_bytes());
        h.extend_from_slice(&0i16.to_le_bytes());
        h.push(0); // mapping family 0
        h
    }

    /// Stereo Opus packets of a two-tone signal, `packets` x 20 ms.
    fn packets(packets: usize) -> Vec<Vec<u8>> {
        let mut enc =
            opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
        let mut out = Vec::new();
        let mut pcm = vec![0f32; FRAME * 2];
        let mut buf = vec![0u8; 4000];
        for p in 0..packets {
            for i in 0..FRAME {
                let t = (p * FRAME + i) as f32 / 48_000.0;
                pcm[2 * i] = 0.4 * (std::f32::consts::TAU * 440.0 * t).sin();
                pcm[2 * i + 1] = 0.3 * (std::f32::consts::TAU * 660.0 * t).sin();
            }
            let n = enc.encode_float(&pcm, &mut buf).unwrap();
            out.push(buf[..n].to_vec());
        }
        out
    }

    /// WebM with an `A_OPUS` track, five 20 ms packets per cluster. Block timestamps count the
    /// decoded stream including the pre-skip (Matroska rule); `codec_delay` writes CodecDelay.
    fn webm_opus(packets: &[Vec<u8>], head: Option<&[u8]>, codec_delay: bool) -> Vec<u8> {
        let audio = el(
            &[0xE1],
            &[float(&[0xB5], 48_000.0), uint(&[0x9F], 2)].concat(),
        );
        let mut body = vec![
            uint(&[0xD7], 1),
            uint(&[0x73, 0xC5], 1),
            uint(&[0x83], 2),
            el(&[0x86], b"A_OPUS"),
            uint(&[0x56, 0xBB], 80_000_000), // SeekPreRoll
        ];
        if let Some(h) = head {
            body.push(el(&[0x63, 0xA2], h));
        }
        if codec_delay {
            body.push(uint(
                &[0x56, 0xAA],
                (PRE_SKIP as u64) * 1_000_000_000 / 48_000,
            ));
        }
        body.push(audio);
        let track = el(&[0xAE], &body.concat());
        let mut clusters = Vec::new();
        for (c, chunk) in packets.chunks(5).enumerate() {
            let mut cluster = uint(&[0xE7], (c * 100) as u64);
            for (k, p) in chunk.iter().enumerate() {
                let rel = (k * 20) as i16;
                let mut block = vec![0x81];
                block.extend_from_slice(&rel.to_be_bytes());
                block.push(0x80);
                block.extend_from_slice(p);
                cluster.extend(el(&[0xA3], &block));
            }
            clusters.extend(el(&[0x1F, 0x43, 0xB6, 0x75], &cluster));
        }
        mkv_wrap("webm", packets.len() as f64 * 20.0, track, clusters)
    }

    /// Straight libopus decode of the packets with the pre-skip dropped.
    fn reference(packets: &[Vec<u8>]) -> AudioBuffer {
        let mut dec = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 5760 * 2];
        let mut l = Vec::new();
        let mut r = Vec::new();
        for p in packets {
            let n = dec.decode_float(p, &mut pcm, false).unwrap();
            for i in 0..n {
                l.push(pcm[2 * i]);
                r.push(pcm[2 * i + 1]);
            }
        }
        let frames = l.len() - PRE_SKIP;
        let mut b = AudioBuffer::new(2, frames);
        b.channel_mut(0).copy_from_slice(&l[PRE_SKIP..]);
        b.channel_mut(1).copy_from_slice(&r[PRE_SKIP..]);
        b
    }

    #[test]
    fn webm_opus_decodes_like_libopus_with_the_pre_skip_dropped() {
        let pk = packets(100); // 2 s
        let want = reference(&pk);
        // With and without CodecDelay (some muxers omit it): the same samples either way, though
        // the demuxer rounds a 6.5 ms CodecDelay to whole milliseconds.
        for codec_delay in [true, false] {
            let bytes = webm_opus(&pk, Some(&opus_head(2)), codec_delay);
            let mut dec = open_reader(Cursor::new(bytes), Some("webm")).unwrap();
            assert_eq!(dec.info().format, FileFormat::Opus);
            assert_eq!(dec.info().sample_rate, 48_000);
            assert_eq!(dec.info().channels, 2);
            let all = decode_all(dec.as_mut(), 2, want.frames() + 5000);
            assert_eq!(all.frames(), want.frames(), "codec_delay {codec_delay}");
            for ch in 0..2 {
                assert_eq!(
                    all.channel(ch),
                    want.channel(ch),
                    "ch{ch} delay {codec_delay}"
                );
            }
        }
    }

    #[test]
    fn webm_opus_seeks_land_on_the_right_frame() {
        let pk = packets(150); // 3 s
        let want = reference(&pk);
        for codec_delay in [true, false] {
            let bytes = webm_opus(&pk, Some(&opus_head(2)), codec_delay);
            let mut dec = open_reader(Cursor::new(bytes), None).unwrap();
            for target in [72_000usize, 961, 30_000, 140_000, 0, 50] {
                dec.seek(target as u64).unwrap();
                let mut buf = AudioBuffer::new(2, 2000);
                let n = dec.read(&mut buf.view_mut()).unwrap();
                assert_eq!(n, 2000.min(want.frames() - target), "seek {target}");
                // After the decoder warm-up the output converges on sequential decoding (libopus
                // does not converge bit-exactly after a reset; measured ~3e-3). One frame off
                // would already differ by ~0.023 on the 440 Hz tone (0.4 * 2pi * 440 / 48000).
                for ch in 0..2 {
                    let got = &buf.channel(ch)[..n];
                    let exp = &want.channel(ch)[target..target + n];
                    let err = got
                        .iter()
                        .zip(exp)
                        .map(|(a, b)| (a - b).abs())
                        .fold(0.0f32, f32::max);
                    assert!(
                        err < 1e-2,
                        "seek {target} ch{ch} delay {codec_delay}: {err}"
                    );
                }
            }
        }
    }

    #[test]
    fn broken_opus_tracks_error_or_skip_without_panicking() {
        let pk = packets(20);
        // No CodecPrivate: no OpusHead to configure the decoder.
        let bytes = webm_opus(&pk, None, true);
        assert!(matches!(
            open_reader(Cursor::new(bytes), None),
            Err(AudioFileError::Corrupt(_))
        ));
        // A head that is not an OpusHead, or with a bad mapping table.
        let mut bad = opus_head(2);
        bad[0] = b'X';
        assert!(open_reader(Cursor::new(webm_opus(&pk, Some(&bad), true)), None).is_err());
        let mut fam1 = opus_head(6);
        fam1[18] = 1;
        fam1.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]); // zero streams
        assert!(matches!(
            open_reader(Cursor::new(webm_opus(&pk, Some(&fam1), true)), None),
            Err(AudioFileError::Corrupt(_))
        ));
        // Garbage packets are dropped; the rest still decodes.
        let mut junk = pk.clone();
        junk[7] = vec![0xFF; 3];
        junk[8] = vec![0x03];
        let bytes = webm_opus(&junk, Some(&opus_head(2)), true);
        let mut dec = open_reader(Cursor::new(bytes), None).unwrap();
        let all = decode_all(dec.as_mut(), 2, 40_000);
        assert!(all.frames() > 10 * FRAME);
        // Truncation anywhere never panics.
        let bytes = webm_opus(&pk, Some(&opus_head(2)), true);
        for cut in (0..bytes.len()).step_by(37) {
            if let Ok(mut dec) = open_reader(Cursor::new(bytes[..cut].to_vec()), None) {
                let mut buf = AudioBuffer::new(2, 4096);
                for _ in 0..16 {
                    match dec.read(&mut buf.view_mut()) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        }
    }
}
