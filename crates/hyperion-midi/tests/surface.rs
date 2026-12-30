//! Control surfaces: MCU/HUI decode and encode, the driver against an in-memory host and
//! loopback (golden feedback transcripts, gestures to undo, banking), `control_surface.json`,
//! the owned-input registry, the foreign-surface heuristic (the 1.x scenarios as regression tests)
//! and RT safety of the MIDI-thread paths.

use hyperion_midi::surface::detect::{
    ForeignSurfaceDetector, NoteLogGate, SurfaceReason, Verdict, external_note_line,
    surface_log_line,
};
use hyperion_midi::surface::driver::{
    SurfaceDriver, SurfaceHost, SurfaceUndo, TrackFlag, TrackId, TransportState, bar_beats,
    input_queue,
};
use hyperion_midi::surface::owned::{OwnedInput, PortKey};
use hyperion_midi::surface::scale::{fader_to_gain, gain_to_fader, peak_to_meter};
use hyperion_midi::surface::settings::SurfaceSettings;
use hyperion_midi::surface::{Protocol, StripButton, SurfaceEvent, TransportCommand, hui, mcu};
use hyperion_testkit::rt::assert_rt_safe;

hyperion_testkit::install_rt_guard!();

// ------------------------------------------------------------- fake host --

#[derive(Debug, Clone, Default)]
struct Track {
    id: TrackId,
    volume: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    arm: bool,
    selected: bool,
    magnitude: f32,
    name: String,
}

#[derive(Debug, Default)]
struct Host {
    tracks: Vec<Track>,
    master: Option<Track>,
    beat: f64,
    transport: TransportState,
    commands: Vec<TransportCommand>,
    undo: Vec<SurfaceUndo>,
    changed: usize,
}

impl Host {
    fn two_tracks() -> Self {
        Self {
            tracks: vec![
                Track {
                    id: 10,
                    volume: 1.0,
                    pan: 0.0,
                    mute: true,
                    magnitude: 1.0,
                    name: "Bass".into(),
                    ..Track::default()
                },
                Track {
                    id: 11,
                    volume: 0.0,
                    pan: -1.0,
                    arm: true,
                    selected: true,
                    name: "Lead Guitar".into(),
                    ..Track::default()
                },
            ],
            master: Some(Track {
                id: 1,
                volume: 1.0,
                name: "Master".into(),
                ..Track::default()
            }),
            ..Self::default()
        }
    }

    fn track(&self, id: TrackId) -> Option<&Track> {
        self.tracks
            .iter()
            .chain(self.master.iter())
            .find(|t| t.id == id)
    }

    fn track_mut(&mut self, id: TrackId) -> Option<&mut Track> {
        self.tracks
            .iter_mut()
            .chain(self.master.iter_mut())
            .find(|t| t.id == id)
    }
}

impl SurfaceHost for Host {
    fn track_count(&self) -> usize {
        self.tracks.len()
    }
    fn track_at(&self, index: usize) -> Option<TrackId> {
        self.tracks.get(index).map(|t| t.id)
    }
    fn master(&self) -> Option<TrackId> {
        self.master.as_ref().map(|t| t.id)
    }
    fn volume(&self, track: TrackId) -> Option<f32> {
        self.track(track).map(|t| t.volume)
    }
    fn set_volume(&mut self, track: TrackId, gain: f32) {
        if let Some(t) = self.track_mut(track) {
            t.volume = gain;
        }
    }
    fn pan(&self, track: TrackId) -> Option<f32> {
        self.track(track).map(|t| t.pan)
    }
    fn set_pan(&mut self, track: TrackId, pan: f32) {
        if let Some(t) = self.track_mut(track) {
            t.pan = pan;
        }
    }
    fn flag(&self, track: TrackId, flag: TrackFlag) -> bool {
        self.track(track).is_some_and(|t| match flag {
            TrackFlag::Mute => t.mute,
            TrackFlag::Solo => t.solo,
            TrackFlag::Arm => t.arm,
            TrackFlag::Selected => t.selected,
        })
    }
    fn set_flag(&mut self, track: TrackId, flag: TrackFlag, on: bool) {
        if let Some(t) = self.track_mut(track) {
            match flag {
                TrackFlag::Mute => t.mute = on,
                TrackFlag::Solo => t.solo = on,
                TrackFlag::Arm => t.arm = on,
                TrackFlag::Selected => t.selected = on,
            }
        }
    }
    fn select_only(&mut self, track: TrackId) {
        for t in &mut self.tracks {
            t.selected = t.id == track;
        }
    }
    fn magnitude(&self, track: TrackId) -> f32 {
        self.track(track).map_or(0.0, |t| t.magnitude)
    }
    fn name(&self, track: TrackId) -> String {
        self.track(track)
            .map(|t| t.name.clone())
            .unwrap_or_default()
    }
    fn transport_state(&self) -> TransportState {
        self.transport
    }
    fn beat_position(&self) -> f64 {
        self.beat
    }
    fn set_beat_position(&mut self, beat: f64) {
        self.beat = beat;
    }
    fn bar_beats(&self) -> f64 {
        bar_beats(4, 4)
    }
    fn transport(&mut self, command: TransportCommand) {
        self.commands.push(command);
    }
    fn push_undo(&mut self, step: SurfaceUndo) {
        self.undo.push(step);
    }
    fn changed(&mut self) {
        self.changed += 1;
    }
}

fn collect(f: impl FnOnce(&mut dyn FnMut(&[u8]))) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    f(&mut |b: &[u8]| out.push(b.to_vec()));
    out
}

fn attached(protocol: Protocol) -> SurfaceDriver {
    let mut d = SurfaceDriver::new(protocol);
    let _ = collect(|out| d.attach(true, out));
    d
}

fn sysex(bytes: &[u8]) -> Vec<u8> {
    bytes.to_vec()
}

