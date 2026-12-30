//! Spectral editing core (offline): the STFT layout, analysis / resynthesis, the document model
//! with its undo history, selections, the tools ([`SpectralModule`], [`ModuleRegistry`]), the
//! render of a tool into an undoable edit or a preview, and spectrogram tiles for the view.
//!
//! Behaviour reference: the 1.x spectral core. Nothing
//! here runs on the audio thread: jobs allocate freely, run on the caller's thread (some with a
//! few more until they return) and take a [`Job`] (cancel flag + progress callback) so the app
//! can run them on its task manager.
//!
//! The streaming [`Stft`](crate::spectral::Stft) has a different layout (latency `N - 1`); the
//! offline layout here pads the signal by `size - hop` so every sample is covered by the full
//! overlap count, and resynthesis divides by the accumulated window energy, which reconstructs
//! an unmodified spectrum exactly for any window and overlap.

pub mod assistant;
pub mod builtin;
pub mod declip;
pub mod demo;
pub mod dialogue;
pub mod dialogue_stem;
pub mod display;
pub mod document;
pub mod enhance;
pub mod hum;
pub mod layers;
pub mod level;
pub mod lpc;
pub mod module;
pub mod noise;
mod noise_level;
pub mod ops;
mod quiet_floor;
pub mod quiet_part;
mod readings;
pub mod recovery;
pub mod render;
pub mod repair;
pub mod restore;
pub mod room;
pub mod selection;
pub mod separation;
pub mod smart;
mod speech;
mod steady_wobble;
pub mod stft;
mod threads;
pub mod timefix;
pub mod utility;
pub mod voice;
mod wind_level;

#[cfg(test)]
mod parity_1x_defaults_tests;
#[cfg(test)]
mod parity_1x_enhance_tests;
#[cfg(test)]
mod parity_1x_left_tests;
#[cfg(test)]
mod parity_1x_tests;

use core::sync::atomic::{AtomicBool, Ordering};

pub use display::{
    FrequencyScale, SpectrogramTile, TileEffort, TileRequest, spectrogram_tile,
    spectrogram_tile_with,
};
pub use document::{
    ChangedSamples, DocumentSnapshot, EditError, HistoryEntry, Planar, SpectralDocument,
};
pub use lpc::{
    ClickFlavour, ClickOptions, ar_extrapolate_fill, compute_lpc, lsar_interpolate, repair_clicks,
};
pub use module::{
    Learned, ModuleCategory, ModuleError, ModuleRegistry, ParamKind, ParamSpec, ParamUnit, Params,
    SpectralModule,
};
pub use noise::{DenoiseOptions, GainRule, LearnError, NoiseProfile, NoiseSource, denoise};
pub use ops::{Region, SpectralMatrix, default_stft_for};
pub use quiet_part::{QuietPart, find_quiet_part, learn_from_quiet_part};
pub use render::{Preview, RenderResult, learn_from_selection, render, render_preview};
pub use repair::{
    InterpolateMethod, RepairDirection, RepairError, RepairMode, RepairOptions, RepairResolution,
    interpolate, spectral_remove, spectral_repair,
};
pub use selection::{MaskRaster, Selection, SelectionKind};
pub use stft::{
    EditWindow, OfflineStft, SpectralBlock, StftLayout, process_blocks, process_frames,
};

/// Gain to dB with a floor (legacy default -160 dB; 0 and below give the floor).
pub fn gain_to_db(gain: f32, floor_db: f32) -> f32 {
    if gain > 0.0 {
        (20.0 * gain.log10()).max(floor_db)
    } else {
        floor_db
    }
}

/// Power to dB with a floor.
pub fn power_to_db(power: f32, floor_db: f32) -> f32 {
    if power > 0.0 {
        (10.0 * power.log10()).max(floor_db)
    } else {
        floor_db
    }
}

/// dB to gain; -159 dB and below is silence (legacy).
pub fn db_to_gain(db: f32) -> f32 {
    if db <= -159.0 {
        0.0
    } else {
        10f32.powf(db * 0.05)
    }
}

/// Hz to mel (`2595 log10(1 + hz / 700)`).
pub fn hz_to_mel(hz: f64) -> f64 {
    2595.0 * (1.0 + hz / 700.0).log10()
}

/// Mel to Hz.
pub fn mel_to_hz(mel: f64) -> f64 {
    700.0 * (10f64.powf(mel / 2595.0) - 1.0)
}

/// `x² (3 - 2x)` of `x` clamped to `0..=1`.
pub fn smooth_step(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Why an offline spectral job stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpectralError {
    /// The job's cancel flag was set.
    Cancelled,
    /// The input channels do not all have the same length.
    ChannelLengthMismatch,
    /// The FFT could not be planned (invalid size).
    Fft(crate::spectral::FftError),
}

impl core::fmt::Display for SpectralError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("spectral job cancelled"),
            Self::ChannelLengthMismatch => f.write_str("input channels differ in length"),
            Self::Fft(e) => write!(f, "spectral FFT: {e}"),
        }
    }
}

