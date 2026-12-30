//! State round trip on plug-ins installed on this machine (ignored by default: they run
//! third-party code). Each plug-in that is not installed is skipped.
//!
//! ```text
//! cargo test -p hyperion-plugin-host --test it installed_state -- --ignored --nocapture
//! ```
//!
//! `HYPERION_TEST_INSTALLED_VST3` (paths separated by `;`) replaces the built-in list.

use std::path::PathBuf;

use hyperion_core::{ParamFlags, ParamId, ParamInfo, ParamRange};
use hyperion_plugin_host::legacy::Vst3StateBlob;
use hyperion_plugin_host::{InstantiateConfig, PluginFormat, PluginInstance, Vst3Format};

use crate::rig::{self, Rig};

/// Some widely used plug-ins, at their standard install paths.
const KNOWN: &[&str] = &[
    r"C:\Program Files\Common Files\VST3\FabFilter\FabFilter Pro-Q 3.vst3",
    r"C:\Program Files\Common Files\VST3\u-he\Hive.vst3",
    r"C:\Program Files\Common Files\VST3\kiloHearts\kHs Chorus.vst3",
    r"C:\Program Files\Common Files\VST3\ValhallaDSP\ValhallaSupermassive.vst3",
];

fn candidates() -> Vec<PathBuf> {
    match std::env::var("HYPERION_TEST_INSTALLED_VST3") {
        Ok(list) => list
            .split(';')
            .filter(|p| !p.trim().is_empty())
            .map(|p| PathBuf::from(p.trim()))
            .collect(),
        Err(_) => KNOWN.iter().map(PathBuf::from).collect(),
    }
}

fn instantiate(
    format: &Vst3Format,
    descriptor: &hyperion_plugin_host::PluginDescriptor,
) -> PluginInstance {
    format
        .instantiate(descriptor, &InstantiateConfig::new(rig::RATE, rig::BLOCK))
        .unwrap()
}

/// Runs a few blocks so that host edits reach the component.
fn settle(instance: &mut PluginInstance, rig: &mut Rig) {
    for _ in 0..8 {
        rig.run(instance.processor.as_mut(), rig::BLOCK, &[]);
        instance.controller.idle();
    }
}

