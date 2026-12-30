//! MIDI channel rules of plug-in lanes and the value
//! maps of their expression MIDI.
//!
//! A lane plays on its own channel ([`effective_channel`]). A note with expression of its own
//! (a curve, vibrato, or a connection to another note) cannot share that channel, because
//! pitch bend, pressure and controllers are per channel: it gets a member channel `2..=16`
//! for as long as it sounds ([`member_channels`]), the way MPE does it. Notes joined by a
//! legato connection are one voice and share one member channel.

use super::model::{LaneDesc, LaneSourceDesc};

/// "Never sent" in the last-value slots of the expression streams.
pub(crate) const UNSENT: i32 = -99_999;

/// Pitch-bend range of a member channel in semitones (set with RPN 0 before every member
/// note).
pub const MEMBER_BEND_RANGE: i32 = 48;

/// Full scale of a note's pitch curve in semitones (curve value 1).
pub const CURVE_SEMITONES: f32 = 4.0;

/// The MIDI channel `1..=16` a lane plays on: its stored 1-based channel; 0 ("unset") and
/// anything below play on channel 1, anything above 16 on 16.
#[must_use]
pub fn effective_channel(channel_id: i32) -> u8 {
    u8::try_from(channel_id.clamp(1, 16)).unwrap_or(1)
}

/// Lowest channel no lane of `lanes` that drives plug-in `generator` plays on, so a new "MIDI
/// out" lane addresses its own part of a multi-timbral plug-in; 1 when all sixteen are taken.
#[must_use]
pub fn next_free_channel(lanes: &[LaneDesc], generator: u16) -> u8 {
    let mut used = 0u32;
    for lane in lanes {
        if matches!(lane.source, LaneSourceDesc::Plugin { generator: g } if g == generator) {
            used |= 1 << effective_channel(lane.midi_channel);
        }
    }
    (1..=16u8).find(|c| used & (1 << c) == 0).unwrap_or(1)
}

/// One note for [`member_channels`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MemberNote {
    pub(crate) beat: f64,
    pub(crate) length: f64,
    /// The note has a playing curve or vibrato.
    pub(crate) expressive: bool,
}

/// Member channel of every note (`0`: none, the note plays on the lane's channel). `notes` are
/// in playing order (by beat); `links` are the enabled connections as `(from, to, legato)`
/// indices into `notes`; `plain` is the lane's own channel.
///
/// Both ends of a connection count as expressive. Legato connections join their notes into one
/// voice owned by its earliest note. Each voice takes the lowest channel of `2..=16` that is
/// not the lane's own and is free at its start, and holds it until its last note ends. A voice
/// that finds none gets 0: it stays audible on the lane's channel without its expression,
/// rather than bending a member voice that still sounds.
pub(crate) fn member_channels(
    notes: &[MemberNote],
    links: &[(usize, usize, bool)],
    plain: u8,
) -> Vec<u8> {
    let count = notes.len();
    let mut groups: Vec<usize> = (0..count).collect();
    let mut expressive: Vec<bool> = notes.iter().map(|n| n.expressive).collect();
    let root = |groups: &[usize], mut index: usize| {
        while groups[index] != index {
            index = groups[index];
        }
        index
    };
    for &(from, to, legato) in links {
        if from >= count || to >= count {
            continue;
        }
        expressive[from] = true;
        expressive[to] = true;
        if legato {
            let (a, b) = (root(&groups, from), root(&groups, to));
            // The earlier note owns the voice; pointing the later root at the earlier one
            // also keeps a cyclic connection graph from looping.
            groups[a.max(b)] = a.min(b);
        }
    }
    let mut ends = vec![0.0f64; count];
    for (index, note) in notes.iter().enumerate() {
        if expressive[index] {
            let group = root(&groups, index);
            ends[group] = ends[group].max(note.beat + note.length.max(0.0));
        }
    }
    let mut busy_until = [-1.0f64; 17];
    let mut channels = vec![0u8; count];
    for index in 0..count {
        if !expressive[index] || root(&groups, index) != index {
            continue;
        }
        for channel in 2..=16u8 {
            let slot = usize::from(channel);
            if channel == plain || busy_until[slot] > notes[index].beat + 1.0e-8 {
                continue;
            }
            channels[index] = channel;
            busy_until[slot] = ends[index];
            break;
        }
    }
    (0..count)
        .map(|index| {
            if expressive[index] {
                channels[root(&groups, index)]
            } else {
                0
            }
        })
        .collect()
}

