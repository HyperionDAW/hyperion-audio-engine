//! CLAP plugin state as the legacy host stored it.
//!
//! A plugin with the `clap.state` extension stores the raw bytes of `clap_plugin_state.save`,
//! with no framing. A plugin without it gets a parameter snapshot written by the host instead:
//!
//! ```text
//! <?xml version="1.0" encoding="UTF-8"?>\r\n\r\n<HYPERION_CLAP_PARAMS>\r\n
//!   <P id="<decimal clap_id>" v="<plain value>"/>\r\n ... </HYPERION_CLAP_PARAMS>\r\n
//! ```
//!
//! (default multi-line layout; `v` is formatted the way 1.x wrote doubles). On load the legacy
//! host looked every `P` up by id and set the parameter through its normalised value; unknown ids
//! were ignored.

use hyperion_compat::number::spell_f64;

use super::{XmlStyle, XmlTag};

/// Root tag of the parameter snapshot.
pub const ROOT_TAG: &str = "HYPERION_CLAP_PARAMS";
const PARAM_TAG: &str = "P";

/// Parameter snapshot of a CLAP plugin without the state extension.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClapParamSnapshot {
    /// `(clap_id, plain value)` in plugin parameter order.
    pub values: Vec<(u32, f64)>,
}

impl ClapParamSnapshot {
    /// Renders the legacy bytes (UTF-8 text, default layout with header).
    pub fn encode(&self) -> Vec<u8> {
        let mut root = XmlTag::new(ROOT_TAG);
        for &(id, value) in &self.values {
            let child = root.push_tag(XmlTag::new(PARAM_TAG));
            child.put_attr("id", id.to_string());
            child.put_attr("v", spell_f64(value, 0));
        }
        root.render(&XmlStyle::default()).into_bytes()
    }

    /// Parses legacy bytes. `None` when they are not a parameter snapshot (the legacy host then
    /// left the plugin untouched). Children with an id that is not a `u32` are skipped.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        // 1.x read the block as UTF-8 text up to the first NUL.
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let text = String::from_utf8_lossy(&bytes[..end]);
        let root = XmlTag::parse(&text).ok()?;
        if !root.is_named(ROOT_TAG) {
            return None;
        }
        let values = root
            .tags()
            .filter_map(|e| {
                let id = e.attr_or_empty("id").parse::<u32>().ok()?;
                Some((id, e.attr_f64("v", 0.0)))
            })
            .collect();
        Some(Self { values })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_the_legacy_writer() {
        let snapshot = ClapParamSnapshot {
            values: vec![(1, 0.5), (42, 3.0), (7, -12.25)],
        };
        let text = String::from_utf8(snapshot.encode()).unwrap();
        assert_eq!(
            text,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n<HYPERION_CLAP_PARAMS>\r\n  \
             <P id=\"1\" v=\"0.5\"/>\r\n  <P id=\"42\" v=\"3.0\"/>\r\n  \
             <P id=\"7\" v=\"-12.25\"/>\r\n</HYPERION_CLAP_PARAMS>\r\n"
        );
        assert_eq!(ClapParamSnapshot::decode(text.as_bytes()), Some(snapshot));
    }

    #[test]
    fn decode_round_trips_bytes_and_skips_garbage() {
        let legacy = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n<HYPERION_CLAP_PARAMS>\r\n  \
                      <P id=\"3\" v=\"0.25\"/>\r\n</HYPERION_CLAP_PARAMS>\r\n";
        let snapshot = ClapParamSnapshot::decode(legacy.as_bytes()).unwrap();
        assert_eq!(snapshot.values, vec![(3, 0.25)]);
        assert_eq!(snapshot.encode(), legacy.as_bytes());

        let odd = "<HYPERION_CLAP_PARAMS><P id=\"x\" v=\"1\"/><P id=\"9\"/></HYPERION_CLAP_PARAMS>";
        let parsed = ClapParamSnapshot::decode(odd.as_bytes()).unwrap();
        assert_eq!(parsed.values, vec![(9, 0.0)]);

        assert!(ClapParamSnapshot::decode(b"<OTHER/>").is_none());
        assert!(ClapParamSnapshot::decode(b"raw plugin bytes").is_none());
        assert!(ClapParamSnapshot::decode(b"").is_none());
    }
}
