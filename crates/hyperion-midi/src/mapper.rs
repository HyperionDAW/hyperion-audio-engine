//! Host timestamp -> sample offset mapping for live MIDI input (and MIDI recording).
//!
//! The old engine put every live message at offset 0 of the block that happened to be running
//! (block-grid timing plus half a block of extra latency on average). Here each input keeps its
//! timestamp from the backend thread, and the audio thread places it at
//!
//! ```text
//! sample = host_to_sample(t_event + latency)
//! ```
//!
//! so the delay between the key press and the sound is the same fixed `latency` for every
//! event, independent of block size and callback jitter, and the spacing between events is
//! preserved to the sample. `host_to_sample` comes from [`SampleClock`], a small
//! delay-locked loop that filters the callback-to-callback jitter out of the
//! `(device sample position, host time)` pairs the audio stream reports.
//!
//! Policy for edge cases (see [`LiveMapper::begin_block`]):
//! * an event whose target sample is *before* the block (it arrived later than `latency`
//!   allows) is placed at offset 0 and counted as late — never dropped;
//! * an event whose target lies *after* the block stays queued for the block that contains it.
//!
//! The same [`SampleClock::sample_at`] gives MIDI recording the sample position at which a
//! note was actually played (without the playback latency), which replaces the old
//! "heard beat" estimate.
//!
//! Nothing here allocates after construction.

#![allow(
    clippy::cast_possible_truncation,
    reason = "sample positions are rounded f64 values far inside the i64 range"
)]

use hyperion_rt::clock::{ClockAnchor, HostTime};

/// Delay-locked loop relating device sample positions to the host clock.
///
/// Tracks `offset(n) = host_ns(n) - n * 1e9 / rate` with an alpha-beta filter, so both the
/// constant offset and a slow rate difference between the audio clock and the host clock are
/// followed while callback-time jitter is averaged out.
#[derive(Debug, Clone)]
pub struct SampleClock {
    ns_per_sample: f64,
    alpha: f64,
    beta: f64,
    offset: f64,
    rate: f64,
    ref_sample: f64,
    primed: bool,
    resyncs: u64,
}

impl SampleClock {
    /// Largest prediction error (ns) that is treated as jitter; bigger jumps resynchronise.
    pub const RESYNC_THRESHOLD_NS: f64 = 5_000_000.0;
    /// Largest accepted rate deviation between the clocks (fraction).
    const MAX_RATE: f64 = 5.0e-4;

    /// Creates a clock for `sample_rate`. `alpha` (0 < alpha <= 1) is the filter gain: smaller
    /// values smooth more and settle slower (about `1/alpha` blocks). `0.01` is a good default.
    pub fn new(sample_rate: f64, alpha: f64) -> Self {
        let alpha = alpha.clamp(1e-4, 1.0);
        Self {
            ns_per_sample: 1e9 / sample_rate,
            alpha,
            beta: alpha * alpha / (2.0 - alpha),
            offset: 0.0,
            rate: 0.0,
            ref_sample: 0.0,
            primed: false,
            resyncs: 0,
        }
    }

    /// Forgets the history (stream restart, xrun).
    pub fn reset(&mut self) {
        self.primed = false;
        self.rate = 0.0;
    }

    /// Number of hard resynchronisations since construction.
    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// `true` once at least one block has been seen.
    pub fn is_primed(&self) -> bool {
        self.primed
    }

    /// Feeds one `(first sample of the block, host time of that sample)` pair.
    pub fn update(&mut self, sample_position: u64, host_time_ns: u64) {
        let n = sample_position as f64;
        let measured = host_time_ns as f64 - n * self.ns_per_sample;
        if !self.primed {
            self.offset = measured;
            self.rate = 0.0;
            self.ref_sample = n;
            self.primed = true;
            return;
        }
        let dn = n - self.ref_sample;
        if dn <= 0.0 {
            return;
        }
        let predicted = self.offset + self.rate * dn;
        let err = measured - predicted;
        if err.abs() > Self::RESYNC_THRESHOLD_NS {
            self.offset = measured;
            self.rate = 0.0;
            self.resyncs += 1;
        } else {
            self.offset = predicted + self.alpha * err;
            self.rate = (self.rate + self.beta * err / dn).clamp(
                -Self::MAX_RATE * self.ns_per_sample,
                Self::MAX_RATE * self.ns_per_sample,
            );
        }
        self.ref_sample = n;
    }

