//! Keys and sends that cross the pattern mixers and the track mixer
//! ([`SessionDesc::cross_keys`], [`SessionDesc::cross_sends`]).
//!
//! A pattern is mixed inside the track that plays it, so nothing outside that track can hear
//! one of its channels in the same block, and it cannot hear anything that is ready later. A
//! pattern that takes part in a cross connection is therefore *linked*: on every track that
//! plays it (and on the track Pattern mode plays into) it renders in a graph node of its own,
//! its *part* ([`PatternPart`]), which runs in front of the track's node and hands its mix to
//! the track's input. The insert chains, consoles and lane instruments stay the track's; the
//! part borrows them while it runs, and the graph never runs two parts of one track, or a part
//! and its track, at the same time.
//!
//! * What a channel hears from outside arrives on an auxiliary input of the part, one per
//!   receiving channel, keyed slot and keyed console, aligned by the graph.
//! * What others hear of a channel leaves through a tap node behind the part
//!   ([`ChannelTap`]): keys take the channel as it is, sends take it behind mute, solo and dim
//!   of the track that plays the pattern.
//! * A send into a pattern channel is heard once although several tracks play the pattern:
//!   the parts share it out over time ([`SendShare`]).
//!
//! A session without cross connections has no part: nothing here runs.

use std::collections::BTreeMap;
use std::sync::Arc;

use hyperion_core::{
    AudioBuffer, AudioViewMut, Event, EventBuffer, PrepareInfo, ProcessContext, ProcessStatus,
    Processor, ProcessorError, TransportInfo,
};

use super::aux_tap::{TapCell, TapDelay, tap_cell};
use super::cell::ExclusiveCell;
use super::graph::{PatternPosition, PlanShared, ResolvedRoute, SegmentView};
use super::pattern_fx::{Outside, PatternInserts, Timeline};
use super::{MAX_ROUTE_GAIN, TRACK_EVENT_CAPACITY, TrackNode, TrackState, TrackUnit};
use crate::pattern::{
    LaneHost, MIXER_CHANNELS, PATTERN_COUNT, PatternClipRef, PatternPlayer, PatternSetSnapshot,
};
use crate::session::{
    InsertId, InsertKeyDesc, KeyTarget, MAX_INSERT_KEYS, MixPoint, RouteKind, SendPoint,
    SessionDesc, TrackId,
};
use crate::tempo::TempoMap;

/// Frames over which a send into a pattern channel opens in front of a clip and closes behind
/// it (1 ms at 48 kHz).
const SHARE_RAMP: i64 = 48;

/// Most auxiliary inputs of one part; connections past them are left out.
const MAX_PART_BUSES: usize = 63;

// ---- Compile time -------------------------------------------------------------------------

/// The node of one linked pattern on one track.
#[derive(Debug, Clone)]
pub(crate) struct PartNode {
    /// Index of the track that plays the pattern.
    pub(crate) host: usize,
    pub(crate) pattern: u8,
    /// Auxiliary inputs.
    pub(crate) buses: usize,
    /// `(channel, bus)` of the channels that take sends.
    receives: Vec<(u8, usize)>,
    /// The track only plays the pattern in Pattern mode.
    target_only: bool,
}

/// The node others hear one channel of a part through.
pub(crate) struct TapNode {
    /// Index into [`CrossPlan::parts`].
    pub(crate) part: usize,
    pub(crate) channel: u8,
    /// Behind mute, solo and dim of the track (a send), not in front of them (a key).
    pub(crate) gated: bool,
    pub(crate) cell: TapCell,
}

/// What a key goes into inside a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum KeyInput {
    /// A slot of a pattern chain.
    Slot(InsertId),
    /// The console compressor of a channel (pattern, channel).
    Console(u16, u8),
}

/// The resolved cross connections of a session. In the plan's node numbering the tracks come
/// first, then the parts, then the taps.
#[derive(Default)]
pub(crate) struct CrossPlan {
    tracks: usize,
    pub(crate) parts: Vec<PartNode>,
    pub(crate) taps: Vec<TapNode>,
    /// Parts of one track in the order they run (node indices): never at the same time.
    pub(crate) serial: Vec<(usize, usize)>,
    /// Routes into a pattern that only plays on a track in Pattern mode; one that would close
    /// a loop there is left out ([`CrossPlan::late_routes`]).
    late: Vec<ResolvedRoute>,
    /// `(bus, number of sources)` of the keys from outside, per track and input.
    keys: BTreeMap<(usize, KeyInput), (usize, u32)>,
    /// Key sources in the target's own pattern.
    inner: BTreeMap<KeyInput, Vec<u8>>,
    /// Where each linked pattern plays.
    hosts: BTreeMap<u8, Arc<[HostSpan]>>,
}

/// The plan the connections are resolved for.
pub(crate) struct Scene<'a> {
    /// The tracks by id, and the master.
    pub(crate) index: &'a BTreeMap<TrackId, usize>,
    pub(crate) master: usize,
    /// The track that plays the pattern in Pattern mode.
    pub(crate) pattern_target: Option<usize>,
    pub(crate) tempo: &'a TempoMap,
    /// Frames of the largest block.
    pub(crate) max_block: usize,
}

/// One end of a cross connection that exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Track(usize),
    Channel(u8, u8),
}

