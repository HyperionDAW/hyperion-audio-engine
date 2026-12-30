//! The audio half of an LV2 instance: a [`Processor`] over the plug-in's descriptor calls.
//!
//! [`RawPlugin`] is the seam to the plug-in: on Linux the `LV2_Descriptor` functions of a
//! `lilv` instance, in the tests a plug-in written in Rust. [`Lv2Processor`] owns every port
//! buffer, sized in `prepare` and connected there (so `process` never reconnects), and per
//! block copies the host's audio into the input buffers, writes the MIDI events into the atom
//! input, sets the control ports, runs the plug-in, then copies the outputs back, reads its
//! MIDI output, publishes its output controls and hands it the worker's responses. `process`
//! does not allocate, lock or block.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hyperion_core::event::{Event, EventBody, scale};
use hyperion_core::{PrepareInfo, ProcessContext, ProcessStatus, Processor, ProcessorError, Tail};

use super::Lv2PortKind;
use super::atom::AtomSequence;
use super::ports::{ControlBank, PortPlan};
use super::worker::ScheduleFeature;

/// The plug-in calls the processor makes, in LV2 descriptor terms.
pub trait RawPlugin: Send {
    /// `connect_port`.
    ///
    /// # Safety
    /// `data` must stay valid for the port's type and size until it is connected again or the
    /// plug-in is gone.
    unsafe fn connect_port(&mut self, index: u32, data: *mut c_void);
    /// `activate`.
    fn activate(&mut self);
    /// `run` for `frames` frames.
    fn run(&mut self, frames: u32);
    /// `deactivate`.
    fn deactivate(&mut self);
    /// The worker interface's `work_response`; nothing for a plug-in without one.
    fn work_response(&mut self, _data: &[u8]) {}
    /// The worker interface's `end_run`; nothing for a plug-in without one.
    fn end_run(&mut self) {}
}

/// URIDs the processor writes and reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomIds {
    /// `atom:Sequence`.
    pub sequence: u32,
    /// `atom:Chunk`.
    pub chunk: u32,
    /// `midi:MidiEvent`.
    pub midi: u32,
}

/// Size of each atom port buffer: room for a dense block of MIDI.
pub const ATOM_BUFFER_BYTES: usize = 16 * 1024;
/// Largest worker response handed back in one piece.
const RESPONSE_BYTES: usize = 4096;

/// Keeps the plug-in's `run` and a main-thread call that must not overlap it (LV2 state save
/// and restore are in the instantiation threading class) apart, without a lock on the audio
/// side: the main thread raises `suspend` and waits until no block is running; the audio
/// thread marks a block as running and skips it (silence) while `suspend` is up. Both sides
/// use sequentially consistent order, so one always sees the other's flag.
#[derive(Debug, Default)]
pub struct RunGate {
    suspend: AtomicBool,
    running: AtomicBool,
}

