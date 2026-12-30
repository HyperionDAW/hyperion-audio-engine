//! The XML reader.
//!
//! Written from XML 1.0 (W3C REC, fifth edition): the document grammar (section 2.1), comments
//! and processing instructions (2.5, 2.6), CDATA sections (2.7), line-end handling (2.11),
//! start and end tags (3.1) and references (4.1). Where older files rely on looser rules, the
//! looser rule is the one read here; each is listed in the module docs of [`super`] and pinned
//! by the tests in `xml/tests.rs` and `tests/xml_golden.rs`.
//!
//! The scanner [`Scan`] turns the text after the root's start tag into [`Piece`]s; [`build`]
//! keeps the open elements on a heap stack, so a deep document costs memory, not call stack.

use super::chars::is_1x_name_char;
use super::{MAX_DEPTH, XmlChild, XmlError, XmlTag};
use crate::numtext::{is_whitespace, is_whitespace_byte};

/// Why a document was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Empty,
    NoRoot,
    OpenDeclaration,
    OpenDoctype,
    NoName,
    NotAnAttribute,
    NoEquals,
    NoQuote,
    OpenValue,
    OpenElement,
    OpenCdata,
    OpenComment,
    OpenInstruction,
    CutReference,
    Nesting,
    Stuck,
}

impl Refusal {
    fn text(self) -> &'static str {
        match self {
            Self::Empty => "the document is empty",
            Self::NoRoot => "the document has no root element",
            Self::OpenDeclaration => "the XML declaration is not closed",
            Self::OpenDoctype => "the DOCTYPE declaration is not closed",
            Self::NoName => "an element has no name",
            Self::NotAnAttribute => "a tag holds something that is not an attribute",
            Self::NoEquals => "an attribute name is not followed by '='",
            Self::NoQuote => "an attribute value is not quoted",
            Self::OpenValue => "an attribute value is not closed",
            Self::OpenElement => "the document ends inside an element",
            Self::OpenCdata => "a CDATA section is not closed",
            Self::OpenComment => "a comment is not closed",
            Self::OpenInstruction => "a processing instruction is not closed",
            Self::CutReference => "the document ends inside a character reference",
            Self::Nesting => "elements are nested too deeply",
            Self::Stuck => "the reader could not move on",
        }
    }
}

type Outcome<T> = Result<T, XmlError>;

/// What follows the name and attributes of a start tag.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Body {
    /// `/>`: an empty-element tag.
    None,
    /// `>`: content and an end tag follow.
    Content,
}

/// One unit of element content.
enum Piece {
    /// An end tag (its name is not read).
    EndTag,
    /// A start tag or an empty-element tag.
    Element(XmlTag, Body),
    /// A CDATA section, kept as its own text node.
    Cdata(String),
    /// Character data; `None` when it was only whitespace.
    Text(Option<String>),
}

/// A position in the text.
struct Scan<'t> {
    src: &'t str,
    pos: usize,
    /// Set for good once the text ran out while skipping markup, or after a `&` that no `;`
    /// follows; from then on no more element content is read.
    exhausted: bool,
    /// Set once a search found no `;` in the rest of the text, so that it is not repeated for
    /// every further `&`.
    no_semicolon: bool,
}

/// Reads a whole document; see the module docs of [`super`].
pub(super) fn document(text: &str) -> Outcome<XmlTag> {
    // The text ends at its first U+0000, as for a C string.
    let src = text.split('\0').next().unwrap_or_default();
    let mut scan = Scan {
        src,
        pos: 0,
        exhausted: false,
        no_semicolon: false,
    };
    if src.is_empty() {
        return Err(scan.refuse(Refusal::Empty));
    }
    scan.prolog()?;
    scan.skip_markup();
    if scan.exhausted || !scan.ahead("<") {
        return Err(scan.refuse(Refusal::NoRoot));
    }
    scan.pos += 1;
    match scan.start_tag()? {
        (root, Body::None) => Ok(root),
        (root, Body::Content) => build(&mut scan, root),
    }
}

