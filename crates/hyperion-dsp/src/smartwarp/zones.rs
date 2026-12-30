//! A clip along a time map with its attacks untouched.
//!
//! Every attack has a zone of the map, from a little before it to a little after it, that runs
//! at the clip's own speed; only the sound between the zones is stretched. A frame never shows
//! two attacks: the next one is cut off, and so is what the last one has left in its reach. So
//! an attack is heard once, whole and in its place, whatever the stretch.
//!
//! Every channel goes through together: one set of peaks and one phase turn per peak keep the
//! clip's stereo image where it was.
//!
//! [`play`] plays a layer that has its sound for itself, the low band: what goes on through an
//! attack keeps the phases it is played with, and only what starts there starts with the clip's
//! own. The layers above it have their held notes in common; [`super::partials`] plays them.

use super::analysis::frame_size_for;
use super::timemap::TimeMap;
use crate::spectral::{Complex32, RealFft, periodic_hann};
use core::f64::consts::{PI, TAU};
use core::sync::atomic::{AtomicBool, Ordering};

/// What is played: samples `[from, to)` of the result, read from `channels` along `map`.
pub(crate) struct Passage<'a> {
    /// The material, already at its new pitch.
    pub channels: &'a [Vec<f32>],
    /// Sample rate, Hz.
    pub rate: f64,
    /// Clip samples per sample of `channels` (the pitch ratio the material was read with).
    pub ratio: f64,
    /// Clip time ↔ heard time.
    pub map: &'a TimeMap,
    /// Attacks, in samples of `channels`, ascending.
    pub onsets: &'a [f64],
    /// First sample of the result.
    pub from: i64,
    /// End of the samples of the result.
    pub to: i64,
}

impl Passage<'_> {
    /// Sample of the material heard at sample `at` of the result.
    fn source(&self, at: f64) -> f64 {
        self.map.source(at / self.rate) * self.rate / self.ratio
    }

    /// Sample of the result at which sample `at` of the material is heard.
    fn heard(&self, at: f64) -> f64 {
        self.map.heard(at * self.ratio / self.rate) * self.rate
    }
}

/// Attacks closer together than this are one, seconds.
const TOGETHER: f64 = 0.012;
/// How long a zone goes on after its attack, seconds.
const KEEP: f64 = 0.021;
/// The largest share of the gap between two attacks that the second one's zone takes.
const LEAD_SHARE: f64 = 0.45;
/// The largest share of the gap between two attacks that the first one's zone takes.
const KEEP_SHARE: f64 = 0.25;
/// How long before an attack a frame that does not show it ends, seconds.
const EDGE: f64 = 0.001;
/// Width of the slope that such a frame ends with, and of the one that a frame begins with after
/// the attack before the present one, seconds. A low note may ring in either place: it is cut
/// there, or goes on with another phase, and in a slope as short as [`EDGE`] that is a click.
const SLOPE: f64 = 0.006;
/// The largest share of the sound before the present attack that the slope after the last one
/// takes.
const SLOPE_SHARE: f64 = 0.5;
/// How much the power of a bin grows at an attack that it starts with.
const STARTS: f32 = 4.0;
/// How far per frame (radians) the phases go back to the clip's own while it plays at its own
/// speed.
const SETTLE: f64 = 0.05;
/// The least sum of squared windows that a sample is divided by. 1.5 is usual, and attacks one
/// step of the frames apart leave 0.4. Closer ones can leave samples that no frame shows: there
/// the sound dips, instead of the faint edges of the frames beside them being blown up.
const LEAST_WEIGHT: f32 = 0.25;

/// One attack in samples: its place in the material, where it is heard, and how far its zone
/// reaches before and after it.
#[derive(Debug, Clone, Copy)]
struct Zone {
    own: i64,
    heard: i64,
    lead: i64,
    keep: i64,
}

/// What a frame may show, in samples from its centre.
#[derive(Debug, Clone, Copy)]
struct Cut {
    left: f64,
    right: f64,
    /// Width of the slope on the left.
    rise: f64,
}

impl Cut {
    const NONE: Self = Self {
        left: f64::NEG_INFINITY,
        right: f64::INFINITY,
        rise: 1.0,
    };

    fn whole(self) -> bool {
        self.left == f64::NEG_INFINITY && self.right == f64::INFINITY
    }

    /// Gain at `at` samples from the centre, with a slope of `fall` samples on the right.
    fn gain(self, at: f64, fall: f64) -> f32 {
        let right = ((self.right - at) / fall).clamp(0.0, 1.0);
        let left = ((at - self.left) / self.rise).clamp(0.0, 1.0);
        (right * left) as f32
    }

