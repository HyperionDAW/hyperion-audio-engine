//! Cross-check of `hyperion-compat` against the golden vectors this crate derived independently
//! (from the documented format and files 1.x wrote) before the shared codecs
//! existed. A failure here means the two readings of the legacy format disagree: report it to the
//! project file maintainers rather than adjusting the vector.

use hyperion_compat::xml::{XmlStyle, XmlTag};
use hyperion_compat::{base64, binary_xml, hash32_1x, hash64_1x};

const ALPHABET: &[u8; 64] = b".ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+";

/// Reference encoder written from the spec: concatenate bits LSB-first, 6 bits per character.
fn reference_encode(bytes: &[u8]) -> String {
    let bits: Vec<u8> = bytes
        .iter()
        .flat_map(|b| (0..8).map(move |i| (b >> i) & 1))
        .collect();
    let mut out = format!("{}.", bytes.len());
    for chunk in bits.chunks(6) {
        let v = chunk
            .iter()
            .enumerate()
            .fold(0usize, |v, (i, bit)| v | (usize::from(*bit) << i));
        out.push(char::from(ALPHABET[v]));
    }
    out
}

#[test]
fn base64_known_vectors() {
    assert_eq!(base64::encode(&[]), "0.");
    assert_eq!(base64::encode(&[0x01]), "1.A.");
    assert_eq!(base64::encode(&[0xff]), "1.+C");
    assert_eq!(base64::encode(b"abc"), "3.gI1X");
    assert_eq!(base64::decode("3.gI1X").unwrap(), b"abc");
}

#[test]
fn base64_matches_the_reference_encoder() {
    let mut seed = 0x1234_5678u32;
    for len in [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 255, 256, 4096] {
        let data: Vec<u8> = (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                seed.to_be_bytes()[0]
            })
            .collect();
        let text = base64::encode(&data);
        assert_eq!(text, reference_encode(&data), "len {len}");
        assert_eq!(base64::decode(&text).unwrap(), data, "len {len}");
    }
}

#[test]
fn base64_tolerant_decoder() {
    assert!(base64::decode("123").is_err(), "no dot");
    assert_eq!(base64::decode("3. gI\r\n1 X").unwrap(), b"abc");
    assert_eq!(
        base64::decode("3.gI-X").unwrap(),
        base64::decode("3.gI.X").unwrap(),
        "in-range invalid characters decode as a zero group"
    );
    assert_eq!(base64::decode("1.gI1X").unwrap(), b"a");
    assert_eq!(base64::decode("4.gI1X").unwrap(), b"abc\0");
    assert_eq!(base64::decode(" 2x.gI1").unwrap(), b"ab");
    assert_eq!(base64::decode("abc.").unwrap(), b"");
    assert!(base64::decode("-1.A").is_err());
}

#[test]
fn binary_xml_framing() {
    let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <A/>";
    let blob = binary_xml::wrap_text(xml);
    assert_eq!(&blob[..4], b"VC2!");
    assert_eq!(
        u32::from_le_bytes(blob[4..8].try_into().unwrap()) as usize,
        xml.len()
    );
    assert_eq!(*blob.last().unwrap(), 0);
    assert_eq!(blob.len(), xml.len() + 9);
    assert_eq!(binary_xml::unwrap_text(&blob).unwrap(), xml);
    assert_eq!(binary_xml::unwrap_text(&blob[..12]).unwrap(), "<?xm");
    assert!(binary_xml::unwrap_text(b"VC2!").is_none());
    assert!(binary_xml::unwrap_text(b"VC2!\0\0\0\0x").is_none());
    assert!(binary_xml::unwrap_text(b"XC2!\x01\0\0\0x").is_none());
    assert_eq!(binary_xml::wrap_element(&XmlTag::new("A")), blob);
}

#[test]
fn string_hashes() {
    assert_eq!(hash32_1x(""), 0);
    assert_eq!(hash32_1x("a"), 97);
    assert_eq!(hash32_1x("ab"), 97 * 31 + 98);
    assert_eq!(hash32_1x("hello"), 99_162_322);
    assert_eq!(
        hash32_1x("\u{1F600}"),
        0x1F600,
        "code points, not UTF-16 units"
    );
    assert_eq!(hash64_1x("ab"), 97 * 101 + 98);
}

