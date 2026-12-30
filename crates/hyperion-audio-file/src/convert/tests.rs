#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp
)]

use super::*;
use crate::{CuePoint, LoopRegion, Metadata};

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("hyperion_convert_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tone(rate: u32, frames: usize, hz: f32, channels: usize) -> AudioBuffer {
    let mut b = AudioBuffer::new(channels, frames);
    for ch in 0..channels {
        for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
            let t = i as f32 / rate as f32;
            *s = (0.5 - 0.1 * ch as f32) * (std::f32::consts::TAU * hz * t).sin();
        }
    }
    b
}

fn write(
    path: &Path,
    format: FileFormat,
    encoding: SampleEncoding,
    rate: u32,
    sig: &AudioBuffer,
    metadata: Metadata,
) {
    let cfg = EncoderConfig {
        format,
        sample_rate: rate,
        channels: sig.num_channels() as u16,
        encoding,
        quality: None,
        dither: Dither::None,
        metadata,
    };
    let mut enc = crate::create_encoder(path, &cfg, &EncoderOptions::default()).unwrap();
    enc.write(&sig.view()).unwrap();
    enc.finish().unwrap();
}

fn read_all(path: &Path) -> (AudioFileInfo, AudioBuffer) {
    let mut d = crate::open(path).unwrap();
    let info = d.info().clone();
    let ch = usize::from(info.channels);
    let frames = usize::try_from(info.frames.unwrap()).unwrap();
    let mut b = AudioBuffer::new(ch, frames);
    let mut got = 0;
    while got < frames {
        let mut v = b.view_mut();
        let mut part = v.slice_mut(got..frames);
        let n = d.read(&mut part).unwrap();
        assert!(n > 0);
        got += n;
    }
    (info, b)
}

fn float32() -> SampleEncoding {
    SampleEncoding::Float { bits: 32 }
}

#[test]
fn rate_labels() {
    assert_eq!(rate_label(48_000), "48k");
    assert_eq!(rate_label(44_100), "44.1k");
    assert_eq!(rate_label(22_050), "22.05k");
    assert_eq!(rate_label(11_025), "11.025k");
    assert_eq!(rate_label(96_000), "96k");
}

