//! Text file helpers of older versions: how they turned file bytes into text and how they made file
//! names legal.
//!
//! * [`decode_text`]: UTF-16 with a byte-order mark (either endianness), UTF-8 with or without a
//!   BOM, and Windows-1252 as the fallback when the bytes are not valid UTF-8.
//! * [`legal_file_name_1x`]: the older file-name rule, used for autosave, project, stem and preset
//!   names (see its docs).

/// Windows-1252 code points of bytes `0x80..=0x9F`.
const WINDOWS_1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

fn windows_1252(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => {
                char::from_u32(u32::from(WINDOWS_1252_HIGH[usize::from(b - 0x80)])).unwrap_or('?')
            }
            _ => char::from(b),
        })
        .collect()
}

fn utf16_units_to_string(units: impl Iterator<Item = u16>) -> String {
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Converts the bytes of a text file to a `String` the way older HyperION versions did.
///
/// * a single byte is read as one Latin-1 character;
/// * `FF FE` / `FE FF` start UTF-16 (little / big endian);
/// * an optional UTF-8 BOM is dropped;
/// * bytes that are not valid UTF-8 are interpreted as Windows-1252.
///
/// # Deviations
/// UTF-8 validity is judged with Rust's (stricter) rules, so overlong forms and encoded
/// surrogates fall back to Windows-1252 instead of being passed through.
#[must_use]
pub fn decode_text(data: &[u8]) -> String {
    match data {
        [] => String::new(),
        [single] => char::from(*single).to_string(),
        [0xFE, 0xFF, rest @ ..] => utf16_units_to_string(
            rest.as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair)),
        ),
        [0xFF, 0xFE, rest @ ..] => utf16_units_to_string(
            rest.as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair)),
        ),
        _ => {
            let body = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
            match core::str::from_utf8(body) {
                Ok(text) => text.to_owned(),
                Err(_) => windows_1252(body),
            }
        }
    }
}

/// Longest file name, in characters, that the older file-name rule leaves.
pub const FILE_NAME_LIMIT_1X: usize = 128;
/// Longest kept extension (its dot included) when a name is shortened.
const KEPT_EXTENSION_LIMIT: usize = 11;

/// The nine characters Windows reserves in file names, in code-point order. The rule drops them on
/// every platform, as older versions did.
const WINDOWS_RESERVED: [char; 9] = ['"', '*', '/', ':', '<', '>', '?', '\\', '|'];
/// Five characters every platform allows that older versions dropped as well, in code-point order.
/// They are kept in the rule only because file names of older versions (presets, stems, MIDI
/// bundles) were made without them and must come out the same.
const ALSO_DROPPED_BY_1X: [char; 5] = ['#', ',', ';', '@', '^'];

/// Whether the older file-name rule drops `c`: the characters Windows reserves (`"` `*` `/` `:`
/// `<` `>` `?` `\` `|`) and the five older versions also dropped (`#` `,` `;` `@` `^`).
#[must_use]
pub fn dropped_from_1x_file_name(c: char) -> bool {
    WINDOWS_RESERVED.contains(&c) || ALSO_DROPPED_BY_1X.contains(&c)
}

/// The older file-name rule, as observed in the file names older versions wrote: the characters of
/// [`dropped_from_1x_file_name`] go; a name still longer than [`FILE_NAME_LIMIT_1X`] characters is
/// cut to that length, and when its last `.` starts an extension of at most 11 characters (dot
/// included) that extension is kept and the part before it is cut instead.
#[must_use]
pub fn legal_file_name_1x(name: &str) -> String {
    let kept: Vec<char> = name
        .chars()
        .filter(|&c| !dropped_from_1x_file_name(c))
        .collect();
    if kept.len() <= FILE_NAME_LIMIT_1X {
        return kept.into_iter().collect();
    }
    let extension = kept
        .iter()
        .rev()
        .take(KEPT_EXTENSION_LIMIT)
        .position(|&c| c == '.')
        .map_or(0, |from_end| from_end + 1);
    let stem = &kept[..FILE_NAME_LIMIT_1X - extension];
    let tail = &kept[kept.len() - extension..];
    stem.iter().chain(tail).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_handles_boms_and_fallbacks() {
        assert_eq!(decode_text(b""), "");
        assert_eq!(decode_text(b"a"), "a");
        assert_eq!(decode_text(&[0xE9]), "é");
        assert_eq!(decode_text(b"plain"), "plain");
        assert_eq!(decode_text(&[0xEF, 0xBB, 0xBF, b'h', b'i']), "hi");
        assert_eq!(decode_text("héllo".as_bytes()), "héllo");
        // UTF-16 LE and BE with BOM.
        assert_eq!(decode_text(&[0xFF, 0xFE, b'h', 0, b'i', 0]), "hi");
        assert_eq!(decode_text(&[0xFE, 0xFF, 0, b'h', 0, b'i']), "hi");
        // Surrogate pair.
        assert_eq!(
            decode_text(&[0xFF, 0xFE, 0x3D, 0xD8, 0x00, 0xDE]),
            "\u{1F600}"
        );
        // Invalid UTF-8 -> Windows-1252 ("é" as 0xE9, euro sign as 0x80).
        assert_eq!(decode_text(&[b'c', b'a', b'f', 0xE9, 0x80]), "café€");
    }

    #[test]
    fn legal_file_names() {
        assert_eq!(
            legal_file_name_1x("My: Song?*.hyperion"),
            "My Song.hyperion"
        );
        assert_eq!(legal_file_name_1x("a/b\\c"), "abc");
        assert_eq!(legal_file_name_1x(""), "");
        let long = "x".repeat(200);
        assert_eq!(legal_file_name_1x(&long).chars().count(), 128);
        let with_extension = format!("{}.hyperion", "y".repeat(200));
        let shortened = legal_file_name_1x(&with_extension);
        assert_eq!(shortened.chars().count(), 128);
        assert!(shortened.ends_with(".hyperion"));
        // A dot far from the end is not treated as an extension.
        let early_dot = format!("a.{}", "z".repeat(200));
        let result = legal_file_name_1x(&early_dot);
        assert_eq!(result.chars().count(), 128);
        assert!(result.starts_with("a.z"));
    }

    /// Older stock preset names (Duck Designer programs "Hat Bounce 1/16" and "Gate Chop 1/16")
    /// as the older preset audit stored them:
    /// `presets/<rule(name)>.hyppreset`.
    #[test]
    fn rule_gives_the_1x_preset_file_names() {
        for (program, file) in [
            ("Hat Bounce 1/16", "Hat Bounce 116.hyppreset"),
            ("Gate Chop 1/16", "Gate Chop 116.hyppreset"),
            ("Trap Half-Time Pump", "Trap Half-Time Pump.hyppreset"),
            ("808 Kick Sidechain", "808 Kick Sidechain.hyppreset"),
        ] {
            assert_eq!(format!("{}.hyppreset", legal_file_name_1x(program)), file);
        }
    }

    #[test]
    fn dropped_set_is_the_windows_reserved_nine_plus_five() {
        let dropped: String = (' '..='~')
            .filter(|&c| dropped_from_1x_file_name(c))
            .collect();
        assert_eq!(dropped, "\"#*,/:;<>?@\\^|");
        for c in [
            '-', '_', '.', '(', ')', '&', '!', '\'', '[', ']', '{', '}', '+', '=', '~',
        ] {
            assert!(!dropped_from_1x_file_name(c), "{c:?}");
        }
    }
}
