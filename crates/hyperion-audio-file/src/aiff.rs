//! AIFF writer (big-endian integer PCM, 8/16/24/32 bit) with name/author/comment text chunks,
//! `MARK` cue markers and `INST` sustain-loop points.
//!
//! Written from the AIFF 1.3 specification. Reading is done by symphonia.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use hyperion_core::AudioView;

use crate::pcm::BlockQuantizer;
use crate::quant::LEGACY_DITHER_BLOCK;
use crate::{AudioEncoder, AudioFileError, EncoderConfig, FileFormat, Metadata, SampleEncoding};

fn io_err(e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(e.to_string())
}

fn too_long() -> AudioFileError {
    AudioFileError::InvalidConfig("AIFF cannot exceed 4 GiB".to_owned())
}

/// Encodes an integer sample rate as an IEEE 754 80-bit extended float (big endian).
fn extended80(rate: u32) -> [u8; 10] {
    if rate == 0 {
        return [0; 10];
    }
    let v = u64::from(rate);
    let lz = v.leading_zeros();
    let mantissa = v << lz;
    let exponent = u16::try_from(16_383 + 63 - u64::from(lz)).unwrap_or(0);
    let mut out = [0u8; 10];
    out[..2].copy_from_slice(&exponent.to_be_bytes());
    out[2..].copy_from_slice(&mantissa.to_be_bytes());
    out
}

fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&u32::try_from(body.len()).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(body);
    if body.len() & 1 == 1 {
        out.push(0);
    }
}

/// Pascal string (length byte, text, padded to even total length).
fn pstring(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let n = bytes.len().min(255);
    let mut v = vec![u8::try_from(n).unwrap_or(255)];
    v.extend_from_slice(&bytes[..n]);
    if v.len() & 1 == 1 {
        v.push(0);
    }
    v
}

fn tag<'a>(m: &'a Metadata, key: &str) -> Option<&'a str> {
    m.tags
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn u16_frame(v: u64) -> u16 {
    u16::try_from(v.min(u64::from(u16::MAX))).unwrap_or(u16::MAX)
}

fn metadata_chunks(m: &Metadata) -> Vec<u8> {
    let mut out = Vec::new();
    for (id, key) in [
        (b"NAME", "title"),
        (b"AUTH", "artist"),
        (b"ANNO", "comment"),
        (b"(c) ", "copyright"),
    ] {
        if let Some(t) = tag(m, key) {
            push_chunk(&mut out, id, t.as_bytes());
        }
    }
    // Markers: cue points first, then the loop begin/end points of the sustain loop.
    let mut markers: Vec<(u16, u32, String)> = Vec::new();
    for (i, c) in m.cues.iter().enumerate() {
        markers.push((
            u16::try_from(i + 1).unwrap_or(u16::MAX),
            u32::try_from(c.frame).unwrap_or(u32::MAX),
            c.label.clone(),
        ));
    }
    let mut inst_loop = None;
    if let Some(l) = m.loops.first() {
        let base = u16::try_from(markers.len() + 1).unwrap_or(u16::MAX);
        markers.push((
            base,
            u32::try_from(l.start).unwrap_or(u32::MAX),
            "loop start".to_owned(),
        ));
        markers.push((
            base.saturating_add(1),
            u32::try_from(l.end).unwrap_or(u32::MAX),
            "loop end".to_owned(),
        ));
        inst_loop = Some((base, base.saturating_add(1)));
    }
    if !markers.is_empty() {
        let mut b = u16_frame(markers.len() as u64).to_be_bytes().to_vec();
        for (id, pos, name) in &markers {
            b.extend_from_slice(&id.to_be_bytes());
            b.extend_from_slice(&pos.to_be_bytes());
            b.extend_from_slice(&pstring(name));
        }
        push_chunk(&mut out, b"MARK", &b);
    }
    if inst_loop.is_some() || m.root_key.is_some() {
        let mut b = Vec::with_capacity(20);
        b.push(m.root_key.unwrap_or(60)); // baseNote
        b.push(0); // detune
        b.extend_from_slice(&[0, 127, 0, 127]); // low/high note, low/high velocity
        b.extend_from_slice(&0i16.to_be_bytes()); // gain
        match inst_loop {
            Some((start, end)) => {
                b.extend_from_slice(&1u16.to_be_bytes()); // forward looping
                b.extend_from_slice(&start.to_be_bytes());
                b.extend_from_slice(&end.to_be_bytes());
            }
            None => b.extend_from_slice(&[0; 6]),
        }
        b.extend_from_slice(&[0; 6]); // release loop: none
        push_chunk(&mut out, b"INST", &b);
    }
    out
}

