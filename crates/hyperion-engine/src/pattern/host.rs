//! Instruments of plug-in lanes, hosted by the pattern player.
//!
//! A plug-in lane plays an instrument. With a [`LaneHost`] for the lane's generator id the
//! player runs that instrument itself, in the legacy position: the lane's MIDI goes into the
//! instrument, the instrument's sound (times the host gain) goes into the lane's channel of the
//! pattern mixer, so the channel's level, pan, EQ and sends apply to it like to a sample lane.
//! A plug-in lane without a host keeps sending its MIDI out of the player.
//!
//! The processor is created and prepared when the session is compiled, never on the audio
//! thread; [`LaneHost::render`] only runs it. A plan swap moves the running processor to the
//! host of the same id in the new plan.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hyperion_core::{
    AudioBuffer, Event, EventBody, EventBuffer, ProcessContext, ProcessStatus, Processor,
    TransportInfo,
};
use hyperion_midi::mpe::{ChainMpeState, NoteTuner, SlotMpeTranslator};

use crate::plan::parked::ParkedInserts;
use crate::plan::tuning::TuningRt;
use crate::session::{InsertId, InsertInstance, MpeSlotDesc};

/// Events one lane can send to its instrument per chunk; more are dropped, never a note-off.
const HOST_EVENTS: usize = 1024;
/// Events an instrument can send back per chunk (they are discarded).
const HOST_EVENTS_OUT: usize = 64;
/// Output below this peak counts as silence.
const SILENCE: f32 = 1.0e-6;
/// Seconds of silence without events after which a host stops running its instrument.
const SLEEP_SECONDS: f64 = 2.0;

/// One hosted lane instrument.
pub struct LaneHost {
    id: InsertId,
    generator: u16,
    /// `None` until a plan swap moves the running instance in.
    processor: Option<Box<dyn Processor>>,
    /// Where a lent instrument goes back to instead of being released.
    home: Option<InsertInstance>,
    /// Where an engine-made instrument parks while its track is deactivated.
    parked: Option<Arc<ParkedInserts>>,
    gain: f32,
    /// Gain of the pattern clip playing the instrument ([`PatternClipRef::gain`]).
    ///
    /// [`PatternClipRef::gain`]: super::PatternClipRef::gain
    clip_gain: f32,
    events: EventBuffer,
    events_out: EventBuffer,
    audio: AudioBuffer,
    /// The instrument has to run: it got events or still sounds.
    awake: bool,
    /// The instrument runs every block, also in silence without events (a hosted plug-in:
    /// its LFOs, arpeggiators and tails are its own, and it may report a stop as an error).
    keep_awake: bool,
    /// Raised by the instrument's editor when it queues events outside the lane's (a preview,
    /// an on-screen keyboard); wakes a sleeping instrument ([`Self::with_wake`]).
    wake: Option<Arc<AtomicBool>>,
    /// MPE adaptation of the lane's MIDI for the instrument ([`Self::with_mpe`]).
    mpe: Option<LaneMpe>,
    /// The lane's scale ([`Self::with_tuning`]) and the events it writes.
    tuning: Option<(Box<TuningRt>, EventBuffer)>,
    quiet_frames: u64,
    sleep_frames: u64,
}

/// MPE adaptation of one lane instrument: what a track's instrument slot gets
/// (`plan/process.rs`), for the lane's own MIDI stream.
struct LaneMpe {
    desc: MpeSlotDesc,
    chain: ChainMpeState,
    translator: SlotMpeTranslator,
    tuner: NoteTuner,
    /// The instrument's "MPE" switch was turned on.
    switch_on: bool,
    /// The adapted events of a chunk.
    out: EventBuffer,
}

