//! Round-trip latency measurement over a loopback.
//!
//! A short, quiet maximum-length sequence (MLS) burst is played on one output channel and the
//! input channel wired back to it (a cable from the interface's output to its input, or the
//! interface's internal loopback) is captured. Cross-correlating the capture with the played
//! burst gives the round trip in frames, sample-accurate, which is compared with the latency the
//! driver reports ([`StreamInfo::input_latency_frames`] + [`StreamInfo::output_latency_frames`]).
//!
//! Positions count in the callback's timeline: a frame written at output position `k` that
//! comes back at input position `j` took `j - k` frames, which is the driver's output plus input
//! latency when the reports are right.
//!
//! * [`Stimulus`]: faded MLS burst at a level clamped to [`MAX_LEVEL_DBFS`].
//! * [`LatencyProbe`]: the real-time callback; plays the bursts and captures into memory
//!   allocated up front ([`ProbeCapture`]). The capture lives in memory only, for the
//!   correlation, and is never written anywhere.
//! * [`correlate`]: FFT cross-correlation with a peak-to-noise check and sub-sample peak.
//! * [`run_probe`] opens a stream for one run; [`sweep`] repeats it over buffer sizes and
//!   [`lowest_stable`] picks the smallest one that ran without glitches and with a consistent
//!   latency.
//! * [`ProbeReport::excess_frames_under`] and [`matching_rule`] settle which WASAPI
//!   [`LatencyRule`] matches the hardware: whether `GetStreamLatency` already holds one period.

use core::fmt;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use crate::{
    AudioBackend, AudioCallback, AudioIo, AudioIoError, LatencyRule, StreamConfig, StreamInfo,
};

/// Highest stimulus level.
pub const MAX_LEVEL_DBFS: f64 = -30.0;
/// Default stimulus level.
pub const DEFAULT_LEVEL_DBFS: f64 = -40.0;
/// Fade-in and fade-out of each burst (at least 20 ms).
pub const FADE: Duration = Duration::from_millis(20);
/// Longest single run [`run_probe`] accepts (at most 5 s of sound per trial).
pub const MAX_RUN: Duration = Duration::from_secs(5);
/// Frames a report may claim beyond the measured round trip and still match: the rounding of
/// the stream latency to frames, once per direction.
pub const RULE_TOLERANCE_FRAMES: i64 = 2;
/// Buffer sizes swept by default.
pub const SWEEP_SIZES: [u32; 4] = [32, 64, 128, 256];
/// A burst whose correlation peak is less than this far above the correlation noise is
/// rejected (no loopback, wrong channel, too much noise).
pub const MIN_PEAK_TO_NOISE_DB: f64 = 20.0;

/// Feedback taps of maximal-length LFSRs, orders 3..=20 (tap `k` is the register stage `k`
/// counted from the input; stage `order` is the output).
const MLS_TAPS: [&[u32]; 18] = [
    &[3, 2],
    &[4, 3],
    &[5, 3],
    &[6, 5],
    &[7, 6],
    &[8, 6, 5, 4],
    &[9, 5],
    &[10, 7],
    &[11, 9],
    &[12, 11, 10, 4],
    &[13, 12, 11, 8],
    &[14, 13, 12, 2],
    &[15, 14],
    &[16, 15, 13, 4],
    &[17, 14],
    &[18, 11],
    &[19, 6, 2, 1],
    &[20, 17],
];

/// Maximum-length sequence of `order` (3..=20) as ±1.0, `2^order - 1` samples long.
pub fn mls(order: u32) -> Option<Vec<f32>> {
    let taps = MLS_TAPS.get(usize::try_from(order.checked_sub(3)?).ok()?)?;
    let len = (1usize << order) - 1;
    let mut state: u32 = 1;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        out.push(if state & 1 == 1 { 1.0 } else { -1.0 });
        let feedback = taps
            .iter()
            .fold(0, |acc, &tap| acc ^ ((state >> (order - tap)) & 1));
        state = (state >> 1) | (feedback << (order - 1));
    }
    Some(out)
}

