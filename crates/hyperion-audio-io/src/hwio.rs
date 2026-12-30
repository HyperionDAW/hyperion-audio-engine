//! Device side of the Hardware Insert bridge: a capture of
//! the active physical inputs and a fixed table of stereo send slots, fed by the device callback.
//!
//! Per device block:
//! 1. [`HardwareIo::begin_block`] (device callback, before the engine renders) copies the active
//!    inputs into the capture, clears every slot's written flag and marks the block live.
//! 2. Inside the render, each Hardware Insert writes its send ([`HardwareIo::write_send`]) and
//!    reads its return ([`HardwareIo::read_input`]) from whatever engine worker renders it.
//! 3. [`HardwareIo::end_block`] (device callback, after the render) adds every written send to
//!    the physical outputs its slot chose and ends the live block.
//!
//! The [`crate::DeviceManager`] does steps 1 and 3 itself when a bridge is installed
//! ([`crate::DeviceManager::set_hardware_io`]) and configures it whenever a stream opens.
//!
//! Every buffer is allocated once in [`HardwareIo::with_capacity`]; samples live in atomics, so
//! the audio-thread methods take no lock, allocate nothing and need no `unsafe`.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};

use hyperion_core::{AudioView, AudioViewMut};

/// Send slots.
pub const MAX_SLOTS: usize = 16;
/// Highest physical channel index + 1 the maps cover.
pub const MAX_PHYSICAL_CHANNELS: usize = 256;
/// Default capacity: captured input channels.
pub const DEFAULT_MAX_INPUTS: usize = 64;
/// Default capacity: frames per device block.
pub const DEFAULT_MAX_FRAMES: usize = 8_192;

const NONE: i32 = -1;

fn zeros(len: usize) -> Box<[AtomicU32]> {
    (0..len).map(|_| AtomicU32::new(0)).collect()
}

fn unmapped(len: usize) -> Box<[AtomicI32]> {
    (0..len).map(|_| AtomicI32::new(NONE)).collect()
}

fn store(dst: &[AtomicU32], src: &[f32]) {
    for (d, s) in dst.iter().zip(src) {
        d.store(s.to_bits(), Ordering::Relaxed);
    }
}

fn index(value: i32) -> Option<usize> {
    usize::try_from(value).ok()
}

fn to_i32(value: Option<usize>) -> i32 {
    value
        .and_then(|v| i32::try_from(v).ok())
        .filter(|&v| usize::try_from(v).is_ok_and(|u| u < MAX_PHYSICAL_CHANNELS))
        .unwrap_or(NONE)
}

struct Slot {
    in_use: AtomicBool,
    written: AtomicBool,
    /// Frames of the live block already sent (the insert renders a block in one or more parts).
    frames: AtomicUsize,
    left_output: AtomicI32,
    right_output: AtomicI32,
    left: Box<[AtomicU32]>,
    right: Box<[AtomicU32]>,
}

impl Slot {
    fn new(frames: usize) -> Self {
        Self {
            in_use: AtomicBool::new(false),
            written: AtomicBool::new(false),
            frames: AtomicUsize::new(0),
            left_output: AtomicI32::new(NONE),
            right_output: AtomicI32::new(NONE),
            left: zeros(frames),
            right: zeros(frames),
        }
    }
}

/// The bridge: shared (`Arc`) between the device callback and the inserts.
pub struct HardwareIo {
    max_frames: usize,
    /// Physical input → capture row (packed active-input index), or -1.
    input_map: Box<[AtomicI32]>,
    /// Physical output → packed active-output index, or -1.
    output_map: Box<[AtomicI32]>,
    input_count: AtomicUsize,
    output_count: AtomicUsize,
    /// Frames of the configured device block (0: not configured).
    block_capacity: AtomicUsize,
    /// Frames of the live block (0: not live).
    live_frames: AtomicUsize,
    live: AtomicBool,
    capture: Box<[Box<[AtomicU32]>]>,
    slots: Box<[Slot]>,
}

impl fmt::Debug for HardwareIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HardwareIo")
            .field("max_frames", &self.max_frames)
            .field("max_inputs", &self.capture.len())
            .field("inputs", &self.input_channel_count())
            .field("outputs", &self.output_channel_count())
            .field("live", &self.is_live())
            .finish_non_exhaustive()
    }
}

