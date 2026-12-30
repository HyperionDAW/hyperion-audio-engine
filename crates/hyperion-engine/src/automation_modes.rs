//! Automation modes of a track: Read, Touch, Latch
//! and Write, for every lane of the track.
//!
//! * Read plays the lanes back.
//! * Touch plays them back; while a control is held ([`TouchRegistry`]) or keeps moving (a
//!   control without gestures) it overwrites the lane, and on release it glides back to the
//!   original curve.
//! * Latch is Touch that keeps writing the last value until Stop once it was touched.
//! * Write overwrites every lane from Play to Stop.
//!
//! A write pass punches out the original points it passes over
//! ([`AutomationLane::punch_realtime`]), so it never leaves old points between its own.
//! [`LaneWriter`] is the per-lane pass state; it runs on the thread that processes the track
//! and neither allocates nor locks: the lanes are reserved on a control thread
//! ([`AutomationLane::reserve_realtime`]).
//!
//! This module is the mode logic only. Running it for the lanes of the compiled plan and
//! handing the written points back to the project is the plan's part.

use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use crate::automation::AutomationLane;

/// Number of Write in 1.x.
pub const WRITE_MODE_WRITE: i32 = 0;
/// Number of Touch in 1.x.
pub const WRITE_MODE_TOUCH: i32 = 1;
/// Number of Latch in 1.x.
pub const WRITE_MODE_LATCH: i32 = 2;

/// Touch hold after the last detected move of a control without gestures.
pub const TOUCH_HOLD_SECONDS: f64 = 0.6;
/// A Touch release glides back to the original curve over this time.
pub const RELEASE_GLIDE_SECONDS: f64 = 0.12;
/// Gap between a pass's anchor (the original value) and its first written point.
pub const ANCHOR_GAP_BEATS: f64 = 0.002;

/// [`TouchRegistry`] key of a track's volume lane.
pub const VOLUME_KEY: i32 = -1;
/// [`TouchRegistry`] key of a track's pan lane.
pub const PAN_KEY: i32 = -2;
/// Touches left open longer than this expire.
pub const TOUCH_EXPIRY_MS: u64 = 60_000;
/// Number of controls that can be held at once.
pub const TOUCH_SLOTS: usize = 64;

const EPSILON: f32 = 1.0e-5;
const SAME_BEAT: f64 = 1.0e-9;
/// A step after a locate that starts later than this past the end of the last one skipped
/// something: tempo changes inside a block stay well below it.
const JUMP_BEATS: f64 = 1.0e-2;

/// [`TouchRegistry`] key of a slot parameter lane (legacy encoding; the host sentinels
/// `-100..=-103` map to distinct keys). A parameter up to 998999 of a slot up to 2145 has a key
/// of its own; past that the key stays inside the range of the type.
pub const fn parameter_key(slot: i32, parameter: i32) -> i32 {
    slot.saturating_add(1)
        .saturating_mul(1_000_000)
        .saturating_add(parameter.saturating_add(1000))
}

/// First [`TouchRegistry`] key of the send level lanes: [`send_key`] counts down from here,
/// clear of the fader and pan keys and of every [`parameter_key`] (those are positive).
pub const SEND_KEY_BASE: i32 = -1_000_000;

/// [`TouchRegistry`] key of the level lane of a track's send to `destination` (a track id);
/// `None` for an id past the key range (above 2 146 483 648).
pub const fn send_key(destination: u64) -> Option<i32> {
    // i32::MIN is -2 147 483 648: ids up to 2 146 483 648 fit below the base.
    if destination > (SEND_KEY_BASE as i64 - i32::MIN as i64) as u64 {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "range checked above"
    )]
    Some(SEND_KEY_BASE - destination as i32)
}

/// The destination track id of a [`send_key`]; `None` for every other key.
pub const fn send_destination(key: i32) -> Option<u64> {
    if key > SEND_KEY_BASE {
        return None;
    }
    #[allow(clippy::cast_sign_loss, reason = "not negative: key <= SEND_KEY_BASE")]
    Some((SEND_KEY_BASE as i64 - key as i64) as u64)
}

