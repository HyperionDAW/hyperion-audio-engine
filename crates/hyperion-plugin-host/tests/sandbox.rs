//! Out-of-process hosting: every instance runs in its own sandbox process
//! (`examples/sandbox_worker.rs`) and only our own fixture plugins are loaded.
//!
//! Checks: bit-identical output against in-process hosting, the control channel (parameters,
//! state, text), and crash containment: a structured exception, an abort, a hang and an external
//! `TerminateProcess` each mute only their own node while the test process and other instances
//! keep running.
#![cfg(all(windows, feature = "sandbox"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test code: exact expected values and small sizes"
)]

hyperion_testkit::install_rt_guard!();

#[path = "common/rig.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod rig;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use hyperion_core::{Event, EventBody, ParamId, ProcessStatus};
use hyperion_plugin_host::sandbox::{MissPolicy, SandboxConfig, SandboxedFormat};
use hyperion_plugin_host::{
    ClapFormat, HostEvent, InstantiateConfig, PluginDescriptor, PluginFormat, PluginFormatKind,
    PluginInstance,
};
use rig::{BLOCK, RATE, Rig, fixture, param, prepare};

const MODULE: &str = "hyperion_test_clap";
const GAIN: &str = "HyperION Test CLAP Gain";
const INSPECTOR: &str = "HyperION Test CLAP Inspector";
const CRASH: &str = "HyperION Test CLAP Crash";
const P_GAIN: u32 = 0;

fn worker() -> PathBuf {
    let path = rig::examples::executable("sandbox_worker");
    // `cargo test --test sandbox` does not rebuild the example: a worker older than the
    // crate's sources may speak another protocol and fail every test one by one.
    static FRESH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let newer = FRESH.get_or_init(|| {
        let built = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        newer_source(&root.join("src"), built)
            .or_else(|| newer_source(&root.join("examples").join("sandbox_worker.rs"), built))
    });
    if let Some(source) = newer {
        panic!(
            "sandbox worker {} is older than {}; {REBUILD}",
            path.display(),
            source.display()
        );
    }
    path
}

/// How to rebuild the worker the tests run.
const REBUILD: &str = "rebuild it with `cargo build -p \
                       hyperion-plugin-host --features sandbox --example sandbox_worker`";

/// A source file under `path` (a file or a folder) modified after `built`.
fn newer_source(path: &std::path::Path, built: std::time::SystemTime) -> Option<PathBuf> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.is_file() {
        return (meta.modified().ok()? > built).then(|| path.to_path_buf());
    }
    std::fs::read_dir(path)
        .ok()?
        .filter_map(Result::ok)
        .find_map(|entry| newer_source(&entry.path(), built))
}

fn find(name: &str) -> PluginDescriptor {
    ClapFormat::new()
        .scan(&fixture(MODULE))
        .unwrap()
        .into_iter()
        .find(|d| d.name == name)
        .unwrap()
}

fn config() -> InstantiateConfig {
    InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    }
}

fn sandbox_config() -> SandboxConfig {
    let mut config = SandboxConfig::new(worker());
    // Generous on a loaded test machine; the deadline itself is measured by the bench.
    config.deadline_fraction = 50.0;
    config.hang_timeout = Duration::from_millis(300);
    config
}

fn sandboxed(name: &str, config: SandboxConfig) -> PluginInstance {
    SandboxedFormat::new(PluginFormatKind::Clap, config)
        .instantiate(&find(name), &self::config())
        .unwrap()
}

/// An instance opened on a background thread: the caller goes on, `on_done` runs when the
/// open ended, and the plug-in main thread takes a working instance.
#[test]
fn an_instance_opens_in_the_background() {
    let signalled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&signalled);
    let mut pending = SandboxedFormat::new(PluginFormatKind::Clap, sandbox_config())
        .open_in_background(
            &find(GAIN),
            &config(),
            Box::new(move || flag.store(true, std::sync::atomic::Ordering::Release)),
        )
        .unwrap();
    let began = std::time::Instant::now();
    let instance = loop {
        if let Some(instance) = pending.try_finish() {
            break instance.unwrap();
        }
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "the open never ended"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(pending.is_done());
    assert!(signalled.load(std::sync::atomic::Ordering::Acquire));
    assert!(pending.try_finish().is_none(), "handed out once");
    assert_eq!(instance.controller.descriptor().name, GAIN);
}

/// A catalogue entry the application could not resolve without loading the module goes to the
/// sandbox as a legacy open id; the worker resolves it to the class.
#[test]
fn a_legacy_entry_is_resolved_in_the_sandbox() {
    let entry = ClapFormat::new()
        .catalogue_entries(&fixture(MODULE))
        .unwrap()
        .into_iter()
        .find(|e| e.name == GAIN)
        .unwrap();
    let mut descriptor = find(GAIN);
    let class_id = descriptor.id.clone();
    descriptor.id = hyperion_plugin_host::hosting::legacy_open_id(&entry);
    let instance = SandboxedFormat::new(PluginFormatKind::Clap, sandbox_config())
        .instantiate(&descriptor, &config())
        .unwrap();
    assert_eq!(instance.controller.descriptor().id, class_id);
    assert_eq!(instance.controller.descriptor().name, GAIN);
}

/// The VST3 test module as a legacy open id (no module info: the worker must load it to find
/// the class) and a config whose sandbox logs every module init to `log`.
fn vst3_legacy(log: &std::path::Path) -> (PluginDescriptor, SandboxConfig) {
    let module = fixture("hyperion_test_vst3");
    let entry = hyperion_plugin_host::Vst3Format::new()
        .catalogue_entries(&module)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let mut descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&module)
        .unwrap()
        .into_iter()
        .find(|d| d.name == entry.name)
        .unwrap();
    descriptor.id = hyperion_plugin_host::hosting::legacy_open_id(&entry);
    let _ = std::fs::remove_file(log);
    let mut config = sandbox_config();
    config
        .env
        .push(("HYPERION_TEST_VST3_INIT_LOG".into(), log.as_os_str().into()));
    (descriptor, config)
}

/// A legacy entry is resolved and created with one load of the module: no exit function and
/// second init in between (a slow loader paid its init twice and missed the open deadline).
#[test]
fn a_legacy_vst3_entry_loads_its_module_once() {
    let log = rig::scratch("sandbox_legacy_once").join("init.log");
    let (descriptor, config) = vst3_legacy(&log);
    let instance = SandboxedFormat::new(PluginFormatKind::Vst3, config)
        .instantiate(&descriptor, &self::config())
        .unwrap();
    let inits = std::fs::read_to_string(&log).unwrap();
    assert_eq!(inits.lines().count(), 1, "module inits: {inits:?}");
    drop(instance);
}

/// Time a module spends in its own init does not count against the open timeout; the ceiling
/// still ends an open whose init does not come back in time.
///
/// The capped open's init (20 s) is far past its ceiling (4 s): with a 5 s init the 1 s margin
/// was a race on a loaded machine (a waiter that woke late found the answer already there and
/// rightly took it). Now it must end after the ceiling and long before the init returns.
#[test]
fn a_slow_module_init_extends_the_open_deadline_up_to_the_ceiling() {
    let log = rig::scratch("sandbox_slow_init").join("init.log");
    let (descriptor, mut config) = vst3_legacy(&log);
    config.open_timeout = Duration::from_secs(3);
    config.open_ceiling = Duration::from_secs(60);
    config
        .env
        .push(("HYPERION_TEST_VST3_INIT_SLEEP_MS".into(), "5000".into()));
    let slow = config.clone();
    let instance = SandboxedFormat::new(PluginFormatKind::Vst3, config)
        .instantiate(&descriptor, &self::config());
    assert!(instance.is_ok(), "slow init opened: {:?}", instance.err());

    let mut capped = slow;
    capped.open_ceiling = capped_ceiling();
    let init = Duration::from_secs(20);
    for (key, value) in &mut capped.env {
        if key == "HYPERION_TEST_VST3_INIT_SLEEP_MS" {
            *value = init.as_millis().to_string().into();
        }
    }
    let began = Instant::now();
    let Err(error) = SandboxedFormat::new(PluginFormatKind::Vst3, capped)
        .instantiate(&descriptor, &self::config())
    else {
        panic!("an init past the ceiling opened");
    };
    assert!(
        matches!(error, hyperion_plugin_host::PluginError::TimedOut(_)),
        "{error}"
    );
    let took = began.elapsed();
    assert!(
        took >= capped_ceiling() && took < init,
        "ended by the ceiling, not the init: {took:?}"
    );
}

/// The capped open's ceiling in `a_slow_module_init_extends_the_open_deadline_up_to_the_ceiling`.
fn capped_ceiling() -> Duration {
    Duration::from_secs(4)
}

/// A background open nobody waits for any more (slot removed, project closed) ends at once,
/// not when the plug-in's slow init returns.
#[test]
fn dropping_a_pending_open_ends_it_promptly() {
    let log = rig::scratch("sandbox_open_cancel").join("init.log");
    let (descriptor, mut config) = vst3_legacy(&log);
    config
        .env
        .push(("HYPERION_TEST_VST3_INIT_SLEEP_MS".into(), "20000".into()));
    let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&ended);
    let pending = SandboxedFormat::new(PluginFormatKind::Vst3, config)
        .open_in_background(
            &descriptor,
            &self::config(),
            Box::new(move || flag.store(true, std::sync::atomic::Ordering::Release)),
        )
        .unwrap();
    // Until the sandbox sits in the init.
    assert!(
        wait_until(|| log.is_file()),
        "the module init never started"
    );
    let began = Instant::now();
    drop(pending);
    assert!(
        wait_until(|| ended.load(std::sync::atomic::Ordering::Acquire)),
        "the open went on after its drop"
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
}

/// A background open that ended while nobody waits for it any more (the 1.x cancelled async load)
/// installs nothing: dropping it on the control thread hands
/// the finished instance to the sandbox's own close thread (the caller does not wait, no audio
/// thread is involved) and its process ends.
#[test]
fn a_finished_open_nobody_takes_is_released_off_the_caller() {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    let scratch = rig::scratch("sandbox_open_untaken");
    let pid_file = scratch.join("open.pid");
    let _ = std::fs::remove_file(&pid_file);
    let (descriptor, mut config) = vst3_legacy(&scratch.join("init.log"));
    config.env.push((
        "HYPERION_TEST_VST3_OPEN_PID_FILE".into(),
        pid_file.as_os_str().into(),
    ));
    let pending = SandboxedFormat::new(PluginFormatKind::Vst3, config)
        .open_in_background(&descriptor, &self::config(), Box::new(|| {}))
        .unwrap();
    assert!(wait_until(|| pending.is_done()), "the open never ended");
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("the sandbox wrote its pid")
        .trim()
        .parse()
        .unwrap();
    assert_ne!(pid, std::process::id(), "opened in the sandbox, not here");
    // SAFETY: plain Win32 call; the handle is closed below.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(!process.is_null(), "the sandbox runs while the open waits");
    let began = Instant::now();
    drop(pending);
    let dropped = began.elapsed();
    assert!(
        dropped < Duration::from_millis(500),
        "drop took {dropped:?}"
    );
    // SAFETY: the handle opened above, closed once.
    let ended = unsafe {
        let ended = WaitForSingleObject(process, 10_000) == WAIT_OBJECT_0;
        CloseHandle(process);
        ended
    };
    assert!(ended, "the untaken instance's sandbox still runs");
}

