//! Parsing and serialization of the metadata chunks of the WAV family.

use std::collections::BTreeMap;

use crate::{CuePoint, LoopRegion, Metadata};

/// Tag key: BWF `Description`.
pub const TAG_BWF_DESCRIPTION: &str = "bwf.description";
/// Tag key: BWF `Originator`.
pub const TAG_BWF_ORIGINATOR: &str = "bwf.originator";
/// Tag key: BWF `OriginatorReference`.
pub const TAG_BWF_ORIGINATOR_REF: &str = "bwf.originator_reference";
/// Tag key: BWF `OriginationDate` (`yyyy-mm-dd`).
pub const TAG_BWF_DATE: &str = "bwf.origination_date";
/// Tag key: BWF `OriginationTime` (`hh-mm-ss`).
pub const TAG_BWF_TIME: &str = "bwf.origination_time";
/// Tag key: BWF `CodingHistory`.
pub const TAG_BWF_CODING_HISTORY: &str = "bwf.coding_history";
/// Tag key: raw iXML document.
pub const TAG_IXML: &str = "ixml";
/// Tag key: International Standard Recording Code (12 characters, no hyphens), carried in an
/// `axml` chunk as an EBU Core identifier (EBU Tech 3352).
pub const TAG_ISRC: &str = "isrc";
/// Tag key: ACID beat count.
pub const TAG_ACID_BEATS: &str = "acid.beats";
/// Tag key: ACID one-shot flag (`1`/`0`).
pub const TAG_ACID_ONESHOT: &str = "acid.oneshot";

/// RIFF INFO four-character codes and the tag keys they map to.
const INFO_KEYS: [(&[u8; 4], &str); 9] = [
    (b"INAM", "title"),
    (b"IART", "artist"),
    (b"ICMT", "comment"),
    (b"ICRD", "date"),
    (b"IGNR", "genre"),
    (b"ISFT", "software"),
    (b"ICOP", "copyright"),
    (b"IPRD", "album"),
    (b"ITRK", "track"),
];

