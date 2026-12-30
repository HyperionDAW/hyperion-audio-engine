//! AAC-LC through the operating system: the packet decoder [`crate::SymphoniaDecoder`] puts behind
//! symphonia's demuxers when the built-in decoder (feature `aac`) is not compiled in.
//!
//! The demuxer stays the same, so the length, the sample rate, the tags, the packet times and the
//! seek positions of a file do not depend on the decoder. A system decoder gives the frames the
//! built-in one gave: 1024 per packet from the first packet on, with the encoder
//! delay kept. A clip in an older project therefore plays the same frames as before.
//!
//! - Windows (feature `aac-mf`): the Media Foundation AAC decoder ([`mf`]);
//! - macOS (feature `os-codecs`): an `AudioConverter` from AudioToolbox ([`at`]);
//! - elsewhere, and where the system has no decoder for the file (Windows N without the Media
//!   Feature Pack, sample rates up to 24 kHz and above 48 kHz on Windows): FFmpeg decodes the whole
//!   file (`ffmpeg_dec`), served with the same length and first frame.
//!
//! Only what the built-in decoder took goes this way: AAC-LC, mono or stereo, 1024-frame packets,
//! no SBR. Everything else (HE-AAC, 5.1) goes to the whole-file OS decoders as it always did.

#[cfg(all(target_os = "macos", feature = "os-codecs"))]
mod at;
#[cfg(all(windows, feature = "aac-mf"))]
mod mf;

use std::io::{Read, Seek, SeekFrom};

use symphonia::core::codecs::audio::AudioCodecParameters;
use symphonia::core::codecs::audio::well_known;

#[cfg(all(target_os = "macos", feature = "os-codecs"))]
pub(crate) use at::Decoder as SystemDecoder;
#[cfg(all(windows, feature = "aac-mf"))]
pub(crate) use mf::Decoder as SystemDecoder;

use crate::sym::Bits;

/// Frames in one AAC-LC packet.
#[cfg(any(
    all(windows, feature = "aac-mf"),
    all(target_os = "macos", feature = "os-codecs")
))]
const PACKET_FRAMES: usize = 1024;

/// Which decoder reads the AAC-LC packets of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// symphonia's own decoder, when the feature `aac` compiles it in.
    BuiltIn,
    /// The operating system's decoder.
    System,
    /// None: the file is only described (length, rate, tags), not decoded.
    #[cfg_attr(
        all(feature = "aac", not(test)),
        expect(
            dead_code,
            reason = "only the FFmpeg path of the system decoders describes"
        )
    )]
    Describe,
}

impl Source {
    /// What [`crate::open`] uses: the built-in decoder where it is compiled in, else the system's.
    pub(crate) const DEFAULT: Self = if cfg!(feature = "aac") {
        Self::BuiltIn
    } else {
        Self::System
    };
}

/// What a system decoder needs to know about an AAC-LC track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LcTrack {
    /// The AudioSpecificConfig.
    pub(crate) config: Vec<u8>,
    pub(crate) rate: u32,
    /// 1 or 2.
    pub(crate) channels: u32,
}

impl LcTrack {
    /// The track, if it is AAC the built-in decoder takes: AAC-LC without SBR, one or two channels
    /// named by the channel configuration, 1024 frames per packet.
    pub(crate) fn from_params(params: &AudioCodecParameters) -> Option<Self> {
        if params.codec != well_known::CODEC_ID_AAC {
            return None;
        }
        let declared = match &params.channels {
            Some(layout) => Some(u32::try_from(layout.count()).ok()?),
            None => None,
        };
        if let Some(config) = params.extra_data.as_deref() {
            return Self::from_config(config)
                .filter(|track| declared.is_none_or(|channels| channels == track.channels));
        }
        // Without setup data the track header has to do.
        let rate = params.sample_rate?;
        let channels = declared?;
        let index = SAMPLE_RATES.iter().position(|&r| r == rate)?;
        // Object type 2 (5 bits), frequency index (4), channel configuration (4), three zero flags.
        let bits =
            2u16 << 11 | u16::try_from(index).ok()? << 7 | u16::try_from(channels).ok()? << 3;
        Self::from_config(&bits.to_be_bytes())
    }

