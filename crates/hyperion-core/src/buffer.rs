//! Planar audio storage and zero-copy views.
//!
//! The engine processes planar (non-interleaved) `f32` audio. A view is a channel-pointer
//! table plus a frame window, so splitting a block for sample-accurate automation and handing
//! channel pointers to a plugin (`float**`) cost nothing. Owned [`AudioBuffer`]s are allocated
//! off the audio thread and reused; every channel starts on a [`CHANNEL_ALIGN`]-byte boundary.
//!
//! Aliasing rules: views created through safe code can never alias a mutable view. Views created
//! with the `unsafe` `from_raw_parts` constructors must uphold the documented contract (this is
//! what the graph executor and plugin adapters do).

use core::fmt;
use core::iter::FusedIterator;
use core::marker::PhantomData;
use core::ops::Range;
use core::ptr::NonNull;

/// Byte alignment of the first sample of every channel inside an [`AudioBuffer`].
pub const CHANNEL_ALIGN: usize = 64;

const LINE_FLOATS: usize = CHANNEL_ALIGN / core::mem::size_of::<f32>();

#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct Line([f32; LINE_FLOATS]);

const _: () = assert!(core::mem::align_of::<Line>() == CHANNEL_ALIGN);
const _: () = assert!(core::mem::size_of::<Line>() == CHANNEL_ALIGN);

/// Owned planar audio storage with a fixed channel count and frame capacity.
///
/// Only [`AudioBuffer::new`] (and `clone`) allocate; every other method is real-time safe.
pub struct AudioBuffer {
    storage: NonNull<Line>,
    storage_len: usize,
    ptrs: Box<[*mut f32]>,
    capacity: usize,
    frames: usize,
}

// SAFETY: `AudioBuffer` uniquely owns its sample storage and its pointer table; the raw pointers
// only ever address that owned storage.
unsafe impl Send for AudioBuffer {}
// SAFETY: shared references only allow reads (views obtained through `&self` are read-only).
unsafe impl Sync for AudioBuffer {}

impl AudioBuffer {
    /// Allocates a zeroed buffer with `channels` channels and room for `capacity` frames.
    /// The current frame count starts at `capacity`.
    ///
    /// Not real-time safe (allocates).
    ///
    /// # Panics
    /// Panics if the requested size overflows `usize`.
    pub fn new(channels: usize, capacity: usize) -> Self {
        let lines_per_channel = capacity.div_ceil(LINE_FLOATS).max(1);
        let Some(storage_len) = lines_per_channel.checked_mul(channels) else {
            panic!("AudioBuffer::new: {channels} channels x {capacity} frames overflows usize");
        };
        let storage: &'static mut [Line] =
            Box::leak(vec![Line([0.0; LINE_FLOATS]); storage_len].into_boxed_slice());
        let storage = NonNull::from(storage).cast::<Line>();
        let base = storage.as_ptr().cast::<f32>();
        let ptrs = (0..channels)
            .map(|ch| {
                // SAFETY: `ch < channels`, so the offset `ch * lines_per_channel * LINE_FLOATS`
                // stays inside the allocation of `storage_len * LINE_FLOATS` floats.
                unsafe { base.add(ch * lines_per_channel * LINE_FLOATS) }
            })
            .collect();
        Self {
            storage,
            storage_len,
            ptrs,
            capacity,
            frames: capacity,
        }
    }

    /// Number of channels.
    pub fn num_channels(&self) -> usize {
        self.ptrs.len()
    }

    /// Maximum number of frames per channel.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Current number of frames (`<= capacity`).
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Sets the current frame count. Values above the capacity are clamped (debug builds assert).
    /// Real-time safe.
    pub fn set_frames(&mut self, frames: usize) {
        debug_assert!(
            frames <= self.capacity,
            "set_frames({frames}) exceeds capacity {}",
            self.capacity
        );
        self.frames = frames.min(self.capacity);
    }

