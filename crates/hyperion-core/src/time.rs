//! Timeline and musical time units. The tempo map itself lives in `hyperion-engine`.

use core::ops::{Add, AddAssign, Sub};

/// Absolute timeline position in frames at the engine sample rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SampleTime(pub i64);

impl SampleTime {
    /// Timeline origin.
    pub const ZERO: Self = Self(0);

    /// Seconds at `sample_rate`.
    pub fn to_seconds(self, sample_rate: f64) -> f64 {
        self.0 as f64 / sample_rate
    }
}

impl Add<i64> for SampleTime {
    type Output = Self;
    fn add(self, rhs: i64) -> Self {
        Self(self.0 + rhs)
    }
}

impl AddAssign<i64> for SampleTime {
    fn add_assign(&mut self, rhs: i64) {
        self.0 += rhs;
    }
}

impl Sub for SampleTime {
    type Output = i64;
    fn sub(self, rhs: Self) -> i64 {
        self.0 - rhs.0
    }
}

/// Musical position in quarter-note beats.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Default)]
pub struct Beats(pub f64);

/// Tempo in quarter notes per minute.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Tempo(pub f64);

impl Tempo {
    /// Frames per quarter note at `sample_rate`.
    pub fn frames_per_beat(self, sample_rate: f64) -> f64 {
        sample_rate * 60.0 / self.0
    }
}

impl Default for Tempo {
    fn default() -> Self {
        Self(120.0)
    }
}

/// Time signature `numerator / denominator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeSignature {
    /// Beats per bar.
    pub numerator: u16,
    /// Beat unit (4 = quarter note).
    pub denominator: u16,
}

impl TimeSignature {
    /// 4/4.
    pub const COMMON: Self = Self {
        numerator: 4,
        denominator: 4,
    };

    /// Quarter notes per bar (6/8 -> 3.0).
    pub fn quarters_per_bar(self) -> f64 {
        f64::from(self.numerator) * 4.0 / f64::from(self.denominator.max(1))
    }
}

impl Default for TimeSignature {
    fn default() -> Self {
        Self::COMMON
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions() {
        assert!((Tempo(120.0).frames_per_beat(48_000.0) - 24_000.0).abs() < 1e-9);
        assert!(
            (TimeSignature {
                numerator: 6,
                denominator: 8
            }
            .quarters_per_bar()
                - 3.0)
                .abs()
                < 1e-12
        );
        assert_eq!(SampleTime(100) - SampleTime(40), 60);
        assert!((SampleTime(96_000).to_seconds(48_000.0) - 2.0).abs() < 1e-12);
    }
}
