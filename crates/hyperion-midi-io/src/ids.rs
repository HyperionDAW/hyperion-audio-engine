//! Stable port identifiers and legacy settings matching.
//!
//! The 1.x app saved a WinMM port id as its device interface path (or its name when
//! the driver gives none) and numbered duplicates `name`, `name-2`, `name-3`. Those strings are
//! persisted in the enabled-input list and in `midi_sync.xml` (`KnownMidiInput`). The WinMM
//! backend here produces the same strings, so saved settings keep matching; for ids that no
//! longer match (new backend, renamed device) [`resolve_saved_port`] falls back to the display
//! name.

use crate::{MidiDirection, MidiPortId, MidiPortInfo};

/// Appends `-2`, `-3`, ... to repeated entries, leaving the first occurrence unchanged
/// (case-sensitive, like the legacy numbering).
pub fn number_duplicates(names: &mut [String]) {
    let originals = names.to_vec();
    let mut counts: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    for (i, original) in originals.iter().enumerate() {
        let n = counts.entry(original.as_str()).or_insert(0);
        *n += 1;
        if *n > 1 {
            names[i] = format!("{original}-{n}");
        }
    }
}

/// Finds the port a saved identifier refers to: exact id first, then (only when the id is not
/// found) a unique match on display name in the same direction.
pub fn resolve_saved_port<'a>(
    saved_id: &str,
    saved_name: Option<&str>,
    direction: MidiDirection,
    ports: &'a [MidiPortInfo],
) -> Option<&'a MidiPortInfo> {
    let in_dir = || ports.iter().filter(move |p| p.direction == direction);
    if let Some(p) = in_dir().find(|p| p.id.0 == saved_id) {
        return Some(p);
    }
    let wanted = saved_name.unwrap_or(saved_id);
    let mut by_name = in_dir().filter(|p| p.name == wanted);
    let first = by_name.next()?;
    by_name.next().is_none().then_some(first)
}

/// Convenience: the id as a `MidiPortId`.
pub fn port_id(s: impl Into<String>) -> MidiPortId {
    MidiPortId(s.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MidiBackendKind;

    fn port(id: &str, name: &str, direction: MidiDirection) -> MidiPortInfo {
        MidiPortInfo {
            id: port_id(id),
            name: name.into(),
            direction,
            backend: MidiBackendKind::WinMm,
            manufacturer: None,
            supports_midi2: false,
            is_virtual: false,
        }
    }

    #[test]
    fn duplicates_are_numbered_from_two() {
        let mut v: Vec<String> = ["A", "B", "A", "A", "B"].map(String::from).to_vec();
        number_duplicates(&mut v);
        assert_eq!(v, ["A", "B", "A-2", "A-3", "B-2"]);
        let mut unique: Vec<String> = ["X", "Y"].map(String::from).to_vec();
        number_duplicates(&mut unique);
        assert_eq!(unique, ["X", "Y"]);
    }

    #[test]
    fn resolves_exact_id_then_unique_name() {
        let ports = [
            port("usb-a", "Launchkey", MidiDirection::Input),
            port("usb-b", "Keystation", MidiDirection::Input),
            port("usb-a", "Launchkey", MidiDirection::Output),
        ];
        let got = resolve_saved_port("usb-b", None, MidiDirection::Input, &ports).unwrap();
        assert_eq!(got.name, "Keystation");
        // Id from the old backend no longer exists: match by name.
        let got =
            resolve_saved_port("old-id", Some("Launchkey"), MidiDirection::Input, &ports).unwrap();
        assert_eq!(got.direction, MidiDirection::Input);
        // The saved id may itself have been the name (driver without interface path).
        assert!(resolve_saved_port("Keystation", None, MidiDirection::Input, &ports).is_some());
        // Ambiguous or missing names do not guess.
        let dup = [
            port("1", "Same", MidiDirection::Input),
            port("2", "Same", MidiDirection::Input),
        ];
        assert!(resolve_saved_port("gone", Some("Same"), MidiDirection::Input, &dup).is_none());
        assert!(resolve_saved_port("gone", Some("Nope"), MidiDirection::Input, &ports).is_none());
    }
}
