//! Breakpoint automation lanes (1.x shapes and rules) and their
//! sample-accurate evaluation.
//!
//! * [`AutomationPoint::warp`] is the exact legacy segment warp (same `f32` arithmetic), and
//!   [`AutomationLane::value_at`] the exact legacy value.
//! * Sample-accurate evaluation: the engine converts the sample positions of a block segment to
//!   beats once ([`fill_sample_beats`], from the [`TempoMap`]) and every lane evaluates against
//!   that shared slice with [`AutomationLane::fill`]. Each output frame is bit-identical to
//!   `value_at(beats[i])`, so the result does not depend on how the timeline is cut into blocks.
//!   A [`LaneCursor`] remembers the current segment, making sequential calls O(frames + points
//!   crossed); constant stretches are filled without evaluating the curve.
//! * [`AutomationLane::fill_block_rate`] reproduces the legacy block-rate behaviour (the value at
//!   the block-start beat held for the whole block) for parity tests.
//!
//! Lanes are edited off the audio thread (insertion may allocate); evaluation is allocation-free
//! and real-time safe. Automation recording writes on the audio thread through the bounded
//! writers ([`AutomationLane::add_point_realtime`], [`AutomationLane::punch_realtime`],
//! [`AutomationLane::insert_sorted_realtime`]): they never grow a lane, which is reserved for
//! [`REALTIME_POINT_CAPACITY`] points on a control thread.

use crate::tempo::TempoMap;

/// Sentinel parameter index: an insert slot's wet/dry mix ("amount", `0..=1`).
pub const PARAM_SLOT_MIX: i32 = -100;
/// Sentinel parameter index: an insert slot's enabled state (on when the value is `>=`
/// [`SLOT_ENABLED_THRESHOLD`]).
pub const PARAM_SLOT_ENABLED: i32 = -101;
/// Sentinel parameter index: an instrument's host-side Volume.
pub const PARAM_INSTRUMENT_VOLUME: i32 = -102;
/// Sentinel parameter index: an instrument's host-side Pitch.
pub const PARAM_INSTRUMENT_PITCH: i32 = -103;
/// Lane value at or above which [`PARAM_SLOT_ENABLED`] means "enabled".
pub const SLOT_ENABLED_THRESHOLD: f32 = 0.5;
/// Points closer than this (in beats) are merged by [`AutomationLane::add_point`].
pub const MERGE_DISTANCE_BEATS: f64 = 0.001;
/// Legacy capacity reserved per lane for real-time automation writing.
pub const REALTIME_POINT_CAPACITY: usize = 8192;

/// `true` for the host-side sentinel parameter indices (`-103..=-100`). These identities are
/// stored in projects and must never be remapped to plug-in parameters.
pub const fn is_host_parameter(index: i32) -> bool {
    matches!(index, PARAM_INSTRUMENT_PITCH..=PARAM_SLOT_MIX)
}

/// Shape of the segment that starts at a point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum CurveShape {
    /// Straight line, bent by the point's `curve` tension (legacy default).
    #[default]
    Linear = 0,
    /// Holds the start value until the next point.
    Step = 1,
    /// Smoothstep ease-in/ease-out.
    Smooth = 2,
    /// Cubic Bezier whose control points lean with `curve`.
    Bezier = 3,
}

impl CurveShape {
    /// Shape for a stored index, `None` when unknown.
    pub const fn from_index(index: i64) -> Option<Self> {
        match index {
            0 => Some(Self::Linear),
            1 => Some(Self::Step),
            2 => Some(Self::Smooth),
            3 => Some(Self::Bezier),
            _ => None,
        }
    }

    /// Shape for a stored index with the legacy loader rule: unknown values keep `Linear`.
    pub const fn from_legacy_index(index: i64) -> Self {
        match Self::from_index(index) {
            Some(shape) => shape,
            None => Self::Linear,
        }
    }

    /// Stored index.
    pub const fn index(self) -> u8 {
        self as u8
    }

    /// Display name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Linear => "Linear",
            Self::Step => "Step",
            Self::Smooth => "Smooth",
            Self::Bezier => "Bezier",
        }
    }
}

/// One breakpoint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutomationPoint {
    /// Position in quarter-note beats.
    pub beat: f64,
    /// Value at the point.
    pub value: f32,
    /// Tension of the outgoing segment, nominally `-1..=1` (Linear and Bezier shapes).
    pub curve: f32,
    /// Shape of the outgoing segment.
    pub shape: CurveShape,
}

impl Default for AutomationPoint {
    /// Legacy defaults: beat 0, value 1, no tension, Linear.
    fn default() -> Self {
        Self::new(0.0, 1.0)
    }
}

impl AutomationPoint {
    /// A Linear point without tension.
    pub const fn new(beat: f64, value: f32) -> Self {
        Self {
            beat,
            value,
            curve: 0.0,
            shape: CurveShape::Linear,
        }
    }

    /// Segment progress `t` (`0..=1`) mapped to eased progress for this point's outgoing segment
    /// (same `f32` arithmetic):
    /// * Linear: `t^(1+4c)` for `c > 0`, `1-(1-t)^(1-4c)` for `c < 0`, `t` for `c = 0`.
    /// * Step: 0 until `t` reaches 1.
    /// * Smooth: `t²(3-2t)`.
    /// * Bezier: cubic in value with control points `clamp(1/3 + 2c/3)` and `clamp(2/3 + c/3)`.
    pub fn warp(&self, t: f32) -> f32 {
        match self.shape {
            CurveShape::Step => {
                if t < 1.0 {
                    0.0
                } else {
                    1.0
                }
            }
            CurveShape::Smooth => t * t * (3.0 - 2.0 * t),
            CurveShape::Bezier => {
                let c1 = (1.0_f32 / 3.0 + self.curve * (2.0_f32 / 3.0)).clamp(0.0, 1.0);
                let c2 = (2.0_f32 / 3.0 + self.curve * (1.0_f32 / 3.0)).clamp(0.0, 1.0);
                let u = 1.0 - t;
                3.0 * u * u * t * c1 + 3.0 * u * t * t * c2 + t * t * t
            }
            CurveShape::Linear => {
                if self.curve > 0.0 {
                    t.powf(1.0 + self.curve * 4.0)
                } else if self.curve < 0.0 {
                    1.0 - (1.0 - t).powf(1.0 - self.curve * 4.0)
                } else {
                    t
                }
            }
        }
    }
}

