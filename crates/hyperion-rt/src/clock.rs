//! Monotonic host clock shared by audio and MIDI backends, and host-time ↔ sample conversion.
//!
//! [`HostTime`] is nanoseconds on the platform's monotonic counter:
//! * Windows: `QueryPerformanceCounter` (the clock WASAPI, Windows MIDI Services and ETW use).
//! * macOS: `mach_absolute_time` (CoreAudio `mHostTime`, CoreMIDI timestamps).
//! * Linux and other Unix: `clock_gettime(CLOCK_MONOTONIC)` (ALSA, PipeWire).
//!
//! Backend timestamps in the native unit convert with [`HostTime::from_native_ticks`]. Reading the
//! clock is RT-safe: no allocation, no lock, user-mode counter read on current systems.
//!
//! [`ClockAnchor`] maps host time to the engine's sample timeline for one block, e.g. to turn a
//! MIDI input timestamp into a sample offset.

use core::ops::{Add, Sub};
use core::time::Duration;

const NANOS_PER_SEC: u64 = 1_000_000_000;

/// A point on the monotonic host clock, in nanoseconds since an unspecified origin (usually
/// boot). Only differences and conversions are meaningful.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct HostTime(u64);

impl HostTime {
    /// The clock origin.
    pub const ZERO: Self = Self(0);

    /// Current time. RT-safe.
    #[inline]
    pub fn now() -> Self {
        Self(imp::now_nanos())
    }

    /// From nanoseconds on this clock (e.g. WASAPI `qpcPosition × 100`).
    #[inline]
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Nanoseconds since the clock origin.
    #[inline]
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// From the platform's native counter unit: QPC ticks (Windows), `mach_absolute_time` ticks
    /// (macOS) or nanoseconds (Linux).
    #[inline]
    pub fn from_native_ticks(ticks: u64) -> Self {
        Self(imp::ticks_to_nanos(ticks))
    }

    /// To the platform's native counter unit (inverse of [`from_native_ticks`](Self::from_native_ticks),
    /// up to rounding).
    #[inline]
    pub fn to_native_ticks(self) -> u64 {
        imp::nanos_to_ticks(self.0)
    }

    /// Signed nanoseconds from `earlier` to `self` (negative if `earlier` is later).
    #[inline]
    pub fn nanos_since(self, earlier: Self) -> i64 {
        self.0.wrapping_sub(earlier.0).cast_signed()
    }

    /// Time elapsed since `earlier`, zero if `earlier` is later.
    #[inline]
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// Time elapsed since `self` (zero if `self` is in the future). RT-safe.
    #[inline]
    pub fn elapsed(self) -> Duration {
        Self::now().saturating_duration_since(self)
    }

    /// `self` shifted by `nanos` (may be negative), saturating at the clock range.
    #[inline]
    pub fn offset_nanos(self, nanos: i64) -> Self {
        Self(self.0.saturating_add_signed(nanos))
    }
}

impl Add<Duration> for HostTime {
    type Output = Self;
    #[inline]
    fn add(self, rhs: Duration) -> Self {
        Self(self.0.saturating_add(duration_nanos(rhs)))
    }
}

impl Sub<Duration> for HostTime {
    type Output = Self;
    #[inline]
    fn sub(self, rhs: Duration) -> Self {
        Self(self.0.saturating_sub(duration_nanos(rhs)))
    }
}

#[inline]
fn duration_nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Nanoseconds → frames (fractional) at `sample_rate`.
#[inline]
pub fn nanos_to_frames(nanos: i64, sample_rate: f64) -> f64 {
    nanos as f64 * sample_rate / NANOS_PER_SEC as f64
}

/// Frames → nanoseconds at `sample_rate`, rounded to the nearest nanosecond.
#[inline]
pub fn frames_to_nanos(frames: f64, sample_rate: f64) -> i64 {
    // `as` saturates on overflow and maps NaN to 0, which is the wanted clamping here.
    #[allow(clippy::cast_possible_truncation)]
    let nanos = (frames * NANOS_PER_SEC as f64 / sample_rate).round() as i64;
    nanos
}

/// Associates a host time with a sample position: "frame `frame` of the timeline is at host time
/// `host`". Built per block from the backend's callback timestamp; converts other host times
/// (MIDI input, UI events) to sample positions and back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockAnchor {
    /// Host time of [`frame`](Self::frame).
    pub host: HostTime,
    /// Sample position (engine timeline or device frame counter).
    pub frame: i64,
    /// Frames per second.
    pub sample_rate: f64,
}

impl ClockAnchor {
    /// Creates an anchor.
    #[inline]
    pub const fn new(host: HostTime, frame: i64, sample_rate: f64) -> Self {
        Self {
            host,
            frame,
            sample_rate,
        }
    }

    /// Fractional sample position at host time `t`.
    #[inline]
    pub fn frame_at(&self, t: HostTime) -> f64 {
        self.frame as f64 + nanos_to_frames(t.nanos_since(self.host), self.sample_rate)
    }

