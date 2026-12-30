//! FLAC writer (16/24-bit, up to 8 channels) on `flacenc`, streaming: frames are encoded as the
//! audio arrives instead of holding the whole file in memory, and STREAMINFO (MD5, sample count,
//! frame sizes) is patched in place at the end.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, Stream};
use flacenc::config;
use flacenc::error::Verified;
use flacenc::error::Verify;
use flacenc::source::{Context, Fill, FrameBuf};
use hyperion_core::AudioView;

use crate::pcm::BlockQuantizer;
use crate::quant::LEGACY_DITHER_BLOCK;
use crate::{AudioEncoder, AudioFileError, EncoderConfig, FileFormat, Metadata, SampleEncoding};

fn io_err(e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(e.to_string())
}

fn enc_err(what: &str, e: impl std::fmt::Debug) -> AudioFileError {
    AudioFileError::Corrupt(format!("flac {what}: {e:?}"))
}

/// Vorbis-comment block (FLAC metadata type 4) with the tags and loop points of `m`.
fn vorbis_comment(m: &Metadata) -> Option<Vec<u8>> {
    let mut comments: Vec<String> = Vec::new();
    for (k, v) in &m.tags {
        if !k.contains('=') {
            comments.push(format!("{}={v}", k.to_ascii_uppercase()));
        }
    }
    if let Some(bpm) = m.tempo_bpm
        && !comments.iter().any(|c| c.starts_with("BPM="))
    {
        comments.push(format!("BPM={bpm}"));
    }
    if let Some(l) = m.loops.first() {
        comments.push(format!("LOOPSTART={}", l.start));
        comments.push(format!("LOOPLENGTH={}", l.end.saturating_sub(l.start)));
    }
    if comments.is_empty() {
        return None;
    }
    let vendor = "HyperION";
    let mut b = Vec::new();
    b.extend_from_slice(&u32::try_from(vendor.len()).unwrap_or(0).to_le_bytes());
    b.extend_from_slice(vendor.as_bytes());
    b.extend_from_slice(&u32::try_from(comments.len()).unwrap_or(0).to_le_bytes());
    for c in &comments {
        b.extend_from_slice(&u32::try_from(c.len()).unwrap_or(0).to_le_bytes());
        b.extend_from_slice(c.as_bytes());
    }
    Some(b)
}

/// Streaming FLAC encoder.
pub struct FlacEncoder<W: Write + Seek + Send> {
    w: W,
    config: Verified<config::Encoder>,
    stream: Stream,
    fb: FrameBuf,
    ctx: Context,
    quant: BlockQuantizer,
    channels: usize,
    block: usize,
    /// Interleaved quantized samples not yet forming a whole FLAC frame.
    carry: Vec<i32>,
    sink: ByteSink,
    frame_no: usize,
    has_comment: bool,
}

impl<W: Write + Seek + Send> std::fmt::Debug for FlacEncoder<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlacEncoder")
            .field("frames_written", &self.frame_no)
            .finish_non_exhaustive()
    }
}

impl FlacEncoder<BufWriter<File>> {
    /// Creates `path` (truncating it once `cfg` is accepted) and writes a FLAC file described by `cfg`.
    ///
    /// # Errors
    /// `Io` if the file cannot be created, `InvalidConfig` for unsupported settings.
    pub fn create(path: impl AsRef<Path>, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        // Refuse bad settings before the file is emptied.
        FlacEncoder::new(std::io::Cursor::new(Vec::new()), cfg)?;
        let file = File::create(path).map_err(|e| io_err(&e))?;
        Self::new(BufWriter::with_capacity(1 << 20, file), cfg)
    }
}

