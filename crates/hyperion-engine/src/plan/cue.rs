//! Cue mixes: up to four extra stereo mixes for performers, fed by per-track sends and written
//! to hardware outputs of their own.
//!
//! Matches HyperION 1.x behaviour. A track sends its signal
//! before its fader (after the inserts) or behind it, with a level and a constant-power pan
//! that is +3 dB in the centre (`gain = level * cos/sin((pan + 1) * pi / 4) * sqrt(2)`); gains
//! move linearly over a block. A mix has a gain (0..=2), a mute and an output pair; its block
//! is **added** to those device channels behind the master (a pair that equals the main
//! outputs sums with the main mix; the master gain does not apply). Sends of tracks with less
//! plug-in delay are delayed so that all sends of the session line up with the slowest one
//! (the legacy mixer measures that per block; here it comes from the plan's latency report).
//! Cue mixes exist in real-time plans only.

use core::f32::consts::{FRAC_PI_4, SQRT_2};

use hyperion_core::{AudioBuffer, AudioView, AudioViewMut};

use super::aux_tap::TapDelay;
use crate::session::{CueMixDesc, CueSendDesc};

/// Number of cue mixes.
pub const CUE_MIXES: usize = 4;
/// Largest send level and mix gain.
const MAX_CUE_GAIN: f32 = 2.0;
/// Largest alignment delay in frames.
pub(crate) const MAX_ALIGN_FRAMES: usize = 8192;

fn limited(value: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, max)
    } else {
        fallback
    }
}

/// One send of a track into a cue mix.
pub(crate) struct CueSendRt {
    pub(crate) mix: usize,
    /// Tapped before the fader.
    pub(crate) pre: bool,
    /// Target gains (left, right).
    gains: [f32; 2],
    /// Gains at the end of the block before (`None` before the first block).
    last: Option<[f32; 2]>,
    pub(crate) delay: TapDelay,
    /// The send's contribution to its mix for the current segment.
    pub(crate) buffer: AudioBuffer,
}

impl CueSendRt {
    pub(crate) fn new(desc: &CueSendDesc, max_block: usize) -> Option<Self> {
        let mix = usize::from(desc.mix);
        if mix >= CUE_MIXES {
            return None;
        }
        let level = limited(desc.level, MAX_CUE_GAIN, 1.0);
        let pan = if desc.pan.is_finite() {
            desc.pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let angle = (pan + 1.0) * FRAC_PI_4;
        Some(Self {
            mix,
            pre: desc.pre_fader,
            gains: [level * angle.cos() * SQRT_2, level * angle.sin() * SQRT_2],
            last: None,
            delay: TapDelay::new(0),
            buffer: AudioBuffer::new(2, max_block.max(1)),
        })
    }

    /// Renders the send from `source` (the track's signal at the send's tap point): gain and
    /// pan, then the alignment delay. A mono source feeds both sides. Real-time safe.
    pub(crate) fn render(&mut self, source: &AudioView<'_>, frames: usize) {
        let n = frames.min(self.buffer.capacity()).min(source.frames());
        self.buffer.set_frames(n);
        let start = self.last.unwrap_or(self.gains);
        #[allow(clippy::cast_precision_loss, reason = "block lengths")]
        let scale = if n > 0 { 1.0 / n as f32 } else { 0.0 };
        for (ch, (begin, end)) in start.into_iter().zip(self.gains).enumerate() {
            let from = ch.min(source.num_channels().saturating_sub(1));
            let out = self.buffer.channel_mut(ch);
            match source.get_channel(from).and_then(|c| c.get(..n)) {
                Some(samples) => {
                    for (i, (o, s)) in out.iter_mut().zip(samples).enumerate() {
                        #[allow(clippy::cast_precision_loss, reason = "block lengths")]
                        let t = (i + 1) as f32 * scale;
                        *o = *s * (begin + (end - begin) * t);
                    }
                }
                None => out.fill(0.0),
            }
        }
        self.last = Some(self.gains);
        self.delay.process(&mut self.buffer);
    }
}

/// A live change of one cue mix.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum CueMixChange {
    /// The mix is written to its outputs.
    Enabled(bool),
    /// Mute (the gain glides to 0).
    Muted(bool),
    /// Linear gain `0..=2`.
    Gain(f32),
    /// Device output channels (left, right); `None` leaves that side unconnected.
    Output(Option<u16>, Option<u16>),
}

