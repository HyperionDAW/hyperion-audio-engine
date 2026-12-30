//! An even beat grid laid onto the hits of a recording, and how far its off-beats swing.

use super::analysis::beat_at_time;

/// The hits of a loop know its tempo better than its length does where the two differ by this many
/// standard errors ...
const SURE_TEMPO: f64 = 2.0;
/// ... and by this much at the ends, seconds.
const HEARD_TEMPO: f64 = 0.002;

/// An even beat grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Steady {
    /// The time of one beat, seconds.
    pub start: f64,
    /// Seconds per beat.
    pub period: f64,
}

impl Steady {
    /// Number of the beat line nearest `t`.
    fn line(&self, t: f64) -> f64 {
        ((t - self.start) / self.period).round()
    }

    /// Seconds from the nearest beat line to `t`.
    fn error(&self, t: f64) -> f64 {
        t - self.start - self.line(t) * self.period
    }

    /// Number of the first beat of the recording; one up to 20 ms before the start counts.
    pub(crate) fn first(&self) -> i64 {
        ((-0.02 - self.start) / self.period).ceil() as i64
    }

    /// The beats from [`first`](Self::first) on that lie before `length`; one that rounding puts
    /// a hair before it does not count.
    pub(crate) fn beats(&self, length: f64) -> Vec<f64> {
        (self.first()..)
            .map(|k| self.start + k as f64 * self.period)
            .take_while(|&t| t < length - 1.0e-6)
            .collect()
    }

    /// The same beats moved together onto the hits near a beat line, weighted by their strength.
    /// `None` without such hits.
    fn shift(&self, hits: &[(f64, f64)], reach: f64) -> Option<Self> {
        let (mut distance, mut weight) = (0.0, 0.0);
        for &(t, w) in hits {
            let error = self.error(t);
            if error.abs() <= reach {
                distance += w * error;
                weight += w;
            }
        }
        (weight > 0.0).then(|| Self {
            start: self.start + distance / weight,
            period: self.period,
        })
    }

    /// The beats of a loop on the hits near them. Its length has settled the tempo, so they move
    /// together, unless the hits surely say another one: silence before or behind a loop makes it
    /// longer than its bars. `None` without such hits.
    pub(crate) fn settle(&self, hits: &[(f64, f64)], reach: f64) -> Option<Self> {
        self.refit(hits, reach)
            .filter(|line| self.is_surely(line, hits, reach))
            .or_else(|| self.shift(hits, reach))
    }

    /// `line`, the line through the hits near the beats, has another tempo for sure, and it is
    /// heard.
    fn is_surely(&self, line: &Self, hits: &[(f64, f64)], reach: f64) -> bool {
        let near = || {
            hits.iter()
                .filter(|h| self.error(h.0).abs() <= reach)
                .map(|&(t, w)| (self.line(t), t, w))
        };
        let weight: f64 = near().map(|h| h.2).sum();
        let middle = near().map(|(k, _, w)| k * w).sum::<f64>() / weight;
        let (mut spread, mut loose) = (0.0, 0.0);
        let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
        for (k, t, w) in near() {
            let far = w * (k - middle);
            spread += far * (k - middle);
            loose += (far * (t - line.start - k * line.period)).powi(2);
            low = low.min(k);
            high = high.max(k);
        }
        let other = (line.period - self.period).abs();
        near().count() >= 4
            && other * spread > SURE_TEMPO * loose.sqrt()
            && other * (high - low) > 2.0 * HEARD_TEMPO
    }

    /// The line through the hits near a beat line, weighted by their strength. `None` when they
    /// do not span eight beats.
    pub(crate) fn refit(&self, hits: &[(f64, f64)], reach: f64) -> Option<Self> {
        let near = || {
            hits.iter()
                .filter(|h| self.error(h.0).abs() <= reach)
                .map(|&(t, w)| (self.line(t), t, w))
        };
        let weight: f64 = near().map(|h| h.2).sum();
        if weight <= 0.0 {
            return None;
        }
        let k_mean = near().map(|(k, _, w)| k * w).sum::<f64>() / weight;
        let t_mean = near().map(|(_, t, w)| t * w).sum::<f64>() / weight;
        let (mut kk, mut kt) = (0.0, 0.0);
        let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
        for (k, t, w) in near() {
            kk += w * (k - k_mean) * (k - k_mean);
            kt += w * (k - k_mean) * (t - t_mean);
            low = low.min(k);
            high = high.max(k);
        }
        let period = kt / kk;
        (high - low >= 8.0 && (period / self.period - 1.0).abs() < 0.02).then_some(Self {
            start: t_mean - k_mean * period,
            period,
        })
    }
}