/// Automation mode of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AutomationMode {
    /// Lanes are neither played nor written.
    Off,
    /// Lanes are played back.
    #[default]
    Read,
    /// Played back; written while a control is held or moving.
    Touch,
    /// Touch that keeps writing until Stop once touched.
    Latch,
    /// Every lane is overwritten from Play to Stop.
    Write,
}

impl AutomationMode {
    /// Mode of the stored track flags. Read together with Write and the
    /// legacy write mode keeps the old meaning (Read wins), so old projects never start
    /// writing.
    pub const fn from_flags(read: bool, write: bool, write_mode: i32) -> Self {
        if write && write_mode == WRITE_MODE_TOUCH {
            Self::Touch
        } else if write && write_mode == WRITE_MODE_LATCH {
            Self::Latch
        } else if read {
            Self::Read
        } else if write {
            Self::Write
        } else {
            Self::Off
        }
    }

    /// The stored track flags of the mode: `(read, write, write_mode)`.
    pub const fn flags(self) -> (bool, bool, i32) {
        let read = matches!(self, Self::Read | Self::Touch | Self::Latch);
        let write = matches!(self, Self::Touch | Self::Latch | Self::Write);
        let write_mode = match self {
            Self::Touch => WRITE_MODE_TOUCH,
            Self::Latch => WRITE_MODE_LATCH,
            _ => WRITE_MODE_WRITE,
        };
        (read, write, write_mode)
    }

    /// `true` for the modes that can write lanes ([`LaneWriter::step`] handles them).
    pub const fn writes(self) -> bool {
        matches!(self, Self::Touch | Self::Latch | Self::Write)
    }

    /// Display name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Read => "Read",
            Self::Touch => "Touch",
            Self::Latch => "Latch",
            Self::Write => "Write",
        }
    }
}

struct TouchEntry {
    track: AtomicI64,
    key: AtomicI32,
    depth: AtomicI32,
    stamp_ms: AtomicU64,
}

impl TouchEntry {
    const fn new() -> Self {
        Self {
            track: AtomicI64::new(0),
            key: AtomicI32::new(0),
            depth: AtomicI32::new(0),
            stamp_ms: AtomicU64::new(0),
        }
    }

    fn held(&self, track: i64, key: i32) -> bool {
        self.depth.load(Ordering::Acquire) > 0
            && self.track.load(Ordering::Relaxed) == track
            && self.key.load(Ordering::Relaxed) == key
    }
}

/// Controls held by the user (a mixer fader drag, a plug-in gesture). Writers are control
/// threads, serialised by a mutex; [`is_touched`](Self::is_touched) is lock-free and is the
/// only call for the audio thread. A control can be held more than once (nested gestures).
pub struct TouchRegistry {
    entries: [TouchEntry; TOUCH_SLOTS],
    writers: Mutex<()>,
    epoch: Instant,
}

impl Default for TouchRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for TouchRegistry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let held = self
            .entries
            .iter()
            .filter(|e| e.depth.load(Ordering::Relaxed) > 0)
            .count();
        f.debug_struct("TouchRegistry")
            .field("held", &held)
            .finish()
    }
}

