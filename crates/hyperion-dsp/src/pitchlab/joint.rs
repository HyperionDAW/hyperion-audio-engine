//! Joint-channel phase vocoder with per-sample control curves. It behaves like the pitch
//! shifter of HyperION 1.x.
//!
//! # Model
//! Every control is a curve with one value per **output** sample:
//! * `source_positions[i]`: the source sample output `i` reads (slope ≠ 1 stretches time),
//! * `ratios[i]`: pitch ratio in `[0.5, 2]`,
//! * `warps[i]` (optional): spectral-envelope warp in `[0.25, 4]`; `warp == ratio` keeps the
//!   formants where they were,
//! * `mask[i]`: dry/wet blend in `[0, 1]`; `0` is an exact (Catmull-Rom) read of the source,
//! * `lifters[i]` (optional): cepstral lifter length for the formant envelope.
//!
//! The shifter works on a *stretched* timeline whose position advances by `ratio` per output
//! sample (`mapping`, the running trapezoid sum of the ratios). Synthesis frames sit every
//! `hop` stretched samples; each one finds its output index by inverting the mapping, reads the
//! source at the matching fractional analysis frame (magnitudes interpolated between the two
//! neighbouring frames, phase advance from their difference), and is overlap-added. A final
//! band-limited sinc read of the stretched signal at `mapping[i]` turns the time stretch into
//! the pitch shift.
//!
//! # Joint channels
//! Stereo is analysed jointly so the image survives: peaks are picked on the summed power,
//! every bin belongs to its nearest peak, and every channel's bin phase is locked (identity
//! phase locking) to the louder channel at that peak. The formant envelope uses the RMS of the
//! channels.
//!
//! # Determinism
//! Analysis, per-frame preparation and inverse FFTs run on worker threads; phase propagation
//! and overlap-add run serially in frame order, so the output does not depend on the number of
//! threads.

use core::f64::consts::PI;
use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::collections::HashMap;
use std::sync::Arc;

/// Frames processed per chunk (bounds the working set).
const CHUNK_FRAMES: usize = 256;
/// Half the sinc read length (taps `-64..=64`).
const SINC_HALF: i64 = 64;
/// Half-width of the Blackman taper of the sinc read.
const SINC_WINDOW_HALF: f64 = 65.0;

/// Errors of [`render_mapped`].
#[derive(Clone, Debug, PartialEq)]
pub enum JointError {
    /// Only mono and stereo sources are supported.
    InvalidChannels(usize),
    /// Source channels differ in length, `dest` channel count differs from the source, or a
    /// control curve's length differs from the output length.
    LengthMismatch,
    /// FFT size must be a power of two in `256..=8192`.
    InvalidFftSize(usize),
    /// Hop must be in `1..=fft_size / 4`.
    InvalidHop(usize),
    /// Lifter must be in `4..=fft_size / 4`.
    InvalidLifter(f64),
    /// A ratio outside `[0.5, 2]` (or not finite) at this output index.
    RatioOutOfRange(usize),
    /// A warp outside `[0.25, 4]` (or not finite) at this output index.
    WarpOutOfRange(usize),
    /// A source position is not finite at this output index.
    InvalidPosition(usize),
    /// The estimated working memory exceeds [`JointParams::max_working_bytes`].
    TooLarge {
        /// Estimated bytes.
        needed: usize,
        /// The configured limit.
        limit: usize,
    },
    /// The cancel callback returned `true`.
    Cancelled,
}

impl core::fmt::Display for JointError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidChannels(c) => write!(f, "joint shifter: {c} channels (1 or 2 allowed)"),
            Self::LengthMismatch => write!(f, "joint shifter: channel or control lengths differ"),
            Self::InvalidFftSize(n) => write!(f, "joint shifter: FFT size {n} invalid"),
            Self::InvalidHop(h) => write!(f, "joint shifter: hop {h} invalid"),
            Self::InvalidLifter(l) => write!(f, "joint shifter: lifter {l} invalid"),
            Self::RatioOutOfRange(i) => write!(f, "joint shifter: ratio out of range at {i}"),
            Self::WarpOutOfRange(i) => write!(f, "joint shifter: warp out of range at {i}"),
            Self::InvalidPosition(i) => write!(f, "joint shifter: bad source position at {i}"),
            Self::TooLarge { needed, limit } => {
                write!(f, "joint shifter: needs {needed} bytes (limit {limit})")
            }
            Self::Cancelled => write!(f, "joint shifter: cancelled"),
        }
    }
}

impl std::error::Error for JointError {}

/// Analysis/synthesis settings.
#[derive(Clone, Debug, PartialEq)]
pub struct JointParams {
    /// FFT size (power of two, `256..=8192`). Default 2048.
    pub fft_size: usize,
    /// Hop in samples (`1..=fft_size / 4`). Default 128.
    pub hop: usize,
    /// Cepstral lifter length used when no per-sample lifters are given (`4..=fft_size / 4`).
    /// Default 48.
    pub lifter: f64,
    /// Working-memory limit in bytes. Default 512 MiB.
    pub max_working_bytes: usize,
    /// Worker threads; `0` picks `available_parallelism - 1` clamped to `1..=8`.
    pub threads: usize,
}

impl Default for JointParams {
    fn default() -> Self {
        Self {
            fft_size: 2048,
            hop: 128,
            lifter: 48.0,
            max_working_bytes: 512 << 20,
            threads: 0,
        }
    }
}

