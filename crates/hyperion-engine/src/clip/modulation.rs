//! Per-clip sampler modulation of arrangement audio clips: the DAHDSR envelope, the LFO and
//! the one-pole filter (as 1.x applies them).
//!
//! Everything but the filter is a pure function of the time since the clip start, so a clip
//! sounds the same wherever a block boundary falls. The filter keeps one state value per
//! channel ([`ClipModState`]).
//!
//! Order per sample, as in the legacy code: the clip's gain and fades, then the envelope and
//! the LFO volume factor, then pan, then the LFO pan factor, then the filter (first two
//! channels only).

use crate::pattern::{FilterType, LfoShape, LfoTarget};
use crate::tempo::TempoMap;

/// Sampler settings of an audio clip. The default switches everything off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipModulation {
    /// The envelope shapes the clip's level.
    pub envelope_enabled: bool,
    /// Envelope delay in seconds (silence from the clip start).
    pub env_delay: f32,
    /// Attack in seconds.
    pub env_attack: f32,
    /// Hold in seconds.
    pub env_hold: f32,
    /// Decay in seconds.
    pub env_decay: f32,
    /// Sustain level 0..=1.
    pub env_sustain: f32,
    /// Release in seconds, counted back from the clip end.
    pub env_release: f32,
    /// The LFO runs.
    pub lfo_enabled: bool,
    /// Waveform.
    pub lfo_shape: LfoShape,
    /// What the LFO moves. [`LfoTarget::Pitch`] does nothing on a clip.
    pub lfo_target: LfoTarget,
    /// Seconds before the LFO starts.
    pub lfo_delay: f32,
    /// Seconds over which the LFO depth rises.
    pub lfo_attack: f32,
    /// Depth -1..=1.
    pub lfo_amount: f32,
    /// Rate in Hz.
    pub lfo_speed: f32,
    /// The filter runs.
    pub filter_enabled: bool,
    /// Low-pass or high-pass.
    pub filter_type: FilterType,
    /// Cutoff coefficient 0.001..=1 (per sample, as stored by the project).
    pub filter_cutoff: f32,
    /// Resonance 0..=1.
    pub filter_resonance: f32,
}

impl Default for ClipModulation {
    fn default() -> Self {
        Self {
            envelope_enabled: false,
            env_delay: 0.0,
            env_attack: 0.05,
            env_hold: 0.1,
            env_decay: 0.2,
            env_sustain: 0.8,
            env_release: 0.3,
            lfo_enabled: false,
            lfo_shape: LfoShape::Sine,
            lfo_target: LfoTarget::Volume,
            lfo_delay: 0.0,
            lfo_attack: 0.0,
            lfo_amount: 0.0,
            lfo_speed: 1.0,
            filter_enabled: false,
            filter_type: FilterType::LowPass,
            filter_cutoff: 1.0,
            filter_resonance: 0.0,
        }
    }
}