/// Linear gain of `db` decibels.
pub fn db_to_gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// The burst played by [`LatencyProbe`]: an MLS scaled to the level, with raised-cosine fades.
#[derive(Debug, Clone)]
pub struct Stimulus {
    samples: Arc<[f32]>,
    level_dbfs: f64,
}

impl Stimulus {
    /// An MLS of `order` at `level_dbfs` (clamped to [`MAX_LEVEL_DBFS`]) with [`FADE`] fades at
    /// `sample_rate`. `None` for an unsupported order or a burst shorter than its two fades.
    pub fn new(order: u32, level_dbfs: f64, sample_rate: u32) -> Option<Self> {
        let level_dbfs = level_dbfs.min(MAX_LEVEL_DBFS);
        let gain = db_to_gain(level_dbfs);
        let mut samples = mls(order)?;
        let fade = usize::try_from(frames_of(FADE, sample_rate)).ok()?.max(1);
        if samples.len() <= 2 * fade {
            return None;
        }
        let len = samples.len();
        for (i, sample) in samples.iter_mut().enumerate() {
            let edge = i.min(len - 1 - i);
            let shape = if edge < fade {
                0.5 - 0.5 * (core::f64::consts::PI * edge as f64 / fade as f64).cos()
            } else {
                1.0
            };
            // Narrowing to the f32 sample format is intended.
            #[allow(clippy::cast_possible_truncation)]
            {
                *sample = (f64::from(*sample) * gain * shape) as f32;
            }
        }
        Some(Self {
            samples: samples.into(),
            level_dbfs,
        })
    }

    /// The samples as played.
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Length in frames.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// `true` for an empty burst (never produced by [`Stimulus::new`]).
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Level in dBFS (peak of the MLS before fading).
    pub fn level_dbfs(&self) -> f64 {
        self.level_dbfs
    }
}

/// Probe settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeOptions {
    /// MLS order (3..=20); 14 is 16383 frames, 0.34 s at 48 kHz.
    pub order: u32,
    /// Stimulus level, clamped to [`MAX_LEVEL_DBFS`].
    pub level_dbfs: f64,
    /// Bursts per run; their latencies must agree for a run to count as stable.
    pub bursts: u32,
    /// Silence before the first burst (device start-up settles).
    pub lead_in: Duration,
    /// Longest round trip searched for; also the silence after each burst.
    pub max_latency: Duration,
    /// Index into the stream's active output channels that plays the bursts.
    pub output_channel: usize,
    /// Index into the stream's active input channels that receives the loopback.
    pub input_channel: usize,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            order: 14,
            level_dbfs: DEFAULT_LEVEL_DBFS,
            bursts: 3,
            lead_in: Duration::from_millis(300),
            max_latency: Duration::from_millis(250),
            output_channel: 0,
            input_channel: 0,
        }
    }
}

fn frames_of(duration: Duration, sample_rate: u32) -> u64 {
    let frames = duration.as_nanos() * u128::from(sample_rate) / 1_000_000_000;
    u64::try_from(frames).unwrap_or(u64::MAX)
}

/// Where the bursts go in the run's timeline (frames from the first callback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbePlan {
    /// Sample rate the plan was made for.
    pub sample_rate: u32,
    /// Burst length in frames.
    pub burst_frames: u64,
    /// Silence before the first burst.
    pub lead_in: u64,
    /// Longest round trip searched for (silence after each burst).
    pub max_latency: u64,
    /// Number of bursts.
    pub bursts: u32,
}

impl ProbePlan {
    /// The plan for `options` and a burst of `burst_frames` at `sample_rate`.
    pub fn new(options: &ProbeOptions, burst_frames: usize, sample_rate: u32) -> Self {
        Self {
            sample_rate,
            burst_frames: burst_frames as u64,
            lead_in: frames_of(options.lead_in, sample_rate),
            max_latency: frames_of(options.max_latency, sample_rate).max(1),
            bursts: options.bursts.max(1),
        }
    }

    /// First frame of burst `index`.
    pub fn burst_start(&self, index: u32) -> u64 {
        self.lead_in + u64::from(index) * (self.burst_frames + self.max_latency)
    }

