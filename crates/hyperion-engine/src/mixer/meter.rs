//! Level meters: block peak / RMS, time-based ballistics and the legacy per-block ballistics.
//!
//! The legacy engine releases meters by a fixed factor **per block** (tracks ×0.86, master ×0.88),
//! so a 64-frame buffer falls 8× faster than a 512-frame one. [`PeakMeter`] instead
//! runs a per-sample recurrence `level = min(max(level * r, |x|), 2)` with a per-sample release
//! factor `r` derived from a time constant, so the level at any sample is independent of the block
//! partition (bit-identical).
//!
//! Default release: the time constant τ for which `exp(-512 / (48 000 τ)) = 0.86`, i.e.
//! τ = 512 / (48 000 · ln(1/0.86)) ≈ 70.72 ms ([`DEFAULT_PEAK_RELEASE_SECONDS`]): at the most
//! common legacy setting (512 frames at 48 kHz) the meter falls exactly like the C++ track meter,
//! and at every other buffer size and sample rate it falls at that same speed (≈ −122.8 dB/s).
//! One difference remains: the legacy meter holds a block's peak until the block ends, the
//! per-sample meter starts releasing right after the peak sample.
//!
//! [`LegacyPeakMeter`] reproduces the per-block ballistics for parity tests.

use hyperion_core::AudioView;

/// Highest meter level (linear, ≈ +6 dBFS); hotter peaks are clamped (legacy track meters).
pub const METER_CEILING: f32 = 2.0;
/// A released level below this (−120 dBFS) drops to exactly zero (legacy `OutputLevelTap`
/// rule; also keeps the recurrence out of denormals).
pub const METER_FLOOR: f32 = 1.0e-6;
/// Legacy track / output-tap release factor per block.
pub const LEGACY_TRACK_RELEASE: f32 = 0.86;
/// Legacy release factor of the master peak per block.
pub const LEGACY_MASTER_RELEASE: f32 = 0.88;
/// Peak release time constant equal to the legacy ×0.86 per 512 frames at 48 kHz
/// (`512 / (48000 * ln(1 / 0.86))` seconds).
pub const DEFAULT_PEAK_RELEASE_SECONDS: f64 = 0.070_723_128_866_167_05;
/// Default RMS integration time constant.
pub const DEFAULT_RMS_SECONDS: f64 = 0.3;
/// VU ballistics on the mean square: a step reads 99 % of its final level after
/// `0.075 × ln(1 / (1 − 0.99²))` ≈ 294 ms, inside the 300 ms (±10 %) rise of a VU meter; the
/// fall is the same curve mirrored.
pub const VU_SECONDS: f64 = 0.075;

/// Mean-square values whose decayed part falls below this (−200 dB) drop to zero.
const RMS_FLOOR: f64 = 1.0e-20;

/// Per-sample multiplier `exp(-1 / (sample_rate * seconds))` of an exponential release with
/// time constant `seconds`. Invalid or zero times give 0 (instant release).
pub fn release_per_sample(sample_rate: f64, seconds: f64) -> f32 {
    let samples = sample_rate * seconds;
    if !samples.is_finite() || samples <= 0.0 {
        return 0.0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a factor in 0..1 is representable in f32 up to rounding"
    )]
    let factor = (-1.0 / samples).exp() as f32;
    factor
}

/// Highest absolute sample value (NaN samples are ignored, as in the legacy peak loop).
pub fn block_peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |peak, x| peak.max(x.abs()))
}

/// RMS of `samples` (as the legacy meter reads it: squares in `f32`, summed in `f64`); a non-finite
/// result reads 0.
pub fn block_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|x| f64::from(*x * *x)).sum();
    #[allow(
        clippy::cast_possible_truncation,
        reason = "an RMS level is a meter value; f32 precision is the legacy output type"
    )]
    let rms = (sum / samples.len() as f64).sqrt() as f32;
    if rms.is_finite() { rms } else { 0.0 }
}

