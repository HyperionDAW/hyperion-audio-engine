//! Stress tests of both hosted formats against our own fixtures: many create/prepare/process/
//! destroy cycles and parameter floods while processing. Every host `process` call runs under the
//! testkit's real-time guard (no allocation, lock or blocking call on the audio path).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test code: exact expected values and small sizes"
)]

use crate::rig;

use hyperion_core::{Event, ParamId, ProcessStatus};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginDescriptor, PluginFormat, PluginInstance, Vst3Format,
};
use rig::{BLOCK, RATE, Rig, fixture, param, prepare};

const CYCLES: usize = 1000;

fn config() -> InstantiateConfig {
    InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    }
}

fn descriptor(format: &dyn PluginFormat, module: &str, name: &str) -> PluginDescriptor {
    format
        .scan(&fixture(module))
        .unwrap()
        .into_iter()
        .find(|d| d.name == name)
        .unwrap()
}

/// `CYCLES` times: instantiate, prepare, process one automated block, reset, release, destroy
/// (halves dropped in alternating order).
fn create_destroy_cycles(format: &dyn PluginFormat, descriptor: &PluginDescriptor) {
    let layout = descriptor.layout.clone();
    let mut rig = Rig::new(&layout);
    for i in 0..CYCLES {
        let mut instance = format.instantiate(descriptor, &config()).unwrap();
        prepare(&mut instance);
        rig.main.view_mut().fill(1.0);
        let status = rig.run(instance.processor.as_mut(), BLOCK, &[param(0, 0, 0.5)]);
        assert_eq!(status, ProcessStatus::Continue, "cycle {i}");
        assert_eq!(rig.main.channel(0)[BLOCK as usize - 1], 0.5, "cycle {i}");
        instance.processor.reset();
        instance.processor.release();
        let PluginInstance {
            processor,
            controller,
        } = instance;
        if i % 2 == 0 {
            drop(processor);
            drop(controller);
        } else {
            drop(controller);
            drop(processor);
        }
    }
}

#[test]
fn clap_create_destroy_cycles() {
    let format = ClapFormat::new();
    let gain = descriptor(&format, "hyperion_test_clap", "HyperION Test CLAP Gain");
    create_destroy_cycles(&format, &gain);
}

#[test]
fn vst3_create_destroy_cycles() {
    let format = Vst3Format::new();
    let gain = descriptor(&format, "hyperion_test_vst3", "HyperION Test Gain");
    create_destroy_cycles(&format, &gain);
}

/// The controller is flooded with far more edits than the edit queue holds while every block
/// also carries dense sample-accurate automation (more events than the plugin's input list for
/// some blocks). Nothing may fail on the audio path, every output stays finite, and once the
/// flood stops the processor ends on the controller's last value.
fn parameter_flood(format: &dyn PluginFormat, descriptor: &PluginDescriptor) {
    let mut instance = format.instantiate(descriptor, &config()).unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let dense: Vec<Event> = (0..BLOCK)
        .map(|f| param(f, 0, f64::from(f) / f64::from(BLOCK)))
        .collect();
    let overfull: Vec<Event> = (0..5000u32)
        .map(|i| param(i * BLOCK / 5000, 0, f64::from(i % 100) / 100.0))
        .collect();
    for block in 0..60 {
        for k in 0..5000 {
            instance
                .controller
                .set_param_value(ParamId(0), f64::from(k % 97) / 97.0)
                .unwrap();
        }
        let events: &[Event] = match block % 3 {
            0 => &dense,
            1 => &overfull,
            _ => &[],
        };
        rig.main.view_mut().fill(1.0);
        let status = rig.run(instance.processor.as_mut(), BLOCK, events);
        assert_eq!(status, ProcessStatus::Continue, "block {block}");
        for c in 0..rig.main.num_channels() {
            assert!(
                rig.main.channel(c).iter().all(|s| s.is_finite()),
                "block {block}"
            );
        }
        instance.controller.idle();
    }

    // The flood stops on a final value; the queue drains within a few blocks.
    instance
        .controller
        .set_param_value(ParamId(0), 0.25)
        .unwrap();
    for _ in 0..8 {
        rig.main.view_mut().fill(1.0);
        rig.run(instance.processor.as_mut(), BLOCK, &[]);
        instance.controller.idle();
    }
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(
        rig.main.channel(0).iter().all(|&s| s == 0.25),
        "the last edit wins: {:?}",
        &rig.main.channel(0)[..4]
    );
    assert_eq!(instance.controller.param_value(ParamId(0)), 0.25);
}

#[test]
fn clap_parameter_flood_while_processing() {
    let format = ClapFormat::new();
    let gain = descriptor(&format, "hyperion_test_clap", "HyperION Test CLAP Gain");
    parameter_flood(&format, &gain);
}

#[test]
fn vst3_parameter_flood_while_processing() {
    let format = Vst3Format::new();
    let gain = descriptor(&format, "hyperion_test_vst3", "HyperION Test Gain");
    parameter_flood(&format, &gain);
}
