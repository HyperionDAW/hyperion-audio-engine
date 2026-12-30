//! The engine-side print tap of an external instrument track (design note, "Print tap").
//!
//! While a [`PrintTap`] is armed and the transport rolls, the processor copies the return it
//! hands to the track's chain (before inserts and fader) into the tap, frame by frame, with the
//! timeline position the frame was heard at and the track's offset. The tap is a preallocated
//! single-producer / single-consumer ring of atomics: the audio thread never allocates or
//! waits; when the control side drains too slowly the frames that do not fit are dropped and
//! counted ([`PrintTap::overflow`]). The control side drains it into a [`PrintTake`] and turns
//! the take into the track's print with [`align_print`]: frame `t` of the result is timeline
//! frame `t`, ready for a [`FrozenTrack`].

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use hyperion_core::AudioBuffer;
use hyperion_rt::AtomicF32;

use super::align_print;
use crate::session::{FrozenTrack, MemoryClipSource};

/// The ring between an external instrument processor (writer) and the control thread
/// (reader). Shared (`Arc`); give the same tap to every processor instance of the track (the
/// insert factory clones the `Arc`).
#[derive(Debug)]
pub struct PrintTap {
    armed: AtomicBool,
    /// A processor is writing (a second instance during a plan swap skips its block).
    writing: AtomicBool,
    /// A drain is running (a second drainer gets nothing).
    reading: AtomicBool,
    /// The track's offset when the last frame was written.
    latency: AtomicU32,
    capacity: u64,
    position: Box<[AtomicI64]>,
    left: Box<[AtomicF32]>,
    right: Box<[AtomicF32]>,
    /// Frames written (writer only).
    head: AtomicU64,
    /// Frames read (reader only).
    tail: AtomicU64,
    overflow: AtomicU64,
}

impl PrintTap {
    /// A disarmed tap holding up to `capacity_frames` undrained frames (drain at least that
    /// often: two seconds of frames for a UI timer). Allocates; control thread.
    #[must_use]
    pub fn new(capacity_frames: u32) -> Arc<Self> {
        let capacity = capacity_frames.max(1) as usize;
        Arc::new(Self {
            armed: AtomicBool::new(false),
            writing: AtomicBool::new(false),
            reading: AtomicBool::new(false),
            latency: AtomicU32::new(0),
            capacity: capacity as u64,
            position: (0..capacity).map(|_| AtomicI64::new(0)).collect(),
            left: (0..capacity).map(|_| AtomicF32::new(0.0)).collect(),
            right: (0..capacity).map(|_| AtomicF32::new(0.0)).collect(),
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            overflow: AtomicU64::new(0),
        })
    }

    /// Starts recording from the next rolling block. Any thread.
    pub fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    /// Stops recording (frames already written stay for the drain). Any thread.
    pub fn disarm(&self) {
        self.armed.store(false, Ordering::Release);
    }

    /// Whether the tap records.
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    /// Frames dropped because the ring was full.
    #[must_use]
    pub fn overflow(&self) -> u64 {
        self.overflow.load(Ordering::Relaxed)
    }

    /// The track's offset (frames) the last written frame carried.
    #[must_use]
    pub fn latency_frames(&self) -> u32 {
        self.latency.load(Ordering::Relaxed)
    }

    /// Writes a block heard at timeline `position` (frame `i` at `position + i`), `latency`
    /// frames late. Audio thread: atomics only. Does nothing while disarmed.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ring indices are below the capacity, which came from a u32"
    )]
    pub(crate) fn write(&self, position: i64, latency: u32, left: &[f32], right: &[f32]) {
        if !self.armed.load(Ordering::Acquire) {
            return;
        }
        if self
            .writing
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        self.latency.store(latency, Ordering::Relaxed);
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let free = self.capacity - (head - tail);
        let frames = left.len().min(right.len()) as u64;
        let fits = frames.min(free);
        for i in 0..fits {
            // Below `capacity`, which came from a u32.
            let slot = ((head + i) % self.capacity) as usize;
            let k = i as usize;
            self.position[slot].store(position + i as i64, Ordering::Relaxed);
            self.left[slot].store(left[k], Ordering::Relaxed);
            self.right[slot].store(right[k], Ordering::Relaxed);
        }
        self.head.store(head + fits, Ordering::Release);
        if fits < frames {
            self.overflow.fetch_add(frames - fits, Ordering::Relaxed);
        }
        self.writing.store(false, Ordering::Release);
    }

    /// Hands every written frame to `frame(position, left, right)` and frees its slot; returns
    /// how many. Control thread; one drainer at a time (a second concurrent call returns 0).
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ring indices are below the capacity, which came from a u32"
    )]
    pub fn drain(&self, mut frame: impl FnMut(i64, f32, f32)) -> usize {
        if self
            .reading
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return 0;
        }
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        for n in tail..head {
            let slot = (n % self.capacity) as usize;
            frame(
                self.position[slot].load(Ordering::Relaxed),
                self.left[slot].load(Ordering::Relaxed),
                self.right[slot].load(Ordering::Relaxed),
            );
        }
        self.tail.store(head, Ordering::Release);
        self.reading.store(false, Ordering::Release);
        usize::try_from(head - tail).unwrap_or(usize::MAX)
    }
}

