//! The session as a `hyperion-graph` graph: one node per track, routes as connections.
//!
//! * Every track is one processor node ([`TrackProcessor`]) with a stereo main input (audio
//!   routes, summed by the graph), a stereo sidechain input (bus 1), a stereo main output
//!   (post-fader) and a stereo pre-fader output (bus 1). The node's reported latency is the sum
//!   of its active inserts' latencies, so the graph compensates plug-in delay between tracks
//!   (delay lines only where paths of different latency merge) and can run independent tracks
//!   on several threads.
//! * A route is a connection with the route gain. The graph has one gain per connection, so a
//!   panned route (and a second route between the same two buses) goes through a small
//!   [`RoutePan`] node that applies the legacy per-channel route gain.
//! * A pattern with connections to the rest of the session has a node of its own in front of
//!   every track that plays it, and a node per channel others hear ([`cross`](super::cross)).
//! * The master's main output feeds graph output 0; stem and freeze renders rebuild the
//!   connections ([`PlanGraph::build_target`]).
//!
//! Node ids are stable per [`TrackId`] across compiles ([`GraphState`], kept by the
//! [`SessionCompiler`](super::SessionCompiler)): the graph keys its delay lines by source node,
//! so compensated audio in flight survives a plan swap.

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::sync::Arc;

use hyperion_rt::AtomicF32;

use hyperion_core::{
    BusInfo, BusLayout, ChannelLayout, PrepareInfo, ProcessContext, ProcessStatus, Processor,
    ProcessorError,
};
use hyperion_graph::{
    AudioConnection, CompileOptions, EdgeId, GraphModel, GraphPlan, LatencyReport, MAX_AUX_BUSES,
    NodeId, NodeSpec, RouteHistory, compile, compile_after,
};

use super::aux_tap::{AuxTapNode, TapCell};
use super::cell::ExclusiveCell;
use super::cross::CrossPlan;
use super::{MAX_ROUTE_GAIN, MeterBank, MidiRoute, TrackUnit};
use crate::automation::{AutomationLane, Fill, LaneCursor, fill_sample_beats};
use crate::mixer::law::route_channel_gain;
use crate::pattern::PatternLoop;
use crate::session::{InsertId, RouteKind, SendPoint, TrackId};
use crate::tempo::TempoMap;
use crate::transport::Segment;

/// Main bus (input and output) of a track node.
const BUS_MAIN: u16 = 0;
/// Sidechain input / pre-fader output of a track node.
const BUS_AUX: u16 = 1;
// The track's own key bus and every insert's fit the node.
const _: () = assert!(crate::session::MAX_INSERT_KEYS < MAX_AUX_BUSES);

const FLAG_ROLLING: u32 = 1;
const FLAG_DISCONTINUITY: u32 = 2;
const FLAG_LOCATE: u32 = 4;

/// The transport segment being processed, as the track nodes see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegmentView {
    /// Timeline sample of the first frame (rolling) or the frozen playhead.
    pub(crate) start: i64,
    /// The timeline is rolling.
    pub(crate) rolling: bool,
    /// The timeline does not continue from the previous rolling segment.
    pub(crate) discontinuity: bool,
    /// The discontinuity is a locate (not a loop wrap): processors are reset.
    pub(crate) locate: bool,
}

/// What every track node of one plan shares: the current segment (written by the engine before
/// the graph runs, read by the nodes on any thread), the solo state and the plan's immutable
/// compile-time data.
pub(crate) struct PlanShared {
    start: AtomicI64,
    flags: AtomicU32,
    any_solo: AtomicBool,
    /// Song mode: the arrangement's clips play ([`PlayMode`](crate::transport::PlayMode)).
    song: AtomicBool,
    /// The user drags the playhead: MIDI clips start no notes.
    scrubbing: AtomicBool,
    /// Pattern mode: the active pattern, its cursor at the segment start and its selection
    /// loop (`f64` bits; NaN start: no loop), written by the engine before each segment.
    pattern: AtomicU32,
    pattern_cursor: AtomicI64,
    pattern_loop: [AtomicU64; 2],
    /// The tempo map the plan was compiled with (clip positions, automation, patterns).
    pub(crate) tempo: TempoMap,
    pub(crate) meters: Arc<MeterBank>,
    /// Live send levels ([`TrackChange::SendGain`](super::TrackChange::SendGain)): one cell
    /// per source and destination of the plan's live sends, NaN until a live change sets it
    /// (each route then plays its own stored gain).
    send_gain_keys: Box<[(TrackId, TrackId)]>,
    send_gains: Box<[AtomicF32]>,
    /// The level a send's automation write pass plays, per live send: written by the source
    /// track's lane writer before its routes run, NaN outside a pass (the route plays its lane
    /// or live level then).
    send_writes: Box<[AtomicF32]>,
    /// Which tracks are heard (mute and solo) in the current segment, by index; empty in a plan
    /// without [`cross`](super::cross) connections.
    heard: Box<[AtomicBool]>,
}

