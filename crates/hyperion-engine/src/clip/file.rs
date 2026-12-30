//! Clip sources backed by audio files: [`FileClipSource`] streams (or keeps resident) a file
//! through the hyperion-audio-file [`ClipStreamer`] disk threads.

use core::sync::atomic::{AtomicU64, Ordering};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyperion_audio_file::{
    AudioFileError, AudioFileInfo, ClipStreamer, OpenOptions, ResidentAudio,
};
use hyperion_core::{AudioBuffer, AudioViewMut};

use super::{ClipReader, ReadStatus, SourceInfo, UnderrunDeclick};
use crate::session::ClipSource;

/// A clip source reading an audio file through a shared [`ClipStreamer`].
///
/// [`FileClipSource::new`] opens the file once (so a missing or unreadable file is reported at
/// load time) and keeps that reader for the first plan that uses the clip. A resident file also
/// keeps its decoded audio: later plans read it from memory without touching the file system
/// (a session compile opens one reader per clip, so this is most of its cost). A streamed file
/// is opened again for each later plan, by a disk thread and only when the plan plays that
/// reader (the running one usually moves over): opening a plan's readers never waits for the
/// disk. One that cannot be opened again plays as silence and is counted in
/// [`FileClipSource::open_failures`].
///
/// A resident source does not notice when its file changes on disk: it keeps playing the audio
/// decoded in [`FileClipSource::new`]. Whoever builds sessions picks up a changed file by
/// building a new source for it (the app's media cache compares the file's modification time
/// and length on every build and opens a changed file again).
pub struct FileClipSource {
    streamer: Arc<ClipStreamer>,
    path: PathBuf,
    file: AudioFileInfo,
    info: SourceInfo,
    first: Mutex<Option<hyperion_audio_file::ClipReader>>,
    /// The decoded audio of a resident file, shared by every reader of this source.
    resident: Option<Arc<ResidentAudio>>,
    failures: Arc<AtomicU64>,
}

impl core::fmt::Debug for FileClipSource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FileClipSource")
            .field("path", &self.path)
            .field("info", &self.info)
            .field("failures", &self.failures.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

fn source_info(info: &AudioFileInfo) -> SourceInfo {
    SourceInfo {
        sample_rate: f64::from(info.sample_rate),
        channels: usize::from(info.channels),
        frames: info.frames.unwrap_or(0),
    }
}

impl FileClipSource {
    /// Opens `path` with `options`. Not real-time safe (resident clips are decoded here).
    ///
    /// # Errors
    /// The decoder error when the file cannot be opened.
    pub fn new(
        streamer: Arc<ClipStreamer>,
        path: impl Into<PathBuf>,
        options: OpenOptions,
    ) -> Result<Self, AudioFileError> {
        let path = path.into();
        let reader = streamer.open(&path, options)?;
        Ok(Self {
            info: source_info(reader.info()),
            file: reader.info().clone(),
            resident: reader.resident(),
            streamer,
            path,
            first: Mutex::new(Some(reader)),
            failures: Arc::new(AtomicU64::new(0)),
        })
    }

    /// The file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Readers that could not be opened again (they play silence).
    pub fn open_failures(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }
}

impl ClipSource for FileClipSource {
    fn is_resident(&self) -> bool {
        self.resident.is_some()
    }

    fn info(&self) -> SourceInfo {
        self.info
    }

    fn open(&self) -> Box<dyn ClipReader> {
        // Locks and allocates: never on an audio thread.
        hyperion_rt::no_alloc::note_blocking_call();
        let first = self.first.lock().ok().and_then(|mut slot| slot.take());
        let reader = match (first, &self.resident) {
            (Some(first), _) => first,
            (None, Some(audio)) => {
                hyperion_audio_file::ClipReader::from_resident(Arc::clone(audio))
            }
            (None, None) => {
                self.streamer
                    .reopen(&self.path, self.file.clone(), Arc::clone(&self.failures))
            }
        };
        Box::new(StreamedReader::new(reader))
    }
}

/// Engine [`ClipReader`] over a hyperion-audio-file reader. A streaming underrun is shaped by
/// an [`UnderrunDeclick`]: the missing frames fall from the last real sample instead of
/// dropping to silence, and the audio after them fades in.
struct StreamedReader {
    reader: hyperion_audio_file::ClipReader,
    /// One frame that [`ClipReader::ready`] reads into.
    probe: AudioBuffer,
    declick: UnderrunDeclick,
}

/// Distance between the frames [`StreamedReader`] probes in a range: smaller than any block a
/// streamer loads at once, so no block of the range is skipped.
const PROBE_STEP: usize = 1024;
/// Most frames one readiness check covers (a longer range is checked up to here).
const PROBE_SPAN: usize = 16 * PROBE_STEP;

impl StreamedReader {
    fn new(reader: hyperion_audio_file::ClipReader) -> Self {
        let channels = usize::from(reader.info().channels).max(1);
        Self {
            reader,
            probe: AudioBuffer::new(channels, 1),
            declick: UnderrunDeclick::new(),
        }
    }

    /// `true` when source frame `position` is loaded (or outside the file).
    fn frame_loaded(&mut self, position: i64) -> bool {
        !self
            .reader
            .read(position, &mut self.probe.view_mut())
            .underrun
    }
}

impl ClipReader for StreamedReader {
    fn info(&self) -> SourceInfo {
        source_info(self.reader.info())
    }

    fn read(&mut self, position: i64, out: &mut AudioViewMut<'_>) -> ReadStatus {
        let status = self.reader.read(position, out);
        let status = ReadStatus {
            valid_frames: status.valid_frames,
            underrun: status.underrun,
        };
        self.declick.process(position, out, status);
        status
    }

    fn hint(&mut self, position: i64, rate: f64, _looping: bool) {
        self.reader
            .hint(u64::try_from(position.max(0)).unwrap_or(0), rate, None);
    }

    fn ready(&mut self, position: i64, frames: usize) -> bool {
        if self.reader.is_resident() || frames == 0 {
            return true;
        }
        // The streamer has no query for "is this range loaded" that the audio thread may
        // call, so single frames are read instead: the last frame of the range, then every
        // `PROBE_STEP`th one from the end back to the first. The first frame is read last,
        // which leaves the streamer's playhead at the start of the range: that is where the
        // disk threads load next.
        let span = frames.min(PROBE_SPAN);
        let mut ready = true;
        let mut offset = span - 1;
        loop {
            let at = position.saturating_add(i64::try_from(offset).unwrap_or(i64::MAX));
            ready &= self.frame_loaded(at);
            if offset == 0 {
                break;
            }
            offset = offset.saturating_sub(PROBE_STEP);
        }
        ready
    }

    fn wait_ready(&mut self, position: i64, frames: usize, timeout: Duration) -> bool {
        self.reader.wait_ready(position, frames, timeout)
    }
}
