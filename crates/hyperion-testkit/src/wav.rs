//! Minimal WAV reader/writer for test artefacts and golden files (no external dependency).
//!
//! * Writes 32-bit IEEE float (`WAVE_FORMAT_IEEE_FLOAT`, with `fact` chunk), interleaved.
//! * Reads PCM 8/16/24/32-bit integer and 32/64-bit float, plain or `WAVE_FORMAT_EXTENSIBLE`.
//!   Integer samples are scaled to `[-1, 1)` (`x / 2^(bits-1)`).

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

const FORMAT_PCM: u16 = 1;
const FORMAT_FLOAT: u16 = 3;
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Decoded audio: planar channels at `sample_rate`.
#[derive(Debug, Clone, PartialEq)]
pub struct WavData {
    /// Frames per second.
    pub sample_rate: u32,
    /// One `Vec` per channel, all the same length.
    pub channels: Vec<Vec<f32>>,
}

impl WavData {
    /// Frames per channel.
    pub fn frames(&self) -> usize {
        self.channels.first().map_or(0, Vec::len)
    }

    /// Channels as slices (for the comparison functions).
    pub fn as_slices(&self) -> Vec<&[f32]> {
        self.channels.iter().map(Vec::as_slice).collect()
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_owned())
}

/// Writes planar `channels` as an interleaved 32-bit float WAV. Channels shorter than the longest
/// are padded with zeros.
pub fn write_f32<W: Write>(mut out: W, channels: &[&[f32]], sample_rate: u32) -> io::Result<()> {
    let num_channels = u16::try_from(channels.len()).map_err(|_| invalid("too many channels"))?;
    if num_channels == 0 {
        return Err(invalid("no channels"));
    }
    let frames = channels.iter().map(|c| c.len()).max().unwrap_or(0);
    let block_align = u32::from(num_channels) * 4;
    let data_bytes = u32::try_from(frames)
        .ok()
        .and_then(|f| f.checked_mul(block_align))
        .ok_or_else(|| invalid("audio too long for WAV"))?;
    let frames_u32 = u32::try_from(frames).map_err(|_| invalid("audio too long for WAV"))?;
    // RIFF size: "WAVE" + fmt(8+18) + fact(8+4) + data(8+n).
    let riff_size = data_bytes
        .checked_add(4 + 26 + 12 + 8)
        .ok_or_else(|| invalid("audio too long for WAV"))?;

    let mut header = Vec::with_capacity(58);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&riff_size.to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(b"fmt ");
    header.extend_from_slice(&18u32.to_le_bytes());
    header.extend_from_slice(&FORMAT_FLOAT.to_le_bytes());
    header.extend_from_slice(&num_channels.to_le_bytes());
    header.extend_from_slice(&sample_rate.to_le_bytes());
    header.extend_from_slice(&sample_rate.saturating_mul(block_align).to_le_bytes());
    header.extend_from_slice(&(num_channels * 4).to_le_bytes());
    header.extend_from_slice(&32u16.to_le_bytes());
    header.extend_from_slice(&0u16.to_le_bytes()); // cbSize
    header.extend_from_slice(b"fact");
    header.extend_from_slice(&4u32.to_le_bytes());
    header.extend_from_slice(&frames_u32.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_bytes.to_le_bytes());
    out.write_all(&header)?;

    let mut frame = Vec::with_capacity(channels.len() * 4);
    for i in 0..frames {
        frame.clear();
        for ch in channels {
            frame.extend_from_slice(&ch.get(i).copied().unwrap_or(0.0).to_le_bytes());
        }
        out.write_all(&frame)?;
    }
    out.flush()
}

/// Writes a 32-bit float WAV file (creates parent directories).
pub fn write_f32_file(path: &Path, channels: &[&[f32]], sample_rate: u32) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_f32(BufWriter::new(File::create(path)?), channels, sample_rate)
}

/// Reads a WAV stream.
pub fn read<R: Read>(mut input: R) -> io::Result<WavData> {
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes)?;
    parse(&bytes)
}

/// Reads a WAV file.
pub fn read_file(path: &Path) -> io::Result<WavData> {
    read(BufReader::new(File::open(path)?))
}

fn u16_at(b: &[u8], at: usize) -> io::Result<u16> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| invalid("truncated header"))
}

fn u32_at(b: &[u8], at: usize) -> io::Result<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| invalid("truncated header"))
}

struct Format {
    code: u16,
    channels: usize,
    sample_rate: u32,
    bits: u16,
}