/// After a start the next worker process is launched ahead; the next instance with the same
/// worker and environment runs in exactly that process. A reservation keeps several.
#[test]
fn next_instances_take_the_spare_workers() {
    use hyperion_plugin_host::sandbox::{
        last_start_timing, reserve_spare_workers, spare_worker_ids,
    };

    // An environment of its own: the spares of another test never match. Another test's start
    // may still replace this one's spares before they are taken, hence the attempts.
    let mut sandbox = sandbox_config();
    sandbox.env.push(("HYPERION_TEST_SPARE".into(), "1".into()));
    let format = SandboxedFormat::new(PluginFormatKind::Clap, sandbox.clone());
    let gain = find(GAIN);
    let ready = |count: usize| {
        let until = Instant::now() + Duration::from_secs(5);
        let mut ids = spare_worker_ids();
        while ids.len() < count && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
            ids = spare_worker_ids();
        }
        ids
    };
    let mut one = false;
    let mut several = false;
    for _ in 0..50 {
        if !one {
            let first = format.instantiate_sandboxed(&gain, &config()).unwrap();
            let spares = ready(1);
            let second = format.instantiate_sandboxed(&gain, &config()).unwrap();
            assert_ne!(first.1.process_id(), second.1.process_id());
            one = spares.contains(&second.1.process_id());
        }
        if !several {
            let reservation = reserve_spare_workers(&sandbox, 3);
            let spares = ready(3);
            // Each start takes the newest ready spare, which may be the replacement of the one
            // taken before (started while that instance opened its plug-in): what counts is
            // that none of them started a process of its own.
            let instances: Vec<_> = (0..3)
                .map(|_| {
                    let instance = format.instantiate_sandboxed(&gain, &config()).unwrap();
                    (instance, last_start_timing().from_spare)
                })
                .collect();
            drop(reservation);
            several = spares.len() == 3 && instances.iter().all(|(_, from_spare)| *from_spare);
        }
        if one && several {
            break;
        }
    }
    assert!(one, "no instance ran in the process started ahead");
    assert!(
        several,
        "three instances did not all start in processes started ahead"
    );
}

/// The host's idle rule reads `Processor::tail`: a sandboxed plug-in must report the tail it
/// declares, as in process, or a delay is put to sleep and its tail cut live.
#[test]
fn a_sandboxed_plugin_reports_its_tail() {
    // Right after prepare (when the host reads it) and after blocks.
    let tails = |instance: &mut PluginInstance| {
        let layout = prepare(instance);
        let prepared = instance.processor.tail();
        let mut rig = Rig::new(&layout);
        for b in 0..4 {
            fill(&mut rig, b);
            rig.run(instance.processor.as_mut(), BLOCK, &[]);
        }
        (prepared, instance.processor.tail())
    };
    let reference = tails(&mut in_process(GAIN));
    let gain_tail = hyperion_core::Tail::Frames(1000);
    assert_eq!(reference, (gain_tail, gain_tail));
    assert_eq!(tails(&mut sandboxed(GAIN, sandbox_config())), reference);
}

/// A tail the plug-in changes while running (`clap_host_tail.changed`: Gain's tail follows its
/// mode) reaches `Processor::tail` by the next block, in process and in the sandbox.
#[test]
fn a_tail_changed_while_running_reaches_the_host() {
    use hyperion_core::{PrepareInfo, ProcessMode};
    const P_MODE: u32 = 2;
    // Offline: no block deadline, so a loaded machine cannot turn a block (and its parameter
    // event) into a missed one.
    let run = |instance: &mut PluginInstance| {
        let layout = instance.controller.descriptor().layout.clone();
        instance
            .processor
            .prepare(&PrepareInfo {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                mode: ProcessMode::Offline,
                layout: layout.clone(),
            })
            .unwrap();
        let mut rig = Rig::new(&layout);
        fill(&mut rig, 0);
        rig.run(instance.processor.as_mut(), BLOCK, &[]);
        let before = instance.processor.tail();
        // Mode 1 of 0..=3 (normalized).
        fill(&mut rig, 1);
        rig.run(
            instance.processor.as_mut(),
            BLOCK,
            &[param(0, P_MODE, 1.0 / 3.0)],
        );
        fill(&mut rig, 2);
        rig.run(instance.processor.as_mut(), BLOCK, &[]);
        (before, instance.processor.tail())
    };
    let expected = (
        hyperion_core::Tail::Frames(1000),
        hyperion_core::Tail::Frames(2000),
    );
    assert_eq!(run(&mut in_process(GAIN)), expected, "in process");
    assert_eq!(
        run(&mut sandboxed(GAIN, sandbox_config())),
        expected,
        "sandboxed"
    );
}

fn in_process(name: &str) -> PluginInstance {
    ClapFormat::new()
        .instantiate(&find(name), &config())
        .unwrap()
}

fn recorder(instance: &mut PluginInstance) -> Rc<RefCell<Vec<HostEvent>>> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    instance
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    events
}

/// A deterministic test signal for block `block`.
fn fill(rig: &mut Rig, block: usize) {
    for c in 0..rig.main.num_channels() {
        for (i, s) in rig.main.channel_mut(c).iter_mut().enumerate() {
            let n = (block * BLOCK as usize + i) as f32;
            *s = (n * 0.013 + c as f32).sin() * 0.5;
        }
    }
}

/// Renders `blocks` blocks with a gain automation ramp and returns the concatenated output.
fn render(instance: &mut PluginInstance, blocks: usize) -> Vec<f32> {
    let layout = prepare(instance);
    let mut rig = Rig::new(&layout);
    let mut out = Vec::new();
    for b in 0..blocks {
        fill(&mut rig, b);
        let events: Vec<Event> = (0..4)
            .map(|k| param(k * 16, P_GAIN, ((b * 4 + k as usize) % 9) as f64 / 8.0))
            .collect();
        assert_eq!(
            rig.run(instance.processor.as_mut(), BLOCK, &events),
            ProcessStatus::Continue
        );
        for c in 0..rig.main.num_channels() {
            out.extend_from_slice(rig.main.channel(c));
        }
    }
    instance.processor.release();
    out
}

fn wait_until(mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn sandboxed_gain_is_bit_identical_to_in_process() {
    let reference = render(&mut in_process(GAIN), 32);
    let sandboxed = render(&mut sandboxed(GAIN, sandbox_config()), 32);
    assert_eq!(reference.len(), sandboxed.len());
    assert!(
        reference
            .iter()
            .zip(&sandboxed)
            .all(|(a, b)| a.to_bits() == b.to_bits()),
        "sandboxed output differs"
    );
}

#[test]
fn notes_and_output_events_cross_the_process_boundary() {
    let mut reference = in_process(INSPECTOR);
    let mut sandboxed = sandboxed(INSPECTOR, sandbox_config());
    let events = [
        Event::new(
            3,
            EventBody::NoteOn {
                channel: 1,
                key: 60,
                velocity: 0.75,
                note_id: 9,
                tuning: 0.0,
            },
        ),
        Event::new(
            40,
            EventBody::NoteOff {
                channel: 1,
                key: 60,
                velocity: 0.5,
                note_id: 9,
            },
        ),
    ];
    let mut outputs = Vec::new();
    for instance in [&mut reference, &mut sandboxed] {
        let layout = prepare(instance);
        let mut rig = Rig::new(&layout);
        rig.run(instance.processor.as_mut(), BLOCK, &events);
        let audio: Vec<u32> = rig.main.channel(0).iter().map(|s| s.to_bits()).collect();
        outputs.push((audio, rig.events_out.as_slice().to_vec()));
        instance.processor.release();
    }
    assert!(!outputs[0].1.is_empty(), "the inspector echoes events");
    assert_eq!(outputs[0], outputs[1]);
}

/// The worker's `request_process` (the fixture's first timer tick) comes back with an idle reply
/// and raises the proxy's editor wake, once.
#[test]
fn a_sandboxed_request_process_raises_the_editor_wake() {
    use std::sync::atomic::Ordering;
    let mut instance = sandboxed(GAIN, sandbox_config());
    let wake = instance
        .controller
        .editor_wake()
        .expect("the proxy has a wake flag");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !wake.load(Ordering::Relaxed) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        instance.controller.idle();
    }
    assert!(
        wake.swap(false, Ordering::Relaxed),
        "raised by an idle reply"
    );
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(10));
        instance.controller.idle();
    }
    assert!(
        !wake.load(Ordering::Relaxed),
        "the worker cleared its own flag"
    );
}

#[test]
fn control_channel_carries_params_state_and_text() {
    let mut instance = sandboxed(GAIN, sandbox_config());
    let reference = in_process(GAIN);
    assert_eq!(instance.controller.params(), reference.controller.params());
    assert_eq!(
        instance.controller.descriptor(),
        reference.controller.descriptor()
    );
    instance
        .controller
        .set_param_value(ParamId(P_GAIN), 0.25)
        .unwrap();
    assert_eq!(instance.controller.param_value(ParamId(P_GAIN)), 0.25);
    assert_eq!(
        instance.controller.format_param(ParamId(P_GAIN), 0.5),
        reference.controller.format_param(ParamId(P_GAIN), 0.5)
    );
    let state = instance.controller.save_state().unwrap();
    instance
        .controller
        .set_param_value(ParamId(P_GAIN), 0.75)
        .unwrap();
    instance.controller.load_state(&state).unwrap();
    assert_eq!(instance.controller.param_value(ParamId(P_GAIN)), 0.25);
    instance.controller.idle();
    assert!(!instance.controller.is_crashed());
}

/// A state larger than one control message (256 MiB) fails its own call, in either direction,
/// and names the reason; the sandbox and the plug-in go on.
#[test]
fn a_state_too_large_for_the_sandbox_is_an_error_and_not_a_crash() {
    use hyperion_plugin_host::{PluginError, PluginState};
    let still_works = |instance: &mut PluginInstance, value: f64| {
        instance
            .controller
            .set_param_value(ParamId(P_GAIN), value)
            .unwrap();
        instance.controller.idle();
        assert!(!instance.controller.is_crashed());
        assert_eq!(instance.controller.param_value(ParamId(P_GAIN)), value);
    };
    let refused = |result: Result<(), PluginError>| {
        let error = result.expect_err("a state that cannot be sent");
        // The worker's own errors arrive as a rejection with their text.
        assert!(
            matches!(
                &error,
                PluginError::InvalidState(why) | PluginError::Rejected(why)
                    if why.contains("256 MiB")
            ),
            "{error}"
        );
    };

    let mut loading = sandboxed(GAIN, sandbox_config());
    still_works(&mut loading, 0.25);
    let good = loading.controller.save_state().unwrap();
    refused(loading.controller.load_state(&PluginState {
        format: good.format,
        data: vec![0; (256 << 20) + 1],
    }));
    still_works(&mut loading, 0.25);
    assert_eq!(loading.controller.save_state().unwrap(), good);
    drop(loading);

    let mut config = sandbox_config();
    config
        .env
        .push(("HYPERION_TEST_CLAP_ODD".into(), "huge-state".into()));
    let mut saving = sandboxed(GAIN, config);
    refused(saving.controller.save_state().map(drop));
    still_works(&mut saving, 0.75);
}

