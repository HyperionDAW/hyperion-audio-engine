use proptest::prelude::*;

use super::chars::{is_1x_name_char, is_char, is_name_char, is_name_start_char, kept_literal};
use super::*;

fn single(e: &XmlTag) -> String {
    e.render(&XmlStyle::new().one_line().no_declaration())
}

#[test]
fn headers_dtd_and_the_trailing_line_end() {
    let e = XmlTag::new("ROOT");
    assert_eq!(
        e.render(&XmlStyle::new().one_line()),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <ROOT/>"
    );
    assert_eq!(
        e.render(&XmlStyle::new()),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n<ROOT/>\r\n"
    );
    let custom = XmlStyle {
        encoding_name: "latin1".into(),
        doctype: "<!DOCTYPE r>".into(),
        line_break: Some("\n".into()),
        ..XmlStyle::new()
    };
    assert_eq!(
        e.render(&custom),
        "<?xml version=\"1.0\" encoding=\"latin1\"?>\n\n<!DOCTYPE r>\n<ROOT/>\n"
    );
}

#[test]
fn escapes_follow_the_1x_rule() {
    let mut e = XmlTag::new("E");
    e.put_attr("v", "a&\"<>^`é\n\r\t~'\\");
    e.push_text("x\ny\r^");
    assert_eq!(
        single(&e),
        "<E v=\"a&amp;&quot;&lt;&gt;&#94;&#96;&#233;&#10;&#13;&#9;~'\\\">x\ny\r&#94;</E>"
    );
}

#[test]
fn children_indent_and_text_keeps_the_line() {
    let mut root = XmlTag::new("A");
    root.push_tag(XmlTag::new("B")).push_tag(XmlTag::new("C"));
    let mut d = XmlTag::new("D");
    d.push_text("t");
    d.push_tag(XmlTag::new("E")).push_tag(XmlTag::new("F"));
    root.push_tag(d);
    let multi = XmlStyle::new().no_declaration();
    assert_eq!(
        root.render(&multi),
        "<A>\r\n  <B>\r\n    <C/>\r\n  </B>\r\n  <D>t<E>\r\n  <F/>\r\n</E>\r\n  </D>\r\n</A>\r\n"
    );
    assert_eq!(single(&root), "<A><B><C/></B><D>t<E>  <F/></E></D></A>");
}

#[test]
fn long_attribute_runs_wrap_under_the_first_attribute() {
    let mut e = XmlTag::new("TAG");
    for (name, value) in [
        ("first", "aaaaaaaaaaaaaaaaaaaaaaaaa"),
        ("second", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        ("third", "c"),
        ("fourth", "d"),
    ] {
        e.put_attr(name, value);
    }
    assert_eq!(
        e.render(&XmlStyle::new().no_declaration()),
        "<TAG first=\"aaaaaaaaaaaaaaaaaaaaaaaaa\" second=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"\r\n     third=\"c\" fourth=\"d\"/>\r\n"
    );
}

#[test]
fn the_reader_takes_the_lenient_1x_forms() {
    let doc = "<?xml version=\"1.0\"?>\r\n<!-- c --><!DOCTYPE x [<!ENTITY a \"b\">]>\
        <ROOT a='1' a=\"2\" b = \"x&amp;&#65;&#x42;&bogus;&#0;&#xFFFFFFFF;\">\
        \r\n  <CHILD/>  text\r\nmore<!--gone--> &lt;end\r<![CDATA[ <raw> ]]>\
        <? pi ?><NEXT>t</WRONG></anything> trailing <junk";
    let root = XmlTag::parse(doc).unwrap();
    assert_eq!(root.tag(), "ROOT");
    let attrs: Vec<_> = root.attributes().collect();
    assert_eq!(attrs, [("a", "1"), ("a", "2"), ("b", "x&ABbogus\u{fffd}")]);
    let kinds: Vec<String> = root
        .children()
        .iter()
        .map(|n| match n {
            XmlChild::Tag(e) => format!("<{}>", e.tag()),
            XmlChild::Text(t) => t.clone(),
        })
        .collect();
    assert_eq!(
        kinds,
        ["<CHILD>", "  text\nmore <end\n", " <raw> ", "<NEXT>"]
    );
    assert_eq!(root.first_tag("NEXT").unwrap().text_content(), "t");
    // A `&` with no `;` after it keeps reading inside a tag, but no child content follows.
    assert_eq!(
        XmlTag::parse("<a v=\"x & y\"/>")
            .unwrap()
            .attr_or_empty("v"),
        "x & y"
    );
    assert!(XmlTag::parse("<a v=\"&x\"><b/></a>").is_err());
}

/// Each `&` without a `;` after it once searched the rest of the text again.
#[test]
fn a_flood_of_open_references_is_read_in_linear_time() {
    let flood = "&".repeat(1 << 20);
    let start = std::time::Instant::now();
    let root = XmlTag::parse(&format!("<a v=\"{flood}\"/>")).unwrap();
    assert!(root.attr_or_empty("v") == flood);
    // The same as character data: read, then refused, since the text ran out.
    assert!(XmlTag::parse(&format!("<a>{flood}</a>")).is_err());
    // Searching again and again read 2^39 bytes per document.
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(15), "{took:?}");
    // A `;` that comes later still ends the first open reference.
    let late = XmlTag::parse("<a v=\"&& ;&&\"/>").unwrap();
    assert_eq!(late.attr_or_empty("v"), "& &&");
}

