//! Oversampling for alias-free non-linear processing.
//!
//! * [`Oversampler`]: a chain of rate doublings (2x/4x/8x/16x), each a pair of halfband
//!   filters, described by an [`OversamplePlan`] and made with [`OversamplePlan::build`]. Each
//!   doubling designs its filters from [`StageTargets`] (the [`TargetSet`] tables) and reports
//!   its (possibly fractional) delay; [`DelayRounding::WholeSamples`] pads the total to whole
//!   base-rate samples with a short all-pass fractional delay (HyperGood / HyperAmp / the
//!   shapers). Two halfband families: [`HalfbandFamily::MinimumPhase`] (elliptic halfband as
//!   two all-pass branches, designed from the published closed-form equations) and
//!   [`HalfbandFamily::LinearPhase`] (Kaiser-window design meeting the same targets). The
//!   halfband property (every other tap zero, `H(z) + H(-z) = 1`) is what makes a 2x step
//!   cheap: see Crochiere and Rabiner, *Multirate Digital Signal Processing*, 1983, ch. 4,
//!   and Vaidyanathan, *Multirate Systems and Filter Banks*, 1993, ch. 4-5.
//!
//!   # Design spec
//!   The targets are derived from one written requirement instead of a table of numbers:
//!
//!   * **Protected band:** 0 to [`AUDIBLE_TOP_HZ`] (20 kHz) at the lowest project rate we
//!     support, [`LOWEST_RATE_HZ`] (44.1 kHz). At higher rates the margin only grows.
//!   * **Alias rejection:** anything that a stage would fold (going down) or image (going up)
//!     into the protected band is attenuated by at least the set's level: [`TargetSet::Tight`]
//!     96 dB (the dynamic range of 16-bit audio: an alias of a full-scale tone ends below one
//!     16-bit step), [`TargetSet::Relaxed`] 72 dB (a cheaper set for real-time paths: 12
//!     bits, below the noise of a mix played at a normal level). Every stage meets the full
//!     level on its own, so the chain meets it at every fold.
//!   * **Transition band:** a stage that doubles from rate `r` to `2r` must pass `0..B` and
//!     stop `r - B .. r` (the mirror of the protected band `B` around `r/2`). For a halfband
//!     (symmetric about a quarter of the high rate) that is a width, as a fraction of the high
//!     rate, of `0.5 - B / r`: 0.0465 for the first doubling of 44.1 kHz, then 0.273, 0.387 and
//!     0.443. The later stages are wide and cheap because the band they protect is a small
//!     part of their rate.
//!   * **Pass-band ripple:** a halfband's pass-band ripple equals its stop-band ripple
//!     (`H(z) + H(-z) = 1`), so it is at most `10^(-dB/20)`: 0.0002 dB for Tight, 0.002 dB
//!     for Relaxed. Not chosen separately.
//!   * **Latency:** reported as the group delay at DC, computed in closed form (see
//!     [`dc_group_delay`]). [`DelayRounding::WholeSamples`] pads to a whole number of
//!     base-rate samples (the rule is in [`padding_for`]), so a host's delay compensation is
//!     exact.
//!
//!   The outputs of this design are pinned by the goldens `oversampler_runs.f32` and
//!   `oversampler_up_down.f32`. HyperION 1.x used other filters, so its projects do not render
//!   bit-identically here; the difference is inaudible. The elliptic halfband design is built
//!   on the arithmetic-geometric mean (see [`design_iir_halfband`]) and is checked against the
//!   coefficients of a series form of the same design (`iir_halfband.f64`).
//! * [`StreamingOversampler4x`]: the sample-by-sample 4x oversampler of the producer/voice
//!   effects (129-tap Kaiser, latency exactly 32).
//!
//! Building allocates; [`Oversampler::upsample`] and [`Oversampler::downsample_into`] never do.

use crate::spectral::bessel_i0;
use core::f64::consts::PI;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

// ---------------------------------------------------------------------------------------
// Halfband design
// ---------------------------------------------------------------------------------------

/// Which halfband filters an [`Oversampler`] uses at every doubling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalfbandFamily {
    /// Symmetric FIR (Kaiser window): constant group delay, more delay overall.
    LinearPhase,
    /// Elliptic halfband from two all-pass branches, one of them a sample behind: little
    /// delay, phase bends near the band edge.
    MinimumPhase,
}

/// Designs a polyphase all-pass halfband low-pass. Returns the first-order all-pass
/// coefficients of the direct path followed by those of the delayed path.
///
/// `transition` is the normalised transition width (fraction of the stage sample rate,
/// `0 < tw <= 0.5`), `stopband_db` the stop-band level (negative dB).
///
/// # Method
/// An elliptic (Cauer) halfband low-pass of odd order `n` splits into two all-pass branches,
/// `H(z) = 0.5 (A0(z^2) + z^-1 A1(z^2))`, each a cascade of first-order sections in `z^2`
/// (Valenzuela and Constantinides, "Digital signal processing schemes for efficient
/// interpolation and decimation", IEE Proc. G 130(6), 1983; Regalia, Mitra and Vaidyanathan,
/// "The digital all-pass filter: a versatile signal processing building block", Proc. IEEE
/// 76(1), 1988). The design here works with Jacobi elliptic functions directly:
///
/// 1. **Selectivity.** The pass band ends at `wp = pi/2 - pi tw` and the stop band starts at
///    its mirror `pi - wp`. After the bilinear map their ratio is
///    `k = tan(wp/2) / tan((pi - wp)/2) = tan^2(wp/2)` ([`selectivity`]).
/// 2. **Order.** In a halfband the pass-band and stop-band ripples are tied
///    (`|H|^2 + |H(-z)|^2 = 1`), so with stop-band amplitude `ds` the pass-band and stop-band
///    ripple factors are `ds / sqrt(1 - ds^2)` and `sqrt(1 - ds^2) / ds`; their ratio is the
///    discrimination `k1 = ds^2 / (1 - ds^2)`. The elliptic degree equation gives the least
///    order as `n >= (K'(k1) / K(k1)) / (K'(k) / K(k))`, with `K` the complete elliptic
///    integral and `K'` its complement; we take the next odd integer, at least 3
///    ([`halfband_order`]).
/// 3. **Sections.** The poles sit at `u_i = 2 i K(k) / n`, `i = 1 ..= (n - 1)/2`. With
///    `sn, cn, dn` the Jacobi functions of `u_i` at modulus `k`, the section's pole radius in
///    `z^2` follows from `alpha_i = cn dn / (1 + k sn^2)` as `a_i = (1 - alpha_i) / (1 +
///    alpha_i)` ([`section_coefficient`]). Our derivation: the usual form
///    `sqrt((1 - k w^2)(1 - w^2/k)) / (1 + w^2)` with `w = sqrt(k) sn` reduces to this through
///    `1 - k^2 sn^2 = dn^2` and `1 - sn^2 = cn^2`.
/// 4. **Branches.** The poles interlace between the branches: odd `i` go to the direct path,
///    even `i` to the delayed one, each in increasing `i`.
///
/// `K` and the Jacobi functions come from the arithmetic-geometric mean and the descending
/// Landen sequence (Abramowitz and Stegun, *Handbook of Mathematical Functions*, 1964, 16.4
/// and 17.6), which converge quadratically; [`Agm`] stops when the two means agree to the
/// working precision.
pub fn design_iir_halfband(transition: f64, stopband_db: f64) -> (Vec<f64>, Vec<f64>) {
    let k = selectivity(transition);
    let order = halfband_order(k, stopband_db);
    let agm = Agm::new(k);
    let step = 2.0 * agm.quarter_period() / order as f64;
    let mut direct = Vec::new();
    let mut delayed = Vec::new();
    for pole in 1..=(order - 1) / 2 {
        let a = section_coefficient(&agm, k, step * pole as f64);
        if pole % 2 == 1 {
            direct.push(a);
        } else {
            delayed.push(a);
        }
    }
    (direct, delayed)
}

/// Elliptic selectivity `k = tan^2(wp/2)` of the halfband with pass-band edge
/// `wp = pi/2 - pi tw`.
fn selectivity(transition: f64) -> f64 {
    let half_edge = 0.25 * PI - 0.5 * PI * transition;
    half_edge.tan().powi(2)
}

/// Least odd order (at least 3) whose elliptic halfband reaches `stopband_db`.
fn halfband_order(k: f64, stopband_db: f64) -> i64 {
    let ds2 = 10f64.powf(stopband_db / 10.0);
    let discrimination = ds2 / (1.0 - ds2);
    let least = period_ratio(discrimination) / period_ratio(k);
    let mut order = least.ceil() as i64;
    if order % 2 == 0 {
        order += 1;
    }
    order.max(3)
}

/// `K'(k) / K(k)`: with `K(k) = pi / (2 M(1, k'))` and `K'(k) = pi / (2 M(1, k))` this is
/// `M(1, k') / M(1, k)`, `M` the arithmetic-geometric mean.
/// The complement is passed as is: rebuilding `k` from `k'` would lose a small `k` entirely.
fn period_ratio(k: f64) -> f64 {
    let k_prime = (1.0 - k * k).sqrt();
    Agm::from_pair(k, k_prime).mean() / Agm::from_pair(k_prime, k).mean()
}

/// Section coefficient at pole position `u` (see step 3 of [`design_iir_halfband`]).
fn section_coefficient(agm: &Agm, k: f64, u: f64) -> f64 {
    let (sn, cn, dn) = agm.jacobi(u);
    let alpha = cn * dn / (1.0 + k * sn * sn);
    (1.0 - alpha) / (1.0 + alpha)
}

/// The arithmetic-geometric mean sequence of `1` and `k' = sqrt(1 - k^2)` for modulus `k`,
/// kept so that both `K(k)` and the Jacobi functions at that modulus can be read from it.
struct Agm {
    /// Arithmetic means `a_0 = 1, a_1, ..`.
    a: [f64; Agm::MAX_STEPS + 1],
    /// Half differences `c_0 = k, c_j = (a_{j-1} - b_{j-1}) / 2`.
    c: [f64; Agm::MAX_STEPS + 1],
    /// Index of the last step taken.
    last: usize,
}

impl Agm {
    /// The means meet quadratically: from `k' = 1e-300` it takes about 10 steps, so 24 is
    /// only a guard.
    const MAX_STEPS: usize = 24;

    fn new(k: f64) -> Self {
        Self::from_pair(k, (1.0 - k * k).sqrt())
    }

    /// The sequence for modulus `k` with its complement `k_prime` given.
    fn from_pair(k: f64, k_prime: f64) -> Self {
        let mut a = [0.0; Self::MAX_STEPS + 1];
        let mut c = [0.0; Self::MAX_STEPS + 1];
        a[0] = 1.0;
        c[0] = k;
        let mut b = k_prime;
        let mut last = 0;
        // Stop once the half difference is below the precision of the mean (or vanishes).
        while last < Self::MAX_STEPS && c[last] > a[last] * f64::EPSILON {
            let (prev_a, prev_b) = (a[last], b);
            last += 1;
            a[last] = 0.5 * (prev_a + prev_b);
            c[last] = 0.5 * (prev_a - prev_b);
            b = (prev_a * prev_b).sqrt();
        }
        Self { a, c, last }
    }