impl PlanShared {
    pub(crate) fn new(tempo: TempoMap, meters: Arc<MeterBank>, any_solo: bool) -> Self {
        Self {
            start: AtomicI64::new(0),
            flags: AtomicU32::new(0),
            any_solo: AtomicBool::new(any_solo),
            song: AtomicBool::new(true),
            scrubbing: AtomicBool::new(false),
            pattern: AtomicU32::new(0),
            pattern_cursor: AtomicI64::new(0),
            pattern_loop: [
                AtomicU64::new(f64::NAN.to_bits()),
                AtomicU64::new(f64::NAN.to_bits()),
            ],
            tempo,
            meters,
            send_gain_keys: Box::default(),
            send_gains: Box::default(),
            send_writes: Box::default(),
            heard: Box::default(),
        }
    }

    /// The shared state with a [`heard`](Self::heard) flag for each of `tracks` tracks.
    /// Allocates.
    pub(crate) fn with_heard(mut self, tracks: usize) -> Self {
        self.heard = (0..tracks).map(|_| AtomicBool::new(true)).collect();
        self
    }

    /// The plan keeps track of which tracks are heard. Real-time safe.
    pub(crate) fn keeps_heard(&self) -> bool {
        !self.heard.is_empty()
    }

    /// Publishes whether track `index` is heard in the segment about to run. Real-time safe.
    pub(crate) fn set_heard(&self, index: usize, heard: bool) {
        if let Some(flag) = self.heard.get(index) {
            flag.store(heard, Ordering::Relaxed);
        }
    }

    /// Track `index` is heard in the current segment. Real-time safe.
    pub(crate) fn heard(&self, index: usize) -> bool {
        self.heard
            .get(index)
            .is_none_or(|flag| flag.load(Ordering::Relaxed))
    }

    /// The shared state with a live level cell for each of `keys` (source, destination).
    /// Allocates.
    pub(crate) fn with_live_sends(mut self, keys: Vec<(TrackId, TrackId)>) -> Self {
        self.send_gains = keys.iter().map(|_| AtomicF32::new(f32::NAN)).collect();
        self.send_writes = keys.iter().map(|_| AtomicF32::new(f32::NAN)).collect();
        self.send_gain_keys = keys.into_boxed_slice();
        self
    }

    /// Sets the live level of the send from `source` to `destination` (clamped to
    /// `±MAX_ROUTE_GAIN`). `false` when the plan has no live send there or `gain` is not
    /// finite. Real-time safe: a search over the plan's live sends and one atomic store.
    pub(crate) fn set_send_gain(&self, source: TrackId, destination: TrackId, gain: f32) -> bool {
        if !gain.is_finite() {
            return false;
        }
        let Some(index) = self
            .send_gain_keys
            .iter()
            .position(|k| *k == (source, destination))
        else {
            return false;
        };
        self.send_gains.get(index).is_some_and(|cell| {
            cell.store(
                gain.clamp(-MAX_ROUTE_GAIN, MAX_ROUTE_GAIN),
                Ordering::Relaxed,
            );
            true
        })
    }

    /// The live level of live send `index`; `None` until a live change set it. Real-time
    /// safe.
    pub(crate) fn send_gain(&self, index: usize) -> Option<f32> {
        let gain = self.send_gains.get(index)?.load(Ordering::Relaxed);
        (!gain.is_nan()).then_some(gain)
    }

    /// Live send `index` plays `level` (a write pass), or what it plays outside a pass
    /// (`None`). Real-time safe: one atomic store.
    pub(crate) fn set_send_write(&self, index: usize, level: Option<f32>) {
        if let Some(cell) = self.send_writes.get(index) {
            let level = level.map_or(f32::NAN, |l| {
                if l.is_finite() {
                    l.clamp(-MAX_ROUTE_GAIN, MAX_ROUTE_GAIN)
                } else {
                    0.0
                }
            });
            cell.store(level, Ordering::Relaxed);
        }
    }

    /// The level of live send `index`'s write pass; `None` outside one. Real-time safe.
    fn send_write(&self, index: usize) -> Option<f32> {
        let level = self.send_writes.get(index)?.load(Ordering::Relaxed);
        (!level.is_nan()).then_some(level)
    }

    /// Publishes the segment the graph is about to process. Real-time safe.
    pub(crate) fn set_segment(&self, segment: &Segment) {
        let mut flags = 0;
        if segment.is_rolling() {
            flags |= FLAG_ROLLING;
        }
        if segment.discontinuity {
            flags |= FLAG_DISCONTINUITY;
        }
        if segment.discontinuity && !segment.looped {
            flags |= FLAG_LOCATE;
        }
        self.start.store(segment.start, Ordering::Relaxed);
        self.flags.store(flags, Ordering::Release);
    }

    /// The segment being processed. Real-time safe.
    pub(crate) fn segment(&self) -> SegmentView {
        let flags = self.flags.load(Ordering::Acquire);
        SegmentView {
            start: self.start.load(Ordering::Relaxed),
            rolling: flags & FLAG_ROLLING != 0,
            discontinuity: flags & FLAG_DISCONTINUITY != 0,
            locate: flags & FLAG_LOCATE != 0,
        }
    }