/// The session with a key bus for every insert a cross key names, `None` when it has them all.
pub(crate) fn with_key_buses(desc: &SessionDesc) -> Option<SessionDesc> {
    let missing: Vec<InsertId> = desc
        .cross_keys
        .iter()
        .filter_map(|key| match key.target {
            KeyTarget::Insert(id) => Some(id),
            _ => None,
        })
        .filter(|id| {
            desc.tracks.iter().any(|t| {
                t.inserts.iter().any(|i| i.id == *id)
                    && !t.insert_keys.iter().any(|k| k.insert == *id)
            })
        })
        .collect();
    if missing.is_empty() {
        return None;
    }
    let mut desc = desc.clone();
    for id in missing {
        if let Some(track) = desc
            .tracks
            .iter_mut()
            .find(|t| t.inserts.iter().any(|i| i.id == id))
            && track.insert_keys.len() < MAX_INSERT_KEYS
            && !track.insert_keys.iter().any(|k| k.insert == id)
        {
            track.insert_keys.push(InsertKeyDesc {
                insert: id,
                sources: Vec::new(),
            });
        }
    }
    Some(desc)
}

impl CrossPlan {
    /// Resolves the cross connections of `desc` and adds their routes to `routes` (and the
    /// pre-fader taps they need to `pre_taps`); shared key buses are averaged over all their
    /// sources again. Ends that do not exist are left out. Allocates.
    pub(crate) fn resolve(
        desc: &SessionDesc,
        scene: &Scene<'_>,
        routes: &mut Vec<ResolvedRoute>,
        pre_taps: &mut [bool],
    ) -> Self {
        let &Scene {
            index,
            master,
            pattern_target,
            tempo,
            max_block,
        } = scene;
        let mut plan = Self {
            tracks: desc.tracks.len(),
            ..Self::default()
        };
        let Some(set) = desc
            .patterns
            .as_deref()
            .filter(|_| !desc.cross_keys.is_empty() || !desc.cross_sends.is_empty())
        else {
            return plan;
        };
        let channel = |pattern: u16, channel: u8| {
            let known = set.pattern(usize::from(pattern)).is_some()
                && (1..MIXER_CHANNELS).contains(&usize::from(channel));
            u8::try_from(pattern).ok().filter(|_| known)
        };
        let end = |point: MixPoint| match point {
            MixPoint::Track(id) => index.get(&id).map(|&i| End::Track(i)),
            MixPoint::PatternChannel(at) => {
                channel(at.pattern, at.channel).map(|p| End::Channel(p, at.channel))
            }
        };

        // Keys, all sources of one target together; those inside one pattern apart.
        let mut keys: Vec<(KeyTarget, Vec<End>)> = Vec::new();
        for key in &desc.cross_keys {
            let Some(source) = end(key.source).filter(|s| *s != End::Track(master)) else {
                continue;
            };
            let inside = match key.target {
                KeyTarget::Track(_) | KeyTarget::Insert(_) => {
                    if matches!(source, End::Track(_)) {
                        continue;
                    }
                    None
                }
                KeyTarget::PatternInsert(id) => {
                    let Some(chain) = desc
                        .tracks
                        .iter()
                        .flat_map(|t| t.pattern_chains.iter())
                        .find(|c| c.inserts.iter().any(|i| i.id == id))
                    else {
                        continue;
                    };
                    Some((KeyInput::Slot(id), chain.pattern, chain.channel))
                }
                KeyTarget::PatternConsole(at) => Some((
                    KeyInput::Console(at.pattern, at.channel),
                    at.pattern,
                    at.channel,
                )),
            };
            if let (Some((input, pattern, target)), End::Channel(p, c)) = (inside, source)
                && u16::from(p) == pattern
            {
                let sources = plan.inner.entry(input).or_default();
                if c != target && !sources.contains(&c) {
                    sources.push(c);
                }
                continue;
            }
            match keys.iter_mut().find(|(target, _)| *target == key.target) {
                Some((_, sources)) if sources.contains(&source) => {}
                Some((_, sources)) => sources.push(source),
                None => keys.push((key.target, vec![source])),
            }
        }
        let sends: Vec<(End, End, &crate::session::CrossSendDesc)> = desc
            .cross_sends
            .iter()
            .filter(|s| s.enabled)
            .filter_map(|s| {
                let ends = (end(s.source)?, end(s.destination)?);
                let crosses = match ends {
                    (End::Track(source), End::Channel(..)) => source != master,
                    (End::Channel(..), End::Track(_)) => true,
                    (End::Channel(from, _), End::Channel(to, _)) => from != to,
                    (End::Track(_), End::Track(_)) => false,
                };
                crosses.then_some((ends.0, ends.1, s))
            })
            .collect();

        // The linked patterns and where they play.
        let mut linked = 0u64;
        let mut link = |end: End| {
            if let End::Channel(p, _) = end {
                linked |= 1u64 << p;
            }
        };
        for (target, sources) in &keys {
            sources.iter().copied().for_each(&mut link);
            let pattern = match target {
                KeyTarget::PatternConsole(at) => Some(at.pattern),
                KeyTarget::PatternInsert(id) => desc
                    .tracks
                    .iter()
                    .flat_map(|t| t.pattern_chains.iter())
                    .find(|c| c.inserts.iter().any(|i| i.id == *id))
                    .map(|c| c.pattern),
                _ => None,
            };
            if let Some(p) = pattern.and_then(|p| channel(p, 1)) {
                link(End::Channel(p, 1));
            }
        }
        for (source, destination, _) in &sends {
            link(*source);
            link(*destination);
        }
        for pattern in (0..PATTERN_COUNT).filter(|p| linked & (1u64 << p) != 0) {
            let pattern = u8::try_from(pattern).unwrap_or(0);
            let mut hosts = Vec::new();
            for (host, track) in desc.tracks.iter().enumerate() {
                let spans = if track.kind.is_source() {
                    clip_spans(&track.pattern_clips, pattern, tempo)
                } else {
                    Vec::new()
                };
                let target = pattern_target == Some(host);
                if spans.is_empty() && !target {
                    continue;
                }
                plan.parts.push(PartNode {
                    host,
                    pattern,
                    buses: 0,
                    receives: Vec::new(),
                    target_only: spans.is_empty(),
                });
                hosts.push(HostSpan { track: host, spans });
            }
            plan.hosts.insert(pattern, hosts.into());
        }

        // Keys into the tracks and into the patterns.
        for (target, sources) in &keys {
            match *target {
                KeyTarget::Track(_) | KeyTarget::Insert(_) => {
                    plan.key_track(desc, index, *target, sources, max_block, routes);
                }
                KeyTarget::PatternInsert(id) => {
                    let host = desc.tracks.iter().enumerate().find_map(|(t, track)| {
                        track
                            .pattern_chains
                            .iter()
                            .find(|c| !c.bypassed && c.inserts.iter().any(|i| i.id == id))
                            .map(|c| (t, c.pattern))
                    });
                    if let Some((host, pattern)) = host
                        && let Some(part) = plan.part_of(host, pattern)
                    {
                        plan.key_part(
                            part,
                            KeyInput::Slot(id),
                            SendPoint::Post,
                            sources,
                            max_block,
                            routes,
                        );
                    }
                }
                KeyTarget::PatternConsole(at) => {
                    for part in 0..plan.parts.len() {
                        let node = &plan.parts[part];
                        let has = u16::from(node.pattern) == at.pattern
                            && desc.tracks.get(node.host).is_some_and(|t| {
                                t.pattern_consoles
                                    .iter()
                                    .any(|c| c.pattern == at.pattern && c.channel == at.channel)
                            });
                        if has {
                            plan.key_part(
                                part,
                                KeyInput::Console(at.pattern, at.channel),
                                SendPoint::Key,
                                sources,
                                max_block,
                                routes,
                            );
                        }
                    }
                }
            }
        }

        for (source, destination, send) in sends {
            let gain = if send.gain.is_finite() {
                send.gain.clamp(-MAX_ROUTE_GAIN, MAX_ROUTE_GAIN)
            } else {
                0.0
            };
            let pan = if send.pan.is_finite() { send.pan } else { 0.0 };
            let point = match (source, send.point) {
                (End::Track(source), SendPoint::Pre) => {
                    if let Some(flag) = pre_taps.get_mut(source) {
                        *flag = true;
                    }
                    SendPoint::Pre
                }
                _ => SendPoint::Post,
            };
            match destination {
                End::Track(track) => {
                    for node in plan.sources(source, true, max_block) {
                        routes.push(route(node, track, RouteKind::Audio, 0, point, gain, pan));
                    }
                }
                End::Channel(pattern, channel) => {
                    for part in 0..plan.parts.len() {
                        if plan.parts[part].pattern != pattern {
                            continue;
                        }
                        let Some(bus) = plan.receive_bus(part, channel) else {
                            continue;
                        };
                        let to = plan.tracks + part;
                        for node in plan.sources(source, true, max_block) {
                            let made = route(node, to, RouteKind::Sidechain, bus, point, gain, pan);
                            plan.push(part, made, routes);
                        }
                    }
                }
            }
        }
        plan
    }

