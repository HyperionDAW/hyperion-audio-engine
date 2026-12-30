//! External instrument tracks (a hardware synth played as a track) on a loopback stub: a fake
//! device whose MIDI output plays a click on two of its inputs a known number of frames after a
//! note-on reaches the synth's port and channel. Every engine block runs under the real-time
//! guard.

#![allow(
    clippy::expect_used,
    clippy::float_cmp,
    clippy::print_stdout,
    reason = "test helpers; the measured numbers are the output"
)]

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, EventBody, EventBuffer, PrepareInfo, ProcessContext,
    ProcessMode, ProcessStatus, Processor, ProcessorError, TransportInfo,
};
use hyperion_engine::external_instrument::{
    CaptureWriter, ExternalExport, ExternalInstrument, ExternalInstrumentConfig, ExternalMidi,
    ExternalPort, ExternalShared, ExternalStatus, PingError, PingPoll, PrintTake, PrintTap,
    RingExternalPort, TimedMidi, align_print, capture_ring, export_mode, midi_queue,
};
use hyperion_engine::midi_clip::{MidiClipDesc, MidiNoteDesc};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    FrozenTrack, InsertDesc, InsertId, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc,
    TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;

use crate::support::{SR, tempo};

const BLOCK: u32 = 256;
const CLICK_LEN: usize = 256;
const EXT: TrackId = TrackId(1);
const REF: TrackId = TrackId(2);
/// The stub device's inputs.
const INPUTS: u16 = 8;
/// The stub device's MIDI outputs.
const PORTS: u16 = 4;

/// The click a stub synth (and the reference synth) plays: full level at once, then decaying.
fn click(j: usize) -> f32 {
    #[allow(clippy::cast_precision_loss, reason = "a short index")]
    let t = j as f32;
    0.5 * (-t / 40.0).exp() * (core::f32::consts::TAU * t * 1_000.0 / 48_000.0).cos()
}

/// Deterministic noise in `-1..=1` for a frame and channel.
fn noise(frame: u64, channel: u16) -> f32 {
    let mut x = frame
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(u64::from(channel).wrapping_mul(0xbf58_476d_1ce4_e5b9));
    x ^= x >> 31;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 29;
    #[allow(clippy::cast_precision_loss, reason = "test noise")]
    let unit = (x >> 40) as f32 / (1u64 << 24) as f32;
    unit * 2.0 - 1.0
}

/// What reached the stub's MIDI outputs (atomics only: written on the audio thread).
struct StubLog {
    frames: [AtomicU64; 256],
    messages: [AtomicU32; 256],
    count: AtomicUsize,
}

impl StubLog {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            frames: core::array::from_fn(|_| AtomicU64::new(0)),
            messages: core::array::from_fn(|_| AtomicU32::new(0)),
            count: AtomicUsize::new(0),
        })
    }

    fn push(&self, m: &ExternalMidi) {
        let i = self.count.fetch_add(1, Ordering::Relaxed);
        if let (Some(f), Some(b)) = (self.frames.get(i), self.messages.get(i)) {
            f.store(m.frame, Ordering::Relaxed);
            b.store(
                u32::from(m.port) << 24
                    | u32::from(m.bytes[0]) << 16
                    | u32::from(m.bytes[1]) << 8
                    | u32::from(m.bytes[2]),
                Ordering::Relaxed,
            );
        }
    }

    /// `(port, frame, bytes)` of every logged message.
    fn all(&self) -> Vec<(u16, u64, [u8; 3])> {
        let n = self.count.load(Ordering::Relaxed).min(256);
        (0..n)
            .map(|i| {
                let b = self.messages[i].load(Ordering::Relaxed).to_be_bytes();
                (
                    u16::from(b[0]),
                    self.frames[i].load(Ordering::Relaxed),
                    [b[1], b[2], b[3]],
                )
            })
            .collect()
    }

    fn count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }
}

/// The hardware behind the stub: which port and channel the synth hears, which inputs its
/// audio comes back on, how late, and the noise on every input.
#[derive(Clone, Copy)]
struct Hardware {
    port: u16,
    channel: u8,
    inputs: (u16, u16),
    delay: u64,
    noise: f32,
}

impl Default for Hardware {
    fn default() -> Self {
        Self {
            port: 2,
            channel: 9,
            inputs: (4, 5),
            delay: 600,
            noise: 0.0,
        }
    }
}

/// The loopback stub: a fake device with MIDI outputs and inputs.
struct LoopbackStub {
    hw: Hardware,
    /// Frames where a click starts on the return (`u64::MAX`: free).
    pending: [u64; 64],
    next: usize,
    log: Arc<StubLog>,
}

impl LoopbackStub {
    fn new(hw: Hardware, log: Arc<StubLog>) -> Self {
        Self {
            hw,
            pending: [u64::MAX; 64],
            next: 0,
            log,
        }
    }
}

impl ExternalPort for LoopbackStub {
    fn send_midi(&mut self, message: ExternalMidi) -> bool {
        if message.port >= PORTS {
            return false;
        }
        self.log.push(&message);
        let on = message.bytes[0] == 0x90 | self.hw.channel && message.bytes[2] > 0;
        if message.port == self.hw.port && on {
            self.pending[self.next] = message.frame + self.hw.delay;
            self.next = (self.next + 1) % self.pending.len();
        }
        true
    }

    fn read_return(&mut self, channel: u16, first_frame: u64, destination: &mut [f32]) -> bool {
        if channel >= INPUTS {
            return false;
        }
        let sounding = channel == self.hw.inputs.0 || channel == self.hw.inputs.1;
        for (i, d) in destination.iter_mut().enumerate() {
            let frame = first_frame + i as u64;
            let mut v = self.hw.noise * noise(frame, channel);
            if sounding {
                for &start in &self.pending {
                    if start != u64::MAX && frame >= start && frame - start < CLICK_LEN as u64 {
                        v += click(usize::try_from(frame - start).unwrap_or(0));
                    }
                }
            }
            *d = v;
        }
        true
    }
}

