//! Core Audio device and stream model from HAL property values. Platform independent: the macOS
//! layer reads the properties and this turns them into a [`DeviceInfo`] and a stream plan, so
//! the rules are tested on every platform.

use crate::channel_map::{ChannelSlot, DeviceLayout, channel_infos, map_channels};
use crate::negotiate::{RateRange, negotiate_period, negotiate_rate, offered_rates, period_range};
use crate::{AudioIoError, BackendKind, BufferSizes, DeviceId, DeviceInfo, StreamConfig};

/// Legacy type name in `audio_settings.xml`.
pub const TYPE_NAME: &str = "CoreAudio";

/// The HAL properties of one device.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HalDevice {
    /// `kAudioDevicePropertyDeviceUID`: stable across reboots, the saved id.
    pub uid: String,
    /// `kAudioObjectPropertyName`: the name legacy saves and shows.
    pub name: String,
    /// `kAudioDevicePropertyStreamConfiguration`, input scope: channels per buffer.
    pub input_buffers: Vec<u16>,
    /// The same, output scope.
    pub output_buffers: Vec<u16>,
    /// `kAudioObjectPropertyElementName` per input channel (may be empty).
    pub input_names: Vec<String>,
    /// The same per output channel.
    pub output_names: Vec<String>,
    /// `kAudioDevicePropertyAvailableNominalSampleRates`.
    pub rate_ranges: Vec<RateRange>,
    /// `kAudioDevicePropertyNominalSampleRate`.
    pub nominal_rate: f64,
    /// `kAudioDevicePropertyBufferFrameSizeRange` (min, max).
    pub buffer_frame_range: (u32, u32),
    /// `kAudioDevicePropertyBufferFrameSize`: the current size, offered as preferred.
    pub buffer_frames: u32,
    /// The system default input device.
    pub is_default_input: bool,
    /// The system default output device.
    pub is_default_output: bool,
}

impl HalDevice {
    /// Input buffers as a layout.
    pub fn input_layout(&self) -> DeviceLayout {
        DeviceLayout::new(self.input_buffers.clone())
    }

    /// Output buffers as a layout.
    pub fn output_layout(&self) -> DeviceLayout {
        DeviceLayout::new(self.output_buffers.clone())
    }

    /// The nominal rate in whole hertz (0 when unknown).
    pub fn current_rate(&self) -> u32 {
        whole(self.nominal_rate)
    }

    /// Period sizes the device accepts.
    pub fn buffer_sizes(&self) -> BufferSizes {
        let (min, max) = self.buffer_frame_range;
        period_range(min, max, self.buffer_frames).unwrap_or(BufferSizes::List(Vec::new()))
    }
}

/// Latency properties of one direction, in frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HalLatency {
    /// `kAudioDevicePropertyLatency`.
    pub device: u32,
    /// `kAudioDevicePropertySafetyOffset`.
    pub safety_offset: u32,
    /// `kAudioStreamPropertyLatency` of the stream carrying the channels.
    pub stream: u32,
}

impl HalLatency {
    /// What to report for this direction: the HAL latencies plus one period of buffering.
    pub fn total(&self, buffer_frames: u32) -> u32 {
        self.device
            .saturating_add(self.safety_offset)
            .saturating_add(self.stream)
            .saturating_add(buffer_frames)
    }
}

/// A HAL `Float64` rate or size in whole units (0 when negative, not finite or too large).
pub fn whole(value: f64) -> u32 {
    let value = value.round();
    if value.is_finite() && value > 0.0 && value <= f64::from(u32::MAX) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let value = value as u32;
        value
    } else {
        0
    }
}

/// `kAudioDevicePropertyAvailableNominalSampleRates` (an array of `AudioValueRange`, read as
/// `min, max` pairs) as rate ranges. Ranges that round to nothing are dropped.
pub fn rate_ranges(pairs: &[f64]) -> Vec<RateRange> {
    pairs
        .chunks_exact(2)
        .map(|pair| RateRange {
            min: whole(pair[0]),
            max: whole(pair[1]),
        })
        .filter(|r| r.min > 0 && r.min <= r.max)
        .collect()
}

/// `kAudioDevicePropertyBufferFrameSizeRange` (one `AudioValueRange`) as `(min, max)` frames;
/// `(0, 0)` when unreadable.
pub fn frame_range(pair: &[f64]) -> (u32, u32) {
    match pair {
        [min, max, ..] => (whole(*min), whole(*max)),
        _ => (0, 0),
    }
}

/// `kAudioFormatLinearPCM`.
pub const FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
/// `kAudioFormatFlagIsFloat`.
pub const FORMAT_FLAG_IS_FLOAT: u32 = 1;

/// Whether a stream's virtual format (`kAudioStreamPropertyVirtualFormat`) is the 32-bit float
/// linear PCM the IOProc copies. Mixable HAL streams always are; a device in hog mode with an
/// integer format is refused.
pub fn is_float32(format_id: u32, flags: u32, bits_per_channel: u32) -> bool {
    format_id == FORMAT_LINEAR_PCM && flags & FORMAT_FLAG_IS_FLOAT != 0 && bits_per_channel == 32
}

