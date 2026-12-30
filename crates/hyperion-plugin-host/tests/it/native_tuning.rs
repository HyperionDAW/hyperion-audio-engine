//! Native per-note tuning: an MPE stream (zone announcement, a bent member-channel note) goes
//! through the engine's tuning path (`hyperion_midi::mpe::NoteTuner`, chosen by
//! `MpeProfile::native_tuning`) into the VST3 and CLAP inspector fixtures, which echo every
//! event they get. The tuning arrives as a note expression on the note, with its id; no member
//! bend does. A plug-in without the tuning expression keeps the MPE channel bends.

use crate::rig;

use hyperion_core::event::scale;
use hyperion_core::{Event, EventBody, NoteExpression, NoteId};
use hyperion_midi::mpe::{ChainMpeState, MpeZone, NoteTuner, ZoneKind, zone_setup_messages};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginFormat, PluginInstance, Vst3Format,
};
use rig::{BLOCK, RATE, Rig, fixture, prepare};

/// The member channel (0-based) of the bent note.
const MEMBER: u8 = 2;
const KEY: u8 = 62;
/// 14-bit bends: before the note and while it is held.
const BEND_BEFORE: u16 = 9_000;
const BEND_HELD: u16 = 6_000;
/// VST3 inspector: the parameter `IMidiMapping` maps pitch bend to, echoed at `ECHO + 6`.
const VST3_BEND_ECHO: u32 = 10_006;

fn instantiate(format: &dyn PluginFormat, module: &str, name: &str) -> PluginInstance {
    let list = format.scan(&fixture(module)).unwrap();
    let descriptor = list
        .iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("{name} not in {list:?}"))
        .clone();
    format
        .instantiate(
            &descriptor,
            &InstantiateConfig {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                layout: None,
                all_output_buses: false,
            },
        )
        .unwrap()
}

/// The clip player's stream: zone announcement on channel 0, then on the member channel a
/// bend, the note (no id), another bend and the note-off.
fn mpe_stream() -> (ChainMpeState, Vec<Event>) {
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
    let mut state = ChainMpeState::new();
    state.track(&zone);
    let bend = |frame, v14| {
        Event::new(
            frame,
            EventBody::PitchBend {
                channel: MEMBER,
                value: scale::up14(v14),
            },
        )
    };
    let notes = vec![
        bend(2, BEND_BEFORE),
        Event::new(
            2,
            EventBody::NoteOn {
                channel: MEMBER,
                key: KEY,
                velocity: 0.75,
                note_id: -1,
                tuning: 0.0,
            },
        ),
        bend(10, BEND_HELD),
        Event::new(
            20,
            EventBody::NoteOff {
                channel: MEMBER,
                key: KEY,
                velocity: 0.5,
                note_id: -1,
            },
        ),
    ];
    (state, notes)
}

/// The semitones a 14-bit bend means on a 48-semitone member channel.
fn semitones(v14: u16) -> f64 {
    (f64::from(v14) - 8192.0) / 8191.0 * 48.0
}

/// What the plug-in hears of the stream: the tuning path when its profile asks for it, the
/// stream unchanged otherwise (both fixtures hear every MIDI byte or map the bend).
fn heard(instance: &PluginInstance) -> Vec<Event> {
    let (state, notes) = mpe_stream();
    if !instance.controller.mpe_profile().native_tuning {
        return notes;
    }
    let mut out = Vec::new();
    NoteTuner::new().tune(&state, &notes, |_| false, &mut |e| out.push(e));
    out
}

/// Runs `events` through the instance; returns the echoed events other than parameters.
fn echoed(instance: &mut PluginInstance, rig: &mut Rig, events: &[Event]) -> Vec<(u32, EventBody)> {
    rig.run(instance.processor.as_mut(), 32, events);
    rig.events_out
        .as_slice()
        .iter()
        .filter(|e| !matches!(e.body, EventBody::Param { .. }))
        .map(|e| (e.frame, e.body))
        .collect()
}