/// Streaming AIFF writer.
pub struct AiffEncoder<W: Write + Seek + Send> {
    w: W,
    channels: usize,
    width: usize,
    quant: BlockQuantizer,
    bytes: Vec<u8>,
    data_len: u64,
    frames: u64,
    off_comm_frames: u64,
    off_ssnd_size: u64,
    /// Frames accepted by `write` (some may still wait in `quant`).
    accepted: u64,
    /// Largest `FORM` size; tests lower it.
    limit: u64,
}

impl<W: Write + Seek + Send> std::fmt::Debug for AiffEncoder<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiffEncoder")
            .field("frames", &self.frames)
            .finish_non_exhaustive()
    }
}

impl AiffEncoder<BufWriter<File>> {
    /// Creates `path` (truncating it once `cfg` is accepted) and writes an AIFF described by `cfg`.
    ///
    /// # Errors
    /// `Io` if the file cannot be created, `InvalidConfig` for unsupported settings.
    pub fn create(path: impl AsRef<Path>, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        // Refuse bad settings before the file is emptied.
        AiffEncoder::new(std::io::Cursor::new(Vec::new()), cfg)?;
        let file = File::create(path).map_err(|e| io_err(&e))?;
        Self::new(BufWriter::with_capacity(1 << 20, file), cfg)
    }
}

impl<W: Write + Seek + Send> AiffEncoder<W> {
    /// Starts an AIFF in `w`.
    ///
    /// # Errors
    /// `InvalidConfig` unless the format is AIFF with 8/16/24/32-bit integer samples.
    pub fn new(mut w: W, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        if cfg.format != FileFormat::Aiff {
            return Err(AudioFileError::InvalidConfig(
                "AiffEncoder writes AIFF only".to_owned(),
            ));
        }
        let bits = match cfg.encoding {
            SampleEncoding::Int { bits } if matches!(bits, 8 | 16 | 24 | 32) => u32::from(bits),
            other => {
                return Err(AudioFileError::InvalidConfig(format!(
                    "AIFF supports 8/16/24/32-bit integer samples, got {other:?}"
                )));
            }
        };
        if cfg.channels == 0 || cfg.sample_rate == 0 {
            return Err(AudioFileError::InvalidConfig(
                "channel count and sample rate must be non-zero".to_owned(),
            ));
        }
        let channels = usize::from(cfg.channels);
        let mut head = Vec::new();
        head.extend_from_slice(b"FORM");
        head.extend_from_slice(&0u32.to_be_bytes()); // patched
        head.extend_from_slice(b"AIFF");
        let mut comm = Vec::with_capacity(18);
        comm.extend_from_slice(&cfg.channels.to_be_bytes());
        comm.extend_from_slice(&0u32.to_be_bytes()); // patched
        comm.extend_from_slice(&u16::try_from(bits).unwrap_or(16).to_be_bytes());
        comm.extend_from_slice(&extended80(cfg.sample_rate));
        head.extend_from_slice(b"COMM");
        head.extend_from_slice(&18u32.to_be_bytes());
        let off_comm_frames = (head.len() + 2) as u64;
        head.extend_from_slice(&comm);
        head.extend_from_slice(&metadata_chunks(&cfg.metadata));
        head.extend_from_slice(b"SSND");
        let off_ssnd_size = head.len() as u64;
        head.extend_from_slice(&0u32.to_be_bytes()); // patched
        head.extend_from_slice(&[0u8; 8]); // offset + blockSize
        w.write_all(&head).map_err(|e| io_err(&e))?;
        let width = (bits / 8) as usize;
        Ok(Self {
            w,
            channels,
            width,
            quant: BlockQuantizer::new(bits, channels, cfg.dither),
            bytes: Vec::with_capacity(width * channels * LEGACY_DITHER_BLOCK),
            data_len: 0,
            frames: 0,
            off_comm_frames,
            off_ssnd_size,
            accepted: 0,
            limit: u64::from(u32::MAX),
        })
    }

    /// Samples that exceeded full scale before clamping.
    pub fn clipped_samples(&self) -> u64 {
        self.quant.clipped()
    }

    /// The `FORM` size of a file holding `frames` frames.
    fn form_size(&self, frames: u64) -> u64 {
        let data = frames.saturating_mul((self.channels * self.width) as u64);
        // Sound data starts after the SSND size, offset and block size; `FORM` counts from byte 8.
        (self.off_ssnd_size + 12 - 8)
            .saturating_add(data)
            .saturating_add(data & 1)
    }

