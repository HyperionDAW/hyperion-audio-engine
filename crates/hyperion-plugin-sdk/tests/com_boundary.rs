//! What a host sees at the edge of the module: the plug-in is exported into this test program and
//! called through its raw VST3 interfaces, with hosts that behave badly too. The program counts
//! the allocations of its own thread, so "no allocation in `process`" is measured, not assumed.
#![allow(
    clippy::unwrap_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::unnecessary_cast,
    reason = "test code: exact expected values, small sizes, enum types differ per platform"
)]

use std::alloc::{GlobalAlloc, Layout as MemoryLayout, System};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};

use hyperion_plugin_sdk::state::{StateEnvelope, StateError};
use hyperion_plugin_sdk::{
    BusConfig, ClassId, Editor, EditorHost, Event as Heard, EventBody, KeyPress, Layout,
    OpenFailed, ParamInfo, ParentWindow, Plugin, PluginInfo, ProcessContext, Setup, Size, class_id,
    export_vst3, stable_id,
};
use vst3::Steinberg::Vst::{
    AudioBusBuffers, AudioBusBuffers__type0, Event, Event_::EventTypes_, Event__type0,
    IAudioProcessor, IAudioProcessorTrait, IComponent, IComponentTrait, IEditController,
    IEditControllerTrait, IEventList, IEventListTrait, IMidiMapping, IMidiMappingTrait,
    IParamValueQueue, IParamValueQueueTrait, IParameterChanges, IParameterChangesTrait,
    NoteOffEvent, NoteOnEvent, ParamID, ParamValue, ProcessData, ProcessModes_, ProcessSetup,
    SymbolicSampleSizes_,
};
use vst3::Steinberg::{
    IBStream, IBStreamTrait, IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewContentScaleSupport,
    IPlugViewContentScaleSupportTrait, IPlugViewTrait, IPluginBaseTrait, IPluginFactory,
    IPluginFactoryTrait, ViewRect, int32, int64, kInvalidArgument, kResultFalse, kResultOk,
    kResultTrue, tresult,
};
use vst3::{Class, ComPtr, ComWrapper, Interface};

/// Counts what the current thread allocates and frees.
struct Counting;

thread_local! {
    static CALLS: Cell<usize> = const { Cell::new(0) };
}

fn count() {
    // The thread may be ending: then nothing is measured any more.
    let _ = CALLS.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: every call goes to the system allocator unchanged; counting does not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: MemoryLayout) -> *mut u8 {
        count();
        // SAFETY: the caller's contract, passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: MemoryLayout) {
        count();
        // SAFETY: the caller's contract, passed on.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: MemoryLayout, size: usize) -> *mut u8 {
        count();
        // SAFETY: the caller's contract, passed on.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocator calls of this thread while `f` runs.
fn allocations(f: impl FnOnce()) -> usize {
    let before = CALLS.get();
    f();
    CALLS.get() - before
}

const PROBE: ClassId = class_id(0x50524F42, 0x45000000, 0, 1);
const FRAMES: usize = 64;

/// Output = `level` per frame, plus 1 from the first note of the block on. Panics while `trip`
/// is on. The tail comes with the state.
struct Probe {
    tail: u32,
}

impl Plugin for Probe {
    const INFO: PluginInfo = PluginInfo::instrument("Probe", PROBE).state_version(3);

    fn new() -> Self {
        Self { tail: 0 }
    }

    fn params() -> Vec<ParamInfo> {
        vec![
            ParamInfo::continuous("level", "Level", 0.0, 1.0, 0.5),
            ParamInfo::toggle("trip", "Trip", false),
        ]
    }

    fn buses() -> BusConfig {
        BusConfig::stereo_instrument()
    }

    fn prepare(&mut self, _setup: &Setup, _layout: &Layout) {}

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        assert!(ctx.param(1).value() < 0.5, "tripped");
        HEARD.with_borrow_mut(|h| h.extend(ctx.events().iter().take(h.capacity() - h.len())));
        let level = ctx.param(0);
        let note = ctx
            .events()
            .iter()
            .find(|e| matches!(e.body, EventBody::NoteOn { .. }))
            .map(|e| e.frame as usize);
        let frames = ctx.frames();
        for channel in ctx.channels_mut() {
            for (start, end, value) in level.segments(frames) {
                channel[start..end].fill(value as f32);
            }
            if let Some(at) = note {
                for s in &mut channel[at..] {
                    *s += 1.0;
                }
            }
        }
    }

    fn save_extra(&self) -> Vec<u8> {
        if let Some(run) = WHILE_SAVING.take() {
            run();
        }
        b"probe".to_vec()
    }

    fn load_extra(&mut self, version: u32, data: &[u8]) -> Result<(), StateError> {
        self.tail = match data {
            b"probe" if version == 3 => 0,
            b"probe, long" if version == 3 => LONG_TAIL,
            _ => return Err(StateError::Refused),
        };
        Ok(())
    }

    fn tail(&self) -> u32 {
        self.tail
    }

    fn editor() -> Option<Box<dyn Editor>> {
        Some(Box::new(ProbeWindow(Size::new(100, 50))))
    }
}

