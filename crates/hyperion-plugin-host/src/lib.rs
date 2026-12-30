//! Third-party plugin hosting: VST3 first, then CLAP, LV2 (Linux) and
//! AU (macOS); out-of-process scanning with a crash-proof cache; editor embedding; loading of
//! plugin states saved by HyperION 1.x.
//!
//! Contract:
//! * [`PluginFormat::scan`] runs only inside the out-of-process scanner (`hyperion-plugin-scanner`).
//! * [`PluginFormat::instantiate`] runs on the main (UI) thread and returns two halves:
//!   a [`Processor`] that moves to the audio graph and a [`PluginController`] that stays on the
//!   main thread (parameters, state, editor) — mirroring the VST3 component/controller split.
//! * Hosted processors follow the core in-place main-bus model; adapters copy to separate
//!   buffers where a format or plugin requires it.

use core::fmt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use hyperion_core::{BusInfo, BusLayout, ParamId, ParamInfo, Processor};

pub mod ara;
pub mod au;
pub mod clap;
pub mod crash_marker;
pub mod editor_open;
pub mod fonts_ahead;
pub mod generator;
pub mod hosting;
pub mod legacy;
pub mod load_limits;
pub mod load_timing;
pub mod lv2;
pub mod memory;
pub mod memory_report;
pub mod mpe;
pub mod param_notice;
mod param_queue;
pub mod presets;
pub mod recovery;
pub mod rehearsal;
mod reported;
#[cfg(all(windows, feature = "sandbox"))]
pub mod sandbox;
pub mod scan;
pub mod shield;
pub mod vst3;
mod wake;
pub mod warmup;

pub use self::au::AuFormat;
pub use self::clap::{ClapController, ClapEditor, ClapFormat, ClapProcessor};
pub use self::editor_open::{EditorOpenPoll, EditorOpenReport, EditorOpenTicket, OpenStep};
pub use self::lv2::Lv2Format;
pub use self::param_notice::{ParamChangeOrigin, ParamNotice, ParamNotices};
pub use self::vst3::{Vst3Controller, Vst3Editor, Vst3Format, Vst3Processor};
pub use self::wake::IdleWaker;

/// Plugin format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PluginFormatKind {
    /// Steinberg VST3.
    Vst3,
    /// CLever Audio Plugin.
    Clap,
    /// LV2 (Linux).
    Lv2,
    /// Apple Audio Unit (macOS).
    Au,
    /// Built-in HyperION processor.
    Internal,
}

/// Broad plugin category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PluginCategory {
    /// Generates audio from notes.
    Instrument,
    /// Processes audio.
    Effect,
    /// Processes notes/MIDI only.
    NoteEffect,
    /// Analysis/metering.
    Analyzer,
    /// Anything else.
    Other,
}

/// Everything the scanner learns about one plugin class (persisted in the scan cache).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDescriptor {
    /// Format.
    pub format: PluginFormatKind,
    /// Format-specific unique id (VST3 class UID hex, CLAP id, LV2 URI, AU type/subtype/manufacturer).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Vendor.
    pub vendor: String,
    /// Version string.
    pub version: String,
    /// Category.
    pub category: PluginCategory,
    /// Format sub-categories ("Fx|Dynamics").
    pub sub_categories: Vec<String>,
    /// Bundle/library path.
    pub path: PathBuf,
    /// Default bus layout.
    pub layout: BusLayout,
    /// Provides an editor.
    pub has_editor: bool,
    /// SDK version reported by the plugin.
    pub sdk_version: String,
}

/// Native parent window for editor embedding (main thread only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParentWindow {
    /// Win32 `HWND`.
    Win32 {
        /// Window handle.
        hwnd: isize,
    },
    /// AppKit `NSView*`.
    AppKit {
        /// View pointer.
        ns_view: *mut core::ffi::c_void,
    },
    /// X11 window id.
    X11 {
        /// Window id.
        window: u64,
    },
}

/// Opaque plugin state blob in this host's container format for the given plugin format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginState {
    /// Format the blob belongs to.
    pub format: PluginFormatKind,
    /// Serialized state.
    pub data: Vec<u8>,
}

