//! The iTunes gapless tag (`iTunSMPB`, a `----` atom under `moov/udta/meta/ilst`): encoder delay
//! and end padding as hex fields. Apple's encoders write gapless data only here (no edit list),
//! and symphonia's demuxer does not report it, so the decoders read it themselves.
#![cfg_attr(
    not(all(windows, feature = "aac-mf")),
    allow(dead_code, reason = "used by the Media Foundation decoder only")
)]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Largest `moov` box read (the tag sits in it; sample tables of very long files can be large).
const MOOV_LIMIT: u64 = 64 << 20;

/// `(delay, padding)` from the `iTunSMPB` tag of the MP4 file at `path`, in frames at the AAC
/// core rate. `None` when the file has no such tag.
pub(crate) fn in_file(path: &Path) -> Option<(u64, u64)> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    in_reader(&mut file, len)
}

/// [`in_file`] for an MP4 stream of `len` bytes; leaves the reader at an arbitrary position.
pub(crate) fn in_reader<R: Read + Seek>(file: &mut R, len: u64) -> Option<(u64, u64)> {
    let mut at = 0u64;
    while at.checked_add(8).is_some_and(|end| end <= len) {
        file.seek(SeekFrom::Start(at)).ok()?;
        let mut head = [0u8; 16];
        file.read_exact(&mut head[..8]).ok()?;
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let mut header = 8u64;
        if size == 1 {
            file.read_exact(&mut head[8..16]).ok()?;
            size = u64::from_be_bytes([
                head[8], head[9], head[10], head[11], head[12], head[13], head[14], head[15],
            ]);
            header = 16;
        } else if size == 0 {
            size = len - at;
        }
        if size < header {
            return None;
        }
        if &head[4..8] == b"moov" {
            let body = (size - header).min(MOOV_LIMIT);
            let mut moov = vec![0u8; usize::try_from(body).ok()?];
            file.read_exact(&mut moov).ok()?;
            return in_moov(&moov);
        }
        at = at.checked_add(size)?;
    }
    None
}

/// `(delay, padding)` from the `iTunSMPB` tag inside a `moov` box body.
pub(crate) fn in_moov(moov: &[u8]) -> Option<(u64, u64)> {
    let name = find(moov, b"iTunSMPB")?;
    let rest = &moov[name..];
    // The value follows in the next `data` box: size, "data", type, locale, then the text.
    let tag = find(rest.get(..rest.len().min(64))?, b"data")?;
    let size_at = tag.checked_sub(4)?;
    let size =
        usize::try_from(u32::from_be_bytes(rest.get(size_at..tag)?.try_into().ok()?)).ok()?;
    let text = rest.get(tag + 12..size_at.checked_add(size)?)?;
    parse(std::str::from_utf8(text).ok()?)
}

/// The tag's text: space-separated hex fields; the second is the delay, the third the padding.
pub(crate) fn parse(text: &str) -> Option<(u64, u64)> {
    let mut fields = text.split_whitespace();
    let _reserved = fields.next()?;
    let delay = u64::from_str_radix(fields.next()?, 16).ok()?;
    let padding = u64::from_str_radix(fields.next()?, 16).ok()?;
    Some((delay, padding))
}

/// Adds an `iTunSMPB` tag (no encoder delay, the end padding past `frames`) to the MP4 file at
/// `path`, which an encoder wrote whole packets into: decoders that read the tag (ours, Apple's,
/// FFmpeg) then give exactly `frames` frames. The padding is the track's coded length (the sum
/// of its `stts` entries) less `frames`.
///
/// The tag goes into `moov/udta/meta/ilst`, adding whichever of those boxes is missing (Media
/// Foundation writes an empty `ilst` when the file carries no other metadata).
///
/// Returns `Ok(false)` and leaves the file alone when the layout is not the plain one this
/// writes into: `moov` must be the last top-level box (so no chunk offset moves) and hold a
/// single track; or when the file already has the tag or there is no padding.
///
/// # Errors
/// Reading or writing the file.
pub(crate) fn write_padding_tag(path: &Path, frames: u64) -> std::io::Result<bool> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let len = file.metadata()?.len();
    // The last top-level box, and where it starts.
    let mut at = 0u64;
    let mut last = None;
    while at + 8 <= len {
        file.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 8];
        file.read_exact(&mut head)?;
        let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        if size < 8 {
            return Ok(false);
        }
        last = Some((at, size, [head[4], head[5], head[6], head[7]]));
        at += size;
    }
    let Some((moov_at, moov_size, kind)) = last else {
        return Ok(false);
    };
    if &kind != b"moov" || moov_at + moov_size != len || moov_size > MOOV_LIMIT {
        return Ok(false);
    }
    let mut moov = vec![0u8; usize::try_from(moov_size - 8).unwrap_or(0)];
    file.seek(SeekFrom::Start(moov_at + 8))?;
    file.read_exact(&mut moov)?;
    let traks = children(&moov).filter(|(k, _)| k == b"trak").count();
    if traks != 1 || find(&moov, b"iTunSMPB").is_some() {
        return Ok(false);
    }
    let Some(coded) = coded_frames(&moov) else {
        return Ok(false);
    };
    let Some(padding) = coded.checked_sub(frames).filter(|p| *p > 0) else {
        return Ok(false);
    };
    let Some(body) = with_item(&moov, &padding_item(padding, frames)) else {
        return Ok(false);
    };
    let Ok(size) = u32::try_from(body.len() + 8) else {
        return Ok(false);
    };
    file.seek(SeekFrom::Start(moov_at))?;
    file.write_all(&[&size.to_be_bytes()[..], b"moov", &body].concat())?;
    file.set_len(moov_at + u64::from(size))?;
    file.sync_all()?;
    Ok(true)
}

