//! Mixer building blocks: pan/gain laws, fader taper, gain smoothing and meters.
//!
//! * [`law`] — the legacy linear balance pan law, route channel gains, the fader taper and meter
//!   scale and the in-place volume/pan and mono-switch helpers.
//! * [`smooth`] — click-free gain changes: the block-size independent [`LinearSmoother`] /
//!   [`StereoFader`] (default) and the legacy per-block [`LegacyStereoGainRamp`] (parity tests).
//! * [`meter`] — block peak / RMS, time-based meter ballistics ([`PeakMeter`], [`RmsMeter`]) and
//!   the legacy per-block ballistics ([`LegacyPeakMeter`]).
//!
//! Block-size independence: every per-sample value produced here (smoothed gains, meter levels)
//! is a function of the sample position and of state that only changes at sample-exact events,
//! so rendering a range with any block partition gives bit-identical results. The `Legacy*`
//! types are the documented exception, kept to reproduce the C++ engine.
//!
//! Everything except the constructors that take a `max_block` size is allocation-free and
//! real-time safe.

pub mod dry_mix;
pub mod law;
pub mod meter;
pub mod short_term;
pub mod smooth;

pub use dry_mix::{DelayLine, DryMix};
pub use law::{
    ControlSignal, StereoGain, apply_volume_pan, balance_left, balance_right, db_to_fader,
    fader_to_gain, gain_to_fader, mono_sum, peak_to_meter, route_channel_gain,
    route_source_channel,
};
pub use meter::{
    BlockPeakMeter, LegacyPeakMeter, OutputLevelTap, OutputLevels, PeakMeter, RmsMeter,
    StereoPeakMeter, block_peak, block_rms, release_per_sample, stereo_block_peak,
};
pub use short_term::{SHORT_TERM_SECONDS, ShortTermLoudness};
pub use smooth::{LegacyStereoGainRamp, LinearSmoother, StereoFader, smoothing_frames};
