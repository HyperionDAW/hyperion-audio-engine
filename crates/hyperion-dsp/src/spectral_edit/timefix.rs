//! Tools that change time or rate: Time & Pitch (an optional formant correction, then phase
//! vocoder stretch plus resampling), Resample (the whole file to a new rate) and Wow &
//! Flutter (finds the pitch drift the lasting partials have in common and resamples it away).

use super::document::{Planar, planar_len};
use super::module::{ModuleCategory, ModuleError, ParamSpec, ParamUnit, Params, SpectralModule};
use super::ops::{Region, default_stft_for};
use super::repair::smooth_bins;
use super::steady_wobble::{Moment, Timing, steady_wobble};
use super::stft::{EditWindow, StftLayout, process_frames};
use super::utility::mono_mix;
use super::{Job, SpectralError, smooth_step};
use crate::resample::{SincKernel, SincQuality, resample};
use crate::spectral::Complex32;
use crate::vocoder::{PhaseVocoder, resample_sinc};

// ---------------------------------------------------------------------- time & pitch

/// Time & Pitch settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimePitchOptions {
    /// Output length over input length.
    pub stretch: f64,
    /// Pitch shift, semitones (cents included).
    pub semitones: f64,
    /// Keep the spectral envelope where it was (voices keep their character).
    pub preserve_formants: bool,
    /// Keep attacks sharp: the vocoder restarts its phases at onsets
    /// ([`PhaseVocoder::with_transient_reset`]).
    pub preserve_transients: bool,
    /// FFT order of the vocoder.
    pub order: u32,
}

/// Share of a frame's energy its partials must hold before they may stand for the whole
/// envelope (none of it at the first value, all of it at the second); with that much there
/// is nothing but a few tones over faint noise.
const LINE_SHARE: (f64, f64) = (0.98, 0.995);
/// Bins on each side of a partial's peak that belong to it (Hann main lobe and a little).
const LINE_REACH: usize = 3;

/// Moves the spectral envelope of single frames.
///
/// The envelope of a dense spectrum (a voice, a chord, noise) is its magnitude smoothed over
/// the spacing of its partials. A spectrum of only a few partials has no such envelope: the
/// smoothed magnitude drops to nothing next to a lone tone, and moving that would silence
/// the tone. There the envelope runs straight from partial to partial, and the noise under
/// them follows an envelope of its own.
struct EnvelopeMover {
    ratio: f64,
    /// Bins that are still below Nyquist after the pitch shift; the rest does not count for
    /// the level.
    kept: usize,
    least_radius: usize,
    widest_radius: usize,
    median_radius: usize,
    mag: Vec<f32>,
    log: Vec<f32>,
    median: Vec<f32>,
    dense: Vec<f32>,
    noise: Vec<f32>,
    tonal: Vec<f32>,
    lines: Vec<usize>,
    sorted: Vec<f32>,
}

impl EnvelopeMover {
    fn new(layout: &StftLayout, sample_rate: f64, ratio: f64) -> Self {
        let bins = layout.bins();
        let radius = |hz: f64| (hz / layout.bin_hz(1, sample_rate)) as usize;
        Self {
            ratio,
            kept: ((bins as f64 / ratio) as usize + 1).min(bins),
            least_radius: radius(60.0).max(1),
            widest_radius: radius(300.0).max(2),
            median_radius: radius(200.0).max(2),
            mag: vec![0.0; bins],
            log: vec![0.0; bins],
            median: vec![0.0; bins],
            dense: vec![0.0; bins],
            noise: vec![0.0; bins],
            tonal: vec![0.0; bins],
            lines: Vec::new(),
            sorted: Vec::new(),
        }
    }

    /// Log gain that gives bin `k` the value `envelope` (log) has at `k * ratio`.
    fn step(envelope: &[f32], k: usize, ratio: f64) -> f32 {
        let last = envelope.len() - 1;
        let src = k as f64 * ratio;
        let i = (src as usize).min(last);
        let j = (i + 1).min(last);
        let f = (src - i as f64).clamp(0.0, 1.0) as f32;
        envelope[i] + (envelope[j] - envelope[i]) * f - envelope[k]
    }

    /// Finds the partials: local peaks six times over the median around them and at most
    /// 60 dB under the loudest bin.
    fn find_lines(&mut self, top: f32) {
        let (l, m) = (&self.log, &self.median);
        let least = (top * 1.0e-3).ln();
        let over = 6.0f32.ln();
        self.lines.clear();
        self.lines.extend((2..l.len() - 2).filter(|&k| {
            l[k] > m[k] + over
                && l[k] > least
                && l[k] >= l[k - 1]
                && l[k] > l[k + 1]
                && l[k] > l[k - 2]
                && l[k] > l[k + 2]
        }));
    }

    /// Smoothing radius: half the usual distance between the partials, twice applied, so the
    /// ripple of the partials cancels.
    fn radius(&self) -> usize {
        let mut gaps: Vec<usize> = self.lines.windows(2).map(|w| w[1] - w[0]).collect();
        if gaps.is_empty() {
            return self.least_radius;
        }
        gaps.sort_unstable();
        (gaps[gaps.len() / 2] / 2).clamp(self.least_radius, self.widest_radius)
    }

    /// How far the frame is a few partials and nothing else, `0..=1`.
    fn sparse(&self) -> f32 {
        let few = (1.0 - (self.lines.len() as f64 - 2.0) / 3.0).clamp(0.0, 1.0);
        if self.lines.is_empty() || few <= 0.0 {
            return 0.0;
        }
        let power = |v: &[f32]| v.iter().map(|m| f64::from(m * m)).sum::<f64>();
        let mut held = 0.0;
        let mut from = 0;
        for &p in &self.lines {
            let to = (p + LINE_REACH + 1).min(self.mag.len());
            held += power(&self.mag[p.saturating_sub(LINE_REACH).max(from)..to]);
            from = to;
        }
        let share = held / power(&self.mag).max(1.0e-30);
        (few * ((share - LINE_SHARE.0) / (LINE_SHARE.1 - LINE_SHARE.0)).clamp(0.0, 1.0)) as f32
    }

    /// Fills the envelope through the partials (straight in dB between them, level outside)
    /// and the one of the noise under them.
    fn sparse_envelopes(&mut self) {
        if let (Some(&first), Some(&last)) = (self.lines.first(), self.lines.last()) {
            self.tonal[..=first].fill(self.log[first]);
            self.tonal[last..].fill(self.log[last]);
        }
        for w in self.lines.windows(2) {
            let (a, b) = (self.log[w[0]], self.log[w[1]]);
            let length = (w[1] - w[0]) as f32;
            for k in w[0]..w[1] {
                self.tonal[k] = a + (b - a) * (k - w[0]) as f32 / length;
            }
        }
        let limit = 8.0f32.ln();
        for (k, n) in self.noise.iter_mut().enumerate() {
            *n = self.log[k].min(self.median[k] + limit).exp();
        }
        smooth_bins(&mut self.noise, 2 * self.least_radius);
        for n in &mut self.noise {
            *n = n.max(1.0e-12).ln();
        }
    }