/// What [`AutomationLane::fill`] wrote.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fill {
    /// The lane has no points; the output was not touched (use the parameter's own value).
    Empty,
    /// Every written frame holds exactly this value (fast path for the caller).
    Constant(f32),
    /// The written frames may differ.
    Varying,
}

/// Segment hint for sequential [`AutomationLane::fill`] calls. Any value is valid (a stale hint
/// only costs a binary search); keep one per lane per playback stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaneCursor {
    segment: usize,
}

impl LaneCursor {
    /// A cursor at the first segment.
    pub const fn new() -> Self {
        Self { segment: 0 }
    }

    /// Moves the hint back to the first segment (for example after a seek).
    pub fn reset(&mut self) {
        self.segment = 0;
    }

    /// Index of the point that starts the segment last evaluated.
    pub fn segment(&self) -> usize {
        self.segment
    }
}

/// Forward steps tried before falling back to a binary search.
const LINEAR_PROBE: usize = 8;

/// Two values or curves closer than this repeat each other for the real-time writers.
const REPEAT_EPSILON: f32 = 1.0e-5;
/// Two beats closer than this are the same position for the real-time writers.
const SAME_BEAT: f64 = 1.0e-9;

/// Result of [`AutomationLane::punch_realtime`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Punch {
    /// `false` when the point at the end of the step could not be stored (lane full).
    pub stored: bool,
    /// The latest point the step removed, when it removed any.
    pub last_erased: Option<AutomationPoint>,
}

/// A breakpoint lane: points sorted by beat (stable for equal beats).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutomationLane {
    points: Vec<AutomationPoint>,
    /// Steps of a stepped (enum, switch) parameter the lane drives, 0 for a continuous one
    /// ([`Self::with_steps`]).
    steps: u32,
}

/// `value` on `steps` steps: the nearest `n / steps`, clamped to 0..=1; unchanged for 0 steps
/// (a continuous parameter). Real-time safe.
#[allow(
    clippy::cast_precision_loss,
    reason = "step counts of plug-in parameters are far below 2^24"
)]
pub fn snap_to_steps(value: f32, steps: u32) -> f32 {
    if steps == 0 {
        return value;
    }
    let steps = steps as f32;
    (value.clamp(0.0, 1.0) * steps).round() / steps
}

fn sanitise(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

/// Value inside the segment `p -> q` at `beats` (`p.beat < beats <= q.beat`): legacy
/// `prev.value + prev.warp(ratio) * (next.value - prev.value)` with `ratio` rounded to `f32`.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the legacy code evaluates the warp on the f32-rounded segment ratio"
)]
fn segment_value(p: &AutomationPoint, q: &AutomationPoint, beats: f64) -> f32 {
    let ratio = (beats - p.beat) / (q.beat - p.beat);
    let warped = p.warp(ratio as f32);
    p.value + warped * (q.value - p.value)
}

/// `true` when `beats` reads the first point's value: at or before `first_beat`, or NaN (the
/// legacy binary search lands on the first point for NaN).
fn at_or_before(beats: f64, first_beat: f64) -> bool {
    beats <= first_beat || beats.is_nan()
}

/// Length of the leading run of `beats` that satisfies `inside` (at least 1).
fn run_len(beats: &[f64], inside: impl Fn(f64) -> bool) -> usize {
    beats
        .iter()
        .position(|b| !inside(*b))
        .unwrap_or(beats.len())
        .max(1)
}

/// Tracks whether every written value is bitwise equal.
struct ConstTracker {
    first: Option<u32>,
    varying: bool,
}

impl ConstTracker {
    fn new() -> Self {
        Self {
            first: None,
            varying: false,
        }
    }

    fn push(&mut self, value: f32) {
        match self.first {
            None => self.first = Some(value.to_bits()),
            Some(bits) => self.varying |= bits != value.to_bits(),
        }
    }

    fn push_all(&mut self, values: &[f32]) {
        for v in values {
            if self.varying {
                return;
            }
            self.push(*v);
        }
    }

    fn result(&self) -> Fill {
        match (self.varying, self.first) {
            (false, Some(bits)) => Fill::Constant(f32::from_bits(bits)),
            _ => Fill::Varying,
        }
    }
}

impl AutomationLane {
    /// An empty lane.
    pub const fn new() -> Self {
        Self {
            points: Vec::new(),
            steps: 0,
        }
    }

