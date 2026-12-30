//! The JSON writer: an emitter whose line breaks, gaps and indentation come from a layout policy.

use std::io::{self, Write};

use super::{Charset, JsonLayout, Shape};
use crate::number::spell_f64;
use crate::var::Datum;

/// Spaces per nesting level in multi-line output.
const LEVEL_WIDTH: usize = 2;

/// Where the layout puts breaks and gaps.
struct Policy {
    /// Line end after `{`, between members and before the closer; `None` keeps one line.
    line_end: Option<&'static [u8]>,
    /// Written after `,` when there is no line end.
    after_comma: &'static [u8],
    /// Written after `:`.
    after_colon: &'static [u8],
}

impl Policy {
    fn of(options: &JsonLayout) -> Self {
        match options.shape {
            Shape::Packed => Self {
                line_end: None,
                after_comma: b"",
                after_colon: b"",
            },
            Shape::OneLine => Self {
                line_end: None,
                after_comma: b" ",
                after_colon: b" ",
            },
            Shape::Indented => Self {
                line_end: Some(options.line_break.as_bytes()),
                after_comma: b"",
                after_colon: b" ",
            },
        }
    }
}

/// One entry of a container being written.
enum Entry<'v> {
    Element(&'v Datum),
    Member(&'v str, &'v Datum),
}

pub(super) struct Emitter<'o, W: Write> {
    out: &'o mut W,
    policy: Policy,
    ascii_only: bool,
    decimals: i32,
}

impl<'o, W: Write> Emitter<'o, W> {
    pub(super) fn new(out: &'o mut W, options: &JsonLayout) -> Self {
        Self {
            out,
            policy: Policy::of(options),
            ascii_only: options.charset == Charset::AsciiEscaped,
            decimals: options.max_places,
        }
    }

    /// Writes `value` as if it sat `level` containers deep.
    pub(super) fn value(&mut self, value: &Datum, level: usize) -> io::Result<()> {
        match value {
            Datum::Nil => self.out.write_all(b"null"),
            Datum::Unset => self.out.write_all(b"undefined"),
            Datum::Bool(true) => self.out.write_all(b"true"),
            Datum::Bool(false) => self.out.write_all(b"false"),
            Datum::Int(n) => write!(self.out, "{n}"),
            Datum::Long(n) => write!(self.out, "{n}"),
            Datum::Double(d) if d.is_finite() => {
                self.out.write_all(spell_f64(*d, self.decimals).as_bytes())
            }
            Datum::Double(_) => self.out.write_all(b"null"),
            Datum::String(text) => self.quoted(text),
            Datum::Array(items) => {
                // An empty array stays on one line.
                let entries = items.iter().map(Entry::Element);
                self.container(b'[', b']', entries, items.len(), items.is_empty(), level)
            }
            Datum::Object(members) => {
                // An empty object still breaks the line after `{` in multi-line output.
                let entries = members.iter().map(|(name, v)| Entry::Member(name, v));
                self.container(b'{', b'}', entries, members.len(), false, level)
            }
        }
    }

    fn container<'v>(
        &mut self,
        opener: u8,
        closer: u8,
        entries: impl Iterator<Item = Entry<'v>>,
        count: usize,
        compact: bool,
        level: usize,
    ) -> io::Result<()> {
        self.out.write_all(&[opener])?;
        let line_end = self.policy.line_end.filter(|_| !compact);
        if let Some(end) = line_end {
            self.out.write_all(end)?;
        }
        for (index, entry) in entries.enumerate() {
            if line_end.is_some() {
                self.indent(level + 1)?;
            }
            match entry {
                Entry::Element(item) => self.value(item, level + 1)?,
                Entry::Member(name, item) => {
                    self.quoted(name)?;
                    self.out.write_all(b":")?;
                    self.out.write_all(self.policy.after_colon)?;
                    self.value(item, level + 1)?;
                }
            }
            let last = index + 1 == count;
            if !last {
                self.out.write_all(b",")?;
            }
            match line_end {
                Some(end) => self.out.write_all(end)?,
                None if !last => self.out.write_all(self.policy.after_comma)?,
                None => {}
            }
        }
        if line_end.is_some() {
            self.indent(level)?;
        }
        self.out.write_all(&[closer])
    }

    fn indent(&mut self, level: usize) -> io::Result<()> {
        const BLANKS: [u8; 64] = [b' '; 64];
        let mut left = level * LEVEL_WIDTH;
        while left > 0 {
            let run = left.min(BLANKS.len());
            self.out.write_all(&BLANKS[..run])?;
            left -= run;
        }
        Ok(())
    }

    /// A string in double quotes; plain runs are copied as they are.
    ///
    /// U+0000 is left out: the reader refuses it, so one in a name (from a MIDI file, say) would
    /// make the whole document unreadable.
    fn quoted(&mut self, text: &str) -> io::Result<()> {
        self.out.write_all(b"\"")?;
        let mut copied = 0;
        for (offset, c) in text.char_indices() {
            let needs_escape =
                c < ' ' || c == '"' || c == '\\' || (self.ascii_only && !c.is_ascii());
            if !needs_escape {
                continue;
            }
            self.out.write_all(&text.as_bytes()[copied..offset])?;
            copied = offset + c.len_utf8();
            if c == '\0' {
                continue;
            }
            let short: &[u8] = match c {
                '"' => b"\\\"",
                '\\' => b"\\\\",
                '\n' => b"\\n",
                '\r' => b"\\r",
                '\t' => b"\\t",
                '\u{8}' => b"\\b",
                '\u{c}' => b"\\f",
                _ => b"",
            };
            if short.is_empty() {
                let mut units = [0_u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    write!(self.out, "\\u{unit:04x}")?;
                }
            } else {
                self.out.write_all(short)?;
            }
        }
        self.out.write_all(&text.as_bytes()[copied..])?;
        self.out.write_all(b"\"")
    }
}
