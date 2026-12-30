//! Round-trip latency over a physical loopback: plays quiet MLS bursts
//! (-40 dBFS by default, never above -30 dBFS, 20 ms fades) on one output channel, captures the
//! input channel wired back to it, and prints the measured round trip next to the driver's
//! reported input + output latency for each buffer size of a sweep, then the lowest size that ran
//! without glitches and with a consistent latency. Each size is one stream of about 2 s (at most
//! 5 s). The capture stays in memory for the correlation only.
//!
//! Needs a loopback: a cable from the interface's output to its input, or the interface's
//! internal loopback. Opens real hardware.
//! It refuses to run without `--yes`. The default device and its volume are not changed.
//!
//! The runs also print the excess under each `LatencyRule` (stream latency plus one period,
//! the default, and stream latency alone) and the rule every stable size agrees on: the
//! measurement that settles whether `GetStreamLatency` already holds the period. Sweep at least
//! two sizes so the rules differ by a different amount. `--rule=only` opens the streams with
//! the stream-only rule instead (the verdict is the same; only the reported column changes).
//!
//! ```text
//! cargo run -p hyperion-audio-io --example latency_probe -- --yes shared|exclusive|lowlatency
//!     [--device=<name part>] (output and input by name; default: the default devices)
//!     [--sizes=32,64,128,256] (0 = the device's default period) [--rate=R]
//!     [--out=N] [--in=N] (device channel indices, default 0) [--level=-40] [--order=14]
//!     [--rule=plus|only] (latency rule the streams open with, default plus)
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

#[cfg(windows)]
fn main() {
    imp::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("latency_probe: Windows only");
}

#[cfg(windows)]
mod imp {
    use hyperion_audio_io::latency::{
        DEFAULT_LEVEL_DBFS, ProbeOptions, SWEEP_SIZES, SweepEntry, lowest_stable, matching_rule,
        sweep,
    };
    use hyperion_audio_io::{
        AudioBackend, DeviceInfo, LatencyRule, StreamConfig, WasapiBackend, WasapiMode,
    };