impl Default for HardwareIo {
    fn default() -> Self {
        Self::new()
    }
}

impl HardwareIo {
    /// A bridge for up to [`DEFAULT_MAX_INPUTS`] captured inputs and [`DEFAULT_MAX_FRAMES`]
    /// frames per block (about 3 MB).
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_MAX_INPUTS, DEFAULT_MAX_FRAMES)
    }

    /// A bridge for up to `max_inputs` captured input channels and `max_frames` frames per
    /// device block. Everything is allocated here.
    pub fn with_capacity(max_inputs: usize, max_frames: usize) -> Self {
        Self {
            max_frames,
            input_map: unmapped(MAX_PHYSICAL_CHANNELS),
            output_map: unmapped(MAX_PHYSICAL_CHANNELS),
            input_count: AtomicUsize::new(0),
            output_count: AtomicUsize::new(0),
            block_capacity: AtomicUsize::new(0),
            live_frames: AtomicUsize::new(0),
            live: AtomicBool::new(false),
            capture: (0..max_inputs).map(|_| zeros(max_frames)).collect(),
            slots: (0..MAX_SLOTS).map(|_| Slot::new(max_frames)).collect(),
        }
    }

    // ---- device side -------------------------------------------------------------------------

    /// Device start, while no callback runs: `active_inputs` / `active_outputs` are the physical
    /// channel indices in callback order ([`crate::StreamInfo::input_channels`] /
    /// `output_channels`), `max_block` the period. Inputs beyond the capture capacity and
    /// channels at or above [`MAX_PHYSICAL_CHANNELS`] are left out. Returns `false` (the bridge
    /// never goes live) when `max_block` exceeds the frame capacity.
    pub fn configure(&self, active_inputs: &[u16], active_outputs: &[u16], max_block: u32) -> bool {
        self.live.store(false, Ordering::Release);
        for entry in self.input_map.iter().chain(self.output_map.iter()) {
            entry.store(NONE, Ordering::Relaxed);
        }
        let map = |table: &[AtomicI32], channels: &[u16], limit: usize| -> usize {
            let mut count = 0;
            for (packed, &physical) in channels.iter().enumerate().take(limit) {
                let physical = usize::from(physical);
                if let (Some(entry), Ok(packed)) = (table.get(physical), i32::try_from(packed)) {
                    entry.store(packed, Ordering::Relaxed);
                    count = count.max(physical + 1);
                }
            }
            count
        };
        let inputs = map(&self.input_map, active_inputs, self.capture.len());
        let outputs = map(&self.output_map, active_outputs, usize::MAX);
        self.input_count.store(inputs, Ordering::Relaxed);
        self.output_count.store(outputs, Ordering::Relaxed);
        let block = usize::try_from(max_block).unwrap_or(usize::MAX);
        let fits = block <= self.max_frames;
        self.block_capacity
            .store(if fits { block } else { 0 }, Ordering::Release);
        fits
    }

    /// The device stopped: no block is live until the next [`configure`](Self::configure).
    pub fn device_stopped(&self) {
        self.live.store(false, Ordering::Release);
        self.block_capacity.store(0, Ordering::Release);
        self.input_count.store(0, Ordering::Relaxed);
        self.output_count.store(0, Ordering::Relaxed);
    }

    /// Device callback, before the engine renders: captures `inputs` (packed active channels),
    /// clears every slot's send and starts the live block. A block longer than the configured
    /// period, an unconfigured bridge or one without an acquired slot (nothing would read the
    /// inputs, so they are not copied) is not live.
    pub fn begin_block(&self, inputs: &AudioView<'_>, frames: usize) {
        let capacity = self.block_capacity.load(Ordering::Acquire);
        let wanted = self.slots.iter().any(|s| s.in_use.load(Ordering::Acquire));
        if frames == 0 || frames > capacity || !wanted {
            self.live.store(false, Ordering::Release);
            return;
        }
        for (row, capture) in self.capture.iter().enumerate() {
            let target = &capture[..frames];
            let source = if row < inputs.num_channels() {
                inputs.channel(row)
            } else {
                &[]
            };
            store(target, source);
            for cell in target.iter().skip(source.len()) {
                cell.store(0, Ordering::Relaxed);
            }
        }
        for slot in self.slots.iter() {
            slot.written.store(false, Ordering::Relaxed);
            slot.frames.store(0, Ordering::Relaxed);
        }
        self.live_frames.store(frames, Ordering::Relaxed);
        self.live.store(true, Ordering::Release);
    }

    /// Device callback, after the engine rendered: adds each written send to its slot's physical
    /// outputs (packed `outputs`; inactive ones are skipped, the right channel is skipped when
    /// it goes to the left one's output) and ends the live block.
    pub fn end_block(&self, outputs: &mut AudioViewMut<'_>) {
        if !self.live.swap(false, Ordering::AcqRel) {
            return;
        }
        let channels = outputs.num_channels();
        let block = outputs.frames();
        let packed = |physical: i32| {
            index(physical)
                .and_then(|p| self.output_map.get(p))
                .and_then(|e| index(e.load(Ordering::Relaxed)))
                .filter(|&p| p < channels)
        };
        for slot in self.slots.iter() {
            if !slot.in_use.load(Ordering::Acquire) || !slot.written.load(Ordering::Acquire) {
                continue;
            }
            let frames = slot.frames.load(Ordering::Relaxed).min(block);
            let left = slot.left_output.load(Ordering::Relaxed);
            let right = slot.right_output.load(Ordering::Relaxed);
            let sends = [
                (packed(left), &slot.left),
                (packed(right).filter(|_| right != left), &slot.right),
            ];
            for (target, send) in sends {
                let Some(channel) = target else { continue };
                let out = outputs.channel_mut(channel);
                for (o, s) in out[..frames].iter_mut().zip(send.iter()) {
                    *o += f32::from_bits(s.load(Ordering::Relaxed));
                }
            }
        }
    }

    // ---- insert side (HardwareIoBridge) -----------------------------------------------------

    /// Reserves a send slot (outputs cleared); `None` when all [`MAX_SLOTS`] are taken. Control
    /// thread.
    pub fn acquire_slot(&self) -> Option<usize> {
        self.slots.iter().position(|slot| {
            let won = slot
                .in_use
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok();
            if won {
                slot.written.store(false, Ordering::Relaxed);
                slot.frames.store(0, Ordering::Relaxed);
                slot.left_output.store(NONE, Ordering::Relaxed);
                slot.right_output.store(NONE, Ordering::Relaxed);
            }
            won
        })
    }

    /// Returns a slot. Control thread.
    pub fn release_slot(&self, slot: usize) {
        if let Some(slot) = self.slots.get(slot) {
            slot.written.store(false, Ordering::Relaxed);
            slot.in_use.store(false, Ordering::Release);
        }
    }

    /// True inside a live device block. Audio thread.
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    /// Routes `slot`'s send to physical outputs `left` / `right` (`None`: not sent). Audio
    /// thread.
    pub fn set_slot_outputs(&self, slot: usize, left: Option<usize>, right: Option<usize>) {
        if let Some(slot) = self.slots.get(slot) {
            slot.left_output.store(to_i32(left), Ordering::Relaxed);
            slot.right_output.store(to_i32(right), Ordering::Relaxed);
        }
    }

    /// Appends the next part of `slot`'s send for this block (an insert renders a block in
    /// several parts when automation cuts it) and returns the frame of the block it starts at.
    /// `None`, with nothing written, when not live, the slot is unknown or not acquired, the
    /// halves differ in length or the part goes past the end of the block. Audio thread.
    pub fn write_send(&self, slot: usize, left: &[f32], right: &[f32]) -> Option<usize> {
        let s = self.slots.get(slot)?;
        if !self.is_live() || !s.in_use.load(Ordering::Acquire) || left.len() != right.len() {
            return None;
        }
        let start = s.frames.load(Ordering::Relaxed);
        let end = start.checked_add(left.len())?;
        if end > self.live_frames.load(Ordering::Relaxed) {
            return None;
        }
        store(s.left.get(start..end)?, left);
        store(s.right.get(start..end)?, right);
        s.frames.store(end, Ordering::Relaxed);
        s.written.store(true, Ordering::Release);
        Some(start)
    }

    /// Copies captured physical input `channel` into `destination`, from frame `offset` of the
    /// block on. `false`, leaving `destination` untouched, when not live, the channel is not
    /// captured or `destination` goes past the end of the block. Audio thread.
    pub fn read_input(&self, channel: usize, offset: usize, destination: &mut [f32]) -> bool {
        let block = self.live_frames.load(Ordering::Relaxed);
        let fits = offset
            .checked_add(destination.len())
            .is_some_and(|end| end <= block);
        if !self.is_live() || !fits {
            return false;
        }
        let Some(row) = self
            .input_map
            .get(channel)
            .and_then(|e| index(e.load(Ordering::Relaxed)))
            .and_then(|row| self.capture.get(row))
        else {
            return false;
        };
        for (d, s) in destination.iter_mut().zip(row.iter().skip(offset)) {
            *d = f32::from_bits(s.load(Ordering::Relaxed));
        }
        true
    }

    /// Physical inputs reachable on the running device: the highest captured channel + 1 (0
    /// when stopped).
    pub fn input_channel_count(&self) -> usize {
        self.input_count.load(Ordering::Relaxed)
    }

    /// Physical outputs reachable on the running device: the highest active channel + 1 (0 when
    /// stopped).
    pub fn output_channel_count(&self) -> usize {
        self.output_count.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    fn buffer(channels: usize, frames: usize, value: impl Fn(usize, usize) -> f32) -> AudioBuffer {
        let mut b = AudioBuffer::new(channels, frames);
        for ch in 0..channels {
            for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
                *s = value(ch, i);
            }
        }
        b
    }

    #[test]
    fn maps_counts_and_capacity() {
        let io = HardwareIo::with_capacity(2, 256);
        // Physical inputs 2, 5, 7 active; only two fit the capture.
        assert!(io.configure(&[2, 5, 7], &[0, 1, 4, 5], 128));
        assert_eq!(io.input_channel_count(), 6);
        assert_eq!(io.output_channel_count(), 6);
        assert!(!io.configure(&[0], &[0], 512), "block above the capacity");
        io.begin_block(&buffer(1, 512, |_, _| 0.0).view(), 512);
        assert!(!io.is_live());
        io.device_stopped();
        assert_eq!(io.input_channel_count(), 0);
    }

    #[test]
    fn inputs_are_readable_only_inside_the_live_block() {
        let io = HardwareIo::with_capacity(4, 256);
        io.configure(&[3, 1], &[0, 1], 64);
        let mut dst = [9.0f32; 64];
        assert!(!io.read_input(3, 0, &mut dst));
        let inputs = buffer(2, 64, |ch, i| (ch * 100 + i) as f32);
        io.begin_block(&inputs.view(), 64);
        assert!(!io.is_live(), "no insert holds a slot");
        io.acquire_slot().unwrap();
        io.begin_block(&inputs.view(), 64);
        assert!(io.is_live());
        assert!(io.read_input(3, 0, &mut dst));
        assert!((dst[5] - 5.0).abs() < f32::EPSILON); // physical 3 = packed 0
        assert!(io.read_input(1, 0, &mut dst[..10]));
        assert!((dst[5] - 105.0).abs() < f32::EPSILON); // physical 1 = packed 1
        assert!(io.read_input(3, 54, &mut dst[..10]));
        assert!((dst[5] - 59.0).abs() < f32::EPSILON, "from the offset on");
        assert!(!io.read_input(0, 0, &mut dst), "not active");
        assert!(
            !io.read_input(3, 0, &mut [0.0; 65]),
            "longer than the block"
        );
        assert!(!io.read_input(3, 55, &mut dst[..10]), "past the end");
        assert!(!io.read_input(3, usize::MAX, &mut dst[..10]));
        let mut out = buffer(2, 64, |_, _| 0.0);
        io.end_block(&mut out.view_mut());
        assert!(!io.is_live());
        assert!(!io.read_input(3, 0, &mut dst));
    }

    #[test]
    fn a_block_sent_in_parts_reaches_the_outputs_in_order() {
        let io = HardwareIo::with_capacity(1, 256);
        io.configure(&[], &[0, 1], 32);
        let slot = io.acquire_slot().unwrap();
        io.set_slot_outputs(slot, Some(0), Some(1));
        for _ in 0..2 {
            io.begin_block(&buffer(0, 32, |_, _| 0.0).view(), 32);
            assert_eq!(io.write_send(slot, &[1.0; 10], &[4.0; 10]), Some(0));
            assert_eq!(io.write_send(slot, &[2.0; 22], &[5.0; 22]), Some(10));
            assert_eq!(io.write_send(slot, &[3.0], &[3.0]), None, "block is full");
            let mut out = buffer(2, 32, |_, _| 0.0);
            io.end_block(&mut out.view_mut());
            for (ch, first, second) in [(0, 1.0f32, 2.0f32), (1, 4.0, 5.0)] {
                for (i, s) in out.channel(ch).iter().enumerate() {
                    let expected = if i < 10 { first } else { second };
                    assert!((s - expected).abs() < f32::EPSILON, "{ch} {i}: {s}");
                }
            }
        }
    }

    #[test]
    fn sends_are_added_to_the_chosen_outputs() {
        let io = HardwareIo::with_capacity(2, 256);
        io.configure(&[], &[0, 1, 4, 5], 32);
        let a = io.acquire_slot().unwrap();
        let b = io.acquire_slot().unwrap();
        let c = io.acquire_slot().unwrap();
        io.set_slot_outputs(a, Some(4), Some(5));
        io.set_slot_outputs(b, Some(1), Some(1)); // same channel: sent once
        io.set_slot_outputs(c, Some(2), None); // physical 2 is not active
        assert_eq!(
            io.write_send(a, &[1.0; 32], &[2.0; 32]),
            None,
            "not live yet"
        );

        io.begin_block(&buffer(0, 32, |_, _| 0.0).view(), 32);
        assert_eq!(
            io.write_send(a, &[1.0; 33], &[1.0; 33]),
            None,
            "longer than the block"
        );
        assert_eq!(
            io.write_send(a, &[1.0; 8], &[1.0; 4]),
            None,
            "halves differ"
        );
        assert_eq!(io.write_send(a, &[1.0; 32], &[2.0; 32]), Some(0));
        assert_eq!(io.write_send(b, &[0.25; 16], &[0.5; 16]), Some(0));
        assert_eq!(io.write_send(c, &[3.0; 32], &[3.0; 32]), Some(0));
        assert_eq!(io.write_send(MAX_SLOTS, &[], &[]), None);
        let mut out = buffer(4, 32, |_, _| 0.5);
        io.end_block(&mut out.view_mut());
        // Packed 2 = physical 4, packed 3 = physical 5.
        assert!(
            out.channel(2)
                .iter()
                .all(|s| (*s - 1.5).abs() < f32::EPSILON)
        );
        assert!(
            out.channel(3)
                .iter()
                .all(|s| (*s - 2.5).abs() < f32::EPSILON)
        );
        assert!((out.channel(1)[0] - 0.75).abs() < f32::EPSILON);
        assert!((out.channel(1)[16] - 0.5).abs() < f32::EPSILON);
        assert!(
            out.channel(0)
                .iter()
                .all(|s| (*s - 0.5).abs() < f32::EPSILON)
        );

        // The next block sends nothing until written again.
        io.begin_block(&buffer(0, 32, |_, _| 0.0).view(), 32);
        let mut out = buffer(4, 32, |_, _| 0.0);
        io.end_block(&mut out.view_mut());
        assert!((0..4).all(|ch| out.channel(ch).iter().all(|s| *s == 0.0)));
    }

    #[test]
    fn slots_run_out_and_come_back() {
        let io = HardwareIo::new();
        let taken: Vec<usize> = (0..MAX_SLOTS).map(|_| io.acquire_slot().unwrap()).collect();
        assert_eq!(taken, (0..MAX_SLOTS).collect::<Vec<_>>());
        assert!(io.acquire_slot().is_none());
        io.release_slot(7);
        assert_eq!(io.acquire_slot(), Some(7));
        // A released slot does not send.
        io.configure(&[], &[0], 16);
        io.begin_block(&buffer(0, 16, |_, _| 0.0).view(), 16);
        io.set_slot_outputs(3, Some(0), None);
        assert_eq!(io.write_send(3, &[1.0; 16], &[1.0; 16]), Some(0));
        io.release_slot(3);
        let mut out = buffer(1, 16, |_, _| 0.0);
        io.end_block(&mut out.view_mut());
        assert!(out.channel(0).iter().all(|s| *s == 0.0));
        assert_eq!(io.write_send(3, &[1.0; 16], &[1.0; 16]), None);
    }
}
