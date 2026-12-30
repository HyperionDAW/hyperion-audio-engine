//! Editable graph description, owned by the control thread.
//!
//! A [`GraphModel`] is plain data: nodes (processor descriptions and graph I/O ports) and
//! connections. It never touches processors or audio memory. [`compile`](crate::compile) turns a
//! model into an immutable [`GraphPlan`](crate::GraphPlan) that the audio thread executes.
//!
//! Bus addressing follows [`BusLayout`]: input bus `i` is `layout.inputs[i]`, output bus `i` is
//! `layout.outputs[i]`. Index 0 is the main bus when the layout has one (processed in place); the
//! remaining buses are auxiliary (sidechain inputs, extra outputs).

use core::fmt;
use std::collections::BTreeMap;

use hyperion_core::{BusInfo, BusKind, BusLayout, ChannelLayout};

/// Maximum number of auxiliary buses per direction a processor node may declare.
pub const MAX_AUX_BUSES: usize = 64;

/// Stable identifier of a node inside one [`GraphModel`] (generational index).
///
/// Indices of removed nodes are reused with a new generation, so a stale id never addresses a
/// different node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId {
    index: u32,
    generation: u32,
}

impl NodeId {
    /// Slot index (dense, reused after removal). Node stores are indexed by it.
    pub const fn index(self) -> usize {
        self.index as usize
    }

    /// Generation of the slot when this id was issued.
    pub const fn generation(self) -> u32 {
        self.generation
    }

    #[cfg(test)]
    pub(crate) const fn from_raw(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "n{}v{}", self.index, self.generation)
    }
}

/// Identifier of a connection. Ids increase monotonically, so iteration order is creation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EdgeId(u64);

impl EdgeId {
    /// Raw value.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// What a node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKind {
    /// A [`Processor`](hyperion_core::Processor) supplied separately (node store / controller).
    Processor,
    /// External audio input `port` (device input, engine-generated audio). One output bus.
    AudioInput {
        /// Index into [`GraphIo::audio_in`](crate::GraphIo::audio_in).
        port: u32,
    },
    /// External audio output `port` (device output pair, cue mix, stem). One input bus.
    AudioOutput {
        /// Index into [`GraphIo::audio_out`](crate::GraphIo::audio_out).
        port: u32,
    },
    /// External event input `port` (live MIDI, automation streams).
    EventInput {
        /// Index into [`GraphIo::events_in`](crate::GraphIo::events_in).
        port: u32,
    },
    /// External event output `port` (MIDI out).
    EventOutput {
        /// Index into [`GraphIo::events_out`](crate::GraphIo::events_out).
        port: u32,
    },
}

impl NodeKind {
    /// `true` if the node can be the source of an event connection.
    pub const fn emits_events(self) -> bool {
        matches!(self, Self::Processor | Self::EventInput { .. })
    }

    /// `true` if the node can be the destination of an event connection.
    pub const fn accepts_events(self) -> bool {
        matches!(self, Self::Processor | Self::EventOutput { .. })
    }
}

/// Description of a processor node.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeSpec {
    /// Display name (diagnostics only).
    pub name: String,
    /// Negotiated bus layout (the one the processor is prepared with).
    pub layout: BusLayout,
    /// Latency in frames reported by the processor after `prepare`.
    pub latency: u32,
    /// Clamp outputs to ±32 and replace non-finite samples with 0 after every block
    /// (legacy containment for hosted plug-ins).
    pub sanitize: bool,
}

impl NodeSpec {
    /// A node with the given name and layout, zero latency, no sanitizing.
    pub fn new(name: impl Into<String>, layout: BusLayout) -> Self {
        Self {
            name: name.into(),
            layout,
            latency: 0,
            sanitize: false,
        }
    }

    /// Sets the reported latency.
    #[must_use]
    pub fn with_latency(mut self, frames: u32) -> Self {
        self.latency = frames;
        self
    }