fn le_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le_f32(b: &[u8], at: usize) -> Option<f32> {
    Some(f32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Decodes a NUL-terminated / space-padded fixed text field.
fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim_end().to_owned()
}

/// Accumulates metadata from the chunks seen while walking a file.
#[derive(Default)]
pub(super) struct MetaCollector {
    meta: Metadata,
    cue_frames: Vec<(u32, u64)>,
    cue_labels: BTreeMap<u32, String>,
    smpl_root: Option<u8>,
    acid_root: Option<u8>,
}

impl MetaCollector {
    /// Feeds one chunk (`id` is the four-character code, `body` the chunk payload).
    pub(super) fn chunk(&mut self, id: [u8; 4], body: &[u8]) {
        match &id {
            b"bext" => self.bext(body),
            b"smpl" => self.smpl(body),
            b"cue " => self.cue(body),
            b"acid" => self.acid(body),
            b"iXML" => {
                let xml = text(body);
                if !xml.is_empty() {
                    self.meta.tags.push((TAG_IXML.to_owned(), xml));
                }
            }
            b"LIST" => self.list(body),
            b"axml" => {
                if let Some(isrc) = isrc_from_axml(&text(body)) {
                    self.meta.tags.push((TAG_ISRC.to_owned(), isrc));
                }
            }
            _ => {}
        }
    }

    fn bext(&mut self, b: &[u8]) {
        if b.len() < 346 {
            return;
        }
        let fields = [
            (TAG_BWF_DESCRIPTION, &b[0..256]),
            (TAG_BWF_ORIGINATOR, &b[256..288]),
            (TAG_BWF_ORIGINATOR_REF, &b[288..320]),
            (TAG_BWF_DATE, &b[320..330]),
            (TAG_BWF_TIME, &b[330..338]),
        ];
        for (key, raw) in fields {
            let value = text(raw);
            if !value.is_empty() {
                self.meta.tags.push((key.to_owned(), value));
            }
        }
        if let (Some(lo), Some(hi)) = (le_u32(b, 338), le_u32(b, 342)) {
            self.meta.bwf_time_reference = Some(u64::from(lo) | (u64::from(hi) << 32));
        }
        if b.len() > 602 {
            let history = text(&b[602..]);
            if !history.is_empty() {
                self.meta
                    .tags
                    .push((TAG_BWF_CODING_HISTORY.to_owned(), history));
            }
        }
    }

    fn smpl(&mut self, b: &[u8]) {
        let (Some(note), Some(count)) = (le_u32(b, 12), le_u32(b, 28)) else {
            return;
        };
        if note <= 127 {
            self.smpl_root = u8::try_from(note).ok();
        }
        for i in 0..count.min(1024) as usize {
            let at = 36 + i * 24;
            let (Some(start), Some(end)) = (le_u32(b, at + 8), le_u32(b, at + 12)) else {
                break;
            };
            // `end` is the last frame of the loop (inclusive); LoopRegion.end is exclusive.
            self.meta.loops.push(LoopRegion {
                start: u64::from(start),
                end: u64::from(end) + 1,
            });
        }
    }

    fn cue(&mut self, b: &[u8]) {
        let Some(count) = le_u32(b, 0) else { return };
        for i in 0..count.min(65_536) as usize {
            let at = 4 + i * 24;
            let (Some(id), Some(offset)) = (le_u32(b, at), le_u32(b, at + 20)) else {
                break;
            };
            self.cue_frames.push((id, u64::from(offset)));
        }
    }

    fn acid(&mut self, b: &[u8]) {
        let (Some(flags), Some(root)) = (le_u32(b, 0), le_u16(b, 4)) else {
            return;
        };
        self.meta.tags.push((
            TAG_ACID_ONESHOT.to_owned(),
            u8::from(flags & 0x01 != 0).to_string(),
        ));
        if flags & 0x02 != 0 && root <= 127 {
            self.acid_root = u8::try_from(root).ok();
        }
        if let Some(beats) = le_u32(b, 12)
            && beats > 0
        {
            self.meta
                .tags
                .push((TAG_ACID_BEATS.to_owned(), beats.to_string()));
        }
        if let Some(tempo) = le_f32(b, 20)
            && tempo.is_finite()
            && tempo > 0.0
        {
            self.meta.tempo_bpm = Some(f64::from(tempo));
        }
    }

    fn list(&mut self, b: &[u8]) {
        let Some(form) = b.get(0..4) else { return };
        let mut at = 4;
        while at + 8 <= b.len() {
            let id: [u8; 4] = b[at..at + 4].try_into().unwrap_or([0; 4]);
            let size = le_u32(b, at + 4).unwrap_or(0) as usize;
            let body_end = (at + 8 + size).min(b.len());
            let body = &b[at + 8..body_end];
            if form == b"INFO" {
                if let Some((_, key)) = INFO_KEYS.iter().find(|(code, _)| **code == id) {
                    let value = text(body);
                    if !value.is_empty() {
                        self.meta.tags.push(((*key).to_owned(), value));
                    }
                }
            } else if form == b"adtl"
                && &id == b"labl"
                && let Some(cue_id) = le_u32(body, 0)
            {
                self.cue_labels.insert(cue_id, text(&body[4..]));
            }
            at += 8 + size + (size & 1);
        }
    }

    pub(super) fn finish(mut self) -> Metadata {
        for (id, frame) in self.cue_frames {
            self.meta.cues.push(CuePoint {
                frame,
                label: self.cue_labels.remove(&id).unwrap_or_default(),
            });
        }
        self.meta.root_key = self.acid_root.or(self.smpl_root);
        self.meta
    }
}

fn pad_to(out: &mut Vec<u8>, len: usize) {
    out.resize(len, 0);
}

fn put_text(out: &mut Vec<u8>, value: &str, width: usize) {
    let bytes = value.as_bytes();
    let n = bytes.len().min(width);
    out.extend_from_slice(&bytes[..n]);
    pad_to(out, out.len() + (width - n));
}

fn tag<'a>(m: &'a Metadata, key: &str) -> Option<&'a str> {
    m.tags
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&u32::try_from(body.len()).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(body);
    if body.len() & 1 == 1 {
        out.push(0);
    }
}

fn frame_u32(frame: u64) -> u32 {
    u32::try_from(frame).unwrap_or(u32::MAX)
}