/// The reference: a zero-latency instrument playing the same click at each note-on's frame.
struct ClickSynth {
    since: Option<usize>,
}

impl Processor for ClickSynth {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        let mut out = [0.0f32; BLOCK as usize];
        let mut events = ctx.events_in.iter().peekable();
        for (i, o) in out.iter_mut().enumerate().take(frames) {
            while let Some(e) = events.next_if(|e| e.frame as usize <= i) {
                if matches!(e.body, EventBody::NoteOn { .. }) {
                    self.since = Some(0);
                }
            }
            if let Some(j) = self.since {
                *o = if j < CLICK_LEN { click(j) } else { 0.0 };
                self.since = Some(j + 1);
            }
        }
        for ch in 0..ctx.main.num_channels() {
            ctx.main.channel_mut(ch)[..frames].copy_from_slice(&out[..frames]);
        }
        ProcessStatus::Continue
    }
}

fn config(measured: u32, manual_ms: f64) -> ExternalInstrumentConfig {
    ExternalInstrumentConfig {
        midi_port: 2,
        midi_channel: 9,
        return_left: 4,
        return_right: Some(5),
        measured_offset_frames: measured,
        manual_offset_ms: manual_ms,
    }
}

fn ext_insert(shared: &Arc<ExternalShared>, hw: Hardware, log: &Arc<StubLog>) -> InsertDesc {
    let (shared, log) = (Arc::clone(shared), Arc::clone(log));
    InsertDesc::new(
        InsertId(1),
        Arc::new(move || -> Box<dyn Processor> {
            Box::new(ExternalInstrument::new(
                Arc::clone(&shared),
                Box::new(LoopbackStub::new(hw, Arc::clone(&log))),
            ))
        }),
        BusLayout::stereo_instrument(),
    )
}

/// Notes on key 60, velocity 100: `(start beat, length)`.
fn clip(notes: &[(f64, f64)]) -> MidiClipDesc {
    MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 16.0,
        notes: notes
            .iter()
            .map(|&(start_beats, length_beats)| MidiNoteDesc {
                start_beats,
                length_beats,
                key: 60,
                velocity: 100,
                ..MidiNoteDesc::default()
            })
            .collect(),
        ..MidiClipDesc::default()
    }
}

/// The external track (1) and the reference track (2), both playing a note at beat 1.
fn session(ext: InsertDesc, with_ref: bool) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(EXT, TrackKind::Instrument, "Hardware synth");
    track.inserts.push(ext);
    track.midi_clips.push(clip(&[(1.0, 0.25)]));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(EXT, TrackId(0)));
    if with_ref {
        let mut track = TrackDesc::new(REF, TrackKind::Instrument, "Reference");
        track.inserts.push(InsertDesc::new(
            InsertId(2),
            Arc::new(|| -> Box<dyn Processor> { Box::new(ClickSynth { since: None }) }),
            BusLayout::stereo_instrument(),
        ));
        track.midi_clips.push(clip(&[(1.0, 0.25)]));
        desc.tracks.push(track);
        desc.routes.push(RouteDesc::audio(REF, TrackId(0)));
    }
    desc
}

fn mute(desc: &mut SessionDesc, id: TrackId) {
    if let Some(t) = desc.tracks.iter_mut().find(|t| t.id == id) {
        t.mute = true;
    }
}

fn live_engine() -> (Engine, hyperion_engine::EngineHandle) {
    Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    })
}

/// Runs `blocks` device blocks under the real-time guard and returns the left output.
fn run_blocks(
    engine: &mut Engine,
    handle: &mut hyperion_engine::EngineHandle,
    blocks: usize,
) -> Vec<f32> {
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut left = Vec::with_capacity(blocks * BLOCK as usize);
    for _ in 0..blocks {
        assert_rt_safe(|| {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        left.extend_from_slice(out.channel(0));
        handle.poll();
    }
    left
}

/// Plays `desc` live from position 0 for `seconds`: (left output, plan latency).
fn play_live(desc: &SessionDesc, seconds: f64) -> (Vec<f32>, u32) {
    let (mut engine, mut handle) = live_engine();
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let latency = plan.latency_frames();
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a few seconds of blocks"
    )]
    let blocks = (seconds * SR / f64::from(BLOCK)).ceil() as usize;
    (run_blocks(&mut engine, &mut handle, blocks), latency)
}

/// First frame above `level`.
fn onset(signal: &[f32], level: f32) -> Option<usize> {
    signal.iter().position(|s| s.abs() > level)
}

