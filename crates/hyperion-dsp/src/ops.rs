//! Block operations on `f32` slices that the stock plugins use: fill, scale, add,
//! scale-accumulate, peak and min/max search.
//!
//! Every function has a scalar reference in [`scalar`] and a runtime-dispatched SIMD version
//! (AVX2 / AVX-512 / SSE4.2 / NEON through `fearless_simd`). The element-wise kernels use a
//! separate scale and add (never fused), so the SIMD results are **bit-identical** to the
//! scalar reference; `abs_peak` / `min_max` are order-independent reductions and equal
//! the reference as well (NaN inputs are ignored by the reductions in both paths).
//!
//! Slices of different lengths are processed up to the shorter one.

use fearless_simd::{Level, Simd, dispatch, prelude::*};
use std::sync::OnceLock;

static LEVEL: OnceLock<Level> = OnceLock::new();

/// Detects CPU features once. Call from `prepare` (non-RT); afterwards every kernel call is
/// lock-free. Calling it again is harmless.
pub fn init() {
    let _ = level();
}

/// The instructions this processor has, for [`dispatch`].
#[inline]
pub(crate) fn level() -> Level {
    *LEVEL.get_or_init(Level::new)
}

/// Name of the active SIMD level, for diagnostics and benchmark reports.
pub fn simd_level_name() -> &'static str {
    match level() {
        #[cfg(target_arch = "x86_64")]
        Level::Avx512(_) => "avx512",
        #[cfg(target_arch = "x86_64")]
        Level::Avx2(_) => "avx2",
        #[cfg(target_arch = "x86_64")]
        Level::Sse4_2(_) => "sse4.2",
        #[cfg(target_arch = "x86_64")]
        Level::Sse2(_) => "sse2",
        #[cfg(target_arch = "aarch64")]
        Level::Neon(_) => "neon",
        _ => "fallback",
    }
}

/// Scalar reference implementations (the specification of every kernel in this module).
pub mod scalar {
    /// `dst[i] *= gain`.
    pub fn scale(dst: &mut [f32], gain: f32) {
        for d in dst {
            *d *= gain;
        }
    }

    /// `dst[i] = src[i] * gain`.
    pub fn copy_scaled(dst: &mut [f32], src: &[f32], gain: f32) {
        for (d, s) in dst.iter_mut().zip(src) {
            *d = *s * gain;
        }
    }

    /// `dst[i] += src[i]`.
    pub fn add(dst: &mut [f32], src: &[f32]) {
        for (d, s) in dst.iter_mut().zip(src) {
            *d += *s;
        }
    }

    /// `dst[i] += src[i] * gain` (scale, then add; not fused).
    pub fn add_scaled(dst: &mut [f32], src: &[f32], gain: f32) {
        for (d, s) in dst.iter_mut().zip(src) {
            *d += *s * gain;
        }
    }

    /// `dst[i] *= src[i]`.
    pub fn multiply_each(dst: &mut [f32], src: &[f32]) {
        for (d, s) in dst.iter_mut().zip(src) {
            *d *= *s;
        }
    }

    /// Largest absolute value (`0.0` for an empty slice; NaN lanes are ignored).
    pub fn abs_peak(src: &[f32]) -> f32 {
        let mut m = 0.0f32;
        for s in src {
            m = m.max(s.abs());
        }
        m
    }

    /// `(min, max)` of the slice (`(0.0, 0.0)` if empty; NaN lanes are ignored).
    pub fn min_max(src: &[f32]) -> (f32, f32) {
        let mut it = src.iter().copied().filter(|v| !v.is_nan());
        let Some(first) = it.next() else {
            return (0.0, 0.0);
        };
        let (mut lo, mut hi) = (first, first);
        for v in it {
            lo = lo.min(v);
            hi = hi.max(v);
        }
        (lo, hi)
    }
}

/// `dst[i] = value`.
pub fn fill(dst: &mut [f32], value: f32) {
    dst.fill(value);
}

/// `dst[i] = 0`.
pub fn clear(dst: &mut [f32]) {
    dst.fill(0.0);
}

/// Copies `src` into `dst` (shorter length).
pub fn copy(dst: &mut [f32], src: &[f32]) {
    let n = dst.len().min(src.len());
    dst[..n].copy_from_slice(&src[..n]);
}

#[inline(always)]
fn k_scale<S: Simd>(simd: S, dst: &mut [f32], gain: f32) {
    let g = S::f32s::splat(simd, gain);
    let mut chunks = dst.chunks_exact_mut(S::f32s::LEN);
    for c in &mut chunks {
        let v = S::f32s::from_slice(simd, c);
        (v * g).store_slice(c);
    }
    scalar::scale(chunks.into_remainder(), gain);
}

