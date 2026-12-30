//! Live plan changes: thousands of edits while an audio thread renders.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation
)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use common::*;
use hyperion_core::{AudioBuffer, AudioViewMut, BusLayout, EventBuffer, TransportInfo};
use hyperion_graph::{
    AudioConnection, CommitError, EdgeId, GraphConfig, GraphController, GraphIo, GraphRuntime,
    LatencyCell, NodeId, NodeSpec, ParallelConfig, WorkerPool, graph,
};
use hyperion_rt::collector::Collector;
use hyperion_rt::no_alloc::global_violation_count;
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};
use hyperion_testkit::rt::{AllocViolations, check_rt_safe};

hyperion_testkit::install_rt_guard!();

const BLOCKS: [usize; 7] = [64, 17, 128, 1, 99, 128, 33];

/// Small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> Option<T> {
        (!v.is_empty()).then(|| v[self.below(v.len())])
    }
}

struct Core {
    sine: NodeId,
    latent: NodeId,
    master: NodeId,
}

/// sine → latent(100) → master, sine → master (PDC delay 100), master → output 0.
fn build_core(ctl: &mut GraphController) -> Core {
    let sine = ctl
        .add_processor(
            NodeSpec::new("sine", BusLayout::stereo_instrument()),
            Box::new(Sine::new(0.0123)),
        )
        .unwrap();
    let latent = ctl
        .add_processor(
            NodeSpec::new("latent", stereo_fx()),
            Box::new(Latent::new(100, 2)),
        )
        .unwrap();
    let master = ctl
        .add_processor(NodeSpec::new("master", stereo_fx()), Box::new(Gain(1.0)))
        .unwrap();
    let out = ctl.add_audio_output(0, 2).unwrap();
    ctl.connect(AudioConnection::main(sine, latent)).unwrap();
    ctl.connect(AudioConnection::main(latent, master)).unwrap();
    ctl.connect(AudioConnection::main(sine, master)).unwrap();
    ctl.connect(AudioConnection::main(master, out)).unwrap();
    Core {
        sine,
        latent,
        master,
    }
}

/// Renders blocks (cyclic [`BLOCKS`]) on the calling thread until `stop` is set (checked
/// between blocks) or `limit` frames are done. Each `process` call runs under the RT guard.
fn rt_render(
    rt: &mut GraphRuntime,
    stop: &AtomicBool,
    limit: usize,
) -> (Vec<Vec<f32>>, AllocViolations, usize) {
    let mut out = AudioBuffer::new(2, 128);
    let mut ev_out: Vec<EventBuffer> = Vec::new();
    let transport = TransportInfo::default();
    let mut result = vec![Vec::new(); 2];
    let mut violations = AllocViolations::default();
    let (mut t, mut blocks) = (0, 0);
    while t < limit && !stop.load(Ordering::Acquire) {
        let frames = BLOCKS[blocks % BLOCKS.len()].min(limit - t);
        out.set_frames(frames);
        {
            let mut views: Vec<AudioViewMut<'_>> = vec![out.view_mut()];
            let mut io = GraphIo {
                frames: frames as u32,
                audio_in: &[],
                audio_out: &mut views,
                events_in: &[],
                events_out: &mut ev_out,
                transport: &transport,
            };
            let ((), v) = check_rt_safe(|| rt.process(&mut io));
            violations = AllocViolations {
                allocs: violations.allocs + v.allocs,
                deallocs: violations.deallocs + v.deallocs,
                reallocs: violations.reallocs + v.reallocs,
                last_size: if v.is_clean() {
                    violations.last_size
                } else {
                    v.last_size
                },
            };
        }
        for (ch, r) in result.iter_mut().enumerate() {
            r.extend_from_slice(out.channel(ch));
        }
        t += frames;
        blocks += 1;
    }
    (result, violations, blocks)
}

/// Extra nodes the stress test adds and removes around the core without changing its output:
/// `silent` tracks have no inputs and feed the master (latency ≤ 100, so the master's PDC stays
/// put); `sinks` read from the core or other sinks and never reach the master.
#[derive(Default)]
struct Extras {
    silent: Vec<NodeId>,
    sinks: Vec<NodeId>,
    edges: Vec<EdgeId>,
}

