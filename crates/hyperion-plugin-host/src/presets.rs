//! Preset files on hosted instances: putting a
//! state on a plug-in with the legacy safety net, and the `.vst3preset` path.
//!
//! The file formats live in [`crate::legacy::plugin_preset`] (`.hyperionpluginpreset`) and
//! [`crate::legacy::vst3_preset`] (`.vst3preset`). Applying a preset captures the current state
//! first; when the plug-in rejects the new one, the previous state is put back and the error
//! says whether that worked. A `.vst3preset` has no plug-in identity besides its class id, so
//! it applies only to the VST3 class it was written for. The slot's host controls stored in a
//! `.hyperionpluginpreset` are the caller's (graph) business.
//!
//! Control thread only, like [`PluginController::load_state`]. Sandboxed instances work the
//! same way (their state travels through the control channel).
//!
//! For a preset browser: [`vst3_preset_state`] turns a `.vstpreset` into the slot state without
//! an instance; [`PluginController::load_preset_file`] loads any preset file of the plug-in's
//! format into the live instance and returns the state after it (CLAP needs the plug-in).
//!
//! For a DAWproject import: [`dawproject_state`] turns a device's `State` file into the slot
//! state of the matched plug-in (VST3 `.vstpreset`, CLAP `.clap-preset`).

use core::fmt;
use std::io;

use crate::legacy::{Vst3StateBlob, vst3_preset};
use crate::{PluginController, PluginDescriptor, PluginError, PluginFormatKind, PluginState};

/// Why a preset could not be read, written or applied. The messages are the legacy host's.
#[derive(Debug)]
#[non_exhaustive]
pub enum PresetError {
    /// Missing, unreadable, empty or (`.vst3preset`) over 1 GiB.
    Unreadable,
    /// Not a HyperION preset document (an older raw-state preset).
    NoIdentity,
    /// Another plug-in's preset, or an unsupported version.
    WrongPlugin,
    /// The state inside the preset is damaged or empty.
    DamagedState,
    /// Host controls out of range or of the wrong type.
    InvalidHostControls,
    /// A preset without state is never written.
    EmptyState,
    /// The `.vst3preset` container failed validation.
    DamagedVst3Preset,
    /// The plug-in is not a VST3 plug-in.
    NotVst3,
    /// A `.vst3preset` file that is empty or over 1 GiB.
    Vst3PresetSize,
    /// A `.vst3preset` of another VST3 class (nothing was applied).
    WrongVst3Plugin,
    /// The plug-in faulted earlier in the session and is bypassed (nothing was applied).
    Faulted,
    /// The current state could not be captured (nothing was changed).
    Capture(PluginError),
    /// The plug-in rejected the preset; `restored` tells whether its previous state is back.
    Rejected {
        /// The previous state was put back.
        restored: bool,
        /// What the plug-in reported.
        error: PluginError,
    },
    /// Writing the file failed.
    Io(io::Error),
    /// A state file of a format this host does not load (VST2 `.fxp`/`.fxb`, AU `.aupreset`),
    /// or one that does not match the plug-in's format.
    UnsupportedStateFile,
}

impl fmt::Display for PresetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable => f.write_str("The preset is empty or unreadable."),
            Self::NoIdentity => f.write_str(
                "This older preset has no plugin identity. Use Import Legacy Preset only with its original plugin.",
            ),
            Self::WrongPlugin => f.write_str(
                "This preset belongs to a different plugin or an unsupported preset version.",
            ),
            Self::DamagedState => f.write_str("The preset state is damaged or empty."),
            Self::InvalidHostControls => f.write_str("The preset host controls are invalid."),
            Self::EmptyState => f.write_str("The plug-in returned no state to save."),
            Self::DamagedVst3Preset => f.write_str("The VST3 preset is damaged or unsupported."),
            Self::NotVst3 => f.write_str("This plug-in does not support VST3 presets."),
            Self::Vst3PresetSize => f.write_str("The VST3 preset is empty or too large."),
            Self::WrongVst3Plugin => f.write_str("This VST3 preset belongs to a different plug-in."),
            Self::Faulted => f.write_str(
                "The plug-in faulted earlier and is bypassed; reload it to apply presets.",
            ),
            Self::Capture(e) => write!(f, "The current plug-in preset could not be captured ({e})."),
            Self::Rejected { restored: true, .. } => {
                f.write_str("The plug-in rejected the preset; its previous state was restored.")
            }
            Self::Rejected { restored: false, .. } => f.write_str(
                "The plug-in rejected the preset and could not restore its previous state.",
            ),
            Self::Io(e) => write!(f, "The preset could not be written ({e})."),
            Self::UnsupportedStateFile => {
                f.write_str("This plug-in state file is not supported for this plug-in.")
            }
        }
    }
}

