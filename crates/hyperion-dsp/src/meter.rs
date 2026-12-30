//! Level metering: sample/RMS peak meters with the legacy ballistics, BS.1770-4 true peak and
//! ITU-R BS.1770-4 / EBU R128 loudness (momentary, short-term, integrated, loudness range).
//!
//! All meters are allocation-free after construction (the loudness histograms are allocated
//! once); the audio thread feeds samples and a UI/worker thread reads the getters through the
//! engine's lock-free publication (atomics / triple buffer) — publishing is the caller's job.

use crate::biquad::{Biquad, BiquadCoeffs};
use crate::db::floored_gain_to_db;
use core::f64::consts::PI;

// ---------------------------------------------------------------------------------------
// Peak / RMS with legacy ballistics
// ---------------------------------------------------------------------------------------

/// Root-mean-square level of a block, `sqrt(sum(x^2) / n)`, with the squares summed in `f64`
/// (the legacy meters computed it the same way, so the rounding matches). Empty input is 0.
pub fn rms_level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
    (sum / samples.len() as f64).sqrt() as f32
}

/// Per-block meter: block peak with a per-block exponential release (legacy track meters).
///
/// `level = max(block_peak, level * release)`, `release = 0.86` per block, clamped to
/// `0..=max_level` (2.0 for track meters, which span -60..+6 dBFS; 1.5 for the control room).
#[derive(Clone, Copy, Debug)]
pub struct BlockPeakMeter {
    /// Per-block release factor.
    pub release: f32,
    /// Upper clamp of the displayed level.
    pub max_level: f32,
    level: f32,
}

impl Default for BlockPeakMeter {
    fn default() -> Self {
        Self::track_meter()
    }
}

impl BlockPeakMeter {
    /// Track-channel meter: release 0.86, clamp 2.0.
    pub fn track_meter() -> Self {
        Self {
            release: 0.86,
            max_level: 2.0,
            level: 0.0,
        }
    }

    /// Control-room / output-tap meter: release 0.86, clamp 1.5, flush below 1e-6.
    pub fn output_tap() -> Self {
        Self {
            release: 0.86,
            max_level: 1.5,
            level: 0.0,
        }
    }

    /// Feeds one block and returns the new meter level (linear).
    pub fn process_block(&mut self, samples: &[f32]) -> f32 {
        let peak = crate::ops::abs_peak(samples);
        let peak = if peak.is_finite() { peak } else { 0.0 };
        let released = self.level * self.release;
        let released = if released < 1.0e-6 { 0.0 } else { released };
        self.level = peak.max(released).clamp(0.0, self.max_level);
        self.level
    }

    /// Current level.
    pub fn level(&self) -> f32 {
        self.level
    }

    /// Drops to silence immediately.
    pub fn clear(&mut self) {
        self.level = 0.0;
    }
}

/// UI-side level ballistics: instant attack, exponential release with a 0.1 s time constant,
/// frame-time based so the fall is smooth at any refresh rate.
pub fn advance_level(source: f32, display: f32, elapsed_seconds: f32) -> f32 {
    const RELEASE_SECONDS: f32 = 0.10;
    let target = if source.is_finite() {
        source.max(0.0)
    } else {
        0.0
    };
    let released = display * (-elapsed_seconds.max(0.0) / RELEASE_SECONDS).exp();
    let next = target.max(released);
    if next < 1.0e-4 { 0.0 } else { next }
}

/// Peak hold: the highest recent level stays for 1.5 s, then follows the level.
#[derive(Clone, Copy, Debug, Default)]
pub struct PeakHold {
    /// Held value.
    pub value: f32,
    stamp_ms: f64,
}

impl PeakHold {
    /// Hold time in milliseconds.
    pub const HOLD_MS: f64 = 1500.0;

    /// Feeds a level at time `now_ms`; returns `true` if the held value changed.
    pub fn advance(&mut self, level: f32, now_ms: f64) -> bool {
        if level < self.value && now_ms - self.stamp_ms <= Self::HOLD_MS {
            return false;
        }
        let changed = level != self.value;
        self.value = level;
        self.stamp_ms = now_ms;
        changed
    }
}

// ---------------------------------------------------------------------------------------
// True peak
// ---------------------------------------------------------------------------------------

const TP_TAPS: usize = 48;
const TP_MAX_FACTOR: usize = 8;

/// True-peak detector per ITU-R BS.1770-4 Annex 2: polyphase FIR oversampling (8x up to 96 kHz,
/// 4x above — the standard asks 4x / 2x), 48 taps per phase from one Kaiser-windowed sinc with
/// its cutoff at the input Nyquist, and the absolute value of every interpolated point. Phase 0
/// is the input sample itself, so a sample peak is never missed, and a parabola through the
/// largest point and its neighbours closes the gap between grid points.
#[derive(Clone, Debug)]
pub struct TruePeakDetector {
    factor: usize,
    coeffs: Vec<f32>,
    history: [f32; TP_TAPS * 2],
    position: usize,
    last_point: f32,
}

