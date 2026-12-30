//! Several instances of the same plug-in at once (two FX slots of one track, several tracks,
//! instruments on several lanes): in process, sandboxed, and one of each. A parameter, a state
//! load, a bypass or a dead sandbox of one instance never changes another. Only our own fixture
//! plug-ins are loaded, except in the ignored test at the end.
#![cfg(all(windows, feature = "sandbox"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    reason = "test code: exact expected values and small sizes"
)]

hyperion_testkit::install_rt_guard!();

#[path = "common/rig.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod rig;

use std::path::PathBuf;
use std::time::Duration;

use hyperion_core::{ParamFlags, ParamId, ProcessStatus};
use hyperion_plugin_host::sandbox::{MissPolicy, SandboxConfig, SandboxedFormat};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginDescriptor, PluginError, PluginFormat, PluginFormatKind,
    PluginInstance, Vst3Format,
};
use rig::{BLOCK, RATE, Rig, copy_fresh, fixture, scratch};

/// Prepares the processor with the instance's own layout, offline. What these tests check is
/// that instances stay apart, not the block deadline: a realtime sandboxed block that misses
/// its deadline on a loaded machine falls back to the dry input and reads as a changed output
/// (seen under load: the sibling's block came back as the 0.5 input instead of 0.125).
/// Offline blocks wait for the worker, and still stop at once when it dies.
fn prepare(instance: &mut PluginInstance) -> hyperion_core::BusLayout {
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
    layout
}

/// Gain parameter of both gain fixtures.
const P_GAIN: u32 = 0;

#[derive(Clone, Copy, Debug)]
enum Host {
    InProcess,
    Sandboxed,
}

/// A fixture plug-in in one format.
#[derive(Clone, Copy, Debug)]
enum Plugin {
    ClapGain,
    Vst3Gain,
}

fn worker() -> PathBuf {
    rig::examples::executable("sandbox_worker")
}

fn sandbox_config() -> SandboxConfig {
    let mut config = SandboxConfig::new(worker());
    // Generous on a loaded test machine.
    config.deadline_fraction = 50.0;
    config.miss_policy = MissPolicy::DryForEffects;
    config
}

/// The VST3 fixture in the bundle layout `Name.vst3/Contents/x86_64-win/Name.vst3`.
fn vst3_bundle() -> PathBuf {
    let bundle = scratch("sandbox_multi").join("HyperionTest.vst3");
    let dir = bundle
        .join("Contents")
        .join(if cfg!(target_arch = "aarch64") {
            "arm64-win"
        } else {
            "x86_64-win"
        });
    std::fs::create_dir_all(&dir).unwrap();
    copy_fresh(
        &fixture("hyperion_test_vst3"),
        &dir.join("HyperionTest.vst3"),
    );
    bundle
}

fn descriptor(plugin: Plugin) -> PluginDescriptor {
    let (list, name) = match plugin {
        Plugin::ClapGain => (
            ClapFormat::new()
                .scan(&fixture("hyperion_test_clap"))
                .unwrap(),
            "HyperION Test CLAP Gain",
        ),
        Plugin::Vst3Gain => (
            Vst3Format::new().scan(&vst3_bundle()).unwrap(),
            "HyperION Test Gain",
        ),
    };
    list.into_iter().find(|d| d.name == name).unwrap()
}

fn instantiate(plugin: Plugin, host: Host) -> PluginInstance {
    let descriptor = descriptor(plugin);
    let config = InstantiateConfig::new(RATE, BLOCK);
    match (plugin, host) {
        (Plugin::ClapGain, Host::InProcess) => ClapFormat::new().instantiate(&descriptor, &config),
        (Plugin::Vst3Gain, Host::InProcess) => Vst3Format::new().instantiate(&descriptor, &config),
        (Plugin::ClapGain, Host::Sandboxed) => {
            SandboxedFormat::new(PluginFormatKind::Clap, sandbox_config())
                .instantiate(&descriptor, &config)
        }
        (Plugin::Vst3Gain, Host::Sandboxed) => {
            SandboxedFormat::new(PluginFormatKind::Vst3, sandbox_config())
                .instantiate(&descriptor, &config)
        }
    }
    .unwrap()
}

