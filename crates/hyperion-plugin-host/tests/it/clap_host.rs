//! CLAP host integration tests against our own fixture module (`examples/hyperion_test_clap.rs`).
//! No third-party plugin is ever loaded.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    reason = "test code: exact expected values and small sizes"
)]

use crate::rig;

use std::path::Path;

use hyperion_core::event::scale;
use hyperion_core::{
    Event, EventBody, NoteExpression, ParamFlags, ParamId, PrepareInfo, ProcessMode, ProcessStatus,
    Tail, TimeSignature, TransportInfo,
};
use hyperion_plugin_host::clap::meta;
use hyperion_plugin_host::legacy::ClapParamSnapshot;
use hyperion_plugin_host::{
    ClapFormat, HostEvent, InstantiateConfig, PluginCategory, PluginDescriptor, PluginError,
    PluginFormat, PluginFormatKind, PluginInstance, PluginState,
};
use rig::{BLOCK, RATE, Rig, fixture, foreign_parent, native_parent, param, prepare, recorder};

// ---------------------------------------------------------------------------------------------
// Fixture names and ids (must match `examples/hyperion_test_clap.rs`)
// ---------------------------------------------------------------------------------------------

const MODULE: &str = "hyperion_test_clap";
/// How the crash fixture's fault appears in `PluginError::Crashed` messages.
const CRASH_FAULT: &str = if cfg!(windows) {
    "0xC0000005"
} else {
    "signal 11"
};
const GAIN: &str = "HyperION Test CLAP Gain";
const INSPECTOR: &str = "HyperION Test CLAP Inspector";
const INSPECTOR_MIDI: &str = "HyperION Test CLAP Inspector MIDI";
const CRASH: &str = "HyperION Test CLAP Crash";
const MULTI_OUT: &str = "HyperION Test CLAP Multi Out";
const SIDECHAIN: &str = "HyperION Test CLAP Sidechain";
/// What the Sidechain fixture adds of its key input (`SIDECHAIN_KEY_GAIN` in the fixture).
const SIDECHAIN_KEY_GAIN: f32 = 0.25;

const P_GAIN: u32 = 0;
const P_BYPASS: u32 = 1;
const P_MODE: u32 = 2;
const P_LATENCY: u32 = 3;
const P_TICKS: u32 = 4;
#[cfg(target_os = "linux")]
const P_FD_EVENTS: u32 = 5;
const P_VALUE: u32 = 0;
const P_STEPS: u32 = 1;
const ECHO: u32 = 10_000;
const CTX_TEMPO: u32 = 1000;
const CTX_BEATS: u32 = 1001;
const CTX_BAR_START: u32 = 1002;
const CTX_LOOP_START: u32 = 1003;
const CTX_LOOP_END: u32 = 1004;
const CTX_FLAGS: u32 = 1005;
const CTX_SIG_NUM: u32 = 1006;
const CTX_SIG_DEN: u32 = 1007;
const CTX_SECONDS: u32 = 1008;
const CTX_STEADY: u32 = 1009;
const CTX_FRAMES: u32 = 1010;
const CTX_BAR_NUMBER: u32 = 1011;
/// Range of the context parameters: normalized output values are `plain / CTX_SCALE`.
const CTX_SCALE: f64 = 1_048_576.0;
const MAX_LATENCY: f64 = 8192.0;

fn module() -> std::path::PathBuf {
    fixture(MODULE)
}

fn descriptors() -> Vec<PluginDescriptor> {
    ClapFormat::new().scan(&module()).unwrap()
}

fn find(list: &[PluginDescriptor], name: &str) -> PluginDescriptor {
    list.iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("{name} not in {list:?}"))
        .clone()
}

fn config() -> InstantiateConfig {
    InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    }
}

fn instantiate(name: &str) -> PluginInstance {
    ClapFormat::new()
        .instantiate(&find(&descriptors(), name), &config())
        .unwrap()
}

fn ctx_out(rig: &Rig, id: u32) -> f64 {
    rig.param_out(id) * CTX_SCALE
}

// ---------------------------------------------------------------------------------------------
// Module loading, descriptors and the legacy catalogue
// ---------------------------------------------------------------------------------------------

#[test]
fn factory_lists_every_plugin_with_trimmed_info() {
    let list = descriptors();
    let mut names: Vec<_> = list.iter().map(|d| d.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [CRASH, GAIN, INSPECTOR, INSPECTOR_MIDI, MULTI_OUT, SIDECHAIN]
    );

    let gain = find(&list, GAIN);
    assert_eq!(gain.format, PluginFormatKind::Clap);
    assert_eq!(gain.id, "com.hyperiondaw.test.gain");
    assert_eq!(gain.vendor, "HyperION Test");
    assert_eq!(gain.version, "1.2.3");
    assert_eq!(gain.category, PluginCategory::Effect);
    assert_eq!(gain.sub_categories, ["Fx"]);
    assert!(gain.has_editor);
    assert!(
        gain.sdk_version.starts_with("CLAP 1."),
        "{}",
        gain.sdk_version
    );
    assert_eq!(gain.layout.inputs.len(), 1);
    assert_eq!(
        gain.layout.inputs[0].name, "Input 1",
        "empty port names get legacy names"
    );
    assert_eq!(gain.layout.outputs[0].name, "Main Out");
    assert_eq!(gain.layout.main_channels(), 2);

    let inspector = find(&list, INSPECTOR);
    assert_eq!(inspector.category, PluginCategory::Instrument);
    assert!(inspector.layout.inputs.is_empty());
    assert_eq!(inspector.layout.outputs[0].name, "Synth Out");
    assert!(!inspector.has_editor);

    // Installed modules carry the `.clap` extension (a file outside macOS).
    let format = ClapFormat::new();
    assert!(!format.is_plugin_path(&module()));
    if !cfg!(target_os = "macos") {
        let installed = rig::scratch("clap_factory").join("HyperionTest.clap");
        rig::copy_fresh(&module(), &installed);
        assert!(format.is_plugin_path(&installed));
        assert_eq!(format.scan(&installed).unwrap().len(), 6);
    }
    assert!(matches!(
        format.scan(Path::new("Z:/missing/plugin.clap")),
        Err(PluginError::LoadFailed(_))
    ));
    let mut unknown = gain.clone();
    unknown.id = "com.hyperiondaw.test.unknown".into();
    assert!(format.instantiate(&unknown, &config()).is_err());
}

#[test]
fn legacy_descriptions_follow_the_legacy_scanner() {
    let format = ClapFormat::new();
    let path = module();
    let types = format.catalogue_entries(&path).unwrap();
    assert_eq!(types.len(), 6);
    let absolute = std::path::absolute(&path).unwrap();
    for d in &types {
        assert_eq!(d.format, "CLAP");
        assert_eq!(d.vendor, "HyperION Test");
        assert_eq!(Path::new(&d.location), absolute);
        assert!(d.shell, "several plugins in one module");
        assert!(!d.ara);
        assert_eq!(d.class_uid, d.older_uid);
        assert!(d.file_time_ms > 0 && d.scanned_ms > 0);
        assert!(
            d.slot_identifier()
                .starts_with(&format!("CLAP-{}-", d.name))
        );
    }
    let entry = |name: &str| types.iter().find(|d| d.name == name).unwrap().clone();
    let gain = entry(GAIN);
    assert_eq!(gain.class_uid, meta::unique_id("com.hyperiondaw.test.gain"));
    assert_eq!(gain.display_name, "Gain stage for host tests");
    assert_eq!(gain.version, "1.2.3");
    assert_eq!(gain.category, "Fx");
    assert!(!gain.instrument);
    assert_eq!((gain.inputs, gain.outputs), (2, 2));
    let inspector = entry(INSPECTOR);
    assert!(inspector.instrument);
    assert!(
        inspector.category.starts_with("Instrument"),
        "{}",
        inspector.category
    );
    assert_eq!((inspector.inputs, inspector.outputs), (0, 2));
    assert_eq!(
        entry(CRASH).display_name,
        CRASH,
        "empty description: the name"
    );

    // Catalogue entries resolve back to their plugin: by id hash, else by name.
    let resolved = format.descriptor_for_legacy(&gain).unwrap();
    assert_eq!(resolved.id, "com.hyperiondaw.test.gain");
    let mut renamed = inspector.clone();
    renamed.class_uid = 1;
    renamed.older_uid = 2;
    assert_eq!(
        format.descriptor_for_legacy(&renamed).unwrap().id,
        "com.hyperiondaw.test.inspector"
    );
    let mut lost = inspector;
    lost.class_uid = 1;
    lost.older_uid = 2;
    lost.name = "Nobody".into();
    assert!(matches!(
        format.descriptor_for_legacy(&lost),
        Err(PluginError::NotFound(_))
    ));
}

#[test]
fn requested_layouts_must_match_the_ports() {
    let format = ClapFormat::new();
    let gain = find(&descriptors(), GAIN);
    let mut config = config();
    config.layout = Some(gain.layout.clone());
    assert!(format.instantiate(&gain, &config).is_ok());
    config.layout = Some(hyperion_core::BusLayout::stereo_effect_with_sidechain());
    assert!(matches!(
        format.instantiate(&gain, &config),
        Err(PluginError::Rejected(_))
    ));
}

// ---------------------------------------------------------------------------------------------
// Processing
// ---------------------------------------------------------------------------------------------

#[test]
fn automation_points_land_on_their_sample_offsets() {
    let mut instance = instantiate(GAIN);
    let events = recorder(&mut instance);
    let layout = prepare(&mut instance);
    // The host's idle rule reads the tail right after prepare, before any block.
    assert_eq!(instance.processor.tail(), Tail::Frames(1000));
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    let status = rig.run(
        instance.processor.as_mut(),
        BLOCK,
        &[param(16, P_GAIN, 0.5), param(48, P_GAIN, 0.25)],
    );
    assert_eq!(status, ProcessStatus::Continue);
    for c in 0..2 {
        let out = rig.main.channel(c);
        assert!(out[..16].iter().all(|&s| s == 1.0), "{out:?}");
        assert!(out[16..48].iter().all(|&s| s == 0.5), "{out:?}");
        assert!(out[48..].iter().all(|&s| s == 0.25), "{out:?}");
    }
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(
        rig.main.channel(1).iter().all(|&s| s == 0.25),
        "value persists"
    );
    assert_eq!(instance.processor.tail(), Tail::Frames(1000));

    // The controller cache follows the automation, without a host event.
    instance.controller.idle();
    assert_eq!(instance.controller.param_value(ParamId(P_GAIN)), 0.25);
    assert!(
        !events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::ParamChanged(ParamId(P_GAIN), _))),
        "{:?}",
        events.borrow()
    );
}