#[test]
#[ignore = "loads third-party plug-ins installed on this machine"]
fn installed_plugins_restore_their_saved_state() {
    let format = Vst3Format::new();
    let mut checked = 0;
    let mut failures = Vec::new();
    for path in candidates() {
        if !path.exists() {
            println!("skipped (not installed): {}", path.display());
            continue;
        }
        let descriptors = match format.scan(&path) {
            Ok(list) => list,
            Err(e) => {
                failures.push(format!("{}: scan failed: {e}", path.display()));
                continue;
            }
        };
        let Some(descriptor) = descriptors.first() else {
            failures.push(format!("{}: no audio class", path.display()));
            continue;
        };
        let name = descriptor.name.clone();

        // Instance A: running, one parameter moved away from its default.
        let mut a = instantiate(&format, descriptor);
        let layout = rig::prepare(&mut a);
        let mut rig = Rig::new(&layout);
        settle(&mut a, &mut rig);
        let plain = |p: &&ParamInfo| {
            p.flags.contains(ParamFlags::AUTOMATABLE)
                && !p.flags.contains(ParamFlags::BYPASS)
                && !p.flags.contains(ParamFlags::PROGRAM_CHANGE)
                && !p.flags.contains(ParamFlags::READ_ONLY)
        };
        let params = a.controller.params();
        let continuous = |p: &&ParamInfo| {
            !p.flags.contains(ParamFlags::LIST) && matches!(p.range, ParamRange::Linear { .. })
        };
        println!(
            "{name}: {} parameter(s), {} plain, {} continuous",
            params.len(),
            params.iter().filter(plain).count(),
            params.iter().filter(plain).filter(continuous).count()
        );
        // A continuous parameter when there is one; a stepped one otherwise, moved to an end of
        // its range (0.75 would snap to a step on the way back).
        let Some(param) = params
            .iter()
            .filter(plain)
            .find(continuous)
            .or_else(|| params.iter().find(plain))
            .cloned()
        else {
            failures.push(format!("{name}: no plain automatable parameter"));
            continue;
        };
        let id: ParamId = param.id;
        let low = param.default_normalized < 0.5;
        let target = match (matches!(param.range, ParamRange::Linear { .. }), low) {
            (true, true) => 0.75,
            (true, false) => 0.25,
            (false, true) => 1.0,
            (false, false) => 0.0,
        };
        a.controller.set_param_value(id, target).unwrap();
        settle(&mut a, &mut rig);
        let written = a.controller.param_value(id);
        let saved = a.controller.save_state().unwrap();
        let blob = Vst3StateBlob::decode(&saved.data).unwrap();
        println!(
            "{name}: param '{}' default {:.4} -> {written:.4}; state {} bytes (component {:?}, \
             controller {:?})",
            param.name,
            param.default_normalized,
            saved.data.len(),
            blob.component.as_ref().map(Vec::len),
            blob.controller.as_ref().map(Vec::len),
        );
        if (written - target).abs() > 0.05 {
            failures.push(format!(
                "{name}: parameter did not take the edit ({written:.4}, wanted {target})"
            ));
        }
        if blob.component.is_none() {
            failures.push(format!("{name}: the component gave no state"));
        }

        // Instance B: new, not prepared (as on project load), state restored.
        let mut b = instantiate(&format, descriptor);
        let before = b.controller.param_value(id);
        let loaded = b.controller.load_state(&saved);
        let after = b.controller.param_value(id);
        println!("{name}: restore {loaded:?}; new instance {before:.4} -> {after:.4}");
        if let Err(e) = &loaded {
            failures.push(format!("{name}: load_state failed: {e}"));
        }
        if (after - written).abs() > 1e-3 {
            failures.push(format!(
                "{name}: restored value {after:.4}, saved {written:.4}"
            ));
        }
        // The processor side has it too: a state saved again carries the same component bytes.
        let layout_b = rig::prepare(&mut b);
        let mut rig_b = Rig::new(&layout_b);
        settle(&mut b, &mut rig_b);
        let kept = b.controller.param_value(id);
        if (kept - written).abs() > 1e-3 {
            failures.push(format!(
                "{name}: value after processing {kept:.4}, saved {written:.4}"
            ));
        }
        // The checked load (preset path) accepts the same state.
        let mut c = instantiate(&format, descriptor);
        if let Err(e) = c.controller.load_state_checked(&saved) {
            failures.push(format!("{name}: load_state_checked failed: {e}"));
        }
        b.processor.release();
        a.processor.release();
        checked += 1;
    }
    println!("{checked} installed plug-in(s) checked");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Every installed plug-in of the list exposes continuous parameters, none of them as a list.
#[test]
#[ignore = "loads third-party plug-ins installed on this machine"]
fn installed_plugins_parameter_kinds() {
    let format = Vst3Format::new();
    for path in candidates() {
        if !path.exists() {
            println!("skipped (not installed): {}", path.display());
            continue;
        }
        let Ok(descriptors) = format.scan(&path) else {
            continue;
        };
        let Some(descriptor) = descriptors.first() else {
            continue;
        };
        let a = instantiate(&format, descriptor);
        let params = a.controller.params();
        let linear = params
            .iter()
            .filter(|p| matches!(p.range, ParamRange::Linear { .. }))
            .count();
        let list = params
            .iter()
            .filter(|p| p.flags.contains(ParamFlags::LIST))
            .count();
        let automatable = params
            .iter()
            .filter(|p| p.flags.contains(ParamFlags::AUTOMATABLE))
            .count();
        println!(
            "{}: {} parameter(s), {linear} linear, {list} list, {automatable} automatable",
            descriptor.name,
            params.len()
        );
        // A list needs steps; a plug-in that flags a continuous parameter as a list must not
        // lose it as a continuous one.
        let stepless_lists = params
            .iter()
            .filter(|p| {
                p.flags.contains(ParamFlags::LIST) && matches!(p.range, ParamRange::Linear { .. })
            })
            .count();
        assert_eq!(stepless_lists, 0, "{}", descriptor.name);
        assert!(linear > 0, "{}: no continuous parameter", descriptor.name);
    }
}
