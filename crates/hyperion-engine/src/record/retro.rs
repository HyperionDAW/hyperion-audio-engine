//! Retrospective record: what was played is kept even
//! though nothing was recording, so "Capture" can turn it into clips afterwards.
//!
//! * [`RetroMidiRing`] always keeps the incoming channel voice messages. MIDI input threads
//!   push (lock-free, any number of them); any thread reads.
//! * [`RetroAudioRing`] optionally keeps the first two device inputs. The audio thread writes;
//!   a control thread copies the newest stretch out.
//!
//! Both rings are plain atomics: a reader that races a writer detects it and skips the event
//! (MIDI) or reports the copy as unusable (audio) instead of returning torn data. Nothing here
//! allocates, locks or blocks on the writing side.
//!
//! Turning the captured events into clips is the application's part.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// Number of MIDI events the ring keeps (about 20 minutes of dense two-hand playing).
pub const RETRO_MIDI_CAPACITY: usize = 16_384;
/// The newest events a full collect leaves out: slots a writer may be overwriting meanwhile.
const COLLECT_GUARD: u64 = 64;
/// Longest audio history, in seconds.
pub const RETRO_AUDIO_MAX_SECONDS: f64 = 600.0;
/// A capture shorter than this many frames is not worth a clip.
pub const RETRO_AUDIO_MIN_FRAMES: u64 = 64;

/// [`RetroMidiEvent::flags`]: the transport was playing.
pub const RETRO_PLAYING: u8 = 1;
/// [`RetroMidiEvent::flags`]: the transport was recording.
pub const RETRO_RECORDING: u8 = 2;
/// [`RetroMidiEvent::flags`]: the transport was looping.
pub const RETRO_LOOPING: u8 = 4;
const FLAG_MASK: u8 = RETRO_PLAYING | RETRO_RECORDING | RETRO_LOOPING;

/// One kept MIDI message with the transport state it arrived in.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RetroMidiEvent {
    /// Arrival time on a monotonic clock, in milliseconds.
    pub wall_ms: f64,
    /// Transport beat when it arrived (wrapped by the loop).
    pub beat: f64,
    /// Tempo when it arrived.
    pub bpm: f32,
    /// The message bytes; `size` of them are valid.
    pub bytes: [u8; 3],
    /// Message length: 2 or 3.
    pub size: u8,
    /// [`RETRO_PLAYING`], [`RETRO_RECORDING`], [`RETRO_LOOPING`].
    pub flags: u8,
}

impl RetroMidiEvent {
    /// Status nibble (`0x80..=0xE0`).
    pub const fn status(&self) -> u8 {
        self.bytes[0] & 0xf0
    }

    /// `true` for a note-on with a velocity above 0.
    pub const fn is_note_on(&self) -> bool {
        self.status() == 0x90 && self.bytes[2] > 0
    }

    /// `true` for a note-off, including a note-on with velocity 0.
    pub const fn is_note_off(&self) -> bool {
        self.status() == 0x80 || (self.status() == 0x90 && self.bytes[2] == 0)
    }

    /// Channel, `1..=16`.
    pub const fn channel(&self) -> u8 {
        (self.bytes[0] & 0x0f) + 1
    }

    /// Note number, `0..=127`.
    pub const fn note(&self) -> u8 {
        self.bytes[1] & 0x7f
    }

    /// Velocity, `0..=127`.
    pub const fn velocity(&self) -> u8 {
        self.bytes[2] & 0x7f
    }

    /// The valid bytes of the message.
    pub fn message(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.size)).unwrap_or(&[])
    }

    /// `bpm`, the bytes, the size and the flags in one word.
    fn pack(&self) -> u64 {
        u64::from(self.bpm.to_bits())
            | (u64::from(self.bytes[0]) << 32)
            | (u64::from(self.bytes[1]) << 40)
            | (u64::from(self.bytes[2]) << 48)
            | (u64::from(self.size & 0x0f) << 56)
            | (u64::from(self.flags & 0x0f) << 60)
    }

    fn unpack(wall: u64, beat: u64, packed: u64) -> Self {
        let byte = |shift: u32| (packed >> shift).to_le_bytes()[0];
        Self {
            wall_ms: f64::from_bits(wall),
            beat: f64::from_bits(beat),
            bpm: f32::from_bits(u32::from_le_bytes([byte(0), byte(8), byte(16), byte(24)])),
            bytes: [byte(32), byte(40), byte(48)],
            size: byte(56) & 0x0f,
            flags: byte(60) & 0x0f,
        }
    }
}

