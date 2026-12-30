//! One entry point for every writer: [`create_encoder`] picks the encoder from the configured
//! format, so offline renders and exports do not need to know the individual writer types.

use std::path::Path;

use crate::{
    AiffEncoder, AudioEncoder, AudioFileError, EncoderConfig, FileFormat, FlacEncoder, Mp3Encoder,
    Mp3Options, WavEncoder,
};

/// Options that do not fit [`EncoderConfig`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EncoderOptions {
    /// LAME back end and VBR setting for MP3 output. MP3 export fails with `UnsupportedFormat`
    /// when this is `None`: LAME is never bundled in the binary (LGPL), the app supplies it.
    pub mp3: Option<Mp3Options>,
}

/// Creates the writer for `cfg.format`, writing to `path`.
///
/// Formats behind cargo features (`opus`, `vorbis`) report `UnsupportedFormat` when the feature
/// is off; AAC/M4A is written by the OS codec (Windows Media Foundation, feature `aac-mf`).
///
/// # Errors
/// `InvalidConfig` for settings the format cannot express, `UnsupportedFormat` for formats that
/// are unavailable in this build, `Io` for file errors.
pub fn create_encoder(
    path: impl AsRef<Path>,
    cfg: &EncoderConfig,
    opts: &EncoderOptions,
) -> Result<Box<dyn AudioEncoder>, AudioFileError> {
    hyperion_rt::no_alloc::note_blocking_call();
    let path = path.as_ref();
    match cfg.format {
        FileFormat::Wav | FileFormat::Rf64 => Ok(Box::new(WavEncoder::create(path, cfg)?)),
        FileFormat::Aiff => Ok(Box::new(AiffEncoder::create(path, cfg)?)),
        FileFormat::Flac => Ok(Box::new(FlacEncoder::create(path, cfg)?)),
        FileFormat::Mp3 => match &opts.mp3 {
            Some(mp3) => Ok(Box::new(Mp3Encoder::create(path, cfg, mp3)?)),
            None => Err(AudioFileError::UnsupportedFormat(
                "MP3 export needs EncoderOptions::mp3 (a LAME library or executable)".to_owned(),
            )),
        },
        #[cfg(feature = "vorbis")]
        FileFormat::OggVorbis => Ok(Box::new(crate::VorbisFileEncoder::create(path, cfg)?)),
        #[cfg(not(feature = "vorbis"))]
        FileFormat::OggVorbis => Err(AudioFileError::UnsupportedFormat(
            "Ogg Vorbis export needs the `vorbis` feature".to_owned(),
        )),
        #[cfg(feature = "opus")]
        FileFormat::Opus => Ok(Box::new(crate::OpusEncoder::create(path, cfg)?)),
        #[cfg(not(feature = "opus"))]
        FileFormat::Opus => Err(AudioFileError::UnsupportedFormat(
            "Opus export needs the `opus` feature".to_owned(),
        )),
        #[cfg(all(windows, feature = "aac-mf"))]
        FileFormat::Aac => Ok(Box::new(crate::AacEncoder::create(path, cfg)?)),
        #[cfg(not(all(windows, feature = "aac-mf")))]
        FileFormat::Aac => Err(AudioFileError::UnsupportedFormat(
            "AAC export needs Windows and the `aac-mf` feature".to_owned(),
        )),
        FileFormat::W64 => Err(AudioFileError::UnsupportedFormat(format!(
            "writing {:?} is not supported",
            cfg.format
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Dither, Metadata, SampleEncoding};

    fn cfg(format: FileFormat) -> EncoderConfig {
        EncoderConfig {
            format,
            sample_rate: 48_000,
            channels: 2,
            encoding: SampleEncoding::Int { bits: 16 },
            quality: None,
            dither: Dither::Tpdf,
            metadata: Metadata::default(),
        }
    }

    #[test]
    fn dispatch_writes_readable_files_for_pcm_formats() {
        let dir = std::env::temp_dir().join(format!("hyperion_enc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sig = hyperion_core::AudioBuffer::new(2, 5000);
        for (fmt, name) in [
            (FileFormat::Wav, "a.wav"),
            (FileFormat::Rf64, "b.wav"),
            (FileFormat::Aiff, "c.aiff"),
            (FileFormat::Flac, "d.flac"),
        ] {
            let p = dir.join(name);
            let mut enc = create_encoder(&p, &cfg(fmt), &EncoderOptions::default()).unwrap();
            enc.write(&sig.view()).unwrap();
            enc.finish().unwrap();
            let dec = crate::open(&p).unwrap();
            assert_eq!(dec.info().frames, Some(5000), "{fmt:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_formats_are_reported() {
        let p = std::env::temp_dir().join("hyperion_enc_none.bin");
        for fmt in [FileFormat::W64, FileFormat::Mp3] {
            let r = create_encoder(&p, &cfg(fmt), &EncoderOptions::default());
            assert!(
                matches!(r, Err(AudioFileError::UnsupportedFormat(_))),
                "{fmt:?}"
            );
        }
    }

    /// Settings a format cannot express are refused before the output is opened, so the file the
    /// user already has there keeps its content.
    #[test]
    fn invalid_settings_leave_an_existing_file_alone() {
        let dir = std::env::temp_dir().join(format!("hyperion_enc_bad_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.bin");
        let bits = |format, bits| EncoderConfig {
            encoding: SampleEncoding::Int { bits },
            ..cfg(format)
        };
        let float = |format| EncoderConfig {
            encoding: SampleEncoding::Float { bits: 32 },
            ..cfg(format)
        };
        let channels = |format, channels| EncoderConfig {
            channels,
            ..cfg(format)
        };
        let rate = |format, sample_rate| EncoderConfig {
            sample_rate,
            ..cfg(format)
        };
        #[allow(unused_mut)]
        let mut bad = vec![
            bits(FileFormat::Wav, 12),
            channels(FileFormat::Wav, 0),
            bits(FileFormat::Rf64, 8),
            float(FileFormat::Aiff),
            rate(FileFormat::Aiff, 0),
            bits(FileFormat::Flac, 32),
            channels(FileFormat::Flac, 9),
            channels(FileFormat::Mp3, 6),
            rate(FileFormat::Mp3, 96_000),
        ];
        #[cfg(feature = "opus")]
        bad.extend([
            rate(FileFormat::Opus, 44_100),
            channels(FileFormat::Opus, 6),
        ]);
        #[cfg(feature = "vorbis")]
        bad.extend([
            rate(FileFormat::OggVorbis, 0),
            channels(FileFormat::OggVorbis, 0),
        ]);
        #[cfg(all(windows, feature = "aac-mf"))]
        bad.extend([rate(FileFormat::Aac, 12_345), channels(FileFormat::Aac, 0)]);
        let opts = EncoderOptions {
            mp3: Some(Mp3Options {
                backend: crate::Mp3Backend::Process("no-such-lame".into()),
                vbr_quality: None,
            }),
        };
        for c in bad {
            std::fs::write(&path, b"previous export").unwrap();
            let r = create_encoder(&path, &c, &opts);
            assert!(matches!(r, Err(AudioFileError::InvalidConfig(_))), "{c:?}");
            assert_eq!(std::fs::read(&path).unwrap(), b"previous export", "{c:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