/// The latency a sandboxed VST3 plug-in reports sizes delay lines in the application: a value
/// out of any sense is limited.
#[test]
fn a_garbage_latency_is_limited_through_the_sandbox() {
    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Gain")
        .unwrap();
    let mut config = sandbox_config();
    config
        .env
        .push(("HYPERION_TEST_VST3_ODD".into(), "latency".into()));
    let mut instance = SandboxedFormat::new(PluginFormatKind::Vst3, config)
        .instantiate(&descriptor, &self::config())
        .unwrap();
    prepare(&mut instance);
    assert_eq!(instance.processor.latency_frames(), 1 << 22);
}

/// A sandbox process that dies leaves the controller its last good state: the last one saved,
/// or the one loaded when nothing was saved since. Edits after that are lost with the process.
/// Turning the plug-in back on restores it.
#[test]
fn a_dead_sandbox_keeps_its_last_good_state() {
    use hyperion_plugin_host::hosting::{HostingPolicy, SandboxSetup};
    use hyperion_plugin_host::recovery::{self, FaultedInstance, StateRestore};
    let kill = |instance: &mut PluginInstance| {
        instance.controller.poison();
        assert!(wait_until(|| {
            instance.controller.idle();
            instance.controller.is_crashed()
        }));
    };
    let gain = |instance: &PluginInstance| instance.controller.param_value(ParamId(P_GAIN));

    let mut instance = sandboxed(GAIN, sandbox_config());
    let set = |instance: &mut PluginInstance, value: f64| {
        instance
            .controller
            .set_param_value(ParamId(P_GAIN), value)
            .unwrap();
    };
    set(&mut instance, 0.25);
    let saved = instance.controller.save_state().unwrap();
    set(&mut instance, 0.75);
    kill(&mut instance);
    assert_eq!(instance.controller.save_state().unwrap(), saved);

    // Loaded and never saved since: the loaded state.
    let mut loaded = sandboxed(GAIN, sandbox_config());
    loaded.controller.load_state(&saved).unwrap();
    set(&mut loaded, 0.5);
    kill(&mut loaded);
    assert_eq!(loaded.controller.save_state().unwrap(), saved);

    let fault = FaultedInstance::capture(loaded.controller.as_mut(), None).unwrap();
    drop(loaded);
    let setup = SandboxSetup {
        worker: Some(worker()),
        slow_creations_file: None,
    };
    let back = recovery::reenable(
        &fault,
        &mut HostingPolicy::new(),
        None,
        &config(),
        None,
        &setup,
    )
    .unwrap();
    assert_eq!(back.state, StateRestore::Restored);
    assert_eq!(gain(&back.instance), 0.25);

    // Nothing saved or loaded: no state to give.
    let mut fresh = sandboxed(GAIN, sandbox_config());
    kill(&mut fresh);
    assert!(fresh.controller.save_state().is_err());
}

/// What an export needs after a live slot died: `is_crashed` tells it, `FaultedInstance::capture`
/// takes the last known state without calling into the dead instance, and `recovery::reenable`
/// opens a fresh instance from it. Measured: the fresh instance renders bit-identical audio to an
/// untouched instance with the same state (offline, several blocks; a realtime render could
/// play a late block dry under load).
#[test]
fn a_dead_slot_reopens_from_its_state_and_renders_the_same() {
    use hyperion_core::{PrepareInfo, ProcessMode};
    use hyperion_plugin_host::hosting::{HostingPolicy, SandboxSetup};
    use hyperion_plugin_host::recovery::{self, FaultedInstance, StateRestore};
    let mut live = sandboxed(GAIN, sandbox_config());
    live.controller
        .set_param_value(ParamId(P_GAIN), 0.25)
        .unwrap();
    let state = live.controller.save_state().unwrap();
    let mut reference = sandboxed(GAIN, sandbox_config());
    reference.controller.load_state(&state).unwrap();
    live.controller.poison();
    assert!(wait_until(|| {
        live.controller.idle();
        live.controller.is_crashed()
    }));
    let fault = FaultedInstance::capture(live.controller.as_mut(), None).unwrap();
    drop(live);
    let setup = SandboxSetup {
        worker: Some(worker()),
        slow_creations_file: None,
    };
    let mut back = recovery::reenable(
        &fault,
        &mut HostingPolicy::new(),
        None,
        &config(),
        None,
        &setup,
    )
    .unwrap();
    assert_eq!(back.state, StateRestore::Restored);
    assert!(!back.instance.controller.is_crashed());
    // Offline, as an export renders: no deadline, so a slow block cannot fall back to dry.
    let render = |instance: &mut PluginInstance| {
        let layout = instance.controller.descriptor().layout.clone();
        instance
            .processor
            .prepare(&PrepareInfo {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                mode: ProcessMode::Offline,
                layout: layout.clone(),
            })
            .unwrap();
        let mut rig = Rig::new(&layout);
        let mut out = Vec::new();
        for b in 0..4_usize {
            for c in 0..2 {
                for (i, s) in rig.main.channel_mut(c).iter_mut().enumerate() {
                    *s = ((b * 1000 + i * 7 + c) % 199) as f32 / 199.0 - 0.5;
                }
            }
            assert_eq!(
                rig.run(instance.processor.as_mut(), BLOCK, &[]),
                ProcessStatus::Continue
            );
            for c in 0..2 {
                out.extend(rig.main.channel(c).iter().map(|s| s.to_bits()));
            }
        }
        instance.processor.release();
        out
    };
    let want = render(&mut reference);
    let got = render(&mut back.instance);
    assert_eq!(got.len(), want.len());
    assert!(want.iter().any(|&s| f32::from_bits(s) != 0.0), "not silent");
    assert_eq!(got, want, "bit-identical to the untouched instance");
    // The fresh instance starts with clean diagnostics (as in 1.x: fault, MIDI and
    // inactive counts reset on a good replacement).
    let controller = back.instance.controller.as_ref();
    assert!(!controller.is_crashed());
    assert_eq!(controller.process_error_count(), 0);
    assert_eq!(controller.start_refused_count(), 0);
    assert_eq!(controller.dropped_event_count(), 0);
}

/// Every sandbox process that ends other than by a clean close leaves a line in the exit log
/// saying why: a kill by the host names its cause, a plug-in that takes its process down shows
/// the exit code, a closed instance writes nothing.
#[test]
fn the_exit_log_tells_a_kill_from_a_crash() {
    use hyperion_plugin_host::sandbox::{EXIT_LOG_FILE, set_exit_log_folder};
    let folder = rig::scratch("sandbox_exit_log");
    let file = folder.join(EXIT_LOG_FILE);
    let _ = std::fs::remove_file(&file);
    // Process-wide: other tests running now may add their own lines.
    set_exit_log_folder(Some(folder));
    let lines = |name: &str| -> Vec<String> {
        std::fs::read_to_string(&file)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(&format!("\"{name}\"")))
            .map(str::to_owned)
            .collect()
    };

    let mut killed = sandboxed(GAIN, sandbox_config());
    killed.controller.poison();
    assert!(wait_until(|| {
        killed.controller.idle();
        killed.controller.is_crashed()
    }));
    // The close runs on its own thread: the watchdog writes the line soon after the drop.
    drop(killed);
    assert!(
        wait_until(|| lines(GAIN)
            .iter()
            .any(|l| l.contains("killed by the host (requested), exit code 0x0000DEAD"))),
        "{:?}",
        lines(GAIN)
    );

    let mut aborting = sandboxed(CRASH, crash_config("abort", MissPolicy::Silence));
    let layout = prepare(&mut aborting);
    let mut rig = Rig::new(&layout);
    assert!(wait_until(|| {
        rig.run(aborting.processor.as_mut(), BLOCK, &[]);
        aborting.controller.is_crashed()
    }));
    drop(aborting);
    assert!(
        wait_until(|| lines(CRASH)
            .iter()
            .any(|l| l.contains("crashed: exception") || l.contains("exited by itself"))),
        "{:?}",
        lines(CRASH)
    );
    set_exit_log_folder(None);
}

/// Dropping an instance does not wait for its process: the close (shutdown request, a bounded
/// wait for the exit, a kill only without one) runs on a thread of its own. A process that
/// exits cleanly writes nothing to the exit log.
#[test]
fn a_clean_close_does_not_wait_and_logs_nothing() {
    use hyperion_plugin_host::sandbox::{EXIT_LOG_FILE, set_exit_log_folder};
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    let folder = rig::scratch("sandbox_clean_close");
    let file = folder.join(EXIT_LOG_FILE);
    let _ = std::fs::remove_file(&file);
    // Process-wide: lines of other tests' processes may land here too, so only this pid counts.
    set_exit_log_folder(Some(folder));
    let format = SandboxedFormat::new(PluginFormatKind::Clap, sandbox_config());
    let (processor, controller) = format
        .instantiate_sandboxed(&find(GAIN), &config())
        .unwrap();
    let pid = controller.process_id();
    // SAFETY: plain Win32 call; the handle (if any) is closed below.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(!process.is_null());
    let began = Instant::now();
    drop(processor);
    drop(controller);
    let dropped = began.elapsed();
    assert!(
        dropped < Duration::from_millis(500),
        "drop took {dropped:?}"
    );
    // The process ends within the shutdown and exit bounds; the watchdog then writes any line
    // right away.
    // SAFETY: the handle opened above, closed once.
    let ended = unsafe {
        let ended = WaitForSingleObject(process, 10_000) == WAIT_OBJECT_0;
        CloseHandle(process);
        ended
    };
    assert!(ended);
    std::thread::sleep(Duration::from_millis(200));
    let ours: Vec<String> = std::fs::read_to_string(&file)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&format!("sandbox pid {pid} ")))
        .map(str::to_owned)
        .collect();
    assert!(ours.is_empty(), "{ours:?}");
    set_exit_log_folder(None);
}

/// The fixture's access violation is caught by the crash shield inside the sandbox: the process
/// survives, the node is silent and the controller reports the crash once.
#[test]
fn shielded_crash_stays_inside_the_sandbox() {
    let mut instance = sandboxed(CRASH, sandbox_config());
    let events = recorder(&mut instance);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    assert_eq!(
        rig.run(instance.processor.as_mut(), BLOCK, &[]),
        ProcessStatus::Error
    );
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));
    instance.controller.idle();
    assert!(
        events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::Crashed { .. }))
    );
}

