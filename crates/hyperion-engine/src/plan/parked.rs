//! Engine-made (factory) processors of deactivated tracks, kept with their live state.
//!
//! A deactivated track plays as a stand-in without inserts, so its slots retire with the plan
//! they ran in. A lent instance goes back to its [`InsertInstance`](crate::session::InsertInstance)
//! handle; an engine-made one would be released and dropped, and the factory would build a
//! fresh one (default state) at reactivation. Instead, the compiler that compiles a session
//! with a deactivated track marks the ids of that track's factory inserts as *wanted*: when the
//! slot holding one retires (its plan is dropped as garbage, on the control thread), the
//! processor parks here as it is, and the compile that reactivates the track takes it back
//! instead of calling the factory. Nothing here runs on the audio thread.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use hyperion_core::Processor;

use crate::session::InsertId;

/// What [`ParkedInserts::take`] found for an insert.
pub(crate) enum Parked {
    /// The processor parked with its state.
    Here(Box<dyn Processor>),
    /// It is wanted but its slot has not retired yet (the plan it ran in is still in the
    /// engine or in the garbage queue).
    OnItsWay,
    /// Not parked: the factory builds the insert.
    No,
}

#[derive(Default)]
struct Lot {
    /// Ids whose processor parks when its slot retires.
    wanted: BTreeSet<InsertId>,
    /// Parked processors: prepared, never released.
    held: BTreeMap<InsertId, Box<dyn Processor>>,
}

/// See the module documentation. Shared by a [`SessionCompiler`](crate::SessionCompiler) and
/// the factory slots of the plans it compiled.
#[derive(Default)]
pub(crate) struct ParkedInserts(Mutex<Lot>);

impl ParkedInserts {
    fn lot(&self) -> std::sync::MutexGuard<'_, Lot> {
        hyperion_rt::no_alloc::note_blocking_call();
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A retiring slot's processor (control thread): parked when `id` is wanted, else handed
    /// back to be released.
    pub(crate) fn park(
        &self,
        id: InsertId,
        processor: Box<dyn Processor>,
    ) -> Option<Box<dyn Processor>> {
        let mut lot = self.lot();
        if lot.wanted.contains(&id) {
            if let Some(mut older) = lot.held.insert(id, processor) {
                older.release();
            }
            None
        } else {
            Some(processor)
        }
    }

    /// Retires an engine-made processor (a slot's drop, control thread): it parks when `lot`
    /// wants `id`, else it is released (and dropped with the slot).
    pub(crate) fn retire(lot: Option<&Self>, id: InsertId, processor: Box<dyn Processor>) {
        let rest = match lot {
            Some(lot) => lot.park(id, processor),
            None => Some(processor),
        };
        if let Some(mut processor) = rest {
            processor.release();
        }
    }

    /// The processor a compile lends to factory insert `id`: the parked one, `None` while it
    /// is on its way back ([`CompileError::InstanceMissing`](crate::plan::CompileError)), else
    /// a new one from `factory`.
    pub(crate) fn lend(
        &self,
        id: InsertId,
        factory: impl FnOnce() -> Box<dyn Processor>,
    ) -> Option<Box<dyn Processor>> {
        match self.take(id) {
            Parked::Here(processor) => Some(processor),
            Parked::OnItsWay => None,
            Parked::No => Some(factory()),
        }
    }

    /// Takes the parked processor of `id` (compile, control thread). The id stays wanted until
    /// the compile ends ([`set_wanted`](Self::set_wanted)), so a compile that fails parks it
    /// again when its partial plan is dropped.
    pub(crate) fn take(&self, id: InsertId) -> Parked {
        let mut lot = self.lot();
        match lot.held.remove(&id) {
            Some(processor) => Parked::Here(processor),
            None if lot.wanted.contains(&id) => Parked::OnItsWay,
            None => Parked::No,
        }
    }

    /// The factory inserts of the deactivated tracks of the session compiled last. A parked
    /// processor no longer wanted (its track was removed, or it went back into a plan) is
    /// released and dropped.
    pub(crate) fn set_wanted(&self, wanted: BTreeSet<InsertId>) {
        let gone: Vec<Box<dyn Processor>> = {
            let mut lot = self.lot();
            let ids: Vec<InsertId> = lot
                .held
                .keys()
                .filter(|id| !wanted.contains(id))
                .copied()
                .collect();
            lot.wanted = wanted;
            ids.iter().filter_map(|id| lot.held.remove(id)).collect()
        };
        for mut processor in gone {
            processor.release();
        }
    }

    /// Number of parked processors.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.lot().held.len()
    }
}

impl Drop for ParkedInserts {
    fn drop(&mut self) {
        let lot = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        for processor in lot.held.values_mut() {
            processor.release();
        }
    }
}

impl fmt::Debug for ParkedInserts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lot = self.lot();
        f.debug_struct("ParkedInserts")
            .field("wanted", &lot.wanted)
            .field("held", &lot.held.keys().collect::<Vec<_>>())
            .finish()
    }
}