impl std::error::Error for PresetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Capture(e) | Self::Rejected { error: e, .. } => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// Puts `state` on the plug-in (`load_state`); when it fails the previous state is loaded
/// again.
///
/// # Errors
/// [`PresetError::Capture`] (nothing changed) or [`PresetError::Rejected`].
pub fn apply_state(
    controller: &mut dyn PluginController,
    state: &PluginState,
) -> Result<(), PresetError> {
    apply_with(controller, state, false)
}

/// [`apply_state`]; `checked` uses [`PluginController::load_state_checked`] for the new state.
fn apply_with(
    controller: &mut dyn PluginController,
    state: &PluginState,
    checked: bool,
) -> Result<(), PresetError> {
    let previous = controller.save_state().map_err(PresetError::Capture)?;
    let loaded = if checked {
        controller.load_state_checked(state)
    } else {
        controller.load_state(state)
    };
    loaded.map_err(|error| {
        let restored = controller.load_state(&previous).is_ok();
        PresetError::Rejected { restored, error }
    })
}

/// Canonical class id of a VST3 plug-in.
fn vst3_class(controller: &dyn PluginController) -> Result<String, PresetError> {
    descriptor_class(controller.descriptor())
}

fn descriptor_class(descriptor: &PluginDescriptor) -> Result<String, PresetError> {
    if descriptor.format != PluginFormatKind::Vst3 {
        return Err(PresetError::NotVst3);
    }
    vst3_preset::class_id_of_descriptor(&descriptor.id).ok_or(PresetError::NotVst3)
}

/// The project slot state (`VC2!`) of a `.vstpreset` / `.vst3preset` for `descriptor`, without
/// an instance: a pure conversion (validated, class checked). Loading the result gives the
/// plug-in the preset's component and controller streams; unlike
/// [`PluginController::load_preset_file`] it cannot tell whether the plug-in accepts them.
///
/// # Errors
/// [`PresetError::DamagedVst3Preset`], [`PresetError::NotVst3`],
/// [`PresetError::WrongVst3Plugin`].
pub fn vst3_preset_state(
    descriptor: &PluginDescriptor,
    preset: &[u8],
) -> Result<PluginState, PresetError> {
    let (class, blob) = vst3_preset::to_state(preset)?;
    if class != descriptor_class(descriptor)? {
        return Err(PresetError::WrongVst3Plugin);
    }
    Ok(PluginState {
        format: PluginFormatKind::Vst3,
        data: blob.encode(),
    })
}

/// Largest DAWproject state file read (the `.vst3preset` limit).
const MAX_STATE_FILE: u64 = 1 << 30;

/// The slot state for `descriptor` from a DAWproject device's `State` file (extracted to
/// `path`), without an instance:
///
/// - VST3: a `.vstpreset` / `.vst3preset`, as [`vst3_preset_state`] (class checked);
/// - CLAP: a `.clap-preset`, the plug-in's own state stream (`clap.state`) as DAWproject
///   stores it, which is what a CLAP slot keeps.
///
/// Loading the result with [`apply_state`] tells whether the plug-in accepts it.
///
/// # Errors
/// [`PresetError::Unreadable`] (missing, empty, over 1 GiB),
/// [`PresetError::UnsupportedStateFile`] (VST2, AU, LV2, or an extension that does not match
/// the plug-in's format), or as [`vst3_preset_state`].
pub fn dawproject_state(
    descriptor: &PluginDescriptor,
    path: &std::path::Path,
) -> Result<PluginState, PresetError> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let vst3 = extension == vst3_preset::STEINBERG_EXTENSION || extension == vst3_preset::EXTENSION;
    match descriptor.format {
        PluginFormatKind::Vst3 if vst3 => {}
        PluginFormatKind::Clap if extension == "clap-preset" => {}
        _ => return Err(PresetError::UnsupportedStateFile),
    }
    let size = std::fs::metadata(path)
        .map_err(|_| PresetError::Unreadable)?
        .len();
    if size == 0 || size > MAX_STATE_FILE {
        return Err(PresetError::Unreadable);
    }
    let bytes = std::fs::read(path).map_err(|_| PresetError::Unreadable)?;
    match descriptor.format {
        PluginFormatKind::Vst3 => vst3_preset_state(descriptor, &bytes),
        _ => Ok(PluginState {
            format: PluginFormatKind::Clap,
            data: bytes,
        }),
    }
}

