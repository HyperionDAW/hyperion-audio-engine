//! Small conversions between VST3 C types and Rust types.

use core::ffi::c_char;

use vst3::Steinberg::Vst::TChar;
use vst3::Steinberg::{TUID, tresult};

/// `kResultOk` / `kResultTrue` check.
pub(crate) fn ok(result: tresult) -> bool {
    result == vst3::Steinberg::kResultOk
}

/// NUL-terminated `char8` array to `String` (lossy UTF-8).
pub(crate) fn char8_to_string(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// NUL-terminated UTF-16 array to `String` (lossy).
pub(crate) fn tchar_to_string(chars: &[TChar]) -> String {
    let units: Vec<u16> = chars.iter().take_while(|c| **c != 0).copied().collect();
    String::from_utf16_lossy(&units)
}

/// Copies `text` into a fixed UTF-16 array, truncating and always NUL-terminating.
pub(crate) fn copy_to_tchar(text: &str, dst: &mut [TChar]) {
    let Some(last) = dst.len().checked_sub(1) else {
        return;
    };
    let mut n = 0;
    for (unit, slot) in text.encode_utf16().zip(dst[..last].iter_mut()) {
        *slot = unit;
        n += 1;
    }
    dst[n] = 0;
}

/// Upper-case 32-digit hex of the 16 class-id bytes in memory order (the descriptor id format).
pub(crate) fn tuid_to_hex(tuid: &TUID) -> String {
    tuid.iter().map(|b| format!("{:02X}", *b as u8)).collect()
}

/// Inverse of [`tuid_to_hex`] (case-insensitive).
pub(crate) fn tuid_from_hex(text: &str) -> Option<TUID> {
    let text = text.trim();
    if text.len() != 32 || !text.is_ascii() {
        return None;
    }
    let mut tuid: TUID = [0; 16];
    for (i, slot) in tuid.iter_mut().enumerate() {
        let byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
        *slot = byte as c_char;
    }
    Some(tuid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuid_hex_round_trip() {
        let mut tuid: TUID = [0; 16];
        for (i, b) in tuid.iter_mut().enumerate() {
            *b = c_char::from_ne_bytes([u8::try_from(i).unwrap().wrapping_mul(37)]);
        }
        let hex = tuid_to_hex(&tuid);
        assert_eq!(hex.len(), 32);
        assert_eq!(tuid_from_hex(&hex), Some(tuid));
        assert_eq!(tuid_from_hex(&hex.to_lowercase()), Some(tuid));
        assert_eq!(tuid_from_hex("12"), None);
    }

    #[test]
    fn utf16_copy_truncates_and_terminates() {
        let mut buf = [1u16; 4];
        copy_to_tchar("abcdef", &mut buf);
        assert_eq!(tchar_to_string(&buf), "abc");
        assert_eq!(buf[3], 0);
        let mut buf = [1u16; 8];
        copy_to_tchar("\u{fc}x", &mut buf);
        assert_eq!(tchar_to_string(&buf), "\u{fc}x");
    }

    #[test]
    fn char8_conversion() {
        let raw: [c_char; 6] = [b'H' as c_char, b'i' as c_char, 0, b'x' as c_char, 0, 0];
        assert_eq!(char8_to_string(&raw), "Hi");
    }
}
