//! Metronome click generator (1.x sound) with block-size independent timing.
//!
//! Sound (unchanged from the legacy engine): a sine burst, 1800 Hz on downbeats and 1200 Hz on
//! other beats, amplitude 0.35 / 0.22, linear decay over 1200 samples at any sample rate:
//! `sin(2π·f·n/sr) · (1 − n/1200) · amplitude` for `n` in `0..1200`, computed in `f64` and rounded
//! to `f32`, then added equally to every channel.
//!
//! Timing: the beat grid is the **quarter note**, as in the legacy engine (a 6/8 bar clicks three
//! times; in 7/8 only bar lines that fall on a quarter note are accented). Beat `k` clicks at
//! `TempoMap::beats_to_samples(k)`, so clicks follow tempo ramps/steps sample-exactly, and beat
//! `k` is a downbeat when a bar starts on it according to the map's meter. Without meter changes
//! the map carries the project time signature, so a 3/4 project accents every third beat — the
//! legacy constant-tempo path always assumed 4 beats per bar, which is fixed here.
//!
//! Every output sample is a pure function of its absolute timeline position, so rendering any
//! range with any block partition gives bit-identical output, including clicks that started
//! before the rendered range and are still decaying.
//!
//! Count-in ([`CountIn`]) keeps the legacy arithmetic: constant tempo, `samples_per_beat =
//! sr · 60 / bpm`, click `k` at `round(k · samples_per_beat)` samples after the count-in start,
//! length `trunc(samples_per_beat · beats)`.

use core::f64::consts::PI;

use hyperion_core::{AudioViewMut, TimeSignature};

use crate::tempo::TempoMap;

/// Click length in samples (independent of the sample rate, ≈ 27 ms at 44.1 kHz).
pub const CLICK_LENGTH: i64 = 1200;
/// Downbeat click frequency.
pub const DOWNBEAT_FREQUENCY_HZ: f64 = 1800.0;
/// Other-beat click frequency.
pub const BEAT_FREQUENCY_HZ: f64 = 1200.0;
/// Downbeat click amplitude.
pub const DOWNBEAT_AMPLITUDE: f64 = 0.35;
/// Other-beat click amplitude.
pub const BEAT_AMPLITUDE: f64 = 0.22;
/// Legacy default count-in length in beats.
pub const DEFAULT_COUNT_IN_BEATS: f64 = 4.0;

/// Tolerance of the "a bar starts on this beat" test (legacy value).
const DOWNBEAT_TOLERANCE: f64 = 1.0e-6;
/// Samples synthesised per chunk before being added to every channel.
const CHUNK: usize = 64;

/// Kind of click.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Click {
    /// First beat of a bar (high click).
    Downbeat,
    /// Any other beat (low click).
    Beat,
}

impl Click {
    /// Sine frequency of this click.
    pub const fn frequency_hz(self) -> f64 {
        match self {
            Self::Downbeat => DOWNBEAT_FREQUENCY_HZ,
            Self::Beat => BEAT_FREQUENCY_HZ,
        }
    }

    /// Peak amplitude of this click.
    pub const fn amplitude(self) -> f64 {
        match self {
            Self::Downbeat => DOWNBEAT_AMPLITUDE,
            Self::Beat => BEAT_AMPLITUDE,
        }
    }
}

/// Sample `offset` samples after the start of a click (0 outside `0..CLICK_LENGTH`). Matches
/// HyperION 1.x behaviour: the same formula, grouped the same way, so the click is bit-equal.
pub fn click_sample(click: Click, offset: i64, sample_rate: f64) -> f32 {
    if !(0..CLICK_LENGTH).contains(&offset) {
        return 0.0;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "offset is below CLICK_LENGTH and exactly representable"
    )]
    let offset = offset as f64;
    let envelope = 1.0 - offset / CLICK_LENGTH as f64;
    let phase = 2.0 * PI * click.frequency_hz() * offset / sample_rate;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the legacy click is computed in f64 and rounded to f32"
    )]
    let sample = (phase.sin() * envelope * click.amplitude()) as f32;
    sample
}

/// `x.ceil()` / `x.floor()` as `i64`, saturating; NaN maps to 0.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the value is integral and the f64 -> i64 cast saturates"
)]
fn to_i64(integral: f64) -> i64 {
    integral as i64
}

