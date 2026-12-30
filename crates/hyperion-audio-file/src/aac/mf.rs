//! AAC-LC packets through the Media Foundation AAC decoder (`CMSAACDecMFT`), used directly as a
//! transform: one packet in, the 1024 frames of the packet before out, no source reader and no
//! container code. The decoder ships with Windows, except the N editions without the Media Feature
//! Pack. It takes 8 to 48 kHz, but up to 24 kHz it only offers twice the rate (it expects SBR), so
//! those files go to FFmpeg.

use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{
    CMSAACDecMFT, IMFMediaBuffer, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA,
    MFAudioFormat_AAC, MFAudioFormat_Float, MFMediaType_Audio, MFSTARTUP_LITE,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};

use super::{LcTrack, PACKET_FRAMES};
use crate::AudioFileError;
use crate::media_foundation::{Session, create_media_type, create_memory_buffer, create_sample};
use crate::sym::Bits;

/// A silent AAC-LC packet with the sine window shape, to go ahead of the first packet `next`.
///
/// The first half of a packet is windowed with the shape of the packet before it. Before the first
/// packet of a stream the built-in decoder and FFmpeg assume the sine shape, but Media Foundation
/// takes the first packet's own. Where that is the other shape (Media Foundation's encoder starts
/// so, and files cut out of a longer one do) the first packet would fade in differently.
/// The silent packet has to end the way `next` starts, with a long or a short window: Media
/// Foundation does not follow the shape across a pair that does not fit.
fn silence_before(next: &[u8], channels: usize) -> &'static [u8] {
    // Channel elements with gain 0 and no bands, then the end mark. For two channels: both long,
    // the left one short, both short.
    match (channels, starts_short(next)) {
        (1, [false, _]) => &[0, 0, 0, 0x07],
        (1, [true, _]) => &[0, 0, 0x80, 0, 0x70],
        (_, [false, _]) => &[0x20, 0, 0, 0, 0, 0, 0x0E],
        (_, [true, false]) => &[0x20, 0, 0x40, 0, 0, 0, 0, 0xE0],
        (_, [true, true]) => &[0x20, 0, 0x40, 0, 0, 0x10, 0, 0x0E],
    }
}

/// Whether the packet starts with a short window, left and right. What cannot be told without
/// decoding the packet (a right channel with windows of its own) reads as long, which leaves
/// Media Foundation's own start.
fn starts_short(packet: &[u8]) -> [bool; 2] {
    first_windows(packet).unwrap_or_default()
}

fn first_windows(packet: &[u8]) -> Option<[bool; 2]> {
    const EIGHT_SHORT: u32 = 2; // and 3, a long window that starts short
    let mut b = Bits::new(packet);
    // Fill elements (an encoder's name, padding) may come first.
    loop {
        match b.take(3)? {
            // One channel: tag, gain, a reserved bit, the window sequence.
            0 => {
                b.take(4 + 8 + 1)?;
                return Some([b.take(2)? >= EIGHT_SHORT, false]);
            }
            // Two channels: tag, then one window sequence for both or one in each.
            1 => {
                b.take(4)?;
                let common = b.take(1)? == 1;
                b.take(if common { 1 } else { 8 + 1 })?;
                let short = b.take(2)? >= EIGHT_SHORT;
                return Some([short, short && common]);
            }
            6 => {
                let mut bytes = b.take(4)?;
                if bytes == 15 {
                    bytes += b.take(8)?.saturating_sub(1);
                }
                b.take(8 * bytes as usize)?;
            }
            _ => return None,
        }
    }
}

fn unsupported(what: &str, e: &windows::core::Error) -> AudioFileError {
    AudioFileError::UnsupportedFormat(format!("Media Foundation AAC decoder, {what}: {e}"))
}

fn corrupt(e: &windows::core::Error) -> AudioFileError {
    AudioFileError::Corrupt(format!("Media Foundation AAC decoder: {e}"))
}

/// Keeps the process in a multithreaded apartment, so the decoder can be used from any thread
/// (the disk thread opens files, prefetch workers read them) without a `CoInitializeEx` in each.
fn join_mta() -> Result<(), AudioFileError> {
    static MTA: OnceLock<Result<(), AudioFileError>> = OnceLock::new();
    MTA.get_or_init(|| {
        // SAFETY: no preconditions; the usage count is kept for the life of the process.
        unsafe { CoIncrementMTAUsage() }
            .map(|_cookie| ())
            .map_err(|e| unsupported("COM", &e))
    })
    .clone()
}

