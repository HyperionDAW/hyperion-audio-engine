//! SmartWarp clip analysis: onsets, tempo, beat grid, downbeat and groove template.
//!
//! Offline only (allocates freely); call it from a worker thread. The analysis runs on a
//! peak-normalised mono signal:
//!
//! - **Onsets**: where drum hits and plucked, struck or sung notes begin (`attacks`), and how
//!   loud they are (`flux`).
//! - **Tempo, beats and bar start**: read together from the onset curves and the chroma
//!   (`meter`). A short clip is read as if it went on, and a clip that keeps no beat is marked as
//!   one (`beat`). A tempo hint only picks the octave.
//! - **Pitch**: tuning, chroma, key and percussive share ([`super::pitch`]); tonal strength
//!   combines tuning confidence and percussive share.
//! - **Groove**: how far the off-beats swing (`grid`), then the mean offset of the onsets (the
//!   clear ones count more) per 16th slot of the bar, with unplayed slots borrowing the same
//!   subdivision from elsewhere in the bar.
//! - **Harmony**: one chord per bar; relative major/minor decided by bass and cadence.

use super::beat::{self, Heard};
use super::grid::{straighten, swing};
use super::meter::largest;
use super::pitch::{Chord, Chroma, best_chord, note_name, percussive_share};

/// Smallest power-of-two frame (>= 256) with `n * 1.5 >= samples`.
pub fn frame_size_for(samples: f64) -> usize {
    let mut n = 256usize;
    while (n as f64) * 1.5 < samples {
        n <<= 1;
    }
    n
}

/// Rhythm and pitch analysis of one clip.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    /// Sample rate the analysis ran at.
    pub sample_rate: f64,
    /// Clip length, seconds.
    pub length_seconds: f64,
    /// Attack starts, seconds, ascending.
    pub onsets: Vec<f64>,
    /// How loud each onset is against the loudest (0..=1).
    pub onset_strength: Vec<f32>,
    /// How clearly each onset stands out from the sound before it, however quiet it is (0..=1).
    pub onset_clarity: Vec<f32>,
    /// Tempo, BPM (0 when no beats were found).
    pub tempo_bpm: f64,
    /// Share of the beats with an onset near them (0..=1).
    pub tempo_confidence: f32,
    /// Beat times, seconds, ascending; covers the whole clip.
    pub beats: Vec<f64>,
    /// The clip keeps no beat (speech, noise, a single sound): its beats are a guess.
    pub no_beat: bool,
    /// `beats[i]` with `i % 4 == downbeat_phase` starts a bar.
    pub downbeat_phase: usize,
    /// Natural logarithm of the chance that a bar starts on each of the four phases (all 0
    /// without beats); [`Self::downbeat_phase`] is the highest.
    pub downbeat_scores: [f64; 4],
    /// How much more alike the music is to itself three or six beats later than four or eight
    /// (-3..=3): 0.25 and more for music that counts in three, such as a waltz, below -0.15 for
    /// music that counts in four, near 0 when all its beats are alike. `None` when that cannot be
    /// told: it keeps no beat, is too short, or is one bar that comes over and over.
    pub threes: Option<f64>,
    /// Mean onset offset per 16th of the bar, in beats, against the own beat grid.
    pub groove_offset_beats: [f64; 16],
    /// Number of onsets that measured each groove slot.
    pub groove_evidence: [u32; 16],
    /// Where the off-beats sit inside the beat (0.5: straight eighths, 2/3: a triplet shuffle);
    /// `None` when too few hits agree on one place. The groove is measured with it undone.
    pub swing: Option<f64>,
    /// Concert-pitch offset from A440 equal temperament, cents (-50..50).
    pub tuning_cents: f64,
    /// Coherence of the tuning measurement (0..=1).
    pub tuning_confidence: f32,
    /// Key root pitch class (0 = C), or -1 when no key was found.
    pub key_root: i32,
    /// Minor key.
    pub key_minor: bool,
    /// Margin of the best key over the runner-up (0..=1).
    pub key_confidence: f32,
    /// Unit-length chroma of the whole clip.
    pub chroma: Chroma,
    /// Start time (seconds) of every chroma frame.
    pub chroma_frame_times: Vec<f64>,
    /// Chroma per frame.
    pub chroma_frames: Vec<Chroma>,
    /// Bass chroma (below MIDI 55) per frame.
    pub bass_frames: Vec<Chroma>,
    /// Chord per bar from the downbeat on (`root < 0`: none).
    pub bar_chords: Vec<Chord>,
    /// Share of percussive energy (0..=1).
    pub percussive_ratio: f32,
    /// How clearly pitched the clip is (0..=1).
    pub tonal_strength: f32,
    /// Share of the sounding frames that one harmonic series explains (0..=1): near 1 for a
    /// single melodic line, whose key is then its own tonic and whose chroma its fundamentals.
    pub mono_ratio: f32,
    /// Mean square per [`super::level::BLOCK_SECONDS`] block (the loudness measurement).
    pub power_blocks: Vec<f32>,
}

