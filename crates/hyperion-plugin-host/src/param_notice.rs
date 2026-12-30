//! Parameter change notices for the application: which parameters of a hosted
//! plug-in the user or the plug-in itself moved, as opposed to the values the host wrote.
//!
//! The notices are folded from the [`HostEvent`] stream every controller already delivers
//! (in-process and sandboxed alike). The VST3, CLAP and sandbox controllers fold their own
//! stream before calling the host event handler, so take the notices with
//! [`PluginController::drain_param_notices`]; it keeps working when an editor container
//! replaces the handler. A tracker of your own can also feed each event to
//! [`ParamNotices::observe`] and take the notices with [`ParamNotices::drain`].
//!
//! What the stream guarantees, per format:
//! - Values the host wrote (automation and modulation through `EventBody::Param`, and
//!   [`PluginController::set_param_value`]) are never reported, also when the plug-in reports
//!   them back quantised in the same block (an echo). An echo inside a gesture the plug-in
//!   opened on that parameter is the user's and is reported.
//! - A bulk change the plug-in announces (CLAP `rescan(VALUES)`, VST3
//!   `restartComponent(kParamValuesChanged)`, a program change) arrives as one
//!   [`HostEvent::ParamChanged`] per parameter whose value changed, leaving out parameters the
//!   host wrote since the previous bulk read.
//! - When the audio-to-control queue overflowed, [`HostEvent::ParamValuesChanged`] stands for
//!   what was lost.
//! - Gestures the plug-in opens and closes on a parameter (CLAP gesture events, VST3
//!   `beginEdit` / `endEdit`) arrive as [`ParamNotice::GestureBegin`] / [`ParamNotice::GestureEnd`]
//!   in stream order with the value notices, balanced: no second begin for an open gesture, no
//!   end without a begin, and a crash ends every open gesture.
//!
//! [`PluginController::set_param_value`]: crate::PluginController::set_param_value
//! [`PluginController::drain_param_notices`]: crate::PluginController::drain_param_notices

use std::collections::VecDeque;

use hyperion_core::ParamId;

use crate::HostEvent;

/// Why a parameter of a hosted plug-in changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamChangeOrigin {
    /// The user moved it in the plug-in's editor: the change came inside a gesture on that
    /// parameter (CLAP gesture events; VST3 `beginEdit` / `performEdit` / `endEdit`).
    Editor,
    /// The plug-in changed it by itself, outside a gesture (its own MIDI learn, a link between
    /// parameters, a program change).
    PlugIn,
}

/// A parameter change the application should know about.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamNotice {
    /// One parameter moved; `value` is normalised 0..=1 as the plug-in reports it.
    Changed {
        /// The parameter.
        id: ParamId,
        /// Its new normalised value.
        value: f64,
        /// Who moved it.
        origin: ParamChangeOrigin,
    },
    /// Changes were lost (a queue overflowed): read the values you care about again.
    ValuesChanged,
    /// The plug-in opened a gesture on the parameter (CLAP gesture begin, VST3 `beginEdit`):
    /// the user holds it in the editor. Never sent twice for an open gesture.
    GestureBegin {
        /// The parameter.
        id: ParamId,
    },
    /// The gesture on the parameter ended (CLAP gesture end, VST3 `endEdit`, or the instance
    /// crashed). Only sent for a gesture announced with [`ParamNotice::GestureBegin`].
    GestureEnd {
        /// The parameter.
        id: ParamId,
    },
}

impl ParamNotice {
    /// `true` for [`ParamNotice::GestureBegin`] and [`ParamNotice::GestureEnd`].
    #[must_use]
    pub fn is_gesture(&self) -> bool {
        matches!(self, Self::GestureBegin { .. } | Self::GestureEnd { .. })
    }
}

/// Longest backlog of value notices ([`ParamNotice::Changed`], [`ParamNotice::ValuesChanged`])
/// kept by default; beyond it one [`ParamNotice::ValuesChanged`] stands for them. Gesture notices
/// do not count and are never collapsed.
pub const DEFAULT_NOTICE_CAPACITY: usize = 256;

