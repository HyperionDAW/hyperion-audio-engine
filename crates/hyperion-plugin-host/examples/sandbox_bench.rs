//! Measurements of the out-of-process hosting, with our own CLAP gain fixture only:
//!
//! 1. Round trip per block at 32/64/128/256 frames (p50/p99/max), sandboxed against in-process.
//! 2. CPU cost with 1, 8 and 32 sandboxed instances at 128 frames (application + sandbox
//!    processes), against the same instances in-process.
//! 3. Deadline misses with 8 instances at 64 frames while every core is busy.
//!
//! Blocks are paced at the real period on an MMCSS-promoted thread. Run with
//! `cargo run -p hyperion-plugin-host --features sandbox --release --example sandbox_bench`
//! after building the fixtures (`--example hyperion_test_clap --example sandbox_worker`);
//! `--quick` shortens every run.
//!
//! `--plugin <path to a .vst3 bundle or .clap file>` measures an installed plug-in instead
//! (its first class, or the first whose name contains `--name <text>`): round trips at 128
//! and 256 frames and the CPU cost of 1 and 4 instances at 128 frames, with a held chord so
//! an instrument plays. Third-party plug-ins: load and process only, no editor, no state.
//!
//! Transport diagnostics:
//! * `--sizes 32,64,128,256` sets the round-trip block sizes.
//! * `--one-block` runs the sandboxed nodes in `SandboxLatency::OneBlock` mode.
//! * `--layouts` prints the scanned and the instance bus layout of every node (nodes are
//!   prepared with the instance layout).
//! * `--keep-awake` runs one idle-priority spinning thread per core during the round trips so
//!   no core enters a deep idle state (a diagnostic only; the CPU table is skipped).
//! * Built with `--features sandbox-timing`, the round-trip table is followed by the stage
//!   split of every sandboxed block (copy in, wake into the sandbox, decode, plug-in, wake back,
//!   copy out).
//! * Built with `--features sandbox-m2`, `HYP_SANDBOX_M2_PREWAKE=<lead µs>` (inherited by the
//!   sandbox workers) turns on the bench-only sandbox-side pre-wake. The adaptive spin on the
//!   application side is the default.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "developer benchmark: prints results, fails loudly, small numbers"
)]

#[cfg(windows)]
fn main() {
    windows::main();
}

#[cfg(not(windows))]
fn main() {
    println!("sandbox_bench: Windows only");
}

#[cfg(windows)]
mod windows {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use hyperion_core::{
        AudioBuffer, BusLayout, Event, EventBody, EventBuffer, PrepareInfo, ProcessContext,
        ProcessMode, Processor, TransportInfo,
    };
    use hyperion_plugin_host::sandbox::{SandboxConfig, SandboxController, SandboxedFormat};
    use hyperion_plugin_host::{
        ClapFormat, InstantiateConfig, PluginController, PluginDescriptor, PluginFormat,
        PluginFormatKind, Vst3Format,
    };
    use hyperion_rt::clock::HostTime;
    use hyperion_rt::thread::{PromoteOptions, spawn_rt};

    const RATE: f64 = 48_000.0;