    /// Read-only view of the current frames.
    pub fn view(&self) -> AudioView<'_> {
        // SAFETY: every pointer addresses `capacity >= frames` initialized samples owned by `self`;
        // the shared borrow of `self` forbids mutation for the view's lifetime.
        unsafe { AudioView::from_raw_parts(&self.ptrs, 0, self.frames) }
    }

    /// Mutable view of the current frames.
    pub fn view_mut(&mut self) -> AudioViewMut<'_> {
        // SAFETY: channels occupy disjoint regions of the owned storage and the unique borrow of
        // `self` guarantees exclusive access for the view's lifetime.
        unsafe { AudioViewMut::from_raw_parts(&self.ptrs, 0, self.frames) }
    }

    /// Channel `index` (current frames). Panics if `index >= num_channels()`.
    pub fn channel(&self, index: usize) -> &[f32] {
        let base = self.ptrs[index];
        // SAFETY: `base` addresses `capacity >= frames` initialized samples owned by `self`.
        unsafe { core::slice::from_raw_parts(base, self.frames) }
    }

    /// Mutable channel `index` (current frames). Panics if `index >= num_channels()`.
    pub fn channel_mut(&mut self, index: usize) -> &mut [f32] {
        let base = self.ptrs[index];
        // SAFETY: as in `channel`, and `&mut self` makes this the only live reference.
        unsafe { core::slice::from_raw_parts_mut(base, self.frames) }
    }

    /// Zeroes the current frames of every channel. Real-time safe.
    pub fn clear(&mut self) {
        self.view_mut().clear();
    }

    /// Channel pointer table for FFI hand-off (for example a VST3 `float**`). Each pointer is valid
    /// for `capacity()` frames while the returned borrow lives.
    pub fn channel_ptrs(&mut self) -> &[*mut f32] {
        &self.ptrs
    }
}

impl Clone for AudioBuffer {
    fn clone(&self) -> Self {
        let mut copy = Self::new(self.num_channels(), self.capacity);
        copy.set_frames(self.frames);
        copy.view_mut().copy_from(&self.view());
        copy
    }
}

impl Drop for AudioBuffer {
    fn drop(&mut self) {
        let slice = core::ptr::slice_from_raw_parts_mut(self.storage.as_ptr(), self.storage_len);
        // SAFETY: `storage`/`storage_len` come from leaking a `Box<[Line]>` of exactly this length
        // in `new`, and the box is rebuilt exactly once, here.
        drop(unsafe { Box::from_raw(slice) });
    }
}

impl fmt::Debug for AudioBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioBuffer")
            .field("channels", &self.num_channels())
            .field("frames", &self.frames)
            .field("capacity", &self.capacity)
            .finish()
    }
}

/// Read-only view of planar audio: `num_channels()` channels of `frames()` samples each.
#[derive(Clone, Copy)]
pub struct AudioView<'a> {
    channels: &'a [*mut f32],
    offset: usize,
    frames: usize,
    _marker: PhantomData<&'a [f32]>,
}

// SAFETY: an `AudioView` behaves like `&[&[f32]]`, which is `Send`.
unsafe impl Send for AudioView<'_> {}
// SAFETY: an `AudioView` behaves like `&[&[f32]]`, which is `Sync`.
unsafe impl Sync for AudioView<'_> {}

impl<'a> AudioView<'a> {
    /// A view with no channels and no frames.
    pub const fn empty() -> Self {
        Self {
            channels: &[],
            offset: 0,
            frames: 0,
            _marker: PhantomData,
        }
    }

    /// Creates a view from raw channel pointers.
    ///
    /// # Safety
    /// For every pointer `p` in `channels`, the range `p.add(offset)..p.add(offset + frames)` must
    /// be valid for reads, properly aligned and initialized, and must not be written through any
    /// other path for the whole lifetime `'a`.
    pub const unsafe fn from_raw_parts(
        channels: &'a [*mut f32],
        offset: usize,
        frames: usize,
    ) -> Self {
        Self {
            channels,
            offset,
            frames,
            _marker: PhantomData,
        }
    }