impl RunGate {
    /// Audio thread: enters a block; `false` when the block must be skipped.
    fn enter(&self) -> bool {
        self.running.store(true, Ordering::SeqCst);
        if self.suspend.load(Ordering::SeqCst) {
            self.running.store(false, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Audio thread: leaves a block entered with `true`.
    fn leave(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    /// Main thread: runs `f` while no block runs; blocks started meanwhile are silent. Waits
    /// at most `limit` for a running block to end, then gives up with `None`.
    pub fn exclusive<R>(&self, limit: Duration, f: impl FnOnce() -> R) -> Option<R> {
        self.suspend.store(true, Ordering::SeqCst);
        let began = Instant::now();
        while self.running.load(Ordering::SeqCst) {
            if began.elapsed() > limit {
                self.suspend.store(false, Ordering::SeqCst);
                return None;
            }
            std::thread::yield_now();
        }
        let result = f();
        self.suspend.store(false, Ordering::SeqCst);
        Some(result)
    }
}

/// Buffers that exist only after `prepare`.
#[derive(Debug, Default)]
struct Buffers {
    audio_in: Vec<Box<[f32]>>,
    side_in: Vec<Box<[f32]>>,
    audio_out: Vec<Box<[f32]>>,
    side_out: Vec<Box<[f32]>>,
    cv: Vec<Box<[f32]>>,
    midi_in: Option<AtomSequence>,
    midi_out: Option<AtomSequence>,
    /// Other atom ports: `(input, buffer)`.
    atoms: Vec<(bool, AtomSequence)>,
    frames: usize,
}

/// The audio half of one LV2 instance.
#[derive(Debug)]
pub struct Lv2Processor<P: RawPlugin> {
    plugin: P,
    plan: PortPlan,
    controls: ControlBank,
    ids: AtomIds,
    worker: Option<ScheduleFeature>,
    response: Box<[u8]>,
    buffers: Buffers,
    active: bool,
    gate: Arc<RunGate>,
    /// `reset` asked for silence: the next block starts with "all sound off" and "all notes
    /// off" on every channel (LV2 has no real-time reset call).
    silence: bool,
}

/// The MIDI 1.0 messages of `body` (up to three: a program change with its bank), each as
/// bytes and length, handed to `emit`. Events with no MIDI 1.0 form are skipped.
pub(crate) fn midi_messages(body: &EventBody, mut emit: impl FnMut(&[u8])) {
    let ch = |c: u8| c & 0x0f;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "velocity is clamped to 0..=1 before scaling to 0..=127"
    )]
    let velocity = |v: f32| (v.clamp(0.0, 1.0) * 127.0).round() as u8;
    match *body {
        EventBody::NoteOn {
            channel,
            key,
            velocity: v,
            ..
        } => emit(&[0x90 | ch(channel), key & 0x7f, velocity(v).max(1)]),
        EventBody::NoteOff {
            channel,
            key,
            velocity: v,
            ..
        } => emit(&[0x80 | ch(channel), key & 0x7f, velocity(v)]),
        EventBody::PolyPressure {
            channel,
            key,
            value,
        } => emit(&[0xa0 | ch(channel), key & 0x7f, scale::down7(value)]),
        EventBody::ControlChange {
            channel,
            controller,
            value,
        } => emit(&[0xb0 | ch(channel), controller & 0x7f, scale::down7(value)]),
        EventBody::ChannelPressure { channel, value } => {
            emit(&[0xd0 | ch(channel), scale::down7(value)]);
        }
        EventBody::PitchBend { channel, value } => {
            let v = scale::down14(value);
            let lsb = u8::try_from(v & 0x7f).unwrap_or(0);
            let msb = u8::try_from((v >> 7) & 0x7f).unwrap_or(0);
            emit(&[0xe0 | ch(channel), lsb, msb]);
        }
        EventBody::ProgramChange {
            channel,
            program,
            bank,
        } => {
            if let Some((msb, lsb)) = bank {
                emit(&[0xb0 | ch(channel), 0, msb & 0x7f]);
                emit(&[0xb0 | ch(channel), 32, lsb & 0x7f]);
            }
            emit(&[0xc0 | ch(channel), program & 0x7f]);
        }
        EventBody::Midi1 { bytes, len } => {
            let len = usize::from(len).min(3);
            if len > 0 && bytes[0] >= 0x80 {
                emit(&bytes[..len]);
            }
        }
        _ => {}
    }
}

fn zeroed(frames: usize) -> Box<[f32]> {
    vec![0.0; frames].into_boxed_slice()
}

impl<P: RawPlugin> Lv2Processor<P> {
    /// The processor of `plugin` with the ports of `plan`. `worker` is the `worker:schedule`
    /// feature the plug-in was created with, if any.
    #[must_use]
    pub fn new(
        plugin: P,
        plan: PortPlan,
        controls: ControlBank,
        ids: AtomIds,
        worker: Option<ScheduleFeature>,
    ) -> Self {
        Self {
            plugin,
            plan,
            controls,
            ids,
            worker,
            response: vec![0; RESPONSE_BYTES].into_boxed_slice(),
            buffers: Buffers::default(),
            active: false,
            gate: Arc::new(RunGate::default()),
            silence: false,
        }
    }

    /// The port plan.
    #[must_use]
    pub fn plan(&self) -> &PortPlan {
        &self.plan
    }

    /// The control values.
    #[must_use]
    pub fn controls(&self) -> &ControlBank {
        &self.controls
    }

    /// The gate that keeps main-thread state calls and `run` apart.
    #[must_use]
    pub fn gate(&self) -> &Arc<RunGate> {
        &self.gate
    }

    fn stop(&mut self) {
        if self.active {
            self.plugin.deactivate();
            self.active = false;
        }
    }

    /// Allocates the buffers for blocks of `frames` and connects every port to its own.
    fn connect(&mut self, frames: usize) {
        let plan = &self.plan;
        let b = &mut self.buffers;
        b.frames = frames;
        b.audio_in = plan.audio_in.iter().map(|_| zeroed(frames)).collect();
        b.side_in = plan.side_chain_in.iter().map(|_| zeroed(frames)).collect();
        b.audio_out = plan.audio_out.iter().map(|_| zeroed(frames)).collect();
        b.side_out = plan.side_chain_out.iter().map(|_| zeroed(frames)).collect();
        b.midi_in = plan
            .midi_in
            .map(|_| AtomSequence::with_capacity(ATOM_BUFFER_BYTES));
        b.midi_out = plan
            .midi_out
            .map(|_| AtomSequence::with_capacity(ATOM_BUFFER_BYTES));
        b.cv.clear();
        b.atoms.clear();
        for &(_, kind, input) in &plan.unused {
            match kind {
                Lv2PortKind::Atom => b
                    .atoms
                    .push((input, AtomSequence::with_capacity(ATOM_BUFFER_BYTES))),
                _ => b.cv.push(zeroed(frames)),
            }
        }
        let audio = |ports: &[u32], bufs: &mut [Box<[f32]>]| {
            ports
                .iter()
                .copied()
                .zip(bufs.iter_mut().map(|buf| buf.as_mut_ptr().cast::<c_void>()))
                .collect::<Vec<_>>()
        };
        let mut connections = audio(&plan.audio_in, &mut b.audio_in);
        connections.extend(audio(&plan.side_chain_in, &mut b.side_in));
        connections.extend(audio(&plan.audio_out, &mut b.audio_out));
        connections.extend(audio(&plan.side_chain_out, &mut b.side_out));
        if let (Some(port), Some(buf)) = (plan.midi_in, b.midi_in.as_mut()) {
            connections.push((port, buf.as_mut_ptr()));
        }
        if let (Some(port), Some(buf)) = (plan.midi_out, b.midi_out.as_mut()) {
            connections.push((port, buf.as_mut_ptr()));
        }
        let mut cv = b.cv.iter_mut();
        let mut atoms = b.atoms.iter_mut();
        for &(port, kind, _) in &plan.unused {
            let data = match kind {
                Lv2PortKind::Atom => atoms.next().map(|(_, a)| a.as_mut_ptr()),
                _ => cv.next().map(|c| c.as_mut_ptr().cast::<c_void>()),
            };
            if let Some(data) = data {
                connections.push((port, data));
            }
        }
        connections.extend(
            self.controls
                .connections()
                .map(|(port, value)| (port, value.cast::<c_void>())),
        );
        for (port, data) in connections {
            // SAFETY: every buffer is owned by `self.buffers` or `self.controls` and stays
            // where it is until the next `connect` (which reconnects every port) or drop
            // (after which the plug-in is not run again).
            unsafe { self.plugin.connect_port(port, data) };
        }
    }

    /// Writes the block's events into the MIDI input sequence.
    fn write_midi(&mut self, events: &[Event], frames: u32) {
        let ids = self.ids;
        let Some(seq) = self.buffers.midi_in.as_mut() else {
            return;
        };
        seq.clear_input(ids.sequence);
        if core::mem::take(&mut self.silence) {
            for channel in 0..16u8 {
                let _ = seq.push_event(0, ids.midi, &[0xb0 | channel, 120, 0]);
                let _ = seq.push_event(0, ids.midi, &[0xb0 | channel, 123, 0]);
            }
        }
        for event in events {
            let frame = i64::from(event.frame.min(frames.saturating_sub(1)));
            // A full buffer drops the rest of the block's events.
            midi_messages(&event.body, |bytes| {
                let _ = seq.push_event(frame, ids.midi, bytes);
            });
        }
    }
}

impl<P: RawPlugin> Processor for Lv2Processor<P> {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.stop();
        let frames = usize::try_from(info.max_block_frames.max(1)).unwrap_or(1);
        self.connect(frames);
        self.plugin.activate();
        self.active = true;
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = usize::try_from(ctx.frames)
            .unwrap_or(0)
            .min(self.buffers.frames)
            .min(ctx.main.frames());
        if !self.active || frames == 0 || !self.gate.enter() {
            ctx.main.clear();
            return ProcessStatus::Continue;
        }
        self.run_block(ctx, frames);
        self.gate.leave();
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        // `deactivate`/`activate` are not real-time calls; silence through MIDI instead.
        self.silence = true;
    }

    fn release(&mut self) {
        self.stop();
    }

    fn tail(&self) -> Tail {
        Tail::None
    }
}

impl<P: RawPlugin> Lv2Processor<P> {
    /// One block between the gate's `enter` and `leave`.
    fn run_block(&mut self, ctx: &mut ProcessContext<'_, '_>, frames: usize) {
        let n = u32::try_from(frames).unwrap_or(0);
        let b = &mut self.buffers;
        for (c, buf) in b.audio_in.iter_mut().enumerate() {
            match ctx.main.get_channel_mut(c) {
                Some(src) => buf[..frames].copy_from_slice(&src[..frames]),
                None => buf[..frames].fill(0.0),
            }
        }
        for (c, buf) in b.side_in.iter_mut().enumerate() {
            match ctx.aux_inputs.first().and_then(|v| v.get_channel(c)) {
                Some(src) => buf[..frames].copy_from_slice(&src[..frames]),
                None => buf[..frames].fill(0.0),
            }
        }
        let ids = self.ids;
        if let Some(out) = b.midi_out.as_mut() {
            out.prepare_output(ids.chunk);
        }
        for (input, seq) in &mut b.atoms {
            if *input {
                seq.clear_input(ids.sequence);
            } else {
                seq.prepare_output(ids.chunk);
            }
        }
        self.write_midi(ctx.events_in, n);
        self.controls.before_run();
        self.plugin.run(n);
        self.controls.after_run();

        let b = &mut self.buffers;
        let outputs = b.audio_out.len();
        for c in 0..ctx.main.num_channels() {
            let dst = ctx.main.channel_mut(c);
            match b.audio_out.get(c) {
                Some(buf) => {
                    dst[..frames].copy_from_slice(&buf[..frames]);
                    crate::reported::sanitize(&mut dst[..frames]);
                }
                None if outputs > 0 => dst[..frames].fill(0.0),
                // A plug-in with no audio output (a MIDI effect) passes the audio through.
                None => {}
            }
        }
        if let Some(aux) = ctx.aux_outputs.first_mut() {
            for (c, buf) in b.side_out.iter().enumerate() {
                if let Some(dst) = aux.get_channel_mut(c) {
                    let len = frames.min(dst.len());
                    dst[..len].copy_from_slice(&buf[..len]);
                    crate::reported::sanitize(&mut dst[..len]);
                }
            }
        }
        if let Some(out) = b.midi_out.as_ref() {
            for (frame, kind, bytes) in out.events() {
                if kind != ids.midi || bytes.is_empty() || bytes.len() > 3 {
                    continue;
                }
                let mut data = [0u8; 3];
                data[..bytes.len()].copy_from_slice(bytes);
                let frame =
                    u32::try_from(frame.clamp(0, i64::from(n.saturating_sub(1)))).unwrap_or(0);
                let len = u8::try_from(bytes.len()).unwrap_or(3);
                // A full output buffer drops the rest.
                let _ = ctx
                    .events_out
                    .push(Event::new(frame, EventBody::Midi1 { bytes: data, len }));
            }
        }
        if let Some(worker) = self.worker.as_mut() {
            let plugin = &mut self.plugin;
            worker.deliver_responses(&mut self.response, |data| plugin.work_response(data));
            plugin.end_run();
        }
    }
}

impl<P: RawPlugin> Drop for Lv2Processor<P> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lv2::Lv2Port;
    use hyperion_core::{AudioBuffer, BusLayout, EventBuffer, ProcessMode, TransportInfo};

