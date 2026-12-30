//! Example effects built with the Hyperion plug-in SDK, exported as one VST3 module:
//! - "SDK Gain": a dB gain with sample-accurate automation, 1 to 8 channels in = out.
//! - "SDK Delay": a pure delay that reports its delay as latency (64 frames by default, saved in
//!   its own state section), to show latency reporting and compensated soft bypass.
#![allow(
    clippy::cast_possible_truncation,
    reason = "f64 parameter values to f32 samples; frame counts below 8192"
)]

use hyperion_plugin_sdk::{
    Layout, ParamInfo, Plugin, PluginInfo, ProcessContext, Setup, class_id, export_vst3,
    state::StateError,
};

const VENDOR: &str = "Hyperion SDK Examples";
const URL: &str = "https://example.invalid/hyperion-sdk";
const EMAIL: &str = "sdk@example.invalid";

/// A dB gain.
#[derive(Debug)]
pub struct Gain;

impl Gain {
    const GAIN: usize = 0;
}

fn db_to_gain(db: f64) -> f32 {
    if db <= -60.0 {
        0.0
    } else {
        10f64.powf(db / 20.0) as f32
    }
}

impl Plugin for Gain {
    const INFO: PluginInfo = PluginInfo::effect(
        "SDK Gain",
        class_id(0x48595053, 0x444B4741, 0x494E0001, 0x00000001),
    )
    .vendor(VENDOR)
    .url(URL)
    .email(EMAIL)
    .sub_categories("Dynamics");

    fn new() -> Self {
        Self
    }

    fn params() -> Vec<ParamInfo> {
        vec![
            ParamInfo::continuous("gain", "Gain", -60.0, 12.0, 0.0)
                .unit("dB")
                .decimals(1),
        ]
    }

    fn accepts_layout(layout: &Layout) -> bool {
        layout.main_inputs == layout.main_outputs && (1..=8).contains(&layout.main_outputs)
    }

    fn prepare(&mut self, _setup: &Setup, _layout: &Layout) {}

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let gain = ctx.param(Self::GAIN);
        let frames = ctx.frames();
        for channel in ctx.channels_mut() {
            for (from, to, db) in gain.segments(frames) {
                let g = db_to_gain(db);
                for s in &mut channel[from..to] {
                    *s *= g;
                }
            }
        }
    }
}

/// A pure delay that reports its delay as latency.
#[derive(Debug)]
pub struct Delay {
    delay: usize,
    lines: Vec<Vec<f32>>,
    pos: usize,
}

impl Delay {
    const DEFAULT: usize = 64;
    const MAX: usize = 8192;
}

impl Plugin for Delay {
    const INFO: PluginInfo = PluginInfo::effect(
        "SDK Delay",
        class_id(0x48595053, 0x444B4445, 0x4C410001, 0x00000002),
    )
    .vendor(VENDOR)
    .url(URL)
    .email(EMAIL)
    .sub_categories("Delay");

    fn new() -> Self {
        Self {
            delay: Self::DEFAULT,
            lines: Vec::new(),
            pos: 0,
        }
    }

    fn params() -> Vec<ParamInfo> {
        vec![
            ParamInfo::continuous("mix", "Mix", 0.0, 100.0, 100.0)
                .unit("%")
                .decimals(0),
        ]
    }

    fn prepare(&mut self, _setup: &Setup, layout: &Layout) {
        self.lines = vec![vec![0.0; Self::MAX]; layout.main_outputs as usize];
        self.pos = 0;
    }

    fn reset(&mut self) {
        for line in &mut self.lines {
            line.fill(0.0);
        }
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let mix = (ctx.param(0).value() / 100.0) as f32;
        let delay = self.delay;
        let mut end = self.pos;
        for (line, channel) in self.lines.iter_mut().zip(ctx.channels_mut()) {
            let mut pos = self.pos;
            for s in channel.iter_mut() {
                line[pos] = *s;
                let delayed = line[(pos + Self::MAX - delay) % Self::MAX];
                *s = delayed * mix + *s * (1.0 - mix);
                pos = (pos + 1) % Self::MAX;
            }
            end = pos;
        }
        self.pos = end;
    }

    fn latency(&self) -> u32 {
        self.delay as u32
    }

    fn save_extra(&self) -> Vec<u8> {
        (self.delay as u32).to_le_bytes().to_vec()
    }

    fn load_extra(&mut self, _version: u32, data: &[u8]) -> Result<(), StateError> {
        self.delay = if data.is_empty() {
            Self::DEFAULT
        } else {
            let bytes = data.try_into().map_err(|_| StateError::Refused)?;
            (u32::from_le_bytes(bytes) as usize).min(Self::MAX - 1)
        };
        Ok(())
    }
}

export_vst3!(Gain, Delay);
