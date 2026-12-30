//! MIDI Learn: legacy behaviour (learnable set, press edges, coalescing,
//! display strings, JSON persistence) and RT safety of the per-message path.

use hyperion_compat::json::{self, JsonLayout};
use hyperion_compat::var::Datum;
use hyperion_midi::learn::{
    Config, Control, LearnRouter, MAX_MAPPINGS, Mapping, MessageType, RouterAction, TargetKind,
    TransportAction, decode_learnable, describe, note_name,
};
use hyperion_testkit::rt::assert_rt_safe;

hyperion_testkit::install_rt_guard!();

fn cc(channel: u8, number: u8) -> Control {
    Control {
        kind: MessageType::Controller,
        channel,
        number,
    }
}

fn note(channel: u8, number: u8) -> Control {
    Control {
        kind: MessageType::Note,
        channel,
        number,
    }
}

fn mapping(control: Control, kind: TargetKind, track_id: i64) -> Mapping {
    Mapping {
        control,
        kind,
        track_id,
        ..Mapping::default()
    }
}

/// Collected flush output: (mapping id, control01, pressed) or a learned control.
#[derive(Debug, Default)]
struct Sink {
    applied: Vec<(i32, f32, bool)>,
    learned: Vec<Control>,
}

fn flush(router: &mut LearnRouter, now: u32) -> Sink {
    let mut sink = Sink::default();
    router.flush(now, &mut |a| match a {
        RouterAction::Learned(c) => sink.learned.push(c),
        RouterAction::Apply {
            mapping,
            control01,
            pressed,
        } => sink.applied.push((mapping.id, control01, pressed)),
    });
    sink
}

fn router_with(mappings: Vec<Mapping>) -> (LearnRouter, Vec<i32>) {
    let mut config = Config::default();
    let ids = mappings.into_iter().map(|m| config.add(m)).collect();
    let mut r = LearnRouter::new();
    r.set_config(config);
    (r, ids)
}

#[test]
fn learnable_messages() {
    let m = decode_learnable(&[0xB2, 119, 127]).unwrap();
    assert_eq!(m.control, cc(3, 119));
    assert!(m.pressed);
    for n in 120..=127 {
        assert!(decode_learnable(&[0xB0, n, 0]).is_none(), "CC {n}");
    }
    let on = decode_learnable(&[0x90, 60, 127]).unwrap();
    assert!(on.note_on && on.pressed);
    assert!((on.value - 1.0).abs() < 1e-6);
    let off = decode_learnable(&[0x90, 60, 0]).unwrap();
    assert!(!off.note_on && !off.pressed);
    assert!(off.value.abs() < 1e-6);
    assert!(!decode_learnable(&[0x80, 60, 64]).unwrap().note_on);
    let bend = decode_learnable(&[0xE1, 0x7F, 0x7F]).unwrap();
    assert_eq!(bend.control.kind, MessageType::PitchBend);
    assert_eq!(bend.control.number, 0);
    assert_eq!(bend.control.channel, 2);
    assert!((bend.value - 1.0).abs() < 1e-6 && bend.pressed);
    // Pressed means value > 0.5: 8192/16383 is just above, 8191/16383 just below.
    assert!(decode_learnable(&[0xE0, 0x00, 0x40]).unwrap().pressed);
    assert!(!decode_learnable(&[0xE0, 0x7F, 0x3F]).unwrap().pressed);
    assert!(decode_learnable(&[0xC0, 1]).is_none());
    assert!(decode_learnable(&[0xD0, 1, 0]).is_none());
    assert!(decode_learnable(&[0xA0, 1, 1]).is_none());
    assert!(decode_learnable(&[0xF8]).is_none());
}

#[test]
fn display_strings() {
    assert_eq!(describe(&cc(1, 7)), "CC 7 / Ch 1");
    assert_eq!(describe(&cc(0, 74)), "CC 74 / Ch *");
    assert_eq!(describe(&note(10, 60)), "C4 / Ch 10");
    assert_eq!(describe(&note(0, 61)), "C#4 / Ch *");
    assert_eq!(describe(&note(3, 0)), "C-1 / Ch 3");
    assert_eq!(note_name(127), "G9");
    assert_eq!(note_name(69), "A4");
    let bend = Control {
        kind: MessageType::PitchBend,
        channel: 2,
        number: 0,
    };
    assert_eq!(describe(&bend), "Pitch Bend / Ch 2");
}

