//! Playing the one-shot sampler neither allocates nor locks: notes, the sustain pedal, voice
//! stealing, releases and the end of the sound all happen on the fixed voice array.
#![allow(clippy::cast_precision_loss, reason = "small test values")]

use std::sync::Arc;

use hyperion_core::event::scale;
use hyperion_core::{
    AudioBuffer, BusLayout, Event, EventBody, EventBuffer, PrepareInfo, ProcessContext,
    ProcessMode, Processor, TransportInfo,
};
use hyperion_engine::one_shot::{OneShotSampler, OneShotSound, ROOT_KEY};
use hyperion_testkit::rt::assert_rt_safe;

fn note(frame: u32, key: u8, velocity: f32) -> Event {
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

#[test]
fn playing_the_one_shot_sampler_is_real_time_safe() {
    let mut audio = AudioBuffer::new(2, 4_800);
    for ch in 0..2 {
        for (i, s) in audio.channel_mut(ch).iter_mut().enumerate() {
            *s = ((i * (ch + 1)) as f32 * 0.01).sin();
        }
    }
    let sound = OneShotSound::new(Arc::new(audio), 44_100.0).unwrap();
    let mut sampler = OneShotSampler::new(sound);
    sampler
        .prepare(&PrepareInfo {
            sample_rate: 48_000.0,
            max_block_frames: 256,
            mode: ProcessMode::Realtime,
            layout: BusLayout::stereo_instrument(),
        })
        .unwrap();
    let cc = |frame: u32, controller: u8, value: u32| {
        Event::new(
            frame,
            EventBody::ControlChange {
                channel: 0,
                controller,
                value,
            },
        )
    };
    // Twenty notes (more than the voices), the pedal, releases and silence.
    let mut rounds: Vec<Vec<Event>> = vec![
        (0..20u8)
            .map(|k| note(u32::from(k) * 10, 40 + k, 0.8))
            .collect(),
        vec![
            cc(0, 64, scale::up7(127)),
            note(5, ROOT_KEY, 0.0),
            note(9, ROOT_KEY, 1.0),
            note(20, ROOT_KEY, 0.0),
        ],
        vec![cc(3, 64, 0)],
        vec![cc(0, 123, 0)],
    ];
    rounds.extend((0..40).map(|_| Vec::new()));
    let mut main = AudioBuffer::new(2, 256);
    let mut events_out = EventBuffer::with_capacity(4);
    let transport = TransportInfo::default();
    let mut heard = false;
    for events in &rounds {
        main.clear();
        assert_rt_safe(|| {
            let mut ctx = ProcessContext {
                frames: 256,
                main: main.view_mut(),
                aux_inputs: &[],
                aux_outputs: &mut [],
                events_in: events,
                events_out: &mut events_out,
                sysex_in: &[],
                transport: &transport,
            };
            let _ = sampler.process(&mut ctx);
        });
        heard |= main.channel(1).iter().any(|s| s.abs() > 1e-3);
    }
    assert!(heard);
    assert_eq!(sampler.active_voices(), 0);
}
