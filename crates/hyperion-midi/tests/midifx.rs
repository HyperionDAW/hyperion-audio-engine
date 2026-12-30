//! Live MIDI FX chain: the checks of the legacy test program (MIDI FX and the project
//! hook check), all-notes-off, structural edits, transport stop, knob changes while keys are
//! held, sample accuracy, hosted units, state and real-time safety.

#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    reason = "test helpers: bounded frame counts and loop indices"
)]

use std::any::Any;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use hyperion_core::event::{Event, EventBody, EventBuffer};
use hyperion_midi::cc;
use hyperion_midi::midifx::{
    HostedControl, HostedInstance, HostedUnit, MAX_UNITS, MidiFxChain, MidiFxProcessor, Position,
    UnitRecord, UnitType,
};
use hyperion_testkit::rt::assert_rt_safe;

hyperion_testkit::install_rt_guard!();

const SR: f64 = 48_000.0;
const N: usize = 512;

fn on(frame: u32, key: u8, velocity: u8) -> Event {
    Event::new(
        frame,
        EventBody::NoteOn {
            channel: 0,
            key,
            velocity: f32::from(velocity) / 127.0,
            note_id: -1,
            tuning: 0.0,
        },
    )
}

fn off(frame: u32, key: u8) -> Event {
    Event::new(
        frame,
        EventBody::NoteOff {
            channel: 0,
            key,
            velocity: 0.0,
            note_id: -1,
        },
    )
}

fn control(frame: u32, controller: u8) -> Event {
    Event::new(
        frame,
        EventBody::ControlChange {
            channel: 0,
            controller,
            value: 0,
        },
    )
}

/// `(frame, note, velocity)` of the note events, velocity 0 = note-off (the probe's `collect`).
fn collect(buf: &EventBuffer) -> Vec<(u32, u8, u8)> {
    buf.as_slice()
        .iter()
        .filter_map(|e| match e.body {
            EventBody::NoteOn { key, velocity, .. } => {
                Some((e.frame, key, (velocity * 127.0).round() as u8))
            }
            EventBody::NoteOff { key, .. } => Some((e.frame, key, 0)),
            _ => None,
        })
        .collect()
}

/// The probe's play head.
#[derive(Debug, Clone, Copy)]
struct Head {
    playing: bool,
    bpm: f64,
    ppq: f64,
}

impl Head {
    fn new() -> Self {
        Self {
            playing: false,
            bpm: 120.0,
            ppq: 0.0,
        }
    }

    fn pos(self) -> Position {
        Position {
            playing: self.playing,
            bpm: self.bpm,
            ppq: Some(self.ppq),
        }
    }

    fn advance(&mut self) {
        self.ppq += N as f64 * self.bpm / (60.0 * SR);
    }
}

struct Rig {
    chain: MidiFxChain,
    fx: MidiFxProcessor,
    buf: EventBuffer,
}

impl Rig {
    fn new() -> Self {
        let (chain, mut fx) = MidiFxChain::new();
        fx.prepare(SR);
        Self {
            chain,
            fx,
            buf: EventBuffer::with_capacity(4096),
        }
    }

    /// Runs one block with `events` and returns the note events out.
    fn run(&mut self, events: &[Event], pos: Position) -> Vec<(u32, u8, u8)> {
        self.buf.clear();
        for e in events {
            self.buf.push(*e).unwrap();
        }
        // Every block of every test runs under the real-time guard.
        let (fx, buf) = (&mut self.fx, &mut self.buf);
        assert_rt_safe(|| fx.process(buf, N, pos));
        collect(&self.buf)
    }
}

fn notes(events: &[(u32, u8, u8)]) -> BTreeSet<u8> {
    events.iter().map(|e| e.1).collect()
}

// ------------------------------------------------------------------ the 1.x checks of the MIDI
// effects

#[test]
fn transpose_plays_at_the_same_sample_and_releases_what_it_started() {
    let mut r = Rig::new();
    let head = Head::new();
    r.chain.set_type(0, UnitType::Transpose);
    r.chain.set_param(0, 0, 7.0);
    let c = r.run(&[on(10, 60, 100)], head.pos());
    assert!(
        c.len() == 1 && c[0].1 == 67 && c[0].0 == 10,
        "Transpose +7: C4 plays G4 at the same sample: {c:?}"
    );
    r.chain.set_param(0, 0, 5.0); // knob moves while the key is held
    let c = r.run(&[off(0, 60)], head.pos());
    assert!(
        c.len() == 1 && c[0].1 == 67 && c[0].2 == 0,
        "Note-off releases the note it started, not the new setting: {c:?}"
    );
}

#[test]
fn chord_adds_third_and_fifth_and_releases_every_note() {
    let mut r = Rig::new();
    let head = Head::new();
    r.chain.set_type(0, UnitType::Chord); // Major default
    let c = r.run(&[on(0, 60, 100)], head.pos());
    assert_eq!(
        notes(&c),
        BTreeSet::from([60, 64, 67]),
        "Chord (Major) adds the third and fifth"
    );
    let c = r.run(&[off(0, 60)], head.pos());
    assert!(
        c.len() == 3 && r.chain.sounding_count() == 0,
        "Chord releases every note it added: {c:?}"
    );
}

#[test]
fn scale_snaps_c_sharp_to_d_and_keeps_e() {
    let mut r = Rig::new();
    r.chain.set_type(0, UnitType::Scale); // C major, nearest
    let c = r.run(&[on(0, 61, 90), on(1, 64, 90)], Head::new().pos());
    assert!(
        c.len() == 2 && c[0].1 == 62 && c[1].1 == 64,
        "Scale (C major) snaps C# to D, keeps E: {c:?}"
    );
}

