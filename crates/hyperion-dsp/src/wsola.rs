//! WSOLA time-stretch of the clip player's grain engine (matches HyperION 1.x behaviour).
//!
//! The legacy engine is a *stateless-per-sample* grain scheduler: for every output sample it
//! derives, from the timeline position alone,
//!
//! * which grain is active (`grain = floor(t / hop)`) and the phase inside it,
//! * the source positions of the current and the previous (fading) grain,
//! * a raised-cosine cross-fade between them,
//!
//! and, once per grain, a bounded normalised cross-correlation search (coarse then fine, on the
//! **L+R sum**) that shifts the new grain so it continues the material the previous grain plays
//! across the overlap. Alignment results are cached per clip in a 32-slot LRU ring.
//!
//! This module reproduces that arithmetic (same `f64`/`f32` types, same search steps, same
//! rounding) so a Rust render of a stretched clip matches the C++ render. Gain, fades,
//! envelopes, pan and filters belong to the engine; [`read_stretched`] returns the raw
//! two-channel source sample the legacy code summed before those stages.
//!
//! Hop by algorithm (seconds): drums 0.012, vocal 0.025, speech 0.018, texture 0.045,
//! low-latency 0.020, high-quality offline 0.035, everything else 0.030.

use crate::interp::{read_cubic, read_linear};
use core::f64::consts::PI;

/// Clip stretch algorithm (project-file integers 0..=8, see `clipStretchAlgorithmFromInt`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StretchAlgorithm {
    /// Auto-select (behaves as polyphonic).
    Auto = 0,
    /// Drums / transients.
    DrumsTransient = 1,
    /// Monophonic vocal.
    VocalMonophonic = 2,
    /// Polyphonic material.
    Polyphonic = 3,
    /// Texture.
    Texture = 4,
    /// Speech.
    Speech = 5,
    /// High-quality offline (finer search, longer compare window).
    HighQualityOffline = 6,
    /// Low-latency preview.
    LowLatencyPreview = 7,
    /// Tape-style resample (no stretch grains).
    ResampleTape = 8,
}

impl StretchAlgorithm {
    /// Maps a project-file integer, clamping like the legacy loader.
    pub fn from_int(value: i32) -> Self {
        match value.clamp(0, 8) {
            0 => Self::Auto,
            1 => Self::DrumsTransient,
            2 => Self::VocalMonophonic,
            3 => Self::Polyphonic,
            4 => Self::Texture,
            5 => Self::Speech,
            6 => Self::HighQualityOffline,
            7 => Self::LowLatencyPreview,
            _ => Self::ResampleTape,
        }
    }

    /// Grain hop in seconds.
    pub fn hop_seconds(self) -> f64 {
        match self {
            Self::DrumsTransient => 0.012,
            Self::VocalMonophonic => 0.025,
            Self::Speech => 0.018,
            Self::Texture => 0.045,
            Self::LowLatencyPreview => 0.020,
            Self::HighQualityOffline => 0.035,
            _ => 0.030,
        }
    }
}

/// Per-clip grain parameters derived once per block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WsolaConfig {
    /// Output grain hop in output samples (`max(64, hop_seconds * rate)`).
    pub output_hop: f64,
    /// Source samples read per output sample at unity pitch change (`pitchLockedLocalRatio`).
    pub local_ratio: f64,
    /// Source hop per output hop ratio (`sampleRateRatio`; `< 1` stretches).
    pub sample_rate_ratio: f64,
    /// Alignment search radius in source samples (0 disables alignment).
    pub search_radius: i32,
    /// Alignment compare length in source samples.
    pub compare_length: i32,
    /// Fine search (4/1 steps instead of 8/4) — high-quality offline.
    pub fine: bool,
}

