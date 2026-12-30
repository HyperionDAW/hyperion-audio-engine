//! The [`Processor`] trait implemented by every graph node: built-in DSP, stock plugins and
//! hosted third-party plugins (through `hyperion-plugin-host` adapters).
//!
//! Threading contract (see the real-time rules below):
//! * [`Processor::prepare`] and [`Processor::release`] run off the audio thread and may allocate.
//! * [`Processor::process`] and [`Processor::reset`] run on an audio thread and must be real-time
//!   safe: no allocation or deallocation, no locks, no syscalls or I/O, no logging, no panics.
//!
//! Buffer model: the main bus is processed **in place**. On entry [`ProcessContext::main`] holds
//! the main input (or silence for instruments); on return it must hold the main output. Its channel
//! count is [`BusLayout::main_channels`] (`max(main in, main out)`). Auxiliary inputs (sidechains)
//! are read-only and never alias `main`; auxiliary outputs are separate buffers.

use core::fmt;

use crate::buffer::{AudioView, AudioViewMut};
use crate::bus::BusLayout;
use crate::event::{Event, EventBuffer};
use crate::transport::TransportInfo;

/// How the processor is being run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProcessMode {
    /// Live playback/monitoring with a hard deadline.
    Realtime,
    /// Ahead-of-time rendering for anticipative processing (still deadline-bound, but not live).
    Prefetch,
    /// Offline render/bounce/freeze: no deadline, determinism required.
    Offline,
}

/// Configuration given to [`Processor::prepare`].
#[derive(Debug, Clone, PartialEq)]
pub struct PrepareInfo {
    /// Sample rate in Hz.
    pub sample_rate: f64,
    /// Upper bound for `ProcessContext::frames`.
    pub max_block_frames: u32,
    /// Processing mode.
    pub mode: ProcessMode,
    /// Negotiated bus layout.
    pub layout: BusLayout,
}

/// Everything a processor sees for one block. `'a` is the borrow of the context's slices, `'b`
/// the lifetime of the audio memory.
#[derive(Debug)]
pub struct ProcessContext<'a, 'b> {
    /// Frames to process (`<= PrepareInfo::max_block_frames`).
    pub frames: u32,
    /// Main bus, processed in place (input on entry, output on return).
    pub main: AudioViewMut<'b>,
    /// Auxiliary (sidechain) inputs, in layout order.
    pub aux_inputs: &'a [AudioView<'b>],
    /// Auxiliary outputs, in layout order.
    pub aux_outputs: &'a mut [AudioViewMut<'b>],
    /// Incoming events ordered by frame (notes, MIDI, parameter changes).
    pub events_in: &'a [Event],
    /// Outgoing events (MIDI out, parameter gestures). Pushing fails when full; never allocates.
    pub events_out: &'a mut EventBuffer,
    /// SysEx arena referenced by `EventBody::SysEx` in `events_in`.
    pub sysex_in: &'a [u8],
    /// Transport snapshot at the first frame.
    pub transport: &'a TransportInfo,
}

/// Result of one [`Processor::process`] call; lets the graph skip idle nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStatus {
    /// Keep calling `process`.
    Continue,
    /// Output is silent and stays silent while inputs are silent and no events arrive:
    /// the graph may skip this node and feed silence downstream.
    Sleep,
    /// Input went silent; the processor is ringing out for `remaining` more frames.
    Tail {
        /// Frames of tail still to come.
        remaining: u32,
    },
    /// The block failed; the processor has cleared its outputs. The engine reports it off-RT.
    Error,
}

/// Tail length after input becomes silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tail {
    /// No tail.
    #[default]
    None,
    /// Fixed number of frames.
    Frames(u32),
    /// Never stops on its own (oscillators, infinite reverbs).
    Infinite,
}

/// Error from [`Processor::prepare`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ProcessorError {
    /// The requested bus layout is not supported.
    UnsupportedLayout,
    /// The requested sample rate is not supported.
    UnsupportedSampleRate(f64),
    /// The block size is not supported.
    UnsupportedBlockSize(u32),
    /// Resource acquisition failed (memory, files, models).
    Resource(String),
    /// Anything else.
    Other(String),
}