#[test]
fn velocity_fixed_64() {
    let mut r = Rig::new();
    r.chain.set_type(0, UnitType::Velocity);
    r.chain.set_param(0, 5, 64.0); // fixed
    let c = r.run(&[on(0, 60, 127)], Head::new().pos());
    assert!(c.len() == 1 && c[0].2 == 64, "Velocity (fixed 64): {c:?}");
}

#[test]
fn arpeggiator_grid_release_transport_stop_and_unit_removal() {
    // Arpeggiator: Up, 1/16, 1 octave on C-E-G for one bar at 120 BPM while playing.
    let mut r = Rig::new();
    r.chain.set_type(0, UnitType::Arpeggiator);
    let mut head = Head {
        playing: true,
        bpm: 120.0,
        ppq: 0.0,
    };
    let mut midi = vec![on(0, 60, 100), on(0, 64, 100), on(0, 67, 100)];
    let mut ons = Vec::new();
    let blocks = (2.0 * SR / N as f64).ceil() as usize; // one bar = 2 s
    for _ in 0..blocks {
        for (frame, note, velocity) in r.run(&midi, head.pos()) {
            if velocity > 0 && head.ppq + f64::from(frame) * 2.0 / SR < 4.0 - 1.0e-3 {
                ons.push(note);
            }
        }
        midi.clear();
        head.advance();
    }
    let pattern = ons.len() == 16
        && ons
            .iter()
            .enumerate()
            .all(|(i, &n)| n == [60, 64, 67][i % 3]);
    assert!(
        pattern,
        "Arpeggiator Up 1/16 plays 16 steps C-E-G per bar: {} steps {ons:?}",
        ons.len()
    );

    let mut midi = vec![off(0, 60), off(0, 64), off(0, 67)];
    for _ in 0..8 {
        r.run(&midi, head.pos());
        midi.clear();
        head.advance();
    }
    assert_eq!(
        r.chain.sounding_count(),
        0,
        "Arpeggiator leaves no hanging note after release"
    );

    // Transport stop with keys held: everything released.
    let mut midi = vec![on(0, 60, 100), on(0, 64, 100)];
    for _ in 0..10 {
        r.run(&midi, head.pos());
        midi.clear();
        head.advance();
    }
    head.playing = false;
    let c = r.run(&[], head.pos());
    let offs = c.iter().any(|e| e.2 == 0);
    assert!(
        r.chain.sounding_count() == 0 || offs,
        "Transport stop releases arpeggiated notes"
    );

    // Removing the unit while notes sound releases them.
    head.playing = true;
    for _ in 0..6 {
        r.run(&[], head.pos());
        head.advance();
    }
    r.chain.set_type(0, UnitType::None);
    r.run(&[], head.pos());
    assert_eq!(
        r.chain.sounding_count(),
        0,
        "Removing a unit releases what it was playing"
    );
}

#[test]
fn project_unit_records_build_the_chain() {
    let state = hyperion_compat::base64::encode(&[1, 2, 3]);
    let velocity = [(0, 150.0), (5, 500.0), (3, f32::NAN), (40, 1.0)];
    let records = [
        UnitRecord {
            slot: 0,
            type_name: "Velocity",
            enabled: true,
            params: &velocity,
            state_base64: None,
        },
        UnitRecord {
            slot: 1,
            type_name: "FutureUnit",
            enabled: true,
            params: &[],
            state_base64: None,
        },
        UnitRecord {
            slot: 9,
            type_name: "Transpose",
            enabled: true,
            params: &[],
            state_base64: None,
        },
        UnitRecord {
            slot: 2,
            type_name: "HyperArp",
            enabled: true,
            params: &[],
            state_base64: Some(&state),
        },
        UnitRecord {
            slot: 3,
            type_name: "Transpose",
            enabled: false,
            params: &[],
            state_base64: None,
        },
    ];
    let (mut chain, _fx) = MidiFxChain::new();
    chain.load_units(records);
    assert_eq!(chain.unit_type(0), UnitType::Velocity);
    assert_eq!(chain.param(0, 0), 150.0);
    assert_eq!(chain.param(0, 5), 127.0, "limited to the range");
    assert_eq!(chain.param(0, 3), 127.0, "NaN keeps the default");
    assert_eq!(chain.param(0, 1), 0.0, "missing index keeps the default");
    assert_eq!(chain.unit_type(1), UnitType::None, "unknown type skipped");
    assert_eq!(chain.unit_type(2), UnitType::HyperArp);
    assert!(chain.unit_type(3) == UnitType::Transpose && !chain.is_enabled(3));
    // Without a hosted-unit factory the state waits in the slot and is saved back unchanged.
    assert!(
        chain
            .to_xml_string()
            .contains(&format!("state=\"{state}\""))
    );
    // The XML path reads the same records.
    let (mut copy, _fx2) = MidiFxChain::new();
    copy.from_xml(&chain.to_xml());
    assert_eq!(copy.to_xml_string(), chain.to_xml_string());
}

#[test]
fn chain_state_round_trips_and_move_keeps_settings() {
    let (mut chain, _fx) = MidiFxChain::new();
    chain.set_type(0, UnitType::Arpeggiator);
    chain.set_param(0, 1, 3.0);
    chain.set_type(2, UnitType::Scale);
    chain.set_param(2, 0, 9.0);
    chain.set_enabled(2, false);
    let (mut copy, _fx2) = MidiFxChain::new();
    copy.from_xml(&chain.to_xml());
    assert_eq!(
        copy.to_xml_string(),
        chain.to_xml_string(),
        "MIDI FX chain state round trips"
    );
    chain.move_unit(2, 0);
    assert!(
        chain.unit_type(0) == UnitType::Scale
            && chain.unit_type(1) == UnitType::Arpeggiator
            && !chain.is_enabled(0),
        "Unit move keeps settings"
    );
    assert_eq!(chain.param(0, 0), 9.0);
    assert_eq!(chain.param(1, 1), 3.0);
}