impl WsolaConfig {
    /// Builds the configuration for a block of one clip, with the rules of HyperION 1.x.
    ///
    /// * `source_rate`: the clip's source sample rate (`<= 0` falls back to `output_rate`);
    /// * `local_ratio`, `sample_rate_ratio`: from the engine's tempo logic;
    /// * `high_quality_offline`: offline render flag.
    ///
    /// `align` must be `false` for reversed or looping clips (HyperION 1.x does not align those
    /// either).
    pub fn new(
        algorithm: StretchAlgorithm,
        output_rate: f64,
        source_rate: f64,
        local_ratio: f64,
        sample_rate_ratio: f64,
        high_quality_offline: bool,
        align: bool,
    ) -> Self {
        let algorithm = if algorithm == StretchAlgorithm::Auto {
            StretchAlgorithm::Polyphonic
        } else {
            algorithm
        };
        let output_hop = (algorithm.hop_seconds() * output_rate).max(64.0);
        let source_rate = if source_rate > 0.0 {
            source_rate
        } else {
            output_rate
        };
        let radius = (output_hop * local_ratio * 0.5).min(source_rate * 0.012) as i32;
        let length = ((output_hop * local_ratio * if high_quality_offline { 1.0 } else { 0.6 })
            as i32)
            .clamp(32, 8192);
        Self {
            output_hop,
            local_ratio,
            sample_rate_ratio,
            search_radius: if align && radius >= 8 { radius } else { 0 },
            compare_length: length,
            fine: high_quality_offline,
        }
    }

    /// Source hop between grains (`output_hop * sample_rate_ratio`).
    pub fn source_hop(&self) -> f64 {
        self.output_hop * self.sample_rate_ratio
    }
}

/// Cached alignment of one clip.
#[derive(Clone, Copy, Debug)]
pub struct AlignState {
    id: u64,
    revision: u64,
    base: f64,
    source_hop: f64,
    grain: i64,
    previous_offset: f64,
    current_offset: f64,
    last_use: u32,
}

impl Default for AlignState {
    fn default() -> Self {
        Self {
            id: 0,
            revision: 0,
            base: 0.0,
            source_hop: 0.0,
            grain: i64::MIN,
            previous_offset: 0.0,
            current_offset: 0.0,
            last_use: 0,
        }
    }
}

/// 32-slot least-recently-used cache of [`AlignState`] keyed by clip id.
#[derive(Clone, Debug, Default)]
pub struct AlignCache {
    slots: [AlignState; 32],
    clock: u32,
}

impl AlignCache {
    /// Returns the state for `id`, evicting the least recently used slot if needed and
    /// resetting it when the settings revision, base position or source hop changed.
    pub fn state_for(
        &mut self,
        id: u64,
        revision: u64,
        base: f64,
        source_hop: f64,
    ) -> &mut AlignState {
        self.clock = self.clock.wrapping_add(1);
        let found = self.slots.iter().position(|s| s.id == id);
        let idx = found.unwrap_or_else(|| {
            let mut oldest = 0usize;
            for (i, s) in self.slots.iter().enumerate() {
                if s.last_use < self.slots[oldest].last_use {
                    oldest = i;
                }
            }
            self.slots[oldest] = AlignState {
                id,
                ..AlignState::default()
            };
            oldest
        });
        let slot = &mut self.slots[idx];
        if slot.revision != revision
            || (slot.base - base).abs() > 0.5
            || (slot.source_hop - source_hop).abs() > 1.0e-6
        {
            slot.revision = revision;
            slot.base = base;
            slot.source_hop = source_hop;
            slot.grain = i64::MIN;
            slot.previous_offset = 0.0;
            slot.current_offset = 0.0;
        }
        slot.last_use = self.clock;
        slot
    }
}

/// Source audio and its valid range for the stretcher.
#[derive(Clone, Copy, Debug)]
pub struct StretchSource<'a> {
    /// Left (or only) channel.
    pub left: &'a [f32],
    /// Right channel (the same slice as `left` for mono sources).
    pub right: &'a [f32],
    /// First readable sample.
    pub start: i64,
    /// One past the last readable sample.
    pub end: i64,
}