    /// The common limit `M(1, k')`.
    fn mean(&self) -> f64 {
        self.a[self.last]
    }

    /// Complete elliptic integral of the first kind, `K(k) = pi / (2 M(1, k'))`.
    fn quarter_period(&self) -> f64 {
        0.5 * PI / self.mean()
    }

    /// `(sn, cn, dn)` of `u`: start from the amplitude `phi_N = 2^N a_N u` and walk the Landen
    /// sequence back, `phi_{j-1} = (phi_j + asin(c_j / a_j sin phi_j)) / 2`; then
    /// `sn = sin phi_0`, `cn = cos phi_0` and `dn = sqrt(1 - k^2 sn^2)` (`k = c_0`). The
    /// quotient form of `dn` is avoided: it turns into 0/0 as `u` nears `K`.
    fn jacobi(&self, u: f64) -> (f64, f64, f64) {
        let mut phi = u * self.mean() * f64::from(1u32 << self.last);
        for j in (1..=self.last).rev() {
            phi = 0.5 * (phi + (self.c[j] / self.a[j] * phi.sin()).asin());
        }
        let (sn, cn) = phi.sin_cos();
        let k = self.c[0];
        let dn = (1.0 - k * k * sn * sn).sqrt();
        (sn, cn, dn)
    }
}

/// Complex response of the polyphase IIR halfband `0.5 (A0(z²) + z⁻¹ A1(z²))` at normalised
/// frequency `f` (cycles per sample of the *high* rate).
pub fn iir_halfband_response(direct: &[f64], delayed: &[f64], f: f64) -> (f64, f64) {
    let w = 2.0 * PI * f;
    let z2 = (-2.0 * w).cos();
    let z2i = (-2.0 * w).sin();
    let chain = |coeffs: &[f64]| -> (f64, f64) {
        let (mut re, mut im) = (1.0f64, 0.0f64);
        for &a in coeffs {
            // (a + z^-2) / (1 + a z^-2)
            let (nr, ni) = (a + z2, z2i);
            let (dr, di) = (1.0 + a * z2, a * z2i);
            let den = dr * dr + di * di;
            let (sr, si) = ((nr * dr + ni * di) / den, (ni * dr - nr * di) / den);
            let (tr, ti) = (re * sr - im * si, re * si + im * sr);
            re = tr;
            im = ti;
        }
        (re, im)
    };
    let (a0r, a0i) = chain(direct);
    let (a1r, a1i) = chain(delayed);
    let (zr, zi) = ((-w).cos(), (-w).sin());
    let (dr, di) = (a1r * zr - a1i * zi, a1r * zi + a1i * zr);
    (0.5 * (a0r + dr), 0.5 * (a0i + di))
}

/// Group delay at DC, in samples of the high rate, of the polyphase IIR halfband
/// `0.5 (A0(z²) + z⁻¹ A1(z²))`, in closed form.
///
/// A first-order all-pass `(a + z⁻¹) / (1 + a z⁻¹)` has the group delay
/// `(1 - a²) / (1 + 2a cos w + a²)`, which is `(1 - a) / (1 + a)` at `w = 0`; in `z²` every
/// section counts twice. Both branches have gain 1 and phase 0 at DC, so the phase of their
/// mean is, to first order in `w`, the mean of their phases: the halfband's delay at DC is
/// `(tau0 + 1 + tau1) / 2`, the `1` being the `z⁻¹` in front of the second branch. Exact, with
/// no read-out frequency to choose.
pub fn dc_group_delay(direct: &[f64], delayed: &[f64]) -> f64 {
    let branch =
        |coeffs: &[f64]| -> f64 { coeffs.iter().map(|a| 2.0 * (1.0 - a) / (1.0 + a)).sum() };
    0.5 * (branch(direct) + 1.0 + branch(delayed))
}

/// Designs a linear-phase halfband FIR low-pass (Kaiser window). Returns taps `h[0..=order]`
/// with `order = 4m + 2`, centre tap at `order/2` (odd), every other even-offset tap exactly
/// zero and unity DC gain.
///
/// Kaiser's formulas are estimates: the design is measured against the stop band`stopband_db`
/// and the pass-band ripple of an equiripple halfband. When it falls short, the
/// window is made stronger first, in 0.5 dB steps at the same length (the latency stays);
/// only when that cannot reach both is the filter made longer (by 4 taps at a time) and the
/// windows tried again. Allocates.
pub fn design_fir_halfband(transition: f64, stopband_db: f64) -> Vec<f32> {
    design_fir_halfband_stepped(transition, stopband_db, 4)
}

/// [`design_fir_halfband`] whose order only grows in steps of `order_step` (a multiple of 4,
/// at least 4). An oversampler stage at `2^(n+1)` times the base rate passes `4 << n` so a
/// longer filter adds whole base-rate samples of latency and the total stays an integer.
///
/// The design measures itself on a 2048-point grid per try, which takes hundreds of
/// milliseconds for the tighter stages, and every `prepare` of an oversampling plug-in asks
/// for the same few filters (one per stage, factor and quality): each one is designed once
/// per process and kept, later calls copy the kept taps.
pub fn design_fir_halfband_stepped(
    transition: f64,
    stopband_db: f64,
    order_step: usize,
) -> Vec<f32> {
    /// (transition bits, stop band bits, order step) to the designed taps.
    type Designs = HashMap<(u64, u64, usize), Arc<[f32]>>;
    static DESIGNS: OnceLock<Mutex<Designs>> = OnceLock::new();
    let key = (transition.to_bits(), stopband_db.to_bits(), order_step);
    let designs = DESIGNS.get_or_init(Mutex::default);
    let kept = designs
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(taps) = kept {
        return taps.to_vec();
    }
    // Designed outside the lock: another thread asking for another filter does not wait.
    let taps: Arc<[f32]> = design_measured(transition, stopband_db, order_step).into();
    designs
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, Arc::clone(&taps));
    taps.to_vec()
}

