//! AAC-LC through the system decoder and through FFmpeg: the frames, the length and the seek
//! positions a file always had. With the feature `aac` the built-in decoder is there to compare
//! with (null tests); without it the fixtures' own known signal is the reference.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::print_stderr,
    reason = "test helpers; figures and skip notices go to the test log"
)]

use std::f64::consts::PI;
use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use hyperion_core::AudioBuffer;

use super::{LcTrack, Source, is_adts};
use crate::ffmpeg_dec::FfmpegDecoder;
use crate::sym::{SymphoniaDecoder, aac_lc_info};
use crate::{AudioDecoder, AudioFileError};

/// Frames FFmpeg's encoder puts before the first source frame; the decoders keep them.
const DELAY: usize = 1024;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

type Planes = Vec<Vec<f32>>;

/// Reads up to `frames` frames in blocks that do not line up with AAC packets.
fn read(dec: &mut dyn AudioDecoder, frames: usize) -> Planes {
    let channels = usize::from(dec.info().channels);
    let mut planes = vec![Vec::new(); channels];
    let mut buf = AudioBuffer::new(channels, 777);
    while planes[0].len() < frames {
        let n = dec.read(&mut buf.view_mut()).unwrap();
        if n == 0 {
            break;
        }
        for (ch, plane) in planes.iter_mut().enumerate() {
            plane.extend_from_slice(&buf.channel(ch)[..n]);
        }
    }
    for plane in &mut planes {
        plane.truncate(frames);
    }
    planes
}

fn opened(name: &str) -> Option<Box<dyn AudioDecoder>> {
    match crate::open(fixture(name)) {
        Ok(dec) => Some(dec),
        // No system decoder in this build or on this machine, and no FFmpeg either.
        Err(AudioFileError::UnsupportedFormat(m)) if m.contains("FFmpeg") => {
            eprintln!("skipped: {m}");
            None
        }
        Err(e) => panic!("{name}: {e}"),
    }
}

fn power(x: impl Iterator<Item = f64>) -> f64 {
    x.map(|v| v * v).sum()
}

/// Level of `a - b` relative to `a`, dB.
fn residual_db(a: &[f32], b: &[f32]) -> f64 {
    let diff = power(a.iter().zip(b).map(|(a, b)| f64::from(a - b)));
    let signal = power(a.iter().map(|&a| f64::from(a)));
    10.0 * (diff.max(1e-30) / signal.max(1e-30)).log10()
}

/// The shift of `b` against `a` (positive: `b` is late) that leaves the smallest difference, over
/// 8192 frames in the middle.
fn best_lag(a: &[f32], b: &[f32]) -> isize {
    const REACH: usize = 2200;
    let len = a.len().min(b.len());
    let window = 8192.min(len - 2 * REACH);
    let at = (len - window) / 2;
    let a = &a[at..at + window];
    let error = |lag: isize| {
        let from = at.strict_add_signed(lag);
        power(
            a.iter()
                .zip(&b[from..from + window])
                .map(|(a, b)| f64::from(a - b)),
        )
    };
    (-(REACH as isize)..=REACH as isize)
        .min_by(|&x, &y| error(x).total_cmp(&error(y)))
        .unwrap()
}

/// The signals the fixtures were encoded from: a rising sweep on the left (and in the mono file),
/// a falling one on the right.
fn source_signal(channel: usize, frame: usize, rate: u32) -> f32 {
    let t = frame as f64 / f64::from(rate);
    let phase = if channel == 0 {
        200.0 * t + 400.0 * t * t
    } else {
        3000.0 * t - 500.0 * t * t
    };
    (0.4 * (2.0 * PI * phase).sin()) as f32
}

const FIXTURES: [(&str, u32, usize); 2] = [
    ("lc_sweep_stereo_44100.m4a", 44_100, 2),
    ("lc_sweep_mono_48000.m4a", 48_000, 1),
];

/// How far a decode may be from the signal it was encoded from. The encoder's own loss is up to
/// -14 dB on these sweeps; swapped channels or a wrong level are above 0 dB. Whether two decoders
/// agree is checked against each other, at -80 dB.
const ENCODER_LOSS_DB: f64 = -12.0;

