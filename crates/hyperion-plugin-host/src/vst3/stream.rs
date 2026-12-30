//! The in-memory `IBStream` the host hands to plugins for their state (`getState` / `setState`,
//! `setComponentState`), with `ISizeableStream`.
//!
//! The object is laid out by hand so that it also reads correctly to plugins that look inside
//! the stream object instead of calling it. Plugins built with some older frameworks query the
//! stream for `IBStream` and then treat the object as the VST3 SDK's own `MemoryStream` class,
//! reading its data pointer and size fields directly (some faulted in `setState`
//! on the previous layout; the legacy host used the SDK class, so they worked there).
//! Two generations of that class exist, so both field placements are kept up to date:
//!
//! | offset | SDK class without `ISizeableStream` | SDK class with it | here |
//! |---|---|---|---|
//! | 0x00 | `IBStream` vtable | `IBStream` vtable | `IBStream` vtable |
//! | 0x08 | reference count | `ISizeableStream` vtable | `ISizeableStream` vtable |
//! | 0x10 | data pointer | reference count | data pointer |
//! | 0x18 | allocated size | data pointer | data pointer |
//! | 0x20 | stream size | allocated size | stream size |
//! | 0x28 | cursor | stream size | stream size |
//!
//! Main-thread object: not shared between threads while a plugin call runs (the SDK class is not
//! thread safe either). The handle owns one reference; a plugin that keeps the stream keeps it
//! alive with `addRef`.

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

use vst3::Steinberg::IBStream_::IStreamSeekMode_;
use vst3::Steinberg::{
    FUnknown, FUnknown_iid, FUnknownVtbl, IBStream, IBStream_iid, IBStreamVtbl, ISizeableStream,
    ISizeableStream_iid, ISizeableStreamVtbl, TUID, int32, int64, kInvalidArgument, kNoInterface,
    kOutOfMemory, kResultOk, tresult, uint32,
};

/// Largest stream a plugin can grow to (by writing or `setStreamSize`): 1 GiB. A larger request is
/// refused with `kOutOfMemory` instead of letting a bad size abort the host.
pub(crate) const MAX_STREAM_BYTES: usize = 1 << 30;

/// The COM object. `#[repr(C)]`: the first six fields are the layout described in the module
/// documentation and must not move.
#[repr(C)]
struct RawStream {
    stream_vtbl: *const IBStreamVtbl,
    sizeable_vtbl: *const ISizeableStreamVtbl,
    /// Data pointer where the SDK class without `ISizeableStream` keeps it.
    memory_old: *mut u8,
    /// Data pointer where the SDK class with `ISizeableStream` keeps it.
    memory_new: *mut u8,
    /// Stream size where the SDK class without `ISizeableStream` keeps it.
    size_old: i64,
    /// Stream size where the SDK class with `ISizeableStream` keeps it.
    size_new: i64,
    refs: AtomicU32,
    cursor: usize,
    bytes: Vec<u8>,
}

impl RawStream {
    /// Sets the content length to `len` (new bytes are zero) without panicking or aborting: a
    /// length over `MAX_STREAM_BYTES`, or memory the system cannot give, is `kOutOfMemory`.
    fn set_len(&mut self, len: usize) -> Result<(), tresult> {
        if len > MAX_STREAM_BYTES {
            return Err(kOutOfMemory);
        }
        if let Some(more) = len.checked_sub(self.bytes.len()) {
            self.bytes.try_reserve(more).map_err(|_| kOutOfMemory)?;
        }
        self.bytes.resize(len, 0);
        self.sync();
        Ok(())
    }

    /// Re-publishes the data pointer and size after the byte vector changed.
    fn sync(&mut self) {
        let memory = if self.bytes.is_empty() {
            core::ptr::null_mut()
        } else {
            self.bytes.as_mut_ptr()
        };
        let size = i64::try_from(self.bytes.len()).unwrap_or(i64::MAX);
        self.memory_old = memory;
        self.memory_new = memory;
        self.size_old = size;
        self.size_new = size;
    }
}

const SIZEABLE_OFFSET: usize = core::mem::offset_of!(RawStream, sizeable_vtbl);

