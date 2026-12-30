//! A stretched clip whose file is streamed from disk plays exactly what the same clip plays
//! from the decoded file, as long as the disk threads delivered the frames; frames they did
//! not deliver yet are an underrun, never older audio.
#![allow(
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "test helpers; exact comparisons of lossless audio"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;

use hyperion_audio_file::{
    AudioEncoder, ClipStreamer, Dither, EncoderConfig, FileFormat, Metadata, OpenOptions,
    Residency, SampleEncoding, StreamerConfig, WavEncoder,
};
use hyperion_core::AudioBuffer;
use hyperion_engine::clip::{AudioClipParams, ClipReader, SourceInfo};
use hyperion_engine::clip_stretch::{
    ClipStretchParams, StretchMode, StretchPlan, StretchedSource, WarpMarker,
};

const OUTPUT_RATE: f64 = 48_000.0;
const WAIT: Duration = Duration::from_secs(10);

/// A signal without repeats: two detuned sines and a slow sweep per channel.
fn signal(frames: usize) -> AudioBuffer {
    let mut buffer = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            let x = i as f32;
            *s = (x * (0.011 + 0.002 * ch as f32)).sin() * 0.3
                + (x * x * 1.0e-9).sin() * 0.2
                + (x * 0.000_7).cos() * 0.1;
        }
    }
    buffer
}