impl TruePeakDetector {
    /// Oversampling factor used at `sample_rate`: 8 up to 96 kHz, 4 above.
    pub fn factor_for(sample_rate: f64) -> usize {
        if sample_rate <= 96000.0 * 1.001 { 8 } else { 4 }
    }

    /// Latency of the detected peak relative to the input, in samples.
    pub const LATENCY: usize = TP_TAPS / 2;

    /// Creates a detector for `sample_rate`. Allocates.
    pub fn new(sample_rate: f64) -> Self {
        Self::with_factor(Self::factor_for(sample_rate))
    }

    /// Creates a detector with an explicit factor (2, 4 or 8). Allocates.
    pub fn with_factor(factor: usize) -> Self {
        let factor = factor.clamp(2, TP_MAX_FACTOR);
        Self {
            factor,
            coeffs: Self::design(factor),
            history: [0.0; TP_TAPS * 2],
            position: 0,
            last_point: 0.0,
        }
    }

    /// Oversampling factor in use.
    pub fn factor(&self) -> usize {
        self.factor
    }

    /// Clears the history.
    pub fn reset(&mut self) {
        self.history = [0.0; TP_TAPS * 2];
        self.position = 0;
        self.last_point = 0.0;
    }

    fn design(factor: usize) -> Vec<f32> {
        let beta = 9.0f64;
        let norm = crate::spectral::bessel_i0(beta);
        let centre = (factor * TP_TAPS) as f64 * 0.5;
        let mut table = vec![0.0f32; factor * TP_TAPS];
        for phase in 0..factor {
            let mut h = [0.0f64; TP_TAPS];
            let mut sum = 0.0;
            for (t, hv) in h.iter_mut().enumerate() {
                let n = (phase + factor * t) as f64;
                let x = (n - centre) / factor as f64;
                let sinc = if x.abs() < 1.0e-12 {
                    1.0
                } else {
                    (PI * x).sin() / (PI * x)
                };
                let r = (n - centre) / centre;
                *hv =
                    sinc * crate::spectral::bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / norm;
                sum += *hv;
            }
            for (t, hv) in h.iter().enumerate() {
                table[phase * TP_TAPS + t] = (*hv / sum) as f32;
            }
        }
        table
    }

