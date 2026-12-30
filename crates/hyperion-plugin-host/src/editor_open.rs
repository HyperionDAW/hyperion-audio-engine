//! Where the time of an editor open goes, for the application's open log (an editor that
//! does not come up on the first open).
//!
//! Every `open_editor` / `open_editor_scaled` call of a format leaves one
//! [`EditorOpenReport`], read with [`crate::PluginController::last_editor_open`]. The three
//! plug-in steps follow the public standards' own calls:
//! - create: VST3 `createView` + `isPlatformTypeSupported`; CLAP `gui.is_api_supported` +
//!   `create` + `set_scale`;
//! - attach: VST3 `setFrame` + `attached`; CLAP `set_parent` + `show`;
//! - first size: VST3 `getSize`; CLAP `get_size` + `can_resize`.
//!
//! In a sandbox the worker times the steps and sends them with its answer; `total` is what the
//! application waited, so `total` minus the steps is the transport. Main thread only.

use std::time::{Duration, Instant};

/// A step of an editor open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenStep {
    /// The plug-in builds its view.
    Create,
    /// The view is parented into the host's window.
    Attach,
    /// The first size query.
    FirstSize,
    /// The round trip to a sandbox process (failed before or after the plug-in's steps).
    Transport,
}

impl OpenStep {
    /// A short lower-case name for logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Attach => "attach",
            Self::FirstSize => "first size",
            Self::Transport => "transport",
        }
    }

    /// The step's number on the sandbox wire.
    #[cfg_attr(not(all(windows, feature = "sandbox")), allow(dead_code))]
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Create => 0,
            Self::Attach => 1,
            Self::FirstSize => 2,
            Self::Transport => 3,
        }
    }

    /// The step a wire number names (unknown numbers read as [`OpenStep::Transport`]).
    #[cfg_attr(not(all(windows, feature = "sandbox")), allow(dead_code))]
    pub(crate) const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Create,
            1 => Self::Attach,
            2 => Self::FirstSize,
            _ => Self::Transport,
        }
    }
}

/// What one editor open cost, and how it ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorOpenReport {
    /// The plug-in building its view.
    pub create: Duration,
    /// Parenting the view into the host's window.
    pub attach: Duration,
    /// The first size query.
    pub first_size: Duration,
    /// The whole call as the caller saw it (sandboxed: with the round trip).
    pub total: Duration,
    /// The editor's logical size after the open (`None` when it failed before the size).
    pub size: Option<(u32, u32)>,
    /// The editor runs in a sandbox process.
    pub sandboxed: bool,
    /// After the open, whether the host's parent window holds a shown child window of non-zero
    /// size (the plug-in's view), so an editor that opened empty is told apart from a window
    /// that is not in front. `None` where it is not checked (window systems other than Win32).
    pub visible_child: Option<bool>,
    /// The step that failed and the error, when the open failed.
    pub error: Option<(OpenStep, String)>,
}

impl EditorOpenReport {
    /// The time not spent in the plug-in's steps (the round trip for a sandboxed open).
    #[must_use]
    pub fn transport(&self) -> Duration {
        self.total
            .saturating_sub(self.create + self.attach + self.first_size)
    }

    /// One line for a log: `open ok 945x435 in 1236 ms (create 900, attach 300, first size 1.2,
    /// transport 0.4 ms), child shown`, or `open failed at attach: <error> ...`. Times under
    /// 10 ms keep one decimal, so a step that took a fraction of a millisecond (a plug-in that
    /// builds its view only in attach, a local pipe round trip) does not read as "never
    /// measured" ("create 0", "transport 0").
    #[must_use]
    pub fn summary(&self) -> String {
        let ms = |d: Duration| {
            if d < Duration::from_millis(10) {
                format!("{:.1}", d.as_secs_f64() * 1000.0)
            } else {
                d.as_millis().to_string()
            }
        };
        let head = match (&self.error, self.size) {
            (Some((step, error)), _) => format!("open failed at {}: {error}", step.label()),
            (None, Some((w, h))) => format!("open ok {w}x{h}"),
            (None, None) => "open ok".to_owned(),
        };
        let child = match self.visible_child {
            Some(true) => ", child shown",
            Some(false) => ", no child shown",
            None => "",
        };
        format!(
            "{head} in {} ms{} (create {}, attach {}, first size {}, transport {} ms){child}",
            ms(self.total),
            if self.sandboxed { " sandboxed" } else { "" },
            ms(self.create),
            ms(self.attach),
            ms(self.first_size),
            ms(self.transport()),
        )
    }
}

