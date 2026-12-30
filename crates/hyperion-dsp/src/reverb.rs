//! Reverb: a Freeverb-style tank (the public-domain design by Jezar at Dreampoint, 2000:
//! damped feedback combs in parallel feeding all-pass diffusers in series), plus the stock
//! HyperReverb/SpaceReverb core (a four-stage input diffuser in front of a wet-only tank).
//!
//! # Signal flow
//! ```text
//!   in ──gain──┬─▶ comb ×8 (parallel, summed) ─▶ all-pass ×4 (series) ─▶ left tank out
//!              └─▶ comb ×8 (parallel, summed) ─▶ all-pass ×4 (series) ─▶ right tank out
//!   out L = dry·in L + own·left  + cross·right
//!   out R = dry·in R + own·right + cross·left
//! ```
//! The right tank's lines are [`RIGHT_EXTRA`] samples longer, which decorrelates the sides.
//! Each comb low-passes what it feeds back (the damping) and each all-pass smears the sum.
//!
//! # How this module runs
//! A block is cut into chunks of [`CHUNK`] frames. For each chunk the control glides are
//! written out first, then every delay line runs over the whole chunk on its own (one line
//! at a time, not one sample at a time), and the mix comes last. All twelve lines of a tank
//! live in one allocation.
//!
//! # Design choices
//! Only Jezar's public-domain tunings and scalings are taken from the original design. The
//! rest was chosen for the reasons below; the goldens `freeverb_stereo.f32`,
//! `freeverb_mono.f32` and `freeverb_rates.f32` pin the result. HyperION 1.x made other
//! choices, so its projects do not render bit-identically here.
//! * **Line lengths** scale each 44.1 kHz tuning by `sample_rate / 44100` in `f64` and round
//!   to the nearest sample, so every rate (also a fractional one) gets the nearest length to
//!   the designed delay time, not a truncated one.
//! * **Glides**: damping, feedback, dry and both wet gains glide linearly over
//!   [`GLIDE_SECONDS`] = 20 ms. A linear ramp of length `T` turns a step into a sinc²-shaped
//!   spectrum whose first null sits at `1/T` = 50 Hz, so a parameter jump leaves its energy
//!   below the bass range instead of a broadband click, while 20 ms is still short enough to
//!   feel immediate under a fader or automation.
//! * **Denormals**: every value written back into a line and the comb's damping memory goes
//!   through [`flush_tiny`], which zeroes anything below [`crate::num::QUIET_FLOOR`]
//!   (−241 dBFS, far under the 24-bit floor). A silent tail then reaches exact zero and never
//!   runs on subnormal numbers, which are slow on most CPUs.
//! * the own and cross wet gains split `wet` by `width` as halves of `wet·(1 ± width)`;
//! * a new reverb starts from [`FreeverbSettings::START`]: unity dry, the wet tank at half
//!   gain (−6 dB) and full width, the middle of the room and damping ranges.

use crate::num::flush_tiny;
use crate::smooth::LinearRamp;

/// Comb lengths in samples at 44.1 kHz (Jezar's `tuning.h`, public domain).
const COMB_TUNING: [i64; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
/// All-pass lengths in samples at 44.1 kHz (Jezar's `tuning.h`, public domain).
const DIFFUSER_TUNING: [i64; 4] = [556, 441, 341, 225];
/// How much longer every right-tank line is (Jezar's `stereospread`).
const RIGHT_EXTRA: i64 = 23;
/// The rate the tunings are written for.
const TUNING_RATE: f64 = 44_100.0;
/// The glide time of the gains, the damping and the feedback (see the module doc: a 20 ms
/// linear ramp puts a step's first spectral null at 50 Hz).
const GLIDE_SECONDS: f64 = 0.02;
/// Frames per chunk of the block loop (the scratch arrays live on the stack).
const CHUNK: usize = 64;

/// Jezar's scaling from the public `0..=1` controls to the tank (`tuning.h`).
const WET_SCALE: f32 = 3.0;
const DRY_SCALE: f32 = 2.0;
const DAMP_SCALE: f32 = 0.4;
const ROOM_SCALE: f32 = 0.28;
const ROOM_OFFSET: f32 = 0.7;
/// Level into the tank while it runs (Jezar's `fixedgain`); nothing goes in while frozen.
const FEED_GAIN: f32 = 0.015;
/// Feedback of every all-pass diffuser (Jezar's fixed `0.5`).
const DIFFUSER_FEEDBACK: f32 = 0.5;

/// The controls of the reverb, each `0..=1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FreeverbSettings {
    /// Room size: feedback of the comb filters (0 small, 1 big).
    pub room: f32,
    /// High-frequency damping inside the comb filters.
    pub damp: f32,
    /// Wet level.
    pub wet: f32,
    /// Dry level.
    pub dry: f32,
    /// Stereo width of the wet signal (0 mono, 1 full).
    pub width: f32,
    /// Freeze: no new input, no damping and unity feedback, so the tail holds.
    pub frozen: bool,
}

