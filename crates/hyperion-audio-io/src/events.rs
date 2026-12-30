//! Delivery of [`StreamEvent`]s on a dedicated non-real-time thread.
//!
//! The device thread (or a driver's own thread) never blocks or allocates to report an
//! event: it bumps atomic counters (xruns) and sets atomic flags (callback panic, device lost,
//! driver requests). Non-real-time producers (fault injection, hot-plug notifications) push into a
//! queue.
//! A dispatcher thread per stream polls both every few milliseconds (or immediately when woken by
//! a queue push) and calls the user's handler.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle, Thread};
use std::time::Duration;

use crate::{AudioIoError, StreamEvent, StreamEventHandler};

/// How often the dispatcher polls the real-time counters.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Upper bound of xrun events emitted per counter and poll; the rest follows on later polls.
const MAX_XRUN_EVENTS_PER_POLL: u64 = 256;

/// Shared between the device thread, non-real-time producers and the dispatcher.
#[derive(Debug, Default)]
pub(crate) struct EventHub {
    queue: Mutex<VecDeque<StreamEvent>>,
    xrun_duplex: AtomicU64,
    xrun_input: AtomicU64,
    xrun_output: AtomicU64,
    clock_stalls: AtomicU64,
    flags: AtomicU32,
    new_buffer_frames: AtomicU32,
    new_sample_rate: AtomicU32,
    shutdown: AtomicBool,
    dispatcher: Mutex<Option<Thread>>,
}

impl EventHub {
    /// Queues an event from a non-real-time thread and wakes the dispatcher. Locks (marked
    /// through [`lock`]); device threads use the `rt_*` reporters instead.
    pub(crate) fn post(&self, event: StreamEvent) {
        lock(&self.queue).push_back(event);
        self.wake();
    }

    /// Reports an xrun from the device thread. Real-time safe (one atomic increment).
    pub(crate) fn rt_xrun(&self, input: bool, output: bool) {
        let counter = match (input, output) {
            (true, true) => &self.xrun_duplex,
            (true, false) => &self.xrun_input,
            (false, true) => &self.xrun_output,
            (false, false) => return,
        };
        counter.fetch_add(1, Ordering::Release);
    }

    /// Reports a [`StreamEvent::ClockStalled`] from the device thread. Real-time safe (one atomic
    /// increment).
    #[allow(dead_code)] // reported by the WASAPI backend (Windows)
    pub(crate) fn rt_clock_stall(&self) {
        self.clock_stalls.fetch_add(1, Ordering::Release);
    }

    /// Reports a callback panic from the device thread. Real-time safe.
    pub(crate) fn rt_panicked(&self) {
        self.rt_flag(RtFlag::CallbackPanicked);
    }

    /// Reports a condition from a real-time or driver thread. Repeated reports before the
    /// dispatcher runs coalesce into one event. Real-time safe (one atomic or).
    pub(crate) fn rt_flag(&self, flag: RtFlag) {
        self.flags.fetch_or(flag as u32, Ordering::AcqRel);
    }

    /// Reports a driver-initiated period size change. Real-time safe.
    #[allow(dead_code)] // for backends whose driver reports it
    pub(crate) fn rt_buffer_size_changed(&self, frames: u32) {
        self.new_buffer_frames.store(frames, Ordering::Release);
        self.rt_flag(RtFlag::BufferSizeChanged);
    }

    /// Reports a driver-initiated sample-rate change. Real-time safe.
    #[allow(dead_code)] // for backends whose driver reports it
    pub(crate) fn rt_sample_rate_changed(&self, sample_rate: u32) {
        self.new_sample_rate.store(sample_rate, Ordering::Release);
        self.rt_flag(RtFlag::SampleRateChanged);
    }

    fn wake(&self) {
        if let Some(thread) = lock(&self.dispatcher).as_ref() {
            thread.unpark();
        }
    }
}

/// Conditions a real-time or driver thread can report through [`EventHub::rt_flag`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum RtFlag {
    /// [`StreamEvent::CallbackPanicked`].
    CallbackPanicked = 1,
    /// [`StreamEvent::DeviceLost`].
    DeviceLost = 1 << 1,
    /// [`StreamEvent::ResetRequested`].
    ResetRequested = 1 << 2,
    /// [`StreamEvent::LatencyChanged`].
    LatencyChanged = 1 << 3,
    /// [`StreamEvent::BufferSizeChanged`] (value in `new_buffer_frames`).
    BufferSizeChanged = 1 << 4,
    /// [`StreamEvent::SampleRateChanged`] (value in `new_sample_rate`).
    SampleRateChanged = 1 << 5,
}