#[cfg(test)]
thread_local! {
    /// Designs this thread ran (not taken from the kept ones).
    static DESIGNED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// The design of [`design_fir_halfband_stepped`], every time.
fn design_measured(transition: f64, stopband_db: f64, order_step: usize) -> Vec<f32> {
    #[cfg(test)]
    DESIGNED.with(|n| n.set(n.get() + 1));
    let target = (-stopband_db).max(21.0);
    let order_step = order_step.max(4).next_multiple_of(4);
    let base = kaiser_order(transition, target);
    let windows = |order: usize| {
        (0..=20u8).find_map(|step| {
            let taps = kaiser_halfband(order, target + 0.5 * f64::from(step));
            halfband_meets(&taps, transition, target).then_some(taps)
        })
    };
    let mut order = base;
    for _ in 0..=40 {
        if let Some(taps) = windows(order) {
            return taps;
        }
        order += order_step;
    }
    kaiser_halfband(order, target + 10.0)
}

/// Whether halfband taps reach `att` dB of stop band (from `0.25 + tw/2`) and keep the
/// pass band (to `0.25 - tw/2`) within `10^(-att/20)` of unity, on a 2048-point grid. The
/// rounding floor of f32 taps (about -135 dB) caps the stop-band check.
fn halfband_meets(taps: &[f32], transition: f64, att: f64) -> bool {
    const POINTS: usize = 2048;
    let delta = 10f64.powf(-att / 20.0).max(1e-7);
    let stop_limit = 10f64.powf(-att.min(135.0) / 20.0);
    let c = (taps.len() / 2) as f64;
    (0..=POINTS).all(|i| {
        let f = 0.5 * i as f64 / POINTS as f64;
        // Linear phase: the response is real about the centre tap.
        let m: f64 = taps
            .iter()
            .enumerate()
            .map(|(k, &v)| f64::from(v) * (2.0 * PI * f * (k as f64 - c)).cos())
            .sum();
        if f >= 0.25 + transition / 2.0 {
            m.abs() <= stop_limit
        } else if f <= 0.25 - transition / 2.0 {
            (m - 1.0).abs() <= delta
        } else {
            true
        }
    })
}

/// Kaiser's order estimate for `att` dB (positive) over `transition`, rounded up to `4m + 2`.
fn kaiser_order(transition: f64, att: f64) -> usize {
    let n_est = ((att - 7.95) / (14.36 * transition)).ceil().max(2.0) as usize;
    let m = n_est.saturating_sub(2).div_ceil(4);
    4 * m + 2
}

/// The Kaiser-window halfband of `order` (`4m + 2`) with the window of `window_att` dB.
fn kaiser_halfband(order: usize, window_att: f64) -> Vec<f32> {
    let beta = if window_att > 50.0 {
        0.1102 * (window_att - 8.7)
    } else {
        0.5842 * (window_att - 21.0).powf(0.4) + 0.07886 * (window_att - 21.0)
    };
    let c = (order / 2) as f64;
    let i0b = bessel_i0(beta);
    let mut h: Vec<f64> = (0..=order)
        .map(|k| {
            let t = k as f64 - c;
            let r = t / c;
            let w = bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0b;
            if t == 0.0 {
                0.5
            } else if (t as i64) % 2 == 0 {
                0.0
            } else {
                (PI * t / 2.0).sin() / (PI * t) * w
            }
        })
        .collect();
    let sum: f64 = h.iter().sum();
    for v in &mut h {
        *v /= sum;
    }
    h.iter().map(|v| *v as f32).collect()
}

// ---------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------

/// Newest-first history with contiguous access (doubled ring).
#[derive(Clone, Debug)]
struct History {
    buf: Vec<f32>,
    len: usize,
    pos: usize,
}

impl History {
    fn new(len: usize) -> Self {
        let len = len.max(1);
        Self {
            buf: vec![0.0; 2 * len],
            len,
            pos: 0,
        }
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.pos = 0;
    }

    #[inline(always)]
    fn push(&mut self, v: f32) {
        self.pos = if self.pos == 0 {
            self.len - 1
        } else {
            self.pos - 1
        };
        self.buf[self.pos] = v;
        self.buf[self.pos + self.len] = v;
    }

    /// `x[0]` is the newest sample.
    #[inline(always)]
    fn slice(&self) -> &[f32] {
        &self.buf[self.pos..self.pos + self.len]
    }
}

/// Runs `x` through a series of first-order all-pass sections `(a + z^-1)/(1 + a z^-1)` in
/// transposed form (one state word per section; Regalia, Mitra and Vaidyanathan, Proc. IEEE
/// 76(1), 1988).
#[inline(always)]
fn allpass_chain(coeffs: &[f32], state: &mut [f32], mut x: f32) -> f32 {
    for (a, v) in coeffs.iter().zip(state.iter_mut()) {
        let out = *a * x + *v;
        *v = x - *a * out;
        x = out;
    }
    x
}

// ---------------------------------------------------------------------------------------
// 2x stages
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct IirHalf {
    up_c: Vec<f32>,
    up_direct: usize,
    up_state: Vec<f32>,
    down_c: Vec<f32>,
    down_direct: usize,
    down_state: Vec<f32>,
    down_delay: f32,
    latency: f64,
}

impl IirHalf {
    fn new(tw_up: f64, db_up: f64, tw_down: f64, db_down: f64) -> Self {
        let (ud, ul) = design_iir_halfband(tw_up, db_up);
        let (dd, dl) = design_iir_halfband(tw_down, db_down);
        let latency = dc_group_delay(&ud, &ul) + dc_group_delay(&dd, &dl);
        let up_c: Vec<f32> = ud.iter().chain(&ul).map(|v| *v as f32).collect();
        let down_c: Vec<f32> = dd.iter().chain(&dl).map(|v| *v as f32).collect();
        Self {
            up_state: vec![0.0; up_c.len()],
            down_state: vec![0.0; down_c.len()],
            up_direct: ud.len(),
            down_direct: dd.len(),
            up_c,
            down_c,
            down_delay: 0.0,
            latency,
        }
    }

    fn reset(&mut self) {
        self.up_state.fill(0.0);
        self.down_state.fill(0.0);
        self.down_delay = 0.0;
    }

    fn up(&mut self, input: &[f32], out: &mut [f32]) {
        let (cd, cl) = self.up_c.split_at(self.up_direct);
        let (sd, sl) = self.up_state.split_at_mut(self.up_direct);
        for (i, &x) in input.iter().enumerate() {
            out[2 * i] = allpass_chain(cd, sd, x);
            out[2 * i + 1] = allpass_chain(cl, sl, x);
        }
        for s in &mut self.up_state {
            *s = crate::num::flush_tiny(*s);
        }
    }

    fn down(&mut self, input: &[f32], out: &mut [f32]) {
        let (cd, cl) = self.down_c.split_at(self.down_direct);
        let (sd, sl) = self.down_state.split_at_mut(self.down_direct);
        let mut delay = self.down_delay;
        for (i, o) in out.iter_mut().enumerate() {
            let direct = allpass_chain(cd, sd, input[2 * i]);
            let delayed = allpass_chain(cl, sl, input[2 * i + 1]);
            *o = (delay + direct) * 0.5;
            delay = delayed;
        }
        self.down_delay = delay;
        for s in &mut self.down_state {
            *s = crate::num::flush_tiny(*s);
        }
    }
}

/// A linear-phase half-band FIR pair (one for 2x up, one for 2x down) run in polyphase form.
/// In a half-band filter every odd tap is zero except the centre one, so the even taps make
/// one branch (a plain dot product at the low rate) and the odd branch is the centre tap on a
/// pure delay of `(centre - 1) / 2` low-rate samples.
#[derive(Clone, Debug)]
struct FirHalfband {
    up_even: Vec<f32>,
    up_centre: f32,
    up_m: usize,
    up_hist: History,
    down_even: Vec<f32>,
    down_centre: f32,
    down_m: usize,
    down_even_hist: History,
    down_odd_hist: History,
    latency: f64,
}

impl FirHalfband {
    /// `stage` is the stage index (rate `2^(stage+1)`): orders grow in steps of whole
    /// base-rate samples of latency.
    fn new(tw_up: f64, db_up: f64, tw_down: f64, db_down: f64, stage: usize) -> Self {
        let step = 4 << stage;
        let up = design_fir_halfband_stepped(tw_up, db_up, step);
        let down = design_fir_halfband_stepped(tw_down, db_down, step);
        let split = |h: &[f32]| -> (Vec<f32>, f32, usize) {
            let order = h.len() - 1;
            let c = order / 2;
            let even: Vec<f32> = h.iter().step_by(2).copied().collect();
            (even, h[c], (c - 1) / 2)
        };
        let (up_even, up_centre, up_m) = split(&up);
        let (down_even, down_centre, down_m) = split(&down);
        let latency = (up.len() - 1 + down.len() - 1) as f64 * 0.5;
        Self {
            up_hist: History::new(up_even.len().max(up_m + 1)),
            down_even_hist: History::new(down_even.len()),
            down_odd_hist: History::new(down_m + 1),
            up_even,
            up_centre,
            up_m,
            down_even,
            down_centre,
            down_m,
            latency,
        }
    }

    fn reset(&mut self) {
        self.up_hist.clear();
        self.down_even_hist.clear();
        self.down_odd_hist.clear();
    }

    fn up(&mut self, input: &[f32], out: &mut [f32]) {
        for (i, &x) in input.iter().enumerate() {
            self.up_hist.push(x);
            let h = self.up_hist.slice();
            let mut acc = 0.0f32;
            for (c, v) in self.up_even.iter().zip(h) {
                acc += c * v;
            }
            out[2 * i] = 2.0 * acc;
            out[2 * i + 1] = 2.0 * self.up_centre * h[self.up_m];
        }
    }

    fn down(&mut self, input: &[f32], out: &mut [f32]) {
        for (i, o) in out.iter_mut().enumerate() {
            self.down_even_hist.push(input[2 * i]);
            // The odd-phase sample is only needed `down_m + 1` samples later: read the oldest
            // before pushing the new one.
            let odd_old = self.down_odd_hist.slice()[self.down_m];
            self.down_odd_hist.push(input[2 * i + 1]);
            let he = self.down_even_hist.slice();
            let mut acc = 0.0f32;
            for (c, v) in self.down_even.iter().zip(he) {
                acc += c * v;
            }
            *o = acc + self.down_centre * odd_old;
        }
    }
}

#[derive(Clone, Debug)]
enum HalfStage {
    Elliptic(IirHalf),
    Fir(FirHalfband),
}

impl HalfStage {
    fn latency(&self) -> f64 {
        match self {
            Self::Elliptic(s) => s.latency,
            Self::Fir(s) => s.latency,
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Elliptic(s) => s.reset(),
            Self::Fir(s) => s.reset(),
        }
    }

    fn up(&mut self, input: &[f32], out: &mut [f32]) {
        match self {
            Self::Elliptic(s) => s.up(input, out),
            Self::Fir(s) => s.up(input, out),
        }
    }

    fn down(&mut self, input: &[f32], out: &mut [f32]) {
        match self {
            Self::Elliptic(s) => s.down(input, out),
            Self::Fir(s) => s.down(input, out),
        }
    }
}

/// Delay by a fraction of a sample, used to round the oversampler's latency up to whole
/// samples: a whole-sample delay line and a Thiran all-pass for the fraction.
///
/// # Why an all-pass
/// The pad runs at the base rate, where the protected band reaches 0.45 of the rate. An FIR
/// interpolator (Lagrange) loses treble there: a cubic Lagrange delay of 1.5 samples is
/// `H = 9/8 cos(w/2) - 1/8 cos(3w/2)`, -3.3 dB at 16 kHz and -8.4 dB at 20 kHz at 48 kHz.
/// A Thiran all-pass (J.-P. Thiran, "Recursive digital filters with maximally flat group
/// delay", IEEE Trans. Circuit Theory 18(6), 1971; T. I. Laakso, V. Välimäki, M. Karjalainen
/// and U. K. Laine, "Splitting the unit delay", IEEE Signal Processing Magazine 13(1), 1996)
/// has a gain of exactly 1 at every frequency and a group delay that is maximally flat at DC,
/// so the delay the host compensates is exact for the low and middle band and the treble keeps
/// its level; only its phase bends near Nyquist.
///
/// Order 2 for a fractional part `D` in `[1, 2)` (stable for `D > 1`, a pure one-sample delay
/// at `D = 1`), order 1 for `D` in `(0, 1)`:
///
/// ```text
/// order 2: a1 = -2 (D - 2) / (D + 1),  a2 = (D - 1)(D - 2) / ((D + 1)(D + 2)),
///          H(z) = (a2 + a1 z^-1 + z^-2) / (1 + a1 z^-1 + a2 z^-2)
/// order 1: a1 = (1 - D) / (1 + D),      H(z) = (a1 + z^-1) / (1 + a1 z^-1)
/// ```
///
/// The recursion runs in `f64`; its state is cleared once both words fall below
/// [`QUIET_FLOOR`](crate::num::QUIET_FLOOR), so a silent tail ends in exact zeros.
#[derive(Clone, Debug)]
struct LatencyTrim {
    hist: History,
    int_delay: usize,
    /// Numerator `b0, b1, b2` and denominator `a1, a2` of the all-pass.
    b: [f64; 3],
    a: [f64; 2],
    /// Last two inputs and outputs of the all-pass.
    x: [f64; 2],
    y: [f64; 2],
    active: bool,
}

impl LatencyTrim {
    fn new(delay: f32) -> Self {
        let mut d = Self {
            hist: History::new(8),
            int_delay: 0,
            b: [1.0, 0.0, 0.0],
            a: [0.0; 2],
            x: [0.0; 2],
            y: [0.0; 2],
            active: false,
        };
        d.set(delay);
        d
    }

    fn set(&mut self, delay: f32) {
        self.active = delay > 0.0;
        let delay = f64::from(delay.max(0.0));
        let whole = delay.floor();
        let rest = delay - whole;
        if whole >= 1.0 {
            // Order 2 on `rest + 1`, the rest of the delay in the line.
            let d = rest + 1.0;
            let a1 = -2.0 * (d - 2.0) / (d + 1.0);
            let a2 = (d - 1.0) * (d - 2.0) / ((d + 1.0) * (d + 2.0));
            self.int_delay = whole as usize - 1;
            self.b = [a2, a1, 1.0];
            self.a = [a1, a2];
        } else if rest > 0.0 {
            let a1 = (1.0 - rest) / (1.0 + rest);
            self.int_delay = 0;
            self.b = [a1, 1.0, 0.0];
            self.a = [a1, 0.0];
        } else {
            self.int_delay = 0;
            self.b = [1.0, 0.0, 0.0];
            self.a = [0.0; 2];
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        if !self.active {
            return;
        }
        let floor = crate::num::QUIET_FLOOR;
        for s in samples {
            let x0 = f64::from(*s);
            let y0 = self.b[0] * x0 + self.b[1] * self.x[0] + self.b[2] * self.x[1]
                - self.a[0] * self.y[0]
                - self.a[1] * self.y[1];
            self.x = [x0, self.x[0]];
            self.y = if y0.abs() < floor && self.y[0].abs() < floor {
                [0.0, 0.0]
            } else {
                [y0, self.y[0]]
            };
            self.hist.push(self.y[0] as f32);
            *s = self.hist.slice()[self.int_delay];
        }
    }

    fn reset(&mut self) {
        self.hist.clear();
        self.x = [0.0; 2];
        self.y = [0.0; 2];
    }
}

// ---------------------------------------------------------------------------------------
// Oversampler
// ---------------------------------------------------------------------------------------

/// Which table of halfband targets an [`Oversampler`] designs its filters from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetSet {
    /// Narrow transitions and deep stop bands ([`TIGHT_TARGETS`]).
    Tight,
    /// Wider transitions and shallower stop bands, fewer filter sections ([`RELAXED_TARGETS`]).
    Relaxed,
}

/// What an [`Oversampler`] does with the delay its filters leave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayRounding {
    /// Adds a short fractional delay so the total is a whole number of base-rate samples,
    /// which a host can compensate exactly.
    WholeSamples,
    /// Keeps the delay the filters make (often a fraction of a sample).
    AsDesigned,
}

