//! Parameter edits from the main thread to the audio thread.
//!
//! Edits travel through a wait-free SPSC queue. When an editor floods the host faster than the
//! audio thread drains the queue, the edits that do not fit wait on the main-thread side,
//! coalesced per parameter (latest value wins), and are sent oldest first as soon as there is
//! room. Newer edits never overtake waiting ones, so the audio thread always ends on the latest
//! value of every parameter. The sender counts what entered the queue so that the owner can tell,
//! against the receiver's count, whether edits are still in flight.

use hyperion_rt::spsc::Producer;

/// An edit addressed to one parameter.
pub(crate) trait QueuedChange: Copy {
    /// Parameter the edit belongs to.
    fn param(&self) -> u32;
}

/// Main-thread sending side of the edit queue.
pub(crate) struct ParamSender<T> {
    producer: Producer<T>,
    waiting: Vec<T>,
    /// Edits that entered the queue so far.
    pushed: u64,
}

impl<T> core::fmt::Debug for ParamSender<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ParamSender")
            .field("waiting", &self.waiting.len())
            .field("pushed", &self.pushed)
            .finish_non_exhaustive()
    }
}

impl<T: QueuedChange> ParamSender<T> {
    /// Sends through `producer`.
    pub(crate) fn new(producer: Producer<T>) -> Self {
        Self {
            producer,
            waiting: Vec::new(),
            pushed: 0,
        }
    }

    /// Queues an edit; when the queue is full it waits (coalesced) for [`Self::flush`].
    pub(crate) fn send(&mut self, change: T) {
        self.flush();
        if self.waiting.is_empty() && self.producer.push(change).is_ok() {
            self.pushed = self.pushed.wrapping_add(1);
            return;
        }
        let param = change.param();
        if let Some(waiting) = self.waiting.iter_mut().find(|c| c.param() == param) {
            *waiting = change;
        } else {
            self.waiting.push(change);
        }
    }

    /// Moves waiting edits into the queue, oldest first, while there is room.
    pub(crate) fn flush(&mut self) {
        if self.waiting.is_empty() {
            return;
        }
        let producer = &mut self.producer;
        let sent = self
            .waiting
            .iter()
            .take_while(|&&c| producer.push(c).is_ok())
            .count();
        self.waiting.drain(..sent);
        self.pushed = self.pushed.wrapping_add(sent as u64);
    }

    /// Edits still waiting for room.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Takes the edits still waiting for room (oldest first, one per parameter), for delivery by
    /// another route.
    pub(crate) fn take_waiting(&mut self) -> Vec<T> {
        core::mem::take(&mut self.waiting)
    }

    /// Number of edits that entered the queue so far.
    pub(crate) fn pushed(&self) -> u64 {
        self.pushed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Edit(u32, f64);

    impl QueuedChange for Edit {
        fn param(&self) -> u32 {
            self.0
        }
    }

    #[test]
    fn overflow_is_coalesced_and_sent_in_order() {
        let (producer, mut consumer) = hyperion_rt::spsc::channel(2);
        let mut sender = ParamSender::new(producer);
        sender.send(Edit(1, 0.1));
        sender.send(Edit(2, 0.2));
        sender.send(Edit(1, 0.3));
        sender.send(Edit(3, 0.4));
        sender.send(Edit(1, 0.5));
        assert_eq!(sender.waiting(), 2, "param 1 coalesced, param 3 waiting");
        assert_eq!(consumer.pop(), Some(Edit(1, 0.1)));
        sender.send(Edit(2, 0.6));
        assert_eq!(consumer.pop(), Some(Edit(2, 0.2)));
        assert_eq!(consumer.pop(), Some(Edit(1, 0.5)));
        sender.flush();
        assert_eq!(consumer.pop(), Some(Edit(3, 0.4)));
        assert_eq!(consumer.pop(), Some(Edit(2, 0.6)));
        assert_eq!(consumer.pop(), None);
        assert_eq!(sender.waiting(), 0);
        assert_eq!(sender.pushed(), 5);
    }

    #[test]
    fn waiting_edits_can_be_taken() {
        let (producer, mut consumer) = hyperion_rt::spsc::channel(1);
        let mut sender = ParamSender::new(producer);
        sender.send(Edit(1, 0.1));
        sender.send(Edit(2, 0.2));
        sender.send(Edit(1, 0.3));
        assert_eq!(sender.take_waiting(), vec![Edit(2, 0.2), Edit(1, 0.3)]);
        assert_eq!(sender.waiting(), 0);
        assert_eq!(consumer.pop(), Some(Edit(1, 0.1)));
        sender.flush();
        assert_eq!(consumer.pop(), None);
        assert_eq!(sender.pushed(), 1);
    }
}
