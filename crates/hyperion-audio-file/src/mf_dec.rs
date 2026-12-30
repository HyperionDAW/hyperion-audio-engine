//! Windows Media Foundation decoder (feature `aac-mf`, Windows only): the fallback for what
//! symphonia cannot decode and the legacy app opened through Media Foundation — HE-AAC (SBR/PS),
//! WMA, WebM/Matroska audio. Like the legacy reader it decodes the whole file into memory (so the
//! length and seeking are exact) and needs a real file path.

use std::path::Path;

use hyperion_core::AudioViewMut;
use windows::Win32::Media::MediaFoundation::{
    IMFSample, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MFAudioFormat_Float,
    MFMediaType_Audio, MFSTARTUP_FULL,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HSTRING;

use crate::media_foundation::{Session, create_media_type, create_source_reader};
use crate::{AudioDecoder, AudioFileError, AudioFileInfo, FileFormat, Metadata, SampleEncoding};

fn mf_err(what: &str, e: &windows::core::Error) -> AudioFileError {
    AudioFileError::UnsupportedFormat(format!("Media Foundation {what}: {e}"))
}

/// Fully decoded Media Foundation stream served from memory.
#[derive(Debug)]
pub struct MfDecoder {
    info: AudioFileInfo,
    planes: Vec<Vec<f32>>,
    pos: usize,
}

impl MfDecoder {
    /// Decodes `path` with the Media Foundation source reader.
    ///
    /// # Errors
    /// `UnsupportedFormat` when Media Foundation has no decoder for the file, `Corrupt` if the
    /// stream changes format or is empty.
    pub fn open(path: impl AsRef<Path>, format: FileFormat) -> Result<Self, AudioFileError> {
        // SAFETY: plain COM initialisation; a failing `CoInitializeEx` (thread already in another
        // apartment mode) is harmless.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let _session = Session::start(MFSTARTUP_FULL).map_err(|e| mf_err("startup", &e))?;
        Self::decode(path.as_ref(), format)
    }

    fn decode(path: &Path, format: FileFormat) -> Result<Self, AudioFileError> {
        let stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        // SAFETY: all interfaces below are created and used within this function; media-type
        // attributes use documented keys and value types; sample buffers are locked only for the
        // copy and unlocked right after.
        unsafe {
            let reader = create_source_reader(&HSTRING::from(&*path.to_string_lossy()), None)
                .map_err(|e| mf_err("open", &e))?;
            let want = create_media_type().map_err(|e| mf_err("media type", &e))?;
            want.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| mf_err("media type", &e))?;
            want.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)
                .map_err(|e| mf_err("media type", &e))?;
            want.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)
                .map_err(|e| mf_err("media type", &e))?;
            reader
                .SetCurrentMediaType(stream, None, &want)
                .map_err(|e| mf_err("float output", &e))?;
            let actual = reader
                .GetCurrentMediaType(stream)
                .map_err(|e| mf_err("format", &e))?;
            let channels = actual.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0) as usize;
            let rate = actual
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .unwrap_or(0);
            if channels == 0 || rate == 0 {
                return Err(AudioFileError::Corrupt(
                    "the audio stream has no usable format".to_owned(),
                ));
            }
            let mut planes: Vec<Vec<f32>> = vec![Vec::new(); channels];
            loop {
                let mut flags = 0u32;
                let mut sample: Option<IMFSample> = None;
                reader
                    .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .map_err(|e| mf_err("read", &e))?;
                if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    break;
                }
                let Some(sample) = sample else { continue };
                let Ok(buffer) = sample.ConvertToContiguousBuffer() else {
                    continue;
                };
                let mut data = std::ptr::null_mut::<u8>();
                let mut len = 0u32;
                if buffer.Lock(&mut data, None, Some(&mut len)).is_ok() {
                    let floats = std::slice::from_raw_parts(
                        data.cast::<f32>(),
                        len as usize / std::mem::size_of::<f32>(),
                    );
                    for frame in floats.chunks_exact(channels) {
                        for (ch, v) in frame.iter().enumerate() {
                            planes[ch].push(*v);
                        }
                    }
                    let _ = buffer.Unlock();
                }
            }
            // Media Foundation ignores the container's gapless data: drop the encoder delay and end
            // padding (iTunSMPB / edit list) like the legacy reader did, so loops start on the beat.
            if crate::sym::is_mp4_family(path)
                && let Some(gapless) = crate::sym::mp4_gapless(path)
            {
                // Counted at the AAC core rate; HE-AAC decodes at twice that.
                let (first, frames) = gapless.source_span(planes[0].len() as u64, rate);
                let d = usize::try_from(first).unwrap_or(0);
                let end = usize::try_from(first + frames).unwrap_or(usize::MAX);
                for p in &mut planes {
                    p.truncate(end);
                    p.drain(..d);
                }
            }
            let frames = planes[0].len();
            if frames == 0 {
                return Err(AudioFileError::Corrupt(
                    "the audio stream is empty".to_owned(),
                ));
            }
            Ok(Self {
                info: AudioFileInfo {
                    format,
                    sample_rate: rate,
                    channels: u16::try_from(channels).unwrap_or(2),
                    frames: Some(frames as u64),
                    encoding: SampleEncoding::Compressed,
                    metadata: Metadata::default(),
                },
                planes,
                pos: 0,
            })
        }
    }
}

