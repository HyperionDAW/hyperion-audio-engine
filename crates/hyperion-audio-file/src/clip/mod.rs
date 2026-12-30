//! Clip playback: resident (small) and disk-streamed (long) sources behind one real-time reader.
//!
//! * [`ClipStreamer`] (non-real-time) owns the disk threads, the resident-decode cache and the
//!   memory budget; [`ClipStreamer::open`] returns a [`ClipReader`].
//! * [`ClipReader`] (real-time) copies source frames into the engine's buffers. It never blocks,
//!   allocates, takes a lock or touches the file system: data that is not in memory yet is written
//!   as silence and counted as an underrun.
//!
//! Streamed clips keep a direct-mapped ring of fixed-size blocks per clip. Worker threads fill the
//! blocks around the playhead (`read`/`hint` publish it through atomics) and follow loop regions;
//! the audio thread only pins finished blocks (see [`slot`]).

// Block indices, frame offsets and slot numbers are bounded by the clip length and the ring size;
// the engine targets 64-bit platforms, where these `u64 -> usize` conversions are lossless.
#![allow(clippy::cast_possible_truncation)]

mod slot;
mod worker;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use hyperion_compat::content;
use hyperion_core::{AudioBuffer, AudioViewMut};

use crate::{AudioDecoder, AudioFileError, AudioFileInfo, LoopRegion};
use slot::Slot;
pub use worker::{DiskReport, DiskThreadReport};
use worker::{Origin, WorkerPool, WorkerState};

/// Playhead of a clip opened with [`ClipStreamer::reopen`] until something asks for its audio.
const NOT_ASKED: u64 = u64::MAX;

/// Tuning of the disk streaming layer.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamerConfig {
    /// Frames per cache block.
    pub block_frames: usize,
    /// Cache blocks per streamed clip (ring size; at least 4).
    pub blocks_per_clip: usize,
    /// Clips whose decoded size (`frames * channels * 4`) is at most this stay fully in memory.
    pub resident_max_bytes: usize,
    /// Total budget of the resident-decode cache; least recently used entries not in use are
    /// evicted beyond it.
    pub cache_budget_bytes: usize,
    /// Disk threads.
    pub threads: usize,
    /// Idle poll interval of the disk threads (the audio thread never signals them).
    pub poll_interval: Duration,
}

impl Default for StreamerConfig {
    fn default() -> Self {
        Self {
            block_frames: 16_384,
            blocks_per_clip: 8,
            resident_max_bytes: 64 * 1024 * 1024,
            cache_budget_bytes: 512 * 1024 * 1024,
            threads: 2,
            poll_interval: Duration::from_millis(2),
        }
    }
}

/// Per-open options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenOptions {
    /// Residency decision; `Auto` uses [`StreamerConfig::resident_max_bytes`].
    pub residency: Residency,
}

/// Where a clip's samples live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Residency {
    /// Resident when small enough, streamed otherwise.
    #[default]
    Auto,
    /// Always decode fully into memory.
    Resident,
    /// Always stream from disk.
    Streamed,
}

/// Result of [`ClipReader::read`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadStatus {
    /// Leading frames of the output that are final: real data or legitimate silence (before the
    /// start or after the end of the file). Frames after it may be "not loaded yet" silence.
    pub valid_frames: usize,
    /// `true` if at least one frame was silenced because its data was not loaded yet.
    pub underrun: bool,
}

/// Fully decoded planar audio shared between readers.
#[derive(Debug)]
pub struct ResidentAudio {
    info: AudioFileInfo,
    planes: Vec<Box<[f32]>>,
    frames: usize,
}

/// Samples [`ResidentAudio::decode`] claims memory for before it has decoded any.
const CLAIM_AHEAD_SAMPLES: usize = 1 << 26;