/// Instantiation parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct InstantiateConfig {
    /// Sample rate (Hz).
    pub sample_rate: f64,
    /// Maximum block size.
    pub max_block_frames: u32,
    /// Requested layout (`None` = plugin default).
    pub layout: Option<BusLayout>,
    /// Instruments with more than one output bus get every bus enabled at its default
    /// arrangement instead of the legacy negotiation (the 1.x multi-output rule). Set it for the
    /// instruments of [`legacy::OutputBusList`] and for multi-output slots; ignored with an
    /// explicit `layout` and for CLAP (its ports are always all active).
    pub all_output_buses: bool,
}

impl InstantiateConfig {
    /// Plugin default layout, legacy output-bus negotiation.
    pub fn new(sample_rate: f64, max_block_frames: u32) -> Self {
        Self {
            sample_rate,
            max_block_frames,
            layout: None,
            all_output_buses: false,
        }
    }
}

/// Events a plugin raises toward the host (delivered on the main thread).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum HostEvent {
    /// Latency changed: re-query and update PDC.
    LatencyChanged,
    /// User started editing a parameter in the plugin UI.
    GestureBegin(ParamId),
    /// Parameter value changed from the plugin side (normalized): the user in the plug-in's
    /// editor or the plug-in itself. Values the host wrote are never reported, also when the
    /// plug-in reports them back quantised ([`param_notice`] has the rules).
    ParamChanged(ParamId, f64),
    /// User finished editing a parameter.
    GestureEnd(ParamId),
    /// Plugin requests a restart (bus or parameter set changed).
    RestartRequested,
    /// State changed; the project is dirty.
    StateDirty,
    /// Editor asks for a new size (logical pixels).
    ResizeRequested {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
    },
    /// The program list changed: read [`PluginController::programs`] again. CLAP preset
    /// discovery runs in the background, so a first `programs` call may be empty; this event
    /// follows when the list is there.
    ProgramsChanged,
    /// The parameter list or its descriptions changed (CLAP `rescan` with `INFO`/`ALL`, VST3
    /// `restartComponent(kParamTitlesChanged)`): read [`PluginController::params`] again; names,
    /// ranges, flags and even the set of ids may differ. Values that changed without the list
    /// changing arrive as [`HostEvent::ParamChanged`] instead.
    ParamsChanged,
    /// Parameter changes of the plug-in were lost on their way to the controller (the queue
    /// from the audio thread was full): read the values you care about again.
    ParamValuesChanged,
    /// The plugin (or the sandbox process hosting it) crashed; its node is muted. Raised once.
    /// In process, the crash shield contains the fault wherever it happens (the audio thread
    /// only marks the instance poisoned) and the next [`PluginController::idle`] raises the
    /// event on the main thread; [`PluginController::next_idle_deadline`] asks for that idle.
    Crashed {
        /// The host may create a fresh instance and restore the last saved state.
        restartable: bool,
    },
}

/// Errors from plugin hosting.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginError {
    /// Library could not be loaded.
    LoadFailed(String),
    /// Plugin class not found in the library.
    NotFound(String),
    /// Plugin rejected the configuration.
    Rejected(String),
    /// State blob could not be applied.
    InvalidState(String),
    /// Operation not supported by this plugin or format.
    Unsupported,
    /// Plugin crashed or timed out (scanner/sandbox).
    Crashed(String),
    /// A sandboxed plug-in did not finish opening in time (a slow first load, not a crash): the
    /// message names the plug-in and the load step it was in. The sandbox process was ended;
    /// opening it again may succeed.
    TimedOut(String),
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LoadFailed(m) => write!(f, "plugin load failed: {m}"),
            Self::NotFound(m) => write!(f, "plugin not found: {m}"),
            Self::Rejected(m) => write!(f, "plugin rejected configuration: {m}"),
            Self::InvalidState(m) => write!(f, "invalid plugin state: {m}"),
            Self::Unsupported => f.write_str("operation not supported by this plugin"),
            Self::Crashed(m) => write!(f, "plugin crashed: {m}"),
            Self::TimedOut(m) => write!(f, "plugin timed out: {m}"),
        }
    }
}

impl std::error::Error for PluginError {}