impl Default for Analysis {
    fn default() -> Self {
        Self {
            sample_rate: 0.0,
            length_seconds: 0.0,
            onsets: Vec::new(),
            onset_strength: Vec::new(),
            onset_clarity: Vec::new(),
            tempo_bpm: 0.0,
            tempo_confidence: 0.0,
            beats: Vec::new(),
            no_beat: false,
            downbeat_phase: 0,
            downbeat_scores: [0.0; 4],
            threes: None,
            groove_offset_beats: [0.0; 16],
            groove_evidence: [0; 16],
            swing: None,
            tuning_cents: 0.0,
            tuning_confidence: 0.0,
            key_root: -1,
            key_minor: false,
            key_confidence: 0.0,
            chroma: [0.0; 12],
            chroma_frame_times: Vec::new(),
            chroma_frames: Vec::new(),
            bass_frames: Vec::new(),
            bar_chords: Vec::new(),
            percussive_ratio: 0.0,
            tonal_strength: 0.0,
            mono_ratio: 0.0,
            power_blocks: Vec::new(),
        }
    }
}

impl Analysis {
    /// Clearly pitched (tonal strength >= 0.35) with a key.
    pub fn is_tonal(&self) -> bool {
        self.tonal_strength >= 0.35 && self.key_root >= 0
    }

    /// A key worth matching: the 1.x rule, [`Self::is_tonal`] (tonal strength 0.35 and a key). A
    /// clip below it (drums, a chant, a loop with a weak key) keeps its pitch, as in 1.x;
    /// the user's own shift still moves it.
    pub fn has_key(&self) -> bool {
        self.is_tonal()
    }

    /// The key is a guess: neither clearly pitched nor a clear winner.
    pub fn key_is_weak(&self) -> bool {
        self.tonal_strength < 0.35 && self.key_confidence < 0.35
    }

    /// Key name such as `"A minor"`, or `"no key"`.
    pub fn key_name(&self) -> String {
        if self.key_root < 0 {
            "no key".to_owned()
        } else {
            format!(
                "{} {}",
                note_name(self.key_root),
                if self.key_minor { "minor" } else { "major" }
            )
        }
    }

    /// `true` when the clip produced no onsets and no beats (silent, too short or invalid).
    pub fn is_empty(&self) -> bool {
        self.onsets.is_empty() && self.beats.is_empty()
    }

    /// At least two beats that are more than a guess.
    pub fn has_reliable_beats(&self) -> bool {
        self.beats.len() >= 2 && !self.no_beat
    }

    /// Seconds of a (fractional) beat index on this clip's grid. See [`time_at_beat`].
    pub fn time_at_beat(&self, index: f64) -> f64 {
        time_at_beat(&self.beats, index)
    }

    /// Fractional beat index at `seconds` on this clip's grid. See [`beat_at_time`].
    pub fn beat_at_time(&self, seconds: f64) -> f64 {
        beat_at_time(&self.beats, seconds)
    }
}

/// Mean beat period of the first (`front`) or last four beats; 0.5 s with fewer than two.
fn edge_period(beats: &[f64], front: bool) -> f64 {
    let n = beats.len();
    if n < 2 {
        return 0.5;
    }
    let k = 4.min(n - 1);
    if front {
        (beats[k] - beats[0]) / k as f64
    } else {
        (beats[n - 1] - beats[n - 1 - k]) / k as f64
    }
}

/// Seconds of beat `index` (fractional): piecewise linear between beats, extrapolated with
/// the mean period of the first/last four beats; 0.5 s per beat without a grid.
pub fn time_at_beat(beats: &[f64], index: f64) -> f64 {
    let n = beats.len();
    match n {
        0 => index * 0.5,
        1 => beats[0] + index * 0.5,
        _ => {
            if index <= 0.0 {
                beats[0] + index * edge_period(beats, true)
            } else if index >= (n - 1) as f64 {
                beats[n - 1] + (index - (n - 1) as f64) * edge_period(beats, false)
            } else {
                let i = index.floor() as usize;
                beats[i] + (index - i as f64) * (beats[i + 1] - beats[i])
            }
        }
    }
}

