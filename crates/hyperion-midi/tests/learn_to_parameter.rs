//! MIDI CC -> plug-in parameter through the whole learn layer (USER_BACKLOG A8, MIDI side): raw
//! controller bytes on the MIDI thread (`LearnInput::handle_incoming`), the control-thread flush
//! (`LearnRouter::flush`) and target resolution (`learn::apply::resolve`) give the parameter
//! command the engine applies. What happens after the command (the plug-in host writing the
//! parameter) belongs to the engine and the plug-in host.

use hyperion_midi::learn::apply::{
    LearnCommand, LearnTargets, ParameterTarget, SlotState, TrackFlag, resolve,
};
use hyperion_midi::learn::{
    Config, Control, DEFAULT_INPUT_CAPACITY, LearnRouter, Mapping, MessageType, RouterAction,
    TargetKind,
};

/// Track 1, slot 0 holds a plug-in with parameters "gain", "cutoff", "res" (in `order`).
struct Session {
    order: Vec<&'static str>,
}

impl LearnTargets for Session {
    fn has_track(&self, track_id: i64) -> bool {
        track_id == 1
    }
    fn track_flag(&self, _: i64, _: TrackFlag) -> bool {
        false
    }
    fn slot_state(&self, track_id: i64, slot: usize) -> SlotState {
        if track_id == 1 && slot == 0 {
            SlotState::Plugin {
                parameter_count: self.order.len(),
            }
        } else {
            SlotState::Missing
        }
    }
    fn parameter_has_id(&self, _: i64, _: usize, index: usize, stable_id: &str) -> bool {
        self.order.get(index) == Some(&stable_id)
    }
}

fn cc_mapping(number: u8, parameter: i32, id: &str) -> Mapping {
    Mapping {
        control: Control {
            kind: MessageType::Controller,
            channel: 1,
            number,
        },
        kind: TargetKind::Parameter,
        track_id: 1,
        slot: 0,
        parameter,
        stable_parameter_id: id.to_owned(),
        ..Mapping::default()
    }
}

/// Sends `values` of CC `number` (channel 1) in one MIDI-thread burst, flushes once and returns
/// the resolved parameter commands as (index, value).
fn run(
    router: &mut LearnRouter,
    input: &mut hyperion_midi::learn::LearnInput,
    session: &Session,
    number: u8,
    values: &[u8],
) -> Vec<(i32, f32)> {
    for &v in values {
        assert!(
            input.handle_incoming(&[0xB0, number, v]),
            "mapped CC is consumed"
        );
    }
    let mut out = Vec::new();
    router.flush(0, &mut |a| {
        if let RouterAction::Apply {
            mapping, control01, ..
        } = a
            && let Some(LearnCommand::Parameter {
                index,
                value,
                target,
                ..
            }) = resolve(mapping, control01, session)
        {
            assert_eq!(target, ParameterTarget::Plugin);
            out.push((index, value));
        }
    });
    out
}

fn setup(mapping: Mapping) -> (LearnRouter, hyperion_midi::learn::LearnInput) {
    let mut config = Config::default();
    config.add(mapping);
    let mut router = LearnRouter::new();
    router.set_config(config);
    let input = router.add_input(DEFAULT_INPUT_CAPACITY);
    (router, input)
}

#[test]
fn every_cc_value_reaches_the_parameter_in_order_with_exact_ends() {
    let session = Session {
        order: vec!["gain", "cutoff", "res"],
    };
    let (mut router, mut input) = setup(cc_mapping(74, 1, "cutoff"));
    let mut last = -1.0f32;
    for v in 0..=127u8 {
        let got = run(&mut router, &mut input, &session, 74, &[v]);
        assert_eq!(got.len(), 1, "one command per flush (CC {v})");
        let (index, value) = got[0];
        assert_eq!(index, 1);
        assert!(value > last, "monotonic: CC {v} -> {value} after {last}");
        assert!(
            (value - f32::from(v) / 127.0).abs() < 1e-6,
            "CC {v} -> {value}"
        );
        last = value;
    }
    // The ends are exact: CC 0 is the parameter's minimum, CC 127 its maximum.
    let ends = run(&mut router, &mut input, &session, 74, &[0]);
    assert_eq!(ends[0].1.to_bits(), 0.0f32.to_bits());
    let ends = run(&mut router, &mut input, &session, 74, &[127]);
    assert_eq!(ends[0].1.to_bits(), 1.0f32.to_bits());
}

#[test]
fn a_burst_between_flushes_lands_on_the_last_value() {
    let session = Session {
        order: vec!["gain", "cutoff", "res"],
    };
    let (mut router, mut input) = setup(cc_mapping(74, 1, "cutoff"));
    let got = run(&mut router, &mut input, &session, 74, &[10, 50, 90, 64]);
    assert_eq!(got.len(), 1, "coalesced to one write per flush");
    assert!((got[0].1 - 64.0 / 127.0).abs() < 1e-6);
}

#[test]
fn range_window_and_invert_shape_the_parameter_value() {
    let session = Session {
        order: vec!["gain", "cutoff", "res"],
    };
    let mut m = cc_mapping(74, 1, "cutoff");
    m.minimum = 0.25;
    m.maximum = 0.75;
    m.invert = true;
    let (mut router, mut input) = setup(m);
    let low = run(&mut router, &mut input, &session, 74, &[0]);
    assert!((low[0].1 - 0.75).abs() < 1e-6, "inverted: CC 0 -> max");
    let high = run(&mut router, &mut input, &session, 74, &[127]);
    assert!((high[0].1 - 0.25).abs() < 1e-6, "inverted: CC 127 -> min");
}

#[test]
fn the_parameter_follows_its_id_when_the_plugin_reorders_and_stops_when_it_is_gone() {
    let (mut router, mut input) = setup(cc_mapping(74, 1, "cutoff"));
    // The plug-in's parameter list changed (update or preset): cutoff moved to index 2.
    let moved = Session {
        order: vec!["gain", "res", "cutoff"],
    };
    let got = run(&mut router, &mut input, &moved, 74, &[100]);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, 2, "written to cutoff at its new index");
    // Another plug-in in the slot: no parameter carries the id, nothing is written (the legacy
    // app wrote index 1 here, whatever that parameter was).
    let other = Session {
        order: vec!["drive", "tone", "level"],
    };
    assert!(run(&mut router, &mut input, &other, 74, &[100]).is_empty());
}

#[test]
fn unmapped_controllers_keep_playing() {
    let (_router, mut input) = setup(cc_mapping(74, 1, "cutoff"));
    // CC 1 (mod wheel) is not mapped: it goes on to the instrument.
    assert!(!input.handle_incoming(&[0xB0, 1, 64]));
    // The mapped CC on another channel is a different control.
    assert!(!input.handle_incoming(&[0xB1, 74, 64]));
}