/// An open plugin editor (main thread). Dropping it closes the editor.
///
/// Sizes are logical pixels (physical pixels divided by the content scale on Windows and X11,
/// points on macOS). The embedding contract with the UI toolkit (container window, resize
/// negotiation, scale, focus) is part of the UI crate's contract.
pub trait PluginEditor {
    /// Current size in logical pixels.
    fn size(&self) -> (u32, u32);
    /// Whether the user may resize the editor.
    fn can_resize(&self) -> bool;
    /// Requests a new size; returns the size the plugin accepted. A fixed-size editor is not
    /// called and reports its current size. Resize requests the plugin makes while this call
    /// runs are not reported as [`HostEvent::ResizeRequested`]: the return value is the answer.
    fn set_size(&mut self, width: u32, height: u32) -> (u32, u32);
    /// Sets the content scale factor (HiDPI). Like [`Self::set_size`] it raises no
    /// [`HostEvent::ResizeRequested`] for what the plugin asks during the call; read
    /// [`Self::native_size`] afterwards.
    fn set_scale(&mut self, scale: f64);

    /// Current size in the unit of the parent's window system: physical pixels on Windows and
    /// X11, points on macOS. The container window is sized with this value (a logical size can be
    /// one physical pixel off at fractional scales).
    fn native_size(&self) -> (u32, u32) {
        self.size()
    }

    /// Tells the editor that its container gained or lost the keyboard focus.
    fn set_focus(&mut self, focused: bool) {
        let _ = focused;
    }

    /// Hands the editor a mouse wheel turn the container received (`distance` in wheel notches,
    /// positive away from the user). Returns whether the plugin used it; `false` leaves the turn
    /// to the host. Formats whose editors take their input straight from the window system
    /// never use it.
    fn wheel(&mut self, distance: f32) -> bool {
        let _ = distance;
        false
    }

    /// Offers a key press to the editor before the container acts on it (a transport shortcut
    /// such as Space must not fire while the plugin's own text field is being typed into). Only
    /// presses are offered; releases reach the plugin's window the native way. The call runs
    /// inside the plugin's crash shield.
    fn offer_key(&mut self, key: OfferedKey) -> KeyAnswer {
        let _ = key;
        KeyAnswer::Unsupported
    }
}

/// A non-character key of a key press offered with [`PluginEditor::offer_key`]. The numbers are
/// the VST3 `VirtualKeyCodes` values; they also travel to the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
#[allow(missing_docs, reason = "the variant names are the key names")]
pub enum EditorKey {
    Back = 1,
    Tab = 2,
    Return = 4,
    Escape = 6,
    Space = 7,
    End = 9,
    Home = 10,
    Left = 11,
    Up = 12,
    Right = 13,
    Down = 14,
    PageUp = 15,
    PageDown = 16,
    Enter = 19,
    Insert = 21,
    Delete = 22,
    F1 = 40,
    F2 = 41,
    F3 = 42,
    F4 = 43,
    F5 = 44,
    F6 = 45,
    F7 = 46,
    F8 = 47,
    F9 = 48,
    F10 = 49,
    F11 = 50,
    F12 = 51,
}

impl EditorKey {
    /// The key's number (VST3 `VirtualKeyCodes`).
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// The key with this number, if it is one of ours.
    #[must_use]
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Back,
            2 => Self::Tab,
            4 => Self::Return,
            6 => Self::Escape,
            7 => Self::Space,
            9 => Self::End,
            10 => Self::Home,
            11 => Self::Left,
            12 => Self::Up,
            13 => Self::Right,
            14 => Self::Down,
            15 => Self::PageUp,
            16 => Self::PageDown,
            19 => Self::Enter,
            21 => Self::Insert,
            22 => Self::Delete,
            40 => Self::F1,
            41 => Self::F2,
            42 => Self::F3,
            43 => Self::F4,
            44 => Self::F5,
            45 => Self::F6,
            46 => Self::F7,
            47 => Self::F8,
            48 => Self::F9,
            49 => Self::F10,
            50 => Self::F11,
            51 => Self::F12,
            _ => return None,
        })
    }
}

/// Modifier keys held during a key press, in VST3's terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct KeyModifiers {
    /// Shift.
    pub shift: bool,
    /// Alt (Option on macOS).
    pub alt: bool,
    /// The shortcut key: Ctrl on Windows and Linux, Command on macOS.
    pub command: bool,
    /// The Control key on macOS; unused elsewhere.
    pub control: bool,
}

