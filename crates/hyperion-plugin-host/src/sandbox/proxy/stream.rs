//! The application side of the sample bridge: providers for streamed
//! audio sources and the threads that serve the sandbox's reads.
//!
//! Layout: one thread reads the bridge's request pipe and routes every request to the thread of
//! its stream (a request for an unknown stream is answered with a failure); each stream has a
//! thread of its own that owns its [`AraSampleProvider`] and handles that stream's requests in
//! arrival order, so reads and reader notices of one reader never overtake each other and a
//! provider that stalls delays only its own source. Answers go out through one locked writer.
//! None of this is on the audio path and none of it runs on the caller's thread: the main thread
//! may sit in a control call while the plug-in reads.

use std::collections::HashMap;
use std::io::PipeWriter;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};

use windows_sys::Win32::Foundation::HANDLE;

use crate::sandbox::shm::duplicate_into;
use crate::sandbox::wire::bridge::{
    BridgeReply, BridgeRequest, MAX_CHUNK_FRAMES, MAX_STREAM_CHANNELS,
};
use crate::sandbox::wire::{read_frame, write_frame};

/// Why a provider could not deliver a range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AraSampleError(pub String);

impl std::fmt::Display for AraSampleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "audio source samples: {}", self.0)
    }
}

impl std::error::Error for AraSampleError {}

impl From<&str> for AraSampleError {
    fn from(text: &str) -> Self {
        Self(text.to_owned())
    }
}

impl From<String> for AraSampleError {
    fn from(text: String) -> Self {
        Self(text)
    }
}

/// The samples of one streamed audio source, served to a sandboxed plug-in
/// ([`SandboxAra::create_audio_source_streamed`](super::SandboxAra::create_audio_source_streamed)).
///
/// The provider lives on a thread of its own (it is `Send`, not `Sync`) and gets one request at
/// a time, in the order the plug-in made them. It is dropped when the source is destroyed, the
/// [`SandboxAra`](super::SandboxAra) is dropped or the sandbox ends. A call that does not return
/// within the read timeout makes the plug-in's read fail; the call itself is not interrupted,
/// so a provider should not block for long.
pub trait AraSampleProvider: Send {
    /// Fills one slice per channel (all of the same length, at most
    /// [`MAX_CHUNK_FRAMES`](crate::sandbox::wire::bridge::MAX_CHUNK_FRAMES)) with the samples
    /// from `start_sample` on, on behalf of `reader`. The range lies inside the source
    /// (`0..sample_count`); the sandbox's read fails when this returns an error.
    ///
    /// # Errors
    /// [`AraSampleError`] when the range cannot be delivered.
    fn read(
        &mut self,
        reader: u64,
        start_sample: i64,
        out: &mut [&mut [f32]],
    ) -> Result<(), AraSampleError>;

    /// The plug-in created a reader (`wide`: it asked for 64-bit samples). Before its first
    /// read.
    fn reader_opened(&mut self, _reader: u64, _wide: bool) {}

    /// The plug-in destroyed a reader; no read of it follows.
    fn reader_closed(&mut self, _reader: u64) {}
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum Job {
    Read {
        id: u64,
        reader: u64,
        start: i64,
        frames: u32,
    },
    Opened {
        reader: u64,
        wide: bool,
    },
    Closed {
        reader: u64,
    },
}

type Streams = Arc<Mutex<HashMap<u32, Sender<Job>>>>;
type Replies = Arc<Mutex<PipeWriter>>;

/// The bridge of one sandboxed document.
pub(super) struct SampleBridge {
    streams: Streams,
    replies: Replies,
    next_stream: u32,
}

impl Drop for SampleBridge {
    fn drop(&mut self) {
        // Ends every stream thread (and drops its provider) once its queue is empty.
        lock(&self.streams).clear();
    }
}

impl SampleBridge {
    /// Makes the two pipes, gives the sandbox `process`'s ends and starts the request thread.
    /// Returns the bridge and the handle values in the sandbox (requests write end, replies
    /// read end).
    pub(super) fn open(process: HANDLE) -> std::io::Result<(Self, u64, u64)> {
        let (request_reader, request_writer) = std::io::pipe()?;
        let (reply_reader, reply_writer) = std::io::pipe()?;
        // SAFETY: the pipe ends are handles of this process we own, and `process` is the
        // sandbox's process handle with duplicate access.
        let (theirs_w, theirs_r) = unsafe {
            use std::os::windows::io::AsRawHandle as _;
            (
                duplicate_into(request_writer.as_raw_handle() as HANDLE, process)?,
                duplicate_into(reply_reader.as_raw_handle() as HANDLE, process)?,
            )
        };
        // Our copies of the sandbox's ends close here, so the ends only the sandbox holds
        // report its death (and ours) as a broken pipe.
        drop(request_writer);
        drop(reply_reader);
        let streams: Streams = Arc::default();
        let replies: Replies = Arc::new(Mutex::new(reply_writer));
        let (route, out) = (Arc::clone(&streams), Arc::clone(&replies));
        std::thread::Builder::new()
            .name("hyperion ara sample requests".to_owned())
            .spawn(move || route_requests(request_reader, &route, &out))?;
        Ok((
            Self {
                streams,
                replies,
                next_stream: 0,
            },
            theirs_w,
            theirs_r,
        ))
    }

