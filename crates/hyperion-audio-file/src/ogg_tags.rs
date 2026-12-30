//! In-place rewrite of the comment header of an Ogg Vorbis or Ogg Opus file (loop tags, BPM, title,
//! ...) without touching the audio: the header pages are rebuilt, every later page is copied with a
//! fresh sequence number and CRC, and the result replaces the file atomically.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::AudioFileError;
use crate::ogg::OggWriter;

fn io_err(e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(e.to_string())
}

fn corrupt(msg: &str) -> AudioFileError {
    AudioFileError::Corrupt(msg.to_owned())
}

struct Page {
    flags: u8,
    granule: i64,
    serial: u32,
    segments: Vec<u8>,
    body: Vec<u8>,
}

fn read_page<R: Read>(r: &mut R) -> Result<Option<Page>, AudioFileError> {
    let mut h = [0u8; 27];
    let mut got = 0;
    while got < h.len() {
        match r.read(&mut h[got..]).map_err(|e| io_err(&e))? {
            0 => break,
            n => got += n,
        }
    }
    if got == 0 {
        return Ok(None);
    }
    if got < h.len() || &h[0..4] != b"OggS" {
        return Err(corrupt("invalid Ogg page"));
    }
    let mut segments = vec![0u8; usize::from(h[26])];
    r.read_exact(&mut segments).map_err(|e| io_err(&e))?;
    let len: usize = segments.iter().map(|s| usize::from(*s)).sum();
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(|e| io_err(&e))?;
    let mut g = [0u8; 8];
    g.copy_from_slice(&h[6..14]);
    Ok(Some(Page {
        flags: h[5],
        granule: i64::from_le_bytes(g),
        serial: u32::from_le_bytes([h[14], h[15], h[16], h[17]]),
        segments,
        body,
    }))
}

fn le32(b: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?)).ok()
}

/// Parses a comment packet body (after its magic) into (vendor, comments).
fn parse_comments(body: &[u8]) -> Option<(Vec<u8>, Vec<String>)> {
    let vlen = le32(body, 0)?;
    let vendor = body.get(4..4 + vlen)?.to_vec();
    let mut at = 4 + vlen;
    let count = le32(body, at)?;
    at += 4;
    let mut out = Vec::new();
    for _ in 0..count.min(65_536) {
        let l = le32(body, at)?;
        at += 4;
        out.push(String::from_utf8_lossy(body.get(at..at + l)?).into_owned());
        at += l;
    }
    Some((vendor, out))
}

