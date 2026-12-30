//! Serial executor, PDC and routing semantics.

#![allow(
    missing_docs,
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::float_cmp
)]

mod common;

hyperion_testkit::install_rt_guard!();

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::*;
use hyperion_core::{BusLayout, EventBody};
use hyperion_graph::{
    AudioConnection, ChannelMap, CompileOptions, Executor, GraphModel, NodeId, NodeSpec, NodeStore,
    compile,
};

fn opts() -> CompileOptions {
    CompileOptions::new(64)
}

/// Adds a latent stereo effect (model + store).
fn latent(m: &mut GraphModel, store: &mut NodeStore, latency: u32) -> NodeId {
    let id = m
        .add_node(NodeSpec::new("latent", stereo_fx()).with_latency(latency))
        .unwrap();
    store.insert(id, Box::new(Latent::new(latency, 2)));
    id
}

fn gain(m: &mut GraphModel, store: &mut NodeStore, g: f32) -> NodeId {
    let id = m.add_node(NodeSpec::new("gain", stereo_fx())).unwrap();
    store.insert(id, Box::new(Gain(g)));
    id
}

#[test]
fn diamond_impulse_is_sample_aligned() {
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let a = latent(&mut m, &mut store, 0);
    let b = latent(&mut m, &mut store, 100);
    let c = latent(&mut m, &mut store, 37);
    let sum = gain(&mut m, &mut store, 1.0);
    m.connect(AudioConnection::main(input, a)).unwrap();
    m.connect(AudioConnection::main(input, b)).unwrap();
    m.connect(AudioConnection::main(input, c)).unwrap();
    m.connect(AudioConnection::main(a, sum)).unwrap();
    m.connect(AudioConnection::main(b, sum)).unwrap();
    m.connect(AudioConnection::main(c, sum)).unwrap();
    m.connect(AudioConnection::main(sum, out)).unwrap();
    let plan = compile(&m, &opts()).unwrap();
    assert_eq!(plan.total_latency(), 100);
    let mut exec = Executor::new(plan, store);
    let stim = Stimulus {
        audio: vec![impulse(2, 400, 5)],
        events: Vec::new(),
    };
    let out = render(&mut exec, &stim, &[2], 0, 400, &[64]);
    for ch in &out.audio[0] {
        assert_eq!(nonzero(ch), vec![(105, 3.0)]);
    }
}

#[test]
fn sidechain_path_is_compensated() {
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let track = latent(&mut m, &mut store, 0);
    let key = latent(&mut m, &mut store, 50);
    let comp = m
        .add_node(NodeSpec::new(
            "comp",
            BusLayout::stereo_effect_with_sidechain(),
        ))
        .unwrap();
    store.insert(comp, Box::new(SidechainSum));
    m.connect(AudioConnection::main(input, track)).unwrap();
    m.connect(AudioConnection::main(input, key)).unwrap();
    m.connect(AudioConnection::main(track, comp)).unwrap();
    m.connect(AudioConnection::main(key, comp).to_bus(1))
        .unwrap();
    m.connect(AudioConnection::main(comp, out)).unwrap();
    let plan = compile(&m, &opts()).unwrap();
    assert_eq!(plan.total_latency(), 50);
    let l = plan.latency().node(comp).unwrap();
    assert_eq!((l.input, l.output), (50, 50));
    let mut exec = Executor::new(plan, store);
    let stim = Stimulus {
        audio: vec![impulse(2, 300, 0)],
        events: Vec::new(),
    };
    let out = render(&mut exec, &stim, &[2], 0, 300, &[32, 64, 17]);
    // Main (delayed by the graph) and sidechain (delayed by the plug-in) coincide.
    assert_eq!(nonzero(&out.audio[0][0]), vec![(50, 2.0)]);
}

#[test]
fn send_and_direct_paths_align_at_master() {
    // track(30) --> master ; track --0.5--> bus(20) --> master
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let track = latent(&mut m, &mut store, 30);
    let bus = latent(&mut m, &mut store, 20);
    let master = gain(&mut m, &mut store, 1.0);
    m.connect(AudioConnection::main(input, track)).unwrap();
    m.connect(AudioConnection::main(track, master)).unwrap();
    m.connect(AudioConnection::main(track, bus).gain(0.5))
        .unwrap();
    m.connect(AudioConnection::main(bus, master)).unwrap();
    m.connect(AudioConnection::main(master, out)).unwrap();
    let plan = compile(&m, &opts()).unwrap();
    assert_eq!(plan.total_latency(), 50);
    assert_eq!(plan.stats().delay_lines, 1);
    let mut exec = Executor::new(plan, store);
    let stim = Stimulus {
        audio: vec![impulse(2, 200, 3)],
        events: Vec::new(),
    };
    let out = render(&mut exec, &stim, &[2], 0, 200, &[64]);
    assert_eq!(nonzero(&out.audio[0][1]), vec![(53, 1.5)]);
}