/// Fractional beat index at `seconds`; inverse of [`time_at_beat`].
pub fn beat_at_time(beats: &[f64], seconds: f64) -> f64 {
    let n = beats.len();
    match n {
        0 => seconds / 0.5,
        1 => (seconds - beats[0]) / 0.5,
        _ => {
            if seconds <= beats[0] {
                (seconds - beats[0]) / edge_period(beats, true)
            } else if seconds >= beats[n - 1] {
                (n - 1) as f64 + (seconds - beats[n - 1]) / edge_period(beats, false)
            } else {
                let i = beats.partition_point(|&b| b <= seconds) - 1;
                i as f64 + (seconds - beats[i]) / (beats[i + 1] - beats[i])
            }
        }
    }
}

/// The tempo factors a detected tempo may be off by against a reference: half, same,
/// double. Three-quarter steps are not folded: a 90 BPM loop on a 120 BPM reference is a
/// real 90, and folding it would leave it unstretched.
pub const TEMPO_FOLDS: [f64; 3] = [0.5, 1.0, 2.0];

/// The factor of [`TEMPO_FOLDS`] that brings `detected` nearest `reference` (in octaves; a
/// tie keeps the smaller factor). 1 when either tempo is not positive and finite.
#[must_use]
pub fn tempo_fold_factor(detected: f64, reference: f64) -> f64 {
    if !(detected.is_finite() && reference.is_finite() && detected > 0.0 && reference > 0.0) {
        return 1.0;
    }
    let mut best = (f64::INFINITY, 1.0);
    for factor in TEMPO_FOLDS {
        let distance = (detected * factor / reference).log2().abs();
        if distance < best.0 - 1.0e-9 {
            best = (distance, factor);
        }
    }
    best.1
}

/// `detected` folded to the [`TEMPO_FOLDS`] step nearest `reference`: a loop read at 65 BPM
/// against a 120 BPM reference is 130. Pure; every place that compares a detected tempo with
/// a project or reference tempo uses it.
#[must_use]
pub fn fold_tempo(detected: f64, reference: f64) -> f64 {
    detected * tempo_fold_factor(detected, reference)
}

/// Analyses several channels (mean downmix). `tempo_hint` > 0 is a tempo whose octave the beat
/// should have; 0 lets the bars decide.
pub fn analyse(channels: &[&[f32]], sample_rate: f64, tempo_hint: f64) -> Analysis {
    let len = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    let mut mono = vec![0.0f32; len];
    if !channels.is_empty() {
        let scale = 1.0 / channels.len() as f32;
        for ch in channels {
            for (m, &v) in mono.iter_mut().zip(ch.iter()) {
                *m += v * scale;
            }
        }
    }
    let mut a = analyse_mono(&mono, sample_rate, tempo_hint);
    a.power_blocks = super::level::block_power(channels, sample_rate);
    a
}

/// Analyses a mono signal. Returns an empty analysis (only rate and length set) when the
/// rate is not positive, the clip is shorter than 0.25 s or its peak is below 1e-6.
pub fn analyse_mono(signal: &[f32], sample_rate: f64, tempo_hint: f64) -> Analysis {
    let mut a = Analysis {
        sample_rate,
        length_seconds: if sample_rate > 0.0 {
            signal.len() as f64 / sample_rate
        } else {
            0.0
        },
        power_blocks: super::level::block_power(&[signal], sample_rate),
        ..Analysis::default()
    };
    if sample_rate <= 0.0 || (signal.len() as f64) < sample_rate * 0.25 {
        return a;
    }
    let peak = signal.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    if peak < 1.0e-6 {
        return a;
    }
    let x: Vec<f32> = signal.iter().map(|v| v / peak).collect();

    let heard = Heard::new(&x, sample_rate);
    a.onsets.clone_from(&heard.onsets);
    a.onset_strength = heard.flux.strengths(&heard.onsets);
    a.onset_clarity.clone_from(&heard.clarity);

    // ---- tempo, beats and bar start
    let meter = beat::read(&x, sample_rate, &heard, tempo_hint);
    if let Some(meter) = &meter {
        a.beats.clone_from(&meter.beats);
        a.tempo_bpm = 60.0 / meter.period;
        a.tempo_confidence = beats_on_hits(&a) as f32 / a.beats.len().max(1) as f32;
        a.downbeat_scores = meter.scores;
        a.downbeat_phase = largest(&meter.scores);
    }

    // ---- tuning, chroma, key; percussive share; tonal strength
    let pitch = &heard.pitch;
    a.percussive_ratio = percussive_share(&x, sample_rate);
    a.tonal_strength = (((f64::from(pitch.tuning_confidence) - 0.12) / 0.3).clamp(0.0, 1.0)
        * ((0.95 - f64::from(a.percussive_ratio)) / 0.25).clamp(0.0, 1.0))
        as f32;
    a.no_beat = meter.as_ref().is_none_or(|meter| {
        beat::is_missing(
            &x,
            sample_rate,
            &heard,
            meter,
            a.tonal_strength,
            a.percussive_ratio,
        )
    });
    if let Some(meter) = meter.filter(|_| !a.no_beat) {
        a.threes = meter.threes;
    }

    groove_template(&mut a);
    let pitch = heard.pitch;
    a.tuning_cents = pitch.tuning_cents;
    a.tuning_confidence = pitch.tuning_confidence;
    a.chroma = pitch.chroma;
    a.key_root = pitch.key_root;
    a.key_minor = pitch.key_minor;
    a.key_confidence = pitch.key_confidence;
    a.mono_ratio = pitch.mono_ratio;
    a.chroma_frame_times = pitch.frame_times;
    a.chroma_frames = pitch.frames;
    a.bass_frames = pitch.bass_frames;
    bar_chords(&mut a);
    resolve_relative_key(&mut a, &pitch.key_scores);
    a
}

