//! Master-output spectrum for the analyser panel: 8192-point Hann FFT,
//! 75 % overlap (a frame every 2048 samples), stereo combined as channel **power** (so
//! anti-phase material survives), with the legacy display ballistics.
//!
//! Per frame and bin `k < 4096`:
//! - `l = |L[k]| * s`, `r = |R[k]| * s` with `s = 1/N` at DC and `2/N` elsewhere and a symmetric
//!   Hann table scaled to mean 1, so a full-scale sine centred on a bin reads power 1;
//! - power `p = (l² + r²) / 2` (0 when either is not finite);
//! - measured power follows `p` with a 55 ms rise / 220 ms fall time constant, the long-term
//!   average with 3 s; the first frame after a reset takes `p` directly;
//! - display values are [`spectrum_norm`] of those powers, the peak trace holds the display
//!   maximum and falls 3 dB per second (on the 86 dB display scale).
//!
//! Feeding: [`MasterSpectrum::push_stereo`] / [`MasterSpectrum::push_interleaved`] for a
//! continuous stream, [`MasterSpectrum::push_history`] for a snapshot ring (each UI tick copies
//! the newest `elapsed + 8192 / rate` seconds and says how many frames are new); both give the
//! same frames. The 100 ms readout of the legacy panel is the caller's timer. Pushing is
//! allocation-free; the analyser is meant for a UI or worker thread, not the audio callback.

use crate::spectral::{FftError, RealFft};

/// FFT size (`fft(13)` in the legacy panel).
pub const SPECTRUM_SIZE: usize = 8192;
/// Samples between frames (75 % overlap).
pub const SPECTRUM_HOP: usize = SPECTRUM_SIZE / 4;
/// Seconds of rest ([`MasterSpectrum::rest`]) after which the average starts over.
pub const REST_FORGETS: f64 = 1.0;
/// Displayed bins (`0..N/2`, Nyquist excluded).
pub const SPECTRUM_BINS: usize = SPECTRUM_SIZE / 2;

/// Display scale of a power value: -80 dB → 0, +6 dB → 1, clamped.
pub fn spectrum_norm(power: f64) -> f32 {
    ((10.0 * power.max(1.0e-8).log10() + 80.0) / 86.0).clamp(0.0, 1.0) as f32
}

/// Stereo master spectrum with the legacy smoothing; see the module docs.
pub struct MasterSpectrum {
    fft: RealFft,
    window: Vec<f32>,
    fifo_left: Vec<f32>,
    fifo_right: Vec<f32>,
    fill: usize,
    since_frame: usize,
    frame: Vec<f32>,
    mags_left: Vec<f32>,
    mags_right: Vec<f32>,
    sample_rate: f64,
    measured: Vec<f64>,
    average: Vec<f64>,
    display: Vec<f32>,
    average_display: Vec<f32>,
    peak: Vec<f32>,
    measured_total: f64,
    average_total: f64,
    has_spectrum: bool,
    /// The average carries on from [`Self::average`] at the next frame, also after a short
    /// [`Self::rest`].
    has_average: bool,
    /// Seconds at rest since the last analysed frame.
    rested: f64,
    frames: u64,
}

impl core::fmt::Debug for MasterSpectrum {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MasterSpectrum")
            .field("sample_rate", &self.sample_rate)
            .field("frames", &self.frames)
            .finish()
    }
}