    /// The same part of the sound seen from `by` samples earlier.
    fn earlier(self, by: f64) -> Self {
        Self {
            left: self.left + by,
            right: self.right + by,
            ..self
        }
    }
}

/// Where a frame is read, what it may show and the zone it is in.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stop {
    /// Sample of the material at its centre.
    pub read: i64,
    cut: Cut,
    /// Which zone, counted along the way.
    pub zone: Option<usize>,
}

/// The way of a passage through its material.
#[derive(Debug, Default)]
pub(super) struct Route {
    rate: f64,
    zones: Vec<Zone>,
    /// Corners of the way, (heard, material) in samples, ascending.
    corners: Vec<(f64, f64)>,
}

impl Route {
    /// The way from sample `first` to sample `last` of the result. A zone begins at most `half`
    /// samples before its attack, half a frame: the first frame in it does not show the attack
    /// yet.
    pub(super) fn new(p: &Passage<'_>, half: i64, (first, last): (i64, i64)) -> Self {
        let whole = |v: f64| (v + 0.5).floor() as i64;
        let mut zones: Vec<Zone> = Vec::new();
        for &onset in p.onsets {
            let (own, heard) = (whole(onset), whole(p.heard(onset)));
            if heard < p.from - 4 * half || heard >= p.to + 4 * half {
                continue;
            }
            let mut lead = half;
            if let Some(before) = zones.last_mut() {
                let gap = (own - before.own).min(heard - before.heard) as f64;
                if gap <= TOGETHER * p.rate {
                    continue;
                }
                lead = lead.min((LEAD_SHARE * gap) as i64);
                before.keep = before.keep.min((KEEP_SHARE * gap) as i64);
            }
            zones.push(Zone {
                own,
                heard,
                lead,
                keep: (KEEP * p.rate) as i64,
            });
        }

        // The corners of the zones, and those of the map itself away from them.
        let near = 0.02 * p.rate;
        let anchors = p.map.anchors().iter();
        let anchors: Vec<(f64, f64)> = anchors
            .map(|a| (a.heard * p.rate, a.source * p.rate / p.ratio))
            .collect();
        let mut corners: Vec<(f64, f64)> = Vec::new();
        for i in 0..=zones.len() {
            let mut open = f64::NEG_INFINITY;
            let mut open_own = f64::NEG_INFINITY;
            if let Some(z) = i.checked_sub(1).map(|i| zones[i]) {
                corners.push(((z.heard - z.lead) as f64, (z.own - z.lead) as f64));
                (open, open_own) = ((z.heard + z.keep) as f64, (z.own + z.keep) as f64);
                corners.push((open, open_own));
            }
            let (close, close_own) = zones.get(i).map_or((f64::INFINITY, f64::INFINITY), |z| {
                ((z.heard - z.lead) as f64, (z.own - z.lead) as f64)
            });
            corners.extend(anchors.iter().filter(|&&(heard, own)| {
                heard > open + near
                    && heard < close - near
                    && own > open_own + near
                    && own < close_own - near
            }));
        }
        // Beyond the last corner on either side the map goes on.
        let end = |at: i64| (at as f64, p.source(at as f64));
        if let Some(&corner) = corners.first() {
            let (heard, own) = end(first - 10);
            if heard < corner.0 - near && own < corner.1 {
                corners.insert(0, (heard, own));
            }
        }
        if let Some(&corner) = corners.last() {
            let (heard, own) = end(last + 10);
            if heard > corner.0 + near && own > corner.1 {
                corners.push((heard, own));
            }
        }
        Self {
            rate: p.rate,
            zones,
            corners,
        }
    }

    /// The place of the material heard at sample `at`, outside the zones.
    fn own(&self, at: f64) -> i64 {
        let i = self.corners.partition_point(|c| c.0 <= at);
        let own = match (
            i.checked_sub(1).map(|i| self.corners[i]),
            self.corners.get(i),
        ) {
            (Some(a), Some(b)) => a.1 + (at - a.0) * (b.1 - a.1) / (b.0 - a.0),
            (None, Some(b)) => b.1 - (b.0 - at),
            (Some(a), None) => a.1 + (at - a.0),
            (None, None) => at,
        };
        (own + 1.0e-6).floor() as i64
    }

