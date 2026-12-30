//! What one IOProc does per device cycle, platform independent so it is tested everywhere: copy
//! the active input channels out of the device's interleaved buffers into planar buffers, call the
//! stream callback (or feed the FIFO to the other device), write the planar output back at the
//! planned channel positions and silence the rest. The macOS layer only turns the HAL's
//! `AudioBufferList`s into [`DeviceInput`] / [`DeviceOutput`].
//!
//! Everything after [`Cycle::new`] runs on the device's IO thread: no allocation, no lock, no
//! panic across the IOProc (the callback runs under `catch_unwind`).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hyperion_core::AudioBuffer;
use hyperion_rt::{AtomicF32, HostTime, RtScope};

use super::bridge::{BridgeRead, BridgeReader, BridgeWriter};
use crate::channel_map::{ChannelSlot, deinterleave_from, interleave_into};
use crate::events::EventHub;
use crate::{AudioCallback, AudioIo, StreamTime};

/// Time constant of the DSP-load average.
const LOAD_TIME_CONSTANT_S: f32 = 0.1;

/// The device's input buffers for one cycle (read only).
pub(crate) trait DeviceInput {
    /// Interleaved samples of buffer `index`, `None` when the device left it out.
    fn buffer(&self, index: usize) -> Option<&[f32]>;
}

/// The device's output buffers for one cycle.
pub(crate) trait DeviceOutput {
    /// Number of buffers.
    fn count(&self) -> usize;
    /// Interleaved samples of buffer `index`, `None` when the device left it out.
    fn buffer_mut(&mut self, index: usize) -> Option<&mut [f32]>;
}

/// Frames in a HAL buffer of `bytes` bytes carrying `channels` interleaved `f32` channels.
pub(crate) fn frames_in(bytes: u32, channels: u32) -> usize {
    if channels == 0 {
        0
    } else {
        bytes as usize / (channels as usize * size_of::<f32>())
    }
}

/// Counters and flags shared by a stream's IOProcs, its listeners and its handle.
#[derive(Debug, Default)]
pub(crate) struct StreamShared {
    pub(crate) hub: Arc<EventHub>,
    /// Callback periods run.
    pub(crate) periods: AtomicU64,
    /// Xruns: processor overloads reported by the HAL and FIFO resets.
    pub(crate) xruns: AtomicU64,
    /// Smoothed DSP load.
    pub(crate) load: AtomicF32,
    /// The stream cannot run any more (device lost, callback panic).
    pub(crate) invalidated: AtomicBool,
}

impl StreamShared {
    /// Counts an xrun and reports it. Real-time safe.
    pub(crate) fn xrun(&self, input: bool, output: bool) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
        self.hub.rt_xrun(input, output);
    }
}

/// Lets IOProc calls in while the stream runs and lets `stop` wait for the last one to leave.
#[derive(Debug, Default)]
pub(crate) struct Gate {
    open: AtomicBool,
    inside: AtomicU32,
    /// The next cycle is the first after a start.
    fresh: AtomicBool,
}

impl Gate {
    /// Lets cycles in (before `AudioDeviceStart`).
    pub(crate) fn open(&self) {
        self.fresh.store(true, Ordering::SeqCst);
        self.open.store(true, Ordering::SeqCst);
    }

    /// IOProc entry: a pass while the gate is open, `None` once [`close`](Self::close) ran.
    /// Real-time safe.
    pub(crate) fn enter(&self) -> Option<GatePass<'_>> {
        // Counting in before reading `open` (both SeqCst) means `close` either sees this call
        // inside or this call sees the gate closed.
        self.inside.fetch_add(1, Ordering::SeqCst);
        if self.open.load(Ordering::SeqCst) {
            Some(GatePass { gate: self })
        } else {
            self.inside.fetch_sub(1, Ordering::SeqCst);
            None
        }
    }

    /// Stops letting cycles in; a cycle already inside finishes.
    pub(crate) fn close(&self) {
        self.open.store(false, Ordering::SeqCst);
    }

    /// Waits until no cycle is inside, at most `timeout`. Not real-time safe (sleeps).
    pub(crate) fn wait_idle(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        while self.inside.load(Ordering::SeqCst) != 0 {
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// After the IOProc was stopped: waits up to `timeout` for the last call to leave. When a
    /// call is still inside, `owner` (the IOProc's client data, which holds this gate) is kept
    /// alive for good, one strong count never given back, so the call never runs on freed
    /// memory; a small leak in a stuck HAL beats a use-after-free. `false` then.
    pub(crate) fn settle_or_keep<T>(&self, owner: &Arc<T>, timeout: Duration) -> bool {
        let idle = self.wait_idle(timeout);
        if !idle {
            core::mem::forget(Arc::clone(owner));
        }
        idle
    }
}

/// One IOProc call inside the [`Gate`].
#[derive(Debug)]
pub(crate) struct GatePass<'a> {
    gate: &'a Gate,
}

