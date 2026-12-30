//! Real-time capture side of the recorder.

use core::sync::atomic::Ordering;
use std::sync::Arc;

use hyperion_core::{AudioView, Event, EventBody};
use hyperion_midi::mpe::{ChainMpeState, expression_over};
use hyperion_rt::spsc::{Consumer, Producer};

use super::latency::{LatencyModel, Piece, PieceKind, TimelineHistory};
use super::packet::{AudioEnd, AudioPacket, Chunk, MidiPacket, Outbox};
use super::peaks::PeakTable;
use super::types::{InputChannels, MidiInputFilter, Shared};
use crate::session::TrackId;
use crate::transport::Segment;

/// Upper bound of commands applied per [`RecorderRt::capture`] call.
const MAX_COMMANDS_PER_CALL: usize = 64;

/// Control -> audio thread commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RtCommand {
    ArmAudio {
        track: TrackId,
        input: InputChannels,
        /// Live peak lane of the track ([`PeakTable`]).
        lane: u32,
    },
    DisarmAudio(TrackId),
    ArmMidi {
        track: TrackId,
        filter: MidiInputFilter,
    },
    DisarmMidi(TrackId),
    SetLatency(LatencyModel),
}

/// The audio-thread half of the recorder. See the [module documentation](super) for how the
/// engine drives it.
///
/// Everything here is allocation-, lock-, I/O- and panic-free. Drop it off the audio thread (it
/// owns chunk buffers).
#[derive(Debug)]
pub struct RecorderRt {
    history: TimelineHistory,
    latency: LatencyModel,
    /// Delay of the input mixer's strip chains, on top of `latency.input` for audio.
    insert_latency: u32,
    audio_comp: i64,
    midi_comp: i64,
    /// Device position where the last recorded stretch ends.
    recorded_to: i64,
    /// Stream sample position minus recorder device position.
    stream_base: i64,
    commands: Consumer<RtCommand>,
    audio: AudioSide,
    midi: MidiSide,
    shared: Arc<Shared>,
}

impl RecorderRt {
    pub(crate) fn new(
        history_spans: usize,
        commands: Consumer<RtCommand>,
        audio: AudioParts,
        midi: MidiParts,
        shared: Arc<Shared>,
    ) -> Self {
        Self {
            history: TimelineHistory::new(history_spans),
            latency: LatencyModel::default(),
            insert_latency: 0,
            audio_comp: 0,
            midi_comp: 0,
            recorded_to: i64::MIN,
            stream_base: 0,
            commands,
            audio: AudioSide::new(audio, Arc::clone(&shared)),
            midi: MidiSide::new(midi, Arc::clone(&shared)),
            shared,
        }
    }

    /// Starts a device period: `stream_position` is `StreamTime::sample_position` of its first
    /// frame, `discontinuity` the stream's xrun flag (marks every open take damaged). Anchors the
    /// stream positions of [`RecorderRt::push_midi`] to the recorder clock. Call once per device
    /// period, before its MIDI input and segments. Real-time safe.
    pub fn begin_block(&mut self, stream_position: u64, discontinuity: bool) {
        self.drain_commands();
        let stream = i64::try_from(stream_position).unwrap_or(i64::MAX);
        self.stream_base = stream - self.history.end();
        self.audio.period = self.audio.period.wrapping_add(1);
        if discontinuity {
            for slot in &mut self.audio.slots {
                if let Some(take) = &mut slot.take {
                    take.damaged = true;
                }
            }
            self.midi.mark_damaged();
        }
    }

    /// A device block was lost to a dropout ([`Engine::process_dropout`](crate::Engine)): its
    /// input was not captured and the timeline did not move, so the takes stay aligned but
    /// miss that audio. Marks every open take damaged. Real-time safe.
    pub fn note_dropout(&mut self) {
        for slot in &mut self.audio.slots {
            if let Some(take) = &mut slot.take {
                take.damaged = true;
            }
        }
        self.midi.mark_damaged();
    }

