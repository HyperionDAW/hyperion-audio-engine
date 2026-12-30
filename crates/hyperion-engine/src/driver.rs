//! Small device drivers for tests, benchmarks and headless tools. Both drive any
//! [`AudioCallback`]; the null backend of `hyperion-audio-io` is the full device without hardware.
//!
//! * [`ManualDriver`] calls the callback synchronously with caller-chosen block sizes (scripted
//!   tests, offline-style runs).
//! * [`NullDevice`] runs the callback on its own thread paced at the real-time period and measures
//!   how long every callback takes relative to its period (deadline accounting for soak tests).

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hyperion_audio_io::{AudioCallback, AudioIo, StreamTime};
use hyperion_core::{AudioBuffer, AudioView};
use hyperion_rt::clock::HostTime;

/// Calls an [`AudioCallback`] synchronously with planar buffers it owns.
#[derive(Debug)]
pub struct ManualDriver {
    input: AudioBuffer,
    output: AudioBuffer,
    sample_position: u64,
    sample_rate: f64,
}

impl ManualDriver {
    /// A driver for blocks of at most `max_frames` frames.
    pub fn new(
        sample_rate: f64,
        input_channels: usize,
        output_channels: usize,
        max_frames: usize,
    ) -> Self {
        Self {
            input: AudioBuffer::new(input_channels, max_frames),
            output: AudioBuffer::new(output_channels, max_frames),
            sample_position: 0,
            sample_rate,
        }
    }

    /// Mutable access to the input buffer (fill it before [`ManualDriver::run`]).
    pub fn input_mut(&mut self) -> &mut AudioBuffer {
        &mut self.input
    }

    /// Runs one block of `frames` frames (clamped to the capacity) and returns the output view.
    pub fn run(&mut self, callback: &mut dyn AudioCallback, frames: usize) -> AudioView<'_> {
        self.run_with(callback, frames, false)
    }

    /// Like [`ManualDriver::run`], optionally flagging a device discontinuity (simulated xrun).
    pub fn run_with(
        &mut self,
        callback: &mut dyn AudioCallback,
        frames: usize,
        discontinuity: bool,
    ) -> AudioView<'_> {
        let frames = frames.min(self.output.capacity());
        self.input.set_frames(frames);
        self.output.set_frames(frames);
        #[allow(
            clippy::cast_possible_truncation,
            reason = "frames is bounded by the buffer capacity"
        )]
        let ns = (self.sample_position as f64 / self.sample_rate * 1e9) as u64;
        let mut io = AudioIo {
            frames: u32::try_from(frames).unwrap_or(u32::MAX),
            input: self.input.view(),
            output: self.output.view_mut(),
            time: StreamTime {
                sample_position: self.sample_position,
                host_time_ns: ns,
                discontinuity,
            },
        };
        callback.process(&mut io);
        self.sample_position += frames as u64;
        self.output.view()
    }
}

/// Null device configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct NullDeviceConfig {
    /// Sample rate (Hz).
    pub sample_rate: u32,
    /// Period size in frames.
    pub buffer_frames: u32,
    /// Input channels (filled with silence).
    pub input_channels: usize,
    /// Output channels.
    pub output_channels: usize,
}

impl Default for NullDeviceConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            buffer_frames: 64,
            input_channels: 2,
            output_channels: 2,
        }
    }
}

/// Number of histogram buckets: callback time in 1 % steps of the period, last bucket = >= 100 %.
pub const LOAD_BUCKETS: usize = 101;

/// Timing statistics of a [`NullDevice`] run.
#[derive(Debug, Clone)]
pub struct NullStats {
    /// Callbacks executed.
    pub callbacks: u64,
    /// Callbacks whose processing time exceeded the period (missed deadlines).
    pub deadline_misses: u64,
    /// Longest callback, in nanoseconds.
    pub max_callback_ns: u64,
    /// Sum of callback times (ns), for the mean.
    pub total_callback_ns: u64,
    /// Period length in nanoseconds.
    pub period_ns: u64,
    /// Histogram of callback time as a percentage of the period.
    pub load_histogram: [u64; LOAD_BUCKETS],
}

impl NullStats {
    fn new(period_ns: u64) -> Self {
        Self {
            callbacks: 0,
            deadline_misses: 0,
            max_callback_ns: 0,
            total_callback_ns: 0,
            period_ns,
            load_histogram: [0; LOAD_BUCKETS],
        }
    }

    /// Mean callback time as a fraction of the period.
    #[allow(clippy::cast_precision_loss, reason = "statistics are display values")]
    pub fn mean_load(&self) -> f64 {
        if self.callbacks == 0 || self.period_ns == 0 {
            return 0.0;
        }
        self.total_callback_ns as f64 / self.callbacks as f64 / self.period_ns as f64
    }

    /// Worst callback time as a fraction of the period.
    #[allow(clippy::cast_precision_loss, reason = "statistics are display values")]
    pub fn max_load(&self) -> f64 {
        if self.period_ns == 0 {
            return 0.0;
        }
        self.max_callback_ns as f64 / self.period_ns as f64
    }

    /// Load percentile (`q` in 0..=1) as a fraction of the period, from the 1 % histogram.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "statistics are display values"
    )]
    pub fn load_percentile(&self, q: f64) -> f64 {
        if self.callbacks == 0 {
            return 0.0;
        }
        let target = (q.clamp(0.0, 1.0) * self.callbacks as f64).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (bucket, count) in self.load_histogram.iter().enumerate() {
            seen += count;
            if seen >= target {
                return (bucket + 1) as f64 / 100.0;
            }
        }
        1.0
    }
}