/// `all` is the fixture's signal: 1.5 s, starting right after the encoder delay, channels in
/// order.
fn assert_source(name: &str, all: &Planes, rate: u32) {
    let frames = rate as usize * 3 / 2;
    for (ch, plane) in all.iter().enumerate() {
        let source: Vec<f32> = (0..frames).map(|i| source_signal(ch, i, rate)).collect();
        let decoded = &plane[DELAY..DELAY + frames];
        assert_eq!(best_lag(&source, decoded), 0, "{name} channel {ch}");
        let db = residual_db(&source, decoded);
        eprintln!("{name} channel {ch}: {db:.1} dB against the source");
        assert!(db < ENCODER_LOSS_DB, "{name} channel {ch}: {db:.1} dB");
    }
}

#[test]
fn aac_lc_keeps_its_first_frame_length_and_channel_order() {
    for (name, rate, channels) in FIXTURES {
        let Some(mut dec) = opened(name) else {
            continue;
        };
        let info = dec.info().clone();
        assert_eq!(
            (info.sample_rate, usize::from(info.channels)),
            (rate, channels)
        );
        let all = read(dec.as_mut(), usize::MAX);
        assert_eq!(
            all[0].len() as u64,
            info.frames.unwrap(),
            "{name}: declared length is the decoded length"
        );
        assert_source(name, &all, rate);
    }
}

#[test]
fn a_seek_in_aac_lc_gives_the_frames_of_a_straight_read() {
    for (name, _, _) in FIXTURES {
        let Some(mut dec) = opened(name) else {
            continue;
        };
        let all = read(dec.as_mut(), usize::MAX);
        let len = all[0].len();
        // Packet edges and their neighbours, the middle, backwards, the last frames.
        for at in [
            30_000,
            0,
            1023,
            1024,
            1025,
            40_960,
            40_959,
            12_345,
            len - 10,
        ] {
            dec.seek(at as u64).unwrap();
            let part = read(dec.as_mut(), 5000);
            for (ch, plane) in part.iter().enumerate() {
                let straight = &all[ch][at..(at + 5000).min(len)];
                assert_eq!(plane.len(), straight.len(), "{name} at {at}");
                let worst = plane
                    .iter()
                    .zip(straight)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0f32, f32::max);
                assert!(worst < 1e-6, "{name} channel {ch} at {at}: {worst}");
            }
        }
    }
}

/// A loop whose end is near the end of the file: the read before the jump back has made the decoder
/// look past the last packet, though not every frame was read.
#[test]
fn aac_lc_plays_on_after_a_jump_back_from_near_the_end() {
    const BACK: usize = 20_000;
    for (name, _, _) in FIXTURES {
        let Some(mut dec) = opened(name) else {
            continue;
        };
        let all = read(dec.as_mut(), usize::MAX);
        let len = all[0].len();
        for before_end in (800..4500).step_by(97) {
            dec.seek((len - before_end) as u64).unwrap();
            assert_eq!(read(dec.as_mut(), 777)[0].len(), 777);
            dec.seek(BACK as u64).unwrap();
            let part = read(dec.as_mut(), 2000);
            for (ch, plane) in part.iter().enumerate() {
                let db = residual_db(&all[ch][BACK..BACK + 2000], plane);
                assert!(
                    plane.len() == 2000 && db < -120.0,
                    "{name} channel {ch}, {before_end} before the end: {db:.1} dB"
                );
            }
        }
    }
}

#[test]
fn raw_aac_opens_as_the_same_sound() {
    let Some(mut dec) = opened("lc_sweep_stereo_44100.aac") else {
        return;
    };
    let info = dec.info();
    assert_eq!((info.sample_rate, info.channels), (44_100, 2));
    let all = read(dec.as_mut(), usize::MAX);
    let frames = 60_000;
    // The whole-file readers have always handled raw AAC; whether they keep the encoder delay is
    // theirs, so the start is searched here.
    let source: Vec<Vec<f32>> = (0..2)
        .map(|ch| (0..frames).map(|i| source_signal(ch, i, 44_100)).collect())
        .collect();
    let lag = best_lag(&source[0], &all[0]);
    eprintln!("raw AAC starts {lag} frames before the source");
    assert!((0..=2112).contains(&lag));
    let lag = lag.unsigned_abs();
    for (ch, plane) in all.iter().enumerate() {
        let len = frames.min(plane.len() - lag);
        let db = residual_db(&source[ch][..len], &plane[lag..lag + len]);
        assert!(db < ENCODER_LOSS_DB, "channel {ch}: {db:.1} dB");
    }
}

/// The installed FFmpeg, or a note that the test is skipped.
fn ffmpeg() -> Option<PathBuf> {
    match crate::ffmpeg_tools::locate_installed(None) {
        Ok(tools) => Some(tools.ffmpeg),
        Err(e) => {
            eprintln!("skipped: {}", e.message());
            None
        }
    }
}

