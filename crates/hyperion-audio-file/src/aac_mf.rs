//! AAC-LC in an MP4/M4A container through the Windows Media Foundation encoder (feature
//! `aac-mf`, Windows only), like the legacy export.
//!
//! The Microsoft AAC encoder takes 44.1/48 kHz mono or stereo 16-bit PCM and 96/128/160/192
//! kbit/s. The legacy UI also offered 256/320 kbit/s and silently clamped them to 192; here
//! [`AAC_BITRATES_KBPS`] lists only what the encoder really does, and the 16-bit conversion is
//! dithered (TPDF) like the other integer exports (the legacy path truncated).

use std::fs::File;
use std::path::Path;

use hyperion_core::AudioView;
use windows::Win32::Media::MediaFoundation::{
    IMFSinkWriter, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_TRANSCODE_CONTAINERTYPE, MFAudioFormat_AAC,
    MFAudioFormat_PCM, MFMediaType_Audio, MFSTARTUP_FULL, MFTranscodeContainerType_MPEG4,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HSTRING;

use crate::media_foundation::{
    Session, create_attributes, create_media_type, create_memory_buffer, create_sample,
    create_sink_writer,
};
use crate::pcm::BlockQuantizer;
use crate::quant::LEGACY_DITHER_BLOCK;
use crate::{AudioEncoder, AudioFileError, EncoderConfig, FileFormat};

/// Bitrates (kbit/s) the Windows AAC encoder supports; default index 3 = 192 kbit/s.
pub const AAC_BITRATES_KBPS: [u32; 4] = [96, 128, 160, 192];

/// Maps `quality` (0..=1, `None` = 192 kbit/s) to an entry of [`AAC_BITRATES_KBPS`].
pub fn aac_bitrate_for_quality(quality: Option<f32>) -> u32 {
    match quality {
        None => AAC_BITRATES_KBPS[3],
        Some(q) => {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let i = (q.clamp(0.0, 1.0) * 3.0).round() as usize;
            AAC_BITRATES_KBPS[i.min(3)]
        }
    }
}

fn mf_err(what: &str, e: &windows::core::Error) -> AudioFileError {
    AudioFileError::Io(format!("Media Foundation {what}: {e}"))
}

/// AAC/M4A encoder.
pub struct AacEncoder {
    writer: IMFSinkWriter,
    path: std::path::PathBuf,
    quant: BlockQuantizer,
    channels: usize,
    rate: u32,
    bytes: Vec<u8>,
    frames_written: u64,
    finished: bool,
    /// Declared last: an unfinished writer is released before Media Foundation shuts down.
    _session: Session,
}

// SAFETY: the COM objects are created on a multithreaded-apartment thread and the encoder is only
// ever used by one thread at a time (all methods take `&mut self`), which MF's free-threaded sink
// writer allows.
unsafe impl Send for AacEncoder {}

impl std::fmt::Debug for AacEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AacEncoder")
            .field("frames_written", &self.frames_written)
            .finish_non_exhaustive()
    }
}