static STREAM_VTBL: IBStreamVtbl = IBStreamVtbl {
    base: FUnknownVtbl {
        queryInterface: stream_query_interface,
        addRef: stream_add_ref,
        release: stream_release,
    },
    read: stream_read,
    write: stream_write,
    seek: stream_seek,
    tell: stream_tell,
};

static SIZEABLE_VTBL: ISizeableStreamVtbl = ISizeableStreamVtbl {
    base: FUnknownVtbl {
        queryInterface: sizeable_query_interface,
        addRef: sizeable_add_ref,
        release: sizeable_release,
    },
    getStreamSize: sizeable_get_size,
    setStreamSize: sizeable_set_size,
};

/// Growable in-memory stream for plugin state; owns one reference to the COM object.
pub(crate) struct MemoryStream {
    raw: *mut RawStream,
}

impl core::fmt::Debug for MemoryStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MemoryStream")
            .field("len", &self.raw().bytes.len())
            .finish()
    }
}

impl Default for MemoryStream {
    fn default() -> Self {
        Self::with_bytes(&[])
    }
}

impl MemoryStream {
    /// A stream positioned at 0 over a copy of `bytes`.
    pub(crate) fn with_bytes(bytes: &[u8]) -> Self {
        let mut raw = Box::new(RawStream {
            stream_vtbl: &raw const STREAM_VTBL,
            sizeable_vtbl: &raw const SIZEABLE_VTBL,
            memory_old: core::ptr::null_mut(),
            memory_new: core::ptr::null_mut(),
            size_old: 0,
            size_new: 0,
            refs: AtomicU32::new(1),
            cursor: 0,
            bytes: bytes.to_vec(),
        });
        raw.sync();
        Self {
            raw: Box::into_raw(raw),
        }
    }

    fn raw(&self) -> &RawStream {
        // SAFETY: the handle's reference keeps the object alive; no plugin call runs while the
        // host reads it (main-thread object, see the module documentation).
        unsafe { &*self.raw }
    }

    /// The `IBStream` interface pointer for plugin calls (borrowed: valid while `self` lives).
    pub(crate) fn as_ptr(&self) -> *mut IBStream {
        self.raw.cast()
    }

    /// The whole stream content.
    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.raw().bytes.clone()
    }

    /// Moves the cursor back to the start.
    pub(crate) fn rewind(&self) {
        // SAFETY: as in `raw`; the cursor is plain data of the live object.
        unsafe { (*self.raw).cursor = 0 };
    }
}

impl Drop for MemoryStream {
    fn drop(&mut self) {
        // SAFETY: releases the handle's own reference.
        unsafe { stream_release(self.raw.cast()) };
    }
}

/// The object behind an `IBStream` pointer.
fn from_stream(this: *mut IBStream) -> *mut RawStream {
    this.cast()
}

/// The object behind an `ISizeableStream` pointer (the second vtable slot).
fn from_sizeable(this: *mut ISizeableStream) -> *mut RawStream {
    this.cast::<u8>().wrapping_sub(SIZEABLE_OFFSET).cast()
}

fn same_iid(iid: *const TUID, known: &TUID) -> bool {
    // SAFETY: the plugin passes a pointer to 16 bytes (checked for null by the caller).
    !iid.is_null() && unsafe { *iid } == *known
}

unsafe fn query(this: *mut RawStream, iid: *const TUID, obj: *mut *mut c_void) -> tresult {
    if obj.is_null() {
        return kInvalidArgument;
    }
    let found: *mut c_void = if same_iid(iid, &IBStream_iid) || same_iid(iid, &FUnknown_iid) {
        this.cast()
    } else if same_iid(iid, &ISizeableStream_iid) {
        this.cast::<u8>().wrapping_add(SIZEABLE_OFFSET).cast()
    } else {
        // SAFETY: non-null out-pointer from the plugin.
        unsafe { *obj = core::ptr::null_mut() };
        return kNoInterface;
    };
    // SAFETY: `this` is live (the caller holds a reference); the new reference is the caller's.
    unsafe {
        (*this).refs.fetch_add(1, Ordering::Relaxed);
        *obj = found;
    }
    kResultOk
}

unsafe fn add_ref(this: *mut RawStream) -> uint32 {
    // SAFETY: the caller holds a reference.
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe fn release(this: *mut RawStream) -> uint32 {
    // SAFETY: the caller holds a reference.
    let left = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) } - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; the object came from `Box::into_raw`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

