//! The capture itself: the queue between the device callback and the writer thread.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::fs::File;
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use hyperion_audio_file::{
    AudioEncoder, Dither, EncoderConfig, FileFormat, Metadata, SampleEncoding, WavEncoder,
};
use hyperion_core::{AudioBuffer, AudioView};
use hyperion_rt::spsc::{self, Consumer, Producer};

use super::OUTPUT_CAPTURE_ENV;

/// Audio the queue between the device callback and the writer holds, in seconds. Long walks
/// on a busy machine (debug builds, many sessions) stall the writer thread for seconds at a
/// time; 30 s of stereo f32 is about 11 MB at 48 kHz, allocated once when the capture starts.
pub const QUEUE_SECONDS: usize = 30;

/// Channels of the capture file.
const CHANNELS: usize = 2;
/// Frames the writer moves per round.
const WRITER_BLOCK: usize = 8192;
/// How long the writer sleeps when the queue is empty.
const WRITER_POLL: Duration = Duration::from_millis(10);
/// Header patches per second of captured audio.
const CHECKPOINTS_PER_SECOND: u64 = 4;

/// Real-time engines that asked for a capture in this process (numbers the files).
static OPENED: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Default)]
struct Stats {
    /// Frames the writer put into the file.
    written: AtomicU64,
    /// Frames the callback left out because the queue was full.
    dropped: AtomicU64,
    /// The writer gave up on an I/O error.
    failed: AtomicBool,
}

/// What a capture has done so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputCaptureStatus {
    /// The WAV file.
    pub path: PathBuf,
    /// Frames in the file.
    pub frames: u64,
    /// Frames left out because the writer fell behind.
    pub dropped_frames: u64,
    /// The writer stopped on an I/O error.
    pub failed: bool,
}

/// Device-callback half: copies finished blocks into the queue.
#[derive(Debug)]
pub struct OutputCaptureRt {
    queue: Producer<f32>,
    stats: Arc<Stats>,
}

impl OutputCaptureRt {
    /// Queues the first `frames` frames of `output` (channel 1 and 2; a mono output is written
    /// to both). A block that does not fit whole is counted as dropped. Real-time safe: no
    /// allocation, no lock, no wait.
    pub fn push(&mut self, output: &AudioView<'_>, frames: usize) {
        let Some(left) = output.get_channel(0) else {
            return;
        };
        let right = output.get_channel(1).unwrap_or(left);
        let frames = frames.min(left.len()).min(right.len());
        if frames == 0 {
            return;
        }
        // Whole blocks only: the file never holds half a block or a swapped channel pair.
        if self.queue.free_slots() < frames * CHANNELS {
            self.stats
                .dropped
                .fetch_add(frames as u64, Ordering::Relaxed);
            return;
        }
        self.queue.push_iter(
            left.iter()
                .zip(right)
                .take(frames)
                .flat_map(|(l, r)| [*l, *r]),
        );
    }
}

/// Control half: owns the writer thread. Dropping it writes what is queued, finishes the file
/// and joins the thread.
#[derive(Debug)]
pub struct OutputCapture {
    path: PathBuf,
    stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl OutputCapture {
    /// The capture file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Counters of the running capture.
    #[must_use]
    pub fn status(&self) -> OutputCaptureStatus {
        OutputCaptureStatus {
            path: self.path.clone(),
            frames: self.stats.written.load(Ordering::Relaxed),
            dropped_frames: self.stats.dropped.load(Ordering::Relaxed),
            failed: self.stats.failed.load(Ordering::Relaxed),
        }
    }

    /// Writes what is queued, finishes the file and returns the final counters. Blocks until
    /// the writer thread has ended; blocks pushed after this call are counted as dropped once
    /// the queue is full.
    pub fn finish(&mut self) -> OutputCaptureStatus {
        self.join();
        self.status()
    }

    fn join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            // A writer that panicked has already left the file as its last checkpoint.
            let _ = thread.join();
        }
    }
}

impl Drop for OutputCapture {
    fn drop(&mut self) {
        self.join();
    }
}

/// Starts a capture into `path` (created or truncated) for an engine running at
/// `sample_rate`: the half for [`Engine::attach_output_capture`] and the half that owns the
/// writer thread.
///
/// # Errors
/// The file cannot be created, the rate is not a usable sample rate, or the thread cannot be
/// started.
///
/// [`Engine::attach_output_capture`]: crate::Engine::attach_output_capture
pub fn start(path: &Path, sample_rate: f64) -> io::Result<(OutputCaptureRt, OutputCapture)> {
    if !(sample_rate.is_finite() && (1.0..=768_000.0).contains(&sample_rate)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unusable sample rate",
        ));
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked above: 1..=768000"
    )]
    let rate = sample_rate.round() as u32;
    let cfg = EncoderConfig {
        format: FileFormat::Wav,
        sample_rate: rate,
        #[allow(clippy::cast_possible_truncation, reason = "the constant 2")]
        channels: CHANNELS as u16,
        encoding: SampleEncoding::Float { bits: 32 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let file = File::create(path)?;
    let encoder = WavEncoder::new(BufWriter::with_capacity(1 << 18, file), &cfg)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let (tx, rx) = spsc::channel::<f32>(rate as usize * CHANNELS * QUEUE_SECONDS);
    let stats = Arc::new(Stats::default());
    let stop = Arc::new(AtomicBool::new(false));
    let writer = Writer {
        queue: rx,
        encoder,
        info: info_path(path),
        rate,
        stats: Arc::clone(&stats),
        stop: Arc::clone(&stop),
    };
    let thread = std::thread::Builder::new()
        .name("output-capture".to_owned())
        .spawn(move || writer.run())?;
    Ok((
        OutputCaptureRt {
            queue: tx,
            stats: Arc::clone(&stats),
        },
        OutputCapture {
            path: path.to_path_buf(),
            stats,
            stop,
            thread: Some(thread),
        },
    ))
}

/// The capture [`OUTPUT_CAPTURE_ENV`] asks for, if any. Each call that finds the variable set
/// takes the next file number.
pub(super) fn from_env(sample_rate: f64) -> Option<(OutputCaptureRt, OutputCapture)> {
    let base = std::env::var_os(OUTPUT_CAPTURE_ENV).filter(|v| !v.is_empty())?;
    let index = OPENED.fetch_add(1, Ordering::Relaxed) + 1;
    let path = numbered(Path::new(&base), index);
    match start(&path, sample_rate) {
        Ok(capture) => Some(capture),
        Err(error) => {
            // A check that asked for a capture must not find out from a missing file alone.
            #[allow(
                clippy::print_stderr,
                reason = "a development switch failing, reported once off the audio thread"
            )]
            {
                eprintln!(
                    "{OUTPUT_CAPTURE_ENV}: cannot capture to {}: {error}",
                    path.display()
                );
            }
            None
        }
    }
}

