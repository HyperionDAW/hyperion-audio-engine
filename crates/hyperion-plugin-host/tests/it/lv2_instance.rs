//! LV2 instances through the system's `lilv` (Linux, `lv2-lilv` feature) against the LV2
//! project's example plug-ins (`lv2-examples`, ISC: `eg-amp`, `eg-midigate`, `eg-sampler`) in
//! `/usr/lib/lv2`. A machine without them skips these tests with a note.

#![allow(clippy::print_stderr, reason = "test code: the skip note")]

use std::path::Path;
use std::sync::Arc;

use hyperion_core::{
    AudioBuffer, BusLayout, Event, EventBody, EventBuffer, PrepareInfo, ProcessContext,
    ProcessMode, ProcessStatus, Processor, TransportInfo,
};
use hyperion_plugin_host::PluginController;
use hyperion_plugin_host::lv2::Lv2World;
use hyperion_plugin_host::lv2::lilv::LilvWorld;
use hyperion_plugin_host::lv2::lilv_instance::create;

const LV2_DIR: &str = "/usr/lib/lv2";

fn world_with(bundle: &str) -> Option<Arc<LilvWorld>> {
    let path = Path::new(LV2_DIR).join(bundle);
    if !path.is_dir() {
        eprintln!(
            "skipped: {} is not installed (package lv2-examples)",
            path.display()
        );
        return None;
    }
    let mut world = LilvWorld::new().unwrap();
    world.load(&[path]).unwrap();
    Some(Arc::new(world))
}

fn prepare(processor: &mut dyn Processor) {
    processor
        .prepare(&PrepareInfo {
            sample_rate: 48_000.0,
            max_block_frames: 64,
            mode: ProcessMode::Realtime,
            layout: BusLayout::stereo_effect(),
        })
        .unwrap();
}

/// One block of 64 frames of `input` through `processor`; the output channel.
fn block(processor: &mut dyn Processor, input: f32, events: &[Event]) -> Vec<f32> {
    let mut main = AudioBuffer::new(1, 64);
    main.view_mut().fill(input);
    let mut events_out = EventBuffer::with_capacity(16);
    let transport = TransportInfo::default();
    let mut ctx = ProcessContext {
        frames: 64,
        main: main.view_mut(),
        aux_inputs: &[],
        aux_outputs: &mut [],
        events_in: events,
        events_out: &mut events_out,
        sysex_in: &[],
        transport: &transport,
    };
    assert_eq!(processor.process(&mut ctx), ProcessStatus::Continue);
    main.channel(0).to_vec()
}

#[test]
fn amp_applies_its_gain_control_and_keeps_it_in_its_state() {
    let Some(world) = world_with("eg-amp.lv2") else {
        return;
    };
    let (mut processor, mut controller) =
        create(&world, "http://lv2plug.in/plugins/eg-amp", 48_000.0, 64).unwrap();
    assert_eq!(controller.params().len(), 1);
    prepare(&mut processor);
    let unity = block(&mut processor, 0.5, &[]);
    assert!(unity.iter().all(|s| (s - 0.5).abs() < 1e-4), "{unity:?}");
    // -6.0206 dB halves the signal.
    let gain = controller.params()[0].clone();
    assert_eq!(gain.short_name, "gain");
    let half_db = gain.range.to_normalized(-6.020_6);
    controller.set_param_value(gain.id, half_db).unwrap();
    let half = block(&mut processor, 0.5, &[]);
    assert!(half.iter().all(|s| (s - 0.25).abs() < 1e-3), "{half:?}");

    // The state is the legacy Turtle text and brings the gain back.
    let saved = controller.save_state().unwrap();
    let text = String::from_utf8(saved.data.clone()).unwrap();
    assert!(
        text.contains("savedState") && text.contains("gain"),
        "{text}"
    );
    controller
        .set_param_value(gain.id, gain.range.to_normalized(0.0))
        .unwrap();
    controller.load_state(&saved).unwrap();
    assert!((controller.param_value(gain.id) - half_db).abs() < 1e-4);
    let again = block(&mut processor, 0.5, &[]);
    assert!(again.iter().all(|s| (s - 0.25).abs() < 1e-3), "{again:?}");
    processor.release();
}

/// eg-amp's state as 1.x stored it in a Linux project: no project file with an LV2 slot exists
/// on the development machines (1.x hosted LV2 only on Linux builds), so the text is the
/// documented 1.x writer output: `lilv_state_to_string` of a
/// POD, portable state with subject `<plugin URI>/savedState`, no base URI, port values only, no
/// NUL and no wrapper.
const AMP_1X_STATE: &str = r#"@prefix atom: <http://lv2plug.in/ns/ext/atom#> .
@prefix lv2: <http://lv2plug.in/ns/lv2core#> .
@prefix pset: <http://lv2plug.in/ns/ext/presets#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix state: <http://lv2plug.in/ns/ext/state#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

<http://lv2plug.in/plugins/eg-amp/savedState>
	a pset:Preset ;
	lv2:appliesTo <http://lv2plug.in/plugins/eg-amp> ;
	lv2:port [
		lv2:symbol "gain" ;
		pset:value "-6.0206"^^xsd:float
	] .
"#;

