//! The plugin instance shared by the processor, controller and editor halves of a CLAP plugin.
//!
//! `clack_host::PluginInstance` may only be used on the plugin main thread. [`ClapCore`] keeps it
//! in an `UnsafeCell` and hands it out through [`ClapCore::main`], which checks the calling thread
//! (the thread that created the instance) and refuses re-entrant use; this is what makes the core
//! `Send + Sync`. Every plugin call goes through the crash shield; after a fault the core is
//! *poisoned*: no further plugin call is made and teardown leaks the instance and the module
//! (legacy policy).

use core::cell::UnsafeCell;
use core::mem::ManuallyDrop;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use clack_extensions::audio_ports::AudioPortInfoBuffer;
use clack_extensions::note_ports::{NoteDialect, NotePortInfoBuffer};
use clack_host::prelude::{HostInfo, InputEvents, OutputEvents, PluginEntry, PluginInstance};
use hyperion_core::{BusInfo, BusKind, BusLayout, ChannelLayout};

use super::events::{EventList, NoteInput};
use super::host::{ClapHost, ClapMainThread, ClapShared, Extensions, Requests, lock};
use super::params::ParamTable;
use crate::PluginError;
use crate::reported::{MAX_BUSES, MAX_LATENCY};
use crate::shield::{self, Fault};

/// Tail value meaning "infinite".
pub(crate) const INFINITE_TAIL: u32 = u32::MAX;

/// Host identity handed to plugins (legacy values).
pub(crate) fn host_info() -> Option<HostInfo> {
    HostInfo::new(
        "HyperION",
        "HyperION",
        "https://hyperiondaw.com",
        env!("CARGO_PKG_VERSION"),
    )
    .ok()
}

/// One audio port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Port {
    /// Display name (`"Input 1"` style when the plugin gives none).
    pub name: String,
    /// Channel count, clamped to `1..=64` (legacy rule).
    pub channels: usize,
}

/// Audio ports of an instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ports {
    /// Input ports; port 0 is the main input.
    pub inputs: Vec<Port>,
    /// Output ports; port 0 is the main output.
    pub outputs: Vec<Port>,
}

impl Ports {
    /// Core layout: port 0 is the main bus (active), the others are auxiliary buses that start
    /// inactive, like VST3 aux buses in the legacy host.
    pub(crate) fn layout(&self) -> BusLayout {
        let build = |list: &[Port]| -> Vec<BusInfo> {
            list.iter()
                .enumerate()
                .map(|(i, p)| BusInfo {
                    name: p.name.clone(),
                    layout: ChannelLayout::from_channel_count(
                        u16::try_from(p.channels).unwrap_or(64),
                    ),
                    kind: if i == 0 { BusKind::Main } else { BusKind::Aux },
                    active_by_default: i == 0,
                })
                .collect()
        };
        BusLayout {
            inputs: build(&self.inputs),
            outputs: build(&self.outputs),
        }
    }
}

/// Objects of one CLAP plugin instance.
pub(crate) struct ClapCore {
    /// The instance (plugin main thread only, see [`ClapCore::main`]).
    instance: UnsafeCell<ManuallyDrop<PluginInstance<ClapHost>>>,
    /// Set while [`ClapCore::main`] lends the instance out.
    busy: AtomicBool,
    /// Requests recorded by the host callbacks.
    pub requests: Arc<Requests>,
    /// Plugin extensions.
    pub ext: Extensions,
    /// Audio ports read at creation.
    pub ports: Ports,
    /// Note input capabilities read at creation.
    pub notes: NoteInput,
    /// Note output ports read at creation.
    pub note_outputs: u32,
    /// Latency reported by the plugin (frames), refreshed after activation and on changes.
    pub latency: AtomicU32,
    /// Tail reported by the plugin (frames, [`INFINITE_TAIL`] for infinite).
    pub tail: AtomicU32,
    /// The plugin is activated.
    pub active: Arc<AtomicBool>,
    /// The controller asked for a DSP reset at the next block (`request_reset`).
    pub reset_requested: AtomicBool,
    /// Input events that did not fit their block (`dropped_event_count`).
    pub dropped_events: core::sync::atomic::AtomicU64,
    /// Blocks silenced because `start_processing` refused (`start_refused_count`).
    pub start_refused: core::sync::atomic::AtomicU64,
    /// Blocks the plugin answered with `CLAP_PROCESS_ERROR` (`process_error_count`).
    pub process_errors: core::sync::atomic::AtomicU64,
    /// A parameter message for the controller did not fit its queue (written by the audio half,
    /// taken by `idle`, which then reports `HostEvent::ParamValuesChanged`).
    pub notices_lost: AtomicBool,
    /// Host edits the audio half has taken from the controller's queue and handed to the plugin
    /// (written by the processor; compared with the sender's count to find edits in flight).
    pub delivered: AtomicU64,
    /// Current parameter table (the processor takes a copy in `prepare`).
    params: Mutex<ParamTable>,
    /// Keeps the module loaded; dropped after the instance.
    entry: ManuallyDrop<PluginEntry>,
    /// Module path.
    path: PathBuf,
    /// CLAP plugin id.
    plugin_id: String,
    /// Catalogue name, for the crash marker ([`Self::inside`]); empty until named.
    marker_name: String,
    /// Thread that created the instance (the plugin main thread).
    owner: ThreadId,
    /// Exception code of the fault that poisoned the instance (0: healthy).
    fault: AtomicU32,
    /// Set once a guarded call faulted.
    poisoned: AtomicBool,
}