fn mcu_name(strip: u8, text: &[u8; 7]) -> Vec<u8> {
    let mut v = vec![0xF0, 0x00, 0x00, 0x66, 0x14, 0x12, strip * 7];
    v.extend_from_slice(text);
    v.push(0xF7);
    v
}

// --------------------------------------------------------------- scale --

#[test]
fn fader_law_matches_legacy() {
    assert!((gain_to_fader(1.0) - 0.75).abs() < 1e-6);
    assert!(gain_to_fader(0.0).abs() < 1e-9);
    assert!((gain_to_fader(1.5) - 1.0).abs() < 1e-5);
    assert!((fader_to_gain(0.75) - 1.0).abs() < 1e-5);
    assert!((fader_to_gain(1.0) - 1.5).abs() < 1e-5);
    assert!(fader_to_gain(0.0).abs() < 1e-9);
    assert!(fader_to_gain(f32::NAN).abs() < 1e-9);
    // -30 dB sits at 37.5 %.
    assert!((gain_to_fader(10f32.powf(-1.5)) - 0.375).abs() < 1e-5);
    assert!((peak_to_meter(1.0) - 60.0 / 66.0).abs() < 1e-6);
    assert!(peak_to_meter(0.0).abs() < 1e-9);
}

// --------------------------------------------------------------- MCU --

#[test]
fn mcu_decode_table() {
    assert_eq!(
        mcu::decode(&[0xE0, 0x7F, 0x7F]),
        Some(SurfaceEvent::Fader {
            strip: 0,
            position: 1.0
        })
    );
    assert_eq!(
        mcu::decode(&[0xE8, 0, 0]),
        Some(SurfaceEvent::Fader {
            strip: 8,
            position: 0.0
        })
    );
    assert_eq!(mcu::decode(&[0xE9, 0, 0]), None, "only channels 1-9");
    assert_eq!(
        mcu::decode(&[0xB0, 0x13, 0x05]),
        Some(SurfaceEvent::VPot { strip: 3, ticks: 5 })
    );
    assert_eq!(
        mcu::decode(&[0xB0, 0x17, 0x41]),
        Some(SurfaceEvent::VPot {
            strip: 7,
            ticks: -1
        })
    );
    assert_eq!(
        mcu::decode(&[0xB0, 0x3C, 0x43]),
        Some(SurfaceEvent::Jog { ticks: -3 })
    );
    assert_eq!(mcu::decode(&[0xB0, 0x18, 0x01]), None);
    let press = |n: u8| mcu::decode(&[0x90, n, 0x7F]);
    let button = |strip, button| Some(SurfaceEvent::Button { strip, button });
    assert_eq!(press(0x02), button(2, StripButton::Arm));
    assert_eq!(press(0x0F), button(7, StripButton::Solo));
    assert_eq!(press(0x10), button(0, StripButton::Mute));
    assert_eq!(press(0x1A), button(2, StripButton::Select));
    assert_eq!(press(0x27), button(7, StripButton::PanCentre));
    assert_eq!(press(0x2E), Some(SurfaceEvent::Bank { delta: -8 }));
    assert_eq!(press(0x2F), Some(SurfaceEvent::Bank { delta: 8 }));
    assert_eq!(press(0x30), Some(SurfaceEvent::Bank { delta: -1 }));
    assert_eq!(press(0x31), Some(SurfaceEvent::Bank { delta: 1 }));
    assert_eq!(press(0x5B), Some(SurfaceEvent::NudgeBars { bars: -1 }));
    assert_eq!(press(0x5C), Some(SurfaceEvent::NudgeBars { bars: 1 }));
    let tr = |c| Some(SurfaceEvent::Transport(c));
    assert_eq!(press(0x5D), tr(TransportCommand::Stop));
    assert_eq!(press(0x5E), tr(TransportCommand::Play));
    assert_eq!(press(0x5F), tr(TransportCommand::Record));
    assert_eq!(press(0x56), tr(TransportCommand::ToggleLoop));
    assert_eq!(press(0x40), None);
    // Releases only matter for fader touch.
    assert_eq!(mcu::decode(&[0x90, 0x10, 0x00]), None);
    assert_eq!(mcu::decode(&[0x80, 0x10, 0x7F]), None);
    assert_eq!(
        mcu::decode(&[0x90, 0x70, 0x7F]),
        Some(SurfaceEvent::Touch {
            strip: 8,
            down: true
        })
    );
    assert_eq!(
        mcu::decode(&[0x80, 0x68, 0x00]),
        Some(SurfaceEvent::Touch {
            strip: 0,
            down: false
        })
    );
    assert_eq!(mcu::decode(&[0xF8]), None);
}

#[test]
fn mcu_encoders() {
    assert_eq!(mcu::fader(0, 8192), [0xE0, 0x00, 0x40]);
    assert_eq!(mcu::fader(8, 16383), [0xE8, 0x7F, 0x7F]);
    assert_eq!(mcu::fader(1, 20000), [0xE1, 0x7F, 0x7F]);
    assert_eq!(mcu::led(3, 2, true), [0x90, 0x13, 0x7F]);
    assert_eq!(mcu::led(3, 0, false), [0x90, 0x03, 0x00]);
    assert_eq!(mcu::transport_led(3, true), [0x90, 0x56, 0x7F]);
    assert_eq!(mcu::pan_ring(2, 0x16), [0xB0, 0x32, 0x16]);
    assert_eq!(mcu::meter(5, 12), [0xD0, 0x5C]);
    assert_eq!(mcu::name_sysex(1, b"Lead G "), mcu_name(1, b"Lead G ")[..]);
    let reset = mcu::reset_sysex();
    assert_eq!(reset.len(), 120);
    assert_eq!(reset[..7], [0xF0, 0x00, 0x00, 0x66, 0x14, 0x12, 0x00]);
    assert!(reset[7..119].iter().all(|&b| b == b' '));
    assert_eq!(reset[119], 0xF7);
}

// --------------------------------------------------------------- HUI --