/// The note's id and its tuning expressions `(frame, semitones)` among `echoed` (matched by the
/// id: a VST3 note expression carries no key); panics when the note did not arrive.
fn tuning_of(echoed: &[(u32, EventBody)]) -> (NoteId, Vec<(u32, f64)>) {
    let id = echoed
        .iter()
        .find_map(|(_, b)| match *b {
            EventBody::NoteOn {
                key: KEY, note_id, ..
            } => Some(note_id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no note: {echoed:?}"));
    let tunings = echoed
        .iter()
        .filter_map(|&(frame, b)| match b {
            EventBody::NoteExpression {
                note_id,
                kind: NoteExpression::Tuning,
                value,
                ..
            } if note_id == id => Some((frame, value)),
            _ => None,
        })
        .collect();
    (id, tunings)
}

fn assert_tuned(echoed: &[(u32, EventBody)]) {
    let (id, tunings) = tuning_of(echoed);
    assert!(id >= 0, "the note got an id: {echoed:?}");
    assert_eq!(
        tunings.len(),
        2,
        "at the note and at the held bend: {echoed:?}"
    );
    assert_eq!(tunings[0].0, 2);
    assert!(
        (tunings[0].1 - semitones(BEND_BEFORE)).abs() < 1e-6,
        "{tunings:?}"
    );
    assert_eq!(tunings[1].0, 10);
    assert!(
        (tunings[1].1 - semitones(BEND_HELD)).abs() < 1e-6,
        "{tunings:?}"
    );
    assert!(
        echoed.iter().any(|(_, b)| matches!(
            *b,
            EventBody::NoteOff { key: KEY, note_id, .. } if note_id == id
        )),
        "the note-off ends the same note: {echoed:?}"
    );
}

/// VST3: the inspector lists `kTuningTypeID` in `INoteExpressionController`, so the bends
/// arrive as tuning note expressions (`kNoteExpressionValueEvent`) and never reach the bend
/// parameter `IMidiMapping` maps.
#[test]
fn vst3_tuning_arrives_as_note_expression() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "hyperion_test_vst3", "HyperION Test Inspector");
    assert!(instance.controller.mpe_profile().native_tuning);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let events = heard(&instance);
    let echoed = echoed(&mut instance, &mut rig, &events);
    assert_tuned(&echoed);
    assert!(
        rig.params_out(VST3_BEND_ECHO).is_empty(),
        "no channel bend reached the plug-in"
    );
}

/// CLAP: the inspector's note port prefers CLAP note events, so the bends arrive as
/// `CLAP_NOTE_EXPRESSION_TUNING`. Its MIDI-only twin has no tuning expression: it keeps the
/// MPE member-channel bends as MIDI.
#[test]
fn clap_tuning_arrives_as_note_expression_and_midi_ports_keep_mpe() {
    let format = ClapFormat::new();
    let mut native = instantiate(
        &format,
        "hyperion_test_clap",
        "HyperION Test CLAP Inspector",
    );
    assert!(native.controller.mpe_profile().native_tuning);
    let layout = prepare(&mut native);
    let mut rig = Rig::new(&layout);
    let events = heard(&native);
    let echoed_native = echoed(&mut native, &mut rig, &events);
    assert_tuned(&echoed_native);
    assert!(
        !echoed_native.iter().any(|(_, b)| matches!(
            *b,
            EventBody::Midi1 { bytes, .. } if bytes[0] & 0xF0 == 0xE0
        )),
        "no channel bend: {echoed_native:?}"
    );

    let mut midi = instantiate(
        &format,
        "hyperion_test_clap",
        "HyperION Test CLAP Inspector MIDI",
    );
    assert!(!midi.controller.mpe_profile().native_tuning);
    let layout = prepare(&mut midi);
    let mut rig = Rig::new(&layout);
    let events = heard(&midi);
    let echoed_midi = echoed(&mut midi, &mut rig, &events);
    let bends: Vec<_> = echoed_midi
        .iter()
        .filter_map(|&(frame, b)| match b {
            EventBody::Midi1 { bytes, .. } if bytes[0] == 0xE0 | MEMBER => Some(frame),
            _ => None,
        })
        .collect();
    assert_eq!(
        bends,
        [2, 10],
        "MPE bends on the member channel: {echoed_midi:?}"
    );
    assert!(
        !echoed_midi
            .iter()
            .any(|(_, b)| matches!(b, EventBody::NoteExpression { .. })),
        "{echoed_midi:?}"
    );
}
