//! The JSON reader: a byte scanner plus an explicit stack of open containers, so nesting depth
//! costs heap, not call stack.

use super::{JsonError, MAX_DEPTH};
use crate::numtext::{is_whitespace_byte, scan_f64};
use crate::var::{Datum, Object};

/// What went wrong; each has its own message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Problem {
    TopLevelNotContainer,
    MissingValue,
    BadNumber,
    UnterminatedString,
    BadHexEscape,
    UnpairedSurrogate,
    NulInString,
    MissingName,
    EmptyName,
    MissingColon,
    ObjectContinuation,
    ArrayContinuation,
    UnterminatedObject,
    UnterminatedArray,
    TooDeep,
}

impl Problem {
    fn message(self) -> &'static str {
        match self {
            Self::TopLevelNotContainer => "the document must be an object or an array",
            Self::MissingValue => "a value is missing here",
            Self::BadNumber => "this number is not well formed",
            Self::UnterminatedString => "the string has no closing quote",
            Self::BadHexEscape => "\\u must be followed by four hex digits",
            Self::UnpairedSurrogate => "a UTF-16 surrogate escape is not paired",
            Self::NulInString => "a string may not contain U+0000",
            Self::MissingName => "an object member must start with a double-quoted name",
            Self::EmptyName => "an object member name may not be empty",
            Self::MissingColon => "a ':' must follow the member name",
            Self::ObjectContinuation => "expected ',' or the end of the object",
            Self::ArrayContinuation => "expected ',' or the end of the array",
            Self::UnterminatedObject => "the object is not closed",
            Self::UnterminatedArray => "the array is not closed",
            Self::TooDeep => "arrays and objects are nested too deeply",
        }
    }
}

/// A container that has been opened and not closed yet.
enum Open {
    /// An array with the elements read so far; `at` is its `[`.
    List { items: Vec<Datum>, at: usize },
    /// An object with the members read so far and the name waiting for its value.
    Record {
        members: Object,
        name: String,
        at: usize,
    },
}

/// How a value starts.
enum Start {
    /// A complete scalar.
    Done(Datum),
    /// A `[` at this offset.
    List(usize),
    /// A `{` at this offset.
    Record(usize),
}

type Step<T> = Result<T, (Problem, usize)>;

struct Scanner<'t> {
    text: &'t str,
    at: usize,
}

/// Top-level reading for [`super::parse`].
pub(super) fn document(text: &str) -> Result<Datum, JsonError> {
    let mut scanner = Scanner::new(text);
    scanner.skip_blank();
    let result = match scanner.byte() {
        None => Ok(Datum::Nil),
        Some(b'{' | b'[') => scanner.value(),
        Some(_) => Err((Problem::TopLevelNotContainer, scanner.at)),
    };
    result.map_err(|(problem, at)| locate(scanner.text, problem, at))
}

/// Top-level reading for [`super::parse_value`].
pub(super) fn single_value(text: &str) -> Result<Datum, JsonError> {
    let mut scanner = Scanner::new(text);
    scanner
        .value()
        .map_err(|(problem, at)| locate(scanner.text, problem, at))
}

/// Turns a byte offset into a 1-based line and character column.
fn locate(text: &str, problem: Problem, offset: usize) -> JsonError {
    let mut end = offset.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let before = &text[..end];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    JsonError {
        message: problem.message().to_owned(),
        line: 1 + before.matches('\n').count(),
        column: 1 + before[line_start..].chars().count(),
    }
}

impl<'t> Scanner<'t> {
    fn new(text: &'t str) -> Self {
        // Older versions handed the reader a C string: nothing after a U+0000 exists.
        let text = text.find('\0').map_or(text, |nul| &text[..nul]);
        Self { text, at: 0 }
    }

