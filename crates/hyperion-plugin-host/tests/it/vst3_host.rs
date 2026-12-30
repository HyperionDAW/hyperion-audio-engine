//! VST3 host integration tests against our own fixture plugins (`examples/hyperion_test_vst3*`).
//! No third-party plugin is ever loaded.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    reason = "test code: exact expected values and small sizes"
)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use hyperion_core::event::scale;
use hyperion_core::{
    AudioBuffer, AudioView, AudioViewMut, BusLayout, ChannelLayout, Event, EventBody, EventBuffer,
    NoteExpression, ParamFlags, ParamId, ParamRange, PrepareInfo, ProcessContext, ProcessMode,
    ProcessStatus, Processor, Tail, TimeSignature, TransportInfo,
};
use hyperion_plugin_host::legacy::Vst3StateBlob;
use hyperion_plugin_host::{
    EditorKey, HostEvent, InstantiateConfig, KeyAnswer, OfferedKey, ParentWindow, PluginCategory,
    PluginDescriptor, PluginError, PluginFormat, PluginInstance, PluginState, Vst3Format,
};

// ---------------------------------------------------------------------------------------------
// Fixture location and layouts
// ---------------------------------------------------------------------------------------------

const FULL: &str = "hyperion_test_vst3";
/// How the crash fixture's fault appears in `PluginError::Crashed` messages (the crash test
/// runs on Windows only).
#[cfg(windows)]
const CRASH_FAULT: &str = "0xC0000005";
const V1: &str = "hyperion_test_vst3_v1";
/// The gain fixture plus an ARA main factory class (ARA 2 discovery).
const ARA: &str = "hyperion_test_vst3_ara";

/// Fixture ids (must match `examples/common/vst3_fixture.rs`).
const ECHO: u32 = 10_000;
const CTX_TEMPO: u32 = 1000;
const CTX_PPQ: u32 = 1001;
const CTX_BAR: u32 = 1002;
const CTX_CYCLE_START: u32 = 1003;
const CTX_CYCLE_END: u32 = 1004;
const CTX_STATE: u32 = 1005;
const CTX_SIG_NUM: u32 = 1006;
const CTX_SIG_DEN: u32 = 1007;
const CTX_SAMPLES: u32 = 1008;
const CTX_CONTINUOUS: u32 = 1009;
const CTX_FRAMES: u32 = 1010;

/// The built fixture library.
fn fixture(name: &str) -> PathBuf {
    crate::rig::examples::library(name)
}

/// A scratch directory for one test.
fn scratch(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("plugin-host")
        .join(test);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Copies a fixture into the VST3 bundle layout `Name.vst3/Contents/<arch>/Name.<ext>`.
fn make_bundle(test: &str, lib: &Path) -> PathBuf {
    let arch = if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-win"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "arm64-win"
    } else if cfg!(target_os = "macos") {
        "MacOS"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-linux"
    } else {
        "x86_64-linux"
    };
    let ext = if cfg!(target_os = "windows") {
        ".vst3"
    } else if cfg!(target_os = "macos") {
        ""
    } else {
        ".so"
    };
    let bundle = scratch(test).join("HyperionTest.vst3");
    let dir = bundle.join("Contents").join(arch);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join(format!("HyperionTest{ext}"));
    copy_fresh(lib, &target);
    bundle
}

/// Copies `source` to `target` unless an identical copy (same size and modification time) is
/// already there: the scratch folders outlive a run, and a copy left by an older fixture build
/// would hide new classes.
fn copy_fresh(source: &Path, target: &Path) {
    let stamp = |p: &Path| {
        std::fs::metadata(p)
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    };
    if stamp(target).is_none() || stamp(target) != stamp(source) {
        std::fs::copy(source, target).unwrap();
    }
}

fn descriptors(format: &Vst3Format, path: &Path) -> Vec<PluginDescriptor> {
    format.scan(path).unwrap()
}

fn find(list: &[PluginDescriptor], name: &str) -> PluginDescriptor {
    list.iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("{name} not in {list:?}"))
        .clone()
}

const RATE: f64 = 48_000.0;
const BLOCK: u32 = 64;

fn instantiate(format: &Vst3Format, name: &str, layout: Option<BusLayout>) -> PluginInstance {
    let list = descriptors(format, &fixture(FULL));
    let descriptor = find(&list, name);
    format
        .instantiate(
            &descriptor,
            &InstantiateConfig {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                layout,
                all_output_buses: false,
            },
        )
        .unwrap()
}

fn prepare(instance: &mut PluginInstance) -> BusLayout {
    let layout = instance.controller.descriptor().layout.clone();
    instance
        .processor
        .prepare(&PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            layout: layout.clone(),
        })
        .unwrap();
    layout
}

/// Buffers and event storage for running blocks.
struct Rig {
    main: AudioBuffer,
    aux_in: Vec<AudioBuffer>,
    aux_out: Vec<AudioBuffer>,
    events_out: EventBuffer,
    transport: TransportInfo,
}

impl Rig {
    fn new(layout: &BusLayout) -> Self {
        Self {
            main: AudioBuffer::new(layout.main_channels(), BLOCK as usize),
            aux_in: layout
                .aux_inputs()
                .iter()
                .map(|b| AudioBuffer::new(b.channels(), BLOCK as usize))
                .collect(),
            aux_out: layout
                .aux_outputs()
                .iter()
                .map(|b| AudioBuffer::new(b.channels(), BLOCK as usize))
                .collect(),
            events_out: EventBuffer::with_capacity(4096),
            transport: TransportInfo::default(),
        }
    }

    fn run(
        &mut self,
        processor: &mut dyn Processor,
        frames: u32,
        events: &[Event],
    ) -> ProcessStatus {
        self.events_out.clear();
        let aux_in: Vec<AudioView<'_>> = self.aux_in.iter().map(AudioBuffer::view).collect();
        let mut aux_out: Vec<AudioViewMut<'_>> =
            self.aux_out.iter_mut().map(AudioBuffer::view_mut).collect();
        self.main.set_frames(frames as usize);
        let mut ctx = ProcessContext {
            frames,
            main: self.main.view_mut(),
            aux_inputs: &aux_in,
            aux_outputs: &mut aux_out,
            events_in: events,
            events_out: &mut self.events_out,
            sysex_in: &[],
            transport: &self.transport,
        };
        hyperion_testkit::rt::assert_rt_safe(|| processor.process(&mut ctx))
    }

    fn params_out(&self, id: u32) -> Vec<(u32, f64)> {
        self.events_out
            .as_slice()
            .iter()
            .filter_map(|e| match e.body {
                EventBody::Param {
                    id: ParamId(i),
                    value,
                } if i == id => Some((e.frame, value)),
                _ => None,
            })
            .collect()
    }

    fn param_out(&self, id: u32) -> f64 {
        let points = self.params_out(id);
        assert_eq!(points.len(), 1, "output param {id}: {points:?}");
        points[0].1
    }
}

fn param(frame: u32, id: u32, value: f64) -> Event {
    Event::new(
        frame,
        EventBody::Param {
            id: ParamId(id),
            value,
        },
    )
}

fn recorder(instance: &mut PluginInstance) -> Rc<RefCell<Vec<HostEvent>>> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    instance
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    events
}

// ---------------------------------------------------------------------------------------------
// Module loading and factories
// ---------------------------------------------------------------------------------------------

/// A class created once by id (the sandbox worker's open) describes itself exactly as a scan
/// followed by `instantiate` does, for every class of both fixture modules, with and without
/// every output bus.
#[test]
fn instantiate_class_matches_scan_then_instantiate() {
    for module in [FULL, V1] {
        let path = fixture(module);
        let format = Vst3Format::new();
        for descriptor in descriptors(&format, &path) {
            for all_output_buses in [false, true] {
                let config = InstantiateConfig {
                    sample_rate: RATE,
                    max_block_frames: BLOCK,
                    layout: None,
                    all_output_buses,
                };
                let scanned = format.instantiate(&descriptor, &config);
                let direct = Vst3Format::new().instantiate_class(&path, &descriptor.id, &config);
                match (scanned, direct) {
                    (Ok(scanned), Ok(direct)) => assert_eq!(
                        scanned.controller.descriptor(),
                        direct.controller.descriptor(),
                        "{} ({module}, all outputs {all_output_buses})",
                        descriptor.name
                    ),
                    (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
                    (a, b) => panic!(
                        "{}: scan path {:?}, direct path {:?}",
                        descriptor.name,
                        a.err(),
                        b.err()
                    ),
                }
            }
        }
    }
}

#[test]
fn factory3_lists_every_class_with_unicode_info() {
    let format = Vst3Format::new();
    let (info, classes) = format.classes(&fixture(FULL)).unwrap();
    assert_eq!(info.interface_version, 3);
    assert_eq!(info.vendor, "HyperION Test");
    assert_eq!(classes.len(), 7);
    assert_eq!(classes[0].name, "HyperION Test Gain");
    assert_eq!(classes[0].sub_categories, "Fx|Dynamics");
    assert_eq!(classes[0].sdk_version, "VST 3.8.0");
    assert!(classes[2].is_controller());
    assert!(classes[3].is_instrument());

    let list = descriptors(&format, &fixture(FULL));
    let names: Vec<_> = list.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "HyperION Test Gain",
            "HyperION Test Latency",
            "HyperION Test Inspector",
            "HyperION Test Sidechain",
            "HyperION Test Crash",
            "HyperION Test Multi Out"
        ],
        "audio modules only, factory order"
    );
    let gain = find(&list, "HyperION Test Gain");
    let hex: String = classes[0]
        .cid
        .iter()
        .map(|b| format!("{:02X}", *b as u8))
        .collect();
    assert_eq!(
        gain.id, hex,
        "descriptor id = class id as 32 upper-case hex digits"
    );
    assert_eq!(gain.id.len(), 32);
    assert_eq!(gain.category, PluginCategory::Effect);
    assert_eq!(gain.sub_categories, ["Fx", "Dynamics"]);
    assert_eq!(gain.layout, BusLayout::stereo_effect());
    assert!(gain.has_editor, "gain has a controller");
    let inspector = find(&list, "HyperION Test Inspector");
    assert_eq!(inspector.category, PluginCategory::Instrument);
    assert_eq!(inspector.layout.inputs.len(), 0);
    assert_eq!(inspector.layout.main_channels(), 2);
    let sidechain = find(&list, "HyperION Test Sidechain");
    assert!(!sidechain.has_editor, "no controller");
    assert_eq!(
        sidechain.layout.inputs.len(),
        1,
        "the sidechain bus is not active by default"
    );
}

/// ARA 2 discovery: a module with an ARA main factory class is marked in the catalogue and its
/// `ARAFactory` record reads back field by field; a module without one reads as no ARA.
#[test]
fn an_ara_main_factory_is_found_and_read() {
    use hyperion_plugin_host::ara::{ApiGeneration, ContentType, PlaybackTransforms};
    let format = Vst3Format::new();
    let info = format
        .ara_factory(&fixture(ARA))
        .unwrap()
        .expect("the ARA fixture lists an ARA main factory class");
    assert_eq!(info.factory_id, "org.hyperion.test.ara");
    assert_eq!(info.plug_in_name, "HyperION Test ARA");
    assert_eq!(info.manufacturer, "HyperION Test");
    assert_eq!(info.information_url, "https://example.invalid/ara");
    assert_eq!(info.version, "1.0.0");
    assert_eq!(info.lowest_generation, ApiGeneration::Ara2);
    assert_eq!(info.highest_generation, ApiGeneration::Ara23);
    assert!(info.supports_host_generation());
    assert_eq!(info.document_archive_id, "org.hyperion.test.ara.archive.2");
    assert_eq!(
        info.compatible_archive_ids,
        ["org.hyperion.test.ara.archive.1"]
    );
    assert_eq!(
        info.analyzeable_content,
        [ContentType::Notes, ContentType::TempoEntries]
    );
    assert!(
        info.playback_transforms.has(
            PlaybackTransforms::TIMESTRETCH | PlaybackTransforms::TIMESTRETCH_REFLECTING_TEMPO
        )
    );
    assert!(!info.supports_audio_file_chunks);

    let entries = format.catalogue_entries(&fixture(ARA)).unwrap();
    assert_eq!(
        entries.len(),
        1,
        "only the audio class is a catalogue entry"
    );
    assert!(entries[0].ara, "the catalogue marks the ARA plug-in");

    assert_eq!(format.ara_factory(&fixture(V1)).unwrap(), None);
    let plain = format.catalogue_entries(&fixture(V1)).unwrap();
    assert!(plain.iter().all(|e| !e.ara));
}