#[test]
fn add_replaces_overlapping_controls_and_same_targets() {
    let mut c = Config::default();
    let a = c.add(mapping(cc(1, 7), TargetKind::Volume, 1));
    let b = c.add(mapping(cc(2, 7), TargetKind::Volume, 2));
    assert_eq!((a, b), (1, 2));
    assert_eq!(c.mappings.len(), 2);
    // Channel "any" overlaps both.
    let d = c.add(mapping(cc(0, 7), TargetKind::Pan, 3));
    assert_eq!(c.mappings.iter().map(|m| m.id).collect::<Vec<_>>(), [d]);
    // Same target (pan of track 3) on another control replaces it.
    let e = c.add(mapping(cc(1, 8), TargetKind::Pan, 3));
    assert_eq!(c.mappings.iter().map(|m| m.id).collect::<Vec<_>>(), [e]);
    assert_eq!(c.next_id, 5);
    // Parameter targets differ by slot/parameter; transport by action.
    let mut p1 = mapping(cc(1, 20), TargetKind::Parameter, 3);
    p1.slot = 0;
    p1.parameter = 1;
    let mut p2 = p1.clone();
    p2.control = cc(1, 21);
    p2.parameter = 2;
    c.add(p1);
    c.add(p2);
    let mut t1 = mapping(note(1, 40), TargetKind::Transport, 0);
    t1.action = TransportAction::Play;
    let mut t2 = mapping(note(1, 41), TargetKind::Transport, 0);
    t2.action = TransportAction::Stop;
    c.add(t1);
    c.add(t2);
    assert_eq!(c.mappings.len(), 5);
    assert!(c.remove(e));
    assert!(!c.remove(e));
    // Different message types never overlap.
    assert!(!cc(1, 40).overlaps(&note(1, 40)));
}

#[test]
fn target_value_scales_and_inverts() {
    let mut m = mapping(cc(1, 1), TargetKind::Volume, 1);
    m.minimum = 0.25;
    m.maximum = 0.75;
    assert!((m.target_value(0.0) - 0.25).abs() < 1e-6);
    assert!((m.target_value(1.0) - 0.75).abs() < 1e-6);
    assert!((m.target_value(2.0) - 0.75).abs() < 1e-6);
    m.invert = true;
    assert!((m.target_value(0.0) - 0.75).abs() < 1e-6);
    assert!((m.target_value(1.0) - 0.25).abs() < 1e-6);
    assert!(mapping(cc(1, 1), TargetKind::Transport, 0).is_button());
    assert!(!mapping(cc(1, 1), TargetKind::Macro, 0).is_button());
}

#[test]
fn mapped_controls_are_consumed_others_play() {
    let (mut r, ids) = router_with(vec![
        mapping(cc(1, 7), TargetKind::Volume, 1),
        mapping(note(0, 36), TargetKind::Mute, 2),
    ]);
    let mut input = r.add_input(64);
    assert!(input.handle_incoming(&[0xB0, 7, 64]));
    assert!(!input.handle_incoming(&[0xB1, 7, 64]), "other channel");
    assert!(!input.handle_incoming(&[0xB0, 8, 64]));
    assert!(input.handle_incoming(&[0x95, 36, 100]), "any channel");
    assert!(
        input.handle_incoming(&[0x85, 36, 0]),
        "note-off of a mapped note"
    );
    assert!(!input.handle_incoming(&[0x90, 37, 100]));
    assert!(
        !input.handle_incoming(&[0xB0, 123, 0]),
        "all notes off always passes"
    );
    let s = flush(&mut r, 5);
    assert_eq!(s.applied.len(), 2);
    assert_eq!(s.applied[0].0, ids[0]);
    assert!((s.applied[0].1 - 64.0 / 127.0).abs() < 1e-6);
    assert_eq!(s.applied[1], (ids[1], 100.0 / 127.0, true));
    assert_eq!(r.last_active_mapping(), ids[1]);
    assert_eq!(r.last_active_ms(), 5);
}

#[test]
fn channel_mode_controllers_are_never_learnable_or_mapped() {
    let (mut r, _) = router_with(vec![mapping(cc(1, 120), TargetKind::Volume, 1)]);
    let mut input = r.add_input(8);
    assert!(!input.handle_incoming(&[0xB0, 120, 0]));
    r.begin_learn();
    for n in 120..=127 {
        assert!(!input.handle_incoming(&[0xB0, n, 0]));
    }
    assert!(r.is_learning());
}

