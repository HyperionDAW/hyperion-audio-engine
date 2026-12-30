//! macOS AudioToolbox decoder (feature `os-codecs`, macOS only): the fallback for what symphonia
//! cannot decode and the OS can, chiefly HE-AAC (SBR/PS), the counterpart of the Windows Media
//! Foundation fallback. It streams through `ExtAudioFile` with a 32-bit float client format at
//! the file's full output rate (for HE-AAC the highest-quality entry of the format list, not the
//! half-rate core), so length and seeks are exact frames.
//!
//! The FFI is declared here (a handful of plain C functions from AudioToolbox and
//! CoreFoundation) instead of pulling a bindings crate that would need the macOS SDK at build
//! time.

use std::ffi::c_void;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use hyperion_core::AudioViewMut;

use crate::{
    AudioDecoder, AudioFileError, AudioFileInfo, ChannelOrder, FileFormat, Metadata, SampleEncoding,
};

pub(crate) type OSStatus = i32;
type ExtAudioFileRef = *mut c_void;
type AudioFileId = *mut c_void;
type CfTypeRef = *const c_void;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StreamDescription {
    pub(crate) sample_rate: f64,
    pub(crate) format_id: u32,
    pub(crate) format_flags: u32,
    pub(crate) bytes_per_packet: u32,
    pub(crate) frames_per_packet: u32,
    pub(crate) bytes_per_frame: u32,
    pub(crate) channels_per_frame: u32,
    pub(crate) bits_per_channel: u32,
    pub(crate) reserved: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct FormatListItem {
    format: StreamDescription,
    channel_layout_tag: u32,
}

#[repr(C)]
pub(crate) struct Buffer {
    pub(crate) channels: u32,
    pub(crate) data_byte_size: u32,
    pub(crate) data: *mut c_void,
}

/// `AudioBufferList` with exactly one (interleaved) buffer.
#[repr(C)]
pub(crate) struct BufferList {
    pub(crate) count: u32,
    pub(crate) buffers: [Buffer; 1],
}

pub(crate) const fn four_cc(c: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*c)
}

const PROP_FILE_DATA_FORMAT: u32 = four_cc(b"ffmt");
const PROP_CLIENT_DATA_FORMAT: u32 = four_cc(b"cfmt");
const PROP_FILE_LENGTH_FRAMES: u32 = four_cc(b"#frm");
const PROP_AUDIO_FILE: u32 = four_cc(b"afil");
const FILE_PROP_FORMAT_LIST: u32 = four_cc(b"flst");
pub(crate) const FORMAT_LINEAR_PCM: u32 = four_cc(b"lpcm");
pub(crate) const FLAG_IS_FLOAT: u32 = 1;
pub(crate) const FLAG_IS_PACKED: u32 = 1 << 3;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn ExtAudioFileOpenURL(url: CfTypeRef, out: *mut ExtAudioFileRef) -> OSStatus;
    fn ExtAudioFileDispose(file: ExtAudioFileRef) -> OSStatus;
    fn ExtAudioFileGetProperty(
        file: ExtAudioFileRef,
        id: u32,
        size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;
    fn ExtAudioFileSetProperty(
        file: ExtAudioFileRef,
        id: u32,
        size: u32,
        data: *const c_void,
    ) -> OSStatus;
    fn ExtAudioFileRead(file: ExtAudioFileRef, frames: *mut u32, list: *mut BufferList)
    -> OSStatus;
    fn ExtAudioFileSeek(file: ExtAudioFileRef, frame: i64) -> OSStatus;
    fn AudioFileGetPropertyInfo(
        file: AudioFileId,
        id: u32,
        size: *mut u32,
        writable: *mut u32,
    ) -> OSStatus;
    fn AudioFileGetProperty(
        file: AudioFileId,
        id: u32,
        size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: CfTypeRef,
        buffer: *const u8,
        len: isize,
        is_directory: u8,
    ) -> CfTypeRef;
    fn CFRelease(cf: CfTypeRef);
}

fn status(what: &str, s: OSStatus) -> Result<(), AudioFileError> {
    if s == 0 {
        Ok(())
    } else {
        Err(AudioFileError::UnsupportedFormat(format!(
            "AudioToolbox {what}: OSStatus {s}"
        )))
    }
}

/// Frames read from AudioToolbox per call.
const CHUNK: usize = 4096;

/// Streaming `ExtAudioFile` decoder.
#[derive(Debug)]
pub struct AtDecoder {
    file: ExtAudioFileRef,
    info: AudioFileInfo,
    channels: usize,
    order: ChannelOrder,
    interleaved: Vec<f32>,
    pos: u64,
}

// SAFETY: an ExtAudioFile may be used from any thread as long as calls are not concurrent; the
// handle is owned exclusively by this value and every call goes through `&mut self` (or `Drop`).
unsafe impl Send for AtDecoder {}

impl Drop for AtDecoder {
    fn drop(&mut self) {
        // SAFETY: `file` was opened by `ExtAudioFileOpenURL` and is disposed exactly once.
        unsafe {
            let _ = ExtAudioFileDispose(self.file);
        }
    }
}

