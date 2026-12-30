//! App-wide MIDI sync state shared by the audio callback, the MIDI input path and the control
//! (UI) thread.
//!
//! [`SyncHub::new`] splits the state into one handle per thread:
//!
//! * [`SyncHub`] — control thread: mode, pad layout, clock offset, auto-enable flag; cheap to
//!   clone (atomics behind an `Arc`). Saving is the caller's job ([`SyncHub::store_into`] +
//!   [`SyncSettings::save`]), like the old setters that saved on every change.
//! * [`SyncInput`] — the MIDI input path (one thread, the place where input ports are merged).
//!   [`SyncInput::handle_incoming`] swallows **all** sync traffic, even when sync is Off (legacy
//!   behaviour: a groovebox's clock must never reach an instrument), and only acts on it in
//!   [`SyncMode::FollowClock`]. Real-time safe: no allocation, no lock.
//! * [`SyncClockSource`] — the audio callback: [`SyncClockSource::process_block`] runs the clock
//!   scheduler, rolling only in [`SyncMode::SendClock`], and adds the user's clock offset. The
//!   engine is rebuilt when the audio device reopens, so [`SyncHub::clock_source`] hands out a
//!   fresh source per engine; only the newest source drives the clock.
//! * [`TransportEvents`] — the control thread: follower transport requests (Start, Continue,
//!   Stop, SPP/MMC locate, tempo) in arrival order. Tempo is coalesced like the old hub: while a
//!   tempo request is queued, newer tempi only replace its value, so the control thread makes
//!   one tempo edit carrying the latest estimate.
//!
//! The output port side (the single default MIDI output, cleared before any port change) lives
//! in `hyperion-midi-io` (`sync_output`), since it owns a device connection.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use hyperion_rt::spsc;

use crate::clock::{
    ClockBlock, ClockFollower, ClockScheduler, TimedClockMessage, TransportEvent, is_sync_message,
};
use crate::sync_settings::{PadLayout, SyncMode, SyncSettings};

/// Default capacity of the follower event queue.
pub const DEFAULT_EVENT_CAPACITY: usize = 256;

const fn mode_code(mode: SyncMode) -> u8 {
    match mode {
        SyncMode::Off => 0,
        SyncMode::SendClock => 1,
        SyncMode::FollowClock => 2,
    }
}

const fn mode_from_code(code: u8) -> SyncMode {
    match code {
        1 => SyncMode::SendClock,
        2 => SyncMode::FollowClock,
        _ => SyncMode::Off,
    }
}

const fn layout_code(layout: PadLayout) -> u8 {
    match layout {
        PadLayout::Chromatic => 0,
        PadLayout::MpcClassic => 1,
    }
}

const fn layout_from_code(code: u8) -> PadLayout {
    if code == 1 {
        PadLayout::MpcClassic
    } else {
        PadLayout::Chromatic
    }
}

#[derive(Debug)]
struct Shared {
    mode: AtomicU8,
    pad_layout: AtomicU8,
    clock_offset_ms: AtomicU64,
    auto_enable_new_inputs: AtomicBool,
    follower_reset_requested: AtomicBool,
    pending_tempo: AtomicU64,
    tempo_queued: AtomicBool,
    dropped_events: AtomicU64,
    /// Generation of the newest [`SyncClockSource`]; older sources stay silent.
    clock_generation: AtomicU64,
}

/// What travels through the event queue. A queued tempo carries no value: the consumer reads
/// the latest one when it gets there.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Queued {
    Event(TransportEvent),
    Tempo,
}

/// Control-thread handle (see the module docs).
#[derive(Debug, Clone)]
pub struct SyncHub {
    shared: Arc<Shared>,
}

