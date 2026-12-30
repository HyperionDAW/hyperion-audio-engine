//! Decoder for everything symphonia handles (AIFF, FLAC, MP3, Ogg Vorbis, ALAC in MP4, CAF, and WAV
//! variants the native reader does not handle such as ADPCM or A-law), and for AAC-LC, whose packets
//! go to the operating system's decoder (or symphonia's, with the feature `aac`).
//!
//! Gapless: symphonia trims encoder delay/padding (LAME/Xing, iTunSMPB, edit lists) so frame
//! counts and positions refer to the playable audio, like the legacy readers.

use std::io::{Read, Seek};
use std::sync::{Arc, Mutex, PoisonError};

use hyperion_core::AudioViewMut;
use symphonia::core::codecs::audio::well_known;
use symphonia::core::codecs::audio::{
    AudioCodecId, AudioDecoder as SymDecoder, AudioDecoderOptions,
};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, RawValue};
use symphonia::core::units::Timestamp;

use crate::{AudioDecoder, AudioFileError, AudioFileInfo, FileFormat, Metadata, SampleEncoding};

fn map_err(e: &SymError) -> AudioFileError {
    match e {
        SymError::IoError(io) => AudioFileError::Io(io.to_string()),
        SymError::DecodeError(m) => AudioFileError::Corrupt((*m).to_owned()),
        SymError::Unsupported(m) => AudioFileError::UnsupportedFormat((*m).to_owned()),
        SymError::SeekError(_) => AudioFileError::Corrupt("seek failed".to_owned()),
        other => AudioFileError::Corrupt(other.to_string()),
    }
}

/// The underlying reader and its current byte position, shared between the live demuxer and the
/// ones a rewind creates.
struct SharedReader<R> {
    inner: R,
    at: u64,
}

/// Adapter making any `Read + Seek + Send` usable as a symphonia media source. Several adapters
/// can share one reader (each keeps its own position), so the decoder can re-open the stream
/// from the start when a demuxer cannot seek backwards (Matroska without cues).
struct Source<R> {
    shared: Arc<Mutex<SharedReader<R>>>,
    pos: u64,
    len: Option<u64>,
}

impl<R: Read + Seek> Read for Source<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut s = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if s.at != self.pos {
            s.at = s.inner.seek(std::io::SeekFrom::Start(self.pos))?;
        }
        let n = s.inner.read(buf)?;
        s.at += n as u64;
        self.pos = s.at;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for Source<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        let target = match pos {
            std::io::SeekFrom::Start(p) => Some(p),
            std::io::SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            std::io::SeekFrom::End(d) => self.len.and_then(|l| l.checked_add_signed(d)),
        };
        match target {
            Some(p) => {
                self.pos = p;
                Ok(p)
            }
            None => {
                // Unknown length or out of range: let the reader decide.
                let mut s = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
                s.at = s.inner.seek(pos)?;
                self.pos = s.at;
                Ok(s.at)
            }
        }
    }
}

/// Re-probes the shared source from byte 0.
type Reopen = Box<dyn Fn() -> Result<Box<dyn FormatReader>, AudioFileError> + Send + Sync>;

fn probe<R: Read + Seek + Send + Sync + 'static>(
    shared: &Arc<Mutex<SharedReader<R>>>,
    len: Option<u64>,
    extension: Option<&str>,
) -> Result<Box<dyn FormatReader>, AudioFileError> {
    let source = Source {
        shared: Arc::clone(shared),
        pos: 0,
        len,
    };
    let mss = MediaSourceStream::new(Box::new(source), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = extension {
        hint.with_extension(ext);
    }
    symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| match e {
            SymError::Unsupported(_) => {
                AudioFileError::UnsupportedFormat("no matching container".to_owned())
            }
            other => map_err(&other),
        })
}

impl<R: Read + Seek + Send> MediaSource for Source<R> {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

fn collect_metadata(rev: &MetadataRevision, out: &mut Metadata) {
    for tag in &rev.media.tags {
        let value = match &tag.raw.value {
            RawValue::Binary(_) | RawValue::Flag => continue,
            other => other.to_string(),
        };
        let key = tag.raw.key.clone();
        out.tags.push((key, value));
    }
}

/// Whether `path` names an MP4 audio file by its extension (`.m4a`, `.mp4`, `.m4b`): the files
/// whose encoder delay and padding the OS and FFmpeg decoders get from [`mp4_gapless`].
pub(crate) fn is_mp4_family(path: &std::path::Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("m4a" | "mp4" | "m4b")
    )
}

/// Encoder delay and padding (frames) that an MP4/M4A container declares through `iTunSMPB` or an
/// edit list, as symphonia's demuxer reports them. `None` for other containers or when absent.
pub(crate) fn mp4_gapless(path: &std::path::Path) -> Option<Mp4Gapless> {
    let read = || {
        let file = std::fs::File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        let mss = MediaSourceStream::new(
            Box::new(Source {
                shared: Arc::new(Mutex::new(SharedReader { inner: file, at: 0 })),
                pos: 0,
                len: Some(len),
            }),
            Default::default(),
        );
        let mut hint = Hint::new();
        hint.with_extension("m4a");
        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .ok()?;
        let track = format.default_track(TrackType::Audio)?;
        // The rate the delay and padding count in: the AAC core rate, which for HE-AAC (SBR)
        // is half the decoded output rate.
        let rate = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .and_then(|audio| audio.sample_rate)
            .unwrap_or(0);
        Some((
            u64::from(track.delay.unwrap_or(0)),
            u64::from(track.padding.unwrap_or(0)),
            rate,
        ))
    };
    // The demuxer can panic on malformed boxes, like everywhere it is used in this file.
    let from_track = guard(|| Ok(read())).ok().flatten();
    let rate = from_track.map_or(0, |(_, _, rate)| rate);
    let (delay, padding) = match from_track {
        Some((d, p, _)) if d > 0 || p > 0 => (d, p),
        // Apple's encoders write the gapless data only as the iTunes tag.
        _ => crate::mp4_smpb::in_file(path)?,
    };
    (delay > 0 || padding > 0).then_some(Mp4Gapless {
        delay,
        padding,
        rate,
    })
}

/// Encoder delay and end padding of an MP4 audio track, in frames at `rate` (0 when unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mp4Gapless {
    pub(crate) delay: u64,
    pub(crate) padding: u64,
    pub(crate) rate: u32,
}