/// Most child windows of the parent looked at by [`visible_child`].
#[cfg(windows)]
const CHILD_SCAN_LIMIT: usize = 64;

/// Whether `parent` holds a shown child window of non-zero size (`None`: not a Win32 parent).
/// Works across processes (a sandboxed plug-in's window is a child of the application's).
///
/// "Shown" is the child's own visible style: the host's window may still be hidden or
/// unmapped right after the open (the application shows it afterwards), and
/// `IsWindowVisible` answers false for every child of a hidden ancestor (an
/// editor drawn in its window would read as "no child shown").
pub(crate) fn visible_child(parent: crate::ParentWindow) -> Option<bool> {
    #[cfg(windows)]
    if let crate::ParentWindow::Win32 { hwnd } = parent {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GW_CHILD, GW_HWNDNEXT, GWL_STYLE, GetWindow, GetWindowLongPtrW, GetWindowRect,
            WS_VISIBLE,
        };
        // SAFETY: plain window queries; a stale handle answers null / zero, never faults.
        let mut child = unsafe { GetWindow(hwnd as _, GW_CHILD) };
        for _ in 0..CHILD_SCAN_LIMIT {
            if child.is_null() {
                break;
            }
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            // SAFETY: `child` came from `GetWindow`; `rect` is a valid out-pointer.
            let shown = unsafe {
                let style = GetWindowLongPtrW(child, GWL_STYLE);
                isize::try_from(WS_VISIBLE).is_ok_and(|bit| style & bit != 0)
                    && GetWindowRect(child, &raw mut rect) != 0
            };
            if shown && rect.right > rect.left && rect.bottom > rect.top {
                return Some(true);
            }
            // SAFETY: as above.
            child = unsafe { GetWindow(child, GW_HWNDNEXT) };
        }
        return Some(false);
    }
    let _ = parent;
    None
}

/// Times the steps of one open as they run.
#[derive(Debug)]
pub(crate) struct OpenClock {
    started: Instant,
    step: OpenStep,
    step_started: Instant,
    report: EditorOpenReport,
}

impl OpenClock {
    /// Starts timing at the create step.
    pub(crate) fn start() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            step: OpenStep::Create,
            step_started: now,
            report: EditorOpenReport::default(),
        }
    }

    /// Closes the current step and starts `step`.
    pub(crate) fn enter(&mut self, step: OpenStep) {
        self.close_step();
        self.step = step;
        self.step_started = Instant::now();
    }

    fn close_step(&mut self) {
        let took = self.step_started.elapsed();
        match self.step {
            OpenStep::Create => self.report.create += took,
            OpenStep::Attach => self.report.attach += took,
            OpenStep::FirstSize => self.report.first_size += took,
            OpenStep::Transport => {}
        }
        self.step_started = Instant::now();
    }

    /// Ends the open: `size` when it succeeded, the error (charged to the current step) when
    /// it failed.
    pub(crate) fn finish(
        mut self,
        outcome: Result<(u32, u32), &crate::PluginError>,
    ) -> EditorOpenReport {
        self.close_step();
        match outcome {
            Ok(size) => self.report.size = Some(size),
            Err(e) => self.report.error = Some((self.step, e.to_string())),
        }
        self.report.total = self.started.elapsed();
        self.report
    }
}

/// An editor open started with [`crate::PluginController::begin_editor_open`], polled with
/// [`crate::PluginController::poll_editor_open`] (main thread).
///
/// A sandboxed open runs while the application keeps drawing; an in-process open (VST3 and
/// CLAP editors must be built on the plug-in's main thread) has finished when `begin` returns,
/// and its first poll hands the result over. The ticket holds no borrow of the controller.
pub struct EditorOpenTicket {
    state: TicketState,
}

enum TicketState {
    /// Finished when it began (in process): the result, until a poll takes it.
    Done(Result<Box<dyn crate::PluginEditor>, crate::PluginError>),
    /// Running in a sandbox: the controller's number of the open.
    Pending(u64),
    /// Cancelled before a result was taken: the next poll says so.
    Cancelled,
    /// The result was handed over.
    Taken,
}

