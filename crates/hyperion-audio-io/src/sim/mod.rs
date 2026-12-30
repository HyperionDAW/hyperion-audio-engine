//! Simulated audio devices shared by [`NullBackend`](crate::NullBackend) and
//! [`FakeBackend`](crate::FakeBackend).
//!
//! A simulated device runs the same per-period sequence a real backend does — fill the input,
//! call the [`AudioCallback`](crate::AudioCallback), check and deliver the output — on a device
//! thread paced by a software clock ([`Pacing`]). Xruns follow real-device semantics: a period
//! the host is too late for is lost (the position jumps, the next callback has
//! `discontinuity == true`, [`StreamEvent::Xrun`](crate::StreamEvent::Xrun) is reported).
//!
//! * [`SimDevice`] / [`SimInput`] describe a device and its input signal.
//! * [`SimStream`] is the stream type behind `open_stream`; [`SimStreamHandle`] reads
//!   [`StreamStats`] and [`CapturedAudio`] and injects faults.
//! * [`OfflineRunner`] runs the same device synchronously for deterministic tests.

pub(crate) mod backend;
mod device;
mod engine;
mod offline;
mod stream;

pub(crate) use backend::SimBackend;
pub use device::{
    DEFAULT_BUFFER_SIZES, DEFAULT_SAMPLE_RATES, SampleFn, SimDevice, SimInput, default_buffer_size,
    supports_buffer_size,
};
pub use engine::CapturedAudio;
pub use offline::OfflineRunner;
pub use stream::{Pacing, SimStream, SimStreamHandle, StreamStats};