/// Adds the part of the click starting at timeline sample `click_start` that overlaps the view
/// (whose first frame is timeline sample `view_start`), scaled by `gain`, to every channel.
fn add_click(
    out: &mut AudioViewMut<'_>,
    view_start: i64,
    view_end: i64,
    click_start: i64,
    click: Click,
    sample_rate: f64,
    gain: f32,
) {
    let from = click_start.max(view_start);
    let to = click_start.saturating_add(CLICK_LENGTH).min(view_end);
    let mut s = from;
    while s < to {
        let Ok(frame) = usize::try_from(s - view_start) else {
            return;
        };
        let n = usize::try_from(to - s).map_or(CHUNK, |left| left.min(CHUNK));
        let mut values = [0.0f32; CHUNK];
        let mut offset = s - click_start;
        for v in &mut values[..n] {
            *v = click_sample(click, offset, sample_rate) * gain;
            offset += 1;
        }
        s = click_start + offset;
        for channel in out.channels_mut() {
            let Some(dst) = channel.get_mut(frame..frame + n) else {
                return;
            };
            for (d, v) in dst.iter_mut().zip(&values[..n]) {
                *d += *v;
            }
        }
    }
}

/// `true` when the map starts a bar on quarter-note beat `beat`.
fn is_downbeat(map: &TempoMap, beat: f64) -> bool {
    (map.bar_at_beats(beat).bar_start_beats - beat).abs() < DOWNBEAT_TOLERANCE
}

/// Adds the metronome clicks overlapping timeline samples `[start_sample, start_sample +
/// out.frames())` into `out`, scaled by `gain` (1.0 = legacy level), equally on every channel.
///
/// Clicks sit on every non-negative quarter-note beat `k` at `map.beats_to_samples(k)`; a click
/// that started before `start_sample` contributes its remaining tail. Real-time safe.
pub fn render(map: &TempoMap, start_sample: i64, out: &mut AudioViewMut<'_>, gain: f32) {
    render_with_accents(map, start_sample, out, gain, true);
}

/// [`render`] with the bar accent switchable: with `accent_bars` off (free time, no meter)
/// every click is [`Click::Beat`], at the same positions. Real-time safe.
pub fn render_with_accents(
    map: &TempoMap,
    start_sample: i64,
    out: &mut AudioViewMut<'_>,
    gain: f32,
    accent_bars: bool,
) {
    if out.is_empty() {
        return;
    }
    let Ok(frames) = i64::try_from(out.frames()) else {
        return;
    };
    let end = start_sample.saturating_add(frames);
    let sample_rate = map.sample_rate();
    // First beat whose click may still sound at `start_sample` (legacy search).
    let first = map.samples_to_beats(start_sample.saturating_sub(CLICK_LENGTH));
    let mut beat = to_i64((first - 1.0e-9).ceil()).max(0);
    loop {
        #[allow(
            clippy::cast_precision_loss,
            reason = "beat indices stay far below 2^53"
        )]
        let beat_f = beat as f64;
        let click_start = map.beats_to_samples(beat_f);
        if click_start >= end {
            break;
        }
        let click = if accent_bars && is_downbeat(map, beat_f) {
            Click::Downbeat
        } else {
            Click::Beat
        };
        add_click(
            out,
            start_sample,
            end,
            click_start,
            click,
            sample_rate,
            gain,
        );
        beat += 1;
    }
}

/// Count-in click track: a constant
/// tempo grid starting at count-in sample 0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CountIn {
    sample_rate: f64,
    samples_per_beat: f64,
    total_samples: i64,
    quarters_per_bar: f64,
    accent_bars: bool,
}

impl CountIn {
    /// A count-in of `beats` quarter-note beats (at least 1; legacy default
    /// [`DEFAULT_COUNT_IN_BEATS`]) at tempo `bpm` (the tempo at the playback start position; at
    /// least 1). The first beat of each bar of `signature` is a downbeat (the legacy count-in
    /// always assumed 4/4).
    pub fn new(sample_rate: f64, bpm: f64, beats: f64, signature: TimeSignature) -> Self {
        let sample_rate = if sample_rate.is_finite() {
            sample_rate.max(1.0)
        } else {
            48_000.0
        };
        let bpm = if bpm.is_finite() { bpm.max(1.0) } else { 120.0 };
        let beats = if beats.is_finite() {
            beats.max(1.0)
        } else {
            DEFAULT_COUNT_IN_BEATS
        };
        let samples_per_beat = sample_rate * 60.0 / bpm;
        let quarters_per_bar = signature.quarters_per_bar();
        Self {
            sample_rate,
            samples_per_beat,
            total_samples: to_i64((samples_per_beat * beats).trunc()),
            quarters_per_bar: if quarters_per_bar.is_finite() && quarters_per_bar > 0.0 {
                quarters_per_bar
            } else {
                4.0
            },
            accent_bars: true,
        }
    }