impl std::fmt::Debug for EditorOpenTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match &self.state {
            TicketState::Done(Ok(_)) => "done",
            TicketState::Done(Err(_)) => "failed",
            TicketState::Pending(_) => "pending",
            TicketState::Cancelled => "cancelled",
            TicketState::Taken => "taken",
        };
        f.debug_struct("EditorOpenTicket")
            .field("state", &state)
            .finish()
    }
}

/// What [`crate::PluginController::poll_editor_open`] found.
pub enum EditorOpenPoll {
    /// Still opening: draw the "opening editor…" state and poll again next frame. The parent
    /// window must stay alive.
    Pending,
    /// The editor is open in the parent window (as `open_editor_scaled` returns it).
    Ready(Box<dyn crate::PluginEditor>),
    /// The open failed; [`crate::PluginController::is_crashed`] tells whether the plug-in died
    /// (a sandbox past its open time limit is ended and reports [`crate::PluginError::Crashed`]).
    Failed(crate::PluginError),
    /// Cancelled with [`crate::PluginController::cancel_editor_open`], and the plug-in has let go
    /// of the parent window: it may be destroyed now.
    Cancelled,
}

impl std::fmt::Debug for EditorOpenPoll {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => f.write_str("Pending"),
            Self::Ready(_) => f.write_str("Ready"),
            Self::Failed(e) => f.debug_tuple("Failed").field(e).finish(),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl EditorOpenTicket {
    /// A ticket for an open that already finished (formats that open in process).
    #[must_use]
    pub fn finished(result: Result<Box<dyn crate::PluginEditor>, crate::PluginError>) -> Self {
        Self {
            state: TicketState::Done(result),
        }
    }

    /// A ticket for open number `id` of a controller that runs it in the background.
    #[cfg_attr(not(all(windows, feature = "sandbox")), allow(dead_code))]
    pub(crate) const fn pending(id: u64) -> Self {
        Self {
            state: TicketState::Pending(id),
        }
    }

    /// The controller's number of a running open (`None` once it finished, was cancelled or
    /// handed over its result).
    #[must_use]
    pub const fn pending_id(&self) -> Option<u64> {
        match self.state {
            TicketState::Pending(id) => Some(id),
            _ => None,
        }
    }

    /// `true` while the open still runs (the parent window must stay alive).
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        matches!(self.state, TicketState::Pending(_))
    }

    /// Hands over the result of a finished open; `None` while it runs. A taken or cancelled
    /// ticket answers [`EditorOpenPoll::Cancelled`] / an `InvalidState` failure once more.
    pub(crate) fn take_finished(&mut self) -> Option<EditorOpenPoll> {
        match std::mem::replace(&mut self.state, TicketState::Taken) {
            TicketState::Done(Ok(editor)) => Some(EditorOpenPoll::Ready(editor)),
            TicketState::Done(Err(e)) => Some(EditorOpenPoll::Failed(e)),
            TicketState::Cancelled => Some(EditorOpenPoll::Cancelled),
            TicketState::Taken => Some(EditorOpenPoll::Failed(crate::PluginError::InvalidState(
                "the editor open was already handed over".to_owned(),
            ))),
            pending @ TicketState::Pending(_) => {
                self.state = pending;
                None
            }
        }
    }

    /// Ends the ticket with `poll`'s result (the controller settled a running open).
    #[cfg_attr(not(all(windows, feature = "sandbox")), allow(dead_code))]
    pub(crate) fn settle(&mut self, poll: EditorOpenPoll) -> EditorOpenPoll {
        self.state = TicketState::Taken;
        poll
    }

