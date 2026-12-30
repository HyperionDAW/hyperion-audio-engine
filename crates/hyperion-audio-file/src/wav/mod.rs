//! WAV family (RIFF WAVE, BWF, RF64/BW64, Sony Wave64): reader and writer.
//!
//! Written from the public container specifications (Microsoft RIFF/WAVE, EBU Tech 3285 BWF,
//! EBU Tech 3306 RF64, Sony Wave64, the "smpl"/"cue "/"acid" chunk layouts). Integer PCM is scaled
//! by exact powers of two, matching the legacy engine's int-to-float conversion; 64-bit float
//! files (which the legacy build needed a custom reader for) are supported natively.

mod meta;
mod reader;
mod writer;

pub use meta::TAG_ISRC;
pub use reader::WavDecoder;
pub use writer::WavEncoder;

pub(crate) use reader::parse_wav;

/// Chunk size ceiling for metadata chunks that are read into memory (memory-bomb guard).
pub(crate) const MAX_META_CHUNK: u64 = 16 * 1024 * 1024;

/// W64 GUID tail shared by the `wave`, `fmt `, `data` and `fact` chunks.
pub(crate) const W64_TAIL: [u8; 12] = [
    0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A,
];
/// W64 `riff` GUID.
pub(crate) const W64_RIFF: [u8; 16] = [
    0x72, 0x69, 0x66, 0x66, 0x2E, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00, 0x00,
];
/// W64 `wave` GUID.
pub(crate) const W64_WAVE: [u8; 16] = [
    0x77, 0x61, 0x76, 0x65, 0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A,
];

/// WAVE format tags.
pub(crate) const TAG_PCM: u16 = 0x0001;
pub(crate) const TAG_FLOAT: u16 = 0x0003;
pub(crate) const TAG_EXTENSIBLE: u16 = 0xFFFE;

/// Tail of the KSDATAFORMAT sub-format GUIDs (the first two bytes carry the format tag).
pub(crate) const SUBFORMAT_TAIL: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

#[cfg(test)]
mod tests;
