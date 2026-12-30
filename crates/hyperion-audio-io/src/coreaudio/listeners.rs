//! Client data for HAL property listeners that cannot outlive its owner.
//!
//! `AudioObjectRemovePropertyListener` does not wait for a listener call already running on a
//! HAL notification thread, so a pointer to the owner's data handed to the HAL could be used
//! after the owner freed it. Instead the HAL gets a key: the listener looks the data up here
//! (cloning the `Arc` under a short lock, never on the IO thread) and the owner unregisters it
//! when it drops. A call that starts after that finds nothing and returns; one that got its
//! clone first keeps the data alive until it returns.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// Listener data by key. Keys start at 1, so a key is never a null client pointer.
#[derive(Debug)]
pub(crate) struct Listeners<T> {
    entries: Mutex<Vec<(usize, Arc<T>)>>,
    next: AtomicUsize,
}

impl<T> Listeners<T> {
    pub(crate) const fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            next: AtomicUsize::new(1),
        }
    }

    /// Keeps `value` under a new key (the listener's client data).
    pub(crate) fn register(&self, value: Arc<T>) -> usize {
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().push((key, value));
        key
    }

    /// The data of `key`, while it is registered. For the listener; takes a short lock.
    pub(crate) fn get(&self, key: usize) -> Option<Arc<T>> {
        self.lock()
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, value)| Arc::clone(value))
    }

    /// Forgets `key` (after its listeners were removed); a later lookup finds nothing.
    pub(crate) fn unregister(&self, key: usize) -> Option<Arc<T>> {
        let mut entries = self.lock();
        let at = entries.iter().position(|(k, _)| *k == key)?;
        Some(entries.swap_remove(at).1)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(usize, Arc<T>)>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_never_null_and_lookups_end_with_unregister() {
        let listeners = Listeners::new();
        let a = listeners.register(Arc::new(1u32));
        let b = listeners.register(Arc::new(2u32));
        assert!(a != 0 && b != 0 && a != b);
        assert_eq!(listeners.get(a).as_deref(), Some(&1));
        assert_eq!(listeners.unregister(a).as_deref(), Some(&1));
        // A listener call that starts after the owner dropped finds nothing.
        assert!(listeners.get(a).is_none());
        assert!(listeners.unregister(a).is_none());
        assert_eq!(listeners.get(b).as_deref(), Some(&2));
    }

    /// A listener call already running when the
    /// owner unregisters keeps its data alive until it returns; nothing is freed under it.
    #[test]
    fn a_call_in_flight_keeps_its_data_after_the_owner_dropped() {
        let listeners = Listeners::new();
        let data = Arc::new(String::from("device"));
        let weak = Arc::downgrade(&data);
        let key = listeners.register(data);
        let in_flight = listeners.get(key).unwrap();
        drop(listeners.unregister(key));
        assert_eq!(in_flight.as_str(), "device");
        drop(in_flight);
        assert!(weak.upgrade().is_none(), "freed once the call returned");
    }
}
