//! WAV / BWF / RF64 writer.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use hyperion_core::AudioView;

use super::meta::serialize;
use super::{SUBFORMAT_TAIL, TAG_EXTENSIBLE, TAG_FLOAT, TAG_PCM};
use crate::quant::{LEGACY_DITHER_BLOCK, Quantizer};
use crate::{AudioEncoder, AudioFileError, EncoderConfig, FileFormat, SampleEncoding};

fn io_err(e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(e.to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutKind {
    Int(u32),
    F32,
    F64,
}

impl OutKind {
    fn bytes(self) -> usize {
        match self {
            Self::Int(bits) => (bits / 8) as usize,
            Self::F32 => 4,
            Self::F64 => 8,
        }
    }
}

fn channel_mask(channels: u16) -> u32 {
    match channels {
        1 => 0x4,
        2 => 0x3,
        3 => 0x7,
        4 => 0x33,
        5 => 0x37,
        6 => 0x3F,
        8 => 0x63F,
        _ => 0,
    }
}

/// Streaming WAV writer: PCM 16/24/32, float 32/64, BWF/iXML/cue/loop/ACID metadata, automatic
/// switch to RF64 when the file passes 4 GiB (or always for [`FileFormat::Rf64`]).
///
/// Integer output is quantized with the configured dither in 8192-frame blocks so that TPDF
/// output equals the legacy export for identical float input.
pub struct WavEncoder<W: Write + Seek + Send> {
    w: W,
    channels: usize,
    kind: OutKind,
    force_rf64: bool,
    quant: Option<Quantizer>,
    /// Planar staging, `channels` x `LEGACY_DITHER_BLOCK`.
    stage: Vec<f32>,
    staged: usize,
    qbuf: Vec<i32>,
    bytes: Vec<u8>,
    data_len: u64,
    clipped: u64,
    /// Offsets patched at `finish`.
    off_fact: Option<u64>,
    off_data_hdr: u64,
    frames: u64,
    /// Frames (written + staged) covered by the last `checkpoint`.
    checkpointed: Option<u64>,
    /// The sink stands where the committed data ends. `false` after a failed write or seek: the
    /// next write must seek there first.
    at_end: bool,
    /// `bytes` holds the final samples of the staged block: writing them failed, and quantizing
    /// them again would advance the dither twice.
    rendered: bool,
}

impl<W: Write + Seek + Send> std::fmt::Debug for WavEncoder<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WavEncoder")
            .field("channels", &self.channels)
            .field("frames", &self.frames)
            .finish_non_exhaustive()
    }
}

impl WavEncoder<BufWriter<File>> {
    /// Creates `path` (truncating it once `cfg` is accepted) and writes a WAV described by `cfg`.
    ///
    /// # Errors
    /// `Io` if the file cannot be created, `InvalidConfig` for unsupported settings.
    pub fn create(path: impl AsRef<Path>, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        // Refuse bad settings before the file is emptied.
        WavEncoder::new(std::io::Cursor::new(Vec::new()), cfg)?;
        let file = File::create(path).map_err(|e| io_err(&e))?;
        Self::new(BufWriter::with_capacity(1 << 20, file), cfg)
    }
}