/// Checks that a dead sandbox mutes only its own node: the effect passes its input through (dry)
/// with the default policy, the crash is reported once and a second instance keeps working.
fn assert_contained(
    mut instance: PluginInstance,
    policy: MissPolicy,
    after_prepare: impl FnOnce(&mut PluginInstance),
) {
    let events = recorder(&mut instance);
    let mut healthy = sandboxed(GAIN, sandbox_config());
    let healthy_layout = prepare(&mut healthy);
    let mut healthy_rig = Rig::new(&healthy_layout);

    let layout = prepare(&mut instance);
    after_prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let dead = wait_until(|| {
        rig.main.view_mut().fill(1.0);
        let start = Instant::now();
        let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
        // Every block returns (bounded by the deadline), whatever the sandbox does.
        assert!(start.elapsed() < Duration::from_secs(2), "{status:?}");
        instance.controller.idle();
        instance.controller.is_crashed()
    });
    assert!(dead, "the dead sandbox is detected");

    rig.main.view_mut().fill(1.0);
    let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
    match policy {
        MissPolicy::DryForEffects => {
            assert_eq!(status, ProcessStatus::Continue);
            assert!(rig.main.channel(0).iter().all(|&s| s == 1.0), "dry");
        }
        MissPolicy::Silence => {
            assert_eq!(status, ProcessStatus::Error);
            assert!(rig.main.channel(0).iter().all(|&s| s == 0.0), "silent");
        }
    }
    instance.controller.idle();
    let crashes = events
        .borrow()
        .iter()
        .filter(|e| matches!(e, HostEvent::Crashed { .. }))
        .count();
    assert_eq!(crashes, 1, "reported once");

    healthy_rig.main.view_mut().fill(1.0);
    assert_eq!(
        healthy_rig.run(healthy.processor.as_mut(), BLOCK, &[]),
        ProcessStatus::Continue
    );
    assert!(!healthy.controller.is_crashed());
    instance.processor.release();
    drop(instance);
    healthy.processor.release();
}

fn crash_config(mode: &str, policy: MissPolicy) -> SandboxConfig {
    let mut config = sandbox_config();
    // A short real deadline, so that a hung block returns quickly.
    config.deadline_fraction = 1.0;
    config.miss_policy = policy;
    config
        .env
        .push(("HYPERION_TEST_CLAP_CRASH".into(), mode.into()));
    config
}

/// `DryForEffects` switches between the plugin's output and the dry input without a click:
/// across a forced stall and the recovery, no step of the track output is larger than one ramp
/// step, in the synchronous and the one-block mode.
#[test]
fn dry_fallback_is_declicked() {
    use hyperion_plugin_host::sandbox::{DECLICK_FRAMES, SandboxLatency};
    // The Crash plugin in `stall` mode plays its input at 0.5 (the fixture's `STALL_GAIN`).
    const WET: f32 = 0.5;
    #[allow(clippy::cast_precision_loss, reason = "small constant")]
    let ramp = (1.0 - WET) / DECLICK_FRAMES as f32;
    for latency in [SandboxLatency::Synchronous, SandboxLatency::OneBlock] {
        let mut config = crash_config("stall", MissPolicy::DryForEffects);
        config.latency = latency;
        let mut instance = sandboxed(CRASH, config);
        let layout = prepare(&mut instance);
        let mut rig = Rig::new(&layout);
        let mut out = Vec::new();
        let mut block = |out: &mut Vec<f32>| {
            rig.main.view_mut().fill(1.0);
            let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
            assert_eq!(status, ProcessStatus::Continue, "{latency:?}");
            out.extend_from_slice(rig.main.channel(0));
            // Real time passes, so the stall ends and the plugin answers again.
            std::thread::sleep(Duration::from_millis(1));
        };
        for _ in 0..80 {
            block(&mut out);
        }
        // The deadline here is one real block period, so on a loaded machine any block,
        // the 80th included, can miss it and fall back to dry once more. Play on until the
        // output is wet again; every switch on the way is held to the same ramp below.
        let start = Instant::now();
        while out.last() != Some(&WET) && start.elapsed() < Duration::from_secs(10) {
            block(&mut out);
        }
        // Past the start (one-block mode plays primed silence first).
        let tail = &out[2 * usize::try_from(BLOCK).unwrap()..];
        assert!(
            tail.iter().any(|&s| s > WET + 0.1),
            "{latency:?}: dry blocks"
        );
        assert_eq!(tail.last(), Some(&WET), "{latency:?}: wet again");
        let step = tail
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step <= ramp + 1e-6, "{latency:?}: step {step} > {ramp}");
    }
}

#[test]
fn abort_kills_only_its_sandbox() {
    let config = crash_config("abort", MissPolicy::DryForEffects);
    assert_contained(sandboxed(CRASH, config), MissPolicy::DryForEffects, |_| {});
}

#[test]
fn hang_is_bounded_by_the_deadline_and_killed() {
    let config = crash_config("hang", MissPolicy::Silence);
    assert_contained(sandboxed(CRASH, config), MissPolicy::Silence, |_| {});
}

/// `TerminateProcess` from outside (what `poison` does) while the node is prepared.
#[test]
fn terminated_sandbox_mutes_its_node() {
    let mut config = sandbox_config();
    config.deadline_fraction = 1.0;
    assert_contained(
        sandboxed(GAIN, config),
        MissPolicy::DryForEffects,
        |instance| instance.controller.poison(),
    );
}

/// Typed text crosses the process boundary to the plug-in's own parser and back.
#[test]
fn typed_text_is_parsed_in_the_sandbox() {
    let instance = sandboxed(GAIN, sandbox_config());
    let c = &instance.controller;
    assert_eq!(c.parse_param(ParamId(P_GAIN), "0.25 x"), Some(0.25));
    assert_eq!(c.parse_param(ParamId(2), "Hot"), Some(2.0 / 3.0));
    assert_eq!(c.parse_param(ParamId(P_GAIN), "very"), None);
}

/// An effect with latency that dies keeps its place in time: its dry fallback is late by the
/// reported latency, exactly where its output was, so the track stays sample-aligned with the
/// delay-compensated others (a crashed sandboxed look-ahead limiter played its
/// track 3115 frames early). Measured on a ramp: before and after the crash the output is the
/// input delayed by `LATENCY` frames, bit for bit, and the reported latency does not change.
#[test]
fn dead_effect_keeps_its_latency_in_the_dry_fallback() {
    const P_LATENCY: u32 = 3;
    const MAX_LATENCY: f64 = 8192.0;
    const LATENCY: usize = 100;
    let mut config = sandbox_config();
    config.deadline_fraction = 1.0;
    let mut instance = sandboxed(GAIN, config);
    instance
        .controller
        .set_param_value(ParamId(P_LATENCY), LATENCY as f64 / MAX_LATENCY)
        .unwrap();
    let layout = prepare(&mut instance);
    assert_eq!(instance.processor.latency_frames() as usize, LATENCY);
    let mut rig = Rig::new(&layout);
    let block = usize::try_from(BLOCK).unwrap();
    let input = |n: usize| (n % 9973) as f32 / 9973.0 + 0.001;
    let mut played = 0;
    let mut run = |instance: &mut PluginInstance, rig: &mut Rig| {
        for c in 0..2 {
            for (i, s) in rig.main.channel_mut(c).iter_mut().enumerate() {
                *s = input(played + i);
            }
        }
        let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
        let out = rig.main.channel(0).to_vec();
        let start = played;
        played += block;
        (status, start, out)
    };
    // Exact, except across the wet/dry switch: the declick ramp carries the one-frame step of
    // the ramp signal for `DECLICK_FRAMES`. An undelayed fallback would be `LATENCY` steps off.
    let check = |start: usize, out: &[f32], what: &str, slack: f32| {
        for (i, &s) in out.iter().enumerate() {
            let n = start + i;
            let want = if n < LATENCY { 0.0 } else { input(n - LATENCY) };
            if slack == 0.0 {
                assert_eq!(
                    s.to_bits(),
                    want.to_bits(),
                    "{what}: frame {n}: {s} != {want}"
                );
            } else {
                assert!(
                    (s - want).abs() <= slack,
                    "{what}: frame {n}: {s} != {want}"
                );
            }
        }
    };
    let step = 1.5 / 9973.0;
    for _ in 0..4 {
        let (status, start, out) = run(&mut instance, &mut rig);
        assert_eq!(status, ProcessStatus::Continue);
        check(start, &out, "wet", 0.0);
    }
    instance.controller.poison();
    let dead = wait_until(|| {
        let (status, start, out) = run(&mut instance, &mut rig);
        assert_eq!(status, ProcessStatus::Continue, "dry, not silent");
        check(start, &out, "around the crash", step);
        instance.controller.idle();
        instance.controller.is_crashed()
    });
    assert!(dead, "the dead sandbox is detected");
    for k in 0..6 {
        let (status, start, out) = run(&mut instance, &mut rig);
        assert_eq!(status, ProcessStatus::Continue);
        // The ramp may still be running in the first blocks.
        let slack = if k < 2 { step } else { 0.0 };
        check(start, &out, "dry after the crash", slack);
    }
    assert_eq!(instance.processor.latency_frames() as usize, LATENCY);
    instance.processor.release();
}

