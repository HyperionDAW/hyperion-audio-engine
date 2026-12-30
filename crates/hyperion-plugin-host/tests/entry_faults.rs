//! Faults in module entry and exit code and while an instance is made, in process: the crash
//! shield contains them, and a fault it cannot contain leaves the "crashed in <plug-in>" marker
//! for the next start. Also plug-ins that report counts, values, latencies or bus layouts that
//! cannot be right. Each case runs in a child process of this test binary (the switches are
//! environment variables of the fixtures, and a contained fault leaves the module in an unknown
//! state for the rest of the process).
#![cfg(windows)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::float_cmp,
    reason = "test code: failures are assertions, a failed child's output is shown, exact values"
)]

hyperion_testkit::install_rt_guard!();

#[path = "common/rig.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod rig;

use std::path::{Path, PathBuf};

use hyperion_core::{BusInfo, BusLayout, ChannelLayout, ParamId, PrepareInfo, ProcessMode};
use hyperion_plugin_host::hosting::SandboxRule;
use hyperion_plugin_host::vst3::Vst3Module;
use hyperion_plugin_host::{
    ClapFormat, HostEvent, InstantiateConfig, PluginDescriptor, PluginError, PluginFormat,
    PluginFormatKind, PluginInstance, Vst3Format, crash_marker,
};
use rig::{BLOCK, RATE, Rig, fixture};

/// Names the case a child process runs ([`case_child`]).
const CASE_ENV: &str = "HYPERION_TEST_ENTRY_FAULT_CASE";
/// The marker folder of a child process.
const MARKER_ENV: &str = "HYPERION_TEST_ENTRY_FAULT_MARKER";
/// Where the VST3 fixture faults in the case `vst3-create`: the child sets the fixture's switch
/// itself, after it scanned the module.
const CREATE_POINT_ENV: &str = "HYPERION_TEST_ENTRY_FAULT_POINT";
/// Calls the host makes while it creates a VST3 instance: where the fixture faults, the class
/// that gets there and the step the error names.
const CREATE_POINTS: [(&str, &str, &str); 7] = [
    (
        "controller-class-id",
        "HyperION Test Latency",
        "creating the edit controller",
    ),
    (
        "set-handler",
        "HyperION Test Gain",
        "IEditController::setComponentHandler",
    ),
    (
        "component-get-state",
        "HyperION Test Gain",
        "handing the state to the controller",
    ),
    (
        "midi-map",
        "HyperION Test Inspector",
        "reading the MIDI map",
    ),
    ("bus-count", "HyperION Test Gain", "reading the buses"),
    (
        "arrangements",
        "HyperION Test Gain",
        "setting the bus layout",
    ),
    (
        "parameter-count",
        "HyperION Test Gain",
        "reading the parameters",
    ),
];

fn vst3_module() -> PathBuf {
    fixture("hyperion_test_vst3")
}

fn marker_folder(case: &str) -> PathBuf {
    let dir = rig::scratch("entry_faults").join(case);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `case` in a child process with the fixture switch `(name, value)`; its exit code.
fn run_child(case: &str, switch: (&str, &str), marker: &Path) -> Option<i32> {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "case_child", "--nocapture", "--test-threads=1"])
        .env(CASE_ENV, case)
        .env(MARKER_ENV, marker)
        .env(switch.0, switch.1)
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!(
            "child {case}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    out.status.code()
}

fn find(format: &dyn PluginFormat, module: &str, name: &str) -> PluginDescriptor {
    format
        .scan(&fixture(module))
        .unwrap()
        .into_iter()
        .find(|d| d.name == name)
        .unwrap()
}

fn vst3(name: &str) -> PluginInstance {
    let format = Vst3Format::new();
    format
        .instantiate(
            &find(&format, "hyperion_test_vst3", name),
            &InstantiateConfig::new(RATE, BLOCK),
        )
        .unwrap()
}

fn clap(name: &str) -> PluginInstance {
    let format = ClapFormat::new();
    format
        .instantiate(
            &find(&format, "hyperion_test_clap", name),
            &InstantiateConfig::new(RATE, BLOCK),
        )
        .unwrap()
}

