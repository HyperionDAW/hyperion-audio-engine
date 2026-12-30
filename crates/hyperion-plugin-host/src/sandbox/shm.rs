//! Shared memory of one sandboxed instance: geometry ([`Layout`]), the atomic
//! header and the Win32 objects (pagefile-backed file mapping, auto-reset events).
//!
//! Synchronisation: the application writes inputs, then `request_seq` (Release) and signals
//! `request`; the sandbox reads `request_seq` (Acquire), processes, writes outputs, then
//! `done_seq` (Release) and signals `done`; the application reads `done_seq` (Acquire). Plain data
//! (audio, events, transport) is only touched by the side that owns the current phase.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use hyperion_core::Tail;

use super::wire::{WireEvent, WireTransport};
use crate::reported::MAX_LATENCY;

/// Header magic and layout version (`HYP` + a digit). The digit goes up with every change of
/// [`Header`] or of the areas behind it, so an application and a sandbox executable of different
/// builds refuse each other instead of reading fields at the wrong offsets.
pub const MAGIC: u32 = 0x3550_5948;
/// Header bytes reserved at the start of the region.
const HEADER_BYTES: usize = 512;
/// Alignment of every area (cache line).
const ALIGN: usize = 64;

/// `Header::status` (0 while the sandbox runs): the sandbox process is gone or hung; the node is muted.
pub const STATUS_DEAD: u32 = 1;

/// Atomic header at the start of the region.
#[repr(C)]
#[derive(Debug)]
pub struct Header {
    /// [`MAGIC`] once the application initialised the region.
    pub magic: AtomicU32,
    /// Block size of the current request.
    pub frames: AtomicU32,
    /// Sequence number of the last request (application → sandbox).
    pub request_seq: AtomicU64,
    /// Sequence number of the last completed block (sandbox → application).
    pub done_seq: AtomicU64,
    /// Incremented by the sandbox audio thread on every wake (hang detection).
    pub heartbeat: AtomicU64,
    /// Blocks the application gave up on (deadline missed).
    pub overruns: AtomicU64,
    /// 0 while the sandbox runs, or [`STATUS_DEAD`].
    pub status: AtomicU32,
    /// `ProcessStatus` of the last block (see `proxy::status_code`).
    pub result: AtomicU32,
    /// Remaining tail frames of the last block (`ProcessStatus::Tail`).
    pub tail: AtomicU32,
    /// Events in the input area.
    pub events_in: AtomicU32,
    /// Events in the output area.
    pub events_out: AtomicU32,
    /// Plugin latency in frames (published by the sandbox).
    pub latency: AtomicU32,
    /// Tail the plug-in declares after its input goes quiet (`Processor::tail`, published by the
    /// sandbox after prepare and after every block; see [`encode_tail`]).
    pub plugin_tail: AtomicU32,
    /// Non-zero: the sandbox resets the plugin's DSP state before the next block (set by the
    /// application's audio thread, cleared by the sandbox).
    pub reset: AtomicU32,
    /// Input events the plugin's adapter inside the sandbox could not deliver in their block
    /// (published by the sandbox; see `PluginController::dropped_event_count`).
    pub dropped: AtomicU64,
    /// When the sandbox audio thread saw the current request (`HostTime` ns; written only with
    /// the `sandbox-timing` feature).
    pub stamp_woke: AtomicU64,
    /// When the sandbox called the plug-in for it (as above).
    pub stamp_start: AtomicU64,
    /// When the plug-in returned (as above).
    pub stamp_end: AtomicU64,
    /// Transport of the current request.
    pub transport: core::cell::UnsafeCell<WireTransport>,
}

const _: () = assert!(size_of::<Header>() <= HEADER_BYTES);

impl Header {
    /// The plug-in's latency as the application uses it: it sizes buffers from it, so a value
    /// the plug-in (or a damaged region) made up is held at [`MAX_LATENCY`].
    pub fn plugin_latency(&self) -> u32 {
        self.latency.load(Ordering::Relaxed).min(MAX_LATENCY)
    }
}

/// [`Header::plugin_tail`] value of [`Tail::Infinite`].
const TAIL_INFINITE: u32 = u32::MAX;

/// A declared tail as [`Header::plugin_tail`] carries it: 0 none, `u32::MAX` infinite, else frames
/// (a finite tail of `u32::MAX` frames or more is kept just below the infinite mark).
#[must_use]
pub fn encode_tail(tail: Tail) -> u32 {
    match tail {
        Tail::None => 0,
        Tail::Frames(n) => n.min(TAIL_INFINITE - 1),
        Tail::Infinite => TAIL_INFINITE,
    }
}