    /// Enables output sanitizing.
    #[must_use]
    pub fn with_sanitize(mut self, sanitize: bool) -> Self {
        self.sanitize = sanitize;
        self
    }
}

/// A node as stored in the model.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeInfo {
    /// Kind of node.
    pub kind: NodeKind,
    /// Name and bus layout (I/O nodes get a synthesized layout).
    pub spec: NodeSpec,
}

/// Role of a bus inside a node's in-place processing model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BusRole {
    Main,
    Aux(usize),
}

/// Role of input bus `bus` (main or auxiliary index), if it exists.
pub(crate) fn input_role(layout: &BusLayout, bus: usize) -> Option<BusRole> {
    role(&layout.inputs, bus)
}

/// Role of output bus `bus`, if it exists.
pub(crate) fn output_role(layout: &BusLayout, bus: usize) -> Option<BusRole> {
    role(&layout.outputs, bus)
}

fn role(buses: &[BusInfo], bus: usize) -> Option<BusRole> {
    if bus >= buses.len() {
        return None;
    }
    let has_main = buses.first().is_some_and(|b| b.kind == BusKind::Main);
    Some(match (has_main, bus) {
        (true, 0) => BusRole::Main,
        (true, n) => BusRole::Aux(n - 1),
        (false, n) => BusRole::Aux(n),
    })
}

/// How source channels map onto destination channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelMap {
    /// Same channel count: one to one. Mono source into a wider bus: the mono channel feeds every
    /// destination channel at full gain (legacy HyperION rule). Otherwise channel `i` feeds
    /// channel `i` for `i < min(src, dst)`; the rest is dropped / silent.
    #[default]
    Auto,
    /// Source channels `src..src + count` feed destination channels `dst..dst + count`.
    Range {
        /// First source channel.
        src: u16,
        /// First destination channel.
        dst: u16,
        /// Number of channels.
        count: u16,
    },
}

/// An audio connection: output bus of one node summed into an input bus of another.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioConnection {
    /// Source node.
    pub from: NodeId,
    /// Source output bus.
    pub from_bus: u16,
    /// Destination node.
    pub to: NodeId,
    /// Destination input bus.
    pub to_bus: u16,
    /// Linear gain applied while summing (static; live send levels belong in a gain node).
    pub gain: f32,
    /// Channel mapping.
    pub channels: ChannelMap,
    /// Delay this route for plug-in delay compensation (default). `false` lets the signal
    /// through without the compensation delay (live monitoring with reduced latency); the graph
    /// still records the source's history so switching back cross-fades instead of clicking.
    /// Latencies of other paths are unaffected.
    pub compensate: bool,
}

impl AudioConnection {
    /// Main output of `from` into the main input of `to`, unity gain, automatic channel map,
    /// compensated.
    pub const fn main(from: NodeId, to: NodeId) -> Self {
        Self {
            from,
            from_bus: 0,
            to,
            to_bus: 0,
            gain: 1.0,
            channels: ChannelMap::Auto,
            compensate: true,
        }
    }

    /// Bypasses plug-in delay compensation on this route (see [`compensate`](Self::compensate)).
    #[must_use]
    pub const fn uncompensated(mut self) -> Self {
        self.compensate = false;
        self
    }

    /// Sets the source output bus.
    #[must_use]
    pub const fn from_bus(mut self, bus: u16) -> Self {
        self.from_bus = bus;
        self
    }

    /// Sets the destination input bus (for example 1 = first sidechain input).
    #[must_use]
    pub const fn to_bus(mut self, bus: u16) -> Self {
        self.to_bus = bus;
        self
    }

    /// Sets the gain.
    #[must_use]
    pub const fn gain(mut self, gain: f32) -> Self {
        self.gain = gain;
        self
    }

    /// Sets the channel map.
    #[must_use]
    pub const fn channels(mut self, map: ChannelMap) -> Self {
        self.channels = map;
        self
    }
}