#[test]
fn latency_change_recompiles_and_stays_aligned() {
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let a = latent(&mut m, &mut store, 10);
    let b = latent(&mut m, &mut store, 0);
    m.connect(AudioConnection::main(input, a)).unwrap();
    m.connect(AudioConnection::main(input, b)).unwrap();
    m.connect(AudioConnection::main(a, out)).unwrap();
    m.connect(AudioConnection::main(b, out)).unwrap();
    let mut exec = Executor::new(compile(&m, &opts()).unwrap(), store);
    assert_eq!(exec.plan().total_latency(), 10);

    // The plug-in reports a new latency: swap its processor (state reset), update the model,
    // recompile and swap the plan between blocks.
    exec.nodes_mut().insert(b, Box::new(Latent::new(70, 2)));
    assert!(m.set_latency(b, 70).unwrap());
    let old = exec.swap_plan(Box::new(compile(&m, &opts()).unwrap()));
    drop(old);
    assert_eq!(exec.plan().total_latency(), 70);
    // The route from `a` changed its delay (0 -> 60): it cross-fades for 256 frames, then the
    // paths are aligned again.
    let stim = Stimulus {
        audio: vec![impulse(2, 640, 321)],
        events: Vec::new(),
    };
    let out = render(&mut exec, &stim, &[2], 0, 640, &[64]);
    assert_eq!(nonzero(&out.audio[0][0]), vec![(391, 2.0)]);
}