/// One ring slot: the event as three words under a sequence stamp. The stamp is
/// `2 * index + 1` while the event of `index` is being written and `2 * index + 2` once it is
/// complete.
struct MidiSlot {
    stamp: AtomicU64,
    wall: AtomicU64,
    beat: AtomicU64,
    packed: AtomicU64,
}

/// The always-on MIDI history: a multi-producer, multi-reader ring of the last
/// [`RETRO_MIDI_CAPACITY`] channel voice messages.
///
/// Each slot carries a sequence stamp; a reader copies a slot and checks the stamp again, so a
/// slot overwritten during the copy is detected and skipped.
pub struct RetroMidiRing {
    write_index: AtomicU64,
    slots: Box<[MidiSlot]>,
}

impl Default for RetroMidiRing {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for RetroMidiRing {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RetroMidiRing")
            .field("written", &self.written())
            .finish()
    }
}

impl RetroMidiRing {
    /// An empty ring. Allocates its [`RETRO_MIDI_CAPACITY`] slots once.
    pub fn new() -> Self {
        Self {
            write_index: AtomicU64::new(0),
            slots: (0..RETRO_MIDI_CAPACITY)
                .map(|_| MidiSlot {
                    stamp: AtomicU64::new(0),
                    wall: AtomicU64::new(0),
                    beat: AtomicU64::new(0),
                    packed: AtomicU64::new(0),
                })
                .collect(),
        }
    }

    /// `true` for the messages the ring keeps: channel voice messages of two or three bytes.
    /// Clock, SysEx and active sensing never enter.
    pub fn accepts(message: &[u8]) -> bool {
        matches!(message.len(), 2 | 3)
            && message
                .first()
                .is_some_and(|status| (0x80..=0xe0).contains(&(status & 0xf0)))
    }

    fn slot(&self, index: u64) -> Option<&MidiSlot> {
        let len = u64::try_from(self.slots.len()).ok()?;
        self.slots.get(usize::try_from(index % len).ok()?)
    }

    /// Keeps a message; one the ring does not [accept](Self::accepts) is ignored. Lock-free and
    /// allocation-free: for MIDI input threads, any number of them.
    pub fn push(&self, message: &[u8], wall_ms: f64, beat: f64, bpm: f32, flags: u8) {
        if !Self::accepts(message) {
            return;
        }
        let mut bytes = [0u8; 3];
        for (dst, src) in bytes.iter_mut().zip(message) {
            *dst = *src;
        }
        let event = RetroMidiEvent {
            wall_ms,
            beat,
            bpm,
            bytes,
            size: if message.len() == 2 { 2 } else { 3 },
            flags: flags & FLAG_MASK,
        };
        let index = self.write_index.fetch_add(1, Ordering::AcqRel);
        let Some(slot) = self.slot(index) else {
            return;
        };
        slot.stamp.store(index * 2 + 1, Ordering::Relaxed);
        // The odd stamp is visible before any of the new words is (also on ARM64).
        fence(Ordering::Release);
        slot.wall.store(event.wall_ms.to_bits(), Ordering::Relaxed);
        slot.beat.store(event.beat.to_bits(), Ordering::Relaxed);
        slot.packed.store(event.pack(), Ordering::Relaxed);
        slot.stamp.store(index * 2 + 2, Ordering::Release);
    }

    /// Number of messages ever kept; the newest has the index `written() - 1`.
    pub fn written(&self) -> u64 {
        self.write_index.load(Ordering::Acquire)
    }

    /// The event with `index`, or `None` when its slot does not hold it (not written yet,
    /// already overwritten, or being overwritten right now). Any thread, allocation-free.
    pub fn read(&self, index: u64) -> Option<RetroMidiEvent> {
        let slot = self.slot(index)?;
        let complete = index * 2 + 2;
        if slot.stamp.load(Ordering::Acquire) != complete {
            return None;
        }
        let event = RetroMidiEvent::unpack(
            slot.wall.load(Ordering::Relaxed),
            slot.beat.load(Ordering::Relaxed),
            slot.packed.load(Ordering::Relaxed),
        );
        // The words are read before the stamp is checked again.
        fence(Ordering::Acquire);
        (slot.stamp.load(Ordering::Relaxed) == complete).then_some(event)
    }