/// Everything an [`Oversampler`] is made from; [`build`](Self::build) makes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OversamplePlan {
    /// How many times the rate is doubled: the factor is `2^doublings` (0 passes the
    /// signal through, at most 4 are used).
    pub doublings: usize,
    /// Halfband filters of every doubling.
    pub family: HalfbandFamily,
    /// Targets the filters of every doubling are designed to.
    pub targets: TargetSet,
    /// Whether the total delay is rounded up to whole samples.
    pub delay: DelayRounding,
}

/// Filter targets of one 2x stage: `(transition width, stop band in dB)` of the filter that
/// goes up and of the one that comes back down. Widths are fractions of the stage's high rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageTargets {
    /// Interpolation filter of the stage.
    pub up: (f64, f64),
    /// Decimation filter of the stage.
    pub down: (f64, f64),
}

const fn stage(up: (f64, f64), down: (f64, f64)) -> StageTargets {
    StageTargets { up, down }
}

/// Top of the band the oversampler keeps free of aliases (the module's design spec).
pub const AUDIBLE_TOP_HZ: f64 = 20_000.0;
/// The lowest project rate the spec is written for; higher rates only add margin.
pub const LOWEST_RATE_HZ: f64 = 44_100.0;
/// Alias rejection of [`TargetSet::Tight`] in dB (16-bit dynamic range, see the module doc).
pub const TIGHT_REJECTION_DB: f64 = 96.0;
/// Alias rejection of [`TargetSet::Relaxed`] in dB (12 bits, see the module doc).
pub const RELAXED_REJECTION_DB: f64 = 72.0;

/// Transition width (fraction of the stage's high rate) of doubling `stage` (0 = 2x): the
/// stage doubles from `2^stage * LOWEST_RATE_HZ` and must stop the mirror of the protected
/// band, `0.5 - B / r_in`.
const fn stage_transition(stage: usize) -> f64 {
    0.5 - AUDIBLE_TOP_HZ / (LOWEST_RATE_HZ * (1u32 << stage) as f64)
}

/// The four doublings of a set that rejects aliases by `rejection_db` (up and down alike:
/// both an image left in by the interpolator and an alias let through by the decimator end
/// up in the protected band).
const fn targets_for(rejection_db: f64) -> [StageTargets; 4] {
    [
        same_both_ways(0, rejection_db),
        same_both_ways(1, rejection_db),
        same_both_ways(2, rejection_db),
        same_both_ways(3, rejection_db),
    ]
}

const fn same_both_ways(n: usize, rejection_db: f64) -> StageTargets {
    let t = (stage_transition(n), -rejection_db);
    stage(t, t)
}

/// The per-stage targets of [`TargetSet::Tight`], 2x first, derived from the module's design
/// spec ([`TIGHT_REJECTION_DB`] over the band up to [`AUDIBLE_TOP_HZ`]).
pub const TIGHT_TARGETS: [StageTargets; 4] = targets_for(TIGHT_REJECTION_DB);

/// The per-stage targets of [`TargetSet::Relaxed`] ([`RELAXED_REJECTION_DB`], same band).
pub const RELAXED_TARGETS: [StageTargets; 4] = targets_for(RELAXED_REJECTION_DB);

impl TargetSet {
    /// The targets of every doubling in this set, 2x first.
    pub fn targets(self) -> &'static [StageTargets; 4] {
        match self {
            Self::Tight => &TIGHT_TARGETS,
            Self::Relaxed => &RELAXED_TARGETS,
        }
    }
}

/// The padding that takes a delay of `delay` base-rate samples to a whole number of samples:
///
/// * A delay that is whole to within the resolution of the `f32` it is reported in
///   (`f32::EPSILON` relative, at least one sample's worth) needs none: a host cannot see a
///   smaller error.
/// * Any other delay is padded past the next whole sample to the one after it, so the pad is
///   always between 1 and 2 samples. The pad is a second-order Thiran all-pass
///   ([`LatencyTrim`]): flat gain, and stable with a well-behaved phase exactly when its delay
///   lies between 1 and 2 (T. I. Laakso, V. Välimäki, M. Karjalainen and U. K. Laine,
///   "Splitting the unit delay", IEEE Signal Processing Magazine 13(1), 1996). One rule for
///   every fraction keeps the quality the same whatever the filters' delay is, for at most one
///   sample more.
fn padding_for(delay: f64) -> f64 {
    let resolution = f64::from(f32::EPSILON) * delay.abs().max(1.0);
    if (delay - delay.round()).abs() <= resolution {
        0.0
    } else {
        delay.ceil() - delay + 1.0
    }
}

/// Block oversampler for one channel, made by [`OversamplePlan::build`].
///
/// ```
/// use hyperion_dsp::oversample::{DelayRounding, HalfbandFamily, OversamplePlan, TargetSet};
/// let plan = OversamplePlan {
///     doublings: 2,
///     family: HalfbandFamily::MinimumPhase,
///     targets: TargetSet::Tight,
///     delay: DelayRounding::WholeSamples,
/// };
/// let mut os = plan.build(256);
/// let input = vec![0.1f32; 256];
/// let mut output = vec![0.0f32; 256];
/// let up = os.upsample(&input);   // 1024 samples at 4x
/// for s in up.iter_mut() { *s = s.tanh(); }
/// os.downsample_into(&mut output);
/// ```
#[derive(Clone, Debug)]
pub struct Oversampler {
    stages: Vec<HalfStage>,
    bufs: Vec<Vec<f32>>,
    max_block: usize,
    block: usize,
    filter_delay: f64,
    fractional: Option<LatencyTrim>,
    /// What [`latency`](Self::latency) reports: the filters' delay plus the pad (a whole
    /// number when padded).
    reported: f32,
    passthrough: Vec<f32>,
}

impl OversamplePlan {
    /// Makes the oversampler this plan describes, for blocks of at most `max_block` base-rate
    /// samples. Designs (or reuses) the filters and allocates every buffer here, so the
    /// processing calls never allocate.
    pub fn build(self, max_block: usize) -> Oversampler {
        Oversampler::from_plan(self, max_block)
    }
}

impl Oversampler {
    fn from_plan(plan: OversamplePlan, max_block: usize) -> Self {
        let targets = &plan.targets.targets()[..plan.doublings.min(4)];
        let stages: Vec<HalfStage> = targets
            .iter()
            .enumerate()
            .map(|(n, t)| {
                let ((tw_up, db_up), (tw_down, db_down)) = (t.up, t.down);
                match plan.family {
                    HalfbandFamily::MinimumPhase => {
                        HalfStage::Elliptic(IirHalf::new(tw_up, db_up, tw_down, db_down))
                    }
                    HalfbandFamily::LinearPhase => {
                        HalfStage::Fir(FirHalfband::new(tw_up, db_up, tw_down, db_down, n))
                    }
                }
            })
            .collect();
        let bufs = (1..=stages.len())
            .map(|k| vec![0.0f32; max_block << k])
            .collect();
        // Stage `k` (1-based) runs at `2^k` times the base rate.
        let filter_delay = stages
            .iter()
            .zip(1..)
            .fold(0.0, |sum, (s, k)| sum + s.latency() / f64::from(1u32 << k));
        let (fractional, reported) = match plan.delay {
            DelayRounding::WholeSamples => {
                let pad = padding_for(filter_delay);
                // Filters plus pad are whole by construction: report that whole number.
                let total = (filter_delay + pad).round() as f32;
                (Some(LatencyTrim::new(pad as f32)), total)
            }
            DelayRounding::AsDesigned => (None, filter_delay as f32),
        };
        Self {
            passthrough: if stages.is_empty() {
                vec![0.0; max_block]
            } else {
                Vec::new()
            },
            stages,
            bufs,
            max_block,
            block: 0,
            filter_delay,
            fractional,
            reported,
        }
    }

    /// Oversampling factor (`2^stages`).
    pub fn factor(&self) -> usize {
        1 << self.stages.len()
    }

    /// Largest base-rate block accepted by [`upsample`](Self::upsample).
    pub fn max_block(&self) -> usize {
        self.max_block
    }

    /// Delay in base-rate samples, the whole-sample padding included when the plan asks
    /// for it.
    pub fn latency(&self) -> f32 {
        self.reported
    }

    /// Delay of the filters alone, before any whole-sample padding.
    pub fn filter_delay(&self) -> f32 {
        self.filter_delay as f32
    }

    /// Latency rounded to whole base-rate samples (what a host-reported latency should use).
    pub fn latency_samples(&self) -> usize {
        self.latency().round() as usize
    }

    /// Clears all filter state.
    pub fn reset(&mut self) {
        for s in &mut self.stages {
            s.reset();
        }
        if let Some(f) = &mut self.fractional {
            f.reset();
        }
    }

    /// Upsamples `input` (at most `max_block` samples) and returns the oversampled block
    /// (`input.len() * factor` samples) for in-place processing. Call
    /// [`downsample_into`](Self::downsample_into) afterwards with the same block length.
    pub fn upsample(&mut self, input: &[f32]) -> &mut [f32] {
        let n = input.len().min(self.max_block);
        self.block = n;
        if self.stages.is_empty() {
            self.passthrough[..n].copy_from_slice(&input[..n]);
            return &mut self.passthrough[..n];
        }
        let mut len = n;
        for i in 0..self.stages.len() {
            let (done, rest) = self.bufs.split_at_mut(i);
            let src: &[f32] = if i == 0 {
                &input[..n]
            } else {
                &done[i - 1][..len]
            };
            self.stages[i].up(src, &mut rest[0][..2 * len]);
            len *= 2;
        }
        let last = self.stages.len() - 1;
        &mut self.bufs[last][..len]
    }

