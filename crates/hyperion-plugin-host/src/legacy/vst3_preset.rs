//! `.vst3preset` files and Steinberg's `.vstpreset` (the same container):
//! the Steinberg preset container, all integers little-endian:
//!
//! ```text
//! 0   "VST3"
//! 4   i32 version (1)
//! 8   class id: 32 ASCII hex digits (the canonical UID text)
//! 40  i64 offset of the chunk list
//! 48  chunk data ...
//! L   "List" | i32 count | count x ( 4-byte id | i64 offset | i64 size )
//! ```
//!
//! Chunks: `Comp` (the component's `getState` stream, required), `Cont` (the edit controller's
//! `getState` stream), `Info` (XML metadata) and others, which are kept as they are. A preset
//! written by a host or by the plug-in vendor has `Comp`, `Cont`, `List` in that order after
//! the header; [`encode`] writes exactly that.
//!
//! The legacy host validated every file before a plug-in saw it ([`validate`]): at least 56 and
//! at most 1 GiB, magic and version, hex class id, the list inside the file after the header,
//! 1 to 128 entries that fit, every chunk inside the file, no chunk overlapping the list or
//! another chunk, exactly one non-empty `Comp`, at most one `Cont`. Files are loaded and saved
//! as they are; [`to_state`] and [`from_state`] convert to and from the plug-in state of a
//! project ([`super::Vst3StateBlob`]). Control thread only.

use std::path::Path;

use super::Vst3StateBlob;
use super::known_plugins::atomic_replace_data;
use crate::presets::PresetError;

/// File extension the legacy host wrote (without the dot).
pub const EXTENSION: &str = "vst3preset";

/// Steinberg's own extension for the same container (hosts and vendors).
pub const STEINBERG_EXTENSION: &str = "vstpreset";

/// `true` for a file name with either extension (case-insensitive).
pub fn is_preset_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        e.eq_ignore_ascii_case(EXTENSION) || e.eq_ignore_ascii_case(STEINBERG_EXTENSION)
    })
}

/// Header size: magic, version, class id, list offset.
pub const HEADER_BYTES: usize = 48;

/// Largest preset accepted.
pub const MAX_BYTES: u64 = 1 << 30;

/// Most chunk-list entries accepted.
pub const MAX_CHUNKS: u32 = 128;

/// Component state chunk.
pub const COMPONENT: [u8; 4] = *b"Comp";
/// Edit-controller state chunk.
pub const CONTROLLER: [u8; 4] = *b"Cont";
/// Metadata chunk (XML).
pub const INFO: [u8; 4] = *b"Info";

const LIST: [u8; 4] = *b"List";
const ENTRY_BYTES: u64 = 20;

/// One chunk-list entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkEntry {
    /// Chunk id.
    pub id: [u8; 4],
    /// Offset from the start of the file.
    pub offset: u64,
    /// Size in bytes.
    pub size: u64,
}

/// A validated preset's directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vst3PresetInfo {
    /// Class id, upper case.
    pub class_id: String,
    /// Chunk list in file order.
    pub chunks: Vec<ChunkEntry>,
}

impl Vst3PresetInfo {
    /// The bytes of the first chunk `id` of `preset` (the bytes this info was validated from).
    pub fn chunk<'a>(&self, preset: &'a [u8], id: [u8; 4]) -> Option<&'a [u8]> {
        let entry = self.chunks.iter().find(|c| c.id == id)?;
        let start = usize::try_from(entry.offset).ok()?;
        let end = start.checked_add(usize::try_from(entry.size).ok()?)?;
        preset.get(start..end)
    }
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(b)
}

fn damaged() -> PresetError {
    PresetError::DamagedVst3Preset
}