/// The system decoder for one AAC-LC track.
pub(crate) struct Decoder {
    transform: IMFTransform,
    /// The output sample and its buffer, reused for every packet.
    sample: IMFSample,
    buffer: IMFMediaBuffer,
    channels: usize,
    /// A packet went in since the start or the last reset.
    started: bool,
    /// Dropped last: Media Foundation stays up while the objects above live.
    _session: Session,
}

// SAFETY: the decoder's class is registered for both apartment kinds and holds no thread state;
// the value owns the only references and every call goes through `&mut self` or `Drop`.
unsafe impl Send for Decoder {}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

impl Decoder {
    /// # Errors
    /// `UnsupportedFormat` when Windows has no AAC decoder or it does not take the track.
    pub(crate) fn new(track: &LcTrack) -> Result<Self, AudioFileError> {
        join_mta()?;
        let session = Session::start(MFSTARTUP_LITE).map_err(|e| unsupported("startup", &e))?;
        Self::with_session(track, session).map_err(|e| unsupported("setup", &e))
    }

    fn with_session(track: &LcTrack, session: Session) -> windows::core::Result<Self> {
        // The fields of HEAACWAVEINFO after its WAVEFORMATEX, all zero (raw packets, no profile
        // given), then the AudioSpecificConfig.
        let mut user_data = vec![0u8; 12];
        user_data.extend_from_slice(&track.config);
        // SAFETY: COM calls on interfaces created here; attributes use their documented keys and
        // value types; every pointer passed lives across its call.
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CMSAACDecMFT, None, CLSCTX_INPROC_SERVER)?;
            let input = create_media_type()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, track.rate)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, track.channels)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            input.SetBlob(&MF_MT_USER_DATA, &user_data)?;
            transform.SetInputType(0, &input, 0)?;

            // The 32-bit float output at the track's own rate and channel count.
            let mut index = 0;
            loop {
                let output = transform.GetOutputAvailableType(0, index)?;
                if output.GetGUID(&MF_MT_SUBTYPE)? == MFAudioFormat_Float
                    && output.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)? == track.rate
                    && output.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)? == track.channels
                {
                    transform.SetOutputType(0, &output, 0)?;
                    break;
                }
                index += 1;
            }
            let channels = track.channels as usize;
            let packet_bytes =
                u32::try_from(PACKET_FRAMES * channels * size_of::<f32>()).unwrap_or(u32::MAX);
            let size = transform.GetOutputStreamInfo(0)?.cbSize.max(packet_bytes);
            let buffer = create_memory_buffer(size)?;
            let sample = create_sample()?;
            sample.AddBuffer(&buffer)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                sample,
                buffer,
                channels,
                started: false,
                _session: session,
            })
        }
    }

    /// Forgets the previous packets (before decoding from another place).
    pub(crate) fn reset(&mut self) -> Result<(), AudioFileError> {
        self.started = false;
        self.flush().map_err(|e| corrupt(&e))
    }

    fn flush(&self) -> windows::core::Result<()> {
        // SAFETY: plain call on the owned transform.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
    }

    /// Decodes one packet into `planes` (one per channel, resized to the frames returned). The
    /// frames are those of the packet before; the first packet after a start or a reset gives none.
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
        if !self.started {
            return self.start(packet, planes).map_err(|e| corrupt(&e));
        }
        self.feed(packet).map_err(|e| corrupt(&e))?;
        while self.next_block(planes).map_err(|e| corrupt(&e))? {}
        Ok(planes.first().map_or(0, Vec::len))
    }

    /// Takes the first packet, after [`silence_before`], whose frames are dropped: always 0 frames.
    fn start(&mut self, packet: &[u8], planes: &mut [Vec<f32>]) -> windows::core::Result<usize> {
        self.feed(silence_before(packet, self.channels))?;
        while self.next_block(planes)? {}
        if let Err(e) = self.feed(packet) {
            // The next packet starts over.
            self.flush()?;
            return Err(e);
        }
        while self.next_block(planes)? {}
        for plane in planes.iter_mut() {
            plane.clear();
        }
        self.started = true;
        Ok(0)
    }

    /// The frames of the last packet, at the end of the stream. [`Self::reset`] has to come before
    /// the next packet.
    ///
    /// # Errors
    /// `Corrupt` when the decoder fails.
    pub(crate) fn finish(&mut self, planes: &mut [Vec<f32>]) -> Result<usize, AudioFileError> {
        for plane in planes.iter_mut() {
            plane.clear();
        }
        // SAFETY: plain call on the owned transform.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .map_err(|e| corrupt(&e))?;
        while self.next_block(planes).map_err(|e| corrupt(&e))? {}
        Ok(planes.first().map_or(0, Vec::len))
    }

    fn feed(&mut self, packet: &[u8]) -> windows::core::Result<()> {
        let len = u32::try_from(packet.len()).unwrap_or(u32::MAX);
        // SAFETY: the buffer holds `len` bytes and is locked only for the copy.
        unsafe {
            let buffer = create_memory_buffer(len)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(packet.as_ptr(), data, packet.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = create_sample()?;
            sample.AddBuffer(&buffer)?;
            self.transform.ProcessInput(0, &sample, 0)
        }
    }

    /// Appends the next decoded block to `planes`; `false` when the decoder wants more input.
    fn next_block(&mut self, planes: &mut [Vec<f32>]) -> windows::core::Result<bool> {
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(Some(self.sample.clone())),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        // SAFETY: the output buffer is ours and large enough (`GetOutputStreamInfo`); the two
        // `ManuallyDrop` references are released exactly once, right after the call; the media
        // buffer is locked only while its floats are copied.
        unsafe {
            self.buffer.SetCurrentLength(0)?;
            let result = self.transform.ProcessOutput(0, &mut output, &mut status);
            ManuallyDrop::drop(&mut output[0].pSample);
            ManuallyDrop::drop(&mut output[0].pEvents);
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) => return Err(e),
            }
            let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
            self.buffer.Lock(&mut data, None, Some(&mut len))?;
            let floats =
                std::slice::from_raw_parts(data.cast::<f32>(), len as usize / size_of::<f32>());
            for (ch, plane) in planes.iter_mut().enumerate() {
                plane.extend(floats.iter().skip(ch).step_by(self.channels));
            }
            self.buffer.Unlock()?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packets of a raw AAC file, without their ADTS headers.
    fn packets(file: &[u8]) -> Vec<&[u8]> {
        let mut rest = file;
        let mut out = Vec::new();
        while let [_, flags, _, a, b, c, ..] = *rest {
            let len = usize::from(a & 3) << 11 | usize::from(b) << 3 | usize::from(c) >> 5;
            let header = if flags & 1 == 1 { 7 } else { 9 };
            let (packet, after) = rest.split_at(len);
            out.push(&packet[header..]);
            rest = after;
        }
        out
    }

    #[test]
    fn the_silent_packet_ends_as_the_first_one_starts() {
        // FFmpeg's encoder starts with the sequences "long to short", "eight short", "short to
        // long", "long".
        let file = include_bytes!("../../tests/data/lc_sweep_stereo_44100.aac");
        let short: Vec<_> = packets(file)
            .into_iter()
            .take(4)
            .map(starts_short)
            .collect();
        assert_eq!(short, [[false; 2], [true; 2], [true; 2], [false; 2]]);
        // Behind a fill element of one byte: one channel, "eight short".
        assert_eq!(starts_short(&[0xC3, 0xFE, 0, 0x01, 0]), [true, false]);
        // The silent packets themselves, one channel and two.
        for (next, channels) in [(&[0u8, 0, 0x80, 0, 0x70][..], 1), (packets(file)[1], 2)] {
            let silent = silence_before(next, channels);
            assert_eq!(starts_short(silent)[0], starts_short(next)[0]);
        }
        // Cut off or something else: the long one.
        assert_eq!(starts_short(&[]), [false; 2]);
        assert_eq!(starts_short(&[0xFF; 3]), [false; 2]);
        assert_eq!(silence_before(&[], 1), silence_before(&[0; 8], 1));
    }
}