#[test]
fn learn_ignores_note_offs_and_takes_the_next_control() {
    let mut r = LearnRouter::new();
    let mut input = r.add_input(16);
    r.begin_learn();
    assert!(r.is_learning());
    assert!(input.handle_incoming(&[0x83, 50, 0]), "note-off swallowed");
    assert!(
        input.handle_incoming(&[0x93, 50, 0]),
        "velocity-0 note-on swallowed"
    );
    assert!(r.is_learning());
    assert!(flush(&mut r, 0).learned.is_empty());
    assert!(input.handle_incoming(&[0x93, 50, 99]));
    assert!(!r.is_learning());
    let s = flush(&mut r, 0);
    assert_eq!(s.learned, [note(4, 50)]);
    // Learning is over: the same note plays again.
    assert!(!input.handle_incoming(&[0x93, 50, 99]));
    assert!(flush(&mut r, 0).learned.is_empty());
}

#[test]
fn learn_first_input_wins_and_cancel_discards() {
    let mut r = LearnRouter::new();
    let mut a = r.add_input(16);
    let mut b = r.add_input(16);
    r.begin_learn();
    assert!(b.handle_incoming(&[0xE0, 0, 0x50]));
    assert!(!a.handle_incoming(&[0xB0, 1, 2]), "learning already over");
    let s = flush(&mut r, 0);
    assert_eq!(s.learned.len(), 1);
    assert_eq!(s.learned[0].kind, MessageType::PitchBend);

    r.begin_learn();
    assert!(a.handle_incoming(&[0xB0, 1, 2]));
    r.cancel_learn();
    assert!(flush(&mut r, 0).learned.is_empty());
    r.begin_learn();
    r.cancel_learn();
    assert!(!a.handle_incoming(&[0xB0, 1, 2]));
}

#[test]
fn buttons_act_on_the_press_edge() {
    let (mut r, ids) = router_with(vec![
        mapping(cc(1, 20), TargetKind::Mute, 1),
        mapping(note(1, 36), TargetKind::Solo, 2),
    ]);
    let mut input = r.add_input(64);
    for v in [0u8, 100, 110, 20, 90, 127] {
        input.handle_incoming(&[0xB0, 20, v]);
    }
    let s = flush(&mut r, 0);
    let presses: Vec<_> = s.applied.iter().map(|a| (a.0, a.2)).collect();
    assert_eq!(
        presses,
        [(ids[0], true), (ids[0], true)],
        "at 100 and at 90"
    );

    // The edge memory survives flushes: 127 was the last value, so 127 again does nothing.
    input.handle_incoming(&[0xB0, 20, 127]);
    assert!(flush(&mut r, 0).applied.is_empty());
    input.handle_incoming(&[0xB0, 20, 0]);
    input.handle_incoming(&[0xB0, 20, 64]);
    assert_eq!(flush(&mut r, 0).applied.len(), 1, "64 counts as pressed");

    // Notes: every note-on presses, note-offs never apply.
    input.handle_incoming(&[0x90, 36, 1]);
    input.handle_incoming(&[0x90, 36, 1]);
    input.handle_incoming(&[0x80, 36, 0]);
    input.handle_incoming(&[0x90, 36, 0]);
    let s = flush(&mut r, 0);
    assert_eq!(s.applied.len(), 2);
    assert!(s.applied.iter().all(|a| a.0 == ids[1] && a.2));

    // A new config resets the edge memory.
    let config = r.config().clone();
    r.set_config(config);
    input.handle_incoming(&[0xB0, 20, 127]);
    assert_eq!(flush(&mut r, 0).applied.len(), 1);
}

#[test]
fn continuous_values_coalesce_per_flush() {
    let (mut r, ids) = router_with(vec![
        mapping(cc(1, 7), TargetKind::Volume, 1),
        mapping(cc(1, 10), TargetKind::Pan, 1),
        mapping(
            Control {
                kind: MessageType::PitchBend,
                channel: 1,
                number: 0,
            },
            TargetKind::Macro,
            0,
        ),
    ]);
    let mut input = r.add_input(64);
    input.handle_incoming(&[0xB0, 7, 10]);
    input.handle_incoming(&[0xB0, 10, 1]);
    input.handle_incoming(&[0xB0, 7, 20]);
    input.handle_incoming(&[0xE0, 0x7F, 0x7F]);
    input.handle_incoming(&[0xB0, 7, 127]);
    let s = flush(&mut r, 0);
    let got: Vec<_> = s.applied.iter().map(|a| (a.0, a.1)).collect();
    assert_eq!(
        got,
        [(ids[1], 1.0 / 127.0), (ids[2], 1.0), (ids[0], 1.0)],
        "latest value per mapping, in order of their last event"
    );
    input.handle_incoming(&[0xB0, 7, 5]);
    assert_eq!(flush(&mut r, 0).applied.len(), 1);
}

