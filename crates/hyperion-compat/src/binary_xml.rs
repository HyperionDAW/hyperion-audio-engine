//! The older binary XML container: XML text inside a small binary header, the plug-in state of
//! VST3 processors and every stock plug-in.
//!
//! Layout (`VC2!`): bytes `56 43 32 21` (little-endian `0x21324356`), a little-endian `u32`
//! holding the length of the XML text, the XML text as UTF-8 (written single line, **with** the
//! default `<?xml version="1.0" encoding="UTF-8"?>` header) and a terminating NUL byte, so the
//! stored length is always `total_size - 9`.
//!
//! Reading is tolerant exactly like the older reader: the blob must be longer than 8 bytes and
//! start with the magic; a length `<= 0` (as a signed 32-bit value) means "no XML"; a length
//! larger than the data is clamped to what is there; the text ends at the first NUL.

use std::borrow::Cow;

use crate::xml::{XmlError, XmlStyle, XmlTag};

/// The magic number identifying XML stored in a memory block (`"VC2!"` in little-endian bytes).
pub const MAGIC: u32 = 0x2132_4356;

/// Why a blob could not be turned into an XML element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryXmlError {
    /// The blob is too short, lacks the magic or declares no text.
    NotBinaryXml,
    /// The embedded text is not valid XML.
    Xml(XmlError),
}

impl core::fmt::Display for BinaryXmlError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotBinaryXml => f.write_str("not a 1.x binary XML block"),
            Self::Xml(e) => write!(f, "invalid XML in binary XML block: {e}"),
        }
    }
}

impl std::error::Error for BinaryXmlError {}

impl From<XmlError> for BinaryXmlError {
    fn from(value: XmlError) -> Self {
        Self::Xml(value)
    }
}

/// Wraps already written XML text (declaration included, as older states hold it).
#[must_use]
pub fn wrap_text(xml_text: &str) -> Vec<u8> {
    let length = u32::try_from(xml_text.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(xml_text.len() + 9);
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(xml_text.as_bytes());
    out.push(0);
    out
}

/// Writes `element` as older states hold it (single line, default declaration) and wraps it.
#[must_use]
pub fn wrap_element(element: &XmlTag) -> Vec<u8> {
    wrap_text(&element.render(&XmlStyle::new().one_line()))
}

/// Whether `data` looks like a binary XML block (`sizeInBytes > 8` and the magic).
#[must_use]
pub fn is_binary_xml(data: &[u8]) -> bool {
    data.len() > 8 && data[..4] == MAGIC.to_le_bytes()
}

/// The XML text stored in a binary XML block, or `None` when the block carries none.
#[must_use]
pub fn unwrap_text(data: &[u8]) -> Option<Cow<'_, str>> {
    if !is_binary_xml(data) {
        return None;
    }
    let declared = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let declared = usize::try_from(declared).ok().filter(|&n| n > 0)?;
    let available = data.len() - 8;
    let body = &data[8..8 + declared.min(available)];
    // The older reader treats the text as a C string.
    let body = body.split(|&b| b == 0).next().unwrap_or(&[]);
    Some(String::from_utf8_lossy(body))
}

/// Parses the XML stored in a binary XML block.
///
/// # Errors
/// [`BinaryXmlError::NotBinaryXml`] when there is no text, [`BinaryXmlError::Xml`] when the text
/// does not parse.
pub fn unwrap_element(data: &[u8]) -> Result<XmlTag, BinaryXmlError> {
    let text = unwrap_text(data).ok_or(BinaryXmlError::NotBinaryXml)?;
    Ok(XmlTag::parse(&text)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn wrap_text_layout_golden() {
        let blob = wrap_text("<A/>");
        // Magic, length = 4, text, NUL.
        assert_eq!(
            blob,
            vec![
                0x56, 0x43, 0x32, 0x21, 4, 0, 0, 0, b'<', b'A', b'/', b'>', 0
            ]
        );
        assert_eq!(blob.len() - 9, 4);
    }

    #[test]
    fn wrap_element_writes_single_line_with_header() {
        let mut e = XmlTag::new("PARAMS");
        e.put_attr("schemaVersion", "2");
        let blob = wrap_element(&e);
        let text = "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <PARAMS schemaVersion=\"2\"/>";
        let mut expected = vec![0x56, 0x43, 0x32, 0x21];
        expected.extend_from_slice(&u32::try_from(text.len()).unwrap().to_le_bytes());
        expected.extend_from_slice(text.as_bytes());
        expected.push(0);
        assert_eq!(blob, expected);
    }

    #[test]
    fn unwrap_round_trips() {
        let mut e = XmlTag::new("STATE");
        e.put_attr("a", "é<&>");
        e.push_tag(XmlTag::new("CHILD")).put_attr("x", "1");
        let blob = wrap_element(&e);
        assert!(is_binary_xml(&blob));
        assert_eq!(unwrap_element(&blob).unwrap(), e);
    }

    #[test]
    fn unwrap_tolerates_short_and_oversized_lengths() {
        let mut blob = wrap_text("<A b=\"1\"/>");
        // Declared length larger than the data: clamped.
        blob[4..8].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(unwrap_element(&blob).unwrap().attribute("b"), Some("1"));
        // Declared length shorter than the text: the XML is cut and fails to parse.
        let mut cut = wrap_text("<A b=\"1\"/>");
        cut[4..8].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(&*unwrap_text(&cut).unwrap(), "<A ");
        assert!(unwrap_element(&cut).is_err());
    }

    #[test]
    fn unwrap_rejects_non_blobs() {
        assert_eq!(unwrap_text(&[]), None);
        assert_eq!(unwrap_text(&[0x56, 0x43, 0x32, 0x21]), None);
        // Exactly 8 bytes is "not larger than 8".
        assert_eq!(unwrap_text(&[0x56, 0x43, 0x32, 0x21, 1, 0, 0, 0]), None);
        // Wrong magic.
        assert_eq!(unwrap_text(b"XXXXXXXXXXXX"), None);
        // Zero and negative lengths.
        let mut zero = wrap_text("<A/>");
        zero[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(unwrap_text(&zero), None);
        let mut negative = wrap_text("<A/>");
        negative[4..8].copy_from_slice(&0x8000_0001u32.to_le_bytes());
        assert_eq!(unwrap_text(&negative), None);
        assert_eq!(unwrap_element(&zero), Err(BinaryXmlError::NotBinaryXml));
    }

    #[test]
    fn unwrap_stops_at_nul_and_tolerates_bad_utf8() {
        let mut blob = vec![0x56, 0x43, 0x32, 0x21, 20, 0, 0, 0];
        blob.extend_from_slice(b"<A/>\0trailing");
        assert_eq!(&*unwrap_text(&blob).unwrap(), "<A/>");
        let mut bad = vec![0x56, 0x43, 0x32, 0x21, 3, 0, 0, 0, b'<', 0xFF, b'>'];
        bad.push(0);
        assert!(unwrap_text(&bad).is_some());
    }

    proptest! {
        #[test]
        fn unwrap_never_panics(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = unwrap_element(&data);
        }

        #[test]
        fn unwrap_never_panics_with_valid_header(rest in proptest::collection::vec(any::<u8>(), 0..256), len in any::<u32>()) {
            let mut data = vec![0x56, 0x43, 0x32, 0x21];
            data.extend_from_slice(&len.to_le_bytes());
            data.extend_from_slice(&rest);
            let _ = unwrap_element(&data);
        }
    }
}
