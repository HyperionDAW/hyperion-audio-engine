//! Sample and synth voices of a lane and the fixed per-lane voice
//! bank they live in.
//!
//! Every voice state change happens at an exact sample: a voice carries countdowns (gate, clip
//! end, layer start, choke) instead of block-relative offsets, and the player applies note events
//! between samples. The output therefore depends only on absolute positions, never on how the
//! timeline is split into blocks.

use std::f32::consts::FRAC_PI_2;
use std::f64::consts::TAU;
use std::ops::Range;

use super::expr::{Vibrato, curve_semitones, transition_shape};
use super::model::{
    FilterType, LaneSnapshot, LaneSource, LfoShape, LfoTarget, SampleData, SampleLane,
    SamplerParams, Trim,
};
use super::player::PlayerStats;
use super::timing::{
    InstanceClock, choke_fade_samples, min_boundary_fade_samples, retrigger_samples,
    round_half_even, safety_attack_samples,
};
use crate::tempo::TempoMap;

/// Voices per lane.
pub const VOICES_PER_LANE: usize = 32;

/// Sample-rate dependent constants of the voice DSP.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RateConsts {
    pub(crate) sr: f64,
    pub(crate) safety: i64,
    pub(crate) min_fade: i64,
    pub(crate) choke: i64,
    pub(crate) retrigger: i32,
    /// `48000 / sr` for the filter correction; `None` at 48 kHz (legacy-identical).
    pub(crate) filter_exp: Option<f32>,
}

impl RateConsts {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ratio of two sample rates, f32 precision is enough"
    )]
    pub(crate) fn new(sr: f64) -> Self {
        let filter_exp = ((sr - 48_000.0).abs() > 1.0e-9).then(|| (48_000.0 / sr) as f32);
        Self {
            sr,
            safety: safety_attack_samples(sr),
            min_fade: min_boundary_fade_samples(sr),
            choke: choke_fade_samples(sr),
            retrigger: retrigger_samples(sr),
            filter_exp,
        }
    }
}

/// Retrigger transition: removes the step caused by
/// replacing a sounding voice or by a loop jump.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct RetriggerTransition {
    prev: [f32; 2],
    correction: [f32; 2],
    remaining: i32,
    total: i32,
    pending: bool,
}

impl RetriggerTransition {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn retrigger(&mut self, total: i32) {
        self.total = total;
        self.remaining = total;
        self.pending = true;
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "small sample counts convert exactly"
    )]
    pub(crate) fn process(&mut self, left: &mut f32, right: &mut f32) {
        if self.pending {
            self.correction = [self.prev[0] - *left, self.prev[1] - *right];
            self.pending = false;
        }
        if self.remaining > 0 {
            let w = self.remaining as f32 / self.total.max(1) as f32;
            *left += self.correction[0] * w;
            *right += self.correction[1] * w;
            self.remaining -= 1;
        }
        self.prev = [
            if left.is_finite() { *left } else { 0.0 },
            if right.is_finite() { *right } else { 0.0 },
        ];
    }
}

/// One lane voice (the legacy pattern engine's own lane voice class).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Voice {
    pub(crate) active: bool,
    /// Instance (clip) owning the voice; `None` once retired, stopped or seeked away.
    pub(crate) owner: Option<u64>,
    pub(crate) note_id: u32,
    pub(crate) repeat: u8,
    pub(crate) note_midi: i32,
    /// Fat/echo/arp copy: never a legato target.
    pub(crate) layer: bool,
    pub(crate) pos: f64,
    pub(crate) effective_ratio: f64,
    pub(crate) base_ratio: f64,
    pub(crate) target_ratio: f64,
    pub(crate) ratio_step: f64,
    pub(crate) glide_remaining: i64,
    pub(crate) synth_freq: f64,
    pub(crate) base_synth_freq: f64,
    pub(crate) target_synth_freq: f64,
    pub(crate) synth_freq_step: f64,
    /// Synth phase in cycles (accumulated).
    pub(crate) synth_phase: f64,
    pub(crate) target_volume: f32,
    pub(crate) pan: f32,
    pub(crate) releasing: bool,
    pub(crate) release_start: f32,
    pub(crate) release_counter: i64,
    pub(crate) age: i64,
    pub(crate) start_delay: i64,
    /// Samples until the gate closes (`-1` = none).
    pub(crate) release_in: i64,
    /// Samples until the clip ends (`-1` = none).
    pub(crate) clip_end_in: i64,
    pub(crate) filter: [f32; 2],
    pub(crate) safety: i64,
    pub(crate) transition: RetriggerTransition,
    pub(crate) choke_delay: i64,
    pub(crate) choke_remaining: i64,
    pub(crate) choke_total: i64,
    pub(crate) vibrato: Option<Vibrato>,
    pub(crate) note_seconds: f64,
    pub(crate) seconds_per_beat: f64,
    pub(crate) has_curve: bool,
    pub(crate) expr_origin: i64,
    /// Refresh the expression pitch at the next rendered sample.
    pub(crate) expr_due: bool,
    /// The sample loop wrapped at least once (no start fade afterwards).
    pub(crate) looped: bool,
    /// Onset of the note in pattern beats (an edit of the pattern tells a moved note by it).
    pub(crate) beat: f64,
    /// Length of the note in beats (an edit moves the gate by the change).
    pub(crate) length: f64,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            active: false,
            owner: None,
            note_id: 0,
            repeat: 0,
            note_midi: 60,
            layer: false,
            pos: 0.0,
            effective_ratio: 1.0,
            base_ratio: 1.0,
            target_ratio: 1.0,
            ratio_step: 0.0,
            glide_remaining: 0,
            synth_freq: 440.0,
            base_synth_freq: 440.0,
            target_synth_freq: 440.0,
            synth_freq_step: 0.0,
            synth_phase: 0.0,
            target_volume: 0.0,
            pan: 0.0,
            releasing: false,
            release_start: 1.0,
            release_counter: 0,
            age: 0,
            start_delay: 0,
            release_in: -1,
            clip_end_in: -1,
            filter: [0.0; 2],
            safety: 0,
            transition: RetriggerTransition::default(),
            choke_delay: -1,
            choke_remaining: 0,
            choke_total: 0,
            vibrato: None,
            note_seconds: 0.0,
            seconds_per_beat: 0.5,
            has_curve: false,
            expr_origin: 0,
            expr_due: false,
            looped: false,
            beat: 0.0,
            length: 0.0,
        }
    }
}