// SAFETY: the `!Send`/`!Sync` part is the clack instance, which is only touched through `main`
// on the thread that created it and never re-entrantly; everything else is atomics, mutexes and
// immutable data. The extension handles are plain pointers to plugin-owned static tables.
unsafe impl Send for ClapCore {}
// SAFETY: as above.
unsafe impl Sync for ClapCore {}

impl core::fmt::Debug for ClapCore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClapCore")
            .field("path", &self.path)
            .field("plugin_id", &self.plugin_id)
            .field("active", &self.active)
            .field("poisoned", &self.poisoned)
            .finish_non_exhaustive()
    }
}

impl ClapCore {
    /// Creates and initializes plugin `plugin_id` of `entry` (main thread).
    pub(crate) fn create(
        entry: PluginEntry,
        path: &Path,
        plugin_id: &str,
    ) -> Result<Self, PluginError> {
        let id = CString::new(plugin_id)
            .map_err(|_| PluginError::NotFound(format!("invalid CLAP id {plugin_id:?}")))?;
        let info = host_info().ok_or_else(|| PluginError::LoadFailed("host info".into()))?;
        let requests = Arc::new(Requests::default());
        let created = shield::call(|| {
            PluginInstance::<ClapHost>::new(
                |_| ClapShared::new(Arc::clone(&requests)),
                |shared| ClapMainThread::new(shared),
                &entry,
                &id,
                &info,
            )
        });
        let mut instance = match created {
            Ok(Ok(instance)) => instance,
            Ok(Err(e)) => {
                return Err(PluginError::Rejected(format!("{plugin_id}: {e}")));
            }
            Err(fault) => {
                // The half-created instance and the module stay alive (legacy policy).
                core::mem::forget(entry);
                return Err(PluginError::Crashed(format!("{plugin_id}: {fault}")));
            }
        };
        let ext = instance
            .access_shared_handler(|s| s.extensions.get().copied())
            .unwrap_or_default();
        let probed = shield::call(|| {
            let handle = instance.plugin_handle();
            let note_outputs = ext
                .note_ports
                .map_or(0, |ports| ports.count(&handle, false));
            (
                probe_ports(&ext, &handle),
                probe_notes(&ext, &handle),
                note_outputs,
            )
        });
        let (ports, notes, note_outputs) = match probed {
            Ok(values) => values,
            Err(fault) => {
                core::mem::forget(instance);
                core::mem::forget(entry);
                return Err(PluginError::Crashed(format!("{plugin_id}: {fault}")));
            }
        };
        super::session::keep(path, &entry);
        Ok(Self {
            instance: UnsafeCell::new(ManuallyDrop::new(instance)),
            busy: AtomicBool::new(false),
            requests,
            ext,
            ports,
            notes,
            note_outputs,
            latency: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            active: Arc::new(AtomicBool::new(false)),
            reset_requested: AtomicBool::new(false),
            dropped_events: core::sync::atomic::AtomicU64::new(0),
            start_refused: core::sync::atomic::AtomicU64::new(0),
            process_errors: core::sync::atomic::AtomicU64::new(0),
            notices_lost: AtomicBool::new(false),
            delivered: AtomicU64::new(0),
            params: Mutex::new(ParamTable::default()),
            entry: ManuallyDrop::new(entry),
            path: path.to_owned(),
            plugin_id: plugin_id.to_owned(),
            marker_name: String::new(),
            owner: std::thread::current().id(),
            fault: AtomicU32::new(0),
            poisoned: AtomicBool::new(false),
        })
    }

