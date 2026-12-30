//! MPE for clip playback: the member-channel allocator (control thread) and the per-note seed /
//! release encoders (audio thread). Matches HyperION 1.x.
//!
//! Channels are 0-based as in [`EventBody`]: the legacy "channel 1" (master) is 0, "channel 10"
//! (drums) is 9.

use hyperion_core::event::{EventBody, scale};

use super::{MEMBER_BEND_RANGE, bend_range_messages, bipolar_to_7bit, semitones_to_bend14};

/// Member channels in allocation order: 1..=8 and 10..=15 (legacy channels 2-9 and 11-16).
pub const MEMBER_CHANNELS: [u8; 14] = [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13, 14, 15];

/// Drum channel (legacy channel 10): never a member channel.
pub const DRUM_CHANNEL: u8 = 9;

/// A clip note the allocator can place (implemented by the engine's compiled note).
pub trait MpeAllocNote {
    /// Start (beats).
    fn start_beat(&self) -> f64;
    /// Length (beats).
    fn length_beats(&self) -> f64;
    /// Key, the secondary sort key.
    fn pitch(&self) -> u8;
    /// Current channel 0..=15.
    fn channel(&self) -> u8;
    /// The note carries per-note expression (a curve or a static MPE offset).
    fn has_expression(&self) -> bool;
    /// Moves the note to `channel`.
    fn set_channel(&mut self, channel: u8);
    /// Marks the note's expression as not playable (no free member channel). Curves are kept.
    fn set_expression_suppressed(&mut self, suppressed: bool);
}

/// Places every expressive note on its own member channel for its duration.
///
/// Order does not matter: notes are visited by start beat, then pitch (stable). Channels used by
/// notes without expression, channel 0 and the drum channel are never members. The free member
/// channel whose last note ended longest ago wins (reusing the first free one put a new note's
/// bend on the previous note's release tail). With none free the note goes to channel 0 and is
/// marked suppressed. Expressive notes on the drum channel stay there, not suppressed.
/// Allocates one index list (control thread).
pub fn allocate_member_channels<N: MpeAllocNote>(notes: &mut [N]) {
    let mut ordinary = [false; 16];
    ordinary[0] = true;
    ordinary[usize::from(DRUM_CHANNEL)] = true;
    for note in notes.iter() {
        if !note.has_expression() && note.channel() < 16 {
            ordinary[usize::from(note.channel())] = true;
        }
    }
    let mut order: Vec<usize> = (0..notes.len()).collect();
    order.sort_by(|&a, &b| {
        notes[a]
            .start_beat()
            .total_cmp(&notes[b].start_beat())
            .then(notes[a].pitch().cmp(&notes[b].pitch()))
    });
    let mut end_beats = [-1.0_f64; MEMBER_CHANNELS.len()];
    for index in order {
        let note = &mut notes[index];
        note.set_expression_suppressed(false);
        if !note.has_expression() || note.channel() == DRUM_CHANNEL {
            continue;
        }
        let start = note.start_beat();
        let mut selected: Option<usize> = None;
        for (i, &channel) in MEMBER_CHANNELS.iter().enumerate() {
            if !ordinary[usize::from(channel)]
                && end_beats[i] <= start + 0.000_001
                && selected.is_none_or(|s| end_beats[i] < end_beats[s])
            {
                selected = Some(i);
            }
        }
        match selected {
            Some(i) => {
                note.set_channel(MEMBER_CHANNELS[i]);
                end_beats[i] = start + note.length_beats().max(0.0);
            }
            None => {
                note.set_channel(0);
                note.set_expression_suppressed(true);
            }
        }
    }
}

/// An MPE expression dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dimension {
    /// Per-note pitch (pitch bend, ±48 semitones on member channels).
    Pitch,
    /// Channel pressure.
    Pressure,
    /// Timbre (CC74).
    Timbre,
    /// Per-note expression (CC11).
    Expression,
    /// Mod wheel (CC1).
    ModWheel,
}

impl Dimension {
    /// The legacy curve target index (0 pitch, 1 pressure, 2 timbre, 3 CC11, 4 CC1).
    pub const fn legacy_target(self) -> u8 {
        match self {
            Self::Pitch => 0,
            Self::Pressure => 1,
            Self::Timbre => 2,
            Self::Expression => 3,
            Self::ModWheel => 4,
        }
    }
}

