//! AIFF / AIFF-C metadata chunks (symphonia exposes none of them): text chunks, `MARK` markers
//! and the `INST` sustain loop, mirroring what [`crate::AiffEncoder`] writes.

use std::io::{Read, Seek, SeekFrom};

use crate::{CuePoint, LoopRegion, Metadata};

fn be_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn text(body: &[u8]) -> String {
    let end = body.iter().position(|b| *b == 0).unwrap_or(body.len());
    String::from_utf8_lossy(&body[..end]).trim_end().to_owned()
}

/// `true` if `head` starts an AIFF or AIFF-C file.
pub(crate) fn is_aiff(head: &[u8]) -> bool {
    head.len() >= 12
        && &head[0..4] == b"FORM"
        && (&head[8..12] == b"AIFF" || &head[8..12] == b"AIFC")
}

/// Reads the metadata chunks of an AIFF file. Unreadable or absent chunks yield defaults; this
/// never fails the open.
pub(crate) fn read_metadata<R: Read + Seek>(src: &mut R) -> Metadata {
    let mut meta = Metadata::default();
    let Ok(len) = src.seek(SeekFrom::End(0)) else {
        return meta;
    };
    let mut pos = 12u64;
    let mut markers: Vec<(u16, u64, String)> = Vec::new();
    let mut sustain: Option<(u16, u16)> = None;
    while pos + 8 <= len {
        let mut h = [0u8; 8];
        if src.seek(SeekFrom::Start(pos)).is_err() || src.read_exact(&mut h).is_err() {
            break;
        }
        let size = u64::from(u32::from_be_bytes([h[4], h[5], h[6], h[7]]));
        let id = [h[0], h[1], h[2], h[3]];
        let wanted = matches!(
            &id,
            b"NAME" | b"AUTH" | b"ANNO" | b"(c) " | b"MARK" | b"INST"
        );
        if wanted && size <= 4 * 1024 * 1024 && pos + 8 + size <= len {
            let mut body = vec![0u8; usize::try_from(size).unwrap_or(0)];
            if src.read_exact(&mut body).is_err() {
                break;
            }
            match &id {
                b"NAME" => meta.tags.push(("title".to_owned(), text(&body))),
                b"AUTH" => meta.tags.push(("artist".to_owned(), text(&body))),
                b"ANNO" => meta.tags.push(("comment".to_owned(), text(&body))),
                b"(c) " => meta.tags.push(("copyright".to_owned(), text(&body))),
                b"MARK" => {
                    let count = be_u16(&body, 0).unwrap_or(0);
                    let mut at = 2usize;
                    for _ in 0..count {
                        let (Some(mid), Some(mpos)) = (be_u16(&body, at), be_u32(&body, at + 2))
                        else {
                            break;
                        };
                        let n = usize::from(body.get(at + 6).copied().unwrap_or(0));
                        let name = body
                            .get(at + 7..at + 7 + n)
                            .map(|b| String::from_utf8_lossy(b).into_owned())
                            .unwrap_or_default();
                        markers.push((mid, u64::from(mpos), name));
                        // Pascal string: count byte + text, padded to an even total length.
                        at += 6 + (1 + n + ((1 + n) & 1));
                    }
                }
                _ => {
                    // baseNote, detune, lowNote, highNote, lowVel, highVel, gain, sustain, release
                    if let Some(note) = body.first().copied().filter(|n| *n <= 127) {
                        meta.root_key = Some(note);
                    }
                    if let (Some(mode), Some(begin), Some(end)) =
                        (be_u16(&body, 8), be_u16(&body, 10), be_u16(&body, 12))
                        && mode != 0
                    {
                        sustain = Some((begin, end));
                    }
                }
            }
        }
        pos += 8 + size + (size & 1);
    }
    let find = |id: u16| markers.iter().find(|m| m.0 == id).map(|m| m.1);
    let mut loop_ids = Vec::new();
    if let Some((b, e)) = sustain
        && let (Some(start), Some(end)) = (find(b), find(e))
        && end > start
    {
        meta.loops.push(LoopRegion { start, end });
        loop_ids = vec![b, e];
    }
    for (id, frame, label) in markers {
        if !loop_ids.contains(&id) {
            meta.cues.push(CuePoint { frame, label });
        }
    }
    meta
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use hyperion_core::AudioBuffer;

    use super::*;
    use crate::{AudioEncoder, Dither, EncoderConfig, FileFormat, SampleEncoding};

    #[test]
    fn writer_metadata_round_trips_through_open() {
        let meta = Metadata {
            tags: vec![
                ("title".to_owned(), "Kick".to_owned()),
                ("artist".to_owned(), "KOS".to_owned()),
            ],
            root_key: Some(48),
            loops: vec![LoopRegion {
                start: 100,
                end: 900,
            }],
            cues: vec![CuePoint {
                frame: 5,
                label: "a".to_owned(),
            }],
            ..Metadata::default()
        };
        let cfg = EncoderConfig {
            format: FileFormat::Aiff,
            sample_rate: 44_100,
            channels: 1,
            encoding: SampleEncoding::Int { bits: 16 },
            quality: None,
            dither: Dither::None,
            metadata: meta.clone(),
        };
        let mut cur = Cursor::new(Vec::new());
        let mut enc = crate::AiffEncoder::new(&mut cur, &cfg).unwrap();
        enc.write(&AudioBuffer::new(1, 1000).view()).unwrap();
        Box::new(enc).finish().unwrap();
        let dec = crate::open_reader(Cursor::new(cur.into_inner()), Some("aif")).unwrap();
        let got = &dec.info().metadata;
        assert_eq!(got.loops, meta.loops);
        assert_eq!(got.cues, meta.cues);
        assert_eq!(got.root_key, Some(48));
        assert!(got.tags.contains(&("title".to_owned(), "Kick".to_owned())));
        assert!(got.tags.contains(&("artist".to_owned(), "KOS".to_owned())));
    }

    #[test]
    fn plain_aiff_has_no_metadata() {
        let mut cur = Cursor::new(Vec::new());
        let cfg = EncoderConfig {
            format: FileFormat::Aiff,
            sample_rate: 44_100,
            channels: 1,
            encoding: SampleEncoding::Int { bits: 16 },
            quality: None,
            dither: Dither::None,
            metadata: Metadata::default(),
        };
        let mut enc = crate::AiffEncoder::new(&mut cur, &cfg).unwrap();
        enc.write(&AudioBuffer::new(1, 10).view()).unwrap();
        Box::new(enc).finish().unwrap();
        let m = read_metadata(&mut Cursor::new(cur.into_inner()));
        assert!(m.loops.is_empty() && m.cues.is_empty() && m.tags.is_empty());
    }
}
