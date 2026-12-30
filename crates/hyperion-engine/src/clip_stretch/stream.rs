//! Streamed input of a stretched clip: the source frames a block reads, copied from a
//! disk-streamed file into two small windows that the stretch reads like resident audio.
//!
//! * The decoding stays with the `hyperion-audio-file` disk threads: they fill their own ring of
//!   blocks around the cursor this reader publishes ([`hyperion_audio_file::ClipReader::hint`]),
//!   following the clip's loop.
//! * A [`SourceWindow`] is a mirrored ring: frame `f` lives at index `f mod capacity` and again
//!   `capacity` further on, so any `capacity` frames from the window's first frame form one
//!   contiguous slice. Moving the window copies only the frames it gains (twice, for the
//!   mirror); nothing is moved inside it.
//! * Before a stretch reads a chunk of output frames it lists the source ranges the chunk
//!   touches ([`Clusters`]): the read head, and near a loop end the loop start the seam fades
//!   in. Each range must be inside one of the two windows ([`StreamStore::ensure`]); a range
//!   that cannot be loaded (the disk threads have not delivered it yet) makes the chunk an
//!   underrun: silence, never older audio.
//!
//! Real-time safe: the windows are allocated when the reader is opened (off the audio thread)
//! and freed when it is retired; reading copies from blocks the disk threads finished.

use core::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hyperion_audio_file::LoopRegion;
use hyperion_core::AudioBuffer;
use hyperion_dsp::interp::{read_cubic, read_linear};
use hyperion_dsp::wsola::{GrainPositions, find_alignment};

use super::StretchPlan;

/// Frames of the main window (about 2.7 s at 48 kHz). A power of two.
pub(crate) const MAIN_WINDOW_FRAMES: usize = 1 << 17;
/// Frames of the second window, which holds the loop start while the main one is at the loop
/// end. A power of two.
pub(crate) const AUX_WINDOW_FRAMES: usize = 1 << 15;
/// Most frames one read from the streamer copies (a missing block fails only its piece).
const PIECE_FRAMES: usize = 4096;
/// Source positions closer than this to a range join it.
const CLUSTER_GAP: f64 = 2048.0;
/// Frames read ahead of the next chunk's start in reverse playback (the disk threads load
/// forward from the cursor).
const REVERSE_LOOKBACK: i64 = 65_536;

/// A range of source frames, `start..end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) start: i64,
    pub(crate) end: i64,
}

impl Span {
    fn len(self) -> i64 {
        self.end - self.start
    }

    /// The smallest span covering `a` (when there is one) and `b`.
    fn union(a: Option<Span>, b: Span) -> Span {
        a.map_or(b, |a| Span {
            start: a.start.min(b.start),
            end: a.end.max(b.end),
        })
    }
}

/// Up to three ranges of source positions one chunk reads.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Clusters {
    ranges: [(f64, f64); 3],
    count: usize,
    /// More ranges than fit: the chunk cannot be served.
    overflow: bool,
}

impl Clusters {
    /// Adds a source position.
    pub(crate) fn add(&mut self, position: f64) {
        if !position.is_finite() {
            return;
        }
        for range in self.ranges.iter_mut().take(self.count) {
            if position >= range.0 - CLUSTER_GAP && position <= range.1 + CLUSTER_GAP {
                range.0 = range.0.min(position);
                range.1 = range.1.max(position);
                return;
            }
        }
        if let Some(slot) = self.ranges.get_mut(self.count) {
            *slot = (position, position);
            self.count += 1;
        } else {
            self.overflow = true;
        }
    }

    /// The ranges as frames, widened by `margin` frames and limited to `limit`.
    pub(crate) fn spans(&self, margin: i64, limit: Span) -> impl Iterator<Item = Span> + '_ {
        self.ranges
            .iter()
            .take(self.count)
            .filter_map(move |&(lo, hi)| {
                let start = (lo.floor() as i64).saturating_sub(margin).max(limit.start);
                let end = (hi.floor() as i64)
                    .saturating_add(margin + 1)
                    .min(limit.end);
                (end > start).then_some(Span { start, end })
            })
    }

    pub(crate) fn overflowed(&self) -> bool {
        self.overflow
    }
}