    fn emit(
        w: &mut W,
        bytes: &mut Vec<u8>,
        channels: usize,
        width: usize,
        planes: &[i32],
        n: usize,
    ) -> Result<u64, AudioFileError> {
        bytes.clear();
        for i in 0..n {
            for ch in 0..channels {
                let q = planes[ch * LEGACY_DITHER_BLOCK + i];
                // 8-bit AIFF is signed; take the low `width` bytes of the big-endian value.
                bytes.extend_from_slice(&q.to_be_bytes()[4 - width..]);
            }
        }
        w.write_all(bytes).map_err(|e| io_err(&e))?;
        Ok(bytes.len() as u64)
    }
}

impl<W: Write + Seek + Send> AudioEncoder for AiffEncoder<W> {
    fn write(&mut self, input: &AudioView<'_>) -> Result<(), AudioFileError> {
        let accepted = self.accepted + input.frames() as u64;
        // Refused here, not after gigabytes are on disk.
        if self.form_size(accepted) > self.limit {
            return Err(too_long());
        }
        self.accepted = accepted;
        let (channels, width) = (self.channels, self.width);
        let (w, bytes) = (&mut self.w, &mut self.bytes);
        let (mut len, mut frames) = (0u64, 0u64);
        self.quant.push(input, |planes, n| {
            len += Self::emit(w, bytes, channels, width, planes, n)?;
            frames += n as u64;
            Ok(())
        })?;
        self.data_len += len;
        self.frames += frames;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), AudioFileError> {
        let (channels, width) = (self.channels, self.width);
        let (w, bytes) = (&mut self.w, &mut self.bytes);
        let (mut len, mut frames) = (0u64, 0u64);
        self.quant.finish(|planes, n| {
            len += Self::emit(w, bytes, channels, width, planes, n)?;
            frames += n as u64;
            Ok(())
        })?;
        self.data_len += len;
        self.frames += frames;
        if self.data_len & 1 == 1 {
            self.w.write_all(&[0]).map_err(|e| io_err(&e))?;
        }
        let end = self.w.stream_position().map_err(|e| io_err(&e))?;
        if end - 8 > self.limit {
            return Err(too_long());
        }
        let patch = |w: &mut W, at: u64, v: u32| -> Result<(), AudioFileError> {
            w.seek(SeekFrom::Start(at)).map_err(|e| io_err(&e))?;
            w.write_all(&v.to_be_bytes()).map_err(|e| io_err(&e))
        };
        patch(&mut self.w, 4, u32::try_from(end - 8).unwrap_or(u32::MAX))?;
        patch(
            &mut self.w,
            self.off_comm_frames,
            u32::try_from(self.frames).unwrap_or(u32::MAX),
        )?;
        patch(
            &mut self.w,
            self.off_ssnd_size,
            u32::try_from(self.data_len + 8).unwrap_or(u32::MAX),
        )?;
        self.w.seek(SeekFrom::Start(end)).map_err(|e| io_err(&e))?;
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
    use crate::{CuePoint, Dither, LoopRegion};

    fn cfg(bits: u16, channels: u16, rate: u32) -> EncoderConfig {
        EncoderConfig {
            format: FileFormat::Aiff,
            sample_rate: rate,
            channels,
            encoding: SampleEncoding::Int { bits },
            quality: None,
            dither: Dither::None,
            metadata: Metadata::default(),
        }
    }

    #[test]
    fn extended_float_encodes_common_rates() {
        assert_eq!(
            extended80(44_100),
            [0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            extended80(48_000),
            [0x40, 0x0E, 0xBB, 0x80, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            extended80(96_000),
            [0x40, 0x0F, 0xBB, 0x80, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            extended80(8_000),
            [0x40, 0x0B, 0xFA, 0x00, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn round_trip_through_the_reader_is_bit_exact() {
        for (bits, channels, rate) in [
            (16u16, 2u16, 44_100u32),
            (24, 2, 48_000),
            (24, 1, 96_000),
            (32, 2, 44_100),
            (8, 1, 22_050),
        ] {
            let frames = 20_000;
            let scale = f64::from(1u32 << (bits - 1));
            let mut src = AudioBuffer::new(usize::from(channels), frames);
            for ch in 0..usize::from(channels) {
                for (i, s) in src.channel_mut(ch).iter_mut().enumerate() {
                    // Values exactly representable at this depth (and in f32).
                    let k = ((i * 37 + ch * 11) % 200) as i32 - 100;
                    *s = (f64::from(k) / 128.0) as f32;
                }
            }
            let mut cur = Cursor::new(Vec::new());
            {
                let mut enc = AiffEncoder::new(&mut cur, &cfg(bits, channels, rate)).unwrap();
                enc.write(&src.view().slice(0..7000)).unwrap();
                enc.write(&src.view().slice(7000..frames)).unwrap();
                Box::new(enc).finish().unwrap();
            }
            let bytes = cur.into_inner();
            assert_eq!(&bytes[0..4], b"FORM");
            assert_eq!(
                u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize,
                bytes.len() - 8
            );
            let mut dec = crate::open_reader(Cursor::new(bytes), Some("aiff")).unwrap();
            let info = dec.info().clone();
            assert_eq!(info.format, FileFormat::Aiff);
            assert_eq!(info.sample_rate, rate);
            assert_eq!(info.channels, channels);
            assert_eq!(info.frames, Some(frames as u64));
            let mut out = AudioBuffer::new(usize::from(channels), frames);
            let mut done = 0;
            while done < frames {
                let mut view = out.view_mut();
                let mut part = view.slice_mut(done..frames);
                let n = dec.read(&mut part).unwrap();
                assert!(n > 0);
                done += n;
            }
            for ch in 0..usize::from(channels) {
                for i in 0..frames {
                    let want = (f64::from(src.channel(ch)[i]) * scale).round() / scale;
                    assert_eq!(
                        f64::from(out.channel(ch)[i]),
                        want,
                        "{bits}-bit ch{ch} frame {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn metadata_chunks_are_well_formed() {
        let mut c = cfg(16, 1, 44_100);
        c.metadata = Metadata {
            tags: vec![("title".to_owned(), "Kick".to_owned())],
            root_key: Some(48),
            loops: vec![LoopRegion { start: 10, end: 90 }],
            cues: vec![CuePoint {
                frame: 5,
                label: "a".to_owned(),
            }],
            ..Metadata::default()
        };
        let mut cur = Cursor::new(Vec::new());
        let mut enc = AiffEncoder::new(&mut cur, &c).unwrap();
        enc.write(&AudioBuffer::new(1, 100).view()).unwrap();
        Box::new(enc).finish().unwrap();
        let bytes = cur.into_inner();
        for id in [&b"NAME"[..], b"MARK", b"INST", b"SSND", b"COMM"] {
            assert!(
                bytes.windows(4).any(|w| w == id),
                "missing {}",
                String::from_utf8_lossy(id)
            );
        }
        // Still decodes.
        assert!(crate::open_reader(Cursor::new(bytes), Some("aif")).is_ok());
    }

    #[test]
    fn rejects_unsupported_configs() {
        let mut c = cfg(16, 2, 44_100);
        c.encoding = SampleEncoding::Float { bits: 32 };
        assert!(AiffEncoder::new(Cursor::new(Vec::new()), &c).is_err());
        c = cfg(12, 2, 44_100);
        assert!(AiffEncoder::new(Cursor::new(Vec::new()), &c).is_err());
        c = cfg(16, 0, 44_100);
        assert!(AiffEncoder::new(Cursor::new(Vec::new()), &c).is_err());
    }

    /// Audio that cannot fit the 32-bit sizes is refused at the first block that passes the limit,
    /// and what was accepted before still finishes as a valid file.
    #[test]
    fn audio_past_the_size_limit_is_refused_while_writing() {
        let mut cur = Cursor::new(Vec::new());
        let mut enc = AiffEncoder::new(&mut cur, &cfg(24, 1, 48_000)).unwrap();
        enc.limit = enc.off_ssnd_size + 4 + 3 * 1001 + 1;
        enc.write(&AudioBuffer::new(1, 1000).view()).unwrap();
        assert!(matches!(
            enc.write(&AudioBuffer::new(1, 2).view()),
            Err(AudioFileError::InvalidConfig(_))
        ));
        enc.write(&AudioBuffer::new(1, 1).view()).unwrap();
        let limit = enc.limit;
        Box::new(enc).finish().unwrap();
        let bytes = cur.into_inner();
        assert_eq!(bytes.len() as u64 - 8, limit);
        let dec = crate::open_reader(Cursor::new(bytes), Some("aiff")).unwrap();
        assert_eq!(dec.info().frames, Some(1001));
    }
}