impl AtDecoder {
    /// Opens `path` with AudioToolbox. The format label is `FileFormat::Aac` (the contract has
    /// no variants for the other OS-decoded containers), as with the Windows fallback.
    ///
    /// # Errors
    /// `UnsupportedFormat` when AudioToolbox cannot open or decode the file, `Corrupt` for an
    /// unusable stream description.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, AudioFileError> {
        let bytes = path.as_ref().as_os_str().as_bytes();
        let len = isize::try_from(bytes.len())
            .map_err(|_| AudioFileError::InvalidConfig("path too long".to_owned()))?;
        let mut file: ExtAudioFileRef = std::ptr::null_mut();
        // SAFETY: the URL is created from a valid byte slice, released right after the open, and
        // `file` is written only on success.
        unsafe {
            let url =
                CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), len, 0);
            if url.is_null() {
                return Err(AudioFileError::Io(format!(
                    "{}: invalid path",
                    path.as_ref().display()
                )));
            }
            let s = ExtAudioFileOpenURL(url, &raw mut file);
            CFRelease(url);
            status("open", s)?;
        }
        // From here `Drop` disposes the handle on every error path.
        let mut dec = Self {
            file,
            info: AudioFileInfo {
                format: FileFormat::Aac,
                sample_rate: 0,
                channels: 0,
                frames: None,
                encoding: SampleEncoding::Compressed,
                metadata: Metadata::default(),
            },
            channels: 0,
            order: ChannelOrder::Wave,
            interleaved: Vec::new(),
            pos: 0,
        };
        dec.configure()?;
        Ok(dec)
    }

    fn get<T: Copy>(&self, id: u32, init: T) -> Result<T, AudioFileError> {
        let mut value = init;
        let mut size = u32::try_from(size_of::<T>()).unwrap_or(0);
        // SAFETY: `value` is a plain `repr(C)`/integer buffer of `size` bytes.
        let s = unsafe {
            ExtAudioFileGetProperty(self.file, id, &raw mut size, (&raw mut value).cast())
        };
        status("get property", s)?;
        Ok(value)
    }

    /// Highest-quality entry of the underlying file's format list (HE-AAC: the SBR output rate
    /// and the parametric-stereo channel count), if the file exposes one.
    fn best_format(&self) -> Option<StreamDescription> {
        let audio_file: AudioFileId = self.get(PROP_AUDIO_FILE, std::ptr::null_mut()).ok()?;
        if audio_file.is_null() {
            return None;
        }
        let mut size = 0u32;
        let mut writable = 0u32;
        // SAFETY: size query, then a read into a buffer of exactly that many bytes.
        unsafe {
            if AudioFileGetPropertyInfo(
                audio_file,
                FILE_PROP_FORMAT_LIST,
                &raw mut size,
                &raw mut writable,
            ) != 0
            {
                return None;
            }
            let n = usize::try_from(size).ok()? / size_of::<FormatListItem>();
            if n == 0 {
                return None;
            }
            let mut items = vec![FormatListItem::default(); n];
            if AudioFileGetProperty(
                audio_file,
                FILE_PROP_FORMAT_LIST,
                &raw mut size,
                items.as_mut_ptr().cast(),
            ) != 0
            {
                return None;
            }
            items.first().map(|i| i.format)
        }
    }

    // Rates are positive and far below 2^52; the frame scaling rounds a positive value.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    fn configure(&mut self) -> Result<(), AudioFileError> {
        let file_format = self.get(PROP_FILE_DATA_FORMAT, StreamDescription::default())?;
        let best = self.best_format().unwrap_or(file_format);
        let rate = if best.sample_rate.is_finite() && best.sample_rate >= 1.0 {
            best.sample_rate
        } else {
            file_format.sample_rate
        };
        let channels = best.channels_per_frame.max(file_format.channels_per_frame);
        if !(1.0..=1_536_000.0).contains(&rate) || channels == 0 || channels > 64 {
            return Err(AudioFileError::Corrupt(format!(
                "AudioToolbox stream: {rate} Hz, {channels} channels"
            )));
        }
        let client = StreamDescription {
            sample_rate: rate,
            format_id: FORMAT_LINEAR_PCM,
            format_flags: FLAG_IS_FLOAT | FLAG_IS_PACKED,
            bytes_per_packet: 4 * channels,
            frames_per_packet: 1,
            bytes_per_frame: 4 * channels,
            channels_per_frame: channels,
            bits_per_channel: 32,
            reserved: 0,
        };
        // SAFETY: `client` is a valid stream description of the size passed.
        let s = unsafe {
            ExtAudioFileSetProperty(
                self.file,
                PROP_CLIENT_DATA_FORMAT,
                u32::try_from(size_of::<StreamDescription>()).unwrap_or(0),
                (&raw const client).cast(),
            )
        };
        status("set client format", s)?;
        // The length is counted in the file's data format; scale it to the client rate.
        let file_frames = self.get(PROP_FILE_LENGTH_FRAMES, 0i64)?;
        let frames = u64::try_from(file_frames).ok().map(|f| {
            if file_format.sample_rate >= 1.0 && (file_format.sample_rate - rate).abs() > 0.5 {
                (f as f64 * rate / file_format.sample_rate).round() as u64
            } else {
                f
            }
        });
        // No client channel layout is set, so AAC keeps its own order.
        let aac = [b"aac ", b"aach", b"aacp"].map(four_cc);
        if aac.contains(&file_format.format_id) {
            self.order = ChannelOrder::Mpeg;
        }
        self.channels = usize::try_from(channels).unwrap_or(1);
        self.interleaved = vec![0.0; CHUNK * self.channels];
        self.info.sample_rate = rate.round() as u32;
        self.info.channels = u16::try_from(channels).unwrap_or(u16::MAX);
        self.info.frames = frames;
        Ok(())
    }
}