impl ClipModulation {
    /// Anything is switched on.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.envelope_enabled || self.lfo_enabled || self.filter_enabled
    }

    /// Envelope level while the clip is held.
    fn held_envelope_gain(&self, seconds: f64) -> f32 {
        if !self.envelope_enabled {
            return 1.0;
        }
        if !seconds.is_finite() || seconds < 0.0 {
            return 0.0;
        }
        let delay = f64::from(self.env_delay).max(0.0);
        let attack = f64::from(self.env_attack).max(0.0);
        let hold = f64::from(self.env_hold).max(0.0);
        let decay = f64::from(self.env_decay).max(0.0);
        let sustain = f64::from(self.env_sustain).clamp(0.0, 1.0);
        let gain = if seconds < delay {
            0.0
        } else if seconds < delay + attack {
            (seconds - delay) / attack
        } else if seconds < delay + attack + hold {
            1.0
        } else if seconds < delay + attack + hold + decay {
            1.0 - (1.0 - sustain) * (seconds - delay - attack - hold) / decay
        } else {
            sustain
        };
        if gain.is_finite() {
            #[allow(clippy::cast_possible_truncation, reason = "a level between 0 and 1")]
            let gain = gain.clamp(0.0, 1.0) as f32;
            gain
        } else {
            0.0
        }
    }

    /// Envelope level `seconds` into a clip of `duration` seconds: the
    /// held envelope, faded over the release time before the clip end.
    #[must_use]
    pub fn envelope_gain(&self, seconds: f64, duration: f64) -> f32 {
        if !self.envelope_enabled {
            return 1.0;
        }
        if !seconds.is_finite() || seconds < 0.0 || seconds >= duration {
            return 0.0;
        }
        let release = f64::from(self.env_release).max(0.0);
        let tail = if release > 0.0 {
            #[allow(clippy::cast_possible_truncation, reason = "a level between 0 and 1")]
            let tail = ((duration - seconds) / release).clamp(0.0, 1.0) as f32;
            tail
        } else {
            1.0
        };
        self.held_envelope_gain(seconds) * tail
    }

    /// LFO value `seconds` into the clip, -1..=1 times the depth.
    #[must_use]
    pub fn lfo(&self, seconds: f64) -> f32 {
        let finite = self.lfo_speed.is_finite()
            && self.lfo_amount.is_finite()
            && self.lfo_delay.is_finite()
            && self.lfo_attack.is_finite();
        if !self.lfo_enabled
            || !seconds.is_finite()
            || !finite
            || seconds < f64::from(self.lfo_delay)
        {
            return 0.0;
        }
        let phase = (seconds * f64::from(self.lfo_speed)).max(0.0) % 1.0;
        let wave = match self.lfo_shape {
            LfoShape::Sine => (phase * core::f64::consts::TAU).sin(),
            LfoShape::Triangle => {
                if phase < 0.25 {
                    phase * 4.0
                } else if phase < 0.75 {
                    2.0 - phase * 4.0
                } else {
                    phase * 4.0 - 4.0
                }
            }
            LfoShape::Square => {
                if phase < 0.5 {
                    1.0
                } else {
                    -1.0
                }
            }
        };
        let attack = if self.lfo_attack > 0.0 {
            ((seconds - f64::from(self.lfo_delay)) / f64::from(self.lfo_attack)).clamp(0.0, 1.0)
        } else {
            1.0
        };
        #[allow(clippy::cast_possible_truncation, reason = "a value between -1 and 1")]
        let value = (wave * attack * f64::from(self.lfo_amount).clamp(-1.0, 1.0)) as f32;
        value
    }

    /// Level factor of the LFO value `modulation`.
    #[must_use]
    pub fn volume_multiplier(&self, modulation: f32) -> f32 {
        if self.lfo_target == LfoTarget::Volume {
            (1.0 + modulation).clamp(0.0, 1.5)
        } else {
            1.0
        }
    }

    /// Per-channel factor of a pan LFO: channel 0 falls as the value
    /// rises, the others rise.
    #[must_use]
    pub fn pan_multiplier(&self, modulation: f32, channel: usize) -> f32 {
        if self.lfo_target == LfoTarget::Pan {
            let side = if channel == 0 {
                -modulation
            } else {
                modulation
            };
            (1.0 + side).clamp(0.0, 1.5)
        } else {
            1.0
        }
    }

    /// One filter step; `state` is the channel's filter memory.
    #[must_use]
    pub fn filter(&self, modulation: f32, input: f32, state: &mut f32) -> f32 {
        if !self.filter_enabled {
            return input;
        }
        let sweep = if self.lfo_target == LfoTarget::Cutoff {
            (1.0 + modulation).clamp(0.02, 2.0)
        } else {
            1.0
        };
        let cutoff = (self.filter_cutoff * sweep).clamp(0.001, 1.0);
        let wobble = if self.lfo_target == LfoTarget::Resonance {
            modulation * 0.5
        } else {
            0.0
        };
        let resonance = (self.filter_resonance + wobble).clamp(0.0, 1.0);
        *state += cutoff * ((input - *state * resonance * 0.45) - *state);
        if !state.is_finite() {
            *state = 0.0;
            return 0.0;
        }
        match self.filter_type {
            FilterType::LowPass => *state,
            FilterType::HighPass => input - *state,
        }
    }
}

/// A clip's modulation with the times it needs, resolved when the session is compiled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipModulationRt {
    /// The settings.
    pub settings: ClipModulation,
    /// Seconds per timeline sample.
    pub seconds_per_sample: f64,
    /// Clip length in seconds.
    pub duration: f64,
}

