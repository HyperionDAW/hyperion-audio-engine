//! Beatbox -> drums analysis core: onset detection, kick / snare(hat) / tom classification, hit
//! strength and tempo, from a mono recording. Matches HyperION 1.x behaviour (the analysis half
//! of beatbox to drums):
//!
//! * `"dum"` -> kick (voiced, low); `"ts"`/`"tss"`/`"psh"` -> snare; two clearly different ones in
//!   a take are a snare and a closed hat, or all play one of the two ([`Options::ts`]); three or
//!   more quick voiced syllables (`"dudut dudut"`) -> a tom fill whose pitch picks the high / mid /
//!   floor tom.
//! * Onsets are spectral-flux peaks over an energy gate (noisy rooms); the tempo comes from the
//!   onsets unless the arrangement was playing ([`Options::known_bpm`]).
//!
//! The output is plain data ([`Analysis`]). Building the drum part (quantizing to the grid,
//! generating hats and bass, MIDI velocities) is the MIDI/app layer's job.

use std::sync::atomic::{AtomicBool, Ordering};

use hyperion_dsp::spectral::InPlaceFft;

mod classify;

pub use classify::{FEATURES, features};

/// A beatboxed drum hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hit {
    /// Kick drum.
    Kick,
    /// Snare drum.
    Snare,
    /// Closed hat.
    Hat,
    /// High tom.
    TomHigh,
    /// Mid tom.
    TomMid,
    /// Floor tom.
    TomFloor,
}

impl Hit {
    /// `true` for the three toms.
    pub fn is_tom(self) -> bool {
        matches!(self, Self::TomHigh | Self::TomMid | Self::TomFloor)
    }

    /// Display name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Kick => "Kick",
            Self::Snare => "Snare",
            Self::Hat => "Hat",
            Self::TomHigh => "High Tom",
            Self::TomMid => "Mid Tom",
            Self::TomFloor => "Floor Tom",
        }
    }

    /// General MIDI drum note.
    pub fn gm_note(self) -> u8 {
        match self {
            Self::Kick => 36,
            Self::Snare => 38,
            Self::Hat => 42,
            Self::TomHigh => 50,
            Self::TomMid => 47,
            Self::TomFloor => 43,
        }
    }
}

/// General MIDI open hi-hat note.
pub const OPEN_HAT_NOTE: u8 = 46;

/// One detected hit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Event {
    /// Seconds from the start of the input.
    pub seconds: f64,
    /// Classified hit.
    pub hit: Hit,
    /// 0..=1 from the hit's peak level.
    pub strength: f32,
    /// Pitch of the vowel in Hz (0 when unvoiced).
    pub pitch_hz: f32,
    /// Spectral centroid.
    pub centroid_hz: f32,
    /// Spectral flatness (200 Hz..10 kHz).
    pub flatness: f32,
    /// Energy share below 300 Hz.
    pub low_share: f32,
    /// Energy share above 2 kHz.
    pub high_share: f32,
    /// Energy share between 300 Hz and 2 kHz.
    pub mid_share: f32,
    /// Centroid of the first 15 ms.
    pub attack_centroid_hz: f32,
    /// YIN clarity of the vowel.
    pub clarity: f32,
    /// A pitched vowel was found.
    pub voiced: bool,
}

impl Default for Event {
    fn default() -> Self {
        Self {
            seconds: 0.0,
            hit: Hit::Kick,
            strength: 0.0,
            pitch_hz: 0.0,
            centroid_hz: 0.0,
            flatness: 0.0,
            low_share: 0.0,
            high_share: 0.0,
            mid_share: 0.0,
            attack_centroid_hz: 0.0,
            clarity: 0.0,
            voiced: false,
        }
    }
}

/// What a noisy sound that is not a kick plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ts {
    /// Snare; snare and closed hat when the take has two clearly different sounds.
    #[default]
    Auto,
    /// Always the snare.
    Snare,
    /// Always the closed hat.
    Hat,
}

