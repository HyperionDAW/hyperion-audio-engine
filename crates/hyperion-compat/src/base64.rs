//! The two base64 flavours of older HyperION versions.
//!
//! # The older block text ([`encode`] / [`decode`])
//! Used for every plug-in state stored as text (`stateBase64`, preset files, track templates,
//! photo masks). It is a base64 variant, but not the RFC 4648 one:
//!
//! * the text is `"<decimal byte count>.<characters>"`;
//! * the 64 digits are [`BLOCK_ALPHABET_1X`]: `.` is 0, `A`..`Z` 1..26, `a`..`z` 27..52,
//!   `0`..`9` 53..62 and `+` is 63;
//! * the data is read as one bit string, least significant bit of the first byte first, and
//!   cut into 6-bit digits, the first bit being each digit's least significant one; the last
//!   digit is filled up with zero bits;
//! * so there are `ceil(size * 8 / 6)` characters, with no padding.
//!
//! The decoder reads what older files contain, including texts older versions themselves never
//! wrote: the text before the first `.` is read with C `atoi` rules and the output is zero-filled
//! to that size; a character from `+` to `z` (0x2B..=0x7A) counts as one digit, worth 0 when it is
//! not in the alphabet; every other character, all non-ASCII ones included, is skipped; a U+0000
//! ends the text; bits beyond the declared size are dropped. Decoding fails only when the text has
//! no `.`.
//!
//! # Standard base64 ([`standard_encode`] / [`standard_decode`])
//! RFC 4648 section 4 (alphabet with `=` padding). The decoder is strict: four characters per
//! group, and anything that is not an alphabet character or `=` fails (so a trailing partial
//! group is an error).
//!
//! # Deviations
//! [`decode`] rejects a negative declared size and sizes above [`DEFAULT_MAX_DECODED_BYTES`]
//! (older versions would attempt a giant allocation); use [`decode_with_limit`] to change the
//! limit.

use core::fmt;

use crate::numtext;

/// The digits of the older block text, by value. The project crate checks photo masks against
/// this table too, so there is only one copy of it.
pub const BLOCK_ALPHABET_1X: &[u8; 64] =
    b".ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+";

/// Largest declared size [`decode`] accepts (512 MiB; the older project document limit is 256 MiB).
pub const DEFAULT_MAX_DECODED_BYTES: usize = 512 * 1024 * 1024;

/// The value of `byte` as a digit of [`BLOCK_ALPHABET_1X`], or `None` when it is not one.
#[must_use]
pub const fn block_digit(byte: u8) -> Option<u8> {
    match byte {
        b'.' => Some(0),
        b'A'..=b'Z' => Some(byte - b'A' + 1),
        b'a'..=b'z' => Some(byte - b'a' + 27),
        b'0'..=b'9' => Some(byte - b'0' + 53),
        b'+' => Some(63),
        _ => None,
    }
}

/// Number of digits older block text spends on `bytes` bytes: one per started group of six bits.
#[must_use]
pub const fn block_digit_count(bytes: usize) -> usize {
    (bytes * 8).div_ceil(6)
}

/// How the decoder counts `byte`: a digit value for `+` through `z` (0 when it is not in the
/// alphabet), `None` (skipped) for everything else.
fn lenient_digit(byte: u8) -> Option<u8> {
    (b'+'..=b'z')
        .contains(&byte)
        .then(|| block_digit(byte).unwrap_or(0))
}

/// Why base64 text could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base64Error {
    /// The text has no `.` separating the size prefix from the data.
    MissingSeparator,
    /// The size prefix is negative.
    NegativeSize,
    /// The declared size exceeds the allowed limit.
    TooLarge {
        /// Declared number of bytes.
        declared: u64,
        /// Configured limit.
        limit: usize,
    },
    /// Standard base64: a character outside the alphabet (or a misplaced `=`), at this char index.
    InvalidCharacter {
        /// Zero-based index (in characters) of the offending character.
        index: usize,
    },
}

impl fmt::Display for Base64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSeparator => f.write_str("base64 text has no '.' separator"),
            Self::NegativeSize => f.write_str("base64 text declares a negative size"),
            Self::TooLarge { declared, limit } => {
                write!(f, "base64 text declares {declared} bytes, limit is {limit}")
            }
            Self::InvalidCharacter { index } => {
                write!(f, "invalid base64 character at index {index}")
            }
        }
    }
}

impl std::error::Error for Base64Error {}

