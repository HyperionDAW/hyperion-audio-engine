//! The whole callback path runs under the testkit allocation guard: transport commands, tempo
//! maps, session swaps, live track changes, clips, MIDI, automation, sends, inserts and the
//! attached recorder (capture of every segment while armed and recording) and the preview voice.
//! A second test runs the Clip Stage session player (launches, scenes, follow actions, player
//! swaps) on a rolling transport.
//! Another runs the live loopers (an audio loop and a MIDI loop: first pass, overdubs, undo,
//! redo, stop, clear and arming again).

#![allow(clippy::expect_used, reason = "test helpers")]

use crate::support;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, TimeSignature};
use hyperion_engine::plan::{PlanConfig, TrackChange};
use hyperion_engine::protocol::Command;
use hyperion_engine::record::{AudioArm, InputChannels, RecorderConfig, recorder};
use hyperion_engine::session::TrackId;
use hyperion_engine::tempo::{TempoPoint, TempoShape};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{
    AuditionParams, AuditionSource, Engine, EngineConfig, SessionCompiler, TempoMap,
};
use hyperion_graph::ParallelConfig;
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};
use hyperion_testkit::rt::{assert_rt_safe, assert_rt_safe_on_pool};

/// An input chain effect: adds 0.1 and reports `latency` frames, delaying by as many (its ring
/// is allocated in `prepare`).
struct LatentLift {
    ring: Vec<[f32; 2]>,
    latency: usize,
    write: usize,
}

impl LatentLift {
    fn new(latency: usize) -> Self {
        Self {
            ring: Vec::new(),
            latency,
            write: 0,
        }
    }
}

impl hyperion_core::Processor for LatentLift {
    fn prepare(
        &mut self,
        _info: &hyperion_core::PrepareInfo,
    ) -> Result<(), hyperion_core::ProcessorError> {
        self.ring = vec![[0.0; 2]; self.latency.max(1)];
        Ok(())
    }

    fn process(
        &mut self,
        ctx: &mut hyperion_core::ProcessContext<'_, '_>,
    ) -> hyperion_core::ProcessStatus {
        let channels = ctx.main.num_channels().min(2);
        for i in 0..ctx.main.frames() {
            for ch in 0..channels {
                let sample = &mut ctx.main.channel_mut(ch)[i];
                *sample = core::mem::replace(&mut self.ring[self.write][ch], *sample + 0.1);
            }
            self.write = (self.write + 1) % self.ring.len();
        }
        hyperion_core::ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        u32::try_from(self.latency).unwrap_or(u32::MAX)
    }
}

/// Lets the plans of `compiler` run on `workers` helper threads of a pool that no other test
/// uses. `None` for 0 workers: the plans run on the calling thread only.
#[allow(clippy::unwrap_used, reason = "test helper")]
fn own_pool(
    compiler: &mut SessionCompiler,
    config: &PlanConfig,
    workers: usize,
) -> Option<std::sync::Arc<RtWorkerPool>> {
    let pool = (workers > 0).then(|| {
        std::sync::Arc::new(
            RtWorkerPool::new(RtWorkerPoolConfig {
                workers,
                name: "rt-safety".to_owned(),
                ..RtWorkerPoolConfig::default()
            })
            .unwrap(),
        )
    });
    compiler.set_worker_pool(
        pool.clone().map(|pool| pool as _),
        ParallelConfig::new(config.sample_rate),
    );
    pool
}

/// The helper threads of the runs with workers: as many as the engine starts on this machine,
/// at least 1.
fn helpers() -> usize {
    hyperion_engine::workers::default_workers().max(1)
}

/// The run used the helper threads of `pool` (if it has one), so the guard saw parallel blocks.
fn assert_pool_ran(pool: Option<&RtWorkerPool>) {
    if let Some(pool) = pool {
        assert!(pool.telemetry().runs > 0, "no block ran on the pool");
    }
}

#[test]
fn guard_is_installed() {
    assert!(hyperion_testkit::rt::guard_installed());
}

#[test]
fn process_block_never_allocates() {
    run_blocks(0);
}

/// The same with helper threads: at the end of a run the audio thread may park until they are
/// done, and nothing else.
#[test]
fn process_block_never_allocates_with_workers() {
    run_blocks(helpers());
}

