//! The VST3 plugin state container written by the legacy host:
//!
//! ```text
//! "VC2!" | u32 LE length | <?xml version="1.0" encoding="UTF-8"?> <VST3PluginState>
//!   <IComponent>BASE64</IComponent><IEditController>BASE64</IEditController></VST3PluginState> | NUL
//! ```
//!
//! `BASE64` is the 1.x base64 encoding of the raw bytes the plugin wrote through
//! `IComponent::getState` / `IEditController::getState`. Each child is present only when the
//! corresponding object exists and its `getState` returned `kResultTrue`.

use hyperion_compat::{base64, binary_xml};

use super::XmlTag;

const ROOT: &str = "VST3PluginState";
const COMPONENT: &str = "IComponent";
const CONTROLLER: &str = "IEditController";

/// Decoded VST3 state: the two raw streams handed to / received from the plugin.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Vst3StateBlob {
    /// `IComponent` state (`None` when absent from the container).
    pub component: Option<Vec<u8>>,
    /// `IEditController` state (`None` when absent from the container).
    pub controller: Option<Vec<u8>>,
}

impl Vst3StateBlob {
    /// Renders the legacy container bytes (byte-exact with the legacy host).
    pub fn encode(&self) -> Vec<u8> {
        let mut root = XmlTag::new(ROOT);
        for (name, data) in [(COMPONENT, &self.component), (CONTROLLER, &self.controller)] {
            if let Some(data) = data {
                root.push_tag(XmlTag::new(name))
                    .push_text(base64::encode(data));
            }
        }
        binary_xml::wrap_element(&root)
    }

    /// Parses legacy container bytes. `None` when the bytes are not a container at all — the
    /// legacy host then silently ignored the state. A child whose text has no size prefix is
    /// treated as absent (the legacy host skipped it too).
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let root = binary_xml::unwrap_element(bytes).ok()?;
        let part = |name: &str| {
            root.first_tag(name)
                .and_then(|e| base64::decode(&e.text_content()).ok())
        };
        Some(Self {
            component: part(COMPONENT),
            controller: part(CONTROLLER),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-built golden blob following the documented layout (independent of `encode`).
    fn golden(component_b64: &str, controller_b64: &str) -> Vec<u8> {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <VST3PluginState><IComponent>{component_b64}</IComponent><IEditController>{controller_b64}</IEditController></VST3PluginState>"
        );
        let mut out = b"VC2!".to_vec();
        out.extend_from_slice(&u32::try_from(xml.len()).unwrap().to_le_bytes());
        out.extend_from_slice(xml.as_bytes());
        out.push(0);
        out
    }

    #[test]
    fn encodes_byte_exact() {
        let blob = Vst3StateBlob {
            component: Some(b"abc".to_vec()),
            controller: Some(Vec::new()),
        };
        assert_eq!(blob.encode(), golden("3.gI1X", "0."));
    }

    #[test]
    fn decode_encode_round_trip() {
        let bytes = golden("3.gI1X", "1.A.");
        let blob = Vst3StateBlob::decode(&bytes).unwrap();
        assert_eq!(blob.component.as_deref(), Some(&b"abc"[..]));
        assert_eq!(blob.controller.as_deref(), Some(&[1u8][..]));
        assert_eq!(blob.encode(), bytes);
    }

    #[test]
    fn missing_children_and_empty_root() {
        let only_component = Vst3StateBlob {
            component: Some(vec![7]),
            controller: None,
        };
        let bytes = only_component.encode();
        assert_eq!(Vst3StateBlob::decode(&bytes).unwrap(), only_component);
        let empty = Vst3StateBlob::default().encode();
        assert!(
            String::from_utf8_lossy(&empty).contains("<VST3PluginState/>"),
            "empty container renders a self-closing root"
        );
        assert_eq!(
            Vst3StateBlob::decode(&empty).unwrap(),
            Vst3StateBlob::default()
        );
    }

    #[test]
    fn rejects_non_containers() {
        assert!(Vst3StateBlob::decode(b"").is_none());
        assert!(Vst3StateBlob::decode(b"raw plugin bytes").is_none());
        let mut broken = golden("3.gI1X", "0.");
        broken[0] = b'X';
        assert!(Vst3StateBlob::decode(&broken).is_none());
    }
}