impl SyncHub {
    /// Creates the hub from loaded settings. `event_capacity` bounds the follower event queue
    /// (a full queue drops the event and counts it, [`SyncHub::dropped_events`]).
    pub fn new(
        settings: &SyncSettings,
        event_capacity: usize,
    ) -> (SyncHub, SyncInput, SyncClockSource, TransportEvents) {
        let shared = Arc::new(Shared {
            mode: AtomicU8::new(mode_code(settings.mode)),
            pad_layout: AtomicU8::new(layout_code(settings.pad_layout)),
            clock_offset_ms: AtomicU64::new(
                settings.clock_offset_ms.clamp(-100.0, 100.0).to_bits(),
            ),
            auto_enable_new_inputs: AtomicBool::new(settings.auto_enable_new_inputs),
            follower_reset_requested: AtomicBool::new(false),
            pending_tempo: AtomicU64::new(0.0_f64.to_bits()),
            tempo_queued: AtomicBool::new(false),
            dropped_events: AtomicU64::new(0),
            clock_generation: AtomicU64::new(0),
        });
        let (producer, consumer) = spsc::channel(event_capacity.max(4));
        (
            SyncHub {
                shared: shared.clone(),
            },
            SyncInput {
                shared: shared.clone(),
                follower: ClockFollower::new(),
                events: producer,
            },
            SyncClockSource {
                shared: shared.clone(),
                scheduler: ClockScheduler::new(),
                generation: 0,
            },
            TransportEvents {
                shared,
                events: consumer,
            },
        )
    }

    /// A fresh clock source for a new engine (the audio device reopened). The newest source
    /// drives the clock from its first block; every older one goes silent at once (no Stop
    /// either, so the output never sees two generators) and dropping it changes nothing.
    /// Control thread; the source then moves to the audio callback.
    #[must_use]
    pub fn clock_source(&self) -> SyncClockSource {
        let generation = self.shared.clock_generation.fetch_add(1, Ordering::AcqRel) + 1;
        SyncClockSource {
            shared: self.shared.clone(),
            scheduler: ClockScheduler::new(),
            generation,
        }
    }

    /// Current sync mode.
    pub fn mode(&self) -> SyncMode {
        mode_from_code(self.shared.mode.load(Ordering::Relaxed))
    }

    /// Changes the mode; the follower (owned by the input path) restarts its tempo fit on the
    /// next sync message.
    pub fn set_mode(&self, mode: SyncMode) {
        self.shared.mode.store(mode_code(mode), Ordering::Relaxed);
        self.shared
            .follower_reset_requested
            .store(true, Ordering::Release);
    }

    /// Current hardware pad layout.
    pub fn pad_layout(&self) -> PadLayout {
        layout_from_code(self.shared.pad_layout.load(Ordering::Relaxed))
    }

    /// Changes the hardware pad layout.
    pub fn set_pad_layout(&self, layout: PadLayout) {
        self.shared
            .pad_layout
            .store(layout_code(layout), Ordering::Relaxed);
    }

    /// The chromatic Drum Pad note a hardware pad note stands for, in the current layout
    /// (real-time safe: one atomic load).
    pub fn pad_note_for(&self, note: u8) -> u8 {
        self.pad_layout().pad_note_for(note)
    }

    /// Clock offset in ms (positive = clocks later).
    pub fn clock_offset_ms(&self) -> f64 {
        f64::from_bits(self.shared.clock_offset_ms.load(Ordering::Relaxed))
    }

    /// Sets the clock offset, clamped to -100..=100 ms.
    pub fn set_clock_offset_ms(&self, ms: f64) {
        let ms = if ms.is_nan() {
            0.0
        } else {
            ms.clamp(-100.0, 100.0)
        };
        self.shared
            .clock_offset_ms
            .store(ms.to_bits(), Ordering::Relaxed);
    }

    /// "Turn on new MIDI devices".
    pub fn auto_enable_new_inputs(&self) -> bool {
        self.shared.auto_enable_new_inputs.load(Ordering::Relaxed)
    }

    /// Sets "Turn on new MIDI devices".
    pub fn set_auto_enable_new_inputs(&self, on: bool) {
        self.shared
            .auto_enable_new_inputs
            .store(on, Ordering::Relaxed);
    }

    /// Follower events dropped because the queue was full.
    pub fn dropped_events(&self) -> u64 {
        self.shared.dropped_events.load(Ordering::Relaxed)
    }

    /// Copies the hub's values into `settings` (known inputs are left alone) before saving.
    pub fn store_into(&self, settings: &mut SyncSettings) {
        settings.mode = self.mode();
        settings.pad_layout = self.pad_layout();
        settings.clock_offset_ms = self.clock_offset_ms();
        settings.auto_enable_new_inputs = self.auto_enable_new_inputs();
    }

    /// Applies loaded settings to the running hub.
    pub fn load_from(&self, settings: &SyncSettings) {
        self.set_mode(settings.mode);
        self.set_pad_layout(settings.pad_layout);
        self.set_clock_offset_ms(settings.clock_offset_ms);
        self.set_auto_enable_new_inputs(settings.auto_enable_new_inputs);
    }
}