#[allow(clippy::unwrap_used, reason = "test helper")]
fn run_blocks(workers: usize) {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let dir = std::env::temp_dir().join(format!(
        "hyperion-engine-rt-{}-{workers}",
        std::process::id()
    ));
    let (rt, mut recorder_handle) = recorder(RecorderConfig::new(48_000.0)).unwrap();
    assert!(engine.set_recorder(Some(rt)).is_none());
    recorder_handle
        .arm_audio(
            TrackId(10),
            AudioArm {
                input: InputChannels::Stereo(0, 1),
                directory: dir.clone(),
                name: "rt".to_owned(),
            },
        )
        .unwrap();
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let pool = own_pool(&mut compiler, &config, workers);
    let mut desc = support::session(6, 2);
    // Every third note of the first instrument's clip has an expression-map articulation: key
    // switch, controller and program change ahead of the note, on another channel.
    if let Some(clip) = desc
        .tracks
        .iter_mut()
        .find(|t| t.kind == hyperion_engine::session::TrackKind::Instrument)
        .and_then(|t| t.midi_clips.first_mut())
    {
        use hyperion_engine::midi_clip::{ArticulationAction, ArticulationDesc};
        clip.articulations.push(ArticulationDesc {
            channel: Some(2),
            velocity_factor: 0.8,
            actions: vec![
                ArticulationAction::KeySwitch {
                    key: 24,
                    velocity: 100,
                },
                ArticulationAction::Controller {
                    number: 32,
                    value: 3,
                },
                ArticulationAction::Program { program: 4 },
            ],
        });
        for note in clip.notes.iter_mut().step_by(3) {
            note.articulation = Some(0);
        }
        // A legato voice handed from the first note to the second, and a portamento note.
        if let [first, second, third, ..] = clip.notes.as_mut_slice() {
            first.holds_voice = true;
            second.voice_key = Some(first.key);
            second.voice_offset = f32::from(second.key) - f32::from(first.key);
            third.portamento_beats = Some(0.25);
        }
    }
    // The last instrument hears MIDI channel 2 only: its clip's notes are filtered out. Two
    // effects behind it hear the track's MIDI too, one on channel 1, one on every channel; both
    // sleep on quiet input (one with smart idle, one that skips inactive input).
    if let Some(track) = desc
        .tracks
        .iter_mut()
        .rev()
        .find(|t| t.kind == hyperion_engine::session::TrackKind::Instrument)
    {
        if let Some(insert) = track.inserts.first_mut() {
            insert.midi_channel = 2;
        }
        for (id, channel) in [(9_101u64, 1u8), (9_102, 0)] {
            let mut effect = hyperion_engine::session::InsertDesc::new(
                hyperion_engine::session::InsertId(id),
                std::sync::Arc::new(|| Box::new(support::Offset(0.0))),
                hyperion_core::BusLayout::stereo_effect(),
            );
            effect.midi_channel = channel;
            effect.idle = hyperion_engine::session::IdleSkip {
                smart_idle: true,
                process_inactive_inputs: channel == 0,
            };
            track.inserts.push(effect);
        }
    }
    // Every instrument plays in a scale (microtuning), half of them through tuning
    // expressions.
    let scale =
        hyperion_midi::scale::TuningTable::from_texts("5\n5\n240.\n480.\n720.\n960.\n2/1\n", None)
            .map(std::sync::Arc::new)
            .expect("a scale");
    let instruments = desc
        .tracks
        .iter_mut()
        .filter(|t| t.kind == hyperion_engine::session::TrackKind::Instrument);
    for (i, track) in instruments.enumerate() {
        let Some(insert) = track.inserts.first().map(|insert| insert.id) else {
            continue;
        };
        track
            .tunings
            .push(hyperion_engine::session::InstrumentTuning {
                insert,
                table: std::sync::Arc::clone(&scale),
                delivery: if i % 2 == 0 {
                    hyperion_midi::retune::Delivery::NoteStart
                } else {
                    hyperion_midi::retune::Delivery::Expression
                },
            });
    }
    // A moving parameter lane for a clip chain's slot (legacy clip automation).
    let clip_lane = || {
        use hyperion_engine::automation::{AutomationLane, AutomationPoint};
        hyperion_engine::session::ParamLaneDesc {
            param: hyperion_core::ParamId(0),
            lane: AutomationLane::from_points([
                AutomationPoint::new(0.0, 0.0),
                AutomationPoint::new(8.0, 1.0),
            ]),
        }
    };
    // One clip plays through its own effect chain (levels and mix off their defaults), its
    // slot automated.
    if let Some(track) = desc.tracks.iter_mut().find(|t| !t.audio_clips.is_empty()) {
        let mut insert = hyperion_engine::session::InsertDesc::new(
            hyperion_engine::session::InsertId(9_001),
            std::sync::Arc::new(|| Box::new(support::Offset(0.01))),
            hyperion_core::BusLayout::stereo_effect(),
        );
        insert.param_lanes.push(clip_lane());
        track
            .clip_chains
            .push(hyperion_engine::session::ClipChainDesc {
                clip: 0,
                inserts: vec![insert],
                bypassed: false,
                mix: 0.5,
                input_gain: 0.9,
                output_gain: 1.1,
                slot_lanes: Vec::new(),
            });
    }
    // One MIDI clip plays its instrument through its own effect chain.
    if let Some(track) = desc.tracks.iter_mut().find(|t| !t.midi_clips.is_empty()) {
        let mut insert = hyperion_engine::session::InsertDesc::new(
            hyperion_engine::session::InsertId(9_002),
            std::sync::Arc::new(|| Box::new(support::Offset(0.01))),
            hyperion_core::BusLayout::stereo_effect(),
        );
        insert.param_lanes.push(clip_lane());
        track
            .midi_clip_chains
            .push(hyperion_engine::session::ClipChainDesc {
                clip: 0,
                inserts: vec![insert],
                bypassed: false,
                mix: 0.5,
                input_gain: 0.9,
                output_gain: 1.1,
                slot_lanes: Vec::new(),
            });
    }
    // The same track's MIDI goes through a MIDI FX chain (arpeggiator, then chord).
    let (mut fx_chain, fx_processor) = hyperion_midi::midifx::MidiFxChain::new();
    fx_chain.set_type(0, hyperion_midi::midifx::UnitType::Arpeggiator);
    fx_chain.set_type(1, hyperion_midi::midifx::UnitType::Chord);
    if let Some(track) = desc.tracks.iter_mut().find(|t| !t.midi_clips.is_empty()) {
        track.midi_fx = Some(hyperion_engine::session::MidiFxInstance::new(fx_processor));
    }
    // An audio track taps an auxiliary output of that instrument (it has none: the tap node and
    // the source track's publishing run with silence).
    let instrument = desc
        .tracks
        .iter()
        .find(|t| !t.midi_clips.is_empty())
        .map(|t| t.id);
    if let (Some(source), Some(track)) = (
        instrument,
        desc.tracks.iter_mut().find(|t| !t.audio_clips.is_empty()),
    ) {
        track.aux_output_tap = Some(hyperion_engine::session::AuxOutputTap { source, bus: 1 });
    }
    // Every clip track sends into a cue mix that shares the main outputs.
    for track in desc.tracks.iter_mut().filter(|t| !t.audio_clips.is_empty()) {
        track.cue_sends.push(hyperion_engine::session::CueSendDesc {
            mix: 0,
            level: 0.5,
            pan: -0.3,
            pre_fader: track.id.0 % 2 == 0,
        });
    }
    // The first insert of every clip track has an automated slot mix and switch: the mix moves
    // and the insert goes off and comes back within the first blocks.
    for track in desc.tracks.iter_mut().filter(|t| !t.audio_clips.is_empty()) {
        use hyperion_engine::automation::{AutomationLane, AutomationPoint, CurveShape};
        let Some(insert) = track.inserts.first().map(|i| i.id) else {
            continue;
        };
        let switch = [(0.0, 1.0), (0.02, 0.0), (0.05, 1.0), (0.1, 0.0), (0.2, 1.0)];
        track
            .insert_slot_lanes
            .push(hyperion_engine::session::InsertSlotLanesDesc {
                insert,
                mix: Some(AutomationLane::from_points([
                    AutomationPoint::new(0.0, 0.2),
                    AutomationPoint::new(1.0, 0.9),
                ])),
                enabled: Some(AutomationLane::from_points(switch.iter().map(
                    |(beat, value)| AutomationPoint {
                        beat: *beat,
                        value: *value,
                        curve: 0.0,
                        shape: CurveShape::Step,
                    },
                ))),
            });
    }
    // One clip is stretched (pitch-locked) and looped: a session build hands it a stretched
    // source and the parameters that play it by direct copy.
    if let Some(track) = desc.tracks.iter_mut().find(|t| !t.audio_clips.is_empty()) {
        use hyperion_engine::clip::{AudioClipParams, SourceInfo};
        use hyperion_engine::clip_stretch::{ClipStretchParams, StretchPlan, StretchedClipSource};
        let mut buffer = AudioBuffer::new(2, 48_000);
        for ch in 0..2 {
            let mut x = 0.0f32;
            for s in buffer.channel_mut(ch).iter_mut() {
                *s = x.sin() * 0.2;
                x += 0.01;
            }
        }
        let params = AudioClipParams {
            length_beats: 8.0,
            ..AudioClipParams::default()
        };
        let stretch = ClipStretchParams {
            use_time_stretch: true,
            loop_enabled: true,
            loop_start: 0.25,
            loop_end: 0.5,
            loop_crossfade: 0.1,
            ..ClipStretchParams::default()
        };
        let info = SourceInfo {
            sample_rate: 48_000.0,
            channels: 2,
            frames: 48_000,
        };
        let plan = StretchPlan::resolve(&params, &stretch, &info, 120.0, 48_000.0, false);
        assert!(plan.pitch_locked && plan.map.looping);
        let length = u64::try_from(support::tempo().beat_span_to_samples(0.0, 8.0)).unwrap();
        let source = StretchedClipSource::new(
            std::sync::Arc::new(buffer),
            [].into(),
            plan,
            length,
            48_000.0,
        );
        track
            .audio_clips
            .push(hyperion_engine::session::AudioClipDesc {
                params: StretchedClipSource::playback_params(&params),
                source: std::sync::Arc::new(source),
            });
    }
    desc.cue_mixes = vec![hyperion_engine::session::CueMixDesc {
        enabled: true,
        out_left: Some(0),
        out_right: Some(1),
        ..hyperion_engine::session::CueMixDesc::default()
    }];
    // The same audio track monitors the device input, behind an input mixer strip.
    if let Some(track) = desc.tracks.iter_mut().find(|t| !t.audio_clips.is_empty()) {
        track.input_monitor = Some(hyperion_engine::session::InputMonitor {
            left: 0,
            right: Some(1),
        });
    }
    // Its chain: a latent slot at half mix and one that is off (switched live below).
    let slots = vec![
        hyperion_engine::input::InputChainSlot {
            mix: Some(0.5),
            ..hyperion_engine::input::InputChainSlot::new(0, Box::new(LatentLift::new(32)))
        },
        hyperion_engine::input::InputChainSlot {
            enabled: false,
            ..hyperion_engine::input::InputChainSlot::new(1, Box::new(LatentLift::new(7)))
        },
    ];
    let (input_strips, _input_meters) = hyperion_engine::input::input_mixer_with_chains(
        &[hyperion_engine::input::InputStripDesc {
            gain: 0.5,
            balance: 0.25,
            ..hyperion_engine::input::InputStripDesc::stereo(1, 0, 1)
        }],
        vec![hyperion_engine::input::InputChain {
            strip: 1,
            slots,
            mix: 0.75,
            input_gain: 1.0,
            output_gain: 1.0,
        }],
        2,
        48_000.0,
        256,
    )
    .unwrap();
    handle
        .send(Command::SetInputMixer(Some(input_strips)))
        .unwrap();
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();

    let mut out = AudioBuffer::new(2, 1024);
    let mut input = AudioBuffer::new(2, 1024);
    let preview =
        std::sync::Arc::new(AuditionSource::new(vec![vec![0.1; 3_000]], 44_100.0).unwrap());
    input.view_mut().fill(0.25);
    let sizes = [1u32, 7, 32, 64, 127, 256, 512, 1000, 1024];
    let volumes = [0.0f32, 0.3, 0.7, 1.0, 0.5];
    handle.transport(TransportCommand::Play).unwrap();
    let mut live = handle.take_live_midi_sender().unwrap();
    for (block, round) in (0..300usize).enumerate() {
        // Live MIDI for the instrument track: a key down or up every few blocks.
        if let (Some(track), true) = (instrument, round % 4 == 0) {
            let body = if round % 8 == 0 {
                hyperion_core::EventBody::NoteOn {
                    channel: 0,
                    key: 72,
                    velocity: 0.8,
                    note_id: -1,
                    tuning: 0.0,
                }
            } else {
                hyperion_core::EventBody::NoteOff {
                    channel: 0,
                    key: 72,
                    velocity: 0.0,
                    note_id: -1,
                }
            };
            let event = hyperion_engine::LiveMidiEvent {
                track,
                body,
                host_time_ns: 0,
                port: 0,
            };
            live.send(event);
            // A strum queued ahead (carried over blocks of every size), cancelled now and then.
            let tag = u32::try_from(round % 3).unwrap();
            for step in 0..3u32 {
                live.send_delayed(event, step * 700 + 50, tag);
            }
            if round % 12 == 4 {
                live.cancel_delayed(track, tag);
            }
        }
        // Control side (may allocate): a few commands per round.
        if round % 10 == 0 {
            handle
                .transport(TransportCommand::SetLoop {
                    start_beats: 1.0,
                    end_beats: 1.5,
                })
                .unwrap();
            handle
                .transport(TransportCommand::SetLoopEnabled(round % 20 == 0))
                .unwrap();
            handle.transport(TransportCommand::SetCountIn(0.5)).unwrap();
            handle.transport(TransportCommand::SetRecord(true)).unwrap();
            handle
                .send(Command::SetInputStrip {
                    strip: 1,
                    change: hyperion_engine::input::InputStripChange::Gain(
                        volumes[round % volumes.len()],
                    ),
                })
                .unwrap();
            // The input chain's slots: a mix sweep and the second slot on and off.
            handle
                .send(Command::SetInputStrip {
                    strip: 1,
                    change: hyperion_engine::input::InputStripChange::SlotMix {
                        slot: 0,
                        amount: volumes[(round / 10) % volumes.len()].min(1.0),
                    },
                })
                .unwrap();
            handle
                .send(Command::SetInputStrip {
                    strip: 1,
                    change: hyperion_engine::input::InputStripChange::SlotEnabled {
                        slot: 1,
                        enabled: round % 20 == 0,
                    },
                })
                .unwrap();
            // A preview voice: started (replacing the one before), left to end or stopped.
            handle
                .start_audition(
                    std::sync::Arc::clone(&preview),
                    &AuditionParams {
                        generation: round as u64,
                        max_seconds: (round % 30 == 0).then_some(0.01),
                        ..AuditionParams::default()
                    },
                )
                .unwrap();
            if round % 40 == 0 {
                handle.stop_audition().unwrap();
            }
            // A buffer swap under the playing preview keeps its playhead.
            if round % 7 == 3 {
                handle
                    .swap_region_preview(
                        std::sync::Arc::clone(&preview),
                        &AuditionParams::default(),
                        &hyperion_engine::PreviewRegion {
                            looping: true,
                            ..hyperion_engine::PreviewRegion::default()
                        },
                    )
                    .unwrap();
            }
            handle
                .send(Command::SetTrack {
                    track: TrackId(10),
                    change: TrackChange::Volume(volumes[round % volumes.len()]),
                })
                .unwrap();
            handle
                .send(Command::SetTrack {
                    track: TrackId(11),
                    change: TrackChange::Solo(round % 30 == 0),
                })
                .unwrap();
            // Track 11's insert: reset now and then, out of the path and back (the session
            // edit below falls into a suspended stretch).
            let insert = hyperion_engine::session::InsertId(1);
            let change = match round / 10 % 6 {
                0 => TrackChange::InsertReset { insert },
                2 => TrackChange::InsertSuspend {
                    insert,
                    suspended: true,
                },
                5 => TrackChange::InsertSuspend {
                    insert,
                    suspended: false,
                },
                _ => TrackChange::AllNotesOff,
            };
            let track = match (change, instrument) {
                (TrackChange::AllNotesOff, Some(track)) => track,
                _ => TrackId(11),
            };
            handle.send(Command::SetTrack { track, change }).unwrap();
        }
        if round % 45 == 0 {
            handle.transport(TransportCommand::TogglePlay).unwrap();
        }
        if round % 25 == 0 {
            let bpm = 90.0 + 0.5 * f64::from(u32::try_from(round).unwrap());
            // Every other map has tempo changes: the stretched clip re-times per segment.
            let map = if round % 50 == 25 {
                TempoMap::build(
                    48_000.0,
                    bpm,
                    TimeSignature::COMMON,
                    &[
                        TempoPoint {
                            beat: 0.0,
                            bpm,
                            shape: TempoShape::Step,
                        },
                        TempoPoint {
                            beat: 1.0,
                            bpm: bpm * 1.5,
                            shape: TempoShape::Ramp,
                        },
                        TempoPoint {
                            beat: 3.0,
                            bpm: bpm * 0.75,
                            shape: TempoShape::Step,
                        },
                    ],
                    &[],
                )
            } else {
                TempoMap::constant(48_000.0, bpm, TimeSignature::COMMON)
            };
            handle.send(Command::SetTempoMap(Box::new(map))).unwrap();
            handle.send(Command::SetMasterGain(0.5)).unwrap();
            handle
                .send(Command::SetMasterMute(round % 50 == 0))
                .unwrap();
            handle
                .send(Command::SetMasterPan(if round % 50 == 0 {
                    0.0
                } else {
                    -0.5
                }))
                .unwrap();
        }
        if round % 40 == 5 {
            // Session edit: same ids (state carries over), more tracks each time.
            let mut desc = support::session(6 + round / 40, 2);
            // The MIDI clip is edited too (keys and lengths): its player carries the sounding
            // notes over to the new set on the audio thread.
            let step = u8::try_from(round / 40 % 3).unwrap();
            for track in desc.tracks.iter_mut() {
                for clip in &mut track.midi_clips {
                    for note in &mut clip.notes {
                        note.key += step;
                        note.length_beats = 0.4 + f64::from(step) * 0.05;
                    }
                }
            }
            let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
            handle.send_session(&mut compiler, plan).unwrap();
        }
        let frames = sizes[block % sizes.len()];
        assert_rt_safe_on_pool(pool.as_deref(), || {
            engine.run_device_block(
                frames,
                input.view(),
                out.view_mut(),
                StreamTime {
                    sample_position: 0,
                    host_time_ns: 0,
                    discontinuity: round % 50 == 0,
                },
            );
        });
        handle.poll();
        if round % 50 == 0 {
            let _ = recorder_handle.poll_finished_takes(&support::tempo());
        }
    }
    let _ = recorder_handle.shutdown(&support::tempo());
    let _ = std::fs::remove_dir_all(dir);
    assert_pool_ran(pool.as_deref());
}

