//! Channel layouts and bus descriptions.
//!
//! Bus 0 of each direction is the main bus; further buses are auxiliary (sidechain inputs,
//! extra instrument outputs). Speaker-arrangement mapping to plugin formats (VST3 bitmasks,
//! CLAP port types) lives in `hyperion-plugin-host`.

/// Speaker/channel layout of a bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChannelLayout {
    /// One channel.
    Mono,
    /// Left, right.
    Stereo,
    /// Left, centre, right.
    Lcr,
    /// Front left/right, surround left/right.
    Quad,
    /// 5.0 (L R C Ls Rs).
    Surround50,
    /// 5.1 (L R C LFE Ls Rs).
    Surround51,
    /// 7.0 (L R C Ls Rs Lrs Rrs).
    Surround70,
    /// 7.1 (L R C LFE Ls Rs Lrs Rrs).
    Surround71,
    /// 7.1.4 bed (7.1 plus four height channels).
    Surround714,
    /// Full-sphere ambisonics of the given order (`(order + 1)^2` channels).
    Ambisonics {
        /// Ambisonic order (1 = first order, 4 channels).
        order: u8,
    },
    /// Unordered discrete channels.
    Discrete {
        /// Channel count.
        channels: u16,
    },
}

impl ChannelLayout {
    /// Number of channels in this layout.
    pub const fn channel_count(self) -> usize {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::Lcr => 3,
            Self::Quad => 4,
            Self::Surround50 => 5,
            Self::Surround51 => 6,
            Self::Surround70 => 7,
            Self::Surround71 => 8,
            Self::Surround714 => 12,
            Self::Ambisonics { order } => (order as usize + 1) * (order as usize + 1),
            Self::Discrete { channels } => channels as usize,
        }
    }

    /// Mono for 1, stereo for 2, otherwise discrete.
    pub const fn from_channel_count(channels: u16) -> Self {
        match channels {
            1 => Self::Mono,
            2 => Self::Stereo,
            n => Self::Discrete { channels: n },
        }
    }
}

/// Role of a bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BusKind {
    /// The main input or output.
    Main,
    /// Auxiliary bus: sidechain input or additional output.
    Aux,
}

/// Description of one bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusInfo {
    /// Display name.
    pub name: String,
    /// Channel layout.
    pub layout: ChannelLayout,
    /// Main or auxiliary.
    pub kind: BusKind,
    /// Whether the bus is active unless the host deactivates it.
    pub active_by_default: bool,
}

impl BusInfo {
    /// A main bus with the given layout.
    pub fn main(name: impl Into<String>, layout: ChannelLayout) -> Self {
        Self {
            name: name.into(),
            layout,
            kind: BusKind::Main,
            active_by_default: true,
        }
    }

    /// An auxiliary bus with the given layout.
    pub fn aux(name: impl Into<String>, layout: ChannelLayout) -> Self {
        Self {
            name: name.into(),
            layout,
            kind: BusKind::Aux,
            active_by_default: false,
        }
    }

    /// Number of channels.
    pub const fn channels(&self) -> usize {
        self.layout.channel_count()
    }
}

/// Input and output buses of a processor. Index 0 of each list is the main bus when present.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BusLayout {
    /// Input buses.
    pub inputs: Vec<BusInfo>,
    /// Output buses.
    pub outputs: Vec<BusInfo>,
}

impl BusLayout {
    /// Stereo in, stereo out.
    pub fn stereo_effect() -> Self {
        Self {
            inputs: vec![BusInfo::main("Input", ChannelLayout::Stereo)],
            outputs: vec![BusInfo::main("Output", ChannelLayout::Stereo)],
        }
    }

    /// Stereo effect with a stereo sidechain input.
    pub fn stereo_effect_with_sidechain() -> Self {
        let mut layout = Self::stereo_effect();
        layout
            .inputs
            .push(BusInfo::aux("Sidechain", ChannelLayout::Stereo));
        layout
    }

    /// No audio input, stereo out.
    pub fn stereo_instrument() -> Self {
        Self {
            inputs: Vec::new(),
            outputs: vec![BusInfo::main("Output", ChannelLayout::Stereo)],
        }
    }

    /// Main input bus, if any.
    pub fn main_input(&self) -> Option<&BusInfo> {
        self.inputs.first().filter(|b| b.kind == BusKind::Main)
    }

    /// Main output bus, if any.
    pub fn main_output(&self) -> Option<&BusInfo> {
        self.outputs.first().filter(|b| b.kind == BusKind::Main)
    }

    /// Channel count of the in-place main buffer: `max(main input, main output)`.
    pub fn main_channels(&self) -> usize {
        let input = self.main_input().map_or(0, BusInfo::channels);
        let output = self.main_output().map_or(0, BusInfo::channels);
        input.max(output)
    }

    /// Auxiliary input buses (everything after the main input).
    pub fn aux_inputs(&self) -> &[BusInfo] {
        let skip = usize::from(self.main_input().is_some());
        &self.inputs[skip..]
    }

    /// Auxiliary output buses (everything after the main output).
    pub fn aux_outputs(&self) -> &[BusInfo] {
        let skip = usize::from(self.main_output().is_some());
        &self.outputs[skip..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_counts() {
        assert_eq!(ChannelLayout::Surround714.channel_count(), 12);
        assert_eq!(ChannelLayout::Ambisonics { order: 3 }.channel_count(), 16);
        assert_eq!(ChannelLayout::from_channel_count(2), ChannelLayout::Stereo);
        assert_eq!(ChannelLayout::from_channel_count(10).channel_count(), 10);
    }

    #[test]
    fn main_and_aux_buses() {
        let layout = BusLayout::stereo_effect_with_sidechain();
        assert_eq!(layout.main_channels(), 2);
        assert_eq!(layout.aux_inputs().len(), 1);
        assert!(layout.aux_outputs().is_empty());
        let instrument = BusLayout::stereo_instrument();
        assert!(instrument.main_input().is_none());
        assert_eq!(instrument.main_channels(), 2);
    }
}
