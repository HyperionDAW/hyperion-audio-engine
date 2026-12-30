//! WAV family reader.

use std::io::{Read, Seek, SeekFrom};

use hyperion_core::AudioViewMut;

use super::meta::MetaCollector;
use super::{
    MAX_META_CHUNK, SUBFORMAT_TAIL, TAG_EXTENSIBLE, TAG_FLOAT, TAG_PCM, W64_RIFF, W64_TAIL,
    W64_WAVE,
};
use crate::{AudioDecoder, AudioFileError, AudioFileInfo, FileFormat, SampleEncoding};

/// Sample storage kinds supported by the WAV reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleKind {
    /// Unsigned 8-bit.
    U8,
    /// Signed 16-bit little endian.
    I16,
    /// Signed 24-bit little endian.
    I24,
    /// Signed 32-bit little endian.
    I32,
    /// IEEE float 32.
    F32,
    /// IEEE float 64.
    F64,
}

impl SampleKind {
    pub(crate) const fn bytes(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::I16 => 2,
            Self::I24 => 3,
            Self::I32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }

    fn encoding(self) -> SampleEncoding {
        match self {
            Self::U8 => SampleEncoding::Int { bits: 8 },
            Self::I16 => SampleEncoding::Int { bits: 16 },
            Self::I24 => SampleEncoding::Int { bits: 24 },
            Self::I32 => SampleEncoding::Int { bits: 32 },
            Self::F32 => SampleEncoding::Float { bits: 32 },
            Self::F64 => SampleEncoding::Float { bits: 64 },
        }
    }
}

/// Everything needed to address the sample data of a parsed WAV file.
#[derive(Debug, Clone)]
pub(crate) struct WavLayout {
    pub(crate) info: AudioFileInfo,
    pub(crate) kind: SampleKind,
    pub(crate) channels: usize,
    pub(crate) frame_bytes: usize,
    pub(crate) data_start: u64,
    pub(crate) total_frames: u64,
}

fn io_err(e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(e.to_string())
}

fn corrupt(msg: &str) -> AudioFileError {
    AudioFileError::Corrupt(msg.to_owned())
}

fn read_array<const N: usize, R: Read>(src: &mut R) -> Result<[u8; N], AudioFileError> {
    let mut buf = [0u8; N];
    src.read_exact(&mut buf).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            corrupt("unexpected end of file in WAV header")
        } else {
            io_err(&e)
        }
    })?;
    Ok(buf)
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

struct Fmt {
    tag: u16,
    channels: u16,
    rate: u32,
    block_align: u16,
    bits: u16,
}

fn parse_fmt(body: &[u8]) -> Result<Fmt, AudioFileError> {
    if body.len() < 16 {
        return Err(corrupt("fmt chunk too short"));
    }
    let mut tag = u16_at(body, 0);
    let bits = u16_at(body, 14);
    if tag == TAG_EXTENSIBLE {
        if body.len() < 40 {
            return Err(corrupt("extensible fmt chunk too short"));
        }
        if body[26..40] != SUBFORMAT_TAIL {
            return Err(AudioFileError::UnsupportedFormat(
                "WAVE_FORMAT_EXTENSIBLE with a non-KSDATAFORMAT sub-format".to_owned(),
            ));
        }
        tag = u16_at(body, 24);
    }
    Ok(Fmt {
        tag,
        channels: u16_at(body, 2),
        rate: u32_at(body, 4),
        block_align: u16_at(body, 12),
        bits,
    })
}

