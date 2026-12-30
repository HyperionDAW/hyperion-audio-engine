//! MIDI clock out: the engine side of the clock queue.
//!
//! The clock generator ([`SyncClockSource`] of `hyperion_midi::sync_hub`) runs on the audio
//! thread once per device block, after the transport advanced, and stamps every clock, Start,
//! Continue and Stop message with the host time it should leave. [`SyncClockOut`] owns the
//! generator and pushes those messages into a lock-free queue; [`SyncClockReceiver`] is the
//! other end, for the thread that owns the MIDI output (the app shell), which forwards them to
//! the timed sender of `hyperion-midi-io` (`push_clock`). The engine therefore needs no MIDI
//! backend.
//!
//! The user's clock offset and the send-clock mode are read from the hub inside the generator;
//! the latency until the block is heard follows `clock_latency_ns` with the default rule
//! (driver-reported output latency only).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hyperion_midi::clock::{ClockBlock, TimedClockMessage};
use hyperion_midi::sync_hub::{LatencyRule, SyncClockSource, clock_latency_ns};
use hyperion_rt::spsc;

use crate::tempo::TempoMap;

/// Default queue length (messages). A block emits at most a Start or Stop and the clocks of the
/// block (24 per beat), so this holds many seconds of clock even if the forwarding thread
/// stalls.
pub const SYNC_CLOCK_CAPACITY: usize = 2048;

/// What the generator needs to know about one device block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockFacts {
    /// The transport plays (the clock rolls only while it does and the hub sends clock).
    pub playing: bool,
    /// Count beats from Start instead of following the position (pattern mode: a pattern loop
    /// wrap is not a relocation).
    pub free_running: bool,
    /// Timeline sample of the block's first frame.
    pub start_sample: i64,
    /// Frames in the block.
    pub frames: u32,
    /// The transport's discontinuity revision (start, locate, tempo-map swap); a change while
    /// rolling is sent as a relocation.
    pub seek_revision: u64,
}

/// Audio-thread end: the clock generator and the queue's producer.
#[derive(Debug)]
pub struct SyncClockOut {
    source: SyncClockSource,
    queue: spsc::Producer<TimedClockMessage>,
    dropped: Arc<AtomicU64>,
}

/// Forwarding end, for the thread that owns the MIDI clock output.
#[derive(Debug)]
pub struct SyncClockReceiver {
    queue: spsc::Consumer<TimedClockMessage>,
    dropped: Arc<AtomicU64>,
}

/// Splits the hub's clock generator into the audio-thread end and the forwarding end of a
/// queue of `capacity` messages. Allocates: call it off the audio thread (at setup).
pub fn sync_clock_channel(
    source: SyncClockSource,
    capacity: usize,
) -> (SyncClockOut, SyncClockReceiver) {
    let (producer, consumer) = spsc::channel(capacity.max(1));
    let dropped = Arc::new(AtomicU64::new(0));
    (
        SyncClockOut {
            source,
            queue: producer,
            dropped: Arc::clone(&dropped),
        },
        SyncClockReceiver {
            queue: consumer,
            dropped,
        },
    )
}