impl<W: Write + Seek + Send> FlacEncoder<W> {
    /// Starts a FLAC stream in `w`.
    ///
    /// # Errors
    /// `InvalidConfig` unless the format is FLAC with 16 or 24-bit integer samples (the legacy
    /// export limit; FLAC itself allows 4..=32).
    pub fn new(mut w: W, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        if cfg.format != FileFormat::Flac {
            return Err(AudioFileError::InvalidConfig(
                "FlacEncoder writes FLAC only".to_owned(),
            ));
        }
        let bits = match cfg.encoding {
            SampleEncoding::Int { bits } if matches!(bits, 16 | 24) => usize::from(bits),
            other => {
                return Err(AudioFileError::InvalidConfig(format!(
                    "FLAC export supports 16 or 24-bit integer samples, got {other:?}"
                )));
            }
        };
        let channels = usize::from(cfg.channels);
        if !(1..=8).contains(&channels) || cfg.sample_rate == 0 || cfg.sample_rate > 655_350 {
            return Err(AudioFileError::InvalidConfig(
                "FLAC supports 1..=8 channels and sample rates up to 655350 Hz".to_owned(),
            ));
        }
        let mut enc_cfg = config::Encoder::default();
        enc_cfg.multithread = false;
        let config = enc_cfg
            .into_verified()
            .map_err(|e| AudioFileError::InvalidConfig(format!("flac config: {e:?}")))?;
        let block = config.block_size;
        let sample_rate = usize::try_from(cfg.sample_rate).unwrap_or(44_100);
        let mut stream = Stream::new(sample_rate, channels, bits)
            .map_err(|e| AudioFileError::InvalidConfig(format!("flac stream: {e:?}")))?;
        stream
            .stream_info_mut()
            .set_block_sizes(block, block)
            .map_err(|e| AudioFileError::InvalidConfig(format!("flac block size: {e:?}")))?;
        let fb = FrameBuf::with_size(channels, block)
            .map_err(|e| AudioFileError::InvalidConfig(format!("flac frame buffer: {e:?}")))?;
        let comment = vorbis_comment(&cfg.metadata);
        let mut enc = Self {
            w: {
                // Placeholder header; patched in `finish`.
                let header = Self::header_bytes(&stream, comment.as_deref())?;
                w.write_all(&header).map_err(|e| io_err(&e))?;
                w
            },
            config,
            stream,
            fb,
            ctx: Context::new(bits, channels),
            quant: BlockQuantizer::new(u32::try_from(bits).unwrap_or(16), channels, cfg.dither),
            channels,
            block,
            carry: Vec::new(),
            sink: ByteSink::new(),
            frame_no: 0,
            has_comment: comment.is_some(),
        };
        enc.carry.reserve(block * channels * 2);
        Ok(enc)
    }

    /// `fLaC` + STREAMINFO (+ optional VORBIS_COMMENT as the last metadata block).
    fn header_bytes(stream: &Stream, comment: Option<&[u8]>) -> Result<Vec<u8>, AudioFileError> {
        let mut sink = ByteSink::new();
        stream.write(&mut sink).map_err(|e| enc_err("header", e))?;
        let mut bytes = sink.as_slice().to_vec();
        // 4 (marker) + 4 (block header) + 34 (STREAMINFO) = 42 bytes with no frames.
        bytes.truncate(42);
        if let Some(c) = comment {
            // A metadata block's length is 24 bits; a longer one would end inside the text.
            if c.len() > 0xFF_FFFF {
                return Err(AudioFileError::InvalidConfig(
                    "FLAC tags cannot exceed 16 MiB".to_owned(),
                ));
            }
            bytes[4] &= 0x7F; // STREAMINFO is no longer the last metadata block
            bytes.push(0x84); // last block, type 4 = VORBIS_COMMENT
            let len = u32::try_from(c.len()).unwrap_or(0);
            bytes.extend_from_slice(&len.to_be_bytes()[1..]);
            bytes.extend_from_slice(c);
        }
        Ok(bytes)
    }

    /// Samples that exceeded full scale before clamping.
    pub fn clipped_samples(&self) -> u64 {
        self.quant.clipped()
    }

    fn encode_block(&mut self, frames: usize) -> Result<(), AudioFileError> {
        let n = frames * self.channels;
        self.fb
            .fill_interleaved(&self.carry[..n])
            .map_err(|e| enc_err("frame buffer", e))?;
        self.ctx
            .fill_interleaved(&self.carry[..n])
            .map_err(|e| enc_err("context", e))?;
        let frame = flacenc::encode_fixed_size_frame(
            &self.config,
            &self.fb,
            self.frame_no,
            self.stream.stream_info(),
        )
        .map_err(|e| enc_err("encode", e))?;
        self.stream.stream_info_mut().update_frame_info(&frame);
        self.sink.clear();
        frame
            .write(&mut self.sink)
            .map_err(|e| enc_err("frame write", e))?;
        self.w
            .write_all(self.sink.as_slice())
            .map_err(|e| io_err(&e))?;
        self.carry.drain(..n);
        self.frame_no += 1;
        Ok(())
    }

