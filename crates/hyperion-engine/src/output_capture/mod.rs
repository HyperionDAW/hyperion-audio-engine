//! Output capture for checks: a WAV of exactly what a real-time engine hands to its device.
//!
//! A simulated audio device plays into nothing, so a scripted run of the application cannot
//! measure what it played (a preview voice, a drum pad, a metronome click). With the
//! environment variable [`OUTPUT_CAPTURE_ENV`] set to a file path, every
//! [`ProcessMode::Realtime`](hyperion_core::ProcessMode::Realtime) engine created by the
//! process writes the first two channels of each device block, after everything else that
//! writes the output, to a 32-bit float stereo WAV at the engine's sample rate.
//!
//! * The first engine writes to the path as given; a later one (the application builds a new
//!   engine when the device is reopened) writes to `<stem>-2.<ext>`, `<stem>-3.<ext>`, ...
//! * Next to each WAV the writer keeps `<file>.info` (`key=value` lines: `sample_rate`,
//!   `channels`, `frames`, `dropped_frames`).
//! * The header is patched four times per second of audio, so the file of a process that was
//!   killed is a valid WAV that lacks at most the last quarter second.
//! * The capture starts with the engine and never pauses: frame `n` of the file is the `n`-th
//!   frame the engine rendered, silence included.
//!
//! Off by default, and compiled only into builds with debug assertions or with the
//! `output-capture` feature; in other builds the variable is ignored and the hooks in the
//! engine are empty.
//!
//! Real-time rules: the device callback copies the block into a queue allocated up front
//! ([`QUEUE_SECONDS`] of audio) and returns. A block that does not fit whole is left out and
//! its frames are counted (`dropped_frames`); the callback never waits for the writer. The
//! writer thread owns the file; it is stopped and joined when the [`EngineHandle`] that owns
//! it is dropped.
//!
//! [`EngineHandle`]: crate::EngineHandle

#[cfg(any(debug_assertions, test, feature = "output-capture"))]
mod imp;

#[cfg(any(debug_assertions, test, feature = "output-capture"))]
pub use imp::{OutputCapture, OutputCaptureRt, OutputCaptureStatus, QUEUE_SECONDS, start};

use hyperion_core::AudioView;

/// Environment variable holding the capture file path (see the module documentation).
pub const OUTPUT_CAPTURE_ENV: &str = "HYP_CAPTURE_OUTPUT";

/// The engine's hook: empty unless a capture is attached (always empty in builds without the
/// capture).
#[derive(Debug, Default)]
pub(crate) struct Tap {
    #[cfg(any(debug_assertions, test, feature = "output-capture"))]
    rt: Option<OutputCaptureRt>,
}

impl Tap {
    /// Hands the first `frames` frames of the finished device block to the writer. Real-time
    /// safe.
    #[inline]
    #[cfg_attr(
        not(any(debug_assertions, test, feature = "output-capture")),
        allow(
            clippy::unused_self,
            clippy::needless_pass_by_ref_mut,
            reason = "the hook is empty in builds without the capture"
        )
    )]
    pub(crate) fn push(&mut self, output: &AudioView<'_>, frames: usize) {
        #[cfg(any(debug_assertions, test, feature = "output-capture"))]
        if let Some(rt) = self.rt.as_mut() {
            rt.push(output, frames);
        }
        #[cfg(not(any(debug_assertions, test, feature = "output-capture")))]
        let _ = (output, frames);
    }

    /// Replaces the attached capture.
    #[cfg(any(debug_assertions, test, feature = "output-capture"))]
    pub(crate) fn attach(&mut self, rt: Option<OutputCaptureRt>) -> Option<OutputCaptureRt> {
        core::mem::replace(&mut self.rt, rt)
    }
}

/// The control half kept by the engine handle (the writer thread lives as long as it does).
#[derive(Debug, Default)]
pub(crate) struct Owner {
    #[cfg(any(debug_assertions, test, feature = "output-capture"))]
    pub(crate) capture: Option<OutputCapture>,
}

/// The capture of a new engine: attached when the engine is a real-time one and
/// [`OUTPUT_CAPTURE_ENV`] names a file that could be created.
pub(crate) fn for_engine(realtime: bool, sample_rate: f64) -> (Tap, Owner) {
    #[cfg(any(debug_assertions, test, feature = "output-capture"))]
    if realtime && let Some((rt, capture)) = imp::from_env(sample_rate) {
        return (
            Tap { rt: Some(rt) },
            Owner {
                capture: Some(capture),
            },
        );
    }
    #[cfg(not(any(debug_assertions, test, feature = "output-capture")))]
    let _ = (realtime, sample_rate);
    (Tap::default(), Owner::default())
}
