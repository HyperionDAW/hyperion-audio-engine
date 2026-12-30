//! A deterministic demo song for the spectral editor's layer and note views, walks and tests:
//! a two-second drum, bass and chord loop, keys, a plucked guitar, a synth line, a lead singer,
//! a quieter backing singer panned right and a spoken tag dropped in three times as an exact
//! copy. Every part renders on its own, so the parts double as stems with a known answer.
//!
//! All of it is synthesised here (oscillators, noise, two-pole resonators, a plucked string);
//! there is no sample content. The same arguments always give the same samples.

use core::f64::consts::TAU;

use super::document::Planar;
use super::layers::LayerStems;
use crate::random::XorShift32;

/// Parts of the demo song, combinable with `|`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DemoParts(u16);

impl DemoParts {
    /// Kick drum on every beat.
    pub const KICK: Self = Self(1 << 0);
    /// Snare on beats two and four.
    pub const SNARE: Self = Self(1 << 1);
    /// Closed hi-hat on the off-beats.
    pub const HATS: Self = Self(1 << 2);
    /// Bass line following the chords.
    pub const BASS: Self = Self(1 << 3);
    /// Sustained chord pad.
    pub const PAD: Self = Self(1 << 4);
    /// Piano chords on the bar.
    pub const PIANO: Self = Self(1 << 5);
    /// Plucked guitar arpeggio.
    pub const GUITAR: Self = Self(1 << 6);
    /// Synth melody between the sung phrases.
    pub const SYNTH: Self = Self(1 << 7);
    /// Lead singer (high voice).
    pub const LEAD: Self = Self(1 << 8);
    /// Backing singer (low voice, panned right, quieter).
    pub const BACKING: Self = Self(1 << 9);
    /// Spoken tag, three exact copies.
    pub const TAG: Self = Self(1 << 10);
    /// Every part.
    pub const ALL: Self = Self((1 << 11) - 1);
    /// The drum kit.
    pub const DRUMS: Self = Self(Self::KICK.0 | Self::SNARE.0 | Self::HATS.0);
    /// The two singers and the tag.
    pub const VOICES: Self = Self(Self::LEAD.0 | Self::BACKING.0 | Self::TAG.0);
    /// No part.
    pub const NONE: Self = Self(0);

