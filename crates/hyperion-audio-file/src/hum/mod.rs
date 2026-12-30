//! Hum / sing to MIDI core (offline analysis): a continuous pitch track (YIN with parabolic
//! refinement, 5 ms hop) is cut into notes by pitch plateaus and re-attacks, so vibrato does not
//! chop a note and a glide does not become a staircase. Per note it measures vibrato (rate, depth,
//! onset), glides and scoops, legato vs detached articulation, the slow pitch-bend curve, the
//! dynamics (attack level -> velocity, level envelope -> pressure) and brightness (timbre).
//!
//! Matches HyperION 1.x behaviour: the expressive detector uses the same constants and decision
//! rules, so the same sung line gives the same notes. It produces plain
//! data; mapping notes to MIDI clips (beats, MPE curves) belongs to the MIDI/app layer.
//!
//! Everything runs on a worker thread. Index arithmetic below is bounded by the frame count (a
//! few hundred thousand at most), so the integer casts are lossless.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    clippy::needless_range_loop
)]

pub mod beatbox;
mod scale;

use std::sync::atomic::{AtomicBool, Ordering};

pub use scale::{key_root, scale_steps, snap_to_scale};

/// Analysis frame (one per hop).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    /// MIDI note number with cents; NaN = unvoiced.
    pub pitch: f32,
    /// RMS over a 32 ms window (voicing).
    pub rms: f32,
    /// RMS over a 10 ms window (attacks, dynamics).
    pub level: f32,
    /// `1 - YIN minimum` (1 = perfectly periodic).
    pub clarity: f32,
    /// Harmonic weight (>= 1); 0 when unvoiced.
    pub brightness: f32,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            pitch: f32::NAN,
            rms: 0.0,
            level: 0.0,
            clarity: 0.0,
            brightness: 0.0,
        }
    }
}

/// `(normalized time 0..=1, value)` points.
pub type Curve = Vec<(f32, f32)>;

/// One detected note.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectedNote {
    /// Start in seconds of the analysed audio.
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// Median pitch with cents.
    pub pitch: f32,
    /// Rounded MIDI note.
    pub midi: i32,
    /// Attack RMS (linear).
    pub level: f32,
    /// Velocity (1..=127) from the attack level relative to the loudest note.
    pub velocity: i32,
    /// Tied to the previous note on one breath (no gap, no re-attack).
    pub legato: bool,
    /// Started by a new attack inside a voiced line.
    pub reattack: bool,
    /// Semitones from the written pitch where the glide starts.
    pub glide_from: f32,
    /// Glide duration in seconds (0 = none).
    pub glide_seconds: f64,
    /// The glide comes from the previous note (portamento); otherwise it is a scoop.
    pub glide_from_previous: bool,
    /// Vibrato rate in Hz (0 = none).
    pub vibrato_rate_hz: f32,
    /// Vibrato depth in cents.
    pub vibrato_depth_cents: f32,
    /// Seconds before the vibrato sets in.
    pub vibrato_delay_seconds: f64,
    /// Vibrato depth envelope (cents).
    pub vibrato_envelope: Curve,
    /// Semitones from the note's own centre, vibrato removed.
    pub bend: Curve,
    /// Level envelope 0..=1 (MPE pressure).
    pub pressure: Curve,
    /// Brightness -1..=1 (MPE timbre).
    pub timbre: Curve,
    /// Constant pressure (-2 = none).
    pub static_pressure: f32,
    /// Constant timbre (-2 = none).
    pub static_timbre: f32,
}

impl Default for DetectedNote {
    fn default() -> Self {
        Self {
            start: 0.0,
            end: 0.0,
            pitch: 60.0,
            midi: 60,
            level: 0.0,
            velocity: 100,
            legato: false,
            reattack: false,
            glide_from: 0.0,
            glide_seconds: 0.0,
            glide_from_previous: false,
            vibrato_rate_hz: 0.0,
            vibrato_depth_cents: 0.0,
            vibrato_delay_seconds: 0.0,
            vibrato_envelope: Vec::new(),
            bend: Vec::new(),
            pressure: Vec::new(),
            timbre: Vec::new(),
            static_pressure: -2.0,
            static_timbre: -2.0,
        }
    }
}

impl DetectedNote {
    /// `true` if a vibrato was measured.
    pub fn has_vibrato(&self) -> bool {
        self.vibrato_rate_hz > 0.0 && self.vibrato_depth_cents > 1.0
    }

    /// `true` if the note glides in from another pitch.
    pub fn has_glide(&self) -> bool {
        self.glide_seconds > 0.0 && self.glide_from.abs() > 0.05
    }
}

