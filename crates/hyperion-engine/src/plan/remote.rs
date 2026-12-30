//! Remote control of plug-in parameters by MIDI controllers.
//!
//! A mapping listens to one controller (on one channel or all) in the track's MIDI stream,
//! behind the MIDI FX chain and in front of the MPE adaptation, shapes the value with a curve
//! and moves a parameter of one insert towards it, one step per segment. The controller
//! message itself stays in the stream. A mapping without a controller adopts the first one it
//! hears and reports it through its [`RemoteLearn`] cell.
//!
//! Deliberate difference: the legacy chain wrote the value into the parameter in every block
//! once a controller had arrived, which pinned the parameter; here the insert gets a parameter
//! event only when the value changed, so the parameter stays free between controller moves.

use hyperion_core::{Event, EventBody, EventBuffer, ParamId};

use crate::session::{InsertId, RemoteCurve, RemoteLearn, RemoteMappingDesc};

impl RemoteCurve {
    /// Shapes the controller position `input` (`0..=1`); the result is clamped to `0..=1`.
    #[must_use]
    pub fn apply(self, input: f32) -> f32 {
        let shaped = match self {
            Self::Linear => input,
            Self::Invert => 1.0 - input,
            Self::Half => input * 0.5,
            Self::Double => input * 2.0,
            Self::Square => input * input,
            Self::SquareRoot => input.max(0.0).sqrt(),
            Self::Bipolar => 0.5 + (input * 2.0 - 1.0) * 0.5,
        };
        shaped.clamp(0.0, 1.0)
    }
}

/// One mapping at run time.
struct Mapping {
    /// Index of the target in the track's insert chain.
    slot: usize,
    insert: InsertId,
    param: ParamId,
    /// `0` listens to every channel, else `1..=16`.
    channel: u8,
    /// `None` while the mapping still waits for its controller.
    controller: Option<u8>,
    curve: RemoteCurve,
    smoothing_ms: f32,
    learn: RemoteLearn,
    current: f32,
    target: f32,
    /// A controller value arrived: the mapping drives its parameter from now on.
    initialised: bool,
    /// The value the insert was sent last.
    sent: Option<f32>,
}

/// The remote mappings of one track.
pub(crate) struct RemoteControl {
    mappings: Vec<Mapping>,
    /// Length of one frame in milliseconds.
    frame_ms: f64,
}

impl RemoteControl {
    /// The mappings of `descs` whose insert is in `inserts` (the track's chain in order);
    /// `None` when none is left. Not real-time safe (compile time).
    pub(crate) fn new(
        descs: &[RemoteMappingDesc],
        inserts: &[InsertId],
        sample_rate: f64,
    ) -> Option<Self> {
        let mappings: Vec<Mapping> = descs
            .iter()
            .filter_map(|desc| {
                let slot = inserts.iter().position(|id| *id == desc.insert)?;
                Some(Mapping {
                    slot,
                    insert: desc.insert,
                    param: desc.param,
                    channel: desc.channel.min(16),
                    controller: desc.controller.filter(|c| *c < 128),
                    curve: desc.curve,
                    smoothing_ms: desc.smoothing_ms,
                    learn: desc.learn.clone(),
                    current: 0.0,
                    target: 0.0,
                    initialised: false,
                    sent: None,
                })
            })
            .collect();
        let frame_ms = if sample_rate > 0.0 {
            1000.0 / sample_rate
        } else {
            0.0
        };
        (!mappings.is_empty()).then_some(Self { mappings, frame_ms })
    }

    /// Takes over the running values of the same mappings (insert and parameter) of the plan
    /// this one replaces, and the controller a still learning mapping adopted there.
    pub(crate) fn carry_from(&mut self, old: &Self) {
        for mapping in &mut self.mappings {
            let Some(before) = old
                .mappings
                .iter()
                .find(|m| m.insert == mapping.insert && m.param == mapping.param)
            else {
                continue;
            };
            if mapping.controller.is_none() {
                mapping.controller = before.controller;
                if let Some(controller) = mapping.controller {
                    mapping.learn.set(controller);
                }
            }
            if mapping.controller == before.controller && mapping.channel == before.channel {
                mapping.current = before.current;
                mapping.target = before.target;
                mapping.initialised = before.initialised;
                mapping.sent = before.sent;
            }
        }
    }