fn through_ffmpeg(ffmpeg: &Path, path: &Path, cache: &Path) -> FfmpegDecoder {
    let info = aac_lc_info(path, ext(path)).unwrap();
    FfmpegDecoder::open_described(path, ffmpeg, cache, info).unwrap()
}

fn ext(path: &Path) -> Option<&str> {
    path.extension().and_then(|e| e.to_str())
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hyperion-aac-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// What a system without an AAC decoder plays (Linux, Windows N): the same frames.
#[test]
fn ffmpeg_gives_the_same_frames() {
    let Some(ffmpeg) = ffmpeg() else {
        return;
    };
    let cache = scratch("described");
    for (name, rate, channels) in FIXTURES {
        let path = fixture(name);
        let info = aac_lc_info(&path, Some("m4a")).unwrap();
        let mut dec = through_ffmpeg(&ffmpeg, &path, &cache);
        assert_eq!(dec.info().frames, info.frames);
        assert_eq!(usize::from(dec.info().channels), channels);
        let all = read(&mut dec, usize::MAX);
        assert_eq!(all[0].len() as u64, info.frames.unwrap(), "{name}");
        assert_source(name, &all, rate);
        // Sample exact against whatever decodes AAC here.
        let mut other = crate::open(&path).unwrap();
        let other = read(other.as_mut(), usize::MAX);
        for (ch, (a, b)) in other.iter().zip(&all).enumerate() {
            assert_eq!(a.len(), b.len());
            assert_eq!(best_lag(a, b), 0);
            let db = residual_db(a, b);
            eprintln!("{name} channel {ch}: FFmpeg {db:.1} dB against the default decoder");
            assert!(db < -80.0, "{name} channel {ch}: {db:.1} dB");
        }
    }
    let _ = std::fs::remove_dir_all(&cache);
}

/// Files whose first packet already sounds and has the other window shape, as Media Foundation's
/// encoder writes them.
const OTHER_FIRST_SHAPE: [&str; 2] = ["lc_mf_start_stereo_48000.m4a", "lc_mf_start_mono_44100.m4a"];

/// The first packet, the whole file, and the first packet again after a jump back.
fn assert_same_start(name: &str, old: &mut dyn AudioDecoder, new: &mut dyn AudioDecoder) {
    let first = (read(old, DELAY), read(new, DELAY));
    old.seek(0).unwrap();
    new.seek(0).unwrap();
    let all = (read(old, usize::MAX), read(new, usize::MAX));
    new.seek(0).unwrap();
    let again = read(new, DELAY);
    for (what, a, b) in [
        ("first packet", &first.0, &first.1),
        ("whole", &all.0, &all.1),
        ("first packet again", &first.0, &again),
    ] {
        for (ch, (a, b)) in a.iter().zip(b).enumerate() {
            assert_eq!(a.len(), b.len(), "{name} {what}");
            let db = residual_db(a, b);
            eprintln!("{name} {what} channel {ch}: {} frames, {db:.1} dB", a.len());
            assert!(db < -80.0, "{name} {what} channel {ch}: {db:.1} dB");
        }
    }
}

/// The sound at the very start of a file does not depend on the decoder.
#[test]
fn the_first_packet_fades_in_the_same() {
    let Some(ffmpeg) = ffmpeg() else {
        return;
    };
    let cache = scratch("first");
    for name in OTHER_FIRST_SHAPE {
        let path = fixture(name);
        let mut reference = through_ffmpeg(&ffmpeg, &path, &cache);
        let mut dec = crate::open(&path).unwrap();
        assert_same_start(name, &mut reference, dec.as_mut());
    }
    let _ = std::fs::remove_dir_all(&cache);
}

/// A Windows N, which has no Media Foundation: every kind of AAC still opens through FFmpeg, or
/// fails with the one message that names it, and nothing crashes.
#[cfg(all(windows, feature = "aac-mf"))]
#[test]
fn without_media_foundation_aac_goes_to_ffmpeg() {
    struct Hide;
    impl Hide {
        fn new() -> Self {
            crate::media_foundation::tests::HIDDEN.set(true);
            Self
        }
    }
    impl Drop for Hide {
        fn drop(&mut self) {
            crate::media_foundation::tests::HIDDEN.set(false);
        }
    }
    let names = [
        "lc_sweep_stereo_44100.m4a",
        "lc_sweep_stereo_44100.aac",
        "he_aac_tone.m4a",
    ];
    let _hidden = Hide::new();
    assert!(matches!(
        with(&fixture(names[0]), Source::System),
        Err(AudioFileError::UnsupportedFormat(_))
    ));
    let ffmpeg = ffmpeg().is_some();
    for name in names {
        match crate::open(fixture(name)) {
            Ok(mut dec) => {
                let all = read(dec.as_mut(), usize::MAX);
                assert_eq!(all[0].len() as u64, dec.info().frames.unwrap(), "{name}");
                if name == names[0] {
                    assert_source(name, &all, 44_100);
                }
            }
            Err(e) => {
                assert!(!ffmpeg, "{name}: {e}");
                assert!(e.to_string().contains("FFmpeg"), "{name}: {e}");
            }
        }
    }
}

/// The first bytes of an AudioSpecificConfig: object type, frequency index, channels, then flags.
fn config(aot: u16, index: u16, channels: u16, flags: u16) -> Vec<u8> {
    (aot << 11 | index << 7 | channels << 3 | flags)
        .to_be_bytes()
        .to_vec()
}

#[test]
fn only_mono_and_stereo_aac_lc_goes_to_the_packet_decoder() {
    let track = LcTrack::from_config(&config(2, 4, 2, 0)).unwrap();
    assert_eq!((track.rate, track.channels), (44_100, 2));
    let track = LcTrack::from_config(&config(2, 3, 1, 0)).unwrap();
    assert_eq!((track.rate, track.channels), (48_000, 1));
    // An explicit rate: index 15 and 24 bits (44100), stereo.
    let bits = (2u64 << 35 | 15 << 31 | 44_100 << 7 | 2 << 3) << 24;
    let track = LcTrack::from_config(&bits.to_be_bytes()[..5]).unwrap();
    assert_eq!((track.rate, track.channels), (44_100, 2));
    for (what, asc) in [
        ("HE-AAC", vec![0x2B, 0x92, 0x08, 0x00]),
        ("AAC Main", config(1, 4, 2, 0)),
        ("5.1", config(2, 3, 6, 0)),
        ("a channel layout of its own", config(2, 3, 0, 0)),
        ("960-frame packets", config(2, 3, 2, 4)),
        ("a reserved rate", config(2, 13, 2, 0)),
        ("a cut-off config", vec![0x12]),
        ("nothing", vec![]),
    ] {
        assert_eq!(LcTrack::from_config(&asc), None, "{what}");
    }
}

#[test]
fn raw_aac_is_told_from_mp3_and_noise() {
    let real = std::fs::read(fixture("lc_sweep_stereo_44100.aac")).unwrap();
    let check = |data: &[u8]| is_adts(&mut Cursor::new(data.to_vec()));
    assert!(check(&real));
    // After an ID3v2 tag of 300 bytes (seven bits per size byte).
    let mut tagged = b"ID3\x04\0\0\0\0\x02\x2C".to_vec();
    tagged.resize(310, 0);
    tagged.extend_from_slice(&real);
    assert!(check(&tagged));
    // One frame only.
    let first =
        usize::from(real[3] & 3) << 11 | usize::from(real[4]) << 3 | usize::from(real[5]) >> 5;
    assert!(check(&real[..first]));
    // A header whose frame ends in the middle of nowhere.
    let mut stray = real[..first].to_vec();
    stray.extend_from_slice(&[0x55; 64]);
    assert!(!check(&stray));
    // MPEG-1 layer III, 128 kbit/s, 44.1 kHz.
    assert!(!check(&[0xFF, 0xFB, 0x90, 0x64, 0, 0, 0, 0, 0, 0, 0, 0]));
    assert!(!check(&[]));
    assert!(!check(b"RIFF\0\0\0\0WAVEfmt "));
}

#[test]
fn describing_a_file_reads_no_packet_and_leaves_the_rest_alone() {
    let path = fixture("lc_sweep_stereo_44100.m4a");
    let info = aac_lc_info(&path, Some("m4a")).unwrap();
    assert_eq!((info.sample_rate, info.channels), (44_100, 2));
    assert!(info.frames.unwrap() >= 66_150);
    assert!(aac_lc_info(&fixture("he_aac_tone.m4a"), Some("m4a")).is_none());
    assert!(aac_lc_info(&fixture("lc_sweep_stereo_44100.aac"), Some("aac")).is_none());
    assert!(aac_lc_info(&fixture("CREDITS.txt"), None).is_none());
}

#[cfg_attr(
    not(any(feature = "aac", all(windows, feature = "aac-mf"))),
    expect(
        dead_code,
        reason = "only the comparisons and the Windows N test pick a decoder"
    )
)]
fn with(path: &Path, source: Source) -> Result<SymphoniaDecoder, AudioFileError> {
    SymphoniaDecoder::with_aac(File::open(path).unwrap(), ext(path), source)
}

