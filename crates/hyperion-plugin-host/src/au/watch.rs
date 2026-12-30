//! Finds what the user (or the unit itself) changed in an Audio Unit: version 2 units tell a
//! host about parameter changes only through run-loop listeners, so the controller compares the
//! unit's values from its idle instead. Values the host wrote are never reported
//! ([`mark_written`]); a change while the unit's window is open counts as the user's hand and
//! gets a gesture around it, which ends once the value rests.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// Most parameters read in one idle; a unit with more is read in turns.
const READ_AT_ONCE: usize = 128;
/// A hand moves a few parameters at a time; more changing together is a preset or a link.
const HAND: usize = 4;
/// How long a value rests before its gesture ends.
pub(super) const REST: Duration = Duration::from_millis(300);
/// Reads after a host write that still take the unit's answer as the host's: the write may
/// reach the unit only in its next render.
const SETTLE: u8 = 2;

/// Notes that the host writes the parameter. Any thread, lock-free; call it before and after
/// the write.
pub(super) fn mark_written(flag: &AtomicU8) {
    flag.store(SETTLE, Ordering::Release);
}

/// What a read found, by parameter index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Change {
    /// The host wrote it (the unit's window may show an old value).
    Host(usize),
    /// The user took hold of it.
    Begin(usize),
    /// Its new plain value.
    Value(usize, f32),
    /// The user let go.
    End(usize),
}

/// The values seen last and the open gestures of one instance (main thread).
#[derive(Debug)]
pub(super) struct Watch {
    /// The parameters worth reading (the host may write them), by index.
    watched: Vec<usize>,
    /// The value seen last of every parameter; NaN: none yet.
    known: Vec<f32>,
    /// Where in `watched` the next turn starts.
    next: usize,
    /// The parameters of the current read.
    turn: Vec<usize>,
    /// Open gestures: the parameter and when it moved last.
    held: Vec<(usize, Instant)>,
}

impl Watch {
    /// Watches the `watched` ones of `count` parameters.
    pub(super) fn new(count: usize, watched: Vec<usize>) -> Self {
        Self {
            watched,
            known: vec![f32::NAN; count],
            next: 0,
            turn: Vec::new(),
            held: Vec::new(),
        }
    }

    /// The parameters to read now: every held one and the next few of the others.
    pub(super) fn turn(&mut self) -> &[usize] {
        self.turn.clear();
        self.turn.extend(self.held.iter().map(|(i, _)| *i));
        for _ in 0..self.watched.len().min(READ_AT_ONCE) {
            let index = self.watched[self.next % self.watched.len()];
            self.next = (self.next + 1) % self.watched.len();
            if !self.turn.contains(&index) {
                self.turn.push(index);
            }
        }
        &self.turn
    }

    /// Every watched parameter, for a read after the host changed the whole state.
    pub(super) fn all(&mut self) -> &[usize] {
        self.turn.clone_from(&self.watched);
        &self.turn
    }

    /// Takes the `values` of the parameters [`Self::turn`] or [`Self::all`] named. `written`
    /// has one flag per parameter; `user`: the unit's window is open.
    pub(super) fn take(
        &mut self,
        values: &[f32],
        written: &[AtomicU8],
        user: bool,
        now: Instant,
    ) -> Vec<Change> {
        let mut changes = Vec::new();
        let mut moved = Vec::new();
        for (&index, &value) in self.turn.iter().zip(values) {
            let (Some(known), Some(flag)) = (self.known.get_mut(index), written.get(index)) else {
                continue;
            };
            if flag.load(Ordering::Acquire) > 0 {
                // Only this side counts down, the writers set it to `SETTLE`: never below 0.
                flag.fetch_sub(1, Ordering::AcqRel);
                *known = value;
                changes.push(Change::Host(index));
            } else if value.is_finite() && value.to_bits() != known.to_bits() {
                let first = known.is_nan();
                *known = value;
                if !first {
                    moved.push((index, value));
                }
            }
        }
        let user = user && moved.len() <= HAND;
        for (index, value) in moved {
            if let Some((_, last)) = self.held.iter_mut().find(|(i, _)| *i == index) {
                *last = now;
            } else if user {
                self.held.push((index, now));
                changes.push(Change::Begin(index));
            }
            changes.push(Change::Value(index, value));
        }
        self.held.retain(|(index, last)| {
            let holds = now.saturating_duration_since(*last) < REST;
            if !holds {
                changes.push(Change::End(*index));
            }
            holds
        });
        changes
    }

