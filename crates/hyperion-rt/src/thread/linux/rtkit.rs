//! Minimal rtkit client (`org.freedesktop.RealtimeKit1` on the system bus)
//! over zbus's blocking API. Used only while promoting, never on an RT thread: every call is
//! D-Bus I/O on a socket and allocates.

use crate::sched_plan::RtkitLimits;
use zbus::blocking::{Connection, Proxy, proxy::Builder};
use zbus::proxy::CacheProperties;

const NAME: &str = "org.freedesktop.RealtimeKit1";
const PATH: &str = "/org/freedesktop/RealtimeKit1";

/// A proxy for rtkit's daemon object; keeps its system-bus connection open while alive.
pub(super) struct Rtkit {
    proxy: Proxy<'static>,
}

impl Rtkit {
    /// Connects to the system bus. `None` when there is no system bus (containers, minimal
    /// systems); whether rtkit itself runs shows on the first call.
    pub(super) fn connect() -> Option<Self> {
        let connection = Connection::system().ok()?;
        let proxy = Builder::new(&connection)
            .destination(NAME)
            .ok()?
            .path(PATH)
            .ok()?
            .interface(NAME)
            .ok()?
            // Three reads per promotion; no cache, so no property-change subscription.
            .cache_properties(CacheProperties::No)
            .build()
            .ok()?;
        Some(Self { proxy })
    }

    /// rtkit's limits; `None` when the daemon does not answer (not installed, not activatable).
    pub(super) fn limits(&self) -> Option<RtkitLimits> {
        let max_realtime_priority = self.proxy.get_property::<i32>("MaxRealtimePriority").ok()?;
        let min_nice_level = self.proxy.get_property::<i32>("MinNiceLevel").ok()?;
        let rttime_usec_max = self.proxy.get_property::<i64>("RTTimeUSecMax").ok()?;
        Some(RtkitLimits {
            max_realtime_priority: u32::try_from(max_realtime_priority).unwrap_or(0),
            min_nice_level,
            rttime_usec_max: u64::try_from(rttime_usec_max).unwrap_or(0),
        })
    }

    /// `MakeThreadRealtime(tid, priority)`: `SCHED_FIFO | SCHED_RESET_ON_FORK` at `priority`.
    /// `Err` carries an errno-style code.
    pub(super) fn make_thread_realtime(&self, tid: u64, priority: u32) -> Result<(), i32> {
        self.proxy
            .call::<_, _, ()>("MakeThreadRealtime", &(tid, priority))
            .map_err(|e| errno_of(&e))
    }

    /// `MakeThreadHighPriority(tid, nice)`.
    pub(super) fn make_thread_high_priority(&self, tid: u64, nice: i32) -> Result<(), i32> {
        self.proxy
            .call::<_, _, ()>("MakeThreadHighPriority", &(tid, nice))
            .map_err(|e| errno_of(&e))
    }
}

/// rtkit answers a refusal with a D-Bus error reply (`EPERM`); anything else is a transport or
/// protocol failure (`EIO`).
fn errno_of(error: &zbus::Error) -> i32 {
    match error {
        zbus::Error::MethodError(..) | zbus::Error::FDO(_) => libc::EPERM,
        _ => libc::EIO,
    }
}