/// Checks `preset` with the legacy rules and returns its directory.
///
/// # Errors
/// [`PresetError::DamagedVst3Preset`].
pub fn validate(preset: &[u8]) -> Result<Vst3PresetInfo, PresetError> {
    let size = preset.len() as u64;
    if !(56..=MAX_BYTES).contains(&size) {
        return Err(damaged());
    }
    if preset[..4] != *b"VST3" || le32(preset, 4) != 1 {
        return Err(damaged());
    }
    let class = &preset[8..40];
    if !class.iter().all(u8::is_ascii_hexdigit) {
        return Err(damaged());
    }
    let directory = le64(preset, 40);
    if directory < HEADER_BYTES as u64 || directory > size - 8 {
        return Err(damaged());
    }
    // In range: `directory <= size - 8`.
    let dir = usize::try_from(directory).map_err(|_| damaged())?;
    if preset[dir..dir + 4] != LIST {
        return Err(damaged());
    }
    let count = u64::from(le32(preset, dir + 4));
    if count == 0 || count > u64::from(MAX_CHUNKS) || count > (size - directory - 8) / ENTRY_BYTES {
        return Err(damaged());
    }
    let directory_end = directory + 8 + count * ENTRY_BYTES;
    let mut chunks: Vec<ChunkEntry> = Vec::new();
    let (mut component, mut controller) = (false, false);
    for i in 0..count {
        // Inside the file: checked against `count` above.
        let at = dir + 8 + usize::try_from(i * ENTRY_BYTES).map_err(|_| damaged())?;
        let id = [preset[at], preset[at + 1], preset[at + 2], preset[at + 3]];
        let offset = le64(preset, at + 4);
        let length = le64(preset, at + 12);
        if offset < HEADER_BYTES as u64 || offset > size || length > size - offset {
            return Err(damaged());
        }
        let end = offset + length;
        if length > 0 && offset < directory_end && end > directory {
            return Err(damaged());
        }
        let overlaps = chunks.iter().any(|p| {
            let p_end = p.offset + p.size;
            length > 0 && offset < p_end && end > p.offset && p_end > p.offset
        });
        if overlaps {
            return Err(damaged());
        }
        if id == COMPONENT {
            if component || length == 0 {
                return Err(damaged());
            }
            component = true;
        }
        if id == CONTROLLER {
            if controller {
                return Err(damaged());
            }
            controller = true;
        }
        chunks.push(ChunkEntry {
            id,
            offset,
            size: length,
        });
    }
    if !component {
        return Err(damaged());
    }
    Ok(Vst3PresetInfo {
        class_id: String::from_utf8_lossy(class).to_ascii_uppercase(),
        chunks,
    })
}

