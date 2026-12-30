//! Click-free gain changes.
//!
//! * [`LinearSmoother`] (default): when the target changes, the value ramps linearly to it over a
//!   fixed number of frames. The ramp is a function of the frames elapsed since the change, not of
//!   block boundaries, so any block partition yields bit-identical values as long as targets are
//!   set at the same sample positions (the engine splits blocks at events).
//! * [`StereoFader`]: volume + pan smoothers combined with the balance law per frame.
//! * [`LegacyStereoGainRamp`]: matches HyperION 1.x behaviour: per block, a linear ramp
//!   from the previous block's per-channel gain to the new target (first frame gets the start
//!   gain, the target is reached only after the block); the first block after a reset jumps.
//!   Block-size dependent by nature; kept for parity tests against 1.x renders.

use hyperion_core::AudioViewMut;
use hyperion_dsp::smooth::scale_by_accumulated_ramp;

use super::law::{ControlSignal, apply_volume_pan, balance_left, balance_right};

/// Default fader smoothing time in seconds.
pub const DEFAULT_SMOOTHING_SECONDS: f64 = 0.005;

/// Ramp length in frames for `seconds` at `sample_rate` (rounded; 0 for invalid input).
pub fn smoothing_frames(sample_rate: f64, seconds: f64) -> u32 {
    let frames = (sample_rate * seconds).round();
    if !frames.is_finite() || frames <= 0.0 {
        return 0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "value is rounded, positive and clamped to the u32 range"
    )]
    let frames = frames.min(f64::from(u32::MAX)) as u32;
    frames
}

/// A value that follows its target with a linear ramp of fixed length.
///
/// Frame `k` (1-based) of a ramp from `start` to `target` over `n` frames is
/// `start + (target - start) / n * k`; frame `n` is exactly `target`. Retargeting mid-ramp starts
/// a new ramp from the last produced value. Real-time safe.
#[derive(Debug, Clone)]
pub struct LinearSmoother {
    ramp_frames: u32,
    start: f32,
    step: f32,
    target: f32,
    current: f32,
    pos: u32,
    len: u32,
    primed: bool,
}

impl LinearSmoother {
    /// A smoother whose ramps last `ramp_frames` frames (0 = changes apply instantly). The first
    /// [`glide`](Self::glide) jumps.
    pub const fn new(ramp_frames: u32) -> Self {
        Self {
            ramp_frames,
            start: 0.0,
            step: 0.0,
            target: 0.0,
            current: 0.0,
            pos: 0,
            len: 0,
            primed: false,
        }
    }

    /// A smoother with ramps of `seconds` at `sample_rate` (see [`smoothing_frames`]).
    pub fn with_time(sample_rate: f64, seconds: f64) -> Self {
        Self::new(smoothing_frames(sample_rate, seconds))
    }

    /// Ramp length in frames used for the next target change.
    pub fn ramp_frames(&self) -> u32 {
        self.ramp_frames
    }

    /// Changes the ramp length for later target changes (a running ramp keeps its length).
    pub fn set_ramp_frames(&mut self, frames: u32) {
        self.ramp_frames = frames;
    }

    /// Forgets the value: the next [`glide`](Self::glide) jumps (legacy "first block
    /// after reset" rule).
    pub fn unprime(&mut self) {
        self.primed = false;
        self.pos = 0;
        self.len = 0;
    }

    /// Jumps to `value` and holds it.
    pub fn jump(&mut self, value: f32) {
        let value = if value.is_finite() { value } else { 0.0 };
        self.primed = true;
        self.target = value;
        self.current = value;
        self.start = value;
        self.step = 0.0;
        self.pos = 0;
        self.len = 0;
    }

    /// Sets a new target at the current frame. An unchanged target leaves a running ramp alone;
    /// non-finite targets are ignored.
    pub fn glide(&mut self, target: f32) {
        if !target.is_finite() {
            return;
        }
        if !self.primed || self.ramp_frames == 0 {
            self.jump(target);
            return;
        }
        if target.to_bits() == self.target.to_bits() {
            return;
        }
        self.start = self.current;
        self.target = target;
        self.pos = 0;
        self.len = self.ramp_frames;
        self.step = (target - self.start) / self.ramp_frames as f32;
    }