/// Encodes `data` as older block text, `"<size>.<characters>"`.
#[must_use]
pub fn encode(data: &[u8]) -> String {
    let mut out = data.len().to_string();
    out.reserve(1 + block_digit_count(data.len()));
    out.push('.');
    // Bits wait in `pending`, lowest first, until six of them make a digit.
    let mut pending = 0_u32;
    let mut held = 0;
    let mut put = |value: u32| out.push(char::from(BLOCK_ALPHABET_1X[(value & 0x3f) as usize]));
    for &byte in data {
        pending |= u32::from(byte) << held;
        held += 8;
        while held >= 6 {
            put(pending);
            pending >>= 6;
            held -= 6;
        }
    }
    if held > 0 {
        put(pending);
    }
    out
}

/// Decodes older block text with the default size limit.
///
/// # Errors
/// See [`decode_with_limit`].
pub fn decode(text: &str) -> Result<Vec<u8>, Base64Error> {
    decode_with_limit(text, DEFAULT_MAX_DECODED_BYTES)
}

/// Decodes older block text (see the module docs), refusing declared sizes above `max_bytes`.
///
/// # Errors
/// * [`Base64Error::MissingSeparator`] when the text has no `.`;
/// * [`Base64Error::NegativeSize`] / [`Base64Error::TooLarge`] for an unusable size prefix.
pub fn decode_with_limit(text: &str, max_bytes: usize) -> Result<Vec<u8>, Base64Error> {
    let (prefix, digits) = text.split_once('.').ok_or(Base64Error::MissingSeparator)?;
    let declared = numtext::leading_i32(prefix);
    let size = usize::try_from(declared).map_err(|_| Base64Error::NegativeSize)?;
    if size > max_bytes {
        return Err(Base64Error::TooLarge {
            declared: u64::from(declared.unsigned_abs()),
            limit: max_bytes,
        });
    }
    let mut out = Vec::with_capacity(size);
    // Digits wait in `pending`, lowest bits first, until eight bits make a byte.
    let mut pending = 0_u32;
    let mut held = 0;
    let values = digits
        .bytes()
        .take_while(|&byte| byte != 0)
        .filter_map(lenient_digit);
    for value in values {
        if out.len() == size {
            break;
        }
        pending |= u32::from(value) << held;
        held += 6;
        if held >= 8 {
            out.push(pending.to_le_bytes()[0]);
            pending >>= 8;
            held -= 8;
        }
    }
    if held > 0 && out.len() < size {
        out.push(pending.to_le_bytes()[0]);
    }
    out.resize(size, 0);
    Ok(out)
}

const STANDARD_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// RFC 4648 base64 with `=` padding.
#[must_use]
pub fn standard_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from);
        let b2 = chunk.get(2).copied().map(u32::from);
        out.push(char::from(STANDARD_ALPHABET[(b0 >> 2) as usize]));
        out.push(char::from(
            STANDARD_ALPHABET[(((b0 & 0x03) << 4) | (b1.unwrap_or(0) >> 4)) as usize],
        ));
        match b1 {
            None => out.push_str("=="),
            Some(b1) => {
                out.push(char::from(
                    STANDARD_ALPHABET[(((b1 & 0x0f) << 2) | (b2.unwrap_or(0) >> 6)) as usize],
                ));
                match b2 {
                    None => out.push('='),
                    Some(b2) => out.push(char::from(STANDARD_ALPHABET[(b2 & 0x3f) as usize])),
                }
            }
        }
    }
    out
}

/// Decodes RFC 4648 base64 with the strict rules of the module docs.
///
/// # Errors
/// [`Base64Error::InvalidCharacter`] for any character that is not an alphabet character or `=`,
/// for a `=` in the first two positions of a group, and for text whose length is not a multiple
/// of four.
pub fn standard_decode(text: &str) -> Result<Vec<u8>, Base64Error> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    // Sextets of the group being read; `None` is a `=` pad.
    let mut group = [None; 4];
    let mut filled = 0;
    let mut count = 0;
    for (index, c) in text.chars().enumerate() {
        count = index + 1;
        let sextet = u8::try_from(c)
            .ok()
            .and_then(|byte| STANDARD_SEXTETS.get(usize::from(byte)))
            .copied()
            .filter(|&value| value != NOT_IN_ALPHABET);
        group[filled] = match sextet {
            Some(value) => Some(value),
            // Padding may only take the last two places of a group.
            None if c == '=' && filled >= 2 => None,
            None => return Err(Base64Error::InvalidCharacter { index }),
        };
        filled += 1;
        if filled == 4 {
            filled = 0;
            let [s0, s1, s2, s3] = group;
            let bits = (u32::from(s0.unwrap_or(0)) << 18)
                | (u32::from(s1.unwrap_or(0)) << 12)
                | (u32::from(s2.unwrap_or(0)) << 6)
                | u32::from(s3.unwrap_or(0));
            let [_, first, second, third] = bits.to_be_bytes();
            out.push(first);
            // A pad in the third place ends the group, whatever the fourth holds.
            if s2.is_some() {
                out.push(second);
                if s3.is_some() {
                    out.push(third);
                }
            }
        }
    }
    if filled != 0 {
        // The first missing place of the unfinished group.
        return Err(Base64Error::InvalidCharacter { index: count });
    }
    Ok(out)
}

