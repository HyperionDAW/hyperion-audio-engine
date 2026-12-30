//! Lowest stable buffer size on real hardware: a silent
//! stream runs at each candidate period size (32, 64, 96 and 128 frames by default) in WASAPI
//! exclusive mode on the default output, and each size reports the xruns
//! and the periods that never reached the callback. Sizes the device does not offer are skipped
//! without opening it; when it offers none of them, its smallest sizes are tried instead.
//!
//! Silence only, so nothing is heard; the default device, its volume and the driver's sample rate
//! are not changed. Before running it samples the machine and refuses when the
//! machine is busy (available RAM below 20 % or CPU above 85 %).
//! The default trial is short (0.75 s per size, under 5 s in all). `--seconds=N` runs each size
//! for N seconds: that is the long validation of the floor, done on an idle
//! machine (CPU at most 15 %, at least 50 % RAM available), and refused otherwise.
//! Opens real hardware. It refuses to run without `--yes`.
//!
//! ```text
//! cargo run -p hyperion-audio-io --example buffer_floor -- --yes \
//!     [--sizes=32,64,96,128] [--seconds=N]
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

#[cfg(windows)]
fn main() {
    imp::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("buffer_floor: Windows only");
}

#[cfg(windows)]
mod imp {
    use std::time::{Duration, Instant};

    use hyperion_audio_io::floor::{
        DEFAULT_STEP_RUN, FLOOR_SIZES, FloorStep, find_floor, lowest_stable_buffer,
        smallest_offered,
    };
    use hyperion_audio_io::{
        AudioBackend, BufferSizes, DeviceInfo, ShareMode, StreamConfig, WasapiBackend, WasapiMode,
    };
    use hyperion_testkit::timing::Conditions;

    /// Total budget of a default (short) trial.
    const BUDGET: Duration = Duration::from_millis(4_500);
    /// Allowance for opening and closing one stream.
    const OPEN_ALLOWANCE: Duration = Duration::from_millis(500);

    pub(super) fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if !args.iter().any(|a| a == "--yes") {
            eprintln!("buffer_floor opens a real audio device; pass --yes to allow it");
            std::process::exit(2);
        }
        let value = |key: &str| args.iter().find_map(|a| a.strip_prefix(key));
        let sizes: Vec<u32> = value("--sizes=").map_or_else(
            || FLOOR_SIZES.to_vec(),
            |v| v.split(',').filter_map(|s| s.trim().parse().ok()).collect(),
        );
        let long = value("--seconds=").and_then(|v| v.parse::<f64>().ok());
        let run = long.map_or(DEFAULT_STEP_RUN, |s| {
            Duration::from_secs_f64(s.clamp(0.1, 3_600.0))
        });

        // Machine check first: a floor found on a loaded machine says nothing.
        let conditions = Conditions::sample(Duration::from_millis(500));
        let cpu = conditions.cpu_busy_percent.unwrap_or(f64::NAN);
        let ram = conditions.ram_available_percent().unwrap_or(f64::NAN);
        println!("machine: CPU {cpu:.0} %, RAM available {ram:.0} %");
        if conditions.is_loaded() {
            eprintln!("the machine is busy (RAM < 20 % or CPU > 85 %): not running; try later");
            std::process::exit(75);
        }
        if long.is_some() && !(cpu <= 15.0 && ram >= 50.0) {
            eprintln!("a long run needs an idle machine (CPU <= 15 %, RAM >= 50 %): not running");
            std::process::exit(75);
        }

