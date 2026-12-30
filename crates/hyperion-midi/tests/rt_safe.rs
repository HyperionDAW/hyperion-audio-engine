//! Real-time safety of the audio-thread and MIDI-callback paths: after construction none of
//! these may allocate, reallocate or free (checked with the testkit allocator guard).

use hyperion_core::event::EventBody;
use hyperion_midi::clock::{
    ClockBlock, ClockFollower, ClockGenerator, ClockScheduler, constant_tempo_offset,
};
use hyperion_midi::convert::{decode_event, encode_event};
use hyperion_midi::mapper::{LiveMapper, SampleClock};
use hyperion_midi::mpe::{MpeConfig, MpeTracker};
use hyperion_midi::mtc::{MtcFollower, MtcGenerator};
use hyperion_midi::parser::{Midi1Item, Midi1Parser};
use hyperion_midi::timecode::FrameRate;
use hyperion_midi::ump::{self, Midi1ToMidi2, Sysex7Reassembler, Ump};
use hyperion_testkit::rt::assert_rt_safe;

hyperion_testkit::install_rt_guard!();

#[test]
fn parser_and_converters_do_not_allocate() {
    let mut parser = Midi1Parser::new(1024);
    let stream: Vec<u8> = [
        0x90, 60, 100, 0xF8, 62, 90, 0xF0, 1, 2, 3, 0xF7, 0xB0, 1, 5, 0xE0, 0, 64,
    ]
    .to_vec();
    let mut count = 0usize;
    assert_rt_safe(|| {
        for _ in 0..100 {
            parser.push_slice(&stream, &mut |item| {
                count += 1;
                if let Midi1Item::Message(m) = item
                    && let Some(body) = decode_event(m)
                {
                    let _ = encode_event(&body);
                }
            });
        }
    });
    assert_eq!(count, 100 * 6);
}

#[test]
fn ump_translation_does_not_allocate() {
    let mut up = Midi1ToMidi2::new();
    let mut sx = Sysex7Reassembler::new(256);
    let msg: Vec<u8> = std::iter::once(0xF0).chain(1..=20).chain([0xF7]).collect();
    let mut packets = 0usize;
    assert_rt_safe(|| {
        for ch in 0..16u8 {
            up.translate(&Ump::midi1_cv(0, 9, ch, 60, 100), &mut |p| {
                ump::midi2_to_midi1(&p, &mut |_| packets += 1);
                let _ = ump::ump_to_event(&p);
            });
        }
        ump::midi1_bytes_to_ump(&msg, 0, &mut |p| sx.push(&p, &mut |_| packets += 1));
    });
    assert!(packets >= 17);
}

#[test]
fn live_mapper_block_path_does_not_allocate() {
    let mut m = LiveMapper::<u32>::new(48_000.0, 12_000_000, 1024);
    let mut placed = 0u32;
    assert_rt_safe(|| {
        for b in 0..200u64 {
            let pos = b * 256;
            let host = 1_000_000_000 + pos * 20_833;
            for i in 0..4u64 {
                m.push(host + i * 1_000_000, 1);
            }
            m.begin_block(pos, host, 256, false, &mut |_, _| placed += 1);
        }
    });
    assert!(placed > 100);
    let mut c = SampleClock::new(48_000.0, 0.01);
    assert_rt_safe(|| {
        c.update(0, 1);
        c.update(512, 10_000_000);
        let _ = c.sample_at(5_000_000.0);
    });
}

#[test]
fn clock_mtc_and_mpe_paths_do_not_allocate() {
    let mut g = ClockGenerator::new();
    let mut s = ClockScheduler::new();
    let mut mtc = MtcGenerator::new(FrameRate::Fps25, 0x7F);
    let mut follower = ClockFollower::new();
    let mut mtc_in = MtcFollower::new();
    let mut tracker = MpeTracker::new(MpeConfig::lower_zone(15));
    let note = decode_event(&[0x92, 60, 100]).unwrap();
    let bend = decode_event(&[0xE2, 0, 100]).unwrap();
    let mut n = 0usize;
    assert_rt_safe(|| {
        for b in 0..100u32 {
            let block = ClockBlock {
                should_roll: true,
                free_running: false,
                start_beat: f64::from(b) * 0.1,
                beats_in_block: 0.1,
                frames: 256,
                seek_revision: 0,
                beats_to_offset: constant_tempo_offset(120.0, 48_000.0),
            };
            g.process(&block, &mut |_| n += 1);
            s.process(
                &block,
                48_000.0,
                u64::from(b) * 5_333_333,
                10_000_000,
                &mut |_| n += 1,
            );
            mtc.process(true, f64::from(b) * 0.005, 256, 48_000.0, 0, &mut |_| {
                n += 1
            });
            follower.handle(&[0xF8], f64::from(b) * 0.02, &mut |_| n += 1);
            mtc_in.handle_quarter_frame(((b % 8) as u8) << 4, u64::from(b));
            tracker.process(&note, &mut |_| n += 1);
            tracker.process(&bend, &mut |_: EventBody| n += 1);
        }
    });
    assert!(n > 100);
}

