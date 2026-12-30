//! MIDI Learn: the mapping model, its legacy JSON persistence and the lock-free input router.
//!
//! Matches HyperION 1.x behaviour (MIDI Learn on every parameter: mixer volume,
//! pan, mute, solo, arm, plug-in parameters, transport actions and modulation macros).
//!
//! # Threads
//! * [`LearnRouter`] lives on the control thread. It owns the [`Config`], builds the lookup table
//!   (message type x channel x number -> mapping id, 3 x 16 x 128 atomic cells) and publishes it
//!   with release stores, starts and cancels learning, and drains the events in
//!   [`LearnRouter::flush`] (coalescing and press-edge detection happen there).
//! * [`LearnInput`] is the per-port MIDI-thread half, created with [`LearnRouter::add_input`].
//!   [`LearnInput::handle_incoming`] reads one message, looks the control up and pushes an event
//!   into its own wait-free SPSC ring. It never allocates, locks or blocks. It returns `true`
//!   when the message was consumed (a mapped control, or the control being learned): the caller
//!   must then not play it (routing step 3).
//!
//! # Semantics kept from the legacy app
//! * Learnable messages: control change (7 bit), note on/off, pitch bend. CC 120-127 (channel
//!   mode messages) are never learnable and never consumed.
//! * While learning, the next note-on, controller or pitch bend completes the learn (on any
//!   input; the first one wins). Note-offs are swallowed and do not complete it.
//! * Buttons (mute, solo, arm, transport) act on the press edge: a note-on, or a controller that
//!   reaches 64 after being below 64. Continuous targets coalesce to the latest value per
//!   mapping in each flush.
//! * One mapping per control and one per target: [`Config::add`] replaces overlaps.
//! * No soft takeover / pickup: the legacy router applies every value immediately.
//!
//! # Applying
//! [`apply::resolve`] turns a [`RouterAction::Apply`] into an [`apply::LearnCommand`] with the
//! legacy target scaling (cubic fader taper, linear pan, button toggles, plug-in parameter lookup
//! by stable id); the caller forwards it to the engine on the control thread.
//!
//! # Persistence
//! [`Config::to_var`] / [`Config::from_var`] read and write the legacy layout (stored by the
//! project under the state key `learn`):
//! `{"version": 1, "mappings": [{"id", "type", "channel", "number", "kind", "track", "slot",
//! "parameter", "paramId", "action", "macro", "min", "max", "invert", "label"}...], "nextId"}`,
//! with the same value types (`track` is a 64-bit integer, `min`/`max` doubles), the same
//! clamping of loaded values and the same cap of [`MAX_MAPPINGS`].
//!
//! # Deviations
//! * The legacy router had one FIFO shared by all inputs behind a spin lock. Here each input has
//!   its own SPSC ring (no lock on the MIDI thread); [`LearnRouter::flush`] drains the rings in
//!   input order, so events of different inputs arriving in the same flush interval are applied
//!   input by input instead of strictly in arrival order. Events of one input keep their order.

pub mod apply;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use hyperion_compat::var::{Datum, Object};
use hyperion_rt::spsc::{self, Consumer, Producer};

/// Highest number of mappings loaded from a project (legacy cap).
pub const MAX_MAPPINGS: usize = 1024;

/// Default ring capacity of one [`LearnInput`] (the legacy shared FIFO size).
pub const DEFAULT_INPUT_CAPACITY: usize = 1024;

const CELLS: usize = 3 * 16 * 128;

/// The kind of MIDI message a mapping listens to (persisted as `type`, 0..=2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MessageType {
    /// Control change (7 bit).
    #[default]
    Controller = 0,
    /// Note on/off.
    Note = 1,
    /// Pitch bend (14 bit, normalised by 16383).
    PitchBend = 2,
}

impl MessageType {
    const fn from_code(v: i32) -> Self {
        match v {
            1 => Self::Note,
            2 => Self::PitchBend,
            _ => Self::Controller,
        }
    }

    const fn code(self) -> i32 {
        self as i32
    }
}