#[test]
fn parameters_cookies_echoes_and_gestures() {
    let mut instance = instantiate(INSPECTOR);
    let layout = prepare(&mut instance);
    let events = recorder(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(
        instance.processor.as_mut(),
        32,
        &[
            param(3, P_VALUE, 0.1),
            param(10, P_VALUE, 0.3),
            param(20, P_STEPS, 0.35),
            param(31, 777, 0.9),
        ],
    );
    // Values reach the plugin with the cookie it gave (it only echoes matching cookies).
    assert_eq!(rig.params_out(ECHO + P_VALUE), [(3, 0.1), (10, 0.3)]);
    // Stepped: 0.35 of 0..=10 is 3.5, rounded to 4.
    assert_eq!(rig.params_out(ECHO + P_STEPS), [(20, 0.4)]);
    // The plugin moved its own parameter inside a gesture.
    assert_eq!(rig.params_out(P_VALUE), [(20, 0.4)]);
    assert_eq!(ctx_out(&rig, CTX_FRAMES), 32.0);

    instance.controller.idle();
    let got = events.borrow().clone();
    let at = |e: &HostEvent| got.iter().position(|g| g == e).unwrap_or(usize::MAX);
    let begin = at(&HostEvent::GestureBegin(ParamId(P_VALUE)));
    let change = at(&HostEvent::ParamChanged(ParamId(P_VALUE), 0.4));
    let end = at(&HostEvent::GestureEnd(ParamId(P_VALUE)));
    assert!(begin < change && change < end && end < got.len(), "{got:?}");
    // The plugin reported the stepped value the host wrote back on the same parameter (4 of
    // 0..=10, not the 0.35 written): an echo of the host's write, never reported.
    assert!(!rig.params_out(P_STEPS).is_empty(), "the plugin echoed");
    assert!(
        !got.iter()
            .any(|e| matches!(e, HostEvent::ParamChanged(ParamId(P_STEPS), _))),
        "{got:?}"
    );
    // Folded for the application by the controller itself: the plugin's move inside its own
    // gesture is the editor's; the echo is not reported.
    let mut seen = Vec::new();
    instance
        .controller
        .drain_param_notices(&mut |n| seen.push(n));
    // The gesture notices bracket the move, in stream order.
    let at = |n: hyperion_plugin_host::ParamNotice| {
        seen.iter().position(|s| *s == n).unwrap_or(usize::MAX)
    };
    let begin = at(hyperion_plugin_host::ParamNotice::GestureBegin {
        id: ParamId(P_VALUE),
    });
    let change = at(hyperion_plugin_host::ParamNotice::Changed {
        id: ParamId(P_VALUE),
        value: 0.4,
        origin: hyperion_plugin_host::ParamChangeOrigin::Editor,
    });
    let end = at(hyperion_plugin_host::ParamNotice::GestureEnd {
        id: ParamId(P_VALUE),
    });
    assert!(
        begin < change && change < end && end < seen.len(),
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|n| matches!(
            n,
            hyperion_plugin_host::ParamNotice::Changed {
                id: ParamId(P_STEPS),
                ..
            }
        )),
        "{seen:?}"
    );
    assert_eq!(instance.controller.param_value(ParamId(P_VALUE)), 0.4);
    assert!(matches!(
        instance.controller.set_param_value(ParamId(777), 0.5),
        Err(PluginError::NotFound(_))
    ));
}

/// A stepped parameter the host writes block after block (modulation) is never
/// reported as the plug-in's change, although the plug-in reports its quantised value back.
/// The controller's own notices do not depend on the handler: halfway, the handler is replaced
/// by a no-op, as an editor container leaves it when its editor closes.
#[test]
fn host_written_stepped_values_are_not_reported_back() {
    let mut instance = instantiate(INSPECTOR);
    let layout = prepare(&mut instance);
    let events = recorder(&mut instance);
    let mut rig = Rig::new(&layout);
    for block in 0..8u32 {
        if block == 4 {
            instance
                .controller
                .set_host_event_handler(Box::new(|_: HostEvent| {}));
        }
        let value = 0.31 + f64::from(block) * 0.01;
        rig.run(instance.processor.as_mut(), 32, &[param(0, P_STEPS, value)]);
        assert!(!rig.params_out(P_STEPS).is_empty(), "the plugin echoed");
        instance.controller.idle();
        for e in events.borrow_mut().drain(..) {
            assert!(
                !matches!(e, HostEvent::ParamChanged(ParamId(P_STEPS), _)),
                "block {block}: {e:?}"
            );
        }
        let mut seen = Vec::new();
        instance
            .controller
            .drain_param_notices(&mut |n| seen.push(n));
        assert!(
            !seen.iter().any(|n| matches!(
                n,
                hyperion_plugin_host::ParamNotice::Changed {
                    id: ParamId(P_STEPS),
                    ..
                }
            )),
            "block {block}: {seen:?}"
        );
        // Each write makes the plugin move VALUE inside its own gesture: the user's move.
        assert!(
            seen.iter().any(|n| matches!(
                n,
                hyperion_plugin_host::ParamNotice::Changed {
                    id: ParamId(P_VALUE),
                    origin: hyperion_plugin_host::ParamChangeOrigin::Editor,
                    ..
                }
            )),
            "block {block}: {seen:?}"
        );
    }
    // The controller still knows the value the plugin took.
    assert_eq!(instance.controller.param_value(ParamId(P_STEPS)), 0.4);
}

fn transport() -> TransportInfo {
    TransportInfo {
        sample_rate: RATE,
        playing: true,
        recording: false,
        looping: true,
        position: hyperion_core::SampleTime(96_000),
        position_beats: 4.5,
        bar_start_beats: 4.0,
        bar_index: 1,
        tempo_bpm: 128.0,
        time_signature: TimeSignature {
            numerator: 7,
            denominator: 8,
        },
        loop_start_beats: 0.0,
        loop_end_beats: 8.0,
        continuous_frames: 12_345,
        host_time_ns: 0,
        deadline_ns: 0,
    }
}

#[test]
fn clap_notes_and_transport() {
    let mut instance = instantiate(INSPECTOR);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.transport = transport();
    let note_on = EventBody::NoteOn {
        channel: 1,
        key: 64,
        velocity: 0.75,
        note_id: 9,
        tuning: 0.0,
    };
    let note_off = EventBody::NoteOff {
        channel: 1,
        key: 64,
        velocity: 0.5,
        note_id: 9,
    };
    let tuning = EventBody::NoteExpression {
        channel: 1,
        key: 64,
        note_id: 9,
        kind: NoteExpression::Tuning,
        value: 2.0,
    };
    let volume = EventBody::NoteExpression {
        channel: 1,
        key: 64,
        note_id: 9,
        kind: NoteExpression::Volume,
        value: 0.5,
    };
    let events = [
        Event::new(5, note_on),
        Event::new(
            7,
            EventBody::ControlChange {
                channel: 0,
                controller: 1,
                value: scale::up7(127),
            },
        ),
        Event::new(
            8,
            EventBody::PitchBend {
                channel: 0,
                value: scale::up14(0),
            },
        ),
        Event::new(9, tuning),
        Event::new(10, volume),
        Event::new(20, note_off),
    ];
    rig.run(instance.processor.as_mut(), 32, &events);

    let echoed: Vec<_> = rig
        .events_out
        .as_slice()
        .iter()
        .filter(|e| !matches!(e.body, EventBody::Param { .. }))
        .map(|e| (e.frame, e.body))
        .collect();
    let midi = |bytes: [u8; 3]| EventBody::Midi1 { bytes, len: 3 };
    assert_eq!(
        echoed,
        [
            (5, note_on),
            (7, midi([0xb0, 1, 127])),
            (8, midi([0xe0, 0, 0])),
            (9, tuning),
            (10, volume),
            (20, note_off),
        ],
        "notes stay CLAP notes (round trip of tuning semitones and volume); MIDI-only messages \
         travel as MIDI"
    );
    assert_eq!(rig.main.channel(0)[5], 0.75);
    assert_eq!(rig.main.channel(0)[4], 0.0);

    // Transport (legacy field rules).
    assert_eq!(ctx_out(&rig, CTX_TEMPO), 128.0);
    assert_eq!(ctx_out(&rig, CTX_BEATS), 4.5);
    assert_eq!(ctx_out(&rig, CTX_BAR_START), 4.0);
    assert_eq!(ctx_out(&rig, CTX_BAR_NUMBER), 1.0);
    assert_eq!(ctx_out(&rig, CTX_LOOP_START), 0.0);
    assert_eq!(ctx_out(&rig, CTX_LOOP_END), 8.0);
    assert_eq!(ctx_out(&rig, CTX_SIG_NUM), 7.0);
    assert_eq!(ctx_out(&rig, CTX_SIG_DEN), 8.0);
    assert_eq!(ctx_out(&rig, CTX_SECONDS), 2.0);
    assert_eq!(ctx_out(&rig, CTX_STEADY), 0.0);
    let flags = ctx_out(&rig, CTX_FLAGS) as u32;
    let (has_tempo, has_beats, has_seconds, has_sig, playing, recording, looping) =
        (1, 2, 4, 8, 16, 32, 64);
    assert_eq!(
        flags,
        has_tempo | has_beats | has_seconds | has_sig | playing | looping
    );
    assert_eq!(flags & recording, 0);

    // The steady time advances by the frames processed.
    rig.run(instance.processor.as_mut(), 16, &[]);
    assert_eq!(ctx_out(&rig, CTX_STEADY), 32.0);
    assert_eq!(instance.processor.tail(), Tail::Infinite);
}

