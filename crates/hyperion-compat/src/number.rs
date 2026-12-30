//! Double-to-text conversion as older versions stored numbers in projects (JSON) and in `var` text.
//!
//! [`spell_f64`] writes a finite value in one of three forms. `places` is the most digits
//! after the point; `places <= 0` asks for as many as the value needs. The forms, as they
//! appear in older project files:
//!
//! | magnitude                      | form                   | digits after the point        |
//! |--------------------------------|------------------------|-------------------------------|
//! | 0, at most 10^-5, at least 10^6 | `d.ddde-7`, `d.ddde6`  | `places`, or 15               |
//! | whole number in between        | `3.0`                  | one                           |
//! | anything else                  | `0.25`, `1234.5`       | `places`, or what gives 16 significant digits |
//!
//! Zeros at the end of the fraction are then dropped, keeping at least one digit after the
//! point, and the exponent has no `+` sign and no leading zeros and is left out when it is
//! zero: `1.0e6`, `1.5e-7`, `0.0`.
//!
//! Every digit string is the exact binary value of the double rounded once to the requested
//! number of digits, ties to even (IEEE 754-2008 section 5.12.2, correctly rounded conversion,
//! as C runtimes print `%.*f` and `%.*e`). Rust's `{:.N}` and `{:.Ne}` formatting follows that
//! rule. The project writer uses 17 places, which is why `0.1` is stored as
//! `0.10000000000000001`.

/// Digits after the point of the exponent form when no count is asked for.
const EXPONENT_FORM_PLACES: usize = 15;
/// Significant digits of the plain form when no count is asked for.
const PLAIN_FORM_SIGNIFICANT: i32 = 16;
/// Magnitudes strictly between these two use the plain forms.
const PLAIN_ABOVE: f64 = 1.0e-5;
const PLAIN_BELOW: f64 = 1.0e6;

/// The form a value is written in.
enum Form {
    /// `mantissa e exponent` with this many digits after the mantissa's point.
    Exponent(usize),
    /// A whole number with `.0`.
    Whole,
    /// Fixed point with this many digits after the point.
    Plain(usize),
}

impl Form {
    fn of(magnitude: f64, places: Option<usize>) -> Self {
        if !(magnitude > PLAIN_ABOVE && magnitude < PLAIN_BELOW) {
            Self::Exponent(places.unwrap_or(EXPONENT_FORM_PLACES))
        } else if magnitude.fract() == 0.0 {
            Self::Whole
        } else {
            Self::Plain(places.unwrap_or_else(|| significant_places(magnitude)))
        }
    }
}

/// Digits after the point that give `magnitude` [`PLAIN_FORM_SIGNIFICANT`] significant digits.
/// The digits before the point are counted from the shortest exact spelling, so a power of ten
/// counts in its own decade. In the plain range this is 10 to 20 places.
fn significant_places(magnitude: f64) -> usize {
    let shortest = format!("{magnitude:e}");
    let power: i32 = shortest
        .rsplit('e')
        .next()
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0);
    let whole_digits = power + 1;
    usize::try_from(PLAIN_FORM_SIGNIFICANT - whole_digits).unwrap_or(0)
}

/// Drops zeros at the end of a fraction, keeping at least one digit after the point.
fn without_trailing_zeros(mut digits: String) -> String {
    if let Some(point) = digits.find('.') {
        let kept = digits.trim_end_matches('0').len().max(point + 2);
        digits.truncate(kept);
    }
    digits
}

/// The older spelling of `value` with at most `places` digits after the point (see the module
/// docs).
///
/// Non-finite values are not JSON numbers and the JSON writer writes `null` instead; for
/// completeness they come back as `nan`, `inf` and `-inf`.
#[must_use]
pub fn spell_f64(value: f64, places: i32) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let asked = usize::try_from(places).ok().filter(|&count| count > 0);
    match Form::of(value.abs(), asked) {
        Form::Whole => format!("{value:.1}"),
        Form::Plain(count) => without_trailing_zeros(format!("{value:.count$}")),
        Form::Exponent(count) => {
            let written = format!("{value:.count$e}");
            let (mantissa, power) = written.split_once('e').unwrap_or((&written, "0"));
            let mantissa = without_trailing_zeros(mantissa.to_owned());
            match power.parse::<i32>().unwrap_or(0) {
                0 => mantissa,
                power => format!("{mantissa}e{power}"),
            }
        }
    }
}

