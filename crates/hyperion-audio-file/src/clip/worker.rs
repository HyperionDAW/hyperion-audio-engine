//! Disk threads: keep the blocks around every streamed clip's playhead loaded.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hyperion_core::AudioBuffer;

use super::{NOT_ASKED, StreamShared};
use crate::AudioDecoder;

/// How long a clip opened again may stay unasked before an idle disk thread opens its file
/// anyway. Most such clips belong to a plan whose running readers move over: they are dropped
/// long before.
const OPEN_UNASKED_AFTER: Duration = Duration::from_secs(1);

/// Where a streamed clip's samples come from.
pub(crate) enum Origin {
    /// An open file.
    Open(Box<dyn AudioDecoder>),
    /// A file a disk thread opens when it needs it; one that cannot be opened is counted.
    Closed {
        path: PathBuf,
        failures: Arc<AtomicU64>,
    },
    /// A file that could not be opened again: silence.
    Failed,
}

/// Decoder side of a streamed clip; only the disk threads touch it.
pub(crate) struct WorkerState {
    origin: Origin,
    tmp: AudioBuffer,
    /// Frame the decoder will deliver next without a seek, if known.
    next_frame: Option<u64>,
}

impl WorkerState {
    pub(crate) fn new(origin: Origin, channels: usize, block_frames: usize) -> Self {
        Self {
            origin,
            tmp: AudioBuffer::new(channels, block_frames),
            next_frame: None,
        }
    }

    /// Opens a file that is still closed. One that is gone, or has another channel count by
    /// now, stays silent.
    fn open(&mut self) {
        let Origin::Closed { path, failures } = &self.origin else {
            return;
        };
        hyperion_rt::no_alloc::note_blocking_call();
        let opened = match crate::open(path) {
            Ok(decoder) if usize::from(decoder.info().channels) == self.tmp.num_channels() => {
                Origin::Open(decoder)
            }
            _ => {
                failures.fetch_add(1, Ordering::Relaxed);
                Origin::Failed
            }
        };
        self.origin = opened;
    }

    /// Decodes block `block` into the planar layout of a slot (`channels * block_frames`).
    /// Returns `false` if decoding failed (the block is then published as silence).
    fn load(&mut self, block: u64, block_frames: usize, total: u64, out: &mut [f32]) -> bool {
        hyperion_rt::no_alloc::note_blocking_call();
        let first = block * block_frames as u64;
        let want = usize::try_from(total.saturating_sub(first))
            .map_or(block_frames, |r| r.min(block_frames));
        let channels = self.tmp.num_channels();
        self.open();
        let Origin::Open(decoder) = &mut self.origin else {
            out.fill(0.0);
            return false;
        };
        let mut ok = true;
        let mut done = 0usize;
        if self.next_frame != Some(first) && decoder.seek(first).is_err() {
            ok = false;
        }
        while ok && done < want {
            let mut view = self.tmp.view_mut();
            let mut part = view.slice_mut(0..want - done);
            match decoder.read(&mut part) {
                Ok(0) => break,
                Ok(n) => {
                    for ch in 0..channels {
                        out[ch * block_frames + done..ch * block_frames + done + n]
                            .copy_from_slice(&self.tmp.channel(ch)[..n]);
                    }
                    done += n;
                }
                Err(_) => ok = false,
            }
        }
        self.next_frame = if ok { Some(first + done as u64) } else { None };
        for ch in 0..channels {
            out[ch * block_frames + done..(ch + 1) * block_frames].fill(0.0);
        }
        ok
    }
}

/// How one disk thread was scheduled (diagnostics for load problems).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiskThreadReport {
    /// Thread name.
    pub name: String,
    /// MMCSS registration succeeded.
    pub mmcss_registered: bool,
    /// MMCSS task index (Windows).
    pub mmcss_task_index: Option<u32>,
    /// The MMCSS priority call succeeded.
    pub mmcss_priority_set: bool,
    /// OS priority the thread actually has after promotion (Windows dynamic priority 0..31).
    pub os_priority: Option<i32>,
    /// The thread fell back to a plain above-normal priority because MMCSS did not take.
    pub fallback_applied: bool,
    /// Promotion error, if any.
    pub error: Option<String>,
    /// Microseconds from the thread's creation to its first instruction (OS scheduling).
    pub start_micros: u64,
    /// Microseconds the priority promotion (MMCSS registration and fallback) took.
    pub promotion_micros: u64,
}

