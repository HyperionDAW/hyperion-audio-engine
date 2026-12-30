//! DSP primitives: gain/pan/ramps, filters, interpolators, reverb, random
//! sources and dither that sound the same as in earlier HyperION versions, plus
//! the frequency-domain, metering and time-stretch blocks added in later milestones.
//!
//! # Conventions
//! * Primitives work on plain `&[f32]` / `&mut [f32]` slices (planar, one channel each) and are
//!   real-time safe after construction: constructors and `prepare`/`set_sample_rate` allocate,
//!   per-sample and per-block `process*` methods never do.
//! * Where the legacy code computed in `double` (RBJ biquads, MasterLab) the Rust code does too;
//!   where it used `float` (the float IIR filter, the reverb, linear smoothing) so does this.
//! * Every SIMD kernel has a scalar reference in [`ops::scalar`] and is tested for bit equality.
//! * Call [`ops::init`] once from a non-RT thread (`prepare`) so CPU feature detection never
//!   runs on the audio thread.
//!
//! # Module map
//! | module | contents |
//! | --- | --- |
//! | [`db`] | dB ↔ gain with the legacy -100 dB floor |
//! | [`smooth`] | `Ramp` (additive / geometric glides), one-pole smoother, gain ramps |
//! | [`pan`] | legacy balance law, standard pan laws, mixer fader+balance |
//! | [`ops`] | SIMD block ops (scale, add, multiply-accumulate, peak) |
//! | [`biquad`] | float IIR filter (legacy flavour), RBJ f64 biquads, ramped HyperEQ stage |
//! | [`svf`] | TPT SVF, first-order TPT, Linkwitz-Riley 4, DC blocker, one-pole |
//! | [`linear_phase`] | linear-phase EQ engine: magnitudes of a biquad chain by overlap-save FFT convolution |
//! | [`linkwitz_riley`] | textbook Linkwitz-Riley 4 crossover (squared Butterworth biquads): low, high, all-pass |
//! | [`interp`] | legacy clip readers (linear, Catmull-Rom cubic) |
//! | [`random`] | 48-bit LCG (legacy sequence), xorshift32 noise, export dither |
//! | [`reverb`] | Freeverb (legacy-compatible) and the stock reverb wrapper |
//! | [`delay`] | mono fractional delay line (linear / Lagrange-3 / Hermite reads, Thiran all-pass tap) |
//! | [`hilbert`] | linear-phase FIR Hilbert transformer (analytic signal, envelope), IIR pair re-export |
//! | [`resample`] | clean Kaiser-windowed sinc: random-access reads, streaming varispeed resampler, offline SRC |
//! | [`pitchlab`] | PitchLab offline pitch-correction core (joint-channel phase vocoder) |
//! | [`master_spectrum`] | master-output analyser panel spectrum: 8192-pt stereo-power FFT, 75 % overlap, legacy ballistics, band energies |
//! | [`smartwarp`] | SmartWarp offline analysis (onsets, tempo, beats, groove) and time map |
//! | [`played_note`] | what one played note tells about a sound (level, start, fall, own rhythm, tuning, tone), offline |
//! | [`translation_check`] | Translation Check monitor: phone / laptop / earbuds / car / club / mono playback simulation, loudness matched |

#![allow(
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    clippy::needless_range_loop
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod band_measure;
pub mod biquad;
pub mod bus_stage;
pub mod clip_listen;
pub mod convolution;
pub mod db;
pub mod delay;
pub mod drum_role;
pub mod groove_template;
pub mod hilbert;
pub mod hit_level;
#[cfg(feature = "stretch-hq")]
pub mod hq;
pub mod interp;
pub mod key_profile;
pub mod leading_silence;
pub mod linear_phase;
pub mod linkwitz_riley;
pub mod master_spectrum;
pub mod mastering;
pub mod meter;
pub mod modulation;
pub mod num;
pub mod onset_detect;
pub mod onset_tempo;
pub mod ops;
pub mod oversample;
pub mod pan;
pub mod pitchlab;
pub mod played_note;
pub mod preview_gain;
pub mod quick_analysis;
pub mod random;
pub mod remove_silence;
pub mod resample;
pub mod reverb;
pub mod similar_features;
pub mod smartwarp;
pub mod smooth;
pub mod sound_cues;
pub mod spectral;
pub mod spectral_edit;
pub mod svf;
pub mod transition_fx;
pub mod translation_check;
pub mod vocoder;
pub mod waveform_peaks;
pub mod wsola;

#[cfg(test)]
mod golden;