/// One multi-timbral instance fed on MIDI channels 1..16 hears each note on its own
/// channel (the inspector echoes what it received), as CLAP notes and as MIDI 1.0.
#[test]
fn every_midi_channel_reaches_the_plugin() {
    for (id, midi_only) in [(INSPECTOR, false), (INSPECTOR_MIDI, true)] {
        let mut instance = instantiate(id);
        let layout = prepare(&mut instance);
        let mut rig = Rig::new(&layout);
        let events: Vec<Event> = (0..16_u8)
            .map(|channel| {
                Event::new(
                    u32::from(channel) * 2,
                    EventBody::NoteOn {
                        channel,
                        key: 60 + channel,
                        velocity: 0.5,
                        note_id: i32::from(channel),
                        tuning: 0.0,
                    },
                )
            })
            .collect();
        rig.run(instance.processor.as_mut(), 64, &events);
        let channels: Vec<u8> = rig
            .events_out
            .as_slice()
            .iter()
            .filter_map(|e| match e.body {
                EventBody::NoteOn { channel, .. } => Some(channel),
                EventBody::Midi1 { bytes, .. } if bytes[0] & 0xf0 == 0x90 => Some(bytes[0] & 0x0f),
                _ => None,
            })
            .collect();
        assert_eq!(
            channels,
            (0..16).collect::<Vec<u8>>(),
            "every channel arrives on its own (MIDI only: {midi_only})"
        );
    }
}

#[test]
fn midi_only_plugins_get_midi_messages() {
    let mut instance = instantiate(INSPECTOR_MIDI);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let events = [
        Event::new(
            2,
            EventBody::NoteOn {
                channel: 1,
                key: 60,
                velocity: 0.75,
                note_id: 3,
                tuning: 0.0,
            },
        ),
        Event::new(
            4,
            EventBody::NoteOn {
                channel: 1,
                key: 61,
                velocity: 0.0,
                note_id: 4,
                tuning: 0.0,
            },
        ),
        Event::new(
            6,
            EventBody::NoteOff {
                channel: 1,
                key: 60,
                velocity: 0.0,
                note_id: 3,
            },
        ),
        Event::new(
            8,
            EventBody::NoteExpression {
                channel: 1,
                key: 60,
                note_id: 3,
                kind: NoteExpression::Tuning,
                value: 1.0,
            },
        ),
    ];
    rig.run(instance.processor.as_mut(), 16, &events);
    let echoed: Vec<_> = rig
        .events_out
        .as_slice()
        .iter()
        .filter(|e| !matches!(e.body, EventBody::Param { .. }))
        .map(|e| (e.frame, e.body))
        .collect();
    let midi = |bytes: [u8; 3]| EventBody::Midi1 { bytes, len: 3 };
    assert_eq!(
        echoed,
        [
            (2, midi([0x91, 60, 95])),
            (4, midi([0x91, 61, 1])),
            (6, midi([0x81, 60, 0])),
        ],
        "velocity 0 note-ons are sent with velocity 1; tuning has no MIDI 1.0 form"
    );
    assert_eq!(rig.main.channel(0)[2], 95.0 / 127.0);
}

/// Typed text goes through the plug-in's own `params.text_to_value` and comes back normalized:
/// Mode "Hot" is plain 2 of 0..=3, so 2/3, not 2; text the plug-in refuses gives `None` (the
/// caller's own reading takes over).
#[test]
fn typed_text_is_parsed_by_the_plugin() {
    let instance = instantiate(GAIN);
    let c = &instance.controller;
    assert_eq!(c.parse_param(ParamId(P_GAIN), "0.25 x"), Some(0.25));
    assert_eq!(c.parse_param(ParamId(P_GAIN), " 0.5 "), Some(0.5));
    assert_eq!(c.parse_param(ParamId(P_MODE), "Hot"), Some(2.0 / 3.0));
    assert_eq!(c.parse_param(ParamId(P_MODE), "loud"), None);
    assert_eq!(c.parse_param(ParamId(P_GAIN), "very"), None);
    assert_eq!(c.parse_param(ParamId(9999), "1"), None);
    // Round trip through the plug-in's own text.
    let text = c.format_param(ParamId(P_GAIN), 0.75);
    assert_eq!(c.parse_param(ParamId(P_GAIN), &text), Some(0.75));
}

#[test]
fn soft_bypass_value_text_and_process_errors() {
    let mut instance = instantiate(GAIN);
    let bypass = instance
        .controller
        .params()
        .iter()
        .find(|p| p.flags.contains(ParamFlags::BYPASS))
        .map(|p| p.id);
    assert_eq!(bypass, Some(ParamId(P_BYPASS)));
    assert_eq!(
        instance.controller.format_param(ParamId(P_GAIN), 0.5),
        "0.50 x"
    );
    assert_eq!(
        instance.controller.format_param(ParamId(P_BYPASS), 1.0),
        "1"
    );
    assert_eq!(
        instance.controller.format_param(ParamId(P_MODE), 1.0),
        "Broken"
    );
    assert_eq!(
        instance.controller.format_param(ParamId(P_LATENCY), 0.5),
        "4096"
    );

    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), 8, &[param(0, P_GAIN, 0.5)]);
    assert_eq!(rig.main.channel(0)[7], 0.5);
    instance.controller.set_bypassed(true).unwrap();
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), 8, &[]);
    assert_eq!(rig.main.channel(0)[7], 1.0, "bypassed");
    instance.controller.set_bypassed(false).unwrap();
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), 8, &[]);
    assert_eq!(rig.main.channel(0)[7], 0.5);

    // CLAP_PROCESS_ERROR: the block is silent and reported; the next block recovers.
    rig.main.view_mut().fill(1.0);
    let status = rig.run(instance.processor.as_mut(), 8, &[param(0, P_MODE, 1.0)]);
    assert_eq!(status, ProcessStatus::Error);
    assert!(rig.main.channel(0)[..8].iter().all(|&s| s == 0.0));
    rig.main.view_mut().fill(1.0);
    let status = rig.run(instance.processor.as_mut(), 8, &[param(0, P_MODE, 0.0)]);
    assert_eq!(status, ProcessStatus::Continue);
    assert_eq!(rig.main.channel(1)[7], 0.5);
    assert!(!instance.controller.is_crashed());
}

#[test]
fn outputs_are_sanitised() {
    let mut instance = instantiate(GAIN);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.main.channel_mut(0)[1] = f32::NAN;
    rig.main.channel_mut(0)[2] = f32::INFINITY;
    rig.main.channel_mut(0)[3] = 100.0;
    rig.main.channel_mut(0)[4] = -100.0;
    rig.run(instance.processor.as_mut(), 8, &[]);
    assert_eq!(rig.main.channel(0)[..5], [1.0, 0.0, 0.0, 32.0, -32.0]);
}

#[test]
fn processing_before_prepare_fails_cleanly() {
    let mut instance = instantiate(GAIN);
    let layout = instance.controller.descriptor().layout.clone();
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    let status = rig.run(instance.processor.as_mut(), 8, &[]);
    assert_eq!(status, ProcessStatus::Error);
    assert!(rig.main.channel(0)[..8].iter().all(|&s| s == 0.0));
}

// ---------------------------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------------------------

fn gain_state(gain: f64, bypass: f64, mode: f64, latency: f64) -> Vec<u8> {
    let mut bytes = b"HCLP".to_vec();
    bytes.extend_from_slice(&1u32.to_le_bytes());
    for v in [gain, bypass, mode, latency] {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

#[test]
fn state_extension_round_trip_is_byte_exact() {
    let mut a = instantiate(GAIN);
    a.controller.set_param_value(ParamId(P_GAIN), 0.3).unwrap();
    let saved = a.controller.save_state().unwrap();
    assert_eq!(saved.format, PluginFormatKind::Clap);
    assert_eq!(
        saved.data,
        gain_state(0.3, 0.0, 0.0, 0.0),
        "raw plugin bytes"
    );

    let mut b = instantiate(GAIN);
    let events = recorder(&mut b);
    assert_eq!(b.controller.param_value(ParamId(P_GAIN)), 1.0);
    b.controller.load_state(&saved).unwrap();
    assert_eq!(b.controller.param_value(ParamId(P_GAIN)), 0.3);
    assert!(
        events
            .borrow()
            .contains(&HostEvent::ParamChanged(ParamId(P_GAIN), 0.3))
    );
    assert_eq!(
        b.controller.save_state().unwrap(),
        saved,
        "save(load(x)) == x"
    );

    // Loading while processing works the same way.
    prepare(&mut b);
    let other = PluginState {
        format: PluginFormatKind::Clap,
        data: gain_state(0.7, 0.0, 1.0, 0.0),
    };
    b.controller.load_state(&other).unwrap();
    assert_eq!(b.controller.save_state().unwrap(), other);

    let garbage = PluginState {
        format: PluginFormatKind::Clap,
        data: b"not a state".to_vec(),
    };
    assert!(matches!(
        b.controller.load_state(&garbage),
        Err(PluginError::InvalidState(_))
    ));
    let vst3 = PluginState {
        format: PluginFormatKind::Vst3,
        data: saved.data,
    };
    assert!(b.controller.load_state(&vst3).is_err());
}

#[test]
fn plugins_without_state_use_the_legacy_parameter_snapshot() {
    let mut a = instantiate(INSPECTOR);
    a.controller
        .set_param_value(ParamId(P_VALUE), 0.25)
        .unwrap();
    a.controller.set_param_value(ParamId(P_STEPS), 0.7).unwrap();
    let saved = a.controller.save_state().unwrap();
    assert!(saved.data.starts_with(b"<?xml"), "legacy XML snapshot");
    let snapshot = ClapParamSnapshot::decode(&saved.data).unwrap();
    assert_eq!(snapshot.values[0], (P_VALUE, 0.25));
    assert_eq!(snapshot.values[1], (P_STEPS, 7.0), "plain values");
    assert_eq!(
        ClapParamSnapshot::decode(&snapshot.encode()),
        Some(snapshot.clone())
    );
    assert_eq!(snapshot.encode(), saved.data);

    let mut b = instantiate(INSPECTOR);
    b.controller.load_state(&saved).unwrap();
    assert_eq!(b.controller.param_value(ParamId(P_VALUE)), 0.25);
    assert_eq!(b.controller.param_value(ParamId(P_STEPS)), 0.7);
    assert_eq!(
        b.controller.save_state().unwrap(),
        saved,
        "save(load(x)) == x"
    );

    // The values really reached the plugin: it echoes what it holds through its own gesture.
    let layout = prepare(&mut b);
    let mut rig = Rig::new(&layout);
    rig.run(b.processor.as_mut(), 8, &[param(0, P_VALUE, 0.25)]);
    assert_eq!(rig.params_out(ECHO + P_VALUE), [(0, 0.25)]);
}

// ---------------------------------------------------------------------------------------------
// Latency, timers and host requests
// ---------------------------------------------------------------------------------------------

#[test]
fn latency_report_and_runtime_change() {
    let mut instance = instantiate(GAIN);
    let events = recorder(&mut instance);
    let layout = prepare(&mut instance);
    assert_eq!(instance.processor.latency_frames(), 0);
    let mut rig = Rig::new(&layout);

    // A latency change while processing asks for a restart; the next prepare applies it.
    instance
        .controller
        .set_param_value(ParamId(P_LATENCY), 64.0 / MAX_LATENCY)
        .unwrap();
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    instance.controller.idle();
    assert!(events.borrow().contains(&HostEvent::RestartRequested));
    assert_eq!(
        instance.processor.latency_frames(),
        0,
        "not before reactivation"
    );
    events.borrow_mut().clear();
    prepare(&mut instance);
    instance.controller.idle();
    assert!(
        events.borrow().contains(&HostEvent::LatencyChanged),
        "{:?}",
        events.borrow()
    );
    assert_eq!(instance.processor.latency_frames(), 64);
    assert_eq!(instance.controller.latency_frames(), 64);

    // The processor really delays by the reported latency.
    rig.main.view_mut().clear();
    rig.main.channel_mut(0)[0] = 1.0;
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));
    rig.main.view_mut().clear();
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(
        rig.main.channel(0)[0],
        1.0,
        "impulse after exactly 64 frames"
    );

    // A state load changes it too.
    events.borrow_mut().clear();
    let state = PluginState {
        format: PluginFormatKind::Clap,
        data: gain_state(1.0, 0.0, 0.0, 1024.0),
    };
    instance.controller.load_state(&state).unwrap();
    instance.controller.idle();
    assert!(events.borrow().contains(&HostEvent::RestartRequested));
    prepare(&mut instance);
    instance.controller.idle();
    assert!(events.borrow().contains(&HostEvent::LatencyChanged));
    assert_eq!(instance.processor.latency_frames(), 1024);
    assert_eq!(
        instance.controller.param_value(ParamId(P_LATENCY)),
        1024.0 / MAX_LATENCY
    );
}

