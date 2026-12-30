//! Real-time clip renderer.
//!
//! [`ClipRenderer::render`] is allocation-, lock-, I/O- and panic-free: the only buffer it touches
//! besides the output is the scratch allocated (and zero-filled, hence pre-faulted) by
//! [`ClipRenderer::new`]; every index into it is checked (`get`), so a broken invariant renders
//! silence instead of panicking. A request that needs more source frames than the scratch holds
//! (larger block or ratio than configured) is processed in chunks; since every sample is a pure
//! function of its timeline position, chunking never changes the result.

use hyperion_core::{AudioBuffer, AudioView, AudioViewMut};

use super::num::{floor_i64, i64_to_usize, to_f32, to_usize, trunc_f64, usize_to_i64};
use super::{
    ClipPitchWarp, ClipPlayback, ClipReader, ClipShaping, Interpolation, SourceInfo, pan_balance,
};

/// Source frames the scratch holds beyond `max_block_frames * max_ratio`: the interpolation
/// neighbourhood (one frame before, two after) plus rounding slack.
const SCRATCH_MARGIN: usize = 8;

/// Outcome of one [`ClipRenderer::render`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderStatus {
    /// Output frames inside the clip's timeline span (0 when muted or outside the block).
    pub frames: usize,
    /// The reader could not deliver some frames in time; they were rendered as silence.
    pub underrun: bool,
}

/// Renders audio clips into output blocks. One renderer per audio thread / track worker; it can
/// render any number of clips one after another.
#[derive(Debug)]
pub struct ClipRenderer {
    scratch: AudioBuffer,
}

/// The parts of a clip's playback that every sample of one render call shares.
struct Plan<'a> {
    /// First readable source frame (clamped).
    s0: i64,
    /// One past the last readable source frame (clamped to the source length).
    s1: i64,
    /// Output index of the first frame inside the clip.
    out_first: usize,
    /// Clip-relative offset of that frame.
    off_first: i64,
    /// Frames inside the clip in this block.
    count: usize,
    /// Output channels rendered (`<=` scratch channels).
    channels: usize,
    /// Source channel count.
    source_channels: usize,
    /// Balance gains, `None` for a mono output.
    balance: Option<[f32; 2]>,
    /// The clip's pitch envelope.
    warp: Option<&'a ClipPitchWarp>,
}

impl Plan<'_> {
    /// Source channel feeding output channel `ch`.
    fn source_channel(&self, ch: usize) -> usize {
        ch.min(self.source_channels.saturating_sub(1))
    }

    /// Balance gain of output channel `ch` (1 for a mono output; channels >= 1 use the right gain).
    fn balance_of(&self, ch: usize) -> f32 {
        match self.balance {
            None => 1.0,
            Some([left, right]) => {
                if ch == 0 {
                    left
                } else {
                    right
                }
            }
        }
    }
}

impl ClipRenderer {
    /// Read ratio the scratch is sized for by default: two octaves up at equal rates, or one
    /// octave up from a source at twice the output rate.
    pub const DEFAULT_MAX_RATIO: f64 = 4.0;