/// Wire value of a dimension: pitch is `value` semitones as a 14-bit bend over ±48 semitones;
/// the others are a bipolar `-1..=1` value as 7 bits. Compare it to skip redundant updates.
pub fn wire_value(dimension: Dimension, value: f64) -> u16 {
    match dimension {
        Dimension::Pitch => semitones_to_bend14(value, MEMBER_BEND_RANGE),
        _ => u16::from(bipolar_to_7bit(value)),
    }
}

fn cc(channel: u8, controller: u8, value: u8) -> EventBody {
    EventBody::ControlChange {
        channel,
        controller,
        value: scale::up7(value.min(127)),
    }
}

/// The event for one dimension (units as in [`wire_value`]).
pub fn dimension_event(channel: u8, dimension: Dimension, value: f64) -> EventBody {
    let channel = channel & 0xF;
    match dimension {
        Dimension::Pitch => EventBody::PitchBend {
            channel,
            value: scale::up14(semitones_to_bend14(value, MEMBER_BEND_RANGE)),
        },
        Dimension::Pressure => EventBody::ChannelPressure {
            channel,
            value: scale::up7(bipolar_to_7bit(value)),
        },
        Dimension::Timbre => cc(channel, crate::cc::BRIGHTNESS, bipolar_to_7bit(value)),
        Dimension::Expression => cc(channel, 11, bipolar_to_7bit(value)),
        Dimension::ModWheel => cc(channel, 1, bipolar_to_7bit(value)),
    }
}

/// Start values of an expressive note.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Seed {
    /// Pitch offset in semitones (the legacy curve value × 4, or the total of a pitch
    /// modulation); encoded over ±48 semitones.
    pub pitch_semitones: f64,
    /// Pressure, bipolar `-1..=1` (0 = 64).
    pub pressure: f64,
    /// Timbre (CC74), bipolar.
    pub timbre: f64,
    /// CC11, only when the note's curve drives it.
    pub expression: Option<f64>,
    /// CC1, only when the note's curve drives it.
    pub mod_wheel: Option<f64>,
}

/// Most events one [`seed_events`] call emits (RPN 0 block 6 + pitch, pressure, timbre + CC11 +
/// CC1).
pub const SEED_MAX_EVENTS: usize = 11;
/// Most events one [`reset_events`] call emits.
pub const RESET_MAX_EVENTS: usize = 3;

/// Events before an expressive note-on on its member `channel`, in order: RPN 0 = 48 semitones
/// (101/100/6/38 then RPN null), pitch bend, channel pressure, CC74, then CC11 and CC1 when set.
/// Every dimension is seeded so a shared channel never inherits the previous note's values.
/// Real-time safe.
pub fn seed_events(channel: u8, seed: &Seed, out: &mut impl FnMut(EventBody)) {
    let channel = channel & 0xF;
    for [_, controller, value] in bend_range_messages(channel, MEMBER_BEND_RANGE as u8) {
        out(cc(channel, controller, value));
    }
    out(dimension_event(
        channel,
        Dimension::Pitch,
        seed.pitch_semitones,
    ));
    out(dimension_event(channel, Dimension::Pressure, seed.pressure));
    out(dimension_event(channel, Dimension::Timbre, seed.timbre));
    if let Some(v) = seed.expression {
        out(dimension_event(channel, Dimension::Expression, v));
    }
    if let Some(v) = seed.mod_wheel {
        out(dimension_event(channel, Dimension::ModWheel, v));
    }
}