#[test]
fn hui_decode_table() {
    let mut d = hui::HuiDecoder::new();
    assert_eq!(d.decode(&[0x90, 0x00, 0x7F]), Some(SurfaceEvent::PingReply));
    assert_eq!(d.decode(&[0x90, 0x00, 0x00]), None);
    assert_eq!(d.decode(&[0xB0, 0x02, 0x5F]), None, "high byte stored");
    assert_eq!(
        d.decode(&[0xB0, 0x22, 0x7F]),
        Some(SurfaceEvent::Fader {
            strip: 2,
            position: 12287.0 / 16383.0
        })
    );
    assert_eq!(
        d.decode(&[0xB0, 0x41, 0x43]),
        Some(SurfaceEvent::VPot { strip: 1, ticks: 3 }),
        "HUI: bit 6 set is clockwise"
    );
    assert_eq!(
        d.decode(&[0xB0, 0x41, 0x02]),
        Some(SurfaceEvent::VPot {
            strip: 1,
            ticks: -2
        })
    );
    assert_eq!(
        d.decode(&[0xB0, 0x0D, 0x01]),
        Some(SurfaceEvent::Jog { ticks: -1 })
    );
    // Strip zone 3: touch, select, mute, solo, arm.
    assert_eq!(d.decode(&[0xB0, 0x0F, 0x03]), None);
    assert_eq!(
        d.decode(&[0xB0, 0x2F, 0x40]),
        Some(SurfaceEvent::Touch {
            strip: 3,
            down: true
        })
    );
    assert_eq!(
        d.decode(&[0xB0, 0x2F, 0x00]),
        Some(SurfaceEvent::Touch {
            strip: 3,
            down: false
        })
    );
    let button = |b| {
        Some(SurfaceEvent::Button {
            strip: 3,
            button: b,
        })
    };
    assert_eq!(d.decode(&[0xB0, 0x2F, 0x41]), button(StripButton::Select));
    assert_eq!(d.decode(&[0xB0, 0x2F, 0x42]), button(StripButton::Mute));
    assert_eq!(d.decode(&[0xB0, 0x2F, 0x43]), button(StripButton::Solo));
    assert_eq!(d.decode(&[0xB0, 0x2F, 0x47]), button(StripButton::Arm));
    assert_eq!(d.decode(&[0xB0, 0x2F, 0x02]), None, "release");
    assert_eq!(d.decode(&[0xB0, 0x2F, 0x44]), None, "unused port");
    // Bank zone.
    d.decode(&[0xB0, 0x0F, 0x0A]);
    let banks: Vec<_> = (0..4u8)
        .map(|p| d.decode(&[0xB0, 0x2F, 0x40 | p]))
        .collect();
    assert_eq!(
        banks,
        [-1, -8, 1, 8].map(|delta| Some(SurfaceEvent::Bank { delta }))
    );
    // Transport zone.
    d.decode(&[0xB0, 0x0F, 0x0E]);
    assert_eq!(
        d.decode(&[0xB0, 0x2F, 0x41]),
        Some(SurfaceEvent::NudgeBars { bars: -1 })
    );
    assert_eq!(
        d.decode(&[0xB0, 0x2F, 0x42]),
        Some(SurfaceEvent::NudgeBars { bars: 1 })
    );
    assert_eq!(
        d.decode(&[0xB0, 0x2F, 0x43]),
        Some(SurfaceEvent::Transport(TransportCommand::Stop))
    );
    assert_eq!(
        d.decode(&[0xB0, 0x2F, 0x44]),
        Some(SurfaceEvent::Transport(TransportCommand::Play))
    );
    assert_eq!(
        d.decode(&[0xB0, 0x2F, 0x45]),
        Some(SurfaceEvent::Transport(TransportCommand::Record))
    );
    assert_eq!(d.decode(&[0xB0, 0x2F, 0x05]), None);
    d.decode(&[0xB0, 0x0F, 0x0F]);
    assert_eq!(
        d.decode(&[0xB0, 0x2F, 0x41]),
        Some(SurfaceEvent::Transport(TransportCommand::ToggleLoop))
    );
}

#[test]
fn hui_encoders() {
    assert_eq!(
        hui::fader(2, 12287),
        [[0xB0, 0x02, 0x5F], [0xB0, 0x22, 0x7F]]
    );
    assert_eq!(
        hui::led(4, 2, true),
        [[0xB0, 0x0C, 0x04], [0xB0, 0x2C, 0x42]]
    );
    assert_eq!(
        hui::led(4, 0, false),
        [[0xB0, 0x0C, 0x04], [0xB0, 0x2C, 0x07]]
    );
    assert_eq!(
        hui::transport_led(3, true),
        [[0xB0, 0x0C, 0x0F], [0xB0, 0x2C, 0x41]]
    );
    assert_eq!(hui::pan_ring(7, 11), [0xB0, 0x17, 11]);
    assert_eq!(hui::meter(1, 9), [[0xA0, 0x01, 0x09], [0xA0, 0x01, 0x19]]);
    assert_eq!(
        hui::name_sysex(2, b"Hui "),
        [
            0xF0, 0x00, 0x00, 0x66, 0x05, 0x00, 0x10, 0x02, b'H', b'u', b'i', b' ', 0xF7
        ]
    );
}

// ------------------------------------------------------------ driver --

#[test]
fn mcu_attach_resets_the_lcd() {
    let mut d = SurfaceDriver::new(Protocol::MackieControl);
    let out = collect(|out| d.attach(true, out));
    assert_eq!(out, [mcu::reset_sysex().to_vec()]);
    assert!(d.is_online());
    let mut h = SurfaceDriver::new(Protocol::Hui);
    assert!(collect(|out| h.attach(true, out)).is_empty());
    assert!(!h.is_online(), "HUI is online once it answers a ping");
    let mut no_out = SurfaceDriver::new(Protocol::MackieControl);
    assert!(collect(|out| no_out.attach(false, out)).is_empty());
    let mut host = Host::two_tracks();
    assert!(collect(|out| no_out.send_feedback(1000, &mut host, out)).is_empty());
}