impl ResidentAudio {
    /// Decodes everything `decoder` yields into memory.
    ///
    /// # Errors
    /// Propagates decoder errors.
    pub fn decode(mut decoder: Box<dyn AudioDecoder>) -> Result<Self, AudioFileError> {
        hyperion_rt::no_alloc::note_blocking_call();
        let info = decoder.info().clone();
        let channels = usize::from(info.channels);
        let mut planes: Vec<Vec<f32>> = vec![Vec::new(); channels];
        if let Some(total) = info.frames {
            // Only a hint: a damaged header can claim any length, so no more than 256 MB is
            // claimed ahead (longer clips grow while they decode).
            let ahead = (CLAIM_AHEAD_SAMPLES / channels.max(1))
                .min(usize::try_from(total).unwrap_or(usize::MAX));
            for p in &mut planes {
                let _ = p.try_reserve_exact(ahead);
            }
        }
        let mut tmp = AudioBuffer::new(channels, 32_768);
        decoder.seek(0)?;
        loop {
            let n = decoder.read(&mut tmp.view_mut())?;
            if n == 0 {
                break;
            }
            for (ch, p) in planes.iter_mut().enumerate() {
                p.extend_from_slice(&tmp.channel(ch)[..n]);
            }
        }
        let frames = planes.first().map_or(0, Vec::len);
        let mut info = info;
        info.frames = Some(frames as u64);
        Ok(Self {
            info,
            planes: planes.into_iter().map(Vec::into_boxed_slice).collect(),
            frames,
        })
    }

    /// Builds resident audio from existing planar data (tests, generated material). The planes
    /// decide the channel count and length; shorter ones are silent to the end of the longest.
    pub fn from_planes(info: AudioFileInfo, mut planes: Vec<Vec<f32>>) -> Self {
        planes.truncate(usize::from(u16::MAX));
        let frames = planes.iter().map(Vec::len).max().unwrap_or(0);
        for p in &mut planes {
            p.resize(frames, 0.0);
        }
        let mut info = info;
        info.frames = Some(frames as u64);
        info.channels = u16::try_from(planes.len()).unwrap_or(u16::MAX);
        Self {
            info,
            planes: planes.into_iter().map(Vec::into_boxed_slice).collect(),
            frames,
        }
    }

    /// File description (frames is the decoded length).
    pub fn info(&self) -> &AudioFileInfo {
        &self.info
    }

    /// Channel `ch`.
    pub fn channel(&self, ch: usize) -> &[f32] {
        &self.planes[ch]
    }

    /// Decoded frames.
    pub fn frames(&self) -> usize {
        self.frames
    }

    fn bytes(&self) -> usize {
        self.frames * self.planes.len() * 4
    }
}

/// Shared state of a streamed clip (audio thread and workers).
pub(crate) struct StreamShared {
    pub(crate) channels: usize,
    pub(crate) total: u64,
    pub(crate) block_frames: usize,
    pub(crate) slots: Box<[Slot]>,
    /// Frame the playhead is at (`read`/`hint`), or [`NOT_ASKED`].
    pub(crate) cursor: AtomicU64,
    pub(crate) created: Instant,
    /// Loop region `[start, end)`; `end == 0` means none.
    pub(crate) loop_start: AtomicU64,
    pub(crate) loop_end: AtomicU64,
    pub(crate) closed: AtomicBool,
    pub(crate) missed_reads: AtomicU64,
    pub(crate) decode_errors: AtomicU64,
    pub(crate) worker: Mutex<WorkerState>,
}

enum Source {
    Resident(Arc<ResidentAudio>),
    Streamed(Arc<StreamShared>),
}

/// Real-time reader of one clip's source audio. See the module docs for the contract.
pub struct ClipReader {
    source: Source,
    info: AudioFileInfo,
    missed: u64,
}

impl std::fmt::Debug for ClipReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipReader")
            .field("info", &self.info)
            .field("streamed", &matches!(self.source, Source::Streamed(_)))
            .field("missed", &self.missed)
            .finish()
    }
}

