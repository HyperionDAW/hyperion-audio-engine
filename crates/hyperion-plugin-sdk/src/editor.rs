//! The plug-in's own window.
//!
//! Design, from the behaviour the VST3 interface asks for: the host owns a parent window, the
//! plug-in puts one child into it and follows the host's size and scale calls. The window reads
//! and edits parameters through the host, never through the audio side; what the audio side shows
//! (meters) comes through a [`Monitor`].

use std::any::Any;
use std::ffi::c_void;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::wrapper::{HostSide, lock};

/// A window size in the units of the platform: physical pixels on Windows and Linux, points on
/// macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Size {
    /// The width.
    pub width: u32,
    /// The height.
    pub height: u32,
}

impl Size {
    /// A size of `width` by `height`.
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// This size times `scale`, rounded (from a design size to physical pixels).
    #[must_use]
    pub fn scaled(self, scale: f64) -> Self {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "`as` saturates: a negative or huge product ends at the limits of u32"
        )]
        let side = |n: u32| (f64::from(n) * scale).round() as u32;
        Self::new(side(self.width), side(self.height))
    }
}

/// The host window an [`Editor`] opens its own window in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParentWindow {
    /// Windows: the parent `HWND`.
    #[non_exhaustive]
    Win32 {
        /// The window handle.
        hwnd: *mut c_void,
    },
    /// macOS: the parent `NSView`.
    #[non_exhaustive]
    AppKit {
        /// The view.
        ns_view: *mut c_void,
    },
    /// Linux: the parent X11 window (`XEmbed`).
    #[non_exhaustive]
    X11 {
        /// The window id.
        window: u32,
    },
}

/// The window could not be opened. The host then shows no window for the plug-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenFailed;

impl fmt::Display for OpenFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the plug-in window could not be opened")
    }
}

impl std::error::Error for OpenFailed {}

/// A key press that the host saw before the plug-in's window did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct KeyPress {
    /// The character the key types, when it is one.
    pub character: Option<char>,
    /// The VST3 number of a key without a character, else 0: 1 Backspace, 2 Tab, 4 Return,
    /// 6 Escape, 7 Space, 9 End, 10 Home, 11 to 14 the arrows left, up, right and down, 15 Page Up,
    /// 16 Page Down, 19 Enter, 21 Insert, 22 Delete.
    pub code: i16,
    /// Shift is held.
    pub shift: bool,
    /// Alt (Option on a Mac) is held.
    pub alt: bool,
    /// Ctrl is held; on a Mac, Command.
    pub command: bool,
    /// The Control key of a Mac is held.
    pub control: bool,
}

/// A plug-in window. [`crate::Plugin::editor`] makes a new one each time the host opens the
/// plug-in's window; every call comes on the host's UI thread.
///
/// The SDK brings no drawing library: draw with the platform or with any crate that can open a
/// child window. The `hyperion_sdk_window` example draws a slider with plain Windows calls.
///
/// **Experimental on macOS and Linux:** the interface is complete there, but no plug-in window has
/// been run in a host yet.
pub trait Editor: 'static {
    /// The size the window has now, or wants before it is open.
    fn size(&self) -> Size;

    /// Opens the window as a child of `parent`. Keep `host` to read and edit parameters.
    ///
    /// Some hosts never call [`Editor::set_scale`]. When it was not called yet, you can ask
    /// `parent` for its scale here (`GetDpiForWindow` on Windows). When [`Editor::size`] answers
    /// something else afterwards, the SDK asks the host for that size.
    ///
    /// # Errors
    /// [`OpenFailed`] when the window cannot be made.
    fn open(&mut self, parent: ParentWindow, host: EditorHost) -> Result<(), OpenFailed>;

    /// Closes the window: the parent is about to go away. Called once for each successful
    /// [`Editor::open`].
    fn close(&mut self);

    /// Whether the user may resize the window.
    fn resizable(&self) -> bool {
        false
    }

    /// The nearest size the window can have (a smallest size, a fixed shape). The default keeps
    /// the current size unless the window is [resizable](Editor::resizable).
    fn constrain(&self, size: Size) -> Size {
        if self.resizable() { size } else { self.size() }
    }

    /// The host gave the window this size (also before `open`, and as the answer to
    /// [`EditorHost::request_resize`]).
    fn set_size(&mut self, size: Size) {
        let _ = size;
    }

    /// The scale of the screen changed: 1.0 is 96 dpi, 1.5 is 150 %. Hosts on macOS do not call
    /// this. When [`Editor::size`] answers something else afterwards, the SDK asks the host for
    /// that size.
    fn set_scale(&mut self, scale: f64) {
        let _ = scale;
    }

    /// A key press the host offers before it uses the key itself. `true`: the window used it, and
    /// the host does nothing with it. A window with the keyboard focus gets most keys from the
    /// system instead.
    fn key(&mut self, key: KeyPress) -> bool {
        let _ = key;
        false
    }

    /// Called about 60 times a second while the window is open, on Linux only: X11 has no window
    /// timers, so handle your X11 events and redraw here. On Windows and macOS use the timers of
    /// the platform.
    fn idle(&mut self) {}
}

