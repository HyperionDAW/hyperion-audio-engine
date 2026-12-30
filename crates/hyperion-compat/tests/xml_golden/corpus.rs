//! The fixed corpus of the XML golden test: a neutral tree, the ten writer layouts, a seeded
//! tree generator, a seeded text mutator and a stable hash.
#![allow(
    clippy::cast_possible_truncation,
    reason = "small generator ranges, values always fit"
)]

/// A child of [`Elem`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    E(Elem),
    T(String),
}

/// A tree independent of any XML implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elem {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
}

/// One writer layout, as plain data.
pub struct Layout {
    pub name: &'static str,
    pub header: bool,
    pub custom_header: &'static str,
    pub encoding: &'static str,
    pub new_line: Option<&'static str>,
    pub wrap: i32,
    pub dtd: &'static str,
}

const fn layout(
    name: &'static str,
    header: bool,
    new_line: Option<&'static str>,
    wrap: i32,
) -> Layout {
    Layout {
        name,
        header,
        custom_header: "",
        encoding: "",
        new_line,
        wrap,
        dtd: "",
    }
}

/// The ten layouts every accepted text and generated tree is written in.
pub const LAYOUTS: [Layout; 10] = [
    layout("default", true, Some("\r\n"), 60),
    layout("single", true, None, 60),
    layout("noheader", false, Some("\r\n"), 60),
    layout("single-noheader", false, None, 60),
    layout("lf-wrap0", true, Some("\n"), 0),
    layout("wrap200", true, Some("\r\n"), 200),
    layout("wrap-1", true, Some("\r\n"), -1),
    Layout {
        custom_header: "<?xml version=\"1.0\"?>",
        dtd: "<!DOCTYPE x>",
        ..layout("customheader-dtd", true, Some("\r\n"), 60)
    },
    Layout {
        encoding: "ISO-8859-1",
        ..layout("encoding", true, Some("\r\n"), 60)
    },
    Layout {
        dtd: "<!DOCTYPE y [<!ENTITY a 'b'>]>",
        ..layout("cr-single-dtd", true, Some("\r"), 3)
    },
];

