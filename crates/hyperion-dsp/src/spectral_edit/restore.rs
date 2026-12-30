//! The repair tools beyond click and gap repair, as [`SpectralModule`]s: Spectral De-noise
//! (with a learned noise profile), Voice De-noise, De-hum, De-clip, De-ess, De-plosive,
//! De-wind, De-reverb (with a measured reverb time) and Breath Control. Parameter ranges and
//! defaults are the legacy editor's.

use std::sync::{Arc, RwLock};

use super::Job;
use super::declip::{DeclipOptions, declip};
use super::document::Planar;
use super::hum::{DehumOptions, dehum};
use super::module::{
    Learned, ModuleCategory, ModuleError, ParamSpec, ParamUnit, Params, SpectralModule,
};
use super::noise::{DenoiseOptions, GainRule, NoiseProfile, NoiseSource, denoise};
use super::ops::{Region, default_stft_for};
use super::room::{DereverbOptions, DewindOptions, dereverb, dewind, estimate_reverb_time};
use super::stft::StftLayout;
use super::voice::{
    BreathOptions, DeessDetection, DeessOptions, DeessShape, DeplosiveOptions, breath_control,
    deess, deplosive,
};

/// Audio on each side of the selection from which the level of the noise is read, in seconds:
/// a note that fills the selection must be seen to start and to end.
const LEVEL_CONTEXT_SECONDS: f64 = 3.0;

/// Every repair tool of this file, in listing order.
pub fn all() -> Vec<Arc<dyn SpectralModule>> {
    vec![
        Arc::new(DenoiseTool::default()),
        Arc::new(VoiceDenoiseTool),
        Arc::new(DehumTool),
        Arc::new(DeclipTool),
        Arc::new(DeessTool),
        Arc::new(DeplosiveTool),
        Arc::new(DewindTool),
        Arc::new(DereverbTool::default()),
        Arc::new(BreathTool),
    ]
}

const fn pct(id: &'static str, name: &'static str, max: f64, default: f64) -> ParamSpec {
    ParamSpec::range(id, name, ParamUnit::Percent, 0.0, max, default).with_step(1.0)
}

fn pct_of(p: &Params, id: &str) -> f32 {
    (p.get(id) * 0.01) as f32
}

// ----------------------------------------------------------------- spectral de-noise

/// Spectral De-noise: broadband noise reduction from a learned profile, an adaptive
/// estimate, or both. The profile is learned from a noise-only selection
/// ([`SpectralModule::learn`]) and saved with the project.
#[derive(Debug, Default)]
pub struct DenoiseTool {
    profile: RwLock<Option<Arc<NoiseProfile>>>,
}

const NOISE_MODEL: &[&str] = &["Learned profile", "Adaptive", "Learned + adaptive"];
/// Captions of [`GainRule`], in its order. A caption can promise more than its rule does:
/// "Standard (MMSE-LSA)" applies the plain Wiener gain `ξ / (1 + ξ)`, not the MMSE-LSA estimator,
/// and "Gentle (Wiener)" its square root.
const ALGORITHM: &[&str] = &[
    "Gentle (Wiener)",
    "Standard (MMSE-LSA)",
    "Aggressive (subtraction)",
    "Surgical (gate)",
];
const DENOISE_QUALITY: &[&str] = &["Fast (2048)", "High (4096)", "Very high (8192)"];

const DENOISE_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice("mode", "Noise model", NOISE_MODEL, 0),
    ParamSpec::choice("algorithm", "Algorithm", ALGORITHM, 1),
    ParamSpec::range("reduction", "Reduction", ParamUnit::Db, 0.0, 60.0, 14.0).with_step(0.5),
    ParamSpec::range("threshold", "Threshold", ParamUnit::Db, -20.0, 20.0, 0.0).with_step(0.1),
    pct("smoothing", "Artifact control", 100.0, 55.0),
    pct("freqSmooth", "Frequency smoothing", 100.0, 30.0),
    pct("whitening", "Whitening", 100.0, 0.0),
    pct("lowScale", "Low band reduction", 200.0, 100.0),
    pct("highScale", "High band reduction", 200.0, 100.0),
    ParamSpec::choice("resolution", "Quality", DENOISE_QUALITY, 1),
];

impl DenoiseTool {
    /// The learned profile, if any.
    pub fn profile(&self) -> Option<Arc<NoiseProfile>> {
        self.profile.read().ok().and_then(|p| p.clone())
    }

