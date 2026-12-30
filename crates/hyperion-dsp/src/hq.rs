//! Signalsmith Stretch (MIT) high-quality time-stretch / pitch-shift engine.
//!
//! Compiled only with the `stretch-hq` Cargo feature. It wraps the `signalsmith-stretch` crate,
//! which builds the upstream header-only C++ library with `cc` (works with MSVC) and generates
//! its bindings with `bindgen`, so **libclang must be installed** (`LIBCLANG_PATH`). Without the
//! feature the same job is covered by [`crate::vocoder`] (own Rust phase vocoder) and
//! [`crate::wsola`] (legacy-compatible grains).
//!
//! Audio is **interleaved** `f32`. Input and output block lengths may differ — the length ratio
//! `output / input` *is* the time-stretch factor. [`SignalsmithStretcher::new`] allocates;
//! [`process`](SignalsmithStretcher::process) does not.

use signalsmith_stretch::Stretch;

/// Stateful Signalsmith stretcher for one interleaved stream.
pub struct SignalsmithStretcher {
    inner: Stretch,
    channels: usize,
}

impl core::fmt::Debug for SignalsmithStretcher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SignalsmithStretcher")
            .field("channels", &self.channels)
            .finish()
    }
}

impl SignalsmithStretcher {
    /// Creates a stretcher with the library's default preset for `sample_rate` (window about
    /// 120 ms, interval about 30 ms). Allocates.
    pub fn new(channels: u32, sample_rate: u32) -> Self {
        Self {
            inner: Stretch::preset_default(channels, sample_rate),
            channels: channels as usize,
        }
    }

    /// Cheaper preset (shorter window, longer interval). Allocates.
    pub fn new_cheaper(channels: u32, sample_rate: u32) -> Self {
        Self {
            inner: Stretch::preset_cheaper(channels, sample_rate),
            channels: channels as usize,
        }
    }

    /// Number of interleaved channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Clears the internal state.
    pub fn reset(&mut self) {
        self.inner.reset();
    }

    /// Latency from input to the centre of the effect, in frames.
    pub fn input_latency(&self) -> usize {
        self.inner.input_latency()
    }

    /// Latency from the centre of the effect to the output, in frames.
    pub fn output_latency(&self) -> usize {
        self.inner.output_latency()
    }

    /// Pitch shift in semitones (`tonality_limit` as in the library; `None` = off).
    pub fn set_pitch_semitones(&mut self, semitones: f32, tonality_limit: Option<f32>) {
        self.inner
            .set_transpose_factor_semitones(semitones, tonality_limit);
    }

    /// Formant shift in semitones, optionally compensating for the pitch shift.
    pub fn set_formant_semitones(&mut self, semitones: f32, compensate_pitch: bool) {
        self.inner
            .set_formant_factor_semitones(semitones, compensate_pitch);
    }

    /// Processes interleaved `input` into interleaved `output` (both lengths must be multiples
    /// of the channel count).
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        self.inner.process(input, output);
    }

    /// Flushes the tail after the last input (`output` normally
    /// `output_latency() * channels` samples long).
    pub fn flush(&mut self, output: &mut [f32]) {
        self.inner.flush(output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stretch_doubles_length_and_keeps_level() {
        let sr = 48000u32;
        let mut s = SignalsmithStretcher::new(1, sr);
        let n = 48000;
        let input: Vec<f32> = (0..n)
            .map(|i| (2.0 * core::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin() * 0.5)
            .collect();
        let mut output = vec![0.0f32; n * 2];
        s.process(&input, &mut output);
        let rms = (output[n / 2..n * 3 / 2].iter().map(|v| v * v).sum::<f32>() / n as f32).sqrt();
        assert!(rms > 0.25 && rms < 0.45, "{rms}");
        assert!(s.input_latency() > 0);
    }
}
