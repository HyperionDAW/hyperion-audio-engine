//! Automation writing between the audio thread and the project: which controls the user holds
//! goes in ([`TouchRegistry`]), what the write passes did comes out as a log of lane steps.
//!
//! The plan runs a [`LaneWriter`] for the fader and pan lane of every track whose
//! [`AutomationMode`](crate::automation_modes::AutomationMode) writes, on its own copy of the
//! lane. It cannot hand the lane back (the project's lane lives on the control side), so it
//! logs every step instead; a control thread drains the log ([`AutomationWriteReader`]) and
//! replays the steps on the project's lane with a [`LaneReplay`]. A step is deterministic, so
//! the replay writes the points the audio thread wrote.
//!
//! ```text
//! let (write, mut reader) = automation_write(AUTOMATION_WRITE_CAPACITY);
//! desc.automation_write = Some(write.clone());          // every plan compiled from now on
//! write.touches().begin(touch_track(id), VOLUME_KEY);   // fader grabbed
//! // timer, control thread:
//! reader.drain(|w| replay_of(w.track, w.key).apply(&w.op, project_lane_of(w.track, w.key)));
//! ```
//!
//! The project lanes that are replayed on must be reserved
//! ([`AutomationLane::reserve_realtime`]), like the plan's copies are: a full lane drops the
//! same points on both sides.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hyperion_rt::spsc::{self, Consumer, Producer};

use crate::automation::AutomationLane;
use crate::automation_modes::{LaneStep, LaneWriter, TouchRegistry};
use crate::plan::cell::ExclusiveCell;
use crate::session::TrackId;

/// Log capacity that holds several seconds of steps of a large session between two drains.
pub const AUTOMATION_WRITE_CAPACITY: usize = 16_384;

/// What a [`LaneWriter`] did in one block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LaneWriteOp {
    /// [`LaneWriter::step`] with these arguments; the control took every value it was given.
    Step {
        /// The block.
        step: LaneStep,
        /// The control's value at the block.
        live: f32,
    },
    /// [`LaneWriter::stop`]: the transport stopped.
    Stop,
    /// A touched plug-in parameter without a lane found no spare lane free: the move is not
    /// written (logged once per key and plan; the key names the insert position and the
    /// parameter, [`parameter_key`](crate::automation_modes::parameter_key)). The next plan
    /// has its spares free again. A replay does nothing.
    Unwritten,
}

/// One logged step of one lane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LaneWrite {
    /// The lane's track.
    pub track: TrackId,
    /// The lane: [`VOLUME_KEY`](crate::automation_modes::VOLUME_KEY),
    /// [`PAN_KEY`](crate::automation_modes::PAN_KEY), a plug-in parameter
    /// ([`parameter_key`](crate::automation_modes::parameter_key)) or the level of the track's
    /// send to a destination ([`send_key`](crate::automation_modes::send_key); the value is the
    /// linear send level).
    pub key: i32,
    /// What happened.
    pub op: LaneWriteOp,
}

impl LaneWrite {
    /// The destination track of a send level lane; `None` for every other lane.
    pub fn send_destination(&self) -> Option<TrackId> {
        crate::automation_modes::send_destination(self.key).map(TrackId)
    }
}

/// The [`TouchRegistry`] track number of a track.
pub fn touch_track(track: TrackId) -> i64 {
    i64::try_from(track.0).unwrap_or(i64::MAX)
}

struct Log {
    /// Used by the plan that is processing, after its graph ran: one thread at a time.
    producer: ExclusiveCell<Producer<LaneWrite>>,
    dropped: AtomicU64,
}

/// The audio thread's end of automation writing, set on
/// [`SessionDesc::automation_write`](crate::session::SessionDesc::automation_write). Clones
/// share the touches and the log.
#[derive(Clone)]
pub struct AutomationWrite {
    touches: Arc<TouchRegistry>,
    log: Arc<Log>,
}

impl core::fmt::Debug for AutomationWrite {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AutomationWrite")
            .field("touches", &self.touches)
            .field("dropped", &self.log.dropped.load(Ordering::Relaxed))
            .finish()
    }
}

impl AutomationWrite {
    /// The held controls: the user interface reports grabs and releases here.
    pub fn touches(&self) -> &Arc<TouchRegistry> {
        &self.touches
    }

    /// `true` while the control `key` of `track` is held. Real-time safe.
    pub(crate) fn is_touched(&self, track: TrackId, key: i32) -> bool {
        self.touches.is_touched(touch_track(track), key)
    }

    /// Appends `writes` to the log; what does not fit is counted and lost. Real-time safe.
    pub(crate) fn publish(&self, writes: &[LaneWrite]) {
        if writes.is_empty() {
            return;
        }
        let sent = self
            .log
            .producer
            .try_borrow()
            .map_or(0, |mut producer| producer.push_slice(writes));
        let lost = writes.len().saturating_sub(sent);
        if lost > 0 {
            self.log
                .dropped
                .fetch_add(u64::try_from(lost).unwrap_or(u64::MAX), Ordering::Relaxed);
        }
    }
}