impl ClipModulationRt {
    /// The modulation of a clip of `length` timeline samples at `sample_rate`; `None` when
    /// nothing is switched on (the clip then renders exactly as without modulation).
    #[must_use]
    pub fn new(settings: &ClipModulation, length: i64, sample_rate: f64) -> Option<Self> {
        (settings.is_active() && sample_rate.is_finite() && sample_rate > 0.0).then(|| {
            #[allow(clippy::cast_precision_loss, reason = "clip lengths far below 2^53")]
            let duration = length.max(0) as f64 / sample_rate;
            Self {
                settings: *settings,
                seconds_per_sample: 1.0 / sample_rate,
                duration,
            }
        })
    }

    /// Applies envelope, LFO and filter to the clip sample `value` of output channel
    /// `channel` at clip offset `offset` (timeline samples from the clip start). `value`
    /// already carries the clip's gain, fades and pan.
    #[must_use]
    pub fn apply(&self, value: f32, offset: i64, channel: usize, state: &mut ClipModState) -> f32 {
        #[allow(clippy::cast_precision_loss, reason = "clip offsets far below 2^53")]
        let seconds = offset as f64 * self.seconds_per_sample;
        let lfo = self.settings.lfo(seconds);
        let mut out = value
            * self.settings.envelope_gain(seconds, self.duration)
            * self.settings.volume_multiplier(lfo)
            * self.settings.pan_multiplier(lfo, channel);
        if let Some(memory) = state.filter.get_mut(channel) {
            out = self.settings.filter(lfo, out, memory);
        }
        out
    }
}

/// A gain envelope value at or below this many dB is silence.
pub const CLIP_GAIN_FLOOR_DB: f32 = -70.0;

/// Gain and pan envelopes of one audio clip (the legacy clip editor's envelopes). Points
/// are `(clip-local beat, value)` sorted by beat; an empty list switches that envelope off.
/// Between points the value moves in a straight line; before the first and after the last
/// point it holds.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClipEnvelopeDesc {
    /// Index of the clip in the track's audio clips.
    pub clip: usize,
    /// Gain in dB ([`CLIP_GAIN_FLOOR_DB`] and below: silence).
    pub gain_db: Vec<(f64, f32)>,
    /// Pan -1..=1, applied as a balance on top of the clip's pan (stereo outputs only).
    pub pan: Vec<(f64, f32)>,
    /// Pitch in semitones (`-24..=24`): the clip is read faster or slower by `2^(p / 12)`
    /// on top of its own pitch, so its sound moves through the source at a varying speed
    /// while its place and length on the timeline stay (see [`ClipPitchWarp`]).
    pub pitch: Vec<(f64, f32)>,
}

/// Largest pitch envelope value in semitones (either way).
pub const CLIP_PITCH_RANGE: f32 = 24.0;

fn pitch_speed(semitones: f32) -> f64 {
    (f64::from(semitones) / 12.0).exp2()
}

/// Integral of the read speed over `span` while the pitch moves in a straight line from `p0`
/// to `p1` semitones (exact).
fn pitch_segment_integral(span: f64, p0: f32, p1: f32) -> f64 {
    let dp = f64::from(p1) - f64::from(p0);
    if dp.abs() < 1.0e-7 {
        span * pitch_speed(p0)
    } else {
        span * (pitch_speed(p1) - pitch_speed(p0)) / (dp * core::f64::consts::LN_2 / 12.0)
    }
}

/// A clip's pitch envelope, resolved at compile time: how far into its source the clip has
/// read at each timeline offset.
///
/// Matches HyperION 1.x behaviour: the read speed is `2^(p / 12)` with the
/// pitch linear between points and held outside them, and the position is its exact integral
/// from the clip start. It is a pure function of the offset, so a locate lands on the right
/// source frame and block sizes do not matter. Points are placed on the timeline through the
/// tempo map (the legacy code uses the tempo of the current block).
#[derive(Debug, Clone, PartialEq)]
pub struct ClipPitchWarp {
    /// (clip offset in samples, semitones), sorted by offset.
    points: Vec<(f64, f32)>,
    /// Integral of the read speed from offset 0 to each point, in samples.
    integral: Vec<f64>,
    max_speed: f64,
}

