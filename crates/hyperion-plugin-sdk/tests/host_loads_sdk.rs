//! The example modules (`examples/hyperion_sdk_effects.rs`, `examples/hyperion_sdk_synth.rs`)
//! loaded in the VST3 host of the engine (`hyperion-plugin-host`): scan, bundle with
//! `moduleinfo.json`, automation, soft bypass, latency, state, notes. Build the examples first:
//! `cargo build -p hyperion-plugin-sdk --examples`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    reason = "test code: exact expected values and small sizes"
)]

#[path = "../examples/common/bundle.rs"]
mod bundle;
mod common;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use hyperion_core::{
    AudioBuffer, AudioViewMut, BusLayout, Event, EventBody, EventBuffer, ParamFlags, ParamId,
    PrepareInfo, ProcessContext, ProcessMode, Processor, TransportInfo,
};
use hyperion_plugin_host::legacy::Vst3StateBlob;
use hyperion_plugin_host::{
    HostEvent, InstantiateConfig, PluginCategory, PluginDescriptor, PluginFormat, PluginFormatKind,
    PluginInstance, PluginState, Vst3Format,
};
use hyperion_plugin_sdk::bundle::Bundle;
use hyperion_plugin_sdk::stable_id;
use hyperion_plugin_sdk::state::StateEnvelope;

use common::module_named;

const RATE: f64 = 48_000.0;
const BLOCK: u32 = 64;
const MODULE: &str = "hyperion_sdk_effects";
const SYNTH: &str = "hyperion_sdk_synth";

/// The built example effects module.
fn module() -> PathBuf {
    module_named(MODULE)
}

fn scratch(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("plugin-sdk")
        .join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn find(list: &[PluginDescriptor], name: &str) -> PluginDescriptor {
    list.iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("{name} not in {list:?}"))
        .clone()
}

fn instantiate(format: &Vst3Format, name: &str) -> PluginInstance {
    let path = match name {
        "SDK Synth" => module_named(SYNTH),
        _ => module(),
    };
    let list = format.scan(&path).unwrap();
    format
        .instantiate(
            &find(&list, name),
            &InstantiateConfig {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                layout: None,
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

struct Rig {
    main: AudioBuffer,
    events_out: EventBuffer,
    transport: TransportInfo,
}

impl Rig {
    fn new(layout: &BusLayout) -> Self {
        Self {
            main: AudioBuffer::new(layout.main_channels(), BLOCK as usize),
            events_out: EventBuffer::with_capacity(256),
            transport: TransportInfo::default(),
        }
    }

    /// One block.
    fn run(&mut self, processor: &mut dyn Processor, events: &[Event]) {
        self.events_out.clear();
        let mut aux_out: Vec<AudioViewMut<'_>> = Vec::new();
        let mut ctx = ProcessContext {
            frames: BLOCK,
            main: self.main.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut aux_out,
            events_in: events,
            events_out: &mut self.events_out,
            sysex_in: &[],
            transport: &self.transport,
        };
        processor.process(&mut ctx);
    }

    fn impulse(&mut self) {
        self.main.view_mut().clear();
        for c in 0..2 {
            self.main.channel_mut(c)[0] = 1.0;
        }
    }
}

fn param(frame: u32, key: &str, value: f64) -> Event {
    Event::new(
        frame,
        EventBody::Param {
            id: ParamId(stable_id(key)),
            value,
        },
    )
}

/// The normalized value of a gain in dB (range -60..=12).
fn gain_norm(db: f64) -> f64 {
    (db + 60.0) / 72.0
}

#[test]
fn scan_lists_the_example_classes() {
    let list = Vst3Format::new().scan(&module()).unwrap();
    assert_eq!(list.len(), 2, "{list:?}");
    for (name, sub) in [("SDK Gain", "Dynamics"), ("SDK Delay", "Delay")] {
        let d = find(&list, name);
        assert_eq!(d.vendor, "Hyperion SDK Examples");
        assert_eq!(d.version, "1.0.0");
        assert_eq!(d.category, PluginCategory::Effect);
        assert!(
            d.sub_categories.iter().any(|s| s == sub),
            "{:?}",
            d.sub_categories
        );
        assert_eq!(d.layout.main_channels(), 2);
    }
}

#[test]
fn bundle_with_module_info_scans_the_same_classes() {
    let dir = scratch("bundle");
    let bundle = Bundle::new("Hyperion SDK Effects", "1.0.0")
        .unwrap()
        .module_info(bundle::read_module(&module(), "Hyperion SDK Effects", "1.0.0").unwrap())
        .binary_file(module())
        .unwrap()
        .write(&dir)
        .unwrap();
    let json = std::fs::read_to_string(bundle.join("Contents/Resources/moduleinfo.json")).unwrap();
    // The words of the example's class id in order, on every platform.
    assert!(
        json.contains("\"CID\": \"48595053444B4741494E000100000001\""),
        "{json}"
    );
    assert!(json.contains("\"Component Controller Class\""));
    assert!(json.contains("\"Sub Categories\": [\"Fx\", \"Delay\"]"));
    let format = Vst3Format::new();
    let list = format.scan(&bundle).unwrap();
    let names: Vec<&str> = list.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&"SDK Gain") && names.contains(&"SDK Delay"));
    let config = InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    };
    format
        .instantiate(&find(&list, "SDK Gain"), &config)
        .unwrap();
}