    /// Number of channels.
    pub const fn num_channels(&self) -> usize {
        self.channels.len()
    }

    /// Number of frames per channel.
    pub const fn frames(&self) -> usize {
        self.frames
    }

    /// `true` when the view has no channels or no frames.
    pub const fn is_empty(&self) -> bool {
        self.frames == 0 || self.channels.is_empty()
    }

    /// Channel `index`. Panics if `index >= num_channels()` (like slice indexing).
    pub fn channel(&self, index: usize) -> &'a [f32] {
        let base = self.channels[index];
        // SAFETY: guaranteed by the `from_raw_parts` contract.
        unsafe { core::slice::from_raw_parts(base.add(self.offset), self.frames) }
    }

    /// Channel `index`, or `None` if out of range.
    pub fn get_channel(&self, index: usize) -> Option<&'a [f32]> {
        (index < self.num_channels()).then(|| self.channel(index))
    }

    /// Iterates over the channels.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &'a [f32]> + use<'a> {
        let view = *self;
        (0..view.num_channels()).map(move |ch| view.channel(ch))
    }

    /// Sub-view of the frame window `range`. Panics if the range is out of bounds.
    pub fn slice(&self, range: Range<usize>) -> AudioView<'a> {
        assert!(
            range.start <= range.end && range.end <= self.frames,
            "AudioView::slice out of bounds"
        );
        AudioView {
            channels: self.channels,
            offset: self.offset + range.start,
            frames: range.end - range.start,
            _marker: PhantomData,
        }
    }

    /// Raw channel pointers (pointing at frame 0 of the underlying storage, before `offset()`).
    /// For FFI adapters only.
    pub const fn raw_channels(&self) -> &'a [*mut f32] {
        self.channels
    }

    /// Frame offset of this window into the underlying storage.
    pub const fn offset(&self) -> usize {
        self.offset
    }
}

impl fmt::Debug for AudioView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioView")
            .field("channels", &self.num_channels())
            .field("frames", &self.frames)
            .finish()
    }
}

/// Mutable view of planar audio: `num_channels()` channels of `frames()` samples each.
pub struct AudioViewMut<'a> {
    channels: &'a [*mut f32],
    offset: usize,
    frames: usize,
    _marker: PhantomData<&'a mut [f32]>,
}

// SAFETY: an `AudioViewMut` behaves like `&mut [&mut [f32]]`, which is `Send`.
unsafe impl Send for AudioViewMut<'_> {}
// SAFETY: `&AudioViewMut` only allows reads, like `&&mut [f32]`, which is `Sync`.
unsafe impl Sync for AudioViewMut<'_> {}

impl<'a> AudioViewMut<'a> {
    /// A view with no channels and no frames.
    pub const fn empty() -> Self {
        Self {
            channels: &[],
            offset: 0,
            frames: 0,
            _marker: PhantomData,
        }
    }

    /// Creates a mutable view from raw channel pointers.
    ///
    /// # Safety
    /// For every pointer `p` in `channels`, the range `p.add(offset)..p.add(offset + frames)` must
    /// be valid for reads and writes, properly aligned and initialized for the lifetime `'a`; the
    /// ranges of different channels must not overlap; and no other path may read or write them
    /// during `'a`.
    pub const unsafe fn from_raw_parts(
        channels: &'a [*mut f32],
        offset: usize,
        frames: usize,
    ) -> Self {
        Self {
            channels,
            offset,
            frames,
            _marker: PhantomData,
        }
    }

    /// Number of channels.
    pub const fn num_channels(&self) -> usize {
        self.channels.len()
    }

    /// Number of frames per channel.
    pub const fn frames(&self) -> usize {
        self.frames
    }

    /// `true` when the view has no channels or no frames.
    pub const fn is_empty(&self) -> bool {
        self.frames == 0 || self.channels.is_empty()
    }