fn peak(signal: &[f32]) -> f32 {
    signal.iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

/// Onsets of the external track alone and the reference alone in the same session (the other
/// muted), and the plan latency.
fn onsets(shared: &Arc<ExternalShared>, hw: Hardware) -> (usize, usize, u32) {
    let log = StubLog::new();
    let mut only_ext = session(ext_insert(shared, hw, &log), true);
    mute(&mut only_ext, REF);
    let (out_ext, latency_a) = play_live(&only_ext, 1.0);
    let mut only_ref = session(ext_insert(shared, hw, &log), true);
    mute(&mut only_ref, EXT);
    let (out_ref, latency_b) = play_live(&only_ref, 1.0);
    assert_eq!(
        latency_a, latency_b,
        "muting does not change the compensation"
    );
    (
        onset(&out_ext, 0.05).expect("external click"),
        onset(&out_ref, 0.05).expect("reference click"),
        latency_a,
    )
}

#[allow(clippy::cast_possible_wrap, reason = "frame positions")]
fn diff(a: usize, b: usize) -> i64 {
    a as i64 - b as i64
}

// (a) -----------------------------------------------------------------------------------------

#[test]
fn midi_reaches_the_chosen_port_and_channel_at_its_frames() {
    let shared = ExternalShared::new(&config(0, 0.0));
    let log = StubLog::new();
    let mut desc = session(ext_insert(&shared, Hardware::default(), &log), false);
    desc.tracks[1].midi_clips[0] = clip(&[(1.0, 0.25), (1.5, 0.25)]);
    let _ = play_live(&desc, 1.0);
    let all = log.all();
    println!("external MIDI log: {all:?}");
    // Play starts with "all sound off" and "all notes off" (once, on the output channel).
    let (modes, got): (Vec<_>, Vec<_>) = all.into_iter().partition(|m| m.2[0] == 0xb9);
    assert_eq!(modes, vec![(2, 0, [0xb9, 120, 0]), (2, 0, [0xb9, 123, 0])]);
    assert_eq!(
        got,
        vec![
            (2, 24_000, [0x99, 60, 100]),
            (2, 30_000, [0x89, 60, got[1].2[2]]),
            (2, 36_000, [0x99, 60, 100]),
            (2, 42_000, [0x89, 60, got[3].2[2]]),
        ],
        "port 2, channel 10, on the clip's frames (block {BLOCK}: 24000 is mid-block)"
    );
    assert_eq!((shared.sent(), shared.dropped()), (6, 0));

    // Another channel and a port the device does not have.
    shared.apply(&ExternalInstrumentConfig {
        midi_channel: 3,
        ..config(0, 0.0)
    });
    let log = StubLog::new();
    let desc = session(ext_insert(&shared, Hardware::default(), &log), false);
    let _ = play_live(&desc, 0.7);
    assert_eq!(log.all()[2], (2, 24_000, [0x93, 60, 100]));
    shared.apply(&ExternalInstrumentConfig {
        midi_port: 9,
        ..config(0, 0.0)
    });
    let before = shared.dropped();
    let log = StubLog::new();
    let desc = session(ext_insert(&shared, Hardware::default(), &log), false);
    let _ = play_live(&desc, 0.7);
    assert_eq!(log.count(), 0);
    assert_eq!(
        shared.dropped() - before,
        4,
        "two mode messages, note-on and note-off dropped, counted"
    );
}

#[test]
fn midi_time_stamps_carry_the_frame_and_host_time() {
    let shared = ExternalShared::new(&config(0, 0.0));
    let log = StubLog::new();
    let mut ext = ExternalInstrument::new(
        Arc::clone(&shared),
        Box::new(LoopbackStub::new(Hardware::default(), Arc::clone(&log))),
    );
    ext.prepare(&PrepareInfo {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        layout: BusLayout::stereo_instrument(),
    })
    .expect("prepare");
    struct Stamp(Arc<AtomicU64>);
    impl ExternalPort for Stamp {
        fn send_midi(&mut self, m: ExternalMidi) -> bool {
            self.0.store(m.host_time_ns, Ordering::Relaxed);
            true
        }
        fn read_return(&mut self, _: u16, _: u64, d: &mut [f32]) -> bool {
            d.fill(0.0);
            true
        }
    }
    let ns = Arc::new(AtomicU64::new(0));
    let mut stamped =
        ExternalInstrument::new(Arc::clone(&shared), Box::new(Stamp(Arc::clone(&ns))));
    stamped
        .prepare(&PrepareInfo {
            sample_rate: SR,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            layout: BusLayout::stereo_instrument(),
        })
        .expect("prepare");
    let events = [hyperion_core::Event::new(
        48,
        EventBody::NoteOn {
            channel: 0,
            key: 64,
            velocity: 0.5,
            note_id: -1,
            tuning: 0.0,
        },
    )];
    let transport = TransportInfo {
        continuous_frames: 1_000,
        host_time_ns: 5_000_000_000,
        ..TransportInfo::default()
    };
    for p in [&mut ext as &mut dyn Processor, &mut stamped] {
        let mut buffer = AudioBuffer::new(2, BLOCK as usize);
        let mut events_out = EventBuffer::with_capacity(8);
        let mut ctx = ProcessContext {
            frames: BLOCK,
            main: buffer.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &events,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_rt_safe(|| p.process(&mut ctx));
    }
    assert_eq!(log.all(), vec![(2, 1_048, [0x99, 64, 64])]);
    assert_eq!(
        ns.load(Ordering::Relaxed),
        5_001_000_000,
        "48 frames = 1 ms later"
    );
    // A reset (stop, locate) ends the held note.
    ext.reset();
    assert_eq!(log.all()[1], (2, 1_256, [0x89, 64, 0]));
}

/// The engine side stamps
/// each message's due time, and it is exact to the sample at block sizes 64 and 512. Every
/// note-on and note-off of a dense run (one every 37 frames, so at every offset inside a
/// block) leaves the reference port due at its own frame's host time plus the send-ahead,
/// within half a frame.
#[test]
fn a_midi_due_time_is_exact_to_the_sample_at_every_block_size() {
    const SEND_AHEAD: u64 = 3_000_000;
    const HOST0: u64 = 7_000_000_000;
    const TOTAL: u64 = 4_096;
    // One frame is 20 833.3 ns at 48 kHz.
    let half_frame = 1.0e9 / SR / 2.0;
    let host_of = |frame: u64| HOST0 + frame * 1_000_000_000 / 48_000;
    for block in [64u32, 512] {
        let shared = ExternalShared::new(&config(0, 0.0));
        let (producer, mut consumer) = midi_queue(1_024);
        let (_writer, reader) = capture_ring(8, 4 * block);
        let ring = RingExternalPort::new(vec![None, None, Some(producer)], reader, SEND_AHEAD);
        let mut ext = ExternalInstrument::new(Arc::clone(&shared), Box::new(ring));
        ext.prepare(&PrepareInfo {
            sample_rate: SR,
            max_block_frames: block,
            mode: ProcessMode::Realtime,
            layout: BusLayout::stereo_instrument(),
        })
        .expect("prepare");
        let mut buffer = AudioBuffer::new(2, block as usize);
        let mut events_out = EventBuffer::with_capacity(8);
        let mut expected = Vec::new();
        let mut events = Vec::with_capacity(2 * block as usize);
        let mut first = 0u64;
        while first < TOTAL {
            events.clear();
            for offset in 0..block {
                let frame = first + u64::from(offset);
                if !frame.is_multiple_of(37) {
                    continue;
                }
                #[allow(clippy::cast_possible_truncation, reason = "key 30..=89")]
                let key = 30 + (frame / 37 % 60) as u8;
                // The note-off of the previous key, then the new note-on.
                if frame > 0 {
                    events.push(hyperion_core::Event::new(
                        offset,
                        EventBody::NoteOff {
                            channel: 0,
                            key: if key == 30 { 89 } else { key - 1 },
                            velocity: 0.0,
                            note_id: -1,
                        },
                    ));
                    expected.push(frame);
                }
                events.push(hyperion_core::Event::new(
                    offset,
                    EventBody::NoteOn {
                        channel: 0,
                        key,
                        velocity: 0.5,
                        note_id: -1,
                        tuning: 0.0,
                    },
                ));
                expected.push(frame);
            }
            let transport = TransportInfo {
                continuous_frames: first,
                host_time_ns: host_of(first),
                ..TransportInfo::default()
            };
            let mut ctx = ProcessContext {
                frames: block,
                main: buffer.view_mut(),
                aux_inputs: &[],
                aux_outputs: &mut [],
                events_in: &events,
                events_out: &mut events_out,
                sysex_in: &[],
                transport: &transport,
            };
            assert_rt_safe(|| ext.process(&mut ctx));
            first += u64::from(block);
        }
        let sent: Vec<TimedMidi> = core::iter::from_fn(|| consumer.pop())
            .filter(|m| matches!(m.bytes[0] & 0xf0, 0x80 | 0x90))
            .collect();
        assert_eq!(sent.len(), expected.len(), "block {block}");
        for (m, &frame) in sent.iter().zip(&expected) {
            assert_eq!(m.frame, frame, "block {block}");
            #[allow(
                clippy::cast_precision_loss,
                reason = "nanoseconds, compared to half a frame"
            )]
            let off = (m.due_ns as f64 - (host_of(frame) + SEND_AHEAD) as f64).abs();
            assert!(
                off < half_frame,
                "block {block}, frame {frame}: {off} ns off"
            );
        }
    }
}