/// Owns the dispatcher thread; dropping it delivers pending events and joins the thread.
#[derive(Debug)]
pub(crate) struct EventDispatcher {
    hub: Arc<EventHub>,
    thread: Option<JoinHandle<()>>,
}

impl EventDispatcher {
    /// Starts the dispatcher thread for `hub`. Not real-time safe.
    pub(crate) fn spawn(
        hub: Arc<EventHub>,
        handler: StreamEventHandler,
    ) -> Result<Self, AudioIoError> {
        let thread_hub = Arc::clone(&hub);
        let thread = thread::Builder::new()
            .name("hyperion-audio-events".into())
            .spawn(move || dispatch_loop(&thread_hub, &handler))
            .map_err(|err| AudioIoError::Backend {
                code: i64::from(err.raw_os_error().unwrap_or(-1)),
                message: format!("cannot start the audio event thread: {err}"),
            })?;
        *lock(&hub.dispatcher) = Some(thread.thread().clone());
        Ok(Self {
            hub,
            thread: Some(thread),
        })
    }
}

impl Drop for EventDispatcher {
    fn drop(&mut self) {
        self.hub.shutdown.store(true, Ordering::Release);
        self.hub.wake();
        if let Some(thread) = self.thread.take() {
            // Dropped by its own handler: the thread cannot wait for itself. It ends after the call.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

#[derive(Default)]
struct Seen {
    duplex: u64,
    input: u64,
    output: u64,
    clock_stalls: u64,
}

fn dispatch_loop(hub: &EventHub, handler: &StreamEventHandler) {
    let mut seen = Seen::default();
    loop {
        let shutting_down = hub.shutdown.load(Ordering::Acquire);
        deliver(hub, handler, &mut seen, shutting_down);
        if shutting_down {
            return;
        }
        thread::park_timeout(POLL_INTERVAL);
    }
}

fn deliver(hub: &EventHub, handler: &StreamEventHandler, seen: &mut Seen, drain_all: bool) {
    let emit = |event: StreamEvent| {
        // A panicking handler must not take the dispatcher down with it.
        let _ = catch_unwind(AssertUnwindSafe(|| handler(event)));
    };
    let limit = if drain_all {
        u64::MAX
    } else {
        MAX_XRUN_EVENTS_PER_POLL
    };
    for (counter, last, input, output) in [
        (&hub.xrun_duplex, &mut seen.duplex, true, true),
        (&hub.xrun_input, &mut seen.input, true, false),
        (&hub.xrun_output, &mut seen.output, false, true),
    ] {
        let now = counter.load(Ordering::Acquire);
        let count = now.saturating_sub(*last).min(limit);
        for _ in 0..count {
            emit(StreamEvent::Xrun { input, output });
        }
        *last += count;
    }
    let now = hub.clock_stalls.load(Ordering::Acquire);
    let count = now.saturating_sub(seen.clock_stalls).min(limit);
    for _ in 0..count {
        emit(StreamEvent::ClockStalled);
    }
    seen.clock_stalls += count;
    let flags = hub.flags.swap(0, Ordering::AcqRel);
    let set = |flag: RtFlag| flags & flag as u32 != 0;
    if set(RtFlag::CallbackPanicked) {
        emit(StreamEvent::CallbackPanicked);
    }
    if set(RtFlag::DeviceLost) {
        emit(StreamEvent::DeviceLost);
    }
    if set(RtFlag::ResetRequested) {
        emit(StreamEvent::ResetRequested);
    }
    if set(RtFlag::SampleRateChanged) {
        emit(StreamEvent::SampleRateChanged {
            sample_rate: hub.new_sample_rate.load(Ordering::Acquire),
        });
    }
    if set(RtFlag::BufferSizeChanged) {
        emit(StreamEvent::BufferSizeChanged {
            frames: hub.new_buffer_frames.load(Ordering::Acquire),
        });
    }
    if set(RtFlag::LatencyChanged) {
        emit(StreamEvent::LatencyChanged);
    }
    let queued: Vec<StreamEvent> = lock(&hub.queue).drain(..).collect();
    for event in queued {
        emit(event);
    }
}

/// Locks `mutex`, ignoring poisoning. Every lock of the crate goes through here (the event
/// queue, backend registries), so it is marked as a
/// blocking call: inside an `RtScope` the RT checks count it (real-time rules, checks).
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    hyperion_rt::no_alloc::note_blocking_call();
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn collector() -> (StreamEventHandler, mpsc::Receiver<StreamEvent>) {
        let (tx, rx) = mpsc::channel();
        (
            Box::new(move |event| {
                let _ = tx.send(event);
            }),
            rx,
        )
    }

    #[test]
    fn delivers_rt_counters_and_queued_events() {
        let hub = Arc::new(EventHub::default());
        let (handler, rx) = collector();
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), handler).unwrap();
        hub.rt_xrun(true, true);
        hub.rt_xrun(false, true);
        hub.rt_xrun(false, false);
        hub.rt_panicked();
        hub.post(StreamEvent::DeviceLost);
        let timeout = Duration::from_secs(30);
        let mut events = Vec::new();
        for _ in 0..4 {
            events.push(rx.recv_timeout(timeout).unwrap());
        }
        drop(dispatcher);
        assert!(events.contains(&StreamEvent::Xrun {
            input: true,
            output: true
        }));
        assert!(events.contains(&StreamEvent::Xrun {
            input: false,
            output: true
        }));
        assert!(events.contains(&StreamEvent::CallbackPanicked));
        assert!(events.contains(&StreamEvent::DeviceLost));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn clock_stalls_are_delivered_once_each() {
        let hub = Arc::new(EventHub::default());
        let (handler, rx) = collector();
        hub.rt_clock_stall();
        hub.rt_clock_stall();
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), handler).unwrap();
        drop(dispatcher);
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            events,
            [StreamEvent::ClockStalled, StreamEvent::ClockStalled]
        );
    }

    #[test]
    fn rt_flags_coalesce_and_carry_values() {
        let hub = Arc::new(EventHub::default());
        let (handler, rx) = collector();
        hub.rt_flag(RtFlag::DeviceLost);
        hub.rt_flag(RtFlag::DeviceLost);
        hub.rt_flag(RtFlag::ResetRequested);
        hub.rt_flag(RtFlag::LatencyChanged);
        hub.rt_buffer_size_changed(256);
        hub.rt_sample_rate_changed(96_000);
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), handler).unwrap();
        drop(dispatcher);
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            events,
            [
                StreamEvent::DeviceLost,
                StreamEvent::ResetRequested,
                StreamEvent::SampleRateChanged {
                    sample_rate: 96_000
                },
                StreamEvent::BufferSizeChanged { frames: 256 },
                StreamEvent::LatencyChanged,
            ]
        );
    }

    #[test]
    fn drop_drains_pending_events() {
        let hub = Arc::new(EventHub::default());
        let (handler, rx) = collector();
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), handler).unwrap();
        for _ in 0..1000 {
            hub.rt_xrun(true, false);
        }
        hub.post(StreamEvent::ResetRequested);
        drop(dispatcher);
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            events
                .iter()
                .filter(|e| **e
                    == StreamEvent::Xrun {
                        input: true,
                        output: false
                    })
                .count(),
            1000
        );
        assert!(events.contains(&StreamEvent::ResetRequested));
    }

    /// An application may close the stream from its event handler, so on the dispatcher thread
    /// itself.
    #[test]
    fn the_handler_may_drop_its_own_dispatcher() {
        let hub = Arc::new(EventHub::default());
        let slot: Arc<Mutex<Option<EventDispatcher>>> = Arc::default();
        let (tx, rx) = mpsc::channel();
        let own = Arc::clone(&slot);
        let handler: StreamEventHandler = Box::new(move |event| {
            let taken = lock(&own).take();
            drop(taken);
            let _ = tx.send(event);
        });
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), handler).unwrap();
        *lock(&slot) = Some(dispatcher);
        hub.post(StreamEvent::DeviceLost);
        let timeout = Duration::from_secs(10);
        assert_eq!(rx.recv_timeout(timeout), Ok(StreamEvent::DeviceLost));
        // The thread ends by itself; the handler, and the sender in it, go with it.
        assert_eq!(
            rx.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn panicking_handler_does_not_stop_delivery() {
        let hub = Arc::new(EventHub::default());
        let (tx, rx) = mpsc::channel();
        let handler: StreamEventHandler = Box::new(move |event| {
            if event == StreamEvent::DevicesChanged {
                panic!("handler bug");
            }
            let _ = tx.send(event);
        });
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), handler).unwrap();
        hub.post(StreamEvent::DevicesChanged);
        hub.post(StreamEvent::LatencyChanged);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)).unwrap(),
            StreamEvent::LatencyChanged
        );
        drop(dispatcher);
    }
}
