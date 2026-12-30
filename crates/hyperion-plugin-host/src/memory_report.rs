//! Periodic memory line in the log.
//!
//! Once a minute the process' private memory is read; when it moved by 32 MB or more since the
//! last line written (or no line was written yet), one line goes to the log:
//!
//! ```text
//! [MEMORY] private 812.441 MB, working set 640.25 MB, sample cache 96 MB
//! ```
//!
//! An idle session stays quiet. The sample cache figure (the decoded audio the app keeps
//! resident) sits next to the process total so a report of high memory use tells cache
//! growth from project data (instrument sample maps, plug-ins). The numbers are written as 1.x
//! wrote them (a double with "0 decimals": the default C++ stream format,
//! [`hyperion_compat::number::decimal_text`]).
//!
//! [`MemoryReport`] is the decision and the text, testable without a clock;
//! [`MemoryReportThread`] runs it once a minute on its own thread and joins it when dropped.

use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use hyperion_compat::number::decimal_text;

use crate::memory::{process_private_bytes, process_working_set_bytes};

/// How often the report looks (1.x: a one-minute timer).
pub const INTERVAL: Duration = Duration::from_secs(60);

/// Smallest change of the private memory, in MB, that writes a new line.
pub const STEP_MB: f64 = 32.0;

const BYTES_PER_MB: f64 = 1024.0 * 1024.0;

/// One reading of the three figures, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// Private commit of the process ([`process_private_bytes`]).
    pub private_bytes: u64,
    /// Working set of the process ([`process_working_set_bytes`]; 0 when unknown).
    pub working_set_bytes: u64,
    /// Bytes of decoded audio the app holds in its sample cache.
    pub sample_cache_bytes: u64,
}

impl Reading {
    /// The process figures now, with the given sample cache size; `None` when the platform
    /// gives no private-memory reading (then no line is ever written, as in 1.x).
    #[must_use]
    pub fn now(sample_cache_bytes: u64) -> Option<Self> {
        Some(Self {
            private_bytes: process_private_bytes()?,
            working_set_bytes: process_working_set_bytes().unwrap_or(0),
            sample_cache_bytes,
        })
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "memory sizes far below 2^52 bytes; shown in MB"
)]
fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / BYTES_PER_MB
}

/// The log line of one reading.
#[must_use]
pub fn line(reading: Reading) -> String {
    format!(
        "[MEMORY] private {} MB, working set {} MB, sample cache {} MB",
        decimal_text(megabytes(reading.private_bytes), 0),
        decimal_text(megabytes(reading.working_set_bytes), 0),
        decimal_text(megabytes(reading.sample_cache_bytes), 0),
    )
}

/// Which readings get a line: the first one, then each that moved the private memory by
/// [`STEP_MB`] or more from the last line written.
#[derive(Debug, Default, Clone)]
pub struct MemoryReport {
    last_logged_private_mb: f64,
}

impl MemoryReport {
    /// A report that has written nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The line to log for `reading`, or `None` when it is too close to the last one (or the
    /// private figure is zero).
    pub fn check(&mut self, reading: Reading) -> Option<String> {
        let private_mb = megabytes(reading.private_bytes);
        if private_mb <= 0.0 || (private_mb - self.last_logged_private_mb).abs() < STEP_MB {
            return None;
        }
        self.last_logged_private_mb = private_mb;
        Some(line(reading))
    }
}

/// [`MemoryReport`] on its own thread: every `interval` it reads the process figures and the
/// sample cache (`sample_cache_bytes`) and hands a due line to `log`. Dropping it stops the
/// thread and joins it (it sleeps on a channel, so the stop is immediate).
#[derive(Debug)]
pub struct MemoryReportThread {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl MemoryReportThread {
    /// Starts the report with the 1.x interval ([`INTERVAL`]).
    ///
    /// # Errors
    /// When the thread cannot be started.
    pub fn start(
        sample_cache_bytes: impl Fn() -> u64 + Send + 'static,
        log: impl Fn(&str) + Send + 'static,
    ) -> std::io::Result<Self> {
        Self::start_every(INTERVAL, sample_cache_bytes, log)
    }

