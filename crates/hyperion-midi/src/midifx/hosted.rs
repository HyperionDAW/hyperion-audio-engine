//! Hosted units: a plug-in (HyperArp) running as one slot of the chain.
//!
//! `hyperion-midi` cannot depend on the plug-in crate, so the host installs a factory
//! ([`set_hosted_unit_factory`]) that builds a
//! [`HostedInstance`] for a hosted [`UnitType`]. An instance has two halves:
//!
//! * [`HostedUnit`] — the audio half. It is moved to the audio thread through a wait-free queue
//!   and only ever touched there (after [`HostedUnit::prepare`] on the control thread). When it
//!   is replaced it travels back the same way and is dropped on the control thread.
//! * [`HostedControl`] — the control half (state, editor, parameters), shared with the plug-in
//!   and used only off the audio thread.

use std::any::Any;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use hyperion_core::event::EventBuffer;

use super::Position;
use super::spec::UnitType;

/// Block size hosted units are prepared for; longer blocks pass the unit's notes through
/// unchanged (as the legacy chain did).
pub const HOST_BLOCK: usize = 8192;

/// The audio half of a hosted unit.
pub trait HostedUnit: Send {
    /// Prepares for `sample_rate` and blocks of up to `max_block` frames. Control thread,
    /// before the unit is handed to the audio thread (and again from
    /// [`MidiFxProcessor::prepare`](super::MidiFxProcessor::prepare)). May allocate.
    fn prepare(&mut self, sample_rate: f64, max_block: usize);

    /// Audio thread: rewrites the notes in `events` (frame-sorted, frames `0..num_samples`) in
    /// place. When `release` is set the unit first ends every note it started and forgets its
    /// keys (structural edit, all-notes-off). Must not allocate, lock or panic; the buffer's
    /// capacity is fixed (pushes beyond it fail).
    fn process(
        &mut self,
        events: &mut EventBuffer,
        num_samples: usize,
        position: &Position,
        release: bool,
    );
}

/// The control half of a hosted unit (never used on the audio thread).
pub trait HostedControl: Send + Sync {
    /// The plug-in state saved with the chain (`state` attribute, legacy base64 block text).
    fn state(&self) -> Vec<u8>;
    /// Restores a state produced by [`state`](Self::state).
    fn set_state(&self, state: &[u8]);
    /// The plug-in object, for its editor window and parameters (downcast by the host).
    fn as_any(&self) -> &dyn Any;
}

/// Both halves of a freshly made hosted unit.
pub struct HostedInstance {
    /// Audio half.
    pub unit: Box<dyn HostedUnit>,
    /// Control half.
    pub control: Arc<dyn HostedControl>,
}

impl fmt::Debug for HostedInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostedInstance").finish_non_exhaustive()
    }
}

/// Builds the hosted unit for a type (`None` when the type is not provided).
pub type HostedUnitFactory = Arc<dyn Fn(UnitType) -> Option<HostedInstance> + Send + Sync>;

static FACTORY: RwLock<Option<HostedUnitFactory>> = RwLock::new(None);

/// Installs (or removes) the process-wide hosted-unit factory. Called once by the plug-in
/// registry at start-up. Control thread only.
pub fn set_hosted_unit_factory(factory: Option<HostedUnitFactory>) {
    *FACTORY.write().unwrap_or_else(PoisonError::into_inner) = factory;
}

/// The process-wide hosted-unit factory, if installed. Control thread only.
#[must_use]
pub fn hosted_unit_factory() -> Option<HostedUnitFactory> {
    FACTORY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}
