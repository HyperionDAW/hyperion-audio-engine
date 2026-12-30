//! The tools that come with the editor, as [`SpectralModule`]s over the processing functions
//! of this module tree (selection gain and isolate, spectral repair and remove, interpolate,
//! click repair). Parameter names, option captions, ranges and defaults are those of
//! the HyperION 1.x editor.

use std::sync::Arc;

use super::Job;
use super::document::Planar;
use super::lpc::{ClickFlavour, ClickOptions, repair_clicks};
use super::module::{ModuleCategory, ModuleError, ParamSpec, ParamUnit, Params, SpectralModule};
use super::ops::{Region, spectral_gain, spectral_isolate};
use super::repair::{
    InterpolateMethod, RepairDirection, RepairMode, RepairOptions, RepairResolution, interpolate,
    spectral_remove, spectral_repair,
};
use super::utility::Summary;

/// Every built-in tool, in listing order.
pub fn all() -> Vec<Arc<dyn SpectralModule>> {
    vec![
        Arc::new(GainTool),
        Arc::new(IsolateTool),
        Arc::new(RepairTool),
        Arc::new(RemoveTool),
        Arc::new(InterpolateTool::default()),
        Arc::new(ClickTool::new(ClickFlavour::Click)),
        Arc::new(ClickTool::new(ClickFlavour::Crackle)),
        Arc::new(ClickTool::new(ClickFlavour::Mouth)),
    ]
}

/// Attenuate / Gain: changes the level of the selected sound.
#[derive(Debug, Clone, Copy, Default)]
pub struct GainTool;

const GAIN_PARAMS: &[ParamSpec] = &[ParamSpec::range(
    "gain",
    "Gain",
    ParamUnit::Db,
    -60.0,
    24.0,
    -12.0,
)];

impl SpectralModule for GainTool {
    fn id(&self) -> &'static str {
        "spectral-gain"
    }
    fn name(&self) -> &'static str {
        "Attenuate / Gain"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Selection
    }
    fn params(&self) -> &'static [ParamSpec] {
        GAIN_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.1
    }
    fn applies_mask(&self) -> bool {
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        spectral_gain(audio, region, p.get("gain") as f32, job)?;
        Ok(())
    }
}

/// Isolate Selection: keeps the selected sound, lowers everything else in its time range.
#[derive(Debug, Clone, Copy, Default)]
pub struct IsolateTool;

const ISOLATE_PARAMS: &[ParamSpec] = &[
    ParamSpec::range(
        "background",
        "Keep background",
        ParamUnit::Db,
        -100.0,
        0.0,
        -100.0,
    ),
    ParamSpec::choice(
        "outside",
        "Outside selection time",
        &["Keep unchanged", "Silence"],
        0,
    ),
];

impl SpectralModule for IsolateTool {
    fn id(&self) -> &'static str {
        "spectral-isolate"
    }
    fn name(&self) -> &'static str {
        "Isolate Selection"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Selection
    }
    fn params(&self) -> &'static [ParamSpec] {
        ISOLATE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.1
    }
    fn applies_mask(&self) -> bool {
        true
    }
    fn needs_selection(&self) -> bool {
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        spectral_isolate(
            audio,
            region,
            p.get("background") as f32,
            p.choice("outside") == 1,
            job,
        )?;
        Ok(())
    }
}

/// Spectral Repair: rebuilds the selected area from the sound around it.
#[derive(Debug, Clone, Copy, Default)]
pub struct RepairTool;

const REPAIR_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice(
        "mode",
        "Mode",
        &[
            "Attenuate",
            "Replace",
            "Pattern",
            "Partials + Noise",
            "Remove (silence)",
        ],
        0,
    ),
    ParamSpec::choice(
        "direction",
        "Interpolation",
        &["Horizontal (time)", "Vertical (frequency)", "Both"],
        0,
    ),
    ParamSpec::range(
        "strength",
        "Strength",
        ParamUnit::Percent,
        0.0,
        100.0,
        100.0,
    ),
    ParamSpec::range(
        "surround",
        "Surrounding",
        ParamUnit::Seconds,
        0.05,
        4.0,
        0.5,
    ),
    ParamSpec::range(
        "tolerance",
        "Attenuate tolerance",
        ParamUnit::Db,
        0.0,
        18.0,
        1.5,
    ),
    ParamSpec::range(
        "search",
        "Pattern search",
        ParamUnit::Seconds,
        0.25,
        15.0,
        3.0,
    ),
    ParamSpec::choice(
        "resolution",
        "Resolution",
        &[
            "Auto",
            "Fine time (1024)",
            "Balanced (2048)",
            "Fine frequency (4096)",
            "Very fine frequency (8192)",
        ],
        0,
    ),
];

