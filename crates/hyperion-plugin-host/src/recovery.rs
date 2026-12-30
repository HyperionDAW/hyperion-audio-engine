//! Turning a crashed plug-in back on.
//!
//! When a plug-in faults, its instance is poisoned ([`crate::shield`]): it is never called again,
//! an effect's slot falls back to its dry signal and an instrument goes silent (the engine fades
//! both, see `ProcessStatus::Error`). The legacy host then showed a notice ("{plugin} stopped
//! working" / "Hyperion turned it off on {track} so the audio keeps playing. Saving still
//! works.") with a "Turn back on" button. The button loaded a fresh instance of the same plug-in
//! into the same slot with the last state the host knew; the faulted instance was leaked. There
//! was no automatic restart: a plug-in that crashed once is likely to crash again on the same
//! material, so the user decides. The application keeps that rule.
//!
//! This module is the plug-in side of the button:
//! - [`FaultedInstance::capture`] takes what the host knows about a crashed instance without
//!   calling into it (descriptor, last known state) and teaches [`OutputBusList`] about an
//!   instrument that faulted with output buses disabled.
//! - [`reenable`] marks the plug-in as crashed in this session ([`HostingPolicy::mark_crashed`],
//!   so the hosting policy moves it into the sandbox when one is available; the legacy host
//!   reloaded it in its own process), instantiates it again and restores the state.
//!
//! The notice, the slot replacement and the slot's own settings (level compensation, track
//! name) belong to the application and the engine. Main thread only.

use crate::hosting::{self, Hosting, HostingDecision, HostingPolicy, PluginKey, SandboxSetup};
use crate::legacy::OutputBusList;
use crate::{
    InstantiateConfig, PluginController, PluginDescriptor, PluginError, PluginInstance, PluginState,
};

/// What the host knows about a crashed instance.
#[derive(Debug, Clone, PartialEq)]
pub struct FaultedInstance {
    /// The instance's descriptor (host-side copy; its layout is the one that was negotiated).
    pub descriptor: PluginDescriptor,
    /// The last state saved or loaded before the fault; `None` when there was none.
    pub last_state: Option<PluginState>,
    /// The fault taught [`OutputBusList`] to enable every output bus of this instrument.
    pub learned_all_outputs: bool,
}

impl FaultedInstance {
    /// Captures a crashed instance (`None` when it has not crashed). Makes no call into plug-in
    /// code: a crashed controller answers from host-side copies. With `outputs`, an instrument
    /// that faulted with output buses disabled is added to the list (and its file).
    pub fn capture(
        controller: &mut dyn PluginController,
        outputs: Option<&mut OutputBusList>,
    ) -> Option<Self> {
        if !controller.is_crashed() {
            return None;
        }
        let descriptor = controller.descriptor().clone();
        let last_state = controller.save_state().ok();
        // A failed write keeps the key in memory; the next load still enables every bus.
        let learned_all_outputs = outputs.is_some_and(|list| {
            let before = list.contains(&descriptor);
            let _ = list.learn_from_fault(&descriptor, &*controller);
            !before && list.contains(&descriptor)
        });
        Some(Self {
            descriptor,
            last_state,
            learned_all_outputs,
        })
    }

    /// The plug-in's identity for [`HostingPolicy`].
    pub fn key(&self) -> PluginKey {
        PluginKey::of(&self.descriptor)
    }
}

/// How the state came back in [`reenable`].
#[derive(Debug, Clone, PartialEq)]
pub enum StateRestore {
    /// The last known state was loaded.
    Restored,
    /// There was no state to restore: the instance starts from its defaults.
    NoState,
    /// The plug-in refused the state; the instance is running with its defaults.
    Failed(PluginError),
}

/// A crashed plug-in turned back on.
pub struct Reenabled {
    /// The new instance; the caller puts it into the slot and drops the crashed one (which is
    /// leaked, never called).
    pub instance: PluginInstance,
    /// Where it runs and why (after a crash: the sandbox when available).
    pub decision: HostingDecision,
    /// How its state came back.
    pub state: StateRestore,
}