#[inline(always)]
fn k_copy_scaled<S: Simd>(simd: S, dst: &mut [f32], src: &[f32], gain: f32) {
    let n = dst.len().min(src.len());
    let (dst, src) = (&mut dst[..n], &src[..n]);
    let g = S::f32s::splat(simd, gain);
    let mut d_chunks = dst.chunks_exact_mut(S::f32s::LEN);
    let mut s_chunks = src.chunks_exact(S::f32s::LEN);
    for (d, s) in (&mut d_chunks).zip(&mut s_chunks) {
        (S::f32s::from_slice(simd, s) * g).store_slice(d);
    }
    scalar::copy_scaled(d_chunks.into_remainder(), s_chunks.remainder(), gain);
}

#[inline(always)]
fn k_add<S: Simd>(simd: S, dst: &mut [f32], src: &[f32]) {
    let n = dst.len().min(src.len());
    let (dst, src) = (&mut dst[..n], &src[..n]);
    let mut d_chunks = dst.chunks_exact_mut(S::f32s::LEN);
    let mut s_chunks = src.chunks_exact(S::f32s::LEN);
    for (d, s) in (&mut d_chunks).zip(&mut s_chunks) {
        let r = S::f32s::from_slice(simd, d) + S::f32s::from_slice(simd, s);
        r.store_slice(d);
    }
    scalar::add(d_chunks.into_remainder(), s_chunks.remainder());
}

#[inline(always)]
fn k_add_scaled<S: Simd>(simd: S, dst: &mut [f32], src: &[f32], gain: f32) {
    let n = dst.len().min(src.len());
    let (dst, src) = (&mut dst[..n], &src[..n]);
    let g = S::f32s::splat(simd, gain);
    let mut d_chunks = dst.chunks_exact_mut(S::f32s::LEN);
    let mut s_chunks = src.chunks_exact(S::f32s::LEN);
    for (d, s) in (&mut d_chunks).zip(&mut s_chunks) {
        let prod = S::f32s::from_slice(simd, s) * g;
        let r = S::f32s::from_slice(simd, d) + prod;
        r.store_slice(d);
    }
    scalar::add_scaled(d_chunks.into_remainder(), s_chunks.remainder(), gain);
}

#[inline(always)]
fn k_multiply_each<S: Simd>(simd: S, dst: &mut [f32], src: &[f32]) {
    let n = dst.len().min(src.len());
    let (dst, src) = (&mut dst[..n], &src[..n]);
    let mut d_chunks = dst.chunks_exact_mut(S::f32s::LEN);
    let mut s_chunks = src.chunks_exact(S::f32s::LEN);
    for (d, s) in (&mut d_chunks).zip(&mut s_chunks) {
        let r = S::f32s::from_slice(simd, d) * S::f32s::from_slice(simd, s);
        r.store_slice(d);
    }
    scalar::multiply_each(d_chunks.into_remainder(), s_chunks.remainder());
}

#[inline(always)]
fn k_abs_peak<S: Simd>(simd: S, src: &[f32]) -> f32 {
    let mut acc = S::f32s::splat(simd, 0.0);
    let mut chunks = src.chunks_exact(S::f32s::LEN);
    for c in &mut chunks {
        // `max_precise` keeps `acc` where the lane is NaN; the plain `max` may take the NaN.
        acc = acc.max_precise(S::f32s::from_slice(simd, c).abs());
    }
    acc.reduce_max().max(scalar::abs_peak(chunks.remainder()))
}

/// `dst[i] *= gain`.
pub fn scale(dst: &mut [f32], gain: f32) {
    dispatch!(level(), simd => k_scale(simd, dst, gain));
}

/// `dst[i] = src[i] * gain`.
pub fn copy_scaled(dst: &mut [f32], src: &[f32], gain: f32) {
    dispatch!(level(), simd => k_copy_scaled(simd, dst, src, gain));
}

/// `dst[i] += src[i]`.
pub fn add(dst: &mut [f32], src: &[f32]) {
    dispatch!(level(), simd => k_add(simd, dst, src));
}

/// `dst[i] += src[i] * gain`.
pub fn add_scaled(dst: &mut [f32], src: &[f32], gain: f32) {
    dispatch!(level(), simd => k_add_scaled(simd, dst, src, gain));
}

/// `dst[i] *= src[i]`.
pub fn multiply_each(dst: &mut [f32], src: &[f32]) {
    dispatch!(level(), simd => k_multiply_each(simd, dst, src));
}