#[test]
fn timers_callbacks_and_dirty_state_run_on_idle() {
    let mut instance = instantiate(GAIN);
    let events = recorder(&mut instance);
    std::thread::sleep(std::time::Duration::from_millis(30));
    instance.controller.idle();
    instance.controller.idle();
    let got = events.borrow().clone();
    assert!(
        got.iter()
            .any(|e| matches!(e, HostEvent::ParamChanged(ParamId(P_TICKS), v) if *v > 0.0)),
        "timer fired and the plugin rescanned its values: {got:?}"
    );
    assert!(
        got.contains(&HostEvent::StateDirty),
        "request_callback -> on_main_thread -> mark_dirty: {got:?}"
    );
    assert!(instance.controller.param_value(ParamId(P_TICKS)) > 0.0);
}

/// `clap_host.request_process` raises the editor wake the engine's idle gate reads; the host
/// never clears it itself.
#[test]
fn request_process_raises_the_editor_wake() {
    let mut instance = instantiate(GAIN);
    let wake = instance
        .controller
        .editor_wake()
        .expect("CLAP has a wake flag");
    assert!(
        std::sync::Arc::ptr_eq(&wake, &instance.controller.editor_wake().unwrap()),
        "the same flag for the instance's life"
    );
    assert!(!wake.load(std::sync::atomic::Ordering::Relaxed));
    std::thread::sleep(std::time::Duration::from_millis(30));
    // The first timer tick calls `request_process`.
    instance.controller.idle();
    instance.controller.idle();
    assert!(wake.swap(false, std::sync::atomic::Ordering::Relaxed));
    instance.controller.idle();
    assert!(
        !wake.load(std::sync::atomic::Ordering::Relaxed),
        "raised once, by the plug-in"
    );
}

/// `clap.posix-fd-support`: Gain registers a pipe holding one byte in `init`. The first idle
/// polls it and calls `on_fd`; the plugin reads the byte, so later idles report nothing more.
/// Destroying the instance unregisters the descriptor.
#[cfg(target_os = "linux")]
#[test]
fn posix_fd_readiness_reaches_the_plugin_on_idle() {
    let mut instance = instantiate(GAIN);
    let events = recorder(&mut instance);
    assert!(
        instance.controller.next_idle_deadline().is_some(),
        "a registered descriptor asks for polling idles"
    );
    instance.controller.idle();
    let once = instance.controller.param_value(ParamId(P_FD_EVENTS));
    assert!(once > 0.0, "on_fd ran on the first idle");
    assert!(
        events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::ParamChanged(ParamId(P_FD_EVENTS), v) if *v == once)),
        "{:?}",
        events.borrow()
    );
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        instance.controller.idle();
    }
    assert_eq!(
        instance.controller.param_value(ParamId(P_FD_EVENTS)),
        once,
        "the drained pipe is not reported again"
    );
}

/// Sends more gain edits than the controller queue holds, ending on `last` (which then waits on
/// the main thread).
fn flood_gain(instance: &mut PluginInstance, last: f64) {
    for k in 0..5000 {
        instance
            .controller
            .set_param_value(ParamId(P_GAIN), f64::from(k % 97) / 97.0)
            .unwrap();
    }
    instance
        .controller
        .set_param_value(ParamId(P_GAIN), last)
        .unwrap();
}

#[test]
fn value_rescans_wait_for_queued_host_edits() {
    let mut instance = instantiate(GAIN);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    flood_gain(&mut instance, 0.25);
    // One block hands part of the flood to the plugin: it now holds an older edit.
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_ne!(rig.main.channel(0)[0], 0.25);

    // The plugin's timer asks for a value rescan, which must not pull the older value back.
    std::thread::sleep(std::time::Duration::from_millis(30));
    instance.controller.idle();
    assert_eq!(instance.controller.param_value(ParamId(P_GAIN)), 0.25);

    for _ in 0..8 {
        rig.main.view_mut().fill(1.0);
        rig.run(instance.processor.as_mut(), BLOCK, &[]);
        instance.controller.idle();
    }
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.25));
    // With every edit delivered the postponed rescan runs.
    std::thread::sleep(std::time::Duration::from_millis(30));
    instance.controller.idle();
    assert_eq!(instance.controller.param_value(ParamId(P_GAIN)), 0.25);
    assert!(instance.controller.param_value(ParamId(P_TICKS)) > 0.0);
}

#[test]
fn edits_queued_when_the_plugin_stops_keep_their_order() {
    let mut instance = instantiate(GAIN);
    prepare(&mut instance);
    flood_gain(&mut instance, 0.75);
    // Release hands the queued edits to the stopped plugin; the waiting one follows before the
    // state is read.
    instance.processor.release();
    assert_eq!(
        instance.controller.save_state().unwrap().data,
        gain_state(0.75, 0.0, 0.0, 0.0)
    );

    prepare(&mut instance);
    flood_gain(&mut instance, 0.5);
    instance.processor.release();
    // An edit while stopped lands after every older one, also after re-activation.
    instance
        .controller
        .set_param_value(ParamId(P_GAIN), 0.25)
        .unwrap();
    assert_eq!(
        instance.controller.save_state().unwrap().data,
        gain_state(0.25, 0.0, 0.0, 0.0)
    );
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    for _ in 0..4 {
        rig.main.view_mut().fill(1.0);
        rig.run(instance.processor.as_mut(), BLOCK, &[]);
        instance.controller.idle();
        assert!(rig.main.channel(0).iter().all(|&s| s == 0.25));
    }
    assert_eq!(instance.controller.param_value(ParamId(P_GAIN)), 0.25);
}

// ---------------------------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------------------------

#[test]
fn editor_attaches_resizes_and_scales() {
    let mut instance = instantiate(GAIN);
    let events = recorder(&mut instance);
    assert!(instance.controller.has_editor());

    let mut editor = instance.controller.open_editor(native_parent()).unwrap();
    assert_eq!(editor.size(), (400, 300));
    assert!(editor.can_resize());
    assert_eq!(
        editor.set_size(100, 100),
        (200, 150),
        "plugin constraint applies"
    );
    assert_eq!(editor.set_size(640, 480), (640, 480));
    // The fixture asks for a resize from inside `set_scale`; that raises no event (the caller
    // reads the outcome). Its size stays 640x480 CLAP units, which is 320x240 logical at 200 %.
    editor.set_scale(2.0);
    instance.controller.idle();
    assert!(
        !events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::ResizeRequested { .. })),
        "{:?}",
        events.borrow()
    );
    assert_eq!(editor.native_size(), (640, 480));
    if cfg!(target_os = "macos") {
        assert_eq!(editor.size(), (640, 480));
    } else {
        assert_eq!(editor.size(), (320, 240));
        assert_eq!(editor.set_size(400, 300), (400, 300));
        assert_eq!(editor.native_size(), (800, 600));
    }
    drop(editor);

    // Opened for a 150 % display: the scale reaches the plugin before it is parented.
    let scaled = instance
        .controller
        .open_editor_scaled(native_parent(), 1.5)
        .unwrap();
    assert_eq!(scaled.native_size(), (400, 300));
    if !cfg!(target_os = "macos") {
        assert_eq!(scaled.size(), (267, 200));
    }
    drop(scaled);

    assert!(matches!(
        instance.controller.open_editor(foreign_parent()),
        Err(PluginError::Rejected(_))
    ));
    let again = instance.controller.open_editor(native_parent()).unwrap();
    assert_eq!(again.size(), (400, 300));
    drop(instance);
    drop(again);

    let mut inspector = instantiate(INSPECTOR);
    assert!(matches!(
        inspector.controller.open_editor(native_parent()),
        Err(PluginError::Unsupported)
    ));
}

