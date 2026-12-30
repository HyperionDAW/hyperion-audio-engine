//! Auxiliary outputs of a multi-output instrument, tapped by other tracks.
//!
//! The instrument is the first insert of its track. Its auxiliary output buses are rendered
//! into scratch buffers of that track ([`AuxOut`]); every bus another track taps is copied into
//! a buffer shared with a small graph node ([`AuxTapNode`]), which feeds the tapping track's
//! input like a route does. The node depends on the source track in the graph, so it runs
//! after it and inherits its latency: the tapped bus is delayed by the latency of the source
//! track's remaining inserts, and the graph's delay compensation then aligns the tap with
//! everything else.

use std::sync::Arc;

use hyperion_core::{
    AudioBuffer, AudioViewMut, PrepareInfo, ProcessContext, ProcessStatus, Processor,
    ProcessorError,
};

use super::cell::ExclusiveCell;

/// Most auxiliary output buses of one instrument (the graph's bus limit).
pub(crate) const MAX_AUX_OUTPUTS: usize = 64;

/// One block of a tapped bus on its way from the source track to the tap node.
pub(crate) struct TapBuffer {
    pub(crate) audio: AudioBuffer,
    /// The source track wrote this block (cleared by the node when it reads).
    pub(crate) fresh: bool,
}

/// The buffer a source track and a tap node share. The node runs after the track (it depends
/// on it in the graph), so the two never hold it at the same time.
pub(crate) type TapCell = Arc<ExclusiveCell<TapBuffer>>;

/// A new, silent tap buffer for blocks of up to `max_block` frames.
pub(crate) fn tap_cell(max_block: usize) -> TapCell {
    Arc::new(ExclusiveCell::new(TapBuffer {
        audio: AudioBuffer::new(2, max_block.max(1)),
        fresh: false,
    }))
}

/// A fixed stereo delay (plug-in delay alignment of a tapped bus).
pub(crate) struct TapDelay {
    lines: [Vec<f32>; 2],
    position: usize,
}

impl TapDelay {
    pub(crate) fn new(frames: usize) -> Self {
        Self {
            lines: [vec![0.0; frames], vec![0.0; frames]],
            position: 0,
        }
    }

    /// The delay in frames.
    pub(crate) fn len(&self) -> usize {
        self.lines[0].len()
    }

    /// Delays `audio` in place. Real-time safe.
    pub(crate) fn process(&mut self, audio: &mut AudioBuffer) {
        self.process_view(&mut audio.view_mut());
    }

    /// [`process`](Self::process) on a view. Real-time safe.
    pub(crate) fn process_view(&mut self, audio: &mut AudioViewMut<'_>) {
        let length = self.lines[0].len();
        if length == 0 {
            return;
        }
        let frames = audio.frames();
        for (ch, line) in self.lines.iter_mut().enumerate() {
            if ch >= audio.num_channels() {
                break;
            }
            let mut position = self.position;
            for sample in audio.channel_mut(ch) {
                if let Some(held) = line.get_mut(position) {
                    core::mem::swap(sample, held);
                }
                position = (position + 1) % length;
            }
        }
        self.position = (self.position + frames) % length;
    }

    pub(crate) fn reset(&mut self) {
        for line in &mut self.lines {
            line.fill(0.0);
        }
        self.position = 0;
    }
}

/// One tapped bus of a source track.
pub(crate) struct TapOut {
    /// Index of the bus among the instrument's auxiliary outputs (`None`: the instrument has
    /// no such bus; the tap is silent).
    pub(crate) bus: Option<usize>,
    pub(crate) cell: TapCell,
    pub(crate) delay: TapDelay,
}

/// The auxiliary outputs of a track's instrument.
pub(crate) struct AuxOut {
    /// One buffer per auxiliary output bus of the instrument, in layout order.
    pub(crate) scratch: Vec<AudioBuffer>,
    pub(crate) taps: Vec<TapOut>,
}

impl AuxOut {
    /// Clears the bus buffers for a block of `frames` and returns how many there are.
    pub(crate) fn begin(&mut self, frames: usize) -> usize {
        for buffer in &mut self.scratch {
            buffer.set_frames(frames.min(buffer.capacity()));
            buffer.clear();
        }
        self.scratch.len().min(MAX_AUX_OUTPUTS)
    }