    /// The frame heard around sample `at`, `half` samples to either side.
    pub(super) fn stop(&self, at: i64, half: i64) -> Stop {
        let next = self.zones.partition_point(|z| z.heard - z.lead <= at);
        let zone = next
            .checked_sub(1)
            .filter(|&i| at <= self.zones[i].heard + self.zones[i].keep);
        let read = match zone {
            Some(i) => at - self.zones[i].heard + self.zones[i].own,
            None => self.own(at as f64),
        };
        let mut cut = Cut::NONE;
        if let Some(z) = self.zones.get(next) {
            let right = (z.own - read).min(z.heard - at) as f64 - EDGE * self.rate;
            if right < half as f64 {
                cut.right = right;
            }
        }
        if let Some([last, now]) = next
            .checked_sub(2)
            .and_then(|i| self.zones[i..].first_chunk::<2>())
        {
            // Of the attack before this one, only what is long past it.
            let gap = (now.own - last.own).min(now.heard - last.heard) as f64;
            let tail = gap - (0.4 * gap).min(TOGETHER * self.rate);
            let back = ((now.lead + half) as f64).min(tail);
            let left = -((read - now.own).min(at - now.heard) as f64 + back);
            if left > -half as f64 {
                cut.left = left;
                let rise = (SLOPE_SHARE * back).min(SLOPE * self.rate);
                cut.rise = rise.max(EDGE * self.rate);
            }
        }
        Stop { read, cut, zone }
    }
}

/// The samples around `centre` (silence outside the material), weighted.
pub(super) fn load(x: &[f32], centre: i64, weight: &[f32], out: &mut [f32]) {
    let start = centre - weight.len() as i64 / 2;
    for (i, (o, w)) in out.iter_mut().zip(weight).enumerate() {
        *o = usize::try_from(start + i as i64)
            .ok()
            .and_then(|s| x.get(s))
            .map_or(0.0, |v| v * w);
    }
}

/// `phase` in -π..π.
pub(super) fn wrap_phase(phase: f64) -> f64 {
    phase - TAU * ((phase + PI) / TAU).floor()
}

/// The part of `window` that `cut` leaves.
fn weigh(window: &[f32], cut: Cut, fall: f64, out: &mut Vec<f32>) {
    out.clear();
    out.extend_from_slice(window);
    if !cut.whole() {
        let half = (window.len() / 2) as f64;
        for (i, w) in out.iter_mut().enumerate() {
            *w *= cut.gain(i as f64 - half, fall);
        }
    }
}

/// One channel of [`Frames`].
struct Voice<'a> {
    x: &'a [f32],
    /// Another layer that is heard with it, and how much of it.
    other: Option<(&'a [f32], f32)>,
    /// The spectra of this frame, of the one before it and of the one its frequencies are
    /// measured against.
    now: Vec<Complex32>,
    last: Vec<Complex32>,
    earlier: Vec<Complex32>,
}

impl Voice<'_> {
    /// The samples around `centre`, weighted.
    fn read(&self, centre: i64, weight: &[f32], out: &mut [f32]) {
        load(self.x, centre, weight, out);
        let Some((other, share)) = self.other else {
            return;
        };
        let start = centre - weight.len() as i64 / 2;
        for (i, (o, w)) in out.iter_mut().zip(weight).enumerate() {
            let at = usize::try_from(start + i as i64).ok();
            *o += at.and_then(|s| other.get(s)).map_or(0.0, |v| share * v * w);
        }
    }
}

/// A peak of a frame.
#[derive(Debug, Clone, Copy)]
pub(super) struct Peak {
    /// Its bin.
    pub bin: usize,
    /// The last bin that goes with it; the first one follows the last one of the peak before.
    pub to: usize,
    /// Its magnitude, all channels together.
    pub loudness: f32,
    /// The channel that is loudest there: it tells the phase for all of them.
    channel: usize,
}

/// The frames of a passage, one after the other, all channels together.
pub(super) struct Frames<'a> {
    /// Half a frame, samples.
    pub half: i64,
    /// From one frame to the next, samples of the result.
    pub hop: i64,
    /// The peaks that [`find_peaks`](Self::find_peaks) found, the lowest first.
    pub peaks: Vec<Peak>,
    /// Width of the slope before the next attack, samples.
    fall: f64,
    fft: RealFft,
    window: Vec<f32>,
    /// The window as this frame is cut, and as the extra one before it is.
    weight: Vec<f32>,
    before: Vec<f32>,
    frame: Vec<f32>,
    spectrum: Vec<Complex32>,
    magnitudes: Vec<f32>,
    tops: Vec<usize>,
    voices: Vec<Voice<'a>>,
}

