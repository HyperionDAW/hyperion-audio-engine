//! Worker side of the sample bridge: a streamed audio source forwards the
//! plug-in's reader calls to the application over two pipes and waits for the answer.
//!
//! The plug-in calls `readAudioSamples` from its own threads, several at once. Each call splits
//! into requests of at most [`MAX_CHUNK_FRAMES`] frames, registers a waiter under a fresh
//! request id, writes the request (one writer at a time) and waits on its own channel for at
//! most the read timeout. One reader thread parses the answers and hands each to its waiter; an
//! answer whose waiter gave up is dropped. When the pipe ends (the application died or closed
//! it) the reader thread fails every waiter and later calls fail at once, so no call can wait
//! for an answer that will not come. Nothing here runs on the audio path.

use std::collections::HashMap;
use std::fs::File;
use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::wire::bridge::{BridgeReply, BridgeRequest, MAX_CHUNK_FRAMES};
use super::wire::{read_frame, write_frame};
use crate::ara::AraAudioSource;

enum Answer {
    Samples {
        channels: u32,
        frames: u32,
        data: Vec<f32>,
    },
    Failed,
}

#[derive(Default)]
struct Pending {
    /// The pipe ended: no answer will come.
    closed: bool,
    waiters: HashMap<u64, Sender<Answer>>,
}

/// The sandbox's end of the bridge.
pub(super) struct Bridge {
    out: Mutex<File>,
    pending: Mutex<Pending>,
    next: AtomicU64,
    timeout_ms: AtomicU32,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Bridge {
    /// Takes the two pipe ends the application duplicated into this process and starts the
    /// answer thread.
    ///
    /// # Safety
    /// `requests` and `replies` must be handle values of this process that nothing else owns
    /// (the application's `DuplicateHandle` into this process), the write and the read end of
    /// two pipes.
    pub(super) unsafe fn attach(
        requests: u64,
        replies: u64,
        timeout_ms: u32,
    ) -> std::io::Result<Arc<Self>> {
        let bad = |_| std::io::Error::from(std::io::ErrorKind::InvalidInput);
        let requests = usize::try_from(requests).map_err(bad)?;
        let replies = usize::try_from(replies).map_err(bad)?;
        // SAFETY: per the contract, owned handles that nothing else closes.
        let (out, input) = unsafe {
            (
                File::from(OwnedHandle::from_raw_handle(requests as *mut _)),
                File::from(OwnedHandle::from_raw_handle(replies as *mut _)),
            )
        };
        let bridge = Arc::new(Self {
            out: Mutex::new(out),
            pending: Mutex::new(Pending::default()),
            next: AtomicU64::new(1),
            timeout_ms: AtomicU32::new(timeout_ms),
        });
        let reader = Arc::clone(&bridge);
        std::thread::Builder::new()
            .name("hyperion ara sample answers".to_owned())
            .spawn(move || reader.answer_loop(input))?;
        Ok(bridge)
    }

    pub(super) fn set_timeout(&self, ms: u32) {
        self.timeout_ms.store(ms, Ordering::Relaxed);
    }

    fn answer_loop(&self, mut input: File) {
        while let Ok(Some(frame)) = read_frame(&mut input) {
            let Ok(reply) = BridgeReply::decode(&frame) else {
                break;
            };
            let (id, answer) = match reply {
                BridgeReply::Samples {
                    id,
                    channels,
                    frames,
                    data,
                } => (
                    id,
                    Answer::Samples {
                        channels,
                        frames,
                        data,
                    },
                ),
                BridgeReply::Failed { id, .. } => (id, Answer::Failed),
            };
            if let Some(waiter) = lock(&self.pending).waiters.remove(&id) {
                let _ = waiter.send(answer);
            }
        }
        let mut pending = lock(&self.pending);
        pending.closed = true;
        // Dropping the senders ends every wait.
        pending.waiters.clear();
    }

    fn write(&self, request: &BridgeRequest) -> bool {
        let mut out = lock(&self.out);
        write_frame(&mut *out, &request.encode()).is_ok()
    }

    /// A notice the application needs for its bookkeeping (no answer).
    fn notice(&self, request: &BridgeRequest) {
        let _ = self.write(request);
    }

    /// One chunk: the planar samples (`channels * frames`), `None` on timeout, failure or a
    /// closed bridge.
    fn chunk(
        &self,
        stream: u32,
        reader: u64,
        start: i64,
        frames: u32,
        channels: usize,
    ) -> Option<Vec<f32>> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        {
            let mut pending = lock(&self.pending);
            if pending.closed {
                return None;
            }
            pending.waiters.insert(id, tx);
        }
        let sent = self.write(&BridgeRequest::Read {
            id,
            stream,
            reader,
            start,
            frames,
        });
        let answer = if sent {
            let wait = Duration::from_millis(u64::from(self.timeout_ms.load(Ordering::Relaxed)));
            rx.recv_timeout(wait).ok()
        } else {
            None
        };
        // Late or not, nobody waits for this id any more.
        lock(&self.pending).waiters.remove(&id);
        match answer? {
            Answer::Samples {
                channels: c,
                frames: f,
                data,
            } if usize::try_from(c).ok() == Some(channels) && f == frames => Some(data),
            _ => None,
        }
    }
}

/// An audio source whose samples the application serves.
pub(super) struct StreamSource {
    pub(super) bridge: Arc<Bridge>,
    pub(super) stream: u32,
    pub(super) channels: usize,
}