#[test]
fn factory1_falls_back_to_plain_class_info() {
    let format = Vst3Format::new();
    let (info, classes) = format.classes(&fixture(V1)).unwrap();
    assert_eq!(info.interface_version, 1);
    assert_eq!(classes.len(), 1);
    assert_eq!(classes[0].name, "HyperION Test Gain V1");
    assert_eq!(
        classes[0].vendor, "HyperION Test V1",
        "factory vendor fills in"
    );
    assert!(classes[0].sub_categories.is_empty());

    let list = descriptors(&format, &fixture(V1));
    let mut instance = format
        .instantiate(
            &list[0],
            &InstantiateConfig {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                layout: None,
                all_output_buses: false,
            },
        )
        .unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), 8, &[param(4, 0, 0.5)]);
    assert_eq!(
        rig.main.channel(0)[..8],
        [1.0, 1.0, 1.0, 1.0, 0.5, 0.5, 0.5, 0.5]
    );
}

#[test]
fn bundle_and_single_file_layouts_load() {
    let format = Vst3Format::new();
    let bundle = make_bundle("bundle_layout", &fixture(FULL));
    assert!(format.is_plugin_path(&bundle));
    let list = format.scan(&bundle).unwrap();
    assert_eq!(list.len(), 6);
    assert!(list.iter().all(|d| d.path == bundle));
    let gain = find(&list, "HyperION Test Gain");
    let instance = format.instantiate(
        &gain,
        &InstantiateConfig {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            layout: None,
            all_output_buses: false,
        },
    );
    assert!(instance.is_ok());

    if cfg!(target_os = "windows") {
        let single = scratch("single_file_layout").join("HyperionTestSingle.vst3");
        copy_fresh(&fixture(FULL), &single);
        let list = format.scan(&single).unwrap();
        assert_eq!(list.len(), 6);
    }
}

#[test]
fn instantiated_modules_stay_loaded_for_the_session() {
    let bundle = make_bundle("session_module", &fixture(FULL));
    let gain = find(
        &Vst3Format::new().scan(&bundle).unwrap(),
        "HyperION Test Gain",
    );
    let config = InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    };
    drop(Vst3Format::new().instantiate(&gain, &config).unwrap());
    // Another format object finds the module still loaded: the session holds it (Windows).
    let module = Vst3Format::new().module(&bundle).unwrap();
    if cfg!(target_os = "windows") {
        assert!(std::sync::Arc::strong_count(&module) >= 2);
    }
    drop(module);
    // A second instance after the session let go still works.
    hyperion_plugin_host::vst3::module::release_session_modules();
    assert!(Vst3Format::new().instantiate(&gain, &config).is_ok());
}

#[test]
fn unknown_class_and_missing_module_are_errors() {
    let format = Vst3Format::new();
    let mut gain = find(&descriptors(&format, &fixture(FULL)), "HyperION Test Gain");
    gain.id = "00000000000000000000000000000001".into();
    let config = InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    };
    assert!(matches!(
        format.instantiate(&gain, &config),
        Err(PluginError::NotFound(_))
    ));
    gain.path = scratch("missing").join("Nope.vst3");
    assert!(matches!(
        format.instantiate(&gain, &config),
        Err(PluginError::LoadFailed(_))
    ));
}

// ---------------------------------------------------------------------------------------------
// Processing
// ---------------------------------------------------------------------------------------------

#[test]
fn automation_points_land_on_their_sample_offsets() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Gain", None);
    let events = recorder(&mut instance);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    let status = rig.run(
        instance.processor.as_mut(),
        BLOCK,
        &[param(16, 0, 0.5), param(48, 0, 0.25)],
    );
    assert_eq!(status, ProcessStatus::Continue);
    for c in 0..2 {
        let out = rig.main.channel(c);
        assert!(out[..16].iter().all(|&s| s == 1.0), "{out:?}");
        assert!(out[16..48].iter().all(|&s| s == 0.5), "{out:?}");
        assert!(out[48..].iter().all(|&s| s == 0.25), "{out:?}");
    }
    // The last value persists into the next block.
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(rig.main.channel(1).iter().all(|&s| s == 0.25));

    // The edit controller follows the automation, without a host event.
    instance.controller.idle();
    assert_eq!(instance.controller.param_value(ParamId(0)), 0.25);
    assert!(
        !events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::ParamChanged(ParamId(0), _))),
        "{:?}",
        events.borrow()
    );
}

#[test]
fn multi_point_queues_reach_the_plugin_in_order() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(
        instance.processor.as_mut(),
        32,
        &[
            param(3, 0, 0.1),
            param(10, 0, 0.2),
            param(10, 0, 0.3),
            param(30, 0, 0.4),
            param(31, 5, 0.9),
        ],
    );
    assert_eq!(
        rig.params_out(ECHO),
        [(3, 0.1), (10, 0.3), (30, 0.4)],
        "equal offsets keep the last value"
    );
    assert_eq!(rig.params_out(ECHO + 5), [(31, 0.9)]);
    assert_eq!(rig.param_out(CTX_FRAMES), 32.0);
}

#[test]
fn notes_controllers_and_process_context() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.transport = TransportInfo {
        sample_rate: RATE,
        playing: true,
        recording: false,
        looping: true,
        position: hyperion_core::SampleTime(96_000),
        position_beats: 4.5,
        bar_start_beats: 4.0,
        bar_index: 1,
        tempo_bpm: 128.0,
        time_signature: TimeSignature {
            numerator: 7,
            denominator: 8,
        },
        loop_start_beats: 0.0,
        loop_end_beats: 8.0,
        continuous_frames: 12_345,
        host_time_ns: 0,
        deadline_ns: 0,
    };
    let note_on = EventBody::NoteOn {
        channel: 1,
        key: 64,
        velocity: 0.75,
        note_id: 9,
        tuning: 0.0,
    };
    let note_off = EventBody::NoteOff {
        channel: 1,
        key: 64,
        velocity: 0.5,
        note_id: 9,
    };
    let expression = EventBody::NoteExpression {
        channel: 1,
        key: 64,
        note_id: 9,
        kind: NoteExpression::Tuning,
        value: 2.0,
    };
    let events = [
        Event::new(5, note_on),
        Event::new(
            7,
            EventBody::ControlChange {
                channel: 0,
                controller: 1,
                value: scale::up7(127),
            },
        ),
        Event::new(
            8,
            EventBody::PitchBend {
                channel: 0,
                value: scale::up14(0),
            },
        ),
        Event::new(9, expression),
        Event::new(
            10,
            EventBody::ControlChange {
                channel: 0,
                controller: 2,
                value: 0,
            },
        ),
        Event::new(20, note_off),
    ];
    rig.run(instance.processor.as_mut(), 32, &events);

    // Notes are echoed back as output events at the same offsets; note-on is visible in audio.
    let echoed: Vec<_> = rig
        .events_out
        .as_slice()
        .iter()
        .filter(|e| !matches!(e.body, EventBody::Param { .. }))
        .map(|e| (e.frame, e.body))
        .collect();
    assert_eq!(echoed.len(), 3, "{echoed:?}");
    assert_eq!(echoed[0], (5, note_on));
    assert_eq!(echoed[2], (20, note_off));
    let (frame, EventBody::NoteExpression { value, kind, .. }) = echoed[1] else {
        panic!("expression not echoed: {echoed:?}")
    };
    assert_eq!((frame, kind), (9, NoteExpression::Tuning));
    assert!((value - 2.0).abs() < 1e-9);
    assert_eq!(rig.main.channel(0)[5], 0.75);
    assert_eq!(rig.main.channel(0)[4], 0.0);

    // CC1 and pitch bend go through IMidiMapping; unmapped CC2 is dropped.
    assert_eq!(rig.params_out(ECHO + 5), [(7, 1.0)]);
    assert_eq!(rig.params_out(ECHO + 6), [(8, 0.0)]);

    // Process context.
    assert_eq!(rig.param_out(CTX_TEMPO), 128.0);
    assert_eq!(rig.param_out(CTX_PPQ), 4.5);
    assert_eq!(rig.param_out(CTX_BAR), 4.0);
    assert_eq!(rig.param_out(CTX_CYCLE_START), 0.0);
    assert_eq!(rig.param_out(CTX_CYCLE_END), 8.0);
    assert_eq!(rig.param_out(CTX_SIG_NUM), 7.0);
    assert_eq!(rig.param_out(CTX_SIG_DEN), 8.0);
    assert_eq!(rig.param_out(CTX_SAMPLES), 96_000.0);
    assert_eq!(rig.param_out(CTX_CONTINUOUS), 12_345.0);
    let state = rig.param_out(CTX_STATE) as u32;
    let (playing, cycle_active, recording, tempo_valid, cycle_valid, system_time_valid) =
        (2, 4, 8, 1024, 4096, 256);
    assert_eq!(state & playing, playing);
    assert_eq!(state & cycle_active, cycle_active);
    assert_eq!(state & recording, 0);
    assert_eq!(state & tempo_valid, tempo_valid);
    assert_eq!(state & cycle_valid, cycle_valid);
    assert_eq!(state & system_time_valid, 0, "host time 0 = unknown");

    // Infinite tail.
    assert_eq!(instance.processor.tail(), Tail::Infinite);
}

#[test]
fn output_parameter_values_reach_the_controller() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let layout = prepare(&mut instance);
    let events = recorder(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.transport.tempo_bpm = 99.0;
    rig.run(instance.processor.as_mut(), 16, &[param(2, 0, 0.8)]);
    instance.controller.idle();
    let got = events.borrow();
    assert!(
        got.contains(&HostEvent::ParamChanged(ParamId(CTX_TEMPO), 99.0)),
        "{got:?}"
    );
    assert!(
        got.contains(&HostEvent::ParamChanged(ParamId(ECHO), 0.8)),
        "{got:?}"
    );
    assert_eq!(
        instance.controller.param_value(ParamId(0)),
        0.8,
        "plugin applied automation"
    );
}

/// Multi-output instruments: the legacy negotiation leaves auxiliary outputs off; with
/// `all_output_buses` (listed instruments, multi-output slots) every bus is enabled and the aux
/// output carries the plugin's signal. A fault with outputs off teaches the quirk list.
#[test]
fn instrument_output_buses_follow_the_quirk_list() {
    use hyperion_plugin_host::legacy::OutputBusList;
    let format = Vst3Format::new();
    let mut plain = instantiate(&format, "HyperION Test Inspector", None);
    assert!(
        plain
            .controller
            .descriptor()
            .layout
            .aux_outputs()
            .is_empty()
    );
    assert_eq!(plain.controller.disabled_output_buses(), 1);
    let descriptor = plain.controller.descriptor().clone();
    let mut list = OutputBusList::in_memory();
    assert!(!list.wants_all_outputs(&descriptor));
    assert!(
        list.learn_from_fault(&descriptor, plain.controller.as_ref())
            .unwrap()
    );
    assert!(list.wants_all_outputs(&descriptor));
    let _ = prepare(&mut plain);

    let mut all = format
        .instantiate(
            &descriptor,
            &InstantiateConfig {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                layout: None,
                all_output_buses: list.wants_all_outputs(&descriptor),
            },
        )
        .unwrap();
    assert_eq!(all.controller.disabled_output_buses(), 0);
    let layout = prepare(&mut all);
    assert_eq!(layout.aux_outputs().len(), 1);
    assert_eq!(layout.aux_outputs()[0].layout, ChannelLayout::Stereo);
    let mut rig = Rig::new(&layout);
    rig.run(all.processor.as_mut(), BLOCK, &[]);
    for c in 0..2 {
        assert!(rig.aux_out[0].channel(c).iter().all(|&s| s == 0.25));
        assert!(rig.main.channel(c).iter().all(|&s| s == 0.0));
    }
    assert!(
        !list
            .learn_from_fault(&descriptor, all.controller.as_ref())
            .unwrap(),
        "every bus already on"
    );

    // Effects never switch to every bus.
    let sidechain = instantiate_all(&format, "HyperION Test Sidechain");
    assert_eq!(sidechain.controller.descriptor().layout.inputs.len(), 2);
}