impl TouchRegistry {
    /// A registry with nothing held.
    pub fn new() -> Self {
        Self {
            entries: [const { TouchEntry::new() }; TOUCH_SLOTS],
            writers: Mutex::new(()),
            epoch: Instant::now(),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// The user took hold of a control. Ignored when [`TOUCH_SLOTS`] controls are already held.
    pub fn begin(&self, track: i64, key: i32) {
        self.begin_at(track, key, self.now_ms());
    }

    fn begin_at(&self, track: i64, key: i32, now_ms: u64) {
        let _guard = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
        let mut free = None;
        for entry in &self.entries {
            let depth = entry.depth.load(Ordering::Relaxed);
            if depth > 0 && entry.held(track, key) {
                entry.stamp_ms.store(now_ms, Ordering::Relaxed);
                entry
                    .depth
                    .store(depth.saturating_add(1), Ordering::Release);
                return;
            }
            if depth <= 0 && free.is_none() {
                free = Some(entry);
            }
        }
        if let Some(entry) = free {
            entry.track.store(track, Ordering::Relaxed);
            entry.key.store(key, Ordering::Relaxed);
            entry.stamp_ms.store(now_ms, Ordering::Relaxed);
            entry.depth.store(1, Ordering::Release);
        }
    }

    /// The user let go of a control (one level of a nested hold).
    pub fn end(&self, track: i64, key: i32) {
        let _guard = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = self.entries.iter().find(|e| e.held(track, key)) {
            entry.depth.fetch_sub(1, Ordering::Release);
        }
    }

    /// Ends every touch of a track (the track was deleted, a plug-in removed mid-gesture).
    pub fn end_all(&self, track: i64) {
        let _guard = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
        for entry in &self.entries {
            if entry.track.load(Ordering::Relaxed) == track {
                entry.depth.store(0, Ordering::Release);
            }
        }
    }

    /// Ends every touch.
    pub fn clear(&self) {
        let _guard = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
        for entry in &self.entries {
            entry.depth.store(0, Ordering::Release);
        }
    }

    /// Ends the touches left open longer than [`TOUCH_EXPIRY_MS`] (a lost release).
    pub fn expire_stale(&self) {
        self.expire_stale_at(self.now_ms());
    }

    fn expire_stale_at(&self, now_ms: u64) {
        let _guard = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
        for entry in &self.entries {
            if entry.depth.load(Ordering::Relaxed) > 0
                && now_ms.saturating_sub(entry.stamp_ms.load(Ordering::Relaxed)) > TOUCH_EXPIRY_MS
            {
                entry.depth.store(0, Ordering::Release);
            }
        }
    }

    /// `true` while the control is held. Lock-free, real-time safe.
    pub fn is_touched(&self, track: i64, key: i32) -> bool {
        self.entries.iter().any(|e| e.held(track, key))
    }
}

/// One block of one lane for [`LaneWriter::step`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LaneStep {
    /// The track's mode.
    pub mode: AutomationMode,
    /// The control is held ([`TouchRegistry::is_touched`]). Ignored in Write mode.
    pub touched: bool,
    /// Beat position of the block.
    pub beat: f64,
    /// Block length in frames.
    pub frames: u32,
    /// Sample rate in Hz.
    pub sample_rate: f64,
    /// Tempo at the block, for the release glide.
    pub bpm: f64,
    /// The playhead jumped here since the lane's last block (a locate, not a loop wrap): a
    /// pass still open ends where it last wrote, so nothing between the two places is erased.
    pub jumped: bool,
}

/// Write-pass state of one lane. Plain data, used only by the
/// thread that processes the lane's track.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LaneWriter {
    /// Value this lane last wrote or applied.
    last_set: f32,
    /// What the control reported right after.
    last_read: f32,
    has_applied: bool,
    /// Inside a write pass.
    writing: bool,
    /// Latch: touched once since Play.
    latched: bool,
    last_write_beat: f64,
    /// Where the block written last ends.
    next_beat: f64,
    pass_start_beat: f64,
    /// Touch hold left after the last detected move, in frames.
    hold_frames: u32,
    /// The last original point the pass overwrote, when there is one.
    base: Option<(f64, f32)>,
    pre_touch_value: f32,
}

impl LaneWriter {
    /// A lane outside a pass.
    pub const fn new() -> Self {
        Self {
            last_set: 0.0,
            last_read: 0.0,
            has_applied: false,
            writing: false,
            latched: false,
            last_write_beat: 0.0,
            next_beat: 0.0,
            pass_start_beat: 0.0,
            hold_frames: 0,
            base: None,
            pre_touch_value: 0.0,
        }
    }

    /// `true` inside a write pass.
    pub const fn is_writing(&self) -> bool {
        self.writing
    }