impl Voice {
    /// Per-sample choke gain, 0 = ended.
    #[allow(
        clippy::cast_precision_loss,
        reason = "choke lengths are at most 1024 samples"
    )]
    fn advance_choke(&mut self) -> f32 {
        if self.choke_delay < 0 {
            return 1.0;
        }
        if self.choke_delay > 0 {
            self.choke_delay -= 1;
            return 1.0;
        }
        if self.choke_remaining <= 0 {
            return 0.0;
        }
        let t = self.choke_remaining as f32 / self.choke_total.max(1) as f32;
        self.choke_remaining -= 1;
        (t * FRAC_PI_2).sin()
    }

    /// Starts an immediate sine choke of `fade` samples unless one is already fading.
    pub(crate) fn choke_now(&mut self, fade: i64) {
        if self.choke_delay != 0 {
            self.choke_delay = 0;
            self.choke_remaining = fade;
            self.choke_total = fade;
        }
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "voice ages stay far below 2^53 samples"
    )]
    fn vibrato_ratio(&self, sr: f64) -> f64 {
        match &self.vibrato {
            Some(v) => {
                let seconds = (self.age - self.expr_origin) as f64 / sr.max(1.0);
                2f64.powf(
                    f64::from(v.semitones_at(seconds, self.note_seconds, self.seconds_per_beat))
                        / 12.0,
                )
            }
            None => 1.0,
        }
    }
}

/// DAHDS envelope value at `age` samples (without release).
#[allow(
    clippy::cast_possible_truncation,
    reason = "legacy float results of double arithmetic"
)]
pub(crate) fn envelope(p: &SamplerParams, sr: f64, age: f64) -> f32 {
    let delay = f64::from(p.env_delay) * sr;
    let attack = f64::from(p.env_attack) * sr;
    let hold = f64::from(p.env_hold) * sr;
    let decay = f64::from(p.env_decay) * sr;
    let sustain = f64::from(p.env_sustain);
    if age < delay {
        0.0
    } else if age < delay + attack {
        ((age - delay) / attack) as f32
    } else if age < delay + attack + hold {
        1.0
    } else if age < delay + attack + hold + decay {
        (1.0 - (1.0 - sustain) * ((age - (delay + attack + hold)) / decay)) as f32
    } else {
        sustain as f32
    }
}

/// Shortest fade of a released looped sample without the envelope (s): a release of 0 would
/// cut it with a click.
pub(crate) const LOOP_RELEASE_MIN_SECONDS: f64 = 0.05;

/// Envelope with the linear release.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "legacy float results of double arithmetic"
)]
fn envelope_gain(p: &SamplerParams, sr: f64, v: &Voice) -> f32 {
    if !p.envelope_enabled {
        // Without the envelope a sample plays to its end (one-shot), but a looped sample has
        // no end: it fades out over the lane's release (at least `LOOP_RELEASE_MIN_SECONDS`)
        // from its note-off, so nothing sounds past the pattern's notes. Legacy's playback
        // path kept it at full level until Stop.
        if !(v.releasing && p.loop_enabled) {
            return 1.0;
        }
        let release = f64::from(p.env_release).max(LOOP_RELEASE_MIN_SECONDS) * sr;
        let c = v.release_counter as f64;
        return if c >= release {
            0.0
        } else {
            (f64::from(v.release_start) * (1.0 - c / release)) as f32
        };
    }
    if v.releasing {
        let release = f64::from(p.env_release) * sr;
        let c = v.release_counter as f64;
        if release > 0.0 {
            if c >= release {
                0.0
            } else {
                (f64::from(v.release_start) * (1.0 - c / release)) as f32
            }
        } else {
            0.0
        }
    } else {
        envelope(p, sr, v.age as f64)
    }
}

/// Sample LFO value.
#[allow(clippy::cast_possible_truncation, reason = "legacy float result")]
pub(crate) fn lfo_modulation(p: &SamplerParams, seconds: f64) -> f32 {
    if !p.lfo_enabled
        || !seconds.is_finite()
        || !p.lfo_speed.is_finite()
        || !p.lfo_amount.is_finite()
        || !p.lfo_delay.is_finite()
        || !p.lfo_attack.is_finite()
        || seconds < f64::from(p.lfo_delay)
    {
        return 0.0;
    }
    let phase = (seconds * f64::from(p.lfo_speed)).max(0.0) % 1.0;
    let wave = match p.lfo_shape {
        LfoShape::Sine => (phase * TAU).sin(),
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
    let attack = if p.lfo_attack > 0.0 {
        ((seconds - f64::from(p.lfo_delay)) / f64::from(p.lfo_attack)).clamp(0.0, 1.0)
    } else {
        1.0
    };
    (wave * attack * f64::from(p.lfo_amount).clamp(-1.0, 1.0)) as f32
}

/// Per-voice one-pole filter. The normalised cutoff is defined at 48 kHz; at other
/// rates it is converted so the corner frequency stays put: `g' = 1 - (1 - g)^(48000 / sr)`.
pub(crate) fn filter_sample(
    p: &SamplerParams,
    modulation: f32,
    input: f32,
    state: &mut f32,
    filter_exp: Option<f32>,
) -> f32 {
    if !p.filter_enabled {
        return input;
    }
    let lfo = if p.lfo_target == LfoTarget::Cutoff {
        (1.0 + modulation).clamp(0.02, 2.0)
    } else {
        1.0
    };
    let mut cutoff = (p.filter_cutoff * lfo).clamp(0.001, 1.0);
    if let Some(e) = filter_exp {
        cutoff = 1.0 - (1.0 - cutoff).powf(e);
    }
    let res_mod = if p.lfo_target == LfoTarget::Resonance {
        modulation * 0.5
    } else {
        0.0
    };
    let resonance = (p.filter_resonance + res_mod).clamp(0.0, 1.0);
    *state += cutoff * ((input - *state * resonance * 0.45) - *state);
    if !state.is_finite() {
        *state = 0.0;
        return 0.0;
    }
    match p.filter_type {
        FilterType::LowPass => *state,
        FilterType::HighPass => input - *state,
    }
}

/// Linear, no wrap at the loop end.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "frame indices are clamped to the buffer first"
)]
pub(crate) fn read_sample(data: &SampleData, trim: &Trim, channel: usize, x: f64) -> f32 {
    let total = i64::try_from(data.frames()).unwrap_or(i64::MAX);
    #[allow(
        clippy::cast_precision_loss,
        reason = "frame counts convert exactly below 2^53"
    )]
    let in_range = x >= trim.start as f64 && x < trim.end as f64;
    if total <= 0 || data.num_channels() == 0 || !in_range {
        return 0.0;
    }
    let ch = data.channel(channel.min(data.num_channels() - 1));
    let floor = x.floor();
    let i0 = (floor as i64).clamp(0, total - 1);
    let i1 = (i0 + 1).min(trim.end - 1).clamp(0, total - 1);
    let frac = (x - floor) as f32;
    let a = ch.get(i0 as usize).copied().unwrap_or(0.0);
    let b = ch.get(i1 as usize).copied().unwrap_or(0.0);
    a + (b - a) * frac
}

