//! ARA 2 probe: reads the ARA factory of one installed plug-in and runs a document controller
//! through create, store, rename, store, restore, a small model graph, a VST3 instance
//! bound with every role and destroy. Run it in its own process: plug-in code runs here,
//! and a crash ends only this probe.
//!
//! `cargo run -p hyperion-plugin-host --example ara_probe -- <module.vst3|module.clap> [clap id]`

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command-line probe reports on the console"
)]

use std::path::PathBuf;

use std::sync::Arc;

use hyperion_plugin_host::ara::{
    AraAudioModification, AraAudioSource, AraAudioSourceInfo, AraDocument, AraDocumentError,
    AraMusicalContext, AraPlaybackRegion, AraRegionSequence, AraRenderer, AraRoles, transformation,
};
use hyperion_plugin_host::{ClapFormat, InstantiateConfig, PluginError, PluginFormat, Vst3Format};

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next().map(PathBuf::from) else {
        eprintln!("usage: ara_probe <module.vst3|module.clap> [clap plugin id]");
        std::process::exit(2);
    };
    let clap_id = args.next();
    let is_clap = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("clap"));
    println!("module: {}", path.display());
    let vst3 = Vst3Format::new();

    let doc: Result<Option<AraDocument>, PluginError> = if is_clap {
        let format = ClapFormat::new();
        match format.ara_factories(&path) {
            Ok(list) => {
                for f in &list {
                    println!(
                        "factory: plugin {:?} -> {:?}",
                        f.plugin_id,
                        f.factory.as_ref().map(|i| &i.factory_id)
                    );
                }
            }
            Err(e) => println!("factories: error {e}"),
        }
        format.ara_document(&path, clap_id.as_deref(), "HyperION ARA probe")
    } else {
        let format = &vst3;
        match format.ara_factory(&path) {
            Ok(Some(i)) => println!(
                "factory: {} | {} {} | generations {}..{} | archive {} | content {:?} | transforms {:#x} | chunks {}",
                i.factory_id,
                i.plug_in_name,
                i.version,
                i.lowest_generation.raw(),
                i.highest_generation.raw(),
                i.document_archive_id,
                i.analyzeable_content,
                i.playback_transforms.0,
                i.supports_audio_file_chunks
            ),
            Ok(None) => println!("factory: none"),
            Err(e) => println!("factory: error {e}"),
        }
        format.ara_document(&path, "HyperION ARA probe")
    };

    let mut doc = match doc {
        Ok(Some(d)) => d,
        Ok(None) => {
            println!("document: no ARA factory");
            return;
        }
        Err(e) => {
            println!("document: error {e}");
            std::process::exit(1);
        }
    };
    println!("document: created");
    let step = |what: &str, r: Result<String, AraDocumentError>| match r {
        Ok(s) => println!("{what}: ok {s}"),
        Err(e) => println!("{what}: error {e}"),
    };
    let first = doc.store();
    step(
        "store",
        first
            .as_ref()
            .map(|a| format!("{} bytes, archive {}", a.data.len(), a.archive_id))
            .map_err(Clone::clone),
    );
    step(
        "rename",
        doc.rename("HyperION ARA probe 2").map(|()| String::new()),
    );
    step(
        "store again",
        doc.store().map(|a| format!("{} bytes", a.data.len())),
    );
    if let Ok(a) = &first {
        step("restore", doc.restore(a).map(|()| String::new()));
    }
    step(
        "notify model updates",
        doc.notify_model_updates().map(|()| String::new()),
    );
    step("model graph", model_graph(&mut doc));
    if !is_clap {
        match bind(&vst3, &path, &mut doc) {
            Ok(s) => println!("instance binding: ok {s}"),
            Err(e) => println!("instance binding: error {e}"),
        }
    }
    let events = doc.take_events();
    println!("host events: {}", events.len());
    for e in events.iter().take(24) {
        println!("  {e:?}");
    }
    drop(doc);
    println!("document: destroyed");
}

/// One second of a 440 Hz sine, stereo, at 48 kHz.
struct Sine;

impl AraAudioSource for Sine {
    fn channels(&self) -> usize {
        2
    }
    fn read(&self, position: i64, out: &mut [&mut [f32]]) -> bool {
        let len = out.first().map_or(0, |c| c.len());
        if position < 0 || position + len as i64 > 48_000 {
            return false;
        }
        for ch in out.iter_mut() {
            for (i, s) in ch.iter_mut().enumerate() {
                let t = (position + i as i64) as f32 / 48_000.0;
                *s = 0.5 * (std::f32::consts::TAU * 440.0 * t).sin();
            }
        }
        true
    }
}

