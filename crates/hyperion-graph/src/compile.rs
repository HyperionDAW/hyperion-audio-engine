//! Model → plan compilation (control thread).
//!
//! 1. Kahn topological sort (deterministic: ready nodes in slot order); cycles are rejected and
//!    the nodes on them reported.
//! 2. Latency propagation: `in(n) = max over all incoming connections of out(src)`,
//!    `out(n) = in(n) + latency(n)`; graph outputs are aligned to the largest output latency.
//!    Every connection is delayed by `in(dst) - out(src)`: delay lines therefore sit exactly at
//!    merge points (multiple inputs, sends, sidechains, bus inputs) and only where needed.
//! 3. Buffer assignment with lifetime-based reuse. A buffer is reused by step `s` only when every
//!    reader of its current value is a strict *ancestor* of `s`, so the same plan is valid for
//!    serial and parallel execution. Main buses are processed in place: a node whose main input
//!    is exactly one unity, undelayed, same-width connection inherits its source's buffer.
//! 4. Fixed summing order per consumer (source id, source bus, connection id): results do not
//!    depend on execution order or thread count.
//! 5. Route cross-fades: a source bus keeps a history line while any route from it is delayed,
//!    uncompensated ([`AudioConnection::compensate`](crate::AudioConnection::compensate)) or was
//!    delayed in the previous plan ([`compile_after`]). Routes from such a bus are always mixed
//!    (never in place), so a plan swap can cross-fade a route whose delay changed.

use core::fmt;
use std::collections::{BTreeMap, VecDeque};

use hyperion_core::EventBuffer;

use crate::buffers::{BufRef, BufferPool, ResolvedMap};
use crate::delay::{AudioDelay, EventDelay};
use crate::model::{
    BusRole, ChannelMap, Connection, EdgeId, GraphModel, NodeId, NodeInfo, NodeKind, input_role,
    output_role,
};
use crate::plan::{
    AuxIn, EvLineKey, EvMix, Fade, GraphPlan, LatencyReport, LineKey, Mix, MixKey, MixSrc,
    NodeLatency, Push, RouteHistory, Span, Step, StepKind,
};

/// Compilation settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileOptions {
    /// Largest block the plan must process (buffer capacity).
    pub max_block: u32,
    /// Delay every graph output to the largest output latency (keeps outputs and stems
    /// sample-aligned with each other).
    pub align_outputs: bool,
    /// Cap of a single compensation delay in frames (legacy: 131 072).
    pub max_route_delay: u32,
    /// Budget for all delay lines together, in samples (frames × channels; legacy: 4 Mi).
    pub max_delay_samples: u64,
    /// Capacity of every event buffer (events per block per node).
    pub event_capacity: u32,
    /// Capacity of every delayed-event queue.
    pub event_delay_capacity: u32,
}

impl CompileOptions {
    /// Defaults with the given block capacity.
    pub fn new(max_block: u32) -> Self {
        Self {
            max_block,
            align_outputs: true,
            max_route_delay: 131_072,
            max_delay_samples: 4 * 1024 * 1024,
            event_capacity: 1024,
            event_delay_capacity: 4096,
        }
    }
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self::new(2048)
    }
}

/// Error from [`compile`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompileError {
    /// The connections contain a cycle through these nodes.
    Cycle(Vec<NodeId>),
    /// `max_block` is zero.
    ZeroBlock,
    /// The graph exceeds the plan's `u32` index space.
    TooLarge,
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cycle(nodes) => {
                f.write_str("feedback cycle through nodes")?;
                for n in nodes {
                    write!(f, " {n}")?;
                }
                Ok(())
            }
            Self::ZeroBlock => f.write_str("max_block must be > 0"),
            Self::TooLarge => f.write_str("graph too large"),
        }
    }
}

impl std::error::Error for CompileError {}

/// Rounds delay-line capacities up so small latency changes keep the same line shape (cheap
/// carry-over).
const LINE_GRANULE: usize = 1024;

fn u32_of(v: usize) -> Result<u32, CompileError> {
    u32::try_from(v).map_err(|_| CompileError::TooLarge)
}

fn sat_u32(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

fn span(start: usize, end: usize) -> Result<Span, CompileError> {
    Ok(Span {
        start: u32_of(start)?,
        len: u32_of(end - start)?,
    })
}

/// Bit set over dense node indices.
struct Bits(Vec<u64>);

impl Bits {
    fn new(n: usize) -> Self {
        Self(vec![0; n.div_ceil(64)])
    }
    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
    fn get(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }
    fn or(&mut self, other: &Bits) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= *b;
        }
    }
}

struct AudioEdge {
    id: EdgeId,
    from: usize,
    from_bus: u16,
    to: usize,
    to_bus: u16,
    gain: f32,
    map: ChannelMap,
    compensate: bool,
    /// Compensation delay (`in(to) - out(from)`, capped).
    natural: u64,
    /// Delay applied: `natural`, or 0 when uncompensated or out of budget.
    delay: u64,
}

struct EventEdge {
    from: usize,
    to: usize,
    /// How much earlier than the source's output the events leave it.
    early: u64,
    delay: u64,
}

/// Buffer under construction: its width and the steps reading its current value.
struct BufState {
    channels: u16,
    users: Vec<usize>,
}