/// A multi-output instrument with every output bus enabled writes each bus to
/// `ProcessContext::main` / `aux_outputs`, and the controller's descriptor reports the
/// negotiated layout (stereo main, stereo `Aux 1`, mono `Aux 2`). Without the flag only the
/// main bus is active.
#[test]
fn multi_output_instrument_fills_every_output_bus() {
    let format = Vst3Format::new();
    let mut all = instantiate_all(&format, "HyperION Test Multi Out");
    let described = all.controller.descriptor().layout.clone();
    let shape: Vec<_> = described
        .outputs
        .iter()
        .map(|b| (b.kind, b.layout, b.name.clone()))
        .collect();
    assert_eq!(
        shape,
        [
            (
                hyperion_core::BusKind::Main,
                ChannelLayout::Stereo,
                "Output".to_owned()
            ),
            (
                hyperion_core::BusKind::Aux,
                ChannelLayout::Stereo,
                "Aux 1".to_owned()
            ),
            (
                hyperion_core::BusKind::Aux,
                ChannelLayout::Mono,
                "Aux 2".to_owned()
            ),
        ]
    );
    assert!(described.inputs.is_empty());
    assert_eq!(all.controller.disabled_output_buses(), 0);
    let layout = prepare(&mut all);
    assert_eq!(layout, described, "prepare reports the descriptor's layout");
    let mut rig = Rig::new(&layout);
    for _ in 0..2 {
        rig.run(all.processor.as_mut(), BLOCK, &[]);
    }
    for c in 0..2 {
        assert!(rig.main.channel(c).iter().all(|&s| s == 0.5));
        assert!(rig.aux_out[0].channel(c).iter().all(|&s| s == 0.25));
    }
    assert!(rig.aux_out[1].channel(0).iter().all(|&s| s == 0.125));

    let mut main_only = instantiate(&format, "HyperION Test Multi Out", None);
    assert!(
        main_only
            .controller
            .descriptor()
            .layout
            .aux_outputs()
            .is_empty()
    );
    assert_eq!(main_only.controller.disabled_output_buses(), 2);
    let layout = prepare(&mut main_only);
    let mut rig = Rig::new(&layout);
    rig.run(main_only.processor.as_mut(), BLOCK, &[]);
    assert!(rig.main.channel(1).iter().all(|&s| s == 0.5));
}

fn instantiate_all(format: &Vst3Format, name: &str) -> PluginInstance {
    let descriptor = format
        .scan(&fixture(FULL))
        .unwrap()
        .into_iter()
        .find(|d| d.name == name)
        .unwrap();
    format
        .instantiate(
            &descriptor,
            &InstantiateConfig {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                layout: None,
                all_output_buses: true,
            },
        )
        .unwrap()
}

#[test]
fn sidechain_negotiation_and_routing() {
    let format = Vst3Format::new();
    // Legacy negotiation: an effect with an aux input gets every input stereo.
    let mut instance = instantiate(&format, "HyperION Test Sidechain", None);
    let layout = prepare(&mut instance);
    let shape: Vec<_> = layout
        .inputs
        .iter()
        .chain(&layout.outputs)
        .map(|b| (b.kind, b.layout))
        .collect();
    assert_eq!(
        shape,
        [
            (hyperion_core::BusKind::Main, ChannelLayout::Stereo),
            (hyperion_core::BusKind::Aux, ChannelLayout::Stereo),
            (hyperion_core::BusKind::Main, ChannelLayout::Stereo),
        ]
    );
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.aux_in[0].view_mut().fill(0.25);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(rig.main.channel(0).iter().all(|&s| s == 1.25));
    assert!(rig.main.channel(1).iter().all(|&s| s == 1.25));
    assert_eq!(instance.processor.tail(), Tail::Frames(4800));
    assert!(matches!(
        instance.controller.set_bypassed(true),
        Err(PluginError::Unsupported)
    ));

    // A requested layout without the sidechain deactivates it.
    let mut instance = instantiate(
        &format,
        "HyperION Test Sidechain",
        Some(BusLayout::stereo_effect()),
    );
    let layout = prepare(&mut instance);
    assert_eq!(layout.inputs.len(), 1);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(rig.main.channel(0).iter().all(|&s| s == 1.0));
}

/// A silent and a loud key give different output, block after block, with the aux bus active and
/// the key on `inputs[1]` (a host that dropped the key would give the same output
/// for both).
#[test]
fn a_loud_key_and_a_silent_key_give_different_output() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Sidechain", None);
    let layout = prepare(&mut instance);
    assert_eq!(layout.aux_inputs().len(), 1, "aux bus active: {layout:?}");
    let mut rig = Rig::new(&layout);
    let mut render = |key: f32| {
        let mut out = Vec::new();
        for _ in 0..4 {
            rig.main.view_mut().fill(0.5);
            rig.aux_in[0].view_mut().fill(key);
            rig.run(instance.processor.as_mut(), BLOCK, &[]);
            out.extend_from_slice(rig.main.channel(0));
            out.extend_from_slice(rig.main.channel(1));
        }
        out
    };
    let silent = render(0.0);
    let loud = render(1.0);
    let silent_again = render(0.0);
    assert!(silent.iter().all(|&s| s == 0.5), "silent key");
    assert!(loud.iter().all(|&s| s == 1.5), "loud key");
    assert_eq!(silent, silent_again, "the key leaves no state behind");
}

#[test]
fn requested_layouts_are_applied_or_rejected() {
    let format = Vst3Format::new();
    let surround = BusLayout {
        inputs: vec![hyperion_core::BusInfo::main(
            "In",
            ChannelLayout::Surround51,
        )],
        outputs: vec![hyperion_core::BusInfo::main(
            "Out",
            ChannelLayout::Surround51,
        )],
    };
    let mut instance = instantiate(&format, "HyperION Test Gain", Some(surround));
    let layout = prepare(&mut instance);
    assert_eq!(layout.main_channels(), 6);
    assert_eq!(layout.inputs[0].layout, ChannelLayout::Surround51);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), 8, &[param(0, 0, 0.5)]);
    assert!(rig.main.channel(5)[..8].iter().all(|&s| s == 0.5));

    // Re-preparing with another layout renegotiates.
    instance
        .processor
        .prepare(&PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: ProcessMode::Offline,
            layout: BusLayout {
                inputs: vec![hyperion_core::BusInfo::main("In", ChannelLayout::Mono)],
                outputs: vec![hyperion_core::BusInfo::main("Out", ChannelLayout::Mono)],
            },
        })
        .unwrap();

    // The latency fixture only accepts stereo.
    let list = descriptors(&format, &fixture(FULL));
    let latency = find(&list, "HyperION Test Latency");
    let mono = BusLayout {
        inputs: vec![hyperion_core::BusInfo::main("In", ChannelLayout::Mono)],
        outputs: vec![hyperion_core::BusInfo::main("Out", ChannelLayout::Mono)],
    };
    let result = format.instantiate(
        &latency,
        &InstantiateConfig {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            layout: Some(mono),
            all_output_buses: false,
        },
    );
    assert!(matches!(result, Err(PluginError::Rejected(_))));
}

#[test]
fn soft_bypass_uses_the_plugin_bypass_parameter() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Gain", None);
    let bypass = instance
        .controller
        .params()
        .iter()
        .find(|p| p.flags.contains(ParamFlags::BYPASS))
        .map(|p| p.id);
    assert_eq!(bypass, Some(ParamId(1)));
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), 8, &[param(0, 0, 0.5)]);
    assert_eq!(rig.main.channel(0)[7], 0.5);
    instance.controller.set_bypassed(true).unwrap();
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), 8, &[]);
    assert_eq!(rig.main.channel(0)[7], 1.0, "bypassed");
    instance.controller.set_bypassed(false).unwrap();
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), 8, &[]);
    assert_eq!(rig.main.channel(0)[7], 0.5);
    assert_eq!(instance.controller.format_param(ParamId(0), 0.5), "0.50 x");
    assert_eq!(instance.controller.format_param(ParamId(1), 1.0), "On");
}

/// Typed text goes through `IEditController::getParamValueByString`: the latency parameter
/// shows "N smp" and its normalized value is N / 8192, so "64 smp" (or "64") is 64 / 8192, not
/// 64 clamped to 1 ("6" typed into a dB gain gave the maximum).
#[test]
fn typed_text_is_parsed_by_the_plugin() {
    let format = Vst3Format::new();
    let instance = instantiate(&format, "HyperION Test Latency", None);
    let c = &instance.controller;
    assert_eq!(c.parse_param(ParamId(0), "64 smp"), Some(64.0 / 8192.0));
    assert_eq!(c.parse_param(ParamId(0), "64"), Some(64.0 / 8192.0));
    assert_eq!(c.parse_param(ParamId(1), "On"), Some(1.0));
    assert_eq!(c.parse_param(ParamId(1), "maybe"), None);
    assert_eq!(c.parse_param(ParamId(9999), "1"), None);
    let text = c.format_param(ParamId(0), 128.0 / 8192.0);
    assert_eq!(text, "128 smp");
    assert_eq!(c.parse_param(ParamId(0), &text), Some(128.0 / 8192.0));
}

#[test]
fn outputs_are_sanitised() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Gain", None);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.main.channel_mut(0)[1] = f32::NAN;
    rig.main.channel_mut(0)[2] = f32::INFINITY;
    rig.main.channel_mut(0)[3] = 100.0;
    rig.main.channel_mut(0)[4] = -100.0;
    rig.run(instance.processor.as_mut(), 8, &[]);
    assert_eq!(rig.main.channel(0)[..5], [1.0, 0.0, 0.0, 32.0, -32.0]);
}

// ---------------------------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------------------------

#[test]
fn state_round_trip_is_byte_exact() {
    let format = Vst3Format::new();
    let mut a = instantiate(&format, "HyperION Test Gain", None);
    a.controller.set_param_value(ParamId(0), 0.3).unwrap();
    let saved = a.controller.save_state().unwrap();
    assert!(saved.data.starts_with(b"VC2!"));
    let blob = Vst3StateBlob::decode(&saved.data).unwrap();
    let mut expected = 0.3f64.to_bits().to_le_bytes().to_vec();
    expected.extend_from_slice(&0.0f64.to_bits().to_le_bytes());
    assert_eq!(blob.component.as_deref(), Some(expected.as_slice()));
    assert_eq!(blob.controller.as_deref(), Some(&b"gain-ui"[..]));

    let mut b = instantiate(&format, "HyperION Test Gain", None);
    assert_eq!(b.controller.param_value(ParamId(0)), 1.0);
    b.controller.load_state(&saved).unwrap();
    assert_eq!(b.controller.param_value(ParamId(0)), 0.3);
    let again = b.controller.save_state().unwrap();
    assert_eq!(again, saved, "save(load(x)) == x");

    // A legacy blob whose controller part differs is applied and written back unchanged.
    let legacy = PluginState {
        format: hyperion_plugin_host::PluginFormatKind::Vst3,
        data: Vst3StateBlob {
            component: Some(expected.clone()),
            controller: Some(b"legacy-ui-state".to_vec()),
        }
        .encode(),
    };
    b.controller.load_state(&legacy).unwrap();
    assert_eq!(b.controller.save_state().unwrap(), legacy);

    // Garbage and foreign formats are rejected.
    let garbage = PluginState {
        format: hyperion_plugin_host::PluginFormatKind::Vst3,
        data: b"not a state".to_vec(),
    };
    assert!(matches!(
        b.controller.load_state(&garbage),
        Err(PluginError::InvalidState(_))
    ));
    let clap = PluginState {
        format: hyperion_plugin_host::PluginFormatKind::Clap,
        data: saved.data,
    };
    assert!(b.controller.load_state(&clap).is_err());
}

