//! Audio import of video containers, as in 1.x: an
//! audio-only MP4/WebM is offered for audio import and decodes; a music video stays a video
//! clip. [`has_video_stream`] is the probe the import and drop paths ask.
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;

use hyperion_audio_file::{has_video_stream, has_video_stream_in, open};
use hyperion_core::AudioBuffer;

// ---- minimal EBML / Matroska writer (same layout as tests/containers.rs) -------------------

fn vint_size(n: usize) -> Vec<u8> {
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

/// A WebM file with one 16-bit PCM audio track: one cluster of 4800 stereo frames.
fn webm() -> Vec<u8> {
    let header = [
        uint(&[0x42, 0x86], 1),
        uint(&[0x42, 0xF7], 1),
        uint(&[0x42, 0xF2], 4),
        uint(&[0x42, 0xF3], 8),
        el(&[0x42, 0x82], b"webm"),
        uint(&[0x42, 0x87], 4),
        uint(&[0x42, 0x85], 2),
    ]
    .concat();
    let ebml = el(&[0x1A, 0x45, 0xDF, 0xA3], &header);
    let info = el(
        &[0x15, 0x49, 0xA9, 0x66],
        &[
            uint(&[0x2A, 0xD7, 0xB1], 1_000_000),
            float(&[0x44, 0x89], 100.0),
            el(&[0x4D, 0x80], b"hyperion-test"),
            el(&[0x57, 0x41], b"hyperion-test"),
        ]
        .concat(),
    );
    let audio_track = el(
        &[0xAE],
        &[
            uint(&[0xD7], 1),
            uint(&[0x73, 0xC5], 1),
            uint(&[0x83], 2),
            el(&[0x86], b"A_PCM/INT/LIT"),
            el(
                &[0xE1],
                &[
                    float(&[0xB5], 48_000.0),
                    uint(&[0x9F], 2),
                    uint(&[0x62, 0x64], 16),
                ]
                .concat(),
            ),
        ]
        .concat(),
    );
    let tracks = audio_track;
    let mut block = vec![0x81, 0x00, 0x00, 0x80];
    for i in 0..4800_u32 {
        let s = ((i * 37 % 4000) as i16 - 2000).to_le_bytes();
        block.extend_from_slice(&s);
        block.extend_from_slice(&s);
    }
    let cluster = el(
        &[0x1F, 0x43, 0xB6, 0x75],
        &[uint(&[0xE7], 0), el(&[0xA3], &block)].concat(),
    );
    let segment = el(
        &[0x18, 0x53, 0x80, 0x67],
        &[info, el(&[0x16, 0x54, 0xAE, 0x6B], &tracks), cluster].concat(),
    );
    [ebml, segment].concat()
}

#[test]
fn an_audio_only_webm_is_audio() {
    assert_eq!(
        has_video_stream_in(Cursor::new(webm()), Some("webm")),
        Some(false)
    );
}

#[test]
fn an_unreadable_container_is_unknown_and_never_audio() {
    assert_eq!(
        has_video_stream_in(Cursor::new(vec![0_u8; 64]), Some("mp4")),
        None
    );
    assert_eq!(has_video_stream_in(Cursor::new(Vec::new()), None), None);
    let cut = webm()[..40].to_vec();
    assert_ne!(
        has_video_stream_in(Cursor::new(cut), Some("webm")),
        Some(false)
    );
    assert_eq!(has_video_stream(Path::new("Z:/no/such/Clip.mp4")), None);
}

// ---- real encodes through FFmpeg (the 1.x fixtures; skipped without FFmpeg) ------------------

fn ffmpeg() -> Option<PathBuf> {
    hyperion_audio_file::ffmpeg_tools::locate_installed(None)
        .ok()
        .map(|t| t.ffmpeg)
}

fn run(ffmpeg: &Path, args: &[&str]) -> bool {
    Command::new(ffmpeg)
        .args(["-v", "error", "-y"])
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

/// The peak of the first second, or why the file does not open.
fn decoded_peak(path: &Path) -> Result<f32, String> {
    let mut dec = open(path).map_err(|e| format!("{e:?}"))?;
    let channels = dec.info().channels as usize;
    let mut buf = AudioBuffer::new(channels.max(1), 4410);
    let mut peak = 0.0_f32;
    for _ in 0..20 {
        match dec.read(&mut buf.view_mut()) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for ch in 0..buf.num_channels() {
                    for &s in &buf.channel(ch)[..n] {
                        peak = peak.max(s.abs());
                    }
                }
            }
        }
    }
    Ok(peak)
}

#[test]
fn the_legacy_fixtures_import_audio_only_containers_and_keep_the_music_video() {
    let Some(ffmpeg) = ffmpeg() else {
        eprintln!("[SKIP] FFmpeg not installed");
        return;
    };
    let dir = std::env::temp_dir().join(format!("hyperion-video-stream-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("tone.wav");
    let wav_s = wav.to_string_lossy().into_owned();
    assert!(run(
        &ffmpeg,
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=2",
            "-af",
            "volume=7",
            "-ac",
            "2",
            &wav_s
        ]
    ));
    for (name, codec) in [
        ("Song-audio-only.mp4", ["-c:a", "aac", "-b:a", "160k"]),
        ("Song.webm", ["-c:a", "libopus", "-b:a", "128k"]),
    ] {
        let out = dir.join(name);
        let out_s = out.to_string_lossy().into_owned();
        let mut args = vec!["-i", &wav_s];
        args.extend(codec);
        args.push(&out_s);
        if !run(&ffmpeg, &args) {
            eprintln!("[SKIP] {name}: encoder missing in this FFmpeg");
            continue;
        }
        assert_eq!(
            has_video_stream(&out),
            Some(false),
            "{name} is offered for audio import"
        );
        // Opus decodes through libopus, which only the `opus` feature builds (the app has it).
        if name.ends_with(".mp4") || cfg!(feature = "opus") {
            let peak = decoded_peak(&out);
            assert!(
                peak.as_ref().is_ok_and(|p| *p > 0.3),
                "{name} decodes: {peak:?}"
            );
        }
    }
    let video = dir.join("Clip.mp4");
    let video_s = video.to_string_lossy().into_owned();
    let made = ["libx264", "mpeg4"].iter().any(|v| {
        run(
            &ffmpeg,
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=purple:s=320x180:d=1",
                "-i",
                &wav_s,
                "-shortest",
                "-c:v",
                v,
                "-c:a",
                "aac",
                &video_s,
            ],
        )
    });
    assert!(made, "FFmpeg made the music video fixture");
    assert_eq!(
        has_video_stream(&video),
        Some(true),
        "an MP4 with a video stream stays a video clip"
    );
    // The same for a WebM music video (VP8 picture), when this FFmpeg has the encoders.
    let webm_video = dir.join("Clip.webm");
    let webm_s = webm_video.to_string_lossy().into_owned();
    let webm_args = [
        "-f",
        "lavfi",
        "-i",
        "color=c=purple:s=320x180:d=1",
        "-i",
        &wav_s,
        "-shortest",
        "-c:v",
        "libvpx",
        "-c:a",
        "libopus",
        &webm_s,
    ];
    if run(&ffmpeg, &webm_args) {
        assert_eq!(
            has_video_stream(&webm_video),
            Some(true),
            "a WebM music video stays a video clip"
        );
    } else {
        eprintln!("[SKIP] Clip.webm: libvpx/libopus missing in this FFmpeg");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
