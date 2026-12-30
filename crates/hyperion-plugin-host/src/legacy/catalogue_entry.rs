//! One entry of the 1.x plug-in catalogue: the `PLUGIN` XML element that 1.x stored in
//! `plugin_database.xml`, in scanner output and in project plug-in slots, plus the slot
//! identifier string 1.x used as a key in presets, recent lists and caches.
//!
//! The element is described by one table, [`LAYOUT`], in the attribute order of the files 1.x
//! wrote; writer and reader both walk it, so files round-trip byte for byte. Values are parsed
//! with the lenient number and flag readers of `hyperion-compat`, so hand-edited or malformed
//! values give the numbers 1.x saw (a hex id with junk after it, a missing count = 0, any flag
//! text starting with `1`/`t`/`y` = true). Test `a_real_1x_catalogue_entry_reads_and_writes_back`
//! pins an entry taken from a 1.x scan.

use hyperion_compat::hash32_1x;
use hyperion_compat::numtext::{hex_digits_u32, hex_digits_u64, leading_i32};

use super::{XmlTag, hex32, hex64};
use crate::PluginFormatKind;

/// Tag of a description element.
pub const PLUGIN_TAG: &str = "PLUGIN";

/// One plug-in class as a 1.x catalogue entry (the `PLUGIN` element). Each field names its
/// attribute in the doc.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CatalogueEntry {
    /// Class name (`name`).
    pub name: String,
    /// Longer name (`descriptiveName`, written only when it differs from `name`).
    pub display_name: String,
    /// Format name: `"VST3"`, `"CLAP"`, `"LV2"`, ... (`format`).
    pub format: String,
    /// Category text, VST3 sub-categories joined with `|` (`category`).
    pub category: String,
    /// Manufacturer (`manufacturer`).
    pub vendor: String,
    /// Version (`version`).
    pub version: String,
    /// Absolute bundle/file path or format identifier (`file`).
    pub location: String,
    /// Format-specific 32-bit id (`uniqueId`, lower-case hex).
    pub class_uid: i32,
    /// Instrument flag (`isInstrument`).
    pub instrument: bool,
    /// Modification time of the plugin file, ms since the Unix epoch (`fileTime`, hex).
    pub file_time_ms: i64,
    /// Time the entry was produced, ms since the Unix epoch (`infoUpdateTime`, hex).
    pub scanned_ms: i64,
    /// Default-active input channel total (`numInputs`).
    pub inputs: i32,
    /// Default-active output channel total (`numOutputs`).
    pub outputs: i32,
    /// The module holds several plugins (`isShell`).
    pub shell: bool,
    /// ARA extension present (`hasARAExtension`).
    pub ara: bool,
    /// Older 32-bit id kept for matching saved data (`uid`, lower-case hex).
    pub older_uid: i32,
}

/// The `format` attribute (and slot identifier prefix) for a format kind. `"AudioUnit"` is the
/// text 1.x project slots carry for `.component` plug-ins, so an Audio Unit slot of a 1.x project
/// resolves to our catalogue entry (test `format_names`).
pub fn format_name(kind: PluginFormatKind) -> &'static str {
    match kind {
        PluginFormatKind::Vst3 => "VST3",
        PluginFormatKind::Clap => "CLAP",
        PluginFormatKind::Lv2 => "LV2",
        PluginFormatKind::Au => "AudioUnit",
        PluginFormatKind::Internal => "HyperION Stock",
    }
}

/// Format kind for a legacy format name (`None` for formats this host does not load, such as
/// `"VST"`).
pub fn format_kind(name: &str) -> Option<PluginFormatKind> {
    match name {
        "VST3" => Some(PluginFormatKind::Vst3),
        "CLAP" => Some(PluginFormatKind::Clap),
        "LV2" => Some(PluginFormatKind::Lv2),
        "AudioUnit" => Some(PluginFormatKind::Au),
        "HyperION Stock" => Some(PluginFormatKind::Internal),
        _ => None,
    }
}

fn bool_text(value: bool) -> &'static str {
    if value { "1" } else { "0" }
}

/// `h = h * 31 + item` with 32-bit wrap-around over `items`.
fn fold31(items: impl IntoIterator<Item = u32>) -> i32 {
    items
        .into_iter()
        .fold(0u32, |h, item| h.wrapping_mul(31).wrapping_add(item))
        .cast_signed()
}