/// How many beats have a hit within 0.12 beat or 35 ms.
fn beats_on_hits(a: &Analysis) -> usize {
    let reach = (0.12 * 60.0 / a.tempo_bpm).max(0.035);
    a.beats
        .iter()
        .filter(|&&b| super::plan::nearest_distance(&a.onsets, b) <= reach)
        .count()
}

/// One chord per bar (bars start at the downbeat phase) when the clip is tonal enough;
/// bars below 15 % of the median chroma energy get no chord.
fn bar_chords(a: &mut Analysis) {
    if a.beats.len() < 4 {
        return;
    }
    let mut chroma: Vec<Chroma> = Vec::new();
    let mut bass: Vec<Chroma> = Vec::new();
    let mut energy: Vec<f32> = Vec::new();
    for (f, &t) in a.chroma_frame_times.iter().enumerate() {
        let bar = ((beat_at_time(&a.beats, t) - a.downbeat_phase as f64) / 4.0).floor();
        if !(0.0..=4096.0).contains(&bar) {
            continue;
        }
        let b = bar as usize;
        if chroma.len() <= b {
            chroma.resize(b + 1, [0.0; 12]);
            bass.resize(b + 1, [0.0; 12]);
            energy.resize(b + 1, 0.0);
        }
        for ((c, s), (&fc, &fb)) in chroma[b]
            .iter_mut()
            .zip(bass[b].iter_mut())
            .zip(a.chroma_frames[f].iter().zip(&a.bass_frames[f]))
        {
            *c += fc;
            *s += fb;
            energy[b] += fc;
        }
    }
    let mut sorted = energy.clone();
    sorted.sort_by(f32::total_cmp);
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    a.bar_chords = (0..chroma.len())
        .map(|b| {
            if a.tonal_strength > 0.2 {
                best_chord(&chroma[b], &bass[b], energy[b], median * 0.15)
            } else {
                Chord::default()
            }
        })
        .collect();
}

/// Relative major/minor share their notes: switch to the relative key when its profile
/// score is within 0.25 and the bass and bar-chord roots favour it by more than 0.1.
fn resolve_relative_key(a: &mut Analysis, key_scores: &[f64; 24]) {
    // No scores: a single melodic line, already settled by its own tonic (no second guess).
    if a.key_root < 0 || key_scores.iter().all(|s| *s == 0.0) {
        return;
    }
    let tonic = a.key_root as usize;
    let relative = if a.key_minor {
        (tonic + 3) % 12
    } else {
        (tonic + 9) % 12
    };
    let relative_score = key_scores[relative * 2 + usize::from(!a.key_minor)];
    let mut bass_total = [0.0f32; 12];
    for frame in &a.bass_frames {
        for (t, &v) in bass_total.iter_mut().zip(frame) {
            *t += v;
        }
    }
    let bass_peak = bass_total.iter().fold(0.0f32, |m, &v| m.max(v)).max(1.0e-9);
    let roots: Vec<i32> = a
        .bar_chords
        .iter()
        .filter(|c| c.root >= 0)
        .map(|c| c.root)
        .collect();
    let evidence = |pc: usize, minor: bool| {
        let mut e = f64::from(bass_total[pc] / bass_peak);
        let pc_i = pc as i32;
        if !roots.is_empty() {
            let matching = roots.iter().filter(|&&r| r == pc_i).count();
            e += 0.5 * matching as f64 / roots.len() as f64;
            if roots[0] == pc_i {
                e += 0.5;
            }
            if roots[roots.len() - 1] == pc_i {
                e += 0.25;
            }
        }
        if a.bar_chords
            .iter()
            .any(|c| c.root == pc_i && c.minor == minor)
        {
            e += 0.1;
        }
        e
    };
    let best = key_scores[tonic * 2 + usize::from(a.key_minor)];
    if relative_score >= best - 0.25
        && evidence(relative, !a.key_minor) > evidence(tonic, a.key_minor) + 0.1
    {
        a.key_root = relative as i32;
        a.key_minor = !a.key_minor;
    }
}