fn scratch_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "hyperion-engine-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Writes `buffer` as a 32-bit float WAV at `rate` (lossless).
fn write_wav(path: &Path, buffer: &AudioBuffer, rate: u32) {
    let config = EncoderConfig {
        format: FileFormat::Wav,
        sample_rate: rate,
        channels: 2,
        encoding: SampleEncoding::Float { bits: 32 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut encoder = WavEncoder::create(path, &config).expect("create wav");
    encoder.write(&buffer.view()).expect("write wav");
    Box::new(encoder).finish().expect("finish wav");
}

/// A file on disk, its decoded audio and a streamer with small blocks (so most of the file is
/// not loaded at any time).
struct Fixture {
    audio: Arc<AudioBuffer>,
    path: PathBuf,
    rate: f64,
    streamer: Arc<ClipStreamer>,
    dir: PathBuf,
}

impl Fixture {
    fn new(name: &str, frames: usize, rate: u32) -> Self {
        let dir = scratch_dir(name);
        let path = dir.join("long.wav");
        let audio = signal(frames);
        write_wav(&path, &audio, rate);
        let streamer = ClipStreamer::new(StreamerConfig {
            block_frames: 4096,
            blocks_per_clip: 16,
            ..StreamerConfig::default()
        });
        streamer.wait_started(Duration::from_secs(5));
        Self {
            audio: Arc::new(audio),
            path,
            rate: f64::from(rate),
            streamer: Arc::new(streamer),
            dir,
        }
    }

    fn info(&self) -> SourceInfo {
        SourceInfo {
            sample_rate: self.rate,
            channels: 2,
            frames: self.audio.frames() as u64,
        }
    }

    fn plan(&self, params: &AudioClipParams, stretch: &ClipStretchParams) -> StretchPlan {
        StretchPlan::resolve(params, stretch, &self.info(), 120.0, OUTPUT_RATE, false)
    }

    /// The decoded reader and the streamed reader of the same clip.
    fn readers(
        &self,
        params: &AudioClipParams,
        stretch: &ClipStretchParams,
        length: u64,
    ) -> (StretchedSource, StretchedSource) {
        let plan = self.plan(params, stretch);
        assert!(!plan.is_plain(), "{plan:?}");
        let markers: Arc<[WarpMarker]> = stretch.warp_markers.clone().into();
        let resident = StretchedSource::new(
            Arc::clone(&self.audio),
            Arc::clone(&markers),
            plan,
            length,
            OUTPUT_RATE,
        );
        let reader = self
            .streamer
            .open(
                &self.path,
                OpenOptions {
                    residency: Residency::Streamed,
                },
            )
            .expect("open streamed");
        assert!(!reader.is_resident());
        let streamed = StretchedSource::streamed(
            reader,
            Arc::new(AtomicI64::new(-1)),
            markers,
            plan,
            length,
            OUTPUT_RATE,
        );
        (resident, streamed)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Plays both readers block by block over `0..length` (the streamed one waits for its frames
/// first, as an offline render does) and asserts every sample is the same.
fn assert_same(
    resident: &mut StretchedSource,
    streamed: &mut StretchedSource,
    length: i64,
    block: usize,
) {
    let mut a = AudioBuffer::new(2, block);
    let mut b = AudioBuffer::new(2, block);
    let mut position = 0i64;
    let mut heard = 0.0f32;
    while position < length {
        assert!(
            streamed.wait_ready(position, block, WAIT),
            "frames at {position} were not delivered"
        );
        let _ = resident.read(position, &mut a.view_mut());
        let status = streamed.read(position, &mut b.view_mut());
        assert!(!status.underrun, "underrun at {position}");
        for ch in 0..2 {
            for (i, (x, y)) in a.channel(ch).iter().zip(b.channel(ch)).enumerate() {
                assert!(
                    x.to_bits() == y.to_bits(),
                    "channel {ch}, frame {}: {x} != {y}",
                    position + i as i64
                );
                heard = heard.max(x.abs());
            }
        }
        position += block as i64;
    }
    assert!(heard > 0.1, "the clip played silence");
}

fn clip(length_beats: f64) -> AudioClipParams {
    AudioClipParams {
        length_beats,
        ..AudioClipParams::default()
    }
}

#[test]
fn a_streamed_stretch_plays_what_the_decoded_file_plays() {
    let fixture = Fixture::new("streamed-stretch-equal", 400_000, 48_000);
    // Pitch-locked stretch with grain alignment: 400 000 frames over 16 beats (384 000).
    let stretched = ClipStretchParams {
        use_time_stretch: true,
        ..ClipStretchParams::default()
    };
    // Tape: speed and pitch together, reversed.
    let tape = ClipStretchParams {
        use_time_stretch: true,
        preserve_pitch: false,
        mode: StretchMode::ResampleTape,
        ..ClipStretchParams::default()
    };
    // Plain read through warp markers.
    let warped = ClipStretchParams {
        warp_markers: vec![
            WarpMarker {
                clip_seconds: 1.0,
                source_seconds: 1.4,
            },
            WarpMarker {
                clip_seconds: 3.0,
                source_seconds: 2.6,
            },
        ],
        ..ClipStretchParams::default()
    };
    let cases = [
        (clip(16.0), stretched.clone(), 384_000u64),
        (
            AudioClipParams {
                reversed: true,
                ..clip(6.0)
            },
            tape,
            144_000,
        ),
        (clip(8.0), warped, 192_000),
    ];
    for (params, stretch, length) in cases {
        let (mut resident, mut streamed) = fixture.readers(&params, &stretch, length);
        assert_same(&mut resident, &mut streamed, length as i64, 512);
    }
    // A clip that follows the tempo, re-timed in the middle.
    let synced = ClipStretchParams {
        use_time_stretch: true,
        tempo_sync: true,
        source_bpm: 100.0,
        ..ClipStretchParams::default()
    };
    let (mut resident, mut streamed) = fixture.readers(&clip(16.0), &synced, 384_000);
    assert_same(&mut resident, &mut streamed, 100_000, 256);
    resident.follow_tempo(140.0, 31);
    streamed.follow_tempo(140.0, 31);
    assert_same(&mut resident, &mut streamed, 200_000, 256);
}

/// A loop longer than the main window wraps: the loop end is read through the main window
/// while the seam reads the loop start through the second one.
#[test]
fn a_loop_wider_than_the_window_wraps_with_its_seam() {
    let fixture = Fixture::new("streamed-stretch-loop", 260_000, 48_000);
    let looped = ClipStretchParams {
        use_time_stretch: true,
        loop_enabled: true,
        loop_start: 0.05,
        loop_end: 0.85,
        loop_crossfade: 0.05,
        ..ClipStretchParams::default()
    };
    let (mut resident, mut streamed) = fixture.readers(&clip(20.0), &looped, 480_000);
    let plan = *resident.plan();
    assert!(plan.map.looping && plan.loop_crossfade > 1.0);
    assert!(
        plan.map.loop_end - plan.map.loop_start > 131_072,
        "{plan:?}"
    );
    assert_same(&mut resident, &mut streamed, 480_000, 512);
}

/// The fastest tape read without a fit (a 96 kHz file at four times tape speed, the clip as long
/// as the file: eight source frames per output frame) in large blocks: the windows never run dry
/// while the frames are loaded.
#[test]
fn the_fastest_read_in_large_blocks_never_starves() {
    let fixture = Fixture::new("streamed-stretch-fast", 1_200_000, 96_000);
    let fast = ClipStretchParams {
        use_time_stretch: true,
        preserve_pitch: false,
        mode: StretchMode::ResampleTape,
        varispeed: 4.0,
        ..ClipStretchParams::default()
    };
    let (mut resident, mut streamed) = fixture.readers(&clip(25.0), &fast, 140_000);
    let ratio = resident.plan().direct_ratio;
    assert!((7.9..8.1).contains(&ratio), "{:?}", resident.plan());
    assert_same(&mut resident, &mut streamed, 140_000, 8192);
}

/// A jump far outside the windows reads nothing old: the block is an underrun until the disk
/// threads deliver, then the clip plays as from the decoded file again.
#[test]
fn a_seek_outside_the_window_is_an_underrun_until_it_loads() {
    let fixture = Fixture::new("streamed-stretch-seek", 600_000, 48_000);
    // Tape speed: no grain alignment, whose state an underrun would leave behind.
    let tape = ClipStretchParams {
        use_time_stretch: true,
        preserve_pitch: false,
        mode: StretchMode::ResampleTape,
        ..ClipStretchParams::default()
    };
    let (mut resident, mut streamed) = fixture.readers(&clip(24.0), &tape, 576_000);
    assert_same(&mut resident, &mut streamed, 20_480, 512);

    // Far away: not loaded yet.
    let far = 450_000i64;
    let mut a = AudioBuffer::new(2, 512);
    let mut b = AudioBuffer::new(2, 512);
    let status = streamed.read(far, &mut b.view_mut());
    assert!(status.underrun);
    let _ = resident.read(far, &mut a.view_mut());
    // What plays is the fall from the last real sample to silence, not audio of the old place
    // or of the new one.
    let tail: f32 = b.channel(0)[200..].iter().map(|s| s.abs()).sum();
    assert_eq!(tail, 0.0);

    // Once delivered, the clip plays on as from the decoded file (behind the fade in).
    let next = far + 512;
    assert!(streamed.wait_ready(next, 4096, WAIT));
    let _ = resident.read(next, &mut a.view_mut());
    let status = streamed.read(next, &mut b.view_mut());
    assert!(!status.underrun);
    let fade = hyperion_engine::clip::UNDERRUN_FADE_FRAMES;
    assert_eq!(a.channel(0)[fade..], b.channel(0)[fade..]);
    assert_same_from(&mut resident, &mut streamed, next + 512, next + 40_960);
}

/// [`assert_same`] over `from..to`.
fn assert_same_from(
    resident: &mut StretchedSource,
    streamed: &mut StretchedSource,
    from: i64,
    to: i64,
) {
    let mut a = AudioBuffer::new(2, 512);
    let mut b = AudioBuffer::new(2, 512);
    let mut position = from;
    while position < to {
        assert!(streamed.wait_ready(position, 512, WAIT));
        let _ = resident.read(position, &mut a.view_mut());
        assert!(!streamed.read(position, &mut b.view_mut()).underrun);
        assert_eq!(a.channel(0), b.channel(0), "at {position}");
        assert_eq!(a.channel(1), b.channel(1), "at {position}");
        position += 512;
    }
}