    /// Frames a run captures (until the last burst's longest echo has come back).
    pub fn total_frames(&self) -> u64 {
        self.burst_start(self.bursts)
    }

    /// Run time.
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.total_frames() as f64 / f64::from(self.sample_rate.max(1)))
    }
}

/// Most recorded timeline gaps per run (further ones are only counted).
const MAX_GAPS: usize = 64;

/// The capture shared between [`LatencyProbe`] and the measuring thread: lock-free, allocated
/// before the stream starts.
#[derive(Debug)]
pub struct ProbeCapture {
    samples: Box<[AtomicU32]>,
    written: AtomicU64,
    gaps: Box<[AtomicU64]>,
    gap_count: AtomicUsize,
    missing_input: AtomicU32,
}

impl ProbeCapture {
    fn new(frames: u64) -> Self {
        let len = usize::try_from(frames).unwrap_or(0);
        Self {
            samples: (0..len).map(|_| AtomicU32::new(0)).collect(),
            written: AtomicU64::new(0),
            gaps: (0..MAX_GAPS).map(|_| AtomicU64::new(0)).collect(),
            gap_count: AtomicUsize::new(0),
            missing_input: AtomicU32::new(0),
        }
    }

    /// Frames of the timeline reached so far.
    pub fn frames_written(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// `true` once the whole plan has been captured.
    pub fn is_complete(&self) -> bool {
        self.frames_written() >= self.samples.len() as u64
    }

    /// Timeline positions where frames were lost (xrun, device reset), at most 64.
    pub fn gaps(&self) -> Vec<u64> {
        let count = self.gap_count.load(Ordering::Acquire).min(MAX_GAPS);
        self.gaps[..count]
            .iter()
            .map(|g| g.load(Ordering::Relaxed))
            .collect()
    }

    /// Number of timeline gaps (all of them, not only the recorded ones).
    pub fn gap_count(&self) -> usize {
        self.gap_count.load(Ordering::Acquire)
    }

    /// `true` when the stream had no input channel at the probed index.
    pub fn input_missing(&self) -> bool {
        self.missing_input.load(Ordering::Relaxed) != 0
    }

    /// Copy of the captured samples.
    pub fn samples(&self) -> Vec<f32> {
        self.samples
            .iter()
            .map(|s| f32::from_bits(s.load(Ordering::Relaxed)))
            .collect()
    }

    fn note_gap(&self, position: u64) {
        let index = self.gap_count.fetch_add(1, Ordering::AcqRel);
        if let Some(slot) = self.gaps.get(index) {
            slot.store(position, Ordering::Relaxed);
        }
    }
}

/// Real-time callback that plays the bursts of a [`ProbePlan`] and captures one input channel.
/// It allocates nothing, takes no lock and makes no system call.
pub struct LatencyProbe {
    stimulus: Arc<[f32]>,
    plan: ProbePlan,
    capture: Arc<ProbeCapture>,
    output_channel: usize,
    input_channel: usize,
    origin: Option<u64>,
    next: u64,
}

impl fmt::Debug for LatencyProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LatencyProbe")
            .field("plan", &self.plan)
            .field("output_channel", &self.output_channel)
            .field("input_channel", &self.input_channel)
            .finish_non_exhaustive()
    }
}

impl LatencyProbe {
    /// A probe for `options` at `sample_rate`, and the capture it fills.
    pub fn new(
        options: &ProbeOptions,
        sample_rate: u32,
    ) -> Option<(Self, Arc<ProbeCapture>, Stimulus, ProbePlan)> {
        let stimulus = Stimulus::new(options.order, options.level_dbfs, sample_rate)?;
        let plan = ProbePlan::new(options, stimulus.len(), sample_rate);
        let capture = Arc::new(ProbeCapture::new(plan.total_frames()));
        let probe = Self {
            stimulus: Arc::clone(&stimulus.samples),
            plan: plan.clone(),
            capture: Arc::clone(&capture),
            output_channel: options.output_channel,
            input_channel: options.input_channel,
            origin: None,
            next: 0,
        };
        Some((probe, capture, stimulus, plan))
    }