/// The child's part of [`a_fault_while_a_vst3_instance_is_made_is_contained`].
fn faults_while_created() {
    let point = std::env::var(CREATE_POINT_ENV).unwrap();
    let (_, name, step) = CREATE_POINTS.iter().find(|(p, ..)| *p == point).unwrap();
    let format = Vst3Format::new();
    let descriptor = find(&format, "hyperion_test_vst3", name);
    // SAFETY: the only test of this process; no other thread reads the environment.
    unsafe { std::env::set_var("HYPERION_TEST_VST3_FAULT", &point) };
    match format.instantiate(&descriptor, &InstantiateConfig::new(RATE, BLOCK)) {
        Err(PluginError::Crashed(message)) => {
            assert!(
                message.contains(name) && message.ends_with(step),
                "{message}"
            );
        }
        Err(other) => panic!("{point}: {other}"),
        Ok(_) => panic!("{point}: created"),
    }
    // SAFETY: as above.
    unsafe { std::env::remove_var("HYPERION_TEST_VST3_FAULT") };
    // The process goes on with other instances.
    let mut next = vst3("HyperION Test Gain");
    rig::prepare(&mut next);
    assert!(!next.controller.is_crashed());
}

/// The child's part of [`a_vst3_plugin_with_garbage_counts_opens`].
fn garbage_vst3_counts() {
    let instance = vst3("HyperION Test Inspector");
    let described = &instance.controller.descriptor().layout;
    assert!(described.inputs.len() <= 1024 && described.outputs.len() <= 1024);
    assert!(instance.controller.output_buses().len() <= 1024);
    // The parameters that are there are read; the others do not answer.
    let params = instance.controller.params();
    assert!(params.iter().any(|p| p.name == "Level"));
    assert!(params.len() < 100, "{}", params.len());
    assert_eq!(instance.controller.programs().len(), 1 << 17);
}

/// The child's part of [`vst3_values_that_are_no_numbers_stay_out`].
fn garbage_vst3_values() {
    let mut instance = vst3("HyperION Test Inspector");
    for param in instance.controller.params() {
        let value = instance.controller.param_value(param.id);
        let expected = if param.id == ParamId(0) { 0.0 } else { 1.0 };
        assert_eq!(value, expected, "{}", param.name);
        assert_eq!(param.default_normalized, 0.0, "{}", param.name);
    }
    // The plug-in still reports no number for it: the last known value.
    instance
        .controller
        .set_param_value(ParamId(0), 0.3)
        .unwrap();
    assert_eq!(instance.controller.param_value(ParamId(0)), 0.3);

    // An edit that is no number (then a real one) from the plug-in.
    let events = rig::recorder(&mut instance);
    instance
        .controller
        .set_param_value(ParamId(8), 0.7)
        .unwrap();
    instance.controller.idle();
    let levels: Vec<f64> = events
        .borrow()
        .iter()
        .filter_map(|e| match e {
            HostEvent::ParamChanged(ParamId(0), value) => Some(*value),
            _ => None,
        })
        .collect();
    assert_eq!(levels, [0.7]);

    // Points the plug-in writes while it processes.
    let layout = rig::prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(&mut *instance.processor, BLOCK, &[]);
    assert_eq!(rig.params_out(2000), []);
    // Numbers outside the normalized range go on as the plug-in reported them.
    assert_eq!(rig.params_out(2001), [(0, -3.0)]);
    assert_eq!(rig.params_out(2002), [(0, 7.0)]);
}