fn resolve(map: ChannelMap, src: usize, dst: usize) -> ResolvedMap {
    let clamp = |v: usize| u16::try_from(v).unwrap_or(u16::MAX);
    match map {
        ChannelMap::Range { src, dst, count } => ResolvedMap::Range { src, dst, count },
        ChannelMap::Auto if src == dst => ResolvedMap::Identity(clamp(dst)),
        ChannelMap::Auto if src == 1 && dst > 1 => ResolvedMap::Broadcast(clamp(dst)),
        ChannelMap::Auto => ResolvedMap::Identity(clamp(src.min(dst))),
    }
}

fn bus_channels(info: &NodeInfo, bus: u16, input: bool) -> usize {
    let buses = if input {
        &info.spec.layout.inputs
    } else {
        &info.spec.layout.outputs
    };
    buses.get(usize::from(bus)).map_or(0, |b| b.channels())
}

fn width(v: usize) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

/// Compiles `model` into an executable plan. Allocates; never call on the audio thread.
///
/// For a plan that will replace a running plan of the same graph, prefer [`compile_after`]:
/// routes whose delay drops to 0 can then cross-fade too.
pub fn compile(model: &GraphModel, opts: &CompileOptions) -> Result<GraphPlan, CompileError> {
    compile_after(model, opts, &RouteHistory::new())
}