    fn stimulus_at(&self, position: u64) -> f32 {
        if position < self.plan.lead_in {
            return 0.0;
        }
        let period = self.plan.burst_frames + self.plan.max_latency;
        let burst = (position - self.plan.lead_in) / period;
        if burst >= u64::from(self.plan.bursts) {
            return 0.0;
        }
        let offset = (position - self.plan.lead_in) % period;
        usize::try_from(offset)
            .ok()
            .and_then(|i| self.stimulus.get(i))
            .copied()
            .unwrap_or(0.0)
    }
}

impl AudioCallback for LatencyProbe {
    fn process(&mut self, io: &mut AudioIo<'_>) {
        let origin = *self.origin.get_or_insert(io.time.sample_position);
        let base = io.time.sample_position.saturating_sub(origin);
        if base != self.next {
            self.capture.note_gap(self.next);
        } else if io.time.discontinuity && base > 0 {
            self.capture.note_gap(base);
        }
        self.next = base + u64::from(io.frames);

        io.output.clear();
        if self.output_channel < io.output.num_channels() {
            let out = io.output.channel_mut(self.output_channel);
            for (i, sample) in out.iter_mut().enumerate() {
                *sample = self.stimulus_at(base + i as u64);
            }
        }
        if self.input_channel < io.input.num_channels() {
            let input = io.input.channel(self.input_channel);
            for (i, sample) in input.iter().enumerate() {
                let Ok(slot) = usize::try_from(base + i as u64) else {
                    break;
                };
                if let Some(cell) = self.capture.samples.get(slot) {
                    cell.store(sample.to_bits(), Ordering::Relaxed);
                }
            }
        } else {
            self.capture.missing_input.store(1, Ordering::Relaxed);
        }
        self.capture.written.store(self.next, Ordering::Release);
    }
}

/// The correlation peak of one burst.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Peak {
    /// Lag of the highest |correlation|, in frames.
    pub lag: usize,
    /// Parabolic sub-sample correction of `lag` (-0.5..=0.5).
    pub fraction: f64,
    /// Peak height over the RMS of the correlation away from the peak, in dB.
    pub peak_to_noise_db: f64,
    /// The peak is negative: the loopback inverts polarity.
    pub inverted: bool,
}