/// A key press the container offers to the editor before acting on it itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct OfferedKey {
    /// The character the press types, if any.
    pub character: Option<char>,
    /// The key, when it is not a plain character key.
    pub key: Option<EditorKey>,
    /// Modifiers held.
    pub modifiers: KeyModifiers,
}

/// What the editor did with an [`OfferedKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyAnswer {
    /// The plugin used the press; the container must not act on it or deliver it again.
    Consumed,
    /// The plugin has no use for it; the container's own shortcut may run.
    NotConsumed,
    /// The editor cannot be asked (the format has no such call, or the plugin has faulted);
    /// the container decides with what it knows about the focused window.
    Unsupported,
}

/// Main-thread half of a plugin instance.
pub trait PluginController {
    /// Descriptor of this instance.
    fn descriptor(&self) -> &PluginDescriptor;
    /// Parameter metadata.
    fn params(&self) -> &[ParamInfo];
    /// Current normalized value.
    fn param_value(&self, id: ParamId) -> f64;
    /// Plugin-formatted display string for a normalized value.
    fn format_param(&self, id: ParamId, normalized: f64) -> String;
    /// The normalized value the plug-in reads from `text` typed by the user (the reverse of
    /// [`PluginController::format_param`]: VST3 `getParamValueByString`, CLAP
    /// `params.text_to_value`). `None` when the plug-in cannot parse it or has no such call;
    /// the caller then falls back to its own reading. Most VST3 plug-ins report a plain range
    /// of `0..=1`, so "6" typed into a gain shown as "+0.00 dB" is not a plain value; only the
    /// plug-in knows its display units ("6" once gave +30 dB on a limiter).
    fn parse_param(&self, id: ParamId, text: &str) -> Option<f64> {
        let _ = (id, text);
        None
    }
    /// Serializes the full state.
    fn save_state(&mut self) -> Result<PluginState, PluginError>;
    /// Restores a state (including 1.x state blobs converted by the format adapter).
    fn load_state(&mut self, state: &PluginState) -> Result<(), PluginError>;
    /// Like [`PluginController::load_state`], but fails with [`PluginError::Rejected`] when the
    /// plug-in reports that it refused the state (VST3 `setState` / `setComponentState` results,
    /// as the Steinberg preset loader checks them). `load_state` ignores those results, like the
    /// legacy host's project state. Formats without such a result use `load_state`.
    fn load_state_checked(&mut self, state: &PluginState) -> Result<(), PluginError> {
        self.load_state(state)
    }
    /// Whether an editor is available.
    fn has_editor(&self) -> bool;
    /// Opens the editor inside `parent` at content scale 1.
    fn open_editor(&mut self, parent: ParentWindow) -> Result<Box<dyn PluginEditor>, PluginError>;

    /// Opens the editor inside `parent` for a display with the given content scale (monitor DPI
    /// divided by 96 on Windows). Formats that want the scale before the editor is parented
    /// (CLAP) get it there.
    fn open_editor_scaled(
        &mut self,
        parent: ParentWindow,
        scale: f64,
    ) -> Result<Box<dyn PluginEditor>, PluginError> {
        let mut editor = self.open_editor(parent)?;
        editor.set_scale(scale);
        Ok(editor)
    }

    /// Starts opening the editor inside `parent` (content scale as in
    /// [`PluginController::open_editor_scaled`]) without waiting for it: poll the ticket with
    /// [`PluginController::poll_editor_open`] once per frame until it is no longer
    /// [`EditorOpenPoll::Pending`], drawing an "opening editor…" state meanwhile.
    ///
    /// A sandboxed controller sends the open to its process and returns at once; the open has
    /// the editor open time limit (`SandboxConfig::editor_open_timeout` where
    /// the sandbox is built in), after which the process is ended and the poll fails. Other calls
    /// on the controller while an open runs first wait for it to finish (they would queue behind
    /// it in the sandbox anyway); [`PluginController::idle`] does not wait. In-process formats
    /// (the default) open here, as `open_editor_scaled` does, and the first poll hands over the
    /// result.
    ///
    /// `parent` must stay alive until the poll returns `Ready`, `Failed` or `Cancelled`.
    ///
    /// # Errors
    /// When the open cannot start (a sandbox process that is gone, another open still running,
    /// a parent the format cannot use).
    fn begin_editor_open(
        &mut self,
        parent: ParentWindow,
        scale: f64,
    ) -> Result<EditorOpenTicket, PluginError> {
        Ok(EditorOpenTicket::finished(
            self.open_editor_scaled(parent, scale),
        ))
    }

