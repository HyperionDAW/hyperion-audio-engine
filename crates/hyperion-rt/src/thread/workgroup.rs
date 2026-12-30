//! [`AudioWorkgroup`]: the audio device's `os_workgroup_t` (Apple, macOS 11+ / iOS 14+), which RT
//! threads join so the scheduler treats them and the device's IO thread as one deadline group.
//! The type exists on every target so callers need no `cfg`; it can only be created on Apple.

use core::fmt;
#[cfg(target_vendor = "apple")]
use core::{ffi::c_void, marker::PhantomData, ptr::NonNull};

/// A retained `os_workgroup_t`. `Clone` retains, `Drop` releases; `Send + Sync` (workgroup
/// objects are reference-counted and thread-safe). Created by the CoreAudio backend from
/// `kAudioDevicePropertyIOThreadOSWorkgroup` with `AudioWorkgroup::from_retained` and handed to
/// [`promote_current_thread_in`](super::promote_current_thread_in) /
/// [`RtWorkerPool::set_audio_group`](crate::pool::RtWorkerPool::set_audio_group).
pub struct AudioWorkgroup {
    #[cfg(target_vendor = "apple")]
    raw: NonNull<c_void>,
    #[cfg(not(target_vendor = "apple"))]
    _private: (),
}

// SAFETY: os_workgroup objects are reference-counted OS objects usable from any thread; joining
// and leaving are per-thread operations done by `Membership`, which is not `Send`.
#[cfg(target_vendor = "apple")]
unsafe impl Send for AudioWorkgroup {}
// SAFETY: as above; `&AudioWorkgroup` only allows retain and join.
#[cfg(target_vendor = "apple")]
unsafe impl Sync for AudioWorkgroup {}

#[cfg(target_vendor = "apple")]
mod ffi {
    use core::ffi::{c_int, c_void};

    /// `os_workgroup_join_token_s`. The SDK header gives `uint32_t sig` plus 36 opaque bytes on
    /// LP64; the buffer is deliberately larger and 8-aligned, the OS writes only its own size.
    #[repr(C, align(8))]
    #[allow(dead_code)] // filled and read by the OS
    pub(super) struct JoinToken {
        sig: u32,
        opaque: [u8; 60],
    }

    impl JoinToken {
        pub(super) const fn zeroed() -> Self {
            Self {
                sig: 0,
                opaque: [0; 60],
            }
        }
    }

    // SAFETY: signatures from <os/object.h> and <os/workgroup_object.h> (libSystem, macOS 11+).
    unsafe extern "C" {
        pub(super) fn os_retain(object: *mut c_void) -> *mut c_void;
        pub(super) fn os_release(object: *mut c_void);
        pub(super) fn os_workgroup_join(wg: *mut c_void, token: *mut JoinToken) -> c_int;
        pub(super) fn os_workgroup_leave(wg: *mut c_void, token: *mut JoinToken);
    }
}

#[cfg(target_vendor = "apple")]
impl AudioWorkgroup {
    /// Takes ownership of one retain count of `raw` (released on drop).
    ///
    /// # Safety
    /// `raw` must be a valid `os_workgroup_t` carrying a retain count the caller gives up, as
    /// returned by `AudioObjectGetPropertyData(kAudioDevicePropertyIOThreadOSWorkgroup)`.
    pub unsafe fn from_retained(raw: NonNull<c_void>) -> Self {
        Self { raw }
    }

    /// The `os_workgroup_t` (still owned by `self`).
    pub fn as_raw(&self) -> *mut c_void {
        self.raw.as_ptr()
    }

    /// Joins the calling thread. `Err` carries the `os_workgroup_join` error code
    /// (see [`crate::sched_plan::workgroup_join_outcome`]).
    pub(super) fn join(&self) -> Result<Membership, i32> {
        let mut token = ffi::JoinToken::zeroed();
        // SAFETY: `raw` is a valid retained workgroup; `token` is a writable buffer at least as
        // large as the SDK's token.
        let code = unsafe { ffi::os_workgroup_join(self.raw.as_ptr(), &raw mut token) };
        if code == 0 {
            Ok(Membership {
                workgroup: self.clone(),
                token,
                _not_send: PhantomData,
            })
        } else {
            Err(code)
        }
    }
}

#[cfg(target_vendor = "apple")]
impl Clone for AudioWorkgroup {
    fn clone(&self) -> Self {
        // SAFETY: `raw` is a valid retained OS object.
        unsafe { ffi::os_retain(self.raw.as_ptr()) };
        Self { raw: self.raw }
    }
}

#[cfg(target_vendor = "apple")]
impl Drop for AudioWorkgroup {
    fn drop(&mut self) {
        // SAFETY: releases the retain count this value owns.
        unsafe { ffi::os_release(self.raw.as_ptr()) };
    }
}

#[cfg(not(target_vendor = "apple"))]
impl Clone for AudioWorkgroup {
    fn clone(&self) -> Self {
        Self { _private: () }
    }
}

impl fmt::Debug for AudioWorkgroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("AudioWorkgroup");
        #[cfg(target_vendor = "apple")]
        d.field("raw", &self.raw);
        d.finish()
    }
}

/// The calling thread's membership in a workgroup; leaves on drop. Not `Send`: `os_workgroup_leave`
/// must run on the joining thread with the same workgroup (libdispatch aborts otherwise), which is
/// why it holds its own retained workgroup. The token is moved by value; libdispatch keeps plain
/// values in it (signature, thread port, workgroup pointers), not its own address. To confirm on
/// a Mac.
#[cfg(target_vendor = "apple")]
pub(super) struct Membership {
    workgroup: AudioWorkgroup,
    token: ffi::JoinToken,
    _not_send: PhantomData<*const ()>,
}

#[cfg(target_vendor = "apple")]
impl Drop for Membership {
    fn drop(&mut self) {
        // SAFETY: same thread (not `Send`), same workgroup and the token its join wrote.
        unsafe { ffi::os_workgroup_leave(self.workgroup.as_raw(), &raw mut self.token) };
    }
}

#[cfg(target_vendor = "apple")]
impl fmt::Debug for Membership {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Membership")
            .field("workgroup", &self.workgroup)
            .finish_non_exhaustive()
    }
}