    /// Downsamples the (processed) oversampled block back to the base rate into `output`
    /// (`output.len()` must equal the block length passed to `upsample`; shorter slices
    /// process only that many samples).
    pub fn downsample_into(&mut self, output: &mut [f32]) {
        let n = output.len().min(self.block);
        if self.stages.is_empty() {
            output[..n].copy_from_slice(&self.passthrough[..n]);
            return;
        }
        let mut len = n << self.stages.len();
        for i in (1..self.stages.len()).rev() {
            let (lower, upper) = self.bufs.split_at_mut(i);
            self.stages[i].down(&upper[0][..len], &mut lower[i - 1][..len / 2]);
            len /= 2;
        }
        self.stages[0].down(&self.bufs[0][..len], &mut output[..n]);
        if let Some(f) = &mut self.fractional {
            f.process(&mut output[..n]);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Streaming 4x
// ---------------------------------------------------------------------------------------

const S4_TAPS: usize = 129;
const S4_FACTOR: usize = 4;
/// Round-trip latency of [`StreamingOversampler4x`] in base-rate samples.
pub const STREAMING_4X_LATENCY: usize = (S4_TAPS - 1) / S4_FACTOR;
const S4_IN: usize = S4_TAPS.div_ceil(S4_FACTOR);
const S4_OUT: usize = S4_TAPS + S4_FACTOR;

/// Sample-by-sample 4x oversampler for one channel.
///
/// One linear-phase Kaiser FIR (129 taps at the 4x rate, cutoff 0.23 of the 4x Nyquist,
/// beta 9, about -63 dB stop band) interpolates and decimates; the round trip delays the signal
/// by exactly [`STREAMING_4X_LATENCY`] = 32 base-rate samples.
///
/// Both delay lines are mirrored (every sample is written twice, one ring length apart), so
/// each filter reads one contiguous slice and runs as a branch-free dot product against a
/// pre-reversed coefficient table (one table per interpolation phase, gain 4 folded in).
#[derive(Clone, Debug)]
pub struct StreamingOversampler4x {
    /// Interpolation phases, oldest-first, scaled by the factor; phase `p` uses `poly_len[p]`.
    poly: [[f32; S4_IN]; S4_FACTOR],
    poly_len: [usize; S4_FACTOR],
    /// Decimation filter, oldest-first.
    dec: [f32; S4_TAPS],
    inp: [f32; 2 * S4_IN],
    out: [f32; 2 * S4_OUT],
    in_pos: usize,
    out_pos: usize,
}

impl Default for StreamingOversampler4x {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingOversampler4x {
    /// Builds the filter tables.
    pub fn new() -> Self {
        let cutoff = 0.23f64;
        let beta = 9.0f64;
        let middle = (S4_TAPS - 1) as f64 * 0.5;
        let i0b = bessel_i0(beta);
        let mut raw = [0.0f64; S4_TAPS];
        let mut total = 0.0f64;
        for (n, r) in raw.iter_mut().enumerate() {
            let t = n as f64 - middle;
            let x = PI * cutoff * t;
            let sinc = if t.abs() < 1.0e-9 { 1.0 } else { x.sin() / x };
            let rr = 2.0 * n as f64 / (S4_TAPS - 1) as f64 - 1.0;
            let window = bessel_i0(beta * (1.0 - rr * rr).max(0.0).sqrt()) / i0b;
            *r = cutoff * sinc * window;
            total += *r;
        }
        let h: [f32; S4_TAPS] = core::array::from_fn(|k| (raw[k] / total) as f32);
        let mut poly = [[0.0f32; S4_IN]; S4_FACTOR];
        let mut poly_len = [0usize; S4_FACTOR];
        for (p, (row, len)) in poly.iter_mut().zip(&mut poly_len).enumerate() {
            *len = (S4_TAPS - p).div_ceil(S4_FACTOR);
            for j in 0..*len {
                // Power-of-two gain: folding it in is exact.
                row[*len - 1 - j] = h[p + S4_FACTOR * j] * S4_FACTOR as f32;
            }
        }
        let dec = core::array::from_fn(|i| h[S4_TAPS - 1 - i]);
        Self {
            poly,
            poly_len,
            dec,
            inp: [0.0; 2 * S4_IN],
            out: [0.0; 2 * S4_OUT],
            in_pos: 0,
            out_pos: 0,
        }
    }

    /// Clears the delay lines.
    pub fn reset(&mut self) {
        self.inp = [0.0; 2 * S4_IN];
        self.out = [0.0; 2 * S4_OUT];
        self.in_pos = 0;
        self.out_pos = 0;
    }

    /// Runs `f` on the four oversampled points of this sample and returns the decimated result
    /// (delayed by 32 samples relative to the input).
    #[inline]
    pub fn process<F: FnMut(f32) -> f32>(&mut self, input: f32, mut f: F) -> f32 {
        self.inp[self.in_pos] = input;
        self.inp[self.in_pos + S4_IN] = input;
        // Newest input sits at `newest`; the window of each phase ends there.
        let newest = self.in_pos + S4_IN;
        let first_out = self.out_pos;
        for (row, &len) in self.poly.iter().zip(&self.poly_len) {
            let acc = dot(&row[..len], &self.inp[newest + 1 - len..=newest]);
            let v = f(acc);
            self.out[self.out_pos] = v;
            self.out[self.out_pos + S4_OUT] = v;
            self.out_pos = if self.out_pos + 1 == S4_OUT {
                0
            } else {
                self.out_pos + 1
            };
        }
        self.in_pos = if self.in_pos + 1 == S4_IN {
            0
        } else {
            self.in_pos + 1
        };
        // Decimate from the first of this sample's four points backwards (129 points).
        let end = first_out + S4_OUT;
        dot(&self.dec, &self.out[end + 1 - S4_TAPS..=end])
    }
}

/// Dot product with eight independent accumulators (vectorises; summation order differs
/// from a plain loop only by float rounding).
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let mut ca = a.chunks_exact(8);
    let mut cb = b.chunks_exact(8);
    for (x, y) in (&mut ca).zip(&mut cb) {
        for k in 0..8 {
            acc[k] += x[k] * y[k];
        }
    }
    let mut s = (acc[0] + acc[4]) + (acc[1] + acc[5]) + ((acc[2] + acc[6]) + (acc[3] + acc[7]));
    for (x, y) in ca.remainder().iter().zip(cb.remainder()) {
        s += x * y;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectral::RealFft;
    use core::f64::consts::SQRT_2;

    fn sine(f: f64, sr: f64, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * PI * f * i as f64 / sr).sin() as f32)
            .collect()
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }

    fn run(os: &mut Oversampler, x: &[f32], block: usize) -> Vec<f32> {
        let mut y = vec![0.0; x.len()];
        for (xi, yi) in x.chunks(block).zip(y.chunks_mut(block)) {
            os.upsample(xi);
            os.downsample_into(yi);
        }
        y
    }

    #[test]
    fn iir_design_matches_halfband_symmetry_and_attenuation() {
        let (d, l) = design_iir_halfband(0.1, -90.0);
        assert!(d.len() + l.len() >= 3);
        assert!(d.iter().chain(&l).all(|a| (0.0..1.0).contains(a)));
        let mag = |f: f64| {
            let (re, im) = iir_halfband_response(&d, &l, f);
            re.hypot(im)
        };
        // passband flat, halfband point -3 dB, stop band below -90 dB (+ small margin)
        assert!((mag(0.01) - 1.0).abs() < 1e-3);
        assert!((20.0 * mag(0.25).log10() + 3.01).abs() < 0.1);
        let stop = 0.25 + 0.05;
        for i in 0..20 {
            let f = stop + i as f64 * 0.01;
            assert!(20.0 * mag(f.min(0.5)).log10() < -88.0, "f={f}");
        }
    }

    /// Every stage the oversampler builds (both qualities, both kinds, up and down, up to
    /// 16x), as `(transition, stop-band dB, stage)` in the order `OversamplePlan::build` designs
    /// them.
    fn stage_specs() -> Vec<(f64, f64, usize)> {
        let mut out = Vec::new();
        for quality in [TargetSet::Tight, TargetSet::Relaxed] {
            for (n, t) in quality.targets().iter().enumerate() {
                out.push((t.up.0, t.up.1, n));
                out.push((t.down.0, t.down.1, n));
            }
        }
        out
    }

    fn setup(
        doublings: usize,
        family: HalfbandFamily,
        targets: TargetSet,
        delay: DelayRounding,
    ) -> OversamplePlan {
        OversamplePlan {
            doublings,
            family,
            targets,
            delay,
        }
    }

    /// The tables are the design spec written out: every stage rejects by the set's level in
    /// both directions, and its transition width is `0.5 - B / r_in` (the protected band
    /// mirrored about half the stage's input rate). Guards against a slip in the derivation.
    #[test]
    fn target_tables_follow_the_spec() {
        for (table, db) in [
            (&TIGHT_TARGETS, TIGHT_REJECTION_DB),
            (&RELAXED_TARGETS, RELAXED_REJECTION_DB),
        ] {
            for (n, t) in table.iter().enumerate() {
                let input_rate = LOWEST_RATE_HZ * f64::from(1u32 << n);
                let width = 0.5 - AUDIBLE_TOP_HZ / input_rate;
                assert!((t.up.0 - width).abs() < 1e-15, "stage {n}");
                assert_eq!(t.up, t.down, "stage {n}");
                assert_eq!(t.up.1, -db);
                // Pass edge of the stage, in Hz: exactly the protected band.
                let pass_hz = (0.25 - t.up.0 / 2.0) * 2.0 * input_rate;
                assert!(
                    (pass_hz - AUDIBLE_TOP_HZ).abs() < 1e-6,
                    "stage {n}: {pass_hz}"
                );
            }
        }
        assert!((TIGHT_TARGETS[0].up.0 - 0.046_485).abs() < 1e-6);
    }

    /// The padding rule: whole delays get none, every other one a pad between 1 and 2 that
    /// makes the total whole.
    #[test]
    fn padding_rule_lands_on_whole_samples_with_a_centred_pad() {
        assert_eq!(padding_for(0.0), 0.0);
        assert_eq!(padding_for(23.0), 0.0);
        assert_eq!(padding_for(23.0 + 1e-9), 0.0);
        for d in [0.001, 0.25, 0.5, 0.618, 0.75, 0.999, 7.3, 41.999_9] {
            let pad = padding_for(d);
            assert!(pad > 1.0 && pad < 2.0, "{d}: {pad}");
            let total = d + pad;
            assert!((total - total.round()).abs() < 1e-12, "{d}: {total}");
        }
    }

    /// The closed-form DC group delay equals the measured slope of the phase near DC.
    #[test]
    fn dc_group_delay_matches_the_phase_slope() {
        for (tw, db) in [(0.046, -96.0), (0.27, -72.0), (0.1, -60.0), (0.44, -96.0)] {
            let (d, l) = design_iir_halfband(tw, db);
            let f = 1e-6;
            let (re, im) = iir_halfband_response(&d, &l, f);
            let measured = -im.atan2(re) / (2.0 * PI * f);
            let closed = dc_group_delay(&d, &l);
            assert!(
                (measured - closed).abs() < 1e-6,
                "{tw} {db}: {measured} vs {closed}"
            );
        }
    }

    /// Fills the top-rate buffer with a tone that the oversampler would fold onto `fold_hz` of
    /// the base rate, and returns the output level relative to the tone, in dB, after the
    /// filters have settled.
    fn folded_level_db(plan: OversamplePlan, base_rate: f64, tone_hz: f64) -> f64 {
        let block = 256;
        let mut os = plan.build(block);
        let top_rate = base_rate * os.factor() as f64;
        let silence = vec![0.0f32; block];
        let mut y = vec![0.0f32; block];
        let mut at = 0usize;
        let mut energy = 0.0f64;
        let mut count = 0usize;
        for b in 0..24 {
            let up = os.upsample(&silence);
            for (k, s) in up.iter_mut().enumerate() {
                *s = (2.0 * PI * tone_hz * (at + k) as f64 / top_rate).sin() as f32;
            }
            at += up.len();
            os.downsample_into(&mut y);
            if b >= 16 {
                energy += y.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
                count += y.len();
            }
        }
        // A unit sine has an RMS of 1/sqrt 2.
        let rms = (energy / count as f64).sqrt();
        20.0 * (rms * SQRT_2).max(1e-12).log10()
    }

    /// Alias rejection measured against the spec, end to end: for every plan, tones above the
    /// base rate's Nyquist that fold onto 1 kHz, 10 kHz and 19.9 kHz of a 44.1 kHz project come
    /// out at least the set's level down (the f32 arithmetic floor caps the check at -120 dB).
    #[test]
    fn alias_rejection_meets_the_spec_end_to_end() {
        let base = LOWEST_RATE_HZ;
        for family in [HalfbandFamily::MinimumPhase, HalfbandFamily::LinearPhase] {
            for (targets, db) in [
                (TargetSet::Tight, TIGHT_REJECTION_DB),
                (TargetSet::Relaxed, RELAXED_REJECTION_DB),
            ] {
                for doublings in 1..=4usize {
                    let plan = setup(doublings, family, targets, DelayRounding::AsDesigned);
                    let top = base * f64::from(1u32 << doublings);
                    for fold in [1_000.0, 10_000.0, 19_900.0] {
                        // Images of `fold` around every multiple of the base rate, up to the
                        // top rate's Nyquist.
                        let mut k = 1.0;
                        while k * base - fold < top / 2.0 {
                            for tone in [k * base - fold, k * base + fold] {
                                if tone >= top / 2.0 {
                                    continue;
                                }
                                let level = folded_level_db(plan, base, tone);
                                assert!(
                                    level <= -db.min(120.0) + 0.5,
                                    "{family:?} {targets:?} x{}: {tone} Hz -> {level:.1} dB",
                                    1 << doublings
                                );
                            }
                            k += 1.0;
                        }
                    }
                }
            }
        }
    }

    /// PDC: the reported latency is the real delay. A linear-phase chain puts an impulse's
    /// peak exactly at the reported (whole) latency; a minimum-phase chain delays a low tone
    /// by the reported latency to within a hundredth of a sample.
    #[test]
    fn reported_latency_is_the_real_delay() {
        for targets in [TargetSet::Tight, TargetSet::Relaxed] {
            for doublings in 1..=4usize {
                let plan = setup(
                    doublings,
                    HalfbandFamily::LinearPhase,
                    targets,
                    DelayRounding::WholeSamples,
                );
                let mut os = plan.build(512);
                let reported = os.latency();
                assert_eq!(
                    reported,
                    reported.round(),
                    "{targets:?} x{}",
                    1 << doublings
                );
                assert_eq!(os.latency_samples() as f32, reported);
                let mut x = vec![0.0f32; 1024];
                x[10] = 1.0;
                let y = run(&mut os, &x, 512);
                let peak = (0..y.len())
                    .max_by(|&a, &b| y[a].abs().total_cmp(&y[b].abs()))
                    .unwrap_or(0);
                assert_eq!(
                    peak,
                    10 + os.latency_samples(),
                    "{targets:?} x{}",
                    1 << doublings
                );
                // Symmetric about the peak when the filters alone are already whole (no
                // fractional trim): linear phase around exactly that delay. With a fractional
                // trim the all-pass is not linear-phase near Nyquist, so the phase delay below
                // is the proof instead.
                if os.filter_delay().fract() == 0.0 {
                    for k in 1..8 {
                        assert!((y[peak - k] - y[peak + k]).abs() < 1e-4);
                    }
                }
                for family in [HalfbandFamily::MinimumPhase, HalfbandFamily::LinearPhase] {
                    let plan = setup(doublings, family, targets, DelayRounding::WholeSamples);
                    let mut os = plan.build(256);
                    let reported = f64::from(os.latency());
                    assert_eq!(reported, reported.round());
                    let measured = measured_delay(&mut os, 100.0, 48_000.0);
                    assert!(
                        (measured - reported).abs() < 0.01,
                        "{family:?} {targets:?} x{}: measured {measured} reported {reported}",
                        1 << doublings
                    );
                }
            }
        }
    }

    /// The whole-sample pad keeps the protected band flat: a round trip at 44.1 and 48 kHz
    /// passes 1 kHz to 20 kHz within 0.05 dB of unity for every set, family and factor (a
    /// cubic Lagrange pad of 1.5 samples lost 8 dB at 20 kHz).
    #[test]
    fn padded_round_trip_keeps_the_protected_band_flat() {
        for rate in [44_100.0, 48_000.0] {
            for targets in [TargetSet::Tight, TargetSet::Relaxed] {
                for family in [HalfbandFamily::MinimumPhase, HalfbandFamily::LinearPhase] {
                    for doublings in 1..=4usize {
                        let plan = setup(doublings, family, targets, DelayRounding::WholeSamples);
                        for hz in [1_000.0, 10_000.0, 16_000.0, 18_000.0, 20_000.0] {
                            let mut os = plan.build(256);
                            let gain = round_trip_gain(&mut os, hz, rate);
                            assert!(
                                (20.0 * gain.log10()).abs() < 0.05,
                                "{family:?} {targets:?} x{} at {rate}: {hz} Hz {:.3} dB",
                                1 << doublings,
                                20.0 * gain.log10()
                            );
                        }
                    }
                }
            }
        }
    }

    /// A live path at 2x or 4x and an export at 8x (HyperGood) are the same sound: aligned by
    /// their reported latencies, the round trips have the same level to 20 kHz (measured: equal
    /// to 0.00001 dB) and the same delay to 16 kHz within 0.03 samples (measured: at most 0.023,
    /// at 44.1 kHz). Above that the minimum-phase chains part in phase only: 0.24 samples (39
    /// degrees) at 20 kHz and 44.1 kHz.
    #[test]
    fn factors_differ_only_in_phase_near_the_band_edge() {
        // Gain (dB) and phase delay beyond the reported latency (samples) at `hz`. The Hann
        // window keeps partial periods and the double-frequency term out of the correlation.
        let response = |doublings: usize, hz: f64, rate: f64| -> (f64, f64) {
            let plan = setup(
                doublings,
                HalfbandFamily::MinimumPhase,
                TargetSet::Tight,
                DelayRounding::WholeSamples,
            );
            let mut os = plan.build(256);
            let latency = f64::from(os.latency());
            let (settle, window) = (4_096usize, 16_384usize);
            let y = run(&mut os, &sine(hz, rate, settle + window), 256);
            let w = 2.0 * PI * hz / rate;
            let (mut s, mut c) = (0.0f64, 0.0f64);
            for (i, v) in y[settle..].iter().enumerate() {
                let hann = 0.5 - 0.5 * (2.0 * PI * i as f64 / window as f64).cos();
                let p = w * ((settle + i) as f64 - latency);
                s += hann * f64::from(*v) * p.sin();
                c += hann * f64::from(*v) * p.cos();
            }
            // The window's mean is 1/2, the sine's product with itself another 1/2.
            let gain = 4.0 * s.hypot(c) / window as f64;
            (20.0 * gain.log10(), (-c).atan2(s) / w)
        };
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            for hz in [
                100.0, 1_000.0, 5_000.0, 10_000.0, 12_500.0, 16_000.0, 20_000.0,
            ] {
                let (export_db, export_delay) = response(3, hz, rate);
                for doublings in [1, 2] {
                    let (live_db, live_delay) = response(doublings, hz, rate);
                    let level = export_db - live_db;
                    assert!(
                        level.abs() < 0.001,
                        "x{} at {rate}: {hz} Hz level {level:.5} dB",
                        1 << doublings
                    );
                    let delay = export_delay - live_delay;
                    assert!(
                        hz > 16_000.0 || delay.abs() < 0.03,
                        "x{} at {rate}: {hz} Hz delay {delay:.5} samples",
                        1 << doublings
                    );
                }
            }
        }
    }

    /// Steady-state gain of the round trip at `hz` (amplitude from the sine and cosine
    /// correlations).
    fn round_trip_gain(os: &mut Oversampler, hz: f64, rate: f64) -> f64 {
        let n = 16_384;
        let x: Vec<f32> = (0..n)
            .map(|i| (2.0 * PI * hz * i as f64 / rate).sin() as f32)
            .collect();
        let y = run(os, &x, 256);
        let w = 2.0 * PI * hz / rate;
        let (start, end) = (4096, n);
        let (mut s, mut c) = (0.0f64, 0.0f64);
        for (i, v) in y.iter().enumerate().take(end).skip(start) {
            let p = w * i as f64;
            s += f64::from(*v) * p.sin();
            c += f64::from(*v) * p.cos();
        }
        2.0 * s.hypot(c) / (end - start) as f64
    }

    /// Phase delay of the round trip at `hz`, in base-rate samples (from the steady-state
    /// response to a sine, by correlation with the sine and the cosine).
    fn measured_delay(os: &mut Oversampler, hz: f64, rate: f64) -> f64 {
        let n = 48_000;
        let x: Vec<f32> = (0..n)
            .map(|i| (2.0 * PI * hz * i as f64 / rate).sin() as f32)
            .collect();
        let y = run(os, &x, 256);
        let w = 2.0 * PI * hz / rate;
        let (mut s, mut c) = (0.0f64, 0.0f64);
        // Whole periods only, after the start.
        let period = (rate / hz) as usize;
        let start = 4 * period;
        let end = start + 400 * period;
        for (i, v) in y.iter().enumerate().take(end).skip(start) {
            let p = w * i as f64;
            s += f64::from(*v) * p.sin();
            c += f64::from(*v) * p.cos();
        }
        // y = sin(w (i - d)) = sin(wi) cos(wd) - cos(wi) sin(wd).
        let phase = (-c).atan2(s);
        phase / w
    }

    /// Worst stop-band level (dB, from `0.25 + tw/2` to Nyquist) and worst pass-band
    /// deviation (linear, from DC to `0.25 - tw/2`) of a magnitude response, frequencies as
    /// a fraction of the high rate.
    fn band_edges(mag: impl Fn(f64) -> f64, tw: f64) -> (f64, f64) {
        const POINTS: usize = 4000;
        let mut stop = 0.0f64;
        let mut pass = 0.0f64;
        for i in 0..=POINTS {
            let f = 0.5 * i as f64 / POINTS as f64;
            if f >= 0.25 + tw / 2.0 {
                stop = stop.max(mag(f));
            } else if f <= 0.25 - tw / 2.0 {
                pass = pass.max((mag(f) - 1.0).abs());
            }
        }
        (20.0 * stop.max(1e-300).log10(), pass)
    }

    /// Every halfband stage reaches its specified stop-band level,
    /// and its pass-band ripple is no larger than an equiripple halfband with that stop band
    /// would have (a halfband's pass-band and stop-band ripple are equal, `10^(dB/20)`).
    #[test]
    fn every_stage_meets_its_stop_band_and_ripple_targets() {
        for (tw, db, n) in stage_specs() {
            let delta = 10f64.powf(db / 20.0);
            let h: Vec<f64> = design_fir_halfband_stepped(tw, db, 4 << n)
                .iter()
                .map(|&v| f64::from(v))
                .collect();
            let fir = |f: f64| {
                let (re, im) = h.iter().enumerate().fold((0.0, 0.0), |(re, im), (k, v)| {
                    let w = -2.0 * PI * f * k as f64;
                    (re + v * w.cos(), im + v * w.sin())
                });
                f64::hypot(re, im)
            };
            let (stop, pass) = band_edges(fir, tw);
            // The taps are stored as f32: allow their rounding floor (about -140 dB).
            assert!(
                stop <= db.max(-135.0) + 1e-9,
                "FIR tw {tw} target {db} dB: stop band {stop:.2} dB"
            );
            assert!(
                pass <= delta.max(1e-7),
                "FIR tw {tw} target {db} dB: pass band ripple {pass:.3e} > {delta:.3e}"
            );
            let (d, l) = design_iir_halfband(tw, db);
            let iir = |f: f64| {
                let (re, im) = iir_halfband_response(&d, &l, f);
                re.hypot(im)
            };
            let (stop, pass) = band_edges(iir, tw);
            assert!(
                stop <= db + 1e-9,
                "IIR tw {tw} target {db} dB: stop band {stop:.2} dB"
            );
            assert!(
                pass <= delta,
                "IIR tw {tw} target {db} dB: pass band ripple {pass:.3e} > {delta:.3e}"
            );
        }
    }

    /// With the halfband lengths above: where a stage's filter had to grow past Kaiser's estimate,
    /// the latency grew by whole base-rate samples only (its fraction is the estimate's), and
    /// with the integer trim an impulse comes out exactly at the reported latency.
    #[test]
    fn fir_growth_keeps_the_latency_fraction() {
        let specs = stage_specs();
        for (q, quality) in [TargetSet::Tight, TargetSet::Relaxed]
            .into_iter()
            .enumerate()
        {
            for factor in 1..=4usize {
                let estimate: f64 = specs[q * 8..q * 8 + 2 * factor]
                    .iter()
                    .map(|&(tw, db, n)| {
                        kaiser_order(tw, (-db).max(21.0)) as f64 * 0.5 / f64::from(2u32 << n)
                    })
                    .sum();
                let os = setup(
                    factor,
                    HalfbandFamily::LinearPhase,
                    quality,
                    DelayRounding::AsDesigned,
                )
                .build(256);
                let grown = f64::from(os.latency()) - estimate;
                assert!(
                    grown >= -1e-6 && (grown - grown.round()).abs() < 1e-6,
                    "{factor} {quality:?}: grew by {grown}"
                );
                let mut os = setup(
                    factor,
                    HalfbandFamily::LinearPhase,
                    quality,
                    DelayRounding::WholeSamples,
                )
                .build(256);
                let mut input = vec![0.0f32; 256];
                input[0] = 1.0;
                os.upsample(&input);
                let mut buf = vec![0.0f32; 256];
                os.downsample_into(&mut buf);
                let peak = (0..buf.len())
                    .max_by(|&a, &b| buf[a].abs().total_cmp(&buf[b].abs()))
                    .unwrap_or(0);
                assert_eq!(peak as f32, os.latency(), "{factor} {quality:?}");
            }
        }
    }

    /// A saturator's prepare once designed its FIR stages on the UI thread on every session
    /// compile (365 ms). A filter is designed once per process; the next oversampler with the
    /// same stages designs nothing and gets the same taps.
    #[test]
    fn a_fir_design_is_made_once_and_kept() {
        let designed = || DESIGNED.with(core::cell::Cell::get);
        // Parameters no other test asks for, so this thread designs it first.
        let before = designed();
        let first = design_fir_halfband_stepped(0.123_456_7, -77.7, 8);
        assert_eq!(designed(), before + 1);
        let again = design_fir_halfband_stepped(0.123_456_7, -77.7, 8);
        assert_eq!(designed(), before + 1, "taken from the kept design");
        assert_eq!(first, again);
        assert_eq!(first, design_measured(0.123_456_7, -77.7, 8));
        // A full 16x maximum-quality FIR oversampler: built once (by this or another test),
        // the next one designs none of its eight filters.
        let warm = setup(
            4,
            HalfbandFamily::LinearPhase,
            TargetSet::Tight,
            DelayRounding::WholeSamples,
        )
        .build(256);
        let before = designed();
        let os = setup(
            4,
            HalfbandFamily::LinearPhase,
            TargetSet::Tight,
            DelayRounding::WholeSamples,
        )
        .build(256);
        assert_eq!(designed(), before);
        assert_eq!(os.latency(), warm.latency());
    }

    #[test]
    fn fir_design_is_halfband_with_unit_dc() {
        let h = design_fir_halfband(0.1, -90.0);
        let order = h.len() - 1;
        assert_eq!(order % 4, 2);
        let c = order / 2;
        assert!((h.iter().sum::<f32>() - 1.0).abs() < 1e-6);
        for (k, v) in h.iter().enumerate() {
            if k != c && (k as i64 - c as i64) % 2 == 0 {
                assert_eq!(*v, 0.0);
            }
            assert!((h[k] - h[order - k]).abs() < 1e-7);
        }
        // stop band
        let mut fft = RealFft::new(4096).unwrap();
        let mut m = vec![0.0; fft.bins()];
        fft.magnitudes(&h, &mut m);
        let stop_bin = (0.30 * 4096.0) as usize;
        let worst = m[stop_bin..].iter().fold(0.0f32, |a, b| a.max(*b));
        assert!(20.0 * worst.log10() < -85.0, "{}", 20.0 * worst.log10());
    }

    #[test]
    fn factors_and_latency_reporting() {
        let os = setup(
            0,
            HalfbandFamily::LinearPhase,
            TargetSet::Tight,
            DelayRounding::AsDesigned,
        )
        .build(64);
        assert_eq!(os.factor(), 1);
        assert_eq!(os.latency(), 0.0);
        for kind in [HalfbandFamily::LinearPhase, HalfbandFamily::MinimumPhase] {
            for log2 in 1..=3 {
                let os = setup(log2, kind, TargetSet::Tight, DelayRounding::WholeSamples).build(64);
                assert_eq!(os.factor(), 1 << log2);
                let l = os.latency();
                assert!(
                    (l - l.round()).abs() < 1e-4,
                    "{kind:?} x{} -> {l}",
                    1 << log2
                );
                assert!(l >= os.filter_delay());
                assert!(l - os.filter_delay() < 2.0);
            }
        }
        // FIR 2x: latency = (orderUp + orderDown)/2 high-rate samples / 2.
        let os = setup(
            1,
            HalfbandFamily::LinearPhase,
            TargetSet::Tight,
            DelayRounding::AsDesigned,
        )
        .build(64);
        let (tw, db) = TIGHT_TARGETS[0].up;
        let up = design_fir_halfband(tw, db).len() - 1;
        let (tw, db) = TIGHT_TARGETS[0].down;
        let down = design_fir_halfband(tw, db).len() - 1;
        assert!((os.latency() - (up + down) as f32 * 0.25).abs() < 1e-5);
    }

    #[test]
    fn round_trip_is_a_delayed_copy_in_the_passband() {
        for kind in [HalfbandFamily::LinearPhase, HalfbandFamily::MinimumPhase] {
            for log2 in 1..=3 {
                let mut os =
                    setup(log2, kind, TargetSet::Tight, DelayRounding::WholeSamples).build(128);
                let x = sine(1000.0, 48000.0, 4800);
                let y = run(&mut os, &x, 100);
                let lat = os.latency_samples();
                // The IIR halfband is not linear-phase; at 1 kHz the delay equals the DC group
                // delay to within a fraction of a sample, so compare RMS of the aligned error
                // against a 5 % budget and require the level to be preserved.
                let seg = 2400..4400;
                let level = rms(&y[seg.clone()]) / rms(&x[seg.clone()]);
                assert!(
                    (level - 1.0).abs() < 0.01,
                    "{kind:?} x{} level {level}",
                    1 << log2
                );
                let err: Vec<f32> = seg.clone().map(|i| y[i] - x[i - lat]).collect();
                assert!(
                    rms(&err) / rms(&x[seg]) < 0.08,
                    "{kind:?} x{}: {}",
                    1 << log2,
                    rms(&err)
                );
            }
        }
    }

    #[test]
    fn linear_phase_fir_hits_integer_latency_exactly() {
        let mut os = setup(
            2,
            HalfbandFamily::LinearPhase,
            TargetSet::Tight,
            DelayRounding::WholeSamples,
        )
        .build(256);
        let mut x = vec![0.0f32; 1024];
        x[100] = 1.0;
        let y = run(&mut os, &x, 256);
        let (peak_i, _) =
            y.iter().enumerate().fold(
                (0, 0.0f32),
                |a, (i, v)| if v.abs() > a.1 { (i, v.abs()) } else { a },
            );
        assert_eq!(peak_i, 100 + os.latency_samples());
    }

    #[test]
    fn out_of_band_content_is_removed_by_down_stage() {
        // A component at 0.7 of the *oversampled* Nyquist (inside the 4x band, outside base).
        let mut os = setup(
            2,
            HalfbandFamily::MinimumPhase,
            TargetSet::Tight,
            DelayRounding::AsDesigned,
        )
        .build(512);
        let x = vec![0.0f32; 512];
        let up = os.upsample(&x);
        let tone = sine(0.35 * 48000.0 * 4.0, 48000.0 * 4.0, up.len());
        up.copy_from_slice(&tone);
        let mut y = vec![0.0; 512];
        os.downsample_into(&mut y);
        // second block to get past start-up transients
        let up = os.upsample(&x);
        up.copy_from_slice(&sine(0.35 * 48000.0 * 4.0, 48000.0 * 4.0, 4 * 512));
        os.downsample_into(&mut y);
        assert!(rms(&y[100..]) < 1e-3, "{}", rms(&y[100..]));
    }

    #[test]
    fn nonlinear_processing_reduces_aliasing() {
        // Hard clipping a 9 kHz sine at 48 kHz creates harmonics that fold back; with 4x
        // oversampling the folded energy at e.g. 3 kHz-ish bins is much lower.
        let n = 4096;
        let x: Vec<f32> = sine(9000.0, 48000.0, n).iter().map(|v| v * 1.5).collect();
        let clip = |v: f32| v.clamp(-1.0, 1.0);
        let plain: Vec<f32> = x.iter().map(|v| clip(*v)).collect();
        let mut os = setup(
            2,
            HalfbandFamily::MinimumPhase,
            TargetSet::Tight,
            DelayRounding::WholeSamples,
        )
        .build(256);
        let mut over = vec![0.0; n];
        for (xi, yi) in x.chunks(256).zip(over.chunks_mut(256)) {
            let up = os.upsample(xi);
            for s in up.iter_mut() {
                *s = clip(*s);
            }
            os.downsample_into(yi);
        }
        let m = 2048;
        let mut fft = RealFft::new(m).unwrap();
        let mut hann = vec![0.0; m];
        crate::spectral::periodic_hann(&mut hann);
        let mut spec_energy = |sig: &[f32], bins: core::ops::Range<usize>| -> f32 {
            let w: Vec<f32> = sig[512..512 + m]
                .iter()
                .zip(&hann)
                .map(|(a, b)| a * b)
                .collect();
            let mut mags = vec![0.0; fft.bins()];
            fft.magnitudes(&w, &mut mags);
            mags[bins].iter().map(|v| v * v).sum()
        };
        // The 5th harmonic (45 kHz) folds to 3 kHz = bin 128 of a 2048-point FFT at 48 kHz.
        let band = 110..146;
        let a = spec_energy(&plain, band.clone());
        let b = spec_energy(&over, band);
        assert!(b < a * 0.05, "plain {a} vs oversampled {b}");
    }

    #[test]
    fn streaming_4x_latency_is_exactly_32_and_dc_is_unity() {
        assert_eq!(STREAMING_4X_LATENCY, 32);
        let mut s = StreamingOversampler4x::new();
        let mut y = Vec::new();
        for i in 0..200 {
            y.push(s.process(if i == 0 { 1.0 } else { 0.0 }, |v| v));
        }
        let (peak_i, peak) =
            y.iter().enumerate().fold(
                (0, 0.0f32),
                |a, (i, v)| if v.abs() > a.1 { (i, v.abs()) } else { a },
            );
        assert_eq!(peak_i, 32);
        assert!(peak > 0.5);
        s.reset();
        let mut last = 0.0;
        for _ in 0..400 {
            last = s.process(0.5, |v| v);
        }
        assert!((last - 0.5).abs() < 1e-3, "{last}");
    }

    #[test]
    fn streaming_4x_passes_sine_and_runs_fn_four_times() {
        let mut s = StreamingOversampler4x::new();
        let x = sine(1000.0, 48000.0, 2000);
        let mut calls = 0;
        let y: Vec<f32> = x
            .iter()
            .map(|v| {
                s.process(*v, |p| {
                    calls += 1;
                    p
                })
            })
            .collect();
        assert_eq!(calls, 8000);
        for i in 500..1500 {
            assert!((y[i] - x[i - 32]).abs() < 0.01, "i={i}");
        }
    }

    #[test]
    fn streaming_4x_matches_reference_ring_implementation() {
        // The original ring-buffer form (one branchy index per tap), kept as the reference.
        let s4 = StreamingOversampler4x::new();
        let mut h = [0.0f32; S4_TAPS];
        for (i, v) in s4.dec.iter().enumerate() {
            h[S4_TAPS - 1 - i] = *v;
        }
        let (mut inp, mut out) = ([0.0f32; S4_IN], [0.0f32; S4_OUT]);
        let (mut ip, mut op) = (0usize, 0usize);
        let mut fast = StreamingOversampler4x::new();
        let shape = |v: f32| (1.7 * v).tanh();
        let mut worst = 0.0f32;
        for n in 0..6000 {
            let x = ((n as f32 * 0.37).sin() + 0.4 * (n as f32 * 2.1).sin()) * 0.8;
            inp[ip] = x;
            for phase in 0..S4_FACTOR {
                let (mut acc, mut idx, mut k) = (0.0f32, ip, phase);
                while k < S4_TAPS {
                    acc += h[k] * inp[idx];
                    idx = if idx == 0 { S4_IN - 1 } else { idx - 1 };
                    k += S4_FACTOR;
                }
                out[op] = shape(acc * S4_FACTOR as f32);
                op = (op + 1) % S4_OUT;
            }
            ip = (ip + 1) % S4_IN;
            let (mut acc, mut idx) = (0.0f32, (op + S4_OUT - S4_FACTOR) % S4_OUT);
            for hk in h {
                acc += hk * out[idx];
                idx = if idx == 0 { S4_OUT - 1 } else { idx - 1 };
            }
            let y = fast.process(x, shape);
            worst = worst.max((y - acc).abs());
        }
        assert!(worst < 2e-6, "worst {worst}");
    }

    /// Prints the reported-latency table (`cargo test -p hyperion-dsp -- --ignored --nocapture`).
    #[test]
    #[ignore = "diagnostic output only"]
    fn print_latency_table() {
        for kind in [HalfbandFamily::MinimumPhase, HalfbandFamily::LinearPhase] {
            for quality in [TargetSet::Tight, TargetSet::Relaxed] {
                for log2 in 1..=3 {
                    let os = setup(log2, kind, quality, DelayRounding::AsDesigned).build(64);
                    let oi = setup(log2, kind, quality, DelayRounding::WholeSamples).build(64);
                    println!(
                        "{kind:?} {quality:?} x{}: latency {:.3} -> integer {:.3}",
                        1 << log2,
                        os.latency(),
                        oi.latency()
                    );
                }
            }
        }
    }

    #[test]
    fn reset_clears_oversampler_state() {
        let mut os = setup(
            1,
            HalfbandFamily::MinimumPhase,
            TargetSet::Tight,
            DelayRounding::WholeSamples,
        )
        .build(64);
        let x = sine(500.0, 48000.0, 64);
        let a = run(&mut os, &x, 64);
        os.reset();
        let b = run(&mut os, &x, 64);
        assert_eq!(a, b);
    }
}

#[cfg(test)]
mod halfband_golden_tests {
    use super::*;
    use crate::golden;