    /// Channel `index`. Panics if `index >= num_channels()`.
    pub fn channel(&self, index: usize) -> &[f32] {
        let base = self.channels[index];
        // SAFETY: guaranteed by the `from_raw_parts` contract; `&self` prevents writes meanwhile.
        unsafe { core::slice::from_raw_parts(base.add(self.offset), self.frames) }
    }

    /// Mutable channel `index`. Panics if `index >= num_channels()`.
    pub fn channel_mut(&mut self, index: usize) -> &mut [f32] {
        let base = self.channels[index];
        // SAFETY: guaranteed by the `from_raw_parts` contract; `&mut self` makes this exclusive.
        unsafe { core::slice::from_raw_parts_mut(base.add(self.offset), self.frames) }
    }

    /// Mutable channel `index`, or `None` if out of range.
    pub fn get_channel_mut(&mut self, index: usize) -> Option<&mut [f32]> {
        if index < self.num_channels() {
            Some(self.channel_mut(index))
        } else {
            None
        }
    }

    /// Two distinct channels at once (for example left/right). Panics if `a == b` or either index
    /// is out of range.
    pub fn channel_pair_mut(&mut self, a: usize, b: usize) -> (&mut [f32], &mut [f32]) {
        assert!(a != b, "channel_pair_mut requires two distinct channels");
        let (pa, pb) = (self.channels[a], self.channels[b]);
        // SAFETY: distinct channels never overlap (constructor contract) and `&mut self` is exclusive.
        unsafe {
            (
                core::slice::from_raw_parts_mut(pa.add(self.offset), self.frames),
                core::slice::from_raw_parts_mut(pb.add(self.offset), self.frames),
            )
        }
    }

    /// Iterates over the channels mutably.
    pub fn channels_mut(&mut self) -> ChannelsMut<'_> {
        ChannelsMut {
            channels: self.channels,
            offset: self.offset,
            frames: self.frames,
            next: 0,
            _marker: PhantomData,
        }
    }

    /// Read-only view of the same frames.
    pub fn as_view(&self) -> AudioView<'_> {
        AudioView {
            channels: self.channels,
            offset: self.offset,
            frames: self.frames,
            _marker: PhantomData,
        }
    }

    /// Reborrows the view for a shorter lifetime.
    pub fn reborrow(&mut self) -> AudioViewMut<'_> {
        AudioViewMut {
            channels: self.channels,
            offset: self.offset,
            frames: self.frames,
            _marker: PhantomData,
        }
    }

    /// Mutable sub-view of the frame window `range`. Panics if the range is out of bounds.
    pub fn slice_mut(&mut self, range: Range<usize>) -> AudioViewMut<'_> {
        assert!(
            range.start <= range.end && range.end <= self.frames,
            "AudioViewMut::slice_mut out of bounds"
        );
        AudioViewMut {
            channels: self.channels,
            offset: self.offset + range.start,
            frames: range.end - range.start,
            _marker: PhantomData,
        }
    }

    /// Splits the view at frame `mid` into two disjoint views. Panics if `mid > frames()`.
    pub fn split_at(self, mid: usize) -> (AudioViewMut<'a>, AudioViewMut<'a>) {
        assert!(mid <= self.frames, "AudioViewMut::split_at out of bounds");
        (
            AudioViewMut {
                channels: self.channels,
                offset: self.offset,
                frames: mid,
                _marker: PhantomData,
            },
            AudioViewMut {
                channels: self.channels,
                offset: self.offset + mid,
                frames: self.frames - mid,
                _marker: PhantomData,
            },
        )
    }

    /// Sets every sample to `value`.
    pub fn fill(&mut self, value: f32) {
        for channel in self.channels_mut() {
            channel.fill(value);
        }
    }

    /// Sets every sample to zero.
    pub fn clear(&mut self) {
        self.fill(0.0);
    }

    /// Copies `src` into this view: `min(num_channels)` channels; remaining channels are untouched.
    /// Panics if the frame counts differ.
    pub fn copy_from(&mut self, src: &AudioView<'_>) {
        assert_eq!(self.frames, src.frames(), "copy_from: frame count mismatch");
        let n = self.num_channels().min(src.num_channels());
        for ch in 0..n {
            self.channel_mut(ch).copy_from_slice(src.channel(ch));
        }
    }

    /// Adds `src * gain` into this view (`min(num_channels)` channels). Panics if frame counts differ.
    pub fn mix_from(&mut self, src: &AudioView<'_>, gain: f32) {
        assert_eq!(self.frames, src.frames(), "mix_from: frame count mismatch");
        let n = self.num_channels().min(src.num_channels());
        for ch in 0..n {
            for (dst, s) in self.channel_mut(ch).iter_mut().zip(src.channel(ch)) {
                *dst += *s * gain;
            }
        }
    }

    /// Multiplies every sample by `gain`.
    pub fn scale(&mut self, gain: f32) {
        for channel in self.channels_mut() {
            for sample in channel.iter_mut() {
                *sample *= gain;
            }
        }
    }

    /// Applies a linear gain ramp: frame `i` is multiplied by `start + i * (end - start) / frames`.
    /// The first frame gets `start`; `end` is reached by the first frame after the block.
    pub fn scale_ramp(&mut self, start: f32, end: f32) {
        if self.frames == 0 {
            return;
        }
        let step = (end - start) / self.frames as f32;
        for channel in self.channels_mut() {
            let mut gain = start;
            for sample in channel.iter_mut() {
                *sample *= gain;
                gain += step;
            }
        }
    }

    /// Raw channel pointers (pointing at frame 0 of the underlying storage, before `offset()`).
    /// For FFI adapters only.
    pub const fn raw_channels(&self) -> &'a [*mut f32] {
        self.channels
    }

    /// Frame offset of this window into the underlying storage.
    pub const fn offset(&self) -> usize {
        self.offset
    }
}