#[test]
fn six_unit_chain_is_rt_safe_and_cheap() {
    // CPU: six units on a dense stream (probe threshold: < 200 us per 512 block).
    let mut r = Rig::new();
    let types = [
        UnitType::Transpose,
        UnitType::Scale,
        UnitType::Chord,
        UnitType::Velocity,
        UnitType::Humanize,
        UnitType::Arpeggiator,
    ];
    for (u, t) in types.into_iter().enumerate() {
        r.chain.set_type(u, t);
    }
    let mut head = Head {
        playing: true,
        bpm: 120.0,
        ppq: 0.0,
    };
    let mut buf = EventBuffer::with_capacity(4096);
    let block = |fx: &mut MidiFxProcessor, buf: &mut EventBuffer, b: usize, head: &mut Head| {
        buf.clear();
        for k in 0..8usize {
            let e = if k % 2 == 0 {
                on((k * 60) as u32, (48 + (b + k) % 24) as u8, 100)
            } else {
                off((k * 60) as u32, (48 + (b + k - 1) % 24) as u8)
            };
            let _ = buf.push(e);
        }
        fx.process(buf, N, head.pos());
        head.advance();
    };
    // Real-time guard over the full chain, including structural edits between blocks.
    let fx = &mut r.fx;
    assert_rt_safe(|| {
        for b in 0..400 {
            block(fx, &mut buf, b, &mut head);
        }
    });
    r.chain.set_enabled(2, false);
    r.chain.set_param(0, 0, 5.0);
    r.chain.move_unit(5, 0);
    let fx = &mut r.fx;
    assert_rt_safe(|| {
        for b in 0..400 {
            block(fx, &mut buf, b, &mut head);
        }
    });

    r.chain.set_enabled(2, true);
    // The probe's stream presses and releases every key inside one block, so the arpeggiator
    // (holding no key at a block end) swallows it; time it as the probe did, then again with
    // the arpeggiator off so every note runs through the other five units.
    for arp_on in [true, false] {
        r.chain.set_enabled(0, arp_on);
        let mut elapsed = std::time::Duration::ZERO;
        let mut ons = 0;
        for b in 0..2000 {
            let start = Instant::now();
            block(&mut r.fx, &mut buf, b, &mut head);
            elapsed += start.elapsed();
            ons += collect(&buf).iter().filter(|e| e.2 > 0).count();
        }
        if !arp_on {
            assert!(ons > 2000, "the chain plays: {ons} note-ons");
        }
        let us = elapsed.as_secs_f64() * 1.0e6 / 2000.0;
        println!("MIDI FX chain (6 units, dense, arp {arp_on}) per 512 block: {us:.1} us");
        assert!(us < 200.0, "MIDI FX chain CPU stays small: {us:.1} us");
    }
    assert_eq!(r.chain.dropped_events(), 0);
}

// ------------------------------------------------------- the 1.x checks of the project scale
// (Dorian)

#[test]
fn disabled_arp_and_dorian_scale_snap_c_sharp_to_d() {
    let mut r = Rig::new();
    r.chain.set_type(0, UnitType::Arpeggiator);
    r.chain.set_param(0, 0, 2.0);
    r.chain.set_type(1, UnitType::Scale);
    r.chain.set_param(1, 1, 3.0);
    r.chain.set_enabled(0, false);
    let c = r.run(&[on(0, 61, 100)], Head::new().pos());
    assert!(
        c.iter().any(|e| e.2 > 0 && e.1 == 62),
        "Track plug-in chain runs MIDI FX (Dorian snaps C# to D): {c:?}"
    );
}

// --------------------------------------------- all-notes-off, structural edits, knob moves

#[test]
fn all_notes_off_and_all_sound_off_release_every_sounding_note_first() {
    for controller in [cc::ALL_NOTES_OFF, cc::ALL_SOUND_OFF] {
        let mut r = Rig::new();
        let head = Head::new();
        r.chain.set_type(0, UnitType::Chord);
        r.chain.set_type(1, UnitType::Transpose);
        r.chain.set_param(1, 0, 2.0);
        let c = r.run(&[on(5, 60, 100)], head.pos());
        assert_eq!(notes(&c), BTreeSet::from([62, 66, 69]));
        assert_eq!(r.chain.sounding_count(), 3);

        r.run(&[control(100, controller)], head.pos());
        let out = r.buf.as_slice().to_vec();
        let offs: BTreeSet<u8> = collect(&r.buf).iter().map(|e| e.1).collect();
        assert_eq!(offs, BTreeSet::from([62, 66, 69]));
        assert!(
            out.iter().all(|e| e.frame == 100),
            "released at the controller's frame"
        );
        assert!(
            matches!(out.last().unwrap().body, EventBody::ControlChange { controller: c, .. } if c == controller),
            "the controller follows the releases"
        );
        assert_eq!(r.chain.sounding_count(), 0);
        // The late key-off finds no map: it is released as is, nothing else sounds.
        let c = r.run(&[off(0, 60)], head.pos());
        assert_eq!(c, vec![(0, 60, 0)]);
        assert_eq!(r.chain.sounding_count(), 0);
    }
}