    /// Debug check of the threading rule: life-cycle calls happen on the thread that created the
    /// instance. Skipped while panicking so that a failing test does not abort.
    pub(crate) fn check_main_thread(&self, what: &str) {
        if !std::thread::panicking() {
            debug_assert_eq!(
                std::thread::current().id(),
                self.owner,
                "CLAP {what} called off the plugin main thread"
            );
        }
    }

    /// `true` on the thread that created the instance.
    pub(crate) fn on_main_thread(&self) -> bool {
        std::thread::current().id() == self.owner
    }

    /// `true` once a plugin call faulted.
    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    /// The fault that poisoned the instance.
    pub(crate) fn fault(&self) -> Option<Fault> {
        match self.fault.load(Ordering::Acquire) {
            0 if !self.is_poisoned() => None,
            code => Some(Fault { code }),
        }
    }

    pub(crate) fn poison(&self, fault: Fault) {
        self.fault.store(fault.code, Ordering::Release);
        self.poisoned.store(true, Ordering::Release);
    }

    /// Runs a plugin call inside the crash shield. `None` when the instance is already poisoned
    /// (the call is skipped) or the call faulted (the instance becomes poisoned). Real-time safe.
    pub(crate) fn guarded<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        if self.is_poisoned() {
            return None;
        }
        let mut f = Some(f);
        match shield::call(|| f.take().map(|f| f())) {
            Ok(value) => value,
            Err(fault) => {
                self.poison(fault);
                None
            }
        }
    }

    /// Lends the instance to `f` on the plugin main thread, inside the crash shield. `None` when
    /// called from another thread, re-entrantly, or when the instance is (or becomes) poisoned.
    pub(crate) fn main<R>(&self, f: impl FnOnce(&mut PluginInstance<ClapHost>) -> R) -> Option<R> {
        if !self.on_main_thread() || self.busy.swap(true, Ordering::Acquire) {
            return None;
        }
        // SAFETY: only the owner thread gets here and `busy` excludes re-entrant use, so this is
        // the only reference to the instance for the duration of `f`.
        let instance = unsafe { &mut **self.instance.get() };
        let result = self.guarded(|| f(instance));
        // A fault leaves `busy` set as well: the instance is never lent out again.
        if !self.is_poisoned() {
            self.busy.store(false, Ordering::Release);
        }
        result
    }

    /// Re-reads the latency (main thread, active plugins only). Returns `true` when it changed.
    pub(crate) fn refresh_latency(&self) -> bool {
        let Some(latency) = self.ext.latency else {
            return false;
        };
        if !self.active.load(Ordering::Acquire) {
            return false;
        }
        let Some(value) = self.main(|i| latency.get(&i.plugin_handle())) else {
            return false;
        };
        let value = value.min(MAX_LATENCY);
        let moved = self.latency.swap(value, Ordering::AcqRel) != value;
        if moved {
            self.requests.latency_moved.store(true, Ordering::Release);
        }
        moved
    }

    /// `clap_plugin_params.flush` on the inactive plugin (main thread): delivers `input` and
    /// collects the plugin's answers in `output`. Does nothing while the plugin is active or
    /// without the params extension.
    pub(crate) fn flush_params(&self, input: &EventList, output: &mut EventList) {
        let Some(ext) = self.ext.params else {
            return;
        };
        if self.active.load(Ordering::Acquire) {
            return;
        }
        let input_raw = input.input();
        let mut output_raw = output.output();
        self.main(|i| {
            let Some(mut handle) = i.inactive_plugin_handle() else {
                return;
            };
            // SAFETY: both lists are valid, initialized CLAP event lists that outlive the call.
            let (input, output) = unsafe {
                (
                    InputEvents::from_raw(&input_raw),
                    OutputEvents::from_raw_mut(&mut output_raw),
                )
            };
            ext.flush(&mut handle, input, output);
        });
    }

    /// Current parameter table.
    pub(crate) fn param_table(&self) -> ParamTable {
        lock(&self.params).clone()
    }

    /// Replaces the parameter table (after a rescan).
    pub(crate) fn set_param_table(&self, table: ParamTable) {
        *lock(&self.params) = table;
    }

    /// Module path.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// CLAP plugin id.
    pub(crate) fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Names the plug-in on the crash marker (its catalogue name; before the core is shared).
    pub(crate) fn set_marker_name(&mut self, name: &str) {
        name.clone_into(&mut self.marker_name);
    }

    /// Marks a risky main-thread call into this plug-in until the guard drops
    /// ([`crate::crash_marker`]).
    pub(crate) fn inside(&self) -> crate::crash_marker::Inside {
        crate::crash_marker::inside(crate::PluginFormatKind::Clap, &self.path, &self.marker_name)
    }

    /// The loaded module (preset discovery).
    pub(crate) fn entry(&self) -> &PluginEntry {
        &self.entry
    }
}