/// Per-output-sample control curves (all of the output length).
#[derive(Clone, Copy, Debug)]
pub struct Controls<'a> {
    /// Source sample read by each output sample.
    pub source_positions: &'a [f64],
    /// Pitch ratio per output sample, `[0.5, 2]`.
    pub ratios: &'a [f64],
    /// Optional formant warp per output sample, `[0.25, 4]`.
    pub warps: Option<&'a [f64]>,
    /// Dry/wet blend per output sample, clamped to `[0, 1]`.
    pub mask: &'a [f64],
    /// Optional lifter length per output sample (clamped to `8..=fft_size / 4`).
    pub lifters: Option<&'a [f64]>,
}

/// Running phase handed from one block render to the next so consecutive blocks synthesise the
/// same frames and can be crossfaded without comb filtering.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JoinState {
    /// Output index (of this render) at or after which to capture the phase; `None` disables
    /// capture.
    pub capture_at: Option<f64>,
    /// Set by the render: the first synthesis frame whose output index reached `capture_at`.
    pub captured: Option<JoinPhase>,
    /// Phase to start this render with (the previous block's capture), applied to synthesis
    /// frame 0; `None` starts from the analysis phase.
    pub start: Option<JoinPhase>,
    /// Fractional output offset of synthesis frame 0 (the fractional part of the previous
    /// block's captured output index, relative to this block's start).
    pub start_fraction: f64,
}

/// Captured synthesis phase.
#[derive(Clone, Debug, PartialEq)]
pub struct JoinPhase {
    /// Output index of the captured frame in the render that captured it.
    pub output_index: f64,
    /// Per channel, per bin (`fft_size / 2 + 1`) running phase.
    pub phase: Vec<Vec<f64>>,
}