    /// Creates a renderer for outputs of up to `max_channels` channels and blocks of up to
    /// `max_block_frames` frames, with a scratch sized for read ratios up to `max_ratio` (values
    /// below 1 count as 1; non-finite values use [`DEFAULT_MAX_RATIO`](Self::DEFAULT_MAX_RATIO)).
    /// Larger blocks or ratios still render correctly, in more chunks.
    ///
    /// Allocates; call off the audio thread.
    ///
    /// # Panics
    /// Panics if the scratch size overflows `usize` (see [`AudioBuffer::new`]).
    pub fn new(max_channels: usize, max_block_frames: usize, max_ratio: f64) -> Self {
        let ratio = if max_ratio.is_finite() {
            max_ratio.max(1.0)
        } else {
            Self::DEFAULT_MAX_RATIO
        };
        #[allow(
            clippy::cast_precision_loss,
            reason = "block sizes are far below 2^53 frames"
        )]
        let frames =
            to_usize((max_block_frames as f64 * ratio).ceil()).saturating_add(SCRATCH_MARGIN);
        Self {
            scratch: AudioBuffer::new(max_channels.max(1), frames),
        }
    }

    /// Maximum output channels rendered; extra output channels are left untouched.
    pub fn max_channels(&self) -> usize {
        self.scratch.num_channels()
    }

    /// Source frames the scratch holds per read.
    pub fn scratch_frames(&self) -> usize {
        self.scratch.capacity()
    }

    /// Adds `clip`'s contribution for the timeline range `[block_start, block_start +
    /// out.frames())` into `out` (mono or multichannel), reading the source through `reader`.
    ///
    /// The output is accumulated (`+=`), never overwritten. Frames outside the clip, outside the
    /// readable source range, or not delivered by the reader receive nothing. Output channels
    /// beyond [`max_channels`](Self::max_channels) are left untouched (debug builds assert).
    ///
    /// Real-time safe: no allocation, lock, I/O or panic. Calls [`ClipReader::hint`] with the
    /// position following the block when the clip continues past it.
    pub fn render<R: ClipReader + ?Sized>(
        &mut self,
        clip: &ClipPlayback,
        reader: &mut R,
        block_start: i64,
        out: &mut AudioViewMut<'_>,
    ) -> RenderStatus {
        self.render_modulated(clip, reader, block_start, out, None)
    }

    /// [`render`](Self::render) with the clip's own shaping (sampler envelope, LFO and filter,
    /// gain and pan envelopes) applied to every clip sample before it is added to `out`.
    /// `None` renders exactly like `render`.
    pub fn render_modulated<R: ClipReader + ?Sized>(
        &mut self,
        clip: &ClipPlayback,
        reader: &mut R,
        block_start: i64,
        out: &mut AudioViewMut<'_>,
        mut modulation: Option<ClipShaping<'_>>,
    ) -> RenderStatus {
        let mut status = RenderStatus::default();
        let frames = out.frames();
        if clip.muted || clip.length <= 0 || frames == 0 || out.num_channels() == 0 {
            return status;
        }
        if !(clip.ratio.is_finite() && clip.ratio > 0.0) {
            return status;
        }
        let info = reader.info();
        if info.channels == 0 {
            return status;
        }
        debug_assert!(
            out.num_channels() <= self.scratch.num_channels(),
            "output has more channels than the renderer was created for"
        );

        let clip_end = clip.end();
        let first = clip.start.max(block_start);
        let last = clip_end.min(block_start.saturating_add(usize_to_i64(frames)));
        if last <= first {
            return status;
        }
        status.frames = i64_to_usize(last - first);

        let total = i64::try_from(info.frames).unwrap_or(i64::MAX);
        let s0 = clip.source_start.max(0);
        let s1 = clip.source_end.min(total);
        if s1 <= s0 {
            return status;
        }
        let plan = Plan {
            s0,
            s1,
            out_first: i64_to_usize(first - block_start),
            off_first: first - clip.start,
            count: status.frames,
            channels: out.num_channels().min(self.scratch.num_channels()),
            source_channels: info.channels,
            balance: (out.num_channels() > 1).then(|| pan_balance(clip.pan)),
            warp: modulation.as_ref().and_then(|shaping| shaping.pitch),
        };
        let next_offset = (last < clip_end).then(|| last - clip.start);

        // A pitch envelope moves the read position: never a plain copy.
        if clip.is_direct_copy() && plan.warp.is_none() {
            status.underrun = self.render_direct(clip, &plan, reader, out, &mut modulation);
            if let Some(offset) = next_offset {
                let play_start = s0.saturating_add(trunc_f64(clip.source_offset));
                reader.hint(play_start.saturating_add(offset), 1.0, false);
            }
        } else {
            status.underrun = self.render_interpolated(clip, &plan, reader, out, &mut modulation);
            if let Some(offset) = next_offset {
                let position = floor_i64(source_position(clip, &plan, offset));
                let rate = if clip.reversed {
                    -clip.ratio
                } else {
                    clip.ratio
                };
                reader.hint(position, rate, false);
            }
        }
        status
    }

    /// Ratio 1, integral offset, forward: copy with gain and balance, then fades (legacy order:
    /// `source * (gain * balance)`, times the fade gain inside fade regions).
    fn render_direct<R: ClipReader + ?Sized>(
        &mut self,
        clip: &ClipPlayback,
        plan: &Plan<'_>,
        reader: &mut R,
        out: &mut AudioViewMut<'_>,
        modulation: &mut Option<ClipShaping<'_>>,
    ) -> bool {
        let mut underrun = false;
        let play_start = plan.s0.saturating_add(trunc_f64(clip.source_offset));
        // Clip offsets of this block whose source frame is readable.
        let lo = plan.off_first.max(plan.s0.saturating_sub(play_start));
        let hi = plan
            .off_first
            .saturating_add(usize_to_i64(plan.count))
            .min(plan.s1.saturating_sub(play_start));
        let capacity = usize_to_i64(self.scratch.capacity().max(1));
        let mut offset = lo;
        while offset < hi {
            let n = (hi - offset).min(capacity);
            let len = i64_to_usize(n);
            let read = {
                let mut scratch = self.scratch.view_mut();
                let mut window = scratch.slice_mut(0..len.min(scratch.frames()));
                reader.read(play_start.saturating_add(offset), &mut window)
            };
            underrun |= read.underrun;
            let scratch = self.scratch.view();
            let dst_first = plan
                .out_first
                .saturating_add(i64_to_usize(offset - plan.off_first));
            for (ch, dst) in out.channels_mut().enumerate().take(plan.channels) {
                let src = scratch
                    .get_channel(plan.source_channel(ch))
                    .and_then(|s| s.get(..len));
                let dst = dst.get_mut(dst_first..dst_first.saturating_add(len));
                let (Some(src), Some(dst)) = (src, dst) else {
                    continue;
                };
                let gain = clip.gain * plan.balance_of(ch);
                for ((d, s), o) in dst.iter_mut().zip(src).zip(offset..) {
                    let mut v = *s * gain;
                    if clip.fades.is_fading(o, clip.length) {
                        v *= clip.fades.gain_at(o, clip.length);
                    }
                    if let Some(shaping) = modulation {
                        v = shaping.apply(v, o, ch, plan.balance.is_some());
                    }
                    *d += v;
                }
            }
            offset += n;
        }
        underrun
    }

    /// Fractional read: linear or Catmull-Rom from a scratch window of source frames (legacy
    /// order: `interpolated * (gain * fade)`, then times the balance on multichannel outputs).
    fn render_interpolated<R: ClipReader + ?Sized>(
        &mut self,
        clip: &ClipPlayback,
        plan: &Plan<'_>,
        reader: &mut R,
        out: &mut AudioViewMut<'_>,
        modulation: &mut Option<ClipShaping<'_>>,
    ) -> bool {
        let mut underrun = false;
        let capacity = self.scratch.capacity();
        // The fastest the read position moves in this clip.
        let fastest = clip.ratio * plan.warp.map_or(1.0, |w| w.max_speed().max(1.0e-6));
        let per_chunk = chunk_frames(capacity, fastest);
        let mut done = 0;
        while done < plan.count {
            let n = (plan.count - done).min(per_chunk);
            let off_a = plan.off_first.saturating_add(usize_to_i64(done));
            let off_b = off_a.saturating_add(usize_to_i64(n) - 1);
            let (pa, pb) = (
                source_position(clip, plan, off_a),
                source_position(clip, plan, off_b),
            );
            let (lo, hi) = if pa <= pb { (pa, pb) } else { (pb, pa) };
            #[allow(
                clippy::cast_precision_loss,
                reason = "source frame indices stay far below 2^53"
            )]
            let (s0f, s1f) = (plan.s0 as f64, plan.s1 as f64);
            // Skip chunks that read nothing (also when positions are NaN).
            if !(hi >= s0f && lo < s1f) {
                done += n;
                continue;
            }
            let win_lo = floor_i64(lo)
                .saturating_sub(1)
                .max(plan.s0)
                .min(plan.s1 - 1);
            let win_hi = floor_i64(hi)
                .saturating_add(2)
                .max(plan.s0)
                .min(plan.s1 - 1);
            debug_assert!(
                i64_to_usize(win_hi - win_lo + 1) <= capacity,
                "interpolation window exceeds the scratch"
            );
            let win_len = i64_to_usize(win_hi - win_lo + 1).min(capacity);
            let read = {
                let mut scratch = self.scratch.view_mut();
                let mut window = scratch.slice_mut(0..win_len.min(scratch.frames()));
                reader.read(win_lo, &mut window)
            };
            underrun |= read.underrun;
            let window = Window {
                view: self.scratch.view(),
                lo: win_lo,
                len: win_len,
                s0: plan.s0,
                s1: plan.s1,
            };
            let dst_first = plan.out_first.saturating_add(done);
            for (ch, dst) in out.channels_mut().enumerate().take(plan.channels) {
                let Some(data) = window.channel(plan.source_channel(ch)) else {
                    continue;
                };
                let Some(dst) = dst.get_mut(dst_first..dst_first.saturating_add(n)) else {
                    continue;
                };
                let balance = plan.balance.map(|_| plan.balance_of(ch));
                for (d, o) in dst.iter_mut().zip(off_a..) {
                    let p = source_position(clip, plan, o);
                    if !(p >= s0f && p < s1f) {
                        continue;
                    }
                    let v = match clip.interpolation {
                        Interpolation::Linear => window.linear(data, p),
                        Interpolation::CatmullRom => window.catmull_rom(data, p),
                    };
                    let mut s = v * (clip.gain * clip.fades.gain_at(o, clip.length));
                    if let Some(b) = balance {
                        s *= b;
                    }
                    if let Some(shaping) = modulation {
                        s = shaping.apply(s, o, ch, balance.is_some());
                    }
                    *d += s;
                }
            }
            done += n;
        }
        underrun
    }
}