/// The member channel a note may use on its plug-in, given what already sounds there: the
/// channel its pattern gave it (`member`) when nothing else uses it, else the lowest free one
/// of `2..=16`, else 0. `used` has bit `c` set for every channel `c` (1-based) taken on the
/// plug-in: the ordinary channels of the lanes driving it and the channels of held notes.
/// Channel 1 (the zone's master channel) is never handed out.
pub(crate) fn claim_member(member: u8, used: u32) -> u8 {
    if !(2..=16).contains(&member) {
        return 0;
    }
    let used = used | 0b10;
    if used & (1 << member) == 0 {
        return member;
    }
    (2..=16u8).find(|c| used & (1 << c) == 0).unwrap_or(0)
}

#[allow(clippy::cast_possible_truncation, reason = "clamped to 14 bits first")]
fn wheel(value: f32) -> i32 {
    if value.is_finite() {
        value.clamp(0.0, 16_383.0) as i32
    } else {
        8192
    }
}

#[allow(clippy::cast_possible_truncation, reason = "clamped to 7 bits first")]
fn seven(value: f32) -> i32 {
    if value.is_finite() {
        value.clamp(0.0, 127.0) as i32
    } else {
        0
    }
}

/// Wheel value of a pitch curve at note start (curve value `-1..=1` is ±4 semitones on the
/// ±48 range).
pub(crate) fn seed_bend(value: f32) -> i32 {
    wheel((8192.0 + value * (CURVE_SEMITONES / 48.0) * 8191.0).round_ties_even())
}

/// 7-bit value of a pressure / timbre / controller curve at note start (`-1..=1` to
/// `0..=127`).
pub(crate) fn seed_controller(value: f32) -> i32 {
    seven(((value + 1.0) * 0.5 * 127.0).round_ties_even())
}

/// Wheel value of a running pitch curve: the curve, the distance to the held key of a legato
/// voice (`offset` semitones) and the note's vibrato (semitones).
pub(crate) fn curve_bend(value: f32, offset: f32, vibrato: f32) -> i32 {
    wheel(
        (8192.0
            + value * (CURVE_SEMITONES / 48.0) * 8191.0
            + offset * (8192.0 / 48.0)
            + vibrato * (8191.0 / 48.0))
            .trunc(),
    )
}

/// 7-bit value of a running pressure / timbre / controller curve.
pub(crate) fn curve_controller(value: f32) -> i32 {
    seven(((value + 1.0) * 0.5 * 127.0).trunc())
}

/// Wheel value of vibrato alone (semitones).
pub(crate) fn vibrato_bend(semitones: f32) -> i32 {
    wheel((8192.0 + semitones * (8191.0 / 48.0)).round_ties_even())
}

/// Wheel value of a connection glide: `progress` `0..=1` of `semitones` to the target note.
pub(crate) fn glide_bend(progress: f32, semitones: f32, amount: f32) -> i32 {
    wheel((8192.0 + progress * semitones * (8192.0 / 48.0) * amount).trunc())
}