fn sample_kind(fmt: &Fmt) -> Result<SampleKind, AudioFileError> {
    let container_bits = if fmt.channels > 0 {
        u32::from(fmt.block_align) * 8 / u32::from(fmt.channels)
    } else {
        0
    };
    let bits = if container_bits >= u32::from(fmt.bits) && container_bits > 0 {
        container_bits
    } else {
        u32::from(fmt.bits)
    };
    match (fmt.tag, bits) {
        (TAG_PCM, 8) => Ok(SampleKind::U8),
        (TAG_PCM, 16) => Ok(SampleKind::I16),
        (TAG_PCM, 24) => Ok(SampleKind::I24),
        (TAG_PCM, 32) => Ok(SampleKind::I32),
        (TAG_FLOAT, 32) => Ok(SampleKind::F32),
        (TAG_FLOAT, 64) => Ok(SampleKind::F64),
        _ => Err(AudioFileError::UnsupportedFormat(format!(
            "WAV format tag {:#06x} with {bits}-bit samples",
            fmt.tag
        ))),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    Riff,
    Rf64,
    W64,
}

/// Most channels a file may claim. Every buffer a reader or its caller sizes by channel stays
/// small, and no real file comes near it.
const MAX_CHANNELS: u16 = 1024;

/// Whether `at..file_len` is whole chunks to the very end (the last pad byte may be missing):
/// what follows an empty `data` chunk in a finished file. Samples behind a size that was never
/// filled in do not look like this.
fn only_chunks_follow<R: Read + Seek>(
    src: &mut R,
    mut at: u64,
    file_len: u64,
) -> Result<bool, AudioFileError> {
    if at >= file_len {
        return Ok(false);
    }
    while at < file_len {
        if file_len - at < 8 {
            return Ok(false);
        }
        src.seek(SeekFrom::Start(at)).map_err(|e| io_err(&e))?;
        let h = read_array::<8, _>(src)?;
        if !h[..4].iter().all(|b| (0x20..0x7F).contains(b)) {
            return Ok(false);
        }
        let size = u64::from(u32_at(&h, 4));
        let end = at + 8 + size;
        if end > file_len {
            return Ok(false);
        }
        at = end + (size & 1);
    }
    Ok(true)
}

/// Parses the headers and metadata of a WAV-family file. The reader position is unspecified
/// afterwards. Returns `UnsupportedFormat` when the data is not a WAV the native reader handles
/// (the caller may fall back to another decoder).
pub(crate) fn parse_wav<R: Read + Seek>(src: &mut R) -> Result<WavLayout, AudioFileError> {
    let file_len = src.seek(SeekFrom::End(0)).map_err(|e| io_err(&e))?;
    src.seek(SeekFrom::Start(0)).map_err(|e| io_err(&e))?;
    let head = read_array::<16, _>(src).map_err(|_| {
        AudioFileError::UnsupportedFormat("file too short for a WAV header".to_owned())
    })?;
    let container = if &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        Container::Riff
    } else if (&head[0..4] == b"RF64" || &head[0..4] == b"BW64") && &head[8..12] == b"WAVE" {
        Container::Rf64
    } else if head == W64_RIFF {
        Container::W64
    } else {
        return Err(AudioFileError::UnsupportedFormat(
            "not a RIFF/RF64/W64 WAVE file".to_owned(),
        ));
    };

    let mut fmt: Option<Fmt> = None;
    let mut data: Option<(u64, u64)> = None; // (start, declared size; u64::MAX = unknown)
    let mut ds64: Option<(u64, u64)> = None; // (data size, sample count)
    let mut meta = MetaCollector::default();
    let mut fact_frames: Option<u64> = None;

    // Position of the first chunk header.
    let mut pos: u64 = match container {
        Container::W64 => {
            // riff GUID (16) + size (8) + wave GUID (16)
            let mut rest = [0u8; 24];
            src.read_exact(&mut rest)
                .map_err(|_| corrupt("truncated W64 header"))?;
            if rest[8..24] != W64_WAVE {
                return Err(AudioFileError::UnsupportedFormat(
                    "not a W64 WAVE file".to_owned(),
                ));
            }
            40
        }
        _ => 12,
    };

    while pos.checked_add(8).is_some_and(|end| end <= file_len) {
        src.seek(SeekFrom::Start(pos)).map_err(|e| io_err(&e))?;
        let (id, size, header_len, advance_pad): ([u8; 4], u64, u64, u64) = match container {
            Container::W64 => {
                let h = read_array::<24, _>(src)?;
                if h[4..16] != W64_TAIL {
                    // Not one of the sony-tail GUIDs (e.g. `summary list`): skip it.
                    let size = u64_at(&h, 16);
                    ([0; 4], size.saturating_sub(24), 24, 7)
                } else {
                    let size = u64_at(&h, 16);
                    ([h[0], h[1], h[2], h[3]], size.saturating_sub(24), 24, 7)
                }
            }
            _ => {
                let h = read_array::<8, _>(src)?;
                ([h[0], h[1], h[2], h[3]], u64::from(u32_at(&h, 4)), 8, 1)
            }
        };
        let body_start = pos + header_len;
        let mut size = size;
        let mut unknown_size = false;
        if &id == b"data" {
            if container == Container::Rf64 && size == 0xFFFF_FFFF {
                size = ds64.map_or(u64::MAX, |d| d.0);
            }
            let unset = match size {
                0 => container != Container::W64 && !only_chunks_follow(src, body_start, file_len)?,
                0xFFFF_FFFF | u64::MAX => container != Container::W64,
                _ => false,
            };
            if unset {
                // Streaming writers leave 0/0xFFFFFFFF: take the rest of the file.
                size = file_len.saturating_sub(body_start);
                unknown_size = true;
            }
            let avail = file_len.saturating_sub(body_start);
            let truncated = size > avail;
            let size = size.min(avail);
            if data.is_none() {
                data = Some((body_start, size));
            }
            if truncated || unknown_size {
                break;
            }
        } else if size <= MAX_META_CHUNK
            && matches!(
                &id,
                b"fmt "
                    | b"ds64"
                    | b"fact"
                    | b"bext"
                    | b"smpl"
                    | b"cue "
                    | b"acid"
                    | b"iXML"
                    | b"axml"
                    | b"LIST"
            )
        {
            let mut body = vec![0u8; usize::try_from(size).unwrap_or(0)];
            let avail = file_len.saturating_sub(body_start);
            if size <= avail {
                src.read_exact(&mut body).map_err(|e| io_err(&e))?;
                match &id {
                    b"fmt " => {
                        if fmt.is_none() {
                            fmt = Some(parse_fmt(&body)?);
                        }
                    }
                    b"ds64" if body.len() >= 24 => {
                        ds64 = Some((u64_at(&body, 8), u64_at(&body, 16)));
                    }
                    b"fact" if body.len() >= 4 => {
                        fact_frames = Some(u64::from(u32_at(&body, 0)));
                    }
                    _ => meta.chunk(id, &body),
                }
            }
        }
        // Chunks are padded to an even size (W64: to 8 bytes).
        let pad = if container == Container::W64 {
            (8 - size % 8) % 8
        } else {
            size & advance_pad
        };
        // A size past the number range (a damaged W64 or RF64 file) ends the search: `pos` must
        // never move back.
        let Some(next) = body_start
            .checked_add(size)
            .and_then(|end| end.checked_add(pad))
        else {
            break;
        };
        pos = next;
    }
    let _ = fact_frames;

    let fmt = fmt.ok_or_else(|| corrupt("missing fmt chunk"))?;
    let (data_start, data_size) = data.ok_or_else(|| corrupt("missing data chunk"))?;
    if fmt.channels == 0 || fmt.rate == 0 {
        return Err(corrupt("invalid channel count or sample rate"));
    }
    if fmt.channels > MAX_CHANNELS {
        return Err(corrupt("impossible channel count"));
    }
    let kind = sample_kind(&fmt)?;
    let channels = usize::from(fmt.channels);
    let frame_bytes = kind.bytes() * channels;
    if usize::from(fmt.block_align) != frame_bytes && fmt.block_align != 0 {
        // Trust the sample size over a bogus block alignment only when it is not a multiple.
        if usize::from(fmt.block_align) < frame_bytes {
            return Err(corrupt("block alignment smaller than one frame"));
        }
    }
    let frame_bytes_u64 = frame_bytes as u64;
    let mut total_frames = data_size / frame_bytes_u64; // partial trailing frames are dropped
    if let Some((_, sample_count)) = ds64
        && container == Container::Rf64
        && sample_count > 0
    {
        total_frames = total_frames.min(sample_count);
    }
    let format = match container {
        Container::Riff => FileFormat::Wav,
        Container::Rf64 => FileFormat::Rf64,
        Container::W64 => FileFormat::W64,
    };
    let metadata = meta.finish();
    Ok(WavLayout {
        info: AudioFileInfo {
            format,
            sample_rate: fmt.rate,
            channels: fmt.channels,
            frames: Some(total_frames),
            encoding: kind.encoding(),
            metadata,
        },
        kind,
        channels,
        frame_bytes,
        data_start,
        total_frames,
    })
}