#[test]
fn mcu_feedback_golden_transcript() {
    let mut host = Host::two_tracks();
    let mut d = attached(Protocol::MackieControl);
    let first = collect(|out| d.send_feedback(1000, &mut host, out));

    let mut want: Vec<Vec<u8>> = vec![
        // Strip 0: "Bass" at 0 dB, muted, centred, full-scale meter.
        vec![0xE0, 0x7F, 0x5F],
        vec![0x90, 0x00, 0x00],
        vec![0x90, 0x08, 0x00],
        vec![0x90, 0x10, 0x7F],
        vec![0x90, 0x18, 0x00],
        vec![0xB0, 0x30, 0x16],
        vec![0xD0, 0x0C],
        mcu_name(0, b"Bass   "),
        // Strip 1: "Lead Guitar" silent, armed, selected, hard left, no meter.
        vec![0xE1, 0x00, 0x00],
        vec![0x90, 0x01, 0x7F],
        vec![0x90, 0x09, 0x00],
        vec![0x90, 0x11, 0x00],
        vec![0x90, 0x19, 0x7F],
        vec![0xB0, 0x31, 0x11],
        mcu_name(1, b"Lead G "),
    ];
    for s in 2u8..8 {
        want.push(vec![0xE0 | s, 0, 0]);
        for kind in 0..4u8 {
            want.push(vec![0x90, kind * 8 + s, 0]);
        }
        want.push(vec![0xB0, 0x30 + s, 0]);
        want.push(mcu_name(s, b"       "));
    }
    want.push(vec![0xE8, 0x7F, 0x5F]);
    want.extend([
        vec![0x90, 0x5E, 0x00],
        vec![0x90, 0x5D, 0x7F],
        vec![0x90, 0x5F, 0x00],
        vec![0x90, 0x56, 0x00],
    ]);
    assert_eq!(first, want);

    // Change-only: 10 ms later only the empty strips' names go out again (legacy behaviour),
    // and meters wait for 100 ms.
    let second = collect(|out| d.send_feedback(1010, &mut host, out));
    let empty_names: Vec<_> = (2u8..8).map(|s| mcu_name(s, b"       ")).collect();
    assert_eq!(second, empty_names);

    // A change: play + pan + meter fall.
    host.transport.playing = true;
    host.tracks[0].pan = 0.5;
    host.tracks[0].magnitude = 0.0;
    let third = collect(|out| d.send_feedback(1100, &mut host, out));
    let mut want = vec![vec![0xB0, 0x30, 0x10 | 8], vec![0xD0, 0x00]];
    want.extend(empty_names.iter().cloned());
    want.extend([vec![0x90, 0x5E, 0x7F], vec![0x90, 0x5D, 0x00]]);
    assert_eq!(third, want);
}

#[test]
fn hui_feedback_and_ping() {
    let mut host = Host::two_tracks();
    let mut d = attached(Protocol::Hui);
    let first = collect(|out| d.send_feedback(1500, &mut host, out));
    let pos = |m: &[u8]| first.iter().position(|x| x == m);
    assert_eq!(first[0], [0xB0, 0x00, 0x5F]);
    assert_eq!(first[1], [0xB0, 0x20, 0x7F]);
    // Mute LED of strip 0, pan ring, both meter sides, the 4-character name.
    let mute = pos(&[0xB0, 0x2C, 0x42]).unwrap();
    assert_eq!(first[mute - 1], [0xB0, 0x0C, 0x00]);
    assert!(pos(&[0xB0, 0x10, 0x06]).is_some());
    let meter = pos(&[0xA0, 0x00, 0x0C]).unwrap();
    assert_eq!(first[meter + 1], [0xA0, 0x00, 0x1C]);
    assert!(
        pos(&sysex(&[
            0xF0, 0, 0, 0x66, 5, 0, 0x10, 0, b'B', b'a', b's', b's', 0xF7
        ]))
        .is_some()
    );
    assert!(
        pos(&sysex(&[
            0xF0, 0, 0, 0x66, 5, 0, 0x10, 1, b'L', b'e', b'a', b'd', 0xF7
        ]))
        .is_some()
    );
    // No master fader on HUI (no CC 8 / 0x28).
    assert!(
        first
            .iter()
            .all(|m| !(m[0] == 0xB0 && (m[1] == 0x08 || m[1] == 0x28)))
    );
    // Transport LEDs as zone/port pairs, then the ping.
    let n = first.len();
    assert_eq!(
        first[n - 9..],
        [
            vec![0xB0, 0x0C, 0x0E],
            vec![0xB0, 0x2C, 0x04],
            vec![0xB0, 0x0C, 0x0E],
            vec![0xB0, 0x2C, 0x43],
            vec![0xB0, 0x0C, 0x0E],
            vec![0xB0, 0x2C, 0x05],
            vec![0xB0, 0x0C, 0x0F],
            vec![0xB0, 0x2C, 0x01],
            hui::PING.to_vec(),
        ]
    );
    let pings = |out: &[Vec<u8>]| out.iter().filter(|m| m[..] == hui::PING).count();
    assert_eq!(
        pings(&collect(|out| d.send_feedback(2500, &mut host, out))),
        0,
        "1 s exactly"
    );
    assert_eq!(
        pings(&collect(|out| d.send_feedback(2501, &mut host, out))),
        1
    );
    // The ping answer brings it online.
    d.handle_incoming(&hui::PING_REPLY, 2502, &mut host);
    assert!(d.is_online());
    assert_eq!(d.last_activity_ms(), 2502);
}