/// Marks bytes outside the standard alphabet in [`STANDARD_SEXTETS`].
const NOT_IN_ALPHABET: u8 = 0xff;

/// Sextet value of each ASCII byte in the standard alphabet.
const STANDARD_SEXTETS: [u8; 128] = {
    let mut table = [NOT_IN_ALPHABET; 128];
    let mut value: u8 = 0;
    while (value as usize) < STANDARD_ALPHABET.len() {
        table[STANDARD_ALPHABET[value as usize] as usize] = value;
        value += 1;
    }
    table
};

#[cfg(test)]
mod tests {
    use super::*;

    use proptest::prelude::*;

    #[test]
    fn encode_golden_vectors() {
        // Hand-derived from the documented algorithm: LSB-first 6-bit groups.
        assert_eq!(encode(&[]), "0.");
        // 0x00 -> two groups of zero bits -> "..".
        assert_eq!(encode(&[0x00]), "1...");
        // 0x01: low six bits = 1 -> 'A'; high two bits 0 -> '.'.
        assert_eq!(encode(&[0x01]), "1.A.");
        // 0xFF: low six = 63 -> '+', high two = 3 -> 'C'.
        assert_eq!(encode(&[0xFF]), "1.+C");
        // "Hi" = 0x48 0x69: bits (LSB first) 0x48 = 01001000, 0x69 = 01101001.
        // group0 = 0x48 & 0x3f = 8 -> 'H'
        // group1 = (0x48 >> 6) | ((0x69 & 0x0f) << 2) = 1 | (9 << 2) = 37 -> 'k'
        // group2 = 0x69 >> 4 = 6 -> 'F'
        assert_eq!(encode(b"Hi"), "2.HkF");
        // Header and size prefix for larger blocks.
        let blob = [0xABu8; 10];
        let text = encode(&blob);
        assert!(text.starts_with("10."));
        assert_eq!(text.len(), 3 + 14); // ceil(80 / 6) = 14 characters
    }

    #[test]
    fn decode_golden_vectors() {
        assert_eq!(decode("0.").unwrap(), Vec::<u8>::new());
        assert_eq!(decode("1.+C").unwrap(), vec![0xFF]);
        assert_eq!(decode("2.HkF").unwrap(), b"Hi".to_vec());
    }

    #[test]
    fn decode_requires_a_separator() {
        assert_eq!(decode("12345"), Err(Base64Error::MissingSeparator));
        assert_eq!(decode(""), Err(Base64Error::MissingSeparator));
    }

    #[test]
    fn decode_zero_fills_to_the_declared_size() {
        assert_eq!(decode("4.").unwrap(), vec![0, 0, 0, 0]);
        // One character provides the low six bits of the first byte only.
        assert_eq!(decode("3.A").unwrap(), vec![1, 0, 0]);
    }

    #[test]
    fn decode_drops_bits_beyond_the_declared_size() {
        // "+C" would produce 0xFF, but the declared size is 0.
        assert_eq!(decode("0.+C").unwrap(), Vec::<u8>::new());
        // Trailing characters after the last needed one are ignored.
        assert_eq!(decode("1.+CAAAA").unwrap(), vec![0xFF]);
    }