    /// Queues one live MIDI input event that happened at stream sample position `position`
    /// (`SampleClock::sample_at(host_ns)` of its timestamp, without playthrough latency), from
    /// event port `port`, routed to `track` (the live target the event plays on,
    /// [`LiveMidiEvent::track`](crate::LiveMidiEvent)). Only the take of the MIDI-armed slot of
    /// that same track records it: with two armed tracks, each take keeps only its own events.
    /// Only note-on/off/choke and kept expression are recorded; everything else is ignored.
    /// Returns `false` if the event was dropped (pending list full while recording).
    /// Real-time safe: the track id is a `Copy` field of the fixed-capacity pending list.
    pub fn push_midi(&mut self, position: u64, port: u16, track: TrackId, body: EventBody) -> bool {
        // Controllers announce their bend range when they are plugged in, long before a take.
        if let Some(zone) = self.midi.zones.get_mut(usize::from(port)) {
            zone.track_body(&body);
        }
        if !self.midi.is_active() {
            return true;
        }
        let note = matches!(
            body,
            EventBody::NoteOn { .. } | EventBody::NoteOff { .. } | EventBody::NoteChoke { .. }
        );
        let expression = if note {
            None
        } else {
            let kept = self.midi.keep_expression(port, &body);
            if kept.is_none() {
                return true;
            }
            kept
        };
        let device = i64::try_from(position).unwrap_or(i64::MAX) - self.stream_base;
        self.midi
            .push_pending(device - self.midi_comp, port, track, body, expression)
    }

    /// Captures one transport segment. Call for **every** segment the transport produces, in
    /// order, including stopped and count-in segments: the recorder's device clock is the sum of
    /// the segment lengths.
    ///
    /// `input` is the device input of the processed chunk (the frame range the segment's
    /// `offset`/`frames` index into); an empty or too short view records silence.
    ///
    /// Real-time safe.
    pub fn capture(&mut self, segment: &Segment, input: &AudioView<'_>) {
        self.drain_commands();
        self.audio.flush_outbox();
        self.midi.flush_outbox();
        if segment.frames == 0 {
            return;
        }
        self.history.push(segment);
        let device_start = self.history.end() - i64::from(segment.frames);
        let seg_offset = segment.offset as usize;
        let input = if !input.is_empty() && input.frames() >= seg_offset + segment.frames as usize {
            *input
        } else {
            AudioView::empty()
        };
        if self.audio.is_active() {
            for piece in self
                .history
                .pieces(device_start - self.audio_comp, segment.frames)
            {
                self.audio
                    .piece(&piece, &input, seg_offset + piece.offset as usize);
            }
        }
        if self.midi.is_active() {
            // The MIDI cursor trails by a guard so events stamped during the previous period are
            // still ahead of it when they are pushed.
            let read_start = device_start - self.midi_comp - self.midi.guard;
            for piece in self.history.pieces(read_start, segment.frames) {
                self.midi.piece(&piece, read_start);
            }
            self.midi
                .retire_pending(read_start, read_start + i64::from(segment.frames));
        }
        let open = self.audio.open + self.midi.open;
        self.shared.open_takes.store(open as u64, Ordering::Relaxed);
        let end = self.history.end();
        if segment.recording {
            self.recorded_to = end;
        }
        let audio_behind = self.audio.is_active() && end - self.audio_comp < self.recorded_to;
        let midi_behind =
            self.midi.is_active() && end - self.midi_comp - self.midi.guard < self.recorded_to;
        self.shared
            .catching_up
            .store(audio_behind || midi_behind, Ordering::Relaxed);
    }

    /// Sets the delay the input mixer's strip chains add to the audio it hands over
    /// ([`crate::input::InputMixerRt::record_latency`]); the audio compensation grows by it.
    /// The engine sets it every block. Real-time safe.
    pub(crate) fn set_insert_latency(&mut self, frames: u32) {
        if frames != self.insert_latency {
            self.insert_latency = frames;
            self.audio_comp = self.audio_compensation();
        }
    }

    fn audio_compensation(&self) -> i64 {
        self.latency.audio_compensation() + i64::from(self.insert_latency)
    }

    /// `true` while at least one take is open (recording or waiting for its post-roll).
    pub fn is_capturing(&self) -> bool {
        self.audio.open + self.midi.open > 0
    }

    /// The latency model in use.
    pub fn latency(&self) -> LatencyModel {
        self.latency
    }

