//! The held notes of a passage, kept steady in the layers that share them.
//!
//! The split into held sound and hits is never clean: around a hit, the layer of the hits has a
//! part of every note that is held there. Stretched each for itself, the two parts of a note
//! come out of step and the note wavers at every hit. So the turns of the phases are found once
//! ([`Partials::find`]) and both layers are played with them ([`Partials::play`]), each in
//! frames of its own length.
//!
//! In the zone of an attack nothing is turned: the hit is a plain copy of the clip, and so is
//! every note under it. From one zone to the next a partial is turned as the stretch asks, and
//! bent over the whole way so that it comes to the next zone with the clip's own phase again.
//! That is half a turn at most: a few cents above the low band while the hits are a quarter of a
//! second apart. In a roll they are only one or two frames apart, and there a note that is held
//! under them wavers: the hits come first.

use super::zones::{Frames, Passage, Route, Stop, Sum, wrap_phase};
use crate::spectral::Complex32;
use core::sync::atomic::{AtomicBool, Ordering};

/// How much of the hits is heard next to the held layer while the turns are found. Where that
/// layer is silent, as it is between the hits of a drum loop, their own ring is held steady.
const HITS: f32 = 0.1;

/// The bins around one peak of a frame; the first one follows the last one of the region before.
#[derive(Debug, Clone, Copy)]
struct Region {
    /// The last bin.
    to: u32,
    /// How far the phases are turned from the clip's own, radians.
    turn: f32,
    /// Radians per sample.
    frequency: f32,
}

/// How a region goes on from the frame before.
struct Link {
    /// The region its peak comes from.
    before: usize,
    /// By how much more it is turned than that one, radians.
    growth: f64,
    /// Magnitude of its peak.
    loudness: f32,
    /// Whether a partial that is bent went through it.
    taken: bool,
}

/// How the partials of a passage are turned, frame by frame.
#[derive(Default)]
pub(super) struct Partials {
    route: Route,
    /// Where the first frame is heard, and the samples of the result from one to the next.
    first: i64,
    hop: i64,
    bins: usize,
    /// Where every frame is read, and its first region.
    frames: Vec<(i64, usize)>,
    regions: Vec<Region>,
}

