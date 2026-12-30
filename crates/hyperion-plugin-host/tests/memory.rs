//! Per-plug-in memory estimate against our own CLAP fixture. One test, so no
//! other load of this test process moves the private memory while a measurement is open.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: exact expected values and small sizes"
)]

hyperion_testkit::install_rt_guard!();

#[path = "common/rig.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod rig;

use hyperion_plugin_host::hosting::{self, Hosting, SandboxSetup};
use hyperion_plugin_host::memory::{self, InstanceId, MemoryEstimates};
use hyperion_plugin_host::{ClapFormat, InstantiateConfig, PluginFormat};
use rig::{BLOCK, RATE, fixture, prepare};

const MB: u64 = 1024 * 1024;

#[test]
fn load_records_an_estimate_for_the_instance() {
    let mut estimates = MemoryEstimates::new();
    let measurable = memory::process_private_bytes().is_some();
    assert_eq!(
        measurable,
        cfg!(any(windows, target_os = "linux", target_os = "macos")),
        "platform reading"
    );

    // The estimate sees an allocation made while "loading" (the legacy probe: 48 MB, touched).
    let start = memory::begin();
    assert_eq!(start.is_valid(), measurable);
    let mut block = vec![0_u8; 48 << 20];
    for page in block.chunks_mut(4096) {
        page[0] = 1;
    }
    let marker = 0_u8;
    let id = InstanceId::from_address(&marker);
    let recorded = estimates.finish_keyed(&start, id, "Probe");
    assert_eq!(recorded.is_some(), measurable);
    if let Some(estimate) = recorded {
        assert!(estimate.bytes() >= 40 * MB, "{} bytes", estimate.bytes());
        assert!(estimates.describe_keyed(id, "Probe").starts_with('~'));
        assert_eq!(estimates.lookup_keyed(id, "Other"), None);
    }
    assert_eq!(std::hint::black_box(&block)[0], 1);
    drop(block);
    estimates.forget(id);
    assert!(estimates.is_empty());

    // A real load: instantiate, prepare, restore the state, then finish the measurement.
    let descriptor = ClapFormat::new()
        .scan(&fixture("hyperion_test_clap"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test CLAP Gain")
        .unwrap();
    let config = InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    };
    let start = memory::begin();
    let mut instance = hosting::instantiate(
        &descriptor,
        &config,
        Hosting::InProcess,
        &SandboxSetup::default(),
    )
    .unwrap();
    prepare(&mut instance);
    let state = instance.controller.save_state().unwrap();
    instance.controller.load_state(&state).unwrap();
    let recorded = estimates.finish(&start, instance.controller.as_ref());
    assert_eq!(recorded.is_some(), measurable);

    let controller = instance.controller.as_ref();
    assert_eq!(controller.host_process_memory_bytes(), None, "in-process");
    assert_eq!(estimates.lookup(controller), recorded);
    if let Some(estimate) = recorded {
        // The fixture allocates next to nothing; anything near the 48 MB probe would mean the
        // measurement window is wrong.
        assert!(estimate.bytes() < 32 * MB, "{} bytes", estimate.bytes());
        assert_eq!(estimates.describe(controller), estimate.describe());
        assert!(!estimates.describe(controller).is_empty());
    } else {
        assert_eq!(estimates.describe(controller), "");
    }

    // The slot drops its instance: the entry goes with it.
    estimates.forget(InstanceId::of(controller));
    assert_eq!(estimates.lookup(controller), None);
    instance.processor.release();
}