    pub(crate) fn set_any_solo(&self, any: bool) {
        self.any_solo.store(any, Ordering::Relaxed);
    }

    pub(crate) fn any_solo(&self) -> bool {
        self.any_solo.load(Ordering::Relaxed)
    }

    /// Sets Song (`true`) or Pattern mode. Real-time safe.
    pub(crate) fn set_song(&self, song: bool) {
        self.song.store(song, Ordering::Relaxed);
    }

    /// Song mode: the arrangement's clips play. Real-time safe.
    pub(crate) fn song(&self) -> bool {
        self.song.load(Ordering::Relaxed)
    }

    /// Sets whether the user drags the playhead. Real-time safe.
    pub(crate) fn set_scrubbing(&self, scrubbing: bool) {
        self.scrubbing.store(scrubbing, Ordering::Relaxed);
    }

    /// The user drags the playhead: MIDI clips start no notes. Real-time safe.
    pub(crate) fn scrubbing(&self) -> bool {
        self.scrubbing.load(Ordering::Relaxed)
    }

    /// Publishes what Pattern mode plays in the segment about to run. Real-time safe.
    pub(crate) fn set_pattern(&self, position: PatternPosition) {
        self.pattern
            .store(u32::from(position.pattern), Ordering::Relaxed);
        self.pattern_cursor
            .store(position.cursor, Ordering::Relaxed);
        let (start, end) = position
            .loop_range
            .map_or((f64::NAN, f64::NAN), |l| (l.start_beats, l.end_beats));
        self.pattern_loop[0].store(start.to_bits(), Ordering::Relaxed);
        self.pattern_loop[1].store(end.to_bits(), Ordering::Relaxed);
    }

    /// What Pattern mode plays in the current segment. Real-time safe.
    pub(crate) fn pattern(&self) -> PatternPosition {
        let start = f64::from_bits(self.pattern_loop[0].load(Ordering::Relaxed));
        let end = f64::from_bits(self.pattern_loop[1].load(Ordering::Relaxed));
        PatternPosition {
            pattern: u8::try_from(self.pattern.load(Ordering::Relaxed)).unwrap_or(0),
            cursor: self.pattern_cursor.load(Ordering::Relaxed),
            loop_range: (!start.is_nan()).then_some(PatternLoop {
                start_beats: start,
                end_beats: end,
            }),
        }
    }
}

/// What Pattern mode plays in one segment ([`PlanShared::set_pattern`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PatternPosition {
    /// The active pattern.
    pub(crate) pattern: u8,
    /// Its cursor at the segment start (samples from the pattern start).
    pub(crate) cursor: i64,
    /// Its selection loop.
    pub(crate) loop_range: Option<PatternLoop>,
}

/// Graph node of one track: runs the track's [`TrackUnit`].
pub(crate) struct TrackProcessor {
    cell: Arc<ExclusiveCell<TrackUnit>>,
    shared: Arc<PlanShared>,
}

impl TrackProcessor {
    pub(crate) fn new(cell: Arc<ExclusiveCell<TrackUnit>>, shared: Arc<PlanShared>) -> Self {
        Self { cell, shared }
    }
}

impl Processor for TrackProcessor {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        match self.cell.try_borrow() {
            Some(mut unit) => unit.process(ctx, &self.shared),
            // The plan is editing this track (never while the graph runs): play silence.
            None => {
                ctx.main.clear();
                for out in ctx.aux_outputs.iter_mut() {
                    out.clear();
                }
            }
        }
        ProcessStatus::Continue
    }
}

/// Applies the legacy per-channel gain of a panned route (see [`route_channel_gain`]), and the
/// level of an automated send.
struct RoutePan {
    gain: f32,
    pan: f32,
    /// The send's level lane: replaces `gain` (and the live level) while it has points.
    auto: Option<Box<SendAutomation>>,
    /// The send's live level cell in [`PlanShared`]: replaces `gain` once a live change set
    /// it.
    live: Option<(usize, Arc<PlanShared>)>,
    /// The level the last block ended on; a new level ramps from it over one block.
    current: f32,
}

/// What an automated send plays in one block.
enum SendGain {
    /// One level for the whole block.
    Constant(f32),
    /// A level per frame, in [`SendAutomation::values`].
    PerFrame,
}

/// The level lane of a send, read on the timeline the route node hears.
struct SendAutomation {
    lane: AutomationLane,
    cursor: LaneCursor,
    /// Beat of every frame of the block, and the lane's value there (`max_block` long).
    beats: Vec<f64>,
    values: Vec<f32>,
    shared: Arc<PlanShared>,
    /// Latency of the signal arriving at this node: the node reads the lane that much earlier
    /// on the timeline, like a track reads its own automation (updated with the plan's
    /// latency report).
    offset: Arc<AtomicI64>,
    /// Index of the send in the meter bank's send levels.
    send: usize,
}