unsafe extern "system" fn stream_query_interface(
    this: *mut FUnknown,
    iid: *const TUID,
    obj: *mut *mut c_void,
) -> tresult {
    // SAFETY: `this` is our `IBStream` pointer.
    unsafe { query(from_stream(this.cast()), iid, obj) }
}

unsafe extern "system" fn stream_add_ref(this: *mut FUnknown) -> uint32 {
    // SAFETY: as above.
    unsafe { add_ref(from_stream(this.cast())) }
}

unsafe extern "system" fn stream_release(this: *mut FUnknown) -> uint32 {
    // SAFETY: as above.
    unsafe { release(from_stream(this.cast())) }
}

unsafe extern "system" fn sizeable_query_interface(
    this: *mut FUnknown,
    iid: *const TUID,
    obj: *mut *mut c_void,
) -> tresult {
    // SAFETY: `this` is our `ISizeableStream` pointer.
    unsafe { query(from_sizeable(this.cast()), iid, obj) }
}

unsafe extern "system" fn sizeable_add_ref(this: *mut FUnknown) -> uint32 {
    // SAFETY: as above.
    unsafe { add_ref(from_sizeable(this.cast())) }
}

unsafe extern "system" fn sizeable_release(this: *mut FUnknown) -> uint32 {
    // SAFETY: as above.
    unsafe { release(from_sizeable(this.cast())) }
}

unsafe extern "system" fn stream_read(
    this: *mut IBStream,
    buffer: *mut c_void,
    num_bytes: int32,
    num_bytes_read: *mut int32,
) -> tresult {
    let Ok(requested) = usize::try_from(num_bytes) else {
        return kInvalidArgument;
    };
    if buffer.is_null() && requested > 0 {
        return kInvalidArgument;
    }
    // SAFETY: live object; no other access while the plugin call runs.
    let s = unsafe { &mut *from_stream(this) };
    let n = requested.min(s.bytes.len().saturating_sub(s.cursor));
    if n > 0 {
        // SAFETY: `buffer` has room for `num_bytes >= n` bytes; the source range is in bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(s.bytes.as_ptr().add(s.cursor), buffer.cast::<u8>(), n);
        }
    }
    s.cursor += n;
    if !num_bytes_read.is_null() {
        // SAFETY: non-null out-pointer from the plugin; `n <= num_bytes`.
        unsafe { *num_bytes_read = int32::try_from(n).unwrap_or(num_bytes) };
    }
    kResultOk
}

unsafe extern "system" fn stream_write(
    this: *mut IBStream,
    buffer: *mut c_void,
    num_bytes: int32,
    num_bytes_written: *mut int32,
) -> tresult {
    let Ok(n) = usize::try_from(num_bytes) else {
        return kInvalidArgument;
    };
    if buffer.is_null() && n > 0 {
        return kInvalidArgument;
    }
    // SAFETY: live object; no other access while the plugin call runs.
    let s = unsafe { &mut *from_stream(this) };
    let Some(end) = s.cursor.checked_add(n) else {
        return kInvalidArgument;
    };
    if s.bytes.len() < end
        && let Err(code) = s.set_len(end)
    {
        return code;
    }
    if n > 0 {
        // SAFETY: the plugin passes `num_bytes` readable bytes, which cannot overlap our vector.
        let src = unsafe { core::slice::from_raw_parts(buffer.cast::<u8>(), n) };
        s.bytes[s.cursor..end].copy_from_slice(src);
    }
    s.cursor = end;
    s.sync();
    if !num_bytes_written.is_null() {
        // SAFETY: non-null out-pointer from the plugin.
        unsafe { *num_bytes_written = num_bytes };
    }
    kResultOk
}

