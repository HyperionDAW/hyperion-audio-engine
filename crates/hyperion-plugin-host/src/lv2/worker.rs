//! The `worker:schedule` host feature: an LV2 plug-in hands work from its audio callback to a
//! host thread and gets the answers back in a later callback.
//!
//! Two wait-free byte queues carry length-prefixed messages: requests from the audio thread to
//! the worker thread and responses back. [`queues`] allocates both; afterwards
//! nothing here allocates, locks or blocks on the audio side ([`AudioSide`]), so the
//! plug-in's `schedule_work` call and the host's response delivery are real-time safe. A
//! message that does not fit is refused with `LV2_WORKER_ERR_NO_SPACE`, never truncated.

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_void};
use std::sync::Arc;

use hyperion_rt::spsc::{self, Consumer, Producer};

use super::Feature;

/// Feature URI of `worker:schedule`.
pub const WORKER_SCHEDULE: &CStr = c"http://lv2plug.in/ns/ext/worker#schedule";
/// Extension data URI of the plug-in's `worker:interface`.
pub const WORKER_INTERFACE: &CStr = c"http://lv2plug.in/ns/ext/worker#interface";

/// `LV2_WORKER_SUCCESS`.
pub const STATUS_SUCCESS: u32 = 0;
/// `LV2_WORKER_ERR_UNKNOWN`.
pub const STATUS_ERR_UNKNOWN: u32 = 1;
/// `LV2_WORKER_ERR_NO_SPACE`.
pub const STATUS_ERR_NO_SPACE: u32 = 2;

const PREFIX: usize = 4;

/// Writes one length-prefixed message, or nothing when it does not fit. Prefix and body are
/// committed together, so the reader sees either the whole message or none of it.
fn push_message(queue: &mut Producer<u8>, data: &[u8]) -> u32 {
    let Ok(size) = u32::try_from(data.len()) else {
        return STATUS_ERR_NO_SPACE;
    };
    if queue.free_slots() < PREFIX + data.len() {
        return STATUS_ERR_NO_SPACE;
    }
    // Single producer: the free space checked above cannot shrink before this write.
    queue.push_iter(size.to_ne_bytes().into_iter().chain(data.iter().copied()));
    STATUS_SUCCESS
}

/// Reads one message into `buffer`: `Some(Ok(len))`, `Some(Err(()))` when it was longer than
/// `buffer` (it is skipped), `None` when no message is queued.
fn pop_message(queue: &mut Consumer<u8>, buffer: &mut [u8]) -> Option<Result<usize, ()>> {
    if queue.len() < PREFIX {
        return None;
    }
    let mut prefix = [0; PREFIX];
    queue.pop_slice(&mut prefix);
    let size = u32::from_ne_bytes(prefix) as usize;
    // Messages are committed whole (see `push_message`): the body is already queued.
    if let Some(target) = buffer.get_mut(..size) {
        queue.pop_slice(target);
        return Some(Ok(size));
    }
    let mut left = size;
    let mut scratch = [0u8; 64];
    while left > 0 {
        let n = left.min(scratch.len());
        let popped = queue.pop_slice(&mut scratch[..n]);
        if popped == 0 {
            break;
        }
        left -= popped;
    }
    Some(Err(()))
}

/// `LV2_Worker_Schedule`.
#[repr(C)]
#[derive(Debug)]
struct RawSchedule {
    handle: *mut c_void,
    schedule_work: unsafe extern "C" fn(*mut c_void, u32, *const c_void) -> u32,
}

/// The audio thread's half: takes the plug-in's requests and hands it the responses.
#[derive(Debug)]
pub struct AudioSide {
    requests: Producer<u8>,
    responses: Consumer<u8>,
}

impl AudioSide {
    /// Queues a request (the plug-in's `schedule_work`).
    pub fn schedule(&mut self, data: &[u8]) -> u32 {
        push_message(&mut self.requests, data)
    }

    /// Hands every queued response to `deliver` (the plug-in's `work_response`), using
    /// `buffer` as scratch space; a response longer than `buffer` is dropped. Returns how many
    /// were delivered.
    pub fn deliver_responses(&mut self, buffer: &mut [u8], deliver: impl FnMut(&[u8])) -> usize {
        deliver_from(&mut self.responses, buffer, deliver)
    }
}