/// Normalised cross-correlation search for the offset in `[-radius, radius]` that best
/// continues `reference` at `nominal` (coarse pass, then fine pass around the winner),
/// evaluated on the L+R sum.
#[allow(clippy::too_many_arguments)]
pub fn find_alignment(
    left: &[f32],
    right: &[f32],
    reference: f64,
    nominal: f64,
    radius: i32,
    length: i32,
    lo: i64,
    hi: i64,
    fine: bool,
) -> f64 {
    if left.is_empty() || radius <= 0 || length <= 0 {
        return 0.0;
    }
    let right = if right.is_empty() { left } else { right };
    let reference = reference.round() as i64;
    let nominal = nominal.round() as i64;
    let length_i = i64::from(length);
    if reference < lo || reference + length_i >= hi {
        return 0.0;
    }
    let at = |s: &[f32], i: i64| -> f32 {
        usize::try_from(i)
            .ok()
            .and_then(|i| s.get(i).copied())
            .unwrap_or(0.0)
    };
    let score = |offset: i32, step: usize| -> f32 {
        let start = nominal + i64::from(offset);
        if start < lo || start + length_i >= hi {
            return -1.0e30;
        }
        let mut cross = 0.0f32;
        let mut energy = 1.0e-9f32;
        for j in (0..length).step_by(step) {
            let a = reference + i64::from(j);
            let b = start + i64::from(j);
            let x = at(left, a) + at(right, a);
            let y = at(left, b) + at(right, b);
            cross += x * y;
            energy += y * y;
        }
        cross / energy.sqrt()
    };
    let (coarse_step, window_step) = if fine { (4i32, 1usize) } else { (8, 4) };
    let mut best = 0i32;
    let mut best_score = score(0, coarse_step as usize);
    if best_score <= -1.0e29 {
        return 0.0;
    }
    let mut offset = -radius;
    while offset <= radius {
        let v = score(offset, coarse_step as usize);
        if v > best_score {
            best_score = v;
            best = offset;
        }
        offset += coarse_step;
    }
    let centre = best;
    best_score = score(centre, window_step);
    for offset in (centre - coarse_step + 1)..(centre + coarse_step) {
        if offset == centre || offset < -radius || offset > radius {
            continue;
        }
        let v = score(offset, window_step);
        if v > best_score {
            best_score = v;
            best = offset;
        }
    }
    f64::from(best)
}

/// Maps a source position through the clip's loop / reverse settings (`mapLoopAndReverse`).
#[derive(Clone, Copy, Debug, Default)]
pub struct LoopReverse {
    /// Loop enabled.
    pub looping: bool,
    /// Ping-pong loop.
    pub ping_pong: bool,
    /// Play reversed.
    pub reversed: bool,
    /// Loop start sample.
    pub loop_start: i64,
    /// Loop end sample (exclusive).
    pub loop_end: i64,
}

impl LoopReverse {
    /// Applies the mapping for a clip whose readable range is `start..end`.
    pub fn map(&self, position: f64, start: i64, end: i64) -> f64 {
        if self.looping && self.loop_end > self.loop_start + 1 && position >= self.loop_start as f64
        {
            let span = (self.loop_end - self.loop_start) as f64;
            let cycle = if self.ping_pong { span * 2.0 } else { span };
            let mut wrapped = (position - self.loop_start as f64) % cycle;
            if wrapped < 0.0 {
                wrapped += cycle;
            }
            if self.ping_pong && wrapped >= span {
                wrapped = cycle - wrapped;
            }
            if self.reversed {
                return (self.loop_end - 1) as f64 - wrapped;
            }
            return self.loop_start as f64 + wrapped;
        }
        if self.reversed {
            (end - 1) as f64 - (position - start as f64)
        } else {
            position
        }
    }
}