/// C++ `std::ostream << double` with the default floatfield and precision 6 (`%g`), in the
/// classic locale: trailing zeros removed, scientific notation (`1e+06`, `1.234e-05`) when the
/// decimal exponent is below -4 or at least 6.
#[must_use]
pub fn printf_g6(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    // Six significant digits, then decide the style from the rounded decimal exponent.
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trim = |text: &str| -> String {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text.to_owned()
        }
    };
    if !(-4..6).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{}e{sign}{:02}", trim(mantissa), exponent.abs());
    }
    let decimals = usize::try_from((5 - exponent).max(0)).unwrap_or(0);
    trim(&format!("{value:.decimals$}"))
}

/// How older versions turned a double into text with a decimal count: fixed notation with that many
/// decimals, or the default `ostream` format ([`printf_g6`]) when `decimals` is 0 (so `0`
/// is *not* an integer rendering).
#[must_use]
pub fn decimal_text(value: f64, decimals: usize) -> String {
    if decimals == 0 {
        printf_g6(value)
    } else {
        format!("{value:.decimals$}")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]

    use super::*;

    fn p17(value: f64) -> String {
        spell_f64(value, 17)
    }

    #[test]
    fn integral_values_get_one_decimal() {
        assert_eq!(p17(0.0), "0.0");
        assert_eq!(p17(1.0), "1.0");
        assert_eq!(p17(-5.0), "-5.0");
        assert_eq!(p17(120.0), "120.0");
        assert_eq!(p17(999_999.0), "999999.0");
    }

    #[test]
    fn fixed_values_use_seventeen_places_and_trim() {
        // 0.1 is 0.1000000000000000055511...: 17 decimals round up to ...01.
        assert_eq!(p17(0.1), "0.10000000000000001");
        assert_eq!(p17(0.5), "0.5");
        assert_eq!(p17(0.25), "0.25");
        assert_eq!(p17(-0.75), "-0.75");
        assert_eq!(p17(1.5), "1.5");
        assert_eq!(p17(48_000.5), "48000.5");
        assert_eq!(p17(0.001), "0.001");
    }

    #[test]
    fn exact_binary_expansion_shows_in_seventeen_decimals() {
        // 123.456 = 123.4560000000000030695446184836328029632568359375
        assert_eq!(p17(123.456), "123.45600000000000307");
        // 1/3 in binary: 0.333333333333333314829616256247...
        assert_eq!(p17(1.0 / 3.0), "0.33333333333333331");
        // Very small fixed-range value only keeps 17 decimals (loses digits).
        assert_eq!(p17(0.000_123_456_789_012_345_67), "0.00012345678901235");
    }

    #[test]
    fn scientific_range_is_shortened() {
        assert_eq!(p17(1.0e6), "1.0e6");
        assert_eq!(p17(1.5e6), "1.5e6");
        assert_eq!(p17(2.0e9), "2.0e9");
        assert_eq!(p17(1.0e-6), "9.99999999999999955e-7");
        assert_eq!(p17(-1.0e10), "-1.0e10");
        assert_eq!(p17(1.0e100), "1.00000000000000002e100");
        assert_eq!(p17(5.0e-324), "4.94065645841246544e-324");
        assert_eq!(p17(0.00001), "1.00000000000000008e-5");
    }

    #[test]
    fn negative_zero_takes_the_scientific_branch() {
        assert_eq!(p17(-0.0), "-0.0");
    }

    #[test]
    fn automatic_places_in_datum_text() {
        // `Datum::to_text_1x` of a double asks for 0 places.
        assert_eq!(spell_f64(0.1, 0), "0.1");
        assert_eq!(spell_f64(0.5, 0), "0.5");
        assert_eq!(spell_f64(3.0, 0), "3.0");
        assert_eq!(spell_f64(2.5e7, 0), "2.5e7");
        assert_eq!(spell_f64(123.456, 0), "123.456");
        // 16 places for [0.1, 1), 15 for [1, 10): 4.25781 stays exact after trimming.
        assert_eq!(spell_f64(4.25781, 0), "4.25781");
    }

    #[test]
    fn default_mode_scientific_uses_fifteen_places() {
        // 1e-7 is 9.99999999999999954748e-8; 15 places round it up to 1.000000000000000e-7.
        assert_eq!(spell_f64(1.0e-7, 0), "1.0e-7");
        assert_eq!(
            spell_f64(1.234_567_890_123_456_7e12, 0),
            "1.234567890123457e12"
        );
    }

    #[test]
    fn default_ostream_format_is_percent_g_with_six_digits() {
        for (value, expected) in [
            (0.0, "0"),
            (100.0, "100"),
            (440.4, "440.4"),
            (1234.5678, "1234.57"),
            (123_456.0, "123456"),
            (1_234_567.0, "1.23457e+06"),
            (1e6, "1e+06"),
            (0.0001, "0.0001"),
            (0.000_012_34, "1.234e-05"),
            (-2.5, "-2.5"),
            (0.5, "0.5"),
            (99.999_96, "100"),
            (1e-10, "1e-10"),
            (1e100, "1e+100"),
        ] {
            assert_eq!(printf_g6(value), expected, "{value}");
        }
        assert_eq!(decimal_text(440.4, 0), "440.4");
        assert_eq!(decimal_text(440.4, 1), "440.4");
        assert_eq!(decimal_text(440.45, 2), "440.45");
        assert_eq!(decimal_text(3.0, 2), "3.00");
    }

    #[test]
    fn non_finite_values_have_text_for_completeness() {
        assert_eq!(spell_f64(f64::NAN, 17), "nan");
        assert_eq!(spell_f64(f64::INFINITY, 17), "inf");
        assert_eq!(spell_f64(f64::NEG_INFINITY, 17), "-inf");
    }

    #[test]
    fn trimming_keeps_one_fraction_digit() {
        let trim = |text: &str| without_trailing_zeros(text.to_owned());
        assert_eq!(trim("123.45600"), "123.456");
        assert_eq!(trim("5.000"), "5.0");
        assert_eq!(trim("0.10000000000000001"), "0.10000000000000001");
        assert_eq!(trim("-0.000"), "-0.0");
        assert_eq!(trim("12"), "12");
        assert_eq!(p17(1.5e6), "1.5e6");
        assert_eq!(p17(1.0e-5), "1.00000000000000008e-5");
        assert_eq!(p17(1.0e-10), "1.00000000000000004e-10");
        assert_eq!(p17(1.5e22), "1.5e22");
    }

    #[test]
    fn automatic_places_give_sixteen_significant_digits() {
        for (abs, places) in [
            (0.000_099, 20),
            (1.0e-4, 19),
            (1.0e-3, 18),
            (0.0099, 18),
            (1.0e-2, 17),
            (0.1, 16),
            (0.999, 16),
            (1.0, 15),
            (9.99, 15),
            (10.0, 14),
            (100.0, 13),
            (1000.0, 12),
            (1.0e4, 11),
            (99_999.9, 11),
            (1.0e5, 10),
            (999_999.9, 10),
        ] {
            assert_eq!(significant_places(abs), places, "{abs}");
        }
    }

    #[test]
    fn spelling_cases() {
        for (value, places, text) in [
            (1.0e-5, 17, "1.00000000000000008e-5"),
            (1.000_000_000_000_001e-5, 17, "0.00001"),
            (999_999.5, 17, "999999.5"),
            (-999_999.0, 0, "-999999.0"),
            (0.1, -3, "0.1"),
            (0.1, 1, "0.1"),
            (0.15, 1, "0.1"),
            (2.5, 0, "2.5"),
            (1.5e6, 3, "1.5e6"),
            (1.234_567e-9, 2, "1.23e-9"),
            (-1.0e-300, 0, "-1.0e-300"),
            (0.000_012_5, 0, "0.0000125"),
            (12_345.678_9, 0, "12345.6789"),
        ] {
            assert_eq!(spell_f64(value, places), text, "{value} with {places}");
        }
    }
}
