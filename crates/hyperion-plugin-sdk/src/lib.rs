//! The Hyperion plug-in SDK: write an audio effect or instrument once in Rust and get a VST® 3
//! plug-in for Windows, macOS and Linux.
//!
//! A plug-in implements [`Plugin`]: it declares its parameters ([`ParamInfo`]), its buses
//! ([`BusConfig`]) and processes blocks through a [`ProcessContext`]. The SDK owns the parameter
//! values, the saved state ([`state::StateEnvelope`]), soft bypass with a latency-compensated dry
//! signal, and the whole VST3 surface. One [`export_vst3!`] line turns a crate of type `cdylib`
//! into a VST3 module:
//!
//! ```
//! use hyperion_plugin_sdk::{
//!     Layout, ParamInfo, Plugin, PluginInfo, ProcessContext, Setup, class_id, export_vst3,
//! };
//!
//! struct Gain;
//!
//! impl Plugin for Gain {
//!     const INFO: PluginInfo =
//!         PluginInfo::effect("My Gain", class_id(0x6D1F5C02, 0x9A7B4E31, 0x8C0D2F64, 0xB35E7A18))
//!             .vendor("My Company");
//!
//!     fn new() -> Self {
//!         Self
//!     }
//!
//!     fn params() -> Vec<ParamInfo> {
//!         vec![ParamInfo::continuous("gain", "Gain", -60.0, 12.0, 0.0).unit("dB")]
//!     }
//!
//!     fn prepare(&mut self, _setup: &Setup, _layout: &Layout) {}
//!
//!     fn process(&mut self, ctx: &mut ProcessContext<'_>) {
//!         let gain = 10f64.powf(ctx.param(0).value() / 20.0) as f32;
//!         for channel in ctx.channels_mut() {
//!             for sample in channel {
//!                 *sample *= gain;
//!             }
//!         }
//!     }
//! }
//!
//! export_vst3!(Gain);
//! # assert_eq!(hyperion_plugin_sdk::check_plugin::<Gain>(), Ok(()));
//! ```
//!
//! The [`guide`] goes from an empty folder to a plug-in in your host, step by step.
//!
//! # Threads and real-time rules
//!
//! [`Plugin::process`] and [`Plugin::reset`] run on the audio thread. They must not allocate,
//! lock, wait or do file work; everything they need is sized in [`Plugin::prepare`]. The wrapper
//! keeps the same rule: it does not allocate or wait in `process`. When another thread holds the
//! plug-in (a state is being loaded or saved), that one block is silent. All other methods run
//! off the audio thread, and an [`Editor`] lives on the host's UI thread.
//!
//! # Panics
//!
//! A panic in plug-in code never reaches the host: the call fails (a class that cannot be
//! created, a state that is refused), or, in `process`, the plug-in stays silent until the host
//! activates it again. This needs the default `panic = "unwind"`; with `panic = "abort"` a panic
//! ends the host.
//!
//! # What must stay the same after a release
//!
//! Projects of your users store these, so do not change them: the class id, the parameter keys
//! (or explicit ids) and the meaning of a parameter's plain value. You may add parameters, widen
//! ranges and rename what is shown. Raise [`PluginInfo::state_version`] when the bytes of
//! [`Plugin::save_extra`] change; [`Plugin::load_extra`] receives the version that wrote them.
//!
//! # Stability
//!
//! This is version 0.1: the Rust API may still change between 0.x versions. The saved-state
//! format and the way parameter ids are made do not change: a plug-in built with a newer SDK
//! loads the states of an older one.
//!
//! The only dependency is the `vst3` crate (VST3 interface bindings, MIT OR Apache-2.0).
//!
//! VST is a registered trademark of Steinberg Media Technologies GmbH.

pub mod bundle;
mod buses;
mod check;
mod editor;
mod events;
pub mod module_info;
mod params;
mod process;
pub mod resources;
pub mod state;
#[doc(hidden)]
pub mod wrapper;

#[allow(
    clippy::test_attr_in_doctest,
    reason = "the guide shows the reader a test to put in the plug-in"
)]
#[doc = include_str!("../docs/first-plugin.md")]
pub mod guide {}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

pub use buses::{AuxBus, BusConfig, Layout};
pub use check::{PluginError, check_plugin};
pub use editor::{Editor, EditorHost, KeyPress, Monitor, OpenFailed, ParentWindow, Size};
pub use events::{Event, EventBody};
pub use params::{ParamFlags, ParamInfo, ParamKind, ParamTable, ParamTableError, stable_id};
pub use process::{Param, ProcessContext, Setup, Transport};