impl LaneMpe {
    /// Adapts `events` (one chunk of the lane's MIDI, on `port`) into `self.out`. Real-time
    /// safe.
    fn adapt(&mut self, events: &[Event], port: u16) {
        self.chain.track(events);
        let arrived = self.translator.member_note_arrived(&self.chain, events);
        self.out.clear();
        if arrived && let Some(id) = self.desc.mpe_switch {
            // The instrument's own MPE mode goes on with the first member note.
            self.switch_on = true;
            let _ = self.out.push(Event {
                port,
                ..Event::new(0, EventBody::Param { id, value: 1.0 })
            });
        }
        let out = &mut self.out;
        if self.desc.native_tuning {
            self.tuner
                .tune(&self.chain, events, |_| false, &mut |event| {
                    let _ = out.push(event);
                });
        } else if self.desc.hears_rpn {
            for event in events {
                let _ = out.push(*event);
            }
        } else {
            // A lane's events are never live input: every expression is adapted.
            self.translator.translate(
                &self.chain,
                self.desc.per_note || self.switch_on,
                self.desc.bend_range_semitones,
                events,
                |_| false,
                &mut |event| {
                    let _ = out.push(event);
                },
            );
        }
    }
}

impl core::fmt::Debug for LaneHost {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LaneHost")
            .field("id", &self.id)
            .field("generator", &self.generator)
            .field("running", &self.processor.is_some())
            .field("gain", &self.gain)
            .field("awake", &self.awake)
            .field("keep_awake", &self.keep_awake)
            .field("mpe", &self.mpe.as_ref().map(|m| m.desc))
            .finish()
    }
}