impl GatePass<'_> {
    /// `true` for the first cycle after a start (once).
    pub(crate) fn take_fresh(&self) -> bool {
        self.gate.fresh.swap(false, Ordering::AcqRel)
    }
}

impl Drop for GatePass<'_> {
    fn drop(&mut self) {
        self.gate.inside.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The stream's frame position from the HAL's sample times.
#[derive(Debug, Default)]
pub(crate) struct SampleClock {
    position: u64,
    expected: Option<f64>,
}

impl SampleClock {
    /// Forgets the previous cycle (after a start: the HAL's sample time may restart).
    pub(crate) fn restart(&mut self) {
        self.expected = None;
    }

    /// Advances over one cycle of `frames` frames whose first frame has the device sample time
    /// `sample_time` (when the HAL stamps it). Returns the stream position of that first frame
    /// and whether frames were skipped since the previous cycle; skipped frames advance the
    /// position too.
    pub(crate) fn advance(&mut self, sample_time: Option<f64>, frames: usize) -> (u64, bool) {
        let mut skipped = false;
        if let (Some(now), Some(expected)) = (sample_time, self.expected) {
            let gap = now - expected;
            if gap.abs() >= 0.5 {
                skipped = true;
                if gap > 0.0 {
                    self.position += u64::from(super::model::whole(gap));
                }
            }
        }
        let position = self.position;
        self.position += frames as u64;
        #[allow(clippy::cast_precision_loss)]
        let next = sample_time.map(|t| t + frames as f64);
        self.expected = next;
        (position, skipped)
    }
}

/// Timing of one device cycle as the HAL stamps it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CycleTime {
    /// Host clock (ns) of the cycle's first frame.
    pub(crate) host_ns: u64,
    /// Device sample time of the first frame, when valid.
    pub(crate) sample_time: Option<f64>,
}

/// The callback side of a stream.
pub(crate) struct Runner {
    callback: Box<dyn AudioCallback>,
    /// Input from the other device (two-device streams).
    bridge: Option<BridgeReader>,
    output: AudioBuffer,
    rate: u32,
    panicked: bool,
    load: f32,
}

impl Runner {
    /// Runs `callback` with `output_channels` planar output channels for periods of up to
    /// `capacity` frames at `rate`. Allocates.
    pub(crate) fn new(
        callback: Box<dyn AudioCallback>,
        bridge: Option<BridgeReader>,
        output_channels: usize,
        capacity: usize,
        rate: u32,
    ) -> Self {
        Self {
            callback,
            bridge,
            output: AudioBuffer::new(output_channels, capacity.max(1)),
            rate: rate.max(1),
            panicked: false,
            load: 0.0,
        }
    }
}

/// What an IOProc does with the input it captured.
pub(crate) enum Role {
    /// Calls the stream callback and renders its output: the only IOProc of a stream, or the
    /// output device's of a two-device stream.
    Run(Box<Runner>),
    /// The input device's IOProc of a two-device stream: queues the input for the other one.
    Feed(BridgeWriter),
}

/// The state one IOProc owns.
pub(crate) struct Cycle {
    /// Active input channels read from this device, in callback order.
    capture: Vec<ChannelSlot>,
    /// Active output channels written to this device, in callback order.
    render: Vec<ChannelSlot>,
    /// Planar input: the captured channels, or the bridged ones.
    input: AudioBuffer,
    role: Role,
    clock: SampleClock,
    shared: Arc<StreamShared>,
}

impl Cycle {
    /// An IOProc reading `capture` and writing `render` on its device, with `input_channels`
    /// planar input channels (the captured ones, or the bridged ones for a reader) and periods of
    /// up to `capacity` frames (longer device cycles are processed in pieces). Allocates.
    pub(crate) fn new(
        capture: Vec<ChannelSlot>,
        render: Vec<ChannelSlot>,
        input_channels: usize,
        capacity: usize,
        role: Role,
        shared: Arc<StreamShared>,
    ) -> Self {
        Self {
            capture,
            render,
            input: AudioBuffer::new(input_channels, capacity.max(1)),
            role,
            clock: SampleClock::default(),
            shared,
        }
    }

