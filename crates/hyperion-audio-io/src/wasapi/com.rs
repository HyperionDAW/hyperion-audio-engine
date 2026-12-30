//! COM plumbing for the WASAPI backend: apartment lifetime, helper threads, wave-format
//! translation, device properties, Win32 events and error mapping.

use core::ffi::c_void;

use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED,
    AUDCLNT_E_UNSUPPORTED_FORMAT, IMMDevice, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CO_MTA_USAGE_COOKIE, COINIT_MULTITHREADED, CoDecrementMTAUsage, CoIncrementMTAUsage,
    CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::GUID;

use super::plan::WaveFormat;
use crate::AudioIoError;

/// `WAVE_FORMAT_PCM`.
const WAVE_FORMAT_PCM: u16 = 1;
/// `WAVE_FORMAT_IEEE_FLOAT`.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE`.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_PCM`.
const SUBTYPE_PCM: GUID = GUID::from_u128(0x0000_0001_0000_0010_8000_00aa_0038_9b71);
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);
/// Extra bytes of `WAVEFORMATEXTENSIBLE` after its `WAVEFORMATEX` header (`cbSize`).
const EXTENSIBLE_EXTRA: u16 = 22;
/// `PKEY_Device_FriendlyName`.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c_254e_df1c_4efd_8020_67d1_46a8_50e0),
    pid: 14,
};

/// Keeps the process-wide multithreaded apartment alive while held, so MTA objects stay valid
/// even when no thread currently has COM initialised.
#[derive(Debug)]
pub(crate) struct MtaUsage(CO_MTA_USAGE_COOKIE);

// SAFETY: the cookie is an opaque process-wide token; `CoDecrementMTAUsage` may be called from
// any thread.
unsafe impl Send for MtaUsage {}
// SAFETY: as above; the token is never used through a shared reference.
unsafe impl Sync for MtaUsage {}

impl MtaUsage {
    /// Increments the MTA usage count.
    pub(crate) fn new() -> Result<Self, AudioIoError> {
        // SAFETY: plain COM call without pointers; balanced by `Drop`.
        unsafe { CoIncrementMTAUsage() }
            .map(Self)
            .map_err(|err| hr_error("CoIncrementMTAUsage", &err))
    }
}

impl Drop for MtaUsage {
    fn drop(&mut self) {
        // SAFETY: the cookie came from `CoIncrementMTAUsage` and is released exactly once.
        let _ = unsafe { CoDecrementMTAUsage(self.0) };
    }
}

/// COM initialisation of the current thread in the MTA, undone on drop. Not `Send`.
#[derive(Debug)]
pub(crate) struct ComThread {
    _not_send: core::marker::PhantomData<*const ()>,
}

impl ComThread {
    /// Joins the MTA. Fails on a thread that is already single-threaded (STA).
    pub(crate) fn enter() -> Result<Self, AudioIoError> {
        // SAFETY: no reserved pointer; balanced by `CoUninitialize` in `Drop` on success.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Err(AudioIoError::Backend {
                code: i64::from(hr.0.cast_unsigned()),
                message: "COM is single-threaded on this thread".into(),
            });
        }
        hr.ok().map_err(|err| hr_error("CoInitializeEx", &err))?;
        Ok(Self {
            _not_send: core::marker::PhantomData,
        })
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        // SAFETY: matches the successful `CoInitializeEx` of `enter` on this thread.
        unsafe { CoUninitialize() };
    }
}

/// Runs `f` on a fresh thread that joined the MTA and returns its result. Lets callers on STA
/// threads (UI) use the MMDevice API safely.
pub(crate) fn on_mta_thread<T: Send>(
    f: impl FnOnce() -> Result<T, AudioIoError> + Send,
) -> Result<T, AudioIoError> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("hyperion-wasapi-com".into())
            .spawn_scoped(scope, || {
                let _com = ComThread::enter()?;
                f()
            })
            .map_err(|err| AudioIoError::Backend {
                code: i64::from(err.raw_os_error().unwrap_or(-1)),
                message: format!("cannot start a COM helper thread: {err}"),
            })?;
        worker.join().unwrap_or_else(|_| {
            Err(AudioIoError::Backend {
                code: -1,
                message: "WASAPI helper thread panicked".into(),
            })
        })
    })
}

/// Holds a COM object created in the MTA so it can move between threads.
#[derive(Debug, Clone)]
pub(crate) struct Mta<T>(pub(crate) T);

// SAFETY: the wrapped objects are MMDevice API objects created on MTA threads. They are
// free-threaded inside the MTA, the backend keeps the MTA alive with `MtaUsage` and only calls them
// from threads that joined the MTA (`on_mta_thread`, device threads).
unsafe impl<T> Send for Mta<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for Mta<T> {}

