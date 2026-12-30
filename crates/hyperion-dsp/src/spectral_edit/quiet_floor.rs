//! The floor of the noise suppression where quiet sound hides in the noise.
//!
//! The suppression keeps a cell of the spectrum when its patch stands clearly over the noise.
//! The rest goes down by the whole reduction, and the quiet part of the sound goes with it: a
//! breath, the end of a note, the body of a soft drum. No single patch of that can be told from
//! noise, but a large area can, because it holds a little more power than the noise alone.
//!
//! So the cells in which no sound was found are read in four areas around every cell. What an
//! area holds over the noise, less its own uncertainty, is hidden sound, and the area that says
//! most decides. The floor there is the gain that leaves as much power as the hidden sound has.
//! This only happens while clear sound plays in the band around, before and after the cell: a
//! pause goes down by the whole reduction.

use super::noise::Rows;
use super::noise_level::Correlation;
use super::stft::StftLayout;

/// The areas in which hidden sound is looked for, the shortest one first: seconds to each side,
/// bins to each side in percent of the bin's own number, and the fewest bins to each side. They
/// suit an attack, a breath, a held partial and a slow sound.
const AREAS: [(f64, usize, usize); 4] = [
    (0.0427, 25, 6),
    (0.0853, 12, 4),
    (0.1707, 0, 1),
    (0.2560, 12, 4),
];
/// A cell counts with at most this many times the power of the noise.
const MOST_RATIO: f32 = 8.0;
/// What an area holds over the noise counts less this many times its uncertainty ...
const DOUBT: f32 = 1.5;
/// ... and the rest this many times: hidden sound lies in a part of the area only, and has more
/// power there than on average.
const GATHERED: f32 = 2.0;
/// The part of the uncertainty (as a variance) that no area can average out: the level of the
/// noise is an estimate itself.
const LEVEL_DOUBT: f32 = 0.01;
/// Share of cells without clear sound with which an area is reckoned at least.
const FEWEST_CELLS: f32 = 1.0e-3;
/// The floor hidden sound can raise at most: -5 dB, about what the weakest found cell gets.
const HIGHEST_FLOOR: f32 = 0.562;
/// Clear sound must play within this time before a cell and within this time after it.
const HOLD_SECONDS: f64 = 0.4;
/// The band in which clear sound counts: bins to each side in percent of the bin's own number,
/// and the fewest bins to each side.
const BAND: (usize, usize) = (60, 8);
/// The share of that band that must be clear sound: from the first on the floor starts to rise,
/// from the second on it rises in full.
const PLAYING: (f32, f32) = (0.02, 0.08);
/// The lowest floor that is reckoned with (-120 dB).
const TINY_FLOOR: f32 = 1.0e-6;

/// The first bin and the last bin + 1 of the band around every bin.
type Bands = Vec<(usize, usize)>;

/// The bands that reach `percent` of a bin's number to each side, but at least `fewest` bins.
fn bands(bins: usize, percent: usize, fewest: usize) -> Bands {
    (0..bins)
        .map(|b| {
            let reach = (b * percent / 100).max(fewest);
            (b.saturating_sub(reach), (b + reach + 1).min(bins))
        })
        .collect()
}

/// Writes the sums of the first 0, 1, 2, ... values of `v`.
fn running_sums(v: &[f32], sums: &mut Vec<f64>) {
    sums.clear();
    sums.push(0.0);
    sums.extend(v.iter().scan(0.0f64, |sum, x| {
        *sum += f64::from(*x);
        Some(*sum)
    }));
}

fn add(sum: &mut [f32], row: &[f32]) {
    for (s, x) in sum.iter_mut().zip(row) {
        *s += x;
    }
}

/// The largest value per bin of `rows`.
fn largest<'a>(rows: impl Iterator<Item = &'a [f32]>, out: &mut [f32]) {
    out.fill(0.0);
    for row in rows {
        for (o, x) in out.iter_mut().zip(row) {
            *o = o.max(*x);
        }
    }
}

/// One of the [`AREAS`] on the grid of an analysis.
struct Area {
    /// Frames to each side.
    frames: usize,
    bands: Bands,
    /// How many independent powers the area is worth, per bin.
    worth: Vec<f32>,
}

/// Raises the floor where quiet sound hides in the noise. Every block of frames is first
/// [`read`](Self::read), then [`raise`](Self::raise) gives the floor of its frames.
pub(super) struct QuietFloor {
    areas: [Area; AREAS.len()],
    /// Frames in [`HOLD_SECONDS`].
    hold: usize,
    band: Bands,
    frames: usize,
    /// How surely a cell holds no clear sound, 0 to 1 ...
    missed: Rows,
    /// ... and the same times its power over the noise.
    power: Rows,
    /// The share of clear sound in the band around a cell.
    playing: Rows,
    // Work space of one row each.
    before: Vec<f32>,
    after: Vec<f32>,
    cells: Vec<f32>,
    powers: Vec<f32>,
    hidden: Vec<f32>,
    cell_sums: Vec<f64>,
    power_sums: Vec<f64>,
}