/// Source position heard at clip offset `offset` (trim start + file offset + `offset * ratio`;
/// reversed: mirrored between the trims).
fn source_position(clip: &ClipPlayback, plan: &Plan<'_>, offset: i64) -> f64 {
    position_in_range(clip, plan.s0, plan.s1, offset, plan.warp)
}

/// Source position heard at clip offset `offset`, for the readable range `[s0, s1)`.
fn position_in_range(
    clip: &ClipPlayback,
    s0: i64,
    s1: i64,
    offset: i64,
    warp: Option<&ClipPitchWarp>,
) -> f64 {
    #[allow(
        clippy::cast_precision_loss,
        reason = "timeline offsets and source frames stay far below 2^53"
    )]
    let (s0, last, offset) = (s0 as f64, (s1 - 1) as f64, offset as f64);
    // With a pitch envelope the clip has read `warped(offset)` samples' worth by now.
    let offset = warp.map_or(offset, |w| w.warped(offset));
    let forward = s0 + clip.source_offset + offset * clip.ratio;
    if clip.reversed {
        last - (forward - s0)
    } else {
        forward
    }
}

/// Source frames `[first, first + len)` that [`ClipRenderer::render`] reads to render `clip` over
/// the timeline range `[block_start, block_start + frames)` (interpolation neighbours included),
/// clamped to the clip's readable range; `None` when the block reads nothing. Offline render
/// uses it to wait for streamed sources ([`ClipReader::wait_ready`]) before a block.
pub fn source_window(
    clip: &ClipPlayback,
    info: &SourceInfo,
    block_start: i64,
    frames: usize,
) -> Option<(i64, usize)> {
    source_window_warped(clip, None, info, block_start, frames)
}

