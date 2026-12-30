//! Short-term loudness of one strip: the K-weighted mean square of the last 3 s, as LUFS.
//!
//! Reference: ITU-R BS.1770-4 (K-weighting pre-filter, channel sum, `-0.691 + 10 log10`) and
//! EBU Tech 3341 (short-term window of 3 s). The filter coefficients come from
//! [`LoudnessMeter::k_weighting`], the same design the master loudness uses, so a strip and
//! the master read the same loudness for the same signal. The window moves in hops of 100 ms
//! (30 hops in 3 s): the reading changes ten times a second.
//!
//! Unlike the master meter there is no gating, no integration, no true peak: a strip needs one
//! number. Each channel present counts with weight 1 (a mono strip is one channel, as in
//! BS.1770; a stereo strip sums both).
//!
//! Real-time rules: fixed arrays only; [`ShortTermLoudness::process`] neither allocates nor
//! branches on anything but the samples. The filter state is flushed to zero below 1e-30 at
//! the end of each block, so a silent strip never runs on subnormal numbers.

use hyperion_core::AudioView;
use hyperion_dsp::biquad::BiquadCoeffs;
use hyperion_dsp::meter::{LoudnessMeter, energy_to_lufs};

/// Length of the short-term window, in seconds.
pub const SHORT_TERM_SECONDS: f64 = 3.0;
/// Hops in the window (100 ms each).
const HOPS: usize = 30;
/// Readings at or below this are silence (`None`).
const SILENCE_LUFS: f32 = -100.0;
/// Filter state below this is set to zero at the end of a block.
const STATE_FLOOR: f64 = 1.0e-30;

/// One K-weighting stage (transposed direct form II, `f64`).
#[derive(Debug, Clone, Copy)]
struct Stage {
    c: BiquadCoeffs,
    s1: f64,
    s2: f64,
}

impl Stage {
    fn new(c: BiquadCoeffs) -> Self {
        Self {
            c,
            s1: 0.0,
            s2: 0.0,
        }
    }

    #[inline]
    fn run(&mut self, x: f64) -> f64 {
        let y = self.c.b0 * x + self.s1;
        self.s1 = self.c.b1 * x - self.c.a1 * y + self.s2;
        self.s2 = self.c.b2 * x - self.c.a2 * y;
        y
    }

    fn flush(&mut self) {
        if self.s1.abs() < STATE_FLOOR {
            self.s1 = 0.0;
        }
        if self.s2.abs() < STATE_FLOOR {
            self.s2 = 0.0;
        }
    }

    fn clear(&mut self) {
        self.s1 = 0.0;
        self.s2 = 0.0;
    }
}

/// Short-term (3 s) loudness of up to two channels. Allocation-free after construction.
#[derive(Debug, Clone)]
pub struct ShortTermLoudness {
    /// Shelf and high-pass stage of each channel.
    filters: [[Stage; 2]; 2],
    hop_frames: u32,
    in_hop: u32,
    /// K-weighted sum of squares of the hop being filled (channels summed).
    current: f64,
    hops: [f64; HOPS],
    write: usize,
    filled: usize,
}

