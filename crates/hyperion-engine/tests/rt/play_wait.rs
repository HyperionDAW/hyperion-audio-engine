//! A live Play waits, on a stopped transport and without blocking the audio thread, until the
//! streamed clips under the playhead have their first block of audio
//! (`PLAY_SOURCE_WAIT_SECONDS`), then starts anyway. Every block here runs under the testkit
//! allocation guard.
#![allow(
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test helpers"
)]

use crate::support;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use hyperion_audio_file::{
    AudioEncoder, ClipStreamer, Dither, EncoderConfig, FileFormat, Metadata, OpenOptions,
    Residency, SampleEncoding, StreamerConfig, WavEncoder,
};
use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, AudioViewMut, ProcessMode};
use hyperion_engine::clip::{ClipReader, FileClipSource, ReadStatus, SourceInfo};
use hyperion_engine::engine::PLAY_SOURCE_WAIT_SECONDS;
use hyperion_engine::plan::{MeterBank, PlanConfig};
use hyperion_engine::session::{ClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind};
use hyperion_engine::transport::{PlayState, TransportCommand};
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: usize = 64;

/// What the test controls of a [`GatedSource`].
#[derive(Debug, Default)]
struct Gate {
    /// The source has its audio.
    open: AtomicBool,
    /// Times a reader was asked whether it is ready.
    asked: AtomicU64,
}

/// A source of constant 0.5 that underruns until its gate opens, like a streamed file whose
/// disk thread has not delivered yet.
#[derive(Debug)]
struct GatedSource(Arc<Gate>);

const GATED_INFO: SourceInfo = SourceInfo {
    sample_rate: SR,
    channels: 2,
    frames: 480_000,
};

impl ClipSource for GatedSource {
    fn info(&self) -> SourceInfo {
        GATED_INFO
    }

    fn open(&self) -> Box<dyn ClipReader> {
        Box::new(GatedReader(Arc::clone(&self.0)))
    }
}

struct GatedReader(Arc<Gate>);

impl ClipReader for GatedReader {
    fn info(&self) -> SourceInfo {
        GATED_INFO
    }

    fn read(&mut self, _position: i64, out: &mut AudioViewMut<'_>) -> ReadStatus {
        let open = self.0.open.load(Ordering::Relaxed);
        for ch in 0..out.num_channels() {
            out.channel_mut(ch).fill(if open { 0.5 } else { 0.0 });
        }
        ReadStatus {
            valid_frames: if open { out.frames() } else { 0 },
            underrun: !open,
        }
    }

    fn ready(&mut self, _position: i64, _frames: usize) -> bool {
        self.0.asked.fetch_add(1, Ordering::Relaxed);
        self.0.open.load(Ordering::Relaxed)
    }
}

/// An engine that plays one clip of `source` from `start_beat` on, stopped at 0.
fn engine_with(
    source: Arc<dyn ClipSource>,
    start_beat: f64,
    mode: ProcessMode,
) -> (Engine, EngineHandle, Arc<MeterBank>) {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(start_beat, 8.0, source));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let (engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK as u32,
        mode,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).expect("send");
    (engine, handle, meters)
}

fn gated(start_beat: f64, mode: ProcessMode) -> (Engine, EngineHandle, Arc<MeterBank>, Arc<Gate>) {
    let gate = Arc::new(Gate::default());
    let source: Arc<dyn ClipSource> = Arc::new(GatedSource(Arc::clone(&gate)));
    let (engine, handle, meters) = engine_with(source, start_beat, mode);
    (engine, handle, meters, gate)
}