    /// The original curve at `beat`, past the points the pass removed: interpolated from the
    /// last removed point to the next remaining one.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a 0..=1 ratio; the legacy code blends in f32"
    )]
    fn original_at(&self, lane: &AutomationLane, beat: f64) -> f32 {
        let points = lane.points();
        let next = points.get(points.partition_point(|p| p.beat <= beat));
        match (self.base, next) {
            (Some((base_beat, base_value)), Some(next)) if next.beat > base_beat => {
                let t = ((beat - base_beat) / (next.beat - base_beat)).clamp(0.0, 1.0);
                base_value + t as f32 * (next.value - base_value)
            }
            (_, Some(next)) => next.value,
            (Some((_, base_value)), None) => base_value,
            (None, None) => self.pre_touch_value,
        }
    }

    fn start_pass(&mut self, lane: &mut AutomationLane, beat: f64, live: f32) {
        self.pre_touch_value = if self.has_applied {
            self.last_set
        } else {
            live
        };
        // The last original point at or before the start: the release glides back to the
        // curve interpolated from it.
        let points = lane.points();
        let upper = points.partition_point(|p| p.beat <= beat);
        self.base = upper
            .checked_sub(1)
            .and_then(|i| points.get(i))
            .map(|p| (p.beat, p.value));
        let anchor = (beat - ANCHOR_GAP_BEATS).max(0.0);
        if lane.is_empty() {
            // An empty lane is an implicit constant: pin it before the pass.
            if anchor > SAME_BEAT {
                lane.insert_sorted_realtime(0.0, self.pre_touch_value);
            }
            lane.insert_sorted_realtime(anchor, self.pre_touch_value);
        } else if anchor > SAME_BEAT {
            let value = lane.value_at(anchor).unwrap_or(self.pre_touch_value);
            lane.insert_sorted_realtime(anchor, value);
        }
        self.pass_start_beat = anchor;
        self.last_write_beat = anchor;
        self.writing = true;
    }

    fn finish_pass(&mut self, lane: &mut AutomationLane, release_beat: f64, glide: bool, bpm: f64) {
        if glide {
            let return_beat = release_beat + RELEASE_GLIDE_SECONDS * bpm.max(1.0) / 60.0;
            let points = lane.points();
            let next = points.get(points.partition_point(|p| p.beat <= release_beat));
            if next.is_none_or(|p| p.beat > return_beat + 1.0e-6) {
                let value = self.original_at(lane, return_beat);
                lane.insert_sorted_realtime(return_beat, value);
            }
        }
        self.writing = false;
        self.base = None;
        self.hold_frames = 0;
    }

    /// One block of the lane in Touch, Latch or Write. `live` is the
    /// control's current value; `apply` sets the control from the lane and returns what the
    /// control reads back. Returns `false` and does nothing in Off and Read: the ordinary read
    /// path plays those.
    ///
    /// A control that differs from both the value last applied and its read-back was moved by
    /// the user: in Touch and Latch that holds the pass open for [`TOUCH_HOLD_SECONDS`].
    /// Real-time safe: the lane never grows (points past its reserved capacity are dropped).
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a hold time in frames; the float-to-int cast saturates"
    )]
    pub fn step(
        &mut self,
        lane: &mut AutomationLane,
        step: &LaneStep,
        live: f32,
        apply: impl FnOnce(f32) -> f32,
    ) -> bool {
        if !step.mode.writes() {
            return false;
        }
        let user_moved = self.has_applied
            && (live - self.last_set).abs() > EPSILON
            && (live - self.last_read).abs() > EPSILON;
        let mut active = true;
        if step.mode != AutomationMode::Write {
            if step.touched || user_moved {
                self.hold_frames = (step.sample_rate * TOUCH_HOLD_SECONDS) as u32;
            }
            active = step.touched || self.hold_frames > 0;
            if !step.touched {
                self.hold_frames = self.hold_frames.saturating_sub(step.frames);
            }
            if step.mode == AutomationMode::Latch {
                self.latched |= active;
                active |= self.latched;
            }
        }

        // Loop wrap or a seek backwards, or a locate forwards past material the pass has not
        // reached: the pass ends where it was, and what lies in between stays.
        let back = step.beat < self.last_write_beat - SAME_BEAT;
        let ahead = step.jumped && step.beat > self.next_beat + JUMP_BEATS;
        if self.writing && (back || ahead) {
            self.finish_pass(lane, self.last_write_beat, false, step.bpm);
        }

        if active {
            if !self.writing {
                self.start_pass(lane, step.beat, live);
            }
            let punch =
                lane.punch_realtime(self.last_write_beat, step.beat, live, self.pass_start_beat);
            if let Some(erased) = punch.last_erased {
                self.base = Some((erased.beat, erased.value));
            }
            self.last_write_beat = step.beat;
            self.next_beat = step.beat
                + f64::from(step.frames) / step.sample_rate.max(1.0) * step.bpm.max(0.0) / 60.0;
            self.last_set = live;
            self.last_read = live;
            self.has_applied = true;
            return true;
        }

        if self.writing {
            self.finish_pass(
                lane,
                step.beat,
                step.mode == AutomationMode::Touch,
                step.bpm,
            );
        }
        match lane.value_at(step.beat) {
            Some(value) => {
                self.last_read = apply(value);
                self.last_set = value;
            }
            None => {
                self.last_set = live;
                self.last_read = live;
            }
        }
        self.has_applied = true;
        true
    }

    /// The transport stopped: an open pass ends at its last written beat
    /// without a glide, and Latch lets go. Real-time safe.
    pub fn stop(&mut self, lane: &mut AutomationLane) {
        if self.writing {
            self.finish_pass(lane, self.last_write_beat, false, 0.0);
        }
        self.latched = false;
        self.hold_frames = 0;
        self.has_applied = false;
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "written values are stored unchanged; exact comparisons are the point"
)]
mod tests {
    use super::*;
    use crate::automation::AutomationPoint;

