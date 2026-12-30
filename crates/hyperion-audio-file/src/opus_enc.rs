//! Ogg Opus encoder on libopus (feature `opus`).

use std::io::Write;

use hyperion_core::AudioView;

use crate::ogg::OggWriter;
use crate::{AudioEncoder, AudioFileError, EncoderConfig, FileFormat};

/// Opus always runs at 48 kHz.
const OPUS_RATE: u32 = 48_000;

/// Legacy bitrate list of the Opus export (kbit/s); default index 3 = 192 kbit/s.
pub const OPUS_BITRATES_KBPS: [u32; 6] = [96, 128, 160, 192, 256, 320];

/// Samples per Opus frame (20 ms at 48 kHz).
const FRAME: usize = 960;

/// Maps `quality` (0..=1, `None` = default 192 kbit/s) to a bitrate of [`OPUS_BITRATES_KBPS`].
pub fn opus_bitrate_for_quality(quality: Option<f32>) -> u32 {
    match quality {
        None => OPUS_BITRATES_KBPS[3],
        Some(q) => {
            let last = OPUS_BITRATES_KBPS.len() - 1;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let i = (q.clamp(0.0, 1.0) * last as f32).round() as usize;
            OPUS_BITRATES_KBPS[i.min(last)]
        }
    }
}

fn io_err(e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(e.to_string())
}

fn comment(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&u32::try_from(text.len()).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

/// Ogg Opus encoder: 48 kHz, mono or stereo, 20 ms frames, complexity 10, VBR, `Audio` profile,
/// like the legacy export. The header pre-skip is the encoder look-ahead and the final granule
/// position is `pre_skip + input frames`, so decoding yields exactly the frames written.
pub struct OpusEncoder<W: Write + Send> {
    ogg: OggWriter<W>,
    enc: opus::Encoder,
    channels: usize,
    pre_skip: u64,
    pending: Vec<f32>,
    packet: Vec<u8>,
    input_frames: u64,
    encoded_frames: u64,
}

impl<W: Write + Send> std::fmt::Debug for OpusEncoder<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusEncoder")
            .field("input_frames", &self.input_frames)
            .finish_non_exhaustive()
    }
}

impl OpusEncoder<std::io::BufWriter<std::fs::File>> {
    /// Creates `path` and writes an Ogg Opus file described by `cfg`.
    ///
    /// # Errors
    /// `Io` / `InvalidConfig`.
    pub fn create(
        path: impl AsRef<std::path::Path>,
        cfg: &EncoderConfig,
    ) -> Result<Self, AudioFileError> {
        // Refuse bad settings before the file is emptied.
        OpusEncoder::new(Vec::new(), cfg)?;
        let file = std::fs::File::create(path).map_err(|e| io_err(&e))?;
        Self::new(std::io::BufWriter::new(file), cfg)
    }
}