/// The tail a [`Header::plugin_tail`] value stands for (inverse of [`encode_tail`]).
#[must_use]
pub fn decode_tail(value: u32) -> Tail {
    match value {
        0 => Tail::None,
        TAIL_INFINITE => Tail::Infinite,
        n => Tail::Frames(n),
    }
}

fn align(n: usize) -> usize {
    n.div_ceil(ALIGN) * ALIGN
}

/// Geometry of the region: everything sized at attach time, nothing grows later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// Largest block in frames.
    pub max_frames: u32,
    /// Main-bus channels (in place: inputs in, outputs out).
    pub channels: u32,
    /// Capacity of each event area.
    pub event_capacity: u32,
    /// Parameters in the mirror.
    pub param_count: u32,
    /// Channels of every auxiliary input bus, in bus order, after the main channels.
    pub aux_in: u32,
    /// Channels of every auxiliary output bus, in bus order, after the auxiliary inputs.
    pub aux_out: u32,
}

impl Layout {
    /// A layout.
    pub const fn new(
        max_frames: u32,
        channels: u32,
        event_capacity: u32,
        param_count: u32,
    ) -> Self {
        Self {
            max_frames,
            channels,
            event_capacity,
            param_count,
            aux_in: 0,
            aux_out: 0,
        }
    }

    /// The same layout with `aux_in` / `aux_out` side-bus channels.
    #[must_use]
    pub const fn with_aux(mut self, aux_in: u32, aux_out: u32) -> Self {
        self.aux_in = aux_in;
        self.aux_out = aux_out;
        self
    }

    /// Main plus side-bus channels.
    pub fn total_channels(&self) -> usize {
        Self::n(self.channels) + Self::n(self.aux_in) + Self::n(self.aux_out)
    }

    /// Channel index of auxiliary input channel `i` (counted over all input side buses).
    pub fn aux_in_channel(&self, i: usize) -> usize {
        Self::n(self.channels) + i
    }

    /// Channel index of auxiliary output channel `i` (counted over all output side buses).
    pub fn aux_out_channel(&self, i: usize) -> usize {
        Self::n(self.channels) + Self::n(self.aux_in) + i
    }

    fn n(v: u32) -> usize {
        usize::try_from(v).unwrap_or(usize::MAX)
    }

    /// Offset of the parameter mirror (`AtomicU64` bits of `f64`).
    pub fn params(&self) -> usize {
        HEADER_BYTES
    }

    /// Offset of the input event area.
    pub fn events_in(&self) -> usize {
        align(self.params() + Self::n(self.param_count) * 8)
    }

    /// Offset of the output event area.
    pub fn events_out(&self) -> usize {
        align(self.events_in() + Self::n(self.event_capacity) * size_of::<WireEvent>())
    }

    /// Offset of the first audio channel.
    pub fn audio(&self) -> usize {
        align(self.events_out() + Self::n(self.event_capacity) * size_of::<WireEvent>())
    }

    /// Bytes of one channel.
    pub fn channel_bytes(&self) -> usize {
        align(Self::n(self.max_frames) * size_of::<f32>())
    }

    /// Offset of channel `index`.
    pub fn channel(&self, index: usize) -> usize {
        self.audio() + index * self.channel_bytes()
    }

    /// Total size.
    pub fn size(&self) -> usize {
        self.channel(self.total_channels())
    }
}

#[cfg(windows)]
pub use self::win::{Region, WinEvent, duplicate_into};