    fn byte(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn skip_blank(&mut self) {
        while self.byte().is_some_and(is_whitespace_byte) {
            self.at += 1;
        }
    }

    /// Skips whitespace, then consumes `wanted` when it comes next.
    fn eat(&mut self, wanted: u8) -> bool {
        self.skip_blank();
        let found = self.byte() == Some(wanted);
        if found {
            self.at += 1;
        }
        found
    }

    /// Reads one complete value, containers included.
    fn value(&mut self) -> Step<Datum> {
        let mut open: Vec<Open> = Vec::new();
        loop {
            let mut finished = match self.start()? {
                Start::Done(value) => Some(value),
                Start::List(at) => {
                    Self::push(
                        &mut open,
                        at,
                        Open::List {
                            items: Vec::new(),
                            at,
                        },
                    )?;
                    self.after_list_separator(&mut open)?
                }
                Start::Record(at) => {
                    let record = Open::Record {
                        members: Object::new(),
                        name: String::new(),
                        at,
                    };
                    Self::push(&mut open, at, record)?;
                    self.after_record_separator(&mut open)?
                }
            };
            // Hand finished values to their parents until one needs another value.
            while let Some(value) = finished.take() {
                let Some(parent) = open.last_mut() else {
                    return Ok(value);
                };
                finished = match parent {
                    Open::List { items, .. } => {
                        items.push(value);
                        if self.eat(b',') {
                            self.after_list_separator(&mut open)?
                        } else if self.eat(b']') {
                            Some(Self::close(&mut open))
                        } else {
                            return Err((Problem::ArrayContinuation, self.at));
                        }
                    }
                    Open::Record { members, name, .. } => {
                        members.set(core::mem::take(name), value);
                        if self.eat(b',') {
                            self.after_record_separator(&mut open)?
                        } else if self.eat(b'}') {
                            Some(Self::close(&mut open))
                        } else {
                            return Err((Problem::ObjectContinuation, self.at));
                        }
                    }
                };
            }
        }
    }

    fn push(open: &mut Vec<Open>, at: usize, container: Open) -> Step<()> {
        if open.len() >= MAX_DEPTH {
            return Err((Problem::TooDeep, at + 1));
        }
        open.push(container);
        Ok(())
    }

    /// Pops the innermost container as a finished value.
    fn close(open: &mut Vec<Open>) -> Datum {
        match open.pop() {
            Some(Open::List { items, .. }) => Datum::Array(items),
            Some(Open::Record { members, .. }) => Datum::Object(members),
            None => Datum::Nil,
        }
    }

    /// After `[` or a `,` in an array: the array may close here (a trailing comma is fine);
    /// `None` means an element follows.
    fn after_list_separator(&mut self, open: &mut Vec<Open>) -> Step<Option<Datum>> {
        if self.eat(b']') {
            return Ok(Some(Self::close(open)));
        }
        if self.byte().is_none() {
            let at = match open.last() {
                Some(Open::List { at, .. }) => *at + 1,
                _ => self.at,
            };
            return Err((Problem::UnterminatedArray, at));
        }
        Ok(None)
    }

    /// After `{` or a `,` in an object: either the object closes or a `"name":` follows, which
    /// is stored on the open record; `None` means its value follows.
    fn after_record_separator(&mut self, open: &mut Vec<Open>) -> Step<Option<Datum>> {
        self.skip_blank();
        let here = self.at;
        match self.byte() {
            Some(b'}') => {
                self.at += 1;
                return Ok(Some(Self::close(open)));
            }
            Some(b'"') => self.at += 1,
            Some(_) => return Err((Problem::MissingName, here)),
            None => {
                let at = match open.last() {
                    Some(Open::Record { at, .. }) => *at + 1,
                    _ => here,
                };
                return Err((Problem::UnterminatedObject, at));
            }
        }
        let name_at = self.at;
        let name = self.string(b'"')?;
        if name.is_empty() {
            return Err((Problem::EmptyName, name_at));
        }
        if !self.eat(b':') {
            return Err((Problem::MissingColon, self.at));
        }
        if let Some(Open::Record { name: waiting, .. }) = open.last_mut() {
            *waiting = name;
        }
        Ok(None)
    }

    /// The beginning of a value: a scalar is read whole, a container only opened.
    fn start(&mut self) -> Step<Start> {
        self.skip_blank();
        let at = self.at;
        let rest = &self.text[at..];
        for (word, value) in [
            ("true", Datum::Bool(true)),
            ("false", Datum::Bool(false)),
            ("null", Datum::Nil),
        ] {
            if rest.starts_with(word) {
                self.at += word.len();
                return Ok(Start::Done(value));
            }
        }
        let Some(lead) = self.byte() else {
            return Err((Problem::MissingValue, at));
        };
        self.at += 1;
        match lead {
            b'[' => Ok(Start::List(at)),
            b'{' => Ok(Start::Record(at)),
            b'"' | b'\'' => self.string(lead).map(|s| Start::Done(Datum::String(s))),
            b'-' => {
                self.skip_blank();
                self.number(true).map(Start::Done)
            }
            b'0'..=b'9' => {
                self.at = at;
                self.number(false).map(Start::Done)
            }
            _ => Err((Problem::MissingValue, at)),
        }
    }

    /// Digits at the cursor, negated when `negative`.
    fn number(&mut self, negative: bool) -> Step<Datum> {
        let digits = self.at;
        let bytes = self.text.as_bytes();
        let mut end = digits;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == digits {
            return Err((Problem::BadNumber, digits));
        }
        match bytes.get(end) {
            Some(b'.' | b'e' | b'E') => {
                let (magnitude, after) = scan_f64(self.text, digits);
                self.at = after;
                return Ok(Datum::Double(if negative { -magnitude } else { magnitude }));
            }
            Some(&next) if !(is_whitespace_byte(next) || matches!(next, b',' | b']' | b'}')) => {
                return Err((Problem::BadNumber, end));
            }
            _ => {}
        }
        self.at = end;
        let magnitude = bytes[digits..end].iter().fold(0_i64, |total, digit| {
            total.wrapping_mul(10).wrapping_add(i64::from(digit - b'0'))
        });
        let signed = if negative {
            magnitude.wrapping_neg()
        } else {
            magnitude
        };
        Ok(match i32::try_from(signed) {
            Ok(small) if (0..1_i64 << 31).contains(&magnitude) => Datum::Int(small),
            _ => Datum::Long(signed),
        })
    }

    /// A string body after its opening `quote`, through the closing one.
    fn string(&mut self, quote: u8) -> Step<String> {
        let mut text = String::new();
        loop {
            let rest = &self.text.as_bytes()[self.at..];
            let Some(stop) = rest.iter().position(|&b| b == quote || b == b'\\') else {
                return Err((Problem::UnterminatedString, self.text.len()));
            };
            text.push_str(&self.text[self.at..self.at + stop]);
            self.at += stop + 1;
            if rest[stop] == quote {
                return Ok(text);
            }
            let Some(escaped) = self.text[self.at..].chars().next() else {
                return Err((Problem::UnterminatedString, self.at));
            };
            self.at += escaped.len_utf8();
            let decoded = match escaped {
                'u' => self.unicode_escape()?,
                'a' => '\u{7}',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                kept => kept,
            };
            if decoded == '\0' {
                return Err((Problem::NulInString, self.at));
            }
            text.push(decoded);
        }
    }

    /// The `XXXX` after `\u`, plus a following `\uXXXX` low surrogate when the first is high.
    fn unicode_escape(&mut self) -> Step<char> {
        let escape_at = self.at - 2;
        let unit = self.hex_unit()?;
        if let Some(c) = char::from_u32(unit) {
            return Ok(c);
        }
        if unit >= 0xdc00 {
            return Err((Problem::UnpairedSurrogate, escape_at));
        }
        let low_at = self.at;
        if !self.text[low_at..].starts_with("\\u") {
            return Err((Problem::UnpairedSurrogate, low_at));
        }
        self.at += 2;
        let low = self.hex_unit()?;
        if !(0xdc00..=0xdfff).contains(&low) {
            return Err((Problem::UnpairedSurrogate, low_at));
        }
        let scalar = 0x1_0000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
        char::from_u32(scalar).ok_or((Problem::UnpairedSurrogate, escape_at))
    }

    /// Four hex digits as one UTF-16 unit.
    fn hex_unit(&mut self) -> Step<u32> {
        let mut unit = 0;
        for _ in 0..4 {
            let digit = self
                .byte()
                .and_then(|b| char::from(b).to_digit(16))
                .ok_or((Problem::BadHexEscape, self.at))?;
            unit = unit << 4 | digit;
            self.at += 1;
        }
        Ok(unit)
    }
}
