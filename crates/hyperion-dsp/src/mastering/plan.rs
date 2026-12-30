//! Mastering plan: gentle, bounded tone and dynamics corrections from a measured
//! mix.
//!
//! Loudness is not planned here. It is solved afterwards by measuring rendered passes and
//! moving the drive.
//!
//! The drive comes first from the chain's input gain (±18 dB). Once that is at +18 dB, the
//! limiter drive macro adds up to 7 dB more (0..1). A very dynamic mix needs both to get loud.

use super::measure::{BAND_COUNT, Measurement};

/// Input gain range of the chain, ±dB.
pub const MAX_INPUT_DRIVE_DB: f32 = 18.0;
/// Limiter drive range in dB (MasterLab `driveRange` for maximizer style 0).
pub const LIMITER_DRIVE_RANGE_DB: f32 = 7.0;
/// Largest total drive, dB.
pub const MAX_DRIVE_DB: f32 = MAX_INPUT_DRIVE_DB + LIMITER_DRIVE_RANGE_DB;

/// Balanced reference profile (MasterLab "Streaming Safe Master" balance), band power shares.
pub const NEUTRAL_PROFILE: [f32; BAND_COUNT] = [0.32, 0.32, 0.25, 0.11];

/// The settings of one mastering pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    /// Input gain into the chain, dB (±18).
    pub drive_db: f32,
    /// Limiter drive macro `0..=1`, only beyond +18 dB of input gain.
    pub limiter_drive: f32,
    /// Output gain after the limiter, dB.
    pub trim_db: f32,
    /// True-peak ceiling, dBTP.
    pub ceiling_db: f32,
    /// RMS of the programme, dB (sets the glue compressor threshold).
    pub program_rms_db: f32,
    /// EQ gain per band, dB (90 Hz, 480 Hz, 3.4 kHz, 12.5 kHz).
    pub eq_db: [f32; BAND_COUNT],
    /// Glue compressor on.
    pub compressor_on: bool,
    /// Glue compressor ratio (1 when off).
    pub comp_ratio: f32,
    /// The imager follows a reference.
    pub width_changed: bool,
    /// Imager width macro `0..=1` (0.5 = unchanged).
    pub width: f32,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            drive_db: 0.0,
            limiter_drive: 0.0,
            trim_db: 0.0,
            ceiling_db: -1.0,
            program_rms_db: -20.0,
            eq_db: [0.0; BAND_COUNT],
            compressor_on: false,
            comp_ratio: 1.0,
            width_changed: false,
            width: 0.5,
        }
    }
}

impl Plan {
    /// Input gain plus limiter drive, dB.
    #[must_use]
    pub fn total_drive_db(&self) -> f32 {
        self.drive_db + self.limiter_drive * LIMITER_DRIVE_RANGE_DB
    }

    /// Splits a total drive into input gain (±18 dB) and limiter drive (the part above +18 dB,
    /// over 7 dB).
    pub fn set_drive(&mut self, total_db: f32) {
        self.drive_db = total_db.clamp(-MAX_INPUT_DRIVE_DB, MAX_INPUT_DRIVE_DB);
        self.limiter_drive =
            ((total_db - MAX_INPUT_DRIVE_DB) / LIMITER_DRIVE_RANGE_DB).clamp(0.0, 1.0);
    }

    /// Glue compressor threshold, dB: programme RMS plus input drive plus 4 dB, in `-36..=-6`.
    #[must_use]
    pub fn comp_threshold_db(&self) -> f32 {
        (self.program_rms_db + self.drive_db + 4.0).clamp(-36.0, -6.0)
    }
}

/// Tone and dynamics from the mix and an optional reference.
///
/// * EQ: half of each band's deviation from the profile (the reference's bands, else
///   [`NEUTRAL_PROFILE`]), at most ±3 dB. A correction below 0.5 dB stays flat; the rest is
///   rounded to 0.1 dB.
/// * Glue compression only when the crest exceeds 12 dB; ratio `1.3 + (crest - 12) * 0.1` in
///   `1.3..=2`.
/// * Width follows a reference whose correlation differs by more than 0.08:
///   `0.5 + (mix - reference) * 0.5` in `0.4..=0.65`.
/// * The ceiling is clamped to `-6..=-0.1` dBTP.
#[must_use]
pub fn plan_for(mix: &Measurement, reference: Option<&Measurement>, ceiling_db: f32) -> Plan {
    let reference = reference.filter(|r| r.valid);
    let mut plan = Plan {
        ceiling_db: ceiling_db.clamp(-6.0, -0.1),
        program_rms_db: if mix.rms_db.is_finite() {
            mix.rms_db
        } else {
            -20.0
        },
        ..Plan::default()
    };
    let profile = reference.map_or(NEUTRAL_PROFILE, |r| r.bands);
    for band in 0..BAND_COUNT {
        let deviation = 10.0 * (profile[band].max(0.005) / mix.bands[band].max(0.005)).log10();
        let correction = (deviation * 0.5).clamp(-3.0, 3.0);
        plan.eq_db[band] = if correction.abs() >= 0.5 {
            (correction * 10.0).round() / 10.0
        } else {
            0.0
        };
    }
    plan.compressor_on = mix.crest_db > 12.0;
    plan.comp_ratio = if plan.compressor_on {
        (1.3 + (mix.crest_db - 12.0) * 0.1).clamp(1.3, 2.0)
    } else {
        1.0
    };
    if let Some(r) = reference
        && (r.correlation - mix.correlation).abs() > 0.08
    {
        // Lows (< 150 Hz) stay untouched by the imager.
        plan.width_changed = true;
        plan.width = (0.5 + (mix.correlation - r.correlation) * 0.5).clamp(0.4, 0.65);
    }
    plan
}