impl MasterSpectrum {
    /// Creates the analyser for `sample_rate`. Allocates.
    ///
    /// # Errors
    /// [`FftError`] when the FFT cannot be planned.
    pub fn new(sample_rate: f64) -> Result<Self, FftError> {
        let fft = RealFft::new(SPECTRUM_SIZE)?;
        let bins = fft.bins();
        // Symmetric Hann, scaled to mean 1 (the legacy window's normalisation).
        let n = SPECTRUM_SIZE;
        let mut window: Vec<f32> = (0..n)
            .map(|i| {
                (0.5 - 0.5 * (core::f64::consts::TAU * i as f64 / (n - 1) as f64).cos()) as f32
            })
            .collect();
        let sum: f64 = window.iter().map(|&w| f64::from(w)).sum();
        let factor = (n as f64 / sum) as f32;
        for w in &mut window {
            *w *= factor;
        }
        Ok(Self {
            fft,
            window,
            fifo_left: vec![0.0; n],
            fifo_right: vec![0.0; n],
            fill: 0,
            since_frame: 0,
            frame: vec![0.0; n],
            mags_left: vec![0.0; bins],
            mags_right: vec![0.0; bins],
            sample_rate: sample_rate.max(1.0),
            measured: vec![0.0; SPECTRUM_BINS],
            average: vec![0.0; SPECTRUM_BINS],
            display: vec![0.0; SPECTRUM_BINS],
            average_display: vec![0.0; SPECTRUM_BINS],
            peak: vec![0.0; SPECTRUM_BINS],
            measured_total: 0.0,
            average_total: 0.0,
            has_spectrum: false,
            has_average: false,
            rested: 0.0,
            frames: 0,
        })
    }

    /// Sample rate of the analysed signal.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Changes the sample rate; a different rate resets everything.
    pub fn set_sample_rate(&mut self, sample_rate: f64) {
        let rate = sample_rate.max(1.0);
        if (rate - self.sample_rate).abs() > 1.0e-9 {
            self.sample_rate = rate;
            self.reset();
        }
    }

    /// Clears all traces and the collected samples (the panel's RESET).
    pub fn reset(&mut self) {
        self.measured.fill(0.0);
        self.average.fill(0.0);
        self.display.fill(0.0);
        self.average_display.fill(0.0);
        self.peak.fill(0.0);
        self.measured_total = 0.0;
        self.average_total = 0.0;
        self.has_spectrum = false;
        self.has_average = false;
        self.rested = 0.0;
        self.fill = 0;
        self.since_frame = 0;
    }

    /// Drops the collected samples but keeps the traces: call when the fed stream has a gap
    /// (ring overrun, sequence jump) or measuring pauses, so no frame spans the gap.
    pub fn restart_frame(&mut self) {
        self.fill = 0;
        self.since_frame = 0;
    }

    /// Feeds planar stereo samples (the shorter slice sets the length; pass the same slice twice
    /// for mono). Non-finite samples count as silence. Returns the number of frames analysed.
    pub fn push_stereo(&mut self, left: &[f32], right: &[f32]) -> usize {
        let mut frames = 0;
        for (&l, &r) in left.iter().zip(right) {
            frames += usize::from(self.push_sample(l, r));
        }
        frames
    }

