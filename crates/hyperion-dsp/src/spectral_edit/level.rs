//! Level and tone tools: Loudness Control (integrated loudness to a target under a true-peak
//! ceiling), Leveler (slow gain riding to a target RMS), a six-band EQ and EQ Match (the
//! tonal balance of a learned reference).

use std::sync::{Arc, RwLock};

use super::document::{Planar, planar_len};
use super::module::{
    Learned, ModuleCategory, ModuleError, ParamSpec, ParamUnit, Params, SpectralModule,
};
use super::ops::{Region, default_stft_for};
use super::stft::{StftLayout, process_frames};
use super::utility::{Summary, peak_kernel};
use super::{Job, db_to_gain, gain_to_db};
use crate::mastering::measure::measure;

// ------------------------------------------------------------------- loudness control

/// Loudness standards, in the order of the Standard choice, with their targets (LUFS; the
/// first uses the Target parameter).
const LOUDNESS_STANDARDS: &[(&str, f64)] = &[
    ("Custom", f64::NAN),
    ("Streaming (-14 LUFS)", -14.0),
    ("Apple Music (-16 LUFS)", -16.0),
    ("Podcast (-16 LUFS)", -16.0),
    ("EBU R128 (-23 LUFS)", -23.0),
    ("ATSC A/85 (-24 LUFS)", -24.0),
    ("Netflix (-27 LUFS)", -27.0),
];

/// Integrated loudness (LUFS) and true peak (dBTP) of the first two channels; `None` when
/// the gate lets nothing through.
pub fn loudness_of(audio: &[Vec<f32>], sample_rate: f64) -> Option<(f32, f32)> {
    let chans: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let m = measure(&chans, sample_rate, &|| false).ok()?;
    (m.valid && m.integrated_lufs.is_finite()).then_some((m.integrated_lufs, m.true_peak_db))
}

/// Look-ahead brickwall limiter on all channels together: the gain each sample needs to
/// stay under `ceiling` (linear; peaks between samples included), its running minimum over
/// the next 1.5 ms, smoothed by a box of the same length, instant attack and an exponential
/// release of `release_ms`.
pub fn true_peak_limit(audio: &mut [Vec<f32>], sample_rate: f64, ceiling: f32, release_ms: f64) {
    let n = planar_len(audio);
    if n == 0 || ceiling <= 0.0 {
        return;
    }
    let look = ((0.0015 * sample_rate) as usize).max(1);
    let kernel = peak_kernel();
    let need: Vec<f32> = (0..n)
        .map(|i| {
            let mut peak = 0.0f32;
            for c in audio.iter() {
                let mut p = c[i].abs();
                if p > 0.7 * ceiling && i + 1 < n {
                    for k in [0.25, 0.5, 0.75] {
                        p = p.max(kernel.read(c, i as f64 + k, 1.0).abs());
                    }
                }
                peak = peak.max(p);
            }
            if peak > ceiling { ceiling / peak } else { 1.0 }
        })
        .collect();
    // Running minimum over [i, i + look] with a monotonic queue of indices.
    let mut ahead = vec![1.0f32; n];
    let mut queue = std::collections::VecDeque::new();
    let mut next = 0;
    for (i, slot) in ahead.iter_mut().enumerate() {
        while next < n && next <= i + look {
            while queue.back().is_some_and(|&j: &usize| need[j] >= need[next]) {
                queue.pop_back();
            }
            queue.push_back(next);
            next += 1;
        }
        while queue.front().is_some_and(|&j| j < i) {
            queue.pop_front();
        }
        *slot = queue.front().map_or(1.0, |&j| need[j]);
    }
    // Box smoothing over the last look + 1 values, so the gain is down before the peak.
    let mut sum = 0.0f64;
    let rel = (-1.0 / (sample_rate * release_ms.max(1.0) * 0.001)).exp() as f32;
    let mut g = 1.0f32;
    for i in 0..n {
        sum += f64::from(ahead[i]);
        if i > look {
            sum -= f64::from(ahead[i - look - 1]);
        }
        let target = (sum / (i + 1).min(look + 1) as f64) as f32;
        g = if target < g {
            target
        } else {
            target + (g - target) * rel
        };
        for c in audio.iter_mut() {
            c[i] *= g;
        }
    }
}

/// Loudness Control: brings the integrated loudness to a standard's target with a
/// true-peak limiter after the gain (up to three passes, as the limiter lowers it again).
#[derive(Debug, Default)]
pub struct LoudnessTool {
    summary: Summary,
}

const LOUDNESS_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice(
        "preset",
        "Standard",
        &[
            "Custom",
            "Streaming (-14 LUFS)",
            "Apple Music (-16 LUFS)",
            "Podcast (-16 LUFS)",
            "EBU R128 (-23 LUFS)",
            "ATSC A/85 (-24 LUFS)",
            "Netflix (-27 LUFS)",
        ],
        1,
    ),
    ParamSpec::range(
        "target",
        "Target loudness",
        ParamUnit::Lufs,
        -40.0,
        -5.0,
        -14.0,
    )
    .with_step(0.1),
    ParamSpec::range(
        "ceiling",
        "True peak ceiling",
        ParamUnit::Dbfs,
        -9.0,
        0.0,
        -1.0,
    )
    .with_step(0.1),
    ParamSpec::range(
        "release",
        "Limiter release",
        ParamUnit::Milliseconds,
        5.0,
        500.0,
        80.0,
    )
    .with_step(1.0),
];