/// The source frame `x` folded into the loop, when the loop is on and `x` is past its start.
#[allow(
    clippy::cast_precision_loss,
    reason = "frame counts convert exactly below 2^53"
)]
pub(crate) fn wrap_loop(p: &SamplerParams, trim: &Trim, x: f64) -> f64 {
    if !p.loop_enabled {
        return x;
    }
    let start = trim.loop_start as f64;
    let span = (trim.loop_end - trim.loop_start) as f64;
    if span <= 1.0 || x < start {
        return x;
    }
    let mut w = (x - start) % span;
    if w < 0.0 {
        w += span;
    }
    start + w
}

/// Fresh-trigger values of a note on a lane (also the legato target values).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Tone {
    pub(crate) ratio: f64,
    pub(crate) synth_freq: f64,
    pub(crate) pan: f32,
    pub(crate) volume: f32,
}

/// Maximum sample voice gain (+2 dB).
pub const MAX_SAMPLE_GAIN: f32 = 1.258_925_4;

/// Trigger values of `midi` at note velocity `velocity` (1..=127) and note pan on `lane`.
pub(crate) fn tone(
    lane: &LaneSnapshot,
    sr: f64,
    midi: i32,
    velocity: f32,
    note_pan: f32,
) -> Option<Tone> {
    if !lane.sounds(midi) {
        return None;
    }
    let vel = lane.velocity * (velocity / 127.0);
    let shift = f64::from(lane.key_shift(midi));
    match &lane.source {
        LaneSource::Sample(s) => {
            let p = &s.params;
            let semis = f64::from(midi) + f64::from(lane.pitch) - f64::from(lane.root_note)
                + f64::from(p.pitch_shift)
                + f64::from(p.fine_tune) / 100.0
                + shift;
            let ratio = s.data.sample_rate() / sr * 2f64.powf(semis / 12.0);
            Some(Tone {
                ratio,
                synth_freq: 440.0,
                pan: (lane.pan + p.pan + note_pan).clamp(-1.0, 1.0),
                volume: ((vel / 127.0) * p.gain * lane.volume).clamp(0.0, MAX_SAMPLE_GAIN),
            })
        }
        LaneSource::Synth => Some(Tone {
            ratio: 2f64.powf(f64::from(lane.pitch) / 12.0),
            synth_freq: 440.0
                * 2f64.powf((f64::from(midi) + f64::from(lane.pitch) - 69.0 + shift) / 12.0),
            pan: (lane.pan + note_pan).clamp(-1.0, 1.0),
            volume: ((vel / 127.0) * lane.volume).clamp(0.0, 1.0),
        }),
        LaneSource::Silent | LaneSource::Plugin { .. } => None,
    }
}

/// A note starting (or being chased) on a lane voice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct NoteStart {
    pub(crate) owner: u64,
    pub(crate) note_id: u32,
    pub(crate) repeat: u8,
    pub(crate) midi: i32,
    pub(crate) velocity: f32,
    pub(crate) pan: f32,
    /// Samples already played (chase); 0 for a fresh onset.
    pub(crate) elapsed: i64,
    /// Gate in samples from now (`-1` = outgoing legato, no release).
    pub(crate) release_in: i64,
    /// Samples to the clip end (`-1` = none).
    pub(crate) clip_end_in: i64,
    pub(crate) vibrato: Option<Vibrato>,
    pub(crate) note_seconds: f64,
    pub(crate) seconds_per_beat: f64,
    pub(crate) has_curve: bool,
    /// Gain of the clip starting the note, applied after the voice gain clamp.
    pub(crate) gain: f32,
    /// Onset of the note in pattern beats.
    pub(crate) beat: f64,
    /// Length of the note in beats.
    pub(crate) length: f64,
    /// Samples from now until a fresh voice sounds (a live note inside the block); 0 at once.
    /// A reused mono voice ignores it.
    pub(crate) start_delay: i64,
}

/// Identity of the lane a bank serves; voices are cut when it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BankKey {
    pub(crate) pattern: u8,
    pub(crate) lane: u32,
    pub(crate) kind: u8,
    pub(crate) sample: usize,
}

/// Per-sample context of a lane render.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LaneCtx<'a> {
    pub(crate) consts: &'a RateConsts,
    pub(crate) tempo: &'a TempoMap,
    pub(crate) lane: &'a LaneSnapshot,
    pub(crate) fade_in: i64,
    pub(crate) fade_out: i64,
    /// Clocks of the instances playing this call, for connection glides.
    pub(crate) clocks: &'a [(u64, InstanceClock)],
    /// Time of frame `frame_offset` (time of frame `f` is `time0 + f - frame_offset`).
    pub(crate) time0: i64,
    pub(crate) frame_offset: usize,
}

impl LaneCtx<'_> {
    pub(crate) fn fades(lane: &LaneSnapshot, consts: &RateConsts) -> (i64, i64) {
        match &lane.source {
            LaneSource::Sample(s) => {
                let fi = round_half_even(consts.sr * f64::from(s.params.fade_in_seconds.max(0.0)));
                let fo = round_half_even(consts.sr * f64::from(s.params.fade_out_seconds.max(0.0)));
                (fi.max(consts.min_fade), fo.max(consts.min_fade))
            }
            _ => (consts.min_fade, consts.min_fade),
        }
    }
}

/// Gain of a sample-edge fade at `t` (0 at the sample's edge, 1 where the fade ends; the
/// end fade passes its distance from the end, so its curve is the start curve mirrored in
/// time). Linear is `t` exactly, as before the shapes existed. Real-time safe.
fn sample_fade(t: f32, shape: crate::fade::FadeShape) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t >= 1.0 {
        1.0
    } else {
        crate::fade::fade_in(t, shape, crate::fade::NEUTRAL_TENSION)
    }
}

/// The fixed voices of one lane.
#[derive(Debug, Clone)]
pub(crate) struct Bank {
    pub(crate) key: Option<BankKey>,
    pub(crate) voices: Box<[Voice]>,
}

