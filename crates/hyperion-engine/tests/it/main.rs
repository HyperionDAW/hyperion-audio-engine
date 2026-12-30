//! The integration tests of this crate in one binary: every test file is a module, so the
//! crate links one test executable in place of one per file. Run one file's tests with
//! `cargo test -p hyperion-engine --test it -- <file>::`.
//!
//! Tests that run under the real-time guard are in the `rt` binary: the guard is a global
//! allocator, one per process.

#[path = "../support/mod.rs"]
mod support;

mod chain_mix;
mod clip_chain_tail;
mod file_clip;
mod frozen_tracks;
mod graph_mixer;
mod late_blocks;
mod looper;
mod null_device;
mod record_context;
mod record_engine;
mod record_format;
mod record_live_midi;
mod record_takes;
mod sidechain_render;
mod slot_lanes;
mod slot_mix;
mod song_loop_bridge;
mod stems;
mod stream_stress;
mod streamed_stretch;
mod telemetry_clock;
mod tempo_export;
mod worker_pool;
