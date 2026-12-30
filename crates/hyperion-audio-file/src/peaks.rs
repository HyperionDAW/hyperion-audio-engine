//! Multi-resolution min/max waveform pyramid with an on-disk cache.
//!
//! The pyramid stores, per channel, the minimum and maximum sample of every `256`-frame bin and of
//! each coarser level (x8 per level: 256, 2048, 16384, 131072 frames). Queries over arbitrary
//! frame intervals are **exact**: whole aligned bins come from the pyramid, the (at most 255 frame)
//! unaligned edges are supplied by the caller from raw audio, like the legacy sample editor's peak
//! index did. Cache files are memory-mapped, so opening one is instant regardless of file length.
//!
//! Multichannel sources also store a mono-mix plane (`sum of channels / channels`, the legacy
//! arrangement waveform's signal), so mixed-down waveform columns are exact too instead of being
//! approximated from per-channel extents (`min(a + b)` is not `min(a) + min(b)`).
//!
//! Cache identity follows the legacy analysis cache recipe: file size plus an FNV-1a hash of 64 KiB
//! at the start, middle and end, so renaming or moving a file keeps its cache and an edit that changes
//! the length or one of those pieces invalidates it. An edit of equal length outside the three pieces
//! is not seen: the old waveform stays.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hyperion_compat::content;
use hyperion_core::AudioBuffer;

use crate::{AudioDecoder, AudioFileError};

/// Frames per bin at each pyramid level.
pub const LEVEL_BINS: [u64; 4] = [256, 2048, 16_384, 131_072];

const MAGIC: [u8; 4] = *b"HPK1";
/// Cache file version; version 2 added the mono-mix plane (version 1 files are rebuilt).
const VERSION: u32 = 2;
const HEADER_BYTES: usize = 32;

/// Minimum and maximum sample of an interval.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Extents {
    /// Smallest sample.
    pub min: f32,
    /// Largest sample.
    pub max: f32,
}

impl Extents {
    /// The identity of [`Extents::merge`].
    pub const EMPTY: Self = Self {
        min: f32::INFINITY,
        max: f32::NEG_INFINITY,
    };

    /// Union of two intervals' extents.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    /// `true` if no sample contributed.
    pub fn is_empty(self) -> bool {
        self.min > self.max
    }

    /// Extents of a slice.
    pub fn of(samples: &[f32]) -> Self {
        samples.iter().fold(Self::EMPTY, |e, &s| Self {
            min: e.min.min(s),
            max: e.max.max(s),
        })
    }
}

enum Store {
    Owned(Vec<f32>),
    #[cfg(target_endian = "little")]
    Mapped {
        map: Arc<memmap2::Mmap>,
        /// Byte offset of the first float.
        offset: usize,
        floats: usize,
    },
}

impl Store {
    fn as_slice(&self) -> &[f32] {
        match self {
            Self::Owned(v) => v,
            #[cfg(target_endian = "little")]
            Self::Mapped {
                map,
                offset,
                floats,
            } => {
                // SAFETY: `open_cached` verified that `offset + floats * 4 <= map.len()` and that
                // `offset` is a multiple of 4; mappings are page aligned, so the pointer is
                // aligned for `f32`; the map is read-only and lives as long as `self`; every bit
                // pattern is a valid `f32`; the file is little endian like the target.
                unsafe {
                    core::slice::from_raw_parts(map.as_ptr().add(*offset).cast::<f32>(), *floats)
                }
            }
        }
    }
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Owned(_) => "Owned",
            #[cfg(target_endian = "little")]
            Self::Mapped { .. } => "Mapped",
        })
    }
}

/// Peak data of one source: levels x planes x bins x (min, max).
///
/// Planes `0..channels()` are the source channels; [`PeakPyramid::mix_plane`] is the mono mix.
#[derive(Debug)]
pub struct PeakPyramid {
    sample_rate: u32,
    channels: usize,
    frames: u64,
    /// One store per level; layout `[plane][bin][min, max]`.
    levels: Vec<Store>,
}

/// Stored planes for `channels` source channels: one per channel plus the mono mix when there is
/// more than one channel (a mono source's mix is its only channel).
fn planes_for(channels: usize) -> usize {
    channels + usize::from(channels > 1)
}

fn bins_at(frames: u64, level: usize) -> usize {
    usize::try_from(frames.div_ceil(LEVEL_BINS[level])).unwrap_or(usize::MAX)
}