/// Cross-correlates `capture` with `reference` (FFT) for lags `0..=max_lag`:
/// `c[lag] = Σ capture[lag + i] · reference[i]`. `None` when either is empty.
pub fn correlate(reference: &[f32], capture: &[f32], max_lag: usize) -> Option<Peak> {
    if reference.is_empty() || capture.is_empty() {
        return None;
    }
    let n = (capture.len() + reference.len()).next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let forward = planner.plan_fft_forward(n);
    let inverse = planner.plan_fft_inverse(n);

    let mut a = forward.make_input_vec();
    for (dst, src) in a.iter_mut().zip(capture) {
        *dst = f64::from(*src);
    }
    let mut b = forward.make_input_vec();
    for (dst, src) in b.iter_mut().zip(reference) {
        *dst = f64::from(*src);
    }
    let mut spec_a = forward.make_output_vec();
    let mut spec_b = forward.make_output_vec();
    forward.process(&mut a, &mut spec_a).ok()?;
    forward.process(&mut b, &mut spec_b).ok()?;
    for (x, y) in spec_a.iter_mut().zip(&spec_b) {
        *x *= y.conj();
    }
    // The DC and Nyquist bins of a real signal's spectrum are real.
    let last = spec_a.len() - 1;
    spec_a[0] = Complex::new(spec_a[0].re, 0.0);
    spec_a[last] = Complex::new(spec_a[last].re, 0.0);
    let mut corr = inverse.make_output_vec();
    inverse.process(&mut spec_a, &mut corr).ok()?;

    let lags = &corr[..=max_lag.min(capture.len().saturating_sub(1))];
    let (lag, peak) = lags
        .iter()
        .enumerate()
        .max_by(|x, y| x.1.abs().total_cmp(&y.1.abs()))
        .map(|(i, v)| (i, *v))?;
    let magnitude = peak.abs();
    if magnitude == 0.0 {
        return None;
    }

    let fraction = if lag > 0 && lag + 1 < lags.len() {
        let (l, c, r) = (lags[lag - 1].abs(), magnitude, lags[lag + 1].abs());
        let denom = l - 2.0 * c + r;
        if denom.abs() > f64::EPSILON {
            (0.5 * (l - r) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    } else {
        0.0
    };

    // Noise: everything at least 8 frames away from the peak.
    let (mut sum, mut count) = (0.0, 0usize);
    for (i, v) in lags.iter().enumerate() {
        if i.abs_diff(lag) >= 8 {
            sum += v * v;
            count += 1;
        }
    }
    let noise = if count > 0 {
        (sum / count as f64).sqrt()
    } else {
        0.0
    };
    let peak_to_noise_db = if noise > 0.0 {
        20.0 * (magnitude / noise).log10()
    } else {
        f64::INFINITY
    };
    Some(Peak {
        lag,
        fraction,
        peak_to_noise_db,
        inverted: peak < 0.0,
    })
}

/// Result of one burst.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BurstResult {
    /// Burst index in the run.
    pub index: u32,
    /// The correlation peak, `None` when nothing came back.
    pub peak: Option<Peak>,
    /// Frames were lost while this burst or its echo was in flight.
    pub glitched: bool,
}

impl BurstResult {
    /// Round trip in whole frames, when the peak is clear and nothing glitched.
    pub fn latency_frames(&self) -> Option<u64> {
        self.peak
            .filter(|p| !self.glitched && p.peak_to_noise_db >= MIN_PEAK_TO_NOISE_DB)
            .map(|p| p.lag as u64)
    }
}

/// Measures every burst of `plan` in `samples` (the capture of a run). `gaps` are the timeline
/// positions where frames were lost.
pub fn analyse(
    stimulus: &[f32],
    plan: &ProbePlan,
    samples: &[f32],
    gaps: &[u64],
) -> Vec<BurstResult> {
    let max_lag = usize::try_from(plan.max_latency).unwrap_or(usize::MAX);
    (0..plan.bursts)
        .map(|index| {
            let start = plan.burst_start(index);
            let end = start + plan.burst_frames + plan.max_latency;
            let glitched = gaps.iter().any(|&g| g >= start && g < end);
            let window = usize::try_from(start)
                .ok()
                .zip(usize::try_from(end).ok())
                .and_then(|(s, e)| samples.get(s..e.min(samples.len())));
            let peak = window.and_then(|w| correlate(stimulus, w, max_lag));
            BurstResult {
                index,
                peak,
                glitched,
            }
        })
        .collect()
}

/// A failed probe run.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeError {
    /// Opening or running the stream failed.
    Io(AudioIoError),
    /// The options are unusable (order, run longer than [`MAX_RUN`], no sample rate).
    InvalidOptions(String),
    /// The stream has no input channel at [`ProbeOptions::input_channel`].
    NoInput,
    /// The device stopped delivering periods before the run was captured.
    Timeout {
        /// Frames captured before giving up.
        frames: u64,
    },
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::InvalidOptions(msg) => write!(f, "invalid latency probe options: {msg}"),
            Self::NoInput => f.write_str("the stream has no input channel to capture the loopback"),
            Self::Timeout { frames } => {
                write!(f, "the device stopped after {frames} frames of the probe")
            }
        }
    }
}

impl std::error::Error for ProbeError {}

impl From<AudioIoError> for ProbeError {
    fn from(err: AudioIoError) -> Self {
        Self::Io(err)
    }
}

/// Result of one run.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeReport {
    /// What the stream ran with, including the driver-reported latencies.
    pub info: StreamInfo,
    /// Per-burst results.
    pub bursts: Vec<BurstResult>,
    /// Xruns the backend counted during the run (`None`: the backend cannot tell).
    pub xruns: Option<u64>,
    /// Timeline gaps seen by the probe.
    pub gaps: usize,
}

impl ProbeReport {
    /// Driver-reported round trip: input plus output latency.
    pub fn reported_frames(&self) -> u64 {
        u64::from(self.info.input_latency_frames) + u64::from(self.info.output_latency_frames)
    }