#[test]
fn structural_edits_release_everything_at_frame_zero() {
    let edits: [fn(&mut MidiFxChain); 5] = [
        |c| c.set_enabled(0, false),
        |c| c.set_type(1, UnitType::Velocity),
        |c| c.move_unit(0, 3),
        |c| c.set_type(0, UnitType::None),
        |c| c.from_xml(&c.to_xml()),
    ];
    for edit in edits {
        let mut r = Rig::new();
        let head = Head::new();
        r.chain.set_type(0, UnitType::Chord);
        let c = r.run(&[on(7, 48, 100), on(9, 50, 80)], head.pos());
        let sounding = notes(&c);
        assert_eq!(sounding.len(), 6);
        edit(&mut r.chain);
        let c = r.run(&[], head.pos());
        assert!(c.iter().all(|e| e.0 == 0 && e.2 == 0), "{c:?}");
        assert_eq!(notes(&c), sounding);
        assert_eq!(r.chain.sounding_count(), 0);
        // The keys come up later: no stray note-on, only harmless releases.
        let c = r.run(&[off(0, 48), off(0, 50)], head.pos());
        assert!(c.iter().all(|e| e.2 == 0), "{c:?}");
    }
}

#[test]
fn knob_moves_while_held_release_the_original_notes() {
    let mut r = Rig::new();
    let head = Head::new();
    r.chain.set_type(0, UnitType::Chord); // Major
    r.chain.set_type(1, UnitType::Scale); // C major
    r.chain.set_param(1, 2, 0.0);
    let c = r.run(&[on(0, 61, 100)], head.pos()); // C# major -> snapped per note
    let started = notes(&c);
    r.chain.set_param(0, 0, 4.0); // Minor
    r.chain.set_param(1, 0, 2.0); // root D
    r.chain.set_param(1, 2, 1.0); // Up
    let c = r.run(&[off(0, 61)], head.pos());
    assert!(c.iter().all(|e| e.2 == 0));
    assert_eq!(notes(&c), started);
    assert_eq!(r.chain.sounding_count(), 0);
}

#[test]
fn latch_off_releases_and_latch_holds_after_keys_up() {
    let mut r = Rig::new();
    let head = Head::new();
    r.chain.set_type(0, UnitType::Arpeggiator);
    r.chain.set_param(0, 5, 1.0); // latch on
    r.run(&[on(0, 60, 100), on(0, 64, 100)], head.pos());
    r.run(&[off(0, 60), off(0, 64)], head.pos());
    let mut steps = 0;
    for _ in 0..40 {
        steps += r.run(&[], head.pos()).iter().filter(|e| e.2 > 0).count();
    }
    assert!(steps > 0, "latched notes keep playing");
    assert_eq!(r.chain.held_count(0), 2);
    r.chain.set_param(0, 5, 0.0); // latch off releases
    r.run(&[], head.pos());
    for _ in 0..40 {
        assert!(r.run(&[], head.pos()).iter().all(|e| e.2 == 0));
    }
    assert_eq!(r.chain.sounding_count(), 0);
}

/// A seeded stream of keys, knob moves, structural edits and transport toggles. Slot 5 always
/// holds a Velocity unit, so the chain tracks every note it sends. After every edit or
/// transport stop, the next block first releases every note that sounds; after the final
/// all-notes-off nothing sounds and nothing starts.
#[test]
fn nothing_hangs_under_random_edits() {
    let mut r = Rig::new();
    let mut seed: u32 = 0x1234_5678;
    let mut rand = move |n: u32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) % n
    };
    let types = [
        UnitType::None,
        UnitType::Arpeggiator,
        UnitType::Chord,
        UnitType::Scale,
        UnitType::Velocity,
        UnitType::Transpose,
        UnitType::Humanize,
    ];
    r.chain.set_type(MAX_UNITS - 1, UnitType::Velocity);
    let edit_slots = MAX_UNITS as u32 - 1;
    let mut head = Head {
        playing: true,
        bpm: 128.0,
        ppq: 0.0,
    };
    let mut keys = BTreeSet::new();
    let mut active = [false; 128]; // output model: a note-on starts, a note-off ends
    let mut releases_checked = 0;
    for _ in 0..3000 {
        let revision = r.chain.revision();
        let was_playing = head.playing;
        match rand(40) {
            0 => r
                .chain
                .set_type(rand(edit_slots) as usize, types[rand(7) as usize]),
            1 => r.chain.set_enabled(rand(edit_slots) as usize, rand(2) == 0),
            2 => r
                .chain
                .move_unit(rand(edit_slots) as usize, rand(edit_slots) as usize),
            3 => head.playing = !head.playing,
            4..=10 => {
                let slot = rand(MAX_UNITS as u32) as usize;
                let index = rand(8) as usize;
                r.chain.set_param(slot, index, rand(200) as f32 - 64.0);
            }
            _ => {}
        }
        let mut events = Vec::new();
        for _ in 0..rand(4) {
            let key = 36 + rand(48) as u8;
            let frame = rand(N as u32);
            if keys.remove(&key) {
                events.push(off(frame, key));
            } else {
                keys.insert(key);
                events.push(on(frame, key, 1 + rand(127) as u8));
            }
        }
        events.sort_by_key(|e| e.frame);
        let out = r.run(&events, head.pos());
        if r.chain.revision() != revision || (was_playing && !head.playing) {
            for note in (0..128u8).filter(|&n| active[usize::from(n)]) {
                assert!(
                    out.contains(&(0, note, 0)),
                    "note {note} not released by the edit: {out:?}"
                );
            }
            releases_checked += 1;
        }
        for (_, note, velocity) in out {
            active[usize::from(note)] = velocity > 0;
        }
        head.advance();
    }
    assert!(releases_checked > 100);
    let out = r.run(&[control(17, cc::ALL_NOTES_OFF)], head.pos());
    for (_, note, velocity) in out {
        active[usize::from(note)] = velocity > 0;
    }
    for _ in 0..50 {
        let out = r.run(&[], head.pos());
        assert!(
            out.iter().all(|e| e.2 == 0),
            "no note starts after all-notes-off: {out:?}"
        );
        head.advance();
    }
    let hanging: Vec<usize> = (0..128).filter(|&n| active[n]).collect();
    assert!(hanging.is_empty(), "hanging notes: {hanging:?}");
    assert_eq!(r.chain.sounding_count(), 0);
}
// ------------------------------------------------------------------- timing and randomness