#[test]
fn refused_documents_name_the_problem() {
    let cases = [
        ("", "the document is empty"),
        ("\0<a/>", "the document is empty"),
        ("   ", "the document has no root element"),
        ("text", "the document has no root element"),
        ("<?xml version", "the XML declaration is not closed"),
        ("<!DOCTYPE a [<x>", "the DOCTYPE declaration is not closed"),
        ("< >", "an element has no name"),
        ("<a !>", "a tag holds something that is not an attribute"),
        ("<a b>", "an attribute name is not followed by '='"),
        ("<a b=c>", "an attribute value is not quoted"),
        ("<a b='c>", "an attribute value is not closed"),
        ("<a><b>", "the document ends inside an element"),
        ("<a>text", "the document ends inside an element"),
        ("<a><![CDATA[x", "a CDATA section is not closed"),
        ("<a>x<!-- y", "a comment is not closed"),
        ("<a>x<? y", "a processing instruction is not closed"),
        ("<a>&#12", "the document ends inside a character reference"),
    ];
    for (text, message) in cases {
        assert_eq!(
            XmlTag::parse(text).unwrap_err().message,
            message,
            "{text:?}"
        );
    }
    let deep = "<a>".repeat(MAX_DEPTH + 2);
    assert_eq!(
        XmlTag::parse(&deep).unwrap_err().message,
        "elements are nested too deeply"
    );
    let fits = format!(
        "{}{}",
        "<a>".repeat(MAX_DEPTH + 1),
        "</a>".repeat(MAX_DEPTH + 1)
    );
    assert!(XmlTag::parse(&fits).is_ok());
    assert_eq!(
        XmlTag::parse("<a b>").unwrap_err().to_string(),
        "XML error at byte 4: an attribute name is not followed by '='"
    );
}

/// The character rules checked against the XML 1.0 productions.
#[test]
fn character_rules_follow_the_xml_productions() {
    for code in 0..=0x10_ffff_u32 {
        let Some(c) = char::from_u32(code) else {
            continue;
        };
        if is_name_start_char(c) {
            assert!(is_name_char(c), "{code:#x}");
        }
        if is_name_char(c) {
            assert!(is_char(c), "{code:#x}");
        }
        // Raw output is always a legal character outside markup.
        if kept_literal(c) {
            assert!(is_char(c) && !matches!(c, '<' | '&' | '"'), "{code:#x}");
        }
        // In ASCII the older name rule is exactly the XML one.
        if c.is_ascii() {
            assert_eq!(is_1x_name_char(c), is_name_char(c), "{code:#x}");
        }
    }
    assert!(!is_char('\u{1}') && !is_char('\u{fffe}') && is_char('\u{10000}'));
    assert!(is_name_start_char('é') && !is_name_start_char('-') && is_name_char('\u{b7}'));
    let raw: String = (' '..='~').filter(|&c| kept_literal(c)).collect();
    assert_eq!(
        raw,
        " !#$%'()*+,-./0123456789:;=?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]_abcdefghijklmnopqrstuvwxyz{|}~"
    );
}

proptest! {
    #[test]
    fn written_documents_read_back_to_the_same_tree(
        tags in prop::collection::vec("[A-Za-z_][A-Za-z0-9_.:-]{0,8}", 1..5),
        values in prop::collection::vec("\\PC{0,30}", 1..5),
        text in "\\PC{0,30}",
    ) {
        let mut root = XmlTag::new(tags[0].clone());
        for (index, value) in values.iter().enumerate() {
            root.put_attr(&format!("a{index}"), value.as_str());
        }
        for tag in &tags[1..] {
            root.push_tag(XmlTag::new(tag.clone()));
        }
        let keep_text = text.chars().any(|c| !crate::numtext::is_whitespace(c)) && !text.contains('\r');
        if keep_text {
            root.push_text(text.clone());
        }
        for format in [XmlStyle::new(), XmlStyle::new().one_line()] {
            let written = root.render(&format);
            let back = XmlTag::parse(&written).unwrap();
            let values_back: Vec<_> = back.attributes().map(|(_, v)| v.replace('\0', "")).collect();
            let values_in: Vec<_> = values.iter().map(|v| v.replace('\0', "")).collect();
            prop_assert_eq!(values_back, values_in);
            prop_assert_eq!(back.tags().count(), tags.len() - 1);
            prop_assert_eq!(back.render(&format), root.render(&format).replace("&#0;", ""));
        }
    }

    #[test]
    fn arbitrary_text_never_panics(text in "[<>/=\"'&;#!?\\[\\]a-zA-Z0-9 \\-\r\n]{0,200}") {
        let _ = XmlTag::parse(&text);
    }
}
