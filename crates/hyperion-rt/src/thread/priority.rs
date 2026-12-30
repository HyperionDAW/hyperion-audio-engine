//! Ordinary (non-RT) thread priority: [`set_current_thread_priority`].
//!
//! For background and service threads that need a nudge up or down without the RT class of
//! [`promote_current_thread`](super::promote_current_thread): the recording disk writer
//! (`AboveNormal`), log and analysis threads (`BelowNormal`), IR builds (`Idle`). Never for the audio
//! callback or graph workers. Makes a system call: call once at thread start, never per block.
//!
//! The five levels are the five ordinary Windows thread levels (`SetThreadPriority`, -2..2),
//! named after them; Linux and Apple get the nearest nice value and QoS class.
//!
//! | level | Windows `SetThreadPriority` | Linux nice (`setpriority`, this thread) | Apple QoS class |
//! |---|---|---|---|
//! | `Idle` | `LOWEST` (−2) | 10 | `BACKGROUND` |
//! | `BelowNormal` | `BELOW_NORMAL` (−1) | 5 | `UTILITY` |
//! | `Normal` | `NORMAL` (0) | 0 | `DEFAULT` |
//! | `AboveNormal` | `ABOVE_NORMAL` (1) | −5 | `USER_INITIATED` |
//! | `Top` | `HIGHEST` (2) | −10 | `USER_INTERACTIVE` |
//!
//! Linux: lowering is always allowed; raising above the thread's current nice needs
//! `RLIMIT_NICE` or `CAP_SYS_NICE` and fails with [`PriorityError::Denied`] otherwise (the thread
//! keeps its priority, callers log and carry on).

use core::fmt;

/// An ordinary thread priority level (see the [module docs](self) for the OS mapping).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ThreadPriority {
    /// Idle-time work (IR builds, prefetch).
    Idle,
    /// Below normal (log writer, analysis).
    BelowNormal,
    /// The OS default.
    Normal,
    /// Above normal (recording disk writer).
    AboveNormal,
    /// Top non-RT level (MIDI clock sender).
    Top,
}

impl ThreadPriority {
    /// All levels, lowest first.
    pub const ALL: [Self; 5] = [
        Self::Idle,
        Self::BelowNormal,
        Self::Normal,
        Self::AboveNormal,
        Self::Top,
    ];

    /// The Windows `SetThreadPriority` value.
    pub const fn windows_level(self) -> i32 {
        match self {
            Self::Idle => -2,
            Self::BelowNormal => -1,
            Self::Normal => 0,
            Self::AboveNormal => 1,
            Self::Top => 2,
        }
    }

    /// The Linux nice value.
    pub const fn linux_nice(self) -> i32 {
        match self {
            Self::Idle => 10,
            Self::BelowNormal => 5,
            Self::Normal => 0,
            Self::AboveNormal => -5,
            Self::Top => -10,
        }
    }
}

/// Why [`set_current_thread_priority`] failed. The thread keeps its previous priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityError {
    /// No priority mechanism on this platform (or under Miri).
    Unsupported,
    /// The OS refused a raise (Linux without `RLIMIT_NICE` / `CAP_SYS_NICE`).
    Denied,
    /// Another OS failure.
    Os {
        /// Failing call.
        call: &'static str,
        /// OS error code (`GetLastError` / `errno`).
        code: i32,
    },
}

impl fmt::Display for PriorityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("thread priority is not supported on this platform"),
            Self::Denied => f.write_str("the OS refused to raise the thread priority"),
            Self::Os { call, code } => write!(f, "{call} failed (OS error {code})"),
        }
    }
}

impl std::error::Error for PriorityError {}

/// Sets the calling thread's ordinary scheduling priority. Not RT-safe (system call); for non-RT
/// threads only. The level stays until changed again or the thread ends.
pub fn set_current_thread_priority(level: ThreadPriority) -> Result<(), PriorityError> {
    imp::set(level)
}

/// The calling thread's ordinary priority level as last set by the OS, when it maps exactly to
/// one of the [`ThreadPriority`] levels (Windows: `GetThreadPriority`; Linux: the thread's nice;
/// Apple: its QoS class). `None` when unreadable or between levels.
pub fn current_thread_priority_level() -> Option<ThreadPriority> {
    imp::get()
}

#[cfg(all(windows, not(miri)))]
mod imp {
    use super::{PriorityError, ThreadPriority};
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, SetThreadPriority,
    };

    pub(super) fn set(level: ThreadPriority) -> Result<(), PriorityError> {
        // SAFETY: FFI call on the current-thread pseudo handle, which is always valid.
        if unsafe { SetThreadPriority(GetCurrentThread(), level.windows_level()) } != 0 {
            return Ok(());
        }
        // SAFETY: FFI call without arguments; reads this thread's last error.
        let code = unsafe { GetLastError() };
        Err(PriorityError::Os {
            call: "SetThreadPriority",
            code: code.cast_signed(),
        })
    }

    pub(super) fn get() -> Option<ThreadPriority> {
        // SAFETY: FFI call on the current-thread pseudo handle, which is always valid.
        let value = unsafe { GetThreadPriority(GetCurrentThread()) };
        // `THREAD_PRIORITY_ERROR_RETURN` is `MAXLONG`.
        if value == i32::MAX {
            return None;
        }
        ThreadPriority::ALL
            .into_iter()
            .find(|l| l.windows_level() == value)
    }
}

#[cfg(all(target_os = "linux", not(miri)))]
mod imp {
    use super::{PriorityError, ThreadPriority};

    fn tid() -> libc::id_t {
        // SAFETY: FFI call without arguments; always succeeds.
        unsafe { libc::gettid() }.cast_unsigned()
    }