impl<'a> Frames<'a> {
    /// Frames of about `seconds` (rounded to a power of two). `None` without a channel.
    pub(super) fn new(p: &Passage<'a>, seconds: f64) -> Option<Self> {
        let n = frame_size_for(seconds * p.rate);
        let fft = RealFft::new(n).ok().filter(|_| !p.channels.is_empty())?;
        let mut window = vec![0.0f32; n];
        periodic_hann(&mut window);
        let silence = vec![Complex32::new(0.0, 0.0); n / 2 + 1];
        let voice = |x: &'a Vec<f32>| Voice {
            x,
            other: None,
            now: silence.clone(),
            last: silence.clone(),
            earlier: silence.clone(),
        };
        Some(Self {
            half: n as i64 / 2,
            hop: n as i64 / 4,
            peaks: Vec::new(),
            fall: SLOPE * p.rate,
            fft,
            window,
            weight: Vec::with_capacity(n),
            before: Vec::with_capacity(n),
            frame: vec![0.0; n],
            magnitudes: vec![0.0; silence.len()],
            tops: Vec::new(),
            voices: p.channels.iter().map(voice).collect(),
            spectrum: silence,
        })
    }

    /// Hears `share` of another layer with the passage's own.
    pub(super) fn hear_too(&mut self, layer: &'a [Vec<f32>], share: f32) {
        for (v, x) in self.voices.iter_mut().zip(layer) {
            v.other = Some((x, share));
        }
    }

    /// Bins of a spectrum.
    pub(super) fn bins(&self) -> usize {
        self.spectrum.len()
    }

    /// The first and the last frame that `p` needs, samples of the result.
    pub(super) fn ends(&self, p: &Passage<'_>) -> (i64, i64) {
        let (half, hop) = (self.half, self.hop);
        let first = (p.from - half).div_euclid(hop) * hop;
        (first, ((p.to + half).div_euclid(hop) + 1) * hop)
    }

    /// Takes the frame at `stop`.
    pub(super) fn take(&mut self, stop: Stop) {
        weigh(&self.window, stop.cut, self.fall, &mut self.weight);
        for v in &mut self.voices {
            std::mem::swap(&mut v.now, &mut v.last);
            v.read(stop.read, &self.weight, &mut self.frame);
            self.fft.forward(&self.frame, &mut v.now);
        }
    }

    /// Gets ready to measure the frequencies of the frame at `stop`, taken last, and returns the
    /// samples they are measured over: the way since the frame at `before` when that is long
    /// enough to be exact and short enough to be clear, else a shorter one to an extra frame.
    pub(super) fn compare(&mut self, stop: Stop, before: Stop) -> i64 {
        let way = stop.read - before.read;
        let short = self.hop / 4;
        let clear = (short / 2..=self.half).contains(&way);
        if way == self.hop || (clear && stop.cut.whole() && before.cut.whole()) {
            for v in &mut self.voices {
                v.earlier.copy_from_slice(&v.last);
            }
            return way;
        }
        let cut = stop.cut.earlier(short as f64);
        weigh(&self.window, cut, self.fall, &mut self.before);
        for v in &mut self.voices {
            v.read(stop.read - short, &self.before, &mut self.frame);
            self.fft.forward(&self.frame, &mut v.earlier);
        }
        short
    }

    /// Finds the [`peaks`](Self::peaks) of the frame taken last: local maxima over two bins on
    /// either side. The bins of two peaks meet at the lowest one between them.
    pub(super) fn find_peaks(&mut self) {
        let mag = &mut self.magnitudes;
        mag.fill(0.0);
        for v in &self.voices {
            for (m, c) in mag.iter_mut().zip(&v.now) {
                *m += c.norm_sqr().sqrt();
            }
        }
        let tops = &mut self.tops;
        tops.clear();
        for k in 2..mag.len().saturating_sub(2) {
            let v = mag[k];
            if v > mag[k - 1] && v >= mag[k + 1] && v > mag[k - 2] && v >= mag[k + 2] {
                tops.push(k);
            }
        }
        if tops.is_empty() {
            // Silence or a slope: everything goes with the loudest bin.
            tops.extend((0..mag.len()).max_by(|&a, &b| mag[a].total_cmp(&mag[b])));
        }
        self.peaks.clear();
        for (i, &bin) in tops.iter().enumerate() {
            let to = tops.get(i + 1).map_or(mag.len() - 1, |&next| {
                (bin..next).fold(bin, |low, j| if mag[j] < mag[low] { j } else { low })
            });
            let power = |c: usize| self.voices[c].now[bin].norm_sqr();
            let louder = |a, b| if power(b) > power(a) { b } else { a };
            self.peaks.push(Peak {
                bin,
                to,
                loudness: mag[bin],
                channel: (0..self.voices.len()).fold(0, louder),
            });
        }
    }

    /// The frequency of a peak, radians per sample, from the `step` samples that
    /// [`compare`](Self::compare) returned; and by how much more its phase is turned from the
    /// clip's own than in the frame before, so that it goes on from there at that frequency.
    pub(super) fn advance(&self, peak: Peak, step: i64) -> (f64, f64) {
        let v = &self.voices[peak.channel];
        let phase = |spectrum: &[Complex32]| f64::from(spectrum[peak.bin].arg());
        let now = phase(&v.now);
        let bin = PI * peak.bin as f64 / self.half as f64;
        let over = step as f64;
        let frequency = bin + wrap_phase(now - phase(&v.earlier) - bin * over) / over;
        if step == self.hop {
            // The clip's own speed.
            return (frequency, 0.0);
        }
        let next = phase(&v.last) + self.hop as f64 * frequency;
        (frequency, wrap_phase(next - now))
    }

    /// The power of every bin of a whole frame around sample `centre` of the material.
    fn power(&mut self, centre: i64) -> Vec<f32> {
        let mut sum = vec![0.0f32; self.bins()];
        for v in &self.voices {
            v.read(centre, &self.window, &mut self.frame);
            self.fft.forward(&self.frame, &mut self.spectrum);
            for (s, c) in sum.iter_mut().zip(&self.spectrum) {
                *s += c.norm_sqr();
            }
        }
        sum
    }

    /// Adds the frame taken last to `sum` around sample `at`, every bin times its factor.
    pub(super) fn lay(
        &mut self,
        at: i64,
        factors: impl Iterator<Item = Complex32> + Clone,
        sum: &mut Sum,
    ) {
        for (c, v) in self.voices.iter().enumerate() {
            for ((o, a), f) in self.spectrum.iter_mut().zip(&v.now).zip(factors.clone()) {
                *o = a * f;
            }
            self.fft.inverse(&self.spectrum, &mut self.frame);
            sum.add(c, at - self.half, &self.frame, &self.weight);
        }
    }

    /// Adds the frame at `stop` to `sum` around sample `at` as it is.
    pub(super) fn copy(&mut self, at: i64, stop: Stop, sum: &mut Sum) {
        weigh(&self.window, stop.cut, self.fall, &mut self.weight);
        for (c, v) in self.voices.iter().enumerate() {
            v.read(stop.read, &self.weight, &mut self.frame);
            sum.add(c, at - self.half, &self.frame, &self.weight);
        }
    }
}

