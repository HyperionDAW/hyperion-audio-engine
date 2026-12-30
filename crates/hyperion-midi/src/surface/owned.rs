//! The MIDI input owned by the control surface driver.
//!
//! While the driver has a port open, everything that port delivers belongs to the surface: the
//! input router drops it before the sync filter, so faders and buttons never play notes (routing
//! step 1). Port identity strings (`hyperion_midi_io::MidiPortId`, `MidiDeviceInfo.identifier` in
//! the legacy app) are hashed once on the control thread into a [`PortKey`]; the MIDI thread
//! compares keys with one atomic load (the legacy registry used a spin lock).

use std::sync::atomic::{AtomicU64, Ordering};

/// A port identity reduced to 64 bits (FNV-1a of the id string). [`PortKey::NONE`] stands for
/// the empty id, which is never owned and never a foreign surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PortKey(u64);

impl PortKey {
    /// No port (the empty id).
    pub const NONE: Self = Self(0);

    /// The key of a port id string; the empty string gives [`PortKey::NONE`].
    #[must_use]
    pub fn of(port_id: &str) -> Self {
        if port_id.is_empty() {
            return Self::NONE;
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in port_id.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        // Keep 0 for "none".
        Self(if h == 0 { 1 } else { h })
    }

    /// `true` for [`PortKey::NONE`].
    #[must_use]
    pub fn is_none(self) -> bool {
        self.0 == 0
    }

    /// The raw key.
    #[must_use]
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// The registry of the input the surface driver reads. Written on the control thread when the
/// driver opens or closes its input, read on MIDI threads.
#[derive(Debug, Default)]
pub struct OwnedInput {
    key: AtomicU64,
}

impl OwnedInput {
    /// Nothing owned.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            key: AtomicU64::new(0),
        }
    }

    /// Marks `port_id` as owned by the surface driver; the empty string clears it (control
    /// thread).
    pub fn set(&self, port_id: &str) {
        self.set_key(PortKey::of(port_id));
    }

    /// Like [`set`](Self::set) with a precomputed key.
    pub fn set_key(&self, key: PortKey) {
        self.key.store(key.0, Ordering::Release);
    }

    /// Clears the owned port.
    pub fn clear(&self) {
        self.set_key(PortKey::NONE);
    }

    /// The owned port, [`PortKey::NONE`] when none.
    #[must_use]
    pub fn key(&self) -> PortKey {
        PortKey(self.key.load(Ordering::Acquire))
    }

    /// `true` when `port` is the owned input (RT-safe: one atomic load). An empty port is never
    /// owned.
    #[must_use]
    pub fn is_owned(&self, port: PortKey) -> bool {
        !port.is_none() && self.key.load(Ordering::Acquire) == port.0
    }
}