/// An event connection: the events a node emits are merged into another node's input events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventConnection {
    /// Source node.
    pub from: NodeId,
    /// Destination node.
    pub to: NodeId,
    /// How many frames earlier than the node's output the events leave it (its latency when
    /// they are what enters the node, part of it when they leave in the middle); 0 for events
    /// that leave with the output. The connection holds them back by as much.
    pub early: u32,
}

/// Any connection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Connection {
    /// Audio.
    Audio(AudioConnection),
    /// Events.
    Event(EventConnection),
}

impl Connection {
    /// Source node.
    pub const fn from(&self) -> NodeId {
        match self {
            Self::Audio(c) => c.from,
            Self::Event(c) => c.from,
        }
    }

    /// Destination node.
    pub const fn to(&self) -> NodeId {
        match self {
            Self::Audio(c) => c.to,
            Self::Event(c) => c.to,
        }
    }
}

/// Error from a [`GraphModel`] edit.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelError {
    /// The node id is stale or was never issued.
    UnknownNode(NodeId),
    /// The connection id is unknown.
    UnknownConnection(EdgeId),
    /// The node has no such bus.
    NoSuchBus {
        /// Node.
        node: NodeId,
        /// Bus index.
        bus: u16,
        /// `true` for an input bus.
        input: bool,
    },
    /// The channel map addresses channels outside the buses.
    BadChannelMap,
    /// Gain is not finite.
    BadGain,
    /// A node cannot connect to itself.
    SelfLoop(NodeId),
    /// The same buses are already connected.
    DuplicateConnection(EdgeId),
    /// The node cannot send or receive events.
    NoEventPort(NodeId),
    /// An I/O node with this port already exists.
    PortInUse(NodeKind),
    /// More than [`MAX_AUX_BUSES`] auxiliary buses.
    TooManyBuses,
    /// The model would exceed `u32::MAX` nodes.
    TooManyNodes,
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownNode(id) => write!(f, "unknown node {id}"),
            Self::UnknownConnection(id) => write!(f, "unknown connection {}", id.0),
            Self::NoSuchBus { node, bus, input } => {
                let dir = if *input { "input" } else { "output" };
                write!(f, "node {node} has no {dir} bus {bus}")
            }
            Self::BadChannelMap => f.write_str("channel map out of range"),
            Self::BadGain => f.write_str("connection gain is not finite"),
            Self::SelfLoop(id) => write!(f, "node {id} cannot connect to itself"),
            Self::DuplicateConnection(id) => write!(f, "buses already connected ({})", id.0),
            Self::NoEventPort(id) => write!(f, "node {id} has no suitable event port"),
            Self::PortInUse(kind) => write!(f, "I/O port already in use: {kind:?}"),
            Self::TooManyBuses => write!(f, "more than {MAX_AUX_BUSES} auxiliary buses"),
            Self::TooManyNodes => f.write_str("too many nodes"),
        }
    }
}

impl std::error::Error for ModelError {}

#[derive(Debug, Clone)]
struct Slot {
    generation: u32,
    node: Option<NodeInfo>,
    /// Scheduling cost hint in nanoseconds per block (0 = unknown).
    cost_ns: u32,
}

/// Editable processing graph (control thread only).
#[derive(Debug, Clone, Default)]
pub struct GraphModel {
    slots: Vec<Slot>,
    free: Vec<u32>,
    live: usize,
    edges: BTreeMap<EdgeId, Connection>,
    next_edge: u64,
}

fn channels_u16(channels: u16) -> ChannelLayout {
    ChannelLayout::from_channel_count(channels)
}

impl GraphModel {
    /// An empty graph.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of nodes.
    pub fn len(&self) -> usize {
        self.live
    }

    /// `true` if the graph has no nodes.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// One past the highest slot index ever used (size for node stores indexed by
    /// [`NodeId::index`]).
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// `true` if `id` addresses a live node.
    pub fn contains(&self, id: NodeId) -> bool {
        self.node(id).is_some()
    }