    /// Fractional device sample position at host time `host_ns` (extrapolates in both
    /// directions). Before the first [`update`](Self::update) this is `0.0`.
    pub fn sample_at(&self, host_ns: f64) -> f64 {
        if !self.primed {
            return 0.0;
        }
        (host_ns - self.offset + self.rate * self.ref_sample) / (self.ns_per_sample + self.rate)
    }

    /// [`update`](Self::update) with a typed `hyperion-rt` host time.
    pub fn update_host(&mut self, sample_position: u64, host: HostTime) {
        self.update(sample_position, host.as_nanos());
    }

    /// [`sample_at`](Self::sample_at) with a typed `hyperion-rt` host time.
    pub fn sample_at_host(&self, host: HostTime) -> f64 {
        self.sample_at(host.as_nanos() as f64)
    }

    /// [`host_at`](Self::host_at) as a typed `hyperion-rt` host time.
    pub fn host_time_at(&self, sample_position: f64) -> HostTime {
        HostTime::from_nanos(self.host_at(sample_position).max(0.0) as u64)
    }

    /// The current estimate as a `hyperion-rt` [`ClockAnchor`] (device sample position at the
    /// last update <-> its filtered host time). Use it where the rest of the engine speaks
    /// `ClockAnchor`; the anchor ignores the (sub 0.05 %) rate difference between the clocks.
    pub fn anchor(&self) -> ClockAnchor {
        let frame = self.ref_sample.round();
        ClockAnchor::new(
            self.host_time_at(frame),
            frame as i64,
            1e9 / self.ns_per_sample,
        )
    }

    /// Host time (ns) at which device sample `n` plays, per the current estimate.
    pub fn host_at(&self, sample_position: f64) -> f64 {
        sample_position * self.ns_per_sample
            + self.offset
            + self.rate * (sample_position - self.ref_sample)
    }
}

/// Counters of a [`LiveMapper`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MapperStats {
    /// Events placed at offset 0 because their target sample was already past.
    pub late: u64,
    /// Events rejected because the pending list was full.
    pub overflow: u64,
    /// Largest lateness seen, in samples.
    pub max_late_samples: u64,
}

#[derive(Debug, Clone, Copy)]
struct Pending<T> {
    host_ns: u64,
    item: T,
}

/// Places timestamped events at sample offsets inside audio blocks with a fixed latency.
#[derive(Debug, Clone)]
pub struct LiveMapper<T: Copy> {
    clock: SampleClock,
    latency_ns: f64,
    pending: Vec<Pending<T>>,
    capacity: usize,
    stats: MapperStats,
}

impl<T: Copy> LiveMapper<T> {
    /// Creates a mapper for `sample_rate` with a fixed input `latency_ns` and room for
    /// `capacity` events in flight. Allocates.
    pub fn new(sample_rate: f64, latency_ns: u64, capacity: usize) -> Self {
        Self {
            clock: SampleClock::new(sample_rate, 0.01),
            latency_ns: latency_ns as f64,
            pending: Vec::with_capacity(capacity),
            capacity,
            stats: MapperStats::default(),
        }
    }

    /// Latency that avoids late events: one block plus `margin_ns` of slack.
    pub fn recommended_latency_ns(frames: u32, sample_rate: f64, margin_ns: u64) -> u64 {
        (f64::from(frames) / sample_rate * 1e9).ceil() as u64 + margin_ns
    }