impl SendAutomation {
    /// Fills the lane over the next `frames` frames. Real-time safe.
    fn fill(&mut self, frames: usize) -> Option<SendGain> {
        let n = frames.min(self.beats.len());
        let (Some(beats), Some(values)) = (self.beats.get_mut(..n), self.values.get_mut(..n))
        else {
            return None;
        };
        let segment = self.shared.segment();
        let start = segment
            .start
            .saturating_sub(self.offset.load(Ordering::Relaxed));
        let tempo = &self.shared.tempo;
        if segment.rolling {
            fill_sample_beats(tempo, start, beats);
        } else {
            beats.fill(tempo.samples_to_beats(start));
        }
        let level = |v: f32| {
            if v.is_finite() {
                v.clamp(-MAX_ROUTE_GAIN, MAX_ROUTE_GAIN)
            } else {
                0.0
            }
        };
        let (gain, last) = match self.lane.fill(beats, &mut self.cursor, values) {
            Fill::Empty => return None,
            Fill::Constant(v) => (SendGain::Constant(level(v)), level(v)),
            Fill::Varying => {
                for v in values.iter_mut() {
                    *v = level(*v);
                }
                (SendGain::PerFrame, values.last().copied().unwrap_or(0.0))
            }
        };
        self.shared.meters.set_send_level(self.send, last);
        Some(gain)
    }
}

impl Processor for RoutePan {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.main.frames().min(ctx.frames as usize);
        // A write pass of the source track plays the control's level, not the lane.
        let written = self
            .live
            .as_ref()
            .and_then(|(index, shared)| shared.send_write(*index));
        let automated = match self.auto.as_deref_mut() {
            Some(auto) if written.is_none() => auto.fill(frames),
            _ => None,
        };
        match (automated, self.auto.as_deref()) {
            (Some(SendGain::PerFrame), Some(auto)) => {
                let last = auto.values.last().copied().unwrap_or(0.0);
                for (ch, samples) in ctx.main.channels_mut().enumerate() {
                    let side = route_channel_gain(1.0, self.pan, ch);
                    for (i, s) in samples.iter_mut().enumerate() {
                        *s *= auto.values.get(i).copied().unwrap_or(last) * side;
                    }
                }
                // What plays after the lane (a write pass) ramps from here.
                if let Some(level) = frames.checked_sub(1).and_then(|i| auto.values.get(i)) {
                    self.current = *level;
                }
            }
            (Some(SendGain::Constant(level)), _) => {
                for (ch, samples) in ctx.main.channels_mut().enumerate() {
                    let gain = route_channel_gain(level, self.pan, ch);
                    for s in samples.iter_mut() {
                        *s *= gain;
                    }
                }
                self.current = level;
            }
            _ => {
                let level = written.unwrap_or_else(|| {
                    self.live
                        .as_ref()
                        .and_then(|(index, shared)| shared.send_gain(*index))
                        .unwrap_or(self.gain)
                });
                let from = self.current;
                if level.to_bits() == from.to_bits() || frames == 0 {
                    for (ch, samples) in ctx.main.channels_mut().enumerate() {
                        let gain = route_channel_gain(level, self.pan, ch);
                        for s in samples.iter_mut() {
                            *s *= gain;
                        }
                    }
                } else {
                    // A live change: linear over this block, no zipper.
                    #[allow(clippy::cast_precision_loss, reason = "a block length")]
                    let step = (level - from) / frames as f32;
                    for (ch, samples) in ctx.main.channels_mut().enumerate() {
                        let side = route_channel_gain(1.0, self.pan, ch);
                        for (i, s) in samples.iter_mut().take(frames).enumerate() {
                            #[allow(clippy::cast_precision_loss, reason = "a block frame")]
                            let g = from + step * (i + 1) as f32;
                            *s *= g * side;
                        }
                    }
                }
                self.current = level;
            }
        }
        ProcessStatus::Continue
    }
}

/// A send's level lane as the compiler hands it to the graph: the routes from `source` to
/// `destination` that point at it ([`ResolvedRoute::lane`]) play it.
#[derive(Debug, Clone)]
pub(crate) struct SendLane {
    pub(crate) source: TrackId,
    pub(crate) destination: TrackId,
    pub(crate) lane: AutomationLane,
}

/// A route node to instantiate.
struct PanSpec {
    node: NodeId,
    gain: f32,
    pan: f32,
    /// The send's lane and its index in the meter bank's send levels.
    lane: Option<(usize, AutomationLane)>,
    /// The send's live level cell (index into [`PlanShared`]'s live sends).
    live: Option<usize>,
}

/// A route resolved to node indices (tracks, then the nodes of [`CrossPlan`]), in session
/// order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ResolvedRoute {
    pub(crate) source: usize,
    pub(crate) destination: usize,
    pub(crate) kind: RouteKind,
    /// Key bus a sidechain route feeds ([`TrackDesc::key_bus`](crate::session::TrackDesc));
    /// 0 for audio.
    pub(crate) key_bus: usize,
    pub(crate) point: SendPoint,
    /// Route gain (sidechain averaging included).
    pub(crate) gain: f32,
    pub(crate) pan: f32,
    /// Plug-in delay compensation applies to this route (off for monitored tracks, live).
    pub(crate) compensate: bool,
    /// The send level lane this route plays (index into the build's send lanes).
    pub(crate) lane: Option<usize>,
    /// The live level cell this route plays (index into the build's live sends): every audio
    /// route to a track other than the master can change its level without a new plan.
    pub(crate) live: Option<usize>,
    /// The route is an auxiliary output tap: index of its buffer in the build's tap cells.
    pub(crate) aux_tap: Option<usize>,
}

