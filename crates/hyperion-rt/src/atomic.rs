//! Lock-free floating-point atomics (`AtomicF32`, `AtomicF64`) stored as their IEEE-754 bits.
//!
//! Typical use: a UI writes a parameter value that the audio thread reads every block, or the
//! audio thread publishes a meter value. Loads and stores are single instructions; read-modify-
//! write operations ([`AtomicF32::fetch_add`], [`AtomicF32::fetch_update`]) are CAS loops: lock-free
//! but not wait-free, so avoid them on contended RT paths.

use core::fmt;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

macro_rules! atomic_float {
    ($name:ident, $float:ty, $atomic:ty, $bits:ty) => {
        #[doc = concat!("An `", stringify!($float), "` that can be shared between threads.")]
        #[repr(transparent)]
        pub struct $name($atomic);

        impl $name {
            /// Creates a new atomic.
            #[inline]
            pub const fn new(value: $float) -> Self {
                Self(<$atomic>::new(value.to_bits()))
            }

            /// Loads the value.
            #[inline]
            pub fn load(&self, order: Ordering) -> $float {
                <$float>::from_bits(self.0.load(order))
            }

            /// Stores `value`.
            #[inline]
            pub fn store(&self, value: $float, order: Ordering) {
                self.0.store(value.to_bits(), order);
            }

            /// Stores `value` and returns the previous value.
            #[inline]
            pub fn swap(&self, value: $float, order: Ordering) -> $float {
                <$float>::from_bits(self.0.swap(value.to_bits(), order))
            }

            /// Stores `new` if the current value is bit-identical to `current`. Note: `NaN`
            /// payloads and `-0.0` vs `0.0` compare by bits, not by `==`.
            #[inline]
            pub fn compare_exchange(
                &self,
                current: $float,
                new: $float,
                success: Ordering,
                failure: Ordering,
            ) -> Result<$float, $float> {
                self.0
                    .compare_exchange(current.to_bits(), new.to_bits(), success, failure)
                    .map(<$float>::from_bits)
                    .map_err(<$float>::from_bits)
            }

            /// Like [`compare_exchange`](Self::compare_exchange) but may fail spuriously.
            #[inline]
            pub fn compare_exchange_weak(
                &self,
                current: $float,
                new: $float,
                success: Ordering,
                failure: Ordering,
            ) -> Result<$float, $float> {
                self.0
                    .compare_exchange_weak(current.to_bits(), new.to_bits(), success, failure)
                    .map(<$float>::from_bits)
                    .map_err(<$float>::from_bits)
            }

            /// Applies `f` in a CAS loop until it succeeds or `f` returns `None`. Returns the
            /// previous value on success.
            #[inline]
            pub fn fetch_update<F>(
                &self,
                set_order: Ordering,
                fetch_order: Ordering,
                mut f: F,
            ) -> Result<$float, $float>
            where
                F: FnMut($float) -> Option<$float>,
            {
                self.0
                    .fetch_update(set_order, fetch_order, |bits| {
                        f(<$float>::from_bits(bits)).map(<$float>::to_bits)
                    })
                    .map(<$float>::from_bits)
                    .map_err(<$float>::from_bits)
            }

            /// Adds `delta` (CAS loop) and returns the previous value.
            #[inline]
            pub fn fetch_add(&self, delta: $float, order: Ordering) -> $float {
                let load = match order {
                    Ordering::Release | Ordering::Relaxed => Ordering::Relaxed,
                    _ => Ordering::Acquire,
                };
                match self.fetch_update(order, load, |v| Some(v + delta)) {
                    Ok(previous) | Err(previous) => previous,
                }
            }

            /// Stores the maximum of the current value and `value` (CAS loop); returns the
            /// previous value. `NaN` inputs are ignored.
            #[inline]
            pub fn fetch_max(&self, value: $float, order: Ordering) -> $float {
                let load = match order {
                    Ordering::Release | Ordering::Relaxed => Ordering::Relaxed,
                    _ => Ordering::Acquire,
                };
                match self.fetch_update(order, load, |v| (value > v).then_some(value)) {
                    Ok(previous) | Err(previous) => previous,
                }
            }

            /// Mutable access without synchronisation (exclusive borrow).
            #[inline]
            pub fn get_mut(&mut self) -> &mut $float {
                // SAFETY: same size and alignment (repr(transparent) atomic of the bit type),
                // every bit pattern is a valid float, and `&mut self` is exclusive.
                unsafe { &mut *(self.0.as_ptr().cast::<$float>()) }
            }

            /// Consumes the atomic and returns the value.
            #[inline]
            pub fn into_inner(self) -> $float {
                <$float>::from_bits(self.0.into_inner())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new(0.0)
            }
        }

        impl From<$float> for $name {
            fn from(value: $float) -> Self {
                Self::new(value)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Debug::fmt(&self.load(Ordering::Relaxed), f)
            }
        }
    };
}

atomic_float!(AtomicF32, f32, AtomicU32, u32);
atomic_float!(AtomicF64, f64, AtomicU64, u64);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_rmw() {
        let a = AtomicF32::new(1.5);
        assert_eq!(a.load(Ordering::Relaxed).to_bits(), 1.5f32.to_bits());
        a.store(-2.25, Ordering::Release);
        assert_eq!(
            a.swap(3.0, Ordering::AcqRel).to_bits(),
            (-2.25f32).to_bits()
        );
        assert_eq!(
            a.fetch_add(0.5, Ordering::AcqRel).to_bits(),
            3.0f32.to_bits()
        );
        assert_eq!(a.load(Ordering::Acquire).to_bits(), 3.5f32.to_bits());
        assert!(
            a.compare_exchange(1.0, 9.0, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        );
        assert!(
            a.compare_exchange(3.5, 9.0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        );
        assert_eq!(
            a.fetch_max(4.0, Ordering::AcqRel).to_bits(),
            9.0f32.to_bits()
        );
        assert_eq!(
            a.fetch_max(12.0, Ordering::AcqRel).to_bits(),
            9.0f32.to_bits()
        );
        assert_eq!(
            a.fetch_max(f32::NAN, Ordering::AcqRel).to_bits(),
            12.0f32.to_bits()
        );
        assert_eq!(a.into_inner().to_bits(), 12.0f32.to_bits());

        let mut b = AtomicF64::default();
        *b.get_mut() = 0.125;
        assert_eq!(b.load(Ordering::Relaxed).to_bits(), 0.125f64.to_bits());
        assert_eq!(format!("{b:?}"), "0.125");
        let nan = AtomicF64::from(f64::NAN);
        assert!(nan.load(Ordering::Relaxed).is_nan());
    }

    #[test]
    fn concurrent_fetch_add_is_exact() {
        // Integers below 2^53 are exact in f64, so the sum must match exactly.
        let a = std::sync::Arc::new(AtomicF64::new(0.0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let a = a.clone();
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        a.fetch_add(1.0, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("thread");
        }
        assert_eq!(a.load(Ordering::Relaxed).to_bits(), 40_000.0f64.to_bits());
    }
}