/// The child's part of [`a_refused_layout_leaves_host_and_plugin_with_the_same_channels`].
fn refused_layouts() {
    let mut instance = vst3("HyperION Test Gain");
    instance
        .controller
        .set_param_value(ParamId(0), 0.5)
        .unwrap();
    let layout = instance.controller.descriptor().layout.clone();
    assert_eq!(layout, BusLayout::stereo_effect());
    let info = |layout: &BusLayout| PrepareInfo {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        layout: layout.clone(),
    };
    let half_on_both_channels = |instance: &mut PluginInstance, what: &str| {
        let mut rig = Rig::new(&layout);
        // The gain takes one block to arrive.
        for _ in 0..2 {
            for c in 0..2 {
                rig.main.channel_mut(c).fill(0.8);
            }
            rig.run(&mut *instance.processor, BLOCK, &[]);
        }
        for c in 0..2 {
            assert!(
                rig.main.channel(c).iter().all(|s| (s - 0.4).abs() < 1e-6),
                "{what}, channel {c}: {:?}",
                &rig.main.channel(c)[..4]
            );
        }
    };
    instance.processor.prepare(&info(&layout)).unwrap();
    half_on_both_channels(&mut instance, "opened");

    // The plug-in refuses mono and keeps it all the same.
    let mono = BusLayout {
        inputs: vec![BusInfo::main("Input", ChannelLayout::Mono)],
        outputs: vec![BusInfo::main("Output", ChannelLayout::Mono)],
    };
    assert!(instance.processor.prepare(&info(&mono)).is_err());
    instance.processor.prepare(&info(&layout)).unwrap();
    half_on_both_channels(&mut instance, "after a refused layout");
}

/// The child's part of [`a_vst3_plugin_that_gives_no_state_keeps_the_last_one`].
fn no_state() {
    let mut instance = vst3("HyperION Test Gain");
    instance
        .controller
        .set_param_value(ParamId(0), 0.25)
        .unwrap();
    let good = instance.controller.save_state().unwrap();
    // SAFETY: the only test of this process; no other thread reads the environment.
    unsafe { std::env::set_var("HYPERION_TEST_VST3_ODD", "no-state") };
    // The caller learns of it and keeps the settings it has.
    assert!(matches!(
        instance.controller.save_state(),
        Err(PluginError::Rejected(_))
    ));
    // The same after the settings came from a project.
    let mut opened = vst3("HyperION Test Gain");
    // A plug-in that never gave one is saved as before.
    opened.controller.save_state().unwrap();
    opened.controller.load_state(&good).unwrap();
    assert!(opened.controller.save_state().is_err());
    // SAFETY: as above.
    unsafe { std::env::remove_var("HYPERION_TEST_VST3_ODD") };
    assert_eq!(opened.controller.save_state().unwrap(), good);
}

/// The child's part of [`clap_values_that_are_no_numbers_stay_out`].
fn garbage_clap_values() {
    let instance = clap("HyperION Test CLAP Gain");
    for param in instance.controller.params() {
        assert_eq!(
            instance.controller.param_value(param.id),
            param.default_normalized,
            "{}",
            param.name
        );
    }
    let mut instance = clap("HyperION Test CLAP Inspector");
    let layout = rig::prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(&mut *instance.processor, BLOCK, &[]);
    let points: Vec<f64> = rig
        .events_out
        .as_slice()
        .iter()
        .filter_map(|e| match e.body {
            hyperion_core::EventBody::Param { value, .. } => Some(value),
            _ => None,
        })
        .collect();
    assert!(!points.is_empty());
    assert!(points.iter().all(|v| (0.0..=1.0).contains(v)), "{points:?}");
}

