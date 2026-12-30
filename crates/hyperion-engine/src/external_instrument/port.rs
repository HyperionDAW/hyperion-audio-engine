//! The reference [`ExternalPort`]: the engine side of the port adapter contract (design note,
//! "Port adapter contract").
//!
//! * **MIDI out.** One wait-free SPSC queue ([`hyperion_rt::spsc`]) per MIDI output. The audio
//!   thread pushes a [`TimedMidi`] with its due time (`host_time_ns + send_ahead_ns`); a sender
//!   thread the application owns pops it and sends it at that time. A full queue drops the
//!   message (an overrun); a missing output (no queue, or its sender is gone) drops it too.
//!   Both are counted apart in [`PortStats`].
//! * **Return capture.** A [`CaptureRing`] holds the device inputs by engine frame
//!   (`TransportInfo::continuous_frames`). The device side writes each input block with
//!   [`CaptureWriter::write`] before the engine processes the block of the same frames; the
//!   processor reads the frames of its block. Frames that are not (or no longer) in the ring,
//!   and inputs the running device does not have, read as "no return".
//!
//! Every method on the audio thread (`send_midi`, `read_return`, `CaptureWriter::write`)
//! touches only atomics and memory allocated up front: no allocation, no lock, no blocking.

use core::sync::atomic::{AtomicU16, AtomicU64, Ordering, fence};
use std::sync::Arc;

use hyperion_rt::AtomicF32;
use hyperion_rt::spsc::{Consumer, Producer};

use super::{ExternalMidi, ExternalPort};

/// A MIDI message on its way to a sender thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TimedMidi {
    /// Host time (ns, the audio clock) at which the message must leave; 0: as soon as possible
    /// (the device gave no host time, tests).
    pub due_ns: u64,
    /// The engine frame the message belongs to ([`ExternalMidi::frame`]).
    pub frame: u64,
    /// Message bytes.
    pub bytes: [u8; 3],
    /// Valid bytes (1..=3).
    pub len: u8,
}

/// Creates the queue of one MIDI output: the producer goes into a [`RingExternalPort`], the
/// consumer to the output's sender thread. Allocates; control thread.
#[must_use]
pub fn midi_queue(capacity: usize) -> (Producer<TimedMidi>, Consumer<TimedMidi>) {
    hyperion_rt::spsc::channel(capacity.max(1))
}

/// What the reference port saw (atomics; any thread reads them).
#[derive(Debug, Default)]
pub struct PortStats {
    sent: AtomicU64,
    overruns: AtomicU64,
    missing_output: AtomicU64,
    return_misses: AtomicU64,
}

impl PortStats {
    /// Messages queued for a sender.
    #[must_use]
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Messages dropped because the output's queue was full (the sender fell behind).
    #[must_use]
    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    /// Messages dropped because the output does not exist or its sender is gone.
    #[must_use]
    pub fn missing_output(&self) -> u64 {
        self.missing_output.load(Ordering::Relaxed)
    }

    /// Return reads that found no frames (input missing, device stopped, frames too old or
    /// not written yet).
    #[must_use]
    pub fn return_misses(&self) -> u64 {
        self.return_misses.load(Ordering::Relaxed)
    }
}

/// The device inputs by engine frame: a ring of `capacity` frames per input, written by the
/// device side, read by external instrument processors. Atomics only (no `unsafe`).
#[derive(Debug)]
pub struct CaptureRing {
    channels: usize,
    capacity: u64,
    /// `channels * capacity` samples, input-major.
    samples: Box<[AtomicF32]>,
    /// Inputs the running device has (0: no device).
    present: AtomicU16,
    /// First frame of the run being written (frames before it are from another run).
    run_start: AtomicU64,
    /// The frame after the last one published.
    end: AtomicU64,
    /// The frame after the last one being written (set before the samples change).
    claim: AtomicU64,
    /// Block writes that were not contiguous with the previous one.
    gaps: AtomicU64,
}

