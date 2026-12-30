//! AAC-LC packets through the macOS `AudioConverter` (AudioToolbox): one packet in, its 1024
//! frames out, no `AudioFile` container code. The converter pulls its input, so each packet is
//! handed over by a callback that then reports "no more data for now", which `AudioConverter`
//! documents as the way to pause a stream without ending it.

use std::ffi::c_void;

use super::{LcTrack, PACKET_FRAMES};
use crate::AudioFileError;
use crate::at_dec::{
    Buffer, BufferList, FLAG_IS_FLOAT, FLAG_IS_PACKED, FORMAT_LINEAR_PCM, OSStatus,
    StreamDescription, four_cc,
};

type AudioConverterRef = *mut c_void;

/// [`PACKET_FRAMES`] as AudioToolbox counts.
const PACKET_FRAMES_U32: u32 = 1024;
const _: () = assert!(PACKET_FRAMES_U32 as usize == PACKET_FRAMES);

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct PacketDescription {
    start_offset: i64,
    variable_frames_in_packet: u32,
    data_byte_size: u32,
}

type InputProc = unsafe extern "C" fn(
    AudioConverterRef,
    *mut u32,
    *mut BufferList,
    *mut *mut PacketDescription,
    *mut c_void,
) -> OSStatus;

const FORMAT_MPEG4_AAC: u32 = four_cc(b"aac ");
const PROP_DECOMPRESSION_COOKIE: u32 = four_cc(b"dmgc");

/// What [`next_packet`] answers when the packet is used up; any non-zero value of ours will do.
const NO_MORE_FOR_NOW: OSStatus = 0x6E6F_6E65; // "none"

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioConverterNew(
        source: *const StreamDescription,
        destination: *const StreamDescription,
        out: *mut AudioConverterRef,
    ) -> OSStatus;
    fn AudioConverterDispose(converter: AudioConverterRef) -> OSStatus;
    fn AudioConverterReset(converter: AudioConverterRef) -> OSStatus;
    fn AudioConverterSetProperty(
        converter: AudioConverterRef,
        id: u32,
        size: u32,
        data: *const c_void,
    ) -> OSStatus;
    fn AudioConverterFillComplexBuffer(
        converter: AudioConverterRef,
        input: InputProc,
        user: *mut c_void,
        frames: *mut u32,
        out: *mut BufferList,
        descriptions: *mut PacketDescription,
    ) -> OSStatus;
}

/// The packet on its way into the converter. It stays untouched until the converter asks for the
/// next one, as `AudioConverter` requires.
#[derive(Debug, Default)]
struct Feed {
    data: Vec<u8>,
    description: PacketDescription,
    channels: u32,
    pending: bool,
}

/// Hands [`Feed::data`] over once, then answers [`NO_MORE_FOR_NOW`].
unsafe extern "C" fn next_packet(
    _converter: AudioConverterRef,
    packets: *mut u32,
    list: *mut BufferList,
    descriptions: *mut *mut PacketDescription,
    user: *mut c_void,
) -> OSStatus {
    // SAFETY: `user` is the `Feed` passed by `Decoder::decode`, borrowed by nothing else during
    // the call; the other pointers are the converter's own, valid for the callback
    // (`descriptions` may be null).
    unsafe {
        let feed = &mut *user.cast::<Feed>();
        if !std::mem::take(&mut feed.pending) {
            *packets = 0;
            return NO_MORE_FOR_NOW;
        }
        *packets = 1;
        (*list).count = 1;
        (*list).buffers[0] = Buffer {
            channels: feed.channels,
            data_byte_size: feed.description.data_byte_size,
            data: feed.data.as_mut_ptr().cast(),
        };
        if !descriptions.is_null() {
            *descriptions = &raw mut feed.description;
        }
    }
    0
}

/// The `esds` descriptor (ISO/IEC 14496-1) AudioToolbox takes as the setup data of an AAC stream:
/// an elementary stream descriptor around a decoder configuration around the AudioSpecificConfig.
fn setup_cookie(config: &[u8]) -> Option<Vec<u8>> {
    // Every length here fits one byte (seven bits).
    let descriptor = |tag: u8, body: &[u8]| -> Option<Vec<u8>> {
        let len = u8::try_from(body.len()).ok().filter(|&n| n < 0x80)?;
        let mut out = vec![tag, len];
        out.extend_from_slice(body);
        Some(out)
    };
    // MPEG-4 audio, an audio stream, buffer size and bit rates left at zero.
    let mut decoder = vec![0x40, 0x15];
    decoder.extend_from_slice(&[0; 11]);
    decoder.extend(descriptor(0x05, config)?);
    // Stream id and flags at zero; the predefined "MP4 file" sync layer.
    let mut stream = vec![0; 3];
    stream.extend(descriptor(0x04, &decoder)?);
    stream.extend(descriptor(0x06, &[0x02])?);
    descriptor(0x03, &stream)
}

fn size_u32<T>() -> u32 {
    u32::try_from(size_of::<T>()).unwrap_or(0)
}

/// The system decoder for one AAC-LC track.
#[derive(Debug)]
pub(crate) struct Decoder {
    converter: AudioConverterRef,
    /// Boxed: the converter keeps pointers into it between calls.
    feed: Box<Feed>,
    interleaved: Vec<f32>,
    channels: u32,
}