/// Null tests against symphonia's decoder, which every project so far was made with.
#[cfg(feature = "aac")]
mod against_the_built_in {
    use std::time::Instant;

    use super::*;

    /// Largest residual and difference in level over a run of files.
    fn assert_null(what: &str, old: &Planes, new: &Planes, limit_db: f64) {
        assert_eq!(old.len(), new.len(), "{what}: channels");
        for (ch, (a, b)) in old.iter().zip(new).enumerate() {
            assert_eq!(a.len(), b.len(), "{what}: length");
            let lag = best_lag(a, b);
            let db = residual_db(a, b);
            eprintln!(
                "{what} channel {ch}: {} frames, lag {lag}, {db:.1} dB",
                a.len()
            );
            assert_eq!(lag, 0, "{what} channel {ch}");
            assert!(db < limit_db, "{what} channel {ch}: {db:.1} dB");
        }
    }

    /// The decoder the shipped build uses, or a note when this machine has none.
    fn system(path: &Path) -> Option<SymphoniaDecoder> {
        match with(path, Source::System) {
            Ok(dec) => Some(dec),
            Err(e) => {
                eprintln!("skipped: {e}");
                None
            }
        }
    }

    #[test]
    fn the_system_decoder_nulls() {
        for (name, _, _) in FIXTURES {
            let path = fixture(name);
            let Some(mut new) = system(&path) else {
                return;
            };
            let mut old = with(&path, Source::BuiltIn).unwrap();
            assert_eq!(old.info(), new.info());
            assert_null(
                name,
                &read(&mut old, usize::MAX),
                &read(&mut new, usize::MAX),
                -80.0,
            );
            // A clip that starts in the middle of the file.
            old.seek(23_456).unwrap();
            new.seek(23_456).unwrap();
            let what = format!("{name} from frame 23456");
            assert_null(
                &what,
                &read(&mut old, 20_000),
                &read(&mut new, 20_000),
                -80.0,
            );
        }
    }