const INT24_SCALE: f32 = 1.0 / 8_388_608.0;
const INT16_SCALE: f32 = 1.0 / 32_768.0;
const INT32_SCALE: f32 = 1.0 / 2_147_483_648.0;
const INT8_SCALE: f32 = 1.0 / 128.0;

/// Converts `frames` interleaved frames in `bytes` into planar `out` starting at frame `dst_at`.
/// Channels beyond `layout.channels` in `out` are zero-filled; surplus file channels are dropped.
pub(crate) fn convert_frames(
    layout: &WavLayout,
    bytes: &[u8],
    frames: usize,
    out: &mut AudioViewMut<'_>,
    dst_at: usize,
) {
    let fb = layout.frame_bytes;
    let cb = layout.kind.bytes();
    let n_out = out.num_channels();
    for ch in 0..n_out {
        let dst = &mut out.channel_mut(ch)[dst_at..dst_at + frames];
        if ch >= layout.channels {
            dst.fill(0.0);
            continue;
        }
        let src = bytes[ch * cb..].chunks(fb).take(frames);
        match layout.kind {
            SampleKind::U8 => {
                for (d, s) in dst.iter_mut().zip(src) {
                    *d = (f32::from(s[0]) - 128.0) * INT8_SCALE;
                }
            }
            SampleKind::I16 => {
                for (d, s) in dst.iter_mut().zip(src) {
                    *d = f32::from(i16::from_le_bytes([s[0], s[1]])) * INT16_SCALE;
                }
            }
            SampleKind::I24 => {
                for (d, s) in dst.iter_mut().zip(src) {
                    // Sign-extend through the top byte.
                    let v = i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8;
                    #[allow(clippy::cast_precision_loss)]
                    {
                        *d = v as f32 * INT24_SCALE;
                    }
                }
            }
            SampleKind::I32 => {
                for (d, s) in dst.iter_mut().zip(src) {
                    let v = i32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                    #[allow(clippy::cast_precision_loss)]
                    {
                        *d = v as f32 * INT32_SCALE;
                    }
                }
            }
            SampleKind::F32 => {
                for (d, s) in dst.iter_mut().zip(src) {
                    *d = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                }
            }
            SampleKind::F64 => {
                for (d, s) in dst.iter_mut().zip(src) {
                    let v = f64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]);
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        *d = v as f32;
                    }
                }
            }
        }
    }
}