impl AudioDecoder for AtDecoder {
    fn info(&self) -> &AudioFileInfo {
        &self.info
    }

    fn channel_order(&self) -> ChannelOrder {
        self.order
    }

    fn seek(&mut self, frame: u64) -> Result<(), AudioFileError> {
        if self.info.frames.is_some_and(|t| frame > t) {
            return Err(AudioFileError::SeekOutOfRange(frame));
        }
        let at = i64::try_from(frame).map_err(|_| AudioFileError::SeekOutOfRange(frame))?;
        // SAFETY: plain call on the owned handle.
        status("seek", unsafe { ExtAudioFileSeek(self.file, at) })?;
        self.pos = frame;
        Ok(())
    }

    fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError> {
        let want = out.frames();
        let ch = self.channels;
        let mut done = 0usize;
        while done < want {
            let ask = (want - done).min(CHUNK);
            let mut frames = u32::try_from(ask).unwrap_or(0);
            let mut list = BufferList {
                count: 1,
                buffers: [Buffer {
                    channels: u32::try_from(ch).unwrap_or(1),
                    data_byte_size: u32::try_from(ask * ch * 4).unwrap_or(0),
                    data: self.interleaved.as_mut_ptr().cast(),
                }],
            };
            // SAFETY: the buffer list points at `interleaved`, which holds at least
            // `ask * ch` floats; AudioToolbox writes at most `data_byte_size` bytes.
            let s = unsafe { ExtAudioFileRead(self.file, &raw mut frames, &raw mut list) };
            if s != 0 {
                return Err(AudioFileError::Corrupt(format!(
                    "AudioToolbox read: OSStatus {s}"
                )));
            }
            let n = usize::try_from(frames).unwrap_or(0).min(ask);
            if n == 0 {
                break;
            }
            for c in 0..out.num_channels() {
                let dst = &mut out.channel_mut(c)[done..done + n];
                if c < ch {
                    for (i, d) in dst.iter_mut().enumerate() {
                        *d = self.interleaved[i * ch + c];
                    }
                } else {
                    dst.fill(0.0);
                }
            }
            done += n;
        }
        self.pos += done as u64;
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::cast_precision_loss)]

    use hyperion_core::AudioBuffer;

    use super::*;
    use crate::{Dither, EncoderConfig, EncoderOptions};

    #[test]
    fn decodes_a_wav_through_audiotoolbox_with_exact_length_and_seek() {
        let path = std::env::temp_dir().join(format!("hyperion_atdec_{}.wav", std::process::id()));
        let cfg = EncoderConfig {
            format: FileFormat::Wav,
            sample_rate: 44_100,
            channels: 2,
            encoding: SampleEncoding::Float { bits: 32 },
            quality: None,
            dither: Dither::None,
            metadata: Metadata::default(),
        };
        let mut src = AudioBuffer::new(2, 30_000);
        for ch in 0..2 {
            for (i, s) in src.channel_mut(ch).iter_mut().enumerate() {
                *s = ((i * (ch + 1)) % 1000) as f32 / 1000.0 - 0.5;
            }
        }
        let mut enc = crate::create_encoder(&path, &cfg, &EncoderOptions::default()).unwrap();
        enc.write(&src.view()).unwrap();
        enc.finish().unwrap();
        let mut dec = AtDecoder::open(&path).unwrap();
        assert_eq!(dec.info().sample_rate, 44_100);
        assert_eq!(dec.info().channels, 2);
        assert_eq!(dec.info().frames, Some(30_000));
        let mut buf = AudioBuffer::new(2, 30_000);
        let mut got = 0;
        while got < 30_000 {
            let mut v = buf.view_mut();
            let mut part = v.slice_mut(got..30_000);
            let n = dec.read(&mut part).unwrap();
            assert!(n > 0);
            got += n;
        }
        assert_eq!(buf.channel(1), src.channel(1));
        dec.seek(12_345).unwrap();
        let mut one = AudioBuffer::new(2, 10);
        assert_eq!(dec.read(&mut one.view_mut()).unwrap(), 10);
        assert_eq!(one.channel(0), &src.channel(0)[12_345..12_355]);
        assert!(dec.seek(30_001).is_err());
        assert!(AtDecoder::open(path.with_extension("missing")).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