impl Drop for ClapCore {
    fn drop(&mut self) {
        self.check_main_thread("teardown");
        if self.is_poisoned() || !self.on_main_thread() {
            // Poisoned (or dropped on the wrong thread in a release build): the instance and the
            // module stay alive for the rest of the process. Both fields are `ManuallyDrop`.
            return;
        }
        let _inside = crate::crash_marker::inside(crate::PluginFormatKind::Clap, &self.path, "");
        let instance = self.instance.get_mut();
        // SAFETY: the instance is dropped exactly once, here; the fault path below never touches
        // it again.
        let destroyed = shield::call(|| unsafe { ManuallyDrop::drop(instance) });
        match destroyed {
            // The module is kept for the session ([`super::session`]), so this only drops a
            // reference: the entry ends at shutdown, under the shield.
            // SAFETY: the instance is gone; the module goes last.
            Ok(()) => unsafe { ManuallyDrop::drop(&mut self.entry) },
            Err(fault) => self.poison(fault),
        }
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

/// Reads the audio ports (legacy naming and channel clamping).
fn probe_ports(
    ext: &Extensions,
    handle: &clack_host::prelude::PluginMainThreadHandle<'_>,
) -> Ports {
    let mut ports = Ports::default();
    let Some(audio_ports) = ext.audio_ports else {
        return ports;
    };
    let mut buffer = AudioPortInfoBuffer::new();
    for is_input in [true, false] {
        let count = audio_ports.count(handle, is_input).min(MAX_BUSES);
        for index in 0..count {
            let Some(info) = audio_ports.get(handle, index, is_input, &mut buffer) else {
                continue;
            };
            let channels = usize::try_from(info.channel_count.clamp(1, 64)).unwrap_or(1);
            let mut name = text(info.name);
            if name.is_empty() {
                let side = if is_input { "Input" } else { "Output" };
                name = format!("{side} {}", index + 1);
            }
            let port = Port { name, channels };
            if is_input {
                ports.inputs.push(port);
            } else {
                ports.outputs.push(port);
            }
        }
    }
    ports
}

/// Reads the note input capabilities (first input port; legacy dialect rule).
fn probe_notes(
    ext: &Extensions,
    handle: &clack_host::prelude::PluginMainThreadHandle<'_>,
) -> NoteInput {
    let Some(note_ports) = ext.note_ports else {
        return NoteInput::default();
    };
    let count = note_ports.count(handle, true);
    if count == 0 {
        return NoteInput::default();
    }
    let mut buffer = NotePortInfoBuffer::new();
    let Some(info) = note_ports.get(handle, 0, true, &mut buffer) else {
        return NoteInput::default();
    };
    let preferred = info.preferred_dialect.map_or(0, |d: NoteDialect| d as u32);
    NoteInput::new(
        u16::try_from(count).unwrap_or(u16::MAX),
        info.supported_dialects.bits(),
        preferred,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_layout_marks_port_zero_as_main() {
        let ports = Ports {
            inputs: vec![
                Port {
                    name: "In".into(),
                    channels: 2,
                },
                Port {
                    name: "Side".into(),
                    channels: 1,
                },
            ],
            outputs: vec![Port {
                name: "Out".into(),
                channels: 5,
            }],
        };
        let layout = ports.layout();
        assert_eq!(layout.inputs[0].kind, BusKind::Main);
        assert!(layout.inputs[0].active_by_default);
        assert_eq!(layout.inputs[1].kind, BusKind::Aux);
        assert!(!layout.inputs[1].active_by_default);
        assert_eq!(layout.inputs[1].layout, ChannelLayout::Mono);
        assert_eq!(
            layout.outputs[0].layout,
            ChannelLayout::Discrete { channels: 5 }
        );
    }
}