impl LoudnessTool {
    /// Target (LUFS) of `params`.
    pub fn target(params: &Params) -> f64 {
        let i = params.choice("preset").min(LOUDNESS_STANDARDS.len() - 1);
        if i == 0 {
            params.get("target")
        } else {
            LOUDNESS_STANDARDS[i].1
        }
    }
}

impl SpectralModule for LoudnessTool {
    fn id(&self) -> &'static str {
        "loudness"
    }
    fn name(&self) -> &'static str {
        "Loudness Control"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        LOUDNESS_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.0
    }
    fn result_summary(&self) -> Option<String> {
        self.summary.get()
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let sr = region.sample_rate;
        let target = Self::target(params);
        let ceiling = db_to_gain(params.get("ceiling") as f32);
        let release = params.get("release");
        for pass in 0..3 {
            let Some((lufs, _)) = loudness_of(audio, sr).filter(|m| m.0 > -69.0) else {
                return Err(ModuleError::Refused(
                    "the audio is too quiet to measure loudness",
                ));
            };
            let diff = target - f64::from(lufs);
            if pass > 0 && diff.abs() < 0.05 {
                break;
            }
            let g = db_to_gain(diff as f32);
            for v in audio.iter_mut().flat_map(|c| c.iter_mut()) {
                *v *= g;
            }
            true_peak_limit(audio, sr, ceiling, release);
            job.report(f64::from(pass + 1) / 3.0)?;
        }
        if let Some((lufs, tp)) = loudness_of(audio, sr) {
            self.summary
                .set(format!("Result: {lufs:.1} LUFS, true peak {tp:.1} dBTP."));
        }
        Ok(())
    }
}

// --------------------------------------------------------------------------- leveler

/// Leveler settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelerOptions {
    /// Level to ride towards (dBFS RMS).
    pub target_db: f32,
    /// Largest boost (dB).
    pub max_boost_db: f32,
    /// Largest cut (dB).
    pub max_cut_db: f32,
    /// Length of the RMS window (ms).
    pub window_ms: f64,
    /// Time constant of the gain smoothing (ms).
    pub speed_ms: f64,
    /// Below this level the gain holds (dBFS RMS).
    pub gate_db: f32,
}

impl Default for LevelerOptions {
    fn default() -> Self {
        Self {
            target_db: -20.0,
            max_boost_db: 9.0,
            max_cut_db: 9.0,
            window_ms: 400.0,
            speed_ms: 500.0,
            gate_db: -50.0,
        }
    }
}

/// Rides the gain of `audio` (all channels alike) towards a target RMS: the RMS of a
/// centred window every eighth of a window, the gain that reaches the target (limited,
/// held through quiet parts), smoothed forwards and backwards and interpolated per sample.
pub fn level(audio: &mut [Vec<f32>], sample_rate: f64, o: &LevelerOptions) {
    let n = planar_len(audio);
    if n == 0 {
        return;
    }
    let chans = audio.len().max(1) as f64;
    let win = ((o.window_ms * sample_rate / 1000.0) as usize).max(1);
    let hop = (win / 8).max(1);
    let mut cum = Vec::with_capacity(n + 1);
    cum.push(0.0f64);
    let mut acc = 0.0;
    for i in 0..n {
        acc += audio
            .iter()
            .map(|c| f64::from(c[i]) * f64::from(c[i]))
            .sum::<f64>()
            / chans;
        cum.push(acc);
    }
    let points = n / hop + 2;
    let mut gains = Vec::with_capacity(points);
    let mut held = 0.0f64;
    for k in 0..points {
        let c = k * hop;
        let a = c.saturating_sub(win / 2).min(n);
        let b = (c + win / 2).min(n);
        if b > a {
            let r = ((cum[b] - cum[a]) / (b - a) as f64).sqrt();
            let level = gain_to_db(r as f32, -160.0);
            if level > o.gate_db {
                held = f64::from((o.target_db - level).clamp(-o.max_cut_db, o.max_boost_db));
            }
        }
        gains.push(held);
    }
    let coeff = (-(hop as f64) / (o.speed_ms * 0.001 * sample_rate).max(1e-9)).exp();
    for i in 1..gains.len() {
        gains[i] = gains[i] + (gains[i - 1] - gains[i]) * coeff;
    }
    for i in (0..gains.len() - 1).rev() {
        gains[i] = gains[i] + (gains[i + 1] - gains[i]) * coeff;
    }
    for i in 0..n {
        let pos = i as f64 / hop as f64;
        let k = (pos as usize).min(gains.len() - 2);
        let frac = pos - k as f64;
        let g = db_to_gain((gains[k] + (gains[k + 1] - gains[k]) * frac) as f32);
        for c in audio.iter_mut() {
            c[i] *= g;
        }
    }
}

