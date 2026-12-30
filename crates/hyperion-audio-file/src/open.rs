//! Decoder selection by content sniffing, in the legacy precedence order.
//!
//! Order of HyperION 1.x: MP3 by content, then WAV/AIFF/FLAC/Vorbis, then
//! 64-bit float WAV, then Opus (after Vorbis so `.ogg` Vorbis stays Vorbis), then OS codecs.
//! The file extension is never trusted; it is only passed to symphonia as a probe hint.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use hyperion_compat::content;

use crate::sym::SymphoniaDecoder;
use crate::wav::{WavDecoder, parse_wav};
use crate::{AudioDecoder, AudioFileError};

/// Container family detected from the first bytes of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sniffed {
    /// RIFF/RF64/BW64 WAVE or Sony Wave64.
    Wav,
    /// MPEG audio (ID3v2 header or frame sync).
    Mpeg,
    /// Ogg container.
    Ogg,
    /// Ogg container whose first page carries an `OpusHead` packet.
    OggOpus,
    /// Anything else (symphonia probes it).
    Other,
}

/// Classifies the first bytes of a file.
pub fn sniff(head: &[u8]) -> Sniffed {
    if head.len() >= 12 {
        let riff = &head[0..4] == b"RIFF" || &head[0..4] == b"RF64" || &head[0..4] == b"BW64";
        if riff && &head[8..12] == b"WAVE" {
            return Sniffed::Wav;
        }
    }
    if head.len() >= 16 && head[0..16] == crate::wav::W64_RIFF {
        return Sniffed::Wav;
    }
    if head.len() >= 4 && &head[0..4] == b"OggS" {
        let is_opus = head.windows(8).any(|w| w == b"OpusHead");
        return if is_opus {
            Sniffed::OggOpus
        } else {
            Sniffed::Ogg
        };
    }
    if head.len() >= 3 && &head[0..3] == b"ID3" {
        return Sniffed::Mpeg;
    }
    // MPEG frame sync: 11 set bits, valid version/layer, not "free" bitrate/reserved sample rate.
    if head.len() >= 4 && head[0] == 0xFF && head[1] & 0xE0 == 0xE0 {
        let version = (head[1] >> 3) & 3;
        let layer = (head[1] >> 1) & 3;
        let bitrate = head[2] >> 4;
        let rate = (head[2] >> 2) & 3;
        if version != 1 && layer != 0 && bitrate != 0 && bitrate != 15 && rate != 3 {
            return Sniffed::Mpeg;
        }
    }
    Sniffed::Other
}

/// Opens an audio file with the right decoder.
///
/// AAC-LC is decoded packet by packet by the operating system (Windows with the feature `aac-mf`,
/// macOS with `os-codecs`); where that is not possible, the shipped FFmpeg
/// ([`crate::ffmpeg_dec`]) decodes the file, with the same length and first frame. What the
/// built-in decoders cannot handle otherwise (HE-AAC, WMA) goes to Media Foundation's or
/// AudioToolbox's own file readers, then to FFmpeg.
///
/// # Errors
/// `Io` if the file cannot be read, `UnsupportedFormat` if no decoder recognizes it, `Corrupt` for
/// broken headers.
pub fn open(path: impl AsRef<Path>) -> Result<Box<dyn AudioDecoder>, AudioFileError> {
    hyperion_rt::no_alloc::note_blocking_call();
    let path = path.as_ref();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let io = |e: std::io::Error| AudioFileError::Io(format!("{}: {e}", path.display()));
    let packed = content::open_packed(path);
    let from_pack = packed.is_some();
    let opened = match packed {
        Some(packed) => open_reader(packed.map_err(io)?, ext.as_deref()),
        None => open_reader(File::open(path).map_err(io)?, ext.as_deref()),
    };
    let first = match opened {
        Err(e @ AudioFileError::UnsupportedFormat(_)) => e,
        opened => return opened,
    };
    if from_pack {
        // The decoders below open the file by its name.
        content::ready(path).map_err(io)?;
    }
    // AAC-LC the system decoder does not take. The OS file readers below would drop the encoder
    // delay, which AAC-LC clips have always kept, so they must not get it.
    #[cfg(not(feature = "aac"))]
    if let Some(info) = crate::sym::aac_lc_info(path, ext.as_deref()) {
        return crate::ffmpeg_dec::fallback_for(path, &first, info);
    }
    // What symphonia cannot decode (HE-AAC, WMA, WebM/Matroska audio) goes to the OS codecs, like
    // the legacy Media Foundation reader. The result is labelled `FileFormat::Aac` (the contract
    // has no WMA/WebM variants).
    #[cfg(all(windows, feature = "aac-mf"))]
    if let Ok(dec) = crate::MfDecoder::open(path, crate::FileFormat::Aac) {
        return Ok(Box::new(dec));
    }
    // macOS: AudioToolbox decodes HE-AAC and the other system codecs.
    #[cfg(all(target_os = "macos", feature = "os-codecs"))]
    if let Ok(dec) = crate::AtDecoder::open(path) {
        return Ok(Box::new(dec));
    }
    // Linux, builds without the OS codecs, and systems that lack them (Windows N): FFmpeg, as a
    // separate process.
    crate::ffmpeg_dec::fallback(path, first)
}

