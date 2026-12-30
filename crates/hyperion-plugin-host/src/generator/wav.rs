//! Minimal WAV writer for drum previews: 24-bit PCM, two channels.

use std::io;
use std::path::Path;

use crate::legacy::known_plugins::atomic_replace_data;

/// Encodes `left`/`right` (same length) as a 24-bit stereo PCM WAV file image.
pub(super) fn encode_stereo_24(sample_rate: u32, left: &[f32], right: &[f32]) -> Vec<u8> {
    const CHANNELS: u16 = 2;
    const BYTES_PER_SAMPLE: u16 = 3;
    let frames = left.len().min(right.len());
    let data_len = u32::try_from(frames * usize::from(CHANNELS * BYTES_PER_SAMPLE)).unwrap_or(0);
    let block_align = CHANNELS * BYTES_PER_SAMPLE;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&CHANNELS.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&(BYTES_PER_SAMPLE * 8).to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for (&l, &r) in left.iter().zip(right).take(frames) {
        out.extend_from_slice(&pcm24(l));
        out.extend_from_slice(&pcm24(r));
    }
    out
}

/// One sample as 24-bit little-endian PCM (clipped to full scale).
fn pcm24(sample: f32) -> [u8; 3] {
    const FULL: f32 = 8_388_607.0;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "clamped to the 24-bit range first"
    )]
    let value = (sample.clamp(-1.0, 1.0) * FULL).round() as i32;
    let bytes = value.to_le_bytes();
    [bytes[0], bytes[1], bytes[2]]
}

/// Writes the WAV file atomically.
pub(super) fn write_stereo_24(
    path: &Path,
    sample_rate: u32,
    left: &[f32],
    right: &[f32],
) -> io::Result<()> {
    atomic_replace_data(path, &encode_stereo_24(sample_rate, left, right), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_samples_follow_the_pcm_layout() {
        let bytes = encode_stereo_24(44_100, &[1.0, -1.0], &[0.0, 0.5]);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 36 + 12);
        assert_eq!(&bytes[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 2);
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            44_100
        );
        assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 24);
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(bytes.len(), 44 + 12);
        assert_eq!(&bytes[44..47], &[0xff, 0xff, 0x7f], "full scale");
        assert_eq!(&bytes[47..50], &[0, 0, 0]);
        assert_eq!(&bytes[50..53], &[0x01, 0x00, 0x80], "negative full scale");
    }
}
