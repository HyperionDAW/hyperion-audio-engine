//! Live MIDI FX chain: runs on every instrument track, before the instrument, on the merged
//! clip + pattern + live MIDI stream (matches HyperION 1.x behaviour).
//!
//! Units: Arpeggiator, Chord, Scale, Velocity, Transpose, Humanize and HyperArp (the stock MIDI
//! effect, hosted through [`HostedUnit`]); up to [`MAX_UNITS`] in series.
//!
//! * Pitch-changing units remember what each held input note became, so a note-off always
//!   releases exactly the notes its note-on started, even when a knob moved while the key was
//!   down.
//! * Time-shifting units (arpeggiator steps, chord strum, humanize) keep their own pending
//!   queue, so later units still see the delayed notes.
//! * Structural edits (type, order, on/off, arpeggiator latch), transport stops and
//!   all-notes-off / all-sound-off release every note the chain has sounding: nothing hangs.
//! * Non-note events pass through at their own frame; note events are rebuilt at their original
//!   frame offsets (sample-accurate).
//!
//! # Threads
//! [`MidiFxChain::new`] returns the two halves:
//! * [`MidiFxChain`] — control thread: editing, state ([`MidiFxChain::to_xml`] /
//!   [`MidiFxChain::from_xml`]), hosted plug-in lifetime, UI telemetry.
//! * [`MidiFxProcessor`] — audio thread: [`MidiFxProcessor::process`] rewrites a block's
//!   [`EventBuffer`](hyperion_core::event::EventBuffer) in place without allocating, locking or
//!   panicking.
//!
//! Every edit publishes a complete settings snapshot (types, order, on/off, parameters, hosted
//! unit ids and a structural revision) through a wait-free triple buffer; the processor reads
//! the newest one at the start of each block, so a block never sees half an edit. Hosted units
//! move to the audio thread through a wait-free queue and come back through a second queue to
//! be dropped on the control thread.
//!
//! # Randomness
//! Velocity random, Humanize and the Random arpeggiator mode use the legacy per-unit xorshift32
//! generator seeded with [`RANDOM_SEED`] when the chain is created (never reseeded by resets or
//! edits). The sequences are bit-equal with the legacy chain.

mod arp;
mod chain;
mod hosted;
mod processor;
mod spec;
mod state;
mod units;

pub use chain::MidiFxChain;
pub use hosted::{
    HOST_BLOCK, HostedControl, HostedInstance, HostedUnit, HostedUnitFactory, hosted_unit_factory,
    set_hosted_unit_factory,
};
pub use processor::{MidiFxProcessor, OUTPUT_CAPACITY};
pub use spec::{
    ARP_MODE_NAMES, CHORD_NAMES, NOTE_NAMES, NUM_PARAMS, ParamSpec, RATE_NAMES, SCALE_NAMES,
    UnitType, chord_intervals, param_specs, rate_beats, scale_mask,
};
pub use state::{STATE_TAG, UnitRecord};
pub use units::{MAX_EVENTS, MAX_PENDING, RANDOM_SEED};

use hyperion_core::transport::TransportInfo;

/// Maximum units in series.
pub const MAX_UNITS: usize = 6;

/// The transport position the chain needs for one block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    /// Transport is rolling.
    pub playing: bool,
    /// Tempo in quarter notes per minute (limited to 20..=999 when used).
    pub bpm: f64,
    /// Beat position of the block's first frame, when known. The arpeggiator locks to the
    /// grid only while playing with a position.
    pub ppq: Option<f64>,
}

impl Default for Position {
    fn default() -> Self {
        Self {
            playing: false,
            bpm: 120.0,
            ppq: None,
        }
    }
}

impl From<&TransportInfo> for Position {
    fn from(t: &TransportInfo) -> Self {
        Self {
            playing: t.playing,
            bpm: t.tempo_bpm,
            ppq: Some(t.position_beats),
        }
    }
}

impl Position {
    /// Tempo limited to 20..=999 (120 when not finite), as the legacy chain read it.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let bpm = if self.bpm.is_finite() {
            self.bpm.clamp(20.0, 999.0)
        } else {
            120.0
        };
        let ppq = self.ppq.filter(|p| p.is_finite());
        Self { bpm, ppq, ..self }
    }
}