/// The child's part. Does nothing in a normal test run.
#[test]
fn case_child() {
    let Some(case) = std::env::var_os(CASE_ENV) else {
        return;
    };
    let marker = PathBuf::from(std::env::var_os(MARKER_ENV).unwrap());
    crash_marker::set_folder(Some(marker.clone()));
    let crashed = |result: Result<Vst3Module, PluginError>, what: &str| match result {
        Err(PluginError::Crashed(message)) => {
            assert!(message.contains(what), "{message}");
        }
        other => panic!("expected a contained fault in {what}: {other:?}"),
    };
    match case.to_str().unwrap() {
        "vst3-init" => crashed(Vst3Module::load(&vst3_module()), "InitDll"),
        "vst3-factory" => crashed(Vst3Module::load(&vst3_module()), "GetPluginFactory"),
        // Faults while the module ends: the drop returns.
        "vst3-exit" | "vst3-release" | "vst3-abort-exit" => {
            drop(Vst3Module::load(&vst3_module()).unwrap());
        }
        "clap-deinit" => {
            let descriptor = ClapFormat::new()
                .scan(&fixture("hyperion_test_clap"))
                .unwrap()
                .into_iter()
                .find(|d| d.name == "HyperION Test CLAP Gain")
                .unwrap();
            let instance = ClapFormat::new()
                .instantiate(&descriptor, &InstantiateConfig::new(RATE, BLOCK))
                .unwrap();
            drop(instance);
            assert_eq!(hyperion_plugin_host::clap::release_session_entries(), 1);
        }
        // A module still in use when the session lets go cannot end: it is counted.
        "vst3-in-use" => {
            use hyperion_plugin_host::vst3::module::release_session_modules;
            let format = hyperion_plugin_host::Vst3Format::new();
            let gain = format
                .scan(&vst3_module())
                .unwrap()
                .into_iter()
                .next()
                .unwrap();
            let instance = format
                .instantiate(&gain, &InstantiateConfig::new(RATE, BLOCK))
                .unwrap();
            assert_eq!(release_session_modules(), 1, "the instance holds it");
            drop(instance);
            drop(format);
            assert_eq!(release_session_modules(), 0, "nothing kept any more");
        }
        "vst3-create" => faults_while_created(),
        "vst3-scan" => match Vst3Format::new().scan(&vst3_module()) {
            Err(PluginError::Crashed(message)) => {
                assert!(message.ends_with("reading the buses"), "{message}");
            }
            other => panic!("expected a contained fault: {other:?}"),
        },
        "clap-list" => match ClapFormat::new().scan(&fixture("hyperion_test_clap")) {
            Err(PluginError::Crashed(message)) => {
                assert!(message.contains("hyperion_test_clap"), "{message}");
            }
            other => panic!("expected a contained fault: {other:?}"),
        },
        "vst3-counts" => garbage_vst3_counts(),
        "vst3-values" => garbage_vst3_values(),
        "vst3-latency" => {
            // A VST3 plug-in is asked for its latency once it is active.
            let mut instance = vst3("HyperION Test Gain");
            rig::prepare(&mut instance);
            assert_eq!(instance.controller.latency_frames(), 1 << 22);
        }
        "vst3-refused-layout" => refused_layouts(),
        "vst3-no-state" => no_state(),
        "clap-counts" => {
            let instance = clap("HyperION Test CLAP Gain");
            let params = instance.controller.params().len();
            assert!((1..100).contains(&params), "{params}");
        }
        "clap-values" => garbage_clap_values(),
        other => panic!("unknown case {other}"),
    }
    // Every call returned: nothing is left on the marker.
    assert!(
        !marker.join(crash_marker::CRASH_MARKER_FILE).exists(),
        "marker left"
    );
}

/// `InitDll` and `GetPluginFactory` faulting: the load fails as a crash, the process lives on.
#[test]
fn a_fault_while_a_vst3_module_loads_is_contained() {
    for (case, point) in [("vst3-init", "init"), ("vst3-factory", "factory")] {
        let marker = marker_folder(case);
        assert_eq!(
            run_child(case, ("HYPERION_TEST_VST3_FAULT", point), &marker),
            Some(0),
            "{case}"
        );
    }
}

/// `ExitDll` and the release of the last factory reference faulting: the module stays loaded
/// and the process lives on.
#[test]
fn a_fault_while_a_vst3_module_ends_is_contained() {
    for (case, point) in [("vst3-exit", "exit"), ("vst3-release", "release")] {
        let marker = marker_folder(case);
        assert_eq!(
            run_child(case, ("HYPERION_TEST_VST3_FAULT", point), &marker),
            Some(0),
            "{case}"
        );
    }
}

/// A CLAP module kept for the session faults in `deinit` at shutdown: contained.
#[test]
fn a_fault_in_clap_deinit_is_contained() {
    let marker = marker_folder("clap-deinit");
    assert_eq!(
        run_child(
            "clap-deinit",
            ("HYPERION_TEST_CLAP_FAULT", "deinit"),
            &marker
        ),
        Some(0)
    );
}

