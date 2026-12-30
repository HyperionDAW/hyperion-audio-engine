//! Ogg Opus decoding on libopus.
//!
//! Behaviour matches the legacy reader: output is always 48 kHz, the header pre-skip is dropped,
//! the final page granule truncates the end, and the header output gain (Q7.8 dB) is applied.
//! Unlike the legacy reader (which decoded everything into RAM, 20 minute cap, stereo only) this
//! decoder streams, seeks through an Ogg page index and keeps every channel. Like the legacy reader
//! it decodes mapping family 0 (mono/stereo) and every other family through its channel mapping
//! table (family 1 = Vorbis surround order up to 7.1, 255 = unordered), on libopus' multistream
//! decoder; the legacy reader then kept only the first two channels.

use std::io::{Read, Seek, SeekFrom};

use hyperion_core::AudioViewMut;

use crate::{
    AudioDecoder, AudioFileError, AudioFileInfo, ChannelOrder, FileFormat, Metadata,
    SampleEncoding, tags,
};

/// Opus always decodes at 48 kHz.
const OPUS_RATE: u32 = 48_000;
/// Longest Opus frame: 120 ms.
const MAX_FRAME: usize = 5760;
/// Decoder warm-up after a seek (spec recommends 80 ms).
const PREROLL: u64 = 3840;

fn io_err(e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(e.to_string())
}

fn corrupt(msg: &str) -> AudioFileError {
    AudioFileError::Corrupt(msg.to_owned())
}

#[derive(Debug, Clone, Copy)]
struct PageIndexEntry {
    /// File offset of the page header.
    offset: u64,
    /// Granule position at the end of the page (`>= 0`).
    granule: u64,
    /// The page continues a packet begun on the previous page.
    continued: bool,
}

struct PageHeader {
    continued: bool,
    granule: i64,
    serial: u32,
    segments: Vec<u8>,
    /// Bytes of the header (27 + segment table).
    header_len: u64,
}

fn read_page_header<R: Read>(src: &mut R) -> Result<Option<PageHeader>, AudioFileError> {
    let mut h = [0u8; 27];
    let mut got = 0;
    while got < h.len() {
        match src.read(&mut h[got..]).map_err(|e| io_err(&e))? {
            0 => break,
            n => got += n,
        }
    }
    if got == 0 {
        return Ok(None);
    }
    if got < h.len() || &h[0..4] != b"OggS" {
        return Err(corrupt("invalid Ogg page header"));
    }
    let nseg = usize::from(h[26]);
    let mut segments = vec![0u8; nseg];
    src.read_exact(&mut segments).map_err(|e| io_err(&e))?;
    let mut g = [0u8; 8];
    g.copy_from_slice(&h[6..14]);
    Ok(Some(PageHeader {
        continued: h[5] & 1 != 0,
        granule: i64::from_le_bytes(g),
        serial: u32::from_le_bytes([h[14], h[15], h[16], h[17]]),
        segments,
        header_len: 27 + nseg as u64,
    }))
}

struct Head {
    channels: usize,
    pre_skip: u64,
    gain: f32,
    family: u8,
    streams: u8,
    coupled: u8,
    /// Output channel -> decoded stream channel (255 = silent), `channels` entries.
    mapping: Vec<u8>,
}