/// Creates a capture ring of `channels` inputs and `capacity` frames (at least one device
/// block plus the engine's largest block; two device blocks is a safe minimum). Allocates;
/// control thread. No device is present until [`CaptureWriter::set_device_inputs`].
#[must_use]
pub fn capture_ring(channels: u16, capacity: u32) -> (CaptureWriter, CaptureReader) {
    let channels = usize::from(channels);
    let capacity = capacity.max(1);
    let len = channels * capacity as usize;
    let ring = Arc::new(CaptureRing {
        channels,
        capacity: u64::from(capacity),
        samples: (0..len).map(|_| AtomicF32::new(0.0)).collect(),
        present: AtomicU16::new(0),
        run_start: AtomicU64::new(0),
        end: AtomicU64::new(0),
        claim: AtomicU64::new(0),
        gaps: AtomicU64::new(0),
    });
    (
        CaptureWriter {
            ring: Arc::clone(&ring),
        },
        CaptureReader { ring },
    )
}

impl CaptureRing {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ring indices are below the capacity, which came from a u32"
    )]
    fn index(&self, channel: usize, frame: u64) -> usize {
        // `frame % capacity` is below `capacity`, which came from a u32.
        channel * self.capacity as usize + (frame % self.capacity) as usize
    }
}

/// The device side of a [`CaptureRing`] (one writer).
#[derive(Debug)]
pub struct CaptureWriter {
    ring: Arc<CaptureRing>,
}

impl CaptureWriter {
    /// The device opened with `inputs` inputs (0: no device, every read fails). Any thread.
    pub fn set_device_inputs(&self, inputs: u16) {
        let inputs = usize::from(inputs).min(self.ring.channels);
        self.ring
            .present
            .store(u16::try_from(inputs).unwrap_or(0), Ordering::Release);
    }

    /// Writes one device input block: `inputs[c][i]` is input `c` at engine frame
    /// `first_frame + i`. Inputs past the ring's channels are left out; inputs the block does
    /// not carry read as silence. A block that does not continue the previous one starts a new
    /// run (the older frames stop being readable). Audio thread: atomics only.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ring indices are below the capacity, which came from a u32"
    )]
    pub fn write(&mut self, first_frame: u64, inputs: &[&[f32]]) {
        let ring = &*self.ring;
        let frames = inputs.iter().map(|c| c.len()).max().unwrap_or(0) as u64;
        let end = ring.end.load(Ordering::Relaxed);
        if first_frame != end {
            if end != 0 {
                ring.gaps.fetch_add(1, Ordering::Relaxed);
            }
            // Readers must not take frames of the old run as frames of this one: the new run's
            // start is published before its end.
            ring.run_start.store(first_frame, Ordering::Release);
            ring.end.store(first_frame, Ordering::Release);
        }
        let new_end = first_frame + frames;
        ring.claim.store(new_end, Ordering::Relaxed);
        fence(Ordering::Release);
        for c in 0..ring.channels {
            let source = inputs.get(c).copied().unwrap_or(&[]);
            for i in 0..frames {
                let value = source.get(i as usize).copied().unwrap_or(0.0);
                ring.samples[ring.index(c, first_frame + i)].store(value, Ordering::Relaxed);
            }
        }
        ring.end.store(new_end, Ordering::Release);
    }

    /// Block writes that did not continue the previous one (device restarts, dropped blocks).
    #[must_use]
    pub fn gaps(&self) -> u64 {
        self.ring.gaps.load(Ordering::Relaxed)
    }
}

/// The engine side of a [`CaptureRing`] (any number of readers).
#[derive(Debug, Clone)]
pub struct CaptureReader {
    ring: Arc<CaptureRing>,
}

