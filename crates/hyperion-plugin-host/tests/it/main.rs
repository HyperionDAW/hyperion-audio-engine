//! The plug-in host's integration tests that can share one process, in one test binary (one
//! link instead of eight). Each file is a module, so a test is named `<file>::<test>`.
//!
//! Kept as binaries of their own, because they need their own process:
//! - `legacy_scan`: scan workers that crash or hang on purpose, 300 s deadlines that leave a
//!   stuck thread behind, and the process-wide lock of process starts;
//! - `sandbox`: changes the process-wide spare worker pool that sandboxed loads here use;
//! - `engine_deadline`: block deadlines measured against the clock, skewed by tests running
//!   beside it;
//! - `memory`: measures the private bytes of its own process;
//! - `shield_stack_overflow`: overflows a stack on purpose;
//! - `clap_window`, `sandbox_editor`: shown top-level windows with their own message pump and
//!   input posted to them, which windows of other tests beside them would disturb.
//!
//! The editor tests of `clap_host` and `vst3_host` open windows too while they run.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code; each file was a crate of its own with the same allowance"
)]

hyperion_testkit::install_rt_guard!();

#[path = "../common/rig.rs"]
#[allow(dead_code, reason = "shared helpers; each test file uses a subset")]
mod rig;

#[path = "../common/ara_content.rs"]
#[allow(
    dead_code,
    reason = "shared checks; the sandbox trait impl is not used here"
)]
mod ara_content;

#[path = "../common/ara_session.rs"]
#[allow(dead_code, reason = "shared scenario; the sandbox test uses it too")]
mod ara_session;

mod ara_session_in_process;
mod catalogue_goldens;
mod clap_host;
mod engine_e2e;
mod generator_measure;
mod generator_sounds;
mod installed_state;
mod legacy_codec_vectors;
#[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
mod lv2_instance;
#[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
mod lv2_scan;
#[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
mod lv2_x11_ui;
mod native_tuning;
mod perf_plugin_load;
mod stress;
mod vst3_host;