impl Partials {
    /// Finds them in the held layer `p` and [`HITS`] of the layer `hits`, in frames of about
    /// `seconds`. Once `cancel` is set it stops within 64 frames; what it has then is of no use.
    pub(super) fn find<'a>(
        p: &Passage<'a>,
        hits: &'a [Vec<f32>],
        seconds: f64,
        cancel: Option<&AtomicBool>,
    ) -> Self {
        let Some(mut frames) = Frames::new(p, seconds) else {
            return Self::default();
        };
        frames.hear_too(hits, HITS);
        let (first, last) = frames.ends(p);
        let mut found = Self {
            route: Route::new(p, frames.half, (first, last)),
            first,
            hop: frames.hop,
            bins: frames.bins(),
            ..Self::default()
        };
        // The first region after the last zone, and how it and all after it go on.
        let mut open = 0;
        let mut links: Vec<Link> = Vec::new();
        let mut previous: Option<Stop> = None;
        for (m, at) in (first..=last).step_by(found.hop as usize).enumerate() {
            if m.is_multiple_of(64) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break;
            }
            let stop = found.route.stop(at, frames.half);
            frames.take(stop);
            frames.find_peaks();
            let step = previous.map_or(found.hop, |before| frames.compare(stop, before));
            let arrive = found.regions.len();
            let mut before = found.frames.last().map_or(0, |f| f.1);
            for &peak in &frames.peaks {
                while before + 1 < arrive && (found.regions[before].to as usize) < peak.bin {
                    before += 1;
                }
                let (frequency, growth) = frames.advance(peak, step);
                let turn = found.regions[..arrive]
                    .get(before)
                    .map_or(0.0, |r| wrap_phase(f64::from(r.turn) + growth));
                links.push(Link {
                    before,
                    growth,
                    loudness: peak.loudness,
                    taken: false,
                });
                found.regions.push(Region {
                    to: peak.to as u32,
                    turn: turn as f32,
                    frequency: frequency as f32,
                });
            }
            found.frames.push((stop.read, arrive));
            if stop.zone.is_some() || previous.is_none() {
                if previous.is_some_and(|before| before.zone != stop.zone) {
                    found.land(open, arrive, &mut links);
                }
                for r in &mut found.regions[arrive..] {
                    r.turn = 0.0;
                }
                open = found.regions.len();
                links.clear();
            }
            previous = Some(stop);
        }
        found
    }

    /// Bends the partials on their way since the last zone, from region `open` on, so that they
    /// come to the frame that begins with region `arrive` with the clip's own phases. The loudest
    /// go first; one that comes from the way of a louder one is bent from there on.
    fn land(&mut self, open: usize, arrive: usize, links: &mut [Link]) {
        let mut ends: Vec<usize> = (arrive..self.regions.len()).collect();
        let loudness = |r: usize| links[r - open].loudness;
        ends.sort_by(|&a, &b| loudness(b).total_cmp(&loudness(a)));
        let mut way = Vec::new();
        for end in ends {
            way.clear();
            let mut r = end;
            while r >= open && !links[r - open].taken {
                links[r - open].taken = true;
                way.push(r);
                r = links[r - open].before;
            }
            let start = f64::from(self.regions[r].turn);
            let grown: f64 = way.iter().map(|&r| links[r - open].growth).sum();
            let bend = wrap_phase(start + grown) / way.len() as f64;
            let mut turn = start;
            for &r in way.iter().rev() {
                turn += links[r - open].growth - bend;
                self.regions[r].turn = wrap_phase(turn) as f32;
            }
        }
        // What none of them comes from goes on as it did.
        for (r, link) in (open..).zip(&*links) {
            if !link.taken {
                let turn = f64::from(self.regions[link.before].turn) + link.growth;
                self.regions[r].turn = wrap_phase(turn) as f32;
            }
        }
    }

    /// Plays `p`, a layer of the passage they were found in, with them, in frames of about
    /// `seconds`: as long as those they were found in, or shorter. Once `cancel` is set it stops
    /// within 64 frames and returns what it has (the caller drops it).
    pub(super) fn play(
        &self,
        p: &Passage<'_>,
        seconds: f64,
        cancel: Option<&AtomicBool>,
    ) -> Vec<Vec<f32>> {
        let mut sum = Sum::new(p);
        let frames = Frames::new(p, seconds).filter(|_| !self.frames.is_empty());
        let Some(mut frames) = frames else {
            return sum.finish();
        };
        let (first, last) = frames.ends(p);
        let times = (self.bins - 1) / (frames.bins() - 1);
        let mut factors = Vec::with_capacity(frames.bins());
        for (m, at) in (first..=last).step_by(frames.hop as usize).enumerate() {
            if m.is_multiple_of(64) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break;
            }
            let stop = self.route.stop(at, frames.half);
            // The frame at or before this one whose turns are known.
            let i = (at - self.first).div_euclid(self.hop);
            let i = i.clamp(0, self.frames.len() as i64 - 1);
            let (read, from) = self.frames[i as usize];
            let to = self.frames.get(i as usize + 1);
            let regions = &self.regions[from..to.map_or(self.regions.len(), |f| f.1)];
            // From there on the partials go on at their frequencies for as long as more is heard
            // than read.
            let longer = (at - self.first - i * self.hop) - (stop.read - read);
            if stop.zone.is_some() || (longer == 0 && regions.iter().all(|r| r.turn == 0.0)) {
                frames.copy(at, stop, &mut sum);
                continue;
            }
            factors.clear();
            for r in regions {
                let turn = r.turn + r.frequency * longer as f32;
                let end = r.to as usize / times + 1;
                factors.resize(end.max(factors.len()), Complex32::from_polar(1.0, turn));
            }
            frames.take(stop);
            frames.lay(at, factors.iter().copied(), &mut sum);
        }
        sum.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::super::timemap::{Anchor, TimeMap};
    use super::*;
    use core::f64::consts::TAU;

    const RATE: f64 = 48_000.0;
    /// Hits every quarter of a second, places in seconds.
    const HIT_COUNT: usize = 11;

    fn hit(k: usize) -> f64 {
        0.25 * (k + 1) as f64
    }

    /// `slow` times slower, and every second hit `late` seconds late on top of it.
    fn map(slow: f64, late: f64) -> TimeMap {
        let heard = |k: usize| slow * hit(k) + if k % 2 == 1 { late } else { 0.0 };
        let mut anchors = vec![Anchor::new(0.0, 0.0, false)];
        anchors.extend((0..HIT_COUNT).map(|k| Anchor::new(hit(k), heard(k), true)));
        TimeMap::new(anchors)
    }

    fn passage<'a>(channels: &'a [Vec<f32>], map: &'a TimeMap, onsets: &'a [f64]) -> Passage<'a> {
        let end = map.heard(channels[0].len() as f64 / RATE - 0.05);
        Passage {
            channels,
            rate: RATE,
            ratio: 1.0,
            map,
            onsets,
            from: 0,
            to: (end * RATE) as i64,
        }
    }

    /// Both layers, played with the turns found in them. The hits are `at` seconds.
    fn play(held: Vec<f32>, hits: Vec<f32>, at: &[f64], map: &TimeMap) -> [Vec<f32>; 2] {
        let (held, hits) = ([held], [hits]);
        let onsets: Vec<f64> = at.iter().map(|t| t * RATE).collect();
        let found = Partials::find(&passage(&held, map, &onsets), &hits, 0.1, None);
        let mut held = found.play(&passage(&held, map, &onsets), 0.1, None);
        let mut hits = found.play(&passage(&hits, map, &onsets), 0.05, None);
        [held.remove(0), hits.remove(0)]
    }

    /// Level of the 20 ms from `at` seconds on, dB.
    fn level(x: &[f32], at: f64) -> f32 {
        let from = (at * RATE) as usize;
        let block = &x[from..from + 960];
        10.0 * (block.iter().map(|v| v * v).sum::<f32>() / 960.0).log10()
    }

    #[test]
    fn a_note_that_both_layers_have_a_part_of_stays_steady() {
        // Around every hit, two thirds of the note are in the layer of the hits.
        let count = (3.0 * RATE) as usize;
        let (mut held, mut hits) = (vec![0.0f32; count], vec![0.0f32; count]);
        for i in 0..count {
            let t = i as f64 / RATE;
            let near = (0..HIT_COUNT).fold(9.0f64, |near, k| near.min((t - hit(k)).abs()));
            let share = 0.66 * (-(near / 0.03).powi(2)).exp();
            let tone = 0.3 * (TAU * 440.0 * t).sin();
            held[i] = (tone * (1.0 - share)) as f32;
            hits[i] = (tone * share) as f32;
        }
        for (slow, late) in [(1.1, 0.03), (0.93, -0.02)] {
            let map = map(slow, late);
            let at: Vec<f64> = (0..HIT_COUNT).map(hit).collect();
            let [mut y, hits] = play(held.clone(), hits.clone(), &at, &map);
            y.iter_mut().zip(&hits).for_each(|(y, h)| *y += h);
            let own = 20.0 * (0.3f32 / 2.0f32.sqrt()).log10();
            for k in 5..(map.heard(2.7) / 0.02) as usize {
                let db = level(&y, 0.02 * k as f64) - own;
                assert!(db.abs() < 0.7, "{slow}: {db} dB at {}", 0.02 * k as f64);
            }
        }
    }

    #[test]
    fn hits_that_ring_fade_evenly_where_nothing_is_held() {
        let count = (3.0 * RATE) as usize;
        let mut hits = vec![0.0f32; count];
        for k in 0..HIT_COUNT {
            let from = (hit(k) * RATE) as usize;
            // The ring of the hit before ends with it.
            hits[from..].fill(0.0);
            for (i, v) in hits[from..].iter_mut().enumerate() {
                let s = i as f64 / RATE;
                *v = (0.5 * (TAU * 700.0 * s).sin() * (-s / 0.15).exp()) as f32;
            }
        }
        let map = map(1.15, 0.0);
        let at: Vec<f64> = (0..HIT_COUNT).map(hit).collect();
        let [_, y] = play(vec![0.0; count], hits.clone(), &at, &map);
        for k in 0..HIT_COUNT - 1 {
            for step in 2..9 {
                let at = map.heard(hit(k)) + 0.02 * f64::from(step);
                let db = level(&y, at) - level(&hits, map.source(at));
                assert!(db.abs() < 1.5, "{db} dB, {step} steps after hit {k}");
            }
        }
    }

    #[test]
    fn a_roll_comes_whole_and_the_note_under_it_goes_on() {
        // Sixteen hits 62 ms apart, a tenth slower.
        let at: Vec<f64> = (0..16).map(|k| 0.6 + 0.062 * f64::from(k)).collect();
        let count = (2.4 * RATE) as usize;
        let burst = |s: f64| (0.7 * (TAU * 3000.0 * s).cos() * (-s / 0.003).exp()) as f32;
        let tone = |i: usize| (0.3 * (TAU * 440.0 * i as f64 / RATE).sin()) as f32;
        let mut hits = vec![0.0f32; count];
        for t in &at {
            let from = (t * RATE).round() as usize;
            for (i, v) in hits[from..from + 960].iter_mut().enumerate() {
                *v += burst(i as f64 / RATE);
            }
        }
        let map = TimeMap::new(
            core::iter::once(Anchor::new(0.0, 0.0, false))
                .chain(at.iter().map(|&t| Anchor::new(t, 1.1 * t, true)))
                .collect(),
        );
        let [held, hits] = play((0..count).map(tone).collect(), hits, &at, &map);
        for t in &at {
            let from = (1.1 * t * RATE).round() as usize;
            for (i, v) in hits[from..from + 480].iter().enumerate() {
                let off = (v - burst(i as f64 / RATE)).abs();
                assert!(off < 0.03, "the hit at {t} s is off by {off}");
            }
        }
        let own = 20.0 * (0.3f32 / 2.0f32.sqrt()).log10();
        let mean = |from: f64, to: f64| {
            let part = &held[(from * RATE) as usize..(to * RATE) as usize];
            10.0 * (part.iter().map(|v| v * v).sum::<f32>() / part.len() as f32).log10() - own
        };
        let (under, after) = (mean(0.7, 1.65), mean(1.85, 2.4));
        assert!(under.abs() < 3.0, "under the roll: {under} dB");
        assert!(after.abs() < 0.3, "after it: {after} dB");
    }

    #[test]
    fn finding_and_playing_stop_when_they_are_cancelled() {
        let held = [vec![0.1f32; 8 * 48_000]];
        let map = TimeMap::default();
        let p = passage(&held, &map, &[]);
        let cancel = AtomicBool::new(true);
        assert!(
            Partials::find(&p, &[], 0.1, Some(&cancel))
                .frames
                .is_empty()
        );
        let found = Partials::find(&p, &[], 0.1, None);
        let y = found.play(&p, 0.1, Some(&cancel));
        assert!(y[0].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn partials_come_to_a_zone_with_the_phases_of_the_clip() {
        let region = |turn: f32| Region {
            to: 0,
            turn,
            frequency: 0.0,
        };
        let link = |before: usize, growth: f64, loudness: f32| Link {
            before,
            growth,
            loudness,
            taken: false,
        };
        // A frame in a zone; the next one, with a region that goes no further; and the one that
        // comes to the next zone: both of its regions come from the first one before it.
        let mut p = Partials {
            regions: [0.0, 0.4, 0.2, 1.0, 0.1].map(region).to_vec(),
            ..Partials::default()
        };
        let mut links = [
            link(0, 0.4, 1.0),
            link(0, 0.2, 1.0),
            link(1, 0.6, 2.0),
            link(1, -0.3, 1.0),
        ];
        p.land(1, 3, &mut links);
        for (r, wanted) in p.regions.iter().zip([0.0, -0.1, 0.2, 0.0, 0.0]) {
            assert!((r.turn - wanted).abs() < 1.0e-6, "{:?}", p.regions);
        }
    }
}