#[test]
fn fader_touch_is_one_undo_step_with_unity_detent() {
    let mut host = Host::two_tracks();
    host.tracks[0].volume = 0.5;
    let mut d = attached(Protocol::MackieControl);
    d.handle_incoming(&[0x90, 0x68, 0x7F], 0, &mut host);
    assert!(d.is_touched(0));
    // 12287 / 16383 is within the detent of 0.75: exactly unity.
    d.handle_incoming(&[0xE0, 0x7F, 0x5F], 10, &mut host);
    assert_eq!(host.tracks[0].volume.to_bits(), 1.0f32.to_bits());
    d.handle_incoming(&[0xE0, 0x00, 0x30], 20, &mut host);
    let v = host.tracks[0].volume;
    assert!((v - fader_to_gain(6144.0 / 16383.0)).abs() < 1e-6);
    // Touched faders are not driven by feedback and gestures do not time out.
    let fb = collect(|out| d.tick(5000, &mut host, out));
    assert!(fb.iter().all(|m| m[0] != 0xE0));
    assert!(host.undo.is_empty());
    d.handle_incoming(&[0x90, 0x68, 0x00], 5001, &mut host);
    assert_eq!(
        host.undo,
        [SurfaceUndo::Move {
            track: 10,
            volume_before: 0.5,
            pan_before: 0.0,
            volume_after: v,
            pan_after: 0.0
        }]
    );
    assert_eq!(host.undo[0].label(), "Control surface move");
    // Master fader on channel 9.
    d.handle_incoming(&[0xE8, 0, 0], 6000, &mut host);
    assert!(host.master.as_ref().unwrap().volume.abs() < 1e-9);
}

#[test]
fn untouched_moves_and_vpot_bursts_end_after_600_ms() {
    let mut host = Host::two_tracks();
    let mut d = attached(Protocol::MackieControl);
    for (i, t) in [0u32, 100, 200].into_iter().enumerate() {
        d.handle_incoming(&[0xB0, 0x10, 0x03], t, &mut host);
        assert!((host.tracks[0].pan - 0.06 * (i + 1) as f32).abs() < 1e-6);
    }
    let _ = collect(|out| d.tick(800, &mut host, out));
    assert!(
        host.undo.is_empty(),
        "600 ms after the last tick is not over yet"
    );
    let _ = collect(|out| d.tick(801, &mut host, out));
    assert_eq!(host.undo.len(), 1);
    let SurfaceUndo::Move {
        pan_before,
        pan_after,
        ..
    } = host.undo[0]
    else {
        panic!("move expected");
    };
    assert!(pan_before.abs() < 1e-9 && (pan_after - 0.18).abs() < 1e-6);
    // Counter-clockwise, clamped at -1.
    host.tracks[1].pan = -0.99;
    d.handle_incoming(&[0xB0, 0x11, 0x45], 900, &mut host);
    assert!((host.tracks[1].pan + 1.0).abs() < 1e-9);
    // V-Pot press centres at once (one immediate undo step).
    d.handle_incoming(&[0x90, 0x21, 0x7F], 950, &mut host);
    assert!(host.tracks[1].pan.abs() < 1e-9);
    assert_eq!(host.undo.len(), 2, "the -1 burst ended inside centring");
    // An untouched move with no change makes no step.
    d.handle_incoming(&[0xB0, 0x10, 0x00], 1000, &mut host);
    let _ = collect(|out| d.tick(2000, &mut host, out));
    assert_eq!(host.undo.len(), 2);
}

#[test]
fn buttons_toggle_select_bank_and_transport() {
    let mut host = Host::two_tracks();
    let mut d = attached(Protocol::MackieControl);
    d.handle_incoming(&[0x90, 0x10, 0x7F], 0, &mut host); // mute strip 0
    d.handle_incoming(&[0x90, 0x10, 0x00], 1, &mut host); // release: nothing
    assert!(!host.tracks[0].mute);
    assert_eq!(
        host.undo,
        [SurfaceUndo::Flag {
            track: 10,
            flag: TrackFlag::Mute,
            before: true
        }]
    );
    assert_eq!(host.undo[0].label(), "Control surface mute");
    d.handle_incoming(&[0x90, 0x09, 0x7F], 2, &mut host); // solo strip 1
    d.handle_incoming(&[0x90, 0x01, 0x7F], 3, &mut host); // arm strip 1
    assert!(host.tracks[1].solo && !host.tracks[1].arm);
    assert_eq!(host.undo[1].label(), "Control surface solo");
    assert_eq!(host.undo[2].label(), "Control surface arm");
    d.handle_incoming(&[0x90, 0x18, 0x7F], 4, &mut host); // select strip 0
    assert!(host.tracks[0].selected && !host.tracks[1].selected);
    d.handle_incoming(&[0x90, 0x15, 0x7F], 5, &mut host); // mute strip 5: no track
    assert_eq!(host.undo.len(), 3);

    d.handle_incoming(&[0x90, 0x2F, 0x7F], 6, &mut host);
    assert_eq!(d.bank_offset(), 1, "clamped to the last track");
    d.handle_incoming(&[0x90, 0x10, 0x7F], 7, &mut host); // strip 0 is now track 11
    assert!(host.tracks[1].mute);
    d.handle_incoming(&[0x90, 0x30, 0x7F], 8, &mut host);
    d.handle_incoming(&[0x90, 0x30, 0x7F], 9, &mut host);
    assert_eq!(d.bank_offset(), 0);

    for n in [0x5E, 0x5D, 0x5F, 0x56] {
        d.handle_incoming(&[0x90, n, 0x7F], 10, &mut host);
    }
    assert_eq!(
        host.commands,
        [
            TransportCommand::Play,
            TransportCommand::Stop,
            TransportCommand::Record,
            TransportCommand::ToggleLoop
        ]
    );
    host.beat = 10.0;
    d.handle_incoming(&[0x90, 0x5B, 0x7F], 11, &mut host);
    assert!((host.beat - 6.0).abs() < 1e-12);
    d.handle_incoming(&[0xB0, 0x3C, 0x42], 12, &mut host);
    assert!((host.beat - 4.0).abs() < 1e-12);
    d.handle_incoming(&[0x90, 0x5B, 0x7F], 13, &mut host);
    d.handle_incoming(&[0x90, 0x5B, 0x7F], 14, &mut host);
    assert!(host.beat.abs() < 1e-12, "never before 0");
    d.handle_incoming(&[0x90, 0x5C, 0x7F], 15, &mut host);
    assert!((host.beat - 4.0).abs() < 1e-12);
    assert!(host.changed > 10);
}

