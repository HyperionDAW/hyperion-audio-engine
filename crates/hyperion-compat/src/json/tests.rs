#![allow(clippy::float_cmp, reason = "values are written exactly")]

use proptest::prelude::*;

use super::*;
use crate::var::Object;

fn object(members: &[(&str, Datum)]) -> Datum {
    let mut o = Object::new();
    for (name, value) in members {
        o.set(*name, value.clone());
    }
    Datum::Object(o)
}

#[test]
fn the_project_layout_is_crlf_two_spaces_and_name_colon_space() {
    let doc = object(&[
        ("format", "HyperIONProject".into()),
        ("bpm", 120.0.into()),
        ("gain", 0.1.into()),
        ("big", Datum::Long(1 << 40)),
        ("name", "Ünï \"q\"\t\\\u{1}".into()),
        ("none", Datum::Nil),
        ("nan", f64::NAN.into()),
        ("list", Datum::Array(vec![1.into(), Datum::Array(vec![])])),
        ("empty", Datum::object()),
        ("nested", object(&[("inner", Datum::object())])),
    ]);
    let expected = "{\r\n  \"format\": \"HyperIONProject\",\r\n  \"bpm\": 120.0,\r\n  \
        \"gain\": 0.10000000000000001,\r\n  \"big\": 1099511627776,\r\n  \
        \"name\": \"Ünï \\\"q\\\"\\t\\\\\\u0001\",\r\n  \"none\": null,\r\n  \"nan\": null,\r\n  \
        \"list\": [\r\n    1,\r\n    []\r\n  ],\r\n  \"empty\": {\r\n  },\r\n  \
        \"nested\": {\r\n    \"inner\": {\r\n    }\r\n  }\r\n}";
    assert_eq!(to_string(&doc, &JsonLayout::project()), expected);
}

#[test]
fn single_line_compact_and_ascii_layouts() {
    let doc = object(&[
        ("a", Datum::Array(vec![1.into(), 2.into()])),
        ("é", "😀".into()),
    ]);
    assert_eq!(
        to_string(&doc, &JsonLayout::one_line(15)),
        "{\"a\": [1, 2], \"é\": \"😀\"}"
    );
    let compact = JsonLayout {
        shape: Shape::Packed,
        charset: Charset::AsciiEscaped,
        ..JsonLayout::default()
    };
    assert_eq!(
        to_string(&doc, &compact),
        "{\"a\":[1,2],\"\\u00e9\":\"\\ud83d\\ude00\"}"
    );
    assert_eq!(to_string(&Datum::object(), &compact), "{}");
}

/// U+0000 in a text (a MIDI file's padded track name) once made the document unreadable.
#[test]
fn an_empty_character_in_a_text_is_left_out() {
    let doc = object(&[("na\0me", "Pi\0ano\0\0".into()), ("only", "\0".into())]);
    for options in [JsonLayout::project(), JsonLayout::one_line(15)] {
        assert_eq!(
            parse(&to_string(&doc, &options)).unwrap(),
            object(&[("name", "Piano".into()), ("only", "".into())])
        );
    }
}

#[test]
fn the_reader_takes_the_lenient_1x_forms() {
    let v = parse("{'x': 1} ").map(|_| ()).unwrap_err();
    assert_eq!(
        v.message,
        "an object member must start with a double-quoted name"
    );
    let v =
        parse("{\"a\": 'say \"hi\"',\"b\": [1, 2,], \"a\": \"\\q\\a\\u00e9\\ud83d\\ude00\",} tail")
            .unwrap();
    assert_eq!(v.member("a").as_str(), Some("q\u{7}é😀"));
    assert_eq!(
        v.as_object()
            .map(|o| o.iter().map(|(k, _)| k).collect::<Vec<_>>()),
        Some(vec!["a", "b"]),
        "a repeated name keeps its first position"
    );
    assert_eq!(v.member("b").as_array().map(<[Datum]>::len), Some(2));
    assert_eq!(parse("  ").unwrap(), Datum::Nil);
    assert_eq!(parse("[1]\0garbage").unwrap(), Datum::Array(vec![1.into()]));
    assert_eq!(parse_value("truex").unwrap(), Datum::Bool(true));
    assert_eq!(parse_value("- 5").unwrap(), Datum::Int(-5));
    assert_eq!(parse_value("2147483647").unwrap(), Datum::Int(i32::MAX));
    assert_eq!(parse_value("-2147483648").unwrap(), Datum::Long(-(1 << 31)));
    assert_eq!(parse_value("-1.5e1x").unwrap(), Datum::Double(-15.0));
    assert_eq!(parse_value("007").unwrap(), Datum::Int(7));
}

