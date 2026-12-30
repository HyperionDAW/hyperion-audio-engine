//! Descriptions of simulated devices and configuration validation.

use core::fmt;
use std::sync::Arc;

use crate::{
    AudioIoError, BackendKind, BufferSizes, ChannelInfo, DeviceId, DeviceInfo, LatencyRule,
};

/// Sample rates offered by simulated devices unless configured otherwise.
pub const DEFAULT_SAMPLE_RATES: [u32; 8] = [
    22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
];

/// Period sizes offered by simulated devices unless configured otherwise: any size in 16..=8192.
pub const DEFAULT_BUFFER_SIZES: BufferSizes = BufferSizes::Range {
    min: 16,
    max: 8192,
    granularity: 1,
    preferred: 512,
};

/// Per-sample generator used by [`SimInput::Custom`]: `(input channel, device frame) -> sample`.
pub type SampleFn = Arc<dyn Fn(usize, u64) -> f32 + Send + Sync>;

/// Signal a simulated device delivers on every active input channel.
///
/// All variants except `Loopback` are pure functions of the device frame position, so skipped
/// periods (xruns) are visible as jumps in the captured input.
#[derive(Clone)]
#[non_exhaustive]
pub enum SimInput {
    /// Digital silence.
    Silence,
    /// Every sample has the same value.
    Constant(f32),
    /// Sine wave whose phase is derived from the absolute frame position.
    Sine {
        /// Frequency in Hz.
        frequency: f64,
        /// Peak amplitude.
        amplitude: f32,
    },
    /// `amplitude` on every frame whose position is a multiple of `interval`, zero elsewhere.
    Impulse {
        /// Distance between impulses in frames (0 = a single impulse at frame 0).
        interval: u64,
        /// Impulse value.
        amplitude: f32,
    },
    /// Sample value = device frame position modulo 2^24 (exact in `f32`); checks continuity.
    FrameIndex,
    /// Active output channel `i` comes back on active input channel `i` after `latency` frames
    /// (clamped to at least one period). Models a loopback cable for latency tests.
    Loopback {
        /// Round-trip delay in frames.
        latency: u32,
    },
    /// Arbitrary pure function of `(input channel, device frame)`; must be real-time safe.
    Custom(SampleFn),
}

impl fmt::Debug for SimInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Silence => f.write_str("Silence"),
            Self::Constant(value) => f.debug_tuple("Constant").field(value).finish(),
            Self::Sine {
                frequency,
                amplitude,
            } => f
                .debug_struct("Sine")
                .field("frequency", frequency)
                .field("amplitude", amplitude)
                .finish(),
            Self::Impulse {
                interval,
                amplitude,
            } => f
                .debug_struct("Impulse")
                .field("interval", interval)
                .field("amplitude", amplitude)
                .finish(),
            Self::FrameIndex => f.write_str("FrameIndex"),
            Self::Loopback { latency } => f
                .debug_struct("Loopback")
                .field("latency", latency)
                .finish(),
            Self::Custom(_) => f.write_str("Custom(..)"),
        }
    }
}

/// A simulated device: what it reports to enumeration and how it behaves once opened.
#[derive(Debug, Clone)]
pub struct SimDevice {
    /// Identifier used in [`StreamConfig`](crate::StreamConfig).
    pub id: DeviceId,
    /// Display name.
    pub name: String,
    /// Number of input channels.
    pub inputs: u16,
    /// Number of output channels.
    pub outputs: u16,
    /// Supported sample rates (Hz).
    pub sample_rates: Vec<u32>,
    /// Current/default sample rate.
    pub default_sample_rate: u32,
    /// Supported period sizes.
    pub buffer_sizes: BufferSizes,
    /// Input stream latency the simulated driver reports (frames); the stream's input latency
    /// is this combined with the period by [`SimDevice::latency_rule`].
    pub extra_input_latency: u32,
    /// Output stream latency the simulated driver reports (frames), combined like the input.
    pub extra_output_latency: u32,
    /// How the reported latency is built from the stream latency and the period. The default
    /// ([`LatencyRule::StreamLatencyPlusPeriod`]) reports one period plus the extra latency.
    pub latency_rule: LatencyRule,
    /// Signal delivered on the inputs.
    pub input_signal: SimInput,
    /// Number of output frames captured per stream (0 = no capture).
    pub capture_frames: usize,
    /// Fill the output with NaN before every callback and count samples the callback left
    /// unwritten (they are zeroed before capture).
    pub poison_output: bool,
    /// Reported as the system default input.
    pub is_default_input: bool,
    /// Reported as the system default output.
    pub is_default_output: bool,
    /// Reported exclusive-mode support.
    pub supports_exclusive: bool,
    /// Reported control-panel support.
    pub has_control_panel: bool,
}

