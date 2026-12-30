//! Timing of the one-shot sampler's render: sixteen voices of a ten-second stereo sound into a
//! stereo block, and the same into a mono block. Prints nanoseconds per output frame (the
//! fastest and the median of the rounds).
//!
//! ```text
//! cargo build --release -p hyperion-engine --example one_shot_bench
//! target/release/examples/one_shot_bench [rounds=15] [blocks=2000] [frames=512]
//! ```
#![allow(
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "command-line report"
)]

use std::sync::Arc;
use std::time::Instant;

use hyperion_core::{
    AudioBuffer, BusLayout, Event, EventBody, EventBuffer, PrepareInfo, ProcessContext,
    ProcessMode, Processor, TransportInfo,
};
use hyperion_engine::one_shot::{OneShotSampler, OneShotSound, ROOT_KEY, VOICES};

fn arg(index: usize, default: usize) -> usize {
    std::env::args()
        .nth(index)
        .and_then(|a| a.parse().ok())
        .unwrap_or(default)
}

/// Nanoseconds per frame of `blocks` blocks of `frames` frames with every voice sounding.
fn round(outputs: usize, blocks: usize, frames: usize) -> Option<f64> {
    let mut audio = AudioBuffer::new(2, 480_000);
    for ch in 0..2 {
        for (i, s) in audio.channel_mut(ch).iter_mut().enumerate() {
            *s = ((i * (ch + 3)) % 997) as f32 / 997.0 - 0.5;
        }
    }
    let mut sampler = OneShotSampler::new(OneShotSound::new(Arc::new(audio), 48_000.0)?);
    sampler
        .prepare(&PrepareInfo {
            sample_rate: 48_000.0,
            max_block_frames: u32::try_from(frames).ok()?,
            mode: ProcessMode::Offline,
            layout: BusLayout::stereo_instrument(),
        })
        .ok()?;
    let mut main = AudioBuffer::new(outputs, frames);
    let mut events_out = EventBuffer::with_capacity(4);
    let transport = TransportInfo::default();
    let mut total = 0u128;
    let mut measured = 0usize;
    for block in 0..blocks {
        // Strike every voice again before any sound ends (the highest key reads under six
        // frames per frame): all sixteen voices sound in every block.
        let strike = block % 100 == 0;
        let events: Vec<Event> = if strike {
            (0..VOICES)
                .map(|v| {
                    Event::new(
                        0,
                        EventBody::NoteOn {
                            channel: (v % 16) as u8,
                            key: ROOT_KEY - 24 + 3 * v as u8,
                            velocity: 0.05,
                            note_id: -1,
                            tuning: 0.0,
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        main.clear();
        let mut ctx = ProcessContext {
            frames: u32::try_from(frames).ok()?,
            main: main.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &events,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        let started = Instant::now();
        let _ = sampler.process(&mut ctx);
        let spent = started.elapsed().as_nanos();
        std::hint::black_box(main.channel(0)[frames / 2]);
        if !strike {
            total += spent;
            measured += frames;
        }
    }
    (measured > 0).then(|| total as f64 / measured as f64)
}

fn main() {
    let rounds = arg(1, 15).max(1);
    let blocks = arg(2, 2_000).max(2);
    let frames = arg(3, 512).max(1);
    for outputs in [2usize, 1] {
        let mut times: Vec<f64> = (0..rounds)
            .filter_map(|_| round(outputs, blocks, frames))
            .collect();
        times.sort_by(f64::total_cmp);
        let fastest = times.first().copied().unwrap_or(f64::NAN);
        let median = times.get(times.len() / 2).copied().unwrap_or(f64::NAN);
        println!(
            "{VOICES} voices, {outputs} output(s), {frames}-frame blocks: fastest {fastest:.2} ns/frame, median {median:.2} ns/frame ({rounds} rounds)"
        );
    }
}