/// The control side's end of the log.
pub struct AutomationWriteReader {
    consumer: Consumer<LaneWrite>,
    log: Arc<Log>,
}

impl core::fmt::Debug for AutomationWriteReader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AutomationWriteReader")
            .field("pending", &self.consumer.len())
            .field("dropped", &self.dropped())
            .finish()
    }
}

impl AutomationWriteReader {
    /// Hands every logged step to `apply`, oldest first.
    pub fn drain(&mut self, mut apply: impl FnMut(LaneWrite)) {
        while let Some(write) = self.consumer.pop() {
            apply(write);
        }
    }

    /// Steps lost because the log was full (drain more often, or make it larger). After a
    /// loss the replayed lanes can differ from what was heard until the pass ends.
    pub fn dropped(&self) -> u64 {
        self.log.dropped.load(Ordering::Relaxed)
    }
}

/// Automation writing for one engine: the plan's end and the control side's end. `capacity`
/// is the number of steps the log holds between two drains (one step per written lane per
/// block; [`AUTOMATION_WRITE_CAPACITY`]).
pub fn automation_write(capacity: usize) -> (AutomationWrite, AutomationWriteReader) {
    let (producer, consumer) = spsc::channel(capacity.max(1));
    let log = Arc::new(Log {
        producer: ExclusiveCell::new(producer),
        dropped: AtomicU64::new(0),
    });
    (
        AutomationWrite {
            touches: Arc::new(TouchRegistry::new()),
            log: Arc::clone(&log),
        },
        AutomationWriteReader { consumer, log },
    )
}

/// Replays the logged steps of one lane on the project's lane (one per track and key).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LaneReplay {
    writer: LaneWriter,
}

impl LaneReplay {
    /// A lane outside a pass.
    pub const fn new() -> Self {
        Self {
            writer: LaneWriter::new(),
        }
    }

    /// `true` inside a write pass.
    pub const fn is_writing(&self) -> bool {
        self.writer.is_writing()
    }

    /// Repeats one logged step on `lane`. Never grows the lane (see the module docs).
    pub fn apply(&mut self, op: &LaneWriteOp, lane: &mut AutomationLane) {
        match op {
            LaneWriteOp::Step { step, live } => {
                self.writer.step(lane, step, *live, |value| value);
            }
            LaneWriteOp::Stop => self.writer.stop(lane),
            LaneWriteOp::Unwritten => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation_modes::{AutomationMode, VOLUME_KEY};

    fn step(beat: f64) -> LaneWriteOp {
        LaneWriteOp::Step {
            step: LaneStep {
                mode: AutomationMode::Write,
                touched: false,
                beat,
                frames: 256,
                sample_rate: 48_000.0,
                bpm: 120.0,
                jumped: false,
            },
            live: 0.5,
        }
    }

    #[test]
    fn the_log_reaches_the_reader_in_order_and_counts_what_it_lost() {
        let (write, mut reader) = automation_write(2);
        let entry = |beat| LaneWrite {
            track: TrackId(3),
            key: VOLUME_KEY,
            op: step(beat),
        };
        write.publish(&[entry(0.0), entry(1.0), entry(2.0)]);
        let mut seen = Vec::new();
        reader.drain(|w| seen.push(w));
        assert_eq!(seen, vec![entry(0.0), entry(1.0)]);
        assert_eq!(reader.dropped(), 1);
        write.clone().publish(&[entry(3.0)]);
        reader.drain(|w| seen.push(w));
        assert_eq!(seen.last(), Some(&entry(3.0)));
    }

    #[test]
    fn touches_are_shared_by_the_clones() {
        let (write, _reader) = automation_write(8);
        let clone = write.clone();
        write.touches().begin(touch_track(TrackId(7)), VOLUME_KEY);
        assert!(clone.is_touched(TrackId(7), VOLUME_KEY));
        assert!(!clone.is_touched(TrackId(8), VOLUME_KEY));
        write.touches().end(touch_track(TrackId(7)), VOLUME_KEY);
        assert!(!clone.is_touched(TrackId(7), VOLUME_KEY));
    }

    #[test]
    fn a_replay_writes_what_the_writer_wrote() {
        let mut heard = AutomationLane::with_realtime_capacity();
        let mut project = AutomationLane::with_realtime_capacity();
        let mut writer = LaneWriter::new();
        let mut replay = LaneReplay::new();
        for block in 0..8 {
            let op = step(f64::from(block) * 0.25);
            if let LaneWriteOp::Step { step, live } = &op {
                writer.step(&mut heard, step, *live, |v| v);
            }
            replay.apply(&op, &mut project);
        }
        assert!(replay.is_writing());
        writer.stop(&mut heard);
        replay.apply(&LaneWriteOp::Stop, &mut project);
        assert!(!replay.is_writing());
        assert!(!project.is_empty());
        assert_eq!(heard.points(), project.points());
    }
}