    const SR: f64 = 48_000.0;
    const FRAMES: u32 = 480;
    /// Beats per block at 120 bpm: 480 frames = 10 ms = 0.02 beat.
    const BLOCK_BEATS: f64 = 0.02;

    /// A control: `value` is what the user or the lane last set.
    struct Rig {
        lane: AutomationLane,
        writer: LaneWriter,
        value: f32,
        block: u32,
        /// The next block follows a locate.
        jumped: bool,
    }

    impl Rig {
        fn new(points: &[(f64, f32)], value: f32) -> Self {
            let mut lane = AutomationLane::with_realtime_capacity();
            for (beat, v) in points {
                lane.add_point(*beat, *v, 0.0);
            }
            Self {
                lane,
                writer: LaneWriter::new(),
                value,
                block: 0,
                jumped: false,
            }
        }

        fn locate(&mut self, block: u32) {
            self.block = block;
            self.jumped = true;
        }

        fn beat(&self) -> f64 {
            f64::from(self.block) * BLOCK_BEATS
        }

        /// Beat of the block that ran last.
        fn last_beat(&self) -> f64 {
            f64::from(self.block - 1) * BLOCK_BEATS
        }

        fn run(&mut self, mode: AutomationMode, touched: bool, blocks: u32) {
            for i in 0..blocks {
                let step = LaneStep {
                    mode,
                    touched,
                    beat: self.beat(),
                    frames: FRAMES,
                    sample_rate: SR,
                    bpm: 120.0,
                    jumped: i == 0 && core::mem::take(&mut self.jumped),
                };
                let live = self.value;
                let value = &mut self.value;
                assert!(self.writer.step(&mut self.lane, &step, live, |v| {
                    *value = v;
                    v
                }));
                self.block += 1;
            }
        }

        fn beats(&self) -> Vec<f64> {
            self.lane.points().iter().map(|p| p.beat).collect()
        }

        fn sorted(&self) -> bool {
            self.lane
                .points()
                .windows(2)
                .all(|w| w[0].beat <= w[1].beat)
        }
    }

    #[test]
    fn flags_round_trip_and_read_wins_over_legacy_write() {
        for mode in [
            AutomationMode::Off,
            AutomationMode::Read,
            AutomationMode::Touch,
            AutomationMode::Latch,
            AutomationMode::Write,
        ] {
            let (read, write, write_mode) = mode.flags();
            assert_eq!(AutomationMode::from_flags(read, write, write_mode), mode);
            assert_eq!(
                mode.writes(),
                !matches!(mode, AutomationMode::Off | AutomationMode::Read)
            );
        }
        // Pre-1.2 projects stored Read and Write together: they read.
        assert_eq!(
            AutomationMode::from_flags(true, true, WRITE_MODE_WRITE),
            AutomationMode::Read
        );
        assert_eq!(AutomationMode::Latch.name(), "Latch");
        assert_ne!(parameter_key(0, -100), parameter_key(0, -101));
        assert_ne!(parameter_key(0, 5), parameter_key(1, 5));
    }

