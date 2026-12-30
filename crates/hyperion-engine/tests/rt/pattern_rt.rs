//! The pattern player's real-time calls never touch the allocator: Song-mode clips (with seeks,
//! overlapping clips, slides, legato and layers), the Pattern-mode loop, transport stop, `stop` and
//! `reset` all run under the testkit allocation guard.
#![allow(clippy::unwrap_used, reason = "test")]

use std::sync::Arc;

use hyperion_core::{AudioBuffer, EventBuffer, TimeSignature};
use hyperion_engine::TempoMap;
use hyperion_engine::pattern::{
    BuildOptions, ConnectionDesc, EqParams, LaneDesc, LaneSourceDesc, LfoTarget, MixerChannelDesc,
    NoteDesc, NoteSource, PatternClipRef, PatternDesc, PatternLoop, PatternPlayer, PatternSetDesc,
    PatternSetSnapshot, SampleData, SamplerParams,
};
use hyperion_testkit::rt::assert_rt_safe;

const SR: f64 = 48_000.0;

fn note(id: u32, beat: f64, length: f64, midi: i32) -> NoteDesc {
    NoteDesc {
        id,
        beat,
        length,
        midi,
        ..NoteDesc::default()
    }
}

fn set() -> PatternSetSnapshot {
    set_with(1.0, 0.5)
}

/// [`set`] with channel 1's fader at `volume` and its send to channel 2 at `send`.
fn set_with(volume: f32, send: f32) -> PatternSetSnapshot {
    #[allow(clippy::cast_precision_loss, reason = "test signal")]
    let material: Vec<f32> = (0..20_000).map(|i| (i as f32 * 0.02).sin() * 0.5).collect();
    let data = Arc::new(SampleData::new(vec![material.clone(), material], 44_100.0));
    let sampler = LaneDesc {
        source: LaneSourceDesc::Sample {
            data: Arc::clone(&data),
            params: SamplerParams {
                envelope_enabled: true,
                lfo_enabled: true,
                lfo_target: LfoTarget::Cutoff,
                lfo_amount: 0.4,
                filter_enabled: true,
                filter_cutoff: 0.3,
                loop_enabled: true,
                loop_start: 0.3,
                loop_end: 0.7,
                fat_mode: true,
                echo_count: 3,
                arp_enabled: true,
                arp_range: 2,
                ..SamplerParams::default()
            },
        },
        mixer_channel: 1,
        notes: (0..16)
            .map(|s| NoteDesc {
                source: NoteSource::Step { index: s },
                ..note(u32::try_from(s).unwrap(), f64::from(s) / 4.0, 0.25, 60)
            })
            .collect(),
        step_rolls: vec![1, 1, 4, 1, 1, 1, 2],
        ..LaneDesc::default()
    };
    let mono = LaneDesc {
        source: LaneSourceDesc::Sample {
            data,
            params: SamplerParams {
                mono: true,
                ..SamplerParams::default()
            },
        },
        mixer_channel: 2,
        notes: vec![
            note(1, 0.0, 1.5, 60),
            note(2, 1.0, 2.0, 64),
            note(3, 3.0, 1.5, 55),
        ],
        ..LaneDesc::default()
    };
    let synth = LaneDesc {
        source: LaneSourceDesc::Synth,
        notes: vec![
            note(1, 0.0, 1.0, 60),
            note(2, 1.0, 1.0, 64),
            NoteDesc {
                slide: true,
                ..note(3, 1.5, 0.5, 67)
            },
        ],
        connections: vec![ConnectionDesc {
            from: 1,
            to: 2,
            ..ConnectionDesc::default()
        }],
        ..LaneDesc::default()
    };
    let plugin = LaneDesc {
        source: LaneSourceDesc::Plugin { generator: 3 },
        notes: vec![
            note(1, 0.0, 1.0, 48),
            NoteDesc {
                slide: true,
                ..note(2, 0.5, 0.5, 55)
            },
            note(3, 2.0, 1.0, 50),
            note(4, 2.5, 1.0, 53),
        ],
        connections: vec![ConnectionDesc {
            from: 3,
            to: 4,
            ..ConnectionDesc::default()
        }],
        ..LaneDesc::default()
    };
    let mut mixer = vec![MixerChannelDesc::default(); 33];
    mixer[1].sends = vec![(2, send), (0, 1.0)];
    mixer[1].volume = volume;
    mixer[1].eq = EqParams {
        low_gain_db: 3.0,
        ..EqParams::default()
    };
    let pattern = PatternDesc {
        length_steps: 16,
        lanes: vec![sampler, mono, synth, plugin],
        mixer,
        ..PatternDesc::default()
    };
    let desc = PatternSetDesc {
        patterns: vec![pattern.clone(), pattern],
    };
    PatternSetSnapshot::build(&desc, &BuildOptions::default()).0
}

#[test]
fn guard_is_installed() {
    assert!(hyperion_testkit::rt::guard_installed());
}