    /// Number of nodes: tracks, parts and taps.
    pub(crate) fn nodes(&self) -> usize {
        self.tracks + self.parts.len() + self.taps.len()
    }

    /// The track every node belongs to, by node index.
    pub(crate) fn owners(&self) -> Vec<usize> {
        (0..self.tracks)
            .chain(self.parts.iter().map(|p| p.host))
            .chain(
                self.taps
                    .iter()
                    .map(|t| self.parts.get(t.part).map_or(0, |p| p.host)),
            )
            .collect()
    }

    /// The connections of the parts to their tracks and taps, as node indices.
    pub(crate) fn links(&self) -> Vec<(usize, usize)> {
        let parts = self
            .parts
            .iter()
            .enumerate()
            .map(|(i, part)| (self.tracks + i, part.host));
        let first = self.tracks + self.parts.len();
        let taps = self
            .taps
            .iter()
            .enumerate()
            .map(|(i, tap)| (self.tracks + tap.part, first + i));
        parts.chain(taps).collect()
    }

    /// The routes that wait for a loop check ([`CrossPlan::late`]).
    pub(crate) fn late_routes(&mut self) -> Vec<ResolvedRoute> {
        core::mem::take(&mut self.late)
    }

    /// Puts the parts of each track into a row, in the order `order` (node indices) has them.
    pub(crate) fn run_in(&mut self, order: &[usize]) {
        let mut last: BTreeMap<usize, usize> = BTreeMap::new();
        for &node in order {
            let Some(part) = node
                .checked_sub(self.tracks)
                .and_then(|i| self.parts.get(i))
            else {
                continue;
            };
            if let Some(before) = last.insert(part.host, node) {
                self.serial.push((before, node));
            }
        }
    }

    /// The patterns that render in parts on track `host`, one bit each.
    pub(crate) fn linked_on(&self, host: usize) -> u64 {
        self.parts
            .iter()
            .filter(|p| p.host == host)
            .fold(0, |mask, p| mask | 1u64 << p.pattern)
    }