/// Max of `v[centre - reach ..= centre + reach]` (indices outside are skipped), 0 if none.
pub(super) fn window_max(v: &[f32], centre: i64, reach: i64) -> f32 {
    let mut m = 0.0f32;
    for k in centre - reach..=centre + reach {
        if k >= 0 && (k as usize) < v.len() {
            m = m.max(v[k as usize]);
        }
    }
    m
}

/// Fills the 16-slot groove template of `a` from its onsets against its own beat grid.
fn groove_template(a: &mut Analysis) {
    if a.beats.len() < 2 {
        return;
    }
    let mut sum = [0.0f64; 16];
    let mut weight = [0.0f64; 16];
    a.swing = swing(&a.onsets, &a.onset_clarity, &a.beats);
    for (&onset, &clarity) in a.onsets.iter().zip(&a.onset_clarity) {
        let position = beat_at_time(&a.beats, onset) - a.downbeat_phase as f64;
        let position = a
            .swing
            .map_or(position, |swing| straighten(position, swing));
        let grid = (position * 4.0).round() / 4.0;
        let offset = position - grid;
        if offset.abs() > 0.125 {
            continue;
        }
        let slot = ((grid * 4.0).round() as i64).rem_euclid(16) as usize;
        sum[slot] += offset * f64::from(clarity);
        weight[slot] += f64::from(clarity);
        a.groove_evidence[slot] += 1;
    }
    for ((g, s), w) in a.groove_offset_beats.iter_mut().zip(sum).zip(weight) {
        if w > 0.0 {
            *g = s / w;
        }
    }
    // Unplayed positions borrow the timing of the same subdivision elsewhere in the bar.
    for slot in 0..16 {
        if a.groove_evidence[slot] > 0 {
            continue;
        }
        let (mut s, mut w) = (0.0, 0.0);
        for other in (slot % 4..16).step_by(4) {
            if a.groove_evidence[other] > 0 {
                s += a.groove_offset_beats[other] * weight[other];
                w += weight[other];
            }
        }
        if w > 0.0 {
            a.groove_offset_beats[slot] = s / w;
        }
    }
}

/// Coefficients `b0, b1, b2, a1, a2` of a 2nd-order Butterworth low- or high-pass.
pub(crate) fn butterworth(cutoff: f64, rate: f64, high_pass: bool) -> [f64; 5] {
    let w0 = std::f64::consts::TAU * cutoff / rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
    let a0 = 1.0 + alpha;
    let b0 = (if high_pass { 1.0 + cos } else { 1.0 - cos }) * 0.5 / a0;
    let b1 = (if high_pass { -(1.0 + cos) } else { 1.0 - cos }) / a0;
    [b0, b1, b0, -2.0 * cos / a0, (1.0 - alpha) / a0]
}

/// Zero-phase (forward + backward) 2nd-order Butterworth low- or high-pass.
pub(crate) fn filter_zero_phase(x: &mut [f32], cutoff: f64, rate: f64, high_pass: bool) {
    let [b0, b1, b2, a1, a2] = butterworth(cutoff, rate, high_pass);
    for _ in 0..2 {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for v in x.iter_mut() {
            let input = f64::from(*v);
            let y = b0 * input + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            x2 = x1;
            x1 = input;
            y2 = y1;
            y1 = y;
            *v = y as f32;
        }
        x.reverse();
    }
}

