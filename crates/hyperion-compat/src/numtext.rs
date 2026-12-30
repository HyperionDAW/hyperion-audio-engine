//! Number and hash text helpers whose results older versions persisted in files.
//!
//! * [`hash32_1x`] / [`hash64_1x`]: polynomial string hashes over Unicode code points with
//!   wrapping arithmetic, multipliers 31 and 101. Plug-in identifier strings and preset keys
//!   on disk contain their values, so both are fixed by the files.
//! * [`leading_i32`] / [`leading_i64`]: the leading integer of a text with ISO C `atoi` /
//!   `strtoll` rules (white space, optional sign, digits, the rest ignored); out-of-range values
//!   clamp, as the Windows C runtime does.
//! * [`scan_f64`] / [`leading_f64`]: the leading decimal number of a text with the limits older
//!   versions applied (used by the JSON reader).
//! * [`hex32`] / [`hex64`]: lowercase hex of the two's-complement value;
//!   [`hex_digits_u32`] / [`hex_digits_u64`]: the hex digits of a text read as one number.
//!
//! # Deviations
//! White space is ASCII white space only (older versions also accepted a few Unicode spaces);
//! digits are ASCII digits only.

/// Id hash used in older project data, polynomial x31: each code point of `text` in turn is added
/// to the hash times 31, in wrapping 32-bit arithmetic, and the bits are read as `i32`.
#[must_use]
pub fn hash32_1x(text: &str) -> i32 {
    let bits = text.chars().fold(0_u32, |hash, c| {
        hash.wrapping_mul(31).wrapping_add(u32::from(c))
    });
    i32::from_ne_bytes(bits.to_ne_bytes())
}

/// Id hash used in older project data, polynomial x101: like [`hash32_1x`] with multiplier 101 in
/// 64 bits, read as `i64`.
#[must_use]
pub fn hash64_1x(text: &str) -> i64 {
    let bits = text.chars().fold(0_u64, |hash, c| {
        hash.wrapping_mul(101).wrapping_add(u64::from(c))
    });
    i64::from_ne_bytes(bits.to_ne_bytes())
}

/// Lowercase hex of the bits of `value`, without leading zeros.
#[must_use]
pub fn hex32(value: i32) -> String {
    format!("{:x}", u32::from_ne_bytes(value.to_ne_bytes()))
}

/// Lowercase hex of the bits of `value`, without leading zeros.
#[must_use]
pub fn hex64(value: i64) -> String {
    format!("{:x}", u64::from_ne_bytes(value.to_ne_bytes()))
}

/// The hex digits of `text`, read in order as one number; every other character is skipped,
/// so `"ff2a-82e6"` reads as `0xff2a82e6`. Digits beyond 64 bits push the first ones out.
#[must_use]
pub fn hex_digits_u64(text: &str) -> u64 {
    text.chars()
        .filter_map(|c| c.to_digit(16))
        .fold(0, |number, digit| number << 4 | u64::from(digit))
}

/// [`hex_digits_u64`] in 32 bits: only the last eight digits remain.
#[must_use]
pub fn hex_digits_u32(text: &str) -> u32 {
    text.chars()
        .filter_map(|c| c.to_digit(16))
        .fold(0, |number, digit| number << 4 | digit)
}

/// Whitespace as the older parsers see it (ASCII space and `\t`..`\r`).
#[must_use]
pub const fn is_whitespace_byte(byte: u8) -> bool {
    byte == b' ' || (byte >= 9 && byte <= 13)
}

/// [`is_whitespace_byte`] for a `char`.
#[must_use]
pub fn is_whitespace(c: char) -> bool {
    u8::try_from(u32::from(c)).is_ok_and(is_whitespace_byte)
}