    /// The runtime parts of track `host`; `clips` are its clips that play. Allocates.
    pub(crate) fn runtime_parts(
        &self,
        host: usize,
        clips: &[PatternClipRef],
        sample_rate: f64,
        max_block: usize,
    ) -> Vec<PatternPart> {
        self.parts
            .iter()
            .enumerate()
            .filter(|(_, part)| part.host == host)
            .map(|(i, part)| {
                let mut player = Box::new(PatternPlayer::new(sample_rate, max_block));
                player.set_patterns_mask(1u64 << part.pattern);
                let mut taps: Vec<ChannelTap> = Vec::new();
                for tap in self.taps.iter().filter(|t| t.part == i) {
                    let at = taps.iter().position(|t| t.channel == tap.channel);
                    let at = at.unwrap_or_else(|| {
                        taps.push(ChannelTap::new(tap.channel, max_block));
                        taps.len() - 1
                    });
                    let cell = Some(Arc::clone(&tap.cell));
                    if tap.gated {
                        taps[at].gated = cell;
                    } else {
                        taps[at].open = cell;
                    }
                }
                let share = (!part.receives.is_empty())
                    .then(|| self.hosts.get(&part.pattern))
                    .flatten()
                    .and_then(|hosts| {
                        let me = hosts.iter().position(|h| h.track == host)?;
                        Some(SendShare::new(Arc::clone(hosts), me, max_block))
                    });
                PatternPart {
                    node: self.tracks + i,
                    pattern: part.pattern,
                    player,
                    clips: clips
                        .iter()
                        .filter(|c| c.pattern == part.pattern)
                        .copied()
                        .collect(),
                    offset_in: 0,
                    receives: part.receives.clone(),
                    tap_mask: taps.iter().fold(0, |mask, t| mask | 1u64 << t.channel),
                    taps,
                    share,
                    events: EventBuffer::with_capacity(TRACK_EVENT_CAPACITY),
                    pending: Vec::with_capacity(TRACK_EVENT_CAPACITY),
                    align: TapDelay::new(0),
                }
            })
            .collect()
    }

    /// The keys from outside that arrive at `input` on track `host`: bus and source count.
    pub(crate) fn key(&self, host: usize, input: KeyInput) -> Option<(usize, u32)> {
        self.keys.get(&(host, input)).copied()
    }

    /// The channels of its own pattern that key `input` besides what its chain names.
    pub(crate) fn inner_sources(&self, input: KeyInput) -> &[u8] {
        self.inner.get(&input).map_or(&[], Vec::as_slice)
    }

    fn part_of(&self, host: usize, pattern: u16) -> Option<usize> {
        self.parts
            .iter()
            .position(|p| p.host == host && u16::from(p.pattern) == pattern)
    }

    /// Adds a route into `part`, or keeps it for the loop check.
    fn push(&mut self, part: usize, route: ResolvedRoute, routes: &mut Vec<ResolvedRoute>) {
        if self.parts[part].target_only {
            self.late.push(route);
        } else {
            routes.push(route);
        }
    }

    /// The nodes that carry `source`: the track, or a tap of every part of the pattern.
    fn sources(&mut self, source: End, gated: bool, max_block: usize) -> Vec<usize> {
        let (pattern, channel) = match source {
            End::Track(track) => return vec![track],
            End::Channel(pattern, channel) => (pattern, channel),
        };
        let first = self.tracks + self.parts.len();
        let mut nodes = Vec::new();
        for part in 0..self.parts.len() {
            if self.parts[part].pattern != pattern {
                continue;
            }
            let known = self
                .taps
                .iter()
                .position(|t| t.part == part && t.channel == channel && t.gated == gated);
            let at = known.unwrap_or_else(|| {
                self.taps.push(TapNode {
                    part,
                    channel,
                    gated,
                    cell: tap_cell(max_block),
                });
                self.taps.len() - 1
            });
            nodes.push(first + at);
        }
        nodes
    }

    /// A free auxiliary input of `part`.
    fn free_bus(&mut self, part: usize) -> Option<usize> {
        let part = self.parts.get_mut(part)?;
        let bus = part.buses;
        if bus >= MAX_PART_BUSES {
            return None;
        }
        part.buses += 1;
        Some(bus)
    }

    /// The auxiliary input `channel` of `part` takes its sends from.
    fn receive_bus(&mut self, part: usize, channel: u8) -> Option<usize> {
        let known = self.parts.get(part)?.receives.iter();
        if let Some((_, bus)) = known.copied().find(|(c, _)| *c == channel) {
            return Some(bus);
        }
        let bus = self.free_bus(part)?;
        self.parts[part].receives.push((channel, bus));
        Some(bus)
    }

    /// Keys `input` of `part` from `sources`.
    fn key_part(
        &mut self,
        part: usize,
        input: KeyInput,
        point: SendPoint,
        sources: &[End],
        max_block: usize,
        routes: &mut Vec<ResolvedRoute>,
    ) {
        let Some(bus) = self.free_bus(part) else {
            return;
        };
        let to = self.tracks + part;
        let count = u32::try_from(sources.len()).unwrap_or(u32::MAX);
        self.keys
            .insert((self.parts[part].host, input), (bus, count));
        for &source in sources {
            let point = match source {
                End::Track(_) => point,
                End::Channel(..) => SendPoint::Post,
            };
            for node in self.sources(source, false, max_block) {
                let made = route(node, to, RouteKind::Sidechain, bus, point, 1.0, 0.0);
                self.push(part, made, routes);
            }
        }
    }