/// `moov`'s body with `item` added to `udta/meta/ilst`, creating the boxes that are missing.
/// `None` when an existing `meta` is malformed (shorter than its version and flags).
fn with_item(moov: &[u8], item: &[u8]) -> Option<Vec<u8>> {
    let full = |kind: &[u8; 4], body: &[u8]| boxed(kind, &[&[0u8; 4][..], body].concat());
    let hdlr = full(
        b"hdlr",
        &[&[0u8; 4][..], b"mdir", b"appl", &[0u8; 9]].concat(),
    );
    let new_meta = || full(b"meta", &[hdlr.clone(), boxed(b"ilst", item)].concat());
    // Copies `body`'s children, rebuilding the first `kind` with `edit` or appending `fresh`.
    let edit_child = |body: &[u8],
                      kind: &[u8; 4],
                      edit: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
                      fresh: Vec<u8>|
     -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(body.len() + fresh.len());
        let mut done = false;
        for (k, inner) in children(body) {
            if !done && &k == kind {
                out.extend(boxed(kind, &edit(inner)?));
                done = true;
            } else {
                out.extend(boxed(&k, inner));
            }
        }
        if !done {
            out.extend(fresh);
        }
        Some(out)
    };
    let ilst = |body: &[u8]| Some([body, item].concat());
    let meta = |body: &[u8]| {
        let (version, rest) = (body.get(..4)?, body.get(4..)?);
        let rest = edit_child(rest, b"ilst", &ilst, boxed(b"ilst", item))?;
        Some([version, &rest].concat())
    };
    let udta = |body: &[u8]| edit_child(body, b"meta", &meta, new_meta());
    edit_child(moov, b"udta", &udta, boxed(b"udta", &new_meta()))
}

/// The `----` item holding the tag: `mean` "com.apple.iTunes", `name` "iTunSMPB", `data` the
/// UTF-8 text.
fn padding_item(padding: u64, frames: u64) -> Vec<u8> {
    let text = format!(
        " 00000000 00000000 {padding:08X} {frames:016X} 00000000 00000000 00000000 00000000 \
         00000000 00000000 00000000 00000000"
    );
    let full = |kind: &[u8; 4], body: &[u8]| boxed(kind, &[&[0u8; 4][..], body].concat());
    let data = boxed(
        b"data",
        &[&1u32.to_be_bytes()[..], &[0u8; 4], text.as_bytes()].concat(),
    );
    boxed(
        b"----",
        &[
            full(b"mean", b"com.apple.iTunes"),
            full(b"name", b"iTunSMPB"),
            data,
        ]
        .concat(),
    )
}

/// `kind` around `body`, with its 32-bit size.
fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(body.len() + 8).unwrap_or(u32::MAX);
    [&size.to_be_bytes()[..], kind, body].concat()
}

/// The child boxes of a box body: `(kind, body)`. Stops at a malformed size.
fn children(body: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let head = body.get(at..at + 8)?;
        let size =
            usize::try_from(u32::from_be_bytes([head[0], head[1], head[2], head[3]])).ok()?;
        let inner = body.get(at + 8..at.checked_add(size)?)?;
        at += size;
        Some(([head[4], head[5], head[6], head[7]], inner))
    })
}

/// The first child `kind` of `body`.
fn child<'a>(body: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(body).find(|(k, _)| k == kind).map(|(_, b)| b)
}