    #[test]
    fn touches_nest_expire_and_end_per_track() {
        let reg = TouchRegistry::new();
        assert!(!reg.is_touched(7, VOLUME_KEY));
        reg.begin(7, VOLUME_KEY);
        reg.begin(7, VOLUME_KEY);
        reg.begin(7, PAN_KEY);
        reg.begin(8, VOLUME_KEY);
        reg.end(7, VOLUME_KEY);
        assert!(reg.is_touched(7, VOLUME_KEY), "nested hold");
        reg.end(7, VOLUME_KEY);
        assert!(!reg.is_touched(7, VOLUME_KEY));
        reg.end(7, VOLUME_KEY);
        assert!(
            !reg.is_touched(7, VOLUME_KEY),
            "an extra release is ignored"
        );
        reg.end_all(7);
        assert!(!reg.is_touched(7, PAN_KEY));
        assert!(reg.is_touched(8, VOLUME_KEY));

        reg.begin_at(9, PAN_KEY, 1_000);
        reg.expire_stale_at(1_000 + TOUCH_EXPIRY_MS);
        assert!(reg.is_touched(9, PAN_KEY));
        reg.expire_stale_at(1_001 + TOUCH_EXPIRY_MS);
        assert!(!reg.is_touched(9, PAN_KEY));

        // More holds than slots: the extra ones are ignored, nothing breaks.
        for key in 0..100 {
            reg.begin(1, key);
        }
        assert!(reg.is_touched(1, 0));
        assert!(!reg.is_touched(1, 99));
        reg.clear();
        assert!(!reg.is_touched(1, 0) && !reg.is_touched(8, VOLUME_KEY));
    }

    #[test]
    fn off_and_read_are_left_to_the_read_path() {
        let mut rig = Rig::new(&[(0.0, 0.25)], 0.5);
        let before = rig.lane.clone();
        for mode in [AutomationMode::Off, AutomationMode::Read] {
            let step = LaneStep {
                mode,
                touched: true,
                beat: 1.0,
                frames: FRAMES,
                sample_rate: SR,
                bpm: 120.0,
                jumped: false,
            };
            assert!(!rig.writer.step(&mut rig.lane, &step, 0.5, |v| v));
        }
        assert_eq!(rig.lane, before);
        assert!(!rig.writer.is_writing());
    }

    #[test]
    fn write_overwrites_the_lane_and_keeps_flat_runs_two_points_long() {
        // Original points every half beat; the pass runs over the first two beats.
        let original: Vec<(f64, f32)> = (0..8).map(|i| (f64::from(i) * 0.5, 0.1)).collect();
        let mut rig = Rig::new(&original, 0.8);
        rig.block = 50; // beat 1.0
        rig.run(AutomationMode::Write, false, 50); // up to beat 1.98
        assert!(rig.writer.is_writing());
        assert!(rig.sorted());

        // The originals inside the pass are gone, the ones around it stay.
        let beats = rig.beats();
        assert!(beats.contains(&0.5) && beats.contains(&2.0) && beats.contains(&3.5));
        assert!(!beats.contains(&1.5), "an original point survived the pass");
        // A held control writes a flat run of two points however long it lasts.
        let written: Vec<&AutomationPoint> = rig
            .lane
            .points()
            .iter()
            .filter(|p| p.value == 0.8)
            .collect();
        assert_eq!(written.len(), 2, "{:?}", rig.lane.points());
        assert!((written[0].beat - 1.0).abs() < 1e-9);
        assert_eq!(written[1].beat, rig.last_beat());
        // The anchor just before the pass keeps the original value up to it.
        let anchor = rig.lane.value_at(1.0 - ANCHOR_GAP_BEATS);
        assert_eq!(anchor, Some(0.1));

        // The user moves the control: the new value is written from there.
        rig.value = 0.3;
        rig.run(AutomationMode::Write, false, 10);
        assert_eq!(rig.lane.value_at(rig.last_beat()), Some(0.3));
        assert_eq!(rig.lane.value_at(1.5), Some(0.8));

        // Stop ends the pass without a glide.
        let count = rig.lane.len();
        rig.writer.stop(&mut rig.lane);
        assert!(!rig.writer.is_writing());
        assert_eq!(rig.lane.len(), count);
    }