    /// Replaces the learned profile.
    pub fn set_profile(&self, profile: Option<NoiseProfile>) {
        if let Ok(mut slot) = self.profile.write() {
            *slot = profile.map(Arc::new);
        }
    }

    fn layout(sample_rate: f64, p: &Params) -> StftLayout {
        let extra = i32::try_from(p.choice("resolution").min(2)).unwrap_or(0);
        default_stft_for(sample_rate, extra)
    }
}

impl SpectralModule for DenoiseTool {
    fn id(&self) -> &'static str {
        "spectral-denoise"
    }
    fn name(&self) -> &'static str {
        "Spectral De-noise"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        DENOISE_PARAMS
    }
    fn context_seconds(&self, p: &Params) -> f64 {
        if p.choice("mode") == 0 {
            0.8
        } else {
            LEVEL_CONTEXT_SECONDS
        }
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let mode = p.choice("mode");
        let profile = self.profile();
        if mode != 1 && profile.is_none() {
            return Err(ModuleError::NeedsLearning);
        }
        let rule = GainRule::from_index(p.choice("algorithm"));
        let o = DenoiseOptions {
            source: match mode {
                0 => NoiseSource::Learned,
                1 => NoiseSource::Adaptive,
                _ => NoiseSource::Blend(0.5),
            },
            rule,
            reduction_db: p.get("reduction") as f32,
            threshold_db: p.get("threshold") as f32,
            smoothing: pct_of(p, "smoothing"),
            freq_smoothing: pct_of(p, "freqSmooth"),
            whitening: pct_of(p, "whitening"),
            low_scale: pct_of(p, "lowScale"),
            high_scale: pct_of(p, "highScale"),
            // The other two rules are there to take everything that is not clear sound.
            keep_quiet: matches!(rule, GainRule::Wiener | GainRule::OmLsa),
            ..DenoiseOptions::default()
        };
        let sr = region.sample_rate;
        let profile = if mode == 1 { None } else { profile };
        denoise(audio, sr, &Self::layout(sr, p), profile.as_deref(), &o, job)?;
        Ok(())
    }
    fn learn_label(&self) -> Option<&'static str> {
        Some("Learn Noise")
    }
    fn needs_learning(&self, p: &Params) -> bool {
        p.choice("mode") != 1 && self.profile().is_none()
    }
    fn learn(
        &self,
        audio: &Planar,
        sample_rate: f64,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<Learned, ModuleError> {
        let profile = NoiseProfile::learn(audio, sample_rate, &Self::layout(sample_rate, p), job)?;
        let summary = format!("Noise profile learned from {:.2} s", profile.seconds);
        self.set_profile(Some(profile));
        Ok(Learned {
            summary,
            suggested: Vec::new(),
        })
    }
    fn learned_summary(&self) -> Option<String> {
        self.profile()
            .map(|p| format!("Noise profile: {:.2} s, FFT {}", p.seconds, p.fft_size))
    }
    fn forget(&self) {
        self.set_profile(None);
    }
    fn learned_state(&self) -> Option<Vec<u8>> {
        self.profile().map(|p| p.to_bytes())
    }
    fn restore_learned_state(&self, bytes: &[u8]) -> bool {
        match NoiseProfile::from_bytes(bytes) {
            Some(p) => {
                self.set_profile(Some(p));
                true
            }
            None => false,
        }
    }
}

// ----------------------------------------------------------------- voice de-noise

/// Voice De-noise: adaptive noise reduction tuned for speech and singing (no learning).
#[derive(Debug, Clone, Copy, Default)]
pub struct VoiceDenoiseTool;

const OPTIMIZE: &[&str] = &["Dialogue", "Singing", "Podcast / broadcast"];

const VOICE_DENOISE_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice("optimize", "Optimize for", OPTIMIZE, 0),
    ParamSpec::range("reduction", "Reduction", ParamUnit::Db, 0.0, 40.0, 12.0).with_step(0.5),
    ParamSpec::range("threshold", "Threshold", ParamUnit::Db, -12.0, 12.0, 0.0).with_step(0.1),
    ParamSpec::range("speed", "Adaptation", ParamUnit::Seconds, 0.3, 6.0, 1.5).with_step(0.05),
    pct("lowScale", "Low reduction", 200.0, 100.0),
    pct("highScale", "High reduction", 200.0, 100.0),
];