impl Mp4Gapless {
    /// Delay and padding at the decoder's `output_rate` (HE-AAC decodes at twice its core rate).
    pub(crate) fn at_rate(self, output_rate: u32) -> (u64, u64) {
        if self.rate == 0 || self.rate == output_rate {
            return (self.delay, self.padding);
        }
        let scale = |n: u64| {
            let n = u128::from(n) * u128::from(output_rate) / u128::from(self.rate);
            u64::try_from(n).unwrap_or(u64::MAX)
        };
        (scale(self.delay), scale(self.padding))
    }

    /// The part of an untrimmed decode of `total` frames at `output_rate` that is the source:
    /// `(first frame, frames)`. The whole decode when the delay and padding do not fit in it.
    pub(crate) fn source_span(self, total: u64, output_rate: u32) -> (u64, u64) {
        let (delay, padding) = self.at_rate(output_rate);
        match delay.checked_add(padding) {
            Some(around) if around < total => (delay, total - around),
            _ => (0, total),
        }
    }
}

/// What the container says about the AAC-LC audio at `path` (length, rate, channels, tags), when
/// it is audio the built-in decoder would take; no packet is decoded. `None` for anything else.
#[cfg(any(test, not(feature = "aac")))]
pub(crate) fn aac_lc_info(
    path: &std::path::Path,
    extension: Option<&str>,
) -> Option<AudioFileInfo> {
    let file = std::fs::File::open(path).ok()?;
    let described =
        SymphoniaDecoder::with_aac(file, extension, crate::aac::Source::Describe).ok()?;
    matches!(described.decoder, Codec::Described).then_some(described.info)
}

/// Whether the container at `path` (an `.mp4`, `.webm`, `.mkv` and the like) carries a picture.
///
/// `Some(true)`: at least one video track. `Some(false)`: audio tracks only, so the file can
/// import as audio (an audio-only MP4/WebM is offered for audio import, a music
/// video stays a video clip). A track whose codec the demuxer cannot name counts as a picture,
/// so an unknown stream is never imported as silence. `None`: the file cannot be read or holds
/// neither audio nor video; callers treat that like a video and leave it to the video side.
pub fn has_video_stream(path: &std::path::Path) -> Option<bool> {
    let file = std::fs::File::open(path).ok()?;
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    has_video_stream_in(file, extension.as_deref())
}

/// [`has_video_stream`] over any reader; `extension` (without dot) is only a probe hint.
pub fn has_video_stream_in<R: Read + Seek + Send + Sync + 'static>(
    mut reader: R,
    extension: Option<&str>,
) -> Option<bool> {
    use symphonia::core::codecs::CodecParameters;
    let len = reader.seek(std::io::SeekFrom::End(0)).ok()?;
    let shared = Arc::new(Mutex::new(SharedReader {
        inner: reader,
        at: len,
    }));
    let kinds = guard(|| {
        let format = probe(&shared, Some(len), extension)?;
        Ok(format
            .tracks()
            .iter()
            .map(|t| match t.codec_params {
                Some(CodecParameters::Video(_)) => Some(true),
                Some(CodecParameters::Audio(_)) => Some(false),
                Some(CodecParameters::Subtitle(_)) => None,
                // A kind symphonia adds later, or a codec the demuxer cannot name.
                Some(_) | None => Some(true),
            })
            .collect::<Vec<_>>())
    })
    .ok()?;
    let video = kinds.contains(&Some(true));
    let audio = kinds.contains(&Some(false));
    match (video, audio) {
        (true, _) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
    }
}

/// Runs symphonia code, turning a panic (an overflow or out-of-range index on hostile input in a
/// demuxer or codec) into `Corrupt`, so a broken file cannot take down the caller's thread.
fn guard<T>(f: impl FnOnce() -> Result<T, AudioFileError>) -> Result<T, AudioFileError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        Err(AudioFileError::Corrupt(
            "decoder panicked on malformed data".to_owned(),
        ))
    })
}

/// MSB-first bit reader over an AudioSpecificConfig.
pub(crate) struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    pub(crate) fn take(&mut self, n: usize) -> Option<u32> {
        if n > self.left() {
            return None;
        }
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self.data[self.pos / 8];
            v = (v << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(v)
    }

    /// An object type: five bits, escaped to 32 + six bits by the value 31.
    pub(crate) fn object_type(&mut self) -> Option<u32> {
        match self.take(5)? {
            31 => Some(32 + self.take(6)?),
            t => Some(t),
        }
    }

    /// A sampling frequency: an index, followed by an explicit 24-bit rate when it is 15. The two
    /// reserved indexes read as 0.
    pub(crate) fn frequency(&mut self) -> Option<u32> {
        match self.take(4)? {
            15 => self.take(24),
            index => Some(
                crate::aac::SAMPLE_RATES
                    .get(index as usize)
                    .copied()
                    .unwrap_or(0),
            ),
        }
    }
}

/// Object types whose AudioSpecificConfig carries a GASpecificConfig.
fn has_ga_config(aot: u32) -> bool {
    matches!(aot, 1..=4 | 6 | 7 | 17 | 19..=23)
}

/// `true` if an AAC AudioSpecificConfig announces spectral band replication or parametric stereo
/// (HE-AAC v1/v2), read per ISO/IEC 14496-3 (1.6.2.1):
///
/// - explicit signalling: object type 5 (SBR) or 29 (PS) up front;
/// - backward-compatible signalling: an AAC config followed by the sync extension 0x2B7 naming
///   object type 5 with `sbrPresentFlag` set, or by the 0x548 extension with `psPresentFlag` set.
///
/// The 0x2B7 extension alone is not HE-AAC: encoders such as ffmpeg write it for plain AAC-LC with
/// `sbrPresentFlag` clear. A config this reader cannot follow (a program config element, a cut-off
/// stream) counts as not HE, so the core decoder gets to try it.
pub(crate) fn is_he_aac(asc: &[u8]) -> bool {
    he_signalled(asc).unwrap_or(false)
}

/// Frames at `rate` that a container duration of `ticks` × `numer / denom` seconds spans, rounded
/// to the nearest frame; `None` on a zero denominator or overflow.
///
/// This is an estimate for containers that record only a whole-media duration (Matroska / WebM:
/// the Segment `Duration` element, usually in milliseconds), not a sample count: it can be off by
/// the tick rounding and by codec priming or padding. While streaming, the decoder's real end
/// still decides where the file stops.
fn frames_from_duration(ticks: u64, numer: u32, denom: u32, rate: u32) -> Option<u64> {
    if denom == 0 {
        return None;
    }
    let num = u128::from(ticks) * u128::from(numer) * u128::from(rate);
    let den = u128::from(denom);
    u64::try_from((num + den / 2) / den).ok()
}