    /// The measured round trip when every burst measured and they agree within one frame (the
    /// lowest of them); `None` otherwise.
    pub fn latency_frames(&self) -> Option<u64> {
        let values: Option<Vec<u64>> = self
            .bursts
            .iter()
            .map(BurstResult::latency_frames)
            .collect();
        let values = values?;
        let (min, max) = (values.iter().min()?, values.iter().max()?);
        (max - min <= 1).then_some(*min)
    }

    /// Measured minus reported round trip, in frames (positive: more latency than reported).
    pub fn excess_frames(&self) -> Option<i64> {
        let measured = i64::try_from(self.latency_frames()?).ok()?;
        Some(measured - i64::try_from(self.reported_frames()).ok()?)
    }

    /// Reported round trip had the stream used `rule`, recomputed from a report made with
    /// `applied`: each direction's stream latency is its reported latency minus `applied`'s
    /// period term, then `rule`'s term is added back.
    pub fn reported_frames_under(&self, applied: LatencyRule, rule: LatencyRule) -> u64 {
        let period = self.info.buffer_frames;
        [
            self.info.input_latency_frames,
            self.info.output_latency_frames,
        ]
        .into_iter()
        .filter(|&total| total > 0)
        .map(|total| {
            let stream = total.saturating_sub(applied.period_term(period));
            u64::from(rule.total(stream, period))
        })
        .sum()
    }

    /// Measured minus reported round trip had the stream used `rule` (see
    /// [`Self::reported_frames_under`]). Negative: the report claims more latency than the
    /// signal took, so recordings compensated with it land early.
    pub fn excess_frames_under(&self, applied: LatencyRule, rule: LatencyRule) -> Option<i64> {
        let measured = i64::try_from(self.latency_frames()?).ok()?;
        Some(measured - i64::try_from(self.reported_frames_under(applied, rule)).ok()?)
    }

    /// The rule whose report comes closest to the measurement without claiming more than was
    /// measured (beyond [`RULE_TOLERANCE_FRAMES`]); unreported converter delay keeps the excess
    /// of the right rule small and positive. `None` without a stable measurement or when every
    /// rule over-reports.
    pub fn matching_rule(&self, applied: LatencyRule) -> Option<LatencyRule> {
        if !self.is_stable() {
            return None;
        }
        LatencyRule::ALL
            .into_iter()
            .filter_map(|rule| Some((rule, self.excess_frames_under(applied, rule)?)))
            .filter(|&(_, excess)| excess >= -RULE_TOLERANCE_FRAMES)
            .min_by_key(|&(_, excess)| excess.abs())
            .map(|(rule, _)| rule)
    }

    /// Measured round trip in milliseconds.
    pub fn latency_ms(&self) -> Option<f64> {
        let frames = self.latency_frames()?;
        Some(frames as f64 * 1000.0 / f64::from(self.info.sample_rate.max(1)))
    }

    /// No xrun, no gap and a consistent latency.
    pub fn is_stable(&self) -> bool {
        self.xruns.unwrap_or(0) == 0 && self.gaps == 0 && self.latency_frames().is_some()
    }
}