export_vst3!(Probe);

/// The tail of a probe with the extra state `probe, long`.
const LONG_TAIL: u32 = 4_800;

thread_local! {
    /// The events the probe got, as many as a test made room for.
    static HEARD: RefCell<Vec<Heard>> = const { RefCell::new(Vec::new()) };
    /// Runs once while the probe saves its state, so while the engine is taken.
    static WHILE_SAVING: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    /// The call of the window that panics.
    static WINDOW_TRIP: Cell<&'static str> = const { Cell::new("") };
    /// The calls the window got.
    static WINDOW_CALLS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static WINDOW_KEYS: RefCell<Vec<KeyPress>> = const { RefCell::new(Vec::new()) };
}

fn window_call(name: &'static str) {
    WINDOW_CALLS.with_borrow_mut(|c| c.push(name));
    assert!(WINDOW_TRIP.get() != name, "the window tripped");
}

/// A window without a window. It learns in `open` that its screen has 200 %.
struct ProbeWindow(Size);

impl Editor for ProbeWindow {
    fn size(&self) -> Size {
        self.0
    }

    fn open(&mut self, _parent: ParentWindow, _host: EditorHost) -> Result<(), OpenFailed> {
        window_call("open");
        self.0 = Size::new(200, 100);
        Ok(())
    }

    fn close(&mut self) {
        window_call("close");
    }

    fn set_size(&mut self, size: Size) {
        window_call("set_size");
        self.0 = size;
    }

    fn set_scale(&mut self, scale: f64) {
        window_call("set_scale");
        self.0 = Size::new(100, 50).scaled(scale);
    }

    fn key(&mut self, key: KeyPress) -> bool {
        window_call("key");
        WINDOW_KEYS.with_borrow_mut(|k| k.push(key));
        key.character == Some('a')
    }
}

/// An instance of class `id` as interface `I`: the result code and the object.
fn create<I: Interface>(id: &ClassId) -> (tresult, Option<ComPtr<I>>) {
    // SAFETY: the module entry returns a factory with one reference for the caller.
    let factory = unsafe { ComPtr::<IPluginFactory>::from_raw(GetPluginFactory().cast()) }.unwrap();
    let mut obj: *mut c_void = null_mut();
    let iid = I::IID;
    // SAFETY: two 16-byte ids and a valid out-pointer; the object comes with one reference.
    unsafe {
        let result = factory.createInstance(id.as_ptr().cast(), iid.as_ptr().cast(), &raw mut obj);
        (result, ComPtr::from_raw(obj.cast()))
    }
}

/// A component, initialized and active at 48 kHz.
fn active() -> (ComPtr<IComponent>, ComPtr<IAudioProcessor>) {
    let component = create::<IComponent>(&PROBE).1.unwrap();
    let processor = component.cast::<IAudioProcessor>().unwrap();
    let mut setup = setup();
    // SAFETY: the calls of a host in their order; a null host context is allowed.
    unsafe {
        assert_eq!(component.initialize(null_mut()), kResultOk);
        assert_eq!(processor.setupProcessing(&raw mut setup), kResultOk);
        assert_eq!(component.setActive(1), kResultOk);
        assert_eq!(processor.setProcessing(1), kResultOk);
    }
    (component, processor)
}

fn setup() -> ProcessSetup {
    ProcessSetup {
        processMode: ProcessModes_::kRealtime as int32,
        symbolicSampleSize: SymbolicSampleSizes_::kSample32 as int32,
        maxSamplesPerBlock: FRAMES as int32,
        sampleRate: 48_000.0,
    }
}

/// The host's automation for one parameter.
struct Queue {
    id: ParamID,
    points: Vec<(int32, f64)>,
}

impl Class for Queue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for Queue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id
    }
    unsafe fn getPointCount(&self) -> int32 {
        self.points.len() as int32
    }
    unsafe fn getPoint(&self, i: int32, offset: *mut int32, value: *mut ParamValue) -> tresult {
        let Some(point) = self.points.get(i as usize) else {
            return kInvalidArgument;
        };
        // SAFETY: the plug-in passes two valid out-pointers.
        unsafe { (*offset, *value) = *point };
        kResultOk
    }
    unsafe fn addPoint(&self, _: int32, _: ParamValue, _: *mut int32) -> tresult {
        kResultFalse
    }
}

struct Changes(Vec<ComPtr<IParamValueQueue>>);

