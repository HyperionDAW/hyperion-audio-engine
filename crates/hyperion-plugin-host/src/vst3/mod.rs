//! VST3 hosting through the MIT/Apache `vst3` bindings (SDK 3.8 headers).
//!
//! * [`Vst3Format`] loads modules (bundle or legacy single file), enumerates factories (versions
//!   1-3) and creates instances.
//! * An instance is split into a [`Vst3Processor`] (audio thread, `hyperion_core::Processor`) and a
//!   [`Vst3Controller`] (plugin main thread, [`crate::PluginController`]); both share the plugin
//!   objects and tear them down when the last half is dropped.
//! * [`Vst3Editor`] embeds the plugin view into a native window (resize requests, content scale).
//! * Legacy catalogue support: [`Vst3Format::catalogue_entries`] produces the entries the
//!   legacy scanner wrote and [`Vst3Format::descriptor_for_legacy`] resolves them back to a class.
//! * The host never unwinds through plugin frames and never calls the plugin from the audio thread
//!   except `process`, `setProcessing` (reset) and the audio-thread COM objects it hands over.

mod ara;
mod buses;
mod controller;
mod editor;
mod events;
mod factory;
mod format;
mod host;
mod instance;
pub mod module;
mod process;
mod processor;
mod stream;
mod util;

pub use controller::Vst3Controller;
pub use editor::Vst3Editor;
pub use factory::{FactoryInfo, Vst3ClassInfo};
pub use format::Vst3Format;
pub use module::Vst3Module;
pub use processor::Vst3Processor;
