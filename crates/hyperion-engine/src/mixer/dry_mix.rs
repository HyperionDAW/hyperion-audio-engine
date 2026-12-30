//! Wet/dry mix of one insert slot with a latency-aligned dry path.
//!
//! A slot's mix blends the insert's output (wet) with the signal that entered it (dry). An
//! insert that reports latency returns its output late by that many frames, so the dry copy is
//! held back by the same amount: both meet at the same sample and a partial mix does not comb
//! or double transients (1.x: behaviour reference
//! only).
//!
//! All memory is allocated in [`DryMix::new`]; the block calls are real-time safe.

use hyperion_core::{AudioBuffer, AudioViewMut};

/// Mix values at or above this are fully wet (legacy threshold).
pub const FULLY_WET: f32 = 0.999;

/// A slot mix as the engine applies it: `0..=1`, anything not finite is fully wet.
pub fn sanitize_mix(mix: f32) -> f32 {
    if mix.is_finite() {
        mix.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// A fixed delay for a signal that arrives in blocks: what goes in comes out `frames` frames
/// later. Used for the dry copy of a whole effect chain, which is held back by the chain's
/// latency (as in 1.x).
#[derive(Debug)]
pub struct DelayLine {
    ring: AudioBuffer,
    position: usize,
}

impl DelayLine {
    /// A delay of `frames` frames for `channels` channels. Allocates.
    pub fn new(channels: usize, frames: usize) -> Self {
        Self {
            ring: AudioBuffer::new(if frames == 0 { 0 } else { channels }, frames),
            position: 0,
        }
    }

    /// The delay in frames.
    pub fn frames(&self) -> usize {
        if self.ring.num_channels() == 0 {
            0
        } else {
            self.ring.frames()
        }
    }

    /// Delays frames `first..last` of `buffer` in place. Real-time safe.
    pub fn process(&mut self, buffer: &mut AudioBuffer, first: usize, last: usize) {
        let delay = self.frames();
        if delay == 0 || last <= first {
            return;
        }
        let mut end = self.position;
        for ch in 0..buffer.num_channels().min(self.ring.num_channels()) {
            let Some(samples) = buffer.channel_mut(ch).get_mut(first..last) else {
                continue;
            };
            let ring = self.ring.channel_mut(ch);
            let mut position = self.position;
            for s in samples {
                if let Some(held) = ring.get_mut(position) {
                    core::mem::swap(held, s);
                }
                position += 1;
                if position >= delay {
                    position = 0;
                }
            }
            end = position;
        }
        self.position = end;
    }

    /// Takes the delayed signal of `old` (same channel count and delay), leaving `old` with
    /// this line's. Real-time safe.
    pub fn adopt(&mut self, old: &mut Self) {
        if self.ring.num_channels() == old.ring.num_channels()
            && self.ring.frames() == old.ring.frames()
        {
            core::mem::swap(&mut self.ring, &mut old.ring);
            core::mem::swap(&mut self.position, &mut old.position);
        }
    }

    /// Forgets the delayed signal. Real-time safe.
    pub fn reset(&mut self) {
        self.ring.clear();
        self.position = 0;
    }
}

/// The dry path of one insert slot: a copy of the slot's input, delayed by the slot's latency
/// and blended with its output.
#[derive(Debug)]
pub struct DryMix {
    /// The slot's input of the current block.
    dry: AudioBuffer,
    /// Frames captured into `dry`.
    captured: usize,
    /// Delay line of `latency` frames per channel (no channels when the latency is 0).
    ring: AudioBuffer,
    /// Next write (and read: the ring is exactly as long as the delay) position.
    position: usize,
    /// Mix at the end of the last block (`None` before the first one).
    last_mix: Option<f32>,
    /// Frames moved through the delay line since it was made or reset, up to its length.
    filled: usize,
}

impl DryMix {
    /// A dry path for `channels` channels, blocks of up to `max_frames` frames and a slot
    /// latency of `latency` frames. Allocates.
    pub fn new(channels: usize, max_frames: usize, latency: usize) -> Self {
        Self {
            dry: AudioBuffer::new(channels, max_frames),
            captured: 0,
            ring: AudioBuffer::new(if latency == 0 { 0 } else { channels }, latency),
            position: 0,
            last_mix: None,
            filled: 0,
        }
    }

    /// Delay of the dry path in frames.
    pub fn latency(&self) -> usize {
        self.ring.frames()
    }

    /// Whether the last block ended fully dry, or none was mixed yet: a block that stays dry
    /// needs no wet signal.
    pub fn is_dry(&self) -> bool {
        !self.last_mix.is_some_and(|mix| mix > 0.0)
    }

    /// Keeps the slot's input (call in front of the insert). Real-time safe.
    pub fn capture(&mut self, input: &AudioViewMut<'_>) {
        let frames = input.frames().min(self.dry.frames());
        for ch in 0..self.dry.num_channels() {
            let kept = self.dry.channel_mut(ch);
            if ch < input.num_channels() {
                kept[..frames].copy_from_slice(&input.channel(ch)[..frames]);
            } else {
                kept[..frames].fill(0.0);
            }
        }
        self.captured = frames;
    }

    /// Blends the insert's output in `wet` with the delayed input captured for this block:
    /// `wet * mix + dry * (1 - mix)`. The mix moves linearly from the last block's value to
    /// `mix` across the block. The delay line advances whatever the mix is, so a mix that
    /// opens later finds the dry signal in place. `None` leaves `wet` as it is and only
    /// advances the delay line (a block the insert failed). Real-time safe.
    pub fn mix(&mut self, wet: &mut AudioViewMut<'_>, mix: Option<f32>) {
        let target = mix.map_or(1.0, sanitize_mix);
        let start = if mix.is_some() {
            self.last_mix.unwrap_or(target)
        } else {
            target
        };
        if mix.is_some() {
            self.last_mix = Some(target);
        }
        let frames = wet.frames().min(self.captured);
        self.captured = 0;
        if frames == 0 {
            return;
        }
        #[allow(clippy::cast_precision_loss, reason = "block lengths")]
        let step = (target - start) / frames as f32;
        let blend = start < FULLY_WET || target < FULLY_WET;
        let delay = self.ring.frames();
        let channels = wet.num_channels().min(self.dry.num_channels());
        for ch in 0..channels {
            let out = &mut wet.channel_mut(ch)[..frames];
            let dry = &mut self.dry.channel_mut(ch)[..frames];
            if delay > 0 && ch < self.ring.num_channels() {
                // Swap every dry sample with the one that entered `delay` frames ago.
                let ring = self.ring.channel_mut(ch);
                let mut position = self.position;
                for d in dry.iter_mut() {
                    if let Some(held) = ring.get_mut(position) {
                        core::mem::swap(held, d);
                    }
                    position += 1;
                    if position >= delay {
                        position = 0;
                    }
                }
            }
            if blend {
                let mut amount = start;
                for (o, d) in out.iter_mut().zip(dry.iter()) {
                    amount += step;
                    *o = *o * amount + *d * (1.0 - amount);
                }
            }
        }
        if delay > 0 {
            self.position = (self.position + frames) % delay;
            self.filled = (self.filled + frames).min(delay);
        }
    }

    /// `true` once the delay line holds only signal that went through it since it was made
    /// or reset: the next block's dry signal is captured input from its first frame.
    pub fn is_primed(&self) -> bool {
        self.filled >= self.ring.frames()
    }

    /// Takes the delayed signal and the mix position of `old` (same channel count and
    /// delay), leaving `old` with this path's. Real-time safe.
    pub fn adopt(&mut self, old: &mut Self) {
        if self.adopt_delay(old) {
            self.last_mix = old.last_mix;
        }
    }

    /// Takes the delayed signal of `old` (same channel count and delay) and not its mix
    /// position, leaving `old` with this path's: the first block blends at its own mix from
    /// its first frame. Says whether the signal was taken. Real-time safe.
    pub fn adopt_delay(&mut self, old: &mut Self) -> bool {
        let same = self.ring.num_channels() == old.ring.num_channels()
            && self.ring.frames() == old.ring.frames();
        if same {
            core::mem::swap(&mut self.ring, &mut old.ring);
            core::mem::swap(&mut self.position, &mut old.position);
            core::mem::swap(&mut self.filled, &mut old.filled);
        }
        same
    }

    /// Takes the delayed signal of `old` when its delay matches (as
    /// [`adopt_delay`](Self::adopt_delay)) and its mix position in any case, so the first
    /// block ramps from the mix `old` ended at to its own. Real-time safe.
    pub fn adopt_with_mix(&mut self, old: &mut Self) {
        self.adopt_delay(old);
        self.last_mix = old.last_mix;
    }

    /// A fresh path whose first block ramps from `mix` (the slot had no dry path before, so
    /// it played at that mix) instead of starting at its own. No effect once a block was
    /// mixed. Real-time safe.
    pub fn start_from(&mut self, mix: f32) {
        if self.last_mix.is_none() {
            self.last_mix = Some(sanitize_mix(mix));
        }
    }

    /// The next block ramps from `mix`, whatever the last block ended at (a path that starts
    /// over, such as a faulted slot's fallback). Real-time safe.
    pub fn restart_from(&mut self, mix: f32) {
        self.last_mix = Some(sanitize_mix(mix));
    }

    /// Forgets the delayed signal (a locate, a reset of the insert). Real-time safe.
    pub fn reset(&mut self) {
        self.ring.view_mut().clear();
        self.position = 0;
        self.captured = 0;
        self.filled = 0;
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    clippy::cast_precision_loss,
    reason = "exact small test values"
)]
mod tests {
    use super::*;

    /// Runs `input` through a slot that delays by `latency` frames and doubles the signal,
    /// in blocks of `block` frames, with the mix `mix_at(block index)`.
    fn run(input: &[f32], latency: usize, block: usize, mix_at: impl Fn(usize) -> f32) -> Vec<f32> {
        let mut dry = DryMix::new(2, block, latency);
        let mut plugin = vec![0.0f32; latency];
        let mut out = Vec::new();
        for (index, chunk) in input.chunks(block).enumerate() {
            let mut buffer = AudioBuffer::new(2, chunk.len());
            buffer.channel_mut(0).copy_from_slice(chunk);
            buffer.channel_mut(1).copy_from_slice(chunk);
            let mut view = buffer.view_mut();
            dry.capture(&view);
            // The "plug-in": a delay of `latency` frames with a gain of 2.
            for ch in 0..2 {
                let mut line = plugin.clone();
                for s in view.channel_mut(ch).iter_mut() {
                    line.push(*s * 2.0);
                    *s = line.remove(0);
                }
                if ch == 1 {
                    plugin = line;
                }
            }
            dry.mix(&mut view, Some(mix_at(index)));
            assert_eq!(buffer.channel(0), buffer.channel(1));
            out.extend_from_slice(buffer.channel(0));
        }
        out
    }

    /// One 4-frame block of a constant wet 1.0 against a constant dry 0.0 at `mix`: the
    /// output is the mix ramp itself.
    fn ramp_of(dry: &mut DryMix, mix: f32) -> Vec<f32> {
        let mut buffer = AudioBuffer::new(1, 4);
        buffer.channel_mut(0).fill(0.0);
        let mut view = buffer.view_mut();
        dry.capture(&view);
        view.channel_mut(0).fill(1.0);
        dry.mix(&mut view, Some(mix));
        buffer.channel(0).to_vec()
    }

    fn close(got: &[f32], want: &[f32]) {
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-5, "{got:?} vs {want:?}");
        }
    }

    #[test]
    fn a_handed_over_path_ramps_from_the_old_mix() {
        let mut old = DryMix::new(1, 4, 0);
        assert_eq!(
            ramp_of(&mut old, 0.2),
            [0.2; 4],
            "a fresh path starts at its mix"
        );
        // Another latency: the delayed signal stays behind, the mix ramps on.
        let mut new = DryMix::new(1, 4, 3);
        new.adopt_with_mix(&mut old);
        close(&ramp_of(&mut new, 0.6), &[0.3, 0.4, 0.5, 0.6]);
        // A slot that had no dry path played fully wet.
        let mut fresh = DryMix::new(1, 4, 0);
        fresh.start_from(1.0);
        close(&ramp_of(&mut fresh, 0.6), &[0.9, 0.8, 0.7, 0.6]);
    }

    #[test]
    fn a_latent_slot_at_half_mix_gives_one_peak() {
        let mut input = vec![0.0f32; 64];
        input[3] = 1.0;
        let out = run(&input, 10, 16, |_| 0.5);
        // Wet (2.0) and dry (1.0) meet at frame 13: 2 * 0.5 + 1 * 0.5.
        for (i, s) in out.iter().enumerate() {
            let expected = if i == 13 { 1.5 } else { 0.0 };
            assert!((s - expected).abs() < 1e-6, "frame {i}: {s}");
        }
        // The partition does not matter, a delay longer than the block included.
        assert_eq!(run(&input, 10, 7, |_| 0.5), out);
        assert_eq!(run(&input, 10, 64, |_| 0.5), out);
    }

    #[test]
    fn without_latency_the_dry_signal_is_not_delayed() {
        let input: Vec<f32> = (0..32u8).map(|i| f32::from(i) / 32.0).collect();
        let out = run(&input, 0, 8, |_| 0.25);
        for (s, i) in out.iter().zip(&input) {
            assert!((s - (i * 2.0 * 0.25 + i * 0.75)).abs() < 1e-6);
        }
        // Fully dry and fully wet.
        assert_eq!(run(&input, 0, 8, |_| 0.0), input);
        let wet: Vec<f32> = input.iter().map(|i| i * 2.0).collect();
        assert_eq!(run(&input, 0, 8, |_| 1.0), wet);
        // Not finite is fully wet.
        assert_eq!(run(&input, 0, 8, |_| f32::NAN), wet);
        assert!((sanitize_mix(7.0) - 1.0).abs() < f32::EPSILON);
        assert!(sanitize_mix(-1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn a_mix_change_ramps_and_finds_the_dry_signal_in_place() {
        let input = vec![1.0f32; 48];
        // Fully wet for a block, then down to fully dry: the dry path was already running.
        let out = run(&input, 4, 16, |index| if index == 0 { 1.0 } else { 0.0 });
        // Block 0: wet only (silence for the plug-in's 4 frames, then 2.0).
        assert!(out[..4].iter().all(|s| *s == 0.0));
        assert!(out[4..16].iter().all(|s| (*s - 2.0).abs() < 1e-6));
        // Block 1: a straight line from wet (2.0) to dry (1.0), no step.
        assert!(out[16] < 2.0 && out[16] > 1.9);
        assert!(out[16..32].windows(2).all(|w| w[1] < w[0]));
        assert!((out[31] - 1.0).abs() < 1e-6);
        // Block 2: dry.
        assert!(out[32..].iter().all(|s| (*s - 1.0).abs() < 1e-6));
    }

    #[test]
    fn a_delay_line_shifts_ranges_of_a_buffer() {
        let mut line = DelayLine::new(2, 3);
        assert_eq!(line.frames(), 3);
        let mut buffer = AudioBuffer::new(2, 8);
        for ch in 0..2 {
            for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
                *s = (i + 1) as f32;
            }
        }
        // Two ranges of one block, like a chain that is cut at a clip boundary.
        line.process(&mut buffer, 0, 5);
        line.process(&mut buffer, 5, 8);
        for ch in 0..2 {
            assert_eq!(buffer.channel(ch), [0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0]);
        }
        // The next block continues; an empty or reversed range does nothing.
        buffer.view_mut().fill(9.0);
        line.process(&mut buffer, 4, 4);
        line.process(&mut buffer, 0, 4);
        assert_eq!(buffer.channel(0)[..4], [6.0, 7.0, 8.0, 9.0]);
        line.reset();
        buffer.view_mut().fill(1.0);
        line.process(&mut buffer, 0, 8);
        assert_eq!(buffer.channel(1)[..4], [0.0, 0.0, 0.0, 1.0]);
        // No delay: the buffer passes.
        let mut none = DelayLine::new(2, 0);
        assert_eq!(none.frames(), 0);
        none.process(&mut buffer, 0, 8);
        assert_eq!(buffer.channel(0)[..4], [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn reset_drops_the_delayed_signal() {
        let mut dry = DryMix::new(1, 8, 4);
        assert_eq!(dry.latency(), 4);
        let mut buffer = AudioBuffer::new(1, 8);
        buffer.channel_mut(0).fill(1.0);
        dry.capture(&buffer.view_mut());
        buffer.view_mut().clear();
        dry.mix(&mut buffer.view_mut(), Some(0.0));
        assert_eq!(buffer.channel(0), [0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0]);
        // A failed block passes the wet signal and keeps the delay line moving.
        buffer.channel_mut(0).fill(0.25);
        dry.capture(&buffer.view_mut());
        dry.mix(&mut buffer.view_mut(), None);
        assert!(buffer.channel(0).iter().all(|s| (*s - 0.25).abs() < 1e-7));
        dry.reset();
        buffer.view_mut().clear();
        dry.capture(&buffer.view_mut());
        dry.mix(&mut buffer.view_mut(), Some(0.0));
        assert!(buffer.channel(0).iter().all(|s| *s == 0.0));
    }
}