impl ShortTermLoudness {
    /// A meter for `sample_rate` (48 kHz when the rate is not usable).
    pub fn new(sample_rate: f64) -> Self {
        let sample_rate = if sample_rate.is_finite() && sample_rate >= 8000.0 {
            sample_rate
        } else {
            48_000.0
        };
        let (shelf, high_pass) = LoudnessMeter::k_weighting(sample_rate);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a tenth of a sample rate"
        )]
        let hop_frames = ((sample_rate * 0.1).round() as u32).max(1);
        let channel = [Stage::new(shelf), Stage::new(high_pass)];
        Self {
            filters: [channel; 2],
            hop_frames,
            in_hop: 0,
            current: 0.0,
            hops: [0.0; HOPS],
            write: 0,
            filled: 0,
        }
    }

    /// Forgets everything measured: the next reading comes after 3 s of audio again.
    pub fn reset(&mut self) {
        self.filters.iter_mut().flatten().for_each(Stage::clear);
        self.in_hop = 0;
        self.current = 0.0;
        self.hops = [0.0; HOPS];
        self.write = 0;
        self.filled = 0;
    }

    /// Feeds a block: the first one or two channels of `view` (non-finite samples count as
    /// zero). Real-time safe.
    pub fn process(&mut self, view: &AudioView<'_>) {
        let channels = view.num_channels().min(2);
        if channels == 0 {
            return;
        }
        let frames = view.frames();
        let mut frame = 0;
        while frame < frames {
            let room = (self.hop_frames - self.in_hop) as usize;
            let run = room.min(frames - frame);
            for (index, filters) in self.filters.iter_mut().enumerate().take(channels) {
                let samples = view.channel(index);
                let [shelf, high_pass] = filters;
                let mut sum = 0.0;
                for x in samples.iter().skip(frame).take(run) {
                    let x = if x.is_finite() { f64::from(*x) } else { 0.0 };
                    let y = high_pass.run(shelf.run(x));
                    sum += y * y;
                }
                self.current += sum;
            }
            frame += run;
            #[allow(clippy::cast_possible_truncation, reason = "run <= hop_frames")]
            {
                self.in_hop += run as u32;
            }
            if self.in_hop == self.hop_frames {
                if let Some(slot) = self.hops.get_mut(self.write) {
                    *slot = self.current;
                }
                self.write = (self.write + 1) % HOPS;
                self.filled = (self.filled + 1).min(HOPS);
                self.current = 0.0;
                self.in_hop = 0;
            }
        }
        self.filters.iter_mut().flatten().for_each(Stage::flush);
    }

    /// The loudness of the last 3 s in LUFS: `None` before 3 s were measured since the reset,
    /// and for silence.
    pub fn lufs(&self) -> Option<f32> {
        if self.filled < HOPS {
            return None;
        }
        let total: f64 = self.hops.iter().sum();
        let mean_square = total / (f64::from(self.hop_frames) * HOPS as f64);
        Some(energy_to_lufs(mean_square)).filter(|l| *l > SILENCE_LUFS)
    }

    /// Frames in one 100 ms hop.
    pub fn hop_frames(&self) -> u32 {
        self.hop_frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    const RATE: f64 = 48_000.0;

    fn sine(frames: usize, frequency: f64, amplitude: f32) -> Vec<f32> {
        (0..frames)
            .map(|i| {
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let s = (2.0 * core::f64::consts::PI * frequency * i as f64 / RATE).sin() as f32;
                s * amplitude
            })
            .collect()
    }

    fn feed(meter: &mut ShortTermLoudness, channels: &[&[f32]], block: usize) {
        let frames = channels.first().map_or(0, |c| c.len());
        let mut buffer = AudioBuffer::new(channels.len(), block);
        let mut start = 0;
        while start < frames {
            let end = (start + block).min(frames);
            buffer.set_frames(end - start);
            for (index, channel) in channels.iter().enumerate() {
                buffer
                    .channel_mut(index)
                    .copy_from_slice(&channel[start..end]);
            }
            meter.process(&buffer.view());
            start = end;
        }
    }

    #[test]
    fn nothing_reads_before_three_seconds_and_silence_reads_none() {
        let mut meter = ShortTermLoudness::new(RATE);
        let tone = sine(144_000 - 1, 1000.0, 0.5);
        feed(&mut meter, &[&tone, &tone], 512);
        assert_eq!(meter.lufs(), None);
        let more = sine(1, 1000.0, 0.5);
        feed(&mut meter, &[&more, &more], 512);
        assert!(meter.lufs().is_some());

        let mut quiet = ShortTermLoudness::new(RATE);
        let zeros = vec![0.0f32; 200_000];
        feed(&mut quiet, &[&zeros, &zeros], 512);
        assert_eq!(quiet.lufs(), None);
    }

    #[test]
    fn a_full_scale_1k_sine_on_both_channels_reads_about_minus_three_lufs() {
        // BS.1770: a 0 dBFS 997 Hz sine on one channel reads -3.01 LKFS; two channels +3 dB.
        let mut meter = ShortTermLoudness::new(RATE);
        let tone = sine(200_000, 997.0, 1.0);
        feed(&mut meter, &[&tone, &tone], 256);
        let lufs = meter.lufs().unwrap_or(f32::NAN);
        assert!((lufs - 0.0).abs() < 0.1, "stereo {lufs}");

        let mut mono = ShortTermLoudness::new(RATE);
        feed(&mut mono, &[&tone], 256);
        let lufs = mono.lufs().unwrap_or(f32::NAN);
        assert!((lufs + 3.01).abs() < 0.1, "mono {lufs}");
    }

    #[test]
    fn the_reading_matches_the_master_meter_and_does_not_depend_on_the_block_size() {
        let left = sine(200_000, 440.0, 0.3);
        let right = sine(200_000, 3000.0, 0.2);
        let mut master = LoudnessMeter::stereo(RATE);
        for (l, r) in left.iter().zip(&right) {
            master.push_frame(&[*l, *r]);
        }
        let mut small = ShortTermLoudness::new(RATE);
        feed(&mut small, &[&left, &right], 64);
        let mut odd = ShortTermLoudness::new(RATE);
        feed(&mut odd, &[&left, &right], 1023);
        let (a, b) = (small.lufs().unwrap_or(f32::NAN), odd.lufs().unwrap_or(0.0));
        assert!((a - b).abs() < 1.0e-4, "{a} vs {b}");
        assert!(
            (a - master.short_term()).abs() < 0.05,
            "{a} vs master {}",
            master.short_term()
        );
    }

    #[test]
    fn a_reset_starts_over_and_bad_samples_count_as_zero() {
        let mut meter = ShortTermLoudness::new(RATE);
        let tone = sine(150_000, 1000.0, 0.5);
        feed(&mut meter, &[&tone, &tone], 512);
        assert!(meter.lufs().is_some());
        meter.reset();
        assert_eq!(meter.lufs(), None);

        let mut bad = vec![f32::NAN; 150_000];
        bad[0] = f32::INFINITY;
        feed(&mut meter, &[&bad, &bad], 512);
        assert_eq!(meter.lufs(), None);
        assert_eq!(meter.hop_frames(), 4800);
    }
}