impl ClipReader {
    /// Source description (rate, channels and total frames are always known).
    pub fn info(&self) -> &AudioFileInfo {
        &self.info
    }

    /// Total source frames.
    pub fn frames(&self) -> u64 {
        self.info.frames.unwrap_or(0)
    }

    /// `true` if the whole clip is in memory (reads never underrun).
    pub fn is_resident(&self) -> bool {
        matches!(self.source, Source::Resident(_))
    }

    /// Number of `read` calls that returned silenced "not loaded yet" frames.
    pub fn missed_reads(&self) -> u64 {
        self.missed
    }

    /// Fills `out` with source frames `[position, position + out.frames())`. Frames before 0 or
    /// after the end are 0.0, as are frames that are not loaded yet (then
    /// [`ReadStatus::underrun`] is set). Channels: `min(file, out)` are copied, extra output
    /// channels are zeroed. Real-time safe: no allocation, lock, I/O or waiting.
    pub fn read(&mut self, position: i64, out: &mut AudioViewMut<'_>) -> ReadStatus {
        let file_ch = self.info.channels as usize;
        for ch in file_ch..out.num_channels() {
            out.channel_mut(ch).fill(0.0);
        }
        let total = self.info.frames.unwrap_or(0);
        let status = match &self.source {
            Source::Resident(r) => read_resident(r, position, out, file_ch, total),
            Source::Streamed(s) => {
                let start = u64::try_from(position.max(0)).unwrap_or(0);
                s.cursor.store(start, Ordering::Relaxed);
                read_streamed(s, position, out, file_ch, total)
            }
        };
        if status.underrun {
            self.missed += 1;
            if let Source::Streamed(s) = &self.source {
                s.missed_reads.fetch_add(1, Ordering::Relaxed);
            }
        }
        status
    }

    /// Playhead hint for the disk threads (RT-safe atomic stores): where the next reads will be and
    /// an optional loop region in source frames. Resident clips ignore it.
    pub fn hint(&mut self, position: u64, _rate: f64, loop_region: Option<LoopRegion>) {
        if let Source::Streamed(s) = &self.source {
            s.cursor.store(position, Ordering::Relaxed);
            match loop_region {
                Some(l) if l.end > l.start => {
                    s.loop_start.store(l.start, Ordering::Relaxed);
                    s.loop_end.store(l.end, Ordering::Relaxed);
                }
                _ => s.loop_end.store(0, Ordering::Relaxed),
            }
        }
    }

