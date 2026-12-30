//! The contract every tool of the spectral editor follows, and the registry the editor lists
//! them from.
//!
//! A tool ([`SpectralModule`]) describes its parameters ([`ParamSpec`]: range or choice,
//! default, unit) so the editor can build its inspector without knowing the tool, and processes
//! a region of audio that already carries the context the tool asked for
//! ([`SpectralModule::context_seconds`]). [`render`](super::render::render) cuts that region
//! from a document snapshot, runs the tool and blends the result back through the selection.
//!
//! Parameter ranges and defaults follow the legacy editor; the tools themselves live next to
//! their processing code (`builtin` wraps the selection tools, repair and click repair).

use std::sync::Arc;

use super::document::Planar;
use super::ops::Region;
use super::repair::RepairError;
use super::{Job, SpectralError};

/// Where a tool is listed in the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModuleCategory {
    /// Works on the selection only (gain, isolate, spectral repair, remove).
    Selection,
    /// Restoration (noise, clicks, hum, clipping, ...).
    Repair,
    /// Splits a mix into parts.
    Separation,
    /// Level, EQ, time and channel utilities.
    Utility,
}

/// Unit a parameter is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamUnit {
    /// A plain number.
    None,
    /// Decibels.
    Db,
    /// Percent (`0..=100`).
    Percent,
    /// Seconds.
    Seconds,
    /// Milliseconds.
    Milliseconds,
    /// Hertz.
    Hz,
    /// Semitones.
    Semitones,
    /// Cents (hundredths of a semitone).
    Cents,
    /// Degrees of phase.
    Degrees,
    /// Integrated loudness, LUFS.
    Lufs,
    /// Decibels relative to full scale (levels, peaks, true peaks).
    Dbfs,
    /// Decibels per octave.
    DbPerOctave,
}

/// What values a parameter takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamKind {
    /// A number in `min..=max`, moved in steps of `step` (0: continuous).
    Range {
        /// Lowest value.
        min: f64,
        /// Highest value.
        max: f64,
        /// Value of a fresh tool.
        default: f64,
        /// Step of the control (0: continuous).
        step: f64,
    },
    /// One of `options`, stored as its index.
    Choice {
        /// Option labels, in order.
        options: &'static [&'static str],
        /// Index of the default option.
        default: usize,
    },
    /// On or off, stored as 1 or 0.
    Toggle {
        /// Value of a fresh tool.
        default: bool,
    },
}

/// One parameter of a tool.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamSpec {
    /// Stable identifier (saved with presets, used by [`Params`]).
    pub id: &'static str,
    /// Label shown in the inspector.
    pub name: &'static str,
    /// Unit shown next to the value.
    pub unit: ParamUnit,
    /// Values it takes.
    pub kind: ParamKind,
}

impl ParamSpec {
    /// A range parameter.
    pub const fn range(
        id: &'static str,
        name: &'static str,
        unit: ParamUnit,
        min: f64,
        max: f64,
        default: f64,
    ) -> Self {
        Self {
            id,
            name,
            unit,
            kind: ParamKind::Range {
                min,
                max,
                default,
                step: 0.0,
            },
        }
    }

    /// The same range parameter moved in steps of `step` (other kinds unchanged).
    pub const fn with_step(self, step: f64) -> Self {
        match self.kind {
            ParamKind::Range {
                min, max, default, ..
            } => Self {
                kind: ParamKind::Range {
                    min,
                    max,
                    default,
                    step,
                },
                ..self
            },
            _ => self,
        }
    }