/// Opens `config` on `backend`, runs one probe (at most [`MAX_RUN`]), closes the stream and
/// measures it. Blocks for the run time. `config.sample_rate` must be set.
pub fn run_probe(
    backend: &dyn AudioBackend,
    config: &StreamConfig,
    options: &ProbeOptions,
) -> Result<ProbeReport, ProbeError> {
    if config.sample_rate == 0 {
        return Err(ProbeError::InvalidOptions("sample rate 0".into()));
    }
    let (probe, capture, stimulus, plan) = LatencyProbe::new(options, config.sample_rate)
        .ok_or_else(|| ProbeError::InvalidOptions(format!("MLS order {}", options.order)))?;
    if plan.duration() > MAX_RUN {
        return Err(ProbeError::InvalidOptions(format!(
            "a run takes {:.2} s, more than {} s",
            plan.duration().as_secs_f64(),
            MAX_RUN.as_secs()
        )));
    }
    let mut stream = backend.open_stream(config, Box::new(probe), Box::new(|_| {}))?;
    let info = stream.info().clone();
    if info.sample_rate != config.sample_rate {
        return Err(ProbeError::InvalidOptions(format!(
            "the device runs at {} Hz, not {} Hz",
            info.sample_rate, config.sample_rate
        )));
    }
    if options.input_channel >= info.input_channels.len() {
        return Err(ProbeError::NoInput);
    }
    let xruns_before = stream.xrun_count();
    stream.start()?;
    // Generous: a backend late to start still finishes; a dead one stops advancing.
    let deadline = Instant::now() + plan.duration() + Duration::from_secs(3);
    while !capture.is_complete() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let xruns_after = stream.xrun_count();
    stream.stop()?;
    drop(stream);
    if !capture.is_complete() {
        return Err(ProbeError::Timeout {
            frames: capture.frames_written(),
        });
    }
    if capture.input_missing() {
        return Err(ProbeError::NoInput);
    }
    let gaps = capture.gaps();
    let bursts = analyse(stimulus.samples(), &plan, &capture.samples(), &gaps);
    Ok(ProbeReport {
        info,
        bursts,
        xruns: xruns_before
            .zip(xruns_after)
            .map(|(before, after)| after.saturating_sub(before)),
        gaps: capture.gap_count(),
    })
}

/// One buffer size of a [`sweep`].
#[derive(Debug, Clone, PartialEq)]
pub struct SweepEntry {
    /// Requested period size.
    pub requested: u32,
    /// The run.
    pub result: Result<ProbeReport, ProbeError>,
}

/// Runs [`run_probe`] for each of `sizes` (`config.buffer_frames` replaced), one stream at a
/// time.
pub fn sweep(
    backend: &dyn AudioBackend,
    config: &StreamConfig,
    sizes: &[u32],
    options: &ProbeOptions,
) -> Vec<SweepEntry> {
    sizes
        .iter()
        .map(|&requested| {
            let config = StreamConfig {
                buffer_frames: requested,
                ..config.clone()
            };
            SweepEntry {
                requested,
                result: run_probe(backend, &config, options),
            }
        })
        .collect()
}

/// The latency rule every stable run of a sweep agrees on ([`ProbeReport::matching_rule`]);
/// `None` when no run was stable or two runs disagree. Runs with different periods are what
/// tell the rules apart: the difference between them grows with the period.
pub fn matching_rule(entries: &[SweepEntry], applied: LatencyRule) -> Option<LatencyRule> {
    let mut verdict = None;
    for report in entries
        .iter()
        .filter_map(|e| e.result.as_ref().ok())
        .filter(|r| r.is_stable())
    {
        let rule = report.matching_rule(applied)?;
        if verdict.is_some_and(|v| v != rule) {
            return None;
        }
        verdict = Some(rule);
    }
    verdict
}