/// A window of source frames: a mirrored ring (see the module notes). Holds `lo..hi`,
/// at most `capacity` frames, loaded from the streamer.
pub(crate) struct SourceWindow {
    buffer: AudioBuffer,
    capacity: usize,
    lo: i64,
    hi: i64,
}

impl core::fmt::Debug for SourceWindow {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SourceWindow")
            .field("capacity", &self.capacity)
            .field("lo", &self.lo)
            .field("hi", &self.hi)
            .finish_non_exhaustive()
    }
}

impl SourceWindow {
    /// An empty window of `capacity` frames (a power of two) for `channels` channels. Allocates.
    pub(crate) fn new(channels: usize, capacity: usize) -> Self {
        let mut buffer = AudioBuffer::new(channels.max(1), capacity * 2);
        buffer.set_frames(capacity * 2);
        Self {
            buffer,
            capacity,
            lo: 0,
            hi: 0,
        }
    }

    /// `true` when `span` is loaded.
    pub(crate) fn holds(&self, span: Span) -> bool {
        span.start >= self.lo && span.end <= self.hi
    }

    fn index(&self, frame: i64) -> usize {
        // `capacity` is a power of two: the mask is `frame mod capacity` for any sign.
        (frame & (self.capacity as i64 - 1)) as usize
    }

    /// Loads `span` (it must fit the window), keeping what it already holds next to it.
    /// Returns `false` when the streamer could not deliver all of it yet; the window then holds
    /// what it could load, never frames of another position. Real-time safe.
    pub(crate) fn ensure(
        &mut self,
        reader: &mut hyperion_audio_file::ClipReader,
        span: Span,
        wait: Option<Duration>,
    ) -> bool {
        if self.holds(span) {
            return true;
        }
        if span.len() > self.capacity as i64 {
            return false;
        }
        let forward = span.start >= self.lo && span.start <= self.hi;
        let backward = !forward && span.end >= self.lo && span.end <= self.hi;
        if !forward && !backward {
            // A jump: nothing held is of use.
            self.lo = span.start;
            self.hi = span.start;
        }
        if span.end > self.hi && !self.extend_up(reader, span.end, wait) {
            return false;
        }
        if span.start < self.lo && !self.extend_down(reader, span.start, wait) {
            return false;
        }
        true
    }

    /// Loads `hi..end`, dropping frames at the bottom that no longer fit.
    fn extend_up(
        &mut self,
        reader: &mut hyperion_audio_file::ClipReader,
        end: i64,
        wait: Option<Duration>,
    ) -> bool {
        while self.hi < end {
            let at = self.hi;
            let ring = self.index(at);
            let n = (end - at)
                .min(PIECE_FRAMES as i64)
                .min((self.capacity - ring) as i64) as usize;
            // The piece takes the slots of the frames `capacity` below it.
            self.lo = self.lo.max(at + n as i64 - self.capacity as i64);
            if !self.load(reader, at, ring, n, wait) {
                return false;
            }
            self.hi = at + n as i64;
        }
        true
    }

    /// Loads `start..lo`, dropping frames at the top that no longer fit.
    fn extend_down(
        &mut self,
        reader: &mut hyperion_audio_file::ClipReader,
        start: i64,
        wait: Option<Duration>,
    ) -> bool {
        while self.lo > start {
            let top = self.lo;
            let ring_top = self.index(top - 1) + 1;
            let n = (top - start).min(PIECE_FRAMES as i64).min(ring_top as i64) as usize;
            let at = top - n as i64;
            self.hi = self.hi.min(at + self.capacity as i64);
            if !self.load(reader, at, ring_top - n, n, wait) {
                return false;
            }
            self.lo = at;
        }
        true
    }