    /// Moves the envelope of `bins` by the ratio; the frame keeps its energy.
    fn apply(&mut self, bins: &mut [Complex32]) {
        let mut top = 0.0f32;
        for (m, b) in self.mag.iter_mut().zip(bins.iter()) {
            *m = b.norm();
            top = top.max(*m);
        }
        if top < 1.0e-6 {
            return;
        }
        for (l, m) in self.log.iter_mut().zip(&self.mag) {
            *l = m.max(top * 1.0e-7).ln();
        }
        running_median(
            &self.log,
            self.median_radius,
            &mut self.sorted,
            &mut self.median,
        );
        self.find_lines(top);
        let radius = self.radius();
        self.dense.copy_from_slice(&self.mag);
        smooth_bins(&mut self.dense, radius);
        smooth_bins(&mut self.dense, radius);
        for d in &mut self.dense {
            *d = d.max(top * 1.0e-9).ln();
        }
        let sparse = self.sparse();
        if sparse > 0.0 {
            self.sparse_envelopes();
        }
        // The gains go into `mag`, which the envelopes no longer need.
        let (low, high) = (4.0f32.ln(), 6.0f32.ln());
        let last = bins.len() - 1;
        let (mut before, mut after) = (0.0f64, 0.0f64);
        for k in 0..bins.len() {
            let mut g = Self::step(&self.dense, k, self.ratio);
            if sparse > 0.0 {
                // A bin belongs to a partial when it or a neighbour stands out of the noise.
                let near = self.log[k.saturating_sub(2)..=(k + 2).min(last)]
                    .iter()
                    .fold(f32::MIN, |m, &v| m.max(v));
                let line = smooth_step((near - self.median[k] - low) / (high - low));
                let noise = Self::step(&self.noise, k, self.ratio);
                let tone = Self::step(&self.tonal, k, self.ratio);
                g += sparse * (noise + (tone - noise) * line - g);
            }
            // ±24 dB.
            let g = g.clamp(-2.763, 2.763).exp();
            if k < self.kept {
                let p = f64::from(self.mag[k]).powi(2);
                before += p;
                after += p * f64::from(g).powi(2);
            }
            self.mag[k] = g;
        }
        let level = (before / after.max(1.0e-30)).sqrt().clamp(0.1, 10.0) as f32;
        for (b, g) in bins.iter_mut().zip(&self.mag) {
            *b *= g * level;
        }
    }
}

/// Running median of `v` over `±radius` values (the end values repeat past the ends) into
/// `out`; `sorted` is scratch.
fn running_median(v: &[f32], radius: usize, sorted: &mut Vec<f32>, out: &mut [f32]) {
    let last = v.len().saturating_sub(1) as i64;
    let at = |i: i64| v[i.clamp(0, last) as usize];
    let r = radius as i64;
    sorted.clear();
    sorted.extend((-r..=r).map(at));
    sorted.sort_unstable_by(f32::total_cmp);
    for (i, o) in out.iter_mut().enumerate() {
        *o = sorted[radius];
        let (old, new) = (at(i as i64 - r), at(i as i64 + r + 1));
        let from = sorted.partition_point(|x| x.total_cmp(&old).is_lt());
        sorted.remove(from);
        let to = sorted.partition_point(|x| x.total_cmp(&new).is_lt());
        sorted.insert(to, new);
    }
}

/// Moves the spectral envelope of every frame of `audio` by `1 / ratio` (what sat at
/// `f * ratio` ends up at `f`): after a pitch shift by `ratio` the envelope is back where it
/// was. Corrections stay within ±24 dB and every frame keeps its energy (counted over the
/// part a shift by `ratio` leaves below Nyquist), so the level holds.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn shift_envelope(
    audio: &[Vec<f32>],
    sample_rate: f64,
    ratio: f64,
    job: &mut Job<'_>,
) -> Result<Planar, SpectralError> {
    let layout = default_stft_for(sample_rate, 1);
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let mut mover = EnvelopeMover::new(&layout, sample_rate, ratio);
    process_frames(&input, &layout, job, |_, _, bins| mover.apply(bins))
}

/// Synthesis hop of a vocoder of `size` points for a stretch by `factor`: a quarter of the
/// size, smaller for strong shortening, where the analysis hop (`hop / factor`) would pass
/// half the size and the frames would no longer overlap enough to read the frequencies.
fn vocoder_hop(size: usize, factor: f64) -> usize {
    let mut hop = size / 4;
    while hop as f64 / factor > size as f64 / 2.0 && hop > size / 128 {
        hop /= 2;
    }
    hop
}

/// Mean square of `x`.
fn mean_square(x: &[f32]) -> f64 {
    x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len().max(1) as f64
}

/// Stretches every channel of `audio` by `o.stretch` and shifts it by `o.semitones`: with
/// formants kept, the envelope is moved the other way first; then a phase vocoder stretch by
/// `stretch × pitch ratio`, then resampling by the pitch ratio. The level the vocoder takes
/// from noise and hits (its phases do not add up there) is given back, by one gain for all
/// channels. The result is exactly `round(len × stretch)` long.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn time_pitch(
    audio: &[Vec<f32>],
    sample_rate: f64,
    o: &TimePitchOptions,
    job: &mut Job<'_>,
) -> Result<Planar, SpectralError> {
    let n = planar_len(audio);
    let alpha = o.stretch;
    let beta = 2f64.powf(o.semitones / 12.0);
    let shifted = (beta - 1.0).abs() > 1e-6;
    if (alpha - 1.0).abs() < 1e-6 && !shifted {
        return Ok(audio.to_vec());
    }
    let moved;
    let (source, done) = if o.preserve_formants && shifted {
        moved = job.scoped(0.0, 0.3, |j| shift_envelope(audio, sample_rate, beta, j))?;
        (moved.as_slice(), 0.3)
    } else {
        (audio, 0.0)
    };
    let size = 1usize << o.order.clamp(9, 14);
    let mut vocoder = PhaseVocoder::new(size, vocoder_hop(size, alpha * beta), true)
        .map_err(SpectralError::Fft)?
        .with_transient_reset(o.preserve_transients);
    let want = (n as f64 * alpha).round() as usize;
    let chans = audio.len().max(1);
    let (mut before, mut after) = (0.0f64, 0.0f64);
    let mut out = Vec::with_capacity(audio.len());
    for (ch, c) in source.iter().enumerate() {
        job.check()?;
        let stretched = vocoder.stretch(c, alpha * beta);
        before += mean_square(c);
        after += mean_square(&stretched);
        let mut y = if shifted {
            resample_sinc(&stretched, beta)
        } else {
            stretched
        };
        y.resize(want, 0.0);
        out.push(y);
        job.report(done + (1.0 - done) * (ch + 1) as f64 / chans as f64)?;
    }
    if after > 0.0 {
        let level = (before / after).sqrt().clamp(0.5, 2.0) as f32;
        for v in out.iter_mut().flatten() {
            *v *= level;
        }
    }
    Ok(out)
}

/// Time & Pitch: changes length and pitch independently.
#[derive(Debug, Default)]
pub struct TimePitchTool;

const TIME_PITCH_PARAMS: &[ParamSpec] = &[
    ParamSpec::range("stretch", "Length", ParamUnit::Percent, 25.0, 400.0, 100.0).with_step(0.1),
    ParamSpec::range("semitones", "Pitch", ParamUnit::Semitones, -24.0, 24.0, 0.0).with_step(0.01),
    ParamSpec::range("cents", "Fine", ParamUnit::Cents, -100.0, 100.0, 0.0).with_step(1.0),
    ParamSpec::toggle("formants", "Preserve formants", true),
    ParamSpec::toggle("transients", "Preserve transients", true),
    ParamSpec::choice(
        "quality",
        "Quality",
        &["Percussive (2048)", "Balanced (4096)", "Smooth (8192)"],
        1,
    ),
];