    /// An empty lane with room for `capacity` points.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            points: Vec::with_capacity(capacity),
            steps: 0,
        }
    }

    /// A lane from stored points (project load): points with a non-finite beat are dropped,
    /// non-finite values/curves become 0, and points are sorted by beat (stable, duplicates kept
    /// as stored).
    pub fn from_points(points: impl IntoIterator<Item = AutomationPoint>) -> Self {
        let mut points: Vec<AutomationPoint> = points
            .into_iter()
            .filter(|p| p.beat.is_finite())
            .map(|p| AutomationPoint {
                value: sanitise(p.value),
                curve: sanitise(p.curve),
                ..p
            })
            .collect();
        points.sort_by(|a, b| a.beat.total_cmp(&b.beat));
        Self { points, steps: 0 }
    }

    /// The lane of a stepped parameter with `steps` steps (`ParamRange::Stepped { min, max }`:
    /// `max - min`; 0 = continuous). The plug-in insert that plays the lane sends its values on
    /// the steps, `n / steps`; the points stay as drawn.
    #[must_use]
    pub fn with_steps(mut self, steps: u32) -> Self {
        self.steps = steps;
        self
    }

    /// Steps of the parameter the lane drives (0 = continuous); see [`Self::with_steps`].
    pub const fn steps(&self) -> u32 {
        self.steps
    }

    /// `value` on the lane's steps ([`snap_to_steps`]).
    pub fn snap(&self, value: f32) -> f32 {
        snap_to_steps(value, self.steps)
    }

    /// Reserves room for `additional` more points.
    pub fn reserve(&mut self, additional: usize) {
        self.points.reserve(additional);
    }

    /// The points, sorted by beat.
    pub fn points(&self) -> &[AutomationPoint] {
        &self.points
    }

    /// Number of points.
    pub fn len(&self) -> usize {
        self.points.len()
    }

    /// `true` when the lane has no points.
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Removes every point.
    pub fn clear(&mut self) {
        self.points.clear();
    }

    /// Removes and returns the point at `index`.
    pub fn remove_point(&mut self, index: usize) -> Option<AutomationPoint> {
        (index < self.points.len()).then(|| self.points.remove(index))
    }

    /// Adds a point (legacy `addPoint` rule): the first point at or after `beat` is updated in
    /// place (value and curve; its beat and shape stay) when it lies within
    /// [`MERGE_DISTANCE_BEATS`]; otherwise a new Linear point is inserted. As in the legacy code
    /// the merge only looks forward: an existing point just *before* `beat` is never merged.
    ///
    /// Returns `false` (and changes nothing) for a non-finite `beat`; non-finite values and curves
    /// are stored as 0. May allocate.
    pub fn add_point(&mut self, beat: f64, value: f32, curve: f32) -> bool {
        self.merge_or_insert(beat, value, curve, None)
    }

    /// Like [`add_point`](Self::add_point), but also sets the shape (of the merged or new point).
    pub fn insert_point(&mut self, point: AutomationPoint) -> bool {
        self.merge_or_insert(point.beat, point.value, point.curve, Some(point.shape))
    }

    fn merge_or_insert(
        &mut self,
        beat: f64,
        value: f32,
        curve: f32,
        shape: Option<CurveShape>,
    ) -> bool {
        if !beat.is_finite() {
            return false;
        }
        let (value, curve) = (sanitise(value), sanitise(curve));
        let index = self.points.partition_point(|p| p.beat < beat);
        if let Some(p) = self.points.get_mut(index)
            && (p.beat - beat).abs() < MERGE_DISTANCE_BEATS
        {
            p.value = value;
            p.curve = curve;
            if let Some(shape) = shape {
                p.shape = shape;
            }
        } else {
            self.points.insert(
                index,
                AutomationPoint {
                    beat,
                    value,
                    curve,
                    shape: shape.unwrap_or_default(),
                },
            );
        }
        true
    }

    /// Sets the shape of the first point within [`MERGE_DISTANCE_BEATS`] of `beat` (the 1.x rule
    /// when a project is loaded). Returns `false` when there is none.
    pub fn set_shape_near(&mut self, beat: f64, shape: CurveShape) -> bool {
        match self
            .points
            .iter_mut()
            .find(|p| (p.beat - beat).abs() < MERGE_DISTANCE_BEATS)
        {
            Some(p) => {
                p.shape = shape;
                true
            }
            None => false,
        }
    }

    /// An empty lane with room for [`REALTIME_POINT_CAPACITY`] points, ready for the real-time
    /// writers below.
    pub fn with_realtime_capacity() -> Self {
        Self::with_capacity(REALTIME_POINT_CAPACITY)
    }

    /// Makes room for [`REALTIME_POINT_CAPACITY`] points in total (lanes are reserved on a control
    /// thread so that automation
    /// recording never grows them on the audio thread). May allocate.
    pub fn reserve_realtime(&mut self) {
        self.points
            .reserve(REALTIME_POINT_CAPACITY.saturating_sub(self.points.len()));
    }

    /// Number of points the lane holds without allocating.
    pub fn capacity(&self) -> usize {
        self.points.capacity()
    }

    /// Inserts `point` at `index` unless the reserved capacity is used up. Never allocates.
    fn insert_bounded(&mut self, index: usize, point: AutomationPoint) -> bool {
        if self.points.len() >= self.points.capacity() {
            return false;
        }
        self.points.insert(index, point);
        true
    }

    /// [`add_point`](Self::add_point) for the audio thread: never
    /// grows the lane. A point at or after the last one that repeats its value and curve is
    /// dropped (a held control does not fill the lane).
    ///
    /// Returns `false` when the point was not stored: the reserved capacity is full, or `beat`
    /// is not finite. Real-time safe.
    pub fn add_point_realtime(&mut self, beat: f64, value: f32, curve: f32) -> bool {
        if !beat.is_finite() {
            return false;
        }
        let (value, curve) = (sanitise(value), sanitise(curve));
        if let Some(last) = self.points.last()
            && beat >= last.beat
            && (last.value - value).abs() < REPEAT_EPSILON
            && (last.curve - curve).abs() < REPEAT_EPSILON
        {
            return true;
        }
        let index = self.points.partition_point(|p| p.beat < beat);
        if let Some(p) = self.points.get_mut(index)
            && (p.beat - beat).abs() < MERGE_DISTANCE_BEATS
        {
            p.value = value;
            p.curve = curve;
            return true;
        }
        self.insert_bounded(
            index,
            AutomationPoint {
                beat,
                value,
                curve,
                shape: CurveShape::Linear,
            },
        )
    }

    /// Inserts a Linear point keeping the order; a point at
    /// the same beat takes the value instead. Never grows the lane: `false` when the reserved
    /// capacity is full or `beat` is not finite. Real-time safe.
    pub fn insert_sorted_realtime(&mut self, beat: f64, value: f32) -> bool {
        if !beat.is_finite() {
            return false;
        }
        let value = sanitise(value);
        let index = self.points.partition_point(|p| p.beat < beat);
        if let Some(p) = self.points.get_mut(index)
            && (p.beat - beat).abs() < SAME_BEAT
        {
            p.value = value;
            return true;
        }
        self.insert_bounded(index, AutomationPoint::new(beat, value))
    }

    /// One step of a write pass: the points in `(from, to]` are
    /// replaced by one point at `to`. A flat run written by this pass (its points at or after
    /// `pass_start`) stays two points long: the run's last point moves to `to` instead of a new
    /// point being added.
    ///
    /// Never grows the lane; [`Punch::stored`] is `false` when the reserved capacity is full or
    /// a beat is not finite. Real-time safe.
    pub fn punch_realtime(&mut self, from: f64, to: f64, value: f32, pass_start: f64) -> Punch {
        if !(from.is_finite() && to.is_finite()) {
            return Punch::default();
        }
        let value = sanitise(value);
        let first = self.points.partition_point(|p| p.beat <= from);
        let last = first
            + self
                .points
                .get(first..)
                .map_or(0, |tail| tail.partition_point(|p| p.beat <= to));
        let last_erased = if last > first {
            let erased = self.points.get(last - 1).copied();
            // The points are `Copy`: draining moves the tail down and frees nothing.
            self.points.drain(first..last);
            erased
        } else {
            None
        };
        let stored = self.punch_point(first, to, value, pass_start);
        Punch {
            stored,
            last_erased,
        }
    }

    /// Stores the point of a punch at `to`; `pos` is the index it would be inserted at.
    fn punch_point(&mut self, pos: usize, to: f64, value: f32, pass_start: f64) -> bool {
        if pos >= 1
            && let Some(prev) = self.points.get_mut(pos - 1)
            && (prev.beat - to).abs() < SAME_BEAT
        {
            prev.value = value;
            return true;
        }
        if pos >= 2
            && let Some(&[before, prev]) = self.points.get(pos - 2..pos)
            && prev.beat >= pass_start - SAME_BEAT
            && (prev.value - value).abs() < REPEAT_EPSILON
            && (before.value - value).abs() < REPEAT_EPSILON
            && let Some(run_end) = self.points.get_mut(pos - 1)
        {
            run_end.beat = to;
            run_end.curve = 0.0;
            return true;
        }
        self.insert_bounded(pos, AutomationPoint::new(to, value))
    }

    /// Value at `beats`: the first point's value at or before it, the last
    /// point's value at or after it, the warped segment value in between. `None` for an empty
    /// lane. Real-time safe (binary search).
    pub fn value_at(&self, beats: f64) -> Option<f32> {
        let first = self.points.first()?;
        let last = self.points.last()?;
        if at_or_before(beats, first.beat) {
            return Some(first.value);
        }
        if beats >= last.beat {
            return Some(last.value);
        }
        let index = self.points.partition_point(|p| p.beat < beats);
        match (
            self.points.get(index.wrapping_sub(1)),
            self.points.get(index),
        ) {
            (Some(p), Some(q)) => Some(segment_value(p, q, beats)),
            _ => Some(last.value),
        }
    }

    /// Segment containing `beats` (`points[s].beat < beats <= points[s + 1].beat`), using and
    /// updating the cursor hint. Precondition: `first.beat < beats < last.beat`.
    fn locate(&self, beats: f64, cursor: &mut LaneCursor) -> usize {
        let points = &self.points;
        let last_segment = points.len().saturating_sub(2);
        let search = || points.partition_point(|p| p.beat < beats).saturating_sub(1);
        let mut segment = cursor.segment.min(last_segment);
        if points.get(segment).is_some_and(|p| p.beat < beats) {
            let mut steps = 0;
            while segment < last_segment && points.get(segment + 1).is_some_and(|p| p.beat < beats)
            {
                segment += 1;
                steps += 1;
                if steps == LINEAR_PROBE {
                    segment = search();
                    break;
                }
            }
        } else {
            segment = search();
        }
        cursor.segment = segment;
        segment
    }

    /// Evaluates the lane at every beat position of `beats` into `out`
    /// (`out[i] == value_at(beats[i])`, bit for bit).
    ///
    /// `beats` normally comes from [`fill_sample_beats`] and is shared by every lane of the
    /// segment; the cursor makes sequential calls O(frames + points crossed). Stretches before
    /// the first point, after the last point or on a flat segment are filled without evaluating
    /// the curve. `beats` and `out` should have equal lengths (debug builds assert; otherwise
    /// the shorter length is used). Returns [`Fill::Empty`] (and leaves `out` untouched) for an
    /// empty lane. Allocation-free and real-time safe.
    pub fn fill(&self, beats: &[f64], cursor: &mut LaneCursor, out: &mut [f32]) -> Fill {
        debug_assert_eq!(
            beats.len(),
            out.len(),
            "AutomationLane::fill length mismatch"
        );
        let n = beats.len().min(out.len());
        let (beats, out) = (&beats[..n], &mut out[..n]);
        let points = self.points.as_slice();
        let (Some(first), Some(last)) = (points.first(), points.last()) else {
            return Fill::Empty;
        };
        let mut tracker = ConstTracker::new();
        let mut i = 0;
        while i < n {
            let rest_beats = &beats[i..];
            let rest_out = &mut out[i..];
            let b = rest_beats[0];
            let len = if at_or_before(b, first.beat) {
                let len = run_len(rest_beats, |x| at_or_before(x, first.beat));
                rest_out[..len].fill(first.value);
                tracker.push(first.value);
                len
            } else if b >= last.beat {
                let len = run_len(rest_beats, |x| x >= last.beat);
                rest_out[..len].fill(last.value);
                tracker.push(last.value);
                len
            } else {
                let segment = self.locate(b, cursor);
                let (Some(p), Some(q)) = (points.get(segment), points.get(segment + 1)) else {
                    debug_assert!(false, "AutomationLane::fill: segment out of range");
                    rest_out.fill(last.value);
                    return Fill::Varying;
                };
                // The last segment is open at its end: `beats >= last.beat` reads `last.value`.
                let closed_end = segment + 2 < points.len();
                let len = run_len(rest_beats, |x| {
                    x > p.beat && (x < q.beat || (closed_end && x <= q.beat))
                });
                let run = &mut rest_out[..len];
                if p.value.to_bits() == q.value.to_bits() {
                    // Flat segment: `p + warp(t) * (+0.0)` with a finite `warp(t) >= 0` is
                    // `p + 0.0` for every `t`, which is what `value_at` returns.
                    let v = p.value + 0.0;
                    run.fill(v);
                    tracker.push(v);
                } else {
                    for (o, x) in run.iter_mut().zip(&rest_beats[..len]) {
                        *o = segment_value(p, q, *x);
                    }
                    tracker.push_all(run);
                }
                len
            };
            i += len;
        }
        tracker.result()
    }

    /// Legacy block-rate evaluation: the value at `block_start_beats` for every frame of `out`.
    /// Returns [`Fill::Empty`] (and leaves `out` untouched) for an empty lane.
    pub fn fill_block_rate(&self, block_start_beats: f64, out: &mut [f32]) -> Fill {
        match self.value_at(block_start_beats) {
            Some(v) => {
                out.fill(v);
                Fill::Constant(v)
            }
            None => Fill::Empty,
        }
    }
}

