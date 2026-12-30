//! JSON as `.hyperion` projects and older settings files use it: a lenient reader and a writer that
//! reproduces the older project JSON layout byte for byte.
//!
//! Design: the reader is an iterative scanner with an explicit stack of open containers
//! ([`read`]); the writer is a small emitter driven by a layout policy derived from
//! [`JsonLayout`] ([`emit`]). Both are written from RFC 8259 plus the deviations of older versions
//! below.
//!
//! # Reading ([`parse`], [`parse_value`])
//! RFC 8259 JSON is accepted, plus what older files may contain:
//! * [`parse`] needs an object or an array at the top (empty or blank text gives [`Datum::Nil`]);
//!   [`parse_value`] takes any value. Text after the first complete value is not looked at, and
//!   the text ends at the first U+0000.
//! * Strings may also be quoted with `'`. Escapes: `\b \f \n \r \t`, `\a` (U+0007) and `\uXXXX`
//!   (a high surrogate must be followed by a low one; unpaired surrogates and `\u0000` are
//!   errors); a backslash before any other character just keeps that character (`\q` is `q`).
//! * A comma may follow the last element of an array or object. A repeated member name keeps its
//!   first position and takes the last value. Member names must be non-empty and double-quoted.
//! * `true`, `false` and `null` are matched as prefixes (`truex` reads `true`).
//! * Numbers: whitespace may sit between `-` and the digits. An integer literal is read as a
//!   32-bit [`Datum::Int`] while its magnitude is below 2^31 and as a wrapping 64-bit
//!   [`Datum::Long`] otherwise (so `-2147483648` is a `Long`). Digits followed by `.`, `e` or
//!   `E` make a [`Datum::Double`] read by [`crate::numtext::scan_f64`] from the first
//!   digit. Integer digits must be followed by whitespace, `,`, `]`, `}` or the end of the text.
//! * Containers nest at most [`MAX_DEPTH`] deep (deeper input is an error instead of a stack
//!   overflow); a `-` without a digit after it is an error.
//!
//! # Writing ([`to_string`], [`write_to`])
//! The older project JSON layout ([`JsonLayout::project`]): CRLF line ends, two spaces per
//! nesting level, `"name": value`, one member or element per line; an empty array is `[]` and an
//! empty object is `{`, a line end, the closing indentation and `}`. Strings escape `"` `\` and
//! the control characters (`\b \f \t \r \n`, otherwise `\u00xx`), except U+0000, which is left out
//! because no reader takes it back; everything else stays raw UTF-8
//! ([`Charset::AsciiEscaped`] escapes all non-ASCII as UTF-16 `\uxxxx`). Doubles go through
//! [`crate::number::spell_f64`]; non-finite doubles and [`Datum::Nil`] are `null`.

mod emit;
mod read;

#[cfg(test)]
mod tests;

use core::fmt;
use std::io;

use crate::var::Datum;

/// Deepest nesting of arrays and objects the reader accepts.
pub const MAX_DEPTH: usize = 256;

/// Why a JSON text was refused, with the place (1-based line and column, in characters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError {
    /// What is wrong, in plain words.
    pub message: String,
    /// 1-based line.
    pub line: usize,
    /// 1-based column, counted in characters.
    pub column: usize,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JSON error at line {}, column {}: {}",
            self.line, self.column, self.message
        )
    }
}

impl std::error::Error for JsonError {}

/// Reads a document whose top level is an object or an array; empty text gives [`Datum::Nil`].
///
/// # Errors
/// [`JsonError`] when the text is not valid for the reader (see the module docs).
pub fn parse(text: &str) -> Result<Datum, JsonError> {
    read::document(text)
}

/// Reads any single JSON value, for example a bare number or string.
///
/// # Errors
/// [`JsonError`] when no valid value starts the text.
pub fn parse_value(text: &str) -> Result<Datum, JsonError> {
    read::single_value(text)
}

/// How written JSON is broken into lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// No spaces and no line breaks.
    Packed,
    /// All on one line, with a space after each `,` and `:`.
    OneLine,
    /// One member or element per line, two more spaces per nesting level.
    Indented,
}

/// Which characters are written as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charset {
    /// Everything outside the escaped controls stays raw UTF-8 (how projects are written).
    Utf8,
    /// Everything outside ASCII becomes `\uxxxx` escapes of its UTF-16 units (RFC 8259 section 7).
    AsciiEscaped,
}

/// Writer settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonLayout {
    /// How lines are broken.
    pub shape: Shape,
    /// Most digits written after the decimal point of a double (`<= 0`: as many as it needs).
    pub max_places: i32,
    /// Which characters stay raw.
    pub charset: Charset,
    /// Line break of [`Shape::Indented`].
    pub line_break: &'static str,
}

/// Places of the general settings layout ([`JsonLayout::default`]). Older settings files do not
/// show the limit, as their doubles are short; it only caps long fractions.
const SETTINGS_PLACES: i32 = 15;
/// Places in `.hyperion` project files: older projects hold doubles with up to 17 digits after
/// the point (enough for every double to read back exactly, IEEE 754-2008 section 5.12.2).
const PROJECT_PLACES: i32 = 17;

impl Default for JsonLayout {
    /// Indented with CRLF breaks and raw UTF-8, as older settings and project files are laid out,
    /// with at most [`SETTINGS_PLACES`] places.
    fn default() -> Self {
        Self {
            shape: Shape::Indented,
            max_places: SETTINGS_PLACES,
            charset: Charset::Utf8,
            line_break: "\r\n",
        }
    }
}

impl JsonLayout {
    /// The layout of `.hyperion` project files: the default with [`PROJECT_PLACES`] places.
    #[must_use]
    pub fn project() -> Self {
        Self {
            max_places: PROJECT_PLACES,
            ..Self::default()
        }
    }

    /// One line with at most `max_places` places per double.
    #[must_use]
    pub fn one_line(max_places: i32) -> Self {
        Self {
            shape: Shape::OneLine,
            max_places,
            ..Self::default()
        }
    }
}

/// Writes `value` to `out`. Wrap file handles in a `BufWriter`.
///
/// # Errors
/// Any I/O error of `out`.
pub fn write_to<W: io::Write>(out: &mut W, value: &Datum, options: &JsonLayout) -> io::Result<()> {
    emit::Emitter::new(out, options).value(value, 0)
}

/// Writes `value` into a new `String`.
#[must_use]
pub fn to_string(value: &Datum, options: &JsonLayout) -> String {
    let mut bytes = Vec::with_capacity(1024);
    // A Vec sink never fails.
    let _ = write_to(&mut bytes, value, options);
    // Only ASCII escapes and slices of valid `&str` text are written.
    String::from_utf8(bytes).unwrap_or_default()
}