impl TimePitchTool {
    /// Options of `params` at `sample_rate`.
    pub fn options(params: &Params, sample_rate: f64) -> TimePitchOptions {
        let base = default_stft_for(sample_rate, 0).order();
        TimePitchOptions {
            stretch: params.get("stretch") / 100.0,
            semitones: params.get("semitones") + params.get("cents") / 100.0,
            preserve_formants: params.toggle("formants"),
            preserve_transients: params.toggle("transients"),
            order: base + params.choice("quality").min(2) as u32,
        }
    }
}

impl SpectralModule for TimePitchTool {
    fn id(&self) -> &'static str {
        "time-pitch"
    }
    fn name(&self) -> &'static str {
        "Time & Pitch"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        TIME_PITCH_PARAMS
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = Self::options(params, region.sample_rate);
        *audio = time_pitch(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
}

// -------------------------------------------------------------------------- resample

/// Target rates of the Resample tool, in the order of its choice.
pub const RESAMPLE_RATES: [f64; 8] = [
    22_050.0, 32_000.0, 44_100.0, 48_000.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0,
];

/// Resample: converts the whole file to another sample rate (64-tap windowed sinc).
#[derive(Debug, Default)]
pub struct ResampleTool;

const RESAMPLE_PARAMS: &[ParamSpec] = &[ParamSpec::choice(
    "rate",
    "Target sample rate",
    &[
        "22.05 kHz",
        "32 kHz",
        "44.1 kHz",
        "48 kHz",
        "88.2 kHz",
        "96 kHz",
        "176.4 kHz",
        "192 kHz",
    ],
    3,
)];

impl ResampleTool {
    fn target(params: &Params) -> f64 {
        RESAMPLE_RATES[params.choice("rate").min(RESAMPLE_RATES.len() - 1)]
    }
}

impl SpectralModule for ResampleTool {
    fn id(&self) -> &'static str {
        "resample"
    }
    fn name(&self) -> &'static str {
        "Resample"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        RESAMPLE_PARAMS
    }
    fn whole_file_only(&self) -> bool {
        true
    }
    fn output_sample_rate(&self, params: &Params, sample_rate: f64) -> Option<f64> {
        let t = Self::target(params);
        ((t - sample_rate).abs() >= 0.5).then_some(t)
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let from = region.sample_rate;
        let to = Self::target(params);
        if (to - from).abs() < 0.5 {
            return Ok(());
        }
        let want = (planar_len(audio) as f64 * to / from).round() as usize;
        for c in audio.iter_mut() {
            job.check()?;
            let mut y = resample(c, from, to, SincQuality::HIGH);
            y.resize(want, 0.0);
            *c = y;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------- wow & flutter

/// What Wow & Flutter corrects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftKind {
    /// Slow drift (below about 4 Hz).
    Wow,
    /// Fast drift (about 4 to 20 Hz).
    Flutter,
    /// Both.
    Both,
}

/// Wow & Flutter settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WowFlutterOptions {
    /// What to correct.
    pub kind: DriftKind,
    /// Share of the measured drift removed, `0..=1`.
    pub strength: f64,
    /// Lowest frequency of the tracked partials (Hz).
    pub low_hz: f64,
    /// Highest frequency of the tracked partials (Hz).
    pub high_hz: f64,
}

/// Partials followed per frame at most, the loudest ones.
const MAX_PARTIALS: usize = 12;
/// Frames a partial must last to be used, and the frames after its start that are left out
/// (an attack bends the measured pitch).
const TRACK_FRAMES: (usize, usize) = (48, 8);
/// Highest drift frequency corrected (Hz), and where wow ends and flutter begins.
const DRIFT_HZ: (f64, f64) = (20.0, 4.0);
/// Times the drift is measured: a pass after the first measures what the ones before left.
const DRIFT_PASSES: usize = 3;

/// A spectral peak of one frame.
#[derive(Debug, Clone, Copy)]
struct Partial {
    frame: usize,
    /// Partials that follow each other from frame to frame share a track.
    track: usize,
    hz: f64,
    mag: f64,
}

impl Partial {
    fn cents(&self) -> f64 {
        1200.0 * self.hz.log2()
    }

    /// Say of the partial in the common drift: a high partial shows it more finely.
    fn weight(&self) -> f64 {
        self.mag.sqrt() * self.hz
    }
}

/// Speed drift of a recording against its median speed, in cents per frame.
struct Drift {
    cents: Vec<f64>,
    /// Whether it is a fault of the recording: the partials last, are there nearly all the
    /// time and move together. The notes of a clean recording do not.
    clear: bool,
}

/// The loudest peaks between bins `lo` and `hi` of every frame that lies fully inside the
/// sound (loudest first within a frame), their frequencies read from the phase advance over
/// one hop; and the magnitude of the loudest bin per frame.
fn find_partials(
    mono: &[Vec<f32>],
    layout: &StftLayout,
    sample_rate: f64,
    (lo, hi): (usize, usize),
    job: &Job<'_>,
) -> Result<(Vec<Partial>, Vec<f64>), SpectralError> {
    let n = planar_len(mono);
    let (size, hop) = (layout.size() as i64, layout.hop() as i64);
    let turn = core::f64::consts::TAU;
    let advance = turn * hop as f64 / size as f64;
    let bin_hz = layout.bin_hz(1, sample_rate);
    let mut before = vec![Complex32::new(0.0, 0.0); layout.bins()];
    let mut mags = vec![0.0f32; layout.bins()];
    let mut loudest = Vec::with_capacity(layout.num_frames(n));
    let mut found: Vec<Partial> = Vec::new();
    super::noise::analyse_frames(mono, n, layout, job, |_, bins| {
        let frame = loudest.len();
        let start = layout.frame_start(frame);
        let mut top = 0.0f32;
        // The frame before must be whole too, for the phase advance.
        if start >= hop && start + size <= n as i64 {
            for (m, b) in mags.iter_mut().zip(bins) {
                *m = b.norm();
            }
            top = mags[lo..=hi].iter().fold(0.0f32, |m, &v| m.max(v));
            let first = found.len();
            for k in lo..=hi {
                let m = mags[k];
                let peak = m > 0.01 * top
                    && m >= mags[k - 1]
                    && m > mags[k + 1]
                    && m > mags[k - 2]
                    && m > mags[k + 2];
                if !peak {
                    continue;
                }
                let off = f64::from((bins[k] * before[k].conj()).arg()) - advance * k as f64;
                let off = (off - turn * (off / turn).round()) / advance;
                if off.abs() <= 1.0 {
                    found.push(Partial {
                        frame,
                        track: 0,
                        hz: (k as f64 + off) * bin_hz,
                        mag: f64::from(m),
                    });
                }
            }
            found[first..].sort_unstable_by(|a, b| b.mag.total_cmp(&a.mag));
            found.truncate(first + MAX_PARTIALS);
        }
        before.copy_from_slice(bins);
        loudest.push(f64::from(top));
    })?;
    let floor = 1.0e-3 * loudest.iter().fold(0.0f64, |m, &v| m.max(v));
    found.retain(|p| p.mag > floor);
    Ok((found, loudest))
}

