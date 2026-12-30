//! Generator sounds against our own fixtures: the CLAP Inspector instrument (renders each
//! note-on as an impulse of its velocity) in this process and through the worker process
//! (`examples/scan_worker`, the same entry points as `hyperion-plugin-scanner`). No third-party
//! plugin is ever loaded.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: fixtures are expected to load"
)]

use std::path::PathBuf;
use std::time::Duration;

use hyperion_plugin_host::ClapFormat;
use hyperion_plugin_host::generator::child::{self, CatalogueRun};
use hyperion_plugin_host::generator::render::{self, SoundInstrument};
use hyperion_plugin_host::generator::{HostedInstrument, Role, Sound, catalogue};
use hyperion_plugin_host::legacy::CatalogueEntry;

const INSPECTOR: &str = "HyperION Test CLAP Inspector";

fn module() -> PathBuf {
    crate::rig::examples::library("hyperion_test_clap")
}

fn worker() -> PathBuf {
    crate::rig::examples::executable("scan_worker")
}

fn scratch(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("plugin-host")
        .join("generator")
        .join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn inspector() -> CatalogueEntry {
    ClapFormat::new()
        .catalogue_entries(&module())
        .unwrap()
        .into_iter()
        .find(|d| d.name == INSPECTOR)
        .expect("inspector entry")
}

/// The instrument as a user picks it: its default state, named like the plug-in.
fn raw_sound(plugin: &CatalogueEntry) -> Sound {
    let mut sound = Sound::new(plugin.clone(), plugin.name.clone(), Role::Lead);
    sound.program = 0;
    sound
}

#[test]
fn a_hosted_instrument_is_probed_in_process() {
    let plugin = inspector();
    let mut instrument = HostedInstrument::open(&plugin, render::SAMPLE_RATE, 512).unwrap();
    assert!(instrument.accepts_notes());
    assert_eq!(instrument.output_channels(), 2);
    let report = render::probe(&mut instrument, &raw_sound(&plugin), Duration::ZERO);
    assert!(report.audible, "{report:?}");
    assert_eq!(report.last_note, 36);
    let (_, peak) = report.note_peaks[0];
    assert!(
        (peak - 110.0 / 127.0).abs() < 1e-4,
        "the note-on velocity: {peak}"
    );
    // A one-sample impulse is not a drum hit (legacy rule: the sound must last).
    assert!(render::render_drum(&mut instrument, &raw_sound(&plugin), Duration::ZERO).is_none());
    assert!(render::capture_state(&mut instrument).is_some());
}

#[test]
fn the_worker_process_discovers_verifies_and_captures() {
    let dir = scratch("worker");
    let folder = catalogue::folder(&dir);
    let temp = dir.join("temp");
    std::fs::create_dir_all(&temp).unwrap();
    let plugin = inspector();
    let worker = worker();
    let never = || false;

    // Discovery: its only preset has no role, so the catalogue is empty but names the plugin
    // and is not scanned again.
    // The watched run reports from the start, so a slow plug-in never sits at 0 % silently.
    let steps = std::sync::Mutex::new(Vec::new());
    let run = child::discover_watched(&worker, &plugin, &folder, &temp, false, &never, &|p| {
        steps.lock().unwrap().push(*p);
    });
    assert_eq!(run, CatalogueRun::Written(Vec::new()));
    let steps = steps.into_inner().unwrap();
    assert_eq!(
        steps[0].stage, None,
        "reported before the worker said anything"
    );
    assert_eq!(steps[0].elapsed, Duration::ZERO);
    assert!(steps[0].label().starts_with("starting the sound worker"));
    assert!(steps.windows(2).all(|w| w[0].elapsed <= w[1].elapsed));
    let file = folder.join(catalogue::discovery_file_name(&plugin));
    assert!(catalogue::matches_plugin(&file, &plugin));
    assert_eq!(
        child::discover(&worker, &plugin, &folder, &temp, false, &never),
        CatalogueRun::UpToDate(Vec::new())
    );
    assert_eq!(
        std::fs::read_dir(&temp).unwrap().count(),
        0,
        "input files are removed"
    );

    // Verification in the worker: audible, with the state after playing; then cached.
    let mut sound = raw_sound(&plugin);
    let first = child::verify_in_child(&worker, &mut sound, &folder, &never);
    assert!(first.audible && !first.cached, "{first:?}");
    assert!(!sound.state.is_empty(), "the played state comes back");
    let mut again = raw_sound(&plugin);
    let second = child::verify_in_child(&worker, &mut again, &folder, &never);
    assert!(second.audible && second.cached, "{second:?}");
    assert_eq!(again.state, sound.state);

    // A missing plugin fails in the worker and is remembered as silent.
    let mut gone = raw_sound(&plugin);
    gone.plugin.location = dir.join("missing.clap").display().to_string();
    let missing = child::verify_in_child(&worker, &mut gone, &folder, &never);
    assert!(!missing.audible);
    assert_eq!(missing.failure, "worker-exit-44");

    // Capture of a saved state as a pad.
    let mut pad = Sound::new(plugin.clone(), "My Pad", Role::Pad);
    pad.state.clone_from(&sound.state);
    let CatalogueRun::Written(saved) = child::capture(&worker, &pad, &folder, &temp, &never) else {
        panic!("capture failed");
    };
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].name, "My Pad");
    assert_eq!(saved[0].state, sound.state);

    // A cancelled run kills the worker and records nothing.
    let mut cancelled = raw_sound(&plugin);
    cancelled.note = 50;
    let result = child::verify_in_child(&worker, &mut cancelled, &folder, &|| true);
    assert!(result.cancelled && !result.audible);
}
