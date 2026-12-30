//! Developer tool: does an installed third-party effect really hear its sidechain key and
//! follow parameter automation when it runs as an insert of the engine? Runs third-party code;
//! never part of the test suite. Writes nothing; the plug-in may write its own settings files.
//!
//! ```text
//! third_party_keyed <module.vst3|module.clap> [--class <name>] [--list]
//!                   [--set "<param>=<text>|n:<normalized>"]... [--key]
//!                   [--auto "<param>=<from>:<to>"] [--plain-layout] [--edit]
//! ```
//!
//! The module is instantiated in process (48 kHz, 4096 frames, main + stereo sidechain bus)
//! and lent to an offline engine render of 2 s, with every `--set` value as a constant lane.
//! The main track plays a 1 kHz sine at -20 dBFS.
//! - `--plain-layout`: the plug-in's own default buses instead of main + sidechain.
//! - `--edit`: every `--set` goes through the controller (`set_param_value`, the generic
//!   editor's path) instead of a constant lane.
//! - `--list`: prints the buses and every parameter (id, name, unit, default as text).
//! - `--key`: renders once with no key and once keyed by a second track (100 Hz sine at
//!   0 dBFS) through a sidechain route, and prints the level of the last 0.5 s of each and the
//!   difference. A keyed effect ducks the main sine: the difference is negative.
//! - `--auto`: renders with a linear lane on the parameter from `<from>` (beat 0) to `<to>`
//!   (beat 2, 1 s at 120 bpm), at 512 and at 64 frame blocks, and prints the level of the first
//!   and the last 100 ms and the largest difference between the two block sizes.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    reason = "developer tool: console report, fixed render lengths and normalized values"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hyperion_core::{
    AudioBuffer, BusLayout, ParamId, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus,
    Processor, ProcessorError, TimeSignature,
};
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::clip::AudioClipParams;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    AudioClipDesc, InsertDesc, InsertId, InsertInstance, MemoryClipSource, ParamLaneDesc,
    RouteDesc, RouteKind, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::{SessionCompiler, TempoMap};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginController, PluginFormat, PluginInstance, Vst3Format,
};

const RATE: f64 = 48_000.0;
const MAX_BLOCK: u32 = 4096;
const FRAMES: i64 = 96_000;
const MAIN: TrackId = TrackId(1);
const KEY: TrackId = TrackId(2);

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

struct Args {
    module: PathBuf,
    class: Option<String>,
    list: bool,
    plain_layout: bool,
    edit: bool,
    sets: Vec<(String, String)>,
    key: bool,
    auto: Option<(String, String, String)>,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let module = it
        .next()
        .ok_or("usage: third_party_keyed <module> [options]")?;
    let mut args = Args {
        module: PathBuf::from(module),
        class: None,
        list: false,
        plain_layout: false,
        edit: false,
        sets: Vec::new(),
        key: false,
        auto: None,
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--class" => args.class = Some(it.next().ok_or("--class needs a name")?),
            "--list" => args.list = true,
            "--plain-layout" => args.plain_layout = true,
            "--key" => args.key = true,
            "--edit" => args.edit = true,
            "--set" => {
                let v = it.next().ok_or("--set needs name=value")?;
                let (n, x) = v.split_once('=').ok_or("--set needs name=value")?;
                args.sets.push((n.to_owned(), x.to_owned()));
            }
            "--auto" => {
                let v = it.next().ok_or("--auto needs name=from:to")?;
                let (n, r) = v.split_once('=').ok_or("--auto needs name=from:to")?;
                let (f, t) = r.split_once(':').ok_or("--auto needs name=from:to")?;
                args.auto = Some((n.to_owned(), f.to_owned(), t.to_owned()));
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(args)
}

fn format_for(module: &Path) -> Box<dyn PluginFormat> {
    let clap = module
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("clap"));
    if clap {
        Box::new(ClapFormat::new())
    } else {
        Box::new(Vst3Format::new())
    }
}

fn instantiate(args: &Args) -> Result<PluginInstance, String> {
    let format = format_for(&args.module);
    let list = format.scan(&args.module).map_err(|e| e.to_string())?;
    let descriptor = list
        .iter()
        .find(|d| args.class.as_deref().is_none_or(|c| d.name == c))
        .ok_or_else(|| format!("no class in {list:?}"))?
        .clone();
    let config = |layout| InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: MAX_BLOCK,
        layout,
        all_output_buses: false,
    };
    if args.plain_layout {
        return format
            .instantiate(&descriptor, &config(None))
            .map_err(|e| e.to_string());
    }
    match format.instantiate(
        &descriptor,
        &config(Some(BusLayout::stereo_effect_with_sidechain())),
    ) {
        Ok(instance) => Ok(instance),
        Err(e) => {
            println!("sidechain layout refused ({e}); default layout");
            format
                .instantiate(&descriptor, &config(None))
                .map_err(|e| e.to_string())
        }
    }
}