/// MIDI input path handle (see the module docs).
#[derive(Debug)]
pub struct SyncInput {
    shared: Arc<Shared>,
    follower: ClockFollower,
    events: spsc::Producer<Queued>,
}

impl SyncInput {
    /// Handles one incoming message with its arrival time in seconds (monotonic). Returns `true`
    /// when the message is sync traffic and must not reach a track — in every mode. Only
    /// [`SyncMode::FollowClock`] turns it into transport events. Real-time safe.
    pub fn handle_incoming(&mut self, bytes: &[u8], time_seconds: f64) -> bool {
        if !is_sync_message(bytes) {
            return false;
        }
        if mode_from_code(self.shared.mode.load(Ordering::Relaxed)) != SyncMode::FollowClock {
            return true;
        }
        if self
            .shared
            .follower_reset_requested
            .swap(false, Ordering::Acquire)
        {
            self.follower.reset();
        }
        let shared = &self.shared;
        let events = &mut self.events;
        self.follower
            .handle(bytes, time_seconds, &mut |event| match event {
                TransportEvent::Tempo(bpm) => {
                    shared.pending_tempo.store(bpm.to_bits(), Ordering::Release);
                    if shared.tempo_queued.swap(true, Ordering::AcqRel) {
                        return;
                    }
                    if events.push(Queued::Tempo).is_err() {
                        shared.tempo_queued.store(false, Ordering::Release);
                        shared.dropped_events.fetch_add(1, Ordering::Relaxed);
                    }
                }
                other => {
                    if events.push(Queued::Event(other)).is_err() {
                        shared.dropped_events.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        true
    }

    /// The follower's latest tempo estimate (0 before enough clocks).
    pub fn estimated_bpm(&self) -> f64 {
        self.follower.estimated_bpm()
    }
}

/// Audio-callback handle (see the module docs).
#[derive(Debug)]
pub struct SyncClockSource {
    shared: Arc<Shared>,
    scheduler: ClockScheduler,
    generation: u64,
}

impl SyncClockSource {
    /// Processes one rendered block, after the engine advanced the transport. Clocks roll only
    /// when the mode is [`SyncMode::SendClock`] and `block.should_roll`; leaving SendClock while
    /// rolling emits the generator's Stop (the output gate in `hyperion-midi-io` then drops it,
    /// as the old sender did). `latency_ns` is the time until this block is heard (block +
    /// device output latency); the user's clock offset is added here. A source replaced by a
    /// newer [`SyncHub::clock_source`] emits nothing. Real-time safe.
    pub fn process_block<F: Fn(f64) -> f64>(
        &mut self,
        block: &ClockBlock<F>,
        sample_rate: f64,
        block_start_ns: u64,
        latency_ns: i64,
        emit: &mut impl FnMut(TimedClockMessage),
    ) {
        if !self.is_current() {
            return;
        }
        let send = mode_from_code(self.shared.mode.load(Ordering::Relaxed)) == SyncMode::SendClock;
        let offset_ms = f64::from_bits(self.shared.clock_offset_ms.load(Ordering::Relaxed));
        #[allow(clippy::cast_possible_truncation, reason = "offset is within ±100 ms")]
        let offset_ns = (offset_ms * 1e6).round() as i64;
        let gated = ClockBlock {
            should_roll: send && block.should_roll,
            free_running: block.free_running,
            start_beat: block.start_beat,
            beats_in_block: block.beats_in_block,
            frames: block.frames,
            seek_revision: block.seek_revision,
            beats_to_offset: &block.beats_to_offset,
        };
        self.scheduler.process(
            &gated,
            sample_rate,
            block_start_ns,
            latency_ns.saturating_add(offset_ns),
            emit,
        );
    }

    /// Whether this is the newest clock source (the one that drives the clock).
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.shared.clock_generation.load(Ordering::Acquire) == self.generation
    }

    /// Forgets the run and the time base (device restart).
    pub fn reset(&mut self) {
        self.scheduler.reset();
    }
}

/// Control-thread receiver of follower transport requests (see the module docs).
#[derive(Debug)]
pub struct TransportEvents {
    shared: Arc<Shared>,
    events: spsc::Consumer<Queued>,
}

impl TransportEvents {
    /// Hands every queued request to `handler` in arrival order; returns how many.
    pub fn drain(&mut self, mut handler: impl FnMut(TransportEvent)) -> usize {
        let mut n = 0;
        while let Some(item) = self.events.pop() {
            n += 1;
            match item {
                Queued::Event(event) => handler(event),
                Queued::Tempo => {
                    self.shared.tempo_queued.store(false, Ordering::Release);
                    let bpm = f64::from_bits(self.shared.pending_tempo.load(Ordering::Acquire));
                    handler(TransportEvent::Tempo(bpm));
                }
            }
        }
        n
    }
}

/// How [`clock_latency_ns`] turns device figures into the clock lead time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LatencyRule {
    /// Legacy formula: block + reported output latency. WASAPI already counts
    /// one period in the reported figure (`hyperion-audio-io`
    /// `wasapi::plan::reported_latency`), so this leads by about one block too much
    /// (a 1.x defect). Kept as an option only.
    Legacy,
    /// Reported output latency only: the default. Deliberate difference from the legacy app
    /// (our choice): the legacy formula's extra block was
    /// a bug, not behaviour to keep.
    #[default]
    DriverTotal,
}

/// Time until a rendered block is heard, the `latency_ns` of [`SyncClockSource::process_block`]
/// (the user's clock offset is added there, not here). `output_latency_frames` is the
/// device's `StreamInfo::output_latency_frames`. Real-time safe.
#[must_use]
pub fn clock_latency_ns(
    block_frames: u32,
    output_latency_frames: u32,
    sample_rate: f64,
    rule: LatencyRule,
) -> i64 {
    if sample_rate.is_nan() || sample_rate <= 0.0 {
        return 0;
    }
    let frames = match rule {
        LatencyRule::Legacy => u64::from(block_frames) + u64::from(output_latency_frames),
        LatencyRule::DriverTotal => u64::from(output_latency_frames),
    };
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "frames < 2^33 and the result is far below i64::MAX"
    )]
    let ns = (frames as f64 * 1e9 / sample_rate).round() as i64;
    ns
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::constant_tempo_offset;

