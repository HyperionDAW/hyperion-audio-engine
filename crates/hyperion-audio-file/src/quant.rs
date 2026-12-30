//! Quantization to integer PCM with optional dither.
//!
//! The TPDF mode reproduces the legacy export bit for bit: a 48-bit linear congruential generator
//! (multiplier `0x5DEECE66D`, increment 11, the classic "Java" LCG) seeded with
//! [`LEGACY_DITHER_SEED`]; per sample `(u1 - u2) * 2^(1 - bits)` is added before the clamp and the
//! round-half-away quantizer. The legacy export processes 8192-frame blocks channel by channel
//! with one shared generator, so [`LEGACY_DITHER_BLOCK`] is the block length writers must use to
//! stay bit-exact with the old output for identical float input.

use hyperion_dsp::random::{EXPORT_DITHER_SEED, ExportDither, Lcg48};

use crate::Dither;

/// Seed of the legacy export dither generator (`hyperion_dsp::random::EXPORT_DITHER_SEED`).
pub const LEGACY_DITHER_SEED: i64 = EXPORT_DITHER_SEED;

/// Block length (frames) in which the legacy export draws dither: all frames of channel 0, then
/// channel 1, and so on, with a single generator.
pub const LEGACY_DITHER_BLOCK: usize = 8192;

/// Reduces `f32` samples to signed integers of a given bit depth.
#[derive(Debug, Clone)]
pub struct Quantizer {
    bits: u32,
    limit: f64,
    dither: Dither,
    /// Legacy quantizer (None / TPDF), shared by all channels like the legacy export.
    legacy: ExportDither,
    /// Noise-shaping generator, step and per-channel error history (2nd order).
    random: Lcg48,
    step: f32,
    shaping: Vec<[f32; 2]>,
}

impl Quantizer {
    /// Creates a quantizer for `bits` (2..=32), `channels` channels and the given dither mode.
    pub fn new(bits: u32, channels: usize, dither: Dither) -> Self {
        let bits = bits.clamp(2, 32);
        Self {
            bits,
            limit: f64::from(bits - 1).exp2(),
            dither,
            legacy: ExportDither::new(bits),
            random: Lcg48::new(EXPORT_DITHER_SEED),
            // ldexp(1.0f, 1 - bits)
            step: f32::from_bits((127 + 1 - bits) << 23),
            shaping: vec![[0.0; 2]; channels],
        }
    }

    /// Bit depth.
    pub fn bits(&self) -> u32 {
        self.bits
    }

    /// Quantizes one channel's block into `out` (signed integers, right-aligned) and returns how
    /// many samples exceeded full scale before the clamp. Call once per channel, in channel order,
    /// per block, to follow the legacy generator order.
    pub fn quantize_channel(&mut self, channel: usize, input: &[f32], out: &mut [i32]) -> usize {
        match self.dither {
            Dither::None | Dither::Tpdf => {
                let before = self.legacy.clipped;
                let tpdf = self.dither == Dither::Tpdf;
                let shift = 32 - self.bits;
                for (o, &v) in out.iter_mut().zip(input) {
                    // The legacy quantizer returns the value left-aligned in an i32.
                    *o = self.legacy.quantise(v, tpdf) >> shift;
                }
                usize::try_from(self.legacy.clipped - before).unwrap_or(usize::MAX)
            }
            Dither::NoiseShaped => self.quantize_shaped(channel, input, out),
        }
    }

    fn quantize_shaped(&mut self, channel: usize, input: &[f32], out: &mut [i32]) -> usize {
        let mut clipped = 0;
        let max = self.limit - 1.0;
        for (o, &sample) in out.iter_mut().zip(input) {
            let a = self.random.next_float();
            let b = self.random.next_float();
            let hist = self.shaping.get(channel).copied().unwrap_or([0.0; 2]);
            // Second-order error feedback pushes quantization noise towards high frequencies
            // where it is less audible.
            let v = sample + (a - b) * self.step + (2.0 * hist[0] - hist[1]) * self.step * 0.5;
            if v.abs() > 1.0 {
                clipped += 1;
            }
            let v = v.clamp(-1.0, 1.0);
            let q = (f64::from(v) * self.limit).round().clamp(-self.limit, max);
            if let Some(h) = self.shaping.get_mut(channel) {
                #[allow(clippy::cast_possible_truncation)]
                let err = ((q / self.limit) as f32) - v;
                h[1] = h[0];
                h[0] = err.clamp(-1.0, 1.0);
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                *o = q as i32;
            }
        }
        clipped
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::float_cmp
    )]
    use super::*;

    #[test]
    fn plain_rounding_is_half_away_from_zero() {
        let mut q = Quantizer::new(16, 1, Dither::None);
        let mut out = [0i32; 4];
        // 0.5 LSB exactly (1/65536) rounds away from zero.
        q.quantize_channel(0, &[1.0 / 65_536.0, -1.0 / 65_536.0, 2.0, -2.0], &mut out);
        assert_eq!(out, [1, -1, 32_767, -32_768]);
    }

    #[test]
    fn clipping_is_counted_before_clamp() {
        let mut q = Quantizer::new(24, 1, Dither::None);
        let mut out = [0i32; 3];
        let clipped = q.quantize_channel(0, &[1.5, 0.5, -1.0], &mut out);
        assert_eq!(clipped, 1);
        assert_eq!(out, [8_388_607, 4_194_304, -8_388_608]);
    }

    #[test]
    fn tpdf_noise_is_zero_mean_and_bounded() {
        let mut q = Quantizer::new(16, 1, Dither::Tpdf);
        let input = vec![0.0f32; 200_000];
        let mut out = vec![0i32; input.len()];
        q.quantize_channel(0, &input, &mut out);
        let mean = out.iter().map(|v| f64::from(*v)).sum::<f64>() / out.len() as f64;
        assert!(mean.abs() < 0.01, "mean {mean}");
        assert!(out.iter().all(|v| v.abs() <= 1));
    }
}
