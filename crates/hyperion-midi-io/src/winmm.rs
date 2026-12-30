//! WinMM backend (`midiIn*` / `midiOut*`): MIDI 1.0, shared by every Windows version.
//!
//! * Port ids are the device interface path (`DRV_QUERYDEVICEINTERFACE`), or the name when the
//!   driver gives none, with duplicates numbered `-2`, `-3` — the same saved port ids the 1.x
//!   app wrote, so saved settings keep matching.
//! * Inputs are timestamped with the host clock at the very start of the driver callback; the
//!   handler is called on the driver's thread and must only push into a queue
//!   (`crate::queue`). Short messages arrive complete; SysEx is reassembled across driver
//!   buffers and delivered as one `F0 .. F7` message.
//! * WinMM has no timestamped send: wrap output connections in `crate::sender::ScheduledOutput`
//!   for `at_host_time_ns` scheduling. Long (SysEx) sends block until the driver is done.
//! * Hot-plug is detected by a low-rate poll of the device list (WinMM has no notification).

#![allow(
    clippy::cast_possible_truncation,
    reason = "driver parameters are packed MIDI bytes: every narrowing cast is preceded by a mask"
)]

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyperion_midi::parser::data_len;
use hyperion_midi::ump::{self, Sysex7Reassembler, Ump, UmpStream};
use windows::Win32::Media::Audio::{
    CALLBACK_FUNCTION, HMIDIIN, HMIDIOUT, MIDIHDR, MIDIINCAPSW, MIDIOUTCAPSW, midiInAddBuffer,
    midiInClose, midiInGetDevCapsW, midiInGetNumDevs, midiInMessage, midiInOpen,
    midiInPrepareHeader, midiInReset, midiInStart, midiInStop, midiInUnprepareHeader, midiOutClose,
    midiOutGetDevCapsW, midiOutGetNumDevs, midiOutLongMsg, midiOutMessage, midiOutOpen,
    midiOutPrepareHeader, midiOutReset, midiOutShortMsg, midiOutUnprepareHeader,
};

use crate::host_clock::HostClock;
use crate::ids::number_duplicates;
use crate::port_poller::PortPoller;
use crate::{
    MidiBackend, MidiBackendKind, MidiData, MidiDirection, MidiHotplug, MidiInputConnection,
    MidiInputHandler, MidiIoError, MidiOutputConnection, MidiPortId, MidiPortInfo, TimestampedMidi,
};

const MMSYSERR_NOERROR: u32 = 0;
const MMSYSERR_ALLOCATED: u32 = 4;
const MIDIERR_STILLPLAYING: u32 = 65;
const MIDIERR_NOTREADY: u32 = 67;
const MHDR_DONE: u32 = 1;
const MIM_DATA: u32 = 0x3C3;
const MIM_LONGDATA: u32 = 0x3C4;
const MIM_ERROR: u32 = 0x3C5;
const MIM_LONGERROR: u32 = 0x3C6;
const DRV_QUERYDEVICEINTERFACE: u32 = 0x080C;
const DRV_QUERYDEVICEINTERFACESIZE: u32 = 0x080D;

const IN_BUFFERS: usize = 4;
const IN_BUFFER_BYTES: usize = 4096;
const MAX_SYSEX: usize = 256 * 1024;

fn backend_error(code: u32, what: &str) -> MidiIoError {
    MidiIoError::Backend {
        code: i64::from(code),
        message: what.to_owned(),
    }
}

fn utf16_until_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// A raw WinMM handle that may be moved between threads (the API is thread-safe per handle).
struct SendHandle<T>(T);
// SAFETY: WinMM handles are opaque tokens; the multimedia API serialises calls per handle.
unsafe impl<T> Send for SendHandle<T> {}

struct RawDevice {
    index: u32,
    name: String,
    interface: Option<String>,
    manufacturer_id: u16,
}