#[test]
fn xml_single_line_layout() {
    let mut root = XmlTag::new("VST3PluginState");
    root.push_tag(XmlTag::new("IComponent")).push_text("3.gI1X");
    assert_eq!(
        root.render(&XmlStyle::new().one_line()),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <VST3PluginState><IComponent>3.gI1X</IComponent></VST3PluginState>"
    );
    assert_eq!(
        XmlTag::new("A").render(&XmlStyle::new().one_line().no_declaration()),
        "<A/>"
    );
}

#[test]
fn xml_multi_line_layout_and_attribute_wrapping() {
    let mut root = XmlTag::new("KNOWNPLUGINS");
    root.push_tag(XmlTag::new("PLUGIN"))
        .put_attr("name", "A Very Long Plugin Name That Wraps")
        .put_attr("format", "VST3")
        .put_attr("category", "Fx")
        .put_attr("manufacturer", "M");
    root.push_tag(XmlTag::new("BLACKLISTED"))
        .put_attr("id", "x");
    let expected = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n<KNOWNPLUGINS>\r\n  \
<PLUGIN name=\"A Very Long Plugin Name That Wraps\" format=\"VST3\" category=\"Fx\"\r\n          \
manufacturer=\"M\"/>\r\n  <BLACKLISTED id=\"x\"/>\r\n</KNOWNPLUGINS>\r\n";
    assert_eq!(root.render(&XmlStyle::default()), expected);
}

#[test]
fn xml_escaping() {
    let format = XmlStyle::new().one_line().no_declaration();
    let mut e = XmlTag::new("P");
    e.put_attr("n", "a&b<c>\"d'\u{e9}\n\t");
    assert_eq!(
        e.render(&format),
        "<P n=\"a&amp;b&lt;c&gt;&quot;d'&#233;&#10;&#9;\"/>"
    );
    let mut t = XmlTag::new("T");
    t.push_text("x\r\ny&");
    assert_eq!(t.render(&format), "<T>x\r\ny&amp;</T>");
}

#[test]
fn xml_parse_round_trip() {
    let src = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n<KNOWNPLUGINS>\r\n  \
<PLUGIN name=\"G&#252;n &amp; Co\" format=\"VST3\"/>\r\n  <X>text&lt;1&gt;</X>\r\n</KNOWNPLUGINS>\r\n";
    let root = XmlTag::parse(src).unwrap();
    assert!(root.is_named("KNOWNPLUGINS"));
    let plugin = root.first_tag("PLUGIN").unwrap();
    assert_eq!(plugin.attribute("name"), Some("G\u{fc}n & Co"));
    assert!(plugin.children().is_empty());
    assert_eq!(root.first_tag("X").unwrap().text_content(), "text<1>");
    assert_eq!(root.render(&XmlStyle::default()), src);
}

/// Documents without a root element are rejected. What follows the root element is not
/// examined (1.x stopped reading after the outer element as well).
#[test]
fn xml_needs_a_root_element() {
    assert!(XmlTag::parse("").is_err());
    assert!(XmlTag::parse("no markup").is_err());
    assert!(XmlTag::parse("<a/>").unwrap().is_named("a"));
}

/// A 1.x flag attribute reader skips leading whitespace, then looks at the first
/// character only.
#[test]
fn bool_attributes_skip_leading_whitespace() {
    let e =
        XmlTag::parse("<P a=\" 1\" b=\"&#9;true\" c=\" 0\" d=\"Yes\" e=\"no\" f=\"\" g=\"2\"/>")
            .unwrap();
    for (name, expected) in [
        ("a", true),
        ("b", true),
        ("c", false),
        ("d", true),
        ("e", false),
        ("f", false),
        ("g", false),
    ] {
        assert_eq!(e.attr_flag(name, false), expected, "{name}");
    }
    assert!(e.attr_flag("missing", true));
}

/// 1.x hex id reading: every hex digit is shifted in, other characters are skipped,
/// overflow wraps.
#[test]
fn hex_values() {
    use hyperion_compat::numtext::{hex_digits_u32, hex_digits_u64};
    assert_eq!(hex_digits_u32("ff"), 255);
    assert_eq!(hex_digits_u32("FFFFFFFF"), u32::MAX);
    assert_eq!(
        hex_digits_u32("0x1g2"),
        0x12,
        "non-hex characters are skipped"
    );
    assert_eq!(hex_digits_u32("123456789"), 0x2345_6789, "wraps at 32 bits");
    assert_eq!(hex_digits_u64("18c2a3b4d5e"), 0x18c_2a3b_4d5e);
    assert_eq!(hex_digits_u64("ffffffffffffffff"), u64::MAX);
    assert_eq!(hex_digits_u64(""), 0);
}