/// [`source_window`] for a clip with a pitch envelope.
pub fn source_window_warped(
    clip: &ClipPlayback,
    warp: Option<&ClipPitchWarp>,
    info: &SourceInfo,
    block_start: i64,
    frames: usize,
) -> Option<(i64, usize)> {
    if clip.muted || clip.length <= 0 || frames == 0 || info.channels == 0 {
        return None;
    }
    if !(clip.ratio.is_finite() && clip.ratio > 0.0) {
        return None;
    }
    let first = clip.start.max(block_start);
    let last = clip
        .end()
        .min(block_start.saturating_add(usize_to_i64(frames)));
    if last <= first {
        return None;
    }
    let total = i64::try_from(info.frames).unwrap_or(i64::MAX);
    let s0 = clip.source_start.max(0);
    let s1 = clip.source_end.min(total);
    if s1 <= s0 {
        return None;
    }
    let (off_first, off_last) = (first - clip.start, last - 1 - clip.start);
    let (lo, hi) = if clip.is_direct_copy() && warp.is_none() {
        let play_start = s0.saturating_add(trunc_f64(clip.source_offset));
        (
            play_start.saturating_add(off_first),
            play_start.saturating_add(off_last).saturating_add(1),
        )
    } else {
        let a = position_in_range(clip, s0, s1, off_first, warp);
        let b = position_in_range(clip, s0, s1, off_last, warp);
        // Linear reads `floor(p)..=floor(p) + 1`, Catmull-Rom `floor(p) - 1..=floor(p) + 2`.
        (
            floor_i64(a.min(b)).saturating_sub(1),
            floor_i64(a.max(b)).saturating_add(3),
        )
    };
    let (lo, hi) = (lo.max(s0), hi.min(s1));
    (hi > lo).then(|| (lo, i64_to_usize(hi - lo)))
}