// SAFETY: an AudioConverter may be used from any thread as long as calls are not concurrent; the
// handle is owned by this value and every call goes through `&mut self` or `Drop`.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by `AudioConverterNew`, disposed exactly once.
        unsafe {
            let _ = AudioConverterDispose(self.converter);
        }
    }
}

impl Decoder {
    /// # Errors
    /// `UnsupportedFormat` when AudioToolbox does not take the track.
    pub(crate) fn new(track: &LcTrack) -> Result<Self, AudioFileError> {
        let unsupported = |what: &str, status: OSStatus| {
            AudioFileError::UnsupportedFormat(format!(
                "AudioToolbox AAC decoder, {what}: OSStatus {status}"
            ))
        };
        let source = StreamDescription {
            sample_rate: f64::from(track.rate),
            format_id: FORMAT_MPEG4_AAC,
            frames_per_packet: PACKET_FRAMES_U32,
            channels_per_frame: track.channels,
            ..StreamDescription::default()
        };
        let frame_bytes = 4 * track.channels;
        let destination = StreamDescription {
            sample_rate: f64::from(track.rate),
            format_id: FORMAT_LINEAR_PCM,
            format_flags: FLAG_IS_FLOAT | FLAG_IS_PACKED,
            bytes_per_packet: frame_bytes,
            frames_per_packet: 1,
            bytes_per_frame: frame_bytes,
            channels_per_frame: track.channels,
            bits_per_channel: 32,
            reserved: 0,
        };
        let mut converter: AudioConverterRef = std::ptr::null_mut();
        // SAFETY: two valid descriptions; `converter` is written only on success.
        let status = unsafe {
            AudioConverterNew(
                &raw const source,
                &raw const destination,
                &raw mut converter,
            )
        };
        if status != 0 || converter.is_null() {
            return Err(unsupported("setup", status));
        }
        // From here `Drop` disposes the converter on every error path.
        let decoder = Self {
            converter,
            feed: Box::new(Feed {
                channels: track.channels,
                ..Feed::default()
            }),
            interleaved: vec![0.0; PACKET_FRAMES * track.channels as usize],
            channels: track.channels,
        };
        let cookie = setup_cookie(&track.config).ok_or_else(|| unsupported("setup data", 0))?;
        // SAFETY: the cookie lives across the call and has the length passed.
        let status = unsafe {
            AudioConverterSetProperty(
                converter,
                PROP_DECOMPRESSION_COOKIE,
                u32::try_from(cookie.len()).unwrap_or(0),
                cookie.as_ptr().cast(),
            )
        };
        if status != 0 {
            return Err(unsupported("setup data", status));
        }
        Ok(decoder)
    }

    /// Forgets the previous packets (before decoding from another place).
    pub(crate) fn reset(&mut self) -> Result<(), AudioFileError> {
        self.feed.pending = false;
        // SAFETY: plain call on the owned converter.
        match unsafe { AudioConverterReset(self.converter) } {
            0 => Ok(()),
            status => Err(AudioFileError::Corrupt(format!(
                "AudioToolbox AAC decoder, reset: OSStatus {status}"
            ))),
        }
    }

    /// Decodes one packet into `planes` (one per channel, resized to the frames returned).
    ///
    /// # Errors
    /// `Corrupt` for a packet the decoder refuses; the next packet can still decode.
    pub(crate) fn decode(
        &mut self,
        packet: &[u8],
        planes: &mut [Vec<f32>],
    ) -> Result<usize, AudioFileError> {
        for plane in planes.iter_mut() {
            plane.clear();
        }
        self.feed.data.clear();
        self.feed.data.extend_from_slice(packet);
        self.feed.description = PacketDescription {
            start_offset: 0,
            variable_frames_in_packet: 0,
            data_byte_size: u32::try_from(packet.len()).unwrap_or(0),
        };
        self.feed.pending = true;
        let channels = self.channels as usize;
        loop {
            let mut frames = PACKET_FRAMES_U32;
            let mut list = BufferList {
                count: 1,
                buffers: [Buffer {
                    channels: self.channels,
                    data_byte_size: frames * self.channels * size_u32::<f32>(),
                    data: self.interleaved.as_mut_ptr().cast(),
                }],
            };
            // SAFETY: `next_packet` gets the boxed feed, which outlives the call; `list` points at
            // `interleaved`, which holds `frames` frames of `channels` floats.
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    next_packet,
                    (&raw mut *self.feed).cast(),
                    &raw mut frames,
                    &raw mut list,
                    std::ptr::null_mut(),
                )
            };
            let got = (frames as usize).min(PACKET_FRAMES);
            for (ch, plane) in planes.iter_mut().enumerate() {
                plane.extend(
                    self.interleaved[..got * channels]
                        .iter()
                        .skip(ch)
                        .step_by(channels),
                );
            }
            match status {
                NO_MORE_FOR_NOW => break,
                0 if got == 0 => break,
                0 => {}
                status => {
                    self.feed.pending = false;
                    return Err(AudioFileError::Corrupt(format!(
                        "AudioToolbox AAC decoder: OSStatus {status}"
                    )));
                }
            }
        }
        Ok(planes.first().map_or(0, Vec::len))
    }

    /// The frames still held at the end of the stream: none, every packet gives its own.
    #[expect(clippy::unused_self, clippy::unnecessary_wraps, reason = "as in `mf`")]
    pub(crate) fn finish(&mut self, planes: &mut [Vec<f32>]) -> Result<usize, AudioFileError> {
        for plane in planes.iter_mut() {
            plane.clear();
        }
        Ok(0)
    }
}
