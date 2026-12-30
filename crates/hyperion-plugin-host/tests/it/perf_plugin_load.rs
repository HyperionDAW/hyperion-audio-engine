//! Plug-in load timing with our own fixture plug-ins (as the 1.x load
//! benchmark): scan of the module, instantiation, prepare and the first `process` block,
//! for VST3 and CLAP in-process and, with the `sandbox` feature, for a sandboxed CLAP instance.
//!
//! The default test only checks that the measured path works. The timing run is opt-in (no
//! wall-clock assertion; figures go to the perf baseline next to the machine conditions):
//!
//! ```text
//! cargo test -p hyperion-plugin-host --release --features sandbox --test it --no-run
//! target\release\deps\it-<hash>.exe --ignored --nocapture --test-threads=1 perf_plugin_load::perf_
//! ```
//!
//! Only our fixtures are loaded; the figures say nothing about third-party plug-ins.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::cast_precision_loss,
    reason = "test code: timing report"
)]

use crate::rig;

use std::time::{Duration, Instant};

use hyperion_core::ProcessStatus;
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginDescriptor, PluginFormat, PluginInstance, Vst3Format,
};
use hyperion_testkit::timing::{self, Baseline, CONDITIONS_WINDOW, Conditions};
use rig::{BLOCK, RATE, Rig, fixture, prepare};

const VST3_GAIN: &str = "HyperION Test Gain";
const CLAP_GAIN: &str = "HyperION Test CLAP Gain";

/// The stages of one load.
#[derive(Debug, Clone, Copy, Default)]
struct Load {
    scan: Duration,
    instantiate: Duration,
    prepare: Duration,
    first_block: Duration,
}

/// Picks one stage of a load.
type Stage = fn(&Load) -> Duration;

fn find(list: Vec<PluginDescriptor>, name: &str) -> PluginDescriptor {
    list.into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("{name} not in the fixture module"))
}

/// Scan, instantiate, prepare and one block; the instance is released again.
fn load(
    scan: impl Fn() -> Vec<PluginDescriptor>,
    name: &str,
    instantiate: impl Fn(&PluginDescriptor, &InstantiateConfig) -> PluginInstance,
) -> Load {
    let config = InstantiateConfig::new(RATE, BLOCK);
    let start = Instant::now();
    let descriptor = find(scan(), name);
    let scanned = Instant::now();
    let mut instance = instantiate(&descriptor, &config);
    let instantiated = Instant::now();
    let layout = prepare(&mut instance);
    let prepared = Instant::now();
    let mut rig = Rig::new(&layout);
    let block = Instant::now();
    let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
    let done = Instant::now();
    assert_ne!(status, ProcessStatus::Error);
    instance.processor.release();
    Load {
        scan: scanned - start,
        instantiate: instantiated - scanned,
        prepare: prepared - instantiated,
        first_block: done - block,
    }
}

fn load_vst3() -> Load {
    let format = Vst3Format::new();
    load(
        || format.scan(&fixture("hyperion_test_vst3")).unwrap(),
        VST3_GAIN,
        |d, c| format.instantiate(d, c).unwrap(),
    )
}

fn load_clap() -> Load {
    let format = ClapFormat::new();
    load(
        || format.scan(&fixture("hyperion_test_clap")).unwrap(),
        CLAP_GAIN,
        |d, c| format.instantiate(d, c).unwrap(),
    )
}

/// As [`load_clap_sandboxed`], but every instance starts its own process (no spare worker).
#[cfg(all(windows, feature = "sandbox"))]
fn load_clap_sandboxed_own_process() -> Load {
    hyperion_plugin_host::sandbox::set_spare_worker(false);
    let load = load_clap_sandboxed();
    hyperion_plugin_host::sandbox::set_spare_worker(true);
    load
}

/// As [`load_clap_sandboxed`], but only once the process started ahead is ready (an insert some
/// time after the previous one, not a back-to-back load).
#[cfg(all(windows, feature = "sandbox"))]
fn load_clap_sandboxed_spare_ready() -> Load {
    let until = Instant::now() + Duration::from_secs(2);
    while hyperion_plugin_host::sandbox::spare_worker_ids().is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(2));
    }
    // The process exists; give it time to finish starting up, as it has between two inserts.
    std::thread::sleep(Duration::from_millis(100));
    load_clap_sandboxed()
}

