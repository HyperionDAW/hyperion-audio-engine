//! Example instrument built with the Hyperion plug-in SDK: "SDK Synth", a 16-voice sine synth
//! with a linear attack/release envelope. It shows the event input (notes, sample-accurate),
//! MIDI controllers through the SDK's `IMidiMapping` (pitch bend with a per-plug-in range, CC 7
//! channel volume, CC 120/123 all sound/notes off) and sample-accurate parameters.
#![allow(
    clippy::cast_possible_truncation,
    reason = "f64 synthesis values to f32 samples"
)]

use hyperion_plugin_sdk::{
    BusConfig, EventBody, Layout, ParamInfo, Plugin, PluginInfo, ProcessContext, Setup, class_id,
    export_vst3,
};

const VOICES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    Off,
    Attack,
    Hold,
    Release,
}

#[derive(Debug, Clone, Copy)]
struct Voice {
    stage: Stage,
    channel: u8,
    key: u8,
    note_id: i32,
    velocity: f64,
    level: f64,
    phase: f64,
    /// Started (for stealing the oldest).
    age: u64,
}

impl Voice {
    const OFF: Self = Self {
        stage: Stage::Off,
        channel: 0,
        key: 0,
        note_id: -1,
        velocity: 0.0,
        level: 0.0,
        phase: 0.0,
        age: 0,
    };
}

/// A 16-voice sine synth.
#[derive(Debug)]
pub struct Synth {
    rate: f64,
    voices: [Voice; VOICES],
    started: u64,
    /// Pitch bend per channel, -1..=1.
    bend: [f64; 16],
    /// CC 7 per channel, 0..=1.
    volume: [f64; 16],
}

impl Synth {
    const GAIN: usize = 0;
    const ATTACK: usize = 1;
    const RELEASE: usize = 2;
    const BEND_RANGE: usize = 3;

    fn note_on(&mut self, channel: u8, key: u8, velocity: f32, note_id: i32) {
        let slot = self
            .voices
            .iter()
            .position(|v| v.stage == Stage::Off)
            .or_else(|| {
                self.voices
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, v)| v.age)
                    .map(|(i, _)| i)
            })
            .unwrap_or(0);
        self.started += 1;
        self.voices[slot] = Voice {
            stage: Stage::Attack,
            channel,
            key,
            note_id,
            velocity: f64::from(velocity),
            level: 0.0,
            phase: 0.0,
            age: self.started,
        };
    }

    fn note_off(&mut self, channel: u8, key: u8, note_id: i32) {
        for v in &mut self.voices {
            let same = if note_id >= 0 && v.note_id >= 0 {
                v.note_id == note_id
            } else {
                v.channel == channel && v.key == key
            };
            if same && matches!(v.stage, Stage::Attack | Stage::Hold) {
                v.stage = Stage::Release;
            }
        }
    }

    /// Renders `from..to` of the block.
    fn render(&mut self, ctx: &mut ProcessContext<'_>, from: usize, to: usize) {
        let gain = ctx.param(Self::GAIN);
        let attack = (ctx.param(Self::ATTACK).at(from as u32) / 1000.0 * self.rate).max(1.0);
        let release = (ctx.param(Self::RELEASE).at(from as u32) / 1000.0 * self.rate).max(1.0);
        let range = ctx.param(Self::BEND_RANGE).at(from as u32);
        let Some((left, right)) = ctx.stereo_mut() else {
            return;
        };
        for v in &mut self.voices {
            if v.stage == Stage::Off {
                continue;
            }
            let ch = usize::from(v.channel);
            let semis = f64::from(v.key) - 69.0 + self.bend[ch] * range;
            let step = 440.0 * (semis / 12.0).exp2() / self.rate;
            let amp = v.velocity * self.volume[ch];
            for i in from..to {
                match v.stage {
                    Stage::Attack => {
                        v.level += 1.0 / attack;
                        if v.level >= 1.0 {
                            v.level = 1.0;
                            v.stage = Stage::Hold;
                        }
                    }
                    Stage::Release => {
                        v.level -= 1.0 / release;
                        if v.level <= 0.0 {
                            v.level = 0.0;
                            v.stage = Stage::Off;
                            break;
                        }
                    }
                    Stage::Hold | Stage::Off => {}
                }
                let s = (v.phase * std::f64::consts::TAU).sin() * v.level * amp;
                v.phase = (v.phase + step).fract();
                let g = db_to_gain(gain.at(i as u32));
                left[i] += (s * g) as f32;
                right[i] += (s * g) as f32;
            }
        }
    }
}

fn db_to_gain(db: f64) -> f64 {
    if db <= -60.0 {
        0.0
    } else {
        10f64.powf(db / 20.0)
    }
}

impl Plugin for Synth {
    const INFO: PluginInfo = PluginInfo::instrument(
        "SDK Synth",
        class_id(0x48595053, 0x444B5359, 0x4E540001, 0x00000003),
    )
    .vendor("Hyperion SDK Examples")
    .url("https://example.invalid/hyperion-sdk")
    .email("sdk@example.invalid")
    .sub_categories("Synth");

    fn new() -> Self {
        Self {
            rate: 48_000.0,
            voices: [Voice::OFF; VOICES],
            started: 0,
            bend: [0.0; 16],
            volume: [1.0; 16],
        }
    }

    fn params() -> Vec<ParamInfo> {
        vec![
            ParamInfo::continuous("gain", "Gain", -60.0, 6.0, -6.0)
                .unit("dB")
                .decimals(1),
            ParamInfo::continuous("attack", "Attack", 0.0, 2000.0, 5.0)
                .unit("ms")
                .decimals(0),
            ParamInfo::continuous("release", "Release", 0.0, 5000.0, 200.0)
                .unit("ms")
                .decimals(0),
            ParamInfo::stepped("bend_range", "Bend Range", 0, 48, 2).unit("st"),
        ]
    }

    fn buses() -> BusConfig {
        BusConfig::stereo_instrument()
    }

    fn accepts_layout(layout: &Layout) -> bool {
        layout.main_inputs == 0 && layout.main_outputs == 2 && layout.aux_inputs.is_empty()
    }

    fn prepare(&mut self, setup: &Setup, _layout: &Layout) {
        self.rate = setup.sample_rate;
        self.reset();
    }

    fn reset(&mut self) {
        self.voices = [Voice::OFF; VOICES];
        self.bend = [0.0; 16];
        self.volume = [1.0; 16];
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        for ch in ctx.channels_mut() {
            ch.fill(0.0);
        }
        let frames = ctx.frames();
        let events = ctx.events();
        let mut from = 0;
        for e in events {
            let at = (e.frame as usize).min(frames);
            if at > from {
                self.render(ctx, from, at);
                from = at;
            }
            match e.body {
                EventBody::NoteOn {
                    channel,
                    key,
                    velocity,
                    note_id,
                    ..
                } => self.note_on(channel, key, velocity, note_id),
                EventBody::NoteOff {
                    channel,
                    key,
                    note_id,
                    ..
                } => self.note_off(channel, key, note_id),
                EventBody::PitchBend { channel, value } => {
                    self.bend[usize::from(channel)] = f64::from(value);
                }
                EventBody::ControlChange {
                    channel,
                    controller: 7,
                    value,
                } => self.volume[usize::from(channel)] = f64::from(value),
                EventBody::ControlChange {
                    controller: 120 | 123,
                    ..
                } => self.voices = [Voice::OFF; VOICES],
                _ => {}
            }
        }
        if from < frames {
            self.render(ctx, from, frames);
        }
    }
}

export_vst3!(Synth);
