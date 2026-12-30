//! The take system over many rounds and under load (1.x probe, sections
//! `memory` and `realtime`): folders, comps, Smart Comp and live loops give back every heap
//! block they take, counted by the checking allocator rather than read off the process's
//! memory; the wall-clock costs are measured by ignored `perf` tests only (a loaded machine
//! makes them meaningless as a gate).

#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::print_stdout,
    reason = "test signals and frame counts are small, known values"
)]

use std::time::Instant;

use hyperion_audio_io::StreamTime;
use hyperion_core::AudioBuffer;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::record::smart_comp::{AnalysedTake, Settings, analyse};
use hyperion_engine::record::takes::{CompSegment, Take, TakeFolder, TakeId};
use hyperion_engine::session::{RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind};
use hyperion_engine::stage::{
    FollowAction, FollowKind, LaunchMode, StageContentDesc, StageMaterial, StageSlotDesc,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{
    Engine, EngineConfig, EngineHandle, LooperRequest, LooperSetup, LooperState, SessionCompiler,
    StageRequest, StageRt, StageView,
};
use hyperion_testkit::rt::check_rt_safe;

use crate::support;

const BLOCK: u32 = 512;

/// A voice-like tone (four harmonics) of `seconds` at 16 kHz, `cents` off 220 Hz, with a
/// little noise.
fn sung(seconds: f64, cents: f64, noise: f32) -> Vec<f32> {
    let rate = 16_000.0;
    let f0 = 220.0 * 2f64.powf(cents / 1200.0);
    let mut seed = 0x2545_f491_u32;
    (0..(seconds * rate) as usize)
        .map(|k| {
            let t = k as f64 / rate;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let white = (f64::from(seed >> 8) / f64::from(1u32 << 24)) * 2.0 - 1.0;
            let voiced = if (t % 2.0) < 1.6 { 1.0 } else { 0.0 };
            let tone: f64 = (1..=4)
                .map(|h| (std::f64::consts::TAU * f0 * f64::from(h) * t).sin() / f64::from(h))
                .sum();
            (tone * 0.15 * voiced + white * f64::from(noise)) as f32
        })
        .collect()
}

fn takes_for_smart_comp(seconds: f64) -> Vec<AnalysedTake> {
    [(1, 0.0, 0.002), (2, 40.0, 0.0), (3, 0.0, 0.02)]
        .into_iter()
        .map(|(id, cents, noise)| AnalysedTake {
            id,
            samples: sung(seconds, cents, noise),
            rate: 16_000.0,
        })
        .collect()
}

fn run_blocks(
    engine: &mut Engine,
    handle: &mut EngineHandle,
    input: &AudioBuffer,
    out: &mut AudioBuffer,
    count: usize,
) {
    for _ in 0..count {
        engine.run_device_block(BLOCK, input.view(), out.view_mut(), StreamTime::default());
        handle.poll();
    }
}

/// One round of the probe's memory loop: a take folder swiped and comped, a short Smart
/// Comp, and a one-beat live loop armed, recorded, overdubbed, read and cleared.
fn one_round(
    engine: &mut Engine,
    handle: &mut EngineHandle,
    input: &AudioBuffer,
    out: &mut AudioBuffer,
    smart: &[AnalysedTake],
) {
    let mut folder = TakeFolder::new(0.0, 8.0);
    for id in 1..=3 {
        folder.takes.push(Take::new(TakeId(id), 0.0, 8.0, 0));
    }
    folder.comp.push(CompSegment::new(0.0, 8.0, TakeId(3)));
    assert!(folder.swipe(TakeId(1), 1.0, 2.5));
    assert!(folder.swipe(TakeId(2), 5.0, 6.0));
    assert_eq!(folder.audio_comp(120.0, |_| (0.0, 0.0)).len(), 5);
    let result = analyse(0.0, 4.0, smart, &Settings::default(), None).unwrap();
    assert!(!result.comp.is_empty());
    drop((folder, result));

    let track = TrackId(10);
    let view = handle.looper_view();
    handle
        .looper_arm(&LooperSetup {
            track,
            midi: false,
            bars: 1,
            beats_per_bar: 1,
            input: [0, 1],
            bpm: 120.0,
        })
        .unwrap();
    // The next bar line, then one beat (24000 frames) of recording.
    for _ in 0..200 {
        run_blocks(engine, handle, input, out, 1);
        if view
            .of_track(track)
            .is_some_and(|(_, s)| s.state == LooperState::Playing)
        {
            break;
        }
    }
    assert!(
        handle
            .looper_request(track, LooperRequest::Overdub)
            .unwrap()
    );
    run_blocks(engine, handle, input, out, 60);
    assert!(
        handle
            .looper_request(track, LooperRequest::EndOverdub)
            .unwrap()
    );
    run_blocks(engine, handle, input, out, 60);
    assert_eq!(view.of_track(track).unwrap().1.active_layers, 2);
    assert!(handle.looper_audio(track).is_some());
    assert!(handle.looper_request(track, LooperRequest::Clear).unwrap());
    run_blocks(engine, handle, input, out, 2);
    while handle.take_garbage().is_some() {}
}

/// 1.x: 200 rounds of folders, comps, Smart Comp and live
/// loops on a real engine allocate exactly as many heap blocks as they free.
#[test]
fn folders_comps_and_loops_do_not_leak_over_200_rounds() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &support::session(1, 0),
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    input.channel_mut(0).fill(0.25);
    input.channel_mut(1).fill(-0.25);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let smart = takes_for_smart_comp(2.0);
    // Warm up: first-use growth of the handle's own queues is not a leak.
    for _ in 0..3 {
        one_round(&mut engine, &mut handle, &input, &mut out, &smart);
    }
    let ((), counted) = check_rt_safe(|| {
        for _ in 0..200 {
            one_round(&mut engine, &mut handle, &input, &mut out, &smart);
        }
    });
    assert!(counted.allocs > 200, "{counted:?}");
    assert_eq!(counted.allocs, counted.deallocs, "{counted:?}");
}