impl LaneHost {
    /// A host for the lane with generator id `generator`. `processor` is prepared already
    /// (`None`: the running instance arrives with a plan swap). Allocates; not real-time safe.
    #[must_use]
    pub fn new(
        id: InsertId,
        generator: u16,
        processor: Option<Box<dyn Processor>>,
        gain: f32,
        sample_rate: f64,
        max_block: usize,
    ) -> Self {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "two seconds of frames at a positive sample rate"
        )]
        let sleep_frames = (sample_rate.max(1.0) * SLEEP_SECONDS) as u64;
        Self {
            id,
            generator,
            processor,
            home: None,
            parked: None,
            gain: if gain.is_finite() { gain.max(0.0) } else { 1.0 },
            clip_gain: 1.0,
            events: EventBuffer::with_capacity(HOST_EVENTS),
            events_out: EventBuffer::with_capacity(HOST_EVENTS_OUT),
            audio: AudioBuffer::new(2, max_block.max(1)),
            awake: false,
            keep_awake: false,
            wake: None,
            mpe: None,
            tuning: None,
            quiet_frames: 0,
            sleep_frames,
        }
    }

    /// Adapts the lane's MPE for an instrument that takes it as `mpe` describes (as a track's
    /// instrument slot: rescaled bends, the lead channel's expression on channel 1 for a
    /// single-channel instrument, its "MPE" switch turned on). `None`: the lane's MIDI goes in
    /// unchanged. Allocates; not real-time safe.
    #[must_use]
    pub fn with_mpe(mut self, mpe: Option<MpeSlotDesc>) -> Self {
        self.mpe = mpe.map(|desc| LaneMpe {
            desc,
            chain: ChainMpeState::new(),
            translator: SlotMpeTranslator::new(),
            tuner: NoteTuner::new(),
            switch_on: false,
            // A switch event and at most the chunk's events, each note with its tuning.
            out: EventBuffer::with_capacity(2 * HOST_EVENTS + 1),
        });
        self
    }

    /// The scale the lane's notes play in, behind the MPE adaptation; `None`: 12-tone equal,
    /// the events are not touched. Called behind [`Self::with_mpe`]. Allocates; not real-time
    /// safe.
    #[must_use]
    pub(crate) fn with_tuning(mut self, tuning: Option<Box<TuningRt>>) -> Self {
        if let Some(tuning) = tuning {
            // At most two events for one that came in. The buffers trade places every chunk,
            // so all of them get the room.
            let room = || EventBuffer::with_capacity(4 * HOST_EVENTS + 2);
            self.events = room();
            if let Some(mpe) = self.mpe.as_mut() {
                mpe.out = room();
            }
            self.tuning = Some((tuning, room()));
        }
        self
    }

    /// [`Processor::content_state`] of the hosted instrument; `Ready` while no instance is
    /// in. Off the audio thread.
    pub(crate) fn content_state(&self) -> hyperion_core::ContentState {
        self.processor
            .as_deref()
            .map_or(hyperion_core::ContentState::Ready, |p| p.content_state())
    }

    /// The flag the instrument's editor raises when it queues events for the audio side
    /// outside the lane's events: a sleeping instrument runs again from the next block on and
    /// goes back to sleep after the usual silence.
    #[must_use]
    pub fn with_wake(mut self, wake: Option<Arc<AtomicBool>>) -> Self {
        self.wake = wake;
        self
    }

    /// Wakes the instrument when its editor raised the wake flag since the last call.
    /// Real-time safe: one atomic swap.
    pub(crate) fn poll_wake(&mut self) {
        if let Some(wake) = &self.wake
            && wake.swap(false, Ordering::AcqRel)
        {
            self.awake = true;
            self.quiet_frames = 0;
        }
    }

    /// `true`: the instrument is never put to sleep; it runs every block, events or not.
    #[must_use]
    pub fn keeping_awake(mut self, keep_awake: bool) -> Self {
        self.keep_awake = keep_awake;
        self
    }

    /// The instrument is lent: it returns to `home` (not released) when this host is dropped.
    #[must_use]
    pub fn with_home(mut self, home: Option<InsertInstance>) -> Self {
        self.home = home;
        self
    }

    /// The instrument is engine-made: it parks in `parked` instead of being released while
    /// its track is deactivated.
    #[must_use]
    pub(crate) fn with_parked(mut self, parked: Option<Arc<ParkedInserts>>) -> Self {
        self.parked = parked;
        self
    }

    /// Identity across plan swaps.
    #[must_use]
    pub fn id(&self) -> InsertId {
        self.id
    }

    /// Generator id of the lane this host plays.
    #[must_use]
    pub fn generator(&self) -> u16 {
        self.generator
    }

    /// The instrument runs here (it was created for this host or moved in).
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.processor.is_some()
    }

    /// The instrument still has to be rendered although its lane sends nothing.
    pub(crate) fn is_awake(&self) -> bool {
        (self.awake || self.keep_awake) && self.processor.is_some()
    }

    /// Takes the running instrument of `old` (the host of the same id in the plan that is
    /// being replaced) when this host has none. Real-time safe: a move.
    pub(crate) fn adopt(&mut self, old: &mut Self) {
        if self.processor.is_none() {
            self.processor = old.processor.take();
            self.awake = old.awake;
            self.quiet_frames = old.quiet_frames;
            // The zone and bend ranges the stream announced (only at start and seek) stay, and
            // so do the ids of the held notes that a tuned instrument is bent by.
            if let (Some(mpe), Some(old_mpe)) = (self.mpe.as_mut(), old.mpe.as_ref()) {
                mpe.chain = old_mpe.chain;
                mpe.translator = old_mpe.translator;
                mpe.tuner = old_mpe.tuner;
                mpe.switch_on = old_mpe.switch_on;
            }
            if let (Some((tuning, _)), Some((old_tuning, _))) =
                (self.tuning.as_mut(), old.tuning.as_ref())
            {
                tuning.carry_from(old_tuning);
            }
            // The lane moved in its pattern: the note offs of what sounds go to its old number.
            if self.generator != old.generator {
                self.reset();
            }
        }
    }

    /// The instrument is not here (yet): it runs in the previous plan.
    pub(crate) fn is_empty(&self) -> bool {
        self.processor.is_none()
    }

    /// Resets the instrument (a locate): sounding notes are cut.
    pub(crate) fn reset(&mut self) {
        if let Some(processor) = self.processor.as_mut() {
            processor.reset();
        }
        if let Some((tuning, _)) = self.tuning.as_mut() {
            tuning.reset();
        }
        self.awake = false;
        self.quiet_frames = 0;
    }

    /// Sets the gain of the pattern clip that plays the instrument (applied to its output from
    /// the next [`render`](Self::render) on).
    pub(crate) fn set_clip_gain(&mut self, gain: f32) {
        self.clip_gain = gain;
    }

    /// Runs the instrument for `n` frames with this lane's events out of `chunk` (frames
    /// relative to the chunk) and adds its output to `left` / `right`. Returns whether anything
    /// audible was added. Real-time safe.
    pub(crate) fn render(
        &mut self,
        chunk: &[Event],
        n: usize,
        left: &mut [f32],
        right: &mut [f32],
        transport: &TransportInfo,
    ) -> bool {
        let Some(processor) = self.processor.as_mut() else {
            return false;
        };
        self.events.clear();
        let is_off = |e: &Event| matches!(e.body, EventBody::NoteOff { .. });
        let own = || chunk.iter().filter(|e| e.port == self.generator);
        // Room kept for the note-offs still to come.
        let mut offs = own().filter(|e| is_off(e)).count();
        for event in own() {
            if is_off(event) {
                offs -= 1;
            } else if self.events.len() + offs >= self.events.capacity() {
                // A full buffer drops the chunk's other events.
                continue;
            }
            let _ = self.events.push(*event);
        }
        if self.events.is_empty() && !self.awake && !self.keep_awake {
            return false;
        }
        if let Some(mpe) = self.mpe.as_mut() {
            mpe.adapt(self.events.as_slice(), self.generator);
            core::mem::swap(&mut self.events, &mut mpe.out);
        }
        if let Some((tuning, scratch)) = self.tuning.as_mut() {
            tuning.apply(&mut self.events, scratch);
        }
        let n = n
            .min(self.audio.capacity())
            .min(left.len())
            .min(right.len());
        self.audio.set_frames(n);
        self.audio.clear();
        self.events_out.clear();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "at most the player's block size"
        )]
        let mut ctx = ProcessContext {
            frames: n as u32,
            main: self.audio.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: self.events.as_slice(),
            events_out: &mut self.events_out,
            sysex_in: &[],
            transport,
        };
        // A failed block is silence, whatever the failing instrument left in its buffer (as
        // for a track's instrument slot; 1.x: a faulted instrument stays silent).
        if processor.process(&mut ctx) == ProcessStatus::Error {
            self.audio.clear();
        }

        let mut peak = 0.0f32;
        let gain = self.gain * self.clip_gain;
        let channels = self.audio.num_channels();
        for (ch, out) in [left, right].into_iter().enumerate() {
            // A mono instrument sounds on both sides.
            let source = self.audio.channel(ch.min(channels.saturating_sub(1)));
            for (y, x) in out.iter_mut().zip(source) {
                let s = *x * gain;
                peak = peak.max(s.abs());
                *y += s;
            }
        }
        if !self.events.is_empty() || peak > SILENCE {
            self.awake = true;
            self.quiet_frames = 0;
        } else {
            self.quiet_frames = self.quiet_frames.saturating_add(n as u64);
            if self.quiet_frames >= self.sleep_frames {
                self.awake = false;
            }
        }
        peak > 0.0
    }
}