    /// Hands the block's tapped buses to their tap nodes (a mono bus feeds both channels).
    /// `locate` clears the delays first. Real-time safe.
    pub(crate) fn publish(&mut self, frames: usize, locate: bool) {
        let Self { scratch, taps } = self;
        for tap in taps {
            let Some(mut shared) = tap.cell.try_borrow() else {
                continue;
            };
            let n = frames.min(shared.audio.capacity());
            shared.audio.set_frames(n);
            match tap.bus.and_then(|bus| scratch.get(bus)) {
                Some(source) if source.num_channels() > 0 => {
                    for ch in 0..shared.audio.num_channels() {
                        let from = ch.min(source.num_channels() - 1);
                        if let (Some(dst), Some(src)) = (
                            shared.audio.channel_mut(ch).get_mut(..n),
                            source.channel(from).get(..n),
                        ) {
                            dst.copy_from_slice(src);
                        }
                    }
                }
                _ => shared.audio.clear(),
            }
            if locate {
                tap.delay.reset();
            }
            tap.delay.process(&mut shared.audio);
            shared.fresh = true;
        }
    }
}

/// The views of the bus buffers, for the instrument's `aux_outputs` (the first `count` are
/// set, the rest stay empty).
pub(crate) fn bus_views(scratch: &mut [AudioBuffer]) -> [AudioViewMut<'_>; MAX_AUX_OUTPUTS] {
    let mut views: [AudioViewMut<'_>; MAX_AUX_OUTPUTS] =
        core::array::from_fn(|_| AudioViewMut::empty());
    for (view, buffer) in views.iter_mut().zip(scratch.iter_mut()) {
        *view = buffer.view_mut();
    }
    views
}

/// Graph node of one tap: outputs the block its source track published.
pub(crate) struct AuxTapNode {
    pub(crate) cell: TapCell,
}

impl Processor for AuxTapNode {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        // The node's input only orders it behind the source track; it carries nothing.
        ctx.main.clear();
        let Some(mut shared) = self.cell.try_borrow() else {
            return ProcessStatus::Continue;
        };
        if !shared.fresh {
            return ProcessStatus::Continue;
        }
        shared.fresh = false;
        let frames = ctx.main.frames().min(shared.audio.frames());
        for ch in 0..ctx.main.num_channels().min(shared.audio.num_channels()) {
            if let (Some(dst), Some(src)) = (
                ctx.main.channel_mut(ch).get_mut(..frames),
                shared.audio.channel(ch).get(..frames),
            ) {
                dst.copy_from_slice(src);
            }
        }
        ProcessStatus::Continue
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::float_cmp,
        clippy::cast_precision_loss,
        reason = "tests"
    )]

    use super::*;

    #[test]
    fn the_delay_shifts_audio_by_its_length_across_blocks() {
        let mut delay = TapDelay::new(3);
        let mut out = Vec::new();
        let mut value = 0.0f32;
        for block in [2usize, 5, 1, 4] {
            let mut audio = AudioBuffer::new(2, 8);
            audio.set_frames(block);
            for i in 0..block {
                value += 1.0;
                audio.channel_mut(0)[i] = value;
            }
            delay.process(&mut audio);
            out.extend_from_slice(audio.channel(0));
        }
        let expected: Vec<f32> = [0.0, 0.0, 0.0]
            .into_iter()
            .chain((1..=9).map(|v| v as f32))
            .collect();
        assert_eq!(out, expected);
        delay.reset();
        let mut audio = AudioBuffer::new(2, 8);
        audio.set_frames(2);
        delay.process(&mut audio);
        assert_eq!(audio.channel(0), &[0.0, 0.0]);
    }

    #[test]
    fn a_tap_node_outputs_a_published_block_once() {
        let cell = tap_cell(4);
        let mut aux = AuxOut {
            scratch: vec![AudioBuffer::new(1, 4)],
            taps: vec![TapOut {
                bus: Some(0),
                cell: Arc::clone(&cell),
                delay: TapDelay::new(0),
            }],
        };
        assert_eq!(aux.begin(4), 1);
        aux.scratch[0].channel_mut(0).fill(0.5);
        aux.publish(4, false);
        let shared = cell.try_borrow().unwrap();
        assert!(shared.fresh);
        // The mono bus feeds both channels.
        assert_eq!(shared.audio.channel(1), &[0.5; 4]);
    }
}
