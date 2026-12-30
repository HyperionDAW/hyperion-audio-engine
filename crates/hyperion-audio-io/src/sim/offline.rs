//! Synchronous simulated device: the caller drives periods on its own thread.

use super::engine::{CapturedAudio, PeriodEngine};
use super::stream::StreamStats;
use crate::{AudioCallback, AudioIoError, StreamInfo};
use hyperion_rt::HostTime;

/// A simulated device driven synchronously by the caller: no threads, no waiting, deterministic.
/// Host time is on the [`HostTime`] clock like every backend's: the clock reading
/// when the runner was created plus the frame position in nanoseconds
/// (`host_time_ns = origin + position * 1e9 / sample_rate`), so the steps between periods are
/// exact while absolute values compare with `HostTime::now()`.
///
/// Created by [`NullBackend::offline_runner`](crate::NullBackend::offline_runner) or
/// [`FakeBackend::offline_runner`](crate::FakeBackend::offline_runner); the callback is any
/// [`AudioCallback`] and stays inspectable through [`callback`](Self::callback).
pub struct OfflineRunner<C> {
    info: StreamInfo,
    engine: PeriodEngine,
    callback: C,
    stats: StreamStats,
    invalidated: bool,
    /// `HostTime` at creation: host time of position 0.
    host_origin_ns: u64,
}

impl<C: AudioCallback> OfflineRunner<C> {
    pub(crate) fn new(info: StreamInfo, engine: PeriodEngine, callback: C) -> Self {
        Self {
            info,
            engine,
            callback,
            stats: StreamStats::default(),
            invalidated: false,
            host_origin_ns: HostTime::now().as_nanos(),
        }
    }

    /// Configuration the simulated device runs with.
    pub fn info(&self) -> &StreamInfo {
        &self.info
    }

    /// Device frame position of the next period.
    pub fn position(&self) -> u64 {
        self.engine.position()
    }

    /// Runs `periods` periods back to back on the calling thread.
    ///
    /// Returns [`AudioIoError::StreamInvalidated`] if the callback panics (the period's output is
    /// silenced and no further periods run).
    pub fn run(&mut self, periods: u64) -> Result<(), AudioIoError> {
        for _ in 0..periods {
            if self.invalidated {
                return Err(AudioIoError::StreamInvalidated);
            }
            let host_ns = self.host_time_ns();
            let outcome = self.engine.run(&mut self.callback, host_ns);
            self.stats.periods += 1;
            self.stats.frames += u64::from(self.engine.frames());
            self.stats.unwritten_samples += outcome.unwritten;
            self.stats.non_finite_samples += outcome.non_finite;
            self.stats.output_peak = self.stats.output_peak.max(outcome.peak);
            if outcome.panicked {
                self.invalidated = true;
                return Err(AudioIoError::StreamInvalidated);
            }
        }
        Ok(())
    }

    /// Simulates an xrun: `periods` periods pass without a callback; the next callback sees the
    /// position jump with `discontinuity` set.
    pub fn skip(&mut self, periods: u64) {
        if periods == 0 {
            return;
        }
        self.engine.skip(periods * u64::from(self.engine.frames()));
        self.stats.skipped_periods += periods;
        self.stats.xruns += 1;
    }

    /// Counters so far (timing fields stay zero: there is no clock).
    pub fn stats(&self) -> StreamStats {
        self.stats
    }

    /// Captured output (see [`CapturedAudio`]).
    pub fn captured_output(&self) -> CapturedAudio {
        self.engine.captured()
    }

    /// The callback.
    pub fn callback(&self) -> &C {
        &self.callback
    }

    /// The callback, mutably (between periods).
    pub fn callback_mut(&mut self) -> &mut C {
        &mut self.callback
    }

    /// Consumes the runner and returns the callback.
    pub fn into_callback(self) -> C {
        self.callback
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn host_time_ns(&self) -> u64 {
        let offset = self.engine.position() as f64 * 1e9 / f64::from(self.engine.sample_rate());
        self.host_origin_ns.saturating_add(offset as u64)
    }
}

impl<C> core::fmt::Debug for OfflineRunner<C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OfflineRunner")
            .field("info", &self.info)
            .field("position", &self.engine.position())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}