/// Leveler: evens out level changes over seconds (a speaker moving, quiet and loud
/// passages) by riding the gain towards a target RMS.
#[derive(Debug, Default)]
pub struct LevelerTool;

const LEVELER_PARAMS: &[ParamSpec] = &[
    ParamSpec::range("target", "Target RMS", ParamUnit::Dbfs, -40.0, -6.0, -20.0).with_step(0.1),
    ParamSpec::range("maxBoost", "Max boost", ParamUnit::Db, 0.0, 24.0, 9.0).with_step(0.1),
    ParamSpec::range("maxCut", "Max cut", ParamUnit::Db, 0.0, 24.0, 9.0).with_step(0.1),
    ParamSpec::range(
        "window",
        "Detection window",
        ParamUnit::Milliseconds,
        50.0,
        2000.0,
        400.0,
    )
    .with_step(1.0),
    ParamSpec::range(
        "speed",
        "Speed",
        ParamUnit::Milliseconds,
        50.0,
        3000.0,
        500.0,
    )
    .with_step(1.0),
    ParamSpec::range("gate", "Ignore below", ParamUnit::Dbfs, -80.0, -20.0, -50.0).with_step(0.5),
];

impl LevelerTool {
    /// Options of `params`.
    pub fn options(params: &Params) -> LevelerOptions {
        LevelerOptions {
            target_db: params.get("target") as f32,
            max_boost_db: params.get("maxBoost") as f32,
            max_cut_db: params.get("maxCut") as f32,
            window_ms: params.get("window"),
            speed_ms: params.get("speed"),
            gate_db: params.get("gate") as f32,
        }
    }
}

impl SpectralModule for LevelerTool {
    fn id(&self) -> &'static str {
        "leveler"
    }
    fn name(&self) -> &'static str {
        "Leveler"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        LEVELER_PARAMS
    }
    fn context_seconds(&self, params: &Params) -> f64 {
        params.get("window") / 1000.0 + 0.5
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        level(audio, region.sample_rate, &Self::options(params));
        Ok(())
    }
}

// -------------------------------------------------------------------------------- EQ

/// Filter shapes of an EQ band, in the order of the Type choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandShape {
    /// High-pass ("Low cut").
    LowCut,
    /// Low shelf.
    LowShelf,
    /// Peaking bell.
    Bell,
    /// High shelf.
    HighShelf,
    /// Low-pass ("High cut").
    HighCut,
    /// Notch.
    Notch,
}

impl BandShape {
    fn from_index(i: usize) -> Self {
        match i {
            0 => Self::LowCut,
            1 => Self::LowShelf,
            3 => Self::HighShelf,
            4 => Self::HighCut,
            5 => Self::Notch,
            _ => Self::Bell,
        }
    }
}

/// One second-order section (`b0 b1 b2 a1 a2`, `a0 = 1`) after the audio EQ cookbook of
/// R. Bristow-Johnson.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Section {
    b: [f64; 3],
    a: [f64; 2],
}

impl Section {
    /// The section for `shape` at `freq` (clamped below Nyquist), `gain_db` and `q`.
    pub fn new(shape: BandShape, sample_rate: f64, freq: f64, gain_db: f64, q: f64) -> Self {
        let f = freq.clamp(1.0, 0.4999 * sample_rate);
        let q = q.max(0.025);
        let w = core::f64::consts::TAU * f / sample_rate;
        let (sw, cw) = w.sin_cos();
        let alpha = sw / (2.0 * q);
        let amp = 10f64.powf(gain_db / 40.0);
        let (b, a0, a) = match shape {
            BandShape::HighCut => (
                [(1.0 - cw) / 2.0, 1.0 - cw, (1.0 - cw) / 2.0],
                1.0 + alpha,
                [-2.0 * cw, 1.0 - alpha],
            ),
            BandShape::LowCut => (
                [(1.0 + cw) / 2.0, -(1.0 + cw), (1.0 + cw) / 2.0],
                1.0 + alpha,
                [-2.0 * cw, 1.0 - alpha],
            ),
            BandShape::Notch => ([1.0, -2.0 * cw, 1.0], 1.0 + alpha, [-2.0 * cw, 1.0 - alpha]),
            BandShape::Bell => (
                [1.0 + alpha * amp, -2.0 * cw, 1.0 - alpha * amp],
                1.0 + alpha / amp,
                [-2.0 * cw, 1.0 - alpha / amp],
            ),
            BandShape::LowShelf | BandShape::HighShelf => {
                let s = if shape == BandShape::LowShelf {
                    1.0
                } else {
                    -1.0
                };
                let beta = 2.0 * amp.sqrt() * alpha;
                let (ap, am) = (amp + 1.0, amp - 1.0);
                (
                    [
                        amp * (ap - s * am * cw + beta),
                        2.0 * s * amp * (am - s * ap * cw),
                        amp * (ap - s * am * cw - beta),
                    ],
                    ap + s * am * cw + beta,
                    [-2.0 * s * (am + s * ap * cw), ap + s * am * cw - beta],
                )
            }
        };
        Self {
            b: [b[0] / a0, b[1] / a0, b[2] / a0],
            a: [a[0] / a0, a[1] / a0],
        }
    }