/// The preset a host writes for a plug-in: header, `Comp`, `Cont` (when given), `List`.
///
/// # Errors
/// [`PresetError::DamagedVst3Preset`] when `class_id` is not 32 hex digits or `component` is
/// empty.
pub fn encode(
    class_id: &str,
    component: &[u8],
    controller: Option<&[u8]>,
) -> Result<Vec<u8>, PresetError> {
    if class_id.len() != 32
        || !class_id.bytes().all(|b| b.is_ascii_hexdigit())
        || component.is_empty()
    {
        return Err(PresetError::DamagedVst3Preset);
    }
    let mut out =
        Vec::with_capacity(HEADER_BYTES + component.len() + controller.map_or(0, <[u8]>::len) + 48);
    out.extend_from_slice(b"VST3");
    out.extend_from_slice(&1i32.to_le_bytes());
    out.extend_from_slice(class_id.to_ascii_uppercase().as_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    let mut entries = Vec::new();
    for (id, data) in [(COMPONENT, Some(component)), (CONTROLLER, controller)] {
        if let Some(data) = data {
            entries.push((id, out.len() as u64, data.len() as u64));
            out.extend_from_slice(data);
        }
    }
    let list = out.len() as u64;
    out[40..48].copy_from_slice(&list.to_le_bytes());
    out.extend_from_slice(&LIST);
    out.extend_from_slice(&u32::try_from(entries.len()).unwrap_or(0).to_le_bytes());
    for (id, offset, size) in entries {
        out.extend_from_slice(&id);
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
    }
    if out.len() as u64 > MAX_BYTES {
        return Err(PresetError::DamagedVst3Preset);
    }
    Ok(out)
}

/// The class id and the plug-in state of a preset (component and controller streams).
///
/// # Errors
/// As [`validate`].
pub fn to_state(preset: &[u8]) -> Result<(String, Vst3StateBlob), PresetError> {
    let info = validate(preset)?;
    let blob = Vst3StateBlob {
        component: info.chunk(preset, COMPONENT).map(<[u8]>::to_vec),
        controller: info.chunk(preset, CONTROLLER).map(<[u8]>::to_vec),
    };
    Ok((info.class_id, blob))
}

/// A preset of `class_id` from a plug-in state.
///
/// # Errors
/// [`PresetError::DamagedVst3Preset`] when the state has no component stream.
pub fn from_state(class_id: &str, state: &Vst3StateBlob) -> Result<Vec<u8>, PresetError> {
    let component = state
        .component
        .as_deref()
        .ok_or(PresetError::DamagedVst3Preset)?;
    encode(class_id, component, state.controller.as_deref())
}

/// Canonical class-id text of a class id given in memory order (`com_compatible`: the Windows
/// GUID layout, whose first three fields are little-endian). The text is the same on every
/// platform.
pub fn class_id_with(cid: &[u8; 16], com_compatible: bool) -> String {
    let head: [u8; 8] = if com_compatible {
        [
            cid[3], cid[2], cid[1], cid[0], cid[5], cid[4], cid[7], cid[6],
        ]
    } else {
        [
            cid[0], cid[1], cid[2], cid[3], cid[4], cid[5], cid[6], cid[7],
        ]
    };
    head.iter()
        .chain(&cid[8..])
        .map(|b| format!("{b:02X}"))
        .collect()
}

/// [`class_id_with`] in this platform's layout.
pub fn class_id(cid: &[u8; 16]) -> String {
    class_id_with(cid, cfg!(target_os = "windows"))
}

/// Canonical class-id text of a VST3 [`crate::PluginDescriptor::id`] (memory-order hex).
pub fn class_id_of_descriptor(id: &str) -> Option<String> {
    let id = id.trim();
    if id.len() != 32 || !id.is_ascii() {
        return None;
    }
    let mut cid = [0u8; 16];
    for (i, b) in cid.iter_mut().enumerate() {
        *b = u8::from_str_radix(&id[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(class_id(&cid))
}

/// Reads and validates a preset file.
///
/// # Errors
/// [`PresetError::Unreadable`] for a missing or unreadable file,
/// [`PresetError::Vst3PresetSize`] for an empty one or one over 1 GiB, otherwise as
/// [`validate`].
pub fn load(path: &Path) -> Result<Vec<u8>, PresetError> {
    let len = std::fs::metadata(path)
        .map_err(|_| PresetError::Unreadable)?
        .len();
    if len == 0 || len > MAX_BYTES {
        return Err(PresetError::Vst3PresetSize);
    }
    let bytes = std::fs::read(path).map_err(|_| PresetError::Unreadable)?;
    validate(&bytes)?;
    Ok(bytes)
}

/// Validates `preset` and writes it atomically (no backup, as in the legacy host).
///
/// # Errors
/// As [`validate`], or [`PresetError::Io`].
pub fn save(path: &Path, preset: &[u8]) -> Result<(), PresetError> {
    validate(preset)?;
    atomic_replace_data(path, preset, false).map_err(PresetError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLASS: &str = "0123456789ABCDEF0011223344556677";

    /// Laid out by hand as the Steinberg preset writer does (independent of `encode`).
    fn golden(component: &[u8], controller: &[u8], info: Option<&[u8]>) -> Vec<u8> {
        let mut out = b"VST3".to_vec();
        out.extend_from_slice(&[1, 0, 0, 0]);
        out.extend_from_slice(CLASS.as_bytes());
        out.extend_from_slice(&[0; 8]);
        let mut list = Vec::new();
        let mut chunk = |id: &[u8; 4], data: &[u8], out: &mut Vec<u8>| {
            list.extend_from_slice(id);
            list.extend_from_slice(&(out.len() as u64).to_le_bytes());
            list.extend_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(data);
        };
        chunk(b"Comp", component, &mut out);
        chunk(b"Cont", controller, &mut out);
        if let Some(info) = info {
            chunk(b"Info", info, &mut out);
        }
        let at = out.len() as u64;
        out[40..48].copy_from_slice(&at.to_le_bytes());
        out.extend_from_slice(b"List");
        let count = 2 + u32::from(info.is_some());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&list);
        out
    }

    #[test]
    fn steinberg_layout_round_trips() {
        let file = golden(b"component state", b"controller", None);
        let (class, state) = to_state(&file).unwrap();
        assert_eq!(class, CLASS);
        assert_eq!(state.component.as_deref(), Some(&b"component state"[..]));
        assert_eq!(state.controller.as_deref(), Some(&b"controller"[..]));
        assert_eq!(from_state(&class, &state).unwrap(), file);
        // Through the project state container and back.
        let blob = Vst3StateBlob::decode(&state.encode()).unwrap();
        assert_eq!(from_state(&class, &blob).unwrap(), file);
        // Lower-case class ids are accepted and reported upper case.
        let lower = file
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (8..40).contains(&i) {
                    b.to_ascii_lowercase()
                } else {
                    b
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(validate(&lower).unwrap().class_id, CLASS);
        // Empty controller stream: a zero-size `Cont` chunk.
        let empty = golden(b"component state", b"", None);
        let (_, state) = to_state(&empty).unwrap();
        assert_eq!(state.controller.as_deref(), Some(&b""[..]));
        assert_eq!(from_state(CLASS, &state).unwrap(), empty);
    }

    #[test]
    fn legacy_validation_rules() {
        let good = golden(b"component state", b"controller", Some(b"<MetaInfo/>"));
        let info = validate(&good).unwrap();
        assert_eq!(info.chunks.len(), 3);
        assert_eq!(info.chunk(&good, INFO), Some(&b"<MetaInfo/>"[..]));
        let damaged = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = good.clone();
            edit(&mut bytes);
            validate(&bytes).is_err()
        };
        let list = usize::try_from(le64(&good, 40)).unwrap();
        assert!(damaged(&|b| b[0] = b'X'), "magic");
        assert!(damaged(&|b| b[4] = 2), "version");
        assert!(damaged(&|b| b[8] = b'G'), "class id");
        assert!(damaged(&|b| b.truncate(55)), "too short");
        assert!(
            damaged(&|b| b[40..48].copy_from_slice(&40u64.to_le_bytes())),
            "list in header"
        );
        assert!(damaged(&|b| b[list] = b'l'), "list magic");
        assert!(
            damaged(&|b| b[list + 4..list + 8].copy_from_slice(&0u32.to_le_bytes())),
            "empty"
        );
        assert!(
            damaged(&|b| b[list + 4..list + 8].copy_from_slice(&4u32.to_le_bytes())),
            "count"
        );
        // First entry (Comp): offset into the header, size past the end, empty, duplicate.
        let entry = list + 8;
        assert!(damaged(
            &|b| b[entry + 4..entry + 12].copy_from_slice(&8u64.to_le_bytes())
        ));
        assert!(damaged(
            &|b| b[entry + 12..entry + 20].copy_from_slice(&1000u64.to_le_bytes())
        ));
        assert!(damaged(
            &|b| b[entry + 12..entry + 20].copy_from_slice(&0u64.to_le_bytes())
        ));
        assert!(
            damaged(&|b| b[entry + 20..entry + 24].copy_from_slice(b"Comp")),
            "two Comp"
        );
        // Second entry (Cont) overlapping Comp.
        assert!(damaged(
            &|b| b[entry + 24..entry + 32].copy_from_slice(&50u64.to_le_bytes())
        ));
        // No Comp at all.
        assert!(damaged(&|b| b[entry..entry + 4].copy_from_slice(b"Prog")));
        // A chunk over the list.
        let over = u64::try_from(list).unwrap();
        assert!(damaged(
            &|b| b[entry + 44..entry + 52].copy_from_slice(&over.to_le_bytes())
        ));
        assert!(encode("XYZ", b"c", None).is_err());
        assert!(encode(CLASS, b"", None).is_err());
    }

    /// As in 1.x: every truncated prefix of a valid
    /// preset (length 0 up to one byte short) is refused, by the validation and by the state
    /// conversion that loads it.
    #[test]
    fn every_truncated_prefix_is_refused() {
        let good = golden(b"component state", b"controller", Some(b"<MetaInfo/>"));
        assert!(validate(&good).is_ok());
        for len in 0..good.len() {
            assert!(validate(&good[..len]).is_err(), "prefix of {len} bytes");
            assert!(to_state(&good[..len]).is_err(), "prefix of {len} bytes");
        }
    }

    #[test]
    fn class_id_text() {
        // INLINE_UID (0x01234567, 0x89ABCDEF, 0x00112233, 0x44556677) in both layouts.
        let com = [
            0x67, 0x45, 0x23, 0x01, 0xAB, 0x89, 0xEF, 0xCD, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55,
            0x66, 0x77,
        ];
        let plain = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55,
            0x66, 0x77,
        ];
        assert_eq!(class_id_with(&com, true), CLASS);
        assert_eq!(class_id_with(&plain, false), CLASS);
        let id: String = if cfg!(target_os = "windows") {
            com
        } else {
            plain
        }
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
        assert_eq!(class_id_of_descriptor(&id).as_deref(), Some(CLASS));
        assert_eq!(class_id_of_descriptor("12"), None);
    }

    #[test]
    fn files_keep_their_bytes() {
        let dir = std::env::temp_dir().join(format!("hyp-vst3preset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("Init.{EXTENSION}"));
        let file = golden(b"component state", b"controller", Some(b"<MetaInfo/>"));
        save(&path, &file).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), file);
        assert_eq!(load(&path).unwrap(), file);
        assert!(save(&path, b"VST3 nonsense").is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            file,
            "a bad preset is never written"
        );
        std::fs::write(&path, b"").unwrap();
        assert!(matches!(load(&path), Err(PresetError::Vst3PresetSize)));
        assert_eq!(
            PresetError::Vst3PresetSize.to_string(),
            "The VST3 preset is empty or too large."
        );
        assert!(matches!(
            load(&dir.join("missing.vst3preset")),
            Err(PresetError::Unreadable)
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