    /// Host time of sample position `frame`.
    #[inline]
    pub fn host_at(&self, frame: i64) -> HostTime {
        let frames = frame.saturating_sub(self.frame) as f64;
        self.host
            .offset_nanos(frames_to_nanos(frames, self.sample_rate))
    }

    /// Offset of host time `t` inside a block of `block_len` frames starting at
    /// [`frame`](Self::frame): rounded to the nearest frame and clamped to `0..block_len`
    /// (events from the past land on frame 0, late ones on the last frame). Returns 0 for an
    /// empty block.
    #[inline]
    pub fn offset_in_block(&self, t: HostTime, block_len: u32) -> u32 {
        if block_len == 0 {
            return 0;
        }
        let offset = nanos_to_frames(t.nanos_since(self.host), self.sample_rate).round();
        let last = f64::from(block_len - 1);
        // In range [0, last] after clamping (NaN → 0), so the cast is exact.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let offset = offset.clamp(0.0, last) as u32;
        offset
    }
}

/// Source of host time. Code that schedules by wall clock (MIDI output, timers) takes a `Clock` so
/// tests can drive it with a fake (`hyperion_testkit::clock::FakeClock`).
pub trait Clock: Send + Sync {
    /// Current host time. Implementations used on RT threads must be RT-safe.
    fn now(&self) -> HostTime;
}

/// The real host clock ([`HostTime::now`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[inline]
    fn now(&self) -> HostTime {
        HostTime::now()
    }
}

impl<C: Clock + ?Sized> Clock for &C {
    #[inline]
    fn now(&self) -> HostTime {
        (**self).now()
    }
}

impl<C: Clock + ?Sized> Clock for std::sync::Arc<C> {
    #[inline]
    fn now(&self) -> HostTime {
        (**self).now()
    }
}

#[cfg(windows)]
mod imp {
    use super::NANOS_PER_SEC;
    use core::sync::atomic::{AtomicU64, Ordering};
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };

    /// QPC frequency, cached on first use (constant since boot; a racy duplicate init is benign).
    static FREQUENCY: AtomicU64 = AtomicU64::new(0);

    #[inline]
    fn frequency() -> u64 {
        let cached = FREQUENCY.load(Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        let mut f: i64 = 0;
        // SAFETY: valid out pointer; QueryPerformanceFrequency cannot fail on Windows XP+.
        unsafe { QueryPerformanceFrequency(&mut f) };
        let f = u64::try_from(f).unwrap_or(0).max(1);
        FREQUENCY.store(f, Ordering::Relaxed);
        f
    }

    #[inline]
    pub(super) fn now_nanos() -> u64 {
        let mut t: i64 = 0;
        // SAFETY: valid out pointer; QueryPerformanceCounter cannot fail on Windows XP+.
        unsafe { QueryPerformanceCounter(&mut t) };
        ticks_to_nanos(u64::try_from(t).unwrap_or(0))
    }

    #[inline]
    pub(super) fn ticks_to_nanos(ticks: u64) -> u64 {
        super::scale(ticks, NANOS_PER_SEC, frequency())
    }

    #[inline]
    pub(super) fn nanos_to_ticks(nanos: u64) -> u64 {
        super::scale(nanos, frequency(), NANOS_PER_SEC)
    }
}

#[cfg(target_vendor = "apple")]
mod imp {
    use core::sync::atomic::{AtomicU64, Ordering};

    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    }

    /// `numer << 32 | denom`, cached on first use (constant; a racy duplicate init is benign).
    static TIMEBASE: AtomicU64 = AtomicU64::new(0);

    #[inline]
    fn timebase() -> (u64, u64) {
        let mut packed = TIMEBASE.load(Ordering::Relaxed);
        if packed == 0 {
            let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
            // SAFETY: valid out pointer.
            let rc = unsafe { mach_timebase_info(&mut info) };
            if rc != 0 || info.numer == 0 || info.denom == 0 {
                info = MachTimebaseInfo { numer: 1, denom: 1 };
            }
            packed = (u64::from(info.numer) << 32) | u64::from(info.denom);
            TIMEBASE.store(packed, Ordering::Relaxed);
        }
        (packed >> 32, packed & 0xffff_ffff)
    }

    #[inline]
    pub(super) fn now_nanos() -> u64 {
        // SAFETY: no preconditions.
        ticks_to_nanos(unsafe { mach_absolute_time() })
    }

    #[inline]
    pub(super) fn ticks_to_nanos(ticks: u64) -> u64 {
        let (numer, denom) = timebase();
        super::scale(ticks, numer, denom)
    }

    #[inline]
    pub(super) fn nanos_to_ticks(nanos: u64) -> u64 {
        let (numer, denom) = timebase();
        super::scale(nanos, denom, numer)
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
mod imp {
    use super::NANOS_PER_SEC;

    #[inline]
    pub(super) fn now_nanos() -> u64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: valid out pointer; CLOCK_MONOTONIC is always supported on Linux.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
        let nanos = u64::try_from(ts.tv_nsec).unwrap_or(0);
        secs.saturating_mul(NANOS_PER_SEC).saturating_add(nanos)
    }

    #[inline]
    pub(super) fn ticks_to_nanos(ticks: u64) -> u64 {
        ticks
    }

    #[inline]
    pub(super) fn nanos_to_ticks(nanos: u64) -> u64 {
        nanos
    }
}

