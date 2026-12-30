//! RMS and VU readings of the pattern mixer channels (Advanced Pattern Mixer).
//!
//! The channel signals live inside each track's pattern player, possibly on several graph
//! threads, and one set of meters serves every track that plays patterns (as the peak meters
//! do). So the players hand in each segment's sum of squares per channel
//! ([`MeterBank::add_pattern_mixer_energy`], the loudest track counts, as the highest peak does
//! for the peak meters), and after the graph ran the plan folds one mean square per channel and
//! segment into two exponential integrators: [`DEFAULT_RMS_SECONDS`] for the RMS meter and
//! [`VU_SECONDS`] for the VU meter, the time constants of the track meters. The fold is per
//! segment, not per sample: a steady signal reads exactly what a per-sample meter reads, a step
//! inside one block reaches the reading a block's worth of time earlier or later.
//!
//! Real-time rules: fixed arrays, no allocation, no lock; the fold is skipped while nothing
//! plays and every reading has fallen to zero.

use crate::mixer::meter::{DEFAULT_RMS_SECONDS, VU_SECONDS};
use crate::pattern::MIXER_CHANNELS;

use super::MeterBank;

/// A mean square below this reads zero (as the track RMS meters).
const FLOOR: f64 = 1.0e-20;

/// The audio thread's integrators of the pattern mixer channel meters.
#[derive(Debug, Clone)]
pub(crate) struct PatternMeters {
    rms: [[f64; 2]; MIXER_CHANNELS],
    vu: [[f64; 2]; MIXER_CHANNELS],
    /// The segment's sums of squares (scratch).
    energy: [[f64; 2]; MIXER_CHANNELS],
    /// Some reading is above zero: the next fold must run even without new energy.
    live: bool,
}

impl Default for PatternMeters {
    fn default() -> Self {
        Self {
            rms: [[0.0; 2]; MIXER_CHANNELS],
            vu: [[0.0; 2]; MIXER_CHANNELS],
            energy: [[0.0; 2]; MIXER_CHANNELS],
            live: false,
        }
    }
}