    /// True when every part of `other` is in `self`.
    #[must_use]
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The parts of `self` that are not in `other`.
    #[must_use]
    pub fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl core::ops::BitOr for DemoParts {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// What the demo song holds, for checking an analysis against it (seconds).
#[derive(Debug, Clone, PartialEq)]
pub struct DemoInfo {
    /// Tempo; a bar (four beats) is two seconds.
    pub bpm: f64,
    /// Where each copy of the tag starts.
    pub tag_times: Vec<f64>,
    /// Length of one tag copy.
    pub tag_seconds: f64,
    /// Phrases of the lead singer `(start, end)`.
    pub lead_phrases: Vec<(f64, f64)>,
    /// Phrases of the backing singer `(start, end)`.
    pub backing_phrases: Vec<(f64, f64)>,
    /// A stretch where only the lead sings.
    pub lead_only: (f64, f64),
    /// A stretch where only the backing singer sings.
    pub backing_only: (f64, f64),
    /// Typical fundamental of the lead singer, Hz.
    pub lead_hz: f64,
    /// Typical fundamental of the backing singer, Hz.
    pub backing_hz: f64,
}

const BPM: f64 = 120.0;
const BEAT: f64 = 60.0 / BPM;
const BAR: f64 = 4.0 * BEAT;
/// Chord roots (MIDI) per bar, repeating every four bars: A minor, F, C, G.
const ROOTS: [f64; 4] = [57.0, 53.0, 48.0, 55.0];
/// Chord shapes over the root (semitones): minor, major, major, major.
const SHAPES: [[f64; 3]; 4] = [
    [0.0, 3.0, 7.0],
    [0.0, 4.0, 7.0],
    [0.0, 4.0, 7.0],
    [0.0, 4.0, 7.0],
];
const TAG_TIMES: [f64; 3] = [0.4, 8.4, 16.2];
const TAG_SECONDS: f64 = 0.9;
const LEAD_PHRASES: [(f64, f64); 2] = [(2.0, 7.5), (10.0, 15.5)];
const BACKING_PHRASES: [(f64, f64); 3] = [(5.0, 7.5), (13.0, 15.5), (17.2, 19.6)];
/// Lead melody (MIDI) per half bar over eight bars.
const LEAD_NOTES: [f64; 16] = [
    69.0, 72.0, 69.0, 65.0, 67.0, 64.0, 67.0, 71.0, 72.0, 69.0, 72.0, 77.0, 76.0, 72.0, 74.0, 71.0,
];

/// The backing singer's own line (MIDI before its shift) per bar over eight bars: chord tones
/// the lead is not singing at the time, so the two voices move on their own, as in the
/// demo song of HyperION 1.x (the male backing sings its own notes under the lead).
const BACKING_NOTES: [f64; 8] = [64.0, 69.0, 72.0, 74.0, 76.0, 72.0, 67.0, 65.0];

/// A sung line: notes per step, the shift that puts it in a singer's register and the
/// singer's own vibrato (a backing singer does not move with the lead).
struct Line {
    notes: &'static [f64],
    step: f64,
    shift: f64,
    vibrato_hz: f64,
    vibrato_cents: f64,
    phase: f64,
}

const LEAD_LINE: Line = Line {
    notes: &LEAD_NOTES,
    step: BAR / 2.0,
    shift: 0.0,
    vibrato_hz: 5.3,
    vibrato_cents: 45.0,
    phase: 0.0,
};

/// The backing singer is a man, as in 1.x (104-139 Hz there): his line sits 22 semitones
/// down, MIDI 42-54 (92-185 Hz).
const BACKING_SHIFT: f64 = -22.0;

#[cfg(test)]
thread_local! {
    static SHIFT: core::cell::Cell<f64> = const { core::cell::Cell::new(BACKING_SHIFT) };
}

/// Renders the demo on this thread with the backing line `shift` semitones from its notes
/// (tests sweep the male range with it).
#[cfg(test)]
pub(crate) fn with_backing_shift<R>(shift: f64, f: impl FnOnce() -> R) -> R {
    struct Reset(f64);
    impl Drop for Reset {
        fn drop(&mut self) {
            SHIFT.with(|s| s.set(self.0));
        }
    }
    let _reset = Reset(SHIFT.with(|s| s.replace(shift)));
    f()
}

fn backing_shift() -> f64 {
    #[cfg(test)]
    return SHIFT.with(core::cell::Cell::get);
    #[cfg(not(test))]
    BACKING_SHIFT
}

fn backing_line() -> Line {
    Line {
        notes: &BACKING_NOTES,
        step: BAR,
        shift: backing_shift(),
        vibrato_hz: 4.8,
        vibrato_cents: 30.0,
        phase: 1.0,
    }
}

fn midi_hz(midi: f64) -> f64 {
    440.0 * ((midi - 69.0) / 12.0).exp2()
}

fn bar_of(t: f64) -> usize {
    (t / BAR) as usize % 4
}

/// A fixed pseudo-random number in `0..1` for hit `k` of a part.
fn hit_random(k: usize, salt: u32) -> f64 {
    let mut x = (k as u32).wrapping_mul(0x9E37_79B9) ^ salt.wrapping_mul(0x85EB_CA6B);
    x ^= x >> 15;
    x = x.wrapping_mul(0x2C1B_3C6D);
    x ^= x >> 12;
    f64::from(x & 0xFFFF) / 65_535.0
}

/// A player's touch: each hit `k` of a part gets its own level between 0.8 and 1 (and the tones a
/// starting phase of their own), so no two bars are copies; only the tag is.
fn touch(k: usize, salt: u32) -> f64 {
    0.8 + 0.2 * hit_random(k, salt)
}

/// The demo song's layout for a song of `seconds`.
#[must_use]
pub fn demo_info(seconds: f64) -> DemoInfo {
    let inside = |(a, b): (f64, f64)| (a < seconds).then(|| (a, b.min(seconds)));
    DemoInfo {
        bpm: BPM,
        tag_times: TAG_TIMES
            .iter()
            .copied()
            .filter(|t| t + TAG_SECONDS <= seconds)
            .collect(),
        tag_seconds: TAG_SECONDS,
        lead_phrases: LEAD_PHRASES.iter().copied().filter_map(inside).collect(),
        backing_phrases: BACKING_PHRASES.iter().copied().filter_map(inside).collect(),
        lead_only: (2.0, 5.0),
        backing_only: (17.2, 19.6),
        lead_hz: midi_hz(70.0),
        // The middle of the backing line.
        backing_hz: midi_hz(70.0 + backing_shift()),
    }
}

/// Two-pole resonator (constant peak gain band-pass).
#[derive(Clone, Copy)]
struct Resonator {
    b0: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Resonator {
    fn new() -> Self {
        Self {
            b0: 0.0,
            a1: 0.0,
            a2: 0.0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn tune(&mut self, hz: f64, bandwidth_hz: f64, sr: f64) {
        let w = TAU * hz.min(0.45 * sr) / sr;
        let alpha = w.sin() * (bandwidth_hz / hz.max(1.0)) * 0.5;
        let a0 = 1.0 + alpha;
        self.b0 = alpha / a0;
        self.a1 = -2.0 * w.cos() / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b0 * (x - self.x2) - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Band-limited-ish sawtooth: sum of harmonics below `limit` Hz with a 1/h roll-off.
fn saw(phase: f64, hz: f64, limit: f64) -> f64 {
    let top = ((limit / hz.max(1.0)) as usize).clamp(1, 40);
    (1..=top)
        .map(|h| (phase * h as f64).sin() / h as f64)
        .sum::<f64>()
}

/// A sung line: harmonics under a vowel envelope (three formant humps over a floor, so the
/// fundamental stays present at any pitch) that drifts between vowels, vibrato whose rate
/// wanders, a few cents of pitch drift and a little breath.
fn singer(out: &mut [f32], sr: f64, phrases: &[(f64, f64)], line: &Line, level: f64, seed: u32) {
    let shift = line.shift;
    let mut rng = XorShift32::new(seed);
    let vowels = [
        [800.0, 1200.0, 2600.0],
        [400.0, 2000.0, 2700.0],
        [300.0, 850.0, 2400.0],
        [600.0, 1000.0, 2500.0],
    ];
    let scale = if shift < 0.0 { 0.85 } else { 1.0 };
    let (mut phase, mut vib) = (0.0f64, 0.0f64);
    for (i, o) in out.iter_mut().enumerate() {
        let t = i as f64 / sr;
        let Some(&(a, b)) = phrases.iter().find(|p| t >= p.0 && t < p.1) else {
            continue;
        };
        let note = line.notes[((t / line.step) as usize) % line.notes.len()] + shift;
        let rate =
            line.vibrato_hz + 0.5 * (TAU * 0.17 * t).sin() + 0.3 * (TAU * 0.41 * t + 1.0).sin();
        vib += TAU * rate / sr;
        let p = line.phase;
        let drift = 7.0 * ((TAU * 0.63 * t + p).sin() + (TAU * 1.7 * t + 2.0 + p).sin()) / 2.0;
        let hz = midi_hz(note) * ((line.vibrato_cents * (vib + p).sin() + drift) / 1200.0).exp2();
        phase += TAU * hz / sr;
        let pos = (t / (BAR / 2.0)) % vowels.len() as f64;
        let (v0, v1) = (pos as usize, (pos as usize + 1) % vowels.len());
        let mix = pos.fract();
        let formants: [f64; 3] =
            core::array::from_fn(|k| scale * (vowels[v0][k] * (1.0 - mix) + vowels[v1][k] * mix));
        let mut s = 0.0;
        for h in 1..=24 {
            let f = hz * f64::from(h);
            if f > 7000.0 || f > 0.45 * sr {
                break;
            }
            let envelope = formants
                .iter()
                .zip([1.0, 0.7, 0.4])
                .map(|(&c, g)| g * (-0.5 * ((f - c) / 250.0).powi(2)).exp())
                .sum::<f64>()
                + 0.3;
            s += envelope / f64::from(h).sqrt() * (phase * f64::from(h)).sin();
        }
        let breath = 0.01 * f64::from(rng.next_bipolar());
        let edge = ((t - a) / 0.06).min((b - t) / 0.08).clamp(0.0, 1.0);
        *o += (level * edge * (s + breath)) as f32;
    }
}

/// One copy of the spoken tag: two spoken syllables, each a short noise burst then a voiced
/// vowel whose pitch sags a little, as a producer's name said into a microphone.
/// Deterministic, so every copy is the same audio.
fn tag_copy(sr: f64) -> Vec<f32> {
    // (start, end, pitch Hz, formants) per syllable.
    let syllables: [(f64, f64, f64, [f64; 3]); 2] = [
        (0.0, 0.42, 170.0, [700.0, 1200.0, 2600.0]),
        (0.47, TAG_SECONDS, 145.0, [450.0, 1900.0, 2650.0]),
    ];
    let n = (TAG_SECONDS * sr) as usize;
    let mut rng = XorShift32::new(4242);
    let mut bank = [Resonator::new(); 3];
    let mut hiss = Resonator::new();
    hiss.tune(4500.0, 2500.0, sr);
    let mut phase = 0.0f64;
    let mut tuned = usize::MAX;
    (0..n)
        .map(|i| {
            let t = i as f64 / sr;
            let noise = f64::from(rng.next_bipolar());
            let hissed = hiss.run(noise);
            let Some((k, &(a, b, hz0, formants))) = syllables
                .iter()
                .enumerate()
                .find(|(_, s)| t >= s.0 && t < s.1)
            else {
                return 0.0;
            };
            if tuned != k {
                tuned = k;
                for (j, r) in bank.iter_mut().enumerate() {
                    r.tune(formants[j], 90.0 + 50.0 * j as f64, sr);
                }
            }
            let u = (t - a) / (b - a);
            // A spoken pitch sag with a quick wobble on top, as a voice through a tag effect.
            let hz = hz0 * (1.0 - 0.04 * u) * ((50.0 * (TAU * 6.5 * t).sin()) / 1200.0).exp2();
            phase += TAU * hz / sr;
            let voiced: f64 = bank
                .iter_mut()
                .zip([3.0, 2.0, 1.0])
                .map(|(r, g)| g * r.run(saw(phase, hz, 0.45 * sr)))
                .sum();
            let tb = t - a;
            let burst = hissed * (-tb / 0.03).exp();
            let env = ((tb - 0.02) / 0.03).clamp(0.0, 1.0) * ((b - t) / 0.06).clamp(0.0, 1.0);
            (env * voiced + 0.5 * burst) as f32
        })
        .collect()
}

/// Adds `parts` of the demo song to `left` and `right`.
#[allow(clippy::too_many_lines, reason = "one short generator per part")]
fn render(left: &mut [f32], right: &mut [f32], sr: f64, parts: DemoParts) {
    let n = left.len();
    let time = |i: usize| i as f64 / sr;
    // Mono parts with a fixed pan (-1 left .. 1 right, constant power).
    let mut put = |mono: &[f32], pan: f64| {
        let a = (pan + 1.0) * core::f64::consts::FRAC_PI_4;
        let (gl, gr) = ((0.7 * a.cos()) as f32, (0.7 * a.sin()) as f32);
        for ((l, r), s) in left.iter_mut().zip(right.iter_mut()).zip(mono) {
            *l += gl * s;
            *r += gr * s;
        }
    };
    let mut part = vec![0f32; n];

    if parts.contains(DemoParts::KICK) {
        part.fill(0.0);
        for (i, o) in part.iter_mut().enumerate() {
            let tb = time(i) % BEAT;
            let ph = TAU * (48.0 * tb + 70.0 * 0.025 * (1.0 - (-tb / 0.025).exp()));
            *o = (0.55
                * touch((time(i) / BEAT) as usize, 1)
                * (-tb / 0.18).exp()
                * (ph + TAU * hit_random((time(i) / BEAT) as usize, 7)).sin())
                as f32;
        }
        put(&part, 0.0);
    }
    if parts.contains(DemoParts::SNARE) {
        part.fill(0.0);
        let mut rng = XorShift32::new(17);
        let mut body = Resonator::new();
        body.tune(1800.0, 2400.0, sr);
        for (i, o) in part.iter_mut().enumerate() {
            let t = time(i);
            let noise = f64::from(rng.next_bipolar());
            let filtered = body.run(noise);
            let tb = (t - BEAT) % (2.0 * BEAT);
            if t < BEAT || tb > 0.3 {
                continue;
            }
            let tone = (TAU * 185.0 * tb + TAU * hit_random((t / BEAT) as usize, 6)).sin()
                * (-tb / 0.04).exp();
            let g = touch((t / BEAT) as usize, 2);
            *o = (g * (0.35 * filtered * (-tb / 0.09).exp() + 0.2 * tone)) as f32;
        }
        put(&part, -0.05);
    }
    if parts.contains(DemoParts::HATS) {
        part.fill(0.0);
        let mut rng = XorShift32::new(23);
        let mut last = 0.0f64;
        for (i, o) in part.iter_mut().enumerate() {
            let t = time(i);
            let noise = f64::from(rng.next_bipolar());
            let bright = noise - last;
            last = noise;
            let tb = (t + BEAT / 2.0) % BEAT;
            *o = (0.12 * touch(((t + BEAT / 2.0) / BEAT) as usize, 3) * bright * (-tb / 0.02).exp())
                as f32;
        }
        put(&part, 0.35);
    }
    if parts.contains(DemoParts::BASS) {
        part.fill(0.0);
        let mut phase = 0.0f64;
        for (i, o) in part.iter_mut().enumerate() {
            let t = time(i);
            let hz = midi_hz(ROOTS[bar_of(t)] - 12.0);
            phase += TAU * hz / sr;
            let tb = t % BEAT;
            let env = (tb / 0.005).min(1.0) * (0.6 + 0.4 * (-tb / 0.2).exp());
            *o = (0.22
                * touch((t / BEAT) as usize, 4)
                * env
                * saw(phase + TAU * hit_random((t / BEAT) as usize, 8), hz, 600.0))
                as f32;
        }
        put(&part, 0.0);
    }
    if parts.contains(DemoParts::PAD) {
        part.fill(0.0);
        let mut phases = [0.0f64; 6];
        for (i, o) in part.iter_mut().enumerate() {
            let t = time(i);
            let bar = bar_of(t);
            let tb = t % BAR;
            let env = (tb / 0.4).min(1.0) * ((BAR - tb) / 0.2).clamp(0.0, 1.0);
            let mut s = 0.0;
            for (k, p) in phases.iter_mut().enumerate() {
                let detune = if k % 2 == 0 { 1.003 } else { 0.997 };
                let hz = midi_hz(ROOTS[bar] + SHAPES[bar][k / 2] + 12.0) * detune;
                *p += TAU * hz / sr;
                s += saw(*p, hz, 2500.0);
            }
            *o = (0.025 * env * s) as f32;
        }
        put(&part, -0.3);
    }
    if parts.contains(DemoParts::PIANO) {
        part.fill(0.0);
        for (i, o) in part.iter_mut().enumerate() {
            let t = time(i);
            let bar = bar_of(t);
            let tb = t % BAR;
            let mut s = 0.0;
            for &step in &SHAPES[bar] {
                let f0 = midi_hz(ROOTS[bar] + step + 12.0);
                for h in 1..=8 {
                    let hf = f64::from(h);
                    // A little stretch of the upper partials, as a real string has.
                    let f = f0 * hf * (1.0 + 0.0004 * hf * hf);
                    s += (TAU * f * tb).sin() * (-tb * (1.2 + 0.6 * hf)).exp() / hf;
                }
            }
            *o = (0.06 * touch((t / BAR) as usize, 5) * s * (tb / 0.003).min(1.0)) as f32;
        }
        put(&part, 0.25);
    }
    if parts.contains(DemoParts::GUITAR) {
        part.fill(0.0);
        let mut rng = XorShift32::new(31);
        // A plucked string: a noise burst circulating in a damped delay line, one pluck per
        // eighth note through the chord.
        let mut line: Vec<f64> = Vec::new();
        let mut pos = 0usize;
        let step = BEAT / 2.0;
        let mut next = 0usize;
        for (i, o) in part.iter_mut().enumerate() {
            let t = time(i);
            let k = (t / step) as usize;
            if k >= next {
                next = k + 1;
                let bar = bar_of(t);
                let note = ROOTS[bar] + SHAPES[bar][k % 3] + if k % 6 >= 3 { 12.0 } else { 0.0 };
                let len = ((sr / midi_hz(note)) as usize).max(2);
                line = (0..len).map(|_| f64::from(rng.next_bipolar())).collect();
                pos = 0;
            }
            if line.is_empty() {
                continue;
            }
            let len = line.len();
            let cur = line[pos];
            let nxt = line[(pos + 1) % len];
            line[pos] = 0.996 * 0.5 * (cur + nxt);
            pos = (pos + 1) % len;
            *o = (0.12 * cur) as f32;
        }
        put(&part, 0.55);
    }
    if parts.contains(DemoParts::SYNTH) {
        part.fill(0.0);
        let mut phase = 0.0f64;
        // Between the sung phrases: bars five and nine (8 s .. 10 s is shared with the tag's
        // middle copy, so the line starts after it).
        let spans = [(9.4, 10.0), (15.6, 16.1)];
        for (i, o) in part.iter_mut().enumerate() {
            let t = time(i);
            let Some(&(a, b)) = spans.iter().find(|s| t >= s.0 && t < s.1) else {
                continue;
            };
            let note = [76.0, 79.0, 81.0, 79.0][((t / (BEAT / 2.0)) as usize) % 4];
            let hz = midi_hz(note);
            phase += TAU * hz / sr;
            let square: f64 = (0..6)
                .map(|k| ((2 * k + 1) as f64 * phase).sin() / (2 * k + 1) as f64)
                .sum();
            let edge = ((t - a) / 0.02).min((b - t) / 0.05).clamp(0.0, 1.0);
            *o = (0.07 * edge * square) as f32;
        }
        put(&part, -0.5);
    }
    if parts.contains(DemoParts::LEAD) {
        part.fill(0.0);
        singer(&mut part, sr, &LEAD_PHRASES, &LEAD_LINE, 0.12, 101);
        put(&part, -0.05);
    }
    if parts.contains(DemoParts::BACKING) {
        part.fill(0.0);
        singer(&mut part, sr, &BACKING_PHRASES, &backing_line(), 0.075, 202);
        put(&part, 0.6);
    }
    if parts.contains(DemoParts::TAG) {
        part.fill(0.0);
        let copy = tag_copy(sr);
        for &at in &TAG_TIMES {
            let start = (at * sr) as usize;
            for (o, s) in part.iter_mut().skip(start).zip(&copy) {
                *o += 0.5 * s;
            }
        }
        put(&part, 0.0);
    }
}

/// The demo song at `sample_rate` (stereo, `seconds` long, at most 120 s), with only `parts`
/// in it. A part sounds the same whatever else is rendered with it, so renders of separate
/// parts add up to the render of all of them.
#[must_use]
pub fn demo_band(sample_rate: f64, parts: DemoParts, seconds: f64) -> (Planar, DemoInfo) {
    let sr = if sample_rate.is_finite() && sample_rate >= 8000.0 {
        sample_rate
    } else {
        48_000.0
    };
    let seconds = if seconds.is_finite() {
        seconds.clamp(0.0, 120.0)
    } else {
        0.0
    };
    let n = (seconds * sr) as usize;
    let (mut left, mut right) = (vec![0f32; n], vec![0f32; n]);
    render(&mut left, &mut right, sr, parts);
    (vec![left, right], demo_info(seconds))
}

/// The demo song split into the stems a separator would give ("vocals", "drums" or the kit
/// pieces "kick", "snare", "hihat", "bass", "guitar", "piano", "other"), named for
/// [`analyse_layers_from_stems`](super::layers::analyse_layers_from_stems).
#[must_use]
pub fn demo_stems(sample_rate: f64, seconds: f64, kit: bool) -> LayerStems {
    let mut groups: Vec<(&str, DemoParts)> = vec![("vocals", DemoParts::VOICES)];
    if kit {
        groups.push(("kick", DemoParts::KICK));
        groups.push(("snare", DemoParts::SNARE));
        groups.push(("hihat", DemoParts::HATS));
    } else {
        groups.push(("drums", DemoParts::DRUMS));
    }
    groups.extend([
        ("bass", DemoParts::BASS),
        ("guitar", DemoParts::GUITAR),
        ("piano", DemoParts::PIANO),
        ("other", DemoParts::PAD | DemoParts::SYNTH),
    ]);
    LayerStems {
        stems: groups
            .into_iter()
            .map(|(name, parts)| {
                let audio = demo_band(sample_rate, parts, seconds).0;
                (name.to_owned(), std::sync::Arc::new(audio))
            })
            .collect(),
        engine_name: "Demo stems".into(),
    }
}

#[cfg(test)]
mod tests;