unsafe extern "system" fn stream_seek(
    this: *mut IBStream,
    pos: int64,
    mode: int32,
    result: *mut int64,
) -> tresult {
    // SAFETY: live object; no other access while the plugin call runs.
    let s = unsafe { &mut *from_stream(this) };
    let base = match mode {
        m if m == IStreamSeekMode_::kIBSeekSet as int32 => 0,
        m if m == IStreamSeekMode_::kIBSeekCur as int32 => s.cursor,
        m if m == IStreamSeekMode_::kIBSeekEnd as int32 => s.bytes.len(),
        _ => return kInvalidArgument,
    };
    let Some(target) = i64::try_from(base)
        .ok()
        .and_then(|b| b.checked_add(pos))
        .and_then(|t| usize::try_from(t).ok())
    else {
        return kInvalidArgument;
    };
    s.cursor = target;
    if !result.is_null() {
        // SAFETY: non-null out-pointer from the plugin.
        unsafe { *result = i64::try_from(target).unwrap_or(i64::MAX) };
    }
    kResultOk
}

unsafe extern "system" fn stream_tell(this: *mut IBStream, pos: *mut int64) -> tresult {
    if pos.is_null() {
        return kInvalidArgument;
    }
    // SAFETY: live object; non-null out-pointer from the plugin.
    unsafe { *pos = i64::try_from((*from_stream(this)).cursor).unwrap_or(i64::MAX) };
    kResultOk
}

unsafe extern "system" fn sizeable_get_size(
    this: *mut ISizeableStream,
    size: *mut int64,
) -> tresult {
    if size.is_null() {
        return kInvalidArgument;
    }
    // SAFETY: live object; non-null out-pointer from the plugin.
    unsafe { *size = i64::try_from((*from_sizeable(this)).bytes.len()).unwrap_or(i64::MAX) };
    kResultOk
}