/// One prepared instance and its block rig.
struct Slot {
    instance: PluginInstance,
    rig: Rig,
}

impl Slot {
    fn new(plugin: Plugin, host: Host) -> Self {
        let mut instance = instantiate(plugin, host);
        let layout = prepare(&mut instance);
        Self {
            instance,
            rig: Rig::new(&layout),
        }
    }

    /// Runs a few blocks of a constant input (host edits reach the processor on the way) and
    /// returns the last block's first channel.
    fn output(&mut self) -> Vec<f32> {
        for _ in 0..8 {
            self.rig.main.view_mut().fill(0.5);
            assert_eq!(
                self.rig.run(self.instance.processor.as_mut(), BLOCK, &[]),
                ProcessStatus::Continue
            );
            self.instance.controller.idle();
        }
        self.rig.main.channel(0).to_vec()
    }

    fn gain(&self) -> f64 {
        self.instance.controller.param_value(ParamId(P_GAIN))
    }

    fn set_gain(&mut self, value: f64) {
        self.instance
            .controller
            .set_param_value(ParamId(P_GAIN), value)
            .unwrap();
    }

    fn bypass_param(&self) -> Option<ParamId> {
        self.instance
            .controller
            .params()
            .iter()
            .find(|p| p.flags.contains(ParamFlags::BYPASS))
            .map(|p| p.id)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.instance.processor.release();
    }
}

const PAIRS: [(Host, Host); 3] = [
    (Host::InProcess, Host::InProcess),
    (Host::Sandboxed, Host::Sandboxed),
    (Host::InProcess, Host::Sandboxed),
];

/// Parameters, a state load and the bypass of one instance leave the other one as it was.
fn instances_stay_independent(plugin: Plugin) {
    for (host_a, host_b) in PAIRS {
        let case = format!("{plugin:?} {host_a:?}+{host_b:?}");
        let mut a = Slot::new(plugin, host_a);
        let mut b = Slot::new(plugin, host_b);
        a.set_gain(0.25);
        b.set_gain(0.75);
        assert_eq!(a.gain(), 0.25, "{case}");
        assert_eq!(b.gain(), 0.75, "{case}");
        let a_out = a.output();
        let b_out = b.output();
        assert_ne!(a_out, b_out, "{case}: each plays its own gain");

        // The other instance changes in every way: A's value, output and state stay.
        let a_state = a.instance.controller.save_state().unwrap();
        b.set_gain(0.1);
        b.instance.controller.load_state(&a_state).unwrap();
        assert_eq!(b.gain(), 0.25, "{case}: B took A's state");
        b.set_gain(0.9);
        match b.instance.controller.set_bypassed(true) {
            Ok(()) | Err(PluginError::Unsupported) => {}
            Err(e) => panic!("{case}: bypass {e}"),
        }
        b.output();
        assert_eq!(a.gain(), 0.25, "{case}: A's value");
        assert_eq!(a.output(), a_out, "{case}: A's output");
        if let Some(bypass) = a.bypass_param() {
            assert_eq!(
                a.instance.controller.param_value(bypass),
                0.0,
                "{case}: A not bypassed"
            );
            assert_eq!(b.instance.controller.param_value(bypass), 1.0, "{case}");
        }
        assert_eq!(
            a.instance.controller.save_state().unwrap().data,
            a_state.data,
            "{case}: A's state"
        );

        // A state taken from A and loaded into B is B's own: editing A afterwards does not
        // reach B.
        let b_state = b.instance.controller.save_state().unwrap();
        a.set_gain(0.6);
        a.output();
        assert_eq!(b.gain(), 0.9, "{case}: B's value");
        assert_eq!(
            b.instance.controller.save_state().unwrap().data,
            b_state.data,
            "{case}: B's state"
        );
    }
}