/// Renders `dest` (one `Vec` per channel, all of the output length) from `source` under the
/// per-sample `controls`. Offline; allocates and may spawn worker threads. `cancel` is polled
/// regularly.
pub fn render_mapped(
    source: &[Vec<f64>],
    controls: &Controls<'_>,
    dest: &mut [Vec<f64>],
    params: &JointParams,
    mut join: Option<&mut JoinState>,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<(), JointError> {
    let ch = source.len();
    if !(1..=2).contains(&ch) {
        return Err(JointError::InvalidChannels(ch));
    }
    let src_len = source[0].len();
    if source.iter().any(|c| c.len() != src_len) || dest.len() != ch {
        return Err(JointError::LengthMismatch);
    }
    let count = dest[0].len();
    if dest.iter().any(|c| c.len() != count)
        || controls.source_positions.len() != count
        || controls.ratios.len() != count
        || controls.mask.len() != count
        || controls.warps.is_some_and(|w| w.len() != count)
        || controls.lifters.is_some_and(|l| l.len() != count)
    {
        return Err(JointError::LengthMismatch);
    }
    let n = params.fft_size;
    if !n.is_power_of_two() || !(256..=8192).contains(&n) {
        return Err(JointError::InvalidFftSize(n));
    }
    let hop = params.hop;
    if hop == 0 || hop > n / 4 {
        return Err(JointError::InvalidHop(hop));
    }
    if !(params.lifter.is_finite() && (4.0..=(n / 4) as f64).contains(&params.lifter)) {
        return Err(JointError::InvalidLifter(params.lifter));
    }
    for (i, &r) in controls.ratios.iter().enumerate() {
        if !(r.is_finite() && (0.5..=2.0).contains(&r)) {
            return Err(JointError::RatioOutOfRange(i));
        }
    }
    if let Some(w) = controls.warps {
        for (i, &v) in w.iter().enumerate() {
            if !(v.is_finite() && (0.25..=4.0).contains(&v)) {
                return Err(JointError::WarpOutOfRange(i));
            }
        }
    }
    if let Some(i) = controls
        .source_positions
        .iter()
        .position(|p| !p.is_finite())
    {
        return Err(JointError::InvalidPosition(i));
    }
    if count == 0 {
        return Ok(());
    }

    // Dry path (also the whole result when nothing is wet).
    for (d, s) in dest.iter_mut().zip(source) {
        for (o, &p) in d.iter_mut().zip(controls.source_positions) {
            *o = hermite(s, p);
        }
    }
    let wet_any = controls.mask.iter().any(|&m| m > 0.0);
    if !wet_any {
        return Ok(());
    }

    let start_fraction = join.as_deref().map_or(0.0, |j| j.start_fraction);
    let mapping = build_mapping(controls.ratios, start_fraction);
    let m_min = mapping.iter().copied().fold(f64::INFINITY, f64::min);
    let m_max = mapping.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let half = (n / 2) as f64;
    let reach = SINC_WINDOW_HALF + 1.0;
    let joined = join.as_deref().is_some_and(|j| j.start.is_some());
    let f_lo = if joined {
        0
    } else {
        ((m_min - reach - half) / hop as f64).floor() as i64
    };
    let f_hi = ((m_max + reach + half) / hop as f64).ceil() as i64;
    let frames = (f_hi - f_lo + 1).max(1) as usize;
    let origin = f_lo * hop as i64 - (n / 2) as i64;
    let ola_len = (frames - 1) * hop + n;

    let nb = n / 2 + 1;
    let workers = worker_count(params.threads);
    // Analysis frames run past both source edges (zero-padded) until a frame holds no source
    // sample. Clamping the position to the first frame instead would keep advancing the running
    // phase over a frozen frame and shift everything after the start; with real edge frames the
    // phase advances telescope back onto the analysis phase (exact at unity ratio).
    let edge = (n / 2 / hop) as f64 + 1.0;
    let first_frame = -edge;
    let last_frame = (src_len / hop) as f64 + edge;
    let needed = 8 * (ch + 1) * ola_len
        + 8 * 2 * ch * nb * CHUNK_FRAMES * 4
        + 8 * 2 * ch * nb * (CHUNK_FRAMES + 2)
        + 8 * 4 * count;
    if needed > params.max_working_bytes {
        return Err(JointError::TooLarge {
            needed,
            limit: params.max_working_bytes,
        });
    }

    let ctx = Ctx::new(n, hop, ch, params.lifter);
    let needs_warp = controls
        .warps
        .is_some_and(|w| w.iter().any(|&v| (v - 1.0).abs() > 1e-6));

    let mut ola = vec![vec![0.0f64; ola_len]; ch];
    let mut normal = vec![0.0f64; ola_len];
    let mut cache: HashMap<i64, Arc<Spectrum>> = HashMap::new();
    let mut running: Vec<Vec<f64>> = Vec::new();
    let mut captured = false;

    let mut f = f_lo;
    while f <= f_hi {
        if cancel() {
            return Err(JointError::Cancelled);
        }
        let f_end = (f + CHUNK_FRAMES as i64 - 1).min(f_hi);
        // 1. Plans (serial).
        let plans: Vec<Plan> = (f..=f_end)
            .map(|fi| {
                let s = (fi * hop as i64) as f64;
                let o = invert_mapping(&mapping, controls.ratios, s);
                let sp = sample_extrapolated(controls.source_positions, o);
                let a = (sp / hop as f64).clamp(first_frame, last_frame);
                let base = a.floor();
                let warp = if needs_warp {
                    controls.warps.map_or(1.0, |w| sample_clamped(w, o))
                } else {
                    1.0
                };
                let lifter = controls.lifters.map_or(params.lifter, |l| {
                    sample_clamped(l, o).clamp(8.0, (n / 4) as f64)
                });
                Plan {
                    frame: fi,
                    output_index: o,
                    base: base as i64,
                    mix: a - base,
                    warp,
                    lifter,
                }
            })
            .collect();
        // 2. Analysis frames this chunk needs (missing ones in parallel); evict the rest.
        let mut want: Vec<i64> = plans.iter().flat_map(|p| [p.base, p.base + 1]).collect();
        want.sort_unstable();
        want.dedup();
        cache.retain(|k, _| want.binary_search(k).is_ok());
        let missing: Vec<i64> = want
            .iter()
            .copied()
            .filter(|k| !cache.contains_key(k))
            .collect();
        let mut fresh: Vec<Option<Spectrum>> = vec![None; missing.len()];
        par_each(&mut fresh, workers, &|| ctx.scratch(), &|sc, idx, slot| {
            *slot = Some(ctx.analyse(source, missing[idx], sc));
        });
        for (k, s) in missing.iter().zip(fresh) {
            if let Some(s) = s {
                cache.insert(*k, Arc::new(s));
            }
        }
        if cancel() {
            return Err(JointError::Cancelled);
        }
        // 3. Stage A (parallel): magnitudes, formant gain, peak ownership, phase deviation.
        let mut prepared: Vec<Option<Prepared>> = vec![None; plans.len()];
        par_each(
            &mut prepared,
            workers,
            &|| ctx.scratch(),
            &|sc, idx, slot| {
                let p = &plans[idx];
                let (Some(a), Some(b)) = (cache.get(&p.base), cache.get(&(p.base + 1))) else {
                    return;
                };
                *slot = Some(ctx.prepare(a, b, p, sc));
            },
        );
        // 4. Stage B (serial): phase propagation and locking.
        let mut synth: Vec<Vec<Vec<f64>>> = Vec::with_capacity(plans.len());
        for (p, prep) in plans.iter().zip(&prepared) {
            let Some(prep) = prep else {
                synth.push(vec![vec![0.0; nb]; ch]);
                continue;
            };
            if running.is_empty() {
                running = match join.as_deref().and_then(|j| j.start.as_ref()) {
                    Some(sp) if sp.phase.len() == ch && sp.phase.iter().all(|v| v.len() == nb) => {
                        sp.phase.clone()
                    }
                    _ => prep.phase0.clone(),
                };
            }
            if let Some(j) = join.as_deref_mut()
                && !captured
                && j.capture_at.is_some_and(|c| p.output_index >= c)
            {
                j.captured = Some(JoinPhase {
                    output_index: p.output_index,
                    phase: running.clone(),
                });
                captured = true;
            }
            synth.push(ctx.lock_phases(prep, &mut running));
        }
        // 5. Stage C (parallel): inverse FFT per frame and channel.
        let mut grains: Vec<Vec<Vec<f64>>> = vec![Vec::new(); plans.len()];
        par_each(&mut grains, workers, &|| ctx.scratch(), &|sc, idx, slot| {
            if let Some(prep) = &prepared[idx] {
                *slot = ctx.synthesise(prep, &synth[idx], sc);
            }
        });
        // 6. Overlap-add (serial, frame order).
        for (p, g) in plans.iter().zip(&grains) {
            if g.is_empty() {
                continue;
            }
            let start = (p.frame * hop as i64 - (n / 2) as i64 - origin) as usize;
            for (c, grain) in g.iter().enumerate() {
                for (o, v) in ola[c][start..start + n].iter_mut().zip(grain) {
                    *o += v;
                }
            }
            for (o, w) in normal[start..start + n].iter_mut().zip(&ctx.window) {
                *o += w * w;
            }
        }
        f = f_end + 1;
    }
    for c in &mut ola {
        for (v, w) in c.iter_mut().zip(&normal) {
            *v /= w.max(1e-12);
        }
    }

    // Band-limited read of the stretched signal at the mapping, then the dry/wet blend.
    let mut weights = [0.0f64; (2 * SINC_HALF + 1) as usize];
    for i in 0..count {
        if i % 1024 == 0 && cancel() {
            return Err(JointError::Cancelled);
        }
        let mask = controls.mask[i].clamp(0.0, 1.0);
        if mask <= 0.0 {
            continue;
        }
        let t = mapping[i];
        let centre = t.floor();
        let cutoff = 0.94 / controls.ratios[i].max(1.0);
        let total = sinc_weights(t - centre, cutoff, &mut weights);
        let base = centre as i64 - SINC_HALF - origin;
        for (c, d) in dest.iter_mut().enumerate() {
            let mut acc = 0.0;
            for (j, w) in weights.iter().enumerate() {
                let idx = (base + j as i64).clamp(0, ola_len as i64 - 1) as usize;
                acc += w * ola[c][idx];
            }
            let wet = acc / total;
            let dry = d[i];
            d[i] = dry + (wet - dry) * mask;
        }
    }
    Ok(())
}

/// Pitch-only convenience form: output `i` reads source sample `i`, no formant warp.
pub fn render(
    source: &[Vec<f64>],
    ratios: &[f64],
    mask: &[f64],
    dest: &mut [Vec<f64>],
    params: &JointParams,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<(), JointError> {
    let positions: Vec<f64> = (0..ratios.len()).map(|i| i as f64).collect();
    let controls = Controls {
        source_positions: &positions,
        ratios,
        warps: None,
        mask,
        lifters: None,
    };
    render_mapped(source, &controls, dest, params, None, cancel)
}

/// Catmull-Rom read of `s` at fractional `pos` (edges clamped; exact at integer positions).
pub fn hermite(s: &[f64], pos: f64) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let last = s.len() as i64 - 1;
    let i = pos.floor();
    let t = pos - i;
    let i = i as i64;
    let at = |k: i64| s[k.clamp(0, last) as usize];
    let (y0, y1, y2, y3) = (at(i - 1), at(i), at(i + 1), at(i + 2));
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + y1
}

/// Stretched-timeline positions: `m[0] = -start_fraction * r[0]`, then the trapezoid sum.
fn build_mapping(ratios: &[f64], start_fraction: f64) -> Vec<f64> {
    let mut m = Vec::with_capacity(ratios.len());
    let mut acc = -start_fraction * ratios[0];
    m.push(acc);
    for w in ratios.windows(2) {
        acc += 0.5 * (w[0] + w[1]);
        m.push(acc);
    }
    m
}

/// Output index whose mapping equals `s` (linear between samples, edge ratios extrapolated).
fn invert_mapping(m: &[f64], ratios: &[f64], s: f64) -> f64 {
    let last = m.len() - 1;
    if s <= m[0] {
        return (s - m[0]) / ratios[0];
    }
    if s >= m[last] {
        return last as f64 + (s - m[last]) / ratios[last];
    }
    let i = m.partition_point(|&v| v <= s) - 1;
    let span = m[i + 1] - m[i];
    i as f64 + if span > 0.0 { (s - m[i]) / span } else { 0.0 }
}

/// Linear read of a curve at fractional index `o`, clamped to its ends.
fn sample_clamped(v: &[f64], o: f64) -> f64 {
    let last = v.len() - 1;
    if o <= 0.0 {
        return v[0];
    }
    if o >= last as f64 {
        return v[last];
    }
    let i = o.floor() as usize;
    let t = o - i as f64;
    v[i] + (v[i + 1] - v[i]) * t
}

/// Linear read of the source-position curve, continued with slope 1 past its ends.
fn sample_extrapolated(v: &[f64], o: f64) -> f64 {
    let last = (v.len() - 1) as f64;
    if o < 0.0 {
        v[0] + o
    } else if o > last {
        v[v.len() - 1] + (o - last)
    } else {
        sample_clamped(v, o)
    }
}

/// Fills the 129 sinc × Blackman weights for fractional offset `frac` (taps at
/// `frac - j` for `j = -64..=64`) and returns their sum.
fn sinc_weights(frac: f64, cutoff: f64, w: &mut [f64; (2 * SINC_HALF + 1) as usize]) -> f64 {
    let mut total = 0.0;
    for (k, o) in w.iter_mut().enumerate() {
        let x = frac - (k as i64 - SINC_HALF) as f64;
        let s = if x.abs() < 1e-12 {
            cutoff
        } else {
            (PI * cutoff * x).sin() / (PI * x)
        };
        let ph = PI * x / SINC_WINDOW_HALF;
        let win = 0.42 + 0.5 * ph.cos() + 0.08 * (2.0 * ph).cos();
        *o = s * win;
        total += *o;
    }
    if total.abs() < 1e-12 { 1.0 } else { total }
}

fn worker_count(requested: usize) -> usize {
    if requested > 0 {
        return requested.min(64);
    }
    std::thread::available_parallelism()
        .map_or(1, |n| n.get().saturating_sub(1))
        .clamp(1, 8)
}

/// Runs `f(scratch, index, item)` over `items` on up to `workers` scoped threads (contiguous
/// slices per worker; every item is independent, so the result does not depend on `workers`).
fn par_each<T: Send, S>(
    items: &mut [T],
    workers: usize,
    make: &(dyn Fn() -> S + Sync),
    f: &(dyn Fn(&mut S, usize, &mut T) + Sync),
) {
    if items.is_empty() {
        return;
    }
    let w = workers.clamp(1, items.len());
    if w == 1 {
        let mut sc = make();
        for (i, it) in items.iter_mut().enumerate() {
            f(&mut sc, i, it);
        }
        return;
    }
    let per = items.len().div_ceil(w);
    std::thread::scope(|scope| {
        for (ci, chunk) in items.chunks_mut(per).enumerate() {
            scope.spawn(move || {
                let mut sc = make();
                for (j, it) in chunk.iter_mut().enumerate() {
                    f(&mut sc, ci * per + j, it);
                }
            });
        }
    });
}

#[derive(Clone, Copy, Debug)]
struct Plan {
    frame: i64,
    output_index: f64,
    base: i64,
    mix: f64,
    warp: f64,
    lifter: f64,
}

/// One analysis frame: per channel magnitude and phase (`nb` bins).
#[derive(Clone, Debug)]
struct Spectrum {
    mag: Vec<Vec<f64>>,
    phase: Vec<Vec<f64>>,
}

/// Stage-A output of one synthesis frame.
#[derive(Clone, Debug)]
struct Prepared {
    mag: Vec<Vec<f64>>,
    /// Analysis phase of the base frame.
    phase0: Vec<Vec<f64>>,
    /// Phase advance per hop (expected + deviation), per channel.
    advance: Vec<Vec<f64>>,
    /// Owning peak bin per bin (`u32::MAX`: frame has no peaks).
    owner: Vec<u32>,
    /// Reference channel per bin (the louder channel at the owning peak).
    reference: Vec<u8>,
}

struct Scratch {
    time: Vec<f64>,
    spec: Vec<Complex<f64>>,
    fwd_scratch: Vec<Complex<f64>>,
    inv_scratch: Vec<Complex<f64>>,
    env_a: Vec<f64>,
    env_b: Vec<f64>,
}

struct Ctx {
    n: usize,
    hop: usize,
    ch: usize,
    window: Vec<f64>,
    fwd: Arc<dyn RealToComplex<f64>>,
    inv: Arc<dyn ComplexToReal<f64>>,
    default_lifter: f64,
}

impl Ctx {
    fn new(n: usize, hop: usize, ch: usize, lifter: f64) -> Self {
        let mut planner = RealFftPlanner::<f64>::new();
        let window = (0..n)
            .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / (n - 1) as f64).cos())
            .collect();
        Self {
            n,
            hop,
            ch,
            window,
            fwd: planner.plan_fft_forward(n),
            inv: planner.plan_fft_inverse(n),
            default_lifter: lifter,
        }
    }

    fn scratch(&self) -> Scratch {
        Scratch {
            time: self.fwd.make_input_vec(),
            spec: self.fwd.make_output_vec(),
            fwd_scratch: self.fwd.make_scratch_vec(),
            inv_scratch: self.inv.make_scratch_vec(),
            env_a: vec![0.0; self.n],
            env_b: vec![0.0; self.n / 2 + 1],
        }
    }

    /// Windowed FFT of the frame centred on source sample `k * hop` (zeros outside).
    fn analyse(&self, source: &[Vec<f64>], k: i64, sc: &mut Scratch) -> Spectrum {
        let start = k * self.hop as i64 - (self.n / 2) as i64;
        let mut mag = Vec::with_capacity(self.ch);
        let mut phase = Vec::with_capacity(self.ch);
        for s in source {
            for (j, (t, w)) in sc.time.iter_mut().zip(&self.window).enumerate() {
                let idx = start + j as i64;
                *t = if idx >= 0 && (idx as usize) < s.len() {
                    s[idx as usize] * w
                } else {
                    0.0
                };
            }
            let _ = self
                .fwd
                .process_with_scratch(&mut sc.time, &mut sc.spec, &mut sc.fwd_scratch);
            mag.push(sc.spec.iter().map(|c| c.norm()).collect());
            phase.push(sc.spec.iter().map(|c| c.arg()).collect());
        }
        Spectrum { mag, phase }
    }

    fn prepare(&self, a: &Spectrum, b: &Spectrum, p: &Plan, sc: &mut Scratch) -> Prepared {
        let nb = self.n / 2 + 1;
        let mut mag: Vec<Vec<f64>> = (0..self.ch)
            .map(|c| {
                a.mag[c]
                    .iter()
                    .zip(&b.mag[c])
                    .map(|(x, y)| x + (y - x) * p.mix)
                    .collect()
            })
            .collect();
        let mut power: Vec<f64> = (0..nb)
            .map(|k| mag.iter().map(|m| m[k] * m[k]).sum())
            .collect();
        if (p.warp - 1.0).abs() > 1e-3 {
            let rms: Vec<f64> = power.iter().map(|v| (v / self.ch as f64).sqrt()).collect();
            let lifter = if p.lifter > 0.0 {
                p.lifter
            } else {
                self.default_lifter
            };
            let env = self.log_envelope(&rms, lifter, sc);
            let last = (nb - 1) as f64;
            for k in 0..nb {
                let q = (k as f64 * p.warp).min(last);
                let i = q.floor() as usize;
                let t = q - i as f64;
                let e = if i + 1 < nb {
                    env[i] + (env[i + 1] - env[i]) * t
                } else {
                    env[nb - 1]
                };
                let g = (e - env[k]).clamp(-3.5, 3.5).exp();
                for m in &mut mag {
                    m[k] *= g;
                }
                power[k] *= g * g;
            }
        }
        // Peaks of the joint power and nearest-peak ownership.
        let mut peaks: Vec<usize> = Vec::new();
        for k in 1..nb - 1 {
            if power[k] > power[k - 1] && power[k] >= power[k + 1] {
                peaks.push(k);
            }
        }
        let mut owner = vec![u32::MAX; nb];
        let mut reference = vec![0u8; nb];
        if !peaks.is_empty() {
            let mut pi = 0;
            for (k, o) in owner.iter_mut().enumerate() {
                while pi + 1 < peaks.len() && (k as f64) > 0.5 * (peaks[pi] + peaks[pi + 1]) as f64
                {
                    pi += 1;
                }
                *o = peaks[pi] as u32;
            }
            if self.ch == 2 {
                for (k, r) in reference.iter_mut().enumerate() {
                    let pk = owner[k] as usize;
                    *r = u8::from(mag[1][pk] > mag[0][pk]);
                }
            }
        }
        let expected = |k: usize| 2.0 * PI * k as f64 * self.hop as f64 / self.n as f64;
        let advance = (0..self.ch)
            .map(|c| {
                (0..nb)
                    .map(|k| {
                        let e = expected(k);
                        e + princarg(b.phase[c][k] - a.phase[c][k] - e)
                    })
                    .collect()
            })
            .collect();
        Prepared {
            mag,
            phase0: a.phase.clone(),
            advance,
            owner,
            reference,
        }
    }

    /// Synthesis phases of this frame from the running phases; advances `running`.
    fn lock_phases(&self, prep: &Prepared, running: &mut [Vec<f64>]) -> Vec<Vec<f64>> {
        let nb = self.n / 2 + 1;
        let mut synth = vec![vec![0.0f64; nb]; self.ch];
        for k in 0..nb {
            let pk = prep.owner[k];
            for c in 0..self.ch {
                synth[c][k] = if pk == u32::MAX {
                    running[c][k]
                } else {
                    let pk = pk as usize;
                    let r = prep.reference[k] as usize;
                    running[r][pk] + (prep.phase0[c][k] - prep.phase0[r][pk])
                };
            }
        }
        for c in 0..self.ch {
            for k in 0..nb {
                running[c][k] = princarg(synth[c][k] + prep.advance[c][k]);
            }
        }
        synth
    }

    fn synthesise(&self, prep: &Prepared, synth: &[Vec<f64>], sc: &mut Scratch) -> Vec<Vec<f64>> {
        let nb = self.n / 2 + 1;
        let scale = 1.0 / self.n as f64;
        (0..self.ch)
            .map(|c| {
                for k in 0..nb {
                    sc.spec[k] = Complex::from_polar(prep.mag[c][k], synth[c][k]);
                }
                sc.spec[0].im = 0.0;
                sc.spec[nb - 1].im = 0.0;
                let _ =
                    self.inv
                        .process_with_scratch(&mut sc.spec, &mut sc.time, &mut sc.inv_scratch);
                sc.time
                    .iter()
                    .zip(&self.window)
                    .map(|(v, w)| v * scale * w)
                    .collect()
            })
            .collect()
    }

    /// Cepstrally smoothed log magnitude envelope (`nb` bins) of `mag`.
    fn log_envelope(&self, mag: &[f64], lifter: f64, sc: &mut Scratch) -> Vec<f64> {
        let n = self.n;
        let nb = n / 2 + 1;
        let peak = mag.iter().copied().fold(0.0f64, f64::max);
        let floor = (peak * 1e-4).max(1e-12);
        let spread = ((0.33 * n as f64 / lifter).round() as usize).max(2);
        // Valley fill: running max over ±spread bins of the floored magnitude.
        for k in 0..nb {
            let lo = k.saturating_sub(spread);
            let hi = (k + spread).min(nb - 1);
            let m = mag[lo..=hi].iter().copied().fold(floor, f64::max);
            sc.env_b[k] = m.ln();
        }
        // Even log spectrum over n bins -> real cepstrum.
        for k in 0..n {
            let kk = if k < nb { k } else { n - k };
            sc.env_a[k] = sc.env_b[kk];
        }
        let _ = self
            .fwd
            .process_with_scratch(&mut sc.env_a, &mut sc.spec, &mut sc.fwd_scratch);
        let half = 0.5 * lifter;
        let mut cep = vec![0.0f64; n];
        for q in 0..n {
            let qq = if q < nb { q } else { n - q };
            let w = if (qq as f64) < half {
                1.0
            } else if (qq as f64) < lifter {
                0.5 * (1.0 + (PI * (qq as f64 - half) / half).cos())
            } else {
                0.0
            };
            cep[q] = sc.spec[qq].re / n as f64 * w;
        }
        let _ = self
            .fwd
            .process_with_scratch(&mut cep, &mut sc.spec, &mut sc.fwd_scratch);
        sc.spec.iter().take(nb).map(|c| c.re).collect()
    }
}