    /// The state of an open started with [`PluginController::begin_editor_open`]. Never waits.
    /// After `Ready`, `Failed` or `Cancelled` the ticket is used up;
    /// [`PluginController::last_editor_open`] then holds the open's report (not for `Cancelled`).
    fn poll_editor_open(&mut self, ticket: &mut EditorOpenTicket) -> EditorOpenPoll {
        ticket.take_finished().unwrap_or(EditorOpenPoll::Pending)
    }

    /// Cancels an open (the user closed the editor's window while it opened). Never waits.
    ///
    /// A finished open's editor is closed at once. A sandboxed open cannot be stopped inside the
    /// plug-in: it finishes in the background and its editor is closed then, the instance stays
    /// usable. Keep `parent` alive (hidden) and keep polling until the poll returns
    /// [`EditorOpenPoll::Cancelled`] (at the latest after the open time limit); destroying
    /// `parent` earlier leaves the plug-in building its window in a parent that is gone.
    fn cancel_editor_open(&mut self, ticket: &mut EditorOpenTicket) {
        ticket.cancel_finished();
    }
    /// Installs the handler for plugin-to-host events.
    fn set_host_event_handler(&mut self, handler: Box<dyn FnMut(HostEvent)>);

    /// Hands every [`ParamNotice`] since the last call to `f`, oldest first.
    ///
    /// The controller folds its own events into a [`ParamNotices`] before it passes them to the
    /// host event handler, so the notices do not depend on which handler is installed (an editor
    /// container may replace it), and also without a handler. They appear when the events are
    /// delivered, which is in [`PluginController::idle`] (edits from the editor, output values
    /// and gestures from the processor, value rescans); a format may also deliver some inside
    /// `load_state`, `set_program` or `set_param_value`. Without idle calls almost none appear.
    /// Main thread. Formats without parameter events keep the default, which hands nothing.
    fn drain_param_notices(&mut self, _f: &mut dyn FnMut(ParamNotice)) {}

    /// `true` once after the plug-in asked for a restart ([`HostEvent::RestartRequested`]:
    /// VST3 `restartComponent` with a bus, routing or parameter-id flag, CLAP `request_restart`
    /// or an audio-port rescan) since the last call. The host then takes the processor out of
    /// the audio path, releases it and prepares it again with the current rate and block size
    /// (main thread). Like [`PluginController::drain_param_notices`] it does not depend on the
    /// installed handler (an editor may replace it). Requests arrive in
    /// [`PluginController::idle`]. The default (formats without restarts) never asks.
    fn take_restart_request(&mut self) -> bool {
        false
    }

    /// `true` once after the parameter list changed ([`HostEvent::ParamsChanged`]) since the
    /// last call: read [`PluginController::params`] again; ids are kept, indices and ranges may
    /// differ. Independent of the installed handler, delivered in [`PluginController::idle`].
    /// The default never reports a change.
    fn take_params_changed(&mut self) -> bool {
        false
    }

    /// `true` once when the instance's state may differ from what
    /// [`PluginController::save_state`] returned at the previous call, so a periodic reader (the
    /// autosave) can leave a quiet plug-in alone: a parameter the plug-in or its editor moved,
    /// a gesture, a values or list rescan, a restart request, the plug-in's own "state dirty"
    /// (VST3 `setDirty`, CLAP `state.mark_dirty`), a host write, a state or preset load, an
    /// editor opening, and the first call. Values automation writes from the processor do not
    /// count. Events count once [`PluginController::idle`] delivered them; a reader treats an
    /// instance with work waiting ([`PluginController::next_idle_deadline`]) as touched too.
    /// The default (formats that cannot tell) is always `true`: read every time.
    fn take_state_touched(&mut self) -> bool {
        true
    }