/// Like [`compile`] for a plan that will replace the plan `previous` was taken from
/// ([`GraphPlan::route_history`]): source buses that had delayed routes keep a history line
/// sized for the old delay, so [`Executor::swap_plan`](crate::Executor::swap_plan) /
/// [`adopt_history`](crate::Executor::adopt_history) cross-fade every route whose delay changed
/// instead of jumping. Allocates; never call on the audio thread.
pub fn compile_after(
    model: &GraphModel,
    opts: &CompileOptions,
    previous: &RouteHistory,
) -> Result<GraphPlan, CompileError> {
    if opts.max_block == 0 {
        return Err(CompileError::ZeroBlock);
    }
    let max_block = opts.max_block as usize;
    let nodes: Vec<(NodeId, &NodeInfo)> = model.nodes().collect();
    let n = nodes.len();
    let mut dense = vec![usize::MAX; model.slot_count()];
    for (i, (id, _)) in nodes.iter().enumerate() {
        dense[id.index()] = i;
    }

    // --- Connections and dependency graph ------------------------------------------------
    let mut audio_edges = Vec::new();
    let mut event_edges = Vec::new();
    let mut succ_sets: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut pred_sets: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (id, conn) in model.connections() {
        let (from, to) = (dense[conn.from().index()], dense[conn.to().index()]);
        if from == usize::MAX || to == usize::MAX {
            continue; // cannot happen: the model removes edges with their nodes
        }
        if !succ_sets[from].contains(&to) {
            succ_sets[from].push(to);
            pred_sets[to].push(from);
        }
        match *conn {
            Connection::Audio(a) => audio_edges.push(AudioEdge {
                id,
                from,
                from_bus: a.from_bus,
                to,
                to_bus: a.to_bus,
                gain: a.gain,
                map: a.channels,
                compensate: a.compensate,
                natural: 0,
                delay: 0,
            }),
            Connection::Event(e) => event_edges.push(EventEdge {
                from,
                to,
                early: u64::from(e.early),
                delay: 0,
            }),
        }
    }

    // --- Kahn ---------------------------------------------------------------------------
    let mut indeg: Vec<usize> = pred_sets.iter().map(Vec::len).collect();
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(v) = queue.pop_front() {
        order.push(v);
        for &s in &succ_sets[v] {
            indeg[s] -= 1;
            if indeg[s] == 0 {
                queue.push_back(s);
            }
        }
    }
    if order.len() != n {
        return Err(CompileError::Cycle(cycle_nodes(&nodes, &succ_sets, &indeg)));
    }
    let mut pos = vec![0usize; n];
    for (p, &v) in order.iter().enumerate() {
        pos[v] = p;
    }

    // --- Latency ------------------------------------------------------------------------
    let own_latency = |v: usize| -> u64 {
        match nodes[v].1.kind {
            NodeKind::Processor => u64::from(nodes[v].1.spec.latency),
            _ => 0,
        }
    };
    let is_output = |v: usize| {
        matches!(
            nodes[v].1.kind,
            NodeKind::AudioOutput { .. } | NodeKind::EventOutput { .. }
        )
    };
    let mut in_lat = vec![0u64; n];
    let mut out_lat = vec![0u64; n];
    for &v in &order {
        in_lat[v] = pred_sets[v].iter().map(|&p| out_lat[p]).max().unwrap_or(0);
        out_lat[v] = in_lat[v] + own_latency(v);
    }
    let outputs: Vec<usize> = (0..n).filter(|&v| is_output(v)).collect();
    let total = if outputs.is_empty() {
        out_lat.iter().copied().max().unwrap_or(0)
    } else {
        let g = outputs.iter().map(|&v| in_lat[v]).max().unwrap_or(0);
        if opts.align_outputs {
            for &v in &outputs {
                in_lat[v] = g;
                out_lat[v] = g;
            }
        }
        g
    };
    let mut limited = false;
    let max_route = u64::from(opts.max_route_delay);
    for e in &mut audio_edges {
        e.natural = in_lat[e.to] - out_lat[e.from];
        if e.natural > max_route {
            e.natural = max_route;
            limited = true;
        }
        e.delay = if e.compensate { e.natural } else { 0 };
    }
    for e in &mut event_edges {
        e.delay = in_lat[e.to] - out_lat[e.from] + e.early;
        if e.delay > max_route {
            e.delay = max_route;
            limited = true;
        }
    }

    // --- Delay lines (one per delayed source bus) ----------------------------------------
    // Lines are sorted by key (source node id, bus) so plan swaps can match them with a merge
    // walk; the budget is also spent in that deterministic order.
    // Need per source bus: the longest delay to read (applied, uncompensated natural, or the
    // previous plan's delay for cross-fades).
    let mut line_need: BTreeMap<(NodeId, u16), (usize, u64)> = BTreeMap::new();
    let mut line_delay: BTreeMap<(NodeId, u16), u64> = BTreeMap::new();
    for e in &audio_edges {
        let need = e.delay.max(e.natural);
        if need > 0 {
            let entry = line_need
                .entry((nodes[e.from].0, e.from_bus))
                .or_insert((e.from, 0));
            entry.1 = entry.1.max(need);
        }
        if e.delay > 0 {
            let d = line_delay.entry((nodes[e.from].0, e.from_bus)).or_insert(0);
            *d = (*d).max(e.delay);
        }
    }
    for &(key, old) in &previous.lines {
        let Some(&v) = dense.get(key.node.index()) else {
            continue;
        };
        if v == usize::MAX || nodes[v].0 != key.node {
            continue;
        }
        // Only buses that still feed some route.
        if !audio_edges
            .iter()
            .any(|e| e.from == v && e.from_bus == key.bus)
        {
            continue;
        }
        let entry = line_need.entry((key.node, key.bus)).or_insert((v, 0));
        entry.1 = entry.1.max(u64::from(old).min(max_route));
    }
    let mut lines = Vec::new();
    let mut line_keys = Vec::new();
    let mut line_delays = Vec::new();
    let mut line_index: BTreeMap<(usize, u16), u32> = BTreeMap::new();
    let mut budget = opts.max_delay_samples;
    for (&(node, bus), &(v, need)) in &line_need {
        let src_pos = pos[v];
        let channels = bus_channels(nodes[v].1, bus, false);
        let need = usize::try_from(need).map_err(|_| CompileError::TooLarge)?;
        let cap = (need + max_block).next_multiple_of(LINE_GRANULE);
        let cost = (cap * channels) as u64;
        if cost > budget {
            limited = true;
            continue; // these routes stay uncompensated (flagged)
        }
        budget -= cost;
        line_index.insert((src_pos, bus), u32_of(lines.len())?);
        lines.push(AudioDelay::new(channels, cap));
        line_keys.push(LineKey {
            node: nodes[v].0,
            bus,
        });
        line_delays.push(sat_u32(line_delay.get(&(node, bus)).copied().unwrap_or(0)));
    }
    for e in &mut audio_edges {
        if e.delay > 0 && !line_index.contains_key(&(pos[e.from], e.from_bus)) {
            e.delay = 0;
        }
    }
    // Consumer-side summing order.
    audio_edges.sort_by_key(|e| (nodes[e.from].0, e.from_bus, e.id));

    // --- Readers of every value (direct, undelayed) -------------------------------------
    // Value = (dense node, output bus).
    let mut readers: BTreeMap<(usize, u16), Vec<usize>> = BTreeMap::new();
    for e in &audio_edges {
        if e.delay == 0 {
            let r = readers.entry((e.from, e.from_bus)).or_default();
            if !r.contains(&e.to) {
                r.push(e.to);
            }
        }
    }

    // --- Ancestors (parallel-safe reuse) -------------------------------------------------
    let mut anc: Vec<Bits> = Vec::with_capacity(n);
    anc.resize_with(n, || Bits::new(n));
    for &v in &order {
        let mut acc = Bits::new(n);
        for &p in &pred_sets[v] {
            acc.or(&anc[p]);
            acc.set(p);
        }
        anc[v] = acc;
    }

    // --- Buffer assignment ----------------------------------------------------------------
    let mut bufs: Vec<BufState> = Vec::new();
    let mut value_buf: BTreeMap<(usize, u16), BufRef> = BTreeMap::new();
    let alloc = |bufs: &mut Vec<BufState>,
                 v: usize,
                 channels: usize,
                 users: Vec<usize>|
     -> Result<BufRef, CompileError> {
        let channels = width(channels);
        let best = bufs
            .iter()
            .enumerate()
            .filter(|(_, b)| b.channels >= channels && b.users.iter().all(|&u| anc[v].get(u)))
            .min_by_key(|(i, b)| (b.channels, *i))
            .map(|(i, _)| i);
        let index = match best {
            Some(i) => {
                bufs[i].users = users;
                i
            }
            None => {
                bufs.push(BufState { channels, users });
                bufs.len() - 1
            }
        };
        Ok(BufRef {
            buf: u32_of(index)?,
            channels,
        })
    };
    let readers_of = |v: usize, bus: u16| -> Vec<usize> {
        let mut r = readers.get(&(v, bus)).cloned().unwrap_or_default();
        r.push(v);
        r
    };

    // Per-step results gathered in topological order.
    let mut steps: Vec<Step> = Vec::with_capacity(n);
    let mut mixes: Vec<Mix> = Vec::new();
    let mut mix_keys: Vec<(MixKey, EdgeId, u32)> = Vec::new();
    let mut aux_ins: Vec<AuxIn> = Vec::new();
    let mut aux_outs: Vec<BufRef> = Vec::new();
    let mut pushes: Vec<Push> = Vec::new();
    let mut ev_mixes: Vec<EvMix> = Vec::new();
    let mut succs: Vec<u32> = Vec::new();
    let mut ev_bufs: Vec<EventBuffer> = Vec::new();
    let mut ev_lines: Vec<EventDelay> = Vec::new();
    let mut ev_line_keys: Vec<EvLineKey> = Vec::new();
    let mut ev_out_of: Vec<Option<u32>> = vec![None; n];

    let emits = |v: usize| event_edges.iter().any(|e| e.from == v);
    let event_capacity = opts.event_capacity as usize;

    for (step_pos, &v) in order.iter().enumerate() {
        let (id, info) = nodes[v];
        let layout = &info.spec.layout;
        let incoming = |bus_role: BusRole| {
            audio_edges.iter().filter(move |e| {
                e.to == v && input_role(layout, usize::from(e.to_bus)) == Some(bus_role)
            })
        };
        // Emits one `Mix` per contribution; returns the span.
        let push_mixes = |mixes: &mut Vec<Mix>,
                          keys: &mut Vec<(MixKey, EdgeId, u32)>,
                          edges: &mut dyn Iterator<Item = &AudioEdge>,
                          dst_channels: usize,
                          value_buf: &BTreeMap<(usize, u16), BufRef>|
         -> Result<Span, CompileError> {
            let start = mixes.len();
            for e in edges {
                keys.push((
                    MixKey {
                        from: nodes[e.from].0,
                        from_bus: e.from_bus,
                        to: id,
                        to_bus: e.to_bus,
                        ord: 0,
                    },
                    e.id,
                    u32_of(mixes.len())?,
                ));
                let src_channels = bus_channels(nodes[e.from].1, e.from_bus, false);
                let src = if e.delay > 0 {
                    let line = line_index
                        .get(&(pos[e.from], e.from_bus))
                        .copied()
                        .ok_or(CompileError::TooLarge)?;
                    MixSrc::Delay {
                        line,
                        frames: sat_u32(e.delay),
                    }
                } else {
                    let buf = value_buf
                        .get(&(e.from, e.from_bus))
                        .copied()
                        .ok_or(CompileError::TooLarge)?;
                    MixSrc::Buffer(BufRef {
                        buf: buf.buf,
                        channels: width(src_channels),
                    })
                };
                mixes.push(Mix {
                    src,
                    gain: e.gain,
                    map: resolve(e.map, src_channels, dst_channels),
                    line: line_index.get(&(pos[e.from], e.from_bus)).copied(),
                });
            }
            span(start, mixes.len())
        };

        let mut step = Step {
            node: id,
            kind: StepKind::Processor,
            main: None,
            main_in_channels: 0,
            main_out_channels: 0,
            inplace: false,
            main_mixes: Span::default(),
            aux_in: Span::default(),
            aux_out: Span::default(),
            ev_in: None,
            ev_mixes: Span::default(),
            ev_out: None,
            pushes: Span::default(),
            succs: Span::default(),
            indegree: u32_of(pred_sets[v].len())?,
            sanitize: info.spec.sanitize,
        };

        match info.kind {
            NodeKind::Processor => {
                let main_channels = layout.main_channels();
                let main_in = layout.main_input().map_or(0, |b| b.channels());
                let main_out = layout.main_output().map_or(0, |b| b.channels());
                step.main_in_channels = width(main_in);
                step.main_out_channels = width(main_out);
                let main_edges: Vec<&AudioEdge> = incoming(BusRole::Main).collect();
                if main_channels > 0 {
                    // In-place candidate: one unity, undelayed, same-width main input whose value
                    // has no other reader.
                    let inplace_src = match main_edges.as_slice() {
                        [e] if e.delay == 0
                            && !line_index.contains_key(&(pos[e.from], e.from_bus))
                            && crate::buffers::is_unity(e.gain)
                            && e.map == ChannelMap::Auto
                            && bus_channels(nodes[e.from].1, e.from_bus, false) == main_in
                            && readers.get(&(e.from, e.from_bus)).map(Vec::len) == Some(1) =>
                        {
                            value_buf.get(&(e.from, e.from_bus)).copied().filter(|b| {
                                usize::from(bufs[b.buf as usize].channels) >= main_channels
                            })
                        }
                        _ => None,
                    };
                    let main_users = if main_out > 0 {
                        readers_of(v, 0)
                    } else {
                        vec![v]
                    };
                    let main = match inplace_src {
                        Some(b) => {
                            step.inplace = true;
                            bufs[b.buf as usize].users = main_users;
                            BufRef {
                                buf: b.buf,
                                channels: width(main_channels),
                            }
                        }
                        None => {
                            step.main_mixes = push_mixes(
                                &mut mixes,
                                &mut mix_keys,
                                &mut main_edges.iter().copied(),
                                main_in,
                                &value_buf,
                            )?;
                            alloc(&mut bufs, v, main_channels, main_users)?
                        }
                    };
                    step.main = Some(main);
                    if main_out > 0 {
                        value_buf.insert((v, 0), main);
                    }
                }
                // Auxiliary inputs.
                let aux_start = aux_ins.len();
                for (k, bus) in layout.aux_inputs().iter().enumerate() {
                    let mut edges = incoming(BusRole::Aux(k));
                    let m = push_mixes(
                        &mut mixes,
                        &mut mix_keys,
                        &mut edges,
                        bus.channels(),
                        &value_buf,
                    )?;
                    let buf = alloc(&mut bufs, v, bus.channels(), vec![v])?;
                    aux_ins.push(AuxIn { buf, mixes: m });
                }
                step.aux_in = span(aux_start, aux_ins.len())?;
                // Auxiliary outputs.
                let out_start = aux_outs.len();
                let first_aux_bus = usize::from(layout.main_output().is_some());
                for (k, bus) in layout.aux_outputs().iter().enumerate() {
                    let bus_index =
                        u16::try_from(first_aux_bus + k).map_err(|_| CompileError::TooLarge)?;
                    debug_assert_eq!(
                        output_role(layout, usize::from(bus_index)),
                        Some(BusRole::Aux(k))
                    );
                    let buf = alloc(&mut bufs, v, bus.channels(), readers_of(v, bus_index))?;
                    value_buf.insert((v, bus_index), buf);
                    aux_outs.push(buf);
                }
                step.aux_out = span(out_start, aux_outs.len())?;
            }
            NodeKind::AudioInput { port } => {
                let channels = bus_channels(info, 0, false);
                step.kind = StepKind::AudioInput { port };
                if channels > 0 {
                    let buf = alloc(&mut bufs, v, channels, readers_of(v, 0))?;
                    value_buf.insert((v, 0), buf);
                    step.main = Some(buf);
                    step.main_out_channels = width(channels);
                }
            }
            NodeKind::AudioOutput { port } => {
                let channels = bus_channels(info, 0, true);
                step.kind = StepKind::AudioOutput {
                    port,
                    channels: width(channels),
                };
                step.main_in_channels = width(channels);
                let mut edges = incoming(BusRole::Main);
                step.main_mixes =
                    push_mixes(&mut mixes, &mut mix_keys, &mut edges, channels, &value_buf)?;
            }
            NodeKind::EventInput { port } => step.kind = StepKind::EventInput { port },
            NodeKind::EventOutput { port } => step.kind = StepKind::EventOutput { port },
        }

        // Events in.
        if info.kind.accepts_events() {
            let mut incoming_ev: Vec<&EventEdge> =
                event_edges.iter().filter(|e| e.to == v).collect();
            incoming_ev.sort_by_key(|e| nodes[e.from].0);
            if !incoming_ev.is_empty() {
                let start = ev_mixes.len();
                for e in incoming_ev {
                    let src = ev_out_of[e.from].ok_or(CompileError::TooLarge)?;
                    let delay = if e.delay > 0 {
                        let line = u32_of(ev_lines.len())?;
                        ev_lines.push(EventDelay::new(opts.event_delay_capacity as usize));
                        ev_line_keys.push(EvLineKey {
                            from: nodes[e.from].0,
                            to: id,
                        });
                        Some((line, sat_u32(e.delay)))
                    } else {
                        None
                    };
                    ev_mixes.push(EvMix { src, delay });
                }
                step.ev_mixes = span(start, ev_mixes.len())?;
                if info.kind == NodeKind::Processor {
                    step.ev_in = Some(u32_of(ev_bufs.len())?);
                    ev_bufs.push(EventBuffer::with_capacity(event_capacity));
                }
            }
        }
        // Events out.
        if info.kind.emits_events() && emits(v) {
            let index = u32_of(ev_bufs.len())?;
            ev_bufs.push(EventBuffer::with_capacity(event_capacity));
            ev_out_of[v] = Some(index);
            step.ev_out = Some(index);
        }

        // Delay-line pushes for this step's output buses.
        let push_start = pushes.len();
        for (&(src_pos, bus), &line) in line_index.range((step_pos, 0)..=(step_pos, u16::MAX)) {
            debug_assert_eq!(src_pos, step_pos);
            let channels = bus_channels(info, bus, false);
            let src = value_buf
                .get(&(v, bus))
                .copied()
                .ok_or(CompileError::TooLarge)?;
            pushes.push(Push {
                line,
                src: BufRef {
                    buf: src.buf,
                    channels: width(channels),
                },
            });
        }
        step.pushes = span(push_start, pushes.len())?;

        // Successors (as topological positions, sorted).
        let succ_start = succs.len();
        let mut s: Vec<u32> = succ_sets[v]
            .iter()
            .map(|&w| u32_of(pos[w]))
            .collect::<Result<_, _>>()?;
        s.sort_unstable();
        succs.extend(s);
        step.succs = span(succ_start, succs.len())?;

        steps.push(step);
    }

    // Sort event delay queues by key (merge-walk carry-over on plan swaps) and remap users.
    let mut perm: Vec<usize> = (0..ev_lines.len()).collect();
    perm.sort_by_key(|&i| ev_line_keys[i]);
    let mut new_index = vec![0u32; perm.len()];
    for (new, &old) in perm.iter().enumerate() {
        new_index[old] = u32_of(new)?;
    }
    for m in &mut ev_mixes {
        if let Some((line, _)) = &mut m.delay {
            *line = new_index[*line as usize];
        }
    }
    let ev_line_keys: Vec<EvLineKey> = perm.iter().map(|&i| ev_line_keys[i]).collect();
    let mut ev_lines: Vec<Option<EventDelay>> = ev_lines.into_iter().map(Some).collect();
    let ev_lines: Vec<EventDelay> = perm.iter().filter_map(|&i| ev_lines[i].take()).collect();

    let mut roots: Vec<u32> = steps
        .iter()
        .enumerate()
        .filter(|(_, s)| s.indegree == 0)
        .map(|(i, _)| u32_of(i))
        .collect::<Result<_, _>>()?;
    // Parallelism estimates (I/O steps are cheap, only processor steps count):
    // - width: processor steps per longest-path level (most threads one level can use);
    // - parallelism: average parallelism = processor steps / processor steps on the critical
    //   path, rounded up. With that many participants a greedy schedule finishes within twice
    //   the critical path (Brent's bound), so more threads mostly spin.
    let mut level = vec![0usize; steps.len()];
    let mut depth = vec![0u32; steps.len()];
    let mut per_level: Vec<u32> = Vec::new();
    let mut processors = 0u32;
    let mut critical = 0u32;
    for (i, step) in steps.iter().enumerate() {
        let l = level[i];
        if per_level.len() <= l {
            per_level.resize(l + 1, 0);
        }
        let mut d = depth[i];
        if step.kind == StepKind::Processor {
            per_level[l] += 1;
            processors += 1;
            d += 1;
        }
        critical = critical.max(d);
        for &s in &succs[step.succs.range()] {
            level[s as usize] = level[s as usize].max(l + 1);
            depth[s as usize] = depth[s as usize].max(d);
        }
    }
    let width = per_level.iter().copied().max().unwrap_or(0);
    let parallelism = processors.div_ceil(critical.max(1));
    // Critical path first: rank every step by its bottom level (its own cost plus the costliest
    // chain of successors down to a sink) and keep roots and successor lists in descending rank.
    // The parallel scheduler starts roots in that order and continues on the same thread with
    // the first successor that becomes ready, so the longest chains start earliest. Ordering
    // never changes results (fixed summing order, `run_step`), only which ready step goes first.
    let rank = bottom_levels(&steps, &succs, model);
    let by_rank = |a: &u32, b: &u32| rank[*b as usize].cmp(&rank[*a as usize]).then(a.cmp(b));
    roots.sort_by(by_rank);
    for step in &steps {
        if let Some(list) = succs.get_mut(step.succs.range()) {
            list.sort_by(by_rank);
        }
    }
    let critical_ns = roots.first().map_or(0, |&r| rank[r as usize]);
    // Route identities: identical routes are told apart by their order (connection id).
    mix_keys.sort_by_key(|&(k, id, _)| (k, id));
    let mut mix_keys_sorted: Vec<(MixKey, u32)> = Vec::with_capacity(mix_keys.len());
    for (k, _, index) in mix_keys {
        let mut key = k;
        if let Some((prev, _)) = mix_keys_sorted.last()
            && (prev.from, prev.from_bus, prev.to, prev.to_bus)
                == (key.from, key.from_bus, key.to, key.to_bus)
        {
            key.ord = prev.ord + 1;
        }
        mix_keys_sorted.push((key, index));
    }
    let fades = (0..mixes.len())
        .map(|_| core::cell::UnsafeCell::new(Fade::default()))
        .collect();
    let sched = crate::parallel::Sched::new(steps.len());
    let timing = crate::profile::NodeTimings::new(steps.iter().map(|s| s.node));
    let buffer_widths: Vec<u16> = bufs.iter().map(|b| b.channels).collect();

    let report = LatencyReport {
        total: sat_u32(total),
        limited,
        nodes: (0..n)
            .map(|v| NodeLatency {
                id: nodes[v].0,
                input: sat_u32(in_lat[v]),
                output: sat_u32(out_lat[v]),
            })
            .collect(),
    };

    Ok(GraphPlan {
        steps: steps.into_boxed_slice(),
        mixes: mixes.into_boxed_slice(),
        aux_ins: aux_ins.into_boxed_slice(),
        aux_outs: aux_outs.into_boxed_slice(),
        pushes: pushes.into_boxed_slice(),
        ev_mixes: ev_mixes.into_boxed_slice(),
        succs: succs.into_boxed_slice(),
        roots: roots.into_boxed_slice(),
        buffers: BufferPool::new(&buffer_widths, max_block),
        lines: lines.into_iter().map(core::cell::UnsafeCell::new).collect(),
        line_keys: line_keys.into_boxed_slice(),
        line_delays: line_delays.into_boxed_slice(),
        fades,
        mix_keys: mix_keys_sorted.into_boxed_slice(),
        ev_bufs: ev_bufs
            .into_iter()
            .map(core::cell::UnsafeCell::new)
            .collect(),
        ev_lines: ev_lines
            .into_iter()
            .map(core::cell::UnsafeCell::new)
            .collect(),
        ev_line_keys: ev_line_keys.into_boxed_slice(),
        sched,
        width,
        parallelism,
        critical_ns,
        max_block: opts.max_block,
        report,
        timing,
    })
}

