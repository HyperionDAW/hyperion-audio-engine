//! The device configuration the manager opens and reports: backend type, device names, rate,
//! buffer size, active channels and the MIDI devices that go with it. Plain data; storing it is
//! the application's business.

/// A set of channel indices (sorted, without duplicates).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChannelMask(Vec<u16>);

impl ChannelMask {
    /// The mask holding `channels` (sorted, without duplicates).
    pub fn from_channels(channels: impl IntoIterator<Item = u16>) -> Self {
        let mut list: Vec<u16> = channels.into_iter().collect();
        list.sort_unstable();
        list.dedup();
        Self(list)
    }

    /// Channel indices, ascending.
    pub fn channels(&self) -> &[u16] {
        &self.0
    }
}

/// A MIDI device (`name` for display, `identifier` to reopen).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MidiDeviceEntry {
    /// Display name.
    pub name: String,
    /// Platform identifier.
    pub identifier: String,
}

/// An audio device configuration.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeviceConfig {
    /// Backend type name ("Windows Audio", "ALSA", ...).
    pub device_type: String,
    /// Output device name ("" = none / default).
    pub output_device: String,
    /// Input device name ("" = none / default).
    pub input_device: String,
    /// Sample rate (0 = not chosen).
    pub sample_rate: f64,
    /// Buffer size in frames (0 = not chosen).
    pub buffer_size: u32,
    /// Active input channels; `None` = the default channels.
    pub input_channels: Option<ChannelMask>,
    /// Active output channels; `None` = the default channels.
    pub output_channels: Option<ChannelMask>,
    /// Enabled MIDI inputs, including unplugged ones.
    pub midi_inputs: Vec<MidiDeviceEntry>,
    /// Default MIDI output.
    pub default_midi_output: Option<MidiDeviceEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_masks_are_sorted_sets() {
        let mask = ChannelMask::from_channels([3, 0, 1, 1]);
        assert_eq!(mask.channels(), [0, 1, 3]);
        assert_eq!(ChannelMask::from_channels([]), ChannelMask::default());
    }
}