/// What kind of plug-in a class is (it picks the VST3 sub-category and the bus defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Category {
    /// An audio effect (`Fx`).
    Effect,
    /// An instrument (`Instrument`).
    Instrument,
}

/// A class id: the 16 bytes of a VST3 `TUID` as they lie in memory on this platform. Hosts compare
/// these bytes, and store the id as text ([`module_info::cid_hex`]).
///
/// VST3 keeps the first eight bytes in another order on Windows, so that one id has the same text
/// everywhere. Make ids with [`class_id`] or [`class_id_from_uuid`], which do this for you: then a
/// project or preset saved on Windows finds the plug-in on macOS and Linux too.
pub type ClassId = [u8; 16];

/// Between the text order of a class id and its memory order on this platform (its own inverse).
pub(crate) const fn platform_order(b: ClassId) -> ClassId {
    if cfg!(windows) {
        [
            b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13],
            b[14], b[15],
        ]
    } else {
        b
    }
}

/// Builds a [`ClassId`] from four 32-bit words, as `FUID (a, b, c, d)` does in C++. The text form
/// of the id is the 32 hex digits of the words in order.
#[must_use]
pub const fn class_id(a: u32, b: u32, c: u32, d: u32) -> ClassId {
    let (a, b, c, d) = (
        a.to_be_bytes(),
        b.to_be_bytes(),
        c.to_be_bytes(),
        d.to_be_bytes(),
    );
    platform_order([
        a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3], c[0], c[1], c[2], c[3], d[0], d[1], d[2],
        d[3],
    ])
}

/// Builds a [`ClassId`] from UUID text (`"6f1c2d3e-0a4b-4c5d-8e9f-a0b1c2d3e4f5"`). The text form
/// of the id is the UUID without its dashes.
///
/// # Panics
/// The text is not a UUID. In a `const` this is a compile error; use [`try_class_id_from_uuid`]
/// for text known only at run time.
#[must_use]
pub const fn class_id_from_uuid(uuid: &str) -> ClassId {
    match try_class_id_from_uuid(uuid) {
        Some(id) => id,
        None => panic!("a class id needs a UUID (8-4-4-4-12 hex digits)"),
    }
}

/// [`class_id_from_uuid`] for text known only at run time; `None` when it is not a UUID.
#[must_use]
pub const fn try_class_id_from_uuid(uuid: &str) -> Option<ClassId> {
    let text = uuid.as_bytes();
    let mut id = [0u8; 16];
    let mut nibbles = 0usize;
    let mut any = false;
    let mut i = 0usize;
    while i < text.len() {
        let c = text[i];
        i += 1;
        let v = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            b'-' => continue,
            _ => return None,
        };
        if nibbles >= 32 {
            return None;
        }
        any |= v != 0;
        if nibbles.is_multiple_of(2) {
            id[nibbles / 2] = v << 4;
        } else {
            id[nibbles / 2] |= v;
        }
        nibbles += 1;
    }
    if nibbles == 32 && any {
        Some(platform_order(id))
    } else {
        None
    }
}

/// The fixed description of one plug-in class. Start with [`PluginInfo::effect`] or
/// [`PluginInfo::instrument`] and add the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PluginInfo {
    /// The name hosts show (at most 63 bytes are kept).
    pub name: &'static str,
    /// The vendor.
    pub vendor: &'static str,
    /// The vendor's web address.
    pub url: &'static str,
    /// The vendor's contact address.
    pub email: &'static str,
    /// The plug-in version text (`"1.0.0"`).
    pub version: &'static str,
    /// The plug-in version number written into saved states (see [`state::StateEnvelope`]).
    pub state_version: u32,
    /// The processor class id. Never change it after release: hosts find saved instances by it.
    pub class_id: ClassId,
    /// The controller class id; `None` derives one from [`Self::class_id`].
    pub controller_id: Option<ClassId>,
    /// Effect or instrument.
    pub category: Category,
    /// Extra VST3 sub-categories after the main one, `|`-separated (`"Delay"`, `"Synth"`).
    pub sub_categories: &'static str,
}

impl PluginInfo {
    const fn new(name: &'static str, class_id: ClassId, category: Category) -> Self {
        Self {
            name,
            vendor: "",
            url: "",
            email: "",
            version: "1.0.0",
            state_version: 1,
            class_id,
            controller_id: None,
            category,
            sub_categories: "",
        }
    }

