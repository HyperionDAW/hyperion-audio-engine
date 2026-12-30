//! The one-shot sampler of an instrument track: one sound mapped to every key, pitched from root
//! key 60, with a short
//! attack and release, played by sixteen voices. It stands in the instrument slot when the track
//! has a one-shot file and no instrument plug-in.
//!
//! Behaviour (legacy sampler defaults): the pitch follows the key relative to [`ROOT_KEY`]
//! (plus the note's fine tuning); the velocity is the gain; a note-off releases over
//! [`RELEASE_SECONDS`] unless the sustain pedal (CC 64) of its channel is down, then it releases
//! when the pedal comes up; a voice stops at the end of the sound, which is cut at
//! [`MAX_SECONDS`]; a key struck again releases its sounding voice and starts a new one; with
//! every voice busy the oldest is taken. All notes off and all sound off (CC 123 and 120)
//! release every voice of their channel. A mono sound plays on both sides. The sampler adds to
//! the block it gets, it has no level or pan of its own.
//!
//! Origin: the legacy application has no sampler code of its own here. It instantiates a
//! library sampler with sixteen voices and one sound over all keys (root key 60, attack
//! 0.002 s, release 0.1 s, at most 10 s). This
//! module is written from that sampler's observable behaviour: linear interpolation between
//! source frames, the pitch ratio `2^(semitones / 12) * source rate / output rate`, the
//! velocity as gain. The end of a voice and the mono fold are our own rules: a voice ends as
//! soon as its read position reaches the end of the sound, since from there on nothing of the
//! sound is left to read; a block with one channel gets the two sides at half level each, so a
//! mono sound (played on both sides) keeps its own level there. The envelope is our own (linear
//! attack to full level, linear release from the level at note-off).
//!
//! Real-time safe: a fixed voice array, the sound is shared and read only, no allocation in
//! `process`.

use std::sync::Arc;

use hyperion_core::{
    AudioBuffer, AudioViewMut, EventBody, PrepareInfo, ProcessContext, ProcessStatus, Processor,
    ProcessorError, Tail, event::scale,
};

/// Number of voices (legacy one-shot synth).
pub const VOICES: usize = 16;
/// Key that plays the sound at its own pitch.
pub const ROOT_KEY: u8 = 60;
/// Attack time in seconds (linear).
pub const ATTACK_SECONDS: f64 = 0.002;
/// Release time in seconds (linear from the level at note-off).
pub const RELEASE_SECONDS: f64 = 0.1;
/// Longest part of the file that plays, in seconds.
pub const MAX_SECONDS: f64 = 10.0;

/// Controller value from which the sustain pedal counts as down (MIDI 64).
const PEDAL_DOWN: u32 = scale::up7(64);

/// A decoded one-shot sound: its audio (the first two channels play), the file's sample rate and
/// the frames that play.
#[derive(Debug, Clone)]
pub struct OneShotSound {
    audio: Arc<AudioBuffer>,
    source_rate: f64,
    frames: usize,
}