/// Opens an audio source (any seekable reader). `extension` is only a probe hint.
///
/// # Errors
/// See [`open`].
pub fn open_reader<R: Read + Seek + Send + Sync + 'static>(
    mut src: R,
    extension: Option<&str>,
) -> Result<Box<dyn AudioDecoder>, AudioFileError> {
    hyperion_rt::no_alloc::note_blocking_call();
    let mut head = [0u8; 4096];
    let n = read_up_to(&mut src, &mut head).map_err(|e| AudioFileError::Io(e.to_string()))?;
    src.seek(SeekFrom::Start(0))
        .map_err(|e| AudioFileError::Io(e.to_string()))?;
    match sniff(&head[..n]) {
        Sniffed::Wav => match parse_wav(&mut src) {
            Ok(layout) => Ok(Box::new(WavDecoder::with_layout(src, layout))),
            // ADPCM, A-law, ... : let symphonia try.
            Err(AudioFileError::UnsupportedFormat(_)) => {
                src.seek(SeekFrom::Start(0))
                    .map_err(|e| AudioFileError::Io(e.to_string()))?;
                Ok(Box::new(SymphoniaDecoder::new(src, extension)?))
            }
            Err(e) => Err(e),
        },
        #[cfg(feature = "opus")]
        Sniffed::OggOpus => Ok(Box::new(crate::opus::OpusDecoder::new(src)?)),
        #[cfg(not(feature = "opus"))]
        Sniffed::OggOpus => Err(AudioFileError::UnsupportedFormat(
            "Ogg Opus needs the `opus` feature".to_owned(),
        )),
        Sniffed::Other if crate::aiff_read::is_aiff(&head[..n]) => {
            // symphonia exposes no AIFF markers/loops: read the chunks ourselves.
            let meta = crate::aiff_read::read_metadata(&mut src);
            src.seek(SeekFrom::Start(0))
                .map_err(|e| AudioFileError::Io(e.to_string()))?;
            let mut dec = SymphoniaDecoder::new(src, extension)?;
            dec.merge_metadata(meta);
            Ok(Box::new(dec))
        }
        // Raw AAC frames: left to the OS codecs or FFmpeg. symphonia could take the data for MP3.
        Sniffed::Mpeg | Sniffed::Other if crate::aac::is_adts(&mut src) => Err(
            AudioFileError::UnsupportedFormat("raw AAC (ADTS)".to_owned()),
        ),
        Sniffed::Mpeg | Sniffed::Ogg | Sniffed::Other => {
            src.seek(SeekFrom::Start(0))
                .map_err(|e| AudioFileError::Io(e.to_string()))?;
            Ok(Box::new(SymphoniaDecoder::new(src, extension)?))
        }
    }
}