/// Writes the beat position of timeline samples `start_sample, start_sample + 1, …` into `out`
/// (`map.samples_to_beats(start_sample + i)`): the shared input of [`AutomationLane::fill`].
/// Per-sample conversion keeps every value independent of the block partition.
pub fn fill_sample_beats(map: &TempoMap, start_sample: i64, out: &mut [f64]) {
    let mut sample = start_sample;
    for b in out {
        *b = map.samples_to_beats(sample);
        sample = sample.saturating_add(1);
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "these tests check bit-exact values on purpose"
)]
mod tests {
    use super::*;
    use crate::tempo::{TempoPoint, TempoShape};
    use hyperion_core::TimeSignature;

    fn bits(x: f32) -> u32 {
        x.to_bits()
    }

    #[test]
    fn stepped_values_round_to_the_nearest_step_and_the_lane_keeps_its_steps() {
        assert_eq!(snap_to_steps(0.37, 0), 0.37);
        assert_eq!(snap_to_steps(0.37, 2), 0.5);
        assert_eq!(snap_to_steps(0.24, 2), 0.0);
        assert_eq!(snap_to_steps(0.9, 1), 1.0);
        assert_eq!(snap_to_steps(1.7, 4), 1.0);
        assert_eq!(snap_to_steps(-0.2, 4), 0.0);
        assert_eq!(snap_to_steps(2.0 / 3.0, 3), 2.0 / 3.0);
        let lane = AutomationLane::from_points([AutomationPoint::new(0.0, 0.3)]).with_steps(2);
        assert_eq!(lane.clone().steps(), 2);
        assert_eq!(lane.snap(0.3), 0.5);
        // The points stay as drawn.
        assert_eq!(lane.value_at(0.0), Some(0.3));
        assert_eq!(AutomationLane::new().steps(), 0);
    }