// (b) -----------------------------------------------------------------------------------------

#[test]
fn the_return_enters_the_track_chain() {
    let level = |volume: f32, cfg: ExternalInstrumentConfig| {
        let shared = ExternalShared::new(&cfg);
        let log = StubLog::new();
        let mut desc = session(ext_insert(&shared, Hardware::default(), &log), false);
        desc.tracks[1].volume = volume;
        let (out, _) = play_live(&desc, 1.0);
        (peak(&out), shared.status(), shared.return_peak())
    };
    let (full, status, _) = level(1.0, config(600, 0.0));
    let (half, _, _) = level(0.5, config(600, 0.0));
    println!(
        "return at the master: fader 1 -> {full:.4} ({:.2} dB), fader 0.5 -> {half:.4} ({:.2} dB)",
        20.0 * full.log10(),
        20.0 * half.log10()
    );
    assert!(
        (full - 0.5).abs() < 1e-3,
        "the click's 0.5 peak arrives: {full}"
    );
    assert!(
        (half / full - 0.5).abs() < 1e-3,
        "the track's fader applies: {half}"
    );
    assert_eq!(status, ExternalStatus::Ready);

    // Another input pair carries nothing; an input the device lacks is reported.
    let other = ExternalInstrumentConfig {
        return_left: 6,
        return_right: Some(7),
        ..config(600, 0.0)
    };
    assert_eq!(level(1.0, other).0, 0.0);
    let missing = ExternalInstrumentConfig {
        return_left: 40,
        return_right: None,
        ..config(600, 0.0)
    };
    let (silent, status, _) = level(1.0, missing);
    assert_eq!((silent, status), (0.0, ExternalStatus::NoReturn));
}

// (c) -----------------------------------------------------------------------------------------

#[test]
fn compensation_lines_the_return_up_with_the_timeline() {
    let hw = Hardware::default();
    let n = 600;
    let (ext, reference, latency) = onsets(&ExternalShared::new(&config(n, 0.0)), hw);
    println!(
        "compensated: external {ext}, reference {reference}, plan latency {latency}, diff {}",
        diff(ext, reference)
    );
    assert_eq!(latency, n);
    assert_eq!(reference, 24_000 + n as usize, "the timeline at the output");
    assert!(diff(ext, reference).abs() <= 1);

    let (ext0, ref0, latency0) = onsets(&ExternalShared::new(&config(0, 0.0)), hw);
    println!(
        "uncompensated: external {ext0}, reference {ref0}, plan latency {latency0}, diff {}",
        diff(ext0, ref0)
    );
    assert_eq!((latency0, ref0), (0, 24_000));
    assert_eq!(diff(ext0, ref0), i64::from(n));
}

// (d) -----------------------------------------------------------------------------------------

/// Runs a ping on a stopped engine and returns its result.
fn ping(hw: Hardware, cfg: ExternalInstrumentConfig) -> Result<u32, PingError> {
    let shared = ExternalShared::new(&cfg);
    let log = StubLog::new();
    let desc = session(ext_insert(&shared, hw, &log), false);
    let (mut engine, mut handle) = live_engine();
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    let _ = run_blocks(&mut engine, &mut handle, 4);
    assert!(shared.start_ping());
    handle.shared().wake();
    let mut loudest = 0.0f32;
    for _ in 0..800 {
        let out = run_blocks(&mut engine, &mut handle, 1);
        loudest = loudest.max(peak(&out));
        match shared.poll_ping(SR) {
            PingPoll::Running => {}
            PingPoll::Finished(result) => {
                assert_eq!(loudest, 0.0, "the track is muted while it pings");
                assert!(log.count() >= 8, "four notes and their releases");
                println!(
                    "ping: delay {} noise {} -> {result:?} (floor {:.4})",
                    hw.delay,
                    hw.noise,
                    shared.ping_floor()
                );
                return result.map(|m| m.offset_frames);
            }
            PingPoll::Idle => panic!("the ping vanished"),
        }
    }
    panic!("the ping never finished");
}