impl fmt::Display for ProcessorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedLayout => f.write_str("unsupported bus layout"),
            Self::UnsupportedSampleRate(sr) => write!(f, "unsupported sample rate {sr} Hz"),
            Self::UnsupportedBlockSize(n) => write!(f, "unsupported block size {n}"),
            Self::Resource(msg) => write!(f, "resource error: {msg}"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ProcessorError {}

/// A real-time audio/event processor (graph node).
///
/// # Threads
///
/// [`prepare`](Self::prepare), [`release`](Self::release) and dropping the processor happen on
/// the host's control thread: the main (UI/message) thread that owns the graph or engine
/// controller. Hosted plugin formats require it (VST3 `setupProcessing`, `setActive` and
/// `terminate` are main-thread calls), so hosts never make these calls on an audio thread, a
/// worker thread or a garbage-collector thread, and collectors never drop processors.
/// [`process`](Self::process) and [`reset`](Self::reset) run on an audio thread.
pub trait Processor: Send {
    /// Prepares for processing; called on the control thread (see "Threads" above) before the
    /// first `process` and after any configuration change. May allocate.
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError>;

    /// Processes one block on an audio thread. Must be real-time safe.
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus;

    /// Clears DSP state (delay lines, envelopes, filters) without reallocating. Real-time safe.
    fn reset(&mut self) {}

    /// Frees resources acquired in `prepare`; called on the control thread.
    fn release(&mut self) {}

    /// Latency in frames introduced by this processor. Queried off the audio thread after
    /// `prepare`; changes are announced through the owning adapter and trigger a PDC update.
    fn latency_frames(&self) -> u32 {
        0
    }

    /// Tail length after the input becomes silent.
    fn tail(&self) -> Tail {
        Tail::None
    }

    /// Whether the content this processor loads on its own after `prepare` (a sample bank,
    /// impulse responses, captures, models) is there to play. Queried off the audio thread
    /// (an offline render asks before its first block and waits while it is
    /// [`ContentState::Loading`]); must not block. A processor without such content keeps the
    /// default, [`ContentState::Ready`].
    fn content_state(&self) -> ContentState {
        ContentState::Ready
    }

    /// Whether input from the control side waits for this processor's next `process` (a
    /// hosted plug-in's queued parameter edits: only a processed block hands them to the
    /// plug-in). A host that leaves a quiet processor out (smart idle) runs it for a block
    /// while this is `true`. Called on the audio thread: real-time safe, an atomic load or
    /// two. Default `false`.
    fn has_pending_input(&self) -> bool {
        false
    }
}

/// See [`Processor::content_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentState {
    /// Everything it plays is loaded (or it loads nothing).
    #[default]
    Ready,
    /// Still loading; it would play silence or partial content now.
    Loading,
    /// The load failed; it will not become ready.
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::AudioBuffer;
    use crate::event::EventBody;
    use crate::param::ParamId;

    /// Minimal processor used to exercise the contract.
    struct Gain {
        gain: f32,
    }

    impl Processor for Gain {
        fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
            if info.layout.main_channels() == 0 {
                return Err(ProcessorError::UnsupportedLayout);
            }
            Ok(())
        }

        #[allow(
            clippy::cast_possible_truncation,
            reason = "test parameter values are exactly representable in f32"
        )]
        fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            let mut start = 0usize;
            for event in ctx.events_in {
                if let EventBody::Param {
                    id: ParamId(0),
                    value,
                } = event.body
                {
                    let end = event.frame as usize;
                    ctx.main.slice_mut(start..end).scale(self.gain);
                    self.gain = value as f32;
                    start = end;
                }
            }
            let frames = ctx.frames as usize;
            ctx.main.slice_mut(start..frames).scale(self.gain);
            ProcessStatus::Continue
        }
    }

    #[test]
    fn sample_accurate_parameter_change() {
        let mut processor = Gain { gain: 1.0 };
        let info = PrepareInfo {
            sample_rate: 48_000.0,
            max_block_frames: 8,
            mode: ProcessMode::Realtime,
            layout: BusLayout::stereo_effect(),
        };
        processor.prepare(&info).unwrap();

        let mut main = AudioBuffer::new(2, 8);
        main.view_mut().fill(1.0);
        let events = [Event::new(
            4,
            EventBody::Param {
                id: ParamId(0),
                value: 0.5,
            },
        )];
        let mut events_out = EventBuffer::with_capacity(4);
        let transport = TransportInfo::default();
        let mut ctx = ProcessContext {
            frames: 8,
            main: main.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &events,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_eq!(processor.process(&mut ctx), ProcessStatus::Continue);
        assert_eq!(main.channel(1), &[1.0, 1.0, 1.0, 1.0, 0.5, 0.5, 0.5, 0.5]);
    }
}