    /// An audio effect: version `1.0.0`, state version 1, no vendor yet.
    #[must_use]
    pub const fn effect(name: &'static str, class_id: ClassId) -> Self {
        Self::new(name, class_id, Category::Effect)
    }

    /// An instrument: version `1.0.0`, state version 1, no vendor yet.
    #[must_use]
    pub const fn instrument(name: &'static str, class_id: ClassId) -> Self {
        Self::new(name, class_id, Category::Instrument)
    }

    /// Sets the vendor.
    #[must_use]
    pub const fn vendor(mut self, vendor: &'static str) -> Self {
        self.vendor = vendor;
        self
    }

    /// Sets the vendor's web address.
    #[must_use]
    pub const fn url(mut self, url: &'static str) -> Self {
        self.url = url;
        self
    }

    /// Sets the vendor's contact address.
    #[must_use]
    pub const fn email(mut self, email: &'static str) -> Self {
        self.email = email;
        self
    }

    /// Sets the version text.
    #[must_use]
    pub const fn version(mut self, version: &'static str) -> Self {
        self.version = version;
        self
    }

    /// Sets the number written into saved states.
    #[must_use]
    pub const fn state_version(mut self, state_version: u32) -> Self {
        self.state_version = state_version;
        self
    }

    /// Sets an explicit controller class id (only needed to replace an older plug-in that already
    /// has one).
    #[must_use]
    pub const fn controller_id(mut self, id: ClassId) -> Self {
        self.controller_id = Some(id);
        self
    }

    /// Sets the extra VST3 sub-categories (`"Delay"`, `"Synth|Mono"`).
    #[must_use]
    pub const fn sub_categories(mut self, sub_categories: &'static str) -> Self {
        self.sub_categories = sub_categories;
        self
    }

    /// The placeholder of a plug-in whose description comes from [`Plugin::info`] at load time:
    /// an all-zero class id, which the factory never lists.
    pub const RUNTIME: Self = Self {
        name: "",
        vendor: "",
        url: "",
        email: "",
        version: "",
        state_version: 1,
        class_id: [0; 16],
        controller_id: None,
        category: Category::Effect,
        sub_categories: "",
    };

    /// Whether the class can be listed and created (its class id is not all zero).
    #[must_use]
    pub const fn is_available(&self) -> bool {
        let mut i = 0;
        while i < 16 {
            if self.class_id[i] != 0 {
                return true;
            }
            i += 1;
        }
        false
    }

    /// The controller class id (explicit or derived: the processor id with its last two bytes
    /// inverted).
    #[must_use]
    pub const fn controller_class_id(&self) -> ClassId {
        match self.controller_id {
            Some(id) => id,
            None => {
                let mut id = self.class_id;
                id[14] = !id[14];
                id[15] = !id[15];
                id
            }
        }
    }

    /// The VST3 sub-category text (`"Fx|Delay"`, `"Instrument|Synth"`).
    #[must_use]
    pub fn vst3_sub_categories(&self) -> String {
        let main = match self.category {
            Category::Effect => "Fx",
            Category::Instrument => "Instrument",
        };
        if self.sub_categories.is_empty() {
            main.to_owned()
        } else {
            format!("{main}|{}", self.sub_categories)
        }
    }
}