/// Disk-thread diagnostics of a [`ClipStreamer`](super::ClipStreamer).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiskReport {
    /// One entry per disk thread that has started.
    pub threads: Vec<DiskThreadReport>,
    /// Disk threads the streamer asked for.
    pub threads_requested: usize,
    /// Threads the OS refused to create (error text each); the streamer runs with fewer, and
    /// loads nothing when every spawn failed.
    pub spawn_errors: Vec<String>,
    /// Blocks loaded.
    pub loads: u64,
    /// Times every clip with missing blocks was held by another disk thread (the thread slept).
    pub held_waits: u64,
    /// Total microseconds slept because of held clips.
    pub held_wait_micros: u64,
    /// Slowest single block load (seek + decode) in microseconds: an I/O or scheduling stall.
    pub max_load_micros: u64,
}

struct PoolShared {
    streams: Mutex<Vec<Arc<StreamShared>>>,
    /// Held by the disk thread that opens an unasked file: the others stay free for the clips
    /// that play.
    opening: Mutex<()>,
    shutdown: AtomicBool,
    reports: Mutex<Vec<DiskThreadReport>>,
    /// Signalled whenever a thread adds its report (it is about to enter its run loop).
    started: Condvar,
    loads: AtomicU64,
    held_waits: AtomicU64,
    held_wait_micros: AtomicU64,
    max_load_micros: AtomicU64,
}

/// Windows dynamic priority below which a promotion counts as not having taken: a normal thread
/// sits at 8, MMCSS "Audio" threads sit well above.
const MIN_PROMOTED_PRIORITY: i32 = 10;

#[cfg(windows)]
fn raise_to_above_normal() -> bool {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    // SAFETY: plain Win32 call on the calling thread's pseudo handle.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) != 0 }
}

#[cfg(not(windows))]
fn raise_to_above_normal() -> bool {
    false
}

/// A fixed set of disk threads serving all streamed clips.
pub(crate) struct WorkerPool {
    shared: Arc<PoolShared>,
    threads: Vec<JoinHandle<()>>,
    requested: usize,
    spawn_errors: Vec<String>,
}

impl WorkerPool {
    pub(crate) fn start(threads: usize, poll: Duration) -> Self {
        let shared = Arc::new(PoolShared {
            streams: Mutex::new(Vec::new()),
            opening: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            reports: Mutex::new(Vec::new()),
            started: Condvar::new(),
            loads: AtomicU64::new(0),
            held_waits: AtomicU64::new(0),
            held_wait_micros: AtomicU64::new(0),
            max_load_micros: AtomicU64::new(0),
        });
        let requested = threads;
        let mut handles = Vec::with_capacity(threads);
        let mut spawn_errors = Vec::new();
        for i in 0..threads {
            let shared = Arc::clone(&shared);
            // MMCSS "Audio" (the class hyperion-rt reserves for disk streaming with deadlines)
            // keeps the readers scheduled when the machine is loaded; a failed promotion only
            // costs priority.
            let options = hyperion_rt::thread::PromoteOptions {
                mmcss_task: hyperion_rt::thread::MmcssTask::Audio,
                mmcss_priority: hyperion_rt::thread::MmcssPriority::High,
                ..hyperion_rt::thread::PromoteOptions::default()
            };
            let name = format!("hyperion-disk-{i}");
            let report_name = name.clone();
            let spawned_at = Instant::now();
            // Spawned here rather than through `spawn_rt` so the report can tell OS scheduling
            // (creation -> first instruction) from the promotion itself.
            let spawned = std::thread::Builder::new().name(name).spawn(move || {
                let start_micros = micros(spawned_at.elapsed());
                let _ftz = hyperion_rt::denormal::DenormalGuard::new();
                let promote_at = Instant::now();
                let promotion = hyperion_rt::thread::promote_current_thread(&options);
                let mut report = DiskThreadReport {
                    name: report_name,
                    start_micros,
                    ..DiskThreadReport::default()
                };
                match &promotion {
                    Ok(p) => {
                        let r = p.report();
                        report.mmcss_registered = r.mmcss_task_index.is_some();
                        report.mmcss_task_index = r.mmcss_task_index;
                        report.mmcss_priority_set = r.mmcss_priority_set;
                        report.os_priority = r.os_priority;
                    }
                    Err(e) => report.error = Some(format!("{e:?}")),
                }
                // MMCSS can refuse or drop registrations when many tasks exist: never stay at
                // normal priority then.
                let promoted = report.mmcss_registered
                    && report.mmcss_priority_set
                    && report
                        .os_priority
                        .is_none_or(|p| p >= MIN_PROMOTED_PRIORITY);
                if !promoted {
                    report.fallback_applied = raise_to_above_normal();
                }
                report.promotion_micros = micros(promote_at.elapsed());
                if let Ok(mut g) = shared.reports.lock() {
                    g.push(report);
                }
                shared.started.notify_all();
                run(&shared, poll);
                // The promotion is reverted when the thread leaves its loop.
                drop(promotion);
            });
            match spawned {
                Ok(h) => handles.push(h),
                Err(e) => spawn_errors.push(format!("hyperion-disk-{i}: {e}")),
            }
        }
        Self {
            shared,
            threads: handles,
            requested,
            spawn_errors,
        }
    }