fn interface_path(direction: MidiDirection, index: u32) -> Option<String> {
    let mut size: u32 = 0;
    let call = |msg: u32, a: usize, b: usize| -> u32 {
        match direction {
            // SAFETY: the "handle" argument carries a device index (documented DRV_* protocol);
            // `a`/`b` point to live locals of this function for the duration of the call.
            MidiDirection::Input => unsafe {
                midiInMessage(
                    Some(HMIDIIN(index as usize as *mut c_void)),
                    msg,
                    Some(a),
                    Some(b),
                )
            },
            // SAFETY: as above.
            MidiDirection::Output => unsafe {
                midiOutMessage(
                    Some(HMIDIOUT(index as usize as *mut c_void)),
                    msg,
                    Some(a),
                    Some(b),
                )
            },
        }
    };
    if call(
        DRV_QUERYDEVICEINTERFACESIZE,
        core::ptr::addr_of_mut!(size) as usize,
        0,
    ) != MMSYSERR_NOERROR
    {
        return None;
    }
    let mut buf = [0u16; 512];
    if size == 0 || size as usize >= buf.len() {
        return None;
    }
    if call(
        DRV_QUERYDEVICEINTERFACE,
        buf.as_mut_ptr() as usize,
        core::mem::size_of_val(&buf),
    ) != MMSYSERR_NOERROR
    {
        return None;
    }
    let s = utf16_until_nul(&buf);
    (!s.is_empty()).then_some(s)
}

fn enumerate(direction: MidiDirection) -> Vec<RawDevice> {
    let count = match direction {
        // SAFETY: plain query with no arguments.
        MidiDirection::Input => unsafe { midiInGetNumDevs() },
        // SAFETY: plain query with no arguments.
        MidiDirection::Output => unsafe { midiOutGetNumDevs() },
    };
    let mut out = Vec::new();
    for index in 0..count {
        let (name, mid) = match direction {
            MidiDirection::Input => {
                let mut caps = MIDIINCAPSW::default();
                // SAFETY: `caps` is a valid MIDIINCAPSW and the size argument is its size.
                let rc = unsafe {
                    midiInGetDevCapsW(
                        index as usize,
                        &mut caps,
                        core::mem::size_of::<MIDIINCAPSW>() as u32,
                    )
                };
                if rc != MMSYSERR_NOERROR {
                    continue;
                }
                {
                    let (pname, mid) = (caps.szPname, caps.wMid);
                    (utf16_until_nul(&pname), mid)
                }
            }
            MidiDirection::Output => {
                let mut caps = MIDIOUTCAPSW::default();
                // SAFETY: `caps` is a valid MIDIOUTCAPSW and the size argument is its size.
                let rc = unsafe {
                    midiOutGetDevCapsW(
                        index as usize,
                        &mut caps,
                        core::mem::size_of::<MIDIOUTCAPSW>() as u32,
                    )
                };
                if rc != MMSYSERR_NOERROR {
                    continue;
                }
                {
                    let (pname, mid) = (caps.szPname, caps.wMid);
                    (utf16_until_nul(&pname), mid)
                }
            }
        };
        out.push(RawDevice {
            index,
            name,
            interface: interface_path(direction, index),
            manufacturer_id: mid,
        });
    }
    out
}

fn list_ports(direction: MidiDirection) -> Vec<(u32, MidiPortInfo)> {
    let devices = enumerate(direction);
    let mut ids: Vec<String> = devices
        .iter()
        .map(|d| d.interface.clone().unwrap_or_else(|| d.name.clone()))
        .collect();
    let mut names: Vec<String> = devices.iter().map(|d| d.name.clone()).collect();
    number_duplicates(&mut ids);
    number_duplicates(&mut names);
    devices
        .iter()
        .zip(ids.into_iter().zip(names))
        .map(|(d, (id, name))| {
            (
                d.index,
                MidiPortInfo {
                    id: MidiPortId(id),
                    name,
                    direction,
                    backend: MidiBackendKind::WinMm,
                    manufacturer: (d.manufacturer_id != 0)
                        .then(|| format!("MMSystem manufacturer {}", d.manufacturer_id)),
                    supports_midi2: false,
                    is_virtual: false,
                },
            )
        })
        .collect()
}

fn find_port(
    direction: MidiDirection,
    id: &MidiPortId,
) -> Result<(u32, MidiPortInfo), MidiIoError> {
    list_ports(direction)
        .into_iter()
        .find(|(_, p)| p.id == *id)
        .ok_or_else(|| MidiIoError::PortNotFound(id.0.clone()))
}

// ---------------------------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------------------------

struct InBuffer {
    hdr: MIDIHDR,
    /// Owns the memory `hdr.lpData` points to.
    _data: Box<[u8]>,
}

struct InputCtx {
    handler: Box<dyn MidiInputHandler>,
    clock: Arc<dyn HostClock>,
    sysex: Vec<u8>,
    sysex_active: bool,
    closing: AtomicBool,
    buffers: Vec<InBuffer>,
}