#[test]
fn parameters_text_and_sample_accurate_automation() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "SDK Gain");
    let params = instance.controller.params();
    let gain = params
        .iter()
        .find(|p| p.id == ParamId(stable_id("gain")))
        .unwrap();
    assert_eq!(gain.name, "Gain");
    let bypass = params
        .iter()
        .find(|p| p.flags.contains(ParamFlags::BYPASS))
        .unwrap();
    assert_eq!(bypass.id, ParamId(stable_id("hyperion.bypass")));
    let c = &instance.controller;
    assert_eq!(
        c.format_param(ParamId(stable_id("gain")), gain_norm(-6.0)),
        "-6.0 dB"
    );
    let parsed = c.parse_param(ParamId(stable_id("gain")), "-6 dB").unwrap();
    assert!((parsed - gain_norm(-6.0)).abs() < 1e-12);
    assert_eq!(c.format_param(bypass.id, 1.0), "On");

    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.run(
        instance.processor.as_mut(),
        &[param(0, "gain", gain_norm(0.0)), param(32, "gain", 0.0)],
    );
    for c in 0..2 {
        assert!(
            rig.main.channel(c)[..32].iter().all(|&s| s == 1.0),
            "unity before frame 32"
        );
        assert!(
            rig.main.channel(c)[32..].iter().all(|&s| s == 0.0),
            "-60 dB from frame 32"
        );
    }
}

#[test]
fn soft_bypass_crossfades_to_the_dry_signal() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "SDK Gain");
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), &[param(0, "gain", 0.0)]);
    assert_eq!(rig.main.channel(0)[10], 0.0);
    instance.controller.set_bypassed(true).unwrap();
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), &[]);
    let ramp = rig.main.channel(0);
    assert!(
        ramp[0] > 0.0 && ramp[0] < 0.1 && ramp[63] == 1.0,
        "one-block ramp: {ramp:?}"
    );
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), &[]);
    assert!(rig.main.channel(0).iter().all(|&s| s == 1.0), "bypassed");
    instance.controller.set_bypassed(false).unwrap();
    rig.run(instance.processor.as_mut(), &[]);
    rig.main.view_mut().fill(1.0);
    rig.run(instance.processor.as_mut(), &[]);
    assert!(
        rig.main.channel(0).iter().all(|&s| s == 0.0),
        "processing again"
    );
}

