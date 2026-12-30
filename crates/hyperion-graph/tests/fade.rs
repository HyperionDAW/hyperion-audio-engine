//! Route cross-fades: a plan swap that changes a route's delay (latency change, PDC bypass for
//! monitoring) fades the route from its old to its new delay over 256 frames instead of jumping.

#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::needless_range_loop
)]

mod common;

hyperion_testkit::install_rt_guard!();

use common::*;
use hyperion_core::BusLayout;
use hyperion_graph::{
    AudioConnection, CompileOptions, EdgeId, Executor, GraphModel, NodeId, NodeSpec, NodeStore,
    compile, compile_after,
};
use hyperion_testkit::rt::assert_rt_safe;

/// Sine frequency (cycles per sample): the largest step of the clean signal is 2π·F.
const F: f64 = 0.001;
const BLOCK: usize = 64;
/// Plan swaps happen at this frame (a block boundary).
const SWAP: usize = 1024;
const FADE: usize = 256;

fn opts() -> CompileOptions {
    CompileOptions::new(BLOCK as u32)
}

/// sine --(route)--> sum --> out; `pad` (silent, reports `latency`) --> sum. The route is
/// delayed by `latency` for compensation.
struct Rig {
    model: GraphModel,
    pad: NodeId,
    route: EdgeId,
}

impl Rig {
    fn new(latency: u32) -> (Self, NodeStore) {
        let mut model = GraphModel::new();
        let mut store = NodeStore::new();
        let sine = model
            .add_node(NodeSpec::new("sine", BusLayout::stereo_instrument()))
            .unwrap();
        store.insert(sine, Box::new(Sine::new(F)));
        let pad = model
            .add_node(NodeSpec::new("pad", stereo_fx()).with_latency(latency))
            .unwrap();
        store.insert(pad, Box::new(Gain(0.0)));
        let sum = model.add_node(NodeSpec::new("sum", stereo_fx())).unwrap();
        store.insert(sum, Box::new(Gain(1.0)));
        let out = model.add_audio_output(0, 2).unwrap();
        let route = model.connect(AudioConnection::main(sine, sum)).unwrap();
        model.connect(AudioConnection::main(pad, sum)).unwrap();
        model.connect(AudioConnection::main(sum, out)).unwrap();
        (Self { model, pad, route }, store)
    }

    fn executor(latency: u32) -> (Self, Executor) {
        let (rig, store) = Self::new(latency);
        let plan = compile(&rig.model, &opts()).unwrap();
        (rig, Executor::new(plan, store))
    }

    /// Recompiles after a model change and swaps the plan in (between blocks, RT-checked).
    fn swap(&self, exec: &mut Executor) {
        let plan = compile_after(&self.model, &opts(), &exec.plan().route_history()).unwrap();
        let plan = Box::new(plan);
        let old = assert_rt_safe(|| exec.swap_plan(plan));
        drop(old);
    }
}

/// Renders `frames` frames (left channel), every block under the RT allocation check.
fn play(exec: &mut Executor, frames: usize) -> Vec<f32> {
    let out = render_with(
        exec,
        &Stimulus::default(),
        &[2],
        0,
        frames,
        &[BLOCK],
        |exec, io| assert_rt_safe(|| exec.process(io)),
    );
    out.audio[0][0].clone()
}

/// The clean signal: the sine delayed by `delay` frames.
fn sine_at(n: usize, delay: usize) -> f32 {
    if n < delay {
        return 0.0;
    }
    let mut phase = 0.0f64;
    let inc = F * core::f64::consts::TAU;
    for _ in 0..n - delay {
        phase += inc;
        if phase >= core::f64::consts::TAU {
            phase -= core::f64::consts::TAU;
        }
    }
    phase.sin() as f32
}