#[test]
fn full_ring_counts_drops_and_dead_inputs_are_removed() {
    let (mut r, _) = router_with(vec![mapping(cc(1, 7), TargetKind::Volume, 1)]);
    let mut input = r.add_input(2);
    for v in 0..5 {
        assert!(
            input.handle_incoming(&[0xB0, 7, v]),
            "consumed even when dropped"
        );
    }
    assert_eq!(r.dropped_events(), 3);
    assert_eq!(r.input_count(), 1);
    drop(input);
    assert_eq!(flush(&mut r, 0).applied.len(), 1);
    assert_eq!(r.input_count(), 0);
}

#[test]
fn removed_mapping_stops_consuming() {
    let (mut r, ids) = router_with(vec![mapping(cc(1, 7), TargetKind::Volume, 1)]);
    let mut input = r.add_input(8);
    let mut config = r.config().clone();
    config.remove(ids[0]);
    r.set_config(config);
    assert!(!input.handle_incoming(&[0xB0, 7, 1]));
}

// ------------------------------------------------------------------ JSON --

/// What the legacy app writes for a two-mapping config (its JSON text, project layout).
const LEGACY_JSON: &str = "{\r\n  \"version\": 1,\r\n  \"mappings\": [\r\n    {\r\n      \"id\": 3,\r\n      \"type\": 0,\r\n      \"channel\": 1,\r\n      \"number\": 7,\r\n      \"kind\": 0,\r\n      \"track\": 4294967297,\r\n      \"slot\": -1,\r\n      \"parameter\": -1,\r\n      \"paramId\": \"\",\r\n      \"action\": 0,\r\n      \"macro\": 0,\r\n      \"min\": 0.0,\r\n      \"max\": 1.0,\r\n      \"invert\": false,\r\n      \"label\": \"Bass: Volume\"\r\n    },\r\n    {\r\n      \"id\": 5,\r\n      \"type\": 1,\r\n      \"channel\": 0,\r\n      \"number\": 36,\r\n      \"kind\": 5,\r\n      \"track\": 2,\r\n      \"slot\": 1,\r\n      \"parameter\": 4,\r\n      \"paramId\": \"cutoff\",\r\n      \"action\": 0,\r\n      \"macro\": 0,\r\n      \"min\": 0.25,\r\n      \"max\": 0.75,\r\n      \"invert\": true,\r\n      \"label\": \"Synth: Cutoff\"\r\n    }\r\n  ],\r\n  \"nextId\": 6\r\n}";

#[test]
fn legacy_json_loads_and_rewrites_byte_identical() {
    let v = json::parse(LEGACY_JSON).unwrap();
    let c = Config::from_var(&v);
    assert_eq!(c.next_id, 6);
    assert_eq!(c.mappings.len(), 2);
    let a = &c.mappings[0];
    assert_eq!(a.id, 3);
    assert_eq!(a.control, cc(1, 7));
    assert_eq!(a.track_id, 4_294_967_297);
    assert_eq!((a.slot, a.parameter), (-1, -1));
    assert_eq!(a.label, "Bass: Volume");
    let b = &c.mappings[1];
    assert_eq!(b.control, note(0, 36));
    assert_eq!(b.kind, TargetKind::Parameter);
    assert_eq!(b.stable_parameter_id, "cutoff");
    assert!((b.minimum - 0.25).abs() < 1e-6 && (b.maximum - 0.75).abs() < 1e-6);
    assert!(b.invert);
    let text = json::to_string(&c.to_var(), &JsonLayout::project());
    assert_eq!(text, LEGACY_JSON);
    assert_eq!(Config::from_var(&json::parse(&text).unwrap()), c);
}

#[test]
fn json_value_types_match_legacy() {
    let mut c = Config::default();
    c.add(mapping(cc(1, 7), TargetKind::Volume, 2));
    let v = c.to_var();
    let m = v.member("mappings").at(0);
    assert!(v.member("version").is_i32());
    assert!(v.member("nextId").is_i32());
    assert!(m.member("track").is_i64(), "track is a 64-bit integer");
    assert!(m.member("min").is_f64() && m.member("max").is_f64());
    assert!(m.member("invert").is_bool());
    assert!(m.member("paramId").is_string());
    let keys: Vec<_> = m.as_object().unwrap().iter().map(|(k, _)| k).collect();
    assert_eq!(
        keys,
        [
            "id",
            "type",
            "channel",
            "number",
            "kind",
            "track",
            "slot",
            "parameter",
            "paramId",
            "action",
            "macro",
            "min",
            "max",
            "invert",
            "label"
        ]
    );
}

