//! Unit types, parameter specifications and the musical tables (rates, scales, chords).
//!
//! Ranges, defaults, choice names and tables are identical to the legacy chain so saved
//! parameter values mean the same thing.

/// Number of parameters every unit slot stores (unused ones stay at 0).
pub const NUM_PARAMS: usize = 8;

/// The kind of a unit slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum UnitType {
    /// Empty slot.
    #[default]
    None = 0,
    /// Step arpeggiator over the held keys.
    Arpeggiator,
    /// Adds chord tones above every played note.
    Chord,
    /// Snaps or filters notes to a scale.
    Scale,
    /// Velocity gain, offset, range, random and fixed value.
    Velocity,
    /// Shifts notes by semitones and octaves.
    Transpose,
    /// Random timing delay and velocity variation.
    Humanize,
    /// The HyperArp stock MIDI effect, hosted through [`HostedUnit`](super::HostedUnit).
    HyperArp,
}

impl UnitType {
    /// Every type with a name, in persisted order (`None` excluded).
    pub const ALL: [Self; 7] = [
        Self::Arpeggiator,
        Self::Chord,
        Self::Scale,
        Self::Velocity,
        Self::Transpose,
        Self::Humanize,
        Self::HyperArp,
    ];

    /// The name saved in project state (`"Empty"` for [`UnitType::None`]).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "Empty",
            Self::Arpeggiator => "Arpeggiator",
            Self::Chord => "Chord",
            Self::Scale => "Scale",
            Self::Velocity => "Velocity",
            Self::Transpose => "Transpose",
            Self::Humanize => "Humanize",
            Self::HyperArp => "HyperArp",
        }
    }

    /// The type saved as `name` (exact match); `None` for unknown names (future units).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }

    /// `true` for units implemented by a hosted plug-in ([`UnitType::HyperArp`]).
    #[must_use]
    pub const fn is_hosted(self) -> bool {
        matches!(self, Self::HyperArp)
    }

    /// Parameter specifications (unused entries have an empty name).
    #[must_use]
    pub fn param_specs(self) -> [ParamSpec; NUM_PARAMS] {
        param_specs(self)
    }

    /// Number of parameters the type uses (the leading named specs).
    #[must_use]
    pub fn param_count(self) -> usize {
        param_specs(self)
            .iter()
            .take_while(|s| !s.name.is_empty())
            .count()
    }
}

/// One unit parameter: plain range, default, step, optional choice names and unit label.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamSpec {
    /// Display name (empty for an unused slot).
    pub name: &'static str,
    /// Minimum plain value.
    pub minimum: f32,
    /// Maximum plain value.
    pub maximum: f32,
    /// Default plain value.
    pub default_value: f32,
    /// Step.
    pub step: f32,
    /// Choice names (empty for numeric parameters).
    pub choices: &'static [&'static str],
    /// Unit label (`"%"`, `"ms"`, `"st"` or empty).
    pub unit: &'static str,
}

impl ParamSpec {
    /// The spec of an unused parameter slot (`0..1`, default 0).
    pub const EMPTY: Self = Self {
        name: "",
        minimum: 0.0,
        maximum: 1.0,
        default_value: 0.0,
        step: 1.0,
        choices: &[],
        unit: "",
    };

    const fn numeric(
        name: &'static str,
        min: f32,
        max: f32,
        default: f32,
        unit: &'static str,
    ) -> Self {
        Self {
            name,
            minimum: min,
            maximum: max,
            default_value: default,
            step: 1.0,
            choices: &[],
            unit,
        }
    }

