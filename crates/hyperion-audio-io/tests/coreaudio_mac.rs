//! Core Audio on a real Mac: the device list, one second of a 440 Hz sine on the default output,
//! and a duplex stream when an input device exists (skipped otherwise). Needs the HAL, so it
//! only builds on macOS. The two streaming tests play sound and their "no xrun" check depends on
//! machine load (a VM on a busy host drops periods), so they are opt-in:
//! `cargo test -p hyperion-audio-io --test coreaudio_mac -- --include-ignored`. Set
//! `HYPERION_CA_BUFFER` (frames) to open with another buffer size than the device's own.
//!
//! The IOProc must not allocate or lock: `hyperion-testkit`'s RT guard counts allocator calls
//! made inside the IOProc's RT scope on any thread.

#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyperion_audio_io::coreaudio::CoreAudioBackend;
use hyperion_audio_io::{
    AudioBackend, AudioIo, CallbackFn, DeviceInfo, ShareMode, StreamConfig, StreamEventHandler,
};
use hyperion_testkit::rt::GlobalRtWatch;

hyperion_testkit::install_rt_guard!();

/// The RT counters are process-wide: run the streams one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// `HYPERION_CA_BUFFER`, or 0 (the device's own size).
fn buffer_frames() -> u32 {
    std::env::var("HYPERION_CA_BUFFER")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn no_events() -> StreamEventHandler {
    Box::new(|event| println!("stream event: {event:?}"))
}

fn default_device(devices: &[DeviceInfo], input: bool) -> Option<&DeviceInfo> {
    devices.iter().find(|d| {
        if input {
            d.is_default_input && !d.inputs.is_empty()
        } else {
            d.is_default_output && !d.outputs.is_empty()
        }
    })
}

/// Callbacks and frames the callback saw.
#[derive(Default)]
struct Counts {
    calls: AtomicU64,
    frames: AtomicU64,
    input_frames: AtomicU64,
}

#[test]
fn lists_devices() {
    let devices = CoreAudioBackend::new().devices().unwrap();
    for device in &devices {
        println!(
            "{:?} {:?}: {} in, {} out, rates {:?}, sizes {:?}, current {} Hz{}{}",
            device.id.0,
            device.name,
            device.inputs.len(),
            device.outputs.len(),
            device.sample_rates,
            device.buffer_sizes,
            device.default_sample_rate,
            if device.is_default_input {
                ", default input"
            } else {
                ""
            },
            if device.is_default_output {
                ", default output"
            } else {
                ""
            },
        );
        assert!(!device.id.0.is_empty());
        assert!(!device.name.is_empty());
        assert!(!device.inputs.is_empty() || !device.outputs.is_empty());
    }
    assert!(devices.iter().filter(|d| d.is_default_output).count() <= 1);
}

#[test]
#[ignore = "hardware: plays on the default output; xruns depend on load"]
fn sine_on_the_default_output() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let backend = CoreAudioBackend::new();
    let devices = backend.devices().unwrap();
    let Some(device) = default_device(&devices, false) else {
        println!("skipped: no default output device");
        return;
    };
    let channels: Vec<u16> = (0..u16::try_from(device.outputs.len().min(2)).unwrap()).collect();
    let config = StreamConfig {
        input_device: None,
        output_device: Some(device.id.clone()),
        sample_rate: device.default_sample_rate,
        buffer_frames: buffer_frames(),
        input_channels: Vec::new(),
        output_channels: channels,
        share_mode: ShareMode::Shared,
    };
    let counts = Arc::new(Counts::default());
    let seen = Arc::clone(&counts);
    let rate = device.default_sample_rate.max(1) as f32;
    let mut phase = 0.0f32;
    let callback = CallbackFn(move |io: &mut AudioIo<'_>| {
        let step = 440.0 * core::f32::consts::TAU / rate;
        let start = phase;
        for ch in 0..io.output.num_channels() {
            let mut p = start;
            for sample in io.output.channel_mut(ch) {
                *sample = 0.1 * p.sin();
                p = (p + step) % core::f32::consts::TAU;
            }
            phase = p;
        }
        seen.calls.fetch_add(1, Ordering::Relaxed);
        seen.frames
            .fetch_add(u64::from(io.frames), Ordering::Relaxed);
    });
    let mut stream = backend
        .open_stream(&config, Box::new(callback), no_events())
        .unwrap();
    let info = stream.info().clone();
    println!("opened {:?}: {info:?}", device.name);
    assert_eq!(info.sample_rate, device.default_sample_rate);
    assert!(info.buffer_frames > 0);
    assert!(!stream.is_running());

    let watch = GlobalRtWatch::start();
    stream.start().unwrap();
    assert!(stream.is_running());
    std::thread::sleep(Duration::from_secs(1));
    stream.stop().unwrap();
    let after_stop = counts.calls.load(Ordering::Acquire);
    std::thread::sleep(Duration::from_millis(100));
    watch.assert_clean();

    let calls = counts.calls.load(Ordering::Acquire);
    let frames = counts.frames.load(Ordering::Acquire);
    let expected = f64::from(info.sample_rate) / f64::from(info.buffer_frames);
    println!(
        "{calls} callbacks, {frames} frames (expected about {expected:.1} callbacks), load {:.3}, \
         xruns {:?}",
        stream.dsp_load(),
        stream.xrun_count()
    );
    assert_eq!(calls, after_stop, "the callback ran after stop returned");
    #[allow(clippy::cast_precision_loss)]
    let ratio = calls as f64 / expected;
    assert!(
        (0.7..=1.3).contains(&ratio),
        "callback count ratio {ratio:.2}"
    );
    assert_eq!(stream.xrun_count(), Some(0));
    drop(stream);
}