impl ClipPitchWarp {
    /// The pitch envelope `points` (`(clip-local beat, semitones)`) of a clip that starts at
    /// `start_beat` (timeline sample `clip_start`); `None` without usable points.
    #[must_use]
    pub fn new(
        points: &[(f64, f32)],
        start_beat: f64,
        clip_start: i64,
        tempo: &TempoMap,
    ) -> Option<Self> {
        #[allow(
            clippy::cast_precision_loss,
            reason = "timeline samples stay below 2^53"
        )]
        let origin = clip_start as f64;
        let mut placed: Vec<(f64, f32)> = points
            .iter()
            .filter(|(beat, value)| beat.is_finite() && value.is_finite())
            .map(|(beat, value)| {
                (
                    (tempo.beats_to_samples_f64(start_beat + beat) - origin).max(0.0),
                    value.clamp(-CLIP_PITCH_RANGE, CLIP_PITCH_RANGE),
                )
            })
            .collect();
        placed.sort_by(|a, b| a.0.total_cmp(&b.0));
        let first = *placed.first()?;
        let mut integral = Vec::with_capacity(placed.len());
        let mut total = first.0 * pitch_speed(first.1);
        integral.push(total);
        for pair in placed.windows(2) {
            if let [a, b] = pair {
                total += pitch_segment_integral(b.0 - a.0, a.1, b.1);
                integral.push(total);
            }
        }
        let max_speed = placed
            .iter()
            .map(|(_, value)| pitch_speed(*value))
            .fold(0.0f64, f64::max);
        Some(Self {
            points: placed,
            integral,
            max_speed,
        })
    }

    /// Fastest read speed of the envelope (1 = the clip's own speed).
    #[must_use]
    pub fn max_speed(&self) -> f64 {
        self.max_speed
    }

    /// The read speed at clip offset `offset` (in samples): `2^(p / 12)` of the envelope's
    /// pitch there, held before the first point and after the last. Real-time safe.
    #[must_use]
    pub fn speed(&self, offset: f64) -> f64 {
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else {
            return 1.0;
        };
        if offset <= first.0 {
            return pitch_speed(first.1);
        }
        if offset >= last.0 {
            return pitch_speed(last.1);
        }
        let next = self.points.partition_point(|p| p.0 <= offset);
        let (Some(a), Some(b)) = (self.points.get(next.wrapping_sub(1)), self.points.get(next))
        else {
            return 1.0;
        };
        let span = b.0 - a.0;
        #[allow(clippy::cast_possible_truncation, reason = "a 0..=1 fraction")]
        let t = if span > 0.0 {
            ((offset - a.0) / span) as f32
        } else {
            1.0
        };
        pitch_speed(a.1 + (b.1 - a.1) * t)
    }

    /// Samples of the clip's own-speed playback that have passed at clip offset `offset`
    /// (in samples): `offset` itself without pitch, more above 0 semitones, less below.
    /// Real-time safe.
    #[must_use]
    pub fn warped(&self, offset: f64) -> f64 {
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else {
            return offset;
        };
        if offset <= first.0 {
            return offset * pitch_speed(first.1);
        }
        if offset >= last.0 {
            let base = self.integral.last().copied().unwrap_or(0.0);
            return base + (offset - last.0) * pitch_speed(last.1);
        }
        let next = self.points.partition_point(|p| p.0 <= offset);
        let (Some(a), Some(b), Some(base)) = (
            self.points.get(next.wrapping_sub(1)),
            self.points.get(next),
            self.integral.get(next.wrapping_sub(1)),
        ) else {
            return offset;
        };
        let span = b.0 - a.0;
        #[allow(clippy::cast_possible_truncation, reason = "a 0..=1 fraction")]
        let t = if span > 0.0 {
            ((offset - a.0) / span) as f32
        } else {
            1.0
        };
        let here = a.1 + (b.1 - a.1) * t;
        base + pitch_segment_integral(offset - a.0, a.1, here)
    }
}

/// A clip's envelopes with their points placed on the timeline, resolved at compile time.
///
/// The points are converted from beats to samples with the tempo map, and the value moves in
/// a straight line between them in time. Under a constant tempo that is the legacy curve
/// (straight in beats); across a tempo change inside a segment it differs slightly.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipEnvelopesRt {
    /// `(clip offset in samples, dB)`.
    gain: Vec<(f64, f32)>,
    /// `(clip offset in samples, pan)`.
    pan: Vec<(f64, f32)>,
}