/// Sets (`Some`) or removes (`None`) Vorbis comments of `path`. Keys match case-insensitively;
/// existing comments not named in `edits` are kept, new ones are appended.
///
/// # Errors
/// `UnsupportedFormat` if the file is not Ogg Vorbis/Opus, its header pages mix with audio or it
/// holds more than one stream (chained songs, a picture beside the audio); `Corrupt` for broken pages, `Io` for file errors. On error the original file is untouched.
pub fn rewrite_comments(
    path: impl AsRef<Path>,
    edits: &[(&str, Option<&str>)],
) -> Result<(), AudioFileError> {
    let path = path.as_ref();
    let mut input = BufReader::new(File::open(path).map_err(|e| io_err(&e))?);
    let first = read_page(&mut input)?.ok_or_else(|| corrupt("empty file"))?;
    let (needed, magic): (usize, &[u8]) = if first.body.starts_with(b"\x01vorbis") {
        (3, b"\x03vorbis")
    } else if first.body.starts_with(b"OpusHead") {
        (2, b"OpusTags")
    } else {
        return Err(AudioFileError::UnsupportedFormat(
            "not an Ogg Vorbis or Opus file".to_owned(),
        ));
    };
    let serial = first.serial;

    // Reassemble the header packets (packet 1 is `first`'s only packet).
    let mut packets: Vec<Vec<u8>> = vec![first.body.clone()];
    let mut partial: Vec<u8> = Vec::new();
    while packets.len() < needed {
        let page = read_page(&mut input)?.ok_or_else(|| corrupt("file ends inside the headers"))?;
        if page.serial != serial {
            return Err(corrupt("interleaved streams are not supported"));
        }
        let (mut start, mut cur) = (0usize, 0usize);
        for seg in &page.segments {
            cur += usize::from(*seg);
            if *seg < 255 {
                partial.extend_from_slice(&page.body[start..cur]);
                packets.push(std::mem::take(&mut partial));
                start = cur;
                if packets.len() == needed {
                    if cur != page.body.len() {
                        return Err(AudioFileError::UnsupportedFormat(
                            "audio shares a page with the last header packet".to_owned(),
                        ));
                    }
                    break;
                }
            }
        }
        if packets.len() < needed {
            partial.extend_from_slice(&page.body[start..]);
        }
    }

    // Edit the comment packet (packet 2).
    let comment = &packets[1];
    if !comment.starts_with(magic) {
        return Err(corrupt("second packet is not a comment header"));
    }
    let tail = if magic == b"\x03vorbis" { 1 } else { 0 }; // Vorbis framing bit
    let end = comment.len().saturating_sub(tail);
    let (vendor, mut comments) = comment
        .get(magic.len()..end)
        .and_then(parse_comments)
        .ok_or_else(|| corrupt("bad comment header"))?;
    for (key, value) in edits {
        let prefix = format!("{}=", key.to_ascii_lowercase());
        comments.retain(|c| !c.to_ascii_lowercase().starts_with(&prefix));
        if let Some(v) = value {
            comments.push(format!("{key}={v}"));
        }
    }
    let mut new_comment = magic.to_vec();
    new_comment.extend_from_slice(&u32::try_from(vendor.len()).unwrap_or(0).to_le_bytes());
    new_comment.extend_from_slice(&vendor);
    new_comment.extend_from_slice(&u32::try_from(comments.len()).unwrap_or(0).to_le_bytes());
    for c in &comments {
        new_comment.extend_from_slice(&u32::try_from(c.len()).unwrap_or(0).to_le_bytes());
        new_comment.extend_from_slice(c.as_bytes());
    }
    if tail == 1 {
        new_comment.push(1);
    }

    // The copy below gives every page this stream's serial and start flag, so a page of another
    // stream would become noise in this one. Look before anything is written.
    let audio = input.stream_position().map_err(|e| io_err(&e))?;
    while let Some(page) = read_page(&mut input)? {
        if page.serial != serial || page.flags & 0x02 != 0 {
            return Err(AudioFileError::UnsupportedFormat(
                "the file holds more than one Ogg stream".to_owned(),
            ));
        }
    }
    input.seek(SeekFrom::Start(audio)).map_err(|e| io_err(&e))?;

    // Write: headers repaginated, audio pages copied.
    let tmp = path.with_extension("hyperion-tags.tmp");
    let result = (|| -> Result<(), AudioFileError> {
        let mut out = OggWriter::new(
            BufWriter::new(File::create(&tmp).map_err(|e| io_err(&e))?),
            serial,
        );
        out.push(&packets[0], 0)?;
        out.flush(false)?;
        out.push(&new_comment, 0)?;
        for p in &packets[2..] {
            out.push(p, 0)?;
        }
        out.flush(false)?; // audio must start on a fresh page
        while let Some(page) = read_page(&mut input)? {
            out.raw_page(page.flags & !0x02, page.granule, &page.segments, &page.body)?;
        }
        out.finish()?.flush().map_err(|e| io_err(&e))
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(input);
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io_err(&e)
    })
}

#[cfg(test)]
mod tests {
    use hyperion_core::AudioBuffer;

    use super::*;
    use crate::LoopRegion;