    const TRANSITIONS: [f64; 10] = [0.45, 0.4, 0.3, 0.2, 0.1, 0.05, 0.02, 0.01, 0.0048, 0.0025];
    const STOPBANDS: [f64; 8] = [-10.0, -30.0, -53.0, -70.0, -90.0, -110.0, -120.0, -150.0];

    /// Every grid design as `[len_direct, len_delayed, direct.., delayed..]`, compared with
    /// `tests/golden/iir_halfband.f64`, which was recorded from a design that takes the nome
    /// from a four-term series.
    fn designs() -> Vec<f64> {
        let mut out = Vec::new();
        for &tw in &TRANSITIONS {
            for &db in &STOPBANDS {
                let (direct, delayed) = design_iir_halfband(tw, db);
                out.push(direct.len() as f64);
                out.push(delayed.len() as f64);
                out.extend(direct);
                out.extend(delayed);
            }
        }
        out
    }

    #[test]
    #[ignore = "writes tests/golden/iir_halfband.f64 from the current implementation"]
    fn record_golden() {
        golden::record_f64("iir_halfband.f64", &designs());
    }

    /// The AGM design against the series design recorded in the golden: same
    /// orders and branch sizes everywhere on the grid (a different length would misalign the
    /// vectors and fail by at least 1), coefficients within 1e-8. Measured 7.7e-9, at the
    /// narrowest transitions, where the four-term series for the nome is the less exact of the
    /// two; at the transitions the oversampler uses, the coefficients agree
    /// to the last `f32` bit (the oversampler goldens below hold bit for bit).
    #[test]
    fn design_matches_recorded_output() {
        let got = designs();
        let worst = golden::max_abs_diff_f64("iir_halfband.f64", &got);
        println!("iir_halfband grid: largest coefficient difference {worst:e}");
        assert!(worst < 1e-8, "largest coefficient difference {worst:e}");
    }