impl<W: Write + Seek + Send> WavEncoder<W> {
    /// Starts a WAV in `w` (header and metadata are written immediately).
    ///
    /// # Errors
    /// `InvalidConfig` for an unsupported format/encoding/channel count, `Io` on write errors.
    pub fn new(mut w: W, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        if !matches!(cfg.format, FileFormat::Wav | FileFormat::Rf64) {
            return Err(AudioFileError::InvalidConfig(
                "WavEncoder writes WAV or RF64 only".to_owned(),
            ));
        }
        if cfg.channels == 0 || cfg.sample_rate == 0 {
            return Err(AudioFileError::InvalidConfig(
                "channel count and sample rate must be non-zero".to_owned(),
            ));
        }
        let kind = match cfg.encoding {
            SampleEncoding::Int { bits: 16 } => OutKind::Int(16),
            SampleEncoding::Int { bits: 24 } => OutKind::Int(24),
            SampleEncoding::Int { bits: 32 } => OutKind::Int(32),
            SampleEncoding::Float { bits: 32 } => OutKind::F32,
            SampleEncoding::Float { bits: 64 } => OutKind::F64,
            other => {
                return Err(AudioFileError::InvalidConfig(format!(
                    "unsupported WAV encoding {other:?}"
                )));
            }
        };
        let channels = usize::from(cfg.channels);
        let frame_bytes = kind.bytes() * channels;
        let is_float = matches!(kind, OutKind::F32 | OutKind::F64);
        let extensible = cfg.channels > 2;

        let mut head = Vec::with_capacity(512);
        head.extend_from_slice(b"RIFF");
        head.extend_from_slice(&0u32.to_le_bytes()); // patched
        head.extend_from_slice(b"WAVE");
        // JUNK reserve, converted to ds64 when the file needs RF64.
        head.extend_from_slice(b"JUNK");
        head.extend_from_slice(&28u32.to_le_bytes());
        head.extend_from_slice(&[0u8; 28]);

        let (tag, bits) = match kind {
            OutKind::Int(b) => (TAG_PCM, b),
            OutKind::F32 => (TAG_FLOAT, 32),
            OutKind::F64 => (TAG_FLOAT, 64),
        };
        head.extend_from_slice(b"fmt ");
        let fmt_len: u32 = if extensible { 40 } else { 16 };
        head.extend_from_slice(&fmt_len.to_le_bytes());
        head.extend_from_slice(&(if extensible { TAG_EXTENSIBLE } else { tag }).to_le_bytes());
        head.extend_from_slice(&cfg.channels.to_le_bytes());
        head.extend_from_slice(&cfg.sample_rate.to_le_bytes());
        let block_align = u16::try_from(frame_bytes)
            .map_err(|_| AudioFileError::InvalidConfig("too many channels".to_owned()))?;
        head.extend_from_slice(
            &(cfg.sample_rate.saturating_mul(u32::from(block_align))).to_le_bytes(),
        );
        head.extend_from_slice(&block_align.to_le_bytes());
        head.extend_from_slice(&u16::try_from(bits).unwrap_or(0).to_le_bytes());
        if extensible {
            head.extend_from_slice(&22u16.to_le_bytes());
            head.extend_from_slice(&u16::try_from(bits).unwrap_or(0).to_le_bytes());
            head.extend_from_slice(&channel_mask(cfg.channels).to_le_bytes());
            head.extend_from_slice(&tag.to_le_bytes());
            head.extend_from_slice(&SUBFORMAT_TAIL);
        }
        let off_fact = if is_float {
            head.extend_from_slice(b"fact");
            head.extend_from_slice(&4u32.to_le_bytes());
            let at = head.len() as u64;
            head.extend_from_slice(&0u32.to_le_bytes());
            Some(at)
        } else {
            None
        };
        head.extend_from_slice(&serialize(&cfg.metadata, cfg.sample_rate));
        head.extend_from_slice(b"data");
        let off_data_hdr = head.len() as u64;
        head.extend_from_slice(&0u32.to_le_bytes()); // patched
        w.write_all(&head).map_err(|e| io_err(&e))?;

        let quant = match kind {
            OutKind::Int(bits) => Some(Quantizer::new(bits, channels, cfg.dither)),
            _ => None,
        };
        Ok(Self {
            w,
            channels,
            kind,
            force_rf64: cfg.format == FileFormat::Rf64,
            quant,
            stage: vec![0.0; channels * LEGACY_DITHER_BLOCK],
            staged: 0,
            qbuf: vec![0; channels * LEGACY_DITHER_BLOCK],
            bytes: Vec::with_capacity(frame_bytes * LEGACY_DITHER_BLOCK),
            data_len: 0,
            clipped: 0,
            off_fact,
            off_data_hdr,
            frames: 0,
            checkpointed: None,
            at_end: true,
            rendered: false,
        })
    }

    /// Number of samples that exceeded full scale before clamping (integer targets only).
    pub fn clipped_samples(&self) -> u64 {
        self.clipped
    }

    #[cfg(test)]
    pub(crate) fn sink(&self) -> &W {
        &self.w
    }

    #[cfg(test)]
    pub(crate) fn sink_mut(&mut self) -> &mut W {
        &mut self.w
    }

    #[cfg(test)]
    pub(crate) fn flush_for_test(&mut self) {
        let _ = self.flush_block();
    }