/// Reads `[ws] [+-] digits` like C `atoi`/`_atoi64`; returns the clamped magnitude parse.
fn atoi_clamped(text: &str, min: i128, max: i128) -> i128 {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && is_whitespace_byte(bytes[i]) {
        i += 1;
    }
    let mut negative = false;
    if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'+') {
        negative = bytes[i] == b'-';
        i += 1;
    }
    let mut value: i128 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        // Saturating: anything beyond i128 is beyond every clamp anyway.
        value = value
            .saturating_mul(10)
            .saturating_add(i128::from(bytes[i] - b'0'));
        i += 1;
    }
    if negative {
        value = -value;
    }
    value.clamp(min, max)
}

/// The older integer reading of a string: C `atoi` semantics (clamped to the `i32` range).
#[must_use]
pub fn leading_i32(text: &str) -> i32 {
    i32::try_from(atoi_clamped(
        text,
        i128::from(i32::MIN),
        i128::from(i32::MAX),
    ))
    .unwrap_or(0)
}

/// The older 64-bit integer reading of a string: C `_atoi64` semantics (clamped to the `i64`
/// range).
#[must_use]
pub fn leading_i64(text: &str) -> i64 {
    i64::try_from(atoi_clamped(
        text,
        i128::from(i64::MIN),
        i128::from(i64::MAX),
    ))
    .unwrap_or(0)
}

/// The leading number of `text` as older versions read it (0.0 when there is none); see
/// [`scan_f64`].
#[must_use]
pub fn leading_f64(text: &str) -> f64 {
    scan_f64(text, 0).0
}

/// Significant digits of a number that older versions let count; later digits before the point only
/// shift the value by a power of ten, later digits after it are ignored. Observed in older versions
/// and pinned by `tests/codec_golden.rs`. Older versions themselves wrote at most 17 significant
/// digits.
const SIGNIFICANT_1X: usize = 18;
/// A decimal exponent below this reads as zero (observed limit of older versions, pinned like
/// [`SIGNIFICANT_1X`]; the smallest double is about 4.9e-324).
const UNDERFLOW_BELOW_1X: i64 = -308;
/// A decimal exponent above this reads as infinity (observed limit of older versions; the largest
/// double is about 1.8e308).
const OVERFLOW_ABOVE_1X: i64 = 309;
/// Written exponents are read up to this size; anything larger is past both limits anyway.
const EXPONENT_READ_LIMIT: i64 = 1_000_000;

/// The parts of a decimal literal `[digits][.digits][e[sign]digits]` (C `strtod` form without
/// hex, ISO C 7.22.1.3), as byte ranges of the text.
struct Parts<'t> {
    whole: &'t [u8],
    fraction: &'t [u8],
    exponent: i64,
}