unsafe extern "system" fn sizeable_set_size(this: *mut ISizeableStream, size: int64) -> tresult {
    let Ok(size) = usize::try_from(size) else {
        return kInvalidArgument;
    };
    // SAFETY: live object; no other access while the plugin call runs.
    let s = unsafe { &mut *from_sizeable(this) };
    match s.set_len(size) {
        Ok(()) => kResultOk,
        Err(code) => code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the field at `offset` bytes into the object behind `stream`'s interface pointer, as
    /// a plugin that looks inside it does.
    fn field<T: Copy>(stream: &MemoryStream, offset: usize) -> T {
        // SAFETY: test-only read inside the `#[repr(C)]` object.
        unsafe { stream.as_ptr().cast::<u8>().add(offset).cast::<T>().read() }
    }

    #[test]
    fn read_write_seek_tell() {
        let stream = MemoryStream::default();
        let this = stream.as_ptr();
        let mut data = *b"hello";
        let mut n = 0;
        // SAFETY: valid buffers and out-pointers on our own object.
        unsafe {
            assert_eq!(
                stream_write(this, data.as_mut_ptr().cast(), 5, &raw mut n),
                kResultOk
            );
            assert_eq!(n, 5);
            let mut pos = -1;
            assert_eq!(stream_tell(this, &raw mut pos), kResultOk);
            assert_eq!(pos, 5);
            assert_eq!(
                stream_seek(this, 1, IStreamSeekMode_::kIBSeekSet as int32, &raw mut pos),
                kResultOk
            );
            let mut out = [0u8; 8];
            assert_eq!(
                stream_read(this, out.as_mut_ptr().cast(), 8, &raw mut n),
                kResultOk
            );
            assert_eq!(n, 4);
            assert_eq!(&out[..4], b"ello");
            assert_eq!(
                stream_seek(
                    this,
                    -1,
                    IStreamSeekMode_::kIBSeekSet as int32,
                    core::ptr::null_mut()
                ),
                kInvalidArgument
            );
        }
        assert_eq!(stream.bytes(), b"hello");
        stream.rewind();
    }

    #[test]
    fn sdk_class_fields_mirror_the_data() {
        let stream = MemoryStream::with_bytes(b"state bytes");
        for (data, size) in [(0x10, 0x20), (0x18, 0x28)] {
            let ptr: *const u8 = field(&stream, data);
            let len: i64 = field(&stream, size);
            assert_eq!(len, 11);
            // SAFETY: the published pointer covers `len` bytes.
            let bytes = unsafe { core::slice::from_raw_parts(ptr, 11) };
            assert_eq!(bytes, b"state bytes");
        }
        // Writing past the end moves the data; the fields follow.
        let mut more = *b"!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!";
        // SAFETY: valid buffer on our own object.
        unsafe {
            stream_seek(
                stream.as_ptr(),
                0,
                IStreamSeekMode_::kIBSeekEnd as int32,
                core::ptr::null_mut(),
            );
            stream_write(
                stream.as_ptr(),
                more.as_mut_ptr().cast(),
                32,
                core::ptr::null_mut(),
            );
        }
        let len: i64 = field(&stream, 0x28);
        assert_eq!(len, 43);
        assert_eq!(
            field::<*const u8>(&stream, 0x10),
            field::<*const u8>(&stream, 0x18)
        );
    }

    #[test]
    fn oversized_writes_and_resizes_are_refused() {
        let stream = MemoryStream::with_bytes(b"keep");
        let this = stream.as_ptr();
        let mut data = *b"xy";
        let mut obj: *mut c_void = core::ptr::null_mut();
        // SAFETY: COM calls on our own object with valid pointers.
        unsafe {
            // Seek far past the cap, then write: refused, the content stays.
            assert_eq!(
                stream_seek(
                    this,
                    i64::MAX,
                    IStreamSeekMode_::kIBSeekSet as int32,
                    core::ptr::null_mut()
                ),
                kResultOk
            );
            assert_eq!(
                stream_write(this, data.as_mut_ptr().cast(), 2, core::ptr::null_mut()),
                kOutOfMemory
            );
            // A cursor whose end would overflow the address range.
            (*stream.raw).cursor = usize::MAX;
            assert_eq!(
                stream_write(this, data.as_mut_ptr().cast(), 2, core::ptr::null_mut()),
                kInvalidArgument
            );
            let iid = ISizeableStream_iid;
            assert_eq!(
                stream_query_interface(this.cast(), &raw const iid, &raw mut obj),
                kResultOk
            );
            let sizeable: *mut ISizeableStream = obj.cast();
            let too_big = i64::try_from(MAX_STREAM_BYTES).unwrap_or(i64::MAX) + 1;
            assert_eq!(sizeable_set_size(sizeable, too_big), kOutOfMemory);
            assert_eq!(sizeable_set_size(sizeable, i64::MAX), kOutOfMemory);
            assert_eq!(sizeable_set_size(sizeable, -1), kInvalidArgument);
            assert_eq!(sizeable_release(sizeable.cast()), 1);
        }
        assert_eq!(stream.bytes(), b"keep");
        assert_eq!(field::<i64>(&stream, 0x28), 4);
    }

    #[test]
    fn sizeable_interface_and_reference_counting() {
        let stream = MemoryStream::with_bytes(&[1, 2, 3]);
        let mut obj: *mut c_void = core::ptr::null_mut();
        // SAFETY: COM calls on our own object with valid pointers.
        unsafe {
            let iid = ISizeableStream_iid;
            assert_eq!(
                stream_query_interface(stream.as_ptr().cast(), &raw const iid, &raw mut obj),
                kResultOk
            );
            let sizeable: *mut ISizeableStream = obj.cast();
            let mut size = 0;
            assert_eq!(sizeable_get_size(sizeable, &raw mut size), kResultOk);
            assert_eq!(size, 3);
            assert_eq!(sizeable_set_size(sizeable, 5), kResultOk);
            // The plugin keeps its reference past the handle.
            let kept: *mut IBStream = stream.as_ptr();
            drop(stream);
            let mut back: *mut c_void = core::ptr::null_mut();
            let iid = IBStream_iid;
            assert_eq!(
                sizeable_query_interface(sizeable.cast(), &raw const iid, &raw mut back),
                kResultOk
            );
            assert_eq!(back.cast::<IBStream>(), kept);
            let mut len = 0;
            stream_seek(kept, 0, IStreamSeekMode_::kIBSeekEnd as int32, &raw mut len);
            assert_eq!(len, 5);
            assert_eq!(stream_release(back.cast()), 1);
            assert_eq!(sizeable_release(sizeable.cast()), 0);
            let unknown: TUID = [1; 16];
            let mut none: *mut c_void = core::ptr::null_mut();
            let other = MemoryStream::default();
            assert_eq!(
                stream_query_interface(other.as_ptr().cast(), &raw const unknown, &raw mut none),
                kNoInterface
            );
            assert!(none.is_null());
        }
    }
}