    fn hub(mode: SyncMode) -> (SyncHub, SyncInput, SyncClockSource, TransportEvents) {
        let settings = SyncSettings {
            mode,
            ..SyncSettings::default()
        };
        SyncHub::new(&settings, 64)
    }

    fn drain(events: &mut TransportEvents) -> Vec<TransportEvent> {
        let mut out = Vec::new();
        events.drain(|e| out.push(e));
        out
    }

    #[test]
    fn clock_latency_follows_the_legacy_formula_and_the_d2_rule() {
        // 48 kHz, block 480 + output 960 = 1440 frames = 30 ms (legacy).
        assert_eq!(
            clock_latency_ns(480, 960, 48_000.0, LatencyRule::Legacy),
            30_000_000
        );
        // Corrected: the reported 960 frames only = 20 ms.
        assert_eq!(
            clock_latency_ns(480, 960, 48_000.0, LatencyRule::DriverTotal),
            20_000_000
        );
        assert_eq!(clock_latency_ns(480, 960, 0.0, LatencyRule::Legacy), 0);
        assert_eq!(clock_latency_ns(480, 960, f64::NAN, LatencyRule::Legacy), 0);
        assert_eq!(LatencyRule::default(), LatencyRule::DriverTotal);
    }

    #[test]
    fn sync_traffic_is_swallowed_in_every_mode() {
        for mode in [SyncMode::Off, SyncMode::SendClock, SyncMode::FollowClock] {
            let (_hub, mut input, _src, mut events) = hub(mode);
            for msg in [
                &[0xF8][..],
                &[0xFA],
                &[0xFC],
                &[0xF2, 0x10, 0x00],
                &[0xF1, 0x20],
                &[0xF0, 0x7F, 0x7F, 0x06, 0x01, 0xF7],
            ] {
                assert!(input.handle_incoming(msg, 0.0), "{mode:?} {msg:02X?}");
            }
            // Notes and vendor SysEx pass.
            assert!(!input.handle_incoming(&[0x90, 60, 100], 0.0));
            assert!(!input.handle_incoming(&[0xF0, 0x41, 0x10, 0xF7], 0.0));
            let got = drain(&mut events);
            if mode == SyncMode::FollowClock {
                assert_eq!(
                    got,
                    vec![
                        TransportEvent::Start,
                        TransportEvent::Stop,
                        TransportEvent::LocateBeats(4.0),
                        TransportEvent::Stop,
                    ]
                );
            } else {
                assert!(got.is_empty(), "{mode:?}: {got:?}");
            }
        }
    }