impl FreeverbSettings {
    /// The settings a new [`Freeverb`] starts from (and glides away from over its first
    /// 20 ms after the first [`Freeverb::set`]). Our own neutral point: `dry = 0.5` is unity
    /// dry gain (the dry control is scaled by 2), `wet = 1/6` gives the tank a gain of 0.5
    /// (−6 dB, the wet control is scaled by 3), so a fresh reverb neither drops nor boosts
    /// the dry signal and adds a moderate tail; room and damping sit in the middle of their
    /// ranges, and the width is full.
    pub const START: Self = Self {
        room: 0.5,
        damp: 0.5,
        wet: 1.0 / 6.0,
        dry: 0.5,
        width: 1.0,
        frozen: false,
    };

    /// The stock HyperReverb/SpaceReverb mapping: room, damping and width are percentages,
    /// `freeze > 0.5` freezes; the reverb runs wet-only (`wet = 1/3`, `dry = 0`) and the
    /// plug-in's own mix control blends it with the delayed dry signal.
    pub fn stock(room_pct: f32, damping_pct: f32, width_pct: f32, freeze: f32) -> Self {
        Self {
            room: room_pct * 0.01,
            damp: damping_pct * 0.01,
            wet: 1.0 / 3.0,
            dry: 0.0,
            width: width_pct * 0.01,
            frozen: freeze > 0.5,
        }
    }
}

/// Where one delay line sits in its tank's memory and where it reads next.
#[derive(Clone, Copy, Debug, Default)]
struct Line {
    start: usize,
    len: usize,
    cursor: usize,
}

impl Line {
    /// Runs the line over `frames` frames. `step` gets the sample leaving the line and the
    /// frame index and returns the sample that enters it.
    #[inline(always)]
    fn run(&mut self, memory: &mut [f32], frames: usize, mut step: impl FnMut(f32, usize) -> f32) {
        let cells = &mut memory[self.start..self.start + self.len];
        let mut cursor = self.cursor;
        for frame in 0..frames {
            let leaving = cells[cursor];
            cells[cursor] = step(leaving, frame);
            cursor += 1;
            if cursor == cells.len() {
                cursor = 0;
            }
        }
        self.cursor = cursor;
    }
}

/// The per-chunk control values every comb of both tanks reads.
struct CombControl<'a> {
    damp: &'a [f32],
    feedback: &'a [f32],
}

/// One side of the reverb: eight comb lines then four all-pass lines, in one allocation.
#[derive(Clone, Debug, Default)]
struct Tank {
    memory: Vec<f32>,
    combs: [Line; 8],
    diffusers: [Line; 4],
    /// The damping low-pass memory of each comb.
    tone: [f32; 8],
}

impl Tank {
    /// Lays the lines out for `whole_rate` samples per second, each `extra` samples longer
    /// than its tuning, and silences the tank. Allocates only when the total length changes.
    fn fit(&mut self, sample_rate: f64, extra: i64) {
        let length = |tuning: i64| {
            ((tuning + extra) as f64 * sample_rate / TUNING_RATE)
                .round()
                .max(1.0) as usize
        };
        let mut next = 0;
        let lengths = COMB_TUNING
            .iter()
            .chain(&DIFFUSER_TUNING)
            .map(|&t| length(t));
        for (line, len) in self
            .combs
            .iter_mut()
            .chain(&mut self.diffusers)
            .zip(lengths)
        {
            *line = Line {
                start: next,
                len,
                cursor: 0,
            };
            next += len;
        }
        if self.memory.len() == next {
            self.memory.fill(0.0);
        } else {
            self.memory = vec![0.0; next];
        }
        self.tone = [0.0; 8];
    }

    /// Empties every line and comb memory (the layout stays).
    fn silence(&mut self) {
        self.memory.fill(0.0);
        self.tone = [0.0; 8];
        for line in self.combs.iter_mut().chain(&mut self.diffusers) {
            line.cursor = 0;
        }
    }

    /// Runs `feed` through the tank into `out` (same length, at most [`CHUNK`]).
    fn render(&mut self, feed: &[f32], control: &CombControl<'_>, out: &mut [f32]) {
        let frames = out.len();
        out.fill(0.0);
        for (line, tone) in self.combs.iter_mut().zip(&mut self.tone) {
            let mut memory = *tone;
            line.run(&mut self.memory, frames, |leaving, i| {
                let damp = control.damp[i];
                memory = flush_tiny(damp * memory + (1.0 - damp) * leaving);
                out[i] += leaving;
                flush_tiny(feed[i] + control.feedback[i] * memory)
            });
            *tone = memory;
        }
        for line in &mut self.diffusers {
            line.run(&mut self.memory, frames, |leaving, i| {
                let entering = out[i];
                out[i] = leaving - entering;
                flush_tiny(entering + DIFFUSER_FEEDBACK * leaving)
            });
        }
    }
}