    /// A count-in on an explicit grid: the transport already fixed `samples_per_beat` and the
    /// length (`total_samples`) when it started counting in. A beat is at least one sample long.
    pub fn with_grid(
        sample_rate: f64,
        samples_per_beat: f64,
        total_samples: i64,
        signature: TimeSignature,
    ) -> Self {
        let quarters_per_bar = signature.quarters_per_bar();
        Self {
            sample_rate: if sample_rate.is_finite() {
                sample_rate.max(1.0)
            } else {
                48_000.0
            },
            samples_per_beat: if samples_per_beat.is_finite() && samples_per_beat > 0.0 {
                samples_per_beat.max(1.0)
            } else {
                24_000.0
            },
            total_samples: total_samples.max(0),
            quarters_per_bar: if quarters_per_bar.is_finite() && quarters_per_bar > 0.0 {
                quarters_per_bar
            } else {
                4.0
            },
            accent_bars: true,
        }
    }

    /// The same count-in with the bar accent on or off (on by default). Off (free time), every
    /// click is [`Click::Beat`].
    #[must_use]
    pub fn with_bar_accents(self, accent_bars: bool) -> Self {
        Self {
            accent_bars,
            ..self
        }
    }

    /// Length of the count-in in samples (`trunc(samples_per_beat * beats)`); playback starts
    /// after it.
    pub fn total_samples(&self) -> i64 {
        self.total_samples
    }

    /// Samples per beat (`sample_rate * 60 / bpm`, unrounded).
    pub fn samples_per_beat(&self) -> f64 {
        self.samples_per_beat
    }

    /// Count-in sample where click `beat` starts: `round(beat * samples_per_beat)`.
    pub fn click_start(&self, beat: i64) -> i64 {
        #[allow(
            clippy::cast_precision_loss,
            reason = "beat indices stay far below 2^53"
        )]
        let beat = beat as f64;
        to_i64((beat * self.samples_per_beat).round())
    }

    /// `true` when count-in beat `beat` starts a bar.
    pub fn is_downbeat(&self, beat: i64) -> bool {
        #[allow(
            clippy::cast_precision_loss,
            reason = "beat indices stay far below 2^53"
        )]
        let beat = beat as f64;
        let bar_start = (beat / self.quarters_per_bar).floor() * self.quarters_per_bar;
        (bar_start - beat).abs() < DOWNBEAT_TOLERANCE
    }

    /// Adds the count-in clicks overlapping count-in samples `[elapsed, elapsed + out.frames())`
    /// into `out`, scaled by `gain`. Only clicks that start before
    /// [`total_samples`](Self::total_samples) belong to the count-in; the last one may decay past
    /// it if the range extends that far. Real-time safe.
    pub fn render(&self, elapsed: i64, out: &mut AudioViewMut<'_>, gain: f32) {
        if out.is_empty() {
            return;
        }
        let Ok(frames) = i64::try_from(out.frames()) else {
            return;
        };
        let end = elapsed.saturating_add(frames);
        #[allow(
            clippy::cast_precision_loss,
            reason = "count-in positions stay far below 2^53"
        )]
        let earliest = (elapsed.saturating_sub(CLICK_LENGTH)) as f64 / self.samples_per_beat;
        let mut beat = to_i64(earliest.floor()).saturating_sub(1).max(0);
        loop {
            let click_start = self.click_start(beat);
            if click_start >= end || click_start >= self.total_samples {
                break;
            }
            let click = if self.accent_bars && self.is_downbeat(beat) {
                Click::Downbeat
            } else {
                Click::Beat
            };
            add_click(
                out,
                elapsed,
                end,
                click_start,
                click,
                self.sample_rate,
                gain,
            );
            beat += 1;
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    reason = "tests reproduce the legacy C++ casts and check bit-exact values"
)]
mod tests {
    use super::*;
    use crate::tempo::{MeterPoint, TempoPoint, TempoShape};
    use hyperion_core::AudioBuffer;

