//! Developer tool: drives one CLAP effect with a bare `clack-host` host, outside the
//! crate's processor, to tell a fault of the host wrapper from one of the plug-in. Runs third-party
//! code; never part of the test suite. Writes nothing.
//!
//! ```text
//! clap_raw_probe <module.clap> [--host-name <name>] [--no-sidechain] [--main-thread] [--pump]
//!     [--second before|after|gone|mid] [--prefill]
//! ```
//!
//! Instantiates the first plug-in of the module (48 kHz, 512 frames), feeds a 1 kHz sine at
//! 0.1 into the main input (and silence into a stereo sidechain port unless `--no-sidechain`)
//! for 200 blocks on a separate audio thread (`--main-thread`: on the creating thread), and
//! prints the output level of the first and the last 20 blocks and the process status. The
//! host offers `clap.log` (every message is printed) and `clap.thread-check`.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "developer tool: console report"
)]

use clack_extensions::log::{HostLog, HostLogImpl, LogSeverity};
use clack_extensions::thread_check::{HostThreadCheck, HostThreadCheckImpl};
use clack_host::prelude::*;

const RATE: f64 = 48_000.0;
const BLOCK: usize = 512;
const BLOCKS: usize = 200;

struct Shared;

impl SharedHandler<'_> for Shared {
    fn request_restart(&self) {
        eprintln!("plug-in: request_restart");
    }
    fn request_process(&self) {}
    fn request_callback(&self) {
        eprintln!("plug-in: request_callback");
    }
}

impl HostLogImpl for Shared {
    fn log(&self, severity: LogSeverity, message: &str) {
        // A developer tool: the text is printed wherever the plug-in logs from.
        eprintln!("plug-in log {severity:?}: {message}");
    }
}

thread_local! {
    static AUDIO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl HostThreadCheckImpl for Shared {
    fn is_main_thread(&self) -> bool {
        !AUDIO.with(std::cell::Cell::get)
    }
    fn is_audio_thread(&self) -> bool {
        AUDIO.with(std::cell::Cell::get)
    }
}

struct Host;

impl HostHandlers for Host {
    type Shared<'a> = Shared;
    type MainThread<'a> = ();
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<'_, Self>, _shared: &Self::Shared<'_>) {
        builder.register::<HostLog>().register::<HostThreadCheck>();
    }
}

fn channel(c: &mut [f32; BLOCK]) -> InputChannel<'_, f32> {
    InputChannel::variable(c.as_mut_slice())
}

fn db(levels: &[f64]) -> f64 {
    let n = levels.len().max(1) as f64;
    10.0 * (levels.iter().sum::<f64>() / n).max(1e-20).log10()
}

/// Dispatches this thread's window messages for `span`, sleeping between empty polls
/// (`--pump`: timers and posted messages of the plug-in run as under a GUI host).
#[cfg(windows)]
fn pump_messages(span: std::time::Duration) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let until = std::time::Instant::now() + span;
    // SAFETY: an all-zero MSG is a valid out buffer.
    let mut msg: MSG = unsafe { core::mem::zeroed() };
    let mut seen = 0_u32;
    while std::time::Instant::now() < until {
        // SAFETY: `msg` is a valid out pointer; a null window handle reads this thread's queue.
        if unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }
        seen += 1;
        // SAFETY: `msg` was filled by PeekMessageW.
        unsafe {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
    if seen > 0 {
        eprintln!("pump: {seen} messages");
    }
}