    /// Appends every intact event from `from` (clamped to what the ring still holds) to the
    /// newest to `out`, oldest first, and returns the index to continue from next time.
    /// Control thread: `out` may grow.
    pub fn collect(&self, from: u64, out: &mut Vec<RetroMidiEvent>) -> u64 {
        let end = self.written();
        let capacity = u64::try_from(self.slots.len()).unwrap_or(u64::MAX);
        let oldest = if end > capacity {
            end - capacity + COLLECT_GUARD
        } else {
            0
        };
        out.extend((from.max(oldest)..end).filter_map(|index| self.read(index)));
        end
    }
}

/// A stretch of audio history copied out of a [`RetroAudioRing`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RetroAudio {
    /// Sample rate the history was written at.
    pub sample_rate: f64,
    /// Left and right, the same length. Trailing digital silence is kept; the caller trims.
    pub channels: [Vec<f32>; 2],
}

/// The optional audio history: two device inputs (the first two unless
/// [`set_inputs`](Self::set_inputs) picks others), a fixed number of seconds long.
///
/// One writer (the audio thread) and any number of readers. The application creates a ring
/// when the option is switched on and drops it when it is switched off; memory is
/// [`memory_bytes`](Self::memory_bytes). The storage holds the history plus one second the
/// writer may fill while a reader copies, so the whole history can always be captured.
pub struct RetroAudioRing {
    samples: [Box<[AtomicU32]>; 2],
    frames: u64,
    capacity: u64,
    sample_rate: AtomicU64,
    written: AtomicU64,
    /// Frames written once the block the writer is at is done.
    begun: AtomicU64,
    /// The device inputs the engine writes: [`pack_inputs`] form.
    inputs: AtomicU32,
}

/// Packed [`RetroAudioRing::inputs`] value meaning "no right side: the left input on both".
const MONO: u32 = 0xffff;

/// `(left, right)` device input indices in one word: left in the low half, right (or
/// [`MONO`]) in the high half.
fn pack_inputs(left: u16, right: Option<u16>) -> u32 {
    u32::from(left) | (right.map_or(MONO, |r| u32::from(r).min(MONO - 1)) << 16)
}

impl core::fmt::Debug for RetroAudioRing {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RetroAudioRing")
            .field("frames", &self.frames)
            .field("capacity", &self.capacity)
            .field("sample_rate", &self.sample_rate())
            .field("written", &self.written.load(Ordering::Relaxed))
            .finish()
    }
}