    /// One device cycle of `frames` frames. Real-time safe.
    pub(crate) fn run<I, O>(
        &mut self,
        frames: usize,
        time: CycleTime,
        fresh: bool,
        input: &I,
        output: &mut O,
    ) where
        I: DeviceInput + ?Sized,
        O: DeviceOutput + ?Sized,
    {
        let _rt = RtScope::enter();
        if fresh {
            self.clock.restart();
        }
        let (position, skipped) = self.clock.advance(time.sample_time, frames);
        // Channels the stream does not drive stay silent.
        for index in 0..output.count() {
            if let Some(buffer) = output.buffer_mut(index) {
                buffer.fill(0.0);
            }
        }
        let piece = self.input.capacity();
        let mut start = 0;
        while start < frames {
            let len = (frames - start).min(piece);
            self.capture_piece(input, start, len);
            let first = start == 0;
            match &mut self.role {
                Role::Feed(writer) => {
                    // A dropped period is counted by the reader when it resets.
                    let _ = writer.write(&self.input.view());
                }
                Role::Run(runner) => {
                    let offset_ns = start as u64 * 1_000_000_000 / u64::from(runner.rate);
                    let time = StreamTime {
                        sample_position: position + start as u64,
                        host_time_ns: time.host_ns + offset_ns,
                        discontinuity: first && skipped,
                    };
                    process(runner, &mut self.input, len, time, &self.shared);
                    render_piece(&self.render, &runner.output, start, output);
                }
            }
            start += len;
        }
    }

    /// Copies frames `start..start + len` of the active input channels into the planar input.
    fn capture_piece<I: DeviceInput + ?Sized>(&mut self, input: &I, start: usize, len: usize) {
        self.input.set_frames(len);
        let mut planar = self.input.view_mut();
        for (index, slot) in self.capture.iter().enumerate() {
            let Some(dst) = planar.get_channel_mut(index) else {
                break;
            };
            let stride = usize::from(slot.stride);
            let copied = input
                .buffer(usize::from(slot.buffer))
                .and_then(|buffer| buffer.get(start * stride..))
                .map_or(0, |src| deinterleave_from(src, *slot, dst));
            if let Some(rest) = dst.get_mut(copied..) {
                rest.fill(0.0);
            }
        }
    }
}

/// Runs the callback for one piece of `len` frames.
fn process(
    runner: &mut Runner,
    input: &mut AudioBuffer,
    len: usize,
    mut time: StreamTime,
    shared: &StreamShared,
) {
    runner.output.set_frames(len);
    if let Some(bridge) = &mut runner.bridge
        && bridge.read(&mut input.view_mut()) == BridgeRead::Xrun
    {
        time.discontinuity = true;
        shared.xrun(true, false);
    }
    let begin = HostTime::now();
    if !runner.panicked {
        let callback = &mut runner.callback;
        let output = &mut runner.output;
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut io = AudioIo {
                frames: u32::try_from(len).unwrap_or(u32::MAX),
                input: input.view(),
                output: output.view_mut(),
                time,
            };
            callback.process(&mut io);
        }));
        if result.is_err() {
            runner.panicked = true;
            shared.invalidated.store(true, Ordering::Release);
            shared.hub.rt_panicked();
        }
    }
    if runner.panicked {
        runner.output.clear();
    }
    #[allow(clippy::cast_precision_loss)]
    let period_s = len as f32 / runner.rate as f32;
    let elapsed_s = begin.elapsed().as_secs_f32();
    let ratio = if period_s > 0.0 {
        elapsed_s / period_s
    } else {
        0.0
    };
    let alpha = 1.0 - (-period_s / LOAD_TIME_CONSTANT_S).exp();
    runner.load += alpha * (ratio - runner.load);
    shared.load.store(runner.load, Ordering::Relaxed);
    shared.periods.fetch_add(1, Ordering::Relaxed);
}

/// Writes the planar output of one piece at its device channel positions.
fn render_piece<O: DeviceOutput + ?Sized>(
    render: &[ChannelSlot],
    planar: &AudioBuffer,
    start: usize,
    output: &mut O,
) {
    let planar = planar.view();
    for (index, slot) in render.iter().enumerate() {
        let Some(src) = planar.get_channel(index) else {
            break;
        };
        let stride = usize::from(slot.stride);
        if let Some(dst) = output
            .buffer_mut(usize::from(slot.buffer))
            .and_then(|buffer| buffer.get_mut(start * stride..))
        {
            interleave_into(src, *slot, dst);
        }
    }
}

#[cfg(test)]
impl DeviceInput for [Vec<f32>] {
    fn buffer(&self, index: usize) -> Option<&[f32]> {
        self.get(index).map(Vec::as_slice)
    }
}