/// Exact block peak of the two display sides of `view`; a mono view feeds both sides.
pub fn stereo_block_peak(view: &AudioView<'_>) -> [f32; 2] {
    match view.num_channels() {
        0 => [0.0, 0.0],
        1 => {
            let p = block_peak(view.channel(0));
            [p, p]
        }
        _ => [block_peak(view.channel(0)), block_peak(view.channel(1))],
    }
}

/// Peak meter with instant attack and a time-based exponential release (block-size independent).
#[derive(Debug, Clone, Copy)]
pub struct PeakMeter {
    level: f32,
    release: f32,
}

impl PeakMeter {
    /// A meter with the default release ([`DEFAULT_PEAK_RELEASE_SECONDS`]).
    pub fn new(sample_rate: f64) -> Self {
        Self::with_release(sample_rate, DEFAULT_PEAK_RELEASE_SECONDS)
    }

    /// A meter whose level falls by `1/e` every `release_seconds`.
    pub fn with_release(sample_rate: f64, release_seconds: f64) -> Self {
        Self {
            level: 0.0,
            release: release_per_sample(sample_rate, release_seconds),
        }
    }

    /// Per-sample release factor.
    pub fn release(&self) -> f32 {
        self.release
    }

    /// Feeds samples; the level afterwards is the meter reading at the last sample.
    pub fn process(&mut self, samples: &[f32]) {
        let release = self.release;
        let mut level = self.level;
        for x in samples {
            let released = level * release;
            let released = if released < METER_FLOOR {
                0.0
            } else {
                released
            };
            level = released.max(x.abs()).min(METER_CEILING);
        }
        self.level = level;
    }

    /// Feeds `frames` zero samples (same result as [`process`](Self::process) with silence).
    pub fn process_silence(&mut self, frames: usize) {
        let release = self.release;
        let mut level = self.level;
        for _ in 0..frames {
            if level <= 0.0 {
                break;
            }
            let released = level * release;
            level = if released < METER_FLOOR {
                0.0
            } else {
                released
            };
        }
        self.level = level;
    }

    /// Current level (linear, `0..=METER_CEILING`).
    pub fn level(&self) -> f32 {
        self.level
    }

    /// Drops the level to zero (device stop).
    pub fn reset(&mut self) {
        self.level = 0.0;
    }
}

/// Stereo display meter: channel 0 → left, channel 1 → right, a mono view feeds both sides,
/// further channels are not shown (legacy track meter layout).
#[derive(Debug, Clone, Copy)]
pub struct StereoPeakMeter {
    left: PeakMeter,
    right: PeakMeter,
}

impl StereoPeakMeter {
    /// A stereo meter with the default release.
    pub fn new(sample_rate: f64) -> Self {
        Self::with_release(sample_rate, DEFAULT_PEAK_RELEASE_SECONDS)
    }

    /// A stereo meter with a custom release time constant.
    pub fn with_release(sample_rate: f64, release_seconds: f64) -> Self {
        let meter = PeakMeter::with_release(sample_rate, release_seconds);
        Self {
            left: meter,
            right: meter,
        }
    }

    /// Feeds one block. A view without channels counts as silence.
    pub fn process(&mut self, view: &AudioView<'_>) {
        match view.num_channels() {
            0 => {
                self.left.process_silence(view.frames());
                self.right.process_silence(view.frames());
            }
            1 => {
                self.left.process(view.channel(0));
                self.right.process(view.channel(0));
            }
            _ => {
                self.left.process(view.channel(0));
                self.right.process(view.channel(1));
            }
        }
    }

    /// `[left, right]` levels.
    pub fn levels(&self) -> [f32; 2] {
        [self.left.level(), self.right.level()]
    }

    /// Drops both levels to zero.
    pub fn reset(&mut self) {
        self.left.reset();
        self.right.reset();
    }
}

/// RMS meter: exponential moving mean square with a time constant (block-size independent).
#[derive(Debug, Clone, Copy)]
pub struct RmsMeter {
    mean_square: f64,
    keep: f64,
    gain: f64,
}

impl RmsMeter {
    /// An RMS meter with the default integration time ([`DEFAULT_RMS_SECONDS`]).
    pub fn new(sample_rate: f64) -> Self {
        Self::with_time(sample_rate, DEFAULT_RMS_SECONDS)
    }