/// An auto-reset Win32 event, closed on drop.
#[derive(Debug)]
pub(crate) struct Event(HANDLE);

// SAFETY: kernel event handles may be used and closed from any thread.
unsafe impl Send for Event {}
// SAFETY: `SetEvent`/`WaitFor*` on the same handle from several threads is allowed.
unsafe impl Sync for Event {}

impl Event {
    /// Creates an unsignalled auto-reset event.
    pub(crate) fn new() -> Result<Self, AudioIoError> {
        // SAFETY: default security, unnamed; the handle is owned by the returned value.
        unsafe { CreateEventW(None, false, false, None) }
            .map(Self)
            .map_err(|err| hr_error("CreateEventW", &err))
    }

    /// The raw handle (valid while `self` lives).
    pub(crate) fn handle(&self) -> HANDLE {
        self.0
    }

    /// Signals the event.
    pub(crate) fn set(&self) {
        // SAFETY: valid handle owned by `self`.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// A `CoTaskMemAlloc`ated pointer, freed on drop.
#[derive(Debug)]
pub(crate) struct TaskMem<T>(pub(crate) *mut T);

impl<T> Drop for TaskMem<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a COM API that allocates with `CoTaskMemAlloc`.
            unsafe { CoTaskMemFree(Some(self.0.cast::<c_void>().cast_const())) };
        }
    }
}

/// Maps a COM error to an [`AudioIoError`].
pub(crate) fn hr_error(context: &str, err: &windows::core::Error) -> AudioIoError {
    let code = err.code();
    if code == AUDCLNT_E_DEVICE_IN_USE || code == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        return AudioIoError::DeviceBusy(format!("{context}: {}", err.message()));
    }
    if code == AUDCLNT_E_UNSUPPORTED_FORMAT {
        return AudioIoError::InvalidConfig(format!("{context}: format not supported"));
    }
    if code == AUDCLNT_E_DEVICE_INVALIDATED {
        return AudioIoError::DeviceNotFound(format!("{context}: device invalidated"));
    }
    AudioIoError::Backend {
        code: i64::from(code.0.cast_unsigned()),
        message: format!("{context}: {}", err.message()),
    }
}

/// Builds the Windows structure for `format` (`WAVEFORMATEXTENSIBLE` layout; a plain
/// `WAVEFORMATEX` when the format allows it, with `cbSize = 0`).
pub(crate) fn to_waveformat(format: &WaveFormat) -> WAVEFORMATEXTENSIBLE {
    let extensible = format.needs_extensible();
    let tag = if extensible {
        WAVE_FORMAT_EXTENSIBLE
    } else if format.float {
        WAVE_FORMAT_IEEE_FLOAT
    } else {
        WAVE_FORMAT_PCM
    };
    #[allow(clippy::cast_possible_truncation)] // block align of ≤ 65535 channels × 8 bytes fits
    let block_align = format.block_align() as u16;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: tag,
            nChannels: format.channels,
            nSamplesPerSec: format.sample_rate,
            nAvgBytesPerSec: format.bytes_per_second(),
            nBlockAlign: block_align,
            wBitsPerSample: format.container_bits,
            cbSize: if extensible { EXTENSIBLE_EXTRA } else { 0 },
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: format.valid_bits,
        },
        dwChannelMask: format.channel_mask,
        SubFormat: if format.float {
            SUBTYPE_IEEE_FLOAT
        } else {
            SUBTYPE_PCM
        },
    }
}

/// Reads a format the system returned (`GetMixFormat`, closest match).
///
/// # Safety
/// `ptr` must be null or point to a valid `WAVEFORMATEX` whose `cbSize` bytes of extension are
/// readable.
pub(crate) unsafe fn from_waveformat(ptr: *const WAVEFORMATEX) -> Option<WaveFormat> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller contract; the structure is packed, so read it unaligned.
    let base = unsafe { ptr.read_unaligned() };
    let tag = base.wFormatTag;
    let container_bits = base.wBitsPerSample;
    let mut format = WaveFormat {
        channels: base.nChannels,
        sample_rate: base.nSamplesPerSec,
        container_bits,
        valid_bits: container_bits,
        float: tag == WAVE_FORMAT_IEEE_FLOAT,
        channel_mask: 0,
    };
    match tag {
        WAVE_FORMAT_PCM | WAVE_FORMAT_IEEE_FLOAT => {}
        WAVE_FORMAT_EXTENSIBLE if base.cbSize >= EXTENSIBLE_EXTRA => {
            // SAFETY: `cbSize` says the extensible tail is present (caller contract).
            let ext = unsafe { ptr.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
            let sub = ext.SubFormat;
            format.float = sub == SUBTYPE_IEEE_FLOAT;
            if !format.float && sub != SUBTYPE_PCM {
                return None;
            }
            // SAFETY: every union member is a `u16`; reading any of them is defined.
            let valid = unsafe { ext.Samples.wValidBitsPerSample };
            if valid != 0 {
                format.valid_bits = valid;
            }
            format.channel_mask = ext.dwChannelMask;
        }
        _ => return None,
    }
    Some(format)
}

