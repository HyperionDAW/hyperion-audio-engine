//! The control-thread half of the chain: editing, hosted plug-in lifetime and UI telemetry.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use hyperion_rt::{spsc, triple};

use super::MAX_UNITS;
use super::hosted::{
    HOST_BLOCK, HostedControl, HostedInstance, HostedUnit, HostedUnitFactory, hosted_unit_factory,
};
use super::processor::{
    COMMAND_CAPACITY, HOSTED_CAPACITY, HostedCommand, MidiFxProcessor, Snapshot, Telemetry,
};
use super::spec::{NUM_PARAMS, UnitType, param_specs};

/// Index of the arpeggiator's Latch parameter (turning it off releases the latched notes).
const ARP_LATCH: usize = 5;

/// The control-thread half of a MIDI FX chain (see the [module docs](super)).
///
/// Slot and parameter indices out of range are ignored by setters and read as empty / 0.
pub struct MidiFxChain {
    pub(crate) current: Snapshot,
    writer: triple::Writer<Snapshot>,
    commands: spsc::Producer<HostedCommand>,
    returns: spsc::Consumer<Box<dyn HostedUnit>>,
    /// Commands that did not fit the queue yet (the audio thread is not running).
    outbox: VecDeque<HostedCommand>,
    pub(crate) controls: [Option<Arc<dyn HostedControl>>; MAX_UNITS],
    /// State of a hosted slot whose plug-in could not be made yet (no factory installed).
    pub(crate) pending_state: [Vec<u8>; MAX_UNITS],
    next_id: u32,
    factory: Option<HostedUnitFactory>,
    telemetry: Arc<Telemetry>,
}

impl fmt::Debug for MidiFxChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MidiFxChain")
            .field("current", &self.current)
            .field("outbox", &self.outbox.len())
            .finish_non_exhaustive()
    }
}

impl MidiFxChain {
    /// Creates an empty chain and its audio-thread processor. Allocates (control thread); call
    /// [`MidiFxProcessor::prepare`] before the first block.
    #[must_use]
    pub fn new() -> (Self, MidiFxProcessor) {
        let (writer, reader) = triple::triple(Snapshot::EMPTY);
        let (commands, command_rx) = spsc::channel(COMMAND_CAPACITY);
        let (return_tx, returns) = spsc::channel(COMMAND_CAPACITY + HOSTED_CAPACITY);
        let telemetry = Arc::new(Telemetry::new());
        let processor = MidiFxProcessor::new(reader, command_rx, return_tx, telemetry.clone());
        let chain = Self {
            current: Snapshot::EMPTY,
            writer,
            commands,
            returns,
            outbox: VecDeque::new(),
            controls: std::array::from_fn(|_| None),
            pending_state: std::array::from_fn(|_| Vec::new()),
            next_id: 1,
            factory: None,
            telemetry,
        };
        (chain, processor)
    }

    // --- reading -------------------------------------------------------------------------

    /// Type of `slot`.
    #[must_use]
    pub fn unit_type(&self, slot: usize) -> UnitType {
        self.current
            .slots
            .get(slot)
            .map_or(UnitType::None, |s| s.kind)
    }

    /// Whether `slot` is switched on.
    #[must_use]
    pub fn is_enabled(&self, slot: usize) -> bool {
        self.current.slots.get(slot).is_some_and(|s| s.enabled)
    }

    /// Plain value of parameter `index` of `slot`.
    #[must_use]
    pub fn param(&self, slot: usize, index: usize) -> f32 {
        self.current
            .slots
            .get(slot)
            .and_then(|s| s.params.get(index))
            .copied()
            .unwrap_or(0.0)
    }

    /// `true` when any slot holds a unit (enabled or not).
    #[must_use]
    pub fn has_units(&self) -> bool {
        self.current.slots.iter().any(|s| s.kind != UnitType::None)
    }

    /// The structural revision (bumped by every edit that releases the sounding notes).
    #[must_use]
    pub fn revision(&self) -> u32 {
        self.current.revision
    }