/// Detector settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    /// Voicing: 0 strict .. 1 also weak/breathy frames.
    pub sensitivity: f32,
    /// Shortest note in seconds.
    pub min_note_seconds: f64,
    /// Hop in seconds; 0 = 5 ms (10 ms for sources longer than 90 s).
    pub hop_seconds: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sensitivity: 0.5,
            min_note_seconds: 0.08,
            hop_seconds: 0.0,
        }
    }
}

/// Result of [`analyse`].
#[derive(Debug, Clone, Default)]
pub struct Analysis {
    /// Per-hop frames.
    pub frames: Vec<Frame>,
    /// Hop in seconds.
    pub hop_seconds: f64,
    /// Sample rate of the analysed audio.
    pub rate: f64,
    /// Detected notes, ordered by start.
    pub notes: Vec<DetectedNote>,
    /// The analysis was cancelled (frames and notes are empty).
    pub cancelled: bool,
}

fn is_voiced(p: f32) -> bool {
    p.is_finite()
}

fn cancelled(token: Option<&AtomicBool>) -> bool {
    token.is_some_and(|t| t.load(Ordering::Relaxed))
}

fn gain_to_db(g: f32, floor: f32) -> f32 {
    if g > 0.0 {
        (20.0 * g.log10()).max(floor)
    } else {
        floor
    }
}

/// Centred moving average of `values` over `half` frames each side inside `[first, last)`; NaN
/// frames are skipped, edge windows shrink. Only `out[first..last]` is written.
fn smooth(values: &[f32], first: usize, last: usize, half: usize, out: &mut Vec<f32>) {
    if out.len() < values.len() {
        out.resize(values.len(), f32::NAN);
    }
    let first = first.min(values.len());
    let last = last.clamp(first, values.len());
    let (mut sum, mut count) = (0.0f64, 0i64);
    let (mut from, mut to) = (first, first);
    for i in first..last {
        let want_from = first.max(i.saturating_sub(half));
        let want_to = last.min(i + half + 1);
        while to < want_to {
            if is_voiced(values[to]) {
                sum += f64::from(values[to]);
                count += 1;
            }
            to += 1;
        }
        while from < want_from {
            if is_voiced(values[from]) {
                sum -= f64::from(values[from]);
                count -= 1;
            }
            from += 1;
        }
        out[i] = if count > 0 {
            (sum / count as f64) as f32
        } else {
            f32::NAN
        };
    }
}

fn median(values: &[f32]) -> f32 {
    let mut v: Vec<f32> = values.iter().copied().filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return f32::NAN;
    }
    v.sort_by(f32::total_cmp);
    if v.len() % 2 == 1 {
        v[v.len() / 2]
    } else {
        0.5 * (v[v.len() / 2 - 1] + v[v.len() / 2])
    }
}

/// Gain of a centred N-frame moving average for a sine of `hz`.
fn moving_average_gain(hz: f64, frames: usize, hop: f64) -> f64 {
    let x = std::f64::consts::PI * hz * hop;
    if frames <= 1 || x.sin().abs() < 1.0e-9 {
        return 1.0;
    }
    (x * frames as f64).sin() / (frames as f64 * x.sin())
}

/// Ramer-Douglas-Peucker on a sampled curve, at most `max_points` points.
fn simplify(curve: &[(f32, f32)], tolerance: f32, max_points: usize) -> Curve {
    if curve.len() <= 2 {
        return curve.to_vec();
    }
    let interp = |a: (f32, f32), b: (f32, f32), t: f32| {
        let span = b.0 - a.0;
        let w = if span > 0.0 { (t - a.0) / span } else { 0.0 };
        a.1 + (b.1 - a.1) * w
    };
    let mut keep = vec![false; curve.len()];
    keep[0] = true;
    keep[curve.len() - 1] = true;
    let mut stack = vec![(0usize, curve.len() - 1)];
    while let Some((a, b)) = stack.pop() {
        let (mut worst, mut at) = (0.0f32, a);
        for i in a + 1..b {
            let err = (curve[i].1 - interp(curve[a], curve[b], curve[i].0)).abs();
            if err > worst {
                worst = err;
                at = i;
            }
        }
        if worst > tolerance {
            keep[at] = true;
            stack.push((a, at));
            stack.push((at, b));
        }
    }
    let mut out: Curve = curve
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(p, _)| *p)
        .collect();
    while out.len() > max_points {
        let (mut victim, mut best) = (1usize, f32::MAX);
        for i in 1..out.len() - 1 {
            let err = (out[i].1 - interp(out[i - 1], out[i + 1], out[i].0)).abs();
            if err < best {
                best = err;
                victim = i;
            }
        }
        out.remove(victim);
    }
    out
}