#[test]
fn ping_finds_the_known_delay_also_with_noise() {
    for delay in [1, 255, 600, 4_801, 18_000] {
        for noise in [0.0, 0.01, 0.05] {
            let hw = Hardware {
                delay,
                noise,
                ..Hardware::default()
            };
            assert_eq!(ping(hw, config(0, 0.0)), Ok(u32::try_from(delay).unwrap()));
        }
    }
    // Nothing on the return pair, and a pair the device lacks.
    let elsewhere = Hardware {
        inputs: (6, 7),
        noise: 0.01,
        ..Hardware::default()
    };
    assert_eq!(
        ping(elsewhere, config(0, 0.0)),
        Err(PingError::ReturnSilent)
    );
    let missing = ExternalInstrumentConfig {
        return_left: 40,
        ..config(0, 0.0)
    };
    assert_eq!(ping(Hardware::default(), missing), Err(PingError::NoReturn));
}

// (e) -----------------------------------------------------------------------------------------

#[test]
fn the_manual_offset_adds_on_top_of_the_measured_one() {
    let hw = Hardware::default();
    let measured = ping(hw, config(0, 0.0)).expect("ping");
    assert_eq!(measured, 600);
    for (ms, expected) in [(2.5, 720u32), (-1.0, 552)] {
        let shared = ExternalShared::new(&config(measured, ms));
        assert_eq!(shared.offset_frames(SR), expected);
        let (ext, reference, latency) = onsets(&shared, hw);
        println!(
            "manual {ms} ms: offset {latency}, external {ext}, reference {reference}, diff {}",
            diff(ext, reference)
        );
        assert_eq!(latency, expected);
        assert_eq!(
            diff(ext, reference),
            i64::from(measured) - i64::from(expected),
            "the manual part moves the return by exactly its frames"
        );
    }

    // Live: the offset changes on a running plan, the compiler is told, the next plan follows.
    let shared = ExternalShared::new(&config(measured, 0.0));
    let log = StubLog::new();
    let mut desc = session(ext_insert(&shared, hw, &log), true);
    mute(&mut desc, REF);
    let (engine, mut handle) = live_engine();
    let mut compiler = SessionCompiler::new();
    let config_for = PlanConfig::for_engine(engine.config());
    let plan = compiler
        .compile(&desc, &tempo(), &config_for)
        .expect("compile");
    assert_eq!(plan.latency_frames(), 600);
    handle.send_session(&mut compiler, plan).expect("send");
    shared.set_manual_offset_ms(2.5);
    assert!(compiler.set_insert_latency(InsertId(1), shared.offset_frames(SR)));
    let plan = compiler
        .compile(&desc, &tempo(), &config_for)
        .expect("compile");
    assert_eq!(plan.latency_frames(), 720);
    drop(engine);
}

// (f) -----------------------------------------------------------------------------------------

fn render(desc: &SessionDesc, seconds: f64) -> Vec<f32> {
    let plan = SessionCompiler::new()
        .compile(
            desc,
            &tempo(),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: BLOCK,
                mode: ProcessMode::Offline,
            },
        )
        .expect("compile");
    let mut left = Vec::new();
    #[allow(clippy::cast_possible_truncation, reason = "a few seconds")]
    let end = (seconds * SR) as i64;
    render_offline::<()>(
        plan,
        &RenderOptions {
            end,
            block_frames: BLOCK,
            ..RenderOptions::default()
        },
        &RenderProgress::new(),
        |view| {
            left.extend_from_slice(view.channel(0));
            Ok(())
        },
    )
    .expect("render");
    left
}

#[test]
fn offline_export_needs_real_time_or_plays_an_aligned_print() {
    let hw = Hardware::default();
    let shared = ExternalShared::new(&config(600, 0.0));
    let log = StubLog::new();

    // Offline, unfrozen: nothing goes to the hardware, the track is silent and says why.
    let mut desc = session(ext_insert(&shared, hw, &log), true);
    assert_eq!(
        export_mode(&desc, &[EXT]),
        ExternalExport::NeedsRealtime(vec![EXT])
    );
    mute(&mut desc, REF);
    let out = render(&desc, 1.0);
    assert_eq!(peak(&out), 0.0);
    assert_eq!(
        log.count(),
        0,
        "no MIDI reaches hardware from an offline render"
    );
    assert_eq!(shared.status(), ExternalStatus::RealtimeRenderRequired);
    assert!(shared.start_ping());
    let _ = render(&desc, 0.1);
    assert_eq!(
        shared.poll_ping(SR),
        PingPoll::Finished(Err(PingError::NotRealtime))
    );

    // Print: the track alone in real time, captured at the output, aligned, frozen.
    let (capture, latency) = play_live(&desc, 1.0);
    assert_eq!(latency, 600);
    let printed = align_print([&capture, &capture], 0, latency);
    println!(
        "print: captured onset {:?}, aligned onset {:?}",
        onset(&capture, 0.05),
        onset(printed.channel(0), 0.05)
    );
    let mut frozen = session(ext_insert(&shared, hw, &log), true);
    frozen.tracks[1].frozen = Some(FrozenTrack {
        source: Arc::new(MemoryClipSource::new(Arc::new(printed), SR)),
    });
    assert_eq!(export_mode(&frozen, &[EXT]), ExternalExport::Offline);
    let sent = log.count();
    let mut only_ext = frozen.clone();
    mute(&mut only_ext, REF);
    let mut only_ref = frozen;
    mute(&mut only_ref, EXT);
    let ext = onset(&render(&only_ext, 1.0), 0.05).expect("printed click");
    let reference = onset(&render(&only_ref, 1.0), 0.05).expect("reference click");
    println!(
        "offline export from the print: external {ext}, reference {reference}, diff {}",
        diff(ext, reference)
    );
    assert_eq!(reference, 24_000);
    assert!(diff(ext, reference).abs() <= 1);
    assert_eq!(log.count(), sent, "the print plays without the hardware");
}

// Tip 2 ----------------------------------------------------------------------------------------

/// Runs one block with `time` under the real-time guard; returns the left output.
fn run_block_at(
    engine: &mut Engine,
    handle: &mut hyperion_engine::EngineHandle,
    out: &mut AudioBuffer,
    time: StreamTime,
) -> Vec<f32> {
    assert_rt_safe(|| {
        engine.run_device_block(BLOCK, AudioView::empty(), out.view_mut(), time);
    });
    handle.poll();
    out.channel(0).to_vec()
}