impl SimDevice {
    /// A stereo duplex device: 2 in / 2 out, [`DEFAULT_SAMPLE_RATES`] at 48 kHz,
    /// [`DEFAULT_BUFFER_SIZES`], latency = one period each way, silent input, no capture.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: DeviceId(id.into()),
            name: name.into(),
            inputs: 2,
            outputs: 2,
            sample_rates: DEFAULT_SAMPLE_RATES.to_vec(),
            default_sample_rate: 48_000,
            buffer_sizes: DEFAULT_BUFFER_SIZES,
            extra_input_latency: 0,
            extra_output_latency: 0,
            latency_rule: LatencyRule::default(),
            input_signal: SimInput::Silence,
            capture_frames: 0,
            poison_output: false,
            is_default_input: true,
            is_default_output: true,
            supports_exclusive: true,
            has_control_panel: false,
        }
    }

    /// Sets the channel counts (0 = no inputs / no outputs).
    #[must_use]
    pub fn with_channels(mut self, inputs: u16, outputs: u16) -> Self {
        self.inputs = inputs;
        self.outputs = outputs;
        self
    }

    /// Sets the supported sample rates and the current one.
    #[must_use]
    pub fn with_sample_rates(mut self, rates: &[u32], default: u32) -> Self {
        self.sample_rates = rates.to_vec();
        self.default_sample_rate = default;
        self
    }

    /// Sets the supported period sizes.
    #[must_use]
    pub fn with_buffer_sizes(mut self, sizes: BufferSizes) -> Self {
        self.buffer_sizes = sizes;
        self
    }

    /// Sets the stream latency the driver reports, per direction (with the default rule: the
    /// latency reported on top of one period).
    #[must_use]
    pub fn with_extra_latency(mut self, input: u32, output: u32) -> Self {
        self.extra_input_latency = input;
        self.extra_output_latency = output;
        self
    }

    /// Sets how the reported latency is built from the stream latency and the period (the
    /// WASAPI backend's [`LatencyRule`], so tests can pin it without hardware).
    #[must_use]
    pub fn with_latency_rule(mut self, rule: LatencyRule) -> Self {
        self.latency_rule = rule;
        self
    }

    /// Sets the input signal.
    #[must_use]
    pub fn with_input_signal(mut self, signal: SimInput) -> Self {
        self.input_signal = signal;
        self
    }

    /// Captures the first `frames` output frames of every stream.
    #[must_use]
    pub fn with_capture(mut self, frames: usize) -> Self {
        self.capture_frames = frames;
        self
    }

    /// Enables NaN-poisoning of the output before every callback (unwritten-sample detection).
    #[must_use]
    pub fn with_poisoned_output(mut self, poison: bool) -> Self {
        self.poison_output = poison;
        self
    }

    /// Sets the "system default" flags.
    #[must_use]
    pub fn with_default_flags(mut self, input: bool, output: bool) -> Self {
        self.is_default_input = input;
        self.is_default_output = output;
        self
    }

    /// Enumeration record for this device.
    pub fn info(&self, backend: BackendKind) -> DeviceInfo {
        let channels = |count: u16, prefix: &str| {
            (0..count)
                .map(|index| ChannelInfo {
                    index,
                    name: format!("{prefix} {}", u32::from(index) + 1),
                })
                .collect()
        };
        DeviceInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            backend,
            inputs: channels(self.inputs, "Input"),
            outputs: channels(self.outputs, "Output"),
            sample_rates: self.sample_rates.clone(),
            buffer_sizes: self.buffer_sizes.clone(),
            default_sample_rate: self.default_sample_rate,
            is_default_input: self.is_default_input,
            is_default_output: self.is_default_output,
            supports_exclusive: self.supports_exclusive,
            has_control_panel: self.has_control_panel,
        }
    }

    pub(crate) fn supports_rate(&self, sample_rate: u32) -> bool {
        self.sample_rates.contains(&sample_rate)
    }
}

