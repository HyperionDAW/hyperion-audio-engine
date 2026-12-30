//! Note and MIDI events an instrument (or a MIDI-driven effect) receives with a block.
//!
//! Notes come from the host's event bus. MIDI controllers, pitch bend and channel pressure come
//! as hidden parameters the wrapper maps through `IMidiMapping` (the only way VST3 hosts send
//! them) and turns back into events here, in frame order with the notes. A block carries at most
//! 2048 events, the notes first; what a host sends beyond that is dropped, but a note off takes
//! the place of the last note on or key pressure.
//!
//! Events of an empty block (0 frames), or of a block that had to stay silent while the state was
//! loaded or saved, arrive at frame 0 of the next block, before that block's own. They count
//! towards its 2048. A restart drops them.

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum EventBody {
    /// A note starts. `velocity` is 0..=1; `tuning` is in cents; `note_id` is the host's id for
    /// the note (`-1` when it has none).
    NoteOn {
        /// MIDI channel 0..=15.
        channel: u8,
        /// MIDI key 0..=127.
        key: u8,
        /// 0..=1.
        velocity: f32,
        /// Cents.
        tuning: f32,
        /// The host's note id, or -1.
        note_id: i32,
    },
    /// A note ends (a note on with velocity 0 arrives as this, velocity 0).
    NoteOff {
        /// MIDI channel 0..=15.
        channel: u8,
        /// MIDI key 0..=127.
        key: u8,
        /// Release velocity 0..=1.
        velocity: f32,
        /// The host's note id, or -1.
        note_id: i32,
    },
    /// Polyphonic key pressure 0..=1.
    PolyPressure {
        /// MIDI channel 0..=15.
        channel: u8,
        /// MIDI key 0..=127.
        key: u8,
        /// 0..=1.
        pressure: f32,
        /// The host's note id, or -1.
        note_id: i32,
    },
    /// A MIDI control change, value 0..=1 (CC value / 127 for 7-bit sources).
    ControlChange {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Controller 0..=127.
        controller: u8,
        /// 0..=1.
        value: f32,
    },
    /// Channel pressure (aftertouch) 0..=1.
    ChannelPressure {
        /// MIDI channel 0..=15.
        channel: u8,
        /// 0..=1.
        value: f32,
    },
    /// Pitch bend -1..=1 (0 is the centre). The range in semitones is the plug-in's own setting.
    PitchBend {
        /// MIDI channel 0..=15.
        channel: u8,
        /// -1..=1.
        value: f32,
    },
}

/// One event at a frame of the block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Event {
    /// The frame offset inside the block (`< frames`).
    pub frame: u32,
    /// What happened.
    pub body: EventBody,
}

/// The controller numbers `IMidiMapping` maps per channel: CC 0..=127, then channel pressure
/// (128) and pitch bend (129), as in the VST3 `ControllerNumbers`.
pub(crate) const MIDI_SLOTS: u32 = 130;
/// The first parameter id of the wrapper's hidden MIDI parameters
/// (`MIDI_BASE + channel * MIDI_SLOTS + controller`). Plug-in parameter ids from here up to
/// `0x7FFF_FFFF` are refused.
pub(crate) const MIDI_BASE: u32 = 0x7FFF_0000;

/// A host value as a normalized one: clamped to `0..=1`, `None` when it is not a number.
pub(crate) fn unit(value: f64) -> Option<f64> {
    (!value.is_nan()).then(|| value.clamp(0.0, 1.0))
}

/// The event a hidden MIDI parameter's normalized value stands for.
#[allow(
    clippy::cast_possible_truncation,
    reason = "a normalized value in 0..=1 fits f32"
)]
pub(crate) fn midi_event(id: u32, value: f64) -> Option<EventBody> {
    let slot = id.checked_sub(MIDI_BASE)?;
    let channel = u8::try_from(slot / MIDI_SLOTS).ok().filter(|&c| c < 16)?;
    let value = unit(value)? as f32;
    Some(match slot % MIDI_SLOTS {
        128 => EventBody::ChannelPressure { channel, value },
        129 => EventBody::PitchBend {
            channel,
            value: value.mul_add(2.0, -1.0),
        },
        cc => EventBody::ControlChange {
            channel,
            controller: u8::try_from(cc).ok()?,
            value,
        },
    })
}

/// The hidden parameter id for `channel` / `controller` (`None` outside the mapped range).
pub(crate) fn midi_param_id(channels: u8, channel: i16, controller: i16) -> Option<u32> {
    let channel = u32::try_from(channel)
        .ok()
        .filter(|&c| c < u32::from(channels))?;
    let controller = u32::try_from(controller).ok().filter(|&c| c < MIDI_SLOTS)?;
    Some(MIDI_BASE + channel * MIDI_SLOTS + controller)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact expected values")]
    use super::*;

    #[test]
    fn hidden_ids_round_trip_to_events() {
        let id = midi_param_id(16, 3, 74).unwrap();
        assert_eq!(
            midi_event(id, 0.5),
            Some(EventBody::ControlChange {
                channel: 3,
                controller: 74,
                value: 0.5
            })
        );
        let bend = midi_param_id(16, 15, 129).unwrap();
        assert_eq!(
            midi_event(bend, 0.5),
            Some(EventBody::PitchBend {
                channel: 15,
                value: 0.0
            })
        );
        assert_eq!(
            midi_event(midi_param_id(1, 0, 128).unwrap(), 1.0),
            Some(EventBody::ChannelPressure {
                channel: 0,
                value: 1.0
            })
        );
        assert_eq!(midi_param_id(1, 1, 0), None, "only the channels asked for");
        assert_eq!(
            midi_param_id(16, 0, 130),
            None,
            "program change is not mapped"
        );
        assert_eq!(midi_event(42, 0.5), None);
        assert_eq!(midi_event(bend, f64::NAN), None, "not a number");
    }
}