#[cfg(not(windows))]
fn pump_messages(span: std::time::Duration) {
    std::thread::sleep(span);
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: clap_raw_probe <module.clap> [options]")?;
    let mut host_name = "HyperION".to_owned();
    let mut sidechain = true;
    let mut main_thread = false;
    let mut pump = false;
    let mut second: Option<String> = None;
    let mut prefill = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--host-name" => host_name = args.next().ok_or("--host-name needs a value")?,
            "--no-sidechain" => sidechain = false,
            "--main-thread" => main_thread = true,
            "--pump" => {
                main_thread = true;
                pump = true;
            }
            "--prefill" => prefill = true,
            "--second" => second = Some(args.next().ok_or("--second needs before|after|gone")?),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let info = HostInfo::new(&host_name, &host_name, "https://example.com", "1.0.0")
        .map_err(|e| format!("host info: {e:?}"))?;
    // SAFETY: developer tool; the user approved loading this third-party module.
    let entry = unsafe { PluginEntry::load(&path) }.map_err(|e| format!("load: {e:?}"))?;
    let factory = entry.get_plugin_factory().ok_or("no plug-in factory")?;
    let id = factory
        .plugin_descriptors()
        .find_map(|d| d.id().map(std::ffi::CStr::to_owned))
        .ok_or("no plug-in in the factory")?;
    let ids: Vec<_> = factory
        .plugin_descriptors()
        .filter_map(|d| d.id().map(std::ffi::CStr::to_owned))
        .collect();
    println!(
        "plug-in {id:?} (factory lists {ids:?}), host name {host_name:?}, sidechain {sidechain}, second {second:?}"
    );
    let create = || {
        PluginInstance::<Host>::new(|()| Shared, |_| (), &entry, &id, &info)
            .map_err(|e| format!("create: {e:?}"))
    };
    // `--second before|after|gone`: one more instance of the same plug-in, created before the
    // probed one and kept, created after it and kept, or created and destroyed before it.
    let mut other = match second.as_deref() {
        Some("before") => Some(create()?),
        Some("gone") => {
            drop(create()?);
            None
        }
        _ => None,
    };
    let mut instance = create()?;
    if second.as_deref() == Some("after") {
        other = Some(create()?);
    }
    let _other = other;
    let config = PluginAudioConfiguration {
        sample_rate: RATE,
        min_frames_count: 1,
        max_frames_count: BLOCK as u32,
    };
    let stopped = instance
        .activate(|_, _| (), config)
        .map_err(|e| format!("activate: {e:?}"))?;

    let work =
        move |mut mid: Option<&mut dyn FnMut()>| -> Result<(Vec<f64>, Vec<String>, _), String> {
            // The processing thread answers `clap.thread-check` as the audio thread.
            AUDIO.with(|a| a.set(true));
            let mut processor = stopped
                .start_processing()
                .map_err(|e| format!("start_processing: {e:?}"))?;
            let ports_in = if sidechain { 2 } else { 1 };
            let mut input_ports = AudioPorts::with_capacity(2, ports_in);
            let mut output_ports = AudioPorts::with_capacity(2, 1);
            let mut main_in = [[0.0_f32; BLOCK]; 2];
            let mut side_in = [[0.0_f32; BLOCK]; 2];
            let mut out = [[0.0_f32; BLOCK]; 2];
            let events = EventBuffer::new();
            let mut out_events = EventBuffer::new();
            let mut levels = Vec::with_capacity(BLOCKS);
            let mut statuses = Vec::new();
            if pump {
                pump_messages(std::time::Duration::from_secs(2));
            }
            for b in 0..BLOCKS {
                if pump {
                    pump_messages(std::time::Duration::from_millis(10));
                }
                if b == BLOCKS / 2
                    && let Some(f) = mid.as_mut()
                {
                    f();
                }
                if prefill {
                    for c in &mut out {
                        c.fill(0.5);
                    }
                }
                for (i, s) in main_in[0].iter_mut().enumerate() {
                    let t = (b * BLOCK + i) as f64 / RATE;
                    *s = (0.1 * (std::f64::consts::TAU * 1000.0 * t).sin()) as f32;
                }
                main_in[1] = main_in[0];
                let mut ports = vec![AudioPortBuffer {
                    latency: 0,
                    channels: AudioPortBufferType::f32_input_only(
                        main_in
                            .iter_mut()
                            .map(channel as fn(&mut [f32; BLOCK]) -> InputChannel<'_, f32>),
                    ),
                }];
                if sidechain {
                    ports.push(AudioPortBuffer {
                        latency: 0,
                        channels: AudioPortBufferType::f32_input_only(
                            side_in
                                .iter_mut()
                                .map(channel as fn(&mut [f32; BLOCK]) -> InputChannel<'_, f32>),
                        ),
                    });
                }
                let input = input_ports.with_input_buffers(ports);
                let mut output = output_ports.with_output_buffers([AudioPortBuffer {
                    latency: 0,
                    channels: AudioPortBufferType::f32_output_only(
                        out.iter_mut().map(|c| c.as_mut_slice()),
                    ),
                }]);
                let status = processor
                    .process(
                        &input,
                        &mut output,
                        &InputEvents::from_buffer(&events),
                        &mut OutputEvents::from_buffer(&mut out_events),
                        Some((b * BLOCK) as u64),
                        None,
                    )
                    .map_err(|e| format!("process: {e:?}"))?;
                if b < 3 || b == BLOCKS - 1 {
                    statuses.push(format!("{status:?}"));
                }
                out_events.clear();
                let ms = out[0].iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / BLOCK as f64;
                levels.push(ms);
            }
            let stopped = processor.stop_processing();
            AUDIO.with(|a| a.set(false));
            Ok((levels, statuses, stopped))
        };
    // `--second mid` (with `--main-thread`): the other instance is created halfway through.
    let mut late = None;
    let (levels, statuses, stopped) = if main_thread {
        if second.as_deref() == Some("mid") {
            let mut make = || late = create().ok();
            work(Some(&mut make))?
        } else {
            work(None)?
        }
    } else {
        std::thread::scope(|s| s.spawn(|| work(None)).join())
            .map_err(|_| "the audio thread panicked".to_owned())??
    };
    let half = BLOCKS / 2;
    println!(
        "output: first 20 blocks {:.2} dB, blocks {}..{} {:.2} dB, last 20 blocks {:.2} dB (input -23.01 dB); status {statuses:?}",
        db(&levels[..20]),
        half - 20,
        half,
        db(&levels[half - 20..half]),
        db(&levels[BLOCKS - 20..])
    );
    drop(late);
    instance.deactivate(stopped);
    Ok(())
}
