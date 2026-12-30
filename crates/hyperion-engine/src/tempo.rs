//! Immutable compiled tempo/meter map: the single source of truth for sample <-> beat conversion.
//!
//! Behaviour follows the legacy engine:
//! * Tempo points sit on quarter-note beats. A [`TempoShape::Step`] point holds its tempo until the
//!   next point; a [`TempoShape::Ramp`] point changes tempo linearly *per beat* to the next point.
//!   Time inside a ramp is the exact integral `t = 60/k * ln(bpm(b)/bpm0)` and is inverted in closed
//!   form, so conversions carry no accumulated error at any song length.
//! * Every segment is anchored at its exact start time (seconds, f64) computed once at build time;
//!   a conversion only ever evaluates one closed-form segment relative to its anchor.
//! * Without tempo changes the map reproduces the legacy constant-tempo arithmetic bit for bit:
//!   `beats_to_samples(b) = llround(b * 60 / bpm * sample_rate)` and
//!   `samples_to_beats(s) = (s / sample_rate) * bpm / 60`.
//! * Meter changes start on bar lines; bar 0 always uses the base (project) meter.
//!
//! Building a map allocates; every query is allocation-free and real-time safe.

use hyperion_core::TimeSignature;

/// Shape of the tempo after a tempo point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TempoShape {
    /// Constant tempo until the next point.
    #[default]
    Step,
    /// Tempo changes linearly per beat to the next point's tempo.
    Ramp,
}

/// Editable tempo point (project data).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempoPoint {
    /// Position in quarter-note beats (`>= 0`).
    pub beat: f64,
    /// Tempo in quarter notes per minute.
    pub bpm: f64,
    /// Shape until the next point.
    pub shape: TempoShape,
}

/// Editable meter change (project data). Takes effect at the start of bar `bar` (`>= 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MeterPoint {
    /// Zero-based bar index where the meter starts (`>= 1`; bar 0 uses the base meter).
    pub bar: i32,
    /// Beats per bar (1..=64).
    pub numerator: u16,
    /// Beat unit (1, 2, 4, 8, 16 or 32).
    pub denominator: u16,
}

/// Musical position decomposed into bars.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarPosition {
    /// Zero-based bar index.
    pub bar: i32,
    /// Quarter-note beats since the bar line.
    pub beat_in_bar: f64,
    /// Meter of this bar.
    pub time_signature: TimeSignature,
    /// Beat position of the bar line.
    pub bar_start_beats: f64,
    /// Quarter notes per bar.
    pub beats_per_bar: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Segment {
    /// Start beat.
    beat: f64,
    /// Exact start time in seconds (anchor).
    seconds: f64,
    /// Tempo at the start.
    bpm0: f64,
    /// Tempo slope in bpm per beat (0 = constant).
    slope: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MeterSegment {
    bar: i32,
    beat: f64,
    signature: TimeSignature,
    beats_per_bar: f64,
}

/// Immutable compiled tempo and meter map at a fixed sample rate.
#[derive(Debug, Clone, PartialEq)]
pub struct TempoMap {
    sample_rate: f64,
    segments: Vec<Segment>,
    meters: Vec<MeterSegment>,
    tempo_active: bool,
    meter_active: bool,
}

/// `true` for the denominators the legacy engine accepts.
pub const fn valid_denominator(d: u16) -> bool {
    matches!(d, 1 | 2 | 4 | 8 | 16 | 32)
}

/// `llround` semantics (round half away from zero) to `i64`, saturating; NaN maps to 0.
#[allow(
    clippy::cast_possible_truncation,
    reason = "values are rounded first and the f64 -> i64 cast saturates by definition"
)]
fn llround(x: f64) -> i64 {
    x.round() as i64
}

const SLOPE_EPSILON: f64 = 1.0e-12;

impl TempoMap {
    /// Lowest tempo accepted by the map.
    pub const MIN_BPM: f64 = 10.0;
    /// Highest tempo accepted by the map.
    pub const MAX_BPM: f64 = 999.0;
    /// Maximum number of tempo points kept.
    pub const MAX_TEMPO_POINTS: usize = 4096;
    /// Maximum number of meter points kept.
    pub const MAX_METER_POINTS: usize = 1024;

