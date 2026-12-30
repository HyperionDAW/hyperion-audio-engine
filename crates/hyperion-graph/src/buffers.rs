//! Plan-owned audio buffers and the mixing primitives used when a consumer sums its inputs.
//!
//! Buffers are allocated (and pre-faulted) when a plan is compiled. On the audio thread they are
//! only addressed through raw views; the compile-time buffer assignment guarantees that no two
//! steps that may run concurrently touch the same buffer mutably (see `compile.rs`).

use core::sync::atomic::{AtomicBool, Ordering};

use hyperion_core::{AudioBuffer, AudioView, AudioViewMut};

/// A view of the first `channels` channels of plan buffer `buf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BufRef {
    pub buf: u32,
    pub channels: u16,
}

/// Fixed set of planar buffers with per-buffer "logically silent" flags.
///
/// A silent flag means "treat the contents as zeros"; the samples themselves may be stale and are
/// only zeroed when a processor needs to see them (lazy clearing keeps idle tracks cheap).
pub(crate) struct BufferPool {
    _storage: Vec<AudioBuffer>,
    ptrs: Box<[*mut f32]>,
    starts: Box<[u32]>,
    channels: Box<[u16]>,
    silent: Box<[AtomicBool]>,
    capacity: usize,
}

// SAFETY: the pool owns its sample memory (through `_storage`); the raw pointers only address that
// memory. Concurrent access is coordinated by the plan schedule (see module docs).
unsafe impl Send for BufferPool {}
// SAFETY: as above; shared access hands out views only through `unsafe` methods whose callers
// uphold the schedule's exclusivity rules. Flags are atomics.
unsafe impl Sync for BufferPool {}

impl BufferPool {
    /// Allocates one buffer per entry of `channels`, each with `capacity` frames.
    pub fn new(channels: &[u16], capacity: usize) -> Self {
        let mut storage = Vec::with_capacity(channels.len());
        let mut ptrs = Vec::new();
        let mut starts = Vec::with_capacity(channels.len());
        for &ch in channels {
            let mut buf = AudioBuffer::new(usize::from(ch), capacity);
            // Pre-fault: `AudioBuffer::new` writes every sample, but touch again to be explicit
            // about the intent (cheap, off the audio thread).
            buf.clear();
            starts.push(u32::try_from(ptrs.len()).unwrap_or(u32::MAX));
            ptrs.extend_from_slice(buf.channel_ptrs());
            storage.push(buf);
        }
        Self {
            _storage: storage,
            ptrs: ptrs.into_boxed_slice(),
            starts: starts.into_boxed_slice(),
            channels: channels.into(),
            silent: channels.iter().map(|_| AtomicBool::new(true)).collect(),
            capacity,
        }
    }

    /// Number of buffers.
    pub fn len(&self) -> usize {
        self.channels.len()
    }

    fn table(&self, r: BufRef) -> &[*mut f32] {
        let start = self.starts[r.buf as usize] as usize;
        let ch = usize::from(r.channels.min(self.channels[r.buf as usize]));
        &self.ptrs[start..start + ch]
    }

    /// Read-only view of `r` with `frames` frames.
    ///
    /// # Safety
    /// `frames <= capacity`, and no step may write the buffer while the view is alive.
    pub unsafe fn view(&self, r: BufRef, frames: usize) -> AudioView<'_> {
        debug_assert!(frames <= self.capacity);
        // SAFETY: the table addresses `capacity >= frames` initialized samples per channel owned
        // by this pool; the caller guarantees there is no concurrent writer.
        unsafe { AudioView::from_raw_parts(self.table(r), 0, frames) }
    }

    /// Mutable view of `r` with `frames` frames.
    ///
    /// # Safety
    /// `frames <= capacity`, and the caller is the only step accessing the buffer while the view
    /// is alive.
    pub unsafe fn view_mut(&self, r: BufRef, frames: usize) -> AudioViewMut<'_> {
        debug_assert!(frames <= self.capacity);
        // SAFETY: distinct channels never overlap; exclusivity is guaranteed by the caller.
        unsafe { AudioViewMut::from_raw_parts(self.table(r), 0, frames) }
    }

    /// Whether buffer `buf` is logically silent.
    pub fn is_silent(&self, buf: u32) -> bool {
        self.silent[buf as usize].load(Ordering::Relaxed)
    }

    /// Sets the silent flag of buffer `buf`.
    pub fn set_silent(&self, buf: u32, silent: bool) {
        self.silent[buf as usize].store(silent, Ordering::Relaxed);
    }
}

