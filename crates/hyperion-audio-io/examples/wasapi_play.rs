//! Real-device WASAPI trial: opens the default output (and with `--duplex` the default input),
//! plays a 440 Hz sine at -40 dBFS (or silence with `--silent`) with 50 ms fades for at most
//! 5 s and prints the real period size, reported latencies, negotiated formats, xruns and stream
//! events. The input is only metered (peak level), never stored.
//!
//! Opens real hardware: run it on purpose only, headphones off or
//! volume low. It refuses to run without `--yes`.
//!
//! ```text
//! cargo run -p hyperion-audio-io --example wasapi_play -- --yes [shared|exclusive|lowlatency]
//!     [seconds=5 (max 5)] [frames=0 (0 = device default)] [rate=0 (0 = device default)]
//!     [--silent] [--duplex]
//! ```
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::expect_used,
    clippy::unwrap_used
)]

#[cfg(windows)]
fn main() {
    imp::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("wasapi_play: Windows only");
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use hyperion_audio_io::{
        AudioBackend, AudioIo, AudioStream, CallbackFn, StreamConfig, WasapiBackend, WasapiMode,
    };

    /// -40 dBFS.
    const AMPLITUDE: f32 = 0.01;
    const MAX_SECONDS: u64 = 5;
    /// Fade-in and fade-out length.
    const FADE: Duration = Duration::from_millis(50);

    pub(super) fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if !args.iter().any(|a| a == "--yes") {
            eprintln!("wasapi_play opens a real audio device; pass --yes to allow it");
            std::process::exit(2);
        }
        let silent = args.iter().any(|a| a == "--silent");
        let duplex = args.iter().any(|a| a == "--duplex");
        let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
        let mode = match positional.first().map(|s| s.as_str()) {
            Some("exclusive") => WasapiMode::Exclusive,
            Some("lowlatency") => WasapiMode::LowLatency,
            _ => WasapiMode::Shared,
        };
        let number = |i: usize, default: u64| {
            positional
                .get(i)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(default)
        };
        let seconds = number(1, 5).min(MAX_SECONDS);
        let frames = u32::try_from(number(2, 0)).unwrap_or(0);
        let rate = u32::try_from(number(3, 0)).unwrap_or(0);

        let backend = WasapiBackend::new(mode).expect("WASAPI backend");
        let devices = backend.devices().expect("device list");
        let output = devices
            .iter()
            .find(|d| d.is_default_output)
            .expect("no default output device");
        let input = duplex
            .then(|| devices.iter().find(|d| d.is_default_input))
            .flatten();
        let rate = if rate == 0 {
            output.default_sample_rate
        } else {
            rate
        };
        // 0 is passed on: the backend opens the device's default period (the legacy default).
        // First two channels (or the single one twice for mono devices).
        let stereo = |count: usize| vec![0, u16::from(count > 1)];
        let config = StreamConfig {
            input_device: input.map(|d| d.id.clone()),
            output_device: Some(output.id.clone()),
            sample_rate: rate,
            buffer_frames: frames,
            input_channels: input.map(|d| stereo(d.inputs.len())).unwrap_or_default(),
            output_channels: stereo(output.outputs.len()),
            share_mode: mode.share_mode(),
        };
        println!("mode: {}", mode.type_name());
        println!(
            "output: {} ({} Hz, requested {frames} frames)",
            output.name, rate
        );
        if let Some(input) = input {
            println!("input:  {}", input.name);
        }

        let input_peak = Arc::new(AtomicU32::new(0));
        let peak = Arc::clone(&input_peak);
        let output_peak = Arc::new(AtomicU32::new(0));
        let out_peak = Arc::clone(&output_peak);
        let releasing = Arc::new(AtomicBool::new(false));
        let release = Arc::clone(&releasing);
        let mut phase = 0.0f32;
        let step = 440.0 * std::f32::consts::TAU / rate as f32;
        // Linear gain ramp per sample: 0 -> 1 after the start, 1 -> 0 once released.
        let ramp = 1.0 / (FADE.as_secs_f32() * rate as f32);
        let mut gain = 0.0f32;
        let callback = CallbackFn(move |io: &mut AudioIo<'_>| {
            for ch in 0..io.input.num_channels() {
                for &s in io.input.channel(ch) {
                    peak.fetch_max(s.abs().to_bits(), Ordering::Relaxed);
                }
            }
            let target = if release.load(Ordering::Relaxed) {
                0.0
            } else {
                1.0
            };
            let (start, start_gain) = (phase, gain);
            for ch in 0..io.output.num_channels() {
                let (mut p, mut g) = (start, start_gain);
                for s in io.output.channel_mut(ch) {
                    g = if g < target {
                        (g + ramp).min(target)
                    } else {
                        (g - ramp).max(target)
                    };
                    *s = if silent { 0.0 } else { AMPLITUDE * g * p.sin() };
                    out_peak.fetch_max(s.abs().to_bits(), Ordering::Relaxed);
                    p = (p + step) % std::f32::consts::TAU;
                }
                phase = p;
                gain = g;
            }
        });
        // Events with the time since the stream started (ms).
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let opened = std::time::Instant::now();
        let mut stream = backend
            .open(
                &config,
                Box::new(callback),
                Box::new(move |e| {
                    let ms = opened.elapsed().as_secs_f64() * 1000.0;
                    sink.lock().unwrap().push(format!("{ms:.0} ms {e:?}"));
                }),
            )
            .expect("open stream");
        let info = stream.info().clone();
        println!(
            "period: {} frames, latency in {} / out {} frames",
            info.buffer_frames, info.input_latency_frames, info.output_latency_frames
        );
        println!("details: {:?}", stream.details());
        println!("start at {:.0} ms", opened.elapsed().as_secs_f64() * 1000.0);
        stream.start().expect("start");
        std::thread::sleep(Duration::from_secs(seconds).saturating_sub(FADE));
        releasing.store(true, Ordering::Relaxed);
        std::thread::sleep(FADE * 2);
        println!("stop at {:.0} ms", opened.elapsed().as_secs_f64() * 1000.0);
        stream.stop().expect("stop");
        let stats = stream.stats();
        println!("stats: {stats:?}");
        let dbfs = |peak: &AtomicU32| {
            20.0 * f32::from_bits(peak.load(Ordering::Relaxed))
                .max(1e-9)
                .log10()
        };
        println!(
            "xruns: {:?}, output peak {:.1} dBFS, input peak {:.1} dBFS",
            stream.xrun_count(),
            dbfs(&output_peak),
            dbfs(&input_peak)
        );
        drop(stream);
        println!("events: {:?}", events.lock().unwrap());
    }
}
