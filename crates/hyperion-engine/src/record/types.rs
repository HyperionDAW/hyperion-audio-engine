//! Public value types of the recorder: arming, results, errors, statistics.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::path::PathBuf;

use hyperion_core::{Event, EventBody};

use crate::midi_clip::MidiClipDesc;
use crate::session::TrackId;

/// Device input channels recorded by an armed audio track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputChannels {
    /// One device input channel, written as a mono file.
    Mono(u16),
    /// Two device input channels (left, right), written as a stereo file.
    Stereo(u16, u16),
}

impl InputChannels {
    /// Number of file channels.
    pub fn channels(self) -> u16 {
        match self {
            Self::Mono(_) => 1,
            Self::Stereo(..) => 2,
        }
    }

    /// Device input channel feeding file channel `index` (0 or 1).
    pub(crate) fn source(self, index: usize) -> usize {
        match (self, index) {
            (Self::Mono(c), _) | (Self::Stereo(c, _), 0) => usize::from(c),
            (Self::Stereo(_, c), _) => usize::from(c),
        }
    }
}

/// Where and how an armed audio track records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioArm {
    /// Input channel selection.
    pub input: InputChannels,
    /// Directory of the take files (created if missing).
    pub directory: PathBuf,
    /// File name stem; takes are written as `<name>_<n>.recording.part` and committed as
    /// `<name>_<n>.wav` with the first free `n` (001, 002, ...). Path separators and characters
    /// that are invalid in file names are replaced by `_`; empty means `Take`.
    pub name: String,
}

/// Which live MIDI input events an armed MIDI track records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MidiInputFilter {
    /// Only events of this event port (`None` = all ports).
    pub port: Option<u16>,
    /// Only events of this MIDI channel 0..=15 (`None` = all channels).
    pub channel: Option<u8>,
}

impl MidiInputFilter {
    /// Records everything.
    pub const ALL: Self = Self {
        port: None,
        channel: None,
    };

    /// The note (channel, key, velocity; velocity 0 = note-off) of `event` if it passes the
    /// filter. Only note-on, note-off and note-choke are recorded.
    pub(crate) fn note(&self, event: &Event) -> Option<(u8, u8, u8)> {
        if self.port.is_some_and(|p| p != event.port) {
            return None;
        }
        let (channel, key, velocity) = match event.body {
            EventBody::NoteOn {
                channel,
                key,
                velocity,
                ..
            } => (channel, key, velocity_to_7bit(velocity)),
            EventBody::NoteOff { channel, key, .. } | EventBody::NoteChoke { channel, key, .. } => {
                (channel, key, 0)
            }
            _ => return None,
        };
        let channel = channel & 0x0F;
        if self.channel.is_some_and(|c| c & 0x0F != channel) {
            return None;
        }
        Some((channel, key & 0x7F, velocity))
    }

    /// Whether a note expression message from `port` on `channel` passes the filter.
    pub(crate) fn expression(&self, port: u16, channel: u8) -> bool {
        self.port.is_none_or(|p| p == port)
            && self.channel.is_none_or(|c| c & 0x0F == channel & 0x0F)
    }
}

/// Normalized note-on velocity -> 1..=127 (0 only for a zero or invalid velocity).
fn velocity_to_7bit(velocity: f32) -> u8 {
    if velocity.is_nan() || velocity <= 0.0 {
        return 0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 1..=127 before the cast"
    )]
    let v = (velocity.min(1.0) * 127.0).round().clamp(1.0, 127.0) as u8;
    v
}

