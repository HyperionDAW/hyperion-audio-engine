//! RT log ring: RT threads record fixed-size [`LogRecord`]s (static message + up to four plain
//! values + host time) into a wait-free queue; a non-RT thread drains and formats them.
//! Recording never allocates, locks or formats; when the ring is full the record is dropped and
//! counted.
//!
//! One [`RtLogger`] per RT thread (it is single-producer). A [`LogHub`] owned by a non-RT thread
//! hands out loggers and drains all of them.
//!
//! ```
//! use hyperion_rt::log::{LogHub, LogLevel};
//! use hyperion_rt::rt_log;
//!
//! let mut hub = LogHub::new(256);
//! let mut logger = hub.logger(); // move to the audio thread
//! rt_log!(logger, LogLevel::Warn, "xrun: {} frames late on device {}", 64u32, "JACK");
//! let lines: Vec<String> = hub.drain().map(|r| r.to_string()).collect();
//! assert_eq!(lines, ["WARN xrun: 64 frames late on device JACK"]);
//! ```

use crate::clock::HostTime;
use crate::spsc;
use core::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum values per record.
pub const MAX_VALUES: usize = 4;

/// Severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    /// Very verbose diagnostics.
    Trace,
    /// Diagnostics.
    Debug,
    /// Normal events.
    Info,
    /// Recoverable problems (xrun, late event).
    Warn,
    /// Failures.
    Error,
}

impl LogLevel {
    /// Upper-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// A plain, `Copy` value carried by a record.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum LogValue {
    /// No value.
    #[default]
    None,
    /// Signed integer.
    I64(i64),
    /// Unsigned integer.
    U64(u64),
    /// Float.
    F64(f64),
    /// Boolean.
    Bool(bool),
    /// Static string.
    Str(&'static str),
}

macro_rules! log_value_from {
    ($($t:ty => $variant:ident as $wide:ty),* $(,)?) => {$(
        impl From<$t> for LogValue {
            #[inline]
            fn from(v: $t) -> Self {
                Self::$variant(<$wide>::from(v))
            }
        }
    )*};
}

log_value_from!(
    i8 => I64 as i64, i16 => I64 as i64, i32 => I64 as i64, i64 => I64 as i64,
    u8 => U64 as u64, u16 => U64 as u64, u32 => U64 as u64, u64 => U64 as u64,
    f32 => F64 as f64, f64 => F64 as f64, bool => Bool as bool,
);

impl From<usize> for LogValue {
    #[inline]
    fn from(v: usize) -> Self {
        Self::U64(v as u64)
    }
}

impl From<isize> for LogValue {
    #[inline]
    fn from(v: isize) -> Self {
        Self::I64(v as i64)
    }
}

impl From<&'static str> for LogValue {
    #[inline]
    fn from(v: &'static str) -> Self {
        Self::Str(v)
    }
}

impl fmt::Display for LogValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => Ok(()),
            Self::I64(v) => write!(f, "{v}"),
            Self::U64(v) => write!(f, "{v}"),
            Self::F64(v) => write!(f, "{v}"),
            Self::Bool(v) => write!(f, "{v}"),
            Self::Str(v) => f.write_str(v),
        }
    }
}

/// One log entry. `Copy`, fixed size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogRecord {
    /// When it was recorded.
    pub time: HostTime,
    /// Severity.
    pub level: LogLevel,
    /// Static message; each `{}` is replaced by the next value when formatted.
    pub message: &'static str,
    /// Values (unused slots are [`LogValue::None`]).
    pub values: [LogValue; MAX_VALUES],
}

impl fmt::Display for LogRecord {
    /// `LEVEL message` with `{}` placeholders filled in; surplus values are appended.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ", self.level.as_str())?;
        let mut values = self.values.iter().filter(|v| **v != LogValue::None);
        let mut rest = self.message;
        while let Some(pos) = rest.find("{}") {
            f.write_str(&rest[..pos])?;
            match values.next() {
                Some(v) => write!(f, "{v}")?,
                None => f.write_str("{}")?,
            }
            rest = &rest[pos + 2..];
        }
        f.write_str(rest)?;
        for v in values {
            write!(f, " {v}")?;
        }
        Ok(())
    }
}

/// RT side of a log channel. `Send`, single producer.
pub struct RtLogger {
    tx: spsc::Producer<LogRecord>,
    dropped: Arc<AtomicU64>,
    min_level: LogLevel,
}

impl RtLogger {
    /// Records a message. RT-safe: no allocation, no formatting. Values beyond [`MAX_VALUES`] are
    /// ignored. Returns `false` if the record was filtered or dropped (ring full).
    #[inline]
    pub fn log(&mut self, level: LogLevel, message: &'static str, values: &[LogValue]) -> bool {
        if level < self.min_level {
            return false;
        }
        let mut record = LogRecord {
            time: HostTime::now(),
            level,
            message,
            values: [LogValue::None; MAX_VALUES],
        };
        for (slot, v) in record.values.iter_mut().zip(values) {
            *slot = *v;
        }
        if self.tx.push(record).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Records below `level` are discarded at the source.
    pub fn set_min_level(&mut self, level: LogLevel) {
        self.min_level = level;
    }
}

impl fmt::Debug for RtLogger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtLogger")
            .field("min_level", &self.min_level)
            .finish_non_exhaustive()
    }
}

