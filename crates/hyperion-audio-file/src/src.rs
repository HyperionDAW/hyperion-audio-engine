//! Offline sample-rate conversion.
//!
//! * [`SrcQuality::Draft`] and [`SrcQuality::Cubic`] reproduce the legacy engine's per-sample
//!   readers (`hyperion_dsp::interp::{read_linear, read_cubic}`: linear, and the 4-point cubic with
//!   neighbours clamped to the clip range) so null tests against the old build stay possible. They have no filter delay:
//!   output frame `i` reads source position `i * from / to`.
//! * [`SrcQuality::Standard`] and [`SrcQuality::High`] are band-limited windowed-sinc conversions
//!   (`rubato`, delay already trimmed) for import/export/bounce paths where the legacy linear
//!   reader was the largest quality defect.
//!
//! Real-time variable-rate playback (pitch) is the engine's job (interpolators); this module
//! is for whole-clip conversions that run on worker threads.

use hyperion_dsp::interp::{read_cubic, read_linear};
use rubato::audioadapter::Adapter;
use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{
    Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

use crate::AudioFileError;

/// Conversion quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SrcQuality {
    /// Linear interpolation (the HyperION 1.x reader); aliases audibly.
    Draft,
    /// 4-point Catmull-Rom (the HyperION 1.x reader).
    Cubic,
    /// Windowed sinc, 128 taps.
    Standard,
    /// Windowed sinc, 256 taps, 256x oversampled table.
    #[default]
    High,
}

fn invalid(msg: &str) -> AudioFileError {
    AudioFileError::InvalidConfig(msg.to_owned())
}

/// Converts planar audio from `from_rate` to `to_rate`.
///
/// All channels must have the same length. The output length is `round(len * to / from)`.
///
/// # Errors
/// `InvalidConfig` for zero rates or channel length mismatches, or if the resampler cannot be built.
pub fn resample(
    input: &[Vec<f32>],
    from_rate: u32,
    to_rate: u32,
    quality: SrcQuality,
) -> Result<Vec<Vec<f32>>, AudioFileError> {
    if from_rate == 0 || to_rate == 0 {
        return Err(invalid("sample rates must be non-zero"));
    }
    let len = input.first().map_or(0, Vec::len);
    if input.iter().any(|c| c.len() != len) {
        return Err(invalid("all channels must have the same length"));
    }
    let out_len = out_frames(len, from_rate, to_rate);
    if from_rate == to_rate {
        return Ok(input.to_vec());
    }
    if len == 0 || input.is_empty() {
        return Ok(vec![Vec::new(); input.len()]);
    }
    match quality {
        SrcQuality::Draft => Ok(input
            .iter()
            .map(|c| interpolate(c, from_rate, to_rate, out_len, read_linear))
            .collect()),
        SrcQuality::Cubic => Ok(input
            .iter()
            .map(|c| interpolate(c, from_rate, to_rate, out_len, read_cubic))
            .collect()),
        SrcQuality::Standard => sinc(input, from_rate, to_rate, 128, 128),
        SrcQuality::High => sinc(input, from_rate, to_rate, 256, 256),
    }
}

fn out_frames(len: usize, from: u32, to: u32) -> usize {
    let n = (len as u128 * u128::from(to) + u128::from(from) / 2) / u128::from(from);
    usize::try_from(n).unwrap_or(usize::MAX)
}

fn interpolate(
    src: &[f32],
    from: u32,
    to: u32,
    out_len: usize,
    kernel: fn(&[f32], f64, i64, i64) -> f32,
) -> Vec<f32> {
    let step = f64::from(from) / f64::from(to);
    let end = i64::try_from(src.len()).unwrap_or(i64::MAX);
    (0..out_len)
        .map(|i| kernel(src, i as f64 * step, 0, end))
        .collect()
}

fn sinc(
    input: &[Vec<f32>],
    from: u32,
    to: u32,
    taps: usize,
    oversampling: usize,
) -> Result<Vec<Vec<f32>>, AudioFileError> {
    let channels = input.len();
    let len = input[0].len();
    let params = SincInterpolationParameters::new(taps, WindowFunction::BlackmanHarris2)
        .oversampling_factor(oversampling)
        .interpolation(SincInterpolationType::Cubic);
    let ratio = f64::from(to) / f64::from(from);
    let mut resampler =
        Async::<f32>::new_sinc(ratio, 1.1, &params, 1024, channels, FixedAsync::Input)
            .map_err(|e| invalid(&format!("resampler: {e}")))?;
    let adapter = SequentialSliceOfVecs::new(input, channels, len)
        .map_err(|e| invalid(&format!("input layout: {e}")))?;
    let out = resampler
        .process_all(&adapter, len, None)
        .map_err(|e| invalid(&format!("resampling failed: {e}")))?;
    let frames = out.frames();
    let target = out_frames(len, from, to);
    Ok((0..channels)
        .map(|ch| {
            (0..target)
                .map(|f| {
                    if f < frames {
                        out.read_sample(ch, f).unwrap_or(0.0)
                    } else {
                        0.0
                    }
                })
                .collect()
        })
        .collect())
}

#[cfg(test)]
mod tests;