impl SyncClockOut {
    /// One rendered device block, after the transport advanced: runs the generator over the
    /// block and queues what it emits. `tempo` maps the block's samples to beats;
    /// `block_start_ns` is the host time of the callback (`StreamTime::host_time_ns`);
    /// `output_latency_frames` is the driver-reported output latency. A message that does not
    /// fit is dropped and counted. Real-time safe.
    ///
    /// Call it once per device callback with the whole block. A loop wrap inside the block
    /// shows up as a new `seek_revision` and is sent as a relocation, unless `free_running`.
    pub fn process_block(
        &mut self,
        facts: &ClockFacts,
        tempo: &TempoMap,
        block_start_ns: u64,
        output_latency_frames: u32,
    ) {
        let sample_rate = tempo.sample_rate();
        let start_beat = tempo.samples_to_beats(facts.start_sample);
        let end = facts.start_sample.saturating_add(i64::from(facts.frames));
        let start = facts.start_sample;
        #[allow(
            clippy::cast_precision_loss,
            reason = "timeline samples are far below 2^52"
        )]
        let start_f = start as f64;
        let block = ClockBlock {
            should_roll: facts.playing,
            free_running: facts.free_running,
            start_beat,
            beats_in_block: tempo.samples_to_beats(end) - start_beat,
            frames: facts.frames,
            seek_revision: facts.seek_revision,
            beats_to_offset: |delta: f64| tempo.beats_to_samples_f64(start_beat + delta) - start_f,
        };
        let latency = clock_latency_ns(
            facts.frames,
            output_latency_frames,
            sample_rate,
            LatencyRule::default(),
        );
        let (queue, dropped) = (&mut self.queue, &self.dropped);
        self.source.process_block(
            &block,
            sample_rate,
            block_start_ns,
            latency,
            &mut |message| {
                if queue.push(message).is_err() {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            },
        );
    }

    /// Forgets the run and the time base (device restart, stream reopened). Real-time safe.
    pub fn reset(&mut self) {
        self.source.reset();
    }

    /// Messages lost because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl SyncClockReceiver {
    /// Hands every queued message to `forward` in order (the shell calls
    /// `hyperion_midi_io::sync_output::push_clock(&mut producer, message)` there); returns how
    /// many. Never blocks; poll it at least every few milliseconds (each message carries its
    /// due time, so the poll interval only has to be shorter than the latency it covers).
    pub fn forward(&mut self, mut forward: impl FnMut(TimedClockMessage)) -> usize {
        let mut n = 0;
        while let Some(message) = self.queue.pop() {
            forward(message);
            n += 1;
        }
        n
    }

    /// Messages lost because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::TimeSignature;
    use hyperion_midi::sync_hub::{DEFAULT_EVENT_CAPACITY, SyncHub};
    use hyperion_midi::sync_settings::{SyncMode, SyncSettings};

    const RATE: f64 = 48_000.0;
    const BLOCK: u32 = 480;

    fn channel(mode: SyncMode, capacity: usize) -> (SyncHub, SyncClockOut, SyncClockReceiver) {
        let (hub, _input, source, _events) =
            SyncHub::new(&SyncSettings::default(), DEFAULT_EVENT_CAPACITY);
        hub.set_mode(mode);
        let (out, receiver) = sync_clock_channel(source, capacity);
        (hub, out, receiver)
    }

    /// Plays `blocks` blocks from sample 0 at 120 bpm; host time follows the samples.
    fn run(out: &mut SyncClockOut, blocks: u32) {
        let tempo = TempoMap::constant(RATE, 120.0, TimeSignature::COMMON);
        for b in 0..blocks {
            let start = i64::from(b * BLOCK);
            #[allow(clippy::cast_sign_loss, reason = "positive test positions")]
            let host = start as u64 * 1_000_000_000 / 48_000;
            out.process_block(
                &ClockFacts {
                    playing: true,
                    free_running: false,
                    start_sample: start,
                    frames: BLOCK,
                    seek_revision: 0,
                },
                &tempo,
                host,
                0,
            );
        }
    }

    #[test]
    fn sent_clock_reaches_the_receiver_in_order() {
        let (_hub, mut out, mut receiver) = channel(SyncMode::SendClock, SYNC_CLOCK_CAPACITY);
        // One second at 120 bpm: two beats, 48 clocks at 24 per beat.
        run(&mut out, 100);
        let mut got = Vec::new();
        assert_eq!(receiver.forward(|m| got.push(m)), got.len());
        assert_eq!(got.first().map(|m| m.data[0]), Some(0xFA), "Start first");
        let clocks = got.iter().filter(|m| m.data[0] == 0xF8).count();
        assert!((47..=49).contains(&clocks), "{clocks}");
        assert!(got.windows(2).all(|w| w[0].due_ns <= w[1].due_ns));
        // A clock every 1000 frames: about 20.8 ms apart.
        let first = got
            .iter()
            .filter(|m| m.data[0] == 0xF8)
            .take(2)
            .collect::<Vec<_>>();
        let gap = first[1].due_ns - first[0].due_ns;
        assert!((20_000_000..=21_700_000).contains(&gap), "{gap}");
        assert_eq!(receiver.forward(|_| {}), 0);
        assert_eq!(out.dropped(), 0);
    }

    #[test]
    fn nothing_is_sent_unless_the_hub_sends_clock() {
        let (_hub, mut out, mut receiver) = channel(SyncMode::Off, SYNC_CLOCK_CAPACITY);
        run(&mut out, 50);
        assert_eq!(receiver.forward(|_| {}), 0);
        let (_hub, mut out, mut receiver) = channel(SyncMode::FollowClock, SYNC_CLOCK_CAPACITY);
        run(&mut out, 50);
        assert_eq!(receiver.forward(|_| {}), 0);
    }

    #[test]
    fn a_full_queue_drops_and_counts() {
        let (_hub, mut out, mut receiver) = channel(SyncMode::SendClock, 8);
        run(&mut out, 100);
        assert_eq!(receiver.forward(|_| {}), 8);
        assert!(out.dropped() > 30);
        assert_eq!(receiver.dropped(), out.dropped());
    }
}