unsafe extern "system" fn midi_in_proc(
    hmi: HMIDIIN,
    msg: u32,
    instance: usize,
    p1: usize,
    _p2: usize,
) {
    // Timestamp first: this is the earliest point under our control.
    // SAFETY (below): `instance` is the `*mut InputCtx` registered in `open_input`; it stays
    // valid until after `midiInClose` returned, and the driver serialises callbacks per handle.
    let ctx_ptr = instance as *mut InputCtx;
    if ctx_ptr.is_null() {
        return;
    }
    // SAFETY: see above.
    let ctx = unsafe { &mut *ctx_ptr };
    let t = ctx.clock.now_ns();
    let _ = catch_unwind(AssertUnwindSafe(|| match msg {
        MIM_DATA => {
            let status = (p1 & 0xFF) as u8;
            let Some(n) = data_len(status).filter(|_| status >= 0x80) else {
                return;
            };
            let bytes = [status, ((p1 >> 8) & 0x7F) as u8, ((p1 >> 16) & 0x7F) as u8];
            ctx.handler.on_message(TimestampedMidi {
                host_time_ns: t,
                data: MidiData::Midi1(&bytes[..=n]),
            });
        }
        MIM_LONGDATA | MIM_LONGERROR => {
            // SAFETY: for these messages `p1` is the LPMIDIHDR we handed to midiInAddBuffer;
            // the buffer it describes is owned by `ctx.buffers` and outlives the callback.
            let hdr = unsafe { &mut *(p1 as *mut MIDIHDR) };
            let n = hdr.dwBytesRecorded as usize;
            if msg == MIM_LONGDATA && n > 0 {
                // SAFETY: the driver wrote `n <= dwBufferLength` bytes at `lpData`.
                let data = unsafe { core::slice::from_raw_parts(hdr.lpData.0, n) };
                handle_long(ctx, t, data);
            } else if msg == MIM_LONGERROR {
                ctx.handler
                    .on_error(backend_error(0, "MIDI input sysex error"));
            }
            if !ctx.closing.load(Ordering::Acquire) {
                hdr.dwBytesRecorded = 0;
                // SAFETY: the header is prepared for this `hmi` and no longer queued.
                let _ =
                    unsafe { midiInAddBuffer(hmi, hdr, core::mem::size_of::<MIDIHDR>() as u32) };
            }
        }
        MIM_ERROR => ctx
            .handler
            .on_error(backend_error(p1 as u32, "invalid MIDI input message")),
        _ => {}
    }));
}

fn handle_long(ctx: &mut InputCtx, t: u64, data: &[u8]) {
    if !ctx.sysex_active {
        if data.first() != Some(&0xF0) {
            ctx.handler.on_error(MidiIoError::InvalidMessage);
            return;
        }
        ctx.sysex.clear();
        ctx.sysex_active = true;
    }
    let room = MAX_SYSEX.saturating_sub(ctx.sysex.len());
    ctx.sysex.extend_from_slice(&data[..data.len().min(room)]);
    let overflow = data.len() > room;
    if data.last() == Some(&0xF7) || overflow {
        ctx.sysex_active = false;
        if overflow {
            ctx.sysex.clear();
            ctx.handler.on_error(MidiIoError::InvalidMessage);
        } else {
            let msg = core::mem::take(&mut ctx.sysex);
            ctx.handler.on_message(TimestampedMidi {
                host_time_ns: t,
                data: MidiData::Midi1(&msg),
            });
            ctx.sysex = msg;
            ctx.sysex.clear();
        }
    }
}

struct WinMmInput {
    port: MidiPortInfo,
    hmi: SendHandle<HMIDIIN>,
    ctx: *mut InputCtx,
}

// SAFETY: `ctx` is only dereferenced by the driver callback (serialised) and by `Drop` after the
// port is closed; the handler it owns is `Send`.
unsafe impl Send for WinMmInput {}

impl MidiInputConnection for WinMmInput {
    fn port(&self) -> &MidiPortInfo {
        &self.port
    }
}

