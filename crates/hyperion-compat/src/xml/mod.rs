//! XML as older plug-in states, presets and settings files use it: an element tree with ordered
//! attributes, a writer that reproduces the older XML text layout byte for byte, and a reader that
//! accepts exactly the documents older versions accepted.
//!
//! Design: the tree is plain data ([`XmlTag`], [`XmlChild`]); the writer walks the tree with an
//! explicit stack of steps (open, text, close) and a line layout ([`emit`]); the reader is a scanner with an explicit stack of open
//! elements ([`read`]); the character classes come from the XML 1.0 productions ([`chars`]).
//! A strict reader such as `quick-xml` was not used: older versions accepted documents XML 1.0
//! rejects (close tags are not matched, unknown entities stay as text), and those must keep
//! loading.
//!
//! # Writing ([`XmlTag::render`])
//! * Prolog: the XML declaration `<?xml version="1.0" encoding="UTF-8"?>` then a blank line
//!   (multi line) or a space (single line); a custom prolog replaces it, a document type
//!   declaration follows it on its own line.
//! * Attributes are written in their order as ` name="value"`; an element without children
//!   ends in `/>`.
//! * Escaping: printable ASCII is written as it is except `& " < >` (`&amp; &quot; &lt; &gt;`)
//!   and `` ^ ` `` ; every other character, all non-ASCII included, is a decimal character
//!   reference (`&#233;`). Line breaks in text are written raw, in attribute values as references.
//! * Multi line: each child element on its own line, indented two spaces per level, with a line
//!   end after the document. An element that follows a text child stays on the text's line and
//!   starts a new indentation from zero. When the attributes written so far on a line exceed the
//!   wrap length (default 60 bytes), the next one starts a new line under the first attribute.
//!
//! # Reading ([`XmlTag::parse`])
//! * Before the root: whitespace, comments, processing instructions, the `<?xml ...?>` header and
//!   a `<!DOCTYPE ...>` (with nested `<...>`) are skipped; text after the root is not looked at;
//!   the text ends at the first U+0000.
//! * A close tag is not compared with its element's name: `</` through the next `>` closes the
//!   innermost open element.
//! * Names are ASCII XML name characters (letters, digits, `_ - : .`) or non-ASCII letters and
//!   digits from U+00A0 up; whitespace may follow `<`. Attribute values use `"` or `'`, keep
//!   their whitespace, and repeated attributes are all kept in order.
//! * Text that is only whitespace is dropped; `\r\n` and `\r` become `\n`; comments and
//!   processing instructions inside text are removed; a CDATA section becomes its own text node.
//! * References: `&amp; &quot; &apos; &lt; &gt;` (any letter case), `&#N;` (at most 12 digits)
//!   and `&#xN;` (at most 8 hex digits); `&#0;` adds nothing and an invalid code point adds
//!   U+FFFD; any other `&name;` adds `name`, and a `&` with no `;` anywhere after it stays `&`
//!   but leaves the reader starved: it then refuses any further child content.
//! * Elements nest at most [`MAX_DEPTH`] below the root (deeper input is an error instead of a
//!   stack overflow).

pub mod chars;
mod emit;
mod read;

#[cfg(test)]
mod tests;

use core::fmt;

use crate::numtext;

/// Deepest element nesting below the root that the reader accepts.
pub const MAX_DEPTH: usize = 512;

/// The attribute wrap width of older files: once the attributes on a line take more than this
/// many bytes, the next one starts a new line.
pub const ATTRIBUTE_WRAP_1X: i32 = 60;

/// One child of an [`XmlTag`]: a nested element or a text node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XmlChild {
    /// A nested element.
    Tag(XmlTag),
    /// Character data (stored unescaped).
    Text(String),
}

/// An XML element with ordered attributes and ordered children.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct XmlTag {
    tag: String,
    attributes: Vec<(String, String)>,
    children: Vec<XmlChild>,
}

/// How [`XmlTag::render`] lays a document out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlStyle {
    /// Written as it is in place of the XML declaration when not empty.
    pub prolog: String,
    /// The encoding the declaration names; empty names `UTF-8`.
    pub encoding_name: String,
    /// Whether the XML declaration is written (when `prolog` is empty).
    pub declaration: bool,
    /// Attribute bytes on one line after which the next attribute starts a new line (only when
    /// lines are broken).
    pub wrap_after: i32,
    /// Line break; `None` puts the whole document on one line.
    pub line_break: Option<String>,
    /// Document type declaration, written after the XML declaration when not empty.
    pub doctype: String,
}

impl XmlStyle {
    /// The layout of older XML files: an XML declaration naming UTF-8, CRLF line breaks and
    /// attributes wrapped after [`ATTRIBUTE_WRAP_1X`] bytes.
    #[must_use]
    pub fn new() -> Self {
        Self {
            prolog: String::new(),
            encoding_name: String::new(),
            declaration: true,
            wrap_after: ATTRIBUTE_WRAP_1X,
            line_break: Some("\r\n".to_owned()),
            doctype: String::new(),
        }
    }

    /// The same style with the whole document on one line.
    #[must_use]
    pub fn one_line(self) -> Self {
        Self {
            line_break: None,
            ..self
        }
    }

    /// The same style without the XML declaration.
    #[must_use]
    pub fn no_declaration(self) -> Self {
        Self {
            declaration: false,
            ..self
        }
    }
}

impl Default for XmlStyle {
    fn default() -> Self {
        Self::new()
    }
}

/// Why [`XmlTag::parse`] refused a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlError {
    /// What is wrong, in plain words.
    pub message: String,
    /// Byte offset in the input (cut at its first U+0000) where reading stopped.
    pub offset: usize,
}