    /// Filters `x` in place from a fresh state (transposed direct form II).
    pub fn run(&self, x: &mut [f32]) {
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for v in x.iter_mut() {
            let i = f64::from(*v);
            let o = self.b[0] * i + s1;
            s1 = self.b[1] * i - self.a[0] * o + s2;
            s2 = self.b[2] * i - self.a[1] * o;
            *v = o as f32;
        }
    }

    /// Forward then backward (zero phase, squared magnitude); each pass starts settled on
    /// its first sample, so a constant level does not ring in.
    pub fn run_zero_phase(&self, x: &mut [f32]) {
        let dc = (self.b[0] + self.b[1] + self.b[2]) / (1.0 + self.a[0] + self.a[1]);
        for backward in [false, true] {
            if backward {
                x.reverse();
            }
            if let Some(&first) = x.first() {
                // Steady state of the transposed form for a constant input `first`.
                let i = f64::from(first);
                let o = dc * i;
                let mut s2 = self.b[2] * i - self.a[1] * o;
                let mut s1 = self.b[1] * i - self.a[0] * o + s2;
                for v in x.iter_mut() {
                    let i = f64::from(*v);
                    let o = self.b[0] * i + s1;
                    s1 = self.b[1] * i - self.a[0] * o + s2;
                    s2 = self.b[2] * i - self.a[1] * o;
                    *v = o as f32;
                }
            }
            if backward {
                x.reverse();
            }
        }
    }

    /// Magnitude at `freq`, in dB (floored at -240 dB).
    pub fn response_db(&self, sample_rate: f64, freq: f64) -> f64 {
        let w = core::f64::consts::TAU * freq / sample_rate;
        let z1 = (w.cos(), -w.sin());
        let z2 = ((2.0 * w).cos(), -(2.0 * w).sin());
        let num = (
            self.b[0] + self.b[1] * z1.0 + self.b[2] * z2.0,
            self.b[1] * z1.1 + self.b[2] * z2.1,
        );
        let den = (
            1.0 + self.a[0] * z1.0 + self.a[1] * z2.0,
            self.a[0] * z1.1 + self.a[1] * z2.1,
        );
        let m = ((num.0 * num.0 + num.1 * num.1) / (den.0 * den.0 + den.1 * den.1)).sqrt();
        20.0 * m.max(1e-12).log10()
    }
}

/// EQ bands; the parameter ids carry the band number ("freq3").
pub const EQ_BANDS: usize = 6;

const EQ_TYPES: &[&str] = &[
    "Low cut",
    "Low shelf",
    "Bell",
    "High shelf",
    "High cut",
    "Notch",
];

macro_rules! eq_band {
    ($n:literal, $on:expr, $ty:expr, $freq:expr) => {
        [
            ParamSpec::toggle(concat!("on", $n), "Enabled", $on),
            ParamSpec::choice(concat!("type", $n), "Type", EQ_TYPES, $ty),
            ParamSpec::range(
                concat!("freq", $n),
                "Frequency",
                ParamUnit::Hz,
                20.0,
                20_000.0,
                $freq,
            )
            .with_step(1.0),
            ParamSpec::range(concat!("gain", $n), "Gain", ParamUnit::Db, -24.0, 24.0, 0.0)
                .with_step(0.1),
            ParamSpec::range(concat!("q", $n), "Q", ParamUnit::None, 0.1, 30.0, 0.71)
                .with_step(0.01),
        ]
    };
}

const EQ_PARAMS: &[ParamSpec] = &{
    let bands = [
        eq_band!("1", false, 1, 80.0),
        eq_band!("2", false, 2, 250.0),
        eq_band!("3", true, 2, 1000.0),
        eq_band!("4", false, 2, 3000.0),
        eq_band!("5", false, 2, 8000.0),
        eq_band!("6", false, 3, 14_000.0),
    ];
    let mut out = [ParamSpec::toggle("linear", "Zero phase", true); 1 + 5 * EQ_BANDS];
    let mut b = 0;
    while b < EQ_BANDS {
        let mut k = 0;
        while k < 5 {
            out[1 + 5 * b + k] = bands[b][k];
            k += 1;
        }
        b += 1;
    }
    out
};

const BAND_IDS: [[&str; 5]; EQ_BANDS] = [
    ["on1", "type1", "freq1", "gain1", "q1"],
    ["on2", "type2", "freq2", "gain2", "q2"],
    ["on3", "type3", "freq3", "gain3", "q3"],
    ["on4", "type4", "freq4", "gain4", "q4"],
    ["on5", "type5", "freq5", "gain5", "q5"],
    ["on6", "type6", "freq6", "gain6", "q6"],
];

/// EQ: six bands of cuts, shelves, bells and notches, zero phase (each section forwards
/// and backwards at half gain, so cuts and notches are twice as steep) or minimum phase.
#[derive(Debug, Default)]
pub struct EqTool;

