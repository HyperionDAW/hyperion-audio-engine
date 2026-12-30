//! The soak harness reports allocations inside its RT scope when the guard is installed.

use hyperion_testkit::soak::{SoakConfig, run_soak};
use std::hint::black_box;
use std::time::Duration;

hyperion_testkit::install_rt_guard!();

fn config() -> SoakConfig {
    SoakConfig {
        warmup_blocks: 2,
        promote: None,
        ..SoakConfig::new(48_000.0, 480, Duration::from_millis(50))
    }
}

#[test]
fn clean_closure_reports_no_allocations() {
    let mut acc = 0.0f32;
    let report = run_soak(&config(), |b| {
        for i in 0..b.frames {
            acc += black_box(i as f32).sin();
        }
    })
    .expect("soak thread");
    let v = report.alloc_violations.expect("guard installed, check on");
    assert!(v.is_clean(), "{report}");
    assert!(report.to_string().contains("RT allocation check: clean"));
}

#[test]
fn allocating_closure_is_caught() {
    let report = run_soak(&config(), |b| {
        black_box(vec![0u8; b.frames as usize]);
    })
    .expect("soak thread");
    let v = report.alloc_violations.expect("guard installed, check on");
    // Every block allocates and frees once, warm-up included.
    assert!(
        v.allocs >= report.blocks && v.deallocs >= report.blocks,
        "{v:?}"
    );
    assert!(!report.is_clean());
}

#[test]
fn check_can_be_disabled() {
    let report = run_soak(
        &SoakConfig {
            rt_check: false,
            ..config()
        },
        |_| drop(black_box(Box::new(1u8))),
    )
    .expect("soak thread");
    assert!(report.alloc_violations.is_none());
}