    pub(super) fn set(level: ThreadPriority) -> Result<(), PriorityError> {
        // SAFETY: FFI call with this thread's id; changes only this thread's nice.
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid(), level.linux_nice()) } == 0 {
            return Ok(());
        }
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if code == libc::EACCES || code == libc::EPERM {
            return Err(PriorityError::Denied);
        }
        Err(PriorityError::Os {
            call: "setpriority",
            code,
        })
    }

    pub(super) fn get() -> Option<ThreadPriority> {
        // SAFETY: `__errno_location` returns this thread's valid errno slot; cleared because
        // `-1` is also a valid nice.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: FFI call with this thread's id.
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, tid()) };
        if nice == -1 && std::io::Error::last_os_error().raw_os_error() != Some(0) {
            return None;
        }
        ThreadPriority::ALL
            .into_iter()
            .find(|l| l.linux_nice() == nice)
    }
}

#[cfg(all(target_vendor = "apple", not(miri)))]
mod imp {
    use super::{PriorityError, ThreadPriority};
    use libc::{c_int, qos_class_t};

    fn class(level: ThreadPriority) -> qos_class_t {
        match level {
            ThreadPriority::Idle => qos_class_t::QOS_CLASS_BACKGROUND,
            ThreadPriority::BelowNormal => qos_class_t::QOS_CLASS_UTILITY,
            ThreadPriority::Normal => qos_class_t::QOS_CLASS_DEFAULT,
            ThreadPriority::AboveNormal => qos_class_t::QOS_CLASS_USER_INITIATED,
            ThreadPriority::Top => qos_class_t::QOS_CLASS_USER_INTERACTIVE,
        }
    }

    pub(super) fn set(level: ThreadPriority) -> Result<(), PriorityError> {
        // SAFETY: FFI call that changes only the calling thread's QoS class.
        let rc = unsafe { libc::pthread_set_qos_class_self_np(class(level), 0) };
        if rc == 0 {
            Ok(())
        } else {
            Err(PriorityError::Os {
                call: "pthread_set_qos_class_self_np",
                code: rc,
            })
        }
    }

    pub(super) fn get() -> Option<ThreadPriority> {
        let mut current = qos_class_t::QOS_CLASS_UNSPECIFIED;
        let mut relative: c_int = 0;
        // SAFETY: FFI call on this thread with two valid out pointers.
        let rc = unsafe {
            libc::pthread_get_qos_class_np(
                libc::pthread_self(),
                &raw mut current,
                &raw mut relative,
            )
        };
        if rc != 0 {
            return None;
        }
        ThreadPriority::ALL
            .into_iter()
            .find(|l| class(*l) as u32 == current as u32)
    }
}

#[cfg(any(miri, not(any(windows, target_os = "linux", target_vendor = "apple"))))]
mod imp {
    use super::{PriorityError, ThreadPriority};

    pub(super) fn set(_: ThreadPriority) -> Result<(), PriorityError> {
        Err(PriorityError::Unsupported)
    }

    pub(super) fn get() -> Option<ThreadPriority> {
        None
    }
}

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// Runs `f` on a fresh thread so the test thread's priority is never changed.
    fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::spawn(f).join().unwrap()
    }

    #[test]
    fn levels_are_ordered_and_map_monotonically() {
        let levels = ThreadPriority::ALL;
        assert!(levels.windows(2).all(|w| w[0] < w[1]));
        assert!(
            levels
                .windows(2)
                .all(|w| w[0].windows_level() < w[1].windows_level())
        );
        assert!(
            levels
                .windows(2)
                .all(|w| w[0].linux_nice() > w[1].linux_nice())
        );
        assert_eq!(ThreadPriority::Normal.windows_level(), 0);
        assert_eq!(ThreadPriority::Normal.linux_nice(), 0);
        assert_eq!(
            ThreadPriority::AboveNormal.windows_level(),
            1,
            "legacy recording writer: high"
        );
    }

    #[test]
    fn errors_display() {
        assert!(
            PriorityError::Unsupported
                .to_string()
                .contains("not supported")
        );
        assert!(PriorityError::Denied.to_string().contains("refused"));
        let os = PriorityError::Os {
            call: "SetThreadPriority",
            code: 5,
        };
        assert_eq!(os.to_string(), "SetThreadPriority failed (OS error 5)");
    }

    #[cfg(all(windows, not(miri)))]
    #[test]
    fn every_level_is_set_and_read_back_on_windows() {
        on_thread(|| {
            assert_eq!(
                current_thread_priority_level(),
                Some(ThreadPriority::Normal)
            );
            for level in ThreadPriority::ALL {
                set_current_thread_priority(level).unwrap();
                assert_eq!(current_thread_priority_level(), Some(level));
            }
        });
    }

    #[cfg(all(any(target_os = "linux", target_vendor = "apple"), not(miri)))]
    #[test]
    fn lowering_is_always_allowed() {
        on_thread(|| {
            set_current_thread_priority(ThreadPriority::BelowNormal).unwrap();
            assert_eq!(
                current_thread_priority_level(),
                Some(ThreadPriority::BelowNormal)
            );
        });
    }

    #[cfg(any(miri, not(any(windows, target_os = "linux", target_vendor = "apple"))))]
    #[test]
    fn unsupported_targets_say_so() {
        assert_eq!(
            set_current_thread_priority(ThreadPriority::AboveNormal),
            Err(PriorityError::Unsupported)
        );
    }

    #[test]
    fn other_threads_are_untouched() {
        let before = current_thread_priority_level();
        on_thread(|| {
            let _ = set_current_thread_priority(ThreadPriority::Idle);
        });
        assert_eq!(current_thread_priority_level(), before);
    }
}