/// The project-load path without a third-party plug-in: a value edited on a running instance is
/// saved, restored into a new instance that is not prepared yet (as the plug-in pool does), and
/// both halves have it: the controller reads it back and the processor plays with it.
#[test]
fn saved_state_restores_into_a_new_unprepared_instance() {
    let format = Vst3Format::new();
    let mut a = instantiate(&format, "HyperION Test Gain", None);
    let layout = prepare(&mut a);
    let mut rig = Rig::new(&layout);
    a.controller.set_param_value(ParamId(0), 0.3).unwrap();
    rig.main.view_mut().fill(1.0);
    rig.run(a.processor.as_mut(), BLOCK, &[]);
    assert!(
        rig.main.channel(0).iter().all(|&s| s == 0.3),
        "the host edit reached the processor"
    );
    a.controller.idle();
    let saved = a.controller.save_state().unwrap();

    let mut b = instantiate(&format, "HyperION Test Gain", None);
    assert_eq!(b.controller.param_value(ParamId(0)), 1.0, "default");
    b.controller.load_state(&saved).unwrap();
    assert_eq!(b.controller.param_value(ParamId(0)), 0.3);
    let layout = prepare(&mut b);
    let mut rig = Rig::new(&layout);
    for _ in 0..3 {
        rig.main.view_mut().fill(1.0);
        rig.run(b.processor.as_mut(), BLOCK, &[]);
        assert!(
            rig.main.channel(1).iter().all(|&s| s == 0.3),
            "the restored value plays: {:?}",
            rig.main.channel(1)
        );
        b.controller.idle();
    }
    assert_eq!(b.controller.param_value(ParamId(0)), 0.3);
    assert_eq!(b.controller.save_state().unwrap(), saved);
}

/// An edit controller that answers `kNotImplemented` to `setComponentState` has not refused the
/// state: the checked load (preset files, `presets::apply_state`) goes through.
#[test]
fn a_controller_without_component_state_does_not_refuse_a_checked_load() {
    let format = Vst3Format::new();
    let mut a = instantiate(&format, "HyperION Test Sidechain", None);
    let saved = a.controller.save_state().unwrap();
    let mut b = instantiate(&format, "HyperION Test Sidechain", None);
    b.controller.load_state_checked(&saved).unwrap();
    hyperion_plugin_host::presets::apply_state(b.controller.as_mut(), &saved).unwrap();
    assert_eq!(b.controller.save_state().unwrap(), saved);

    // A real refusal is still one: the gain's component rejects a stream of the wrong length.
    let mut gain = instantiate(&format, "HyperION Test Gain", None);
    let bad = PluginState {
        format: hyperion_plugin_host::PluginFormatKind::Vst3,
        data: Vst3StateBlob {
            component: Some(vec![1, 2, 3]),
            controller: None,
        }
        .encode(),
    };
    assert!(matches!(
        gain.controller.load_state_checked(&bad),
        Err(PluginError::Rejected(_))
    ));
}

/// A `.vst3preset` laid out by hand as the Steinberg preset writer does: header, `Comp`,
/// `Cont`, `List` (independent of the crate's encoder).
fn steinberg_preset(class: &str, component: &[u8], controller: &[u8]) -> Vec<u8> {
    let mut out = b"VST3".to_vec();
    out.extend_from_slice(&1i32.to_le_bytes());
    out.extend_from_slice(class.as_bytes());
    out.extend_from_slice(&[0; 8]);
    let comp = out.len() as u64;
    out.extend_from_slice(component);
    let cont = out.len() as u64;
    out.extend_from_slice(controller);
    let list = out.len() as u64;
    out[40..48].copy_from_slice(&list.to_le_bytes());
    out.extend_from_slice(b"List");
    out.extend_from_slice(&2u32.to_le_bytes());
    for (id, offset, size) in [
        (b"Comp", comp, component.len()),
        (b"Cont", cont, controller.len()),
    ] {
        out.extend_from_slice(id);
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&(size as u64).to_le_bytes());
    }
    out
}

/// Preset files on a hosted plug-in: a `.vst3preset` written by another host applies and is
/// captured back byte-exact; a `.hyperionpluginpreset` goes through a file and back; a preset
/// the plug-in rejects leaves its previous state; another class is refused.
#[test]
fn preset_files_round_trip_on_a_plugin() {
    use hyperion_plugin_host::legacy::{LoadedPreset, PluginPreset, plugin_preset, vst3_preset};
    use hyperion_plugin_host::presets::{self, PresetError};
    let format = Vst3Format::new();
    let mut gain = instantiate(&format, "HyperION Test Gain", None);
    let class = vst3_preset::class_id_of_descriptor(&gain.controller.descriptor().id).unwrap();
    let mut component = 0.3f64.to_bits().to_le_bytes().to_vec();
    component.extend_from_slice(&0.0f64.to_bits().to_le_bytes());

    let file = steinberg_preset(&class, &component, b"gain-ui");
    presets::apply_vst3_preset(gain.controller.as_mut(), &file).unwrap();
    assert_eq!(gain.controller.param_value(ParamId(0)), 0.3);
    assert_eq!(
        presets::capture_vst3_preset(gain.controller.as_mut()).unwrap(),
        file
    );
    let dir = scratch("preset_files");
    let path = dir.join(format!("Init.{}", vst3_preset::EXTENSION));
    vst3_preset::save(&path, &file).unwrap();
    assert_eq!(vst3_preset::load(&path).unwrap(), file);

    // Rejected by the plug-in (a component stream of the wrong length): previous state back.
    gain.controller.set_param_value(ParamId(0), 0.7).unwrap();
    let bad = steinberg_preset(&class, b"short", b"gain-ui");
    assert!(matches!(
        presets::apply_vst3_preset(gain.controller.as_mut(), &bad),
        Err(PresetError::Rejected { restored: true, .. })
    ));
    assert_eq!(gain.controller.param_value(ParamId(0)), 0.7);
    // Another class, a damaged container. Another class's preset is refused before anything
    // reaches the plug-in (as in 1.x: no write, state unchanged).
    let before = gain.controller.save_state().unwrap();
    let other = steinberg_preset("0123456789ABCDEF0123456789ABCDEF", &component, b"");
    assert!(matches!(
        presets::apply_vst3_preset(gain.controller.as_mut(), &other),
        Err(PresetError::WrongVst3Plugin)
    ));
    assert_eq!(gain.controller.param_value(ParamId(0)), 0.7);
    assert_eq!(gain.controller.save_state().unwrap(), before);
    assert!(matches!(
        presets::vst3_preset_state(gain.controller.descriptor(), &other),
        Err(PresetError::WrongVst3Plugin)
    ));
    // The slot call: applied, and the state after it is what a slot stores.
    let after = presets::apply_vst3_preset_and_save(gain.controller.as_mut(), &file).unwrap();
    assert_eq!(after, gain.controller.save_state().unwrap());
    assert_eq!(
        after,
        presets::vst3_preset_state(gain.controller.descriptor(), &file).unwrap()
    );
    gain.controller.set_param_value(ParamId(0), 0.7).unwrap();
    assert!(matches!(
        presets::apply_vst3_preset(gain.controller.as_mut(), &file[..60]),
        Err(PresetError::DamagedVst3Preset)
    ));

    // `.hyperionpluginpreset` with the legacy identity of the plug-in.
    let identifier = format
        .catalogue_entries(&fixture(FULL))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Gain")
        .unwrap()
        .slot_identifier();
    let preset = PluginPreset {
        plugin: identifier.clone(),
        name: "HyperION Test Gain".into(),
        state: gain.controller.save_state().unwrap().data,
        host_controls: None,
    };
    let path = dir.join(format!("Loud.{}", plugin_preset::EXTENSION));
    preset.save(&path).unwrap();
    gain.controller.set_param_value(ParamId(0), 0.1).unwrap();
    let LoadedPreset::Preset(loaded) = plugin_preset::load(&path, &identifier, false).unwrap()
    else {
        panic!("a HyperION preset");
    };
    assert_eq!(loaded, preset);
    let state = PluginState {
        format: hyperion_plugin_host::PluginFormatKind::Vst3,
        data: loaded.state,
    };
    presets::apply_state(gain.controller.as_mut(), &state).unwrap();
    assert_eq!(gain.controller.param_value(ParamId(0)), 0.7);
    assert!(matches!(
        plugin_preset::load(&path, "VST3-Other-0-0", false),
        Err(PresetError::WrongPlugin)
    ));

    // A Steinberg `.vstpreset` file: into the live instance, or converted without one; both
    // give the same slot state.
    let path = dir.join(format!("Init.{}", vst3_preset::STEINBERG_EXTENSION));
    assert!(vst3_preset::is_preset_file(&path));
    std::fs::write(&path, &file).unwrap();
    let pure = presets::vst3_preset_state(gain.controller.descriptor(), &file).unwrap();
    // A DAWproject device state file gives the same slot state.
    assert_eq!(
        presets::dawproject_state(gain.controller.descriptor(), &path).unwrap(),
        pure
    );
    let live = gain.controller.load_preset_file(&path).unwrap();
    assert_eq!(live, pure);
    assert_eq!(gain.controller.param_value(ParamId(0)), 0.3);
    gain.controller.set_param_value(ParamId(0), 0.6).unwrap();
    std::fs::write(&path, &bad).unwrap();
    assert!(gain.controller.load_preset_file(&path).is_err());
    assert_eq!(
        gain.controller.param_value(ParamId(0)),
        0.6,
        "refused: unchanged"
    );
    std::fs::write(&path, &other).unwrap();
    assert!(
        gain.controller.load_preset_file(&path).is_err(),
        "another class"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------------
// Separate controller, connection points and latency
// ---------------------------------------------------------------------------------------------

#[test]
fn a_list_flag_without_steps_is_not_a_list() {
    let format = Vst3Format::new();
    let instance = instantiate(&format, "HyperION Test Latency", None);
    let params = instance.controller.params();
    let latency = params.iter().find(|p| p.name == "Latency").unwrap();
    assert!(matches!(latency.range, ParamRange::Linear { .. }));
    assert!(!latency.flags.contains(ParamFlags::LIST));
}

/// The halves of a split plug-in talk through host relays: the component's greeting still
/// reaches the controller, and every controller-to-component message (how a VST3 editor's
/// keyboard reaches its DSP) raises the editor wake. A component-to-controller message does
/// not. (`latency_report_and_runtime_change` checks both directions arrive.)
#[test]
fn a_controller_message_to_the_component_raises_the_editor_wake() {
    use std::sync::atomic::Ordering;
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Latency", None);
    let wake = instance
        .controller
        .editor_wake()
        .expect("VST3 has a wake flag");
    assert_eq!(
        instance.controller.param_value(ParamId(1)),
        1.0,
        "the component's greeting went through the relay"
    );
    assert!(
        !wake.load(Ordering::Relaxed),
        "component -> controller raises nothing"
    );
    instance
        .controller
        .set_param_value(ParamId(0), 256.0 / 8192.0)
        .unwrap();
    assert!(
        wake.swap(false, Ordering::Relaxed),
        "controller -> component (setLatency) raised the wake"
    );
}

#[test]
fn latency_report_and_runtime_change() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Latency", None);
    let events = recorder(&mut instance);
    assert_eq!(
        instance.controller.param_value(ParamId(1)),
        1.0,
        "component greeted the controller through the host's IMessage"
    );
    let layout = prepare(&mut instance);
    assert_eq!(instance.processor.latency_frames(), 64);
    assert_eq!(instance.controller.latency_frames(), 64);

    // The processor really delays by the reported latency.
    let mut rig = Rig::new(&layout);
    rig.main.channel_mut(0)[0] = 1.0;
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));
    rig.main.view_mut().clear();
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(
        rig.main.channel(0)[0],
        1.0,
        "impulse after exactly 64 frames"
    );

    // Changing the latency parameter: controller -> component message, restartComponent.
    instance
        .controller
        .set_param_value(ParamId(0), 256.0 / 8192.0)
        .unwrap();
    instance.controller.idle();
    assert!(events.borrow().contains(&HostEvent::LatencyChanged));
    assert_eq!(instance.controller.latency_frames(), 256);
    assert_eq!(instance.processor.latency_frames(), 256);

    // A state load changes it too (component -> controller message).
    let state = PluginState {
        format: hyperion_plugin_host::PluginFormatKind::Vst3,
        data: Vst3StateBlob {
            component: Some(1024u32.to_le_bytes().to_vec()),
            controller: None,
        }
        .encode(),
    };
    events.borrow_mut().clear();
    instance.controller.load_state(&state).unwrap();
    instance.controller.idle();
    assert!(events.borrow().contains(&HostEvent::LatencyChanged));
    assert_eq!(instance.processor.latency_frames(), 1024);
    assert_eq!(
        instance.controller.param_value(ParamId(0)),
        1024.0 / 8192.0,
        "controller got the component state"
    );
    // Re-prepare picks it up as well.
    prepare(&mut instance);
    assert_eq!(instance.processor.latency_frames(), 1024);
}