    /// Keys a track's shared key bus or one of its inserts from `sources`.
    fn key_track(
        &mut self,
        desc: &SessionDesc,
        index: &BTreeMap<TrackId, usize>,
        target: KeyTarget,
        sources: &[End],
        max_block: usize,
        routes: &mut Vec<ResolvedRoute>,
    ) {
        let at = match target {
            KeyTarget::Track(id) => index.get(&id).map(|&t| (t, 0)),
            KeyTarget::Insert(id) => desc.tracks.iter().enumerate().find_map(|(t, track)| {
                let insert = track.inserts.iter().find(|i| i.id == id)?;
                let bus = track.key_bus(id);
                (bus > 0 && !insert.layout.aux_inputs().is_empty()).then_some((t, bus))
            }),
            _ => None,
        };
        let Some((track, bus)) = at else {
            return;
        };
        // One average over what feeds the bus already and what joins.
        let shared = |r: &ResolvedRoute| {
            r.kind == RouteKind::Sidechain && r.destination == track && r.key_bus == bus
        };
        let before = routes.iter().filter(|r| shared(r)).count();
        let all = before + sources.len();
        #[allow(clippy::cast_precision_loss, reason = "source counts are tiny")]
        let (kept, share) = (before as f32 / all as f32, 1.0 / all as f32);
        for r in routes.iter_mut().filter(|r| shared(r)) {
            r.gain *= kept;
        }
        for &source in sources {
            for node in self.sources(source, false, max_block) {
                routes.push(route(
                    node,
                    track,
                    RouteKind::Sidechain,
                    bus,
                    SendPoint::Post,
                    share,
                    0.0,
                ));
            }
        }
    }
}

fn route(
    source: usize,
    destination: usize,
    kind: RouteKind,
    key_bus: usize,
    point: SendPoint,
    gain: f32,
    pan: f32,
) -> ResolvedRoute {
    ResolvedRoute {
        source,
        destination,
        kind,
        key_bus,
        point,
        gain,
        pan,
        compensate: true,
        aux_tap: None,
        lane: None,
        live: None,
    }
}

/// Where the unmuted clips of `pattern` play, in samples: sorted, overlapping and touching ones
/// as one.
fn clip_spans(clips: &[PatternClipRef], pattern: u8, tempo: &TempoMap) -> Vec<(i64, i64)> {
    let mut spans: Vec<(i64, i64)> = clips
        .iter()
        .filter(|c| !c.muted && c.pattern == pattern)
        .map(|c| {
            (
                tempo.beats_to_samples(c.start_beats),
                tempo.beats_to_samples(c.start_beats + c.length_beats),
            )
        })
        .filter(|(start, end)| end > start)
        .collect();
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(spans.len());
    for span in spans {
        match merged.last_mut() {
            Some(last) if span.0 <= last.1 => last.1 = last.1.max(span.1),
            _ => merged.push(span),
        }
    }
    merged
}

// ---- Run time -----------------------------------------------------------------------------

/// A linked pattern as it plays on one track (see the module docs).
pub(crate) struct PatternPart {
    /// The part's node index in the plan's graph.
    pub(crate) node: usize,
    pub(crate) pattern: u8,
    /// Plays this pattern only.
    pub(crate) player: Box<PatternPlayer>,
    /// The track's clips of the pattern, sorted by start.
    clips: Vec<PatternClipRef>,
    /// Latency of what arrives at the part, in frames: it reads the timeline that much earlier.
    pub(crate) offset_in: i64,
    /// `(channel, auxiliary input)` of the channels that take sends.
    receives: Vec<(u8, usize)>,
    taps: Vec<ChannelTap>,
    tap_mask: u64,
    /// How much of the sends this part hears.
    share: Option<SendShare>,
    /// MIDI of lanes without an instrument of their own, for the block.
    events: EventBuffer,
    /// The same on its way to the track, which reads the timeline later than the part; `frame`
    /// counts from the start of the track's next block.
    pending: Vec<Event>,
    /// Holds the part back as much as the track holds itself back for external hardware.
    align: TapDelay,
}

impl PatternPart {
    /// Sets the delay that lines the part up with a track that plays `frames` later than its
    /// inputs arrive (external MIDI hardware). Allocates when it changes.
    pub(crate) fn set_align(&mut self, frames: usize) {
        if self.align.len() != frames {
            self.align = TapDelay::new(frames);
        }
    }

    /// Goes on where `old`, the same part in the previous plan, stopped.
    fn adopt(&mut self, old: &mut Self) {
        core::mem::swap(&mut self.player, &mut old.player);
        core::mem::swap(&mut self.pending, &mut old.pending);
        if self.align.len() == old.align.len() {
            core::mem::swap(&mut self.align, &mut old.align);
        }
        for tap in &mut self.taps {
            if let Some(old) = old.taps.iter().find(|t| t.channel == tap.channel) {
                tap.gate = old.gate;
            }
        }
        if let (Some(share), Some(old)) = (self.share.as_mut(), old.share.as_ref()) {
            share.adopt(old);
        }
    }

    /// Queues the block's MIDI for the track, which plays it `delay` frames later.
    fn queue_events(&mut self, delay: i64) {
        let delay = u32::try_from(delay.max(0)).unwrap_or(0);
        for event in self.events.as_slice() {
            if self.pending.len() < self.pending.capacity() {
                self.pending.push(Event {
                    frame: event.frame.saturating_add(delay),
                    ..*event
                });
            }
        }
    }

    /// Moves the MIDI due in the track's next `frames` frames to `out`. Real-time safe.
    pub(crate) fn take_events(&mut self, frames: u32, out: &mut EventBuffer) {
        self.pending.retain_mut(|event| {
            if event.frame < frames {
                let _ = out.push(*event);
                false
            } else {
                event.frame -= frames;
                true
            }
        });
    }
}

/// What others hear of one channel of a part.
pub(crate) struct ChannelTap {
    channel: u8,
    /// The channel's output of the block.
    buffer: AudioBuffer,
    /// Something was written this block.
    filled: bool,
    /// Keys: the channel as it is.
    open: Option<TapCell>,
    /// Sends: behind mute, solo and dim of the track.
    gated: Option<TapCell>,
    /// The gain the last block of the sends ended on; `None` before the first.
    gate: Option<f32>,
}