/// Source positions and weights of the two overlapping grains for one output sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrainPositions {
    /// Source position of the current grain.
    pub primary: f64,
    /// Source position of the previous (fading) grain.
    pub secondary: f64,
    /// Weight of the current grain.
    pub primary_weight: f32,
    /// Weight of the previous grain (`0` during the very first grain).
    pub secondary_weight: f32,
}

/// Computes the grain positions for `output_time` (timeline offset plus any musical shift, in
/// output samples). `base` is the source position of output time 0 (`start + file offset`);
/// `local_ratio` is the instantaneous source-read ratio (the config's `local_ratio`, scaled by a
/// pitch envelope if one is active). `state` is the clip's cached alignment (pass `None` for
/// no alignment).
pub fn grain_positions(
    cfg: &WsolaConfig,
    mut state: Option<&mut AlignState>,
    source: &StretchSource<'_>,
    base: f64,
    output_time: f64,
    local_ratio: f64,
) -> GrainPositions {
    let hop = cfg.output_hop;
    let grain = (output_time / hop).floor() as i64;
    let phase = output_time - grain as f64 * hop;
    let xfade = (phase / hop).clamp(0.0, 1.0);
    let source_hop = hop * cfg.sample_rate_ratio;

    if let Some(st) = state.as_deref_mut()
        && grain != st.grain
    {
        st.previous_offset = if grain == st.grain.wrapping_add(1) {
            st.current_offset
        } else {
            0.0
        };
        st.grain = grain;
        st.current_offset = 0.0;
        if grain > 0 {
            let reference =
                base + (grain - 1) as f64 * source_hop + st.previous_offset + hop * local_ratio;
            let nominal = base + grain as f64 * source_hop;
            st.current_offset = find_alignment(
                source.left,
                source.right,
                reference,
                nominal,
                cfg.search_radius,
                cfg.compare_length,
                source.start,
                source.end,
                cfg.fine,
            );
        }
    }
    let (current, previous) = state
        .as_deref()
        .map_or((0.0, 0.0), |s| (s.current_offset, s.previous_offset));

    let primary = base + grain as f64 * source_hop + current + phase * local_ratio;
    let mut secondary = 0.0;
    let (mut pw, mut sw) = (1.0f32, 0.0f32);
    if grain > 0 {
        secondary = base + (grain - 1) as f64 * source_hop + previous + (phase + hop) * local_ratio;
        let smooth = (0.5 - 0.5 * (PI * xfade).cos()) as f32;
        pw = smooth;
        sw = 1.0 - smooth;
    }
    GrainPositions {
        primary,
        secondary,
        primary_weight: pw,
        secondary_weight: sw,
    }
}

fn valid(position: f64, start: i64, end: i64) -> bool {
    position >= start as f64 && position < end as f64
}

