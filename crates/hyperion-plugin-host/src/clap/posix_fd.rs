//! `clap.posix-fd-support` (Linux): plugins hook file descriptors (their X11 connection, pipes,
//! sockets) into the host's main-thread loop and get `on_fd` when one is ready.
//!
//! The legacy host handed the descriptors to its Linux event loop. This host has no reactor of
//! its own in the plugin crate: `PluginController::idle` polls the registered descriptors without
//! waiting, and `next_idle_deadline` asks for an idle every [`POLL_INTERVAL`] while any is
//! registered.
//!
//! The table and the flag mapping are platform independent and unit tested everywhere; the
//! `poll` call exists on Linux only and is tested there (a socket pair here, the fixture plugin's
//! pipe in `tests/it/clap_host.rs`).

use std::time::Duration;

/// `CLAP_POSIX_FD_READ`.
pub(crate) const READ: u32 = 1;
/// `CLAP_POSIX_FD_WRITE`.
pub(crate) const WRITE: u32 = 2;
/// `CLAP_POSIX_FD_ERROR`.
pub(crate) const ERROR: u32 = 4;

/// How often registered descriptors are polled (one display frame at 60 Hz).
#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "Linux only"))]
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(16);

const POLLIN: i16 = 0x001;
const POLLOUT: i16 = 0x004;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;

/// The descriptors one plugin registered, with the CLAP events it wants for each.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct FdTable {
    fds: Vec<(i32, u32)>,
}

impl FdTable {
    /// Registers `fd`; registering it again replaces its events (as the legacy map did).
    pub(crate) fn register(&mut self, fd: i32, flags: u32) {
        match self.fds.iter_mut().find(|(f, _)| *f == fd) {
            Some(entry) => entry.1 = flags,
            None => self.fds.push((fd, flags)),
        }
    }

    /// Changes the events of a registered `fd`; `false` when it is not registered.
    pub(crate) fn modify(&mut self, fd: i32, flags: u32) -> bool {
        match self.fds.iter_mut().find(|(f, _)| *f == fd) {
            Some(entry) => {
                entry.1 = flags;
                true
            }
            None => false,
        }
    }

    /// Removes `fd`; `false` when it is not registered.
    pub(crate) fn unregister(&mut self, fd: i32) -> bool {
        let before = self.fds.len();
        self.fds.retain(|(f, _)| *f != fd);
        self.fds.len() != before
    }

    /// `true` when nothing is registered.
    pub(crate) fn is_empty(&self) -> bool {
        self.fds.is_empty()
    }

    /// The registered `(fd, events)` pairs.
    pub(crate) fn entries(&self) -> &[(i32, u32)] {
        &self.fds
    }
}

/// `poll` request bits for CLAP event flags.
pub(crate) fn poll_events(flags: u32) -> i16 {
    let mut events = 0;
    if flags & READ != 0 {
        events |= POLLIN;
    }
    if flags & WRITE != 0 {
        events |= POLLOUT;
    }
    if flags & ERROR != 0 {
        events |= POLLERR;
    }
    events
}

/// CLAP event flags for `poll` result bits, limited to what the plugin asked for (`wanted`);
/// hang-up and an invalid descriptor count as errors, which are always reported.
pub(crate) fn fired(revents: i16, wanted: u32) -> u32 {
    let mut flags = 0;
    if revents & POLLIN != 0 {
        flags |= READ & wanted;
    }
    if revents & POLLOUT != 0 {
        flags |= WRITE & wanted;
    }
    if revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
        flags |= ERROR;
    }
    flags
}

/// The descriptors of `table` that are ready now, with the events that fired, appended to
/// `out` (cleared first). Never waits.
#[cfg(target_os = "linux")]
pub(crate) fn ready(table: &FdTable, out: &mut Vec<(i32, u32)>) {
    use core::ffi::{c_int, c_ulong};

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: i16,
        revents: i16,
    }

    unsafe extern "C" {
        fn poll(fds: *mut PollFd, count: c_ulong, timeout_ms: c_int) -> c_int;
    }

    out.clear();
    let mut fds: Vec<PollFd> = table
        .entries()
        .iter()
        .map(|&(fd, flags)| PollFd {
            fd,
            events: poll_events(flags),
            revents: 0,
        })
        .collect();
    if fds.is_empty() {
        return;
    }
    // SAFETY: `fds` is a writable array of `fds.len()` `struct pollfd`; a zero timeout returns
    // at once.
    let count = unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, 0) };
    if count <= 0 {
        return;
    }
    for (polled, &(fd, wanted)) in fds.iter().zip(table.entries()) {
        let flags = fired(polled.revents, wanted);
        if flags != 0 {
            out.push((fd, flags));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_registers_modifies_and_unregisters() {
        let mut table = FdTable::default();
        assert!(table.is_empty());
        table.register(3, READ);
        table.register(7, READ | WRITE);
        table.register(3, READ | ERROR);
        assert_eq!(table.entries(), [(3, READ | ERROR), (7, READ | WRITE)]);
        assert!(table.modify(7, WRITE));
        assert!(!table.modify(9, READ));
        assert!(table.unregister(3));
        assert!(!table.unregister(3));
        assert_eq!(table.entries(), [(7, WRITE)]);
    }

    #[test]
    fn flags_map_to_poll_bits_and_back() {
        assert_eq!(poll_events(0), 0);
        assert_eq!(poll_events(READ), POLLIN);
        assert_eq!(
            poll_events(READ | WRITE | ERROR),
            POLLIN | POLLOUT | POLLERR
        );
        assert_eq!(fired(POLLIN, READ), READ);
        assert_eq!(fired(POLLIN | POLLOUT, READ), READ, "only what was asked");
        assert_eq!(fired(POLLOUT, READ | WRITE), WRITE);
        assert_eq!(fired(POLLHUP, READ), ERROR, "errors are always reported");
        assert_eq!(fired(POLLNVAL | POLLIN, READ), READ | ERROR);
        assert_eq!(fired(0, READ | WRITE | ERROR), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ready_reports_what_the_descriptors_can_do_now() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::net::UnixStream;

        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut table = FdTable::default();
        table.register(a.as_raw_fd(), READ | ERROR);
        let mut out = vec![(-1, 0)];
        ready(&table, &mut out);
        assert!(out.is_empty(), "nothing to read yet");

        b.write_all(b"x").unwrap();
        ready(&table, &mut out);
        assert_eq!(out, [(a.as_raw_fd(), READ)]);
        let mut byte = [0_u8; 1];
        a.read_exact(&mut byte).unwrap();
        ready(&table, &mut out);
        assert!(out.is_empty(), "drained");

        table.modify(a.as_raw_fd(), WRITE);
        ready(&table, &mut out);
        assert_eq!(
            out,
            [(a.as_raw_fd(), WRITE)],
            "a socket with room is writable"
        );

        drop(b);
        table.modify(a.as_raw_fd(), READ);
        ready(&table, &mut out);
        assert_eq!(out.len(), 1);
        assert_ne!(out[0].1 & (READ | ERROR), 0, "a hang-up is reported");
    }
}
