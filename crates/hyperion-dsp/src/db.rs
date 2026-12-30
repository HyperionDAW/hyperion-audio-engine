//! Decibels and linear gain, `gain = 10^(dB / 20)`, with a floor: a level at or below the
//! floor is silence (gain `0`), and silence (or any non-positive gain) reads back as the floor
//! itself, so meters and faders never show minus infinity.
//!
//! The legacy app used a floor of **-100 dB** almost everywhere ([`FLOOR_DB`]); many of its call
//! sites pass `-100.0` explicitly, others their own floor. The `f32` and `f64` versions compute
//! the same expressions in their own precision.

/// The usual floor: -100 dB.
pub const FLOOR_DB: f32 = -100.0;

macro_rules! floored_db {
    ($t:ty, $to_gain:ident, $to_db:ident, $at_least:ident) => {
        /// `10^(db / 20)`, or `0` when `db` is at or below `floor_db`.
        #[inline]
        pub fn $to_gain(db: $t, floor_db: $t) -> $t {
            if db > floor_db {
                (10.0 as $t).powf(db * 0.05)
            } else {
                0.0
            }
        }

        /// `20 log10(gain)`, never below `floor_db`; a non-positive gain gives `floor_db`.
        #[inline]
        pub fn $to_db(gain: $t, floor_db: $t) -> $t {
            if gain > 0.0 {
                floor_db.max(gain.log10() * 20.0)
            } else {
                floor_db
            }
        }

        /// `gain`, but at least the gain of `min_db`: keeps a gain from ever reaching zero
        /// (filter designs take its square root or logarithm).
        #[inline]
        pub fn $at_least(gain: $t, min_db: $t) -> $t {
            gain.max((10.0 as $t).powf(min_db * 0.05))
        }
    };
}

floored_db!(
    f32,
    floored_db_to_gain,
    floored_gain_to_db,
    gain_at_least_db
);
floored_db!(
    f64,
    floored_db_to_gain_f64,
    floored_gain_to_db_f64,
    gain_at_least_db_f64
);

/// [`floored_db_to_gain`] with the -100 dB floor.
#[inline]
pub fn db_to_gain(db: f32) -> f32 {
    floored_db_to_gain(db, FLOOR_DB)
}

/// [`floored_gain_to_db`] with the -100 dB floor.
#[inline]
pub fn gain_to_db(gain: f32) -> f32 {
    floored_gain_to_db(gain, FLOOR_DB)
}

/// Power (squared amplitude) to dB as used by the legacy shine detector:
/// `10 * log10(p + 1e-20)`.
#[inline]
pub fn power_to_db(power: f32) -> f32 {
    10.0 * (power + 1.0e-20).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unity_and_floor() {
        assert!((db_to_gain(0.0) - 1.0).abs() < 1e-7);
        assert!((db_to_gain(-6.0) - 0.501_187_2).abs() < 1e-6);
        assert_eq!(db_to_gain(-100.0), 0.0);
        assert_eq!(db_to_gain(-120.0), 0.0);
        assert_eq!(gain_to_db(0.0), -100.0);
        assert_eq!(gain_to_db(-1.0), -100.0);
        assert_eq!(gain_to_db(1.0e-9), -100.0);
        assert!((gain_to_db(0.5) + 6.020_6).abs() < 1e-3);
    }

    #[test]
    fn lower_bound_keeps_gain_positive() {
        let g = gain_at_least_db(0.0, -300.0);
        assert!(g > 0.0 && g < 1e-14);
        assert_eq!(gain_at_least_db(0.5, -300.0), 0.5);
    }

    #[test]
    fn f64_variants_match() {
        assert!((floored_db_to_gain_f64(-20.0, -100.0) - 0.1).abs() < 1e-15);
        assert!((floored_gain_to_db_f64(0.1, -100.0) + 20.0).abs() < 1e-12);
    }
}