impl std::error::Error for SpectralError {}

impl From<crate::spectral::FftError> for SpectralError {
    fn from(e: crate::spectral::FftError) -> Self {
        Self::Fft(e)
    }
}

/// Control of one offline job: an optional cancel flag (checked between chunks) and an optional
/// progress callback receiving `0..=1`.
#[derive(Default)]
pub struct Job<'a> {
    cancel: Option<&'a AtomicBool>,
    progress: Option<&'a mut dyn FnMut(f64)>,
    /// How many threads the parts of this job may use; 0 for as many as fit.
    threads: usize,
}

impl core::fmt::Debug for Job<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Job")
            .field("cancel", &self.cancel.map(|c| c.load(Ordering::Relaxed)))
            .field("progress", &self.progress.is_some())
            .finish()
    }
}

impl<'a> Job<'a> {
    /// A job that cannot be cancelled and reports nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stops the job (with [`SpectralError::Cancelled`]) once `flag` is set.
    #[must_use]
    pub fn with_cancel(mut self, flag: &'a AtomicBool) -> Self {
        self.cancel = Some(flag);
        self
    }

    /// Reports progress `0..=1` to `f`.
    #[must_use]
    pub fn with_progress(mut self, f: &'a mut dyn FnMut(f64)) -> Self {
        self.progress = Some(f);
        self
    }

    /// Whether the cancel flag is set.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
    }

    /// Reports `value` (clamped to `0..=1`).
    ///
    /// # Errors
    /// [`SpectralError::Cancelled`] when the cancel flag is set.
    pub fn report(&mut self, value: f64) -> Result<(), SpectralError> {
        if self.is_cancelled() {
            return Err(SpectralError::Cancelled);
        }
        if let Some(f) = self.progress.as_mut() {
            f(value.clamp(0.0, 1.0));
        }
        Ok(())
    }

    /// Runs `run` with a job that shares this one's cancel flag and maps its `0..=1` progress
    /// onto `from..to` of this one.
    pub(crate) fn scoped<R>(
        &mut self,
        from: f64,
        to: f64,
        run: impl FnOnce(&mut Job<'_>) -> R,
    ) -> R {
        let (cancel, threads) = (self.cancel, self.threads);
        match self.progress.as_mut() {
            Some(f) => {
                let mut mapped = |v: f64| f(from + (to - from) * v);
                let mut job = Job {
                    cancel,
                    progress: Some(&mut mapped),
                    threads,
                };
                run(&mut job)
            }
            None => run(&mut Job {
                cancel,
                progress: None,
                threads,
            }),
        }
    }

    /// A job with the cancel flag and the threads of this one that reports nothing.
    fn silent(&self) -> Job<'a> {
        Job {
            cancel: self.cancel,
            progress: None,
            threads: self.threads,
        }
    }

    /// How many threads the parts of this job may use: unless it was told, half of the
    /// processor's and at most eight.
    fn threads(&self) -> usize {
        if self.threads > 0 {
            return self.threads;
        }
        std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 8))
    }

    /// Fails with [`SpectralError::Cancelled`] when the cancel flag is set.
    ///
    /// # Errors
    /// [`SpectralError::Cancelled`].
    pub fn check(&self) -> Result<(), SpectralError> {
        if self.is_cancelled() {
            Err(SpectralError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_helpers_follow_the_legacy_formulas() {
        assert_eq!(smooth_step(0.5), 0.5);
        assert_eq!(smooth_step(-1.0), 0.0);
        assert_eq!(smooth_step(2.0), 1.0);
        assert_eq!(db_to_gain(-159.0), 0.0);
        assert!((db_to_gain(-6.0) - 0.501_187).abs() < 1e-6);
        assert_eq!(gain_to_db(0.0, -160.0), -160.0);
        assert!((gain_to_db(0.5, -160.0) + 6.020_6).abs() < 1e-4);
        assert!((power_to_db(0.5, -160.0) + 3.010_3).abs() < 1e-4);
        assert!((mel_to_hz(hz_to_mel(1234.0)) - 1234.0).abs() < 1e-9);
        assert!((hz_to_mel(700.0) - 2595.0 * 2f64.log10()).abs() < 1e-9);
    }

    #[test]
    fn job_reports_clamped_progress_and_stops_on_cancel() {
        let flag = AtomicBool::new(false);
        let mut seen = Vec::new();
        let mut record = |v: f64| seen.push(v);
        {
            let mut job = Job::new().with_cancel(&flag).with_progress(&mut record);
            job.report(0.5).unwrap();
            job.report(2.0).unwrap();
            flag.store(true, Ordering::Relaxed);
            assert_eq!(job.report(0.7), Err(SpectralError::Cancelled));
            assert_eq!(job.check(), Err(SpectralError::Cancelled));
        }
        assert_eq!(seen, vec![0.5, 1.0]);
        assert!(Job::new().check().is_ok());
    }
}