impl Drop for LaneHost {
    fn drop(&mut self) {
        // Plans are dropped off the audio thread (they return as garbage).
        // An engine-made instrument parks while its track is deactivated.
        match (self.processor.take(), &self.home) {
            (Some(processor), Some(home)) => home.give_back(processor),
            (Some(processor), None) => {
                ParkedInserts::retire(self.parked.as_deref(), self.id, processor);
            }
            (None, _) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::{PrepareInfo, ProcessStatus, ProcessorError};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Counts the note-offs it hears.
    struct Offs(Arc<AtomicU32>);

    impl Processor for Offs {
        fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            let offs = ctx
                .events_in
                .iter()
                .filter(|e| matches!(e.body, EventBody::NoteOff { .. }));
            self.0
                .fetch_add(u32::try_from(offs.count()).unwrap(), Ordering::Relaxed);
            ProcessStatus::Continue
        }
    }

    /// A chunk with more expression than the instrument's buffer holds still brings every
    /// note-off.
    #[test]
    fn a_dense_chunk_drops_no_note_off() {
        let offs = Arc::new(AtomicU32::new(0));
        let mut host = LaneHost::new(
            InsertId(1),
            1,
            Some(Box::new(Offs(Arc::clone(&offs)))),
            1.0,
            48_000.0,
            64,
        );
        let mut chunk = Vec::new();
        for k in 0..3_000u32 {
            let body = if k % 1_000 == 999 {
                EventBody::NoteOff {
                    channel: 0,
                    key: 60,
                    velocity: 0.0,
                    note_id: 0,
                }
            } else {
                EventBody::PitchBend {
                    channel: 0,
                    value: 0,
                }
            };
            chunk.push(Event {
                port: 1,
                ..Event::new(k / 50, body)
            });
        }
        let (mut l, mut r) = ([0.0; 64], [0.0; 64]);
        host.render(&chunk, 64, &mut l, &mut r, &TransportInfo::default());
        assert_eq!(offs.load(Ordering::Relaxed), 3);
    }

    /// Silent and counting its process calls.
    struct Counting(Arc<AtomicU32>);

    impl Processor for Counting {
        fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, _: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            self.0.fetch_add(1, Ordering::Relaxed);
            ProcessStatus::Continue
        }
    }