/// The plug-in's current state as a `.vst3preset` (`Comp`, `Cont`, as a host writes it).
///
/// # Errors
/// [`PresetError::NotVst3`], [`PresetError::Capture`], or [`PresetError::DamagedState`] when
/// the plug-in gave no component state.
pub fn capture_vst3_preset(controller: &mut dyn PluginController) -> Result<Vec<u8>, PresetError> {
    let class = vst3_class(controller)?;
    let state = controller.save_state().map_err(PresetError::Capture)?;
    let blob = Vst3StateBlob::decode(&state.data)
        .filter(|b| b.component.as_ref().is_some_and(|c| !c.is_empty()))
        .ok_or(PresetError::DamagedState)?;
    vst3_preset::from_state(&class, &blob)
}

/// Applies a `.vst3preset` (validated first) to the plug-in of its class, restoring the previous
/// state when the plug-in rejects it (any `setState` refusal counts, as in the Steinberg preset
/// loader the legacy host used; [`apply_state`] follows the project-state rule and ignores
/// those results).
///
/// The checks run in the legacy order, all before the plug-in sees anything: container, VST3
/// plug-in, not faulted, same class. A VST3 instance re-reads its latency after the attempt
/// (also after a rollback) and reports a change as [`crate::HostEvent::LatencyChanged`].
///
/// # Errors
/// [`PresetError::DamagedVst3Preset`], [`PresetError::NotVst3`], [`PresetError::Faulted`],
/// [`PresetError::WrongVst3Plugin`] (another class), or as [`apply_state`].
pub fn apply_vst3_preset(
    controller: &mut dyn PluginController,
    preset: &[u8],
) -> Result<(), PresetError> {
    let (class, blob) = vst3_preset::to_state(preset)?;
    let own = vst3_class(controller)?;
    if controller.is_crashed() {
        return Err(PresetError::Faulted);
    }
    if class != own {
        return Err(PresetError::WrongVst3Plugin);
    }
    apply_with(
        controller,
        &PluginState {
            format: PluginFormatKind::Vst3,
            data: blob.encode(),
        },
        true,
    )
}

/// [`apply_vst3_preset`], then the plug-in's state after it, in the form a project slot stores
/// ([`PluginController::save_state`]): what a slot menu writes as one undo step (the state
/// before is the slot's saved state). Control thread only.
///
/// # Errors
/// As [`apply_vst3_preset`]; [`PresetError::Capture`] when the plug-in took the preset but
/// gave no state back (the preset stays applied).
pub fn apply_vst3_preset_and_save(
    controller: &mut dyn PluginController,
    preset: &[u8],
) -> Result<PluginState, PresetError> {
    apply_vst3_preset(controller, preset)?;
    controller.save_state().map_err(PresetError::Capture)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(format: PluginFormatKind) -> PluginDescriptor {
        let mut d = crate::lv2::descriptor(&crate::lv2::Lv2PluginInfo {
            uri: "urn:test".to_owned(),
            name: "Test".to_owned(),
            vendor: String::new(),
            class_uri: String::new(),
            class_label: String::new(),
            class_parents: Vec::new(),
            bundle: std::path::PathBuf::new(),
            binary: std::path::PathBuf::new(),
            has_ui: false,
            ports: Vec::new(),
        });
        d.format = format;
        d
    }

    #[test]
    fn dawproject_state_files_follow_the_plugin_format() {
        let dir = std::env::temp_dir().join(format!("hyp-dawproject-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clap = dir.join("Device.clap-preset");
        std::fs::write(&clap, b"raw clap state").unwrap();
        let state = dawproject_state(&descriptor(PluginFormatKind::Clap), &clap).unwrap();
        assert_eq!(state.format, PluginFormatKind::Clap);
        assert_eq!(state.data, b"raw clap state");

        // A CLAP state for a VST3 slot, VST2 and AU files, and LV2 are not loaded.
        for (format, name) in [
            (PluginFormatKind::Vst3, "Device.clap-preset"),
            (PluginFormatKind::Clap, "Device.fxp"),
            (PluginFormatKind::Au, "Device.aupreset"),
            (PluginFormatKind::Lv2, "Device.clap-preset"),
        ] {
            assert!(matches!(
                dawproject_state(&descriptor(format), &dir.join(name)),
                Err(PresetError::UnsupportedStateFile)
            ));
        }
        let empty = dir.join("Empty.clap-preset");
        std::fs::write(&empty, b"").unwrap();
        assert!(matches!(
            dawproject_state(&descriptor(PluginFormatKind::Clap), &empty),
            Err(PresetError::Unreadable)
        ));
        assert!(matches!(
            dawproject_state(
                &descriptor(PluginFormatKind::Clap),
                &dir.join("Missing.clap-preset")
            ),
            Err(PresetError::Unreadable)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