/// The external track alone (no reference), its wake flag given to the engine.
fn awake_session(shared: &Arc<ExternalShared>, hw: Hardware, log: &Arc<StubLog>) -> SessionDesc {
    let mut desc = session(ext_insert(shared, hw, log), false);
    desc.tracks
        .iter_mut()
        .find(|t| t.id == EXT)
        .expect("external track")
        .editor_wakes
        .push(shared.editor_wake());
    desc
}

/// Plays 1 s, stops and runs on with no `wake()` call: (frame where the engine rested, frame
/// where the processor stopped running, frame of the stop).
fn rest_after_stop(tail_seconds: f64) -> (u64, u64, u64) {
    let shared = ExternalShared::new(&config(600, 0.0));
    shared.set_return_tail_seconds(tail_seconds);
    let log = StubLog::new();
    let desc = awake_session(&shared, Hardware::default(), &log);
    let (mut engine, mut handle) = live_engine();
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a small positive count"
    )]
    let blocks_per_second = (SR / f64::from(BLOCK)).ceil() as u64;
    for _ in 0..blocks_per_second {
        let _ = run_block_at(&mut engine, &mut handle, &mut out, StreamTime::default());
    }
    handle.transport(TransportCommand::Stop).expect("stop");
    let stop = blocks_per_second * u64::from(BLOCK);
    let mut rested = None;
    for k in blocks_per_second..blocks_per_second * 14 {
        let _ = run_block_at(&mut engine, &mut handle, &mut out, StreamTime::default());
        if rested.is_none() && handle.shared().is_idle() {
            rested = Some((k + 1) * u64::from(BLOCK));
        }
    }
    let rested = rested.expect("the engine rests again after the tail");
    (rested, shared.processed_until(), stop)
}

#[test]
fn the_track_keeps_the_engine_awake_for_its_tail_without_wake() {
    // Tail 5 s: awake until stop + offset (600) + 5 s, then the idle gate's 3 s of silence.
    let (rested, ran_until, stop) = rest_after_stop(5.0);
    let window = stop + 600 + 5 * 48_000;
    let expected = window + 3 * 48_000;
    println!(
        "awake: stop {stop}, window ends {window}, rested at {rested} (expected {expected} + one \
         or two blocks), processor ran until {ran_until}"
    );
    // Device-block granularity: the last woken block holds the window's end, and the idle
    // gate counts its 3 s from that block (it counts the woken block's own frames), so the
    // rest lands within one block before `expected`.
    assert!(
        rested + u64::from(BLOCK) >= expected,
        "awake through the tail and the idle delay"
    );
    assert!(rested <= expected + 2 * u64::from(BLOCK), "and not longer");
    assert!(
        ran_until >= window,
        "the processor ran through its tail window with no wake() call"
    );
    assert!(ran_until <= rested, "and stopped once the engine rested");

    // Tail 0: only the offset after the stop; rests about 5 s earlier.
    let (rested_short, _, _) = rest_after_stop(0.0);
    println!("awake with tail 0: rested at {rested_short}");
    assert!(rested_short + 5 * 48_000 <= rested + u64::from(BLOCK));
}

#[test]
fn a_ping_wakes_a_resting_engine_by_itself() {
    let shared = ExternalShared::new(&config(0, 0.0));
    let log = StubLog::new();
    let desc = awake_session(&shared, Hardware::default(), &log);
    let (mut engine, mut handle) = live_engine();
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut blocks = 0;
    while !handle.shared().is_idle() {
        let _ = run_block_at(&mut engine, &mut handle, &mut out, StreamTime::default());
        blocks += 1;
        assert!(blocks < 2_000, "the engine rests when nothing plays");
    }
    let resting_at = shared.processed_until();
    let _ = run_block_at(&mut engine, &mut handle, &mut out, StreamTime::default());
    assert_eq!(
        shared.processed_until(),
        resting_at,
        "resting: not processed"
    );
    assert!(shared.start_ping());
    for _ in 0..800 {
        let _ = run_block_at(&mut engine, &mut handle, &mut out, StreamTime::default());
        if let PingPoll::Finished(result) = shared.poll_ping(SR) {
            println!(
                "ping on a resting engine (no wake call): {result:?} after {blocks} quiet blocks"
            );
            assert_eq!(result.map(|m| m.offset_frames), Ok(600));
            return;
        }
    }
    panic!("the ping never finished on a resting engine");
}

/// A simulated device behind the reference port: a sender thread's view of the MIDI queue
/// (it plays a click `delay` frames after a note-on's frame) and the capture writer.
struct Device {
    consumer: hyperion_rt::spsc::Consumer<TimedMidi>,
    writer: CaptureWriter,
    pending: Vec<u64>,
    sent: Vec<TimedMidi>,
    delay: u64,
}

impl Device {
    /// Writes device inputs 4 and 5 for the block starting at `first` (before the engine runs
    /// it), as a duplex driver does.
    fn capture(&mut self, first: u64) {
        let mut a = vec![0.0f32; BLOCK as usize];
        for (i, s) in a.iter_mut().enumerate() {
            let frame = first + i as u64;
            for &start in &self.pending {
                if frame >= start && frame - start < CLICK_LEN as u64 {
                    *s += click(usize::try_from(frame - start).unwrap_or(0));
                }
            }
        }
        let silent = vec![0.0f32; BLOCK as usize];
        self.writer
            .write(first, &[&silent, &silent, &silent, &silent, &a, &a]);
    }

    /// The sender thread takes what the block queued.
    fn take_midi(&mut self) {
        while let Some(m) = self.consumer.pop() {
            if m.bytes[0] == 0x99 && m.bytes[2] > 0 {
                self.pending.push(m.frame + self.delay);
            }
            self.sent.push(m);
        }
    }
}