    /// Current target.
    pub fn goal(&self) -> f32 {
        self.target
    }

    /// Value of the most recently produced frame (the target when steady).
    pub fn value(&self) -> f32 {
        self.current
    }

    /// `true` when no ramp is running: every following frame equals [`goal`](Self::goal).
    pub fn is_steady(&self) -> bool {
        self.pos >= self.len
    }

    /// Frames left in the running ramp.
    pub fn remaining_frames(&self) -> u32 {
        self.len.saturating_sub(self.pos)
    }

    fn value_at_pos(&self) -> f32 {
        if self.pos >= self.len {
            self.target
        } else {
            self.start + self.step * self.pos as f32
        }
    }

    /// Produces the next frame's value.
    pub fn tick(&mut self) -> f32 {
        if self.pos < self.len {
            self.pos += 1;
            self.current = self.value_at_pos();
        }
        self.current
    }

    /// Writes the values of the next `out.len()` frames.
    pub fn fill(&mut self, out: &mut [f32]) {
        let mut rest = out;
        while !self.is_steady() {
            let Some((first, tail)) = rest.split_first_mut() else {
                return;
            };
            *first = self.tick();
            rest = tail;
        }
        rest.fill(self.target);
    }

    /// Skips `frames` frames without producing them.
    pub fn advance(&mut self, frames: usize) {
        if self.is_steady() {
            return;
        }
        let step = u32::try_from(frames).unwrap_or(u32::MAX);
        self.pos = self.pos.saturating_add(step).min(self.len);
        self.current = self.value_at_pos();
    }
}

/// Track/bus fader stage: smoothed volume and pan combined with the balance law per frame
/// (`volume * balance(pan)`, mono views use volume only).
///
/// Volume and pan are smoothed separately, which differs from the legacy per-channel gain ramp
/// only while the pan crosses the centre within one ramp.
#[derive(Debug)]
pub struct StereoFader {
    volume: LinearSmoother,
    pan: LinearSmoother,
    volume_scratch: Box<[f32]>,
    pan_scratch: Box<[f32]>,
}

impl StereoFader {
    /// A fader stage with ramps of `ramp_frames` frames. `max_block` sizes the internal scratch
    /// (longer views are processed in chunks). Allocates; call off the audio thread.
    pub fn new(ramp_frames: u32, max_block: usize) -> Self {
        let len = max_block.max(1);
        Self {
            volume: LinearSmoother::new(ramp_frames),
            pan: LinearSmoother::new(ramp_frames),
            volume_scratch: vec![0.0; len].into_boxed_slice(),
            pan_scratch: vec![0.0; len].into_boxed_slice(),
        }
    }

    /// Forgets the current values: the next targets jump.
    pub fn reset(&mut self) {
        self.volume.unprime();
        self.pan.unprime();
    }

    /// Jumps to `volume` / `pan` with no glide.
    pub fn jump(&mut self, volume: f32, pan: f32) {
        self.volume.jump(volume);
        self.pan.jump(pan);
    }

    /// Sets the volume target (linear gain) at the current frame.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume.glide(volume);
    }

    /// Sets the pan target (`-1..=1`) at the current frame.
    pub fn set_pan(&mut self, pan: f32) {
        self.pan.glide(pan);
    }

    /// The volume smoother.
    pub fn volume(&self) -> &LinearSmoother {
        &self.volume
    }

    /// The pan smoother.
    pub fn pan(&self) -> &LinearSmoother {
        &self.pan
    }

    /// `true` when neither volume nor pan is ramping.
    pub fn is_steady(&self) -> bool {
        self.volume.is_steady() && self.pan.is_steady()
    }

    /// Applies the fader to `view` in place and advances the smoothers by its length.
    pub fn process(&mut self, view: &mut AudioViewMut<'_>) {
        let frames = view.frames();
        let chunk_len = self.volume_scratch.len().min(self.pan_scratch.len()).max(1);
        let mut done = 0;
        while done < frames {
            if self.is_steady() {
                let mut rest = view.slice_mut(done..frames);
                apply_volume_pan(
                    &mut rest,
                    ControlSignal::Constant(self.volume.goal()),
                    ControlSignal::Constant(self.pan.goal()),
                );
                return;
            }
            let n = (frames - done).min(chunk_len);
            let mut chunk = view.slice_mut(done..done + n);
            let Self {
                volume,
                pan,
                volume_scratch,
                pan_scratch,
            } = self;
            let volume_signal = signal(volume, &mut volume_scratch[..n]);
            let pan_signal = signal(pan, &mut pan_scratch[..n]);
            apply_volume_pan(&mut chunk, volume_signal, pan_signal);
            done += n;
        }
    }
}

