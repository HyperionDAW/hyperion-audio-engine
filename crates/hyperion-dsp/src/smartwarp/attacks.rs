//! Where the sounds of a piece begin: drum hits, plucked, struck and sung notes.
//!
//! The piece is split into five bands, and every band gives one level per millisecond. For every
//! millisecond the level right after it is compared with the level right before it, band by band.
//! A beginning stands out in this rise however quiet it is: a soft hat after a loud kick rises as
//! much as a loud one, and an opening filter or a slow swell rises little. The five rises become
//! one curve, whose peaks are the beginnings. The exact place is where the first of the bands that
//! rise clearly rises fastest.

use super::analysis::butterworth;

/// One band and the times its level is taken over, seconds. Low notes need longer ones, because
/// their level moves with their own waves.
struct Band {
    /// Lower and upper end, Hz.
    from: f64,
    to: f64,
    /// Time after and before a moment that are compared to find a beginning ...
    after: f64,
    before: f64,
    /// ... and to place it.
    near_after: f64,
    near_before: f64,
    /// How late the filters of the band let a beginning through.
    late: f64,
}

const fn band(range: [f64; 2], find: [f64; 2], place: [f64; 2], late: f64) -> Band {
    Band {
        from: range[0],
        to: range[1],
        after: find[0],
        before: find[1],
        near_after: place[0],
        near_before: place[1],
        late,
    }
}

const BANDS: [Band; 5] = [
    band([30.0, 150.0], [0.024, 0.030], [0.010, 0.020], 0.002),
    band([150.0, 600.0], [0.014, 0.020], [0.006, 0.012], 0.0005),
    band([600.0, 2_500.0], [0.010, 0.016], [0.004, 0.010], 0.0),
    band([2_500.0, 7_000.0], [0.006, 0.014], [0.003, 0.008], 0.0),
    band([7_000.0, 16_000.0], [0.006, 0.014], [0.003, 0.008], 0.0),
];

/// A rise of the curve that counts as a beginning, dB.
const LEAST: f64 = 5.9;
/// Two beginnings are at least this far apart, seconds.
const GAP: f64 = 0.025;
/// How far from the peak of the curve the exact place may lie, seconds.
const REACH: f64 = 0.012;
/// The time before a moment is taken three times in a row, each counted less by this: the dip
/// between two waves of a low note is no silence.
const EARLIER: [f64; 3] = [1.0, 0.6, 0.36];
/// Sound this far under the loud parts of the piece (power) ...
const UNDER_THE_PIECE: f64 = 3.162_277_66e-5;
/// ... and under the 0.8 s around a moment is as good as silence.
const UNDER_THE_MOMENT: f64 = 1.0e-5;

/// Start (seconds, ascending) of every sound in `x`, and how clearly it stands out (0..=1).
pub(crate) fn find(x: &[f32], rate: f64) -> (Vec<f64>, Vec<f32>) {
    let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    if peak <= 0.0 {
        return (Vec::new(), Vec::new());
    }
    let block = ((rate / 1000.0).round() as usize).max(1);
    let fps = rate / block as f64;
    let blocks = |seconds: f64| ((seconds * fps).round() as usize).max(1);
    let powers = BANDS.map(|b| powers(x, 1.0 / f64::from(peak), rate, block, &b));
    let floor = silence(&powers, blocks(0.4));
    let sums = powers.map(|p| summed(&p));

    let curve: Vec<f64> = (0..floor.len())
        .map(|i| {
            let mut sum = 0.0;
            for (b, s) in BANDS.iter().zip(&sums) {
                let rise = rise(s, i, blocks(b.after), blocks(b.before), &EARLIER, floor[i]);
                sum += rise.max(0.0).powi(4);
            }
            sum.sqrt().sqrt()
        })
        .collect();

    let gap = blocks(GAP);
    let n = curve.len();
    let mut starts: Vec<f64> = Vec::new();
    let mut clarities = Vec::new();
    let mut last: Option<usize> = None;
    for (i, &top) in curve.iter().enumerate() {
        if top < LEAST || last.is_some_and(|l| i - l <= gap) {
            continue;
        }
        let highest = curve[i.saturating_sub(gap)..i].iter().all(|&v| v < top)
            && curve[i + 1..(i + gap + 1).min(n)].iter().all(|&v| v <= top);
        if !highest {
            continue;
        }
        let start = start_near(i, &sums, &floor, fps);
        if starts.last().is_some_and(|&s| start - s < 0.5 * GAP) {
            continue;
        }
        starts.push(start);
        clarities.push(((top - 3.0) / 25.0).min(1.0) as f32);
        last = Some(i);
    }
    (starts, clarities)
}