fn he_signalled(asc: &[u8]) -> Option<bool> {
    let mut b = Bits::new(asc);
    let mut aot = b.object_type()?;
    b.frequency()?;
    let channels = b.take(4)?;
    if aot == 5 || aot == 29 {
        return Some(true);
    }
    if !has_ga_config(aot) {
        return Some(false);
    }
    // GASpecificConfig: frameLengthFlag, dependsOnCoreCoder (+ coreCoderDelay), extensionFlag.
    b.take(1)?;
    if b.take(1)? == 1 {
        b.take(14)?;
    }
    let extension = b.take(1)? == 1;
    if channels == 0 {
        // A program_config_element follows; its length depends on its own contents.
        return None;
    }
    if aot == 6 || aot == 20 {
        b.take(3)?; // layerNr
    }
    if extension {
        if aot == 22 {
            b.take(5 + 11)?; // numOfSubFrame, layer_length
        }
        if matches!(aot, 17 | 19 | 20 | 23) {
            b.take(3)?; // the three resilience flags
        }
        b.take(1)?; // extensionFlag3
    }
    // Error-resilient types carry an epConfig.
    if matches!(aot, 17 | 19..=23) {
        b.take(2)?;
    }
    if b.left() < 16 || b.take(11)? != 0x2B7 {
        return Some(false);
    }
    aot = b.object_type()?;
    if aot != 5 {
        return Some(false);
    }
    if b.take(1)? != 1 {
        // sbrPresentFlag clear: plain AAC with an empty extension (ffmpeg's LC configs).
        return Some(false);
    }
    b.frequency()?;
    Some(true)
}

/// Re-seeks from further back when a demuxer lands after the target.
const MAX_SEEK_RETRIES: u8 = 4;

/// Frames decoded and dropped before the target after a seek in a lossy stream.
const LOSSY_PREROLL_FRAMES: u64 = 8192;

/// Planar scratch holding the not-yet-delivered part of the last decoded packet.
struct Leftover {
    planes: Vec<Vec<f32>>,
    frames: usize,
    offset: usize,
}

/// Packet decoder behind the demuxer: symphonia's own, the operating system's for AAC-LC, or
/// libopus for Opus in Matroska/WebM (symphonia has no Opus decoder).
enum Codec {
    Sym(Box<dyn SymDecoder>),
    SystemAac(crate::aac::SystemDecoder),
    /// AAC-LC that is only described ([`aac_lc_info`]).
    Described,
    #[cfg(feature = "opus")]
    Opus(crate::opus::OpusPacketDecoder),
}

impl Codec {
    fn reset(&mut self) -> Result<(), AudioFileError> {
        match self {
            Self::Sym(d) => {
                d.reset();
                Ok(())
            }
            Self::SystemAac(d) => d.reset(),
            Self::Described => Ok(()),
            #[cfg(feature = "opus")]
            Self::Opus(d) => d.reset(),
        }
    }
}

/// Where a packet starts and ends, in track ticks (equal when its duration is unknown).
#[derive(Debug, Clone, Copy)]
struct PacketSpan {
    start: i64,
    end: i64,
}

impl PacketSpan {
    fn of(packet: &symphonia::core::packet::Packet) -> Self {
        let start = packet.pts.get();
        let ticks = |d: symphonia::core::units::Duration| i64::try_from(d.get()).unwrap_or(0);
        let end = if packet.dur.get() == 0 {
            start
        } else {
            start
                .saturating_add(ticks(packet.dur))
                .saturating_sub(ticks(packet.trim_end))
        };
        Self { start, end }
    }
}

/// Symphonia-backed decoder.
pub struct SymphoniaDecoder {
    format: Box<dyn FormatReader>,
    /// Re-opens the demuxer at the start of the stream (backward seeks without an index).
    reopen: Reopen,
    decoder: Codec,
    track_id: u32,
    info: AudioFileInfo,
    /// (numer, denom) of the track timebase.
    time_base: (u32, u32),
    /// Next frame the caller will receive.
    pos: u64,
    /// Frames to drop after a seek (packet granularity).
    skip: u64,
    /// Zero frames to emit before decoded data (gap after a seek past a hole).
    pad: u64,
    /// After a seek, the next decoded buffer defines where we really are.
    resync: bool,
    leftover: Leftover,
    /// The packet a system decoder took without giving its frames yet: Media Foundation answers
    /// each packet with the frames of the one before.
    held: Option<PacketSpan>,
    eof: bool,
    /// The demuxer has met the end of the file; a system decoder's last frames may still be unread.
    demuxer_ended: bool,
    /// Frame index of the packet start the decoder is positioned at, if tracked.
    need_seek: bool,
    /// Encoder delay in frames dropped from the start of the decoded stream (Opus pre-skip).
    delay_frames: u64,
    /// Added to packet timestamps before converting them to frames (undoes the demuxer's rounded
    /// CodecDelay for Opus in Matroska).
    ts_shift: i64,
    /// Extra frames to back off when a demuxer's seek overshot the target (some Matroska files
    /// land on the next cluster), and how often that was retried for the current seek.
    seek_back: u64,
    seek_retries: u8,
}

impl std::fmt::Debug for SymphoniaDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SymphoniaDecoder")
            .field("info", &self.info)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

/// Format label for multi-codec containers (Matroska/WebM, CAF): the contract has no container
/// variants, so the codec decides (PCM and ADPCM count as WAV-like PCM).
fn format_from_codec(codec: AudioCodecId) -> FileFormat {
    match codec {
        well_known::CODEC_ID_FLAC => FileFormat::Flac,
        well_known::CODEC_ID_VORBIS => FileFormat::OggVorbis,
        well_known::CODEC_ID_OPUS => FileFormat::Opus,
        well_known::CODEC_ID_AAC | well_known::CODEC_ID_ALAC => FileFormat::Aac,
        well_known::CODEC_ID_MP1 | well_known::CODEC_ID_MP2 | well_known::CODEC_ID_MP3 => {
            FileFormat::Mp3
        }
        _ => FileFormat::Wav,
    }
}