/// A software device that runs a callback in real time on its own thread.
#[derive(Debug)]
pub struct NullDevice {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<(Box<dyn AudioCallback>, NullStats)>>,
}

impl NullDevice {
    /// Starts the device thread. The callback runs once per period until [`NullDevice::stop`].
    ///
    /// # Errors
    /// Fails if the OS cannot spawn the thread.
    pub fn start(
        config: NullDeviceConfig,
        mut callback: Box<dyn AudioCallback>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("hyperion-null-device".into())
            .spawn(move || {
                // Once, before the first period (the plug-in host's crash-shield preparation).
                hyperion_rt::thread::run_start_hook();
                let frames = config.buffer_frames.max(1);
                let rate = f64::from(config.sample_rate.max(1));
                let period = Duration::from_secs_f64(f64::from(frames) / rate);
                let period_ns = u64::try_from(period.as_nanos()).unwrap_or(u64::MAX);
                let mut stats = NullStats::new(period_ns);
                let input = AudioBuffer::new(config.input_channels, frames as usize);
                let mut output = AudioBuffer::new(config.output_channels, frames as usize);
                let origin = Instant::now();
                let mut deadline = origin;
                let mut position = 0u64;
                while !stop_flag.load(Ordering::Acquire) {
                    let start = Instant::now();
                    let mut io = AudioIo {
                        frames,
                        input: input.view(),
                        output: output.view_mut(),
                        time: StreamTime {
                            sample_position: position,
                            host_time_ns: HostTime::now().as_nanos(),
                            discontinuity: false,
                        },
                    };
                    callback.process(&mut io);
                    let took = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
                    stats.callbacks += 1;
                    stats.total_callback_ns = stats.total_callback_ns.saturating_add(took);
                    stats.max_callback_ns = stats.max_callback_ns.max(took);
                    if took > period_ns {
                        stats.deadline_misses += 1;
                    }
                    let bucket = usize::try_from(took.saturating_mul(100) / period_ns.max(1))
                        .unwrap_or(LOAD_BUCKETS - 1)
                        .min(LOAD_BUCKETS - 1);
                    stats.load_histogram[bucket] += 1;
                    position += u64::from(frames);
                    deadline += period;
                    let now = Instant::now();
                    if deadline > now {
                        std::thread::sleep(deadline - now);
                    } else if now - deadline > period * 8 {
                        // Fell far behind (debugger, heavy machine load): resynchronise instead
                        // of bursting through the backlog.
                        deadline = now;
                    }
                }
                (callback, stats)
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Stops the device, joins its thread and returns the callback with the run statistics.
    /// Returns `None` if the device thread panicked.
    pub fn stop(mut self) -> Option<(Box<dyn AudioCallback>, NullStats)> {
        self.stop.store(true, Ordering::Release);
        self.thread.take().and_then(|t| t.join().ok())
    }
}

impl Drop for NullDevice {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU64;

    struct Counter {
        calls: Arc<AtomicU64>,
        last_position: u64,
        frames_seen: u64,
    }

    impl AudioCallback for Counter {
        fn process(&mut self, io: &mut AudioIo<'_>) {
            assert_eq!(io.time.sample_position, self.frames_seen);
            self.last_position = io.time.sample_position;
            self.frames_seen += u64::from(io.frames);
            io.output.fill(0.5);
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn manual_driver_advances_device_position() {
        let calls = Arc::new(AtomicU64::new(0));
        let mut cb = Counter {
            calls: Arc::clone(&calls),
            last_position: 0,
            frames_seen: 0,
        };
        let mut driver = ManualDriver::new(48_000.0, 2, 2, 512);
        for frames in [1usize, 64, 511, 512, 1000] {
            let out = driver.run(&mut cb, frames);
            assert_eq!(out.frames(), frames.min(512));
            assert!(
                out.channel(1)
                    .iter()
                    .all(|s| (*s - 0.5).abs() < f32::EPSILON)
            );
        }
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        assert_eq!(cb.frames_seen, 1 + 64 + 511 + 512 + 512);
    }

    #[test]
    fn null_device_runs_in_real_time() {
        let calls = Arc::new(AtomicU64::new(0));
        let cb = Counter {
            calls: Arc::clone(&calls),
            last_position: 0,
            frames_seen: 0,
        };
        let device = NullDevice::start(
            NullDeviceConfig {
                buffer_frames: 480,
                ..NullDeviceConfig::default()
            },
            Box::new(cb),
        )
        .unwrap();
        // Wait for a number of callbacks, not for a wall-clock time: on a loaded machine the
        // device thread may be scheduled late, and that is not what this test is about.
        let started = Instant::now();
        hyperion_testkit::timing::assert_eventually("five null device callbacks", || {
            calls.load(Ordering::Relaxed) >= 5
        });
        let (_cb, stats) = device.stop().unwrap();
        assert!(stats.callbacks >= 5, "only {} callbacks", stats.callbacks);
        assert_eq!(stats.callbacks, calls.load(Ordering::Relaxed));
        // A 10 ms period paces the callbacks: five of them take at least four periods.
        assert!(started.elapsed() >= Duration::from_millis(40));
        assert!(stats.load_percentile(0.5).is_finite());
    }
}