impl CaptureReader {
    /// Copies input `channel`, engine frames `first_frame..first_frame + destination.len()`,
    /// into `destination`. `false` (destination untouched or partly written, the caller
    /// silences it) when the input is not on the device or any of the frames is not in the
    /// ring (not written yet, overwritten, from another run). Audio thread: atomics only.
    pub fn read(&self, channel: u16, first_frame: u64, destination: &mut [f32]) -> bool {
        let ring = &*self.ring;
        let channel = usize::from(channel);
        if channel >= usize::from(ring.present.load(Ordering::Acquire)) || channel >= ring.channels
        {
            return false;
        }
        let frames = destination.len() as u64;
        if frames > ring.capacity {
            return false;
        }
        let end = ring.end.load(Ordering::Acquire);
        let oldest = ring
            .run_start
            .load(Ordering::Acquire)
            .max(end.saturating_sub(ring.capacity));
        if first_frame < oldest || first_frame + frames > end {
            return false;
        }
        for (i, d) in destination.iter_mut().enumerate() {
            *d = ring.samples[ring.index(channel, first_frame + i as u64)].load(Ordering::Relaxed);
        }
        // The writer may have lapped the frames while they were copied.
        fence(Ordering::Acquire);
        let claim = ring.claim.load(Ordering::Relaxed);
        first_frame >= claim.saturating_sub(ring.capacity)
            && ring.run_start.load(Ordering::Relaxed) <= first_frame
    }
}

/// The reference port: one SPSC queue per MIDI output and a [`CaptureReader`] for the return.
/// The application builds one per processor instance (the session's insert factory may be
/// called again on a recompile; each call needs fresh queues whose consumers go to the sender
/// threads).
#[derive(Debug)]
pub struct RingExternalPort {
    outputs: Vec<Option<Producer<TimedMidi>>>,
    capture: CaptureReader,
    send_ahead_ns: u64,
    stats: Arc<PortStats>,
}

impl RingExternalPort {
    /// A port over `outputs` (index = [`ExternalMidi::port`]; `None`: that output is not
    /// open), the return `capture` and a fixed `send_ahead_ns` added to every message's host
    /// time (the sender's scheduling margin: at least one device block). Control thread.
    #[must_use]
    pub fn new(
        outputs: Vec<Option<Producer<TimedMidi>>>,
        capture: CaptureReader,
        send_ahead_ns: u64,
    ) -> Self {
        Self {
            outputs,
            capture,
            send_ahead_ns,
            stats: Arc::new(PortStats::default()),
        }
    }

    /// The port's counters (shared; read them from the UI).
    #[must_use]
    pub fn stats(&self) -> Arc<PortStats> {
        Arc::clone(&self.stats)
    }

    /// The due time of a message stamped `host_time_ns`: plus the send-ahead, or 0 (as soon
    /// as possible) when the device gave no host time.
    #[must_use]
    pub fn due_ns(&self, host_time_ns: u64) -> u64 {
        if host_time_ns == 0 {
            0
        } else {
            host_time_ns.saturating_add(self.send_ahead_ns)
        }
    }
}

