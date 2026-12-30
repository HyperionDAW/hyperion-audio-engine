//! The CRLF line ends the legacy game export saved its text files with (black-box output of the
//! legacy build, see `legacy/*.hex` and the tests).

/// Every `\n` that is not already preceded by `\r` becomes `\r\n` (a lone `\r` stays).
#[must_use]
pub fn crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 16);
    let mut previous = '\0';
    for c in text.chars() {
        if c == '\n' && previous != '\r' {
            out.push('\r');
        }
        out.push(c);
        previous = c;
    }
    out
}