/// Largest sample-to-sample step in `range`.
fn max_step(signal: &[f32], range: core::ops::Range<usize>) -> f32 {
    signal[range.start..range.end]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// Step bound during a fade: the sine's own slope plus the fade's ramp over the largest
/// difference of two unit sines (2 / 256 per sample), with margin.
fn fade_bound() -> f32 {
    (core::f64::consts::TAU * F) as f32 + 2.0 / FADE as f32 + 1e-3
}

#[test]
fn latency_change_cross_fades_instead_of_jumping() {
    let (mut rig, mut exec) = Rig::executor(100);
    let mut out = play(&mut exec, SWAP);
    assert!(rig.model.set_latency(rig.pad, 300).unwrap());
    rig.swap(&mut exec);
    assert_eq!(exec.plan().total_latency(), 300);
    out.extend(play(&mut exec, 2048));

    // Without a fade the output would jump from the 100-frame tap to the 300-frame tap.
    let jump = (sine_at(SWAP, 300) - sine_at(SWAP - 1, 100)).abs();
    assert!(jump > 0.5, "the test needs a large tap difference: {jump}");
    let step = max_step(&out, 0..out.len());
    assert!(step < fade_bound(), "max step {step} (naive jump {jump})");
    // Before the swap and after the fade the route is exactly the delayed sine.
    for n in (SWAP - 200..SWAP).chain(SWAP + FADE..out.len()) {
        let delay = if n < SWAP { 100 } else { 300 };
        assert!((out[n] - sine_at(n, delay)).abs() < 1e-4, "frame {n}");
    }
}

#[test]
fn compensation_bypass_toggles_cross_fade() {
    let (mut rig, mut exec) = Rig::executor(100);
    let mut out = play(&mut exec, SWAP);

    // Live monitoring: the route skips its 100-frame compensation delay.
    assert!(rig.model.set_compensated(rig.route, false).unwrap());
    rig.swap(&mut exec);
    assert_eq!(
        exec.plan().total_latency(),
        100,
        "other paths keep their latency"
    );
    out.extend(play(&mut exec, SWAP));
    // Back to compensated.
    assert!(rig.model.set_compensated(rig.route, true).unwrap());
    rig.swap(&mut exec);
    out.extend(play(&mut exec, SWAP));

    let jump = (sine_at(SWAP, 0) - sine_at(SWAP - 1, 100)).abs();
    assert!(jump > 0.5, "{jump}");
    let step = max_step(&out, 0..out.len());
    assert!(step < fade_bound(), "max step {step} (naive jump {jump})");
    for n in SWAP + FADE..2 * SWAP {
        assert!((out[n] - sine_at(n, 0)).abs() < 1e-4, "bypassed, frame {n}");
    }
    for n in 2 * SWAP + FADE..3 * SWAP {
        assert!(
            (out[n] - sine_at(n, 100)).abs() < 1e-4,
            "compensated, frame {n}"
        );
    }
}

#[test]
fn swap_during_a_fade_starts_from_the_current_mix() {
    let (mut rig, mut exec) = Rig::executor(100);
    let mut out = play(&mut exec, SWAP);
    rig.model.set_latency(rig.pad, 300).unwrap();
    rig.swap(&mut exec);
    out.extend(play(&mut exec, 2 * BLOCK)); // half-way through the fade
    rig.model.set_latency(rig.pad, 150).unwrap();
    rig.swap(&mut exec);
    out.extend(play(&mut exec, 2048));

    let step = max_step(&out, 0..out.len());
    assert!(step < fade_bound(), "max step {step}");
    let settled = SWAP + 2 * BLOCK + FADE;
    for n in settled..out.len() {
        assert!((out[n] - sine_at(n, 150)).abs() < 1e-4, "frame {n}");
    }
}

#[test]
fn rapid_swaps_stay_bounded_and_settle() {
    // A new latency every block, faster than any fade completes: taps are folded (at most
    // three old taps per route), which bounds but does not remove the error.
    let (mut rig, mut exec) = Rig::executor(100);
    let mut out = play(&mut exec, SWAP);
    for latency in [300, 40, 220, 0, 180, 60] {
        rig.model.set_latency(rig.pad, latency).unwrap();
        rig.swap(&mut exec);
        out.extend(play(&mut exec, BLOCK));
    }
    out.extend(play(&mut exec, 1024));
    let step = max_step(&out, 0..out.len());
    eprintln!("rapid swaps: max step {step}");
    assert!(step < 0.1, "max step {step}");
    let settled = SWAP + 6 * BLOCK + FADE;
    for n in settled..out.len() {
        assert!((out[n] - sine_at(n, 60)).abs() < 1e-4, "frame {n}");
    }
}

#[test]
fn plain_compile_cannot_fade_a_route_whose_line_disappears() {
    // Without the previous plan's route history the new plan keeps no line for a route whose
    // delay drops to 0, so that route switches at once (documented fallback).
    let (mut rig, mut exec) = Rig::executor(100);
    let mut out = play(&mut exec, SWAP);
    rig.model.set_latency(rig.pad, 0).unwrap();
    let plan = compile(&rig.model, &opts()).unwrap();
    assert_eq!(plan.stats().delay_lines, 0);
    drop(exec.swap_plan(Box::new(plan)));
    out.extend(play(&mut exec, 512));
    assert!(max_step(&out, SWAP - 2..SWAP + 2) > 0.5);

    // With the history the same change fades.
    let (mut rig, mut exec) = Rig::executor(100);
    let mut out = play(&mut exec, SWAP);
    rig.model.set_latency(rig.pad, 0).unwrap();
    rig.swap(&mut exec);
    assert_eq!(exec.plan().stats().delay_lines, 1, "kept for the fade");
    out.extend(play(&mut exec, 512));
    assert!(max_step(&out, 0..out.len()) < fade_bound());
    // The next plan drops the line again.
    rig.swap(&mut exec);
    assert_eq!(exec.plan().stats().delay_lines, 0);
}

#[test]
fn reset_delays_cancels_fades() {
    let (mut rig, mut exec) = Rig::executor(100);
    play(&mut exec, SWAP);
    rig.model.set_latency(rig.pad, 300).unwrap();
    rig.swap(&mut exec);
    assert_rt_safe(|| exec.reset_delays());
    let out = play(&mut exec, 512);
    // Locate: nothing from before (no old taps), the delayed sine starts after 300 frames.
    assert!(out[..300].iter().all(|s| *s == 0.0));
}