impl PeakPyramid {
    /// Source sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Channel count.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Source length in frames.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Plane index of the mono mix (`sum of channels / channels`, summed in channel order like the
    /// legacy arrangement waveform). Pass it as `ch` to [`PeakPyramid::extents`] and
    /// [`PeakPyramid::columns`]; for a mono source it is channel 0.
    pub fn mix_plane(&self) -> usize {
        if self.channels > 1 { self.channels } else { 0 }
    }

    fn bin(&self, level: usize, ch: usize, index: usize) -> Extents {
        let n = bins_at(self.frames, level);
        let data = self.levels[level].as_slice();
        let at = (ch * n + index) * 2;
        Extents {
            min: data[at],
            max: data[at + 1],
        }
    }

    /// Exact extents of channel `ch` (or of the mono mix, `ch == mix_plane()`) over frames
    /// `[start, end)`.
    ///
    /// Whole aligned bins are taken from the pyramid; unaligned edge ranges (shorter than 256
    /// frames each) are delegated to `raw(start, end)`, which must return the exact extents of the
    /// source samples in that range (for the mix plane: of the mixed samples, see
    /// [`mix_sample`]).
    ///
    /// # Panics
    /// If `ch` is neither a channel nor the mix plane.
    pub fn extents(
        &self,
        ch: usize,
        start: u64,
        end: u64,
        mut raw: impl FnMut(u64, u64) -> Extents,
    ) -> Extents {
        let end = end.min(self.frames);
        let mut a = start.min(end);
        let mut result = Extents::EMPTY;
        while a < end {
            // Largest level whose bin starts at `a` and fits in the interval.
            let mut taken = false;
            for level in (0..LEVEL_BINS.len()).rev() {
                let bin = LEVEL_BINS[level];
                if a.is_multiple_of(bin) && a + bin <= end {
                    let index = usize::try_from(a / bin).unwrap_or(usize::MAX);
                    result = result.merge(self.bin(level, ch, index));
                    a += bin;
                    taken = true;
                    break;
                }
                // The final, shorter bin of the file is complete data too.
                if level == 0 && a.is_multiple_of(bin) && end == self.frames && a + bin > end {
                    let index = usize::try_from(a / bin).unwrap_or(usize::MAX);
                    result = result.merge(self.bin(0, ch, index));
                    a = end;
                    taken = true;
                }
            }
            if !taken {
                let next = ((a / LEVEL_BINS[0]) + 1) * LEVEL_BINS[0];
                let to = next.min(end);
                result = result.merge(raw(a, to));
                a = to;
            }
        }
        result
    }

    /// Conservative per-column extents for drawing: `columns` equal slices of `[start, end)`.
    /// Uses the coarsest level whose bin is not larger than a column and includes every bin that
    /// overlaps a column (so the result is a superset of the exact extents, never a subset).
    /// `ch` may be the mix plane.
    ///
    /// # Panics
    /// If `ch` is neither a channel nor the mix plane.
    pub fn columns(&self, ch: usize, start: u64, end: u64, out: &mut [Extents]) {
        let columns = out.len() as u64;
        let end = end.min(self.frames);
        if columns == 0 || start >= end {
            out.fill(Extents::EMPTY);
            return;
        }
        let span = end - start;
        let per_col = (span / columns).max(1);
        let level = (0..LEVEL_BINS.len())
            .rev()
            .find(|l| LEVEL_BINS[*l] <= per_col)
            .unwrap_or(0);
        let bin = LEVEL_BINS[level];
        let nbins = bins_at(self.frames, level) as u64;
        for (i, slot) in out.iter_mut().enumerate() {
            let a = start + span * i as u64 / columns;
            let b = (start + span * (i as u64 + 1) / columns).max(a + 1);
            let first = a / bin;
            let last = (b.div_ceil(bin)).min(nbins);
            let mut e = Extents::EMPTY;
            for index in first..last.max(first + 1).min(nbins) {
                e = e.merge(self.bin(level, ch, usize::try_from(index).unwrap_or(0)));
            }
            *slot = e;
        }
    }
}

impl PeakPyramid {
    /// Coarse overview for browsers: `bins` values, each the maximum absolute sample over all
    /// channels in its slice of the file (what the legacy sample browser stored as its 96-point
    /// waveform). Slices are covered conservatively by pyramid bins.
    pub fn overview(&self, bins: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; bins];
        let mut cols = vec![Extents::EMPTY; bins];
        for ch in 0..self.channels {
            self.columns(ch, 0, self.frames, &mut cols);
            for (o, e) in out.iter_mut().zip(&cols) {
                if !e.is_empty() {
                    *o = o.max(e.min.abs()).max(e.max.abs());
                }
            }
        }
        out
    }
}