    fn close(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    fn point(beat: f64, value: f32, curve: f32, shape: CurveShape) -> AutomationPoint {
        AutomationPoint {
            beat,
            value,
            curve,
            shape,
        }
    }

    /// A lane exercising every shape, flat segments, signed zeros and duplicate beats.
    fn rich_lane() -> AutomationLane {
        AutomationLane::from_points([
            point(1.0, 0.2, 0.0, CurveShape::Linear),
            point(2.0, 0.9, 0.7, CurveShape::Linear),
            point(3.0, 0.1, -0.6, CurveShape::Linear),
            point(4.0, 0.1, 0.0, CurveShape::Bezier),
            point(5.0, 0.1, 0.3, CurveShape::Step),
            point(6.0, 0.8, 0.0, CurveShape::Smooth),
            point(6.5, -0.0, 0.0, CurveShape::Linear),
            point(7.0, -0.0, 0.0, CurveShape::Step),
            point(7.0, 0.5, 0.0, CurveShape::Step),
            point(8.0, 1.0, -1.0, CurveShape::Bezier),
            point(9.5, 0.25, 1.0, CurveShape::Bezier),
            point(11.0, 0.0, 0.0, CurveShape::Linear),
        ])
    }

    #[test]
    fn warp_shapes() {
        let lin = point(0.0, 0.0, 0.0, CurveShape::Linear);
        assert_eq!(bits(lin.warp(0.3)), bits(0.3));
        let tense = point(0.0, 0.0, 0.5, CurveShape::Linear);
        assert_eq!(bits(tense.warp(0.5)), bits(0.5f32.powf(3.0)));
        let slack = point(0.0, 0.0, -0.5, CurveShape::Linear);
        assert_eq!(bits(slack.warp(0.5)), bits(1.0 - 0.5f32.powf(3.0)));
        let step = point(0.0, 0.0, 0.0, CurveShape::Step);
        assert_eq!(bits(step.warp(0.999_999)), 0);
        assert_eq!(bits(step.warp(1.0)), bits(1.0));
        let smooth = point(0.0, 0.0, 0.0, CurveShape::Smooth);
        assert_eq!(bits(smooth.warp(0.5)), bits(0.5));
        assert!(close(smooth.warp(0.25), 0.156_25, 1e-7));
        // Bezier without tension is (numerically) a straight line; tension leans it.
        let bez = point(0.0, 0.0, 0.0, CurveShape::Bezier);
        for i in 0..=10 {
            let t = i as f32 / 10.0;
            assert!(close(bez.warp(t), t, 1e-6));
        }
        let out = point(0.0, 0.0, 1.0, CurveShape::Bezier);
        let inn = point(0.0, 0.0, -1.0, CurveShape::Bezier);
        assert!(out.warp(0.5) > 0.5 && inn.warp(0.5) < 0.5);
        assert!(close(out.warp(1.0), 1.0, 0.0) && close(inn.warp(0.0), 0.0, 0.0));
    }

    #[test]
    fn shape_indices() {
        assert_eq!(CurveShape::from_index(3), Some(CurveShape::Bezier));
        assert_eq!(CurveShape::from_index(4), None);
        assert_eq!(CurveShape::from_legacy_index(-1), CurveShape::Linear);
        assert_eq!(CurveShape::from_legacy_index(2), CurveShape::Smooth);
        assert_eq!(CurveShape::Step.index(), 1);
        assert_eq!(CurveShape::Bezier.name(), "Bezier");
        let d = AutomationPoint::default();
        assert_eq!(bits(d.value), bits(1.0));
        assert_eq!(d.shape, CurveShape::Linear);
    }

    #[test]
    fn sentinels() {
        for index in [
            PARAM_SLOT_MIX,
            PARAM_SLOT_ENABLED,
            PARAM_INSTRUMENT_VOLUME,
            PARAM_INSTRUMENT_PITCH,
        ] {
            assert!(is_host_parameter(index));
        }
        assert!(!is_host_parameter(-99));
        assert!(!is_host_parameter(-104));
        assert!(!is_host_parameter(0));
        assert_eq!(REALTIME_POINT_CAPACITY, 8192);
    }

    fn beats_of(lane: &AutomationLane) -> Vec<f64> {
        lane.points().iter().map(|p| p.beat).collect()
    }

    #[test]
    fn realtime_capacity_is_reserved_off_the_audio_thread() {
        assert!(AutomationLane::with_realtime_capacity().capacity() >= REALTIME_POINT_CAPACITY);
        let mut lane = AutomationLane::from_points([AutomationPoint::new(1.0, 0.5)]);
        lane.reserve_realtime();
        assert!(lane.capacity() >= REALTIME_POINT_CAPACITY);
        assert_eq!(lane.len(), 1);
    }

    #[test]
    fn add_point_realtime_never_grows_the_lane() {
        let mut lane = AutomationLane::with_capacity(4);
        let capacity = lane.capacity();
        assert!(lane.add_point_realtime(1.0, 0.1, 0.0));
        // A held control: the same value at or after the last point is not stored again.
        assert!(lane.add_point_realtime(1.5, 0.1, 0.0));
        assert!(lane.add_point_realtime(1.0, 0.1, 0.0));
        assert_eq!(lane.len(), 1);
        // The same value with another curve is a new point.
        assert!(lane.add_point_realtime(2.0, 0.1, 0.5));
        // A point within the merge distance ahead takes the value (legacy forward merge).
        assert!(lane.add_point_realtime(2.0 - 0.0005, 0.7, 0.0));
        assert_eq!(beats_of(&lane), [1.0, 2.0]);
        assert_eq!(lane.points()[1].value, 0.7);
        // Out of order points are inserted in place.
        assert!(lane.add_point_realtime(0.5, 0.3, 0.0));
        assert_eq!(beats_of(&lane), [0.5, 1.0, 2.0]);
        assert!(!lane.add_point_realtime(f64::NAN, 0.3, 0.0));
        assert!(lane.add_point_realtime(3.0, f32::INFINITY, 0.0));
        assert_eq!(lane.points()[3].value, 0.0);

        // Fill up: further points are refused and the lane keeps its storage.
        let (mut beat, mut value) = (4.0, 0.2);
        while lane.len() < capacity {
            assert!(lane.add_point_realtime(beat, value, 0.0));
            beat += 1.0;
            value = 1.0 - value;
        }
        assert!(!lane.add_point_realtime(beat, 0.99, 0.0));
        assert!(!lane.insert_sorted_realtime(beat, 0.99));
        assert!(!lane.punch_realtime(beat, beat + 1.0, 0.99, 0.0).stored);
        assert_eq!((lane.len(), lane.capacity()), (capacity, capacity));
        // Updating an existing point still works on a full lane.
        assert!(lane.add_point_realtime(0.5, 0.9, 0.0));
        assert!(lane.insert_sorted_realtime(1.0, 0.8));
        assert_eq!(lane.points()[0].value, 0.9);
        assert_eq!(lane.points()[1].value, 0.8);
    }

    #[test]
    fn insert_sorted_realtime_keeps_order_and_replaces_only_the_same_beat() {
        let mut lane = AutomationLane::with_capacity(8);
        for beat in [2.0, 0.0, 1.0] {
            assert!(lane.insert_sorted_realtime(beat, 0.5));
        }
        assert_eq!(beats_of(&lane), [0.0, 1.0, 2.0]);
        // Unlike `add_point`, a point 0.0005 beat away is a point of its own.
        assert!(lane.insert_sorted_realtime(1.0 - 0.0005, 0.2));
        assert_eq!(lane.len(), 4);
        assert!(lane.insert_sorted_realtime(1.0, 0.9));
        assert_eq!(lane.len(), 4);
        assert_eq!(lane.points()[2].value, 0.9);
        assert!(!lane.insert_sorted_realtime(f64::INFINITY, 0.9));
    }

    #[test]
    fn punch_realtime_replaces_the_points_it_passes_over() {
        let mut lane = AutomationLane::with_capacity(16);
        for beat in [0.0, 1.0, 1.5, 2.0, 3.0] {
            lane.add_point(beat, 0.25, 0.3);
        }
        // (1.0, 2.0]: the points at 1.5 and 2.0 go, the one at 1.0 stays.
        let punch = lane.punch_realtime(1.0, 2.0, 0.8, 1.0);
        assert!(punch.stored);
        assert_eq!(punch.last_erased.map(|p| p.beat), Some(2.0));
        assert_eq!(beats_of(&lane), [0.0, 1.0, 2.0, 3.0]);
        assert_eq!(lane.points()[2].value, 0.8);
        assert_eq!(lane.points()[2].curve, 0.0);

        // Nothing in the range: nothing erased. The value differs, so a point is added.
        let punch = lane.punch_realtime(2.0, 2.1, 0.6, 1.0);
        assert_eq!(
            punch,
            Punch {
                stored: true,
                last_erased: None
            }
        );
        // The same value again starts a flat run (two points), which then only stretches.
        assert!(lane.punch_realtime(2.1, 2.2, 0.6, 1.0).stored);
        assert_eq!(beats_of(&lane), [0.0, 1.0, 2.0, 2.1, 2.2, 3.0]);
        for step in 3..9 {
            let (from, to) = (2.0 + f64::from(step - 1) * 0.1, 2.0 + f64::from(step) * 0.1);
            assert!(lane.punch_realtime(from, to, 0.6, 1.0).stored);
        }
        assert_eq!(lane.len(), 6);
        assert!((lane.points()[4].beat - 2.8).abs() < 1e-9);
        // A punch that ends on the point before it only updates that point.
        let end = lane.points()[4].beat;
        assert!(lane.punch_realtime(end, end, 0.4, 1.0).stored);
        assert_eq!(lane.len(), 6);
        assert_eq!(lane.points()[4].value, 0.4);

        // Flat points from before the pass are not stretched: they are the original curve.
        let mut lane = AutomationLane::with_capacity(8);
        lane.add_point(0.0, 0.5, 0.0);
        lane.add_point(1.0, 0.5, 0.0);
        assert!(lane.punch_realtime(1.0, 1.1, 0.5, 1.05).stored);
        assert_eq!(beats_of(&lane), [0.0, 1.0, 1.1]);
        assert!(!lane.punch_realtime(f64::NAN, 1.2, 0.5, 1.05).stored);
    }

    #[test]
    fn add_point_follows_legacy_merge_rule() {
        let mut lane = AutomationLane::new();
        assert!(lane.add_point(1.0, 0.5, 0.0));
        assert!(lane.insert_point(point(2.0, 0.7, 0.2, CurveShape::Smooth)));
        // Within 0.001 *before* an existing point: merged into it (beat and shape kept).
        assert!(lane.add_point(1.999_5, 0.1, 0.3));
        assert_eq!(lane.len(), 2);
        let p = lane.points()[1];
        assert!(close(p.value, 0.1, 0.0) && close(p.curve, 0.3, 0.0));
        assert!((p.beat - 2.0).abs() < 1e-12);
        assert_eq!(p.shape, CurveShape::Smooth);
        // Within 0.001 *after* an existing point: the legacy rule inserts a new point.
        assert!(lane.add_point(1.000_5, 0.9, 0.0));
        assert_eq!(lane.len(), 3);
        // Sorted insertion.
        lane.add_point(0.5, 0.0, 0.0);
        let beats: Vec<f64> = lane.points().iter().map(|p| p.beat).collect();
        assert!(beats.windows(2).all(|w| w[0] <= w[1]));
        // insert_point overwrites the shape on merge.
        lane.insert_point(point(1.999_8, 0.4, 0.0, CurveShape::Step));
        assert_eq!(lane.len(), 4);
        assert_eq!(lane.points()[3].shape, CurveShape::Step);
        // Invalid input.
        assert!(!lane.add_point(f64::NAN, 1.0, 0.0));
        lane.add_point(3.0, f32::NAN, f32::INFINITY);
        let last = lane.points()[lane.len() - 1];
        assert!(close(last.value, 0.0, 0.0) && close(last.curve, 0.0, 0.0));
        // Shape by beat (project load rule).
        assert!(lane.set_shape_near(3.000_4, CurveShape::Bezier));
        assert_eq!(lane.points()[lane.len() - 1].shape, CurveShape::Bezier);
        assert!(!lane.set_shape_near(10.0, CurveShape::Step));
        assert_eq!(lane.remove_point(0).map(|p| p.beat), Some(0.5));
        assert_eq!(lane.remove_point(99), None);
        lane.clear();
        assert!(lane.is_empty());
    }

    #[test]
    fn value_at_matches_legacy() {
        let empty = AutomationLane::new();
        assert_eq!(empty.value_at(1.0), None);
        let lane = rich_lane();
        assert_eq!(lane.value_at(0.0).map(bits), Some(bits(0.2)));
        assert_eq!(lane.value_at(1.0).map(bits), Some(bits(0.2)));
        assert_eq!(lane.value_at(f64::NAN).map(bits), Some(bits(0.2)));
        assert_eq!(lane.value_at(11.0).map(bits), Some(bits(0.0)));
        assert_eq!(lane.value_at(100.0).map(bits), Some(bits(0.0)));
        // Linear without tension at the midpoint, exact legacy arithmetic.
        let expected = 0.2f32 + 0.5f32 * (0.9 - 0.2);
        assert_eq!(lane.value_at(1.5).map(bits), Some(bits(expected)));
        // Step holds until the next point.
        assert_eq!(lane.value_at(5.9).map(bits), Some(bits(0.1)));
        assert_eq!(
            lane.value_at(6.0).map(bits),
            Some(bits(0.1f32 + 1.0 * (0.8 - 0.1)))
        );
        // Duplicate beat 7.0: the zero-length segment is skipped.
        assert_eq!(lane.value_at(7.0).map(bits), Some(bits(0.0)));
        assert_eq!(lane.value_at(7.5).map(bits), Some(bits(0.5)));
        let single = AutomationLane::from_points([AutomationPoint::new(4.0, 0.3)]);
        assert_eq!(single.value_at(-1.0).map(bits), Some(bits(0.3)));
        assert_eq!(single.value_at(9.0).map(bits), Some(bits(0.3)));
    }

    #[test]
    fn fill_matches_value_at_bitwise() {
        let lane = rich_lane();
        // Monotone grid, a reversed grid, NaN and random jumps, with stale cursors.
        let mut grids: Vec<Vec<f64>> = Vec::new();
        grids.push((0..2400).map(|i| f64::from(i) * 0.005).collect());
        grids.push((0..2400).rev().map(|i| f64::from(i) * 0.005).collect());
        let mut seed: u32 = 7;
        grids.push(
            (0..3000)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if seed.is_multiple_of(97) {
                        f64::NAN
                    } else {
                        f64::from(seed >> 8) / f64::from(1u32 << 24) * 13.0 - 1.0
                    }
                })
                .collect(),
        );
        // Exact point positions.
        grids.push(lane.points().iter().map(|p| p.beat).collect());
        for beats in &grids {
            for start_segment in [0usize, 3, 9, 1000] {
                let mut cursor = LaneCursor {
                    segment: start_segment,
                };
                let mut out = vec![f32::NAN; beats.len()];
                lane.fill(beats, &mut cursor, &mut out);
                for (b, v) in beats.iter().zip(&out) {
                    let expected = lane.value_at(*b).unwrap();
                    assert_eq!(bits(*v), bits(expected), "beat {b}");
                }
            }
        }
    }

    #[test]
    fn fill_hints() {
        let lane = rich_lane();
        let mut cursor = LaneCursor::new();
        let mut out = [0.0f32; 4];
        assert_eq!(
            lane.fill(&[-3.0, 0.0, 0.5, 1.0], &mut cursor, &mut out),
            Fill::Constant(0.2)
        );
        assert_eq!(
            lane.fill(&[11.0, 12.0, 13.0, 14.0], &mut cursor, &mut out),
            Fill::Constant(0.0)
        );
        // Flat segment 3..4 (0.1 -> 0.1).
        assert_eq!(
            lane.fill(&[3.1, 3.2, 3.3, 3.4], &mut cursor, &mut out),
            Fill::Constant(0.1)
        );
        assert_eq!(
            lane.fill(&[1.1, 1.2, 1.3, 1.4], &mut cursor, &mut out),
            Fill::Varying
        );
        // Step segment before its end: constant although the segment is not flat.
        assert_eq!(
            lane.fill(&[5.1, 5.2, 5.3, 5.4], &mut cursor, &mut out),
            Fill::Constant(0.1)
        );
        let empty = AutomationLane::new();
        let mut untouched = [9.0f32; 2];
        assert_eq!(
            empty.fill(&[0.0, 1.0], &mut cursor, &mut untouched),
            Fill::Empty
        );
        assert_eq!(untouched, [9.0, 9.0]);
        assert_eq!(empty.fill_block_rate(0.0, &mut untouched), Fill::Empty);
    }

    #[test]
    fn fill_is_block_size_independent_with_tempo_ramp() {
        let map = TempoMap::build(
            48_000.0,
            120.0,
            TimeSignature::COMMON,
            &[
                TempoPoint {
                    beat: 0.0,
                    bpm: 120.0,
                    shape: TempoShape::Ramp,
                },
                TempoPoint {
                    beat: 8.0,
                    bpm: 170.0,
                    shape: TempoShape::Step,
                },
            ],
            &[],
        );
        let lane = rich_lane();
        let start = -3000i64;
        let total = 240_000usize;
        let mut reference_beats = vec![0.0f64; total];
        fill_sample_beats(&map, start, &mut reference_beats);
        let mut reference = vec![0.0f32; total];
        lane.fill(&reference_beats, &mut LaneCursor::new(), &mut reference);

        let mut seed: u32 = 3;
        for size in [1usize, 7, 32, 64, 512, 0] {
            let mut cursor = LaneCursor::new();
            let mut out = vec![0.0f32; total];
            let mut beats = vec![0.0f64; 4096];
            let mut pos = 0usize;
            while pos < total {
                let n = if size == 0 {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 16) as usize % 1500 + 1
                } else {
                    size
                }
                .min(total - pos);
                let at = start + i64::try_from(pos).unwrap();
                fill_sample_beats(&map, at, &mut beats[..n]);
                lane.fill(&beats[..n], &mut cursor, &mut out[pos..pos + n]);
                pos += n;
            }
            assert!(
                reference
                    .iter()
                    .zip(&out)
                    .all(|(a, b)| bits(*a) == bits(*b)),
                "block size {size}"
            );
        }
        // Every frame equals the point evaluation at its own beat.
        for (i, v) in reference.iter().enumerate().step_by(97) {
            assert_eq!(bits(*v), bits(lane.value_at(reference_beats[i]).unwrap()));
        }
    }

    #[test]
    fn legacy_block_rate_holds_block_start_value() {
        let lane = rich_lane();
        let mut out = [0.0f32; 64];
        assert_eq!(
            lane.fill_block_rate(1.5, &mut out),
            Fill::Constant(lane.value_at(1.5).unwrap())
        );
        assert!(
            out.iter()
                .all(|v| bits(*v) == bits(lane.value_at(1.5).unwrap()))
        );
    }

    #[test]
    fn sample_beats_follow_the_tempo_map() {
        let map = TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON);
        let mut beats = [0.0f64; 3];
        fill_sample_beats(&map, 24_000, &mut beats);
        assert!((beats[0] - 1.0).abs() < 1e-12);
        assert!((beats[2] - (1.0 + 2.0 / 24_000.0)).abs() < 1e-12);
    }

    /// The curve checks of the 1.x test program ("Curve types"): a lane
    /// from 0 to 1 over four beats.
    #[test]
    fn the_legacy_f6_curve_probe_holds_and_bezier_never_overshoots() {
        let lane = |curve: f32, shape: CurveShape| {
            AutomationLane::from_points([
                point(0.0, 0.0, curve, shape),
                point(4.0, 1.0, 0.0, CurveShape::Linear),
            ])
        };
        let at = |l: &AutomationLane, beat: f64| l.value_at(beat).unwrap();
        // "Linear: straight line" and "Linear tension keeps the old curve".
        assert!(close(at(&lane(0.0, CurveShape::Linear), 1.0), 0.25, 1e-5));
        assert!(close(
            at(&lane(0.5, CurveShape::Linear), 1.0),
            0.25f32.powi(3),
            1e-5
        ));
        // "Step holds until the next point".
        let step = lane(0.0, CurveShape::Step);
        assert_eq!(
            (at(&step, 2.0), at(&step, 3.999), at(&step, 4.0)),
            (0.0, 0.0, 1.0)
        );
        // "Smooth is an S-curve through the middle".
        let smooth = lane(0.0, CurveShape::Smooth);
        assert!(close(at(&smooth, 1.0), 0.156_25, 1e-5) && close(at(&smooth, 2.0), 0.5, 1e-5));
        // "Bezier bends both ways and is straight at 0".
        let straight = at(&lane(0.0, CurveShape::Bezier), 1.0);
        let ease_out = at(&lane(1.0, CurveShape::Bezier), 1.0);
        let ease_in = at(&lane(-1.0, CurveShape::Bezier), 1.0);
        assert!(close(straight, 0.25, 1e-5), "{straight}");
        assert!(ease_out > 0.45 && ease_in < 0.1, "{ease_in} / {ease_out}");
        // "Bezier never overshoots": monotonic and inside 0..=1 at every tension.
        for c in [-1.0, -0.5, 0.5, 1.0] {
            let l = lane(c, CurveShape::Bezier);
            let mut last = -1.0_f32;
            for i in 0..=400 {
                let v = at(&l, f64::from(i) / 100.0);
                assert!(
                    v >= last - 1e-6 && (-1e-6..=1.0 + 1e-6).contains(&v),
                    "curve {c} at {i}: {v} after {last}"
                );
                last = v;
            }
        }
    }
}
