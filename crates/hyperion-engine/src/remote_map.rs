//! Editing rules of a track's remote controller mappings.
//!
//! The mappings themselves are [`RemoteMappingDesc`] in
//! [`TrackDesc::remote_mappings`](crate::session::TrackDesc::remote_mappings), and the
//! real-time side (listening to the controller, the curve, smoothing, adopting a controller)
//! is the plan's. This module is the control side: what happens to the list when the user
//! maps a parameter.
//!
//! * A parameter has at most one mapping: mapping it again replaces the old one.
//! * With `remove_conflicts`, a mapping that names a controller takes that controller over:
//!   every other mapping listening to the same controller on an overlapping channel goes. Two
//!   channels overlap when they are equal or either is 0 (every channel).
//! * A learning mapping (no controller yet) conflicts with nothing.
//!
//! Control thread only.

use hyperion_core::ParamId;

use crate::session::{InsertId, RemoteMappingDesc};

/// `true` when two channel settings can hear the same message: equal, or either is 0 (every
/// channel).
pub const fn channels_overlap(a: u8, b: u8) -> bool {
    a == 0 || b == 0 || a == b
}

/// `true` when `existing` listens to the controller `mapping` names, on an overlapping channel.
/// A learning mapping on either side never conflicts.
pub fn conflicts(existing: &RemoteMappingDesc, mapping: &RemoteMappingDesc) -> bool {
    mapping.controller.is_some()
        && existing.controller == mapping.controller
        && channels_overlap(existing.channel, mapping.channel)
}

/// Adds `mapping` to a track's list: the previous mapping
/// of the same parameter is replaced, and with `remove_conflicts` every mapping that
/// [conflicts] with it is removed first. The new mapping goes to the end. Returns
/// the number of mappings removed.
pub fn set_mapping(
    mappings: &mut Vec<RemoteMappingDesc>,
    mapping: RemoteMappingDesc,
    remove_conflicts: bool,
) -> usize {
    let before = mappings.len();
    mappings.retain(|existing| {
        let same_parameter = existing.insert == mapping.insert && existing.param == mapping.param;
        !(same_parameter || (remove_conflicts && conflicts(existing, &mapping)))
    });
    let removed = before - mappings.len();
    mappings.push(mapping);
    removed
}

/// The mapping of a parameter.
pub fn mapping_for(
    mappings: &[RemoteMappingDesc],
    insert: InsertId,
    param: ParamId,
) -> Option<&RemoteMappingDesc> {
    mappings
        .iter()
        .find(|m| m.insert == insert && m.param == param)
}

/// Removes the mapping of a parameter. Returns `true`
/// when there was one.
pub fn remove_mapping(
    mappings: &mut Vec<RemoteMappingDesc>,
    insert: InsertId,
    param: ParamId,
) -> bool {
    let before = mappings.len();
    mappings.retain(|m| !(m.insert == insert && m.param == param));
    mappings.len() != before
}

/// Removes every mapping of an insert (the insert was deleted). Returns the number removed.
pub fn remove_insert(mappings: &mut Vec<RemoteMappingDesc>, insert: InsertId) -> usize {
    let before = mappings.len();
    mappings.retain(|m| m.insert != insert);
    before - mappings.len()
}