    fn drain(&mut self, final_block: bool) -> Result<(), AudioFileError> {
        while self.carry.len() >= self.block * self.channels {
            self.encode_block(self.block)?;
        }
        if final_block && !self.carry.is_empty() {
            let frames = self.carry.len() / self.channels;
            self.encode_block(frames)?;
        }
        Ok(())
    }
}

impl<W: Write + Seek + Send> AudioEncoder for FlacEncoder<W> {
    fn write(&mut self, input: &AudioView<'_>) -> Result<(), AudioFileError> {
        let channels = self.channels;
        let carry = &mut self.carry;
        self.quant.push(input, |planes, n| {
            for i in 0..n {
                for ch in 0..channels {
                    carry.push(planes[ch * LEGACY_DITHER_BLOCK + i]);
                }
            }
            Ok(())
        })?;
        self.drain(false)
    }

    fn finish(mut self: Box<Self>) -> Result<(), AudioFileError> {
        let channels = self.channels;
        let carry = &mut self.carry;
        self.quant.finish(|planes, n| {
            for i in 0..n {
                for ch in 0..channels {
                    carry.push(planes[ch * LEGACY_DITHER_BLOCK + i]);
                }
            }
            Ok(())
        })?;
        self.drain(true)?;
        let end = self.w.stream_position().map_err(|e| io_err(&e))?;
        // Like libFLAC, STREAMINFO's block-size range ignores a short final frame: min == max for a
        // fixed-block-size stream (strict readers such as symphonia rely on it). A stream that is
        // a single short frame reports that frame's length.
        let total = self.ctx.total_samples();
        let nominal = if self.frame_no <= 1 {
            total.max(16)
        } else {
            self.block
        };
        self.stream
            .stream_info_mut()
            .set_block_sizes(nominal, nominal)
            .map_err(|e| enc_err("block sizes", e))?;
        self.stream
            .stream_info_mut()
            .set_md5_digest(&self.ctx.md5_digest());
        let comment = {
            // Re-serialize the header to extract the final STREAMINFO bytes.
            let mut sink = ByteSink::new();
            self.stream
                .write(&mut sink)
                .map_err(|e| enc_err("header", e))?;
            sink.as_slice()[..42.min(sink.as_slice().len())].to_vec()
        };
        // Only STREAMINFO (bytes 8..42) changes: rewrite exactly that range.
        self.w.seek(SeekFrom::Start(8)).map_err(|e| io_err(&e))?;
        self.w.write_all(&comment[8..42]).map_err(|e| io_err(&e))?;
        self.w.seek(SeekFrom::Start(end)).map_err(|e| io_err(&e))?;
        let _ = self.has_comment;
        self.w.flush().map_err(|e| io_err(&e))
    }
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
    use crate::{Dither, LoopRegion};

    fn cfg(bits: u16, channels: u16, rate: u32) -> EncoderConfig {
        EncoderConfig {
            format: FileFormat::Flac,
            sample_rate: rate,
            channels,
            encoding: SampleEncoding::Int { bits },
            quality: None,
            dither: Dither::None,
            metadata: Metadata::default(),
        }
    }

