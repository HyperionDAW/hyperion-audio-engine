//! Hot-plug by polling: a background thread lists the ports at a fixed interval and reports the
//! difference as [`MidiHotplug`] events. Used by backends without (reliable) device
//! notifications: WinMM, and Windows MIDI Services until its endpoint watcher is projected.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{MidiHotplug, MidiIoError, MidiPortInfo};

/// Reports the difference between two port lists: `Added` for each new (id, direction), then
/// `Removed` for each vanished one.
pub fn diff_ports(old: &[MidiPortInfo], new: &[MidiPortInfo], emit: &mut impl FnMut(MidiHotplug)) {
    for p in new {
        if !old
            .iter()
            .any(|k| k.id == p.id && k.direction == p.direction)
        {
            emit(MidiHotplug::Added(p.clone()));
        }
    }
    for k in old {
        if !new
            .iter()
            .any(|p| p.id == k.id && p.direction == k.direction)
        {
            emit(MidiHotplug::Removed(k.id.clone()));
        }
    }
}

/// A running poller; dropping it stops and joins the thread.
#[derive(Debug)]
pub struct PortPoller {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl PortPoller {
    /// Lists once now (the baseline), then polls `list` every `interval` on a new thread. A
    /// failed listing (`None`) is skipped: the next successful one is compared with the last
    /// good one.
    ///
    /// # Errors
    /// [`MidiIoError::Backend`] when the thread cannot be started.
    pub fn spawn(
        name: &str,
        interval: Duration,
        list: impl Fn() -> Option<Vec<MidiPortInfo>> + Send + 'static,
        handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    ) -> Result<Self, MidiIoError> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop2 = stop.clone();
        // The first listing is the baseline, taken before returning so a change right after
        // `spawn` is reported.
        let mut known = list().unwrap_or_default();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                loop {
                    let Ok(guard) = stop2.0.lock() else { return };
                    let Ok((guard, _)) = stop2.1.wait_timeout(guard, interval) else {
                        return;
                    };
                    if *guard {
                        return;
                    }
                    drop(guard);
                    if let Some(now) = list() {
                        diff_ports(&known, &now, &mut |e| handler(e));
                        known = now;
                    }
                }
            })
            .map_err(|e| MidiIoError::Backend {
                code: i64::from(e.raw_os_error().unwrap_or(0)),
                message: "cannot start the port poller".into(),
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for PortPoller {
    fn drop(&mut self) {
        if let Ok(mut s) = self.stop.0.lock() {
            *s = true;
        }
        self.stop.1.notify_all();
        if let Some(t) = self.thread.take() {
            // Dropped by its own handler: the thread cannot wait for itself. It ends after the call.
            if t.thread().id() != std::thread::current().id() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MidiBackendKind, MidiDirection, MidiPortId};

    fn port(id: &str, direction: MidiDirection) -> MidiPortInfo {
        MidiPortInfo {
            id: MidiPortId(id.into()),
            name: id.into(),
            direction,
            backend: MidiBackendKind::Virtual,
            manufacturer: None,
            supports_midi2: false,
            is_virtual: true,
        }
    }

    #[test]
    fn diff_reports_added_then_removed() {
        let old = [
            port("a", MidiDirection::Input),
            port("b", MidiDirection::Input),
        ];
        let new = [
            port("b", MidiDirection::Input),
            port("b", MidiDirection::Output),
            port("c", MidiDirection::Input),
        ];
        let mut got = Vec::new();
        diff_ports(&old, &new, &mut |e| got.push(e));
        assert_eq!(
            got,
            vec![
                MidiHotplug::Added(new[1].clone()),
                MidiHotplug::Added(new[2].clone()),
                MidiHotplug::Removed(MidiPortId("a".into())),
            ]
        );
    }

    #[test]
    fn poller_reports_changes_and_stops_on_drop() {
        use hyperion_testkit::timing::assert_eventually;
        let ports = Arc::new(Mutex::new(vec![port("a", MidiDirection::Input)]));
        let events = Arc::new(Mutex::new(Vec::new()));
        let poller = {
            let ports = ports.clone();
            let events = events.clone();
            PortPoller::spawn(
                "test-poller",
                Duration::from_millis(5),
                move || Some(ports.lock().unwrap().clone()),
                Box::new(move |e| events.lock().unwrap().push(e)),
            )
            .unwrap()
        };
        ports.lock().unwrap().push(port("b", MidiDirection::Input));
        assert_eventually("added b", || !events.lock().unwrap().is_empty());
        drop(poller);
        assert_eq!(
            events.lock().unwrap()[0],
            MidiHotplug::Added(port("b", MidiDirection::Input))
        );
    }

    #[test]
    fn the_handler_may_drop_its_own_poller() {
        use std::sync::mpsc;
        let ports = Arc::new(Mutex::new(Vec::new()));
        let slot: Arc<Mutex<Option<PortPoller>>> = Arc::default();
        let (tx, rx) = mpsc::channel();
        let poller = {
            let (ports, own) = (ports.clone(), slot.clone());
            PortPoller::spawn(
                "test-poller",
                Duration::from_millis(5),
                move || Some(ports.lock().unwrap().clone()),
                Box::new(move |e| {
                    let taken = own.lock().unwrap().take();
                    drop(taken);
                    let _ = tx.send(e);
                }),
            )
            .unwrap()
        };
        *slot.lock().unwrap() = Some(poller);
        let added = port("a", MidiDirection::Input);
        ports.lock().unwrap().push(added.clone());
        let timeout = Duration::from_secs(10);
        assert_eq!(rx.recv_timeout(timeout), Ok(MidiHotplug::Added(added)));
        // The thread ends by itself; the handler, and the sender in it, go with it.
        assert_eq!(
            rx.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