struct CueMixRt {
    desc: CueMixDesc,
    last_gain: Option<f32>,
    held: [f32; 2],
}

/// Meter fall of the cue mixes over `frames` (to a tenth in 0.3 s).
pub(crate) fn release(frames: usize, sample_rate: f64) -> f32 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "block lengths; the release factor is a display value"
    )]
    let release = 0.1f64.powf(frames as f64 / (0.3 * sample_rate)) as f32;
    release
}

/// The cue mixes of a plan: what the sends add up to in the current device chunk.
pub(crate) struct CueBus {
    mixes: [CueMixRt; CUE_MIXES],
    buffers: [AudioBuffer; CUE_MIXES],
    /// Any send exists (the bus is worth visiting).
    pub(crate) active: bool,
    /// The chunk's mix gains and meters are applied ([`settle`](Self::settle)).
    settled: bool,
    /// Held meter levels after the last settle.
    levels: [[f32; 2]; CUE_MIXES],
}

impl CueBus {
    pub(crate) fn new(mixes: &[CueMixDesc], max_block: usize, active: bool) -> Self {
        Self {
            mixes: core::array::from_fn(|i| CueMixRt {
                desc: mixes.get(i).copied().unwrap_or_default(),
                last_gain: None,
                held: [0.0; 2],
            }),
            buffers: core::array::from_fn(|_| {
                AudioBuffer::new(2, if active { max_block.max(1) } else { 1 })
            }),
            active,
            settled: false,
            levels: [[0.0; 2]; CUE_MIXES],
        }
    }

    /// Starts a device chunk of `frames`.
    pub(crate) fn begin(&mut self, frames: usize) {
        for buffer in &mut self.buffers {
            buffer.set_frames(frames.min(buffer.capacity()));
            buffer.clear();
        }
        self.settled = false;
    }

    /// Frames of the current chunk.
    pub(crate) fn frames(&self) -> usize {
        self.buffers.first().map_or(0, AudioBuffer::frames)
    }