/// Events at an expressive note's note-off, in order: channel pressure 0 when the note used
/// pressure, CC1 0 when its curve drove CC1, CC11 127 when its curve drove CC11. Pitch and timbre
/// are left so the release tail keeps its final bend. Real-time safe.
pub fn reset_events(
    channel: u8,
    uses_pressure: bool,
    uses_mod_wheel: bool,
    uses_expression: bool,
    out: &mut impl FnMut(EventBody),
) {
    let channel = channel & 0xF;
    if uses_pressure {
        out(EventBody::ChannelPressure { channel, value: 0 });
    }
    if uses_mod_wheel {
        out(cc(channel, 1, 0));
    }
    if uses_expression {
        out(cc(channel, 11, 127));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::encode_event;

    #[derive(Debug, Clone, Copy, PartialEq)]
    struct N {
        start: f64,
        len: f64,
        pitch: u8,
        ch: u8,
        expr: bool,
        suppressed: bool,
    }

    impl MpeAllocNote for N {
        fn start_beat(&self) -> f64 {
            self.start
        }
        fn length_beats(&self) -> f64 {
            self.len
        }
        fn pitch(&self) -> u8 {
            self.pitch
        }
        fn channel(&self) -> u8 {
            self.ch
        }
        fn has_expression(&self) -> bool {
            self.expr
        }
        fn set_channel(&mut self, channel: u8) {
            self.ch = channel;
        }
        fn set_expression_suppressed(&mut self, suppressed: bool) {
            self.suppressed = suppressed;
        }
    }

    fn n(start: f64, len: f64, pitch: u8, ch: u8, expr: bool) -> N {
        N {
            start,
            len,
            pitch,
            ch,
            expr,
            suppressed: true,
        }
    }

    #[test]
    fn allocator_uses_least_recently_used_free_member_channels() {
        // Out of order on purpose; an ordinary note holds channel 2 (legacy ch 3).
        let mut notes = vec![
            n(1.0, 1.0, 62, 0, true),
            n(0.0, 1.0, 60, 0, true),
            n(0.0, 4.0, 40, 2, false),
            n(0.0, 1.0, 64, 0, true),
            n(2.0, 1.0, 65, 0, true),
            n(0.0, 1.0, 36, DRUM_CHANNEL, true),
        ];
        allocate_member_channels(&mut notes);
        assert_eq!(notes[1].ch, 1); // first at 0.0 (pitch 60)
        assert_eq!(notes[3].ch, 3); // channel 2 is ordinary
        assert_eq!(notes[2].ch, 2); // ordinary note untouched
        assert_eq!(notes[5].ch, DRUM_CHANNEL);
        assert!(!notes[5].suppressed);
        // At 1.0 channels 1 and 3 are free again; the never-used channel 4 ended longest ago.
        assert_eq!(notes[0].ch, 4);
        // At 2.0: channel 5 (end -1) is older than 1/3 (end 1.0) and 4 (end 2.0).
        assert_eq!(notes[4].ch, 5);
        assert!(notes.iter().all(|x| !x.suppressed));
    }

    #[test]
    fn exhaustion_suppresses_instead_of_dropping() {
        let mut notes: Vec<N> = (0..15).map(|i| n(0.0, 1.0, 60 + i, 0, true)).collect();
        allocate_member_channels(&mut notes);
        let used: Vec<u8> = notes[..14].iter().map(|x| x.ch).collect();
        assert_eq!(used, MEMBER_CHANNELS.to_vec());
        assert_eq!(notes[14].ch, 0);
        assert!(notes[14].suppressed);
    }

    fn bytes(events: &[EventBody]) -> Vec<Vec<u8>> {
        events
            .iter()
            .flat_map(|e| {
                encode_event(e)
                    .iter()
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn seed_and_reset_match_the_legacy_bytes() {
        let mut out = Vec::new();
        let seed = Seed {
            pitch_semitones: 4.0,
            pressure: 0.0,
            timbre: 1.0,
            expression: None,
            mod_wheel: Some(-1.0),
        };
        seed_events(2, &seed, &mut |e| out.push(e));
        assert!(out.len() <= SEED_MAX_EVENTS);
        assert_eq!(
            bytes(&out),
            vec![
                vec![0xB2, 101, 0],
                vec![0xB2, 100, 0],
                vec![0xB2, 6, 48],
                vec![0xB2, 38, 0],
                vec![0xB2, 101, 127],
                vec![0xB2, 100, 127],
                // 8192 + round(4/48 * 8191) = 8875 -> LSB 0x2B, MSB 0x45
                vec![0xE2, 0x2B, 0x45],
                vec![0xD2, 64],
                vec![0xB2, 74, 127],
                vec![0xB2, 1, 0],
            ]
        );
        assert_eq!(wire_value(Dimension::Pitch, 4.0), 8875);
        assert_eq!(wire_value(Dimension::Timbre, 0.0), 64);

        out.clear();
        reset_events(2, true, true, true, &mut |e| out.push(e));
        assert_eq!(
            bytes(&out),
            vec![vec![0xD2, 0], vec![0xB2, 1, 0], vec![0xB2, 11, 127]]
        );
        out.clear();
        reset_events(2, false, false, false, &mut |e| out.push(e));
        assert!(out.is_empty());
    }
}