impl VoiceDenoiseTool {
    /// The settings of the suppression for the controls `p`, and its analysis for
    /// `sample_rate`.
    pub(super) fn options(p: &Params, sample_rate: f64) -> (DenoiseOptions, StftLayout) {
        let (smoothing, freq_smoothing, extra) = match p.choice("optimize") {
            1 => (0.75, 0.15, 1),
            2 => (0.45, 0.35, 0),
            _ => (0.6, 0.35, 0),
        };
        let o = DenoiseOptions {
            source: NoiseSource::Adaptive,
            rule: GainRule::OmLsa,
            reduction_db: p.get("reduction") as f32,
            threshold_db: p.get("threshold") as f32,
            smoothing,
            freq_smoothing,
            low_scale: pct_of(p, "lowScale"),
            high_scale: pct_of(p, "highScale"),
            keep_quiet: true,
            adaptive_seconds: p.get("speed"),
            adaptive_alpha: 0.6,
            ..DenoiseOptions::default()
        };
        (o, default_stft_for(sample_rate, extra))
    }
}

impl SpectralModule for VoiceDenoiseTool {
    fn id(&self) -> &'static str {
        "voice-denoise"
    }
    fn name(&self) -> &'static str {
        "Voice De-noise"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        VOICE_DENOISE_PARAMS
    }
    fn context_seconds(&self, p: &Params) -> f64 {
        (p.get("speed") + 0.3).max(LEVEL_CONTEXT_SECONDS)
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let (o, layout) = Self::options(p, region.sample_rate);
        denoise(audio, region.sample_rate, &layout, None, &o, job)?;
        Ok(())
    }
}

// ----------------------------------------------------------------- de-hum

/// De-hum: follows mains hum and its harmonics and subtracts them.
#[derive(Debug, Clone, Copy, Default)]
pub struct DehumTool;

const HUM_BASE: &[&str] = &["Auto detect", "50 Hz", "60 Hz", "Custom"];

const DEHUM_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice("base", "Base frequency", HUM_BASE, 0),
    ParamSpec::range(
        "custom",
        "Custom frequency",
        ParamUnit::Hz,
        20.0,
        1000.0,
        50.0,
    )
    .with_step(0.01),
    ParamSpec::range("harmonics", "Harmonics", ParamUnit::None, 1.0, 40.0, 12.0).with_step(1.0),
    ParamSpec::range("depth", "Reduction", ParamUnit::Db, 0.0, 80.0, 40.0).with_step(0.5),
    ParamSpec::range("q", "Filter Q", ParamUnit::None, 5.0, 400.0, 60.0).with_step(1.0),
    pct("slope", "Harmonic slope", 100.0, 0.0),
    ParamSpec::toggle("track", "Track harmonics", true),
    ParamSpec::toggle("oddOnly", "Odd harmonics only", false),
    ParamSpec::toggle("higher", "Higher harmonics too", true),
];

impl SpectralModule for DehumTool {
    fn id(&self) -> &'static str {
        "dehum"
    }
    fn name(&self) -> &'static str {
        "De-hum"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        DEHUM_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        1.0
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = DehumOptions {
            fundamental: match p.choice("base") {
                1 => Some(50.0),
                2 => Some(60.0),
                3 => Some(p.get("custom")),
                _ => None,
            },
            harmonics: p.get("harmonics").round() as u32,
            depth_db: p.get("depth") as f32,
            q: p.get("q") as f32,
            slope: pct_of(p, "slope"),
            track: p.toggle("track"),
            odd_only: p.toggle("oddOnly"),
            higher: p.toggle("higher"),
        };
        dehum(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
}

// ----------------------------------------------------------------- de-clip

/// De-clip: rebuilds clipped peaks.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeclipTool;

const DECLIP_QUALITY: &[&str] = &["Fast", "Standard", "Best"];

const DECLIP_PARAMS: &[ParamSpec] = &[
    ParamSpec::toggle("auto", "Auto threshold", true),
    ParamSpec::range(
        "threshold",
        "Clip threshold",
        ParamUnit::Db,
        -24.0,
        0.0,
        -0.3,
    )
    .with_step(0.05),
    ParamSpec::choice("quality", "Quality", DECLIP_QUALITY, 1),
    ParamSpec::range("makeup", "Output gain", ParamUnit::Db, -18.0, 0.0, -3.0).with_step(0.1),
];

