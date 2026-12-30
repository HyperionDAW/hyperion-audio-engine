//! Control-side handle of the recorder.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;

use hyperion_rt::spsc::Producer;

use super::latency::LatencyModel;
use super::midi::{MidiTakeOptions, assemble};
use super::peaks::{LivePeak, PeakTable};
use super::rt::RtCommand;
use super::types::{
    AudioArm, MidiInputFilter, RecordError, RecordEvent, RecorderStats, Shared, WriterThreadInfo,
};
use super::writer::{Control, WriterOutput};
use crate::session::TrackId;
use crate::tempo::TempoMap;

/// Control-side half of the recorder: arms tracks, sets the latency model and collects finished
/// takes. Owns the writer thread; dropping the handle finishes open takes and joins it.
#[derive(Debug)]
pub struct RecorderHandle {
    commands: Producer<RtCommand>,
    control: Sender<Control>,
    results: Receiver<WriterOutput>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    audio_armed: HashSet<TrackId>,
    midi_armed: HashSet<TrackId>,
    max_audio: usize,
    max_midi: usize,
    midi_options: MidiTakeOptions,
    /// Live peak rings and the track each lane was last given to.
    peaks: Arc<PeakTable>,
    lanes: Vec<Option<TrackId>>,
    /// Takes whose results [`RecorderHandle::poll_finished_takes`] returned.
    done_takes: u64,
}