impl Default for Bank {
    fn default() -> Self {
        Self {
            key: None,
            voices: vec![Voice::default(); VOICES_PER_LANE].into_boxed_slice(),
        }
    }
}

/// Starts the release of a voice from the level it has now.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "legacy float arithmetic on voice ages"
)]
pub(crate) fn begin_release(v: &mut Voice, lane: &LaneSnapshot, sr: f64) {
    v.releasing = true;
    v.release_in = -1;
    v.release_counter = 0;
    v.release_start = match &lane.source {
        LaneSource::Sample(s) if s.params.envelope_enabled => envelope(&s.params, sr, v.age as f64),
        LaneSource::Sample(_) => 1.0,
        _ => {
            let t = (v.age as f64 / sr.max(1.0)) as f32;
            0.7 + 0.3 * (-6.0 * t / 0.5).exp()
        }
    };
}

impl Bank {
    pub(crate) fn is_idle(&self) -> bool {
        !self.voices.iter().any(|v| v.active)
    }

    pub(crate) fn active_count(&self) -> usize {
        self.voices.iter().filter(|v| v.active).count()
    }

    /// Cuts every voice.
    pub(crate) fn kill_all(&mut self) {
        for v in self.voices.iter_mut() {
            v.active = false;
        }
    }

    /// Choke group: every sounding voice fades out over `fade` samples from here on (one that
    /// fades already goes on with its own fade).
    pub(crate) fn choke_all(&mut self, fade: i64) {
        for v in self.voices.iter_mut().filter(|v| v.active) {
            v.choke_now(fade);
        }
    }

    /// Mono pre-onset choke: every sounding voice fades out over `fade` samples, ending exactly at
    /// the next onset.
    pub(crate) fn pre_onset_choke(&mut self, fade: i64) {
        for v in self
            .voices
            .iter_mut()
            .filter(|v| v.active && v.choke_delay < 0)
        {
            v.choke_delay = 0;
            v.choke_remaining = fade;
            v.choke_total = fade;
        }
    }