impl QuietFloor {
    pub(super) fn new(layout: &StftLayout, sample_rate: f64) -> Self {
        let bins = layout.bins();
        let near = Correlation::of(layout);
        let frames = |seconds: f64| {
            let count = (seconds * sample_rate / layout.hop() as f64).round();
            (count as usize).max(1)
        };
        let row = || vec![0.0f32; bins];
        Self {
            areas: AREAS.map(|(seconds, percent, fewest)| {
                let (frames, bands) = (frames(seconds), bands(bins, percent, fewest));
                let worth = bands
                    .iter()
                    .map(|(from, to)| near.patch(2 * frames + 1, to - from) as f32)
                    .collect();
                Area {
                    frames,
                    bands,
                    worth,
                }
            }),
            hold: frames(HOLD_SECONDS),
            band: bands(bins, BAND.0, BAND.1),
            frames: 0,
            missed: Rows::default(),
            power: Rows::default(),
            playing: Rows::default(),
            before: row(),
            after: row(),
            cells: row(),
            powers: row(),
            hidden: row(),
            cell_sums: Vec::with_capacity(bins + 1),
            power_sums: Vec::with_capacity(bins + 1),
        }
    }

    /// How many frames to each side the floor of a frame depends on.
    pub(super) fn reach(&self) -> usize {
        self.areas
            .iter()
            .map(|a| a.frames)
            .fold(self.hold, usize::max)
    }

    /// Takes `frames` rows of power over noise and of how surely each cell is clear sound
    /// (0 to 1).
    pub(super) fn read(&mut self, frames: usize, ratio: &Rows, found: &Rows) {
        let bins = self.band.len();
        self.frames = frames;
        self.missed.reset(frames, bins);
        self.power.reset(frames, bins);
        self.playing.reset(frames, bins);
        for f in 0..frames {
            let (ratio, found) = (ratio.row(f), found.row(f));
            let cells = self.missed.row_mut(f).iter_mut();
            let cells = cells.zip(self.power.row_mut(f));
            for ((missed, power), (r, s)) in cells.zip(ratio.iter().zip(found)) {
                *missed = 1.0 - s;
                *power = *missed * r.min(MOST_RATIO);
            }
            running_sums(found, &mut self.cell_sums);
            let playing = self.playing.row_mut(f).iter_mut();
            for (p, &(from, to)) in playing.zip(&self.band) {
                *p = (self.cell_sums[to] - self.cell_sums[from]) as f32 / (to - from) as f32;
            }
        }
    }

    /// Writes to `out` the `floor` of `frame`, raised where quiet sound hides.
    pub(super) fn raise(&mut self, frame: usize, floor: &[f32], out: &mut [f32]) {
        out.copy_from_slice(floor);
        let from = frame.saturating_sub(self.hold);
        let to = (frame + self.hold).min(self.frames.saturating_sub(1));
        largest(
            (from..=frame).map(|f| self.playing.row(f)),
            &mut self.before,
        );
        largest((frame..=to).map(|f| self.playing.row(f)), &mut self.after);
        let mut some = false;
        for (gate, after) in self.before.iter_mut().zip(&self.after) {
            let share = gate.min(*after);
            *gate = ((share - PLAYING.0) / (PLAYING.1 - PLAYING.0)).clamp(0.0, 1.0);
            some |= *gate > 0.0;
        }
        if !some {
            return;
        }
        self.find_hidden(frame);
        for ((o, r), gate) in out.iter_mut().zip(&self.hidden).zip(&self.before) {
            let lowest = o.max(TINY_FLOOR);
            let leaves = (r / (1.0 + r)).sqrt().min(HIGHEST_FLOOR);
            if *gate > 0.0 && leaves > lowest {
                *o = lowest * (leaves / lowest).powf(*gate);
            }
        }
    }