    /// Changes the fixed latency (takes effect for events not yet placed).
    pub fn set_latency_ns(&mut self, latency_ns: u64) {
        self.latency_ns = latency_ns as f64;
    }

    /// The configured latency.
    pub fn latency_ns(&self) -> u64 {
        self.latency_ns as u64
    }

    /// The sample clock (also used for recording positions).
    pub fn clock(&self) -> &SampleClock {
        &self.clock
    }

    /// Replaces the clock filter (e.g. a different gain).
    pub fn set_clock(&mut self, clock: SampleClock) {
        self.clock = clock;
    }

    /// Counters.
    pub fn stats(&self) -> MapperStats {
        self.stats
    }

    /// Events waiting for their block.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Drops all pending events and the clock history (stream restart).
    pub fn reset(&mut self) {
        self.pending.clear();
        self.clock.reset();
    }

    /// Queues an event received at `host_time_ns`. Events may arrive slightly out of order
    /// (several ports); the list stays sorted by timestamp, equal timestamps keep arrival order.
    pub fn push(&mut self, host_time_ns: u64, item: T) -> bool {
        if self.pending.len() >= self.capacity {
            self.stats.overflow += 1;
            return false;
        }
        let at = self.pending.partition_point(|p| p.host_ns <= host_time_ns);
        self.pending.insert(
            at,
            Pending {
                host_ns: host_time_ns,
                item,
            },
        );
        true
    }

    /// [`push`](Self::push) with a typed `hyperion-rt` host time.
    pub fn push_host(&mut self, host: HostTime, item: T) -> bool {
        self.push(host.as_nanos(), item)
    }

    /// [`begin_block`](Self::begin_block) with a typed `hyperion-rt` host time.
    pub fn begin_block_at(
        &mut self,
        sample_position: u64,
        host: HostTime,
        frames: u32,
        discontinuity: bool,
        out: &mut impl FnMut(u32, T),
    ) {
        self.begin_block(sample_position, host.as_nanos(), frames, discontinuity, out);
    }

    /// Starts a block. `sample_position`/`host_time_ns` are the stream's timing for its first
    /// frame, `frames` its length, `discontinuity` the stream's xrun flag. Calls
    /// `out(offset, item)` in order for every pending event that falls inside the block
    /// (`0..frames`); events past the block stay queued.
    pub fn begin_block(
        &mut self,
        sample_position: u64,
        host_time_ns: u64,
        frames: u32,
        discontinuity: bool,
        out: &mut impl FnMut(u32, T),
    ) {
        if discontinuity {
            self.clock.reset();
        }
        self.clock.update(sample_position, host_time_ns);
        let block_start = sample_position as i64;
        let block_end = block_start + i64::from(frames);
        let mut consumed = 0;
        for p in &self.pending {
            let target = self
                .clock
                .sample_at(p.host_ns as f64 + self.latency_ns)
                .round() as i64;
            if target >= block_end {
                break;
            }
            let offset = if target < block_start {
                self.stats.late += 1;
                self.stats.max_late_samples = self
                    .stats
                    .max_late_samples
                    .max((block_start - target) as u64);
                0
            } else {
                (target - block_start) as u32
            };
            out(offset, p.item);
            consumed += 1;
        }
        self.pending.drain(..consumed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    /// Deterministic pseudo random in `[-1, 1]`.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
        }
    }

    fn host_of(sample: u64) -> u64 {
        1_000_000_000 + (sample as f64 * 1e9 / SR).round() as u64
    }