/// An audio plug-in.
///
/// The wrapper creates the plug-in with [`Plugin::new`], calls [`Plugin::prepare`] whenever the
/// sample rate, block size or channel layout changes (off the audio thread; it may allocate) and
/// [`Plugin::process`] for every block on the audio thread.
pub trait Plugin: Send + 'static {
    /// The class description. A plug-in that learns its identity only when the module loads (from
    /// a file in its bundle, see [`resources`]) sets [`PluginInfo::RUNTIME`] here and overrides
    /// [`Plugin::info`].
    const INFO: PluginInfo;

    /// The class description the factory reports: [`Plugin::INFO`] unless overridden. Called off
    /// the audio thread (factory queries, instance creation); a class whose
    /// [`PluginInfo::is_available`] is false is not listed.
    fn info() -> PluginInfo
    where
        Self: Sized,
    {
        Self::INFO
    }

    /// A new instance with default settings.
    fn new() -> Self
    where
        Self: Sized;

    /// The parameters, in display order. Keys must stay stable across versions: the parameter
    /// id and saved values follow the key.
    fn params() -> Vec<ParamInfo>
    where
        Self: Sized;

    /// The buses and their default channel counts.
    fn buses() -> BusConfig
    where
        Self: Sized,
    {
        BusConfig::stereo_effect()
    }

    /// Whether the plug-in can run with `layout` (the host proposes one). The default accepts
    /// only the default layout of [`Plugin::buses`].
    fn accepts_layout(layout: &Layout) -> bool
    where
        Self: Sized,
    {
        *layout == Self::buses().default_layout()
    }

    /// Sizes everything for `setup` and `layout` (may allocate).
    fn prepare(&mut self, setup: &Setup, layout: &Layout);

    /// Clears delay lines and envelopes: processing restarts (audio thread: no allocation, no
    /// locks).
    fn reset(&mut self) {}

    /// Processes one block in place (audio thread: no allocation, no locks). Never longer than
    /// [`Setup::max_block`].
    fn process(&mut self, ctx: &mut ProcessContext<'_>);

    /// The processing latency in frames for the current settings (read after `prepare` and after
    /// a state load).
    fn latency(&self) -> u32 {
        0
    }

    /// How many frames of output follow silent input (`u32::MAX`: endless).
    fn tail(&self) -> u32 {
        0
    }

    /// Plug-in specific state saved next to the parameter values (sample paths, tables). Keep it
    /// short: a block that arrives during this call is silent.
    fn save_extra(&self) -> Vec<u8> {
        Vec::new()
    }

    /// Restores [`Plugin::save_extra`] bytes. `version` is the [`PluginInfo::state_version`] that
    /// wrote them: older states must keep loading. `data` is empty when the state has none.
    ///
    /// # Errors
    /// Return [`state::StateError::Refused`] when the bytes cannot be used, and change nothing in
    /// that case: the host is told that the state did not load, and the parameters stay as they
    /// are.
    fn load_extra(&mut self, version: u32, data: &[u8]) -> Result<(), state::StateError> {
        let _ = (version, data);
        Ok(())
    }

    /// The plug-in's window, one new value per opened window; `None` (the default) lets the host
    /// show its own generic controls. Called on the host's UI thread.
    fn editor() -> Option<Box<dyn Editor>> {
        None
    }

    /// The live signals of this instance for its window, such as the level of a meter
    /// ([`EditorHost::monitor`]). Asked once, when the instance is made: return a clone of the same
    /// [`Monitor`] you keep.
    fn monitor(&self) -> Option<Monitor> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_has_the_same_text_on_every_platform() {
        const ID: ClassId = class_id_from_uuid("00112233-4455-6677-8899-AaBbCcDdEeFf");
        assert_eq!(
            ID,
            class_id(0x0011_2233, 0x4455_6677, 0x8899_AABB, 0xCCDD_EEFF)
        );
        assert_eq!(
            module_info::cid_hex(&ID),
            "00112233445566778899AABBCCDDEEFF"
        );
        // The bytes VST3 hosts compare.
        let first = if cfg!(windows) {
            [0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66]
        } else {
            [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]
        };
        assert_eq!(ID[..8], first);
        assert_eq!(ID[8..], [0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_eq!(
            class_id_from_uuid("00112233445566778899aabbccddeeff"),
            ID,
            "dashes are optional"
        );
    }

    #[test]
    fn run_time_uuid_text_is_checked() {
        assert_eq!(try_class_id_from_uuid("0011"), None);
        assert_eq!(
            try_class_id_from_uuid("zz112233445566778899aabbccddeeff"),
            None
        );
        assert_eq!(
            try_class_id_from_uuid("00000000-0000-0000-0000-000000000000"),
            None
        );
        assert_eq!(
            try_class_id_from_uuid("00112233445566778899aabbccddeeff00"),
            None
        );
        assert!(try_class_id_from_uuid("00112233-4455-6677-8899-aabbccddeeff").is_some());
    }

    #[test]
    #[should_panic(expected = "needs a UUID")]
    fn a_short_uuid_is_refused() {
        let _ = class_id_from_uuid("0011");
    }

    #[test]
    fn the_controller_id_is_derived_or_explicit() {
        let info = PluginInfo::effect("A", class_id(1, 2, 3, 4)).sub_categories("Delay");
        assert_eq!(info.controller_class_id(), class_id(1, 2, 3, 4 ^ 0xFFFF));
        assert_eq!(info.vst3_sub_categories(), "Fx|Delay");
        let explicit = info.controller_id(class_id(9, 9, 9, 9));
        assert_eq!(explicit.controller_class_id(), class_id(9, 9, 9, 9));
        assert!(info.is_available() && !PluginInfo::RUNTIME.is_available());
    }
}