/// Reads the content of `root` and everything nested in it, through the end tag of `root`.
fn build(scan: &mut Scan<'_>, root: XmlTag) -> Outcome<XmlTag> {
    let mut stack = vec![root];
    loop {
        let mark = scan.pos;
        let piece = scan.piece(stack.len() <= MAX_DEPTH)?;
        let Some(parent) = stack.last_mut() else {
            return Err(scan.refuse(Refusal::Stuck));
        };
        match piece {
            Piece::EndTag => {
                let finished = stack.pop().unwrap_or_default();
                match stack.last_mut() {
                    Some(parent) => parent.children.push(XmlChild::Tag(finished)),
                    None => return Ok(finished),
                }
                // An end tag always counts as progress, even one without `>`.
                continue;
            }
            Piece::Element(element, Body::Content) => stack.push(element),
            Piece::Element(element, Body::None) => parent.children.push(XmlChild::Tag(element)),
            Piece::Cdata(data) => parent.children.push(XmlChild::Text(data)),
            Piece::Text(Some(data)) => parent.children.push(XmlChild::Text(data)),
            Piece::Text(None) => {}
        }
        if scan.pos == mark {
            return Err(scan.refuse(Refusal::Stuck));
        }
    }
}

impl<'t> Scan<'t> {
    fn refuse(&self, why: Refusal) -> XmlError {
        XmlError {
            message: why.text().to_owned(),
            offset: self.pos.min(self.src.len()),
        }
    }