fn deliver_from(
    responses: &mut Consumer<u8>,
    buffer: &mut [u8],
    mut deliver: impl FnMut(&[u8]),
) -> usize {
    let mut delivered = 0;
    while let Some(message) = pop_message(responses, buffer) {
        if let Ok(n) = message {
            deliver(&buffer[..n]);
            delivered += 1;
        }
    }
    delivered
}

/// The worker thread's half: runs the requests and queues the responses.
#[derive(Debug)]
pub struct WorkerSide {
    requests: Consumer<u8>,
    responses: Producer<u8>,
}

impl WorkerSide {
    /// The next request that fits `buffer`, copied into it: its length; `None` when none is
    /// queued. Longer requests are dropped on the way.
    pub fn next_request(&mut self, buffer: &mut [u8]) -> Option<usize> {
        loop {
            if let Ok(n) = pop_message(&mut self.requests, buffer)? {
                return Some(n);
            }
        }
    }

    /// Queues a response (the `respond` function the plug-in's `work` receives).
    pub fn respond(&mut self, data: &[u8]) -> u32 {
        push_message(&mut self.responses, data)
    }

    /// `true` once the audio side is gone.
    #[must_use]
    pub fn is_abandoned(&self) -> bool {
        self.requests.is_abandoned()
    }
}

/// The two queues of one instance, `capacity` bytes each way. Allocates; call off the audio
/// thread.
#[must_use]
pub fn queues(capacity: usize) -> (AudioSide, WorkerSide) {
    let (request_tx, request_rx) = spsc::channel(capacity.max(PREFIX + 1));
    let (response_tx, response_rx) = spsc::channel(capacity.max(PREFIX + 1));
    (
        AudioSide {
            requests: request_tx,
            responses: response_rx,
        },
        WorkerSide {
            requests: request_rx,
            responses: response_tx,
        },
    )
}

/// The `worker:schedule` feature over one [`AudioSide`].
///
/// The plug-in calls `schedule_work` only from its audio callback (the LV2 worker contract),
/// the one thread that uses the audio side, so the cell is never shared between threads.
#[derive(Debug)]
pub struct ScheduleFeature {
    audio: Arc<UnsafeCell<AudioSide>>,
    raw: Arc<RawSchedule>,
}

/// Keeps the record and the queues of a [`ScheduleFeature`] in place after the feature is gone:
/// the plug-in may keep the pointers for its whole life, and its state calls get them again.
#[derive(Debug)]
pub struct ScheduleKeep {
    _audio: Arc<UnsafeCell<AudioSide>>,
    _raw: Arc<RawSchedule>,
}

// SAFETY: moving the feature moves its use of the audio side with it; the plug-in reaches it
// only from the audio callback of the instance that owns this feature, or from a state call while
// no block runs.
unsafe impl Send for ScheduleFeature {}
// SAFETY: a keep never touches what it holds; it only delays the free.
unsafe impl Send for ScheduleKeep {}

unsafe extern "C" fn schedule_entry(handle: *mut c_void, size: u32, data: *const c_void) -> u32 {
    if handle.is_null() || (data.is_null() && size > 0) {
        return STATUS_ERR_UNKNOWN;
    }
    // SAFETY: `handle` is the audio side cell of a live `ScheduleFeature`, used only from the
    // instance's audio callback (see the type's contract); `data` holds `size` bytes.
    unsafe {
        let requests = &mut (*handle.cast::<AudioSide>()).requests;
        let bytes = if size == 0 {
            &[][..]
        } else {
            core::slice::from_raw_parts(data.cast::<u8>(), size as usize)
        };
        push_message(requests, bytes)
    }
}

