//! Minimal Ogg page writer (RFC 3533) for the Opus encoder.

use std::io::Write;

use crate::AudioFileError;

/// CRC-32 with polynomial 0x04C11DB7, no reflection, initial value 0 (the Ogg page checksum).
fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut r = u32::try_from(i).unwrap_or(0) << 24;
        for _ in 0..8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04C1_1DB7
            } else {
                r << 1
            };
        }
        *slot = r;
    }
    table
}

/// Body bytes after which a page is closed (small pages keep seeking granular).
const PAGE_TARGET_BYTES: usize = 4000;

/// Writes packets into Ogg pages of one logical stream.
#[derive(Debug)]
pub(crate) struct OggWriter<W: Write> {
    w: W,
    serial: u32,
    seq: u32,
    table: [u32; 256],
    body: Vec<u8>,
    segments: Vec<u8>,
    /// Granule position after the last packet pushed.
    last_granule: i64,
}

impl<W: Write> OggWriter<W> {
    pub(crate) fn new(w: W, serial: u32) -> Self {
        Self {
            w,
            serial,
            seq: 0,
            table: crc_table(),
            body: Vec::new(),
            segments: Vec::new(),
            last_granule: 0,
        }
    }

    /// Appends a packet (< 64 KiB) whose end is at `granule`. Closes the current page first when
    /// the packet would not fit.
    pub(crate) fn push(&mut self, data: &[u8], granule: i64) -> Result<(), AudioFileError> {
        let full = data.len() / 255;
        let needed = full + 1;
        if needed > 255 {
            return Err(AudioFileError::InvalidConfig(
                "Ogg packet too large".to_owned(),
            ));
        }
        if !self.segments.is_empty()
            && (self.segments.len() + needed > 255
                || self.body.len() + data.len() > PAGE_TARGET_BYTES)
        {
            self.flush(false)?;
        }
        self.segments.extend(std::iter::repeat_n(255u8, full));
        self.segments
            .push(u8::try_from(data.len() % 255).unwrap_or(0));
        self.body.extend_from_slice(data);
        self.last_granule = granule;
        Ok(())
    }

    /// Writes the pending packets as a page (`eos` marks the end of the stream). No-op if nothing
    /// is pending and `eos` is false.
    pub(crate) fn flush(&mut self, eos: bool) -> Result<(), AudioFileError> {
        if self.segments.is_empty() && !eos {
            return Ok(());
        }
        let mut page = Vec::with_capacity(27 + self.segments.len() + self.body.len());
        page.extend_from_slice(b"OggS");
        page.push(0);
        let mut flags = 0u8;
        if self.seq == 0 {
            flags |= 0x02; // beginning of stream
        }
        if eos {
            flags |= 0x04;
        }
        page.push(flags);
        page.extend_from_slice(&self.last_granule.to_le_bytes());
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.seq.to_le_bytes());
        page.extend_from_slice(&[0; 4]); // checksum, filled below
        page.push(u8::try_from(self.segments.len()).unwrap_or(255));
        page.extend_from_slice(&self.segments);
        page.extend_from_slice(&self.body);
        let crc = page.iter().fold(0u32, |crc, &b| {
            (crc << 8) ^ self.table[usize::from(((crc >> 24) as u8) ^ b)]
        });
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        self.w
            .write_all(&page)
            .map_err(|e| AudioFileError::Io(e.to_string()))?;
        self.seq += 1;
        self.segments.clear();
        self.body.clear();
        Ok(())
    }

    /// Writes an existing page verbatim except for the sequence number and checksum.
    pub(crate) fn raw_page(
        &mut self,
        flags: u8,
        granule: i64,
        segments: &[u8],
        body: &[u8],
    ) -> Result<(), AudioFileError> {
        self.flush(false)?;
        let mut page = Vec::with_capacity(27 + segments.len() + body.len());
        page.extend_from_slice(b"OggS");
        page.push(0);
        page.push(flags);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.seq.to_le_bytes());
        page.extend_from_slice(&[0; 4]);
        page.push(u8::try_from(segments.len()).unwrap_or(255));
        page.extend_from_slice(segments);
        page.extend_from_slice(body);
        let crc = page.iter().fold(0u32, |crc, &b| {
            (crc << 8) ^ self.table[usize::from(((crc >> 24) as u8) ^ b)]
        });
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        self.w
            .write_all(&page)
            .map_err(|e| AudioFileError::Io(e.to_string()))?;
        self.seq += 1;
        Ok(())
    }

    /// Flushes the underlying writer.
    pub(crate) fn finish(mut self) -> Result<W, AudioFileError> {
        self.w
            .flush()
            .map_err(|e| AudioFileError::Io(e.to_string()))?;
        Ok(self.w)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::cast_possible_truncation)]
    use super::*;

    #[test]
    fn crc_of_known_page() {
        // Table entries of the non-reflected 0x04C11DB7 polynomial.
        let t = crc_table();
        assert_eq!(t[1], 0x04C1_1DB7);
        assert_eq!(t[255], 0xB1F7_40B4);
    }

    #[test]
    fn pages_have_valid_structure_and_split_by_size() {
        let mut out = Vec::new();
        {
            let mut w = OggWriter::new(&mut out, 7);
            w.push(&[1u8; 100], 0).unwrap();
            w.flush(false).unwrap();
            for i in 0..40 {
                w.push(&vec![i as u8; 900], i64::from(i) * 960).unwrap();
            }
            w.flush(true).unwrap();
        }
        // Walk the pages and verify capture pattern, sequence numbers, checksums and EOS.
        let table = crc_table();
        let mut at = 0;
        let mut seq = 0u32;
        let mut last_flags = 0;
        while at < out.len() {
            assert_eq!(&out[at..at + 4], b"OggS");
            let nseg = usize::from(out[at + 26]);
            let body: usize = out[at + 27..at + 27 + nseg]
                .iter()
                .map(|s| usize::from(*s))
                .sum();
            let len = 27 + nseg + body;
            assert_eq!(
                u32::from_le_bytes(out[at + 18..at + 22].try_into().unwrap()),
                seq
            );
            let mut copy = out[at..at + len].to_vec();
            let stored = u32::from_le_bytes(copy[22..26].try_into().unwrap());
            copy[22..26].fill(0);
            let crc = copy.iter().fold(0u32, |c, &b| {
                (c << 8) ^ table[usize::from(((c >> 24) as u8) ^ b)]
            });
            assert_eq!(crc, stored, "page {seq}");
            assert!(body <= PAGE_TARGET_BYTES + 900);
            last_flags = out[at + 5];
            seq += 1;
            at += len;
        }
        assert!(seq > 5, "pages were split ({seq})");
        assert_eq!(last_flags & 0x04, 0x04, "EOS flag on the last page");
        assert_eq!(out[5] & 0x02, 0x02, "BOS flag on the first page");
    }
}
