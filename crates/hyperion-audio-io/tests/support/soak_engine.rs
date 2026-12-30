//! Engine stand-in for the null-device soaks (`tests/null_soak.rs`,
//! `examples/null_harness_soak.rs`): light, allocation-free work per period.

use core::f32::consts::TAU;

use hyperion_audio_io::{AudioCallback, AudioIo};

/// Checks the timeline (a position jump must carry `discontinuity`), reads every input sample
/// and writes a quiet sine (-46 dBFS) on every output channel.
#[derive(Debug)]
pub struct SoakEngine {
    next: Option<u64>,
    /// Position jumps without the `discontinuity` flag (must stay 0).
    pub gaps: u64,
    /// Periods that reported a discontinuity (device xruns).
    pub discontinuities: u64,
    /// Periods processed.
    pub periods: u64,
    phase: f32,
    step: f32,
    input_sum: f32,
}

impl SoakEngine {
    /// Amplitude of the output sine (-46 dBFS).
    pub const LEVEL: f32 = 0.005;

    /// A 440 Hz sine at `sample_rate`.
    pub fn new(sample_rate: u32) -> Self {
        #[allow(clippy::cast_possible_truncation)]
        let step = (f64::from(TAU) * 440.0 / f64::from(sample_rate.max(1))) as f32;
        Self {
            next: None,
            gaps: 0,
            discontinuities: 0,
            periods: 0,
            phase: 0.0,
            step,
            input_sum: 0.0,
        }
    }
}

impl AudioCallback for SoakEngine {
    fn process(&mut self, io: &mut AudioIo<'_>) {
        let time = io.time;
        if time.discontinuity {
            self.discontinuities += 1;
        } else if self.next.is_some_and(|next| next != time.sample_position) {
            self.gaps += 1;
        }
        self.next = Some(time.sample_position + u64::from(io.frames));
        self.periods += 1;

        for channel in io.input.iter() {
            for &sample in channel {
                self.input_sum += sample;
            }
        }
        core::hint::black_box(self.input_sum);

        let start = self.phase;
        let mut end = start;
        for channel in io.output.channels_mut() {
            let mut phase = start;
            for sample in channel.iter_mut() {
                *sample = Self::LEVEL * phase.sin();
                phase += self.step;
                if phase >= TAU {
                    phase -= TAU;
                }
            }
            end = phase;
        }
        self.phase = end;
    }
}