    /// The hosted plug-in of a HyperArp slot (its editor, parameters and state); `None`
    /// otherwise or while it could not be made.
    #[must_use]
    pub fn hosted(&self, slot: usize) -> Option<&Arc<dyn HostedControl>> {
        self.controls.get(slot).and_then(Option::as_ref)
    }

    /// Arpeggiator step pulse (0 or 1, alternating per step) of `slot`, for the UI.
    #[must_use]
    pub fn arp_pulse(&self, slot: usize) -> f32 {
        self.telemetry
            .pulse
            .get(slot)
            .map_or(0.0, |p| p.load(Ordering::Relaxed))
    }

    /// Keys the arpeggiator in `slot` holds, for the UI.
    #[must_use]
    pub fn held_count(&self, slot: usize) -> i32 {
        self.telemetry
            .held
            .get(slot)
            .map_or(0, |p| p.load(Ordering::Relaxed))
    }

    /// Notes the chain had sounding at the end of the last block.
    #[must_use]
    pub fn sounding_count(&self) -> i32 {
        self.telemetry.sounding.load(Ordering::Relaxed)
    }

    /// Output events dropped because a fixed-capacity list was full (since creation).
    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.telemetry.dropped.load(Ordering::Relaxed)
    }

    // --- editing -------------------------------------------------------------------------

    /// Puts a unit of `kind` into `slot` (clamped to the slot range) with default parameters,
    /// switched on. A hosted type gets a new plug-in from the factory. Releases every sounding
    /// note.
    pub fn set_type(&mut self, slot: usize, kind: UnitType) {
        let slot = slot.min(MAX_UNITS - 1);
        let specs = param_specs(kind);
        let entry = &mut self.current.slots[slot];
        entry.params = specs.map(|s| s.default_value);
        entry.kind = kind;
        entry.enabled = true;
        self.pending_state[slot].clear();
        let made = if kind.is_hosted() {
            self.make_hosted(kind)
        } else {
            None
        };
        let old = self.attach(slot, made);
        self.bump_and_publish();
        self.retire(old);
    }

    /// Switches `slot` on or off. Releases every sounding note.
    pub fn set_enabled(&mut self, slot: usize, on: bool) {
        if let Some(s) = self.current.slots.get_mut(slot) {
            s.enabled = on;
            self.bump_and_publish();
        }
    }

    /// Sets parameter `index` of `slot`, limited to the unit's range (NaN is ignored). Takes
    /// effect at the next block without releasing notes (held notes keep what they became),
    /// except the arpeggiator's Latch, which releases.
    pub fn set_param(&mut self, slot: usize, index: usize, value: f32) {
        if slot >= MAX_UNITS || index >= NUM_PARAMS || value.is_nan() {
            return;
        }
        let kind = self.current.slots[slot].kind;
        self.current.slots[slot].params[index] = param_specs(kind)[index].clamp(value);
        if kind == UnitType::Arpeggiator && index == ARP_LATCH {
            self.bump_and_publish();
        } else {
            self.publish();
        }
    }

    /// Moves the unit in `from` to `to`, shifting the units between; settings and hosted
    /// plug-ins move with their units. Releases every sounding note.
    pub fn move_unit(&mut self, from: usize, to: usize) {
        if from == to || from >= MAX_UNITS || to >= MAX_UNITS {
            return;
        }
        if from < to {
            self.current.slots[from..=to].rotate_left(1);
            self.controls[from..=to].rotate_left(1);
            self.pending_state[from..=to].rotate_left(1);
        } else {
            self.current.slots[to..=from].rotate_right(1);
            self.controls[to..=from].rotate_right(1);
            self.pending_state[to..=from].rotate_right(1);
        }
        self.bump_and_publish();
    }

    /// Empties every slot (the state of a project without MIDI FX).
    pub fn clear(&mut self) {
        let mut old = [0u32; MAX_UNITS];
        for (slot, o) in old.iter_mut().enumerate() {
            *o = self.attach(slot, None);
            self.pending_state[slot].clear();
            self.current.slots[slot].kind = UnitType::None;
        }
        self.bump_and_publish();
        for id in old {
            self.retire(id);
        }
    }

    /// Uses `factory` for this chain's hosted units instead of the process-wide one
    /// ([`set_hosted_unit_factory`](super::set_hosted_unit_factory)); `None` goes back to it.
    pub fn set_hosted_factory(&mut self, factory: Option<HostedUnitFactory>) {
        self.factory = factory;
    }

    /// Creates hosted plug-ins that could not be made yet (a project loaded before the plug-in
    /// registry installed its factory), restoring their saved state.
    pub fn ensure_hosted(&mut self) {
        for slot in 0..MAX_UNITS {
            let kind = self.current.slots[slot].kind;
            if !kind.is_hosted() || self.controls[slot].is_some() {
                continue;
            }
            if let Some(made) = self.make_hosted(kind) {
                let state = std::mem::take(&mut self.pending_state[slot]);
                if !state.is_empty() {
                    made.control.set_state(&state);
                }
                let old = self.attach(slot, Some(made));
                self.publish();
                self.retire(old);
            }
        }
    }

    /// Drops hosted plug-ins the audio thread handed back and sends queued commands. Every
    /// editing call does this; call it periodically (UI timer) when nothing is edited.
    pub fn collect_garbage(&mut self) {
        while let Some(unit) = self.returns.pop() {
            drop(unit);
        }
        while let Some(command) = self.outbox.pop_front() {
            if let Err(command) = self.commands.push(command) {
                self.outbox.push_front(command);
                break;
            }
        }
    }

    // --- internals -------------------------------------------------------------------------

    pub(crate) fn make_hosted(&self, kind: UnitType) -> Option<HostedInstance> {
        let factory = self.factory.clone().or_else(hosted_unit_factory)?;
        let mut made = factory(kind)?;
        made.unit
            .prepare(self.telemetry.host_rate.load(Ordering::Relaxed), HOST_BLOCK);
        Some(made)
    }

    /// Gives `slot` the hosted instance `made` (or none); returns the id it replaced (0 = none).
    /// The new unit is queued for the audio thread; the caller publishes, then retires the old
    /// id.
    pub(crate) fn attach(&mut self, slot: usize, made: Option<HostedInstance>) -> u32 {
        let old = self.current.slots[slot].hosted;
        match made {
            Some(made) => {
                let id = self.allocate_id();
                self.send(HostedCommand::Install {
                    id,
                    unit: made.unit,
                });
                self.controls[slot] = Some(made.control);
                self.current.slots[slot].hosted = id;
            }
            None => {
                self.controls[slot] = None;
                self.current.slots[slot].hosted = 0;
            }
        }
        old
    }

    pub(crate) fn allocate_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn send(&mut self, command: HostedCommand) {
        self.outbox.push_back(command);
        self.collect_garbage();
    }

    /// Takes hosted unit `id` (0 = none) away from the audio thread. A unit that never left the
    /// outbox is dropped here directly.
    pub(crate) fn retire(&mut self, id: u32) {
        if id == 0 || self.current.slots.iter().any(|s| s.hosted == id) {
            return;
        }
        let queued = self
            .outbox
            .iter()
            .position(|c| matches!(c, HostedCommand::Install { id: i, .. } if *i == id));
        if let Some(index) = queued {
            drop(self.outbox.remove(index));
            self.collect_garbage();
        } else {
            self.send(HostedCommand::Retire { id });
        }
    }

    pub(crate) fn bump_and_publish(&mut self) {
        self.current.revision = self.current.revision.wrapping_add(1);
        self.publish();
    }

    pub(crate) fn publish(&mut self) {
        *self.writer.write_mut() = self.current;
        self.writer.publish();
        self.collect_garbage();
    }
}