    /// Reads the controller messages of `events` (in order; the last one of a segment wins).
    /// Real-time safe.
    pub(crate) fn listen(&mut self, events: &[Event]) {
        for event in events {
            let EventBody::ControlChange {
                channel,
                controller,
                value,
            } = event.body
            else {
                continue;
            };
            let controller = controller & 0x7f;
            for mapping in &mut self.mappings {
                if mapping.channel != 0 && mapping.channel != channel.saturating_add(1) {
                    continue;
                }
                match mapping.controller {
                    Some(own) if own != controller => continue,
                    Some(_) => {}
                    None => {
                        mapping.controller = Some(controller);
                        mapping.learn.set(controller);
                    }
                }
                let position = hyperion_core::event::scale::down(value, 32, 7);
                let input = f32::from(u8::try_from(position).unwrap_or(127)) / 127.0;
                mapping.target = mapping.curve.apply(input);
                if !mapping.initialised {
                    mapping.current = mapping.target;
                    mapping.initialised = true;
                }
            }
        }
    }

    /// Moves every driven value one segment of `frames` towards its target (one pole, as the
    /// legacy block step: `alpha = segment / smoothing`, at most 1). Real-time safe.
    pub(crate) fn advance(&mut self, frames: usize) {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "a segment length in milliseconds"
        )]
        let segment_ms = (frames as f64 * self.frame_ms) as f32;
        for mapping in &mut self.mappings {
            if !mapping.initialised {
                continue;
            }
            let alpha = if mapping.smoothing_ms <= 0.0 {
                1.0
            } else {
                (segment_ms / mapping.smoothing_ms).clamp(0.0, 1.0)
            };
            mapping.current += (mapping.target - mapping.current) * alpha;
        }
    }

    /// Whether the insert at `slot` has a value waiting.
    pub(crate) fn pending(&self, slot: usize) -> bool {
        self.mappings.iter().any(|m| {
            m.slot == slot
                && m.initialised
                && m.sent
                    .is_none_or(|sent| sent.to_bits() != m.current.to_bits())
        })
    }

    /// Appends the waiting parameter events of the insert at `slot` at the start of the
    /// segment. A full buffer keeps the value waiting. Real-time safe.
    pub(crate) fn emit(&mut self, slot: usize, out: &mut EventBuffer, dropped: &mut u64) {
        for mapping in &mut self.mappings {
            if mapping.slot != slot
                || !mapping.initialised
                || mapping
                    .sent
                    .is_some_and(|sent| sent.to_bits() == mapping.current.to_bits())
            {
                continue;
            }
            let event = Event::new(
                0,
                EventBody::Param {
                    id: mapping.param,
                    value: f64::from(mapping.current),
                },
            );
            if out.push(event).is_ok() {
                mapping.sent = Some(mapping.current);
            } else {
                *dropped += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "tests")]

    use super::*;
    use hyperion_core::event::scale::up7;

    fn cc(channel: u8, controller: u8, value: u8) -> Event {
        Event::new(
            0,
            EventBody::ControlChange {
                channel,
                controller,
                value: up7(value),
            },
        )
    }

    fn desc(controller: Option<u8>, channel: u8, curve: RemoteCurve, ms: f32) -> RemoteMappingDesc {
        RemoteMappingDesc {
            insert: InsertId(7),
            param: ParamId(3),
            channel,
            controller,
            curve,
            smoothing_ms: ms,
            learn: RemoteLearn::default(),
        }
    }

    fn sent(control: &mut RemoteControl) -> Vec<f64> {
        let mut out = EventBuffer::with_capacity(8);
        let mut dropped = 0;
        control.emit(0, &mut out, &mut dropped);
        assert_eq!(dropped, 0);
        out.as_slice()
            .iter()
            .map(|e| match e.body {
                EventBody::Param { id, value } => {
                    assert_eq!(id, ParamId(3));
                    value
                }
                _ => panic!("not a parameter event"),
            })
            .collect()
    }

    #[test]
    fn curves_follow_the_legacy_formulas() {
        let at = |curve: RemoteCurve, x: f32| curve.apply(x);
        assert_eq!(at(RemoteCurve::Linear, 0.25), 0.25);
        assert_eq!(at(RemoteCurve::Invert, 0.25), 0.75);
        assert_eq!(at(RemoteCurve::Half, 1.0), 0.5);
        assert_eq!(at(RemoteCurve::Double, 0.25), 0.5);
        assert_eq!(at(RemoteCurve::Double, 0.75), 1.0);
        assert_eq!(at(RemoteCurve::Square, 0.5), 0.25);
        assert_eq!(at(RemoteCurve::SquareRoot, 0.25), 0.5);
        assert_eq!(at(RemoteCurve::Bipolar, 0.25), 0.25);
    }

    #[test]
    fn a_mapping_follows_its_controller_and_channel() {
        let descs = [desc(Some(74), 2, RemoteCurve::Linear, 0.0)];
        let mut control = RemoteControl::new(&descs, &[InsertId(7)], 1000.0).unwrap();
        // Nothing arrived: nothing is written.
        control.advance(1);
        assert!(!control.pending(0));
        assert!(sent(&mut control).is_empty());
        // Another controller, another channel: ignored.
        control.listen(&[cc(1, 7, 100), cc(0, 74, 100)]);
        control.advance(1);
        assert!(sent(&mut control).is_empty());
        // Its own: the last value of the segment, once.
        control.listen(&[cc(1, 74, 0), cc(1, 74, 127)]);
        control.advance(1);
        assert!(control.pending(0));
        assert_eq!(sent(&mut control), [1.0]);
        control.advance(1);
        assert!(!control.pending(0));
        assert!(sent(&mut control).is_empty());
    }

    #[test]
    fn smoothing_steps_towards_the_target() {
        let descs = [desc(Some(1), 0, RemoteCurve::Linear, 4.0)];
        let mut control = RemoteControl::new(&descs, &[InsertId(7)], 1000.0).unwrap();
        // The first value is taken at once.
        control.listen(&[cc(5, 1, 0)]);
        control.advance(1);
        assert_eq!(sent(&mut control), [0.0]);
        control.listen(&[cc(9, 1, 127)]);
        control.advance(1);
        assert_eq!(sent(&mut control), [0.25]);
        control.advance(1);
        assert_eq!(sent(&mut control), [0.4375]);
        // A segment as long as the smoothing time arrives.
        control.advance(4);
        assert_eq!(sent(&mut control), [1.0]);
    }

    #[test]
    fn a_learning_mapping_adopts_the_first_controller() {
        let d = desc(None, 3, RemoteCurve::Invert, 0.0);
        let learn = d.learn.clone();
        let mut control = RemoteControl::new(&[d], &[InsertId(7)], 1000.0).unwrap();
        assert_eq!(learn.learned(), None);
        // The channel filter applies while learning.
        control.listen(&[cc(0, 20, 64), cc(2, 21, 127), cc(2, 22, 0)]);
        assert_eq!(learn.learned(), Some(21));
        control.advance(1);
        // Controller 22 is not the adopted one.
        assert_eq!(sent(&mut control), [0.0]);

        // The next plan still learns by its description: it keeps the adopted controller.
        let again = desc(None, 3, RemoteCurve::Invert, 0.0);
        let learn_again = again.learn.clone();
        let mut next = RemoteControl::new(&[again], &[InsertId(7)], 1000.0).unwrap();
        next.carry_from(&control);
        assert_eq!(learn_again.learned(), Some(21));
        // The value was sent already and is not repeated.
        next.advance(1);
        assert!(sent(&mut next).is_empty());
        next.listen(&[cc(2, 22, 127), cc(2, 21, 0)]);
        next.advance(1);
        assert_eq!(sent(&mut next), [1.0]);
    }

    #[test]
    fn mappings_of_missing_inserts_are_left_out() {
        let descs = [desc(Some(1), 0, RemoteCurve::Linear, 0.0)];
        assert!(RemoteControl::new(&descs, &[InsertId(8)], 1000.0).is_none());
        assert!(RemoteControl::new(&[], &[InsertId(7)], 1000.0).is_none());
    }

    #[test]
    fn a_full_buffer_keeps_the_value_waiting() {
        let descs = [desc(Some(1), 0, RemoteCurve::Linear, 0.0)];
        let mut control = RemoteControl::new(&descs, &[InsertId(7)], 1000.0).unwrap();
        control.listen(&[cc(0, 1, 127)]);
        control.advance(1);
        let mut full = EventBuffer::with_capacity(0);
        let mut dropped = 0;
        control.emit(0, &mut full, &mut dropped);
        assert_eq!(dropped, 1);
        assert!(control.pending(0));
        assert_eq!(sent(&mut control), [1.0]);
    }
}