/// Largest absolute sample value (sample peak). `0.0` for an empty slice.
pub fn abs_peak(src: &[f32]) -> f32 {
    dispatch!(level(), simd => k_abs_peak(simd, src))
}

/// `(min, max)` of the slice, `(0.0, 0.0)` if empty.
pub fn min_max(src: &[f32]) -> (f32, f32) {
    // Order-independent; derived from two peak-style passes would cost more than one scalar
    // pass, and the legacy callers only use it on short analysis blocks.
    scalar::min_max(src)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random::Lcg48;

    fn data(n: usize, seed: i64) -> Vec<f32> {
        let mut r = Lcg48::new(seed);
        (0..n).map(|_| r.next_float() * 4.0 - 2.0).collect()
    }

    fn bits(v: &[f32]) -> Vec<u32> {
        v.iter().map(|x| x.to_bits()).collect()
    }

    #[test]
    fn simd_equals_scalar_bit_exact_for_all_lengths() {
        init();
        for n in 0..=131 {
            let a = data(n, 1 + n as i64);
            let b = data(n, 1000 + n as i64);
            let g = 0.731_f32;

            let (mut x, mut y) = (a.clone(), a.clone());
            scale(&mut x, g);
            scalar::scale(&mut y, g);
            assert_eq!(bits(&x), bits(&y), "multiply n={n}");

            let (mut x, mut y) = (vec![0.0; n], vec![0.0; n]);
            copy_scaled(&mut x, &b, g);
            scalar::copy_scaled(&mut y, &b, g);
            assert_eq!(bits(&x), bits(&y), "copy_scaled n={n}");

            let (mut x, mut y) = (a.clone(), a.clone());
            add(&mut x, &b);
            scalar::add(&mut y, &b);
            assert_eq!(bits(&x), bits(&y), "add n={n}");

            let (mut x, mut y) = (a.clone(), a.clone());
            add_scaled(&mut x, &b, g);
            scalar::add_scaled(&mut y, &b, g);
            assert_eq!(bits(&x), bits(&y), "add_scaled n={n}");

            let (mut x, mut y) = (a.clone(), a.clone());
            multiply_each(&mut x, &b);
            scalar::multiply_each(&mut y, &b);
            assert_eq!(bits(&x), bits(&y), "multiply_each n={n}");

            assert_eq!(
                abs_peak(&a).to_bits(),
                scalar::abs_peak(&a).to_bits(),
                "peak n={n}"
            );
        }
    }

    #[test]
    fn unaligned_subslices_work() {
        let a = data(200, 5);
        for off in 0..8 {
            let mut x = a.clone();
            let mut y = a.clone();
            scale(&mut x[off..], 0.5);
            scalar::scale(&mut y[off..], 0.5);
            assert_eq!(bits(&x), bits(&y));
        }
    }

    #[test]
    fn mismatched_lengths_use_the_shorter() {
        let mut d = vec![1.0f32; 10];
        add(&mut d, &[1.0; 4]);
        assert_eq!(&d[..4], &[2.0; 4]);
        assert_eq!(&d[4..], &[1.0; 6]);
    }

    #[test]
    fn peak_and_min_max() {
        assert_eq!(abs_peak(&[]), 0.0);
        assert_eq!(abs_peak(&[0.5, -2.5, 1.0]), 2.5);
        assert_eq!(abs_peak(&[f32::NAN, 0.25]), 0.25);
        assert_eq!(min_max(&[]), (0.0, 0.0));
        assert_eq!(min_max(&[1.0, -3.0, 2.0]), (-3.0, 2.0));
    }

    #[test]
    fn level_is_named() {
        init();
        assert!(!simd_level_name().is_empty());
    }

    #[test]
    fn a_nan_hides_no_peak_wherever_it_stands() {
        init();
        // Whole vectors of every width: loud, then NaN, then quiet.
        for lanes in [4, 8, 16, 32] {
            let mut x = vec![1.0f32; lanes];
            x.extend(vec![f32::NAN; lanes]);
            x.extend(vec![0.1f32; lanes]);
            assert_eq!(abs_peak(&x), 1.0, "{lanes} lanes");
            assert_eq!(min_max(&x), (0.1, 1.0));
        }
        for at in 0..64 {
            let mut x = data(64, 7);
            x[at] = f32::NAN;
            assert_eq!(abs_peak(&x), scalar::abs_peak(&x), "NaN at {at}");
        }
        assert_eq!(abs_peak(&[f32::NAN; 64]), 0.0);
    }
}