    /// An RMS meter with integration time constant `seconds`.
    pub fn with_time(sample_rate: f64, seconds: f64) -> Self {
        let samples = sample_rate * seconds;
        let keep = if samples.is_finite() && samples > 0.0 {
            (-1.0 / samples).exp()
        } else {
            0.0
        };
        Self {
            mean_square: 0.0,
            keep,
            gain: 1.0 - keep,
        }
    }

    /// Feeds samples (non-finite samples count as zero).
    pub fn process(&mut self, samples: &[f32]) {
        let mut ms = self.mean_square;
        for x in samples {
            let x = if x.is_finite() { f64::from(*x) } else { 0.0 };
            let decayed = ms * self.keep;
            let decayed = if decayed < RMS_FLOOR { 0.0 } else { decayed };
            ms = decayed + self.gain * (x * x);
        }
        self.mean_square = ms;
    }

    /// Current RMS level (linear).
    pub fn level(&self) -> f32 {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "meter readout; f32 precision is sufficient"
        )]
        let level = self.mean_square.sqrt() as f32;
        level
    }

    /// Drops the level to zero.
    pub fn reset(&mut self) {
        self.mean_square = 0.0;
    }
}

/// Legacy per-block peak ballistics: `level = max(block_peak, level * release)` once per block,
/// optionally floored and clamped. Block-size dependent; for parity tests.
#[derive(Debug, Clone, Copy)]
pub struct LegacyPeakMeter {
    level: f32,
    release: f32,
    floor: f32,
    ceiling: f32,
}

impl LegacyPeakMeter {
    /// Track meter (`TrackProcessor::updatePeak`): ×0.86 per block, clamped to `0..=2`.
    pub const fn track() -> Self {
        Self {
            level: 0.0,
            release: LEGACY_TRACK_RELEASE,
            floor: 0.0,
            ceiling: METER_CEILING,
        }
    }

    /// Master peak (`HyperionAudioEngine::updateMasterPeak`): ×0.88 per block, unclamped.
    pub const fn master() -> Self {
        Self {
            level: 0.0,
            release: LEGACY_MASTER_RELEASE,
            floor: 0.0,
            ceiling: f32::INFINITY,
        }
    }

    /// Output level tap (`OutputLevelTap::publish`): ×0.86 per block, released levels below
    /// 1e-6 drop to zero, unclamped.
    pub const fn output_tap() -> Self {
        Self {
            level: 0.0,
            release: LEGACY_TRACK_RELEASE,
            floor: METER_FLOOR,
            ceiling: f32::INFINITY,
        }
    }

    /// Advances one block whose exact peak is `peak`; returns the new level.
    pub fn push_block_peak(&mut self, peak: f32) -> f32 {
        let released = self.level * self.release;
        let released = if released < self.floor { 0.0 } else { released };
        let level = if peak < released { released } else { peak };
        self.level = level.clamp(0.0, self.ceiling);
        self.level
    }

    /// Advances one block of samples; returns the new level.
    pub fn process(&mut self, samples: &[f32]) -> f32 {
        self.push_block_peak(block_peak(samples))
    }

    /// Current level.
    pub fn level(&self) -> f32 {
        self.level
    }

    /// Drops the level to zero.
    pub fn reset(&mut self) {
        self.level = 0.0;
    }
}

/// Release time constant of the legacy Control Room meters (~95 ms).
pub const CONTROL_ROOM_RELEASE_SECONDS: f64 = 0.095;

/// Stereo meter fed with exact block peaks (legacy Control Room meters): the level is the
/// block peak, released by `exp(-frames / (sample_rate * seconds))` per block, so the fall
/// speed does not depend on the block size. Released levels below [`METER_FLOOR`] drop to
/// zero; non-finite peaks count as zero.
#[derive(Debug, Clone, Copy)]
pub struct BlockPeakMeter {
    level: [f32; 2],
    /// `sample_rate * seconds`; 0 for an instant release.
    release_frames: f64,
}