/// A latency the plug-in reports while running (VST3 `restartComponent(kLatencyChanged)`; no
/// new prepare) also moves its dry fallback: after 64 → 256 frames and a crash, the dry output
/// is the input late by exactly 256 frames, bit for bit (after the declick ramp), where the
/// plug-in's own output was. Before the fix the delay ring kept the prepare-time length and the
/// dead track played 192 frames early. (A CLAP latency change goes through a restart request
/// and a new prepare, which already sized the ring.) Under load a block missed before the crash
/// leaves the plug-in's own output shifted, so only the declick ramp's shape is checked until
/// `DECLICK_FRAMES` after the switch (31 ramp frames were seen, not a delay error).
#[test]
fn dry_fallback_follows_a_latency_change_while_running() {
    const MAX_LATENCY: f64 = 8192.0;
    const BEFORE: usize = 64;
    const AFTER: usize = 256;
    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Latency")
        .unwrap();
    use hyperion_core::Processor as _;
    use hyperion_plugin_host::PluginController as _;
    use hyperion_plugin_host::sandbox::SandboxProcessor;
    let mut config = sandbox_config();
    config.deadline_fraction = 1.0;
    let (mut processor, mut controller) = SandboxedFormat::new(PluginFormatKind::Vst3, config)
        .instantiate_sandboxed(&descriptor, &self::config())
        .unwrap();
    controller
        .set_param_value(ParamId(0), BEFORE as f64 / MAX_LATENCY)
        .unwrap();
    controller.idle();
    let layout = controller.descriptor().layout.clone();
    processor
        .prepare(&hyperion_core::PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: hyperion_core::ProcessMode::Realtime,
            layout: layout.clone(),
        })
        .unwrap();
    assert_eq!(processor.latency_frames() as usize, BEFORE);
    let mut rig = Rig::new(&layout);
    let block = usize::try_from(BLOCK).unwrap();
    let input = |n: usize| (n % 9973) as f32 / 9973.0 + 0.001;
    let want = |n: usize, latency: usize| if n < latency { 0.0 } else { input(n - latency) };
    let mut played = 0;
    let mut run = |processor: &mut SandboxProcessor, rig: &mut Rig| {
        for c in 0..2 {
            for (i, s) in rig.main.channel_mut(c).iter_mut().enumerate() {
                *s = input(played + i);
            }
        }
        let status = rig.run(processor, BLOCK, &[]);
        let out = rig.main.channel(0).to_vec();
        let start = played;
        played += block;
        (status, start, out)
    };
    for _ in 0..4 {
        run(&mut processor, &mut rig);
        controller.idle();
    }
    controller
        .set_param_value(ParamId(0), AFTER as f64 / MAX_LATENCY)
        .unwrap();
    let changed = wait_until(|| {
        run(&mut processor, &mut rig);
        controller.idle();
        processor.latency_frames() as usize == AFTER
    });
    assert!(changed, "the new latency reaches the processor");
    // The new ring is picked up at the next block and must fill before the crash.
    for _ in 0..(AFTER / block + 3) {
        run(&mut processor, &mut rig);
        controller.idle();
    }
    // A block missed under load never reaches the plug-in (the sandbox is still busy, the
    // shared memory is left alone), so its own delay line lost that input while the dry delay
    // did not: the last wet sample is then not the input late by `AFTER`, and the declick ramp
    // from it to the dry input is as large as that jump.
    let missed_before_crash = controller.misses();
    controller.poison();
    let mut after = Vec::new();
    let dead = wait_until(|| {
        let (status, start, out) = run(&mut processor, &mut rig);
        assert_eq!(status, ProcessStatus::Continue, "dry, not silent");
        after.push((start, out));
        controller.idle();
        controller.is_crashed()
    });
    assert!(dead, "the dead sandbox is detected");
    // The process has exited once the crash is seen: every later block is dry, so the switch
    // to dry began at the latest with the next block and its ramp is over `DECLICK_FRAMES`
    // frames later. From there the output is the input late by `AFTER`, bit for bit.
    let exact_from = after.last().map_or(0, |(start, _)| start + block)
        + usize::try_from(hyperion_plugin_host::sandbox::DECLICK_FRAMES).unwrap();
    for _ in 0..4 {
        let (status, start, out) = run(&mut processor, &mut rig);
        assert_eq!(status, ProcessStatus::Continue);
        after.push((start, out));
    }
    let step = 1.5 / 9973.0;
    let mut previous_gap = f32::INFINITY;
    for (start, out) in &after {
        let late_by_before = out
            .iter()
            .enumerate()
            .filter(|&(i, &s)| s.to_bits() != want(start + i, BEFORE).to_bits())
            .count();
        assert_eq!(late_by_before, block, "not at the old latency");
        for (i, &s) in out.iter().enumerate() {
            let n = start + i;
            let gap = (s - want(n, AFTER)).abs();
            if n >= exact_from {
                assert_eq!(
                    s.to_bits(),
                    want(n, AFTER).to_bits(),
                    "dry after the crash is late by {AFTER} (frame {n}, exact from {exact_from})"
                );
            } else if missed_before_crash == 0 {
                // Every block reached the plug-in: wet and dry agree, the ramp moves nothing.
                assert!(gap <= step, "frame {n}: {gap} off with no missed block");
            } else {
                // The jump is ramped out, never grows (f32 rounding aside).
                assert!(
                    gap <= previous_gap + 1e-6,
                    "frame {n}: ramp grows ({previous_gap} -> {gap}), {missed_before_crash} missed"
                );
                previous_gap = gap;
            }
        }
    }
    assert_eq!(processor.latency_frames() as usize, AFTER);
    processor.release();
}

/// The callback's absolute deadline (`TransportInfo::deadline_ns`) bounds the wait, not the
/// per-node share of the period: a hung sandbox costs the node only up to that instant.
#[test]
fn absolute_deadline_bounds_the_wait() {
    let mut config = crash_config("hang", MissPolicy::DryForEffects);
    // A per-node budget of 50 periods (≈ 67 ms) that the absolute deadline must override.
    config.deadline_fraction = 50.0;
    let mut instance = sandboxed(CRASH, config);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    let start = Instant::now();
    rig.transport.deadline_ns = hyperion_rt::clock::HostTime::now().as_nanos() + 2_000_000;
    let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
    let elapsed = start.elapsed();
    assert_eq!(status, ProcessStatus::Continue, "dry");
    assert!(rig.main.channel(0).iter().all(|&s| s == 1.0));
    assert!(elapsed < Duration::from_millis(30), "{elapsed:?}");
    instance.controller.poison();
    instance.processor.release();
}

/// A sandboxed instance reports the private memory of its own process, and the
/// estimate table prefers that live figure; a dead sandbox reports nothing.
#[test]
fn sandboxed_instance_reports_its_process_memory() {
    use hyperion_plugin_host::memory::{self, MemoryEstimates};

    let mut estimates = MemoryEstimates::new();
    let start = memory::begin();
    let mut instance = sandboxed(GAIN, sandbox_config());
    prepare(&mut instance);
    estimates.finish(&start, instance.controller.as_ref());

    let bytes = instance.controller.host_process_memory_bytes().unwrap();
    assert!(bytes > 64 * 1024, "{bytes} bytes");
    // The total of all helper processes has this one in it (other tests' run beside it, and
    // the two readings are not from the same moment).
    let helpers = memory::plugin_helpers();
    assert!(helpers.processes >= 1);
    assert!(helpers.private_bytes > bytes / 2, "{helpers:?}, {bytes}");
    let shown = estimates.lookup(instance.controller.as_ref()).unwrap();
    // Live reading of another process: close to the first one, not the application's growth.
    assert!(shown.bytes().abs_diff(bytes) < 64 * 1024 * 1024);
    assert!(!estimates.describe(instance.controller.as_ref()).is_empty());
    assert_eq!(
        in_process(GAIN).controller.host_process_memory_bytes(),
        None
    );

    // Termination is asynchronous: the reading goes away once the process is gone.
    instance.controller.poison();
    assert!(wait_until(|| {
        instance.controller.idle();
        instance.controller.host_process_memory_bytes().is_none()
    }));
    instance.processor.release();
}

/// End to end: a plugin that crashes in-process is sandboxed on its next load; the user can
/// revert to in-process.
#[test]
fn crash_in_process_moves_the_next_load_into_the_sandbox() {
    use hyperion_plugin_host::hosting::{
        self, Hosting, HostingPolicy, HostingReason, PluginKey, SandboxSetup,
    };
    let mut policy = HostingPolicy::new();
    assert!(policy.sandbox_available());
    let descriptor = find(CRASH);
    let setup = SandboxSetup {
        worker: Some(worker()),
        slow_creations_file: None,
    };

    let first = policy.decide(&descriptor, None);
    assert_eq!(first.hosting, Hosting::InProcess);
    let mut instance = hosting::instantiate(&descriptor, &config(), first.hosting, &setup).unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(instance.controller.is_crashed());
    assert!(policy.mark_crashed(PluginKey::of(&descriptor)));
    drop(instance);

    let next = policy.decide(&descriptor, None);
    assert_eq!(next.hosting, Hosting::Sandboxed);
    assert_eq!(next.reason, HostingReason::CrashedThisSession);
    let mut instance = hosting::instantiate(&descriptor, &config(), next.hosting, &setup).unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    // The crash now happens in the sandbox process (caught by its shield): silent node. On a
    // loaded machine the shield's answer to the crashing block can miss the block deadline, and
    // that block plays dry (`Continue`, counted as a miss); the blocks after it report the
    // crash.
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
        if status != ProcessStatus::Continue || Instant::now() >= until {
            break status;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status, ProcessStatus::Error);
    instance.processor.release();

    let reverted = policy.decide(&descriptor, Some(Hosting::InProcess));
    assert_eq!(reverted.hosting, Hosting::InProcess);
    assert_eq!(reverted.reason, HostingReason::UserChoice);
}

/// "Turn back on" after an in-process crash loads the plug-in into the sandbox with its
/// last state.
#[test]
fn turned_back_on_after_a_crash_runs_sandboxed() {
    use hyperion_plugin_host::hosting::{
        self, Hosting, HostingPolicy, HostingReason, SandboxSetup,
    };
    use hyperion_plugin_host::recovery::{self, FaultedInstance, StateRestore};
    let mut policy = HostingPolicy::new();
    let descriptor = find(CRASH);
    let setup = SandboxSetup {
        worker: Some(worker()),
        slow_creations_file: None,
    };
    let mut instance =
        hosting::instantiate(&descriptor, &config(), Hosting::InProcess, &setup).unwrap();
    let before = instance.controller.save_state().unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    let fault = FaultedInstance::capture(instance.controller.as_mut(), None).unwrap();
    drop(instance);

    let back = recovery::reenable(&fault, &mut policy, None, &config(), None, &setup).unwrap();
    assert_eq!(back.decision.hosting, Hosting::Sandboxed);
    assert_eq!(back.decision.reason, HostingReason::CrashedThisSession);
    assert_eq!(back.state, StateRestore::Restored);
    let mut instance = back.instance;
    assert_eq!(instance.controller.save_state().unwrap(), before);
    drop(instance);

    let kept = recovery::reenable(
        &fault,
        &mut policy,
        Some(Hosting::InProcess),
        &config(),
        None,
        &setup,
    )
    .unwrap();
    assert_eq!(
        kept.decision.reason,
        HostingReason::UserChoice,
        "the user's choice wins"
    );
}

/// `SandboxLatency::OneBlock`: the output is the in-process output delayed by exactly
/// `max_block_frames`, for any mix of block sizes, and the delay is reported as latency.
///
/// One-block mode exists only in realtime, where a block that misses its deadline plays
/// silence by design (`one_block_mode_counts_a_late_block_and_plays_silence_without_stalling`).
/// The alignment is checked on a render without a miss (`SandboxController::misses`); a render
/// with one, on a loaded machine, is done again on a fresh instance.
#[test]
fn one_block_mode_is_the_in_process_output_one_block_late() {
    use hyperion_core::{BusLayout, PrepareInfo, ProcessMode, Processor};
    use hyperion_plugin_host::sandbox::SandboxLatency;
    let sizes = [64u32, 17, 64, 33, 1, 64, 50, 64, 64, 7, 64, 64];
    let render = |processor: &mut dyn Processor, layout: &BusLayout| -> Vec<Vec<f32>> {
        processor
            .prepare(&PrepareInfo {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                mode: ProcessMode::Realtime,
                layout: layout.clone(),
            })
            .unwrap();
        let mut rig = Rig::new(layout);
        let mut out = vec![Vec::new(); rig.main.num_channels()];
        for (b, &frames) in sizes.iter().enumerate() {
            // Fill exactly this block (the buffer still holds the previous block's output).
            rig.main.set_frames(frames as usize);
            fill(&mut rig, b);
            let events = [param(frames / 2, P_GAIN, (b % 5) as f64 / 4.0)];
            rig.run(processor, frames, &events);
            for (c, o) in out.iter_mut().enumerate() {
                o.extend_from_slice(&rig.main.channel(c)[..frames as usize]);
            }
        }
        out
    };
    let mut reference_instance = in_process(GAIN);
    let layout = reference_instance.controller.descriptor().layout.clone();
    let reference = render(reference_instance.processor.as_mut(), &layout);
    let mut config = sandbox_config();
    config.latency = SandboxLatency::OneBlock;
    let mut clean = None;
    for _ in 0..5 {
        let (mut processor, controller) =
            SandboxedFormat::new(PluginFormatKind::Clap, config.clone())
                .instantiate_sandboxed(&find(GAIN), &self::config())
                .unwrap();
        let out = render(&mut processor, &layout);
        assert_eq!(processor.latency_frames(), BLOCK);
        processor.release();
        if controller.misses() == 0 {
            clean = Some(out);
            break;
        }
    }
    let sandboxed = clean.expect("a render without a missed block in 5 tries");
    let lag = BLOCK as usize;
    for (r, s) in reference.iter().zip(&sandboxed) {
        assert!(s[..lag].iter().all(|&x| x == 0.0), "primed with silence");
        assert!(
            r[..r.len() - lag]
                .iter()
                .zip(&s[lag..])
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "one block late, bit for bit"
        );
    }
}