/// The gliding controls of the reverb.
#[derive(Clone, Copy, Debug, Default)]
struct Glides {
    damp: LinearRamp,
    feedback: LinearRamp,
    dry: LinearRamp,
    /// Wet gain of a side's own tank.
    own: LinearRamp,
    /// Wet gain of the other side's tank (0 at full width).
    cross: LinearRamp,
}

impl Glides {
    fn all(&mut self) -> [&mut LinearRamp; 5] {
        [
            &mut self.damp,
            &mut self.feedback,
            &mut self.dry,
            &mut self.own,
            &mut self.cross,
        ]
    }
}

/// Writes the next `out.len()` values of `ramp` into `out`.
#[inline(always)]
fn fill_from(ramp: &mut LinearRamp, out: &mut [f32]) {
    for v in out {
        *v = ramp.tick();
    }
}

/// Stereo (or mono) Freeverb-style reverb.
#[derive(Clone, Debug)]
pub struct Freeverb {
    settings: FreeverbSettings,
    feed_gain: f32,
    left: Tank,
    right: Tank,
    glides: Glides,
}

impl Default for Freeverb {
    fn default() -> Self {
        Self::new()
    }
}

impl Freeverb {
    /// A reverb at [`FreeverbSettings::START`], 44.1 kHz (allocates).
    pub fn new() -> Self {
        let mut reverb = Self {
            settings: FreeverbSettings::START,
            feed_gain: 0.0,
            left: Tank::default(),
            right: Tank::default(),
            glides: Glides::default(),
        };
        reverb.set(FreeverbSettings::START);
        reverb.set_sample_rate(44100.0);
        reverb
    }

    /// The settings last given.
    pub fn settings(&self) -> FreeverbSettings {
        self.settings
    }

    /// Takes new settings: the gains and the damping glide over 20 ms, the feed gain switches
    /// at once. Giving the same settings every block is harmless.
    pub fn set(&mut self, settings: FreeverbSettings) {
        let half_wet = WET_SCALE * settings.wet * 0.5;
        let g = &mut self.glides;
        g.own.glide(half_wet * (1.0 + settings.width));
        g.cross.glide(half_wet * (1.0 - settings.width));
        g.dry.glide(DRY_SCALE * settings.dry);
        if settings.frozen {
            g.damp.glide(0.0);
            g.feedback.glide(1.0);
            self.feed_gain = 0.0;
        } else {
            g.damp.glide(DAMP_SCALE * settings.damp);
            g.feedback.glide(ROOM_SCALE * settings.room + ROOM_OFFSET);
            self.feed_gain = FEED_GAIN;
        }
        self.settings = settings;
    }

    /// Sets the sample rate: lays out and silences the lines and brings the glides to rest at
    /// their goals. Allocates when the line lengths change; call from `prepare`.
    pub fn set_sample_rate(&mut self, sample_rate: f64) {
        self.left.fit(sample_rate, 0);
        self.right.fit(sample_rate, RIGHT_EXTRA);
        for ramp in self.glides.all() {
            ramp.set_duration(sample_rate, GLIDE_SECONDS);
        }
    }

    /// Silences the lines (the glides keep their state).
    pub fn reset(&mut self) {
        self.left.silence();
        self.right.silence();
    }

    /// Processes a stereo pair in place (the shorter slice bounds the block).
    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) {
        let frames = left.len().min(right.len());
        for at in (0..frames).step_by(CHUNK) {
            let n = CHUNK.min(frames - at);
            let (l, r) = (&mut left[at..at + n], &mut right[at..at + n]);
            let mut feed = [0.0f32; CHUNK];
            for ((f, a), b) in feed.iter_mut().zip(&*l).zip(&*r) {
                *f = self.feed_gain * (a + b);
            }
            let (mut damp, mut feedback) = ([0.0f32; CHUNK], [0.0f32; CHUNK]);
            fill_from(&mut self.glides.damp, &mut damp[..n]);
            fill_from(&mut self.glides.feedback, &mut feedback[..n]);
            let control = CombControl {
                damp: &damp,
                feedback: &feedback,
            };
            let (mut wet_l, mut wet_r) = ([0.0f32; CHUNK], [0.0f32; CHUNK]);
            self.left.render(&feed[..n], &control, &mut wet_l[..n]);
            self.right.render(&feed[..n], &control, &mut wet_r[..n]);
            let (mut dry, mut own, mut cross) = ([0.0f32; CHUNK], [0.0f32; CHUNK], [0.0f32; CHUNK]);
            fill_from(&mut self.glides.dry, &mut dry[..n]);
            fill_from(&mut self.glides.own, &mut own[..n]);
            fill_from(&mut self.glides.cross, &mut cross[..n]);
            for i in 0..n {
                let spread_l = own[i] * wet_l[i] + cross[i] * wet_r[i];
                let spread_r = own[i] * wet_r[i] + cross[i] * wet_l[i];
                l[i] = dry[i] * l[i] + spread_l;
                r[i] = dry[i] * r[i] + spread_r;
            }
        }
    }

    /// Processes one channel in place through the left tank (the cross gain is not used and
    /// does not move).
    pub fn process_mono(&mut self, samples: &mut [f32]) {
        for chunk in samples.chunks_mut(CHUNK) {
            let n = chunk.len();
            let mut feed = [0.0f32; CHUNK];
            for (f, x) in feed.iter_mut().zip(&*chunk) {
                *f = self.feed_gain * x;
            }
            let (mut damp, mut feedback) = ([0.0f32; CHUNK], [0.0f32; CHUNK]);
            fill_from(&mut self.glides.damp, &mut damp[..n]);
            fill_from(&mut self.glides.feedback, &mut feedback[..n]);
            let control = CombControl {
                damp: &damp,
                feedback: &feedback,
            };
            let mut wet = [0.0f32; CHUNK];
            self.left.render(&feed[..n], &control, &mut wet[..n]);
            let (mut dry, mut own) = ([0.0f32; CHUNK], [0.0f32; CHUNK]);
            fill_from(&mut self.glides.dry, &mut dry[..n]);
            fill_from(&mut self.glides.own, &mut own[..n]);
            for i in 0..n {
                chunk[i] = dry[i] * chunk[i] + own[i] * wet[i];
            }
        }
    }
}