impl AacEncoder {
    /// Creates `path` (`.m4a`) and starts an AAC encode.
    ///
    /// # Errors
    /// `InvalidConfig` unless the format is AAC, mono/stereo at 44.1 or 48 kHz; `Io` if Media
    /// Foundation or its AAC encoder is unavailable.
    pub fn create(path: impl AsRef<Path>, cfg: &EncoderConfig) -> Result<Self, AudioFileError> {
        if cfg.format != FileFormat::Aac {
            return Err(AudioFileError::InvalidConfig(
                "AacEncoder writes AAC only".to_owned(),
            ));
        }
        if !(1..=2).contains(&cfg.channels) || !matches!(cfg.sample_rate, 44_100 | 48_000) {
            return Err(AudioFileError::InvalidConfig(
                "the Windows AAC encoder takes mono/stereo at 44.1 or 48 kHz; resample first"
                    .to_owned(),
            ));
        }
        let path = path.as_ref();
        // The container is set explicitly (MPEG-4), so any file name works: the transcoder
        // writes to a temporary `.part` name. The file must not exist as a stale read-only
        // leftover.
        let _ = File::create(path).map_err(|e| AudioFileError::Io(e.to_string()))?;
        let channels = u32::from(cfg.channels);
        let bytes_per_sec = aac_bitrate_for_quality(cfg.quality) * 1000 / 8;

        // SAFETY: plain COM initialisation; failure of `CoInitializeEx` because the thread is
        // already in another apartment mode is harmless (MF is free-threaded).
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let session = Session::start(MFSTARTUP_FULL).map_err(|e| mf_err("startup", &e))?;
        let build = || -> windows::core::Result<IMFSinkWriter> {
            // SAFETY: every call below passes valid COM interface pointers created in this
            // function; media-type attributes use documented GUID keys and value types.
            unsafe {
                let attributes = create_attributes(1)?;
                attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
                let writer = create_sink_writer(
                    &HSTRING::from(&*path.to_string_lossy()),
                    Some(&attributes),
                )?;
                let out = create_media_type()?;
                out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, cfg.sample_rate)?;
                out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec)?;
                let stream = writer.AddStream(&out)?;
                let input = create_media_type()?;
                input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, cfg.sample_rate)?;
                input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)?;
                input.SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    cfg.sample_rate * channels * 2,
                )?;
                writer.SetInputMediaType(stream, &input, None)?;
                writer.BeginWriting()?;
                Ok(writer)
            }
        };
        let writer = build().map_err(|e| mf_err("AAC writer setup", &e))?;
        let ch = usize::from(cfg.channels);
        Ok(Self {
            writer,
            path: path.to_owned(),
            quant: BlockQuantizer::new(16, ch, cfg.dither),
            channels: ch,
            rate: cfg.sample_rate,
            bytes: Vec::with_capacity(2 * ch * LEGACY_DITHER_BLOCK),
            frames_written: 0,
            finished: false,
            _session: session,
        })
    }

    fn submit(&mut self, frames: usize) -> Result<(), AudioFileError> {
        let len = u32::try_from(self.bytes.len())
            .map_err(|_| AudioFileError::InvalidConfig("block too large".to_owned()))?;
        // SAFETY: the buffer is created with `len` bytes of capacity, locked for the copy and
        // unlocked before it is handed to the sample; all interfaces are valid for the call.
        let r = unsafe {
            (|| -> windows::core::Result<()> {
                let buffer = create_memory_buffer(len)?;
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(self.bytes.as_ptr(), ptr, self.bytes.len());
                buffer.Unlock()?;
                buffer.SetCurrentLength(len)?;
                let sample = create_sample()?;
                sample.AddBuffer(&buffer)?;
                let rate = i64::from(self.rate);
                let start =
                    i64::try_from(self.frames_written).unwrap_or(i64::MAX) * 10_000_000 / rate;
                let dur = i64::try_from(frames).unwrap_or(0) * 10_000_000 / rate;
                sample.SetSampleTime(start)?;
                sample.SetSampleDuration(dur)?;
                self.writer.WriteSample(0, &sample)
            })()
        };
        r.map_err(|e| mf_err("write", &e))?;
        self.frames_written += frames as u64;
        Ok(())
    }

    fn pack(bytes: &mut Vec<u8>, channels: usize, planes: &[i32], n: usize) {
        bytes.clear();
        for i in 0..n {
            for ch in 0..channels {
                let q = planes[ch * LEGACY_DITHER_BLOCK + i];
                bytes.extend_from_slice(&q.to_le_bytes()[..2]);
            }
        }
    }
}

impl AudioEncoder for AacEncoder {
    fn write(&mut self, input: &AudioView<'_>) -> Result<(), AudioFileError> {
        let channels = self.channels;
        let mut blocks: Vec<(Vec<u8>, usize)> = Vec::new();
        self.quant.push(input, |planes, n| {
            let mut b = Vec::new();
            Self::pack(&mut b, channels, planes, n);
            blocks.push((b, n));
            Ok(())
        })?;
        for (b, n) in blocks {
            self.bytes = b;
            self.submit(n)?;
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), AudioFileError> {
        let channels = self.channels;
        let mut blocks: Vec<(Vec<u8>, usize)> = Vec::new();
        self.quant.finish(|planes, n| {
            let mut b = Vec::new();
            Self::pack(&mut b, channels, planes, n);
            blocks.push((b, n));
            Ok(())
        })?;
        for (b, n) in blocks {
            self.bytes = b;
            self.submit(n)?;
        }
        // SAFETY: the writer was started with `BeginWriting`.
        unsafe { self.writer.Finalize() }.map_err(|e| mf_err("finalize", &e))?;
        self.finished = true;
        // The encoder writes whole 1024-frame packets and no gapless data: the tag tells
        // decoders where the audio ends, so the file decodes to exactly the frames written.
        crate::mp4_smpb::write_padding_tag(&self.path, self.frames_written)
            .map_err(|e| AudioFileError::Io(format!("{}: {e}", self.path.display())))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::needless_range_loop
    )]
    use hyperion_core::AudioBuffer;

