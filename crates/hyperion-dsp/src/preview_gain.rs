//! The level a browser preview plays at: a fixed base gain, trimmed so loud files do not
//! jump out.

/// Peak the preview gain aims for.
pub const TARGET_PEAK: f32 = 0.62;
/// Base gain applied before the peak trim.
pub const BASE_GAIN: f32 = 0.5;

/// Linear gain of a preview for a file whose largest sample is `peak`.
#[must_use]
pub fn preview_gain(peak: f32) -> f32 {
    let trim = if peak > 1e-6 {
        (TARGET_PEAK / peak).min(1.0)
    } else {
        1.0
    };
    BASE_GAIN * trim
}

/// Linear gain for a level in dB.
#[must_use]
pub fn db_to_gain(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_rule_trims_loud_files_and_leaves_quiet_ones() {
        assert!((preview_gain(1.0) - 0.31).abs() < 1e-6);
        assert!((preview_gain(0.62) - 0.5).abs() < 1e-6);
        assert!((preview_gain(0.1) - 0.5).abs() < 1e-6);
        assert!((preview_gain(0.0) - 0.5).abs() < 1e-6);
        assert!((db_to_gain(-30.0) - 0.031_622_78).abs() < 1e-6);
    }
}