/// Pitch, level, clarity and brightness per hop. `x` should be around 8-16 kHz (see [`reduce`]);
/// works on any rate >= 4 kHz. Returns no frames when cancelled.
pub fn track(
    x: &[f32],
    rate: f64,
    settings: &Settings,
    hop: f64,
    cancel: Option<&AtomicBool>,
) -> Vec<Frame> {
    if x.is_empty() || rate < 4000.0 || hop <= 0.0 {
        return Vec::new();
    }
    let window = ((rate * 0.032).round() as usize).max(64);
    let min_lag = ((rate / 2000.0).floor() as usize).max(2);
    let max_lag = ((rate / 55.0).ceil() as usize).max(min_lag + 4);
    let span = window + max_lag;
    let hop_samples = ((rate * hop).round() as usize).max(1);
    let threshold = 0.10 + 0.15 * settings.sensitivity.clamp(0.0, 1.0);
    let mut frame = vec![0.0f32; span];
    let mut difference = vec![0.0f32; max_lag + 2];
    let total = x.len() as i64;
    let mut frames: Vec<Frame> = Vec::with_capacity(x.len() / hop_samples + 1);
    let mut centre = 0i64;
    while centre < total {
        if frames.len() & 63 == 0 && cancelled(cancel) {
            return Vec::new();
        }
        let first = centre - (span / 2) as i64;
        for (i, slot) in frame.iter_mut().enumerate() {
            let at = first + i as i64;
            let v = if at >= 0 && at < total {
                x[at as usize]
            } else {
                0.0
            };
            *slot = if v.is_finite() { v } else { 0.0 };
        }
        let mut f = Frame::default();
        let (mut energy, mut diff_energy) = (0.0f64, 0.0f64);
        let analysed_from = max_lag / 2;
        for i in analysed_from..analysed_from + window {
            energy += f64::from(frame[i]) * f64::from(frame[i]);
            let d = f64::from(frame[i + 1]) - f64::from(frame[i]);
            diff_energy += d * d;
        }
        f.rms = (energy / window as f64).sqrt() as f32;
        {
            let short_half = ((rate * 0.005).round() as usize).max(4);
            let mut short_energy = 0.0f64;
            for i in span / 2 - short_half..span / 2 + short_half {
                short_energy += f64::from(frame[i]) * f64::from(frame[i]);
            }
            f.level = (short_energy / (2 * short_half) as f64).sqrt() as f32;
        }
        if f.rms > 1.0e-4 {
            let mut cumulative = 0.0f64;
            difference[0] = 1.0;
            for lag in 1..=max_lag {
                let mut sum = 0.0f64;
                for i in 0..window {
                    let d = frame[i] - frame[i + lag];
                    sum += f64::from(d) * f64::from(d);
                }
                cumulative += sum;
                difference[lag] = if cumulative > 1.0e-12 {
                    (sum * lag as f64 / cumulative) as f32
                } else {
                    1.0
                };
            }
            let mut candidate: Option<usize> = None;
            let mut lag = min_lag;
            while lag < max_lag {
                if difference[lag] < threshold {
                    while lag + 1 < max_lag && difference[lag + 1] < difference[lag] {
                        lag += 1;
                    }
                    candidate = Some(lag);
                    break;
                }
                lag += 1;
            }
            if candidate.is_none() {
                // No dip under the threshold: the global minimum still counts as a weak voiced
                // frame when it is clearly periodic.
                let mut best = min_lag;
                for lag in min_lag..max_lag {
                    if difference[lag] < difference[best] {
                        best = lag;
                    }
                }
                if difference[best] < threshold + 0.12 {
                    candidate = Some(best);
                }
            }
            if let Some(c) = candidate {
                let mut period = c as f64;
                if c > 1 && c < max_lag {
                    let (a, b, cc) = (
                        f64::from(difference[c - 1]),
                        f64::from(difference[c]),
                        f64::from(difference[c + 1]),
                    );
                    let denominator = a - 2.0 * b + cc;
                    if denominator.abs() > 1.0e-9 {
                        period += (0.5 * (a - cc) / denominator).clamp(-0.5, 0.5);
                    }
                }
                let hz = rate / period;
                let midi = 69.0 + 12.0 * (hz / 440.0).log2();
                if midi.is_finite() && (24.0..=108.0).contains(&midi) {
                    f.pitch = midi as f32;
                    f.clarity = (1.0 - difference[c]).clamp(0.0, 1.0);
                    let omega = std::f64::consts::TAU * hz / rate;
                    let harmonic = if energy > 1.0e-12 {
                        diff_energy / energy
                    } else {
                        0.0
                    };
                    f.brightness = (harmonic.max(0.0) / (omega * omega).max(1.0e-9)).sqrt() as f32;
                }
            }
        }
        frames.push(f);
        centre += hop_samples as i64;
    }
    // Octave slips: a frame far from the median of its voiced neighbours moves by whole octaves
    // toward it.
    let pitches: Vec<f32> = frames.iter().map(|f| f.pitch).collect();
    let mut around: Vec<f32> = Vec::new();
    for i in 0..frames.len() {
        if !is_voiced(pitches[i]) {
            continue;
        }
        around.clear();
        for p in &pitches[i.saturating_sub(4)..frames.len().min(i + 5)] {
            if is_voiced(*p) {
                around.push(*p);
            }
        }
        if around.len() < 5 {
            continue;
        }
        let c = median(&around);
        let mut p = frames[i].pitch;
        while p - c > 8.0 {
            p -= 12.0;
        }
        while c - p > 8.0 {
            p += 12.0;
        }
        frames[i].pitch = p;
    }
    frames
}