fn parse_head(p: &[u8]) -> Result<Head, AudioFileError> {
    if p.len() < 19 || &p[0..8] != b"OpusHead" {
        return Err(corrupt("missing OpusHead"));
    }
    if p[8] >> 4 != 0 {
        return Err(AudioFileError::UnsupportedFormat(
            "unsupported OpusHead version".to_owned(),
        ));
    }
    let channels = usize::from(p[9]);
    let pre_skip = u64::from(u16::from_le_bytes([p[10], p[11]]));
    let gain_q8 = i16::from_le_bytes([p[16], p[17]]);
    let family = p[18];
    if channels == 0 || (family == 0 && channels > 2) || (family == 1 && channels > 8) {
        return Err(AudioFileError::UnsupportedFormat(format!(
            "Opus mapping family {family} with {channels} channels"
        )));
    }
    let (streams, coupled, mapping) = if family == 0 {
        (1, u8::from(channels == 2), (0..p[9]).collect())
    } else {
        // RFC 7845 5.1.1: stream count, coupled count, then one mapping byte per channel.
        let table = p
            .get(19..21 + channels)
            .ok_or_else(|| corrupt("truncated Opus channel mapping table"))?;
        let (streams, coupled) = (table[0], table[1]);
        let decoded = u16::from(streams) + u16::from(coupled);
        let mapping = table[2..].to_vec();
        if streams == 0
            || coupled > streams
            || decoded > 255
            || mapping.iter().any(|&m| m != 255 && u16::from(m) >= decoded)
        {
            return Err(corrupt("invalid Opus channel mapping table"));
        }
        (streams, coupled, mapping)
    };
    Ok(Head {
        channels,
        pre_skip,
        // 10^(gain / (20 * 256))
        gain: 10f32.powf(f32::from(gain_q8) / (20.0 * 256.0)),
        family,
        streams,
        coupled,
        mapping,
    })
}

fn parse_tags(p: &[u8], out: &mut Metadata) {
    fn u32_at(b: &[u8], at: usize) -> Option<usize> {
        let v = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?);
        usize::try_from(v).ok()
    }
    if p.len() < 12 || &p[0..8] != b"OpusTags" {
        return;
    }
    let Some(vendor) = u32_at(p, 8) else { return };
    let mut at = 12usize.saturating_add(vendor);
    let Some(count) = u32_at(p, at) else { return };
    at += 4;
    for _ in 0..count.min(4096) {
        let Some(len) = u32_at(p, at) else { return };
        at += 4;
        let Some(raw) = p.get(at..at.saturating_add(len)) else {
            return;
        };
        at += len;
        let text = String::from_utf8_lossy(raw);
        if let Some((k, v)) = text.split_once('=') {
            out.tags.push((k.to_owned(), v.to_owned()));
        }
    }
}

/// Opus packet decoder for containers other than Ogg (Matroska/WebM `A_OPUS`, whose
/// CodecPrivate is the same `OpusHead`). The container supplies the packets and timestamps; this
/// only turns packets into planar 48 kHz samples with the header output gain applied.
pub(crate) struct OpusPacketDecoder {
    head: Head,
    decoder: opus::MSDecoder,
    pcm: Vec<f32>,
}

impl OpusPacketDecoder {
    /// Builds the decoder from an `OpusHead`.
    ///
    /// # Errors
    /// As [`OpusDecoder::new`] for the header; `Corrupt` if libopus rejects the layout.
    pub(crate) fn new(opus_head: &[u8]) -> Result<Self, AudioFileError> {
        let head = parse_head(opus_head)?;
        let decoder = opus::MSDecoder::new(OPUS_RATE, head.streams, head.coupled, &head.mapping)
            .map_err(|e| AudioFileError::Corrupt(format!("libopus: {e}")))?;
        let pcm = vec![0.0; MAX_FRAME * head.channels];
        Ok(Self { head, decoder, pcm })
    }

    /// Output channels.
    pub(crate) fn channels(&self) -> usize {
        self.head.channels
    }

    /// Encoder delay in 48 kHz frames, dropped from the start of the decoded stream.
    pub(crate) fn pre_skip(&self) -> u64 {
        self.head.pre_skip
    }