/// Frames converted per I/O round trip (scratch is `CHUNK_FRAMES * frame_bytes` bytes).
const CHUNK_FRAMES: usize = 4096;

/// Native WAV / BWF / RF64 / W64 decoder over any seekable byte source.
pub struct WavDecoder<R: Read + Seek + Send> {
    src: R,
    layout: WavLayout,
    pos: u64,
    /// File offset the underlying reader is positioned at, if known to equal `pos`.
    in_sync: bool,
    scratch: Vec<u8>,
}

impl<R: Read + Seek + Send> std::fmt::Debug for WavDecoder<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WavDecoder")
            .field("info", &self.layout.info)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek + Send> WavDecoder<R> {
    /// Opens a WAV-family file.
    ///
    /// # Errors
    /// `UnsupportedFormat` if the data is not a WAV the native reader handles, `Corrupt` for broken
    /// headers, `Io` for read failures.
    pub fn new(mut src: R) -> Result<Self, AudioFileError> {
        let layout = parse_wav(&mut src)?;
        Ok(Self::with_layout(src, layout))
    }

    /// Wraps an already parsed layout.
    pub(crate) fn with_layout(src: R, layout: WavLayout) -> Self {
        let scratch = vec![0u8; CHUNK_FRAMES * layout.frame_bytes];
        Self {
            src,
            layout,
            pos: 0,
            in_sync: false,
            scratch,
        }
    }
}

impl<R: Read + Seek + Send> AudioDecoder for WavDecoder<R> {
    fn info(&self) -> &AudioFileInfo {
        &self.layout.info
    }

    fn seek(&mut self, frame: u64) -> Result<(), AudioFileError> {
        if frame > self.layout.total_frames {
            return Err(AudioFileError::SeekOutOfRange(frame));
        }
        self.pos = frame;
        self.in_sync = false;
        Ok(())
    }

    fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError> {
        let remaining = self.layout.total_frames - self.pos;
        let want = usize::try_from(remaining).map_or(out.frames(), |r| r.min(out.frames()));
        if want == 0 {
            return Ok(0);
        }
        if !self.in_sync {
            let at = self.layout.data_start + self.pos * self.layout.frame_bytes as u64;
            self.src.seek(SeekFrom::Start(at)).map_err(|e| io_err(&e))?;
            self.in_sync = true;
        }
        let fb = self.layout.frame_bytes;
        let mut done = 0;
        while done < want {
            let n = (want - done).min(CHUNK_FRAMES);
            let buf = &mut self.scratch[..n * fb];
            if let Err(e) = self.src.read_exact(buf) {
                self.in_sync = false;
                // A file shorter than its header claims: report what we have.
                if e.kind() == std::io::ErrorKind::UnexpectedEof && done > 0 {
                    break;
                }
                return Err(if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    corrupt("file ends before the declared data size")
                } else {
                    io_err(&e)
                });
            }
            convert_frames(&self.layout, &self.scratch[..n * fb], n, out, done);
            done += n;
        }
        self.pos += done as u64;
        Ok(done)
    }
}