impl ChannelTap {
    fn new(channel: u8, max_block: usize) -> Self {
        Self {
            channel,
            buffer: AudioBuffer::new(2, max_block.max(1)),
            filled: false,
            open: None,
            gated: None,
            gate: None,
        }
    }

    pub(crate) fn channel(&self) -> usize {
        usize::from(self.channel)
    }

    fn begin(&mut self, frames: usize) {
        self.buffer.set_frames(frames.min(self.buffer.capacity()));
        self.buffer.clear();
        self.filled = false;
    }

    /// Takes a chunk of the channel from frame `offset` of the block on. Real-time safe.
    pub(crate) fn write(&mut self, offset: usize, left: &[f32], right: &[f32]) {
        for (ch, input) in [left, right].into_iter().enumerate() {
            if let Some(out) = self.buffer.channel_mut(ch).get_mut(offset..) {
                for (y, x) in out.iter_mut().zip(input) {
                    *y = *x;
                }
            }
        }
        self.filled = true;
    }

    /// Hands the block to the tap nodes, the sends at `gain`. Real-time safe.
    fn publish(&mut self, gain: f32) {
        let from = self.gate.replace(gain).unwrap_or(gain);
        let frames = self.buffer.frames();
        #[allow(clippy::cast_precision_loss, reason = "a block length")]
        let step = (gain - from) / frames.max(1) as f32;
        let moves = from.to_bits() != gain.to_bits();
        for (cell, gated) in [(&self.open, false), (&self.gated, true)] {
            let Some(mut shared) = cell.as_ref().and_then(|cell| cell.try_borrow()) else {
                continue;
            };
            shared.fresh = self.filled;
            if !self.filled {
                continue;
            }
            shared.audio.set_frames(frames);
            for ch in 0..2 {
                let input = self.buffer.channel(ch);
                let out = shared.audio.channel_mut(ch);
                if gated && moves {
                    for (i, (y, x)) in out.iter_mut().zip(input).enumerate() {
                        #[allow(clippy::cast_precision_loss, reason = "a block frame")]
                        let g = from + step * (i + 1) as f32;
                        *y = *x * g;
                    }
                } else if gated {
                    for (y, x) in out.iter_mut().zip(input) {
                        *y = *x * gain;
                    }
                } else {
                    out.copy_from_slice(input);
                }
            }
        }
    }
}

/// Where one track plays a linked pattern.
#[derive(Debug)]
pub(crate) struct HostSpan {
    /// The track's index.
    track: usize,
    /// Its clips of the pattern ([`clip_spans`]).
    spans: Vec<(i64, i64)>,
}

/// How much of the sends into a pattern's channels one part hears, per frame.
///
/// A send into a pattern channel is heard once although several tracks may play the pattern at
/// the same time: at every moment the first track that plays it takes the sends, tracks that
/// are heard before tracks that are not. The shares of all parts add up to 1 while a clip of
/// the pattern plays and to 0 while none does; each hand-over takes [`SHARE_RAMP`] frames. Only
/// a mute or solo hands over at once: it cuts the track that had the sends at once, too.
struct SendShare {
    hosts: Arc<[HostSpan]>,
    /// This part's place in `hosts`.
    me: usize,
    weight: Vec<f32>,
    /// What the hosts in front take.
    taken: Vec<f32>,
    /// Which hosts were heard in the last block, once there was one (`known`).
    heard: Vec<bool>,
    known: bool,
    /// The last block: rolling, Song mode, the pattern is the one Pattern mode plays here.
    mode: (bool, bool, bool),
    /// The last weight.
    last: f32,
    /// A change of mode or plan glides: the distance it covers and the frames left.
    glide: (f32, i64),
    /// The plan was swapped.
    moved: bool,
}

impl SendShare {
    fn new(hosts: Arc<[HostSpan]>, me: usize, max_block: usize) -> Self {
        Self {
            heard: vec![true; hosts.len()],
            known: false,
            hosts,
            me,
            weight: vec![0.0; max_block.max(1)],
            taken: vec![0.0; max_block.max(1)],
            mode: (false, true, false),
            last: 0.0,
            glide: (0.0, 0),
            moved: false,
        }
    }

    fn adopt(&mut self, old: &Self) {
        self.mode = old.mode;
        self.last = old.last;
        self.glide = old.glide;
        self.moved = true;
        if self.heard.len() == old.heard.len() {
            self.heard.copy_from_slice(&old.heard);
            self.known = old.known;
        }
    }