    fn calls_in_silence(keep_awake: bool, blocks: usize) -> u32 {
        let calls = Arc::new(AtomicU32::new(0));
        let mut host = LaneHost::new(
            InsertId(1),
            1,
            Some(Box::new(Counting(Arc::clone(&calls)))),
            1.0,
            1_000.0,
            100,
        )
        .keeping_awake(keep_awake);
        let (mut left, mut right) = (vec![0.0; 100], vec![0.0; 100]);
        let transport = TransportInfo::default();
        for _ in 0..blocks {
            host.render(&[], 100, &mut left, &mut right, &transport);
        }
        assert_eq!(host.is_awake(), keep_awake);
        host.reset();
        assert_eq!(
            host.is_awake(),
            keep_awake,
            "a locate does not put it to sleep"
        );
        calls.load(Ordering::Relaxed)
    }

    /// A host that sleeps is not called in silence; one kept awake runs every block.
    #[test]
    fn a_host_kept_awake_runs_its_instrument_in_silence() {
        assert_eq!(calls_in_silence(false, 30), 0);
        assert_eq!(calls_in_silence(true, 30), 30);
    }

    /// Counts its resets.
    struct Resets(Arc<AtomicU32>);

    impl Processor for Resets {
        fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, _: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            ProcessStatus::Continue
        }
        fn reset(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A plan swap hands the running instrument on without a break; only when its lane has
    /// another number in the new plan are its sounding notes cut, whose note offs name the old
    /// one.
    #[test]
    fn a_plan_swap_cuts_the_notes_only_of_a_lane_that_moved() {
        for (generator, cut) in [(1, 0), (2, 1)] {
            let resets = Arc::new(AtomicU32::new(0));
            let running: Box<dyn Processor> = Box::new(Resets(Arc::clone(&resets)));
            let mut old = LaneHost::new(InsertId(1), 1, Some(running), 1.0, 1_000.0, 100);
            let mut new = LaneHost::new(InsertId(1), generator, None, 1.0, 1_000.0, 100);
            new.adopt(&mut old);
            assert!(new.processor.is_some());
            assert_eq!(
                resets.load(Ordering::Relaxed),
                cut,
                "lane number {generator}"
            );
        }
    }

    /// Plays the frames its "editor" queued outside the lane's events (as a Suite preview).
    struct Previewing {
        queued: Arc<AtomicU32>,
        sounding: u32,
        calls: Arc<AtomicU32>,
    }

    impl Processor for Previewing {
        fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.sounding += self.queued.swap(0, Ordering::AcqRel);
            let n = self.sounding.min(ctx.frames);
            for c in 0..ctx.main.num_channels() {
                ctx.main.channel_mut(c)[..n as usize].fill(0.5);
            }
            self.sounding -= n;
            ProcessStatus::Continue
        }
    }