impl Drop for WinMmInput {
    fn drop(&mut self) {
        let hmi = self.hmi.0;
        // SAFETY: `ctx` was created by `Box::into_raw` in `open_input`; it is alive until the
        // `Box::from_raw` below, after the port is closed and no callback can run any more (it is
        // never freed when the port stays open).
        unsafe {
            (*self.ctx).closing.store(true, Ordering::Release);
            let _ = midiInStop(hmi);
            let closed = close_in_tries(|| {
                // Returns every queued buffer to the callback (which no longer re-adds them).
                let _ = midiInReset(hmi);
                for b in &mut (*self.ctx).buffers {
                    let size = core::mem::size_of::<MIDIHDR>() as u32;
                    let _ = midiInUnprepareHeader(hmi, &mut b.hdr, size);
                }
                midiInClose(hmi) != MIDIERR_STILLPLAYING
            });
            // A port that is still open may call back: its context is left to it.
            if closed {
                drop(Box::from_raw(self.ctx));
            }
        }
    }
}

/// Calls `close` until it reports the port closed, a few times: a callback that was running when
/// the closing began can queue its buffer once more, and a port with queued buffers stays open.
fn close_in_tries(mut close: impl FnMut() -> bool) -> bool {
    (0..5).any(|i| {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
        close()
    })
}

// ---------------------------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------------------------

struct WinMmOutput {
    port: MidiPortInfo,
    hmo: SendHandle<HMIDIOUT>,
    sysex: Sysex7Reassembler,
    long_buf: Vec<u8>,
}

impl WinMmOutput {
    fn short(&mut self, bytes: &[u8]) -> Result<(), MidiIoError> {
        let status = *bytes.first().ok_or(MidiIoError::InvalidMessage)?;
        let need = data_len(status)
            .filter(|_| status >= 0x80)
            .ok_or(MidiIoError::InvalidMessage)?;
        let d = |i: usize| u32::from(bytes.get(i).copied().unwrap_or(0) & 0x7F);
        let packed = u32::from(status) | (d(1) << 8) | (d(2) << 16);
        let _ = need;
        for attempt in 0..4 {
            // SAFETY: `hmo` is an open output handle owned by `self`.
            let rc = unsafe { midiOutShortMsg(self.hmo.0, packed) };
            match rc {
                MMSYSERR_NOERROR => return Ok(()),
                MIDIERR_NOTREADY if attempt < 3 => std::thread::yield_now(),
                other => return Err(backend_error(other, "midiOutShortMsg failed")),
            }
        }
        Err(backend_error(
            MIDIERR_NOTREADY,
            "midiOutShortMsg: device not ready",
        ))
    }

    fn long(&mut self, bytes: &[u8]) -> Result<(), MidiIoError> {
        self.long_buf.clear();
        self.long_buf.extend_from_slice(bytes);
        let mut hdr = MIDIHDR {
            lpData: windows::core::PSTR(self.long_buf.as_mut_ptr()),
            dwBufferLength: self.long_buf.len() as u32,
            ..Default::default()
        };
        let size = core::mem::size_of::<MIDIHDR>() as u32;
        let hmo = self.hmo.0;
        // SAFETY: `hdr` and `long_buf` stay alive and unmoved until the header is unprepared
        // below, after the driver reports MHDR_DONE (or the wait times out and we reset).
        unsafe {
            let rc = midiOutPrepareHeader(hmo, &mut hdr, size);
            if rc != MMSYSERR_NOERROR {
                return Err(backend_error(rc, "midiOutPrepareHeader failed"));
            }
            let rc = midiOutLongMsg(hmo, &hdr, size);
            let mut result = if rc == MMSYSERR_NOERROR {
                Ok(())
            } else {
                Err(backend_error(rc, "midiOutLongMsg failed"))
            };
            if result.is_ok() {
                let mut waited = 0;
                while core::ptr::read_volatile(&raw const hdr.dwFlags) & MHDR_DONE == 0 {
                    if waited >= 2000 {
                        let _ = midiOutReset(hmo);
                        result = Err(backend_error(0, "SysEx send timed out"));
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    waited += 1;
                }
            }
            let _ = midiOutUnprepareHeader(hmo, &mut hdr, size);
            result
        }
    }

    fn send_midi1(&mut self, bytes: &[u8]) -> Result<(), MidiIoError> {
        match bytes.first() {
            Some(0xF0) => self.long(bytes),
            Some(_) => self.short(bytes),
            None => Err(MidiIoError::InvalidMessage),
        }
    }
}

impl MidiOutputConnection for WinMmOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.port
    }

    fn send(
        &mut self,
        data: MidiData<'_>,
        _at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        // WinMM cannot schedule; `ScheduledOutput` wraps this connection when timing is needed.
        match data {
            MidiData::Midi1(b) => self.send_midi1(b),
            MidiData::Ump(words) => {
                let mut result = Ok(());
                for packet in UmpStream::new(words) {
                    let mut pending: Vec<Vec<u8>> = Vec::new();
                    match packet.message_type() {
                        ump::mt::SYSEX7 => {
                            self.sysex.push(&packet, &mut |m| pending.push(m.to_vec()));
                        }
                        _ => {
                            let mut downgraded: Vec<Ump> = Vec::new();
                            ump::midi2_to_midi1(&packet, &mut |p| downgraded.push(p));
                            for p in downgraded {
                                let mut b = [0u8; 3];
                                let n = ump::midi1_ump_to_bytes(&p, &mut b);
                                if n > 0 {
                                    pending.push(b[..n].to_vec());
                                }
                            }
                        }
                    }
                    for m in pending {
                        if let Err(e) = self.send_midi1(&m) {
                            result = Err(e);
                        }
                    }
                }
                result
            }
        }
    }
}