#[cfg(all(windows, feature = "sandbox"))]
fn sandbox_config() -> hyperion_plugin_host::sandbox::SandboxConfig {
    let worker = crate::rig::examples::executable("sandbox_worker");
    let mut config = hyperion_plugin_host::sandbox::SandboxConfig::new(worker);
    // Generous on a loaded machine: this run measures the load, not the block deadline.
    config.deadline_fraction = 50.0;
    config
}

#[cfg(all(windows, feature = "sandbox"))]
fn load_clap_sandboxed() -> Load {
    use hyperion_plugin_host::PluginFormatKind;
    use hyperion_plugin_host::sandbox::SandboxedFormat;

    let format = SandboxedFormat::new(PluginFormatKind::Clap, sandbox_config());
    load(
        || {
            ClapFormat::new()
                .scan(&fixture("hyperion_test_clap"))
                .unwrap()
        },
        CLAP_GAIN,
        |d, c| format.instantiate(d, c).unwrap(),
    )
}

/// The measured path works for every hosting kind (no timing assertion).
#[test]
fn plugin_load_stages_run() {
    for stages in [load_vst3(), load_clap()] {
        assert!(stages.instantiate > Duration::ZERO);
    }
    #[cfg(all(windows, feature = "sandbox"))]
    assert!(load_clap_sandboxed().instantiate > Duration::ZERO);
}

fn report(baseline: &mut Baseline, name: &str, runs: usize, load: impl Fn() -> Load) {
    // The first load also pays for mapping the module; report it apart from the warm ones.
    let cold = load();
    let warm: Vec<Load> = (0..runs).map(|_| load()).collect();
    let stage = |pick: Stage| -> (Duration, Duration) {
        let times: Vec<Duration> = warm.iter().map(pick).collect();
        (
            timing::percentile(&times, 50.0).unwrap(),
            times.iter().copied().max().unwrap(),
        )
    };
    eprintln!(
        "  {name}: cold scan {:?}, instantiate {:?}, prepare {:?}, first block {:?}",
        cold.scan, cold.instantiate, cold.prepare, cold.first_block
    );
    let stages: [(&str, Stage); 4] = [
        ("scan", |l| l.scan),
        ("instantiate", |l| l.instantiate),
        ("prepare", |l| l.prepare),
        ("first_block", |l| l.first_block),
    ];
    for (label, pick) in stages {
        let (p50, max) = stage(pick);
        eprintln!("  {name}: warm {label} p50 {p50:?}, max {max:?} ({runs} loads)");
        let delta = baseline.record(
            &format!("{name}_{label}_p50_us"),
            p50.as_secs_f64() * 1e6,
            "us",
        );
        eprintln!("  {delta}");
    }
}

/// Opt-in: where the time of a sandboxed start goes when the spare process is ready, over many
/// loads, with the stages of the slowest ones. Prints only; records and asserts nothing.
#[cfg(all(windows, feature = "sandbox"))]
#[test]
#[ignore = "timing run; see the file header"]
fn perf_sandbox_start_breakdown() {
    use hyperion_plugin_host::sandbox::{StartTiming, last_start_timing};

    type Pick = fn(&StartTiming) -> Duration;
    const RUNS: usize = 60;
    let before = Conditions::sample(CONDITIONS_WINDOW);
    eprintln!("  conditions before: {before}");
    let _ = load_clap_sandboxed_spare_ready();
    let mut runs: Vec<(Duration, StartTiming)> = (0..RUNS)
        .map(|_| {
            let load = load_clap_sandboxed_spare_ready();
            (load.instantiate, last_start_timing())
        })
        .collect();
    let stages: [(&str, Pick); 4] = [
        ("process", |t| t.process),
        ("wiring", |t| t.wiring),
        ("open", |t| t.open),
        ("attach", |t| t.attach),
    ];
    for (label, pick) in stages {
        let times: Vec<Duration> = runs.iter().map(|(_, t)| pick(t)).collect();
        eprintln!(
            "  start {label}: p50 {:?}, max {:?} ({RUNS} loads)",
            timing::percentile(&times, 50.0).unwrap(),
            times.iter().copied().max().unwrap()
        );
    }
    let spares = runs.iter().filter(|(_, t)| t.from_spare).count();
    eprintln!("  from a spare: {spares} of {RUNS}");
    runs.sort_by_key(|(instantiate, _)| std::cmp::Reverse(*instantiate));
    for (instantiate, stages) in runs.iter().take(3) {
        eprintln!("  slowest: instantiate {instantiate:?} = {stages:?}");
    }
    let after = Conditions::sample(CONDITIONS_WINDOW);
    eprintln!("  conditions after: {after}");
}