    /// Delivers pending plugin-to-host events (edits, restarts, latency changes, output parameter
    /// values) to the handler and runs main-thread work the plugin asked for (CLAP callbacks and
    /// timers). Main thread. Call it at frame rate (at least 30 Hz) while the editor is open or the
    /// transport runs, and otherwise no later than [`PluginController::next_idle_deadline`].
    fn idle(&mut self) {}

    /// The latest time the next [`PluginController::idle`] call should happen, or `None` when
    /// nothing is pending (a host loop may then sleep until the waker fires).
    ///
    /// A past instant means "now". Pending requests that need several idles (edits the processor
    /// has not seen yet) are retried at most every 10 ms. Values the processor reports while it
    /// runs (output parameters, automation mirroring) do not count: the audio thread never wakes
    /// the host, and those values wait for the frame-rate idle of a running transport.
    fn next_idle_deadline(&self) -> Option<Instant> {
        None
    }

    /// Installs the waker called when the plugin asks for main-thread work outside
    /// [`PluginController::idle`] (CLAP `request_callback`, restart and rescan requests, edits
    /// from the plugin editor, VST3 `restartComponent`, ...). It may be called from any thread
    /// except the audio thread while the processor is inside `process`, and it must be cheap
    /// (post a message, set an event). Replaces an earlier waker.
    fn set_idle_waker(&mut self, waker: IdleWaker) {
        let _ = waker;
    }

    /// `true` when the plug-in declares a MIDI/note output (VST3: an event output bus; CLAP: a
    /// note output port), so its `events_out` are worth passing on to what follows it. Read at
    /// creation; `false` for formats that do not report it.
    fn has_midi_output(&self) -> bool {
        false
    }

    /// Flag the instance raises when its processor has work waiting that a resting engine would
    /// not see: CLAP `request_process`; for VST3, edits from the plug-in editor (`performEdit`)
    /// and every message the edit controller sends to the audio component (how a VST3 editor's
    /// keyboard reaches its DSP); for a sandboxed instance, the worker's flag carried back by
    /// each [`PluginController::idle`]. Any thread raises it with a relaxed store and never
    /// clears it: the engine's idle gate reads and clears it. The same `Arc` for the instance's
    /// life; read it once at creation. `None` for formats that cannot tell.
    fn editor_wake(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        None
    }

    /// Flag the instance raises when a host edit ([`PluginController::set_param_value`], and
    /// for VST3 an edit of the plug-in's editor) waits in the queue to its active processor:
    /// only a processed block hands the edit to the plug-in's audio side, so a resting engine
    /// runs one short pass when it sees the flag (its state, and what a save reads, then hold
    /// the edit). Raised with a relaxed store on the plug-in main thread; the engine's idle
    /// gate reads and clears it. The same `Arc` for the instance's life; read it once at
    /// creation. `None` when edits reach the plug-in without its audio side.
    fn host_edit_wake(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        None
    }

    /// Whether host edits sent to the active processor have not reached the plug-in yet: a
    /// state read now ([`PluginController::save_state`]) would miss them. Hands edits waiting
    /// for room to the queue first, and raises [`PluginController::host_edit_wake`] again
    /// while any are in flight, so a resting engine runs the block that delivers them. Plug-in
    /// main thread. `false` for formats that deliver edits without the audio side.
    fn host_edits_in_flight(&mut self) -> bool {
        false
    }

    /// `true` when the plug-in takes MIDI/notes (VST3: an event input bus; CLAP: a note input
    /// port; formats that pass raw MIDI: always). Read at creation, cheap, control thread; works
    /// for sandboxed instances (from the instance's [`PluginController::mpe_profile`]). The
    /// legacy MIDI focus follows a click in a plug-in's editor to its track only for a plug-in
    /// that takes MIDI or is an instrument.
    fn accepts_midi(&self) -> bool {
        self.mpe_profile().route != mpe::MpeRoute::NoMidi
    }

    /// Every audio output bus the plug-in declares, active or not, main first, each with its name
    /// and channel layout (`active_by_default` as the plug-in reports it). The legacy
    /// "Multi-output" slot menu names the auxiliary buses before multi-output is switched on.
    /// Read at creation; works for sandboxed instances too. The default (formats without
    /// inactive buses) is the descriptor's outputs.
    fn output_buses(&self) -> Vec<BusInfo> {
        self.descriptor().layout.outputs.clone()
    }

