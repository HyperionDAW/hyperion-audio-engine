//! Test helpers of the Hyperion Engine workspace. Only the tests of the other crates use it.
//!
//! * [`rt`] — RT-safety checks: [`install_rt_guard!`] puts the allocation-checking allocator into a
//!   test binary, [`rt::assert_rt_safe`] fails a test when the closure allocates or frees.
//! * [`audio`] — audio comparison (max abs diff, dB, null-test residual) with WAV dumps of failing
//!   cases ([`audio::assert_audio_eq`], [`audio::assert_null`]).
//! * [`wav`] — dependency-free WAV writer (32-bit float) and reader (PCM 8–32, float 32/64,
//!   extensible).
//! * [`signal`] — deterministic generators: sine, square, log sweep, seeded white noise, impulse.
//! * [`beatbox`] — a synthetic beatboxer (kick/snare/tom syllables in three rooms) and an onset
//!   scorer for the beatbox detector tests.
//! * [`clock`] — [`clock::FakeClock`], a manually advanced [`hyperion_rt::Clock`].
//! * [`soak`] — runs a closure at real-time cadence for minutes and reports deadline misses,
//!   percentiles and a load histogram.
//! * [`spectrum`] — own measurement FFT (Blackman–Harris), THD+N and aliasing of test tones.
//! * [`stats`] — percentiles and histograms.
//! * [`timing`] — percentile and slow-sample-count assertions instead of wall-clock maxima, a
//!   summary of the measuring conditions (CPU load, free RAM, priority) and machine-local
//!   performance baselines. Rules: `docs/timing.md`.

pub mod audio;
pub mod beatbox;
pub mod clock;
pub mod rt;
pub mod signal;
pub mod soak;
pub mod spectrum;
pub mod stats;
pub mod timing;
pub mod wav;