    /// Cancels a finished open: its editor (if any) is dropped, which closes it.
    pub(crate) fn cancel_finished(&mut self) {
        if matches!(self.state, TicketState::Done(_)) {
            // Dropping the editor closes it while the parent is still alive.
            self.state = TicketState::Cancelled;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PluginError;

    #[test]
    fn a_failed_open_names_the_step_it_was_in() {
        let mut clock = OpenClock::start();
        clock.enter(OpenStep::Attach);
        let report = clock.finish(Err(&PluginError::Rejected("refused".into())));
        let (step, text) = report.error.clone().unwrap();
        assert_eq!(step, OpenStep::Attach);
        assert!(text.contains("refused"), "{text}");
        assert_eq!(report.size, None);
        assert!(report.summary().starts_with("open failed at attach"));
    }

    #[test]
    fn transport_is_the_time_outside_the_steps() {
        let report = EditorOpenReport {
            create: Duration::from_millis(10),
            attach: Duration::from_millis(20),
            first_size: Duration::from_millis(5),
            total: Duration::from_millis(50),
            size: Some((800, 600)),
            sandboxed: true,
            visible_child: Some(true),
            error: None,
        };
        assert_eq!(report.transport(), Duration::from_millis(15));
        let line = report.summary();
        assert!(
            line.starts_with("open ok 800x600 in 50 ms sandboxed"),
            "{line}"
        );
        assert!(line.contains("transport 15 ms), child shown"), "{line}");
    }

    #[test]
    fn short_steps_keep_a_decimal_so_they_do_not_read_as_unmeasured() {
        let report = EditorOpenReport {
            create: Duration::from_micros(40),
            attach: Duration::from_millis(151),
            first_size: Duration::ZERO,
            total: Duration::from_micros(151_440),
            size: Some((740, 450)),
            sandboxed: true,
            visible_child: Some(true),
            error: None,
        };
        let line = report.summary();
        assert!(
            line.contains(
                "in 151 ms sandboxed (create 0.0, attach 151, first size 0.0, transport 0.4 ms)"
            ),
            "{line}"
        );
    }

    /// The host window is still hidden right after an open; a child the plug-in showed counts.
    #[cfg(windows)]
    #[test]
    fn a_shown_child_counts_while_the_host_window_is_still_hidden() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SW_HIDE, ShowWindow, WS_CHILD, WS_POPUP, WS_VISIBLE,
        };
        let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
        let create = |style, parent| {
            // SAFETY: a system class window on this thread; the parent is never shown.
            unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    core::ptr::null(),
                    style,
                    0,
                    0,
                    120,
                    80,
                    parent,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    core::ptr::null(),
                )
            }
        };
        let host = create(WS_POPUP, core::ptr::null_mut());
        assert!(!host.is_null());
        let parent = crate::ParentWindow::Win32 {
            hwnd: host as isize,
        };
        assert_eq!(visible_child(parent), Some(false), "no child yet");
        let view = create(WS_CHILD | WS_VISIBLE, host);
        assert!(!view.is_null());
        assert_eq!(visible_child(parent), Some(true));
        // SAFETY: our own windows on this thread.
        unsafe { ShowWindow(view, SW_HIDE) };
        assert_eq!(
            visible_child(parent),
            Some(false),
            "the plug-in hid its view"
        );
        // SAFETY: as above; destroying the host destroys the child.
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn step_codes_round_trip() {
        for step in [
            OpenStep::Create,
            OpenStep::Attach,
            OpenStep::FirstSize,
            OpenStep::Transport,
        ] {
            assert_eq!(OpenStep::from_code(step.code()), step);
        }
        assert_eq!(OpenStep::from_code(200), OpenStep::Transport);
    }

    /// An open that finished when it began (in process): the first poll hands it over, the
    /// ticket is used up after that, and a cancel before the poll drops the result.
    #[test]
    fn a_finished_ticket_hands_over_once() {
        let mut ticket = EditorOpenTicket::finished(Err(PluginError::Unsupported));
        assert!(!ticket.is_pending());
        assert_eq!(ticket.pending_id(), None);
        assert!(matches!(
            ticket.take_finished(),
            Some(EditorOpenPoll::Failed(PluginError::Unsupported))
        ));
        assert!(matches!(
            ticket.take_finished(),
            Some(EditorOpenPoll::Failed(PluginError::InvalidState(_)))
        ));
        let mut ticket = EditorOpenTicket::finished(Err(PluginError::Unsupported));
        ticket.cancel_finished();
        assert!(matches!(
            ticket.take_finished(),
            Some(EditorOpenPoll::Cancelled)
        ));
        let mut ticket = EditorOpenTicket::pending(7);
        assert!(ticket.is_pending());
        assert_eq!(ticket.pending_id(), Some(7));
        assert!(ticket.take_finished().is_none());
        ticket.cancel_finished();
        assert!(
            ticket.is_pending(),
            "a running open is cancelled by its controller"
        );
    }
}
