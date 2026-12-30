//! Recording: latency-compensated audio and MIDI capture into takes.
//!
//! ```text
//!  RecorderHandle ──RtCommand──▶ RecorderRt                 (SPSC: arm/disarm/latency)
//!  RecorderHandle ──Control────▶ writer thread              (mpsc: file targets, shutdown)
//!  RecorderRt ──AudioPacket────▶ writer thread              (SPSC: chunks + take ends)
//!  RecorderRt ◀──Box<Chunk>──── writer thread               (SPSC: recycled chunk pool)
//!  RecorderRt ──MidiPacket─────▶ writer thread              (SPSC: runs + notes + take ends)
//!  RecorderHandle ◀──results─── writer thread               (mpsc: committed takes, failures)
//! ```
//!
//! [`recorder`] builds the audio-thread half ([`RecorderRt`]), the control-side
//! [`RecorderHandle`] and the disk writer thread.
//!
//! # Latency model
//! One place maps a captured frame to the timeline: [`LatencyModel`] plus the timeline history
//! (see [`latency`]). An input frame captured at device time `D` belongs to the timeline position
//! the engine rendered at `D - (input + output + user_offset)`; inside a contiguous block this is
//! [`compensated_position`]. MIDI uses `midi_input` instead of `input`. Punch in/out, pre-roll and
//! loop passes are all evaluated on these compensated positions: the recorder records a frame
//! exactly when the transport's `Segment::recording` was set for the output it was played
//! against, so pre-roll audio is captured but trimmed, the punch window is cut at the
//! compensated punch points, and the input that arrives after stop (post-roll, `compensation`
//! frames) still completes the take.
//!
//! # Takes
//! One *recording* = one armed track from the moment the compensated timeline starts recording
//! until the transport stops (in compensated time) or the track is disarmed. Audio: one
//! WAV per recording (32-bit float, or the legacy 24-bit with [`RecordEncoding::Pcm24`]), written as `<name>_<n>.recording.part` and atomically renamed
//! to `<name>_<n>.wav` after header patch + `fsync`. A recording splits into *takes* at every
//! timeline jump or recording gap: each loop pass, each punch window, each locate. Every take is
//! reported as a [`RecordedTake`] (file range, timeline start, pass index); passes of one file
//! share the path. This is the legacy model (one linear take split into passes) without its
//! post-processing: the part recorded before the loop start is pass 0 together with the rest of the
//! first pass, and a short last pass is reported, not dropped; take folders and comping are the
//! app's decision. Audio lost because the writer fell behind is replaced by silence (the take stays
//! aligned) and the take is marked damaged. Recordings of at most 128 frames are discarded
//! (legacy).
//!
//! MIDI: note-on/off events are captured with compensated timeline positions and assembled on
//! the control side into one [`RecordedMidiTake`] per run, as a
//! [`MidiClipDesc`](crate::midi_clip::MidiClipDesc) in beats via the
//! [`TempoMap`](crate::tempo::TempoMap) passed to [`RecorderHandle::poll_finished_takes`]. Notes
//! still held at a run end (stop, punch-out, loop wrap) end there; a note held across a loop wrap
//! is not continued into the next pass (1.x cuts it at the loop end too).
//!
//! # Engine integration
//! 1. Off the audio thread: `let (rt, handle) = recorder(RecorderConfig::new(sample_rate))?;`
//!    The engine owns `rt`; the app owns `handle`.
//! 2. At the start of `Engine::run_device_block`: `rt.begin_block(time.sample_position,
//!    time.discontinuity)` (anchors stream positions, marks open takes damaged on an xrun), then
//!    for every live MIDI input event drained this period
//!    `rt.push_midi(clock.sample_at(host_ns), port, track, body)`: the stream sample position at which
//!    it was played (no playthrough latency).
//! 3. In `Engine::render_chunk`, for **every** segment of the block plan, in order (stopped and
//!    count-in segments included), call `rt.capture(segment, &chunk_input)` where `chunk_input`
//!    is the device input of the processed chunk (the same frame range `segment.offset` indexes;
//!    an empty view records silence). The recorder's device clock is the sum of the captured
//!    segment lengths, so skipping a segment shifts every later take.
//! 4. The app sets [`LatencyModel`] (device input/output latency, master/monitor processing
//!    delay in `output`, MIDI timestamp delay in `midi_input`, calibration in `user_offset`),
//!    arms tracks, starts the transport with `TransportCommand::SetRecord(true)` + `Play`, and
//!    polls [`RecorderHandle::poll_finished_takes`] (for example from its UI timer) to turn
//!    results into clips. An audio take of a stopped transport completes `audio_compensation()`
//!    frames after the stop, a MIDI take `midi_compensation() + midi_guard_frames` frames after
//!    it, so keep the engine running until then.
//!
//! MIDI events are pushed once per period with their stream position, so an event played during
//! the previous period arrives after the audio cursor has passed it. The MIDI cursor therefore
//! trails by [`RecorderConfig::midi_guard_frames`] (at least the largest device period); events
//! that still arrive behind it are placed at the cursor and counted in
//! [`RecorderStats::late_midi_events`].
//!
//! Real-time rules: [`RecorderRt::capture`] never allocates, frees, locks, waits or does I/O; a
//! full queue or an exhausted chunk pool only drops data (counted in [`RecorderStats`], take
//! marked damaged).