    /// Feeds interleaved stereo samples (`L R L R …`; a trailing odd sample is ignored).
    /// Returns the number of frames analysed.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> usize {
        let mut frames = 0;
        for pair in samples.chunks_exact(2) {
            frames += usize::from(self.push_sample(pair[0], pair[1]));
        }
        frames
    }

    fn push_sample(&mut self, left: f32, right: f32) -> bool {
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        self.fifo_left[self.fill] = finite(left);
        self.fifo_right[self.fill] = finite(right);
        self.fill += 1;
        if self.fill < SPECTRUM_SIZE {
            return false;
        }
        let left = core::mem::take(&mut self.fifo_left);
        let right = core::mem::take(&mut self.fifo_right);
        self.analyse_window(&left, &right);
        self.fifo_left = left;
        self.fifo_right = right;
        self.fifo_left.copy_within(SPECTRUM_HOP.., 0);
        self.fifo_right.copy_within(SPECTRUM_HOP.., 0);
        self.fill = SPECTRUM_SIZE - SPECTRUM_HOP;
        true
    }

    /// Feeds a copy of the newest output history (planar stereo, oldest first) of which the
    /// last `new_frames` samples arrived since the previous call: the frames the hop schedule
    /// puts in that stretch are analysed from the history itself, so a snapshot-style ring
    /// (copy the newest `elapsed + 8192 / rate` seconds per UI tick) gives the same frames as a
    /// continuous stream. Frames without a whole window of history before them are skipped; at
    /// most 64 frames are analysed per call (a stalled UI catches up on the newest only).
    /// Returns the number of frames analysed.
    pub fn push_history(&mut self, left: &[f32], right: &[f32], new_frames: usize) -> usize {
        const MAX_FRAMES: usize = 64;
        let len = left.len().min(right.len());
        self.fill = 0; // the continuous-stream FIFO no longer lines up
        self.since_frame = (self.since_frame + new_frames.min(len))
            .min(len)
            .min(MAX_FRAMES * SPECTRUM_HOP + SPECTRUM_HOP - 1);
        let mut frames = 0;
        while self.since_frame >= SPECTRUM_HOP {
            let end = len - self.since_frame + SPECTRUM_HOP;
            self.since_frame -= SPECTRUM_HOP;
            if end < SPECTRUM_SIZE {
                continue;
            }
            self.analyse_window(
                &left[end - SPECTRUM_SIZE..end],
                &right[end - SPECTRUM_SIZE..end],
            );
            frames += 1;
        }
        frames
    }

    /// Analyses one window of `SPECTRUM_SIZE` samples per channel (non-finite → 0).
    fn analyse_window(&mut self, left: &[f32], right: &[f32]) {
        for (input, mags) in [(left, &mut self.mags_left), (right, &mut self.mags_right)] {
            for ((f, &x), &w) in self.frame.iter_mut().zip(input).zip(&self.window) {
                *f = if x.is_finite() { x * w } else { 0.0 };
            }
            self.fft.magnitudes(&self.frame, mags);
        }
        let seconds = SPECTRUM_HOP as f64 / self.sample_rate;
        let average_blend = 1.0 - (-seconds / 3.0).exp();
        let peak_fall = (seconds * 3.0 / 86.0) as f32;
        self.measured_total = 0.0;
        self.average_total = 0.0;
        for bin in 0..SPECTRUM_BINS {
            let scale = (if bin == 0 { 1.0 } else { 2.0 }) / SPECTRUM_SIZE as f64;
            let l = f64::from(self.mags_left[bin]) * scale;
            let r = f64::from(self.mags_right[bin]) * scale;
            let power = if l.is_finite() && r.is_finite() {
                (l * l + r * r) * 0.5
            } else {
                0.0
            };
            let tau = if power > self.measured[bin] {
                0.055
            } else {
                0.22
            };
            let blend = 1.0 - (-seconds / tau).exp();
            if self.has_spectrum {
                self.measured[bin] += blend * (power - self.measured[bin]);
            } else {
                self.measured[bin] = power;
            }
            if self.has_average {
                self.average[bin] += average_blend * (power - self.average[bin]);
            } else {
                self.average[bin] = power;
            }
            self.display[bin] = spectrum_norm(self.measured[bin]);
            self.average_display[bin] = spectrum_norm(self.average[bin]);
            self.peak[bin] = self.display[bin].max(self.peak[bin] - peak_fall);
            let frequency = bin as f64 * self.sample_rate / SPECTRUM_SIZE as f64;
            if (20.0..20_000.0).contains(&frequency) {
                self.measured_total += self.measured[bin];
                self.average_total += self.average[bin];
            }
        }
        self.has_spectrum = true;
        self.has_average = true;
        self.rested = 0.0;
        self.frames += 1;
    }

    /// Lets the live trace fall while nothing plays (legacy: ×e^(-elapsed/0.12), zero below
    /// 0.001). Returns whether anything is still falling.
    pub fn release(&mut self, elapsed_seconds: f64) -> bool {
        let factor = (-elapsed_seconds.max(0.0) / 0.12).exp() as f32;
        let mut settling = false;
        for v in &mut self.display {
            if *v <= 0.0 {
                continue;
            }
            *v *= factor;
            if *v < 0.001 {
                *v = 0.0;
            }
            settling = true;
        }
        settling
    }

    /// Puts the live and average traces at rest at once (the output is silent: silence must look
    /// silent at once, not fade like sound). The peak hold
    /// stays until [`Self::reset`]. The next analysed frame starts fresh, so sound that
    /// comes back shows at its level at once too. `elapsed_seconds` is the time since the last
    /// call: the 3 s average is hidden at once but remembered through a gap shorter than
    /// [`REST_FORGETS`] (the pauses between dry hits), so it carries on where it was; pass
    /// infinity to forget it now. Returns whether a trace was not at rest.
    pub fn rest(&mut self, elapsed_seconds: f64) -> bool {
        self.rested += elapsed_seconds.max(0.0);
        if self.has_average && self.rested >= REST_FORGETS {
            self.has_average = false;
            self.average.fill(0.0);
        }
        let moving = self
            .display
            .iter()
            .chain(&self.average_display)
            .any(|v| *v > 0.0);
        self.measured.fill(0.0);
        self.display.fill(0.0);
        self.average_display.fill(0.0);
        self.measured_total = 0.0;
        self.average_total = 0.0;
        self.has_spectrum = false;
        moving
    }

    /// At least one frame was analysed since the last reset (or [`Self::rest`]).
    pub fn has_spectrum(&self) -> bool {
        self.has_spectrum
    }

    /// Frames analysed since construction.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Frequency of bin `k`, Hz.
    pub fn bin_frequency(&self, k: usize) -> f64 {
        k as f64 * self.sample_rate / SPECTRUM_SIZE as f64
    }

    /// Live trace, 0..=1 per bin ([`spectrum_norm`] of the measured power).
    pub fn display(&self) -> &[f32] {
        &self.display
    }

    /// Long-term (3 s) average trace, 0..=1 per bin.
    pub fn average_display(&self) -> &[f32] {
        &self.average_display
    }

    /// Peak-hold trace, 0..=1 per bin.
    pub fn peak(&self) -> &[f32] {
        &self.peak
    }

    /// Smoothed power per bin (1 = full-scale sine).
    pub fn measured_power(&self) -> &[f64] {
        &self.measured
    }

    /// Share (0..=1) of the 20 Hz–20 kHz power in `[low_hz, high_hz)`, from the measured or
    /// (with `average`) the long-term power; DC is left out.
    pub fn band_energy(&self, low_hz: f64, high_hz: f64, average: bool) -> f32 {
        let (powers, total) = if average {
            (&self.average, self.average_total)
        } else {
            (&self.measured, self.measured_total)
        };
        if total <= 1.0e-16 {
            return 0.0;
        }
        let sum: f64 = powers
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(k, _)| {
                let f = self.bin_frequency(*k);
                f >= low_hz && f < high_hz
            })
            .map(|(_, p)| p)
            .sum();
        (sum / total).clamp(0.0, 1.0) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;

    fn sine(bin: f64, amp: f32, len: usize, phase: f64) -> Vec<f32> {
        let f = bin * RATE / SPECTRUM_SIZE as f64;
        (0..len)
            .map(|i| amp * (core::f64::consts::TAU * f * i as f64 / RATE + phase).sin() as f32)
            .collect()
    }

    #[test]
    fn frames_every_hop_after_a_full_window() {
        let mut s = MasterSpectrum::new(RATE).expect("fft");
        let x = sine(100.0, 0.5, SPECTRUM_SIZE - 1, 0.0);
        assert_eq!(s.push_stereo(&x, &x), 0);
        assert!(!s.has_spectrum());
        assert_eq!(s.push_stereo(&[0.0], &[0.0]), 1);
        let more = vec![0.0f32; 2 * (3 * SPECTRUM_HOP - 1)];
        assert_eq!(s.push_interleaved(&more), 2);
        assert_eq!(s.frames(), 3);
        // A restarted frame needs a whole window again.
        s.restart_frame();
        let quiet = vec![0.0f32; SPECTRUM_HOP];
        assert_eq!(s.push_stereo(&quiet, &quiet), 0);
        assert!((s.bin_frequency(4096) - 24_000.0).abs() < 1e-9);
        assert_eq!(s.display().len(), SPECTRUM_BINS);
    }

    #[test]
    fn history_snapshots_match_the_continuous_stream() {
        let signal = sine(37.5, 0.7, 6 * SPECTRUM_SIZE, 0.2);
        let noise: Vec<f32> = (0..signal.len())
            .map(|i| ((i * 7919 % 1000) as f32 / 1000.0 - 0.5) * 0.1)
            .collect();
        let mut stream = MasterSpectrum::new(RATE).expect("fft");
        let mut ticks = MasterSpectrum::new(RATE).expect("fft");
        let (mut a, mut b) = (0, 0);
        // UI ticks of 4800 frames (100 ms), each copying the newest 4800 + 8192 frames.
        let mut written = 0;
        while written + 4800 <= signal.len() {
            a += stream.push_stereo(
                &signal[written..written + 4800],
                &noise[written..written + 4800],
            );
            written += 4800;
            let from = written.saturating_sub(4800 + SPECTRUM_SIZE);
            b += ticks.push_history(&signal[from..written], &noise[from..written], 4800);
        }
        assert_eq!(a, b);
        assert!(a > 10);
        for (x, y) in stream.measured_power().iter().zip(ticks.measured_power()) {
            assert!((x - y).abs() <= 1.0e-9 + 1.0e-6 * x.abs(), "{x} vs {y}");
        }
        // A stalled UI analyses at most 64 frames.
        let mut late = MasterSpectrum::new(RATE).expect("fft");
        let long = vec![0.1f32; 100 * SPECTRUM_HOP + SPECTRUM_SIZE];
        assert_eq!(late.push_history(&long, &long, long.len()), 64);
        assert_eq!(late.push_history(&long[..10], &long[..10], 10), 0);
    }

    /// Silence puts the live and average traces at rest at once; the peak hold stays and
    /// the next sound shows at its own level at once.
    #[test]
    fn rest_clears_the_traces_at_once_and_keeps_the_peak_hold() {
        let mut s = MasterSpectrum::new(RATE).expect("fft");
        let x = sine(100.0, 1.0, 4 * SPECTRUM_SIZE, 0.0);
        s.push_stereo(&x, &x);
        let held = s.peak()[100];
        assert!(held > 0.5 && s.average_display()[100] > 0.5);
        assert!(s.rest(0.016), "the traces were up");
        assert!(s.display().iter().all(|v| *v == 0.0));
        assert!(s.average_display().iter().all(|v| *v == 0.0));
        assert_eq!(s.band_energy(20.0, 20_000.0, false), 0.0);
        assert_eq!(s.band_energy(20.0, 20_000.0, true), 0.0);
        assert!(
            (s.peak()[100] - held).abs() < f32::EPSILON,
            "the hold stays"
        );
        assert!(!s.rest(0.016), "already at rest");
        // Sound again: one window shows it at full level, no rise from the rest.
        let mut again = MasterSpectrum::new(RATE).expect("fft");
        let one = sine(100.0, 1.0, SPECTRUM_SIZE, 0.0);
        assert_eq!(again.push_history(&one, &one, SPECTRUM_HOP), 1);
        assert_eq!(s.push_history(&one, &one, SPECTRUM_HOP), 1);
        assert!((s.measured_power()[100] - again.measured_power()[100]).abs() < 1e-9);
    }

    /// A gap between dry hits hides the average but does not wipe it; a longer silence
    /// does, so old sound never shows again after it.
    #[test]
    fn a_short_rest_keeps_the_average_and_a_long_one_forgets_it() {
        let loud = sine(100.0, 1.0, SPECTRUM_SIZE, 0.0);
        let soft = sine(100.0, 0.1, SPECTRUM_SIZE, 0.0);
        let after = |gap: f64| {
            let mut s = MasterSpectrum::new(RATE).expect("fft");
            s.push_history(&loud, &loud, SPECTRUM_HOP);
            let before = s.band_energy(20.0, 20_000.0, true);
            assert!(before > 0.0);
            s.rest(gap / 2.0);
            s.rest(gap / 2.0);
            assert!(s.average_display().iter().all(|v| *v == 0.0), "hidden");
            s.push_history(&soft, &soft, SPECTRUM_HOP);
            s.average_display()[100] - s.display()[100]
        };
        assert!(
            after(0.2) > 0.05,
            "the average carries on from the loud part"
        );
        assert!(after(2.0).abs() < 1e-6, "it starts over at the soft level");
        assert!(after(f64::INFINITY).abs() < 1e-6);
    }

    #[test]
    fn full_scale_sine_reads_unit_power() {
        let mut s = MasterSpectrum::new(RATE).expect("fft");
        let x = sine(100.0, 1.0, SPECTRUM_SIZE, 0.3);
        assert_eq!(s.push_stereo(&x, &x), 1);
        let p = s.measured_power()[100];
        assert!((p - 1.0).abs() < 0.01, "power {p}");
        assert!((s.display()[100] - 80.0 / 86.0).abs() < 1e-3);
        // Far from the tone the Hann side lobes are far below.
        assert!(s.measured_power()[300] < 1.0e-8);
        // Nearly all of the 20 Hz–20 kHz power is in the band around the tone.
        assert!(s.band_energy(500.0, 700.0, false) > 0.99);
        assert!(s.band_energy(1000.0, 20_000.0, true) < 0.01);
    }

    #[test]
    fn anti_phase_survives_and_mono_halves() {
        let mut s = MasterSpectrum::new(RATE).expect("fft");
        let x = sine(64.0, 1.0, SPECTRUM_SIZE, 0.0);
        let inverted: Vec<f32> = x.iter().map(|v| -v).collect();
        s.push_stereo(&x, &inverted);
        assert!((s.measured_power()[64] - 1.0).abs() < 0.01);
        let mut one = MasterSpectrum::new(RATE).expect("fft");
        let silent = vec![0.0f32; SPECTRUM_SIZE];
        one.push_stereo(&x, &silent);
        assert!((one.measured_power()[64] - 0.5).abs() < 0.01);
        // Non-finite input reads as silence.
        let mut bad = MasterSpectrum::new(RATE).expect("fft");
        let nan = vec![f32::NAN; SPECTRUM_SIZE];
        bad.push_stereo(&nan, &nan);
        assert!(bad.measured_power().iter().all(|p| *p == 0.0));
        assert_eq!(bad.band_energy(20.0, 20_000.0, false), 0.0);
    }

    #[test]
    fn ballistics_rise_fast_fall_slow_and_reset() {
        let mut s = MasterSpectrum::new(RATE).expect("fft");
        let quiet = vec![0.0f32; SPECTRUM_SIZE];
        s.push_stereo(&quiet, &quiet);
        let x = sine(100.0, 1.0, SPECTRUM_HOP, 0.0);
        // One hop of tone after silence: the measured power rises by the 55 ms blend at most.
        s.push_stereo(&x, &x);
        let seconds = SPECTRUM_HOP as f64 / RATE;
        let rise = 1.0 - (-seconds / 0.055).exp();
        assert!(s.measured_power()[100] <= rise + 1e-6);
        assert!(s.measured_power()[100] > 0.0);
        // Long tone: settles near unit power; then silence falls with 220 ms.
        let long = sine(100.0, 1.0, 40 * SPECTRUM_HOP, 0.0);
        s.push_stereo(&long, &long);
        let settled = s.measured_power()[100];
        assert!((settled - 1.0).abs() < 0.02, "settled {settled}");
        let peak = s.peak()[100];
        let gap = vec![0.0f32; SPECTRUM_SIZE];
        s.push_stereo(&gap, &gap);
        let fall = (-seconds / 0.22).exp();
        let after = s.measured_power()[100];
        assert!(after < settled && after >= settled * fall.powi(4) * 0.99);
        // The peak trace falls 3 dB/s on the display scale.
        assert!(s.peak()[100] < peak && s.peak()[100] > peak - 0.01);
        assert!(s.release(0.5));
        assert!(s.display()[100] < 0.05);
        s.set_sample_rate(44_100.0);
        assert!(!s.has_spectrum() && s.display().iter().all(|v| *v == 0.0));
        assert!((spectrum_norm(1.0) - 80.0 / 86.0).abs() < 1e-6);
        assert_eq!(spectrum_norm(0.0), 0.0);
        assert_eq!(spectrum_norm(100.0), 1.0);
    }
}