impl Class for Changes {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for Changes {
    unsafe fn getParameterCount(&self) -> int32 {
        // One more than there is: that queue is null.
        self.0.len() as int32 + 1
    }
    unsafe fn getParameterData(&self, i: int32) -> *mut IParamValueQueue {
        self.0.get(i as usize).map_or(null_mut(), ComPtr::as_ptr)
    }
    unsafe fn addParameterData(&self, _: *const ParamID, _: *mut int32) -> *mut IParamValueQueue {
        null_mut()
    }
}

/// Automation from `(key, points)` pairs.
fn changes(list: &[(&str, &[(int32, f64)])]) -> ComPtr<IParameterChanges> {
    let queues = list.iter().map(|(key, points)| Queue {
        id: stable_id(key),
        points: points.to_vec(),
    });
    changes_of(queues)
}

fn changes_of(queues: impl Iterator<Item = Queue>) -> ComPtr<IParameterChanges> {
    let queues = queues
        .map(|queue| ComWrapper::new(queue).to_com_ptr().unwrap())
        .collect();
    ComWrapper::new(Changes(queues)).to_com_ptr().unwrap()
}

/// A MIDI controller of channel 0 as a host sends it: a point of the parameter it is mapped to.
fn controller(number: i16, value: f64) -> ComPtr<IParameterChanges> {
    let mapping = create::<IMidiMapping>(&Probe::INFO.controller_class_id())
        .1
        .unwrap();
    let mut id = 0;
    // SAFETY: a valid out-pointer.
    let result = unsafe { mapping.getMidiControllerAssignment(0, 0, number, &raw mut id) };
    assert_eq!(result, kResultTrue);
    let points = vec![(0, value)];
    changes_of(std::iter::once(Queue { id, points }))
}

struct Events(Vec<Event>);

impl Class for Events {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for Events {
    unsafe fn getEventCount(&self) -> int32 {
        self.0.len() as int32
    }
    unsafe fn getEvent(&self, i: int32, e: *mut Event) -> tresult {
        let Some(event) = self.0.get(i as usize) else {
            return kInvalidArgument;
        };
        // SAFETY: the plug-in passes a valid out-pointer.
        unsafe { *e = *event };
        kResultOk
    }
    unsafe fn addEvent(&self, _: *mut Event) -> tresult {
        kResultFalse
    }
}

fn note(frame: int32, pitch: i16) -> Event {
    Event {
        busIndex: 0,
        sampleOffset: frame,
        ppqPosition: 0.0,
        flags: 0,
        r#type: EventTypes_::kNoteOnEvent as u16,
        __field0: Event__type0 {
            noteOn: NoteOnEvent {
                channel: 0,
                pitch,
                tuning: 0.0,
                velocity: 1.0,
                length: 0,
                noteId: -1,
            },
        },
    }
}

fn note_off(frame: int32, pitch: i16) -> Event {
    Event {
        r#type: EventTypes_::kNoteOffEvent as u16,
        __field0: Event__type0 {
            noteOff: NoteOffEvent {
                channel: 0,
                pitch,
                velocity: 0.0,
                noteId: -1,
                tuning: 0.0,
            },
        },
        ..note(frame, pitch)
    }
}

/// [`note`] as the plug-in gets it.
fn heard_on(frame: u32, key: u8) -> Heard {
    let body = EventBody::NoteOn {
        channel: 0,
        key,
        velocity: 1.0,
        tuning: 0.0,
        note_id: -1,
    };
    Heard { frame, body }
}

/// [`note_off`] as the plug-in gets it.
fn heard_off(frame: u32, key: u8) -> Heard {
    let body = EventBody::NoteOff {
        channel: 0,
        key,
        velocity: 0.0,
        note_id: -1,
    };
    Heard { frame, body }
}

/// What the probe hears while `f` runs.
fn heard(f: impl FnOnce()) -> Vec<Heard> {
    // More room than a block has events; the probe must not allocate.
    HEARD.set(Vec::with_capacity(8192));
    f();
    HEARD.take()
}

fn events(list: Vec<Event>) -> ComPtr<IEventList> {
    ComWrapper::new(Events(list)).to_com_ptr().unwrap()
}

/// One block of `frames` into two channels of `FRAMES`; the result code and what the call
/// allocated.
fn block(
    processor: &ComPtr<IAudioProcessor>,
    out: &mut [[f32; FRAMES]; 2],
    frames: usize,
    changes: Option<&ComPtr<IParameterChanges>>,
    events: Option<&ComPtr<IEventList>>,
) -> (tresult, usize) {
    let [left, right] = out;
    let mut channels = [left.as_mut_ptr(), right.as_mut_ptr()];
    let mut bus = AudioBusBuffers {
        numChannels: 2,
        silenceFlags: 0,
        __field0: AudioBusBuffers__type0 {
            channelBuffers32: channels.as_mut_ptr(),
        },
    };
    let mut data = ProcessData {
        processMode: ProcessModes_::kRealtime as int32,
        symbolicSampleSize: SymbolicSampleSizes_::kSample32 as int32,
        numSamples: frames as int32,
        numInputs: 0,
        numOutputs: 1,
        inputs: null_mut(),
        outputs: &raw mut bus,
        inputParameterChanges: changes.map_or(null_mut(), ComPtr::as_ptr),
        outputParameterChanges: null_mut(),
        inputEvents: events.map_or(null_mut(), ComPtr::as_ptr),
        outputEvents: null_mut(),
        processContext: null_mut(),
    };
    let mut result = kResultFalse;
    // SAFETY: every pointer in `data` lives until the call returns.
    let calls = allocations(|| result = unsafe { processor.process(&raw mut data) });
    (result, calls)
}

/// One block of a host that sends 64-bit samples although the plug-in refuses them.
fn block_of_f64(processor: &ComPtr<IAudioProcessor>, out: &mut [[f64; FRAMES]; 2]) -> tresult {
    let [left, right] = out;
    let mut channels = [left.as_mut_ptr(), right.as_mut_ptr()];
    let mut bus = AudioBusBuffers {
        numChannels: 2,
        silenceFlags: 0,
        __field0: AudioBusBuffers__type0 {
            channelBuffers64: channels.as_mut_ptr(),
        },
    };
    let mut data = ProcessData {
        processMode: ProcessModes_::kRealtime as int32,
        symbolicSampleSize: SymbolicSampleSizes_::kSample64 as int32,
        numSamples: FRAMES as int32,
        numInputs: 0,
        numOutputs: 1,
        inputs: null_mut(),
        outputs: &raw mut bus,
        inputParameterChanges: null_mut(),
        outputParameterChanges: null_mut(),
        inputEvents: null_mut(),
        outputEvents: null_mut(),
        processContext: null_mut(),
    };
    // SAFETY: every pointer in `data` lives until the call returns.
    unsafe { processor.process(&raw mut data) }
}

/// A stream in memory.
struct Memory {
    bytes: RefCell<Vec<u8>>,
    at: Cell<usize>,
}

impl Class for Memory {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for Memory {
    unsafe fn read(&self, buffer: *mut c_void, wanted: int32, got: *mut int32) -> tresult {
        let bytes = self.bytes.borrow();
        let rest = &bytes[self.at.get()..];
        let n = rest.len().min(wanted as usize);
        // SAFETY: the plug-in passes room for `wanted` bytes; the count pointer may be null.
        unsafe {
            std::ptr::copy_nonoverlapping(rest.as_ptr(), buffer.cast(), n);
            if let Some(got) = got.as_mut() {
                *got = n as int32;
            }
        }
        self.at.set(self.at.get() + n);
        kResultOk
    }
    unsafe fn write(&self, buffer: *mut c_void, n: int32, written: *mut int32) -> tresult {
        // SAFETY: the plug-in passes `n` bytes; the count pointer may be null.
        unsafe {
            let data = std::slice::from_raw_parts(buffer.cast::<u8>(), n as usize);
            self.bytes.borrow_mut().extend_from_slice(data);
            if let Some(written) = written.as_mut() {
                *written = n;
            }
        }
        kResultOk
    }
    unsafe fn seek(&self, _: int64, _: int32, _: *mut int64) -> tresult {
        kResultFalse
    }
    unsafe fn tell(&self, _: *mut int64) -> tresult {
        kResultFalse
    }
}

fn stream(bytes: Vec<u8>) -> (ComWrapper<Memory>, ComPtr<IBStream>) {
    let memory = ComWrapper::new(Memory {
        bytes: RefCell::new(bytes),
        at: Cell::new(0),
    });
    let ptr = memory.to_com_ptr().unwrap();
    (memory, ptr)
}

fn saved(component: &ComPtr<IComponent>) -> StateEnvelope {
    let (memory, ptr) = stream(Vec::new());
    // SAFETY: a live stream.
    assert_eq!(unsafe { component.getState(ptr.as_ptr()) }, kResultOk);
    StateEnvelope::decode(&memory.bytes.borrow()).unwrap()
}

fn load(component: &ComPtr<IComponent>, bytes: Vec<u8>) -> tresult {
    let (_memory, ptr) = stream(bytes);
    // SAFETY: a live stream.
    unsafe { component.setState(ptr.as_ptr()) }
}

#[test]
fn process_neither_allocates_nor_frees() {
    let (_component, processor) = active();
    let many: Vec<(int32, f64)> = (0..1000).map(|i| (i % 64, 0.25)).collect();
    let automation = changes(&[("level", &many), ("unknown", &[(0, 1.0)])]);
    let notes = events((0..3000).map(|i| note(i % 64, 60)).collect());
    let mut out = [[0.0; FRAMES]; 2];
    for _ in 0..4 {
        let done = block(
            &processor,
            &mut out,
            FRAMES,
            Some(&automation),
            Some(&notes),
        );
        assert_eq!(done, (kResultOk, 0));
    }
    // SAFETY: a restart as a host does it, some on the audio thread.
    let calls = allocations(|| unsafe {
        processor.setProcessing(0);
        processor.setProcessing(1);
    });
    assert_eq!(calls, 0);
    assert_eq!(out[0], [1.25; FRAMES]);
}

#[test]
fn automation_and_notes_arrive_on_their_frame() {
    let (_component, processor) = active();
    let automation = changes(&[("level", &[(16, 1.0)])]);
    let notes = events(vec![note(32, 60)]);
    let mut out = [[0.0; FRAMES]; 2];
    block(
        &processor,
        &mut out,
        FRAMES,
        Some(&automation),
        Some(&notes),
    );
    for channel in out {
        assert!(channel[..16].iter().all(|&s| s == 0.5));
        assert!(channel[16..32].iter().all(|&s| s == 1.0));
        assert!(channel[32..].iter().all(|&s| s == 2.0));
    }
}

#[test]
fn values_out_of_range_never_reach_the_plug_in() {
    let (component, processor) = active();
    let automation = changes(&[(
        "level",
        &[(-5, f64::NAN), (0, 7.0), (9999, f64::NEG_INFINITY)],
    )]);
    // A key above 127 is dropped; a frame outside the block moves to its edge.
    let notes = events(vec![note(0, 200), note(0, -1), note(9999, 60)]);
    let mut out = [[0.0; FRAMES]; 2];
    let done = block(
        &processor,
        &mut out,
        FRAMES,
        Some(&automation),
        Some(&notes),
    );
    assert_eq!(done, (kResultOk, 0));
    assert!(out[0][..FRAMES - 1].iter().all(|&s| s == 1.0), "{out:?}");
    assert_eq!(out[0][FRAMES - 1], 1.0, "level 0 plus the note");
    assert_eq!(saved(&component).param("level"), Some(0.0));
}

#[test]
fn a_panic_in_process_is_silence_until_the_next_activation() {
    let (component, processor) = active();
    let mut out = [[9.0; FRAMES]; 2];
    let trip = changes(&[("trip", &[(0, 1.0)])]);
    let (result, _) = block(&processor, &mut out, FRAMES, Some(&trip), None);
    assert_eq!((result, out), (kResultOk, [[0.0; FRAMES]; 2]));

    // Still silent, although the cause is gone.
    let healthy = changes(&[("trip", &[(0, 0.0)])]);
    out = [[9.0; FRAMES]; 2];
    let done = block(&processor, &mut out, FRAMES, Some(&healthy), None);
    assert_eq!((done, out), ((kResultOk, 0), [[0.0; FRAMES]; 2]));

    // SAFETY: off and on again, as a host does.
    unsafe {
        assert_eq!(component.setActive(0), kResultOk);
        assert_eq!(component.setActive(1), kResultOk);
    }
    block(&processor, &mut out, FRAMES, None, None);
    assert_eq!(out, [[0.5; FRAMES]; 2]);
}

#[test]
fn blocks_that_were_not_agreed_are_silent() {
    let component = create::<IComponent>(&PROBE).1.unwrap();
    let processor = component.cast::<IAudioProcessor>().unwrap();
    let mut out = [[9.0; FRAMES]; 2];
    let done = block(&processor, &mut out, FRAMES, None, None);
    assert_eq!(
        (done, out),
        ((kResultOk, 0), [[0.0; FRAMES]; 2]),
        "inactive"
    );

    let mut small = ProcessSetup {
        maxSamplesPerBlock: 32,
        ..setup()
    };
    // SAFETY: a valid setup.
    unsafe {
        assert_eq!(processor.setupProcessing(&raw mut small), kResultOk);
        assert_eq!(component.setActive(1), kResultOk);
    }
    out = [[9.0; FRAMES]; 2];
    let done = block(&processor, &mut out, FRAMES, None, None);
    assert_eq!(
        (done, out),
        ((kResultOk, 0), [[0.0; FRAMES]; 2]),
        "too long"
    );
    // An empty block takes values, and gives no sound.
    let level = changes(&[("level", &[(0, 1.0)])]);
    assert_eq!(
        block(&processor, &mut out, 0, Some(&level), None),
        (kResultOk, 0)
    );
    block(&processor, &mut out, 32, None, None);
    assert_eq!(out[0][..32], [1.0; 32]);
}

#[test]
fn a_note_of_an_empty_block_sounds_in_the_next_one() {
    let (_component, processor) = active();
    let mut out = [[9.0; FRAMES]; 2];
    let done = block(
        &processor,
        &mut out,
        0,
        None,
        Some(&events(vec![note(0, 60)])),
    );
    assert_eq!((done, out), ((kResultOk, 0), [[9.0; FRAMES]; 2]));
    let done = block(&processor, &mut out, FRAMES, None, None);
    assert_eq!((done, out), ((kResultOk, 0), [[1.5; FRAMES]; 2]));
    block(&processor, &mut out, FRAMES, None, None);
    assert_eq!(out, [[0.5; FRAMES]; 2], "once");
}

#[test]
fn events_of_empty_blocks_come_first_and_in_order() {
    let (_component, processor) = active();
    let mut out = [[0.0; FRAMES]; 2];
    let start = events(vec![note(3, 60)]);
    let end = events(vec![note_off(0, 60)]);
    let pedal = controller(64, 1.0);
    let own = events(vec![note(5, 64), note(0, 62)]);
    let got = heard(|| {
        for (frames, changes, events) in [
            (0, None, Some(&start)),
            (0, Some(&pedal), Some(&end)),
            (FRAMES, None, Some(&own)),
        ] {
            let done = block(&processor, &mut out, frames, changes, events);
            assert_eq!(done, (kResultOk, 0));
        }
    });
    let pedal = EventBody::ControlChange {
        channel: 0,
        controller: 64,
        value: 1.0,
    };
    let want = [
        heard_on(0, 60),
        heard_off(0, 60),
        Heard {
            frame: 0,
            body: pedal,
        },
        heard_on(0, 62),
        heard_on(5, 64),
    ];
    assert_eq!(got, want);
}

/// The end of a note that already sounds, alone in an empty block.
#[test]
fn a_note_off_of_an_empty_block_reaches_the_next_one() {
    let (_component, processor) = active();
    let mut out = [[0.0; FRAMES]; 2];
    let start = events(vec![note(0, 60)]);
    block(&processor, &mut out, FRAMES, None, Some(&start));
    let end = events(vec![note_off(0, 60)]);
    let got = heard(|| {
        block(&processor, &mut out, 0, None, Some(&end));
        block(&processor, &mut out, FRAMES, None, None);
    });
    assert_eq!(got, [heard_off(0, 60)]);
}

#[test]
fn a_restart_drops_the_events_that_wait() {
    let (component, processor) = active();
    let start = events(vec![note(0, 60)]);
    let pedal = controller(64, 1.0);
    let mut out = [[0.0; FRAMES]; 2];
    // SAFETY: the calls of a host on a live component, in an order hosts use.
    let restarts: [(&str, &dyn Fn()); 3] = [
        ("processing", &|| unsafe {
            processor.setProcessing(0);
            processor.setProcessing(1);
        }),
        ("off", &|| unsafe {
            component.setActive(0);
        }),
        ("on", &|| unsafe {
            component.setActive(1);
        }),
    ];
    for (name, restart) in restarts {
        let got = heard(|| {
            block(&processor, &mut out, 0, Some(&pedal), Some(&start));
            restart();
            block(&processor, &mut out, FRAMES, None, None);
        });
        assert_eq!(got, [], "{name}");
        assert_eq!(out, [[0.5; FRAMES]; 2], "{name}");
    }
}

#[test]
fn a_full_list_loses_a_note_off_last() {
    const ROOM: usize = 2048;
    let (_component, processor) = active();
    let mut out = [[0.0; FRAMES]; 2];
    let many = events((0..3000).map(|_| note(0, 60)).collect());
    let pedal = controller(64, 1.0);
    let end = events(vec![note_off(0, 61)]);
    let late = events(vec![note(0, 62), note_off(9, 63)]);
    let got = heard(|| {
        for (frames, changes, events) in [
            (0, None, Some(&many)),
            (0, Some(&pedal), Some(&end)),
            (FRAMES, None, Some(&late)),
        ] {
            let done = block(&processor, &mut out, frames, changes, events);
            assert_eq!(done, (kResultOk, 0));
        }
    });
    let mut want = vec![heard_on(0, 60); ROOM - 2];
    want.extend([heard_off(0, 61), heard_off(9, 63)]);
    assert_eq!(got, want);

    // Nothing but note offs: the ones that came first stay.
    let ends = events(
        (0..3000)
            .map(|i| note_off(0, i16::from(i >= 2048)))
            .collect(),
    );
    let got = heard(|| {
        assert_eq!(
            block(&processor, &mut out, 0, None, Some(&ends)),
            (kResultOk, 0)
        );
        block(&processor, &mut out, FRAMES, None, Some(&many));
    });
    assert_eq!(got, vec![heard_off(0, 0); ROOM]);
}

/// A host saves (or loads) the state while it plays: the block is silent, its events are late.
#[test]
fn events_of_a_block_during_a_save_reach_the_next_one() {
    let (component, processor) = active();
    let mut out = [[0.0; FRAMES]; 2];
    let own = events(vec![note(7, 64)]);
    for restart in [false, true] {
        let host = processor.clone();
        WHILE_SAVING.set(Some(Box::new(move || {
            let list = events(vec![note(20, 60), note_off(40, 60)]);
            let mut out = [[9.0; FRAMES]; 2];
            let done = block(&host, &mut out, FRAMES, None, Some(&list));
            assert_eq!((done, out), ((kResultOk, 0), [[0.0; FRAMES]; 2]));
            if restart {
                // SAFETY: a restart while the engine is taken: the next block does it.
                unsafe { host.setProcessing(1) };
            }
        })));
        let got = heard(|| {
            assert_eq!(saved(&component).extra, b"probe");
            block(&processor, &mut out, FRAMES, None, Some(&own));
        });
        assert!(WHILE_SAVING.take().is_none(), "the block ran");
        let late = [heard_on(0, 60), heard_off(0, 60)];
        let mut want = if restart { Vec::new() } else { late.to_vec() };
        want.push(heard_on(7, 64));
        assert_eq!(got, want, "restart: {restart}");
    }
}

#[test]
fn bad_arguments_are_answered_with_an_error() {
    let (component, processor) = active();
    let controller = create::<IEditController>(&Probe::INFO.controller_class_id())
        .1
        .unwrap();
    // SAFETY: null is what the test is about; every other argument is valid.
    unsafe {
        assert_eq!(processor.process(null_mut()), kInvalidArgument);
        assert_eq!(processor.setupProcessing(null_mut()), kInvalidArgument);
        assert_eq!(component.getControllerClassId(null_mut()), kInvalidArgument);
        assert_eq!(
            component.getBusInfo(0, 0, 0, null_mut()),
            kInvalidArgument,
            "bus info"
        );
        assert_ne!(component.setState(null_mut()), kResultOk);
        assert_ne!(component.getState(null_mut()), kResultOk);
        assert_ne!(controller.setComponentState(null_mut()), kResultOk);
        assert_ne!(controller.getParameterInfo(0, null_mut()), kResultOk);
        assert_ne!(
            controller.getParamStringByValue(stable_id("level"), 0.5, null_mut()),
            kResultOk
        );
        assert!(controller.createView(std::ptr::null()).is_null());
    }
    for bad in [
        ProcessSetup {
            sampleRate: f64::NAN,
            ..setup()
        },
        ProcessSetup {
            maxSamplesPerBlock: 0,
            ..setup()
        },
        ProcessSetup {
            symbolicSampleSize: SymbolicSampleSizes_::kSample64 as int32,
            ..setup()
        },
    ] {
        let mut bad = bad;
        // SAFETY: a valid pointer to a setup nobody can run.
        let result = unsafe { processor.setupProcessing(&raw mut bad) };
        assert_eq!(result, kResultFalse);
    }
    let (result, none) = create::<IComponent>(&class_id(9, 9, 9, 9));
    assert_eq!(result, kInvalidArgument);
    assert!(none.is_none(), "an unknown class gives no object");
}

#[test]
fn a_block_of_64_bit_samples_is_silent_to_its_end() {
    let (_component, processor) = active();
    let mut out = [[9.0; FRAMES]; 2];
    assert_eq!(block_of_f64(&processor, &mut out), kResultOk);
    assert_eq!(out, [[0.0; FRAMES]; 2]);
}

#[test]
fn a_state_brings_its_tail() {
    let (component, processor) = active();
    // SAFETY: a live processor.
    let tail = || unsafe { processor.getTailSamples() };
    assert_eq!(tail(), 0);
    let state = |extra: &[u8]| {
        let envelope = StateEnvelope {
            plugin_version: 3,
            params: Vec::new(),
            extra: extra.to_vec(),
        };
        envelope.encode()
    };
    assert_eq!(load(&component, state(b"probe, long")), kResultOk);
    assert_eq!(tail(), LONG_TAIL);
    assert_ne!(load(&component, state(b"other")), kResultOk);
    assert_eq!(tail(), LONG_TAIL, "a refused state changes nothing");
    assert_eq!(load(&component, state(b"probe")), kResultOk);
    assert_eq!(tail(), 0);
}

#[test]
fn a_state_loads_whole_or_not_at_all() {
    let (component, processor) = active();
    let state = StateEnvelope {
        plugin_version: 3,
        params: vec![("level".into(), 0.75), ("gone".into(), 4.0)],
        extra: b"probe".to_vec(),
    };
    assert_eq!(load(&component, state.encode()), kResultOk);
    let back = saved(&component);
    assert_eq!(back.plugin_version, 3);
    assert_eq!(back.param("level"), Some(0.75));
    assert_eq!(back.param("trip"), Some(0.0), "not in the state: default");
    assert_eq!(back.extra, b"probe");

    let refused = StateEnvelope {
        params: vec![("level".into(), 0.1)],
        extra: b"other".to_vec(),
        ..state.clone()
    };
    let cut = state.encode()[..20].to_vec();
    for bytes in [refused.encode(), cut, b"not a state".to_vec(), Vec::new()] {
        assert_ne!(load(&component, bytes), kResultOk);
        assert_eq!(saved(&component), back);
    }
    let mut out = [[0.0; FRAMES]; 2];
    block(&processor, &mut out, FRAMES, None, None);
    assert_eq!(out, [[0.75; FRAMES]; 2]);
}

/// The window type of this platform.
const WINDOW_TYPE: &std::ffi::CStr = if cfg!(windows) {
    c"HWND"
} else if cfg!(target_os = "macos") {
    c"NSView"
} else {
    c"X11EmbedWindowID"
};

fn view() -> ComPtr<IPlugView> {
    let controller = create::<IEditController>(&Probe::INFO.controller_class_id())
        .1
        .unwrap();
    // SAFETY: the name of the editor view; the view comes with one reference.
    unsafe { ComPtr::from_raw(controller.createView(c"editor".as_ptr())) }.unwrap()
}

/// Opens the window in a parent that nobody looks at.
fn attach(view: &ComPtr<IPlugView>) -> tresult {
    let parent = NonNull::<c_void>::dangling().as_ptr();
    // SAFETY: a type name with a NUL; the probe's window never uses the parent.
    unsafe { view.attached(parent, WINDOW_TYPE.as_ptr()) }
}

fn rect(width: int32, height: int32) -> ViewRect {
    ViewRect {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    }
}

/// A host frame that resizes the window at once, while the plug-in still waits for the answer.
struct Frame(RefCell<Vec<(int32, int32)>>);

impl Class for Frame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for Frame {
    unsafe fn resizeView(&self, view: *mut IPlugView, size: *mut ViewRect) -> tresult {
        // SAFETY: the plug-in passes its own view and a size, both valid for the call.
        unsafe {
            self.0.borrow_mut().push(((*size).right, (*size).bottom));
            vst3::ComRef::from_raw(view).unwrap().onSize(size)
        }
    }
}

#[test]
fn a_panic_in_the_window_never_reaches_the_host() {
    for trip in ["open", "set_size", "set_scale", "key", "close"] {
        let view = view();
        let scaling = view.cast::<IPlugViewContentScaleSupport>().unwrap();
        let mut size = rect(300, 150);
        WINDOW_TRIP.set(trip);
        let opened = attach(&view);
        assert_eq!(opened == kResultOk, trip != "open", "{trip}");
        // SAFETY: the calls of a host on a live view.
        unsafe {
            view.onSize(&raw mut size);
            let scaled = scaling.setContentScaleFactor(2.0);
            assert_eq!(scaled == kResultOk, trip != "set_scale", "{trip}");
            let key = view.onKeyDown(u16::from(b'a'), 0, 0);
            let used = trip != "key" && trip != "open";
            assert_eq!(key == kResultTrue, used, "{trip}");
            assert_eq!(view.removed(), kResultOk, "{trip}");
        }
        assert!(
            WINDOW_CALLS.with_borrow(|c| c.contains(&trip)),
            "{trip} was called"
        );

        // The same view opens again once the cause is gone.
        WINDOW_TRIP.set("");
        assert_eq!(attach(&view), kResultOk, "{trip}");
        // SAFETY: as above.
        unsafe {
            assert_eq!(view.onKeyDown(u16::from(b'a'), 0, 0), kResultTrue, "{trip}");
            assert_eq!(view.removed(), kResultOk);
        }
    }
}

#[test]
fn keys_reach_an_open_window_with_character_code_and_modifiers() {
    let view = view();
    // SAFETY: plain values on a live view.
    let press = |key: u16, code, held| unsafe { view.onKeyDown(key, code, held) };
    assert_eq!(press(u16::from(b'a'), 0, 0), kResultFalse, "not open yet");
    assert_eq!(attach(&view), kResultOk);
    assert_eq!(press(u16::from(b'a'), 0, 1 | 4), kResultTrue);
    assert_eq!(press(0, 12, 2 | 8), kResultFalse, "the window left it");
    // Half of a character outside the first 65536 is no character.
    assert_eq!(press(0xD83D, 0, 0), kResultFalse);
    let mut expected = [KeyPress::default(); 3];
    expected[0].character = Some('a');
    expected[0].shift = true;
    expected[0].command = true;
    expected[1].code = 12;
    expected[1].alt = true;
    expected[1].control = true;
    WINDOW_KEYS.with_borrow(|keys| assert_eq!(keys[..], expected));
}

#[test]
fn a_window_that_learns_its_scale_when_it_opens_gets_its_size() {
    let view = view();
    let frame = ComWrapper::new(Frame(RefCell::new(Vec::new())));
    let frame_ptr = frame.to_com_ptr::<IPlugFrame>().unwrap();
    let mut size = rect(0, 0);
    // SAFETY: the calls of a host in their order; the frame outlives the view's use of it.
    unsafe {
        assert_eq!(view.setFrame(frame_ptr.as_ptr()), kResultOk);
        assert_eq!(view.getSize(&raw mut size), kResultOk);
        assert_eq!((size.right, size.bottom), (100, 50));
        assert_eq!(attach(&view), kResultOk);
        assert_eq!(view.getSize(&raw mut size), kResultOk);
    }
    assert_eq!((size.right, size.bottom), (200, 100));
    assert_eq!(*frame.0.borrow(), [(200, 100)], "asked once");
    WINDOW_CALLS.with_borrow(|c| assert_eq!(c[..], ["open", "set_size"]));
}

#[test]
fn a_host_that_reads_the_size_after_opening_is_not_asked_to_resize() {
    let view = view();
    let scaling = view.cast::<IPlugViewContentScaleSupport>().unwrap();
    let frame = ComWrapper::new(Frame(RefCell::new(Vec::new())));
    let frame_ptr = frame.to_com_ptr::<IPlugFrame>().unwrap();
    let mut size = rect(0, 0);
    // SAFETY: the calls of a host in their order; the frame outlives the view's use of it.
    unsafe {
        assert_eq!(view.setFrame(frame_ptr.as_ptr()), kResultOk);
        assert_eq!(scaling.setContentScaleFactor(2.0), kResultOk);
        assert_eq!(attach(&view), kResultOk);
        assert_eq!(view.getSize(&raw mut size), kResultOk);
    }
    assert_eq!((size.right, size.bottom), (200, 100));
    assert!(frame.0.borrow().is_empty(), "a request nobody needs");
}