/// A plan swap hands the delayed dry signal of a blending clip chain (the slot's and the
/// chain's, with a plug-in that reports latency) to the new plan on the audio thread.
#[test]
fn a_plan_swap_with_a_latent_blending_clip_chain_never_allocates() {
    run_plan_swaps(0);
}

/// The same with helper threads: at the end of a run the audio thread may park until they are
/// done, and nothing else.
#[test]
fn a_plan_swap_with_a_latent_blending_clip_chain_never_allocates_with_workers() {
    run_plan_swaps(helpers());
}

#[allow(clippy::unwrap_used, reason = "test helper")]
fn run_plan_swaps(workers: usize) {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let pool = own_pool(&mut compiler, &config, workers);
    let mut desc = support::session(6, 2);
    let track = desc
        .tracks
        .iter_mut()
        .find(|t| !t.audio_clips.is_empty())
        .unwrap();
    let mut insert = hyperion_engine::session::InsertDesc::new(
        hyperion_engine::session::InsertId(9_001),
        std::sync::Arc::new(|| Box::new(LatentLift::new(100))),
        hyperion_core::BusLayout::stereo_effect(),
    );
    insert.mix = 0.5;
    track
        .clip_chains
        .push(hyperion_engine::session::ClipChainDesc {
            clip: 0,
            inserts: vec![insert],
            bypassed: false,
            mix: 0.5,
            input_gain: 1.0,
            output_gain: 1.0,
            slot_lanes: Vec::new(),
        });
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();

    let input = AudioBuffer::new(2, 256);
    let mut out = AudioBuffer::new(2, 256);
    for round in 0..40 {
        if round % 5 == 2 {
            // The same session again: the running chain moves to the new plan in the block.
            let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
            handle.send_session(&mut compiler, plan).unwrap();
        }
        assert_rt_safe_on_pool(pool.as_deref(), || {
            engine.run_device_block(
                256,
                input.view(),
                out.view_mut(),
                StreamTime {
                    sample_position: 0,
                    host_time_ns: 0,
                    discontinuity: false,
                },
            );
        });
        handle.poll();
    }
    assert!(out.channel(0).iter().any(|s| s.abs() > 1.0e-4));
    assert_pool_ran(pool.as_deref());
}