/// Frames the track codes (sum of `count * delta` over `trak/mdia/minf/stbl/stts`), in the
/// media timescale, which for audio is the sample rate.
fn coded_frames(moov: &[u8]) -> Option<u64> {
    let stbl = [b"trak", b"mdia", b"minf", b"stbl"]
        .iter()
        .try_fold(moov, |body, kind| child(body, kind))?;
    let stts = child(stbl, b"stts")?;
    let count = u32::from_be_bytes(stts.get(4..8)?.try_into().ok()?);
    (0..usize::try_from(count).ok()?).try_fold(0u64, |sum, i| {
        let entry = stts.get(8 + i * 8..16 + i * 8)?;
        let n = u64::from(u32::from_be_bytes(entry[..4].try_into().ok()?));
        let delta = u64::from(u32::from_be_bytes(entry[4..].try_into().ok()?));
        sum.checked_add(n * delta)
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fields_are_hex_delay_then_padding() {
        let text = " 00000000 00000840 0000055A 0000000000010266 00000000 00000000";
        assert_eq!(parse(text), Some((0x840, 0x55A)));
        assert_eq!(parse(" 00000000 zz 0000055A"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn the_tag_is_found_in_an_apple_he_aac_file() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/he_aac_tone.m4a");
        // Apple's encoder: 2112 frames of priming, 1370 of padding (at the 22.05 kHz core rate).
        assert_eq!(in_file(&path), Some((2112, 1370)));
    }

    /// A file of three 1024-frame packets holding 3,000 frames: the written tag declares no
    /// delay and 72 frames of padding, and only `moov` grows. A file whose `moov` is not last
    /// is left alone.
    #[test]
    fn the_padding_tag_is_written_into_a_trailing_moov() {
        let dir = std::env::temp_dir().join(format!("hyperion-smpb-w-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stts = boxed(
            b"stts",
            &[
                &[0u8; 4][..],
                &1u32.to_be_bytes(),
                &3u32.to_be_bytes(),
                &1024u32.to_be_bytes(),
            ]
            .concat(),
        );
        let trak = [b"stbl", b"minf", b"mdia", b"trak"]
            .iter()
            .fold(stts, |body, kind| boxed(kind, &body));
        let head = [boxed(b"ftyp", b"M4A \0\0\0\0"), boxed(b"mdat", &[7u8; 40])].concat();
        let file = [head.clone(), boxed(b"moov", &trak)].concat();
        let path = dir.join("tail.m4a");
        std::fs::write(&path, &file).unwrap();
        assert!(write_padding_tag(&path, 3_000).unwrap());
        assert_eq!(in_file(&path), Some((0, 72)));
        let written = std::fs::read(&path).unwrap();
        assert_eq!(
            &written[..head.len()],
            &head[..],
            "the media data stays in place"
        );
        let moov = u32::from_be_bytes(written[head.len()..head.len() + 4].try_into().unwrap());
        assert_eq!(head.len() + moov as usize, written.len());
        // Written once: a second call finds the tag and stops.
        assert!(!write_padding_tag(&path, 3_000).unwrap());
        // Media Foundation's layout: an empty `udta/meta/ilst` and an `Xtra` box already there.
        let hdlr = boxed(b"hdlr", &[&[0u8; 8][..], b"mdir", &[0u8; 13]].concat());
        let meta = boxed(
            b"meta",
            &[&[0u8; 4][..], &hdlr, &boxed(b"ilst", &[])].concat(),
        );
        let udta = boxed(b"udta", &[meta, boxed(b"Xtra", &[])].concat());
        let mf = dir.join("mf.m4a");
        std::fs::write(
            &mf,
            [head.clone(), boxed(b"moov", &[trak.clone(), udta].concat())].concat(),
        )
        .unwrap();
        assert!(write_padding_tag(&mf, 3_000).unwrap());
        assert_eq!(in_file(&mf), Some((0, 72)));
        let written = std::fs::read(&mf).unwrap();
        let moov = &written[head.len() + 8..];
        let udta = child(moov, b"udta").unwrap();
        assert!(child(udta, b"Xtra").is_some(), "other metadata is kept");
        let ilst = child(&child(udta, b"meta").unwrap()[4..], b"ilst").unwrap();
        assert_eq!(children(ilst).count(), 1);
        // `moov` before `mdat`: the chunk offsets would move, so nothing is written.
        let front = dir.join("front.m4a");
        let file = [boxed(b"moov", &trak), boxed(b"mdat", &[7u8; 40])].concat();
        std::fs::write(&front, &file).unwrap();
        assert!(!write_padding_tag(&front, 3_000).unwrap());
        assert_eq!(std::fs::read(&front).unwrap(), file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_without_the_tag_or_with_a_broken_box_gives_none() {
        let dir = std::env::temp_dir().join(format!("hyperion-smpb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain.m4a");
        let mut moov = 16u32.to_be_bytes().to_vec();
        moov.extend_from_slice(b"moovfree");
        moov.extend_from_slice(&4u32.to_be_bytes());
        std::fs::write(&plain, &moov).unwrap();
        assert_eq!(in_file(&plain), None);
        let broken = dir.join("broken.m4a");
        std::fs::write(&broken, [0, 0, 0, 3, b'f', b't', b'y', b'p']).unwrap();
        assert_eq!(in_file(&broken), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 64-bit box size that leads to the end of the number range ends the search.
    #[test]
    fn a_box_size_past_the_number_range_gives_none() {
        for size in [u64::MAX - 16, u64::MAX - 20, u64::MAX, 1 << 63] {
            let mut file = boxed(b"ftyp", b"M4A \0\0\0\0");
            file.extend_from_slice(&1u32.to_be_bytes());
            file.extend_from_slice(b"free");
            file.extend_from_slice(&size.to_be_bytes());
            let len = file.len() as u64;
            assert_eq!(in_reader(&mut std::io::Cursor::new(file), len), None);
        }
    }
}