impl ExternalPort for RingExternalPort {
    fn send_midi(&mut self, message: ExternalMidi) -> bool {
        let due_ns = self.due_ns(message.host_time_ns);
        let Some(Some(queue)) = self.outputs.get_mut(usize::from(message.port)) else {
            self.stats.missing_output.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        if queue.is_abandoned() {
            self.stats.missing_output.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let timed = TimedMidi {
            due_ns,
            frame: message.frame,
            bytes: message.bytes,
            len: message.len,
        };
        if queue.push(timed).is_ok() {
            self.stats.sent.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            self.stats.overruns.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    fn read_return(&mut self, channel: u16, first_frame: u64, destination: &mut [f32]) -> bool {
        let ok = self.capture.read(channel, first_frame, destination);
        if !ok {
            self.stats.return_misses.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    fn midi_output_present(&self, port: u16) -> bool {
        self.outputs
            .get(usize::from(port))
            .and_then(Option::as_ref)
            .is_some_and(|q| !q.is_abandoned())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact copied samples")]
    use super::*;

    fn midi(port: u16, frame: u64, host: u64, key: u8) -> ExternalMidi {
        ExternalMidi {
            port,
            frame,
            host_time_ns: host,
            bytes: [0x90, key, 100],
            len: 3,
        }
    }

    #[test]
    fn messages_keep_their_order_and_due_times_per_output() {
        let (p0, mut c0) = midi_queue(8);
        let (p2, mut c2) = midi_queue(8);
        let (_, capture) = capture_ring(2, 64);
        let mut port = RingExternalPort::new(vec![Some(p0), None, Some(p2)], capture, 5_000_000);
        assert!(port.send_midi(midi(0, 10, 1_000, 60)));
        assert!(port.send_midi(midi(2, 11, 2_000, 61)));
        assert!(port.send_midi(midi(0, 12, 0, 62)));
        assert!(
            !port.send_midi(midi(1, 13, 3_000, 63)),
            "output 1 is not open"
        );
        assert!(!port.send_midi(midi(7, 14, 3_000, 64)), "no output 7");
        let got: Vec<_> = core::iter::from_fn(|| c0.pop()).collect();
        assert_eq!(
            got.iter()
                .map(|m| (m.frame, m.due_ns, m.bytes[1]))
                .collect::<Vec<_>>(),
            [(10, 5_001_000, 60), (12, 0, 62)]
        );
        assert_eq!(c2.pop().map(|m| (m.frame, m.due_ns)), Some((11, 5_002_000)));
        let stats = port.stats();
        assert_eq!((stats.sent(), stats.missing_output()), (3, 2));
        assert!(port.midi_output_present(0) && !port.midi_output_present(1));
        drop(c2);
        assert!(!port.midi_output_present(2), "its sender is gone");
        assert!(!port.send_midi(midi(2, 15, 0, 65)));
        assert_eq!(stats.missing_output(), 3);
    }

    #[test]
    fn a_full_queue_counts_overruns() {
        let (p, mut c) = midi_queue(4);
        let (_, capture) = capture_ring(1, 16);
        let mut port = RingExternalPort::new(vec![Some(p)], capture, 0);
        let accepted = (0..10)
            .filter(|k| port.send_midi(midi(0, *k, 0, 60)))
            .count();
        assert_eq!(accepted, 4);
        assert_eq!(port.stats().overruns(), 6);
        assert_eq!(c.pop().map(|m| m.frame), Some(0));
        assert!(port.send_midi(midi(0, 99, 0, 60)), "room again after a pop");
    }

    #[test]
    fn capture_reads_by_engine_frame() {
        let (mut writer, reader) = capture_ring(4, 32);
        let mut out = [0.0f32; 8];
        assert!(!reader.read(0, 0, &mut out), "no device yet");
        writer.set_device_inputs(2);
        let block = |first: u64, ch: u16| -> Vec<f32> {
            (0..16u64)
                .map(|i| f32::from(ch) * 1000.0 + (first + i) as f32)
                .collect()
        };
        for first in [0u64, 16, 32] {
            let (a, b) = (block(first, 0), block(first, 1));
            writer.write(first, &[&a, &b]);
        }
        // Frames 16..48 are in the ring (capacity 32); 0..16 were overwritten.
        assert!(reader.read(1, 20, &mut out));
        assert_eq!(out[0], 1020.0);
        assert_eq!(out[7], 1027.0);
        assert!(reader.read(0, 40, &mut out));
        assert_eq!(out[7], 47.0);
        assert!(!reader.read(0, 8, &mut out), "overwritten");
        assert!(!reader.read(0, 44, &mut out), "not written yet");
        assert!(!reader.read(2, 20, &mut out), "the device has two inputs");
        // A device restart at another frame: the old run is gone.
        let a = block(1000, 0);
        writer.write(1000, &[&a]);
        assert_eq!(writer.gaps(), 1);
        assert!(!reader.read(0, 40, &mut out));
        assert!(reader.read(0, 1004, &mut out));
        assert_eq!(out[0], 1004.0);
        assert!(
            reader.read(1, 1004, &mut out),
            "an input the block lacks reads silent"
        );
        assert_eq!(out[0], 0.0);
        writer.set_device_inputs(0);
        assert!(!reader.read(0, 1004, &mut out), "the device went away");
    }
}