fn param(controller: &dyn PluginController, name: &str) -> Result<ParamId, String> {
    controller
        .params()
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .map(|p| p.id)
        .ok_or_else(|| format!("no parameter named {name:?}"))
}

/// `n:<x>` is a normalized value; anything else is parsed by the plug-in.
fn value(controller: &dyn PluginController, id: ParamId, text: &str) -> Result<f64, String> {
    if let Some(n) = text.strip_prefix("n:") {
        return n.parse().map_err(|_| format!("bad normalized value {n}"));
    }
    controller
        .parse_param(id, text)
        .ok_or_else(|| format!("the plug-in does not parse {text:?} for {id:?}"))
}

fn tempo() -> TempoMap {
    TempoMap::constant(RATE, 120.0, TimeSignature::COMMON)
}

fn sine_clip(freq: f64, level: f32) -> AudioClipDesc {
    let len = 2 * FRAMES as usize;
    let mut buf = AudioBuffer::new(2, len);
    for ch in 0..2 {
        for (i, s) in buf.channel_mut(ch).iter_mut().enumerate() {
            *s = level * (std::f64::consts::TAU * freq * i as f64 / RATE).sin() as f32;
        }
    }
    AudioClipDesc {
        params: AudioClipParams {
            start_beat: 0.0,
            length_beats: tempo().samples_to_beats(2 * FRAMES),
            ..AudioClipParams::default()
        },
        source: Arc::new(MemoryClipSource::new(Arc::new(buf), RATE)),
    }
}

fn constant(v: f64) -> AutomationLane {
    AutomationLane::from_points([AutomationPoint::new(0.0, v as f32)])
}

struct Silence;

impl Processor for Silence {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }
}

/// One offline render of the main sine through the plug-in; returns the left channel.
fn render(
    instance: &mut PluginInstance,
    lanes: &[ParamLaneDesc],
    keyed: bool,
    block: u32,
) -> Result<Vec<f32>, String> {
    let handle = InsertInstance::new(std::mem::replace(
        &mut instance.processor,
        Box::new(Silence),
    ));
    let mut slot = InsertDesc::with_instance(
        InsertId(1),
        handle.clone(),
        instance.controller.descriptor().layout.clone(),
    );
    slot.param_lanes.extend(lanes.iter().cloned());
    let mut desc = SessionDesc::with_master();
    let mut main = TrackDesc::new(MAIN, TrackKind::Audio, "Main");
    main.audio_clips.push(sine_clip(1000.0, 0.1));
    main.inserts.push(slot);
    desc.tracks.push(main);
    desc.routes.push(RouteDesc::audio(MAIN, TrackId(0)));
    if keyed {
        let mut key = TrackDesc::new(KEY, TrackKind::Audio, "Key");
        key.audio_clips.push(sine_clip(100.0, 1.0));
        desc.tracks.push(key);
        desc.routes.push(RouteDesc {
            kind: RouteKind::Sidechain,
            ..RouteDesc::audio(KEY, MAIN)
        });
    }
    let config = PlanConfig {
        sample_rate: RATE,
        max_block_frames: MAX_BLOCK,
        mode: ProcessMode::Offline,
    };
    let plan = SessionCompiler::new()
        .compile(&desc, &tempo(), &config)
        .map_err(|e| format!("compile: {e:?}"))?;
    let options = RenderOptions {
        start: 0,
        end: FRAMES,
        block_frames: block,
        ..RenderOptions::default()
    };
    let mut left = Vec::with_capacity(FRAMES as usize);
    let controller = &mut instance.controller;
    let result = render_offline(plan, &options, &RenderProgress::new(), |view| {
        left.extend_from_slice(view.channel(0));
        controller.idle();
        // Real-time pacing: as long between two blocks as they last.
        if std::env::var_os("HYP_KEYED_REALTIME").is_some() {
            std::thread::sleep(std::time::Duration::from_secs_f64(
                view.channel(0).len() as f64 / RATE,
            ));
        }
        Ok::<(), ()>(())
    });
    let mut processor = handle.take().ok_or("the render kept the processor")?;
    processor.release();
    instance.processor = processor;
    result.map_err(|e| format!("render: {e:?}"))?;
    Ok(left)
}