/// Constant when the smoother is steady (skipping the per-frame fill), per-frame otherwise.
fn signal<'a>(smoother: &mut LinearSmoother, scratch: &'a mut [f32]) -> ControlSignal<'a> {
    if smoother.is_steady() {
        ControlSignal::Constant(smoother.goal())
    } else {
        smoother.fill(scratch);
        ControlSignal::PerFrame(scratch)
    }
}

/// Per-block fader/pan ramp; matches HyperION 1.x behaviour.
#[derive(Debug, Clone, Copy)]
pub struct LegacyStereoGainRamp {
    last_left: f32,
    last_right: f32,
}

impl Default for LegacyStereoGainRamp {
    fn default() -> Self {
        Self::new()
    }
}

impl LegacyStereoGainRamp {
    /// A ramp whose first block jumps to its target.
    pub const fn new() -> Self {
        Self {
            last_left: -1.0,
            last_right: -1.0,
        }
    }

    /// Forgets the previous gains; the next block jumps.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Applies `volume` and balance `pan` to the whole block, ramping each channel linearly from
    /// the previous block's gain (frame `i` gets `from + i * (to - from) / frames`). Channel 0 uses
    /// the left gain, every other channel the right gain; mono uses `volume` only.
    pub fn apply(&mut self, view: &mut AudioViewMut<'_>, volume: f32, pan: f32) {
        let channels = view.num_channels();
        if view.frames() == 0 || channels == 0 {
            return;
        }
        let stereo = channels >= 2;
        let target_left = volume * if stereo { balance_left(pan) } else { 1.0 };
        let target_right = volume * if stereo { balance_right(pan) } else { 1.0 };
        if self.last_left < 0.0 || self.last_right < 0.0 {
            self.last_left = target_left;
            self.last_right = target_right;
        }
        for (ch, samples) in view.channels_mut().enumerate() {
            if ch == 0 {
                fader_channel(samples, self.last_left, target_left);
            } else {
                fader_channel(samples, self.last_right, target_right);
            }
        }
        self.last_left = target_left;
        self.last_right = target_right;
    }
}