#[test]
fn converts_to_the_new_rate_with_the_right_length_and_pitch() {
    let d = dir("pitch");
    let src = d.join("Tone.wav");
    let frames = 44_100;
    write(
        &src,
        FileFormat::Wav,
        float32(),
        44_100,
        &tone(44_100, frames, 1000.0, 2),
        Metadata::default(),
    );
    let out = d.join("out");
    let report = convert_files(
        std::slice::from_ref(&src),
        48_000,
        ConvertFormat::KeepSource,
        &out,
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(report.converted.len(), 1);
    assert!(report.failed.is_empty() && report.unchanged.is_empty() && !report.cancelled);
    let (old, new) = &report.converted[0];
    assert_eq!(old, &src);
    assert_eq!(new, &out.join("Tone_48k.wav"));
    let (info, b) = read_all(new);
    assert_eq!(info.sample_rate, 48_000);
    assert_eq!(info.encoding, float32());
    assert_eq!(b.frames(), 48_000);
    // Compare with the ideal 1 kHz tone at 48 kHz away from the edges.
    let want = tone(48_000, 48_000, 1000.0, 2);
    for ch in 0..2 {
        let err = b.channel(ch)[200..47_800]
            .iter()
            .zip(&want.channel(ch)[200..47_800])
            .map(|(a, w)| (a - w).abs())
            .fold(0.0f32, f32::max);
        assert!(err < 2e-3, "ch{ch} err {err}");
    }
    // The source is untouched.
    let (src_info, _) = read_all(&src);
    assert_eq!(src_info.sample_rate, 44_100);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn downsampling_removes_content_above_the_new_nyquist() {
    let d = dir("alias");
    let src = d.join("hi.wav");
    // 30 kHz at 96 kHz: above the 22.05 kHz Nyquist of 44.1 kHz, must not alias down.
    write(
        &src,
        FileFormat::Wav,
        float32(),
        96_000,
        &tone(96_000, 96_000, 30_000.0, 1),
        Metadata::default(),
    );
    let report = convert_files(
        std::slice::from_ref(&src),
        44_100,
        ConvertFormat::KeepSource,
        &d,
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let (_, b) = read_all(&report.converted[0].1);
    assert_eq!(b.frames(), 44_100);
    let mid = &b.channel(0)[1000..43_000];
    let peak = mid.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak < 5e-3, "aliased peak {peak}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn formats_names_duplicates_and_unchanged_sources() {
    let d = dir("names");
    let out = d.join("Converted");
    std::fs::create_dir_all(&out).unwrap();
    let wav = d.join("Kick.wav");
    let flac = d.join("Pad.flac");
    let same = d.join("Ready.wav");
    let sig = tone(44_100, 10_000, 440.0, 1);
    write(
        &wav,
        FileFormat::Wav,
        SampleEncoding::Int { bits: 16 },
        44_100,
        &sig,
        Metadata::default(),
    );
    write(
        &flac,
        FileFormat::Flac,
        SampleEncoding::Int { bits: 24 },
        44_100,
        &sig,
        Metadata::default(),
    );
    write(
        &same,
        FileFormat::Wav,
        float32(),
        48_000,
        &sig,
        Metadata::default(),
    );
    // A file already holding the first choice of name is not overwritten.
    std::fs::write(out.join("Kick_48k.wav"), b"keep me").unwrap();
    let list = vec![wav.clone(), flac.clone(), wav.clone(), same.clone()];
    let report = convert_files(
        &list,
        48_000,
        ConvertFormat::KeepSource,
        &out,
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(
        report.converted,
        vec![
            (wav.clone(), out.join("Kick_48k (2).wav")),
            (flac.clone(), out.join("Pad_48k.flac")),
        ]
    );
    assert_eq!(report.unchanged, vec![same.clone()]);
    assert_eq!(std::fs::read(out.join("Kick_48k.wav")).unwrap(), b"keep me");
    let (kinfo, kick) = read_all(&out.join("Kick_48k (2).wav"));
    assert_eq!(kinfo.encoding, SampleEncoding::Int { bits: 16 });
    assert_eq!(kick.frames(), out_len(10_000, 44_100, 48_000) as usize);
    let (pinfo, _) = read_all(&out.join("Pad_48k.flac"));
    assert_eq!(pinfo.format, FileFormat::Flac);
    assert_eq!(pinfo.encoding, SampleEncoding::Int { bits: 24 });

    // A fixed output format applies to every file.
    let report = convert_files(
        std::slice::from_ref(&flac),
        96_000,
        ConvertFormat::Encode {
            format: FileFormat::Wav,
            encoding: float32(),
        },
        &out,
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(report.converted[0].1, out.join("Pad_96k.wav"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_output_never_lands_on_a_source() {
    // Converting in place: out_dir is the source folder and a source already has the name the
    // other would get.
    let d = dir("inplace");
    let a = d.join("Vox.wav");
    let b = d.join("Vox_48k.wav");
    let sig = tone(44_100, 4000, 300.0, 1);
    write(
        &a,
        FileFormat::Wav,
        float32(),
        44_100,
        &sig,
        Metadata::default(),
    );
    write(
        &b,
        FileFormat::Wav,
        float32(),
        44_100,
        &sig,
        Metadata::default(),
    );
    let before_b = std::fs::read(&b).unwrap();
    let report = convert_files(
        &[a.clone(), b.clone()],
        48_000,
        ConvertFormat::KeepSource,
        &d,
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(report.converted[0], (a.clone(), d.join("Vox_48k (2).wav")));
    assert_eq!(report.converted[1], (b.clone(), d.join("Vox_48k_48k.wav")));
    assert_eq!(std::fs::read(&b).unwrap(), before_b);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn loops_and_cues_move_with_the_rate() {
    let d = dir("meta");
    let src = d.join("Loop.wav");
    let meta = Metadata {
        loops: vec![LoopRegion {
            start: 4410,
            end: 44_100,
        }],
        cues: vec![CuePoint {
            frame: 22_050,
            label: "Drop".to_owned(),
        }],
        ..Metadata::default()
    };
    write(
        &src,
        FileFormat::Wav,
        SampleEncoding::Int { bits: 24 },
        44_100,
        &tone(44_100, 50_000, 220.0, 2),
        meta,
    );
    let report = convert_files(
        std::slice::from_ref(&src),
        88_200,
        ConvertFormat::KeepSource,
        &d,
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let (info, _) = read_all(&report.converted[0].1);
    assert_eq!(
        info.metadata.loops,
        vec![LoopRegion {
            start: 8820,
            end: 88_200
        }]
    );
    assert_eq!(info.metadata.cues[0].frame, 44_100);
    assert_eq!(info.metadata.cues[0].label, "Drop");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn cancel_keeps_finished_files_and_removes_only_the_temporary() {
    let d = dir("cancel");
    let out = d.join("out");
    let names = ["a.wav", "b.wav", "c.wav"];
    let list: Vec<PathBuf> = names.iter().map(|n| d.join(n)).collect();
    for p in &list {
        write(
            p,
            FileFormat::Wav,
            float32(),
            44_100,
            &tone(44_100, 100_000, 500.0, 1),
            Metadata::default(),
        );
    }
    let cancel = AtomicBool::new(false);
    let mut seen = Vec::new();
    let report = convert_files(
        &list,
        48_000,
        ConvertFormat::KeepSource,
        &out,
        |p| {
            seen.push(p);
            // Cancel in the middle of the second file.
            if p.file == 1 && p.fraction > 0.4 {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        &cancel,
    )
    .unwrap();
    assert!(report.cancelled);
    assert_eq!(
        report.converted,
        vec![(list[0].clone(), out.join("a_48k.wav"))]
    );
    assert!(out.join("a_48k.wav").exists());
    assert!(!out.join("b_48k.wav").exists());
    assert!(!out.join("c_48k.wav").exists());
    let leftovers: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    // Sources are all still there and intact.
    for p in &list {
        assert_eq!(read_all(p).0.sample_rate, 44_100);
    }
    // Progress only moves forward.
    assert!(seen.windows(2).all(|w| w[1].fraction >= w[0].fraction));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn broken_and_missing_sources_are_reported_and_the_run_goes_on() {
    let d = dir("broken");
    let good = d.join("good.wav");
    write(
        &good,
        FileFormat::Wav,
        float32(),
        44_100,
        &tone(44_100, 5000, 440.0, 1),
        Metadata::default(),
    );
    let junk = d.join("junk.wav");
    std::fs::write(&junk, b"RIFF\x10\0\0\0WAVEjunkjunkjunk").unwrap();
    let missing = d.join("missing.wav");
    let report = convert_files(
        &[junk.clone(), missing.clone(), good.clone()],
        48_000,
        ConvertFormat::KeepSource,
        &d,
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(report.failed.len(), 2);
    assert_eq!(report.failed[0].0, junk);
    assert_eq!(report.failed[1].0, missing);
    assert_eq!(report.converted.len(), 1);
    // No temporary file is left behind by the failures.
    let parts = std::fs::read_dir(&d)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".part")
        })
        .count();
    assert_eq!(parts, 0);
    assert!(matches!(
        convert_files(
            &[good],
            0,
            ConvertFormat::KeepSource,
            &d,
            |_| {},
            &AtomicBool::new(false)
        ),
        Err(AudioFileError::InvalidConfig(_))
    ));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn resampled_stream_reads_in_any_block_size_identically() {
    let d = dir("blocks");
    let src = d.join("s.wav");
    write(
        &src,
        FileFormat::Wav,
        float32(),
        48_000,
        &tone(48_000, 30_001, 700.0, 2),
        Metadata::default(),
    );
    let collect = |block: usize| {
        let mut dec = crate::open(&src).unwrap();
        let mut r = Resampled::new(dec.as_mut(), 44_100);
        let total = r.info().frames.unwrap() as usize;
        let mut all = AudioBuffer::new(2, total + 10);
        let mut got = 0;
        loop {
            let end = (got + block).min(total + 10);
            let mut v = all.view_mut();
            let mut part = v.slice_mut(got..end);
            let n = r.read(&mut part).unwrap();
            if n == 0 {
                break;
            }
            got += n;
        }
        assert_eq!(got, total);
        // Seeking back to the start replays the same stream.
        r.seek(0).unwrap();
        let mut again = AudioBuffer::new(2, 100);
        r.read(&mut again.view_mut()).unwrap();
        assert_eq!(again.channel(0), &all.channel(0)[..100]);
        assert!(r.seek(5).is_err());
        all.set_frames(got);
        all
    };
    let a = collect(1);
    let b = collect(777);
    let c = collect(16_384);
    assert_eq!(a.frames(), out_len(30_001, 48_000, 44_100) as usize);
    for ch in 0..2 {
        assert_eq!(a.channel(ch), b.channel(ch));
        assert_eq!(a.channel(ch), c.channel(ch));
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn default_format_is_float_wav_and_discard_rolls_back() {
    let d = dir("default");
    let a = d.join("a.flac");
    let b = d.join("b.wav");
    let sig = tone(44_100, 3000, 440.0, 2);
    write(
        &a,
        FileFormat::Flac,
        SampleEncoding::Int { bits: 16 },
        44_100,
        &sig,
        Metadata::default(),
    );
    write(
        &b,
        FileFormat::Wav,
        float32(),
        44_100,
        &sig,
        Metadata::default(),
    );
    let out = d.join("out");
    let mut report = convert_files(
        &[a.clone(), b.clone()],
        48_000,
        ConvertFormat::default(),
        &out,
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(report.is_complete());
    let (info, _) = read_all(&out.join("a_48k.wav"));
    assert_eq!((info.format, info.encoding), (FileFormat::Wav, float32()));
    assert!(report.discard_outputs().is_empty());
    assert!(report.converted.is_empty());
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
    assert!(a.exists() && b.exists());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn keeping_the_source_format_picks_a_depth_the_encoder_writes() {
    let info = |format, bits| AudioFileInfo {
        format,
        encoding: SampleEncoding::Int { bits },
        sample_rate: 48_000,
        channels: 2,
        frames: Some(100),
        metadata: Metadata::default(),
    };
    for (format, bits, wanted) in [
        (FileFormat::Wav, 8, 16),
        (FileFormat::Wav, 16, 16),
        (FileFormat::Wav, 20, 24),
        (FileFormat::Wav, 24, 24),
        (FileFormat::Wav, 32, 32),
        (FileFormat::Rf64, 8, 16),
        (FileFormat::Aiff, 8, 8),
        (FileFormat::Aiff, 12, 16),
        (FileFormat::Aiff, 20, 24),
        (FileFormat::Aiff, 32, 32),
        (FileFormat::Flac, 8, 16),
        (FileFormat::Flac, 12, 16),
        (FileFormat::Flac, 20, 24),
        (FileFormat::Flac, 24, 24),
        (FileFormat::Flac, 32, 24),
    ] {
        let got = output_format(&info(format, bits), ConvertFormat::KeepSource);
        assert_eq!(
            got,
            (format, SampleEncoding::Int { bits: wanted }),
            "{format:?} {bits}-bit"
        );
        // The encoder takes it.
        let d = dir(&format!("depth_{format:?}_{bits}"));
        let out = d.join("out");
        write(
            &out,
            got.0,
            got.1,
            48_000,
            &tone(48_000, 64, 440.0, 2),
            Metadata::default(),
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