#[test]
fn render_calls_never_allocate() {
    let set = set();
    // Fader and send level edits arrive as new sets between calls: the steps ramp.
    let edited = set_with(0.5, 0.25);
    let tempo = TempoMap::constant(SR, 180.0, TimeSignature::COMMON);
    let clip = |clip_id: u64, pattern: u8, start: f64, length: f64, offset: f64| PatternClipRef {
        clip_id,
        pattern,
        start_beats: start,
        length_beats: length,
        source_offset_beats: offset,
        gain: 1.0,
        muted: false,
    };
    let clips = [
        clip(1, 0, 0.0, 12.0, 0.0),
        clip(2, 1, 1.0, 6.0, 0.5),
        clip(3, 0, 2.0, 3.0, 1.25),
    ];
    let mut player = PatternPlayer::new(SR, 256);
    let mut buf = AudioBuffer::new(2, 1024);
    let mut midi = EventBuffer::with_capacity(4096);
    let sizes = [256usize, 1, 100, 255, 1024, 7];

    // Song mode, including a seek into sounding notes and calls longer than the block size.
    let mut pos = 0i64;
    for call in 0..600 {
        let n = sizes[call % sizes.len()];
        let seek = call == 0 || call == 300;
        if call == 300 {
            pos = 70_000;
        }
        midi.clear();
        let mut view = buf.view_mut();
        let mut out = view.slice_mut(0..n);
        let playing = if call % 3 == 0 { &edited } else { &set };
        assert_rt_safe(|| {
            player.render_clips(
                playing, &clips, pos, n, seek, true, &tempo, &mut out, &mut midi,
            );
        });
        pos += i64::try_from(n).unwrap();
    }
    assert!(player.active_voices() > 0);

    // Transport stop: voices ring out, held notes end.
    for _ in 0..4 {
        midi.clear();
        let mut view = buf.view_mut();
        let mut out = view.slice_mut(0..256);
        assert_rt_safe(|| {
            player.render_clips(
                &set, &clips, pos, 256, false, false, &tempo, &mut out, &mut midi,
            );
        });
    }
    assert_rt_safe(|| player.stop());

    // Pattern mode with a selection loop.
    let range = Some(PatternLoop {
        start_beats: 0.5,
        end_beats: 3.5,
    });
    let mut cursor = 0i64;
    for call in 0..400 {
        let n = sizes[call % sizes.len()];
        midi.clear();
        let mut view = buf.view_mut();
        let mut out = view.slice_mut(0..n);
        cursor = assert_rt_safe(|| {
            player.render_pattern(
                &set,
                0,
                range,
                cursor,
                n,
                call == 0,
                true,
                &tempo,
                &mut out,
                &mut midi,
            )
        });
    }
    assert!(player.held_midi_notes() > 0 || player.active_voices() > 0);
    assert_rt_safe(|| player.reset());
    assert_eq!(player.active_voices(), 0);
    assert_eq!(player.held_midi_notes(), 0);
    let stats = player.stats();
    assert_eq!(
        stats.events_dropped + stats.midi_dropped + stats.voices_dropped,
        0,
        "{stats:?}"
    );
}

/// A hosted lane instrument for the allocation test: a constant level while a note is held.
struct Gate {
    held: u32,
}

impl hyperion_core::Processor for Gate {
    fn prepare(
        &mut self,
        _info: &hyperion_core::PrepareInfo,
    ) -> Result<(), hyperion_core::ProcessorError> {
        Ok(())
    }

    fn process(
        &mut self,
        ctx: &mut hyperion_core::ProcessContext<'_, '_>,
    ) -> hyperion_core::ProcessStatus {
        for event in ctx.events_in {
            match event.body {
                hyperion_core::EventBody::NoteOn { .. } => self.held += 1,
                hyperion_core::EventBody::NoteOff { .. } => self.held = self.held.saturating_sub(1),
                _ => {}
            }
        }
        if self.held > 0 {
            ctx.main.fill(0.1);
        }
        hyperion_core::ProcessStatus::Continue
    }
}

#[test]
fn hosted_lane_instruments_render_without_allocating() {
    let set = set();
    let tempo = TempoMap::constant(SR, 180.0, TimeSignature::COMMON);
    let clips = [PatternClipRef {
        clip_id: 1,
        pattern: 0,
        start_beats: 0.0,
        length_beats: 12.0,
        source_offset_beats: 0.0,
        gain: 1.0,
        muted: false,
    }];
    let mut player = PatternPlayer::new(SR, 256);
    // Generator 3 is the plug-in lane of the test set; its glide sends MPE, adapted here for
    // a single-channel instrument with an "MPE" switch (the full translation path).
    let mut hosts = [hyperion_engine::pattern::LaneHost::new(
        hyperion_engine::session::InsertId(1),
        3,
        Some(Box::new(Gate { held: 0 })),
        1.0,
        SR,
        256,
    )
    .with_mpe(Some(hyperion_engine::session::MpeSlotDesc {
        hears_rpn: false,
        per_note: false,
        bend_range_semitones: 2.0,
        mpe_switch: Some(hyperion_core::ParamId(7)),
        native_tuning: false,
    }))];
    let transport = hyperion_core::TransportInfo::default();
    let mut buf = AudioBuffer::new(2, 1024);
    let mut midi = EventBuffer::with_capacity(4096);
    let sizes = [256usize, 1, 100, 255, 1024, 7];
    let mut pos = 0i64;
    let mut forwarded = 0usize;
    for call in 0..400 {
        let n = sizes[call % sizes.len()];
        midi.clear();
        let mut view = buf.view_mut();
        let mut out = view.slice_mut(0..n);
        assert_rt_safe(|| {
            player.render_clips_hosted(
                &set,
                &clips,
                pos,
                n,
                call == 0,
                true,
                &tempo,
                &mut out,
                &mut midi,
                &mut hosts,
                &transport,
            );
        });
        forwarded += midi.as_slice().iter().filter(|e| e.port == 3).count();
        pos += i64::try_from(n).unwrap();
    }
    // The hosted lane's MIDI stays inside the player.
    assert_eq!(forwarded, 0);
    assert!(hosts[0].is_running());
}
