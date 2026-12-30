//! Real-device trial of device events while playing, driven through the
//! `DeviceManager` the way the Audio Settings window drives it. A silent engine runs while the
//! manager moves between the default device's shared and exclusive
//! modes, sample rates (when the exclusive mode offers another one) and buffer sizes and does
//! "Reset Device". Each step reports the interruption (the longest gap between two
//! engine callbacks, on the host clock), the format and the xruns. Each run stays under 5 s.
//!
//! Silence only, so nothing is heard. The default device, its volume and its shared-mode format
//! are not changed.
//! Opens real hardware. It refuses to run without `--yes`.
//!
//! ```text
//! cargo run -p hyperion-audio-io --example manager_events -- --yes
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

#[cfg(windows)]
fn main() {
    imp::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("manager_events: Windows only");
}

#[cfg(windows)]
mod imp {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use hyperion_audio_io::manager::platform_device_types;
    use hyperion_audio_io::{
        AudioIo, CallbackFn, DeviceConfig, DeviceManager, ManagerEvent, WasapiMode,
    };

    const BUDGET: Duration = Duration::from_millis(4_500);
    const PLAY: Duration = Duration::from_millis(300);

    #[derive(Default)]
    struct Probe {
        calls: AtomicU64,
        last_ns: AtomicU64,
        max_gap_ns: AtomicU64,
    }

    pub(super) fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if !args.iter().any(|a| a == "--yes") {
            eprintln!("manager_events opens a real audio device; pass --yes to allow it");
            std::process::exit(2);
        }

        let types = platform_device_types();
        let shared = WasapiMode::Shared.type_name();
        let exclusive = WasapiMode::Exclusive.type_name();
        let Some(device) = types
            .iter()
            .find(|t| t.name() == shared)
            .and_then(|t| t.devices().into_iter().find(|d| d.is_default_output))
        else {
            eprintln!("no default output device");
            std::process::exit(2);
        };
        let shared_rate = device.default_sample_rate;
        let other_rate = if shared_rate == 48_000 {
            44_100
        } else {
            48_000
        };
        println!("device: {} (shared rate {shared_rate} Hz)", device.name);

        let probe = Arc::new(Probe::default());
        let engine = {
            let probe = Arc::clone(&probe);
            CallbackFn(move |io: &mut AudioIo<'_>| {
                io.output.clear();
                let now = io.time.host_time_ns;
                let last = probe.last_ns.swap(now, Ordering::Relaxed);
                if last != 0 {
                    probe
                        .max_gap_ns
                        .fetch_max(now.saturating_sub(last), Ordering::Relaxed);
                }
                probe.calls.fetch_add(1, Ordering::Relaxed);
            })
        };
        let mut manager = DeviceManager::new(types, Box::new(engine));
        manager.set_event_handler(Box::new(|event| match event {
            ManagerEvent::Notice(notice) => println!("    notice: {notice:?}"),
            ManagerEvent::Log(line) if !line.starts_with("[AUDIO] Started") => {
                println!("    log: {line}");
            }
            _ => {}
        }));

        let output = |ty: &str, rate: u32, buffer: u32| DeviceConfig {
            device_type: ty.to_owned(),
            output_device: device.name.clone(),
            sample_rate: f64::from(rate),
            buffer_size: buffer,
            ..DeviceConfig::default()
        };
        let mut steps: Vec<(String, Step)> = vec![(
            "shared, default".into(),
            Step::Setup(Box::new(output(shared, 0, 0))),
        )];
        // Exclusive mode opens only the rates the device accepts in that mode; some
        // interfaces offer just their current clock rate.
        let exclusive_rates = platform_device_types()
            .into_iter()
            .find(|t| t.name() == exclusive)
            .and_then(|t| t.devices().into_iter().find(|d| d.id == device.id))
            .map(|d| d.sample_rates)
            .unwrap_or_default();
        println!("exclusive-mode rates {exclusive_rates:?}");
        steps.push((
            "exclusive 1024".into(),
            Step::Setup(Box::new(output(exclusive, shared_rate, 1024))),
        ));
        if exclusive_rates.contains(&other_rate) {
            steps.push((
                format!("exclusive {other_rate} Hz"),
                Step::Setup(Box::new(output(exclusive, other_rate, 1024))),
            ));
        } else {
            println!("exclusive {other_rate} Hz: not offered by the device, skipped");
        }
        steps.push((
            "exclusive 2048".into(),
            Step::Setup(Box::new(output(exclusive, 0, 2048))),
        ));
        steps.push(("Reset Device".into(), Step::Restart));
        steps.push((
            "shared, default".into(),
            Step::Setup(Box::new(output(shared, 0, 0))),
        ));

        let start = Instant::now();
        println!(
            "{:<22} {:>9} {:>7} {:>8} {:>9} {:>6}",
            "step", "rate", "buffer", "switch", "gap", "xruns"
        );
        for (name, step) in &steps {
            if start.elapsed() + PLAY > BUDGET {
                println!("{name:<22} skipped: the 5 s budget is spent");
                continue;
            }
            probe.max_gap_ns.store(0, Ordering::Relaxed);
            let calls = probe.calls.load(Ordering::Relaxed);
            let xruns = manager.telemetry().xruns();
            let t0 = Instant::now();
            let result = match step {
                Step::Setup(setup) => manager.set_setup(setup).map_err(|e| e.to_string()),
                Step::Restart => {
                    if manager.restart() {
                        Ok(())
                    } else {
                        Err("restart failed".into())
                    }
                }
            };
            let switch = t0.elapsed();
            let deadline = Instant::now() + PLAY;
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                manager.tick();
            }
            if let Err(err) = result {
                println!("{name:<22} failed: {err}");
                continue;
            }
            let (rate, buffer) = manager
                .stream_info()
                .map_or((0, 0), |i| (i.sample_rate, i.buffer_frames));
            let ran = probe.calls.load(Ordering::Relaxed) > calls;
            println!(
                "{name:<22} {rate:>9} {buffer:>7} {:>6.1}ms {:>7.1}ms {:>6}{}",
                switch.as_secs_f64() * 1e3,
                probe.max_gap_ns.load(Ordering::Relaxed) as f64 / 1e6,
                manager.telemetry().xruns().saturating_sub(xruns),
                if ran { "" } else { "  (no callbacks!)" }
            );
        }
        manager.close();
        drop(manager);
        println!(
            "total {:.2} s; device released",
            start.elapsed().as_secs_f64()
        );
        let rate_after = platform_device_types()
            .into_iter()
            .find(|t| t.name() == shared)
            .and_then(|t| t.devices().into_iter().find(|d| d.id == device.id))
            .map(|d| d.default_sample_rate);
        println!("shared-mode rate before {shared_rate} Hz, after {rate_after:?}");
    }

    enum Step {
        Setup(Box<DeviceConfig>),
        Restart,
    }
}