/// `value * numer / denom` without intermediate overflow, truncating, saturating at `u64::MAX`.
#[inline]
#[allow(dead_code)] // unused on Linux, where host ticks are nanoseconds
fn scale(value: u64, numer: u64, denom: u64) -> u64 {
    if denom == numer {
        return value;
    }
    // Fast path for exact integer ratios (QPC at 10 MHz: 100 ns per tick).
    if denom != 0 && numer.is_multiple_of(denom) {
        return value.saturating_mul(numer / denom);
    }
    let wide = u128::from(value) * u128::from(numer) / u128::from(denom.max(1));
    u64::try_from(wide).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_monotonic_and_tracks_sleep() {
        let a = HostTime::now();
        let b = HostTime::now();
        assert!(b >= a);
        std::thread::sleep(Duration::from_millis(20));
        let elapsed = a.elapsed();
        assert!(elapsed >= Duration::from_millis(19), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    }

    #[test]
    fn matches_std_instant_rate() {
        let (h0, i0) = (HostTime::now(), std::time::Instant::now());
        std::thread::sleep(Duration::from_millis(50));
        let (h1, i1) = (HostTime::now(), std::time::Instant::now());
        let host = h1.nanos_since(h0) as f64;
        let std = (i1 - i0).as_nanos() as f64;
        assert!(
            (host - std).abs() / std < 0.01,
            "host {host} ns vs std {std} ns"
        );
    }

    #[test]
    fn native_ticks_roundtrip() {
        let now = HostTime::now();
        let back = HostTime::from_native_ticks(now.to_native_ticks());
        assert!(now.nanos_since(back).abs() < 1_000, "{now:?} vs {back:?}");
        assert_eq!(HostTime::from_native_ticks(0), HostTime::ZERO);
    }

    #[test]
    fn system_clock_trait() {
        fn read(c: &dyn Clock) -> HostTime {
            c.now()
        }
        let a = read(&SystemClock);
        let b = read(&std::sync::Arc::new(SystemClock));
        assert!(b >= a);
    }

    #[test]
    fn arithmetic() {
        let t = HostTime::from_nanos(1_000);
        assert_eq!((t + Duration::from_nanos(500)).as_nanos(), 1_500);
        assert_eq!((t - Duration::from_secs(1)).as_nanos(), 0, "saturates");
        assert_eq!(t.offset_nanos(-400).as_nanos(), 600);
        assert_eq!(HostTime::ZERO.nanos_since(t), -1_000);
        assert_eq!(
            t.saturating_duration_since(HostTime::from_nanos(2_000)),
            Duration::ZERO
        );
    }

    #[test]
    fn scale_paths() {
        assert_eq!(scale(7, 100, 1), 700);
        assert_eq!(scale(u64::MAX, 3, 3), u64::MAX);
        assert_eq!(scale(u64::MAX, 125, 3), u64::MAX, "saturates");
        assert_eq!(scale(3_000, 125, 3), 125_000);
        assert_eq!(scale(10_000_000, 1_000_000_000, 24_000_000), 416_666_666);
    }

    #[test]
    fn frame_conversions() {
        assert!((nanos_to_frames(1_000_000_000, 48_000.0) - 48_000.0).abs() < 1e-9);
        assert_eq!(frames_to_nanos(48.0, 48_000.0), 1_000_000);
        assert_eq!(frames_to_nanos(-1.0, 44_100.0), -22_676);
        assert_eq!(frames_to_nanos(f64::NAN, 48_000.0), 0);
    }

    #[test]
    fn anchor_maps_both_ways() {
        let anchor = ClockAnchor::new(HostTime::from_nanos(5_000_000_000), 96_000, 48_000.0);
        let t = HostTime::from_nanos(5_000_000_000 + 1_000_000); // +1 ms = +48 frames
        assert!((anchor.frame_at(t) - 96_048.0).abs() < 1e-9);
        assert_eq!(anchor.host_at(96_048), t);
        assert_eq!(anchor.host_at(96_000 - 48_000).as_nanos(), 4_000_000_000);
        assert_eq!(anchor.offset_in_block(t, 64), 48);
        assert_eq!(
            anchor.offset_in_block(t, 32),
            31,
            "late events clamp to the last frame"
        );
        let early = HostTime::from_nanos(4_999_000_000);
        assert_eq!(
            anchor.offset_in_block(early, 64),
            0,
            "past events clamp to 0"
        );
        assert_eq!(anchor.offset_in_block(t, 0), 0);
        // Rounds to the nearest frame: 0.6 frame → 1.
        let near = HostTime::from_nanos(5_000_000_000 + 12_500);
        assert_eq!(anchor.offset_in_block(near, 64), 1);
    }
}