    /// Non-real-time: hints the playhead at `position` and blocks until source frames
    /// `[position, position + frames)` are loaded (frames outside the file count as loaded) or
    /// `timeout` passes. Returns `true` when the range is ready. For offline renders that run
    /// faster than real time; never call it on the audio thread. Requests longer than
    /// `(blocks_per_clip - 2) * block_frames` are clamped to that length (the ring cannot hold more).
    pub fn wait_ready(&mut self, position: i64, frames: usize, timeout: Duration) -> bool {
        hyperion_rt::no_alloc::note_blocking_call();
        let Source::Streamed(s) = &self.source else {
            return true;
        };
        let Some((from, to)) = clamped_range(s, position, frames) else {
            return true;
        };
        s.cursor.store(from, Ordering::Relaxed);
        let deadline = Instant::now() + timeout;
        loop {
            if blocks_ready(s, from, to) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_micros(500));
        }
    }

    /// Real-time safe readiness probe: `true` when source frames `[position, position + frames)`
    /// are loaded, so a `read` of that range will not underrun. Frames outside the file count as
    /// loaded and resident clips are always ready; the range is clamped like [`Self::wait_ready`].
    /// Stores `position` as the playhead (as [`Self::hint`] does, so the disk threads load it
    /// next) but does not count a miss. No allocation, lock, I/O or waiting: for a transport that
    /// holds playback until its streamed clips are loaded, once per block from the audio thread.
    pub fn is_ready(&self, position: i64, frames: usize) -> bool {
        let Source::Streamed(s) = &self.source else {
            return true;
        };
        let Some((from, to)) = clamped_range(s, position, frames) else {
            return true;
        };
        s.cursor.store(from, Ordering::Relaxed);
        blocks_ready(s, from, to)
    }

    /// The shared in-memory buffer of a resident clip (`None` for a streamed one). An editor
    /// copies it, edits the copy and plays the result through [`Self::from_resident`]; keeping
    /// the original `Arc` makes undo a swap.
    pub fn resident(&self) -> Option<Arc<ResidentAudio>> {
        match &self.source {
            Source::Resident(r) => Some(Arc::clone(r)),
            Source::Streamed(_) => None,
        }
    }

    /// A reader that plays `audio` from memory (for example an edited copy of a clip's buffer).
    /// Not tied to any [`ClipStreamer`]; always resident, so reads never underrun.
    pub fn from_resident(audio: Arc<ResidentAudio>) -> Self {
        Self {
            info: audio.info().clone(),
            source: Source::Resident(audio),
            missed: 0,
        }
    }

    /// Test helper: `true` when source frames `[position, position + frames)` are loaded. Unlike
    /// `read`/`wait_ready` it does not move the playhead, so it observes what a `hint` alone caused.
    #[cfg(test)]
    pub(crate) fn range_loaded(&self, position: u64, frames: u64) -> bool {
        let Source::Streamed(s) = &self.source else {
            return true;
        };
        let b = s.block_frames as u64;
        let to = (position + frames).min(s.total);
        if position >= to {
            return true;
        }
        (position / b..=(to - 1) / b)
            .all(|blk| s.slots[(blk % s.slots.len() as u64) as usize].ready_index() == Some(blk))
    }

    /// Number of blocks the disk threads failed to decode (silence was published instead).
    pub fn decode_errors(&self) -> u64 {
        match &self.source {
            Source::Streamed(s) => s.decode_errors.load(Ordering::Relaxed),
            Source::Resident(_) => 0,
        }
    }
}

impl Drop for ClipReader {
    fn drop(&mut self) {
        if let Source::Streamed(s) = &self.source {
            s.closed.store(true, Ordering::Release);
        }
    }
}

fn read_resident(
    r: &ResidentAudio,
    position: i64,
    out: &mut AudioViewMut<'_>,
    file_ch: usize,
    total: u64,
) -> ReadStatus {
    let n = out.frames();
    let copy_ch = file_ch.min(out.num_channels());
    for ch in 0..copy_ch {
        let dst = out.channel_mut(ch);
        let src = r.channel(ch);
        for (i, d) in dst.iter_mut().enumerate() {
            // Positions are bounded by `total`, which fits in `i64` for any real file.
            let p = position.saturating_add(i as i64);
            *d = if p >= 0 && (p as u64) < total {
                src[p as usize]
            } else {
                0.0
            };
        }
    }
    ReadStatus {
        valid_frames: n,
        underrun: false,
    }
}