/// The 1.x `uid` attribute of a VST3 class: the 31-fold over the 16 class-id bytes, each byte
/// sign-extended (memory order, as the factory reports it).
pub fn vst3_older_uid(cid: &[u8; 16]) -> i32 {
    fold31(
        cid.iter()
            .map(|&b| i32::from(b.cast_signed()).cast_unsigned()),
    )
}

/// The 1.x `uniqueId` attribute of a VST3 class: the 31-fold over the four 32-bit words of the class id.
/// `com_compatible` selects the Windows word order (the first eight bytes in GUID layout);
/// other platforms read all four words big-endian.
pub fn vst3_class_uid_with(cid: &[u8; 16], com_compatible: bool) -> i32 {
    let be = |i: usize| u32::from_be_bytes([cid[i], cid[i + 1], cid[i + 2], cid[i + 3]]);
    let (long1, long2) = if com_compatible {
        (
            u32::from_le_bytes([cid[0], cid[1], cid[2], cid[3]]),
            u32::from_be_bytes([cid[5], cid[4], cid[7], cid[6]]),
        )
    } else {
        (be(0), be(4))
    };
    fold31([long1, long2, be(8), be(12)])
}

/// [`vst3_class_uid_with`] using the current platform's word order.
pub fn vst3_class_uid(cid: &[u8; 16]) -> i32 {
    vst3_class_uid_with(cid, cfg!(target_os = "windows"))
}

/// The `descriptiveName` attribute: written right after `name`, and only when it differs.
const LONG_NAME: &str = "descriptiveName";

/// Which field an attribute of [`LAYOUT`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Format,
    Category,
    Manufacturer,
    Version,
    Location,
    UniqueId,
    Instrument,
    FileTime,
    Scanned,
    Inputs,
    Outputs,
    Shell,
    Ara,
    Uid,
}

/// The attributes of a 1.x `PLUGIN` element, in the order they appear in real 1.x
/// `plugin_database.xml` files and generator catalogues. The order is file data, taken from
/// those files: test `a_real_1x_catalogue_entry_reads_and_writes_back` compares this table with
/// the attribute order of a Pro-C 3 entry from a 1.x scan, and the byte goldens in
/// `tests/it/catalogue_goldens.rs` pin whole files. [`LONG_NAME`] is not listed: it is optional
/// and follows `name`.
const LAYOUT: [(&str, Field); 15] = [
    ("name", Field::Name),
    ("format", Field::Format),
    ("category", Field::Category),
    ("manufacturer", Field::Manufacturer),
    ("version", Field::Version),
    ("file", Field::Location),
    ("uniqueId", Field::UniqueId),
    ("isInstrument", Field::Instrument),
    ("fileTime", Field::FileTime),
    ("infoUpdateTime", Field::Scanned),
    ("numInputs", Field::Inputs),
    ("numOutputs", Field::Outputs),
    ("isShell", Field::Shell),
    ("hasARAExtension", Field::Ara),
    ("uid", Field::Uid),
];

impl CatalogueEntry {
    /// The text 1.x writes for `field`: ids and times in lower-case hex, counts in decimal,
    /// flags as `0`/`1`.
    fn attribute_text(&self, field: Field) -> String {
        match field {
            Field::Name => self.name.clone(),
            Field::Format => self.format.clone(),
            Field::Category => self.category.clone(),
            Field::Manufacturer => self.vendor.clone(),
            Field::Version => self.version.clone(),
            Field::Location => self.location.clone(),
            Field::UniqueId => hex32(self.class_uid),
            Field::Uid => hex32(self.older_uid),
            Field::FileTime => hex64(self.file_time_ms),
            Field::Scanned => hex64(self.scanned_ms),
            Field::Inputs => self.inputs.to_string(),
            Field::Outputs => self.outputs.to_string(),
            Field::Instrument => bool_text(self.instrument).to_owned(),
            Field::Shell => bool_text(self.shell).to_owned(),
            Field::Ara => bool_text(self.ara).to_owned(),
        }
    }