/// The drum of each noisy hit, from how much more hat than snare it sounds (`margins`). With
/// [`Ts::Auto`] a take has hats only when it holds two clearly different sounds; one kind of
/// sound, whatever it is, is the snare.
fn noisy_hits(margins: &[f32], ts: Ts) -> Vec<Hit> {
    const CLEAR_HAT: f32 = 2.0;
    const CLEAR_SNARE: f32 = 1.0;
    let two = margins.iter().any(|&m| m > CLEAR_HAT) && margins.iter().any(|&m| m < -CLEAR_SNARE);
    margins
        .iter()
        .map(|&m| match ts {
            Ts::Snare => Hit::Snare,
            Ts::Hat => Hit::Hat,
            Ts::Auto if two && m > 0.0 => Hit::Hat,
            Ts::Auto => Hit::Snare,
        })
        .collect()
}

/// Analysis options.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Options {
    /// What `"ts"` and the other noisy sounds play.
    pub ts: Ts,
    /// The arrangement played along: its tempo; 0 = estimate from the hits.
    pub known_bpm: f64,
}

/// Result of [`analyse`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Analysis {
    /// Hits in time order.
    pub events: Vec<Event>,
    /// Tempo (estimated or the known one).
    pub bpm: f64,
    /// Where beat 0 is (the first kick, else the first hit) when the tempo was estimated.
    pub downbeat_seconds: f64,
    /// The tempo was estimated from the hits.
    pub tempo_estimated: bool,
}

/// Upper median (the element at `len / 2`), as the legacy `nth_element` pick.
fn median(v: &[f32]) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(f32::total_cmp);
    s[s.len() / 2]
}

/// YIN pitch of `n` samples at `start`; `(0, 0)` when unvoiced. Returns `(hz, clarity)`.
fn yin_pitch(x: &[f32], start: i64, n: usize, rate: f64) -> (f32, f32) {
    let min_lag = (rate / 600.0) as usize;
    let max_lag = (n / 2).min((rate / 70.0) as usize);
    if start < 0 || start as usize + n > x.len() || max_lag <= min_lag + 2 {
        return (0.0, 0.0);
    }
    let start = start as usize;
    let mut d = vec![0.0f32; max_lag + 1];
    for lag in 1..=max_lag {
        let mut sum = 0.0f64;
        for i in 0..n - max_lag {
            let e = f64::from(x[start + i]) - f64::from(x[start + i + lag]);
            sum += e * e;
        }
        d[lag] = sum as f32;
    }
    let mut running = 0.0f64;
    let mut cmnd = vec![1.0f32; max_lag + 1];
    for lag in 1..=max_lag {
        running += f64::from(d[lag]);
        cmnd[lag] = if running > 0.0 {
            (f64::from(d[lag]) * lag as f64 / running) as f32
        } else {
            1.0
        };
    }
    let mut best: Option<usize> = None;
    let mut lag = min_lag;
    while lag <= max_lag {
        if cmnd[lag] < 0.2 {
            while lag < max_lag && cmnd[lag + 1] < cmnd[lag] {
                lag += 1;
            }
            best = Some(lag);
            break;
        }
        lag += 1;
    }
    let Some(best) = best else { return (0.0, 0.0) };
    let clarity = 1.0 - cmnd[best];
    let mut lagf = best as f64;
    if best > 1 && best < max_lag {
        let (a, b, c) = (
            f64::from(cmnd[best - 1]),
            f64::from(cmnd[best]),
            f64::from(cmnd[best + 1]),
        );
        let den = a - 2.0 * b + c;
        if den.abs() > 1.0e-9 {
            lagf += (0.5 * (a - c) / den).clamp(-0.5, 0.5);
        }
    }
    ((rate / lagf) as f32, clarity)
}

/// How well the gaps between hits fall on a 16th-note grid of `bpm` (0..=1). Gaps, not positions:
/// a slightly wrong tempo does not add up over the take.
fn grid_fit(events: &[Event], bpm: f64) -> f64 {
    let step = 15.0 / bpm;
    let mut sum = 0.0;
    for i in 1..events.len() {
        let gap = events[i].seconds - events[i - 1].seconds;
        let err = (gap - (gap / step).round().max(1.0) * step).abs();
        sum += (-0.5 * (err / 0.025) * (err / 0.025)).exp();
    }
    if events.len() > 1 {
        sum / (events.len() - 1) as f64
    } else {
        0.0
    }
}