// ---------------------------------------------------------------------------------------------
// Lifetime, crash shield and threading rules
// ---------------------------------------------------------------------------------------------

#[test]
fn halves_can_be_dropped_in_any_order() {
    for name in [GAIN, INSPECTOR] {
        let mut a = instantiate(name);
        prepare(&mut a);
        let PluginInstance {
            processor,
            controller,
        } = a;
        drop(controller);
        drop(processor);
        let mut b = instantiate(name);
        prepare(&mut b);
        let PluginInstance {
            processor,
            controller,
        } = b;
        drop(processor);
        drop(controller);
    }
}

/// The crash fixture raises an access violation in `process`. In protected mode the test process
/// survives, the block is silent and the instance is disabled for good (legacy policy).
#[test]
fn crashing_plugin_is_contained_and_disabled() {
    assert!(std::hint::black_box(
        hyperion_plugin_host::shield::PROTECTED
    ));
    // This thread plays the audio thread: prepared once, as an engine thread is when it starts.
    assert!(hyperion_plugin_host::shield::prepare_thread());
    let mut instance = instantiate(CRASH);
    let events = recorder(&mut instance);
    let before = instance.controller.save_state().unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(status, ProcessStatus::Error);
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0), "silent");
    assert!(instance.controller.is_crashed());
    // The fault on the audio thread is reported once, by the next idle on the main thread.
    assert!(instance.controller.next_idle_deadline().is_some());
    instance.controller.idle();
    instance.controller.idle();
    let crashed = events
        .borrow()
        .iter()
        .filter(|e| matches!(e, HostEvent::Crashed { restartable: true }))
        .count();
    assert_eq!(crashed, 1);
    assert!(instance.controller.next_idle_deadline().is_none());

    rig.main.view_mut().fill(1.0);
    assert_eq!(
        rig.run(instance.processor.as_mut(), BLOCK, &[]),
        ProcessStatus::Error
    );
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));

    assert_eq!(instance.controller.save_state().unwrap(), before);
    assert!(matches!(
        instance.controller.load_state(&before),
        Err(PluginError::Crashed(m)) if m.contains(CRASH_FAULT)
    ));
    assert!(matches!(
        instance.controller.set_param_value(ParamId(0), 0.5),
        Err(PluginError::Crashed(_))
    ));
    assert!(instance.controller.open_editor(native_parent()).is_err());
    instance.controller.idle();
    assert!(
        instance
            .processor
            .prepare(&PrepareInfo {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                mode: ProcessMode::Realtime,
                layout,
            })
            .is_err()
    );
    instance.processor.release();
    drop(instance);

    // The module stays usable for healthy instances.
    let mut healthy = instantiate(GAIN);
    let layout = prepare(&mut healthy);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    assert_eq!(
        rig.run(healthy.processor.as_mut(), 8, &[]),
        ProcessStatus::Continue
    );
    assert!(!healthy.controller.is_crashed());
}

/// `prepare` belongs on the plugin main thread; debug builds catch a call from elsewhere.
#[cfg(debug_assertions)]
#[test]
fn prepare_off_the_main_thread_is_caught() {
    let instance = instantiate(GAIN);
    let layout = instance.controller.descriptor().layout.clone();
    let PluginInstance {
        mut processor,
        controller,
    } = instance;
    let result = std::thread::spawn(move || {
        let _ = processor.prepare(&PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            layout,
        });
    })
    .join();
    assert!(result.is_err(), "the debug assertion fired");
    drop(controller);
}

// ---------------------------------------------------------------------------------------------
// Idle scheduling and host-side poisoning (embedding contract)
// ---------------------------------------------------------------------------------------------

#[test]
fn idle_deadline_follows_timers_and_requests() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    // No timers, nothing requested: the host loop may sleep.
    let mut inspector = instantiate(INSPECTOR);
    inspector.controller.idle();
    assert_eq!(inspector.controller.next_idle_deadline(), None);

    // The gain registers a 10 ms timer at init.
    let mut instance = instantiate(GAIN);
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    instance.controller.set_idle_waker(Arc::new(move || {
        counter.fetch_add(1, Ordering::Relaxed);
    }));
    instance.controller.idle();
    let deadline = instance.controller.next_idle_deadline().unwrap();
    assert!(deadline <= Instant::now() + Duration::from_millis(10));
    // The first tick rescans values and requests a main-thread callback: both wake the loop.
    std::thread::sleep(Duration::from_millis(15));
    instance.controller.idle();
    assert!(wakes.load(Ordering::Relaxed) >= 2);
    assert!(instance.controller.next_idle_deadline().is_some());
}

#[test]
fn host_poisoning_and_shielded_host_code() {
    let mut instance = instantiate(GAIN);
    let layout = prepare(&mut instance);
    let mut ran = false;
    instance
        .controller
        .run_shielded(&mut || ran = true)
        .unwrap();
    assert!(ran);

    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn RaiseException(code: u32, flags: u32, count: u32, arguments: *const usize);
        }
        // An access violation in host code that called into the plugin (a dispatched window
        // message, say) disables the instance.
        let result = instance.controller.run_shielded(&mut || {
            // SAFETY: raising a structured exception inside the shield is the point of the test.
            unsafe { RaiseException(0xC000_0005, 0, 0, core::ptr::null()) };
        });
        assert!(
            matches!(result, Err(PluginError::Crashed(ref m)) if m.contains("access violation"))
        );
        assert!(instance.controller.is_crashed());
    }

    instance.controller.poison();
    assert!(instance.controller.is_crashed());
    let mut ran = false;
    assert!(matches!(
        instance.controller.run_shielded(&mut || ran = true),
        Err(PluginError::Crashed(_))
    ));
    assert!(!ran, "a poisoned instance does not run host code");
    // One more idle reports the fault (`HostEvent::Crashed`); after that none is asked for.
    assert!(instance.controller.next_idle_deadline().is_some());
    instance.controller.idle();
    assert_eq!(instance.controller.next_idle_deadline(), None);
    let mut rig = Rig::new(&layout);
    rig.main.channel_mut(0).fill(1.0);
    assert_eq!(
        rig.run(instance.processor.as_mut(), BLOCK, &[]),
        ProcessStatus::Error
    );
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));
}

#[test]
fn host_poisoning_names_the_host() {
    let mut instance = instantiate(INSPECTOR);
    instance.controller.poison();
    let error = instance.controller.save_state().err();
    // The inspector has no state extension of its own; whatever the save path returns, a
    // poisoned instance reports the host as the cause.
    if let Some(PluginError::Crashed(message)) = error {
        assert!(message.contains("disabled by the host"), "{message}");
    }
    assert!(matches!(
        instance.controller.set_param_value(ParamId(P_VALUE), 0.5),
        Err(PluginError::Crashed(ref m)) if m.contains("disabled by the host")
    ));
}

// ---------------------------------------------------------------------------------------------
// Presets: preset discovery lists them, preset-load loads them
// ---------------------------------------------------------------------------------------------

#[test]
fn presets_come_from_preset_discovery() {
    // Its own copy of the module: the list of a plugin is discovered once per process, and the
    // user preset folder next to the module must be this test's alone.
    let module_dir = rig::scratch("clap-preset-discovery");
    let source = module();
    let module = module_dir.join(source.file_name().unwrap());
    rig::copy_fresh(&source, &module);
    // A user preset file next to the factory ones, plus a file of another type that is skipped.
    let dir = module_dir.join("hyperion_test_clap_presets");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Warm.hclpreset"), "gain 0.75").unwrap();
    std::fs::write(dir.join("notes.txt"), "gain 0.1").unwrap();
    let list = ClapFormat::new().scan(&module).unwrap();
    let instantiate = |name: &str| {
        ClapFormat::new()
            .instantiate(&find(&list, name), &config())
            .unwrap()
    };

    let mut instance = instantiate(GAIN);
    let events = recorder(&mut instance);
    let controller = instance.controller.as_mut();
    // Discovery runs on a background thread: the list arrives with `ProgramsChanged`, and a
    // program cannot be selected before.
    assert_eq!(
        rig::programs_when_ready(controller),
        ["Unity", "Half", "Quiet", "Warm"],
        "factory presets of this plugin, then the user file"
    );
    controller.idle();
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| **e == HostEvent::ProgramsChanged)
            .count(),
        1
    );
    assert_eq!(controller.current_program(), None);

    // Selection returns the state after it (the project's undo chain).
    let state = controller.set_program(1).unwrap();
    assert_eq!(state.format, PluginFormatKind::Clap);
    assert_eq!(controller.current_program(), Some(1));
    controller.idle();
    assert_eq!(controller.param_value(ParamId(P_GAIN)), 0.5);
    assert_eq!(
        controller.current_program(),
        Some(1),
        "the plugin's `loaded`"
    );

    let warm = controller.set_program(3).unwrap();
    controller.idle();
    assert_eq!(controller.param_value(ParamId(P_GAIN)), 0.75);
    assert_eq!(controller.current_program(), Some(3));
    assert!(matches!(
        controller.set_program(4),
        Err(PluginError::Rejected(_))
    ));

    // The returned blob restores the selection in another instance.
    let mut other = instantiate(GAIN);
    other.controller.load_state(&warm).unwrap();
    assert_eq!(other.controller.param_value(ParamId(P_GAIN)), 0.75);
    other.controller.load_state(&state).unwrap();
    assert_eq!(other.controller.param_value(ParamId(P_GAIN)), 0.5);

    // Without `preset-load` there is no preset menu (state save and load only).
    let mut inspector = instantiate(INSPECTOR);
    assert!(inspector.controller.programs().is_empty());
    assert_eq!(
        inspector.controller.set_program(0),
        Err(PluginError::Unsupported)
    );
}