#[cfg(test)]
impl DeviceOutput for [Vec<f32>] {
    fn count(&self) -> usize {
        self.len()
    }

    fn buffer_mut(&mut self, index: usize) -> Option<&mut [f32]> {
        self.get_mut(index).map(Vec::as_mut_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallbackFn;
    use crate::coreaudio::bridge::bridge;
    use std::sync::Mutex;

    /// A stop that times out with a call still
    /// inside the gate keeps the IOProc's client data alive instead of freeing it under the
    /// call; an idle gate gives it back.
    #[test]
    fn a_stuck_ioproc_call_keeps_its_context_alive() {
        let stuck = Arc::new(Gate::default());
        stuck.open();
        let pass = stuck.enter().unwrap();
        stuck.close();
        assert!(!stuck.settle_or_keep(&stuck, Duration::from_millis(5)));
        drop(pass);
        let weak = Arc::downgrade(&stuck);
        drop(stuck);
        assert!(
            weak.upgrade().is_some(),
            "kept: the stuck call may still use it"
        );

        let idle = Arc::new(Gate::default());
        idle.open();
        drop(idle.enter().unwrap());
        idle.close();
        assert!(idle.settle_or_keep(&idle, Duration::from_millis(5)));
        let weak = Arc::downgrade(&idle);
        drop(idle);
        assert!(weak.upgrade().is_none(), "freed: no call was inside");
    }

    fn slot(buffer: u16, offset: u16, stride: u16) -> ChannelSlot {
        ChannelSlot {
            buffer,
            offset,
            stride,
        }
    }

    fn bits(samples: &[f32]) -> Vec<u32> {
        samples.iter().map(|s| s.to_bits()).collect()
    }

    /// Callback that copies input channel `i` to output channel `i` plus `10 × (i + 1)` and
    /// records the stream times it saw.
    fn adder(times: Arc<Mutex<Vec<StreamTime>>>) -> Box<dyn AudioCallback> {
        Box::new(CallbackFn(move |io: &mut AudioIo<'_>| {
            times.lock().unwrap().push(io.time);
            for ch in 0..io.output.num_channels() {
                #[allow(clippy::cast_precision_loss)]
                let add = 10.0 * (ch + 1) as f32;
                let input = io.input.get_channel(ch);
                for (frame, out) in io.output.channel_mut(ch).iter_mut().enumerate() {
                    *out = input.map_or(0.0, |c| c[frame]) + add;
                }
            }
        }))
    }

    #[test]
    fn duplex_cycle_maps_channels_and_silences_the_rest() {
        let shared = Arc::new(StreamShared::default());
        let times = Arc::new(Mutex::new(Vec::new()));
        // Input: device channel 3 (buffer 1, offset 1 of 2) and channel 0 (buffer 0 of 1).
        // Output: device channels 1 and 0 of one stereo buffer, a second buffer left alone.
        let runner = Runner::new(adder(Arc::clone(&times)), None, 2, 2, 48_000);
        let mut cycle = Cycle::new(
            vec![slot(1, 1, 2), slot(0, 0, 1)],
            vec![slot(0, 1, 2), slot(0, 0, 2)],
            2,
            2,
            Role::Run(Box::new(runner)),
            Arc::clone(&shared),
        );
        let input = [vec![1.0, 2.0, 3.0], vec![0.0, 0.5, 0.0, 1.5, 0.0, 2.5]];
        let mut output = [vec![9.0; 6], vec![9.0; 3]];
        let time = CycleTime {
            host_ns: 1_000,
            sample_time: Some(100.0),
        };
        // Three frames through a two-frame buffer: two pieces.
        cycle.run(3, time, true, &input[..], &mut output[..]);
        // Callback channel 0 = device input 3 + 10 → device output 1; channel 1 = input 0 + 20
        // → output 0.
        assert_eq!(
            bits(&output[0]),
            bits(&[21.0, 10.5, 22.0, 11.5, 23.0, 12.5])
        );
        assert_eq!(bits(&output[1]), bits(&[0.0; 3]));
        let seen = times.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].sample_position, 0);
        assert_eq!(seen[1].sample_position, 2);
        assert_eq!(seen[1].host_time_ns, 1_000 + 2 * 1_000_000_000 / 48_000);
        assert!(!seen[0].discontinuity);
        assert_eq!(shared.periods.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn missing_input_buffers_read_as_silence() {
        let shared = Arc::new(StreamShared::default());
        let runner = Runner::new(adder(Arc::default()), None, 1, 8, 48_000);
        let mut cycle = Cycle::new(
            vec![slot(3, 0, 1)],
            vec![slot(0, 0, 1)],
            1,
            8,
            Role::Run(Box::new(runner)),
            shared,
        );
        let input: [Vec<f32>; 0] = [];
        let mut output = [vec![5.0; 4]];
        cycle.run(4, CycleTime::default(), true, &input[..], &mut output[..]);
        assert_eq!(bits(&output[0]), bits(&[10.0; 4]));
    }

    #[test]
    fn two_devices_run_through_the_fifo() {
        let shared = Arc::new(StreamShared::default());
        let (writer, reader) = bridge(1, 64, 4);
        let mut feeder = Cycle::new(
            vec![slot(0, 1, 2)],
            Vec::new(),
            1,
            4,
            Role::Feed(writer),
            Arc::clone(&shared),
        );
        let runner = Runner::new(adder(Arc::default()), Some(reader), 1, 4, 48_000);
        let mut player = Cycle::new(
            Vec::new(),
            vec![slot(0, 0, 1)],
            1,
            4,
            Role::Run(Box::new(runner)),
            Arc::clone(&shared),
        );
        let none: [Vec<f32>; 0] = [];
        let mut ignored: [Vec<f32>; 0] = [];
        let mut output = [vec![0.0; 4]];
        let capture = |first: f32| {
            [(0..8u8)
                .map(|i| first + f32::from(i / 2))
                .collect::<Vec<_>>()]
        };
        // Priming: silence (the callback adds 10).
        player.run(4, CycleTime::default(), true, &none[..], &mut output[..]);
        assert_eq!(bits(&output[0]), bits(&[10.0; 4]));
        feeder.run(
            4,
            CycleTime::default(),
            true,
            &capture(1.0)[..],
            &mut ignored[..],
        );
        feeder.run(
            4,
            CycleTime::default(),
            false,
            &capture(5.0)[..],
            &mut ignored[..],
        );
        player.run(4, CycleTime::default(), false, &none[..], &mut output[..]);
        assert_eq!(bits(&output[0]), bits(&[11.0, 12.0, 13.0, 14.0]));
        player.run(4, CycleTime::default(), false, &none[..], &mut output[..]);
        assert_eq!(bits(&output[0]), bits(&[15.0, 16.0, 17.0, 18.0]));
        assert_eq!(shared.xruns.load(Ordering::Relaxed), 0);
        // Underrun: zero-filled input and one xrun.
        player.run(4, CycleTime::default(), false, &none[..], &mut output[..]);
        assert_eq!(bits(&output[0]), bits(&[10.0; 4]));
        assert_eq!(shared.xruns.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn panicking_callback_is_silenced_and_invalidates() {
        let shared = Arc::new(StreamShared::default());
        let callback = Box::new(CallbackFn(|_: &mut AudioIo<'_>| panic!("callback bug")));
        let runner = Runner::new(callback, None, 1, 4, 48_000);
        let mut cycle = Cycle::new(
            Vec::new(),
            vec![slot(0, 0, 1)],
            0,
            4,
            Role::Run(Box::new(runner)),
            Arc::clone(&shared),
        );
        let none: [Vec<f32>; 0] = [];
        let mut output = [vec![3.0; 4]];
        cycle.run(4, CycleTime::default(), true, &none[..], &mut output[..]);
        assert_eq!(bits(&output[0]), bits(&[0.0; 4]));
        assert!(shared.invalidated.load(Ordering::Acquire));
    }

    #[test]
    fn sample_clock_follows_the_hal_sample_time() {
        let mut clock = SampleClock::default();
        assert_eq!(clock.advance(Some(1_000.0), 64), (0, false));
        assert_eq!(clock.advance(Some(1_064.0), 64), (64, false));
        // 64 frames skipped.
        assert_eq!(clock.advance(Some(1_192.0), 64), (192, true));
        // No time stamp: counts on.
        assert_eq!(clock.advance(None, 64), (256, false));
        clock.restart();
        assert_eq!(clock.advance(Some(0.0), 64), (320, false));
        assert_eq!(frames_in(2_048, 2), 256);
        assert_eq!(frames_in(2_048, 0), 0);
    }

    #[test]
    fn gate_lets_cycles_in_only_while_open() {
        let gate = Gate::default();
        assert!(gate.enter().is_none());
        gate.open();
        let pass = gate.enter().unwrap();
        assert!(pass.take_fresh());
        assert!(!pass.take_fresh());
        gate.close();
        assert!(gate.enter().is_none());
        // The cycle still inside keeps `wait_idle` waiting.
        assert!(!gate.wait_idle(Duration::from_millis(5)));
        drop(pass);
        assert!(gate.wait_idle(Duration::from_millis(5)));
    }
}