impl OneShotSound {
    /// The sound of `audio` recorded at `source_rate`, cut at [`MAX_SECONDS`]. `None` when it
    /// has no channels or frames or the rate is not a positive number.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "ten seconds at a finite positive rate is a small positive frame count"
    )]
    pub fn new(audio: Arc<AudioBuffer>, source_rate: f64) -> Option<Self> {
        if !(source_rate.is_finite() && source_rate > 0.0) || audio.num_channels() == 0 {
            return None;
        }
        let limit = (MAX_SECONDS * source_rate).floor() as usize;
        let frames = audio.frames().min(limit);
        (frames > 0).then_some(Self {
            audio,
            source_rate,
            frames,
        })
    }

    /// Frames that play.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Sample rate of the file in Hz.
    #[must_use]
    pub fn source_rate(&self) -> f64 {
        self.source_rate
    }

    /// The sound at the fractional frame `position`, left and right: each side is the straight
    /// line between its two neighbouring frames, and frames past the end count as silence. A
    /// mono sound gives the same value on both sides.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "position is non-negative and below the sound length"
    )]
    fn frame_at(&self, position: f64) -> (f32, f32) {
        let index = position as usize;
        let toward_next = (position - position.floor()) as f32;
        let right_channel = usize::from(self.audio.num_channels() > 1);
        let [left, right] = [0, right_channel].map(|channel| {
            let playable = &self.audio.channel(channel)[..self.frames];
            let (here, next) = match playable.get(index..) {
                Some([here, next, ..]) => (*here, *next),
                Some([here]) => (*here, 0.0),
                _ => (0.0, 0.0),
            };
            here * (1.0 - toward_next) + next * toward_next
        });
        (left, right)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Voice {
    active: bool,
    /// The key is down.
    key_down: bool,
    /// Released while the sustain pedal was down: releases when the pedal comes up.
    sustained: bool,
    /// Releasing.
    releasing: bool,
    channel: u8,
    key: u8,
    /// Read position in source frames.
    position: f64,
    /// Source frames per output frame.
    step: f64,
    /// Velocity gain.
    gain: f32,
    /// Envelope level 0..=1.
    env: f32,
    /// Envelope decrement per frame while releasing.
    release_step: f32,
    /// Start order (for stealing).
    age: u64,
}

/// The sampler (see the module documentation).
#[derive(Debug, Clone)]
pub struct OneShotSampler {
    sound: OneShotSound,
    voices: [Voice; VOICES],
    sustain: [bool; 16],
    sample_rate: f64,
    attack_step: f32,
    started: u64,
}

impl OneShotSampler {
    /// A sampler of `sound`, prepared for 48 kHz (call [`Processor::prepare`] for the real
    /// rate).
    #[must_use]
    pub fn new(sound: OneShotSound) -> Self {
        let mut sampler = Self {
            sound,
            voices: [Voice::default(); VOICES],
            sustain: [false; 16],
            sample_rate: 48_000.0,
            attack_step: 1.0,
            started: 0,
        };
        sampler.set_rate(48_000.0);
        sampler
    }

    /// Number of sounding voices.
    #[must_use]
    pub fn active_voices(&self) -> usize {
        self.voices.iter().filter(|v| v.active).count()
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "envelope steps are small ratios"
    )]
    fn set_rate(&mut self, sample_rate: f64) {
        self.sample_rate = sample_rate;
        self.attack_step = (1.0 / (ATTACK_SECONDS * sample_rate)) as f32;
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "envelope steps are small ratios"
    )]
    fn release(voice: &mut Voice, sample_rate: f64) {
        if voice.releasing {
            return;
        }
        voice.releasing = true;
        voice.key_down = false;
        voice.sustained = false;
        voice.release_step = (f64::from(voice.env) / (RELEASE_SECONDS * sample_rate)) as f32;
    }

    fn note_on(&mut self, channel: u8, key: u8, velocity: f32, tuning_cents: f32) {
        let rate = self.sample_rate;
        for v in &mut self.voices {
            if v.active && v.channel == channel && v.key == key {
                Self::release(v, rate);
            }
        }
        let index = self
            .voices
            .iter()
            .position(|v| !v.active)
            .or_else(|| {
                self.voices
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, v)| v.age)
                    .map(|(i, _)| i)
            })
            .unwrap_or(0);
        self.started += 1;
        let semitones = f64::from(key) - f64::from(ROOT_KEY) + f64::from(tuning_cents) / 100.0;
        let step = 2.0_f64.powf(semitones / 12.0) * self.sound.source_rate / self.sample_rate;
        self.voices[index] = Voice {
            active: true,
            key_down: true,
            sustained: false,
            releasing: false,
            channel,
            key,
            position: 0.0,
            step,
            gain: velocity.clamp(0.0, 1.0),
            env: 0.0,
            release_step: 0.0,
            age: self.started,
        };
    }

    fn note_off(&mut self, channel: u8, key: u8) {
        let pedal = self.sustain[usize::from(channel & 15)];
        let rate = self.sample_rate;
        for v in &mut self.voices {
            if v.active && v.key_down && v.channel == channel && v.key == key {
                if pedal {
                    v.key_down = false;
                    v.sustained = true;
                } else {
                    Self::release(v, rate);
                }
            }
        }
    }

    fn release_channel(&mut self, channel: u8, sustained_only: bool) {
        let rate = self.sample_rate;
        for v in &mut self.voices {
            if v.active && v.channel == channel && (!sustained_only || v.sustained) {
                Self::release(v, rate);
            }
        }
    }

    fn handle(&mut self, body: &EventBody) {
        match *body {
            EventBody::NoteOn {
                channel,
                key,
                velocity,
                tuning,
                ..
            } => {
                if velocity > 0.0 {
                    self.note_on(channel, key, velocity, tuning);
                } else {
                    self.note_off(channel, key);
                }
            }
            EventBody::NoteOff { channel, key, .. } => self.note_off(channel, key),
            EventBody::NoteChoke { channel, key, .. } => {
                for v in &mut self.voices {
                    if v.active && v.channel == channel && v.key == key {
                        v.active = false;
                    }
                }
            }
            EventBody::ControlChange {
                channel,
                controller: 64,
                value,
            } => {
                let down = value >= PEDAL_DOWN;
                self.sustain[usize::from(channel & 15)] = down;
                if !down {
                    self.release_channel(channel, true);
                }
            }
            EventBody::ControlChange {
                channel,
                controller: 120 | 123,
                ..
            } => self.release_channel(channel, false),
            _ => {}
        }
    }

    /// Adds the voices into `main` over `start..end`: both sides into a block with two
    /// channels, their mean into a block with one.
    fn render(&mut self, main: &mut AudioViewMut<'_>, start: usize, end: usize) {
        if start >= end {
            return;
        }
        let Self {
            sound,
            voices,
            attack_step,
            ..
        } = self;
        let sounding = voices.iter_mut().filter(|v| v.active);
        if main.num_channels() > 1 {
            let (left, right) = main.channel_pair_mut(0, 1);
            for voice in sounding {
                for (l, r) in left[start..end].iter_mut().zip(&mut right[start..end]) {
                    let Some(frame) = voice.next_frame(sound, *attack_step) else {
                        break;
                    };
                    *l += frame.left * frame.level;
                    *r += frame.right * frame.level;
                }
            }
        } else {
            let out = main.channel_mut(0);
            for voice in sounding {
                for o in &mut out[start..end] {
                    let Some(frame) = voice.next_frame(sound, *attack_step) else {
                        break;
                    };
                    *o += frame.folded() * frame.level;
                }
            }
        }
    }
}