    const IDS: AtomIds = AtomIds {
        sequence: 1,
        chunk: 2,
        midi: 3,
    };

    /// Gain plug-in: port 0 audio in, 1 audio out, 2 gain, 3 MIDI in, 4 MIDI out, 5 output
    /// control counting the MIDI input bytes; it answers every block with one note at frame 2.
    #[derive(Default)]
    struct Fake {
        ports: [usize; 6],
        log: Vec<&'static str>,
    }

    // SAFETY: the test drives the fake from one thread.
    unsafe impl Send for Fake {}

    impl RawPlugin for Fake {
        unsafe fn connect_port(&mut self, index: u32, data: *mut c_void) {
            self.ports[index as usize] = data as usize;
        }
        fn activate(&mut self) {
            self.log.push("activate");
        }
        fn deactivate(&mut self) {
            self.log.push("deactivate");
        }
        fn run(&mut self, frames: u32) {
            // SAFETY: the processor connected every port to a live buffer of the right kind:
            // audio buffers of at least `frames`, one `f32` per control, atom buffers of
            // `ATOM_BUFFER_BYTES` that are 8-byte aligned.
            unsafe {
                let input =
                    core::slice::from_raw_parts(self.ports[0] as *const f32, frames as usize);
                let output =
                    core::slice::from_raw_parts_mut(self.ports[1] as *mut f32, frames as usize);
                let gain = *(self.ports[2] as *const f32);
                for (o, i) in output.iter_mut().zip(input) {
                    *o = i * gain;
                }
                let midi_in = self.ports[3] as *const u8;
                let size = *(midi_in as *const u32) as usize;
                let mut at = 16;
                let mut bytes = 0.0f32;
                while at + 16 <= 8 + size {
                    let len = *(midi_in.add(at + 8) as *const u32) as usize;
                    bytes += len as f32;
                    at += 16 + len.div_ceil(8) * 8;
                }
                *(self.ports[5] as *mut f32) = bytes;
                let out = self.ports[4] as *mut u8;
                assert_eq!(*(out.add(4) as *const u32), IDS.chunk, "output prepared");
                *(out as *mut u32) = 8 + 24;
                *(out.add(4) as *mut u32) = IDS.sequence;
                *(out.add(8) as *mut u64) = 0;
                *(out.add(16) as *mut i64) = 2;
                *(out.add(24) as *mut u32) = 3;
                *(out.add(28) as *mut u32) = IDS.midi;
                core::ptr::copy_nonoverlapping([0x90u8, 64, 100].as_ptr(), out.add(32), 3);
            }
        }
    }

