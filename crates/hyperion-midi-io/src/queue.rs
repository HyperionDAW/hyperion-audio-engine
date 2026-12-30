//! Per-port lock-free input queue: backend thread -> engine.
//!
//! The backend's input thread only timestamps and pushes ([`QueueingHandler`] implements
//! `MidiInputHandler`); it takes no decisions. The engine drains one queue per port at the start
//! of every audio block ([`InputQueueConsumer::drain`]) or all ports merged by timestamp
//! ([`drain_merged`]). Nothing allocates or locks after construction; when a ring is full the
//! newest message is dropped and counted.
//!
//! Layout: a ring of fixed 32-byte records (timestamp, kind, length, 16 inline bytes) plus a
//! second byte ring that carries SysEx payloads longer than the inline area. SysEx bytes are
//! pushed before the record that refers to them, so the consumer never sees a record without
//! its payload.

#![allow(
    clippy::cast_possible_truncation,
    reason = "record lengths are bounded by INLINE (16) or checked against u32::MAX"
)]

use hyperion_rt::spsc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{MidiData, MidiInputHandler, MidiIoError, TimestampedMidi};

const INLINE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Midi1,
    Ump,
    SysEx,
}

#[derive(Debug, Clone, Copy)]
struct Record {
    host_time_ns: u64,
    kind: Kind,
    /// Bytes (Midi1, SysEx) or words (Ump).
    len: u32,
    data: [u8; INLINE],
}

/// Shared drop counters.
#[derive(Debug, Default)]
pub struct QueueStats {
    dropped_messages: AtomicU64,
    dropped_sysex: AtomicU64,
    errors: AtomicU64,
}

impl QueueStats {
    /// Messages dropped because the record ring was full.
    pub fn dropped_messages(&self) -> u64 {
        self.dropped_messages.load(Ordering::Relaxed)
    }

    /// SysEx messages dropped because the byte ring was full or the message was oversized.
    pub fn dropped_sysex(&self) -> u64 {
        self.dropped_sysex.load(Ordering::Relaxed)
    }

    /// Non-fatal backend errors reported through `on_error`.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }
}

/// Producer side: install it as the port's `MidiInputHandler`.
#[derive(Debug)]
pub struct QueueingHandler {
    records: spsc::Producer<Record>,
    sysex: spsc::Producer<u8>,
    stats: Arc<QueueStats>,
}

/// Consumer side, owned by the engine (or any non-backend thread).
#[derive(Debug)]
pub struct InputQueueConsumer {
    port: u16,
    records: spsc::Consumer<Record>,
    sysex: spsc::Consumer<u8>,
    scratch: Vec<u8>,
    stats: Arc<QueueStats>,
}

/// Creates a queue for one port. `max_messages` is the record ring size, `sysex_bytes` the SysEx
/// byte ring size (also the longest SysEx that can be delivered). Allocates.
pub fn input_queue(
    port: u16,
    max_messages: usize,
    sysex_bytes: usize,
) -> (QueueingHandler, InputQueueConsumer) {
    let (records_p, records_c) = spsc::channel(max_messages.max(1));
    let (sysex_p, sysex_c) = spsc::channel(sysex_bytes.max(1));
    let stats = Arc::new(QueueStats::default());
    (
        QueueingHandler {
            records: records_p,
            sysex: sysex_p,
            stats: stats.clone(),
        },
        InputQueueConsumer {
            port,
            records: records_c,
            sysex: sysex_c,
            scratch: Vec::with_capacity(sysex_bytes.max(1)),
            stats,
        },
    )
}

impl QueueingHandler {
    /// Shared counters.
    pub fn stats(&self) -> &Arc<QueueStats> {
        &self.stats
    }