/// `request_reset` (user backlog C5): the controller only sets a flag; the plugin's `reset`
/// runs on the audio thread at the start of the next block, once.
#[test]
fn reset_request_reaches_the_plugin_at_the_next_block() {
    const CTX_RESETS: u32 = 1013;
    let mut instance = instantiate(INSPECTOR);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.transport = transport();
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    let before = ctx_out(&rig, CTX_RESETS);

    instance.controller.request_reset();
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(
        ctx_out(&rig, CTX_RESETS),
        before + 1.0,
        "reset before the block"
    );
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(ctx_out(&rig, CTX_RESETS), before + 1.0, "only once");

    // Two requests between blocks are one reset.
    instance.controller.request_reset();
    instance.controller.request_reset();
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(ctx_out(&rig, CTX_RESETS), before + 2.0);

    // The engine's own `reset` on the audio thread (insert reset, locate).
    hyperion_testkit::rt::assert_rt_safe(|| instance.processor.reset());
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(ctx_out(&rig, CTX_RESETS), before + 3.0);
    instance.processor.release();
}

/// The discovered list is remembered on disk: the next
/// instance reads it without running discovery, until the entry is forgotten.
#[test]
fn preset_lists_are_remembered_on_disk() {
    use hyperion_plugin_host::legacy::ClapPresetCache;

    let folder = rig::scratch("clap-preset-cache").join("ClapPresets");
    let _ = std::fs::remove_dir_all(&folder);
    // Its own copy of the module: the user-preset folder next to it is this test's alone.
    let module_dir = rig::scratch("clap-preset-cache").join("module");
    std::fs::create_dir_all(&module_dir).unwrap();
    let source = fixture(MODULE);
    let module = module_dir.join(source.file_name().unwrap());
    rig::copy_fresh(&source, &module);
    let user = module_dir.join("hyperion_test_clap_presets");
    let _ = std::fs::remove_dir_all(&user);
    let descriptor = ClapFormat::new()
        .scan(&module)
        .unwrap()
        .into_iter()
        .find(|d| d.name == GAIN)
        .unwrap();
    let config = InstantiateConfig::new(RATE, BLOCK);
    let load = || {
        ClapFormat::new()
            .instantiate_with_preset_cache(&descriptor, &config, Some(&folder))
            .unwrap()
    };
    let cache = ClapPresetCache::new(&folder);
    let module_text = module.to_string_lossy().into_owned();

    let mut first = load();
    let discovered = rig::programs_when_ready(first.controller.as_mut());
    assert!(!discovered.is_empty());
    let remembered = cache.read(&module_text, &descriptor.id).unwrap();
    assert_eq!(
        remembered
            .iter()
            .map(|p| p.name.clone())
            .collect::<Vec<_>>(),
        discovered
    );

    // A user preset added afterwards is not seen: the known list answers at once (legacy rule),
    // from this process' lists and, after a restart (`forget_preset_list` stands in for one),
    // from the folder.
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("Late.hclpreset"), "gain 0.25").unwrap();
    assert_eq!(load().controller.programs(), discovered);
    hyperion_plugin_host::clap::forget_preset_list(&module, &descriptor.id).unwrap();
    let mut second = load();
    assert_eq!(second.controller.programs(), discovered, "read from disk");
    // A remembered preset still loads.
    second.controller.set_program(0).unwrap();
    assert_eq!(second.controller.current_program(), Some(0));

    // Forgetting the entry discovers again and remembers the new list.
    assert!(cache.forget(&module_text, &descriptor.id).unwrap());
    hyperion_plugin_host::clap::forget_preset_list(&module, &descriptor.id).unwrap();
    let mut third = load();
    assert!(
        third.controller.programs().is_empty(),
        "never discovered on the caller"
    );
    let rescanned = rig::programs_when_ready(third.controller.as_mut());
    assert_eq!(rescanned.len(), discovered.len() + 1);
    assert!(rescanned.iter().any(|n| n == "Late"));
    assert_eq!(
        cache.read(&module_text, &descriptor.id).unwrap().len(),
        rescanned.len()
    );

    // Without a folder nothing is written.
    cache.forget(&module_text, &descriptor.id).unwrap();
    hyperion_plugin_host::clap::forget_preset_list(&module, &descriptor.id).unwrap();
    let mut plain = ClapFormat::new().instantiate(&descriptor, &config).unwrap();
    assert_eq!(
        rig::programs_when_ready(plain.controller.as_mut()),
        rescanned
    );
    assert_eq!(cache.read(&module_text, &descriptor.id), None);
    let _ = std::fs::remove_dir_all(&user);
}

