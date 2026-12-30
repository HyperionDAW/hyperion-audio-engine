//! Target resolution for MIDI Learn: [`RouterAction::Apply`](super::RouterAction::Apply) ->
//! [`LearnCommand`].
//!
//! Behaviour of the legacy applier (message thread):
//! * The control value first goes through [`Mapping::target_value`] (invert, then the
//!   `minimum..maximum` window).
//! * Transport mappings trigger their action; the value is ignored.
//! * Macro mappings set the modulation macro to the target value (0..=1).
//! * Volume: cubic fader taper `2 v³` (0 dB near 0.79, +6 dB at 1), linear gain.
//! * Pan: `2 v - 1`, clamped to -1..=1.
//! * Mute, solo, arm: toggle the current state (the value and button state are ignored; the
//!   router only reports press edges for buttons).
//! * Plug-in parameter: the stored index is used when its stable id still matches; otherwise the
//!   first parameter with that stable id. When no parameter has the id the stored index is kept
//!   (legacy). Hosted plug-ins get the value with "notify host"; an empty slot or an index outside
//!   the plug-in's parameters goes to the slot's host parameters (amount, enabled, instrument host).
//!   The value is clamped to 0..=1.
//! * Unknown tracks or slots: nothing happens.
//!
//! Nothing here touches the audio thread. The caller (engine control side) forwards each command
//! through the engine's existing wait-free queues.
//!
//! # Deviation
//! When a mapping carries a stable parameter id and no parameter of the plug-in has it any more
//! (the slot now holds another plug-in, or the plug-in dropped the parameter), [`resolve`] returns
//! `None`. The legacy app wrote the stored index anyway, so a learned control silently drove
//! whatever parameter now sat there; that is a legacy bug and is not kept (README rule 8). Learn
//! again to rebind the control.

use super::{Mapping, TargetKind, TransportAction};

/// A track switch that MIDI Learn toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackFlag {
    /// Mute.
    Mute,
    /// Solo.
    Solo,
    /// Record arm.
    Arm,
}

/// Where a plug-in parameter value goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParameterTarget {
    /// A parameter of the hosted plug-in (set with "notify host", like an editor edit).
    Plugin,
    /// The slot's host parameters (amount, enabled, instrument host
    /// parameters; out-of-range indices are ignored).
    SlotHost,
}

/// What the caller must do for one applied mapping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LearnCommand {
    /// Trigger a transport action.
    Transport(TransportAction),
    /// Set a modulation macro (value 0..=1).
    Macro {
        /// Modulation source id.
        macro_id: i32,
        /// Value 0..=1.
        value: f32,
    },
    /// Set the track fader (linear gain, 0..=2).
    Volume {
        /// Track id.
        track_id: i64,
        /// Linear gain.
        gain: f32,
    },
    /// Set the track pan (-1..=1).
    Pan {
        /// Track id.
        track_id: i64,
        /// Pan.
        pan: f32,
    },
    /// Set a track switch (already toggled against the current state).
    Flag {
        /// Track id.
        track_id: i64,
        /// The switch.
        flag: TrackFlag,
        /// New state.
        on: bool,
    },
    /// Set a plug-in slot parameter (normalised 0..=1).
    Parameter {
        /// Track id.
        track_id: i64,
        /// Slot index.
        slot: usize,
        /// Resolved parameter index (may be negative for slot host parameters).
        index: i32,
        /// Normalised value 0..=1.
        value: f32,
        /// Where the value goes.
        target: ParameterTarget,
    },
}

/// What a plug-in slot holds, as seen by [`resolve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    /// The slot does not exist.
    Missing,
    /// The slot exists but holds no plug-in instance.
    Empty,
    /// A plug-in with this many parameters.
    Plugin {
        /// Number of parameters.
        parameter_count: usize,
    },
}

/// Read access to the current session, implemented by the caller (control thread).
pub trait LearnTargets {
    /// `true` when the track exists.
    fn has_track(&self, track_id: i64) -> bool;
    /// Current state of a track switch (for solo and arm, the legacy reading includes the
    /// control state: solo/arm set from the UI but not yet applied count as on).
    fn track_flag(&self, track_id: i64, flag: TrackFlag) -> bool;
    /// What slot `slot` of the track holds.
    fn slot_state(&self, track_id: i64, slot: usize) -> SlotState;
    /// Stable id of a plug-in parameter (parameter id, or its name when the format has none).
    /// Only called with `index < parameter_count`.
    fn parameter_has_id(&self, track_id: i64, slot: usize, index: usize, stable_id: &str) -> bool;
}

/// Legacy fader taper: MIDI value 0..=1 -> linear gain `2 v³` (0 dB near 0.79, +6 dB at 1).
#[must_use]
pub fn fader_gain_from_control(v: f32) -> f32 {
    let v = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
    2.0 * v * v * v
}