fn random_edit(ctl: &mut GraphController, core: &Core, x: &mut Extras, rng: &mut Rng) {
    let crowded = x.silent.len() + x.sinks.len() >= 40;
    match if crowded { 2 } else { rng.below(8) } {
        0 => {
            let lat = rng.below(101) as u32;
            let p: Box<dyn hyperion_core::Processor> = if rng.below(2) == 0 {
                Box::new(Latent::new(lat, 2))
            } else {
                Box::new(Gain(0.5))
            };
            let id = ctl
                .add_processor(NodeSpec::new("silent", stereo_fx()), p)
                .unwrap();
            let e = ctl.connect(AudioConnection::main(id, core.master)).unwrap();
            x.silent.push(id);
            x.edges.push(e);
        }
        1 => {
            let lat = rng.below(3000) as u32;
            let id = ctl
                .add_processor(
                    NodeSpec::new("sink", BusLayout::stereo_effect_with_sidechain()),
                    Box::new(Latent::new(lat, 2)),
                )
                .unwrap();
            let src = if rng.below(2) == 0 {
                core.sine
            } else {
                core.latent
            };
            let bus = rng.below(2) as u16;
            if let Ok(e) = ctl.connect(AudioConnection::main(src, id).to_bus(bus)) {
                x.edges.push(e);
            }
            x.sinks.push(id);
        }
        2 => {
            let total = x.silent.len() + x.sinks.len();
            if total > 0 {
                let k = rng.below(total);
                let id = if k < x.silent.len() {
                    x.silent.swap_remove(k)
                } else {
                    x.sinks.swap_remove(k - x.silent.len())
                };
                // A node added since the last successful commit comes back at once.
                if let Some(mut p) = ctl.remove_node(id).unwrap() {
                    p.release();
                }
            }
        }
        3 => {
            let mut sources = x.sinks.clone();
            sources.push(core.sine);
            sources.push(core.latent);
            if let (Some(from), Some(to)) = (rng.pick(&sources), rng.pick(&x.sinks)) {
                let bus = rng.below(2) as u16;
                if let Ok(e) = ctl.connect(AudioConnection::main(from, to).to_bus(bus)) {
                    x.edges.push(e);
                }
            }
        }
        4 => {
            if let (Some(from), Some(to)) = (rng.pick(&x.sinks), rng.pick(&x.sinks))
                && let Ok(e) = ctl.connect_events(from, to)
            {
                x.edges.push(e);
            }
        }
        5 => {
            if !x.edges.is_empty() {
                let e = x.edges.swap_remove(rng.below(x.edges.len()));
                let _ = ctl.disconnect(e); // may be gone with a removed node
            }
        }
        6 => {
            if let Some(id) = rng.pick(&x.silent) {
                ctl.set_latency(id, rng.below(101) as u32).unwrap();
            } else if let Some(id) = rng.pick(&x.sinks) {
                ctl.set_latency(id, rng.below(3000) as u32).unwrap();
            }
        }
        _ => {
            if let Some(e) = rng.pick(&x.edges) {
                let _ = ctl.set_gain(e, (rng.below(200) as f32) / 100.0);
            }
        }
    }
}

#[test]
fn thousands_of_plan_changes_keep_the_unchanged_path_continuous_and_rt_safe() {
    const COMMITS: u64 = 3000;
    let mut collector = Collector::new();
    let mut config = GraphConfig::new(48_000.0, 128);
    config.node_capacity = 4; // the arena has to grow while running
    let (mut ctl, mut rt) = graph(config.clone(), &collector.handle()).unwrap();
    // Two helpers: wide plans run in parallel (helpers run under RT scopes too).
    let pool: Arc<dyn WorkerPool> = Arc::new(
        RtWorkerPool::new(RtWorkerPoolConfig {
            workers: 2,
            spin: Duration::from_micros(20),
            ..RtWorkerPoolConfig::default()
        })
        .unwrap(),
    );
    let mut par = ParallelConfig::new(48_000.0).offline();
    par.min_steps = 4;
    rt.set_pool(Some(pool), par);
    let core = build_core(&mut ctl);
    ctl.commit().unwrap();
    let global_before = global_violation_count();

    let stop = Arc::new(AtomicBool::new(false));
    let rt_thread = {
        let stop = stop.clone();
        thread::spawn(move || {
            let (audio, violations, blocks) = rt_render(&mut rt, &stop, usize::MAX);
            (audio, violations, blocks, rt.applied(), rt.counters())
        })
    };

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut extras = Extras::default();
    let mut returned = 0usize;
    let mut busy = 0u64;
    while ctl.commits() < COMMITS {
        for _ in 0..=rng.below(3) {
            random_edit(&mut ctl, &core, &mut extras, &mut rng);
        }
        match ctl.commit() {
            Ok(_) => {}
            Err(CommitError::Busy) => {
                busy += 1;
                thread::yield_now();
            }
            Err(e) => panic!("commit failed: {e}"),
        }
        for (_, mut p) in ctl.collect() {
            p.release();
            returned += 1;
        }
        collector.collect();
    }
    // Let the audio thread apply the last update, then stop it.
    while ctl.in_flight() > 0 {
        ctl.collect();
        thread::yield_now();
    }
    stop.store(true, Ordering::Release);
    let (audio, violations, blocks, applied, counters) = rt_thread.join().unwrap();
    let global_after = global_violation_count();
    ctl.collect();
    collector.collect();

    assert!(applied >= COMMITS, "applied {applied}");
    assert!(returned > 100, "removed processors came back: {returned}");
    assert!(
        violations.is_clean(),
        "audio thread allocated or freed while applying {applied} updates: {violations:?}"
    );
    assert_eq!(
        global_after, global_before,
        "audio thread or graph helpers allocated or freed"
    );
    assert!(counters.parallel_blocks > 0, "{counters:?}");
    assert_eq!(counters.errors, 0);
    assert_eq!(counters.oversized, 0);
    assert_eq!(counters.missing, 0);

    // Reference: the core alone, rendered with the same block sizes.
    let (mut ref_ctl, mut ref_rt) = graph(config, &collector.handle()).unwrap();
    build_core(&mut ref_ctl);
    ref_ctl.commit().unwrap();
    let never = AtomicBool::new(false);
    let total = audio[0].len();
    let (expected, ref_violations, _) = rt_render(&mut ref_rt, &never, total);
    assert!(ref_violations.is_clean());
    assert!(total > 10_000, "rendered {total} frames in {blocks} blocks");
    assert!(
        expected[0][100..].iter().any(|s| *s > 1.0),
        "core is audible"
    );
    for ch in 0..2 {
        if let Some(i) = (0..total).find(|&i| audio[ch][i] != expected[ch][i]) {
            panic!(
                "channel {ch} differs at frame {i}: live {} vs reference {} \
                 ({applied} updates over {blocks} blocks, {busy} busy commits)",
                audio[ch][i], expected[ch][i]
            );
        }
    }
}