    fn examples_dir() -> PathBuf {
        std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    /// The plug-in under test: `--plugin` / `--name`, else the CLAP gain fixture.
    struct Subject {
        descriptor: PluginDescriptor,
        kind: PluginFormatKind,
    }

    fn subject() -> Subject {
        let args: Vec<String> = std::env::args().collect();
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1).cloned())
        };
        let Some(path) = value("--plugin").map(PathBuf::from) else {
            return Subject {
                descriptor: gain(),
                kind: PluginFormatKind::Clap,
            };
        };
        let vst3 = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("vst3"));
        let found = if vst3 {
            Vst3Format::new().scan(&path).unwrap()
        } else {
            ClapFormat::new().scan(&path).unwrap()
        };
        let name = value("--name").unwrap_or_default().to_lowercase();
        let descriptor = found
            .into_iter()
            .find(|d| d.name.to_lowercase().contains(&name))
            .expect("no matching plug-in class");
        Subject {
            descriptor,
            kind: if vst3 {
                PluginFormatKind::Vst3
            } else {
                PluginFormatKind::Clap
            },
        }
    }

    fn gain() -> PluginDescriptor {
        let module = examples_dir().join(format!(
            "{}hyperion_test_clap{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        ));
        ClapFormat::new()
            .scan(&module)
            .unwrap()
            .into_iter()
            .find(|d| d.id == "com.hyperiondaw.test.gain")
            .unwrap()
    }

    fn sandbox_config() -> SandboxConfig {
        let mut config = SandboxConfig::new(
            examples_dir().join(format!("sandbox_worker{}", std::env::consts::EXE_SUFFIX)),
        );
        if std::env::args().any(|a| a == "--one-block") {
            config.latency = hyperion_plugin_host::sandbox::SandboxLatency::OneBlock;
        }
        config
    }

    /// Idle-priority spinning threads, one per core, while this lives (`--keep-awake`).
    struct KeepAwake {
        stop: Arc<AtomicBool>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }

    impl KeepAwake {
        fn start() -> Self {
            let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
            let stop = Arc::new(AtomicBool::new(false));
            let threads = (0..cores)
                .map(|_| {
                    let stop = Arc::clone(&stop);
                    std::thread::spawn(move || {
                        #[cfg(windows)]
                        // SAFETY: lowers the priority of the calling thread only.
                        unsafe {
                            use windows_sys::Win32::System::Threading::{
                                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_IDLE,
                            };
                            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_IDLE);
                        }
                        while !stop.load(Ordering::Relaxed) {
                            core::hint::spin_loop();
                        }
                    })
                })
                .collect();
            Self { stop, threads }
        }
    }

    impl Drop for KeepAwake {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for t in self.threads.drain(..) {
                let _ = t.join();
            }
        }
    }

    /// Stage split of the sandboxed blocks recorded since the last call (`sandbox-timing`).
    #[cfg(feature = "sandbox-timing")]
    fn print_stages(frames: u32, blocks: &[hyperion_plugin_host::sandbox::timing::BlockStages]) {
        use hyperion_plugin_host::sandbox::timing::BlockStages;
        if blocks.is_empty() {
            return;
        }
        let column = |f: fn(&BlockStages) -> u64| {
            let mut values: Vec<u64> = blocks.iter().map(f).collect();
            let (p50, p99, max) = percentiles(&mut values);
            format!("{p50:.1} / {p99:.1} / {max:.1}")
        };
        println!(
            "| {frames} | {} | {} | {} | {} | {} | {} | {} |",
            blocks.len(),
            column(BlockStages::copy_in),
            column(BlockStages::wake_in),
            column(BlockStages::decode),
            column(BlockStages::plugin),
            column(BlockStages::wake_back),
            column(BlockStages::copy_out),
        );
    }

    /// One instance under test.
    struct Node {
        processor: Box<dyn Processor>,
        sandbox: Option<SandboxController>,
        _controller: Option<Box<dyn PluginController>>,
    }

    fn nodes(
        subject: &Subject,
        count: usize,
        sandboxed: bool,
        frames: u32,
    ) -> (Vec<Node>, BusLayout) {
        let descriptor = &subject.descriptor;
        let config = InstantiateConfig {
            sample_rate: RATE,
            max_block_frames: frames,
            layout: None,
            all_output_buses: false,
        };
        // The instance's own bus layout, as the sandbox worker prepares with: a VST3 scan read from
        // `moduleinfo.json` can leave the layout empty, and preparing with it would measure a plug-in
        // with no audio buses.
        let mut layout = descriptor.layout.clone();
        let mut list = Vec::with_capacity(count);
        for _ in 0..count {
            let mut node = if sandboxed {
                let (processor, controller) = SandboxedFormat::new(subject.kind, sandbox_config())
                    .instantiate_sandboxed(descriptor, &config)
                    .unwrap();
                layout = controller.descriptor().layout.clone();
                Node {
                    processor: Box::new(processor),
                    sandbox: Some(controller),
                    _controller: None,
                }
            } else {
                let instance = match subject.kind {
                    PluginFormatKind::Vst3 => Vst3Format::new().instantiate(descriptor, &config),
                    _ => ClapFormat::new().instantiate(descriptor, &config),
                }
                .unwrap();
                layout = instance.controller.descriptor().layout.clone();
                Node {
                    processor: instance.processor,
                    sandbox: None,
                    _controller: Some(instance.controller),
                }
            };
            if std::env::args().any(|a| a == "--layouts") {
                println!(
                    "layout scanned: {:?}
layout instance: {:?}",
                    descriptor.layout, layout
                );
            }
            node.processor
                .prepare(&PrepareInfo {
                    sample_rate: RATE,
                    max_block_frames: frames,
                    mode: ProcessMode::Realtime,
                    layout: layout.clone(),
                })
                .unwrap();
            list.push(node);
        }
        (list, layout)
    }

    /// Per-call durations (ns) of every node, and the blocks that missed their deadline.
    struct Run {
        calls: Vec<u64>,
        wall: Duration,
    }

    /// Runs `blocks` paced blocks of every processor on an RT thread; returns them with the timings.
    fn run(
        processors: Vec<Box<dyn Processor>>,
        layout: &BusLayout,
        frames: u32,
        blocks: usize,
    ) -> (Vec<Box<dyn Processor>>, Run) {
        let layout = layout.clone();
        spawn_rt("sandbox bench", PromoteOptions::default(), move |_| {
            let mut processors = processors;
            let mut main = AudioBuffer::new(layout.main_channels(), frames as usize);
            let mut events_out = EventBuffer::with_capacity(256);
            // A chord held from the first block, so an instrument has voices to render.
            let chord: Vec<Event> = [48u8, 55, 60, 64]
                .iter()
                .map(|&key| {
                    Event::new(
                        0,
                        EventBody::NoteOn {
                            channel: 0,
                            key,
                            velocity: 0.8,
                            note_id: -1,
                            tuning: 0.0,
                        },
                    )
                })
                .collect();
            let transport = TransportInfo {
                sample_rate: RATE,
                ..TransportInfo::default()
            };
            let mut calls = Vec::with_capacity(blocks * processors.len());
            let period = (f64::from(frames) / RATE * 1e9) as u64;
            let start = Instant::now();
            let mut next = HostTime::now().as_nanos() + period;
            for b in 0..blocks {
                for p in &mut processors {
                    for c in 0..main.num_channels() {
                        for (i, s) in main.channel_mut(c).iter_mut().enumerate() {
                            *s = ((b * frames as usize + i) as f32 * 0.01).sin();
                        }
                    }
                    events_out.clear();
                    let mut ctx = ProcessContext {
                        frames,
                        main: main.view_mut(),
                        aux_inputs: &[],
                        aux_outputs: &mut [],
                        events_in: if b == 0 { &chord } else { &[] },
                        events_out: &mut events_out,
                        sysex_in: &[],
                        transport: &transport,
                    };
                    let t0 = HostTime::now().as_nanos();
                    p.process(&mut ctx);
                    calls.push(HostTime::now().as_nanos() - t0);
                }
                // Wait for the next period: sleep while far, spin when close.
                loop {
                    let now = HostTime::now().as_nanos();
                    if now >= next {
                        break;
                    }
                    if next - now > 1_500_000 {
                        std::thread::sleep(Duration::from_nanos(next - now - 1_000_000));
                    } else {
                        core::hint::spin_loop();
                    }
                }
                next += period;
            }
            let wall = start.elapsed();
            (processors, Run { calls, wall })
        })
        .unwrap()
        .join()
        .unwrap()
    }

    fn percentiles(values: &mut [u64]) -> (f64, f64, f64) {
        values.sort_unstable();
        let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize] as f64 / 1000.0;
        (at(0.5), at(0.99), values[values.len() - 1] as f64 / 1000.0)
    }

    fn own_cpu() -> Duration {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut a, mut b, mut k, mut u) = (zero, zero, zero, zero);
        // SAFETY: pseudo handle of this process and valid out-pointers.
        unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &raw mut a,
                &raw mut b,
                &raw mut k,
                &raw mut u,
            )
        };
        let t = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        Duration::from_nanos((t(k) + t(u)) * 100)
    }

    fn sandbox_cpu(nodes: &[Node]) -> Duration {
        nodes
            .iter()
            .filter_map(|n| n.sandbox.as_ref().and_then(SandboxController::cpu_time))
            .sum()
    }

    fn take(nodes: &mut [Node]) -> Vec<Box<dyn Processor>> {
        nodes
            .iter_mut()
            .map(|n| {
                std::mem::replace(
                    &mut n.processor,
                    Box::new(hyperion_core_null::Null) as Box<dyn Processor>,
                )
            })
            .collect()
    }

    fn give(nodes: &mut [Node], processors: Vec<Box<dyn Processor>>) {
        for (n, p) in nodes.iter_mut().zip(processors) {
            n.processor = p;
        }
    }

    fn misses(nodes: &[Node]) -> u64 {
        nodes
            .iter()
            .filter_map(|n| n.sandbox.as_ref().map(SandboxController::misses))
            .sum()
    }

    fn release(mut nodes: Vec<Node>) {
        for n in &mut nodes {
            n.processor.release();
        }
    }

    /// Placeholder processor while the real ones run on the bench thread.
    mod hyperion_core_null {
        use hyperion_core::{
            PrepareInfo, ProcessContext, ProcessStatus, Processor, ProcessorError,
        };

        pub struct Null;

        impl Processor for Null {
            fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
                Ok(())
            }

            fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
                ProcessStatus::Sleep
            }
        }
    }

    fn round_trips(subject: &Subject, sizes: &[u32], blocks: usize) {
        #[cfg(feature = "sandbox-timing")]
        let mut stage_rows = Vec::new();
        println!("## Round trip per block (1 instance, µs)\n");
        println!("| frames | in-process p50 / p99 / max | sandboxed p50 / p99 / max | misses |");
        println!("| --- | --- | --- | --- |");
        for &frames in sizes {
            let mut cells = Vec::new();
            let mut missed = 0;
            for sandboxed in [false, true] {
                let (mut list, layout) = nodes(subject, 1, sandboxed, frames);
                let processors = take(&mut list);
                #[cfg(feature = "sandbox-timing")]
                let _ = hyperion_plugin_host::sandbox::timing::take_stages();
                let (processors, mut result) = run(processors, &layout, frames, blocks);
                #[cfg(feature = "sandbox-timing")]
                if sandboxed {
                    stage_rows.push((frames, hyperion_plugin_host::sandbox::timing::take_stages()));
                }
                give(&mut list, processors);
                let (p50, p99, max) = percentiles(&mut result.calls);
                cells.push(format!("{p50:.1} / {p99:.1} / {max:.1}"));
                missed += misses(&list);
                release(list);
            }
            println!("| {frames} | {} | {} | {missed} |", cells[0], cells[1]);
        }
        println!();
        #[cfg(feature = "sandbox-timing")]
        {
            println!("## Sandboxed block stages (µs, p50 / p99 / max)\n");
            println!(
                "| frames | blocks | copy in | wake into sandbox | decode | plug-in | wake back | copy out |"
            );
            println!("| --- | --- | --- | --- | --- | --- | --- | --- |");
            for (frames, blocks) in stage_rows {
                print_stages(frames, &blocks);
            }
            println!();
        }
    }

    fn cpu_cost(subject: &Subject, counts: &[usize], blocks: usize) {
        let frames = 128;
        println!("## CPU cost at {frames} frames (% of one core)\n");
        println!("| instances | in-process | sandboxed: application + sandboxes | misses |");
        println!("| --- | --- | --- | --- |");
        for &count in counts {
            let mut cells = Vec::new();
            let mut missed = 0;
            for sandboxed in [false, true] {
                let (mut list, layout) = nodes(subject, count, sandboxed, frames);
                let processors = take(&mut list);
                let (own0, box0) = (own_cpu(), sandbox_cpu(&list));
                let (processors, result) = run(processors, &layout, frames, blocks);
                let (own1, box1) = (own_cpu(), sandbox_cpu(&list));
                give(&mut list, processors);
                let wall = result.wall.as_secs_f64();
                let own = (own1 - own0).as_secs_f64() / wall * 100.0;
                let boxes = (box1 - box0).as_secs_f64() / wall * 100.0;
                cells.push(if sandboxed {
                    format!("{own:.1} + {boxes:.1} = {:.1}", own + boxes)
                } else {
                    format!("{own:.1}")
                });
                missed += misses(&list);
                release(list);
            }
            println!("| {count} | {} | {} | {missed} |", cells[0], cells[1]);
        }
        println!();
    }

    fn under_load(subject: &Subject, blocks: usize) {
        let (frames, count) = (64u32, 8usize);
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        println!(
            "## Deadline misses under load ({count} instances, {frames} frames, {cores} busy threads)\n"
        );
        let stop = Arc::new(AtomicBool::new(false));
        let load: Vec<_> = (0..cores)
            .map(|i| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut x = i as f64 + 1.0;
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..10_000 {
                            x = (x * 1.000_001).sin() + 1.5;
                        }
                    }
                    x
                })
            })
            .collect();
        let (mut list, layout) = nodes(subject, count, true, frames);
        let processors = take(&mut list);
        let (processors, mut result) = run(processors, &layout, frames, blocks);
        give(&mut list, processors);
        stop.store(true, Ordering::Relaxed);
        for t in load {
            let _ = t.join();
        }
        let (p50, p99, max) = percentiles(&mut result.calls);
        println!(
            "{} blocks × {count} nodes: misses {}, round trip p50 {p50:.1} µs, p99 {p99:.1} µs, max {max:.1} µs\n",
            blocks,
            misses(&list)
        );
        release(list);
    }

    pub(super) fn main() {
        let quick = std::env::args().any(|a| a == "--quick");
        let blocks = if quick { 500 } else { 3000 };
        println!("# Sandbox measurements ({blocks} paced blocks per run)\n");
        let subject = subject();
        println!("plug-in: {}", subject.descriptor.name);
        let args: Vec<String> = std::env::args().collect();
        let sizes: Option<Vec<u32>> = args
            .iter()
            .position(|a| a == "--sizes")
            .and_then(|i| args.get(i + 1))
            .map(|list| {
                list.split(',')
                    .filter_map(|s| s.trim().parse().ok())
                    .collect()
            });
        let keep_awake = args.iter().any(|a| a == "--keep-awake");
        let one_block = args.iter().any(|a| a == "--one-block");
        println!(
            "sandbox latency: {}; keep-awake spinners: {keep_awake}\n",
            if one_block {
                "one block"
            } else {
                "synchronous"
            }
        );
        if cfg!(feature = "sandbox-m2") {
            let var = |name: &str| std::env::var(name).unwrap_or_else(|_| "off".to_owned());
            println!(
                "Transport prototype: pre-wake lead {} µs
",
                var("HYP_SANDBOX_M2_PREWAKE")
            );
        }
        if args.iter().any(|a| a == "--plugin") || sizes.is_some() || keep_awake {
            let sizes = sizes.unwrap_or_else(|| vec![128, 256]);
            if keep_awake {
                let _spinners = KeepAwake::start();
                round_trips(&subject, &sizes, blocks);
                return;
            }
            round_trips(&subject, &sizes, blocks);
            cpu_cost(&subject, &[1, 4], if quick { 400 } else { 2000 });
            return;
        }
        round_trips(&subject, &[32, 64, 128, 256], blocks);
        cpu_cost(&subject, &[1, 8, 32], if quick { 400 } else { 2000 });
        under_load(&subject, blocks);
    }
}