    fn port(index: u32, kind: Lv2PortKind, input: bool) -> Lv2Port {
        Lv2Port {
            index,
            symbol: format!("p{index}"),
            name: String::new(),
            kind,
            input,
            side_chain: false,
            midi: kind == Lv2PortKind::Atom,
            range: (kind == Lv2PortKind::Control).then_some((0.0, 4.0, 1.0)),
        }
    }

    #[test]
    fn the_gate_keeps_state_calls_and_blocks_apart() {
        let gate = RunGate::default();
        // A block in progress: the main thread gives up after its limit.
        assert!(gate.enter());
        assert_eq!(gate.exclusive(Duration::from_millis(5), || 1), None);
        gate.leave();
        // No block running: the call runs, and a block started meanwhile is skipped.
        let inner = gate.exclusive(Duration::from_millis(5), || gate.enter());
        assert_eq!(inner, Some(false));
        assert!(gate.enter(), "blocks run again afterwards");
        gate.leave();
    }

    #[test]
    fn a_block_runs_gain_midi_and_controls_through_the_ports() {
        let plan = PortPlan::new(&[
            port(0, Lv2PortKind::Audio, true),
            port(1, Lv2PortKind::Audio, false),
            port(2, Lv2PortKind::Control, true),
            port(3, Lv2PortKind::Atom, true),
            port(4, Lv2PortKind::Atom, false),
            port(5, Lv2PortKind::Control, false),
        ]);
        let controls = ControlBank::new(&plan);
        let mut processor = Lv2Processor::new(Fake::default(), plan, controls, IDS, None);
        processor
            .prepare(&PrepareInfo {
                sample_rate: 48_000.0,
                max_block_frames: 8,
                mode: ProcessMode::Realtime,
                layout: BusLayout::stereo_effect(),
            })
            .unwrap();
        processor.controls().values().set(0, 2.0);
        processor.reset();

        let mut main = AudioBuffer::new(2, 8);
        main.view_mut().fill(0.5);
        let events = [Event::new(
            1,
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 1.0,
                note_id: 0,
                tuning: 0.0,
            },
        )];
        let mut events_out = EventBuffer::with_capacity(8);
        let transport = TransportInfo::default();
        let mut ctx = ProcessContext {
            frames: 8,
            main: main.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &events,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_eq!(processor.process(&mut ctx), ProcessStatus::Continue);
        // Channel 0 is the plug-in's output (0.5 * 2), channel 1 has no port: silent.
        assert!(main.channel(0).iter().all(|&s| (s - 1.0).abs() < 1e-6));
        assert!(main.channel(1).iter().all(|s| s.abs() < 1e-9));
        // 32 silence messages from `reset` and the note: 33 * 3 bytes.
        assert_eq!(processor.controls().values().output(0), Some(99.0));
        let out: Vec<_> = events_out
            .as_slice()
            .iter()
            .map(|e| (e.frame, e.body))
            .collect();
        assert_eq!(
            out,
            vec![(
                2,
                EventBody::Midi1 {
                    bytes: [0x90, 64, 100],
                    len: 3
                }
            )]
        );
        // A plug-in that writes broken samples does not get them into the mix.
        processor.controls().values().set(0, f32::NAN);
        main.view_mut().fill(0.5);
        let mut ctx = ProcessContext {
            frames: 8,
            main: main.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &[],
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_eq!(processor.process(&mut ctx), ProcessStatus::Continue);
        assert!(main.channel(0).iter().all(|s| s.abs() < 1e-9));
        processor.release();
        assert_eq!(processor.plugin.log, vec!["activate", "deactivate"]);
    }
}