/// Joins each partial to the nearest one of the frame before (closest in pitch, less than
/// 6 dB apart; louder partials choose first) and returns the number of tracks.
fn link_partials(found: &mut [Partial], bin_hz: f64) -> usize {
    let mut tracks = 0;
    let mut before = 0..0;
    let mut from = 0;
    while from < found.len() {
        let frame = found[from].frame;
        let to = from
            + found[from..]
                .iter()
                .take_while(|p| p.frame == frame)
                .count();
        if before.end == 0 || found[before.end - 1].frame + 1 != frame {
            before = from..from;
        }
        let mut taken = [false; MAX_PARTIALS];
        for i in from..to {
            let p = found[i];
            let reach = (0.3 * bin_hz).max(0.01 * p.hz);
            let mut best: Option<(f64, usize)> = None;
            for (j, q) in found[before.clone()].iter().enumerate() {
                let (apart, level) = ((p.hz - q.hz).abs(), p.mag / q.mag);
                if !taken[j]
                    && apart < reach
                    && level > 0.5
                    && level < 2.0
                    && best.is_none_or(|(least, _)| apart < least)
                {
                    best = Some((apart, j));
                }
            }
            found[i].track = if let Some((_, j)) = best {
                taken[j] = true;
                found[before.start + j].track
            } else {
                tracks += 1;
                tracks - 1
            };
        }
        before = from..to;
        from = to;
    }
    tracks
}

/// Median of `(value, weight)` pairs (sorts them); 0 when there are none.
pub(super) fn weighted_median(v: &mut [(f64, f64)]) -> f64 {
    v.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let half = 0.5 * v.iter().map(|x| x.1).sum::<f64>();
    let mut sum = 0.0;
    for &(value, weight) in v.iter() {
        sum += weight;
        if sum >= half {
            return value;
        }
    }
    0.0
}

/// The movement the partials of `found` have in common, per frame, and the frames that have
/// partials. First the median step from frame to frame, summed up; then, with the pitch of
/// each track against that known, the weighted mean of the tracks.
fn common_drift(found: &[Partial], frames: usize, tracks: usize) -> (Vec<f64>, Vec<bool>) {
    let mut last: Vec<Option<(usize, f64)>> = vec![None; tracks];
    let mut drift = vec![0.0f64; frames];
    let mut steps: Vec<(f64, f64)> = Vec::new();
    let mut next = 0;
    for f in 0..frames {
        steps.clear();
        while let Some(p) = found.get(next).filter(|p| p.frame == f) {
            let cents = p.cents();
            if let Some((frame, was)) = last[p.track]
                && frame + 1 == f
            {
                steps.push((cents - was, p.weight()));
            }
            last[p.track] = Some((f, cents));
            next += 1;
        }
        drift[f] = weighted_median(&mut steps) + if f > 0 { drift[f - 1] } else { 0.0 };
    }
    let mut pitch = vec![(0.0f64, 0.0f64); tracks];
    for p in found {
        let (sum, weight) = &mut pitch[p.track];
        *sum += p.weight() * (p.cents() - drift[p.frame]);
        *weight += p.weight();
    }
    let mut mean = vec![(0.0f64, 0.0f64); frames];
    for p in found {
        let (sum, weight) = pitch[p.track];
        let (at, total) = &mut mean[p.frame];
        *at += p.weight() * (p.cents() - sum / weight.max(1.0e-30));
        *total += p.weight();
    }
    let covered: Vec<bool> = mean.iter().map(|m| m.1 > 0.0).collect();
    for (d, (sum, weight)) in drift.iter_mut().zip(mean) {
        *d = if weight > 0.0 { sum / weight } else { 0.0 };
    }
    let mut sorted: Vec<f64> = drift
        .iter()
        .zip(&covered)
        .filter_map(|(d, c)| c.then_some(*d))
        .collect();
    sorted.sort_unstable_by(f64::total_cmp);
    let middle = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    for (d, c) in drift.iter_mut().zip(&covered) {
        if *c {
            *d -= middle;
        }
    }
    (drift, covered)
}

/// Linear-phase low-pass (windowed sinc) at `hz` of a series sampled at `rate`, taken over the
/// `covered` values only; 0 where there are too few of them.
fn low_pass(v: &[f64], covered: &[bool], hz: f64, rate: f64) -> Vec<f64> {
    let pi = core::f64::consts::PI;
    let reach = (2.0 * rate / hz).round() as usize;
    let taps: Vec<f64> = (0..=reach)
        .map(|i| {
            let x = pi * 2.0 * hz / rate * i as f64;
            let sinc = if i == 0 { 1.0 } else { x.sin() / x };
            sinc * (0.5 + 0.5 * (pi * i as f64 / (reach + 1) as f64).cos())
        })
        .collect();
    let least = 0.2 * (2.0 * taps.iter().sum::<f64>() - taps[0]);
    (0..v.len())
        .map(|i| {
            let (mut sum, mut weight) = (0.0f64, 0.0f64);
            for j in i.saturating_sub(reach)..(i + reach + 1).min(v.len()) {
                if covered[j] {
                    let t = taps[i.abs_diff(j)];
                    sum += t * v[j];
                    weight += t;
                }
            }
            if weight > least { sum / weight } else { 0.0 }
        })
        .collect()
}

/// Fills the values that are not `covered` from their neighbours: straight between two
/// covered ones, level at the ends.
fn fill_gaps(v: &mut [f64], covered: &[bool]) {
    let mut last: Option<usize> = None;
    for i in 0..v.len() {
        if !covered[i] {
            continue;
        }
        let value = v[i];
        match last {
            None => v[..i].fill(value),
            Some(a) => {
                let from = v[a];
                for j in a + 1..i {
                    v[j] = from + (value - from) * (j - a) as f64 / (i - a) as f64;
                }
            }
        }
        last = Some(i);
    }
    if let Some(a) = last {
        let value = v[a];
        v[a..].fill(value);
    }
}

/// Share of the partials (by level) that move with `cents`: more than half of what each does
/// around its own mean is the common movement.
fn agreement(found: &[Partial], cents: &[f64], tracks: usize) -> f64 {
    // Per track: points, sums of its pitch and of the drift, then their variations.
    let mut sums = vec![(0.0f64, 0.0f64, 0.0f64); tracks];
    for p in found {
        let s = &mut sums[p.track];
        s.0 += 1.0;
        s.1 += p.cents();
        s.2 += cents[p.frame];
    }
    let mut moves = vec![(0.0f64, 0.0f64, 0.0f64); tracks];
    for p in found {
        let (count, pitch, drift) = sums[p.track];
        let own = p.cents() - pitch / count;
        let rest = own - (cents[p.frame] - drift / count);
        let m = &mut moves[p.track];
        m.0 += own * own;
        m.1 += rest * rest;
        m.2 += p.mag.sqrt();
    }
    let all: f64 = moves.iter().map(|m| m.2).sum();
    let with: f64 = moves.iter().filter(|m| m.1 < 0.5 * m.0).map(|m| m.2).sum();
    with / all.max(1.0e-30)
}

/// The partials of a sound that last.
struct Lasting {
    /// In order of time.
    found: Vec<Partial>,
    /// Frames each track lasts.
    lengths: Vec<usize>,
    /// Magnitude of the loudest bin per frame.
    loudest: Vec<f64>,
}

impl Lasting {
    /// Follows the partials of `mono` between bins `range.0` and `range.1`.
    fn of(
        mono: &[Vec<f32>],
        layout: &StftLayout,
        sample_rate: f64,
        range: (usize, usize),
        job: &Job<'_>,
    ) -> Result<Self, SpectralError> {
        let (mut found, loudest) = find_partials(mono, layout, sample_rate, range, job)?;
        let tracks = link_partials(&mut found, layout.bin_hz(1, sample_rate));
        let mut lengths = vec![0usize; tracks];
        found.retain(|p| {
            lengths[p.track] += 1;
            lengths[p.track] > TRACK_FRAMES.1
        });
        found.retain(|p| lengths[p.track] >= TRACK_FRAMES.0);
        Ok(Self {
            found,
            lengths,
            loudest,
        })
    }

