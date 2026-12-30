//! Character classes: the XML 1.0 (fifth edition) `Char`, `NameStartChar` and `NameChar`
//! productions, and the two older rules built on them (which characters the writer leaves raw, and
//! which the reader takes as part of a name).

/// XML 1.0 `Char`: tab, line feed, carriage return, and U+0020..=U+D7FF, U+E000..=U+FFFD,
/// U+10000..=U+10FFFF.
#[must_use]
pub fn is_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' '..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

/// XML 1.0 `NameStartChar`.
#[must_use]
pub fn is_name_start_char(c: char) -> bool {
    matches!(
        c,
        ':' | 'A'..='Z'
            | '_'
            | 'a'..='z'
            | '\u{c0}'..='\u{d6}'
            | '\u{d8}'..='\u{f6}'
            | '\u{f8}'..='\u{2ff}'
            | '\u{370}'..='\u{37d}'
            | '\u{37f}'..='\u{1fff}'
            | '\u{200c}'..='\u{200d}'
            | '\u{2070}'..='\u{218f}'
            | '\u{2c00}'..='\u{2fef}'
            | '\u{3001}'..='\u{d7ff}'
            | '\u{f900}'..='\u{fdcf}'
            | '\u{fdf0}'..='\u{fffd}'
            | '\u{10000}'..='\u{effff}'
    )
}

/// XML 1.0 `NameChar`.
#[must_use]
pub fn is_name_char(c: char) -> bool {
    is_name_start_char(c)
        || matches!(
            c,
            '-' | '.' | '0'..='9' | '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}'
        )
}

/// Whether the older reader takes `c` as part of a tag or attribute name: in ASCII exactly the
/// XML name characters; above ASCII any letter or digit from U+00A0 up (older versions did not use
/// the XML tables there, and files it read must keep reading).
#[must_use]
pub fn is_1x_name_char(c: char) -> bool {
    if c.is_ascii() {
        is_name_char(c)
    } else {
        c >= '\u{a0}' && c.is_alphanumeric()
    }
}

/// The printable ASCII characters (U+0020..=U+007E) that older files never hold literally: the
/// markup delimiters of XML 1.0 section 2.4 that the writer always replaces, plus the circumflex
/// and the grave accent, which older files also show as `&#94;` and `&#96;`.
const REFERENCED_PRINTABLES: &[u8] = b"\"&<>^`";

/// Whether the writer copies `c` into the document literally (see [`REFERENCED_PRINTABLES`]);
/// every other character, all non-ASCII included, is written as a reference.
#[must_use]
pub fn kept_literal(c: char) -> bool {
    u8::try_from(c)
        .is_ok_and(|byte| (0x20..0x7f).contains(&byte) && !REFERENCED_PRINTABLES.contains(&byte))
}
