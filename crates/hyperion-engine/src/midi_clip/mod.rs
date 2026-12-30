//! MIDI clip playback: sample-accurate note scheduling, chase and note-off culling.
//!
//! Matches HyperION 1.x behaviour: notes bounded by their clip, the same timing and velocity
//! scale. Split into an off-thread compile step and an allocation-free real-time player:
//!
//! * [`compile`] / [`compile_with`] turn editable clip data ([`MidiClipDesc`], [`MidiNoteDesc`])
//!   into an immutable [`CompiledMidiClips`] set. Every note becomes an absolute timeline sample
//!   span computed with [`TempoMap::beats_to_samples`](crate::tempo::TempoMap::beats_to_samples),
//!   clipped to its clip **in the sample domain**, with its final velocity. Onsets are sorted by
//!   start sample, releases by end sample, and a max-end index answers "which notes sound at
//!   sample `t`" for chase in `O((k + 1) log n)`.
//! * [`MidiClipPlayer`] walks the compiled set segment by segment. A continuous segment costs
//!   `O(log n + events)`; nothing scans all notes per block.
//!
//! # Legacy rules kept
//! * **Clip-bounded timing.** `start = max(s(clip.start + note.start), s(clip.start))`,
//!   `end = min(s(clip.start + note.start + max(0, note.length)), s(clip.start + max(0,
//!   clip.length)))` with `s` = `beats_to_samples`; a note plays only if `end > start`. Culling in
//!   the sample domain means a release whose beat lies just before a block but rounds onto its
//!   first sample is still emitted there (legacy fix for lost note-offs).
//! * **Half-open blocks.** An onset or release at sample `t` belongs to the segment
//!   `[segment_start, segment_start + frames)` that contains `t`.
//! * **Two-phase ordering.** At equal samples every release precedes every onset, so a note can
//!   hand its key to the next note on the same sample, independent of clip/note order. Within a
//!   phase, events at one sample keep clip order, then note order (legacy vector order).
//! * **Chase.** After a discontinuity (start, locate, loop wrap, snapshot change) notes whose
//!   span contains `segment_start` (`start < segment_start < end`) start at the segment's first
//!   frame with their normal velocity.
//! * **Snapshot change.** An edit while playback continues carries the sounding notes over: one
//!   the new set still has under the playhead goes on, the others are released. When the change
//!   comes with a discontinuity, or a set has note expression or MPE, all notes are released and
//!   CC 120 (all sound off) then CC 123 (all notes off) are sent on all 16 channels at the
//!   segment's first frame, before any onset.
//! * **MPE zone.** When the set holds expressive notes on member channels (2..=16 except 10) the
//!   MPE configuration message (RPN 6 = 15 member channels on channel 1, then RPN null) is sent
//!   first on every discontinuity.
//! * **Velocity.** Clip gain (0..=4) and clip fades scale the onset velocity; the result is rounded
//!   (ties to even, like the legacy
//!   scheduler) and clamped to 0..=127. A note whose velocity becomes 0 is not played.
//! * **Articulations.** A note's expression-map articulation sends its key switches, controllers
//!   and program changes ahead of the onset (and again when the note is chased) and changes the
//!   note's channel, key, length and velocity (see [`ArticulationDesc`]).
//!
//! # Deliberate differences from the legacy scheduler
//! * **Active-note ledger.** The player counts sounding notes per (channel, key) and sends a
//!   release only for a sounding key. Discontinuities, [`MidiClipPlayer::stop`] and snapshot
//!   changes release everything sounding *explicitly* (note-offs) before the legacy CC 120/123,
//!   so instruments that ignore channel-mode messages (CLAP/VST3 note events) never hang. The
//!   legacy sent stray note-offs for notes it never started (velocity faded to 0); those are gone.
//! * **Continuity is exact.** A segment that does not start exactly where the previous one ended
//!   is a discontinuity (legacy tolerated +-1 sample, which could drop or double an event).
//! * **Probability.** The legacy stores `probability` but never applies it during playback. Here
//!   it is honoured by default with a deterministic roll (see [`CompileOptions`]); set
//!   [`CompileOptions::honour_probability`] to `false` for legacy parity.
//! * **Note ids.** Events carry `note_id = -1` (MIDI 1.0 semantics, as the legacy event lists):
//!   a release matches every voice of its (channel, key). Per-note ids are left to the expression
//!   layer.
//! * **Legato voices.** A note that continues a voice sends no note-on
//!   of its own unless chased and bends the voice by its offset; the note it took over sends no
//!   note-off. A portamento note sends CC 5 and CC 65 around itself (see [`MidiNoteDesc`]).
//!   Which notes link is decided on the project side.
//! * **Out of scope here:** a clip's loop is not part of the scheduler nor of [`MidiClipDesc`]:
//!   the repeats of a looped clip arrive as notes of their own (written by the project side).
//!
//! # Real-time contract
//! [`MidiClipPlayer`] owns all its storage (a fixed 16 x 128 ledger) and never allocates, locks
//! or panics. Building a [`CompiledMidiClips`] allocates and must happen off the audio thread;
//! hand it to the audio thread by pointer and retire the old one there.

mod articulation;
mod compile;
mod expression;
mod player;

pub use articulation::{ArticulationAction, ArticulationDesc};
pub use compile::{
    CompileOptions, CompileStats, CompiledMidiClips, FadeEdge, FadeGainFn, MidiClipDesc,
    MidiNoteDesc, ScheduledNote, chance_keeps, compile, compile_with,
};
pub use expression::{
    DEFAULT_PITCH_RANGE_SEMITONES, EXPRESSION_STEP_SAMPLES, NoteExpressionDesc,
    NoteExpressionPoint, NoteGlide, NoteVibrato,
};
pub use player::{MidiClipPlayer, OverflowStats};

/// Number of MIDI channels the ledger tracks.
pub const MIDI_CHANNELS: usize = 16;
/// Number of keys per channel the ledger tracks.
pub const MIDI_KEYS: usize = 128;

#[cfg(test)]
mod tests;