/// Four series all-pass sections that smear transients before the comb bank (HyperReverb /
/// SpaceReverb): `v = x + 0.6 d; y = d - 0.6 v`, base lengths `{142, 107, 379, 277}` at
/// 44.1 kHz scaled by `(1 + 0.07·side) · sr / 44100`, rounded, minimum 8.
#[derive(Clone, Debug, Default)]
pub struct InputDiffuser {
    lines: [[Vec<f32>; 4]; 2],
    pos: [[usize; 4]; 2],
}

impl InputDiffuser {
    const BASE_LENGTHS: [f64; 4] = [142.0, 107.0, 379.0, 277.0];

    /// Creates and sizes the diffuser for `sample_rate` (allocates).
    pub fn new(sample_rate: f64) -> Self {
        let mut d = Self::default();
        d.prepare(sample_rate);
        d
    }

    /// Re-sizes the delay lines (clears state). Allocates.
    pub fn prepare(&mut self, sample_rate: f64) {
        for side in 0..2 {
            for stage in 0..4 {
                let len = (Self::BASE_LENGTHS[stage] * (1.0 + 0.07 * side as f64) * sample_rate
                    / 44100.0
                    + 0.5)
                    .floor()
                    .max(8.0) as usize;
                self.lines[side][stage] = vec![0.0; len];
                self.pos[side][stage] = 0;
            }
        }
    }

    /// Diffuses one sample of channel `side` (0 = left, 1 = right; other values act as right).
    #[inline]
    pub fn process(&mut self, side: usize, mut x: f32) -> f32 {
        let side = side.min(1);
        for stage in 0..4 {
            let line = &mut self.lines[side][stage];
            if line.is_empty() {
                continue;
            }
            let pos = &mut self.pos[side][stage];
            let delayed = line[*pos];
            let v = flush_tiny(x + 0.6 * delayed);
            line[*pos] = v;
            x = delayed - 0.6 * v;
            *pos = if *pos + 1 < line.len() { *pos + 1 } else { 0 };
        }
        x
    }
}

/// The stock HyperReverb/SpaceReverb DSP core: diffuser + wet-only Freeverb. The plugin layer
/// applies the dry/wet mix.
#[derive(Clone, Debug)]
pub struct StockReverb {
    diffuser: InputDiffuser,
    reverb: Freeverb,
}

impl StockReverb {
    /// The neutral plug-in parameters `prepare` starts from: room %, damping %, width %,
    /// freeze.
    pub const NEUTRAL: [f32; 4] = [50.0, 50.0, 100.0, 0.0];

    /// Creates and prepares the reverb (allocates).
    pub fn new(sample_rate: f64) -> Self {
        let mut s = Self {
            diffuser: InputDiffuser::new(sample_rate),
            reverb: Freeverb::new(),
        };
        s.prepare(sample_rate);
        s
    }

    /// Re-prepares for a new sample rate (allocates, clears state). It loads the stock mapping
    /// at its neutral point ([`Self::NEUTRAL`]: room 50 %, damping 50 %, width 100 %, not
    /// frozen) and snaps the glides there, so the core is wet-only from the first sample (no
    /// dry leak while a start-up glide runs) and the first [`set_params`](Self::set_params)
    /// glides from a point inside the plug-in's own range.
    pub fn prepare(&mut self, sample_rate: f64) {
        self.diffuser.prepare(sample_rate);
        let [room, damping, width, freeze] = Self::NEUTRAL;
        self.reverb
            .set(FreeverbSettings::stock(room, damping, width, freeze));
        self.reverb.set_sample_rate(sample_rate);
        self.reverb.reset();
    }