/// Identity of a pan node across compiles: the route's endpoints, kind and tap point, and its
/// ordinal among the routes sharing them (for a tap: its point and key bus).
type PanKey = (NodeId, NodeId, u8, u8, u32);

/// The compiler's persistent graph: stable node ids per track (and per panned route) and the
/// latency every instantiated insert reported.
#[derive(Debug, Clone, Default)]
pub(crate) struct GraphState {
    model: GraphModel,
    tracks: BTreeMap<TrackId, NodeId>,
    /// Nodes of patterns that render apart from their track: track, pattern.
    parts: BTreeMap<(TrackId, u8), NodeId>,
    /// Nodes others hear a channel of those through: track, pattern, channel, for sends.
    channels: BTreeMap<(TrackId, u8, u8, bool), NodeId>,
    pans: BTreeMap<PanKey, NodeId>,
    output: Option<NodeId>,
    pub(crate) latencies: BTreeMap<InsertId, u32>,
    /// Route delays of the plan compiled last (the one the next plan replaces).
    history: RouteHistory,
    /// Tail every instantiated insert reported.
    pub(crate) tails: BTreeMap<InsertId, hyperion_core::Tail>,
}

/// One route of a compiled graph.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlanRoute {
    pub(crate) source: usize,
    pub(crate) destination: usize,
    pub(crate) kind: RouteKind,
    /// The connection leaving the source track; removing it removes the route.
    edge: EdgeId,
}

/// A compiled plan's graph description, kept to rebuild the connections for a render target.
pub(crate) struct PlanGraph {
    model: GraphModel,
    /// The nodes of the tracks, then those of the plan's [`CrossPlan`].
    nodes: Vec<NodeId>,
    output: NodeId,
    master: usize,
    master_edge: EdgeId,
    pub(crate) routes: Vec<PlanRoute>,
    options: CompileOptions,
}

/// A graph built for a session.
pub(crate) struct BuiltGraph {
    pub(crate) plan: GraphPlan,
    pub(crate) graph: PlanGraph,
    /// Route nodes to instantiate: panned or automated routes.
    pans: Vec<PanSpec>,
    /// Tap nodes to instantiate.
    taps: Vec<(NodeId, TapCell)>,
}

impl BuiltGraph {
    /// The processors of the auxiliary output tap nodes, to put in the node store.
    pub(crate) fn tap_processors(&self) -> impl Iterator<Item = (NodeId, Box<dyn Processor>)> + '_ {
        self.taps.iter().map(|(id, cell)| {
            let processor: Box<dyn Processor> = Box::new(AuxTapNode {
                cell: Arc::clone(cell),
            });
            (*id, processor)
        })
    }

    /// The processors of the route nodes, to put in the node store. An automated send reads
    /// the plan's segment through `shared` and its lane in blocks of up to `max_frames`; its
    /// node and the latency cell it reads are added to `offsets`. Allocates.
    pub(crate) fn pan_processors(
        &self,
        shared: &Arc<PlanShared>,
        max_frames: usize,
        offsets: &mut Vec<(NodeId, Arc<AtomicI64>)>,
    ) -> Vec<(NodeId, Box<dyn Processor>)> {
        self.pans
            .iter()
            .map(|spec| {
                let auto = spec.lane.as_ref().map(|(send, lane)| {
                    let offset = Arc::new(AtomicI64::new(0));
                    offsets.push((spec.node, Arc::clone(&offset)));
                    Box::new(SendAutomation {
                        lane: lane.clone(),
                        cursor: LaneCursor::new(),
                        beats: vec![0.0; max_frames],
                        values: vec![0.0; max_frames],
                        shared: Arc::clone(shared),
                        offset,
                        send: *send,
                    })
                });
                let processor: Box<dyn Processor> = Box::new(RoutePan {
                    gain: spec.gain,
                    pan: spec.pan,
                    auto,
                    live: spec.live.map(|index| (index, Arc::clone(shared))),
                    current: spec.gain,
                });
                (spec.node, processor)
            })
            .collect()
    }
}

/// The buses of a track node: its input, its sidechain bus and `insert_keys` more of those for
/// inserts with a key of their own.
pub(super) fn track_layout(insert_keys: usize) -> BusLayout {
    let mut inputs = vec![BusInfo::main("Input", ChannelLayout::Stereo)];
    inputs.extend((0..=insert_keys).map(|_| BusInfo::aux("Sidechain", ChannelLayout::Stereo)));
    BusLayout {
        inputs,
        outputs: vec![
            BusInfo::main("Output", ChannelLayout::Stereo),
            BusInfo::aux("Pre-fader", ChannelLayout::Stereo),
        ],
    }
}

/// Kind code of an auxiliary output tap in a [`PanKey`] (route kinds use 0 and 1).
const TAP_CODE: u8 = 2;

const fn kind_code(kind: RouteKind) -> u8 {
    match kind {
        RouteKind::Audio => 0,
        RouteKind::Sidechain => 1,
    }
}