#[test]
#[ignore = "hardware: duplex on the default devices; xruns depend on load"]
fn duplex_on_the_default_devices() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let backend = CoreAudioBackend::new();
    let devices = backend.devices().unwrap();
    let Some(input) = default_device(&devices, true) else {
        println!("skipped: no input device");
        return;
    };
    let Some(output) = default_device(&devices, false) else {
        println!("skipped: no default output device");
        return;
    };
    let config = StreamConfig {
        input_device: Some(input.id.clone()),
        output_device: Some(output.id.clone()),
        sample_rate: output.default_sample_rate,
        buffer_frames: buffer_frames(),
        input_channels: vec![0],
        output_channels: vec![0],
        share_mode: ShareMode::Shared,
    };
    let counts = Arc::new(Counts::default());
    let seen = Arc::clone(&counts);
    // Silence out (no feedback through the speakers); count the input frames delivered.
    let callback = CallbackFn(move |io: &mut AudioIo<'_>| {
        io.output.clear();
        seen.calls.fetch_add(1, Ordering::Relaxed);
        seen.frames
            .fetch_add(u64::from(io.frames), Ordering::Relaxed);
        if io.input.num_channels() == 1 && io.input.frames() == io.frames as usize {
            seen.input_frames
                .fetch_add(u64::from(io.frames), Ordering::Relaxed);
        }
    });
    let mut stream = backend
        .open_stream(&config, Box::new(callback), no_events())
        .unwrap();
    let info = stream.info().clone();
    println!(
        "opened {:?} -> {:?} ({}): {info:?}",
        input.name,
        output.name,
        if input.id == output.id {
            "one device"
        } else {
            "two devices, FIFO"
        }
    );
    assert_eq!(info.input_channels, vec![0]);
    assert_eq!(info.output_channels, vec![0]);
    assert!(info.input_latency_frames >= info.buffer_frames);

    let watch = GlobalRtWatch::start();
    stream.start().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    stream.stop().unwrap();
    watch.assert_clean();

    let calls = counts.calls.load(Ordering::Acquire);
    let frames = counts.frames.load(Ordering::Acquire);
    println!(
        "{calls} callbacks, {frames} frames, xruns {:?}",
        stream.xrun_count()
    );
    let expected = f64::from(info.sample_rate) / f64::from(info.buffer_frames);
    #[allow(clippy::cast_precision_loss)]
    let ratio = calls as f64 / expected;
    assert!(
        (0.7..=1.3).contains(&ratio),
        "callback count ratio {ratio:.2}"
    );
    assert_eq!(counts.input_frames.load(Ordering::Acquire), frames);
    assert_eq!(stream.xrun_count(), Some(0));
}