/// Resolves one applied mapping against the session. `None` when the target does not exist
/// (including a plug-in parameter whose stable id is no longer found; see the module docs).
#[must_use]
pub fn resolve(
    mapping: &Mapping,
    control01: f32,
    targets: &impl LearnTargets,
) -> Option<LearnCommand> {
    let value = mapping.target_value(control01);
    match mapping.kind {
        TargetKind::Transport => return Some(LearnCommand::Transport(mapping.action)),
        TargetKind::Macro => {
            return Some(LearnCommand::Macro {
                macro_id: mapping.macro_id,
                value: value.clamp(0.0, 1.0),
            });
        }
        _ => {}
    }
    let track_id = mapping.track_id;
    if !targets.has_track(track_id) {
        return None;
    }
    let flag = |flag| {
        Some(LearnCommand::Flag {
            track_id,
            flag,
            on: !targets.track_flag(track_id, flag),
        })
    };
    match mapping.kind {
        TargetKind::Volume => Some(LearnCommand::Volume {
            track_id,
            gain: fader_gain_from_control(value),
        }),
        TargetKind::Pan => Some(LearnCommand::Pan {
            track_id,
            pan: (value * 2.0 - 1.0).clamp(-1.0, 1.0),
        }),
        TargetKind::Mute => flag(TrackFlag::Mute),
        TargetKind::Solo => flag(TrackFlag::Solo),
        TargetKind::Arm => flag(TrackFlag::Arm),
        TargetKind::Parameter => resolve_parameter(mapping, value, targets),
        TargetKind::Transport | TargetKind::Macro => None,
    }
}

