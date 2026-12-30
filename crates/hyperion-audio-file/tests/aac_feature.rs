//! AAC-LC decodes in process only through the built-in decoder (feature `aac`) or the system's
//! (`aac-mf` on Windows, `os-codecs` on macOS); without them the file is refused with a plain
//! reason, never with a panic.
#![allow(clippy::unwrap_used)]

use std::io::Cursor;

use hyperion_audio_file::{AudioFileError, open, open_reader};
use hyperion_core::AudioBuffer;

/// `he_aac_tone.m4a` with its SBR flag cleared: the plain AAC-LC core at 22.05 kHz.
fn aac_lc() -> Vec<u8> {
    let mut bytes = include_bytes!("data/he_aac_tone.m4a").to_vec();
    let config = [0x13, 0x90, 0x56, 0xE5, 0xA0];
    let at = bytes.windows(5).position(|w| w == config).unwrap();
    bytes[at + 4] = 0x20;
    bytes
}

#[test]
fn the_features_decide_whether_aac_lc_decodes() {
    // 44.1 kHz: the Windows decoder leaves rates up to 24 kHz to FFmpeg.
    let bytes = include_bytes!("data/lc_sweep_stereo_44100.m4a");
    let decoded = match open_reader(Cursor::new(&bytes[..]), Some("m4a")) {
        Ok(mut dec) => {
            assert_eq!(dec.info().sample_rate, 44_100);
            let mut buf = AudioBuffer::new(2, 4096);
            dec.seek(22_050).unwrap();
            assert_eq!(dec.read(&mut buf.view_mut()).unwrap(), 4096);
            assert!(buf.channel(0).iter().any(|v| v.abs() > 0.25));
            Ok(())
        }
        Err(AudioFileError::UnsupportedFormat(why)) => {
            assert!(why.contains("AAC"), "{why}");
            Err(why)
        }
        Err(e) => panic!("{e}"),
    };
    assert_eq!(
        decoded.is_ok(),
        cfg!(any(
            feature = "aac",
            all(windows, feature = "aac-mf"),
            all(target_os = "macos", feature = "os-codecs")
        )),
        "{decoded:?}"
    );
}

/// Raw ADTS frames: a valid header (AAC-LC, 44.1 kHz, stereo) with empty payloads.
#[test]
fn raw_adts_is_left_to_open() {
    let mut frame = [0u8; 128];
    frame[..7].copy_from_slice(&[0xFF, 0xF1, 0x50, 0x80, 0x10, 0x1F, 0xFC]);
    let result = open_reader(Cursor::new(frame.repeat(64)), Some("aac"));
    assert!(matches!(result, Err(AudioFileError::UnsupportedFormat(_))));
}

/// `open` may still find a system codec or FFmpeg; when it finds none, it says so.
#[test]
fn open_decodes_or_refuses_an_aac_file() {
    let path = std::env::temp_dir().join(format!("hyperion_aac_{}.m4a", std::process::id()));
    std::fs::write(&path, aac_lc()).unwrap();
    let result = open(&path);
    let _ = std::fs::remove_file(&path);
    if let Err(e) = result {
        let AudioFileError::UnsupportedFormat(why) = e else {
            panic!("{e}")
        };
        // Without a system codec the last try is FFmpeg, which may not be installed.
        assert!(why.contains("AAC") || why.contains("FFmpeg"), "{why}");
    }
}