#[test]
fn loading_clamps_defaults_and_caps() {
    let text = r#"{"mappings": [
        {"id": 2, "type": 7, "channel": 40, "number": 300, "kind": 12, "action": 9, "min": 2.5, "max": -1, "track": "12"},
        {"id": 0, "type": 1},
        {"id": -4},
        "not an object",
        {"id": 9, "type": -3, "channel": -2, "number": -1, "kind": -1, "action": -5, "invert": 1, "label": 42}
    ], "nextId": 3}"#;
    let c = Config::from_var(&json::parse(text).unwrap());
    assert_eq!(c.mappings.len(), 2);
    let a = &c.mappings[0];
    assert_eq!(a.control.kind, MessageType::PitchBend);
    assert_eq!((a.control.channel, a.control.number), (16, 127));
    assert_eq!(a.kind, TargetKind::Macro);
    assert_eq!(a.action, TransportAction::ReturnToStart);
    assert!((a.minimum - 1.0).abs() < 1e-6 && a.maximum.abs() < 1e-6);
    assert_eq!(a.track_id, 12);
    assert_eq!(
        (a.slot, a.parameter),
        (-1, -1),
        "missing slot/parameter default to -1"
    );
    let b = &c.mappings[1];
    assert_eq!(b.control, cc(0, 0));
    assert_eq!(b.kind, TargetKind::Volume);
    assert_eq!(b.action, TransportAction::PlayStop);
    assert!(b.invert);
    assert_eq!(b.label, "42");
    assert!((b.maximum - 1.0).abs() < 1e-6, "missing max is 1");
    assert_eq!(c.next_id, 10, "raised above the highest id");

    let kept =
        Config::from_var(&json::parse(r#"{"mappings": [{"id": 1}], "nextId": 40}"#).unwrap());
    assert_eq!(kept.next_id, 40);

    assert_eq!(Config::from_var(&Datum::Nil), Config::default());
    assert_eq!(Config::from_var(&Datum::from(5)), Config::default());

    let many: Vec<String> = (1..=1100).map(|i| format!("{{\"id\": {i}}}")).collect();
    let big = format!("{{\"mappings\": [{}]}}", many.join(","));
    let c = Config::from_var(&json::parse(&big).unwrap());
    assert_eq!(c.mappings.len(), MAX_MAPPINGS);
    assert_eq!(c.next_id, 1025);
}

#[test]
fn router_round_trips_through_persistence() {
    let mut c = Config::default();
    c.add(mapping(cc(5, 11), TargetKind::Volume, 9));
    let loaded = Config::from_var(
        &json::parse(&json::to_string(&c.to_var(), &JsonLayout::project())).unwrap(),
    );
    let mut r = LearnRouter::new();
    r.set_config(loaded);
    let mut input = r.add_input(4);
    assert!(input.handle_incoming(&[0xB4, 11, 3]));
}

// ------------------------------------------------------------------- RT --

#[test]
fn per_message_path_is_rt_safe() {
    let (mut r, _) = router_with(vec![
        mapping(cc(0, 7), TargetKind::Volume, 1),
        mapping(note(1, 36), TargetKind::Mute, 2),
    ]);
    let mut input = r.add_input(4096);
    let messages: [&[u8]; 6] = [
        &[0xB0, 7, 1],
        &[0xB3, 7, 99],
        &[0x90, 36, 100],
        &[0x80, 36, 0],
        &[0x90, 60, 100],
        &[0xB0, 123, 0],
    ];
    let mut consumed = 0;
    assert_rt_safe(|| {
        for _ in 0..100 {
            for m in messages {
                if input.handle_incoming(m) {
                    consumed += 1;
                }
            }
        }
    });
    assert_eq!(consumed, 400);
    r.begin_learn();
    let learned = assert_rt_safe(|| {
        let a = input.handle_incoming(&[0x80, 1, 0]);
        let b = input.handle_incoming(&[0x91, 1, 9]);
        a && b
    });
    assert!(learned);
    assert_eq!(flush(&mut r, 0).learned, [note(2, 1)]);
}