fn read_streamed(
    s: &StreamShared,
    position: i64,
    out: &mut AudioViewMut<'_>,
    file_ch: usize,
    total: u64,
) -> ReadStatus {
    let n = out.frames();
    let copy_ch = file_ch.min(out.num_channels());
    let b = s.block_frames as u64;
    let mut done = 0usize;
    let mut valid = None;
    while done < n {
        let f = position.saturating_add(done as i64);
        let remaining = n - done;
        if f < 0 || (f as u64) >= total {
            // Before the start / after the end: legitimate silence.
            let len = if f < 0 {
                usize::try_from(f.unsigned_abs())
                    .unwrap_or(remaining)
                    .min(remaining)
            } else {
                remaining
            };
            for ch in 0..copy_ch {
                out.channel_mut(ch)[done..done + len].fill(0.0);
            }
            done += len;
            continue;
        }
        let f = f as u64;
        let block = f / b;
        let off = (f % b) as usize;
        let len = ((b as usize - off) as u64)
            .min(remaining as u64)
            .min(total - f) as usize;
        let slot = &s.slots[(block % s.slots.len() as u64) as usize];
        if let Some(pin) = slot.pin(block) {
            let data = pin.data();
            for ch in 0..copy_ch {
                let base = ch * s.block_frames + off;
                out.channel_mut(ch)[done..done + len].copy_from_slice(&data[base..base + len]);
            }
        } else {
            for ch in 0..copy_ch {
                out.channel_mut(ch)[done..done + len].fill(0.0);
            }
            valid.get_or_insert(done);
        }
        done += len;
    }
    ReadStatus {
        valid_frames: valid.unwrap_or(n),
        underrun: valid.is_some(),
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    size: u64,
    mtime: Option<SystemTime>,
    /// Which content packs a packed file came from (0 for a plain file).
    packs: u64,
}

impl CacheKey {
    /// The identity of the file at `path` now, packed or plain.
    fn of(path: &Path) -> std::io::Result<Self> {
        if let Some(size) = content::packed_len(path) {
            return Ok(Self {
                path: path.to_path_buf(),
                size,
                mtime: None,
                packs: content::revision(),
            });
        }
        let meta = std::fs::metadata(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            size: meta.len(),
            mtime: meta.modified().ok(),
            packs: 0,
        })
    }

    /// `true` when the file still has the identity of this key.
    fn still_matches(&self) -> bool {
        Self::of(&self.path).is_ok_and(|now| now == *self)
    }
}

struct CacheEntry {
    audio: Arc<ResidentAudio>,
    last_used: u64,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<CacheKey, CacheEntry>,
    tick: u64,
}

/// Owner of the disk threads and caches. Create one per engine.
pub struct ClipStreamer {
    cfg: StreamerConfig,
    pool: WorkerPool,
    cache: Mutex<Cache>,
}

impl std::fmt::Debug for ClipStreamer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipStreamer")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