fn format_from_short_name(name: &str, codec: AudioCodecId) -> Option<FileFormat> {
    let n = name.to_ascii_lowercase();
    let codec_is_opus = codec == well_known::CODEC_ID_OPUS;
    if n.contains("matroska") || n.contains("webm") || n == "caf" {
        Some(format_from_codec(codec))
    } else if n.contains("flac") {
        Some(FileFormat::Flac)
    } else if n.contains("mp3") || n.contains("mpeg") || n.contains("mp1") || n.contains("mp2") {
        Some(FileFormat::Mp3)
    } else if n.contains("ogg") {
        Some(if codec_is_opus {
            FileFormat::Opus
        } else {
            FileFormat::OggVorbis
        })
    } else if n.contains("aiff") {
        Some(FileFormat::Aiff)
    } else if n.contains("wav") || n.contains("riff") {
        Some(FileFormat::Wav)
    } else if n.contains("isomp4") || n.contains("mp4") || n.contains("m4a") {
        Some(FileFormat::Aac)
    } else {
        None
    }
}

/// The packet decoder for `params`, and for Opus the OpusHead's (channels, pre-skip).
fn make_codec(
    params: &symphonia::core::codecs::audio::AudioCodecParameters,
    aac: crate::aac::Source,
) -> Result<(Codec, Option<(usize, u64)>), AudioFileError> {
    #[cfg(feature = "opus")]
    if params.codec == well_known::CODEC_ID_OPUS {
        let head = params
            .extra_data
            .as_deref()
            .ok_or_else(|| AudioFileError::Corrupt("Opus track without OpusHead".to_owned()))?;
        let dec = crate::opus::OpusPacketDecoder::new(head)?;
        let layout = (dec.channels(), dec.pre_skip());
        return Ok((Codec::Opus(dec), Some(layout)));
    }
    if aac != crate::aac::Source::BuiltIn
        && let Some(track) = crate::aac::LcTrack::from_params(params)
    {
        let codec = if aac == crate::aac::Source::System {
            Codec::SystemAac(crate::aac::SystemDecoder::new(&track)?)
        } else {
            Codec::Described
        };
        return Ok((codec, None));
    }
    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|e| match e {
            SymError::Unsupported(m) => AudioFileError::UnsupportedFormat(m.to_owned()),
            other => map_err(&other),
        })?;
    Ok((Codec::Sym(decoder), None))
}

/// Timestamp of the first packet of `track_id`, or `None` for an empty stream.
fn first_packet_ts(
    format: &mut Box<dyn FormatReader>,
    track_id: u32,
) -> Result<Option<i64>, AudioFileError> {
    loop {
        match format.next_packet() {
            Ok(Some(p)) if p.track_id == track_id => return Ok(Some(p.pts.get())),
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(None);
            }
            Err(e) => return Err(map_err(&e)),
        }
    }
}

/// Frame of a packet timestamp `ts` in a `(numer, denom)` time base: shifted so the first packet
/// starts at 0, scaled to `rate`, minus the codec `delay` (negative before the first playable
/// frame).
fn ts_frame(ts: i64, shift: i64, rate: u32, (n, d): (u32, u32), delay: u64) -> i128 {
    (i128::from(ts) + i128::from(shift)) * i128::from(rate) * i128::from(n) / i128::from(d.max(1))
        - i128::from(delay)
}

/// A timestamp in the track's `(numer, denom)` time base two seconds before the container's
/// duration, or `None` when the container gives no duration.
fn tail_seek_ts(media: &symphonia::core::formats::MediaInfo, (n, d): (u32, u32)) -> Option<i64> {
    const TAIL_SECONDS: u128 = 2;
    let (ticks, base) = (media.duration?, media.time_base?);
    // ticks x base = seconds; seconds x d / n = track ticks.
    let num = u128::from(ticks.get()) * u128::from(base.numer.get()) * u128::from(d);
    let den = u128::from(base.denom.get()) * u128::from(n.max(1));
    let back = TAIL_SECONDS * u128::from(d) / u128::from(n.max(1));
    i64::try_from((num / den).saturating_sub(back)).ok()
}

/// Samples (at 48 kHz) an Opus packet decodes to, from its TOC byte (RFC 6716 section 3.1):
/// the frame size of its configuration times its frame count. `None` for an empty or malformed
/// packet.
fn opus_packet_samples(data: &[u8]) -> Option<u64> {
    let toc = *data.first()?;
    let config = toc >> 3;
    let frame: u64 = match config {
        // SILK-only: 10, 20, 40, 60 ms.
        0..=11 => [480, 960, 1920, 2880][usize::from(config % 4)],
        // Hybrid: 10, 20 ms.
        12..=15 => [480, 960][usize::from(config % 2)],
        // CELT-only: 2.5, 5, 10, 20 ms.
        _ => [120, 240, 480, 960][usize::from(config % 4)],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(*data.get(1)? & 0x3F),
    };
    let samples = frame * frames;
    // A packet holds at most 120 ms.
    (frames > 0 && samples <= 5760).then_some(samples)
}

/// Where the track's last packet ends, demuxing from `near` when the container can seek there
/// and from the current position otherwise: `(ts, samples)` = a timestamp in track ticks plus
/// samples at 48 kHz after it. A packet with a duration ends at `pts + dur` (no extra samples);
/// Matroska SimpleBlocks carry none, so the last one then ends `opus_packet_samples` after its
/// `pts` (counted in samples, as a 2.5 ms frame is no whole number of millisecond ticks).
/// `None` for a track with no packets.
fn last_packet_end(
    format: &mut Box<dyn FormatReader>,
    track_id: u32,
    near: Option<i64>,
) -> Result<Option<(i64, u64)>, AudioFileError> {
    if let Some(ts) = near {
        // A failed coarse seek only costs a longer scan from where the reader stands.
        let _ = guard(|| {
            format
                .seek(
                    SeekMode::Coarse,
                    SeekTo::Timestamp {
                        ts: Timestamp::new(ts),
                        track_id,
                    },
                )
                .map(|_| ())
                .map_err(|e| map_err(&e))
        });
    }
    // The packet with the latest start ends the stream.
    let mut end: Option<(i64, i64, u64)> = None;
    loop {
        match format.next_packet() {
            Ok(Some(p)) if p.track_id == track_id => {
                let pts = p.pts.get();
                if end.is_some_and(|(start, _, _)| start > pts) {
                    continue;
                }
                let dur = p.dur.get();
                end = Some(if dur > 0 {
                    (
                        pts,
                        pts.saturating_add(i64::try_from(dur).unwrap_or(i64::MAX)),
                        0,
                    )
                } else {
                    (pts, pts, opus_packet_samples(&p.data).unwrap_or(0))
                });
            }
            Ok(Some(_)) => {}
            Ok(None) => return Ok(end.map(|(_, ts, samples)| (ts, samples))),
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(end.map(|(_, ts, samples)| (ts, samples)));
            }
            Err(e) => return Err(map_err(&e)),
        }
    }
}