#[test]
fn latency_is_reported_and_bypass_stays_aligned() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "SDK Delay");
    let layout = prepare(&mut instance);
    assert_eq!(instance.processor.latency_frames(), 64);
    assert_eq!(instance.controller.latency_frames(), 64);
    let mut rig = Rig::new(&layout);
    // Processed: the impulse comes out 64 frames (one block) later.
    rig.impulse();
    rig.run(instance.processor.as_mut(), &[]);
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));
    rig.main.view_mut().clear();
    rig.run(instance.processor.as_mut(), &[]);
    assert_eq!(rig.main.channel(0)[0], 1.0);
    // Bypassed: the dry path is delayed by the same latency.
    instance.controller.set_bypassed(true).unwrap();
    rig.main.view_mut().clear();
    rig.run(instance.processor.as_mut(), &[]);
    rig.impulse();
    rig.run(instance.processor.as_mut(), &[]);
    assert!(
        rig.main.channel(0).iter().all(|&s| s == 0.0),
        "no early dry impulse"
    );
    rig.main.view_mut().clear();
    rig.run(instance.processor.as_mut(), &[]);
    assert_eq!(rig.main.channel(0)[0], 1.0, "dry impulse after the latency");
    assert!(rig.main.channel(0)[1..].iter().all(|&s| s == 0.0));
}

#[test]
fn state_round_trips_and_a_loaded_state_changes_the_latency() {
    let format = Vst3Format::new();
    let mut a = instantiate(&format, "SDK Gain");
    let layout = prepare(&mut a);
    a.controller
        .set_param_value(ParamId(stable_id("gain")), gain_norm(-12.0))
        .unwrap();
    // As in any VST3 plug-in, the component (and its saved state) takes the edit in the next
    // processed block.
    Rig::new(&layout).run(a.processor.as_mut(), &[]);
    let saved = a.controller.save_state().unwrap();
    let blob = Vst3StateBlob::decode(&saved.data).unwrap();
    let envelope = StateEnvelope::decode(blob.component.as_deref().unwrap()).unwrap();
    assert!(
        (envelope.param("gain").unwrap() + 12.0).abs() < 1e-9,
        "{envelope:?}"
    );
    assert_eq!(envelope.param("hyperion.bypass"), Some(0.0));

    let mut b = instantiate(&format, "SDK Gain");
    b.controller.load_state(&saved).unwrap();
    assert!(
        (b.controller.param_value(ParamId(stable_id("gain"))) - gain_norm(-12.0)).abs() < 1e-12
    );
    assert_eq!(
        b.controller.save_state().unwrap(),
        saved,
        "save(load(x)) == x"
    );
    let garbage = PluginState {
        format: PluginFormatKind::Vst3,
        data: b"not a state".to_vec(),
    };
    assert!(b.controller.load_state(&garbage).is_err());

    // The delay's own state section sets its latency: component -> controller message ->
    // restartComponent(kLatencyChanged).
    let mut delay = instantiate(&format, "SDK Delay");
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    delay
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    prepare(&mut delay);
    let state = StateEnvelope {
        plugin_version: 1,
        params: vec![("mix".into(), 100.0)],
        extra: 128u32.to_le_bytes().to_vec(),
    };
    let data = Vst3StateBlob {
        component: Some(state.encode()),
        controller: None,
    }
    .encode();
    delay
        .controller
        .load_state(&PluginState {
            format: PluginFormatKind::Vst3,
            data,
        })
        .unwrap();
    delay.controller.idle();
    assert!(
        events.borrow().contains(&HostEvent::LatencyChanged),
        "{:?}",
        events.borrow()
    );
    assert_eq!(delay.processor.latency_frames(), 128);
}

fn note_on(frame: u32, key: u8) -> Event {
    Event::new(
        frame,
        EventBody::NoteOn {
            channel: 0,
            key,
            velocity: 1.0,
            note_id: -1,
            tuning: 0.0,
        },
    )
}

/// Renders `blocks` blocks and returns the frequency of channel 0 from its rising zero
/// crossings.
fn frequency(rig: &mut Rig, processor: &mut dyn Processor, blocks: usize) -> f64 {
    let mut samples = Vec::with_capacity(blocks * BLOCK as usize);
    for _ in 0..blocks {
        rig.run(processor, &[]);
        samples.extend_from_slice(rig.main.channel(0));
    }
    let crossings: Vec<usize> = samples
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] <= 0.0 && w[1] > 0.0)
        .map(|(i, _)| i)
        .collect();
    let (first, last) = (crossings[0], crossings[crossings.len() - 1]);
    (crossings.len() - 1) as f64 * RATE / (last - first) as f64
}