/// What a mapping drives (persisted as `kind`, 0..=7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TargetKind {
    /// Track volume.
    #[default]
    Volume = 0,
    /// Track pan.
    Pan = 1,
    /// Track mute (button).
    Mute = 2,
    /// Track solo (button).
    Solo = 3,
    /// Track record arm (button).
    Arm = 4,
    /// A plug-in parameter (`track`, `slot`, `parameter`, `paramId`).
    Parameter = 5,
    /// A transport action (button).
    Transport = 6,
    /// A modulation macro.
    Macro = 7,
}

impl TargetKind {
    const fn from_code(v: i32) -> Self {
        match v {
            1 => Self::Pan,
            2 => Self::Mute,
            3 => Self::Solo,
            4 => Self::Arm,
            5 => Self::Parameter,
            6 => Self::Transport,
            7 => Self::Macro,
            _ => Self::Volume,
        }
    }

    const fn code(self) -> i32 {
        self as i32
    }
}

/// Transport actions a mapping can trigger (persisted as `action`, 0..=6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransportAction {
    /// Toggle play/stop.
    #[default]
    PlayStop = 0,
    /// Play.
    Play = 1,
    /// Stop.
    Stop = 2,
    /// Record.
    Record = 3,
    /// Toggle loop.
    Loop = 4,
    /// Toggle metronome.
    Metronome = 5,
    /// Return to start.
    ReturnToStart = 6,
}

impl TransportAction {
    const fn from_code(v: i32) -> Self {
        match v {
            1 => Self::Play,
            2 => Self::Stop,
            3 => Self::Record,
            4 => Self::Loop,
            5 => Self::Metronome,
            6 => Self::ReturnToStart,
            _ => Self::PlayStop,
        }
    }

    const fn code(self) -> i32 {
        self as i32
    }
}

/// A physical control: message type, channel (1..=16, 0 = any) and number (CC or note; 0 for
/// pitch bend).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Control {
    /// Message type.
    pub kind: MessageType,
    /// MIDI channel 1..=16, 0 = any channel.
    pub channel: u8,
    /// Controller or note number 0..=127 (0 for pitch bend).
    pub number: u8,
}

impl Control {
    /// `true` when both controls can match the same message (same type and number, and the
    /// channels are equal or one of them is "any").
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.number == other.number
            && (self.channel == 0 || other.channel == 0 || self.channel == other.channel)
    }
}

/// One MIDI Learn mapping.
#[derive(Debug, Clone, PartialEq)]
pub struct Mapping {
    /// Unique id (> 0) assigned by [`Config::add`].
    pub id: i32,
    /// The control that drives it.
    pub control: Control,
    /// Target kind.
    pub kind: TargetKind,
    /// Target track id (mixer node id).
    pub track_id: i64,
    /// Plug-in slot index (`Parameter` targets), -1 when unused.
    pub slot: i32,
    /// Plug-in parameter index (`Parameter` targets), -1 when unused.
    pub parameter: i32,
    /// Stable plug-in parameter id, used to find the parameter when its index moved.
    pub stable_parameter_id: String,
    /// Transport action (`Transport` targets).
    pub action: TransportAction,
    /// Modulation source id (`Macro` targets).
    pub macro_id: i32,
    /// Lower end of the target range (0..=1).
    pub minimum: f32,
    /// Upper end of the target range (0..=1).
    pub maximum: f32,
    /// Invert the control before scaling.
    pub invert: bool,
    /// Display label, e.g. `Bass: Volume`.
    pub label: String,
}

impl Default for Mapping {
    fn default() -> Self {
        Self {
            id: 0,
            control: Control::default(),
            kind: TargetKind::Volume,
            track_id: 0,
            slot: -1,
            parameter: -1,
            stable_parameter_id: String::new(),
            action: TransportAction::PlayStop,
            macro_id: 0,
            minimum: 0.0,
            maximum: 1.0,
            invert: false,
            label: String::new(),
        }
    }
}

impl Mapping {
    /// `true` for targets that act on the press edge (mute, solo, arm, transport).
    #[must_use]
    pub fn is_button(&self) -> bool {
        matches!(
            self.kind,
            TargetKind::Mute | TargetKind::Solo | TargetKind::Arm | TargetKind::Transport
        )
    }