fn repair_options(p: &Params) -> RepairOptions {
    RepairOptions {
        mode: match p.choice("mode") {
            1 => RepairMode::Replace,
            2 => RepairMode::Pattern,
            3 => RepairMode::PartialsNoise,
            4 => RepairMode::Remove,
            _ => RepairMode::Attenuate,
        },
        direction: match p.choice("direction") {
            1 => RepairDirection::Vertical,
            2 => RepairDirection::Both,
            _ => RepairDirection::Horizontal,
        },
        strength: (p.get("strength") * 0.01) as f32,
        surround: p.get("surround"),
        tolerance_db: p.get("tolerance") as f32,
        search: p.get("search"),
        resolution: match p.choice("resolution") {
            1 => RepairResolution::FineTime,
            2 => RepairResolution::Balanced,
            3 => RepairResolution::FineFrequency,
            4 => RepairResolution::VeryFineFrequency,
            _ => RepairResolution::Auto,
        },
    }
}

impl SpectralModule for RepairTool {
    fn id(&self) -> &'static str {
        "spectral-repair"
    }
    fn name(&self) -> &'static str {
        "Spectral Repair"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Selection
    }
    fn params(&self) -> &'static [ParamSpec] {
        REPAIR_PARAMS
    }
    fn context_seconds(&self, p: &Params) -> f64 {
        repair_options(p).context_seconds()
    }
    fn applies_mask(&self) -> bool {
        true
    }
    fn needs_selection(&self) -> bool {
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        spectral_repair(audio, region, &repair_options(p), job)?;
        Ok(())
    }
}

/// Remove Selection: replaces the selected sound with the background around it, or silence.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveTool;

const REMOVE_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice(
        "fill",
        "Fill",
        &["Background from surroundings", "Silence"],
        0,
    ),
    ParamSpec::range(
        "surround",
        "Surrounding",
        ParamUnit::Seconds,
        0.05,
        4.0,
        0.5,
    ),
];

impl SpectralModule for RemoveTool {
    fn id(&self) -> &'static str {
        "spectral-remove"
    }
    fn name(&self) -> &'static str {
        "Remove Selection"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Selection
    }
    fn params(&self) -> &'static [ParamSpec] {
        REMOVE_PARAMS
    }
    fn context_seconds(&self, p: &Params) -> f64 {
        p.get("surround") + 0.2
    }
    fn applies_mask(&self) -> bool {
        true
    }
    fn needs_selection(&self) -> bool {
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        spectral_remove(audio, region, p.choice("fill") == 0, p.get("surround"), job)?;
        Ok(())
    }
}

/// Interpolate: rebuilds a short damaged or missing section from both sides.
#[derive(Debug, Default)]
pub struct InterpolateTool {
    /// Which method the last run used ("Filled with Spectral (Auto)").
    summary: Summary,
}

const INTERPOLATE_PARAMS: &[ParamSpec] = &[ParamSpec::choice(
    "method",
    "Method",
    &["Auto", "Waveform (AR)", "Spectral"],
    0,
)];

impl SpectralModule for InterpolateTool {
    fn id(&self) -> &'static str {
        "interpolate"
    }
    fn name(&self) -> &'static str {
        "Interpolate"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        INTERPOLATE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.6
    }
    fn applies_mask(&self) -> bool {
        true
    }
    fn needs_selection(&self) -> bool {
        true
    }
    fn result_summary(&self) -> Option<String> {
        self.summary.get()
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let method = match p.choice("method") {
            1 => InterpolateMethod::Waveform,
            2 => InterpolateMethod::Spectral,
            _ => InterpolateMethod::Auto,
        };
        self.summary.clear();
        interpolate(audio, region, method, job)?;
        let used = match method.resolved(region.selection) {
            InterpolateMethod::Waveform => "Waveform (AR)",
            _ => "Spectral",
        };
        self.summary.set(if method == InterpolateMethod::Auto {
            format!("Filled with {used} (Auto).")
        } else {
            format!("Filled with {used}.")
        });
        Ok(())
    }
}