    fn from_config(config: &[u8]) -> Option<Self> {
        const LC: u32 = 2;
        if crate::sym::is_he_aac(config) {
            return None;
        }
        let mut b = Bits::new(config);
        if b.object_type()? != LC {
            return None;
        }
        let rate = b.frequency()?;
        let channels = b.take(4)?;
        // frameLengthFlag: 960-frame packets.
        if rate == 0 || !(1..=2).contains(&channels) || b.take(1)? != 0 {
            return None;
        }
        Some(Self {
            config: config.to_vec(),
            rate,
            channels,
        })
    }
}

/// Sampling frequencies by index (ISO/IEC 14496-3, table 1.18).
pub(crate) const SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Whether the source is a raw AAC stream: ADTS frames, after an ID3v2 tag if there is one. Two
/// frame headers in a row have to agree, so a stray sync word in other data does not count. The
/// read position is left undefined.
pub(crate) fn is_adts<R: Read + Seek>(src: &mut R) -> bool {
    /// The length of the ADTS frame whose first bytes are `h`.
    fn frame_len(h: [u8; 6]) -> Option<u64> {
        let sync = h[0] == 0xFF && h[1] & 0xF6 == 0xF0;
        let rate_known = usize::from((h[2] >> 2) & 15) < SAMPLE_RATES.len();
        let len = u64::from(h[3] & 3) << 11 | u64::from(h[4]) << 3 | u64::from(h[5] >> 5);
        (sync && rate_known && len > 7).then_some(len)
    }
    let mut at = |pos: u64, buf: &mut [u8]| {
        src.seek(SeekFrom::Start(pos)).is_ok() && src.read_exact(buf).is_ok()
    };
    let mut tag = [0u8; 10];
    if !at(0, &mut tag) {
        return false;
    }
    let mut start = 0;
    if tag.starts_with(b"ID3") {
        // A 28-bit size, seven bits per byte; a footer repeats the header.
        let size = tag[6..]
            .iter()
            .fold(0u64, |n, b| n << 7 | u64::from(b & 0x7F));
        start = 10 + size + if tag[5] & 0x10 != 0 { 10 } else { 0 };
    }
    let mut header = [0u8; 6];
    let Some(len) = at(start, &mut header).then(|| frame_len(header)).flatten() else {
        return false;
    };
    // A stream of one frame has no second header.
    !at(start + len, &mut header) || frame_len(header).is_some()
}

/// Stands in where no system decoder is compiled in: there is never a value of it.
#[cfg(not(any(
    all(windows, feature = "aac-mf"),
    all(target_os = "macos", feature = "os-codecs")
)))]
#[derive(Debug)]
pub(crate) enum SystemDecoder {}

#[cfg(not(any(
    all(windows, feature = "aac-mf"),
    all(target_os = "macos", feature = "os-codecs")
)))]
impl SystemDecoder {
    pub(crate) fn new(_track: &LcTrack) -> Result<Self, crate::AudioFileError> {
        Err(crate::AudioFileError::UnsupportedFormat(
            "AAC: this build uses no system decoder".to_owned(),
        ))
    }

    pub(crate) fn reset(&mut self) -> Result<(), crate::AudioFileError> {
        match *self {}
    }

    pub(crate) fn decode(
        &mut self,
        _packet: &[u8],
        _planes: &mut [Vec<f32>],
    ) -> Result<usize, crate::AudioFileError> {
        match *self {}
    }

    pub(crate) fn finish(
        &mut self,
        _planes: &mut [Vec<f32>],
    ) -> Result<usize, crate::AudioFileError> {
        match *self {}
    }
}

#[cfg(test)]
mod tests;