#[test]
fn bank_rewrites_names() {
    let mut host = Host::two_tracks();
    let mut d = attached(Protocol::MackieControl);
    let _ = collect(|out| d.send_feedback(1000, &mut host, out));
    d.handle_incoming(&[0x90, 0x31, 0x7F], 1001, &mut host);
    let out = collect(|out| d.send_feedback(1002, &mut host, out));
    assert!(out.contains(&mcu_name(0, b"Lead G ")));
    assert!(out.contains(&mcu_name(1, b"       ")));
}

#[test]
fn hui_input_drives_the_host() {
    let mut host = Host::two_tracks();
    host.tracks[0].volume = 0.25;
    let mut d = attached(Protocol::Hui);
    let msgs: [[u8; 3]; 6] = [
        [0xB0, 0x0F, 0x00],
        [0xB0, 0x2F, 0x42], // mute strip 0
        [0xB0, 0x2F, 0x40], // touch
        [0xB0, 0x00, 0x5F],
        [0xB0, 0x20, 0x7F], // fader to unity
        [0xB0, 0x2F, 0x00], // release
    ];
    for m in msgs {
        d.handle_incoming(&m, 0, &mut host);
    }
    assert!(!host.tracks[0].mute);
    assert_eq!(host.tracks[0].volume.to_bits(), 1.0f32.to_bits());
    assert_eq!(host.undo.len(), 2);
    d.handle_incoming(&[0xB0, 0x40, 0x41], 0, &mut host);
    assert!((host.tracks[0].pan - 0.02).abs() < 1e-6);
    d.handle_incoming(&[0xB0, 0x0F, 0x0E], 0, &mut host);
    d.handle_incoming(&[0xB0, 0x2F, 0x44], 0, &mut host);
    assert_eq!(host.commands, [TransportCommand::Play]);
}

#[test]
fn close_drops_mcu_faders_and_flushes_gestures() {
    let mut host = Host::two_tracks();
    let mut d = attached(Protocol::MackieControl);
    d.handle_incoming(&[0xE0, 0, 0x20], 0, &mut host);
    let out = collect(|out| d.close(&mut host, out));
    let want: Vec<Vec<u8>> = (0u8..9).map(|s| vec![0xE0 | s, 0, 0]).collect();
    assert_eq!(out, want);
    assert_eq!(host.undo.len(), 1);
    assert!(!d.has_output());
    let mut h = attached(Protocol::Hui);
    assert!(collect(|out| h.close(&mut host, out)).is_empty());
}

#[test]
fn meters_at_most_every_100_ms() {
    let mut host = Host::two_tracks();
    let mut d = attached(Protocol::MackieControl);
    let meters = |out: &[Vec<u8>]| out.iter().filter(|m| m[0] == 0xD0).count();
    assert_eq!(meters(&collect(|o| d.send_feedback(1000, &mut host, o))), 1);
    host.tracks[0].magnitude = 0.1;
    assert_eq!(meters(&collect(|o| d.send_feedback(1099, &mut host, o))), 0);
    let out = collect(|o| d.send_feedback(1100, &mut host, o));
    // -20 dBFS: (40/66) * 13.2 = 8.
    assert!(out.contains(&vec![0xD0, 0x08]));
}

#[test]
fn input_queue_drops_sysex_and_overflow() {
    let (mut tx, mut rx) = input_queue(2);
    assert!(
        !tx.push(&[0xF0, 0, 0, 0x66, 0xF7]),
        "surface SysEx is not needed"
    );
    assert!(!tx.push(&[]));
    assert!(tx.push(&[0x90, 0x10, 0x7F]));
    assert!(tx.push(&[0x90, 0x10, 0x00]));
    assert!(!tx.push(&[0x90, 0x11, 0x7F]), "full");
    assert_eq!(rx.len(), 2);
    let mut host = Host::two_tracks();
    let mut d = attached(Protocol::MackieControl);
    d.drain(&mut rx, 0, &mut host);
    assert!(rx.is_empty());
    assert!(!host.tracks[0].mute);
    assert!(tx.push(&[0xF8]));
    rx.clear();
    assert!(rx.is_empty());
}

// ---------------------------------------------------------- settings --

const SETTINGS_JSON: &str = "{\r\n  \"enabled\": true,\r\n  \"protocol\": \"hui\",\r\n  \"inputId\": \"in-1\",\r\n  \"outputId\": \"out-1\",\r\n  \"inputName\": \"MCU Pro\",\r\n  \"outputName\": \"MCU Pro\"\r\n}";