/// A sandbox that aborts in `SandboxLatency::OneBlock` mode is contained the same way.
#[test]
fn one_block_mode_contains_an_abort() {
    let mut config = crash_config("abort", MissPolicy::DryForEffects);
    config.latency = hyperion_plugin_host::sandbox::SandboxLatency::OneBlock;
    assert_contained(sandboxed(CRASH, config), MissPolicy::DryForEffects, |_| {});
}

/// The per-plug-in one-block option (`HostingDecision::one_block`) opens the instance in
/// one-block mode: it reports exactly one block (`max_block_frames`) of latency once prepared
/// for realtime, at every block size, and none for offline rendering (which stays
/// synchronous). Without the option the same open reports none.
#[test]
fn the_one_block_option_reports_one_block_of_latency_at_every_block_size() {
    use hyperion_core::{PrepareInfo, ProcessMode};
    use hyperion_plugin_host::hosting::{self, Hosting, HostingPolicy, SandboxRule, SandboxSetup};
    let gain = find(GAIN);
    let setup = SandboxSetup {
        worker: Some(worker()),
        slow_creations_file: None,
    };
    let mut policy = HostingPolicy::with_sandbox(true);
    policy.set_rule(SandboxRule::of(&gain), true);
    let plain = policy.decide(&gain, None);
    assert_eq!(plain.hosting, Hosting::Sandboxed);
    assert!(!plain.one_block);
    policy.set_one_block_rule(SandboxRule::of(&gain), true);
    let one_block = policy.decide(&gain, None);
    assert!(one_block.one_block);
    for frames in [32u32, 64, 128, 256, 512, 1024] {
        let config = InstantiateConfig {
            max_block_frames: frames,
            ..config()
        };
        for (decision, extra) in [(&plain, 0), (&one_block, frames)] {
            let mut instance =
                hosting::instantiate_decided(&gain, &config, decision, &setup).unwrap();
            let layout = instance.controller.descriptor().layout.clone();
            for (mode, expected) in [(ProcessMode::Realtime, extra), (ProcessMode::Offline, 0)] {
                instance
                    .processor
                    .prepare(&PrepareInfo {
                        sample_rate: RATE,
                        max_block_frames: frames,
                        mode,
                        layout: layout.clone(),
                    })
                    .unwrap();
                assert_eq!(
                    instance.processor.latency_frames(),
                    expected,
                    "{frames} frames, {mode:?}, one block {}",
                    decision.one_block
                );
                instance.processor.release();
            }
        }
    }
}

/// Null test through the gain fixture with delay compensation: the one-block sandboxed output,
/// with the in-process output delayed by the reported latency (what PDC does), cancels to
/// exactly zero, with gain automation and mixed block sizes.
#[test]
fn one_block_mode_nulls_against_in_process_with_pdc() {
    use hyperion_plugin_host::sandbox::SandboxLatency;
    let sizes = [
        64u32, 64, 31, 64, 5, 64, 64, 40, 64, 64, 64, 1, 64, 64, 64, 64,
    ];
    let render = |instance: &mut PluginInstance| -> (Vec<f32>, u32) {
        let layout = prepare(instance);
        let latency = instance.processor.latency_frames();
        let mut rig = Rig::new(&layout);
        let mut out = Vec::new();
        for (b, &frames) in sizes.iter().enumerate() {
            rig.main.set_frames(frames as usize);
            fill(&mut rig, b);
            let events = [param(frames / 3, P_GAIN, ((b % 4) as f64 + 1.0) / 4.0)];
            rig.run(instance.processor.as_mut(), frames, &events);
            out.extend_from_slice(&rig.main.channel(0)[..frames as usize]);
        }
        (out, latency)
    };
    let (reference, base) = render(&mut in_process(GAIN));
    assert_eq!(base, 0);
    let mut config = sandbox_config();
    config.latency = SandboxLatency::OneBlock;
    let mut instance = sandboxed(GAIN, config);
    let (one_block, latency) = render(&mut instance);
    assert_eq!(latency, BLOCK);
    let delay = latency as usize;
    // PDC: the in-process path is delayed by the reported latency.
    let compensated: Vec<f32> = std::iter::repeat_n(0.0, delay)
        .chain(reference.iter().copied())
        .take(one_block.len())
        .collect();
    let residue = one_block
        .iter()
        .zip(&compensated)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        reference.iter().any(|&s| s.abs() > 0.1),
        "the test signal is not silent"
    );
    assert_eq!(residue, 0.0, "one-block output minus compensated reference");
    instance.processor.release();
}

/// A late block in one-block mode is never waited for past the callback's deadline: it plays
/// as silence (`MissPolicy::Silence`) for that block and is counted, and the node recovers
/// when the sandbox answers again.
#[test]
fn one_block_mode_counts_a_late_block_and_plays_silence_without_stalling() {
    use hyperion_plugin_host::sandbox::SandboxLatency;
    // The Crash plugin in `stall` mode plays its input at 0.5 (`STALL_GAIN`) and sleeps
    // 25 ms (`STALL_MS`) in its 8th block.
    const WET: f32 = 0.5;
    let mut config = crash_config("stall", MissPolicy::Silence);
    config.latency = SandboxLatency::OneBlock;
    let (mut processor, controller) = SandboxedFormat::new(PluginFormatKind::Clap, config)
        .instantiate_sandboxed(&find(CRASH), &self::config())
        .unwrap();
    let layout = hyperion_plugin_host::PluginController::descriptor(&controller)
        .layout
        .clone();
    hyperion_core::Processor::prepare(
        &mut processor,
        &hyperion_core::PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: hyperion_core::ProcessMode::Realtime,
            layout: layout.clone(),
        },
    )
    .unwrap();
    let mut rig = Rig::new(&layout);
    let mut blocks = Vec::new();
    let mut slowest = Duration::ZERO;
    for _ in 0..80 {
        rig.main.view_mut().fill(1.0);
        let began = Instant::now();
        rig.run(&mut processor, BLOCK, &[]);
        slowest = slowest.max(began.elapsed());
        blocks.push(rig.main.channel(0).to_vec());
        // Real time passes, so the stall ends and the plugin answers again.
        std::thread::sleep(Duration::from_millis(1));
    }
    let misses = controller.misses();
    assert!(misses >= 1, "the stalled block was counted");
    assert_eq!(processor.misses(), misses);
    // Past the primed first block: missed blocks are silent, the others wet.
    let silent = blocks[1..]
        .iter()
        .filter(|b| b.iter().all(|&s| s == 0.0))
        .count();
    assert!(silent >= 1, "a late block plays silence");
    assert!(
        blocks[1..]
            .iter()
            .all(|b| b.iter().all(|&s| s == 0.0) || b.iter().all(|&s| s == WET)),
        "every block is either silence or the plug-in's output"
    );
    assert!(
        blocks.last().unwrap().iter().all(|&s| s == WET),
        "wet again"
    );
    // The stall lasts 25 ms; the audio thread never waited for it.
    assert!(
        slowest < Duration::from_millis(15),
        "slowest block {slowest:?}"
    );
    hyperion_core::Processor::release(&mut processor);
}

/// Side buses cross the process boundary: a sidechain input reaches the plugin, an auxiliary
/// output comes back, in the synchronous and the one-block mode.
/// A CLAP sidechain input crosses the sandbox: what the host feeds the auxiliary input
/// changes the output as in process. Offline, so the block deadline plays no part.
#[test]
fn a_clap_sidechain_crosses_the_sandbox() {
    use hyperion_core::{PrepareInfo, ProcessMode};
    let mut instance = sandboxed("HyperION Test CLAP Sidechain", sandbox_config());
    let layout = instance.controller.descriptor().layout.clone();
    instance
        .processor
        .prepare(&PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: ProcessMode::Offline,
            layout: layout.clone(),
        })
        .unwrap();
    assert_eq!(layout.aux_inputs().len(), 1);
    let mut rig = Rig::new(&layout);
    for key in [0.0_f32, 1.0, 0.5] {
        rig.main.view_mut().fill(1.0);
        rig.aux_in[0].view_mut().fill(key);
        assert_eq!(
            rig.run(instance.processor.as_mut(), BLOCK, &[]),
            ProcessStatus::Continue
        );
        let want = 1.0 + key * 0.25;
        assert!(rig.main.channel(0).iter().all(|&s| s == want), "key {key}");
    }
}

/// A heavy plug-in's state load that takes longer than the plain control-call timeout is
/// waited for (`slow_call_timeout`), not killed as a hang. Past the slow-call timeout it still
/// ends, which is also what every heavy call did before (one timeout for all calls).
#[test]
fn a_slow_state_load_is_waited_for_not_killed() {
    let open = |slow_call: Duration| {
        let mut config = sandbox_config();
        config.call_timeout = Duration::from_millis(300);
        config.slow_call_timeout = slow_call;
        config
            .env
            .push(("HYPERION_TEST_CLAP_SLOW_STATE_MS".into(), "1000".into()));
        sandboxed(GAIN, config)
    };

    let mut patient = open(Duration::from_secs(30));
    let state = patient.controller.save_state().unwrap();
    patient.controller.load_state(&state).unwrap();
    assert!(!patient.controller.is_crashed());
    assert_eq!(patient.controller.save_state().unwrap().data, state.data);

    let mut strict = open(Duration::from_millis(300));
    let state = strict.controller.save_state().unwrap();
    assert!(strict.controller.load_state(&state).is_err());
}