/// `path` for the first engine, `<stem>-<index>.<ext>` for later ones.
fn numbered(path: &Path, index: u32) -> PathBuf {
    if index <= 1 {
        return path.to_path_buf();
    }
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!("-{index}"));
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    path.with_file_name(name)
}

/// `<file>.info` next to the capture.
fn info_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".info");
    PathBuf::from(name)
}

struct Writer {
    queue: Consumer<f32>,
    encoder: WavEncoder<BufWriter<File>>,
    info: PathBuf,
    rate: u32,
    stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
}

impl Writer {
    fn run(mut self) {
        let mut scratch = vec![0.0f32; WRITER_BLOCK * CHANNELS];
        let mut block = AudioBuffer::new(CHANNELS, WRITER_BLOCK);
        let every = (u64::from(self.rate) / CHECKPOINTS_PER_SECOND).max(1);
        let mut frames = 0u64;
        let mut checkpointed = 0u64;
        let mut reported_drops = 0u64;
        loop {
            // Read the flag first: everything pushed before the stop is still written.
            let stopping = self.stop.load(Ordering::Acquire);
            let result = self.drain(&mut scratch, &mut block, &mut frames);
            let dropped = self.stats.dropped.load(Ordering::Relaxed);
            let due = frames - checkpointed >= every || dropped != reported_drops;
            let result = result.and_then(|()| {
                if due || stopping {
                    checkpointed = frames;
                    reported_drops = dropped;
                    self.checkpoint(frames, dropped)
                } else {
                    Ok(())
                }
            });
            if result.is_err() {
                self.stats.failed.store(true, Ordering::Relaxed);
                return;
            }
            if stopping {
                break;
            }
            std::thread::park_timeout(WRITER_POLL);
        }
        if Box::new(self.encoder).finish().is_err() {
            self.stats.failed.store(true, Ordering::Relaxed);
        }
    }

    /// Moves every whole frame in the queue into the file.
    fn drain(
        &mut self,
        scratch: &mut [f32],
        block: &mut AudioBuffer,
        frames: &mut u64,
    ) -> io::Result<()> {
        loop {
            // The callback pushes whole frames, but a push may be half visible: take an even
            // number of samples only.
            let samples = self.queue.len().min(scratch.len()) / CHANNELS * CHANNELS;
            let Some(taken) = scratch.get_mut(..samples).filter(|s| !s.is_empty()) else {
                return Ok(());
            };
            let n = self.queue.pop_slice(taken) / CHANNELS;
            block.set_frames(n);
            for ch in 0..CHANNELS {
                let source = taken.iter().skip(ch).step_by(CHANNELS);
                for (dst, src) in block.channel_mut(ch).iter_mut().zip(source) {
                    *dst = *src;
                }
            }
            self.encoder
                .write(&block.view())
                .map_err(|e| io::Error::other(e.to_string()))?;
            *frames += n as u64;
            self.stats.written.store(*frames, Ordering::Relaxed);
        }
    }

    /// Makes the file readable up to `frames` and rewrites the info file.
    fn checkpoint(&mut self, frames: u64, dropped: u64) -> io::Result<()> {
        self.encoder
            .checkpoint()
            .map_err(|e| io::Error::other(e.to_string()))?;
        std::fs::write(
            &self.info,
            format!(
                "sample_rate={}\nchannels={CHANNELS}\nframes={frames}\ndropped_frames={dropped}\n",
                self.rate
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_engines_get_numbered_files() {
        let base = Path::new("out/run.wav");
        assert_eq!(numbered(base, 1), base);
        assert_eq!(numbered(base, 2), Path::new("out/run-2.wav"));
        assert_eq!(numbered(Path::new("run"), 3), Path::new("run-3"));
        assert_eq!(info_path(base), Path::new("out/run.wav.info"));
    }

    #[test]
    fn an_unusable_rate_is_refused() {
        let path = std::env::temp_dir().join("hyperion-output-capture-never-created.wav");
        assert!(start(&path, 0.0).is_err());
        assert!(start(&path, f64::NAN).is_err());
        assert!(!path.exists());
    }
}