    /// A constant-tempo map with a constant meter.
    pub fn constant(sample_rate: f64, bpm: f64, signature: TimeSignature) -> Self {
        Self::build(sample_rate, bpm, signature, &[], &[])
    }

    /// Compiles a map from project data, sanitising it the way the legacy loader does: invalid
    /// points are dropped, tempo is clamped to `MIN_BPM..=MAX_BPM`, points are sorted, duplicates
    /// (within 1e-9 beat) removed, a start point is inserted at beat 0 if missing and the last point
    /// is forced to [`TempoShape::Step`]. Fewer than two tempo points means constant tempo
    /// (`base_bpm`, or the single point's tempo).
    ///
    /// Allocates; call off the audio thread.
    pub fn build(
        sample_rate: f64,
        base_bpm: f64,
        base_signature: TimeSignature,
        tempo: &[TempoPoint],
        meter: &[MeterPoint],
    ) -> Self {
        let sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let tempo = sanitise_tempo(tempo);
        let meter = sanitise_meter(meter);

        let tempo_active = tempo.len() > 1;
        let mut segments = Vec::with_capacity(tempo.len().max(1));
        if tempo_active {
            let mut seconds = 0.0;
            for (i, p) in tempo.iter().enumerate() {
                let next = tempo.get(i + 1);
                let mut slope = 0.0;
                if let (TempoShape::Ramp, Some(n)) = (p.shape, next) {
                    let span = n.beat - p.beat;
                    if span > 1.0e-9 {
                        slope = (n.bpm - p.bpm) / span;
                    }
                }
                let segment = Segment {
                    beat: p.beat,
                    seconds,
                    bpm0: p.bpm,
                    slope,
                };
                segments.push(segment);
                if let Some(n) = next {
                    seconds = segment_seconds(&segment, n.beat);
                }
            }
        } else {
            let bpm = tempo.first().map_or(base_bpm, |p| p.bpm);
            let bpm = if bpm.is_finite() { bpm } else { 120.0 };
            segments.push(Segment {
                beat: 0.0,
                seconds: 0.0,
                bpm0: bpm.clamp(Self::MIN_BPM, Self::MAX_BPM),
                slope: 0.0,
            });
        }

        let meter_active = !meter.is_empty();
        let num0 = base_signature.numerator.clamp(1, 64);
        let den0 = if valid_denominator(base_signature.denominator) {
            base_signature.denominator
        } else {
            4
        };
        let mut meters = Vec::with_capacity(meter.len() + 1);
        meters.push(MeterSegment {
            bar: 0,
            beat: 0.0,
            signature: TimeSignature {
                numerator: num0,
                denominator: den0,
            },
            beats_per_bar: f64::from(num0) * 4.0 / f64::from(den0),
        });
        for m in &meter {
            let Some(last) = meters.last().copied() else {
                break;
            };
            if m.bar <= last.bar {
                continue;
            }
            let beat = last.beat + f64::from(m.bar - last.bar) * last.beats_per_bar;
            meters.push(MeterSegment {
                bar: m.bar,
                beat,
                signature: TimeSignature {
                    numerator: m.numerator,
                    denominator: m.denominator,
                },
                beats_per_bar: f64::from(m.numerator) * 4.0 / f64::from(m.denominator),
            });
        }

        Self {
            sample_rate,
            segments,
            meters,
            tempo_active,
            meter_active,
        }
    }

    /// The same map at another sample rate (musical content unchanged). Allocates.
    pub fn with_sample_rate(&self, sample_rate: f64) -> Self {
        let mut map = self.clone();
        if sample_rate.is_finite() && sample_rate > 0.0 {
            map.sample_rate = sample_rate;
        }
        map
    }

    /// The same map with every tempo scaled so the tempo at beat 0 becomes `bpm`. Allocates.
    pub fn scaled_to_bpm(&self, bpm: f64) -> Self {
        let base = self.base_bpm();
        if !(bpm.is_finite() && bpm > 0.0) || base <= 0.0 {
            return self.clone();
        }
        let ratio = bpm / base;
        let points: Vec<TempoPoint> = self.tempo_points().collect();
        let scaled: Vec<TempoPoint> = points
            .iter()
            .map(|p| TempoPoint {
                bpm: p.bpm * ratio,
                ..*p
            })
            .collect();
        let meter: Vec<MeterPoint> = self.meter_points().collect();
        Self::build(
            self.sample_rate,
            bpm,
            self.meters[0].signature,
            &scaled,
            &meter,
        )
    }