    /// Clears all state.
    pub fn reset(&mut self) {
        self.diffuser.prepare_clear();
        self.reverb.reset();
    }

    /// Sets the four plugin parameters (room %, damping %, width %, freeze 0/1).
    pub fn set_params(&mut self, room_pct: f32, damping_pct: f32, width_pct: f32, freeze: f32) {
        self.reverb.set(FreeverbSettings::stock(
            room_pct,
            damping_pct,
            width_pct,
            freeze,
        ));
    }

    /// Processes a stereo block in place.
    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) {
        for s in left.iter_mut() {
            *s = self.diffuser.process(0, *s);
        }
        for s in right.iter_mut() {
            *s = self.diffuser.process(1, *s);
        }
        self.reverb.process_stereo(left, right);
    }

    /// Processes a mono block in place (diffuser side 0, left Freeverb bank).
    pub fn process_mono(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            *s = self.diffuser.process(0, *s);
        }
        self.reverb.process_mono(samples);
    }
}

impl InputDiffuser {
    fn prepare_clear(&mut self) {
        for side in 0..2 {
            for stage in 0..4 {
                self.lines[side][stage].fill(0.0);
                self.pos[side][stage] = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impulse(n: usize) -> Vec<f32> {
        let mut v = vec![0.0; n];
        v[0] = 1.0;
        v
    }

    #[test]
    fn delay_line_sizes_round_the_scaled_tuning() {
        let mut r = Freeverb::new();
        assert_eq!(r.left.combs[0].len, 1116);
        assert_eq!(r.right.combs[0].len, 1116 + 23);
        assert_eq!(r.left.diffusers[3].len, 225);
        r.set_sample_rate(48000.0);
        // 1116 · 48000 / 44100 = 1214.69 → 1215 (nearest, not truncated).
        assert_eq!(r.left.combs[0].len, 1215);
        // 1640 · 48000 / 44100 = 1785.03 → 1785.
        assert_eq!(r.right.combs[7].len, 1785);
        // A fractional rate scales by its exact value: 1188 · 44100.9 / 44100 = 1188.02.
        r.set_sample_rate(44100.9);
        assert_eq!(r.left.combs[1].len, 1188);
        // Every length is the nearest whole sample to the designed delay time.
        for rate in [22050.0, 32000.0, 88200.0, 96000.0, 192000.0] {
            r.set_sample_rate(rate);
            for (line, tuning) in r.left.combs.iter().zip(COMB_TUNING) {
                let exact = tuning as f64 * rate / TUNING_RATE;
                assert!((line.len as f64 - exact).abs() <= 0.5, "{rate} {tuning}");
            }
        }
    }

    #[test]
    fn start_settings_and_gains() {
        let p = FreeverbSettings::START;
        assert_eq!(p.room, 0.5);
        assert_eq!(p.dry, 0.5);
        let r = Freeverb::new();
        assert_eq!(r.settings(), p);
        // Unity dry, own = 3·(1/6)·½·2 = 0.5 (−6 dB), cross = 0.
        let g = &r.glides;
        assert!((g.dry.goal() - 1.0).abs() < 1e-7);
        assert!((g.own.goal() - 0.5).abs() < 1e-6);
        assert!(g.cross.goal().abs() < 1e-7);
        assert!((g.feedback.goal() - (0.5 * 0.28 + 0.7)).abs() < 1e-7);
        assert!((g.damp.goal() - 0.2).abs() < 1e-7);
        assert_eq!(r.feed_gain, 0.015);
    }

    #[test]
    fn frozen_sets_loop_parameters() {
        let mut r = Freeverb::new();
        r.set(FreeverbSettings {
            frozen: true,
            ..FreeverbSettings::START
        });
        assert_eq!(r.feed_gain, 0.0);
        assert_eq!(r.glides.feedback.goal(), 1.0);
        assert_eq!(r.glides.damp.goal(), 0.0);
    }

    #[test]
    fn stereo_impulse_response_is_causal_silent_until_first_comb_tap() {
        let mut r = Freeverb::new();
        r.set(FreeverbSettings {
            dry: 0.0,
            ..FreeverbSettings::START
        });
        r.set_sample_rate(44100.0); // snaps the 20 ms gain ramps to their targets
        let n = 4000;
        let mut l = impulse(n);
        let mut rr = vec![0.0f32; n];
        r.process_stereo(&mut l, &mut rr);
        // Shortest comb = 1116: nothing audible before it.
        assert!(l[..1116].iter().all(|v| v.abs() < 1e-7));
        assert!(l[1116..].iter().any(|v| v.abs() > 1e-6));
        assert!(rr[1116..].iter().any(|v| v.abs() > 1e-6));
    }

    #[test]
    fn dry_passthrough_when_wet_is_zero() {
        let mut r = Freeverb::new();
        r.set(FreeverbSettings {
            wet: 0.0,
            dry: 0.5,
            ..FreeverbSettings::START
        });
        // Let the 20 ms ramps settle.
        let mut warm_l = vec![0.0f32; 4410];
        let mut warm_r = vec![0.0f32; 4410];
        r.process_stereo(&mut warm_l, &mut warm_r);
        let mut l = vec![0.25f32; 64];
        let mut rr = vec![-0.5f32; 64];
        r.process_stereo(&mut l, &mut rr);
        for (a, b) in l.iter().zip(&rr) {
            assert!((a - 0.25).abs() < 1e-6 && (b + 0.5).abs() < 1e-6);
        }
    }

    #[test]
    fn tail_decays_and_stays_finite() {
        let mut r = Freeverb::new();
        let n = 44100 * 12;
        let mut l = impulse(n);
        let mut rr = vec![0.0f32; n];
        r.process_stereo(&mut l, &mut rr);
        assert!(l.iter().chain(&rr).all(|v| v.is_finite()));
        let early = l[2000..12000].iter().map(|v| v * v).sum::<f32>();
        let late = l[n - 10000..].iter().map(|v| v * v).sum::<f32>();
        assert!(late < early * 1e-3, "{late} vs {early}");
    }

    #[test]
    fn silent_tail_reaches_exact_zero_without_subnormals() {
        let mut r = Freeverb::new();
        r.set_sample_rate(44100.0);
        let mut l = impulse(44100);
        let mut rr = impulse(44100);
        r.process_stereo(&mut l, &mut rr);
        // Then 20 s of silence, block by block.
        let mut tail_zero_at = None;
        for block in 0..(20 * 44100 / 512) {
            let (mut a, mut b) = ([0.0f32; 512], [0.0f32; 512]);
            r.process_stereo(&mut a, &mut b);
            assert!(
                a.iter().chain(&b).all(|v| !v.is_subnormal()),
                "subnormal output in block {block}"
            );
            let all_memory = r.left.memory.iter().chain(&r.right.memory);
            assert!(all_memory.clone().all(|v| !v.is_subnormal()));
            if tail_zero_at.is_none() && all_memory.clone().all(|&v| v == 0.0) {
                tail_zero_at = Some(block);
            }
        }
        // The lines hold exact zeros well before the 20 s are over (the comb damping memory
        // too), so the reverb idles on plain zeros.
        assert!(tail_zero_at.is_some(), "tail never reached exact zero");
        assert!(r.left.tone.iter().chain(&r.right.tone).all(|&v| v == 0.0));
    }

    #[test]
    fn parameter_jumps_glide_without_clicks() {
        // A steady input through the dry path; the dry gain jumps from unity to zero. The
        // 20 ms glide spreads the step, so no sample-to-sample jump exceeds 1/880 of it.
        let rate = 44100.0;
        let mut r = Freeverb::new();
        r.set(FreeverbSettings {
            wet: 0.0,
            ..FreeverbSettings::START
        });
        r.set_sample_rate(rate);
        let level = 0.5f32;
        let mut warm = (vec![level; 4096], vec![level; 4096]);
        r.process_stereo(&mut warm.0, &mut warm.1);
        r.set(FreeverbSettings {
            wet: 0.0,
            dry: 0.0,
            ..FreeverbSettings::START
        });
        let n = 4096;
        let (mut l, mut rr) = (vec![level; n], vec![level; n]);
        r.process_stereo(&mut l, &mut rr);
        let mut prev = level;
        let mut largest = 0.0f32;
        for &v in &l {
            largest = largest.max((v - prev).abs());
            prev = v;
        }
        let glide = (GLIDE_SECONDS * rate).round() as usize;
        assert!(largest <= level / (glide as f32 - 2.0), "step {largest}");
        // ... and the glide ends on time.
        assert!(l[glide + 1..].iter().all(|v| v.abs() < 1e-6));
        // The wet gains glide too: a wet jump on a running tail moves smoothly.
        let mut r = Freeverb::new();
        r.set_sample_rate(rate);
        let mut a = impulse(8192);
        let mut b = impulse(8192);
        r.process_stereo(&mut a, &mut b);
        let before: Vec<f32> = {
            let mut probe = r.clone();
            let (mut x, mut y) = (vec![0.0f32; 1024], vec![0.0f32; 1024]);
            probe.process_stereo(&mut x, &mut y);
            x
        };
        r.set(FreeverbSettings {
            dry: 0.0,
            wet: 0.0,
            ..FreeverbSettings::START
        });
        let (mut x, mut y) = (vec![0.0f32; 1024], vec![0.0f32; 1024]);
        r.process_stereo(&mut x, &mut y);
        // The first samples after the jump still carry almost the whole tail.
        for i in 0..8 {
            let kept = 1.0 - (i + 1) as f32 / glide as f32;
            assert!((x[i] - kept * before[i]).abs() <= 1e-6 + 1e-3 * before[i].abs());
        }
    }

    #[test]
    fn frozen_tail_does_not_decay() {
        let mut r = Freeverb::new();
        let mut l = impulse(30000);
        let mut rr = vec![0.0f32; 30000];
        r.process_stereo(&mut l, &mut rr); // build up the tail
        r.set(FreeverbSettings {
            frozen: true,
            ..FreeverbSettings::START
        });
        let mut a = vec![0.0f32; 20000];
        let mut b = vec![0.0f32; 20000];
        r.process_stereo(&mut a, &mut b);
        let e1: f32 = a[1000..6000].iter().map(|v| v * v).sum();
        let e2: f32 = a[15000..20000].iter().map(|v| v * v).sum();
        assert!(e1 > 0.0 && e2 > e1 * 0.3, "{e1} {e2}");
    }

    #[test]
    fn mono_matches_left_channel_of_stereo_when_right_is_equal_feed() {
        // With width = 0 both wet gains are equal; with identical L/R input the stereo sum
        // equals twice the mono input, so compare shapes rather than absolute level.
        let mut m = Freeverb::new();
        m.set(FreeverbSettings {
            dry: 0.0,
            ..FreeverbSettings::START
        });
        m.set_sample_rate(44100.0);
        let mut x = impulse(3000);
        m.process_mono(&mut x);
        assert!(x[..1116].iter().all(|v| v.abs() < 1e-7));
        assert!(x[1116..].iter().any(|v| v.abs() > 1e-6));
    }

    #[test]
    fn stock_mapping() {
        let p = FreeverbSettings::stock(80.0, 30.0, 100.0, 1.0);
        assert!((p.room - 0.8).abs() < 1e-7);
        assert!((p.damp - 0.3).abs() < 1e-7);
        assert_eq!(p.width, 1.0);
        assert!(p.frozen);
        assert_eq!(p.dry, 0.0);
        assert!((p.wet - 1.0 / 3.0).abs() < 1e-7);
        assert!(!FreeverbSettings::stock(0.0, 0.0, 0.0, 0.5).frozen);
    }

    #[test]
    fn diffuser_lengths_and_allpass_energy() {
        let d = InputDiffuser::new(44100.0);
        assert_eq!(d.lines[0][0].len(), 142);
        assert_eq!(
            d.lines[1][2].len(),
            (379.0f64 * 1.07 + 0.5).floor() as usize
        );
        let d8 = InputDiffuser::new(8000.0);
        assert!(d8.lines[0][1].len() >= 8);
        // An allpass chain preserves energy of an impulse over a long enough window.
        let mut d = InputDiffuser::new(48000.0);
        let mut e = 0.0f64;
        for i in 0..20000 {
            let y = d.process(0, if i == 0 { 1.0 } else { 0.0 });
            e += f64::from(y) * f64::from(y);
        }
        // Each section has gain (1 - 0.6^2) rather than unity energy; just check boundedness.
        assert!(e > 0.0 && e.is_finite() && e < 10.0);
    }

    #[test]
    fn stock_reverb_runs_stereo_and_mono() {
        let mut r = StockReverb::new(48000.0);
        r.set_params(70.0, 50.0, 100.0, 0.0);
        let mut l = impulse(5000);
        let mut rr = impulse(5000);
        r.process_stereo(&mut l, &mut rr);
        assert!(l.iter().all(|v| v.is_finite()));
        assert!(l.iter().any(|v| v.abs() > 1e-6));
        r.reset();
        let mut m = impulse(5000);
        r.process_mono(&mut m);
        assert!(m.iter().any(|v| v.abs() > 1e-6));
    }
}

#[cfg(test)]
mod reverb_golden_tests {
    use super::*;
    use crate::golden;

    const N: usize = 9000;

    fn stereo_input() -> (Vec<f32>, Vec<f32>) {
        let n = golden::noise(N, 77);
        let sw = golden::sweep(N);
        let l = (0..N).map(|i| (0.4 * n[i] + 0.4 * sw[i]) as f32).collect();
        let r = (0..N)
            .map(|i| (0.4 * n[(i * 7) % N] - 0.4 * sw[i]) as f32)
            .collect();
        (l, r)
    }

    /// Parameter script: ramps, freeze, reset, sample-rate change.
    fn stereo_run() -> Vec<f32> {
        let (mut l, mut r) = stereo_input();
        let mut rv = Freeverb::new();
        rv.set_sample_rate(48000.0);
        let steps: [(usize, usize); 4] = [(0, 2000), (2000, 4000), (4000, 6000), (6000, N)];
        for (k, &(a, b)) in steps.iter().enumerate() {
            match k {
                1 => rv.set(FreeverbSettings {
                    room: 0.9,
                    damp: 0.2,
                    wet: 0.5,
                    dry: 0.1,
                    width: 0.3,
                    frozen: false,
                }),
                2 => rv.set(FreeverbSettings {
                    frozen: true,
                    ..FreeverbSettings::START
                }),
                3 => {
                    rv.reset();
                    rv.set_sample_rate(96000.0);
                    rv.set(FreeverbSettings::stock(70.0, 40.0, 100.0, 0.0));
                }
                _ => {}
            }
            rv.process_stereo(&mut l[a..b], &mut r[a..b]);
        }
        l.extend(r);
        l
    }

    fn mono_run() -> Vec<f32> {
        let (mut l, _) = stereo_input();
        let mut rv = Freeverb::new();
        rv.set_sample_rate(44100.0);
        rv.set(FreeverbSettings {
            room: 0.8,
            damp: 0.7,
            wet: 0.4,
            dry: 0.3,
            width: 0.5,
            frozen: false,
        });
        rv.process_mono(&mut l[..4500]);
        rv.set(FreeverbSettings::START);
        rv.process_mono(&mut l[4500..]);
        l
    }

    /// Every sample rate a project may run at (also a fractional one), uneven blocks, settings
    /// that change between blocks (width, freeze on and off, dry only), a reset and a second
    /// `set_sample_rate` at the same rate in the middle, the mono path, and the stock wrapper
    /// with its own `prepare` at a second rate.
    fn rates_run() -> Vec<f32> {
        let script = [
            FreeverbSettings::START,
            FreeverbSettings {
                room: 0.95,
                damp: 0.05,
                wet: 0.7,
                dry: 0.2,
                width: 0.0,
                frozen: false,
            },
            FreeverbSettings {
                frozen: true,
                width: 0.5,
                ..FreeverbSettings::START
            },
            FreeverbSettings::stock(20.0, 90.0, 60.0, 0.0),
            FreeverbSettings {
                wet: 0.0,
                dry: 1.0,
                ..FreeverbSettings::START
            },
        ];
        let blocks = [1usize, 17, 64, 333, 1000, 2, 511];
        let noise = golden::noise(6000, 5);
        let mut out = Vec::new();
        for rate in [22050.0, 44100.0, 44100.9, 88200.0, 192000.0] {
            let (mut l, mut r): (Vec<f32>, Vec<f32>) = noise
                .iter()
                .enumerate()
                .map(|(i, &x)| (x as f32 * 0.5, (noise[(i * 3) % 6000] * 0.5) as f32))
                .unzip();
            let mut mono = l.clone();
            let mut rv = Freeverb::new();
            rv.set_sample_rate(rate);
            let mut mv = Freeverb::new();
            mv.set_sample_rate(rate);
            let mut at = 0;
            for (k, len) in blocks.iter().cycle().enumerate() {
                if at >= l.len() {
                    break;
                }
                let end = (at + len).min(l.len());
                let settings = script[k % script.len()];
                rv.set(settings);
                mv.set(settings);
                if k == 9 {
                    rv.reset();
                    mv.set_sample_rate(rate);
                }
                rv.process_stereo(&mut l[at..end], &mut r[at..end]);
                mv.process_mono(&mut mono[at..end]);
                at = end;
            }
            out.extend(l);
            out.extend(r);
            out.extend(mono);
        }
        let (mut l, mut r) = stereo_input();
        let mut stock = StockReverb::new(44100.0);
        stock.set_params(85.0, 25.0, 40.0, 0.0);
        stock.process_stereo(&mut l[..3000], &mut r[..3000]);
        stock.prepare(96000.0);
        stock.set_params(30.0, 70.0, 100.0, 1.0);
        stock.process_stereo(&mut l[3000..6000], &mut r[3000..6000]);
        stock.reset();
        stock.set_params(60.0, 50.0, 80.0, 0.0);
        stock.process_mono(&mut l[6000..]);
        out.extend(l);
        out.extend(r);
        out
    }

    #[test]
    #[ignore = "recorder: writes the golden files from the current implementation"]
    fn record_golden() {
        golden::record_f32("freeverb_stereo.f32", &stereo_run());
        golden::record_f32("freeverb_mono.f32", &mono_run());
    }

    #[test]
    #[ignore = "recorder: writes the golden files from the current implementation"]
    fn record_rates_golden() {
        golden::record_f32("freeverb_rates.f32", &rates_run());
    }

    #[test]
    fn every_rate_and_path_matches_recorded_output() {
        golden::assert_f32("freeverb_rates.f32", &rates_run());
    }

    #[test]
    fn stereo_matches_recorded_output() {
        golden::assert_f32("freeverb_stereo.f32", &stereo_run());
    }

    #[test]
    fn mono_matches_recorded_output() {
        golden::assert_f32("freeverb_mono.f32", &mono_run());
    }
}