    fn rest(&self) -> &'t str {
        &self.src[self.pos..]
    }

    fn ahead(&self, prefix: &str) -> bool {
        self.rest().starts_with(prefix)
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    /// Jumps past the first `closer` found `from` bytes ahead; `false` (and no move) when the
    /// text has none.
    fn jump_past(&mut self, from: usize, closer: &str) -> bool {
        let found = self.src[self.pos + from..].find(closer);
        if let Some(offset) = found {
            self.pos += from + offset + closer.len();
        }
        found.is_some()
    }

    /// Skips white space, comments and processing instructions. Running out of text, or into a
    /// comment or instruction that never closes, exhausts the scan.
    fn skip_markup(&mut self) {
        loop {
            let blank = self
                .rest()
                .bytes()
                .take_while(|&b| is_whitespace_byte(b))
                .count();
            self.pos += blank;
            let closed = if self.peek().is_none() {
                false
            } else if self.ahead("<!--") {
                self.jump_past(4, "-->")
            } else if self.ahead("<?") {
                self.jump_past(2, "?>")
            } else {
                return;
            };
            if !closed {
                self.exhausted = true;
                return;
            }
        }
    }

    /// Everything before the root: markup to skip, an XML declaration and a DOCTYPE.
    fn prolog(&mut self) -> Outcome<()> {
        self.skip_markup();
        // A closed declaration was skipped above as a processing instruction.
        if self.ahead("<?xml") {
            if !self.jump_past(0, "?>") {
                return Err(self.refuse(Refusal::OpenDeclaration));
            }
            self.skip_markup();
        }
        if self.ahead("<!DOCTYPE") {
            // The declaration ends at the `>` that balances its `<`, so an internal subset
            // with its own markup declarations (XML 1.0 section 2.8) is skipped whole.
            let mut balance = 0_i64;
            let length = self.rest().bytes().position(|b| {
                balance += match b {
                    b'<' => 1,
                    b'>' => -1,
                    _ => 0,
                };
                balance == 0
            });
            match length {
                Some(last) => self.pos += last + 1,
                None => {
                    self.pos = self.src.len();
                    return Err(self.refuse(Refusal::OpenDoctype));
                }
            }
        }
        Ok(())
    }

    /// The next unit of element content. `room` says whether another element may open.
    fn piece(&mut self, room: bool) -> Outcome<Piece> {
        let mark = self.pos;
        self.skip_markup();
        if self.exhausted {
            return Err(self.refuse(Refusal::OpenElement));
        }
        if !self.ahead("<") {
            // Character data starts where the skipped white space started.
            self.pos = mark;
            return self.character_data().map(Piece::Text);
        }
        if self.ahead("</") {
            if let Some(close) = self.rest().find('>') {
                self.pos += close + 1;
            }
            return Ok(Piece::EndTag);
        }
        if self.ahead("<![CDATA[") {
            self.pos += "<![CDATA[".len();
            let Some(length) = self.rest().find("]]>") else {
                return Err(self.refuse(Refusal::OpenCdata));
            };
            let data = self.rest()[..length].to_owned();
            self.pos += length + "]]>".len();
            return Ok(Piece::Cdata(data));
        }
        if !room {
            return Err(self.refuse(Refusal::Nesting));
        }
        self.pos += 1;
        let (element, body) = self.start_tag()?;
        Ok(Piece::Element(element, body))
    }

    /// The longest run of name characters at the cursor (possibly empty).
    fn name(&mut self) -> String {
        let rest = self.rest();
        let length = rest
            .char_indices()
            .find(|&(_, c)| !is_1x_name_char(c))
            .map_or(rest.len(), |(at, _)| at);
        self.pos += length;
        rest[..length].to_owned()
    }

    /// A start tag after its `<`: the name (markup may sit before it), then attributes.
    fn start_tag(&mut self) -> Outcome<(XmlTag, Body)> {
        let mut name = self.name();
        if name.is_empty() {
            self.skip_markup();
            name = self.name();
        }
        if name.is_empty() {
            return Err(self.refuse(Refusal::NoName));
        }
        let mut element = XmlTag::new(name);
        loop {
            self.skip_markup();
            if self.ahead("/>") {
                self.pos += 2;
                return Ok((element, Body::None));
            }
            if self.ahead(">") {
                self.pos += 1;
                return Ok((element, Body::Content));
            }
            let attribute = self.name();
            if attribute.is_empty() {
                return Err(self.refuse(Refusal::NotAnAttribute));
            }
            self.skip_markup();
            if !self.ahead("=") {
                return Err(self.refuse(Refusal::NoEquals));
            }
            self.pos += 1;
            self.skip_markup();
            let quote = match self.peek() {
                Some(mark @ (b'"' | b'\'')) => mark,
                _ => return Err(self.refuse(Refusal::NoQuote)),
            };
            self.pos += 1;
            let value = self.attribute_value(quote)?;
            element.attributes.push((attribute, value));
        }
    }

    /// An attribute value after its opening quote, through the closing quote. White space is
    /// kept as written; references are expanded.
    fn attribute_value(&mut self, quote: u8) -> Outcome<String> {
        let mut value = String::new();
        loop {
            let rest = self.rest();
            let Some(stop) = rest.bytes().position(|b| b == quote || b == b'&') else {
                self.pos = self.src.len();
                return Err(self.refuse(Refusal::OpenValue));
            };
            value.push_str(&rest[..stop]);
            self.pos += stop;
            if self.peek() == Some(quote) {
                self.pos += 1;
                return Ok(value);
            }
            self.reference(&mut value)?;
        }
    }

    /// Character data up to the next tag, with comments and processing instructions taken out
    /// and each run's line ends normalised to `\n` (XML 1.0 section 2.11). `None` when it holds
    /// only white space.
    fn character_data(&mut self) -> Outcome<Option<String>> {
        let mut data = String::new();
        let mut blank = true;
        loop {
            if self.ahead("<!--") {
                if !self.jump_past(4, "-->") {
                    return Err(self.refuse(Refusal::OpenComment));
                }
            } else if self.ahead("<?") {
                if !self.jump_past(2, "?>") {
                    return Err(self.refuse(Refusal::OpenInstruction));
                }
            } else if self.ahead("<") {
                return Ok((!blank).then_some(data));
            } else if self.ahead("&") {
                let from = data.len();
                self.reference(&mut data)?;
                blank &= data[from..].chars().all(is_whitespace);
            } else if self.peek().is_none() {
                return Err(self.refuse(Refusal::OpenElement));
            } else {
                let rest = self.rest();
                let run = &rest[..rest.find(['<', '&']).unwrap_or(rest.len())];
                self.pos += run.len();
                blank &= run.chars().all(is_whitespace);
                let mut chars = run.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\r' {
                        chars.next_if_eq(&'\n');
                        data.push('\n');
                    } else {
                        data.push(c);
                    }
                }
            }
        }
    }

    /// Expands the reference that starts at the `&` under the cursor into `out`.
    fn reference(&mut self, out: &mut String) -> Outcome<()> {
        self.pos += 1;
        let rest = self.rest().as_bytes();
        // The five predefined entities (XML 1.0 section 4.6), matched in any letter case.
        let semicolon = rest.iter().take(5).position(|&b| b == b';');
        if let Some(found) = semicolon.and_then(|end| predefined(&rest[..end]).map(|c| (end, c))) {
            self.pos += found.0 + 1;
            out.push(found.1);
            return Ok(());
        }
        if rest.first() == Some(&b'#') {
            self.pos += 1;
            let code = match self.peek() {
                Some(b'x' | b'X') => {
                    self.pos += 1;
                    self.hex_digits()
                }
                Some(b'0'..=b'9') => self.decimal_digits()?,
                _ => {
                    out.push('&');
                    return Ok(());
                }
            };
            if self.ahead(";") {
                self.pos += 1;
            }
            // `&#0;` stands for nothing; a value that is no Unicode scalar value is replaced.
            if code != 0 {
                out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            return Ok(());
        }
        let end = if self.no_semicolon {
            None
        } else {
            self.rest().find(';')
        };
        if let Some(end) = end {
            // An entity without a declaration stands for its own name.
            out.push_str(&self.rest()[..end]);
            self.pos += end + 1;
        } else {
            self.no_semicolon = true;
            self.exhausted = true;
            out.push('&');
        }
        Ok(())
    }

    /// The hex digits of a character reference; older versions read at most [`HEX_DIGITS_1X`] of
    /// them.
    fn hex_digits(&mut self) -> u32 {
        let digits = self
            .rest()
            .bytes()
            .take(HEX_DIGITS_1X)
            .take_while(u8::is_ascii_hexdigit);
        let mut code = 0_u32;
        let mut count = 0;
        for digit in digits {
            code = code << 4 | char::from(digit).to_digit(16).unwrap_or(0);
            count += 1;
        }
        self.pos += count;
        code
    }

    /// The decimal digits of a character reference; older versions read at most
    /// [`DECIMAL_DIGITS_1X`] of them, in wrapping 32-bit arithmetic. The text may not end among
    /// them.
    fn decimal_digits(&mut self) -> Outcome<u32> {
        let rest = self.rest().as_bytes();
        let count = rest
            .iter()
            .take(DECIMAL_DIGITS_1X)
            .take_while(|b| b.is_ascii_digit())
            .count();
        // Something must follow the digits that were read.
        if rest.len() == count {
            self.pos = self.src.len();
            return Err(self.refuse(Refusal::CutReference));
        }
        self.pos += count;
        Ok(rest[..count].iter().fold(0_u32, |code, digit| {
            code.wrapping_mul(10).wrapping_add(u32::from(digit - b'0'))
        }))
    }
}

/// Most hex digits of a character reference that older versions read (observed in older files and
/// pinned by tests); later digits stay in the text.
const HEX_DIGITS_1X: usize = 8;
/// Most decimal digits of a character reference that older versions read (observed like
/// [`HEX_DIGITS_1X`]).
const DECIMAL_DIGITS_1X: usize = 12;

/// The character of a predefined entity name, in any letter case.
fn predefined(name: &[u8]) -> Option<char> {
    [
        (&b"lt"[..], '<'),
        (b"gt", '>'),
        (b"amp", '&'),
        (b"apos", '\''),
        (b"quot", '"'),
    ]
    .into_iter()
    .find_map(|(entity, c)| name.eq_ignore_ascii_case(entity).then_some(c))
}