    /// An editor event wakes a sleeping instrument for the next block; it sounds and goes
    /// back to sleep after the usual silence.
    #[test]
    fn an_editor_event_wakes_a_sleeping_instrument_until_it_is_quiet_again() {
        let (queued, calls) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let wake = Arc::new(AtomicBool::new(false));
        // 1 kHz, 100-frame blocks: sleeps after 20 quiet blocks.
        let mut host = LaneHost::new(
            InsertId(1),
            1,
            Some(Box::new(Previewing {
                queued: Arc::clone(&queued),
                sounding: 0,
                calls: Arc::clone(&calls),
            })),
            1.0,
            1_000.0,
            100,
        )
        .with_wake(Some(Arc::clone(&wake)));
        let transport = TransportInfo::default();
        let block = |host: &mut LaneHost| {
            let (mut left, mut right) = (vec![0.0f32; 100], vec![0.0f32; 100]);
            host.poll_wake();
            host.render(&[], 100, &mut left, &mut right, &transport);
            left.iter().filter(|s| **s > 0.0).count()
        };
        for _ in 0..30 {
            assert_eq!(block(&mut host), 0);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0, "asleep");

        // Queued without the flag (the bug): the sleeping instrument never drains it.
        queued.store(150, Ordering::Release);
        assert_eq!(block(&mut host), 0);
        assert!(!host.is_awake());

        // The editor raises the flag with its event.
        wake.store(true, Ordering::Release);
        assert_eq!(block(&mut host), 100);
        assert!(!wake.load(Ordering::Acquire), "taken");
        assert_eq!(block(&mut host), 50);
        let mut quiet = 0;
        while host.is_awake() {
            assert_eq!(block(&mut host), 0);
            quiet += 1;
            assert!(quiet <= 20, "sleeps after two seconds of silence");
        }
        assert_eq!(quiet, 20);
        let after = calls.load(Ordering::Relaxed);
        for _ in 0..10 {
            block(&mut host);
        }
        assert_eq!(calls.load(Ordering::Relaxed), after, "asleep again");
    }

    /// 1.x: a member note painted while playing comes
    /// without a zone message (RPN 0 = 48 on its channel, a reset bend, the seed bend, the
    /// note). An instrument with an "MPE" switch is turned on by it, once, and the member bend
    /// reaches it as sent.
    #[test]
    fn member_notes_without_a_zone_turn_the_mpe_switch_on_and_keep_their_bends() {
        use hyperion_core::ParamId;
        use hyperion_core::event::scale::{down14, up7, up14};
        // 8192 + round(8191 / 48): one semitone up at the member range.
        let plus_one_48: u16 = 8192 + 171;
        let cc = |controller: u8, value: u8| {
            Event::new(
                10,
                EventBody::ControlChange {
                    channel: 2,
                    controller,
                    value: up7(value),
                },
            )
        };
        let bend = |value: u16| {
            Event::new(
                10,
                EventBody::PitchBend {
                    channel: 2,
                    value: up14(value),
                },
            )
        };
        let events = [
            cc(101, 0),
            cc(100, 0),
            cc(6, 48),
            cc(38, 0),
            cc(101, 127),
            cc(100, 127),
            bend(8192),
            bend(plus_one_48),
            Event::new(
                10,
                EventBody::NoteOn {
                    channel: 2,
                    key: 62,
                    velocity: 100.0 / 127.0,
                    note_id: -1,
                    tuning: 0.0,
                },
            ),
        ];
        let mut host =
            LaneHost::new(InsertId(1), 1, None, 1.0, 48_000.0, 64).with_mpe(Some(MpeSlotDesc {
                hears_rpn: false,
                per_note: false,
                bend_range_semitones: 2.0,
                mpe_switch: Some(ParamId(7)),
                native_tuning: false,
            }));
        let mpe = host.mpe.as_mut().unwrap();
        mpe.adapt(&events, 1);
        let out = mpe.out.as_slice().to_vec();
        assert!(
            matches!(out[0].body, EventBody::Param { id: ParamId(7), value } if (value - 1.0).abs() < 1e-12),
            "{out:?}"
        );
        assert_eq!(out[0].port, 1);
        let bends: Vec<(u8, u16)> = out
            .iter()
            .filter_map(|e| match e.body {
                EventBody::PitchBend { channel, value } => Some((channel, down14(value))),
                _ => None,
            })
            .collect();
        assert_eq!(bends.last(), Some(&(2, plus_one_48)), "{bends:?}");
        assert!(out.iter().any(|e| matches!(
            e.body,
            EventBody::NoteOn {
                channel: 2,
                key: 62,
                ..
            }
        )));
        // Once: the next member note does not switch it again.
        mpe.adapt(&events, 1);
        assert!(
            !mpe.out
                .as_slice()
                .iter()
                .any(|e| matches!(e.body, EventBody::Param { .. }))
        );
    }