/// Gaussian smoothing with edge renormalisation; `sigma < 0.5` returns the input.
pub(super) fn smoothed(x: &[f32], sigma: f64) -> Vec<f32> {
    if sigma < 0.5 {
        return x.to_vec();
    }
    let radius = (sigma * 3.0).ceil() as i64;
    let kernel: Vec<f64> = (-radius..=radius)
        .map(|i| (-0.5 * (i * i) as f64 / (sigma * sigma)).exp())
        .collect();
    let len = x.len() as i64;
    (0..len)
        .map(|t| {
            let (mut sum, mut weight) = (0.0, 0.0);
            for i in -radius..=radius {
                let k = t + i;
                if k < 0 || k >= len {
                    continue;
                }
                let w = kernel[(i + radius) as usize];
                sum += f64::from(x[k as usize]) * w;
                weight += w;
            }
            (sum / weight) as f32
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const RATE: f64 = 48_000.0;

    pub(crate) fn hz(midi: i32, cents: f64) -> f64 {
        440.0 * 2f64.powf(f64::from(midi - 69) / 12.0 + cents / 1200.0)
    }

    pub(crate) fn add_tone(b: &mut [f32], at: f64, seconds: f64, freq: f64, gain: f64) {
        let start = (at * RATE).round() as usize;
        let length = ((seconds + 0.05) * RATE) as usize;
        for i in 0..length.min(b.len().saturating_sub(start)) {
            let t = i as f64 / RATE;
            let mut v = 0.0;
            for h in 1..=5 {
                let h = f64::from(h);
                v += (std::f64::consts::TAU * freq * h * t).sin() / h * (-t * h * 1.5).exp();
            }
            let env = (t / 0.003).min(1.0)
                * if t > seconds {
                    (-(t - seconds) / 0.01).exp()
                } else {
                    1.0
                };
            b[start + i] += (gain * v * env) as f32;
        }
    }

    pub(crate) fn add_hit(b: &mut [f32], at: f64, low: bool, rng: &mut u32) {
        let start = (at * RATE).round() as usize;
        let mut phase = 0.0f64;
        for i in 0..((RATE * 0.12) as usize).min(b.len().saturating_sub(start)) {
            let t = i as f64 / RATE;
            phase += std::f64::consts::TAU * (50.0 + 100.0 * (-t / 0.03).exp()) / RATE;
            *rng ^= *rng << 13;
            *rng ^= *rng >> 17;
            *rng ^= *rng << 5;
            let noise = (f64::from(*rng) / f64::from(u32::MAX)) * 2.0 - 1.0;
            let v = if low {
                0.9 * phase.sin() * (-t / 0.08).exp()
            } else {
                0.3 * noise * (-t / 0.02).exp()
            };
            b[start + i] += v as f32;
        }
    }

    /// Legacy regression loop: four bars of kick/hat eighths plus one triad per bar.
    pub(crate) fn test_loop(
        bpm: f64,
        chords: &[[i32; 3]; 4],
        cents: f64,
        swing: f64,
    ) -> (Vec<f32>, Vec<f64>) {
        let spb = 60.0 / bpm;
        let lead = 0.02;
        let mut b = vec![0.0f32; (RATE * (lead + 16.0 * spb + 0.3)) as usize];
        let mut hits = Vec::new();
        let mut rng = 3u32;
        for (bar, chord) in chords.iter().enumerate() {
            for eighth in 0..8 {
                let at = lead
                    + (bar as f64 * 4.0
                        + eighth as f64 * 0.5
                        + if eighth % 2 == 1 { swing } else { 0.0 })
                        * spb;
                add_hit(&mut b, at, eighth % 4 == 0, &mut rng);
                hits.push(at);
            }
            for &note in chord {
                add_tone(
                    &mut b,
                    lead + bar as f64 * 4.0 * spb,
                    3.8 * spb,
                    hz(note, cents),
                    0.12,
                );
            }
        }
        (b, hits)
    }

    pub(crate) const A_MINOR: [[i32; 3]; 4] =
        [[57, 60, 64], [53, 57, 60], [55, 59, 62], [57, 60, 64]];
    pub(crate) const C_MINOR: [[i32; 3]; 4] =
        [[60, 63, 67], [56, 60, 63], [58, 62, 65], [60, 63, 67]];

    /// A house bed of `bars` bars: a kick on every beat, a clap on two and four,
    /// one triad per bar (A minor, F, C, G) and a lead that plays another note on every beat, cut
    /// `cut_beats` beats in. Its bar lines are at `0.02 + (4 m - cut_beats)` beats.
    fn house_bed(bpm: f64, bars: usize, cut_beats: usize) -> Vec<f32> {
        house_bed_with(bpm, bars, cut_beats, false)
    }

    /// [`house_bed`], or with `backbeat_only` a hip-hop style bed: no kick on one and three, a
    /// heavy snare (sub and noise together) on two and four, so the low band marks the backbeat.
    fn house_bed_with(bpm: f64, bars: usize, cut_beats: usize, backbeat_only: bool) -> Vec<f32> {
        let spb = 60.0 / bpm;
        let chords = [[57, 60, 64], [53, 57, 60], [48, 52, 55], [55, 59, 62]];
        let mut b = vec![0.0f32; (RATE * (0.02 + (bars * 4) as f64 * spb + 0.3)) as usize];
        let mut rng = 11u32;
        let mut notes = 7u32;
        for beat in 0..bars * 4 {
            let at = 0.02 + beat as f64 * spb;
            let backbeat = beat % 4 == 1 || beat % 4 == 3;
            if backbeat || !backbeat_only {
                add_hit(&mut b, at, true, &mut rng);
            }
            if backbeat {
                for k in 0..3 {
                    add_hit(&mut b, at + 0.006 * f64::from(k), false, &mut rng);
                    add_hit(&mut b, at + 0.006 * f64::from(k) + 0.002, false, &mut rng);
                }
            }
            // A lead that plays another note on every beat, not tied to the bar.
            notes = notes.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            add_tone(
                &mut b,
                at,
                0.9 * spb,
                hz(72 + i32::try_from((notes >> 16) % 12).unwrap_or(0), 0.0),
                0.04,
            );
        }
        for bar in 0..bars {
            for &note in &chords[bar % 4] {
                add_tone(
                    &mut b,
                    0.02 + (bar * 4) as f64 * spb,
                    3.9 * spb,
                    hz(note, 0.0),
                    0.12,
                );
            }
        }
        let cut = ((cut_beats as f64 * spb) * RATE) as usize;
        b.split_off(cut)
    }

    /// Distance in beats from the analysis' first bar line to the nearest true bar line of a bed
    /// cut `cut_beats` beats in.
    fn downbeat_error(a: &Analysis, cut_beats: usize) -> f64 {
        let spb = 60.0 / a.tempo_bpm;
        let offset = (a.beats[a.downbeat_phase] - (0.02 - cut_beats as f64 * spb)) / spb;
        (offset + 2.0).rem_euclid(4.0) - 2.0
    }

    #[test]
    fn a_house_bed_gets_its_bar_line_wherever_it_is_cut() {
        // Kicks score every beat alike and the clap backbeat scores phases 0 and 2 alike: only
        // the chord change can tell them apart, and a lead that moves on every beat hides it from
        // a beat-by-beat comparison. Every cut (bar line on phase 0, 1, 2 and 3) must be read to
        // within a 16th, so the fix is no bias towards one phase.
        let mut wrong = Vec::new();
        for bpm in [96.0, 108.0] {
            for cut in 0..4 {
                let a = analyse_mono(&house_bed(bpm, 8, cut), RATE, 0.0);
                let error = downbeat_error(&a, cut);
                if (a.tempo_bpm - bpm).abs() > 1.5 || error.abs() > 0.25 {
                    wrong.push(format!(
                        "{bpm} bpm cut {cut}: tempo {:.1}, bar line {error:+.2} beats off, phase {} scores {:.2?}",
                        a.tempo_bpm, a.downbeat_phase, a.downbeat_scores
                    ));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{}",
            wrong.join(
                "
"
            )
        );
    }

    #[test]
    fn a_house_loop_above_115_keeps_its_beat() {
        // Kick on every beat, clap on two and four: the clap makes every other beat the louder
        // one, which is the backbeat of the loop, not a beat twice as long (a house loop at 123
        // read at 61.5, so it was sped up to double the bed).
        let mut wrong = Vec::new();
        for bpm in [123.0, 128.0] {
            let x = house_bed(bpm, 8, 0);
            let a = analyse_mono(&x, RATE, 0.0);
            if (a.tempo_bpm - bpm).abs() > 1.5 {
                wrong.push(format!("{bpm} bpm: read {:.1}", a.tempo_bpm));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("; "));
    }

    #[test]
    fn a_loop_with_the_sub_on_the_snare_still_gets_its_bar_line() {
        // Drums alone, as in the Rock and Hiphop loops of the library: the low band marks beats
        // two and four, so the kick rule alone reads the bar line one beat off.
        let mut wrong = Vec::new();
        for bpm in [92.0, 99.0] {
            for cut in 0..4 {
                let a = analyse_mono(&house_bed_with(bpm, 8, cut, true), RATE, 0.0);
                let error = downbeat_error(&a, cut);
                if (a.tempo_bpm - bpm).abs() > 1.5 || error.abs() > 0.25 {
                    wrong.push(format!(
                        "{bpm} bpm cut {cut}: tempo {:.1}, bar line {error:+.2} beats off, scores {:.2?}",
                        a.tempo_bpm, a.downbeat_scores
                    ));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{}",
            wrong.join(
                "
"
            )
        );
    }

    #[test]
    fn reference_loop_tempo_onsets_and_groove() {
        let (x, hits) = test_loop(96.0, &A_MINOR, 20.0, 0.08);
        let a = analyse_mono(&x, RATE, 0.0);
        assert!((a.tempo_bpm - 96.0).abs() < 1.0, "tempo {}", a.tempo_bpm);
        assert!(a.has_reliable_beats());
        let (mut found, mut error) = (0usize, 0.0f64);
        for h in &hits {
            if let Some(o) = a.onsets.iter().find(|&&o| (o - h).abs() < 0.03) {
                error += (o - h).abs();
                found += 1;
            }
        }
        assert!(found + 1 >= hits.len(), "found {found} of {}", hits.len());
        let mean_error = error / found.max(1) as f64;
        assert!(mean_error < 0.002, "mean onset error {mean_error}");
        // The off-beats are late: as swing, as groove or as both.
        let late = a.swing.map_or(0.0, |s| s - 0.5) + a.groove_offset_beats[2];
        assert!(
            late > 0.05 && a.groove_offset_beats[0].abs() < 0.02,
            "groove slot0 {} slot2 {late} phase {}",
            a.groove_offset_beats[0],
            a.downbeat_phase
        );
        assert!(
            (a.tuning_cents - 20.0).abs() < 2.0,
            "tuning {}",
            a.tuning_cents
        );
        assert!(a.key_root == 9 && a.key_minor, "key {}", a.key_name());
        assert!(
            a.is_tonal(),
            "tonal {} perc {}",
            a.tonal_strength,
            a.percussive_ratio
        );
        let names: Vec<String> = a.bar_chords.iter().map(Chord::name).collect();
        assert!(
            names.len() >= 4 && names[..4] == ["Am", "F", "G", "Am"],
            "chords {names:?}"
        );
        // Beats cover the clip and are ascending.
        assert!(a.beats.windows(2).all(|w| w[1] > w[0]));
        assert!(a.beats[0] < 0.1 && a.beats[a.beats.len() - 1] > a.length_seconds - 0.7);
    }

    #[test]
    fn target_loop_tempo_and_hint() {
        let (x, _) = test_loop(110.0, &C_MINOR, -10.0, 0.0);
        let a = analyse_mono(&x, RATE, 0.0);
        assert!((a.tempo_bpm - 110.0).abs() < 1.0, "tempo {}", a.tempo_bpm);
        assert!(
            (a.tuning_cents + 10.0).abs() < 2.0,
            "tuning {}",
            a.tuning_cents
        );
        assert!(a.key_root == 0 && a.key_minor, "key {}", a.key_name());
        // A hint at the reference tempo keeps the octave of the clip's own tempo.
        let hinted = analyse(&[&x, &x], RATE, 96.0);
        assert!(
            (hinted.tempo_bpm - 110.0).abs() < 1.0,
            "hinted tempo {}",
            hinted.tempo_bpm
        );
    }

    #[test]
    fn detected_tempos_fold_to_the_reference_octave() {
        // Read at half tempo against a 120 reference: 65 is really 130.
        assert!((fold_tempo(65.0, 120.0) - 130.0).abs() < 1e-9);
        assert!((fold_tempo(240.0, 120.0) - 120.0).abs() < 1e-9);
        assert!((fold_tempo(70.0, 140.0) - 140.0).abs() < 1e-9);
        // A real 90 against 120 stays 90 (no three-quarter fold).
        assert!((fold_tempo(90.0, 120.0) - 90.0).abs() < 1e-9);
        // Halfway in octaves (85 is about 0.5 octave from 120 and from 60): the smaller.
        assert!((tempo_fold_factor(120.0 / 2f64.sqrt(), 120.0) - 1.0).abs() < 1e-9);
        // Nothing to fold against.
        assert!((fold_tempo(65.0, 0.0) - 65.0).abs() < 1e-9);
        assert!((fold_tempo(f64::NAN, 120.0)).is_nan());
    }

    #[test]
    fn empty_inputs() {
        assert!(analyse_mono(&[0.5; 1000], 0.0, 0.0).is_empty());
        let short = analyse_mono(&[0.5; 1000], RATE, 0.0);
        assert!(short.is_empty() && (short.length_seconds - 1000.0 / RATE).abs() < 1e-12);
        assert!(analyse_mono(&vec![0.0; 48_000], RATE, 0.0).is_empty());
        assert!(analyse(&[], RATE, 0.0).is_empty());
    }

    #[test]
    fn beat_time_conversions() {
        let beats = [1.0, 1.5, 2.0, 2.5, 3.0, 3.6];
        assert!((time_at_beat(&beats, 1.5) - 1.75).abs() < 1e-12);
        assert!((beat_at_time(&beats, 1.75) - 1.5).abs() < 1e-12);
        // Extrapolation with the mean period of the first / last four beats.
        assert!(time_at_beat(&beats, -2.0).abs() < 1e-12);
        let tail = (3.6 - 1.5) / 4.0;
        assert!((time_at_beat(&beats, 7.0) - (3.6 + 2.0 * tail)).abs() < 1e-12);
        for v in [-1.3, 0.0, 2.2, 4.9, 6.5] {
            assert!((beat_at_time(&beats, time_at_beat(&beats, v)) - v).abs() < 1e-9);
        }
        assert!((time_at_beat(&[], 3.0) - 1.5).abs() < 1e-12);
        assert!((beat_at_time(&[2.0], 3.0) - 2.0).abs() < 1e-12);
        assert_eq!(frame_size_for(0.046 * RATE), 2048);
        assert_eq!(frame_size_for(10.0), 256);
    }
}