    /// Decodes one packet into `planes` (resized to the decoded frame count; one plane per
    /// channel). Returns the frame count.
    ///
    /// # Errors
    /// `Corrupt` if libopus rejects the packet.
    pub(crate) fn decode(
        &mut self,
        data: &[u8],
        planes: &mut [Vec<f32>],
    ) -> Result<usize, AudioFileError> {
        let n = self
            .decoder
            .decode_float(data, &mut self.pcm, false)
            .map_err(|e| AudioFileError::Corrupt(format!("libopus: {e}")))?;
        let ch = self.head.channels;
        let gain = self.head.gain;
        for (c, plane) in planes.iter_mut().enumerate() {
            plane.resize(n, 0.0);
            if c < ch {
                for (i, s) in plane.iter_mut().enumerate() {
                    *s = self.pcm[i * ch + c] * gain;
                }
            } else {
                plane.fill(0.0);
            }
        }
        Ok(n)
    }

    /// Clears the decoder state (after a seek).
    ///
    /// # Errors
    /// `Corrupt` if libopus fails to reset.
    pub(crate) fn reset(&mut self) -> Result<(), AudioFileError> {
        self.decoder
            .reset_state()
            .map_err(|e| AudioFileError::Corrupt(format!("libopus: {e}")))
    }
}

/// Streaming Ogg Opus decoder.
pub struct OpusDecoder<R: Read + Seek + Send = std::fs::File> {
    src: R,
    info: AudioFileInfo,
    head: Head,
    decoder: opus::MSDecoder,
    /// Pages carrying audio, in file order.
    index: Vec<PageIndexEntry>,
    serial: u32,
    /// Next page to read (index into `index`).
    next_page: usize,
    /// Packet reassembly across pages.
    packet: Vec<u8>,
    /// Complete packets of the current page not yet decoded.
    page_packets: std::collections::VecDeque<Vec<u8>>,
    /// Granule position (48 kHz frames including pre-skip) of the next decoded frame.
    granule: u64,
    /// Output frame (after pre-skip) the caller receives next.
    pos: u64,
    total: u64,
    pcm: Vec<f32>,
    pcm_frames: usize,
    pcm_off: usize,
    /// Frames to drop from the decoded stream before delivering (pre-skip / seek alignment).
    skip: u64,
}