/// Mean power of the band `b` of `x * gain` in every block; the last one is filled up with silence.
fn powers(x: &[f32], gain: f64, rate: f64, block: usize, b: &Band) -> Vec<f64> {
    let mut powers = vec![0.0; x.len() / block + 1];
    let top = 0.45 * rate;
    if b.from >= top {
        return powers;
    }
    let high_cut = if b.to < top {
        butterworth(b.to, rate, false)
    } else {
        [1.0, 0.0, 0.0, 0.0, 0.0]
    };
    let filters = [butterworth(b.from, rate, true), high_cut];
    let mut states = [[0.0f64; 2]; 2];
    for (power, part) in powers.iter_mut().zip(x.chunks(block)) {
        let mut sum = 0.0;
        for &v in part {
            let mut v = f64::from(v) * gain;
            for ([b0, b1, b2, a1, a2], [one, two]) in filters.iter().zip(&mut states) {
                let y = b0 * v + *one;
                *one = b1 * v - a1 * y + *two;
                *two = b2 * v - a2 * y;
                v = y;
            }
            sum += v * v;
        }
        *power = sum / block as f64;
        // What rings on in silence must not reach the tiny numbers that are slow to compute with.
        for state in states.as_flattened_mut() {
            if state.abs() < 1.0e-60 {
                *state = 0.0;
            }
        }
    }
    powers
}

/// Sums of the first 0, 1, 2 ... values.
fn summed(values: &[f64]) -> Vec<f64> {
    let mut sum = 0.0;
    core::iter::once(0.0)
        .chain(values.iter().map(|v| {
            sum += v;
            sum
        }))
        .collect()
}

/// The power of every block that counts as silence there. `reach`: blocks on each side.
fn silence(powers: &[Vec<f64>; 5], reach: usize) -> Vec<f64> {
    let n = powers[0].len();
    let all: Vec<f64> = (0..n).map(|i| powers.iter().map(|p| p[i]).sum()).collect();
    let sums = summed(&all);
    let around: Vec<f64> = (0..n)
        .map(|i| {
            let (from, to) = (i.saturating_sub(reach), (i + reach).min(n));
            (sums[to] - sums[from]) / (to - from) as f64
        })
        .collect();
    let mut sorted = around.clone();
    let loud = ((0.9 * n as f64) as usize).min(n - 1);
    let (_, &mut loud, _) = sorted.select_nth_unstable_by(loud, f64::total_cmp);
    around
        .iter()
        .map(|here| loud * UNDER_THE_PIECE + here * UNDER_THE_MOMENT + 1.0e-12)
        .collect()
}

/// How much the level rises at block `i`, dB: the mean of the `after` blocks from it on against
/// the loudest of the stretches of `before` blocks before it, each counted by its share in
/// `earlier`. `sums` are those of the blocks' powers, `floor` counts as silence.
fn rise(sums: &[f64], i: usize, after: usize, before: usize, earlier: &[f64], floor: f64) -> f64 {
    let now = (sums[(i + after).min(sums.len() - 1)] - sums[i]) / after as f64;
    let mut then = 0.0f64;
    let mut end = i;
    for share in earlier {
        let start = end.saturating_sub(before);
        then = then.max(share * (sums[end] - sums[start]) / before as f64);
        end = start;
    }
    10.0 * ((now + floor) / (then + floor)).log10()
}

/// The start of the sound whose rise peaks at block `i`, seconds: of the bands that rise clearly
/// there, the one that rises first tells it.
fn start_near(i: usize, sums: &[Vec<f64>; 5], floor: &[f64], fps: f64) -> f64 {
    let n = floor.len();
    let blocks = |seconds: f64| ((seconds * fps).round() as usize).max(1);
    let heights: [f64; 5] = core::array::from_fn(|b| {
        let (after, before) = (blocks(BANDS[b].after), blocks(BANDS[b].before));
        (i.saturating_sub(3)..(i + 4).min(n))
            .map(|j| rise(&sums[b], j, after, before, &EARLIER, floor[j]))
            .fold(f64::NEG_INFINITY, f64::max)
    });
    let clear = (0.4 * heights.iter().copied().fold(0.0, f64::max)).max(4.0);
    let reach = blocks(REACH);
    let mut start = f64::INFINITY;
    for ((band, sums), &height) in BANDS.iter().zip(sums).zip(&heights) {
        if height < clear {
            continue;
        }
        let (after, before) = (blocks(band.near_after), blocks(band.near_before));
        let (mut steepest, mut at) = (f64::NEG_INFINITY, i);
        for j in i.saturating_sub(reach)..(i + reach + 1).min(n) {
            let rise = rise(sums, j, after, before, &EARLIER[..1], floor[j]);
            if rise > steepest {
                (steepest, at) = (rise, j);
            }
        }
        start = start.min(at as f64 / fps - band.late);
    }
    if start.is_finite() {
        start.max(0.0)
    } else {
        i as f64 / fps
    }
}