#[test]
fn strum_is_sample_accurate_across_blocks() {
    let mut r = Rig::new();
    let head = Head::new();
    r.chain.set_type(0, UnitType::Chord); // Major
    r.chain.set_param(0, 2, 10.0); // 10 ms strum = 480 samples at 48 kHz
    let b1 = r.run(&[on(100, 60, 100)], head.pos());
    let b2 = r.run(&[], head.pos());
    let b3 = r.run(&[], head.pos());
    assert_eq!(b1, vec![(100, 60, 100)]);
    assert_eq!(b2, vec![(68, 64, 85)]); // 580 - 512; added velocity 85 %
    assert_eq!(b3, vec![(36, 67, 85)]); // 1060 - 1024
    // The note-off keeps the strum spacing.
    let b4 = r.run(&[off(200, 60)], head.pos());
    let b5 = r.run(&[], head.pos());
    assert_eq!(b4, vec![(200, 60, 0)]);
    assert_eq!(b5, vec![(168, 64, 0)]);
    let b6 = r.run(&[], head.pos());
    assert_eq!(b6, vec![(136, 67, 0)]);
}

#[test]
fn non_note_events_pass_at_their_frame_before_notes() {
    let mut r = Rig::new();
    r.chain.set_type(0, UnitType::Transpose);
    r.chain.set_param(0, 0, 12.0);
    r.buf.clear();
    for e in [on(30, 60, 100), control(30, 1), control(400, 7)] {
        r.buf.push(e).unwrap();
    }
    r.fx.process(&mut r.buf, N, Head::new().pos());
    let out = r.buf.as_slice();
    assert_eq!(out.len(), 3);
    assert!(
        matches!(out[0].body, EventBody::ControlChange { controller: 1, .. }) && out[0].frame == 30
    );
    assert!(matches!(out[1].body, EventBody::NoteOn { key: 72, .. }) && out[1].frame == 30);
    assert!(
        matches!(out[2].body, EventBody::ControlChange { controller: 7, .. })
            && out[2].frame == 400
    );
}

#[test]
fn humanize_is_deterministic_and_bounded() {
    let run = || {
        let mut r = Rig::new();
        r.chain.set_type(0, UnitType::Humanize); // 8 ms, velocity +-10
        let mut out = Vec::new();
        for b in 0..40u8 {
            let mut c = r.run(&[on(0, 40 + b, 100), off(300, 40 + b)], Head::new().pos());
            out.append(&mut c);
        }
        out
    };
    let a = run();
    assert_eq!(a, run(), "the seeded generator repeats exactly");
    let max_delay = (8.0f32 * 0.001 * SR as f32) as u32; // 384
    for &(frame, _, velocity) in a.iter().filter(|e| e.2 > 0) {
        assert!(frame <= max_delay);
        assert!((90..=110).contains(&velocity));
    }
}

// ------------------------------------------------------------------------- hosted units

struct OctaveUp {
    releases: Arc<AtomicUsize>,
    alive: Arc<AtomicUsize>,
}

impl HostedUnit for OctaveUp {
    fn prepare(&mut self, _sample_rate: f64, _max_block: usize) {}

    fn process(&mut self, events: &mut EventBuffer, _n: usize, _pos: &Position, release: bool) {
        if release {
            self.releases.fetch_add(1, Ordering::Relaxed);
        }
        let len = events.len();
        for i in 0..len {
            let e = events.as_slice()[i];
            let shifted = match e.body {
                EventBody::NoteOn {
                    channel,
                    key,
                    velocity,
                    note_id,
                    tuning,
                } => EventBody::NoteOn {
                    channel,
                    key: key + 12,
                    velocity,
                    note_id,
                    tuning,
                },
                EventBody::NoteOff {
                    channel,
                    key,
                    velocity,
                    note_id,
                } => EventBody::NoteOff {
                    channel,
                    key: key + 12,
                    velocity,
                    note_id,
                },
                other => other,
            };
            let _ = events.push(Event::new(e.frame, shifted));
        }
        // Keep only the shifted copies (in place, no allocation).
        let shifted: [Event; 16] = std::array::from_fn(|i| {
            events
                .as_slice()
                .get(len + i)
                .copied()
                .unwrap_or(Event::new(
                    0,
                    EventBody::Midi1 {
                        bytes: [0; 3],
                        len: 0,
                    },
                ))
        });
        let count = events.len() - len;
        events.clear();
        for e in shifted.iter().take(count) {
            let _ = events.push(*e);
        }
    }
}