    #[test]
    fn exact_timestamps_give_sample_exact_constant_latency() {
        for frames in [64u32, 441, 512, 1024] {
            let latency = LiveMapper::<u32>::recommended_latency_ns(frames, SR, 500_000);
            let mut m = LiveMapper::<u32>::new(SR, latency, 4096);
            // Events at arbitrary (non block aligned) times.
            let mut events = Vec::new();
            let mut rng = Lcg(7);
            let mut t = host_of(0) + 3_000_000;
            for id in 0..400u32 {
                t += (200_000.0 + (rng.next() + 1.0) * 4_000_000.0) as u64;
                events.push((t, id));
            }
            let mut placed = Vec::new();
            let mut pos = 0u64;
            let mut next_event = 0;
            while placed.len() < events.len() {
                // The backend thread delivers events as soon as they happen.
                let block_host_end = host_of(pos + u64::from(frames));
                while next_event < events.len() && events[next_event].0 < block_host_end {
                    m.push(events[next_event].0, events[next_event].1);
                    next_event += 1;
                }
                m.begin_block(pos, host_of(pos), frames, false, &mut |off, id| {
                    placed.push((pos + u64::from(off), id));
                });
                pos += u64::from(frames);
            }
            assert_eq!(m.stats().late, 0, "frames {frames}");
            for (abs, id) in placed {
                let t = events[id as usize].0;
                let expect = ((t + latency) as f64 - host_of(0) as f64) * SR / 1e9;
                assert!(
                    (abs as f64 - expect).abs() <= 0.5 + 1e-6,
                    "frames {frames} id {id}: {abs} vs {expect}"
                );
            }
        }
    }

    #[test]
    fn spacing_between_events_is_preserved_across_block_boundaries() {
        let latency = LiveMapper::<u8>::recommended_latency_ns(512, SR, 0);
        let mut m = LiveMapper::<u8>::new(SR, latency, 64);
        // A chord strummed 1 ms apart straddling a block boundary.
        let base = host_of(512) - 1_500_000;
        for i in 0..6u8 {
            m.push(base + u64::from(i) * 1_000_000, i);
        }
        let mut abs = Vec::new();
        for b in 0..3u64 {
            let pos = b * 512;
            m.begin_block(pos, host_of(pos), 512, false, &mut |off, i| {
                abs.push((i, pos + u64::from(off)));
            });
        }
        assert_eq!(abs.len(), 6);
        for w in abs.windows(2) {
            assert_eq!(w[1].1 - w[0].1, 48, "1 ms = 48 samples at 48 kHz");
        }
    }

    #[test]
    fn events_after_the_block_wait_and_late_events_go_to_zero() {
        let mut m = LiveMapper::<u8>::new(SR, 0, 8);
        m.begin_block(0, host_of(0), 256, false, &mut |_, _| {});
        // Future event.
        m.push(host_of(300), 1);
        let mut got = Vec::new();
        m.begin_block(256, host_of(256), 256, false, &mut |o, i| got.push((o, i)));
        assert_eq!(got, [(44, 1)]);
        // An event whose time is before this block is late: placed at 0, counted.
        m.push(host_of(100), 2);
        m.begin_block(512, host_of(512), 256, false, &mut |o, i| got.push((o, i)));
        assert_eq!(got[1], (0, 2));
        assert_eq!(m.stats().late, 1);
        assert_eq!(m.stats().max_late_samples, 412);
    }

    #[test]
    fn jittery_callback_times_do_not_move_the_output() {
        // Steady events, callbacks jittering by +-1 ms and a 60 ppm clock offset. After the
        // filter settles, the sample each event lands on stays within a few samples of the
        // true (drifting) audio-clock position of t + latency.
        let frames = 512u32;
        let drift = 1.00006; // host clock runs 60 ppm slower than the audio clock
        let host = |sample: f64| 2_000_000_000.0 + sample * 1e9 / SR * drift;
        let latency = 12_000_000u64;
        let mut m = LiveMapper::<u32>::new(SR, latency, 4096);
        m.set_clock(SampleClock::new(SR, 0.003));
        let mut rng = Lcg(99);
        let mut worst = 0.0f64;
        let mut count = 0;
        let mut next_event_time = host(0.0) + 5_000_000.0;
        let mut id = 0u32;
        let mut truth = Vec::new();
        for b in 0..4000u64 {
            let pos = b * u64::from(frames);
            let jitter = rng.next() * 1_000_000.0;
            let cb_time = (host(pos as f64) + jitter) as u64;
            // Events happen on the true timeline.
            while next_event_time < host((pos + u64::from(frames)) as f64) {
                m.push(next_event_time as u64, id);
                truth.push(next_event_time);
                id += 1;
                next_event_time += 3_100_000.0;
            }
            m.begin_block(pos, cb_time, frames, false, &mut |off, i| {
                if b > 1500 {
                    let abs = pos as f64 + f64::from(off);
                    let t = truth[i as usize] + latency as f64;
                    let ideal = (t - host(0.0)) / (1e9 / SR * drift);
                    worst = worst.max((abs - ideal).abs());
                    count += 1;
                }
            });
        }
        assert!(count > 1000);
        assert!(worst < 8.0, "worst placement error {worst} samples");
        assert_eq!(m.clock().resyncs(), 0);
    }