impl fmt::Display for XmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "XML error at byte {}: {}", self.offset, self.message)
    }
}

impl std::error::Error for XmlError {}

impl XmlTag {
    /// An empty element with this tag name.
    #[must_use]
    pub fn new(tag: impl Into<String>) -> Self {
        Self {
            tag: tag.into(),
            attributes: Vec::new(),
            children: Vec::new(),
        }
    }

    /// The tag name.
    #[must_use]
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// Whether the tag name equals `name` (case-sensitive).
    #[must_use]
    pub fn is_named(&self, name: &str) -> bool {
        self.tag == name
    }

    /// Sets an attribute: an existing one keeps its place and takes the new value, a new one
    /// goes last.
    pub fn put_attr(&mut self, name: &str, value: impl Into<String>) -> &mut Self {
        let value = value.into();
        if let Some((_, slot)) = self.attributes.iter_mut().find(|(n, _)| n == name) {
            *slot = value;
        } else {
            self.attributes.push((name.to_owned(), value));
        }
        self
    }

    /// Sets an attribute to an integer in decimal.
    pub fn put_int_attr(&mut self, name: &str, value: i64) -> &mut Self {
        self.put_attr(name, value.to_string())
    }

    /// The value of the first attribute with this name.
    #[must_use]
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find_map(|(n, v)| (n == name).then_some(v.as_str()))
    }

    /// The attribute's value, or an empty string when it is missing.
    #[must_use]
    pub fn attr_or_empty(&self, name: &str) -> &str {
        self.attribute(name).unwrap_or_default()
    }

    /// The attribute read as a C-style integer, or `default` when it is missing.
    #[must_use]
    pub fn attr_int(&self, name: &str, default: i32) -> i32 {
        self.attribute(name).map_or(default, numtext::leading_i32)
    }

    /// The attribute read as a lenient decimal number, or `default` when it is missing.
    #[must_use]
    pub fn attr_f64(&self, name: &str, default: f64) -> f64 {
        self.attribute(name).map_or(default, numtext::leading_f64)
    }

    /// The attribute as a flag: after leading whitespace, true when it starts with `1`, `t`,
    /// `T`, `y` or `Y`; `default` when it is missing.
    #[must_use]
    pub fn attr_flag(&self, name: &str, default: bool) -> bool {
        let Some(value) = self.attribute(name) else {
            return default;
        };
        let first = value
            .trim_start_matches(numtext::is_whitespace)
            .chars()
            .next();
        matches!(first, Some('1' | 't' | 'T' | 'y' | 'Y'))
    }

    /// Whether an attribute with this name exists.
    #[must_use]
    pub fn has_attr(&self, name: &str) -> bool {
        self.attribute(name).is_some()
    }

    /// Removes the first attribute with this name.
    pub fn drop_attr(&mut self, name: &str) {
        if let Some(index) = self.attributes.iter().position(|(n, _)| n == name) {
            self.attributes.remove(index);
        }
    }

    /// The attributes in order.
    pub fn attributes(&self) -> impl Iterator<Item = (&str, &str)> {
        self.attributes
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
    }

    /// How many attributes there are.
    #[must_use]
    pub fn attr_count(&self) -> usize {
        self.attributes.len()
    }

    /// All children in order.
    #[must_use]
    pub fn children(&self) -> &[XmlChild] {
        &self.children
    }

    /// The child elements in order, text skipped.
    pub fn tags(&self) -> impl Iterator<Item = &XmlTag> {
        self.children.iter().filter_map(|node| match node {
            XmlChild::Tag(e) => Some(e),
            XmlChild::Text(_) => None,
        })
    }

    /// The child elements in order, text skipped, for editing in place.
    pub fn tags_mut(&mut self) -> impl Iterator<Item = &mut XmlTag> {
        self.children.iter_mut().filter_map(|node| match node {
            XmlChild::Tag(e) => Some(e),
            XmlChild::Text(_) => None,
        })
    }

    /// The first child element with this tag name.
    #[must_use]
    pub fn first_tag(&self, tag: &str) -> Option<&XmlTag> {
        self.tags().find(|e| e.tag == tag)
    }

    /// Appends a child element and returns it.
    pub fn push_tag(&mut self, child: XmlTag) -> &mut XmlTag {
        self.children.push(XmlChild::Tag(child));
        match self.children.last_mut() {
            Some(XmlChild::Tag(e)) => e,
            _ => unreachable!("the last child is the element just pushed"),
        }
    }

    /// Appends a text node.
    pub fn push_text(&mut self, text: impl Into<String>) {
        self.children.push(XmlChild::Text(text.into()));
    }

    /// The direct text children joined together.
    #[must_use]
    pub fn text_content(&self) -> String {
        self.children
            .iter()
            .filter_map(|node| match node {
                XmlChild::Text(t) => Some(t.as_str()),
                XmlChild::Tag(_) => None,
            })
            .collect()
    }

    /// This element as a document in `format`.
    #[must_use]
    pub fn render(&self, format: &XmlStyle) -> String {
        let mut out = String::with_capacity(256);
        self.write_to(&mut out, format);
        out
    }

    /// Appends this element as a document in `format` to `out`.
    pub fn write_to(&self, out: &mut String, format: &XmlStyle) {
        emit::document(self, out, format);
    }

    /// Reads a document and returns its root element.
    ///
    /// # Errors
    /// [`XmlError`] when the document is empty or not readable (see the module docs for what is
    /// tolerated).
    pub fn parse(text: &str) -> Result<XmlTag, XmlError> {
        read::document(text)
    }
}