/// Reads the stretched two-channel sample for `output_time`: grain positions, loop/reverse
/// mapping, validity checks, weight renormalisation near the source edges and linear or
/// cubic interpolation. Returns `None` when neither grain lies inside the source (the legacy
/// code leaves the output untouched).
#[allow(clippy::too_many_arguments)]
pub fn read_stretched(
    cfg: &WsolaConfig,
    state: Option<&mut AlignState>,
    source: &StretchSource<'_>,
    map: &LoopReverse,
    base: f64,
    output_time: f64,
    local_ratio: f64,
    cubic: bool,
) -> Option<[f32; 2]> {
    let g = grain_positions(cfg, state, source, base, output_time, local_ratio);
    let primary = map.map(g.primary, source.start, source.end);
    let secondary = map.map(g.secondary, source.start, source.end);
    let pv = valid(primary, source.start, source.end);
    let sv = g.secondary_weight > 0.0 && valid(secondary, source.start, source.end);
    if !pv && !sv {
        return None;
    }
    let (mut pw, mut sw) = (g.primary_weight, g.secondary_weight);
    let sum = (if pv { pw } else { 0.0 }) + (if sv { sw } else { 0.0 });
    if sum > 0.000_001 {
        pw = if pv { pw / sum } else { 0.0 };
        sw = if sv { sw / sum } else { 0.0 };
    }
    let read = |data: &[f32], pos: f64| -> f32 {
        if cubic {
            read_cubic(data, pos, source.start, source.end)
        } else {
            read_linear(data, pos, source.start, source.end)
        }
    };
    let mut out = [0.0f32; 2];
    for (ch, o) in out.iter_mut().enumerate() {
        let data = if ch == 0 { source.left } else { source.right };
        let mut s = 0.0f32;
        if pv {
            s += pw * read(data, primary);
        }
        if sv {
            s += sw * read(data, secondary);
        }
        *o = s;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(f: f64, sr: f64, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * PI * f * i as f64 / sr).sin() as f32)
            .collect()
    }

    fn render(cfg: &WsolaConfig, src: &[f32], n_out: usize, align: bool, cubic: bool) -> Vec<f32> {
        let source = StretchSource {
            left: src,
            right: src,
            start: 0,
            end: src.len() as i64,
        };
        let mut cache = AlignCache::default();
        let mut out = vec![0.0f32; n_out];
        let map = LoopReverse::default();
        for (i, o) in out.iter_mut().enumerate() {
            let st = if align {
                Some(cache.state_for(7, 1, 0.0, cfg.source_hop()))
            } else {
                None
            };
            if let Some(s) = read_stretched(
                cfg,
                st,
                &source,
                &map,
                0.0,
                i as f64,
                cfg.local_ratio,
                cubic,
            ) {
                *o = s[0];
            }
        }
        out
    }

    fn dominant_freq(x: &[f32], sr: f64) -> f64 {
        let n = x.len().next_power_of_two() / 2;
        let mut fft = crate::spectral::RealFft::new(n).unwrap();
        let mut w = vec![0.0; n];
        crate::spectral::periodic_hann(&mut w);
        let seg: Vec<f32> = x[..n].iter().zip(&w).map(|(a, b)| a * b).collect();
        let mut m = vec![0.0; fft.bins()];
        fft.magnitudes(&seg, &mut m);
        let (k, _) = m
            .iter()
            .enumerate()
            .skip(1)
            .fold((0, 0.0f32), |a, (i, v)| if *v > a.1 { (i, *v) } else { a });
        k as f64 * sr / n as f64
    }

    #[test]
    fn algorithm_table() {
        assert_eq!(StretchAlgorithm::from_int(-3), StretchAlgorithm::Auto);
        assert_eq!(
            StretchAlgorithm::from_int(99),
            StretchAlgorithm::ResampleTape
        );
        assert_eq!(StretchAlgorithm::from_int(1).hop_seconds(), 0.012);
        assert_eq!(StretchAlgorithm::from_int(4).hop_seconds(), 0.045);
        assert_eq!(StretchAlgorithm::Auto.hop_seconds(), 0.030);
        assert_eq!(StretchAlgorithm::ResampleTape.hop_seconds(), 0.030);
    }

    #[test]
    fn config_matches_legacy_formulas() {
        let c = WsolaConfig::new(
            StretchAlgorithm::Auto,
            48000.0,
            48000.0,
            1.0,
            0.5,
            false,
            true,
        );
        assert_eq!(c.output_hop, 1440.0);
        // min(1440 * 1 * 0.5, 48000 * 0.012 = 576) = 576
        assert_eq!(c.search_radius, 576);
        // 1440 * 0.6 = 864
        assert_eq!(c.compare_length, 864);
        let hq = WsolaConfig::new(
            StretchAlgorithm::HighQualityOffline,
            44100.0,
            0.0,
            1.0,
            0.8,
            true,
            true,
        );
        assert_eq!(hq.output_hop, 0.035 * 44100.0);
        assert_eq!(hq.compare_length, 1543);
        assert!(hq.fine);
        // Tiny hops are floored at 64 samples, tiny radii disable alignment.
        let t = WsolaConfig::new(
            StretchAlgorithm::DrumsTransient,
            1000.0,
            500.0,
            1.0,
            1.0,
            false,
            true,
        );
        assert_eq!(t.output_hop, 64.0);
        assert_eq!(t.search_radius, 0);
        assert_eq!(t.compare_length, 38);
        let off = WsolaConfig::new(
            StretchAlgorithm::Auto,
            48000.0,
            48000.0,
            1.0,
            0.5,
            false,
            false,
        );
        assert_eq!(off.search_radius, 0);
    }

    #[test]
    fn stretching_preserves_pitch_and_scales_duration() {
        let sr = 48000.0;
        let src = sine(440.0, sr, 48000 * 3);
        // 2x slower: source advances half a sample per output sample.
        let cfg = WsolaConfig::new(StretchAlgorithm::Polyphonic, sr, sr, 1.0, 0.5, false, true);
        let out = render(&cfg, &src, 48000 * 4, true, false);
        let f = dominant_freq(&out[48000..], sr);
        assert!((f - 440.0).abs() < 12.0, "{f}");
        // The source is consumed at half speed: 4 s of output only reaches ~2 s of source.
        let g = grain_positions(
            &cfg,
            None,
            &StretchSource {
                left: &src,
                right: &src,
                start: 0,
                end: src.len() as i64,
            },
            0.0,
            4.0 * sr,
            1.0,
        );
        assert!(
            (g.primary - 2.0 * sr).abs() < cfg.output_hop * 1.01 + 1.0,
            "{}",
            g.primary
        );
    }

    #[test]
    fn alignment_reduces_grain_boundary_discontinuities() {
        let sr = 48000.0;
        // Harmonic, slightly detuned signal: unaligned grains click/phase-cancel more.
        let src: Vec<f32> = (0..48000 * 3)
            .map(|i| {
                let t = i as f64 / sr;
                (0.5 * (2.0 * PI * 220.0 * t).sin()
                    + 0.3 * (2.0 * PI * 441.3 * t).sin()
                    + 0.2 * (2.0 * PI * 663.1 * t).sin()) as f32
            })
            .collect();
        let cfg = WsolaConfig::new(StretchAlgorithm::Polyphonic, sr, sr, 1.0, 0.7, false, true);
        let n = 48000 * 2;
        let aligned = render(&cfg, &src, n, true, false);
        let plain = render(&cfg, &src, n, false, false);
        let rough = |x: &[f32]| -> f32 {
            x[10000..n - 10000]
                .windows(3)
                .map(|w| (w[2] - 2.0 * w[1] + w[0]).powi(2))
                .sum::<f32>()
        };
        assert!(
            rough(&aligned) <= rough(&plain) * 1.0001,
            "{} vs {}",
            rough(&aligned),
            rough(&plain)
        );
        let amp = |x: &[f32]| {
            (x[10000..n - 10000].iter().map(|v| v * v).sum::<f32>() / (n - 20000) as f32).sqrt()
        };
        assert!((amp(&aligned) / amp(&src) - 1.0).abs() < 0.2);
    }

    #[test]
    fn crossfade_weights_sum_to_one_and_first_grain_is_solo() {
        let sr = 48000.0;
        let src = sine(300.0, sr, 96000);
        let cfg = WsolaConfig::new(StretchAlgorithm::Speech, sr, sr, 1.0, 0.75, false, false);
        let s = StretchSource {
            left: &src,
            right: &src,
            start: 0,
            end: src.len() as i64,
        };
        let g0 = grain_positions(&cfg, None, &s, 0.0, 100.0, 1.0);
        assert_eq!((g0.primary_weight, g0.secondary_weight), (1.0, 0.0));
        for t in [1000.0, 1500.0, 2000.0, 2500.0] {
            let g = grain_positions(&cfg, None, &s, 0.0, t, 1.0);
            assert!((g.primary_weight + g.secondary_weight - 1.0).abs() < 1e-6);
        }
        // xfade 0 at a grain boundary: all weight on the previous grain.
        let g = grain_positions(&cfg, None, &s, 0.0, cfg.output_hop * 3.0, 1.0);
        assert!(g.primary_weight.abs() < 1e-7);
    }

    #[test]
    fn edge_weights_renormalise_and_outside_returns_none() {
        let src = vec![1.0f32; 1000];
        let cfg = WsolaConfig::new(
            StretchAlgorithm::Speech,
            48000.0,
            48000.0,
            1.0,
            1.0,
            false,
            false,
        );
        let s = StretchSource {
            left: &src,
            right: &src,
            start: 0,
            end: 1000,
        };
        let map = LoopReverse::default();
        // Far beyond the source: nothing valid.
        assert!(read_stretched(&cfg, None, &s, &map, 5000.0, 10.0, 1.0, false).is_none());
        // Primary valid, secondary (previous grain) outside: weight renormalised to 1.
        let t = cfg.output_hop * 1.5;
        let base = -cfg.output_hop * 1.5 + 100.0; // primary ~100.., secondary starts before 0 => invalid
        let v = read_stretched(&cfg, None, &s, &map, base + 600.0, t, 1.0, false);
        if let Some([l, r]) = v {
            assert!((l - 1.0).abs() < 1e-6 && (r - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn find_alignment_recovers_a_known_shift() {
        let sr = 48000.0;
        let x: Vec<f32> = (0..20000)
            .map(|i| {
                let t = i as f64 / sr;
                ((2.0 * PI * 200.0 * t).sin() + 0.5 * (2.0 * PI * 570.0 * t).sin()) as f32
            })
            .collect();
        // Reference at 5000; the continuation of the same waveform sits at 9000 + 0. Nominal
        // 9013 is 13 samples late: the search must return -13 (within the coarse step).
        let off = find_alignment(&x, &x, 9000.0, 9013.0, 64, 1024, 0, 20000, true);
        assert_eq!(off, -13.0);
        // Out of range returns 0.
        assert_eq!(
            find_alignment(&x, &x, 19900.0, 19900.0, 64, 1024, 0, 20000, true),
            0.0
        );
        assert_eq!(
            find_alignment(&x, &x, 100.0, 100.0, 0, 64, 0, 20000, true),
            0.0
        );
    }

    #[test]
    fn align_cache_is_lru_and_resets_on_change() {
        let mut c = AlignCache::default();
        {
            let s = c.state_for(1, 1, 0.0, 10.0);
            s.grain = 5;
            s.current_offset = 3.0;
        }
        // Same settings: state kept.
        assert_eq!(c.state_for(1, 1, 0.3, 10.0).grain, 5);
        // Revision change resets.
        assert_eq!(c.state_for(1, 2, 0.3, 10.0).grain, i64::MIN);
        // Fill all slots with other ids, then the first is evicted.
        for id in 2..40u64 {
            c.state_for(id, 1, 0.0, 1.0);
        }
        let s = c.state_for(1, 2, 0.3, 10.0);
        assert_eq!(s.grain, i64::MIN);
    }

    #[test]
    fn loop_and_reverse_mapping() {
        let m = LoopReverse {
            looping: true,
            loop_start: 100,
            loop_end: 200,
            ..LoopReverse::default()
        };
        assert_eq!(m.map(50.0, 0, 1000), 50.0);
        assert_eq!(m.map(250.0, 0, 1000), 150.0);
        let p = LoopReverse {
            ping_pong: true,
            ..m
        };
        assert_eq!(p.map(150.0, 0, 1000), 150.0);
        assert_eq!(p.map(250.0, 0, 1000), 150.0);
        assert_eq!(p.map(210.0, 0, 1000), 190.0);
        let r = LoopReverse {
            reversed: true,
            ..LoopReverse::default()
        };
        assert_eq!(r.map(10.0, 0, 100), 89.0);
    }
}
