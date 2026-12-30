//! MIDI model: MIDI 1.0 parsing and writing, MIDI 2.0 UMP, MPE, Standard MIDI
//! Files, keyboard state, live-input timestamp mapping and hardware sync (clock/SPP/MMC/MTC).
//!
//! The crate is pure logic: no OS dependencies, no device access. Hot-path types never allocate
//! after construction (real-time rules).
//!
//! * [`parser`] — streaming MIDI 1.0 byte parser (running status, split/interleaved SysEx).
//! * [`convert`] — `hyperion_core::EventBody` <-> MIDI 1.0 bytes.
//! * [`ump`] — Universal MIDI Packets and the MIDI 1.0 <-> 2.0 translation.
//! * [`mpe`] — MPE zone configuration and member-channel -> per-note expression tracking.
//! * [`keyboard`] — which keys of the on-screen/computer keyboard are held.
//! * [`smf`] — Standard MIDI File reader and writer.
//! * [`interchange`] — legacy-compatible SMF import view and project export builder.
//! * [`midifx`] — live MIDI FX chain (Arpeggiator, Chord, Scale, Velocity, Transpose, Humanize,
//!   hosted HyperArp) with lock-free edits and legacy `MidiFx` state.
//! * [`mapper`] — host timestamp -> sample offset mapping for live MIDI and recording.
//! * [`clock`] — MIDI clock generator/follower, scheduler and SPP.
//! * [`mmc`], [`mtc`], [`timecode`] — MIDI Machine Control, MIDI Time Code and SMPTE arithmetic.
//! * [`sync_settings`] — `midi_sync.xml` compatible settings.
//! * [`learn`] — MIDI Learn mappings, legacy JSON and the lock-free input router.
//! * [`surface`] — Mackie Control / HUI control surface protocol and state, foreign-surface
//!   detection and the owned-input registry.

pub mod clock;
pub mod convert;
pub mod export_writers;
pub mod interchange;
pub mod keyboard;
pub mod learn;
pub mod mapper;
pub mod midifx;
pub mod mmc;
pub mod mpe;
pub mod mtc;
pub mod parser;
pub mod project_bundle;
pub mod record_take;
pub mod retune;
pub mod scale;
pub mod smf;
pub mod surface;
pub mod sync_hub;
pub mod sync_settings;
pub mod timecode;
pub mod ump;

/// MIDI channel-mode controller numbers.
pub mod cc {
    /// Bank select MSB.
    pub const BANK_SELECT_MSB: u8 = 0;
    /// Modulation wheel.
    pub const MOD_WHEEL: u8 = 1;
    /// Data entry MSB.
    pub const DATA_ENTRY_MSB: u8 = 6;
    /// Channel volume.
    pub const VOLUME: u8 = 7;
    /// Expression.
    pub const EXPRESSION: u8 = 11;
    /// Bank select LSB.
    pub const BANK_SELECT_LSB: u8 = 32;
    /// Data entry LSB.
    pub const DATA_ENTRY_LSB: u8 = 38;
    /// Sustain pedal.
    pub const SUSTAIN: u8 = 64;
    /// Sound controller 5, "brightness"/timbre in MPE (CC74).
    pub const BRIGHTNESS: u8 = 74;
    /// NRPN LSB.
    pub const NRPN_LSB: u8 = 98;
    /// NRPN MSB.
    pub const NRPN_MSB: u8 = 99;
    /// RPN LSB.
    pub const RPN_LSB: u8 = 100;
    /// RPN MSB.
    pub const RPN_MSB: u8 = 101;
    /// All sound off.
    pub const ALL_SOUND_OFF: u8 = 120;
    /// Reset all controllers.
    pub const RESET_ALL_CONTROLLERS: u8 = 121;
    /// All notes off.
    pub const ALL_NOTES_OFF: u8 = 123;
}