/// One recorded audio take: a contiguous run of the timeline inside a committed WAV file.
///
/// A recording (one roll of the transport on one armed track) produces one file. Each contiguous
/// stretch of it becomes one take: with loop recording every loop pass, with punch + loop every
/// punch window. All takes of a recording share `path`.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedTake {
    /// Recorded track.
    pub track: TrackId,
    /// The committed WAV file (32-bit float or 24-bit PCM, as the recorder is set).
    pub path: PathBuf,
    /// First frame of this take inside the file.
    pub file_offset: u64,
    /// Timeline sample at which `file_offset` plays (latency compensated).
    pub timeline_start: i64,
    /// Length in frames.
    pub frames: u64,
    /// Loop pass: 0 for the pass recording started in, +1 per loop wrap.
    pub pass: u32,
    /// File channels (1 or 2).
    pub channels: u16,
    /// File sample rate.
    pub sample_rate: u32,
    /// The recording lost audio (buffer overflow, device xrun, or a latency/history problem);
    /// lost stretches inside a take are filled with silence so the take stays aligned.
    pub damaged: bool,
    /// Frames the recording lost on the audio thread (whole file).
    pub dropped_frames: u64,
}

/// One recorded MIDI take (a contiguous run of the timeline), as a clip.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedMidiTake {
    /// Recorded track.
    pub track: TrackId,
    /// Loop pass: 0 for the pass recording started in, +1 per loop wrap.
    pub pass: u32,
    /// Timeline sample of the take start (latency compensated).
    pub timeline_start: i64,
    /// Length in timeline samples.
    pub frames: u64,
    /// The take as a clip: `start_beats`/`length_beats` cover the run, notes are relative to it.
    /// `id` is 0; the caller assigns a project clip id.
    pub clip: MidiClipDesc,
    /// Events were lost (queue overflow, device xrun).
    pub damaged: bool,
    /// Events the recording lost (whole recording).
    pub dropped_events: u64,
}

/// A take that failed: it could not be created, written or committed. No final file exists for
/// it. A take that fails while it records is announced at that moment, once; the other tracks
/// go on recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordFailure {
    /// Recorded track.
    pub track: TrackId,
    /// The `.recording.part` file left for recovery, if one was written.
    pub part_path: Option<PathBuf>,
    /// What went wrong.
    pub error: String,
}

/// Something the recorder finished.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum RecordEvent {
    /// A committed audio take.
    Audio(RecordedTake),
    /// A MIDI take.
    Midi(RecordedMidiTake),
    /// A recording that failed. Comes as soon as it does, so possibly while the transport still
    /// records; nothing more follows for that take.
    Failed(RecordFailure),
}

/// Control-side errors.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordError {
    /// The command queue to the audio thread is full; retry after the next block.
    QueueFull,
    /// Every record slot of this kind is armed.
    TooManyTracks,
    /// Invalid configuration.
    InvalidConfig(String),
    /// The writer thread could not be started or has stopped.
    Writer(String),
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull => f.write_str("recorder command queue is full"),
            Self::TooManyTracks => f.write_str("all record slots are armed"),
            Self::InvalidConfig(m) => write!(f, "invalid recorder configuration: {m}"),
            Self::Writer(m) => write!(f, "recorder writer thread: {m}"),
        }
    }
}

impl std::error::Error for RecordError {}

/// Recorder counters (cumulative since construction).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecorderStats {
    /// Audio frames lost on the audio thread (chunk pool exhausted: the writer fell behind).
    pub dropped_frames: u64,
    /// MIDI events lost on the audio thread (queue full).
    pub dropped_midi_events: u64,
    /// MIDI events pushed after the recorder had passed their position (placed at the cursor;
    /// raise `RecorderConfig::midi_guard_frames` if this grows).
    pub late_midi_events: u64,
    /// Arm commands the audio thread could not honour (no free slot).
    pub rejected_arms: u64,
    /// Takes currently open on the audio thread (audio + MIDI).
    pub open_takes: u64,
}