#[test]
fn clap_instances_of_one_plugin_stay_independent() {
    instances_stay_independent(Plugin::ClapGain);
}

#[test]
fn vst3_instances_of_one_plugin_stay_independent() {
    instances_stay_independent(Plugin::Vst3Gain);
}

/// One sandbox of a plug-in dies (killed from outside, as a crash would end it): the other
/// instances of the same plug-in, sandboxed and in process, play on unchanged.
fn a_dead_sandbox_leaves_its_siblings(plugin: Plugin) {
    let mut dead = Slot::new(plugin, Host::Sandboxed);
    let mut sandboxed = Slot::new(plugin, Host::Sandboxed);
    let mut in_process = Slot::new(plugin, Host::InProcess);
    for slot in [&mut dead, &mut sandboxed, &mut in_process] {
        slot.set_gain(0.25);
    }
    let reference = in_process.output();
    assert_eq!(sandboxed.output(), reference, "{plugin:?}");
    dead.output();

    dead.instance.controller.poison();
    let start = std::time::Instant::now();
    while !dead.instance.controller.is_crashed() && start.elapsed() < Duration::from_secs(10) {
        dead.rig.main.view_mut().fill(0.5);
        dead.rig.run(dead.instance.processor.as_mut(), BLOCK, &[]);
        dead.instance.controller.idle();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(dead.instance.controller.is_crashed(), "{plugin:?}");

    for slot in [&mut sandboxed, &mut in_process] {
        assert!(!slot.instance.controller.is_crashed(), "{plugin:?}");
        assert_eq!(slot.output(), reference, "{plugin:?}");
        slot.set_gain(0.5);
        assert_eq!(slot.gain(), 0.5, "{plugin:?}");
    }
}

#[test]
fn a_dead_clap_sandbox_leaves_its_siblings() {
    a_dead_sandbox_leaves_its_siblings(Plugin::ClapGain);
}

#[test]
fn a_dead_vst3_sandbox_leaves_its_siblings() {
    a_dead_sandbox_leaves_its_siblings(Plugin::Vst3Gain);
}

/// Installed VST3 plug-ins checked by [`installed_instances_stay_independent`]
/// (`HYPERION_TEST_INSTALLED_VST3`, paths separated by `;`, replaces the list).
const INSTALLED: &[&str] = &[
    r"C:\Program Files\Common Files\VST3\FabFilter\FabFilter Pro-Q 3.vst3",
    r"C:\Program Files\Common Files\VST3\u-he\Hive.vst3",
    r"C:\Program Files\Common Files\VST3\kiloHearts\kHs Chorus.vst3",
    r"C:\Program Files\Common Files\VST3\ValhallaDSP\ValhallaSupermassive.vst3",
    r"C:\Program Files\Common Files\VST3\ValhallaDSP\ValhallaDelay.vst3",
];

fn installed() -> Vec<PathBuf> {
    match std::env::var("HYPERION_TEST_INSTALLED_VST3") {
        Ok(list) => list
            .split(';')
            .filter(|p| !p.trim().is_empty())
            .map(|p| PathBuf::from(p.trim()))
            .collect(),
        Err(_) => INSTALLED.iter().map(PathBuf::from).collect(),
    }
}

/// Runs a few blocks so host edits reach the component.
fn settle(slot: &mut Slot) {
    for _ in 0..8 {
        slot.rig.main.view_mut().fill(0.0);
        slot.rig.run(slot.instance.processor.as_mut(), BLOCK, &[]);
        slot.instance.controller.idle();
    }
}

/// Two instances of each installed plug-in (in process twice, sandboxed twice, one of each): a
/// parameter, a state load and the bypass of one leave the other as it was, and a dead sandbox
/// leaves its sibling running. Prints one line per plug-in and case; fails at the end.
#[test]
#[ignore = "loads third-party plug-ins installed on this machine"]
fn installed_instances_stay_independent() {
    use hyperion_core::{ParamInfo, ParamRange};
    let format = Vst3Format::new();
    let mut failures = Vec::new();
    for path in installed() {
        if !path.exists() {
            println!("skipped (not installed): {}", path.display());
            continue;
        }
        let Some(descriptor) = format.scan(&path).ok().and_then(|l| l.into_iter().next()) else {
            failures.push(format!("{}: scan found no class", path.display()));
            continue;
        };
        let name = format!("{} {} (VST3)", descriptor.name, descriptor.version);
        let open = |host: Host| -> Slot {
            let config = InstantiateConfig::new(RATE, BLOCK);
            let mut instance = match host {
                Host::InProcess => format.instantiate(&descriptor, &config),
                Host::Sandboxed => SandboxedFormat::new(PluginFormatKind::Vst3, sandbox_config())
                    .instantiate(&descriptor, &config),
            }
            .unwrap();
            let layout = prepare(&mut instance);
            let mut slot = Slot {
                instance,
                rig: Rig::new(&layout),
            };
            settle(&mut slot);
            slot
        };
        for (host_a, host_b) in PAIRS {
            let case = format!("{name} {host_a:?}+{host_b:?}");
            let mut a = open(host_a);
            let mut b = open(host_b);
            let plain = |p: &&ParamInfo| {
                p.flags.contains(ParamFlags::AUTOMATABLE)
                    && ![
                        ParamFlags::BYPASS,
                        ParamFlags::PROGRAM_CHANGE,
                        ParamFlags::READ_ONLY,
                        ParamFlags::LIST,
                    ]
                    .into_iter()
                    .any(|f| p.flags.contains(f))
                    && matches!(p.range, ParamRange::Linear { .. })
            };
            let Some(param) = a.instance.controller.params().iter().find(plain).cloned() else {
                failures.push(format!("{case}: no continuous parameter"));
                continue;
            };
            let id = param.id;
            let default = b.instance.controller.param_value(id);
            let target = if param.default_normalized < 0.5 {
                0.75
            } else {
                0.25
            };
            a.instance.controller.set_param_value(id, target).unwrap();
            settle(&mut a);
            settle(&mut b);
            let moved = a.instance.controller.param_value(id);
            let mut bad = Vec::new();
            if (b.instance.controller.param_value(id) - default).abs() > 1e-6 {
                bad.push("B followed A's parameter");
            }
            let state = a.instance.controller.save_state().unwrap();
            b.instance.controller.load_state(&state).unwrap();
            settle(&mut b);
            if (b.instance.controller.param_value(id) - moved).abs() > 1e-3 {
                bad.push("B did not take A's state");
            }
            a.instance
                .controller
                .set_param_value(id, param.default_normalized)
                .unwrap();
            let _ = a.instance.controller.set_bypassed(true);
            settle(&mut a);
            settle(&mut b);
            if (b.instance.controller.param_value(id) - moved).abs() > 1e-3 {
                bad.push("B followed A after the state load");
            }
            if let Some(bypass) = b.bypass_param()
                && b.instance.controller.param_value(bypass) > 0.5
            {
                bad.push("B followed A's bypass");
            }
            if descriptor.category == hyperion_plugin_host::PluginCategory::Instrument {
                // A note on A's lane: B stays silent.
                let _ = a.instance.controller.set_bypassed(false);
                let note = |on: bool| {
                    hyperion_core::Event::new(
                        0,
                        if on {
                            hyperion_core::EventBody::NoteOn {
                                channel: 0,
                                key: 60,
                                velocity: 0.9,
                                note_id: 1,
                                tuning: 0.0,
                            }
                        } else {
                            hyperion_core::EventBody::NoteOff {
                                channel: 0,
                                key: 60,
                                velocity: 0.0,
                                note_id: 1,
                            }
                        },
                    )
                };
                for _ in 0..200 {
                    settle(&mut b);
                }
                let (mut a_peak, mut b_peak) = (0.0f32, 0.0f32);
                for block in 0..100 {
                    let events: Vec<_> = match block {
                        0 => vec![note(true)],
                        80 => vec![note(false)],
                        _ => Vec::new(),
                    };
                    a.rig.main.view_mut().fill(0.0);
                    a.rig.run(a.instance.processor.as_mut(), BLOCK, &events);
                    b.rig.main.view_mut().fill(0.0);
                    b.rig.run(b.instance.processor.as_mut(), BLOCK, &[]);
                    let peak = |rig: &Rig| {
                        (0..rig.main.num_channels())
                            .flat_map(|c| rig.main.channel(c).iter().copied())
                            .fold(0.0f32, |m, s| m.max(s.abs()))
                    };
                    a_peak = a_peak.max(peak(&a.rig));
                    b_peak = b_peak.max(peak(&b.rig));
                }
                println!("{case}: note on A: A peak {a_peak:.4}, B peak {b_peak:.6}");
                // B counts as silent below -80 dB: an idle synth may output values near zero
                // (Hive 2.1.1 does).
                if a_peak == 0.0 {
                    bad.push("A made no sound for a note (check not conclusive)");
                } else if b_peak > 1e-4 {
                    bad.push("B sounded A's note");
                }
            }
            if matches!(host_a, Host::Sandboxed) {
                a.instance.controller.poison();
                for _ in 0..200 {
                    settle(&mut a);
                    if a.instance.controller.is_crashed() {
                        break;
                    }
                }
                settle(&mut b);
                if b.instance.controller.is_crashed() {
                    bad.push("B died with A's sandbox");
                }
            }
            println!(
                "{case}: param '{}': {}",
                param.name,
                if bad.is_empty() {
                    "ok".to_owned()
                } else {
                    bad.join(", ")
                }
            );
            failures.extend(bad.iter().map(|b| format!("{case}: {b}")));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// An instrument on two lanes: a note sent to one instance comes out of that one only.
#[test]
fn a_note_reaches_only_its_own_instance() {
    use hyperion_core::{Event, EventBody};
    let descriptor = ClapFormat::new()
        .scan(&fixture("hyperion_test_clap"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test CLAP Inspector")
        .unwrap();
    let open = |host: Host| {
        let config = InstantiateConfig::new(RATE, BLOCK);
        let mut instance = match host {
            Host::InProcess => ClapFormat::new().instantiate(&descriptor, &config),
            Host::Sandboxed => SandboxedFormat::new(PluginFormatKind::Clap, sandbox_config())
                .instantiate(&descriptor, &config),
        }
        .unwrap();
        let layout = prepare(&mut instance);
        Slot {
            instance,
            rig: Rig::new(&layout),
        }
    };
    let note = [Event::new(
        3,
        EventBody::NoteOn {
            channel: 0,
            key: 60,
            velocity: 0.8,
            note_id: 1,
            tuning: 0.0,
        },
    )];
    // The inspector echoes each note it gets (and reports its context every block).
    let notes = |rig: &Rig| {
        rig.events_out
            .as_slice()
            .iter()
            .any(|e| matches!(e.body, EventBody::NoteOn { .. } | EventBody::NoteOff { .. }))
    };
    for (host_a, host_b) in PAIRS {
        let case = format!("{host_a:?}+{host_b:?}");
        let mut a = open(host_a);
        let mut b = open(host_b);
        for block in 0..4 {
            let to_a: &[Event] = if block == 1 { &note } else { &[] };
            a.rig.run(a.instance.processor.as_mut(), BLOCK, to_a);
            let a_heard = notes(&a.rig);
            b.rig.run(b.instance.processor.as_mut(), BLOCK, &[]);
            assert!(!notes(&b.rig), "{case}: B heard A's note");
            assert_eq!(a_heard, block == 1, "{case}: block {block}");
        }
    }
}