impl<R: Read + Seek + Send> std::fmt::Debug for OpusDecoder<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusDecoder")
            .field("info", &self.info)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek + Send> OpusDecoder<R> {
    /// Opens an Ogg Opus stream.
    ///
    /// # Errors
    /// `Corrupt` for broken Ogg/Opus headers or mapping tables, `UnsupportedFormat` for an unknown
    /// header version or a channel count the mapping family does not allow.
    pub fn new(mut src: R) -> Result<Self, AudioFileError> {
        src.seek(SeekFrom::Start(0)).map_err(|e| io_err(&e))?;
        let first = read_page_header(&mut src)?.ok_or_else(|| corrupt("empty Ogg stream"))?;
        let serial = first.serial;
        let body_len: u64 = first.segments.iter().map(|s| u64::from(*s)).sum();
        let mut body = vec![0u8; usize::try_from(body_len).unwrap_or(0)];
        src.read_exact(&mut body).map_err(|e| io_err(&e))?;
        let head = parse_head(&body)?;

        // Index every page: header-only reads, bodies are skipped. The tags packet (page 2+) is
        // read in full to extract metadata.
        let mut metadata = Metadata::default();
        let mut index = Vec::new();
        let mut pos = first.header_len + body_len;
        let mut tags_packet: Vec<u8> = Vec::new();
        let mut tags_done = false;
        let mut last_granule: Option<u64> = None;
        loop {
            src.seek(SeekFrom::Start(pos)).map_err(|e| io_err(&e))?;
            let Some(h) = read_page_header(&mut src).or_else(|e| match e {
                // Trailing garbage after the last page is ignored.
                AudioFileError::Corrupt(_) => Ok(None),
                other => Err(other),
            })?
            else {
                break;
            };
            let blen: u64 = h.segments.iter().map(|s| u64::from(*s)).sum();
            if h.serial == serial {
                if !tags_done {
                    let mut b = vec![0u8; usize::try_from(blen).unwrap_or(0)];
                    src.read_exact(&mut b).map_err(|e| io_err(&e))?;
                    tags_packet.extend_from_slice(&b);
                    // The tags packet ends at the first segment shorter than 255.
                    if h.segments.last().is_some_and(|s| *s < 255) {
                        parse_tags(&tags_packet, &mut metadata);
                        tags_done = true;
                        // Audio starts on the next page (a page cannot mix tags and audio).
                        pos += h.header_len + blen;
                        continue;
                    }
                } else if h.granule >= 0 {
                    let granule = u64::try_from(h.granule).unwrap_or(0);
                    index.push(PageIndexEntry {
                        offset: pos,
                        granule,
                        continued: h.continued,
                    });
                    last_granule = Some(granule);
                }
            }
            pos += h.header_len + blen;
        }
        let total = last_granule
            .ok_or_else(|| corrupt("Opus stream has no audio pages"))?
            .saturating_sub(head.pre_skip);

        // Family 0 runs through the multistream decoder too (one stream, identity mapping), so
        // every layout shares one code path, as in the legacy reader.
        let decoder = opus::MSDecoder::new(OPUS_RATE, head.streams, head.coupled, &head.mapping)
            .map_err(|e| {
                AudioFileError::Corrupt(format!(
                    "libopus (family {}, {} streams): {e}",
                    head.family, head.streams
                ))
            })?;
        tags::finalize(&mut metadata);
        let info = AudioFileInfo {
            format: FileFormat::Opus,
            sample_rate: OPUS_RATE,
            channels: u16::from(u8::try_from(head.channels).unwrap_or(u8::MAX)),
            frames: Some(total),
            encoding: SampleEncoding::Compressed,
            metadata,
        };
        let chans = head.channels;
        let mut dec = Self {
            src,
            info,
            head,
            decoder,
            index,
            serial,
            next_page: 0,
            packet: Vec::new(),
            page_packets: std::collections::VecDeque::new(),
            granule: 0,
            pos: 0,
            total,
            pcm: vec![0.0; MAX_FRAME * chans],
            pcm_frames: 0,
            pcm_off: 0,
            skip: 0,
        };
        dec.restart_at_page(0, 0)?;
        dec.skip = dec.head.pre_skip;
        Ok(dec)
    }

    /// Positions the page reader at `next_page` and resets decoding state; `granule` is the
    /// granule position of the first packet that will be decoded.
    fn restart_at_page(&mut self, next_page: usize, granule: u64) -> Result<(), AudioFileError> {
        self.next_page = next_page;
        self.granule = granule;
        self.packet.clear();
        self.page_packets.clear();
        self.pcm_frames = 0;
        self.pcm_off = 0;
        self.skip = 0;
        self.decoder
            .reset_state()
            .map_err(|e| AudioFileError::Corrupt(format!("libopus: {e}")))?;
        Ok(())
    }

    /// Loads the next audio page and splits it into packets. Returns `false` at the end.
    fn load_page(&mut self) -> Result<bool, AudioFileError> {
        let Some(entry) = self.index.get(self.next_page).copied() else {
            return Ok(false);
        };
        self.next_page += 1;
        self.src
            .seek(SeekFrom::Start(entry.offset))
            .map_err(|e| io_err(&e))?;
        let h = read_page_header(&mut self.src)?.ok_or_else(|| corrupt("page vanished"))?;
        let blen: usize = h.segments.iter().map(|s| usize::from(*s)).sum();
        let mut body = vec![0u8; blen];
        self.src.read_exact(&mut body).map_err(|e| io_err(&e))?;
        // A continued packet whose beginning we never saw (decoding resumed mid-stream) is dropped.
        let mut drop_first = h.continued && self.packet.is_empty();
        self.page_packets.clear();
        let mut start = 0usize;
        let mut cur = 0usize;
        for seg in &h.segments {
            cur += usize::from(*seg);
            if *seg < 255 {
                if drop_first {
                    drop_first = false;
                } else {
                    let mut full = std::mem::take(&mut self.packet);
                    full.extend_from_slice(&body[start..cur]);
                    self.page_packets.push_back(full);
                }
                start = cur;
            }
        }
        if start < cur && !drop_first {
            self.packet.extend_from_slice(&body[start..cur]);
        }
        Ok(true)
    }

    /// Decodes the next packet into `pcm`. `false` at end of stream.
    fn decode_next(&mut self) -> Result<bool, AudioFileError> {
        loop {
            let Some(packet) = self.page_packets.pop_front() else {
                if !self.load_page()? {
                    return Ok(false);
                }
                continue;
            };
            let frames = self.decode_packet(&packet)?;
            if frames > 0 {
                self.pcm_frames = frames;
                self.pcm_off = 0;
                return Ok(true);
            }
        }
    }

    fn decode_packet(&mut self, data: &[u8]) -> Result<usize, AudioFileError> {
        let n = self
            .decoder
            .decode_float(data, &mut self.pcm, false)
            .map_err(|e| AudioFileError::Corrupt(format!("libopus: {e}")))?;
        let gain = self.head.gain;
        if (gain - 1.0).abs() > f32::EPSILON {
            for s in &mut self.pcm[..n * self.head.channels] {
                *s *= gain;
            }
        }
        Ok(n)
    }
}

