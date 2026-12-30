//! Where the time of loading one plug-in into the sandbox goes (developer tool).
//!
//! `sandbox_load_probe <plugin path> [instances]` loads the first plug-in of the module in the
//! application process, then the given number of instances (default 2) sandboxed one after the
//! other, the way a session build creates them (spare processes reserved ahead), then the same
//! number at once on separate threads. Each sandboxed start prints `StartTiming` (process,
//! wiring, open = the worker loads the module and creates the plug-in, attach) plus a state
//! round trip. Runs third-party code, so it is never part of the test suite.
//! `--name <class name>` (VST3) picks that class instead of the first one, without creating the
//! module's other classes (a shell module holds hundreds); with `--sandbox-only` it is not created in
//! this process at all. The binary is its own sandbox worker. With `HYPERION_LOAD_TIMING` set, the steps of every
//! load are printed too (the sandbox workers print theirs on standard error).
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "developer tool: prints results, fails loudly"
)]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(not(windows))]
fn main() {
    println!("sandbox_load_probe: Windows only");
}

#[cfg(windows)]
mod windows {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use hyperion_plugin_host::sandbox::{
        SANDBOX_FLAG, SandboxConfig, SandboxedFormat, last_open_steps, last_start_timing,
        reserve_spare_workers, run_sandbox,
    };
    use hyperion_plugin_host::{
        ClapFormat, InstantiateConfig, PluginController, PluginDescriptor, PluginFormat,
        PluginFormatKind, Vst3Format,
    };

    fn ms(d: Duration) -> String {
        format!("{:8.1} ms", d.as_secs_f64() * 1000.0)
    }

    /// The load steps the worker reported during the last open: `name @start` by the worker's
    /// clock, the longest gap between two step starts (worker clock), and the largest delay of a
    /// report on its way to this process (arrival minus start; the two clocks start a pipe write
    /// apart).
    fn steps_line() -> String {
        let steps = last_open_steps();
        let mut longest: Option<(&str, Duration)> = None;
        for pair in steps.windows(2) {
            let gap = pair[1].at.saturating_sub(pair[0].at);
            if longest.is_none_or(|(_, g)| gap > g) {
                longest = Some((pair[0].name.as_str(), gap));
            }
        }
        let late = steps
            .iter()
            .map(|s| s.received.saturating_sub(s.at))
            .max()
            .unwrap_or_default();
        let list = steps
            .iter()
            .map(|s| format!("{} @{:.0}", s.name, s.at.as_secs_f64() * 1000.0))
            .collect::<Vec<_>>()
            .join(", ");
        match longest {
            Some((name, gap)) => format!(
                "{list}  [longest: {name} {}] [latest report: {}]",
                ms(gap),
                ms(late)
            ),
            None => list,
        }
    }

    pub(super) fn main() -> ExitCode {
        if std::env::args_os().skip(1).any(|a| a == SANDBOX_FLAG) {
            return ExitCode::from(u8::try_from(run_sandbox()).unwrap_or(1));
        }
        let all: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        let name = all
            .iter()
            .position(|a| a == "--name")
            .and_then(|i| all.get(i + 1))
            .map(|n| n.to_string_lossy().into_owned());
        let sandbox_only = all.iter().any(|a| a == "--sandbox-only");
        let mut args = all
            .iter()
            .enumerate()
            .filter(|(i, a)| {
                *a != "--name"
                    && *a != "--sandbox-only"
                    && (*i == 0 || all.get(i - 1).is_none_or(|p| p != "--name"))
            })
            .map(|(_, a)| a.clone());
        let Some(path) = args.next().map(PathBuf::from) else {
            println!("usage: sandbox_load_probe <plugin path> [instances]");
            return ExitCode::from(2);
        };
        let count: usize = args
            .next()
            .and_then(|a| a.to_str().and_then(|s| s.parse().ok()))
            .unwrap_or(2);
        let kind = if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("clap"))
        {
            PluginFormatKind::Clap
        } else {
            PluginFormatKind::Vst3
        };
        let began = Instant::now();
        let config = InstantiateConfig {
            sample_rate: 48_000.0,
            max_block_frames: 512,
            layout: None,
            all_output_buses: false,
        };
        let descriptor: PluginDescriptor = if let Some(name) = &name {
            let format = Vst3Format::new();
            let (_, classes) = format.classes(&path).unwrap();
            let class = classes
                .iter()
                .find(|c| c.is_audio_module() && c.name.trim() == name)
                .expect("no audio class of that name");
            let id: String = class
                .cid
                .iter()
                .map(|b| format!("{:02X}", *b as u8))
                .collect();
            if sandbox_only {
                // Not created here: a plug-in that takes this process down still shows where it
                // fails in the sandbox's load steps.
                PluginDescriptor {
                    format: PluginFormatKind::Vst3,
                    id,
                    name: class.name.clone(),
                    vendor: class.vendor.clone(),
                    version: class.version.clone(),
                    category: hyperion_plugin_host::PluginCategory::Other,
                    sub_categories: Vec::new(),
                    path: path.clone(),
                    layout: hyperion_core::BusLayout::default(),
                    has_editor: false,
                    sdk_version: String::new(),
                }
            } else {
                let instance = format.instantiate_class(&path, &id, &config).unwrap();
                instance.controller.descriptor().clone()
            }
        } else {
            match kind {
                PluginFormatKind::Clap => ClapFormat::new().scan(&path),
                _ => Vst3Format::new().scan(&path),
            }
            .unwrap()
            .into_iter()
            .next()
            .expect("no plug-in in the module")
        };
        println!("scan                {}", ms(began.elapsed()));