/// The frames laid over each other.
pub(super) struct Sum {
    from: i64,
    channels: Vec<Vec<f32>>,
    /// Sum of the squared windows.
    weight: Vec<f32>,
}

impl Sum {
    pub(super) fn new(p: &Passage<'_>) -> Self {
        let count = (p.to - p.from).max(0) as usize;
        Self {
            from: p.from,
            channels: vec![vec![0.0; count]; p.channels.len()],
            weight: vec![0.0; count],
        }
    }

    /// Adds a frame whose first sample is sample `first` of the result, weighted once more.
    fn add(&mut self, channel: usize, first: i64, frame: &[f32], weight: &[f32]) {
        let (count, n) = (self.weight.len() as i64, frame.len() as i64);
        let start = first - self.from;
        let from = (-start).clamp(0, n);
        let to = (count - start).clamp(from, n);
        if from == to {
            return;
        }
        let place = (start + from) as usize..(start + to) as usize;
        let (from, to) = (from as usize, to as usize);
        let (frame, weight) = (&frame[from..to], &weight[from..to]);
        let out = &mut self.channels[channel][place.clone()];
        for ((y, v), w) in out.iter_mut().zip(frame).zip(weight) {
            *y += v * w;
        }
        if channel == 0 {
            for (sum, w) in self.weight[place].iter_mut().zip(weight) {
                *sum += w * w;
            }
        }
    }

    /// The samples of the passage.
    pub(super) fn finish(mut self) -> Vec<Vec<f32>> {
        for y in &mut self.channels {
            for (y, &w) in y.iter_mut().zip(&self.weight) {
                *y /= w.max(LEAST_WEIGHT);
            }
        }
        self.channels
    }
}

