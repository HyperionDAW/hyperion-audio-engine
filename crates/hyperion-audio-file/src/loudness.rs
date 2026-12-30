//! File-level offline loudness and peak analysis (EBU R128 / BS.1770 / Tech 3342).
//!
//! A thin driver over `hyperion_dsp::meter::LoudnessMeter` (K-weighting, gating, LRA and the
//! 4x true-peak detector live there; nothing is duplicated here). Used by import normalisation,
//! and the export report.

// Sample counts and seconds convert between integer and float domains; magnitudes are bounded by
// file length, so the casts are exact enough.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use hyperion_dsp::meter::{LoudnessMeter, WEIGHTS_5_1, WEIGHTS_STEREO};

use crate::AudioFileError;

/// Result of a loudness analysis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessReport {
    /// Gated integrated loudness, LUFS (`-100` when nothing was measurable).
    pub integrated_lufs: f32,
    /// Loudest 3 s short-term value, LUFS (`-100` when shorter than 3 s of signal).
    pub short_term_max_lufs: f32,
    /// Loudest 400 ms momentary value, LUFS.
    pub momentary_max_lufs: f32,
    /// Loudness range (Tech 3342), LU.
    pub range_lu: f32,
    /// Maximum true peak (oversampled), dBTP.
    pub true_peak_dbtp: f32,
    /// Maximum sample peak, dBFS.
    pub sample_peak_dbfs: f32,
    /// Analysed duration in seconds.
    pub seconds: f64,
}

impl LoudnessReport {
    /// Gain in dB that brings the integrated loudness to `target_lufs`, limited so the true peak
    /// stays at or below `ceiling_dbtp` (`None` = no limit). `0` when unmeasurable.
    pub fn normalise_gain_db(&self, target_lufs: f32, ceiling_dbtp: Option<f32>) -> f32 {
        if self.integrated_lufs <= -99.0 {
            return 0.0;
        }
        let gain = target_lufs - self.integrated_lufs;
        match ceiling_dbtp {
            Some(c) => gain.min(c - self.true_peak_dbtp),
            None => gain,
        }
    }
}

fn weights_for(channels: usize) -> Vec<f64> {
    match channels {
        1 => vec![1.0],
        2 => WEIGHTS_STEREO.to_vec(),
        6 => WEIGHTS_5_1.to_vec(),
        n => vec![1.0; n],
    }
}

/// Streaming analyser; feed planar blocks, then [`finish`](Self::finish).
#[derive(Debug)]
pub struct LoudnessAnalyser {
    meter: LoudnessMeter,
    rate: f64,
    chunk: usize,
    pending: Vec<Vec<f32>>,
    fed: u64,
    short_max: f32,
    momentary_max: f32,
}

impl LoudnessAnalyser {
    /// New analyser for `channels` at `sample_rate`. Allocates.
    pub fn new(sample_rate: f64, channels: usize) -> Self {
        let channels = channels.max(1);
        Self {
            meter: LoudnessMeter::new(sample_rate, &weights_for(channels)),
            rate: sample_rate,
            chunk: ((sample_rate * 0.1) as usize).max(1),
            pending: vec![Vec::new(); channels],
            fed: 0,
            short_max: -100.0,
            momentary_max: -100.0,
        }
    }

    fn drain(&mut self, all: bool) {
        while self.pending[0].len() >= self.chunk || (all && !self.pending[0].is_empty()) {
            let n = self.pending[0].len().min(self.chunk);
            {
                let views: Vec<&[f32]> = self.pending.iter().map(|c| &c[..n]).collect();
                self.meter.process_block(&views);
            }
            for c in &mut self.pending {
                c.drain(..n);
            }
            self.fed += n as u64;
            self.momentary_max = self.momentary_max.max(self.meter.momentary());
            if self.fed as f64 >= self.rate * 3.0 {
                self.short_max = self.short_max.max(self.meter.short_term());
            }
        }
    }

    /// Feeds planar samples (`channels[c][i]`; extra channels are ignored).
    pub fn push(&mut self, channels: &[&[f32]]) {
        let n = channels.iter().map(|c| c.len()).min().unwrap_or(0);
        for (dst, src) in self.pending.iter_mut().zip(channels) {
            dst.extend_from_slice(&src[..n]);
        }
        self.drain(false);
    }

    /// Final report.
    pub fn finish(mut self) -> LoudnessReport {
        self.drain(true);
        LoudnessReport {
            integrated_lufs: self.meter.integrated(),
            short_term_max_lufs: self.short_max,
            momentary_max_lufs: self.momentary_max,
            range_lu: self.meter.range(),
            true_peak_dbtp: self.meter.true_peak_db(),
            sample_peak_dbfs: self.meter.sample_peak_db(),
            seconds: self.fed as f64 / self.rate,
        }
    }
}

/// Analyses planar in-memory audio.
pub fn analyse(channels: &[&[f32]], sample_rate: f64) -> LoudnessReport {
    let mut a = LoudnessAnalyser::new(sample_rate, channels.len());
    a.push(channels);
    a.finish()
}

/// Decodes and analyses a whole file. `Ok(None)` when cancelled.
///
/// # Errors
/// Decoder errors.
pub fn analyse_file(
    path: impl AsRef<Path>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<LoudnessReport>, AudioFileError> {
    let mut dec = crate::open(path)?;
    let info = dec.info().clone();
    let channels = usize::from(info.channels).max(1);
    let mut a = LoudnessAnalyser::new(f64::from(info.sample_rate), channels);
    let mut buf = hyperion_core::AudioBuffer::new(channels, 65_536);
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(None);
        }
        let n = dec.read(&mut buf.view_mut())?;
        if n == 0 {
            break;
        }
        let views: Vec<&[f32]> = (0..channels).map(|c| &buf.channel(c)[..n]).collect();
        a.push(&views);
    }
    Ok(Some(a.finish()))
}

#[cfg(test)]
mod tests;