/// An [`Editor`]'s way to the host: parameter values, edits, live signals and its own size. Clones
/// are handles to the same window; they stay on the UI thread.
///
/// Parameters are named by their position in [`crate::Plugin::params`] and use plain values. The
/// host can change them at any time (automation, a loaded preset), so read them again when you
/// draw, for example from a timer.
#[derive(Clone)]
pub struct EditorHost(pub(crate) Rc<HostSide>);

impl fmt::Debug for EditorHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EditorHost").finish_non_exhaustive()
    }
}

impl EditorHost {
    /// The current plain value of a parameter (0 for an unknown index).
    #[must_use]
    pub fn value(&self, index: usize) -> f64 {
        self.0.value(index)
    }

    /// The current value of a parameter as text with its unit (empty for an unknown index).
    #[must_use]
    pub fn text(&self, index: usize) -> String {
        self.0.text(index)
    }

    /// The user starts to change a parameter (mouse down). End it with
    /// [`EditorHost::end_edit`]; hosts record the changes between as one gesture.
    pub fn begin_edit(&self, index: usize) {
        self.0.begin_edit(index);
    }

    /// Sets a parameter to a plain value (clamped to its range) and tells the host. The audio side
    /// gets it with the next block.
    pub fn set_value(&self, index: usize, plain: f64) {
        self.0.set_value(index, plain);
    }

    /// The user is done with the parameter (mouse up).
    pub fn end_edit(&self, index: usize) {
        self.0.end_edit(index);
    }

    /// Asks the host for another window size. The host answers with [`Editor::set_size`], which
    /// may come before this returns or, when it is called from inside an [`Editor`] method, right
    /// after that method. `false`: the host refused.
    #[must_use]
    pub fn request_resize(&self, size: Size) -> bool {
        self.0.request_resize(size)
    }

    /// What the running instance shows in its [`Monitor`]. `None` when it shows nothing or another
    /// type, and in a host that keeps the audio side and the window in different processes. Ask
    /// again each time you draw: the value can change when the host restarts the plug-in.
    #[must_use]
    pub fn monitor<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.0.monitor()?.get()
    }
}

type Slot = Mutex<Option<Arc<dyn Any + Send + Sync>>>;