/// Endpoint id string of `device`.
pub(crate) fn device_id(device: &IMMDevice) -> Result<String, AudioIoError> {
    // SAFETY: plain COM call; the returned string is owned by us and freed below.
    let id = unsafe { device.GetId() }.map_err(|err| hr_error("IMMDevice::GetId", &err))?;
    let _free = TaskMem(id.0);
    // SAFETY: `GetId` returns a NUL-terminated UTF-16 string.
    unsafe { id.to_string() }.map_err(|_| AudioIoError::Backend {
        code: -1,
        message: "device id is not valid UTF-16".into(),
    })
}

/// Friendly name of `device` ("Speakers (Realtek(R) Audio)"), or `None` if unavailable.
pub(crate) fn device_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: plain COM calls; the PROPVARIANT is cleared before returning.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
        let inner = &value.Anonymous.Anonymous;
        let name = if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
            inner.Anonymous.pwszVal.to_string().ok()
        } else {
            None
        };
        let _ = PropVariantClear(&raw mut value);
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(format: WaveFormat) -> WaveFormat {
        let raw = to_waveformat(&format);
        // SAFETY: `raw` is a complete WAVEFORMATEXTENSIBLE.
        unsafe { from_waveformat((&raw const raw).cast::<WAVEFORMATEX>()) }.unwrap()
    }

    #[test]
    fn wave_formats_round_trip_through_the_windows_layout() {
        let f32 = WaveFormat {
            channels: 2,
            sample_rate: 48_000,
            container_bits: 32,
            valid_bits: 32,
            float: true,
            channel_mask: 3,
        };
        assert_eq!(round_trip(f32), f32);
        let raw = to_waveformat(&f32);
        assert_eq!({ raw.Format.wFormatTag }, WAVE_FORMAT_EXTENSIBLE);
        assert_eq!({ raw.Format.cbSize }, 22);
        assert_eq!({ raw.Format.nBlockAlign }, 8);
        assert_eq!({ raw.Format.nAvgBytesPerSec }, 384_000);

        let i24in32 = WaveFormat {
            channels: 8,
            valid_bits: 24,
            float: false,
            channel_mask: 0xFF,
            ..f32
        };
        assert_eq!(round_trip(i24in32), i24in32);

        // Stereo 16-bit PCM uses the plain header; the mask is not carried.
        let i16 = WaveFormat {
            container_bits: 16,
            valid_bits: 16,
            float: false,
            channel_mask: 0,
            ..f32
        };
        let raw = to_waveformat(&i16);
        assert_eq!({ raw.Format.wFormatTag }, WAVE_FORMAT_PCM);
        assert_eq!({ raw.Format.cbSize }, 0);
        assert_eq!(round_trip(i16), i16);
    }

    #[test]
    fn unknown_formats_are_rejected() {
        let mut raw = to_waveformat(&WaveFormat {
            channels: 2,
            sample_rate: 44_100,
            container_bits: 16,
            valid_bits: 16,
            float: false,
            channel_mask: 0,
        });
        raw.Format.wFormatTag = 0x55; // MP3
        // SAFETY: complete structure.
        assert!(unsafe { from_waveformat((&raw const raw).cast()) }.is_none());
        // SAFETY: null is allowed.
        assert!(unsafe { from_waveformat(core::ptr::null()) }.is_none());
    }

    #[test]
    fn com_helper_threads_join_the_mta() {
        let _mta = MtaUsage::new().unwrap();
        let value = on_mta_thread(|| Ok(7)).unwrap();
        assert_eq!(value, 7);
        let err = on_mta_thread::<()>(|| Err(AudioIoError::Unsupported)).unwrap_err();
        assert_eq!(err, AudioIoError::Unsupported);
    }

    #[test]
    fn events_signal() {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;
        let event = Event::new().unwrap();
        event.set();
        // SAFETY: valid handle.
        let first = unsafe { WaitForSingleObject(event.handle(), 0) };
        assert_eq!(first, WAIT_OBJECT_0);
        // Auto-reset: the wait consumed the signal.
        // SAFETY: valid handle.
        let second = unsafe { WaitForSingleObject(event.handle(), 0) };
        assert_ne!(second, WAIT_OBJECT_0);
    }
}