fn ring_port_insert(
    shared: &Arc<ExternalShared>,
    port: &Arc<std::sync::Mutex<Option<RingExternalPort>>>,
    tap: Option<Arc<PrintTap>>,
) -> InsertDesc {
    let (shared, port) = (Arc::clone(shared), Arc::clone(port));
    InsertDesc::new(
        InsertId(1),
        Arc::new(move || -> Box<dyn Processor> {
            let ring = port.lock().expect("port").take().expect("one instance");
            let ext = ExternalInstrument::new(Arc::clone(&shared), Box::new(ring));
            Box::new(match &tap {
                Some(tap) => ext.with_print_tap(Arc::clone(tap)),
                None => ext,
            })
        }),
        BusLayout::stereo_instrument(),
    )
}

#[test]
fn the_reference_port_carries_midi_and_return_through_the_engine() {
    const SEND_AHEAD: u64 = 3_000_000;
    let shared = ExternalShared::new(&config(600, 0.0));
    let (producer, consumer) = midi_queue(64);
    let (writer, reader) = capture_ring(8, 4 * BLOCK);
    writer.set_device_inputs(8);
    let ring = RingExternalPort::new(vec![None, None, Some(producer)], reader, SEND_AHEAD);
    let stats = ring.stats();
    let port = Arc::new(std::sync::Mutex::new(Some(ring)));
    let desc = session(ring_port_insert(&shared, &port, None), true);
    let mut only_ext = desc.clone();
    mute(&mut only_ext, REF);
    let mut device = Device {
        consumer,
        writer,
        pending: Vec::new(),
        sent: Vec::new(),
        delay: 600,
    };
    let (mut engine, mut handle) = live_engine();
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &only_ext,
            &tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    assert_eq!(plan.latency_frames(), 600);
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut left = Vec::new();
    let host0 = 1_000_000_000u64;
    for k in 0..200u64 {
        let first = k * u64::from(BLOCK);
        device.capture(first);
        let time = StreamTime {
            sample_position: first,
            host_time_ns: host0 + first * 1_000_000_000 / 48_000,
            discontinuity: false,
        };
        left.extend(run_block_at(&mut engine, &mut handle, &mut out, time));
        device.take_midi();
    }
    // Ordering and due times: the note-on at beat 1 then its note-off, due at the frame's host
    // time plus the send-ahead.
    let notes: Vec<_> = device
        .sent
        .iter()
        .filter(|m| m.bytes[0] & 0xe0 == 0x80)
        .map(|m| (m.frame, m.bytes[0], m.due_ns))
        .collect();
    println!("reference port: {notes:?}");
    assert_eq!(notes.len(), 2);
    assert_eq!((notes[0].0, notes[0].1), (24_000, 0x99));
    assert_eq!((notes[1].0, notes[1].1), (30_000, 0x89));
    for &(frame, _, due) in &notes {
        assert_eq!(due, host0 + frame * 1_000_000_000 / 48_000 + SEND_AHEAD);
    }
    assert_eq!(shared.status(), ExternalStatus::Ready);
    assert_eq!((stats.overruns(), stats.missing_output()), (0, 0));
    // The return, read by engine frame from the capture ring, meets the timeline at the output
    // exactly as on the stub: onset at 24 000 + plan latency 600.
    let ext = onset(&left, 0.05).expect("return click");
    println!(
        "reference port: output onset {ext} (expected {})",
        24_000 + 600
    );
    assert_eq!(ext, 24_600);
}