    /// Engine sample rate the sample conversions use.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// `true` when the tempo is not constant.
    pub fn has_tempo_changes(&self) -> bool {
        self.tempo_active
    }

    /// `true` when the meter changes somewhere.
    pub fn has_meter_changes(&self) -> bool {
        self.meter_active
    }

    /// Tempo at beat 0.
    pub fn base_bpm(&self) -> f64 {
        self.segments[0].bpm0
    }

    /// Meter at bar 0.
    pub fn base_time_signature(&self) -> TimeSignature {
        self.meters[0].signature
    }

    /// Sanitised tempo points of this map (empty iterator for a constant map's implicit point
    /// is avoided: a constant map yields its single point).
    pub fn tempo_points(&self) -> impl Iterator<Item = TempoPoint> + '_ {
        let active = self.tempo_active;
        self.segments.iter().map(move |s| TempoPoint {
            beat: s.beat,
            bpm: s.bpm0,
            shape: if active && s.slope.abs() >= SLOPE_EPSILON {
                TempoShape::Ramp
            } else {
                TempoShape::Step
            },
        })
    }

    /// Meter changes of this map (bar >= 1).
    pub fn meter_points(&self) -> impl Iterator<Item = MeterPoint> + '_ {
        self.meters.iter().skip(1).map(|m| MeterPoint {
            bar: m.bar,
            numerator: m.signature.numerator,
            denominator: m.signature.denominator,
        })
    }

    /// Tempo at `beats` (quarter notes per minute).
    pub fn bpm_at_beats(&self, beats: f64) -> f64 {
        let s = self.segment_for_beat(beats);
        (s.bpm0 + s.slope * (beats - s.beat).max(0.0)).clamp(Self::MIN_BPM, Self::MAX_BPM)
    }

    /// Tempo at timeline sample `samples`.
    pub fn bpm_at_sample(&self, samples: i64) -> f64 {
        if !self.tempo_active {
            return self.segments[0].bpm0;
        }
        self.bpm_at_beats(self.samples_to_beats(samples))
    }

    /// Seconds from the timeline origin to `beats`. Negative beats extrapolate the base tempo.
    pub fn beats_to_seconds(&self, beats: f64) -> f64 {
        if !self.tempo_active {
            return beats * 60.0 / self.segments[0].bpm0;
        }
        if beats <= 0.0 {
            return beats * 60.0 / self.segments[0].bpm0;
        }
        segment_seconds(self.segment_for_beat(beats), beats)
    }

    /// Beats at `seconds` from the timeline origin. Negative times extrapolate the base tempo.
    pub fn seconds_to_beats(&self, seconds: f64) -> f64 {
        if !self.tempo_active {
            return seconds * self.segments[0].bpm0 / 60.0;
        }
        if seconds <= 0.0 {
            return seconds * self.segments[0].bpm0 / 60.0;
        }
        let index = self
            .segments
            .partition_point(|seg| seg.seconds <= seconds)
            .saturating_sub(1);
        let s = &self.segments[index];
        let dt = seconds - s.seconds;
        if s.slope.abs() < SLOPE_EPSILON {
            s.beat + dt * s.bpm0 / 60.0
        } else {
            s.beat + s.bpm0 * ((s.slope * dt / 60.0).exp() - 1.0) / s.slope
        }
    }

    /// Exact (unrounded) timeline sample position of `beats`.
    pub fn beats_to_samples_f64(&self, beats: f64) -> f64 {
        self.beats_to_seconds(beats) * self.sample_rate
    }

    /// Timeline sample of `beats`, rounded to the nearest sample (legacy `llround` rule that keeps
    /// long pattern loops on the grid).
    pub fn beats_to_samples(&self, beats: f64) -> i64 {
        llround(self.beats_to_seconds(beats) * self.sample_rate)
    }

    /// Sample length of `[start_beats, start_beats + length_beats)`: the plain rounded conversion
    /// of the length without tempo changes (legacy rounding), the exact span with them.
    pub fn beat_span_to_samples(&self, start_beats: f64, length_beats: f64) -> i64 {
        if !self.tempo_active {
            return self.beats_to_samples(length_beats);
        }
        self.beats_to_samples(start_beats + length_beats) - self.beats_to_samples(start_beats)
    }

    /// Beats at timeline sample `samples`.
    #[allow(
        clippy::cast_precision_loss,
        reason = "timeline positions stay far below 2^53 samples"
    )]
    pub fn samples_to_beats(&self, samples: i64) -> f64 {
        self.samples_to_beats_f64(samples as f64)
    }

    /// Beats at a fractional timeline sample position.
    pub fn samples_to_beats_f64(&self, samples: f64) -> f64 {
        self.seconds_to_beats(samples / self.sample_rate)
    }

    /// Bar decomposition of `beats`, honouring meter changes.
    pub fn bar_at_beats(&self, beats: f64) -> BarPosition {
        let m = self.meter_for_beat(beats);
        let rel = (beats - m.beat).max(0.0);
        let bars_f = (rel / m.beats_per_bar + 1.0e-9).floor();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "bar counts are bounded by song length and saturate on overflow"
        )]
        let bars = bars_f as i32;
        let bar_start_beats = m.beat + bars_f * m.beats_per_bar;
        if beats < 0.0 {
            // Before the origin: count bars backwards with the base meter.
            let bpb = self.meters[0].beats_per_bar;
            let back = (beats / bpb).floor();
            #[allow(
                clippy::cast_possible_truncation,
                reason = "bar counts are bounded by song length and saturate on overflow"
            )]
            let bar = back as i32;
            let start = back * bpb;
            return BarPosition {
                bar,
                beat_in_bar: beats - start,
                time_signature: self.meters[0].signature,
                bar_start_beats: start,
                beats_per_bar: bpb,
            };
        }
        BarPosition {
            bar: m.bar.saturating_add(bars),
            beat_in_bar: beats - bar_start_beats,
            time_signature: m.signature,
            bar_start_beats,
            beats_per_bar: m.beats_per_bar,
        }
    }

    /// Beat position of the start of bar `bar` (zero-based).
    pub fn bar_to_beats(&self, bar: i32) -> f64 {
        let index = self
            .meters
            .partition_point(|m| m.bar <= bar)
            .saturating_sub(1);
        let m = &self.meters[index];
        m.beat + f64::from(bar - m.bar) * m.beats_per_bar
    }

    /// Meter in effect at `beats`.
    pub fn time_signature_at_beats(&self, beats: f64) -> TimeSignature {
        self.meter_for_beat(beats).signature
    }

    fn segment_for_beat(&self, beats: f64) -> &Segment {
        let index = self
            .segments
            .partition_point(|seg| seg.beat <= beats)
            .saturating_sub(1);
        &self.segments[index]
    }

    fn meter_for_beat(&self, beats: f64) -> &MeterSegment {
        let probe = beats + 1.0e-9;
        let index = self
            .meters
            .partition_point(|m| m.beat <= probe)
            .saturating_sub(1);
        &self.meters[index]
    }
}