/// A preset file loads into the live instance (`clap_plugin_preset_load`, location `FILE`) and
/// gives the slot state; a file the plugin refuses and a plugin without preset-load fail.
#[test]
fn preset_file_loads_into_the_live_instance() {
    let dir = std::env::temp_dir().join(format!("hyp-clap-preset-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let good = dir.join("Bright.hclpreset");
    std::fs::write(&good, "gain 0.25").unwrap();
    let bad = dir.join("Broken.hclpreset");
    std::fs::write(&bad, "volume 2").unwrap();

    let mut gain = instantiate(GAIN);
    let state = gain.controller.load_preset_file(&good).unwrap();
    assert_eq!(state.format, PluginFormatKind::Clap);
    gain.controller.idle();
    assert_eq!(gain.controller.param_value(ParamId(P_GAIN)), 0.25);
    let mut other = instantiate(GAIN);
    other.controller.load_state(&state).unwrap();
    assert_eq!(
        other.controller.param_value(ParamId(P_GAIN)),
        0.25,
        "slot state"
    );
    assert!(matches!(
        gain.controller.load_preset_file(&bad),
        Err(PluginError::Rejected(_))
    ));
    let mut inspector = instantiate(INSPECTOR);
    assert!(matches!(
        inspector.controller.load_preset_file(&good),
        Err(PluginError::Unsupported)
    ));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A multi-output instrument: every port is active (CLAP), the descriptor reports the layout
/// (stereo main, stereo `Aux 1`, mono `Aux 2`) and the processor writes each port to
/// `ProcessContext::main` / `aux_outputs`.
/// A CLAP effect with a second input port: the port is offered as an auxiliary (sidechain)
/// input, and what the host feeds it changes the output.
#[test]
fn a_clap_sidechain_port_reaches_the_plugin() {
    let mut instance = instantiate(SIDECHAIN);
    let described = instance.controller.descriptor().layout.clone();
    let inputs: Vec<_> = described
        .inputs
        .iter()
        .map(|b| (b.kind, b.layout))
        .collect();
    assert_eq!(
        inputs,
        [
            (
                hyperion_core::BusKind::Main,
                hyperion_core::ChannelLayout::Stereo
            ),
            (
                hyperion_core::BusKind::Aux,
                hyperion_core::ChannelLayout::Stereo
            ),
        ]
    );
    assert_eq!(described.inputs[1].name, "Sidechain");
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    assert_eq!(rig.aux_in.len(), 1);
    for key in [0.0_f32, 1.0, 0.5] {
        rig.main.view_mut().fill(1.0);
        rig.aux_in[0].view_mut().fill(key);
        rig.run(instance.processor.as_mut(), BLOCK, &[]);
        let want = 1.0 + key * SIDECHAIN_KEY_GAIN;
        for c in 0..2 {
            assert!(
                rig.main.channel(c).iter().all(|&s| s == want),
                "key {key}, channel {c}"
            );
        }
    }
}

#[test]
fn multi_output_instrument_fills_every_output_port() {
    let mut instance = instantiate(MULTI_OUT);
    let described = instance.controller.descriptor().layout.clone();
    assert_eq!(
        instance.controller.descriptor().category,
        PluginCategory::Instrument
    );
    let shape: Vec<_> = described
        .outputs
        .iter()
        .map(|b| (b.kind, b.layout, b.name.as_str()))
        .collect();
    assert_eq!(
        shape,
        [
            (
                hyperion_core::BusKind::Main,
                hyperion_core::ChannelLayout::Stereo,
                "Main Out"
            ),
            (
                hyperion_core::BusKind::Aux,
                hyperion_core::ChannelLayout::Stereo,
                "Aux 1"
            ),
            (
                hyperion_core::BusKind::Aux,
                hyperion_core::ChannelLayout::Mono,
                "Aux 2"
            ),
        ]
    );
    assert!(described.inputs.is_empty());
    let layout = prepare(&mut instance);
    assert_eq!(layout, described);
    let mut rig = Rig::new(&layout);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    for c in 0..2 {
        assert!(rig.main.channel(c).iter().all(|&s| s == 0.5));
        assert!(rig.aux_out[0].channel(c).iter().all(|&s| s == 0.25));
    }
    assert!(rig.aux_out[1].channel(0).iter().all(|&s| s == 0.125));
}

/// A CLAP plug-in whose note input speaks MIDI hears every byte, RPN included: no translation.
/// One that prefers CLAP note events takes per-note tuning natively; a MIDI-only port does not.
#[test]
fn mpe_profile_of_a_midi_note_input() {
    use hyperion_plugin_host::mpe::MpeRoute;

    for (name, native_tuning) in [(INSPECTOR, true), (INSPECTOR_MIDI, false)] {
        let profile = instantiate(name).controller.mpe_profile();
        assert_eq!(profile.route, MpeRoute::RawMidi, "{name}");
        assert!(!profile.needs_translation(), "{name}");
        assert!(profile.pitch_bend.iter().all(|&b| b), "{name}");
        assert_eq!(profile.native_tuning, native_tuning, "{name}");
    }
}

/// The legacy "Turn back on": a crashed instance leaves its last state, and a fresh instance of
/// the same plug-in starts from it. Without a sandbox the reload stays in process and says so.
#[test]
fn crashed_plugin_is_turned_back_on_with_its_last_state() {
    use hyperion_plugin_host::hosting::{Hosting, HostingPolicy, HostingReason, SandboxSetup};
    use hyperion_plugin_host::recovery::{self, FaultedInstance, StateRestore};

    // This thread plays the audio thread: prepared once, as an engine thread is when it starts.
    assert!(hyperion_plugin_host::shield::prepare_thread());
    let mut instance = instantiate(CRASH);
    let before = instance.controller.save_state().unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    assert_eq!(
        rig.run(instance.processor.as_mut(), BLOCK, &[]),
        ProcessStatus::Error
    );
    let fault = FaultedInstance::capture(instance.controller.as_mut(), None).unwrap();
    assert_eq!(fault.last_state.as_ref(), Some(&before));
    assert_eq!(fault.descriptor.name, CRASH);
    assert!(!fault.learned_all_outputs);
    drop(instance);

    let mut policy = HostingPolicy::with_sandbox(false);
    let back = recovery::reenable(
        &fault,
        &mut policy,
        None,
        &config(),
        None,
        &SandboxSetup::default(),
    )
    .unwrap();
    assert_eq!(back.state, StateRestore::Restored);
    assert_eq!(back.decision.hosting, Hosting::InProcess);
    assert_eq!(back.decision.reason, HostingReason::CrashedThisSession);
    assert!(back.decision.fallback, "the sandbox was wanted");
    let mut instance = back.instance;
    assert!(!instance.controller.is_crashed());
    assert_eq!(instance.controller.save_state().unwrap(), before);
    let gain = find(&descriptors(), GAIN);
    let fresh = FaultedInstance::capture(
        ClapFormat::new()
            .instantiate(&gain, &config())
            .unwrap()
            .controller
            .as_mut(),
        None,
    );
    assert!(fresh.is_none(), "a healthy instance has no fault");
}

/// A8: a staircase ramp over several blocks (the engine's automation grid) reaches the plugin
/// point by point: every value at its own sample offset, none merged or moved.
#[test]
fn ramps_across_blocks_keep_every_step() {
    let mut instance = instantiate(INSPECTOR);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    for block in 0..4u32 {
        let first = f64::from(block * 2) / 8.0;
        let second = f64::from(block * 2 + 1) / 8.0;
        rig.run(
            instance.processor.as_mut(),
            BLOCK,
            &[param(0, P_VALUE, first), param(32, P_VALUE, second)],
        );
        assert_eq!(
            rig.params_out(ECHO + P_VALUE),
            [(0, first), (32, second)],
            "block {block}"
        );
    }
    instance.controller.idle();
    assert_eq!(instance.controller.param_value(ParamId(P_VALUE)), 7.0 / 8.0);
    assert_eq!(instance.controller.dropped_event_count(), 0);
    instance.processor.release();
}

/// A8: more parameter changes in one block than the input list holds. Nothing is lost for good:
/// the last value of every parameter reaches the plugin at the start of the next block, and the
/// overflow is counted.
#[test]
fn overflowing_blocks_keep_the_last_value_of_every_parameter() {
    let mut instance = instantiate(INSPECTOR);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let mut events: Vec<Event> = (0..4000u32)
        .map(|i| param(i * BLOCK / 4000, P_VALUE, 0.25))
        .collect();
    events.push(param(BLOCK - 1, P_VALUE, 0.75));
    events.push(param(BLOCK - 1, P_STEPS, 0.7));
    assert_eq!(
        rig.run(instance.processor.as_mut(), BLOCK, &events),
        ProcessStatus::Continue
    );
    let dropped = instance.controller.dropped_event_count();
    assert!(dropped > 0 && dropped < 4002, "{dropped}");

    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(rig.params_out(ECHO + P_VALUE), [(0, 0.75)]);
    assert_eq!(rig.params_out(ECHO + P_STEPS), [(0, 0.7)]);
    assert_eq!(
        instance.controller.dropped_event_count(),
        dropped,
        "delivering the carried values drops nothing"
    );
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(rig.params_out(ECHO + P_VALUE).is_empty(), "delivered once");
    instance.processor.release();
}

/// A8: `clap_host_params.rescan(INFO)` makes the host read the parameter list again and tells
/// the application with `HostEvent::ParamsChanged`.
#[test]
fn info_rescan_refreshes_the_parameter_list() {
    const P_RENAME: u32 = 2;
    let mut instance = instantiate(INSPECTOR);
    let events = recorder(&mut instance);
    let name = |instance: &PluginInstance| {
        instance
            .controller
            .params()
            .iter()
            .find(|p| p.id == ParamId(P_VALUE))
            .unwrap()
            .name
            .clone()
    };
    assert_eq!(name(&instance), "Value");
    instance
        .controller
        .set_param_value(ParamId(P_RENAME), 1.0)
        .unwrap();
    instance.controller.idle();
    assert_eq!(name(&instance), "Value B");
    assert!(
        events.borrow().contains(&HostEvent::ParamsChanged),
        "{:?}",
        events.borrow()
    );
    // The list is still usable: the renamed parameter keeps its id and takes edits.
    instance
        .controller
        .set_param_value(ParamId(P_VALUE), 0.25)
        .unwrap();
    assert_eq!(instance.controller.param_value(ParamId(P_VALUE)), 0.25);
}

#[test]
fn note_output_ports_are_reported() {
    assert!(instantiate(INSPECTOR).controller.has_midi_output());
    assert!(!instantiate(GAIN).controller.has_midi_output());
    // Note input ports: MIDI focus follows an editor click only to a plug-in that takes notes.
    assert!(instantiate(INSPECTOR).controller.accepts_midi());
    assert!(!instantiate(GAIN).controller.accepts_midi());
}

/// ARA discovery reads the module's `org.ara-audio.ara.factory/2` table: one factory, tied to
/// the gain plug-in, with the fixture's record values.
#[test]
fn the_clap_ara_factory_is_listed_and_read() {
    let list = ClapFormat::new()
        .ara_factories(&module())
        .expect("ARA factories");
    assert_eq!(list.len(), 1, "one ARA factory: {list:?}");
    assert_eq!(
        list[0].plugin_id.as_deref(),
        Some("com.hyperiondaw.test.gain")
    );
    let info = list[0].factory.as_ref().expect("a usable record");
    assert_eq!(info.factory_id, "org.hyperion.test.clap.ara");
    assert_eq!(info.plug_in_name, "HyperION Test CLAP ARA");
    assert_eq!(info.lowest_generation.raw(), 4);
    assert_eq!(info.highest_generation.raw(), 5);
    assert!(info.supports_host_generation());
    assert!(info.supports_audio_file_chunks);
    assert!(info.compatible_archive_ids.is_empty());
}

/// ARA 2 plug-in instance binding for CLAP: the gain plug-in is bound through
/// its ARA plug-in extension (`org.ara-audio.ara.pluginextension/2`) right after it is created,
/// with the same checks as VST3; regions and sequences go to its renderers
/// and the editor view hears the selection. The fixture logs every call (after checking each ref
/// against its graph) and asserts on a broken one. Calls for an unassigned role, repeats, and a
/// rendered region's destroy are refused before the plug-in sees them; unbinding and the
/// document's drop take everything back from the renderers.
#[test]
fn a_clap_ara_instance_is_bound_through_the_plugin_extension() {
    use hyperion_plugin_host::ara::{
        AraAudioModification, AraAudioSource, AraAudioSourceInfo, AraDocumentError, AraHostEvent,
        AraMusicalContext, AraObjectId, AraPlaybackRegion, AraRegionSequence, AraRenderer,
        AraRoles,
    };
    use std::sync::Arc;

    struct Silence;
    impl AraAudioSource for Silence {
        fn channels(&self) -> usize {
            2
        }
        fn read(&self, _: i64, out: &mut [&mut [f32]]) -> bool {
            out.iter_mut().for_each(|c| c.fill(0.0));
            true
        }
    }
    let asserts = |events: &[AraHostEvent]| -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                AraHostEvent::Assert { diagnosis, .. } => Some(diagnosis.clone()),
                _ => None,
            })
            .collect()
    };
    let log = |doc: &mut hyperion_plugin_host::ara::AraDocument| -> Vec<String> {
        let data = doc.store().unwrap().data;
        String::from_utf8(data)
            .unwrap()
            .lines()
            .skip(1)
            .map(str::to_owned)
            .collect()
    };

    let format = ClapFormat::new();
    let mut doc = format
        .ara_document(&module(), Some("com.hyperiondaw.test.gain"), "Bind")
        .unwrap()
        .expect("the ARA fixture has a factory");
    doc.begin_editing().unwrap();
    let ctx = doc
        .create_musical_context(&AraMusicalContext {
            name: "Song".into(),
            order_index: 0,
            color: None,
        })
        .unwrap();
    let seq = doc
        .create_region_sequence(&AraRegionSequence {
            name: "Vocals".into(),
            order_index: 0,
            musical_context: ctx,
            color: None,
        })
        .unwrap();
    let src = doc
        .create_audio_source(
            &AraAudioSourceInfo {
                name: None,
                persistent_id: "src-1".into(),
                sample_count: 48_000,
                sample_rate: 48_000.0,
                channel_count: 2,
                merits_64_bit_samples: false,
            },
            Arc::new(Silence),
        )
        .unwrap();
    let modification = doc
        .create_audio_modification(
            src,
            &AraAudioModification {
                name: None,
                persistent_id: "mod-1".into(),
            },
        )
        .unwrap();
    let region = doc
        .create_playback_region(
            modification,
            &AraPlaybackRegion {
                transformation_flags: 0,
                start_in_modification: 0.0,
                duration_in_modification: 1.0,
                start_in_playback: 0.0,
                duration_in_playback: 1.0,
                region_sequence: seq,
                name: None,
                color: None,
            },
        )
        .unwrap();
    doc.end_editing().unwrap();
    let built = log(&mut doc).len();

    let descriptor = find(&descriptors(), GAIN);
    let config = config();
    let player_roles = AraRoles(AraRoles::PLAYBACK_RENDERER.0 | AraRoles::EDITOR_VIEW.0);
    let (mut player, p) = format
        .instantiate_ara(&descriptor, &config, &mut doc, player_roles)
        .unwrap();
    assert_eq!(doc.binding_roles(p), Some(player_roles));
    assert_eq!(doc.binding_count(), 1);

    doc.add_to_renderer(p, AraRenderer::Playback, region)
        .unwrap();
    // While the instance renders (activated) its playback renderer does not change.
    prepare(&mut player);
    assert!(doc.binding_renders(p));
    for result in [
        doc.remove_from_renderer(p, AraRenderer::Playback, region),
        doc.unbind(p).map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(AraDocumentError::BadValue(_))),
            "refused while rendering"
        );
    }
    player.processor.release();
    assert!(!doc.binding_renders(p));
    let refused = [
        (
            doc.add_to_renderer(p, AraRenderer::Playback, region),
            "a region is added once",
        ),
        (
            doc.add_to_renderer(p, AraRenderer::Editor, region),
            "the editor renderer role is not assigned",
        ),
        (
            doc.add_to_renderer(p, AraRenderer::Playback, seq),
            "the playback renderer takes regions only",
        ),
    ];
    for (result, why) in refused {
        assert!(
            matches!(result, Err(AraDocumentError::BadValue(_))),
            "{why}"
        );
    }
    assert!(matches!(
        doc.add_to_renderer(p, AraRenderer::Playback, AraObjectId(999)),
        Err(AraDocumentError::UnknownObject(_))
    ));
    doc.begin_editing().unwrap();
    assert!(
        matches!(doc.destroy_object(region), Err(AraDocumentError::InUse(_))),
        "a rendered region stays"
    );
    doc.end_editing().unwrap();

    doc.notify_selection(p, &[region], &[seq], Some((1.0, 2.0)))
        .unwrap();
    doc.notify_selection(p, &[], &[], None).unwrap();
    assert!(matches!(
        doc.notify_selection(p, &[seq], &[], None),
        Err(AraDocumentError::UnknownObject(_))
    ));
    doc.notify_hidden_sequences(p, &[seq]).unwrap();
    doc.remove_from_renderer(p, AraRenderer::Playback, region)
        .unwrap();
    assert!(matches!(
        doc.remove_from_renderer(p, AraRenderer::Playback, region),
        Err(AraDocumentError::BadValue(_))
    ));
    doc.add_to_renderer(p, AraRenderer::Playback, region)
        .unwrap();

    // A second instance previews the region and its sequence in its editor renderer.
    let (editor, e) = format
        .instantiate_ara(&descriptor, &config, &mut doc, AraRoles::EDITOR_RENDERER)
        .unwrap();
    doc.add_to_renderer(e, AraRenderer::Editor, region).unwrap();
    doc.add_to_renderer(e, AraRenderer::Editor, seq).unwrap();
    assert!(
        matches!(
            doc.notify_hidden_sequences(e, &[seq]),
            Err(AraDocumentError::BadValue(_))
        ),
        "the editor view role is not assigned"
    );
    assert!(
        !doc.unbind(e).unwrap(),
        "the instance still holds its plug-in object"
    );
    assert_eq!(doc.binding_count(), 1);
    assert_eq!(doc.binding_roles(e), None);
    drop(editor);

    assert_eq!(
        log(&mut doc)[built..],
        [
            "bind k7 a5",
            "pr+ h5",
            "sel r[h5] s[h2] t1+2",
            "sel r[] s[] t-",
            "hide [h2]",
            "pr- h5",
            "pr+ h5",
            "bind k7 a2",
            "er+ h5",
            "es+ h2",
            "er- h5",
            "es- h2",
        ]
    );
    assert_eq!(asserts(&doc.take_events()), Vec::<String>::new());

    // The instance goes first; the document then takes the region back from its renderer before
    // it destroys the graph (the fixture asserts on a rendered region's destroy).
    drop(player);
    drop(doc);
    let next = format
        .ara_document(&module(), None, "After")
        .unwrap()
        .unwrap();
    assert_eq!(asserts(&next.take_events()), Vec::<String>::new());
}