impl AraAudioSource for StreamSource {
    fn channels(&self) -> usize {
        self.channels
    }

    fn read(&self, position: i64, out: &mut [&mut [f32]]) -> bool {
        self.read_for(0, position, out)
    }

    fn reader_opened(&self, reader: usize, wide: bool) {
        self.bridge.notice(&BridgeRequest::ReaderOpened {
            stream: self.stream,
            reader: reader as u64,
            wide,
        });
    }

    fn reader_closed(&self, reader: usize) {
        self.bridge.notice(&BridgeRequest::ReaderClosed {
            stream: self.stream,
            reader: reader as u64,
        });
    }

    fn read_for(&self, reader: usize, position: i64, out: &mut [&mut [f32]]) -> bool {
        let total = out.first().map_or(0, |c| c.len());
        let mut done = 0usize;
        while done < total {
            let n = (total - done).min(MAX_CHUNK_FRAMES as usize);
            let Some(start) = i64::try_from(done)
                .ok()
                .and_then(|d| position.checked_add(d))
            else {
                return false;
            };
            let frames = u32::try_from(n).unwrap_or(MAX_CHUNK_FRAMES);
            let Some(data) =
                self.bridge
                    .chunk(self.stream, reader as u64, start, frames, self.channels)
            else {
                return false;
            };
            for (channel, samples) in out.iter_mut().zip(data.chunks_exact(n)) {
                channel[done..done + n].copy_from_slice(samples);
            }
            done += n;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::IntoRawHandle as _;
    use std::time::Instant;

    /// A bridge whose far ends the test holds: (bridge, requests the worker wrote, answers the
    /// test writes).
    fn rig(timeout_ms: u32) -> (Arc<Bridge>, std::io::PipeReader, std::io::PipeWriter) {
        let (request_reader, request_writer) = std::io::pipe().unwrap();
        let (reply_reader, reply_writer) = std::io::pipe().unwrap();
        // SAFETY: the raw handles are the pipe ends just released by `into_raw_handle`, owned by
        // nothing else.
        let bridge = unsafe {
            Bridge::attach(
                request_writer.into_raw_handle() as usize as u64,
                reply_reader.into_raw_handle() as usize as u64,
                timeout_ms,
            )
        }
        .unwrap();
        (bridge, request_reader, reply_writer)
    }

    fn source(bridge: &Arc<Bridge>) -> StreamSource {
        StreamSource {
            bridge: Arc::clone(bridge),
            stream: 1,
            channels: 1,
        }
    }

    fn read(source: &StreamSource, frames: usize) -> (bool, Vec<f32>) {
        let mut buf = vec![9.0f32; frames];
        let ok = source.read_for(3, 10, &mut [buf.as_mut_slice()]);
        (ok, buf)
    }

    #[test]
    fn a_read_is_answered_per_chunk_in_order() {
        let (bridge, mut requests, mut replies) = rig(10_000);
        let src = source(&bridge);
        let frames = MAX_CHUNK_FRAMES as usize + 5;
        let reader = std::thread::spawn(move || read(&src, frames));
        let mut starts = Vec::new();
        for _ in 0..2 {
            let frame = read_frame(&mut requests).unwrap().unwrap();
            let Ok(BridgeRequest::Read {
                id,
                reader,
                start,
                frames,
                ..
            }) = BridgeRequest::decode(&frame)
            else {
                panic!("not a read");
            };
            assert_eq!(reader, 3);
            starts.push((start, frames));
            let data = vec![start as f32; frames as usize];
            let reply = BridgeReply::Samples {
                id,
                channels: 1,
                frames,
                data,
            };
            write_frame(&mut replies, &reply.encode()).unwrap();
        }
        assert_eq!(
            starts,
            [
                (10, MAX_CHUNK_FRAMES),
                (10 + i64::from(MAX_CHUNK_FRAMES), 5)
            ]
        );
        let (ok, buf) = reader.join().unwrap();
        assert!(ok);
        assert_eq!(buf[0].to_bits(), 10.0f32.to_bits());
        assert_eq!(
            buf[frames - 1].to_bits(),
            (10.0 + MAX_CHUNK_FRAMES as f32).to_bits()
        );
    }

    #[test]
    fn no_answer_fails_at_the_timeout() {
        let (bridge, _requests, _replies) = rig(200);
        let began = Instant::now();
        let (ok, _) = read(&source(&bridge), 100);
        assert!(!ok);
        let took = began.elapsed();
        assert!(
            took >= Duration::from_millis(150) && took < Duration::from_secs(5),
            "{took:?}"
        );
    }

    #[test]
    fn the_host_closing_fails_pending_and_later_reads_at_once() {
        let (bridge, mut requests, replies) = rig(60_000);
        let src = Arc::new(source(&bridge));
        let waiting: Vec<_> = (0..3)
            .map(|_| {
                let src = Arc::clone(&src);
                std::thread::spawn(move || read(&src, 10).0)
            })
            .collect();
        for _ in 0..3 {
            read_frame(&mut requests).unwrap().unwrap();
        }
        let began = Instant::now();
        drop(replies);
        for t in waiting {
            assert!(!t.join().unwrap());
        }
        assert!(began.elapsed() < Duration::from_secs(5));
        let again = Instant::now();
        assert!(!read(&src, 10).0);
        assert!(again.elapsed() < Duration::from_secs(5));
    }
}