/// Tempo from the onsets: autocorrelation of a blurred onset train with a broad preference around
/// 105 BPM; the 4/3, 3/4, 2/3 and 3/2 neighbours compete on how well the gaps sit on their 16th
/// grid; then the gaps refine the tempo.
fn tempo_of(events: &[Event]) -> f64 {
    if events.len() < 4 {
        return 100.0;
    }
    const HOP: f64 = 0.005;
    let end = events[events.len() - 1].seconds + 1.0;
    let mut train = vec![0.0f32; (end / HOP) as usize + 8];
    for e in events {
        for k in -3i64..=3 {
            let i = (e.seconds / HOP).round() as i64 + k;
            if i >= 0 && (i as usize) < train.len() {
                train[i as usize] += (0.4 + e.strength) * (-0.5 * (k * k) as f32 / 2.0).exp();
            }
        }
    }
    let mut scores: Vec<(f64, f64)> = Vec::new();
    let (mut best, mut best_score) = (100.0f64, -1.0f64);
    let mut bpm = 60.0f64;
    while bpm <= 180.0 {
        let beat = 60.0 / bpm;
        let mut score = 0.0f64;
        for mult in [0.5f64, 1.0, 2.0] {
            let lag = (beat * mult / HOP).round() as usize;
            if lag == 0 || lag >= train.len() {
                continue;
            }
            let mut s = 0.0f64;
            for i in 0..train.len() - lag {
                s += f64::from(train[i]) * f64::from(train[i + lag]);
            }
            score += s * if (mult - 1.0).abs() < f64::EPSILON {
                1.0
            } else {
                0.5
            };
        }
        let octaves = (bpm / 105.0).log2();
        score *= (-0.5 * octaves * octaves / (0.6 * 0.6)).exp();
        scores.push((bpm, score));
        if score > best_score {
            best_score = score;
            best = bpm;
        }
        bpm += 0.25;
    }
    // The autocorrelation's pick keeps a margin.
    let (mut chosen, mut chosen_fit) = (best, grid_fit(events, best) + 0.1);
    for ratio in [4.0 / 3.0, 0.75, 2.0 / 3.0, 1.5] {
        let (mut b_pick, mut score) = (0.0f64, -1.0f64);
        for (b, sc) in &scores {
            if *b >= best * ratio * 0.98 && *b <= best * ratio * 1.02 && *sc > score {
                b_pick = *b;
                score = *sc;
            }
        }
        if score < 0.4 * best_score {
            continue;
        }
        let fit = grid_fit(events, b_pick);
        if fit > chosen_fit {
            chosen = b_pick;
            chosen_fit = fit;
        }
    }
    // Least squares on the gaps that sit on the grid (long gaps weigh most).
    for _ in 0..2 {
        let step = 15.0 / chosen;
        let (mut num, mut den) = (0.0f64, 0.0f64);
        for i in 1..events.len() {
            let gap = events[i].seconds - events[i - 1].seconds;
            let n = (gap / step).round().max(1.0);
            if n <= 16.0 && (gap - n * step).abs() < 0.04 {
                num += gap * n;
                den += n * n;
            }
        }
        if den > 0.0 {
            chosen = (15.0 * den / num).clamp(60.0, 180.0);
        }
    }
    chosen
}