    /// `true` when both mappings drive the same target.
    #[must_use]
    pub fn same_target(&self, other: &Self) -> bool {
        if self.kind != other.kind {
            return false;
        }
        match self.kind {
            TargetKind::Transport => self.action == other.action,
            TargetKind::Macro => self.macro_id == other.macro_id,
            TargetKind::Parameter => {
                self.track_id == other.track_id
                    && self.slot == other.slot
                    && self.parameter == other.parameter
            }
            _ => self.track_id == other.track_id,
        }
    }

    /// Normalised control value (0..=1) -> target value (0..=1 of the target's range), with
    /// inversion and the `minimum..maximum` window.
    #[must_use]
    pub fn target_value(&self, control01: f32) -> f32 {
        let v = if self.invert {
            1.0 - control01
        } else {
            control01
        };
        self.minimum + v.clamp(0.0, 1.0) * (self.maximum - self.minimum)
    }
}

/// The project's MIDI Learn configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Mappings in insertion order.
    pub mappings: Vec<Mapping>,
    /// Id the next added mapping gets.
    pub next_id: i32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mappings: Vec::new(),
            next_id: 1,
        }
    }
}

fn prop<'a>(v: &'a Datum, key: &str) -> Option<&'a Datum> {
    v.as_object().and_then(|o| o.get(key))
}

fn prop_i32(v: &Datum, key: &str, fallback: i32) -> i32 {
    prop(v, key).map_or(fallback, Datum::to_i32)
}

fn prop_unit(v: &Datum, key: &str, fallback: f64) -> f32 {
    let d = prop(v, key).map_or(fallback, Datum::to_f64);
    let d = if d.is_finite() { d } else { fallback };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "clamped to 0..=1 before narrowing"
    )]
    let f = d.clamp(0.0, 1.0) as f32;
    f
}

fn small(v: i32, lo: i32, hi: i32) -> u8 {
    // `lo..=hi` is within 0..=127 for every caller.
    u8::try_from(v.clamp(lo, hi)).unwrap_or(0)
}

impl Config {
    /// The mapping with `id`.
    #[must_use]
    pub fn find(&self, id: i32) -> Option<&Mapping> {
        self.mappings.iter().find(|m| m.id == id)
    }

    /// Adds `mapping` with a fresh id and returns the id. Existing mappings on an overlapping
    /// control or on the same target are removed first (one mapping per control and per
    /// target).
    pub fn add(&mut self, mut mapping: Mapping) -> i32 {
        self.mappings
            .retain(|e| !(e.control.overlaps(&mapping.control) || e.same_target(&mapping)));
        mapping.id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let id = mapping.id;
        self.mappings.push(mapping);
        id
    }

    /// Removes the mapping with `id`; `false` if there was none.
    pub fn remove(&mut self, id: i32) -> bool {
        let before = self.mappings.len();
        self.mappings.retain(|m| m.id != id);
        self.mappings.len() != before
    }

    /// The legacy JSON value (`version`, `mappings`, `nextId`).
    #[must_use]
    pub fn to_var(&self) -> Datum {
        let list: Vec<Datum> = self
            .mappings
            .iter()
            .map(|m| {
                let mut o = Object::new();
                o.set("id", m.id)
                    .set("type", m.control.kind.code())
                    .set("channel", i32::from(m.control.channel))
                    .set("number", i32::from(m.control.number))
                    .set("kind", m.kind.code())
                    .set("track", Datum::Long(m.track_id))
                    .set("slot", m.slot)
                    .set("parameter", m.parameter)
                    .set("paramId", m.stable_parameter_id.as_str())
                    .set("action", m.action.code())
                    .set("macro", m.macro_id)
                    .set("min", f64::from(m.minimum))
                    .set("max", f64::from(m.maximum))
                    .set("invert", m.invert)
                    .set("label", m.label.as_str());
                Datum::from(o)
            })
            .collect();
        let mut root = Object::new();
        root.set("version", 1)
            .set("mappings", list)
            .set("nextId", self.next_id);
        Datum::from(root)
    }