#[test]
fn the_reference_port_reports_overruns_and_missing_devices() {
    let shared = ExternalShared::new(&config(0, 0.0));
    let (producer, _consumer) = midi_queue(2);
    let (writer, reader) = capture_ring(8, 4 * BLOCK);
    writer.set_device_inputs(8);
    let mut ext = ExternalInstrument::new(
        Arc::clone(&shared),
        Box::new(RingExternalPort::new(
            vec![None, None, Some(producer)],
            reader,
            0,
        )),
    );
    ext.prepare(&PrepareInfo {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        layout: BusLayout::stereo_instrument(),
    })
    .expect("prepare");
    let mut writer = writer;
    let mut run = |ext: &mut ExternalInstrument, first: u64, notes: u8| {
        let silent = vec![0.0f32; BLOCK as usize];
        let ins: Vec<&[f32]> = (0..8).map(|_| silent.as_slice()).collect();
        writer.write(first, &ins);
        let events: Vec<hyperion_core::Event> = (0..notes)
            .map(|key| {
                hyperion_core::Event::new(
                    u32::from(key),
                    EventBody::NoteOn {
                        channel: 0,
                        key,
                        velocity: 1.0,
                        note_id: -1,
                        tuning: 0.0,
                    },
                )
            })
            .collect();
        let mut buffer = AudioBuffer::new(2, BLOCK as usize);
        let mut events_out = EventBuffer::with_capacity(8);
        let transport = TransportInfo {
            continuous_frames: first,
            ..TransportInfo::default()
        };
        let mut ctx = ProcessContext {
            frames: BLOCK,
            main: buffer.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &events,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_rt_safe(|| {
            ext.process(&mut ctx);
        });
    };
    run(&mut ext, 0, 10);
    println!(
        "overrun: sent {} dropped {} (queue of 2, 10 notes)",
        shared.sent(),
        shared.dropped()
    );
    assert_eq!((shared.sent(), shared.dropped()), (2, 8));
    assert_eq!(shared.status(), ExternalStatus::Ready);
    drop(_consumer);
    run(&mut ext, u64::from(BLOCK), 0);
    assert_eq!(
        shared.status(),
        ExternalStatus::NoMidiOutput,
        "the sender went away"
    );
    // The capture ring loses its device: no return.
    run(&mut ext, 2 * u64::from(BLOCK), 0);
    let (dead_writer, dead_reader) = capture_ring(8, 4 * BLOCK);
    dead_writer.set_device_inputs(0);
    let mut missing = ExternalInstrument::new(
        Arc::clone(&shared),
        Box::new(RingExternalPort::new(vec![], dead_reader, 0)),
    );
    missing
        .prepare(&PrepareInfo {
            sample_rate: SR,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            layout: BusLayout::stereo_instrument(),
        })
        .expect("prepare");
    run(&mut missing, 3 * u64::from(BLOCK), 0);
    assert_eq!(shared.status(), ExternalStatus::NoReturn);
}

#[test]
fn the_print_tap_records_an_aligned_print_in_real_time() {
    let hw = Hardware::default();
    let shared = ExternalShared::new(&config(600, 0.0));
    let log = StubLog::new();
    let tap = PrintTap::new(48_000);
    let insert = {
        let (shared, log, tap) = (Arc::clone(&shared), Arc::clone(&log), Arc::clone(&tap));
        InsertDesc::new(
            InsertId(1),
            Arc::new(move || -> Box<dyn Processor> {
                Box::new(
                    ExternalInstrument::new(
                        Arc::clone(&shared),
                        Box::new(LoopbackStub::new(hw, Arc::clone(&log))),
                    )
                    .with_print_tap(Arc::clone(&tap)),
                )
            }),
            BusLayout::stereo_instrument(),
        )
    };
    let desc = session(insert, true);
    let mut only_ext = desc.clone();
    mute(&mut only_ext, REF);
    // The track's fader and the master do not touch the tap: it takes the return pre-chain.
    let mut take = PrintTake::new(Arc::clone(&tap));
    tap.arm();
    let (mut engine, mut handle) = live_engine();
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &only_ext,
            &tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    for _ in 0..200 {
        // run_block_at runs every block under assert_rt_safe: the tap writes without allocating.
        let _ = run_block_at(&mut engine, &mut handle, &mut out, StreamTime::default());
        take.drain();
    }
    tap.disarm();
    assert_eq!(tap.overflow(), 0);
    let frames = take.frames();
    let print = take.finish();
    let printed = onset(print.channel(0), 0.05).expect("printed click");
    println!(
        "print tap: {frames} frames drained, aligned onset {printed} (reference 24000), latency \
         {}",
        tap.latency_frames()
    );
    assert_eq!(tap.latency_frames(), 600);
    assert_eq!(
        printed, 24_000,
        "onset at the reference frame after the print"
    );
    assert_eq!(print.channel(0)[24_000], click(0));

    // Frozen with the take, the offline export plays it at the reference frame too.
    let mut frozen = desc;
    frozen.tracks[1].frozen = Some(FrozenTrack {
        source: Arc::new(MemoryClipSource::new(Arc::new(print), SR)),
    });
    let mut only_ref = frozen.clone();
    mute(&mut only_ref, EXT);
    mute(&mut frozen, REF);
    let ext = onset(&render(&frozen, 1.0), 0.05).expect("frozen print");
    let reference = onset(&render(&only_ref, 1.0), 0.05).expect("reference");
    println!("print tap export: external {ext}, reference {reference}");
    assert_eq!(ext, reference);
}

// (g) -----------------------------------------------------------------------------------------

/// A plug-in with `lines[0].len()` frames of latency: a plain delay.
struct LatePlugin {
    lines: [Vec<f32>; 2],
    position: usize,
}

impl Processor for LatePlugin {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let len = self.lines[0].len();
        let start = self.position;
        for ch in 0..ctx.main.num_channels().min(2) {
            let line = &mut self.lines[ch];
            let mut at = start;
            for s in ctx
                .main
                .channel_mut(ch)
                .iter_mut()
                .take(ctx.frames as usize)
            {
                core::mem::swap(s, &mut line[at]);
                at = (at + 1) % len;
            }
        }
        self.position = (start + ctx.frames as usize) % len;
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        u32::try_from(self.lines[0].len()).unwrap_or(u32::MAX)
    }
}

/// On an external MIDI track the session's plug-in delay compensation
/// delays the MIDI to the port (so a synth heard straight from the hardware lines up with
/// the plug-in latency) instead of the return at the sum: the return still arrives where it
/// did, the plan latency stays. Off (every 1.x project): the MIDI leaves at the timeline.
#[test]
fn external_midi_is_delayed_by_graph_latency() {
    const LATE: usize = 1_000;
    let hw = Hardware::default();
    let play = |external_midi: bool| {
        let shared = ExternalShared::new(&config(0, 0.0));
        let log = StubLog::new();
        let mut desc = session(ext_insert(&shared, hw, &log), true);
        desc.tracks[1].external_midi = external_midi;
        desc.tracks[2].inserts.push(InsertDesc::new(
            InsertId(3),
            Arc::new(|| -> Box<dyn Processor> {
                Box::new(LatePlugin {
                    lines: [vec![0.0; LATE], vec![0.0; LATE]],
                    position: 0,
                })
            }),
            BusLayout::stereo_effect(),
        ));
        mute(&mut desc, REF);
        let (out, latency) = play_live(&desc, 1.0);
        let note_on = log
            .all()
            .into_iter()
            .find(|m| m.2[0] == 0x99)
            .map(|m| m.1)
            .expect("a note-on reached the port");
        (note_on, onset(&out, 0.05).expect("the return"), latency)
    };
    let (note_off_flag, onset_off_flag, latency_off_flag) = play(false);
    let (note_on_flag, onset_on_flag, latency_on_flag) = play(true);
    println!(
        "external MIDI note-on: {note_off_flag} -> {note_on_flag}; return onset \
         {onset_off_flag} -> {onset_on_flag}; plan latency {latency_off_flag} -> {latency_on_flag}"
    );
    assert_eq!(latency_off_flag, u32::try_from(LATE).unwrap());
    assert_eq!(
        latency_on_flag,
        u32::try_from(LATE).unwrap(),
        "the plan latency stays"
    );
    assert_eq!(
        note_off_flag, 24_000,
        "off: the MIDI leaves at the timeline"
    );
    assert_eq!(
        note_on_flag,
        24_000 + LATE as u64,
        "on: the MIDI leaves as late as the session's plug-in latency"
    );
    assert_eq!(
        onset_on_flag, onset_off_flag,
        "the return is still aligned: delayed once, not twice"
    );
    assert_eq!(onset_off_flag, 24_000 + 600 + LATE);
}
