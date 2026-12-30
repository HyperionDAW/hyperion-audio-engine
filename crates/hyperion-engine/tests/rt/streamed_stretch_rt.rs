//! Reading a stretched clip streamed from disk neither allocates nor locks: moving its windows,
//! a seek far away (an underrun), a loop wrap and a new plan included.
#![allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    reason = "test helpers"
)]

use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;

use hyperion_audio_file::{
    AudioEncoder, ClipStreamer, Dither, EncoderConfig, FileFormat, Metadata, OpenOptions,
    Residency, SampleEncoding, StreamerConfig, WavEncoder,
};
use hyperion_core::AudioBuffer;
use hyperion_engine::clip::{AudioClipParams, ClipReader, SourceInfo};
use hyperion_engine::clip_stretch::{ClipStretchParams, StretchPlan, StretchedSource};
use hyperion_testkit::rt::assert_rt_safe;

const RATE: f64 = 48_000.0;
const FRAMES: usize = 300_000;

#[test]
fn reading_a_streamed_stretch_is_real_time_safe() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "hyperion-engine-streamed-stretch-rt-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("long.wav");
    let mut audio = AudioBuffer::new(2, FRAMES);
    for ch in 0..2 {
        for (i, s) in audio.channel_mut(ch).iter_mut().enumerate() {
            *s = (i as f32 * 0.013).sin() * 0.3;
        }
    }
    let config = EncoderConfig {
        format: FileFormat::Wav,
        sample_rate: 48_000,
        channels: 2,
        encoding: SampleEncoding::Float { bits: 32 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut encoder = WavEncoder::create(&path, &config).expect("create wav");
    encoder.write(&audio.view()).expect("write wav");
    Box::new(encoder).finish().expect("finish wav");

    let streamer = ClipStreamer::new(StreamerConfig {
        block_frames: 4096,
        blocks_per_clip: 16,
        ..StreamerConfig::default()
    });
    streamer.wait_started(Duration::from_secs(5));
    let info = SourceInfo {
        sample_rate: RATE,
        channels: 2,
        frames: FRAMES as u64,
    };
    let params = AudioClipParams {
        length_beats: 16.0,
        ..AudioClipParams::default()
    };
    let looped = ClipStretchParams {
        use_time_stretch: true,
        loop_enabled: true,
        loop_start: 0.1,
        loop_end: 0.6,
        loop_crossfade: 0.1,
        ..ClipStretchParams::default()
    };
    let plan = StretchPlan::resolve(&params, &looped, &info, 120.0, RATE, false);
    let other = StretchPlan::resolve(
        &params,
        &ClipStretchParams {
            use_time_stretch: true,
            ..ClipStretchParams::default()
        },
        &info,
        120.0,
        RATE,
        false,
    );
    let reader = streamer
        .open(
            &path,
            OpenOptions {
                residency: Residency::Streamed,
            },
        )
        .expect("open");
    let mut reader = StretchedSource::streamed(
        reader,
        Arc::new(AtomicI64::new(-1)),
        Arc::from([]),
        plan,
        384_000,
        RATE,
    );
    let mut block = AudioBuffer::new(2, 512);
    // Loaded ahead off the audio thread, as an offline render or Play's wait does.
    assert!(reader.wait_ready(0, 512, Duration::from_secs(10)));
    assert_rt_safe(|| {
        let mut position = 0i64;
        while position < 200_000 {
            let _ = reader.ready(position, 512);
            let _ = reader.read(position, &mut block.view_mut());
            position += 512;
        }
        // A seek far away, a new plan and a jump back.
        let _ = reader.read(350_000, &mut block.view_mut());
        reader.set_plan(other);
        let _ = reader.read(1_000, &mut block.view_mut());
        reader.follow_tempo(150.0, 7);
        let _ = reader.read(1_512, &mut block.view_mut());
    });
    drop(reader);
    let _ = std::fs::remove_dir_all(&dir);
}
