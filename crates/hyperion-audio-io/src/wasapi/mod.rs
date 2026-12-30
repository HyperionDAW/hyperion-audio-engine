//! WASAPI backend (Windows): exclusive event-driven, shared event-driven and `IAudioClient3`
//! low-latency shared streams.
//!
//! # Design
//!
//! * **COM apartments.** The backend keeps the process MTA alive (`CoIncrementMTAUsage`) for its
//!   lifetime. Every COM call runs on a thread that joined the MTA itself: enumeration and device
//!   probing on a short-lived helper thread (so callers may be STA/UI threads), streams on their
//!   own device thread, which owns every per-stream COM object from creation to release.
//! * **One device thread per stream.** It initialises the clients (format negotiation, the
//!   exclusive-mode buffer alignment flow for `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`), then waits for
//!   start/stop/close commands. While running it is promoted through `hyperion-rt` (MMCSS
//!   "Pro Audio"), keeps FTZ/DAZ on and waits on the device event (render event for output and
//!   duplex streams, capture event for input-only streams).
//! * **Duplex.** Capture packets are decoded into a planar ring; each callback period takes one
//!   period from it. Input and output may be different endpoints. Plain shared mode resamples a
//!   requested rate that differs from an endpoint's mix format (`AUTOCONVERTPCM`); low-latency
//!   mode runs at the mix rate only.
//! * **Fixed periods.** The callback always sees `StreamInfo::buffer_frames` frames: in exclusive
//!   mode that is the device buffer, in shared modes the engine period; a shared render buffer
//!   with room for several periods is filled period by period.
//! * **Timing and xruns.** `StreamTime::host_time_ns` is the QPC time (`hyperion_rt::clock`) of
//!   the device event that started the period. Lost frames are detected from capture
//!   discontinuity flags and device-position jumps and from the render clock overtaking the
//!   written frames; both mark the next period discontinuous and raise `StreamEvent::Xrun`.
//! * **Events.** `IMMNotificationClient` reports hot-plug and default-device changes
//!   (`DevicesChanged`, `DefaultDeviceChanged`, `DeviceLost` for streams on a removed endpoint);
//!   `IAudioSessionEvents::OnSessionDisconnected` and `AUDCLNT_E_DEVICE_INVALIDATED` invalidate a
//!   running stream.
//!
//! Real devices are only opened on explicit request; nothing here plays audio by itself.

pub mod plan;

#[cfg(windows)]
mod backend;
#[cfg(windows)]
pub(crate) mod com;
#[cfg(windows)]
mod stream;

#[cfg(windows)]
pub use backend::WasapiBackend;
pub use plan::{LatencyRule, WasapiMode};
#[cfg(windows)]
pub use stream::{WasapiStats, WasapiStream, WasapiStreamDetails};
