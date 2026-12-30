//! FFmpeg decode path. The process tests use the FFmpeg a program would find (bundled development
//! copy, `HYPERION_FFMPEG` or `PATH`) and are skipped with a note when there is none. The code
//! is the same on every platform; only the program differs.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::path::{Path, PathBuf};

use hyperion_core::AudioBuffer;

use super::*;

const RATE: u32 = 44_100;

/// A fresh, empty folder for one test.
fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("hyperion-ffmpeg-dec-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ffmpeg() -> Option<PathBuf> {
    match ffmpeg_tools::locate_installed(None) {
        Ok(t) => Some(t.ffmpeg),
        Err(e) => {
            eprintln!("skipped: {}", e.message());
            None
        }
    }
}

/// Puts the tone file `name` of `tests/data` at `to`: 1 kHz on the left, 440 Hz on the right,
/// both at half scale, 44.1 kHz. They are committed because the FFmpeg that ships writes no WMA
/// and no `.m4a`.
fn tones(name: &str, to: &Path) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name);
    std::fs::copy(from, to).unwrap();
}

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

/// Level of `freq` in `x` (Goertzel), as the amplitude of a sine.
fn tone_level(x: &[f32], freq: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / f64::from(RATE);
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in x {
        let s = f64::from(v) + coeff * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    2.0 * power.sqrt() / x.len() as f64
}

fn db(ratio: f64) -> f64 {
    20.0 * ratio.log10()
}

/// The middle of a decode, away from codec start-up and padding.
fn middle(x: &[f32]) -> &[f32] {
    let q = x.len() / 4;
    &x[q..x.len() - q]
}

/// Checks the decode of the tone file: format, rate, channels, length within `slack` frames,
/// each channel's tone at -6 dBFS within 0.5 dB and the other channel's tone 40 dB below it.
fn check_tones(dec: &mut dyn AudioDecoder, frames: usize, slack: usize) {
    assert_eq!(dec.info().format, FileFormat::Aac);
    assert_eq!(dec.info().sample_rate, RATE);
    assert_eq!(dec.info().channels, 2);
    let declared = dec.info().frames.unwrap() as usize;
    let all = decode_all(dec);
    assert_eq!(
        all.frames(),
        declared,
        "declared length is the decoded length"
    );
    assert!(
        declared.abs_diff(frames) <= slack,
        "{declared} frames, source {frames}"
    );
    for (ch, (own, other)) in [(1000.0, 440.0), (440.0, 1000.0)].into_iter().enumerate() {
        let x = middle(all.channel(ch));
        let level = db(tone_level(x, own) / 0.5);
        let leak = db(tone_level(x, other) / tone_level(x, own));
        assert!(level.abs() < 0.5, "channel {ch}: tone at {level:.2} dB");
        assert!(leak < -40.0, "channel {ch}: other tone at {leak:.1} dB");
    }
}

#[test]
fn the_command_reads_and_writes_files_by_protocol() {
    let cmd = ffmpeg_command(
        Path::new("ffmpeg"),
        Path::new("-i.wma"),
        Path::new("out.wav"),
        false,
    );
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let input = args.iter().position(|a| a == "-i").unwrap();
    assert_eq!(
        args[input + 1],
        "file:-i.wma",
        "a name never becomes an option"
    );
    assert_eq!(args.last().unwrap(), "file:out.wav");
    for want in ["-nostdin", "0:a:0", "pcm_f32le", "-rf64"] {
        assert!(args.iter().any(|a| a == want), "{want} in {args:?}");
    }
}

#[test]
fn an_untrimmed_decode_turns_off_ffmpegs_own_gapless_trim() {
    let args = |untrimmed| -> Vec<String> {
        ffmpeg_command(
            Path::new("ffmpeg"),
            Path::new("a.m4a"),
            Path::new("out.wav"),
            untrimmed,
        )
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
    };
    let raw = args(true);
    let input = raw.iter().position(|a| a == "-i").unwrap();
    // Input options: they must come before `-i` to reach the demuxer and the decoder.
    let before = &raw[..input];
    for pair in [["-flags2", "+skip_manual"], ["-ignore_editlist", "1"]] {
        assert!(
            before.windows(2).any(|w| w == pair),
            "{pair:?} before -i in {raw:?}"
        );
    }
    let plain = args(false);
    assert!(
        !plain
            .iter()
            .any(|a| a == "-flags2" || a == "-ignore_editlist"),
        "{plain:?}"
    );
}

/// A 16-bit mono WAV at [`RATE`] whose sample `i` is `i % 30_000`.
fn ramp_wav(path: &Path, frames: usize) {
    let mut data = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        data.extend_from_slice(&((i % 30_000) as i16).to_le_bytes());
    }
    let mut w = b"RIFF".to_vec();
    w.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(data.len() as u32).to_le_bytes());
    w.extend_from_slice(&data);
    std::fs::write(path, w).unwrap();
}