#[test]
fn the_synth_is_an_instrument_with_an_event_input() {
    let list = Vst3Format::new().scan(&module_named(SYNTH)).unwrap();
    let d = find(&list, "SDK Synth");
    assert_eq!(d.category, PluginCategory::Instrument);
    assert!(
        d.sub_categories.iter().any(|s| s == "Synth"),
        "{:?}",
        d.sub_categories
    );
    assert_eq!(d.layout.main_channels(), 2);
    let instance = instantiate(&Vst3Format::new(), "SDK Synth");
    let params = instance.controller.params();
    for key in ["gain", "attack", "release", "bend_range"] {
        assert!(
            params.iter().any(|p| p.id == ParamId(stable_id(key))),
            "{key}"
        );
    }
}

#[test]
fn notes_play_sample_accurately_and_midi_controllers_arrive_through_the_mapping() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "SDK Synth");
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let p = instance.processor.as_mut();

    // The note starts at frame 16; the output buffer arrives zeroed for an instrument.
    rig.main.view_mut().fill(0.5);
    rig.run(p, &[note_on(16, 69)]);
    let out = rig.main.channel(0);
    assert!(out[..16].iter().all(|&s| s == 0.0), "{:?}", &out[..17]);
    assert!(out[20..].iter().any(|&s| s != 0.0));
    let a4 = frequency(&mut rig, p, 375);
    assert!((a4 - 440.0).abs() < 2.0, "A4 at {a4} Hz");

    // Pitch bend up (non-MPE, channel 0) through IMidiMapping: +2 semitones by default.
    let bend_up = Event::new(
        0,
        EventBody::PitchBend {
            channel: 0,
            value: u32::MAX,
        },
    );
    rig.run(p, &[bend_up]);
    let bent = frequency(&mut rig, p, 375);
    let want = 440.0 * (2.0f64 / 12.0).exp2();
    assert!((bent - want).abs() < 2.0, "bent to {bent} Hz, want {want}");

    // The plug-in's bend range (a parameter) widens it to an octave.
    rig.run(p, &[param(0, "bend_range", 12.0 / 48.0)]);
    let octave = frequency(&mut rig, p, 375);
    assert!((octave - 880.0).abs() < 3.0, "octave bend at {octave} Hz");

    // CC 7 (channel volume) to 0 from frame 8: silent from there.
    let cc7 = Event::new(
        8,
        EventBody::ControlChange {
            channel: 0,
            controller: 7,
            value: 0,
        },
    );
    rig.run(p, &[cc7]);
    assert!(rig.main.channel(0)[..8].iter().any(|&s| s != 0.0));
    assert!(rig.main.channel(0)[8..].iter().all(|&s| s == 0.0));
}

#[test]
fn a_note_off_releases_and_the_release_parameter_is_sample_accurate() {
    let format = Vst3Format::new();
    let mut instance = instantiate(&format, "SDK Synth");
    let layout = prepare(&mut instance);
    let mut rig = Rig::new(&layout);
    let p = instance.processor.as_mut();
    rig.run(p, &[note_on(0, 60), param(0, "release", 0.0)]);
    rig.run(p, &[]);
    assert!(rig.main.channel(0).iter().any(|&s| s != 0.0));
    let off = Event::new(
        32,
        EventBody::NoteOff {
            channel: 0,
            key: 60,
            velocity: 0.0,
            note_id: -1,
        },
    );
    rig.run(p, &[off]);
    assert!(rig.main.channel(0)[..32].iter().any(|&s| s != 0.0));
    assert!(
        rig.main.channel(0)[33..].iter().all(|&s| s == 0.0),
        "1-frame release"
    );
    rig.run(p, &[]);
    assert!(rig.main.channel(0).iter().all(|&s| s == 0.0));
}
