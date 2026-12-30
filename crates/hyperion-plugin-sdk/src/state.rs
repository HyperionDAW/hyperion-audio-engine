//! The saved-state envelope every SDK plug-in writes.
//!
//! Layout (little-endian): magic `HYPS`, format `u16`, plug-in state version `u32`, section count
//! `u32`, then tagged sections (`[u8; 4]` tag, `u32` length, payload). Readers skip unknown
//! sections and unknown parameter keys, so a newer writer stays loadable by an older reader and
//! the other way round.
//!
//! Sections of format 1:
//! - `PRMS`: `u32` count, then per parameter a `u16` key length, the UTF-8 key and the plain
//!   value as `f64`.
//! - `XTRA`: the plug-in's own bytes ([`crate::Plugin::save_extra`]).

use std::fmt;

/// The magic bytes at the start of a state.
pub const MAGIC: [u8; 4] = *b"HYPS";
/// The format this SDK writes.
pub const FORMAT: u16 = 1;

/// A decoded state.
///
/// ```
/// use hyperion_plugin_sdk::state::StateEnvelope;
///
/// let state = StateEnvelope {
///     plugin_version: 1,
///     params: vec![("gain".to_owned(), -6.0)],
///     extra: Vec::new(),
/// };
/// let bytes = state.encode();
/// assert_eq!(StateEnvelope::decode(&bytes)?.param("gain"), Some(-6.0));
/// # Ok::<(), hyperion_plugin_sdk::state::StateError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StateEnvelope {
    /// The plug-in state version that wrote it.
    pub plugin_version: u32,
    /// Parameter keys and plain values.
    pub params: Vec<(String, f64)>,
    /// The plug-in's own bytes.
    pub extra: Vec<u8>,
}

/// Why a state did not load.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StateError {
    /// The magic bytes are missing.
    NotAState,
    /// The bytes end inside a field.
    Truncated,
    /// A key is not UTF-8.
    BadKey,
    /// The plug-in cannot use its own bytes ([`crate::Plugin::load_extra`]).
    Refused,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAState => "not a Hyperion SDK state",
            Self::Truncated => "the state is cut short",
            Self::BadKey => "a parameter key is not UTF-8",
            Self::Refused => "the plug-in cannot use this state",
        })
    }
}

impl std::error::Error for StateError {}

fn len_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl StateEnvelope {
    /// The bytes of this state.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut params = Vec::new();
        params.extend_from_slice(&len_u32(self.params.len()).to_le_bytes());
        for (key, value) in &self.params {
            let mut end = key.len().min(usize::from(u16::MAX));
            while !key.is_char_boundary(end) {
                end -= 1;
            }
            let key = &key.as_bytes()[..end];
            params.extend_from_slice(&u16::try_from(key.len()).unwrap_or(u16::MAX).to_le_bytes());
            params.extend_from_slice(key);
            params.extend_from_slice(&value.to_le_bytes());
        }
        let mut out = Vec::with_capacity(32 + params.len() + self.extra.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&FORMAT.to_le_bytes());
        out.extend_from_slice(&self.plugin_version.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        for (tag, payload) in [(b"PRMS", &params), (b"XTRA", &self.extra)] {
            out.extend_from_slice(tag);
            out.extend_from_slice(&len_u32(payload.len()).to_le_bytes());
            out.extend_from_slice(payload);
        }
        out
    }

    /// Decodes a state of any format version (unknown sections are skipped).
    ///
    /// # Errors
    /// Missing magic, a cut field or a key that is not UTF-8.
    pub fn decode(bytes: &[u8]) -> Result<Self, StateError> {
        let mut r = Reader(bytes);
        if r.take(4).map_err(|_| StateError::NotAState)? != MAGIC {
            return Err(StateError::NotAState);
        }
        let _format = r.u16()?;
        let plugin_version = r.u32()?;
        let sections = r.u32()?;
        let mut state = Self {
            plugin_version,
            ..Self::default()
        };
        for _ in 0..sections {
            let tag = r.take(4)?;
            let len = r.u32()? as usize;
            let payload = r.take(len)?;
            match tag {
                b"PRMS" => state.params = decode_params(payload)?,
                b"XTRA" => state.extra = payload.to_vec(),
                _ => {}
            }
        }
        Ok(state)
    }

    /// The plain value saved for `key`.
    #[must_use]
    pub fn param(&self, key: &str) -> Option<f64> {
        self.params.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
    }
}

fn decode_params(payload: &[u8]) -> Result<Vec<(String, f64)>, StateError> {
    let mut r = Reader(payload);
    let count = r.u32()?;
    let mut out = Vec::with_capacity(count.min(4096) as usize);
    for _ in 0..count {
        let len = usize::from(r.u16()?);
        let key = std::str::from_utf8(r.take(len)?).map_err(|_| StateError::BadKey)?;
        let value = f64::from_le_bytes(r.array()?);
        out.push((key.to_owned(), value));
    }
    Ok(out)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], StateError> {
        if self.0.len() < n {
            return Err(StateError::Truncated);
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], StateError> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u16(&mut self) -> Result<u16, StateError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, StateError> {
        Ok(u32::from_le_bytes(self.array()?))
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::float_cmp,
        reason = "test code: exact expected values"
    )]
    use super::*;

    #[test]
    fn round_trip_and_forward_compatibility() {
        let state = StateEnvelope {
            plugin_version: 3,
            params: vec![("gain".into(), -6.5), ("mode".into(), 2.0)],
            extra: b"tables".to_vec(),
        };
        let bytes = state.encode();
        assert_eq!(&bytes[..4], b"HYPS");
        assert_eq!(StateEnvelope::decode(&bytes), Ok(state.clone()));
        assert_eq!(state.param("mode"), Some(2.0));

        // A newer writer: format 2 with an extra section the reader does not know.
        let mut newer = bytes.clone();
        newer[4..6].copy_from_slice(&2u16.to_le_bytes());
        newer[10..14].copy_from_slice(&3u32.to_le_bytes());
        newer.extend_from_slice(b"NEW!");
        newer.extend_from_slice(&2u32.to_le_bytes());
        newer.extend_from_slice(b"xy");
        assert_eq!(StateEnvelope::decode(&newer), Ok(state));
    }

    #[test]
    fn an_over_long_key_is_cut_between_characters() {
        // 1 + 2 * 32767 bytes fit; the next two-byte character crosses the limit.
        let key = format!("a{}", "\u{e9}".repeat(40_000));
        let state = StateEnvelope {
            params: vec![(key, 1.0)],
            ..StateEnvelope::default()
        };
        let back = StateEnvelope::decode(&state.encode()).expect("still a state");
        assert_eq!(back.params[0].0.len(), 65_535);
        assert_eq!(back.params[0].1, 1.0);
    }

    #[test]
    fn garbage_is_rejected() {
        assert_eq!(StateEnvelope::decode(b"nope"), Err(StateError::NotAState));
        assert_eq!(StateEnvelope::decode(b""), Err(StateError::NotAState));
        let mut cut = StateEnvelope::default().encode();
        cut.truncate(cut.len() - 1);
        assert_eq!(StateEnvelope::decode(&cut), Err(StateError::Truncated));
    }
}