#[cfg(windows)]
mod win {
    use std::io;
    use std::sync::atomic::AtomicU64;

    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        PAGE_READWRITE, UnmapViewOfFile,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, SetEvent, WaitForSingleObject,
    };

    use super::{Header, Layout, MAGIC};
    use crate::sandbox::wire::{WireEvent, WireTransport};

    /// A mapped region.
    #[derive(Debug)]
    pub struct Region {
        mapping: HANDLE,
        base: *mut u8,
        layout: Layout,
    }

    // SAFETY: the region is plain shared memory; concurrent access follows the header protocol
    // (atomics for shared fields, phases for plain data).
    unsafe impl Send for Region {}
    // SAFETY: as above.
    unsafe impl Sync for Region {}

    impl Region {
        /// Creates and pre-faults a zeroed region (application side).
        pub fn create(layout: Layout) -> io::Result<Self> {
            let size = u64::try_from(layout.size()).map_err(io::Error::other)?;
            #[allow(clippy::cast_possible_truncation, reason = "split into 32-bit halves")]
            let (high, low) = ((size >> 32) as u32, size as u32);
            // SAFETY: a pagefile-backed, unnamed, non-inheritable mapping.
            let mapping = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    core::ptr::null(),
                    PAGE_READWRITE,
                    high,
                    low,
                    core::ptr::null(),
                )
            };
            if mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            let region = Self::map(mapping, layout)?;
            // Pre-fault: touch every page now, not on the audio thread.
            for offset in (0..layout.size()).step_by(4096) {
                // SAFETY: inside the mapped view.
                unsafe { region.base.add(offset).write_volatile(0) };
            }
            region
                .header()
                .magic
                .store(MAGIC, core::sync::atomic::Ordering::Release);
            Ok(region)
        }

        /// Maps a region whose handle was duplicated into this process (sandbox side). Takes
        /// ownership of the handle.
        pub fn open(mapping: u64, layout: Layout) -> io::Result<Self> {
            let mapping = usize::try_from(mapping).map_err(io::Error::other)? as HANDLE;
            let region = Self::map(mapping, layout)?;
            let magic = region
                .header()
                .magic
                .load(core::sync::atomic::Ordering::Acquire);
            if magic != MAGIC {
                return Err(io::Error::other(
                    "sandbox region not initialised, or laid out by another build",
                ));
            }
            for offset in (0..layout.size()).step_by(4096) {
                // SAFETY: inside the mapped view; a read keeps the application's data.
                unsafe { region.base.add(offset).read_volatile() };
            }
            Ok(region)
        }

        fn map(mapping: HANDLE, layout: Layout) -> io::Result<Self> {
            // SAFETY: a valid mapping handle; the view covers the whole object.
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, layout.size()) };
            if view.Value.is_null() {
                let error = io::Error::last_os_error();
                // SAFETY: the handle we own.
                unsafe { CloseHandle(mapping) };
                return Err(error);
            }
            Ok(Self {
                mapping,
                base: view.Value.cast(),
                layout,
            })
        }

        /// The geometry.
        pub fn layout(&self) -> Layout {
            self.layout
        }

        /// The mapping handle (to duplicate into the sandbox).
        pub fn handle(&self) -> HANDLE {
            self.mapping
        }

        /// The header.
        pub fn header(&self) -> &Header {
            // SAFETY: the view starts with a `Header` (zero is a valid value of every field).
            unsafe { &*self.base.cast::<Header>() }
        }

        /// The transport slot (owned by the phase holder).
        pub fn transport(&self) -> *mut WireTransport {
            self.header().transport.get()
        }

        /// Parameter mirror.
        pub fn params(&self) -> &[AtomicU64] {
            let n = usize::try_from(self.layout.param_count).unwrap_or(0);
            // SAFETY: the mirror area holds `param_count` aligned 64-bit slots.
            unsafe { core::slice::from_raw_parts(self.base.add(self.layout.params()).cast(), n) }
        }

        /// Input event area.
        pub fn events_in(&self) -> *mut WireEvent {
            // SAFETY: inside the view, aligned.
            unsafe { self.base.add(self.layout.events_in()).cast() }
        }

        /// Output event area.
        pub fn events_out(&self) -> *mut WireEvent {
            // SAFETY: inside the view, aligned.
            unsafe { self.base.add(self.layout.events_out()).cast() }
        }

        /// Channel `index` (`max_frames` samples).
        pub fn channel(&self, index: usize) -> *mut f32 {
            debug_assert!(index < self.layout.total_channels());
            // SAFETY: inside the view, aligned.
            unsafe { self.base.add(self.layout.channel(index)).cast() }
        }
    }

    impl Drop for Region {
        fn drop(&mut self) {
            // SAFETY: the view and handle we own.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.base.cast(),
                });
                CloseHandle(self.mapping);
            }
        }
    }

    /// An auto-reset event.
    #[derive(Debug)]
    pub struct WinEvent(HANDLE);

    // SAFETY: event handles may be used from any thread.
    unsafe impl Send for WinEvent {}
    // SAFETY: as above.
    unsafe impl Sync for WinEvent {}

    impl WinEvent {
        /// A new non-signalled, non-inheritable auto-reset event.
        pub fn new() -> io::Result<Self> {
            // SAFETY: plain object creation.
            let handle = unsafe { CreateEventW(core::ptr::null(), 0, 0, core::ptr::null()) };
            if handle.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(handle))
            }
        }

        /// Takes ownership of a handle value duplicated into this process.
        pub fn from_raw(handle: u64) -> io::Result<Self> {
            let handle = usize::try_from(handle).map_err(io::Error::other)? as HANDLE;
            if handle.is_null() {
                return Err(io::Error::other("null event handle"));
            }
            Ok(Self(handle))
        }

        /// The handle (to duplicate).
        pub fn handle(&self) -> HANDLE {
            self.0
        }

        /// Signals. RT-safe in the sense of (one bounded system call).
        pub fn set(&self) {
            // SAFETY: our event.
            unsafe { SetEvent(self.0) };
        }

        /// Waits up to `millis`; `true` when signalled.
        pub fn wait(&self, millis: u32) -> bool {
            // SAFETY: our event.
            unsafe { WaitForSingleObject(self.0, millis) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for WinEvent {
        fn drop(&mut self) {
            // SAFETY: the handle we own.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Duplicates `handle` into `process`; returns the handle value there.
    ///
    /// # Safety
    /// `handle` must be a valid handle of this process and `process` a valid process handle with
    /// `PROCESS_DUP_HANDLE` access.
    pub unsafe fn duplicate_into(handle: HANDLE, process: HANDLE) -> io::Result<u64> {
        let mut out: HANDLE = core::ptr::null_mut();
        // SAFETY: valid handles per the contract; `out` receives the duplicate.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                handle,
                process,
                &raw mut out,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(out as usize as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_tails_cross_the_header() {
        for tail in [
            Tail::None,
            Tail::Frames(1),
            Tail::Frames(48_000),
            Tail::Infinite,
        ] {
            assert_eq!(decode_tail(encode_tail(tail)), tail);
        }
        // A finite tail never reads back as infinite.
        assert_eq!(
            decode_tail(encode_tail(Tail::Frames(u32::MAX))),
            Tail::Frames(u32::MAX - 1)
        );
    }

    #[test]
    fn areas_are_aligned_and_disjoint() {
        let l = Layout::new(512, 2, 256, 17);
        assert_eq!(l.params(), HEADER_BYTES);
        assert!(l.events_in() >= l.params() + 17 * 8);
        assert_eq!(l.events_in() % ALIGN, 0);
        assert_eq!(l.events_out(), l.events_in() + 256 * 40);
        assert_eq!(l.audio() % ALIGN, 0);
        assert_eq!(l.channel_bytes(), 2048);
        assert_eq!(l.channel(1), l.audio() + 2048);
        assert_eq!(l.size(), l.audio() + 2 * 2048);
        // An odd block size still aligns every channel.
        let odd = Layout::new(300, 3, 1, 0);
        assert_eq!(odd.channel_bytes() % ALIGN, 0);
        assert!(odd.channel_bytes() >= 1200);
        // Side buses follow the main channels: inputs, then outputs.
        let side = l.with_aux(2, 4);
        assert_eq!(side.total_channels(), 8);
        assert_eq!(side.aux_in_channel(1), 3);
        assert_eq!(side.aux_out_channel(0), 4);
        assert_eq!(side.size(), side.audio() + 8 * 2048);
    }

    /// The application sizes its delay lines from this number, whatever a faulty sandbox wrote.
    #[cfg(windows)]
    #[test]
    fn the_latency_in_the_header_is_limited() {
        use core::sync::atomic::Ordering;
        let region = Region::create(Layout::new(64, 2, 8, 3)).unwrap();
        let header = region.header();
        header.latency.store(441, Ordering::Relaxed);
        assert_eq!(header.plugin_latency(), 441);
        header.latency.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(header.plugin_latency(), crate::reported::MAX_LATENCY);
    }

    #[cfg(windows)]
    #[test]
    fn region_maps_twice_and_shares_memory() {
        use core::sync::atomic::Ordering;
        let layout = Layout::new(64, 2, 8, 3);
        let region = Region::create(layout).unwrap();
        // A second view through a duplicate of the handle (what the sandbox does).
        // SAFETY: plain query.
        let me = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        // SAFETY: the region's own handle and this process's pseudo handle.
        let dup = unsafe { duplicate_into(region.handle(), me) }.unwrap();
        let other = Region::open(dup, layout).unwrap();
        region.header().request_seq.store(7, Ordering::Release);
        assert_eq!(other.header().request_seq.load(Ordering::Acquire), 7);
        // SAFETY: single-threaded test; both views map the same channel.
        unsafe {
            region.channel(1).add(63).write(0.5);
            assert_eq!(other.channel(1).add(63).read().to_bits(), 0.5f32.to_bits());
        }
        other.params()[2].store(42, Ordering::Relaxed);
        assert_eq!(region.params()[2].load(Ordering::Relaxed), 42);

        let event = WinEvent::new().unwrap();
        assert!(!event.wait(0));
        event.set();
        assert!(event.wait(0));
        assert!(!event.wait(0), "auto-reset");
    }
}