/// Where the off-beats sit inside the beat (0.5: straight eighths, 2/3: a triplet shuffle), when
/// enough hits agree on one place.
pub(crate) fn swing(onsets: &[f64], strength: &[f32], beats: &[f64]) -> Option<f64> {
    if beats.len() < 2 {
        return None;
    }
    let mut hits: Vec<(f64, f64)> = onsets
        .iter()
        .zip(strength)
        .map(|(&t, &w)| {
            let u = beat_at_time(beats, t);
            (u - u.floor(), f64::from(w))
        })
        .filter(|h| (0.42..=0.72).contains(&h.0))
        .collect();
    if hits.len() < (beats.len() / 4).clamp(3, 8) {
        return None;
    }
    hits.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: f64 = hits.iter().map(|h| h.1).sum();
    let mut run = 0.0;
    let place = hits
        .iter()
        .find(|h| {
            run += h.1;
            run >= 0.5 * total
        })?
        .0;
    let spread = hits.iter().map(|h| h.1 * (h.0 - place).abs()).sum::<f64>() / total;
    (spread <= 0.025).then_some(place)
}

/// Beat position `u` of a recording whose off-beats sit at `swing`, as if they sat in the middle.
pub(crate) fn straighten(u: f64, swing: f64) -> f64 {
    if swing == 0.5 {
        return u;
    }
    let beat = u.floor();
    let f = u - beat;
    beat + if f < swing {
        0.5 * f / swing
    } else {
        0.5 + 0.5 * (f - swing) / (1.0 - swing)
    }
}

/// The inverse of [`straighten`].
pub(crate) fn bend(u: f64, swing: f64) -> f64 {
    if swing == 0.5 {
        return u;
    }
    let beat = u.floor();
    let f = u - beat;
    beat + if f < 0.5 {
        2.0 * f * swing
    } else {
        swing + (2.0 * f - 1.0) * (1.0 - swing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hits on `per_beat` equal parts of every beat, moved by `offset(i)` seconds.
    fn hits(beats: usize, period: f64, per_beat: usize, offset: impl Fn(usize) -> f64) -> Vec<f64> {
        (0..beats * per_beat)
            .map(|i| 0.3 + i as f64 * period / per_beat as f64 + offset(i))
            .collect()
    }

    /// Every hit counts the same.
    fn alike(onsets: &[f64]) -> Vec<(f64, f64)> {
        onsets.iter().map(|&t| (t, 1.0)).collect()
    }

    #[test]
    fn a_grid_moves_onto_the_hits() {
        let period = 60.0 / 143.0;
        // A player within ±4 ms, a grid 5 ms late and a little slow.
        let onsets = hits(120, period, 2, |i| {
            0.004 * ((i * 7 % 11) as f64 / 5.0 - 1.0)
        });
        let slow = Steady {
            start: 0.305,
            period: period * 1.0001,
        };
        let grid = slow.refit(&alike(&onsets), 0.020).unwrap();
        assert!((60.0 / grid.period - 143.0).abs() < 0.01, "{grid:?}");
        assert!(grid.error(0.3).abs() < 0.001 && grid.error(0.3 + 119.0 * period).abs() < 0.001);
        let beats = grid.beats(10.0);
        assert!(beats[0] >= -0.02 && beats[0] < grid.period && beats[beats.len() - 1] < 10.0);
    }

    #[test]
    fn a_loop_keeps_the_tempo_of_its_length_unless_its_hits_surely_say_another() {
        let loop_of_bars = Steady {
            start: 0.3,
            period: 0.5,
        };
        // Loosely played and 3 ms late: the beats move together.
        let loose = hits(16, 0.5, 1, |i| {
            0.003 + 0.004 * ((i * 7 % 11) as f64 / 5.0 - 1.0)
        });
        let grid = loop_of_bars.settle(&alike(&loose), 0.035).unwrap();
        assert!((grid.period - 0.5).abs() < 1.0e-12, "{grid:?}");
        assert!((grid.start - 0.303).abs() < 0.001, "{grid:?}");
        // Exactly played at another tempo: the loop has some silence at its end.
        let exact = hits(16, 0.5005, 1, |_| 0.0);
        let grid = loop_of_bars.settle(&alike(&exact), 0.035).unwrap();
        assert!((grid.period - 0.5005).abs() < 1.0e-9, "{grid:?}");
        assert!((grid.start - 0.3).abs() < 1.0e-9, "{grid:?}");
    }

    #[test]
    fn swing_is_measured_and_undone() {
        let period = 0.5;
        let strength = vec![0.4f32; 128];
        let beats: Vec<f64> = (0..64).map(|i| 0.3 + f64::from(i) * period).collect();
        let shuffled = hits(
            64,
            period,
            2,
            |i| if i % 2 == 1 { period * 0.14 } else { 0.0 },
        );
        let place = swing(&shuffled, &strength, &beats).unwrap();
        assert!((place - 0.64).abs() < 1.0e-6, "{place}");
        let straight = hits(64, period, 2, |_| 0.0);
        assert!((swing(&straight, &strength, &beats).unwrap() - 0.5).abs() < 1.0e-6);
        // Half of the off-beats straight, half swung: no single feel.
        let mixed = hits(
            64,
            period,
            2,
            |i| if i % 4 == 1 { period * 0.14 } else { 0.0 },
        );
        assert_eq!(swing(&mixed, &strength, &beats), None);
        for u in [-1.7, 0.0, 0.2, 0.64, 0.9, 3.0, 7.31] {
            assert!((bend(straighten(u, 0.64), 0.64) - u).abs() < 1.0e-12);
        }
        assert!((straighten(2.64, 0.64) - 2.5).abs() < 1.0e-12);
    }
}