/// The stable run with the smallest period, if any.
pub fn lowest_stable(entries: &[SweepEntry]) -> Option<&ProbeReport> {
    entries
        .iter()
        .filter_map(|e| e.result.as_ref().ok())
        .filter(|r| r.is_stable())
        .min_by_key(|r| r.info.buffer_frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mls_is_maximal_length_and_balanced() {
        for order in 3..=20 {
            let seq = mls(order).unwrap();
            assert_eq!(seq.len(), (1 << order) - 1, "order {order}");
            let ones = seq.iter().filter(|&&s| s > 0.0).count();
            assert_eq!(ones, 1 << (order - 1), "order {order}");
        }
        assert!(mls(2).is_none());
        assert!(mls(21).is_none());
    }

    #[test]
    fn mls_circular_autocorrelation_is_flat() {
        let seq = mls(10).unwrap();
        let n = seq.len();
        for shift in [1, 2, 17, 500] {
            let c: f32 = (0..n).map(|i| seq[i] * seq[(i + shift) % n]).sum();
            assert!((c + 1.0).abs() < 1e-3, "shift {shift}: {c}");
        }
    }

    #[test]
    fn stimulus_is_quiet_and_faded() {
        let s = Stimulus::new(14, -10.0, 48_000).unwrap();
        assert!((s.level_dbfs() - MAX_LEVEL_DBFS).abs() < 1e-9);
        let peak = s.samples().iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(f64::from(peak) <= db_to_gain(MAX_LEVEL_DBFS) + 1e-6);
        assert!(s.samples()[0].abs() < 1e-6);
        assert!(s.samples()[s.len() - 1].abs() < 1e-6);
        // 20 ms fade does not fit in a 7-frame burst.
        assert!(Stimulus::new(3, -40.0, 48_000).is_none());
    }

    #[test]
    fn plan_lays_bursts_after_the_lead_in() {
        let options = ProbeOptions::default();
        let plan = ProbePlan::new(&options, 16_383, 48_000);
        assert_eq!(plan.lead_in, 14_400);
        assert_eq!(plan.max_latency, 12_000);
        assert_eq!(plan.burst_start(1), 14_400 + 16_383 + 12_000);
        assert_eq!(plan.total_frames(), plan.burst_start(3));
        assert!(plan.duration() < MAX_RUN);
    }

    fn delayed(stimulus: &[f32], delay: usize, len: usize, noise: f32) -> Vec<f32> {
        let mut out = vec![0.0; len];
        for (i, s) in stimulus.iter().enumerate() {
            if let Some(o) = out.get_mut(i + delay) {
                *o = *s;
            }
        }
        // Deterministic pseudo-noise.
        let mut x: u32 = 0x1234_5678;
        for o in &mut out {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *o += noise * ((x as f32 / u32::MAX as f32) - 0.5);
        }
        out
    }

    #[test]
    fn correlation_finds_the_delay_exactly() {
        let s = Stimulus::new(12, -40.0, 48_000).unwrap();
        for delay in [0, 1, 37, 480, 2_047] {
            let capture = delayed(s.samples(), delay, s.len() + 3_000, 0.0);
            let peak = correlate(s.samples(), &capture, 3_000).unwrap();
            assert_eq!(peak.lag, delay);
            assert!(!peak.inverted);
            assert!(peak.peak_to_noise_db > 30.0, "{peak:?}");
        }
    }

    #[test]
    fn correlation_survives_noise_and_inversion() {
        let s = Stimulus::new(14, -40.0, 48_000).unwrap();
        // Noise as loud as the stimulus.
        let mut capture = delayed(s.samples(), 1_234, s.len() + 4_000, 0.02);
        for v in &mut capture {
            *v = -*v;
        }
        let peak = correlate(s.samples(), &capture, 4_000).unwrap();
        assert_eq!(peak.lag, 1_234);
        assert!(peak.inverted);
        assert!(peak.peak_to_noise_db > MIN_PEAK_TO_NOISE_DB, "{peak:?}");
    }

    #[test]
    fn silence_is_rejected() {
        let s = Stimulus::new(12, -40.0, 48_000).unwrap();
        assert!(correlate(s.samples(), &vec![0.0; 8_000], 3_000).is_none());
        let noise = delayed(&[], 0, 8_000, 0.01);
        let peak = correlate(s.samples(), &noise, 3_000).unwrap();
        assert!(peak.peak_to_noise_db < MIN_PEAK_TO_NOISE_DB, "{peak:?}");
    }

    #[test]
    fn analyse_marks_glitched_bursts() {
        let options = ProbeOptions {
            order: 12,
            bursts: 2,
            ..ProbeOptions::default()
        };
        let s = Stimulus::new(options.order, options.level_dbfs, 48_000).unwrap();
        let plan = ProbePlan::new(&options, s.len(), 48_000);
        let mut capture = vec![0.0; usize::try_from(plan.total_frames()).unwrap()];
        for index in 0..plan.bursts {
            let start = usize::try_from(plan.burst_start(index)).unwrap() + 300;
            capture[start..start + s.len()].copy_from_slice(s.samples());
        }
        let gap = plan.burst_start(1) + 10;
        let results = analyse(s.samples(), &plan, &capture, &[gap]);
        assert_eq!(results[0].latency_frames(), Some(300));
        assert!(results[1].glitched);
        assert_eq!(results[1].latency_frames(), None);
    }
}
