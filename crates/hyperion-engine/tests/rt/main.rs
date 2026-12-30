//! The integration tests of this crate that run under the real-time guard, in one binary:
//! the guard is a global allocator, installed once here for every module. Run one file's
//! tests with `cargo test -p hyperion-engine --test rt -- <file>::`.

hyperion_testkit::install_rt_guard!();

#[path = "../support/mod.rs"]
mod support;

mod automation_write;
mod backing_regen_rt;
mod capture;
mod chord_tracks_perf;
mod clip_stretch;
mod console_stage;
mod control_room;
mod cross_mix;
mod edit_while_playing_perf;
mod engine_capture;
mod engine_phones_cue;
mod engine_retro;
mod engine_sync_clock;
mod external_instrument;
mod frozen_stream_perf;
mod idle_gating;
mod insert_midi_out;
mod lane_preview;
mod lane_write_engine;
mod master_loudness;
mod master_stage;
mod modulation_engine;
mod one_shot_rt;
// The capture exists in debug builds and with the `output-capture` feature only.
#[cfg(any(debug_assertions, feature = "output-capture"))]
mod output_capture;
mod output_meters;
mod parameter_lane_write;
mod pattern_rt;
mod play_mode_power;
mod play_wait;
mod record_rt;
mod reference_ab;
mod retro_capture;
mod rt_safety;
mod send_automation;
mod sidechain_pdc;
mod slot_lane_write;
mod spare_lane_write;
mod streamed_stretch_rt;
mod sync_clock;
mod takes_live_memory;
mod takes_real_vocal;
mod track_pitch_rt;
mod translation_check;
mod underrun_declick;
mod voice_leak;
mod volume_gate;