fn read_up_to<R: Read>(src: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match src.read(&mut buf[total..])? {
            0 => break,
            n => total += n,
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_possible_truncation,
        clippy::float_cmp,
        clippy::needless_range_loop
    )]
    use std::io::Cursor;

    use hyperion_core::AudioBuffer;

    use super::*;
    use crate::FileFormat;

    fn aiff(bits: u16, channels: u16, frames: &[Vec<i32>]) -> Vec<u8> {
        let n = frames[0].len();
        let width = usize::from(bits / 8);
        let mut data = Vec::new();
        for i in 0..n {
            for ch in 0..usize::from(channels) {
                let v = frames[ch][i].to_be_bytes();
                data.extend_from_slice(&v[4 - width..]);
            }
        }
        let mut comm = Vec::new();
        comm.extend_from_slice(&channels.to_be_bytes());
        comm.extend_from_slice(&(n as u32).to_be_bytes());
        comm.extend_from_slice(&bits.to_be_bytes());
        // 44100 Hz as 80-bit extended: exponent 0x400E, mantissa 0xAC44 << 48.
        comm.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
        let mut ssnd = vec![0u8; 8];
        ssnd.extend_from_slice(&data);
        let mut body = b"AIFF".to_vec();
        body.extend_from_slice(b"COMM");
        body.extend_from_slice(&(comm.len() as u32).to_be_bytes());
        body.extend_from_slice(&comm);
        body.extend_from_slice(b"SSND");
        body.extend_from_slice(&(ssnd.len() as u32).to_be_bytes());
        body.extend_from_slice(&ssnd);
        let mut out = b"FORM".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn sniffing_follows_content_not_extension() {
        assert_eq!(sniff(b"RIFF\0\0\0\0WAVEfmt "), Sniffed::Wav);
        assert_eq!(sniff(b"RF64\xff\xff\xff\xffWAVEds64"), Sniffed::Wav);
        assert_eq!(sniff(b"ID3\x03\0\0\0\0\0\0"), Sniffed::Mpeg);
        assert_eq!(sniff(&[0xFF, 0xFB, 0x90, 0x00]), Sniffed::Mpeg);
        assert_eq!(sniff(&[0xFF, 0xEB, 0x90, 0x00]), Sniffed::Other); // reserved version
        assert_eq!(sniff(b"OggS\0\x02rest"), Sniffed::Ogg);
        assert_eq!(sniff(b"OggS\0\x02.....OpusHead"), Sniffed::OggOpus);
        assert_eq!(sniff(b"fLaC\0\0\0\"rest"), Sniffed::Other);
        assert_eq!(sniff(&[]), Sniffed::Other);
    }

    #[test]
    fn aiff_16_and_24_bit_decode_exactly() {
        for bits in [16u16, 24] {
            let scale = f64::from(1u32 << (bits - 1));
            let ch0: Vec<i32> = (0..1000).map(|i| (i * 31 % 2000) - 1000).collect();
            let ch1: Vec<i32> = (0..1000).map(|i| -((i * 17 % 2000) - 1000)).collect();
            let bytes = aiff(bits, 2, &[ch0.clone(), ch1.clone()]);
            let mut dec = open_reader(Cursor::new(bytes), Some("aif")).unwrap();
            let info = dec.info().clone();
            assert_eq!(info.format, FileFormat::Aiff);
            assert_eq!(info.sample_rate, 44_100);
            assert_eq!(info.channels, 2);
            assert_eq!(info.frames, Some(1000));
            let mut buf = AudioBuffer::new(2, 1000);
            assert_eq!(dec.read(&mut buf.view_mut()).unwrap(), 1000);
            for i in 0..1000 {
                assert_eq!(f64::from(buf.channel(0)[i]), f64::from(ch0[i]) / scale);
                assert_eq!(f64::from(buf.channel(1)[i]), f64::from(ch1[i]) / scale);
            }
            // Seek and re-read.
            dec.seek(500).unwrap();
            let mut tail = AudioBuffer::new(2, 600);
            assert_eq!(dec.read(&mut tail.view_mut()).unwrap(), 500);
            assert_eq!(tail.channel(0)[0], buf.channel(0)[500]);
        }
    }

    #[test]
    fn garbage_is_unsupported_not_a_panic() {
        let err = open_reader(Cursor::new(vec![0x42u8; 5000]), Some("wav"))
            .err()
            .unwrap();
        assert!(matches!(err, AudioFileError::UnsupportedFormat(_)), "{err}");
        assert!(open_reader(Cursor::new(Vec::<u8>::new()), None).is_err());
    }

    #[test]
    fn mislabelled_extension_still_opens_as_wav() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&40u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        for v in [1u16, 1] {
            wav.extend_from_slice(&v.to_le_bytes());
        }
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&[0, 0, 0, 64]);
        let dec = open_reader(Cursor::new(wav), Some("mp3")).unwrap();
        assert_eq!(dec.info().format, FileFormat::Wav);
        assert_eq!(dec.info().frames, Some(2));
    }
}