    /// Triggers a voice.
    #[allow(
        clippy::too_many_lines,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "matches HyperION 1.x behaviour; counts are small and clamped"
    )]
    pub(crate) fn trigger(
        &mut self,
        lane: &LaneSnapshot,
        k: &RateConsts,
        st: &NoteStart,
        stats: &mut PlayerStats,
    ) {
        let Some(mut tone) = tone(lane, k.sr, st.midi, st.velocity, st.pan) else {
            return;
        };
        tone.volume *= st.gain;
        let sample: Option<&SampleLane> = match &lane.source {
            LaneSource::Sample(s) => Some(s),
            _ => None,
        };
        let limit = sample.map_or(VOICES_PER_LANE, |s| {
            (s.params.max_voices.clamp(1, 32) as usize).min(VOICES_PER_LANE)
        });
        let mut chosen: Option<usize> = None;
        let mut reusing = false;
        let mut replacing = false;
        if let Some(s) = sample
            && s.params.mono
        {
            if s.params.portamento {
                chosen = self.voices[..limit].iter().position(|v| v.active);
                reusing = chosen.is_some();
            } else {
                for (i, v) in self.voices.iter_mut().enumerate() {
                    if !v.active {
                        continue;
                    }
                    if v.choke_delay == 0 && v.choke_remaining <= 0 {
                        // Its pre-onset choke ended exactly here.
                        v.active = false;
                        continue;
                    }
                    if chosen.is_none() {
                        chosen = Some(i);
                        replacing = true;
                    }
                    v.active = false;
                }
            }
        }
        if chosen.is_none() {
            chosen = self.voices[..limit].iter().position(|v| !v.active);
        }
        if chosen.is_none() {
            let mut max_age = -1i64;
            for (i, v) in self.voices[..limit].iter().enumerate() {
                if v.active && v.age > max_age {
                    max_age = v.age;
                    chosen = Some(i);
                }
            }
            if chosen.is_some() {
                stats.voices_stolen += 1;
            }
        }
        let Some(index) = chosen else {
            return;
        };
        let v = &mut self.voices[index];
        if !reusing {
            if replacing || v.active {
                v.transition.retrigger(k.retrigger);
            } else {
                v.transition.reset();
            }
        }
        v.choke_delay = -1;
        v.choke_remaining = 0;
        v.choke_total = 0;
        v.note_midi = st.midi;
        v.note_id = st.note_id;
        v.repeat = st.repeat;
        v.beat = st.beat;
        v.length = st.length;
        v.owner = Some(st.owner);
        v.clip_end_in = st.clip_end_in;
        v.expr_origin = 0;
        v.releasing = false;
        if !reusing {
            v.age = st.elapsed;
            v.release_counter = 0;
            v.looped = false;
            v.filter = [0.0; 2];
        }
        v.layer = false;
        v.start_delay = if reusing { 0 } else { st.start_delay.max(0) };
        v.release_in = st.release_in;
        v.safety = if reusing { 0 } else { k.safety };
        v.active = true;
        v.vibrato = st.vibrato;
        v.note_seconds = st.note_seconds;
        v.seconds_per_beat = st.seconds_per_beat;
        v.has_curve = st.has_curve;
        v.expr_due = true;
        v.pan = tone.pan;
        v.target_volume = tone.volume;
        match sample {
            Some(s) => {
                if reusing {
                    v.target_ratio = tone.ratio;
                    v.glide_remaining =
                        round_half_even(f64::from(s.params.portamento_seconds) * k.sr).max(1);
                    v.ratio_step = (tone.ratio - v.effective_ratio) / v.glide_remaining as f64;
                } else {
                    v.effective_ratio = tone.ratio;
                    v.target_ratio = tone.ratio;
                    v.ratio_step = 0.0;
                    v.glide_remaining = 0;
                    v.pos = s.trim.start as f64 + st.elapsed as f64 * v.effective_ratio;
                }
                v.base_ratio = tone.ratio;
            }
            None => {
                v.synth_freq = tone.synth_freq;
                v.base_synth_freq = tone.synth_freq;
                v.target_synth_freq = tone.synth_freq;
                v.synth_freq_step = 0.0;
                v.effective_ratio = tone.ratio;
                v.base_ratio = tone.ratio;
                v.target_ratio = tone.ratio;
                v.ratio_step = 0.0;
                v.glide_remaining = 0;
                v.pos = st.elapsed as f64 * tone.ratio;
                let phase = tone.synth_freq * st.elapsed as f64 / k.sr;
                v.synth_phase = phase - phase.floor();
            }
        }

        // Layers (sample lanes, not for a reused mono voice).
        let Some(s) = sample else {
            return;
        };
        if reusing {
            return;
        }
        let seed = *v;
        let p = &s.params;
        let mut spawn = |delay: i64, gain: f32, mul: f64, pan_offset: f32| {
            if let Some(layer) = self.voices[..limit].iter_mut().find(|v| !v.active) {
                *layer = seed;
                layer.transition.reset();
                layer.start_delay = (seed.start_delay + delay).max(0);
                if layer.release_in >= 0 {
                    layer.release_in += delay;
                }
                layer.target_volume *= gain.clamp(0.0, 1.0);
                layer.pan = (seed.pan + pan_offset).clamp(-1.0, 1.0);
                layer.effective_ratio *= mul;
                layer.base_ratio *= mul;
                layer.target_ratio = layer.effective_ratio;
                layer.ratio_step = 0.0;
                layer.glide_remaining = 0;
                layer.layer = true;
            }
        };
        if p.fat_mode {
            let detune = 2f64.powf(f64::from(p.fat_detune_cents) / 1200.0);
            spawn(0, 0.62, detune, 0.20);
            spawn(0, 0.62, 1.0 / detune, -0.20);
        }
        for echo in 1..=p.echo_count.clamp(0, 8) {
            let gain = p.echo_feedback.clamp(0.0, 0.95).powf(echo as f32);
            let delay = round_half_even(f64::from(p.echo_time_seconds) * k.sr * f64::from(echo));
            let pan = if p.echo_ping_pong {
                if echo % 2 == 0 { -0.55 } else { 0.55 }
            } else {
                0.0
            };
            spawn(delay, gain, 1.0, pan);
        }
        if p.arp_enabled {
            let mut sequence = 1i32;
            for _ in 0..p.arp_repeats.clamp(1, 8) {
                for octave in 1..=p.arp_range.clamp(1, 4) {
                    let delay =
                        round_half_even(f64::from(p.arp_time_seconds) * k.sr * f64::from(sequence));
                    spawn(delay, 1.0, 2f64.powi(octave), 0.0);
                    sequence += 1;
                }
            }
        }
    }

    /// An edit of the lane's notes while the voices sound: `find` gives the length and the
    /// outgoing-legato flag of the note a voice plays in the new set, `None` when the note is
    /// gone or moved. A gone note is released (a layer that has not started is dropped); a
    /// new length moves the open gate by the change.
    pub(crate) fn edit_notes(
        &mut self,
        lane: &LaneSnapshot,
        sr: f64,
        mut find: impl FnMut(&Voice) -> Option<(f64, bool)>,
    ) {
        for v in self.voices.iter_mut() {
            if !v.active || v.releasing || v.owner.is_none() {
                continue;
            }
            match find(v) {
                None if v.start_delay > 0 => v.active = false,
                None => begin_release(v, lane, sr),
                Some((length, legato_out)) => {
                    if legato_out || v.release_in < 0 || length.to_bits() == v.length.to_bits() {
                        continue;
                    }
                    #[allow(
                        clippy::cast_possible_truncation,
                        reason = "gate changes stay far below 2^63 samples"
                    )]
                    let delta = ((length - v.length) * v.seconds_per_beat * sr).round() as i64;
                    v.length = length;
                    v.release_in = v.release_in.saturating_add(delta);
                    if v.release_in <= 0 {
                        begin_release(v, lane, sr);
                    }
                }
            }
        }
    }

    /// `true` while a voice of `owner` plays sub-note (`note_id`, `repeat`) with its gate open.
    pub(crate) fn holds(&self, owner: u64, note_id: u32, repeat: u8) -> bool {
        self.voices.iter().any(|v| {
            v.active
                && !v.releasing
                && v.owner == Some(owner)
                && v.note_id == note_id
                && v.repeat == repeat
        })
    }

    /// Legato transfer: the sounding voice of `from` continues as the target note
    /// without a retrigger. Returns `false` when no voice qualifies.
    pub(crate) fn transfer(
        &mut self,
        lane: &LaneSnapshot,
        k: &RateConsts,
        from: u32,
        st: &NoteStart,
    ) -> bool {
        let Some(mut tone) = tone(lane, k.sr, st.midi, st.velocity, st.pan) else {
            return false;
        };
        tone.volume *= st.gain;
        let owner = Some(st.owner);
        let Some(index) = self.voices.iter().position(|v| {
            v.active && !v.releasing && !v.layer && v.owner == owner && v.note_id == from
        }) else {
            return false;
        };
        // Layers of the source would hold forever (their gate is open): release them.
        for v in self.voices.iter_mut() {
            if v.active && v.layer && !v.releasing && v.owner == owner && v.note_id == from {
                begin_release(v, lane, k.sr);
            }
        }
        let synth = matches!(lane.source, LaneSource::Synth);
        let v = &mut self.voices[index];
        v.note_id = st.note_id;
        v.note_midi = st.midi;
        v.repeat = st.repeat;
        v.beat = st.beat;
        v.length = st.length;
        v.releasing = false;
        v.release_in = st.release_in;
        v.release_counter = 0;
        v.clip_end_in = st.clip_end_in;
        v.effective_ratio = tone.ratio;
        v.base_ratio = tone.ratio;
        v.target_ratio = tone.ratio;
        if synth {
            v.synth_freq = tone.synth_freq;
            v.base_synth_freq = tone.synth_freq;
            v.target_synth_freq = tone.synth_freq;
        }
        v.ratio_step = 0.0;
        v.synth_freq_step = 0.0;
        v.glide_remaining = 0;
        v.pan = tone.pan;
        v.target_volume = tone.volume;
        v.expr_origin = v.age;
        v.expr_due = true;
        v.vibrato = st.vibrato;
        v.note_seconds = st.note_seconds;
        v.seconds_per_beat = st.seconds_per_beat;
        v.has_curve = st.has_curve;
        true
    }

    /// Native slide: voices of `source` glide to `target_midi` over `total` samples,
    /// `elapsed` of which already passed (chase).
    #[allow(
        clippy::cast_precision_loss,
        reason = "glide lengths are small sample counts"
    )]
    pub(crate) fn slide(
        &mut self,
        lane: &LaneSnapshot,
        owner: u64,
        source: u32,
        target_midi: i32,
        total: i64,
        elapsed: i64,
    ) {
        let glide = total.max(1);
        for v in self.voices.iter_mut().filter(|v| {
            v.active && v.owner == Some(owner) && v.note_id == source && v.age >= elapsed
        }) {
            let shift = lane.key_shift(target_midi) - lane.key_shift(v.note_midi);
            let ratio = 2f64.powf((f64::from(target_midi - v.note_midi) + f64::from(shift)) / 12.0);
            v.target_ratio = v.effective_ratio * ratio;
            v.ratio_step = (v.target_ratio - v.effective_ratio) / glide as f64;
            v.target_synth_freq = v.synth_freq * ratio;
            v.synth_freq_step = (v.target_synth_freq - v.synth_freq) / glide as f64;
            v.glide_remaining = glide;
            v.base_ratio = v.target_ratio;
            v.base_synth_freq = v.target_synth_freq;
            v.note_midi = target_midi;
            if elapsed > 0 {
                if elapsed >= glide {
                    v.effective_ratio = v.target_ratio;
                    v.synth_freq = v.target_synth_freq;
                    v.glide_remaining = 0;
                } else {
                    v.effective_ratio += v.ratio_step * elapsed as f64;
                    v.synth_freq += v.synth_freq_step * elapsed as f64;
                    v.glide_remaining = glide - elapsed;
                }
            }
        }
    }

    /// Renders all voices for `frames` into `left` / `right` (adding).
    pub(crate) fn render(
        &mut self,
        ctx: &LaneCtx<'_>,
        frames: Range<usize>,
        left: &mut [f32],
        right: &mut [f32],
        stats: &mut PlayerStats,
    ) -> bool {
        let mut any = false;
        for v in self.voices.iter_mut().filter(|v| v.active) {
            any = true;
            render_voice(v, ctx, frames.clone(), left, right, stats);
        }
        any
    }
}