    #[test]
    fn the_first_packet_nulls() {
        for name in OTHER_FIRST_SHAPE {
            let path = fixture(name);
            let Some(mut new) = system(&path) else {
                return;
            };
            let mut old = with(&path, Source::BuiltIn).unwrap();
            assert_same_start(name, &mut old, &mut new);
        }
    }

    #[test]
    fn raw_aac_and_surround_were_never_the_built_in_decoders() {
        assert!(matches!(
            with(&fixture("lc_sweep_stereo_44100.aac"), Source::BuiltIn),
            Err(AudioFileError::UnsupportedFormat(_))
        ));
    }

    fn sample_files() -> Vec<PathBuf> {
        let dir = std::env::var_os("HYPERION_AAC_FILES").expect("HYPERION_AAC_FILES: a folder");
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| matches!(ext(p), Some("m4a" | "mp4" | "mkv" | "aac")))
            .collect();
        files.sort();
        files
    }

    /// Prints one line per file and channel: which decoder reads it, lag and residual, whole file
    /// and from the middle. `HYPERION_AAC_FILES` names the folder.
    #[test]
    #[ignore = "needs a folder of AAC files"]
    fn null_figures_for_a_folder() {
        let ffmpeg = ffmpeg();
        let cache = scratch("folder");
        let mut offsets = Vec::new();
        for path in sample_files() {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let mut old = match with(&path, Source::BuiltIn) {
                Ok(dec) => dec,
                Err(e) => {
                    eprintln!("{name}: not the built-in decoder's ({e})");
                    continue;
                }
            };
            let mut others: Vec<(&str, Box<dyn AudioDecoder>)> = Vec::new();
            match with(&path, Source::System) {
                Ok(dec) => others.push(("system", Box::new(dec))),
                Err(e) => eprintln!("{name}: no system decoder ({e})"),
            }
            if let Some(ffmpeg) = &ffmpeg {
                others.push(("FFmpeg", Box::new(through_ffmpeg(ffmpeg, &path, &cache))));
            }
            let whole = read(&mut old, usize::MAX);
            if whole[0].is_empty() {
                eprintln!("{name}: the built-in decoder plays nothing");
                continue;
            }
            let middle = whole[0].len() / 2 + 77;
            old.seek(middle as u64).unwrap();
            let from_middle = read(&mut old, 30_000);
            for (which, mut new) in others {
                assert_eq!(old.info().sample_rate, new.info().sample_rate);
                assert_eq!(old.info().frames, new.info().frames, "{name} {which}");
                let straight = read(new.as_mut(), usize::MAX);
                new.seek(middle as u64).unwrap();
                let part = read(new.as_mut(), 30_000);
                // Matroska times are rounded and leave the encoder delay out, so there a seek with
                // the packet decoders lands elsewhere than a straight read; FFmpeg's decode has one
                // timeline.
                let sliced: Planes = whole
                    .iter()
                    .map(|p| p[middle..(middle + 30_000).min(p.len())].to_vec())
                    .collect();
                let expected = if which == "system" {
                    &from_middle
                } else {
                    &sliced
                };
                for (what, a, b) in [("whole", &whole, &straight), ("middle", expected, &part)] {
                    for (ch, (a, b)) in a.iter().zip(b).enumerate() {
                        let lag = best_lag(a, b);
                        let db = residual_db(a, b);
                        eprintln!(
                            "{name} | {which} | {what} ch{ch} | {} / {} frames | lag {lag} | {db:.1} dB",
                            a.len(),
                            b.len()
                        );
                        if db > -80.0 {
                            // Which packets differ, and by how much.
                            let packets: Vec<(usize, i32)> = a
                                .chunks(DELAY)
                                .zip(b.chunks(DELAY))
                                .map(|(a, b)| residual_db(a, b).round() as i32)
                                .enumerate()
                                .filter(|&(_, db)| db > -80)
                                .collect();
                            eprintln!(
                                "  {} packets differ, first {:?}",
                                packets.len(),
                                &packets[..packets.len().min(12)]
                            );
                        }
                        if lag != 0 || a.len() != b.len() {
                            offsets.push(format!("{name} {which} {what} ch{ch}"));
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&cache);
        assert!(
            offsets.is_empty(),
            "shifted or of another length: {offsets:?}"
        );
    }

    /// Median times to open a file with its first block, and to seek with the block after it.
    #[test]
    #[ignore = "a measurement"]
    fn open_and_seek_times() {
        fn median(mut times: Vec<f64>) -> f64 {
            times.sort_by(f64::total_cmp);
            times[times.len() / 2]
        }
        let ffmpeg = ffmpeg();
        let cache = scratch("times");
        for path in sample_files() {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            for (which, source) in [("built-in", Source::BuiltIn), ("system", Source::System)] {
                match with(&path, source).map(|mut dec| read(&mut dec, 777)[0].is_empty()) {
                    Ok(false) => {}
                    Ok(true) => {
                        eprintln!("{name} | {which} | plays nothing");
                        continue;
                    }
                    Err(e) => {
                        eprintln!("{name} | {which} | {e}");
                        continue;
                    }
                }
                let (mut open, mut seek) = (Vec::new(), Vec::new());
                for round in 0..40u64 {
                    let began = Instant::now();
                    let mut dec = with(&path, source).unwrap();
                    assert!(!read(&mut dec, 777)[0].is_empty());
                    open.push(began.elapsed().as_secs_f64() * 1000.0);
                    let len = dec.info().frames.unwrap();
                    for step in 0..5 {
                        let at = (round * 7919 + step * 104_729) % (len - 1000);
                        let began = Instant::now();
                        dec.seek(at).unwrap();
                        assert!(!read(&mut dec, 777)[0].is_empty());
                        seek.push(began.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                let began = Instant::now();
                let frames = read(&mut with(&path, source).unwrap(), usize::MAX)[0].len();
                let whole = began.elapsed().as_secs_f64() * 1000.0;
                eprintln!(
                    "{name} | {which} | open {:.3} ms | seek {:.3} ms | {frames} frames in {whole:.1} ms",
                    median(open),
                    median(seek),
                );
            }
            if let Some(ffmpeg) = &ffmpeg
                && aac_lc_info(&path, ext(&path)).is_some()
            {
                for what in ["first time", "from the cache"] {
                    let began = Instant::now();
                    let mut dec = through_ffmpeg(ffmpeg, &path, &cache);
                    assert!(!read(&mut dec, 777)[0].is_empty());
                    let ms = began.elapsed().as_secs_f64() * 1000.0;
                    eprintln!("{name} | FFmpeg, {what} | open {ms:.1} ms");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&cache);
    }
}