    #[test]
    fn follower_transport_events_keep_order() {
        let (_hub, mut input, _src, mut events) = hub(SyncMode::FollowClock);
        input.handle_incoming(&[0xF2, 0x08, 0x00], 0.0); // SPP 8 sixteenths
        input.handle_incoming(&[0xFB], 0.0);
        input.handle_incoming(&[0xFA], 0.0);
        input.handle_incoming(&[0xFB], 0.0);
        // MMC continue (03) and locate 00:00:02:00 at 25 fps.
        input.handle_incoming(&[0xF0, 0x7F, 0x00, 0x06, 0x03, 0xF7], 0.0);
        input.handle_incoming(
            &[
                0xF0, 0x7F, 0x00, 0x06, 0x44, 0x06, 0x01, 0x20, 0x00, 0x02, 0x00, 0x00, 0xF7,
            ],
            0.0,
        );
        assert_eq!(
            drain(&mut events),
            vec![
                TransportEvent::LocateBeats(2.0),
                TransportEvent::Continue(Some(2.0)),
                TransportEvent::Start,
                TransportEvent::Continue(Some(0.0)),
                TransportEvent::Continue(None),
                TransportEvent::LocateSeconds(2.0),
            ]
        );
    }

    #[test]
    fn tempo_requests_are_coalesced_to_the_latest_value() {
        let (_hub, mut input, _src, mut events) = hub(SyncMode::FollowClock);
        // 120 BPM clocks, then 140 BPM, without draining in between.
        let mut t = 0.0;
        for _ in 0..200 {
            input.handle_incoming(&[0xF8], t);
            t += 60.0 / 120.0 / 24.0;
        }
        input.handle_incoming(&[0xFA], t);
        for _ in 0..200 {
            input.handle_incoming(&[0xF8], t);
            t += 60.0 / 140.0 / 24.0;
        }
        let got = drain(&mut events);
        let tempos: Vec<f64> = got
            .iter()
            .filter_map(|e| match e {
                TransportEvent::Tempo(bpm) => Some(*bpm),
                _ => None,
            })
            .collect();
        assert_eq!(tempos.len(), 1, "{got:?}");
        assert!((tempos[0] - 140.0).abs() < 0.05, "{tempos:?}");
        // The queued tempo keeps its first position: before the Start.
        assert!(matches!(got[0], TransportEvent::Tempo(_)));
        assert_eq!(got[1], TransportEvent::Start);

        // After draining, a new tempo queues again.
        for _ in 0..200 {
            input.handle_incoming(&[0xF8], t);
            t += 60.0 / 100.0 / 24.0;
        }
        let got = drain(&mut events);
        assert_eq!(got.len(), 1);
        assert!(matches!(got[0], TransportEvent::Tempo(b) if (b - 100.0).abs() < 0.05));
    }

    #[test]
    fn mode_change_restarts_the_tempo_fit() {
        let (hub, mut input, _src, mut events) = hub(SyncMode::FollowClock);
        let mut t = 0.0;
        for _ in 0..100 {
            input.handle_incoming(&[0xF8], t);
            t += 60.0 / 120.0 / 24.0;
        }
        assert!((input.estimated_bpm() - 120.0).abs() < 0.05);
        drain(&mut events);
        hub.set_mode(SyncMode::Off);
        hub.set_mode(SyncMode::FollowClock);
        // One clock after the reset: no fit yet, so no tempo event.
        input.handle_incoming(&[0xF8], t);
        assert!(drain(&mut events).is_empty());
    }

    #[test]
    fn full_queue_drops_and_counts() {
        let settings = SyncSettings {
            mode: SyncMode::FollowClock,
            ..SyncSettings::default()
        };
        let (hub, mut input, _src, mut events) = SyncHub::new(&settings, 4);
        for _ in 0..10 {
            input.handle_incoming(&[0xFC], 0.0);
        }
        assert_eq!(drain(&mut events).len(), 4);
        assert_eq!(hub.dropped_events(), 6);
    }