#[test]
fn settings_json_round_trip() {
    let s = SurfaceSettings::from_json(SETTINGS_JSON);
    assert!(s.enabled);
    assert_eq!(s.protocol, Protocol::Hui);
    assert_eq!(s.input_id, "in-1");
    assert_eq!(s.output_name, "MCU Pro");
    assert_eq!(s.to_json(), SETTINGS_JSON);
    assert_eq!(SurfaceSettings::from_json(&s.to_json()), s);

    assert_eq!(SurfaceSettings::from_json(""), SurfaceSettings::default());
    assert_eq!(
        SurfaceSettings::from_json("[1]"),
        SurfaceSettings::default()
    );
    assert_eq!(
        SurfaceSettings::from_json("{oops"),
        SurfaceSettings::default()
    );
    let other = SurfaceSettings::from_json(r#"{"enabled": 1, "protocol": "HUI"}"#);
    assert!(other.enabled);
    assert_eq!(
        other.protocol,
        Protocol::MackieControl,
        "only \"hui\" is HUI"
    );
    let long = format!(
        r#"{{"inputId": "{}", "inputName": "{}"}}"#,
        "é".repeat(600),
        "x".repeat(300)
    );
    let cut = SurfaceSettings::from_json(&long);
    assert_eq!(cut.input_id.chars().count(), 512);
    assert_eq!(cut.input_name.len(), 256);

    let mut renamed = s.clone();
    renamed.input_name = "Other".into();
    assert!(renamed.same_connection(&s));
    assert_ne!(renamed, s);
    renamed.output_id = "out-2".into();
    assert!(!renamed.same_connection(&s));
}

// ------------------------------------------------------------- owned --

#[test]
fn owned_input_registry() {
    let owned = OwnedInput::new();
    let a = PortKey::of("\\\\?\\usb#mcu-in");
    let b = PortKey::of("keys");
    assert!(!owned.is_owned(a));
    owned.set("\\\\?\\usb#mcu-in");
    assert!(owned.is_owned(a));
    assert!(!owned.is_owned(b));
    assert!(!owned.is_owned(PortKey::NONE));
    assert_eq!(owned.key(), a);
    owned.set("");
    assert!(!owned.is_owned(a));
    assert!(PortKey::of("").is_none());
    assert_ne!(PortKey::of("a"), PortKey::of("b"));
    owned.set_key(b);
    assert!(owned.is_owned(b));
    owned.clear();
    assert!(owned.key().is_none());
}

// ------------------------------------------- foreign surface heuristic --

const PING: [u8; 3] = [0x90, 0x00, 0x00];
const REPLY: [u8; 3] = [0x90, 0x00, 0x7F];
const KEY_ON: [u8; 3] = [0x90, 60, 100];
const KEY_OFF: [u8; 3] = [0x80, 60, 0];

fn pass(v: Verdict) -> bool {
    !v.drop
}

#[test]
fn hui_ping_is_a_note_off_that_always_passes() {
    let mut d = ForeignSurfaceDetector::new();
    assert!(pass(d.classify(&PING, 0.0)));
    d.classify(&[0xF0, 0x00, 0x00, 0x66, 0x05, 0xF7], 1.0);
    assert!(d.is_surface());
    assert!(pass(d.classify(&PING, 2.0)));
    assert!(pass(d.classify(&KEY_OFF, 3.0)), "note-offs still pass");
}

#[test]
fn ping_and_answer_recognised_by_the_second_ping() {
    // As in 1.x ("hui-port"): ping each second, answer 3 ms later.
    let mut d = ForeignSurfaceDetector::new();
    let mut played = Vec::new();
    let mut marked = Vec::new();
    for s in 0..6 {
        let t = 1000.0 * f64::from(s);
        assert!(pass(d.classify(&PING, t)));
        let v = d.classify(&REPLY, t + 3.0);
        played.push(pass(v));
        assert!(!v.release_note_zero);
        if let Some(r) = v.newly_marked {
            marked.push((s, r));
        }
    }
    assert_eq!(played, [true, false, false, false, false, false]);
    assert_eq!(marked, [(1, SurfaceReason::AnswersPings)]);
    assert!(!pass(d.classify(&KEY_ON, 7000.0)), "notes no longer play");
    assert!(pass(d.classify(&KEY_OFF, 7001.0)), "note-offs still pass");
}

#[test]
fn mackie_sysex_marks_only_its_port() {
    let mut surface = ForeignSurfaceDetector::new();
    let mut keys = ForeignSurfaceDetector::new();
    let display = [
        0xF0, 0x00, 0x00, 0x66, 0x05, 0x00, 0x10, 0x00, 0x48, 0x75, 0x69, 0xF7,
    ];
    let v = surface.classify(&display, 0.0);
    assert!(v.drop);
    assert_eq!(v.newly_marked, Some(SurfaceReason::MackieSysEx));
    assert!(!pass(surface.classify(&KEY_ON, 1.0)));
    assert!(!pass(surface.classify(&[0xB0, 0x00, 0x40], 2.0)));
    assert_eq!(surface.classify(&display, 3.0).newly_marked, None, "once");
    assert!(pass(keys.classify(&KEY_ON, 1.0)));
    // Short or foreign SysEx does not mark.
    assert!(!keys.classify(&[0xF0, 0x00, 0x00, 0x66], 2.0).drop);
    assert!(
        !keys
            .classify(&[0xF0, 0x7E, 0x00, 0x06, 0x01, 0xF7], 3.0)
            .drop
    );
    assert!(!keys.is_surface());
}

#[test]
fn real_c_minus_1_pads_keep_playing() {
    // "pad-port": C-1 at velocity 100, released with running-status 90 00 00.
    let mut pad = ForeignSurfaceDetector::new();
    assert!(pass(pad.classify(&[0x90, 0x00, 100], 0.0)));
    assert!(pass(pad.classify(&PING, 400.0)));
    assert!(!pad.is_surface());

    // "pad2-port": a single 90 00 7F without a ping pattern plays, and releases.
    let mut pad2 = ForeignSurfaceDetector::new();
    assert!(pass(pad2.classify(&REPLY, 0.0)));
    assert!(pass(pad2.classify(&PING, 300.0)));
    assert!(!pad2.is_surface());

    // "pad3-port": hit at full velocity and released (80 00 00) every second.
    let mut pad3 = ForeignSurfaceDetector::new();
    for s in 0..4 {
        let t = 1000.0 * f64::from(s);
        assert!(pass(pad3.classify(&REPLY, t)), "hit {s}");
        assert!(pass(pad3.classify(&[0x80, 0x00, 0x00], t + 150.0)));
    }
    assert!(pass(pad3.classify(&KEY_ON, 5000.0)));
    assert!(!pad3.is_surface());
}

#[test]
fn answers_only_are_recognised_at_the_second_answer() {
    // "answer-port": 90 00 7F every second, never a release of note 0.
    let mut d = ForeignSurfaceDetector::new();
    assert!(pass(d.classify(&REPLY, 0.0)));
    let v = d.classify(&REPLY, 1000.0);
    assert!(v.drop && v.release_note_zero, "the first one is released");
    assert_eq!(v.newly_marked, Some(SurfaceReason::RepeatsAnswers));
    for s in 2..5 {
        let v = d.classify(&REPLY, 1000.0 * f64::from(s));
        assert!(v.drop && !v.release_note_zero);
    }
    assert!(!pass(d.classify(&KEY_ON, 6000.0)));

    // "fast-answer-port": 200 ms apart.
    let mut fast = ForeignSurfaceDetector::new();
    assert!(pass(fast.classify(&REPLY, 0.0)));
    let v = fast.classify(&REPLY, 200.0);
    assert!(v.drop && v.release_note_zero);
    assert!(!pass(fast.classify(&KEY_ON, 300.0)));
}

#[test]
fn heuristic_thresholds() {
    // Answers 19 ms apart (a fast double hit) or more than 5 s apart do not mark.
    let mut d = ForeignSurfaceDetector::new();
    assert!(pass(d.classify(&REPLY, 0.0)));
    assert!(pass(d.classify(&REPLY, 19.0)));
    assert!(pass(d.classify(&REPLY, 5020.0)));
    assert!(!d.is_surface());
    // ... but exactly 20 ms and exactly 5 s do.
    let mut e = ForeignSurfaceDetector::new();
    e.classify(&REPLY, 0.0);
    assert!(e.classify(&REPLY, 20.0).drop);
    let mut f = ForeignSurfaceDetector::new();
    f.classify(&REPLY, 0.0);
    assert!(f.classify(&REPLY, 5000.0).drop);

    // A note-0 release on another channel does not reset the answer memory.
    let mut g = ForeignSurfaceDetector::new();
    g.classify(&REPLY, 0.0);
    g.classify(&[0x81, 0x00, 0x00], 10.0);
    assert!(g.classify(&REPLY, 500.0).drop);

    // Answer more than 50 ms after the ping is not an answer; pairs closer than 300 ms or
    // further than 5 s apart restart the count.
    let mut h = ForeignSurfaceDetector::new();
    h.classify(&PING, 0.0);
    assert!(pass(h.classify(&REPLY, 51.0)));
    h.classify(&PING, 1000.0);
    assert!(pass(h.classify(&REPLY, 1050.0)), "first pair");
    h.classify(&PING, 1200.0);
    assert!(
        pass(h.classify(&REPLY, 1201.0)),
        "151 ms after the last pair: restart"
    );
    h.classify(&PING, 7000.0);
    assert!(pass(h.classify(&REPLY, 7001.0)), "5.8 s: restart");
    h.classify(&PING, 7301.0);
    let v = h.classify(&REPLY, 7301.0);
    assert!(v.drop, "300 ms: second pair");
    assert_eq!(v.newly_marked, Some(SurfaceReason::AnswersPings));
}

#[test]
fn pattern_view_ping_and_answer_sound_at_most_once() {
    // "hui-lane-port": 4 pings + answers 4 ms later.
    let mut d = ForeignSurfaceDetector::new();
    let mut note_zero_ons = 0;
    for s in 0..4 {
        let t = 1000.0 * f64::from(s);
        assert!(pass(d.classify(&PING, t)));
        if pass(d.classify(&REPLY, t + 4.0)) {
            note_zero_ons += 1;
        }
    }
    assert!(note_zero_ons <= 1);
    assert!(d.is_surface());
}

#[test]
fn log_lines_and_note_log_gate() {
    assert_eq!(
        surface_log_line("hui-port", SurfaceReason::AnswersPings),
        "[MIDI] Input hui-port answers HUI pings (another DAW's control surface): only its note-offs reach HyperION now"
    );
    assert_eq!(
        external_note_line("Keys", 1, 60, 100, false),
        "[MIDI] Note-on from \"Keys\": ch 1 note 60 vel 100 (transport stopped)"
    );
    assert_eq!(
        external_note_line("Keys", 2, 61, 5, true),
        "[MIDI] Note-on from \"Keys\": ch 2 note 61 vel 5"
    );
    let mut g = NoteLogGate::new();
    assert!(g.should_log(1000));
    assert!(!g.should_log(1001));
    assert!(!g.should_log(30_999));
    assert!(g.should_log(31_000));
    let mut w = NoteLogGate::new();
    assert!(w.should_log(u32::MAX - 10));
    assert!(!w.should_log(5), "wrapping counter");
    assert!(w.should_log(30_000));
}

// ---------------------------------------------------------------- RT --

#[test]
fn midi_thread_paths_are_rt_safe() {
    let owned = OwnedInput::new();
    owned.set("surface");
    let key = PortKey::of("surface");
    let other = PortKey::of("keys");
    let (mut tx, mut rx) = input_queue(4096);
    let mut detector = ForeignSurfaceDetector::new();
    let mut gate = NoteLogGate::new();
    let mut hui_decoder = hui::HuiDecoder::new();
    let mut drops = 0u32;
    assert_rt_safe(|| {
        for i in 0..200u32 {
            let t = f64::from(i) * 500.0;
            if owned.is_owned(key) && !owned.is_owned(other) {
                tx.push(&[0xE0, 0x10, 0x40]);
            }
            for m in [&PING[..], &REPLY, &KEY_ON, &KEY_OFF] {
                if detector.classify(m, t).drop {
                    drops += 1;
                }
            }
            let _ = gate.should_log(i * 100);
            let _ = hui_decoder.decode(&[0xB0, 0x2F, 0x42]);
            let _ = mcu::decode(&[0x90, 0x10, 0x7F]);
        }
    });
    assert!(drops > 0);
    assert_eq!(rx.len(), 200);
    rx.clear();
}