    fn bits(x: f32) -> u32 {
        x.to_bits()
    }

    fn sig(numerator: u16, denominator: u16) -> TimeSignature {
        TimeSignature {
            numerator,
            denominator,
        }
    }

    /// Renders `total` frames from `start` in blocks of the given sizes.
    fn render_blocks(
        total: usize,
        sizes: impl Iterator<Item = usize>,
        mut f: impl FnMut(i64, &mut AudioViewMut<'_>),
        start: i64,
    ) -> AudioBuffer {
        let mut buf = AudioBuffer::new(2, total);
        let mut pos = 0usize;
        for size in sizes {
            if pos >= total {
                break;
            }
            let n = size.min(total - pos);
            let mut view = buf.view_mut();
            let mut block = view.slice_mut(pos..pos + n);
            f(start + i64::try_from(pos).unwrap(), &mut block);
            pos += n;
        }
        assert_eq!(pos, total);
        buf
    }

    fn block_sizes(kind: usize) -> Box<dyn Iterator<Item = usize>> {
        match kind {
            0 => Box::new(std::iter::repeat(usize::MAX)),
            1 => Box::new(std::iter::repeat(1)),
            2 => Box::new(std::iter::repeat(7)),
            3 => Box::new(std::iter::repeat(32)),
            4 => Box::new(std::iter::repeat(64)),
            5 => Box::new(std::iter::repeat(512)),
            _ => {
                let mut seed: u32 = 11;
                Box::new(std::iter::repeat_with(move || {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 16) as usize % 1777 + 1
                }))
            }
        }
    }

    fn same(a: &AudioBuffer, b: &AudioBuffer) -> bool {
        (0..2).all(|ch| {
            a.channel(ch)
                .iter()
                .zip(b.channel(ch))
                .all(|(x, y)| bits(*x) == bits(*y))
        })
    }

    /// Clicks found in a rendered channel: (start sample, kind) by matching the waveform.
    fn assert_clicks(
        buf: &AudioBuffer,
        start: i64,
        sample_rate: f64,
        expected: &[(i64, Click)],
        gain: f32,
    ) {
        let data = buf.channel(0);
        let mut want = vec![0.0f32; data.len()];
        for &(at, click) in expected {
            for (i, w) in want.iter_mut().enumerate() {
                let offset = start + i64::try_from(i).unwrap() - at;
                *w += click_sample(click, offset, sample_rate) * gain;
            }
        }
        for (i, (got, w)) in data.iter().zip(&want).enumerate() {
            assert_eq!(bits(*got), bits(*w), "sample {i}");
        }
        assert_eq!(buf.channel(0), buf.channel(1));
    }

    #[test]
    fn click_waveform_is_the_legacy_formula() {
        for offset in [0i64, 1, 17, 600, 1199] {
            for click in [Click::Downbeat, Click::Beat] {
                let o = offset as f64;
                let env = 1.0 - o / 1200.0;
                let phase = 2.0 * std::f64::consts::PI * click.frequency_hz() * o / 44_100.0;
                let legacy = (phase.sin() * env * click.amplitude()) as f32;
                assert_eq!(bits(click_sample(click, offset, 44_100.0)), bits(legacy));
            }
        }
        assert_eq!(bits(click_sample(Click::Beat, 0, 48_000.0)), 0);
        assert_eq!(bits(click_sample(Click::Beat, -1, 48_000.0)), 0);
        assert_eq!(bits(click_sample(Click::Beat, 1200, 48_000.0)), 0);
        assert!((DOWNBEAT_AMPLITUDE - 0.35).abs() < 1e-15 && (BEAT_AMPLITUDE - 0.22).abs() < 1e-15);
    }