const fn point_code(point: SendPoint) -> u8 {
    match point {
        SendPoint::Pre => 0,
        SendPoint::Post => 1,
        SendPoint::Key => 2,
    }
}

/// `connection`, without delay compensation when the route asks for none.
fn compensation(connection: AudioConnection, compensate: bool) -> AudioConnection {
    if compensate {
        connection
    } else {
        connection.uncompensated()
    }
}

/// The buses of a pattern's own node: what its channels hear from outside comes in on the
/// auxiliary inputs.
fn part_layout(buses: usize) -> BusLayout {
    let mut inputs = vec![BusInfo::main("Input", ChannelLayout::Stereo)];
    inputs.extend((0..buses).map(|_| BusInfo::aux("Channel input", ChannelLayout::Stereo)));
    BusLayout {
        inputs,
        outputs: vec![BusInfo::main("Output", ChannelLayout::Stereo)],
    }
}

/// Drops the nodes of `known` that `used` no longer has and keeps `used`.
fn retain_nodes<K: Ord>(
    model: &mut GraphModel,
    known: &mut BTreeMap<K, NodeId>,
    used: BTreeMap<K, NodeId>,
) -> Result<(), String> {
    for (key, node) in known.iter() {
        if !used.contains_key(key) {
            model.remove_node(*node).map_err(text)?;
        }
    }
    *known = used;
    Ok(())
}

fn text(error: impl core::fmt::Display) -> String {
    error.to_string()
}