#[test]
fn the_live_loopers_never_allocate() {
    use hyperion_engine::{LiveMidiEvent, LooperRequest, LooperSetup, LooperState};

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    // Track 10 is an audio track, track 11 an instrument track.
    let desc = support::session(1, 1);
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    let (audio, midi) = (TrackId(10), TrackId(11));
    // One-beat loops (24 000 frames at 120 bpm).
    let setup = |track: TrackId, midi: bool| LooperSetup {
        track,
        midi,
        bars: 1,
        beats_per_bar: 1,
        input: [0, 1],
        bpm: 120.0,
    };
    handle.looper_arm(&setup(audio, false)).unwrap();
    handle.looper_arm(&setup(midi, true)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let view = handle.looper_view();

    let mut input = AudioBuffer::new(2, 1024);
    for ch in 0..2 {
        for (i, s) in input.channel_mut(ch).iter_mut().enumerate() {
            *s = 0.1 + 0.001 * f32::from(u16::try_from(i).unwrap());
        }
    }
    let mut out = AudioBuffer::new(2, 1024);
    let sizes = [1u32, 7, 32, 64, 127, 256, 512, 1000, 1024];
    let (mut played, mut layered, mut read) = (false, false, 0usize);
    for round in 0..900usize {
        // Control side (may allocate).
        if round % 3 == 0 {
            let on = round % 6 == 0;
            let key = 60 + u8::try_from(round % 5).unwrap();
            let body = if on {
                hyperion_core::EventBody::NoteOn {
                    channel: 0,
                    key,
                    velocity: 0.7,
                    note_id: -1,
                    tuning: 0.0,
                }
            } else {
                hyperion_core::EventBody::NoteOff {
                    channel: 0,
                    key,
                    velocity: 0.0,
                    note_id: -1,
                }
            };
            let _ = sender.send(LiveMidiEvent {
                track: midi,
                body,
                host_time_ns: 0,
                port: 0,
            });
        }
        if round % 20 == 10 {
            let request = match round / 20 % 9 {
                0 | 4 => LooperRequest::Overdub,
                1 | 5 => LooperRequest::EndOverdub,
                2 => LooperRequest::Undo,
                3 => LooperRequest::Redo,
                6 => LooperRequest::Stop,
                7 => LooperRequest::Resume,
                _ => LooperRequest::Undo,
            };
            for track in [audio, midi] {
                handle.looper_request(track, request).unwrap();
            }
        }
        match round {
            400 => {
                let map = TempoMap::constant(48_000.0, 150.0, TimeSignature::COMMON);
                handle.send(Command::SetTempoMap(Box::new(map))).unwrap();
            }
            460 => {
                let map = TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON);
                handle.send(Command::SetTempoMap(Box::new(map))).unwrap();
            }
            520 => handle.transport(TransportCommand::Stop).unwrap(),
            540 => handle.transport(TransportCommand::Play).unwrap(),
            600 => {
                for track in [audio, midi] {
                    assert!(handle.looper_request(track, LooperRequest::Clear).unwrap());
                }
            }
            620 => {
                // Armed again after the clear.
                handle.looper_arm(&setup(audio, false)).unwrap();
                handle.looper_arm(&setup(midi, true)).unwrap();
            }
            700 => {
                // Armed over a running loop.
                handle.looper_arm(&setup(audio, false)).unwrap();
            }
            _ => {}
        }
        let frames = sizes[round % sizes.len()];
        assert_rt_safe(|| {
            engine.run_device_block(frames, input.view(), out.view_mut(), StreamTime::default());
        });
        handle.poll();
        for track in [audio, midi] {
            if let Some((_, status)) = view.of_track(track) {
                played |= status.state == LooperState::Playing;
                layered |= status.active_layers > 1;
            }
        }
        if round % 25 == 0 {
            read += usize::from(handle.looper_audio(audio).is_some());
            read += usize::from(handle.looper_notes(midi).is_some());
        }
    }
    assert!(played && layered, "played {played}, layered {layered}");
    assert!(read > 4, "finished loops read: {read}");
}