    /// Fills the share for the next `frames` frames, the first at timeline sample `start`;
    /// `active`: Pattern mode plays the pattern on this track. Real-time safe.
    fn fill(
        &mut self,
        start: i64,
        frames: usize,
        segment: &SegmentView,
        song: bool,
        active: bool,
        heard: impl Fn(usize) -> bool,
    ) {
        let n = frames.min(self.weight.len());
        let known = core::mem::replace(&mut self.known, true);
        let mut switched = false;
        for (flag, host) in self.heard.iter_mut().zip(self.hosts.iter()) {
            let now = heard(host.track);
            switched |= known && *flag != now;
            *flag = now;
        }
        let mode = (segment.rolling, song, active);
        let starts = segment.discontinuity || (segment.rolling && !self.mode.0);
        let changed = core::mem::take(&mut self.moved) || mode != self.mode;
        self.mode = mode;

        let weight = &mut self.weight[..n];
        if !segment.rolling {
            weight.fill(0.0);
        } else if song {
            weight.fill(0.0);
            if let Some(host) = self.hosts.get(self.me) {
                envelope(&host.spans, start, weight);
            }
            if weight.iter().any(|w| *w > 0.0) {
                let taken = &mut self.taken[..n];
                taken.fill(0.0);
                let mine = self.heard.get(self.me).copied().unwrap_or(false);
                for (i, host) in self.hosts.iter().enumerate() {
                    let other = self.heard.get(i).copied().unwrap_or(false);
                    let in_front = if other == mine { i < self.me } else { other };
                    if in_front && i != self.me {
                        envelope(&host.spans, start, taken);
                    }
                }
                for (w, t) in weight.iter_mut().zip(taken.iter()) {
                    *w = (*w - *t).max(0.0);
                }
            }
        } else {
            weight.fill(if active { 1.0 } else { 0.0 });
        }
        if starts || switched {
            // Nothing sounds from before, or the track in front was cut: the sends open at once.
            self.glide = (0.0, 0);
        } else if changed && let Some(first) = weight.first() {
            self.glide = (self.last - *first, SHARE_RAMP);
        }
        let (distance, left) = self.glide;
        if left > 0 {
            for (w, k) in weight.iter_mut().zip((0..left).rev()) {
                #[allow(clippy::cast_precision_loss, reason = "at most the ramp length")]
                let part = k as f32 / SHARE_RAMP as f32;
                *w += distance * part;
            }
            let done = i64::try_from(n).unwrap_or(i64::MAX);
            self.glide.1 = left.saturating_sub(done).max(0);
        }
        self.last = weight.last().copied().unwrap_or(self.last);
    }
}

/// Raises `out` (from timeline sample `start` on) to the envelope of `spans`: 1 inside, rising
/// over [`SHARE_RAMP`] frames in front of each and falling behind it. Real-time safe.
fn envelope(spans: &[(i64, i64)], start: i64, out: &mut [f32]) {
    let end = start.saturating_add(i64::try_from(out.len()).unwrap_or(i64::MAX));
    let first = spans.partition_point(|s| s.1.saturating_add(SHARE_RAMP) <= start);
    let frame = |t: i64| usize::try_from(t.clamp(start, end) - start).unwrap_or(0);
    for &(a, b) in &spans[first..] {
        if a.saturating_sub(SHARE_RAMP) >= end {
            break;
        }
        let edges = [
            (
                a.saturating_sub(SHARE_RAMP),
                a,
                a.saturating_sub(SHARE_RAMP),
            ),
            (
                b,
                b.saturating_add(SHARE_RAMP),
                b.saturating_add(SHARE_RAMP),
            ),
        ];
        for (from, to, zero) in edges {
            for (i, w) in out.iter_mut().enumerate().take(frame(to)).skip(frame(from)) {
                let t = start + i64::try_from(i).unwrap_or(0);
                #[allow(clippy::cast_precision_loss, reason = "at most the ramp length")]
                let level = (t - zero).unsigned_abs() as f32 / SHARE_RAMP as f32;
                *w = w.max(level);
            }
        }
        if let Some(body) = out.get_mut(frame(a)..frame(b)) {
            body.fill(1.0);
        }
    }
}

/// Graph node of one part.
pub(crate) struct PartProcessor {
    cell: Arc<ExclusiveCell<TrackUnit>>,
    /// Index into the unit's parts.
    part: usize,
    shared: Arc<PlanShared>,
}

impl PartProcessor {
    pub(crate) fn new(
        cell: Arc<ExclusiveCell<TrackUnit>>,
        part: usize,
        shared: Arc<PlanShared>,
    ) -> Self {
        Self { cell, part, shared }
    }
}

impl Processor for PartProcessor {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ctx.main.clear();
        if let Some(mut unit) = self.cell.try_borrow() {
            unit.process_part(self.part, ctx, &self.shared);
        }
        ProcessStatus::Continue
    }
}

/// What a pattern player renders for a block, besides its own state.
pub(crate) struct PatternRun<'a> {
    pub(crate) set: &'a PatternSetSnapshot,
    pub(crate) clips: &'a [PatternClipRef],
    /// Pattern mode plays here: what (its cursor at the segment start).
    pub(crate) position: Option<PatternPosition>,
    /// Timeline sample of the first frame.
    pub(crate) start: i64,
    /// How much earlier than the segment the timeline is read.
    pub(crate) offset_in: i64,
    pub(crate) frames: usize,
    pub(crate) discontinuity: bool,
    /// Notes are played: the transport rolls and somebody hears the pattern.
    pub(crate) plays: bool,
    pub(crate) song: bool,
    pub(crate) tempo: &'a TempoMap,
    pub(crate) transport: &'a TransportInfo,
}

impl PatternRun<'_> {
    /// Renders the block with `player`. Real-time safe.
    pub(crate) fn render(
        &self,
        player: &mut PatternPlayer,
        main: &mut AudioViewMut<'_>,
        midi: &mut EventBuffer,
        hosts: &mut [LaneHost],
        inserts: &mut PatternInserts<'_>,
    ) {
        if let Some(position) = self.position {
            // Pattern mode: the active pattern from the engine's cursor, read as much
            // earlier as the input is compensated.
            let _ = player.render_pattern_with_inserts(
                self.set,
                position.pattern,
                position.loop_range,
                position.cursor.saturating_sub(self.offset_in),
                self.frames,
                self.discontinuity,
                self.plays,
                self.tempo,
                main,
                midi,
                hosts,
                inserts,
                self.transport,
            );
        } else {
            player.render_clips_with_inserts(
                self.set,
                self.clips,
                self.start,
                self.frames,
                self.discontinuity,
                self.plays && self.song,
                self.tempo,
                main,
                midi,
                hosts,
                inserts,
                self.transport,
            );
        }
    }
}