impl GraphState {
    /// Builds the graph of a session: `tracks` are `(id, latency, key buses of single inserts)`
    /// in session order, `cross` the nodes that follow them, `routes` the enabled routes in
    /// session order, `master` the master's index.
    ///
    /// The state only changes when the build succeeds.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal; the parts of one session graph"
    )]
    pub(crate) fn build(
        &mut self,
        tracks: &[(TrackId, u32, usize)],
        cross: &CrossPlan,
        routes: &[ResolvedRoute],
        midi_routes: &[MidiRoute],
        send_lanes: &[SendLane],
        tap_cells: &[TapCell],
        master: usize,
        max_block: u32,
    ) -> Result<BuiltGraph, String> {
        let mut next = self.clone();
        let built = next.rebuild(
            tracks,
            cross,
            routes,
            midi_routes,
            send_lanes,
            tap_cells,
            master,
            max_block,
        )?;
        *self = next;
        Ok(built)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal; the parts of one session graph"
    )]
    fn rebuild(
        &mut self,
        tracks: &[(TrackId, u32, usize)],
        cross: &CrossPlan,
        routes: &[ResolvedRoute],
        midi_routes: &[MidiRoute],
        send_lanes: &[SendLane],
        tap_cells: &[TapCell],
        master: usize,
        max_block: u32,
    ) -> Result<BuiltGraph, String> {
        // Tracks that left the session (their connections go with them).
        let gone: Vec<TrackId> = self
            .tracks
            .keys()
            .filter(|id| !tracks.iter().any(|(t, ..)| t == *id))
            .copied()
            .collect();
        for id in gone {
            if let Some(node) = self.tracks.remove(&id) {
                self.model.remove_node(node).map_err(text)?;
            }
        }
        // Every remaining connection: the routes are connected again below.
        let edges: Vec<EdgeId> = self.model.connections().map(|(id, _)| id).collect();
        for edge in edges {
            self.model.disconnect(edge).map_err(text)?;
        }

        let mut nodes = Vec::with_capacity(tracks.len());
        for &(id, latency, insert_keys) in tracks {
            // Also a key bus without sources is there: its insert hears silence.
            let layout = track_layout(insert_keys);
            let node = match self.tracks.get(&id) {
                Some(node) => {
                    self.model.set_layout(*node, layout).map_err(text)?;
                    *node
                }
                None => {
                    let spec = NodeSpec::new(format!("track {}", id.0), layout);
                    let node = self.model.add_node(spec).map_err(text)?;
                    self.tracks.insert(id, node);
                    node
                }
            };
            self.model.set_latency(node, latency).map_err(text)?;
            nodes.push(node);
        }
        let output = match self.output {
            Some(output) => output,
            None => {
                let output = self.model.add_audio_output(0, 2).map_err(text)?;
                self.output = Some(output);
                output
            }
        };

        self.add_cross(tracks, cross, &mut nodes)?;
        let mut taps: Vec<(NodeId, TapCell)> = Vec::new();
        for (i, tap) in cross.taps.iter().enumerate() {
            if let Some(node) = nodes.get(tracks.len() + cross.parts.len() + i) {
                taps.push((*node, Arc::clone(&tap.cell)));
            }
        }
        let node_of = |index: usize| {
            nodes
                .get(index)
                .copied()
                .ok_or_else(|| format!("route references track index {index}"))
        };
        // Cross-track MIDI: the sender's event output feeds the target's event input in the
        // same block (the graph orders the target behind the sender and delays the events by
        // the latency between them and by what the events leave the sender early).
        for route in midi_routes {
            self.model
                .connect_events_early(
                    node_of(route.source)?,
                    node_of(route.destination)?,
                    route.early,
                )
                .map_err(text)?;
        }
        let mut plan_routes = Vec::with_capacity(routes.len());
        let mut pans = Vec::new();
        let mut used_pans: BTreeMap<PanKey, NodeId> = BTreeMap::new();
        let mut direct: Vec<(usize, u16, usize, u16)> = Vec::new();
        for route in routes {
            let (from, to) = (node_of(route.source)?, node_of(route.destination)?);
            let from_bus = match route.point {
                // A key leaves through a tap node (`aux_tap`); the bus only orders it.
                SendPoint::Post | SendPoint::Key => BUS_MAIN,
                SendPoint::Pre => BUS_AUX,
            };
            let to_bus = match route.kind {
                RouteKind::Audio => BUS_MAIN,
                RouteKind::Sidechain => u16::try_from(route.key_bus)
                    .unwrap_or(u16::MAX)
                    .saturating_add(BUS_AUX),
            };
            let endpoints = (route.source, from_bus, route.destination, to_bus);
            // Exactly centred routes need no pan node, unless their level is automated or can
            // move live.
            #[allow(clippy::float_cmp, reason = "exactly centred")]
            let centred = route.pan == 0.0 && route.lane.is_none() && route.live.is_none();
            let edge = if let Some(tap) = route.aux_tap {
                // An auxiliary output tap or a key: a node that plays what the source track
                // published. Its input carries nothing; the connection orders it behind the
                // source and hands it the source's latency.
                let cell = tap_cells
                    .get(tap)
                    .ok_or_else(|| format!("tap buffer {tap} missing"))?;
                let key: PanKey = (
                    from,
                    to,
                    TAP_CODE,
                    kind_code(route.kind),
                    u32::from(point_code(route.point)) | u32::from(to_bus) << 8,
                );
                let node = match self.pans.get(&key) {
                    Some(node) => *node,
                    None => {
                        let spec = NodeSpec::new("aux output tap", BusLayout::stereo_effect());
                        self.model.add_node(spec).map_err(text)?
                    }
                };
                used_pans.insert(key, node);
                taps.push((node, Arc::clone(cell)));
                let edge = self
                    .model
                    .connect(AudioConnection::main(from, node).gain(0.0))
                    .map_err(text)?;
                self.model
                    .connect(
                        AudioConnection::main(node, to)
                            .to_bus(to_bus)
                            .gain(route.gain),
                    )
                    .map_err(text)?;
                edge
            } else if centred && !direct.contains(&endpoints) {
                direct.push(endpoints);
                self.model
                    .connect(compensation(
                        AudioConnection::main(from, to)
                            .from_bus(from_bus)
                            .to_bus(to_bus)
                            .gain(route.gain),
                        route.compensate,
                    ))
                    .map_err(text)?
            } else {
                let mut key: PanKey = (from, to, kind_code(route.kind), point_code(route.point), 0);
                while used_pans.contains_key(&key) {
                    key.4 += 1;
                }
                let node = match self.pans.get(&key) {
                    Some(node) => *node,
                    None => {
                        let spec = NodeSpec::new("route pan", BusLayout::stereo_effect());
                        self.model.add_node(spec).map_err(text)?
                    }
                };
                used_pans.insert(key, node);
                pans.push(PanSpec {
                    node,
                    gain: route.gain,
                    pan: route.pan,
                    lane: route
                        .lane
                        .and_then(|i| send_lanes.get(i).map(|s| (i, s.lane.clone()))),
                    live: route.live,
                });
                let edge = self
                    .model
                    .connect(compensation(
                        AudioConnection::main(from, node).from_bus(from_bus),
                        route.compensate,
                    ))
                    .map_err(text)?;
                self.model
                    .connect(compensation(
                        AudioConnection::main(node, to).to_bus(to_bus),
                        route.compensate,
                    ))
                    .map_err(text)?;
                edge
            };
            plan_routes.push(PlanRoute {
                source: route.source,
                destination: route.destination,
                kind: route.kind,
                edge,
            });
        }
        // Pan nodes of routes that are gone.
        retain_nodes(&mut self.model, &mut self.pans, used_pans)?;

        let master_edge = self
            .model
            .connect(AudioConnection::main(node_of(master)?, output))
            .map_err(text)?;
        let options = CompileOptions::new(max_block.max(1));
        // Routes whose delay changed since the last plan cross-fade when the plans swap.
        let plan = compile_after(&self.model, &options, &self.history).map_err(text)?;
        self.history = plan.route_history();
        Ok(BuiltGraph {
            plan,
            graph: PlanGraph {
                model: self.model.clone(),
                nodes,
                output,
                master,
                master_edge,
                routes: plan_routes,
                options,
            },
            pans,
            taps,
        })
    }

    /// The nodes of `cross`, connected to each other and to their tracks: a part feeds the
    /// input of its track and orders its taps; the parts of one track run one after another.
    fn add_cross(
        &mut self,
        tracks: &[(TrackId, u32, usize)],
        cross: &CrossPlan,
        nodes: &mut Vec<NodeId>,
    ) -> Result<(), String> {
        let owner = |part: usize| {
            cross
                .parts
                .get(part)
                .and_then(|p| Some((tracks.get(p.host)?.0, p.pattern)))
                .ok_or_else(|| format!("pattern node {part} has no track"))
        };
        let mut used = BTreeMap::new();
        for (i, part) in cross.parts.iter().enumerate() {
            let key = owner(i)?;
            let layout = part_layout(part.buses);
            let node = if let Some(node) = self.parts.get(&key) {
                self.model.set_layout(*node, layout).map_err(text)?;
                *node
            } else {
                let spec = NodeSpec::new(format!("pattern {} of {}", key.1, key.0.0), layout);
                self.model.add_node(spec).map_err(text)?
            };
            used.insert(key, node);
            nodes.push(node);
        }
        retain_nodes(&mut self.model, &mut self.parts, used)?;
        let mut used = BTreeMap::new();
        for tap in &cross.taps {
            let (track, pattern) = owner(tap.part)?;
            let key = (track, pattern, tap.channel, tap.gated);
            let node = if let Some(node) = self.channels.get(&key) {
                *node
            } else {
                let spec = NodeSpec::new("pattern channel tap", BusLayout::stereo_effect());
                self.model.add_node(spec).map_err(text)?
            };
            used.insert(key, node);
            nodes.push(node);
        }
        retain_nodes(&mut self.model, &mut self.channels, used)?;
        for (from, to) in cross.links() {
            let (Some(&source), Some(&destination)) = (nodes.get(from), nodes.get(to)) else {
                return Err(format!("pattern link {from} to {to} has no node"));
            };
            // A tap plays what the part published; its input only orders it.
            let gain = if to < tracks.len() { 1.0 } else { 0.0 };
            self.model
                .connect(AudioConnection::main(source, destination).gain(gain))
                .map_err(text)?;
        }
        for &(from, to) in &cross.serial {
            let (Some(&source), Some(&destination)) = (nodes.get(from), nodes.get(to)) else {
                return Err(format!("pattern order {from} to {to} has no node"));
            };
            self.model
                .connect(
                    AudioConnection::main(source, destination)
                        .gain(0.0)
                        .uncompensated(),
                )
                .map_err(text)?;
        }
        Ok(())
    }
}