impl EqTool {
    /// The enabled sections of `params`; in zero-phase mode at half gain.
    pub fn sections(params: &Params, sample_rate: f64) -> Vec<Section> {
        let half = if params.toggle("linear") { 0.5 } else { 1.0 };
        BAND_IDS
            .iter()
            .filter(|ids| params.toggle(ids[0]))
            .map(|ids| {
                Section::new(
                    BandShape::from_index(params.choice(ids[1])),
                    sample_rate,
                    params.get(ids[2]),
                    params.get(ids[3]) * half,
                    params.get(ids[4]),
                )
            })
            .collect()
    }

    /// Response of `params` at `freq` (dB), as the audio gets it.
    pub fn response_db(params: &Params, sample_rate: f64, freq: f64) -> f64 {
        let passes = if params.toggle("linear") { 2.0 } else { 1.0 };
        Self::sections(params, sample_rate)
            .iter()
            .map(|s| s.response_db(sample_rate, freq))
            .sum::<f64>()
            * passes
    }
}

impl SpectralModule for EqTool {
    fn id(&self) -> &'static str {
        "eq"
    }
    fn name(&self) -> &'static str {
        "EQ"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        EQ_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.3
    }
    fn response_curve_db(
        &self,
        params: &Params,
        sample_rate: f64,
        freqs_hz: &[f64],
        out_db: &mut [f32],
    ) -> bool {
        if freqs_hz.len() != out_db.len() || sample_rate.is_nan() || sample_rate <= 0.0 {
            return false;
        }
        // The same sum as `response_db`, without collecting the sections.
        let (half, passes) = if params.toggle("linear") {
            (0.5, 2.0)
        } else {
            (1.0, 1.0)
        };
        let mut sections = [None; EQ_BANDS];
        for (slot, ids) in sections.iter_mut().zip(&BAND_IDS) {
            if params.toggle(ids[0]) {
                *slot = Some(Section::new(
                    BandShape::from_index(params.choice(ids[1])),
                    sample_rate,
                    params.get(ids[2]),
                    params.get(ids[3]) * half,
                    params.get(ids[4]),
                ));
            }
        }
        for (out, &freq) in out_db.iter_mut().zip(freqs_hz) {
            let sum: f64 = sections
                .iter()
                .flatten()
                .map(|s| s.response_db(sample_rate, freq))
                .sum();
            #[allow(clippy::cast_possible_truncation, reason = "a curve value in dB")]
            {
                *out = (sum * passes) as f32;
            }
        }
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let sections = Self::sections(params, region.sample_rate);
        let zero_phase = params.toggle("linear");
        let chans = audio.len().max(1);
        for (ch, c) in audio.iter_mut().enumerate() {
            for s in &sections {
                if zero_phase {
                    s.run_zero_phase(c);
                } else {
                    s.run(c);
                }
            }
            job.report((ch + 1) as f64 / chans as f64)?;
        }
        Ok(())
    }
}

// -------------------------------------------------------------------------- EQ match

/// Mean magnitude per bin over every frame of every channel.
pub(crate) fn average_magnitude(
    audio: &[Vec<f32>],
    layout: &StftLayout,
    job: &Job<'_>,
) -> Result<Vec<f32>, super::SpectralError> {
    let mut sum = vec![0.0f64; layout.bins()];
    let mut frames = 0usize;
    super::noise::analyse_frames(audio, planar_len(audio), layout, job, |_, bins| {
        for (s, b) in sum.iter_mut().zip(bins) {
            *s += f64::from(b.norm());
        }
        frames += 1;
    })?;
    let k = frames.max(1) as f64;
    Ok(sum.iter().map(|&s| (s / k) as f32).collect())
}

/// Fractional-octave average: bin `i` becomes the mean of bins `i / k ..= i * k` with
/// `k = 2^(fraction / 2)`.
pub fn smooth_octave(v: &[f32], fraction: f64) -> Vec<f32> {
    let k = 2f64.powf(fraction / 2.0);
    let n = v.len();
    let mut cum = Vec::with_capacity(n + 1);
    cum.push(0.0f64);
    for &x in v {
        let last = cum[cum.len() - 1];
        cum.push(last + f64::from(x));
    }
    (0..n)
        .map(|i| {
            let a = ((i as f64 / k).floor() as usize).min(n - 1);
            let b = ((i as f64 * k).ceil() as usize).clamp(a, n - 1);
            ((cum[b + 1] - cum[a]) / (b + 1 - a) as f64) as f32
        })
        .collect()
}

/// A learned reference spectrum.
#[derive(Debug, Clone, PartialEq)]
pub struct Reference {
    /// Mean magnitude per bin.
    pub magnitude: Vec<f32>,
    /// Sample rate it was learned at.
    pub sample_rate: f64,
    /// Seconds it was learned from.
    pub seconds: f64,
}

/// EQ Match: gives the selection the tonal balance of a learned reference (one fixed
/// curve, smoothed by fractions of an octave, overall level kept).
#[derive(Debug, Default)]
pub struct EqMatchTool {
    reference: RwLock<Option<Arc<Reference>>>,
}