/// Accumulates a pyramid from planar audio pushed in order.
#[derive(Debug)]
pub struct PeakBuilder {
    sample_rate: u32,
    channels: usize,
    frames: u64,
    /// Level 0 bins per plane as (min, max).
    level0: Vec<Vec<Extents>>,
    current: Vec<Extents>,
    in_bin: u64,
}

/// Mono-mix sample of one frame: channels summed in order, divided by the channel count (the
/// legacy arrangement waveform's `mixed / channels`). Use it to compute raw edge extents for the
/// mix plane.
pub fn mix_sample(frame: impl IntoIterator<Item = f32>) -> f32 {
    let mut sum = 0.0f32;
    let mut n = 0u32;
    for s in frame {
        sum += s;
        n += 1;
    }
    if n == 0 { 0.0 } else { sum / n as f32 }
}

impl PeakBuilder {
    /// Starts a builder.
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        Self {
            sample_rate,
            channels,
            frames: 0,
            level0: vec![Vec::new(); planes_for(channels)],
            current: vec![Extents::EMPTY; planes_for(channels)],
            in_bin: 0,
        }
    }

    /// Appends frames (`planes[ch]` all of equal length).
    pub fn push(&mut self, planes: &[&[f32]]) {
        let n = planes.first().map_or(0, |p| p.len());
        let mut at = 0usize;
        while at < n {
            let room = usize::try_from(LEVEL_BINS[0] - self.in_bin).unwrap_or(usize::MAX);
            let take = room.min(n - at);
            for (ch, plane) in planes.iter().enumerate().take(self.channels) {
                self.current[ch] = self.current[ch].merge(Extents::of(&plane[at..at + take]));
            }
            if self.channels > 1 {
                let used = planes.len().min(self.channels);
                let mut mix = self.current[self.channels];
                for i in at..at + take {
                    // Missing planes count as silence, keeping the divisor at `channels`.
                    let sum = planes[..used].iter().fold(0.0f32, |a, p| a + p[i]);
                    let m = sum / self.channels as f32;
                    mix = Extents {
                        min: mix.min.min(m),
                        max: mix.max.max(m),
                    };
                }
                self.current[self.channels] = mix;
            }
            self.in_bin += take as u64;
            at += take;
            if self.in_bin == LEVEL_BINS[0] {
                self.flush_bin();
            }
        }
        self.frames += n as u64;
    }

    fn flush_bin(&mut self) {
        for ch in 0..planes_for(self.channels) {
            self.level0[ch].push(self.current[ch]);
            self.current[ch] = Extents::EMPTY;
        }
        self.in_bin = 0;
    }

    /// Finishes the pyramid.
    pub fn finish(mut self) -> PeakPyramid {
        if self.in_bin > 0 {
            self.flush_bin();
        }
        let mut per_level: Vec<Vec<Vec<Extents>>> = vec![self.level0];
        for level in 1..LEVEL_BINS.len() {
            let ratio = usize::try_from(LEVEL_BINS[level] / LEVEL_BINS[level - 1]).unwrap_or(8);
            let prev = &per_level[level - 1];
            let next: Vec<Vec<Extents>> = prev
                .iter()
                .map(|ch| {
                    ch.chunks(ratio)
                        .map(|c| c.iter().fold(Extents::EMPTY, |a, b| a.merge(*b)))
                        .collect()
                })
                .collect();
            per_level.push(next);
        }
        let levels = per_level
            .into_iter()
            .map(|chs| {
                let mut v = Vec::new();
                for ch in chs {
                    for e in ch {
                        v.push(e.min);
                        v.push(e.max);
                    }
                }
                Store::Owned(v)
            })
            .collect();
        PeakPyramid {
            sample_rate: self.sample_rate,
            channels: self.channels,
            frames: self.frames,
            levels,
        }
    }
}

/// Progress/cancel handle shared with a build.
#[derive(Debug, Default)]
pub struct BuildControl {
    /// Set to abort the build.
    pub cancel: AtomicBool,
    /// Frames processed so far.
    pub done_frames: AtomicU64,
}