/// One block under the allocation guard; returns its left channel.
fn block(engine: &mut Engine, out: &mut AudioBuffer) -> Vec<f32> {
    assert_rt_safe(|| {
        engine.run_device_block(
            BLOCK as u32,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
    });
    out.channel(0).to_vec()
}

fn waits(handle: &EngineHandle) -> (u64, u64, u64) {
    let shared = handle.shared();
    (
        shared.play_waits.load(Ordering::Relaxed),
        shared.play_wait_timeouts.load(Ordering::Relaxed),
        shared.play_wait_frames.load(Ordering::Relaxed),
    )
}

#[test]
fn play_waits_until_the_clip_under_the_playhead_is_loaded() {
    let (mut engine, mut handle, meters, gate) = gated(0.0, ProcessMode::Realtime);
    let mut out = AudioBuffer::new(2, BLOCK);
    handle.transport(TransportCommand::Play).expect("play");
    for _ in 0..5 {
        let left = block(&mut engine, &mut out);
        assert!(left.iter().all(|s| *s == 0.0));
        assert_eq!(engine.transport().play_state(), PlayState::Stopped);
        assert_eq!(engine.transport().position(), 0);
        // The app sees a start on its way, not a stopped transport.
        let frame = handle.poll().expect("telemetry");
        assert_eq!(frame.play_state, PlayState::Stopped);
        assert!(frame.play_pending);
        // A UI that follows the transport only while something is on its way keeps
        // watching while the start is held back.
        assert_eq!(handle.pending_commands(), 1);
    }
    assert!(gate.asked.load(Ordering::Relaxed) >= 5);
    assert_eq!(waits(&handle), (0, 0, 0));

    gate.open.store(true, Ordering::Relaxed);
    let left = block(&mut engine, &mut out);
    assert_eq!(engine.transport().play_state(), PlayState::Playing);
    assert!(!handle.poll().expect("telemetry").play_pending);
    assert_eq!(handle.pending_commands(), 0);
    // The first block that rolls starts at the playhead and has the clip's audio.
    assert_eq!(engine.transport().position(), BLOCK as i64);
    assert!(left[BLOCK - 1].abs() > 0.01);
    assert_eq!(waits(&handle), (1, 0, 5 * BLOCK as u64));
    for _ in 0..20 {
        block(&mut engine, &mut out);
    }
    assert_eq!(meters.clip_underruns(), 0);
}

#[test]
fn play_starts_anyway_after_the_longest_wait() {
    let (mut engine, mut handle, meters, _gate) = gated(0.0, ProcessMode::Realtime);
    let mut out = AudioBuffer::new(2, BLOCK);
    handle.transport(TransportCommand::Play).expect("play");
    let limit = (SR * PLAY_SOURCE_WAIT_SECONDS) as usize;
    // The block of the Play does not count; the start comes with the first block at which
    // at least `limit` frames have passed since.
    let waiting = limit.div_ceil(BLOCK);
    for _ in 0..waiting {
        block(&mut engine, &mut out);
        assert_eq!(engine.transport().play_state(), PlayState::Stopped);
    }
    block(&mut engine, &mut out);
    assert_eq!(engine.transport().play_state(), PlayState::Playing);
    assert_eq!(waits(&handle), (1, 1, (waiting * BLOCK) as u64));
    // The clip still has no audio: it underruns, as it did before there was a wait.
    assert!(meters.clip_underruns() > 0);
}

#[test]
fn stop_and_a_second_toggle_cancel_a_waiting_play() {
    for (first, cancel) in [
        (TransportCommand::Play, TransportCommand::Stop),
        (TransportCommand::TogglePlay, TransportCommand::TogglePlay),
    ] {
        let (mut engine, mut handle, _meters, gate) = gated(0.0, ProcessMode::Realtime);
        let mut out = AudioBuffer::new(2, BLOCK);
        handle.transport(first).expect("play");
        block(&mut engine, &mut out);
        // A second Play while one waits changes nothing.
        handle.transport(TransportCommand::Play).expect("play");
        block(&mut engine, &mut out);
        handle.transport(cancel).expect("cancel");
        block(&mut engine, &mut out);
        gate.open.store(true, Ordering::Relaxed);
        for _ in 0..4 {
            block(&mut engine, &mut out);
        }
        assert_eq!(engine.transport().play_state(), PlayState::Stopped);
        assert_eq!(waits(&handle), (0, 0, 0));
        assert!(!handle.poll().expect("telemetry").play_pending);
    }
}

#[test]
fn a_locate_while_play_waits_moves_the_start() {
    let (mut engine, mut handle, _meters, gate) = gated(0.0, ProcessMode::Realtime);
    let mut out = AudioBuffer::new(2, BLOCK);
    handle.transport(TransportCommand::Play).expect("play");
    block(&mut engine, &mut out);
    handle
        .transport(TransportCommand::Locate(48_000))
        .expect("locate");
    block(&mut engine, &mut out);
    assert_eq!(engine.transport().play_state(), PlayState::Stopped);
    gate.open.store(true, Ordering::Relaxed);
    block(&mut engine, &mut out);
    assert_eq!(engine.transport().play_state(), PlayState::Playing);
    assert_eq!(engine.transport().position(), 48_000 + BLOCK as i64);
}

#[test]
fn play_does_not_wait_for_what_is_not_under_the_playhead_or_comes_after_a_count_in() {
    // The clip starts a beat after the playhead: the look-ahead hint loads it while rolling.
    let (mut engine, mut handle, _meters, gate) = gated(1.0, ProcessMode::Realtime);
    let mut out = AudioBuffer::new(2, BLOCK);
    handle.transport(TransportCommand::Play).expect("play");
    block(&mut engine, &mut out);
    assert_eq!(engine.transport().play_state(), PlayState::Playing);
    assert_eq!(gate.asked.load(Ordering::Relaxed), 0);
    assert_eq!(waits(&handle), (0, 0, 0));

    // A count-in starts at once: the clips load while it counts.
    let (mut engine, mut handle, _meters, gate) = gated(0.0, ProcessMode::Realtime);
    handle
        .transport(TransportCommand::SetCountIn(4.0))
        .expect("count-in");
    handle.transport(TransportCommand::Play).expect("play");
    block(&mut engine, &mut out);
    assert_eq!(engine.transport().play_state(), PlayState::CountIn);
    assert_eq!(gate.asked.load(Ordering::Relaxed), 0);
}

#[test]
fn an_offline_engine_starts_in_the_block_of_its_play() {
    // Offline renders wait for their sources between blocks (`wait_for_sources`); holding
    // the start back would shift the render.
    let (mut engine, mut handle, _meters, gate) = gated(0.0, ProcessMode::Offline);
    let mut out = AudioBuffer::new(2, BLOCK);
    handle.transport(TransportCommand::Play).expect("play");
    block(&mut engine, &mut out);
    assert_eq!(engine.transport().play_state(), PlayState::Playing);
    assert_eq!(gate.asked.load(Ordering::Relaxed), 0);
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

#[test]
fn a_streamed_file_under_the_playhead_starts_without_an_underrun() {
    let dir = scratch_dir("play-wait");
    let path = dir.join("long.wav");
    let mut buffer = AudioBuffer::new(2, 240_000);
    for ch in 0..2 {
        buffer.channel_mut(ch).fill(0.25);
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
    encoder.write(&buffer.view()).expect("write wav");
    Box::new(encoder).finish().expect("finish wav");

    let streamer = Arc::new(ClipStreamer::new(StreamerConfig::default()));
    // An application starts the disk threads long before the first Play.
    streamer.wait_started(Duration::from_secs(10));
    let source: Arc<dyn ClipSource> = Arc::new(
        FileClipSource::new(
            streamer,
            &path,
            OpenOptions {
                residency: Residency::Streamed,
            },
        )
        .expect("open"),
    );
    let (mut engine, mut handle, meters) = engine_with(source, 0.0, ProcessMode::Realtime);
    let mut out = AudioBuffer::new(2, BLOCK);
    // Play in the very first block: nothing was read ahead.
    handle.transport(TransportCommand::Play).expect("play");
    let mut stopped = 0usize;
    let first = loop {
        let left = block(&mut engine, &mut out);
        if engine.transport().play_state() == PlayState::Playing {
            break left;
        }
        assert!(left.iter().all(|s| *s == 0.0));
        stopped += 1;
        std::thread::sleep(Duration::from_millis(1));
    };
    // Audible in the first block that rolls, and no block of silence after it.
    assert!(first[BLOCK - 1].abs() > 0.01);
    for _ in 0..200 {
        let left = block(&mut engine, &mut out);
        assert!(left.iter().all(|s| s.abs() > 0.01));
        std::thread::sleep(Duration::from_millis(1));
    }
    let (started_late, timeouts, frames) = waits(&handle);
    assert_eq!(timeouts, 0);
    assert_eq!(frames, (stopped * BLOCK) as u64);
    assert_eq!(started_late, u64::from(stopped > 0));
    assert_eq!(meters.clip_underruns(), 0);
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

/// A dropout callback (the device called late): the engine renders nothing and applies no
/// command; the queued ones wait for the next block.
fn dropout(engine: &mut Engine, out: &mut AudioBuffer) {
    assert_rt_safe(|| engine.process_dropout(out.view_mut()));
}

/// Space after Stop: a toggle sent at any offset after a Stop — in the
/// Stop's own block, inside the declick tail that follows it, or after it — and with the
/// callback stalled in between (no callback, or late callbacks that render a dropout) is
/// applied in queue order against the engine's own stopped transport and always starts play.
/// With the clip under the playhead still loading, the start waits and then comes anyway.
#[test]
fn a_toggle_after_a_stop_always_starts_play_whatever_the_timing() {
    let limit = (SR * PLAY_SOURCE_WAIT_SECONDS) as usize;
    let wait_blocks = limit.div_ceil(BLOCK) + 1;
    for loaded in [true, false] {
        for offset in 0..12 {
            for stall in 0..3 {
                let (mut engine, mut handle, _meters, gate) = gated(0.0, ProcessMode::Realtime);
                gate.open.store(true, Ordering::Relaxed);
                let mut out = AudioBuffer::new(2, BLOCK);
                handle.transport(TransportCommand::Play).expect("play");
                for _ in 0..4 {
                    block(&mut engine, &mut out);
                }
                assert_eq!(engine.transport().play_state(), PlayState::Playing);
                gate.open.store(loaded, Ordering::Relaxed);

                handle.transport(TransportCommand::Stop).expect("stop");
                // `offset` blocks of the stop and its tail before the toggle; 0 = the toggle
                // is queued behind the Stop and both apply in one block.
                for _ in 0..offset {
                    block(&mut engine, &mut out);
                    assert_eq!(engine.transport().play_state(), PlayState::Stopped);
                }
                handle
                    .transport(TransportCommand::TogglePlay)
                    .expect("toggle");
                match stall {
                    // No callback for a while: nothing runs until the next block.
                    0 => {}
                    // Late callbacks render dropouts and keep the commands queued.
                    1 => {
                        for _ in 0..3 {
                            dropout(&mut engine, &mut out);
                        }
                    }
                    // A dropout, a block, another dropout.
                    _ => {
                        dropout(&mut engine, &mut out);
                        block(&mut engine, &mut out);
                        dropout(&mut engine, &mut out);
                    }
                }
                let mut started = false;
                for _ in 0..=wait_blocks {
                    block(&mut engine, &mut out);
                    if engine.transport().play_state() == PlayState::Playing {
                        started = true;
                        break;
                    }
                }
                assert!(
                    started,
                    "toggle after stop did not start (loaded {loaded}, offset {offset}, stall {stall})"
                );
            }
        }
    }
}