#[test]
fn halves_can_be_dropped_in_any_order() {
    let format = Vst3Format::new();
    for name in ["HyperION Test Latency", "HyperION Test Gain"] {
        let mut a = instantiate(&format, name, None);
        prepare(&mut a);
        let PluginInstance {
            processor,
            controller,
        } = a;
        drop(controller);
        drop(processor);
        let mut b = instantiate(&format, name, None);
        prepare(&mut b);
        let PluginInstance {
            processor,
            controller,
        } = b;
        drop(processor);
        drop(controller);
    }
}

#[test]
fn repeated_create_prepare_process_destroy() {
    let format = Vst3Format::new();
    let list = descriptors(&format, &fixture(FULL));
    let config = InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    };
    for i in 0..100 {
        let name = ["HyperION Test Latency", "HyperION Test Inspector"][i % 2];
        let mut instance = format.instantiate(&find(&list, name), &config).unwrap();
        let layout = prepare(&mut instance);
        let mut rig = Rig::new(&layout);
        rig.run(instance.processor.as_mut(), BLOCK, &[param(0, 0, 0.5)]);
        instance.processor.reset();
        instance.processor.release();
    }
}

#[test]
fn processing_before_prepare_fails_cleanly() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Gain", None);
    let layout = instance.controller.descriptor().layout.clone();
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    let status = rig.run(instance.processor.as_mut(), 8, &[]);
    assert_eq!(status, ProcessStatus::Error);
    assert!(rig.main.channel(0)[..8].iter().all(|&s| s == 0.0));
}

// ---------------------------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------------------------

/// A parent handle of this platform's window system (the fixture view only stores it).
fn native_parent() -> ParentWindow {
    if cfg!(target_os = "windows") {
        ParentWindow::Win32 { hwnd: 0x1000 }
    } else if cfg!(target_os = "macos") {
        ParentWindow::AppKit {
            ns_view: std::ptr::without_provenance_mut(0x1000),
        }
    } else {
        ParentWindow::X11 { window: 0x1000 }
    }
}

/// A parent handle of a window system the fixture view does not accept.
fn foreign_parent() -> ParentWindow {
    if cfg!(target_os = "windows") {
        ParentWindow::X11 { window: 1 }
    } else {
        ParentWindow::Win32 { hwnd: 1 }
    }
}

#[test]
fn editor_attaches_resizes_and_scales() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Gain", None);
    let events = recorder(&mut instance);
    assert!(instance.controller.has_editor());

    let mut editor = instance.controller.open_editor(native_parent()).unwrap();
    assert_eq!(editor.size(), (400, 300));
    assert!(editor.can_resize());
    assert_eq!(
        editor.set_size(100, 100),
        (200, 150),
        "plugin constraint applies"
    );
    assert_eq!(editor.set_size(640, 480), (640, 480));

    // On a 200 % display the plugin asks the frame for a new physical size while the host is
    // rescaling it: the request is granted after the call and raises no event (the caller reads
    // the native size).
    editor.set_scale(2.0);
    assert_eq!(editor.size(), (640, 480));
    if cfg!(target_os = "macos") {
        assert_eq!(editor.native_size(), (640, 480));
    } else {
        assert_eq!(editor.native_size(), (1280, 960));
    }
    instance.controller.idle();
    assert!(
        !events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::ResizeRequested { .. })),
        "{:?}",
        events.borrow()
    );
    editor.set_focus(true);
    editor.set_focus(false);
    assert!(editor.wheel(1.0), "the plugin uses an upward wheel turn");
    assert!(!editor.wheel(-1.0), "an unused turn stays with the host");
    // Keys are offered to the view first: it types letters, leaves Space to the host's
    // transport, and sees key codes and modifiers.
    let letter = OfferedKey {
        character: Some('a'),
        ..OfferedKey::default()
    };
    assert_eq!(editor.offer_key(letter), KeyAnswer::Consumed);
    let space = OfferedKey {
        character: Some(' '),
        key: Some(EditorKey::Space),
        ..OfferedKey::default()
    };
    assert_eq!(editor.offer_key(space), KeyAnswer::NotConsumed);
    let mut shortcut = OfferedKey {
        key: Some(EditorKey::F1),
        ..OfferedKey::default()
    };
    assert_eq!(editor.offer_key(shortcut), KeyAnswer::NotConsumed);
    shortcut.modifiers.shift = true;
    assert_eq!(editor.offer_key(shortcut), KeyAnswer::Consumed);

    assert!(matches!(
        instance.controller.open_editor(foreign_parent()),
        Err(PluginError::Rejected(_))
    ));
    drop(editor);
    let again = instance.controller.open_editor(native_parent()).unwrap();
    assert_eq!(again.size(), (400, 300));
    drop(instance);
    drop(again);
}

#[test]
fn plugins_without_a_view_report_unsupported() {
    let format = Vst3Format::new();
    let mut latency = instantiate(&format, "HyperION Test Latency", None);
    assert!(matches!(
        latency.controller.open_editor(native_parent()),
        Err(PluginError::Unsupported)
    ));
    let mut sidechain = instantiate(&format, "HyperION Test Sidechain", None);
    assert!(!sidechain.controller.has_editor());
    assert!(matches!(
        sidechain.controller.open_editor(native_parent()),
        Err(PluginError::Unsupported)
    ));
}

// ---------------------------------------------------------------------------------------------
// Crash shield and threading rules
// ---------------------------------------------------------------------------------------------

/// The crash fixture raises an access violation in `process`. In protected mode the test process
/// survives, the block is silent and the instance is disabled for good (legacy policy).
#[cfg(windows)]
#[test]
fn crashing_plugin_is_contained_and_disabled() {
    assert!(std::hint::black_box(
        hyperion_plugin_host::shield::PROTECTED
    ));
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Crash", None);
    let events = recorder(&mut instance);
    let before = instance.controller.save_state().unwrap();
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    let status = rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(status, ProcessStatus::Error);
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0), "silent");
    assert!(instance.controller.is_crashed());
    // The fault on the audio thread is reported once, by the next idle on the main thread.
    assert!(instance.controller.next_idle_deadline().is_some());
    instance.controller.idle();
    instance.controller.idle();
    let crashed = events
        .borrow()
        .iter()
        .filter(|e| matches!(e, HostEvent::Crashed { restartable: true }))
        .count();
    assert_eq!(crashed, 1);
    assert!(instance.controller.next_idle_deadline().is_none());

    // Later blocks never reach the plugin and stay silent.
    rig.main.view_mut().fill(1.0);
    assert_eq!(
        rig.run(instance.processor.as_mut(), BLOCK, &[]),
        ProcessStatus::Error
    );
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));

    // Controller: last known state, everything else refused.
    assert_eq!(instance.controller.save_state().unwrap(), before);
    assert!(matches!(
        instance.controller.load_state(&before),
        Err(PluginError::Crashed(m)) if m.contains(CRASH_FAULT)
    ));
    assert!(matches!(
        instance.controller.set_param_value(ParamId(0), 0.5),
        Err(PluginError::Crashed(_))
    ));
    assert!(instance.controller.open_editor(native_parent()).is_err());
    instance.controller.idle();

    // prepare/release are refused or no-ops; dropping leaks instead of calling the plugin.
    assert!(
        instance
            .processor
            .prepare(&PrepareInfo {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                mode: ProcessMode::Realtime,
                layout,
            })
            .is_err()
    );
    instance.processor.release();
    drop(instance);

    // The module stays usable for healthy instances.
    let mut healthy = instantiate(&format, "HyperION Test Gain", None);
    let layout = prepare(&mut healthy);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    assert_eq!(
        rig.run(healthy.processor.as_mut(), 8, &[]),
        ProcessStatus::Continue
    );
    assert!(!healthy.controller.is_crashed());
}

/// `prepare` belongs on the plugin main thread; debug builds catch a call from elsewhere.
#[cfg(debug_assertions)]
#[test]
fn prepare_off_the_main_thread_is_caught() {
    let format = Vst3Format::new();
    let instance = instantiate(&format, "HyperION Test Gain", None);
    let layout = instance.controller.descriptor().layout.clone();
    let PluginInstance {
        mut processor,
        controller,
    } = instance;
    let result = std::thread::spawn(move || {
        let _ = processor.prepare(&PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            layout,
        });
    })
    .join();
    assert!(result.is_err(), "the debug assertion fired");
    drop(controller);
}

// ---------------------------------------------------------------------------------------------
// Idle scheduling and host-side poisoning (embedding contract)
// ---------------------------------------------------------------------------------------------

#[test]
fn idle_deadline_waker_and_host_poisoning() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Latency", None);
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    instance.controller.set_idle_waker(Arc::new(move || {
        counter.fetch_add(1, Ordering::Relaxed);
    }));
    let layout = prepare(&mut instance);
    instance.controller.idle();
    assert_eq!(
        instance.controller.next_idle_deadline(),
        None,
        "nothing pending"
    );

    // `restartComponent` from the main thread wakes the loop and leaves work for `idle`.
    let before = wakes.load(Ordering::Relaxed);
    instance
        .controller
        .set_param_value(ParamId(0), 256.0 / 8192.0)
        .unwrap();
    assert!(wakes.load(Ordering::Relaxed) > before);
    let deadline = instance.controller.next_idle_deadline().unwrap();
    assert!(deadline <= Instant::now() + Duration::from_millis(10));
    instance.controller.idle();
    assert_eq!(instance.controller.next_idle_deadline(), None);

    // Host code runs inside the shield while the instance is healthy.
    let mut ran = false;
    instance
        .controller
        .run_shielded(&mut || ran = true)
        .unwrap();
    assert!(ran);

    // A host-side fault disables the instance like a plugin fault.
    instance.controller.poison();
    assert!(instance.controller.is_crashed());
    let mut ran = false;
    assert!(matches!(
        instance.controller.run_shielded(&mut || ran = true),
        Err(PluginError::Crashed(_))
    ));
    assert!(!ran, "a poisoned instance does not run host code");
    // One more idle reports the fault (`HostEvent::Crashed`); after that none is asked for.
    assert!(instance.controller.next_idle_deadline().is_some());
    instance.controller.idle();
    assert_eq!(instance.controller.next_idle_deadline(), None);
    // A VST3 preset of its own class is refused before the plug-in sees it.
    let class = hyperion_plugin_host::legacy::vst3_preset::class_id_of_descriptor(
        &instance.controller.descriptor().id,
    )
    .unwrap();
    let preset = hyperion_plugin_host::legacy::vst3_preset::encode(&class, b"state", None).unwrap();
    assert!(matches!(
        hyperion_plugin_host::presets::apply_vst3_preset(instance.controller.as_mut(), &preset),
        Err(hyperion_plugin_host::presets::PresetError::Faulted)
    ));
    let mut rig = Rig::new(&layout);
    rig.main.channel_mut(0).fill(1.0);
    assert_eq!(
        rig.run(instance.processor.as_mut(), BLOCK, &[]),
        ProcessStatus::Error
    );
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));
}