impl SpectralModule for DeclipTool {
    fn id(&self) -> &'static str {
        "declip"
    }
    fn name(&self) -> &'static str {
        "De-clip"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        DECLIP_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.05
    }
    fn process(
        &self,
        audio: &mut Planar,
        _: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = DeclipOptions {
            auto_threshold: p.toggle("auto"),
            threshold_db: p.get("threshold") as f32,
            quality: p.choice("quality"),
            makeup_db: p.get("makeup") as f32,
        };
        declip(audio, &o, job)?;
        Ok(())
    }
}

// ----------------------------------------------------------------- de-ess

/// De-ess: lowers sibilance.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeessTool;

const DEESS_DETECTION: &[&str] = &["Relative to voice", "Absolute level"];
const DEESS_SHAPE: &[&str] = &["Spectral shaping", "Classic (whole band)"];

const DEESS_PARAMS: &[ParamSpec] = &[
    ParamSpec::range("threshold", "Threshold", ParamUnit::Db, -60.0, 10.0, -10.0).with_step(0.5),
    ParamSpec::range("range", "Max reduction", ParamUnit::Db, 0.0, 30.0, 10.0).with_step(0.5),
    ParamSpec::range("cutoff", "Cutoff", ParamUnit::Hz, 2000.0, 12_000.0, 4500.0).with_step(10.0),
    ParamSpec::choice("detection", "Detection", DEESS_DETECTION, 0),
    ParamSpec::choice("shape", "Processing", DEESS_SHAPE, 0),
    ParamSpec::range(
        "speed",
        "Release",
        ParamUnit::Milliseconds,
        10.0,
        300.0,
        60.0,
    )
    .with_step(1.0),
];

impl SpectralModule for DeessTool {
    fn id(&self) -> &'static str {
        "deess"
    }
    fn name(&self) -> &'static str {
        "De-ess"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        DEESS_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.4
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = DeessOptions {
            threshold_db: p.get("threshold") as f32,
            range_db: p.get("range") as f32,
            cutoff_hz: p.get("cutoff"),
            detection: if p.choice("detection") == 1 {
                DeessDetection::Absolute
            } else {
                DeessDetection::RelativeToVoice
            },
            shape: if p.choice("shape") == 1 {
                DeessShape::WholeBand
            } else {
                DeessShape::Spectral
            },
            release_ms: p.get("speed"),
        };
        deess(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
}

// ----------------------------------------------------------------- de-plosive

/// De-plosive: lowers microphone pops.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeplosiveTool;

const DEPLOSIVE_PARAMS: &[ParamSpec] = &[
    ParamSpec::range(
        "sensitivity",
        "Sensitivity",
        ParamUnit::None,
        0.0,
        10.0,
        5.0,
    )
    .with_step(0.1),
    pct("strength", "Strength", 100.0, 80.0),
    ParamSpec::range(
        "cutoff",
        "Frequency limit",
        ParamUnit::Hz,
        60.0,
        600.0,
        200.0,
    )
    .with_step(1.0),
];

impl SpectralModule for DeplosiveTool {
    fn id(&self) -> &'static str {
        "deplosive"
    }
    fn name(&self) -> &'static str {
        "De-plosive"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        DEPLOSIVE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.6
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = DeplosiveOptions {
            sensitivity: p.get("sensitivity") as f32,
            strength: pct_of(p, "strength"),
            cutoff_hz: p.get("cutoff"),
        };
        deplosive(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
}

// ----------------------------------------------------------------- de-wind

/// De-wind: lowers wind rumble.
#[derive(Debug, Clone, Copy, Default)]
pub struct DewindTool;

const DEWIND_PARAMS: &[ParamSpec] = &[
    pct("strength", "Strength", 100.0, 70.0),
    ParamSpec::range(
        "cutoff",
        "Frequency limit",
        ParamUnit::Hz,
        80.0,
        2000.0,
        500.0,
    )
    .with_step(1.0),
    ParamSpec::toggle("protect", "Protect harmonics", true),
    ParamSpec::range("floor", "Max reduction", ParamUnit::Db, 3.0, 40.0, 24.0).with_step(0.5),
];

impl SpectralModule for DewindTool {
    fn id(&self) -> &'static str {
        "dewind"
    }
    fn name(&self) -> &'static str {
        "De-wind"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        DEWIND_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        1.0
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = DewindOptions {
            strength: pct_of(p, "strength"),
            cutoff_hz: p.get("cutoff"),
            protect_harmonics: p.toggle("protect"),
            max_reduction_db: p.get("floor") as f32,
        };
        dewind(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
}