impl BlockPeakMeter {
    /// A meter with the Control Room release ([`CONTROL_ROOM_RELEASE_SECONDS`]).
    pub fn control_room(sample_rate: f64) -> Self {
        Self::with_release(sample_rate, CONTROL_ROOM_RELEASE_SECONDS)
    }

    /// A meter whose level falls by `1/e` every `release_seconds`.
    pub fn with_release(sample_rate: f64, release_seconds: f64) -> Self {
        let frames = sample_rate * release_seconds;
        Self {
            level: [0.0; 2],
            release_frames: if frames.is_finite() && frames > 0.0 {
                frames
            } else {
                0.0
            },
        }
    }

    /// Advances by one block of `frames` frames whose exact peaks are `peak`; returns the new
    /// levels. Real-time safe.
    pub fn push(&mut self, peak: [f32; 2], frames: u32) -> [f32; 2] {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a factor in 0..1 is representable in f32 up to rounding"
        )]
        let release = if self.release_frames > 0.0 {
            (-f64::from(frames.max(1)) / self.release_frames).exp() as f32
        } else {
            0.0
        };
        for (level, peak) in self.level.iter_mut().zip(peak) {
            let released = *level * release;
            let released = if released < METER_FLOOR {
                0.0
            } else {
                released
            };
            let peak = if peak.is_finite() { peak.abs() } else { 0.0 };
            *level = peak.max(released);
        }
        self.level
    }

    /// Current `[left, right]` levels.
    pub fn levels(&self) -> [f32; 2] {
        self.level
    }

    /// Drops both levels to zero.
    pub fn reset(&mut self) {
        self.level = [0.0; 2];
    }
}

/// One measurement of the engine's final output ([`OutputLevelTap::measure`]); index 0 is the
/// left display side, 1 the right. All values are linear.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OutputLevels {
    /// Exact sample peak of the measured block.
    pub peak: [f32; 2],
    /// RMS of the measured block.
    pub rms: [f32; 2],
    /// Peak with release, for meters that poll slower than the audio blocks.
    pub level: [f32; 2],
}

/// Measurement-only tap on the final output block: exact block peak
/// and block RMS per display side plus a released peak level. A mono output feeds both sides;
/// channels past the second are not measured; non-finite block values read 0.
///
/// Deliberate difference: the released level uses the time-based [`PeakMeter`] ballistics
/// (the legacy ×0.86 per block at 512 frames / 48 kHz, at that same speed for every block
/// size) and tops out at [`METER_CEILING`]; the legacy tap releases per block and is unclamped.
#[derive(Debug, Clone, Copy)]
pub struct OutputLevelTap {
    meter: StereoPeakMeter,
}

impl OutputLevelTap {
    /// A tap for output at `sample_rate`, with the default peak release.
    pub fn new(sample_rate: f64) -> Self {
        Self {
            meter: StereoPeakMeter::new(sample_rate),
        }
    }

    /// Measures one output block. Real-time safe. An empty view (no channels or no frames)
    /// reads zero peak and RMS and leaves the released level where it was.
    pub fn measure(&mut self, view: &AudioView<'_>) -> OutputLevels {
        let mut out = OutputLevels::default();
        let channels = view.num_channels();
        if channels > 0 && view.frames() > 0 {
            for side in 0..2 {
                let samples = view.channel(side.min(channels - 1));
                let peak = block_peak(samples);
                out.peak[side] = if peak.is_finite() { peak } else { 0.0 };
                out.rms[side] = block_rms(samples);
            }
            self.meter.process(view);
        }
        out.level = self.meter.levels();
        out
    }

    /// Drops the released level to zero (device stop: the meter must not release a stale
    /// level when the stream comes back).
    pub fn clear(&mut self) {
        self.meter.reset();
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "these tests check bit-exact values on purpose"
)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    fn bits(x: f32) -> u32 {
        x.to_bits()
    }

