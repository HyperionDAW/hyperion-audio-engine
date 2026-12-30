//! A sandboxed plug-in that blocks its audio call while it loads (a big sampler reading its
//! library) is waited for up to its load limit and then plays; the same block at any other time
//! ends at the plain hang limit, and one that never returns ends at the load limit. The CLAP
//! Crash fixture sleeps in `process` on a cue of the test (`stall_on_cue`). What the engine and
//! the other tracks do meanwhile is in `engine_deadline.rs`, the editor in `sandbox_editor.rs`.
//! A call that queues behind the main-thread work of a loading plug-in waits as long as that
//! may last, also after the load window closed (the Window fixture sleeps in `on_main_thread`).
#![cfg(all(windows, feature = "sandbox"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code: exact expected values"
)]

hyperion_testkit::install_rt_guard!();

#[path = "common/rig.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod rig;

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use hyperion_core::{Event, EventBody};
use hyperion_plugin_host::load_limits::LoadLimits;
use hyperion_plugin_host::sandbox::{
    EXIT_LOG_FILE, SandboxConfig, SandboxedFormat, set_exit_log_folder,
};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginFormat, PluginFormatKind, PluginInstance, PluginState,
};
use rig::{BLOCK, RATE, Rig, fixture, prepare};

const CRASH: &str = "HyperION Test CLAP Crash";
const GAIN: &str = "HyperION Test CLAP Gain";
const WINDOW: &str = "HyperION Test CLAP Window";
const WINDOW_FIXED: &str = "HyperION Test CLAP Window Fixed";
/// The fixture's `STALL_GAIN` and `STALL_CUE`.
const WET: f32 = 0.5;
const CUE: f32 = 2.0;
/// A stall no test waits out.
const NEVER: Duration = Duration::from_secs(120);

/// The exit log all tests of this binary write to (its folder is process-wide).
fn exit_log() -> &'static PathBuf {
    static FILE: OnceLock<PathBuf> = OnceLock::new();
    FILE.get_or_init(|| {
        let folder = rig::scratch("sandbox_load_window");
        let file = folder.join(EXIT_LOG_FILE);
        let _ = std::fs::remove_file(&file);
        set_exit_log_folder(Some(folder));
        file
    })
}

/// A load limit of exactly `limit`, whatever the module's size and creation time.
fn exactly(limit: Duration) -> Option<LoadLimits> {
    Some(LoadLimits {
        base: limit,
        ceiling: limit,
        ..LoadLimits::default()
    })
}

fn open(name: &str, config: SandboxConfig) -> PluginInstance {
    open_from("hyperion_test_clap", name, config)
}

fn open_from(module: &str, name: &str, config: SandboxConfig) -> PluginInstance {
    exit_log();
    let descriptor = ClapFormat::new()
        .scan(&fixture(module))
        .unwrap()
        .into_iter()
        .find(|d| d.name == name)
        .unwrap();
    SandboxedFormat::new(PluginFormatKind::Clap, config)
        .instantiate(&descriptor, &InstantiateConfig::new(RATE, BLOCK))
        .unwrap()
}

/// The stalling plug-in, prepared, and what plays it.
struct Player {
    instance: PluginInstance,
    rig: Rig,
    slowest_block: Duration,
    slowest_idle: Duration,
}

impl Player {
    fn new(stall: Duration, limits: Option<LoadLimits>, hang_timeout: Duration) -> Self {
        let mut config = SandboxConfig::new(rig::examples::executable("sandbox_worker"));
        // 67 ms a block: enough on a loaded machine, far below every stall here.
        config.deadline_fraction = 50.0;
        config.hang_timeout = hang_timeout;
        config.load_limits = limits;
        for (key, value) in [
            ("HYPERION_TEST_CLAP_CRASH", "stall_on_cue".to_owned()),
            ("HYPERION_TEST_CLAP_STALL_MS", stall.as_millis().to_string()),
        ] {
            config.env.push((key.into(), value.into()));
        }
        let mut instance = open(CRASH, config);
        let layout = prepare(&mut instance);
        Self {
            instance,
            rig: Rig::new(&layout),
            slowest_block: Duration::ZERO,
            slowest_idle: Duration::ZERO,
        }
    }

    /// Plays one block of `level` and idles; returns the block's last output sample.
    fn block(&mut self, level: f32, events: &[Event]) -> f32 {
        for ch in 0..2 {
            self.rig.main.channel_mut(ch).fill(level);
        }
        let start = Instant::now();
        self.rig
            .run(self.instance.processor.as_mut(), BLOCK, events);
        self.slowest_block = self.slowest_block.max(start.elapsed());
        let start = Instant::now();
        self.instance.controller.idle();
        self.slowest_idle = self.slowest_idle.max(start.elapsed());
        *self.rig.main.channel(0).last().unwrap()
    }