/// Builds a pyramid by decoding `decoder` from the start. Returns `Ok(None)` if cancelled.
///
/// # Errors
/// Decoder errors.
pub fn build_from_decoder(
    decoder: &mut dyn AudioDecoder,
    control: &BuildControl,
) -> Result<Option<PeakPyramid>, AudioFileError> {
    let info = decoder.info().clone();
    let channels = usize::from(info.channels);
    let mut builder = PeakBuilder::new(info.sample_rate, channels);
    let mut buf = AudioBuffer::new(channels, 65_536);
    decoder.seek(0)?;
    loop {
        if control.cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let n = decoder.read(&mut buf.view_mut())?;
        if n == 0 {
            break;
        }
        let planes: Vec<&[f32]> = (0..channels).map(|c| &buf.channel(c)[..n]).collect();
        builder.push(&planes);
        control.done_frames.fetch_add(n as u64, Ordering::Relaxed);
    }
    Ok(Some(builder.finish()))
}

/// Cache identity of a file: size plus FNV-1a over 64 KiB at start, middle and end.
///
/// # Errors
/// `Io` if the file cannot be read.
pub fn content_id(path: &Path) -> Result<String, AudioFileError> {
    const BLOCK: u64 = 65_536;
    let io = |e: std::io::Error| AudioFileError::Io(format!("{}: {e}", path.display()));
    let mut f = content::open(path).map_err(io)?;
    let size = f.seek(SeekFrom::End(0)).map_err(io)?;
    let mut hash: u64 = 14_695_981_039_346_656_037;
    let mut buf = Vec::new();
    for at in [
        0,
        (size / 2).saturating_sub(BLOCK / 2),
        size.saturating_sub(BLOCK),
    ] {
        f.seek(SeekFrom::Start(at)).map_err(io)?;
        buf.clear();
        (&mut f).take(BLOCK).read_to_end(&mut buf).map_err(io)?;
        for b in &buf {
            hash = (hash ^ u64::from(*b)).wrapping_mul(1_099_511_628_211);
        }
    }
    Ok(format!("{size:x}-{hash:x}"))
}

/// Directory of pyramid cache files.
#[derive(Debug, Clone)]
pub struct PeakCache {
    dir: PathBuf,
}

impl PeakCache {
    /// Cache in `dir` (created on first write).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Cache file of `path`'s current content.
    ///
    /// # Errors
    /// `Io` if the source cannot be read.
    pub fn file_for(&self, path: &Path) -> Result<PathBuf, AudioFileError> {
        Ok(self.dir.join(format!("{}.hpk", content_id(path)?)))
    }

    /// Opens the cached pyramid of `path`, if present and valid (memory-mapped).
    pub fn lookup(&self, path: &Path) -> Option<PeakPyramid> {
        open_cached(&self.file_for(path).ok()?)
    }

    /// Returns the cached pyramid or builds (decoding the file), stores and returns it.
    /// `Ok(None)` if cancelled through `control`.
    ///
    /// # Errors
    /// Decoder and I/O errors. Failure to write the cache file is not an error: the freshly
    /// built pyramid is returned from memory.
    pub fn get_or_build(
        &self,
        path: &Path,
        control: &BuildControl,
    ) -> Result<Option<PeakPyramid>, AudioFileError> {
        let file = self.file_for(path)?;
        if let Some(p) = open_cached(&file) {
            return Ok(Some(p));
        }
        let mut dec = crate::open(path)?;
        let Some(pyramid) = build_from_decoder(dec.as_mut(), control)? else {
            return Ok(None);
        };
        if write_cache(&file, &pyramid).is_ok()
            && let Some(mapped) = open_cached(&file)
        {
            return Ok(Some(mapped));
        }
        Ok(Some(pyramid))
    }

    /// Starts a background build; the handle reports progress and can be cancelled.
    pub fn spawn(&self, path: PathBuf) -> PeakJob {
        LATE_BUILDS.join_ended();
        let control = Arc::new(BuildControl::default());
        let result: Arc<Mutex<Option<BuildResult>>> = Arc::default();
        let cache = self.clone();
        let c = Arc::clone(&control);
        let out = Arc::clone(&result);
        let handle = std::thread::Builder::new()
            .name("hyperion-peaks".to_owned())
            .spawn(move || {
                let built = cache.get_or_build(&path, &c);
                if let Ok(mut slot) = out.lock() {
                    *slot = Some(built);
                }
            })
            .ok();
        PeakJob {
            control,
            result,
            handle,
        }
    }
}

type BuildResult = Result<Option<PeakPyramid>, AudioFileError>;

/// Builds whose [`PeakJob`] was dropped while they ran: cancelled, then joined once they return
/// (next [`PeakCache::spawn`]), so no builder thread is left detached.
static LATE_BUILDS: hyperion_rt::thread::LateJoins = hyperion_rt::thread::LateJoins::new();