    #[test]
    fn clock_source_rolls_only_in_send_mode_and_applies_offset() {
        let sr = 48_000.0;
        let block = |rev: u64, start_beat: f64| ClockBlock {
            should_roll: true,
            free_running: false,
            start_beat,
            beats_in_block: 512.0 / (sr * 60.0 / 120.0),
            frames: 512,
            seek_revision: rev,
            beats_to_offset: constant_tempo_offset(120.0, sr),
        };
        let (hub, _input, mut src, _events) = hub(SyncMode::Off);
        let mut out = Vec::new();
        src.process_block(&block(0, 0.0), sr, 1_000_000_000, 0, &mut |m| out.push(m));
        assert!(out.is_empty());

        hub.set_mode(SyncMode::SendClock);
        hub.set_clock_offset_ms(250.0); // clamped to 100
        assert!((hub.clock_offset_ms() - 100.0).abs() < f64::EPSILON);
        src.reset();
        src.process_block(&block(0, 0.0), sr, 1_000_000_000, 5_000_000, &mut |m| {
            out.push(m);
        });
        assert_eq!(out[0].data[0], 0xFA);
        assert_eq!(out[0].due_ns, 1_000_000_000 + 5_000_000 + 100_000_000);

        // Leaving SendClock while rolling emits the generator's Stop.
        out.clear();
        hub.set_mode(SyncMode::FollowClock);
        let b = block(0, 512.0 / 24_000.0);
        src.process_block(&b, sr, 1_010_666_667, 0, &mut |m| out.push(m));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data[0], 0xFC);
    }

    /// Each engine gets its own source; the newest drives the clock and the older one going
    /// away does not stop it.
    #[test]
    fn a_newer_clock_source_takes_over_and_survives_the_old_one() {
        let sr = 48_000.0;
        let block = |start_beat: f64| ClockBlock {
            should_roll: true,
            free_running: false,
            start_beat,
            beats_in_block: 512.0 / (sr * 60.0 / 120.0),
            frames: 512,
            seek_revision: 0,
            beats_to_offset: constant_tempo_offset(120.0, sr),
        };
        let (hub, _input, mut first, _events) = hub(SyncMode::SendClock);
        let mut out = Vec::new();
        first.process_block(&block(0.0), sr, 1_000_000_000, 0, &mut |m| out.push(m));
        assert_eq!(out.first().map(|m| m.data[0]), Some(0xFA));
        assert!(first.is_current());

        let second = hub.clock_source();
        assert!(second.is_current() && !first.is_current());
        out.clear();
        first.process_block(&block(512.0 / 24_000.0), sr, 1_010_666_667, 0, &mut |m| {
            out.push(m);
        });
        assert!(
            out.is_empty(),
            "a replaced source is silent, not even a Stop"
        );

        let mut third = hub.clock_source();
        drop(first);
        assert!(third.is_current() && !second.is_current());
        third.process_block(&block(0.0), sr, 2_000_000_000, 0, &mut |m| out.push(m));
        assert_eq!(out.first().map(|m| m.data[0]), Some(0xFA));
        out.clear();
        drop(second);
        let step = 512.0 / 24_000.0;
        for i in 1..=8u32 {
            let start_ns = 2_000_000_000 + u64::from(i) * 10_666_667;
            third.process_block(&block(step * f64::from(i)), sr, start_ns, 0, &mut |m| {
                out.push(m);
            });
        }
        assert!(
            out.iter().any(|m| m.data[0] == 0xF8),
            "dropping older sources does not stop the clock"
        );
        assert!(out.iter().all(|m| m.data[0] == 0xF8));
    }

    #[test]
    fn settings_round_trip_through_the_hub() {
        let settings = SyncSettings {
            mode: SyncMode::SendClock,
            pad_layout: PadLayout::MpcClassic,
            clock_offset_ms: -12.5,
            auto_enable_new_inputs: false,
            known_midi_inputs: vec!["a".into()],
        };
        let (hub, _i, _s, _e) = SyncHub::new(&settings, 8);
        assert_eq!(hub.pad_note_for(37), 36);
        let mut out = SyncSettings {
            known_midi_inputs: vec!["a".into()],
            ..SyncSettings::default()
        };
        hub.store_into(&mut out);
        assert_eq!(out, settings);
        hub.load_from(&SyncSettings::default());
        assert_eq!(hub.mode(), SyncMode::Off);
        assert_eq!(hub.pad_note_for(37), 37);
    }
}
