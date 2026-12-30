//! A real HE-AAC file (AAC with SBR, `tests/data/he_aac_tone.m4a`) opens at its full output rate on
//! every platform: Media Foundation (Windows, `aac-mf`), AudioToolbox (macOS, `os-codecs`) or the
//! FFmpeg fallback (Linux and builds without OS codecs). symphonia decodes AAC-LC only, so the file
//! must not be played as its 22.05 kHz core.
//!
//! The fixture is 3 s of a 1 kHz tone on the left and 440 Hz on the right, both at half scale,
//! 44.1 kHz stereo, encoded by Apple's HE-AAC encoder (`afconvert -d aach -b 64000`, 2026-12-08).
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::print_stderr,
    reason = "test helpers; skip notices go to the test log"
)]

use std::path::Path;

use hyperion_audio_file::{AudioDecoder, AudioFileError};
use hyperion_core::AudioBuffer;

const SOURCE_FRAMES: usize = 3 * 44_100;

fn decode_all(dec: &mut dyn AudioDecoder) -> AudioBuffer {
    let channels = usize::from(dec.info().channels);
    let mut planes = vec![Vec::new(); channels];
    let mut buf = AudioBuffer::new(channels, 4096);
    loop {
        let n = dec.read(&mut buf.view_mut()).unwrap();
        if n == 0 {
            break;
        }
        for (ch, plane) in planes.iter_mut().enumerate() {
            plane.extend_from_slice(&buf.channel(ch)[..n]);
        }
    }
    let mut out = AudioBuffer::new(channels, planes[0].len());
    for (ch, plane) in planes.iter().enumerate() {
        out.channel_mut(ch).copy_from_slice(plane);
    }
    out
}

/// Amplitude of `freq` in `x` (Goertzel).
fn tone_level(x: &[f32], freq: f64, rate: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / rate;
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in x {
        let s = f64::from(v) + coeff * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    2.0 * (s1 * s1 + s2 * s2 - coeff * s1 * s2).sqrt() / x.len() as f64
}

#[test]
fn he_aac_opens_at_its_output_rate_with_both_tones() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/he_aac_tone.m4a");
    let mut dec = match hyperion_audio_file::open(&path) {
        Ok(dec) => dec,
        // Only when no decoder for HE-AAC exists on this machine (no OS codec feature and no
        // FFmpeg installed): the fallback's own message says so.
        Err(AudioFileError::UnsupportedFormat(m)) if m.contains("FFmpeg") => {
            eprintln!("skipped: {m}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let info = dec.info().clone();
    assert_eq!(
        info.sample_rate, 44_100,
        "SBR output rate, not the 22.05 kHz core"
    );
    assert_eq!(info.channels, 2);
    let all = decode_all(dec.as_mut());
    if let Some(declared) = info.frames {
        assert_eq!(
            all.frames() as u64,
            declared,
            "declared length is the decoded length"
        );
    }
    // The container's iTunSMPB delay and padding are trimmed by every decoder path (Media
    // Foundation and FFmpeg trim from the container's numbers, whatever the FFmpeg version).
    assert_eq!(all.frames(), SOURCE_FRAMES, "the 3 s source exactly");
    // Start and end alignment: the tone runs from the first source frame to the last. The SBR
    // decoder's own delay (481 frames at the core rate, 962 at the output rate) is not part of
    // the iTunSMPB delay, so the tone is heard from about frame 966 on both Media Foundation and
    // FFmpeg, as it was in the 1.x app (Media Foundation, same trim). Left-over encoder priming
    // (2112 core frames = 4224) or a missing delay trim would start it far later, left-over
    // padding would add silence at the end.
    for ch in 0..2 {
        let x = all.channel(ch);
        let onset = x.iter().position(|v| v.abs() >= 0.25).unwrap();
        let last = x.iter().rposition(|v| v.abs() >= 0.25).unwrap();
        assert!(onset <= 1024, "channel {ch}: tone starts at frame {onset}");
        assert!(
            last >= SOURCE_FRAMES - 16,
            "channel {ch}: tone ends at frame {last}"
        );
    }
    for (ch, (own, other)) in [(1000.0, 440.0), (440.0, 1000.0)].into_iter().enumerate() {
        let x = all.channel(ch);
        let mid = &x[x.len() / 4..x.len() * 3 / 4];
        let level = 20.0 * (tone_level(mid, own, 44_100.0) / 0.5).log10();
        let leak =
            20.0 * (tone_level(mid, other, 44_100.0) / tone_level(mid, own, 44_100.0)).log10();
        assert!(level.abs() < 1.0, "channel {ch}: tone at {level:.2} dB");
        assert!(leak < -30.0, "channel {ch}: other tone at {leak:.1} dB");
    }
}