impl ScheduleFeature {
    /// The feature over `audio`.
    #[must_use]
    #[allow(
        clippy::arc_with_non_send_sync,
        reason = "a keep is dropped on another thread; the types above carry the Send promise"
    )]
    pub fn new(audio: AudioSide) -> Self {
        let audio = Arc::new(UnsafeCell::new(audio));
        let raw = Arc::new(RawSchedule {
            handle: audio.get().cast(),
            schedule_work: schedule_entry,
        });
        Self { audio, raw }
    }

    /// What has to live as long as the plug-in instance.
    #[must_use]
    pub fn keep(&self) -> ScheduleKeep {
        ScheduleKeep {
            _audio: Arc::clone(&self.audio),
            _raw: Arc::clone(&self.raw),
        }
    }

    /// The feature record; valid while `self` or a [`ScheduleKeep`] of it lives.
    #[must_use]
    pub fn feature(&self) -> Feature {
        Feature {
            uri: WORKER_SCHEDULE.as_ptr(),
            data: core::ptr::from_ref(&*self.raw).cast_mut().cast(),
        }
    }

    /// Hands every queued response to `deliver` in the audio callback after `run` (see
    /// [`AudioSide::deliver_responses`]).
    pub fn deliver_responses(&mut self, buffer: &mut [u8], deliver: impl FnMut(&[u8])) -> usize {
        // SAFETY: only this call uses the response queue, and `&mut self` keeps it to one at a
        // time; a plug-in that schedules more work from `deliver` reaches the request queue.
        let responses = unsafe { &mut (*self.audio.get()).responses };
        deliver_from(responses, buffer, deliver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_responses_cross_whole_and_refuse_when_full() {
        let (mut audio, mut worker) = queues(16);
        assert_eq!(audio.schedule(&[1, 2, 3]), STATUS_SUCCESS);
        // 7 of 16 used: a 6-byte message needs 10.
        assert_eq!(audio.schedule(&[0; 6]), STATUS_ERR_NO_SPACE);
        assert_eq!(audio.schedule(&[4, 5]), STATUS_SUCCESS);
        let mut buffer = [0u8; 8];
        assert_eq!(worker.next_request(&mut buffer), Some(3));
        assert_eq!(&buffer[..3], &[1, 2, 3]);
        assert_eq!(worker.next_request(&mut buffer), Some(2));
        assert_eq!(worker.next_request(&mut buffer), None);
        assert_eq!(worker.respond(b"ok"), STATUS_SUCCESS);
        assert_eq!(worker.respond(&[9; 3]), STATUS_SUCCESS);
        let mut seen = Vec::new();
        let delivered = audio.deliver_responses(&mut buffer, |m| seen.push(m.to_vec()));
        assert_eq!(delivered, 2);
        assert_eq!(seen, vec![b"ok".to_vec(), vec![9; 3]]);
    }

    #[test]
    fn a_message_longer_than_the_buffer_is_skipped_not_split() {
        let (mut audio, mut worker) = queues(64);
        assert_eq!(audio.schedule(&[7; 20]), STATUS_SUCCESS);
        assert_eq!(audio.schedule(&[8; 2]), STATUS_SUCCESS);
        let mut small = [0u8; 4];
        assert_eq!(worker.next_request(&mut small), Some(2));
        assert_eq!(worker.next_request(&mut small), None);
        assert_eq!(&small[..2], &[8, 8]);
    }

    #[test]
    fn the_c_entry_point_queues_into_the_audio_side() {
        let (audio, mut worker) = queues(32);
        let mut feature = ScheduleFeature::new(audio);
        let record = feature.feature();
        // SAFETY: the record points at the live `RawSchedule` of `feature`; this test thread
        // stands in for the audio callback.
        unsafe {
            assert_eq!(CStr::from_ptr(record.uri), WORKER_SCHEDULE);
            let raw = &*record.data.cast::<RawSchedule>();
            let data = [5u8, 6];
            assert_eq!(
                (raw.schedule_work)(raw.handle, 2, data.as_ptr().cast()),
                STATUS_SUCCESS
            );
            assert_eq!(
                (raw.schedule_work)(raw.handle, 2, core::ptr::null()),
                STATUS_ERR_UNKNOWN
            );
        }
        let mut buffer = [0u8; 4];
        assert_eq!(worker.next_request(&mut buffer), Some(2));
        assert_eq!(worker.respond(&[1]), STATUS_SUCCESS);
        assert_eq!(feature.deliver_responses(&mut buffer, |_| {}), 1);
    }
}