    /// The AGM pieces against known values: `K(1/sqrt 2)` (the lemniscate case), `sn(K) = 1`,
    /// and the identities `sn^2 + cn^2 = 1`, `dn^2 + k^2 sn^2 = 1`.
    #[test]
    fn agm_gives_the_known_elliptic_values() {
        let k = core::f64::consts::FRAC_1_SQRT_2;
        let agm = Agm::new(k);
        assert!((agm.quarter_period() - 1.854_074_677_301_372).abs() < 1e-14);
        for k in [0.0, 1e-9, 0.3, k, 0.9, 0.999_999] {
            let agm = Agm::new(k);
            let quarter = agm.quarter_period();
            let (sn, _, dn) = agm.jacobi(quarter);
            assert!((sn - 1.0).abs() < 1e-12, "k {k}: sn(K) {sn}");
            assert!(
                (dn - (1.0 - k * k).sqrt()).abs() < 1e-9,
                "k {k}: dn(K) {dn}"
            );
            for step in 1..8 {
                let (sn, cn, dn) = agm.jacobi(quarter * f64::from(step) / 8.0);
                assert!((sn * sn + cn * cn - 1.0).abs() < 1e-14);
                assert!(
                    (dn * dn + k * k * sn * sn - 1.0).abs() < 1e-12,
                    "k {k} step {step}"
                );
            }
        }
        // The period ratio keeps a tiny modulus (the -150 dB discrimination).
        let tiny = 1e-15;
        let expected = (4.0_f64 / tiny).ln() / core::f64::consts::FRAC_PI_2;
        assert!((period_ratio(tiny) - expected).abs() < 1e-9);
    }
}

#[cfg(test)]
mod oversampler_golden_tests {
    use super::*;
    use crate::golden;