const EQ_MATCH_PARAMS: &[ParamSpec] = &[
    ParamSpec::range("amount", "Amount", ParamUnit::Percent, 0.0, 100.0, 80.0).with_step(1.0),
    ParamSpec::choice(
        "smoothing",
        "Smoothing",
        &["1 octave", "1/3 octave", "1/6 octave", "1/12 octave"],
        1,
    ),
    ParamSpec::range("maxGain", "Max gain", ParamUnit::Db, 1.0, 24.0, 12.0).with_step(0.5),
];

const SMOOTHING_OCTAVES: [f64; 4] = [1.0, 1.0 / 3.0, 1.0 / 6.0, 1.0 / 12.0];

impl EqMatchTool {
    /// The learned reference, if any.
    pub fn reference(&self) -> Option<Arc<Reference>> {
        self.reference.read().ok().and_then(|r| r.clone())
    }

    fn set_reference(&self, r: Option<Reference>) {
        if let Ok(mut slot) = self.reference.write() {
            *slot = r.map(Arc::new);
        }
    }
}

impl SpectralModule for EqMatchTool {
    fn id(&self) -> &'static str {
        "eq-match"
    }
    fn name(&self) -> &'static str {
        "EQ Match"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        EQ_MATCH_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.2
    }
    fn learn_label(&self) -> Option<&'static str> {
        Some("Learn Reference")
    }
    fn learn(
        &self,
        audio: &Planar,
        sample_rate: f64,
        _: &Params,
        job: &mut Job<'_>,
    ) -> Result<Learned, ModuleError> {
        let n = planar_len(audio);
        if n < (sample_rate * 0.2) as usize {
            return Err(ModuleError::Refused(
                "select at least 0.2 s of reference audio",
            ));
        }
        let layout = default_stft_for(sample_rate, 1);
        let magnitude = average_magnitude(audio, &layout, job)?;
        let seconds = n as f64 / sample_rate;
        self.set_reference(Some(Reference {
            magnitude,
            sample_rate,
            seconds,
        }));
        Ok(Learned {
            summary: "Reference spectrum learned.".to_owned(),
            suggested: Vec::new(),
        })
    }
    fn learned_summary(&self) -> Option<String> {
        self.reference()
            .map(|r| format!("Reference: {:.2} s", r.seconds))
    }
    fn forget(&self) {
        self.set_reference(None);
    }
    fn learned_state(&self) -> Option<Vec<u8>> {
        let r = self.reference()?;
        let mut out = Vec::with_capacity(20 + 4 * r.magnitude.len());
        out.extend_from_slice(&(r.magnitude.len() as u32).to_le_bytes());
        out.extend_from_slice(&r.sample_rate.to_le_bytes());
        out.extend_from_slice(&r.seconds.to_le_bytes());
        for m in &r.magnitude {
            out.extend_from_slice(&m.to_le_bytes());
        }
        Some(out)
    }
    fn restore_learned_state(&self, bytes: &[u8]) -> bool {
        let Some(head) = bytes.get(..20) else {
            return false;
        };
        let mut word = [0u8; 4];
        let mut wide = [0u8; 8];
        word.copy_from_slice(&head[..4]);
        let bins = u32::from_le_bytes(word) as usize;
        if bins == 0 || bytes.len() != 20 + 4 * bins {
            return false;
        }
        wide.copy_from_slice(&head[4..12]);
        let sample_rate = f64::from_le_bytes(wide);
        wide.copy_from_slice(&head[12..20]);
        let seconds = f64::from_le_bytes(wide);
        let magnitude: Vec<f32> = bytes[20..]
            .chunks_exact(4)
            .map(|c| {
                word.copy_from_slice(c);
                f32::from_le_bytes(word)
            })
            .collect();
        // Numbers of a damaged project would end up in the audio.
        if !(sample_rate.is_finite() && sample_rate > 0.0)
            || !(seconds.is_finite() && seconds >= 0.0)
            || !magnitude.iter().all(|m| m.is_finite() && *m >= 0.0)
        {
            return false;
        }
        self.set_reference(Some(Reference {
            magnitude,
            sample_rate,
            seconds,
        }));
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let Some(reference) = self.reference() else {
            return Err(ModuleError::Refused("learn a reference spectrum first"));
        };
        let sr = region.sample_rate;
        if (reference.sample_rate - sr).abs() > 1.0 {
            return Err(ModuleError::Refused(
                "the reference was learned at a different sample rate; learn it again",
            ));
        }
        let layout = default_stft_for(sr, 1);
        if reference.magnitude.len() != layout.bins() {
            return Err(ModuleError::Refused(
                "the reference was learned at a different resolution; learn it again",
            ));
        }
        let current = average_magnitude(audio, &layout, job)?;
        let octave = SMOOTHING_OCTAVES[params.choice("smoothing").min(3)];
        let r = smooth_octave(&reference.magnitude, octave);
        let c = smooth_octave(&current, octave);
        let sum_c: f64 = c.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
        let sum_r: f64 = r.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
        let norm = (sum_c / sum_r.max(1e-20)).sqrt() as f32;
        let amount = (params.get("amount") * 0.01) as f32;
        let max_gain = params.get("maxGain") as f32;
        let gains: Vec<f32> = r
            .iter()
            .zip(&c)
            .map(|(&r, &c)| {
                let d = gain_to_db(r * norm / (c + 1e-12), -160.0).clamp(-max_gain, max_gain);
                db_to_gain(d * amount)
            })
            .collect();
        let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
        let out = process_frames(&input, &layout, job, |_, _, bins| {
            for (b, g) in bins.iter_mut().zip(&gains) {
                *b *= *g;
            }
        })?;
        *audio = out;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::utility::tests::{SR, run, sine};
    use crate::spectral_edit::utility::{rms, sample_peak, true_peak};

    #[test]
    fn loudness_control_reaches_its_target_under_the_ceiling() {
        let mut r = XorShift32::new(3);
        let x: Vec<f32> = (0..(SR * 4.0) as usize)
            .map(|i| {
                0.05 * r.next_bipolar()
                    + 0.2 * (core::f64::consts::TAU * 220.0 * i as f64 / SR).sin() as f32
            })
            .collect();
        let mut a = vec![x.clone(), x];
        let tool = LoudnessTool::default();
        run(&tool, &mut a, &[]).unwrap();
        let (lufs, _) = loudness_of(&a, SR).unwrap();
        assert!((lufs + 14.0).abs() < 0.3, "{lufs}");
        assert!(
            true_peak(&a) <= db_to_gain(-1.0) * 1.02,
            "{}",
            true_peak(&a)
        );
        assert!(tool.result_summary().unwrap().starts_with("Result:"));
        let mut quiet = vec![vec![0.0; 48_000]];
        assert!(run(&tool, &mut quiet, &[]).is_err());
    }

    #[test]
    fn the_limiter_holds_the_ceiling_and_leaves_quiet_audio_alone() {
        let mut a = vec![sine(1000.0, 0.9, 0.5)];
        true_peak_limit(&mut a, SR, 0.5, 80.0);
        assert!(sample_peak(&a) <= 0.5 * 1.01, "{}", sample_peak(&a));
        let mut b = vec![sine(1000.0, 0.3, 0.5)];
        let orig = b.clone();
        true_peak_limit(&mut b, SR, 0.5, 80.0);
        assert_eq!(b, orig);
    }

    #[test]
    fn the_leveler_evens_out_a_level_step() {
        let mut x = sine(300.0, 0.05, 3.0);
        x.extend(sine(300.0, 0.4, 3.0));
        let mut a = vec![x];
        run(
            &LevelerTool,
            &mut a,
            &[("maxBoost", 24.0), ("maxCut", 24.0)],
        )
        .unwrap();
        let first = rms(&[a[0][24_000..96_000].to_vec()]);
        let second = rms(&[a[0][192_000..264_000].to_vec()]);
        let target = db_to_gain(-20.0);
        assert!((first / target - 1.0).abs() < 0.15, "{first}");
        assert!((second / target - 1.0).abs() < 0.15, "{second}");
        // Below the gate nothing is boosted.
        let mut q = vec![sine(300.0, 0.001, 2.0)];
        let orig = q.clone();
        run(&LevelerTool, &mut q, &[]).unwrap();
        assert_eq!(q, orig);
    }

    #[test]
    fn the_eq_sections_have_their_responses() {
        let bell = Section::new(BandShape::Bell, SR, 1000.0, 6.0, 1.0);
        assert!((bell.response_db(SR, 1000.0) - 6.0).abs() < 0.01);
        assert!(bell.response_db(SR, 50.0).abs() < 0.1);
        let cut = Section::new(BandShape::LowCut, SR, 100.0, 0.0, 0.71);
        assert!(cut.response_db(SR, 10_000.0).abs() < 0.01);
        assert!(cut.response_db(SR, 25.0) < -20.0);
        let shelf = Section::new(BandShape::HighShelf, SR, 2000.0, -9.0, 0.71);
        assert!((shelf.response_db(SR, 18_000.0) + 9.0).abs() < 0.2);
        let mut p = Params::defaults(EQ_PARAMS);
        p.set(EQ_PARAMS, "gain3", 6.0);
        assert!((EqTool::response_db(&p, SR, 1000.0) - 6.0).abs() < 0.01);
        assert!(p.set(EQ_PARAMS, "linear", 0.0));
        assert!((EqTool::response_db(&p, SR, 1000.0) - 6.0).abs() < 0.01);
    }

    #[test]
    fn the_eq_curve_through_the_module_matches_its_response_in_both_modes() {
        let freqs = [25.0, 100.0, 1000.0, 5000.0, 18_000.0];
        for linear in [1.0, 0.0] {
            let mut p = Params::defaults(EQ_PARAMS);
            p.set(EQ_PARAMS, "gain3", 6.0);
            p.set(EQ_PARAMS, "on1", 1.0);
            p.set(EQ_PARAMS, "linear", linear);
            let module: &dyn SpectralModule = &EqTool;
            let mut curve = [0.0f32; 5];
            assert!(module.response_curve_db(&p, SR, &freqs, &mut curve));
            for (&f, &db) in freqs.iter().zip(&curve) {
                let want = EqTool::response_db(&p, SR, f);
                assert!(
                    (f64::from(db) - want).abs() < 1e-3,
                    "{linear} {f}: {db} vs {want}"
                );
            }
            assert!(
                (curve[2] - 6.0).abs() < 0.01,
                "the band 3 boost shows: {curve:?}"
            );
            // A length mismatch is refused and leaves the buffer alone.
            let mut short = [7.0f32; 2];
            assert!(!module.response_curve_db(&p, SR, &freqs, &mut short));
            assert_eq!(short, [7.0; 2]);
        }
        // A tool whose change depends on the audio has no curve.
        let mut curve = [0.0f32; 5];
        assert!(!EqMatchTool::default().response_curve_db(
            &Params::defaults(EQ_MATCH_PARAMS),
            SR,
            &freqs,
            &mut curve
        ));
    }

    #[test]
    fn the_eq_boosts_a_tone_by_its_gain_in_both_modes() {
        for linear in [1.0, 0.0] {
            let mut a = vec![sine(1000.0, 0.1, 1.0)];
            run(&EqTool, &mut a, &[("gain3", 6.0), ("linear", linear)]).unwrap();
            let r = rms(&[a[0][9600..38_400].to_vec()]);
            let want = 0.1 * core::f32::consts::FRAC_1_SQRT_2 * db_to_gain(6.0);
            assert!((r / want - 1.0).abs() < 0.02, "{linear}: {r} vs {want}");
        }
    }

    #[test]
    fn eq_match_moves_the_balance_towards_the_reference() {
        let mut r = XorShift32::new(4);
        let white: Vec<f32> = (0..96_000).map(|_| 0.1 * r.next_bipolar()).collect();
        // Reference: the same noise through a low-pass (dark).
        let mut dark = white.clone();
        Section::new(BandShape::HighCut, SR, 1500.0, 0.0, 0.71).run(&mut dark);
        let tool = EqMatchTool::default();
        assert!(run(&tool, &mut vec![white.clone()], &[]).is_err());
        tool.learn(
            &vec![dark],
            SR,
            &Params::defaults(EQ_MATCH_PARAMS),
            &mut Job::new(),
        )
        .unwrap();
        assert!(
            tool.learned_summary()
                .unwrap()
                .starts_with("Reference: 2.00")
        );
        let mut a = vec![white.clone()];
        run(&tool, &mut a, &[("amount", 100.0), ("maxGain", 24.0)]).unwrap();
        let mut hi_before = white;
        let mut hi_after = a[0].clone();
        let hp = Section::new(BandShape::LowCut, SR, 6000.0, 0.0, 0.71);
        hp.run(&mut hi_before);
        hp.run(&mut hi_after);
        let drop = gain_to_db(rms(&[hi_after]), -160.0) - gain_to_db(rms(&[hi_before]), -160.0);
        assert!(drop < -10.0, "{drop}");
        // The learned state round-trips.
        let bytes = tool.learned_state().unwrap();
        let other = EqMatchTool::default();
        assert!(other.restore_learned_state(&bytes));
        assert_eq!(other.reference(), tool.reference());
        assert!(!other.restore_learned_state(&bytes[..10]));
    }

    #[test]
    fn octave_smoothing_keeps_a_flat_curve_flat() {
        let v = vec![2.0f32; 100];
        assert!(
            smooth_octave(&v, 1.0)
                .iter()
                .all(|&x| (x - 2.0).abs() < 1e-6)
        );
    }

    #[test]
    fn a_reference_with_broken_numbers_is_not_restored() {
        let state = |sample_rate: f64, seconds: f64, magnitude: Vec<f32>| {
            let tool = EqMatchTool::default();
            tool.set_reference(Some(Reference {
                magnitude,
                sample_rate,
                seconds,
            }));
            tool.learned_state().unwrap()
        };
        let good = state(SR, 2.0, vec![0.0, 1.0, 0.5]);
        let tool = EqMatchTool::default();
        assert!(tool.restore_learned_state(&good));
        let before = tool.reference();
        for bad in [
            state(f64::NAN, 2.0, vec![1.0; 3]),
            state(f64::INFINITY, 2.0, vec![1.0; 3]),
            state(0.0, 2.0, vec![1.0; 3]),
            state(-SR, 2.0, vec![1.0; 3]),
            state(SR, f64::NAN, vec![1.0; 3]),
            state(SR, -1.0, vec![1.0; 3]),
            state(SR, 2.0, vec![1.0, f32::NAN, 1.0]),
            state(SR, 2.0, vec![1.0, 1.0, f32::INFINITY]),
            state(SR, 2.0, vec![-0.1, 1.0, 1.0]),
        ] {
            assert!(!tool.restore_learned_state(&bad));
            assert_eq!(tool.reference(), before, "the reference stays");
        }
    }
}