fn db(samples: &[f32]) -> f64 {
    let n = samples.len().max(1) as f64;
    let ms = samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / n;
    10.0 * ms.max(1e-20).log10()
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let mut instance = instantiate(&args)?;
    let controller = instance.controller.as_ref();
    let d = controller.descriptor();
    println!(
        "plug-in {} ({:?}, id {}), inputs {:?}, aux inputs {}",
        d.name,
        d.format,
        d.id,
        d.layout
            .inputs
            .iter()
            .map(|b| b.name.as_str())
            .collect::<Vec<_>>(),
        d.layout.aux_inputs().len()
    );
    if args.list {
        for p in controller.params() {
            println!(
                "param {:?}\t{}\t{}\tdefault {}\tflags {:?}",
                p.id,
                p.name,
                p.unit,
                controller.format_param(p.id, p.default_normalized),
                p.flags
            );
        }
    }
    let mut lanes = Vec::new();
    let mut edits = Vec::new();
    for (name, text) in &args.sets {
        let id = param(controller, name)?;
        let v = value(controller, id, text)?;
        println!("set {name} = {v:.4} ({})", controller.format_param(id, v));
        if args.edit {
            edits.push((name.clone(), id, v));
        } else {
            lanes.push(ParamLaneDesc {
                param: id,
                lane: constant(v),
            });
        }
    }
    for (name, id, v) in edits {
        instance
            .controller
            .set_param_value(id, v)
            .map_err(|e| format!("edit {name}: {e:?}"))?;
    }
    let controller = instance.controller.as_ref();
    let auto = match &args.auto {
        Some((name, from, to)) => {
            let id = param(controller, name)?;
            let (a, b) = (value(controller, id, from)?, value(controller, id, to)?);
            println!(
                "auto {name}: {a:.4} ({}) -> {b:.4} ({})",
                controller.format_param(id, a),
                controller.format_param(id, b)
            );
            Some(ParamLaneDesc {
                param: id,
                lane: AutomationLane::from_points([
                    AutomationPoint::new(0.0, a as f32),
                    AutomationPoint::new(2.0, b as f32),
                ]),
            })
        }
        None => None,
    };
    let tail = (FRAMES / 4) as usize;
    if args.key {
        let plain = render(&mut instance, &lanes, false, 512)?;
        let keyed = render(&mut instance, &lanes, true, 512)?;
        let (p, k) = (
            db(&plain[plain.len() - tail..]),
            db(&keyed[keyed.len() - tail..]),
        );
        println!(
            "key: no key {p:.2} dB, keyed {k:.2} dB, difference {:.2} dB",
            k - p
        );
    }
    if let Some(lane) = auto {
        let mut all = lanes.clone();
        all.push(lane);
        let a = render(&mut instance, &all, false, 512)?;
        let b = render(&mut instance, &all, false, 64)?;
        let w = (RATE / 10.0) as usize;
        let end = (RATE as usize).min(a.len());
        let diff = a
            .iter()
            .zip(&b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0_f32, f32::max);
        println!(
            "auto: first 100 ms {:.2} dB, 100 ms before the lane end {:.2} dB, last 100 ms {:.2} dB, max |512 - 64 block| {diff:.6}",
            db(&a[..w]),
            db(&a[end - w..end]),
            db(&a[a.len() - w..])
        );
    }
    println!(
        "start refused {} blocks, process error {} blocks",
        instance.controller.start_refused_count(),
        instance.controller.process_error_count()
    );
    drop(instance);
    Ok(())
}