impl<'a> From<AudioViewMut<'a>> for AudioView<'a> {
    fn from(view: AudioViewMut<'a>) -> Self {
        AudioView {
            channels: view.channels,
            offset: view.offset,
            frames: view.frames,
            _marker: PhantomData,
        }
    }
}

impl fmt::Debug for AudioViewMut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioViewMut")
            .field("channels", &self.num_channels())
            .field("frames", &self.frames)
            .finish()
    }
}

/// Iterator over the channels of an [`AudioViewMut`], yielding each channel once.
pub struct ChannelsMut<'a> {
    channels: &'a [*mut f32],
    offset: usize,
    frames: usize,
    next: usize,
    _marker: PhantomData<&'a mut [f32]>,
}

impl<'a> Iterator for ChannelsMut<'a> {
    type Item = &'a mut [f32];

    fn next(&mut self) -> Option<Self::Item> {
        let base = *self.channels.get(self.next)?;
        self.next += 1;
        // SAFETY: each channel is yielded at most once, channel ranges are disjoint, and the iterator
        // holds the exclusive borrow of the originating view for `'a`.
        Some(unsafe { core::slice::from_raw_parts_mut(base.add(self.offset), self.frames) })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.channels.len() - self.next;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for ChannelsMut<'_> {}
impl FusedIterator for ChannelsMut<'_> {}

impl fmt::Debug for ChannelsMut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelsMut")
            .field("remaining", &(self.channels.len() - self.next))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn auto_traits() {
        assert_send_sync::<AudioBuffer>();
        assert_send_sync::<AudioView<'static>>();
        assert_send_sync::<AudioViewMut<'static>>();
    }

    #[test]
    fn new_buffer_is_zeroed_and_aligned() {
        let mut buf = AudioBuffer::new(3, 100);
        assert_eq!(buf.num_channels(), 3);
        assert_eq!(buf.frames(), 100);
        for ch in 0..3 {
            assert!(buf.channel(ch).iter().all(|s| *s == 0.0));
        }
        for p in buf.channel_ptrs() {
            assert_eq!(*p as usize % CHANNEL_ALIGN, 0);
        }
    }

    #[test]
    fn zero_sized_buffers_are_valid() {
        let empty = AudioBuffer::new(0, 0);
        assert!(empty.view().is_empty());
        let mut no_frames = AudioBuffer::new(2, 0);
        assert_eq!(no_frames.view_mut().channel(1).len(), 0);
    }

    #[test]
    fn set_frames_limits_views() {
        let mut buf = AudioBuffer::new(2, 64);
        buf.set_frames(10);
        assert_eq!(buf.view().frames(), 10);
        assert_eq!(buf.view_mut().channel_mut(0).len(), 10);
    }

    #[test]
    fn split_halves_are_disjoint() {
        let mut buf = AudioBuffer::new(2, 8);
        let (mut left, mut right) = buf.view_mut().split_at(3);
        left.fill(1.0);
        right.fill(2.0);
        assert_eq!(buf.channel(0), &[1.0, 1.0, 1.0, 2.0, 2.0, 2.0, 2.0, 2.0]);
        assert_eq!(buf.channel(1), buf.channel(0));
    }

    #[test]
    fn slices_track_offsets() {
        let mut buf = AudioBuffer::new(1, 6);
        for (i, s) in buf.channel_mut(0).iter_mut().enumerate() {
            *s = i as f32;
        }
        let view = buf.view();
        let middle = view.slice(2..5);
        assert_eq!(middle.channel(0), &[2.0, 3.0, 4.0]);
        assert_eq!(middle.slice(1..2).channel(0), &[3.0]);
        assert_eq!(middle.offset(), 2);
    }

    #[test]
    fn mixing_helpers() {
        let mut src = AudioBuffer::new(2, 4);
        src.view_mut().fill(0.5);
        let mut dst = AudioBuffer::new(2, 4);
        dst.view_mut().fill(1.0);
        dst.view_mut().mix_from(&src.view(), 2.0);
        assert!(dst.channel(1).iter().all(|s| (*s - 2.0).abs() < 1e-7));
        dst.view_mut().scale(0.25);
        assert!(dst.channel(0).iter().all(|s| (*s - 0.5).abs() < 1e-7));
    }

    #[test]
    fn a_gain_ramp_starts_at_its_first_value() {
        let mut buf = AudioBuffer::new(1, 4);
        buf.view_mut().fill(1.0);
        buf.view_mut().scale_ramp(0.0, 1.0);
        assert_eq!(buf.channel(0), &[0.0, 0.25, 0.5, 0.75]);
    }

    #[test]
    fn channels_mut_yields_every_channel_once() {
        let mut buf = AudioBuffer::new(4, 2);
        let mut view = buf.view_mut();
        let iter = view.channels_mut();
        assert_eq!(iter.len(), 4);
        for (i, ch) in iter.enumerate() {
            ch.fill(i as f32);
        }
        for ch in 0..4 {
            assert_eq!(buf.channel(ch), &[ch as f32, ch as f32]);
        }
    }

    #[test]
    fn channel_pair_mut_gives_independent_channels() {
        let mut buf = AudioBuffer::new(2, 2);
        let mut view = buf.view_mut();
        let (l, r) = view.channel_pair_mut(0, 1);
        l.fill(-1.0);
        r.fill(1.0);
        assert_eq!(buf.channel(0), &[-1.0, -1.0]);
        assert_eq!(buf.channel(1), &[1.0, 1.0]);
    }

    #[test]
    fn clone_copies_samples() {
        let mut buf = AudioBuffer::new(2, 3);
        buf.view_mut().fill(0.75);
        buf.set_frames(2);
        let copy = buf.clone();
        assert_eq!(copy.frames(), 2);
        assert_eq!(copy.channel(1), &[0.75, 0.75]);
    }
}
