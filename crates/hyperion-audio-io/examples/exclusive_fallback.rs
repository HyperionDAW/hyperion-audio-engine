//! Real-device trial of the adaptive exclusive-mode fallback: a `DeviceManager`
//! opens the default output in "Windows Audio (Exclusive Mode)" with a small buffer, plays
//! silence for at most 5 s and prints every notice, log line and stream start, so a device whose
//! clock stalls at that buffer shows the reopen steps. The device is closed at the end; the
//! system default device, its volume and its shared-mode format are not touched.
//!
//! Opens real hardware: run it on purpose only. It refuses to run
//! without `--yes`.
//!
//! ```text
//! cargo run -p hyperion-audio-io --example exclusive_fallback -- --yes [buffer=441] [seconds=5 (max 5)]
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

#[cfg(windows)]
fn main() {
    imp::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("exclusive_fallback: Windows only");
}

#[cfg(windows)]
mod imp {
    use std::time::{Duration, Instant};

    use hyperion_audio_io::manager::platform_device_types;
    use hyperion_audio_io::{
        AudioIo, CallbackFn, DeviceConfig, DeviceManager, ManagerEvent, WasapiMode,
    };

    const MAX_SECONDS: u64 = 5;
    /// Faster than `WATCH_INTERVAL` so the steps show up promptly.
    const TICK: Duration = Duration::from_millis(100);

    pub(super) fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if !args.iter().any(|a| a == "--yes") {
            eprintln!("exclusive_fallback opens a real audio device; pass --yes to allow it");
            std::process::exit(2);
        }
        let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
        let buffer: u32 = positional
            .first()
            .and_then(|s| s.parse().ok())
            .unwrap_or(441);
        let seconds: u64 = positional
            .get(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(MAX_SECONDS)
            .min(MAX_SECONDS);

        let exclusive = WasapiMode::Exclusive.type_name();
        let types = platform_device_types();
        let Some(ty) = types.iter().find(|t| t.name() == exclusive) else {
            eprintln!("no {exclusive} device type on this machine");
            std::process::exit(2);
        };
        let Some(device) = ty.devices().into_iter().find(|d| d.is_default_output) else {
            eprintln!("no default output device");
            std::process::exit(2);
        };
        let shared_rate_before = device.default_sample_rate;
        println!(
            "device: {} (default rate {shared_rate_before} Hz, buffers {:?})",
            device.name, device.buffer_sizes
        );

        let silence = CallbackFn(|io: &mut AudioIo<'_>| io.output.clear());
        let mut manager = DeviceManager::new(types, Box::new(silence));
        let start = Instant::now();
        manager.set_event_handler(Box::new(move |event| {
            let t = start.elapsed().as_secs_f64();
            match event {
                ManagerEvent::Notice(notice) => println!("{t:6.2} s notice: {notice:?}"),
                ManagerEvent::Log(line) => println!("{t:6.2} s log: {line}"),
                ManagerEvent::DeviceStarting(info) => println!(
                    "{t:6.2} s starting: {} frames @ {} Hz",
                    info.buffer_frames, info.sample_rate
                ),
                ManagerEvent::DeviceStopped => println!("{t:6.2} s stopped"),
                other => println!("{t:6.2} s event: {other:?}"),
            }
        }));

        let setup = DeviceConfig {
            device_type: exclusive.to_owned(),
            output_device: device.name.clone(),
            buffer_size: buffer,
            ..DeviceConfig::default()
        };
        if let Err(err) = manager.set_setup(&setup) {
            eprintln!("cannot open the device: {err}");
            std::process::exit(1);
        }
        let deadline = start + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            std::thread::sleep(TICK);
            manager.tick();
        }
        let final_type = manager.current_type_name().unwrap_or("-").to_owned();
        let final_buffer = manager.stream_info().map_or(0, |i| i.buffer_frames);
        let stalls = manager.clock_stalls_seen();
        let saved = manager.explicit_setup().map(|s| s.buffer_size);
        manager.close();
        drop(manager);

        let rate_after = platform_device_types()
            .into_iter()
            .find(|t| t.name() == exclusive)
            .and_then(|t| t.devices().into_iter().find(|d| d.id == device.id))
            .map(|d| d.default_sample_rate);
        println!(
            "result: requested {buffer}, ended at {final_buffer} frames on {final_type}, \
             clock stalls {stalls}, saved buffer {saved:?}"
        );
        println!(
            "shared-mode rate before {shared_rate_before} Hz, after {rate_after:?} \
             (device released)"
        );
    }
}