fn parse(b: &[u8]) -> io::Result<WavData> {
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err(invalid("not a RIFF/WAVE file"));
    }
    let mut pos = 12;
    let mut format: Option<Format> = None;
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= b.len() {
        let id = &b[pos..pos + 4];
        let size = u32_at(b, pos + 4)? as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(size).min(b.len());
        let body = &b[body_start..body_end];
        match id {
            b"fmt " => {
                let mut code = u16_at(body, 0)?;
                let channels = usize::from(u16_at(body, 2)?);
                let sample_rate = u32_at(body, 4)?;
                let bits = u16_at(body, 14)?;
                if code == FORMAT_EXTENSIBLE {
                    // SubFormat GUID at offset 24; its first two bytes are the format code.
                    code = u16_at(body, 24)?;
                }
                format = Some(Format {
                    code,
                    channels,
                    sample_rate,
                    bits,
                });
            }
            b"data" => data = Some(body),
            _ => {}
        }
        // Chunks are word aligned.
        pos = body_start.saturating_add(size).saturating_add(size & 1);
    }
    let format = format.ok_or_else(|| invalid("missing fmt chunk"))?;
    let data = data.ok_or_else(|| invalid("missing data chunk"))?;
    if format.channels == 0 {
        return Err(invalid("zero channels"));
    }
    let bytes_per_sample = usize::from(format.bits / 8);
    let decode: fn(&[u8]) -> f32 = match (format.code, format.bits) {
        (FORMAT_PCM, 8) => |s| (f32::from(s[0]) - 128.0) / 128.0,
        (FORMAT_PCM, 16) => |s| f32::from(i16::from_le_bytes([s[0], s[1]])) / 32_768.0,
        (FORMAT_PCM, 24) => |s| {
            let v = i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8;
            v as f32 / 8_388_608.0
        },
        (FORMAT_PCM, 32) => {
            |s| i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0
        }
        (FORMAT_FLOAT, 32) => |s| f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        #[allow(clippy::cast_possible_truncation)] // f64 golden data narrowed to f32 on purpose
        (FORMAT_FLOAT, 64) => {
            |s| f64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]) as f32
        }
        _ => return Err(invalid("unsupported sample format")),
    };
    let frame_bytes = bytes_per_sample * format.channels;
    let frames = data.len() / frame_bytes;
    let mut channels = vec![Vec::with_capacity(frames); format.channels];
    for frame in data.chunks_exact(frame_bytes) {
        for (ch, sample) in channels
            .iter_mut()
            .zip(frame.chunks_exact(bytes_per_sample))
        {
            ch.push(decode(sample));
        }
    }
    Ok(WavData {
        sample_rate: format.sample_rate,
        channels,
    })
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::cast_possible_truncation)] // exact values; tiny test files
mod tests {
    use super::*;

    #[test]
    fn float_roundtrip_is_exact() {
        let left = [0.0f32, 0.5, -1.0, 1.0e-30, f32::MAX];
        let right = [1.0f32, -0.25, 0.125];
        let mut bytes = Vec::new();
        write_f32(&mut bytes, &[&left, &right], 48_000).unwrap();
        assert_eq!(bytes.len(), 58 + left.len() * 8);
        let wav = read(bytes.as_slice()).unwrap();
        assert_eq!(wav.sample_rate, 48_000);
        assert_eq!(wav.frames(), 5);
        let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&wav.channels[0]), bits(&left));
        assert_eq!(bits(&wav.channels[1]), bits(&[1.0, -0.25, 0.125, 0.0, 0.0]));
    }

    fn pcm_file(bits: u16, extensible: bool, samples: &[u8]) -> Vec<u8> {
        let fmt_len: u32 = if extensible { 40 } else { 16 };
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(4 + 8 + fmt_len + 8 + samples.len() as u32).to_le_bytes());
        b.extend_from_slice(b"WAVE");
        b.extend_from_slice(b"fmt ");
        b.extend_from_slice(&fmt_len.to_le_bytes());
        b.extend_from_slice(
            &(if extensible {
                FORMAT_EXTENSIBLE
            } else {
                FORMAT_PCM
            })
            .to_le_bytes(),
        );
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&44_100u32.to_le_bytes());
        b.extend_from_slice(&(44_100 * u32::from(bits / 8)).to_le_bytes());
        b.extend_from_slice(&(bits / 8).to_le_bytes());
        b.extend_from_slice(&bits.to_le_bytes());
        if extensible {
            b.extend_from_slice(&22u16.to_le_bytes());
            b.extend_from_slice(&bits.to_le_bytes());
            b.extend_from_slice(&4u32.to_le_bytes());
            b.extend_from_slice(&FORMAT_PCM.to_le_bytes());
            b.extend_from_slice(&[0; 14]);
        }
        b.extend_from_slice(b"LIST"); // unknown chunk with odd size + pad byte is skipped
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(&[1, 2, 3, 0]);
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        b.extend_from_slice(samples);
        b
    }

    #[test]
    fn reads_integer_pcm() {
        let wav = read(pcm_file(16, false, &[0x00, 0x40, 0x00, 0x80]).as_slice()).unwrap();
        assert_eq!(wav.channels[0], [0.5, -1.0]);
        let wav =
            read(pcm_file(24, true, &[0x00, 0x00, 0xC0, 0xFF, 0xFF, 0x7F]).as_slice()).unwrap();
        assert_eq!(wav.sample_rate, 44_100);
        assert_eq!(wav.channels[0][0], -0.5);
        assert!((wav.channels[0][1] - 1.0).abs() < 1e-6);
        let wav = read(pcm_file(8, false, &[128, 0, 255]).as_slice()).unwrap();
        assert_eq!(wav.channels[0][..2], [0.0, -1.0]);
    }

    #[test]
    fn rejects_garbage() {
        assert!(read(&b"RIFX0000WAVE"[..]).is_err());
        assert!(read(&b"RIFF\x04\0\0\0WAVE"[..]).is_err());
    }

    #[test]
    fn file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("hyperion-testkit-wav-{}", std::process::id()));
        let path = dir.join("nested").join("x.wav");
        write_f32_file(&path, &[&[0.25, -0.75]], 96_000).unwrap();
        let wav = read_file(&path).unwrap();
        assert_eq!(wav.channels, vec![vec![0.25, -0.75]]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
