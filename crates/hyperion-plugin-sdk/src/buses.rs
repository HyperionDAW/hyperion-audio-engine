//! Bus declarations and the negotiated channel layout.

/// An auxiliary input bus (a side-chain).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuxBus {
    /// The name hosts show.
    pub name: &'static str,
    /// The default channel count.
    pub channels: u32,
}

/// The buses of a plug-in and their default channel counts.
///
/// ```
/// use hyperion_plugin_sdk::BusConfig;
///
/// let compressor = BusConfig::stereo_effect().sidechain("Key", 2);
/// let mono_synth = BusConfig::new(0, 1).midi_input(1);
/// assert_eq!(compressor.default_layout().aux_inputs, [2]);
/// assert!(mono_synth.event_input);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BusConfig {
    /// Main input channels (0: no main input, as for an instrument).
    pub main_inputs: u32,
    /// Main output channels.
    pub main_outputs: u32,
    /// Side-chain inputs, after the main input.
    pub aux_inputs: Vec<AuxBus>,
    /// Whether the plug-in takes note and controller events (one event input bus).
    pub event_input: bool,
    /// MIDI channels (from channel 0) whose controllers, channel pressure and pitch bend the
    /// plug-in receives as events (0..=16; needs `event_input`). The wrapper maps them as
    /// hidden parameters through `IMidiMapping`, 130 per channel.
    pub midi_channels: u8,
}

impl BusConfig {
    /// One main input and one main output bus with these channel counts (0: no such bus), no
    /// side-chain and no events.
    #[must_use]
    pub fn new(main_inputs: u32, main_outputs: u32) -> Self {
        Self {
            main_inputs,
            main_outputs,
            aux_inputs: Vec::new(),
            event_input: false,
            midi_channels: 0,
        }
    }

    /// Stereo in, stereo out.
    #[must_use]
    pub fn stereo_effect() -> Self {
        Self::new(2, 2)
    }

    /// No audio input, stereo out, one event input with controllers on all 16 channels.
    #[must_use]
    pub fn stereo_instrument() -> Self {
        Self::new(0, 2).midi_input(16)
    }

    /// Adds a side-chain input after the ones already there.
    #[must_use]
    pub fn sidechain(mut self, name: &'static str, channels: u32) -> Self {
        self.aux_inputs.push(AuxBus { name, channels });
        self
    }

    /// Adds the event input: notes on every channel, controllers on the first `channels` MIDI
    /// channels (0..=16).
    #[must_use]
    pub fn midi_input(mut self, channels: u8) -> Self {
        self.event_input = true;
        self.midi_channels = channels.min(16);
        self
    }

    /// The layout with every default channel count.
    #[must_use]
    pub fn default_layout(&self) -> Layout {
        Layout {
            main_inputs: self.main_inputs,
            main_outputs: self.main_outputs,
            aux_inputs: self.aux_inputs.iter().map(|b| b.channels).collect(),
        }
    }
}

/// The channel counts a host and the plug-in agreed on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Layout {
    /// Main input channels.
    pub main_inputs: u32,
    /// Main output channels.
    pub main_outputs: u32,
    /// Channels of each side-chain input.
    pub aux_inputs: Vec<u32>,
}

/// The VST3 speaker arrangement for `channels` (mono, stereo, else the first N speakers).
#[must_use]
pub(crate) fn arrangement(channels: u32) -> u64 {
    match channels {
        0 => 0,
        // `kSpeakerM`.
        1 => 1 << 19,
        // `kSpeakerL | kSpeakerR`.
        2 => 3,
        n if n < 64 => (1u64 << n) - 1,
        _ => u64::MAX,
    }
}

/// The channel count of a VST3 speaker arrangement.
#[must_use]
pub(crate) fn channel_count(arrangement: u64) -> u32 {
    arrangement.count_ones()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrangements_round_trip() {
        for n in 0..=16 {
            assert_eq!(channel_count(arrangement(n)), n);
        }
        assert_eq!(arrangement(2), 3);
    }
}