#[test]
fn refused_inputs_name_the_problem_and_place() {
    let cases = [
        ("42", "the document must be an object or an array", 1, 1),
        ("{\"a\" 1}", "a ':' must follow the member name", 1, 6),
        ("{\"a\": }", "a value is missing here", 1, 7),
        (
            "{\"a\": 1 \"b\": 2}",
            "expected ',' or the end of the object",
            1,
            9,
        ),
        ("[1 2]", "expected ',' or the end of the array", 1, 4),
        ("[\n12x]", "this number is not well formed", 2, 3),
        ("{\"\": 1}", "an object member name may not be empty", 1, 3),
        ("{\"a\": 1", "expected ',' or the end of the object", 1, 8),
        ("{", "the object is not closed", 1, 2),
        ("[", "the array is not closed", 1, 2),
        ("[\"abc", "the string has no closing quote", 1, 6),
        (
            "[\"\\u12g4\"]",
            "\\u must be followed by four hex digits",
            1,
            7,
        ),
        (
            "[\"\\ude00\"]",
            "a UTF-16 surrogate escape is not paired",
            1,
            3,
        ),
        (
            "[\"\\ud83dx\"]",
            "a UTF-16 surrogate escape is not paired",
            1,
            9,
        ),
        ("[\"\\u0000\"]", "a string may not contain U+0000", 1, 9),
        ("[-]", "this number is not well formed", 1, 3),
        ("[.5]", "a value is missing here", 1, 2),
    ];
    for (text, message, line, column) in cases {
        let e = parse(text).unwrap_err();
        assert_eq!(
            (e.message.as_str(), e.line, e.column),
            (message, line, column),
            "{text:?}"
        );
    }
    let deep = "[".repeat(MAX_DEPTH + 1);
    assert_eq!(
        parse(&deep).unwrap_err().message,
        "arrays and objects are nested too deeply"
    );
    assert!(
        parse(&format!(
            "{}{}",
            "[".repeat(MAX_DEPTH),
            "]".repeat(MAX_DEPTH)
        ))
        .is_ok()
    );
    assert_eq!(
        parse("[1 2]").unwrap_err().to_string(),
        "JSON error at line 1, column 4: expected ',' or the end of the array"
    );
}

fn any_var() -> impl Strategy<Value = Datum> {
    let leaf = prop_oneof![
        Just(Datum::Nil),
        any::<bool>().prop_map(Datum::Bool),
        any::<i32>().prop_map(Datum::Int),
        any::<i64>().prop_map(Datum::Long),
        (-1e12_f64..1e12).prop_map(Datum::Double),
        "\\PC{0,12}".prop_map(Datum::String),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Datum::Array),
            prop::collection::vec(("[a-z]{1,6}", inner), 0..6).prop_map(|members| {
                let mut o = Object::new();
                for (k, v) in members {
                    o.set(k, v);
                }
                Datum::Object(o)
            }),
        ]
    })
}

proptest! {
    #[test]
    fn written_documents_read_back_and_rewrite_to_the_same_bytes(v in any_var()) {
        let doc = Datum::Array(vec![v]);
        for options in [JsonLayout::project(), JsonLayout::one_line(17)] {
            let text = to_string(&doc, &options);
            let back = parse(&text).unwrap();
            prop_assert_eq!(to_string(&back, &options), text);
        }
    }

    #[test]
    fn arbitrary_text_never_panics(text in "\\PC{0,64}") {
        let _ = parse(&text);
        let _ = parse_value(&text);
    }
}

/// The project layout is read off a project saved by HyperION 1.2.0 (`tests/fixtures`, an excerpt
/// with most items of the long arrays removed): parsing it and writing it back with
/// [`JsonLayout::project`] gives the same bytes (CRLF breaks, indent, number places).
#[test]
fn project_layout_matches_a_1x_save() {
    // The file is kept with LF breaks, so that a checkout cannot change it; 1.x writes CRLF.
    let saved = include_str!("../../tests/fixtures/project-1x.json")
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    let document = parse(&saved).expect("1.x project parses");
    let written = to_string(&document, &JsonLayout::project());
    assert_eq!(written.trim_end(), saved.trim_end());
}