#[test]
fn programs_come_from_the_unit_program_list() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let controller = instance.controller.as_mut();
    assert_eq!(controller.programs(), ["Init", "Bright", "Dark"]);
    assert_eq!(controller.current_program(), Some(0));

    // The program parameter is set on the controller (which updates its other parameters) and
    // reaches the processor at its next block.
    let state = controller.set_program(1).unwrap();
    assert_eq!(state.format, hyperion_plugin_host::PluginFormatKind::Vst3);
    assert_eq!(controller.current_program(), Some(1));
    controller.idle();
    assert_eq!(
        controller.param_value(ParamId(0)),
        0.8,
        "Level of program 1"
    );
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(instance.processor.as_mut(), 32, &[]);
    assert_eq!(rig.params_out(ECHO + 7), [(0, 0.5)]);

    let controller = instance.controller.as_mut();
    controller.set_program(2).unwrap();
    assert_eq!(controller.current_program(), Some(2));
    assert!(matches!(
        controller.set_program(3),
        Err(PluginError::Rejected(_))
    ));

    // A plugin without a program-change parameter has no programs.
    let mut gain = instantiate(&format, "HyperION Test Gain", None);
    assert!(gain.controller.programs().is_empty());
    assert_eq!(gain.controller.current_program(), None);
    assert_eq!(
        gain.controller.set_program(0),
        Err(PluginError::Unsupported)
    );
}

/// The MPE profile follows the plug-in's `IMidiMapping`: the inspector maps pitch bend (and CC 1)
/// on every channel to one parameter and no RPN controllers, so the engine translates MPE to
/// channel 1; the gain effect has no event input.
#[test]
fn mpe_profile_follows_the_midi_mapping() {
    use hyperion_plugin_host::mpe::{COMPAT_BEND_RANGE, MpeRoute};

    let format = Vst3Format::new();
    let inspector = instantiate(&format, "HyperION Test Inspector", None);
    let profile = inspector.controller.mpe_profile();
    assert_eq!(profile.route, MpeRoute::Vst3Mapped);
    assert!(profile.needs_translation());
    assert!(!profile.per_note, "one shared bend parameter");
    assert!(profile.pitch_bend.iter().all(|&b| b));
    assert!(profile.pressure.iter().all(|&b| !b));
    assert!(profile.timbre.iter().all(|&b| !b));
    assert!((profile.bend_range_semitones - COMPAT_BEND_RANGE).abs() < 1e-12);
    assert_eq!(profile.mpe_switch, None);
    assert!(
        profile.native_tuning,
        "the inspector lists kTuningTypeID in INoteExpressionController"
    );

    let gain = instantiate(&format, "HyperION Test Gain", None);
    assert_eq!(gain.controller.mpe_profile().route, MpeRoute::NoMidi);
    assert!(!gain.controller.mpe_profile().native_tuning);
}

/// `request_reset` (user backlog C5): the controller only sets a flag; the processing toggle
/// that resets a VST3's DSP state runs on the audio thread at the start of the next block, once.
#[test]
fn reset_request_reaches_the_plugin_at_the_next_block() {
    const CTX_STARTS: u32 = 1012;
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    let before = rig.param_out(CTX_STARTS);
    assert!(before >= 1.0, "processing was started by prepare");

    instance.controller.request_reset();
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(
        rig.param_out(CTX_STARTS),
        before + 1.0,
        "reset before the block"
    );
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(rig.param_out(CTX_STARTS), before + 1.0, "only once");

    // The engine's own `reset` on the audio thread (insert reset, locate).
    hyperion_testkit::rt::assert_rt_safe(|| instance.processor.reset());
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(rig.param_out(CTX_STARTS), before + 2.0, "direct reset");
    instance.processor.release();
}

/// A8: a staircase ramp over several blocks (the engine's automation grid) reaches the plugin
/// point by point, at its sample offsets. Values pass unchanged, also for a stepped parameter
/// (VST3 plugins quantise normalised values themselves); values outside 0..1 are clamped.
#[test]
fn ramps_across_blocks_keep_every_step() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    for block in 0..4u32 {
        let first = f64::from(block * 2) / 8.0;
        let second = f64::from(block * 2 + 1) / 8.0;
        rig.run(
            instance.processor.as_mut(),
            BLOCK,
            &[param(0, 0, first), param(32, 0, second)],
        );
        assert_eq!(
            rig.params_out(ECHO),
            [(0, first), (32, second)],
            "block {block}"
        );
    }
    rig.run(
        instance.processor.as_mut(),
        BLOCK,
        &[param(4, 7, 0.4), param(8, 5, 1.7), param(9, 6, f64::NAN)],
    );
    assert_eq!(rig.params_out(ECHO + 7), [(4, 0.4)], "stepped: as given");
    assert_eq!(rig.params_out(ECHO + 5), [(8, 1.0)], "clamped");
    assert_eq!(rig.params_out(ECHO + 6), [(9, 0.0)], "not a number");
    assert_eq!(instance.controller.dropped_event_count(), 0);
    instance.processor.release();
}

/// A8: more points for one parameter in a block than its queue holds: the queue keeps the
/// earliest points and always ends on the last value of the block.
#[test]
fn full_point_queues_end_on_the_last_value() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let events: Vec<_> = (0..BLOCK)
        .map(|i| param(i, 0, f64::from(i) / 64.0))
        .collect();
    rig.run(instance.processor.as_mut(), BLOCK, &events);
    let points = rig.params_out(ECHO);
    assert!(points.len() >= 32 && points.len() <= 64, "{}", points.len());
    assert_eq!(points[0], (0, 0.0));
    assert_eq!(points[1], (1, 1.0 / 64.0));
    assert_eq!(*points.last().unwrap(), (BLOCK - 1, 63.0 / 64.0));
    instance.controller.idle();
    assert_eq!(instance.controller.param_value(ParamId(0)), 63.0 / 64.0);
    instance.processor.release();
}

/// A8: an edit the plugin makes itself (its UI) arrives as a typed gesture: begin, the value,
/// end; and the value reaches the plugin's processor at the next block.
#[test]
fn plugin_edits_arrive_as_gestures() {
    const P_TOUCH: u32 = 8;
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let layout = prepare(&mut instance);
    let events = recorder(&mut instance);
    instance
        .controller
        .set_param_value(ParamId(P_TOUCH), 0.3)
        .unwrap();
    instance.controller.idle();
    let got = events.borrow().clone();
    let at = |e: &HostEvent| got.iter().position(|g| g == e).unwrap_or(usize::MAX);
    let begin = at(&HostEvent::GestureBegin(ParamId(0)));
    let change = at(&HostEvent::ParamChanged(ParamId(0), 0.3));
    let end = at(&HostEvent::GestureEnd(ParamId(0)));
    assert!(begin < change && change < end && end < got.len(), "{got:?}");
    assert_eq!(instance.controller.param_value(ParamId(0)), 0.3);

    let mut rig = Rig::new(&layout);
    rig.run(instance.processor.as_mut(), BLOCK, &[]);
    assert_eq!(
        rig.params_out(ECHO),
        [(0, 0.3)],
        "the edit reached the processor"
    );
    instance.processor.release();
}

/// A8: `restartComponent(kParamValuesChanged)` reports the values the plugin changed on its own
/// (here: a program sets `Level`); `kParamTitlesChanged` makes the host read the list again and
/// raises `HostEvent::ParamsChanged`.
#[test]
fn restart_flags_refresh_values_and_the_parameter_list() {
    const P_PROGRAM: u32 = 7;
    const P_RENAME: u32 = 9;
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "HyperION Test Inspector", None);
    let events = recorder(&mut instance);
    assert_eq!(instance.controller.param_value(ParamId(0)), 0.5);

    // Program 2 ("Dark") sets Level to 0.2.
    instance
        .controller
        .set_param_value(ParamId(P_PROGRAM), 1.0)
        .unwrap();
    instance.controller.idle();
    assert!(
        events
            .borrow()
            .contains(&HostEvent::ParamChanged(ParamId(0), 0.2)),
        "{:?}",
        events.borrow()
    );
    assert!(
        !events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::ParamChanged(ParamId(P_PROGRAM), _))),
        "the host's own edit is not reported back"
    );
    events.borrow_mut().clear();
    instance.controller.idle();
    assert!(events.borrow().is_empty(), "reported once");

    let name = |instance: &PluginInstance| instance.controller.params()[0].name.clone();
    assert_eq!(name(&instance), "Level");
    instance
        .controller
        .set_param_value(ParamId(P_RENAME), 1.0)
        .unwrap();
    instance.controller.idle();
    assert_eq!(name(&instance), "Level B");
    assert!(
        events.borrow().contains(&HostEvent::ParamsChanged),
        "{:?}",
        events.borrow()
    );
}

#[test]
fn event_output_buses_are_reported() {
    let format = Vst3Format::new();
    let inspector = instantiate(&format, "HyperION Test Inspector", None);
    assert!(inspector.controller.has_midi_output());
    let gain = instantiate(&format, "HyperION Test Gain", None);
    assert!(!gain.controller.has_midi_output());
    // Event input buses: MIDI focus follows an editor click only to a plug-in that takes MIDI.
    assert!(inspector.controller.accepts_midi());
    assert!(!gain.controller.accepts_midi());
}

/// ARA 2 document controller: the host initializes ARA, creates a controller with its host
/// interfaces, and the plug-in calls back through them (model update, playback request,
/// archiving). The document name round-trips through store and restore.
#[test]
fn an_ara_document_controller_is_created_and_calls_back() {
    use hyperion_plugin_host::ara::{AraArchive, AraHostEvent};
    let format = Vst3Format::new();
    let mut doc = format
        .ara_document(&fixture(ARA), "Song A")
        .unwrap()
        .expect("the ARA fixture has a factory");
    assert_eq!(doc.factory().factory_id, "org.hyperion.test.ara");

    let stored = doc.store().unwrap();
    assert_eq!(stored.archive_id, "org.hyperion.test.ara.archive.2");
    assert_eq!(stored.data, b"HYPERION-ARA-DOC:Song A");

    doc.rename("Song B").unwrap();
    assert_eq!(doc.store().unwrap().data, b"HYPERION-ARA-DOC:Song B");
    doc.notify_model_updates().unwrap();
    let events = doc.take_events();
    for want in [
        AraHostEvent::ArchivingProgress(1.0),
        AraHostEvent::DocumentDataChanged,
        AraHostEvent::StartPlayback,
        AraHostEvent::AnalysisProgress {
            audio_source: 0,
            state: 2,
            value: 1.0,
        },
    ] {
        assert!(events.contains(&want), "{want:?} missing from {events:?}");
    }

    doc.restore(&stored).unwrap();
    assert_eq!(doc.store().unwrap().data, b"HYPERION-ARA-DOC:Song A");
    let foreign = AraArchive {
        archive_id: "org.other".into(),
        data: stored.data.clone(),
    };
    assert!(
        doc.restore(&foreign).is_err(),
        "a foreign archive id is refused"
    );

    // A second document shares the one ARA initialization; dropping both uninitializes.
    let second = format.ara_document(&fixture(ARA), "Song C").unwrap();
    assert!(
        second.is_some(),
        "ARA initialized once serves a second controller"
    );
    drop(second);
    drop(doc);
    let again = format.ara_document(&fixture(ARA), "Song D").unwrap();
    assert!(
        again.is_some(),
        "ARA initializes again after the last document is gone"
    );
}