// ----------------------------------------------------------------- de-reverb

/// De-reverb: lowers room reverb. Learning measures the room's reverb time and suggests it
/// for the "t60" parameter (the measurement is not saved with the project).
#[derive(Debug, Default)]
pub struct DereverbTool {
    measured: RwLock<Option<f64>>,
}

const DEREVERB_PARAMS: &[ParamSpec] = &[
    pct("reduction", "Reduction", 100.0, 60.0),
    ParamSpec::range("t60", "Reverb time", ParamUnit::Seconds, 0.1, 8.0, 0.8).with_step(0.01),
    ParamSpec::range(
        "delay",
        "Early reflections",
        ParamUnit::Milliseconds,
        10.0,
        150.0,
        50.0,
    )
    .with_step(1.0),
    ParamSpec::range("floor", "Max reduction", ParamUnit::Db, 3.0, 40.0, 18.0).with_step(0.5),
    pct("smooth", "Tail smoothing", 100.0, 50.0),
    pct("low", "Low band", 200.0, 100.0),
    pct("mid", "Mid band", 200.0, 100.0),
    pct("high", "High band", 200.0, 100.0),
];

impl DereverbTool {
    /// The last measured reverb time, in seconds.
    pub fn measured(&self) -> Option<f64> {
        self.measured.read().ok().and_then(|m| *m)
    }
}

impl SpectralModule for DereverbTool {
    fn id(&self) -> &'static str {
        "dereverb"
    }
    fn name(&self) -> &'static str {
        "De-reverb"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        DEREVERB_PARAMS
    }
    fn context_seconds(&self, p: &Params) -> f64 {
        p.get("t60") + 0.2
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = DereverbOptions {
            reduction: pct_of(p, "reduction"),
            reverb_seconds: p.get("t60"),
            early_ms: p.get("delay"),
            max_reduction_db: p.get("floor") as f32,
            smoothing: pct_of(p, "smooth"),
            low: pct_of(p, "low"),
            mid: pct_of(p, "mid"),
            high: pct_of(p, "high"),
        };
        dereverb(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
    fn learn_label(&self) -> Option<&'static str> {
        Some("Measure Room")
    }
    fn learn(
        &self,
        audio: &Planar,
        sample_rate: f64,
        _: &Params,
        job: &mut Job<'_>,
    ) -> Result<Learned, ModuleError> {
        let t60 =
            estimate_reverb_time(audio, sample_rate, job)?.ok_or(ModuleError::NoDecayFound)?;
        if let Ok(mut m) = self.measured.write() {
            *m = Some(t60);
        }
        Ok(Learned {
            summary: format!("Measured reverb time: {t60:.2} s"),
            suggested: vec![("t60", t60)],
        })
    }
    fn learned_summary(&self) -> Option<String> {
        self.measured().map(|t| format!("Measured T60: {t:.2} s"))
    }
    fn forget(&self) {
        if let Ok(mut m) = self.measured.write() {
            *m = None;
        }
    }
}

// ----------------------------------------------------------------- breath control

/// Breath Control: finds breaths between phrases and lowers them.
#[derive(Debug, Clone, Copy, Default)]
pub struct BreathTool;

const BREATH_PARAMS: &[ParamSpec] = &[
    ParamSpec::range(
        "sensitivity",
        "Sensitivity",
        ParamUnit::None,
        0.0,
        10.0,
        5.0,
    )
    .with_step(0.1),
    ParamSpec::range("gain", "Breath gain", ParamUnit::Db, -60.0, 0.0, -14.0).with_step(0.5),
    ParamSpec::range("fade", "Fade", ParamUnit::Milliseconds, 2.0, 60.0, 15.0).with_step(1.0),
];