/// Hits of a mono line. `cancel` (optional) stops early with an empty result.
#[allow(clippy::too_many_lines)]
pub fn analyse(
    input: &[f32],
    rate: f64,
    options: &Options,
    cancel: Option<&AtomicBool>,
) -> Analysis {
    let mut out = Analysis::default();
    if input.len() < 2048 || rate < 8000.0 {
        return out;
    }
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    // Spectra every 5 ms (window ~23 ms).
    let order: u32 = if rate > 60_000.0 { 11 } else { 10 };
    let size = 1usize << order;
    let hop = ((rate * 0.005).round() as usize).max(1);
    let Ok(mut fft) = InPlaceFft::new(order) else {
        return out;
    };
    let window: Vec<f32> = (0..size)
        .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / size as f32).cos())
        .collect();
    let frames = if input.len() >= size {
        (input.len() - size) / hop + 1
    } else {
        0
    };
    let bins = size / 2;
    let mut flux = vec![0.0f32; frames];
    let mut rms = vec![0.0f32; frames];
    let mut previous = vec![0.0f32; bins];
    let mut buffer = vec![0.0f32; size * 2];
    let mut spectra: Vec<Vec<f32>> = Vec::with_capacity(frames);
    for f in 0..frames {
        if f & 255 == 0 && cancelled() {
            return Analysis::default();
        }
        buffer.fill(0.0);
        let mut energy = 0.0f64;
        for i in 0..size {
            let v = input[f * hop + i];
            energy += f64::from(v) * f64::from(v);
            buffer[i] = v * window[i];
        }
        rms[f] = (energy / size as f64).sqrt() as f32;
        fft.magnitudes_in_place(&mut buffer, true);
        let mag: Vec<f32> = buffer[..bins].to_vec();
        let mut rise = 0.0f32;
        for b in 1..bins {
            let now = (100.0 * mag[b]).ln_1p();
            rise += (now - previous[b]).max(0.0);
            previous[b] = now;
        }
        flux[f] = rise;
        spectra.push(mag);
    }
    if frames < 8 {
        return out;
    }
    // Gate: well above the room's noise floor (20th percentile of the level).
    let mut sorted = rms.clone();
    sorted.sort_by(f32::total_cmp);
    let floor_level = sorted[sorted.len() / 5];
    let peak_level = sorted[sorted.len() - 1];
    let gate = (floor_level * 3.5).max(peak_level * 0.06).max(1.0e-4);
    let flux_max = flux.iter().fold(0.0f32, |m, v| m.max(*v));
    if flux_max <= 0.0 || peak_level <= 1.0e-4 {
        return out;
    }
    // Peak picking: local maximum, above the local mean plus delta, 60 ms apart.
    let frame_seconds = hop as f64 / rate;
    let pre = (0.10 / frame_seconds).round() as usize;
    let post = (0.05 / frame_seconds).round() as usize;
    let min_gap = (0.06 / frame_seconds).round() as usize;
    let mut onsets: Vec<usize> = Vec::new();
    for f in 1..frames - 1 {
        let v = flux[f];
        if v < 0.08 * flux_max {
            continue;
        }
        let is_peak = (f.saturating_sub(3)..=(frames - 1).min(f + 3)).all(|k| flux[k] <= v);
        if !is_peak {
            continue;
        }
        let range = f.saturating_sub(pre)..=(frames - 1).min(f + post);
        let count = range.clone().count().max(1);
        let mean: f64 = range.map(|k| f64::from(flux[k])).sum();
        if f64::from(v) < mean / count as f64 + 0.06 * f64::from(flux_max) {
            continue;
        }
        let upto = (frames - 1).min(f + (0.04 / frame_seconds).round() as usize);
        let level = (f..=upto).fold(0.0f32, |m, k| m.max(rms[k]));
        if level < gate {
            continue;
        }
        if let Some(&last) = onsets.last()
            && f - last < min_gap
        {
            if v > flux[last] {
                let n = onsets.len();
                onsets[n - 1] = f;
            }
            continue;
        }
        onsets.push(f);
    }
    // Features per hit.
    let bin_hz = rate / size as f64;
    for (o, &f) in onsets.iter().enumerate() {
        if cancelled() {
            return Analysis::default();
        }
        let next = onsets.get(o + 1).copied().unwrap_or(frames);
        let span = (next.saturating_sub(f))
            .min((0.06 / frame_seconds).round() as usize)
            .max(1);
        let (mut total, mut weighted, mut low, mut high, mut middle) = (0.0f64, 0.0, 0.0, 0.0, 0.0);
        let (mut flat_log, mut flat_lin) = (0.0f64, 0.0f64);
        let (mut attack_total, mut attack_weighted) = (0.0f64, 0.0f64);
        let mut flat_count = 0usize;
        let mut level = 0.0f32;
        for k in f..frames.min(f + span) {
            level = level.max(rms[k]);
            let mag = &spectra[k];
            for b in 1..bins {
                let hz = b as f64 * bin_hz;
                let p = f64::from(mag[b]) * f64::from(mag[b]);
                total += p;
                weighted += p * hz;
                if hz < 300.0 {
                    low += p;
                } else if hz <= 2000.0 {
                    middle += p;
                } else {
                    high += p;
                }
                if k < f + 3 {
                    attack_total += p;
                    attack_weighted += p * hz;
                }
                if (200.0..=10_000.0).contains(&hz) {
                    flat_log += (p + 1.0e-12).ln();
                    flat_lin += p + 1.0e-12;
                    flat_count += 1;
                }
            }
        }
        let mut e = Event {
            seconds: (f as f64 * hop as f64 + size as f64 * 0.25) / rate,
            ..Event::default()
        };
        let share = |v: f64| if total > 0.0 { (v / total) as f32 } else { 0.0 };
        e.centroid_hz = if total > 0.0 {
            (weighted / total) as f32
        } else {
            0.0
        };
        e.low_share = share(low);
        e.high_share = share(high);
        e.mid_share = share(middle);
        e.attack_centroid_hz = if attack_total > 0.0 {
            (attack_weighted / attack_total) as f32
        } else {
            0.0
        };
        e.flatness = if flat_count > 0 {
            ((flat_log / flat_count as f64).exp() / (flat_lin / flat_count as f64)) as f32
        } else {
            0.0
        };
        e.strength = (level / peak_level).clamp(0.0, 1.0);
        // Pitch: 15..60 ms after the attack (the vowel of "dum" / "du").
        let from = ((e.seconds + 0.015) * rate).round() as i64;
        let length = (0.045 * rate).round() as usize;
        if from >= 0 && from as usize + length <= input.len() {
            let (hz, clarity) = yin_pitch(input, from, length, rate);
            e.pitch_hz = hz;
            e.clarity = clarity;
        }
        e.voiced = e.pitch_hz > 0.0 && e.clarity > 0.75;
        out.events.push(e);
    }

    // Kick or not: a logistic model on the hit's brightness, its brightness against the take's
    // darker hits (people make their kick and snare at different heights), band shares, flatness
    // and voicing (fitted on synthetic takes and the AVP recordings), nudged by what the fitted
    // network hears in the shape of the sound.
    const SNARE_ABOVE: f32 = 0.85;
    const NETWORK_WEIGHT: f32 = 0.5;
    let brightness: Vec<f32> = out
        .events
        .iter()
        .map(|e| e.centroid_hz.max(50.0).log2())
        .collect();
    let mut sorted_brightness = brightness.clone();
    sorted_brightness.sort_by(f32::total_cmp);
    let mut darker = 0.0f32; // the take's 20th percentile
    if !sorted_brightness.is_empty() {
        let at = 0.2 * (sorted_brightness.len() - 1) as f64;
        let lo = at as usize;
        let hi = (lo + 1).min(sorted_brightness.len() - 1);
        darker = sorted_brightness[lo]
            + (at - lo as f64) as f32 * (sorted_brightness[hi] - sorted_brightness[lo]);
    }
    let mut noise: Vec<f32> = Vec::with_capacity(out.events.len());
    // The noisy hits: their place and how much more hat than snare each sounds.
    let mut noisy: Vec<(usize, f32)> = Vec::new();
    for (i, e) in out.events.iter_mut().enumerate() {
        noise.push(
            e.centroid_hz / 2600.0 + e.flatness * 2.5
                - if e.voiced { 0.9 } else { 0.0 }
                - e.low_share * 1.5,
        );
        let [kick, snare, hat] = classify::scores(&features(input, rate, e.seconds));
        let kick_score = -0.499 * (brightness[i] - 9.0) - 0.429 * (brightness[i] - darker)
            + 0.117 * e.low_share
            - 0.056 * e.flatness * 10.0
            + if e.voiced { 0.107 } else { 0.0 }
            + 0.095 * e.clarity
            - 0.304 * e.high_share * 3.0
            - 0.046 * e.mid_share * 3.0
            - 0.445 * (e.attack_centroid_hz.max(50.0).log2() - 9.0)
            + 2.485
            + NETWORK_WEIGHT * (kick - snare.max(hat));
        if kick_score > 0.0 {
            e.hit = Hit::Kick;
        } else {
            noisy.push((i, hat - snare));
        }
    }
    let margins: Vec<f32> = noisy.iter().map(|n| n.1).collect();
    for (&(i, _), hit) in noisy.iter().zip(noisy_hits(&margins, options.ts)) {
        out.events[i].hit = hit;
    }
    // What belongs to the syllable before: the "t" that ends a "dut" or an unvoiced echo (right
    // after, weak or not noisy), a pitched echo (very close, weaker, same pitch). A hit nearly as
    // strong as the one before (0.8 or more) is never a tail, noisy or not: it is a real hit
    // whose vowel the pitch tracker lost under the ringing one before it (the last "du" of a
    // fast tom fill), and its own soft "t" then follows as the tail.
    let mut i = 1;
    while i < out.events.len() {
        let before = out.events[i - 1];
        let e = out.events[i];
        let gap = e.seconds - before.seconds;
        let tail = before.voiced
            && !e.voiced
            && gap < 0.13
            && (e.strength < before.strength * 0.45
                || (noise[i] <= SNARE_ABOVE && e.strength < before.strength * 0.8));
        let echo = before.voiced
            && e.voiced
            && gap < 0.10
            && e.strength < before.strength * 0.6
            && (12.0 * (e.pitch_hz / before.pitch_hz).log2()).abs() < 3.0;
        // A decaying tail the onset picker found a second time: a hit far weaker than the one
        // before it. Under 30 % of it and within 130 ms, or, after a voiced syllable (whose "m"
        // keeps ringing and re-triggers the picker right at its gate), an unvoiced hit under
        // 15 % of it within 350 ms. It has no clear rise above the envelope of the hit before, so
        // it is that hit's tail, not a new hit; real hits, even soft ones, are far above these
        // ratios (the softest snare of the legacy groove is about 0.6 of the kick before it).
        let ratio = e.strength / before.strength.max(1.0e-6);
        let ring = (ratio < 0.3 && gap < 0.13)
            || (before.voiced && !e.voiced && ratio < 0.15 && gap < 0.35);
        if tail || echo || ring {
            out.events.remove(i);
            noise.remove(i);
        } else {
            i += 1;
        }
    }

    // Tempo.
    out.tempo_estimated = options.known_bpm <= 0.0;
    out.bpm = if out.tempo_estimated {
        tempo_of(&out.events)
    } else {
        options.known_bpm
    };
    let beat = 60.0 / out.bpm;
    // Tom fills: in a chain of voiced hits (no snare between, gaps up to a beat), two or more
    // quick pairs close together ("du-dut du-dut") make a fill from the first to the last of them.
    // Pitch around the fill's middle picks the tom.
    let quick = 0.24f64.min(beat * 0.42);
    let mut i = 0;
    while i < out.events.len() {
        if out.events[i].hit != Hit::Kick {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < out.events.len()
            && out.events[j].hit == Hit::Kick
            && out.events[j].seconds - out.events[j - 1].seconds <= beat * 1.1
        {
            j += 1;
        }
        let pairs: Vec<usize> = (i..j.saturating_sub(1))
            .filter(|&k| out.events[k + 1].seconds - out.events[k].seconds <= quick)
            .collect();
        // Quick pairs belong to one fill when at most one slower step lies between them; a
        // quick pair here and another many kicks later are not a fill of everything between.
        for run in pairs
            .chunk_by(|&a, &b| b - a <= 2)
            .filter(|run| run.len() >= 2)
        {
            let (a, z) = (run[0], run[run.len() - 1] + 1);
            let pitches: Vec<f32> = (a..=z)
                .filter(|&k| out.events[k].pitch_hz > 0.0)
                .map(|k| out.events[k].pitch_hz)
                .collect();
            let mid = median(&pitches);
            for k in a..=z {
                let e = &mut out.events[k];
                let semis = if mid > 0.0 && e.pitch_hz > 0.0 {
                    12.0 * (e.pitch_hz / mid).log2()
                } else {
                    0.0
                };
                e.hit = if semis > 0.8 {
                    Hit::TomHigh
                } else if semis < -0.8 {
                    Hit::TomFloor
                } else {
                    Hit::TomMid
                };
            }
        }
        i = j;
    }
    // Inside a fill the "t" that ends a "dut" is part of the tom, not a snare.
    let mut i = 1;
    while i < out.events.len() {
        let before = out.events[i - 1];
        let e = out.events[i];
        if before.hit.is_tom()
            && matches!(e.hit, Hit::Snare | Hit::Hat)
            && e.seconds - before.seconds < 0.13
            && e.strength < before.strength * 0.8
        {
            out.events.remove(i);
        } else {
            i += 1;
        }
    }
    // Beat 0: the first kick (or the first hit) when the tempo was estimated.
    out.downbeat_seconds = out.events.first().map_or(0.0, |e| e.seconds);
    for e in &out.events {
        if e.hit == Hit::Kick && e.seconds < out.downbeat_seconds + beat * 1.01 {
            out.downbeat_seconds = e.seconds;
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests;