    /// The steady wobble the partials share, in cents per frame.
    fn wobble(
        &self,
        layout: &StftLayout,
        sample_rate: f64,
        job: &Job<'_>,
    ) -> Result<Option<Vec<f64>>, SpectralError> {
        let timing = Timing {
            frame: layout.hop() as f64 / sample_rate,
            window: layout.size() as f64 / sample_rate,
        };
        // A frequency read from the phase advance belongs to the middle of the hop.
        let moments: Vec<Moment> = self
            .found
            .iter()
            .map(|p| Moment {
                time: (p.frame as f64 - 0.5) * timing.frame,
                track: p.track,
                cents: p.cents(),
                weight: p.weight(),
            })
            .collect();
        let (tracks, frames) = (self.lengths.len(), self.loudest.len());
        steady_wobble(&moments, tracks, frames, timing, job)
    }
}

/// Measures the speed drift that the partials follow together at `rate` frames per second;
/// `None` when nothing holds a pitch.
fn measure_drift(partials: &Lasting, rate: f64) -> Option<Drift> {
    let Lasting {
        found,
        lengths,
        loudest,
    } = partials;
    if found.is_empty() {
        return None;
    }
    let (frames, tracks) = (loudest.len(), lengths.len());
    let mut held: Vec<(f64, f64)> = found
        .iter()
        .map(|p| (lengths[p.track] as f64, p.weight()))
        .collect();
    let held = weighted_median(&mut held);
    let whole = loudest.iter().filter(|l| **l > 0.0).count() as f64;

    let (raw, covered) = common_drift(found, frames, tracks);
    let mut cents = low_pass(&raw, &covered, DRIFT_HZ.0, rate);
    if held < 0.8 * whole {
        // Notes come and go: a drift much slower than they last cannot be told from the
        // pitches of the notes, so it is left out.
        let slow = low_pass(&cents, &covered, (0.5 * rate / held).max(0.1), rate);
        for (c, s) in cents.iter_mut().zip(slow) {
            *c -= s;
        }
    }
    fill_gaps(&mut cents, &covered);

    let top = loudest.iter().fold(0.0f64, |m, &v| m.max(v));
    let sounding = |f: &usize| loudest[*f] > 0.02 * top;
    let active = (0..frames).filter(sounding).count();
    let followed = (0..frames).filter(sounding).filter(|&f| covered[f]).count();
    let mut sizes: Vec<f64> = (0..frames)
        .filter(|&f| covered[f])
        .map(|f| cents[f].abs())
        .collect();
    sizes.sort_unstable_by(f64::total_cmp);
    let spread = (sizes.iter().map(|c| c * c).sum::<f64>() / sizes.len().max(1) as f64).sqrt();
    let largest = sizes.get(sizes.len() * 99 / 100).copied().unwrap_or(0.0);
    let clear = followed as f64 >= 0.6 * active as f64
        && held >= 0.4 * rate
        && (1.0..=150.0).contains(&spread)
        && largest <= 150.0
        && agreement(found, &cents, tracks) >= 0.9;
    Some(Drift { cents, clear })
}

/// Makes the measured drift `cents` finer: `mono` is read back with it and what is left is
/// measured again, which gets the fast part right that one frame smears.
fn refine_drift(
    mono: &[f32],
    layout: &StftLayout,
    sample_rate: f64,
    range: (usize, usize),
    mut cents: Vec<f64>,
    job: &mut Job<'_>,
) -> Result<Vec<f64>, SpectralError> {
    let kernel = drift_kernel();
    let rate = sample_rate / layout.hop() as f64;
    for pass in 1..DRIFT_PASSES {
        job.report(0.15 * pass as f64)?;
        let speed: Vec<f64> = cents.iter().map(|&c| cents_to_speed(c)).collect();
        let positions = read_positions(&speed, layout, mono.len());
        let mut trial = Vec::with_capacity(positions.len());
        for part in positions.chunks(1 << 18) {
            job.check()?;
            trial.extend(part.iter().map(|&p| kernel.read(mono, p, 1.0)));
        }
        let partials = Lasting::of(&[trial], layout, sample_rate, range, job)?;
        let Some(rest) = measure_drift(&partials, rate) else {
            break;
        };
        for (f, c) in cents.iter_mut().enumerate() {
            let centre = layout.frame_start(f) as f64 + layout.size() as f64 / 2.0;
            let corrected = positions.partition_point(|&p| p < centre);
            *c += at_sample(&rest.cents, layout, corrected as f64);
        }
    }
    Ok(cents)
}

/// The per-frame series `v` at sample `pos`, straight between the frame centres and level
/// outside them.
fn at_sample(v: &[f64], layout: &StftLayout, pos: f64) -> f64 {
    let f = (pos + layout.pad() as f64 - layout.size() as f64 / 2.0) / layout.hop() as f64;
    let f = f.clamp(0.0, (v.len() - 1) as f64);
    let i = f as usize;
    let j = (i + 1).min(v.len() - 1);
    v[i] + (v[j] - v[i]) * (f - i as f64)
}

/// Where to read a sound of `n` samples so that `speed` (per frame) becomes 1.
fn read_positions(speed: &[f64], layout: &StftLayout, n: usize) -> Vec<f64> {
    let mut positions = Vec::with_capacity(n + n / 8);
    let mut pos = 0.0f64;
    while pos < (n - 1) as f64 {
        positions.push(pos);
        pos += 1.0 / at_sample(speed, layout, pos).max(1e-3);
    }
    positions
}

/// Interpolation of the drift correction.
fn drift_kernel() -> SincKernel {
    SincKernel::new(SincQuality {
        half_taps: 24,
        beta: 9.0,
        cutoff: 1.0,
        table_resolution: 256,
    })
}

/// Playback speed for a drift in cents.
fn cents_to_speed(cents: f64) -> f64 {
    2f64.powf(cents.clamp(-180.0, 180.0) / 1200.0)
}