    /// Feeds one sample; returns the largest absolute interpolated value between the input
    /// sample [`LATENCY`](Self::LATENCY) samples ago and the one after it.
    #[inline]
    pub fn push(&mut self, sample: f32) -> f32 {
        self.position = if self.position == 0 {
            TP_TAPS - 1
        } else {
            self.position - 1
        };
        self.history[self.position] = sample;
        self.history[self.position + TP_TAPS] = sample;
        let x = &self.history[self.position..self.position + TP_TAPS];
        let mut points = [0.0f32; TP_MAX_FACTOR];
        let mut best = 0usize;
        for phase in 0..self.factor {
            let c = &self.coeffs[phase * TP_TAPS..(phase + 1) * TP_TAPS];
            let (mut a0, mut a1, mut a2, mut a3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for t in (0..TP_TAPS).step_by(4) {
                a0 += c[t] * x[t];
                a1 += c[t + 1] * x[t + 1];
                a2 += c[t + 2] * x[t + 2];
                a3 += c[t + 3] * x[t + 3];
            }
            points[phase] = (a0 + a1) + (a2 + a3);
            if points[phase].abs() > points[best].abs() {
                best = phase;
            }
        }
        let previous = if best > 0 {
            points[best - 1]
        } else {
            self.last_point
        };
        let next = if best < self.factor - 1 {
            points[best + 1]
        } else {
            x[TP_TAPS / 2 - 1]
        };
        self.last_point = points[self.factor - 1];
        let sign = if points[best] < 0.0 { -1.0 } else { 1.0 };
        let (a, b, c) = (sign * previous, sign * points[best], sign * next);
        let curvature = a - 2.0 * b + c;
        if b >= a && b >= c && curvature < -1.0e-12 {
            let offset = (0.5 * (a - c) / curvature).clamp(-0.5, 0.5);
            return b - 0.25 * (a - c) * offset;
        }
        b
    }
}

// ---------------------------------------------------------------------------------------
// Loudness
// ---------------------------------------------------------------------------------------

const HISTORY_HOPS: usize = 30; // 3 s short-term window
const HISTOGRAM_BINS: usize = 1000; // -70 .. +30 LUFS in 0.1 LU

#[derive(Clone, Copy, Debug, Default)]
struct Bin {
    energy: f64,
    count: u64,
}

fn bin_for(lufs: f32) -> usize {
    (((lufs + 70.0) * 10.0).floor() as i64).clamp(0, HISTOGRAM_BINS as i64 - 1) as usize
}

/// Converts a mean-square sum to LUFS: `-0.691 + 10 log10(E)`, `-100` for silence.
pub fn energy_to_lufs(mean_square_sum: f64) -> f32 {
    if mean_square_sum > 1.0e-12 {
        (-0.691 + 10.0 * mean_square_sum.log10()) as f32
    } else {
        -100.0
    }
}

/// BS.1770-4 channel weights for common layouts (`L R C LFE Ls Rs`): LFE is excluded and the
/// surrounds carry +1.5 dB.
pub const WEIGHTS_STEREO: [f64; 2] = [1.0, 1.0];
/// Weights for 5.1 in the order `L R C LFE Ls Rs`.
pub const WEIGHTS_5_1: [f64; 6] = [1.0, 1.0, 1.0, 0.0, 1.41, 1.41];

/// ITU-R BS.1770-4 loudness meter (any channel count) with EBU R128 gating.
///
/// K-weighting coefficients are derived for any sample rate (libebur128 parametrisation).
/// Measurements update every 100 ms hop (400 ms blocks with 75 % overlap for gating):
/// * momentary: last 400 ms, short-term: last 3 s;
/// * integrated: absolute gate -70 LUFS, relative gate -10 LU (0.1 LU histogram bins, exact
///   energies per bin);
/// * loudness range (EBU Tech 3342): short-term values, relative gate -20 LU, 10th–95th
///   percentile spread.
#[derive(Clone, Debug)]
pub struct LoudnessMeter {
    sample_rate: f64,
    hop_samples: usize,
    weights: Vec<f64>,
    shelf: Vec<Biquad>,
    high_pass: Vec<Biquad>,
    true_peak: Vec<TruePeakDetector>,
    hop_energy: [f64; HISTORY_HOPS],
    hop_count: usize,
    hop_position: usize,
    current_hop: f64,
    sample_in_hop: usize,
    integrated_hist: Vec<Bin>,
    range_hist: Vec<Bin>,
    momentary: f32,
    short_term: f32,
    integrated: f32,
    range: f32,
    max_true_peak: f32,
    sample_peak: f32,
}

impl LoudnessMeter {
    /// Creates a meter for `weights.len()` channels. Allocates.
    ///
    /// `weights` are the per-channel power weights (see [`WEIGHTS_STEREO`], [`WEIGHTS_5_1`]).
    pub fn new(sample_rate: f64, weights: &[f64]) -> Self {
        let sample_rate = if sample_rate > 0.0 {
            sample_rate
        } else {
            48000.0
        };
        let (shelf_c, hp_c) = Self::k_weighting(sample_rate);
        let ch = weights.len();
        let mut m = Self {
            sample_rate,
            hop_samples: ((sample_rate * 0.1).round() as usize).max(1),
            weights: weights.to_vec(),
            shelf: vec![Biquad::new(shelf_c); ch],
            high_pass: vec![Biquad::new(hp_c); ch],
            true_peak: (0..ch)
                .map(|_| TruePeakDetector::new(sample_rate))
                .collect(),
            hop_energy: [0.0; HISTORY_HOPS],
            hop_count: 0,
            hop_position: 0,
            current_hop: 0.0,
            sample_in_hop: 0,
            integrated_hist: vec![Bin::default(); HISTOGRAM_BINS],
            range_hist: vec![Bin::default(); HISTOGRAM_BINS],
            momentary: -100.0,
            short_term: -100.0,
            integrated: -100.0,
            range: 0.0,
            max_true_peak: 0.0,
            sample_peak: 0.0,
        };
        m.reset();
        m
    }

    /// Stereo meter.
    pub fn stereo(sample_rate: f64) -> Self {
        Self::new(sample_rate, &WEIGHTS_STEREO)
    }

