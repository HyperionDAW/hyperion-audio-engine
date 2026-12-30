//! Address-based wait/wake (futex-like) on an `AtomicU32`: `WaitOnAddress` (Windows),
//! `futex` (Linux/Android), `__ulock` (macOS). These are the only blocking calls RT code may make,
//! and only in the designed park/unpark paths of the worker pool (the real-time rules).
//!
//! [`wait`] returns when the value is no longer `expected`, when woken, or spuriously: always
//! re-check the condition in a loop. Other targets fall back to `yield_now` (no real sleep).

use core::sync::atomic::AtomicU32;

/// Blocks while `atom == expected` (may return spuriously).
#[inline]
pub fn wait(atom: &AtomicU32, expected: u32) {
    imp::wait(atom, expected);
}

/// Wakes one thread blocked in [`wait`] on `atom`.
#[inline]
pub fn wake_one(atom: &AtomicU32) {
    imp::wake_one(atom);
}

/// Wakes every thread blocked in [`wait`] on `atom`.
#[inline]
pub fn wake_all(atom: &AtomicU32) {
    imp::wake_all(atom);
}

#[cfg(windows)]
mod imp {
    use core::ffi::c_void;
    use core::sync::atomic::AtomicU32;
    use windows_sys::Win32::System::Threading::{
        INFINITE, WaitOnAddress, WakeByAddressAll, WakeByAddressSingle,
    };

    #[inline]
    pub(super) fn wait(atom: &AtomicU32, expected: u32) {
        // SAFETY: both pointers are valid for 4 bytes for the duration of the call; the address
        // is an atomic, so concurrent modification is expected and allowed.
        unsafe {
            WaitOnAddress(
                atom.as_ptr().cast::<c_void>().cast_const(),
                (&raw const expected).cast::<c_void>(),
                4,
                INFINITE,
            );
        }
    }

    #[inline]
    pub(super) fn wake_one(atom: &AtomicU32) {
        // SAFETY: valid address; waking has no other preconditions.
        unsafe { WakeByAddressSingle(atom.as_ptr().cast::<c_void>().cast_const()) };
    }

    #[inline]
    pub(super) fn wake_all(atom: &AtomicU32) {
        // SAFETY: valid address; waking has no other preconditions.
        unsafe { WakeByAddressAll(atom.as_ptr().cast::<c_void>().cast_const()) };
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use core::sync::atomic::AtomicU32;

    #[inline]
    pub(super) fn wait(atom: &AtomicU32, expected: u32) {
        // SAFETY: FUTEX_WAIT on a valid, aligned 32-bit atomic with no timeout.
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                atom.as_ptr(),
                libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
                expected,
                core::ptr::null::<libc::timespec>(),
            );
        }
    }

    #[inline]
    fn wake(atom: &AtomicU32, n: i32) {
        // SAFETY: FUTEX_WAKE on a valid, aligned 32-bit atomic.
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                atom.as_ptr(),
                libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
                n,
            );
        }
    }

    #[inline]
    pub(super) fn wake_one(atom: &AtomicU32) {
        wake(atom, 1);
    }

    #[inline]
    pub(super) fn wake_all(atom: &AtomicU32) {
        wake(atom, i32::MAX);
    }
}

#[cfg(target_vendor = "apple")]
mod imp {
    use core::ffi::{c_int, c_void};
    use core::sync::atomic::AtomicU32;

    // libSystem's ulock interface, also used by libc++ `std::atomic::wait` and Rust's std.
    const UL_COMPARE_AND_WAIT: u32 = 1;
    const ULF_WAKE_ALL: u32 = 0x0000_0100;
    const ULF_NO_ERRNO: u32 = 0x0100_0000;

    unsafe extern "C" {
        fn __ulock_wait(operation: u32, addr: *mut c_void, value: u64, timeout_us: u32) -> c_int;
        fn __ulock_wake(operation: u32, addr: *mut c_void, wake_value: u64) -> c_int;
    }

    #[inline]
    pub(super) fn wait(atom: &AtomicU32, expected: u32) {
        // SAFETY: valid, aligned 32-bit atomic; timeout 0 = infinite.
        unsafe {
            __ulock_wait(
                UL_COMPARE_AND_WAIT | ULF_NO_ERRNO,
                atom.as_ptr().cast::<c_void>(),
                u64::from(expected),
                0,
            );
        }
    }

    #[inline]
    pub(super) fn wake_one(atom: &AtomicU32) {
        // SAFETY: valid address.
        unsafe { __ulock_wake(UL_COMPARE_AND_WAIT | ULF_NO_ERRNO, atom.as_ptr().cast(), 0) };
    }

    #[inline]
    pub(super) fn wake_all(atom: &AtomicU32) {
        // SAFETY: valid address.
        unsafe {
            __ulock_wake(
                UL_COMPARE_AND_WAIT | ULF_NO_ERRNO | ULF_WAKE_ALL,
                atom.as_ptr().cast(),
                0,
            )
        };
    }
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple"
)))]
mod imp {
    use core::sync::atomic::{AtomicU32, Ordering};

    #[inline]
    pub(super) fn wait(atom: &AtomicU32, expected: u32) {
        if atom.load(Ordering::Acquire) == expected {
            std::thread::yield_now();
        }
    }

    #[inline]
    pub(super) fn wake_one(_: &AtomicU32) {}

    #[inline]
    pub(super) fn wake_all(_: &AtomicU32) {}
}

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    #[test]
    fn wait_returns_immediately_on_mismatch() {
        let a = AtomicU32::new(5);
        wait(&a, 4);
    }

    #[test]
    fn wake_one_releases_waiter() {
        let flag = Arc::new(AtomicU32::new(0));
        let waiter = {
            let flag = flag.clone();
            std::thread::spawn(move || {
                while flag.load(Ordering::Acquire) == 0 {
                    wait(&flag, 0);
                }
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(10));
        flag.store(1, Ordering::Release);
        wake_one(&flag);
        waiter.join().expect("waiter");
    }

    #[test]
    fn wake_all_releases_every_waiter() {
        let flag = Arc::new(AtomicU32::new(0));
        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let flag = flag.clone();
                std::thread::spawn(move || {
                    while flag.load(Ordering::Acquire) == 0 {
                        wait(&flag, 0);
                    }
                })
            })
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(10));
        flag.store(1, Ordering::Release);
        wake_all(&flag);
        for w in waiters {
            w.join().expect("waiter");
        }
    }
}