    #[test]
    fn sample_clock_tracks_and_extrapolates() {
        let mut c = SampleClock::new(SR, 0.05);
        for b in 0..200u64 {
            let n = b * 480;
            c.update(n, host_of(n));
        }
        // 0.5 s past the last update.
        let n = 200 * 480 + 24_000;
        let est = c.sample_at(host_of(n) as f64);
        assert!((est - n as f64).abs() < 0.5, "{est} vs {n}");
        assert!((c.host_at(n as f64) - host_of(n) as f64).abs() < 10_000.0);
        // A discontinuity beyond the threshold resynchronises.
        c.update(300 * 480, host_of(300 * 480) + 50_000_000);
        assert_eq!(c.resyncs(), 1);
    }

    #[test]
    fn typed_host_time_api_matches_the_raw_one_and_the_rt_anchor() {
        let mut c = SampleClock::new(SR, 0.05);
        for b in 0..100u64 {
            c.update_host(b * 480, HostTime::from_nanos(host_of(b * 480)));
        }
        let t = HostTime::from_nanos(host_of(100 * 480 + 4_800));
        assert!((c.sample_at_host(t) - c.sample_at(t.as_nanos() as f64)).abs() < 1e-9);
        let a = c.anchor();
        let via_anchor = a.frame_at(t);
        assert!(
            (via_anchor - c.sample_at_host(t)).abs() < 0.5,
            "{via_anchor}"
        );
        assert!(
            (c.host_time_at(a.frame as f64).as_nanos() as i64 - a.host.as_nanos() as i64).abs()
                <= 1
        );
        let mut m = LiveMapper::<u8>::new(SR, 0, 4);
        m.begin_block_at(
            0,
            HostTime::from_nanos(host_of(0)),
            256,
            false,
            &mut |_, _| {},
        );
        assert!(m.push_host(HostTime::from_nanos(host_of(100)), 7));
        let mut got = Vec::new();
        m.begin_block_at(
            256,
            HostTime::from_nanos(host_of(256)),
            256,
            false,
            &mut |o, i| {
                got.push((o, i));
            },
        );
        assert_eq!(got, [(0, 7)], "late event lands at 0");
    }

    #[test]
    fn full_pending_list_rejects_and_counts() {
        let mut m = LiveMapper::<u8>::new(SR, 0, 2);
        assert!(m.push(1, 0) && m.push(2, 1));
        assert!(!m.push(3, 2));
        assert_eq!(m.stats().overflow, 1);
        assert_eq!(m.pending(), 2);
    }

    #[test]
    fn out_of_order_pushes_stay_sorted_and_stable() {
        let mut m = LiveMapper::<u8>::new(SR, 0, 16);
        m.push(300, 3);
        m.push(100, 1);
        m.push(200, 2);
        m.push(200, 22); // equal timestamp: arrival order
        let mut order = Vec::new();
        m.begin_block(0, 0, 100_000, false, &mut |_, i| order.push(i));
        assert_eq!(order, [1, 2, 22, 3]);
    }
}
