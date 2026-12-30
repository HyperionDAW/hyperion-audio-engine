//! Shared block staging for integer-PCM encoders (AIFF, FLAC, ...).
//!
//! Input arrives in arbitrary block sizes; quantization (and dither) runs in the legacy
//! 8192-frame channel-major blocks so every integer format gets the same output as the legacy
//! export for identical float input.

use hyperion_core::AudioView;

use crate::quant::{LEGACY_DITHER_BLOCK, Quantizer};
use crate::{AudioFileError, Dither};

/// Collects planar float input and hands out quantized planar blocks.
#[derive(Debug)]
pub(crate) struct BlockQuantizer {
    channels: usize,
    stage: Vec<f32>,
    staged: usize,
    q: Vec<i32>,
    quant: Quantizer,
    clipped: u64,
}

impl BlockQuantizer {
    pub(crate) fn new(bits: u32, channels: usize, dither: Dither) -> Self {
        Self {
            channels,
            stage: vec![0.0; channels * LEGACY_DITHER_BLOCK],
            staged: 0,
            q: vec![0; channels * LEGACY_DITHER_BLOCK],
            quant: Quantizer::new(bits, channels, dither),
            clipped: 0,
        }
    }

    /// Samples that exceeded full scale before clamping.
    pub(crate) fn clipped(&self) -> u64 {
        self.clipped
    }

    /// Stages `input`; whenever a full block is ready `sink(planes, frames)` is called with the
    /// quantized samples (`planes[ch * LEGACY_DITHER_BLOCK + i]`).
    pub(crate) fn push(
        &mut self,
        input: &AudioView<'_>,
        mut sink: impl FnMut(&[i32], usize) -> Result<(), AudioFileError>,
    ) -> Result<(), AudioFileError> {
        let frames = input.frames();
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(LEGACY_DITHER_BLOCK - self.staged);
            for ch in 0..self.channels {
                let at = ch * LEGACY_DITHER_BLOCK + self.staged;
                let dst = &mut self.stage[at..at + n];
                match input.get_channel(ch) {
                    Some(src) => dst.copy_from_slice(&src[done..done + n]),
                    None => dst.fill(0.0),
                }
            }
            self.staged += n;
            done += n;
            if self.staged == LEGACY_DITHER_BLOCK {
                self.flush(&mut sink)?;
            }
        }
        Ok(())
    }

    /// Quantizes and emits the partially filled block.
    pub(crate) fn finish(
        &mut self,
        mut sink: impl FnMut(&[i32], usize) -> Result<(), AudioFileError>,
    ) -> Result<(), AudioFileError> {
        self.flush(&mut sink)
    }

    fn flush(
        &mut self,
        sink: &mut impl FnMut(&[i32], usize) -> Result<(), AudioFileError>,
    ) -> Result<(), AudioFileError> {
        let n = self.staged;
        if n == 0 {
            return Ok(());
        }
        let mut clipped = 0usize;
        for ch in 0..self.channels {
            let at = ch * LEGACY_DITHER_BLOCK;
            clipped +=
                self.quant
                    .quantize_channel(ch, &self.stage[at..at + n], &mut self.q[at..at + n]);
        }
        self.clipped += clipped as u64;
        self.staged = 0;
        sink(&self.q, n)
    }
}