impl ClipEnvelopesRt {
    /// Resolves `desc` for a clip that starts at `start_beat` / timeline sample `clip_start`.
    /// `None` when both envelopes are empty. Allocates; not real-time safe.
    #[must_use]
    pub fn new(
        desc: &ClipEnvelopeDesc,
        start_beat: f64,
        clip_start: i64,
        tempo: &TempoMap,
    ) -> Option<Self> {
        if desc.gain_db.is_empty() && desc.pan.is_empty() {
            return None;
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "timeline positions far below 2^53"
        )]
        let origin = clip_start as f64;
        let place = |points: &[(f64, f32)]| -> Vec<(f64, f32)> {
            let mut placed: Vec<(f64, f32)> = points
                .iter()
                .filter(|(beat, value)| beat.is_finite() && value.is_finite())
                .map(|(beat, value)| {
                    (
                        tempo.beats_to_samples_f64(start_beat + beat) - origin,
                        *value,
                    )
                })
                .collect();
            placed.sort_by(|a, b| a.0.total_cmp(&b.0));
            placed
        };
        Some(Self {
            gain: place(&desc.gain_db),
            pan: place(&desc.pan),
        })
    }

    /// Linear gain at clip offset `offset` (1 without a gain envelope).
    #[must_use]
    pub fn gain_at(&self, offset: i64) -> f32 {
        match value_at(&self.gain, offset) {
            None => 1.0,
            Some(db) if db <= CLIP_GAIN_FLOOR_DB => 0.0,
            Some(db) => 10.0_f32.powf(db * 0.05),
        }
    }

    /// Balance factor of output channel `channel` at clip offset `offset` (1 without a pan
    /// envelope): the left channel falls as the pan moves right, the others as it moves left.
    #[must_use]
    pub fn pan_factor_at(&self, offset: i64, channel: usize) -> f32 {
        let Some(pan) = value_at(&self.pan, offset) else {
            return 1.0;
        };
        let pan = pan.clamp(-1.0, 1.0);
        if channel == 0 {
            if pan > 0.0 { 1.0 - pan } else { 1.0 }
        } else if pan < 0.0 {
            1.0 + pan
        } else {
            1.0
        }
    }
}

/// Value of a sorted point list at `offset`: held outside, straight lines inside. `None` for
/// an empty list. Real-time safe (a binary search).
fn value_at(points: &[(f64, f32)], offset: i64) -> Option<f32> {
    let (first, last) = (points.first()?, points.last()?);
    #[allow(clippy::cast_precision_loss, reason = "clip offsets far below 2^53")]
    let position = offset as f64;
    if position <= first.0 {
        return Some(first.1);
    }
    if position >= last.0 {
        return Some(last.1);
    }
    // First point after the position; the one before it starts the segment.
    let next = points.partition_point(|p| p.0 <= position);
    let (a, b) = (points.get(next.checked_sub(1)?)?, points.get(next)?);
    let span = b.0 - a.0;
    if span <= 0.0 {
        return Some(b.1);
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a fraction between 0 and 1"
    )]
    let t = ((position - a.0) / span) as f32;
    Some(a.1 + (b.1 - a.1) * t)
}

/// Everything that shapes one clip's samples before they join the track: the sampler
/// modulation, the gain and pan envelopes and the clip's filter memory.
#[derive(Debug)]
pub struct ClipShaping<'a> {
    /// Sampler envelope, LFO and filter.
    pub modulation: Option<&'a ClipModulationRt>,
    /// Gain and pan envelopes.
    pub envelopes: Option<&'a ClipEnvelopesRt>,
    /// Pitch envelope (it moves the read position; the samples are not touched).
    pub pitch: Option<&'a ClipPitchWarp>,
    /// The clip's filter memory.
    pub state: &'a mut ClipModState,
}

impl ClipShaping<'_> {
    /// Shapes the clip sample `value` of output channel `channel` at clip offset `offset`.
    /// `value` already carries the clip's gain, fades and pan; `stereo` is false for a mono
    /// output, where the pan envelope does not apply. Legacy order: envelope levels, then
    /// pan, then the LFO pan factor, then the filter.
    #[must_use]
    pub fn apply(&mut self, value: f32, offset: i64, channel: usize, stereo: bool) -> f32 {
        let mut out = value;
        if let Some(envelopes) = self.envelopes {
            out *= envelopes.gain_at(offset);
            if stereo {
                out *= envelopes.pan_factor_at(offset, channel);
            }
        }
        match self.modulation {
            Some(modulation) => modulation.apply(out, offset, channel, self.state),
            None => out,
        }
    }
}

/// Filter memory of one clip (first two channels).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ClipModState {
    filter: [f32; 2],
}