#[test]
fn latency_change_while_running_realigns_paths() {
    let collector = Collector::new();
    let (mut ctl, mut rt) = graph(GraphConfig::new(48_000.0, 128), &collector.handle()).unwrap();
    let input = ctl.add_audio_input(0, 2).unwrap();
    let cell = LatencyCell::new(100);
    let var = ctl
        .add_processor(
            NodeSpec::new("var", stereo_fx()),
            Box::new(VarLatent::new(cell.clone(), 2)),
        )
        .unwrap();
    ctl.watch_latency(var, cell.clone()).unwrap();
    let master = ctl
        .add_processor(NodeSpec::new("master", stereo_fx()), Box::new(Gain(1.0)))
        .unwrap();
    let out = ctl.add_audio_output(0, 2).unwrap();
    ctl.connect(AudioConnection::main(input, var)).unwrap();
    ctl.connect(AudioConnection::main(var, master)).unwrap();
    ctl.connect(AudioConnection::main(input, master)).unwrap();
    ctl.connect(AudioConnection::main(master, out)).unwrap();
    ctl.commit().unwrap();
    assert_eq!(ctl.latency().total, 100);

    let mut stim = Stimulus::default();
    let mut audio = impulse(2, 8000, 1000);
    for ch in &mut audio {
        ch[5000] = 1.0;
    }
    stim.audio.push(audio);
    let mut t = 0usize;
    let rendered = render_with(&mut rt, &stim, &[2], 0, 8000, &BLOCKS, |rt, io| {
        if t >= 3000 && cell.get() == 100 {
            // The plugin reports a new latency; the controller recompiles PDC.
            cell.set(300);
            assert!(ctl.commit().unwrap());
            assert_eq!(ctl.latency().total, 300);
        }
        rt.process(io);
        t += io.frames as usize;
    });
    for ch in 0..2 {
        assert_eq!(
            nonzero(&rendered.audio[0][ch]),
            vec![(1100, 2.0), (5300, 2.0)],
            "channel {ch}"
        );
    }
    assert_eq!(rt.executor().plan().total_latency(), 300);
}