    /// Reads source frames `at..at + n` into ring slots `ring..ring + n` and their mirror.
    /// With `wait` (off the audio thread only) it first waits up to that long for the disk
    /// threads to deliver them.
    fn load(
        &mut self,
        reader: &mut hyperion_audio_file::ClipReader,
        at: i64,
        ring: usize,
        n: usize,
        wait: Option<Duration>,
    ) -> bool {
        if let Some(timeout) = wait
            && !reader.wait_ready(at, n, timeout)
        {
            return false;
        }
        let status = {
            let mut view = self.buffer.view_mut();
            let mut piece = view.slice_mut(ring..ring + n);
            reader.read(at, &mut piece)
        };
        if status.underrun {
            return false;
        }
        for channel in 0..self.buffer.num_channels() {
            self.buffer
                .channel_mut(channel)
                .copy_within(ring..ring + n, ring + self.capacity);
        }
        true
    }

    /// The window as a slice starting at source frame `lo`, and `lo`.
    fn view(&self, channel: usize) -> (&[f32], i64) {
        let channel = channel.min(self.buffer.num_channels() - 1);
        let start = self.index(self.lo);
        let data = self.buffer.channel(channel);
        (
            data.get(start..start + self.capacity).unwrap_or(&[]),
            self.lo,
        )
    }

    fn contains(&self, frame: i64) -> bool {
        frame >= self.lo && frame < self.hi
    }
}

/// Streamed source frames of one stretched clip: the disk-streamed reader and its two
/// windows.
pub(crate) struct StreamStore {
    pub(crate) reader: hyperion_audio_file::ClipReader,
    main: SourceWindow,
    aux: SourceWindow,
    /// Source frames of the file.
    total: i64,
    channels: usize,
    /// Where this clip last read, for the next reader of the same clip to prime the disk
    /// threads with ([`StreamStore::prime`]).
    cursor: Arc<AtomicI64>,
}

impl core::fmt::Debug for StreamStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StreamStore")
            .field("main", &self.main)
            .field("aux", &self.aux)
            .field("total", &self.total)
            .finish_non_exhaustive()
    }
}

impl StreamStore {
    /// Windows for `reader`. Allocates: off the audio thread.
    pub(crate) fn new(reader: hyperion_audio_file::ClipReader, cursor: Arc<AtomicI64>) -> Self {
        let channels = usize::from(reader.info().channels).clamp(1, 2);
        let total = reader
            .info()
            .frames
            .and_then(|f| i64::try_from(f).ok())
            .unwrap_or(0);
        Self {
            reader,
            main: SourceWindow::new(channels, MAIN_WINDOW_FRAMES),
            aux: SourceWindow::new(channels, AUX_WINDOW_FRAMES),
            total,
            channels,
            cursor,
        }
    }

    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    /// Off the audio thread, right after opening: points the disk threads at where the clip
    /// last played, so a reader that replaces another one (a new plan) finds its frames loaded.
    pub(crate) fn prime(&mut self, plan: &StretchPlan) {
        let at = self.cursor.load(Ordering::Relaxed);
        if at >= 0 {
            self.hint(at, plan);
        }
    }

    /// The range of frames a read may touch: the file, inside the trims.
    pub(crate) fn limit(&self, plan: &StretchPlan) -> Span {
        Span {
            start: plan.source_start.max(0),
            end: plan.source_end.min(self.total),
        }
    }

    /// Makes every range of `clusters` (widened by `margin`) readable from a window. `false`
    /// when one cannot be (not loaded yet, or wider than a window): the chunk is an underrun.
    /// Real-time safe.
    pub(crate) fn ensure(&mut self, clusters: &Clusters, margin: i64, plan: &StretchPlan) -> bool {
        self.load_clusters(clusters, margin, plan, None)
    }