    /// Disables the instance as if it had faulted (see [`PluginController::is_crashed`]), for
    /// faults the host caught itself, for example in a window procedure of the plugin editor
    /// that the host dispatched outside [`PluginController::run_shielded`].
    fn poison(&mut self) {}

    /// Runs host code that calls into the plugin outside this crate (the UI toolkit dispatching
    /// a window message to the plugin editor) inside the crash shield. A fault poisons the
    /// instance and returns [`PluginError::Crashed`]; a poisoned instance does not run `call`.
    /// Main thread. Without a shield ([`shield::PROTECTED`]) `call` runs unprotected.
    fn run_shielded(&mut self, call: &mut dyn FnMut()) -> Result<(), PluginError> {
        call();
        Ok(())
    }

    /// Sets a parameter from the host side (generic editor, remote control, preset morphing):
    /// updates the controller and forwards the value to the processor at its next block.
    /// Automation inside the audio stream travels as `EventBody::Param` instead.
    fn set_param_value(&mut self, id: ParamId, normalized: f64) -> Result<(), PluginError> {
        let _ = (id, normalized);
        Err(PluginError::Unsupported)
    }

    /// Soft bypass through the plugin's own bypass parameter (tails and internal state are kept).
    /// The legacy hard skip (plugin not called) is a graph decision and needs nothing here.
    fn set_bypassed(&mut self, bypassed: bool) -> Result<(), PluginError> {
        let _ = bypassed;
        Err(PluginError::Unsupported)
    }

    /// Names of the programs (presets) the plugin itself offers, in order; empty when it has
    /// none, in which case the host offers only saving and loading the state. Program selection
    /// lives on this control-thread side: the processor only sees the resulting parameter
    /// changes.
    ///
    /// VST3: the program list of the unit that owns the program-change parameter (`IUnitInfo`),
    /// or that parameter's value strings. CLAP: the presets the module's preset-discovery
    /// providers report for this plugin, when it implements `clap_plugin_preset_load`
    /// (discovered on the first call).
    fn programs(&self) -> Vec<String> {
        Vec::new()
    }

    /// Index into [`PluginController::programs`] of the current program, `None` without programs.
    fn current_program(&self) -> Option<usize> {
        None
    }

    /// Output buses the plugin offers that the negotiation left disabled (VST3 auxiliary
    /// outputs). An instrument that faults with some disabled is listed in
    /// [`legacy::OutputBusList`] so its next load enables them all. `0` for CLAP and for
    /// sandboxed instances.
    fn disabled_output_buses(&self) -> usize {
        0
    }

    /// What MPE traffic the plug-in can receive ([`mpe`]), read on the main thread when the
    /// instance is set up: whether it hears the RPN messages itself, bends per member channel,
    /// its assumed bend range and its on/off "MPE" parameter. The default (formats that pass raw
    /// MIDI) hears everything.
    fn mpe_profile(&self) -> mpe::MpeProfile {
        mpe::MpeProfile::raw_midi(self.params())
    }

    /// Selects program `index` of [`PluginController::programs`] (control thread) and returns the
    /// state after it, for the project's undo chain (the state before is the caller's
    /// [`PluginController::save_state`]). The plugin's parameters change with it: read them again
    /// after the next [`PluginController::idle`].
    ///
    /// VST3 delivers the program change to the processor at its next block, so the component
    /// part of the returned state may still hold the previous program until then.
    fn set_program(&mut self, index: usize) -> Result<PluginState, PluginError> {
        let _ = index;
        Err(PluginError::Unsupported)
    }

    /// Loads a preset file of the plugin's own format into this live instance (control thread,
    /// never the audio thread) and returns the state after it, for the project slot (the state
    /// before is the caller's [`PluginController::save_state`], for undo). The instance keeps
    /// the preset.
    ///
    /// VST3: a `.vstpreset` / `.vst3preset` of this class, validated first, loaded the way the
    /// Steinberg preset loader does (a refusal fails and leaves the previous state). Without a
    /// live instance, [`presets::vst3_preset_state`] gives the same state. CLAP: any file the
    /// plugin's `clap_plugin_preset_load` accepts (CLAP preset files are plugin-specific, so
    /// there is no conversion without the plugin).
    fn load_preset_file(&mut self, path: &std::path::Path) -> Result<PluginState, PluginError> {
        let _ = path;
        Err(PluginError::Unsupported)
    }