    /// The power of the hidden sound around every cell of `frame`, as a multiple of the noise.
    fn find_hidden(&mut self, frame: usize) {
        self.hidden.fill(0.0);
        self.cells.copy_from_slice(self.missed.row(frame));
        self.powers.copy_from_slice(self.power.row(frame));
        let mut summed = 0;
        for area in &self.areas {
            // Every area holds the shorter ones.
            for apart in summed + 1..=area.frames {
                let sides = [frame.checked_sub(apart), Some(frame + apart)];
                for f in sides.into_iter().flatten().filter(|f| *f < self.frames) {
                    add(&mut self.cells, self.missed.row(f));
                    add(&mut self.powers, self.power.row(f));
                }
            }
            summed = area.frames;
            let last = (frame + area.frames).min(self.frames - 1);
            let rows = (last + 1 - frame.saturating_sub(area.frames)) as f32;
            running_sums(&self.cells, &mut self.cell_sums);
            running_sums(&self.powers, &mut self.power_sums);
            let bins = area.bands.iter().zip(&area.worth);
            for (most, (&(from, to), worth)) in self.hidden.iter_mut().zip(bins) {
                let part = 1.0 / (rows * (to - from) as f32);
                let share = part * (self.cell_sums[to] - self.cell_sums[from]) as f32;
                let share = share.max(FEWEST_CELLS);
                let power = part * (self.power_sums[to] - self.power_sums[from]) as f32;
                let doubt = (1.0 / (worth * share).max(1.0) + LEVEL_DOUBT).sqrt();
                *most = most.max(GATHERED * (power / share - 1.0 - DOUBT * doubt));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectral_edit::ops::default_stft_for;

    const SR: f64 = 48_000.0;

    /// Rows of the same value in every cell.
    fn even(frames: usize, bins: usize, value: f32) -> Rows {
        let mut rows = Rows::default();
        rows.reset(frames, bins);
        for f in 0..frames {
            rows.row_mut(f).fill(value);
        }
        rows
    }

    /// The raised floor of the middle one of 101 frames, for a floor of 0.1: every cell holds
    /// `ratio` times the noise, and clear sound is found in bins 200 to 299 of the frames
    /// `clear`.
    fn middle(ratio: f32, clear: &[usize]) -> Vec<f32> {
        let layout = default_stft_for(SR, 1);
        let bins = layout.bins();
        let mut quiet = QuietFloor::new(&layout, SR);
        let ratio = even(101, bins, ratio);
        let mut found = even(101, bins, 0.0);
        for f in clear {
            found.row_mut(*f)[200..300].fill(1.0);
        }
        quiet.read(101, &ratio, &found);
        let mut out = vec![0.0; bins];
        quiet.raise(50, &vec![0.1; bins], &mut out);
        out
    }

    #[test]
    fn hidden_sound_raises_the_floor_to_the_gain_that_leaves_its_power() {
        // A quarter of the noise's power, less about 0.165 of doubt, twice: 0.17 times the noise.
        let out = middle(1.25, &[40, 60]);
        let expected = (0.17f32 / 1.17).sqrt();
        assert!((out[320] - expected).abs() < 0.03, "{}", out[320]);
        // Much hidden sound: no more than the highest floor.
        assert!((middle(4.0, &[40, 60])[320] - HIGHEST_FLOOR).abs() < 1.0e-6);
        // Noise alone, and a little more than noise alone may have: the whole reduction.
        for ratio in [1.0, 1.15] {
            assert!(middle(ratio, &[40, 60]).iter().all(|g| *g <= 0.1));
        }
    }

    #[test]
    fn the_floor_only_rises_between_clear_sound_of_the_same_band() {
        // Clear sound on one side only, or too far away: a pause.
        for clear in [&[40][..], &[60], &[10, 90], &[]] {
            assert!(middle(4.0, clear).iter().all(|g| *g <= 0.1), "{clear:?}");
        }
        let out = middle(4.0, &[40, 60]);
        assert!(out[320] > 0.5 && out[20] <= 0.1 && out[1_500] <= 0.1);
        // Within the sound itself.
        assert!(middle(4.0, &[50])[320] > 0.5);
    }

    #[test]
    fn the_areas_keep_their_time_with_every_length_of_the_window() {
        for (sample_rate, extra) in [(SR, 0), (SR, 1), (SR, 2), (96_000.0, 1), (44_100.0, 1)] {
            let layout = default_stft_for(sample_rate, extra);
            let quiet = QuietFloor::new(&layout, sample_rate);
            let hop = layout.hop() as f64 / sample_rate;
            for (area, (seconds, _, _)) in quiet.areas.iter().zip(AREAS) {
                assert!((area.frames as f64 * hop - seconds).abs() <= 0.5 * hop + 1.0e-9);
            }
            assert!((quiet.reach() as f64 * hop - HOLD_SECONDS).abs() <= 0.5 * hop + 1.0e-9);
        }
    }

    #[test]
    fn a_floor_of_nothing_and_an_open_floor_stay_in_range() {
        let layout = default_stft_for(SR, 1);
        let bins = layout.bins();
        let mut quiet = QuietFloor::new(&layout, SR);
        let found = even(9, bins, 0.5);
        quiet.read(9, &even(9, bins, 4.0), &found);
        let mut out = vec![0.0; bins];
        for (floor, highest) in [(0.0, HIGHEST_FLOOR), (0.7, 0.7), (1.0, 1.0)] {
            quiet.raise(0, &vec![floor; bins], &mut out);
            assert!(out.iter().all(|g| (g - highest).abs() < 1.0e-5), "{floor}");
        }
    }
}