    /// [`Self::ensure`] that first waits up to `timeout` for each piece it copies. Blocks: off
    /// the audio thread only (offline renders). Waiting piece by piece keeps the disk threads
    /// on the piece being copied, so a range waited for earlier is not dropped from their ring
    /// before it is copied.
    pub(crate) fn wait_and_ensure(
        &mut self,
        clusters: &Clusters,
        margin: i64,
        plan: &StretchPlan,
        timeout: Duration,
    ) -> bool {
        self.load_clusters(clusters, margin, plan, Some(timeout))
    }

    fn load_clusters(
        &mut self,
        clusters: &Clusters,
        margin: i64,
        plan: &StretchPlan,
        wait: Option<Duration>,
    ) -> bool {
        if clusters.overflowed() {
            return false;
        }
        let limit = self.limit(plan);
        let mut spans = [None::<Span>; 3];
        for (slot, span) in spans.iter_mut().zip(clusters.spans(margin, limit)) {
            *slot = Some(span);
        }
        // What each window must hold for this chunk: the ranges it holds already keep it.
        let mut need = [None::<Span>; 2];
        let mut pending = [None::<Span>; 3];
        for (span, slot) in spans.iter().zip(pending.iter_mut()) {
            let Some(span) = *span else { continue };
            if self.main.holds(span) {
                need[0] = Some(Span::union(need[0], span));
            } else if self.aux.holds(span) {
                need[1] = Some(Span::union(need[1], span));
            } else {
                *slot = Some(span);
            }
        }
        // Widest waiting range first.
        pending.sort_unstable_by_key(|span| core::cmp::Reverse(span.map_or(0, Span::len)));
        for span in pending.into_iter().flatten() {
            // A window grows over a range beside what it holds for this chunk when both fit
            // (the loop start under the seam and the read head just after the wrap); otherwise
            // the range takes a window this chunk does not use yet, the main one first (it
            // follows the read head).
            let capacities = [self.main.capacity, self.aux.capacity];
            let grow = (0..2)
                .filter_map(|i| {
                    let joined = Span::union(Some(need[i]?), span);
                    (joined.len() <= capacities[i] as i64).then_some((i, joined))
                })
                .min_by_key(|(_, joined)| joined.len());
            let Some((i, target)) =
                grow.or_else(|| (0..2).find(|&i| need[i].is_none()).map(|i| (i, span)))
            else {
                return false;
            };
            let window = if i == 0 {
                &mut self.main
            } else {
                &mut self.aux
            };
            if !window.ensure(&mut self.reader, target, wait) {
                return false;
            }
            need[i] = Some(target);
        }
        if need[0].is_some() {
            self.cursor.store(self.main.lo, Ordering::Relaxed);
        }
        true
    }

    /// Points the disk threads at where reading goes on: forward from `next`, or behind it in
    /// reverse playback; a looping plan keeps its loop loaded. Real-time safe.
    pub(crate) fn hint(&mut self, next: i64, plan: &StretchPlan) {
        let backward = plan.map.reversed || plan.map.ping_pong;
        let mut at = if backward {
            next.saturating_sub(REVERSE_LOOKBACK)
        } else {
            next
        };
        let looped = plan.map.looping && plan.map.loop_end > plan.map.loop_start;
        if looped {
            at = at.max(plan.map.loop_start);
        }
        let at = u64::try_from(at.max(0)).unwrap_or(0);
        let region = looped.then(|| LoopRegion {
            start: u64::try_from(plan.map.loop_start.max(0)).unwrap_or(0),
            end: u64::try_from(plan.map.loop_end.max(0)).unwrap_or(0),
        });
        self.reader.hint(at, plan.speed_ratio, region);
    }

    /// A view of the windows for one chunk's reads.
    pub(crate) fn frames(&self) -> WindowFrames<'_> {
        WindowFrames { store: self }
    }
}

/// The windows read like resident audio: positions in source frames, each read from the
/// window that holds it. Positions in no window read as 0 (the chunk's ranges were checked
/// before, so this does not happen for the reads of a chunk that is not an underrun).
pub(crate) struct WindowFrames<'a> {
    store: &'a StreamStore,
}