impl SymphoniaDecoder {
    /// Adds metadata found outside symphonia (AIFF chunks); existing tags are kept.
    pub(crate) fn merge_metadata(&mut self, extra: Metadata) {
        let m = &mut self.info.metadata;
        for (k, v) in extra.tags {
            if !m.tags.iter().any(|(ek, _)| ek == &k) {
                m.tags.push((k, v));
            }
        }
        m.loops.extend(extra.loops);
        m.cues.extend(extra.cues);
        m.root_key = m.root_key.or(extra.root_key);
        m.tempo_bpm = m.tempo_bpm.or(extra.tempo_bpm);
    }

    /// Opens a source with symphonia. `extension` (without dot) is only a probe hint.
    ///
    /// # Errors
    /// `UnsupportedFormat` when no demuxer/codec matches, `Corrupt`/`Io` for broken data.
    pub fn new<R: Read + Seek + Send + Sync + 'static>(
        src: R,
        extension: Option<&str>,
    ) -> Result<Self, AudioFileError> {
        Self::with_aac(src, extension, crate::aac::Source::DEFAULT)
    }

    /// [`Self::new`] with the choice of the decoder for AAC-LC.
    pub(crate) fn with_aac<R: Read + Seek + Send + Sync + 'static>(
        src: R,
        extension: Option<&str>,
        aac: crate::aac::Source,
    ) -> Result<Self, AudioFileError> {
        guard(|| Self::new_inner(src, extension, aac))
    }

    fn new_inner<R: Read + Seek + Send + Sync + 'static>(
        mut src: R,
        extension: Option<&str>,
        aac: crate::aac::Source,
    ) -> Result<Self, AudioFileError> {
        let len = src.seek(std::io::SeekFrom::End(0)).ok();
        let at = src
            .seek(std::io::SeekFrom::Start(0))
            .map_err(|e| AudioFileError::Io(e.to_string()))?;
        let shared = Arc::new(Mutex::new(SharedReader { inner: src, at }));
        let tag_reader = Arc::clone(&shared);
        let mut format = probe(&shared, len, extension)?;
        let ext = extension.map(str::to_owned);
        let reopen: Reopen = Box::new(move || probe(&shared, len, ext.as_deref()));

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| AudioFileError::UnsupportedFormat("no audio track".to_owned()))?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| AudioFileError::UnsupportedFormat("no audio parameters".to_owned()))?
            .clone();
        let he_profile = matches!(
            params.profile,
            Some(
                well_known::profiles::CODEC_PROFILE_AAC_HE
                    | well_known::profiles::CODEC_PROFILE_AAC_HE_V2
            )
        );
        if params.codec == well_known::CODEC_ID_AAC
            && (he_profile || params.extra_data.as_deref().is_some_and(is_he_aac))
        {
            // symphonia decodes AAC-LC only and would silently return the half-rate core.
            return Err(AudioFileError::UnsupportedFormat(
                "HE-AAC (SBR/PS) is not supported by the built-in decoder".to_owned(),
            ));
        }
        let track_id = track.id;
        let num_frames = track.num_frames;
        let tb = track.time_base;
        let (decoder, opus_layout) = make_codec(&params, aac)?;

        let (sample_rate, channels) = if let Some((channels, _)) = opus_layout {
            // Opus always decodes at 48 kHz with the OpusHead's channel count, whatever the
            // container's track header says.
            (48_000, channels)
        } else {
            let rate = params
                .sample_rate
                .ok_or_else(|| AudioFileError::Corrupt("sample rate unknown".to_owned()))?;
            let channels = params
                .channels
                .as_ref()
                .map(symphonia::core::audio::Channels::count)
                .ok_or_else(|| AudioFileError::Corrupt("channel layout unknown".to_owned()))?;
            (rate, channels)
        };
        let time_base = tb.map_or((1, sample_rate), |t| (t.numer.get(), t.denom.get()));
        // Matroska / WebM give no per-track frame count, only the Segment duration: estimate the
        // length from it so callers can lay the clip out before decoding. Opus is counted below
        // instead, as its pre-skip and end padding make the container duration differ.
        let mut num_frames = num_frames.or_else(|| {
            if opus_layout.is_some() {
                return None;
            }
            let media = format.media_info();
            let (ticks, base) = (media.duration?, media.time_base?);
            frames_from_duration(ticks.get(), base.numer.get(), base.denom.get(), sample_rate)
        });
        let (delay_frames, ts_shift) = match opus_layout {
            Some((_, pre_skip)) => {
                // Matroska block timestamps count the decoded stream including the encoder delay;
                // the demuxer subtracts CodecDelay rounded down to whole ticks (milliseconds
                // usually), which is not sample exact, and some muxers omit it. The first block
                // starts the decoded stream at 0, so its timestamp gives the exact shift, and the
                // OpusHead pre-skip is the delay in samples.
                let first = first_packet_ts(&mut format, track_id)?;
                let ts_shift = first.map_or(0, |ts| -ts);
                if num_frames.is_none() {
                    // The decoded length is where the last block ends. Seek near the container
                    // duration first so only the tail is demuxed (no decoding either way).
                    let near = tail_seek_ts(format.media_info(), time_base);
                    let end = last_packet_end(&mut format, track_id, near)?;
                    num_frames = end.and_then(|(end, samples)| {
                        let frames = ts_frame(end, ts_shift, sample_rate, time_base, pre_skip)
                            + i128::from(samples);
                        u64::try_from(frames.max(0)).ok()
                    });
                }
                format = reopen()?;
                (pre_skip, ts_shift)
            }
            None => (0, 0),
        };

        let short_name = format.format_info().short_name;
        let file_format = format_from_short_name(short_name, params.codec)
            .ok_or_else(|| AudioFileError::UnsupportedFormat(short_name.to_owned()))?;
        if file_format == FileFormat::Aac
            && params.codec == well_known::CODEC_ID_AAC
            && let (Some(total), Some(len)) = (num_frames, len)
        {
            // symphonia counts whole AAC packets: drop the end padding an `iTunSMPB` tag declares
            // (our exports and Apple's encoders write one), so the length is the audio written.
            // The encoder delay stays, as before.
            let mut s = tag_reader.lock().unwrap_or_else(PoisonError::into_inner);
            let tag = crate::mp4_smpb::in_reader(&mut s.inner, len);
            s.at = s.inner.stream_position().unwrap_or(u64::MAX);
            if let Some((_, padding)) = tag
                && padding < total
            {
                num_frames = Some(total - padding);
            }
        }
        let mut metadata = Metadata::default();
        if let Some(rev) = format.metadata().current() {
            collect_metadata(rev, &mut metadata);
        }
        crate::tags::finalize(&mut metadata);
        let encoding = match file_format {
            FileFormat::Flac | FileFormat::Aiff | FileFormat::Wav => SampleEncoding::Int {
                bits: u16::try_from(params.bits_per_sample.unwrap_or(16)).unwrap_or(16),
            },
            _ => SampleEncoding::Compressed,
        };
        let info = AudioFileInfo {
            format: file_format,
            sample_rate,
            channels: u16::try_from(channels)
                .map_err(|_| AudioFileError::Corrupt("too many channels".to_owned()))?,
            frames: num_frames,
            encoding,
            metadata,
        };
        Ok(Self {
            format,
            reopen,
            decoder,
            track_id,
            info,
            time_base,
            pos: 0,
            pad: 0,
            delay_frames,
            ts_shift,
            skip: delay_frames,
            resync: false,
            leftover: Leftover {
                planes: vec![Vec::new(); channels],
                frames: 0,
                offset: 0,
            },
            held: None,
            eof: false,
            demuxer_ended: false,
            need_seek: false,
            seek_back: 0,
            seek_retries: 0,
        })
    }

    /// Packet timestamps are relative to the first playable (gapless-trimmed) frame.
    fn frame_to_ts(&self, frame: u64) -> i64 {
        // ts = frame / rate / (numer / denom) = frame * denom / (rate * numer)
        let (n, d) = self.time_base;
        let num = u128::from(frame.saturating_add(self.delay_frames)) * u128::from(d);
        let den = u128::from(self.info.sample_rate) * u128::from(n);
        i64::try_from(num / den.max(1))
            .unwrap_or(i64::MAX)
            .saturating_sub(self.ts_shift)
    }

    /// Frame of a timestamp; negative before the first playable frame (encoder delay).
    fn ts_to_frame(&self, ts: i64) -> i128 {
        ts_frame(
            ts,
            self.ts_shift,
            self.info.sample_rate,
            self.time_base,
            self.delay_frames,
        )
    }

    /// Decodes the next packet into `leftover`. Returns `false` at end of stream. A panic inside
    /// symphonia (hostile input) ends the stream with `Corrupt` instead of unwinding further.
    fn fill(&mut self) -> Result<bool, AudioFileError> {
        let result = guard(|| self.fill_inner());
        if result.is_err() {
            self.leftover.frames = 0;
            self.leftover.offset = 0;
        }
        result
    }

    fn fill_inner(&mut self) -> Result<bool, AudioFileError> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => {
                    self.demuxer_ended = true;
                    return self.finish();
                }
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.demuxer_ended = true;
                    return self.finish();
                }
                Err(e) => return Err(map_err(&e)),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let mut span = PacketSpan::of(&packet);
            let frames = match &mut self.decoder {
                Codec::Sym(d) => match d.decode(&packet) {
                    Ok(buf) => {
                        let frames = buf.frames();
                        if frames > 0 {
                            // symphonia requires destination slices of exactly `frames` samples;
                            // resizing only allocates while a plane's capacity is still growing.
                            for plane in &mut self.leftover.planes {
                                plane.resize(frames, 0.0);
                            }
                            buf.copy_to_slice_planar::<f32, _>(&mut self.leftover.planes);
                        }
                        frames
                    }
                    // A corrupt packet is skipped like the legacy readers did (they returned
                    // silence or dropped it); positions after it may drift, which `info.frames`
                    // bounds.
                    Err(SymError::DecodeError(_)) => continue,
                    Err(e) => return Err(map_err(&e)),
                },
                Codec::SystemAac(d) => match d.decode(&packet.data, &mut self.leftover.planes) {
                    // The decoder took the packet and still owes its frames.
                    Ok(0) => {
                        self.held = Some(span);
                        continue;
                    }
                    Ok(frames) => {
                        if let Some(held) = &mut self.held {
                            std::mem::swap(held, &mut span);
                        }
                        frames
                    }
                    // Skipped, as above.
                    Err(_) => continue,
                },
                Codec::Described => return Ok(false),
                #[cfg(feature = "opus")]
                Codec::Opus(d) => match d.decode(&packet.data, &mut self.leftover.planes) {
                    Ok(frames) => frames,
                    Err(_) => continue,
                },
            };
            {
                if frames == 0 {
                    continue;
                }
                self.leftover.frames = frames;
                self.leftover.offset = 0;
                if self.resync {
                    // The decoded buffer ends where the packet ends (Vorbis/AAC emit fewer
                    // frames than the packet duration right after a reset).
                    let start = if span.end == span.start {
                        // Unknown duration (Matroska SimpleBlock without DefaultDuration):
                        // the packet's own timestamp is the best start.
                        self.ts_to_frame(span.start)
                    } else {
                        self.ts_to_frame(span.end) - frames as i128
                    };
                    let pos = i128::from(self.pos);
                    let gap = u64::try_from((start - pos).unsigned_abs()).unwrap_or(u64::MAX);
                    if start > pos && self.seek_retries < MAX_SEEK_RETRIES {
                        // Overshot: seek again from further back instead of padding silence.
                        // Demuxers without an index (Matroska without cues) only scan
                        // forward, so restart from the beginning.
                        self.seek_retries += 1;
                        self.seek_back = self.seek_back.saturating_add(gap).saturating_mul(2);
                        self.format = (self.reopen)()?;
                        self.do_seek()?;
                        continue;
                    }
                    if start <= pos {
                        self.skip = gap;
                    } else {
                        self.pad = gap;
                    }
                    self.resync = false;
                    self.seek_back = 0;
                    self.seek_retries = 0;
                }
                return Ok(true);
            }
        }
    }

    /// The frames a system decoder still holds at the end of the stream; `false` when there are
    /// none.
    fn finish(&mut self) -> Result<bool, AudioFileError> {
        let Codec::SystemAac(d) = &mut self.decoder else {
            return Ok(false);
        };
        if self.held.take().is_none() {
            return Ok(false);
        }
        let frames = d.finish(&mut self.leftover.planes)?;
        self.leftover.frames = frames;
        self.leftover.offset = 0;
        Ok(frames > 0)
    }

    fn do_seek(&mut self) -> Result<(), AudioFileError> {
        self.held = None;
        if std::mem::take(&mut self.demuxer_ended) && self.info.format == FileFormat::Aac {
            // The MP4 demuxer cannot read on after it met the end of the file, even after a seek.
            self.format = (self.reopen)()?;
        }
        // Lossy codecs carry decoder state across packets (MP3 bit reservoir, MDCT overlap of
        // Vorbis/AAC). Start decoding a little earlier and discard, so the output after a seek is
        // identical to sequential decoding.
        let preroll = if self.info.encoding == SampleEncoding::Compressed {
            LOSSY_PREROLL_FRAMES
        } else {
            0
        };
        let track_id = self.track_id;
        let seek = |format: &mut Box<dyn FormatReader>, ts: i64| {
            guard(|| {
                format
                    .seek(
                        SeekMode::Accurate,
                        SeekTo::Timestamp {
                            ts: Timestamp::new(ts),
                            track_id,
                        },
                    )
                    .map(|_| ())
                    .map_err(|e| map_err(&e))
            })
        };
        if self.pos <= preroll.saturating_add(self.seek_back) {
            // The warm-up reaches the stream start: decode from the beginning and drop frames,
            // which is sample exact. (A demuxer seek to timestamp 0 can skip packets with
            // negative timestamps, e.g. Opus encoder delay, and start without warm-up.)
            self.format = (self.reopen)()?;
            self.decoder.reset()?;
            self.skip = self.delay_frames.saturating_add(self.pos);
            self.pad = 0;
            self.resync = false;
            self.leftover.frames = 0;
            self.leftover.offset = 0;
            self.eof = false;
            self.need_seek = false;
            return Ok(());
        }
        let mut back = self.seek_back;
        let mut result = Ok(());
        for attempt in 0..=MAX_SEEK_RETRIES {
            let ts = self.frame_to_ts(self.pos.saturating_sub(preroll + back));
            if attempt > 0 {
                // Demuxers without an index only scan forward from where they are, and some fail
                // when no packet starts after the target (inside the last cluster): restart from
                // byte 0 and aim earlier.
                self.format = (self.reopen)()?;
                if ts == 0 {
                    result = Ok(());
                    break;
                }
            }
            result = seek(&mut self.format, ts);
            if result.is_ok() {
                break;
            }
            back = back
                .saturating_mul(2)
                .saturating_add(u64::from(self.info.sample_rate));
        }
        result?;
        self.decoder.reset()?;
        self.skip = 0;
        self.pad = 0;
        self.resync = true;
        self.leftover.frames = 0;
        self.leftover.offset = 0;
        self.eof = false;
        self.need_seek = false;
        Ok(())
    }
}