    /// When the first open gesture ends, if nothing moves until then.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.held.iter().map(|(_, last)| *last + REST).min()
    }

    /// Forgets the open gestures and returns their parameters (the unit crashed).
    pub(super) fn let_go(&mut self) -> Vec<usize> {
        self.held.drain(..).map(|(index, _)| index).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(count: usize) -> Vec<AtomicU8> {
        (0..count).map(|_| AtomicU8::new(0)).collect()
    }

    #[test]
    fn a_hand_on_one_parameter_is_a_gesture_that_ends_when_it_rests() {
        let written = flags(2);
        let mut watch = Watch::new(2, vec![0, 1]);
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        assert_eq!(watch.turn(), [0, 1]);
        assert_eq!(watch.take(&[0.0, 1.0], &written, true, start), []);
        watch.turn();
        assert_eq!(
            watch.take(&[0.5, 1.0], &written, true, at(10)),
            [Change::Begin(0), Change::Value(0, 0.5)]
        );
        assert_eq!(watch.deadline(), Some(at(10) + REST));
        // Still the same hand; the held parameter is read first, once.
        assert_eq!(watch.turn(), [0, 1]);
        assert_eq!(
            watch.take(&[0.75, 1.0], &written, true, at(200)),
            [Change::Value(0, 0.75)]
        );
        watch.turn();
        assert_eq!(watch.take(&[0.75, 1.0], &written, true, at(400)), []);
        watch.turn();
        assert_eq!(
            watch.take(&[0.75, 1.0], &written, true, at(500)),
            [Change::End(0)]
        );
        assert_eq!(watch.deadline(), None);
    }

    #[test]
    fn what_the_host_wrote_and_what_came_without_a_window_opens_no_gesture() {
        let written = flags(1);
        let mut watch = Watch::new(1, vec![0]);
        let now = Instant::now();
        watch.turn();
        watch.take(&[0.0], &written, true, now);
        mark_written(&written[0]);
        // The unit rounds the value, and takes it only at the second read.
        for value in [0.0, 0.49] {
            watch.turn();
            assert_eq!(watch.take(&[value], &written, true, now), [Change::Host(0)]);
        }
        watch.turn();
        assert_eq!(watch.take(&[0.49], &written, true, now), []);
        watch.turn();
        assert_eq!(
            watch.take(&[0.9], &written, false, now),
            [Change::Value(0, 0.9)]
        );
        // A value that is no number is not a change.
        watch.turn();
        assert_eq!(watch.take(&[f32::NAN], &written, true, now), []);
    }

    #[test]
    fn many_at_once_are_a_preset_and_a_large_unit_is_read_in_turns() {
        let count = READ_AT_ONCE + 10;
        let written = flags(count);
        let mut watch = Watch::new(count, (0..count).collect());
        let now = Instant::now();
        assert_eq!(watch.all().len(), count);
        assert_eq!(watch.take(&vec![0.0; count], &written, true, now), []);
        assert_eq!(watch.turn().len(), READ_AT_ONCE);
        let changes = watch.take(&vec![1.0; READ_AT_ONCE], &written, true, now);
        assert_eq!(changes.len(), READ_AT_ONCE);
        assert!(
            changes
                .iter()
                .all(|c| matches!(c, Change::Value(_, v) if *v > 0.5))
        );
        let rest: Vec<usize> = watch.turn()[..10].to_vec();
        assert_eq!(rest, (READ_AT_ONCE..count).collect::<Vec<_>>());
        // Nothing to watch: nothing to read.
        assert!(Watch::new(3, Vec::new()).turn().is_empty());
    }
}
