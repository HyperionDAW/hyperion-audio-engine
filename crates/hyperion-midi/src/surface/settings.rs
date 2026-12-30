//! `control_surface.json`: the surface settings.
//!
//! Layout: `{"enabled": bool, "protocol": "mcu"|"hui", "inputId", "outputId", "inputName",
//! "outputName"}` written in the legacy JSON layout (multi line, CRLF). Reading never
//! fails: a value that is not an object gives the defaults, a protocol other than `"hui"` is
//! MCU, ids are cut to 512 and names to 256 characters. The file is read only when it is smaller
//! than [`MAX_FILE_SIZE`] bytes.
//!
//! # Deviations
//! HyperION 1.x compared only `enabled`, `protocol`, `inputId` and `outputId`; here
//! `==` compares every field and [`SurfaceSettings::same_connection`] is the legacy comparison
//! (use it to decide whether the ports must be reopened).

use hyperion_compat::json::{self, JsonLayout};
use hyperion_compat::var::{Datum, Object};

use super::Protocol;

/// Settings file name inside the app settings folder.
pub const FILE_NAME: &str = "control_surface.json";

/// Files of this size or larger are ignored (defaults are used).
pub const MAX_FILE_SIZE: u64 = 65_536;

/// Control surface settings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SurfaceSettings {
    /// Driver on.
    pub enabled: bool,
    /// Protocol.
    pub protocol: Protocol,
    /// Input port id (empty = none).
    pub input_id: String,
    /// Output port id (empty = none).
    pub output_id: String,
    /// Input display name, shown when the device is absent.
    pub input_name: String,
    /// Output display name, shown when the device is absent.
    pub output_name: String,
}

fn cut(text: String, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => text[..at].to_owned(),
        None => text,
    }
}

impl SurfaceSettings {
    /// The legacy equality: same enabled flag, protocol and port ids (names ignored).
    #[must_use]
    pub fn same_connection(&self, other: &Self) -> bool {
        self.enabled == other.enabled
            && self.protocol == other.protocol
            && self.input_id == other.input_id
            && self.output_id == other.output_id
    }

    /// The JSON value.
    #[must_use]
    pub fn to_var(&self) -> Datum {
        let mut o = Object::new();
        o.set("enabled", self.enabled)
            .set(
                "protocol",
                match self.protocol {
                    Protocol::Hui => "hui",
                    Protocol::MackieControl => "mcu",
                },
            )
            .set("inputId", self.input_id.as_str())
            .set("outputId", self.output_id.as_str())
            .set("inputName", self.input_name.as_str())
            .set("outputName", self.output_name.as_str());
        Datum::from(o)
    }

    /// Reads the JSON value (defaults for anything missing or malformed).
    #[must_use]
    pub fn from_var(v: &Datum) -> Self {
        let Some(o) = v.as_object() else {
            return Self::default();
        };
        let text = |key: &str| o.get(key).map(Datum::to_text_1x).unwrap_or_default();
        Self {
            enabled: o.get("enabled").is_some_and(Datum::to_bool),
            protocol: if o
                .get("protocol")
                .map_or_else(|| "mcu".to_owned(), Datum::to_text_1x)
                == "hui"
            {
                Protocol::Hui
            } else {
                Protocol::MackieControl
            },
            input_id: cut(text("inputId"), 512),
            output_id: cut(text("outputId"), 512),
            input_name: cut(text("inputName"), 256),
            output_name: cut(text("outputName"), 256),
        }
    }

    /// The file text (legacy JSON layout).
    #[must_use]
    pub fn to_json(&self) -> String {
        json::to_string(&self.to_var(), &JsonLayout::default())
    }

    /// Reads the file text; unparsable text gives the defaults.
    #[must_use]
    pub fn from_json(text: &str) -> Self {
        json::parse(text).map_or_else(|_| Self::default(), |v| Self::from_var(&v))
    }
}