impl Default for TempoMap {
    /// 48 kHz, 120 bpm, 4/4.
    fn default() -> Self {
        Self::constant(48_000.0, 120.0, TimeSignature::COMMON)
    }
}

fn segment_seconds(s: &Segment, beats: f64) -> f64 {
    let db = beats - s.beat;
    if s.slope.abs() < SLOPE_EPSILON {
        return s.seconds + db * 60.0 / s.bpm0;
    }
    let end = (s.bpm0 + s.slope * db).max(TempoMap::MIN_BPM);
    s.seconds + 60.0 / s.slope * (end / s.bpm0).ln()
}

fn sanitise_tempo(points: &[TempoPoint]) -> Vec<TempoPoint> {
    let mut tempo: Vec<TempoPoint> = points
        .iter()
        .filter(|p| p.beat.is_finite() && p.bpm.is_finite() && p.beat >= 0.0)
        .map(|p| TempoPoint {
            bpm: p.bpm.clamp(TempoMap::MIN_BPM, TempoMap::MAX_BPM),
            ..*p
        })
        .collect();
    tempo.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    tempo.dedup_by(|b, a| (a.beat - b.beat).abs() < 1.0e-9);
    if let Some(first) = tempo.first().copied()
        && first.beat > 0.0
    {
        tempo.insert(
            0,
            TempoPoint {
                beat: 0.0,
                bpm: first.bpm,
                shape: TempoShape::Step,
            },
        );
    }
    tempo.truncate(TempoMap::MAX_TEMPO_POINTS);
    if let Some(last) = tempo.last_mut() {
        last.shape = TempoShape::Step;
    }
    tempo
}