    /// Plays 1.0 until the plug-in's own output is heard, it ended or `limit` passed; returns
    /// whether it was heard.
    fn play_until_wet(&mut self, limit: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < limit && !self.instance.controller.is_crashed() {
            if self.block(1.0, &[]) == WET {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Plays until `time` has passed; the plug-in answers all along.
    fn play_for(&mut self, time: Duration) {
        let start = Instant::now();
        while start.elapsed() < time {
            self.block(1.0, &[]);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(self.play_until_wet(Duration::from_secs(10)), "it plays");
    }

    /// Plays until the plug-in is ended; returns how long that took.
    fn play_until_ended(&mut self) -> Duration {
        let start = Instant::now();
        assert!(!self.play_until_wet(Duration::from_secs(60)), "it hangs");
        assert!(self.instance.controller.is_crashed(), "it is ended");
        start.elapsed()
    }

    /// Neither the audio thread nor the application's idle waited for the stalled plug-in.
    fn assert_nobody_waited(&self) {
        let most = Duration::from_millis(900);
        assert!(self.slowest_block < most, "{:?}", self.slowest_block);
        assert!(self.slowest_idle < most, "{:?}", self.slowest_idle);
    }
}

/// Waits for the exit log line of the Crash fixture that contains `part`.
fn logged(part: &str) -> String {
    logged_by(CRASH, part)
}

/// Waits for the exit log line of `plugin` that contains `part`.
fn logged_by(plugin: &str, part: &str) -> String {
    let start = Instant::now();
    loop {
        let text = std::fs::read_to_string(exit_log()).unwrap_or_default();
        if let Some(line) = text
            .lines()
            .find(|l| l.contains(&format!("\"{plugin}\"")) && l.contains(part))
        {
            return line.to_owned();
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "no line with {part:?} in: {text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The application's settings: a first block that takes longer than the 2 s hang limit is a
/// loading sampler, not a hang.
#[test]
fn a_plugin_that_blocks_its_audio_while_loading_survives_and_plays() {
    let stall = Duration::from_millis(3500);
    let hang_timeout = SandboxConfig::new(PathBuf::new()).hang_timeout;
    assert!(hang_timeout < stall, "{hang_timeout:?}");
    let mut player = Player::new(stall, Some(LoadLimits::default()), hang_timeout);
    let start = Instant::now();
    player.block(CUE, &[]);
    assert!(
        player.play_until_wet(Duration::from_secs(30)),
        "it plays once it has loaded"
    );
    assert!(start.elapsed() >= Duration::from_secs(3));
    assert!(!player.instance.controller.is_crashed());
    player.assert_nobody_waited();
}

/// Outside a load the plain limit holds, and the log says so.
#[test]
fn the_same_block_outside_a_load_is_ended_at_the_hang_limit() {
    let limits = exactly(Duration::from_millis(400));
    let mut player = Player::new(NEVER, limits, Duration::from_millis(1300));
    player.play_for(Duration::from_millis(900));
    player.block(CUE, &[]);
    let took = player.play_until_ended();
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_secs(8),
        "{took:?}"
    );
    player.assert_nobody_waited();
    drop(player);
    let line = logged("limit 1.3 s");
    assert!(
        line.contains("killed by the host (an audio block hung: waited ")
            && line.contains("load window closed"),
        "{line}"
    );
}

/// The load limit is a limit: a plug-in that never comes back does not stay for ever.
#[test]
fn a_plugin_that_never_returns_is_ended_at_the_load_limit() {
    let limit = Duration::from_millis(4600);
    let mut player = Player::new(NEVER, exactly(limit), Duration::from_millis(500));
    player.block(CUE, &[]);
    let took = player.play_until_ended();
    assert!(
        took >= Duration::from_secs(4) && took < Duration::from_secs(20),
        "{took:?}"
    );
    player.assert_nobody_waited();
    drop(player);
    let line = logged("limit 4.6 s");
    assert!(
        line.contains("an audio block hung: waited ") && line.contains("load window open"),
        "{line}"
    );
}

/// Plays past the load of the creation, runs `load`, then stalls for longer than the hang limit.
fn survives_a_stall_after(load: impl FnOnce(&mut Player)) {
    let limit = Duration::from_secs(4);
    let stall = Duration::from_millis(2500);
    let mut player = Player::new(stall, exactly(limit), Duration::from_millis(1000));
    player.play_for(limit + Duration::from_millis(500));
    load(&mut player);
    assert!(
        player.play_until_wet(Duration::from_secs(30)),
        "the load opened the window again"
    );
    assert!(!player.instance.controller.is_crashed());
}

#[test]
fn a_program_change_opens_the_window_again() {
    survives_a_stall_after(|player| {
        let change = Event::new(
            0,
            EventBody::ProgramChange {
                channel: 0,
                program: 3,
                bank: None,
            },
        );
        player.block(CUE, &[change]);
    });
}

#[test]
fn a_state_load_opens_the_window_again() {
    survives_a_stall_after(|player| {
        let controller = player.instance.controller.as_mut();
        let state = controller.save_state().unwrap();
        controller.load_state(&state).unwrap();
        player.block(CUE, &[]);
    });
}

/// A load call of the host itself gets the load limit where that is longer than the call's own.
#[test]
fn a_state_load_may_take_the_load_limit() {
    let mut config = SandboxConfig::new(rig::examples::executable("sandbox_worker"));
    config.call_timeout = Duration::from_millis(300);
    config.slow_call_timeout = Duration::from_millis(300);
    config.load_limits = Some(LoadLimits::default());
    config
        .env
        .push(("HYPERION_TEST_CLAP_SLOW_STATE_MS".into(), "1500".into()));
    let mut instance = open(GAIN, config);
    let state = instance.controller.save_state().unwrap();
    instance.controller.load_state(&state).unwrap();
    assert!(!instance.controller.is_crashed());
}

/// The load limit of [`behind_an_idle`].
const LIMIT: Duration = Duration::from_secs(6);
/// When it sends the idle: that one may take until [`LIMIT`] after this.
const IDLE_AT: Duration = Duration::from_secs(4);
/// When it returns: the load window has closed.
const CLOSED_AT: Duration = Duration::from_millis(6500);

/// The Window fixture `name` as after a load (from the returned time on) that keeps its main
/// thread `busy`: an idle sent in the load window is not answered, and the window has closed.
/// The next save sleeps `save`; a save may take `slow_call_timeout`.
fn behind_an_idle(
    name: &str,
    busy: Duration,
    save: Duration,
    slow_call_timeout: Option<Duration>,
) -> (PluginInstance, Instant) {
    let mut config = SandboxConfig::new(rig::examples::executable("sandbox_worker"));
    config.load_limits = exactly(LIMIT);
    // Under the load limit, so that the idle gets that one.
    config.call_timeout = Duration::from_secs(2);
    if let Some(timeout) = slow_call_timeout {
        config.slow_call_timeout = timeout;
    }
    let mut instance = open_from("hyperion_test_clap_window", name, config);
    let state = PluginState {
        format: PluginFormatKind::Clap,
        data: format!("busy {} {}", busy.as_millis(), save.as_millis()).into_bytes(),
    };
    instance.controller.load_state(&state).unwrap();
    let loaded = Instant::now();
    std::thread::sleep(IDLE_AT);
    while loaded.elapsed() < CLOSED_AT {
        let before = Instant::now();
        instance.controller.idle();
        let took = before.elapsed();
        assert!(took < Duration::from_secs(1), "idle waited {took:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!instance.controller.is_crashed());
    (instance, loaded)
}

/// Saving the state behind an idle that a loading plug-in has not answered: the window has
/// closed meanwhile, but the save waits for the load, then has its own time in full.
#[test]
fn a_save_behind_a_loading_idle_waits_for_the_load() {
    let busy = Duration::from_millis(8500);
    let save = Duration::from_millis(1800);
    let own = Duration::from_millis(2500);
    let (mut instance, loaded) = behind_an_idle(WINDOW, busy, save, Some(own));
    let start = Instant::now();
    let state = instance.controller.save_state();
    assert!(state.is_ok(), "{state:?} after {:?}", start.elapsed());
    // Over its own time, and over the idle's limit.
    assert!(start.elapsed() > own, "{:?}", start.elapsed());
    assert!(loaded.elapsed() > IDLE_AT + LIMIT);
    assert!(!instance.controller.is_crashed());
    // The idle's answer was not taken for the save's, and the next calls answer as always.
    assert_eq!(state.unwrap().data, b"");
    instance.controller.idle();
    instance.controller.save_state().unwrap();
}

/// The plug-in never returns: the save ends with the idle's limit, whether its own is shorter
/// or longer than the load ceiling.
fn a_save_ends_with_the_idle(name: &str, own: Option<Duration>) {
    let (mut instance, loaded) = behind_an_idle(name, NEVER, Duration::ZERO, own);
    // Of a plug-in that is gone the last good state is handed out: the loaded one.
    let state = instance.controller.save_state().unwrap();
    assert!(state.data.starts_with(b"busy "), "{state:?}");
    let took = loaded.elapsed();
    assert!(
        took >= IDLE_AT + LIMIT && took < IDLE_AT + LIMIT + Duration::from_secs(5),
        "{took:?}"
    );
    assert!(instance.controller.is_crashed());
    drop(instance);
    let line = logged_by(name, "limit 6.0 s");
    assert!(line.contains("load window open"), "{line}");
}

#[test]
fn a_save_behind_an_idle_that_never_returns_ends_with_the_idle() {
    a_save_ends_with_the_idle(WINDOW, Some(Duration::from_secs(1)));
}

#[test]
fn a_long_save_limit_does_not_outlast_the_load_ceiling() {
    a_save_ends_with_the_idle(WINDOW_FIXED, None);
}
