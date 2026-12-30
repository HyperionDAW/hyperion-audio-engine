//! Waiting that keeps window messages flowing.
//!
//! A sandboxed editor is a child window of an application window in another process. Windows then
//! attaches the two threads' input queues and sends messages across the process boundary
//! (`WM_PARENTNOTIFY` on creation, focus and activation changes, ...). A `SendMessage` to a thread
//! blocks until that thread retrieves messages, so neither side may wait for the other without
//! dispatching sent messages: the application while it waits for a control reply, the sandbox
//! while it waits for the next request.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_NOREMOVE, PM_QS_SENDMESSAGE, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, QS_SENDMESSAGE, TranslateMessage,
};

/// Why [`wait`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// The event was signalled.
    Event,
    /// Messages of the requested kind arrived.
    Message,
    /// The timeout expired.
    Timeout,
}

/// Which messages end a [`wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Messages {
    /// Only messages other threads send (`SendMessage`); posted messages stay queued.
    Sent,
    /// Every message, input and timer.
    All,
}

/// Milliseconds for a Win32 wait: rounded up, `INFINITE` for `None`.
pub fn millis(timeout: Option<Duration>) -> u32 {
    match timeout {
        None => INFINITE,
        Some(t) => {
            let ms = t.as_micros().div_ceil(1000);
            u32::try_from(ms).unwrap_or(INFINITE - 1).min(INFINITE - 1)
        }
    }
}

/// Time left until `deadline` (`None`: no deadline).
pub fn until(deadline: Option<Instant>) -> Option<Duration> {
    deadline.map(|d| d.saturating_duration_since(Instant::now()))
}

/// Waits for `event`, for messages of the given kind or for the timeout.
pub fn wait(event: HANDLE, timeout: Option<Duration>, messages: Messages) -> Wake {
    let mask = match messages {
        Messages::Sent => QS_SENDMESSAGE,
        Messages::All => QS_ALLINPUT,
    };
    // SAFETY: one valid event handle; the call only waits.
    let r = unsafe { MsgWaitForMultipleObjects(1, &raw const event, 0, millis(timeout), mask) };
    match r {
        WAIT_OBJECT_0 => Wake::Event,
        r if r == WAIT_OBJECT_0 + 1 => Wake::Message,
        _ => Wake::Timeout,
    }
}

/// Handles the messages other threads sent to this thread's windows; posted messages stay queued.
pub fn dispatch_sent() {
    // SAFETY: an all-zero `MSG` is valid output storage.
    let mut msg: MSG = unsafe { core::mem::zeroed() };
    // SAFETY: peeking with `PM_QS_SENDMESSAGE` delivers pending sent messages and removes nothing.
    unsafe {
        PeekMessageW(
            &raw mut msg,
            core::ptr::null_mut(),
            0,
            0,
            PM_NOREMOVE | PM_QS_SENDMESSAGE,
        )
    };
}

/// Removes and dispatches every queued message of this thread (sent messages are delivered by
/// `PeekMessageW` itself).
pub fn dispatch_all() {
    // SAFETY: an all-zero `MSG` is valid output storage.
    let mut msg: MSG = unsafe { core::mem::zeroed() };
    // SAFETY: a plain message loop on this thread's queue.
    while unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
        // SAFETY: a message just taken from the queue.
        unsafe {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::shm::WinEvent;

    #[test]
    fn millis_round_up_and_saturate() {
        assert_eq!(millis(None), INFINITE);
        assert_eq!(millis(Some(Duration::ZERO)), 0);
        assert_eq!(millis(Some(Duration::from_micros(1))), 1);
        assert_eq!(millis(Some(Duration::from_micros(1500))), 2);
        assert_eq!(millis(Some(Duration::from_secs(u64::MAX))), INFINITE - 1);
    }

    #[test]
    fn wait_reports_the_event_and_the_timeout() {
        let event = WinEvent::new().unwrap();
        assert_eq!(
            wait(event.handle(), Some(Duration::ZERO), Messages::Sent),
            Wake::Timeout
        );
        event.set();
        assert_eq!(
            wait(event.handle(), Some(Duration::from_secs(5)), Messages::All),
            Wake::Event
        );
        dispatch_sent();
        dispatch_all();
    }
}