#[test]
fn side_buses_cross_the_sandbox() {
    use hyperion_plugin_host::sandbox::SandboxLatency;
    let vst3 = |name: &str, latency: SandboxLatency, all: bool| {
        let descriptor = hyperion_plugin_host::Vst3Format::new()
            .scan(&fixture("hyperion_test_vst3"))
            .unwrap()
            .into_iter()
            .find(|d| d.name == name)
            .unwrap();
        let mut sandbox = sandbox_config();
        sandbox.latency = latency;
        let mut config = config();
        config.all_output_buses = all;
        SandboxedFormat::new(PluginFormatKind::Vst3, sandbox)
            .instantiate(&descriptor, &config)
            .unwrap()
    };
    for latency in [SandboxLatency::Synchronous, SandboxLatency::OneBlock] {
        let delay =
            usize::from(latency == SandboxLatency::OneBlock) * usize::try_from(BLOCK).unwrap();
        let blocks = 1 + usize::from(latency == SandboxLatency::OneBlock);

        let mut sidechain = vst3("HyperION Test Sidechain", latency, false);
        let layout = prepare(&mut sidechain);
        assert_eq!(layout.aux_inputs().len(), 1, "{latency:?}");
        let mut rig = Rig::new(&layout);
        for _ in 0..blocks {
            rig.main.view_mut().fill(1.0);
            rig.aux_in[0].view_mut().fill(0.25);
            rig.run(sidechain.processor.as_mut(), BLOCK, &[]);
        }
        assert!(
            rig.main.channel(0).iter().all(|&s| s == 1.25),
            "{latency:?}: main + sidechain"
        );

        let mut inspector = vst3("HyperION Test Inspector", latency, true);
        let mpe = inspector.controller.mpe_profile();
        assert_eq!(
            mpe.route,
            hyperion_plugin_host::mpe::MpeRoute::Vst3Mapped,
            "the MPE profile crosses the sandbox"
        );
        assert!(
            inspector.controller.accepts_midi(),
            "MIDI input crosses the sandbox"
        );
        assert!(mpe.pitch_bend.iter().all(|&b| b) && mpe.needs_translation());
        assert!(mpe.native_tuning, "native tuning crosses the sandbox");
        let layout = prepare(&mut inspector);
        assert_eq!(layout.aux_outputs().len(), 1, "{latency:?}");
        let mut rig = Rig::new(&layout);
        rig.run(inspector.processor.as_mut(), BLOCK, &[]);
        let first = rig.aux_out[0].channel(1);
        assert!(
            first[..delay].iter().all(|&s| s == 0.0),
            "{latency:?}: delayed"
        );
        assert!(first[delay..].iter().all(|&s| s == 0.25), "{latency:?}");
        rig.run(inspector.processor.as_mut(), BLOCK, &[]);
        assert!(
            rig.aux_out[0].channel(0).iter().all(|&s| s == 0.25),
            "{latency:?}: aux output"
        );
    }
}

