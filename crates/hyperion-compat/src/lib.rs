//! Compatibility with older HyperION data. Byte-exact readers and writers for every
//! encoding older HyperION versions put into files users already have:
//!
//! * [`base64`]: the size-prefixed base64 variant with its own alphabet that older versions used
//!   for plug-in states, plus standard base64 with the older quirks.
//! * [`binary_xml`]: the binary XML container (`VC2!`, magic `0x21324356`) inside VST3 and
//!   stock plug-in states.
//! * [`xml`]: the element tree, the older XML text layout (header line, attribute order, escaping,
//!   indentation, line wrapping) and a reader that accepts what older versions accepted.
//! * [`var`], [`json`], [`number`]: the dynamic value type of older documents (int/int64/double
//!   kept apart, a missing value reads as a default), the lenient JSON reader and the older project
//!   JSON layout (CRLF, 2 spaces, `": "`, up to 17 decimals, `null` for non-finite numbers).
//! * [`numtext`]: the 32/64-bit string hashes and the lenient number readers whose results are
//!   persisted (plug-in identifiers, cache keys). The older random generator lives in
//!   `hyperion-dsp`.
//! * [`content`]: installed content files that live in packs, seen through their old paths.
//!
//! Behaviour is written from the file formats as observed in files older versions wrote and from
//! public format descriptions (XML 1.0, RFC 4648, RFC 8259, ISO C `strtod`/`printf`, IEEE 754), in
//! this crate's own structure and names. Golden files (`tests/codec_golden.rs`,
//! `tests/xml_golden.rs`) pin the output byte for byte. Every codec also ships with property tests
//! (no panics on arbitrary input, typed errors).
//!
//! Known, deliberate deviations from older versions are listed in each module's docs; they only
//! concern inputs older versions could not have written themselves.

pub mod base64;
pub mod binary_xml;
pub mod content;
pub mod json;
pub mod number;
pub mod numtext;
pub mod text;
pub mod var;
pub mod xml;

pub use base64::Base64Error;
pub use binary_xml::BinaryXmlError;
pub use json::{Charset, JsonError, JsonLayout, Shape};
pub use numtext::{hash32_1x, hash64_1x};
pub use var::{Datum, Object};
pub use xml::{XmlChild, XmlError, XmlStyle, XmlTag};
