//! Limits on what a plug-in reports about itself.
//!
//! Counts, latencies and parameter values come from plug-in code. A garbage count must not make
//! the host loop for minutes or ask for gigabytes (the crash shield cannot contain a failed
//! allocation), and a value that is not a number must not reach automation, the project or the
//! engine. Every limit is far above what plug-ins really report.

/// Longest latency taken from a plug-in, in frames (over 20 s at 192 kHz; the 1.x limit). The
/// engine sizes its delay compensation from it.
pub(crate) const MAX_LATENCY: u32 = 1 << 22;
/// Parameters of one plug-in.
pub(crate) const MAX_PARAMS: u32 = 1 << 20;
/// Audio or event buses (CLAP: ports) in one direction.
pub(crate) const MAX_BUSES: u32 = 1024;
/// Classes (CLAP: plug-ins) of one module.
pub(crate) const MAX_CLASSES: u32 = 1 << 16;
/// Units or program lists of one plug-in.
pub(crate) const MAX_UNITS: u32 = 1 << 16;
/// Programs of one list.
pub(crate) const MAX_PROGRAMS: u32 = 1 << 17;
/// Entries reserved ahead for a reported count; a longer list grows as it is read.
const RESERVED: u32 = 4096;

/// A count a plug-in reported as `int32`, within `0..=limit`.
pub(crate) fn count(reported: i32, limit: u32) -> i32 {
    reported.clamp(0, i32::try_from(limit).unwrap_or(i32::MAX))
}

/// How many entries to reserve for a list of `count`.
pub(crate) fn reserve_for(count: u32) -> usize {
    usize::try_from(count.min(RESERVED)).unwrap_or(0)
}

/// A normalized value a plug-in reported: `None` when it is not a finite number, else within
/// `0.0..=1.0`. Real-time safe.
pub(crate) fn normalized(value: f64) -> Option<f64> {
    value.is_finite().then(|| value.clamp(0.0, 1.0))
}

/// A note velocity a plug-in reported: 0 when it is not a finite number, else within
/// `0.0..=1.0`. Real-time safe.
pub(crate) fn velocity(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Largest sample value a plug-in's output may have (+30 dB).
const SAMPLE_LIMIT: f32 = 32.0;

/// Cleans one channel a plug-in wrote: samples that are not finite numbers become silence, the
/// others stay within [`SAMPLE_LIMIT`]. Real-time safe.
pub(crate) fn sanitize(channel: &mut [f32]) {
    for s in channel {
        *s = if s.is_finite() {
            s.clamp(-SAMPLE_LIMIT, SAMPLE_LIMIT)
        } else {
            0.0
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_finite_and_limited() {
        let mut block = [0.5, -1.5, f32::NAN, f32::INFINITY, 1e9, -1e9];
        sanitize(&mut block);
        assert_eq!(
            block.map(f32::to_bits),
            [0.5_f32, -1.5, 0.0, 0.0, 32.0, -32.0].map(f32::to_bits)
        );
    }

    #[test]
    fn counts_stay_within_the_limit() {
        assert_eq!(count(-1, MAX_BUSES), 0);
        assert_eq!(count(2, MAX_BUSES), 2);
        assert_eq!(count(i32::MAX, MAX_BUSES), 1024);
        assert_eq!(count(i32::MAX, u32::MAX), i32::MAX);
        assert_eq!(reserve_for(3), 3);
        assert_eq!(reserve_for(u32::MAX), 4096);
    }

    #[test]
    fn values_are_finite_and_in_range() {
        assert_eq!(normalized(0.25), Some(0.25));
        assert_eq!(normalized(-3.0), Some(0.0));
        assert_eq!(normalized(7.0), Some(1.0));
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(normalized(bad), None);
        }
        assert!((velocity(0.5) - 0.5).abs() < f32::EPSILON);
        assert!((velocity(9.0) - 1.0).abs() < f32::EPSILON);
        assert!(velocity(f32::NAN).abs() < f32::EPSILON);
        assert!(velocity(f32::INFINITY).abs() < f32::EPSILON);
    }
}
