//! Ogg Vorbis encoder on libvorbis (aoTuV/Lancer through `vorbis_rs`; feature `vorbis`).

use std::io::Write;
use std::num::{NonZeroU8, NonZeroU32};

use hyperion_core::AudioView;
use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoder, VorbisEncoderBuilder};

use crate::{AudioEncoder, AudioFileError, EncoderConfig, FileFormat};

/// Legacy export quality: libvorbis quality 0.8 (about 256 kbit/s).
pub const DEFAULT_VORBIS_QUALITY: f32 = 0.8;

fn cfg_err(e: impl std::fmt::Debug) -> AudioFileError {
    AudioFileError::InvalidConfig(format!("vorbis: {e:?}"))
}

fn io_err(e: impl std::fmt::Debug) -> AudioFileError {
    AudioFileError::Io(format!("vorbis: {e:?}"))
}

/// Ogg Vorbis encoder: VBR by quality (`EncoderConfig::quality`, 0..=1 mapped directly to the
/// libvorbis quality factor).
pub struct VorbisFileEncoder<W: Write + Send> {
    enc: VorbisEncoder<W>,
    channels: usize,
}

// SAFETY: the libvorbis/libogg encoder state is plain heap data without thread affinity; the
// encoder is only ever used through `&mut self`, one thread at a time.
unsafe impl<W: Write + Send> Send for VorbisFileEncoder<W> {}

impl<W: Write + Send> std::fmt::Debug for VorbisFileEncoder<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VorbisFileEncoder")
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

impl VorbisFileEncoder<std::io::BufWriter<std::fs::File>> {
    /// Creates `path` and writes an Ogg Vorbis file described by `cfg`.
    ///
    /// # Errors
    /// `Io` / `InvalidConfig`.
    pub fn create(
        path: impl AsRef<std::path::Path>,
        cfg: &EncoderConfig,
    ) -> Result<Self, AudioFileError> {
        // Refuse bad settings before the file is emptied.
        VorbisFileEncoder::new(Vec::new(), cfg)?;
        let file = std::fs::File::create(path).map_err(io_err)?;
        Self::new(std::io::BufWriter::new(file), cfg)
    }
}

impl<W: Write + Send> VorbisFileEncoder<W> {
    /// Starts an Ogg Vorbis stream in `w`.
    ///
    /// # Errors
    /// `InvalidConfig` for a format other than Vorbis, zero channels/rate or a libvorbis failure.
    pub fn new(w: W, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        if cfg.format != FileFormat::OggVorbis {
            return Err(AudioFileError::InvalidConfig(
                "VorbisFileEncoder writes Vorbis only".to_owned(),
            ));
        }
        let rate =
            NonZeroU32::new(cfg.sample_rate).ok_or_else(|| cfg_err("sample rate is zero"))?;
        let channels = NonZeroU8::new(u8::try_from(cfg.channels).map_err(cfg_err)?)
            .ok_or_else(|| cfg_err("channel count is zero"))?;
        let serial = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0x4859, |d| {
                i32::try_from(d.subsec_nanos() & 0x7FFF_FFFF).unwrap_or(1)
            });
        let mut builder = VorbisEncoderBuilder::new_with_serial(rate, channels, w, serial);
        let quality = cfg
            .quality
            .unwrap_or(DEFAULT_VORBIS_QUALITY)
            .clamp(-0.2, 1.0);
        builder.bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
            target_quality: quality,
        });
        builder
            .comment_tag("ENCODER", "HyperION")
            .map_err(cfg_err)?;
        for (k, v) in &cfg.metadata.tags {
            if !k.contains('=') && !k.eq_ignore_ascii_case("encoder") {
                builder
                    .comment_tag(k.to_ascii_uppercase(), v.clone())
                    .map_err(cfg_err)?;
            }
        }
        if let Some(bpm) = cfg.metadata.tempo_bpm
            && !cfg
                .metadata
                .tags
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("bpm"))
        {
            builder
                .comment_tag("BPM", format!("{bpm}"))
                .map_err(cfg_err)?;
        }
        if let Some(l) = cfg.metadata.loops.first() {
            builder
                .comment_tag("LOOPSTART", l.start.to_string())
                .map_err(cfg_err)?;
            builder
                .comment_tag("LOOPLENGTH", l.end.saturating_sub(l.start).to_string())
                .map_err(cfg_err)?;
        }
        let enc = builder.build().map_err(cfg_err)?;
        Ok(Self {
            enc,
            channels: usize::from(cfg.channels),
        })
    }
}

impl<W: Write + Send> AudioEncoder for VorbisFileEncoder<W> {
    fn write(&mut self, input: &AudioView<'_>) -> Result<(), AudioFileError> {
        let frames = input.frames();
        let mut at = 0;
        // libvorbis recommends small blocks; 4096 keeps call overhead low.
        while at < frames {
            let n = (frames - at).min(4096);
            let mut block: Vec<&[f32]> = Vec::with_capacity(self.channels);
            let mut padding = Vec::new();
            for ch in 0..self.channels {
                match input.get_channel(ch) {
                    Some(c) => block.push(&c[at..at + n]),
                    None => {
                        padding.push(vec![0.0f32; n]);
                    }
                }
            }
            if !padding.is_empty() {
                // Fewer input channels than configured: pad with silence.
                for p in &padding {
                    block.push(p);
                }
            }
            self.enc.encode_audio_block(&block).map_err(io_err)?;
            at += n;
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<(), AudioFileError> {
        self.enc.finish().map(|_| ()).map_err(io_err)
    }
}