#[test]
fn the_clip_stage_never_allocates() {
    run_clip_stage(0);
}

/// The same with helper threads: at the end of a run the audio thread may park until they are
/// done, and nothing else.
#[test]
fn the_clip_stage_never_allocates_with_workers() {
    run_clip_stage(helpers());
}

#[allow(clippy::unwrap_used, reason = "test helper")]
fn run_clip_stage(workers: usize) {
    use hyperion_engine::stage::{
        FollowAction, FollowKind, LaunchMode, StageContentDesc, StageMaterial, StageNote,
        StageSlotDesc, StageSync,
    };
    use hyperion_engine::{StageRequest, StageRt, StageView};

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let pool = own_pool(&mut compiler, &config, workers);
    let desc = support::session(3, 1);
    let instrument = desc
        .tracks
        .iter()
        .find(|t| !t.midi_clips.is_empty())
        .map(|t| t.id);
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();

    // Short loops on an audio track and on the instrument track; every slot hands over to
    // another one after each loop.
    let view = StageView::new();
    let audio =
        std::sync::Arc::new(AuditionSource::new(vec![vec![0.2; 30_000]], 48_000.0).unwrap());
    let content = |scenes: i32| {
        let slot = |uid: u64, scene: i32, track: TrackId, material: StageMaterial| StageSlotDesc {
            uid,
            scene,
            track,
            loop_beats: 0.25,
            recorded_bpm: 120.0,
            follow: FollowAction {
                a: FollowKind::Other,
                b: FollowKind::Again,
                chance_a: 0.5,
                after_loops: 1,
            },
            launch_mode: if scene == 1 {
                LaunchMode::Toggle
            } else {
                LaunchMode::Trigger
            },
            quantize_beats: (scene != 2).then_some(0.25),
            material,
        };
        let mut slots = Vec::new();
        for scene in 0..scenes {
            let n = u64::try_from(scene).unwrap();
            slots.push(slot(
                100 + n,
                scene,
                TrackId(10),
                StageMaterial::Audio {
                    source: std::sync::Arc::clone(&audio),
                    offset_seconds: 0.0,
                    material_beats: 0.2,
                    gain: 0.5,
                },
            ));
            if let Some(track) = instrument {
                slots.push(slot(
                    200 + n,
                    scene,
                    track,
                    StageMaterial::Midi {
                        notes: vec![StageNote {
                            start: 0.0,
                            length: 0.5,
                            key: 60 + u8::try_from(scene).unwrap(),
                            velocity: 0.7,
                            channel: 0,
                        }],
                    },
                ));
            }
        }
        StageContentDesc {
            slots,
            quantize_beats: 0.5,
            ..StageContentDesc::default()
        }
    };
    let player = |scenes: i32| StageRt::new(&content(scenes), &view, 48_000.0, 256);
    handle.set_stage(player(3)).unwrap();
    handle.stage_request(StageRequest::Record(true)).unwrap();
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 1.0,
            end_beats: 2.5,
        })
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();

    let mut out = AudioBuffer::new(2, 1024);
    let sizes = [1u32, 7, 32, 64, 127, 256, 512, 1000, 1024];
    let mut launches = 0usize;
    for round in 0..400usize {
        // Control side (may allocate).
        if round % 10 == 0 {
            let request = match round / 10 % 5 {
                0 => StageRequest::LaunchScene {
                    scene: i32::try_from(round / 50 % 3).unwrap(),
                    sync: StageSync::Quantize,
                    exclusive: round % 100 == 0,
                },
                1 => StageRequest::Launch {
                    uid: 101,
                    sync: StageSync::LoopEnd,
                },
                2 => StageRequest::Launch {
                    uid: 200,
                    sync: StageSync::Beats(0.125),
                },
                3 => StageRequest::StopTrack(TrackId(10)),
                _ => StageRequest::Launch {
                    uid: 100,
                    sync: StageSync::Quantize,
                },
            };
            handle.stage_request(request).unwrap();
        }
        if round % 60 == 35 {
            // A new grid takes over what plays (some of its slots are gone).
            handle
                .set_stage(player(1 + i32::try_from(round / 60 % 3).unwrap()))
                .unwrap();
        }
        match round {
            120 => handle
                .transport(TransportCommand::SetLoopEnabled(true))
                .unwrap(),
            200 => handle.transport(TransportCommand::Stop).unwrap(),
            215 => handle.transport(TransportCommand::Play).unwrap(),
            260 => {
                let map = TempoMap::constant(48_000.0, 174.0, TimeSignature::COMMON);
                handle.send(Command::SetTempoMap(Box::new(map))).unwrap();
            }
            330 => handle.stage_request(StageRequest::StopAll).unwrap(),
            _ => {}
        }
        let frames = sizes[round % sizes.len()];
        assert_rt_safe_on_pool(pool.as_deref(), || {
            engine.run_device_block(
                frames,
                hyperion_core::AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        handle.poll();
        while view.pop_launch().is_some() {
            launches += 1;
        }
    }
    assert!(launches > 20, "the Clip Stage hardly played: {launches}");
    assert_pool_ran(pool.as_deref());
}

/// A pattern set with `lanes` sampler lanes in one choke group and a synth lane; every lane
/// plays on every second step, shifted by `shift` steps.
fn choke_set(
    lanes: usize,
    shift: u32,
) -> std::sync::Arc<hyperion_engine::pattern::PatternSetSnapshot> {
    grouped_set(lanes, shift, 1)
}

/// [`choke_set`] with the sampler lanes in choke group `group` (`0`: in none).
#[allow(clippy::unwrap_used, reason = "test helper")]
fn grouped_set(
    lanes: usize,
    shift: u32,
    group: u8,
) -> std::sync::Arc<hyperion_engine::pattern::PatternSetSnapshot> {
    use hyperion_engine::pattern::{
        BuildOptions, LaneDesc, LaneSourceDesc, LaneView, NoteDesc, NoteSource, PatternDesc,
        PatternSetDesc, PatternSetSnapshot, SampleData, SamplerParams,
    };
    let sample = std::sync::Arc::new(SampleData::new(vec![vec![0.25; 12_000]], 48_000.0));
    let notes = |offset: u32| -> Vec<NoteDesc> {
        (0..8u32)
            .map(|i| NoteDesc {
                id: i + 1,
                beat: f64::from((i * 2 + offset + shift) % 16) / 4.0,
                length: 0.5,
                midi: 60,
                ..NoteDesc::default()
            })
            .collect()
    };
    let mut all: Vec<LaneDesc> = (0..lanes)
        .map(|l| LaneDesc {
            source: LaneSourceDesc::Sample {
                data: std::sync::Arc::clone(&sample),
                params: SamplerParams::default(),
            },
            notes: notes(u32::try_from(l % 2).unwrap()),
            choke_group: group,
            ..LaneDesc::default()
        })
        .collect();
    // The first lane shows only its piano-roll notes: Song mode plays its filtered table.
    if let Some(first) = all.first_mut() {
        first.view = LaneView::Midi;
        for (i, note) in first.notes.iter_mut().enumerate() {
            if i % 2 == 1 {
                note.source = NoteSource::Step { index: -1 };
            }
        }
    }
    all.push(LaneDesc {
        source: LaneSourceDesc::Synth,
        notes: notes(0),
        ..LaneDesc::default()
    });
    let desc = PatternSetDesc {
        patterns: vec![PatternDesc {
            length_steps: 16,
            lanes: all,
            ..PatternDesc::default()
        }],
    };
    std::sync::Arc::new(PatternSetSnapshot::build(&desc, &BuildOptions::default()).0)
}

/// An engine that plays one pattern clip of `set` on an audio track.
#[allow(clippy::unwrap_used, reason = "test helper")]
fn pattern_engine(
    set: std::sync::Arc<hyperion_engine::pattern::PatternSetSnapshot>,
) -> (Engine, hyperion_engine::EngineHandle) {
    use hyperion_engine::session::{RouteDesc, SessionDesc, TrackDesc, TrackKind};
    let (engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut desc = SessionDesc::with_master();
    desc.patterns = Some(set);
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "Pattern");
    track
        .pattern_clips
        .push(hyperion_engine::pattern::PatternClipRef {
            clip_id: 1,
            pattern: 0,
            start_beats: 0.0,
            length_beats: 64.0,
            source_offset_beats: 0.0,
            gain: 1.0,
            muted: false,
        });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(0)));
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &desc,
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    (engine, handle)
}