    fn flush_block(&mut self) -> Result<(), AudioFileError> {
        let n = self.staged;
        if n == 0 {
            return Ok(());
        }
        if !self.rendered {
            self.clipped += self.render_staged(false) as u64;
            self.rendered = true;
        }
        self.seek_to_data_end()?;
        self.at_end = false;
        self.w.write_all(&self.bytes).map_err(|e| io_err(&e))?;
        self.at_end = true;
        self.data_len += self.bytes.len() as u64;
        self.frames += n as u64;
        self.staged = 0;
        self.rendered = false;
        Ok(())
    }

    /// Puts the sink back where the committed data ends, if a failure left it elsewhere.
    fn seek_to_data_end(&mut self) -> Result<(), AudioFileError> {
        if !self.at_end {
            self.w
                .seek(SeekFrom::Start(self.off_data_hdr + 4 + self.data_len))
                .map_err(|e| io_err(&e))?;
            self.at_end = true;
        }
        Ok(())
    }

    /// Encodes the staged frames into `self.bytes`; returns the clipped sample count.
    /// `provisional` quantizes with a copy of the quantizer, so its dither/noise-shaping state
    /// does not advance and the real flush later produces the same samples.
    fn render_staged(&mut self, provisional: bool) -> usize {
        let n = self.staged;
        self.bytes.clear();
        let mut clipped = 0usize;
        match self.kind {
            OutKind::Int(bits) => {
                let mut copy;
                let quant = if provisional {
                    copy = self.quant.clone();
                    copy.as_mut()
                } else {
                    self.quant.as_mut()
                };
                let Some(quant) = quant else {
                    return 0;
                };
                for ch in 0..self.channels {
                    let input = &self.stage[ch * LEGACY_DITHER_BLOCK..ch * LEGACY_DITHER_BLOCK + n];
                    let out =
                        &mut self.qbuf[ch * LEGACY_DITHER_BLOCK..ch * LEGACY_DITHER_BLOCK + n];
                    clipped += quant.quantize_channel(ch, input, out);
                }
                let width = (bits / 8) as usize;
                for i in 0..n {
                    for ch in 0..self.channels {
                        let q = self.qbuf[ch * LEGACY_DITHER_BLOCK + i];
                        self.bytes.extend_from_slice(&q.to_le_bytes()[..width]);
                    }
                }
            }
            OutKind::F32 => {
                for i in 0..n {
                    for ch in 0..self.channels {
                        let v = self.stage[ch * LEGACY_DITHER_BLOCK + i];
                        self.bytes.extend_from_slice(&v.to_le_bytes());
                    }
                }
            }
            OutKind::F64 => {
                for i in 0..n {
                    for ch in 0..self.channels {
                        let v = f64::from(self.stage[ch * LEGACY_DITHER_BLOCK + i]);
                        self.bytes.extend_from_slice(&v.to_le_bytes());
                    }
                }
            }
        }
        clipped
    }

    /// Makes the file readable up to the frames written so far without finishing it.
    ///
    /// Writes the staged frames as a provisional tail, patches the RIFF/`data` sizes (`ds64`
    /// for RF64) and the `fact` frame count for that length, flushes the sink and seeks back so
    /// writing continues where the committed data ends; the next block overwrites the
    /// provisional tail. The finished file is byte-identical with or without checkpoints
    /// (integer tails are quantized with a copy of the dither state). A checkpoint with nothing
    /// new since the last one does no I/O. For a recording writer thread, not the audio thread:
    /// it seeks and flushes. Durability (`File::sync_data`) is the caller's.
    ///
    /// # Errors
    /// `Io` if the sink fails. The recording can go on: the next write continues where the
    /// committed data ends, and `finish` writes the sizes again.
    pub fn checkpoint(&mut self) -> Result<(), AudioFileError> {
        hyperion_rt::no_alloc::note_blocking_call();
        let total = self.frames + self.staged as u64;
        if self.checkpointed == Some(total) {
            return Ok(());
        }
        if self.staged > 0 && !self.rendered {
            self.render_staged(true);
        }
        self.seek_to_data_end()?;
        self.at_end = false;
        let written = self.write_provisional(total);
        // Back to the committed end also after a failure, or the next block would land in the
        // header or behind the provisional tail.
        let back = self.seek_to_data_end();
        written.and(back)?;
        self.w.flush().map_err(|e| io_err(&e))?;
        self.checkpointed = Some(total);
        Ok(())
    }

