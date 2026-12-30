//! JACK backend — skeleton, not implemented yet. Older versions had no JACK, so no saved
//! settings name it; the type name is "JACK".
//!
//! Design:
//! * One client per stream; the "device" is the JACK server (single device for both
//!   directions), channels are the client's ports, auto-connected to the physical system ports by
//!   index. The server owns rate and period: both are reported, never requested.
//! * The process callback runs on JACK's real-time thread: planar `f32` port buffers go straight
//!   to [`crate::AudioCallback::process`]; `hyperion-rt` only installs the RT guards.
//! * Health: xrun callback → [`crate::StreamEvent::Xrun`], buffer-size and sample-rate callbacks
//!   → the matching events, shutdown callback → `DeviceLost`.
//! * Crate: `jack` (MIT — verify before adding); talks to the server through the system
//!   `libjack` (PipeWire's JACK shim works too).

crate::skeleton::skeleton_backend!(
    /// JACK backend (skeleton: lists no devices, opens nothing).
    JackBackend,
    crate::BackendKind::Jack
);