/// Sample value back to the ramp index it was written from.
fn ramp_index(v: f32) -> u64 {
    (f64::from(v) * 32_768.0).round() as u64
}

#[test]
fn an_untrimmed_mp4_decode_is_served_without_its_delay_and_padding() {
    let dir = scratch("trim");
    let cached = dir.join("raw.wav");
    // The HE-AAC fixture's numbers: 68 packets of 2048 output frames, iTunSMPB delay 2112 and
    // padding 1370 counted at the 22.05 kHz core rate.
    let total = 68 * 2048;
    ramp_wav(&cached, total);
    let gapless = crate::sym::Mp4Gapless {
        delay: 2112,
        padding: 1370,
        rate: 22_050,
    };
    let mut dec = FfmpegDecoder::from_cache(&cached, Some(gapless)).unwrap();
    assert_eq!(dec.info().frames, Some(132_300), "the 3 s source exactly");
    let all = decode_all(&mut dec);
    assert_eq!(all.frames(), 132_300, "reading stops at the end padding");
    assert_eq!(
        ramp_index(all.channel(0)[0]),
        4224,
        "starts after the delay"
    );
    assert_eq!(
        ramp_index(all.channel(0)[132_299]),
        (4224 + 132_299) % 30_000,
        "ends before the padding"
    );
    // Seeking counts in source frames.
    dec.seek(10).unwrap();
    let mut buf = AudioBuffer::new(1, 4);
    assert_eq!(dec.read(&mut buf.view_mut()).unwrap(), 4);
    assert_eq!(ramp_index(buf.channel(0)[0]), 4234);
    dec.seek(132_298).unwrap();
    assert_eq!(dec.read(&mut buf.view_mut()).unwrap(), 2, "two frames left");
    dec.seek(1 << 40).unwrap();
    assert_eq!(dec.read(&mut buf.view_mut()).unwrap(), 0);
    // Without gapless data the whole decode is the file.
    let whole = FfmpegDecoder::from_cache(&cached, None).unwrap();
    assert_eq!(whole.info().frames, Some(total as u64));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn he_aac_through_ffmpeg_is_the_source_length_whatever_its_version() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let dir = scratch("he-aac");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/he_aac_tone.m4a");
    let mut dec = FfmpegDecoder::open(&fixture, &ffmpeg, &dir.join("cache")).unwrap();
    assert_eq!(dec.info().sample_rate, RATE, "SBR output rate");
    assert_eq!(dec.info().frames, Some(3 * u64::from(RATE)));
    // The raw decode is whole packets, so the trim came from the container, not from FFmpeg.
    let raw = std::fs::metadata(dec.cached_path()).unwrap().len();
    assert!(raw >= 68 * 2048 * 8, "untrimmed cache: {raw} bytes");
    let all = decode_all(&mut dec);
    assert_eq!(all.frames(), 3 * RATE as usize);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_cache_name_follows_the_source() {
    let dir = scratch("name");
    let src = dir.join("My Song (live).wma");
    std::fs::write(&src, b"one").unwrap();
    let first = cache_name(&src).unwrap();
    assert!(first.starts_with("My_Song__live_-"), "{first}");
    assert!(
        Path::new(&first)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
    );
    assert_eq!(cache_name(&src).unwrap(), first, "same file, same name");
    std::fs::write(&src, b"three").unwrap();
    assert_ne!(
        cache_name(&src).unwrap(),
        first,
        "a changed file decodes again"
    );
    assert!(matches!(
        cache_name(&dir.join("missing.wma")),
        Err(AudioFileError::Io(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pruning_drops_the_oldest_decodes_first() {
    let dir = scratch("prune");
    let names = [
        "a-0000000000000001.wav",
        "b-0000000000000002.wav",
        "c-00000000000000ff.wav",
        "d-e_f-fedcba9876543210.wav",
    ];
    for (i, name) in names.iter().enumerate() {
        let path = dir.join(name);
        std::fs::write(&path, vec![0u8; 1000]).unwrap();
        let t = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + i as u64 * 60);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }
    std::fs::write(dir.join("notes.txt"), vec![0u8; 5000]).unwrap();
    // 4000 bytes of decodes, 2500 allowed, the oldest one kept on request.
    let keep = dir.join(names[0]);
    assert_eq!(prune_cache(&dir, 2500, Some(&keep)), 2);
    assert!(keep.exists());
    assert!(!dir.join(names[1]).exists());
    assert!(!dir.join(names[2]).exists());
    assert!(dir.join(names[3]).exists());
    assert!(dir.join("notes.txt").exists(), "only decodes are pruned");
    assert_eq!(prune_cache(&dir, 2500, None), 0, "already within the limit");
    assert_eq!(prune_cache(&dir.join("nowhere"), 0, None), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A cache folder that points at (or was filled with) the user's own recordings: pruning removes
/// only what the cache wrote itself.
#[test]
fn pruning_never_deletes_a_wav_the_cache_did_not_write() {
    let dir = scratch("prune-foreign");
    let source = dir.join("My Song (1).m4a");
    std::fs::write(&source, b"x").unwrap();
    let ours = dir.join(cache_name(&source).unwrap());
    std::fs::write(&ours, [0u8; 100]).unwrap();
    let foreign = [
        "Song.wav",
        "take-12.wav",
        "vocal-0123456789ABCDEF.wav",
        "vocal-0123456789abcde.wav",
        "vocal-0123456789abcdefa.wav",
        "-0123456789abcdef.wav",
        "0123456789abcdef.wav",
        "vocal-0123456789abcdef.WAV.bak",
    ];
    for name in foreign {
        std::fs::write(dir.join(name), [0u8; 100]).unwrap();
    }
    assert_eq!(prune_cache(&dir, 0, None), 1);
    assert!(!ours.exists(), "an old decode is still cleaned");
    for name in foreign {
        assert!(dir.join(name).exists(), "{name} was deleted");
    }
    assert!(source.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn candidates_are_chosen_by_content_or_extension() {
    let mut asf = vec![
        0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE,
        0x6C,
    ];
    asf.extend_from_slice(&[0; 8]);
    assert!(looks_like_ffmpeg_format(&asf));
    assert!(looks_like_ffmpeg_format(b"\0\0\0\x20ftypM4A "));
    assert!(looks_like_ffmpeg_format(&[0xFF, 0xF1, 0x50, 0x80]));
    assert!(looks_like_ffmpeg_format(&[0x1A, 0x45, 0xDF, 0xA3, 0x01]));
    assert!(looks_like_ffmpeg_format(b"caff\0\x01"));
    assert!(
        !looks_like_ffmpeg_format(&[0xFF, 0xFB, 0x90, 0x00]),
        "MP3 is built in"
    );
    assert!(!looks_like_ffmpeg_format(b"RIFF\0\0\0\0WAVE"));
    assert!(!looks_like_ffmpeg_format(b""));

    let dir = scratch("candidate");
    let plain = dir.join("notes.dat");
    std::fs::write(&plain, b"hello").unwrap();
    assert!(!is_ffmpeg_candidate(&plain));
    let by_name = dir.join("track.WMA");
    std::fs::write(&by_name, b"hello").unwrap();
    assert!(is_ffmpeg_candidate(&by_name));
    let by_content = dir.join("track.bin");
    std::fs::write(&by_content, &asf).unwrap();
    assert!(is_ffmpeg_candidate(&by_content));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_that_is_no_candidate_keeps_the_built_in_answer() {
    let dir = scratch("keep");
    let plain = dir.join("notes.dat");
    std::fs::write(&plain, vec![0x42u8; 5000]).unwrap();
    let first = AudioFileError::UnsupportedFormat("built-in reason".into());
    let err = fallback(&plain, first.clone()).err().unwrap();
    assert_eq!(err, first);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_missing_message_names_the_chosen_location() {
    assert_eq!(missing_message(ToolsError::Missing), NEEDS_FFMPEG_MESSAGE);
    let setting = missing_message(ToolsError::SettingInvalid);
    assert!(setting.starts_with(NEEDS_FFMPEG_MESSAGE));
    assert!(setting.ends_with(ffmpeg_tools::SETTING_INVALID_MESSAGE));
    assert!(missing_message(ToolsError::EnvInvalid).ends_with(ffmpeg_tools::ENV_INVALID_MESSAGE));
}

#[test]
fn a_program_that_cannot_start_leaves_nothing_behind() {
    let dir = scratch("nostart");
    let src = dir.join("in.wma");
    std::fs::write(&src, b"whatever").unwrap();
    let cache = dir.join("cache");
    let err = FfmpegDecoder::open(&src, &dir.join("no-such-ffmpeg"), &cache)
        .err()
        .unwrap();
    assert!(matches!(err, AudioFileError::UnsupportedFormat(_)), "{err}");
    assert_eq!(
        std::fs::read_dir(&cache).unwrap().count(),
        0,
        "no part file left"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wma_decodes_with_its_tones_and_seeks_exactly() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let dir = scratch("wma");
    let frames = 2 * RATE as usize;
    let wma = dir.join("tones.wma");
    tones("tones-2s.wma", &wma);
    let cache = dir.join("cache");

    let mut dec = FfmpegDecoder::open(&wma, &ffmpeg, &cache).unwrap();
    // WMA frames are 2048 samples; the stream is padded to whole frames.
    check_tones(&mut dec, frames, 4096);

    // Seeking is sample-exact against a straight read.
    let mut dec = FfmpegDecoder::open(&wma, &ffmpeg, &cache).unwrap();
    let all = decode_all(&mut dec);
    for at in [0usize, 1, 12_345, frames / 2] {
        dec.seek(at as u64).unwrap();
        let mut buf = AudioBuffer::new(2, 256);
        let n = dec.read(&mut buf.view_mut()).unwrap();
        assert_eq!(n, 256);
        for ch in 0..2 {
            assert_eq!(buf.channel(ch), &all.channel(ch)[at..at + 256], "seek {at}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_decode_is_reused_until_the_source_changes() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let dir = scratch("reuse");
    let wma = dir.join("tones.wma");
    tones("tones-2s.wma", &wma);
    let cache = dir.join("cache");
    let first = FfmpegDecoder::open(&wma, &ffmpeg, &cache).unwrap();
    let cached = first.cached_path().to_path_buf();
    drop(first);
    // A second open needs no FFmpeg: it reads the cache.
    let again = FfmpegDecoder::open(&wma, &dir.join("no-such-ffmpeg"), &cache).unwrap();
    assert_eq!(again.cached_path(), cached);
    drop(again);
    // A changed source is decoded again under a new name.
    tones("tones-500ms.wma", &wma);
    let changed = FfmpegDecoder::open(&wma, &ffmpeg, &cache).unwrap();
    assert_ne!(changed.cached_path(), cached);
    assert!(changed.info().frames.unwrap() < u64::from(RATE));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn aac_in_mp4_decodes_through_ffmpeg_like_the_built_in_decoder() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let dir = scratch("aac");
    let frames = 2 * RATE as usize;
    let m4a = dir.join("tones.m4a");
    tones("tones-2s.m4a", &m4a);
    let mut dec = FfmpegDecoder::open(&m4a, &ffmpeg, &dir.join("cache")).unwrap();
    // AAC frames are 1024 samples; the MP4 edit list trims the priming.
    check_tones(&mut dec, frames, 2048);
    // The packet decoder (the system's, or the built-in one) hears the same tones at the same level.
    let mut built_in = match crate::open_reader(File::open(&m4a).unwrap(), Some("m4a")) {
        Ok(dec) => dec,
        Err(AudioFileError::UnsupportedFormat(why)) if cfg!(not(feature = "aac")) => {
            eprintln!("no packet decoder to compare with: {why}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let theirs = decode_all(built_in.as_mut());
    dec.seek(0).unwrap();
    let ours = decode_all(&mut dec);
    for (ch, f) in [(0, 1000.0), (1, 440.0)] {
        let a = tone_level(middle(ours.channel(ch)), f);
        let b = tone_level(middle(theirs.channel(ch)), f);
        assert!(db(a / b).abs() < 0.1, "channel {ch}: {a} vs {b}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_ffmpeg_cannot_decode_reports_both_reasons() {
    let Some(_) = ffmpeg() else { return };
    let dir = scratch("broken");
    let src = dir.join("broken.wma");
    std::fs::write(&src, vec![0x42u8; 5000]).unwrap();
    let first = AudioFileError::UnsupportedFormat("built-in reason".into());
    let err = fallback(&src, first).err().unwrap();
    let AudioFileError::UnsupportedFormat(text) = err else {
        panic!("{err}")
    };
    assert!(text.starts_with("built-in reason; "), "{text}");
    assert!(text.contains("FFmpeg could not decode"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `open` takes this path where no OS codec is built in (Linux; here Windows without `aac-mf`).
#[cfg(not(any(
    all(windows, feature = "aac-mf"),
    all(target_os = "macos", feature = "os-codecs")
)))]
#[test]
fn open_falls_back_to_ffmpeg_for_wma() {
    let Some(_) = ffmpeg() else { return };
    let dir = scratch("open");
    let frames = 2 * RATE as usize;
    let wma = dir.join("tones.wma");
    tones("tones-2s.wma", &wma);
    let mut dec = crate::open(&wma).unwrap();
    check_tones(dec.as_mut(), frames, 4096);
    let _ = std::fs::remove_dir_all(&dir);
}