/// Opt-in timing run: prints and records the figures, asserts nothing about them.
#[test]
#[ignore = "timing run; see the file header"]
fn perf_plugin_load_fixtures() {
    const RUNS: usize = 20;
    let before = Conditions::sample(CONDITIONS_WINDOW);
    eprintln!("  conditions before: {before}");
    let mut baseline = Baseline::open("hyperion-plugin-host-perf").unwrap();
    report(&mut baseline, "load_vst3", RUNS, load_vst3);
    report(&mut baseline, "load_clap", RUNS, load_clap);
    #[cfg(all(windows, feature = "sandbox"))]
    {
        report(
            &mut baseline,
            "load_clap_sandboxed_own_process",
            RUNS,
            load_clap_sandboxed_own_process,
        );
        report(
            &mut baseline,
            "load_clap_sandboxed",
            RUNS,
            load_clap_sandboxed,
        );
        report(
            &mut baseline,
            "load_clap_sandboxed_spare_ready",
            RUNS,
            load_clap_sandboxed_spare_ready,
        );
        // A project open: four processes reserved and ready, then back-to-back loads; every
        // taken process is replaced while the next plug-ins load.
        let reservation =
            hyperion_plugin_host::sandbox::reserve_spare_workers(&sandbox_config(), 4);
        let until = Instant::now() + Duration::from_secs(5);
        while hyperion_plugin_host::sandbox::spare_worker_ids().len() < 4 && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        report(
            &mut baseline,
            "load_clap_sandboxed_reserved_4",
            RUNS,
            load_clap_sandboxed,
        );
        drop(reservation);
    }
    let after = Conditions::sample(CONDITIONS_WINDOW);
    eprintln!("  conditions after: {after}");
    baseline.save().unwrap();
}

/// As in 1.x: the crash guard has no measurable cost; the hardware-fault
/// shield around one 512-frame block of work adds under 1 % of the block's real-time budget
/// (p95 over 100 runs of 200 guarded calls, against the same work unguarded), and the guarded
/// CLAP fixture block stays under 10 % of its budget.
#[test]
#[ignore = "perf: crash guard cost per process call, budget asserted (run with --release)"]
fn perf_the_crash_guard_costs_under_one_percent_of_the_block_budget() {
    use hyperion_plugin_host::shield;
    use std::hint::black_box;

    const FRAMES: usize = 512;
    const CALLS: u32 = 200;
    // One 512-frame block at 48 kHz is 10.67 ms; 1 % of it.
    let budget_ns = 0.01 * (FRAMES as f64 / RATE) * 1e9;
    let mut buffer = vec![0.25_f32; FRAMES];
    let mut work = move || {
        for s in &mut buffer {
            *s = black_box(*s * 0.999 + 0.001);
        }
        black_box(buffer[FRAMES - 1])
    };
    let mut guarded = Vec::new();
    for _ in 0..100 {
        let start = Instant::now();
        for _ in 0..CALLS {
            black_box(shield::call(&mut work).unwrap());
        }
        let guarded_run = start.elapsed();
        let start = Instant::now();
        for _ in 0..CALLS {
            black_box(work());
        }
        let raw_run = start.elapsed();
        let overhead = guarded_run.as_secs_f64() - raw_run.as_secs_f64();
        guarded.push(overhead.max(0.0) * 1e9 / f64::from(CALLS));
    }
    let p95 = timing::percentile(&guarded, 95.0).unwrap();
    eprintln!("crash guard overhead p95 {p95:.0} ns per call (budget {budget_ns:.0} ns)");
    timing::assert_percentile(&guarded, 95.0, budget_ns);

    // The guarded CLAP fixture block (the shield is inside `process`) against the full budget.
    let format = ClapFormat::new();
    let descriptor = find(
        format.scan(&fixture("hyperion_test_clap")).unwrap(),
        CLAP_GAIN,
    );
    let mut instance = format
        .instantiate(&descriptor, &InstantiateConfig::new(RATE, BLOCK))
        .unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let mut blocks = Vec::new();
    for _ in 0..100 {
        let start = Instant::now();
        let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
        blocks.push(start.elapsed().as_secs_f64() * 1e9);
        assert_ne!(status, ProcessStatus::Error);
    }
    instance.processor.release();
    let block_budget_ns = f64::from(BLOCK) / RATE * 1e9 / 10.0;
    eprintln!(
        "guarded fixture block p95 {:.0} ns (10 % of its budget {block_budget_ns:.0} ns)",
        timing::percentile(&blocks, 95.0).unwrap()
    );
    timing::assert_percentile(&blocks, 95.0, block_budget_ns);
}
