//! Plugin-delay-compensation delay lines.
//!
//! One [`AudioDelay`] exists per *source bus* whose signal reaches at least one consumer with a
//! delay. It records that bus's recent history; every delayed consumer reads its own tap. Because
//! the line stores history rather than "a delay", it stays valid when tap lengths change, and it
//! can be carried into a new plan unchanged (no click on unchanged paths).
//!
//! Silence is tracked so idle delayed paths cost nothing: once a full ring of silence has been
//! written, pushes of silent blocks are skipped and taps that only cover silence report so.

use std::collections::VecDeque;

use hyperion_core::{AudioView, Event};

use crate::buffers::Parts;

/// Multi-tap history ring for one source bus (planar, channel-major).
pub(crate) struct AudioDelay {
    data: Box<[f32]>,
    channels: usize,
    cap: usize,
    /// Physical index of the next write.
    write: usize,
    /// Frames written since creation.
    written: u64,
    /// Absolute position (exclusive) of the end of the last non-silent block.
    loud_until: u64,
    /// Every sample in the ring is zero.
    all_zero: bool,
}

impl AudioDelay {
    /// A zeroed line with `channels` channels holding `cap` frames of history. Off the audio thread.
    pub fn new(channels: usize, cap: usize) -> Self {
        let mut data = vec![0.0f32; channels * cap.max(1)].into_boxed_slice();
        // Pre-fault: `vec![0.0; n]` may be backed by lazily mapped zero pages.
        data.fill(0.0);
        Self {
            data,
            channels,
            cap: cap.max(1),
            write: 0,
            written: 0,
            loud_until: 0,
            all_zero: true,
        }
    }

    /// Frames of history.
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Channel count.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Appends one block. `None` (or missing channels) records silence. `frames <= capacity`.
    pub fn push(&mut self, src: Option<&AudioView<'_>>, frames: usize) {
        let frames = frames.min(self.cap);
        let start = self.write;
        let first = frames.min(self.cap - start);
        match src {
            Some(view) => {
                for ch in 0..self.channels {
                    let base = ch * self.cap;
                    let (a, b) = self.data[base..base + self.cap].split_at_mut(start);
                    match view.get_channel(ch) {
                        Some(s) => {
                            let s = &s[..frames.min(s.len())];
                            let n1 = first.min(s.len());
                            b[..n1].copy_from_slice(&s[..n1]);
                            a[..s.len() - n1].copy_from_slice(&s[n1..]);
                        }
                        None => {
                            b[..first].fill(0.0);
                            a[..frames - first].fill(0.0);
                        }
                    }
                }
                self.all_zero = false;
                self.written += frames as u64;
                self.loud_until = self.written;
            }
            None => {
                if !self.all_zero {
                    for ch in 0..self.channels {
                        let base = ch * self.cap;
                        let (a, b) = self.data[base..base + self.cap].split_at_mut(start);
                        b[..first].fill(0.0);
                        a[..frames - first].fill(0.0);
                    }
                }
                self.written += frames as u64;
                if self.loud_until + self.cap as u64 <= self.written {
                    self.all_zero = true;
                }
            }
        }
        self.write = (start + frames) % self.cap;
    }

    /// Physical start of the window `delay` frames behind the block just pushed, or `None` if the
    /// window only covers silence. Requires `delay + frames <= capacity` (clamped otherwise).
    pub fn tap(&self, delay: usize, frames: usize) -> Option<usize> {
        let frames = frames.min(self.cap);
        let delay = delay.min(self.cap - frames);
        let start_abs = self.written.saturating_sub((frames + delay) as u64);
        if self.loud_until <= start_abs {
            return None;
        }
        Some((self.write + self.cap - frames - delay) % self.cap)
    }

    /// Channel `ch` of the window starting at physical index `start`.
    pub fn parts(&self, ch: usize, start: usize, frames: usize) -> Option<Parts<'_>> {
        if ch >= self.channels {
            return None;
        }
        let ring = &self.data[ch * self.cap..(ch + 1) * self.cap];
        let frames = frames.min(self.cap);
        if start + frames <= self.cap {
            Some((&ring[start..start + frames], &[]))
        } else {
            Some((&ring[start..], &ring[..start + frames - self.cap]))
        }
    }

    /// Takes over the history of `old` (same source bus in the previous plan). Lines of identical
    /// shape are swapped (O(1)); otherwise the most recent frames are copied. Real-time safe.
    pub fn adopt(&mut self, old: &mut AudioDelay) {
        if old.channels == self.channels && old.cap == self.cap {
            core::mem::swap(self, old);
            return;
        }
        let keep = old.cap.min(self.cap);
        self.data.fill(0.0);
        for ch in 0..self.channels.min(old.channels) {
            // Oldest-to-newest: the `keep` frames ending at old.write.
            let src_start = (old.write + old.cap - keep) % old.cap;
            if let Some((a, b)) = old.parts(ch, src_start, keep) {
                let dst = &mut self.data[ch * self.cap..ch * self.cap + keep];
                dst[..a.len()].copy_from_slice(a);
                dst[a.len()..].copy_from_slice(b);
            }
        }
        self.write = keep % self.cap;
        self.written = old.written;
        self.loud_until = old.loud_until;
        self.all_zero = old.all_zero;
    }

    /// Forgets all history (the line then reads as silence). Real-time safe; zeroes the ring
    /// unless it is already silent (at most capacity × channels samples).
    pub fn clear(&mut self) {
        if !self.all_zero {
            self.data.fill(0.0);
            self.all_zero = true;
        }
        self.loud_until = 0;
    }
}