#[test]
fn sleeping_node_is_skipped_until_input_arrives() {
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let s = m.add_node(NodeSpec::new("sleepy", stereo_fx())).unwrap();
    store.insert(
        s,
        Box::new(Sleepy {
            calls: calls.clone(),
        }),
    );
    // Gain node feeding it sleeps too (its input is silent) — exercises silence propagation.
    let pre = m.add_node(NodeSpec::new("pre", stereo_fx())).unwrap();
    store.insert(
        pre,
        Box::new(Sleepy {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    m.connect(AudioConnection::main(input, pre)).unwrap();
    m.connect(AudioConnection::main(pre, s)).unwrap();
    m.connect(AudioConnection::main(s, out)).unwrap();
    let mut exec = Executor::new(compile(&m, &opts()).unwrap(), store);

    // 10 silent blocks: one call (returns Sleep), then skipped.
    let silent = Stimulus {
        audio: vec![vec![vec![0.0; 640]; 2]],
        events: Vec::new(),
    };
    let _ = render(&mut exec, &silent, &[2], 0, 640, &[64]);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(exec.counters().skipped, 18);

    // Input arrives in the third block: woken, output correct.
    let stim = Stimulus {
        audio: vec![impulse(2, 640, 150)],
        events: Vec::new(),
    };
    let out = render(&mut exec, &stim, &[2], 0, 640, &[64]);
    assert_eq!(nonzero(&out.audio[0][0]), vec![(150, 1.0)]);
    // Calls: block 3 (impulse, Continue), block 4 (silent -> Sleep), then skipped again.
    assert_eq!(calls.load(Ordering::Relaxed), 3);
}

#[test]
fn events_are_routed_and_delay_compensated() {
    // ev_in -> thru(latency 0) -> synth; synth also gets audio from a 40-frame latent track, so
    // the synth's inputs sit at 40 and the notes must arrive 40 frames late.
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let ev_in = m.add_event_input(0).unwrap();
    let ev_out = m.add_event_output(0).unwrap();
    let thru = m
        .add_node(NodeSpec::new("thru", BusLayout::default()))
        .unwrap();
    store.insert(thru, Box::new(EventThru(0)));
    let track = latent(&mut m, &mut store, 40);
    let synth = m.add_node(NodeSpec::new("synth", stereo_fx())).unwrap();
    store.insert(synth, Box::new(NoteToImpulse));
    m.connect_events(ev_in, thru).unwrap();
    m.connect_events(thru, synth).unwrap();
    m.connect_events(thru, ev_out).unwrap();
    m.connect(AudioConnection::main(input, track)).unwrap();
    m.connect(AudioConnection::main(track, synth)).unwrap();
    m.connect(AudioConnection::main(synth, out)).unwrap();
    let plan = compile(&m, &opts()).unwrap();
    assert_eq!(plan.total_latency(), 40);
    let mut exec = Executor::new(plan, store);
    let stim = Stimulus {
        audio: vec![vec![vec![0.0; 400]; 2]],
        events: vec![vec![(10, note_on(0).body), (100, note_on(0).body)]],
    };
    let out = render(&mut exec, &stim, &[2], 1, 400, &[48, 64, 7]);
    assert_eq!(nonzero(&out.audio[0][0]), vec![(50, 1.0), (140, 1.0)]);
    // The MIDI output is aligned to the graph latency too.
    let times: Vec<u64> = out.events[0].iter().map(|(t, _)| *t).collect();
    assert_eq!(times, vec![50, 140]);
    assert!(matches!(out.events[0][0].1, EventBody::NoteOn { .. }));
}

#[test]
fn channel_maps() {
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let mono = m.add_audio_input(0, 1).unwrap();
    let quad = m.add_audio_input(1, 4).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let out4 = m.add_audio_output(1, 4).unwrap();
    // Mono -> stereo output: both sides at full gain.
    m.connect(AudioConnection::main(mono, out)).unwrap();
    // Quad channels 2..4 -> output channels 0..2 (with gain).
    m.connect(
        AudioConnection::main(quad, out)
            .gain(2.0)
            .channels(ChannelMap::Range {
                src: 2,
                dst: 0,
                count: 2,
            }),
    )
    .unwrap();
    // Mono into a 4-channel output through a stereo effect: stereo fills 0..2, rest silent.
    let fx = gain(&mut m, &mut store, 1.0);
    m.connect(AudioConnection::main(mono, fx)).unwrap();
    m.connect(AudioConnection::main(fx, out4)).unwrap();
    let mut exec = Executor::new(compile(&m, &opts()).unwrap(), store);
    let stim = Stimulus {
        audio: vec![
            vec![vec![1.0; 8]],
            vec![vec![10.0; 8], vec![20.0; 8], vec![30.0; 8], vec![40.0; 8]],
        ],
        events: Vec::new(),
    };
    let r = render(&mut exec, &stim, &[2, 4], 0, 8, &[8]);
    assert_eq!(r.audio[0][0], vec![61.0; 8]);
    assert_eq!(r.audio[0][1], vec![81.0; 8]);
    assert_eq!(r.audio[1][0], vec![1.0; 8]);
    assert_eq!(r.audio[1][1], vec![1.0; 8]);
    assert_eq!(r.audio[1][2], vec![0.0; 8]);
    assert_eq!(r.audio[1][3], vec![0.0; 8]);
}

#[test]
fn outputs_are_aligned_to_each_other() {
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let main_out = m.add_audio_output(0, 2).unwrap();
    let cue_out = m.add_audio_output(1, 2).unwrap();
    let fx = latent(&mut m, &mut store, 25);
    m.connect(AudioConnection::main(input, fx)).unwrap();
    m.connect(AudioConnection::main(fx, main_out)).unwrap();
    m.connect(AudioConnection::main(input, cue_out)).unwrap();
    let mut exec = Executor::new(compile(&m, &opts()).unwrap(), store);
    let stim = Stimulus {
        audio: vec![impulse(2, 128, 0)],
        events: Vec::new(),
    };
    let r = render(&mut exec, &stim, &[2, 2], 0, 128, &[64]);
    assert_eq!(nonzero(&r.audio[0][0]), vec![(25, 1.0)]);
    assert_eq!(nonzero(&r.audio[1][0]), vec![(25, 1.0)]);
}

#[test]
fn block_size_does_not_change_the_result() {
    let build = || {
        let mut m = GraphModel::new();
        let mut store = NodeStore::new();
        let input = m.add_audio_input(0, 2).unwrap();
        let out = m.add_audio_output(0, 2).unwrap();
        let a = latent(&mut m, &mut store, 13);
        let b = latent(&mut m, &mut store, 101);
        let c = gain(&mut m, &mut store, 0.25);
        let bus = gain(&mut m, &mut store, 1.0);
        m.connect(AudioConnection::main(input, a)).unwrap();
        m.connect(AudioConnection::main(input, b)).unwrap();
        m.connect(AudioConnection::main(a, c)).unwrap();
        m.connect(AudioConnection::main(c, bus)).unwrap();
        m.connect(AudioConnection::main(b, bus).gain(0.7)).unwrap();
        m.connect(AudioConnection::main(a, bus).gain(-0.3)).unwrap();
        m.connect(AudioConnection::main(bus, out)).unwrap();
        Executor::new(compile(&m, &CompileOptions::new(512)).unwrap(), store)
    };
    let signal: Vec<f32> = (0..3000)
        .map(|i| ((i * 7919) % 1000) as f32 / 1000.0 - 0.5)
        .collect();
    let stim = Stimulus {
        audio: vec![vec![signal.clone(), signal]],
        events: Vec::new(),
    };
    let reference = render(&mut build(), &stim, &[2], 0, 3000, &[512]);
    for blocks in [&[1usize][..], &[64], &[33, 200, 7, 512, 1], &[127, 128]] {
        let r = render(&mut build(), &stim, &[2], 0, 3000, blocks);
        assert_eq!(r.bits(), reference.bits(), "blocks {blocks:?}");
    }
}

#[test]
fn missing_processor_outputs_silence() {
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let ghost = m.add_node(NodeSpec::new("ghost", stereo_fx())).unwrap();
    let fine = gain(&mut m, &mut store, 1.0);
    m.connect(AudioConnection::main(input, ghost)).unwrap();
    m.connect(AudioConnection::main(input, fine)).unwrap();
    m.connect(AudioConnection::main(ghost, out)).unwrap();
    m.connect(AudioConnection::main(fine, out)).unwrap();
    let mut exec = Executor::new(compile(&m, &opts()).unwrap(), store);
    let stim = Stimulus {
        audio: vec![vec![vec![1.0; 64]; 2]],
        events: Vec::new(),
    };
    let r = render(&mut exec, &stim, &[2], 0, 64, &[64]);
    assert_eq!(r.audio[0][0], vec![1.0; 64]);
    assert_eq!(exec.counters().missing, 1);
}

#[test]
fn oversized_block_is_rejected_with_silence() {
    let mut m = GraphModel::new();
    let input = m.add_audio_input(0, 1).unwrap();
    let out = m.add_audio_output(0, 1).unwrap();
    m.connect(AudioConnection::main(input, out)).unwrap();
    let mut exec = Executor::new(
        compile(&m, &CompileOptions::new(16)).unwrap(),
        NodeStore::new(),
    );
    let stim = Stimulus {
        audio: vec![vec![vec![1.0; 32]]],
        events: Vec::new(),
    };
    let r = render(&mut exec, &stim, &[1], 0, 32, &[32]);
    assert_eq!(r.audio[0][0], vec![0.0; 32]);
    assert_eq!(exec.counters().oversized, 1);
}

#[test]
fn sanitize_contains_wild_output() {
    struct Wild;
    impl hyperion_core::Processor for Wild {
        fn prepare(
            &mut self,
            _: &hyperion_core::PrepareInfo,
        ) -> Result<(), hyperion_core::ProcessorError> {
            Ok(())
        }
        fn process(
            &mut self,
            ctx: &mut hyperion_core::ProcessContext<'_, '_>,
        ) -> hyperion_core::ProcessStatus {
            ctx.main.channel_mut(0).fill(f32::INFINITY);
            ctx.main.channel_mut(1).fill(-1000.0);
            hyperion_core::ProcessStatus::Continue
        }
    }
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let out = m.add_audio_output(0, 2).unwrap();
    let w = m
        .add_node(NodeSpec::new("wild", BusLayout::stereo_instrument()).with_sanitize(true))
        .unwrap();
    store.insert(w, Box::new(Wild));
    m.connect(AudioConnection::main(w, out)).unwrap();
    let mut exec = Executor::new(compile(&m, &opts()).unwrap(), store);
    let r = render(&mut exec, &Stimulus::default(), &[2], 0, 8, &[8]);
    assert_eq!(r.audio[0][0], vec![0.0; 8]);
    assert_eq!(r.audio[0][1], vec![-32.0; 8]);
}

/// input -> a (no latency) -> sum, input -> b (reports 100, does not delay) -> sum -> out;
/// ev_in -> ev_out. Path a and the events are compensated by 100 frames of graph delay.
fn compensated_pair() -> Executor {
    let mut m = GraphModel::new();
    let mut store = NodeStore::new();
    let input = m.add_audio_input(0, 2).unwrap();
    let out = m.add_audio_output(0, 2).unwrap();
    let ev_in = m.add_event_input(0).unwrap();
    let ev_out = m.add_event_output(0).unwrap();
    let a = gain(&mut m, &mut store, 1.0);
    let b = m
        .add_node(NodeSpec::new("b", stereo_fx()).with_latency(100))
        .unwrap();
    store.insert(b, Box::new(Gain(1.0)));
    let sum = gain(&mut m, &mut store, 1.0);
    m.connect(AudioConnection::main(input, a)).unwrap();
    m.connect(AudioConnection::main(input, b)).unwrap();
    m.connect(AudioConnection::main(a, sum)).unwrap();
    m.connect(AudioConnection::main(b, sum)).unwrap();
    m.connect(AudioConnection::main(sum, out)).unwrap();
    m.connect_events(ev_in, ev_out).unwrap();
    let plan = compile(&m, &opts()).unwrap();
    assert_eq!(plan.total_latency(), 100);
    Executor::new(plan, store)
}

fn impulse_and_note() -> Stimulus {
    Stimulus {
        audio: vec![impulse(2, 400, 5)],
        events: vec![vec![(10, note_on(0).body)]],
    }
}

#[test]
fn reset_delays_flushes_compensation_history() {
    let stim = impulse_and_note();
    let plain = render(&mut compensated_pair(), &stim, &[2], 1, 400, &[64]);
    assert_eq!(nonzero(&plain.audio[0][0]), vec![(5, 1.0), (105, 1.0)]);
    assert_eq!(plain.events[0].len(), 1);
    assert_eq!(plain.events[0][0].0, 110);

    // A locate after the first block: the delayed copy and the pending note are gone.
    let mut exec = compensated_pair();
    let mut block = 0;
    let out = render_with(&mut exec, &stim, &[2], 1, 400, &[64], |exec, io| {
        if block == 1 {
            hyperion_testkit::rt::assert_rt_safe(|| exec.reset_delays());
        }
        block += 1;
        exec.process(io);
    });
    assert_eq!(nonzero(&out.audio[0][0]), vec![(5, 1.0)]);
    assert!(out.events[0].is_empty());
    assert_eq!(exec.plan().stats().delay_lines, 1);
}

#[test]
fn adopt_history_moves_delays_to_another_executor() {
    let stim = impulse_and_note();
    let silence = Stimulus {
        audio: vec![vec![vec![0.0; 400]; 2]],
        events: vec![Vec::new()],
    };
    // The old executor plays 64 frames: the impulse (frame 5) and the note (frame 10) are in
    // its delay line / event queue.
    let mut old = compensated_pair();
    let first = render(&mut old, &stim, &[2], 1, 64, &[64]);
    assert_eq!(nonzero(&first.audio[0][0]), vec![(5, 1.0)]);
    // The new executor has a different clock (32 frames already played).
    let mut new = compensated_pair();
    render(&mut new, &silence, &[2], 1, 32, &[32]);
    hyperion_testkit::rt::assert_rt_safe(|| new.adopt_history(&mut old));
    // The stream continues at frame 64 on the new executor.
    let rest = render(&mut new, &silence, &[2], 1, 200, &[64, 13]);
    assert_eq!(nonzero(&rest.audio[0][0]), vec![(105 - 64, 1.0)]);
    let times: Vec<u64> = rest.events[0].iter().map(|(t, _)| *t).collect();
    assert_eq!(times, vec![110 - 64]);

    // Plan-level adoption carries the audio history (it has no clock of its own; pending events
    // keep the old executor's clock, see `Executor::adopt_history`).
    let mut a = compensated_pair();
    render(&mut a, &stim, &[2], 1, 64, &[64]);
    let (mut plan_a, _) = a.into_parts();
    let (mut plan_b, store_b) = compensated_pair().into_parts();
    hyperion_testkit::rt::assert_rt_safe(|| plan_b.adopt_history(&mut plan_a));
    let mut b = Executor::from_boxed(plan_b, store_b);
    let rest = render(&mut b, &silence, &[2], 1, 200, &[64]);
    assert_eq!(nonzero(&rest.audio[0][0]), vec![(105 - 64, 1.0)]);
}