/// The control side of a print: drains a [`PrintTap`] into a timeline buffer and makes the
/// print from it.
#[derive(Debug)]
pub struct PrintTake {
    tap: Arc<PrintTap>,
    /// Heard position of `left[0]`.
    first: Option<i64>,
    left: Vec<f32>,
    right: Vec<f32>,
    frames: u64,
}

impl PrintTake {
    /// A take on `tap` (arm the tap separately). Control thread.
    #[must_use]
    pub fn new(tap: Arc<PrintTap>) -> Self {
        Self {
            tap,
            first: None,
            left: Vec::new(),
            right: Vec::new(),
            frames: 0,
        }
    }

    /// Moves the tap's frames into the take (call from a timer while printing, and once after
    /// disarming). A frame heard at a position the take already holds replaces it (a loop
    /// pass prints over the previous one). Returns the frames taken. Control thread; allocates.
    pub fn drain(&mut self) -> usize {
        let Self {
            tap,
            first,
            left,
            right,
            frames,
        } = self;
        tap.drain(|position, l, r| {
            *frames += 1;
            let start = *first.get_or_insert(position);
            if position < start {
                // Heard before the first frame (a locate backwards): grow at the front.
                let grow = usize::try_from(start - position).unwrap_or(0);
                left.splice(0..0, core::iter::repeat_n(0.0, grow));
                right.splice(0..0, core::iter::repeat_n(0.0, grow));
                *first = Some(position);
            }
            let at = usize::try_from(position - first.unwrap_or(position)).unwrap_or(0);
            if at >= left.len() {
                left.resize(at + 1, 0.0);
                right.resize(at + 1, 0.0);
            }
            left[at] = l;
            right[at] = r;
        })
    }

    /// Frames drained so far.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The print: the drained return, aligned with [`align_print`] by the offset the track
    /// had while printing (frame `t` = timeline frame `t`). Drains first. Control thread.
    #[must_use]
    pub fn finish(mut self) -> AudioBuffer {
        self.drain();
        let latency = self.tap.latency_frames();
        align_print([&self.left, &self.right], self.first.unwrap_or(0), latency)
    }

    /// [`finish`](Self::finish) as the track's frozen audio at `sample_rate`.
    #[must_use]
    pub fn into_frozen(self, sample_rate: f64) -> FrozenTrack {
        FrozenTrack {
            source: Arc::new(MemoryClipSource::new(Arc::new(self.finish()), sample_rate)),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact copied samples")]
    use super::*;

    #[test]
    fn a_take_lines_the_print_up_and_counts_overflow() {
        let tap = PrintTap::new(8);
        tap.write(0, 2, &[1.0; 4], &[1.0; 4]);
        assert_eq!(tap.overflow(), 0);
        let mut take = PrintTake::new(Arc::clone(&tap));
        assert_eq!(take.drain(), 0, "disarmed: nothing written");
        tap.arm();
        let left = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        tap.write(100, 2, &left, &left);
        tap.write(106, 2, &left, &left);
        assert_eq!(tap.overflow(), 4, "eight slots, twelve frames");
        assert_eq!(take.drain(), 8);
        tap.write(108, 2, &left[4..], &left[4..]);
        let print = take.finish();
        // Heard at 103, two frames late: timeline 101.
        assert_eq!(print.channel(0)[101], 1.0);
        assert_eq!(print.channel(0)[100], 0.0);
        assert_eq!(print.frames(), 108);
    }
}