impl AudioDecoder for SymphoniaDecoder {
    fn info(&self) -> &AudioFileInfo {
        &self.info
    }

    fn seek(&mut self, frame: u64) -> Result<(), AudioFileError> {
        if let Some(total) = self.info.frames
            && frame > total
        {
            return Err(AudioFileError::SeekOutOfRange(frame));
        }
        // Sequential access (seek to the current position) keeps the decode state.
        if frame != self.pos {
            self.pos = frame;
            self.need_seek = true;
            self.seek_back = 0;
            self.seek_retries = 0;
        }
        Ok(())
    }

    fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError> {
        if self.need_seek {
            self.do_seek()?;
        }
        let want = out.frames();
        let mut done = 0;
        let n_out = out.num_channels();
        let n_src = self.leftover.planes.len();
        while done < want {
            if self.leftover.offset >= self.leftover.frames && (self.eof || !self.fill()?) {
                self.eof = true;
                break;
            }
            if self.pad > 0 {
                let n = usize::try_from(self.pad).map_or(want - done, |p| p.min(want - done));
                for ch in 0..n_out {
                    out.channel_mut(ch)[done..done + n].fill(0.0);
                }
                self.pad -= n as u64;
                done += n;
                continue;
            }
            let mut avail = self.leftover.frames - self.leftover.offset;
            if self.skip > 0 {
                let drop = usize::try_from(self.skip).map_or(avail, |s| s.min(avail));
                self.leftover.offset += drop;
                self.skip -= drop as u64;
                avail -= drop;
                if avail == 0 {
                    continue;
                }
            }
            let n = avail.min(want - done);
            let off = self.leftover.offset;
            for ch in 0..n_out {
                let dst = &mut out.channel_mut(ch)[done..done + n];
                if ch < n_src {
                    dst.copy_from_slice(&self.leftover.planes[ch][off..off + n]);
                } else {
                    dst.fill(0.0);
                }
            }
            self.leftover.offset += n;
            done += n;
        }
        if let Some(total) = self.info.frames {
            // Never deliver more than the declared length.
            let left = total.saturating_sub(self.pos);
            if (done as u64) > left {
                done = usize::try_from(left).unwrap_or(0);
            }
        }
        self.pos += done as u64;
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Mp4Gapless, frames_from_duration, is_he_aac, opus_packet_samples, tail_seek_ts, ts_frame,
    };
    use symphonia::core::formats::MediaInfo;
    use symphonia::core::units::{Duration, TimeBase};