/// Speed correction per STFT frame of `audio` (1: on speed) and the layout of the frames. All
/// lasting partials between `low_hz` and `high_hz` are followed from frame to frame. When they
/// hold through the sound, what they do together is the drift of the playback speed. In music
/// every note also moves in its own way; there it is the steady wobble that all notes share.
/// Every value is exactly 1 when there is no clear speed fault: no lasting partials (speech),
/// partials that share no movement or a drift under one or two cents.
///
/// A steady vibrato of an instrument that plays alone looks like flutter and goes too.
///
/// # Errors
/// [`ModuleError::Refused`] when there are fewer than 40 frames (0.17 s); cancellation.
pub fn track_speed(
    audio: &[Vec<f32>],
    sample_rate: f64,
    o: &WowFlutterOptions,
    job: &mut Job<'_>,
) -> Result<(Vec<f64>, StftLayout), ModuleError> {
    let base = default_stft_for(sample_rate, 0);
    let layout = StftLayout::for_resolution(base.order(), 8, EditWindow::Hann);
    let n = planar_len(audio);
    let frames = layout.num_frames(n);
    if frames < 40 {
        return Err(ModuleError::Refused(
            "select at least a few seconds for Wow & Flutter",
        ));
    }
    let size = layout.size() as f64;
    let lo = ((o.low_hz * size / sample_rate) as usize).max(2);
    let hi = ((o.high_hz * size / sample_rate) as usize).min(layout.bins() - 3);
    let steady = vec![1.0; frames];
    if hi <= lo {
        return Ok((steady, layout));
    }
    let mono = [mono_mix(audio)];
    let rate = sample_rate / layout.hop() as f64;
    let partials = Lasting::of(&mono, &layout, sample_rate, (lo, hi), job)?;
    let mut cents = if let Some(d) = measure_drift(&partials, rate).filter(|d| d.clear) {
        refine_drift(&mono[0], &layout, sample_rate, (lo, hi), d.cents, job)?
    } else if let Some(cents) = partials.wobble(&layout, sample_rate, job)? {
        cents
    } else {
        return Ok((steady, layout));
    };
    job.report(0.45)?;
    let mean = cents.iter().sum::<f64>() / frames as f64;
    for c in &mut cents {
        *c -= mean;
    }
    if o.kind != DriftKind::Both {
        let slow = low_pass(&cents, &vec![true; frames], DRIFT_HZ.1, rate);
        for (c, s) in cents.iter_mut().zip(slow) {
            *c = if o.kind == DriftKind::Wow { s } else { *c - s };
        }
    }
    let speed = cents
        .iter()
        .map(|&c| 1.0 + (cents_to_speed(c) - 1.0) * o.strength)
        .collect();
    Ok((speed, layout))
}

/// Removes the speed drift of `audio`: reads it back at the inverse of the tracked speed
/// (windowed-sinc interpolation), so the length changes slightly. A sound without a clear
/// speed fault comes back as it is.
///
/// # Errors
/// As [`track_speed`].
pub fn correct_drift(
    audio: &[Vec<f32>],
    sample_rate: f64,
    o: &WowFlutterOptions,
    job: &mut Job<'_>,
) -> Result<Planar, ModuleError> {
    let (speed, layout) = track_speed(audio, sample_rate, o, job)?;
    if speed.iter().all(|&s| s == 1.0) {
        job.report(1.0)?;
        return Ok(audio.to_vec());
    }
    let positions = read_positions(&speed, &layout, planar_len(audio));
    job.report(0.5)?;
    let kernel = drift_kernel();
    let chans = audio.len().max(1);
    let mut out = Vec::with_capacity(audio.len());
    for (ch, c) in audio.iter().enumerate() {
        out.push(positions.iter().map(|&p| kernel.read(c, p, 1.0)).collect());
        job.report(0.5 + 0.5 * (ch + 1) as f64 / chans as f64)?;
    }
    Ok(out)
}

/// Wow & Flutter: removes slow and fast speed drift (tape, vinyl) by following the partials
/// that hold their pitch, or the wobble that all notes of a piece share. A sound without a
/// clear speed fault is left alone.
#[derive(Debug, Default)]
pub struct WowFlutterTool;

const WOW_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice(
        "type",
        "Correct",
        &["Wow (slow)", "Flutter (fast)", "Both"],
        2,
    ),
    ParamSpec::range(
        "strength",
        "Strength",
        ParamUnit::Percent,
        0.0,
        100.0,
        100.0,
    )
    .with_step(1.0),
    ParamSpec::range("lo", "Track from", ParamUnit::Hz, 50.0, 2000.0, 100.0).with_step(1.0),
    ParamSpec::range("hi", "Track to", ParamUnit::Hz, 200.0, 8000.0, 4000.0).with_step(1.0),
];