pub mod capture;
mod handle;
pub mod latency;
mod midi;
mod note_curve;
mod packet;
mod peaks;
pub mod retro;
mod rt;
pub mod smart_comp;
pub mod takes;
mod types;
mod writer;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use hyperion_rt::spsc;
use hyperion_rt::thread::{MmcssPriority, MmcssTask, PromoteOptions};

pub use handle::RecorderHandle;
pub use latency::{LatencyModel, compensated_position};
pub use midi::MidiTakeOptions;
pub use peaks::{LIVE_PEAK_CAPACITY, LivePeak};
pub use rt::RecorderRt;
pub use types::{
    AudioArm, InputChannels, MidiInputFilter, RecordError, RecordEvent, RecordFailure,
    RecordedMidiTake, RecordedTake, RecorderStats, WriterThreadInfo,
};
pub use writer::{CHECKPOINT_SECONDS, PART_EXTENSION};

use packet::Chunk;
use rt::{AudioParts, MidiParts};
use types::Shared;
use writer::{Writer, WriterConfig};

/// Legacy minimum: recordings of at most 128 frames are discarded.
pub const LEGACY_MIN_TAKE_FRAMES: u64 = 129;

/// Sample format of the recorded audio files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordEncoding {
    /// 32-bit float WAV: what the engine captured, bit for bit; levels above full scale
    /// (an input mixer strip can gain up to +12 dB) survive.
    #[default]
    Float32,
    /// 24-bit integer WAV, the legacy take format; samples beyond full scale clip.
    Pcm24,
}

/// Recorder configuration, fixed for the recorder's lifetime.
#[derive(Debug, Clone, PartialEq)]
pub struct RecorderConfig {
    /// Engine sample rate in Hz (also the file sample rate).
    pub sample_rate: f64,
    /// Audio record slots (tracks armed at the same time).
    pub max_audio_tracks: usize,
    /// MIDI record slots.
    pub max_midi_tracks: usize,
    /// Frames per audio chunk (the unit moved from the audio thread to the writer).
    pub chunk_frames: usize,
    /// Chunks in the preallocated pool. The pool is what absorbs disk stalls: it holds
    /// `pool_chunks * chunk_frames` frames for all recording tracks together.
    pub pool_chunks: usize,
    /// Capacity of the MIDI event queue to the writer.
    pub midi_queue_capacity: usize,
    /// Live MIDI input events held on the audio thread until the cursor reaches them.
    pub midi_pending_capacity: usize,
    /// Frames the MIDI cursor trails the audio cursor; at least the largest device period.
    pub midi_guard_frames: u32,
    /// Capacity of the command queue to the audio thread.
    pub command_capacity: usize,
    /// Spans of timeline history (each span is a contiguous transport state; the history must
    /// cover the compensation latency).
    pub history_spans: usize,
    /// Recordings shorter than this many frames are discarded ([`LEGACY_MIN_TAKE_FRAMES`]).
    pub min_take_frames: u64,
    /// How often the idle writer thread looks for work.
    pub writer_poll: Duration,
    /// Directory for takes of tracks armed without a target (fallback only).
    pub default_directory: PathBuf,
    /// Sample format of the take files.
    pub audio_encoding: RecordEncoding,
}

impl RecorderConfig {
    /// Defaults for `sample_rate`: 64 audio and MIDI slots, 1024-frame chunks and a pool for 8 s
    /// of four tracks (legacy FIFO: 8 s per take), legacy minimum take length.
    pub fn new(sample_rate: f64) -> Self {
        Self {
            sample_rate,
            max_audio_tracks: 64,
            max_midi_tracks: 64,
            chunk_frames: 1024,
            pool_chunks: 0,
            midi_queue_capacity: 8192,
            midi_pending_capacity: 2048,
            midi_guard_frames: 8192,
            command_capacity: 256,
            history_spans: 1024,
            min_take_frames: LEGACY_MIN_TAKE_FRAMES,
            writer_poll: Duration::from_millis(5),
            default_directory: std::env::temp_dir().join("hyperion-recordings"),
            audio_encoding: RecordEncoding::default(),
        }
        .with_buffer(8.0, 4)
    }

    /// Sizes the chunk pool to buffer `seconds` of audio for `tracks` recording tracks.
    #[must_use]
    pub fn with_buffer(mut self, seconds: f64, tracks: usize) -> Self {
        let frames = (seconds.max(0.0) * self.sample_rate.max(1.0)).ceil();
        let chunk = self.chunk_frames.max(1);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "non-negative frame count, clamped below 2^32"
        )]
        let frames = frames.min(f64::from(u32::MAX)) as usize;
        self.pool_chunks = frames.div_ceil(chunk).max(1) * tracks.max(1);
        self
    }
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self::new(48_000.0)
    }
}