impl RecorderHandle {
    #[allow(
        clippy::too_many_arguments,
        reason = "the parts the recorder constructor built"
    )]
    pub(crate) fn new(
        commands: Producer<RtCommand>,
        control: Sender<Control>,
        results: Receiver<WriterOutput>,
        shared: Arc<Shared>,
        thread: JoinHandle<()>,
        max_audio: usize,
        max_midi: usize,
        peaks: Arc<PeakTable>,
    ) -> Self {
        let lanes = vec![None; peaks.lanes()];
        Self {
            commands,
            control,
            results,
            shared,
            thread: Some(thread),
            audio_armed: HashSet::new(),
            midi_armed: HashSet::new(),
            max_audio,
            max_midi,
            midi_options: MidiTakeOptions::default(),
            peaks,
            lanes,
            done_takes: 0,
        }
    }

    /// The live peak lane for `track`: its own, else a free one, else the lane of a track that
    /// is no longer armed. A lane given to another track starts empty.
    fn lane_for(&mut self, track: TrackId) -> Option<usize> {
        if let Some(lane) = self.lanes.iter().position(|t| *t == Some(track)) {
            return Some(lane);
        }
        let lane = self.lanes.iter().position(Option::is_none).or_else(|| {
            self.lanes
                .iter()
                .position(|t| t.is_some_and(|t| !self.audio_armed.contains(&t)))
        })?;
        if let Some(ring) = self.peaks.ring_or_init(lane) {
            ring.reset();
        }
        self.lanes[lane] = Some(track);
        Some(lane)
    }

    /// Replaces `out` with the live peaks of the take `track` is recording, or recorded last,
    /// oldest first: one [`LivePeak`] per captured stretch
    /// (one per device callback unless a loop wrap or a punch point splits it), no pre-roll and
    /// no post-roll, the last [`LIVE_PEAK_CAPACITY`](super::LIVE_PEAK_CAPACITY) of them. A new
    /// take starts empty. Returns `false` (and leaves `out` empty) when there are none, also for
    /// a track that was never armed. Lock-free; `out` keeps its capacity between calls.
    pub fn copy_live_peaks(&self, track: TrackId, out: &mut Vec<LivePeak>) -> bool {
        match self.lanes.iter().position(|t| *t == Some(track)) {
            Some(lane) => self.peaks.copy(lane, out),
            None => {
                out.clear();
                false
            }
        }
    }

    fn push(&mut self, command: RtCommand) -> Result<(), RecordError> {
        self.commands
            .push(command)
            .map_err(|_| RecordError::QueueFull)
    }

    /// Arms `track` for audio recording (or changes its input and file target). Takes start when
    /// the transport records over it. Changing the input of a recording track ends its take.
    ///
    /// # Errors
    /// [`RecordError::TooManyTracks`], [`RecordError::QueueFull`], [`RecordError::Writer`].
    pub fn arm_audio(&mut self, track: TrackId, arm: AudioArm) -> Result<(), RecordError> {
        if !self.audio_armed.contains(&track) && self.audio_armed.len() >= self.max_audio {
            return Err(RecordError::TooManyTracks);
        }
        // The writer learns the target before the audio thread can open a take with it.
        self.control
            .send(Control::Target {
                track,
                directory: arm.directory,
                name: arm.name,
            })
            .map_err(|_| RecordError::Writer("the writer thread has stopped".to_owned()))?;
        // Below the armed-track limit there is always a lane.
        let lane = self.lane_for(track).ok_or(RecordError::TooManyTracks)?;
        self.push(RtCommand::ArmAudio {
            track,
            input: arm.input,
            lane: u32::try_from(lane).unwrap_or(u32::MAX),
        })?;
        self.audio_armed.insert(track);
        Ok(())
    }

    /// Disarms `track`; its open take ends immediately (no post-roll).
    ///
    /// # Errors
    /// [`RecordError::QueueFull`].
    pub fn disarm_audio(&mut self, track: TrackId) -> Result<(), RecordError> {
        self.push(RtCommand::DisarmAudio(track))?;
        self.audio_armed.remove(&track);
        Ok(())
    }

    /// Arms `track` for MIDI recording of the live input events that pass `filter`.
    ///
    /// # Errors
    /// [`RecordError::TooManyTracks`], [`RecordError::QueueFull`].
    pub fn arm_midi(&mut self, track: TrackId, filter: MidiInputFilter) -> Result<(), RecordError> {
        if !self.midi_armed.contains(&track) && self.midi_armed.len() >= self.max_midi {
            return Err(RecordError::TooManyTracks);
        }
        self.push(RtCommand::ArmMidi { track, filter })?;
        self.midi_armed.insert(track);
        Ok(())
    }

    /// Disarms MIDI recording on `track`; its open take ends immediately.
    ///
    /// # Errors
    /// [`RecordError::QueueFull`].
    pub fn disarm_midi(&mut self, track: TrackId) -> Result<(), RecordError> {
        self.push(RtCommand::DisarmMidi(track))?;
        self.midi_armed.remove(&track);
        Ok(())
    }

    /// Sets the latency model (applied at the next captured segment). Set it before recording:
    /// a change during a take moves the capture position, which starts a new take run there.
    ///
    /// # Errors
    /// [`RecordError::QueueFull`].
    pub fn set_latency(&mut self, latency: LatencyModel) -> Result<(), RecordError> {
        self.push(RtCommand::SetLatency(latency))
    }

    /// How MIDI takes are turned into clips (default: legacy short-note rule).
    pub fn set_midi_options(&mut self, options: MidiTakeOptions) {
        self.midi_options = options;
    }

    /// Tracks armed for audio.
    pub fn audio_armed(&self) -> impl Iterator<Item = TrackId> + '_ {
        self.audio_armed.iter().copied()
    }

    /// Tracks armed for MIDI.
    pub fn midi_armed(&self) -> impl Iterator<Item = TrackId> + '_ {
        self.midi_armed.iter().copied()
    }

    /// Everything finished since the last call: committed audio takes (one per run), MIDI takes
    /// converted to clips with `tempo` (pass the map that was active while recording) and
    /// failures. Never blocks.
    pub fn poll_finished_takes(&mut self, tempo: &TempoMap) -> Vec<RecordEvent> {
        let mut events = Vec::new();
        loop {
            match self.results.try_recv() {
                Ok(WriterOutput::Event(e)) => events.push(e),
                Ok(WriterOutput::Midi(raw)) => events.extend(
                    assemble(&raw, tempo, &self.midi_options)
                        .into_iter()
                        .map(RecordEvent::Midi),
                ),
                Ok(WriterOutput::TakeDone) => self.done_takes += 1,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        events
    }

    /// Takes begun whose results [`RecorderHandle::poll_finished_takes`] has not returned yet:
    /// still being recorded, or ended and on their way through the writer. Closing now would
    /// leave them out of the project. 0 also after a take too short to be kept.
    pub fn pending_takes(&self) -> u64 {
        let begun = self
            .shared
            .begun_takes
            .load(std::sync::atomic::Ordering::Relaxed);
        begun.saturating_sub(self.done_takes)
    }

    /// Whether an armed track has not taken in all that was recorded yet: takes trail the
    /// transport by the input latency (MIDI by
    /// [`RecorderConfig::midi_guard_frames`](super::RecorderConfig::midi_guard_frames) too), so
    /// for that long after recording ended a disarm cuts the end off a take, and an arm starts
    /// a take with the rest.
    pub fn is_catching_up(&self) -> bool {
        self.shared
            .catching_up
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Counters from the audio thread.
    pub fn stats(&self) -> RecorderStats {
        self.shared.stats()
    }

    /// How the take writer thread runs: whether it was raised above normal priority and the
    /// OS priority it read back. `None` until the thread has started.
    pub fn writer_thread(&self) -> Option<WriterThreadInfo> {
        self.shared.writer_thread()
    }

    /// Stops the writer: it writes everything the audio thread has queued, commits takes that
    /// are still open (marked damaged: their tail is missing), joins and returns every result not
    /// polled yet. Stop the engine (or stop capturing) first.
    pub fn shutdown(mut self, tempo: &TempoMap) -> Vec<RecordEvent> {
        self.stop_writer();
        self.poll_finished_takes(tempo)
    }

    fn stop_writer(&mut self) {
        if let Some(thread) = self.thread.take() {
            drop(self.control.send(Control::Shutdown));
            // A panic on the writer thread already lost its takes; nothing more to do here.
            drop(thread.join());
        }
    }
}

impl Drop for RecorderHandle {
    fn drop(&mut self) {
        self.stop_writer();
    }
}