    /// The length of an Opus packet from its TOC byte (RFC 6716 3.1), which ends the stream
    /// when the container gives the last block no duration.
    #[test]
    fn an_opus_packet_length_comes_from_its_toc() {
        // CELT fullband 20 ms, one frame (config 31, code 0).
        assert_eq!(opus_packet_samples(&[31 << 3, 0]), Some(960));
        // Two frames (codes 1 and 2).
        assert_eq!(opus_packet_samples(&[(31 << 3) | 1]), Some(1920));
        assert_eq!(opus_packet_samples(&[(31 << 3) | 2, 1, 0]), Some(1920));
        // Code 3: the frame count is in the next byte; 2.5 ms CELT x 3 frames.
        assert_eq!(opus_packet_samples(&[(16 << 3) | 3, 3]), Some(360));
        // SILK 60 ms and hybrid 10 / 20 ms.
        assert_eq!(opus_packet_samples(&[3 << 3]), Some(2880));
        assert_eq!(opus_packet_samples(&[12 << 3]), Some(480));
        assert_eq!(opus_packet_samples(&[13 << 3]), Some(960));
        // Malformed: empty, no frame count, zero frames, over 120 ms.
        assert_eq!(opus_packet_samples(&[]), None);
        assert_eq!(opus_packet_samples(&[(31 << 3) | 3]), None);
        assert_eq!(opus_packet_samples(&[(31 << 3) | 3, 0]), None);
        assert_eq!(opus_packet_samples(&[(3 << 3) | 3, 3]), None);
    }