fn advance_gate(v: &mut Voice, lane: &LaneSnapshot, sr: f64) {
    if !v.releasing && v.clip_end_in >= 0 {
        if v.clip_end_in == 0 {
            begin_release(v, lane, sr);
            return;
        }
        v.clip_end_in -= 1;
    }
    if v.releasing || v.release_in < 0 {
        return;
    }
    if v.release_in == 0 {
        begin_release(v, lane, sr);
    } else {
        v.release_in -= 1;
    }
}

/// Expression pitch refresh.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    reason = "voice ages and frame offsets stay far below 2^53"
)]
fn refresh_expression(v: &mut Voice, ctx: &LaneCtx<'_>, frame: usize) {
    let Some(note) = ctx.lane.note(v.note_id) else {
        if v.glide_remaining <= 0 {
            v.effective_ratio = v.base_ratio;
            v.synth_freq = v.base_synth_freq;
        }
        return;
    };
    let expr = match &note.curve {
        Some(curve) => {
            let len = ctx.tempo.beats_to_samples(note.length).max(1) as f64;
            let x = ((v.age - v.expr_origin) as f64 / len).clamp(0.0, 1.0);
            curve.value_at(x)
        }
        None => 0.0,
    };
    let mut glide = 0.0f64;
    if !note.glides.is_empty()
        && let Some(owner) = v.owner
        && let Some((_, clock)) = ctx.clocks.iter().find(|(o, _)| *o == owner)
    {
        let t = ctx.time0 + (frame as i64 - ctx.frame_offset as i64);
        let beat = clock.local_beat(ctx.tempo, t);
        for g in note.glides.iter() {
            if beat >= g.start && beat < g.end {
                let span = g.end - g.start;
                let tg = if span > 0.0 {
                    ((beat - g.start) / span).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                #[allow(clippy::cast_possible_truncation, reason = "legacy float shape input")]
                let val = transition_shape(&g.shape, tg as f32);
                glide = f64::from(val) * f64::from(g.semitones) * f64::from(g.amount) / 12.0;
                break;
            }
        }
    }
    // A pitch link's glide into this note: from the source pitch to its own over its beats.
    if let Some(g) = note.glide_in {
        let span = ctx.tempo.beats_to_samples(g.beats).max(1) as f64;
        let t = ((v.age - v.expr_origin) as f64 / span).clamp(0.0, 1.0);
        #[allow(clippy::cast_possible_truncation, reason = "legacy float shape input")]
        let progress = transition_shape(&g.shape, t as f32);
        glide += f64::from(g.semitones) * f64::from(1.0 - progress) / 12.0;
    }
    let octaves = f64::from(curve_semitones(expr)) / 12.0;
    let m = 2f64.powf(octaves + glide);
    if v.glide_remaining <= 0 {
        v.effective_ratio = v.base_ratio * m;
        v.synth_freq = v.base_synth_freq * m;
    }
}

/// Per-sample voice loop.
#[allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "matches HyperION 1.x behaviour; float casts keep the 1.x number types"
)]
fn render_voice(
    v: &mut Voice,
    ctx: &LaneCtx<'_>,
    frames: Range<usize>,
    left: &mut [f32],
    right: &mut [f32],
    stats: &mut PlayerStats,
) {
    let sr = ctx.consts.sr;
    let lane = ctx.lane;
    let sample = match &lane.source {
        LaneSource::Sample(s) => Some(&**s),
        LaneSource::Synth => None,
        LaneSource::Silent | LaneSource::Plugin { .. } => {
            v.active = false;
            return;
        }
    };
    let expr_lane = lane.has_glides;
    for f in frames {
        advance_gate(v, lane, sr);
        let choke = v.advance_choke();
        if choke <= 0.0 {
            v.active = false;
            break;
        }
        if v.start_delay > 0 {
            v.start_delay -= 1;
            continue;
        }
        if (v.has_curve || expr_lane) && (v.expr_due || v.age % 32 == 0) {
            refresh_expression(v, ctx, f);
        }
        v.expr_due = false;
        let vib = v.vibrato_ratio(sr);
        let (mut s, mut r, pitch_mul);
        match sample {
            Some(sl) => {
                let p = &sl.params;
                let trim = &sl.trim;
                let previous = v.pos;
                v.pos = wrap_loop(p, trim, v.pos);
                if (v.pos - previous).abs() > 0.5 {
                    v.transition.retrigger(ctx.consts.retrigger);
                    v.looped = true;
                }
                if !(v.pos >= trim.start as f64 && v.pos < trim.end as f64) {
                    v.active = false;
                    break;
                }
                s = read_sample(&sl.data, trim, 0, v.pos);
                r = if sl.data.num_channels() > 1 {
                    read_sample(&sl.data, trim, 1, v.pos)
                } else {
                    s
                };
                let env = envelope_gain(p, sr, v);
                if env <= 0.0 && v.releasing {
                    v.active = false;
                    break;
                }
                let m = lfo_modulation(p, v.age as f64 / sr);
                let vol_lfo = if p.lfo_target == LfoTarget::Volume {
                    (1.0 + m).clamp(0.0, 1.5)
                } else {
                    1.0
                };
                let (pan_l, pan_r) = if p.lfo_target == LfoTarget::Pan {
                    ((1.0 - m).clamp(0.0, 1.5), (1.0 + m).clamp(0.0, 1.5))
                } else {
                    (1.0, 1.0)
                };
                s *= pan_l * env * vol_lfo;
                r *= pan_r * env * vol_lfo;
                pitch_mul = if p.lfo_target == LfoTarget::Pitch {
                    f64::from(m).exp2()
                } else {
                    1.0
                };
                let ratio_abs = (v.effective_ratio * pitch_mul).abs().max(1.0e-9);
                let safety = if v.safety > 0 {
                    ((v.age as f64 + 1.0) as f32 / v.safety as f32).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let start_fade = if v.looped {
                    1.0
                } else {
                    sample_fade(
                        ((v.pos - trim.start as f64) / ratio_abs) as f32 / ctx.fade_in as f32,
                        p.fade_in_shape,
                    )
                };
                let end_fade = if p.loop_enabled {
                    1.0
                } else {
                    sample_fade(
                        ((trim.end as f64 - v.pos) / ratio_abs) as f32 / ctx.fade_out as f32,
                        p.fade_out_shape,
                    )
                };
                let gain = safety * start_fade * end_fade;
                s *= gain;
                r *= gain;
                s = filter_sample(p, m, s, &mut v.filter[0], ctx.consts.filter_exp);
                r = filter_sample(p, m, r, &mut v.filter[1], ctx.consts.filter_exp);
            }
            None => {
                if !v.releasing && v.age as f64 >= sr * 8.0 {
                    v.releasing = true;
                    v.release_in = -1;
                    v.release_counter = 0;
                    v.release_start = 0.7;
                }
                let env = if v.releasing {
                    let progress = ((v.release_counter as f64 / sr) / 0.150) as f32;
                    if progress >= 1.0 {
                        v.active = false;
                        break;
                    }
                    v.release_start * (1.0 - progress)
                } else {
                    let t = ((v.age as f64 / sr) / 0.5) as f32;
                    0.7 + 0.3 * (-6.0 * t).exp()
                };
                s = ((v.synth_phase * TAU).sin() * f64::from(env) * 0.25) as f32;
                r = s;
                let phase = v.synth_phase + v.synth_freq * vib / sr;
                v.synth_phase = phase - phase.floor();
                pitch_mul = 1.0;
            }
        }
        let lg = if v.pan <= 0.0 { 1.0 } else { 1.0 - v.pan };
        let rg = if v.pan >= 0.0 { 1.0 } else { 1.0 + v.pan };
        let mut out_l = s * v.target_volume * lg * choke;
        let mut out_r = r * v.target_volume * rg * choke;
        if !out_l.is_finite() || !out_r.is_finite() {
            v.active = false;
            v.filter = [0.0; 2];
            v.transition.reset();
            stats.voice_repairs += 1;
            break;
        }
        v.transition.process(&mut out_l, &mut out_r);
        if let Some(x) = left.get_mut(f) {
            *x += out_l;
        }
        if let Some(x) = right.get_mut(f) {
            *x += out_r;
        }
        v.pos += v.effective_ratio * pitch_mul * vib;
        if v.glide_remaining > 0 {
            v.effective_ratio += v.ratio_step;
            v.synth_freq += v.synth_freq_step;
            v.glide_remaining -= 1;
            if v.glide_remaining == 0 {
                v.effective_ratio = v.target_ratio;
                v.synth_freq = v.target_synth_freq;
            }
        }
        v.age += 1;
        if v.releasing {
            v.release_counter += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact DSP values")]

    use super::*;

    #[test]
    fn d7_retrigger_transition() {
        let mut t = RetriggerTransition::default();
        let (mut l, mut r) = (0.5f32, 0.5f32);
        t.process(&mut l, &mut r);
        t.retrigger(retrigger_samples(48_000.0));
        for k in 0..80 {
            let (mut l, mut r) = (0.0f32, 0.0f32);
            t.process(&mut l, &mut r);
            #[allow(clippy::cast_precision_loss, reason = "small k")]
            let expected = if k < 72 {
                0.5 * (72 - k) as f32 / 72.0
            } else {
                0.0
            };
            assert!((l - expected).abs() < 1e-6, "k {k}: {l} vs {expected}");
            assert!((r - expected).abs() < 1e-6);
            // The corrected output feeds the next sample's reference.
        }
    }

    /// As in 1.x: at every common rate a retrigger glides
    /// from the last output to the new input without a jump, lands exactly on the input,
    /// survives dense retriggers and is silent after a reset.
    #[test]
    fn a_retrigger_glides_without_a_jump_at_every_rate() {
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            let mut t = RetriggerTransition::default();
            let (mut l, mut r) = (0.8f32, -0.6f32);
            t.process(&mut l, &mut r);
            assert_eq!(
                (l, r),
                (0.8, -0.6),
                "{sr}: a fresh transition changes nothing"
            );

            t.retrigger(retrigger_samples(sr));
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "10 ms at an audio rate"
            )]
            let frames = (sr * 0.01) as usize;
            let (mut last_l, mut last_r) = (0.8f32, -0.6f32);
            for k in 0..frames {
                let (mut l, mut r) = (-0.8f32, 0.6f32);
                t.process(&mut l, &mut r);
                if k == 0 {
                    assert!(
                        (l - 0.8).abs() < 1e-6,
                        "{sr}: starts at the old output, {l}"
                    );
                    assert!((r + 0.6).abs() < 1e-6, "{sr}: {r}");
                }
                assert!((l - last_l).abs() < 0.026, "{sr} k {k}: {last_l} -> {l}");
                assert!((r - last_r).abs() < 0.026, "{sr} k {k}: {last_r} -> {r}");
                (last_l, last_r) = (l, r);
            }
            assert_eq!((last_l, last_r), (-0.8, 0.6), "{sr}: lands on the input");

            let mut t = RetriggerTransition::default();
            for s in 0..4096u16 {
                if s % 8 == 0 {
                    t.retrigger(retrigger_samples(sr));
                }
                let x = 0.5 * (f32::from(s) * 0.02).sin();
                let (mut l, mut r) = (x, -x);
                t.process(&mut l, &mut r);
                assert!(l.is_finite() && l.abs() < 1.1, "{sr} s {s}: {l}");
                assert!(r.is_finite() && r.abs() < 1.1, "{sr} s {s}: {r}");
            }
            t.reset();
            let (mut l, mut r) = (0.0f32, 0.0f32);
            t.process(&mut l, &mut r);
            assert_eq!((l, r), (0.0, 0.0), "{sr}: silent after a reset");
        }
    }

    #[test]
    fn d9_envelope() {
        let p = SamplerParams {
            envelope_enabled: true,
            ..SamplerParams::default()
        };
        let sr = 48_000.0;
        assert_eq!(envelope(&p, sr, 0.0), 0.0);
        assert!((envelope(&p, sr, 1200.0) - 0.5).abs() < 1e-6);
        assert_eq!(envelope(&p, sr, 2400.0), 1.0);
        assert!((envelope(&p, sr, 12_000.0) - 0.9).abs() < 1e-6);
        assert!((envelope(&p, sr, 16_800.0) - 0.8).abs() < 1e-6);
        let mut v = Voice {
            releasing: true,
            release_start: 0.8,
            release_counter: 7200,
            ..Voice::default()
        };
        assert!((envelope_gain(&p, sr, &v) - 0.4).abs() < 1e-6);
        // 0.3f32 widened to f64 is slightly above 0.3: the release spans 14 400.0006 samples.
        v.release_counter = 14_400;
        assert!(envelope_gain(&p, sr, &v) < 1e-6);
        v.release_counter = 14_401;
        assert_eq!(envelope_gain(&p, sr, &v), 0.0);
    }

    #[test]
    fn d11_lfo() {
        let p = SamplerParams {
            lfo_enabled: true,
            lfo_amount: 1.0,
            lfo_speed: 1.0,
            ..SamplerParams::default()
        };
        let m = lfo_modulation(&p, 0.25);
        assert!(((1.0 + m).clamp(0.0, 1.5) - 1.5).abs() < 1e-6);
        let m = lfo_modulation(&p, 0.75);
        assert!((1.0 + m).clamp(0.0, 1.5).abs() < 1e-6);
        assert!((f64::from(0.5f32).exp2() - std::f64::consts::SQRT_2).abs() < 1e-9);
    }

    #[test]
    fn d12_filter_step_response() {
        let p = SamplerParams {
            filter_enabled: true,
            filter_cutoff: 0.5,
            ..SamplerParams::default()
        };
        let mut state = 0.0;
        for n in 0..10 {
            let y = filter_sample(&p, 0.0, 1.0, &mut state, None);
            let expected = 1.0 - 0.5f32.powi(n + 1);
            assert!((y - expected).abs() < 1e-6);
        }
        let hp = SamplerParams {
            filter_type: FilterType::HighPass,
            ..p
        };
        let mut state = 0.0;
        let y = filter_sample(&hp, 0.0, 1.0, &mut state, None);
        assert!((y - 0.5).abs() < 1e-6);
    }

    #[test]
    fn filter_rate_correction_keeps_the_corner() {
        // One-pole pole radius 1 - g; at 96 kHz the per-sample radius is the square root.
        let k96 = RateConsts::new(96_000.0);
        let k48 = RateConsts::new(48_000.0);
        assert!(k48.filter_exp.is_none());
        let p = SamplerParams {
            filter_enabled: true,
            filter_cutoff: 0.19,
            ..SamplerParams::default()
        };
        let mut s48 = 0.0;
        let mut s96 = 0.0;
        let mut y48 = 0.0;
        let mut y96 = 0.0;
        for _ in 0..20 {
            y48 = filter_sample(&p, 0.0, 1.0, &mut s48, k48.filter_exp);
        }
        for _ in 0..40 {
            y96 = filter_sample(&p, 0.0, 1.0, &mut s96, k96.filter_exp);
        }
        assert!((y48 - y96).abs() < 1e-5, "{y48} vs {y96}");
    }

    #[test]
    fn d13_d14_trim_read_and_loop_wrap() {
        let frames: Vec<f32> = (0..1000).map(|i| i as f32).collect();
        let data = SampleData::new(vec![frames], 48_000.0);
        let p = SamplerParams {
            start_offset: 0.1,
            end_trim: 0.5,
            ..SamplerParams::default()
        };
        let t = Trim::new(1000, &p);
        assert_eq!(read_sample(&data, &t, 0, 499.5), 499.0);
        assert_eq!(read_sample(&data, &t, 0, 500.0), 0.0);
        assert_eq!(read_sample(&data, &t, 0, 99.0), 0.0);
        let p = SamplerParams {
            loop_enabled: true,
            loop_start: 0.2,
            loop_end: 0.4,
            ..SamplerParams::default()
        };
        let t = Trim::new(1000, &p);
        assert!((wrap_loop(&p, &t, 405.25) - 205.25).abs() < 1e-12);
        assert!((wrap_loop(&p, &t, 150.0) - 150.0).abs() < 1e-12);
    }

    #[test]
    fn choke_shape() {
        let mut v = Voice {
            active: true,
            ..Voice::default()
        };
        v.choke_now(384);
        assert_eq!(v.advance_choke(), 1.0);
        let g = v.advance_choke();
        assert!((g - (383.0f32 / 384.0 * FRAC_PI_2).sin()).abs() < 1e-7);
        for _ in 0..382 {
            assert!(v.advance_choke() > 0.0);
        }
        assert_eq!(v.advance_choke(), 0.0);
    }

    #[test]
    fn a_sample_fade_follows_its_shape_and_linear_is_the_old_ramp() {
        use crate::fade::FadeShape;
        for t in [0.0f32, 0.1, 0.25, 0.5, 0.9] {
            assert_eq!(sample_fade(t, FadeShape::Linear), t);
        }
        assert_eq!(sample_fade(1.5, FadeShape::SCurve), 1.0);
        assert_eq!(sample_fade(-1.0, FadeShape::EqualPower), 0.0);
        // At a quarter: S-curve and exponential start slower, equal power and log faster.
        let at = |shape| sample_fade(0.25, shape);
        assert!(at(FadeShape::SCurve) < 0.25 && at(FadeShape::Exponential) < 0.25);
        assert!(at(FadeShape::EqualPower) > 0.25 && at(FadeShape::Logarithmic) > 0.25);
    }
}