    const fn choice(name: &'static str, default: f32, choices: &'static [&'static str]) -> Self {
        Self {
            name,
            minimum: 0.0,
            maximum: (choices.len() - 1) as f32,
            default_value: default,
            step: 1.0,
            choices,
            unit: "",
        }
    }

    /// `value` limited to `minimum..=maximum`.
    #[must_use]
    pub fn clamp(&self, value: f32) -> f32 {
        value.clamp(self.minimum, self.maximum)
    }
}

/// Arpeggiator mode names.
pub const ARP_MODE_NAMES: [&str; 7] = [
    "Up",
    "Down",
    "Up/Down",
    "Down/Up",
    "Random",
    "As Played",
    "Chord",
];
/// Arpeggiator rate names.
pub const RATE_NAMES: [&str; 9] = [
    "1/2", "1/4", "1/4T", "1/8", "1/8.", "1/8T", "1/16", "1/16T", "1/32",
];
const RATE_BEATS: [f64; 9] = [
    2.0,
    1.0,
    2.0 / 3.0,
    0.5,
    0.75,
    1.0 / 3.0,
    0.25,
    1.0 / 6.0,
    0.125,
];
/// Scale names.
pub const SCALE_NAMES: [&str; 11] = [
    "Major",
    "Natural Minor",
    "Harmonic Minor",
    "Dorian",
    "Phrygian",
    "Lydian",
    "Mixolydian",
    "Major Pentatonic",
    "Minor Pentatonic",
    "Blues",
    "Chromatic",
];
/// Bit `n` set = semitone `n` above the root is in the scale.
const SCALE_MASKS: [u16; 11] = [
    0x0AB5, 0x05AD, 0x09AD, 0x06AD, 0x05AB, 0x0AD5, 0x06B5, 0x0295, 0x04A9, 0x04E9, 0x0FFF,
];
/// Chord names.
pub const CHORD_NAMES: [&str; 11] = [
    "Octave",
    "Fifth",
    "Power",
    "Major",
    "Minor",
    "Sus2",
    "Sus4",
    "Major 7",
    "Minor 7",
    "Dominant 7",
    "Add 9",
];
/// Intervals added above the played note (0 = unused).
const CHORD_TABLE: [[i32; 4]; 11] = [
    [12, 0, 0, 0],
    [7, 0, 0, 0],
    [7, 12, 0, 0],
    [4, 7, 0, 0],
    [3, 7, 0, 0],
    [2, 7, 0, 0],
    [5, 7, 0, 0],
    [4, 7, 11, 0],
    [3, 7, 10, 0],
    [4, 7, 10, 0],
    [4, 7, 14, 0],
];
/// Note names (scale root).
pub const NOTE_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];
const SCALE_MODE_NAMES: [&str; 4] = ["Nearest", "Up", "Down", "Filter"];
const OFF_ON: [&str; 2] = ["Off", "On"];

/// Step length in beats of rate `index` (clamped to the table).
#[must_use]
pub fn rate_beats(index: i32) -> f64 {
    RATE_BEATS[index.clamp(0, 8).unsigned_abs() as usize]
}

/// Scale mask of scale `index` (clamped): bit `n` = semitone `n` above the root.
#[must_use]
pub fn scale_mask(index: i32) -> u16 {
    SCALE_MASKS[index.clamp(0, 10).unsigned_abs() as usize]
}

/// Intervals of chord `index` (clamped) added above the played note, and how many there are.
#[must_use]
pub fn chord_intervals(index: i32) -> ([i32; 4], usize) {
    let row = CHORD_TABLE[index.clamp(0, 10).unsigned_abs() as usize];
    let mut out = [0; 4];
    let mut count = 0;
    for interval in row {
        if interval != 0 {
            out[count] = interval;
            count += 1;
        }
    }
    (out, count)
}