/// How many dropped builds are still running (joined on the next spawn).
#[must_use]
pub fn late_builds_running() -> usize {
    LATE_BUILDS.join_ended()
}

/// A running background pyramid build. Dropping it cancels the build; the thread is joined
/// later, never left detached.
#[derive(Debug)]
pub struct PeakJob {
    control: Arc<BuildControl>,
    result: Arc<Mutex<Option<BuildResult>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PeakJob {
    /// Progress/cancel handle.
    pub fn control(&self) -> &BuildControl {
        &self.control
    }

    /// `true` once the build finished.
    pub fn is_finished(&self) -> bool {
        self.handle
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }

    /// Waits for the build.
    ///
    /// # Errors
    /// The build's error, or `Io` if the thread could not start or panicked.
    pub fn join(mut self) -> Result<Option<PeakPyramid>, AudioFileError> {
        let Some(handle) = self.handle.take() else {
            return Err(AudioFileError::Io(
                "peak builder thread did not start".to_owned(),
            ));
        };
        handle
            .join()
            .map_err(|_| AudioFileError::Io("peak builder panicked".to_owned()))?;
        self.result
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .unwrap_or_else(|| Err(AudioFileError::Io("peak builder panicked".to_owned())))
    }
}

impl Drop for PeakJob {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.control.cancel.store(true, Ordering::Relaxed);
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                LATE_BUILDS.keep(handle);
            }
        }
    }
}

fn write_cache(path: &Path, p: &PeakPyramid) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write to a sibling and rename so readers never see a partial file. The sibling has a name of
    // its own: two builds of one source must not write into each other's file.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "hpk.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = write_pyramid(&tmp, p).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_pyramid(tmp: &Path, p: &PeakPyramid) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::with_capacity(1 << 20, File::create(tmp)?);
    f.write_all(&MAGIC)?;
    f.write_all(&VERSION.to_le_bytes())?;
    f.write_all(&p.sample_rate.to_le_bytes())?;
    f.write_all(&u32::try_from(p.channels).unwrap_or(0).to_le_bytes())?;
    f.write_all(&p.frames.to_le_bytes())?;
    f.write_all(&u32::try_from(p.levels.len()).unwrap_or(0).to_le_bytes())?;
    f.write_all(
        &u32::try_from(planes_for(p.channels))
            .unwrap_or(0)
            .to_le_bytes(),
    )?;
    for store in &p.levels {
        for v in store.as_slice() {
            f.write_all(&v.to_le_bytes())?;
        }
    }
    f.flush()
}

fn open_cached(path: &Path) -> Option<PeakPyramid> {
    let file = File::open(path).ok()?;
    // SAFETY: the map is read-only; cache files are only ever replaced by atomic rename, never
    // modified in place, so the mapped bytes do not change while mapped.
    let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
    let h = map.get(..HEADER_BYTES)?;
    if h[0..4] != MAGIC || u32::from_le_bytes(h[4..8].try_into().ok()?) != VERSION {
        return None;
    }
    let sample_rate = u32::from_le_bytes(h[8..12].try_into().ok()?);
    let channels = usize::try_from(u32::from_le_bytes(h[12..16].try_into().ok()?)).ok()?;
    let frames = u64::from_le_bytes(h[16..24].try_into().ok()?);
    let n_levels = usize::try_from(u32::from_le_bytes(h[24..28].try_into().ok()?)).ok()?;
    let planes = usize::try_from(u32::from_le_bytes(h[28..32].try_into().ok()?)).ok()?;
    if n_levels != LEVEL_BINS.len() || channels == 0 || channels > 64 {
        return None;
    }
    if planes != planes_for(channels) {
        return None;
    }
    let mut offset = HEADER_BYTES;
    let mut stores = Vec::new();
    #[cfg(not(target_endian = "little"))]
    {
        return None;
    }
    #[cfg(target_endian = "little")]
    {
        let total_len = map.len();
        let mut spans = Vec::new();
        for level in 0..n_levels {
            let floats = bins_at(frames, level).checked_mul(planes)?.checked_mul(2)?;
            let end = offset.checked_add(floats.checked_mul(4)?)?;
            if end > total_len {
                return None;
            }
            spans.push((offset, floats));
            offset = end;
        }
        if offset != total_len {
            return None;
        }
        let map = Arc::new(map);
        for (offset, floats) in spans {
            stores.push(Store::Mapped {
                map: Arc::clone(&map),
                offset,
                floats,
            });
        }
        Some(PeakPyramid {
            sample_rate,
            channels,
            frames,
            levels: stores,
        })
    }
}

#[cfg(test)]
mod tests;