/// ARA 2 model graph: the host builds a musical context, a region sequence,
/// an audio source, a modification and a playback region in an editing cycle; the fixture logs
/// every call it gets (stored after the document name) and asserts on any broken one. Sample
/// access reads back through the host's audio reader. Graph rules are refused before the plug-in
/// sees them, and dropping the document tears the rest of the graph down.
#[test]
fn an_ara_model_graph_is_built_checked_and_torn_down() {
    use hyperion_plugin_host::ara::{
        AraAudioModification, AraAudioSource, AraAudioSourceInfo, AraColor, AraDocumentError,
        AraHostEvent, AraMusicalContext, AraObjectId, AraPlaybackRegion, AraRegionSequence,
        transformation,
    };
    use std::sync::Arc;

    /// Channel `c`, frame `i` holds `i + 100 c`.
    struct Ramp;
    impl AraAudioSource for Ramp {
        fn channels(&self) -> usize {
            2
        }
        fn read(&self, position: i64, out: &mut [&mut [f32]]) -> bool {
            for (c, ch) in out.iter_mut().enumerate() {
                for (i, s) in ch.iter_mut().enumerate() {
                    *s = (position + i as i64) as f32 + 100.0 * c as f32;
                }
            }
            true
        }
    }
    let asserts = |events: &[AraHostEvent]| -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                AraHostEvent::Assert { diagnosis, .. } => Some(diagnosis.clone()),
                _ => None,
            })
            .collect()
    };
    let log = |doc: &mut hyperion_plugin_host::ara::AraDocument| -> Vec<String> {
        let data = doc.store().unwrap().data;
        String::from_utf8(data)
            .unwrap()
            .lines()
            .skip(1)
            .map(str::to_owned)
            .collect()
    };

    let format = Vst3Format::new();
    let mut doc = format
        .ara_document(&fixture(ARA), "Model")
        .unwrap()
        .expect("the ARA fixture has a factory");

    // The packed interface configuration hands the fixture a working assert slot.
    doc.rename("assert-me").unwrap();
    assert_eq!(asserts(&doc.take_events()), ["assert-me"]);
    doc.rename("Model").unwrap();

    let song = AraMusicalContext {
        name: "Song".into(),
        order_index: 0,
        color: Some(AraColor {
            r: 1.0,
            g: 0.5,
            b: 0.0,
        }),
    };
    assert!(matches!(
        doc.create_musical_context(&song),
        Err(AraDocumentError::NotEditing)
    ));
    assert_eq!(doc.object_count(), 0);

    doc.begin_editing().unwrap();
    let ctx = doc.create_musical_context(&song).unwrap();
    let seq = doc
        .create_region_sequence(&AraRegionSequence {
            name: "Vocals".into(),
            order_index: 1,
            musical_context: ctx,
            color: None,
        })
        .unwrap();
    let info = AraAudioSourceInfo {
        name: Some("take1".into()),
        persistent_id: "src-1".into(),
        sample_count: 48_000,
        sample_rate: 48_000.0,
        channel_count: 2,
        merits_64_bit_samples: false,
    };
    let src = doc.create_audio_source(&info, Arc::new(Ramp)).unwrap();
    assert!(
        matches!(
            doc.create_audio_source(&info, Arc::new(Ramp)),
            Err(AraDocumentError::BadValue(_))
        ),
        "a persistent id is used once"
    );
    let mono = AraAudioSourceInfo {
        persistent_id: "src-2".into(),
        channel_count: 1,
        ..info.clone()
    };
    assert!(
        matches!(
            doc.create_audio_source(&mono, Arc::new(Ramp)),
            Err(AraDocumentError::BadValue(_))
        ),
        "the reader's channel count must match"
    );
    let modification = doc
        .create_audio_modification(
            src,
            &AraAudioModification {
                name: Some("edit".into()),
                persistent_id: "mod-1".into(),
            },
        )
        .unwrap();
    let mut clip = AraPlaybackRegion {
        transformation_flags: transformation::TIMESTRETCH,
        start_in_modification: 0.5,
        duration_in_modification: 2.0,
        start_in_playback: 1.0,
        duration_in_playback: 2.0,
        region_sequence: AraObjectId(999),
        name: Some("Clip".into()),
        color: None,
    };
    assert!(matches!(
        doc.create_playback_region(modification, &clip),
        Err(AraDocumentError::UnknownObject(AraObjectId(999)))
    ));
    clip.region_sequence = seq;
    let region = doc.create_playback_region(modification, &clip).unwrap();
    assert!(
        matches!(doc.destroy_object(src), Err(AraDocumentError::InUse(_))),
        "a source with a modification stays"
    );
    doc.end_editing().unwrap();
    assert!(matches!(
        doc.destroy_object(region),
        Err(AraDocumentError::NotEditing)
    ));

    // Sample access may change outside editing; the fixture reads 4 frames through the host.
    doc.enable_audio_source_samples_access(src, true).unwrap();
    assert_eq!(
        log(&mut doc),
        [
            "ctx+ h1 Song o0 c1",
            "seq+ h2 Vocals o1 in=h1 c0",
            "src+ h3 take1 src-1 n48000 r48000 ch2 w0",
            "mod+ h4 of=h3 edit mod-1",
            "reg+ h5 of=h4 seq=h2 ctx=h1 t=1+2 m=0.5+2 f1 Clip",
            "src on h3 ok1 [0.0, 1.0, 2.0, 3.0]",
        ]
    );

    doc.begin_editing().unwrap();
    clip.start_in_playback = 4.0;
    doc.update_playback_region(region, &clip).unwrap();
    assert!(
        matches!(
            doc.update_audio_source(src, &mono),
            Err(AraDocumentError::BadValue(_))
        ),
        "no format change while sample access is on"
    );
    doc.enable_audio_source_samples_access(src, false).unwrap();
    assert!(
        matches!(
            doc.update_audio_source(src, &mono),
            Err(AraDocumentError::BadValue(_))
        ),
        "the channel count stays that of the reader, with sample access off too"
    );
    doc.destroy_object(region).unwrap();
    doc.destroy_object(modification).unwrap();
    doc.end_editing().unwrap();
    assert_eq!(doc.object_count(), 3);
    assert_eq!(
        log(&mut doc)[6..],
        [
            "reg~ h5 of=h4 seq=h2 ctx=h1 t=4+2 m=0.5+2 f1 Clip",
            "src off h3",
            "reg- h5",
            "mod- h4",
        ]
    );
    assert_eq!(asserts(&doc.take_events()), Vec::<String>::new());

    // Context, sequence and source are left: dropping the document destroys them first (the
    // fixture asserts when a controller goes with live objects).
    drop(doc);
    let next = format
        .ara_document(&fixture(ARA), "After")
        .unwrap()
        .unwrap();
    assert_eq!(asserts(&next.take_events()), Vec::<String>::new());
}

/// ARA 2 plug-in instance binding: an instance of the gain class is bound to
/// the document with roles right after it is created; regions and sequences go to its renderers
/// and the editor view hears the selection. The fixture logs every call (after checking each ref
/// against its graph) and asserts on a broken one. Calls for an unassigned role, repeats, and a
/// rendered region's destroy are refused before the plug-in sees them; unbinding and the
/// document's drop take everything back from the renderers.
#[test]
fn an_ara_instance_is_bound_with_roles_and_renders_regions() {
    use hyperion_plugin_host::ara::{
        AraAudioModification, AraAudioSource, AraAudioSourceInfo, AraDocumentError, AraHostEvent,
        AraMusicalContext, AraObjectId, AraPlaybackRegion, AraRegionSequence, AraRenderer,
        AraRoles,
    };
    use std::sync::Arc;

    struct Silence;
    impl AraAudioSource for Silence {
        fn channels(&self) -> usize {
            2
        }
        fn read(&self, _: i64, out: &mut [&mut [f32]]) -> bool {
            out.iter_mut().for_each(|c| c.fill(0.0));
            true
        }
    }
    let asserts = |events: &[AraHostEvent]| -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                AraHostEvent::Assert { diagnosis, .. } => Some(diagnosis.clone()),
                _ => None,
            })
            .collect()
    };
    let log = |doc: &mut hyperion_plugin_host::ara::AraDocument| -> Vec<String> {
        let data = doc.store().unwrap().data;
        String::from_utf8(data)
            .unwrap()
            .lines()
            .skip(1)
            .map(str::to_owned)
            .collect()
    };

    let format = Vst3Format::new();
    let mut doc = format
        .ara_document(&fixture(ARA), "Bind")
        .unwrap()
        .expect("the ARA fixture has a factory");
    doc.begin_editing().unwrap();
    let ctx = doc
        .create_musical_context(&AraMusicalContext {
            name: "Song".into(),
            order_index: 0,
            color: None,
        })
        .unwrap();
    let seq = doc
        .create_region_sequence(&AraRegionSequence {
            name: "Vocals".into(),
            order_index: 0,
            musical_context: ctx,
            color: None,
        })
        .unwrap();
    let src = doc
        .create_audio_source(
            &AraAudioSourceInfo {
                name: None,
                persistent_id: "src-1".into(),
                sample_count: 48_000,
                sample_rate: 48_000.0,
                channel_count: 2,
                merits_64_bit_samples: false,
            },
            Arc::new(Silence),
        )
        .unwrap();
    let modification = doc
        .create_audio_modification(
            src,
            &AraAudioModification {
                name: None,
                persistent_id: "mod-1".into(),
            },
        )
        .unwrap();
    let region = doc
        .create_playback_region(
            modification,
            &AraPlaybackRegion {
                transformation_flags: 0,
                start_in_modification: 0.0,
                duration_in_modification: 1.0,
                start_in_playback: 0.0,
                duration_in_playback: 1.0,
                region_sequence: seq,
                name: None,
                color: None,
            },
        )
        .unwrap();
    doc.end_editing().unwrap();
    let built = log(&mut doc).len();

    let descriptor = find(
        &descriptors(&format, &fixture(ARA)),
        "HyperION Test Gain ARA",
    );
    let config = InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    };
    let player_roles = AraRoles(AraRoles::PLAYBACK_RENDERER.0 | AraRoles::EDITOR_VIEW.0);
    let (mut player, p) = format
        .instantiate_ara(&descriptor, &config, &mut doc, player_roles)
        .unwrap();
    assert_eq!(doc.binding_roles(p), Some(player_roles));
    assert_eq!(doc.binding_count(), 1);

    doc.add_to_renderer(p, AraRenderer::Playback, region)
        .unwrap();
    // While the instance renders (activated) its playback renderer does not change.
    prepare(&mut player);
    assert!(doc.binding_renders(p));
    for result in [
        doc.remove_from_renderer(p, AraRenderer::Playback, region),
        doc.unbind(p).map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(AraDocumentError::BadValue(_))),
            "refused while rendering"
        );
    }
    player.processor.release();
    assert!(!doc.binding_renders(p));
    let refused = [
        (
            doc.add_to_renderer(p, AraRenderer::Playback, region),
            "a region is added once",
        ),
        (
            doc.add_to_renderer(p, AraRenderer::Editor, region),
            "the editor renderer role is not assigned",
        ),
        (
            doc.add_to_renderer(p, AraRenderer::Playback, seq),
            "the playback renderer takes regions only",
        ),
    ];
    for (result, why) in refused {
        assert!(
            matches!(result, Err(AraDocumentError::BadValue(_))),
            "{why}"
        );
    }
    assert!(matches!(
        doc.add_to_renderer(p, AraRenderer::Playback, AraObjectId(999)),
        Err(AraDocumentError::UnknownObject(_))
    ));
    doc.begin_editing().unwrap();
    assert!(
        matches!(doc.destroy_object(region), Err(AraDocumentError::InUse(_))),
        "a rendered region stays"
    );
    doc.end_editing().unwrap();

    doc.notify_selection(p, &[region], &[seq], Some((1.0, 2.0)))
        .unwrap();
    doc.notify_selection(p, &[], &[], None).unwrap();
    assert!(matches!(
        doc.notify_selection(p, &[seq], &[], None),
        Err(AraDocumentError::UnknownObject(_))
    ));
    doc.notify_hidden_sequences(p, &[seq]).unwrap();
    doc.remove_from_renderer(p, AraRenderer::Playback, region)
        .unwrap();
    assert!(matches!(
        doc.remove_from_renderer(p, AraRenderer::Playback, region),
        Err(AraDocumentError::BadValue(_))
    ));
    doc.add_to_renderer(p, AraRenderer::Playback, region)
        .unwrap();

    // A second instance previews the region and its sequence in its editor renderer.
    let (editor, e) = format
        .instantiate_ara(&descriptor, &config, &mut doc, AraRoles::EDITOR_RENDERER)
        .unwrap();
    doc.add_to_renderer(e, AraRenderer::Editor, region).unwrap();
    doc.add_to_renderer(e, AraRenderer::Editor, seq).unwrap();
    assert!(
        matches!(
            doc.notify_hidden_sequences(e, &[seq]),
            Err(AraDocumentError::BadValue(_))
        ),
        "the editor view role is not assigned"
    );
    assert!(
        !doc.unbind(e).unwrap(),
        "the instance still holds its plug-in object"
    );
    assert_eq!(doc.binding_count(), 1);
    assert_eq!(doc.binding_roles(e), None);
    drop(editor);

    assert_eq!(
        log(&mut doc)[built..],
        [
            "bind k7 a5",
            "pr+ h5",
            "sel r[h5] s[h2] t1+2",
            "sel r[] s[] t-",
            "hide [h2]",
            "pr- h5",
            "pr+ h5",
            "bind k7 a2",
            "er+ h5",
            "es+ h2",
            "er- h5",
            "es- h2",
        ]
    );
    assert_eq!(asserts(&doc.take_events()), Vec::<String>::new());

    // The instance goes first; the document then takes the region back from its renderer before
    // it destroys the graph (the fixture asserts on a rendered region's destroy).
    drop(player);
    drop(doc);
    let next = format
        .ara_document(&fixture(ARA), "After")
        .unwrap()
        .unwrap();
    assert_eq!(asserts(&next.take_events()), Vec::<String>::new());
}