        let steps = run_exclusive(&sizes, run, long);
        print_results(&steps);
    }

    /// Sizes to try: the requested ones, or the device's smallest when it offers none of them.
    fn plan(requested: &[u32], offered: &BufferSizes) -> Vec<u32> {
        let any = requested
            .iter()
            .any(|&s| hyperion_audio_io::floor::is_offered(offered, s));
        if any {
            requested.to_vec()
        } else {
            let smallest = smallest_offered(offered, 2);
            println!("none of {requested:?} is offered; trying the smallest sizes {smallest:?}");
            smallest
        }
    }

    fn sweep(
        backend: &dyn AudioBackend,
        config: &StreamConfig,
        sizes: &[u32],
        offered: &BufferSizes,
        run: Duration,
        long: Option<f64>,
    ) -> Vec<FloorStep> {
        let start = Instant::now();
        let mut steps = Vec::new();
        for &size in sizes {
            let opens = hyperion_audio_io::floor::is_offered(offered, size);
            if long.is_none() && opens && start.elapsed() + run + OPEN_ALLOWANCE > BUDGET {
                println!("{size:>9} skipped: the 5 s budget is spent");
                continue;
            }
            steps.extend(find_floor(backend, config, &[size], Some(offered), run));
        }
        println!(
            "total {:.2} s; device released",
            start.elapsed().as_secs_f64()
        );
        steps
    }

    fn run_exclusive(sizes: &[u32], run: Duration, long: Option<f64>) -> Vec<FloorStep> {
        let mode = WasapiMode::Exclusive;
        let backend = WasapiBackend::new(mode).unwrap_or_else(|err| fail(&format!("{err}")));
        let devices = backend
            .devices()
            .unwrap_or_else(|err| fail(&format!("device list: {err}")));
        let Some(device) = devices.iter().find(|d| d.is_default_output) else {
            fail("no default output device");
        };
        println!(
            "mode: {}, device: {}, rate {} Hz",
            mode.type_name(),
            device.name,
            device.default_sample_rate
        );
        println!("offered periods: {}", describe(&device.buffer_sizes));
        let config = StreamConfig {
            input_device: None,
            output_device: Some(device.id.clone()),
            sample_rate: device.default_sample_rate,
            buffer_frames: 0,
            input_channels: Vec::new(),
            output_channels: outputs(device),
            share_mode: ShareMode::Exclusive,
        };
        let sizes = plan(sizes, &device.buffer_sizes);
        sweep(&backend, &config, &sizes, &device.buffer_sizes, run, long)
    }

    fn outputs(device: &DeviceInfo) -> Vec<u16> {
        (0..device.outputs.len().min(2))
            .filter_map(|i| u16::try_from(i).ok())
            .collect()
    }

    fn describe(sizes: &BufferSizes) -> String {
        match sizes {
            BufferSizes::List(list) => format!("{list:?}"),
            BufferSizes::Range {
                min,
                max,
                granularity,
                preferred,
            } => format!("{min}..={max} step {granularity} (preferred {preferred})"),
        }
    }

    fn print_results(steps: &[FloorStep]) {
        println!(
            "{:>9} {:>7} {:>8} {:>9} {:>7} {:>6} {:>9} {:>6}",
            "requested", "buffer", "periods", "missed", "discont", "xruns", "max gap", "stable"
        );
        for step in steps {
            let report = match &step.result {
                Ok(report) => report,
                Err(err) => {
                    println!("{:>9} {err}", step.requested);
                    continue;
                }
            };
            println!(
                "{:>9} {:>7} {:>8} {:>9} {:>7} {:>6} {:>7.1}ms {:>6}",
                step.requested,
                report.info.buffer_frames,
                report.callbacks,
                report.missed_periods,
                report.discontinuities,
                report.xruns.map_or_else(|| "-".into(), |x| x.to_string()),
                report.max_gap.as_secs_f64() * 1e3,
                report.is_stable()
            );
        }
        match lowest_stable_buffer(steps) {
            Some(report) => println!(
                "lowest stable buffer: {} frames ({:.2} ms) over {:.2} s",
                report.info.buffer_frames,
                f64::from(report.info.buffer_frames) * 1e3
                    / f64::from(report.info.sample_rate.max(1)),
                report.run.as_secs_f64()
            ),
            None => println!("lowest stable buffer: none of the sizes ran clean"),
        }
    }

    fn fail(message: &str) -> ! {
        eprintln!("{message}");
        std::process::exit(1);
    }
}