impl RetroAudioRing {
    /// A silent ring of `seconds` (clamped to `1..=`[`RETRO_AUDIO_MAX_SECONDS`]) at
    /// `sample_rate`. `None` when either is not above 0 (the option is off).
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a positive frame count far below 2^53"
    )]
    pub fn new(seconds: f64, sample_rate: f64) -> Option<Self> {
        if !(seconds > 0.0 && sample_rate > 0.0 && sample_rate.is_finite()) {
            return None;
        }
        let frames = (seconds.clamp(1.0, RETRO_AUDIO_MAX_SECONDS) * sample_rate).ceil() as u64;
        // One more second the writer can fill while a reader copies the oldest frames.
        let capacity = frames.checked_add(sample_rate.ceil() as u64)?;
        let len = usize::try_from(capacity).ok()?;
        let channel = || (0..len).map(|_| AtomicU32::new(0)).collect::<Box<[_]>>();
        Some(Self {
            samples: [channel(), channel()],
            frames,
            capacity,
            sample_rate: AtomicU64::new(sample_rate.to_bits()),
            written: AtomicU64::new(0),
            begun: AtomicU64::new(0),
            inputs: AtomicU32::new(pack_inputs(0, Some(1))),
        })
    }

    /// Picks the device inputs the engine writes from its next block: `left`, and `right`
    /// (`None`: a mono input, `left` on both sides). The history already kept stays as it was,
    /// so the newest seconds come from the new inputs only after they had time to fill. A
    /// fresh ring keeps the first two inputs. Any thread; lock-free.
    pub fn set_inputs(&self, left: u16, right: Option<u16>) {
        self.inputs
            .store(pack_inputs(left, right), Ordering::Relaxed);
    }

    /// The device inputs the engine writes ([`set_inputs`](Self::set_inputs)).
    pub fn inputs(&self) -> (u16, Option<u16>) {
        let packed = self.inputs.load(Ordering::Relaxed);
        let half = |v: u32| u16::try_from(v & 0xffff).unwrap_or(u16::MAX);
        let right = packed >> 16;
        (half(packed), (right != MONO).then(|| half(right)))
    }

    /// Appends one block of the picked inputs ([`inputs`](Self::inputs)); `channel` gives
    /// the device's input channel of an index (`None` past the last). A right input the device
    /// does not have takes the left one (a mono device feeds both sides); a left input it does
    /// not have writes silence. With the first two inputs picked this writes exactly what
    /// [`write`](Self::write) writes for the device's channels. Audio thread only (one
    /// writer); real-time safe.
    pub fn write_picked<'a>(
        &self,
        channel: impl Fn(usize) -> Option<&'a [f32]>,
        frames: usize,
        sample_rate: f64,
    ) {
        let (left, right) = self.inputs();
        let Some(first) = channel(usize::from(left)) else {
            self.write(&[], frames, sample_rate);
            return;
        };
        let second = right.and_then(|r| channel(usize::from(r))).unwrap_or(first);
        self.write(&[first, second], frames, sample_rate);
    }

    /// Length of the history in frames: the most [`capture`](Self::capture) returns.
    pub const fn frames(&self) -> u64 {
        self.frames
    }

    /// Sample rate of the frames in the ring.
    pub fn sample_rate(&self) -> f64 {
        f64::from_bits(self.sample_rate.load(Ordering::Relaxed))
    }

    /// Memory the history takes, in bytes (the history plus the one second copy guard).
    pub fn memory_bytes(&self) -> u64 {
        self.capacity * 2 * 4
    }

    /// Frames written since the history started: grows by every block the audio thread
    /// writes, so a reader learns how many frames are new since its last look without a wall
    /// clock. It starts again from 0 when a write brings a new sample rate (the history
    /// restarts); a reader that sees it go down treats everything as new. Any thread,
    /// allocation-free.
    pub fn frames_written(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// Appends one block of device input. `input` holds the device's input channels: a mono
    /// input feeds both sides, no input (or channels shorter than `frames`) writes silence.
    /// A changed `sample_rate` restarts the history: the old one is meaningless at the new
    /// rate. Audio thread only (one writer); real-time safe.
    pub fn write(&self, input: &[&[f32]], frames: usize, sample_rate: f64) {
        if frames == 0 {
            return;
        }
        if self.sample_rate.load(Ordering::Relaxed) != sample_rate.to_bits() {
            self.sample_rate
                .store(sample_rate.to_bits(), Ordering::Relaxed);
            self.written.store(0, Ordering::Release);
        }
        let position = self.written.load(Ordering::Relaxed);
        // Announced before the first sample changes: a reader sees which frames may be going.
        self.begun
            .store(position.wrapping_add(frames as u64), Ordering::Relaxed);
        fence(Ordering::Release);
        for (side, ring) in self.samples.iter().enumerate() {
            let source = input
                .get(side.min(input.len().saturating_sub(1)))
                .and_then(|channel| channel.get(..frames));
            for offset in 0..frames {
                let at = position.wrapping_add(offset as u64) % self.capacity;
                let sample = source.and_then(|s| s.get(offset)).copied().unwrap_or(0.0);
                if let Some(cell) = usize::try_from(at).ok().and_then(|at| ring.get(at)) {
                    cell.store(sample.to_bits(), Ordering::Relaxed);
                }
            }
        }
        self.written
            .store(position.wrapping_add(frames as u64), Ordering::Release);
    }

    /// Whether the frames `first..end`, copied before this call, were left alone by the writer
    /// up to now, the block it is writing included.
    fn untouched(&self, first: u64, end: u64) -> bool {
        fence(Ordering::Acquire);
        let begun = self.begun.load(Ordering::Relaxed);
        begun >= end && begun - first <= self.capacity
    }

    /// Copies the newest `seconds` out: at most the history ([`frames`](Self::frames)) and at
    /// most what was written. `None` when that is shorter than [`RETRO_AUDIO_MIN_FRAMES`] or
    /// when the writer filled more than the one second guard during the copy (try again).
    /// Control thread: allocates the copy.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "non-negative frame counts far below 2^53"
    )]
    pub fn capture(&self, seconds: f64) -> Option<RetroAudio> {
        let sample_rate = self.sample_rate();
        let end = self.written.load(Ordering::Acquire);
        let want = (seconds * sample_rate).max(0.0) as u64;
        let frames = want.min(self.frames).min(end);
        if frames < RETRO_AUDIO_MIN_FRAMES {
            return None;
        }
        let first = end - frames;
        let copy = |ring: &[AtomicU32]| -> Vec<f32> {
            (first..end)
                .map(|frame| {
                    usize::try_from(frame % self.capacity)
                        .ok()
                        .and_then(|at| ring.get(at))
                        .map_or(0.0, |cell| f32::from_bits(cell.load(Ordering::Relaxed)))
                })
                .collect()
        };
        let channels = [copy(&self.samples[0]), copy(&self.samples[1])];
        // The writer must not have lapped the oldest copied frame meanwhile, and the rate must
        // still be the one the frames were counted at.
        let intact = self.untouched(first, end)
            && self.sample_rate.load(Ordering::Relaxed) == sample_rate.to_bits();
        intact.then_some(RetroAudio {
            sample_rate,
            channels,
        })
    }

    /// Copies the newest frames into `left` and `right` without allocating (a spectrum or a
    /// scope reading every UI tick into buffers it keeps).
    ///
    /// Layout: the newest `valid` frames land at the **start** of both slices, oldest first,
    /// so `left[valid - 1]` is the newest frame; the rest of the slices is left as it was.
    /// `valid` is at most the shorter slice, the history ([`frames`](Self::frames)) and what
    /// was written; it is 0 when the writer overtook the copy or the rate changed during it
    /// (read again next tick). The second value is [`frames_written`](Self::frames_written)
    /// at the start of the copy. Any thread but the audio thread.
    pub fn copy_newest(&self, left: &mut [f32], right: &mut [f32]) -> (usize, u64) {
        let rate = self.sample_rate.load(Ordering::Relaxed);
        let end = self.written.load(Ordering::Acquire);
        let room = u64::try_from(left.len().min(right.len())).unwrap_or(u64::MAX);
        let count = room.min(self.frames).min(end);
        let first = end - count;
        let valid = usize::try_from(count).unwrap_or(0);
        for (out, ring) in [&mut *left, &mut *right].into_iter().zip(&self.samples) {
            for (frame, slot) in (first..end).zip(out.iter_mut()) {
                *slot = usize::try_from(frame % self.capacity)
                    .ok()
                    .and_then(|at| ring.get(at))
                    .map_or(0.0, |cell| f32::from_bits(cell.load(Ordering::Relaxed)));
            }
        }
        let intact = self.untouched(first, end) && self.sample_rate.load(Ordering::Relaxed) == rate;
        (if intact { valid } else { 0 }, end)
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::expect_used,
    reason = "stored values come back unchanged; small test indices; test helpers"
)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn note_on(note: u8) -> [u8; 3] {
        [0x90, note, 100]
    }

    #[test]
    fn only_channel_voice_messages_enter() {
        assert!(RetroMidiRing::accepts(&[0x90, 60, 100]));
        assert!(RetroMidiRing::accepts(&[0xc3, 5]));
        assert!(RetroMidiRing::accepts(&[0xe0, 0, 64]));
        assert!(!RetroMidiRing::accepts(&[0xf8]));
        assert!(!RetroMidiRing::accepts(&[0xf0, 1, 2]));
        assert!(!RetroMidiRing::accepts(&[0xfe, 0]));
        assert!(!RetroMidiRing::accepts(&[0x90, 60, 100, 0]));
        assert!(!RetroMidiRing::accepts(&[0x40, 60, 100]));
        assert!(!RetroMidiRing::accepts(&[]));

        let ring = RetroMidiRing::new();
        ring.push(&[0xf8], 1.0, 0.0, 120.0, 0);
        ring.push(&[0xf0, 1, 2], 1.0, 0.0, 120.0, 0);
        assert_eq!(ring.written(), 0);
    }

    #[test]
    fn events_come_back_as_pushed() {
        let ring = RetroMidiRing::new();
        ring.push(
            &note_on(60),
            1234.5,
            7.25,
            93.5,
            RETRO_PLAYING | RETRO_LOOPING,
        );
        ring.push(&[0x83, 60, 0], 1300.0, 7.5, 93.5, RETRO_PLAYING);
        ring.push(&[0xc1, 9], 1400.0, -1.0, 140.0, 0xff);
        assert_eq!(ring.written(), 3);

        let mut events = Vec::new();
        assert_eq!(ring.collect(0, &mut events), 3);
        assert_eq!(events.len(), 3);
        let on = events[0];
        assert_eq!((on.wall_ms, on.beat, on.bpm), (1234.5, 7.25, 93.5));
        assert_eq!(on.message(), &note_on(60));
        assert_eq!(on.flags, RETRO_PLAYING | RETRO_LOOPING);
        assert!(on.is_note_on() && !on.is_note_off());
        assert_eq!((on.channel(), on.note(), on.velocity()), (1, 60, 100));
        let off = events[1];
        assert!(off.is_note_off() && !off.is_note_on());
        assert_eq!(off.channel(), 4);
        let program = events[2];
        assert_eq!(program.message(), &[0xc1, 9]);
        assert_eq!(program.beat, -1.0);
        assert_eq!(program.flags, FLAG_MASK, "unknown flag bits are dropped");
        // A note-on with velocity 0 is a note-off.
        let silent = RetroMidiEvent {
            bytes: [0x90, 60, 0],
            size: 3,
            ..RetroMidiEvent::default()
        };
        assert!(silent.is_note_off());

        // Collecting again from the returned index yields only what is new.
        events.clear();
        assert_eq!(ring.collect(3, &mut events), 3);
        assert!(events.is_empty());
        ring.push(&note_on(61), 1500.0, 8.0, 93.5, 0);
        assert_eq!(ring.collect(3, &mut events), 4);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].note(), 61);
        assert_eq!(ring.read(4), None, "not written yet");
    }

    #[test]
    fn a_full_ring_keeps_the_newest_events() {
        let ring = RetroMidiRing::new();
        let total = RETRO_MIDI_CAPACITY as u64 + 1_000;
        for i in 0..total {
            ring.push(
                &note_on((i % 128) as u8),
                i as f64,
                i as f64 * 0.25,
                120.0,
                0,
            );
        }
        assert_eq!(ring.read(0), None, "overwritten");
        assert_eq!(ring.read(999), None, "overwritten");
        assert_eq!(ring.read(1_000).map(|e| e.wall_ms), Some(1_000.0));

        let mut events = Vec::new();
        assert_eq!(ring.collect(0, &mut events), total);
        // The oldest slots are left out: a writer could be on them.
        assert_eq!(events.len(), RETRO_MIDI_CAPACITY - 64);
        assert_eq!(events.first().map(|e| e.wall_ms), Some(1_064.0));
        assert_eq!(events.last().map(|e| e.wall_ms), Some((total - 1) as f64));
        assert!(
            events
                .windows(2)
                .all(|w| w[1].wall_ms == w[0].wall_ms + 1.0)
        );
    }

    #[test]
    fn concurrent_producers_never_yield_a_torn_event() {
        let ring = Arc::new(RetroMidiRing::new());
        let per_thread = 40_000u32;
        let writers: Vec<_> = (0..3u8)
            .map(|id| {
                let ring = Arc::clone(&ring);
                std::thread::spawn(move || {
                    for i in 0..per_thread {
                        // Every field carries the same number: a mixed event shows.
                        let n = f64::from(i);
                        ring.push(&[0x90 | id, (i % 128) as u8, 1 + id], n, n, i as f32, id);
                    }
                })
            })
            .collect();
        let mut seen = 0u64;
        let mut events = Vec::new();
        let mut from = 0;
        let mut check = |events: &mut Vec<RetroMidiEvent>| {
            for e in events.drain(..) {
                let id = e.bytes[0] & 0x0f;
                assert_eq!(e.wall_ms, e.beat);
                assert_eq!(e.wall_ms, f64::from(e.bpm));
                assert_eq!(f64::from(e.note()), e.wall_ms % 128.0);
                assert_eq!((e.velocity(), e.flags), (1 + id, id & FLAG_MASK));
                seen += 1;
            }
        };
        while writers.iter().any(|w| !w.is_finished()) {
            from = ring.collect(from, &mut events);
            check(&mut events);
        }
        for writer in writers {
            assert!(writer.join().is_ok());
        }
        ring.collect(from, &mut events);
        check(&mut events);
        assert_eq!(ring.written(), u64::from(per_thread) * 3);
        assert!(seen > 0);
    }

    #[test]
    fn the_audio_ring_is_off_without_a_length_or_rate() {
        assert!(RetroAudioRing::new(0.0, 48_000.0).is_none());
        assert!(RetroAudioRing::new(-1.0, 48_000.0).is_none());
        assert!(RetroAudioRing::new(10.0, 0.0).is_none());
        assert!(RetroAudioRing::new(10.0, f64::NAN).is_none());
        let ring = RetroAudioRing::new(0.25, 1_000.0);
        // Shorter than a second is a second; memory is two channels of f32 for the history
        // and the one second copy guard.
        assert_eq!(ring.as_ref().map(RetroAudioRing::frames), Some(1_000));
        assert_eq!(
            ring.as_ref().map(RetroAudioRing::memory_bytes),
            Some(16_000)
        );
        let long = RetroAudioRing::new(1e9, 10.0);
        assert_eq!(long.as_ref().map(RetroAudioRing::frames), Some(6_000));
    }

    /// Writes `count` frames in blocks of 64: left counts up from `start`, right is its
    /// negative.
    fn feed(ring: &RetroAudioRing, start: usize, count: usize, rate: f64) {
        let left: Vec<f32> = (start..start + count).map(|i| i as f32).collect();
        let right: Vec<f32> = left.iter().map(|s| -s).collect();
        for (l, r) in left.chunks(64).zip(right.chunks(64)) {
            ring.write(&[l, r], l.len(), rate);
        }
    }

    #[test]
    fn capture_returns_the_newest_audio_in_order() {
        const RATE: f64 = 1_000.0;
        let ring = RetroAudioRing::new(4.0, RATE).expect("ring");
        assert_eq!(ring.capture(1.0), None, "nothing written yet");
        feed(&ring, 0, 500, RATE);
        // Less written than asked for: everything written.
        let got = ring.capture(2.0).unwrap_or_default();
        assert_eq!(got.sample_rate, RATE);
        assert_eq!(got.channels[0].len(), 500);
        assert_eq!(got.channels[0][0], 0.0);
        assert_eq!(got.channels[1][499], -499.0);
        assert_eq!(ring.capture(0.05), None, "under the minimum length");

        // Wrap the ring a few times: the newest second comes back, in order.
        feed(&ring, 500, 10_000, RATE);
        let got = ring.capture(1.0).unwrap_or_default();
        assert_eq!(got.channels[0].len(), 1_000);
        assert_eq!(got.channels[0].first(), Some(&9_500.0));
        assert_eq!(got.channels[0].last(), Some(&10_499.0));
        assert!(got.channels[0].windows(2).all(|w| w[1] == w[0] + 1.0));
        assert!(
            got.channels[0]
                .iter()
                .zip(&got.channels[1])
                .all(|(l, r)| *r == -*l)
        );
        // More than the history is cut to the history.
        assert_eq!(ring.capture(60.0).map(|a| a.channels[0].len()), Some(4_000));
        let all = ring.capture(60.0).unwrap_or_default();
        assert_eq!(all.channels[0].first(), Some(&6_500.0));
        assert_eq!(all.channels[0].last(), Some(&10_499.0));
    }

    #[test]
    fn a_one_second_ring_returns_its_newest_second() {
        const RATE: f64 = 1_000.0;
        let ring = RetroAudioRing::new(1.0, RATE).expect("ring");
        assert_eq!(ring.frames(), 1_000);
        // Several laps of the storage; blocks of 64 do not divide it.
        feed(&ring, 0, 5_321, RATE);
        let got = ring.capture(1.0).unwrap_or_default();
        assert_eq!(got.channels[0].len(), 1_000);
        assert_eq!(got.channels[0].first(), Some(&4_321.0));
        assert_eq!(got.channels[0].last(), Some(&5_320.0));
        assert!(got.channels[0].windows(2).all(|w| w[1] == w[0] + 1.0));
        assert_eq!(got.channels[1][0], -4_321.0);
        // Half a second is the newest half.
        let half = ring.capture(0.5).unwrap_or_default();
        assert_eq!(half.channels[0].first(), Some(&4_821.0));
    }

    #[test]
    fn mono_missing_and_short_inputs_and_a_rate_change() {
        const RATE: f64 = 1_000.0;
        let ring = RetroAudioRing::new(4.0, RATE).expect("ring");
        let block = [0.5f32; 100];
        // Mono feeds both sides.
        ring.write(&[&block[..]], 100, RATE);
        // No input and channels shorter than the block write silence.
        ring.write(&[], 100, RATE);
        ring.write(&[&block[..10], &block[..10]], 100, RATE);
        ring.write(&[&block[..], &block[..]], 0, RATE);
        assert_eq!(ring.frames_written(), 300);
        let got = ring.capture(1.0).unwrap_or_default();
        assert_eq!(got.channels[0].len(), 300);
        for side in &got.channels {
            assert!(side[..100].iter().all(|s| *s == 0.5));
            assert!(side[100..].iter().all(|s| *s == 0.0));
        }

        // A device rate change restarts the history.
        ring.write(&[&block[..]], 100, 2_000.0);
        assert_eq!(ring.sample_rate(), 2_000.0);
        assert_eq!(
            ring.frames_written(),
            100,
            "the count restarts with the history"
        );
        let got = ring.capture(1.0).unwrap_or_default();
        assert_eq!(got.sample_rate, 2_000.0);
        assert_eq!(got.channels[0].len(), 100);
        assert!(got.channels[0].iter().all(|s| *s == 0.5));
    }

    /// Null test: with the default pick the history is bit for bit what the old
    /// first-two-channels write kept, on mono, stereo, wider and absent devices.
    #[test]
    fn default_pick_writes_exactly_the_first_two_inputs() {
        let frames = 300;
        let chans: Vec<Vec<f32>> = (0..4)
            .map(|c| {
                (0..frames)
                    .map(|i| (i * 7 + c * 1000) as f32 * 0.001)
                    .collect()
            })
            .collect();
        for width in 0..=4 {
            let old = RetroAudioRing::new(1.0, 1_000.0).expect("ring");
            let new = RetroAudioRing::new(1.0, 1_000.0).expect("ring");
            let device: Vec<&[f32]> = chans[..width].iter().map(Vec::as_slice).collect();
            for _ in 0..3 {
                old.write(&device[..width.min(2)], frames, 1_000.0);
                new.write_picked(|i| device.get(i).copied(), frames, 1_000.0);
            }
            let (a, b) = (
                old.capture(0.9).expect("old"),
                new.capture(0.9).expect("new"),
            );
            for side in 0..2 {
                let same = a.channels[side]
                    .iter()
                    .zip(&b.channels[side])
                    .all(|(x, y)| x.to_bits() == y.to_bits());
                assert!(same, "width {width} side {side}");
            }
        }
    }

    #[test]
    fn picked_inputs_pack_and_choose_channels() {
        let ring = RetroAudioRing::new(1.0, 1_000.0).expect("ring");
        assert_eq!(ring.inputs(), (0, Some(1)));
        for pick in [(5, Some(6)), (3, None), (0, Some(0)), (u16::MAX - 1, None)] {
            ring.set_inputs(pick.0, pick.1);
            assert_eq!(ring.inputs(), pick);
        }
        let chans: Vec<Vec<f32>> = (0..3).map(|c| vec![c as f32 + 1.0; 200]).collect();
        let device = |i: usize| chans.get(i).map(Vec::as_slice);
        // Right input missing on the device: the left one on both sides.
        ring.set_inputs(2, Some(7));
        ring.write_picked(device, 200, 1_000.0);
        let got = ring.capture(0.2).expect("copy");
        assert!(got.channels.iter().flatten().all(|s| *s == 3.0));
    }
}
