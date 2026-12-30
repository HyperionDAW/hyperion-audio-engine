//! Audio files: decoding (WAV/BWF/RF64/W64, AIFF, FLAC, MP3, Ogg Vorbis,
//! Opus, AAC/M4A), encoding (WAV/AIFF/FLAC/MP3/Ogg/Opus), metadata (BWF, loops, cues, tempo),
//! disk streaming with prefetch for playback, high-quality sample-rate conversion, dither and the
//! multi-resolution waveform peak cache used by the UI.
//!
//! Contract: decoders produce planar `f32` into caller-provided views. The WAV
//! and AIFF readers do not allocate per `read`; the symphonia and system decoders may, so a decoder
//! never runs on the audio thread: streaming readers used by the engine are fed by a disk thread and
//! read on the audio thread through lock-free buffers only.

use core::fmt;

mod aac;
#[cfg(all(windows, feature = "aac-mf"))]
mod aac_mf;
mod aiff;
mod aiff_read;
#[cfg(all(target_os = "macos", feature = "os-codecs"))]
mod at_dec;
mod atomic_wav;
mod clip;
pub mod convert;
mod encode;
pub mod ffmpeg_dec;
pub mod ffmpeg_tools;
pub mod file_guard;
mod flac;
pub mod game_audio;
pub mod heuristics;
pub mod hum;
pub mod loop_fold;
pub mod loudness;
#[cfg(all(windows, feature = "aac-mf"))]
pub mod media_foundation;
#[cfg(all(windows, feature = "aac-mf"))]
mod mf_dec;
mod mp3;
mod mp4_smpb;
mod ogg;
mod ogg_tags;
mod open;
#[cfg(feature = "opus")]
mod opus;
#[cfg(feature = "opus")]
mod opus_enc;
mod pcm;
pub mod peaks;
pub mod quant;
pub mod src;
mod sym;
mod tags;
pub mod transcode;
pub mod visualizer;
#[cfg(feature = "vorbis")]
mod vorbis_enc;
pub mod wav;

#[cfg(all(windows, feature = "aac-mf"))]
pub use aac_mf::{AAC_BITRATES_KBPS, AacEncoder, aac_bitrate_for_quality};
pub use aiff::AiffEncoder;
#[cfg(all(target_os = "macos", feature = "os-codecs"))]
pub use at_dec::AtDecoder;
pub use atomic_wav::{ATOMIC_WAV_BITS, AtomicWavWriter};
pub use clip::{
    ClipReader, ClipStreamer, DiskReport, DiskThreadReport, OpenOptions, ReadStatus, Residency,
    ResidentAudio, StreamerConfig,
};
pub use encode::{EncoderOptions, create_encoder};
pub use ffmpeg_dec::FfmpegDecoder;
pub use flac::FlacEncoder;
#[cfg(all(windows, feature = "aac-mf"))]
pub use mf_dec::MfDecoder;
pub use mp3::{
    MP3_CBR_KBPS, Mp3Backend, Mp3Encoder, Mp3Options, ffmpeg_has_mp3, lists_mp3_encoder,
    mp3_bitrate_for_quality,
};
pub use ogg_tags::rewrite_comments as rewrite_ogg_comments;
pub use open::{Sniffed, open, open_reader, sniff};
#[cfg(feature = "opus")]
pub use opus::OpusDecoder;
#[cfg(feature = "opus")]
pub use opus_enc::{OPUS_BITRATES_KBPS, OpusEncoder, opus_bitrate_for_quality};
pub use sym::{SymphoniaDecoder, has_video_stream, has_video_stream_in};
#[cfg(feature = "vorbis")]
pub use vorbis_enc::{DEFAULT_VORBIS_QUALITY, VorbisFileEncoder};
pub use wav::{TAG_ISRC, WavDecoder, WavEncoder};

use hyperion_core::{AudioView, AudioViewMut};

/// Container/codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FileFormat {
    /// RIFF WAVE (incl. BWF, WAVE_FORMAT_EXTENSIBLE).
    Wav,
    /// RF64 (WAV > 4 GiB).
    Rf64,
    /// Sony Wave64.
    W64,
    /// AIFF / AIFF-C.
    Aiff,
    /// FLAC.
    Flac,
    /// MPEG-1/2 Layer III.
    Mp3,
    /// Ogg Vorbis.
    OggVorbis,
    /// Ogg Opus.
    Opus,
    /// AAC in MP4/M4A.
    Aac,
}

/// Stored sample encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SampleEncoding {
    /// Signed/unsigned integer PCM with the given bit depth.
    Int {
        /// Bits per sample.
        bits: u16,
    },
    /// IEEE float with the given bit depth (32/64).
    Float {
        /// Bits per sample.
        bits: u16,
    },
    /// Lossy/compressed codec.
    Compressed,
}