    fn push_record(&mut self, record: Record) {
        if self.records.push(record).is_err() {
            self.stats.dropped_messages.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn push_sysex(&mut self, host_time_ns: u64, bytes: &[u8]) {
        // Checked before the bytes are written: bytes without a record would shift every later
        // SysEx. This side is the only producer, so the slot stays free until the push below.
        if self.records.free_slots() == 0 {
            self.stats.dropped_messages.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Ok(len) = u32::try_from(bytes.len()) else {
            self.stats.dropped_sysex.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // All or nothing: a message that does not fit entirely is dropped and counted.
        if self.sysex.free_slots() < bytes.len() || self.sysex.push_slice(bytes) != bytes.len() {
            self.stats.dropped_sysex.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.push_record(Record {
            host_time_ns,
            kind: Kind::SysEx,
            len,
            data: [0; INLINE],
        });
    }
}

impl MidiInputHandler for QueueingHandler {
    fn on_message(&mut self, message: TimestampedMidi<'_>) {
        let t = message.host_time_ns;
        match message.data {
            MidiData::Midi1(bytes) if bytes.len() <= INLINE && bytes.first() != Some(&0xF0) => {
                let mut data = [0u8; INLINE];
                data[..bytes.len()].copy_from_slice(bytes);
                self.push_record(Record {
                    host_time_ns: t,
                    kind: Kind::Midi1,
                    len: bytes.len() as u32,
                    data,
                });
            }
            MidiData::Midi1(bytes) => self.push_sysex(t, bytes),
            MidiData::Ump(words) => {
                let n = words.len().min(4);
                let mut data = [0u8; INLINE];
                for (i, w) in words[..n].iter().enumerate() {
                    data[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
                }
                self.push_record(Record {
                    host_time_ns: t,
                    kind: Kind::Ump,
                    len: n as u32,
                    data,
                });
            }
        }
    }

    fn on_error(&mut self, _error: MidiIoError) {
        self.stats.errors.fetch_add(1, Ordering::Relaxed);
    }
}

/// A message popped from a queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Popped<'a> {
    /// Port index the queue was created with.
    pub port: u16,
    /// Message and timestamp.
    pub message: TimestampedMidi<'a>,
}

impl InputQueueConsumer {
    /// Port index.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Shared counters.
    pub fn stats(&self) -> &Arc<QueueStats> {
        &self.stats
    }

    /// Timestamp of the oldest queued message.
    pub fn peek_time(&self) -> Option<u64> {
        self.records.peek().map(|r| r.host_time_ns)
    }

    /// `true` if nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Pops the oldest message and passes it to `f`. Returns `false` when the queue is empty.
    pub fn pop(&mut self, f: &mut impl FnMut(Popped<'_>)) -> bool {
        let Some(record) = self.records.pop() else {
            return false;
        };
        let port = self.port;
        let t = record.host_time_ns;
        match record.kind {
            Kind::Midi1 => {
                let n = (record.len as usize).min(INLINE);
                f(Popped {
                    port,
                    message: TimestampedMidi {
                        host_time_ns: t,
                        data: MidiData::Midi1(&record.data[..n]),
                    },
                });
            }
            Kind::Ump => {
                let n = (record.len as usize).min(4);
                let mut words = [0u32; 4];
                for (i, w) in words.iter_mut().enumerate().take(n) {
                    let b = &record.data[i * 4..i * 4 + 4];
                    *w = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
                f(Popped {
                    port,
                    message: TimestampedMidi {
                        host_time_ns: t,
                        data: MidiData::Ump(&words[..n]),
                    },
                });
            }
            Kind::SysEx => {
                let n = record.len as usize;
                self.scratch.clear();
                // `scratch` has room for the longest SysEx (capacity reserved in `input_queue`),
                // so this resize never allocates.
                self.scratch.resize(n, 0);
                if self.sysex.pop_slice(&mut self.scratch[..n]) == n {
                    f(Popped {
                        port,
                        message: TimestampedMidi {
                            host_time_ns: t,
                            data: MidiData::Midi1(&self.scratch),
                        },
                    });
                }
            }
        }
        true
    }

    /// Pops everything currently queued, oldest first.
    pub fn drain(&mut self, f: &mut impl FnMut(Popped<'_>)) {
        while self.pop(f) {}
    }
}

/// Drains several ports in global timestamp order (ties: lower slice index first, i.e. port
/// order). Only the records queued when the call starts are considered, so a flood cannot
/// starve the caller. Allocates a small scratch vector: use [`drain_merged_with`] on real-time
/// threads.
pub fn drain_merged(consumers: &mut [InputQueueConsumer], f: &mut impl FnMut(Popped<'_>)) {
    let mut budget = vec![0usize; consumers.len()];
    drain_merged_with(consumers, &mut budget, f);
}

/// Allocation-free variant of [`drain_merged`]: `budget` must have one entry per consumer
/// (contents are overwritten).
pub fn drain_merged_with(
    consumers: &mut [InputQueueConsumer],
    budget: &mut [usize],
    f: &mut impl FnMut(Popped<'_>),
) {
    for (b, c) in budget.iter_mut().zip(consumers.iter()) {
        *b = c.records.len();
    }
    loop {
        let mut best: Option<(usize, u64)> = None;
        for (i, c) in consumers.iter().enumerate() {
            if budget.get(i).copied().unwrap_or(0) == 0 {
                continue;
            }
            if let Some(t) = c.peek_time()
                && best.is_none_or(|(_, bt)| t < bt)
            {
                best = Some((i, t));
            }
        }
        let Some((i, _)) = best else {
            break;
        };
        budget[i] -= 1;
        consumers[i].pop(f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(t: u64, bytes: &[u8]) -> TimestampedMidi<'_> {
        TimestampedMidi {
            host_time_ns: t,
            data: MidiData::Midi1(bytes),
        }
    }

    fn collect(c: &mut InputQueueConsumer) -> Vec<(u16, u64, Vec<u8>)> {
        let mut out = Vec::new();
        c.drain(&mut |p| {
            if let MidiData::Midi1(b) = p.message.data {
                out.push((p.port, p.message.host_time_ns, b.to_vec()));
            }
        });
        out
    }

    #[test]
    fn preserves_order_timestamps_and_payloads() {
        let (mut h, mut c) = input_queue(3, 16, 1024);
        h.on_message(msg(10, &[0x90, 60, 100]));
        h.on_message(msg(20, &[0xF8]));
        let big: Vec<u8> = std::iter::once(0xF0).chain(1..=60).chain([0xF7]).collect();
        h.on_message(msg(30, &big));
        h.on_message(msg(40, &[0xF0, 1, 0xF7]));
        h.on_message(TimestampedMidi {
            host_time_ns: 50,
            data: MidiData::Ump(&[0x4090_3C00, 0xC000_0000]),
        });
        let mut got = Vec::new();
        c.drain(&mut |p| {
            let desc = match p.message.data {
                MidiData::Midi1(b) => b.to_vec(),
                MidiData::Ump(w) => w.iter().flat_map(|x| x.to_le_bytes()).collect(),
            };
            got.push((p.port, p.message.host_time_ns, desc));
        });
        assert_eq!(got.len(), 5);
        assert_eq!(got[0], (3, 10, vec![0x90, 60, 100]));
        assert_eq!(got[2], (3, 30, big));
        assert_eq!(got[3].2, [0xF0, 1, 0xF7]);
        assert_eq!(got[4].2.len(), 8);
        assert!(c.is_empty());
    }

    #[test]
    fn full_ring_drops_newest_and_counts() {
        let (mut h, mut c) = input_queue(0, 4, 8);
        for i in 0..10u64 {
            h.on_message(msg(i, &[0xF8]));
        }
        assert_eq!(h.stats().dropped_messages(), 6);
        let got = collect(&mut c);
        assert_eq!(got.iter().map(|g| g.1).collect::<Vec<_>>(), [0, 1, 2, 3]);
        // SysEx that does not fit the byte ring is dropped whole, without a dangling record.
        let big: Vec<u8> = std::iter::once(0xF0).chain([1; 20]).chain([0xF7]).collect();
        h.on_message(msg(100, &big));
        assert_eq!(h.stats().dropped_sysex(), 1);
        assert!(collect(&mut c).is_empty());
        h.on_message(msg(101, &[0xF0, 1, 0xF7]));
        assert_eq!(collect(&mut c)[0].2, [0xF0, 1, 0xF7]);
    }

    /// A SysEx that finds no free record leaves no bytes behind: the next one is whole.
    #[test]
    fn a_sysex_without_a_record_slot_leaves_no_bytes_behind() {
        let (mut h, mut c) = input_queue(0, 4, 64);
        for i in 0..4 {
            h.on_message(msg(i, &[0xF8]));
        }
        h.on_message(msg(4, &[0xF0, 0x11, 0x22, 0x33, 0xF7]));
        assert_eq!(h.stats().dropped_messages(), 1);
        assert_eq!(h.stats().dropped_sysex(), 0);
        assert_eq!(collect(&mut c).len(), 4);
        h.on_message(msg(5, &[0xF0, 0x44, 0xF7]));
        h.on_message(msg(6, &[0xF0, 0x55, 0x66, 0xF7]));
        assert_eq!(
            collect(&mut c),
            [
                (0, 5, vec![0xF0, 0x44, 0xF7]),
                (0, 6, vec![0xF0, 0x55, 0x66, 0xF7])
            ]
        );
    }

    /// The byte ring alone bounds the length of a SysEx.
    #[test]
    fn a_sysex_beyond_64_kib_arrives_whole() {
        let big: Vec<u8> = std::iter::once(0xF0)
            .chain((0..70_000u32).map(|i| (i % 127) as u8))
            .chain([0xF7])
            .collect();
        let (mut h, mut c) = input_queue(0, 4, big.len());
        h.on_message(msg(1, &big));
        assert_eq!(h.stats().dropped_sysex(), 0);
        let got = collect(&mut c);
        assert_eq!(got.len(), 1);
        assert!(got[0].2 == big, "{} bytes", got[0].2.len());
    }

    #[test]
    fn merged_drain_orders_by_time_then_port() {
        let (mut h0, c0) = input_queue(0, 16, 64);
        let (mut h1, c1) = input_queue(1, 16, 64);
        let (mut h2, c2) = input_queue(2, 16, 64);
        h0.on_message(msg(10, &[0xF8]));
        h0.on_message(msg(30, &[0xF8]));
        h1.on_message(msg(10, &[0xFA]));
        h1.on_message(msg(20, &[0xFC]));
        h2.on_message(msg(5, &[0xFE]));
        let mut cs = [c0, c1, c2];
        let mut order = Vec::new();
        drain_merged(&mut cs, &mut |p| {
            order.push((p.message.host_time_ns, p.port))
        });
        assert_eq!(order, [(5, 2), (10, 0), (10, 1), (20, 1), (30, 0)]);
        let mut budget = [0usize; 3];
        drain_merged_with(&mut cs, &mut budget, &mut |_| panic!("queues are empty"));
    }

    #[test]
    fn works_across_threads() {
        let (mut h, mut c) = input_queue(0, 1024, 1024);
        let t = std::thread::spawn(move || {
            for i in 0..5000u64 {
                loop {
                    let before = h.stats().dropped_messages();
                    h.on_message(msg(i, &[0xB0, 1, (i & 0x7F) as u8]));
                    if h.stats().dropped_messages() == before {
                        break;
                    }
                    std::thread::yield_now();
                }
            }
        });
        let mut next = 0u64;
        while next < 5000 {
            c.drain(&mut |p| {
                assert_eq!(p.message.host_time_ns, next);
                next += 1;
            });
        }
        t.join().unwrap();
    }
}