/// Cost of a processor step without a hint ([`GraphModel::set_cost`]): 1 µs. Only the ratio
/// between costs matters to the scheduler.
pub const DEFAULT_COST_NS: u32 = 1_000;

/// Bottom level of every step (in topological order): its cost plus the largest bottom level of
/// its successors. Processor steps cost their hint ([`GraphModel::set_cost`]) or
/// [`DEFAULT_COST_NS`]; I/O steps cost nothing.
fn bottom_levels(steps: &[Step], succs: &[u32], model: &GraphModel) -> Vec<u64> {
    let mut rank = vec![0u64; steps.len()];
    for i in (0..steps.len()).rev() {
        let step = &steps[i];
        let own = if step.kind == StepKind::Processor {
            match model.cost(step.node) {
                Some(c) if c > 0 => u64::from(c),
                _ => u64::from(DEFAULT_COST_NS),
            }
        } else {
            0
        };
        let below = succs
            .get(step.succs.range())
            .unwrap_or(&[])
            .iter()
            .map(|&s| rank.get(s as usize).copied().unwrap_or(0))
            .max()
            .unwrap_or(0);
        rank[i] = own.saturating_add(below);
    }
    rank
}

/// Nodes that lie on a cycle: remove (in reverse) every node that cannot reach the cycle
/// remainder; what is left with remaining in- and out-degree is cyclic.
fn cycle_nodes(nodes: &[(NodeId, &NodeInfo)], succ: &[Vec<usize>], indeg: &[usize]) -> Vec<NodeId> {
    let n = nodes.len();
    let mut alive: Vec<bool> = indeg.iter().map(|&d| d > 0).collect();
    let mut outdeg: Vec<usize> = (0..n)
        .map(|v| succ[v].iter().filter(|&&w| alive[w]).count())
        .collect();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (v, ws) in succ.iter().enumerate() {
        for &w in ws {
            preds[w].push(v);
        }
    }
    let mut queue: VecDeque<usize> = (0..n).filter(|&v| alive[v] && outdeg[v] == 0).collect();
    while let Some(v) = queue.pop_front() {
        alive[v] = false;
        for &p in &preds[v] {
            if alive[p] {
                outdeg[p] -= 1;
                if outdeg[p] == 0 {
                    queue.push_back(p);
                }
            }
        }
    }
    (0..n).filter(|&v| alive[v]).map(|v| nodes[v].0).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::model::{AudioConnection, NodeSpec};
    use hyperion_core::BusLayout;

    fn fx(m: &mut GraphModel, latency: u32) -> NodeId {
        m.add_node(NodeSpec::new("fx", BusLayout::stereo_effect()).with_latency(latency))
            .unwrap()
    }

    #[test]
    fn cycles_are_rejected_with_their_nodes() {
        let mut m = GraphModel::new();
        let a = fx(&mut m, 0);
        let b = fx(&mut m, 0);
        let c = fx(&mut m, 0);
        let d = fx(&mut m, 0);
        m.connect(AudioConnection::main(a, b)).unwrap();
        m.connect(AudioConnection::main(b, c)).unwrap();
        m.connect(AudioConnection::main(c, b).to_bus(0).from_bus(0).gain(0.5))
            .unwrap();
        m.connect(AudioConnection::main(c, d)).unwrap();
        match compile(&m, &CompileOptions::new(64)) {
            Err(CompileError::Cycle(nodes)) => assert_eq!(nodes, vec![b, c]),
            other => panic!("expected cycle, got {other:?}"),
        }
    }

    #[test]
    fn chain_runs_in_place_in_one_buffer() {
        let mut m = GraphModel::new();
        let input = m.add_audio_input(0, 2).unwrap();
        let out = m.add_audio_output(0, 2).unwrap();
        let mut prev = input;
        for _ in 0..10 {
            let n = fx(&mut m, 0);
            m.connect(AudioConnection::main(prev, n)).unwrap();
            prev = n;
        }
        m.connect(AudioConnection::main(prev, out)).unwrap();
        let plan = compile(&m, &CompileOptions::new(64)).unwrap();
        assert_eq!(plan.stats().buffers, 1);
        assert!(
            plan.steps
                .iter()
                .filter(|s| s.kind == StepKind::Processor)
                .all(|s| s.inplace)
        );
    }

    #[test]
    fn diamond_gets_one_delay_line_at_the_merge() {
        let mut m = GraphModel::new();
        let input = m.add_audio_input(0, 2).unwrap();
        let fast = fx(&mut m, 0);
        let slow = fx(&mut m, 100);
        let sum = fx(&mut m, 0);
        let out = m.add_audio_output(0, 2).unwrap();
        m.connect(AudioConnection::main(input, fast)).unwrap();
        m.connect(AudioConnection::main(input, slow)).unwrap();
        m.connect(AudioConnection::main(fast, sum)).unwrap();
        m.connect(AudioConnection::main(slow, sum)).unwrap();
        m.connect(AudioConnection::main(sum, out)).unwrap();
        let plan = compile(&m, &CompileOptions::new(64)).unwrap();
        assert_eq!(plan.total_latency(), 100);
        assert_eq!(plan.stats().delay_lines, 1);
        assert_eq!(plan.line_keys[0].node, fast);
        let l = plan.latency().node(sum).unwrap();
        assert_eq!((l.input, l.output), (100, 100));
    }

    #[test]
    fn independent_branches_never_share_buffers() {
        // a and b are not ordered: their buffers must differ even though serial order would let
        // b reuse a's buffer after a's last reader.
        let mut m = GraphModel::new();
        let a = fx(&mut m, 0);
        let a2 = fx(&mut m, 0);
        let b = fx(&mut m, 0);
        let b2 = fx(&mut m, 0);
        m.connect(AudioConnection::main(a, a2)).unwrap();
        m.connect(AudioConnection::main(b, b2)).unwrap();
        let plan = compile(&m, &CompileOptions::new(64)).unwrap();
        let buf_of = |id: NodeId| {
            plan.steps
                .iter()
                .find(|s| s.node == id)
                .and_then(|s| s.main)
                .unwrap()
                .buf
        };
        assert_ne!(buf_of(a2), buf_of(b2));
        assert_ne!(buf_of(a), buf_of(b));
    }

    #[test]
    fn delay_budget_limits_and_flags() {
        let mut m = GraphModel::new();
        let input = m.add_audio_input(0, 2).unwrap();
        let fast = fx(&mut m, 0);
        let slow = fx(&mut m, 200_000);
        let out = m.add_audio_output(0, 2).unwrap();
        m.connect(AudioConnection::main(input, fast)).unwrap();
        m.connect(AudioConnection::main(input, slow)).unwrap();
        m.connect(AudioConnection::main(fast, out)).unwrap();
        m.connect(AudioConnection::main(slow, out)).unwrap();
        let plan = compile(&m, &CompileOptions::new(64)).unwrap();
        assert!(plan.latency().limited);
        assert_eq!(plan.total_latency(), 200_000);
    }

    /// Nodes of the roots in the order the scheduler queues them.
    fn root_nodes(p: &GraphPlan) -> Vec<NodeId> {
        p.roots.iter().map(|&r| p.steps[r as usize].node).collect()
    }

    /// Successor nodes of `node`'s step in the order the scheduler releases them.
    fn succ_nodes(p: &GraphPlan, node: NodeId) -> Vec<NodeId> {
        let st = p.steps.iter().find(|st| st.node == node).unwrap();
        p.succs[st.succs.range()]
            .iter()
            .map(|&i| p.steps[i as usize].node)
            .collect()
    }

    #[test]
    fn roots_start_with_the_costliest_chain() {
        let mut m = GraphModel::new();
        let out = m.add_audio_output(0, 2).unwrap();
        // Short chain a -> out, long chain b -> c -> d -> out.
        let a = fx(&mut m, 0);
        let b = fx(&mut m, 0);
        let c = fx(&mut m, 0);
        let d = fx(&mut m, 0);
        for (x, y) in [(a, out), (b, c), (c, d), (d, out)] {
            m.connect(AudioConnection::main(x, y)).unwrap();
        }
        let p = compile(&m, &CompileOptions::new(64)).unwrap();
        assert_eq!(root_nodes(&p), vec![b, a]);
        assert_eq!(p.stats().critical_path_ns, 3 * u64::from(DEFAULT_COST_NS));
        // A measured cost makes the short chain the critical one.
        m.set_cost(a, 10_000).unwrap();
        let p = compile(&m, &CompileOptions::new(64)).unwrap();
        assert_eq!(root_nodes(&p), vec![a, b]);
        assert_eq!(p.stats().critical_path_ns, 10_000);
    }

    #[test]
    fn successors_are_released_costliest_first() {
        let mut m = GraphModel::new();
        let out = m.add_audio_output(0, 2).unwrap();
        let s = fx(&mut m, 0);
        let x = fx(&mut m, 0);
        let y = fx(&mut m, 0);
        for (a, b) in [(s, x), (s, y), (x, out), (y, out)] {
            m.connect(AudioConnection::main(a, b)).unwrap();
        }
        // Equal cost: topological order.
        let p = compile(&m, &CompileOptions::new(64)).unwrap();
        assert_eq!(succ_nodes(&p, s), vec![x, y]);
        m.set_cost(y, 5_000).unwrap();
        let p = compile(&m, &CompileOptions::new(64)).unwrap();
        assert_eq!(succ_nodes(&p, s), vec![y, x]);
        assert_eq!(
            p.stats().critical_path_ns,
            u64::from(DEFAULT_COST_NS) + 5_000
        );
    }

    #[test]
    fn cost_hints_belong_to_the_node() {
        let mut m = GraphModel::new();
        let a = fx(&mut m, 0);
        assert_eq!(m.cost(a), Some(0));
        assert!(m.set_cost(a, 500).unwrap());
        assert!(!m.set_cost(a, 500).unwrap());
        assert_eq!(m.cost(a), Some(500));
        m.remove_node(a).unwrap();
        assert!(m.set_cost(a, 1).is_err());
        assert_eq!(m.cost(a), None);
        // The reused slot starts without a hint.
        let b = fx(&mut m, 0);
        assert_eq!(m.cost(b), Some(0));
    }
}