#[cfg(test)]
mod tests {
    use core::f64::consts::TAU;

    use super::*;

    /// Noise between -1 and 1.
    fn noise() -> impl FnMut() -> f64 {
        let mut seed = 1u32;
        move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f64::from(seed >> 8) / f64::from(1u32 << 23) - 1.0
        }
    }

    /// `seconds` of sound; `at(t, noise)` gives its samples.
    fn sound(rate: f64, seconds: f64, at: impl Fn(f64, f64) -> f64) -> Vec<f32> {
        let mut noise = noise();
        (0..(rate * seconds) as usize)
            .map(|i| at(i as f64 / rate, noise()) as f32)
            .collect()
    }

    /// A sound that starts at 0 and fades by half every `half` seconds.
    fn struck(t: f64, half: f64, wave: f64) -> f64 {
        if t < 0.0 {
            0.0
        } else {
            wave * (-t / half * core::f64::consts::LN_2).exp()
        }
    }

    #[test]
    fn a_quiet_hit_behind_a_loud_one_is_found_at_its_place() {
        // A kick every half second; between two of them a hat 34 dB below, on the kick's tail.
        let kicks: Vec<f64> = (0..8).map(|k| 0.31 + 0.5 * f64::from(k)).collect();
        let hats: Vec<f64> = kicks.iter().map(|t| t + 0.25).collect();
        for rate in [22_050.0, 44_100.0, 48_000.0, 96_000.0] {
            let x = sound(rate, 4.5, |t, noise| {
                let kick = kicks
                    .iter()
                    .map(|k| struck(t - k, 0.06, 0.8 * (TAU * 55.0 * (t - k)).sin()));
                let hat = hats.iter().map(|h| struck(t - h, 0.012, 0.016 * noise));
                kick.chain(hat).sum()
            });
            let (starts, clarities) = find(&x, rate);
            let mut hits: Vec<f64> = kicks.iter().chain(&hats).copied().collect();
            hits.sort_by(f64::total_cmp);
            assert_eq!(starts.len(), hits.len(), "{rate} Hz: {starts:.3?}");
            assert_eq!(clarities.len(), starts.len());
            for (start, hit) in starts.iter().zip(&hits) {
                assert!(
                    (start - hit).abs() < 0.003,
                    "{rate} Hz: {hit:.4} s was placed at {start:.4} s"
                );
            }
            assert!(clarities.iter().all(|c| (0.1..=1.0).contains(c)));
        }
    }

    #[test]
    fn sound_that_goes_on_has_no_beginnings() {
        let rate = 44_100.0;
        for (name, x) in [
            ("noise", sound(rate, 4.0, |_, noise| 0.3 * noise)),
            (
                "bass",
                sound(rate, 4.0, |t, _| 0.5 * (TAU * 41.2 * t).sin()),
            ),
            (
                "chord",
                sound(rate, 4.0, |t, _| {
                    let notes = [220.0, 277.18, 329.63].map(|f| (TAU * f * t).sin());
                    0.2 * notes.iter().sum::<f64>()
                }),
            ),
            (
                "swell",
                sound(rate, 4.0, |t, noise| {
                    (0.01 + 0.2 * t) * (noise + (TAU * 330.0 * t).sin()) / 2.0
                }),
            ),
        ] {
            let (starts, _) = find(&x, rate);
            assert!(starts.iter().all(|&s| s < 0.03), "{name}: {starts:?}");
        }
    }

    #[test]
    fn silence_and_very_short_sound_are_no_trouble() {
        for x in [vec![], vec![0.0; 5_000], vec![0.5], vec![0.5; 40]] {
            let (starts, clarities) = find(&x, 44_100.0);
            assert!(starts.len() == clarities.len() && starts.len() <= 1);
        }
    }
}