impl WindowFrames<'_> {
    fn window_of(&self, frame: i64) -> Option<&SourceWindow> {
        if self.store.main.contains(frame) {
            Some(&self.store.main)
        } else if self.store.aux.contains(frame) {
            Some(&self.store.aux)
        } else {
            None
        }
    }

    /// The sample of `channel` at `position` with the plan's interpolation, bounded by the
    /// trims (as `read_cubic` / `read_linear` over the whole file).
    pub(crate) fn sample(&self, channel: usize, position: f64, plan: &StretchPlan) -> f32 {
        let Some(window) = self.window_of(position.floor() as i64) else {
            return 0.0;
        };
        let (data, origin) = window.view(channel);
        // `position - origin` is exact: `origin` is a whole number not above `position`.
        let local = position - origin as f64;
        let (start, end) = (plan.source_start - origin, plan.source_end - origin);
        if plan.cubic {
            read_cubic(data, local, start, end)
        } else {
            read_linear(data, local, start, end)
        }
    }

    /// The grain search of `hyperion_dsp::wsola::grain_positions` on the main window, with
    /// the same rounding: the search works on whole frames, which shift exactly.
    pub(crate) fn align(&self, reference: f64, nominal: f64, plan: &StretchPlan) -> f64 {
        let window = &self.store.main;
        let (left, origin) = window.view(0);
        let (right, _) = window.view(1);
        let shift = origin as f64;
        find_alignment(
            left,
            right,
            reference.round() - shift,
            nominal.round() - shift,
            plan.grains.search_radius,
            plan.grains.compare_length,
            plan.source_start - origin,
            plan.source_end - origin,
            plan.grains.fine,
        )
    }

    /// `hyperion_dsp::wsola::grain_positions` over the windows (`align` carries the grain
    /// alignment as that function's state does).
    pub(crate) fn grains(
        &self,
        plan: &StretchPlan,
        align: Option<&mut GrainAlign>,
        output_time: f64,
        local_ratio: f64,
    ) -> GrainPositions {
        let cfg = &plan.grains;
        let base = plan.base;
        let hop = cfg.output_hop;
        let grain = (output_time / hop).floor() as i64;
        let phase = output_time - grain as f64 * hop;
        let xfade = (phase / hop).clamp(0.0, 1.0);
        let source_hop = hop * cfg.sample_rate_ratio;
        let mut state = align;
        if let Some(st) = state.as_deref_mut()
            && grain != st.grain
        {
            st.previous = if grain == st.grain.wrapping_add(1) {
                st.current
            } else {
                0.0
            };
            st.grain = grain;
            st.current = 0.0;
            if grain > 0 {
                let reference =
                    base + (grain - 1) as f64 * source_hop + st.previous + hop * local_ratio;
                let nominal = base + grain as f64 * source_hop;
                st.current = self.align(reference, nominal, plan);
            }
        }
        let (current, previous) = state
            .as_deref()
            .map_or((0.0, 0.0), |s| (s.current, s.previous));
        let primary = base + grain as f64 * source_hop + current + phase * local_ratio;
        let mut secondary = 0.0;
        let (mut primary_weight, mut secondary_weight) = (1.0f32, 0.0f32);
        if grain > 0 {
            secondary =
                base + (grain - 1) as f64 * source_hop + previous + (phase + hop) * local_ratio;
            let smooth = (0.5 - 0.5 * (core::f64::consts::PI * xfade).cos()) as f32;
            primary_weight = smooth;
            secondary_weight = 1.0 - smooth;
        }
        GrainPositions {
            primary,
            secondary,
            primary_weight,
            secondary_weight,
        }
    }
}

/// The grain alignment of a streamed stretch (the state `grain_positions` keeps in its
/// `AlignState`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct GrainAlign {
    grain: i64,
    previous: f64,
    current: f64,
}

impl Default for GrainAlign {
    fn default() -> Self {
        Self {
            grain: i64::MIN,
            previous: 0.0,
            current: 0.0,
        }
    }
}