/// ARA archive round trip for CLAP: the CLAP fixture shares the document
/// controller with the VST3 one and writes its own archive id (no compatible older ones). A
/// new document with objects of the same persistent ids gets the archived states back.
#[test]
fn a_clap_ara_archive_round_trips_into_a_new_document() {
    use hyperion_plugin_host::ara::{
        ARCHIVE_VERSION, AraArchiveBytes, AraAudioModification, AraAudioSource, AraAudioSourceInfo,
        AraDocument, AraDocumentError, AraIdMap, AraRestoreFilter, AraStoreFilter,
    };
    use std::sync::Arc;

    struct Silence;
    impl AraAudioSource for Silence {
        fn channels(&self) -> usize {
            2
        }
        fn read(&self, _: i64, out: &mut [&mut [f32]]) -> bool {
            out.iter_mut().for_each(|c| c.fill(0.0));
            true
        }
    }
    let build = |doc: &mut AraDocument, with_b: bool| {
        doc.begin_editing().unwrap();
        let mut ids = Vec::new();
        for (pid, m) in [("a", "ma"), ("b", "mb")] {
            if pid == "b" && !with_b {
                continue;
            }
            let s = doc
                .create_audio_source(
                    &AraAudioSourceInfo {
                        name: Some(format!("take {pid}")),
                        persistent_id: pid.into(),
                        sample_count: 480,
                        sample_rate: 48_000.0,
                        channel_count: 2,
                        merits_64_bit_samples: false,
                    },
                    Arc::new(Silence),
                )
                .unwrap();
            let md = doc
                .create_audio_modification(
                    s,
                    &AraAudioModification {
                        name: None,
                        persistent_id: m.into(),
                    },
                )
                .unwrap();
            ids.push((s, md));
        }
        doc.end_editing().unwrap();
        ids
    };
    let log = |doc: &mut AraDocument| -> Vec<String> {
        String::from_utf8(doc.store_archive().unwrap().data)
            .unwrap()
            .lines()
            .skip(1)
            .map(str::to_owned)
            .collect()
    };
    let new_doc = |name: &str| {
        ClapFormat::new()
            .ara_document(&module(), Some("com.hyperiondaw.test.gain"), name)
            .unwrap()
            .expect("the ARA fixture has a factory")
    };

    let mut first = new_doc("Song A");
    let ids = build(&mut first, true);
    let archive = first.store_archive().unwrap();
    assert_eq!(archive.factory_id, "org.hyperion.test.clap.ara");
    assert_eq!(archive.archive_id, "org.hyperion.test.clap.ara.archive");
    assert_eq!(archive.archive_version, ARCHIVE_VERSION);
    assert!(archive.data.starts_with(b"HYPERION-ARA-DOC:Song A"));
    assert_eq!(first.store_archive().unwrap(), archive, "deterministic");

    // Into a new document with the same persistent ids.
    let mut second = new_doc("Other");
    build(&mut second, true);
    second.restore_archive(&archive).unwrap();
    assert!(!second.is_editing());
    let restored = log(&mut second);
    for want in [
        "restored src a a",
        "restored src b b",
        "restored mod ma ma",
        "restored mod mb mb",
    ] {
        assert!(restored.iter().any(|l| l == want), "{want} in {restored:?}");
    }
    assert!(
        String::from_utf8(second.store_archive().unwrap().data)
            .unwrap()
            .starts_with("HYPERION-ARA-DOC:Song A"),
        "the document state came back"
    );

    // A graph without `b` ignores its archived state.
    let mut third = new_doc("Third");
    build(&mut third, false);
    third.restore_archive(&archive).unwrap();
    let restored = log(&mut third);
    assert!(restored.iter().any(|l| l == "restored src a a"));
    assert!(!restored.iter().any(|l| l.contains(" b ")), "{restored:?}");

    // An empty archive id means the factory's own; a foreign id, factory or envelope is refused.
    second
        .restore_archive(&AraArchiveBytes {
            archive_id: String::new(),
            ..archive.clone()
        })
        .unwrap();
    assert_eq!(
        second.restore_archive(&AraArchiveBytes {
            archive_id: "org.other.archive".into(),
            ..archive.clone()
        }),
        Err(AraDocumentError::ForeignArchive("org.other.archive".into()))
    );
    assert_eq!(
        second.restore_archive(&AraArchiveBytes {
            factory_id: "com.other.plugin".into(),
            ..archive.clone()
        }),
        Err(AraDocumentError::ForeignFactory("com.other.plugin".into()))
    );
    assert_eq!(
        second.restore_archive(&AraArchiveBytes {
            archive_version: 2,
            ..archive.clone()
        }),
        Err(AraDocumentError::ArchiveVersion(2))
    );
    assert!(!second.is_editing(), "a refused restore opens no cycle");

    // Partial persistence: source `b` and modification `mb` only, restored under another id.
    let part = first
        .store_archive_partial(&AraStoreFilter {
            document_data: false,
            audio_sources: vec![ids[1].0],
            audio_modifications: vec![ids[1].1],
        })
        .unwrap();
    assert_eq!(part.data, b"HYPERION-ARA-DOC:\nsrc b\nmod mb");
    let mut fourth = new_doc("Fourth");
    build(&mut fourth, false);
    fourth
        .restore_archive_partial(
            &part,
            &AraRestoreFilter {
                document_data: false,
                audio_sources: vec![AraIdMap {
                    archive_id: "b".into(),
                    current_id: "a".into(),
                }],
                audio_modifications: Vec::new(),
            },
        )
        .unwrap();
    assert!(log(&mut fourth).iter().any(|l| l == "restored src b a"));
}

/// ARA content readers for CLAP: the CLAP fixture shares the document
/// controller, so the same content comes back.
#[test]
fn a_clap_ara_document_reads_content() {
    let mut doc = ClapFormat::new()
        .ara_document(&module(), Some("com.hyperiondaw.test.gain"), "Content")
        .unwrap()
        .expect("the ARA fixture has a factory");
    let ids = crate::ara_content::build(&mut doc);
    crate::ara_content::check(&mut doc, &ids);
}

/// Content change notifications for CLAP: recorded inside
/// `notify_model_updates`, polled with `take_content_changes`.
#[test]
fn a_clap_ara_document_reports_content_changes() {
    let mut doc = ClapFormat::new()
        .ara_document(&module(), Some("com.hyperiondaw.test.gain"), "Changes")
        .unwrap()
        .expect("the ARA fixture has a factory");
    let ids = crate::ara_content::build(&mut doc);
    crate::ara_content::check_changes(&mut doc, &ids);
}