    /// The K-weighting stage-1 (high shelf) and stage-2 (high-pass) coefficients for a rate.
    ///
    /// The analogue constants (corner frequencies, gain, Q and the shelf exponent) are the ones
    /// libebur128 (MIT licence) uses for BS.1770.
    pub fn k_weighting(sample_rate: f64) -> (BiquadCoeffs, BiquadCoeffs) {
        let (f0, g, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
        let k = (PI * f0 / sample_rate).tan();
        let vh = 10f64.powf(g / 20.0);
        let vb = vh.powf(0.4996667741545416);
        let a0 = 1.0 + k / q + k * k;
        let shelf = BiquadCoeffs::from_raw(
            vh + vb * k / q + k * k,
            2.0 * (k * k - vh),
            vh - vb * k / q + k * k,
            a0,
            2.0 * (k * k - 1.0),
            1.0 - k / q + k * k,
        );
        let (f0, q) = (38.13547087602444, 0.5003270373238773);
        let k = (PI * f0 / sample_rate).tan();
        let hp = BiquadCoeffs::from_raw(
            1.0,
            -2.0,
            1.0,
            1.0 + k / q + k * k,
            2.0 * (k * k - 1.0),
            1.0 - k / q + k * k,
        );
        (shelf, hp)
    }

    /// Sample rate the meter was built for.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Number of channels.
    pub fn channels(&self) -> usize {
        self.weights.len()
    }

    /// Clears all measurements and filter state.
    pub fn reset(&mut self) {
        for b in self.shelf.iter_mut().chain(self.high_pass.iter_mut()) {
            b.reset();
        }
        for t in &mut self.true_peak {
            t.reset();
        }
        self.hop_energy = [0.0; HISTORY_HOPS];
        self.hop_count = 0;
        self.hop_position = 0;
        self.current_hop = 0.0;
        self.sample_in_hop = 0;
        self.integrated_hist.fill(Bin::default());
        self.range_hist.fill(Bin::default());
        self.momentary = -100.0;
        self.short_term = -100.0;
        self.integrated = -100.0;
        self.range = 0.0;
        self.max_true_peak = 0.0;
        self.sample_peak = 0.0;
    }

    /// Resets only the integrated loudness and range (keeps the running windows and peaks).
    pub fn reset_integration(&mut self) {
        self.integrated_hist.fill(Bin::default());
        self.range_hist.fill(Bin::default());
        self.integrated = -100.0;
        self.range = 0.0;
    }

    /// Resets the held true/sample peak.
    pub fn reset_peaks(&mut self) {
        self.max_true_peak = 0.0;
        self.sample_peak = 0.0;
    }

    /// Feeds one frame (`frame.len()` should equal [`channels`](Self::channels); extra values
    /// are ignored, missing ones count as silence). A sample that is not finite counts as
    /// silence too; it would stay in the filters and spoil every reading after it.
    pub fn push_frame(&mut self, frame: &[f32]) {
        let mut e = 0.0f64;
        for ch in 0..self.weights.len() {
            let x = frame
                .get(ch)
                .copied()
                .filter(|x| x.is_finite())
                .unwrap_or(0.0);
            let w = self.high_pass[ch].process(self.shelf[ch].process(x));
            e += self.weights[ch] * f64::from(w) * f64::from(w);
            let tp = self.true_peak[ch].push(x);
            self.sample_peak = self.sample_peak.max(x.abs());
            self.max_true_peak = self.max_true_peak.max(x.abs()).max(tp);
        }
        self.current_hop += e;
        self.sample_in_hop += 1;
        if self.sample_in_hop >= self.hop_samples {
            self.finish_hop();
        }
    }

    /// Feeds planar blocks (`channels[c][i]`); processes `min` of the lengths.
    pub fn process_block(&mut self, channels: &[&[f32]]) {
        let n = channels.iter().map(|c| c.len()).min().unwrap_or(0);
        let mut frame = [0.0f32; 16];
        let cn = channels.len().min(16).min(self.weights.len());
        for i in 0..n {
            for c in 0..cn {
                frame[c] = channels[c][i];
            }
            for f in frame.iter_mut().skip(cn) {
                *f = 0.0;
            }
            self.push_frame(&frame[..self.weights.len().min(16)]);
        }
    }

    fn mean_of_last(&self, hops: usize) -> f64 {
        let available = hops.min(self.hop_count);
        let mut sum = 0.0;
        for i in 1..=available {
            sum += self.hop_energy[(self.hop_position + HISTORY_HOPS - i) % HISTORY_HOPS];
        }
        if available > 0 {
            sum / hops as f64
        } else {
            0.0
        }
    }

    fn finish_hop(&mut self) {
        self.hop_energy[self.hop_position] = self.current_hop / self.hop_samples as f64;
        self.hop_position = (self.hop_position + 1) % HISTORY_HOPS;
        self.hop_count = (self.hop_count + 1).min(HISTORY_HOPS);
        self.current_hop = 0.0;
        self.sample_in_hop = 0;

        let momentary_energy = self.mean_of_last(4);
        self.momentary = energy_to_lufs(momentary_energy);
        let short_energy = self.mean_of_last(HISTORY_HOPS);
        self.short_term = energy_to_lufs(short_energy);

        if self.hop_count >= 4 && self.momentary > -70.0 {
            let bin = &mut self.integrated_hist[bin_for(self.momentary)];
            bin.energy += momentary_energy;
            bin.count += 1;
            self.integrated = Self::gated(&self.integrated_hist, -10.0);
        }
        if self.hop_count >= HISTORY_HOPS && self.short_term > -70.0 {
            let bin = &mut self.range_hist[bin_for(self.short_term)];
            bin.energy += short_energy;
            bin.count += 1;
            self.range = Self::loudness_range(&self.range_hist);
        }
    }

    fn gated(hist: &[Bin], relative_gate: f32) -> f32 {
        let (mut energy, mut count) = (0.0f64, 0u64);
        for b in hist {
            energy += b.energy;
            count += b.count;
        }
        if count == 0 {
            return -100.0;
        }
        let mean = energy / count as f64;
        let gate = energy_to_lufs(mean) + relative_gate;
        // Blocks must lie strictly above the gate (BS.1770-4, legacy 1.x): the bin holding
        // the gate counts only when its blocks are louder than the gate energy.
        let gate_energy = mean / 10f64.powf(-f64::from(relative_gate) / 10.0);
        let gate_bin = bin_for(gate);
        let (mut energy, mut count) = (0.0f64, 0u64);
        for (i, b) in hist.iter().enumerate().skip(gate_bin) {
            if i == gate_bin && (b.count == 0 || b.energy / b.count as f64 <= gate_energy) {
                continue;
            }
            energy += b.energy;
            count += b.count;
        }
        if count > 0 {
            energy_to_lufs(energy / count as f64)
        } else {
            -100.0
        }
    }

    fn loudness_range(hist: &[Bin]) -> f32 {
        let (mut energy, mut count) = (0.0f64, 0u64);
        for b in hist {
            energy += b.energy;
            count += b.count;
        }
        if count == 0 {
            return 0.0;
        }
        let gate_bin = bin_for(energy_to_lufs(energy / count as f64) - 20.0);
        let gated: u64 = hist[gate_bin..].iter().map(|b| b.count).sum();
        if gated < 2 {
            return 0.0;
        }
        let percentile = |p: f64| -> f32 {
            let target = (p * gated as f64).ceil() as u64;
            let mut running = 0u64;
            for (i, b) in hist.iter().enumerate().skip(gate_bin) {
                running += b.count;
                if running >= target {
                    return -70.0 + i as f32 * 0.1;
                }
            }
            -70.0 + (HISTOGRAM_BINS - 1) as f32 * 0.1
        };
        (percentile(0.95) - percentile(0.10)).max(0.0)
    }

    /// Momentary loudness (400 ms), LUFS.
    pub fn momentary(&self) -> f32 {
        self.momentary
    }

    /// Short-term loudness (3 s), LUFS.
    pub fn short_term(&self) -> f32 {
        self.short_term
    }

    /// Gated integrated loudness, LUFS (`-100` until measurable).
    pub fn integrated(&self) -> f32 {
        self.integrated
    }

    /// Loudness range, LU.
    pub fn range(&self) -> f32 {
        self.range
    }

    /// Held maximum true peak in dBTP (`-100` floor).
    pub fn true_peak_db(&self) -> f32 {
        floored_gain_to_db(self.max_true_peak, -100.0)
    }

    /// Held maximum sample peak in dBFS (`-100` floor).
    pub fn sample_peak_db(&self) -> f32 {
        floored_gain_to_db(self.sample_peak, -100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_amp(f: f64, sr: f64, n: usize, db: f64) -> Vec<f32> {
        let a = 10f64.powf(db / 20.0);
        (0..n)
            .map(|i| (a * (2.0 * PI * f * i as f64 / sr).sin()) as f32)
            .collect()
    }

    fn feed(m: &mut LoudnessMeter, x: &[f32]) {
        for s in x {
            m.push_frame(&[*s, *s]);
        }
    }

    /// As in HyperION 1.x: a block exactly at the relative gate does not
    /// count. 90 blocks at energy 1 and 10 at 91 average 10; the gate is 10 / 10 = 1, so
    /// only the loud blocks remain.
    #[test]
    fn blocks_exactly_at_the_relative_gate_are_left_out() {
        let mut hist = vec![Bin::default(); HISTOGRAM_BINS];
        for (energy, blocks) in [(1.0f64, 90u64), (91.0, 10)] {
            let bin = &mut hist[bin_for(energy_to_lufs(energy))];
            bin.energy += energy * blocks as f64;
            bin.count += blocks;
        }
        let expected = (-0.691 + 10.0 * 91f64.log10()) as f32;
        let integrated = LoudnessMeter::gated(&hist, -10.0);
        assert!(
            (integrated - expected).abs() < 1e-5,
            "{integrated} vs {expected}"
        );
        // A block just above the gate still counts.
        let mut hist = vec![Bin::default(); HISTOGRAM_BINS];
        for (energy, blocks) in [(1.000_001f64, 90u64), (91.0, 10)] {
            let bin = &mut hist[bin_for(energy_to_lufs(energy))];
            bin.energy += energy * blocks as f64;
            bin.count += blocks;
        }
        let all = (-0.691 + 10.0 * ((90.000_09 + 910.0) / 100.0f64).log10()) as f32;
        let integrated = LoudnessMeter::gated(&hist, -10.0);
        assert!((integrated - all).abs() < 1e-4, "{integrated} vs {all}");
    }

    /// As in HyperION 1.x: a mono 1 kHz tone peaking at -23 dBFS, fed in
    /// uneven blocks for 3.2 s, integrates to about -26.01 LUFS.
    #[test]
    fn a_mono_tone_integrates_like_1x() {
        let sr = 48_000.0;
        let mut m = LoudnessMeter::new(sr, &[1.0]);
        let tone = sine_amp(1000.0, sr, (sr * 3.2) as usize, -23.0);
        let mut at = 0;
        for block in [127usize, 512, 13, 64].into_iter().cycle() {
            if at >= tone.len() {
                break;
            }
            let end = (at + block).min(tone.len());
            for s in &tone[at..end] {
                m.push_frame(&[*s]);
            }
            at = end;
        }
        let integrated = m.integrated();
        assert!((integrated + 26.0103).abs() < 0.08, "{integrated}");
    }

    #[test]
    fn rms_and_block_meter() {
        assert_eq!(rms_level(&[]), 0.0);
        assert!((rms_level(&[1.0, -1.0]) - 1.0).abs() < 1e-7);
        let mut m = BlockPeakMeter::track_meter();
        assert_eq!(m.process_block(&[0.0, 0.5, -0.8]), 0.8);
        assert!((m.process_block(&[0.0]) - 0.8 * 0.86).abs() < 1e-6);
        assert_eq!(m.process_block(&[3.0]), 2.0);
        assert_eq!(m.process_block(&[f32::NAN]), 2.0 * 0.86);
        m.clear();
        assert_eq!(m.level(), 0.0);
        let mut o = BlockPeakMeter::output_tap();
        assert_eq!(o.process_block(&[3.0]), 1.5);
        for _ in 0..200 {
            o.process_block(&[0.0]);
        }
        assert_eq!(o.level(), 0.0);
    }

    #[test]
    fn display_ballistics() {
        assert_eq!(advance_level(0.5, 0.2, 0.016), 0.5);
        let fall = advance_level(0.0, 1.0, 0.1);
        assert!((fall - (-1.0f32).exp()).abs() < 1e-6);
        assert_eq!(advance_level(f32::NAN, 0.0, 0.01), 0.0);
        let mut h = PeakHold::default();
        assert!(h.advance(0.9, 0.0));
        assert!(!h.advance(0.5, 1000.0));
        assert_eq!(h.value, 0.9);
        assert!(h.advance(0.5, 1600.0));
        assert_eq!(h.value, 0.5);
    }

    #[test]
    fn true_peak_finds_intersample_peaks() {
        // fs/4 sine at 45 degrees: every sample is +-0.7071 but the true peak is 1.0.
        let x: Vec<f32> = (0..400)
            .map(|i| (2.0 * PI * 0.25 * i as f64 + PI / 4.0).sin() as f32)
            .collect();
        let mut d = TruePeakDetector::new(48000.0);
        let mut tp = 0.0f32;
        for s in &x {
            tp = tp.max(d.push(*s));
        }
        let db = 20.0 * tp.log10();
        assert!(db > -0.2 && db < 0.2, "{db}");
        assert!(x.iter().all(|v| v.abs() < 0.7072));
        assert_eq!(d.factor(), 8);
        assert_eq!(TruePeakDetector::new(192000.0).factor(), 4);
    }

    /// BS.1770 Annex 2 accuracy: a full-scale sine of any phase must read within +0.2 / -0.4 dB
    /// of 0 dBTP, at fs/4 and at other frequencies, on every supported rate.
    #[test]
    fn true_peak_phase_sweep_stays_within_the_bs1770_tolerance() {
        for sr in [44_100.0f64, 48_000.0, 96_000.0, 192_000.0] {
            for frac in [0.25f64, 0.1, 0.4] {
                let (mut lo, mut hi) = (f64::MAX, f64::MIN);
                for step in 0..64 {
                    let phase = core::f64::consts::TAU * f64::from(step) / 64.0;
                    let mut d = TruePeakDetector::new(sr);
                    let mut tp = 0.0f32;
                    for i in 0..1_600 {
                        let x = (core::f64::consts::TAU * frac * i as f64 + phase).sin() as f32;
                        let v = d.push(x);
                        if i >= 200 {
                            tp = tp.max(v);
                        }
                    }
                    let db = 20.0 * f64::from(tp).log10();
                    lo = lo.min(db);
                    hi = hi.max(db);
                }
                assert!(
                    lo >= -0.4 && hi <= 0.2,
                    "sr {sr} f/fs {frac}: {lo:.3} .. {hi:.3} dB"
                );
            }
        }
    }

    /// The AUDIO-FILE stimulus: an fs/4 sine at 48 kHz with a -6.02 dBFS crest, phases 0..78.75
    /// degrees in 11.25 degree steps, read through `LoudnessMeter::true_peak_db`.
    ///
    /// A sine that starts at full amplitude on the first sample is a hard truncation: the
    /// band-limited interpolation rings (Gibbs) at the onset and `true_peak_db` is a running
    /// maximum, so the first 24 samples read up to +0.22 dB high. That is a property of the
    /// stimulus, not of the filter coefficients; with a 20 ms fade-in the steady-state error is
    /// below 0.01 dB at every phase.
    #[test]
    fn loudness_meter_true_peak_error_on_the_fs4_phase_sweep() {
        let amp = 10.0f64.powf(-6.02 / 20.0);
        let sweep = |fade: usize| {
            let (mut lo, mut hi) = (f64::MAX, f64::MIN);
            for step in 0..8 {
                let phase = (11.25 * f64::from(step)).to_radians();
                let mut m = LoudnessMeter::stereo(48_000.0);
                let x: Vec<f32> = (0..9_600usize)
                    .map(|i| {
                        let g = if fade == 0 {
                            1.0
                        } else {
                            ((i as f64 / fade as f64).min(1.0) * core::f64::consts::FRAC_PI_2)
                                .sin()
                                .powi(2)
                        };
                        (g * amp * (core::f64::consts::TAU * 0.25 * i as f64 + phase).sin()) as f32
                    })
                    .collect();
                m.process_block(&[&x, &x]);
                let err = f64::from(m.true_peak_db()) + 6.02;
                lo = lo.min(err);
                hi = hi.max(err);
            }
            (lo, hi)
        };
        let (lo, hi) = sweep(960);
        assert!(lo >= -0.4 && hi <= 0.01, "faded: {lo:.4} .. {hi:.4} dB");
        // The hard-start stimulus overshoots from the onset ringing only.
        let (_, hard_hi) = sweep(0);
        assert!(
            hard_hi > hi,
            "hard start {hard_hi:.4} dB vs faded {hi:.4} dB"
        );
    }

    #[test]
    fn true_peak_never_below_sample_peak() {
        let x = sine_amp(1234.0, 48000.0, 4800, -6.0);
        let mut d = TruePeakDetector::new(48000.0);
        let mut tp = 0.0f32;
        let mut sp = 0.0f32;
        for (i, s) in x.iter().enumerate() {
            let p = d.push(*s);
            if i >= TruePeakDetector::LATENCY {
                tp = tp.max(p);
            }
            sp = sp.max(s.abs());
        }
        assert!(tp >= sp - 1e-3);
        assert!((20.0 * tp.log10() + 6.0).abs() < 0.1);
    }

    #[test]
    fn k_weighting_gain_at_1khz_is_about_0_65_db() {
        let (s, h) = LoudnessMeter::k_weighting(48000.0);
        let g = s.magnitude_at(48000.0, 997.0) * h.magnitude_at(48000.0, 997.0);
        // (the -0.691 LUFS offset is chosen so a -23 dBFS 997 Hz stereo sine reads -23.0 LUFS)
        assert!(
            (20.0 * g.log10() - 0.65).abs() < 0.03,
            "{}",
            20.0 * g.log10()
        );
        // High-pass character at low frequency, +4 dB shelf at high frequency.
        assert!(h.magnitude_at(48000.0, 20.0) < 0.6);
        assert!((20.0 * s.magnitude_at(48000.0, 15000.0).log10() - 4.0).abs() < 0.3);
    }

    #[test]
    fn ebu_3341_stereo_sine_is_minus_23_lufs() {
        for sr in [44100.0, 48000.0, 96000.0] {
            let mut m = LoudnessMeter::stereo(sr);
            let x = sine_amp(997.0, sr, (sr * 25.0) as usize, -23.0);
            feed(&mut m, &x);
            assert!(
                (m.momentary() + 23.0).abs() < 0.1,
                "{sr}: M {}",
                m.momentary()
            );
            assert!(
                (m.short_term() + 23.0).abs() < 0.1,
                "{sr}: S {}",
                m.short_term()
            );
            assert!(
                (m.integrated() + 23.0).abs() < 0.1,
                "{sr}: I {}",
                m.integrated()
            );
            assert!(m.range() < 0.2);
            assert!((m.sample_peak_db() + 23.0).abs() < 0.1);
        }
    }

    #[test]
    fn gating_ignores_quiet_passages() {
        let sr = 48000.0;
        let mut m = LoudnessMeter::stereo(sr);
        feed(&mut m, &sine_amp(997.0, sr, (sr * 20.0) as usize, -23.0));
        let before = m.integrated();
        // below the relative gate (-10 LU) and the absolute gate (-70 LUFS)
        feed(&mut m, &sine_amp(997.0, sr, (sr * 20.0) as usize, -45.0));
        feed(&mut m, &sine_amp(997.0, sr, (sr * 10.0) as usize, -85.0));
        assert!(
            (m.integrated() - before).abs() < 0.2,
            "{} vs {before}",
            m.integrated()
        );
        assert!((m.integrated() + 23.0).abs() < 0.2);
    }

    #[test]
    fn relative_gate_example_two_levels() {
        // 20 s at -20 LUFS then 20 s at -30 LUFS: the quiet half is exactly 10 LU below the
        // ungated mean of (-20,-30) ~ -23, i.e. above the -10 LU gate? ungated mean = -23.0;
        // gate = -33.0; both halves count -> energy mean ~ -23.0.
        let sr = 48000.0;
        let mut m = LoudnessMeter::stereo(sr);
        feed(&mut m, &sine_amp(997.0, sr, (sr * 20.0) as usize, -20.0));
        feed(&mut m, &sine_amp(997.0, sr, (sr * 20.0) as usize, -30.0));
        let e = (10f64.powf(-2.0) + 10f64.powf(-3.0)) / 2.0;
        let expect = (10.0 * e.log10()) as f32;
        assert!(
            (m.integrated() - expect).abs() < 0.15,
            "{} vs {expect}",
            m.integrated()
        );
    }

    #[test]
    fn loudness_range_of_two_levels() {
        // EBU Tech 3342 case 2 style: 20 s at -20 LUFS, 20 s at -30 LUFS -> LRA about 10 LU.
        let sr = 48000.0;
        let mut m = LoudnessMeter::stereo(sr);
        feed(&mut m, &sine_amp(997.0, sr, (sr * 20.0) as usize, -20.0));
        feed(&mut m, &sine_amp(997.0, sr, (sr * 20.0) as usize, -30.0));
        assert!((m.range() - 10.0).abs() < 1.0, "{}", m.range());
    }

    #[test]
    fn surround_weights_and_lfe_exclusion() {
        let sr = 48000.0;
        let mut m = LoudnessMeter::new(sr, &WEIGHTS_5_1);
        let x = sine_amp(997.0, sr, (sr * 8.0) as usize, -23.0);
        // Only the LFE channel carries signal: nothing measurable.
        for s in &x {
            m.push_frame(&[0.0, 0.0, 0.0, *s, 0.0, 0.0]);
        }
        assert_eq!(m.integrated(), -100.0);
        m.reset();
        // Only the left-surround: +1.5 dB (x1.41 power) relative to the same signal in front.
        for s in &x {
            m.push_frame(&[0.0, 0.0, 0.0, 0.0, *s, 0.0]);
        }
        let mut f = LoudnessMeter::new(sr, &WEIGHTS_5_1);
        for s in &x {
            f.push_frame(&[*s, 0.0, 0.0, 0.0, 0.0, 0.0]);
        }
        assert!((m.momentary() - f.momentary() - 10.0 * 1.41f32.log10()).abs() < 0.02);
        assert_eq!(m.channels(), 6);
    }

    #[test]
    fn reset_and_integration_reset() {
        let sr = 48000.0;
        let mut m = LoudnessMeter::stereo(sr);
        feed(&mut m, &sine_amp(997.0, sr, (sr * 5.0) as usize, -23.0));
        assert!(m.integrated() > -30.0);
        m.reset_integration();
        assert_eq!(m.integrated(), -100.0);
        assert!(m.momentary() > -30.0);
        m.reset_peaks();
        assert_eq!(m.sample_peak_db(), -100.0);
        m.reset();
        assert_eq!(m.momentary(), -100.0);
    }

    #[test]
    fn process_block_matches_push_frame() {
        let sr = 48000.0;
        let x = sine_amp(500.0, sr, 48000, -18.0);
        let mut a = LoudnessMeter::stereo(sr);
        let mut b = LoudnessMeter::stereo(sr);
        feed(&mut a, &x);
        b.process_block(&[&x, &x]);
        assert_eq!(a.momentary(), b.momentary());
        assert_eq!(a.integrated(), b.integrated());
    }

    /// One broken sample counts as silence. In the K-weighting filters it would stay for ever.
    #[test]
    fn a_non_finite_sample_counts_as_silence() {
        let sr = 48000.0;
        let x = sine_amp(997.0, sr, 48000 * 4, -23.0);
        let mut silent = x.clone();
        silent[1000] = 0.0;
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut broken = x.clone();
            broken[1000] = bad;
            let (mut a, mut b) = (LoudnessMeter::stereo(sr), LoudnessMeter::stereo(sr));
            feed(&mut a, &broken);
            feed(&mut b, &silent);
            assert!(a.integrated() > -24.0, "{bad}: {}", a.integrated());
            assert_eq!(a.integrated(), b.integrated());
            assert_eq!(a.momentary(), b.momentary());
            assert_eq!(a.sample_peak_db(), b.sample_peak_db());
            assert_eq!(a.true_peak_db(), b.true_peak_db());
        }
    }
}