/// Counters shared between the audio thread and the handle.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    pub dropped_frames: AtomicU64,
    pub dropped_midi_events: AtomicU64,
    pub late_midi_events: AtomicU64,
    pub rejected_arms: AtomicU64,
    pub open_takes: AtomicU64,
    /// Takes opened since construction (audio + MIDI).
    pub begun_takes: AtomicU64,
    /// An armed side has not read to the end of what was last recorded.
    pub catching_up: AtomicBool,
    /// Writer thread start report: bit 0 started, bit 1 promoted, bit 2 priority known.
    pub writer_state: AtomicU8,
    /// OS scheduling priority of the writer thread (valid with bit 2 of `writer_state`).
    pub writer_priority: AtomicI32,
}

/// How the take writer thread runs, as it reported when it started
/// ([`RecorderHandle::writer_thread`](super::RecorderHandle::writer_thread)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterThreadInfo {
    /// The thread was raised above normal priority (`false`: the platform refused, the writer
    /// runs at the priority it was created with).
    pub promoted: bool,
    /// OS scheduling priority read inside the thread after the raise
    /// ([`hyperion_rt::thread::current_thread_priority`]); `None` when it cannot be read.
    pub os_priority: Option<i32>,
}

impl Shared {
    /// Called by the writer thread when it starts.
    pub fn report_writer(&self, promoted: bool, os_priority: Option<i32>) {
        self.writer_priority
            .store(os_priority.unwrap_or(0), Ordering::Relaxed);
        let state = 1 | (u8::from(promoted) << 1) | (u8::from(os_priority.is_some()) << 2);
        self.writer_state.store(state, Ordering::Release);
    }

    /// The writer thread's start report; `None` until the thread has started.
    pub fn writer_thread(&self) -> Option<WriterThreadInfo> {
        let state = self.writer_state.load(Ordering::Acquire);
        (state & 1 != 0).then(|| WriterThreadInfo {
            promoted: state & 2 != 0,
            os_priority: (state & 4 != 0).then(|| self.writer_priority.load(Ordering::Relaxed)),
        })
    }

    pub fn add(counter: &AtomicU64, n: u64) {
        if n > 0 {
            counter.fetch_add(n, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> RecorderStats {
        RecorderStats {
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
            dropped_midi_events: self.dropped_midi_events.load(Ordering::Relaxed),
            late_midi_events: self.late_midi_events.load(Ordering::Relaxed),
            rejected_arms: self.rejected_arms.load(Ordering::Relaxed),
            open_takes: self.open_takes.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note_on(channel: u8, key: u8, velocity: f32) -> Event {
        Event::new(
            0,
            EventBody::NoteOn {
                channel,
                key,
                velocity,
                note_id: -1,
                tuning: 0.0,
            },
        )
    }

    #[test]
    fn filter_and_velocity() {
        let all = MidiInputFilter::ALL;
        assert_eq!(all.note(&note_on(2, 60, 1.0)), Some((2, 60, 127)));
        assert_eq!(all.note(&note_on(2, 60, 0.001)), Some((2, 60, 1)));
        assert_eq!(all.note(&note_on(2, 60, 0.0)), Some((2, 60, 0)));
        assert_eq!(all.note(&note_on(2, 60, 100.0 / 127.0)), Some((2, 60, 100)));
        let ch3 = MidiInputFilter {
            port: None,
            channel: Some(3),
        };
        assert_eq!(ch3.note(&note_on(2, 60, 1.0)), None);
        let port1 = MidiInputFilter {
            port: Some(1),
            channel: None,
        };
        assert_eq!(port1.note(&note_on(2, 60, 1.0)), None);
        let cc = Event::new(
            0,
            EventBody::ControlChange {
                channel: 0,
                controller: 1,
                value: 0,
            },
        );
        assert_eq!(all.note(&cc), None);
    }

    #[test]
    fn input_channel_sources() {
        assert_eq!(InputChannels::Mono(3).source(0), 3);
        assert_eq!(InputChannels::Stereo(4, 7).source(0), 4);
        assert_eq!(InputChannels::Stereo(4, 7).source(1), 7);
        assert_eq!(InputChannels::Stereo(4, 7).channels(), 2);
    }
}