/// Builds the recorder: the audio-thread half, the control handle and the writer thread.
/// Allocates the chunk pool and every queue; call off the audio thread.
///
/// # Errors
/// [`RecordError::InvalidConfig`] for a bad sample rate or zero sizes,
/// [`RecordError::Writer`] if the writer thread cannot be spawned.
pub fn recorder(config: RecorderConfig) -> Result<(RecorderRt, RecorderHandle), RecordError> {
    if !(config.sample_rate.is_finite() && config.sample_rate >= 1.0) {
        return Err(RecordError::InvalidConfig(format!(
            "sample rate {}",
            config.sample_rate
        )));
    }
    if config.chunk_frames == 0 || config.pool_chunks == 0 {
        return Err(RecordError::InvalidConfig(
            "chunk_frames and pool_chunks must be non-zero".to_owned(),
        ));
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "validated finite and >= 1; real rates are far below u32::MAX"
    )]
    let file_rate = config.sample_rate.round().min(f64::from(u32::MAX)) as u32;
    let max_audio = config.max_audio_tracks.max(1);
    let max_midi = config.max_midi_tracks.max(1);

    let (free_tx, free_rx) = spsc::channel::<Box<Chunk>>(config.pool_chunks);
    let mut free_tx = free_tx;
    for _ in 0..config.pool_chunks {
        if free_tx.push(Chunk::new(config.chunk_frames)).is_err() {
            break;
        }
    }
    // Every pool chunk plus every possible end marker fits, so chunk pushes never fail.
    let (audio_tx, audio_rx) = spsc::channel(config.pool_chunks + 2 * max_audio + 64);
    let (midi_tx, midi_rx) = spsc::channel(config.midi_queue_capacity.max(16));
    let (cmd_tx, cmd_rx) = spsc::channel(config.command_capacity.max(4));
    let (control_tx, control_rx) = mpsc::channel();
    let (out_tx, out_rx) = mpsc::channel();
    let shared = Arc::new(Shared::default());
    let peaks = Arc::new(peaks::PeakTable::new(max_audio, LIVE_PEAK_CAPACITY));

    let writer = Writer::new(
        WriterConfig {
            sample_rate: file_rate,
            min_take_frames: config.min_take_frames,
            poll: config.writer_poll.max(Duration::from_micros(100)),
            default_directory: config.default_directory.clone(),
            encoding: config.audio_encoding,
        },
        audio_rx,
        midi_rx,
        free_tx,
        control_rx,
        out_tx,
    );
    // The writer runs above normal priority so that a busy machine does not starve it while
    // the capture pool fills (legacy: the take writer thread is started at high priority). It
    // is not an audio thread: it blocks on disk and on its control channel, so it gets the
    // streaming class (Windows: MMCSS "Audio"), not the audio callback's.
    let writer_shared = Arc::clone(&shared);
    let thread = hyperion_rt::thread::spawn_rt(
        "hyperion-record-writer",
        PromoteOptions {
            mmcss_task: MmcssTask::Audio,
            mmcss_priority: MmcssPriority::High,
            ..PromoteOptions::default()
        },
        move |promotion| {
            writer_shared.report_writer(
                promotion.is_ok(),
                hyperion_rt::thread::current_thread_priority(),
            );
            writer.run();
        },
    )
    .map_err(|e| RecordError::Writer(e.to_string()))?;

    let rt = RecorderRt::new(
        config.history_spans,
        cmd_rx,
        AudioParts {
            slots: max_audio,
            tx: audio_tx,
            free: free_rx,
            peaks: Arc::clone(&peaks),
        },
        MidiParts {
            slots: max_midi,
            tx: midi_tx,
            pending: config.midi_pending_capacity.max(16),
            guard: config.midi_guard_frames,
        },
        Arc::clone(&shared),
    );
    let handle = RecorderHandle::new(
        cmd_tx, control_tx, out_rx, shared, thread, max_audio, max_midi, peaks,
    );
    Ok((rt, handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_sizing() {
        let c = RecorderConfig::new(48_000.0);
        assert_eq!(c.pool_chunks, 375 * 4);
        let c = RecorderConfig::new(44_100.0).with_buffer(1.0, 2);
        assert_eq!(c.pool_chunks, 44 * 2);
    }

    #[test]
    fn invalid_config_is_rejected() {
        let mut c = RecorderConfig::new(48_000.0);
        c.sample_rate = f64::NAN;
        assert!(matches!(recorder(c), Err(RecordError::InvalidConfig(_))));
        let mut c = RecorderConfig::new(48_000.0);
        c.pool_chunks = 0;
        assert!(matches!(recorder(c), Err(RecordError::InvalidConfig(_))));
    }
}