    /// A locate forwards ends the pass where it last wrote, without a glide: the points in
    /// between stay, and a mode that is still active writes on from the new place.
    #[test]
    fn a_locate_forwards_keeps_the_points_in_between() {
        let original: Vec<(f64, f32)> = (0..20).map(|i| (f64::from(i) * 0.5, 0.1)).collect();
        for (mode, held) in [
            (AutomationMode::Write, false),
            (AutomationMode::Latch, true),
            (AutomationMode::Touch, true),
        ] {
            let mut rig = Rig::new(&original, 0.8);
            rig.block = 50; // beat 1.0
            rig.run(mode, held, 30); // up to beat 1.58
            let end = rig.last_beat();
            rig.locate(300); // beat 6.0
            // Latch stays latched without a hand on the control.
            rig.run(mode, held && mode != AutomationMode::Latch, 30);
            assert!(rig.writer.is_writing(), "{mode:?}");
            assert!(rig.sorted());
            let kept: Vec<f64> = rig
                .lane
                .points()
                .iter()
                .filter(|p| p.beat > end + 1.0e-9 && p.beat < 6.0 - ANCHOR_GAP_BEATS - 1.0e-9)
                .map(|p| p.beat)
                .collect();
            let expected: Vec<f64> = (4..12).map(|i| f64::from(i) * 0.5).collect();
            assert_eq!(kept, expected, "{mode:?}");
            // Both stretches are written.
            assert_eq!(rig.lane.value_at(1.3), Some(0.8), "{mode:?}");
            assert_eq!(rig.lane.value_at(6.3), Some(0.8), "{mode:?}");
            assert_eq!(rig.lane.value_at(4.0), Some(0.1), "{mode:?}");
        }
    }

    /// A tempo map swapped while playing reports a jump as well, but the beat goes on: the
    /// pass does too.
    #[test]
    fn a_jump_to_the_next_beat_goes_on_with_the_pass() {
        let original = [(0.0, 0.1), (4.0, 0.1)];
        let mut plain = Rig::new(&original, 0.8);
        plain.run(AutomationMode::Touch, true, 60);
        let mut jumped = Rig::new(&original, 0.8);
        jumped.run(AutomationMode::Touch, true, 30);
        jumped.locate(30);
        jumped.run(AutomationMode::Touch, true, 30);
        assert_eq!(jumped.lane, plain.lane);
    }

    #[test]
    fn write_on_an_empty_lane_pins_the_value_before_the_pass() {
        let mut rig = Rig::new(&[], 0.6);
        rig.block = 100; // beat 2.0
        rig.run(AutomationMode::Write, false, 1);
        // Start of the timeline and the anchor carry the value before the pass.
        assert_eq!(rig.beats().first(), Some(&0.0));
        assert_eq!(rig.lane.value_at(1.0), Some(0.6));
        rig.value = 0.9;
        rig.run(AutomationMode::Write, false, 5);
        assert_eq!(rig.lane.value_at(rig.last_beat()), Some(0.9));
        assert!(rig.sorted());
    }

    #[test]
    fn touch_plays_back_until_held_then_glides_back_on_release() {
        // A ramp from 0 at beat 0 to 1 at beat 10.
        let mut rig = Rig::new(&[(0.0, 0.0), (10.0, 1.0)], 0.0);
        rig.block = 50;
        rig.run(AutomationMode::Touch, false, 50); // beats 1.0..2.0: playback
        assert!(!rig.writer.is_writing());
        assert_eq!(rig.lane.len(), 2);
        assert!((rig.value - 0.198).abs() < 1e-4, "{}", rig.value);

        // The user holds the fader at 0.9 for a beat.
        rig.value = 0.9;
        rig.run(AutomationMode::Touch, true, 50); // beats 2.0..3.0
        assert!(rig.writer.is_writing());
        assert_eq!(rig.lane.value_at(2.5), Some(0.9));
        assert_eq!(rig.value, 0.9);

        // Release: the pass stays open for the touch hold (60 blocks of 10 ms), then ends and
        // the lane plays again.
        rig.run(AutomationMode::Touch, false, 60);
        assert!(rig.writer.is_writing());
        rig.run(AutomationMode::Touch, false, 1);
        assert!(!rig.writer.is_writing());
        let release = rig.last_beat();
        let glide_end = release + RELEASE_GLIDE_SECONDS * 120.0 / 60.0;
        // The glide lands on the original ramp, which continues untouched after it.
        let landed = rig.lane.value_at(glide_end).unwrap_or(f32::NAN);
        assert!(
            (f64::from(landed) - glide_end / 10.0).abs() < 1e-4,
            "{landed}"
        );
        let later = rig.lane.value_at(6.0).unwrap_or(f32::NAN);
        assert!((later - 0.6).abs() < 1e-4, "{later}");
        assert!(rig.sorted());

        // Playback moves the control along the lane again without starting a pass.
        rig.run(AutomationMode::Touch, false, 100);
        assert!(!rig.writer.is_writing());
        let expected = rig.last_beat() / 10.0;
        assert!((f64::from(rig.value) - expected).abs() < 1e-4);
    }