/// Gesture notices kept undrained before closed gestures (a begin and its end, both still
/// waiting) are forgotten. Only reached when nobody drains; open gestures always keep their begin.
const GESTURE_BACKLOG_LIMIT: usize = 4096;

/// Folds the [`HostEvent`] stream of one instance into [`ParamNotice`]s (control side).
#[derive(Debug)]
pub struct ParamNotices {
    /// Parameters with an open gesture.
    gestures: Vec<ParamId>,
    queue: VecDeque<ParamNotice>,
    /// Value notices in `queue`.
    values: usize,
    capacity: usize,
    /// A [`HostEvent::RestartRequested`] came since [`ParamNotices::take_restart_request`].
    restart: bool,
    /// A [`HostEvent::ParamsChanged`] came since [`ParamNotices::take_params_changed`].
    params_changed: bool,
    /// The instance's state may differ from the one read last
    /// ([`ParamNotices::take_state_touched`]); `true` for a new tracker.
    state_touched: bool,
}

impl Default for ParamNotices {
    fn default() -> Self {
        Self::new(DEFAULT_NOTICE_CAPACITY)
    }
}

impl ParamNotices {
    /// A tracker that keeps at most `capacity` notices (at least 1) between two drains.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            gestures: Vec::new(),
            queue: VecDeque::new(),
            values: 0,
            capacity: capacity.max(1),
            restart: false,
            params_changed: false,
            state_touched: true,
        }
    }

    /// Takes one host event of the instance, in the order the controller delivered them.
    /// Events that are not about parameter values are ignored (but for the state flag:
    /// [`ParamNotices::take_state_touched`]).
    pub fn observe(&mut self, event: &HostEvent) {
        if matches!(
            event,
            HostEvent::ParamChanged(..)
                | HostEvent::ParamValuesChanged
                | HostEvent::ParamsChanged
                | HostEvent::GestureBegin(_)
                | HostEvent::GestureEnd(_)
                | HostEvent::RestartRequested
                | HostEvent::StateDirty
        ) {
            self.state_touched = true;
        }
        match *event {
            HostEvent::GestureBegin(id) => {
                if !self.gestures.contains(&id) {
                    self.gestures.push(id);
                    self.push_gesture(ParamNotice::GestureBegin { id });
                }
            }
            HostEvent::GestureEnd(id) => {
                if let Some(i) = self.gestures.iter().position(|g| *g == id) {
                    self.gestures.remove(i);
                    self.push_gesture(ParamNotice::GestureEnd { id });
                }
            }
            HostEvent::ParamChanged(id, value) => {
                let origin = if self.gestures.contains(&id) {
                    ParamChangeOrigin::Editor
                } else {
                    ParamChangeOrigin::PlugIn
                };
                self.push(ParamNotice::Changed { id, value, origin });
            }
            HostEvent::ParamValuesChanged => self.push(ParamNotice::ValuesChanged),
            HostEvent::ParamsChanged => {
                self.params_changed = true;
                self.push(ParamNotice::ValuesChanged);
            }
            HostEvent::RestartRequested => self.restart = true,
            // A crashed instance reports nothing more: its open gestures end here.
            HostEvent::Crashed { .. } => {
                for id in std::mem::take(&mut self.gestures) {
                    self.push_gesture(ParamNotice::GestureEnd { id });
                }
            }
            _ => {}
        }
    }

    /// Hands every notice since the last call to `f`, oldest first.
    pub fn drain(&mut self, mut f: impl FnMut(ParamNotice)) {
        self.values = 0;
        while let Some(notice) = self.queue.pop_front() {
            f(notice);
        }
    }

    /// `true` once after one or more [`HostEvent::RestartRequested`] (the plug-in wants its
    /// processor deactivated and prepared again), until the next request. Kept apart from the
    /// notice queue: draining notices does not clear it.
    pub fn take_restart_request(&mut self) -> bool {
        std::mem::take(&mut self.restart)
    }

    /// `true` once after one or more [`HostEvent::ParamsChanged`] (the parameter list changed),
    /// until the next change. Kept apart from the notice queue: draining notices does not
    /// clear it.
    pub fn take_params_changed(&mut self) -> bool {
        std::mem::take(&mut self.params_changed)
    }

    /// `true` once after anything that may have changed the instance's state since the last
    /// call (and at the first call): a parameter the plug-in or its editor moved, a gesture,
    /// lost or rescanned values, a restart request or [`HostEvent::StateDirty`], and whatever
    /// the controller marks with [`ParamNotices::mark_state_touched`] (host writes, a state or
    /// preset load, an editor opening). Values the processor reports from automation do not
    /// count. Draining notices does not clear it.
    pub fn take_state_touched(&mut self) -> bool {
        std::mem::take(&mut self.state_touched)
    }

    /// Notes a change of the instance's state the event stream does not carry (the host wrote
    /// a parameter, loaded a state or a preset, opened the editor).
    pub fn mark_state_touched(&mut self) {
        self.state_touched = true;
    }

    /// `true` when no notice is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn push_gesture(&mut self, notice: ParamNotice) {
        self.queue.push_back(notice);
        if self.queue.len() - self.values > GESTURE_BACKLOG_LIMIT {
            self.forget_closed_gestures();
        }
    }

    /// Nobody drains: drops every begin whose end is also waiting, with that end. The notices
    /// stay balanced and in order; open gestures keep their begin.
    fn forget_closed_gestures(&mut self) {
        let mut forget = vec![false; self.queue.len()];
        let mut begins: Vec<(ParamId, usize)> = Vec::new();
        for (i, notice) in self.queue.iter().enumerate() {
            match *notice {
                ParamNotice::GestureBegin { id } => begins.push((id, i)),
                ParamNotice::GestureEnd { id } => {
                    if let Some(k) = begins.iter().position(|(b, _)| *b == id) {
                        let (_, j) = begins.swap_remove(k);
                        forget[j] = true;
                        forget[i] = true;
                    }
                }
                _ => {}
            }
        }
        // `retain` visits in order.
        let mut i = 0;
        self.queue.retain(|_| {
            let keep = !forget[i];
            i += 1;
            keep
        });
    }

    fn push(&mut self, notice: ParamNotice) {
        // A later value of the parameter that was changed last, for the same reason, replaces
        // it: only the last value matters.
        if let (
            Some(ParamNotice::Changed {
                id: last_id,
                value: last_value,
                origin: last_origin,
            }),
            ParamNotice::Changed { id, value, origin },
        ) = (self.queue.back_mut(), notice)
            && *last_id == id
            && *last_origin == origin
        {
            *last_value = value;
            return;
        }
        // "Read again" already waiting with no value notice after it covers this one.
        if notice == ParamNotice::ValuesChanged
            && self.queue.iter().rev().find(|n| !n.is_gesture()) == Some(&notice)
        {
            return;
        }
        if self.values >= self.capacity {
            // Overflow: every waiting value notice collapses into one "read again", where the
            // first of them was; gesture notices stay as they are.
            let first = self.queue.iter().position(|n| !n.is_gesture());
            self.queue.retain(ParamNotice::is_gesture);
            let at = first.unwrap_or(self.queue.len());
            self.queue.insert(at, ParamNotice::ValuesChanged);
            self.values = 1;
            return;
        }
        self.queue.push_back(notice);
        self.values += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_and_list_changes_are_kept_until_taken() {
        let mut n = ParamNotices::default();
        assert!(!n.take_restart_request());
        assert!(!n.take_params_changed());
        n.observe(&HostEvent::RestartRequested);
        n.observe(&HostEvent::RestartRequested);
        n.observe(&HostEvent::ParamsChanged);
        // Draining the notices leaves both flags.
        assert_eq!(drained(&mut n), [ParamNotice::ValuesChanged]);
        assert!(n.take_restart_request());
        assert!(!n.take_restart_request(), "once per request");
        assert!(n.take_params_changed());
        assert!(!n.take_params_changed());
        n.observe(&HostEvent::ParamValuesChanged);
        assert!(!n.take_params_changed(), "lost values are no list change");
    }

    #[test]
    fn the_state_flag_rises_on_plug_in_changes_and_marks_only() {
        let mut n = ParamNotices::default();
        assert!(n.take_state_touched(), "a new instance is read once");
        assert!(!n.take_state_touched());
        n.observe(&HostEvent::LatencyChanged);
        assert!(!n.take_state_touched(), "latency is no state change");
        for event in [
            HostEvent::ParamChanged(ParamId(1), 0.5),
            HostEvent::ParamValuesChanged,
            HostEvent::ParamsChanged,
            HostEvent::GestureBegin(ParamId(1)),
            HostEvent::RestartRequested,
            HostEvent::StateDirty,
        ] {
            n.observe(&event);
            assert!(n.take_state_touched(), "{event:?}");
            assert!(!n.take_state_touched(), "once per change: {event:?}");
        }
        n.observe(&HostEvent::StateDirty);
        let _ = drained(&mut n);
        let _ = n.take_restart_request();
        assert!(n.take_state_touched(), "a drain leaves the flag");
        n.mark_state_touched();
        assert!(n.take_state_touched());
    }

    fn drained(n: &mut ParamNotices) -> Vec<ParamNotice> {
        let mut out = Vec::new();
        n.drain(|x| out.push(x));
        out
    }

    fn changed(id: u32, value: f64, origin: ParamChangeOrigin) -> ParamNotice {
        ParamNotice::Changed {
            id: ParamId(id),
            value,
            origin,
        }
    }

    #[test]
    fn a_change_inside_a_gesture_is_the_editors_and_outside_the_plug_ins() {
        let mut n = ParamNotices::default();
        n.observe(&HostEvent::ParamChanged(ParamId(1), 0.2));
        n.observe(&HostEvent::GestureBegin(ParamId(1)));
        n.observe(&HostEvent::ParamChanged(ParamId(2), 0.3));
        n.observe(&HostEvent::ParamChanged(ParamId(1), 0.4));
        n.observe(&HostEvent::GestureEnd(ParamId(1)));
        n.observe(&HostEvent::ParamChanged(ParamId(1), 0.5));
        assert_eq!(
            drained(&mut n),
            [
                changed(1, 0.2, ParamChangeOrigin::PlugIn),
                begin(1),
                changed(2, 0.3, ParamChangeOrigin::PlugIn),
                changed(1, 0.4, ParamChangeOrigin::Editor),
                end(1),
                changed(1, 0.5, ParamChangeOrigin::PlugIn),
            ]
        );
        assert!(n.is_empty());
    }

    #[test]
    fn consecutive_values_of_one_parameter_keep_the_last() {
        let mut n = ParamNotices::default();
        n.observe(&HostEvent::GestureBegin(ParamId(7)));
        for v in [0.1, 0.2, 0.3] {
            n.observe(&HostEvent::ParamChanged(ParamId(7), v));
        }
        n.observe(&HostEvent::GestureEnd(ParamId(7)));
        assert_eq!(
            drained(&mut n),
            [begin(7), changed(7, 0.3, ParamChangeOrigin::Editor), end(7)]
        );
    }

    #[test]
    fn lost_values_and_list_changes_ask_for_a_read_once() {
        let mut n = ParamNotices::default();
        n.observe(&HostEvent::ParamValuesChanged);
        n.observe(&HostEvent::ParamsChanged);
        n.observe(&HostEvent::LatencyChanged);
        n.observe(&HostEvent::StateDirty);
        assert_eq!(drained(&mut n), [ParamNotice::ValuesChanged]);
    }

    #[test]
    fn an_overflowing_backlog_collapses_into_one_read() {
        let mut n = ParamNotices::new(3);
        for id in 0..10 {
            n.observe(&HostEvent::ParamChanged(ParamId(id), 0.5));
        }
        let got = drained(&mut n);
        assert_eq!(got[0], ParamNotice::ValuesChanged);
        assert!(got.len() <= 3, "{got:?}");
        // After the drain, changes are reported one by one again.
        n.observe(&HostEvent::ParamChanged(ParamId(1), 0.25));
        assert_eq!(
            drained(&mut n),
            [changed(1, 0.25, ParamChangeOrigin::PlugIn)]
        );
    }

    fn begin(id: u32) -> ParamNotice {
        ParamNotice::GestureBegin { id: ParamId(id) }
    }

    fn end(id: u32) -> ParamNotice {
        ParamNotice::GestureEnd { id: ParamId(id) }
    }

    #[test]
    fn a_crash_ends_open_gestures() {
        let mut n = ParamNotices::default();
        n.observe(&HostEvent::GestureBegin(ParamId(1)));
        n.observe(&HostEvent::GestureBegin(ParamId(2)));
        n.observe(&HostEvent::GestureEnd(ParamId(2)));
        n.observe(&HostEvent::GestureBegin(ParamId(3)));
        n.observe(&HostEvent::Crashed { restartable: true });
        n.observe(&HostEvent::ParamChanged(ParamId(1), 0.2));
        assert_eq!(
            drained(&mut n),
            [
                begin(1),
                begin(2),
                end(2),
                begin(3),
                end(1),
                end(3),
                changed(1, 0.2, ParamChangeOrigin::PlugIn),
            ]
        );
    }

    #[test]
    fn gestures_keep_stream_order_and_stay_balanced() {
        let mut n = ParamNotices::default();
        n.observe(&HostEvent::GestureEnd(ParamId(4)));
        n.observe(&HostEvent::GestureBegin(ParamId(1)));
        n.observe(&HostEvent::GestureBegin(ParamId(1)));
        n.observe(&HostEvent::ParamChanged(ParamId(1), 0.2));
        n.observe(&HostEvent::ParamChanged(ParamId(1), 0.3));
        n.observe(&HostEvent::GestureEnd(ParamId(1)));
        n.observe(&HostEvent::GestureEnd(ParamId(1)));
        n.observe(&HostEvent::ParamChanged(ParamId(1), 0.4));
        assert_eq!(
            drained(&mut n),
            [
                begin(1),
                changed(1, 0.3, ParamChangeOrigin::Editor),
                end(1),
                changed(1, 0.4, ParamChangeOrigin::PlugIn),
            ]
        );
        // A gesture open across a drain ends after it.
        n.observe(&HostEvent::GestureBegin(ParamId(2)));
        assert_eq!(drained(&mut n), [begin(2)]);
        n.observe(&HostEvent::GestureEnd(ParamId(2)));
        assert_eq!(drained(&mut n), [end(2)]);
    }

    #[test]
    fn an_overflow_keeps_every_gesture_notice() {
        let mut n = ParamNotices::new(3);
        n.observe(&HostEvent::ParamChanged(ParamId(9), 0.9));
        n.observe(&HostEvent::GestureBegin(ParamId(1)));
        // The third value notice after each collapse collapses again: 18 is the last of them.
        for id in 10..19 {
            n.observe(&HostEvent::ParamChanged(ParamId(id), 0.5));
        }
        n.observe(&HostEvent::GestureEnd(ParamId(1)));
        // Already waiting, with no value notice after it.
        n.observe(&HostEvent::ParamValuesChanged);
        assert_eq!(
            drained(&mut n),
            [ParamNotice::ValuesChanged, begin(1), end(1)]
        );
        // Gestures alone never overflow the value backlog.
        for _ in 0..10 {
            n.observe(&HostEvent::GestureBegin(ParamId(1)));
            n.observe(&HostEvent::GestureEnd(ParamId(1)));
        }
        let got = drained(&mut n);
        assert_eq!(got.len(), 20, "{got:?}");
        assert!(got.iter().all(ParamNotice::is_gesture), "{got:?}");
    }

    #[test]
    fn an_undrained_backlog_forgets_closed_gestures_only() {
        let mut n = ParamNotices::default();
        n.observe(&HostEvent::GestureBegin(ParamId(1)));
        for _ in 0..=GESTURE_BACKLOG_LIMIT {
            n.observe(&HostEvent::GestureBegin(ParamId(2)));
            n.observe(&HostEvent::GestureEnd(ParamId(2)));
        }
        let got = drained(&mut n);
        assert_eq!(got[0], begin(1), "{:?}", got.get(1));
        assert!(got.len() <= GESTURE_BACKLOG_LIMIT + 2, "{}", got.len());
        let begins = got.iter().filter(|x| **x == begin(2)).count();
        let ends = got.iter().filter(|x| **x == end(2)).count();
        assert_eq!(begins, ends);
    }
}
