//! The MIDI sync output: the app's single default MIDI output port, fed by the timed sender.
//!
//! Legacy behaviour: clock
//! and transport go to the device manager's one default MIDI output; the sender writes only while
//! the mode is SendClock; before the port is replaced or closed the output is cleared, and the
//! clear waits for a send in progress, so the sender never touches a closed port.
//!
//! [`spawn_sync_sender`] starts the timed sender ([`crate::rt_sender`]) on an empty output slot;
//! [`SyncSender::set_output`] swaps the port (or clears it with `None`) from the control thread.
//! The audio callback pushes [`hyperion_midi::sync_hub::SyncClockSource`] output with
//! [`push_clock`].

use std::sync::{Arc, Mutex, PoisonError};

use hyperion_midi::clock::TimedClockMessage;
use hyperion_midi::sync_hub::SyncHub;
use hyperion_midi::sync_settings::SyncMode;
use hyperion_rt::no_alloc::note_blocking_call;

use crate::host_clock::HostClock;
use crate::rt_sender::{RtSenderProducer, RtSenderStats, RtTimedSender, TimedShort, spawn_rt_sink};
use crate::{MidiData, MidiOutputConnection, MidiPortId};

type Slot = Arc<Mutex<Option<Box<dyn MidiOutputConnection>>>>;

/// Owner of the sync sender thread and its output slot (control thread).
pub struct SyncSender {
    slot: Slot,
    sender: RtTimedSender,
}

impl core::fmt::Debug for SyncSender {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SyncSender")
            .field("port", &self.port())
            .finish_non_exhaustive()
    }
}

impl SyncSender {
    /// Replaces the output port (`None` clears it) and returns the previous connection, so the
    /// caller can close it. Waits for a send in progress. Call it before the device layer
    /// replaces or closes the port. Not for the audio thread.
    pub fn set_output(
        &self,
        output: Option<Box<dyn MidiOutputConnection>>,
    ) -> Option<Box<dyn MidiOutputConnection>> {
        note_blocking_call();
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        core::mem::replace(&mut *slot, output)
    }

    /// The current output port, if any.
    pub fn port(&self) -> Option<MidiPortId> {
        note_blocking_call();
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|o| o.port().id.clone())
    }

    /// Sender counters (sent, dropped, errors, lateness).
    pub fn stats(&self) -> &Arc<RtSenderStats> {
        self.sender.stats()
    }
}

/// Starts the sync sender with an empty output slot. Messages reach the port only while `hub`
/// is in [`SyncMode::SendClock`] and a port is set; others are discarded when due (counted as
/// handled in [`RtSenderStats::sent`], not as errors), like the old sink.
pub fn spawn_sync_sender(
    hub: SyncHub,
    clock: Arc<dyn HostClock>,
    capacity: usize,
) -> (RtSenderProducer, SyncSender) {
    let slot: Slot = Arc::new(Mutex::new(None));
    let sink_slot = slot.clone();
    let (producer, sender) = spawn_rt_sink(
        move |bytes| {
            note_blocking_call();
            let mut guard = sink_slot.lock().unwrap_or_else(PoisonError::into_inner);
            match guard.as_mut() {
                Some(output) if hub.mode() == SyncMode::SendClock => {
                    output.send(MidiData::Midi1(bytes), None)
                }
                _ => Ok(()),
            }
        },
        clock,
        capacity,
    );
    (producer, SyncSender { slot, sender })
}

/// Pushes one scheduled clock/transport message (real-time safe). Returns `false` when the
/// ring was full (counted in [`RtSenderStats::dropped`]).
pub fn push_clock(producer: &mut RtSenderProducer, message: TimedClockMessage) -> bool {
    producer.push(TimedShort {
        due_ns: message.due_ns,
        data: message.data,
        len: message.len,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtual_backend::VirtualBackend;
    use crate::{MidiBackend, SystemClock};
    use hyperion_midi::clock::{ClockBlock, constant_tempo_offset};
    use hyperion_midi::sync_settings::SyncSettings;
    use hyperion_testkit::timing::assert_eventually;

    #[test]
    fn clocks_reach_the_port_only_in_send_mode_and_port_swaps_are_safe() {
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let backend = VirtualBackend::new(clock.clone());
        let a = backend.add_device("A", false, false);
        let b = backend.add_device("B", false, false);
        let ports = backend.ports().unwrap();
        let port_of = |name: &str| {
            ports
                .iter()
                .find(|p| p.name == name && p.direction == crate::MidiDirection::Output)
                .unwrap()
                .id
                .clone()
        };
        let settings = SyncSettings {
            mode: SyncMode::SendClock,
            ..SyncSettings::default()
        };
        let (hub, _input, mut source, _events) = SyncHub::new(&settings, 16);
        let (mut producer, sender) = spawn_sync_sender(hub.clone(), clock.clone(), 256);
        assert_eq!(sender.port(), None);
        assert!(
            sender
                .set_output(Some(backend.open_output(&port_of("A")).unwrap()))
                .is_none()
        );
        assert_eq!(sender.port(), Some(port_of("A")));

        let sr = 48_000.0;
        let block = ClockBlock {
            should_roll: true,
            free_running: false,
            start_beat: 0.0,
            beats_in_block: 0.5,
            frames: 12_000,
            seek_revision: 0,
            beats_to_offset: constant_tempo_offset(120.0, sr),
        };
        let now = clock.now_ns();
        source.process_block(&block, sr, now, 0, &mut |m| {
            assert!(push_clock(&mut producer, m));
        });
        // Start + 12 clocks (half a beat).
        let mut sent_a = Vec::new();
        assert_eventually("clocks sent to A", || {
            sent_a.extend(a.take_sent());
            sent_a.len() >= 13
        });
        assert_eq!(sent_a[0].bytes, vec![0xFA]);

        // Swap to B: nothing pending goes to the closed A.
        let old = sender.set_output(Some(backend.open_output(&port_of("B")).unwrap()));
        drop(old);
        assert_eq!(sender.port(), Some(port_of("B")));
        push_clock(
            &mut producer,
            TimedClockMessage {
                due_ns: clock.now_ns(),
                data: [0xF8, 0, 0],
                len: 1,
            },
        );
        assert_eventually("clock sent to B", || !b.take_sent().is_empty());
        assert!(a.take_sent().is_empty());

        // Off: due messages are discarded, not sent.
        hub.set_mode(SyncMode::Off);
        let before = sender.stats().sent();
        push_clock(
            &mut producer,
            TimedClockMessage {
                due_ns: clock.now_ns(),
                data: [0xFC, 0, 0],
                len: 1,
            },
        );
        assert_eventually("stop processed", || sender.stats().sent() > before);
        assert!(b.take_sent().is_empty());
        assert!(sender.set_output(None).is_some());
    }
}
