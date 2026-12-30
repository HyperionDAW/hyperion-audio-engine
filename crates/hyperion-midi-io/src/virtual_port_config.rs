//! What a virtual MIDI port offers to other applications, shared by the backends that create OS
//! virtual ports (Windows MIDI Services `wms::VirtualPort`, CoreMIDI `coremidi::VirtualPort`).

/// Longest MIDI 1.0 port name, in UTF-16 units (32 with the terminating NUL).
pub const MIDI1_PORT_NAME_UNITS: usize = 31;

/// What a virtual port offers to other applications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualPortConfig {
    /// Device and port name other applications show (trimmed, cut to
    /// [`MIDI1_PORT_NAME_UNITS`]).
    pub name: String,
    /// Identifies this installation's device across runs (MIDI 2.0 product instance id on
    /// Windows MIDI Services; the seed of the endpoints' unique ids on CoreMIDI). Keep it stable
    /// per installation so other applications remember their routing.
    pub product_instance_id: String,
    /// Other applications can send to HyperION.
    pub inputs: bool,
    /// HyperION sends to other applications.
    pub outputs: bool,
}

/// Direction of the device's function block, seen from the device (HyperION).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockDirection {
    /// The device only receives (other applications send to HyperION).
    Input,
    /// The device only sends (HyperION sends to other applications).
    Output,
    /// Both.
    Bidirectional,
}

impl VirtualPortConfig {
    /// The endpoint and function block name: trimmed, cut on a character boundary to at most
    /// [`MIDI1_PORT_NAME_UNITS`] UTF-16 units; `"HyperION"` when empty.
    #[must_use]
    pub fn port_name(&self) -> String {
        let trimmed = self.name.trim();
        let source = if trimmed.is_empty() {
            "HyperION"
        } else {
            trimmed
        };
        let mut units = 0;
        let mut out = String::new();
        for c in source.chars() {
            units += c.len_utf16();
            if units > MIDI1_PORT_NAME_UNITS {
                break;
            }
            out.push(c);
        }
        out.trim_end().to_owned()
    }

    /// The function block direction, `None` when the port offers neither direction.
    #[must_use]
    pub fn block_direction(&self) -> Option<BlockDirection> {
        match (self.inputs, self.outputs) {
            (true, true) => Some(BlockDirection::Bidirectional),
            (true, false) => Some(BlockDirection::Input),
            (false, true) => Some(BlockDirection::Output),
            (false, false) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(name: &str, inputs: bool, outputs: bool) -> VirtualPortConfig {
        VirtualPortConfig {
            name: name.into(),
            product_instance_id: "test".into(),
            inputs,
            outputs,
        }
    }

    #[test]
    fn port_names_fit_the_midi1_limit() {
        assert_eq!(config("  HyperION  ", true, true).port_name(), "HyperION");
        assert_eq!(config("", true, true).port_name(), "HyperION");
        let long = config("HyperION Virtual MIDI Port For Everything", true, true).port_name();
        assert_eq!(long, "HyperION Virtual MIDI Port For");
        assert!(long.encode_utf16().count() <= MIDI1_PORT_NAME_UNITS);
        // A character outside the BMP takes two units and is not split.
        let emoji = config(&format!("{}\u{1F3B9}", "x".repeat(30)), true, true).port_name();
        assert_eq!(emoji, "x".repeat(30));
        let turkish = config("Çğış Öü", true, true).port_name();
        assert_eq!(turkish, "Çğış Öü");
    }

    #[test]
    fn block_direction_follows_the_config() {
        assert_eq!(
            config("a", true, true).block_direction(),
            Some(BlockDirection::Bidirectional)
        );
        assert_eq!(
            config("a", true, false).block_direction(),
            Some(BlockDirection::Input)
        );
        assert_eq!(
            config("a", false, true).block_direction(),
            Some(BlockDirection::Output)
        );
        assert_eq!(config("a", false, false).block_direction(), None);
    }
}