impl<W: Write + Send> OpusEncoder<W> {
    /// Starts an Ogg Opus stream in `w` (headers are written immediately).
    ///
    /// # Errors
    /// `InvalidConfig` unless `cfg` is Opus, 48 kHz, 1 or 2 channels.
    pub fn new(w: W, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        if cfg.format != FileFormat::Opus {
            return Err(AudioFileError::InvalidConfig(
                "OpusEncoder writes Opus only".to_owned(),
            ));
        }
        if cfg.sample_rate != OPUS_RATE {
            return Err(AudioFileError::InvalidConfig(
                "Opus encodes at 48 kHz; resample the input first".to_owned(),
            ));
        }
        let channels = usize::from(cfg.channels);
        let layout = match channels {
            1 => opus::Channels::Mono,
            2 => opus::Channels::Stereo,
            _ => {
                return Err(AudioFileError::InvalidConfig(
                    "Opus export supports mono or stereo".to_owned(),
                ));
            }
        };
        let cfg_err = |e: opus::Error| AudioFileError::InvalidConfig(format!("libopus: {e}"));
        let mut enc =
            opus::Encoder::new(OPUS_RATE, layout, opus::Application::Audio).map_err(cfg_err)?;
        let kbps = opus_bitrate_for_quality(cfg.quality);
        let kbps = if channels == 1 {
            (kbps / 2).max(32)
        } else {
            kbps
        };
        enc.set_bitrate(opus::Bitrate::Bits(
            i32::try_from(kbps * 1000).unwrap_or(192_000),
        ))
        .map_err(cfg_err)?;
        enc.set_vbr(true).map_err(cfg_err)?;
        enc.set_complexity(10).map_err(cfg_err)?;
        let pre_skip = u64::try_from(enc.get_lookahead().map_err(cfg_err)?).unwrap_or(0);

        let serial = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0x4859_5045, |d| d.subsec_nanos() ^ 0x4859_5045);
        let mut ogg = OggWriter::new(w, serial);
        let mut head = b"OpusHead".to_vec();
        head.push(1);
        head.push(u8::try_from(channels).unwrap_or(2));
        head.extend_from_slice(&u16::try_from(pre_skip).unwrap_or(0).to_le_bytes());
        head.extend_from_slice(&cfg.sample_rate.to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        head.push(0); // channel mapping family 0
        ogg.push(&head, 0)?;
        ogg.flush(false)?;

        let mut comments: Vec<String> = vec!["ENCODER=HyperION".to_owned()];
        for (k, v) in &cfg.metadata.tags {
            if !k.contains('=') && !k.eq_ignore_ascii_case("encoder") {
                comments.push(format!("{}={v}", k.to_ascii_uppercase()));
            }
        }
        if let Some(l) = cfg.metadata.loops.first() {
            comments.push(format!("LOOPSTART={}", l.start));
            comments.push(format!("LOOPLENGTH={}", l.end.saturating_sub(l.start)));
        }
        let mut tags_packet = b"OpusTags".to_vec();
        comment(&mut tags_packet, "HyperION");
        tags_packet.extend_from_slice(&u32::try_from(comments.len()).unwrap_or(0).to_le_bytes());
        for c in &comments {
            comment(&mut tags_packet, c);
        }
        ogg.push(&tags_packet, 0)?;
        ogg.flush(false)?;

        Ok(Self {
            ogg,
            enc,
            channels,
            pre_skip,
            pending: Vec::with_capacity(FRAME * channels),
            packet: vec![0u8; 4000],
            input_frames: 0,
            encoded_frames: 0,
        })
    }

    fn encode_frame(&mut self, final_granule: Option<i64>) -> Result<(), AudioFileError> {
        let n = self
            .enc
            .encode_float(&self.pending, &mut self.packet)
            .map_err(|e| AudioFileError::Corrupt(format!("libopus: {e}")))?;
        self.pending.clear();
        self.encoded_frames += FRAME as u64;
        // RFC 7845: a page's granule position counts every 48 kHz sample decoded up to the end of
        // its last packet, pre-skip included; only the final page is cut short (to
        // `pre_skip + input frames`) to trim the zero padding.
        let granule =
            final_granule.unwrap_or_else(|| i64::try_from(self.encoded_frames).unwrap_or(i64::MAX));
        self.ogg.push(&self.packet[..n], granule)
    }
}

impl<W: Write + Send> AudioEncoder for OpusEncoder<W> {
    fn write(&mut self, input: &AudioView<'_>) -> Result<(), AudioFileError> {
        for i in 0..input.frames() {
            for ch in 0..self.channels {
                self.pending
                    .push(input.get_channel(ch).map_or(0.0, |c| c[i]));
            }
            if self.pending.len() == FRAME * self.channels {
                self.encode_frame(None)?;
            }
        }
        self.input_frames += input.frames() as u64;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), AudioFileError> {
        // Encode zeros until the stream covers the input plus the encoder delay; the last
        // granule position trims the padding exactly.
        let target = self.pre_skip + self.input_frames;
        let final_granule = i64::try_from(target).unwrap_or(i64::MAX);
        let mut remaining_real = !self.pending.is_empty();
        while self.encoded_frames < target || remaining_real {
            while self.pending.len() < FRAME * self.channels {
                self.pending.push(0.0);
            }
            let last = self.encoded_frames + FRAME as u64 >= target;
            self.encode_frame(last.then_some(final_granule))?;
            remaining_real = false;
        }
        if self.encoded_frames == 0 {
            // An empty stream still needs one silent audio packet.
            self.pending.resize(FRAME * self.channels, 0.0);
            self.encode_frame(Some(i64::try_from(self.pre_skip).unwrap_or(0)))?;
        }
        self.ogg.flush(true)?;
        self.ogg.finish().map(|_| ())
    }
}