    use super::*;
    use crate::{Dither, Metadata, SampleEncoding};

    #[test]
    fn bitrate_mapping_is_constrained_to_what_the_encoder_offers() {
        assert_eq!(aac_bitrate_for_quality(None), 192);
        assert_eq!(aac_bitrate_for_quality(Some(0.0)), 96);
        assert_eq!(aac_bitrate_for_quality(Some(1.0)), 192);
    }

    #[test]
    fn m4a_round_trip_through_media_foundation() {
        let cfg = EncoderConfig {
            format: FileFormat::Aac,
            sample_rate: 44_100,
            channels: 2,
            encoding: SampleEncoding::Compressed,
            quality: None,
            dither: Dither::Tpdf,
            metadata: Metadata::default(),
        };
        let path = std::env::temp_dir().join(format!("hyperion_aac_{}.m4a", std::process::id()));
        let frames = 88_200;
        let mut src = AudioBuffer::new(2, frames);
        for ch in 0..2 {
            for (i, s) in src.channel_mut(ch).iter_mut().enumerate() {
                let t = i as f64 / 44_100.0;
                *s = (0.4 * (2.0 * std::f64::consts::PI * (440.0 + 110.0 * ch as f64) * t).sin())
                    as f32;
            }
        }
        let mut enc = match AacEncoder::create(&path, &cfg) {
            Ok(e) => Box::new(e),
            Err(e) => {
                eprintln!("skipping: {e}");
                return;
            }
        };
        let view = src.view();
        let mut at = 0;
        while at < frames {
            let n = 5000.min(frames - at);
            enc.write(&view.slice(at..at + n)).unwrap();
            at += n;
        }
        enc.finish().unwrap();
        let mut dec = crate::open(&path).unwrap();
        let info = dec.info().clone();
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
        let decoded = info.frames.unwrap_or(0);
        // AAC codes whole 1024-frame packets (88,200 frames: 87 packets, 888 frames of
        // padding); the gapless tag trims the padding, so the file decodes to its length.
        assert_eq!(
            crate::mp4_smpb::in_file(&path),
            Some((0, 87 * 1024 - frames as u64))
        );
        assert_eq!(
            decoded, frames as u64,
            "decoded frames for {frames} input frames"
        );
        let mut out = AudioBuffer::new(2, 4096);
        let n = dec.read(&mut out.view_mut()).unwrap();
        assert!(n > 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_temporary_name_without_the_m4a_extension_still_writes_mp4() {
        // The transcoder writes to `.<name>.part`; Media Foundation must not need `.m4a`.
        let cfg = EncoderConfig {
            format: FileFormat::Aac,
            sample_rate: 48_000,
            channels: 2,
            encoding: SampleEncoding::Compressed,
            quality: None,
            dither: Dither::Tpdf,
            metadata: Metadata::default(),
        };
        let dir = std::env::temp_dir();
        let path = dir.join(format!(".hyperion_aac_{}.m4a.part", std::process::id()));
        let mut enc = match AacEncoder::create(&path, &cfg) {
            Ok(e) => Box::new(e),
            Err(e) => {
                // Only a machine without Media Foundation may skip: the plain name fails too.
                let plain = dir.join(format!("hyperion_aac_plain_{}.m4a", std::process::id()));
                let works = AacEncoder::create(&plain, &cfg).is_ok();
                let _ = std::fs::remove_file(&plain);
                let _ = std::fs::remove_file(&path);
                assert!(!works, "the .part name failed while .m4a works: {e}");
                eprintln!("skipping: {e}");
                return;
            }
        };
        let src = AudioBuffer::new(2, 48_000);
        enc.write(&src.view()).unwrap();
        enc.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        // An MP4 file starts with its `ftyp` box.
        assert_eq!(bytes.get(4..8), Some(&b"ftyp"[..]));
    }

    #[test]
    fn rejects_unsupported_rates() {
        let mut cfg = EncoderConfig {
            format: FileFormat::Aac,
            sample_rate: 96_000,
            channels: 2,
            encoding: SampleEncoding::Compressed,
            quality: None,
            dither: Dither::None,
            metadata: Metadata::default(),
        };
        assert!(AacEncoder::create(std::env::temp_dir().join("x.m4a"), &cfg).is_err());
        cfg.sample_rate = 48_000;
        cfg.channels = 6;
        assert!(AacEncoder::create(std::env::temp_dir().join("x.m4a"), &cfg).is_err());
    }
}
