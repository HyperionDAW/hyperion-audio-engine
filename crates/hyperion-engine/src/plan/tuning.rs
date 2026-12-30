//! The scale of one instrument on the audio thread ([`TrackDesc::tunings`]): the last step in
//! front of the instrument, behind its MPE adaptation and its host pitch. An instrument without
//! a scale has none of this, so its events are not touched.
//!
//! [`TrackDesc::tunings`]: crate::session::TrackDesc::tunings

use std::sync::Arc;

use hyperion_core::{Event, EventBuffer};
use hyperion_midi::retune::{Delivery, Retuner};
use hyperion_midi::scale::TuningTable;

use crate::session::{InsertId, InstrumentTuning};

/// A table made off the audio thread and the notes that play in it.
#[derive(Debug)]
pub(crate) struct TuningRt {
    table: Arc<TuningTable>,
    delivery: Delivery,
    retuner: Retuner,
}

impl TuningRt {
    /// The scale `tunings` give the instrument `insert`; `None` without one. Allocates.
    pub(crate) fn find(tunings: &[InstrumentTuning], insert: InsertId) -> Option<Box<Self>> {
        let tuning = tunings.iter().find(|t| t.insert == insert)?;
        Some(Box::new(Self {
            table: Arc::clone(&tuning.table),
            delivery: tuning.delivery,
            retuner: Retuner::new(),
        }))
    }

    /// Takes over the held notes of the plan this one replaces: they keep the pitch they
    /// started with, new notes play in the new scale. Real-time safe.
    pub(crate) fn carry_from(&mut self, old: &Self) {
        self.retuner = old.retuner;
    }

    /// Forgets the held notes (the instrument was reset).
    pub(crate) fn reset(&mut self) {
        self.retuner.reset();
    }

    /// Plays `events` in the scale; `scratch` is emptied first and swapped in. Real-time safe.
    pub(crate) fn apply(&mut self, events: &mut EventBuffer, scratch: &mut EventBuffer) {
        scratch.clear();
        let source: &[Event] = events.as_slice();
        self.retuner
            .retune(&self.table, self.delivery, source, &mut |event| {
                let _ = scratch.push(event);
            });
        core::mem::swap(events, scratch);
    }
}

/// The scale of an effect that plays the notes it hears (a comb filter, a vocoder), with room
/// of its own for its events: the inserts beside it hear the track's.
#[derive(Debug)]
pub(crate) struct EffectTuning {
    tuning: TuningRt,
    heard: EventBuffer,
}

impl EffectTuning {
    /// The scale `tunings` give the effect `insert`; `None` without one. Allocates.
    pub(crate) fn find(tunings: &[InstrumentTuning], insert: InsertId) -> Option<Box<Self>> {
        let tuning = *TuningRt::find(tunings, insert)?;
        Some(Box::new(Self {
            tuning,
            heard: EventBuffer::with_capacity(super::TRACK_EVENT_CAPACITY),
        }))
    }

    /// See [`TuningRt::carry_from`].
    pub(crate) fn carry_from(&mut self, old: &Self) {
        self.tuning.carry_from(&old.tuning);
    }

    /// `events` in the scale; `located` when the effect starts anew. Real-time safe.
    pub(crate) fn hear(&mut self, events: &[Event], located: bool) -> &[Event] {
        if located {
            self.tuning.reset();
        }
        let Self { tuning, heard } = self;
        heard.clear();
        tuning
            .retuner
            .retune(&tuning.table, tuning.delivery, events, &mut |event| {
                let _ = heard.push(event);
            });
        heard.as_slice()
    }
}

/// Carries the scale state from the plan `old` belonged to. Real-time safe.
pub(crate) fn carry(new: &mut Option<Box<TuningRt>>, old: Option<&TuningRt>) {
    if let (Some(new), Some(old)) = (new.as_deref_mut(), old) {
        new.carry_from(old);
    }
}