    /// Sets `field` from attribute `attr` of `e`; a missing attribute reads as empty text
    /// (0 for numbers) or `false` for a flag.
    fn read_attribute(&mut self, field: Field, e: &XmlTag, attr: &str) {
        let text = e.attribute(attr).unwrap_or_default();
        let flag = e.attr_flag(attr, false);
        match field {
            Field::Name => text.clone_into(&mut self.name),
            Field::Format => text.clone_into(&mut self.format),
            Field::Category => text.clone_into(&mut self.category),
            Field::Manufacturer => text.clone_into(&mut self.vendor),
            Field::Version => text.clone_into(&mut self.version),
            Field::Location => text.clone_into(&mut self.location),
            Field::UniqueId => self.class_uid = hex_digits_u32(text).cast_signed(),
            Field::Uid => self.older_uid = hex_digits_u32(text).cast_signed(),
            Field::FileTime => self.file_time_ms = hex_digits_u64(text).cast_signed(),
            Field::Scanned => self.scanned_ms = hex_digits_u64(text).cast_signed(),
            Field::Inputs => self.inputs = leading_i32(text),
            Field::Outputs => self.outputs = leading_i32(text),
            Field::Instrument => self.instrument = flag,
            Field::Shell => self.shell = flag,
            Field::Ara => self.ara = flag,
        }
    }

    /// The `PLUGIN` element, attributes in [`LAYOUT`] order (the 1.x file order), so a file we
    /// write is byte for byte what 1.x wrote for the same entry.
    pub fn to_xml(&self) -> XmlTag {
        let mut e = XmlTag::new(PLUGIN_TAG);
        for (attr, field) in LAYOUT {
            e.put_attr(attr, self.attribute_text(field));
            if field == Field::Name && self.display_name != self.name {
                e.put_attr(LONG_NAME, self.display_name.as_str());
            }
        }
        e
    }

    /// Reads a `PLUGIN` element (`None` for any other tag) by walking the same [`LAYOUT`] table
    /// as [`Self::to_xml`]. Missing attributes give 0, `false` or empty text; a missing
    /// `descriptiveName` is the name.
    pub fn from_xml(e: &XmlTag) -> Option<Self> {
        if !e.is_named(PLUGIN_TAG) {
            return None;
        }
        let mut entry = Self::default();
        for (attr, field) in LAYOUT {
            entry.read_attribute(field, e, attr);
        }
        entry.display_name = e
            .attribute(LONG_NAME)
            .map_or_else(|| entry.name.clone(), str::to_owned);
        Some(entry)
    }

    /// Whether `other` is the same catalogue entry. 1.x `plugin_database.xml` files key an entry
    /// by where it lives and by its id pair, not by its name: a rescan that finds a renamed
    /// class replaces the old entry, and a shell module lists several classes under one file.
    /// Reading those files with any other key would duplicate or drop entries.
    pub fn same_entry_as(&self, other: &Self) -> bool {
        let same_place = self.location == other.location;
        let same_ids = self.class_uid == other.class_uid && self.older_uid == other.older_uid;
        same_place && same_ids
    }

    /// The slot identifier 1.x project files store for a plug-in:
    /// `<format>-<name>-<hex hash of the file>-<hex id>`, the id being `uniqueId`, or `uid`
    /// when `uniqueId` is 0.
    pub fn slot_identifier(&self) -> String {
        let id = if self.class_uid == 0 {
            self.older_uid
        } else {
            self.class_uid
        };
        format!(
            "{}-{}-{}-{}",
            self.format,
            self.name,
            hex32(hash32_1x(&self.location)),
            hex32(id)
        )
    }