    /// Registered, still open streams (tests).
    #[cfg(test)]
    pub(crate) fn live_streams(&self) -> usize {
        hyperion_rt::no_alloc::note_blocking_call();
        self.shared.streams.lock().map_or(0, |g| {
            g.iter()
                .filter(|s| !s.closed.load(Ordering::Acquire))
                .count()
        })
    }

    /// Waits until every disk thread that was created has started and entered its run loop, at
    /// most `timeout`. `false` on timeout or when no thread could be created at all.
    pub(crate) fn wait_started(&self, timeout: Duration) -> bool {
        hyperion_rt::no_alloc::note_blocking_call();
        let expected = self.threads.len();
        if expected == 0 {
            return false;
        }
        let Ok(g) = self.shared.reports.lock() else {
            return false;
        };
        self.shared
            .started
            .wait_timeout_while(g, timeout, |r| r.len() < expected)
            .is_ok_and(|(g, _)| g.len() >= expected)
    }

    /// Scheduling and wait diagnostics.
    pub(crate) fn report(&self) -> DiskReport {
        hyperion_rt::no_alloc::note_blocking_call();
        DiskReport {
            threads: self
                .shared
                .reports
                .lock()
                .map_or_else(|_| Vec::new(), |g| g.clone()),
            threads_requested: self.requested,
            spawn_errors: self.spawn_errors.clone(),
            loads: self.shared.loads.load(Ordering::Relaxed),
            held_waits: self.shared.held_waits.load(Ordering::Relaxed),
            held_wait_micros: self.shared.held_wait_micros.load(Ordering::Relaxed),
            max_load_micros: self.shared.max_load_micros.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn register(&self, stream: Arc<StreamShared>) {
        hyperion_rt::no_alloc::note_blocking_call();
        if let Ok(mut g) = self.shared.streams.lock() {
            g.push(stream);
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Blocks worth having loaded for `s`, most urgent first: the playhead block, then the ones ahead
/// (following the loop region), then one behind. Blocks that would share a ring slot with a more
/// urgent block are dropped so the window never thrashes. None while nothing asked for the clip.
fn wanted_blocks(s: &StreamShared) -> Vec<u64> {
    if s.cursor.load(Ordering::Relaxed) == NOT_ASKED {
        return Vec::new();
    }
    let b = s.block_frames as u64;
    let n = s.slots.len();
    let total_blocks = s.total.div_ceil(b);
    if total_blocks == 0 {
        return Vec::new();
    }
    let cursor = s
        .cursor
        .load(Ordering::Relaxed)
        .min(s.total.saturating_sub(1));
    let loop_end = s.loop_end.load(Ordering::Relaxed);
    let loop_start = s.loop_start.load(Ordering::Relaxed);
    let looping = loop_end > loop_start && loop_end <= s.total;
    let mut blocks: Vec<u64> = Vec::with_capacity(n);
    let mut frame = cursor;
    let mut used_slots = vec![false; n];
    let mut push = |block: u64, blocks: &mut Vec<u64>| {
        let slot = (block % n as u64) as usize;
        if block < total_blocks && !used_slots[slot] {
            used_slots[slot] = true;
            blocks.push(block);
        }
    };
    for _ in 0..n.saturating_sub(1) {
        let block = frame / b;
        push(block, &mut blocks);
        frame = (block + 1) * b;
        if looping && cursor < loop_end && frame >= loop_end {
            frame = loop_start;
        } else if frame >= s.total {
            break;
        }
    }
    if let Some(behind) = (cursor / b).checked_sub(1) {
        push(behind, &mut blocks);
    }
    blocks
}

fn missing(s: &StreamShared, block: u64) -> bool {
    s.slots[(block % s.slots.len() as u64) as usize].ready_index() != Some(block)
}

/// Opens the file of one clip nothing has asked for in [`OPEN_UNASKED_AFTER`] and lets its
/// start load, so that it is there when the clip comes up. One thread at a time. `false` when
/// there is no such clip.
fn open_unasked(pool: &PoolShared, streams: &[Arc<StreamShared>]) -> bool {
    let Ok(_one) = pool.opening.try_lock() else {
        return false;
    };
    let Some(s) = streams.iter().find(|s| {
        s.cursor.load(Ordering::Relaxed) == NOT_ASKED
            && s.created.elapsed() >= OPEN_UNASKED_AFTER
            && !s.closed.load(Ordering::Acquire)
    }) else {
        return false;
    };
    let Ok(mut state) = s.worker.try_lock() else {
        return false;
    };
    state.open();
    // A position asked for in the meantime stays.
    let _ = s
        .cursor
        .compare_exchange(NOT_ASKED, 0, Ordering::Relaxed, Ordering::Relaxed);
    true
}

fn run(pool: &PoolShared, poll: Duration) {
    loop {
        if pool.shutdown.load(Ordering::Acquire) {
            return;
        }
        hyperion_rt::no_alloc::note_blocking_call();
        let snapshot: Vec<Arc<StreamShared>> = match pool.streams.lock() {
            Ok(mut g) => {
                g.retain(|s| !s.closed.load(Ordering::Acquire));
                g.clone()
            }
            Err(_) => return,
        };
        // Missing blocks over all clips, most urgent first: (rank in its clip's list, clip, block).
        let mut candidates: Vec<(usize, &Arc<StreamShared>, u64)> = Vec::new();
        for s in &snapshot {
            for (rank, block) in wanted_blocks(s).into_iter().enumerate() {
                if missing(s, block) {
                    candidates.push((rank, s, block));
                    break;
                }
            }
        }
        candidates.sort_by_key(|(rank, _, _)| *rank);
        if candidates.is_empty() {
            if !open_unasked(pool, &snapshot) {
                std::thread::sleep(poll);
            }
            continue;
        }
        // The most urgent clip another disk thread is not already serving.
        let Some((stream, block, mut state)) = candidates
            .iter()
            .find_map(|(_, s, block)| s.worker.try_lock().ok().map(|g| (*s, *block, g)))
        else {
            let t = std::time::Instant::now();
            std::thread::sleep(poll);
            pool.held_waits.fetch_add(1, Ordering::Relaxed);
            pool.held_wait_micros.fetch_add(
                u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
            continue;
        };
        if !missing(stream, block) {
            continue;
        }
        let b = stream.block_frames;
        let mut staging = vec![0.0f32; stream.channels * b];
        let started = std::time::Instant::now();
        if !state.load(block, b, stream.total, &mut staging) {
            stream.decode_errors.fetch_add(1, Ordering::Relaxed);
        }
        pool.max_load_micros.fetch_max(
            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        drop(state);
        pool.loads.fetch_add(1, Ordering::Relaxed);
        let slot = &stream.slots[(block % stream.slots.len() as u64) as usize];
        // The audio thread pins a slot only for the duration of a memcpy; retry briefly.
        let mut claim = None;
        for _ in 0..1000 {
            claim = slot.claim(block);
            if claim.is_some() {
                break;
            }
            std::hint::spin_loop();
        }
        if let Some(mut claim) = claim {
            claim.data_mut().copy_from_slice(&staging);
            claim.publish();
        }
    }
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}