    #[test]
    fn touch_without_gestures_holds_for_a_moment_after_the_last_move() {
        let mut rig = Rig::new(&[(0.0, 0.2)], 0.2);
        rig.run(AutomationMode::Touch, false, 10);
        assert!(!rig.writer.is_writing());
        // The control moves on its own (MIDI learn, a plug-in window without gestures).
        rig.value = 0.7;
        rig.run(AutomationMode::Touch, false, 1);
        assert!(rig.writer.is_writing());
        // 0.6 s hold = 60 blocks of 10 ms; the block that detected the move counts.
        rig.run(AutomationMode::Touch, false, 58);
        assert!(rig.writer.is_writing());
        rig.run(AutomationMode::Touch, false, 2);
        assert!(!rig.writer.is_writing());
    }

    #[test]
    fn latch_keeps_writing_after_release_until_stop() {
        let mut rig = Rig::new(&[(0.0, 0.2), (8.0, 0.2)], 0.2);
        rig.run(AutomationMode::Latch, false, 20);
        assert!(!rig.writer.is_writing());
        rig.value = 0.5;
        rig.run(AutomationMode::Latch, true, 10);
        rig.run(AutomationMode::Latch, false, 200);
        assert!(rig.writer.is_writing(), "latch let go on release");
        assert_eq!(rig.lane.value_at(rig.last_beat()), Some(0.5));
        rig.writer.stop(&mut rig.lane);
        assert!(!rig.writer.is_writing());
        // After Stop the next Play reads again until the control is touched.
        rig.run(AutomationMode::Latch, false, 5);
        assert!(!rig.writer.is_writing());
    }

    #[test]
    fn a_loop_wrap_ends_the_pass_where_it_was() {
        let mut rig = Rig::new(&[(0.0, 0.1), (4.0, 0.1)], 0.9);
        rig.block = 100;
        rig.run(AutomationMode::Write, false, 50); // beats 2.0..2.98
        let end = rig.last_beat();
        rig.block = 25; // wrap back to beat 0.5
        rig.run(AutomationMode::Write, false, 10);
        assert!(rig.sorted());
        // The first pass still ends where the wrap happened; the second one starts at 0.5.
        assert_eq!(rig.lane.value_at(end), Some(0.9));
        assert_eq!(rig.lane.value_at(0.6), Some(0.9));
        assert_eq!(rig.lane.value_at(0.4), Some(0.1));
    }

    #[test]
    fn a_full_lane_drops_points_without_growing() {
        let mut lane = AutomationLane::with_capacity(6);
        let capacity = lane.capacity();
        let mut writer = LaneWriter::new();
        for block in 0..400u32 {
            let step = LaneStep {
                mode: AutomationMode::Write,
                touched: false,
                beat: 1.0 + f64::from(block) * BLOCK_BEATS,
                frames: FRAMES,
                sample_rate: SR,
                bpm: 120.0,
                jumped: false,
            };
            // A value that changes every block needs one point per block.
            let live = f32::from(u16::try_from(block % 100).unwrap_or(0)) / 100.0;
            assert!(writer.step(&mut lane, &step, live, |v| v));
        }
        assert_eq!(lane.capacity(), capacity);
        assert_eq!(lane.len(), capacity);
        assert!(lane.points().windows(2).all(|w| w[0].beat <= w[1].beat));
    }
}