impl PatternMeters {
    /// Folds the segment of `frames` frames the graph just processed into the readings and
    /// publishes them. Real-time safe.
    pub(crate) fn fold(&mut self, meters: &MeterBank, frames: usize, sample_rate: f64) {
        let fresh = meters.take_pattern_mixer_energy(&mut self.energy);
        if !fresh {
            if !self.live {
                return;
            }
            self.energy = [[0.0; 2]; MIXER_CHANNELS];
        }
        if frames == 0 || sample_rate.is_nan() || sample_rate <= 0.0 {
            return;
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "a block length is far below 2^52 frames"
        )]
        let n = frames as f64;
        let keep = |seconds: f64| (-n / (sample_rate * seconds)).exp();
        let (keep_rms, keep_vu) = (keep(DEFAULT_RMS_SECONDS), keep(VU_SECONDS));
        let step = |ms: f64, block: f64, keep: f64| {
            let next = ms * keep + (1.0 - keep) * block;
            if next < FLOOR || !next.is_finite() {
                0.0
            } else {
                next
            }
        };
        let mut live = false;
        for ((rms, vu), energy) in self.rms.iter_mut().zip(&mut self.vu).zip(&self.energy) {
            for side in 0..2 {
                let block = energy[side] / n;
                rms[side] = step(rms[side], block, keep_rms);
                vu[side] = step(vu[side], block, keep_vu);
                live |= rms[side] > 0.0 || vu[side] > 0.0;
            }
        }
        self.live = live;
        meters.store_pattern_mixer_rms_vu(&self.rms, &self.vu);
    }

    /// Drops every reading to zero (the bank's cells are cleared by
    /// [`MeterBank::clear_levels`]).
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    fn bank() -> MeterBank {
        MeterBank::new(Vec::new(), Vec::new())
    }

    /// Feeds `blocks` blocks of `frames` frames of a steady signal of mean square `ms` on
    /// channel 5 (left) and twice that (right).
    fn feed(meters: &mut PatternMeters, bank: &MeterBank, ms: f64, frames: usize, blocks: usize) {
        let mut energy = [[0.0; 2]; MIXER_CHANNELS];
        #[allow(clippy::cast_precision_loss, reason = "test block length")]
        let n = frames as f64;
        energy[5] = [ms * n, 2.0 * ms * n];
        for _ in 0..blocks {
            if ms > 0.0 {
                bank.add_pattern_mixer_energy(&energy);
            }
            meters.fold(bank, frames, SR);
        }
    }

    #[test]
    fn a_steady_signal_reads_its_rms_on_both_meters_whatever_the_block() {
        for frames in [64, 256, 1024] {
            let (bank, mut meters) = (bank(), PatternMeters::default());
            // Two seconds of a 0.25 RMS left, 0.25 * sqrt 2 right.
            feed(&mut meters, &bank, 0.0625, frames, 2 * 48_000 / frames);
            let rms = bank.pattern_mixer_rms(5).unwrap();
            let vu = bank.pattern_mixer_vu(5).unwrap();
            for reading in [rms, vu] {
                assert!((reading[0] - 0.25).abs() < 1e-3, "{frames}: {reading:?}");
                assert!(
                    (reading[1] - 0.25 * 2f32.sqrt()).abs() < 1e-3,
                    "{frames}: {reading:?}"
                );
            }
            assert_eq!(bank.pattern_mixer_rms(4), Some([0.0, 0.0]));
            assert_eq!(bank.pattern_mixer_vu(0), Some([0.0, 0.0]));
            assert_eq!(bank.pattern_mixer_rms(MIXER_CHANNELS), None);
            assert_eq!(bank.pattern_mixer_vu(MIXER_CHANNELS), None);
        }
    }

    #[test]
    fn the_rms_meter_integrates_300_ms_and_the_vu_75_ms() {
        let (bank, mut meters) = (bank(), PatternMeters::default());
        // One time constant of the RMS meter after a step: 1 - 1/e of the mean square.
        feed(&mut meters, &bank, 1.0, 480, 30);
        let rms = bank.pattern_mixer_rms(5).unwrap()[0];
        let expected = (1.0 - (-1.0f32).exp()).sqrt();
        assert!((rms - expected).abs() < 1e-3, "{rms} against {expected}");
        // The VU meter is there after four of its time constants.
        let vu = bank.pattern_mixer_vu(5).unwrap()[0];
        assert!(vu > 0.99, "{vu}");
        // Silence: both fall, the VU much faster, then reach zero and the fold goes idle.
        feed(&mut meters, &bank, 0.0, 480, 10);
        let (rms, vu) = (
            bank.pattern_mixer_rms(5).unwrap()[0],
            bank.pattern_mixer_vu(5).unwrap()[0],
        );
        assert!(vu < rms && rms < expected, "{vu} {rms}");
        feed(&mut meters, &bank, 0.0, 4_800, 200);
        assert_eq!(bank.pattern_mixer_rms(5), Some([0.0, 0.0]));
        assert_eq!(bank.pattern_mixer_vu(5), Some([0.0, 0.0]));
        assert!(!meters.live);
    }

    #[test]
    fn the_loudest_player_of_a_segment_counts_and_a_reset_clears() {
        let (bank, mut meters) = (bank(), PatternMeters::default());
        let mut loud = [[0.0; 2]; MIXER_CHANNELS];
        loud[2] = [256.0, 256.0];
        let mut quiet = [[0.0; 2]; MIXER_CHANNELS];
        quiet[2] = [64.0, 64.0];
        for _ in 0..400 {
            bank.add_pattern_mixer_energy(&quiet);
            bank.add_pattern_mixer_energy(&loud);
            bank.add_pattern_mixer_energy(&quiet);
            meters.fold(&bank, 256, SR);
        }
        let rms = bank.pattern_mixer_rms(2).unwrap();
        assert!((rms[0] - 1.0).abs() < 1e-3, "{rms:?}");
        meters.reset();
        bank.clear_levels();
        assert_eq!(bank.pattern_mixer_rms(2), Some([0.0, 0.0]));
        assert_eq!(bank.pattern_mixer_vu(2), Some([0.0, 0.0]));
        meters.fold(&bank, 256, SR);
        assert_eq!(bank.pattern_mixer_rms(2), Some([0.0, 0.0]));
    }
}
