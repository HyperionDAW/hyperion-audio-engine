//! Repeated stack overflows inside the crash shield on one thread. Without the guard page being
//! restored after the first one, the second overflow would terminate this test process; it runs
//! in its own test binary so that such a failure cannot take other tests with it.
#![cfg(any(windows, target_os = "linux"))]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::hint::black_box;

use hyperion_plugin_host::shield::{self, Fault, STACK_OVERFLOW};

/// Recurses with large frames until the stack runs out (no values with `Drop`).
#[inline(never)]
fn recurse(depth: u64) -> u64 {
    let mut frame = [0u8; 16 * 1024];
    black_box(&mut frame);
    if black_box(depth) == u64::MAX {
        return 0;
    }
    recurse(depth + 1).wrapping_add(u64::from(black_box(&frame)[0]))
}

#[test]
fn repeated_stack_overflows_are_contained() {
    let worker = std::thread::Builder::new()
        .name("overflow".into())
        .stack_size(1 << 20)
        .spawn(|| {
            for round in 0..3 {
                let result = shield::call(|| recurse(0));
                assert_eq!(
                    result,
                    Err(Fault {
                        code: STACK_OVERFLOW
                    }),
                    "round {round}"
                );
                assert!(shield::thread_usable(), "round {round}");
            }
            // The thread still runs ordinary guarded calls.
            assert_eq!(shield::call(|| 7), Ok(7));
        })
        .unwrap();
    worker.join().unwrap();
}

/// A thread without an alternate signal stack (as a thread Rust did not start may be) gets one
/// from `prepare_thread`, after which its overflows are contained too.
#[cfg(target_os = "linux")]
#[test]
fn prepared_thread_contains_stack_overflows() {
    #[repr(C)]
    struct StackT {
        sp: *mut core::ffi::c_void,
        flags: i32,
        size: usize,
    }
    unsafe extern "C" {
        fn sigaltstack(new: *const StackT, old: *mut StackT) -> i32;
    }
    const SS_DISABLE: i32 = 2;
    let worker = std::thread::Builder::new()
        .name("prepared".into())
        .stack_size(1 << 20)
        .spawn(|| {
            let off = StackT {
                sp: core::ptr::null_mut(),
                flags: SS_DISABLE,
                size: 0,
            };
            // SAFETY: switches this thread's alternate signal stack off (Rust's own stays mapped
            // and is released when the thread ends).
            let switched_off = unsafe { sigaltstack(&raw const off, core::ptr::null_mut()) };
            assert_eq!(switched_off, 0);
            assert!(shield::prepare_thread());
            assert!(shield::prepare_thread(), "a second call keeps the stack");
            for round in 0..2 {
                assert_eq!(
                    shield::call(|| recurse(0)),
                    Err(Fault {
                        code: STACK_OVERFLOW
                    }),
                    "round {round}"
                );
            }
        })
        .unwrap();
    worker.join().unwrap();
}