    /// A plan swap while a bent note is held: the new plan's bend and note-off reach the id the
    /// old plan gave the note, or a tuned instrument keeps it hanging at its old pitch.
    #[test]
    fn a_plan_swap_keeps_the_ids_of_held_notes_for_native_tuning() {
        use hyperion_core::NoteExpression;
        use hyperion_core::event::scale::{up7, up14};
        let host = || {
            LaneHost::new(InsertId(1), 1, None, 1.0, 48_000.0, 64).with_mpe(Some(MpeSlotDesc {
                hears_rpn: false,
                per_note: false,
                bend_range_semitones: 2.0,
                mpe_switch: None,
                native_tuning: true,
            }))
        };
        let on = Event::new(
            0,
            EventBody::NoteOn {
                channel: 2,
                key: 62,
                velocity: 0.8,
                note_id: -1,
                tuning: 0.0,
            },
        );
        let cc = |controller: u8, value: u8| {
            Event::new(
                0,
                EventBody::ControlChange {
                    channel: 2,
                    controller,
                    value: up7(value),
                },
            )
        };
        let mut old = host();
        let mpe = old.mpe.as_mut().unwrap();
        mpe.adapt(&[cc(101, 0), cc(100, 0), cc(6, 48), cc(38, 0), on], 1);
        let given = mpe
            .out
            .as_slice()
            .iter()
            .find_map(|e| match e.body {
                EventBody::NoteOn { note_id, .. } => Some(note_id),
                _ => None,
            })
            .expect("the note");
        assert!(given >= 0, "the note got an id");

        let mut new = host();
        new.adopt(&mut old);
        let mpe = new.mpe.as_mut().unwrap();
        let bend = Event::new(
            0,
            EventBody::PitchBend {
                channel: 2,
                value: up14(8192 + 171),
            },
        );
        let off = Event::new(
            5,
            EventBody::NoteOff {
                channel: 2,
                key: 62,
                velocity: 0.0,
                note_id: -1,
            },
        );
        mpe.adapt(&[bend, off], 1);
        let out = mpe.out.as_slice();
        assert!(
            out.iter().any(|e| matches!(
                e.body,
                EventBody::NoteExpression { note_id, kind: NoteExpression::Tuning, value, .. }
                    if note_id == given && (value - 1.0).abs() < 0.01
            )),
            "{out:?}"
        );
        assert!(
            out.iter()
                .any(|e| matches!(e.body, EventBody::NoteOff { note_id, .. } if note_id == given)),
            "{out:?}"
        );
    }
}