    /// The meter's RMS keeps every sample's share: a loud sample followed by a thousand quiet
    /// ones reads the same as the legacy meter (each square taken in `f32`, the sum carried in
    /// `f64`), where an `f32` running sum would drop the quiet ones.
    #[test]
    #[allow(clippy::cast_possible_truncation, reason = "meter value")]
    fn block_rms_keeps_the_quiet_samples_after_a_loud_one() {
        let mut samples = vec![4096.0f32];
        samples.extend(std::iter::repeat_n(1.0f32, 1000));
        let legacy = ((16_777_216.0f64 + 1000.0) / 1001.0).sqrt() as f32;
        assert_eq!(bits(block_rms(&samples)), bits(legacy));
        let f32_sum: f32 = samples.iter().map(|x| x * x).sum();
        let f32_rms = (f32_sum / 1001.0).sqrt();
        assert_ne!(bits(block_rms(&samples)), bits(f32_rms));
    }

    fn close(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    fn partitions(total: usize) -> Vec<Vec<usize>> {
        let mut out = Vec::new();
        for size in [1usize, 7, 32, 64, 512, 2048] {
            let mut sizes = Vec::new();
            let mut left = total;
            while left > 0 {
                let n = size.min(left);
                sizes.push(n);
                left -= n;
            }
            out.push(sizes);
        }
        let mut seed: u32 = 99;
        let mut sizes = Vec::new();
        let mut left = total;
        while left > 0 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = ((seed >> 16) as usize % 900 + 1).min(left);
            sizes.push(n);
            left -= n;
        }
        out.push(sizes);
        out
    }

    fn test_signal(total: usize) -> Vec<f32> {
        (0..total)
            .map(|i| {
                let burst = if (i / 3000) % 2 == 0 { 1.0 } else { 0.05 };
                burst * ((i as f32) * 0.031).sin() * (1.0 + (i % 977) as f32 / 977.0)
            })
            .collect()
    }

    #[test]
    fn default_release_matches_legacy_feel_at_512_frames() {
        let r = release_per_sample(48_000.0, DEFAULT_PEAK_RELEASE_SECONDS);
        let per_block = f64::from(r).powi(512);
        assert!((per_block - 0.86).abs() < 1e-3, "{per_block}");
        // Same speed in seconds at another rate.
        let r96 = release_per_sample(96_000.0, DEFAULT_PEAK_RELEASE_SECONDS);
        assert!((f64::from(r96).powi(1024) - 0.86).abs() < 1e-3);
        assert!(close(release_per_sample(48_000.0, 0.0), 0.0, 0.0));
    }

    #[test]
    fn peak_meter_attack_release_clamp_and_floor() {
        let mut m = PeakMeter::new(48_000.0);
        m.process(&[0.0, 0.5, -1.0]);
        assert_eq!(bits(m.level()), bits(1.0));
        m.process(&[0.0; 512]);
        assert!(close(m.level(), 0.86, 2e-3), "{}", m.level());
        m.process(&[f32::NAN]);
        assert!(m.level() > 0.8);
        m.process(&[f32::INFINITY]);
        assert_eq!(bits(m.level()), bits(METER_CEILING));
        m.process(&[-7.0]);
        assert_eq!(bits(m.level()), bits(METER_CEILING));
        m.process(&vec![0.0; 48_000 * 2]);
        assert_eq!(bits(m.level()), bits(0.0));
        // process_silence equals processing zeros.
        let mut a = PeakMeter::new(44_100.0);
        let mut b = a;
        a.process(&[0.9]);
        b.process(&[0.9]);
        a.process(&[0.0; 3000]);
        b.process_silence(3000);
        assert_eq!(bits(a.level()), bits(b.level()));
        a.reset();
        assert_eq!(bits(a.level()), 0);
    }

    #[test]
    fn peak_meter_is_block_size_independent() {
        let total = 20_000;
        let signal = test_signal(total);
        // Reference: level after every sample.
        let mut m = PeakMeter::new(48_000.0);
        let trace: Vec<f32> = signal
            .iter()
            .map(|x| {
                m.process(std::slice::from_ref(x));
                m.level()
            })
            .collect();
        for sizes in partitions(total) {
            let mut m = PeakMeter::new(48_000.0);
            let mut pos = 0;
            for n in sizes {
                m.process(&signal[pos..pos + n]);
                pos += n;
                assert_eq!(bits(m.level()), bits(trace[pos - 1]));
            }
        }
    }