/// How far a bin's phase is turned from the clip's own to the one it is played with.
#[derive(Debug, Clone, Copy)]
struct Turn {
    angle: f64,
    factor: Complex32,
}

impl Turn {
    const NONE: Self = Self {
        angle: 0.0,
        factor: Complex32::new(1.0, 0.0),
    };

    fn by(angle: f64) -> Self {
        Self {
            angle,
            factor: Complex32::from_polar(1.0, angle as f32),
        }
    }
}

/// Plays a layer that has its sound for itself, in frames of about `seconds`. Once `cancel` is
/// set it stops within 64 frames and returns what it has (the caller drops it).
///
/// A partial that goes on through an attack keeps the phase it is played with. Bent so that it
/// comes to the attack with the clip's own, as [`super::partials`] does it, a low note would
/// waver in pitch: half a turn in 0.2 s is 10 cents at 440 Hz, but 75 at 55 Hz.
pub(crate) fn play(p: &Passage<'_>, seconds: f64, cancel: Option<&AtomicBool>) -> Vec<Vec<f32>> {
    let mut sum = Sum::new(p);
    let Some(mut frames) = Frames::new(p, seconds) else {
        return sum.finish();
    };
    let (half, hop) = (frames.half, frames.hop);
    let (first, last) = frames.ends(p);
    let route = Route::new(p, half, (first, last));
    let mut turns = vec![Turn::NONE; frames.bins()];
    let mut previous: Option<Stop> = None;
    for (m, at) in (first..=last).step_by(hop as usize).enumerate() {
        if m.is_multiple_of(64) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let stop = route.stop(at, half);
        frames.take(stop);
        if let Some(before) = previous {
            let way = stop.read - before.read;
            if way != hop {
                let step = frames.compare(stop, before);
                frames.find_peaks();
                let mut from = 0;
                for &peak in &frames.peaks {
                    let (_, growth) = frames.advance(peak, step);
                    let turn = Turn::by(wrap_phase(turns[peak.bin].angle + growth));
                    turns[from..=peak.to].fill(turn);
                    from = peak.to + 1;
                }
            }
            if stop.zone.is_none() && (way - hop).abs() <= 1 {
                for t in turns.iter_mut().filter(|t| t.angle != 0.0) {
                    *t = Turn::by(t.angle - t.angle.clamp(-SETTLE, SETTLE));
                }
            }
            if let Some(zone) = stop.zone.filter(|_| before.zone != stop.zone) {
                // What starts with the attack starts with the clip's own phase.
                let own = route.zones[zone].own;
                let after = frames.power(own + hop);
                let before = frames.power(own - half - (EDGE * p.rate) as i64);
                for ((t, a), b) in turns.iter_mut().zip(after).zip(before) {
                    if a > STARTS * b + 1.0e-12 {
                        *t = Turn::NONE;
                    }
                }
            }
        }
        frames.lay(at, turns.iter().map(|t| t.factor), &mut sum);
        previous = Some(stop);
    }
    sum.finish()
}

#[cfg(test)]
mod tests {
    use super::super::partials::Partials;
    use super::super::timemap::Anchor;
    use super::*;

    const RATE: f64 = 48_000.0;