impl core::fmt::Debug for AudioDelay {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AudioDelay")
            .field("channels", &self.channels)
            .field("capacity", &self.cap)
            .field("written", &self.written)
            .finish()
    }
}

/// FIFO of delayed events for one event connection. Events enter in due order (block order, then
/// frame order), so a queue suffices.
#[derive(Debug)]
pub(crate) struct EventDelay {
    queue: VecDeque<(u64, Event)>,
    cap: usize,
}

impl EventDelay {
    /// A queue holding at most `cap` pending events. Off the audio thread.
    pub fn new(cap: usize) -> Self {
        Self {
            queue: VecDeque::with_capacity(cap),
            cap,
        }
    }

    /// Queues `event` for absolute frame `due`. Returns `false` (event dropped) when full.
    pub fn push(&mut self, due: u64, event: Event) -> bool {
        if self.queue.len() >= self.cap {
            return false;
        }
        self.queue.push_back((due, event));
        true
    }

    /// Pops the next event due before absolute frame `end`.
    pub fn pop_due(&mut self, end: u64) -> Option<(u64, Event)> {
        if self.queue.front().is_some_and(|(due, _)| *due < end) {
            self.queue.pop_front()
        } else {
            None
        }
    }

    /// Takes over pending events of `old` (O(1) swap). Real-time safe.
    pub fn adopt(&mut self, old: &mut EventDelay) {
        core::mem::swap(self, old);
    }

    /// Drops all pending events (no deallocation). Real-time safe.
    pub fn clear(&mut self) {
        self.queue.clear();
    }

    /// Shifts every pending due frame by `delta` (wrapping): moves the queue to another clock.
    /// Real-time safe.
    pub fn rebase(&mut self, delta: u64) {
        for (due, _) in &mut self.queue {
            *due = due.wrapping_add(delta);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use hyperion_core::AudioBuffer;

    fn ramp_block(start: f32, frames: usize) -> AudioBuffer {
        let mut b = AudioBuffer::new(1, frames);
        for (i, s) in b.channel_mut(0).iter_mut().enumerate() {
            *s = start + i as f32;
        }
        b
    }

    fn read(line: &AudioDelay, delay: usize, frames: usize) -> Vec<f32> {
        match line.tap(delay, frames) {
            None => vec![0.0; frames],
            Some(start) => {
                let (a, b) = line.parts(0, start, frames).unwrap();
                a.iter().chain(b).copied().collect()
            }
        }
    }

    #[test]
    fn taps_reproduce_history_across_wraps() {
        let mut line = AudioDelay::new(1, 13);
        let mut t = 1.0;
        let mut out = Vec::new();
        for block in [3usize, 5, 4, 2, 5, 5, 1, 4] {
            let src = ramp_block(t, block);
            line.push(Some(&src.view()), block);
            out.extend(read(&line, 7, block));
            t += block as f32;
        }
        // Signal is 1, 2, 3, ...; delayed by 7 it is 0 (x7) then 1, 2, ...
        let expected: Vec<f32> = (0..out.len())
            .map(|i| if i < 7 { 0.0 } else { (i - 6) as f32 })
            .collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn silence_is_tracked() {
        let mut line = AudioDelay::new(1, 8);
        assert!(line.tap(2, 4).is_none());
        let src = ramp_block(1.0, 4);
        line.push(Some(&src.view()), 4);
        line.push(None, 4);
        assert!(
            line.tap(2, 4).is_some(),
            "window reaches back into the loud block"
        );
        line.push(None, 4);
        assert!(line.tap(2, 4).is_none());
        assert!(line.all_zero, "a full ring of silence was written");
    }

    #[test]
    fn adopt_copies_recent_history_into_a_bigger_line() {
        let mut old = AudioDelay::new(1, 6);
        let src = ramp_block(1.0, 4);
        old.push(Some(&src.view()), 4);
        let src = ramp_block(5.0, 4);
        old.push(Some(&src.view()), 4);
        let mut new = AudioDelay::new(1, 10);
        new.adopt(&mut old);
        let src = ramp_block(9.0, 2);
        new.push(Some(&src.view()), 2);
        // Window of 2 frames delayed by 6: positions 3..5 of the signal 1..10 -> 3, 4.
        assert_eq!(read(&new, 6, 2), vec![3.0, 4.0]);
        assert_eq!(read(&new, 0, 2), vec![9.0, 10.0]);
    }

    #[test]
    fn event_delay_is_fifo_and_bounded() {
        let mut q = EventDelay::new(2);
        let ev = Event::new(
            0,
            hyperion_core::EventBody::Midi1 {
                bytes: [0xF8, 0, 0],
                len: 1,
            },
        );
        assert!(q.push(10, ev));
        assert!(q.push(20, ev));
        assert!(!q.push(30, ev));
        assert!(q.pop_due(10).is_none());
        assert_eq!(q.pop_due(11).unwrap().0, 10);
        assert!(q.pop_due(20).is_none());
        assert_eq!(q.pop_due(64).unwrap().0, 20);
    }
}