    /// Starts the thread of a stream; returns its id.
    pub(super) fn register(
        &mut self,
        provider: Box<dyn AraSampleProvider>,
        channels: u16,
        sample_count: i64,
    ) -> std::io::Result<u32> {
        if channels == 0 || u32::from(channels) > MAX_STREAM_CHANNELS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "channel count",
            ));
        }
        self.next_stream += 1;
        let stream = self.next_stream;
        let (tx, rx) = channel();
        let out = Arc::clone(&self.replies);
        std::thread::Builder::new()
            .name(format!("hyperion ara samples {stream}"))
            .spawn(move || serve(provider, usize::from(channels), sample_count, &rx, &out))?;
        lock(&self.streams).insert(stream, tx);
        Ok(stream)
    }

    /// Ends a stream (its provider is dropped when its thread has finished the request it is
    /// on).
    pub(super) fn unregister(&mut self, stream: u32) {
        lock(&self.streams).remove(&stream);
    }
}

fn reply(out: &Replies, message: &BridgeReply) -> bool {
    write_frame(&mut *lock(out), &message.encode()).is_ok()
}

fn route_requests(mut input: std::io::PipeReader, streams: &Streams, out: &Replies) {
    while let Ok(Some(frame)) = read_frame(&mut input) {
        let Ok(request) = BridgeRequest::decode(&frame) else {
            return;
        };
        let (stream, job, id) = match request {
            BridgeRequest::Read {
                id,
                stream,
                reader,
                start,
                frames,
            } => (
                stream,
                Job::Read {
                    id,
                    reader,
                    start,
                    frames,
                },
                Some(id),
            ),
            BridgeRequest::ReaderOpened {
                stream,
                reader,
                wide,
            } => (stream, Job::Opened { reader, wide }, None),
            BridgeRequest::ReaderClosed { stream, reader } => {
                (stream, Job::Closed { reader }, None)
            }
        };
        let sender = lock(streams).get(&stream).cloned();
        let delivered = sender.is_some_and(|s| s.send(job).is_ok());
        if !delivered
            && let Some(id) = id
            && !reply(
                out,
                &BridgeReply::Failed {
                    id,
                    reason: "no such stream".to_owned(),
                },
            )
        {
            return;
        }
    }
}

fn serve(
    mut provider: Box<dyn AraSampleProvider>,
    channels: usize,
    sample_count: i64,
    jobs: &Receiver<Job>,
    out: &Replies,
) {
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Opened { reader, wide } => {
                let _ = catch_unwind(AssertUnwindSafe(|| provider.reader_opened(reader, wide)));
            }
            Job::Closed { reader } => {
                let _ = catch_unwind(AssertUnwindSafe(|| provider.reader_closed(reader)));
            }
            Job::Read {
                id,
                reader,
                start,
                frames,
            } => {
                let answer = match read_chunk(
                    provider.as_mut(),
                    channels,
                    sample_count,
                    reader,
                    start,
                    frames,
                ) {
                    Ok(data) => BridgeReply::Samples {
                        id,
                        channels: u32::try_from(channels).unwrap_or(0),
                        frames,
                        data,
                    },
                    Err(reason) => BridgeReply::Failed { id, reason },
                };
                if !reply(out, &answer) {
                    return;
                }
            }
        }
    }
}

fn read_chunk(
    provider: &mut dyn AraSampleProvider,
    channels: usize,
    sample_count: i64,
    reader: u64,
    start: i64,
    frames: u32,
) -> Result<Vec<f32>, String> {
    if frames > MAX_CHUNK_FRAMES {
        return Err(format!("{frames} frames in one request"));
    }
    let n = frames as usize;
    let end = i64::from(frames)
        .checked_add(start)
        .ok_or_else(|| "range overflows".to_owned())?;
    if start < 0 || end > sample_count {
        return Err(format!(
            "range {start}..{end} is outside the source's {sample_count} samples"
        ));
    }
    let mut data = vec![0.0f32; channels * n];
    if n == 0 {
        return Ok(data);
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut views: Vec<&mut [f32]> = data.chunks_mut(n).collect();
        provider.read(reader, start, &mut views)
    }));
    match result {
        Ok(Ok(())) => Ok(data),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("the provider panicked".to_owned()),
    }
}