#[test]
fn pattern_set_swaps_and_choke_groups_never_allocate() {
    let (mut engine, mut handle) = pattern_engine(choke_set(3, 0));
    // Built here, off the audio thread: the edits the pattern editor sends.
    let sets: Vec<_> = (0..4u32).map(|shift| choke_set(3, shift)).collect();
    let mut out = AudioBuffer::new(2, 1024);
    let sizes = [1u32, 7, 32, 64, 127, 256, 512, 1000, 1024];
    let mut heard = false;
    for round in 0..300usize {
        // Control side (may allocate and free: the old sets come back here).
        if round % 5 == 0 {
            let set = std::sync::Arc::clone(&sets[round / 5 % sets.len()]);
            handle.send_patterns(set).unwrap();
        }
        if round % 7 == 0 {
            // A preview note on the first lane, held for a few rounds.
            let body = if round % 14 == 0 {
                hyperion_core::EventBody::NoteOn {
                    channel: 0,
                    key: 64,
                    velocity: 0.8,
                    note_id: -1,
                    tuning: 0.0,
                }
            } else {
                hyperion_core::EventBody::NoteOff {
                    channel: 0,
                    key: 64,
                    velocity: 0.0,
                    note_id: -1,
                }
            };
            handle
                .send(Command::PatternLaneNote {
                    pattern: 0,
                    lane: 0,
                    body,
                })
                .unwrap();
        }
        if round % 35 == 0 {
            // Two swaps inside one block.
            handle
                .send_patterns(std::sync::Arc::clone(&sets[0]))
                .unwrap();
            handle
                .send_patterns(std::sync::Arc::clone(&sets[1]))
                .unwrap();
        }
        let frames = sizes[round % sizes.len()];
        assert_rt_safe(|| {
            engine.run_device_block(
                frames,
                hyperion_core::AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        heard |= out
            .channel(0)
            .iter()
            .take(frames as usize)
            .any(|s| s.abs() > 1e-4);
        handle.poll();
    }
    assert!(heard, "the pattern never played");
}

#[test]
#[ignore = "perf: block time of one choke group of 64 lanes (32 and 64 frame blocks); report, no limit"]
#[allow(clippy::print_stderr, reason = "the measurement is the output")]
fn perf_choke_group_of_64_lanes() {
    use hyperion_testkit::timing::{measure, percentile};
    for (lanes, group, label) in [
        (64usize, 1u8, "one group of 64 lanes"),
        (64, 0, "64 lanes in no group"),
        (0, 0, "no sampler lanes"),
    ] {
        for frames in [32u32, 64] {
            let (mut engine, mut handle) = pattern_engine(grouped_set(lanes, 0, group));
            let mut out = AudioBuffer::new(2, frames as usize);
            let samples = measure(4_000, || {
                engine.run_device_block(
                    frames,
                    hyperion_core::AudioView::empty(),
                    out.view_mut(),
                    StreamTime::default(),
                );
                handle.poll();
            });
            let us = |p: f64| percentile(&samples, p).map_or(0.0, |d| d.as_secs_f64() * 1e6);
            eprintln!(
                "{label}, {frames} frames ({} profile): p50 {:.1} us, p99 {:.1} us, max {:.1} us \
                 (block = {:.0} us of audio)",
                if cfg!(debug_assertions) {
                    "dev"
                } else {
                    "release"
                },
                us(50.0),
                us(99.0),
                us(100.0),
                f64::from(frames) / 48_000.0 * 1e6,
            );
        }
    }
}

/// 1.x: the prepared graph takes short device blocks in the 1.x
/// cycle (512, 1, 127, 512, 31) without allocating: a looping session with clips, instruments,
/// live notes, a half-mix latent insert and "All notes off" now and then.
#[test]
fn process_block_never_allocates_with_the_legacy_block_size_cycle() {
    run_legacy_block_sizes(0);
}

/// The same with helper threads: at the end of a run the audio thread may park until they are
/// done, and nothing else.
#[test]
fn process_block_never_allocates_with_the_legacy_block_size_cycle_with_workers() {
    run_legacy_block_sizes(helpers());
}

#[allow(clippy::unwrap_used, reason = "test helper")]
fn run_legacy_block_sizes(workers: usize) {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 512,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let pool = own_pool(&mut compiler, &config, workers);
    let mut desc = support::session(6, 2);
    let instrument = desc
        .tracks
        .iter()
        .find(|t| !t.midi_clips.is_empty())
        .map(|t| t.id)
        .unwrap();
    if let Some(track) = desc.tracks.iter_mut().find(|t| !t.audio_clips.is_empty()) {
        let mut insert = hyperion_engine::session::InsertDesc::new(
            hyperion_engine::session::InsertId(9_001),
            std::sync::Arc::new(|| Box::new(LatentLift::new(100))),
            hyperion_core::BusLayout::stereo_effect(),
        );
        insert.mix = 0.5;
        track.inserts.push(insert);
    }
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 1.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut live = handle.take_live_midi_sender().unwrap();
    let input = AudioBuffer::new(2, 512);
    let mut out = AudioBuffer::new(2, 512);
    let sizes = [512u32, 1, 127, 512, 31];
    for round in 0..250usize {
        if round % 6 == 0 {
            let body = if round % 12 == 0 {
                hyperion_core::EventBody::NoteOn {
                    channel: 0,
                    key: 72,
                    velocity: 0.8,
                    note_id: -1,
                    tuning: 0.0,
                }
            } else {
                hyperion_core::EventBody::NoteOff {
                    channel: 0,
                    key: 72,
                    velocity: 0.0,
                    note_id: -1,
                }
            };
            live.send(hyperion_engine::LiveMidiEvent {
                track: instrument,
                body,
                host_time_ns: 0,
                port: 0,
            });
        }
        if round % 50 == 25 {
            handle
                .send(Command::SetTrack {
                    track: instrument,
                    change: TrackChange::AllNotesOff,
                })
                .unwrap();
        }
        let frames = sizes[round % sizes.len()];
        assert_rt_safe_on_pool(pool.as_deref(), || {
            engine.run_device_block(frames, input.view(), out.view_mut(), StreamTime::default());
        });
        handle.poll();
    }
    assert_pool_ran(pool.as_deref());
}