    pub(super) fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if !args.iter().any(|a| a == "--yes") {
            eprintln!("latency_probe opens a real audio device; pass --yes to allow it");
            std::process::exit(2);
        }
        let value = |key: &str| args.iter().find_map(|a| a.strip_prefix(key));
        let number = |key: &str, default: u32| {
            value(key)
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(default)
        };
        let sizes: Vec<u32> = value("--sizes=").map_or_else(
            || SWEEP_SIZES.to_vec(),
            |v| v.split(',').filter_map(|s| s.trim().parse().ok()).collect(),
        );
        let options = ProbeOptions {
            order: number("--order=", 14),
            level_dbfs: value("--level=")
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_LEVEL_DBFS),
            ..ProbeOptions::default()
        };
        let (out_channel, in_channel) = (number("--out=", 0), number("--in=", 0));
        let want_rate = number("--rate=", 0);
        let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
        let kind = positional.first().map_or("shared", |s| s.as_str());

        let channel = |n: u32| u16::try_from(n).unwrap_or(0);
        let rule = match value("--rule=") {
            Some("only") => LatencyRule::StreamLatencyOnly,
            _ => LatencyRule::StreamLatencyPlusPeriod,
        };
        let mode = match kind {
            "exclusive" => WasapiMode::Exclusive,
            "lowlatency" => WasapiMode::LowLatency,
            _ => WasapiMode::Shared,
        };
        let entries = run_wasapi(
            mode,
            rule,
            value("--device="),
            want_rate,
            &sizes,
            &options,
            [channel(out_channel), channel(in_channel)],
        );
        print_results(&entries, rule);
    }

    fn pick<'a>(
        devices: &'a [DeviceInfo],
        part: Option<&str>,
        output: bool,
    ) -> Option<&'a DeviceInfo> {
        devices.iter().find(|d| {
            let has = if output {
                !d.outputs.is_empty()
            } else {
                !d.inputs.is_empty()
            };
            let chosen = match part {
                Some(part) => d.name.to_lowercase().contains(&part.to_lowercase()),
                None if output => d.is_default_output,
                None => d.is_default_input,
            };
            has && chosen
        })
    }

    fn run_wasapi(
        mode: WasapiMode,
        rule: LatencyRule,
        device: Option<&str>,
        want_rate: u32,
        sizes: &[u32],
        options: &ProbeOptions,
        [out, inp]: [u16; 2],
    ) -> Vec<SweepEntry> {
        let backend = match WasapiBackend::new(mode) {
            Ok(backend) => backend.with_latency_rule(rule),
            Err(err) => fail(&format!("WASAPI: {err}")),
        };
        let devices = backend
            .devices()
            .unwrap_or_else(|err| fail(&format!("device list: {err}")));
        let Some(output) = pick(&devices, device, true) else {
            fail("no matching output device");
        };
        let Some(input) = pick(&devices, device, false) else {
            fail("no matching input device");
        };
        let rate = if want_rate > 0 {
            want_rate
        } else {
            output.default_sample_rate
        };
        println!("mode: {} (latency rule {})", mode.type_name(), rule.name());
        println!("output: {} (channel {out})", output.name);
        println!("input:  {} (channel {inp})", input.name);
        println!(
            "rate: {rate} Hz, level {:.0} dBFS",
            options.level_dbfs.min(-30.0)
        );
        let config = StreamConfig {
            input_device: Some(input.id.clone()),
            output_device: Some(output.id.clone()),
            sample_rate: rate,
            buffer_frames: 0,
            input_channels: vec![inp],
            output_channels: vec![out],
            share_mode: mode.share_mode(),
        };
        sweep(&backend, &config, sizes, options)
    }

    fn print_results(entries: &[SweepEntry], applied: LatencyRule) {
        println!(
            "{:>9} {:>7} {:>13} {:>9} {:>7} {:>8} {:>6} {:>6}  bursts (lag, dB)",
            "requested", "buffer", "reported i+o", "measured", "excess", "ms", "xruns", "stable"
        );
        for entry in entries {
            let report = match &entry.result {
                Ok(report) => report,
                Err(err) => {
                    println!("{:>9} failed: {err}", entry.requested);
                    continue;
                }
            };
            let bursts: Vec<String> = report
                .bursts
                .iter()
                .map(|b| match b.peak {
                    Some(p) => format!(
                        "{}{:+.2}{} {:.0}{}",
                        p.lag,
                        p.fraction,
                        if p.inverted { " inv" } else { "" },
                        p.peak_to_noise_db,
                        if b.glitched { " glitch" } else { "" }
                    ),
                    None => "-".into(),
                })
                .collect();
            let opt = |v: Option<String>| v.unwrap_or_else(|| "-".into());
            println!(
                "{:>9} {:>7} {:>13} {:>9} {:>7} {:>8} {:>6} {:>6}  {}",
                entry.requested,
                report.info.buffer_frames,
                format!(
                    "{}+{}",
                    report.info.input_latency_frames, report.info.output_latency_frames
                ),
                opt(report.latency_frames().map(|v| v.to_string())),
                opt(report.excess_frames().map(|v| format!("{v:+}"))),
                opt(report.latency_ms().map(|v| format!("{v:.2}"))),
                opt(report.xruns.map(|v| v.to_string())),
                report.is_stable(),
                bursts.join(", ")
            );
        }
        match lowest_stable(entries) {
            Some(report) => println!(
                "lowest stable buffer: {} frames, round trip {} frames",
                report.info.buffer_frames,
                report.latency_frames().unwrap_or(0)
            ),
            None => println!("lowest stable buffer: none"),
        }
        print_rules(entries, applied);
    }

    /// Excess per latency rule for every stable size, then the rule they agree on.
    fn print_rules(entries: &[SweepEntry], applied: LatencyRule) {
        println!(
            "latency rule check (streams opened with: {})",
            applied.name()
        );
        for report in entries
            .iter()
            .filter_map(|e| e.result.as_ref().ok())
            .filter(|r| r.is_stable())
        {
            let cells: Vec<String> = LatencyRule::ALL
                .iter()
                .map(|&rule| {
                    let excess = report
                        .excess_frames_under(applied, rule)
                        .map_or_else(|| "-".into(), |v| format!("{v:+}"));
                    format!("{}: {excess}", rule.name())
                })
                .collect();
            println!(
                "  buffer {:>5}: {}",
                report.info.buffer_frames,
                cells.join(", ")
            );
        }
        match matching_rule(entries, applied) {
            Some(rule) => println!("matching latency rule: {}", rule.name()),
            None => println!("matching latency rule: undecided (no stable run, or runs disagree)"),
        }
    }

    fn fail(message: &str) -> ! {
        eprintln!("{message}");
        std::process::exit(1);
    }
}