    fn signal(channels: usize, frames: usize) -> AudioBuffer {
        let mut b = AudioBuffer::new(channels, frames);
        for ch in 0..channels {
            for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
                let t = i as f64 / 44_100.0;
                let v = 0.5 * (2.0 * std::f64::consts::PI * (330.0 + 90.0 * ch as f64) * t).sin()
                    + 0.01 * (((i * 7919) % 101) as f64 - 50.0) / 50.0;
                *s = (v * 32_768.0).round() as f32 / 32_768.0;
            }
        }
        b
    }

    fn encode(c: &EncoderConfig, src: &AudioBuffer, piece: usize) -> Vec<u8> {
        let mut cur = Cursor::new(Vec::new());
        let mut enc = FlacEncoder::new(&mut cur, c).unwrap();
        let v = src.view();
        let mut at = 0;
        while at < v.frames() {
            let n = piece.min(v.frames() - at);
            enc.write(&v.slice(at..at + n)).unwrap();
            at += n;
        }
        Box::new(enc).finish().unwrap();
        cur.into_inner()
    }

    #[test]
    fn round_trip_is_bit_exact() {
        for (bits, channels, frames, piece) in [
            (16u16, 2usize, 50_000usize, 1000usize),
            (24, 2, 30_001, 4096),
            (16, 1, 4096, 4096),
            (24, 6, 9000, 333),
            (16, 2, 1, 1),
        ] {
            let src = signal(channels, frames);
            let bytes = encode(
                &cfg(bits, u16::try_from(channels).unwrap(), 44_100),
                &src,
                piece,
            );
            assert_eq!(&bytes[0..4], b"fLaC");
            let mut dec = crate::open_reader(Cursor::new(bytes), Some("flac")).unwrap();
            let info = dec.info().clone();
            assert_eq!(info.format, FileFormat::Flac);
            assert_eq!(info.frames, Some(frames as u64), "{bits}-bit {channels}ch");
            let mut out = AudioBuffer::new(channels, frames);
            let mut done = 0;
            while done < frames {
                let mut v = out.view_mut();
                let mut part = v.slice_mut(done..frames);
                let n = dec.read(&mut part).unwrap();
                assert!(n > 0);
                done += n;
            }
            let scale = f64::from(1u32 << (bits - 1));
            for ch in 0..channels {
                for i in 0..frames {
                    let want = ((f64::from(src.channel(ch)[i]) * scale).round() / scale) as f32;
                    assert_eq!(
                        out.channel(ch)[i],
                        want,
                        "{bits}-bit {channels}ch ch{ch} i{i}"
                    );
                }
            }
        }
    }

    #[test]
    fn streaminfo_is_patched_and_comments_are_written() {
        let mut c = cfg(16, 2, 48_000);
        c.metadata
            .tags
            .push(("title".to_owned(), "Kick".to_owned()));
        c.metadata.loops.push(LoopRegion {
            start: 100,
            end: 900,
        });
        let src = signal(2, 20_000);
        let bytes = encode(&c, &src, 5000);
        // STREAMINFO: total samples (36 bits) at bytes 21..26 low nibble of 21.
        let total = (u64::from(bytes[21] & 0x0F) << 32)
            | (u64::from(bytes[22]) << 24)
            | (u64::from(bytes[23]) << 16)
            | (u64::from(bytes[24]) << 8)
            | u64::from(bytes[25]);
        assert_eq!(total, 20_000);
        assert_ne!(&bytes[26..42], &[0u8; 16], "MD5 must be filled in");
        let dec = crate::open_reader(Cursor::new(bytes), Some("flac")).unwrap();
        let tags = &dec.info().metadata;
        assert_eq!(
            tags.loops,
            vec![LoopRegion {
                start: 100,
                end: 900
            }]
        );
        assert!(
            tags.tags
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("title") && v == "Kick")
        );
    }

    #[test]
    fn rejects_unsupported_configs() {
        for c in [
            cfg(32, 2, 44_100),
            cfg(8, 2, 44_100),
            cfg(16, 0, 44_100),
            cfg(16, 9, 44_100),
            EncoderConfig {
                format: FileFormat::Wav,
                ..cfg(16, 2, 44_100)
            },
        ] {
            assert!(FlacEncoder::new(Cursor::new(Vec::new()), &c).is_err());
        }
    }

    #[test]
    fn tags_longer_than_a_metadata_block_are_refused() {
        let mut c = cfg(16, 1, 44_100);
        c.metadata.tags.push(("title".to_owned(), String::new()));
        let fixed = vorbis_comment(&c.metadata).unwrap().len();
        c.metadata.tags[0].1 = "x".repeat(0xFF_FFFF - fixed);
        assert!(FlacEncoder::new(Cursor::new(Vec::new()), &c).is_ok());
        c.metadata.tags[0].1.push('x');
        assert!(matches!(
            FlacEncoder::new(Cursor::new(Vec::new()), &c),
            Err(AudioFileError::InvalidConfig(_))
        ));
    }
}