/// ARA archive round trip: the project file keeps the plug-in's bytes in an
/// envelope; a new document with objects of the same persistent ids gets the archived states
/// back. The fixture notes every state it restored in its call log.
#[test]
fn an_ara_archive_round_trips_into_a_new_document() {
    use hyperion_plugin_host::ara::{
        ARCHIVE_VERSION, AraArchiveBytes, AraAudioModification, AraAudioSource, AraAudioSourceInfo,
        AraDocument, AraDocumentError, AraIdMap, AraRestoreFilter, AraStoreFilter,
    };
    use std::sync::Arc;

    struct Silence;
    impl AraAudioSource for Silence {
        fn channels(&self) -> usize {
            2
        }
        fn read(&self, _: i64, out: &mut [&mut [f32]]) -> bool {
            out.iter_mut().for_each(|c| c.fill(0.0));
            true
        }
    }
    let source = |pid: &str| AraAudioSourceInfo {
        name: Some(format!("take {pid}")),
        persistent_id: pid.into(),
        sample_count: 480,
        sample_rate: 48_000.0,
        channel_count: 2,
        merits_64_bit_samples: false,
    };
    // Sources `a`, `b` with modifications `ma`, `mb`, made in one editing cycle.
    let build = |doc: &mut AraDocument, with_b: bool| {
        doc.begin_editing().unwrap();
        let mut ids = Vec::new();
        for (pid, m) in [("a", "ma"), ("b", "mb")] {
            if pid == "b" && !with_b {
                continue;
            }
            let s = doc
                .create_audio_source(&source(pid), Arc::new(Silence))
                .unwrap();
            let md = doc
                .create_audio_modification(
                    s,
                    &AraAudioModification {
                        name: None,
                        persistent_id: m.into(),
                    },
                )
                .unwrap();
            ids.push((s, md));
        }
        doc.end_editing().unwrap();
        ids
    };
    let log = |doc: &mut AraDocument| -> Vec<String> {
        String::from_utf8(doc.store_archive().unwrap().data)
            .unwrap()
            .lines()
            .skip(1)
            .map(str::to_owned)
            .collect()
    };

    let format = Vst3Format::new();
    let mut first = format
        .ara_document(&fixture(ARA), "Song A")
        .unwrap()
        .unwrap();
    let ids = build(&mut first, true);
    let archive = first.store_archive().unwrap();
    assert_eq!(archive.factory_id, "org.hyperion.test.ara");
    assert_eq!(archive.archive_id, "org.hyperion.test.ara.archive.2");
    assert_eq!(archive.archive_version, ARCHIVE_VERSION);
    assert_eq!(archive.archive_version, 1);
    assert!(archive.data.starts_with(b"HYPERION-ARA-DOC:Song A"));
    assert_eq!(
        first.store_archive().unwrap(),
        archive,
        "the same state archives to the same bytes"
    );
    assert_eq!(
        first.store().unwrap().data,
        archive.data,
        "the envelope carries the plug-in's raw bytes"
    );
    // Not during an editing cycle.
    first.begin_editing().unwrap();
    assert!(matches!(
        first.store_archive(),
        Err(AraDocumentError::BadValue(_))
    ));
    first.end_editing().unwrap();

    // A new document, objects with the same persistent ids, restored in its own cycle.
    let mut second = format
        .ara_document(&fixture(ARA), "Other")
        .unwrap()
        .unwrap();
    build(&mut second, true);
    second.restore_archive(&archive).unwrap();
    assert!(!second.is_editing());
    let restored = log(&mut second);
    for want in [
        "restored src a a",
        "restored src b b",
        "restored mod ma ma",
        "restored mod mb mb",
    ] {
        assert!(restored.iter().any(|l| l == want), "{want} in {restored:?}");
    }
    assert!(
        String::from_utf8(second.store_archive().unwrap().data)
            .unwrap()
            .starts_with("HYPERION-ARA-DOC:Song A"),
        "the document state came back"
    );

    // A graph without `b`: its archived state is ignored, as the SDK says.
    let mut third = format
        .ara_document(&fixture(ARA), "Third")
        .unwrap()
        .unwrap();
    build(&mut third, false);
    third.restore_archive(&archive).unwrap();
    let restored = log(&mut third);
    assert!(restored.iter().any(|l| l == "restored src a a"));
    assert!(!restored.iter().any(|l| l.contains(" b ")), "{restored:?}");

    // Restore inside the host's own rebuild cycle (objects made, then restored, then closed).
    let mut fourth = format
        .ara_document(&fixture(ARA), "Fourth")
        .unwrap()
        .unwrap();
    fourth.begin_editing().unwrap();
    let s = fourth
        .create_audio_source(&source("a"), Arc::new(Silence))
        .unwrap();
    fourth
        .create_audio_modification(
            s,
            &AraAudioModification {
                name: None,
                persistent_id: "ma".into(),
            },
        )
        .unwrap();
    fourth.restore_archive(&archive).unwrap();
    assert!(fourth.is_editing(), "the open cycle stays the host's");
    fourth.end_editing().unwrap();
    assert!(log(&mut fourth).iter().any(|l| l == "restored mod ma ma"));

    // A compatible older archive id is accepted, a foreign one and an unknown envelope refused.
    let older = AraArchiveBytes {
        archive_id: "org.hyperion.test.ara.archive.1".into(),
        ..archive.clone()
    };
    second.restore_archive(&older).unwrap();
    // A project file that saved no archive id: the factory's own is meant.
    let no_id = AraArchiveBytes {
        archive_id: String::new(),
        ..archive.clone()
    };
    second.restore_archive(&no_id).unwrap();
    assert_eq!(
        second.restore_archive(&AraArchiveBytes {
            factory_id: "com.other.plugin".into(),
            ..archive.clone()
        }),
        Err(AraDocumentError::ForeignFactory("com.other.plugin".into()))
    );
    let foreign = AraArchiveBytes {
        archive_id: "org.other.archive".into(),
        ..archive.clone()
    };
    assert_eq!(
        second.restore_archive(&foreign),
        Err(AraDocumentError::ForeignArchive("org.other.archive".into()))
    );
    let future = AraArchiveBytes {
        archive_version: 2,
        ..archive.clone()
    };
    assert_eq!(
        second.restore_archive(&future),
        Err(AraDocumentError::ArchiveVersion(2))
    );
    assert!(!second.is_editing(), "a refused restore opens no cycle");

    // Partial persistence: only source `b` and modification `mb`, without document data.
    let part = first
        .store_archive_partial(&AraStoreFilter {
            document_data: false,
            audio_sources: vec![ids[1].0],
            audio_modifications: vec![ids[1].1],
        })
        .unwrap();
    assert_eq!(part.factory_id, archive.factory_id);
    assert_eq!(part.data, b"HYPERION-ARA-DOC:\nsrc b\nmod mb");
    assert!(
        matches!(
            first.store_archive_partial(&AraStoreFilter {
                audio_sources: vec![ids[0].1],
                ..AraStoreFilter::default()
            }),
            Err(AraDocumentError::BadValue(_))
        ),
        "a modification is not an audio source"
    );
    // Restore it into a graph whose source is called `x`, mapping `b` to `x`.
    let mut fifth = format
        .ara_document(&fixture(ARA), "Fifth")
        .unwrap()
        .unwrap();
    fifth.begin_editing().unwrap();
    let x = fifth
        .create_audio_source(&source("x"), Arc::new(Silence))
        .unwrap();
    fifth
        .create_audio_modification(
            x,
            &AraAudioModification {
                name: None,
                persistent_id: "mx".into(),
            },
        )
        .unwrap();
    fifth.end_editing().unwrap();
    fifth
        .restore_archive_partial(
            &part,
            &AraRestoreFilter {
                document_data: false,
                audio_sources: vec![AraIdMap {
                    archive_id: "b".into(),
                    current_id: "x".into(),
                }],
                audio_modifications: vec![AraIdMap::same("mb")],
            },
        )
        .unwrap();
    let restored = log(&mut fifth);
    assert!(restored.iter().any(|l| l == "restored src b x"));
    assert!(
        !restored.iter().any(|l| l.starts_with("restored mod")),
        "mb has no object here: {restored:?}"
    );
    assert!(
        String::from_utf8(fifth.store_archive().unwrap().data)
            .unwrap()
            .starts_with("HYPERION-ARA-DOC:Fifth"),
        "no document data was asked for"
    );
}

/// Content change notifications: recorded inside `notify_model_updates`, polled with
/// `take_content_changes` and `take_analysis_progress`.
#[test]
fn an_ara_document_reports_content_changes() {
    let mut doc = Vst3Format::new()
        .ara_document(&fixture(ARA), "Changes")
        .unwrap()
        .unwrap();
    let ids = crate::ara_content::build(&mut doc);
    crate::ara_content::check_changes(&mut doc, &ids);
}

/// ARA content readers: notes, tempo, bar signatures, key signatures and
/// chords of an audio source and modification, and notes and tempo of a playback region, with
/// grades, a time range, content that is not available and a garbage event count.
#[test]
fn an_ara_document_reads_content() {
    let mut doc = Vst3Format::new()
        .ara_document(&fixture(ARA), "Content")
        .unwrap()
        .unwrap();
    let ids = crate::ara_content::build(&mut doc);
    crate::ara_content::check(&mut doc, &ids);
    // Reading is allowed inside an editing cycle too (ARA 2.0 final).
    doc.begin_editing().unwrap();
    assert!(
        doc.read_content(
            hyperion_plugin_host::ara::AraContentTarget::AudioSource(ids.source),
            hyperion_plugin_host::ara::AraContentType::TempoEntries,
            None
        )
        .is_ok()
    );
    doc.end_editing().unwrap();
}