/// Preset files load in the sandbox process: a CLAP preset through the plugin, a `.vstpreset`
/// the same way as in process (equal to the pure conversion); a refused one leaves the state.
#[test]
fn preset_files_load_through_the_sandbox() {
    use hyperion_plugin_host::legacy::vst3_preset;
    use hyperion_plugin_host::presets;
    let dir = std::env::temp_dir().join(format!("hyp-sandbox-preset-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let clap = dir.join("Bright.hclpreset");
    std::fs::write(&clap, "gain 0.25").unwrap();
    let mut gain = sandboxed(GAIN, sandbox_config());
    let state = gain.controller.load_preset_file(&clap).unwrap();
    gain.controller.idle();
    assert_eq!(gain.controller.param_value(ParamId(P_GAIN)), 0.25);
    let mut other = in_process(GAIN);
    other.controller.load_state(&state).unwrap();
    assert_eq!(other.controller.param_value(ParamId(P_GAIN)), 0.25);

    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Gain")
        .unwrap();
    let mut vst3 = SandboxedFormat::new(PluginFormatKind::Vst3, sandbox_config())
        .instantiate(&descriptor, &config())
        .unwrap();
    vst3.controller.set_param_value(ParamId(0), 0.3).unwrap();
    let preset = presets::capture_vst3_preset(vst3.controller.as_mut()).unwrap();
    let path = dir.join("Init.vstpreset");
    std::fs::write(&path, &preset).unwrap();
    vst3.controller.set_param_value(ParamId(0), 0.9).unwrap();
    let live = vst3.controller.load_preset_file(&path).unwrap();
    assert_eq!(
        live,
        presets::vst3_preset_state(&descriptor, &preset).unwrap()
    );
    vst3.controller.idle();
    assert_eq!(vst3.controller.param_value(ParamId(0)), 0.3);

    // A component stream the plugin refuses: rejected in the sandbox, previous state kept.
    let (class, mut blob) = vst3_preset::to_state(&preset).unwrap();
    blob.component = Some(b"short".to_vec());
    std::fs::write(&path, vst3_preset::from_state(&class, &blob).unwrap()).unwrap();
    assert!(vst3.controller.load_preset_file(&path).is_err());
    let refused = vst3_preset::from_state(&class, &blob).unwrap();
    assert!(matches!(
        presets::apply_vst3_preset(vst3.controller.as_mut(), &refused),
        Err(presets::PresetError::Rejected { restored: true, .. })
    ));
    vst3.controller.idle();
    assert_eq!(vst3.controller.param_value(ParamId(0)), 0.3);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `request_reset` (user backlog C5) and `Processor::reset` reach the plugin in the sandbox
/// process: it resets before its next block, without a control call from the audio thread.
#[test]
fn reset_crosses_the_sandbox() {
    const CTX_RESETS: u32 = 1013;
    const CTX_SCALE: f64 = 1_048_576.0;
    let mut instance = sandboxed(INSPECTOR, sandbox_config());
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let resets = |rig: &Rig| rig.param_out(CTX_RESETS) * CTX_SCALE;
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    let before = resets(&rig);

    instance.controller.request_reset();
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(resets(&rig), before + 1.0, "controller request");
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(resets(&rig), before + 1.0, "only once");

    // The engine's own `reset` on the audio thread is forwarded the same way.
    hyperion_testkit::rt::assert_rt_safe(|| instance.processor.reset());
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(resets(&rig), before + 2.0, "processor reset");
    instance.processor.release();
}

/// The sandbox process remembers CLAP preset lists in the folder the application hands it
/// (`clap::PRESET_CACHE_ENV`; set automatically from `clap::set_preset_cache_folder`).
#[test]
fn sandbox_remembers_clap_preset_lists() {
    use hyperion_plugin_host::clap::PRESET_CACHE_ENV;
    use hyperion_plugin_host::legacy::ClapPresetCache;

    let folder = rig::scratch("sandbox-clap-preset-cache").join("ClapPresets");
    let _ = std::fs::remove_dir_all(&folder);
    let mut config = sandbox_config();
    config
        .env
        .push((PRESET_CACHE_ENV.into(), folder.clone().into()));
    let descriptor = find(GAIN);
    let mut gain = sandboxed(GAIN, config);
    let programs = rig::programs_when_ready(gain.controller.as_mut());
    assert_eq!(programs[..3], ["Unity", "Half", "Quiet"]);
    let remembered = ClapPresetCache::new(&folder)
        .read(&descriptor.path.to_string_lossy(), &descriptor.id)
        .unwrap();
    assert_eq!(
        remembered
            .iter()
            .map(|p| p.name.clone())
            .collect::<Vec<_>>(),
        programs
    );
}

#[test]
fn programs_are_selected_through_the_sandbox() {
    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Inspector")
        .unwrap();
    let mut instance = SandboxedFormat::new(PluginFormatKind::Vst3, sandbox_config())
        .instantiate(&descriptor, &config())
        .unwrap();
    let controller = instance.controller.as_mut();
    assert_eq!(controller.programs(), ["Init", "Bright", "Dark"]);
    assert_eq!(controller.current_program(), Some(0));
    let state = controller.set_program(1).unwrap();
    assert_eq!(
        state.format,
        PluginFormatKind::Vst3,
        "state after selection"
    );
    assert_eq!(controller.current_program(), Some(1));
    controller.idle();
    assert_eq!(
        controller.param_value(ParamId(0)),
        0.8,
        "Level of program 1"
    );
    assert!(controller.set_program(5).is_err());

    // CLAP presets (preset discovery + preset-load) are selected in the sandbox process too.
    let mut gain = sandboxed(GAIN, sandbox_config());
    let controller = gain.controller.as_mut();
    assert_eq!(
        rig::programs_when_ready(controller)[..3],
        ["Unity", "Half", "Quiet"]
    );
    assert_eq!(controller.current_program(), None);
    let state = controller.set_program(1).unwrap();
    assert_eq!(state.format, PluginFormatKind::Clap);
    controller.idle();
    assert_eq!(controller.param_value(ParamId(0)), 0.5, "Half");
    assert_eq!(controller.current_program(), Some(1));
}

/// A8 through the sandbox: automation points keep their sample offsets, a ramp over several
/// blocks arrives step by step, and what the plugin does on its own (a value inside a gesture)
/// comes back as typed host events.
#[test]
fn automation_and_gestures_cross_the_sandbox() {
    const P_VALUE: u32 = 0;
    const P_STEPS: u32 = 1;
    const ECHO: u32 = 10_000;
    let mut instance = sandboxed(INSPECTOR, sandbox_config());
    // Offline: what is checked is how events cross, not the block deadline; a realtime block
    // that misses its deadline on a loaded machine plays dry and carries no events out.
    let layout = instance.controller.descriptor().layout.clone();
    instance
        .processor
        .prepare(&hyperion_core::PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: hyperion_core::ProcessMode::Offline,
            layout: layout.clone(),
        })
        .unwrap();
    let events = recorder(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(
        instance.processor.as_mut(),
        32,
        &[
            param(3, P_VALUE, 0.1),
            param(10, P_VALUE, 0.3),
            param(20, P_STEPS, 0.35),
        ],
    );
    assert_eq!(rig.params_out(ECHO + P_VALUE), [(3, 0.1), (10, 0.3)]);
    assert_eq!(
        rig.params_out(ECHO + P_STEPS),
        [(20, 0.4)],
        "stepped: 3.5 -> 4"
    );
    assert_eq!(
        rig.params_out(P_VALUE),
        [(20, 0.4)],
        "the plugin's own move"
    );

    instance.controller.idle();
    let got = events.borrow().clone();
    let at = |e: &HostEvent| got.iter().position(|g| g == e).unwrap_or(usize::MAX);
    let begin = at(&HostEvent::GestureBegin(ParamId(P_VALUE)));
    let change = at(&HostEvent::ParamChanged(ParamId(P_VALUE), 0.4));
    let end = at(&HostEvent::GestureEnd(ParamId(P_VALUE)));
    assert!(begin < change && change < end && end < got.len(), "{got:?}");
    // The plugin reported the stepped value the host wrote back on the same parameter (4 of
    // 0..=10, not the 0.35 written): an echo of the host's write, never reported.
    assert!(!rig.params_out(P_STEPS).is_empty(), "the plugin echoed");
    assert!(
        !got.iter()
            .any(|e| matches!(e, HostEvent::ParamChanged(ParamId(P_STEPS), _))),
        "{got:?}"
    );
    // Folded for the application by the controller itself: the plugin's move inside its own
    // gesture is the editor's; the echo is not reported.
    let mut seen = Vec::new();
    instance
        .controller
        .drain_param_notices(&mut |n| seen.push(n));
    // The gesture notices bracket the move, in stream order.
    let at = |n: hyperion_plugin_host::ParamNotice| {
        seen.iter().position(|s| *s == n).unwrap_or(usize::MAX)
    };
    let begin = at(hyperion_plugin_host::ParamNotice::GestureBegin {
        id: ParamId(P_VALUE),
    });
    let change = at(hyperion_plugin_host::ParamNotice::Changed {
        id: ParamId(P_VALUE),
        value: 0.4,
        origin: hyperion_plugin_host::ParamChangeOrigin::Editor,
    });
    let end = at(hyperion_plugin_host::ParamNotice::GestureEnd {
        id: ParamId(P_VALUE),
    });
    assert!(
        begin < change && change < end && end < seen.len(),
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|n| matches!(
            n,
            hyperion_plugin_host::ParamNotice::Changed {
                id: ParamId(P_STEPS),
                ..
            }
        )),
        "{seen:?}"
    );
    assert_eq!(instance.controller.param_value(ParamId(P_VALUE)), 0.4);

    for block in 0..4u32 {
        let first = f64::from(block * 2) / 8.0;
        let second = f64::from(block * 2 + 1) / 8.0;
        rig.run(
            instance.processor.as_mut(),
            BLOCK,
            &[param(0, P_VALUE, first), param(32, P_VALUE, second)],
        );
        assert_eq!(
            rig.params_out(ECHO + P_VALUE),
            [(0, first), (32, second)],
            "block {block}"
        );
    }

    // An editor container replaces the handler and leaves a no-op on close: the notices the
    // proxy folds itself go on (drained by the plug-in pool).
    instance.controller.idle();
    instance.controller.drain_param_notices(&mut |_| {});
    instance
        .controller
        .set_host_event_handler(Box::new(|_: HostEvent| {}));
    rig.run(instance.processor.as_mut(), 32, &[param(0, P_STEPS, 0.2)]);
    instance.controller.idle();
    let mut seen = Vec::new();
    instance
        .controller
        .drain_param_notices(&mut |n| seen.push(n));
    assert!(
        seen.contains(&hyperion_plugin_host::ParamNotice::Changed {
            id: ParamId(P_VALUE),
            value: 0.2,
            origin: hyperion_plugin_host::ParamChangeOrigin::Editor,
        }),
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|n| matches!(
            n,
            hyperion_plugin_host::ParamNotice::Changed {
                id: ParamId(P_STEPS),
                ..
            }
        )),
        "{seen:?}"
    );
    assert_eq!(instance.controller.dropped_event_count(), 0);
    instance.processor.release();
}

/// A8 through the sandbox: a block with more events than the shared event area holds. The last
/// value of every parameter reaches the plugin at the start of the next block; the overflow is
/// counted.
#[test]
fn sandbox_event_overflow_keeps_the_last_values() {
    const P_VALUE: u32 = 0;
    const P_STEPS: u32 = 1;
    const ECHO: u32 = 10_000;
    let mut instance = sandboxed(INSPECTOR, sandbox_config());
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let mut events: Vec<Event> = (0..1500u32)
        .map(|i| param(i * BLOCK / 1500, P_VALUE, 0.25))
        .collect();
    events.push(param(BLOCK - 1, P_VALUE, 0.75));
    events.push(param(BLOCK - 1, P_STEPS, 0.7));
    assert_eq!(
        rig.run(instance.processor.as_mut(), BLOCK, &events),
        ProcessStatus::Continue
    );
    assert_eq!(instance.controller.dropped_event_count(), 1502 - 1024);

    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(rig.params_out(ECHO + P_VALUE), [(0, 0.75)]);
    assert_eq!(rig.params_out(ECHO + P_STEPS), [(0, 0.7)]);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(rig.params_out(ECHO + P_VALUE).is_empty(), "delivered once");
    instance.processor.release();
}

/// A8 through the sandbox: a parameter info rescan inside the sandbox refreshes the parameter
/// list the application sees and raises `HostEvent::ParamsChanged`.
#[test]
fn parameter_list_changes_cross_the_sandbox() {
    const P_VALUE: u32 = 0;
    const P_RENAME: u32 = 2;
    let mut instance = sandboxed(INSPECTOR, sandbox_config());
    let events = recorder(&mut instance);
    let name = |instance: &PluginInstance| {
        instance
            .controller
            .params()
            .iter()
            .find(|p| p.id == ParamId(P_VALUE))
            .unwrap()
            .name
            .clone()
    };
    assert_eq!(name(&instance), "Value");
    instance
        .controller
        .set_param_value(ParamId(P_RENAME), 1.0)
        .unwrap();
    assert!(wait_until(|| {
        instance.controller.idle();
        events.borrow().contains(&HostEvent::ParamsChanged)
    }));
    assert_eq!(name(&instance), "Value B");
    instance
        .controller
        .set_param_value(ParamId(P_VALUE), 0.25)
        .unwrap();
    assert_eq!(instance.controller.param_value(ParamId(P_VALUE)), 0.25);
}

/// A plug-in slow to create its classes (a cold first load): while the open lasts it shows the
/// load step it is in; an open limit shorter than the load ends it as a timeout naming the
/// plug-in and the step, not as a crash; with time enough the same plug-in opens.
#[test]
fn a_slow_open_shows_its_step_and_times_out_without_counting_as_a_crash() {
    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Sidechain")
        .unwrap();
    let slow = |open_timeout: Duration| {
        let mut sandbox = sandbox_config();
        sandbox
            .env
            .push(("HYPERION_TEST_VST3_SCAN".into(), "slow-instance".into()));
        sandbox.open_timeout = open_timeout;
        SandboxedFormat::new(PluginFormatKind::Vst3, sandbox)
    };

    let Err(error) = slow(Duration::from_millis(2500)).instantiate(&descriptor, &config()) else {
        panic!("the open outlasts its limit");
    };
    let hyperion_plugin_host::PluginError::TimedOut(message) = &error else {
        panic!("a slow open is a timeout, not {error:?}");
    };
    assert!(
        message.contains("HyperION Test Sidechain") && message.contains("component create"),
        "{message}"
    );

    let mut pending = slow(Duration::from_secs(30))
        .open_in_background(&descriptor, &config(), Box::new(|| {}))
        .unwrap();
    let mut steps = Vec::new();
    let began = Instant::now();
    let instance = loop {
        if let Some(step) = pending.progress().step
            && steps.last() != Some(&step)
        {
            steps.push(step);
        }
        if let Some(instance) = pending.try_finish() {
            break instance.unwrap();
        }
        assert!(began.elapsed() < Duration::from_secs(30), "open hung");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(
        steps.iter().any(|s| s == "component create"),
        "the slow step was visible while it lasted: {steps:?}"
    );
    assert!(!instance.controller.is_crashed());
}

/// A plug-in that crashes while its instance is made, sandboxed, opens as
/// `PluginError::Crashed` (the worker's shield catches it and the kind crosses the pipe), so the
/// mixer shows "crashed while loading" and marks it; a module that is not there stays a load
/// failure ("missing").
#[test]
fn a_crash_while_loading_in_the_sandbox_is_a_crash_and_a_missing_module_is_not() {
    use hyperion_plugin_host::PluginError;
    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Sidechain")
        .unwrap();
    let mut sandbox = sandbox_config();
    sandbox
        .env
        .push(("HYPERION_TEST_VST3_SCAN".into(), "crash-instance".into()));
    let Err(error) =
        SandboxedFormat::new(PluginFormatKind::Vst3, sandbox).instantiate(&descriptor, &config())
    else {
        panic!("the instance crashes while it is made");
    };
    assert!(
        matches!(error, PluginError::Crashed(_)),
        "a crash while loading is a crash, not {error:?}"
    );

    let mut missing = descriptor.clone();
    missing.path = missing.path.with_file_name("HyperION Not Installed.vst3");
    let Err(error) = SandboxedFormat::new(PluginFormatKind::Vst3, sandbox_config())
        .instantiate(&missing, &config())
    else {
        panic!("there is no such module");
    };
    assert!(
        !matches!(error, PluginError::Crashed(_) | PluginError::TimedOut(_)),
        "a missing module is not a crash: {error:?}"
    );
}

/// A VST3 whose main buses are inactive by default is described as an
/// audio effect with its main buses, not as a plug-in without audio, and the host activates them.
#[test]
fn main_buses_inactive_by_default_still_describe_an_audio_effect() {
    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Gain")
        .unwrap();
    let mut sandbox = sandbox_config();
    sandbox
        .env
        .push(("HYPERION_TEST_VST3_SCAN".into(), "inactive-main".into()));
    let instance = SandboxedFormat::new(PluginFormatKind::Vst3, sandbox)
        .instantiate(&descriptor, &config())
        .unwrap();
    let described = instance.controller.descriptor();
    assert_eq!(
        described.category,
        hyperion_plugin_host::PluginCategory::Effect
    );
    assert_eq!(described.layout.main_channels(), 2);
    assert_eq!(described.layout.inputs.len(), 1);
    assert!(!described.layout.outputs[0].active_by_default);
}

/// Every output bus a plug-in declares is listed, inactive auxiliary buses too, in process and
/// sandboxed, without enabling every bus: the multi-output slot menu names them before
/// multi-output is switched on.
#[test]
fn output_buses_list_inactive_aux_outputs_in_process_and_sandboxed() {
    use hyperion_core::{BusInfo, ChannelLayout};
    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Multi Out")
        .unwrap();
    let off = |bus: BusInfo| BusInfo {
        active_by_default: false,
        ..bus
    };
    let expected = vec![
        BusInfo::main("Output", ChannelLayout::Stereo),
        off(BusInfo::aux("Aux 1", ChannelLayout::Stereo)),
        off(BusInfo::aux("Aux 2", ChannelLayout::Mono)),
    ];
    let in_process = hyperion_plugin_host::Vst3Format::new()
        .instantiate(&descriptor, &config())
        .unwrap();
    assert_eq!(
        in_process.controller.descriptor().layout.outputs.len(),
        1,
        "only the main bus is active"
    );
    assert_eq!(in_process.controller.output_buses(), expected);
    let sandboxed = SandboxedFormat::new(PluginFormatKind::Vst3, sandbox_config())
        .instantiate(&descriptor, &config())
        .unwrap();
    assert_eq!(sandboxed.controller.output_buses(), expected);
}

/// A plug-in that prints on the C runtime's standard output while it loads (some shell plug-ins)
/// does not corrupt the control protocol: the sandbox opens it.
#[test]
fn plug_in_output_on_c_stdout_does_not_break_the_sandbox() {
    let descriptor = hyperion_plugin_host::Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Gain")
        .unwrap();
    let mut sandbox = sandbox_config();
    sandbox
        .env
        .push(("HYPERION_TEST_VST3_SCAN".into(), "print-stdout".into()));
    let instance = SandboxedFormat::new(PluginFormatKind::Vst3, sandbox)
        .instantiate(&descriptor, &config())
        .unwrap();
    assert!(!instance.controller.is_crashed());
    assert_eq!(instance.controller.descriptor().name, "HyperION Test Gain");
}