impl<R: Read + Seek + Send> AudioDecoder for OpusDecoder<R> {
    fn info(&self) -> &AudioFileInfo {
        &self.info
    }

    fn channel_order(&self) -> ChannelOrder {
        if self.head.family == 1 {
            ChannelOrder::Vorbis
        } else {
            ChannelOrder::Wave
        }
    }

    fn seek(&mut self, frame: u64) -> Result<(), AudioFileError> {
        if frame > self.total {
            return Err(AudioFileError::SeekOutOfRange(frame));
        }
        if frame == self.pos {
            return Ok(());
        }
        let target = frame + self.head.pre_skip;
        let wanted = target.saturating_sub(PREROLL);
        // Last page whose end granule is <= wanted: decoding resumes at the page after it.
        let mut after = self.index.partition_point(|e| e.granule <= wanted);
        // Never resume in the middle of a packet: back up to a page that starts a fresh one.
        while after > 0 && after < self.index.len() && self.index[after].continued {
            after -= 1;
        }
        let (page, granule) = if after == 0 {
            (0, 0)
        } else {
            (after, self.index[after - 1].granule)
        };
        self.restart_at_page(page, granule)?;
        self.pos = frame;
        self.skip = target.saturating_sub(granule);
        Ok(())
    }

    fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError> {
        let want = usize::try_from(self.total.saturating_sub(self.pos))
            .map_or(out.frames(), |r| r.min(out.frames()));
        let chans = self.head.channels;
        let n_out = out.num_channels();
        let mut done = 0;
        while done < want {
            if self.pcm_off >= self.pcm_frames && !self.decode_next()? {
                break;
            }
            let avail = self.pcm_frames - self.pcm_off;
            if self.skip > 0 {
                let drop = usize::try_from(self.skip).map_or(avail, |s| s.min(avail));
                self.pcm_off += drop;
                self.skip -= drop as u64;
                self.granule += drop as u64;
                continue;
            }
            let n = avail.min(want - done);
            for ch in 0..n_out {
                let dst = &mut out.channel_mut(ch)[done..done + n];
                if ch < chans {
                    for (i, d) in dst.iter_mut().enumerate() {
                        *d = self.pcm[(self.pcm_off + i) * chans + ch];
                    }
                } else {
                    dst.fill(0.0);
                }
            }
            self.pcm_off += n;
            self.granule += n as u64;
            done += n;
        }
        self.pos += done as u64;
        let _ = self.serial;
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_possible_wrap
    )]

    use super::*;
    use crate::ogg::OggWriter;
    use hyperion_core::AudioBuffer;
    use std::io::Cursor;

    fn head(channels: u8, family: u8, table: &[u8]) -> Vec<u8> {
        let mut h = b"OpusHead".to_vec();
        h.push(1);
        h.push(channels);
        h.extend_from_slice(&312u16.to_le_bytes());
        h.extend_from_slice(&48_000u32.to_le_bytes());
        h.extend_from_slice(&0i16.to_le_bytes());
        h.push(family);
        h.extend_from_slice(table);
        h
    }

    /// 5.1 in Vorbis order (L, C, R, Ls, Rs, LFE): streams 4, coupled 2 (L/R and Ls/Rs).
    const SURROUND_TABLE: [u8; 8] = [4, 2, 0, 4, 1, 2, 3, 5];

    fn tone_hz(ch: usize) -> f64 {
        300.0 + 170.0 * ch as f64
    }

    /// Writes a family-1 Ogg Opus stream of `frames` frames with a distinct tone per channel.
    fn surround_file(frames: usize) -> Vec<u8> {
        const FRAME: usize = 960;
        let channels = 6;
        let mut enc = opus::MSEncoder::new(
            OPUS_RATE,
            SURROUND_TABLE[0],
            SURROUND_TABLE[1],
            &SURROUND_TABLE[2..],
            opus::Application::Audio,
        )
        .unwrap();
        let pre_skip = 312u64;
        let mut ogg = OggWriter::new(Cursor::new(Vec::new()), 77);
        ogg.push(&head(6, 1, &SURROUND_TABLE), 0).unwrap();
        ogg.flush(false).unwrap();
        let mut tags = b"OpusTags".to_vec();
        tags.extend_from_slice(&4u32.to_le_bytes());
        tags.extend_from_slice(b"test");
        tags.extend_from_slice(&0u32.to_le_bytes());
        ogg.push(&tags, 0).unwrap();
        ogg.flush(false).unwrap();
        let mut packet = vec![0u8; 8000];
        let mut pcm = vec![0f32; FRAME * channels];
        let total = pre_skip as usize + frames;
        let mut done = 0usize;
        while done < total {
            for i in 0..FRAME {
                for ch in 0..channels {
                    let t = (done + i) as f64 / 48_000.0;
                    pcm[i * channels + ch] =
                        (0.3 * (2.0 * std::f64::consts::PI * tone_hz(ch) * t).sin()) as f32;
                }
            }
            let n = enc.encode_float(&pcm, &mut packet).unwrap();
            done += FRAME;
            let granule = if done >= total { total } else { done };
            ogg.push(&packet[..n], granule as i64).unwrap();
        }
        ogg.flush(true).unwrap();
        ogg.finish().unwrap().into_inner()
    }

    /// Amplitude of `hz` in `x` (single-bin DFT).
    fn level(x: &[f32], hz: f64) -> f64 {
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (i, s) in x.iter().enumerate() {
            let w = 2.0 * std::f64::consts::PI * hz * i as f64 / 48_000.0;
            re += f64::from(*s) * w.cos();
            im += f64::from(*s) * w.sin();
        }
        2.0 * (re * re + im * im).sqrt() / x.len() as f64
    }

    #[test]
    fn family_one_surround_keeps_every_channel_in_order() {
        let frames = 48_000;
        let bytes = surround_file(frames);
        let mut dec = OpusDecoder::new(Cursor::new(bytes)).unwrap();
        assert_eq!(dec.info().channels, 6);
        assert_eq!(dec.channel_order(), ChannelOrder::Vorbis);
        assert_eq!(dec.info().frames, Some(frames as u64));
        let mut buf = AudioBuffer::new(6, frames);
        let mut got = 0;
        loop {
            let mut view = buf.view_mut();
            let mut part = view.slice_mut(got..frames);
            let n = dec.read(&mut part).unwrap();
            if n == 0 {
                break;
            }
            got += n;
        }
        assert_eq!(got, frames);
        // Skip the codec warm-up; each output channel carries its own tone and not its
        // neighbours' (the mapping table was honoured).
        for ch in 0..6 {
            let x = &buf.channel(ch)[4800..];
            let own = level(x, tone_hz(ch));
            assert!(own > 0.2, "ch{ch} own tone {own}");
            for other in (0..6).filter(|o| *o != ch) {
                let leak = level(x, tone_hz(other));
                assert!(leak < own * 0.1, "ch{ch} leaks tone of ch{other}: {leak}");
            }
        }
        // Seeking stays within the stream and lands on the right channel content.
        dec.seek(24_000).unwrap();
        let mut part = AudioBuffer::new(6, 9600);
        let n = dec.read(&mut part.view_mut()).unwrap();
        assert_eq!(n, 9600);
        assert!(level(part.channel(5), tone_hz(5)) > 0.2);
    }

    #[test]
    fn family_zero_still_decodes_mono_and_stereo_heads() {
        let h = parse_head(&head(2, 0, &[])).unwrap();
        assert_eq!(
            (h.streams, h.coupled, h.mapping.as_slice()),
            (1, 1, &[0, 1][..])
        );
        let h = parse_head(&head(1, 0, &[])).unwrap();
        assert_eq!(
            (h.streams, h.coupled, h.mapping.as_slice()),
            (1, 0, &[0][..])
        );
    }

    #[test]
    fn family_255_and_silent_channels_are_accepted() {
        // 3 unordered channels from 2 mono streams, the last channel silent (255).
        let h = parse_head(&head(3, 255, &[2, 0, 0, 1, 255])).unwrap();
        assert_eq!((h.streams, h.coupled), (2, 0));
        assert_eq!(h.mapping, [0, 1, 255]);
    }

    #[test]
    fn malformed_mapping_tables_are_rejected_without_panicking() {
        let corrupt_err = |p: &[u8]| matches!(parse_head(p), Err(AudioFileError::Corrupt(_)));
        let unsupported =
            |p: &[u8]| matches!(parse_head(p), Err(AudioFileError::UnsupportedFormat(_)));
        // Table missing or cut short.
        assert!(corrupt_err(&head(6, 1, &[])));
        assert!(corrupt_err(&head(6, 1, &SURROUND_TABLE[..7])));
        // Zero streams, more coupled than streams, mapping past the decoded channels.
        assert!(corrupt_err(&head(2, 1, &[0, 0, 0, 1])));
        assert!(corrupt_err(&head(2, 1, &[1, 2, 0, 1])));
        assert!(corrupt_err(&head(2, 1, &[1, 0, 0, 1])));
        // More than 255 decoded channels.
        let mut big = vec![200, 200];
        big.extend(std::iter::repeat_n(0, 9));
        assert!(corrupt_err(&head(9, 255, &big)));
        // Channel counts the family does not allow.
        assert!(unsupported(&head(0, 0, &[])));
        assert!(unsupported(&head(3, 0, &[])));
        assert!(unsupported(&head(9, 1, &[5, 4, 0, 1, 2, 3, 4, 5, 6, 7, 8])));
        // Random truncations of a valid surround head never panic.
        let full = head(6, 1, &SURROUND_TABLE);
        for len in 0..full.len() {
            let _ = parse_head(&full[..len]);
        }
    }

    #[test]
    fn a_truncated_surround_file_errors_or_ends_early() {
        let bytes = surround_file(9600);
        for cut in [30usize, 60, 120, bytes.len() / 2, bytes.len() - 7] {
            if let Ok(mut dec) = OpusDecoder::new(Cursor::new(bytes[..cut].to_vec())) {
                let mut buf = AudioBuffer::new(6, 4096);
                for _ in 0..8 {
                    match dec.read(&mut buf.view_mut()) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        }
    }
}