/// Output frames per chunk so that the source window of a chunk fits the scratch:
/// a window spans at most `(n - 1) * ratio + 5` frames.
fn chunk_frames(capacity: usize, ratio: f64) -> usize {
    #[allow(
        clippy::cast_precision_loss,
        reason = "scratch sizes are far below 2^53 frames"
    )]
    let span = capacity.saturating_sub(SCRATCH_MARGIN) as f64;
    to_usize((span / ratio).floor()).saturating_add(1)
}

/// A window of source frames `[lo, lo + len)` in the scratch, for a readable range `[s0, s1)`.
struct Window<'a> {
    view: AudioView<'a>,
    lo: i64,
    len: usize,
    s0: i64,
    s1: i64,
}

impl<'a> Window<'a> {
    fn channel(&self, ch: usize) -> Option<&'a [f32]> {
        self.view.get_channel(ch).and_then(|c| c.get(..self.len))
    }

    /// Sample at source frame `index` (0 if outside the window, which a correct plan never asks).
    fn at(&self, data: &[f32], index: i64) -> f32 {
        usize::try_from(index - self.lo)
            .ok()
            .and_then(|i| data.get(i))
            .copied()
            .unwrap_or(0.0)
    }

    /// The right neighbour is clamped to the last readable frame.
    fn linear(&self, data: &[f32], p: f64) -> f32 {
        let i0 = floor_i64(p);
        let i1 = i0.saturating_add(1).min(self.s1 - 1);
        let frac = to_f32(p - p.floor());
        let d0 = self.at(data, i0);
        let d1 = self.at(data, i1);
        d0 + (d1 - d0) * frac
    }

    /// 4-point Catmull-Rom, neighbours clamped to
    /// `[s0, s1 - 1]`.
    fn catmull_rom(&self, data: &[f32], p: f64) -> f32 {
        let i1 = floor_i64(p);
        #[allow(
            clippy::cast_precision_loss,
            reason = "source frame indices stay far below 2^53"
        )]
        let t = to_f32(p - i1 as f64);
        let at = |k: i64| self.at(data, k.max(self.s0).min(self.s1 - 1));
        let y0 = at(i1.saturating_sub(1));
        let y1 = at(i1);
        let y2 = at(i1.saturating_add(1));
        let y3 = at(i1.saturating_add(2));
        let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
        let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let a2 = -0.5 * y0 + 0.5 * y2;
        ((a0 * t + a1) * t + a2) * t + y1
    }
}

#[cfg(test)]
mod tests;
