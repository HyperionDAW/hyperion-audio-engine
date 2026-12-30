//! The mixer fader and meter law: unity gain at 75 % of the fader
//! travel, -60 dB at the bottom, a 1.5x (+3.52 dB) ceiling at the top. All math in `f32` as in
//! the legacy code.

/// Lowest fader level in dB (bottom of the travel, 0 position).
pub const MINIMUM_DB: f32 = -60.0;
/// Gain ceiling (1.5x).
pub const MAXIMUM_GAIN: f32 = 1.5;
/// The ceiling in dB (`20 log10 1.5`).
pub const MAXIMUM_DB: f32 = 3.521_825_2;
/// Fader position of unity gain (0 dB).
pub const UNITY_POSITION: f32 = 0.75;

/// dB -> fader position 0..=1.
#[must_use]
pub fn db_to_fader(db: f32) -> f32 {
    if !db.is_finite() {
        return if db > 0.0 { 1.0 } else { 0.0 };
    }
    let p = if db <= 0.0 {
        (db - MINIMUM_DB) / -MINIMUM_DB * UNITY_POSITION
    } else {
        UNITY_POSITION + db / MAXIMUM_DB * (1.0 - UNITY_POSITION)
    };
    p.clamp(0.0, 1.0)
}

/// Linear gain -> fader position 0..=1 (0 or less is the bottom).
#[must_use]
pub fn gain_to_fader(gain: f32) -> f32 {
    if gain > 0.0 {
        db_to_fader(20.0 * gain.log10())
    } else {
        0.0
    }
}

/// Fader position -> linear gain (0 at the bottom, at most [`MAXIMUM_GAIN`]).
#[must_use]
pub fn fader_to_gain(position: f32) -> f32 {
    if !position.is_finite() || position <= 0.0 {
        return 0.0;
    }
    let position = position.min(1.0);
    let db = if position <= UNITY_POSITION {
        MINIMUM_DB + position / UNITY_POSITION * -MINIMUM_DB
    } else {
        (position - UNITY_POSITION) / (1.0 - UNITY_POSITION) * MAXIMUM_DB
    };
    MAXIMUM_GAIN.min(10.0f32.powf(db / 20.0))
}

/// Peak gain -> meter position 0..=1 over -60..+6 dBFS.
#[must_use]
pub fn peak_to_meter(gain: f32) -> f32 {
    if !gain.is_finite() || gain <= 0.0 {
        return 0.0;
    }
    ((20.0 * gain.log10() - MINIMUM_DB) / (6.0 - MINIMUM_DB)).clamp(0.0, 1.0)
}

/// Nearest integer, halves to even, saturating (the legacy rounding of this value).
#[must_use]
pub(crate) fn round_half_even(v: f32) -> i32 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "`as` saturates; callers clamp the result"
    )]
    let r = f64::from(v).round_ties_even() as i32;
    r
}