impl Drop for OctaveUp {
    fn drop(&mut self) {
        self.alive.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Store(Mutex<Vec<u8>>);

impl HostedControl for Store {
    fn state(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
    fn set_state(&self, state: &[u8]) {
        *self.0.lock().unwrap() = state.to_vec();
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Clone, Default)]
struct Counters {
    releases: Arc<AtomicUsize>,
    alive: Arc<AtomicUsize>,
}

fn factory(c: &Counters) -> hyperion_midi::midifx::HostedUnitFactory {
    let c = c.clone();
    Arc::new(move |t| {
        (t == UnitType::HyperArp).then(|| {
            c.alive.fetch_add(1, Ordering::Relaxed);
            HostedInstance {
                unit: Box::new(OctaveUp {
                    releases: c.releases.clone(),
                    alive: c.alive.clone(),
                }),
                control: Arc::new(Store(Mutex::new(Vec::new()))),
            }
        })
    })
}

#[test]
fn hosted_unit_without_factory_passes_notes_through() {
    let mut r = Rig::new();
    r.chain.set_type(0, UnitType::HyperArp);
    assert!(r.chain.hosted(0).is_none());
    let c = r.run(&[on(3, 60, 100)], Head::new().pos());
    assert_eq!(c, vec![(3, 60, 100)]);
}

#[test]
fn hosted_unit_runs_moves_saves_and_is_dropped_off_the_audio_thread() {
    let counters = Counters::default();
    let mut r = Rig::new();
    r.chain.set_hosted_factory(Some(factory(&counters)));
    r.chain.set_type(0, UnitType::HyperArp);
    r.chain.set_type(1, UnitType::Transpose);
    r.chain.set_param(1, 0, 1.0);
    r.chain.hosted(0).unwrap().set_state(&[1, 2, 3, 250]);
    let c = r.run(&[on(3, 60, 100)], Head::new().pos());
    assert_eq!(c, vec![(3, 73, 100)], "hosted +12 then transpose +1");
    let c = r.run(&[off(9, 60)], Head::new().pos());
    assert_eq!(c, vec![(9, 73, 0)]);

    // The plug-in moves with its unit.
    let control = r.chain.hosted(0).unwrap().clone();
    r.chain.move_unit(0, 2);
    assert!(Arc::ptr_eq(r.chain.hosted(2).unwrap(), &control));
    let c = r.run(&[on(0, 50, 100)], Head::new().pos());
    assert_eq!(c, vec![(0, 63, 100)], "transpose +1 then hosted +12");
    assert!(
        counters.releases.load(Ordering::Relaxed) >= 1,
        "structural edit asks for a release"
    );

    // State in the legacy layout; a project loaded before the registry restores it later.
    let xml = r.chain.to_xml_string();
    assert!(xml.contains("type=\"HyperArp\""), "{xml}");
    assert!(xml.contains("state=\"4."), "{xml}");
    let (mut late, _fx) = MidiFxChain::new();
    late.from_xml_str(&xml).unwrap();
    assert!(late.hosted(2).is_none());
    assert_eq!(
        late.to_xml_string(),
        xml,
        "pending state is saved unchanged"
    );
    late.set_hosted_factory(Some(factory(&counters)));
    late.ensure_hosted();
    assert_eq!(late.hosted(2).unwrap().state(), vec![1, 2, 3, 250]);

    // Loading the same tree keeps the plug-in in place.
    r.chain.from_xml_str(&xml).unwrap();
    assert!(Arc::ptr_eq(r.chain.hosted(2).unwrap(), &control));

    // Replacing the unit: the old plug-in leaves the audio thread without being freed there.
    let alive = counters.alive.load(Ordering::Relaxed);
    r.chain.set_type(2, UnitType::HyperArp);
    let fx = &mut r.fx;
    let buf = &mut r.buf;
    assert_rt_safe(|| {
        buf.clear();
        fx.process(buf, N, Head::new().pos());
    });
    r.chain.collect_garbage();
    assert_eq!(
        counters.alive.load(Ordering::Relaxed),
        alive,
        "one made, one dropped"
    );
    r.chain.set_type(2, UnitType::None);
    r.run(&[], Head::new().pos());
    r.chain.collect_garbage();
    assert_eq!(counters.alive.load(Ordering::Relaxed), alive - 1);
}

#[test]
fn hosted_units_queue_while_the_audio_thread_is_idle() {
    let counters = Counters::default();
    let (mut chain, mut fx) = MidiFxChain::new();
    chain.set_hosted_factory(Some(factory(&counters)));
    // Far more replacements than the command queue holds, with no block processed.
    for _ in 0..100 {
        chain.set_type(0, UnitType::HyperArp);
    }
    // Units already in the queue stay alive until the audio thread hands them back; units
    // still in the outbox are dropped as soon as they are replaced.
    let queued = counters.alive.load(Ordering::Relaxed);
    assert!(queued > 1 && queued < 40, "{queued}");
    fx.prepare(SR);
    let mut buf = EventBuffer::with_capacity(64);
    for _ in 0..20 {
        fx.process(&mut buf, N, Position::default());
        chain.collect_garbage();
    }
    assert_eq!(counters.alive.load(Ordering::Relaxed), 1);
    buf.push(on(0, 60, 100)).unwrap();
    fx.process(&mut buf, N, Position::default());
    assert_eq!(collect(&buf), vec![(0, 72, 100)]);
}

// ---------------------------------------------------------------------------- legacy XML

#[test]
fn legacy_project_text_loads() {
    let text = "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <MidiFx track=\"12\"><Unit slot=\"0\" \
                type=\"Arpeggiator\" enabled=\"1\" p0=\"2.0\" p1=\"3.0\" p2=\"1.0\" p3=\"60.0\" \
                p4=\"0.0\" p5=\"0.0\" p6=\"0.0\"/><Unit slot=\"1\" type=\"Scale\" enabled=\"0\" \
                p0=\"0.0\" p1=\"3.0\" p2=\"0.0\"/><Unit slot=\"3\" type=\"Warp\" enabled=\"1\"/>\
                <Unit slot=\"9\" type=\"Chord\"/><Unit slot=\"4\" type=\"Transpose\" p0=\"99\"/></MidiFx>";
    let (mut chain, _fx) = MidiFxChain::new();
    chain.from_xml_str(text).unwrap();
    assert_eq!(chain.unit_type(0), UnitType::Arpeggiator);
    assert_eq!(chain.param(0, 0), 2.0);
    assert_eq!(chain.param(0, 1), 3.0);
    assert_eq!(chain.unit_type(1), UnitType::Scale);
    assert!(!chain.is_enabled(1));
    assert_eq!(
        chain.unit_type(3),
        UnitType::None,
        "unknown future unit skipped"
    );
    assert_eq!(chain.unit_type(4), UnitType::Transpose);
    assert!(chain.is_enabled(4), "missing enabled reads as on");
    assert_eq!(chain.param(4, 0), 24.0, "limited to the range");
    assert_eq!(
        chain.param(4, 1),
        0.0,
        "missing parameter takes its default"
    );
    let saved = chain.to_xml_string();
    assert_eq!(
        saved,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <MidiFx><Unit slot=\"0\" type=\"Arpeggiator\" \
         enabled=\"1\" p0=\"2.0\" p1=\"3.0\" p2=\"1.0\" p3=\"60.0\" p4=\"0.0\" p5=\"0.0\" \
         p6=\"0.0\"/><Unit slot=\"1\" type=\"Scale\" enabled=\"0\" p0=\"0.0\" p1=\"3.0\" \
         p2=\"0.0\"/><Unit slot=\"4\" type=\"Transpose\" enabled=\"1\" p0=\"24.0\" p1=\"0.0\"/></MidiFx>"
    );
    chain.clear();
    assert!(!chain.has_units());
    assert_eq!(
        chain.to_xml_string(),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <MidiFx/>"
    );
}

// ------------------------------------------------------------------ Arpeggiator on the grid

/// How an arpeggiator run is played.
#[derive(Debug, Clone, Copy)]
struct ArpRun {
    sample_rate: f64,
    bpm: f64,
    /// Rate index and its length in beats.
    rate: (f32, f64),
    swing: f32,
    block: i64,
    /// Loop range in beats; its ends lie on whole samples, as in the engine's transport.
    looped: Option<(f64, f64)>,
    blocks: i64,
}

impl ArpRun {
    fn samples_per_beat(self) -> f64 {
        self.sample_rate * 60.0 / self.bpm
    }

    fn loop_samples(self) -> Option<(i64, i64)> {
        let at = |beats: f64| (beats * self.samples_per_beat()).round() as i64;
        self.looped.map(|(start, end)| (at(start), at(end)))
    }

    /// `(played sample, song sample, frames)` of every segment: blocks cut at the loop end.
    fn segments(self) -> Vec<(i64, i64, i64)> {
        let mut out = Vec::new();
        let (mut played, mut song) = (0, 0);
        for _ in 0..self.blocks {
            let mut left = self.block;
            while left > 0 {
                let mut take = left;
                let mut next = song + left;
                if let Some((start, end)) = self.loop_samples()
                    && song + left >= end
                {
                    take = end - song;
                    next = start;
                }
                out.push((played, song, take));
                played += take;
                song = next;
                left -= take;
            }
        }
        out
    }

    /// Holds C-E-G from the first sample, plays, lets go; `(played sample, key, velocity)`.
    fn play(self) -> Vec<(i64, u8, u8)> {
        let mut r = Rig::new();
        r.fx.prepare(self.sample_rate);
        r.chain.set_type(0, UnitType::Arpeggiator);
        r.chain.set_param(0, 1, self.rate.0);
        r.chain.set_param(0, 4, self.swing);
        let mut out = Vec::new();
        let mut segment = |events: &[Event], played: i64, song: i64, frames: i64| {
            r.buf.clear();
            for e in events {
                r.buf.push(*e).unwrap();
            }
            let pos = Position {
                playing: true,
                bpm: self.bpm,
                ppq: Some(song as f64 / self.samples_per_beat()),
            };
            let (fx, buf) = (&mut r.fx, &mut r.buf);
            assert_rt_safe(|| fx.process(buf, frames as usize, pos));
            out.extend(
                collect(&r.buf)
                    .into_iter()
                    .map(|(frame, key, velocity)| (played + i64::from(frame), key, velocity)),
            );
        };
        let segments = self.segments();
        let mut keys = vec![on(0, 60, 100), on(0, 64, 100), on(0, 67, 100)];
        for &(played, song, frames) in &segments {
            segment(&keys, played, song, frames);
            keys.clear();
        }
        // Released: what still sounds ends within a step.
        let &(played, song, frames) = segments.last().unwrap();
        let (mut played, mut song) = (played + frames, song + frames);
        let keys = [off(0, 60), off(0, 64), off(0, 67)];
        let until = played + (3.0 * self.rate.1 * self.samples_per_beat()) as i64;
        segment(&keys, played, song, self.block);
        while played < until {
            played += self.block;
            song += self.block;
            segment(&[], played, song, self.block);
        }
        assert_eq!(r.chain.sounding_count(), 0, "hanging note: {self:?}");
        out
    }

    /// The played samples of the steps, straight from the song grid.
    fn wanted(self) -> Vec<f64> {
        let spb = self.samples_per_beat();
        let total = (self.blocks * self.block) as f64;
        let beat = |k: i64| {
            let odd = k & 1 != 0;
            (k as f64
                + if odd {
                    f64::from(self.swing) * 0.005
                } else {
                    0.0
                })
                * self.rate.1
        };
        let mut out = Vec::new();
        // Beats that lie on a border belong to the later side.
        let mut pass = |from: f64, to: f64, played: f64| {
            for k in 0.. {
                let b = beat(k);
                if b >= to - 1.0e-9 || played + (b - from) * spb >= total - 1.0e-3 {
                    break;
                }
                if b >= from - 1.0e-9 {
                    out.push(played + (b - from) * spb);
                }
            }
        };
        let (Some((start, end)), Some((first, last))) = (self.looped, self.loop_samples()) else {
            pass(0.0, f64::INFINITY, 0.0);
            return out;
        };
        pass(0.0, end, 0.0);
        let mut played = last;
        while (played as f64) < total {
            pass(start, end, played as f64);
            played += last - first;
        }
        out
    }

    fn check(self) {
        let events = self.play();
        let steps: Vec<_> = events.iter().filter(|e| e.2 > 0).collect();
        let wanted = self.wanted();
        // Rounding at the very end of the run may move the last step out of it.
        assert!(
            steps.len().abs_diff(wanted.len()) <= 1,
            "{} steps, wanted {}: {self:?}",
            steps.len(),
            wanted.len()
        );
        for (i, (step, want)) in steps.iter().zip(&wanted).enumerate() {
            assert_eq!(step.1, [60, 64, 67][i % 3], "step {i}: {self:?}");
            assert!(
                (step.0 as f64 - want).abs() <= 2.0,
                "step {i} at {}, wanted {want}: {self:?}",
                step.0
            );
        }
        // Every note ends before its key starts again.
        for key in [60, 64, 67] {
            let mut sounding = false;
            for e in events.iter().filter(|e| e.1 == key) {
                assert_ne!(sounding, e.2 > 0, "key {key} at {}: {self:?}", e.0);
                sounding = e.2 > 0;
            }
            assert!(!sounding, "key {key}: {self:?}");
        }
    }
}

const BLOCKS: [i64; 7] = [64, 128, 441, 480, 500, 512, 1024];
/// 1/16 (the default) and 1/8 triplets.
const RATES: [(f32, f64); 2] = [(6.0, 0.25), (5.0, 1.0 / 3.0)];

#[test]
fn arpeggiator_plays_every_swung_step_at_every_block_size() {
    for (sample_rate, bpm) in [(48_000.0, 120.0), (44_100.0, 90.0), (44_100.0, 133.0)] {
        for rate in RATES {
            for swing in [0.0, 30.0, 50.0, 75.0] {
                for block in BLOCKS {
                    ArpRun {
                        sample_rate,
                        bpm,
                        rate,
                        swing,
                        block,
                        looped: None,
                        blocks: 200_000 / block,
                    }
                    .check();
                }
            }
        }
    }
}

#[test]
fn arpeggiator_plays_every_pass_of_a_loop() {
    // At 120 BPM and 48 kHz a beat has 24000 samples: 480-frame blocks end on the loop end, the
    // others inside. At 133 BPM the loop ends lie between samples.
    for (sample_rate, bpm) in [(48_000.0, 120.0), (44_100.0, 133.0), (44_100.0, 97.0)] {
        for looped in [(0.0, 2.0), (2.0, 3.0), (1.0, 1.5)] {
            for swing in [0.0, 50.0, 75.0] {
                for block in BLOCKS {
                    ArpRun {
                        sample_rate,
                        bpm,
                        rate: RATES[0],
                        swing,
                        block,
                        looped: Some(looped),
                        blocks: 250_000 / block,
                    }
                    .check();
                }
            }
        }
    }
}

#[test]
fn arpeggiator_without_swing_or_loop_keeps_every_step_on_its_sample() {
    // The rule before swing and loops were put right, which lost the steps that rounding put
    // between two blocks.
    let before = |run: ArpRun| {
        let (spb, step) = (run.samples_per_beat(), run.rate.1);
        let mut out = Vec::new();
        let mut last = -1.0;
        for (played, song, frames) in run.segments() {
            let ppq = song as f64 / spb;
            let mut k = ((ppq - 1.0e-9) / step).ceil();
            while k * step < ppq + frames as f64 / spb {
                let beat = k * step;
                if beat >= ppq && beat > last {
                    last = beat;
                    out.push(played + ((beat - ppq) * spb) as i64);
                }
                k += 1.0;
            }
        }
        out
    };
    let mut lost = 0;
    for (sample_rate, bpm) in [(48_000.0, 120.0), (44_100.0, 90.0), (44_100.0, 133.0)] {
        for rate in RATES {
            for block in BLOCKS {
                let run = ArpRun {
                    sample_rate,
                    bpm,
                    rate,
                    swing: 0.0,
                    block,
                    looped: None,
                    blocks: 200_000 / block,
                };
                let now: Vec<i64> = run.play().iter().filter(|e| e.2 > 0).map(|e| e.0).collect();
                let old = before(run);
                assert!(
                    old.iter().all(|sample| now.contains(sample)),
                    "a step moved: {run:?}"
                );
                lost += now.len() - old.len();
            }
        }
    }
    println!("steps the old rule lost between two blocks: {lost}");
}

#[test]
fn arpeggiator_does_not_repeat_a_step_while_the_position_stands_still() {
    let mut r = Rig::new();
    r.chain.set_type(0, UnitType::Arpeggiator);
    let head = Head {
        playing: true,
        bpm: 120.0,
        ppq: 1.0,
    };
    let mut keys = vec![on(0, 60, 100)];
    let mut steps = 0;
    for _ in 0..20 {
        steps += r.run(&keys, head.pos()).iter().filter(|e| e.2 > 0).count();
        keys.clear();
    }
    assert_eq!(steps, 1);
}