/// Serializes the chunks that describe `m` (everything that goes before `data`) of a file at
/// `sample_rate`. Returns an empty vector for empty metadata.
pub(super) fn serialize(m: &Metadata, sample_rate: u32) -> Vec<u8> {
    let mut out = Vec::new();

    let has_bwf =
        m.bwf_time_reference.is_some() || m.tags.iter().any(|(k, _)| k.starts_with("bwf."));
    if has_bwf {
        let mut b = Vec::with_capacity(602);
        put_text(&mut b, tag(m, TAG_BWF_DESCRIPTION).unwrap_or(""), 256);
        put_text(&mut b, tag(m, TAG_BWF_ORIGINATOR).unwrap_or(""), 32);
        put_text(&mut b, tag(m, TAG_BWF_ORIGINATOR_REF).unwrap_or(""), 32);
        put_text(&mut b, tag(m, TAG_BWF_DATE).unwrap_or(""), 10);
        put_text(&mut b, tag(m, TAG_BWF_TIME).unwrap_or(""), 8);
        let t = m.bwf_time_reference.unwrap_or(0);
        b.extend_from_slice(&u32::try_from(t & 0xFFFF_FFFF).unwrap_or(0).to_le_bytes());
        b.extend_from_slice(&u32::try_from(t >> 32).unwrap_or(0).to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes()); // BWF version 1
        pad_to(&mut b, 602); // UMID, loudness and reserved fields
        b.extend_from_slice(tag(m, TAG_BWF_CODING_HISTORY).unwrap_or("").as_bytes());
        push_chunk(&mut out, b"bext", &b);
    }

    let mut info = Vec::new();
    for (code, key) in INFO_KEYS {
        if let Some(value) = tag(m, key) {
            let mut body = value.as_bytes().to_vec();
            body.push(0);
            push_chunk(&mut info, code, &body);
        }
    }
    if !info.is_empty() {
        let mut list = b"INFO".to_vec();
        list.extend_from_slice(&info);
        push_chunk(&mut out, b"LIST", &list);
    }

    if !m.loops.is_empty() || m.root_key.is_some() {
        let mut b = Vec::new();
        // Manufacturer, product, sample period (ns per frame, rounded, as the legacy game export
        // sets it), unity note, pitch fraction, SMPTE format and offset.
        let rate = u64::from(sample_rate.max(1));
        let period = u32::try_from((2_000_000_000 + rate) / (2 * rate)).unwrap_or(u32::MAX);
        for v in [
            0u32,
            0,
            period,
            u32::from(m.root_key.unwrap_or(60)),
            0,
            0,
            0,
        ] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&u32::try_from(m.loops.len()).unwrap_or(0).to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        for (i, l) in m.loops.iter().enumerate() {
            let last = l.end.saturating_sub(1).max(l.start);
            for v in [
                u32::try_from(i).unwrap_or(0),
                0,
                frame_u32(l.start),
                frame_u32(last),
                0,
                0,
            ] {
                b.extend_from_slice(&v.to_le_bytes());
            }
        }
        push_chunk(&mut out, b"smpl", &b);
    }

    if !m.cues.is_empty() {
        let mut b = Vec::new();
        b.extend_from_slice(&u32::try_from(m.cues.len()).unwrap_or(0).to_le_bytes());
        for (i, c) in m.cues.iter().enumerate() {
            let id = u32::try_from(i + 1).unwrap_or(0);
            b.extend_from_slice(&id.to_le_bytes());
            b.extend_from_slice(&frame_u32(c.frame).to_le_bytes());
            b.extend_from_slice(b"data");
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&frame_u32(c.frame).to_le_bytes());
        }
        push_chunk(&mut out, b"cue ", &b);

        let mut adtl = b"adtl".to_vec();
        for (i, c) in m.cues.iter().enumerate() {
            if !c.label.is_empty() {
                let mut body = u32::try_from(i + 1).unwrap_or(0).to_le_bytes().to_vec();
                body.extend_from_slice(c.label.as_bytes());
                body.push(0);
                push_chunk(&mut adtl, b"labl", &body);
            }
        }
        if adtl.len() > 4 {
            push_chunk(&mut out, b"LIST", &adtl);
        }
    }

    if m.tempo_bpm.is_some() || tag(m, TAG_ACID_BEATS).is_some() {
        let mut b = Vec::with_capacity(24);
        let oneshot = tag(m, TAG_ACID_ONESHOT) == Some("1");
        let flags = u32::from(oneshot) | if m.root_key.is_some() { 0x02 } else { 0 };
        b.extend_from_slice(&flags.to_le_bytes());
        b.extend_from_slice(&u16::from(m.root_key.unwrap_or(0)).to_le_bytes());
        b.extend_from_slice(&0x8000u16.to_le_bytes());
        b.extend_from_slice(&0f32.to_le_bytes());
        let beats: u32 = tag(m, TAG_ACID_BEATS)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        b.extend_from_slice(&beats.to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        #[allow(clippy::cast_possible_truncation)]
        let tempo = m.tempo_bpm.unwrap_or(0.0) as f32;
        b.extend_from_slice(&tempo.to_le_bytes());
        push_chunk(&mut out, b"acid", &b);
    }

    if let Some(xml) = tag(m, TAG_IXML) {
        push_chunk(&mut out, b"iXML", xml.as_bytes());
    }
    if let Some(isrc) = tag(m, TAG_ISRC).filter(|s| !s.is_empty()) {
        push_chunk(&mut out, b"axml", axml_with_isrc(isrc).as_bytes());
    }
    out
}