    /// The node `id`, if live.
    pub fn node(&self, id: NodeId) -> Option<&NodeInfo> {
        let slot = self.slots.get(id.index())?;
        if slot.generation != id.generation {
            return None;
        }
        slot.node.as_ref()
    }

    /// Iterates over live nodes in slot order.
    pub fn nodes(&self) -> impl Iterator<Item = (NodeId, &NodeInfo)> + '_ {
        self.slots.iter().enumerate().filter_map(|(index, slot)| {
            let node = slot.node.as_ref()?;
            let index = u32::try_from(index).ok()?;
            Some((
                NodeId {
                    index,
                    generation: slot.generation,
                },
                node,
            ))
        })
    }

    /// Iterates over connections in creation order.
    pub fn connections(&self) -> impl Iterator<Item = (EdgeId, &Connection)> + '_ {
        self.edges.iter().map(|(id, c)| (*id, c))
    }

    /// The connection `id`.
    pub fn connection(&self, id: EdgeId) -> Option<&Connection> {
        self.edges.get(&id)
    }

    /// Adds a processor node. The processor itself is handed to the node store / controller
    /// under the returned id.
    pub fn add_node(&mut self, spec: NodeSpec) -> Result<NodeId, ModelError> {
        let aux_in = spec.layout.aux_inputs().len();
        let aux_out = spec.layout.aux_outputs().len();
        if aux_in > MAX_AUX_BUSES || aux_out > MAX_AUX_BUSES {
            return Err(ModelError::TooManyBuses);
        }
        self.insert(NodeInfo {
            kind: NodeKind::Processor,
            spec,
        })
    }

    /// Adds external audio input `port` with `channels` channels.
    pub fn add_audio_input(&mut self, port: u32, channels: u16) -> Result<NodeId, ModelError> {
        let kind = NodeKind::AudioInput { port };
        self.check_port(kind)?;
        let layout = BusLayout {
            inputs: Vec::new(),
            outputs: vec![BusInfo::main("Input", channels_u16(channels))],
        };
        self.insert(NodeInfo {
            kind,
            spec: NodeSpec::new(format!("audio in {port}"), layout),
        })
    }

    /// Adds external audio output `port` with `channels` channels.
    pub fn add_audio_output(&mut self, port: u32, channels: u16) -> Result<NodeId, ModelError> {
        let kind = NodeKind::AudioOutput { port };
        self.check_port(kind)?;
        let layout = BusLayout {
            inputs: vec![BusInfo::main("Output", channels_u16(channels))],
            outputs: Vec::new(),
        };
        self.insert(NodeInfo {
            kind,
            spec: NodeSpec::new(format!("audio out {port}"), layout),
        })
    }

    /// Adds external event input `port`.
    pub fn add_event_input(&mut self, port: u32) -> Result<NodeId, ModelError> {
        let kind = NodeKind::EventInput { port };
        self.check_port(kind)?;
        self.insert(NodeInfo {
            kind,
            spec: NodeSpec::new(format!("event in {port}"), BusLayout::default()),
        })
    }

    /// Adds external event output `port`.
    pub fn add_event_output(&mut self, port: u32) -> Result<NodeId, ModelError> {
        let kind = NodeKind::EventOutput { port };
        self.check_port(kind)?;
        self.insert(NodeInfo {
            kind,
            spec: NodeSpec::new(format!("event out {port}"), BusLayout::default()),
        })
    }

    fn check_port(&self, kind: NodeKind) -> Result<(), ModelError> {
        if self.nodes().any(|(_, n)| n.kind == kind) {
            return Err(ModelError::PortInUse(kind));
        }
        Ok(())
    }

    fn insert(&mut self, info: NodeInfo) -> Result<NodeId, ModelError> {
        let id = if let Some(index) = self.free.pop() {
            let slot = &mut self.slots[index as usize];
            slot.generation = slot.generation.wrapping_add(1);
            slot.node = Some(info);
            slot.cost_ns = 0;
            NodeId {
                index,
                generation: slot.generation,
            }
        } else {
            let index = u32::try_from(self.slots.len()).map_err(|_| ModelError::TooManyNodes)?;
            self.slots.push(Slot {
                generation: 0,
                node: Some(info),
                cost_ns: 0,
            });
            NodeId {
                index,
                generation: 0,
            }
        };
        self.live += 1;
        Ok(id)
    }

    /// Removes a node and every connection touching it. Returns the removed description.
    pub fn remove_node(&mut self, id: NodeId) -> Result<NodeInfo, ModelError> {
        if !self.contains(id) {
            return Err(ModelError::UnknownNode(id));
        }
        self.edges.retain(|_, c| c.from() != id && c.to() != id);
        let slot = &mut self.slots[id.index()];
        let info = slot.node.take().ok_or(ModelError::UnknownNode(id))?;
        self.free.push(id.index);
        self.live -= 1;
        Ok(info)
    }

    /// Updates a node's reported latency. Returns `true` if it changed.
    pub fn set_latency(&mut self, id: NodeId, frames: u32) -> Result<bool, ModelError> {
        let slot = self
            .slots
            .get_mut(id.index())
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_mut())
            .ok_or(ModelError::UnknownNode(id))?;
        let changed = slot.spec.latency != frames;
        slot.spec.latency = frames;
        Ok(changed)
    }

    /// Gives a processor node another bus layout. Every connection touching the node goes with
    /// the old one; connect it again. An unchanged layout keeps the connections. The node keeps
    /// its id, so what is held per node (its processor, the delays of its routes) stays.
    /// Returns `true` if the layout changed.
    ///
    /// # Errors
    /// [`ModelError::UnknownNode`] (external inputs and outputs have a fixed layout),
    /// [`ModelError::TooManyBuses`].
    pub fn set_layout(&mut self, id: NodeId, layout: BusLayout) -> Result<bool, ModelError> {
        if layout.aux_inputs().len() > MAX_AUX_BUSES || layout.aux_outputs().len() > MAX_AUX_BUSES {
            return Err(ModelError::TooManyBuses);
        }
        let node = self
            .slots
            .get_mut(id.index())
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_mut())
            .filter(|n| n.kind == NodeKind::Processor)
            .ok_or(ModelError::UnknownNode(id))?;
        if node.spec.layout == layout {
            return Ok(false);
        }
        node.spec.layout = layout;
        self.edges.retain(|_, c| c.from() != id && c.to() != id);
        Ok(true)
    }

    /// Sets a node's scheduling cost hint: its expected processing time per block in nanoseconds
    /// (0 = unknown, the default). The parallel scheduler starts the chains with the longest
    /// remaining cost first (critical path first); without hints every processor counts as
    /// [`DEFAULT_COST_NS`](crate::DEFAULT_COST_NS). Hints never change results, only the order
    /// in which ready steps are taken. Returns `true` if the hint changed.
    ///
    /// A good source is the measured mean of [`NodeTimings`](crate::NodeTimings).
    ///
    /// # Errors
    /// [`ModelError::UnknownNode`].
    pub fn set_cost(&mut self, id: NodeId, cost_ns: u32) -> Result<bool, ModelError> {
        let slot = self
            .slots
            .get_mut(id.index())
            .filter(|s| s.generation == id.generation && s.node.is_some())
            .ok_or(ModelError::UnknownNode(id))?;
        let changed = slot.cost_ns != cost_ns;
        slot.cost_ns = cost_ns;
        Ok(changed)
    }

    /// A node's scheduling cost hint (0 = unknown), `None` for an unknown node.
    pub fn cost(&self, id: NodeId) -> Option<u32> {
        self.slots
            .get(id.index())
            .filter(|s| s.generation == id.generation && s.node.is_some())
            .map(|s| s.cost_ns)
    }

    /// Connects audio. Validates nodes, buses, channel map and gain; cycles are reported by
    /// [`compile`](crate::compile).
    pub fn connect(&mut self, conn: AudioConnection) -> Result<EdgeId, ModelError> {
        if conn.from == conn.to {
            return Err(ModelError::SelfLoop(conn.from));
        }
        if !conn.gain.is_finite() {
            return Err(ModelError::BadGain);
        }
        let from = self
            .node(conn.from)
            .ok_or(ModelError::UnknownNode(conn.from))?;
        let to = self.node(conn.to).ok_or(ModelError::UnknownNode(conn.to))?;
        let src = from
            .spec
            .layout
            .outputs
            .get(usize::from(conn.from_bus))
            .ok_or(ModelError::NoSuchBus {
                node: conn.from,
                bus: conn.from_bus,
                input: false,
            })?;
        let dst =
            to.spec
                .layout
                .inputs
                .get(usize::from(conn.to_bus))
                .ok_or(ModelError::NoSuchBus {
                    node: conn.to,
                    bus: conn.to_bus,
                    input: true,
                })?;
        if let ChannelMap::Range {
            src: s,
            dst: d,
            count,
        } = conn.channels
        {
            let (s, d, count) = (usize::from(s), usize::from(d), usize::from(count));
            if count == 0 || s + count > src.channels() || d + count > dst.channels() {
                return Err(ModelError::BadChannelMap);
            }
        }
        if let Some((id, _)) = self.edges.iter().find(|(_, c)| match c {
            Connection::Audio(a) => {
                a.from == conn.from
                    && a.from_bus == conn.from_bus
                    && a.to == conn.to
                    && a.to_bus == conn.to_bus
            }
            Connection::Event(_) => false,
        }) {
            return Err(ModelError::DuplicateConnection(*id));
        }
        Ok(self.push_edge(Connection::Audio(conn)))
    }

    /// Connects the events emitted by `from` to the event input of `to`.
    pub fn connect_events(&mut self, from: NodeId, to: NodeId) -> Result<EdgeId, ModelError> {
        self.connect_events_early(from, to, 0)
    }

    /// [`connect_events`](Self::connect_events) for events that leave `from` `early` frames
    /// before its output ([`EventConnection::early`]).
    pub fn connect_events_early(
        &mut self,
        from: NodeId,
        to: NodeId,
        early: u32,
    ) -> Result<EdgeId, ModelError> {
        if from == to {
            return Err(ModelError::SelfLoop(from));
        }
        let f = self.node(from).ok_or(ModelError::UnknownNode(from))?;
        if !f.kind.emits_events() {
            return Err(ModelError::NoEventPort(from));
        }
        let t = self.node(to).ok_or(ModelError::UnknownNode(to))?;
        if !t.kind.accepts_events() {
            return Err(ModelError::NoEventPort(to));
        }
        let conn = EventConnection { from, to, early };
        if let Some((id, _)) = self
            .edges
            .iter()
            .find(|(_, c)| matches!(c, Connection::Event(e) if e.from == from && e.to == to))
        {
            return Err(ModelError::DuplicateConnection(*id));
        }
        Ok(self.push_edge(Connection::Event(conn)))
    }

    fn push_edge(&mut self, conn: Connection) -> EdgeId {
        let id = EdgeId(self.next_edge);
        self.next_edge += 1;
        self.edges.insert(id, conn);
        id
    }

    /// Removes a connection.
    pub fn disconnect(&mut self, id: EdgeId) -> Result<Connection, ModelError> {
        self.edges
            .remove(&id)
            .ok_or(ModelError::UnknownConnection(id))
    }

    /// `true` if `to` is reachable from `from` through audio or event connections (`from == to`
    /// counts). A connection `to -> from` would close a cycle exactly when this holds.
    /// O(nodes + connections); allocates scratch.
    pub fn reaches(&self, from: NodeId, to: NodeId) -> bool {
        if !self.contains(from) || !self.contains(to) {
            return false;
        }
        if from == to {
            return true;
        }
        let mut out: Vec<Vec<u32>> = vec![Vec::new(); self.slots.len()];
        for conn in self.edges.values() {
            out[conn.from().index()].push(conn.to().index);
        }
        let mut seen = vec![false; self.slots.len()];
        let mut stack = vec![from.index];
        seen[from.index()] = true;
        while let Some(n) = stack.pop() {
            for &m in &out[n as usize] {
                if m == to.index {
                    return true;
                }
                if !seen[m as usize] {
                    seen[m as usize] = true;
                    stack.push(m);
                }
            }
        }
        false
    }

    /// Changes the gain of an audio connection.
    pub fn set_gain(&mut self, id: EdgeId, gain: f32) -> Result<(), ModelError> {
        if !gain.is_finite() {
            return Err(ModelError::BadGain);
        }
        match self.edges.get_mut(&id) {
            Some(Connection::Audio(a)) => {
                a.gain = gain;
                Ok(())
            }
            _ => Err(ModelError::UnknownConnection(id)),
        }
    }

    /// Switches plug-in delay compensation of an audio connection on or off (see
    /// [`AudioConnection::compensate`]). Returns `true` if it changed.
    pub fn set_compensated(&mut self, id: EdgeId, compensate: bool) -> Result<bool, ModelError> {
        match self.edges.get_mut(&id) {
            Some(Connection::Audio(a)) => {
                let changed = a.compensate != compensate;
                a.compensate = compensate;
                Ok(changed)
            }
            _ => Err(ModelError::UnknownConnection(id)),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn fx(model: &mut GraphModel) -> NodeId {
        model
            .add_node(NodeSpec::new(
                "fx",
                BusLayout::stereo_effect_with_sidechain(),
            ))
            .unwrap()
    }

    #[test]
    fn ids_are_generational() {
        let mut m = GraphModel::new();
        let a = fx(&mut m);
        m.remove_node(a).unwrap();
        let b = fx(&mut m);
        assert_eq!(a.index(), b.index());
        assert_ne!(a, b);
        assert!(!m.contains(a));
        assert!(m.contains(b));
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn connect_validates() {
        let mut m = GraphModel::new();
        let a = fx(&mut m);
        let b = fx(&mut m);
        assert_eq!(
            m.connect(AudioConnection::main(a, a)),
            Err(ModelError::SelfLoop(a))
        );
        assert!(matches!(
            m.connect(AudioConnection::main(a, b).to_bus(2)),
            Err(ModelError::NoSuchBus { input: true, .. })
        ));
        assert!(matches!(
            m.connect(AudioConnection::main(a, b).gain(f32::NAN)),
            Err(ModelError::BadGain)
        ));
        assert!(matches!(
            m.connect(AudioConnection::main(a, b).channels(ChannelMap::Range {
                src: 1,
                dst: 0,
                count: 2
            })),
            Err(ModelError::BadChannelMap)
        ));
        let e = m.connect(AudioConnection::main(a, b)).unwrap();
        assert_eq!(
            m.connect(AudioConnection::main(a, b)),
            Err(ModelError::DuplicateConnection(e))
        );
        // Sidechain from the same source is a different bus pair.
        m.connect(AudioConnection::main(a, b).to_bus(1)).unwrap();
        assert_eq!(m.connections().count(), 2);
        m.remove_node(a).unwrap();
        assert_eq!(m.connections().count(), 0);
    }

    #[test]
    fn reachability_follows_audio_and_event_edges() {
        let mut m = GraphModel::new();
        let a = fx(&mut m);
        let b = fx(&mut m);
        let c = fx(&mut m);
        m.connect(AudioConnection::main(a, b).to_bus(1)).unwrap();
        m.connect_events(b, c).unwrap();
        assert!(m.reaches(a, c));
        assert!(m.reaches(a, a));
        assert!(!m.reaches(c, a));
        assert!(!m.reaches(b, a));
        m.remove_node(b).unwrap();
        assert!(!m.reaches(a, c));
        assert!(!m.reaches(a, b));
    }

    #[test]
    fn io_ports_are_unique_and_event_rules_hold() {
        let mut m = GraphModel::new();
        let input = m.add_audio_input(0, 2).unwrap();
        assert!(matches!(
            m.add_audio_input(0, 1),
            Err(ModelError::PortInUse(_))
        ));
        let out = m.add_audio_output(0, 2).unwrap();
        m.connect(AudioConnection::main(input, out)).unwrap();
        let ev_in = m.add_event_input(0).unwrap();
        let ev_out = m.add_event_output(0).unwrap();
        assert_eq!(
            m.connect_events(input, ev_out),
            Err(ModelError::NoEventPort(input))
        );
        assert_eq!(
            m.connect_events(ev_in, out),
            Err(ModelError::NoEventPort(out))
        );
        m.connect_events(ev_in, ev_out).unwrap();
    }

    #[test]
    fn bus_roles() {
        let fx = BusLayout::stereo_effect_with_sidechain();
        assert_eq!(input_role(&fx, 0), Some(BusRole::Main));
        assert_eq!(input_role(&fx, 1), Some(BusRole::Aux(0)));
        assert_eq!(input_role(&fx, 2), None);
        let inst = BusLayout::stereo_instrument();
        assert_eq!(input_role(&inst, 0), None);
        let aux_only = BusLayout {
            inputs: vec![BusInfo::aux("sc", ChannelLayout::Mono)],
            outputs: Vec::new(),
        };
        assert_eq!(input_role(&aux_only, 0), Some(BusRole::Aux(0)));
        assert_eq!(output_role(&aux_only, 0), None);
    }

    #[test]
    fn set_latency_reports_change() {
        let mut m = GraphModel::new();
        let a = fx(&mut m);
        assert!(m.set_latency(a, 64).unwrap());
        assert!(!m.set_latency(a, 64).unwrap());
        assert_eq!(m.node(a).unwrap().spec.latency, 64);
    }

    #[test]
    fn set_layout_keeps_the_node_and_drops_its_connections() {
        let mut m = GraphModel::new();
        let (a, b, c) = (fx(&mut m), fx(&mut m), fx(&mut m));
        m.connect(AudioConnection::main(a, b)).unwrap();
        m.connect(AudioConnection::main(b, c)).unwrap();
        let far = m.connect(AudioConnection::main(a, c)).unwrap();
        let same = m.node(b).unwrap().spec.layout.clone();
        assert!(!m.set_layout(b, same).unwrap());
        assert_eq!(m.connections().count(), 3);

        let plain = BusLayout::stereo_effect();
        assert!(m.set_layout(b, plain.clone()).unwrap());
        assert_eq!(m.node(b).unwrap().spec.layout, plain);
        let left: Vec<EdgeId> = m.connections().map(|(id, _)| id).collect();
        assert_eq!(left, vec![far]);
        // The key bus is gone; a new one takes a connection.
        assert!(m.connect(AudioConnection::main(a, b).to_bus(1)).is_err());
        let keyed = BusLayout::stereo_effect_with_sidechain();
        assert!(m.set_layout(b, keyed.clone()).unwrap());
        m.connect(AudioConnection::main(a, b).to_bus(1)).unwrap();

        let output = m.add_audio_output(0, 2).unwrap();
        assert_eq!(
            m.set_layout(output, keyed),
            Err(ModelError::UnknownNode(output))
        );
        let mut wide = BusLayout::stereo_effect();
        for _ in 0..=MAX_AUX_BUSES {
            wide.inputs.push(BusInfo::aux("Key", ChannelLayout::Stereo));
        }
        assert_eq!(m.set_layout(b, wide), Err(ModelError::TooManyBuses));
    }
}