/// Every call the host makes while it creates a VST3 instance runs in the crash shield: the
/// creation fails as a crash that names the step, and the process goes on.
#[test]
fn a_fault_while_a_vst3_instance_is_made_is_contained() {
    for (point, ..) in CREATE_POINTS {
        let marker = marker_folder(&format!("vst3-create-{point}"));
        assert_eq!(
            run_child("vst3-create", (CREATE_POINT_ENV, point), &marker),
            Some(0),
            "{point}"
        );
    }
}

/// A scan in this process reads a plug-in's buses and a CLAP module's plug-in list in the
/// crash shield too.
#[test]
fn a_fault_while_a_module_is_described_is_contained() {
    for (case, switch) in [
        ("vst3-scan", ("HYPERION_TEST_VST3_FAULT", "bus-count")),
        ("clap-list", ("HYPERION_TEST_CLAP_FAULT", "list")),
    ] {
        let marker = marker_folder(case);
        assert_eq!(run_child(case, switch, &marker), Some(0), "{case}");
    }
}

/// Runs `case` with a fixture that reports what `switch` names.
fn assert_reported(case: &str, switch: (&str, &str)) {
    let marker = marker_folder(case);
    assert_eq!(run_child(case, switch, &marker), Some(0), "{case}");
}

/// Thousands of buses, two thousand million parameters, 200 000 programs: the host reads up to
/// its limits and opens the plug-in.
#[test]
fn a_vst3_plugin_with_garbage_counts_opens() {
    assert_reported("vst3-counts", ("HYPERION_TEST_VST3_ODD", "counts"));
}

/// Parameter values, defaults, edits and output points that are no numbers or out of range.
#[test]
fn vst3_values_that_are_no_numbers_stay_out() {
    assert_reported("vst3-values", ("HYPERION_TEST_VST3_ODD", "values"));
}

/// The engine sizes its delay compensation from the latency: it has a limit.
#[test]
fn a_garbage_vst3_latency_is_limited() {
    assert_reported("vst3-latency", ("HYPERION_TEST_VST3_ODD", "latency"));
}

/// A plug-in that refuses a layout but keeps it processes with the host's channels again.
#[test]
fn a_refused_layout_leaves_host_and_plugin_with_the_same_channels() {
    assert_reported(
        "vst3-refused-layout",
        ("HYPERION_TEST_VST3_ODD", "refuse-layout"),
    );
}

/// A plug-in that gave its state before and refuses now does not replace the good settings.
#[test]
fn a_vst3_plugin_that_gives_no_state_keeps_the_last_one() {
    assert_reported("vst3-no-state", ("HYPERION_TEST_VST3_ODD", ""));
}

#[test]
fn a_clap_plugin_with_a_garbage_parameter_count_opens() {
    assert_reported("clap-counts", ("HYPERION_TEST_CLAP_ODD", "counts"));
}

#[test]
fn clap_values_that_are_no_numbers_stay_out() {
    assert_reported("clap-values", ("HYPERION_TEST_CLAP_ODD", "values"));
}

/// The application learns which modules could not end at shutdown (so it can end the process
/// without their teardown).
#[test]
fn a_module_still_in_use_at_shutdown_is_counted() {
    let marker = marker_folder("vst3-in-use");
    assert_eq!(
        run_child("vst3-in-use", ("HYPERION_TEST_VST3_FAULT", ""), &marker),
        Some(0)
    );
}

/// A module that ends the process from its exit function (`abort`: nothing can contain it): the
/// marker the next start reads names the module.
#[test]
fn an_uncontained_fault_leaves_the_marker_naming_the_module() {
    let marker = marker_folder("vst3-abort-exit");
    let code = run_child(
        "vst3-abort-exit",
        ("HYPERION_TEST_VST3_SCAN", "crash-exit"),
        &marker,
    );
    assert_ne!(code, Some(0), "the process ended in the exit function");
    let found = crash_marker::take_previous(&marker);
    assert_eq!(
        found,
        vec![SandboxRule {
            format: PluginFormatKind::Vst3,
            path: vst3_module().to_string_lossy().into_owned(),
            name: String::new(),
        }]
    );
    assert!(crash_marker::take_previous(&marker).is_empty(), "read once");
}