/// What a voice plays in one output frame: the sound's two sides and the level they play at
/// (velocity gain times envelope).
struct VoiceFrame {
    left: f32,
    right: f32,
    level: f32,
}

impl VoiceFrame {
    /// The frame for a block with one channel: each side at half level. A mono sound plays the
    /// same on both sides, so it keeps exactly its own level in a one-channel block.
    fn folded(&self) -> f32 {
        0.5 * self.left + 0.5 * self.right
    }
}

impl Voice {
    /// Moves the envelope one frame on and gives its level; `None` when a release has reached
    /// silence (the voice is then over).
    fn step_envelope(&mut self, attack_step: f32) -> Option<f32> {
        if self.releasing {
            self.env -= self.release_step;
            if self.env <= 0.0 {
                self.active = false;
                return None;
            }
        } else if self.env < 1.0 {
            self.env = (self.env + attack_step).min(1.0);
        }
        Some(self.env)
    }

    /// The voice's next output frame of `sound`, or `None` when it has ended. The voice ends
    /// once its read position reaches the end of the sound: every later read would be silence.
    #[allow(
        clippy::cast_precision_loss,
        reason = "sound lengths are far below 2^52 frames"
    )]
    fn next_frame(&mut self, sound: &OneShotSound, attack_step: f32) -> Option<VoiceFrame> {
        if !self.active {
            return None;
        }
        let envelope = self.step_envelope(attack_step)?;
        let (left, right) = sound.frame_at(self.position);
        self.position += self.step;
        if self.position >= sound.frames as f64 {
            self.active = false;
        }
        Some(VoiceFrame {
            left,
            right,
            level: self.gain * envelope,
        })
    }
}