/// One channel of the legacy fader: a ramp when the gain moved by more than 1e-5 since the last
/// block, else a constant gain, skipped when it is within 1e-7 of unity.
fn fader_channel(samples: &mut [f32], from: f32, to: f32) {
    if (from - to).abs() > 1.0e-5 {
        scale_by_accumulated_ramp(samples, from, to);
    } else if (to - 1.0).abs() > 1.0e-7 {
        samples.iter_mut().for_each(|sample| *sample *= to);
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "these tests check bit-exact values on purpose"
)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    fn bits(x: f32) -> u32 {
        x.to_bits()
    }

    /// Deterministic block partitions of `total` frames: fixed sizes and a pseudo-random one.
    fn partitions(total: usize) -> Vec<Vec<usize>> {
        let mut out = Vec::new();
        for size in [1usize, 7, 32, 64, 512, 4096] {
            let mut sizes = Vec::new();
            let mut left = total;
            while left > 0 {
                let n = size.min(left);
                sizes.push(n);
                left -= n;
            }
            out.push(sizes);
        }
        let mut seed: u32 = 0x1234_5678;
        let mut sizes = Vec::new();
        let mut left = total;
        while left > 0 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = ((seed >> 16) as usize % 700 + 1).min(left);
            sizes.push(n);
            left -= n;
        }
        out.push(sizes);
        out
    }

    /// Splits `sizes` further so every event position starts a block (what the engine does).
    fn split_at_events(sizes: &[usize], events: &[usize]) -> Vec<(usize, usize)> {
        let mut blocks = Vec::new();
        let mut pos = 0;
        for &n in sizes {
            let end = pos + n;
            let mut start = pos;
            for &e in events {
                if e > start && e < end {
                    blocks.push((start, e));
                    start = e;
                }
            }
            blocks.push((start, end));
            pos = end;
        }
        blocks
    }

    #[test]
    fn first_target_jumps_then_ramps_linearly() {
        let mut s = LinearSmoother::new(4);
        s.glide(1.0);
        assert!(s.is_steady());
        let mut out = [0.0; 3];
        s.fill(&mut out);
        assert_eq!(out, [1.0; 3]);
        s.glide(0.0);
        assert!(!s.is_steady());
        let mut ramp = [9.0; 6];
        s.fill(&mut ramp);
        assert_eq!(ramp, [0.75, 0.5, 0.25, 0.0, 0.0, 0.0]);
        assert!(s.is_steady());
        assert_eq!(bits(s.value()), bits(0.0));
    }

    #[test]
    fn ramp_ends_exactly_on_target_and_retarget_is_continuous() {
        let mut s = LinearSmoother::new(3);
        s.jump(0.1);
        s.glide(0.7);
        let mut out = [0.0; 3];
        s.fill(&mut out);
        assert_eq!(bits(out[2]), bits(0.7));

        s.glide(0.0);
        let a = s.tick();
        s.glide(1.0); // mid-ramp: new ramp from `a`
        let b = s.tick();
        assert_eq!(bits(b), bits(a + (1.0 - a) / 3.0));
        // Same target again: the running ramp continues.
        let remaining = s.remaining_frames();
        s.glide(1.0);
        assert_eq!(s.remaining_frames(), remaining);
        s.glide(f32::NAN);
        assert_eq!(bits(s.goal()), bits(1.0));
    }

    #[test]
    fn zero_length_ramp_and_reset() {
        let mut s = LinearSmoother::new(0);
        s.glide(0.5);
        s.glide(0.25);
        assert!(s.is_steady());
        assert_eq!(bits(s.tick()), bits(0.25));
        let mut r = LinearSmoother::new(8);
        r.jump(1.0);
        r.glide(0.0);
        r.unprime();
        r.glide(0.3);
        assert!(r.is_steady());
        assert_eq!(bits(r.value()), bits(0.3));
        assert_eq!(smoothing_frames(48_000.0, DEFAULT_SMOOTHING_SECONDS), 240);
        assert_eq!(smoothing_frames(44_100.0, 0.005), 221);
        assert_eq!(smoothing_frames(f64::NAN, 0.005), 0);
    }

    #[test]
    fn advance_equals_producing_frames() {
        let mut a = LinearSmoother::new(100);
        a.jump(0.0);
        a.glide(1.0);
        let mut b = a.clone();
        let mut sink = [0.0; 37];
        a.fill(&mut sink);
        b.advance(37);
        assert_eq!(bits(a.tick()), bits(b.tick()));
        b.advance(1000);
        assert!(b.is_steady());
        assert_eq!(bits(b.value()), bits(1.0));
    }

    #[test]
    fn smoother_is_block_size_independent() {
        let total = 6000;
        let events: [(usize, f32); 5] =
            [(0, 0.2), (1000, 1.0), (1100, 0.0), (3000, 0.5), (3001, 0.9)];
        let event_positions: Vec<usize> = events.iter().map(|e| e.0).collect();
        let mut reference: Option<Vec<f32>> = None;
        for sizes in partitions(total) {
            let mut s = LinearSmoother::new(240);
            let mut out = vec![0.0f32; total];
            for (start, end) in split_at_events(&sizes, &event_positions) {
                for &(at, target) in &events {
                    if at == start {
                        s.glide(target);
                    }
                }
                s.fill(&mut out[start..end]);
            }
            match &reference {
                None => reference = Some(out),
                Some(r) => assert!(r.iter().zip(&out).all(|(a, b)| bits(*a) == bits(*b))),
            }
        }
    }

    #[test]
    fn stereo_fader_is_block_size_independent() {
        let total = 5000;
        let mut input = AudioBuffer::new(2, total);
        for ch in 0..2 {
            for (i, s) in input.channel_mut(ch).iter_mut().enumerate() {
                *s = ((i * (ch + 3)) as f32 * 0.013).sin();
            }
        }
        let events: [(usize, f32, f32); 4] = [
            (0, 1.0, 0.0),
            (700, 0.3, -1.0),
            (701, 0.5, 0.8),
            (2500, 1.2, -0.2),
        ];
        let positions: Vec<usize> = events.iter().map(|e| e.0).collect();
        let mut reference: Option<AudioBuffer> = None;
        for (pi, sizes) in partitions(total).into_iter().enumerate() {
            // Different scratch sizes must not matter either.
            let mut fader = StereoFader::new(240, if pi % 2 == 0 { 16 } else { 1024 });
            let mut buf = input.clone();
            for (start, end) in split_at_events(&sizes, &positions) {
                for &(at, v, p) in &events {
                    if at == start {
                        fader.set_volume(v);
                        fader.set_pan(p);
                    }
                }
                let mut view = buf.view_mut();
                let mut block = view.slice_mut(start..end);
                fader.process(&mut block);
            }
            match &reference {
                None => reference = Some(buf),
                Some(r) => {
                    for ch in 0..2 {
                        assert!(
                            r.channel(ch)
                                .iter()
                                .zip(buf.channel(ch))
                                .all(|(a, b)| bits(*a) == bits(*b))
                        );
                    }
                }
            }
        }
        // Steady state equals the plain strip gain.
        let r = reference.unwrap();
        let g = super::super::law::StereoGain::balance(1.2, -0.2, 2);
        let i = total - 1;
        assert_eq!(bits(r.channel(0)[i]), bits(input.channel(0)[i] * g.left));
        assert_eq!(bits(r.channel(1)[i]), bits(input.channel(1)[i] * g.right));
    }

    #[test]
    fn legacy_ramp_matches_cpp_convention() {
        let mut ramp = LegacyStereoGainRamp::new();
        let mut buf = AudioBuffer::new(3, 4);
        buf.view_mut().fill(1.0);
        // First block jumps: constant gains.
        ramp.apply(&mut buf.view_mut(), 0.5, 0.5);
        assert_eq!(buf.channel(0), &[0.25; 4]);
        assert_eq!(buf.channel(1), &[0.5; 4]);
        assert_eq!(buf.channel(2), &[0.5; 4]);

        // Second block ramps from the previous gains; first frame gets the start gain.
        buf.view_mut().fill(1.0);
        ramp.apply(&mut buf.view_mut(), 1.0, 0.0);
        let step_l = (1.0f32 - 0.25) / 4.0;
        let mut g = 0.25f32;
        for i in 0..4 {
            assert_eq!(bits(buf.channel(0)[i]), bits(g));
            g += step_l;
        }
        assert_eq!(buf.channel(1), &[0.5, 0.625, 0.75, 0.875]);
        assert_eq!(buf.channel(2), &[0.5, 0.625, 0.75, 0.875]);

        // Unity, unchanged: untouched. Tiny change below 1e-5: constant target gain.
        buf.view_mut().fill(0.3);
        ramp.apply(&mut buf.view_mut(), 1.0, 0.0);
        assert_eq!(buf.channel(0), &[0.3; 4]);
        buf.view_mut().fill(1.0);
        ramp.apply(&mut buf.view_mut(), 1.000_005, 0.0);
        assert!(buf.channel(0).iter().all(|s| bits(*s) == bits(1.000_005)));

        // Mono: pan ignored. Reset: next block jumps.
        ramp.reset();
        let mut mono = AudioBuffer::new(1, 2);
        mono.view_mut().fill(1.0);
        ramp.apply(&mut mono.view_mut(), 0.5, -1.0);
        assert_eq!(mono.channel(0), &[0.5, 0.5]);
    }
}