    #[test]
    fn four_four_clicks_on_quarters_with_downbeats() {
        let map = TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON);
        let buf = render_blocks(
            24_000 * 9,
            block_sizes(0),
            |at, v| render(&map, at, v, 1.0),
            0,
        );
        let expected: Vec<(i64, Click)> = (0..9)
            .map(|k| {
                let kind = if k % 4 == 0 {
                    Click::Downbeat
                } else {
                    Click::Beat
                };
                (24_000 * k, kind)
            })
            .collect();
        assert_clicks(&buf, 0, 48_000.0, &expected, 1.0);
    }

    /// Peak, length, period of a click rendered from its first frame: (peak, frames until the
    /// last nonzero sample + 1, frequency from the zero crossings).
    #[allow(clippy::cast_precision_loss, reason = "short indices")]
    fn measure_click(samples: &[f32], sample_rate: f64) -> (f32, usize, f64) {
        let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let length = samples.iter().rposition(|s| *s != 0.0).map_or(0, |i| i + 1);
        let sounding = &samples[..length];
        // Rising crossings, located by linear interpolation: whole periods between the
        // first and the last.
        let rising: Vec<f64> = sounding
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0)
            .map(|(i, w)| i as f64 + f64::from(w[0] / (w[0] - w[1])))
            .collect();
        let periods = (rising.len() - 1) as f64;
        let frequency = periods * sample_rate / (rising[rising.len() - 1] - rising[0]);
        (peak, length, frequency)
    }

    /// 1.x: a sine burst with a linear decay, 1200 frames
    /// long, 1800 Hz at 0.35 on the downbeat and 1200 Hz at 0.22 on the other beats. Measured
    /// on the rendered output, not on the constants.
    #[test]
    fn the_click_has_the_legacy_peak_length_accent_and_pitch() {
        let map = TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON);
        let buf = render_blocks(48_000, block_sizes(4), |at, v| render(&map, at, v, 1.0), 0);
        let left = buf.channel(0);
        let (down_peak, down_len, down_hz) = measure_click(&left[..24_000], 48_000.0);
        let (beat_peak, beat_len, beat_hz) = measure_click(&left[24_000..], 48_000.0);
        let accent_db = 20.0 * f64::from(down_peak / beat_peak).log10();
        eprintln!(
            "click: downbeat peak {down_peak:.4}, {down_len} frames, {down_hz:.1} Hz; beat peak \
             {beat_peak:.4}, {beat_len} frames, {beat_hz:.1} Hz; accent {:.3} ({accent_db:.2} dB)",
            down_peak / beat_peak
        );
        assert_eq!(down_len, 1200);
        assert_eq!(beat_len, 1200);
        // The envelope falls linearly from 1, so the peak sits on the first crest:
        // amplitude * sin(pi/2) * (1 - crest / 1200).
        assert!(
            (f64::from(down_peak) / 0.35 - 1.0).abs() < 0.015,
            "{down_peak}"
        );
        assert!(
            (f64::from(beat_peak) / 0.22 - 1.0).abs() < 0.015,
            "{beat_peak}"
        );
        assert!((down_hz - 1800.0).abs() < 0.5, "{down_hz}");
        assert!((beat_hz - 1200.0).abs() < 0.5, "{beat_hz}");
        assert!((accent_db - 20.0 * (0.35f64 / 0.22).log10()).abs() < 0.05);
        assert!(
            left[1200..24_000].iter().all(|s| *s == 0.0),
            "silent between clicks"
        );
    }

    /// Free time: with the bar accent off every click is the plain beat click, at the
    /// same positions, in the song and in the count-in, for any block partition.
    #[test]
    fn free_time_clicks_every_beat_alike() {
        let map = TempoMap::constant(48_000.0, 120.0, sig(3, 4));
        let plain: Vec<(i64, Click)> = (0..7).map(|k| (24_000 * k, Click::Beat)).collect();
        for kind in [0, 1, 5, 6] {
            let buf = render_blocks(
                24_000 * 7,
                block_sizes(kind),
                |at, v| render_with_accents(&map, at, v, 0.5, false),
                0,
            );
            assert_clicks(&buf, 0, 48_000.0, &plain, 0.5);
        }
        // Accents on is the plain `render`.
        let accented = render_blocks(
            24_000 * 7,
            block_sizes(0),
            |at, v| render(&map, at, v, 0.5),
            0,
        );
        let switched = render_blocks(
            24_000 * 7,
            block_sizes(0),
            |at, v| render_with_accents(&map, at, v, 0.5, true),
            0,
        );
        assert!(same(&accented, &switched));
        let count_in = CountIn::new(48_000.0, 120.0, 6.0, sig(3, 4)).with_bar_accents(false);
        let buf = render_blocks(
            150_000,
            block_sizes(3),
            |at, v| count_in.render(at, v, 1.0),
            0,
        );
        let plain: Vec<(i64, Click)> = (0..6).map(|k| (24_000 * k, Click::Beat)).collect();
        assert_clicks(&buf, 0, 48_000.0, &plain, 1.0);
        assert_eq!(
            CountIn::new(48_000.0, 120.0, 6.0, sig(3, 4)).with_bar_accents(true),
            CountIn::new(48_000.0, 120.0, 6.0, sig(3, 4))
        );
    }

    #[test]
    fn three_four_without_meter_changes_accents_every_third_beat() {
        // In 1.x the constant-tempo path assumed 4 beats per bar.
        let map = TempoMap::constant(48_000.0, 120.0, sig(3, 4));
        let buf = render_blocks(
            24_000 * 7,
            block_sizes(5),
            |at, v| render(&map, at, v, 0.5),
            0,
        );
        let expected: Vec<(i64, Click)> = (0..7)
            .map(|k| {
                let kind = if k % 3 == 0 {
                    Click::Downbeat
                } else {
                    Click::Beat
                };
                (24_000 * k, kind)
            })
            .collect();
        assert_clicks(&buf, 0, 48_000.0, &expected, 0.5);
    }

    #[test]
    fn meter_changes_and_tempo_ramps_move_clicks_and_accents() {
        let map = TempoMap::build(
            44_100.0,
            124.0,
            TimeSignature::COMMON,
            &[
                TempoPoint {
                    beat: 0.0,
                    bpm: 124.0,
                    shape: TempoShape::Ramp,
                },
                TempoPoint {
                    beat: 12.0,
                    bpm: 90.0,
                    shape: TempoShape::Step,
                },
            ],
            &[
                MeterPoint {
                    bar: 2,
                    numerator: 7,
                    denominator: 8,
                },
                MeterPoint {
                    bar: 4,
                    numerator: 6,
                    denominator: 8,
                },
            ],
        );
        // Bars: 0 @0, 1 @4, 2 @8 (7/8), 3 @11.5, 4 @15 (6/8), 5 @18, 6 @21.
        let downbeats = [0, 4, 8, 15, 18, 21];
        let beats = 22;
        let total = usize::try_from(map.beats_to_samples(f64::from(beats))).unwrap();
        let buf = render_blocks(total, block_sizes(6), |at, v| render(&map, at, v, 1.0), 0);
        let expected: Vec<(i64, Click)> = (0..beats)
            .map(|k| {
                let kind = if downbeats.contains(&k) {
                    Click::Downbeat
                } else {
                    Click::Beat
                };
                (map.beats_to_samples(f64::from(k)), kind)
            })
            .collect();
        assert_clicks(&buf, 0, 44_100.0, &expected, 1.0);
    }

    #[test]
    fn render_is_block_size_independent() {
        let map = TempoMap::build(
            48_000.0,
            999.0,
            sig(5, 4),
            &[
                TempoPoint {
                    beat: 0.0,
                    bpm: 999.0,
                    shape: TempoShape::Ramp,
                },
                TempoPoint {
                    beat: 40.0,
                    bpm: 61.0,
                    shape: TempoShape::Step,
                },
            ],
            &[],
        );
        let start = -5_000;
        let total = 240_000;
        let reference = render_blocks(
            total,
            block_sizes(0),
            |at, v| render(&map, at, v, 0.8),
            start,
        );
        assert!(reference.channel(0).iter().any(|s| s.abs() > 0.1));
        for kind in 1..=6 {
            let buf = render_blocks(
                total,
                block_sizes(kind),
                |at, v| render(&map, at, v, 0.8),
                start,
            );
            assert!(same(&reference, &buf), "partition {kind}");
        }
        // A range starting inside a click equals the matching slice of the full render.
        let mid = render_blocks(3000, block_sizes(0), |at, v| render(&map, at, v, 0.8), 500);
        let offset = usize::try_from(500 - start).unwrap();
        assert!(
            mid.channel(0)
                .iter()
                .zip(&reference.channel(0)[offset..offset + 3000])
                .all(|(a, b)| bits(*a) == bits(*b))
        );
    }

    #[test]
    fn nothing_before_beat_zero() {
        let map = TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON);
        let buf = render_blocks(
            4000,
            block_sizes(0),
            |at, v| render(&map, at, v, 1.0),
            -2000,
        );
        assert!(buf.channel(0)[..2001].iter().all(|s| bits(*s) == 0));
        assert!(buf.channel(0)[2001..3200].iter().any(|s| s.abs() > 0.01));
        // Mono and multichannel views get the same click.
        let mut quad = AudioBuffer::new(4, 600);
        render(&map, 0, &mut quad.view_mut(), 1.0);
        assert!((1..4).all(|ch| quad.channel(ch) == quad.channel(0)));
        // Rendering adds to what is already there.
        let mut acc = AudioBuffer::new(1, 600);
        acc.view_mut().fill(0.25);
        render(&map, 0, &mut acc.view_mut(), 1.0);
        assert_eq!(bits(acc.channel(0)[10]), bits(0.25 + quad.channel(0)[10]));
    }

    /// Reference constant-tempo click renderer (numerator 4) that matches HyperION 1.x
    /// behaviour, used by the count-in tests for comparison.
    fn legacy_process(out: &mut [f32], start: i64, sample_rate: f64, bpm: f64) {
        let spb = sample_rate * 60.0 / bpm;
        for (i, o) in out.iter_mut().enumerate() {
            let abs = start + i64::try_from(i).unwrap();
            if abs < 0 {
                continue;
            }
            let beat_pos = abs as f64 / spb;
            let current = beat_pos.floor() as i64;
            let beat_start = ((current as f64) * spb).round() as i64;
            let offset = abs - beat_start;
            if (0..1200).contains(&offset) {
                let kind = if current % 4 == 0 {
                    Click::Downbeat
                } else {
                    Click::Beat
                };
                *o += click_sample(kind, offset, sample_rate);
            }
        }
    }

    #[test]
    fn count_in_matches_legacy_in_four_four() {
        for (sr, bpm) in [
            (48_000.0, 120.0),
            (44_100.0, 124.0),
            (96_000.0, 97.3),
            (22_050.0, 999.0),
        ] {
            let count_in = CountIn::new(sr, bpm, 4.0, TimeSignature::COMMON);
            let spb = sr * 60.0 / bpm;
            assert_eq!(count_in.total_samples(), (spb * 4.0) as i64);
            let total = usize::try_from(count_in.total_samples()).unwrap();
            let buf = render_blocks(
                total,
                block_sizes(6),
                |at, v| count_in.render(at, v, 1.0),
                0,
            );
            let mut legacy = vec![0.0f32; total];
            legacy_process(&mut legacy, 0, sr, bpm);
            assert!(
                buf.channel(0)
                    .iter()
                    .zip(&legacy)
                    .all(|(a, b)| bits(*a) == bits(*b)),
                "{sr} Hz {bpm} bpm"
            );
        }
    }

    #[test]
    fn count_in_grid_accents_and_end() {
        let count_in = CountIn::new(48_000.0, 120.0, 6.0, sig(3, 4));
        assert_eq!(count_in.total_samples(), 144_000);
        assert!((count_in.samples_per_beat() - 24_000.0).abs() < 1e-9);
        // Render past the end: no click at the count-in end (the song's own beat 0).
        let buf = render_blocks(
            150_000,
            block_sizes(3),
            |at, v| count_in.render(at, v, 1.0),
            0,
        );
        let expected: Vec<(i64, Click)> = (0..6)
            .map(|k| {
                let kind = if k % 3 == 0 {
                    Click::Downbeat
                } else {
                    Click::Beat
                };
                (24_000 * k, kind)
            })
            .collect();
        assert_clicks(&buf, 0, 48_000.0, &expected, 1.0);
        assert!(count_in.is_downbeat(0) && count_in.is_downbeat(3) && !count_in.is_downbeat(4));
        // Non-integer samples per beat: clicks at round(k * spb).
        let odd = CountIn::new(44_100.0, 124.0, 4.0, TimeSignature::COMMON);
        let spb = 44_100.0 * 60.0 / 124.0;
        for k in 0..4 {
            assert_eq!(odd.click_start(k), (k as f64 * spb).round() as i64);
        }
        // Block-size independence, including a range that starts inside a click.
        let reference = render_blocks(100_000, block_sizes(0), |at, v| odd.render(at, v, 0.7), 300);
        for kind in 1..=6 {
            let buf = render_blocks(
                100_000,
                block_sizes(kind),
                |at, v| odd.render(at, v, 0.7),
                300,
            );
            assert!(same(&reference, &buf), "partition {kind}");
        }
        // Degenerate input is clamped like the legacy code.
        let slow = CountIn::new(48_000.0, 0.0, 0.0, TimeSignature::COMMON);
        assert_eq!(slow.total_samples(), 48_000 * 60);
    }
}