    /// Reads the legacy JSON value. Never fails: missing or malformed fields fall back to their
    /// defaults, values are clamped to their ranges, mappings without a positive id are skipped,
    /// at most [`MAX_MAPPINGS`] are read, and `nextId` is raised above the highest id.
    #[must_use]
    pub fn from_var(v: &Datum) -> Self {
        let mut c = Self::default();
        if let Some(list) = prop(v, "mappings").and_then(Datum::as_array) {
            for o in list {
                if c.mappings.len() >= MAX_MAPPINGS {
                    break;
                }
                let m = Mapping {
                    id: prop_i32(o, "id", 0),
                    control: Control {
                        kind: MessageType::from_code(prop_i32(o, "type", 0).clamp(0, 2)),
                        channel: small(prop_i32(o, "channel", 0), 0, 16),
                        number: small(prop_i32(o, "number", 0), 0, 127),
                    },
                    kind: TargetKind::from_code(prop_i32(o, "kind", 0).clamp(0, 7)),
                    track_id: prop(o, "track").map_or(0, Datum::to_i64),
                    slot: prop_i32(o, "slot", -1),
                    parameter: prop_i32(o, "parameter", -1),
                    stable_parameter_id: prop(o, "paramId")
                        .map(Datum::to_text_1x)
                        .unwrap_or_default(),
                    action: TransportAction::from_code(prop_i32(o, "action", 0).clamp(0, 6)),
                    macro_id: prop_i32(o, "macro", 0),
                    minimum: prop_unit(o, "min", 0.0),
                    maximum: prop_unit(o, "max", 1.0),
                    invert: prop(o, "invert").is_some_and(Datum::to_bool),
                    label: prop(o, "label").map(Datum::to_text_1x).unwrap_or_default(),
                };
                if m.id > 0 {
                    c.mappings.push(m);
                }
            }
        }
        let max_id = c.mappings.iter().map(|m| m.id).max().unwrap_or(0).max(0);
        c.next_id = max_id.saturating_add(1).max(prop_i32(v, "nextId", 1));
        c
    }
}

const NOTE_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// Note name with sharps and octave, middle C (60) = `C4`; note 0 is `C-1`.
#[must_use]
pub fn note_name(note: u8) -> String {
    let n = i32::from(note & 0x7F);
    format!("{}{}", NOTE_NAMES[usize::from(note % 12)], n / 12 - 1)
}

/// Display text for a control: `CC 7 / Ch 1`, `C4 / Ch *`, `Pitch Bend / Ch 2` (`*` = any).
#[must_use]
pub fn describe(c: &Control) -> String {
    let ch = if c.channel == 0 {
        "*".to_owned()
    } else {
        c.channel.to_string()
    };
    match c.kind {
        MessageType::Controller => format!("CC {} / Ch {ch}", c.number),
        MessageType::Note => format!("{} / Ch {ch}", note_name(c.number)),
        MessageType::PitchBend => format!("Pitch Bend / Ch {ch}"),
    }
}

/// A learnable message decoded from MIDI bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnableMessage {
    /// The control; `channel` is the message channel (1..=16).
    pub control: Control,
    /// Normalised value: CC/127, velocity/127 (0 for note-off), bend/16383.
    pub value: f32,
    /// Button state: CC >= 64, note-on, bend above the centre.
    pub pressed: bool,
    /// `true` for a note-on with velocity > 0.
    pub note_on: bool,
}

/// Decodes a learnable message (CC 0..=119, note on/off, pitch bend). `None` for everything
/// else, including channel-mode controllers 120..=127. RT-safe.
#[must_use]
pub fn decode_learnable(bytes: &[u8]) -> Option<LearnableMessage> {
    let [status, d1, d2, ..] = *bytes else {
        return None;
    };
    let channel = (status & 0x0F) + 1;
    let (d1, d2) = (d1 & 0x7F, d2 & 0x7F);
    let make = |kind, number, value, pressed, note_on| {
        Some(LearnableMessage {
            control: Control {
                kind,
                channel,
                number,
            },
            value,
            pressed,
            note_on,
        })
    };
    match status & 0xF0 {
        0xB0 if d1 < 120 => make(
            MessageType::Controller,
            d1,
            f32::from(d2) / 127.0,
            d2 >= 64,
            false,
        ),
        0x90 if d2 > 0 => make(MessageType::Note, d1, f32::from(d2) / 127.0, true, true),
        0x90 | 0x80 => make(MessageType::Note, d1, 0.0, false, false),
        0xE0 => {
            let value = f32::from(u16::from(d1) | (u16::from(d2) << 7)) / 16383.0;
            make(MessageType::PitchBend, 0, value, value > 0.5, false)
        }
        _ => None,
    }
}