impl ClipModState {
    /// Clears the filter memory.
    pub fn reset(&mut self) {
        self.filter = [0.0; 2];
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact legacy values")]

    use super::*;

    fn envelope() -> ClipModulation {
        ClipModulation {
            envelope_enabled: true,
            env_delay: 0.1,
            env_attack: 0.2,
            env_hold: 0.1,
            env_decay: 0.2,
            env_sustain: 0.5,
            env_release: 0.5,
            ..ClipModulation::default()
        }
    }

    #[test]
    fn clip_envelopes_hold_outside_and_interpolate_inside() {
        let tempo = TempoMap::constant(48_000.0, 120.0, hyperion_core::TimeSignature::COMMON);
        let desc = ClipEnvelopeDesc {
            clip: 0,
            // 0 dB at beat 1, -20 dB at beat 2, silence from beat 3.
            gain_db: vec![(1.0, 0.0), (2.0, -20.0), (3.0, -70.0)],
            pan: vec![(0.0, -1.0), (2.0, 1.0)],
            pitch: Vec::new(),
        };
        // The clip starts at beat 4 (sample 96 000); a beat is 24 000 samples.
        let rt = ClipEnvelopesRt::new(&desc, 4.0, 96_000, &tempo).unwrap();
        assert_eq!(rt.gain_at(0), 1.0);
        assert_eq!(rt.gain_at(24_000), 1.0);
        // Half way between 0 and -20 dB is -10 dB.
        assert!((rt.gain_at(36_000) - 10.0_f32.powf(-0.5)).abs() < 1e-6);
        assert!((rt.gain_at(48_000) - 0.1).abs() < 1e-6);
        assert_eq!(rt.gain_at(72_000), 0.0);
        assert_eq!(rt.gain_at(500_000), 0.0);
        // Pan from hard left to hard right over two beats.
        assert_eq!((rt.pan_factor_at(0, 0), rt.pan_factor_at(0, 1)), (1.0, 0.0));
        assert_eq!(
            (rt.pan_factor_at(24_000, 0), rt.pan_factor_at(24_000, 1)),
            (1.0, 1.0)
        );
        assert_eq!(
            (rt.pan_factor_at(36_000, 0), rt.pan_factor_at(36_000, 1)),
            (0.5, 1.0)
        );
        assert_eq!(rt.pan_factor_at(90_000, 0), 0.0);

        // No points: no envelope at all.
        assert!(ClipEnvelopesRt::new(&ClipEnvelopeDesc::default(), 0.0, 0, &tempo).is_none());

        // Shaping without sampler modulation; a mono output ignores the pan envelope.
        let mut state = ClipModState::default();
        let mut shaping = ClipShaping {
            modulation: None,
            envelopes: Some(&rt),
            pitch: None,
            state: &mut state,
        };
        assert!((shaping.apply(1.0, 48_000, 1, true) - 0.1).abs() < 1e-6);
        assert_eq!(shaping.apply(1.0, 0, 1, true), 0.0);
        assert_eq!(shaping.apply(1.0, 0, 1, false), 1.0);
    }

    #[test]
    fn the_default_does_nothing() {
        let off = ClipModulation::default();
        assert!(!off.is_active());
        assert!(ClipModulationRt::new(&off, 48_000, 48_000.0).is_none());
        assert_eq!(off.envelope_gain(0.3, 1.0), 1.0);
        assert_eq!(off.lfo(0.3), 0.0);
        assert_eq!(off.volume_multiplier(0.4), 1.4);
        let mut state = 0.0;
        assert_eq!(off.filter(0.0, 0.7, &mut state), 0.7);
    }

    #[test]
    fn the_envelope_follows_its_stages_and_releases_before_the_end() {
        let e = envelope();
        let long = 10.0;
        assert_eq!(e.envelope_gain(0.05, long), 0.0);
        assert!((e.envelope_gain(0.2, long) - 0.5).abs() < 1e-6);
        assert_eq!(e.envelope_gain(0.35, long), 1.0);
        assert!((e.envelope_gain(0.5, long) - 0.75).abs() < 1e-6);
        assert_eq!(e.envelope_gain(2.0, long), 0.5);
        // The release counts back from the clip end.
        assert!((e.envelope_gain(9.75, long) - 0.25).abs() < 1e-6);
        assert_eq!(e.envelope_gain(10.0, long), 0.0);
        assert_eq!(e.envelope_gain(-0.1, long), 0.0);
    }

    #[test]
    fn the_lfo_waits_rises_and_keeps_its_shape() {
        let mut m = ClipModulation {
            lfo_enabled: true,
            lfo_delay: 1.0,
            lfo_attack: 2.0,
            lfo_amount: 0.5,
            lfo_speed: 1.0,
            lfo_shape: LfoShape::Square,
            ..ClipModulation::default()
        };
        assert_eq!(m.lfo(0.5), 0.0);
        // One second after the delay the depth is at half.
        assert!((m.lfo(2.0) - 0.25).abs() < 1e-6);
        assert!((m.lfo(3.75) + 0.5).abs() < 1e-6);
        m.lfo_shape = LfoShape::Triangle;
        assert!((m.lfo(4.25) - 0.5).abs() < 1e-6);
        m.lfo_shape = LfoShape::Sine;
        assert!((m.lfo(4.25) - 0.5).abs() < 1e-6);
        // Volume is the default target; the factor is limited to 0..=1.5.
        assert_eq!(m.volume_multiplier(0.9), 1.5);
        assert_eq!(m.pan_multiplier(0.5, 0), 1.0);
        m.lfo_target = LfoTarget::Pan;
        assert_eq!(m.volume_multiplier(0.9), 1.0);
        assert_eq!(
            (m.pan_multiplier(0.5, 0), m.pan_multiplier(0.5, 1)),
            (0.5, 1.5)
        );
    }

    #[test]
    fn the_filter_is_the_legacy_one_pole() {
        let mut m = ClipModulation {
            filter_enabled: true,
            filter_cutoff: 0.25,
            ..ClipModulation::default()
        };
        let mut state = 0.0;
        // A step settles towards the input.
        let first = m.filter(0.0, 1.0, &mut state);
        assert_eq!(first, 0.25);
        let second = m.filter(0.0, 1.0, &mut state);
        assert_eq!(second, 0.25 + 0.25 * 0.75);
        m.filter_type = FilterType::HighPass;
        let mut state = 0.0;
        assert_eq!(m.filter(0.0, 1.0, &mut state), 0.75);
        // A broken state recovers as silence.
        let mut state = f32::NAN;
        assert_eq!(m.filter(0.0, 1.0, &mut state), 0.0);
        assert_eq!(state, 0.0);
    }

    #[test]
    fn apply_combines_the_parts_per_channel() {
        let rt = ClipModulationRt::new(&envelope(), 96_000, 48_000.0).unwrap();
        assert_eq!(rt.duration, 2.0);
        let mut state = ClipModState::default();
        // 0.2 s into the clip the attack is half way.
        let value = rt.apply(1.0, 9_600, 0, &mut state);
        assert!((value - 0.5).abs() < 1e-6);
        // Channels beyond the second are not filtered but still shaped.
        assert!((rt.apply(1.0, 9_600, 5, &mut state) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn the_pitch_warp_is_the_integral_of_the_read_speed() {
        let tempo = TempoMap::constant(48_000.0, 120.0, hyperion_core::TimeSignature::COMMON);
        // No usable point: no warp.
        assert!(ClipPitchWarp::new(&[], 4.0, 96_000, &tempo).is_none());
        // An octave up throughout: twice the speed.
        let octave = ClipPitchWarp::new(&[(0.0, 12.0)], 4.0, 96_000, &tempo).unwrap();
        assert!((octave.warped(1_000.0) - 2_000.0).abs() < 1e-6);
        assert!((octave.max_speed() - 2.0).abs() < 1e-12);
        // A ramp from 0 to +12 over one beat (24 000 samples), then held.
        let ramp = ClipPitchWarp::new(&[(0.0, 0.0), (1.0, 12.0)], 4.0, 96_000, &tempo).unwrap();
        let beat = 24_000.0;
        let at_end = beat / core::f64::consts::LN_2;
        assert_eq!(ramp.warped(0.0), 0.0);
        assert!((ramp.warped(beat) - at_end).abs() < 1e-6);
        assert!((ramp.warped(beat + 100.0) - (at_end + 200.0)).abs() < 1e-6);
        // Half way the pitch is +6: the integral of 2^(x/beat) up to there.
        let half = beat * (2f64.sqrt() - 1.0) / core::f64::consts::LN_2;
        assert!((ramp.warped(beat / 2.0) - half).abs() < 1e-3);
        // Values are limited to two octaves.
        let wild = ClipPitchWarp::new(&[(0.0, 90.0)], 0.0, 0, &tempo).unwrap();
        assert!((wild.max_speed() - 4.0).abs() < 1e-12);
    }
}
