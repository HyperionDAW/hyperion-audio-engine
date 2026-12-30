//! Per-block transport snapshot handed to every processor.

use crate::time::{SampleTime, TimeSignature};

/// Transport state at the first frame of a block. Tempo changes inside a block are reported at
/// the next block (the engine splits blocks at tempo-map events when sample accuracy matters).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportInfo {
    /// Engine sample rate.
    pub sample_rate: f64,
    /// Transport is rolling.
    pub playing: bool,
    /// Recording is armed and active.
    pub recording: bool,
    /// Loop is enabled.
    pub looping: bool,
    /// Timeline position of the block's first frame.
    pub position: SampleTime,
    /// Same position in quarter-note beats.
    pub position_beats: f64,
    /// Beat position where the current bar starts.
    pub bar_start_beats: f64,
    /// Zero-based index of the current bar.
    pub bar_index: i32,
    /// Tempo in quarter notes per minute.
    pub tempo_bpm: f64,
    /// Current time signature.
    pub time_signature: TimeSignature,
    /// Loop start in beats.
    pub loop_start_beats: f64,
    /// Loop end in beats.
    pub loop_end_beats: f64,
    /// Frames processed since the engine started; never jumps (free-running modulation).
    pub continuous_frames: u64,
    /// Monotonic host clock (ns) of the block start as reported by the audio backend.
    pub host_time_ns: u64,
    /// Absolute processing deadline of the current device callback on the same clock as
    /// `host_time_ns` (`hyperion_rt::clock::HostTime` nanoseconds); `0` means no deadline
    /// (offline render, tests). The engine fills it once per callback, so every sub-block and
    /// every node of that callback sees the same value. Sandboxed plug-in nodes bound their
    /// cross-process wait by it.
    pub deadline_ns: u64,
}

impl Default for TransportInfo {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            playing: false,
            recording: false,
            looping: false,
            position: SampleTime::ZERO,
            position_beats: 0.0,
            bar_start_beats: 0.0,
            bar_index: 0,
            tempo_bpm: 120.0,
            time_signature: TimeSignature::COMMON,
            loop_start_beats: 0.0,
            loop_end_beats: 0.0,
            continuous_frames: 0,
            host_time_ns: 0,
            deadline_ns: 0,
        }
    }
}