impl ClipStreamer {
    /// Starts the disk threads.
    pub fn new(mut cfg: StreamerConfig) -> Self {
        cfg.block_frames = cfg.block_frames.max(256);
        cfg.blocks_per_clip = cfg.blocks_per_clip.max(4);
        cfg.threads = cfg.threads.max(1);
        let pool = WorkerPool::start(cfg.threads, cfg.poll_interval);
        Self {
            cfg,
            pool,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// Waits, at most `timeout`, until every disk thread has started (OS scheduling plus the
    /// priority promotion) and is serving streamed clips. `new` returns before that; on a loaded
    /// machine thread start-up was measured at over a second, and streamed clips load nothing
    /// until then. Call once after `new` from a non-real-time thread before relying on streamed
    /// playback (render start, transport start). `false` on timeout or when the OS created no
    /// disk thread at all ([`DiskReport::spawn_errors`] says why).
    pub fn wait_started(&self, timeout: Duration) -> bool {
        self.pool.wait_started(timeout)
    }

    /// How the disk threads were scheduled and how long they waited on held clips (diagnostics).
    pub fn disk_report(&self) -> DiskReport {
        self.pool.report()
    }

    /// Configuration in effect.
    pub fn config(&self) -> &StreamerConfig {
        &self.cfg
    }

    /// Opens `path`. Not real-time safe; resident clips are decoded here (call from a loader
    /// thread). Resident decodes are cached by path, size and modification time.
    ///
    /// # Errors
    /// Decoder errors (`Io`, `UnsupportedFormat`, `Corrupt`).
    pub fn open(
        &self,
        path: impl AsRef<Path>,
        opts: OpenOptions,
    ) -> Result<ClipReader, AudioFileError> {
        let path = path.as_ref();
        let key = CacheKey::of(path).map_err(|e| AudioFileError::Io(e.to_string()))?;
        if opts.residency != Residency::Streamed
            && let Some(audio) = self.cache_get(&key)
        {
            return Ok(Self::resident_reader(audio));
        }
        let decoder = crate::open(path)?;
        let (reader, resident) = self.open_inner(decoder, opts)?;
        // The file may have been rewritten while it was decoded: such a decode is served but
        // never cached under the old identity.
        if let Some(audio) = resident
            && key.still_matches()
        {
            self.cache_put(key, audio);
        }
        Ok(reader)
    }

    /// Opens `path` fully decoded in memory without adding it to the resident-decode cache, for
    /// a caller that keeps its own copy of the audio: a cached decode would be a second copy,
    /// held until the cache needs the room. A decode the cache already has is used. Not
    /// real-time safe.
    ///
    /// # Errors
    /// Decoder errors.
    pub fn open_uncached(&self, path: impl AsRef<Path>) -> Result<ClipReader, AudioFileError> {
        let path = path.as_ref();
        let key = CacheKey::of(path).map_err(|e| AudioFileError::Io(e.to_string()))?;
        if let Some(audio) = self.cache_get(&key) {
            return Ok(Self::resident_reader(audio));
        }
        let opts = OpenOptions {
            residency: Residency::Resident,
        };
        self.open_decoder(crate::open(path)?, opts)
    }

    /// Opens an already created decoder (for sources that are not plain files). Not cached.
    ///
    /// # Errors
    /// Decoder errors.
    pub fn open_decoder(
        &self,
        decoder: Box<dyn AudioDecoder>,
        opts: OpenOptions,
    ) -> Result<ClipReader, AudioFileError> {
        self.open_inner(decoder, opts).map(|(r, _)| r)
    }

    fn open_inner(
        &self,
        decoder: Box<dyn AudioDecoder>,
        opts: OpenOptions,
    ) -> Result<(ClipReader, Option<Arc<ResidentAudio>>), AudioFileError> {
        hyperion_rt::no_alloc::note_blocking_call();
        let mut decoder = decoder;
        let info = decoder.info().clone();
        let channels = usize::from(info.channels);
        let known = info.frames;
        let est_bytes = known.map(|f| {
            usize::try_from(f)
                .unwrap_or(usize::MAX)
                .saturating_mul(channels * 4)
        });
        let resident = match opts.residency {
            Residency::Resident => true,
            Residency::Streamed => false,
            Residency::Auto => est_bytes.is_some_and(|b| b <= self.cfg.resident_max_bytes),
        };
        if resident {
            let audio = Arc::new(ResidentAudio::decode(decoder)?);
            return Ok((Self::resident_reader(Arc::clone(&audio)), Some(audio)));
        }
        // Unknown length: count it by decoding once.
        let total = match known {
            Some(t) => t,
            None => {
                let counted = count_frames(decoder.as_mut())?;
                decoder.seek(0)?;
                counted
            }
        };
        let mut info = info;
        info.frames = Some(total);
        Ok((self.streamed_reader(Origin::Open(decoder), info, 0), None))
    }

    /// Opens a streamed file again, for a caller that has read it before: `info` is what
    /// [`ClipReader::info`] said then. Asks the file system nothing: a disk thread opens the
    /// file once the reader is asked for audio ([`ClipReader::hint`], [`ClipReader::read`] and
    /// the like), or after a second without. A file that cannot be opened then, or has another
    /// channel count, plays as silence and adds one to `failures`.
    pub fn reopen(
        &self,
        path: impl Into<PathBuf>,
        info: AudioFileInfo,
        failures: Arc<AtomicU64>,
    ) -> ClipReader {
        let origin = Origin::Closed {
            path: path.into(),
            failures,
        };
        self.streamed_reader(origin, info, NOT_ASKED)
    }

    /// A streamed reader of `info.frames` frames, registered with the disk threads.
    fn streamed_reader(&self, origin: Origin, info: AudioFileInfo, cursor: u64) -> ClipReader {
        let channels = usize::from(info.channels);
        let b = self.cfg.block_frames;
        let slots: Vec<Slot> = (0..self.cfg.blocks_per_clip)
            .map(|_| Slot::new(channels * b))
            .collect();
        let shared = Arc::new(StreamShared {
            channels,
            total: info.frames.unwrap_or(0),
            block_frames: b,
            slots: slots.into_boxed_slice(),
            cursor: AtomicU64::new(cursor),
            created: Instant::now(),
            loop_start: AtomicU64::new(0),
            loop_end: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            missed_reads: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            worker: Mutex::new(WorkerState::new(origin, channels, b)),
        });
        self.pool.register(Arc::clone(&shared));
        ClipReader {
            source: Source::Streamed(shared),
            info,
            missed: 0,
        }
    }

    fn resident_reader(audio: Arc<ResidentAudio>) -> ClipReader {
        ClipReader::from_resident(audio)
    }

    fn cache_get(&self, key: &CacheKey) -> Option<Arc<ResidentAudio>> {
        hyperion_rt::no_alloc::note_blocking_call();
        let mut c = self.cache.lock().ok()?;
        c.tick += 1;
        let tick = c.tick;
        let e = c.entries.get_mut(key)?;
        e.last_used = tick;
        Some(Arc::clone(&e.audio))
    }

    fn cache_put(&self, key: CacheKey, audio: Arc<ResidentAudio>) {
        hyperion_rt::no_alloc::note_blocking_call();
        let Ok(mut c) = self.cache.lock() else { return };
        c.tick += 1;
        let tick = c.tick;
        c.entries.insert(
            key,
            CacheEntry {
                audio,
                last_used: tick,
            },
        );
        // Evict least recently used entries nobody else holds until under budget.
        loop {
            let total: usize = c.entries.values().map(|e| e.audio.bytes()).sum();
            if total <= self.cfg.cache_budget_bytes {
                break;
            }
            let victim = c
                .entries
                .iter()
                .filter(|(_, e)| Arc::strong_count(&e.audio) == 1)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    c.entries.remove(&k);
                }
                None => break,
            }
        }
    }