impl AudioDecoder for MfDecoder {
    fn info(&self) -> &AudioFileInfo {
        &self.info
    }

    fn seek(&mut self, frame: u64) -> Result<(), AudioFileError> {
        let total = self.planes[0].len();
        match usize::try_from(frame) {
            Ok(f) if f <= total => {
                self.pos = f;
                Ok(())
            }
            _ => Err(AudioFileError::SeekOutOfRange(frame)),
        }
    }

    fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError> {
        let n = out.frames().min(self.planes[0].len() - self.pos);
        for ch in 0..out.num_channels() {
            let dst = &mut out.channel_mut(ch)[..n];
            match self.planes.get(ch) {
                Some(p) => dst.copy_from_slice(&p[self.pos..self.pos + n]),
                None => dst.fill(0.0),
            }
        }
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use hyperion_core::AudioBuffer;

    use super::*;
    use crate::{AacEncoder, AudioEncoder, Dither, EncoderConfig};

    #[test]
    fn decodes_what_the_mf_encoder_wrote() {
        let cfg = EncoderConfig {
            format: FileFormat::Aac,
            sample_rate: 48_000,
            channels: 2,
            encoding: SampleEncoding::Compressed,
            quality: None,
            dither: Dither::Tpdf,
            metadata: Metadata::default(),
        };
        let path = std::env::temp_dir().join(format!("hyperion_mfdec_{}.m4a", std::process::id()));
        let Ok(enc) = AacEncoder::create(&path, &cfg) else {
            return; // Media Foundation AAC unavailable on this machine
        };
        let mut enc: Box<dyn AudioEncoder> = Box::new(enc);
        let mut src = AudioBuffer::new(2, 48_000);
        for ch in 0..2 {
            for (i, s) in src.channel_mut(ch).iter_mut().enumerate() {
                *s = 0.3 * (i as f32 * 0.05).sin();
            }
        }
        enc.write(&src.view()).unwrap();
        enc.finish().unwrap();
        let mut dec = MfDecoder::open(&path, FileFormat::Aac).unwrap();
        assert_eq!(dec.info().sample_rate, 48_000);
        assert_eq!(dec.info().channels, 2);
        let frames = dec.info().frames.unwrap();
        assert!((48_000..48_000 + 8_192).contains(&frames), "{frames}");
        // Gapless trim: close to what symphonia reports for the same file.
        let sym = crate::open_reader(std::fs::File::open(&path).unwrap(), Some("m4a")).unwrap();
        if let Some(n) = sym.info().frames {
            assert!(frames.abs_diff(n) <= 1_024, "mf {frames} vs symphonia {n}");
        }
        let mut buf = AudioBuffer::new(2, 4096);
        dec.seek(10_000).unwrap();
        assert_eq!(dec.read(&mut buf.view_mut()).unwrap(), 4096);
        assert!(dec.seek(frames + 1).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