    fn drain_commands(&mut self) {
        for _ in 0..MAX_COMMANDS_PER_CALL {
            let Some(command) = self.commands.pop() else {
                break;
            };
            match command {
                RtCommand::ArmAudio { track, input, lane } => {
                    if !self
                        .audio
                        .arm(track, input, usize::try_from(lane).unwrap_or(usize::MAX))
                    {
                        Shared::add(&self.shared.rejected_arms, 1);
                    }
                }
                RtCommand::DisarmAudio(track) => self.audio.disarm(track),
                RtCommand::ArmMidi { track, filter } => {
                    if !self.midi.arm(track, filter) {
                        Shared::add(&self.shared.rejected_arms, 1);
                    }
                }
                RtCommand::DisarmMidi(track) => self.midi.disarm(track),
                RtCommand::SetLatency(latency) => {
                    self.latency = latency;
                    self.audio_comp = self.audio_compensation();
                    self.midi_comp = latency.midi_compensation();
                }
            }
        }
    }
}

/// The engine goes while takes are open (a device, sample rate or block size change, or a
/// released device replaces it): every open take ends here with the audio captured so far, so
/// the partly filled chunk reaches the writer instead of being lost with this half. Only queue
/// pushes; no allocation.
impl Drop for RecorderRt {
    fn drop(&mut self) {
        for i in 0..self.audio.slots.len() {
            self.audio.end_take(i);
        }
        for i in 0..self.midi.slots.len() {
            self.midi.end_take(i);
        }
    }
}

/// Queues of the audio side, created by the recorder constructor.
#[derive(Debug)]
pub(crate) struct AudioParts {
    pub slots: usize,
    pub tx: Producer<AudioPacket>,
    pub free: Consumer<Box<Chunk>>,
    /// Live peak rings, written by the slots.
    pub peaks: Arc<PeakTable>,
}

/// Queue and sizes of the MIDI side, created by the recorder constructor.
#[derive(Debug)]
pub(crate) struct MidiParts {
    pub slots: usize,
    pub tx: Producer<MidiPacket>,
    /// Pending input events held until the cursor reaches them.
    pub pending: usize,
    /// Frames the MIDI cursor trails the audio cursor.
    pub guard: u32,
}

#[derive(Debug, Clone, Copy)]
struct AudioTake {
    serial: u32,
    first_wraps: u64,
    epoch: u64,
    run: u32,
    next_run: u32,
    pass: u32,
    run_open: bool,
    next_timeline: i64,
    dropped: u64,
    damaged: bool,
}

#[derive(Debug)]
struct AudioSlot {
    track: Option<TrackId>,
    input: InputChannels,
    /// Live peak lane of the armed track.
    lane: usize,
    /// The newest live peak entry: `(device period, first, end, peak)`.
    live: Option<(u64, i64, i64, f32)>,
    take: Option<AudioTake>,
    chunk: Option<Box<Chunk>>,
}

#[derive(Debug)]
struct AudioSide {
    slots: Box<[AudioSlot]>,
    tx: Producer<AudioPacket>,
    free: Consumer<Box<Chunk>>,
    outbox: Outbox<AudioEnd>,
    armed: usize,
    open: usize,
    next_serial: u32,
    shared: Arc<Shared>,
    peaks: Arc<PeakTable>,
    /// Device periods begun ([`RecorderRt::begin_block`]): one live peak entry per period.
    period: u64,
}

/// Publishes `[first, end)` with `peak` for the slot: stretches of one device period that
/// follow each other share one entry (legacy: one entry per callback).
fn publish_live(
    ring: &super::peaks::PeakRing,
    live: &mut Option<(u64, i64, i64, f32)>,
    period: u64,
    (first, end, peak): (i64, i64, f32),
) {
    match *live {
        Some((p, f, e, m)) if p == period && e == first => {
            let peak = m.max(peak);
            ring.rewrite_last(f, end, peak);
            *live = Some((period, f, end, peak));
        }
        _ => {
            ring.publish(first, end, peak);
            *live = Some((period, first, end, peak));
        }
    }
}

/// Pushes the slot's chunk if it holds frames. Returns the frames lost if the queue refused it
/// (unreachable when the queue is sized for the whole pool).
fn push_chunk(chunk: &mut Option<Box<Chunk>>, tx: &mut Producer<AudioPacket>) -> u64 {
    let Some(c) = chunk.take_if(|c| c.frames > 0) else {
        return 0;
    };
    match tx.push(AudioPacket::Data(c)) {
        Ok(()) => 0,
        Err(AudioPacket::Data(mut c)) => {
            let lost = u64::from(c.frames);
            c.frames = 0;
            *chunk = Some(c);
            lost
        }
        Err(AudioPacket::End(_)) => 0,
    }
}