#[derive(Clone, Copy)]
struct Unit {
    first: usize,
    last: usize,
    reattack: bool,
}

#[derive(Clone, Copy)]
struct Plateau {
    first: usize,
    last: usize,
    pitch: f32,
}

/// Frames -> notes with articulation and expression.
#[allow(clippy::too_many_lines)]
pub fn segment(frames: &[Frame], hop: f64, settings: &Settings) -> Vec<DetectedNote> {
    let mut notes: Vec<DetectedNote> = Vec::new();
    let count = frames.len();
    if count < 4 || hop <= 0.0 {
        return notes;
    }
    let frames_for = |seconds: f64| ((seconds / hop).round() as usize).max(1);

    // Voicing gate relative to the loudest voiced frame.
    let loudest = frames
        .iter()
        .filter(|f| is_voiced(f.pitch))
        .fold(0.0f32, |m, f| m.max(f.rms));
    if loudest <= 0.0 {
        return notes;
    }
    let sens = settings.sensitivity.clamp(0.0, 1.0);
    let gate_db = -32.0 + (-48.0 - -32.0) * sens;
    let gate = (loudest * 10f32.powf(gate_db / 20.0)).max(0.0005);
    let mut pitch = vec![f32::NAN; count];
    let mut level_db = vec![0.0f32; count];
    let mut voiced = vec![false; count];
    for i in 0..count {
        voiced[i] = is_voiced(frames[i].pitch) && frames[i].rms >= gate;
        if voiced[i] {
            pitch[i] = frames[i].pitch;
        }
        level_db[i] = gain_to_db(frames[i].level, -100.0);
    }
    // Bridge short unvoiced gaps (consonants, a dropped frame) inside a line.
    let bridge = frames_for(0.030);
    let mut i = 0;
    while i < count {
        if voiced[i] {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < count && !voiced[j] {
            j += 1;
        }
        // The line goes on; its pitch there stays unknown (no invented glide).
        if i > 0 && j < count && j - i <= bridge {
            for v in &mut voiced[i..j] {
                *v = true;
            }
        }
        i = j;
    }

    let min_note = frames_for(settings.min_note_seconds.clamp(0.03, 2.0));
    let plateau_min = frames_for(0.040);
    let smooth_wide = frames_for(0.075);
    let smooth_narrow = frames_for(0.030);
    let attack_window = frames_for(0.080);

    // Cut voiced runs at re-attacks: a level dip of 6 dB with a 6 dB rise after it.
    let mut units: Vec<Unit> = Vec::new();
    let mut i = 0;
    while i < count {
        if !voiced[i] {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < count && voiced[j] {
            j += 1;
        }
        let mut unit_start = i;
        let reach = frames_for(0.080);
        let mut last_split = i;
        let k_first = i + plateau_min;
        if j > plateau_min {
            for k in k_first..j - plateau_min {
                let here = level_db[k];
                // A coarse hop puts `k` within two frames of either end.
                let around = k.saturating_sub(2)..=(k + 2).min(count - 1);
                if level_db[around].iter().any(|&level| level < here) {
                    continue;
                }
                let (mut before, mut after) = (here, here);
                for d in 1..=reach {
                    if k >= i + d {
                        before = before.max(level_db[k - d]);
                    }
                    if k + d < j {
                        after = after.max(level_db[k + d]);
                    }
                }
                if before - here >= 6.0
                    && after - here >= 6.0
                    && k - last_split >= frames_for(0.060)
                {
                    units.push(Unit {
                        first: unit_start,
                        last: k,
                        reattack: unit_start != i,
                    });
                    unit_start = k;
                    last_split = k;
                }
            }
        }
        units.push(Unit {
            first: unit_start,
            last: j,
            reattack: unit_start != i,
        });
        i = j;
    }

    // Work buffers sized once; each unit / note writes only its own range.
    let mut wide = vec![f32::NAN; count];
    let mut narrow = vec![f32::NAN; count];
    let mut centre = vec![f32::NAN; count];
    let mut stable = vec![false; count];
    for unit in &units {
        if unit.last - unit.first < min_note {
            continue;
        }
        smooth(&pitch, unit.first, unit.last, smooth_wide, &mut wide);
        smooth(&pitch, unit.first, unit.last, smooth_narrow, &mut narrow);
        // Plateaus: where the centre line is steady.
        let d = frames_for(0.010);
        for k in unit.first..unit.last {
            stable[k] = false;
            let a = unit.first.max(k.saturating_sub(d));
            let b = (unit.last - 1).min(k + d);
            if b <= a || !is_voiced(wide[a]) || !is_voiced(wide[b]) {
                continue;
            }
            let slope = f64::from(wide[b] - wide[a]) / ((b - a) as f64 * hop);
            stable[k] = slope.abs() < 5.0;
        }
        let mut plateaus: Vec<Plateau> = Vec::new();
        let mut k = unit.first;
        while k < unit.last {
            if !stable[k] {
                k += 1;
                continue;
            }
            let mut e = k;
            while e < unit.last && stable[e] {
                e += 1;
            }
            if e - k >= plateau_min {
                let p = median(&pitch[k..e]);
                match plateaus.last_mut() {
                    Some(last) if (last.pitch - p).abs() < 0.5 => {
                        // Same note after a wobble: one plateau.
                        last.pitch = median(&pitch[last.first..e]);
                        last.last = e;
                    }
                    _ => plateaus.push(Plateau {
                        first: k,
                        last: e,
                        pitch: p,
                    }),
                }
            }
            k = e;
        }
        if plateaus.is_empty() {
            plateaus.push(Plateau {
                first: unit.first,
                last: unit.last,
                pitch: median(&pitch[unit.first..unit.last]),
            });
        }

        // Boundaries between plateaus: glide or jump.
        let mut starts: Vec<usize> = vec![unit.first];
        let mut glide_seconds: Vec<f64> = vec![0.0];
        for p in 1..plateaus.len() {
            let (previous, next) = (plateaus[p - 1], plateaus[p]);
            let (from, to) = (previous.pitch, next.pitch);
            let mut crossing = previous.last;
            for k in previous.first..next.last {
                if is_voiced(narrow[k]) && (narrow[k] - to).abs() < (narrow[k] - from).abs() {
                    crossing = k;
                    break;
                }
            }
            crossing = crossing.clamp(previous.first + 1, next.last - 1);
            // Glide speed from the raw pitch in the middle of the move: a line fitted to the
            // frames between the two notes, 25 % in from each. Duration = interval / slope.
            let interval = f64::from((to - from).abs());
            let low_edge = from.min(to) + (0.25 * interval) as f32;
            let high_edge = from.max(to) - (0.25 * interval) as f32;
            let search_from = previous.first.max(crossing.saturating_sub(frames_for(0.4)));
            let search_to = next.last.min(crossing + frames_for(0.4));
            let (mut sum_t, mut sum_p, mut sum_tt, mut sum_tp) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
            let mut inside = 0i64;
            for k in search_from..search_to {
                let value = pitch[k];
                if !is_voiced(value) || value < low_edge || value > high_edge {
                    continue;
                }
                let t = (k as f64 - crossing as f64) * hop;
                let v = f64::from(value);
                sum_t += t;
                sum_p += v;
                sum_tt += t * t;
                sum_tp += t * v;
                inside += 1;
            }
            let (mut glide, mut split) = (0.0f64, crossing as f64);
            if inside >= 3 && interval >= 0.8 {
                let n = inside as f64;
                let denominator = n * sum_tt - sum_t * sum_t;
                let slope = if denominator > 1.0e-12 {
                    (n * sum_tp - sum_t * sum_p) / denominator
                } else {
                    0.0
                };
                if slope.abs() > 1.0e-6 {
                    glide = interval / slope.abs();
                    // Where the fitted line crosses the midpoint between the notes.
                    let intercept = (sum_p - slope * sum_t) / n;
                    split =
                        crossing as f64 + ((0.5 * f64::from(from + to) - intercept) / slope) / hop;
                }
            }
            split = split.clamp(previous.first as f64 + 1.0, next.last as f64 - 1.0);
            let back = *starts.last().unwrap_or(&unit.first);
            // The YIN window smears a jump over ~30 ms: anything that fast is a jump.
            if (0.045..=2.0).contains(&glide) {
                let lo = back + min_note / 2 + 1;
                let hi = next.last - 1;
                let start = ((split - 0.5 * glide / hop).round() as i64)
                    .clamp(lo.min(hi) as i64, hi as i64) as usize;
                starts.push(start);
                glide_seconds.push(glide.min((next.last - start) as f64 * hop * 0.8));
            } else {
                let lo = back + 1;
                let hi = next.last - 1;
                starts.push((split.round() as i64).clamp(lo.min(hi) as i64, hi as i64) as usize);
                glide_seconds.push(0.0);
            }
        }

        for p in 0..plateaus.len() {
            let first = starts[p];
            let last = if p + 1 < plateaus.len() {
                starts[p + 1]
            } else {
                unit.last
            };
            if last < first + (min_note / 2).max(2) {
                continue;
            }
            let mut note = DetectedNote {
                start: ((first as f64 - 0.5) * hop).max(0.0),
                end: (last as f64 - 0.5) * hop,
                pitch: plateaus[p].pitch,
                ..DetectedNote::default()
            };
            note.midi = (note.pitch.round() as i32).clamp(0, 127);
            note.reattack = p == 0 && unit.reattack;
            note.legato = p > 0;
            if p > 0 && glide_seconds[p] > 0.0 {
                note.glide_from = plateaus[p - 1].pitch - note.pitch;
                note.glide_seconds = glide_seconds[p];
                note.glide_from_previous = true;
            }
            let glide_frames = (note.glide_seconds / hop).round() as usize;

            // Scoop into the first note of a unit.
            if p == 0 {
                // Raw pitch: the first voiced frames, and where it settles (within 30 cents for
                // 20 ms).
                let mut opening: Vec<f32> = Vec::new();
                for k in first..last {
                    if opening.len() >= 3 {
                        break;
                    }
                    if is_voiced(pitch[k]) {
                        opening.push(pitch[k]);
                    }
                }
                let start_pitch = if opening.is_empty() {
                    note.pitch
                } else {
                    median(&opening)
                };
                let hold = frames_for(0.020);
                let (mut settle, mut run) = (last, 0usize);
                for k in first..last {
                    run = if is_voiced(pitch[k]) && (pitch[k] - note.pitch).abs() <= 0.3 {
                        run + 1
                    } else {
                        0
                    };
                    if run >= hold {
                        settle = k + 1 - hold;
                        break;
                    }
                }
                // The YIN window reaches ~16 ms past the true settle point.
                let approach = (settle as f64 - first as f64) * hop - 0.016;
                if approach >= 0.035 && (start_pitch - note.pitch).abs() >= 0.5 && settle < last {
                    note.glide_from = start_pitch - note.pitch;
                    note.glide_seconds = approach;
                }
            }
            let scoop_frames = if p == 0 {
                (note.glide_seconds / hop).round() as usize
            } else {
                glide_frames
            };
            let body_first = (last - 1).min(first + scoop_frames);

            // Attack level.
            let attack = frames[first..last.min(first + attack_window)]
                .iter()
                .fold(0.0f32, |m, f| m.max(f.rms));
            note.level = attack;

            let length = (note.end - note.start).max(hop);
            let note_start = note.start;
            let normalized = |k: usize| -> f32 {
                (((k as f64 - 0.5) * hop - note_start) / length).clamp(0.0, 1.0) as f32
            };

            // Vibrato: residual around a centre line that sees only this note.
            smooth(&pitch, body_first, last, smooth_wide, &mut centre);
            let mut vibrato_period_frames = 0.0f64;
            let v_first = body_first + smooth_wide;
            let v_last = last.saturating_sub(smooth_wide);
            if v_last > v_first && v_last - v_first >= frames_for(0.28) {
                let mut residual: Vec<f32> = (v_first..v_last)
                    .map(|k| {
                        if is_voiced(pitch[k]) && is_voiced(centre[k]) {
                            pitch[k] - centre[k]
                        } else {
                            0.0
                        }
                    })
                    .collect();
                let mean = residual.iter().sum::<f32>() / residual.len() as f32;
                let mut power = 0.0f64;
                for r in &mut residual {
                    *r -= mean;
                    power += f64::from(*r) * f64::from(*r);
                }
                let rms = (power / residual.len() as f64).sqrt();
                let min_lag = ((1.0 / (9.0 * hop)).floor() as usize).max(2);
                let max_lag = (residual.len() / 2).min((1.0 / (3.0 * hop)).ceil() as usize);
                if rms >= 0.06 && max_lag > min_lag + 2 {
                    let mut ac = vec![0.0f64; max_lag + 2];
                    for lag in min_lag - 1..=max_lag + 1 {
                        if lag >= residual.len() {
                            break;
                        }
                        let (mut sum, mut ea, mut eb) = (0.0f64, 0.0f64, 0.0f64);
                        for k in 0..residual.len() - lag {
                            let (a, b) = (f64::from(residual[k]), f64::from(residual[k + lag]));
                            sum += a * b;
                            ea += a * a;
                            eb += b * b;
                        }
                        ac[lag] = if ea > 0.0 && eb > 0.0 {
                            sum / (ea * eb).sqrt()
                        } else {
                            0.0
                        };
                    }
                    let mut best = min_lag;
                    for lag in min_lag..=max_lag {
                        if ac[lag] > ac[best] {
                            best = lag;
                        }
                    }
                    // The first peak close to the best one (not its multiple).
                    for lag in min_lag + 1..best {
                        if ac[lag] >= ac[lag - 1]
                            && ac[lag] >= ac[lag + 1]
                            && ac[lag] >= 0.88 * ac[best]
                        {
                            best = lag;
                            break;
                        }
                    }
                    if ac[best] >= 0.45 {
                        let mut period = best as f64;
                        let (a, b, c) = (ac[best - 1], ac[best], ac[best + 1]);
                        let denominator = a - 2.0 * b + c;
                        if denominator.abs() > 1.0e-9 {
                            period += (0.5 * (a - c) / denominator).clamp(-0.5, 0.5);
                        }
                        let hz = 1.0 / (period * hop);
                        let kept = 1.0 - moving_average_gain(hz, 2 * smooth_wide + 1, hop);
                        let yin_gain = ((std::f64::consts::PI * hz * 0.032).sin()
                            / (std::f64::consts::PI * hz * 0.032))
                            .abs()
                            .max(0.5);
                        let correction = 1.0 / (kept * yin_gain).max(0.4);
                        note.vibrato_rate_hz = hz as f32;
                        note.vibrato_depth_cents =
                            (rms * std::f64::consts::SQRT_2 * 100.0 * correction) as f32;
                        vibrato_period_frames = period;
                        // Envelope: amplitude per vibrato period.
                        let period_frames = (period.round() as usize).max(2);
                        let mut peak_depth = 0.0f32;
                        let mut envelope: Curve = Vec::new();
                        let mut k = 0;
                        while k + period_frames <= residual.len() {
                            let (mut high, mut low) = (-1.0e9f32, 1.0e9f32);
                            for q in k..k + period_frames {
                                high = high.max(residual[q]);
                                low = low.min(residual[q]);
                            }
                            let depth = (0.5 * f64::from(high - low) * 100.0 * correction) as f32;
                            envelope.push((normalized(v_first + k + period_frames / 2), depth));
                            peak_depth = peak_depth.max(depth);
                            k += period_frames;
                        }
                        // Onset delay: where the depth first reaches half its peak.
                        let (mut delay, mut onset_period) = (0.0f64, 0usize);
                        for (e, point) in envelope.iter().enumerate() {
                            if point.1 >= 0.5 * peak_depth {
                                delay = f64::from(point.0) * length;
                                onset_period = e;
                                break;
                            }
                        }
                        note.vibrato_delay_seconds = (delay - 0.15).max(0.0);
                        // Depth from where the vibrato is under way.
                        let from = onset_period * period_frames;
                        if from > 0 && from + period_frames * 2 <= residual.len() {
                            let part: f64 = residual[from..]
                                .iter()
                                .map(|r| f64::from(*r) * f64::from(*r))
                                .sum();
                            note.vibrato_depth_cents =
                                ((part / (residual.len() - from) as f64).sqrt()
                                    * std::f64::consts::SQRT_2
                                    * 100.0
                                    * correction) as f32;
                        }
                        // Scale the envelope so its mean equals the measured depth.
                        let sum: f64 = envelope[onset_period.min(envelope.len())..]
                            .iter()
                            .map(|p| f64::from(p.1))
                            .sum();
                        let scale = if sum > 0.0 {
                            (f64::from(note.vibrato_depth_cents)
                                * (envelope.len() - onset_period) as f64
                                / sum) as f32
                        } else {
                            1.0
                        };
                        for point in &mut envelope {
                            point.1 = (point.1 * scale).clamp(0.0, 300.0);
                        }
                        if !envelope.is_empty() {
                            let (front, back) = (envelope[0].1, envelope[envelope.len() - 1].1);
                            envelope.insert(0, (0.0, front));
                            envelope.push((1.0, back));
                        }
                        note.vibrato_envelope = simplify(&envelope, 6.0, 6);
                    }
                }
            }

            // Slow bend: the centre line around the note's own pitch. With a vibrato the average
            // spans exactly one period, which cancels it.
            {
                let lead = if p == 0 && note.glide_seconds <= 0.0 {
                    frames_for(0.030)
                } else {
                    0
                };
                let has_vib = vibrato_period_frames > 0.0;
                let edge = if has_vib {
                    ((vibrato_period_frames * 0.5).round() as usize).max(1)
                } else {
                    smooth_wide
                };
                smooth(&pitch, body_first + lead, last, edge, &mut centre);
                let mut bend: Curve = Vec::new();
                let (mut low, mut high) = (1.0e9f32, -1.0e9f32);
                let step = frames_for(0.030);
                let k_from = body_first + lead + if has_vib { edge } else { 0 };
                let k_to = last.saturating_sub(if has_vib { edge } else { 0 });
                let mut k = k_from;
                while k < k_to {
                    if is_voiced(centre[k]) {
                        let value = centre[k] - note.pitch;
                        bend.push((normalized(k), value));
                        low = low.min(value);
                        high = high.max(value);
                    }
                    k += step;
                }
                if bend.len() >= 3 && high - low >= 0.30 {
                    note.bend = simplify(&bend, 0.05, 12);
                }
            }

            // Pressure (level envelope) and timbre (brightness).
            {
                let peak = frames[first..last].iter().fold(0.0f32, |m, f| m.max(f.rms));
                let mut level: Curve = Vec::new();
                let mut bright: Curve = Vec::new();
                let (mut low_db, mut high_db) = (0.0f32, -100.0f32);
                let step = frames_for(0.030);
                let release = (first + 1).max(last.saturating_sub(frames_for(0.040)));
                let mut k = first;
                while k < last {
                    let ratio = if peak > 0.0 {
                        frames[k].rms / peak
                    } else {
                        0.0
                    };
                    level.push((normalized(k), ratio.clamp(0.0, 1.0)));
                    if k < release && k >= first + attack_window / 2 {
                        let db = gain_to_db(ratio, -60.0);
                        low_db = low_db.min(db);
                        high_db = high_db.max(db);
                    }
                    if frames[k].brightness > 0.0 && k >= first + attack_window / 2 && k < release {
                        bright.push((normalized(k), frames[k].brightness));
                    }
                    k += step;
                }
                if high_db - low_db >= 4.0 && level.len() >= 3 {
                    note.pressure = simplify(&level, 0.05, 10);
                }
                note.timbre = bright; // normalized against the whole take below
            }
            notes.push(note);
        }
    }
    notes.sort_by(|a, b| a.start.total_cmp(&b.start));

    // Velocity from the attack level relative to the loudest note.
    let loudest_attack = notes.iter().fold(0.0f32, |m, n| m.max(n.level));
    let brightness: Vec<f32> = notes
        .iter()
        .flat_map(|n| n.timbre.iter().map(|p| p.1))
        .collect();
    let bright_median = if brightness.is_empty() {
        0.0
    } else {
        median(&brightness)
    };
    for note in &mut notes {
        let rel = if loudest_attack > 0.0 {
            gain_to_db(note.level / loudest_attack, -60.0)
        } else {
            0.0
        };
        note.velocity =
            ((30.0 + 90.0 * (1.0 + rel / 36.0).clamp(0.0, 1.0)).round() as i32).clamp(1, 127);
        if bright_median > 0.0 && !note.timbre.is_empty() {
            let (mut low, mut high, mut sum) = (1.0e9f32, -1.0e9f32, 0.0f32);
            for point in &mut note.timbre {
                point.1 = (2.0 * (point.1 - bright_median) / bright_median).clamp(-1.0, 1.0);
                low = low.min(point.1);
                high = high.max(point.1);
                sum += point.1;
            }
            let mean = sum / note.timbre.len() as f32;
            if high - low >= 0.35 && note.timbre.len() >= 3 {
                note.timbre = simplify(&note.timbre, 0.06, 8);
            } else {
                if mean.abs() >= 0.15 {
                    note.static_timbre = mean;
                }
                note.timbre.clear();
            }
        } else {
            note.timbre.clear();
        }
    }
    notes
}

/// Decimates `x` to about 12 kHz (a voice needs no more; the detector reads up to 2 kHz) by
/// averaging, and returns the new rate.
pub fn reduce(x: &[f32], rate: f64) -> (Vec<f32>, f64) {
    let stride = ((rate / 12_000.0).ceil() as usize).max(1);
    let out: Vec<f32> = x
        .chunks_exact(stride)
        .map(|c| (c.iter().map(|v| f64::from(*v)).sum::<f64>() / stride as f64) as f32)
        .collect();
    (out, rate / stride as f64)
}

/// Full analysis of mono audio at `rate`: pitch track, then notes. The audio is used as given
/// (call [`reduce`] first for long or high-rate sources).
pub fn analyse(x: &[f32], rate: f64, settings: &Settings, cancel: Option<&AtomicBool>) -> Analysis {
    let mut result = Analysis {
        rate,
        hop_seconds: 0.005,
        ..Analysis::default()
    };
    if x.is_empty() || rate < 4000.0 {
        return result;
    }
    let seconds = x.len() as f64 / rate;
    result.hop_seconds = if settings.hop_seconds > 0.0 {
        settings.hop_seconds
    } else if seconds > 90.0 {
        0.010
    } else {
        0.005
    };
    result.frames = track(x, rate, settings, result.hop_seconds, cancel);
    if cancelled(cancel) {
        result.cancelled = true;
        result.frames.clear();
        return result;
    }
    result.notes = segment(&result.frames, result.hop_seconds, settings);
    result
}

#[cfg(test)]
mod tests;