    fn decode(path: &Path) -> (Vec<f32>, crate::AudioFileInfo) {
        let mut dec = crate::open(path).unwrap();
        let info = dec.info().clone();
        let mut buf = AudioBuffer::new(usize::from(info.channels), 4096);
        let mut all = Vec::new();
        loop {
            let n = dec.read(&mut buf.view_mut()).unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf.channel(0)[..n]);
        }
        (all, info)
    }

    #[test]
    fn rewrites_comments_of_a_real_vorbis_file_without_touching_the_audio() {
        let Some(dir) = std::env::var_os("HYPERION_AUDIO_FIXTURES") else {
            return; // no folder with real files
        };
        let src = Path::new(&dir).join("voice_go.ogg");
        if !src.exists() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("hyperion_tags_{}.ogg", std::process::id()));
        std::fs::copy(&src, &tmp).unwrap();
        let (before, _) = decode(&tmp);
        rewrite_comments(
            &tmp,
            &[
                ("LOOPSTART", Some("100")),
                ("LOOPLENGTH", Some("900")),
                ("TITLE", Some("Go")),
            ],
        )
        .unwrap();
        let (after, info) = decode(&tmp);
        assert_eq!(before, after, "audio must be untouched");
        assert_eq!(
            info.metadata.loops,
            vec![LoopRegion {
                start: 100,
                end: 1000
            }]
        );
        // Second pass replaces and removes.
        rewrite_comments(
            &tmp,
            &[
                ("loopstart", Some("5")),
                ("LOOPLENGTH", None),
                ("TITLE", Some("Again")),
            ],
        )
        .unwrap();
        let (again, info) = decode(&tmp);
        assert_eq!(before, again);
        assert!(info.metadata.loops.is_empty());
        assert!(
            info.metadata
                .tags
                .iter()
                .any(|(k, v)| k == "TITLE" && v == "Again")
        );
        assert_eq!(
            info.metadata
                .tags
                .iter()
                .filter(|(k, _)| k == "TITLE")
                .count(),
            1
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn rejects_other_formats_and_leaves_files_alone() {
        let tmp =
            std::env::temp_dir().join(format!("hyperion_tags_bad_{}.ogg", std::process::id()));
        std::fs::write(&tmp, b"RIFF....WAVE").unwrap();
        assert!(rewrite_comments(&tmp, &[("A", Some("b"))]).is_err());
        assert_eq!(std::fs::read(&tmp).unwrap(), b"RIFF....WAVE");
        let _ = std::fs::remove_file(&tmp);
    }

    /// A small Ogg stream with Vorbis-looking headers; `comment` is its second packet.
    fn stream(serial: u32, comment: &[u8]) -> Vec<u8> {
        let mut out = OggWriter::new(Vec::new(), serial);
        out.push(b"\x01vorbis identification", 0).unwrap();
        out.flush(false).unwrap();
        out.push(comment, 0).unwrap();
        out.push(b"\x05vorbis setup", 0).unwrap();
        out.flush(false).unwrap();
        for i in 1..=3 {
            out.push(&[7; 300], i * 1000).unwrap();
            out.flush(i == 3).unwrap();
        }
        out.finish().unwrap()
    }

    /// Vendor "v", one comment.
    const COMMENT: &[u8] = b"\x03vorbis\x01\0\0\0v\x01\0\0\0\x07\0\0\0TITLE=A\x01";

    fn in_folder(name: &str, bytes: &[u8]) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("hyperion_tags_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.ogg");
        std::fs::write(&file, bytes).unwrap();
        (dir, file)
    }

    /// Two songs in one file (chained) or two streams side by side: refused with the file as it
    /// was. One stream is still rewritten.
    #[test]
    fn a_file_of_several_streams_is_left_alone() {
        let one = stream(5, COMMENT);
        let same_serial = [one.clone(), one.clone()].concat();
        let chained = [one.clone(), stream(6, COMMENT)].concat();
        for bytes in [&chained, &same_serial] {
            let (dir, file) = in_folder("chained", bytes);
            assert!(matches!(
                rewrite_comments(&file, &[("TITLE", Some("B"))]),
                Err(AudioFileError::UnsupportedFormat(_))
            ));
            assert!(std::fs::read(&file).unwrap() == *bytes);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing left");
            let _ = std::fs::remove_dir_all(&dir);
        }
        let (dir, file) = in_folder("single", &one);
        rewrite_comments(&file, &[("TITLE", Some("B"))]).unwrap();
        let want = stream(5, b"\x03vorbis\x01\0\0\0v\x01\0\0\0\x07\0\0\0TITLE=B\x01");
        assert!(std::fs::read(&file).unwrap() == want);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comment packet that ends right after its name, or anywhere inside, is an error.
    #[test]
    fn a_cut_comment_packet_is_an_error() {
        for len in 7..COMMENT.len() - 1 {
            let bytes = stream(5, &COMMENT[..len]);
            let (dir, file) = in_folder("cut", &bytes);
            assert!(
                matches!(
                    rewrite_comments(&file, &[("TITLE", Some("B"))]),
                    Err(AudioFileError::Corrupt(_))
                ),
                "{len} bytes"
            );
            assert!(std::fs::read(&file).unwrap() == bytes);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