    /// The staged frames in `bytes` as a tail behind the committed data, and the header sizes for
    /// `total` frames. Leaves the sink anywhere.
    fn write_provisional(&mut self, total: u64) -> Result<(), AudioFileError> {
        let mut tail = 0;
        if self.staged > 0 {
            self.w.write_all(&self.bytes).map_err(|e| io_err(&e))?;
            tail = self.bytes.len() as u64;
        }
        let data_len = self.data_len + tail;
        self.patch_header(data_len, total, self.off_data_hdr + 4 + data_len)
    }

    fn finalize(&mut self) -> Result<(), AudioFileError> {
        self.flush_block()?;
        self.seek_to_data_end()?;
        // Pad the data chunk to an even length.
        let pad = self.data_len & 1;
        if pad == 1 {
            self.w.write_all(&[0]).map_err(|e| io_err(&e))?;
        }
        let file_len = self.off_data_hdr + 4 + self.data_len + pad;
        self.patch_header(self.data_len, self.frames, file_len)?;
        self.w
            .seek(SeekFrom::Start(file_len))
            .map_err(|e| io_err(&e))?;
        self.w.flush().map_err(|e| io_err(&e))
    }

    /// Writes the header sizes for `data_len` bytes / `frames` frames in a file of `file_len`
    /// bytes (RF64 `ds64` when required). Leaves the sink positioned inside the header.
    fn patch_header(
        &mut self,
        data_len: u64,
        frames: u64,
        file_len: u64,
    ) -> Result<(), AudioFileError> {
        let riff_size = file_len - 8;
        let rf64 =
            self.force_rf64 || riff_size > u64::from(u32::MAX) || data_len > u64::from(u32::MAX);
        let seek = |w: &mut W, at: u64| w.seek(SeekFrom::Start(at)).map_err(|e| io_err(&e));
        if rf64 {
            seek(&mut self.w, 0)?;
            self.w.write_all(b"RF64").map_err(|e| io_err(&e))?;
            self.w
                .write_all(&u32::MAX.to_le_bytes())
                .map_err(|e| io_err(&e))?;
            seek(&mut self.w, 12)?;
            let mut ds64 = Vec::with_capacity(36);
            ds64.extend_from_slice(b"ds64");
            ds64.extend_from_slice(&28u32.to_le_bytes());
            ds64.extend_from_slice(&riff_size.to_le_bytes());
            ds64.extend_from_slice(&data_len.to_le_bytes());
            ds64.extend_from_slice(&frames.to_le_bytes());
            ds64.extend_from_slice(&0u32.to_le_bytes());
            self.w.write_all(&ds64).map_err(|e| io_err(&e))?;
            seek(&mut self.w, self.off_data_hdr)?;
            self.w
                .write_all(&u32::MAX.to_le_bytes())
                .map_err(|e| io_err(&e))?;
        } else {
            seek(&mut self.w, 4)?;
            let size = u32::try_from(riff_size).unwrap_or(u32::MAX);
            self.w
                .write_all(&size.to_le_bytes())
                .map_err(|e| io_err(&e))?;
            seek(&mut self.w, self.off_data_hdr)?;
            let size = u32::try_from(data_len).unwrap_or(u32::MAX);
            self.w
                .write_all(&size.to_le_bytes())
                .map_err(|e| io_err(&e))?;
        }
        if let Some(at) = self.off_fact {
            seek(&mut self.w, at)?;
            let frames = u32::try_from(frames).unwrap_or(u32::MAX);
            self.w
                .write_all(&frames.to_le_bytes())
                .map_err(|e| io_err(&e))?;
        }
        Ok(())
    }
}

impl<W: Write + Seek + Send> AudioEncoder for WavEncoder<W> {
    fn write(&mut self, input: &AudioView<'_>) -> Result<(), AudioFileError> {
        let frames = input.frames();
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(LEGACY_DITHER_BLOCK - self.staged);
            for ch in 0..self.channels {
                let dst = &mut self.stage[ch * LEGACY_DITHER_BLOCK + self.staged
                    ..ch * LEGACY_DITHER_BLOCK + self.staged + n];
                match input.get_channel(ch) {
                    Some(src) => dst.copy_from_slice(&src[done..done + n]),
                    None => dst.fill(0.0),
                }
            }
            self.staged += n;
            done += n;
            if self.staged == LEGACY_DITHER_BLOCK {
                self.flush_block()?;
            }
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), AudioFileError> {
        self.finalize()
    }
}
