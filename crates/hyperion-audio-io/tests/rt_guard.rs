//! The per-period path of every simulated device (input generation, callback, output scan,
//! capture, loopback, timing and statistics) and the sample codecs must not allocate or free.
//!
//! Uses `hyperion-testkit`'s RT guard: a checking global allocator counts allocator calls made
//! inside `hyperion_rt::RtScope`s on any thread.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyperion_audio_io::convert::{SampleCodec, SampleFormat, SampleType, Scaling};
use hyperion_audio_io::{
    AudioIo, AudioStream, CallbackFn, FakeBackend, NullBackend, Pacing, SimDevice, SimInput,
};
use hyperion_core::AudioBuffer;
use hyperion_rt::no_alloc::{global_violation_count, thread_violations};

hyperion_testkit::install_rt_guard!();

/// The violation counter is process-wide: run the scenarios one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// Allocation-free callback that exercises input and output.
fn passthrough() -> CallbackFn<impl FnMut(&mut AudioIo<'_>) + Send + 'static> {
    CallbackFn(|io: &mut AudioIo<'_>| {
        let channels = io.output.num_channels().min(io.input.num_channels());
        for ch in 0..io.output.num_channels() {
            if ch < channels {
                let src = io.input.channel(ch);
                io.output.channel_mut(ch).copy_from_slice(src);
            } else {
                io.output.channel_mut(ch).fill(0.0);
            }
        }
    })
}

fn device() -> SimDevice {
    SimDevice::new("dev", "Fake Device")
        .with_channels(8, 8)
        .with_capture(48_000)
        .with_poisoned_output(true)
}

#[test]
fn simulated_devices_do_not_allocate_per_period() {
    let _serial = SERIAL.lock().unwrap();
    assert!(hyperion_testkit::rt::guard_installed());
    let before = global_violation_count();

    // Real-time pacing with xruns and a stall.
    let backend = NullBackend::new().with_channels(32, 32);
    let mut stream = backend
        .open(
            &backend.config(48_000, 64),
            Box::new(passthrough()),
            Box::new(|_| {}),
        )
        .unwrap();
    let handle = stream.handle();
    stream.start().unwrap();
    assert!(handle.wait_for_periods(200, Duration::from_secs(30)));
    handle.inject_xrun();
    handle.stall(Duration::from_millis(20));
    assert!(handle.wait_for_periods(400, Duration::from_secs(30)));
    stream.stop().unwrap();

    // Free-running and manual pacing with every input signal kind.
    let signals = [
        SimInput::Silence,
        SimInput::Constant(0.1),
        SimInput::Sine {
            frequency: 440.0,
            amplitude: 0.5,
        },
        SimInput::Impulse {
            interval: 100,
            amplitude: 1.0,
        },
        SimInput::FrameIndex,
        SimInput::Loopback { latency: 300 },
        SimInput::Custom(Arc::new(|ch, frame| (ch as f32) + (frame % 7) as f32)),
    ];
    for pacing in [Pacing::FreeRun, Pacing::Manual] {
        for signal in &signals {
            let backend = FakeBackend::new()
                .with_pacing(pacing)
                .with_device(device().with_input_signal(signal.clone()));
            let mut stream = backend
                .open(
                    &backend.config("dev", 48_000, 128),
                    Box::new(passthrough()),
                    Box::new(|_| {}),
                )
                .unwrap();
            let handle = stream.handle();
            stream.start().unwrap();
            if pacing == Pacing::Manual {
                handle.step(100);
            }
            assert!(handle.wait_for_periods(50, Duration::from_secs(30)));
            handle.inject_xrun();
            if pacing == Pacing::Manual {
                handle.step(100);
            }
            assert!(handle.wait_for_periods(100, Duration::from_secs(30)));
            stream.stop().unwrap();
        }
    }

    // Synchronous runner.
    let backend = FakeBackend::new()
        .with_device(device().with_input_signal(SimInput::Loopback { latency: 64 }));
    let mut runner = backend
        .offline_runner(&backend.config("dev", 44_100, 441), passthrough())
        .unwrap();
    runner.run(100).unwrap();
    runner.skip(3);
    runner.run(100).unwrap();

    assert_eq!(
        global_violation_count() - before,
        0,
        "allocator calls inside RT scopes"
    );
}

#[test]
fn guard_detects_an_allocating_callback() {
    let _serial = SERIAL.lock().unwrap();
    let before = thread_violations();
    let global_before = global_violation_count();
    let backend = NullBackend::new();
    let mut runner = backend
        .offline_runner(
            &backend.config(48_000, 64),
            CallbackFn(|io: &mut AudioIo<'_>| {
                let scratch = vec![0.0f32; io.frames as usize];
                io.output.channel_mut(0).copy_from_slice(&scratch);
                io.output.channel_mut(1).fill(0.0);
            }),
        )
        .unwrap();
    runner.run(10).unwrap();
    let seen = thread_violations().since(&before);
    assert_eq!(seen.allocs, 10);
    assert_eq!(seen.deallocs, 10);
    assert_eq!(global_violation_count() - global_before, 20);
}

#[test]
fn sample_codecs_do_not_allocate() {
    let _serial = SERIAL.lock().unwrap();
    let types = [
        SampleType::I16,
        SampleType::I24,
        SampleType::I32,
        SampleType::I32Right(16),
        SampleType::I32Right(18),
        SampleType::I32Right(20),
        SampleType::I32Right(24),
        SampleType::F32,
        SampleType::F64,
    ];
    let mut codecs = Vec::new();
    for t in types {
        for scaling in [Scaling::Wasapi, Scaling::Peak] {
            codecs.push(SampleCodec::new(SampleFormat::le(t), scaling).unwrap());
        }
    }
    let mut planar = AudioBuffer::new(4, 256);
    let mut device = vec![0u8; 256 * 8 * 8];
    let map = [7u16, 0, 3, 5];
    hyperion_testkit::rt::assert_rt_safe(|| {
        for codec in &codecs {
            codec.encode_interleaved(&planar.view(), &map, 8, &mut device, 256);
            codec.decode_interleaved(&device, 8, &map, &mut planar.view_mut());
            let bps = codec.bytes_per_sample();
            codec.encode(planar.view().channel(0), &mut device, 0, bps);
            codec.decode(&device, 0, bps, planar.view_mut().channel_mut(1));
        }
    });
}