/// 64-bit FNV-1a.
#[must_use]
pub fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn dump(e: &Elem, out: &mut Vec<u8>) {
    let field = |out: &mut Vec<u8>, kind: u8, text: &str| {
        out.push(kind);
        out.extend_from_slice(&(text.len() as u64).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    };
    field(out, b'<', &e.tag);
    for (name, value) in &e.attrs {
        field(out, b'n', name);
        field(out, b'v', value);
    }
    for child in &e.children {
        match child {
            Node::E(c) => dump(c, out),
            Node::T(t) => field(out, b't', t),
        }
    }
    out.push(b'>');
}

/// Hash of a tree's structure, names, values and text.
#[must_use]
pub fn tree_hash(e: &Elem) -> u64 {
    let mut bytes = Vec::new();
    dump(e, &mut bytes);
    fnv(&bytes)
}

/// Xorshift generator; the sequence is part of the golden data.
pub struct Rng(pub u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

const NAME_START_NON_ASCII: [char; 10] = ['é', 'ß', 'Ж', '中', 'ğ', 'ı', 'Ω', 'ñ', 'ア', 'ض'];
const ODD_NAME_CHARS: [char; 9] = [
    '\u{b7}',
    '\u{301}',
    '\u{203f}',
    '!',
    ' ',
    '\u{2070}',
    '"',
    '>',
    '\u{10000}',
];
const FRAGMENTS: [&str; 14] = [
    "]]>",
    "<!--",
    "-->",
    "<?",
    "?>",
    "&amp;",
    "&#65;",
    "&bogus;",
    "<![CDATA[",
    "\r\n",
    "</a>",
    "&",
    "<x/>",
    "\u{feff}",
];

fn gen_name(rng: &mut Rng) -> String {
    let starts = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz_:";
    let rest = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.:-";
    let mut s = String::new();
    if rng.chance(15) {
        s.push(*rng.pick(&NAME_START_NON_ASCII));
    } else {
        s.push(char::from(*rng.pick(starts)));
    }
    for _ in 0..rng.below(12) {
        if rng.chance(8) {
            s.push(*rng.pick(&NAME_START_NON_ASCII));
        } else {
            s.push(char::from(*rng.pick(rest)));
        }
    }
    if rng.chance(3) {
        s.push(*rng.pick(&ODD_NAME_CHARS));
    }
    s
}

fn gen_char(rng: &mut Rng) -> char {
    loop {
        let c = match rng.below(10) {
            0..=3 => char::from_u32(0x20 + rng.below(0x5f) as u32),
            4 => Some(*rng.pick(&['"', '\'', '<', '>', '&', '^', '`', '\\'])),
            5 => char::from_u32(rng.below(0x20) as u32),
            6 => Some(*rng.pick(&['\t', '\n', '\r', '\u{7f}', '\u{85}', '\u{a0}'])),
            7 => char::from_u32(0x80 + rng.below(0xd800 - 0x80) as u32),
            8 => char::from_u32(0xe000 + rng.below(0x2000) as u32),
            _ => char::from_u32(0x10000 + rng.below(0x10_0000) as u32),
        };
        if let Some(c) = c {
            return c;
        }
    }
}

fn gen_value(rng: &mut Rng) -> String {
    let len = if rng.chance(1) {
        rng.below(5000)
    } else {
        rng.below(40)
    };
    let mut s = String::new();
    while (s.chars().count() as u64) < len {
        if rng.chance(5) {
            s.push_str(rng.pick(&FRAGMENTS));
        } else {
            s.push(gen_char(rng));
        }
    }
    s
}

/// Shape 0 is a chain 40 deep, shape 1 a root with 200 children, shape 2 random.
fn gen_elem(rng: &mut Rng, depth: u32, budget: &mut i64, shape: u32) -> Elem {
    *budget -= 1;
    let tag = gen_name(rng);
    let mut attrs = Vec::new();
    let most = if rng.chance(5) { 30 } else { 5 };
    for i in 0..rng.below(most) {
        let mut name = gen_name(rng);
        name.push_str(&i.to_string());
        attrs.push((name, gen_value(rng)));
    }
    let mut children = Vec::new();
    let width = match shape {
        0 => u64::from(depth < 40),
        1 if depth == 0 => 200,
        1 => u64::from(rng.chance(10)) * rng.below(4),
        _ if depth >= 6 => 0,
        _ => rng.below(8),
    };
    for _ in 0..width {
        if *budget <= 0 {
            break;
        }
        if (shape != 0 && rng.chance(30)) || (shape == 0 && depth >= 40) {
            children.push(Node::T(gen_value(rng)));
        } else {
            children.push(Node::E(gen_elem(rng, depth + 1, budget, shape)));
        }
        if shape == 0 && rng.chance(20) {
            children.push(Node::T(gen_value(rng)));
        }
    }
    Elem {
        tag,
        attrs,
        children,
    }
}

/// Number of generated trees in the golden set.
pub const TREES: u32 = 300;
/// Mutations per written sample.
pub const MUTATIONS: u32 = 4;
/// Seed of the golden set.
pub const SEED: u64 = 0x2026_1130_0000_0001;

/// The golden generated trees, in order.
#[must_use]
pub fn generated_trees(rng: &mut Rng) -> Vec<Elem> {
    (0..TREES)
        .map(|n| {
            let mut budget = 3000;
            let shape = match n % 10 {
                0 => 0,
                1 => 1,
                _ => 2,
            };
            gen_elem(rng, 0, &mut budget, shape)
        })
        .collect()
}

const INSERTS: [&str; 44] = [
    "</x>",
    "</>",
    "<",
    ">",
    "&",
    "&foo;",
    "&foo",
    "&#0;",
    "&#55296;",
    "&#57343;",
    "&#1114111;",
    "&#1114112;",
    "&#xD800;",
    "&#x10FFFF;",
    "&#x110000;",
    "&#xFFFFFFFF;",
    "&#x123456789;",
    "&#4294967295;",
    "&#4294967296;",
    "&#999999999999;",
    "&#9999999999999;",
    "&#",
    "&#x",
    "&#;",
    "<!--",
    "-->",
    "<![CDATA[",
    "]]>",
    "<?",
    "?>",
    "\0",
    "\u{feff}",
    "'",
    "\"",
    "=",
    "<a",
    "/>",
    " b='c'",
    "<!DOCTYPE x>",
    "&AMP;",
    "&Lt;",
    "\r",
    "<a:b/>",
    "</a",
];

/// A damaged copy of `text`: truncated, two characters swapped, a run deleted, a BOM added, the
/// declared encoding changed, or markup and entity edge cases inserted.
#[must_use]
pub fn mutate(rng: &mut Rng, text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let at = |rng: &mut Rng| rng.below(chars.len() as u64 + 1) as usize;
    match rng.below(8) {
        0 => chars[..at(rng)].iter().collect(),
        1 if chars.len() > 1 => {
            let (i, j) = (at(rng).min(chars.len() - 1), at(rng).min(chars.len() - 1));
            let mut c = chars.clone();
            c.swap(i, j);
            c.into_iter().collect()
        }
        2 => {
            let i = at(rng);
            let j = (i + rng.below(20) as usize).min(chars.len());
            chars[..i].iter().chain(&chars[j..]).collect()
        }
        3 => format!("\u{feff}{text}"),
        4 => text.replacen(
            "UTF-8",
            rng.pick(&["ISO-8859-1", "UTF-16", "windows-1252", "ascii"]),
            1,
        ),
        _ => {
            let i = at(rng);
            let mut s: String = chars[..i].iter().collect();
            for _ in 0..=rng.below(2) {
                s.push_str(rng.pick(&INSERTS));
            }
            s.extend(&chars[i..]);
            s
        }
    }
}

/// Damaged binary-XML blocks of `text`: cut at fixed places, header bytes flipped.
#[must_use]
pub fn damaged_blocks(block: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for cut in [0, 4, 8, 9, block.len() / 2, block.len().saturating_sub(1)] {
        for flip in [None, Some(4), Some(5), Some(7)] {
            let mut b = block[..cut.min(block.len())].to_vec();
            if let Some(i) = flip
                && i < b.len()
            {
                b[i] ^= 0x5a;
            }
            out.push(b);
        }
    }
    out
}

/// One golden input with its verdict line: `A <tree hash> [<layout hashes>]` or `R`.
pub struct Case {
    pub label: String,
    pub text: String,
}

/// All golden inputs in recording order: the samples, every generated tree written in the
/// `default` and `single` layouts by `write`, mutations of those, and damaged binary blocks.
/// `write(tree, layout)` writes a tree; `unwrap(block)` reads a binary block's text.
pub fn reader_cases(
    samples: &[&str],
    trees: &[Elem],
    rng: &mut Rng,
    write: &dyn Fn(&Elem, &Layout) -> String,
    wrap: &dyn Fn(&str) -> Vec<u8>,
    unwrap: &dyn Fn(&[u8]) -> Option<String>,
) -> Vec<Case> {
    let mut cases: Vec<Case> = samples
        .iter()
        .enumerate()
        .map(|(i, t)| Case {
            label: format!("sample {i}"),
            text: (*t).to_owned(),
        })
        .collect();
    let mut written = Vec::new();
    for (n, tree) in trees.iter().enumerate() {
        for layout in &LAYOUTS[..2] {
            written.push((format!("{n}/{}", layout.name), write(tree, layout)));
        }
    }
    for (label, text) in &written {
        cases.push(Case {
            label: format!("written {label}"),
            text: text.clone(),
        });
        for m in 0..MUTATIONS {
            cases.push(Case {
                label: format!("mutated {label}/{m}"),
                text: mutate(rng, text),
            });
        }
    }
    for (i, text) in samples.iter().enumerate() {
        for m in 0..MUTATIONS {
            cases.push(Case {
                label: format!("mutated sample {i}/{m}"),
                text: mutate(rng, text),
            });
        }
    }
    for (label, text) in written.iter().step_by(15) {
        for (d, block) in damaged_blocks(&wrap(text)).iter().enumerate() {
            if let Some(text) = unwrap(block) {
                cases.push(Case {
                    label: format!("block {label}/{d}"),
                    text,
                });
            }
        }
    }
    cases
}