    /// Latency last reported by the plugin, in frames (main-thread view of
    /// `Processor::latency_frames`, refreshed when the plugin announces a change).
    fn latency_frames(&self) -> u32 {
        0
    }

    /// `true` once the plugin faulted inside the crash shield. The instance is then disabled for
    /// the rest of the session: its processor outputs silence and reports
    /// `ProcessStatus::Error`, controller calls fail with [`PluginError::Crashed`] (saves return
    /// the last known state) and dropping it leaks the plugin instead of calling into it.
    fn is_crashed(&self) -> bool {
        false
    }

    /// Asks the audio half to clear the plug-in's DSP state (`Processor::reset`: delay lines,
    /// envelopes, voices) at the start of its next block. Control thread; lock-free: only a flag
    /// is set, the audio thread never waits, and the adapter's own buffers are cleared with it.
    /// Host-side state around the slot (PDC lines, side-chain feeds, fades) belongs to the
    /// engine, which resets it at the same block boundary. Nothing happens while the processor
    /// is not being processed, and for a crashed instance. The default does nothing.
    fn request_reset(&mut self) {}

    /// Input events the audio half could not hand to the plug-in in the block they belonged to,
    /// since the instance was created (more events in one block than the adapter's fixed lists
    /// hold). A parameter change that did not fit is not lost: its last value reaches the
    /// plug-in at the start of the next block (CLAP, sandbox) or replaces the last point of the
    /// block (VST3). Notes and other events that did not fit are gone. Diagnostic; any thread.
    fn dropped_event_count(&self) -> u64 {
        0
    }

    /// Blocks the audio half answered with silence because the plug-in refused to start
    /// processing (CLAP `start_processing` returned false; the next block tries again), since
    /// the instance was created. Diagnostic; any thread. The default reports 0.
    fn start_refused_count(&self) -> u64 {
        0
    }

    /// Blocks the plug-in's own process call answered with an error (CLAP
    /// `CLAP_PROCESS_ERROR`; the block is then silent), since the instance was created.
    /// Diagnostic; any thread. The default reports 0.
    fn process_error_count(&self) -> u64 {
        0
    }

    /// Where the time of the last editor open went and how it ended (create, attach and first
    /// size steps, the whole call, the error); `None` before the first open. Every
    /// [`Self::open_editor`] / [`Self::open_editor_scaled`] attempt replaces it, success or
    /// failure. Main thread. The default (formats without timing) reports `None`.
    fn last_editor_open(&self) -> Option<EditorOpenReport> {
        None
    }

    /// Current private memory, in bytes, of the dedicated host process of this instance
    /// (sandboxed hosting); `None` for an instance that shares the application process, or when
    /// the process is gone. Main thread; see [`memory`].
    fn host_process_memory_bytes(&self) -> Option<u64> {
        None
    }
}

/// A freshly created plugin instance.
pub struct PluginInstance {
    /// Audio half; moves into the graph.
    pub processor: Box<dyn Processor>,
    /// Main-thread half.
    pub controller: Box<dyn PluginController>,
}

impl fmt::Debug for PluginInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginInstance")
            .field("descriptor", self.controller.descriptor())
            .finish()
    }
}

/// A plugin format implementation.
pub trait PluginFormat: Send + Sync {
    /// Format kind.
    fn kind(&self) -> PluginFormatKind;
    /// Standard install locations for this platform.
    fn default_search_paths(&self) -> Vec<PathBuf>;
    /// `true` if `path` looks like a plugin of this format.
    fn is_plugin_path(&self, path: &Path) -> bool;
    /// Lists plugin classes in one bundle. Runs only in the out-of-process scanner.
    fn scan(&self, path: &Path) -> Result<Vec<PluginDescriptor>, PluginError>;
    /// Creates an instance on the main thread.
    fn instantiate(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError>;
}