/// Builds context, sequence, source, modification and region, turns sample access on, stores,
/// then removes region and modification (the drop tears down the rest).
fn model_graph(doc: &mut AraDocument) -> Result<String, AraDocumentError> {
    doc.begin_editing()?;
    let ctx = doc.create_musical_context(&AraMusicalContext {
        name: "Probe song".into(),
        ..AraMusicalContext::default()
    })?;
    let seq = doc.create_region_sequence(&AraRegionSequence {
        name: "Probe track".into(),
        order_index: 0,
        musical_context: ctx,
        color: None,
    })?;
    let src = doc.create_audio_source(
        &AraAudioSourceInfo {
            name: Some("sine".into()),
            persistent_id: "hyperion-probe-src-1".into(),
            sample_count: 48_000,
            sample_rate: 48_000.0,
            channel_count: 2,
            merits_64_bit_samples: false,
        },
        Arc::new(Sine),
    )?;
    let modification = doc.create_audio_modification(
        src,
        &AraAudioModification {
            name: Some("sine edit".into()),
            persistent_id: "hyperion-probe-mod-1".into(),
        },
    )?;
    let region = doc.create_playback_region(
        modification,
        &AraPlaybackRegion {
            transformation_flags: transformation::NO_CHANGES,
            start_in_modification: 0.0,
            duration_in_modification: 1.0,
            start_in_playback: 0.0,
            duration_in_playback: 1.0,
            region_sequence: seq,
            name: Some("sine clip".into()),
            color: None,
        },
    )?;
    doc.end_editing()?;
    doc.enable_audio_source_samples_access(src, true)?;
    let stored = doc.store()?.data.len();
    doc.begin_editing()?;
    doc.enable_audio_source_samples_access(src, false)?;
    doc.destroy_object(region)?;
    doc.destroy_object(modification)?;
    doc.end_editing()?;
    Ok(format!(
        "5 objects created, sample access on/off, store {stored} bytes, {} left for teardown",
        doc.object_count()
    ))
}

/// Binds the module's first audio class with every role, renders a region in both renderers,
/// sends a selection, then takes everything back (the instance goes before the document).
fn bind(
    format: &Vst3Format,
    path: &std::path::Path,
    doc: &mut AraDocument,
) -> Result<String, Box<dyn std::error::Error>> {
    let descriptor = format
        .scan(path)?
        .into_iter()
        .next()
        .ok_or("no audio class")?;
    let config = InstantiateConfig {
        sample_rate: 48_000.0,
        max_block_frames: 512,
        layout: None,
        all_output_buses: false,
    };
    let (instance, binding) = format.instantiate_ara(&descriptor, &config, doc, AraRoles::ALL)?;
    doc.begin_editing()?;
    let ctx = doc.create_musical_context(&AraMusicalContext {
        name: "Bind song".into(),
        ..AraMusicalContext::default()
    })?;
    let seq = doc.create_region_sequence(&AraRegionSequence {
        name: "Bind track".into(),
        order_index: 0,
        musical_context: ctx,
        color: None,
    })?;
    let src = doc.create_audio_source(
        &AraAudioSourceInfo {
            name: Some("sine".into()),
            persistent_id: "hyperion-probe-src-2".into(),
            sample_count: 48_000,
            sample_rate: 48_000.0,
            channel_count: 2,
            merits_64_bit_samples: false,
        },
        Arc::new(Sine),
    )?;
    let modification = doc.create_audio_modification(
        src,
        &AraAudioModification {
            name: None,
            persistent_id: "hyperion-probe-mod-2".into(),
        },
    )?;
    let region = doc.create_playback_region(
        modification,
        &AraPlaybackRegion {
            transformation_flags: transformation::NO_CHANGES,
            start_in_modification: 0.0,
            duration_in_modification: 1.0,
            start_in_playback: 0.0,
            duration_in_playback: 1.0,
            region_sequence: seq,
            name: Some("bound clip".into()),
            color: None,
        },
    )?;
    doc.end_editing()?;
    doc.add_to_renderer(binding, AraRenderer::Playback, region)?;
    doc.add_to_renderer(binding, AraRenderer::Editor, region)?;
    doc.add_to_renderer(binding, AraRenderer::Editor, seq)?;
    doc.notify_selection(binding, &[region], &[seq], Some((0.0, 1.0)))?;
    doc.notify_hidden_sequences(binding, &[])?;
    doc.remove_from_renderer(binding, AraRenderer::Playback, region)?;
    doc.remove_from_renderer(binding, AraRenderer::Editor, region)?;
    doc.remove_from_renderer(binding, AraRenderer::Editor, seq)?;
    let name = descriptor.name.clone();
    drop(instance);
    let gone = doc.unbind(binding)?;
    doc.begin_editing()?;
    doc.destroy_object(region)?;
    doc.destroy_object(modification)?;
    doc.end_editing()?;
    Ok(format!(
        "{name} bound with all roles, region in both renderers, selection sent, unbound (object gone: {gone})"
    ))
}