#[test]
fn live_latency_change_cross_fades_the_compensated_route() {
    // sine --> master (compensated by the watched plug-in's latency); var (silent) --> master.
    let collector = Collector::new();
    let (mut ctl, mut rt) = graph(GraphConfig::new(48_000.0, 64), &collector.handle()).unwrap();
    let cell = LatencyCell::new(100);
    let sine = ctl
        .add_processor(
            NodeSpec::new("sine", BusLayout::stereo_instrument()),
            Box::new(Sine::new(0.001)),
        )
        .unwrap();
    let var = ctl
        .add_processor(
            NodeSpec::new("var", stereo_fx()),
            Box::new(VarLatent::new(cell.clone(), 2)),
        )
        .unwrap();
    ctl.watch_latency(var, cell.clone()).unwrap();
    let master = ctl
        .add_processor(NodeSpec::new("master", stereo_fx()), Box::new(Gain(1.0)))
        .unwrap();
    let out = ctl.add_audio_output(0, 2).unwrap();
    ctl.connect(AudioConnection::main(sine, master)).unwrap();
    ctl.connect(AudioConnection::main(var, master)).unwrap();
    ctl.connect(AudioConnection::main(master, out)).unwrap();
    ctl.commit().unwrap();

    let mut t = 0usize;
    let rendered = render_with(
        &mut rt,
        &Stimulus::default(),
        &[2],
        0,
        4096,
        &[64],
        |rt, io| {
            if t == 1024 {
                cell.set(300);
                assert!(ctl.commit().unwrap());
            }
            let (_, v) = check_rt_safe(|| rt.process(io));
            assert!(v.is_clean(), "{v:?}");
            t += io.frames as usize;
        },
    );
    let left = &rendered.audio[0][0];
    let step = left
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    // Sine slope 2π·0.001 plus the fade ramp (2/256); a jump would be ~1.
    assert!(step < 0.015, "max step {step}");
    assert_eq!(rt.executor().plan().total_latency(), 300);
}

/// Records the thread it is dropped on.
struct DropProbe {
    drops: Arc<std::sync::Mutex<Vec<thread::ThreadId>>>,
}

impl hyperion_core::Processor for DropProbe {
    fn prepare(
        &mut self,
        _: &hyperion_core::PrepareInfo,
    ) -> Result<(), hyperion_core::ProcessorError> {
        Ok(())
    }
    fn process(
        &mut self,
        _: &mut hyperion_core::ProcessContext<'_, '_>,
    ) -> hyperion_core::ProcessStatus {
        hyperion_core::ProcessStatus::Continue
    }
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.drops.lock().unwrap().push(thread::current().id());
    }
}

#[test]
fn processors_are_only_dropped_on_the_controller_thread() {
    let main = thread::current().id();
    let drops = Arc::new(std::sync::Mutex::new(Vec::new()));
    // The collector frees garbage on its own thread; it must never see a processor.
    let collector = Collector::new();
    let handle = collector.handle();
    let gc = collector
        .spawn_background("graph-test-gc", Duration::from_micros(200))
        .unwrap();
    let mut config = GraphConfig::new(48_000.0, 128);
    config.node_capacity = 2;
    config.queue_capacity = 4;
    let (mut ctl, rt) = graph(config, &handle).unwrap();
    let master = ctl
        .add_processor(NodeSpec::new("master", stereo_fx()), Box::new(Gain(1.0)))
        .unwrap();
    let out = ctl.add_audio_output(0, 2).unwrap();
    ctl.connect(AudioConnection::main(master, out)).unwrap();
    ctl.commit().unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let audio = {
        let stop = stop.clone();
        thread::spawn(move || {
            let mut rt = rt;
            rt_render(&mut rt, &stop, usize::MAX);
            rt // handed back to the main thread after the "device" stopped
        })
    };

    let mut rng = Rng(7);
    let mut live: Vec<NodeId> = Vec::new();
    let mut created = 0usize;
    for _ in 0..600 {
        if live.len() < 12 || rng.below(2) == 0 {
            let id = ctl
                .add_processor(
                    NodeSpec::new("probe", stereo_fx()),
                    Box::new(DropProbe {
                        drops: drops.clone(),
                    }),
                )
                .unwrap();
            ctl.connect(AudioConnection::main(id, master)).unwrap();
            live.push(id);
            created += 1;
        } else {
            let id = live.swap_remove(rng.below(live.len()));
            drop(ctl.remove_node(id).unwrap()); // uncommitted additions come back at once
        }
        match ctl.commit() {
            Ok(_) | Err(CommitError::Busy) => {}
            Err(e) => panic!("{e}"),
        }
        for (_, mut p) in ctl.collect() {
            p.release();
        }
        thread::yield_now();
    }
    stop.store(true, Ordering::Release);
    let rt = audio.join().unwrap();
    let rest = ctl.shutdown(rt);
    // The master gain, every live probe, and removals the audio thread had not returned yet.
    assert!(rest.len() > live.len(), "{} returned", rest.len());
    drop(rest);
    drop(gc); // final collection on the collector thread

    let drops = drops.lock().unwrap();
    assert_eq!(drops.len(), created, "every probe dropped exactly once");
    assert!(
        drops.iter().all(|t| *t == main),
        "a processor was dropped off the controller thread"
    );
}