/// The `axml` document that names `isrc` as the recording's identifier, in the EBU Core form
/// of EBU Tech 3352 (identifier `ISRC:<code>`, format label ISRC).
fn axml_with_isrc(isrc: &str) -> String {
    let code: String = isrc.chars().filter(char::is_ascii_alphanumeric).collect();
    format!(
        "<ebucore:ebuCoreMain xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:ebucore=\"urn:ebu:metadata-schema:ebuCore_2012\">\
         <ebucore:coreMetadata>\
         <ebucore:identifier typeLabel=\"GUID\" typeDefinition=\"Globally Unique Identifier\" \
         formatLabel=\"ISRC\" formatDefinition=\"International Standard Recording Code\" \
         formatLink=\"http://www.ebu.ch/metadata/cs/ebu_IdentifierTypeCodeCS.xml#3.7\">\
         <dc:identifier>ISRC:{code}</dc:identifier>\
         </ebucore:identifier>\
         </ebucore:coreMetadata>\
         </ebucore:ebuCoreMain>"
    )
}

/// The first `ISRC:` identifier of an `axml` document, without the prefix.
fn isrc_from_axml(xml: &str) -> Option<String> {
    const OPEN: &str = "<dc:identifier>";
    let mut rest = xml;
    while let Some(at) = rest.find(OPEN) {
        rest = &rest[at + OPEN.len()..];
        let end = rest.find('<').unwrap_or(rest.len());
        if let Some(code) = rest[..end].trim().strip_prefix("ISRC:") {
            let code = code.trim();
            if !code.is_empty() {
                return Some(code.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod isrc_tests {
    use super::*;

    #[test]
    fn an_isrc_tag_writes_an_axml_identifier_and_reads_back() {
        let m = Metadata {
            tags: vec![(TAG_ISRC.to_owned(), "USRC17607839".to_owned())],
            ..Metadata::default()
        };
        let bytes = serialize(&m, 48_000);
        assert_eq!(&bytes[0..4], b"axml");
        let size = le_u32(&bytes, 4).unwrap() as usize;
        let body = &bytes[8..8 + size];
        assert!(
            String::from_utf8_lossy(body)
                .contains("<dc:identifier>ISRC:USRC17607839</dc:identifier>")
        );
        let mut c = MetaCollector::default();
        c.chunk(*b"axml", body);
        let read = c.finish();
        assert_eq!(
            read.tags,
            vec![(TAG_ISRC.to_owned(), "USRC17607839".to_owned())]
        );
    }

    #[test]
    fn an_axml_without_an_isrc_gives_no_tag() {
        assert_eq!(
            isrc_from_axml("<dc:identifier>UMID:123</dc:identifier>"),
            None
        );
        assert_eq!(isrc_from_axml(""), None);
        assert_eq!(
            isrc_from_axml(
                "<a><dc:identifier>x</dc:identifier><dc:identifier> ISRC:GBAYE0000001 </dc:identifier></a>"
            ),
            Some("GBAYE0000001".to_owned())
        );
        let none = Metadata::default();
        assert!(serialize(&none, 48_000).is_empty());
    }
}