impl core::fmt::Debug for BufferPool {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BufferPool")
            .field("buffers", &self.len())
            .field("capacity", &self.capacity)
            .finish()
    }
}

/// Channel mapping resolved against the declared bus widths at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedMap {
    /// Channel `i` feeds channel `i` for `i < count`.
    Identity(u16),
    /// Source channel 0 feeds destination channels `0..dst_count`.
    Broadcast(u16),
    /// Source `src + k` feeds destination `dst + k` for `k < count`.
    Range { src: u16, dst: u16, count: u16 },
}

impl ResolvedMap {
    /// Source channel feeding destination channel `dst`, if any.
    #[inline]
    pub fn source_for(self, dst: usize) -> Option<usize> {
        match self {
            Self::Identity(count) => (dst < usize::from(count)).then_some(dst),
            Self::Broadcast(count) => (dst < usize::from(count)).then_some(0),
            Self::Range { src, dst: d, count } => {
                let (src, d, count) = (usize::from(src), usize::from(d), usize::from(count));
                (dst >= d && dst < d + count).then(|| src + dst - d)
            }
        }
    }
}

/// Source samples of one channel as up to two contiguous parts (ring buffers wrap).
pub(crate) type Parts<'a> = (&'a [f32], &'a [f32]);

/// Accumulates mix contributions into a destination view. The first non-silent contribution
/// writes (copy or zero), later ones add, so a destination fed by one source costs one copy.
pub(crate) struct MixTarget<'v, 'b> {
    dst: &'v mut AudioViewMut<'b>,
    written: bool,
}

impl<'v, 'b> MixTarget<'v, 'b> {
    pub fn new(dst: &'v mut AudioViewMut<'b>) -> Self {
        Self {
            dst,
            written: false,
        }
    }

    /// `true` once a contribution has been written.
    pub fn written(&self) -> bool {
        self.written
    }

    /// Adds `src_channel(i) * gain` according to `map`.
    pub fn add<'s>(
        &mut self,
        map: ResolvedMap,
        gain: f32,
        mut src_channel: impl FnMut(usize) -> Option<Parts<'s>>,
    ) {
        let first = !self.written;
        self.written = true;
        for ch in 0..self.dst.num_channels() {
            let parts = map.source_for(ch).and_then(&mut src_channel);
            let dst = self.dst.channel_mut(ch);
            match parts {
                Some((a, b)) => {
                    debug_assert_eq!(a.len() + b.len(), dst.len());
                    let (da, db) = dst.split_at_mut(a.len().min(dst.len()));
                    if first {
                        copy_scaled(da, a, gain);
                        copy_scaled(db, b, gain);
                    } else {
                        add_scaled(da, a, gain);
                        add_scaled(db, b, gain);
                    }
                }
                None if first => dst.fill(0.0),
                None => {}
            }
        }
    }
}