    /// A layer that has its sound for itself, and one played with the turns that were found for
    /// all who share it; with the length of its frames, seconds.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Way {
        Alone(f64),
        Shared(f64),
    }

    const WAYS: [Way; 3] = [Way::Alone(0.05), Way::Shared(0.1), Way::Shared(0.05)];

    impl Way {
        fn play(self, p: &Passage<'_>, cancel: Option<&AtomicBool>) -> Vec<f32> {
            let mut y = match self {
                Self::Alone(seconds) => play(p, seconds, cancel),
                Self::Shared(seconds) => {
                    Partials::find(p, &[], 0.1, cancel).play(p, seconds, cancel)
                }
            };
            y.remove(0)
        }
    }

    fn music(seconds: f64) -> Vec<f32> {
        (0..(seconds * RATE) as usize)
            .map(|i| {
                let t = i as f64 / RATE;
                let tone = |hz: f64| (TAU * hz * t).sin();
                (0.12 * tone(220.0) + 0.1 * tone(554.4) + 0.08 * tone(1318.5)) as f32
            })
            .collect()
    }

    /// Clicks of 3 ms at `at` seconds, each a decaying 3 kHz burst.
    fn add_hits(x: &mut [f32], at: &[f64]) {
        for &t in at {
            let start = (t * RATE).round() as usize;
            for i in 0..(0.02 * RATE) as usize {
                let s = i as f64 / RATE;
                if let Some(v) = x.get_mut(start + i) {
                    *v += (0.7 * (TAU * 3000.0 * s).cos() * (-s / 0.003).exp()) as f32;
                }
            }
        }
    }

    fn passage<'a>(
        channels: &'a [Vec<f32>],
        map: &'a TimeMap,
        onsets: &'a [f64],
        seconds: f64,
    ) -> Passage<'a> {
        Passage {
            channels,
            rate: RATE,
            ratio: 1.0,
            map,
            onsets,
            from: 0,
            to: (seconds * RATE) as i64,
        }
    }

    #[test]
    fn at_its_own_speed_the_clip_comes_back_sample_for_sample() {
        let hits = [0.25, 0.5, 0.61, 1.0, 1.02, 1.5];
        let mut x = [music(2.0)];
        add_hits(&mut x[0], &hits);
        let onsets: Vec<f64> = hits.iter().map(|t| t * RATE).collect();
        let map = TimeMap::new(vec![
            Anchor::new(0.0, 0.0, false),
            Anchor::new(2.0, 2.0, false),
        ]);
        for way in WAYS {
            let y = way.play(&passage(&x, &map, &onsets, 2.0), None);
            let worst = x[0]
                .iter()
                .zip(&y)
                .fold(0.0f32, |worst, (a, b)| worst.max((a - b).abs()));
            assert!(worst < 2.0e-4, "{way:?}: {worst}");
        }
    }

    #[test]
    fn a_hit_is_heard_once_whole_and_in_its_place() {
        // Every second hit is moved by 30 ms, and the whole goes a tenth slower.
        let hits: Vec<f64> = (1..12).map(|k| 0.25 * f64::from(k)).collect();
        let mut x = [vec![0.0f32; (3.2 * RATE) as usize]];
        add_hits(&mut x[0], &hits);
        let onsets: Vec<f64> = hits.iter().map(|t| t * RATE).collect();
        let heard = |k: usize, t: f64| 1.1 * t + if k % 2 == 1 { 0.03 } else { 0.0 };
        let mut anchors = vec![Anchor::new(0.0, 0.0, false)];
        anchors.extend(
            hits.iter()
                .enumerate()
                .map(|(k, &t)| Anchor::new(t, heard(k, t), true)),
        );
        let map = TimeMap::new(anchors);
        let burst = |x: &[f32], t: f64| {
            let from = (t * RATE).round() as usize;
            x[from..from + 480].to_vec()
        };
        for way in WAYS {
            let y = way.play(&passage(&x, &map, &onsets, 3.3), None);
            // Long frames still see the end of a hit after its zone.
            let limit = if way == Way::Shared(0.1) { 0.1 } else { 0.02 };
            for (k, &t) in hits.iter().enumerate() {
                let (a, b) = (burst(&x[0], t), burst(&y, heard(k, t)));
                let worst = a
                    .iter()
                    .zip(&b)
                    .fold(0.0f32, |worst, (a, b)| worst.max((a - b).abs()));
                assert!(worst < limit, "{way:?}: hit {k} is off by {worst}");
            }
            // Nothing between the hits: no second copy, no echo before them.
            for k in 0..hits.len() - 1 {
                let from = ((heard(k, hits[k]) + 0.04) * RATE) as usize;
                let to = ((heard(k + 1, hits[k + 1]) - 0.002) * RATE) as usize;
                let loudest = y[from..to].iter().fold(0.0f32, |a, v| a.max(v.abs()));
                assert!(loudest < 0.02, "{way:?}: {loudest} after hit {k}");
            }
        }
    }

    #[test]
    fn a_held_tone_stays_steady_through_hits_that_move() {
        let hits: Vec<f64> = (1..12).map(|k| 0.25 * f64::from(k)).collect();
        let x = [music(3.2)];
        let onsets: Vec<f64> = hits.iter().map(|t| t * RATE).collect();
        let mut anchors = vec![Anchor::new(0.0, 0.0, false)];
        anchors.extend(hits.iter().map(|&t| Anchor::new(t, 0.92 * t, true)));
        let map = TimeMap::new(anchors);
        let level = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt();
        let whole = level(&x[0][4_800..120_000]);
        for way in WAYS {
            let y = way.play(&passage(&x, &map, &onsets, 2.8), None);
            for block in y[14_400..124_800].chunks_exact(4_800) {
                let db = 20.0 * (level(block) / whole).log10();
                assert!(db.abs() < 0.6, "{way:?}: {db} dB");
            }
        }
    }

    #[test]
    fn a_note_that_still_rings_is_cut_without_a_click() {
        // Pairs of notes 40 ms apart, the second one played 6 ms early: the frames around it leave
        // out the start of the first note, whose tone rings on.
        let first = |k: usize| 0.3 + 0.5 * k as f64;
        let notes: Vec<f64> = (0..4).flat_map(|k| [first(k), first(k) + 0.04]).collect();
        let heard: Vec<f64> = (0..4).flat_map(|k| [first(k), first(k) + 0.034]).collect();
        let onsets: Vec<f64> = notes.iter().map(|t| t * RATE).collect();
        let mut anchors = vec![Anchor::new(0.0, 0.0, false)];
        anchors.extend(
            notes
                .iter()
                .zip(&heard)
                .map(|(&t, &h)| Anchor::new(t, h, true)),
        );
        anchors.push(Anchor::new(2.4, 2.394, false));
        let map = TimeMap::new(anchors);
        // The layers with common turns begin above the low band. There the first note jumps in
        // phase where the second one starts, by what the pair is moved.
        let (low, shared) = ([Way::Alone(0.05), Way::Alone(0.1)], [Way::Shared(0.1)]);
        let cases: [(f64, f64, &[Way], f32); 3] = [
            (55.0, 0.15, &low, 1.2),
            (110.0, 0.2, &low, 1.2),
            (165.0, 0.2, &shared, 2.0),
        ];
        for (hz, decay, ways, limit) in cases {
            let mut x = [vec![0.0f32; (2.4 * RATE) as usize]];
            for t in &notes {
                let start = (t * RATE).round() as usize;
                for (i, v) in x[0][start..].iter_mut().enumerate() {
                    let s = i as f64 / RATE;
                    let rise = (s / 0.004).min(1.0);
                    let rise = rise * (0.5 - 0.5 * (PI * rise).cos());
                    *v += (0.6 * rise * (TAU * hz * s).sin() * (-s / decay).exp()) as f32;
                }
            }
            // A click bends the curve of the sound far more than the notes do.
            let bend = |x: &[f32], i: usize| (x[i + 1] - 2.0 * x[i] + x[i - 1]).abs();
            let own = (1..x[0].len() - 1).fold(0.0f32, |most, i| most.max(bend(&x[0], i)));
            for &way in ways {
                let y = way.play(&passage(&x, &map, &onsets, 2.3), None);
                let starts = |i: usize| {
                    let near = |h: &f64| (-10.0..210.0).contains(&(i as f64 - h * RATE));
                    heard.iter().any(near)
                };
                let most = (1..y.len() - 1)
                    .filter(|&i| !starts(i))
                    .fold(0.0f32, |most, i| most.max(bend(&y, i)));
                assert!(most < limit * own, "{way:?}, {hz} Hz: {most} against {own}");
            }
        }
    }

    #[test]
    fn attacks_closer_than_the_frames_leave_no_spike() {
        // Two attacks 26 ms apart are played 46 ms apart. No long frame may show the middle.
        let x = [music(1.2)];
        let bend = |x: &[f32], i: usize| (x[i + 1] - 2.0 * x[i] + x[i - 1]).abs();
        let most = |x: &[f32]| {
            (9_600..33_600).fold((0.0f32, 0.0f32), |(level, curve), i| {
                (level.max(x[i].abs()), curve.max(bend(x, i)))
            })
        };
        let own = most(&x[0]);
        for k in 0..8 {
            let first = 0.3 + f64::from(k) * 128.0 / RATE;
            let onsets = [first * RATE, (first + 0.026) * RATE];
            let map = TimeMap::new(vec![
                Anchor::new(0.0, 0.0, false),
                Anchor::new(first, first, true),
                Anchor::new(first + 0.026, first + 0.046, true),
                Anchor::new(1.2, 1.22, false),
            ]);
            let y = Way::Shared(0.1).play(&passage(&x, &map, &onsets, 1.0), None);
            let got = most(&y);
            assert!(got.0 < 1.25 * own.0, "{k}: {} against {}", got.0, own.0);
            assert!(got.1 < 6.0 * own.1, "{k}: {} against {}", got.1, own.1);
        }
    }

    #[test]
    fn it_stops_when_it_is_cancelled() {
        let x = [music(8.0)];
        let map = TimeMap::default();
        let cancel = AtomicBool::new(true);
        let y = play(&passage(&x, &map, &[], 8.0), 0.05, Some(&cancel));
        assert!(y[0].iter().all(|v| *v == 0.0));
    }
}