/// An `OSStatus` for messages: HAL errors are mostly four printable characters (`'!dev'`).
pub fn status_text(code: i32) -> String {
    let bytes = code.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic()) {
        format!("'{}'", String::from_utf8_lossy(&bytes))
    } else {
        code.to_string()
    }
}

/// Fill level and size, in frames, of the FIFO that carries input from one device's IOProc to
/// the other's. Reading starts once `prime` frames are queued: one period of each device, so the
/// jitter between the two IO threads does not run the FIFO dry. The capacity leaves room for four
/// such fills before an overrun.
pub fn bridge_frames(input_period: u32, output_period: u32) -> (usize, usize) {
    let prime = input_period.max(1) as usize + output_period.max(1) as usize;
    (prime, prime * 4)
}

/// The device as the device manager lists it.
pub fn device_info(device: &HalDevice) -> DeviceInfo {
    let inputs = device.input_layout().channel_count();
    let outputs = device.output_layout().channel_count();
    let mut sample_rates = offered_rates(&device.rate_ranges);
    let current = device.current_rate();
    if sample_rates.is_empty() && current > 0 {
        sample_rates.push(current);
    }
    DeviceInfo {
        id: DeviceId(device.uid.clone()),
        name: device.name.clone(),
        backend: BackendKind::CoreAudio,
        inputs: channel_infos(inputs, &device.input_names, true),
        outputs: channel_infos(outputs, &device.output_names, false),
        sample_rates,
        buffer_sizes: device.buffer_sizes(),
        default_sample_rate: current,
        is_default_input: device.is_default_input,
        is_default_output: device.is_default_output,
        supports_exclusive: false,
        has_control_panel: false,
    }
}

/// What to set on the device(s) and where each active channel lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HalPlan {
    /// Nominal rate to set on every device of the stream.
    pub sample_rate: u32,
    /// Buffer frame size to set.
    pub buffer_frames: u32,
    /// Active input channels in callback order.
    pub inputs: Vec<ChannelSlot>,
    /// Active output channels in callback order.
    pub outputs: Vec<ChannelSlot>,
}