/// Wraps a phase into `(-π, π]`.
fn princarg(p: f64) -> f64 {
    p - 2.0 * PI * ((p + PI) / (2.0 * PI)).floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    fn never() -> bool {
        false
    }

    fn sine(f: f64, n: usize, amp: f64) -> Vec<f64> {
        (0..n)
            .map(|i| amp * (2.0 * PI * f * i as f64 / SR).sin())
            .collect()
    }

    /// Frequency of the strongest bin (parabolic interpolation) over `x`.
    fn dominant(x: &[f64]) -> f64 {
        let n = x.len().next_power_of_two();
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(n);
        let mut buf = vec![0.0; n];
        for (i, v) in x.iter().enumerate() {
            let w = 0.5 - 0.5 * (2.0 * PI * i as f64 / (x.len() - 1) as f64).cos();
            buf[i] = v * w;
        }
        let mut spec = fft.make_output_vec();
        fft.process(&mut buf, &mut spec).unwrap();
        let m: Vec<f64> = spec.iter().map(|c| c.norm()).collect();
        let k = (1..m.len() - 1)
            .max_by(|&a, &b| m[a].total_cmp(&m[b]))
            .unwrap();
        let (a, b, c) = (m[k - 1].ln(), m[k].ln(), m[k + 1].ln());
        let d = 0.5 * (a - c) / (a - 2.0 * b + c);
        (k as f64 + d) * SR / n as f64
    }

    fn centroid(x: &[f64]) -> f64 {
        let n = 4096;
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(n);
        let mut acc_w = 0.0;
        let mut acc = 0.0;
        for frame in x.chunks_exact(n) {
            let mut buf: Vec<f64> = frame
                .iter()
                .enumerate()
                .map(|(i, v)| v * (0.5 - 0.5 * (2.0 * PI * i as f64 / (n - 1) as f64).cos()))
                .collect();
            let mut spec = fft.make_output_vec();
            fft.process(&mut buf, &mut spec).unwrap();
            for (k, c) in spec.iter().enumerate() {
                let p = c.norm_sqr();
                acc += p * k as f64;
                acc_w += p;
            }
        }
        acc / acc_w * SR / n as f64
    }

    /// Band-limited saw with harmonics up to 8 kHz.
    fn saw(f: f64, n: usize) -> Vec<f64> {
        let h = (8000.0 / f) as usize;
        (0..n)
            .map(|i| {
                (1..=h)
                    .map(|k| (2.0 * PI * f * k as f64 * i as f64 / SR).sin() / k as f64)
                    .sum::<f64>()
                    * 0.3
            })
            .collect()
    }

    #[test]
    fn hermite_is_exact_at_integers_and_on_lines() {
        let s: Vec<f64> = (0..16).map(|i| (i as f64 * 0.7).sin()).collect();
        for i in 0..16 {
            assert!((hermite(&s, i as f64) - s[i]).abs() < 1e-12);
        }
        let line: Vec<f64> = (0..10).map(|i| 2.0 * i as f64 + 1.0).collect();
        assert!((hermite(&line, 3.25) - 7.5).abs() < 1e-12);
        assert_eq!(hermite(&[], 1.0), 0.0);
    }

    #[test]
    fn zero_mask_is_an_exact_copy() {
        let x = vec![sine(220.0, 9000, 0.5)];
        let mut y = vec![vec![0.0; 9000]];
        let ratios = vec![1.5; 9000];
        let mask = vec![0.0; 9000];
        render(&x, &ratios, &mask, &mut y, &JointParams::default(), &never).unwrap();
        assert!(x[0].iter().zip(&y[0]).all(|(a, b)| (a - b).abs() < 1e-12));
    }

    #[test]
    fn unity_ratio_is_near_transparent() {
        let x = vec![saw(180.0, 24_000)];
        let mut y = vec![vec![0.0; 24_000]];
        let ones = vec![1.0; 24_000];
        render(&x, &ones, &ones, &mut y, &JointParams::default(), &never).unwrap();
        let (mut e, mut s) = (0.0, 0.0);
        for i in 4000..20_000 {
            e += (y[0][i] - x[0][i]).powi(2);
            s += x[0][i].powi(2);
        }
        let snr = 10.0 * (s / e).log10();
        assert!(snr > 30.0, "snr {snr} dB");
    }

    #[test]
    fn octave_up_and_minor_third_down_hit_their_targets() {
        let x = vec![sine(220.0, 48_000, 0.5)];
        for (ratio, target) in [
            (2.0, 440.0),
            (2f64.powf(-3.0 / 12.0), 220.0 * 2f64.powf(-0.25)),
        ] {
            let mut y = vec![vec![0.0; 48_000]];
            let r = vec![ratio; 48_000];
            let m = vec![1.0; 48_000];
            render(&x, &r, &m, &mut y, &JointParams::default(), &never).unwrap();
            let f = dominant(&y[0][8000..40_000]);
            assert!(
                (f / target - 1.0).abs() < 0.01,
                "ratio {ratio}: {f} Hz vs {target}"
            );
        }
    }

    #[test]
    fn time_stretch_keeps_pitch_and_level() {
        // Output 1.5x longer than the source, same pitch.
        let src = sine(220.0, 32_000, 0.5);
        let count = 48_000;
        let pos: Vec<f64> = (0..count).map(|i| i as f64 / 1.5).collect();
        let r = vec![1.0; count];
        let m = vec![1.0; count];
        let controls = Controls {
            source_positions: &pos,
            ratios: &r,
            warps: None,
            mask: &m,
            lifters: None,
        };
        let mut y = vec![vec![0.0; count]];
        render_mapped(
            &[src],
            &controls,
            &mut y,
            &JointParams::default(),
            None,
            &never,
        )
        .unwrap();
        let seg = &y[0][6000..42_000];
        let f = dominant(seg);
        assert!((f - 220.0).abs() < 2.5, "{f}");
        let rms = (seg.iter().map(|v| v * v).sum::<f64>() / seg.len() as f64).sqrt();
        assert!(rms > 0.25, "rms {rms}");
    }

    #[test]
    fn formant_warp_follows_ratio_or_moves_the_envelope() {
        let x = vec![saw(150.0, 48_000)];
        let c0 = centroid(&x[0][8192..40_960]);
        let n = 48_000;
        let ratio = 2f64.powf(4.0 / 12.0);
        let r = vec![ratio; n];
        let m = vec![1.0; n];
        let pos: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let run = |warp: Option<f64>| {
            let w = warp.map(|v| vec![v; n]);
            let controls = Controls {
                source_positions: &pos,
                ratios: &r,
                warps: w.as_deref(),
                mask: &m,
                lifters: None,
            };
            let mut y = vec![vec![0.0; n]];
            render_mapped(&x, &controls, &mut y, &JointParams::default(), None, &never).unwrap();
            centroid(&y[0][8192..40_960])
        };
        let preserved = run(Some(ratio));
        let shifted = run(None);
        assert!((preserved / c0 - 1.0).abs() < 0.10, "{c0} -> {preserved}");
        assert!(shifted / c0 > 1.08, "{c0} -> {shifted}");
        // Pitch only (ratio 1) with a formant shift up / down.
        let r1 = vec![1.0; n];
        for (warp, up) in [
            (2f64.powf(-3.0 / 12.0), true),
            (2f64.powf(3.0 / 12.0), false),
        ] {
            let w = vec![warp; n];
            let controls = Controls {
                source_positions: &pos,
                ratios: &r1,
                warps: Some(&w),
                mask: &m,
                lifters: None,
            };
            let mut y = vec![vec![0.0; n]];
            render_mapped(&x, &controls, &mut y, &JointParams::default(), None, &never).unwrap();
            let c = centroid(&y[0][8192..40_960]);
            if up {
                assert!(c / c0 > 1.08, "up: {c0} -> {c}");
            } else {
                assert!(c / c0 < 0.93, "down: {c0} -> {c}");
            }
            let f = dominant(&y[0][8192..40_960]);
            assert!(
                ((f / 150.0).round() * 150.0 - f).abs() < 3.0,
                "pitch moved: {f}"
            );
        }
    }

    #[test]
    fn stereo_keeps_the_image_and_threads_do_not_change_the_result() {
        let l = saw(200.0, 30_000);
        let r: Vec<f64> = l.iter().map(|v| 0.5 * v).collect();
        let x = vec![l, r];
        let n = 30_000;
        let ratios = vec![1.25; n];
        let mask = vec![1.0; n];
        let mut a = vec![vec![0.0; n]; 2];
        let mut b = vec![vec![0.0; n]; 2];
        let one = JointParams {
            threads: 1,
            ..JointParams::default()
        };
        let many = JointParams {
            threads: 4,
            ..JointParams::default()
        };
        render(&x, &ratios, &mask, &mut a, &one, &never).unwrap();
        render(&x, &ratios, &mask, &mut b, &many, &never).unwrap();
        assert_eq!(a, b);
        // Right stays half of left (phase-locked to the same reference).
        let (mut e, mut s) = (0.0, 0.0);
        for i in 4000..26_000 {
            e += (a[1][i] - 0.5 * a[0][i]).powi(2);
            s += (0.5 * a[0][i]).powi(2);
        }
        assert!(e / s < 1e-6, "image error {}", e / s);
    }

    #[test]
    fn rejects_bad_input_and_honours_cancel() {
        let x = vec![vec![0.0; 100]];
        let mut y = vec![vec![0.0; 100]];
        let ok = vec![1.0; 100];
        let p = JointParams::default();
        let bad_ratio = vec![3.0; 100];
        assert_eq!(
            render(&x, &bad_ratio, &ok, &mut y, &p, &never),
            Err(JointError::RatioOutOfRange(0))
        );
        let three = vec![vec![0.0; 100]; 3];
        let mut y3 = vec![vec![0.0; 100]; 3];
        assert_eq!(
            render(&three, &ok, &ok, &mut y3, &p, &never),
            Err(JointError::InvalidChannels(3))
        );
        let bad = JointParams {
            fft_size: 1000,
            ..JointParams::default()
        };
        assert_eq!(
            render(&x, &ok, &ok, &mut y, &bad, &never),
            Err(JointError::InvalidFftSize(1000))
        );
        assert_eq!(
            render(&x, &ok, &ok, &mut y, &p, &|| true),
            Err(JointError::Cancelled)
        );
        let small = JointParams {
            max_working_bytes: 1000,
            ..JointParams::default()
        };
        assert!(matches!(
            render(&x, &ok, &ok, &mut y, &small, &never),
            Err(JointError::TooLarge { .. })
        ));
    }

    #[test]
    fn joined_blocks_continue_the_phase() {
        // Render [0, 30000) capturing at 20000, then [20000, 40000) starting from the capture:
        // the overlap must agree closely (no comb filtering when crossfaded).
        let x = vec![saw(170.0, 48_000)];
        let total = 40_000;
        let ratio = 1.2;
        let p = JointParams::default();
        let first_len = 30_000;
        let pos_a: Vec<f64> = (0..first_len).map(|i| i as f64).collect();
        let r_a = vec![ratio; first_len];
        let m_a = vec![1.0; first_len];
        let mut join = JoinState {
            capture_at: Some(20_000.0),
            ..JoinState::default()
        };
        let mut ya = vec![vec![0.0; first_len]];
        let ca = Controls {
            source_positions: &pos_a,
            ratios: &r_a,
            warps: None,
            mask: &m_a,
            lifters: None,
        };
        render_mapped(&x, &ca, &mut ya, &p, Some(&mut join), &never).unwrap();
        let cap = join.captured.clone().unwrap();
        let start = cap.output_index.floor() as usize;
        let frac = cap.output_index - start as f64;
        let len_b = total - start;
        let pos_b: Vec<f64> = (0..len_b).map(|i| (start + i) as f64).collect();
        let r_b = vec![ratio; len_b];
        let m_b = vec![1.0; len_b];
        let mut join_b = JoinState {
            start: Some(cap),
            start_fraction: frac,
            ..JoinState::default()
        };
        let cb = Controls {
            source_positions: &pos_b,
            ratios: &r_b,
            warps: None,
            mask: &m_b,
            lifters: None,
        };
        let mut yb = vec![vec![0.0; len_b]];
        render_mapped(&x, &cb, &mut yb, &p, Some(&mut join_b), &never).unwrap();
        let (mut e, mut s) = (0.0, 0.0);
        for i in (start + 2048)..(first_len - 2048) {
            e += (ya[0][i] - yb[0][i - start]).powi(2);
            s += ya[0][i].powi(2);
        }
        assert!(e / s < 1e-3, "join mismatch {}", e / s);
    }
}