impl AudioSide {
    fn new(parts: AudioParts, shared: Arc<Shared>) -> Self {
        let slots = (0..parts.slots.max(1))
            .map(|_| AudioSlot {
                track: None,
                input: InputChannels::Mono(0),
                lane: usize::MAX,
                live: None,
                take: None,
                chunk: None,
            })
            .collect();
        Self {
            slots,
            tx: parts.tx,
            free: parts.free,
            // Room for one end marker per slot (the invariant `free >= open` keeps it so) plus
            // slack for takes that end while the writer is stalled.
            outbox: Outbox::new(parts.slots.max(1) * 2 + 8),
            armed: 0,
            open: 0,
            next_serial: 1,
            shared,
            peaks: parts.peaks,
            period: 0,
        }
    }

    fn is_active(&self) -> bool {
        self.armed > 0 || self.open > 0
    }

    fn flush_outbox(&mut self) {
        let tx = &mut self.tx;
        self.outbox
            .flush(|end| tx.push(AudioPacket::End(end)).is_ok());
    }

    fn arm(&mut self, track: TrackId, input: InputChannels, lane: usize) -> bool {
        if let Some(i) = self.slots.iter().position(|s| s.track == Some(track)) {
            self.slots[i].lane = lane;
            if self.slots[i].input != input {
                self.end_take(i);
                self.slots[i].input = input;
            }
            return true;
        }
        let Some(i) = self
            .slots
            .iter()
            .position(|s| s.track.is_none() && s.take.is_none())
        else {
            return false;
        };
        let slot = &mut self.slots[i];
        slot.track = Some(track);
        slot.input = input;
        slot.lane = lane;
        self.armed += 1;
        true
    }

    fn disarm(&mut self, track: TrackId) {
        let Some(i) = self.slots.iter().position(|s| s.track == Some(track)) else {
            return;
        };
        self.end_take(i);
        let slot = &mut self.slots[i];
        slot.track = None;
        self.armed -= 1;
        // Hand the idle chunk back to the pool (the writer recycles empty chunks).
        if let Some(mut c) = slot.chunk.take() {
            c.frames = 0;
            if let Err(AudioPacket::Data(c)) = self.tx.push(AudioPacket::Data(c)) {
                slot.chunk = Some(c);
            }
        }
    }

    fn end_take(&mut self, i: usize) {
        let slot = &mut self.slots[i];
        let Some(mut take) = slot.take.take() else {
            return;
        };
        let lost = push_chunk(&mut slot.chunk, &mut self.tx);
        if lost > 0 {
            take.dropped += lost;
            take.damaged = true;
            Shared::add(&self.shared.dropped_frames, lost);
        }
        let stored = self.outbox.push(AudioEnd {
            serial: take.serial,
            track: slot.track.unwrap_or(TrackId(0)),
            dropped_frames: take.dropped,
            damaged: take.damaged,
        });
        debug_assert!(stored, "audio outbox reservation violated");
        self.open -= 1;
        self.flush_outbox();
    }

    fn piece(&mut self, p: &Piece, input: &AudioView<'_>, input_start: usize) {
        for i in 0..self.slots.len() {
            if self.slots[i].track.is_none() {
                continue;
            }
            match p.kind {
                PieceKind::Unknown => {
                    if let Some(take) = &mut self.slots[i].take {
                        take.damaged = true;
                    }
                }
                PieceKind::Idle => self.end_take(i),
                PieceKind::Rolling { recording: false } => {
                    let slot = &mut self.slots[i];
                    if let Some(take) = &mut slot.take
                        && take.run_open
                    {
                        take.run_open = false;
                        let lost = push_chunk(&mut slot.chunk, &mut self.tx);
                        if lost > 0 {
                            take.dropped += lost;
                            take.damaged = true;
                            Shared::add(&self.shared.dropped_frames, lost);
                        }
                    }
                }
                PieceKind::Rolling { recording: true } => self.record(i, p, input, input_start),
            }
        }
    }