impl MixTarget<'_, '_> {
    /// Adds `src_channel(i) * gain * weight(frame)` according to `map` (route cross-fades).
    pub fn add_weighted<'s>(
        &mut self,
        map: ResolvedMap,
        gain: f32,
        weight: impl Fn(usize) -> f32,
        mut src_channel: impl FnMut(usize) -> Option<Parts<'s>>,
    ) {
        let first = !self.written;
        self.written = true;
        for ch in 0..self.dst.num_channels() {
            let parts = map.source_for(ch).and_then(&mut src_channel);
            let dst = self.dst.channel_mut(ch);
            match parts {
                Some((a, b)) => {
                    let src = a.iter().chain(b.iter());
                    for (i, (d, s)) in dst.iter_mut().zip(src).enumerate() {
                        let v = *s * gain * weight(i);
                        if first {
                            *d = v;
                        } else {
                            *d += v;
                        }
                    }
                }
                None if first => dst.fill(0.0),
                None => {}
            }
        }
    }
}

/// `true` if `gain` is exactly 1.0 (the mix is a plain copy/add).
#[inline]
pub(crate) fn is_unity(gain: f32) -> bool {
    gain.to_bits() == 1.0f32.to_bits()
}

#[inline]
fn copy_scaled(dst: &mut [f32], src: &[f32], gain: f32) {
    if is_unity(gain) {
        let n = dst.len().min(src.len());
        dst[..n].copy_from_slice(&src[..n]);
    } else {
        for (d, s) in dst.iter_mut().zip(src) {
            *d = *s * gain;
        }
    }
}

#[inline]
fn add_scaled(dst: &mut [f32], src: &[f32], gain: f32) {
    if is_unity(gain) {
        for (d, s) in dst.iter_mut().zip(src) {
            *d += *s;
        }
    } else {
        for (d, s) in dst.iter_mut().zip(src) {
            *d += *s * gain;
        }
    }
}

/// Legacy containment: clamp to ±32 and replace non-finite samples with 0.
pub(crate) fn sanitize(view: &mut AudioViewMut<'_>) {
    for channel in view.channels_mut() {
        for s in channel.iter_mut() {
            *s = if s.is_finite() {
                s.clamp(-32.0, 32.0)
            } else {
                0.0
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_maps() {
        assert_eq!(ResolvedMap::Identity(2).source_for(1), Some(1));
        assert_eq!(ResolvedMap::Identity(2).source_for(2), None);
        assert_eq!(ResolvedMap::Broadcast(2).source_for(1), Some(0));
        let r = ResolvedMap::Range {
            src: 1,
            dst: 2,
            count: 2,
        };
        assert_eq!(r.source_for(1), None);
        assert_eq!(r.source_for(2), Some(1));
        assert_eq!(r.source_for(3), Some(2));
        assert_eq!(r.source_for(4), None);
    }

    #[test]
    fn mix_target_copies_then_adds() {
        let pool = BufferPool::new(&[2], 4);
        let r = BufRef {
            buf: 0,
            channels: 2,
        };
        // SAFETY: single-threaded test, one live view.
        let mut view = unsafe { pool.view_mut(r, 4) };
        view.fill(9.0);
        let ones = [1.0f32; 4];
        let halves = [0.5f32; 4];
        {
            let mut t = MixTarget::new(&mut view);
            t.add(ResolvedMap::Identity(1), 2.0, |_| {
                Some((&ones[..1], &ones[1..]))
            });
            t.add(ResolvedMap::Broadcast(2), 1.0, |_| Some((&halves[..], &[])));
            assert!(t.written());
        }
        assert_eq!(view.channel(0), &[2.5; 4]);
        // Channel 1 was uncovered by the first contribution (zeroed), then fed by the broadcast.
        assert_eq!(view.channel(1), &[0.5; 4]);
    }

    #[test]
    fn sanitize_contains() {
        let pool = BufferPool::new(&[1], 4);
        // SAFETY: single-threaded test, one live view.
        let mut view = unsafe {
            pool.view_mut(
                BufRef {
                    buf: 0,
                    channels: 1,
                },
                4,
            )
        };
        view.channel_mut(0)
            .copy_from_slice(&[f32::NAN, 100.0, -100.0, 0.25]);
        sanitize(&mut view);
        assert_eq!(view.channel(0), &[0.0, 32.0, -32.0, 0.25]);
    }
}