/// Plans a stream on `output` and/or `input` (one device, or two devices that must agree on
/// the rate: no aggregate device is created behind the user's back). The rate and period are
/// negotiated on the output device when there is one.
pub fn plan_stream(
    config: &StreamConfig,
    input: Option<&HalDevice>,
    output: Option<&HalDevice>,
) -> Result<HalPlan, AudioIoError> {
    let Some(lead) = output.or(input) else {
        return Err(AudioIoError::InvalidConfig("no device".into()));
    };
    let sample_rate = negotiate_rate(config.sample_rate, &lead.rate_ranges, lead.current_rate())
        .or_else(|| (lead.current_rate() > 0).then(|| lead.current_rate()))
        .ok_or_else(|| AudioIoError::InvalidConfig(format!("{}: no sample rate", lead.name)))?;
    if let (Some(input), Some(_)) = (input, output)
        && !input.rate_ranges.is_empty()
        && !input.rate_ranges.iter().any(|r| r.contains(sample_rate))
    {
        return Err(AudioIoError::InvalidConfig(format!(
            "{} cannot run at {sample_rate} Hz with {}",
            input.name, lead.name
        )));
    }
    let buffer_frames = negotiate_period(config.buffer_frames, &lead.buffer_sizes())
        .unwrap_or(lead.buffer_frames.max(config.buffer_frames));
    let inputs = match input {
        Some(device) => map_channels(&config.input_channels, &device.input_layout())?,
        None if config.input_channels.is_empty() => Vec::new(),
        None => {
            return Err(AudioIoError::InvalidConfig(
                "input channels without a device".into(),
            ));
        }
    };
    let outputs = match output {
        Some(device) => map_channels(&config.output_channels, &device.output_layout())?,
        None if config.output_channels.is_empty() => Vec::new(),
        None => {
            return Err(AudioIoError::InvalidConfig(
                "output channels without a device".into(),
            ));
        }
    };
    Ok(HalPlan {
        sample_rate,
        buffer_frames,
        inputs,
        outputs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShareMode;

    fn interface() -> HalDevice {
        HalDevice {
            uid: "AppleUSBAudioEngine:Vendor:Interface:1".into(),
            name: "Interface".into(),
            input_buffers: vec![2, 8],
            output_buffers: vec![2],
            input_names: vec!["Mic 1".into()],
            output_names: Vec::new(),
            rate_ranges: vec![RateRange::exact(44_100), RateRange::exact(48_000)],
            nominal_rate: 48_000.0,
            buffer_frame_range: (14, 4_096),
            buffer_frames: 512,
            is_default_input: false,
            is_default_output: true,
        }
    }

    fn config(input: Vec<u16>, output: Vec<u16>, rate: u32, frames: u32) -> StreamConfig {
        StreamConfig {
            input_device: None,
            output_device: None,
            sample_rate: rate,
            buffer_frames: frames,
            input_channels: input,
            output_channels: output,
            share_mode: ShareMode::Shared,
        }
    }

    #[test]
    fn device_info_lists_channels_rates_and_sizes() {
        let info = device_info(&interface());
        assert_eq!(info.id.0, "AppleUSBAudioEngine:Vendor:Interface:1");
        assert_eq!(info.backend, BackendKind::CoreAudio);
        assert_eq!(info.inputs.len(), 10);
        assert_eq!(info.inputs[0].name, "Mic 1");
        assert_eq!(info.inputs[9].name, "In 10");
        assert_eq!(info.outputs.len(), 2);
        assert_eq!(info.sample_rates, vec![44_100, 48_000]);
        assert_eq!(info.default_sample_rate, 48_000);
        assert_eq!(
            info.buffer_sizes,
            BufferSizes::Range {
                min: 14,
                max: 4_096,
                granularity: 1,
                preferred: 512
            }
        );
        assert!(info.is_default_output);
        assert!(!info.supports_exclusive);

        let bare = HalDevice {
            rate_ranges: Vec::new(),
            nominal_rate: 44_100.0,
            buffer_frame_range: (0, 0),
            ..interface()
        };
        let info = device_info(&bare);
        assert_eq!(info.sample_rates, vec![44_100]);
        assert_eq!(info.buffer_sizes, BufferSizes::List(Vec::new()));
    }

    #[test]
    fn plan_negotiates_on_the_output_and_maps_channels() {
        let dev = interface();
        let plan = plan_stream(
            &config(vec![3], vec![0, 1], 44_100, 100),
            Some(&dev),
            Some(&dev),
        )
        .unwrap();
        assert_eq!(plan.sample_rate, 44_100);
        assert_eq!(plan.buffer_frames, 100);
        assert_eq!(
            plan.inputs,
            vec![ChannelSlot {
                buffer: 1,
                offset: 1,
                stride: 8
            }]
        );
        assert_eq!(plan.outputs.len(), 2);
        // 0 = current rate and size; an unsupported rate snaps to the nearest offered one.
        let plan = plan_stream(&config(vec![], vec![0], 0, 0), None, Some(&dev)).unwrap();
        assert_eq!((plan.sample_rate, plan.buffer_frames), (48_000, 512));
        let plan = plan_stream(&config(vec![], vec![0], 96_000, 8), None, Some(&dev)).unwrap();
        assert_eq!((plan.sample_rate, plan.buffer_frames), (48_000, 14));
    }

    #[test]
    fn two_devices_must_share_the_rate() {
        let out = interface();
        let mic = HalDevice {
            uid: "mic".into(),
            name: "Mic".into(),
            rate_ranges: vec![RateRange::exact(44_100)],
            nominal_rate: 44_100.0,
            ..interface()
        };
        assert!(plan_stream(&config(vec![0], vec![0], 48_000, 0), Some(&mic), Some(&out)).is_err());
        assert!(plan_stream(&config(vec![0], vec![0], 44_100, 0), Some(&mic), Some(&out)).is_ok());
        assert!(plan_stream(&config(vec![], vec![2], 48_000, 0), None, Some(&out)).is_err());
        assert!(plan_stream(&config(vec![0], vec![], 48_000, 0), None, Some(&out)).is_err());
        assert!(plan_stream(&config(vec![], vec![], 48_000, 0), None, None).is_err());
    }

    #[test]
    fn latency_adds_the_hal_figures_and_one_period() {
        let latency = HalLatency {
            device: 24,
            safety_offset: 16,
            stream: 8,
        };
        assert_eq!(latency.total(256), 304);
        assert_eq!(HalLatency::default().total(64), 64);
    }

    #[test]
    fn hal_values_convert_to_rates_sizes_and_formats() {
        assert_eq!(whole(44_099.6), 44_100);
        assert_eq!(whole(-1.0), 0);
        assert_eq!(whole(f64::NAN), 0);
        assert_eq!(whole(1e12), 0);
        assert_eq!(
            rate_ranges(&[44_100.0, 44_100.0, 8_000.0, 192_000.0, 0.0, 0.0, 9.0]),
            vec![
                RateRange::exact(44_100),
                RateRange {
                    min: 8_000,
                    max: 192_000
                }
            ]
        );
        assert_eq!(frame_range(&[14.0, 4_096.0]), (14, 4_096));
        assert_eq!(frame_range(&[]), (0, 0));
        assert!(is_float32(FORMAT_LINEAR_PCM, 0b1001, 32));
        assert!(!is_float32(FORMAT_LINEAR_PCM, 0b1100, 24));
        assert!(!is_float32(u32::from_be_bytes(*b"ac-3"), 1, 32));
        assert_eq!(status_text(0x2164_6576), "'!dev'");
        assert_eq!(status_text(-50), "-50");
        assert_eq!(bridge_frames(512, 256), (768, 3_072));
        assert_eq!(bridge_frames(0, 0), (2, 8));
    }
}