/// Live signals of a running plug-in for its window: the level of a meter, the data of a display.
///
/// Keep the shared value in the plug-in, write to it in [`crate::Plugin::process`] with atomics or
/// a lock-free queue, and return a clone of the monitor from [`crate::Plugin::monitor`]. The monitor
/// only hands the value to the window. It locks, so never use it in `process`.
///
/// ```
/// use std::sync::Arc;
/// use std::sync::atomic::{AtomicU32, Ordering};
/// use hyperion_plugin_sdk::Monitor;
///
/// /// The level of the last block, as the bits of an `f32`.
/// #[derive(Default)]
/// struct Level(AtomicU32);
///
/// // In `Plugin::new`: the plug-in keeps both.
/// let level = Arc::new(Level::default());
/// let monitor = Monitor::new();
/// monitor.set(Some(level.clone()));
///
/// // In `Plugin::process`:
/// level.0.store(0.5f32.to_bits(), Ordering::Relaxed);
///
/// // The window asks its host for it: `host.monitor::<Level>()`.
/// let shown = monitor.get::<Level>().expect("a level");
/// assert_eq!(f32::from_bits(shown.0.load(Ordering::Relaxed)), 0.5);
/// ```
#[derive(Clone, Default)]
pub struct Monitor(Arc<Slot>);

impl fmt::Debug for Monitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Monitor").finish_non_exhaustive()
    }
}

/// A [`Monitor`] that does not keep the plug-in's signals alive.
pub(crate) struct WeakMonitor(Weak<Slot>);

impl WeakMonitor {
    pub(crate) fn upgrade(&self) -> Option<Monitor> {
        self.0.upgrade().map(Monitor)
    }
}

/// The monitors of the instances in this process, by the number the audio side sends to its
/// controller: the two are joined by messages only, and a message carries no pointer.
static MONITORS: Mutex<Vec<(i64, Weak<Slot>)>> = Mutex::new(Vec::new());

impl Monitor {
    /// A monitor that shows nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Shows `value`; `None` shows nothing. Not for the audio thread.
    pub fn set(&self, value: Option<Arc<dyn Any + Send + Sync>>) {
        // The old value goes after the lock: its drop is the plug-in's code.
        let old = std::mem::replace(&mut *lock(&self.0), value);
        drop(old);
    }

    /// The value shown, when it is a `T`.
    #[must_use]
    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        let value = lock(&self.0).clone();
        value?.downcast().ok()
    }

    /// Gives this monitor a number that [`Monitor::find`] knows while the monitor lives. The
    /// process id in it keeps a controller in another process from finding a stranger.
    pub(crate) fn publish(&self) -> i64 {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let number = (i64::from(std::process::id() & 0x7FFF_FFFF) << 32)
            | i64::from(NEXT.fetch_add(1, Ordering::Relaxed));
        let mut all = lock(&MONITORS);
        all.retain(|(_, monitor)| monitor.strong_count() > 0);
        all.push((number, Arc::downgrade(&self.0)));
        number
    }

    pub(crate) fn find(number: i64) -> Option<WeakMonitor> {
        lock(&MONITORS)
            .iter()
            .find(|(n, _)| *n == number)
            .map(|(_, monitor)| WeakMonitor(monitor.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_scale_and_saturate() {
        assert_eq!(Size::new(100, 33).scaled(1.5), Size::new(150, 50));
        assert_eq!(Size::new(1, 1).scaled(-2.0), Size::new(0, 0));
        assert_eq!(Size::new(1, 1).scaled(f64::NAN), Size::new(0, 0));
    }

    #[test]
    fn a_monitor_is_found_by_its_number_while_it_lives() {
        let monitor = Monitor::new();
        let number = monitor.publish();
        let other = Monitor::new().publish();
        assert_ne!(number, other);
        let found = Monitor::find(number).expect("published");
        assert!(found.upgrade().expect("alive").get::<u32>().is_none());
        monitor.set(Some(Arc::new(7u32)));
        let shown = found.upgrade().expect("alive");
        assert_eq!(shown.get::<u32>().as_deref(), Some(&7));
        assert!(shown.get::<i8>().is_none(), "another type");
        drop((shown, monitor));
        assert!(found.upgrade().is_none());
        assert!(Monitor::find(other).is_none_or(|m| m.upgrade().is_none()));
    }
}