    fn record(&mut self, i: usize, p: &Piece, input: &AudioView<'_>, input_start: usize) {
        if self.slots[i].take.is_none() {
            // Keep room for the end marker of every open take (and this one).
            if self.outbox.free() <= self.open {
                Shared::add(&self.shared.dropped_frames, u64::from(p.frames));
                return;
            }
            self.slots[i].take = Some(AudioTake {
                serial: self.next_serial,
                first_wraps: p.wraps,
                epoch: p.epoch,
                run: 0,
                next_run: 0,
                pass: 0,
                run_open: false,
                next_timeline: p.timeline_start,
                dropped: 0,
                damaged: false,
            });
            self.next_serial = self.next_serial.wrapping_add(1).max(1);
            self.open += 1;
            Shared::add(&self.shared.begun_takes, 1);
            // The growing clip of a new take starts without a waveform (legacy reset at the
            // recording start).
            if let Some(ring) = self.peaks.ring(self.slots[i].lane) {
                ring.reset();
            }
            self.slots[i].live = None;
        }
        let Self {
            slots,
            tx,
            free,
            shared,
            peaks,
            period,
            ..
        } = self;
        let period = *period;
        let slot = &mut slots[i];
        let Some(take) = &mut slot.take else {
            return;
        };
        let contiguous =
            take.run_open && take.epoch == p.epoch && take.next_timeline == p.timeline_start;
        if !contiguous {
            let lost = push_chunk(&mut slot.chunk, tx);
            if lost > 0 {
                take.dropped += lost;
                take.damaged = true;
                Shared::add(&shared.dropped_frames, lost);
            }
            take.run = take.next_run;
            take.next_run = take.next_run.wrapping_add(1);
            take.run_open = true;
            take.epoch = p.epoch;
            take.next_timeline = p.timeline_start;
            take.pass = u32::try_from(p.wraps.saturating_sub(take.first_wraps)).unwrap_or(u32::MAX);
        }
        let channels = slot.input.channels();
        let track = slot.track.unwrap_or(TrackId(0));
        let ring = peaks.ring(slot.lane);
        let first = take.next_timeline;
        let mut peak = 0.0f32;
        let mut done = 0u32;
        while done < p.frames {
            let needs_push = slot.chunk.as_ref().is_some_and(|c| {
                c.frames > 0
                    && (c.frames >= c.capacity() || c.serial != take.serial || c.run != take.run)
            });
            if needs_push {
                let lost = push_chunk(&mut slot.chunk, tx);
                if lost > 0 {
                    take.dropped += lost;
                    take.damaged = true;
                    Shared::add(&shared.dropped_frames, lost);
                }
            }
            if slot.chunk.is_none() {
                slot.chunk = free.pop();
            }
            let Some(chunk) = slot.chunk.as_mut() else {
                // Pool exhausted: the writer fell behind. Keep the timeline running so the writer
                // fills the gap with silence and the rest of the take stays aligned.
                let rest = p.frames - done;
                take.dropped += u64::from(rest);
                take.damaged = true;
                take.next_timeline += i64::from(rest);
                Shared::add(&shared.dropped_frames, u64::from(rest));
                // Only what was written shows.
                if let Some(ring) = ring
                    && done > 0
                {
                    publish_live(
                        ring,
                        &mut slot.live,
                        period,
                        (first, first + i64::from(done), peak),
                    );
                }
                return;
            };
            if chunk.frames == 0 {
                chunk.serial = take.serial;
                chunk.track = track;
                chunk.channels = channels;
                chunk.run = take.run;
                chunk.pass = take.pass;
                chunk.timeline_start = take.next_timeline;
            }
            let n = (chunk.capacity() - chunk.frames).min(p.frames - done);
            let dst_range = chunk.frames as usize..(chunk.frames + n) as usize;
            let src_start = input_start + done as usize;
            for ch in 0..usize::from(channels) {
                let dst = &mut chunk.audio.channel_mut(ch)[dst_range.clone()];
                match input.get_channel(slot.input.source(ch)) {
                    Some(src) if src.len() >= src_start + n as usize => {
                        let src = &src[src_start..src_start + n as usize];
                        dst.copy_from_slice(src);
                        peak = src.iter().fold(peak, |m, s| m.max(s.abs()));
                    }
                    _ => dst.fill(0.0),
                }
            }
            chunk.frames += n;
            done += n;
            take.next_timeline += i64::from(n);
        }
        if let Some(ring) = ring
            && done > 0
        {
            publish_live(
                ring,
                &mut slot.live,
                period,
                (first, first + i64::from(done), peak),
            );
        }
        if slot
            .chunk
            .as_ref()
            .is_some_and(|c| c.frames >= c.capacity())
        {
            let lost = push_chunk(&mut slot.chunk, tx);
            if lost > 0 {
                take.dropped += lost;
                take.damaged = true;
                Shared::add(&shared.dropped_frames, lost);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MidiTake {
    serial: u32,
    first_wraps: u64,
    epoch: u64,
    run_open: bool,
    next_timeline: i64,
    dropped: u64,
    damaged: bool,
}

#[derive(Debug)]
struct MidiSlot {
    track: Option<TrackId>,
    filter: MidiInputFilter,
    take: Option<MidiTake>,
}

/// A live input event waiting for the MIDI cursor.
#[derive(Debug, Clone, Copy)]
struct PendingMidi {
    /// Recorder device position of the output the event was played against (compensated).
    at: i64,
    /// The track the event was routed to; only that track's take records it.
    track: TrackId,
    /// The event (`frame` unused).
    event: Event,
    /// Its curve value when it is a note expression message.
    expression: Option<LiveExpression>,
}

/// A note expression message worth recording.
#[derive(Debug, Clone, Copy)]
struct LiveExpression {
    channel: u8,
    /// Curve target: 0 pitch, 1 pressure, 2 timbre.
    target: u8,
    /// Curve value; pitch in units of 4 semitones, not limited.
    value: f32,
    /// The 1.x recorder would have kept it.
    coarse: bool,
    /// The controller announced the bend range of the channel.
    announced: bool,
}

/// Last expression values kept of one channel and target; NaN before the first.
#[derive(Debug, Clone, Copy)]
struct Kept {
    /// By [`FINE_STEP`].
    fine: f32,
    /// By [`EXPRESSION_STEP`], inside ±1.
    coarse: f32,
}

impl Kept {
    const NONE: [[Self; 3]; 16] = [[Self {
        fine: f32::NAN,
        coarse: f32::NAN,
    }; 3]; 16];
}

#[derive(Debug)]
struct MidiSide {
    slots: Box<[MidiSlot]>,
    tx: Producer<MidiPacket>,
    outbox: Outbox<MidiPacket>,
    /// Fixed capacity; never grows.
    pending: Vec<PendingMidi>,
    guard: i64,
    armed: usize,
    open: usize,
    /// Outbox slots promised to open takes: 2 with an open run (run end + take end), else 1.
    reserved: usize,
    next_serial: u32,
    /// Last expression value kept per channel and curve target (thins dense controller
    /// streams before they reach the queue).
    kept: [[Kept; 3]; 16],
    /// Bend ranges the controllers announced, per event port (two controllers may use the same
    /// channel); followed all the time, not only in a take.
    zones: Box<[ChainMpeState]>,
    shared: Arc<Shared>,
}

/// Event ports whose announced bend range is followed; bends from later ports are read like
/// those of a controller that announced nothing.
const FOLLOWED_PORTS: usize = 32;

/// Smallest move of an expression curve value that is recorded. A quarter of the step the
/// take assembly keeps (1/32), so thinning here does not change the recorded curve shape.
const EXPRESSION_STEP: f32 = 1.0 / 128.0;

/// The same per curve target for notes that bend further or move longer than the 1.x recorder
/// kept: 1.6 cents of pitch.
const FINE_STEP: [f32; 3] = [1.0 / 256.0, EXPRESSION_STEP, EXPRESSION_STEP];

impl MidiSide {
    fn new(parts: MidiParts, shared: Arc<Shared>) -> Self {
        let slots = (0..parts.slots.max(1))
            .map(|_| MidiSlot {
                track: None,
                filter: MidiInputFilter::ALL,
                take: None,
            })
            .collect();
        Self {
            slots,
            tx: parts.tx,
            outbox: Outbox::new(parts.slots.max(1) * 4 + 16),
            pending: Vec::with_capacity(parts.pending.max(1)),
            guard: i64::from(parts.guard),
            armed: 0,
            open: 0,
            reserved: 0,
            next_serial: 1,
            kept: Kept::NONE,
            zones: vec![ChainMpeState::new(); FOLLOWED_PORTS].into(),
            shared,
        }
    }

    /// The note expression message `body` from `port` is, when it moved its curve far enough from
    /// the last one kept; bends are read over the range the controller on that port announced.
    fn keep_expression(&mut self, port: u16, body: &EventBody) -> Option<LiveExpression> {
        let range = match *body {
            EventBody::PitchBend { channel, .. } => self
                .zones
                .get(usize::from(port))
                .and_then(|zone| zone.announced_bend_range(channel)),
            _ => None,
        };
        let (channel, target, value) = expression_over(body, range)?;
        let last = self
            .kept
            .get_mut(usize::from(channel & 0x0F))?
            .get_mut(usize::from(target))?;
        let step = *FINE_STEP.get(usize::from(target))?;
        let inside = value.clamp(-1.0, 1.0);
        // A NaN (nothing kept yet) is near nothing: the first message always passes.
        let near = |value: f32, last: f32, step: f32| (value - last).abs() < step;
        let fine = !near(value, last.fine, step);
        let coarse = !near(inside, last.coarse, EXPRESSION_STEP);
        if !fine && !coarse {
            return None;
        }
        last.fine = value;
        if coarse {
            last.coarse = inside;
        }
        Some(LiveExpression {
            channel,
            target,
            value,
            coarse,
            announced: range.is_some(),
        })
    }

    fn is_active(&self) -> bool {
        self.armed > 0 || self.open > 0
    }

    fn flush_outbox(&mut self) -> bool {
        let tx = &mut self.tx;
        self.outbox.flush(|m| tx.push(m).is_ok())
    }

    fn mark_damaged(&mut self) {
        for slot in &mut self.slots {
            if let Some(take) = &mut slot.take {
                take.damaged = true;
            }
        }
    }

    fn push_pending(
        &mut self,
        at: i64,
        port: u16,
        track: TrackId,
        body: EventBody,
        expression: Option<LiveExpression>,
    ) -> bool {
        if self.pending.len() >= self.pending.capacity() {
            Shared::add(&self.shared.dropped_midi_events, 1);
            self.mark_damaged();
            return false;
        }
        self.pending.push(PendingMidi {
            at,
            track,
            event: Event {
                frame: 0,
                port,
                body,
            },
            expression,
        });
        true
    }

    /// Forgets events the cursor has passed (`at < read_end`); counts the ones that arrived
    /// after the cursor had already passed them (processed at the cursor).
    fn retire_pending(&mut self, read_start: i64, read_end: i64) {
        let mut late = 0u64;
        self.pending.retain(|e| {
            if e.at >= read_end {
                return true;
            }
            if e.at < read_start {
                late += 1;
            }
            false
        });
        Shared::add(&self.shared.late_midi_events, late);
    }

    /// Queues a marker (space is guaranteed by the reservation) and sends what fits.
    fn marker(&mut self, packet: MidiPacket) {
        let stored = self.outbox.push(packet);
        debug_assert!(stored, "MIDI outbox reservation violated");
        self.flush_outbox();
    }

    fn arm(&mut self, track: TrackId, filter: MidiInputFilter) -> bool {
        if let Some(i) = self.slots.iter().position(|s| s.track == Some(track)) {
            self.slots[i].filter = filter;
            return true;
        }
        let Some(i) = self
            .slots
            .iter()
            .position(|s| s.track.is_none() && s.take.is_none())
        else {
            return false;
        };
        self.slots[i].track = Some(track);
        self.slots[i].filter = filter;
        self.armed += 1;
        true
    }

    fn disarm(&mut self, track: TrackId) {
        let Some(i) = self.slots.iter().position(|s| s.track == Some(track)) else {
            return;
        };
        self.end_take(i);
        self.slots[i].track = None;
        self.armed -= 1;
        if self.armed == 0 && self.open == 0 {
            self.pending.clear();
        }
    }

    fn close_run(&mut self, i: usize) {
        let Some(take) = &mut self.slots[i].take else {
            return;
        };
        if !take.run_open {
            return;
        }
        take.run_open = false;
        let packet = MidiPacket::RunEnd {
            serial: take.serial,
            timeline: take.next_timeline,
        };
        self.reserved -= 1;
        self.marker(packet);
    }

    fn end_take(&mut self, i: usize) {
        self.close_run(i);
        let Some(take) = self.slots[i].take.take() else {
            return;
        };
        self.reserved -= 1;
        self.open -= 1;
        self.marker(MidiPacket::End {
            serial: take.serial,
            track: self.slots[i].track.unwrap_or(TrackId(0)),
            dropped_events: take.dropped,
            damaged: take.damaged,
        });
    }

    /// Handles cursor piece `p` of a read range starting at device position `read_start`.
    fn piece(&mut self, p: &Piece, read_start: i64) {
        let window = Window {
            start: read_start + i64::from(p.offset),
            end: read_start + i64::from(p.offset) + i64::from(p.frames),
            // Late events (behind the cursor) are placed at the first frame of the range.
            catch_late: p.offset == 0,
        };
        for i in 0..self.slots.len() {
            if self.slots[i].track.is_none() {
                continue;
            }
            match p.kind {
                PieceKind::Unknown => {
                    if let Some(take) = &mut self.slots[i].take {
                        take.damaged = true;
                    }
                }
                PieceKind::Idle => self.end_take(i),
                PieceKind::Rolling { recording: false } => self.close_run(i),
                PieceKind::Rolling { recording: true } => self.record(i, p, &window),
            }
        }
    }

    fn record(&mut self, i: usize, p: &Piece, window: &Window) {
        let track = self.slots[i].track.unwrap_or(TrackId(0));
        if self.slots[i].take.is_none() {
            // Run start now, run end + take end later.
            if self.outbox.free() < self.reserved + 3 {
                self.drop_events(i, window);
                return;
            }
            self.slots[i].take = Some(MidiTake {
                serial: self.next_serial,
                first_wraps: p.wraps,
                epoch: p.epoch,
                run_open: false,
                next_timeline: p.timeline_start,
                dropped: 0,
                damaged: false,
            });
            // A new take hears every channel's next expression message.
            self.kept = Kept::NONE;
            self.next_serial = self.next_serial.wrapping_add(1).max(1);
            self.open += 1;
            Shared::add(&self.shared.begun_takes, 1);
            self.reserved += 1;
        }
        let Some(take) = self.slots[i].take else {
            return;
        };
        let contiguous =
            take.run_open && take.epoch == p.epoch && take.next_timeline == p.timeline_start;
        if !contiguous {
            self.close_run(i);
            if self.outbox.free() < self.reserved + 2 {
                self.drop_events(i, window);
                return;
            }
            let pass = u32::try_from(p.wraps.saturating_sub(take.first_wraps)).unwrap_or(u32::MAX);
            if let Some(t) = &mut self.slots[i].take {
                t.run_open = true;
                t.epoch = p.epoch;
                t.next_timeline = p.timeline_start;
            }
            self.reserved += 1;
            self.marker(MidiPacket::RunStart {
                serial: take.serial,
                track,
                pass,
                timeline: p.timeline_start,
            });
        }
        let filter = self.slots[i].filter;
        let mut dropped = 0u64;
        for k in 0..self.pending.len() {
            let e = self.pending[k];
            if e.track != track || !window.contains(e.at) {
                continue;
            }
            let timeline = p.timeline_start + (e.at - window.start).max(0);
            let packet = if let Some((channel, key, velocity)) = filter.note(&e.event) {
                MidiPacket::Note {
                    serial: take.serial,
                    timeline,
                    channel,
                    key,
                    velocity,
                }
            } else if let Some(x) = e
                .expression
                .filter(|x| filter.expression(e.event.port, x.channel))
            {
                MidiPacket::Expression {
                    serial: take.serial,
                    timeline,
                    channel: x.channel,
                    target: x.target,
                    value_bits: x.value.to_bits(),
                    coarse: x.coarse,
                    announced: x.announced,
                }
            } else {
                continue;
            };
            // Notes go straight into the queue only behind every queued marker.
            if !(self.outbox.is_empty() || self.flush_outbox()) || self.tx.push(packet).is_err() {
                dropped += 1;
            }
        }
        if let Some(t) = &mut self.slots[i].take {
            t.next_timeline = p.timeline_start + i64::from(p.frames);
            if dropped > 0 {
                t.dropped += dropped;
                t.damaged = true;
                Shared::add(&self.shared.dropped_midi_events, dropped);
            }
        }
    }

    fn drop_events(&mut self, i: usize, window: &Window) {
        let filter = self.slots[i].filter;
        let track = self.slots[i].track;
        let n = self
            .pending
            .iter()
            .filter(|e| {
                Some(e.track) == track
                    && window.contains(e.at)
                    && (filter.note(&e.event).is_some()
                        || e.expression
                            .is_some_and(|x| filter.expression(e.event.port, x.channel)))
            })
            .count() as u64;
        if let Some(t) = &mut self.slots[i].take {
            t.damaged = true;
            t.dropped += n;
        }
        Shared::add(&self.shared.dropped_midi_events, n);
    }
}

/// Device range of one cursor piece.
#[derive(Debug, Clone, Copy)]
struct Window {
    start: i64,
    end: i64,
    catch_late: bool,
}

impl Window {
    fn contains(&self, at: i64) -> bool {
        at < self.end && (at >= self.start || self.catch_late)
    }
}