fn cell_of(kind: MessageType, channel: u8, number: u8) -> usize {
    let ch = usize::from(channel.clamp(1, 16) - 1);
    (kind as usize * 16 + ch) * 128 + usize::from(number & 0x7F)
}

/// Lookup table and flags shared by the router and its inputs.
#[derive(Debug)]
struct Shared {
    table: Box<[AtomicU32]>,
    learning: AtomicBool,
    dropped: AtomicU32,
}

/// One event from an input to the router. `id == LEARNED` marks the learned control.
#[derive(Debug, Clone, Copy)]
struct Event {
    id: u32,
    control: Control,
    value: f32,
    pressed: bool,
}

const LEARNED: u32 = u32::MAX;

/// The MIDI-thread half of the router for one input port. Created by
/// [`LearnRouter::add_input`]; owned by that port's callback.
#[derive(Debug)]
pub struct LearnInput {
    shared: Arc<Shared>,
    tx: Producer<Event>,
}

impl LearnInput {
    /// Handles one incoming MIDI message (any thread, RT-safe: no allocation, lock or system
    /// call). Returns `true` when the message was consumed by a mapping or by Learn; it must then
    /// not play notes.
    pub fn handle_incoming(&mut self, bytes: &[u8]) -> bool {
        let Some(msg) = decode_learnable(bytes) else {
            return false;
        };
        if self.shared.learning.load(Ordering::Acquire) {
            // Note-offs never complete a learn by themselves.
            if msg.control.kind == MessageType::Note && !msg.note_on {
                return true;
            }
            if self.shared.learning.swap(false, Ordering::AcqRel) {
                self.push(LEARNED, msg);
            }
            return true;
        }
        let cell = cell_of(msg.control.kind, msg.control.channel, msg.control.number);
        let id = self
            .shared
            .table
            .get(cell)
            .map_or(0, |c| c.load(Ordering::Acquire));
        if id == 0 {
            return false;
        }
        self.push(id, msg);
        true
    }

    fn push(&mut self, id: u32, msg: LearnableMessage) {
        let event = Event {
            id,
            control: msg.control,
            value: msg.value,
            pressed: msg.pressed,
        };
        if self.tx.push(event).is_err() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What [`LearnRouter::flush`] reports.
#[derive(Debug)]
pub enum RouterAction<'a> {
    /// Learning finished: this control moved (its `channel` is the message channel).
    Learned(Control),
    /// Apply `mapping` with the normalised control value (use [`Mapping::target_value`]).
    Apply {
        /// The mapping.
        mapping: &'a Mapping,
        /// Normalised control value 0..=1.
        control01: f32,
        /// Button state of the message.
        pressed: bool,
    },
}

/// The control-thread half: configuration, table publishing, learn mode and event application.
#[derive(Debug)]
pub struct LearnRouter {
    shared: Arc<Shared>,
    inputs: Vec<Consumer<Event>>,
    config: Config,
    last_values: HashMap<i32, f32>,
    learn_pending: bool,
    last_active: i32,
    last_active_ms: u32,
    batch: Vec<Event>,
}

impl Default for LearnRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl LearnRouter {
    /// An empty router (allocates the 6144-cell table).
    #[must_use]
    pub fn new() -> Self {
        let table: Box<[AtomicU32]> = (0..CELLS).map(|_| AtomicU32::new(0)).collect();
        Self {
            shared: Arc::new(Shared {
                table,
                learning: AtomicBool::new(false),
                dropped: AtomicU32::new(0),
            }),
            inputs: Vec::new(),
            config: Config::default(),
            last_values: HashMap::new(),
            learn_pending: false,
            last_active: 0,
            last_active_ms: 0,
            batch: Vec::new(),
        }
    }