/// De-click, De-crackle and Mouth De-click: finds short impulsive damage and rebuilds it.
#[derive(Debug, Clone, Copy)]
pub struct ClickTool {
    flavour: ClickFlavour,
}

const QUALITY: &[&str] = &["Fast", "Standard", "Best"];

const CLICK_PARAMS: &[ParamSpec] = &[
    ParamSpec::range(
        "sensitivity",
        "Sensitivity",
        ParamUnit::None,
        0.0,
        10.0,
        5.0,
    ),
    ParamSpec::range(
        "length",
        "Max click length",
        ParamUnit::Milliseconds,
        0.05,
        20.0,
        2.0,
    ),
    ParamSpec::choice("quality", "Quality", QUALITY, 1),
];

const CRACKLE_PARAMS: &[ParamSpec] = &[
    ParamSpec::range(
        "sensitivity",
        "Sensitivity",
        ParamUnit::None,
        0.0,
        10.0,
        6.5,
    ),
    ParamSpec::range(
        "length",
        "Max click length",
        ParamUnit::Milliseconds,
        0.05,
        20.0,
        0.6,
    ),
    ParamSpec::choice("quality", "Quality", QUALITY, 1),
];

const MOUTH_PARAMS: &[ParamSpec] = &[
    ParamSpec::range(
        "sensitivity",
        "Sensitivity",
        ParamUnit::None,
        0.0,
        10.0,
        5.0,
    ),
    ParamSpec::range(
        "length",
        "Max click length",
        ParamUnit::Milliseconds,
        0.05,
        20.0,
        3.0,
    ),
    ParamSpec::choice("quality", "Quality", QUALITY, 1),
];

impl ClickTool {
    /// The tool for `flavour`.
    pub fn new(flavour: ClickFlavour) -> Self {
        Self { flavour }
    }
}

impl SpectralModule for ClickTool {
    fn id(&self) -> &'static str {
        match self.flavour {
            ClickFlavour::Click => "declick",
            ClickFlavour::Crackle => "decrackle",
            ClickFlavour::Mouth => "mouth-declick",
        }
    }
    fn name(&self) -> &'static str {
        match self.flavour {
            ClickFlavour::Click => "De-click",
            ClickFlavour::Crackle => "De-crackle",
            ClickFlavour::Mouth => "Mouth De-click",
        }
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        match self.flavour {
            ClickFlavour::Click => CLICK_PARAMS,
            ClickFlavour::Crackle => CRACKLE_PARAMS,
            ClickFlavour::Mouth => MOUTH_PARAMS,
        }
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.1
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        p: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let mut o = ClickOptions::for_flavour(self.flavour, p.choice("quality"));
        o.sensitivity = p.get("sensitivity") as f32;
        o.max_length_ms = p.get("length") as f32;
        repair_clicks(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectral_edit::selection::Selection;

    /// Interpolate says which method ran, so Auto is not a mystery.
    #[test]
    fn interpolate_reports_the_method_it_used() {
        let sr = 48_000.0;
        let n = 96_000;
        let tool = InterpolateTool::default();
        for (t1, method, expected) in [
            (1.01, 0.0, "Filled with Waveform (AR) (Auto)."),
            (1.2, 0.0, "Filled with Spectral (Auto)."),
            (1.2, 1.0, "Filled with Waveform (AR)."),
        ] {
            let mut audio: Planar = vec![
                (0..n)
                    .map(|i| (0.3 * (std::f64::consts::TAU * 440.0 * i as f64 / sr).sin()) as f32)
                    .collect(),
            ];
            let sel = Selection::time(1.0, t1);
            let region = Region {
                sample_rate: sr,
                start: 0,
                selection: &sel,
            };
            let mut p = Params::defaults(tool.params());
            p.set(tool.params(), "method", method);
            tool.process(&mut audio, &region, &p, &mut Job::new())
                .expect("interpolate runs");
            assert_eq!(tool.result_summary().as_deref(), Some(expected));
        }
    }
}