/// Splits the literal at `bytes[*at..]` and moves `at` past it. `None` (and no move) when no
/// digit comes before or after the point.
fn split_literal<'t>(bytes: &'t [u8], at: &mut usize) -> Option<Parts<'t>> {
    let digits_from = |from: usize| {
        from + bytes[from.min(bytes.len())..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let whole_end = digits_from(*at);
    let has_point = bytes.get(whole_end) == Some(&b'.');
    let fraction_start = whole_end + usize::from(has_point);
    let fraction_end = digits_from(fraction_start);
    if whole_end == *at && fraction_end == fraction_start {
        return None;
    }
    let parts = Parts {
        whole: &bytes[*at..whole_end],
        fraction: &bytes[fraction_start..fraction_end],
        exponent: 0,
    };
    *at = fraction_end;
    Some(Parts {
        exponent: exponent_part(bytes, at),
        ..parts
    })
}

/// An `e` or `E` with an optional sign and at least one digit; 0 (and no move) otherwise.
fn exponent_part(bytes: &[u8], at: &mut usize) -> i64 {
    let mut cursor = *at;
    if !matches!(bytes.get(cursor), Some(b'e' | b'E')) {
        return 0;
    }
    cursor += 1;
    let sign = match bytes.get(cursor) {
        Some(b'-') => -1,
        Some(b'+') => 1,
        _ => 0,
    };
    cursor += usize::from(sign != 0);
    let digits = bytes[cursor.min(bytes.len())..]
        .iter()
        .take_while(|b| b.is_ascii_digit());
    let mut count = 0;
    let mut size = 0_i64;
    for digit in digits {
        size = (size * 10 + i64::from(digit - b'0')).min(EXPONENT_READ_LIMIT);
        count += 1;
    }
    if count == 0 {
        return 0;
    }
    *at = cursor + count;
    if sign < 0 { -size } else { size }
}

/// Reads the number that starts at byte offset `start` of `text` (after optional whitespace)
/// as older versions read numbers, and returns `(value, offset after the number)`.
///
/// * An optional sign, then `nan` or `inf` in any letter case, or a decimal literal (see
///   [`split_literal`]).
/// * Zeros before the first nonzero digit of the whole part do not count. From there,
///   [`SIGNIFICANT_1X`] digits count, the fraction's included (also its leading zeros).
/// * The written exponent plus the number of whole-part digits that did not count is compared
///   with [`UNDERFLOW_BELOW_1X`] (zero, with the sign) and [`OVERFLOW_ABOVE_1X`] (infinity,
///   with the sign).
/// * Otherwise the counted digits, scaled by their exponent, are converted to the nearest
///   double, ties to even (IEEE 754-2008 section 5.12.2), by Rust's `f64::from_str`.
/// * When no digit counted (a whole part of zeros only, no fraction) the value is an unsigned
///   0.0. With no digit at all the result is 0.0 at the offset after the whitespace.
///
/// `start` must be a char boundary; the returned offset is always one.
#[must_use]
pub fn scan_f64(text: &str, start: usize) -> (f64, usize) {
    let bytes = text.as_bytes();
    let mut at = start.min(bytes.len());
    at += bytes[at..]
        .iter()
        .take_while(|&&b| is_whitespace_byte(b))
        .count();
    let literal_start = at;
    let negative = bytes.get(at) == Some(&b'-');
    if matches!(bytes.get(at), Some(b'-' | b'+')) {
        at += 1;
    }
    let signed = |size: f64| if negative { -size } else { size };
    let word = |name: &[u8]| {
        bytes
            .get(at..at + name.len())
            .is_some_and(|found| found.eq_ignore_ascii_case(name))
    };
    if word(b"nan") {
        return (f64::NAN, at + 3);
    }
    if word(b"inf") {
        return (signed(f64::INFINITY), at + 3);
    }
    let Some(parts) = split_literal(bytes, &mut at) else {
        return (0.0, literal_start);
    };
    let leading_zeros = parts.whole.iter().take_while(|&&b| b == b'0').count();
    let whole = &parts.whole[leading_zeros..];
    let counted_whole = whole.len().min(SIGNIFICANT_1X);
    let counted_fraction = parts.fraction.len().min(SIGNIFICANT_1X - counted_whole);
    let shift = i64::try_from(whole.len() - counted_whole).unwrap_or(i64::MAX);
    let power = parts.exponent.saturating_add(shift);
    if power < UNDERFLOW_BELOW_1X {
        return (signed(0.0), at);
    }
    if power > OVERFLOW_ABOVE_1X {
        return (signed(f64::INFINITY), at);
    }
    if counted_whole + counted_fraction == 0 {
        return (0.0, at);
    }
    let mut decimal = String::with_capacity(SIGNIFICANT_1X + 8);
    if negative {
        decimal.push('-');
    }
    decimal.extend(whole[..counted_whole].iter().map(|&b| char::from(b)));
    decimal.extend(
        parts.fraction[..counted_fraction]
            .iter()
            .map(|&b| char::from(b)),
    );
    let scale = power - i64::try_from(counted_fraction).unwrap_or(0);
    decimal.push_str(&format!("e{scale}"));
    (decimal.parse::<f64>().unwrap_or(0.0), at)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]

    use super::*;

    #[test]
    fn hash_code_matches_the_1x_definition() {
        assert_eq!(hash32_1x(""), 0);
        assert_eq!(hash32_1x("a"), 97);
        assert_eq!(hash32_1x("ab"), 97 * 31 + 98);
        // "hello" under h = 31*h + c is the well known Java String.hashCode value.
        assert_eq!(hash32_1x("hello"), 99_162_322);
        // Wraps: "The quick brown fox" overflows u32 and shows up negative.
        assert_eq!(
            hash32_1x("The quick brown fox jumps over the lazy dog"),
            -609_428_141
        );
    }

    #[test]
    fn hash_code_uses_code_points_not_utf16_units() {
        // U+1F600 is one code point (0x1F600), two UTF-16 units.
        assert_eq!(hash32_1x("\u{1F600}"), 0x1F600);
        assert_eq!(hash64_1x("\u{1F600}"), 0x1F600);
        // Non-ASCII BMP.
        assert_eq!(hash32_1x("é"), 0xE9);
    }

    #[test]
    fn hash_code64_uses_multiplier_101() {
        assert_eq!(hash64_1x(""), 0);
        assert_eq!(hash64_1x("ab"), 97 * 101 + 98);
        assert_eq!(hash64_1x("abc"), (97 * 101 + 98) * 101 + 99);
        // Wraps into the negative range for long strings.
        let long = "x".repeat(64);
        let mut expected: u64 = 0;
        for _ in 0..64 {
            expected = expected.wrapping_mul(101).wrapping_add(u64::from(b'x'));
        }
        assert_eq!(hash64_1x(&long), i64::from_ne_bytes(expected.to_ne_bytes()));
    }

    #[test]
    fn hex_values_skip_non_hex_characters() {
        assert_eq!(hex_digits_u64("ff2a82e6"), 0xff2a_82e6);
        assert_eq!(hex_digits_u64("ff2a-82e6"), 0xff2a_82e6);
        assert_eq!(hex_digits_u64("xyz"), 0);
        assert_eq!(hex_digits_u64(""), 0);
        assert_eq!(hex_digits_u32("1ffffffff"), 0xffff_ffff);
        assert_eq!(hex_digits_u64("FFFFFFFFFFFFFFFFF"), u64::MAX);
    }

    #[test]
    fn hex_strings_are_unsigned_lowercase() {
        assert_eq!(hex32(0), "0");
        assert_eq!(hex32(255), "ff");
        assert_eq!(hex32(-1), "ffffffff");
        assert_eq!(hex32(i32::MIN), "80000000");
        assert_eq!(hex64(-1), "ffffffffffffffff");
        assert_eq!(hex64(0x1234_5678_9abc), "123456789abc");
    }

    #[test]
    fn int_value_is_atoi() {
        assert_eq!(leading_i32("42"), 42);
        assert_eq!(leading_i32("  -17abc"), -17);
        assert_eq!(leading_i32("+5"), 5);
        assert_eq!(leading_i32("abc"), 0);
        assert_eq!(leading_i32(""), 0);
        assert_eq!(leading_i32("12.9"), 12);
        assert_eq!(leading_i32("99999999999999"), i32::MAX);
        assert_eq!(leading_i32("-99999999999999"), i32::MIN);
        assert_eq!(leading_i64("9223372036854775807"), i64::MAX);
        assert_eq!(leading_i64("99999999999999999999999999"), i64::MAX);
        assert_eq!(leading_i64("-99999999999999999999999999"), i64::MIN);
        assert_eq!(leading_i64("123456789012"), 123_456_789_012);
    }

    #[test]
    fn double_value_reads_leading_number() {
        assert_eq!(leading_f64("1.5"), 1.5);
        assert_eq!(leading_f64("  -2.25xyz"), -2.25);
        assert_eq!(leading_f64("1e3"), 1000.0);
        assert_eq!(leading_f64("1E-2"), 0.01);
        assert_eq!(leading_f64(".5"), 0.5);
        assert_eq!(leading_f64("0.5"), 0.5);
        assert_eq!(leading_f64("abc"), 0.0);
        assert_eq!(leading_f64(""), 0.0);
        assert!(leading_f64("nan").is_nan());
        assert_eq!(leading_f64("-inf"), f64::NEG_INFINITY);
        assert_eq!(leading_f64("inf"), f64::INFINITY);
        // The decimal text older versions write for 0.1 (17 places) reads back as 0.1.
        assert_eq!(leading_f64("0.10000000000000001"), 0.1);
    }

    #[test]
    fn double_value_keeps_at_most_eighteen_significant_digits() {
        // 20 integer digits: the last two only raise the exponent.
        assert_eq!(
            leading_f64("12345678901234567890"),
            1.234_567_890_123_456_8e19
        );
        // A fraction that starts with many zeros loses everything after 18 digits.
        assert_eq!(leading_f64("0.00000000000000000001"), 0.0);
        // The exponent limits of the older reader.
        assert_eq!(leading_f64("1e-400"), 0.0);
        assert_eq!(leading_f64("1e999"), f64::INFINITY);
        assert_eq!(leading_f64("-1e999"), f64::NEG_INFINITY);
    }

    #[test]
    fn double_reader_reports_where_it_stopped() {
        assert_eq!(scan_f64("1.5,2", 0), (1.5, 3));
        assert_eq!(scan_f64("  7]", 0), (7.0, 3));
        // Exponent marker without digits is left unread.
        let (value, end) = scan_f64("1e", 0);
        assert_eq!(value, 1.0);
        assert_eq!(end, 1);
        // Second decimal point stops the number.
        assert_eq!(scan_f64("1.2.3", 0), (1.2, 3));
        // Nothing numeric: position is where reading started, after whitespace.
        assert_eq!(scan_f64("  x", 0), (0.0, 2));
    }

    /// Pinned results of the number reader: value bits and end offset.
    #[test]
    fn double_reader_golden_cases() {
        let cases: &[(&str, f64, usize)] = &[
            ("0", 0.0, 1),
            ("-0", 0.0, 2),
            ("-0.0", -0.0, 4),
            ("-0e-400", -0.0, 7),
            ("000123", 123.0, 6),
            ("1.", 1.0, 2),
            ("1.e3", 1000.0, 4),
            ("1e+5", 100_000.0, 4),
            ("1e-", 1.0, 1),
            ("1E+", 1.0, 1),
            ("2e5x", 200_000.0, 3),
            (".", 0.0, 0),
            ("-.", 0.0, 0),
            ("  -x", 0.0, 2),
            ("+7", 7.0, 2),
            ("+-7", 0.0, 0),
            ("0.5e-308", 5.0e-309, 8),
            ("5e-309", 0.0, 6),
            ("-5e-309", -0.0, 7),
            ("1e310", f64::INFINITY, 5),
            ("1e309", f64::INFINITY, 5),
            ("-1e310", f64::NEG_INFINITY, 6),
            ("1e9999999999", f64::INFINITY, 12),
            ("1e-9999999999", 0.0, 13),
            ("InF", f64::INFINITY, 3),
            ("-iNfinity", f64::NEG_INFINITY, 4),
            ("in", 0.0, 0),
            ("na", 0.0, 0),
            (
                "123456789012345678901234",
                f64::from_bits(0x44BA_249B_1F10_A06D),
                24,
            ),
            ("0.123456789012345678901", 0.123_456_789_012_345_68, 23),
            ("1234567890123456789.5", 1.234_567_890_123_456_8e18, 21),
            ("9007199254740993", 9_007_199_254_740_992.0, 16),
            ("2.2250738585072011e-308", 2.225_073_858_507_201e-308, 23),
            ("1.7976931348623157e308", f64::MAX, 22),
            ("\t\n 42 ", 42.0, 5),
            ("1é", 1.0, 1),
        ];
        let mut failures: Vec<String> = Vec::new();
        for &(text, value, end) in cases {
            let (got, got_end) = scan_f64(text, 0);
            if (got.to_bits(), got_end) != (value.to_bits(), end) {
                failures.push(format!(
                    "{text:?}: {got:e} ({:#x}) up to {got_end}",
                    got.to_bits()
                ));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        let (nan, end) = scan_f64("-NaN", 0);
        assert!(nan.is_nan() && nan.is_sign_positive());
        assert_eq!(end, 4);
        // Reading starts at the given offset.
        assert_eq!(scan_f64("ab 2.5", 2), (2.5, 6));
    }
}