    /// Whether a stored slot identifier names this entry. Name and format may have changed
    /// since it was written (and the name may hold `-`), so the stored text is split from the
    /// right into `<anything>-<file hash>-<id>`; the hash must be this entry's and the id either
    /// of its two ids, hex compared without case. Text with fewer than two `-` names nothing.
    pub fn matches_slot_identifier(&self, stored: &str) -> bool {
        let mut parts = stored.rsplitn(3, '-');
        let (Some(id), Some(file), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
            return false;
        };
        file.eq_ignore_ascii_case(&hex32(hash32_1x(&self.location)))
            && [self.class_uid, self.older_uid]
                .into_iter()
                .any(|ours| id.eq_ignore_ascii_case(&hex32(ours)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::legacy::XmlStyle;

    fn sample() -> CatalogueEntry {
        CatalogueEntry {
            name: "Pro-Q 3".into(),
            display_name: "Pro-Q 3".into(),
            format: "VST3".into(),
            category: "Fx|EQ".into(),
            vendor: "FabFilter".into(),
            version: "3.21".into(),
            location: r"C:\Program Files\Common Files\VST3\FabFilter Pro-Q 3.vst3".into(),
            class_uid: 0xa487_1cc3_u32.cast_signed(),
            instrument: false,
            file_time_ms: 0x18c_2a3b_4d5e,
            scanned_ms: 0x18c_2a3b_5000,
            inputs: 4,
            outputs: 2,
            shell: false,
            ara: false,
            older_uid: 0x1234_abcd,
        }
    }

    #[test]
    fn xml_attribute_order_and_formats() {
        let text = sample()
            .to_xml()
            .render(&XmlStyle::new().one_line().no_declaration());
        assert_eq!(
            text,
            "<PLUGIN name=\"Pro-Q 3\" format=\"VST3\" category=\"Fx|EQ\" manufacturer=\"FabFilter\" \
             version=\"3.21\" file=\"C:\\Program Files\\Common Files\\VST3\\FabFilter Pro-Q 3.vst3\" \
             uniqueId=\"a4871cc3\" isInstrument=\"0\" fileTime=\"18c2a3b4d5e\" \
             infoUpdateTime=\"18c2a3b5000\" numInputs=\"4\" numOutputs=\"2\" isShell=\"0\" \
             hasARAExtension=\"0\" uid=\"1234abcd\"/>"
        );
        let mut d = sample();
        d.display_name = "Pro-Q 3 (Equalizer)".into();
        let text = d
            .to_xml()
            .render(&XmlStyle::new().one_line().no_declaration());
        assert!(text.starts_with(
            "<PLUGIN name=\"Pro-Q 3\" descriptiveName=\"Pro-Q 3 (Equalizer)\" format=\"VST3\""
        ));
    }

    #[test]
    fn xml_round_trip_and_defaults() {
        let d = sample();
        assert_eq!(CatalogueEntry::from_xml(&d.to_xml()), Some(d));

        let minimal = XmlTag::parse("<PLUGIN name=\"X\" isInstrument=\"true\"/>").unwrap();
        let m = CatalogueEntry::from_xml(&minimal).unwrap();
        assert_eq!(m.display_name, "X");
        assert_eq!((m.class_uid, m.older_uid), (0, 0));
        assert!(m.instrument);
        assert!(!m.shell);

        let other = XmlTag::parse("<BLACKLISTED id=\"x\"/>").unwrap();
        assert_eq!(CatalogueEntry::from_xml(&other), None);
    }

    #[test]
    fn identifier_strings() {
        let d = sample();
        let file_hash = hex32(hash32_1x(&d.location));
        assert_eq!(
            d.slot_identifier(),
            format!("VST3-Pro-Q 3-{file_hash}-a4871cc3")
        );
        assert!(d.matches_slot_identifier(&d.slot_identifier().to_uppercase()));
        assert!(d.matches_slot_identifier(&format!("anything-{file_hash}-1234abcd")));
        assert!(!d.matches_slot_identifier(&format!("VST3-Pro-Q 3-{file_hash}-1")));
        assert!(d.matches_slot_identifier(&format!("-{file_hash}-A4871CC3")));
        assert!(!d.matches_slot_identifier(&format!("{file_hash}-a4871cc3")));
        assert!(!d.matches_slot_identifier(&format!("x-{file_hash}x-a4871cc3")));

        let mut zero = sample();
        zero.class_uid = 0;
        assert!(zero.slot_identifier().ends_with("-1234abcd"));
    }

    #[test]
    fn vst3_ids() {
        // Bytes 0x00..0x0f: worked by hand from the legacy rules.
        let cid: [u8; 16] = core::array::from_fn(|i| u8::try_from(i).unwrap());
        let words_com = [0x0302_0100u32, 0x0504_0706, 0x0809_0a0b, 0x0c0d_0e0f];
        let words_be = [0x0001_0203u32, 0x0405_0607, 0x0809_0a0b, 0x0c0d_0e0f];
        let fold = |w: [u32; 4]| fold31(w);
        assert_eq!(vst3_class_uid_with(&cid, true), fold(words_com));
        assert_eq!(vst3_class_uid_with(&cid, false), fold(words_be));
        assert_eq!(vst3_older_uid(&cid), fold31((0u32..16).collect::<Vec<_>>()));

        // High bytes are sign-extended before folding.
        let mut neg = [0u8; 16];
        neg[15] = 0xff;
        assert_eq!(vst3_older_uid(&neg), -1);
        neg[14] = 0x80;
        assert_eq!(
            vst3_older_uid(&neg),
            (0xffff_ff80u32.wrapping_mul(31).wrapping_add(0xffff_ffff)).cast_signed()
        );
    }

    #[test]
    fn format_names() {
        for kind in [
            PluginFormatKind::Vst3,
            PluginFormatKind::Clap,
            PluginFormatKind::Lv2,
            PluginFormatKind::Au,
            PluginFormatKind::Internal,
        ] {
            assert_eq!(format_kind(format_name(kind)), Some(kind));
        }
        assert_eq!(format_kind("VST"), None);
        assert_eq!(format_name(PluginFormatKind::Au), "AudioUnit");
    }

    /// Entries as the 1.x scanner wrote them: an effect, and a class of a shell module from a
    /// generator catalogue.
    const PRO_C_3_1X: &str = r#"<PLUGIN name="Pro-C 3" format="VST3" category="Fx|Dynamics" manufacturer="FabFilter" version="3.0.0.0" file="C:\Program Files\Common Files\VST3\FabFilter\FabFilter Pro-C 3.vst3" uniqueId="b37b25e6" isInstrument="0" fileTime="19bb5036040" infoUpdateTime="19f97e67b88" numInputs="4" numOutputs="2" isShell="0" hasARAExtension="0" uid="1712f256" />"#;
    const CLAVINET_1X: &str = r#"<PLUGIN name="Clavinet Stereo" format="VST3" category="Instrument|Waves" manufacturer="Waves" version="16.7.33.189" file="C:\Program Files\Common Files\VST3\WaveShell1-VST3 16.7_x64.vst3" uniqueId="55547257" isInstrument="1" fileTime="19c2e3623b2" infoUpdateTime="19f97dd8b28" numInputs="0" numOutputs="2" isShell="0" hasARAExtension="0" uid="753611b7"/>"#;

    #[test]
    fn a_real_1x_catalogue_entry_reads_and_writes_back() {
        let one_line = XmlStyle::new().one_line().no_declaration();
        let e = XmlTag::parse(PRO_C_3_1X).unwrap();
        let d = CatalogueEntry::from_xml(&e).unwrap();
        assert_eq!(d.name, "Pro-C 3");
        assert_eq!(d.display_name, "Pro-C 3");
        assert_eq!(d.format, "VST3");
        assert_eq!(d.category, "Fx|Dynamics");
        assert_eq!(d.vendor, "FabFilter");
        assert_eq!(d.version, "3.0.0.0");
        assert_eq!(
            d.location,
            r"C:\Program Files\Common Files\VST3\FabFilter\FabFilter Pro-C 3.vst3"
        );
        assert_eq!(d.class_uid, 0xb37b_25e6_u32.cast_signed());
        assert_eq!(d.older_uid, 0x1712_f256);
        assert_eq!(d.file_time_ms, 0x19b_b503_6040);
        assert_eq!(d.scanned_ms, 0x19f_97e6_7b88);
        assert_eq!((d.inputs, d.outputs), (4, 2));
        assert!(!d.instrument && !d.shell && !d.ara);
        assert_eq!(
            d.to_xml().render(&one_line),
            PRO_C_3_1X.replace(" />", "/>")
        );
        assert_eq!(
            d.slot_identifier(),
            format!("VST3-Pro-C 3-{}-b37b25e6", hex32(hash32_1x(&d.location)))
        );

        let e = XmlTag::parse(CLAVINET_1X).unwrap();
        let d = CatalogueEntry::from_xml(&e).unwrap();
        assert!(d.instrument);
        assert_eq!((d.inputs, d.outputs), (0, 2));
        assert_eq!(d.to_xml().render(&one_line), CLAVINET_1X);
        let attrs: Vec<&str> = e.attributes().map(|(n, _)| n).collect();
        let layout: Vec<&str> = LAYOUT.iter().map(|(n, _)| *n).collect();
        assert_eq!(attrs, layout, "LAYOUT is the attribute order of 1.x files");
    }

    #[test]
    fn duplicates() {
        let a = sample();
        let mut b = sample();
        b.name = "renamed".into();
        assert!(a.same_entry_as(&b));
        b.class_uid = 1;
        assert!(!a.same_entry_as(&b));
    }
}
