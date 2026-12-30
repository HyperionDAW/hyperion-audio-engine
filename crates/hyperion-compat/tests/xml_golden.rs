//! Golden test of the XML reader and writer against recorded hashes. It covers:
//! * the hand-written texts of `xml_golden/samples.rs`;
//! * 300 seeded generated trees, in all ten writer layouts plus the binary-XML wrap;
//! * reading back the written trees, mutations of them and of the samples, and damaged
//!   binary-XML blocks (accept/reject verdict, tree hash, and the ten layouts of the tree read).
//!
//! A difference means older files would now be read or written differently. The
//! lines of the generated trees were recorded on 2026-11-30, before the XML code was rewritten;
//! the `sample` lines on 2026-12-24 from the rewritten code. `HYPERION_RECORD_XML_GOLDEN=1`
//! prints the current lines instead of comparing them (record only from a commit whose output is
//! the reference).
#![allow(
    clippy::expect_used,
    reason = "a broken golden file should stop the test"
)]

#[path = "xml_golden/corpus.rs"]
mod corpus;
#[path = "xml_golden/samples.rs"]
mod samples;

use std::collections::HashMap;
use std::fmt::Write as _;

use hyperion_compat::{binary_xml, xml};

fn to_corpus(e: &xml::XmlTag) -> corpus::Elem {
    corpus::Elem {
        tag: e.tag().to_owned(),
        attrs: e
            .attributes()
            .map(|(n, v)| (n.to_owned(), v.to_owned()))
            .collect(),
        children: e
            .children()
            .iter()
            .map(|c| match c {
                xml::XmlChild::Tag(c) => corpus::Node::E(to_corpus(c)),
                xml::XmlChild::Text(t) => corpus::Node::T(t.clone()),
            })
            .collect(),
    }
}

/// Generated trees have unique attribute names, so `put_attr` keeps them all in order.
fn from_corpus(e: &corpus::Elem) -> xml::XmlTag {
    let mut out = xml::XmlTag::new(e.tag.clone());
    for (n, v) in &e.attrs {
        out.put_attr(n, v.clone());
    }
    for c in &e.children {
        match c {
            corpus::Node::E(c) => {
                out.push_tag(from_corpus(c));
            }
            corpus::Node::T(t) => out.push_text(t.clone()),
        }
    }
    out
}

fn format_of(l: &corpus::Layout) -> xml::XmlStyle {
    xml::XmlStyle {
        prolog: l.custom_header.to_owned(),
        encoding_name: l.encoding.to_owned(),
        declaration: l.header,
        wrap_after: l.wrap,
        line_break: l.new_line.map(str::to_owned),
        doctype: l.dtd.to_owned(),
    }
}

fn hashes_of(tree: &xml::XmlTag) -> String {
    let mut line = String::new();
    for l in &corpus::LAYOUTS {
        let _ = write!(
            line,
            " {:016x}",
            corpus::fnv(tree.render(&format_of(l)).as_bytes())
        );
    }
    line
}

fn verdict(text: &str) -> String {
    match xml::XmlTag::parse(text) {
        Ok(tree) => format!(
            "A {:016x}{}",
            corpus::tree_hash(&to_corpus(&tree)),
            hashes_of(&tree)
        ),
        Err(_) => "R".to_owned(),
    }
}

fn expected() -> HashMap<&'static str, &'static str> {
    include_str!("xml_golden/expected.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split_once('\t').expect("label<TAB>verdict"))
        .collect()
}

#[test]
fn xml_matches_the_recorded_1x_behaviour() {
    let expected = expected();
    let record = std::env::var_os("HYPERION_RECORD_XML_GOLDEN").is_some();
    let mut rng = corpus::Rng(corpus::SEED);
    let trees = corpus::generated_trees(&mut rng);
    let mut differences = Vec::new();
    let mut check = |label: String, got: String| match expected.get(label.as_str()) {
        _ if record => println!("{label}\t{got}"),
        Some(&want) if want == got => {}
        Some(&want) => differences.push(format!("{label}: want {want}, got {got}")),
        None => differences.push(format!("{label}: not recorded")),
    };

    for (n, tree) in trees.iter().enumerate() {
        let element = from_corpus(tree);
        let single = element.render(&format_of(&corpus::LAYOUTS[1]));
        let mut got = format!("{:016x}", corpus::tree_hash(tree));
        got.push_str(&hashes_of(&element));
        let _ = write!(
            got,
            " {:016x}",
            corpus::fnv(&binary_xml::wrap_text(&single))
        );
        let _ = write!(
            got,
            "{}",
            if binary_xml::wrap_element(&element) == binary_xml::wrap_text(&single) {
                ""
            } else {
                " wrap_element differs"
            }
        );
        check(format!("tree {n}"), got);
    }

    let write = |t: &corpus::Elem, l: &corpus::Layout| from_corpus(t).render(&format_of(l));
    let wrap = |t: &str| binary_xml::wrap_text(t);
    let unwrap = |b: &[u8]| binary_xml::unwrap_text(b).map(std::borrow::Cow::into_owned);
    let cases = corpus::reader_cases(&samples::SAMPLES, &trees, &mut rng, &write, &wrap, &unwrap);
    for case in &cases {
        check(case.label.clone(), verdict(&case.text));
    }
    if record {
        return;
    }
    let checked = trees.len() + cases.len();
    assert_eq!(checked, expected.len(), "every recorded line is checked");
    assert!(
        differences.is_empty(),
        "{} of {checked} differ:\n{}",
        differences.len(),
        differences
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