impl SpectralModule for WowFlutterTool {
    fn id(&self) -> &'static str {
        "wow-flutter"
    }
    fn name(&self) -> &'static str {
        "Wow & Flutter"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        WOW_PARAMS
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let o = WowFlutterOptions {
            kind: match params.choice("type") {
                0 => DriftKind::Wow,
                1 => DriftKind::Flutter,
                _ => DriftKind::Both,
            },
            strength: params.get("strength") / 100.0,
            low_hz: params.get("lo"),
            high_hz: params.get("hi"),
        };
        *audio = correct_drift(audio, region.sample_rate, &o, job)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::spectral_edit::utility::tests::{SR, run, sine};

    /// Frequency of the strongest bin of `x` (Hann, one long FFT, parabolic refinement).
    fn pitch_of(x: &[f32]) -> f64 {
        let n = 1 << 15;
        let start = (x.len() - n) / 2;
        let mut fft = crate::spectral::RealFft::new(n).unwrap();
        let mut w = vec![0.0f32; n];
        crate::spectral::periodic_hann(&mut w);
        let frame: Vec<f32> = x[start..start + n]
            .iter()
            .zip(&w)
            .map(|(a, b)| a * b)
            .collect();
        let mut spec = vec![crate::spectral::Complex32::new(0.0, 0.0); n / 2 + 1];
        fft.forward(&frame, &mut spec);
        let mags: Vec<f64> = spec
            .iter()
            .map(|c| f64::from(c.norm()).max(1e-12).ln())
            .collect();
        let k = (1..mags.len() - 1)
            .max_by(|&a, &b| mags[a].total_cmp(&mags[b]))
            .unwrap();
        let d = 0.5 * (mags[k - 1] - mags[k + 1]) / (mags[k - 1] - 2.0 * mags[k] + mags[k + 1]);
        (k as f64 + d) * SR / n as f64
    }

    #[test]
    fn time_and_pitch_change_independently() {
        let mut a = vec![sine(440.0, 0.3, 2.0)];
        run(&TimePitchTool, &mut a, &[("stretch", 150.0)]).unwrap();
        assert_eq!(a[0].len(), 144_000);
        assert!((pitch_of(&a[0]) - 440.0).abs() < 2.0, "{}", pitch_of(&a[0]));
        let mut b = vec![sine(440.0, 0.3, 2.0)];
        run(
            &TimePitchTool,
            &mut b,
            &[("semitones", 12.0), ("formants", 0.0)],
        )
        .unwrap();
        assert_eq!(b[0].len(), 96_000);
        assert!((pitch_of(&b[0]) - 880.0).abs() < 4.0, "{}", pitch_of(&b[0]));
        let mut c = vec![sine(440.0, 0.3, 1.0)];
        let orig = c.clone();
        run(&TimePitchTool, &mut c, &[]).unwrap();
        assert_eq!(c, orig);
    }

    /// Root mean square of the middle half of `x`.
    fn middle_rms(x: &[f32]) -> f64 {
        mean_square(&x[x.len() / 4..3 * x.len() / 4]).sqrt()
    }

    /// The level holds for every mix of length and pitch, with and without the formant
    /// correction, on one tone and on a chord over faint noise (one tone used to come out 24 dB
    /// too quiet at +7 semitones and 2 dB too loud at -12).
    #[test]
    fn time_and_pitch_keep_the_level() {
        let tone = sine(440.0, 0.3, 2.0);
        let mut chord: Vec<f32> = vec![0.0; tone.len()];
        for (hz, amp) in [
            (220.0, 0.1),
            (330.0, 0.1),
            (440.0, 0.15),
            (660.0, 0.05),
            (880.0, 0.05),
        ] {
            for (c, s) in chord.iter_mut().zip(sine(hz, amp, 2.0)) {
                *c += s;
            }
        }
        let mut noise = crate::random::XorShift32::new(9);
        for c in &mut chord {
            *c += 0.002 * noise.next_bipolar();
        }
        for (stretch, semitones) in [
            (100.0, 7.0),
            (100.0, -12.0),
            (50.0, -24.0),
            (25.0, -5.0),
            (200.0, 12.0),
        ] {
            for formants in [0.0, 1.0] {
                for (name, x) in [("tone", &tone), ("chord", &chord)] {
                    let mut a = vec![x.clone()];
                    run(
                        &TimePitchTool,
                        &mut a,
                        &[
                            ("stretch", stretch),
                            ("semitones", semitones),
                            ("formants", formants),
                        ],
                    )
                    .unwrap();
                    let db = 20.0 * (middle_rms(&a[0]) / middle_rms(x)).log10();
                    assert!(
                        db.abs() < 0.6,
                        "{name}, {stretch} %, {semitones} st, formants {formants}: {db:.2} dB"
                    );
                }
            }
        }
    }

    /// "Preserve formants" keeps the resonance of a voice-like sound where it was; without it
    /// the resonance moves with the pitch.
    #[test]
    fn preserve_formants_keeps_the_resonance() {
        let n = (SR * 2.0) as usize;
        let x: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                let mut y = 0.0f64;
                for h in 1..40 {
                    let h = f64::from(h);
                    let r = 150.0 * h / 700.0;
                    let gain = ((1.0 - r * r).powi(2) + (0.15 * r).powi(2)).sqrt();
                    y += (core::f64::consts::TAU * 150.0 * h * t + h * h).sin() / gain;
                }
                (0.02 * y) as f32
            })
            .collect();
        // Level around the 700 Hz resonance over the level around 2 kHz.
        let balance = |y: &[f32]| {
            let layout = default_stft_for(SR, 1);
            let mut near = 0.0f64;
            let mut above = 0.0f64;
            crate::spectral_edit::noise::analyse_frames(
                &[y.to_vec()],
                y.len(),
                &layout,
                &Job::new(),
                |_, bins| {
                    for (k, b) in bins.iter().enumerate() {
                        let hz = layout.bin_hz(k, SR);
                        let p = f64::from(b.norm()).powi(2);
                        if (450.0..950.0).contains(&hz) {
                            near += p;
                        } else if (1400.0..2600.0).contains(&hz) {
                            above += p;
                        }
                    }
                },
            )
            .unwrap();
            10.0 * f64::log10(near / above)
        };
        let shifted = |formants: f64| {
            let mut a = vec![x.clone()];
            run(
                &TimePitchTool,
                &mut a,
                &[("semitones", 7.0), ("formants", formants)],
            )
            .unwrap();
            balance(&a[0])
        };
        let (before, kept, plain) = (balance(&x), shifted(1.0), shifted(0.0));
        assert!((kept - before).abs() < 3.0, "{before:.1} -> {kept:.1} dB");
        assert!((plain - before).abs() > 7.0, "{before:.1} -> {plain:.1} dB");
    }

    /// "Preserve transients" is heard: a hit stretched to twice the length keeps its attack
    /// (less smear before the onset) with the toggle on; the toggle used to do nothing.
    #[test]
    fn preserve_transients_keeps_attacks_sharp() {
        let n = (SR * 1.5) as usize;
        let mut seed = 0x1234_5678_u32;
        let mut x = vec![0.0f32; n];
        for (i, v) in x.iter_mut().enumerate() {
            let t = i as f64 / SR;
            *v = 0.1 * (core::f64::consts::TAU * 220.0 * t).sin() as f32;
            if t >= 0.5 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let hit = (-(t - 0.5) * 60.0).exp() as f32;
                *v += 0.7 * hit * ((seed as f32 / u32::MAX as f32) * 2.0 - 1.0);
            }
        }
        let render = |on: f64| {
            let mut a = vec![x.clone()];
            run(
                &TimePitchTool,
                &mut a,
                &[("stretch", 200.0), ("transients", on), ("quality", 2.0)],
            )
            .unwrap();
            a.remove(0)
        };
        let (off, on) = (render(0.0), render(1.0));
        assert_eq!(on.len(), off.len());
        // The onset lands at 1.0 s. Smear = level in the 40 ms before it against the hit.
        let at = |t: f64| (t * SR) as usize;
        let level = |y: &[f32], a: f64, b: f64| {
            let s = &y[at(a)..at(b)];
            (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt()
        };
        let smear = |y: &[f32]| level(y, 0.96, 0.995) / level(y, 1.0, 1.03);
        assert!(
            smear(&on) < 0.8 * smear(&off),
            "smear on {:.3} off {:.3}",
            smear(&on),
            smear(&off)
        );
    }

    #[test]
    fn resample_converts_the_whole_file() {
        let tool = ResampleTool;
        let mut p = Params::defaults(tool.params());
        assert_eq!(tool.output_sample_rate(&p, 48_000.0), None);
        assert!(tool.whole_file_only());
        p.set(tool.params(), "rate", 2.0);
        assert_eq!(tool.output_sample_rate(&p, 48_000.0), Some(44_100.0));
        let mut a = vec![sine(1000.0, 0.5, 1.0)];
        run(&tool, &mut a, &[("rate", 2.0)]).unwrap();
        assert_eq!(a[0].len(), 44_100);
        // The tone is still at 1 kHz, read at the new rate.
        let peak = a[0][10_000..30_000]
            .iter()
            .fold(0.0f32, |m, v| m.max(v.abs()));
        assert!((peak - 0.5).abs() < 0.01);
    }

    #[test]
    fn wow_flutter_steadies_a_wobbling_tone() {
        // 1 kHz with ±1 % pitch wobble at 1.5 Hz.
        let n = (SR * 6.0) as usize;
        let mut phase = 0.0f64;
        let x: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                let f = 1000.0 * (1.0 + 0.01 * (core::f64::consts::TAU * 1.5 * t).sin());
                phase += f / SR;
                (0.4 * (core::f64::consts::TAU * phase).sin()) as f32
            })
            .collect();
        let spread = |y: &[f32]| {
            // Spread of the zero-crossing rate over 50 ms windows, middle of the file.
            let w = (SR * 0.05) as usize;
            let rates: Vec<f64> = (y.len() / 6 / w..5 * y.len() / 6 / w)
                .map(|k| {
                    let s = &y[k * w..(k + 1) * w];
                    s.windows(2)
                        .filter(|p| (p[0] < 0.0) != (p[1] < 0.0))
                        .count() as f64
                })
                .collect();
            let mean = rates.iter().sum::<f64>() / rates.len() as f64;
            (rates.iter().map(|r| (r - mean) * (r - mean)).sum::<f64>() / rates.len() as f64).sqrt()
        };
        let before = spread(&x);
        let mut a = vec![x];
        run(&WowFlutterTool, &mut a, &[]).unwrap();
        let after = spread(&a[0]);
        assert!(after < 0.5 * before, "{before} -> {after}");
        let mut short = vec![sine(1000.0, 0.4, 0.1)];
        assert!(run(&WowFlutterTool, &mut short, &[]).is_err());
    }

    /// A chord of 440, 660 and 1000 Hz whose speed wobbles by `wow` cents at 0.7 Hz and by
    /// `flutter` cents at 8 Hz.
    fn wobbling_chord(wow: f64, flutter: f64) -> Vec<f32> {
        let turn = core::f64::consts::TAU;
        let mut played = 0.0f64;
        (0..(SR * 6.0) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                let cents = wow * (turn * 0.7 * t).sin() + flutter * (turn * 8.0 * t).sin();
                played += 2f64.powf(cents / 1200.0) / SR;
                [(440.0, 0.2), (660.0, 0.15), (1000.0, 0.1)]
                    .iter()
                    .map(|(hz, amp)| amp * (turn * hz * played).sin())
                    .sum::<f64>() as f32
            })
            .collect()
    }

    /// Standard deviation in cents of the 440 Hz partial of `x`: its phase over Hann windows
    /// of 50 ms, every 10 ms.
    fn cents_spread(x: &[f32]) -> f64 {
        let turn = core::f64::consts::TAU;
        let (size, hop) = (2400, 480);
        let mut before: Option<f64> = None;
        let mut cents = Vec::new();
        for start in (24_000..x.len() - 24_000 - size).step_by(hop) {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for i in 0..size {
                let w = 0.5 - 0.5 * (turn * i as f64 / size as f64).cos();
                let v = w * f64::from(x[start + i]);
                let angle = turn * 440.0 * (start + i) as f64 / SR;
                re += v * angle.cos();
                im -= v * angle.sin();
            }
            let phase = im.atan2(re);
            if let Some(b) = before {
                let step = phase - b;
                let step = step - turn * (step / turn).round();
                let hz = step / turn * SR / hop as f64;
                cents.push(1200.0 * (1.0 + hz / 440.0).log2());
            }
            before = Some(phase);
        }
        let mean = cents.iter().sum::<f64>() / cents.len() as f64;
        (cents.iter().map(|c| (c - mean).powi(2)).sum::<f64>() / cents.len() as f64).sqrt()
    }

    /// Fast flutter goes as well as slow wow (it used to keep more than half of a 10 cent
    /// flutter), and each kind leaves the other alone.
    #[test]
    fn wow_flutter_removes_fast_flutter() {
        for (wow, flutter) in [(0.0, 10.0), (20.0, 10.0)] {
            let x = wobbling_chord(wow, flutter);
            let before = cents_spread(&x);
            let mut a = vec![x];
            run(&WowFlutterTool, &mut a, &[]).unwrap();
            let after = cents_spread(&a[0]);
            assert!(
                before > 6.0 && after < 0.5,
                "{before:.2} -> {after:.2} cents"
            );
        }
        // The flutter alone measures 6.3 cents, the wow 14.
        let mut wow_only = vec![wobbling_chord(20.0, 10.0)];
        run(&WowFlutterTool, &mut wow_only, &[("type", 0.0)]).unwrap();
        let left = cents_spread(&wow_only[0]);
        assert!((5.0..7.5).contains(&left), "{left:.2} cents");
        let mut flutter_only = vec![wobbling_chord(20.0, 10.0)];
        run(&WowFlutterTool, &mut flutter_only, &[("type", 1.0)]).unwrap();
        let left = cents_spread(&flutter_only[0]);
        assert!((12.5..15.5).contains(&left), "{left:.2} cents");
    }

    /// Six seconds of three voices that play short notes, each with a bend and a vibrato of its
    /// own, from a machine whose speed swings by `size` cents at `rate` Hz.
    fn played_notes(size: f64, rate: f64) -> Vec<f32> {
        let turn = core::f64::consts::TAU;
        let mut played = 0.0f64;
        (0..(SR * 6.0) as usize)
            .map(|i| {
                let note = (played / 0.5) as usize;
                let age = played - 0.5 * note as f64;
                let mut y = 0.0f64;
                for (v, hz) in [220.0, 277.2, 329.6].into_iter().enumerate() {
                    let step = [0.0, 5.0, 7.0, 2.0, 9.0, 4.0][(note + 2 * v) % 6];
                    let bend = 4.0 * ((note * 5 + v * 3) % 7) as f64 - 12.0;
                    let shake = 4.0 + 0.45 * ((note * 3 + v * 2) % 7) as f64;
                    let at = 2.4 * note as f64 + 1.9 * v as f64;
                    // Time and the summed movement in cents since the note began.
                    let moved = bend * (1.0 - (-8.0 * age).exp()) / 8.0
                        + 6.0 * (at.cos() - (turn * shake * age + at).cos()) / (turn * shake);
                    let turns = hz
                        * 2f64.powf(step / 12.0)
                        * (age + core::f64::consts::LN_2 / 1200.0 * moved);
                    for h in 1..5 {
                        let h = f64::from(h);
                        y += 0.1 / h * (turn * h * turns).sin();
                    }
                }
                let t = i as f64 / SR;
                played += 2f64.powf(size / 1200.0 * (turn * rate * t).sin()) / SR;
                (y * (age / 0.005).min(1.0) * (-3.0 * age).exp()) as f32
            })
            .collect()
    }

    /// In played music every note moves in its own way; the wobble they share is found all the
    /// same, and nothing changes when there is none.
    #[test]
    fn wow_flutter_finds_the_wobble_under_played_notes() {
        let o = WowFlutterOptions {
            kind: DriftKind::Both,
            strength: 1.0,
            low_hz: 100.0,
            high_hz: 4000.0,
        };
        for (size, rate, most) in [(25.0, 1.0, 3.0), (10.0, 7.0, 2.0)] {
            let x = [played_notes(size, rate)];
            let (speed, layout) = track_speed(&x, SR, &o, &mut Job::new()).unwrap();
            let off = (30..speed.len() - 30)
                .map(|f| {
                    let t = (layout.frame_start(f) as f64 + layout.size() as f64 / 2.0) / SR;
                    let real = size * (core::f64::consts::TAU * rate * t).sin();
                    (1200.0 * speed[f].log2() - real).abs()
                })
                .fold(0.0, f64::max);
            assert!(off < most, "{size} cents at {rate} Hz: {off:.2} off");
        }
        let x = played_notes(0.0, 1.0);
        let mut a = vec![x.clone()];
        run(&WowFlutterTool, &mut a, &[]).unwrap();
        assert!(a[0] == x, "clean notes changed");
    }

    /// Without a clear speed fault not one sample changes: a steady chord, notes that come and
    /// go, and gliding syllables.
    #[test]
    fn wow_flutter_leaves_clean_sounds_alone() {
        let turn = core::f64::consts::TAU;
        let n = (SR * 6.0) as usize;
        let mut notes = vec![0.0f32; n];
        for k in 0..12 {
            let start = k * n / 12;
            for third in [0.0, 4.0, 7.0] {
                let hz = 220.0 * 2f64.powf((third + [0.0, 5.0, 7.0, 2.0][k % 4]) / 12.0);
                for i in start..(start + 43_200).min(n) {
                    let t = (i - start) as f64 / SR;
                    let mut y = 0.0f64;
                    for h in 1..7 {
                        y += (turn * hz * f64::from(h) * t).sin() / f64::from(h);
                    }
                    notes[i] += (0.1 * y * (-3.0 * t).exp()) as f32;
                }
            }
        }
        let mut talk = vec![0.0f32; n];
        for k in 0..20 {
            let mut phase = 0.0f64;
            for i in 0..10_560 {
                let u = i as f64 / 10_560.0;
                phase += (110.0 + 10.0 * (k % 4) as f64 + 30.0 * u) / SR;
                let mut y = 0.0f64;
                for h in 1..21 {
                    y += (turn * f64::from(h) * phase).sin();
                }
                talk[k * 14_400 + i] = (0.05 * (0.5 * turn * u).sin() * y) as f32;
            }
        }
        for (name, x) in [
            ("chord", wobbling_chord(0.0, 0.0)),
            ("notes", notes),
            ("talk", talk),
        ] {
            let mut a = vec![x.clone(), x.clone()];
            run(&WowFlutterTool, &mut a, &[]).unwrap();
            assert!(a[0] == x && a[1] == x, "{name} changed");
        }
    }
}
