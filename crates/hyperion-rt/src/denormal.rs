//! Flush-to-zero / denormals-are-zero scope guard.
//!
//! Denormal arithmetic costs 50–100× on common cores; filter and reverb tails decay into the
//! denormal range, so every RT thread (audio callback, graph workers, offline render) runs with
//! FTZ + DAZ enabled for its whole lifetime:
//!
//! ```
//! let _ftz = hyperion_rt::denormal::DenormalGuard::new();
//! // ... process audio ...
//! // previous floating-point mode is restored when `_ftz` drops
//! ```
//!
//! * x86-64: MXCSR bit 15 (FTZ) and bit 6 (DAZ).
//! * AArch64: FPCR bit 24 (FZ); AArch64 flushes inputs and outputs with the one bit.
//! * Other targets: no-op ([`DenormalGuard::is_supported`] returns `false`).
//!
//! Rust's semantics assume the default floating-point environment, so compile-time constant
//! folding still produces IEEE denormals; only runtime arithmetic is flushed. Audio code must not
//! depend on denormal results either way.

use core::marker::PhantomData;

#[cfg(all(target_arch = "x86_64", not(miri)))]
mod imp {
    pub(super) type Mode = u32;
    /// FTZ (bit 15) | DAZ (bit 6).
    pub(super) const FLUSH_BITS: Mode = (1 << 15) | (1 << 6);
    pub(super) const SUPPORTED: bool = true;

    #[inline]
    pub(super) fn read() -> Mode {
        let mut mxcsr: u32 = 0;
        // SAFETY: STMXCSR only stores the 32-bit MXCSR into the given, valid, writable location.
        unsafe {
            core::arch::asm!(
                "stmxcsr [{}]",
                in(reg) &mut mxcsr,
                options(nostack, preserves_flags)
            );
        }
        mxcsr
    }

    #[inline]
    pub(super) fn write(mxcsr: Mode) {
        // SAFETY: LDMXCSR loads a value derived from the current MXCSR with only the FTZ/DAZ bits
        // changed (no reserved bits set, exception masks untouched), so it cannot fault. Changing
        // FTZ/DAZ is the intended effect; see the module docs for the semantic caveat.
        unsafe {
            core::arch::asm!(
                "ldmxcsr [{}]",
                in(reg) &mxcsr,
                options(nostack, readonly, preserves_flags)
            );
        }
    }
}

#[cfg(all(target_arch = "aarch64", not(miri)))]
mod imp {
    pub(super) type Mode = u64;
    /// FZ (bit 24).
    pub(super) const FLUSH_BITS: Mode = 1 << 24;
    pub(super) const SUPPORTED: bool = true;

    #[inline]
    pub(super) fn read() -> Mode {
        let fpcr: u64;
        // SAFETY: reading FPCR has no side effects.
        unsafe {
            core::arch::asm!("mrs {}, fpcr", out(reg) fpcr, options(nomem, nostack, preserves_flags));
        }
        fpcr
    }

    #[inline]
    pub(super) fn write(fpcr: Mode) {
        // SAFETY: writes back a value read from FPCR with only the FZ bit changed. Changing FZ is
        // the intended effect; see the module docs for the semantic caveat.
        unsafe {
            core::arch::asm!("msr fpcr, {}", in(reg) fpcr, options(nomem, nostack, preserves_flags));
        }
    }
}

// Miri cannot run inline asm: it gets the no-op path.
#[cfg(any(miri, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
mod imp {
    pub(super) type Mode = u32;
    pub(super) const FLUSH_BITS: Mode = 0;
    pub(super) const SUPPORTED: bool = false;

    #[inline]
    pub(super) fn read() -> Mode {
        0
    }

    #[inline]
    pub(super) fn write(_: Mode) {}
}

/// Enables FTZ/DAZ on the current thread while alive and restores the previous mode on drop.
/// Not `Send`: the floating-point mode is per thread. Nested guards restore in reverse order.
#[derive(Debug)]
#[must_use = "flushing stops when the guard is dropped"]
pub struct DenormalGuard {
    previous: imp::Mode,
    _not_send: PhantomData<*const ()>,
}

impl DenormalGuard {
    /// Enables flush-to-zero for the current thread. RT-safe (two register accesses).
    #[inline]
    pub fn new() -> Self {
        let previous = imp::read();
        imp::write(previous | imp::FLUSH_BITS);
        Self {
            previous,
            _not_send: PhantomData,
        }
    }

    /// `true` when this target can flush denormals in hardware.
    #[inline]
    pub const fn is_supported() -> bool {
        imp::SUPPORTED
    }

    /// `true` when flush-to-zero is currently enabled on this thread.
    #[inline]
    pub fn is_active() -> bool {
        imp::SUPPORTED && imp::read() & imp::FLUSH_BITS == imp::FLUSH_BITS
    }
}

impl Default for DenormalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DenormalGuard {
    #[inline]
    fn drop(&mut self) {
        imp::write(self.previous);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;

    /// Smallest normal f32 halved: a denormal at runtime unless flushed.
    fn runtime_denormal() -> f32 {
        black_box(f32::MIN_POSITIVE) * black_box(0.5f32)
    }

    #[test]
    fn guard_flushes_and_restores() {
        // Runs on its own thread so the test harness thread's mode is irrelevant.
        std::thread::spawn(|| {
            assert!(!DenormalGuard::is_active());
            assert!(
                runtime_denormal() > 0.0,
                "denormals are produced by default"
            );
            {
                let _outer = DenormalGuard::new();
                assert_eq!(DenormalGuard::is_active(), DenormalGuard::is_supported());
                {
                    let _inner = DenormalGuard::new();
                    assert_eq!(DenormalGuard::is_active(), DenormalGuard::is_supported());
                }
                assert_eq!(DenormalGuard::is_active(), DenormalGuard::is_supported());
                if DenormalGuard::is_supported() {
                    assert_eq!(runtime_denormal().to_bits(), 0, "flushed to +0");
                    // DAZ (x86) / FZ (arm): a denormal input behaves as zero.
                    let denormal_in = black_box(f32::from_bits(1));
                    assert_eq!((denormal_in * black_box(1.0f32)).to_bits(), 0);
                }
            }
            assert!(!DenormalGuard::is_active(), "previous mode restored");
            assert!(runtime_denormal() > 0.0);
        })
        .join()
        .expect("test thread");
    }
}