impl Processor for OneShotSampler {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        if info.layout.main_channels() == 0 {
            return Err(ProcessorError::UnsupportedLayout);
        }
        if !(info.sample_rate.is_finite() && info.sample_rate > 0.0) {
            return Err(ProcessorError::UnsupportedSampleRate(info.sample_rate));
        }
        self.set_rate(info.sample_rate);
        self.reset();
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = (ctx.frames as usize).min(ctx.main.frames());
        if ctx.main.num_channels() == 0 {
            return ProcessStatus::Continue;
        }
        let mut position = 0usize;
        for event in ctx.events_in {
            let at = (event.frame as usize).min(frames);
            if at > position {
                self.render(&mut ctx.main, position, at);
                position = at;
            }
            self.handle(&event.body);
        }
        self.render(&mut ctx.main, position, frames);
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        for v in &mut self.voices {
            v.active = false;
        }
        self.sustain = [false; 16];
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "release length in frames is small and positive"
    )]
    fn tail(&self) -> Tail {
        Tail::Frames((RELEASE_SECONDS * self.sample_rate).ceil() as u32)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "small test values"
    )]

    use super::*;
    use hyperion_core::{BusLayout, Event, EventBuffer, ProcessMode, TransportInfo};

    const RATE: f64 = 48_000.0;

    /// A mono ramp sound: frame `i` is `i / frames`.
    fn ramp(frames: usize) -> OneShotSound {
        let mut audio = AudioBuffer::new(1, frames);
        for (i, s) in audio.channel_mut(0).iter_mut().enumerate() {
            *s = i as f32 / frames as f32;
        }
        OneShotSound::new(Arc::new(audio), RATE).unwrap()
    }

    /// A constant mono sound of `frames` ones.
    fn ones(frames: usize) -> OneShotSound {
        let mut audio = AudioBuffer::new(1, frames);
        audio.channel_mut(0).fill(1.0);
        OneShotSound::new(Arc::new(audio), RATE).unwrap()
    }

    fn prepared(sound: OneShotSound) -> OneShotSampler {
        let mut sampler = OneShotSampler::new(sound);
        sampler
            .prepare(&PrepareInfo {
                sample_rate: RATE,
                max_block_frames: 512,
                mode: ProcessMode::Offline,
                layout: BusLayout::stereo_instrument(),
            })
            .unwrap();
        sampler
    }

    fn run(sampler: &mut OneShotSampler, events: &[Event], frames: usize) -> AudioBuffer {
        let mut main = AudioBuffer::new(2, frames);
        let mut events_out = EventBuffer::with_capacity(4);
        let transport = TransportInfo::default();
        let mut ctx = ProcessContext {
            frames: u32::try_from(frames).unwrap(),
            main: main.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: events,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_eq!(sampler.process(&mut ctx), ProcessStatus::Continue);
        main
    }

    fn on(frame: u32, key: u8, velocity: f32) -> Event {
        Event::new(
            frame,
            EventBody::NoteOn {
                channel: 0,
                key,
                velocity,
                note_id: -1,
                tuning: 0.0,
            },
        )
    }

    fn off(frame: u32, key: u8) -> Event {
        Event::new(
            frame,
            EventBody::NoteOff {
                channel: 0,
                key,
                velocity: 0.0,
                note_id: -1,
            },
        )
    }

    fn pedal(frame: u32, down: bool) -> Event {
        Event::new(
            frame,
            EventBody::ControlChange {
                channel: 0,
                controller: 64,
                value: if down { scale::up7(127) } else { 0 },
            },
        )
    }

    #[test]
    fn the_root_key_plays_the_sound_at_its_pitch_from_its_frame() {
        let mut sampler = prepared(ramp(1_000));
        let out = run(&mut sampler, &[on(10, ROOT_KEY, 1.0)], 512);
        assert!(out.channel(0)[..10].iter().all(|s| *s == 0.0));
        // Past the 96-frame attack the output is the ramp itself.
        for i in 200..512 {
            let want = (i - 10) as f32 / 1_000.0;
            assert!((out.channel(0)[i] - want).abs() < 1e-5, "frame {i}");
        }
        assert_eq!(
            out.channel(0),
            out.channel(1),
            "a mono sound plays on both sides"
        );
    }

    #[test]
    fn a_key_an_octave_up_plays_twice_as_fast_and_velocity_scales() {
        let mut sampler = prepared(ramp(4_000));
        let out = run(&mut sampler, &[on(0, ROOT_KEY + 12, 0.5)], 512);
        for i in 200..512 {
            let want = 0.5 * (2 * i) as f32 / 4_000.0;
            assert!((out.channel(0)[i] - want).abs() < 1e-5, "frame {i}");
        }
    }

    #[test]
    fn the_attack_and_release_are_linear_and_the_voice_ends() {
        let mut sampler = prepared(ones(48_000));
        let out = run(&mut sampler, &[on(0, ROOT_KEY, 1.0)], 512);
        // 2 ms at 48 kHz: 96 frames.
        assert!((out.channel(0)[0] - 1.0 / 96.0).abs() < 1e-6);
        assert!((out.channel(0)[47] - 48.0 / 96.0).abs() < 1e-4);
        assert!((out.channel(0)[200] - 1.0).abs() < 1e-6);
        // 100 ms release: 4800 frames, falling by 1/4800 each frame.
        let out = run(&mut sampler, &[off(0, ROOT_KEY)], 512);
        assert!((out.channel(0)[0] - (1.0 - 1.0 / 4_800.0)).abs() < 1e-5);
        assert!((out.channel(0)[511] - (1.0 - 512.0 / 4_800.0)).abs() < 1e-4);
        for _ in 0..9 {
            let _ = run(&mut sampler, &[], 512);
        }
        assert_eq!(sampler.active_voices(), 0);
        assert!(
            run(&mut sampler, &[], 64)
                .channel(0)
                .iter()
                .all(|s| *s == 0.0)
        );
    }

    #[test]
    fn a_mono_sound_keeps_its_level_in_a_one_channel_block() {
        let out = render_all(ones(4_000), &[on(0, ROOT_KEY, 1.0)], 512, 1, 512);
        // After the 2 ms attack (96 frames) the one channel carries the sound at full level.
        assert!(out[100..].iter().all(|s| (*s - 1.0).abs() < 1e-6));
    }

    #[test]
    fn a_voice_ends_when_its_read_position_reaches_the_end_of_the_sound() {
        // Read at the sound's own rate the last frame is position 299; the step to 300 ends the
        // voice without playing a silent frame at 300.
        let mut sampler = prepared(ones(300));
        let out = run(&mut sampler, &[on(0, ROOT_KEY, 1.0)], 300);
        assert!(out.channel(0)[299].abs() > 0.5);
        assert_eq!(sampler.active_voices(), 0, "over at the end of the sound");
    }

    #[test]
    fn a_voice_stops_at_the_end_of_the_sound_and_the_sound_is_cut_at_ten_seconds() {
        let mut sampler = prepared(ones(300));
        let out = run(&mut sampler, &[on(0, ROOT_KEY, 1.0)], 512);
        assert!(out.channel(0)[298].abs() > 0.5);
        assert!(out.channel(0)[302..].iter().all(|s| *s == 0.0));
        assert_eq!(sampler.active_voices(), 0);

        let long = AudioBuffer::new(1, 11 * 48_000);
        let sound = OneShotSound::new(Arc::new(long), RATE).unwrap();
        assert_eq!(sound.frames(), 480_000);
        assert!(OneShotSound::new(Arc::new(AudioBuffer::new(1, 0)), RATE).is_none());
        assert!(OneShotSound::new(Arc::new(AudioBuffer::new(1, 8)), 0.0).is_none());
    }

    #[test]
    fn the_sustain_pedal_holds_released_keys_until_it_comes_up() {
        let mut sampler = prepared(ones(48_000));
        let out = run(
            &mut sampler,
            &[pedal(0, true), on(0, ROOT_KEY, 1.0), off(100, ROOT_KEY)],
            512,
        );
        assert!(
            (out.channel(0)[511] - 1.0).abs() < 1e-6,
            "held by the pedal"
        );
        let out = run(&mut sampler, &[pedal(0, false)], 512);
        assert!(out.channel(0)[511] < 0.9, "released with the pedal");
    }

    #[test]
    fn a_struck_key_releases_its_voice_and_a_full_bank_steals_the_oldest() {
        let mut sampler = prepared(ones(48_000));
        let _ = run(
            &mut sampler,
            &[on(0, ROOT_KEY, 1.0), on(10, ROOT_KEY, 1.0)],
            64,
        );
        assert_eq!(sampler.active_voices(), 2, "the first one releases");
        let events: Vec<Event> = (0..VOICES as u8).map(|k| on(0, 40 + k, 1.0)).collect();
        let _ = run(&mut sampler, &events, 64);
        assert_eq!(sampler.active_voices(), VOICES);
        assert!(sampler.voices.iter().all(|v| v.key >= 40));
    }

    #[test]
    fn the_sampler_adds_to_the_block_it_gets() {
        let mut sampler = prepared(ones(48_000));
        let mut main = AudioBuffer::new(2, 256);
        main.channel_mut(0).fill(0.25);
        let mut events_out = EventBuffer::with_capacity(4);
        let transport = TransportInfo::default();
        let events = [on(0, ROOT_KEY, 1.0)];
        let mut ctx = ProcessContext {
            frames: 256,
            main: main.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &events,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        let _ = sampler.process(&mut ctx);
        assert!((main.channel(0)[200] - 1.25).abs() < 1e-6);
        assert!((main.channel(1)[200] - 1.0).abs() < 1e-6);
    }

    // -----------------------------------------------------------------------------------------
    // Golden output: every sample of fixed renderings, so a change of the render loop that
    // moves a single bit shows.

    /// A sound of `channels` channels and `frames` frames of a fixed pseudo-random signal.
    fn noise(channels: usize, frames: usize, source_rate: f64) -> OneShotSound {
        let mut audio = AudioBuffer::new(channels, frames);
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        for ch in 0..channels {
            for s in audio.channel_mut(ch) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                // 24 random bits, mapped to -1..1 exactly.
                *s = ((state >> 40) as f32 / 8_388_608.0) - 1.0;
            }
        }
        OneShotSound::new(Arc::new(audio), source_rate).unwrap()
    }

    /// Renders `frames` frames into `outputs` channels in blocks of `block`; an event's frame
    /// counts from the start of the rendering.
    fn render_all(
        sound: OneShotSound,
        events: &[Event],
        frames: usize,
        outputs: usize,
        block: usize,
    ) -> Vec<f32> {
        let mut sampler = prepared(sound);
        let mut out = vec![Vec::with_capacity(frames); outputs];
        let mut events_out = EventBuffer::with_capacity(4);
        let transport = TransportInfo::default();
        let mut done = 0usize;
        while done < frames {
            let n = block.min(frames - done);
            let local: Vec<Event> = events
                .iter()
                .filter(|e| (done..done + n).contains(&(e.frame as usize)))
                .map(|e| Event::new(e.frame - done as u32, e.body))
                .collect();
            let mut main = AudioBuffer::new(outputs, n);
            let mut ctx = ProcessContext {
                frames: u32::try_from(n).unwrap(),
                main: main.view_mut(),
                aux_inputs: &[],
                aux_outputs: &mut [],
                events_in: &local,
                events_out: &mut events_out,
                sysex_in: &[],
                transport: &transport,
            };
            assert_eq!(sampler.process(&mut ctx), ProcessStatus::Continue);
            for (ch, o) in out.iter_mut().enumerate() {
                o.extend_from_slice(main.channel(ch));
            }
            done += n;
        }
        out.concat()
    }

    /// The fixed renderings: mono and stereo sounds into one and two outputs, keys in octaves
    /// (exact pitch ratios on every platform) up and down, a note-off inside the sound, a
    /// struck-again key, a full bank with stealing, and the ten-second cut.
    fn golden_renderings() -> Vec<f32> {
        let mut all = Vec::new();
        // Root key, mono sound, two outputs.
        all.extend(render_all(
            noise(1, 3_000, RATE),
            &[on(3, ROOT_KEY, 1.0)],
            3_500,
            2,
            512,
        ));
        // An octave up, stereo sound, two outputs, uneven blocks.
        all.extend(render_all(
            noise(2, 6_000, RATE),
            &[on(0, ROOT_KEY + 12, 0.7)],
            3_500,
            2,
            333,
        ));
        // An octave down, stereo sound at another rate, one output.
        all.extend(render_all(
            noise(2, 2_000, 24_000.0),
            &[on(17, ROOT_KEY - 12, 0.9)],
            9_000,
            1,
            256,
        ));
        // Two octaves down, mono sound, one output, seven-frame blocks.
        all.extend(render_all(
            noise(1, 500, RATE),
            &[on(1, ROOT_KEY - 24, 0.5)],
            2_200,
            1,
            7,
        ));
        // A note-off inside the sound, then the key struck again during the release.
        all.extend(render_all(
            noise(2, 40_000, RATE),
            &[
                on(5, ROOT_KEY, 1.0),
                off(700, ROOT_KEY),
                on(1_500, ROOT_KEY, 0.8),
                off(1_501, ROOT_KEY),
            ],
            8_000,
            2,
            512,
        ));
        // More notes than voices: the oldest are taken.
        let chord: Vec<Event> = (0..20u32)
            .map(|i| {
                let key = [ROOT_KEY - 12, ROOT_KEY, ROOT_KEY + 12][i as usize % 3];
                on(i * 50, key, 0.3)
            })
            .collect();
        all.extend(render_all(noise(2, 30_000, RATE), &chord, 4_000, 2, 128));
        // The cut at ten seconds: a 1 kHz sound of 10.5 s read two octaves up ends after
        // 10 000 source frames.
        all.extend(render_all(
            noise(1, 10_500, 1_000.0),
            &[on(0, ROOT_KEY + 24, 1.0)],
            125_000,
            2,
            4_096,
        ));
        all
    }

    /// FNV-1a over the bit patterns.
    fn fingerprint(samples: &[f32]) -> u64 {
        samples.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, s| {
            s.to_bits().to_le_bytes().iter().fold(hash, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
            })
        })
    }

    const GOLDEN_SAMPLES: usize = 299_200;
    const GOLDEN_FINGERPRINT: u64 = 0x4075_901e_a3f0_0059;

    #[test]
    fn the_rendered_samples_are_the_golden_ones() {
        let all = golden_renderings();
        assert!(all.iter().any(|s| *s != 0.0));
        // Set the variable to a file path to get the raw little-endian samples for a
        // sample-by-sample comparison of two versions.
        if let Some(path) = std::env::var_os("HYP_ONE_SHOT_GOLDEN_DUMP") {
            let bytes: Vec<u8> = all.iter().flat_map(|s| s.to_le_bytes()).collect();
            std::fs::write(path, bytes).unwrap();
        }
        assert_eq!(
            (all.len(), fingerprint(&all)),
            (GOLDEN_SAMPLES, GOLDEN_FINGERPRINT),
            "fingerprint {:#018x}",
            fingerprint(&all)
        );
    }
}