    #[test]
    fn rms_meter_converges_and_is_block_size_independent() {
        let total = 48_000;
        let sine: Vec<f32> = (0..total)
            .map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0).sin())
            .collect();
        let mut m = RmsMeter::with_time(48_000.0, 0.05);
        m.process(&sine);
        assert!(
            close(m.level(), std::f32::consts::FRAC_1_SQRT_2, 1e-2),
            "{}",
            m.level()
        );

        let signal = test_signal(total);
        let mut reference = RmsMeter::new(48_000.0);
        let trace: Vec<f32> = signal
            .iter()
            .map(|x| {
                reference.process(std::slice::from_ref(x));
                reference.level()
            })
            .collect();
        for sizes in partitions(total) {
            let mut m = RmsMeter::new(48_000.0);
            let mut pos = 0;
            for n in sizes {
                m.process(&signal[pos..pos + n]);
                pos += n;
                assert_eq!(bits(m.level()), bits(trace[pos - 1]));
            }
        }
        let mut quiet = RmsMeter::new(48_000.0);
        quiet.process(&[f32::NAN, f32::INFINITY]);
        assert_eq!(bits(quiet.level()), 0);
        quiet.process(&vec![1.0e-5; 48_000]);
        assert!(quiet.level() > 9.0e-6);
        quiet.reset();
        assert_eq!(bits(quiet.level()), 0);
    }

    /// VU ballistics: a −18 dBFS RMS sine reads 99 % of its level within 300 ms (not yet at
    /// 280 ms), and the fall back from it is the rise mirrored.
    #[test]
    fn vu_meter_rises_to_99_percent_in_300_ms_and_falls_symmetrically() {
        let rate = 48_000.0_f32;
        let target = 10f32.powf(-18.0 / 20.0);
        let sine = |frames: usize| -> Vec<f32> {
            (0..frames)
                .map(|i| {
                    target
                        * std::f32::consts::SQRT_2
                        * (i as f32 * 2.0 * std::f32::consts::PI * 1000.0 / rate).sin()
                })
                .collect()
        };
        let at = |ms: usize| ms * 48;
        let reading_after = |signal: &[f32], frames: usize| {
            let mut m = RmsMeter::with_time(f64::from(rate), VU_SECONDS);
            m.process(&signal[..frames]);
            m.level() / target
        };
        let step = sine(at(400));
        assert!(reading_after(&step, at(280)) < 0.99);
        let rise = reading_after(&step, at(300));
        assert!(rise >= 0.99, "{rise}");

        // Settled on the sine, then silence: the mean square falls on the mirrored curve.
        let mut m = RmsMeter::with_time(f64::from(rate), VU_SECONDS);
        m.process(&sine(at(2000)));
        assert!(close(m.level(), target, target * 2e-3), "{}", m.level());
        m.process(&vec![0.0; at(300)]);
        let fallen = (m.level() / target).powi(2);
        assert!(
            (fallen - (1.0 - rise * rise)).abs() < 2e-3,
            "{fallen} {rise}"
        );
    }

    #[test]
    fn block_peak_and_rms() {
        assert_eq!(bits(block_peak(&[0.1, -0.7, f32::NAN, 0.2])), bits(0.7));
        assert_eq!(bits(block_peak(&[])), 0);
        assert_eq!(bits(block_rms(&[])), 0);
        assert!(close(block_rms(&[1.0, -1.0, 1.0, -1.0]), 1.0, 0.0));
        assert!(close(block_rms(&[3.0, 4.0]), (12.5f32).sqrt(), 1e-6));
        assert_eq!(bits(block_rms(&[f32::INFINITY])), 0);
    }

    #[test]
    fn stereo_meter_layout() {
        let mut mono = AudioBuffer::new(1, 4);
        mono.channel_mut(0).copy_from_slice(&[0.0, 0.5, 0.0, 0.0]);
        let mut m = StereoPeakMeter::with_release(48_000.0, 1.0e9);
        m.process(&mono.view());
        let [l, r] = m.levels();
        assert_eq!(bits(l), bits(r));
        let mut stereo = AudioBuffer::new(3, 2);
        stereo.channel_mut(0).copy_from_slice(&[0.1, 0.0]);
        stereo.channel_mut(1).copy_from_slice(&[0.0, 0.9]);
        stereo.channel_mut(2).copy_from_slice(&[1.5, 0.0]);
        let mut s = StereoPeakMeter::new(48_000.0);
        s.process(&stereo.view());
        let [l, r] = s.levels();
        assert!(l < 0.11 && l > 0.09);
        assert_eq!(bits(r), bits(0.9));
        assert_eq!(stereo_block_peak(&stereo.view()), [0.1, 0.9]);
        assert_eq!(stereo_block_peak(&mono.view()), [0.5, 0.5]);
        s.process(&AudioView::empty());
        s.reset();
        assert_eq!(s.levels(), [0.0, 0.0]);
    }

    #[test]
    fn output_tap_reads_block_peak_rms_and_released_level() {
        let mut stereo = AudioBuffer::new(2, 4);
        stereo
            .channel_mut(0)
            .copy_from_slice(&[0.5, -0.5, 0.5, -0.5]);
        stereo.channel_mut(1).copy_from_slice(&[0.0, 0.0, 3.0, 4.0]);
        let mut tap = OutputLevelTap::new(48_000.0);
        let levels = tap.measure(&stereo.view());
        assert_eq!(levels.peak, [0.5, 4.0]);
        assert_eq!(bits(levels.rms[0]), bits(0.5));
        assert!(close(levels.rms[1], 2.5, 1e-6));
        // The released level tops out at the meter ceiling; the block peak does not.
        assert!(levels.level[0] < 0.5 + 1e-6 && levels.level[0] > 0.49);
        assert_eq!(bits(levels.level[1]), bits(METER_CEILING));

        // Silence: block values read zero at once, the level releases like the track meter
        // (×0.86 per 512 frames at 48 kHz).
        let silence = AudioBuffer::new(2, 512);
        let before = tap.measure(&AudioView::empty()).level;
        assert_eq!(before, levels.level);
        let after = tap.measure(&silence.view());
        assert_eq!(after.peak, [0.0, 0.0]);
        assert_eq!(after.rms, [0.0, 0.0]);
        assert!(close(after.level[1], METER_CEILING * 0.86, 5e-3));

        // Mono feeds both sides; non-finite block values read zero.
        let mut mono = AudioBuffer::new(1, 2);
        mono.channel_mut(0).copy_from_slice(&[0.25, f32::INFINITY]);
        let mut tap = OutputLevelTap::new(48_000.0);
        let levels = tap.measure(&mono.view());
        assert_eq!(levels.peak, [0.0, 0.0]);
        assert_eq!(levels.rms, [0.0, 0.0]);
        assert_eq!(levels.level, [METER_CEILING, METER_CEILING]);
        tap.clear();
        assert_eq!(tap.measure(&AudioView::empty()).level, [0.0, 0.0]);
    }

    /// As in 1.x: measuring the same steady output again reads the same
    /// values; nothing adds up from one block to the next.
    #[test]
    fn measuring_a_steady_output_again_does_not_accumulate() {
        let mut steady = AudioBuffer::new(2, 512);
        for (i, s) in steady.channel_mut(0).iter_mut().enumerate() {
            *s = if i % 2 == 0 { 0.25 } else { -0.25 };
        }
        steady.channel_mut(1).fill(0.125);
        let mut tap = OutputLevelTap::new(48_000.0);
        let first = tap.measure(&steady.view());
        for _ in 0..1000 {
            let again = tap.measure(&steady.view());
            assert_eq!(again.peak, first.peak);
            assert_eq!(again.rms, first.rms);
            // The released level holds the steady peak (it rose to it in the first block).
            assert_eq!(again.level, first.level);
        }
        assert_eq!(first.peak, [0.25, 0.125]);
        assert_eq!(first.rms, [0.25, 0.125]);
    }

    #[test]
    fn block_peak_meter_releases_by_time_not_by_block_count() {
        let mut one = BlockPeakMeter::control_room(48_000.0);
        assert_eq!(one.push([1.0, -0.5], 64), [1.0, 0.5]);
        // 4560 frames = one time constant at 48 kHz, in one block or in many.
        let level = one.push([0.0, 0.0], 4560);
        assert!(close(level[0], (-1.0f32).exp(), 1e-6), "{level:?}");
        let mut many = BlockPeakMeter::control_room(48_000.0);
        many.push([1.0, -0.5], 64);
        for _ in 0..(4560 / 48) {
            many.push([0.0, 0.0], 48);
        }
        assert!(close(many.levels()[0], level[0], 1e-5));
        assert!(close(many.levels()[1], level[1], 1e-5));
        // A louder block takes over at once; non-finite peaks count as zero; the floor.
        assert_eq!(many.push([3.0, f32::NAN], 64)[0], 3.0);
        assert!(many.levels()[1] < 0.5);
        let mut quiet = BlockPeakMeter::with_release(48_000.0, 0.0);
        quiet.push([1.0, 1.0], 64);
        assert_eq!(quiet.push([0.0, 0.0], 1), [0.0, 0.0]);
        one.reset();
        assert_eq!(one.levels(), [0.0, 0.0]);
        let mut floor = BlockPeakMeter::control_room(48_000.0);
        floor.push([1.5e-6, 0.0], 64);
        assert_eq!(floor.push([0.0, 0.0], 4560)[0], 0.0);
    }

    #[test]
    fn track_meter_follows_the_legacy_meter_at_512_frames_and_stays_in_range() {
        // Legacy track meter: block peak, ×0.86 per block, clamped to 0..=2.
        // With the peak on the last sample of each 512-frame
        // block at 48 kHz the time-based meter reads the same value at every block end.
        let peaks = [1.0f32, 0.0, 0.0, 0.3, 5.0, 0.0, 0.0, 0.0, 0.9, 0.0];
        let mut legacy = LegacyPeakMeter::track();
        let mut meter = PeakMeter::new(48_000.0);
        for peak in peaks {
            let mut block = [0.0f32; 512];
            block[511] = -peak;
            let expected = legacy.process(&block);
            meter.process(&block);
            assert!((0.0..=METER_CEILING).contains(&meter.level()));
            assert!(
                close(meter.level(), expected, 4e-3),
                "{} vs {expected}",
                meter.level()
            );
        }
    }

    #[test]
    fn legacy_ballistics_match_cpp() {
        let mut t = LegacyPeakMeter::track();
        assert_eq!(bits(t.push_block_peak(1.0)), bits(1.0));
        assert_eq!(bits(t.push_block_peak(0.0)), bits(0.86));
        assert_eq!(bits(t.push_block_peak(0.0)), bits(0.86f32 * 0.86));
        assert_eq!(bits(t.push_block_peak(5.0)), bits(2.0));
        assert_eq!(bits(t.process(&[0.1, -0.2])), bits(2.0f32 * 0.86));

        let mut m = LegacyPeakMeter::master();
        assert_eq!(bits(m.push_block_peak(5.0)), bits(5.0));
        assert_eq!(bits(m.push_block_peak(0.0)), bits(5.0f32 * 0.88));

        let mut o = LegacyPeakMeter::output_tap();
        o.push_block_peak(1.0e-6);
        assert_eq!(bits(o.push_block_peak(0.0)), 0);
        o.push_block_peak(4.0);
        assert_eq!(bits(o.level()), bits(4.0));
        o.reset();
        assert_eq!(bits(o.level()), 0);

        // Block-size dependence of the legacy rule: 64-frame blocks fall faster.
        let mut a = LegacyPeakMeter::track();
        let mut b = LegacyPeakMeter::track();
        a.push_block_peak(1.0);
        b.push_block_peak(1.0);
        for _ in 0..8 {
            a.push_block_peak(0.0);
        }
        b.push_block_peak(0.0);
        assert!(a.level() < b.level());
    }
}