/// The period a device uses when none is requested: the preferred size of a range (or its minimum
/// when the preferred size is not part of it), the first entry of a list, 0 for an empty list.
pub fn default_buffer_size(sizes: &BufferSizes) -> u32 {
    match sizes {
        BufferSizes::Range { min, preferred, .. } => {
            if supports_buffer_size(sizes, *preferred) {
                *preferred
            } else {
                *min
            }
        }
        BufferSizes::List(list) => list.first().copied().unwrap_or(0),
    }
}

/// `true` if `frames` is one of the period sizes described by `sizes`.
pub fn supports_buffer_size(sizes: &BufferSizes, frames: u32) -> bool {
    match sizes {
        BufferSizes::Range {
            min,
            max,
            granularity,
            ..
        } => {
            if frames < *min || frames > *max {
                return false;
            }
            if *granularity == 0 {
                frames.is_power_of_two()
            } else {
                (frames - *min).is_multiple_of(*granularity)
            }
        }
        BufferSizes::List(list) => list.contains(&frames),
    }
}

/// Checks that `channels` only names existing channels and has no duplicates.
pub(crate) fn validate_channels(
    channels: &[u16],
    available: u16,
    direction: &str,
) -> Result<(), AudioIoError> {
    for (i, &channel) in channels.iter().enumerate() {
        if channel >= available {
            return Err(AudioIoError::InvalidConfig(format!(
                "{direction} channel {channel} does not exist (device has {available})"
            )));
        }
        if channels[..i].contains(&channel) {
            return Err(AudioIoError::InvalidConfig(format!(
                "{direction} channel {channel} listed twice"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_size_rules() {
        let any = DEFAULT_BUFFER_SIZES;
        assert!(supports_buffer_size(&any, 16));
        assert!(supports_buffer_size(&any, 441));
        assert!(supports_buffer_size(&any, 8192));
        assert!(!supports_buffer_size(&any, 15));
        assert!(!supports_buffer_size(&any, 8193));

        let pow2 = BufferSizes::Range {
            min: 32,
            max: 2048,
            granularity: 0,
            preferred: 256,
        };
        assert!(supports_buffer_size(&pow2, 64));
        assert!(!supports_buffer_size(&pow2, 96));
        assert!(!supports_buffer_size(&pow2, 16));

        let step = BufferSizes::Range {
            min: 48,
            max: 480,
            granularity: 48,
            preferred: 96,
        };
        assert!(supports_buffer_size(&step, 96));
        assert!(!supports_buffer_size(&step, 100));

        let list = BufferSizes::List(vec![64, 128, 256]);
        assert!(supports_buffer_size(&list, 128));
        assert!(!supports_buffer_size(&list, 192));
    }

    #[test]
    fn channel_validation() {
        assert!(validate_channels(&[0, 1], 2, "output").is_ok());
        assert!(validate_channels(&[], 0, "input").is_ok());
        assert!(matches!(
            validate_channels(&[2], 2, "output"),
            Err(AudioIoError::InvalidConfig(_))
        ));
        assert!(matches!(
            validate_channels(&[1, 1], 4, "input"),
            Err(AudioIoError::InvalidConfig(_))
        ));
    }

    #[test]
    fn info_lists_named_channels() {
        let device = SimDevice::new("a", "Device A").with_channels(1, 3);
        let info = device.info(BackendKind::Null);
        assert_eq!(info.inputs.len(), 1);
        assert_eq!(info.outputs[2].name, "Output 3");
        assert_eq!(info.outputs[2].index, 2);
        assert_eq!(info.default_sample_rate, 48_000);
    }
}