impl Drop for WinMmOutput {
    fn drop(&mut self) {
        // SAFETY: `hmo` is an open handle owned by `self`; it is not used afterwards.
        unsafe {
            let _ = midiOutReset(self.hmo.0);
            let _ = midiOutClose(self.hmo.0);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------------------------

/// The WinMM backend.
pub struct WinMmBackend {
    clock: Arc<dyn HostClock>,
    poller: Mutex<Option<PortPoller>>,
}

impl core::fmt::Debug for WinMmBackend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WinMmBackend").finish_non_exhaustive()
    }
}

impl WinMmBackend {
    /// Creates the backend; inputs are timestamped with `clock`.
    pub fn new(clock: Arc<dyn HostClock>) -> Self {
        Self {
            clock,
            poller: Mutex::new(None),
        }
    }

    /// Hot-plug poll interval.
    pub const POLL_INTERVAL: Duration = Duration::from_millis(1000);
}

fn all_ports() -> Vec<MidiPortInfo> {
    let mut v: Vec<MidiPortInfo> = list_ports(MidiDirection::Input)
        .into_iter()
        .map(|(_, p)| p)
        .collect();
    v.extend(
        list_ports(MidiDirection::Output)
            .into_iter()
            .map(|(_, p)| p),
    );
    v
}

impl MidiBackend for WinMmBackend {
    fn kind(&self) -> MidiBackendKind {
        MidiBackendKind::WinMm
    }