#[test]
fn sync_hub_input_and_clock_paths_do_not_allocate() {
    use hyperion_midi::sync_hub::SyncHub;
    use hyperion_midi::sync_settings::{SyncMode, SyncSettings};
    let settings = SyncSettings {
        mode: SyncMode::FollowClock,
        ..SyncSettings::default()
    };
    let (hub, mut input, mut source, mut events) = SyncHub::new(&settings, 64);
    let sr = 48_000.0;
    let mut swallowed = 0usize;
    assert_rt_safe(|| {
        let mut t = 0.0;
        for i in 0..400 {
            if input.handle_incoming(&[0xF8], t) {
                swallowed += 1;
            }
            if i == 100 {
                input.handle_incoming(&[0xFA], t);
                input.handle_incoming(&[0xF0, 0x7F, 0x7F, 0x06, 0x01, 0xF7], t);
            }
            input.handle_incoming(&[0x90, 60, 1], t);
            t += 60.0 / 128.0 / 24.0;
        }
    });
    assert_eq!(swallowed, 400);
    hub.set_mode(SyncMode::SendClock);
    let mut emitted = 0usize;
    assert_rt_safe(|| {
        for b in 0..100u32 {
            let block = ClockBlock {
                should_roll: true,
                free_running: false,
                start_beat: f64::from(b) * 512.0 / 24_000.0,
                beats_in_block: 512.0 / 24_000.0,
                frames: 512,
                seek_revision: 0,
                beats_to_offset: constant_tempo_offset(120.0, sr),
            };
            let latency = hyperion_midi::sync_hub::clock_latency_ns(
                512,
                1024,
                sr,
                hyperion_midi::sync_hub::LatencyRule::default(),
            );
            source.process_block(&block, sr, u64::from(b) * 10_666_667, latency, &mut |_| {
                emitted += 1;
            });
        }
    });
    assert!(emitted > 40, "{emitted}");
    let mut n = 0;
    events.drain(|_| n += 1);
    assert!(n >= 3);
}

#[test]
fn mpe_seed_chain_and_take_paths_do_not_allocate() {
    use hyperion_core::event::{Event, scale};
    use hyperion_midi::mpe::{
        ChainMpeState, ExpressionTake, MpeZone, NoteTuner, Seed, SlotMpeTranslator, ZoneKind,
        reset_events, seed_events, zone_setup_messages,
    };
    let zone: Vec<Event> = zone_setup_messages(MpeZone {
        kind: ZoneKind::Lower,
        members: 15,
    })
    .iter()
    .map(|[_, c, v]| {
        Event::new(
            0,
            EventBody::ControlChange {
                channel: 0,
                controller: *c,
                value: scale::up7(*v),
            },
        )
    })
    .collect();
    let block = [
        Event::new(
            3,
            EventBody::PitchBend {
                channel: 2,
                value: scale::up14(9000),
            },
        ),
        Event::new(
            3,
            EventBody::NoteOn {
                channel: 2,
                key: 60,
                velocity: 0.7,
                note_id: -1,
                tuning: 0.0,
            },
        ),
        Event::new(
            9,
            EventBody::ChannelPressure {
                channel: 2,
                value: scale::up7(90),
            },
        ),
    ];
    let mut state = ChainMpeState::new();
    let mut slot = SlotMpeTranslator::new();
    let mut take = ExpressionTake::new();
    let mut tuner = NoteTuner::new();
    let mut count = 0usize;
    assert_rt_safe(|| {
        state.track(&zone);
        let _ = slot.member_note_arrived(&state, &block);
        for per_note in [true, false] {
            slot.translate(&state, per_note, 2.0, &block, |_| false, &mut |_| {
                count += 1
            });
        }
        tuner.tune(&state, &block, |_| false, &mut |_| count += 1);
        seed_events(2, &Seed::default(), &mut |_| count += 1);
        reset_events(2, true, true, true, &mut |_| count += 1);
        for (i, e) in block.iter().enumerate() {
            let _ = take.process(&e.body, i as f64 * 0.1);
        }
        take.stop(2.0, |_| count += 1);
        take.reset();
    });
    assert!(count > 0);
}
