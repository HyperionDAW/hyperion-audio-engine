//! Mackie Control Universal / HUI control surfaces: protocol, surface state and the input
//! policies around them.
//!
//! Matches HyperION 1.x behaviour, including its MIDI input heuristics (which inputs belong to
//! a surface, surface traffic on ordinary inputs, the external note log).
//!
//! * [`mcu`], [`hui`] — decoding surface input into [`SurfaceEvent`]s and encoding feedback.
//! * [`driver`] — [`SurfaceDriver`](driver::SurfaceDriver): the surface state (banking, fader
//!   touch, undo gestures, change-only feedback at the caller's 30 Hz tick, meters at 10 Hz, HUI
//!   ping) driving a [`SurfaceHost`](driver::SurfaceHost) the app implements; and the
//!   MIDI-thread input queue.
//! * [`settings`] — `control_surface.json`.
//! * [`owned`] — the input port owned by the surface driver; its traffic never plays notes
//!   (routing step 1).
//! * [`detect`] — foreign Mackie/HUI surface detection on ordinary inputs (routing step 5) and
//!   the external note log gate (step 6).
//! * [`scale`] — the mixer fader/meter law the surface uses.
//!
//! Port opening, the settings panel and the DAW actions belong to the app: the driver only
//! produces bytes and calls the host.

pub mod detect;
pub mod driver;
pub mod hui;
pub mod mcu;
pub mod owned;
pub mod scale;
pub mod settings;

/// Number of channel strips (bankable). Strip index [`MASTER_STRIP`] is the master fader.
pub const STRIPS: usize = 8;

/// Strip index of the master fader (MCU pitch-bend channel 9; HUI has none).
pub const MASTER_STRIP: usize = STRIPS;

/// Surface protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Protocol {
    /// Mackie Control Universal.
    #[default]
    MackieControl,
    /// Mackie HUI.
    Hui,
}

/// A strip button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StripButton {
    /// Record arm.
    Arm,
    /// Solo.
    Solo,
    /// Mute.
    Mute,
    /// Select.
    Select,
    /// V-Pot press: pan to centre (MCU only).
    PanCentre,
}

/// A transport command from the surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportCommand {
    /// Play.
    Play,
    /// Stop.
    Stop,
    /// Record.
    Record,
    /// Toggle the loop (cycle).
    ToggleLoop,
}

/// One decoded surface input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SurfaceEvent {
    /// A fader moved to `position` (0..=1; 14 bit / 16383). `strip` 0..=8 (8 = master, MCU).
    Fader {
        /// Strip 0..=8.
        strip: usize,
        /// Fader position 0..=1.
        position: f32,
    },
    /// Fader touch sensor.
    Touch {
        /// Strip 0..=8.
        strip: usize,
        /// `true` when touched.
        down: bool,
    },
    /// V-Pot turned by `ticks` (positive = clockwise).
    VPot {
        /// Strip 0..=7.
        strip: usize,
        /// Signed ticks.
        ticks: i32,
    },
    /// Jog wheel turned by `ticks` (one beat per tick).
    Jog {
        /// Signed ticks.
        ticks: i32,
    },
    /// A strip button was pressed.
    Button {
        /// Strip 0..=7.
        strip: usize,
        /// Which button.
        button: StripButton,
    },
    /// Bank / channel left-right: move the strip window by `delta` tracks (±1 or ±8).
    Bank {
        /// Signed track offset.
        delta: i32,
    },
    /// Rewind / fast-forward by `bars` bars (±1).
    NudgeBars {
        /// Signed bar count.
        bars: i32,
    },
    /// A transport button was pressed.
    Transport(TransportCommand),
    /// HUI: the surface answered a ping (`90 00 7F`).
    PingReply,
}

/// Index of the strip a bank of `STRIPS` covers.
pub(crate) fn strip_index(v: u8, base: u8) -> usize {
    usize::from(v.saturating_sub(base))
}