fn resolve_parameter(
    mapping: &Mapping,
    value: f32,
    targets: &impl LearnTargets,
) -> Option<LearnCommand> {
    let track_id = mapping.track_id;
    let slot = usize::try_from(mapping.slot).ok()?;
    let state = targets.slot_state(track_id, slot);
    let mut index = mapping.parameter;
    let target = match state {
        SlotState::Missing => return None,
        SlotState::Empty => ParameterTarget::SlotHost,
        SlotState::Plugin { parameter_count } => {
            let id = mapping.stable_parameter_id.as_str();
            if !id.is_empty() {
                let stored_matches = usize::try_from(index)
                    .ok()
                    .filter(|&i| i < parameter_count)
                    .is_some_and(|i| targets.parameter_has_id(track_id, slot, i, id));
                if !stored_matches {
                    let found = (0..parameter_count)
                        .find(|&i| targets.parameter_has_id(track_id, slot, i, id))?;
                    index = i32::try_from(found).ok()?;
                }
            }
            if usize::try_from(index).is_ok_and(|i| i < parameter_count) {
                ParameterTarget::Plugin
            } else {
                ParameterTarget::SlotHost
            }
        }
    };
    Some(LearnCommand::Parameter {
        track_id,
        slot,
        index,
        value: if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 1.0)
        },
        target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learn::{Control, MessageType};

    struct Session {
        muted: bool,
        soloed: bool,
        slots: Vec<SlotState>,
        ids: Vec<&'static str>,
    }

    impl LearnTargets for Session {
        fn has_track(&self, track_id: i64) -> bool {
            track_id == 7
        }
        fn track_flag(&self, _track_id: i64, flag: TrackFlag) -> bool {
            match flag {
                TrackFlag::Mute => self.muted,
                TrackFlag::Solo => self.soloed,
                TrackFlag::Arm => false,
            }
        }
        fn slot_state(&self, _track_id: i64, slot: usize) -> SlotState {
            self.slots.get(slot).copied().unwrap_or(SlotState::Missing)
        }
        fn parameter_has_id(&self, _t: i64, _s: usize, index: usize, id: &str) -> bool {
            self.ids[index] == id
        }
    }

    fn session() -> Session {
        Session {
            muted: true,
            soloed: false,
            slots: vec![SlotState::Plugin { parameter_count: 3 }, SlotState::Empty],
            ids: vec!["gain", "cutoff", "res"],
        }
    }

    fn mapping(kind: TargetKind) -> Mapping {
        Mapping {
            id: 1,
            control: Control {
                kind: MessageType::Controller,
                channel: 1,
                number: 7,
            },
            kind,
            track_id: 7,
            ..Mapping::default()
        }
    }

    #[test]
    fn fader_taper_matches_legacy() {
        assert_eq!(fader_gain_from_control(0.0).to_bits(), 0.0f32.to_bits());
        assert!((fader_gain_from_control(1.0) - 2.0).abs() < 1e-6);
        // 0 dB near 0.79.
        let g = fader_gain_from_control(0.7937);
        assert!((g - 1.0).abs() < 1e-3, "{g}");
        assert_eq!(fader_gain_from_control(1.5).to_bits(), 2.0f32.to_bits());
        assert_eq!(
            fader_gain_from_control(f32::NAN).to_bits(),
            0.0f32.to_bits()
        );
    }

    #[test]
    fn volume_and_pan_use_the_mapping_window() {
        let s = session();
        let mut m = mapping(TargetKind::Volume);
        m.maximum = 0.5;
        assert_eq!(
            resolve(&m, 1.0, &s),
            Some(LearnCommand::Volume {
                track_id: 7,
                gain: 0.25
            })
        );
        let mut p = mapping(TargetKind::Pan);
        p.invert = true;
        assert_eq!(
            resolve(&p, 1.0, &s),
            Some(LearnCommand::Pan {
                track_id: 7,
                pan: -1.0
            })
        );
        assert_eq!(
            resolve(&mapping(TargetKind::Pan), 0.5, &s),
            Some(LearnCommand::Pan {
                track_id: 7,
                pan: 0.0
            })
        );
    }

    #[test]
    fn buttons_toggle_the_current_state() {
        let s = session();
        assert_eq!(
            resolve(&mapping(TargetKind::Mute), 1.0, &s),
            Some(LearnCommand::Flag {
                track_id: 7,
                flag: TrackFlag::Mute,
                on: false
            })
        );
        assert_eq!(
            resolve(&mapping(TargetKind::Solo), 0.0, &s),
            Some(LearnCommand::Flag {
                track_id: 7,
                flag: TrackFlag::Solo,
                on: true
            })
        );
    }

    #[test]
    fn transport_and_macro_need_no_track() {
        let s = session();
        let mut t = mapping(TargetKind::Transport);
        t.track_id = 99;
        t.action = TransportAction::Record;
        assert_eq!(
            resolve(&t, 0.0, &s),
            Some(LearnCommand::Transport(TransportAction::Record))
        );
        let mut m = mapping(TargetKind::Macro);
        m.track_id = 99;
        m.macro_id = 3;
        m.minimum = 0.2;
        assert_eq!(
            resolve(&m, 0.0, &s),
            Some(LearnCommand::Macro {
                macro_id: 3,
                value: 0.2
            })
        );
    }

    #[test]
    fn missing_track_or_slot_does_nothing() {
        let s = session();
        let mut m = mapping(TargetKind::Volume);
        m.track_id = 8;
        assert_eq!(resolve(&m, 1.0, &s), None);
        let mut p = mapping(TargetKind::Parameter);
        p.slot = 5;
        assert_eq!(resolve(&p, 1.0, &s), None);
        p.slot = -1;
        assert_eq!(resolve(&p, 1.0, &s), None);
    }

    fn param(slot: i32, index: i32, id: &str) -> Mapping {
        let mut m = mapping(TargetKind::Parameter);
        m.slot = slot;
        m.parameter = index;
        m.stable_parameter_id = id.to_owned();
        m
    }

    fn resolved(m: &Mapping) -> (i32, ParameterTarget) {
        match resolve(m, 0.5, &session()) {
            Some(LearnCommand::Parameter { index, target, .. }) => (index, target),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parameters_follow_their_stable_id() {
        // Stored index still matches.
        assert_eq!(
            resolved(&param(0, 1, "cutoff")),
            (1, ParameterTarget::Plugin)
        );
        // Index moved: found by id.
        assert_eq!(resolved(&param(0, 0, "res")), (2, ParameterTarget::Plugin));
        // Out-of-range index: found by id.
        assert_eq!(resolved(&param(0, 9, "gain")), (0, ParameterTarget::Plugin));
        // No id stored: index as is.
        assert_eq!(resolved(&param(0, 2, "")), (2, ParameterTarget::Plugin));
    }

    #[test]
    fn unknown_id_does_nothing_instead_of_driving_another_parameter() {
        // Legacy wrote the stored index (index 1 is now "cutoff"); fixed: nothing happens.
        assert_eq!(resolve(&param(0, 1, "gone"), 0.5, &session()), None);
        assert_eq!(resolve(&param(0, 7, "gone"), 0.5, &session()), None);
    }

    #[test]
    fn empty_slots_and_host_indices_go_to_the_slot_host() {
        assert_eq!(
            resolved(&param(1, 3, "gain")),
            (3, ParameterTarget::SlotHost)
        );
        // Legacy host parameter indices (-100 amount, -101 enabled).
        assert_eq!(
            resolved(&param(0, -100, "")),
            (-100, ParameterTarget::SlotHost)
        );
    }

    #[test]
    fn parameter_values_are_clamped() {
        let mut m = param(0, 0, "");
        m.minimum = 0.0;
        m.maximum = 1.0;
        match resolve(&m, 2.0, &session()) {
            Some(LearnCommand::Parameter { value, .. }) => {
                assert_eq!(value.to_bits(), 1.0f32.to_bits())
            }
            other => panic!("{other:?}"),
        }
    }
}