/// Loop region in frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopRegion {
    /// First frame.
    pub start: u64,
    /// Frame after the last.
    pub end: u64,
}

/// Cue/marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuePoint {
    /// Frame position.
    pub frame: u64,
    /// Label.
    pub label: String,
}

/// File metadata relevant to a DAW.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Metadata {
    /// Free-form tags (title, artist, comment, ...).
    pub tags: Vec<(String, String)>,
    /// Tempo, if stored (ACID, iXML, ID3 TBPM).
    pub tempo_bpm: Option<f64>,
    /// Root key (MIDI note), if stored (ACID/smpl).
    pub root_key: Option<u8>,
    /// Sampler loops.
    pub loops: Vec<LoopRegion>,
    /// Cue points / markers.
    pub cues: Vec<CuePoint>,
    /// BWF time reference (frames since midnight).
    pub bwf_time_reference: Option<u64>,
}

/// Description of an opened file.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFileInfo {
    /// Format.
    pub format: FileFormat,
    /// Sample rate (Hz).
    pub sample_rate: u32,
    /// Channel count.
    pub channels: u16,
    /// Length in frames, if known without decoding everything.
    pub frames: Option<u64>,
    /// Stored encoding.
    pub encoding: SampleEncoding,
    /// Metadata.
    pub metadata: Metadata,
}

/// Dither applied when reducing to integer PCM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Dither {
    /// Truncate/round.
    None,
    /// Triangular PDF dither.
    #[default]
    Tpdf,
    /// TPDF with noise shaping.
    NoiseShaped,
}

/// Encoder settings.
#[derive(Debug, Clone, PartialEq)]
pub struct EncoderConfig {
    /// Target format.
    pub format: FileFormat,
    /// Sample rate (Hz).
    pub sample_rate: u32,
    /// Channel count.
    pub channels: u16,
    /// Target encoding (PCM formats).
    pub encoding: SampleEncoding,
    /// Lossy quality 0.0..=1.0 (or bitrate mapping per codec).
    pub quality: Option<f32>,
    /// Dither for integer targets.
    pub dither: Dither,
    /// Metadata to embed.
    pub metadata: Metadata,
}

/// Errors from file I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioFileError {
    /// Underlying I/O error.
    Io(String),
    /// Unknown or unsupported format.
    UnsupportedFormat(String),
    /// Corrupt or truncated data.
    Corrupt(String),
    /// Seek outside the file.
    SeekOutOfRange(u64),
    /// Invalid encoder configuration.
    InvalidConfig(String),
}

impl fmt::Display for AudioFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "I/O error: {m}"),
            Self::UnsupportedFormat(m) => write!(f, "unsupported audio format: {m}"),
            Self::Corrupt(m) => write!(f, "corrupt audio data: {m}"),
            Self::SeekOutOfRange(frame) => write!(f, "seek to frame {frame} is out of range"),
            Self::InvalidConfig(m) => write!(f, "invalid encoder configuration: {m}"),
        }
    }
}

impl std::error::Error for AudioFileError {}

/// Where a decoder puts the speakers of a surround file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelOrder {
    /// WAV order: FL FR FC LFE BL BR SL SR.
    #[default]
    Wave,
    /// Vorbis order, as Opus mapping family 1 gives it: L C R SL SR LFE, and 7.1 as
    /// L C R SL SR BL BR LFE.
    Vorbis,
    /// MPEG order, as AudioToolbox gives AAC: C L R Ls Rs LFE, and 7.1 as
    /// C Lc Rc L R Ls Rs LFE.
    Mpeg,
}

/// Sequential decoder with seeking.
pub trait AudioDecoder: Send {
    /// File description.
    fn info(&self) -> &AudioFileInfo;
    /// The order of the channels that [`AudioDecoder::read`] writes.
    fn channel_order(&self) -> ChannelOrder {
        ChannelOrder::Wave
    }
    /// Seeks to `frame` (sample-accurate).
    fn seek(&mut self, frame: u64) -> Result<(), AudioFileError>;
    /// Decodes up to `out.frames()` frames into `out` (planar f32); returns frames written,
    /// 0 at end of file.
    fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError>;
}

/// Streaming encoder.
pub trait AudioEncoder: Send {
    /// Appends planar f32 frames.
    fn write(&mut self, input: &AudioView<'_>) -> Result<(), AudioFileError>;
    /// Flushes and finalizes headers.
    fn finish(self: Box<Self>) -> Result<(), AudioFileError>;
}