/// The mappings a controller message on `channel` (`1..=16`) reaches, learning ones excluded.
pub fn listeners(
    mappings: &[RemoteMappingDesc],
    channel: u8,
    controller: u8,
) -> impl Iterator<Item = &RemoteMappingDesc> {
    mappings.iter().filter(move |m| {
        m.controller == Some(controller) && (m.channel == 0 || m.channel == channel)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{RemoteCurve, RemoteLearn};

    fn mapping(insert: u64, param: u32, channel: u8, controller: Option<u8>) -> RemoteMappingDesc {
        RemoteMappingDesc {
            insert: InsertId(insert),
            param: ParamId(param),
            channel,
            controller,
            curve: RemoteCurve::Linear,
            smoothing_ms: 0.0,
            learn: RemoteLearn::default(),
        }
    }

    fn keys(mappings: &[RemoteMappingDesc]) -> Vec<(u64, u32)> {
        mappings.iter().map(|m| (m.insert.0, m.param.0)).collect()
    }

    #[test]
    fn channels_overlap_when_equal_or_omni() {
        assert!(channels_overlap(0, 5));
        assert!(channels_overlap(5, 0));
        assert!(channels_overlap(0, 0));
        assert!(channels_overlap(3, 3));
        assert!(!channels_overlap(3, 4));
    }

    #[test]
    fn mapping_a_parameter_again_replaces_its_mapping() {
        let mut list = Vec::new();
        assert_eq!(set_mapping(&mut list, mapping(1, 0, 0, Some(7)), false), 0);
        assert_eq!(set_mapping(&mut list, mapping(1, 1, 0, Some(8)), false), 0);
        let mut again = mapping(1, 0, 2, Some(9));
        again.curve = RemoteCurve::Invert;
        assert_eq!(set_mapping(&mut list, again, false), 1);
        // The replaced mapping moved to the end with its new settings.
        assert_eq!(keys(&list), [(1, 1), (1, 0)]);
        let found = mapping_for(&list, InsertId(1), ParamId(0));
        assert_eq!(found.map(|m| (m.channel, m.controller)), Some((2, Some(9))));
        assert_eq!(found.map(|m| m.curve), Some(RemoteCurve::Invert));
        assert!(mapping_for(&list, InsertId(2), ParamId(0)).is_none());
    }

    #[test]
    fn a_controller_is_taken_over_only_when_asked() {
        let base = || {
            vec![
                mapping(1, 0, 0, Some(7)),
                mapping(1, 1, 3, Some(7)),
                mapping(1, 2, 4, Some(7)),
                mapping(1, 3, 3, Some(8)),
                mapping(1, 4, 3, None),
            ]
        };
        // Without conflict removal two parameters may share a controller.
        let mut list = base();
        assert_eq!(set_mapping(&mut list, mapping(2, 0, 3, Some(7)), false), 0);
        assert_eq!(list.len(), 6);

        // Channel 3, controller 7: the omni and the channel 3 listeners go; channel 4, the
        // other controller and the learning mapping stay.
        let mut list = base();
        assert_eq!(set_mapping(&mut list, mapping(2, 0, 3, Some(7)), true), 2);
        assert_eq!(keys(&list), [(1, 2), (1, 3), (1, 4), (2, 0)]);

        // An omni mapping takes the controller from every channel.
        let mut list = base();
        assert_eq!(set_mapping(&mut list, mapping(2, 0, 0, Some(7)), true), 3);
        assert_eq!(keys(&list), [(1, 3), (1, 4), (2, 0)]);

        // A learning mapping conflicts with nothing, not even another learning one.
        let mut list = base();
        assert_eq!(set_mapping(&mut list, mapping(2, 0, 3, None), true), 0);
        assert_eq!(list.len(), 6);
    }

    #[test]
    fn removing_and_listening() {
        let mut list = vec![
            mapping(1, 0, 0, Some(7)),
            mapping(1, 1, 3, Some(7)),
            mapping(2, 0, 4, Some(7)),
            mapping(2, 1, 3, None),
        ];
        let heard = |list: &[RemoteMappingDesc], channel| keys_of(listeners(list, channel, 7));
        assert_eq!(heard(&list, 3), [(1, 0), (1, 1)]);
        assert_eq!(heard(&list, 4), [(1, 0), (2, 0)]);
        assert_eq!(listeners(&list, 3, 9).count(), 0);

        assert!(remove_mapping(&mut list, InsertId(1), ParamId(0)));
        assert!(!remove_mapping(&mut list, InsertId(1), ParamId(0)));
        assert_eq!(heard(&list, 4), [(2, 0)]);
        assert_eq!(remove_insert(&mut list, InsertId(2)), 2);
        assert_eq!(keys(&list), [(1, 1)]);
        assert_eq!(remove_insert(&mut list, InsertId(2)), 0);
    }

    fn keys_of<'a>(mappings: impl Iterator<Item = &'a RemoteMappingDesc>) -> Vec<(u64, u32)> {
        mappings.map(|m| (m.insert.0, m.param.0)).collect()
    }
}