fn sanitise_meter(points: &[MeterPoint]) -> Vec<MeterPoint> {
    let mut meter: Vec<MeterPoint> = points
        .iter()
        .copied()
        .filter(|m| {
            m.bar >= 1 && (1..=64).contains(&m.numerator) && valid_denominator(m.denominator)
        })
        .collect();
    meter.sort_by_key(|m| m.bar);
    meter.dedup_by_key(|m| m.bar);
    meter.truncate(TempoMap::MAX_METER_POINTS);
    meter
}

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    reason = "tests reproduce the legacy llround arithmetic"
)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, tol: f64) -> bool {
        (a - b).abs() <= tol
    }

    fn ramp_map(sr: f64) -> TempoMap {
        TempoMap::build(
            sr,
            120.0,
            TimeSignature::COMMON,
            &[
                TempoPoint {
                    beat: 0.0,
                    bpm: 120.0,
                    shape: TempoShape::Step,
                },
                TempoPoint {
                    beat: 8.0,
                    bpm: 90.0,
                    shape: TempoShape::Ramp,
                },
                TempoPoint {
                    beat: 24.0,
                    bpm: 150.0,
                    shape: TempoShape::Step,
                },
            ],
            &[],
        )
    }

    #[test]
    fn constant_tempo_matches_legacy_arithmetic() {
        let map = TempoMap::constant(44_100.0, 124.0, TimeSignature::COMMON);
        assert!(!map.has_tempo_changes());
        for k in 0..2000 {
            let beats = f64::from(k) * 0.37;
            let legacy = (beats * 60.0 / 124.0 * 44_100.0).round() as i64;
            assert_eq!(map.beats_to_samples(beats), legacy);
            let s = i64::from(k) * 977;
            let legacy_beats = (s as f64 / 44_100.0) * 124.0 / 60.0;
            assert_eq!(map.samples_to_beats(s).to_bits(), legacy_beats.to_bits());
        }
    }

    #[test]
    fn step_segments_are_piecewise_linear() {
        let map = ramp_map(48_000.0);
        // 8 beats at 120 bpm = 4 s.
        assert!(close(map.beats_to_seconds(8.0), 4.0, 1e-12));
        assert_eq!(map.beats_to_samples(8.0), 192_000);
        assert!(close(map.bpm_at_beats(4.0), 120.0, 0.0));
    }

    #[test]
    fn ramp_is_exact_integral() {
        let map = ramp_map(48_000.0);
        // Ramp 90 -> 150 over 16 beats: k = 3.75 bpm/beat; t = 60/k ln(150/90).
        let k = 60.0 / 16.0;
        let expected = 4.0 + 60.0 / k * (150.0f64 / 90.0).ln();
        assert!(close(map.beats_to_seconds(24.0), expected, 1e-12));
        assert!(close(map.bpm_at_beats(16.0), 120.0, 1e-9));
        // Inverse.
        assert!(close(map.seconds_to_beats(expected), 24.0, 1e-9));
    }

    #[test]
    fn round_trip_over_four_hours_with_many_ramps() {
        let mut points = Vec::new();
        for i in 0..4096 {
            let beat = f64::from(i) * 4.0;
            let bpm = 60.0 + 80.0 * ((f64::from(i) * 0.37).sin() * 0.5 + 0.5);
            points.push(TempoPoint {
                beat,
                bpm,
                shape: if i % 3 == 0 {
                    TempoShape::Step
                } else {
                    TempoShape::Ramp
                },
            });
        }
        let map = TempoMap::build(48_000.0, 120.0, TimeSignature::COMMON, &points, &[]);
        let end = map.beats_to_seconds(16_383.0);
        assert!(end > 2.5 * 3600.0, "song is {end} s");
        let mut worst: f64 = 0.0;
        for i in 0..20_000 {
            let beats = f64::from(i) * 0.819_3;
            let t = map.beats_to_seconds(beats);
            let back = map.seconds_to_beats(t);
            let t2 = map.beats_to_seconds(back);
            worst = worst.max((t2 - t).abs());
        }
        assert!(worst < 1e-9, "worst round trip error {worst} s");
    }

    #[test]
    fn sanitise_rules() {
        let map = TempoMap::build(
            48_000.0,
            120.0,
            TimeSignature::COMMON,
            &[
                TempoPoint {
                    beat: 4.0,
                    bpm: 2000.0,
                    shape: TempoShape::Ramp,
                },
                TempoPoint {
                    beat: 2.0,
                    bpm: 5.0,
                    shape: TempoShape::Ramp,
                },
                TempoPoint {
                    beat: 2.0 + 1e-12,
                    bpm: 60.0,
                    shape: TempoShape::Step,
                },
                TempoPoint {
                    beat: f64::NAN,
                    bpm: 60.0,
                    shape: TempoShape::Step,
                },
            ],
            &[],
        );
        let pts: Vec<TempoPoint> = map.tempo_points().collect();
        assert_eq!(pts.len(), 3);
        assert!(close(pts[0].beat, 0.0, 0.0));
        assert!(close(pts[0].bpm, TempoMap::MIN_BPM, 0.0));
        assert!(close(pts[2].bpm, TempoMap::MAX_BPM, 0.0));
        assert_eq!(pts[2].shape, TempoShape::Step);
    }

    #[test]
    fn single_point_is_constant_tempo() {
        let map = TempoMap::build(
            48_000.0,
            120.0,
            TimeSignature::COMMON,
            &[TempoPoint {
                beat: 0.0,
                bpm: 96.0,
                shape: TempoShape::Ramp,
            }],
            &[],
        );
        assert!(!map.has_tempo_changes());
        assert!(close(map.base_bpm(), 96.0, 0.0));
    }

    #[test]
    fn meter_changes_follow_bar_lines() {
        let map = TempoMap::build(
            48_000.0,
            120.0,
            TimeSignature::COMMON,
            &[],
            &[
                MeterPoint {
                    bar: 2,
                    numerator: 7,
                    denominator: 8,
                },
                MeterPoint {
                    bar: 4,
                    numerator: 3,
                    denominator: 4,
                },
                MeterPoint {
                    bar: 0,
                    numerator: 5,
                    denominator: 4,
                },
                MeterPoint {
                    bar: 6,
                    numerator: 3,
                    denominator: 5,
                },
            ],
        );
        assert!(map.has_meter_changes());
        // Bars 0,1 = 4/4 (8 beats), bars 2,3 = 7/8 (3.5 beats each) -> bar 4 at 15 beats.
        assert!(close(map.bar_to_beats(2), 8.0, 0.0));
        assert!(close(map.bar_to_beats(4), 15.0, 0.0));
        assert!(close(map.bar_to_beats(5), 18.0, 0.0));
        let p = map.bar_at_beats(16.0);
        assert_eq!(p.bar, 4);
        assert!(close(p.beat_in_bar, 1.0, 1e-12));
        assert_eq!(p.time_signature.numerator, 3);
        let q = map.bar_at_beats(9.75);
        assert_eq!(q.bar, 2);
        assert_eq!(q.time_signature.denominator, 8);
        assert_eq!(map.meter_points().count(), 2);
    }

    #[test]
    fn negative_positions_extrapolate_base_tempo() {
        let map = ramp_map(48_000.0);
        assert_eq!(map.beats_to_samples(-1.0), -24_000);
        assert!(close(map.samples_to_beats(-48_000), -2.0, 1e-12));
        let p = map.bar_at_beats(-1.0);
        assert_eq!(p.bar, -1);
        assert!(close(p.bar_start_beats, -4.0, 0.0));
    }

    #[test]
    fn scaling_preserves_shape() {
        let map = ramp_map(48_000.0).scaled_to_bpm(60.0);
        assert!(close(map.base_bpm(), 60.0, 1e-12));
        assert!(close(map.bpm_at_beats(24.0), 75.0, 1e-9));
        assert!(map.has_tempo_changes());
    }

    #[test]
    fn sample_rate_change_keeps_musical_time() {
        let map = ramp_map(48_000.0);
        let hi = map.with_sample_rate(96_000.0);
        assert!(close(
            hi.beats_to_samples_f64(20.0),
            2.0 * map.beats_to_samples_f64(20.0),
            1e-6
        ));
    }
}
