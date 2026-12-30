//! A CLAP instance that is the only one of its module in the process processes audio from its
//! first block, also after another instance of the module came and went. The integration tests
//! in `tests/it` always run many instances side by side, so this case lives in its own test
//! binary with a single test (it pins that the host itself does not need a second instance).
#![allow(
    clippy::unwrap_used,
    clippy::float_cmp,
    reason = "test code: exact expected values"
)]

hyperion_testkit::install_rt_guard!();

#[path = "common/rig.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod rig;

use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginDescriptor, PluginFormat, PluginInstance,
};
use rig::{BLOCK, RATE, Rig, fixture, param, prepare};

const GAIN: &str = "HyperION Test CLAP Gain";
const P_GAIN: u32 = 0;

fn gain() -> PluginDescriptor {
    ClapFormat::new()
        .scan(&fixture("hyperion_test_clap"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == GAIN)
        .unwrap()
}

fn instantiate(descriptor: &PluginDescriptor) -> PluginInstance {
    ClapFormat::new()
        .instantiate(
            descriptor,
            &InstantiateConfig {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                layout: None,
                all_output_buses: false,
            },
        )
        .unwrap()
}

/// Runs `blocks` blocks of 1.0 at gain 0.5 and checks every output sample.
fn processes_alone(instance: &mut PluginInstance, blocks: usize, round: &str) {
    let layout = prepare(instance);
    let mut rig = Rig::new(&layout);
    for block in 0..blocks {
        rig.main.view_mut().fill(1.0);
        let events = if block == 0 {
            vec![param(0, P_GAIN, 0.5)]
        } else {
            Vec::new()
        };
        rig.run(instance.processor.as_mut(), BLOCK, &events);
        for c in 0..layout.main_channels() {
            assert!(
                rig.main.channel(c).iter().all(|&s| s == 0.5),
                "{round}: block {block}, channel {c}: {:?}",
                &rig.main.channel(c)[..4]
            );
        }
    }
}

#[test]
fn a_lone_clap_instance_processes_from_its_first_block() {
    let descriptor = gain();

    // The first and only instance of the module in this process.
    let mut lone = instantiate(&descriptor);
    processes_alone(&mut lone, 32, "first instance");
    drop(lone);

    // Another instance comes and goes before the next one is made.
    let mut other = instantiate(&descriptor);
    processes_alone(&mut other, 2, "short-lived instance");
    drop(other);
    let mut again = instantiate(&descriptor);
    processes_alone(&mut again, 32, "after another instance was dropped");

    // A second live instance changes nothing for the first one.
    let mut second = instantiate(&descriptor);
    processes_alone(&mut second, 2, "second live instance");
    drop(second);
    processes_alone(&mut again, 8, "alone again");
}
