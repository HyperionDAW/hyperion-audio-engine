//! Pattern / step-sequencer engine.
//!
//! * [`PatternSetSnapshot`] — immutable, built off the audio thread from a plain
//!   [`PatternSetDesc`]: rolls, swing/nudge, probability, step pitches, slide sources, legato
//!   links, glide windows, vibrato tables and the mixer order are all resolved at build time.
//! * [`PatternPlayer`] — the real-time renderer: Song-mode clips
//!   ([`PatternPlayer::render_clips`]) and the Pattern-mode loop
//!   ([`PatternPlayer::render_pattern`]). Sample and synth lanes render into each pattern's
//!   pattern mixer (up to 64 channels), whose master is added into the caller's buffer; plug-in lanes emit MIDI
//!   [`Event`](hyperion_core::Event)s (port = generator id) with a ledger that guarantees a
//!   note-off for every note-on.
//! * [`timing`] — pure timing helpers (legacy regression values) and the Pattern-mode cursor.
//! * [`expr`] — expression curves, transition shapes and vibrato.
//!
//! **Block-partition invariance.** Every event is placed at an absolute sample computed from the
//! snapshot and the instance clock, voices only count samples, and lanes and voice slots are
//! summed in a fixed order. Rendering a stretch in one call or in any split of calls gives
//! bit-identical audio and MIDI (tested with partitions 1, 7, 32, 64, 512, an odd cycle and one
//! block).
//!
//! Deliberate differences from the legacy engine:
//!
//! * Events apply at their exact sample instead of block-relative start/release delays; a note's
//!   release starts at the occurrence end, the mono choke always fades over 8 ms before the
//!   onset, a slide glide starts at the slide onset, a portamento voice keeps playing until
//!   the new onset and the expression pitch refresh no longer runs at every block start.
//! * A discontinuity fades every voice out over 8 ms (legacy: hard cut of the current pattern
//!   only) and chases every instance once; `stop` hard-cuts all voices.
//! * Probability is honoured by default with a seeded per-note decision
//!   ([`BuildOptions::honour_probability`] = `false` restores the legacy behaviour).
//! * The per-voice filter cutoff is defined at 48 kHz and converted for other rates; 48 kHz is
//!   identical to the legacy filter.
//! * Several smaller 1.x defects are fixed; the tests name them.

pub mod expr;
mod host;
mod midi;
mod mixer;
mod model;
pub mod mpe;
mod player;
pub mod timing;
mod voice;

#[cfg(test)]
mod tests;

pub use host::LaneHost;
pub use midi::{SLIDE_BEND_INTERVAL, SLIDE_BEND_RANGE};
pub use mixer::{ChannelInserts, KeySources, KeyTap, NoInserts};
pub use model::{
    BuildOptions, BuildStats, ConnectionDesc, EqParams, ExpressionDesc, FilterType, Groove,
    LaneDesc, LaneSnapshot, LaneSourceDesc, LaneView, LfoShape, LfoTarget, MAX_NUDGE_BEATS,
    MAX_REPEAT, MAX_STEPS, MIXER_CHANNELS, MixerChannelDesc, MixerSnapshot, NoteDesc, NoteEvent,
    NoteSource, PATTERN_COUNT, PatternDesc, PatternSetDesc, PatternSetSnapshot, PatternSnapshot,
    STEPS_PER_BEAT, SampleData, SamplerParams, SliceOverride, VibratoDesc,
};
pub use player::{PatternClipRef, PatternPlayer, PlayerConfig, PlayerStats, pattern_mode_owner};
pub use timing::{MIN_LOOP_BEATS, PatternLoop, advance_pattern_cursor};
pub use voice::{MAX_SAMPLE_GAIN, VOICES_PER_LANE};