    /// Bytes held by the resident-decode cache.
    pub fn cached_bytes(&self) -> usize {
        self.cache
            .lock()
            .map_or(0, |c| c.entries.values().map(|e| e.audio.bytes()).sum())
    }
}

fn count_frames(decoder: &mut dyn AudioDecoder) -> Result<u64, AudioFileError> {
    let channels = usize::from(decoder.info().channels);
    let mut tmp = AudioBuffer::new(channels, 32_768);
    decoder.seek(0)?;
    let mut total = 0u64;
    loop {
        let n = decoder.read(&mut tmp.view_mut())?;
        if n == 0 {
            return Ok(total);
        }
        total += n as u64;
    }
}

#[cfg(test)]
mod tests;

/// `[from, to)` source frames of a readiness check, clamped to the file and to what the ring can
/// hold (`(blocks_per_clip - 2) * block_frames`); `None` when nothing inside the file is asked.
fn clamped_range(s: &StreamShared, position: i64, frames: usize) -> Option<(u64, u64)> {
    let b = s.block_frames as u64;
    let max = (s.slots.len().saturating_sub(2).max(1) as u64) * b;
    let frames = (frames as u64).min(max);
    let from = u64::try_from(position.max(0)).unwrap_or(0);
    let skipped = position.min(0).unsigned_abs();
    let to = (from + frames.saturating_sub(skipped)).min(s.total);
    (from < to).then_some((from, to))
}

/// `true` when every block covering `[from, to)` (non-empty) is published in its slot.
fn blocks_ready(s: &StreamShared, from: u64, to: u64) -> bool {
    let b = s.block_frames as u64;
    (from / b..=(to - 1) / b)
        .all(|blk| s.slots[(blk % s.slots.len() as u64) as usize].ready_index() == Some(blk))
}