/// 7-bit value of a connection glide on pressure, timbre or a controller.
pub(crate) fn glide_controller(progress: f32, amount: f32) -> i32 {
    seven((progress * 127.0 * amount).trunc())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin_lane(generator: u16, channel: i32) -> LaneDesc {
        LaneDesc {
            source: LaneSourceDesc::Plugin { generator },
            midi_channel: channel,
            ..LaneDesc::default()
        }
    }

    fn note(beat: f64, length: f64, expressive: bool) -> MemberNote {
        MemberNote {
            beat,
            length,
            expressive,
        }
    }

    #[test]
    fn lane_channels() {
        assert_eq!(effective_channel(0), 1);
        assert_eq!(effective_channel(1), 1);
        assert_eq!(effective_channel(5), 5);
        assert_eq!(effective_channel(40), 16);
        assert_eq!(effective_channel(-3), 1);
    }

    #[test]
    fn a_new_midi_out_lane_gets_the_lowest_free_channel() {
        // The source lane is unset (channel 1): the first MIDI out lane gets 2.
        let mut lanes = vec![plugin_lane(7, 0)];
        assert_eq!(next_free_channel(&lanes, 7), 2);
        lanes.push(plugin_lane(7, 2));
        assert_eq!(next_free_channel(&lanes, 7), 3);
        // Lanes of another plug-in and lanes that are no plug-in do not count.
        lanes.push(plugin_lane(8, 3));
        lanes.push(LaneDesc {
            midi_channel: 3,
            ..LaneDesc::default()
        });
        assert_eq!(next_free_channel(&lanes, 7), 3);
        assert_eq!(next_free_channel(&lanes, 8), 1);
        assert_eq!(next_free_channel(&lanes, 9), 1);
        // All sixteen taken: back to 1.
        let full: Vec<LaneDesc> = (1..=16).map(|c| plugin_lane(7, c)).collect();
        assert_eq!(next_free_channel(&full, 7), 1);
    }

    #[test]
    fn expressive_notes_get_member_channels() {
        // Plain notes stay on the lane's channel.
        let notes = [
            note(0.0, 1.0, false),
            note(0.0, 1.0, true),
            note(0.5, 1.0, true),
        ];
        assert_eq!(member_channels(&notes, &[], 1), [0, 2, 3]);
        // The lane's own channel is skipped.
        assert_eq!(member_channels(&notes, &[], 2), [0, 3, 4]);
        // A channel is free again when its note has ended.
        let notes = [
            note(0.0, 1.0, true),
            note(1.0, 1.0, true),
            note(1.5, 1.0, true),
        ];
        assert_eq!(member_channels(&notes, &[], 1), [2, 2, 3]);
    }

    #[test]
    fn connected_notes_are_expressive_and_legato_shares_the_channel() {
        let notes = [
            note(0.0, 1.0, false),
            note(1.0, 1.0, false),
            note(1.5, 1.0, false),
            note(4.0, 1.0, false),
        ];
        // Legato 0 -> 1: one voice on one channel until note 1 ends; note 2 overlaps it.
        let links = [(0, 1, true), (2, 3, false)];
        assert_eq!(member_channels(&notes, &links, 1), [2, 2, 3, 2]);
        // A chain and a cycle are one voice.
        let links = [(0, 1, true), (1, 2, true), (2, 0, true)];
        assert_eq!(member_channels(&notes, &links, 1), [2, 2, 2, 0]);
        // Links to notes that are not there are ignored.
        assert_eq!(member_channels(&notes, &[(0, 9, true)], 1), [0, 0, 0, 0]);
    }

    #[test]
    fn the_sixteenth_overlapping_voice_gets_none() {
        let notes: Vec<MemberNote> = (0..16).map(|_| note(0.0, 4.0, true)).collect();
        let channels = member_channels(&notes, &[], 1);
        assert_eq!(
            channels[..15],
            [2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
        assert_eq!(channels[15], 0);
        // With the lane on channel 5 only fourteen are left.
        let channels = member_channels(&notes, &[], 5);
        assert_eq!(channels.iter().filter(|c| **c == 0).count(), 2);
        assert!(!channels.contains(&5));
    }

    #[test]
    fn a_member_is_moved_when_its_channel_is_taken_on_the_plug_in() {
        assert_eq!(claim_member(3, 0), 3);
        // Channel 3 is another lane's ordinary channel: the lowest free member instead.
        assert_eq!(claim_member(3, 1 << 3), 2);
        assert_eq!(claim_member(3, (1 << 3) | (1 << 2)), 4);
        // Nothing free, or no member asked for.
        assert_eq!(claim_member(3, 0x1_fffc), 0);
        assert_eq!(claim_member(0, 0), 0);
        assert_eq!(claim_member(1, 0), 0);
    }

    #[test]
    fn value_maps() {
        assert_eq!(seed_bend(0.0), 8192);
        // Full curve: 4 of 48 semitones.
        assert_eq!(seed_bend(1.0), 8875);
        assert_eq!(seed_bend(-1.0), 7509);
        assert_eq!(seed_controller(-1.0), 0);
        assert_eq!(seed_controller(0.0), 64);
        assert_eq!(seed_controller(1.0), 127);
        assert_eq!(curve_controller(0.0), 63);
        assert_eq!(curve_bend(0.0, 0.0, 0.0), 8192);
        // A legato voice held a fifth below its current note.
        assert_eq!(curve_bend(0.0, 7.0, 0.0), 9386);
        assert_eq!(curve_bend(0.0, 0.0, 1.0), 8362);
        assert_eq!(curve_bend(0.0, 60.0, 0.0), 16_383);
        assert_eq!(vibrato_bend(-0.5), 8107);
        assert_eq!(glide_bend(0.5, 12.0, 1.0), 9216);
        assert_eq!(glide_bend(1.0, -12.0, 0.5), 7168);
        assert_eq!(glide_controller(0.5, 1.0), 63);
        assert_eq!(glide_controller(2.0, 1.0), 127);
        assert_eq!(seed_bend(f32::NAN), 8192);
    }
}