#[test]
fn a_state_saved_by_1x_restores_and_ours_keeps_its_subject() {
    let Some(world) = world_with("eg-amp.lv2") else {
        return;
    };
    let (mut processor, mut controller) =
        create(&world, "http://lv2plug.in/plugins/eg-amp", 48_000.0, 64).unwrap();
    prepare(&mut processor);
    let gain = controller.params()[0].clone();
    let mut state = controller.save_state().unwrap();

    // Ours: the same subject and plug-in link, no NUL.
    let text = String::from_utf8(state.data.clone()).unwrap();
    assert!(
        text.contains("<http://lv2plug.in/plugins/eg-amp/savedState>")
            && text.contains("lv2:appliesTo <http://lv2plug.in/plugins/eg-amp>"),
        "{text}"
    );
    assert!(!state.data.contains(&0));

    // 1.x's: restores the gain it carries.
    state.data = AMP_1X_STATE.as_bytes().to_vec();
    controller.load_state(&state).unwrap();
    let expected = gain.range.to_normalized(-6.020_6);
    assert!((controller.param_value(gain.id) - expected).abs() < 1e-4);
    let half = block(&mut processor, 0.5, &[]);
    assert!(half.iter().all(|s| (s - 0.25).abs() < 1e-3), "{half:?}");
    processor.release();
}

#[test]
fn midigate_opens_on_a_note_from_the_atom_input() {
    let Some(world) = world_with("eg-midigate.lv2") else {
        return;
    };
    let (mut processor, _controller) = create(
        &world,
        "http://lv2plug.in/plugins/eg-midigate",
        48_000.0,
        64,
    )
    .unwrap();
    prepare(&mut processor);
    let closed = block(&mut processor, 1.0, &[]);
    assert!(closed.iter().all(|s| s.abs() < 1e-9), "{closed:?}");
    let note = Event::new(
        16,
        EventBody::NoteOn {
            channel: 0,
            key: 60,
            velocity: 1.0,
            note_id: 0,
            tuning: 0.0,
        },
    );
    // The example updates its note count before it writes the audio up to the event, so the
    // whole block is open (its own behaviour, not the host's event timing).
    let open = block(&mut processor, 1.0, &[note]);
    assert!(open.iter().all(|s| (s - 1.0).abs() < 1e-6), "{open:?}");
    let held = block(&mut processor, 1.0, &[]);
    assert!(held.iter().all(|s| (s - 1.0).abs() < 1e-6), "{held:?}");
    let off = Event::new(
        16,
        EventBody::NoteOff {
            channel: 0,
            key: 60,
            velocity: 0.0,
            note_id: 0,
        },
    );
    let closed = block(&mut processor, 1.0, &[off]);
    assert!(closed.iter().all(|s| s.abs() < 1e-9), "{closed:?}");
}

#[test]
fn sampler_runs_with_its_worker() {
    let Some(world) = world_with("eg-sampler.lv2") else {
        return;
    };
    let (mut processor, _controller) =
        create(&world, "http://lv2plug.in/plugins/eg-sampler", 48_000.0, 64).unwrap();
    prepare(&mut processor);
    for _ in 0..20 {
        let out = block(&mut processor, 0.0, &[]);
        assert!(out.iter().all(|s| s.is_finite()));
    }
    // Dropping the processor joins the worker thread before the instance is freed.
    drop(processor);
}

#[test]
fn the_format_instantiates_from_a_scanned_descriptor() {
    use hyperion_plugin_host::lv2::Lv2Format;
    use hyperion_plugin_host::{InstantiateConfig, PluginFormat};

    let bundle = Path::new(LV2_DIR).join("eg-amp.lv2");
    if !bundle.is_dir() {
        eprintln!("skipped: {} is not installed", bundle.display());
        return;
    }
    let format = Lv2Format::new();
    let descriptors = format.scan(&bundle).unwrap();
    let amp = descriptors
        .iter()
        .find(|d| d.id == "http://lv2plug.in/plugins/eg-amp")
        .unwrap();
    let mut first = format
        .instantiate(amp, &InstantiateConfig::new(48_000.0, 64))
        .unwrap();
    // A second instance shares the bundle's world.
    let second = format
        .instantiate(amp, &InstantiateConfig::new(48_000.0, 64))
        .unwrap();
    assert_eq!(first.controller.descriptor().id, amp.id);
    prepare(first.processor.as_mut());
    let out = block(first.processor.as_mut(), 0.5, &[]);
    assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-4), "{out:?}");
    drop(second);
    first.processor.release();
}

#[test]
fn params_starts_from_the_default_state_in_its_data() {
    let Some(world) = world_with("eg-params.lv2") else {
        return;
    };
    // eg-params asks for `state:loadDefaultState`; its data sets the string to "Hello, world".
    let (mut processor, mut controller) =
        create(&world, "http://lv2plug.in/plugins/eg-params", 48_000.0, 64).unwrap();
    let text = String::from_utf8(controller.save_state().unwrap().data).unwrap();
    assert!(text.contains("Hello, world"), "{text}");
    assert!(text.contains("0.1234"), "{text}");
    prepare(&mut processor);
    let out = block(&mut processor, 0.0, &[]);
    assert!(out.iter().all(|s| s.is_finite()));
    processor.release();
}