impl SpectralModule for BreathTool {
    fn id(&self) -> &'static str {
        "breath-control"
    }
    fn name(&self) -> &'static str {
        "Breath Control"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        BREATH_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.5
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = BreathOptions {
            sensitivity: p.get("sensitivity") as f32,
            gain_db: p.get("gain") as f32,
            fade_ms: p.get("fade"),
        };
        breath_control(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::{DocumentSnapshot, ModuleRegistry, Selection, render};

    const SR: f64 = 48_000.0;

    fn hiss(n: usize, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        (0..n).map(|_| 0.05 * r.next_bipolar()).collect()
    }

    fn snapshot(audio: Planar) -> DocumentSnapshot {
        DocumentSnapshot {
            audio: Arc::new(audio),
            sample_rate: SR,
            revision: 1,
        }
    }

    /// Standard normal values (Box-Muller over the crate's xorshift).
    fn gauss(n: usize, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        let mut unit = move || (f64::from(r.next_u32()) + 1.0) / (f64::from(u32::MAX) + 2.0);
        (0..n)
            .map(|_| {
                let (a, b) = (unit(), unit());
                ((-2.0 * a.ln()).sqrt() * (core::f64::consts::TAU * b).cos()) as f32
            })
            .collect()
    }

    /// The test voice of HyperION 1.x: a pitch gliding by `glide` Hz
    /// around `base_hz` with `vibrato` Hz of vibrato, 12 harmonics, over `from..to` seconds,
    /// with or without syllable gaps.
    struct Voice {
        from: f64,
        to: f64,
        base_hz: f64,
        glide: f64,
        vibrato: f64,
        syllables: bool,
    }

    fn voice(n: usize, v: &Voice) -> Vec<f32> {
        let tau = core::f64::consts::TAU;
        let mut out = vec![0.0f32; n];
        let mut phase = 0.0;
        let end = ((v.to * SR) as usize).min(n);
        for (i, s) in out
            .iter_mut()
            .enumerate()
            .take(end)
            .skip((v.from * SR) as usize)
        {
            let t = i as f64 / SR;
            let f0 =
                v.base_hz + v.glide * (tau * 0.35 * t).sin() + v.vibrato * (tau * 5.5 * t).sin();
            phase += f0 / SR;
            let y: f64 = (1..=12)
                .map(|h| (tau * phase * f64::from(h)).sin() / f64::from(h))
                .sum();
            let syl = if !v.syllables || (t * 4.0).rem_euclid(1.0) < 0.65 {
                1.0
            } else {
                0.05
            };
            *s = (0.12 * y * syl) as f32;
        }
        out
    }

    /// Error of `a` against `reference` over `range`, in dB.
    fn error_db(a: &[f32], reference: &[f32], range: core::ops::Range<usize>) -> f64 {
        let (mut e, mut r) = (0.0f64, 0.0f64);
        for i in range {
            let d = f64::from(a[i]) - f64::from(reference[i]);
            e += d * d;
            r += f64::from(reference[i]) * f64::from(reference[i]);
        }
        10.0 * ((e + 1e-20) / (r + 1e-20)).log10()
    }

    /// Runs the tool `id` with its defaults over the whole file and returns the edited file.
    fn run_whole(id: &str, audio: &[f32]) -> Vec<f32> {
        let reg = ModuleRegistry::with_builtin();
        let tool = reg.get(id).unwrap();
        let p = Params::defaults(tool.params());
        let snap = snapshot(vec![audio.to_vec()]);
        let r = render(
            &snap,
            &Selection::default(),
            tool.as_ref(),
            &p,
            &mut Job::new(),
        )
        .unwrap_or_else(|e| panic!("{id}: {e}"));
        assert_eq!(r.audio[0].len(), r.replaced, "{id} keeps the length");
        let mut out = audio.to_vec();
        out[r.start..r.start + r.replaced].copy_from_slice(&r.audio[0]);
        out
    }

    /// The 1.x checks "de-crackle removes crackle" and "mouth de-click removes lip
    /// smacks": the same fixtures and the same bar (error against the clean signal more than
    /// 6 dB lower after the tool).
    #[test]
    fn decrackle_and_mouth_declick_clear_the_1x_fixtures_by_6_db() {
        let n = (4.0 * SR) as usize;
        let tau = core::f64::consts::TAU;
        let music: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                (0.25 * (tau * 330.0 * t).sin() + 0.12 * (tau * 495.0 * t).sin()) as f32
            })
            .collect();
        let mut r = XorShift32::new(41);
        let mut u = move || (f64::from(r.next_u32()) / f64::from(u32::MAX)) as f32;
        let mut crackle = music.clone();
        for _ in 0..400 {
            let pos = 2000 + (u() * (n - 4000) as f32) as usize;
            let sign = if u() > 0.5 { 1.0 } else { -1.0 };
            crackle[pos] += sign * (0.04 + 0.1 * u());
        }
        let out = run_whole("decrackle", &crackle);
        let (before, after) = (
            error_db(&crackle, &music, 0..n),
            error_db(&out, &music, 0..n),
        );
        eprintln!("de-crackle: {before:.1} -> {after:.1} dB");
        assert!(
            before - after > 6.0,
            "de-crackle {before:.1} -> {after:.1} dB"
        );

        let lips = Voice {
            from: 0.0,
            to: 4.0,
            base_hz: 160.0,
            glide: 50.0,
            vibrato: 3.0,
            syllables: false,
        };
        let mut clean = voice(n, &lips);
        for (v, g) in clean.iter_mut().zip(gauss(n, 43)) {
            *v += 0.001 * g; // microphone noise floor (-60 dBFS)
        }
        let mut mouth = clean.clone();
        for k in 0..30 {
            let pos = 6000 + k * 6000 + (u() * 800.0) as usize;
            for j in 0..4 {
                let s = if j & 1 == 1 { -0.12 } else { 0.15 };
                mouth[pos + j] += s * (1.0 - j as f32 * 0.2);
            }
        }
        let out = run_whole("mouth-declick", &mouth);
        let (before, after) = (error_db(&mouth, &clean, 0..n), error_db(&out, &clean, 0..n));
        eprintln!("mouth de-click: {before:.1} -> {after:.1} dB");
        assert!(
            before - after > 6.0,
            "mouth de-click {before:.1} -> {after:.1} dB"
        );
    }

    /// The 1.x checks "voice de-noise improves SNR" and "voice de-noise follows
    /// changing noise" (noise 9 dB louder and brighter by the end, a fan speeding up): the
    /// error against the clean voice from 1.5 s on drops by more than 6 dB in both.
    #[test]
    fn voice_denoise_improves_snr_on_steady_and_changing_noise_like_1x() {
        let n = (4.0 * SR) as usize;
        let clean = voice(
            n,
            &Voice {
                from: 1.0,
                to: 4.0,
                base_hz: 150.0,
                glide: 60.0,
                vibrato: 4.0,
                syllables: true,
            },
        );
        let tail = (1.5 * SR) as usize..n;
        let steady: Vec<f32> = clean
            .iter()
            .zip(gauss(n, 11))
            .map(|(c, g)| c + 0.03 * g)
            .collect();
        let out = run_whole("voice-denoise", &steady);
        let before = error_db(&steady, &clean, tail.clone());
        let after = error_db(&out, &clean, tail.clone());
        eprintln!("voice de-noise, steady noise: {before:.1} -> {after:.1} dB");
        assert!(before - after > 6.0, "steady {before:.1} -> {after:.1} dB");

        let mut lp = 0.0f32;
        let changing: Vec<f32> = clean
            .iter()
            .zip(gauss(n, 5))
            .enumerate()
            .map(|(i, (c, w))| {
                let k = i as f32 / n as f32;
                lp += (0.2 + 0.6 * k) * (w - lp);
                c + (0.02 + 0.04 * k) * (0.5 * w + lp)
            })
            .collect();
        let out = run_whole("voice-denoise", &changing);
        let before = error_db(&changing, &clean, tail.clone());
        let after = error_db(&out, &clean, tail);
        eprintln!("voice de-noise, changing noise: {before:.1} -> {after:.1} dB");
        assert!(
            before - after > 6.0,
            "changing {before:.1} -> {after:.1} dB"
        );
    }

    #[test]
    fn denoise_needs_a_profile_learns_one_and_keeps_it_as_bytes() {
        let reg = ModuleRegistry::with_builtin();
        let tool = reg.get("spectral-denoise").unwrap();
        assert_eq!(tool.learn_label(), Some("Learn Noise"));
        let p = Params::defaults(tool.params());
        let snap = snapshot(vec![hiss(96_000, 3)]);
        let sel = Selection::time(0.5, 1.5);
        assert!(matches!(
            render(&snap, &sel, tool.as_ref(), &p, &mut Job::new()),
            Err(ModuleError::NeedsLearning)
        ));
        let learned = tool
            .learn(&vec![hiss(24_000, 9)], SR, &p, &mut Job::new())
            .unwrap();
        assert!(learned.summary.contains("0.50 s"), "{}", learned.summary);
        let r = render(&snap, &sel, tool.as_ref(), &p, &mut Job::new()).unwrap();
        let mid = 48_000 - r.start;
        let before: f32 = snap.audio[0][47_000..49_000].iter().map(|v| v * v).sum();
        let after: f32 = r.audio[0][mid - 1_000..mid + 1_000]
            .iter()
            .map(|v| v * v)
            .sum();
        assert!(after < 0.25 * before, "{after} of {before}");

        let saved = tool.learned_state().unwrap();
        tool.forget();
        assert!(tool.learned_summary().is_none());
        assert!(tool.restore_learned_state(&saved));
        assert!(tool.learned_summary().is_some());
        assert!(!tool.restore_learned_state(&saved[..10]));
        assert!(matches!(
            tool.learn(&vec![vec![0.0; 100]], SR, &p, &mut Job::new()),
            Err(ModuleError::LearnTooShort)
        ));
    }

    #[test]
    fn a_short_selection_is_compared_with_the_noise_around_it() {
        // Quiet hiss with a loud rush from 3.0 s to 4.6 s, selected from 3.6 s to 4.0 s.
        let mut x: Vec<f32> = hiss(384_000, 3).iter().map(|v| 0.02 * v).collect();
        for (v, h) in x[144_000..220_800].iter_mut().zip(hiss(76_800, 4)) {
            *v += h;
        }
        let snap = snapshot(vec![x]);
        let tool = DenoiseTool::default();
        let mut p = Params::defaults(tool.params());
        p.set(tool.params(), "mode", 1.0);
        let sel = Selection::time(3.6, 4.0);
        let r = render(&snap, &sel, &tool, &p, &mut Job::new()).unwrap();
        let energy = |v: &[f32]| v.iter().map(|v| v * v).sum::<f32>();
        let kept = energy(&r.audio[0][177_600 - r.start..187_200 - r.start])
            / energy(&snap.audio[0][177_600..187_200]);
        assert!((0.9..1.1).contains(&kept), "{kept}");
    }

    #[test]
    fn dereverb_suggests_the_measured_reverb_time() {
        let tool = DereverbTool::default();
        let mut r = XorShift32::new(1);
        let k = 3.0 * core::f64::consts::LN_10 / 0.5;
        let audio: Planar = vec![
            (0..(3.0 * SR) as usize)
                .map(|i| (0.5 * (-k * (i % 24_000) as f64 / SR).exp()) as f32 * r.next_bipolar())
                .collect(),
        ];
        let learned = tool
            .learn(&audio, SR, &Params::default(), &mut Job::new())
            .unwrap();
        let t60 = learned.suggested[0].1;
        assert_eq!(learned.suggested[0].0, "t60");
        assert!((t60 - 0.5).abs() < 0.1, "{t60}");
        assert_eq!(tool.measured(), Some(t60));
        assert!(matches!(
            tool.learn(
                &vec![vec![0.1; 48_000]],
                SR,
                &Params::default(),
                &mut Job::new()
            ),
            Err(ModuleError::NoDecayFound)
        ));
    }

    #[test]
    fn every_repair_tool_runs_on_a_time_selection() {
        let reg = ModuleRegistry::with_builtin();
        let mut r = XorShift32::new(5);
        let audio: Planar = (0..2)
            .map(|_| {
                (0..96_000)
                    .map(|i| {
                        0.3 * (core::f64::consts::TAU * 1000.0 * i as f64 / SR).sin() as f32
                            + 0.02 * r.next_bipolar()
                    })
                    .collect()
            })
            .collect();
        let snap = snapshot(audio);
        let sel = Selection::time(0.5, 1.2);
        for id in [
            "voice-denoise",
            "declip",
            "deess",
            "deplosive",
            "dewind",
            "dereverb",
            "breath-control",
        ] {
            let tool = reg.get(id).unwrap();
            let p = Params::defaults(tool.params());
            let res = render(&snap, &sel, tool.as_ref(), &p, &mut Job::new());
            let res = res.unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(res.audio.len(), 2, "{id}");
            assert!(res.audio.iter().flatten().all(|v| v.is_finite()), "{id}");
        }
        // De-hum with nothing to find refuses; with 50 Hz chosen it runs.
        let hum = reg.get("dehum").unwrap();
        let mut p = Params::defaults(hum.params());
        assert!(matches!(
            render(&snap, &sel, hum.as_ref(), &p, &mut Job::new()),
            Err(ModuleError::NoHumFound)
        ));
        p.set(hum.params(), "base", 1.0);
        assert!(render(&snap, &sel, hum.as_ref(), &p, &mut Job::new()).is_ok());
    }
}