    fn ports(&self) -> Result<Vec<MidiPortInfo>, MidiIoError> {
        Ok(all_ports())
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<Box<dyn MidiInputConnection>, MidiIoError> {
        let (index, info) = find_port(MidiDirection::Input, port)?;
        let mut buffers: Vec<InBuffer> = (0..IN_BUFFERS)
            .map(|_| {
                let mut data = vec![0u8; IN_BUFFER_BYTES].into_boxed_slice();
                let hdr = MIDIHDR {
                    lpData: windows::core::PSTR(data.as_mut_ptr()),
                    dwBufferLength: IN_BUFFER_BYTES as u32,
                    ..Default::default()
                };
                InBuffer { hdr, _data: data }
            })
            .collect();
        let ctx = Box::into_raw(Box::new(InputCtx {
            handler,
            clock: self.clock.clone(),
            sysex: Vec::with_capacity(IN_BUFFER_BYTES * 2),
            sysex_active: false,
            closing: AtomicBool::new(false),
            buffers: Vec::new(),
        }));
        let mut hmi = HMIDIIN::default();
        // SAFETY: `hmi` is writable; the callback and `ctx` follow the contract documented on
        // `midi_in_proc`.
        let rc = unsafe {
            midiInOpen(
                &mut hmi,
                index,
                Some(midi_in_proc as *const () as usize),
                Some(ctx as usize),
                CALLBACK_FUNCTION,
            )
        };
        if rc != MMSYSERR_NOERROR {
            // SAFETY: the port never opened, so no callback can reference `ctx`.
            drop(unsafe { Box::from_raw(ctx) });
            return Err(if rc == MMSYSERR_ALLOCATED {
                MidiIoError::PortBusy(port.0.clone())
            } else {
                backend_error(rc, "midiInOpen failed")
            });
        }
        let size = core::mem::size_of::<MIDIHDR>() as u32;
        for b in &mut buffers {
            // SAFETY: `b` is boxed (stable address) and kept alive in `ctx.buffers`.
            unsafe {
                let _ = midiInPrepareHeader(hmi, &mut b.hdr, size);
                let _ = midiInAddBuffer(hmi, &mut b.hdr, size);
            }
        }
        // SAFETY: the port is open but not started, so the callback cannot be touching `ctx`.
        unsafe { (*ctx).buffers = buffers };
        // SAFETY: `hmi` is the handle just opened.
        let rc = unsafe { midiInStart(hmi) };
        let conn = WinMmInput {
            port: info,
            hmi: SendHandle(hmi),
            ctx,
        };
        if rc != MMSYSERR_NOERROR {
            return Err(backend_error(rc, "midiInStart failed")); // `conn` drop closes the port
        }
        Ok(Box::new(conn))
    }

    fn open_output(&self, port: &MidiPortId) -> Result<Box<dyn MidiOutputConnection>, MidiIoError> {
        let (index, info) = find_port(MidiDirection::Output, port)?;
        let mut hmo = HMIDIOUT::default();
        // SAFETY: `hmo` is writable; no callback is registered.
        let rc = unsafe { midiOutOpen(&mut hmo, index, None, None, Default::default()) };
        if rc != MMSYSERR_NOERROR {
            return Err(if rc == MMSYSERR_ALLOCATED {
                MidiIoError::PortBusy(port.0.clone())
            } else {
                backend_error(rc, "midiOutOpen failed")
            });
        }
        Ok(Box::new(WinMmOutput {
            port: info,
            hmo: SendHandle(hmo),
            sysex: Sysex7Reassembler::new(64 * 1024),
            long_buf: Vec::with_capacity(4096),
        }))
    }

    fn set_hotplug_handler(
        &self,
        handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    ) -> Result<(), MidiIoError> {
        let poller = PortPoller::spawn(
            "hyperion-winmm-hotplug",
            WinMmBackend::POLL_INTERVAL,
            || Some(all_ports()),
            handler,
        )?;
        *self
            .poller
            .lock()
            .map_err(|_| MidiIoError::InvalidMessage)? = Some(poller);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_clock::SystemClock;

    /// A buffer queued by a callback that ran while the port was closing kept the port open, and
    /// the memory the driver calls back into was freed.
    #[test]
    fn a_port_with_a_buffer_queued_meanwhile_is_closed_again() {
        let mut calls = 0;
        assert!(close_in_tries(|| {
            calls += 1;
            calls == 3
        }));
        assert_eq!(calls, 3);
        calls = 0;
        assert!(!close_in_tries(|| {
            calls += 1;
            false
        }));
        assert_eq!(calls, 5, "it gives up, and the context stays");
    }

    #[test]
    fn enumeration_runs_and_ids_are_unique_per_direction() {
        // Works with or without devices attached; opens nothing.
        let backend = WinMmBackend::new(Arc::new(SystemClock));
        let ports = backend.ports().unwrap();
        for dir in [MidiDirection::Input, MidiDirection::Output] {
            let ids: Vec<_> = ports
                .iter()
                .filter(|p| p.direction == dir)
                .map(|p| &p.id)
                .collect();
            let mut dedup = ids.clone();
            dedup.sort_by(|a, b| a.0.cmp(&b.0));
            dedup.dedup();
            assert_eq!(ids.len(), dedup.len());
        }
        assert!(
            ports
                .iter()
                .all(|p| p.backend == MidiBackendKind::WinMm && !p.supports_midi2)
        );
    }

    #[test]
    fn opening_a_missing_port_reports_not_found() {
        let backend = WinMmBackend::new(Arc::new(SystemClock));
        let (h, _) = crate::queue::input_queue(0, 4, 4);
        assert!(matches!(
            backend.open_input(&MidiPortId("no-such-port".into()), Box::new(h)),
            Err(MidiIoError::PortNotFound(_))
        ));
        assert!(matches!(
            backend.open_output(&MidiPortId("no-such-port".into())),
            Err(MidiIoError::PortNotFound(_))
        ));
    }

    #[test]
    fn hotplug_poller_starts_and_stops() {
        let backend = WinMmBackend::new(Arc::new(SystemClock));
        backend.set_hotplug_handler(Box::new(|_| {})).unwrap();
        drop(backend); // joins the poller thread
    }
}