/// Parameter specifications of `t`.
#[must_use]
pub fn param_specs(t: UnitType) -> [ParamSpec; NUM_PARAMS] {
    let mut s = [ParamSpec::EMPTY; NUM_PARAMS];
    match t {
        UnitType::Arpeggiator => {
            s[0] = ParamSpec::choice("Mode", 0.0, &ARP_MODE_NAMES);
            s[1] = ParamSpec::choice("Rate", 6.0, &RATE_NAMES);
            s[2] = ParamSpec::numeric("Octaves", 1.0, 4.0, 1.0, "");
            s[3] = ParamSpec::numeric("Gate", 5.0, 100.0, 60.0, "%");
            s[4] = ParamSpec::numeric("Swing", 0.0, 75.0, 0.0, "%");
            s[5] = ParamSpec::choice("Latch", 0.0, &OFF_ON);
            s[6] = ParamSpec::numeric("Velocity", 0.0, 127.0, 0.0, ""); // 0 = as played
        }
        UnitType::Chord => {
            s[0] = ParamSpec::choice("Chord", 3.0, &CHORD_NAMES);
            s[1] = ParamSpec::numeric("Inversion", 0.0, 3.0, 0.0, "");
            s[2] = ParamSpec::numeric("Strum", 0.0, 120.0, 0.0, "ms");
            s[3] = ParamSpec::numeric("Added Velocity", 10.0, 100.0, 85.0, "%");
        }
        UnitType::Scale => {
            s[0] = ParamSpec::choice("Root", 0.0, &NOTE_NAMES);
            s[1] = ParamSpec::choice("Scale", 0.0, &SCALE_NAMES);
            s[2] = ParamSpec::choice("Mode", 0.0, &SCALE_MODE_NAMES);
        }
        UnitType::Velocity => {
            s[0] = ParamSpec::numeric("Gain", 0.0, 200.0, 100.0, "%");
            s[1] = ParamSpec::numeric("Offset", -64.0, 64.0, 0.0, "");
            s[2] = ParamSpec::numeric("Minimum", 1.0, 127.0, 1.0, "");
            s[3] = ParamSpec::numeric("Maximum", 1.0, 127.0, 127.0, "");
            s[4] = ParamSpec::numeric("Random", 0.0, 64.0, 0.0, "");
            s[5] = ParamSpec::numeric("Fixed", 0.0, 127.0, 0.0, ""); // 0 = off
        }
        UnitType::Transpose => {
            s[0] = ParamSpec::numeric("Semitones", -24.0, 24.0, 0.0, "st");
            s[1] = ParamSpec::numeric("Octaves", -4.0, 4.0, 0.0, "");
        }
        UnitType::Humanize => {
            s[0] = ParamSpec::numeric("Timing", 0.0, 40.0, 8.0, "ms");
            s[1] = ParamSpec::numeric("Velocity", 0.0, 40.0, 10.0, "");
        }
        UnitType::None | UnitType::HyperArp => {}
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_unknown_is_none() {
        for t in UnitType::ALL {
            assert_eq!(UnitType::from_name(t.name()), Some(t));
        }
        assert_eq!(UnitType::from_name("Empty"), None);
        assert_eq!(UnitType::from_name("FutureUnit"), None);
    }

    #[test]
    fn param_counts_match_legacy() {
        let counts: Vec<usize> = UnitType::ALL.iter().map(|t| t.param_count()).collect();
        assert_eq!(counts, [7, 4, 3, 6, 2, 2, 0]);
        assert_eq!(UnitType::None.param_count(), 0);
    }

    #[test]
    fn tables_clamp_and_match() {
        assert!((rate_beats(6) - 0.25).abs() < 1e-12);
        assert!((rate_beats(99) - 0.125).abs() < 1e-12);
        assert!((rate_beats(-3) - 2.0).abs() < 1e-12);
        assert_eq!(scale_mask(0), 0x0AB5);
        assert_eq!(scale_mask(50), 0x0FFF);
        assert_eq!(chord_intervals(3), ([4, 7, 0, 0], 2));
        assert_eq!(chord_intervals(10), ([4, 7, 14, 0], 3));
        assert_eq!(chord_intervals(0), ([12, 0, 0, 0], 1));
        let arp = param_specs(UnitType::Arpeggiator);
        assert!((arp[0].maximum - 6.0).abs() < f32::EPSILON);
        assert!((arp[1].maximum - 8.0).abs() < f32::EPSILON);
        assert!((arp[1].default_value - 6.0).abs() < f32::EPSILON);
    }
}