    /// The iTunes tag is text from the file: any 64-bit delay or padding must not end the app, and
    /// one that does not fit in the audio leaves the audio whole.
    #[test]
    fn a_damaged_gapless_tag_leaves_the_audio_whole() {
        let span = |delay, padding, rate| {
            Mp4Gapless {
                delay,
                padding,
                rate,
            }
            .source_span(100_000, 44_100)
        };
        // Apple's usual values, at the output rate and at half of it (HE-AAC).
        assert_eq!(span(2112, 1370, 44_100), (2112, 96_518));
        assert_eq!(span(2112, 1370, 22_050), (4224, 93_036));
        for rate in [0, 1, 22_050, 44_100] {
            assert_eq!(span(u64::MAX, 1, rate), (0, 100_000), "rate {rate}");
            assert_eq!(span(1, u64::MAX, rate), (0, 100_000), "rate {rate}");
            assert_eq!(span(u64::MAX, u64::MAX, rate), (0, 100_000));
        }
        // Wrapped around, this sum would look small enough.
        assert_eq!(span(u64::MAX - 10, 20, 44_100), (0, 100_000));
    }

    #[test]
    fn a_block_end_maps_to_the_decoded_opus_length() {
        // WebM / Opus from ffmpeg: millisecond ticks, first block at -7 ms, pre-skip 312.
        // The last block ends at 3001 ms: (3001 + 7) x 48 - 312 frames.
        assert_eq!(ts_frame(3001, 7, 48_000, (1, 1000), 312), 144_072);
        // No shift or delay: plain ticks to frames.
        assert_eq!(ts_frame(1000, 0, 44_100, (1, 1000), 0), 44_100);
        // Before the first playable frame the result is negative.
        assert_eq!(ts_frame(-7, 7, 48_000, (1, 1000), 312), -312);
    }

    #[test]
    fn the_tail_seek_lands_two_seconds_before_the_container_end() {
        let mut media = MediaInfo::new();
        media.with_time_base(TimeBase::try_new(1, 1000).unwrap());
        media.with_duration(Duration::new(60_003));
        // Same millisecond base on the track.
        assert_eq!(tail_seek_ts(&media, (1, 1000)), Some(58_003));
        // A 48 kHz track base: 58.003 s in samples.
        assert_eq!(tail_seek_ts(&media, (1, 48_000)), Some(2_784_144));
        // A file shorter than the tail starts from 0.
        media.with_duration(Duration::new(500));
        assert_eq!(tail_seek_ts(&media, (1, 1000)), Some(0));
        assert_eq!(tail_seek_ts(&MediaInfo::new(), (1, 1000)), None);
    }

    #[test]
    fn a_container_duration_estimates_the_frame_count() {
        // 3000 ms at the Matroska default scale (1/1000 s) and 48 kHz.
        assert_eq!(frames_from_duration(3000, 1, 1000, 48_000), Some(144_000));
        // 44.1 kHz rounds to the nearest frame: 1001 ms = 44 144.1 frames.
        assert_eq!(frames_from_duration(1001, 1, 1000, 44_100), Some(44_144));
        // A non-reduced nanosecond time base gives the same answer.
        assert_eq!(
            frames_from_duration(3_000_000_000, 1, 1_000_000_000, 48_000),
            Some(144_000)
        );
        assert_eq!(frames_from_duration(5, 1, 0, 48_000), None);
        assert_eq!(frames_from_duration(u64::MAX, u32::MAX, 1, u32::MAX), None);
    }

    #[test]
    fn he_aac_is_recognised_in_audio_specific_config() {
        assert!(!is_he_aac(&[0x12, 0x10])); // AAC-LC, 44.1 kHz, stereo
        assert!(is_he_aac(&[0x2B, 0x92, 0x08, 0x00])); // explicit SBR (aot 5)
        assert!(is_he_aac(&[0xEA, 0x92, 0x08, 0x00])); // explicit PS (aot 29)
        assert!(!is_he_aac(&[]));
        assert!(!is_he_aac(&[0x12])); // cut off
    }

    #[test]
    fn the_sync_extension_with_sbr_clear_is_plain_aac_lc() {
        // ffmpeg's mono 48 kHz LC config: 0x2B7, object type 5, sbrPresentFlag 0.
        assert!(!is_he_aac(&[0x11, 0x88, 0x56, 0xE5, 0x00]));
        // The same for 44.1 kHz stereo.
        assert!(!is_he_aac(&[0x12, 0x10, 0x56, 0xE5, 0x00]));
    }

    #[test]
    fn the_sync_extension_with_sbr_set_is_he_aac() {
        // 22.05 kHz LC core, stereo; 0x2B7, object type 5, sbrPresentFlag 1, 44.1 kHz output.
        assert!(is_he_aac(&[0x13, 0x90, 0x56, 0xE5, 0xA0]));
        // Mono 24 kHz core, 48 kHz SBR output.
        assert!(is_he_aac(&[0x13, 0x08, 0x56, 0xE5, 0x98]));
    }

    #[test]
    fn explicit_sbr_with_an_escaped_rate_is_he_aac() {
        // aot 5, frequency index 15 + 24-bit 22050, stereo: SBR is announced before the rate.
        assert!(is_he_aac(&[0x2F, 0x80, 0x2B, 0x11, 0x10]));
    }

    #[test]
    fn a_program_config_element_is_left_to_the_decoder() {
        // AAC-LC with channelConfiguration 0: not readable here, so not rejected as HE.
        assert!(!is_he_aac(&[0x12, 0x00, 0x56, 0xE5, 0x80]));
    }
}