        for i in 0..if sandbox_only { 0 } else { count } {
            let began = Instant::now();
            let mut instance = match kind {
                PluginFormatKind::Clap => ClapFormat::new().instantiate(&descriptor, &config),
                _ => Vst3Format::new().instantiate(&descriptor, &config),
            }
            .unwrap();
            let created = began.elapsed();
            let began = Instant::now();
            let state = instance.controller.save_state().unwrap();
            instance.controller.load_state(&state).unwrap();
            println!(
                "in-process #{i}       create {}  state round trip {}",
                ms(created),
                ms(began.elapsed())
            );
            if hyperion_plugin_host::load_timing::enabled() {
                println!(
                    "in-process #{i} steps: {}",
                    hyperion_plugin_host::load_timing::format(
                        &hyperion_plugin_host::load_timing::take()
                    )
                );
            }
        }

        let worker = std::env::current_exe().unwrap();
        let sandbox = SandboxConfig::new(&worker);
        let format = SandboxedFormat::new(kind, sandbox.clone());
        let mut kept = Vec::new();
        {
            let began = Instant::now();
            let reservation = reserve_spare_workers(&sandbox, count);
            println!("reserve {count} spares    {}", ms(began.elapsed()));
            let serial = Instant::now();
            for i in 0..count {
                let began = Instant::now();
                let (processor, mut controller) =
                    match format.instantiate_sandboxed(&descriptor, &config) {
                        Ok(instance) => instance,
                        Err(e) => {
                            println!(
                                "sandboxed #{i}        FAILED after {}: {e}
  steps: {}",
                                ms(began.elapsed()),
                                steps_line()
                            );
                            continue;
                        }
                    };
                let created = began.elapsed();
                let t = last_start_timing();
                let began = Instant::now();
                let state = controller.save_state().unwrap();
                controller.load_state(&state).unwrap();
                println!(
                    "sandboxed #{i}        create {}  (spare {}, process {}, wiring {}, open {}, attach {})  state round trip {}",
                    ms(created),
                    t.from_spare,
                    ms(t.process),
                    ms(t.wiring),
                    ms(t.open),
                    ms(t.attach),
                    ms(began.elapsed())
                );
                println!("  steps: {}", steps_line());
                kept.push((processor, controller));
            }
            println!("sandboxed serial total {}", ms(serial.elapsed()));
            drop(reservation);
        }
        drop(kept);

        let reservation = reserve_spare_workers(&sandbox, count);
        std::thread::sleep(Duration::from_secs(2));
        let parallel = Instant::now();
        let threads: Vec<_> = (0..count)
            .map(|i| {
                let format = format.clone();
                let descriptor = descriptor.clone();
                let config = config.clone();
                std::thread::spawn(move || {
                    let began = Instant::now();
                    let instance = match format.instantiate_sandboxed(&descriptor, &config) {
                        Ok(instance) => instance,
                        Err(e) => {
                            println!(
                                "parallel #{i}         FAILED after {}: {e}
  steps: {}",
                                ms(began.elapsed()),
                                steps_line()
                            );
                            return;
                        }
                    };
                    let created = began.elapsed();
                    let t = last_start_timing();
                    println!(
                        "parallel #{i}         create {}  (spare {}, process {}, open {})
  steps: {}",
                        ms(created),
                        t.from_spare,
                        ms(t.process),
                        ms(t.open),
                        steps_line()
                    );
                    drop(instance);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        println!(
            "sandboxed parallel total {} (spares ready before)",
            ms(parallel.elapsed())
        );
        drop(reservation);
        hyperion_plugin_host::hosting::shutdown_background_threads();
        ExitCode::SUCCESS
    }
}