    /// A choice parameter.
    pub const fn choice(
        id: &'static str,
        name: &'static str,
        options: &'static [&'static str],
        default: usize,
    ) -> Self {
        Self {
            id,
            name,
            unit: ParamUnit::None,
            kind: ParamKind::Choice { options, default },
        }
    }

    /// An on / off parameter.
    pub const fn toggle(id: &'static str, name: &'static str, default: bool) -> Self {
        Self {
            id,
            name,
            unit: ParamUnit::None,
            kind: ParamKind::Toggle { default },
        }
    }

    /// The value of a fresh tool.
    pub fn default_value(&self) -> f64 {
        match self.kind {
            ParamKind::Range { default, .. } => default,
            ParamKind::Choice { default, .. } => default as f64,
            ParamKind::Toggle { default } => f64::from(u8::from(default)),
        }
    }

    /// `v` brought into the parameter's values: clamped to the range (and snapped to its
    /// step), rounded to a valid choice index, or 0 / 1 for a toggle. A value that is not a
    /// number gives the default.
    pub fn clamp(&self, v: f64) -> f64 {
        if !v.is_finite() {
            return self.default_value();
        }
        match self.kind {
            ParamKind::Range { min, max, step, .. } => {
                let v = v.clamp(min, max);
                if step > 0.0 {
                    let snapped = (min + ((v - min) / step).round() * step).clamp(min, max);
                    // A value already on the grid stays exact (no rounding drift).
                    if (snapped - v).abs() <= 1e-9 * step {
                        v
                    } else {
                        snapped
                    }
                } else {
                    v
                }
            }
            ParamKind::Choice { options, .. } => {
                v.round().clamp(0.0, options.len().saturating_sub(1) as f64)
            }
            ParamKind::Toggle { .. } => {
                if v >= 0.5 {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

/// Parameter values of one tool, by [`ParamSpec::id`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Params {
    values: Vec<(&'static str, f64)>,
}

impl Params {
    /// Every parameter of `specs` at its default.
    pub fn defaults(specs: &[ParamSpec]) -> Self {
        Self {
            values: specs.iter().map(|s| (s.id, s.default_value())).collect(),
        }
    }

    /// Value of `id` (0 for an unknown id).
    pub fn get(&self, id: &str) -> f64 {
        self.values
            .iter()
            .find(|(k, _)| *k == id)
            .map_or(0.0, |(_, v)| *v)
    }

    /// Value of a choice parameter as an index.
    pub fn choice(&self, id: &str) -> usize {
        let v = self.get(id);
        if v > 0.0 { v.round() as usize } else { 0 }
    }

    /// Value of a toggle.
    pub fn toggle(&self, id: &str) -> bool {
        self.get(id) >= 0.5
    }

    /// Sets `id` to `v` brought into its values ([`ParamSpec::clamp`]). `false` when `specs`
    /// has no such parameter.
    pub fn set(&mut self, specs: &[ParamSpec], id: &str, v: f64) -> bool {
        let Some(spec) = specs.iter().find(|s| s.id == id) else {
            return false;
        };
        let v = spec.clamp(v);
        match self.values.iter_mut().find(|(k, _)| *k == id) {
            Some((_, slot)) => *slot = v,
            None => self.values.push((spec.id, v)),
        }
        true
    }

    /// `(id, value)` pairs, in the order of the specs they were made from.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, f64)> + '_ {
        self.values.iter().copied()
    }
}

/// Why a tool could not process.
#[derive(Debug)]
pub enum ModuleError {
    /// Cancelled, or an STFT error.
    Spectral(SpectralError),
    /// A repair could not run (with the reason the user sees).
    Repair(RepairError),
    /// The tool works on a selection and none was given.
    NeedsSelection,
    /// There is no audio in the range.
    EmptyAudio,
    /// The tool needs something learned first (a noise profile).
    NeedsLearning,
    /// Too little audio to learn from.
    LearnTooShort,
    /// The tool has nothing to learn.
    CannotLearn,
    /// Hum detection found no hum.
    NoHumFound,
    /// No free decay to measure a reverb time from.
    NoDecayFound,
    /// The tool cannot work on this audio; the message says why (shown as is).
    Refused(&'static str),
}

impl core::fmt::Display for ModuleError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Spectral(e) => e.fmt(f),
            Self::Repair(e) => e.fmt(f),
            Self::NeedsSelection => f.write_str("select the area to process first"),
            Self::EmptyAudio => f.write_str("there is no audio to process"),
            Self::NeedsLearning => f.write_str("learn the noise from a noise-only selection first"),
            Self::LearnTooShort => f.write_str("select at least 50 ms to learn from"),
            Self::CannotLearn => f.write_str("this tool has nothing to learn"),
            Self::NoHumFound => f.write_str(
                "no steady hum was found, so the audio was left unchanged (to force a notch, \
                 choose 50 Hz or 60 Hz and turn Track harmonics off)",
            ),
            Self::NoDecayFound => f.write_str(
                "no decay to measure; select a passage with clear note endings or pauses",
            ),
            Self::Refused(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ModuleError {}

impl From<SpectralError> for ModuleError {
    fn from(e: SpectralError) -> Self {
        Self::Spectral(e)
    }
}

impl From<super::noise::LearnError> for ModuleError {
    fn from(e: super::noise::LearnError) -> Self {
        match e {
            super::noise::LearnError::TooShort => Self::LearnTooShort,
            super::noise::LearnError::Spectral(e) => Self::Spectral(e),
        }
    }
}

impl From<super::hum::DehumError> for ModuleError {
    fn from(e: super::hum::DehumError) -> Self {
        match e {
            super::hum::DehumError::NoHumFound => Self::NoHumFound,
            super::hum::DehumError::Spectral(e) => Self::Spectral(e),
        }
    }
}

/// What a tool learned ([`SpectralModule::learn`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Learned {
    /// One line for the user ("Measured reverb time: 0.82 s").
    pub summary: String,
    /// Parameter values the editor should take over (the measured reverb time).
    pub suggested: Vec<(&'static str, f64)>,
}

impl From<RepairError> for ModuleError {
    fn from(e: RepairError) -> Self {
        match e {
            RepairError::Spectral(e) => Self::Spectral(e),
            other => Self::Repair(other),
        }
    }
}

/// Context a tool gets around the selection unless it asks otherwise (seconds).
pub const DEFAULT_CONTEXT_SECONDS: f64 = 0.5;

/// A tool of the spectral editor.
pub trait SpectralModule: Send + Sync {
    /// Stable identifier ("spectral-gain").
    fn id(&self) -> &'static str;

    /// Name shown in the editor and in the undo history.
    fn name(&self) -> &'static str;

    /// Where it is listed.
    fn category(&self) -> ModuleCategory;

    /// Its parameters.
    fn params(&self) -> &'static [ParamSpec];

    /// Audio the tool needs on each side of the selection (seconds), for `params`.
    fn context_seconds(&self, params: &Params) -> f64 {
        let _ = params;
        DEFAULT_CONTEXT_SECONDS
    }

    /// The tool weights its own change by the selection (time and frequency). Otherwise the
    /// render blends its output back through the selection.
    fn applies_mask(&self) -> bool {
        false
    }

    /// The tool refuses to run without a selection.
    fn needs_selection(&self) -> bool {
        false
    }

    /// The tool only runs on the whole file (a new sample rate or channel count); the
    /// selection is ignored.
    fn whole_file_only(&self) -> bool {
        false
    }

    /// The tool needs two or more channels.
    fn requires_stereo(&self) -> bool {
        false
    }

    /// Sample rate of the output for input rate `sample_rate` (`None`: unchanged).
    fn output_sample_rate(&self, params: &Params, sample_rate: f64) -> Option<f64> {
        let _ = (params, sample_rate);
        None
    }

    /// One line about the last run ("Phase rotated by 12.0 deg"), `None` when the tool has
    /// nothing to report.
    fn result_summary(&self) -> Option<String> {
        None
    }

    /// The level change (dB) the tool applies at each frequency of `freqs_hz`, written into
    /// `out_db` (same length), for an editor that draws the tool's curve. `false` (and
    /// `out_db` untouched) when the change does not follow from the parameters alone (it
    /// depends on the audio) or the lengths differ. Any thread; allocates nothing.
    fn response_curve_db(
        &self,
        params: &Params,
        sample_rate: f64,
        freqs_hz: &[f64],
        out_db: &mut [f32],
    ) -> bool {
        let _ = (params, sample_rate, freqs_hz, out_db);
        false
    }

    /// Processes `audio` in place: the region `region` describes (sample rate, absolute
    /// start, selection), including the context. A tool may change the length (time edits);
    /// every channel keeps the same length.
    ///
    /// # Errors
    /// Cancellation through `job`, and the tool's own refusals.
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError>;

    /// Label of the learn button (`None`: the tool learns nothing).
    fn learn_label(&self) -> Option<&'static str> {
        None
    }

    /// Whether a render with `p` would refuse until something is learned (Spectral De-noise
    /// on a learned noise model without a profile), so the editor can say so before Render.
    fn needs_learning(&self, p: &Params) -> bool {
        let _ = p;
        false
    }

    /// Learns from `audio` (the selected stretch, all channels) and keeps what it learned
    /// for later renders.
    ///
    /// # Errors
    /// [`ModuleError::CannotLearn`] by default; the tool's own refusals; cancellation.
    fn learn(
        &self,
        audio: &Planar,
        sample_rate: f64,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<Learned, ModuleError> {
        let _ = (audio, sample_rate, params, job);
        Err(ModuleError::CannotLearn)
    }

    /// One line describing what is learned now (`None`: nothing).
    fn learned_summary(&self) -> Option<String> {
        None
    }

    /// Drops what was learned.
    fn forget(&self) {}

    /// What was learned, as bytes to save with the project (`None`: nothing to save).
    fn learned_state(&self) -> Option<Vec<u8>> {
        None
    }

    /// Restores [`learned_state`](Self::learned_state); `false` when the bytes do not fit.
    fn restore_learned_state(&self, bytes: &[u8]) -> bool {
        let _ = bytes;
        false
    }
}

impl core::fmt::Debug for dyn SpectralModule {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpectralModule")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}

/// The tools the editor offers, in listing order.
#[derive(Debug, Clone, Default)]
pub struct ModuleRegistry {
    modules: Vec<Arc<dyn SpectralModule>>,
}

impl ModuleRegistry {
    /// No tools.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Every built-in tool.
    pub fn with_builtin() -> Self {
        let mut r = Self::empty();
        for m in super::builtin::all()
            .into_iter()
            .chain(super::restore::all())
            .chain(super::utility::all())
        {
            r.register(m);
        }
        r
    }

    /// Adds `module`, replacing a tool with the same id in place.
    pub fn register(&mut self, module: Arc<dyn SpectralModule>) {
        match self.modules.iter_mut().find(|m| m.id() == module.id()) {
            Some(slot) => *slot = module,
            None => self.modules.push(module),
        }
    }

    /// The tool with `id`.
    pub fn get(&self, id: &str) -> Option<Arc<dyn SpectralModule>> {
        self.modules.iter().find(|m| m.id() == id).cloned()
    }

    /// Every tool, in listing order.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn SpectralModule>> {
        self.modules.iter()
    }

    /// The tools of `category`, in listing order.
    pub fn in_category(
        &self,
        category: ModuleCategory,
    ) -> impl Iterator<Item = &Arc<dyn SpectralModule>> {
        self.modules
            .iter()
            .filter(move |m| m.category() == category)
    }

    /// Number of tools.
    pub fn len(&self) -> usize {
        self.modules.len()
    }

    /// No tools.
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPECS: &[ParamSpec] = &[
        ParamSpec::range("gain", "Gain", ParamUnit::Db, -60.0, 24.0, -12.0),
        ParamSpec::choice("mode", "Mode", &["A", "B", "C"], 1),
        ParamSpec::toggle("on", "On", true),
    ];

    #[test]
    fn params_start_at_their_defaults_and_clamp_on_set() {
        let mut p = Params::defaults(SPECS);
        assert_eq!(p.get("gain"), -12.0);
        assert_eq!(p.choice("mode"), 1);
        assert!(p.toggle("on"));
        assert_eq!(p.get("missing"), 0.0);

        assert!(p.set(SPECS, "gain", 100.0));
        assert_eq!(p.get("gain"), 24.0);
        assert!(p.set(SPECS, "mode", 7.4));
        assert_eq!(p.choice("mode"), 2);
        assert!(p.set(SPECS, "on", 0.2));
        assert!(!p.toggle("on"));
        assert!(p.set(SPECS, "gain", f64::NAN));
        assert_eq!(p.get("gain"), -12.0);
        assert!(!p.set(SPECS, "missing", 1.0));
        assert_eq!(
            p.iter().map(|(k, _)| k).collect::<Vec<_>>(),
            vec!["gain", "mode", "on"]
        );
    }

    #[test]
    fn a_stepped_range_snaps_to_its_steps() {
        let spec = ParamSpec {
            kind: ParamKind::Range {
                min: 1.0,
                max: 40.0,
                default: 12.0,
                step: 1.0,
            },
            ..ParamSpec::range("h", "Harmonics", ParamUnit::None, 0.0, 0.0, 0.0)
        };
        assert_eq!(spec.clamp(3.6), 4.0);
        assert_eq!(spec.clamp(99.0), 40.0);
    }

    #[test]
    fn the_builtin_registry_lists_every_tool_once_with_valid_defaults() {
        let r = ModuleRegistry::with_builtin();
        let ids: Vec<&str> = r.iter().map(|m| m.id()).collect();
        for id in [
            "spectral-gain",
            "spectral-isolate",
            "spectral-repair",
            "spectral-remove",
            "interpolate",
            "declick",
            "decrackle",
            "mouth-declick",
            "spectral-denoise",
            "voice-denoise",
            "dehum",
            "declip",
            "deess",
            "deplosive",
            "dewind",
            "dereverb",
            "breath-control",
            "enhance",
            "spectral-recovery",
            "wow-flutter",
            "gain",
            "loudness",
            "eq-match",
            "time-pitch",
            "resample",
            "channel-ops",
            "channel-layout",
        ] {
            assert!(ids.contains(&id), "{id} missing");
        }
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len(), "duplicate ids");
        for m in r.iter() {
            for spec in m.params() {
                assert_eq!(
                    spec.clamp(spec.default_value()),
                    spec.default_value(),
                    "{}",
                    spec.id
                );
            }
            assert!(m.context_seconds(&Params::defaults(m.params())) >= 0.0);
        }
        assert_eq!(r.in_category(ModuleCategory::Selection).count(), 4);
        assert!(r.get("spectral-gain").is_some());
        assert!(r.get("nothing").is_none());
    }
}