impl core::fmt::Debug for Reenabled {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Reenabled")
            .field("decision", &self.decision)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Loads a fresh instance of a crashed plug-in with its last known state (the legacy "Turn back
/// on" button).
///
/// `config` is the slot's configuration; every output bus is enabled when `outputs` lists the
/// instrument. `user_choice` is the instance's persisted hosting choice. The plug-in is marked
/// as crashed in `policy` first, so without a user choice it runs in the sandbox when one is
/// available ([`HostingPolicy::decide`]).
///
/// # Errors
/// The instance could not be created ([`hosting::instantiate`]); the legacy notice then said
/// "{plugin} could not be turned back on. Replace it from its mixer slot." A refused state is not
/// an error ([`StateRestore::Failed`]).
pub fn reenable(
    fault: &FaultedInstance,
    policy: &mut HostingPolicy,
    user_choice: Option<Hosting>,
    config: &InstantiateConfig,
    outputs: Option<&OutputBusList>,
    setup: &SandboxSetup,
) -> Result<Reenabled, PluginError> {
    policy.mark_crashed(fault.key());
    let decision = policy.decide(&fault.descriptor, user_choice);
    let mut config = config.clone();
    config.all_output_buses |=
        outputs.is_some_and(|list| list.wants_all_outputs(&fault.descriptor));
    let mut instance = hosting::instantiate(&fault.descriptor, &config, decision.hosting, setup)?;
    let state = match &fault.last_state {
        None => StateRestore::NoState,
        Some(state) => match instance.controller.load_state(state) {
            Ok(()) => StateRestore::Restored,
            Err(e) => StateRestore::Failed(e),
        },
    };
    Ok(Reenabled {
        instance,
        decision,
        state,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use hyperion_core::{BusLayout, ParamId, ParamInfo};

    use super::*;
    use crate::{HostEvent, ParentWindow, PluginCategory, PluginEditor, PluginFormatKind};

    /// A controller that only answers from host-side data, like a crashed one.
    struct Fake {
        descriptor: PluginDescriptor,
        crashed: bool,
        state: Option<Vec<u8>>,
        disabled_outputs: usize,
    }

    impl PluginController for Fake {
        fn descriptor(&self) -> &PluginDescriptor {
            &self.descriptor
        }
        fn params(&self) -> &[ParamInfo] {
            &[]
        }
        fn param_value(&self, _id: ParamId) -> f64 {
            0.0
        }
        fn format_param(&self, _id: ParamId, _normalized: f64) -> String {
            String::new()
        }
        fn save_state(&mut self) -> Result<PluginState, PluginError> {
            self.state
                .clone()
                .map(|data| PluginState {
                    format: self.descriptor.format,
                    data,
                })
                .ok_or_else(|| PluginError::Crashed("no state".to_owned()))
        }
        fn load_state(&mut self, _state: &PluginState) -> Result<(), PluginError> {
            Err(PluginError::Crashed("poisoned".to_owned()))
        }
        fn has_editor(&self) -> bool {
            false
        }
        fn open_editor(
            &mut self,
            _parent: ParentWindow,
        ) -> Result<Box<dyn PluginEditor>, PluginError> {
            Err(PluginError::Unsupported)
        }
        fn set_host_event_handler(&mut self, _handler: Box<dyn FnMut(HostEvent)>) {}
        fn is_crashed(&self) -> bool {
            self.crashed
        }
        fn disabled_output_buses(&self) -> usize {
            self.disabled_outputs
        }
    }

    fn fake(format: PluginFormatKind, category: PluginCategory) -> Fake {
        Fake {
            descriptor: PluginDescriptor {
                format,
                id: "synth".to_owned(),
                name: "Synth".to_owned(),
                vendor: "Vendor".to_owned(),
                version: String::new(),
                category,
                sub_categories: Vec::new(),
                path: PathBuf::from("synth.lv2"),
                layout: BusLayout::stereo_effect(),
                has_editor: false,
                sdk_version: String::new(),
            },
            crashed: true,
            state: Some(vec![1, 2, 3]),
            disabled_outputs: 1,
        }
    }

    #[test]
    fn capture_takes_host_side_data_and_learns_output_buses() {
        let mut healthy = fake(PluginFormatKind::Lv2, PluginCategory::Instrument);
        healthy.crashed = false;
        assert!(FaultedInstance::capture(&mut healthy, None).is_none());

        let mut outputs = OutputBusList::in_memory();
        let mut synth = fake(PluginFormatKind::Lv2, PluginCategory::Instrument);
        let fault = FaultedInstance::capture(&mut synth, Some(&mut outputs)).unwrap();
        assert_eq!(fault.descriptor.name, "Synth");
        assert_eq!(fault.last_state.unwrap().data, [1, 2, 3]);
        assert!(fault.learned_all_outputs);
        assert!(outputs.wants_all_outputs(&synth.descriptor));
        let again = FaultedInstance::capture(&mut synth, Some(&mut outputs)).unwrap();
        assert!(!again.learned_all_outputs, "already listed");

        let mut effect = fake(PluginFormatKind::Lv2, PluginCategory::Effect);
        effect.state = None;
        let fault = FaultedInstance::capture(&mut effect, Some(&mut outputs)).unwrap();
        assert_eq!(fault.last_state, None);
        assert!(!fault.learned_all_outputs, "effects are not listed");
    }

    #[test]
    fn reenable_marks_the_crash_before_loading() {
        let mut synth = fake(PluginFormatKind::Lv2, PluginCategory::Instrument);
        let fault = FaultedInstance::capture(&mut synth, None).unwrap();
        let mut policy = HostingPolicy::with_sandbox(false);
        let result = reenable(
            &fault,
            &mut policy,
            None,
            &InstantiateConfig::new(48_000.0, 256),
            None,
            &SandboxSetup::default(),
        );
        assert!(
            matches!(result, Err(PluginError::Unsupported)),
            "no LV2 host"
        );
        assert!(policy.crashed(&fault.key()));
    }
}