    /// Starts the report with another interval.
    ///
    /// # Errors
    /// When the thread cannot be started.
    pub fn start_every(
        interval: Duration,
        sample_cache_bytes: impl Fn() -> u64 + Send + 'static,
        log: impl Fn(&str) + Send + 'static,
    ) -> std::io::Result<Self> {
        Self::spawn(interval, move || Reading::now(sample_cache_bytes()), log)
    }

    /// The thread itself, with the reading as a parameter (tests give a fixed one).
    fn spawn(
        interval: Duration,
        read: impl Fn() -> Option<Reading> + Send + 'static,
        log: impl Fn(&str) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (stop, stopped) = channel::<()>();
        let thread = std::thread::Builder::new()
            .name("memory-report".to_owned())
            .spawn(move || {
                let mut report = MemoryReport::new();
                // As 1.x's timer: the first look is one interval after the start.
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(interval) {
                    if let Some(text) = read().and_then(|reading| report.check(reading)) {
                        log(&text);
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for MemoryReportThread {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    const MB: u64 = 1024 * 1024;

    fn reading(private_mb: u64) -> Reading {
        Reading {
            private_bytes: private_mb * MB,
            working_set_bytes: 100 * MB,
            sample_cache_bytes: 0,
        }
    }

    #[test]
    fn the_line_reads_as_in_1x() {
        // Whole MB values print without a point; others with up to six significant digits,
        // the default C++ stream format 1.x's "0 decimals" gave.
        let text = line(Reading {
            private_bytes: 812 * MB + MB / 4,
            working_set_bytes: 640 * MB,
            sample_cache_bytes: 0,
        });
        assert_eq!(
            text,
            "[MEMORY] private 812.25 MB, working set 640 MB, sample cache 0 MB"
        );
        let text = line(Reading {
            private_bytes: 1_234_567_890,
            working_set_bytes: 987_654_321,
            sample_cache_bytes: 3 * MB / 2,
        });
        assert_eq!(
            text,
            "[MEMORY] private 1177.38 MB, working set 941.901 MB, sample cache 1.5 MB"
        );
    }

    #[test]
    fn only_moves_of_32_mb_or_more_write_a_line() {
        let mut report = MemoryReport::new();
        assert!(report.check(reading(500)).is_some(), "first reading");
        assert!(report.check(reading(531)).is_none(), "31 MB up");
        assert!(report.check(reading(469)).is_none(), "31 MB down");
        assert!(report.check(reading(532)).is_some(), "32 MB up");
        // Measured from the last line written (532), not from the last reading.
        assert!(report.check(reading(510)).is_none());
        assert!(report.check(reading(500)).is_some(), "32 MB down");
    }

    #[test]
    fn a_first_reading_below_the_step_is_not_logged_and_zero_never_is() {
        // 1.x starts from 0 MB, so a process under 32 MB writes nothing yet.
        let mut report = MemoryReport::new();
        assert!(report.check(reading(31)).is_none());
        assert!(report.check(reading(0)).is_none());
        assert!(report.check(reading(40)).is_some());
    }

    #[test]
    fn the_process_figures_are_read() {
        let now = Reading::now(7).expect("private memory reading on this platform");
        assert!(now.private_bytes > 0);
        assert!(now.working_set_bytes > 0);
        assert_eq!(now.sample_cache_bytes, 7);
    }

    #[test]
    fn the_thread_logs_on_its_interval_and_stops_at_once_when_dropped() {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        // A fixed 500 MB reading: the first look writes a line, the next ones (no move) none.
        let report = MemoryReportThread::spawn(
            Duration::from_millis(20),
            || {
                Some(Reading {
                    sample_cache_bytes: 5 * MB,
                    ..reading(500)
                })
            },
            move |text| sink.lock().unwrap().push(text.to_owned()),
        )
        .unwrap();
        let start = Instant::now();
        while lines.lock().unwrap().is_empty() && start.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Several more intervals: still one line.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            *lines.lock().unwrap(),
            ["[MEMORY] private 500 MB, working set 100 MB, sample cache 5 MB"]
        );

        // Dropping joins the thread without waiting for the interval (60 s here).
        let slow = MemoryReportThread::start(|| 0, |_| {}).unwrap();
        let start = Instant::now();
        drop(slow);
        drop(report);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