    /// Creates the MIDI-thread half for one more input with a ring of `capacity` events
    /// (allocates; control thread).
    pub fn add_input(&mut self, capacity: usize) -> LearnInput {
        let (tx, rx) = spsc::channel(capacity.max(1));
        self.inputs.push(rx);
        LearnInput {
            shared: Arc::clone(&self.shared),
            tx,
        }
    }

    /// Number of live inputs (inputs whose [`LearnInput`] was dropped are removed by
    /// [`flush`](Self::flush) once their ring is empty).
    #[must_use]
    pub fn input_count(&self) -> usize {
        self.inputs.len()
    }

    /// The current configuration.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Replaces the configuration and publishes the new lookup table (control thread). Resets
    /// the press-edge memory.
    pub fn set_config(&mut self, next: Config) {
        self.config = next;
        let mut fresh = vec![0u32; CELLS];
        for m in &self.config.mappings {
            let Ok(id) = u32::try_from(m.id) else {
                continue;
            };
            for ch in 1..=16u8 {
                if m.control.channel == 0 || m.control.channel == ch {
                    fresh[cell_of(m.control.kind, ch, m.control.number)] = id;
                }
            }
        }
        for (cell, id) in self.shared.table.iter().zip(fresh) {
            cell.store(id, Ordering::Release);
        }
        self.last_values.clear();
    }

    /// Starts learning: the next control that moves on any input is reported by
    /// [`flush`](Self::flush) as [`RouterAction::Learned`].
    pub fn begin_learn(&mut self) {
        self.learn_pending = true;
        self.shared.learning.store(true, Ordering::Release);
    }

    /// Cancels learning; a learned control still queued is discarded.
    pub fn cancel_learn(&mut self) {
        self.shared.learning.store(false, Ordering::Release);
        self.learn_pending = false;
    }

    /// `true` while learning (until a control moved or [`cancel_learn`](Self::cancel_learn)).
    #[must_use]
    pub fn is_learning(&self) -> bool {
        self.shared.learning.load(Ordering::Acquire)
    }

    /// Last mapping that was applied (UI activity light), 0 for none.
    #[must_use]
    pub fn last_active_mapping(&self) -> i32 {
        self.last_active
    }

    /// The `now_ms` of the flush that applied [`last_active_mapping`](Self::last_active_mapping).
    #[must_use]
    pub fn last_active_ms(&self) -> u32 {
        self.last_active_ms
    }

    /// Events dropped because an input ring was full.
    #[must_use]
    pub fn dropped_events(&self) -> u32 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// Drains every input and reports what to do (control thread). Continuous mappings report
    /// only their latest value of this flush; buttons report each press edge (note-on, or a
    /// controller reaching 64 after being below 64). `now_ms` stamps the activity light.
    pub fn flush(&mut self, now_ms: u32, sink: &mut dyn FnMut(RouterAction<'_>)) {
        self.batch.clear();
        for rx in &mut self.inputs {
            while let Some(e) = rx.pop() {
                self.batch.push(e);
            }
        }
        self.inputs
            .retain(|rx| !(rx.is_abandoned() && rx.is_empty()));

        for i in 0..self.batch.len() {
            let e = self.batch[i];
            if e.id == LEARNED {
                if self.learn_pending {
                    self.learn_pending = false;
                    sink(RouterAction::Learned(e.control));
                }
                continue;
            }
            let Ok(id) = i32::try_from(e.id) else {
                continue;
            };
            let Some(mapping) = self.config.mappings.iter().find(|m| m.id == id) else {
                continue;
            };
            if mapping.is_button() {
                let last = self.last_values.entry(id).or_insert(0.0);
                let was_pressed = *last >= 0.5;
                *last = if e.pressed { 1.0 } else { 0.0 };
                if !e.pressed || (was_pressed && e.control.kind == MessageType::Controller) {
                    continue;
                }
            } else if self.batch[i + 1..].iter().any(|later| later.id == e.id) {
                continue;
            }
            self.last_active = id;
            self.last_active_ms = now_ms;
            sink(RouterAction::Apply {
                mapping,
                control01: e.value,
                pressed: e.pressed,
            });
        }
    }
}