    /// The finished block of mix `mix` (after [`settle`](Self::settle)): `None` when the mix
    /// is off.
    pub(crate) fn feed(&self, mix: usize) -> Option<AudioView<'_>> {
        let on = self.mixes.get(mix)?.desc.enabled;
        on.then(|| self.buffers.get(mix).map(AudioBuffer::view))
            .flatten()
    }

    /// Adds a rendered send to its mix at frame `offset` of the chunk.
    pub(crate) fn add(&mut self, send: &CueSendRt, offset: usize) {
        let Some(buffer) = self.buffers.get_mut(send.mix) else {
            return;
        };
        let n = send.buffer.frames();
        for ch in 0..2 {
            if let (Some(dst), Some(src)) = (
                buffer.channel_mut(ch).get_mut(offset..offset + n),
                send.buffer.channel(ch).get(..n),
            ) {
                for (d, s) in dst.iter_mut().zip(src) {
                    *d += *s;
                }
            }
        }
    }

    pub(crate) fn apply(&mut self, mix: usize, change: CueMixChange) {
        let Some(target) = self.mixes.get_mut(mix) else {
            return;
        };
        match change {
            CueMixChange::Enabled(on) => target.desc.enabled = on,
            CueMixChange::Muted(muted) => target.desc.muted = muted,
            CueMixChange::Gain(gain) => target.desc.gain = gain,
            CueMixChange::Output(left, right) => {
                target.desc.out_left = left;
                target.desc.out_right = right;
            }
        }
    }

    /// Drops the held meter levels of every mix to zero. Real-time safe.
    pub(crate) fn reset_meters(&mut self) {
        for mix in &mut self.mixes {
            mix.held = [0.0; 2];
        }
    }

    /// Applies the chunk's mix gains (ramped, 0 when muted) to the enabled mixes and meters
    /// them; `release` is the meter fall of this chunk. Once per chunk: later calls do nothing
    /// until the next [`begin`](Self::begin). Real-time safe.
    pub(crate) fn settle(&mut self, release: f32) {
        if self.settled {
            return;
        }
        self.settled = true;
        for (index, (mix, buffer)) in self.mixes.iter_mut().zip(&mut self.buffers).enumerate() {
            let n = buffer.frames();
            let gain = if mix.desc.muted {
                0.0
            } else {
                limited(mix.desc.gain, MAX_CUE_GAIN, 1.0)
            };
            let begin = mix.last_gain.unwrap_or(gain);
            mix.last_gain = Some(gain);
            let mut peaks = [0.0f32; 2];
            if mix.desc.enabled {
                #[allow(clippy::cast_precision_loss, reason = "block lengths")]
                let scale = if n > 0 { 1.0 / n as f32 } else { 0.0 };
                for (ch, peak) in peaks.iter_mut().enumerate() {
                    for (i, s) in buffer.channel_mut(ch).iter_mut().take(n).enumerate() {
                        #[allow(clippy::cast_precision_loss, reason = "block lengths")]
                        let t = (i + 1) as f32 * scale;
                        *s *= begin + (gain - begin) * t;
                        *peak = peak.max(s.abs());
                    }
                }
            }
            for (held, peak) in mix.held.iter_mut().zip(peaks) {
                *held = peak.max(*held * release);
            }
            if let Some(slot) = self.levels.get_mut(index) {
                *slot = mix.held;
            }
        }
    }

    /// Finishes the chunk: [`settle`](Self::settle) (unless done already), then the enabled
    /// mixes added to their device output channels. Returns the held levels of the mixes.
    pub(crate) fn finish(
        &mut self,
        output: &mut AudioViewMut<'_>,
        release: f32,
    ) -> [[f32; 2]; CUE_MIXES] {
        self.settle(release);
        for (mix, buffer) in self.mixes.iter().zip(&self.buffers) {
            let n = buffer.frames().min(output.frames());
            if mix.desc.enabled {
                let outs = [mix.desc.out_left, mix.desc.out_right];
                for (ch, out) in outs.into_iter().enumerate() {
                    let Some(out) = out.map(usize::from) else {
                        continue;
                    };
                    // One device channel for both sides takes the left side only (legacy).
                    if ch == 1 && mix.desc.out_left.map(usize::from) == Some(out) {
                        continue;
                    }
                    if out >= output.num_channels() {
                        continue;
                    }
                    if let (Some(dst), Some(src)) = (
                        output.channel_mut(out).get_mut(..n),
                        buffer.channel(ch).get(..n),
                    ) {
                        for (d, s) in dst.iter_mut().zip(src) {
                            *d += *s;
                        }
                    }
                }
            }
        }
        self.levels
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "tests")]

    use super::*;

    fn dc(value: f32, frames: usize) -> AudioBuffer {
        let mut buffer = AudioBuffer::new(2, frames);
        buffer.set_frames(frames);
        buffer.channel_mut(0).fill(value);
        buffer.channel_mut(1).fill(value);
        buffer
    }

    #[test]
    fn a_send_pans_with_constant_power_and_three_decibels_in_the_centre() {
        let send = |pan: f32| {
            let mut send = CueSendRt::new(
                &CueSendDesc {
                    mix: 1,
                    level: 0.5,
                    pan,
                    pre_fader: true,
                },
                64,
            )
            .unwrap();
            send.render(&dc(1.0, 64).view(), 64);
            (send.buffer.channel(0)[63], send.buffer.channel(1)[63])
        };
        let (l, r) = send(0.0);
        assert!((l - 0.5).abs() < 1e-6 && (r - 0.5).abs() < 1e-6);
        let (l, r) = send(-1.0);
        assert!((l - 0.5 * SQRT_2).abs() < 1e-6 && r.abs() < 1e-6);
        assert!(
            CueSendRt::new(
                &CueSendDesc {
                    mix: 4,
                    level: 1.0,
                    pan: 0.0,
                    pre_fader: false
                },
                64
            )
            .is_none()
        );
    }

    #[test]
    fn a_mix_is_added_to_its_outputs_with_its_gain() {
        let mixes = [
            CueMixDesc {
                enabled: true,
                gain: 0.5,
                out_left: Some(2),
                out_right: Some(3),
                ..CueMixDesc::default()
            },
            CueMixDesc::default(),
        ];
        let mut bus = CueBus::new(&mixes, 64, true);
        let mut send = CueSendRt::new(
            &CueSendDesc {
                mix: 0,
                level: 1.0,
                pan: 0.0,
                pre_fader: false,
            },
            64,
        )
        .unwrap();
        send.render(&dc(0.4, 32).view(), 32);
        bus.begin(64);
        bus.add(&send, 32);
        let mut output = AudioBuffer::new(4, 64);
        output.set_frames(64);
        output.channel_mut(2).fill(0.1);
        let levels = bus.finish(&mut output.view_mut(), 1.0);
        // The second half of the chunk carries the send at half gain, on top of what was there.
        assert_eq!(output.channel(2)[0], 0.1);
        assert!((output.channel(2)[40] - 0.3).abs() < 1e-6);
        assert!((output.channel(3)[40] - 0.2).abs() < 1e-6);
        assert_eq!(output.channel(0)[40], 0.0);
        assert!((levels[0][0] - 0.2).abs() < 1e-6);
        assert_eq!(levels[1], [0.0, 0.0]);

        // Muting glides to silence within the chunk.
        bus.apply(0, CueMixChange::Muted(true));
        bus.begin(64);
        bus.add(&send, 0);
        let mut output = AudioBuffer::new(4, 64);
        output.set_frames(64);
        bus.finish(&mut output.view_mut(), 1.0);
        assert!(output.channel(2)[0] > 0.0);
        assert!((output.channel(2)[31] - 0.1).abs() < 1e-6);
        assert_eq!(output.channel(2)[63], 0.0);
    }

    #[test]
    fn a_settled_mix_feeds_the_phones_and_is_written_once() {
        let mixes = [
            CueMixDesc {
                enabled: true,
                gain: 0.5,
                out_left: Some(0),
                out_right: Some(1),
                ..CueMixDesc::default()
            },
            CueMixDesc::default(),
        ];
        let mut bus = CueBus::new(&mixes, 64, true);
        let mut send = CueSendRt::new(
            &CueSendDesc {
                mix: 0,
                level: 1.0,
                pan: 0.0,
                pre_fader: false,
            },
            64,
        )
        .unwrap();
        send.render(&dc(0.4, 64).view(), 64);
        bus.begin(64);
        bus.add(&send, 0);
        assert_eq!(bus.frames(), 64);
        bus.settle(1.0);
        // Settling twice applies the gain once.
        bus.settle(1.0);
        let feed = bus.feed(0).unwrap();
        assert!((feed.channel(0)[10] - 0.2).abs() < 1e-6);
        assert!(bus.feed(1).is_none(), "an off mix feeds nothing");
        assert!(bus.feed(4).is_none());
        let mut output = AudioBuffer::new(2, 64);
        output.set_frames(64);
        let levels = bus.finish(&mut output.view_mut(), 1.0);
        assert!((output.channel(0)[10] - 0.2).abs() < 1e-6);
        assert!((levels[0][0] - 0.2).abs() < 1e-6);
        assert!((release(14_400, 48_000.0) - 0.1).abs() < 1e-6);
    }
}
