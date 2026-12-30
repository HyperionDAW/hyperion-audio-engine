//! The `moduleinfo.json` a VST3 bundle carries in `Contents/Resources/` (VST3 SDK 3.7.5+): hosts
//! read the classes from it without loading the module.

use std::fmt::Write as _;

/// One class of a module.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClassRecord {
    /// The class id as text, see [`cid_hex`].
    pub cid: String,
    /// `Audio Module Class` or `Component Controller Class`.
    pub category: String,
    /// The class name.
    pub name: String,
    /// The vendor.
    pub vendor: String,
    /// The version text.
    pub version: String,
    /// The SDK version text.
    pub sdk_version: String,
    /// The sub-categories (`|`-separated).
    pub sub_categories: String,
    /// The class flags.
    pub class_flags: u32,
    /// The cardinality (`0x7FFFFFFF`: many instances).
    pub cardinality: i32,
}

/// A module: its name, version, factory info and classes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModuleRecord {
    /// The module (bundle) name without `.vst3`.
    pub name: String,
    /// The module version text.
    pub version: String,
    /// The factory vendor.
    pub vendor: String,
    /// The factory URL.
    pub url: String,
    /// The factory e-mail.
    pub email: String,
    /// The factory flags.
    pub factory_flags: i32,
    /// The classes, in factory order.
    pub classes: Vec<ClassRecord>,
}

fn quote(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The text of a class id: 32 upper-case hex digits, the same on every platform.
#[must_use]
pub fn cid_hex(cid: &crate::ClassId) -> String {
    crate::platform_order(*cid)
        .iter()
        .fold(String::with_capacity(32), |mut s, b| {
            let _ = write!(s, "{b:02X}");
            s
        })
}

impl ModuleRecord {
    /// The record the SDK factory reports for `classes` (component and controller per class),
    /// made without loading the module.
    #[must_use]
    pub fn for_classes(name: &str, version: &str, classes: &[crate::PluginInfo]) -> Self {
        let first = classes.first();
        let record = |cid, category: &str, info: &crate::PluginInfo, sub: String| ClassRecord {
            cid: cid_hex(&cid),
            category: category.to_owned(),
            name: info.name.to_owned(),
            vendor: info.vendor.to_owned(),
            version: info.version.to_owned(),
            sdk_version: crate::wrapper::SDK_VERSION.to_owned(),
            sub_categories: sub,
            class_flags: 0,
            cardinality: 0x7FFF_FFFF,
        };
        Self {
            name: name.to_owned(),
            version: version.to_owned(),
            vendor: first.map_or_else(String::new, |i| i.vendor.to_owned()),
            url: first.map_or_else(String::new, |i| i.url.to_owned()),
            email: first.map_or_else(String::new, |i| i.email.to_owned()),
            factory_flags: 16,
            classes: classes
                .iter()
                .filter(|i| i.is_available())
                .flat_map(|i| {
                    [
                        record(i.class_id, "Audio Module Class", i, i.vst3_sub_categories()),
                        record(
                            i.controller_class_id(),
                            "Component Controller Class",
                            i,
                            String::new(),
                        ),
                    ]
                })
                .collect(),
        }
    }

    /// The `moduleinfo.json` text.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut o = String::new();
        o.push_str("{\n  \"Name\": ");
        quote(&mut o, &self.name);
        o.push_str(",\n  \"Version\": ");
        quote(&mut o, &self.version);
        o.push_str(",\n  \"Factory Info\": {\n    \"Vendor\": ");
        quote(&mut o, &self.vendor);
        o.push_str(",\n    \"URL\": ");
        quote(&mut o, &self.url);
        o.push_str(",\n    \"E-Mail\": ");
        quote(&mut o, &self.email);
        let flag = |bit: i32| {
            if self.factory_flags & bit != 0 {
                "true"
            } else {
                "false"
            }
        };
        let _ = write!(
            o,
            ",\n    \"Flags\": {{\n      \"Unicode\": {},\n      \"Classes Discardable\": {},\n      \
             \"Component Non Discardable\": {}\n    }}\n  }},\n  \"Classes\": [",
            flag(16),
            flag(1),
            flag(8)
        );
        for (i, c) in self.classes.iter().enumerate() {
            o.push_str(if i == 0 {
                "\n    {\n      \"CID\": "
            } else {
                ",\n    {\n      \"CID\": "
            });
            quote(&mut o, &c.cid);
            o.push_str(",\n      \"Category\": ");
            quote(&mut o, &c.category);
            o.push_str(",\n      \"Name\": ");
            quote(&mut o, &c.name);
            o.push_str(",\n      \"Vendor\": ");
            quote(&mut o, &c.vendor);
            o.push_str(",\n      \"Version\": ");
            quote(&mut o, &c.version);
            o.push_str(",\n      \"SDKVersion\": ");
            quote(&mut o, &c.sdk_version);
            o.push_str(",\n      \"Sub Categories\": [");
            for (j, sub) in c
                .sub_categories
                .split('|')
                .filter(|s| !s.is_empty())
                .enumerate()
            {
                if j > 0 {
                    o.push_str(", ");
                }
                quote(&mut o, sub);
            }
            let _ = write!(
                o,
                "],\n      \"Class Flags\": {},\n      \"Cardinality\": {}\n    }}",
                c.class_flags, c.cardinality
            );
        }
        o.push_str("\n  ]\n}\n");
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_lists_every_class_with_its_cid() {
        let module = ModuleRecord {
            name: "My \"FX\"".into(),
            version: "1.0".into(),
            vendor: "V".into(),
            factory_flags: 16,
            classes: vec![ClassRecord {
                cid: cid_hex(&[0xAB; 16]),
                category: "Audio Module Class".into(),
                name: "Gain".into(),
                vendor: "V".into(),
                version: "1.0".into(),
                sdk_version: "VST 3.8.0".into(),
                sub_categories: "Fx|Dynamics".into(),
                class_flags: 0,
                cardinality: 0x7FFF_FFFF,
            }],
            ..ModuleRecord::default()
        };
        let json = module.to_json();
        assert!(json.contains("\"Name\": \"My \\\"FX\\\"\""));
        assert!(json.contains(&format!("\"CID\": \"{}\"", "AB".repeat(16))));
        assert!(json.contains("\"Sub Categories\": [\"Fx\", \"Dynamics\"]"));
        assert!(json.contains("\"Unicode\": true"));
    }
}