/// One MasterLab parameter by its identifier, in real units (dB, Hz, ratio, index).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Setting {
    /// MasterLab parameter identifier.
    pub id: &'static str,
    /// Value in the parameter's own units.
    pub value: f32,
}

const fn s(id: &'static str, value: f32) -> Setting {
    Setting { id, value }
}

const fn flag(on: bool) -> f32 {
    if on { 1.0 } else { 0.0 }
}

/// The full MasterLab state for a plan. It is a clean, neutral chain: macros at centre, no
/// saturation, no transient shaping. On top of that come the planned EQ, optional glue
/// compression, optional width, and the true-peak limiter.
#[must_use]
pub fn settings_for(plan: &Plan) -> [Setting; 42] {
    [
        s("bypass", 0.0),
        s("gainMatch", 0.0),
        s("truePeak", 1.0),
        s("eqOn", 1.0),
        s("compressorOn", flag(plan.compressor_on)),
        s("saturationOn", 0.0),
        s("imagerOn", flag(plan.width_changed)),
        s("maximizerOn", 1.0),
        s("inputGain", plan.drive_db),
        s("outputGain", plan.trim_db),
        s("tonal", 0.5),
        s("loudness", plan.limiter_drive),
        s("vocalPresence", 0.5),
        s("bassTightness", 0.5),
        s("widthMatch", plan.width),
        s("dynamicsMatch", 1.0),
        s("clarity", 0.5),
        s("stabilize", 0.0),
        s("warmth", 0.0),
        s("punch", 0.0),
        s("ceiling", plan.ceiling_db),
        s("mix", 1.0),
        s("compThreshold", plan.comp_threshold_db()),
        s("compRatio", plan.comp_ratio),
        s("compAttack", 30.0),
        s("compRelease", 160.0),
        s("limiterRelease", 80.0),
        s("vocalGain", 0.0),
        s("bassGain", 0.0),
        s("instrumentGain", 0.0),
        s("eqLowFreq", 90.0),
        s("eqLowMidFreq", 480.0),
        s("eqPresenceFreq", 3400.0),
        s("eqAirFreq", 12500.0),
        s("eqLowGain", plan.eq_db[0]),
        s("eqLowMidGain", plan.eq_db[1]),
        s("eqPresenceGain", plan.eq_db[2]),
        s("eqAirGain", plan.eq_db[3]),
        s("maximizerStyle", 0.0),
        s("maxCharacter", 0.0),
        s("maxTransient", 0.5),
        s("maxStereoLink", 1.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(bands: [f32; 4], crest: f32, correlation: f32) -> Measurement {
        Measurement {
            valid: true,
            integrated_lufs: -20.0,
            rms_db: -22.0,
            crest_db: crest,
            correlation,
            bands,
            ..Measurement::default()
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn eq_is_half_the_deviation_rounded_and_gated() {
        // 10 log10(0.32/0.5) = -1.938 -> -0.97 -> -1.0; 10 log10(0.32/0.3) = 0.280 -> 0.14 -> 0;
        // 10 log10(0.25/0.15) = 2.218 -> 1.11 -> 1.1; 10 log10(0.11/0.05) = 3.424 -> 1.71 -> 1.7.
        let p = plan_for(&mix([0.5, 0.3, 0.15, 0.05], 10.0, 0.8), None, -1.0);
        assert_eq!(p.eq_db, [-1.0, 0.0, 1.1, 1.7]);
        // A band near zero is floored at 0.005 and the correction capped at +3 dB.
        let p = plan_for(&mix([0.7, 0.29, 0.01, 0.0], 10.0, 0.8), None, -1.0);
        assert_eq!(p.eq_db[3], 3.0);
        assert_eq!(p.eq_db[0], -1.7); // 10 log10(0.32/0.7) = -3.40 -> -1.70
        // A reference replaces the neutral profile.
        let reference = mix([0.5, 0.3, 0.15, 0.05], 8.0, 0.8);
        let p = plan_for(
            &mix([0.5, 0.3, 0.15, 0.05], 8.0, 0.8),
            Some(&reference),
            -1.0,
        );
        assert_eq!(p.eq_db, [0.0; 4]);
        // An invalid reference is ignored.
        let bad = Measurement::default();
        let p = plan_for(&mix([0.5, 0.3, 0.15, 0.05], 8.0, 0.8), Some(&bad), -1.0);
        assert_eq!(p.eq_db, [-1.0, 0.0, 1.1, 1.7]);
    }

    #[test]
    fn glue_width_and_ceiling_follow_the_bounds() {
        let flat = NEUTRAL_PROFILE;
        let p = plan_for(&mix(flat, 12.0, 0.8), None, -1.0);
        assert!(!p.compressor_on);
        assert_eq!(p.comp_ratio, 1.0);
        let p = plan_for(&mix(flat, 15.0, 0.8), None, -1.0);
        assert!(p.compressor_on && close(p.comp_ratio, 1.6));
        let p = plan_for(&mix(flat, 25.0, 0.8), None, -1.0);
        assert_eq!(p.comp_ratio, 2.0);
        // Width: reference 0.9 vs mix 0.5 -> 0.3, clamped to 0.4; reference 0.5 vs mix 0.7 -> 0.6.
        let p = plan_for(&mix(flat, 8.0, 0.5), Some(&mix(flat, 8.0, 0.9)), -1.0);
        assert!(p.width_changed && close(p.width, 0.4));
        let p = plan_for(&mix(flat, 8.0, 0.7), Some(&mix(flat, 8.0, 0.5)), -1.0);
        assert!(p.width_changed && close(p.width, 0.6));
        // Within 0.08: unchanged.
        let p = plan_for(&mix(flat, 8.0, 0.7), Some(&mix(flat, 8.0, 0.65)), -1.0);
        assert!(!p.width_changed && p.width == 0.5);
        assert_eq!(plan_for(&mix(flat, 8.0, 0.7), None, -0.05).ceiling_db, -0.1);
        assert_eq!(plan_for(&mix(flat, 8.0, 0.7), None, -9.0).ceiling_db, -6.0);
        let mut silent = mix(flat, 8.0, 0.7);
        silent.rms_db = f32::NEG_INFINITY;
        assert_eq!(plan_for(&silent, None, -1.0).program_rms_db, -20.0);
    }

    #[test]
    fn drive_splits_between_input_gain_and_limiter_drive() {
        let mut p = Plan::default();
        p.set_drive(20.0);
        assert_eq!(p.drive_db, 18.0);
        assert!(close(p.limiter_drive, 2.0 / 7.0));
        assert!(close(p.total_drive_db(), 20.0));
        p.set_drive(30.0);
        assert_eq!((p.drive_db, p.limiter_drive), (18.0, 1.0));
        assert_eq!(p.total_drive_db(), MAX_DRIVE_DB);
        p.set_drive(-30.0);
        assert_eq!((p.drive_db, p.limiter_drive), (-18.0, 0.0));
        p.set_drive(6.5);
        assert_eq!((p.drive_db, p.limiter_drive), (6.5, 0.0));
    }

    #[test]
    fn settings_carry_the_plan_and_the_fixed_chain() {
        let mut p = plan_for(&mix([0.5, 0.3, 0.15, 0.05], 15.0, 0.8), None, -1.0);
        p.set_drive(4.0);
        p.trim_db = -0.37;
        let settings = settings_for(&p);
        let get = |id: &str| settings.iter().find(|s| s.id == id).map(|s| s.value);
        assert_eq!(get("inputGain"), Some(4.0));
        assert_eq!(get("outputGain"), Some(-0.37));
        assert_eq!(get("compressorOn"), Some(1.0));
        // -22 + 4 + 4 = -14.
        assert_eq!(get("compThreshold"), Some(-14.0));
        assert_eq!(get("eqPresenceGain"), Some(1.1));
        assert_eq!(get("ceiling"), Some(-1.0));
        assert_eq!(get("compAttack"), Some(30.0));
        assert_eq!(get("limiterRelease"), Some(80.0));
        assert_eq!(get("eqAirFreq"), Some(12_500.0));
        assert_eq!(get("imagerOn"), Some(0.0));
        let mut ids: Vec<&str> = settings.iter().map(|s| s.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 42);
        // The threshold clamps at -36..-6.
        p.program_rms_db = -60.0;
        assert_eq!(p.comp_threshold_db(), -36.0);
        p.program_rms_db = 10.0;
        assert_eq!(p.comp_threshold_db(), -6.0);
    }
}