    #[test]
    fn decode_skips_characters_outside_the_table_but_counts_those_inside() {
        // Characters below '+' and above 'z' (including non-ASCII) are skipped.
        assert_eq!(decode("1.+ ~é C").unwrap(), vec![0xFF]);
        // ',' is inside the table range but not in the alphabet: it counts as value 0.
        // "1.,+C": ',' -> group0 = 0, '+' -> group1 = 63 -> byte0 = 0 | (63 << 6) & 0xff = 0xC0.
        assert_eq!(decode("1.,+").unwrap(), vec![0xC0]);
        // '_' (0x5F) is also in range and counts as 0.
        assert_eq!(decode("1._+").unwrap(), vec![0xC0]);
    }

    #[test]
    fn decode_reads_the_size_prefix_like_atoi() {
        assert_eq!(decode(" 2x.HkF").unwrap(), b"Hi".to_vec());
        assert_eq!(decode("-1.A"), Err(Base64Error::NegativeSize));
        assert!(matches!(
            decode("2147483647.A"),
            Err(Base64Error::TooLarge { .. })
        ));
        assert_eq!(
            decode_with_limit("2.HkF", 1),
            Err(Base64Error::TooLarge {
                declared: 2,
                limit: 1
            })
        );
    }

    #[test]
    fn decode_stops_at_an_embedded_nul() {
        assert_eq!(decode("2.Hk\0F").unwrap(), decode("2.Hk").unwrap());
    }

    #[test]
    fn standard_golden_vectors() {
        // RFC 4648 section 10.
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(standard_encode(plain.as_bytes()), encoded);
            assert_eq!(standard_decode(encoded).unwrap(), plain.as_bytes());
        }
    }

    #[test]
    fn standard_decode_keeps_legacy_strictness() {
        // Partial trailing group.
        assert!(standard_decode("Zm9").is_err());
        // Padding in the first two positions.
        assert!(standard_decode("=m9v").is_err());
        assert!(standard_decode("Z=9v").is_err());
        // Characters outside the alphabet, whitespace included.
        assert!(standard_decode("Zm9v\n").is_err());
        assert!(standard_decode("Zm 9").is_err());
        // After a padding in position 2 the fourth character is not checked for padding.
        assert_eq!(standard_decode("Zg=A").unwrap(), vec![b'f']);
    }

    proptest! {
        #[test]
        fn block_text_round_trips(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let text = encode(&data);
            prop_assert_eq!(decode(&text).unwrap(), data);
        }

        #[test]
        fn standard_encoding_round_trips(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let text = standard_encode(&data);
            prop_assert_eq!(standard_decode(&text).unwrap(), data);
        }

        #[test]
        fn decode_never_panics_and_honours_the_size(prefix in "[-+ 0-9a-z]{0,8}", body in ".{0,256}") {
            let text = format!("{prefix}.{body}");
            if let Ok(bytes) = decode_with_limit(&text, 1 << 20) {
                prop_assert_eq!(bytes.len(), usize::try_from(numtext::leading_i32(&prefix)).unwrap_or(0));
            }
        }

        #[test]
        fn standard_decode_never_panics(text in ".{0,256}") {
            let _ = standard_decode(&text);
        }
    }

    /// Pinned results of the standard decoder, padding quirks and error places included.
    #[test]
    fn standard_decode_golden_cases() {
        let ok: &[(&str, &[u8])] = &[
            ("", b""),
            ("Zg==", b"f"),
            ("Zm8=", b"fo"),
            ("Zm9v", b"foo"),
            ("Zh==", b"f"),
            ("Zm9=", b"fo"),
            // A pad in the third place ends the group even when a sextet follows it.
            ("Zg=v", b"f"),
            // Padding inside the text is accepted per group.
            ("Zg==Zm9v", b"ffoo"),
            ("////", &[0xff, 0xff, 0xff]),
            ("+++A", &[0xfb, 0xef, 0x80]),
            ("AAAA", &[0, 0, 0]),
        ];
        for &(text, bytes) in ok {
            assert_eq!(standard_decode(text).as_deref(), Ok(bytes), "{text:?}");
        }
        let bad: &[(&str, usize)] = &[
            ("Z", 1),
            ("Zm9", 3),
            ("Zm9vZ", 5),
            ("=m9v", 0),
            ("Z=9v", 1),
            ("Zm9v\n", 4),
            ("Zm 9", 2),
            ("Zm-9", 2),
            ("Zm_9", 2),
            ("Zé9v", 1),
            ("ZZ==Z\u{1F600}", 5),
            ("ZZ=", 3),
        ];
        for &(text, index) in bad {
            assert_eq!(
                standard_decode(text),
                Err(Base64Error::InvalidCharacter { index }),
                "{text:?}"
            );
        }
    }
}