/// Records a message on an [`RtLogger`]: `rt_log!(logger, LogLevel::Warn, "late by {}", n)`.
/// Arguments convert with `LogValue::from`.
#[macro_export]
macro_rules! rt_log {
    ($logger:expr, $level:expr, $msg:literal $(, $arg:expr)* $(,)?) => {
        $logger.log(
            $level,
            $msg,
            &[$($crate::log::LogValue::from($arg)),*],
        )
    };
}

struct Source {
    rx: spsc::Consumer<LogRecord>,
}

/// Non-RT side: creates loggers and drains them all. Owned by one non-RT thread.
pub struct LogHub {
    capacity: usize,
    sources: Vec<Source>,
    dropped: Arc<AtomicU64>,
    scratch: Vec<LogRecord>,
}

impl LogHub {
    /// Hub whose loggers each buffer up to `capacity_per_logger` records.
    pub fn new(capacity_per_logger: usize) -> Self {
        Self {
            capacity: capacity_per_logger.max(1),
            sources: Vec::new(),
            dropped: Arc::new(AtomicU64::new(0)),
            scratch: Vec::new(),
        }
    }

    /// A new logger for one RT thread (allocates its ring). Minimum level: [`LogLevel::Debug`].
    pub fn logger(&mut self) -> RtLogger {
        let (tx, rx) = spsc::channel(self.capacity);
        self.sources.push(Source { rx });
        RtLogger {
            tx,
            dropped: self.dropped.clone(),
            min_level: LogLevel::Debug,
        }
    }

    /// Takes every pending record from all loggers, ordered by time. Loggers that were dropped
    /// are removed once empty.
    pub fn drain(&mut self) -> std::vec::Drain<'_, LogRecord> {
        crate::no_alloc::note_blocking_call();
        self.scratch.clear();
        for source in &mut self.sources {
            self.scratch.extend(source.rx.drain(usize::MAX));
        }
        self.sources
            .retain(|s| !(s.rx.is_abandoned() && s.rx.is_empty()));
        self.scratch.sort_by_key(|r| r.time);
        self.scratch.drain(..)
    }

    /// Records dropped because a ring was full, over all loggers since creation.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Number of live loggers.
    pub fn loggers(&self) -> usize {
        self.sources.len()
    }
}

impl fmt::Debug for LogHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogHub")
            .field("loggers", &self.sources.len())
            .field("dropped", &self.dropped())
            .finish()
    }
}

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;

    #[test]
    fn formats_placeholders_and_extras() {
        let r = LogRecord {
            time: HostTime::ZERO,
            level: LogLevel::Error,
            message: "a {} b {} c",
            values: [
                LogValue::from(1i32),
                LogValue::from(2.5f64),
                LogValue::from(true),
                LogValue::None,
            ],
        };
        assert_eq!(r.to_string(), "ERROR a 1 b 2.5 c true");
        let r = LogRecord {
            message: "missing {} {}",
            values: [
                LogValue::from("x"),
                LogValue::None,
                LogValue::None,
                LogValue::None,
            ],
            ..r
        };
        assert_eq!(r.to_string(), "ERROR missing x {}");
    }

    /// Waits for the host clock to advance, so consecutive records get distinct timestamps
    /// (QPC ticks are 100 ns; equal times keep per-logger drain order).
    fn tick() {
        let t = crate::clock::HostTime::now();
        while crate::clock::HostTime::now() == t {
            core::hint::spin_loop();
        }
    }

    #[test]
    fn drops_when_full_and_merges_by_time() {
        let mut hub = LogHub::new(2);
        let mut a = hub.logger();
        let mut b = hub.logger();
        assert!(rt_log!(a, LogLevel::Info, "a1"));
        tick();
        assert!(rt_log!(b, LogLevel::Info, "b1 {}", 7u8));
        tick();
        assert!(rt_log!(a, LogLevel::Info, "a2"));
        assert!(!rt_log!(a, LogLevel::Info, "a3 dropped"));
        a.set_min_level(LogLevel::Warn);
        assert!(!rt_log!(a, LogLevel::Info, "filtered"));
        assert_eq!(hub.dropped(), 1);
        let msgs: Vec<&str> = hub.drain().map(|r| r.message).collect();
        assert_eq!(msgs, ["a1", "b1 {}", "a2"]);
        drop(b);
        assert_eq!(hub.drain().count(), 0);
        assert_eq!(hub.loggers(), 1, "abandoned, empty logger removed");
    }
}
