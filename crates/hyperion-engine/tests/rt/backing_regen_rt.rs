//! As in 1.x: Backing generation replaces the instrument track 8
//! times (new track, old one deleted) while the audio callback keeps running; the callback never
//! touches a retired processor and keeps progressing.
//!
//! 2.0: each replacement is a recompiled session swapped in while the audio thread renders.
//! The audio thread runs every block under the RT guard (an allocation or a free there, such
//! as dropping a retired processor, fails the test); the retired processors come back to the
//! main thread and are dropped there.

use crate::support;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, BusLayout, PrepareInfo, ProcessContext, ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{InsertDesc, InsertId, RouteDesc, SessionDesc, TrackId};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

const FRAMES: u32 = 128;
const CYCLES: u64 = 8;
/// [`CYCLES`] as a count of retired instruments.
const RETIRED: usize = 8;

/// Where each backing instrument was dropped.
#[derive(Default)]
struct Drops(Mutex<Vec<(u64, ThreadId)>>);

/// The backing instrument of generation `generation`: the test synth, which records the thread
/// it is dropped on.
struct Backing {
    synth: support::GateSynth,
    generation: u64,
    drops: Arc<Drops>,
}

impl Processor for Backing {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.synth.prepare(info)
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.synth.process(ctx)
    }
}

impl Drop for Backing {
    fn drop(&mut self) {
        if let Ok(mut drops) = self.drops.0.lock() {
            drops.push((self.generation, std::thread::current().id()));
        }
    }
}

/// `desc` with its backing track replaced by generation `generation` (a new track id, a new
/// insert); the previous backing track and its route are deleted.
fn replace_backing(desc: &mut SessionDesc, generation: u64, drops: &Arc<Drops>) {
    let template = support::session(0, 1);
    let Some(mut track) = template.tracks.into_iter().find(|t| t.id == TrackId(10)) else {
        panic!("the template has no instrument track");
    };
    let previous = TrackId(100 + generation.saturating_sub(1));
    desc.tracks
        .retain(|t| t.id != previous && t.id != TrackId(10));
    desc.routes
        .retain(|r| r.source != previous && r.source != TrackId(10));
    let id = TrackId(100 + generation);
    track.id = id;
    let drops = Arc::clone(drops);
    track.inserts = vec![InsertDesc::new(
        InsertId(5_000 + generation),
        Arc::new(move || {
            Box::new(Backing {
                synth: support::GateSynth::default(),
                generation,
                drops: Arc::clone(&drops),
            })
        }),
        BusLayout::stereo_instrument(),
    )];
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(id, TrackId(0)));
}

#[test]
fn backing_tracks_replaced_eight_times_under_a_running_callback_retire_off_the_audio_thread() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: FRAMES,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let drops = Arc::new(Drops::default());
    let mut desc = support::session(0, 1);
    replace_backing(&mut desc, 0, &drops);
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let callbacks = Arc::new(AtomicUsize::new(0));
    let audible = Arc::new(AtomicUsize::new(0));
    let audio = {
        let (stop, callbacks, audible) = (
            Arc::clone(&stop),
            Arc::clone(&callbacks),
            Arc::clone(&audible),
        );
        std::thread::spawn(move || {
            let input = AudioBuffer::new(2, FRAMES as usize);
            let mut out = AudioBuffer::new(2, FRAMES as usize);
            while !stop.load(Ordering::Acquire) {
                hyperion_testkit::rt::assert_rt_safe(|| {
                    engine.run_device_block(
                        FRAMES,
                        input.view(),
                        out.view_mut(),
                        StreamTime::default(),
                    );
                });
                if out.channel(0).iter().any(|s| s.abs() > 1.0e-4) {
                    audible.fetch_add(1, Ordering::Relaxed);
                }
                callbacks.fetch_add(1, Ordering::Release);
                std::thread::yield_now();
            }
            (engine, std::thread::current().id())
        })
    };

    // Waits until the callback has run `blocks` more blocks (the swap is adopted at a block
    // start), collecting what it hands back meanwhile.
    let wait_blocks = |handle: &mut hyperion_engine::EngineHandle, blocks: usize| {
        let target = callbacks.load(Ordering::Acquire) + blocks;
        let deadline = Instant::now() + Duration::from_secs(20);
        while callbacks.load(Ordering::Acquire) < target {
            assert!(
                Instant::now() < deadline,
                "the audio callback stalled during a backing replacement"
            );
            handle.poll();
            handle.collect_garbage();
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    wait_blocks(&mut handle, 8);
    let mut progress = Vec::new();
    for generation in 1..=CYCLES {
        replace_backing(&mut desc, generation, &drops);
        let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
        handle.send_session(&mut compiler, plan).unwrap();
        let before = callbacks.load(Ordering::Acquire);
        wait_blocks(&mut handle, 8);
        progress.push(callbacks.load(Ordering::Acquire) - before);
    }
    // Every retired generation comes home and is dropped here.
    let deadline = Instant::now() + Duration::from_secs(20);
    while drops.0.lock().unwrap().len() < RETIRED && Instant::now() < deadline {
        wait_blocks(&mut handle, 2);
    }
    stop.store(true, Ordering::Release);
    let (engine, audio_thread) = audio.join().unwrap();

    assert!(
        progress.iter().all(|&blocks| blocks >= 8),
        "the callback kept progressing across every replacement: {progress:?}"
    );
    let mut retired = drops.0.lock().unwrap().clone();
    retired.sort_by_key(|(generation, _)| *generation);
    let generations: Vec<u64> = retired.iter().map(|(g, _)| *g).collect();
    assert_eq!(
        generations,
        (0..CYCLES).collect::<Vec<_>>(),
        "each replaced backing instrument is retired once, the live one is kept"
    );
    assert!(
        retired.iter().all(|(_, thread)| *thread != audio_thread),
        "no backing instrument was dropped on the audio thread"
    );
    assert!(
        audible.load(Ordering::Relaxed) > 0,
        "the backing track was heard"
    );
    drop(engine);
    handle.collect_garbage();
    assert_eq!(drops.0.lock().unwrap().len(), RETIRED + 1);
}