/// Where a render target taps a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TapPoint {
    Pre,
    Post,
}

impl PlanGraph {
    /// Node `index` (the tracks, then the nodes of the plan's [`CrossPlan`]).
    pub(crate) fn node(&self, index: usize) -> Option<NodeId> {
        self.nodes.get(index).copied()
    }

    /// Slot capacity a node store needs for this graph.
    pub(crate) fn slot_count(&self) -> usize {
        self.model.slot_count()
    }

    /// Compiles the graph of a render target: audio routes leaving a track that is not in
    /// `audible` are removed (sidechains stay), except between two tracks in `keys` (the
    /// tracks that only feed a key heard by the target: a key bus keeps its feeders), and
    /// `tap` (track index, point) feeds the output instead of the master. `None`/`None` is
    /// the full mix.
    pub(crate) fn build_target(
        &self,
        audible: Option<(&[bool], &[bool])>,
        tap: Option<(usize, TapPoint)>,
    ) -> Result<GraphPlan, String> {
        let mut model = self.model.clone();
        if let Some((audible, keys)) = audible {
            let is = |set: &[bool], t: usize| set.get(t).copied().unwrap_or(false);
            for route in &self.routes {
                let heard = is(audible, route.source)
                    || (is(keys, route.source) && is(keys, route.destination));
                if route.kind == RouteKind::Audio && !heard {
                    model.disconnect(route.edge).map_err(text)?;
                }
            }
        }
        if let Some((index, point)) = tap {
            let node = self
                .node(index)
                .ok_or_else(|| format!("render target track index {index}"))?;
            let bus = match point {
                TapPoint::Post => BUS_MAIN,
                TapPoint::Pre => BUS_AUX,
            };
            let on_master = index == self.master && point == TapPoint::Post;
            if !on_master {
                model.disconnect(self.master_edge).map_err(text)?;
                model
                    .connect(AudioConnection::main(node, self.output).from_bus(bus))
                    .map_err(text)?;
            }
        }
        compile(&model, &self.options).map_err(text)
    }

    /// Latency of the signal arriving at graph node `node` in `report` (after alignment).
    pub(crate) fn node_input_latency(report: &LatencyReport, node: NodeId) -> u32 {
        report.node(node).map_or(0, |latency| latency.input)
    }

    /// Latency at the output of track `index` in `report` (its input plus its own latency).
    pub(crate) fn output_latency(&self, report: &LatencyReport, index: usize) -> u32 {
        self.node(index)
            .and_then(|node| report.node(node))
            .map_or(0, |latency| latency.output)
    }

    /// Latency of the signal arriving at track `index` in `report` (after alignment).
    pub(crate) fn input_latency(&self, report: &LatencyReport, index: usize) -> u32 {
        self.node(index)
            .and_then(|node| report.node(node))
            .map_or(0, |latency| latency.input)
    }
}