/// 1.x: the block cost of four live loopers and eight
/// session columns, and the memory they hold. The mean stays under 5 % of the block budget
/// and at most 0.5 % of the blocks go over 10 % of it: the probe's stall check where it cannot
/// count the thread's own CPU cycles (2.0 reads no cycle counter; a wall-clock block is never
/// cheaper than its CPU time, so this is the stricter form). Wall clock, so not a gate: run
/// with
/// `cargo test --release -p hyperion-engine --test rt -- takes_live_memory --ignored --nocapture`.
#[test]
#[ignore = "perf: wall-clock block cost of 4 loopers + 8 columns"]
fn the_block_cost_of_four_loopers_and_eight_columns() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    // Twelve empty audio tracks: what costs is the take system (the probe timed its
    // block processing alone), plus the mix of its output.
    let mut desc = SessionDesc::with_master();
    for track in 10..22 {
        desc.tracks
            .push(TrackDesc::new(TrackId(track), TrackKind::Audio, "Take"));
        desc.routes
            .push(RouteDesc::audio(TrackId(track), TrackId(0)));
    }
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &desc,
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    let held_before = hyperion_testkit::timing::process_private_bytes();
    for track in 10..14 {
        handle
            .looper_arm(&LooperSetup {
                track: TrackId(track),
                midi: false,
                bars: 1,
                beats_per_bar: 4,
                input: [0, 1],
                bpm: 120.0,
            })
            .unwrap();
    }
    let source = std::sync::Arc::new(
        hyperion_engine::audition::AuditionSource::new(vec![vec![0.2; 480_000]; 2], 48_000.0)
            .unwrap(),
    );
    let slots = (0..8u64)
        .map(|i| StageSlotDesc {
            uid: i + 1,
            scene: 0,
            track: TrackId(14 + i),
            loop_beats: 4.0,
            recorded_bpm: 120.0,
            follow: FollowAction {
                a: FollowKind::Again,
                ..FollowAction::default()
            },
            launch_mode: LaunchMode::Trigger,
            quantize_beats: Some(0.0),
            material: StageMaterial::Audio {
                source: std::sync::Arc::clone(&source),
                offset_seconds: 0.0,
                material_beats: 4.0,
                gain: 1.0,
            },
        })
        .collect();
    let view = StageView::new();
    let stage = StageRt::new(
        &StageContentDesc {
            slots,
            ..StageContentDesc::default()
        },
        &view,
        48_000.0,
        BLOCK as usize,
    );
    handle.set_stage(stage).unwrap();
    handle
        .stage_request(StageRequest::LaunchScene {
            scene: 0,
            sync: hyperion_engine::stage::StageSync::Beats(0.0),
            exclusive: false,
        })
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    input.channel_mut(0).fill(0.1);
    input.channel_mut(1).fill(0.1);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut costs = Vec::with_capacity(4000);
    for _ in 0..4000 {
        let started = Instant::now();
        engine.run_device_block(BLOCK, input.view(), out.view_mut(), StreamTime::default());
        costs.push(started.elapsed().as_secs_f64() * 1e3);
        handle.poll();
        while handle.take_garbage().is_some() {}
    }
    // The loops and the stage are recorded and playing: what the take system holds now.
    let held = held_before
        .zip(hyperion_testkit::timing::process_private_bytes())
        .map(|(before, after)| after.saturating_sub(before) as f64 / 1_048_576.0);
    costs.sort_by(f64::total_cmp);
    let budget = f64::from(BLOCK) / 48.0;
    let mean = costs.iter().sum::<f64>() / costs.len() as f64;
    let at = |q: f64| costs[((costs.len() - 1) as f64 * q) as usize];
    let over = costs.iter().filter(|c| **c > budget * 0.1).count() as f64 / costs.len() as f64;
    println!(
        "block {BLOCK}: budget {budget:.3} ms, mean {mean:.4} ms ({:.2} %), p99 {:.4}, p99.9 {:.4}, worst {:.4}, over 10 %: {:.2} %",
        mean / budget * 100.0,
        at(0.99),
        at(0.999),
        costs[costs.len() - 1],
        over * 100.0
    );
    println!(
        "realtime memory held (rings + loops): {}",
        held.map_or_else(
            || "not readable here".to_owned(),
            |mb| format!("{mb:.2} MB")
        )
    );
    assert!(mean < budget * 0.05, "mean {mean} ms");
    assert!(over <= 0.005, "{over}");
}