impl TrackNode {
    /// A locate: hanging notes of the lane instruments, effect tails and gate glides of the
    /// old position do not follow it. Real-time safe.
    pub(crate) fn locate_patterns(&mut self) {
        for host in &mut self.lane_hosts {
            host.reset();
        }
        for host in &mut self.pattern_chains {
            for slot in &mut host.chain.slots {
                if let Some(processor) = slot.processor.as_mut() {
                    processor.reset();
                }
            }
            host.silence();
        }
        for host in &mut self.pattern_consoles {
            if let Some(gate) = host.volume_gate.as_mut() {
                gate.located();
            }
        }
    }
}

impl TrackUnit {
    /// Processes one transport segment of part `index` of this track: `ctx.main` returns the
    /// pattern's mix, `ctx.aux_inputs` hold what its channels hear from outside. Real-time
    /// safe.
    fn process_part(
        &mut self,
        index: usize,
        ctx: &mut ProcessContext<'_, '_>,
        shared: &PlanShared,
    ) {
        let Self { node: track, state } = self;
        let frames = ctx.main.frames().min(ctx.frames as usize);
        if frames == 0 {
            return;
        }
        let segment = shared.segment();
        let hearing = track.hearing(shared.any_solo());
        if segment.locate && !core::mem::replace(&mut state.patterns_located, true) {
            track.locate_patterns();
        }
        let (Some(part), Some(set)) = (state.parts.get_mut(index), state.patterns.as_deref())
        else {
            return;
        };
        let song = shared.song();
        let start = segment.start.saturating_sub(part.offset_in);
        let position = (track.plays_pattern && !song).then(|| shared.pattern());
        // A key is taken in front of the track's mute and solo.
        let generating = hearing.audible
            || !track.key_out.is_empty()
            || track.aux_out.is_some()
            || part.taps.iter().any(|t| t.open.is_some());
        for tap in &mut part.taps {
            tap.begin(frames);
        }
        let mut receive_mask = 0u64;
        if let Some(share) = part.share.as_mut() {
            let active = position.is_some_and(|p| p.pattern == part.pattern);
            share.fill(start, frames, &segment, song, active, |t| shared.heard(t));
            let weight = &share.weight[..frames.min(share.weight.len())];
            if generating && weight.iter().any(|w| *w > 0.0) {
                for &(channel, bus) in &part.receives {
                    let sounds = ctx.aux_inputs.get(bus).is_some_and(|input| {
                        (0..input.num_channels())
                            .any(|ch| input.channel(ch).iter().any(|s| *s != 0.0))
                    });
                    if sounds {
                        receive_mask |= 1u64 << channel;
                    }
                }
            }
        }
        part.player.set_scrubbing(shared.scrubbing());
        part.events.clear();
        let mut main = ctx.main.slice_mut(0..frames);
        let run = PatternRun {
            set,
            clips: &part.clips,
            position,
            start,
            offset_in: part.offset_in,
            frames,
            discontinuity: segment.discontinuity,
            plays: segment.rolling && generating,
            song,
            tempo: &shared.tempo,
            transport: ctx.transport,
        };
        let mut inserts = PatternInserts {
            chains: &mut track.pattern_chains,
            consoles: &mut track.pattern_consoles,
            events_out: &mut state.events_out,
            meters: &shared.meters,
            tempo: &shared.tempo,
            chunk: None,
            timeline: Timeline::default(),
            patterns: 1u64 << part.pattern,
            outside: Some(Outside {
                inputs: ctx.aux_inputs,
                weight: part.share.as_ref().map_or(&[], |s| s.weight.as_slice()),
                receives: &part.receives,
                receive_mask,
                taps: &mut part.taps,
                tap_mask: part.tap_mask,
                offset: 0,
                frames: 0,
            }),
        };
        run.render(
            &mut part.player,
            &mut main,
            &mut part.events,
            &mut track.lane_hosts,
            &mut inserts,
        );
        if segment.locate {
            part.align.reset();
        }
        part.align.process_view(&mut main);
        part.queue_events(track.offset_in.saturating_sub(part.offset_in));
        for tap in &mut part.taps {
            tap.publish(hearing.gain);
        }
    }
}

/// Hands the pattern players of a track to the next plan: the track's own one and those of its
/// parts. A pattern that got linked or lost its last cross connection changes the player it
/// renders in while it sounds. Real-time safe.
pub(crate) fn adopt_patterns(state: &mut TrackState, old: &mut TrackState) {
    if state.pattern.is_some() && old.pattern.is_some() {
        core::mem::swap(&mut state.pattern, &mut old.pattern);
    }
    if state.parts.is_empty() && old.parts.is_empty() {
        return;
    }
    for part in &mut state.parts {
        if let Some(before) = old.parts.iter_mut().find(|p| p.pattern == part.pattern) {
            part.adopt(before);
        } else if let Some(player) = state.pattern.as_deref_mut() {
            part.player.take_pattern(player, part.pattern);
        }
    }
    for before in &mut old.parts {
        if state.parts.iter().any(|p| p.pattern == before.pattern) {
            continue;
        }
        if let Some(player) = state.pattern.as_deref_mut() {
            player.take_pattern(&mut before.player, before.pattern);
        }
        // What was on its way to the track is lost: it must not leave a note hanging.
        state.notes_off |= !before.pending.is_empty();
    }
    let linked = linked_patterns(&state.parts);
    if let Some(player) = state.pattern.as_deref_mut() {
        player.set_patterns_mask(!linked);
    }
    for part in &mut state.parts {
        part.player.set_patterns_mask(1u64 << part.pattern);
    }
}

/// The patterns that render in `parts`, one bit each.
pub(crate) fn linked_patterns(parts: &[PatternPart]) -> u64 {
    parts.iter().fold(0, |mask, p| mask | 1u64 << p.pattern)
}