    fn build(stages: usize, iir: bool, tight: bool, whole: bool) -> Oversampler {
        let setup = OversamplePlan {
            doublings: stages,
            family: if iir {
                HalfbandFamily::MinimumPhase
            } else {
                HalfbandFamily::LinearPhase
            },
            targets: if tight {
                TargetSet::Tight
            } else {
                TargetSet::Relaxed
            },
            delay: if whole {
                DelayRounding::WholeSamples
            } else {
                DelayRounding::AsDesigned
            },
        };
        setup.build(128)
    }

    /// Every oversampler a plug-in can build (both kinds, both qualities, with and without the
    /// whole-sample latency trim, 1x to 16x): its three latency reports, then a shaped round
    /// trip over uneven blocks with a reset between two passes. Recorded from the
    /// design spec in the module doc.
    fn runs() -> Vec<f32> {
        let input: Vec<f32> = golden::noise(700, 11).iter().map(|&x| x as f32).collect();
        let mut out = Vec::new();
        for iir in [true, false] {
            for tight in [true, false] {
                for whole in [true, false] {
                    for factor_log2 in 0..=4 {
                        let mut os = build(factor_log2, iir, tight, whole);
                        out.push(os.latency());
                        out.push(os.filter_delay());
                        out.push(os.latency_samples() as f32);
                        for pass in 0..2 {
                            if pass == 1 {
                                os.reset();
                            }
                            let mut at = 0;
                            for len in [1usize, 128, 37, 100, 128, 64].iter().cycle() {
                                if at >= input.len() {
                                    break;
                                }
                                let end = (at + len).min(input.len());
                                let up = os.upsample(&input[at..end]);
                                for s in up.iter_mut() {
                                    *s = (2.5 * *s).tanh();
                                }
                                let mut y = vec![0.0f32; end - at];
                                os.downsample_into(&mut y);
                                out.extend(y);
                                at = end;
                            }
                        }
                    }
                }
            }
        }
        out
    }

    #[test]
    #[ignore = "writes tests/golden/oversampler_runs.f32 from the current implementation"]
    fn record_golden() {
        golden::record_f32("oversampler_runs.f32", &runs());
    }

    #[test]
    fn every_oversampler_matches_recorded_output() {
        golden::assert_f32("oversampler_runs.f32", &runs());
    }

    /// The raw up-sampled signal of every oversampler (no shaping), then the down-sampled
    /// return of that same signal, over uneven blocks. Recorded from the design
    /// spec in the module doc.
    fn up_and_down() -> Vec<f32> {
        let input: Vec<f32> = golden::noise(400, 29).iter().map(|&x| x as f32).collect();
        let mut out = Vec::new();
        for iir in [true, false] {
            for tight in [true, false] {
                for whole in [true, false] {
                    for factor_log2 in 0..=4 {
                        let mut os = build(factor_log2, iir, tight, whole);
                        let mut at = 0;
                        for len in [128usize, 3, 77, 128].iter().cycle() {
                            if at >= input.len() {
                                break;
                            }
                            let end = (at + len).min(input.len());
                            out.extend_from_slice(os.upsample(&input[at..end]));
                            let mut y = vec![0.0f32; end - at];
                            os.downsample_into(&mut y);
                            out.extend(y);
                            at = end;
                        }
                    }
                }
            }
        }
        out
    }

    #[test]
    #[ignore = "writes tests/golden/oversampler_up_down.f32 from the current implementation"]
    fn record_up_and_down_golden() {
        golden::record_f32("oversampler_up_down.f32", &up_and_down());
    }

    #[test]
    fn every_oversampler_up_and_down_matches_recorded_output() {
        golden::assert_f32("oversampler_up_down.f32", &up_and_down());
    }
}