/// Measured as the 1.x probe measures it: the process's private
/// memory before and after 200 rounds (20 warm-up rounds first) grows by less than 24 MB.
/// The gate form is [`folders_comps_and_loops_do_not_leak_over_200_rounds`] (allocations
/// counted, none kept); this reads the process's memory, which other tests running at the
/// same time move, so it is a perf test.
#[test]
#[ignore = "perf: private memory over 200 rounds of folders, comps and loops"]
fn perf_private_memory_grows_under_24_mb_over_200_rounds() {
    use hyperion_testkit::timing::{MIB, process_private_bytes};
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &support::session(1, 0),
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    input.channel_mut(0).fill(0.25);
    input.channel_mut(1).fill(-0.25);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let smart = takes_for_smart_comp(2.0);
    for _ in 0..20 {
        one_round(&mut engine, &mut handle, &input, &mut out, &smart);
    }
    let Some(before) = process_private_bytes() else {
        println!("private memory not readable on this platform: skipped");
        return;
    };
    for _ in 0..200 {
        one_round(&mut engine, &mut handle, &input, &mut out, &smart);
    }
    let after = process_private_bytes().unwrap_or(before);
    let mb = |b: u64| b as f64 / MIB;
    let growth = mb(after) - mb(before);
    println!(
        "private memory before {:.1} MB, after 200 rounds {:.1} MB, growth {growth:.2} MB",
        mb(before),
        mb(after)
    );
    assert!(
        growth < 24.0,
        "folders, comps and loops grew {growth:.2} MB"
    );
}

/// 1.x: Smart Comp analysis time of three audio takes of four
/// seconds. Wall clock, so not a gate.
#[test]
#[ignore = "perf: wall-clock Smart Comp analysis time"]
fn smart_comp_analysis_time() {
    let takes = takes_for_smart_comp(4.0);
    let started = Instant::now();
    let result = analyse(0.0, 8.0, &takes, &Settings::default(), None).unwrap();
    let ms = started.elapsed().as_secs_f64() * 1e3;
    println!(
        "Smart Comp, 3 audio takes x 4 s: {ms:.2} ms, {} phrases",
        result.phrases.len()
    );
    assert!(!result.comp.is_empty());
}
