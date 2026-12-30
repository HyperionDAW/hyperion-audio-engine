//! Measuring presets in worker processes, against our own instrument whose presets sound, stay
//! silent, hang, crash or open a window (`examples/hyperion_test_clap_presets.rs`). No
//! third-party plugin is ever loaded.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: fixtures are expected to load"
)]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hyperion_plugin_host::ClapFormat;
use hyperion_plugin_host::generator::child::{self, CatalogueRun};
use hyperion_plugin_host::generator::measure::{
    CHORD, Limits, MeasureStatus, Measured, Measurements, Outcome, PlayTiming, PlayedNote, Reason,
    file_of, measure_catalogue, pending, play_notes, try_failed_again,
};
use hyperion_plugin_host::generator::{HostedInstrument, Role, Sound, catalogue};
use hyperion_plugin_host::legacy::CatalogueEntry;

/// The time limits are short: the hanging and the asking preset run into them.
const LIMITS: Limits = Limits {
    load: Duration::from_secs(60),
    preset: Duration::from_secs(20),
    window: Duration::from_secs(1),
    poll: Duration::from_millis(20),
};

struct Setup {
    worker: PathBuf,
    plugin: CatalogueEntry,
    catalogue: PathBuf,
    temp: PathBuf,
    sounds: Vec<Sound>,
}

/// The instrument, catalogued by the ordinary discovery.
fn setup(test: &str) -> Setup {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("plugin-host")
        .join("measure")
        .join(test);
    let _ = std::fs::remove_dir_all(&dir);
    let temp = dir.join("temp");
    std::fs::create_dir_all(&temp).unwrap();
    let plugin = ClapFormat::new()
        .catalogue_entries(&crate::rig::examples::library("hyperion_test_clap_presets"))
        .unwrap()
        .remove(0);
    let worker = crate::rig::examples::executable("scan_worker");
    let folder = catalogue::folder(&dir);
    let run = child::discover(&worker, &plugin, &folder, &temp, false, &|| false);
    let CatalogueRun::Written(sounds) = run else {
        panic!("{run:?}");
    };
    Setup {
        worker,
        catalogue: folder.join(catalogue::discovery_file_name(&plugin)),
        plugin,
        temp,
        sounds,
    }
}

impl Setup {
    /// Leaves only the named presets in the catalogue.
    fn keep(&mut self, names: &[&str]) {
        self.sounds.retain(|s| names.contains(&s.name.as_str()));
        assert_eq!(self.sounds.len(), names.len());
        catalogue::write(&self.catalogue, &self.sounds, Some(&self.plugin)).unwrap();
    }

    fn results(&self) -> Measurements {
        Measurements::read(&self.catalogue, &self.plugin).expect("measurements")
    }
}

fn outcome<'a>(results: &'a Measurements, sounds: &[Sound], name: &str) -> &'a Outcome {
    let sound = sounds.iter().find(|s| s.name == name).expect(name);
    &results.of(sound).expect(name).outcome
}

fn heard<'a>(results: &'a Measurements, sounds: &[Sound], name: &str) -> &'a Measured {
    match outcome(results, sounds, name) {
        Outcome::Measured(measured) => measured,
        other => panic!("{name}: {other:?}"),
    }
}

fn files(folder: &Path) -> usize {
    std::fs::read_dir(folder).unwrap().count()
}

#[test]
fn good_silent_hanging_crashing_and_asking_presets_are_told_apart() {
    let setup = setup("kinds");
    let names: Vec<&str> = setup.sounds.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names.len(), 6, "{names:?}");
    assert_eq!(pending(&setup.catalogue), 7, "and the plug-in as it opens");
    let before = std::fs::read(&setup.catalogue).unwrap();

    let steps = RefCell::new(Vec::new());
    let run = measure_catalogue(
        &setup.worker,
        &setup.catalogue,
        &setup.temp,
        &LIMITS,
        &|| false,
        &|done, total| steps.borrow_mut().push((done, total)),
    );
    let results = setup.results();
    assert_eq!(run.status, MeasureStatus::Done, "{results:?}");
    assert_eq!((run.measured, run.not_measurable), (4, 4), "{results:?}");
    let steps = steps.borrow();
    assert_eq!(
        (steps[0], steps.last()),
        ((0, 7), Some(&(8, 8))),
        "{steps:?}"
    );
    assert!(steps.windows(2).all(|w| w[0].0 <= w[1].0), "{steps:?}");

    // The plug-in as it opens first; the preset whose name tells nothing was found by asking the
    // plug-in, and the kit was left out.
    let order: Vec<&str> = results.entries.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(order[0], setup.plugin.name, "{order:?}");
    assert!(!order.contains(&"Rock Kit"), "{order:?}");
    assert_eq!(results.programs, Some(vec![(6, "Zeta Nine".to_owned())]));
    let nameless = results.entries.iter().find(|m| m.name == "Zeta Nine");
    let nameless = nameless.expect("found by the plug-in's list");
    assert_eq!((nameless.program, nameless.role), (6, None));
    let start = results.default_state().expect("measured");
    assert_eq!((start.program, start.role), (0, None));
    assert_eq!(
        start.measured(),
        nameless.measured(),
        "both are the same sine"
    );

    let failed = |name: &str| match outcome(&results, &setup.sounds, name) {
        Outcome::NotMeasurable(reason) => *reason,
        Outcome::Measured(measured) => panic!("{name}: {measured:?}"),
    };
    assert_eq!(failed("Silent Pad"), Reason::Silent);
    assert_eq!(failed("Hanging Bass"), Reason::TimedOut);
    assert_eq!(failed("Broken Keys"), Reason::Crashed);
    let asking = if cfg!(windows) {
        Reason::WindowOpened
    } else {
        Reason::TimedOut
    };
    assert_eq!(failed("Asking Pad"), asking);

    // A held sine in the middle.
    let lead = heard(&results, &setup.sounds, "Good Lead");
    let keys: Vec<u8> = lead.notes.iter().map(|n| n.0).collect();
    assert_eq!(keys, [60, 72, 84, 48]);
    for (key, note) in &lead.notes {
        let note = note.unwrap();
        // 0.5 at velocity 90.
        assert!((note.loud + 12.0).abs() < 0.5, "{key}: {note:?}");
        assert!(note.rise < 0.05 && note.fall < 0.5, "held, {key}: {note:?}");
        assert!(note.off.abs() < 10.0 && note.noise < 0.1, "{key}: {note:?}");
        assert!(
            note.bright.abs() < 0.2 && note.strokes == 0,
            "{key}: {note:?}"
        );
        assert!(note.width < -30.0 && note.ring < 0.4, "{key}: {note:?}");
    }
    let (first, soft) = (lead.notes[0].1.unwrap(), lead.soft.unwrap());
    assert!((first.loud - soft.loud - 6.0).abs() < 0.2, "{soft:?}");
    assert!(lead.notes[3].1.unwrap().low > 0.9 && first.low < 0.1);
    // One voice: only the last key of the chord is heard.
    assert!(lead.chord.unwrap() < 0.1, "{:?} of {CHORD:?}", lead.chord);
    // A short one with opposite channels.
    let short = heard(&results, &setup.sounds, "Short Bass");
    let keys: Vec<u8> = short.notes.iter().map(|n| n.0).collect();
    assert_eq!(keys, [36, 48, 28]);
    for note in short.notes.iter().filter_map(|n| n.1).chain(short.soft) {
        assert!(note.width > 20.0 && note.fall > 24.0, "{note:?}");
    }
    assert_eq!(short.chord, None);

    assert_eq!(
        std::fs::read(&setup.catalogue).unwrap(),
        before,
        "the catalogue itself is not touched"
    );
    assert_eq!(files(&setup.temp), 0, "the worker's files are removed");

    // Everything has a result: nothing runs again.
    let again = measure_catalogue(
        Path::new("no such worker"),
        &setup.catalogue,
        &setup.temp,
        &LIMITS,
        &|| false,
        &|_, _| {},
    );
    assert_eq!(again.status, MeasureStatus::UpToDate);
}

#[test]
fn a_stopped_measurement_goes_on_and_an_update_is_measured_again() {
    let mut setup = setup("stop");
    setup.keep(&["Good Lead", "Hanging Bass", "Short Bass"]);

    // Playback starts while the third preset, after the plug-in as it opens, hangs.
    let done = Cell::new(0);
    let run = measure_catalogue(
        &setup.worker,
        &setup.catalogue,
        &setup.temp,
        &LIMITS,
        &|| done.get() >= 2,
        &|count, _| done.set(count),
    );
    assert_eq!(run.status, MeasureStatus::Stopped);
    assert_eq!((run.measured, run.not_measurable), (2, 0));
    assert_eq!(setup.results().entries.len(), 2);
    assert_eq!(
        pending(&setup.catalogue),
        3,
        "not marked, only not done; the nameless one is known now"
    );

    // The rest later; the hanging preset is out of the catalogue by then.
    setup.keep(&["Good Lead", "Short Bass"]);
    let first = setup.results().entries;
    let measure = |setup: &Setup| {
        measure_catalogue(
            &setup.worker,
            &setup.catalogue,
            &setup.temp,
            &LIMITS,
            &|| false,
            &|_, _| {},
        )
    };
    let run = measure(&setup);
    assert_eq!((run.status, run.measured), (MeasureStatus::Done, 2));
    let results = setup.results();
    assert_eq!(results.entries.len(), 4);
    assert_eq!(results.entries[..2], first, "kept from before");

    // An update of the plug-in: the catalogue is made again, the old results do not count.
    setup.plugin.file_time_ms += 1;
    for sound in &mut setup.sounds {
        sound.plugin.file_time_ms += 1;
    }
    setup.keep(&["Good Lead", "Short Bass"]);
    assert_eq!(pending(&setup.catalogue), 3);
    let run = measure(&setup);
    assert_eq!((run.status, run.measured), (MeasureStatus::Done, 4));

    // A plug-in that no longer loads is given up; no preset is blamed for it.
    let mut gone = setup;
    let place = gone.plugin.location.clone();
    let move_to = |gone: &mut Setup, location: String| {
        gone.plugin.location = location;
        for sound in &mut gone.sounds {
            sound.plugin = gone.plugin.clone();
        }
        gone.catalogue = gone
            .catalogue
            .with_file_name(catalogue::discovery_file_name(&gone.plugin));
        gone.keep(&["Good Lead", "Short Bass"]);
    };
    let missing = gone.temp.join("missing.clap").display().to_string();
    move_to(&mut gone, missing);
    assert_eq!(pending(&gone.catalogue), 3);
    let run = measure(&gone);
    assert_eq!((run.status, run.not_measurable), (MeasureStatus::Done, 0));
    let results = gone.results();
    assert_eq!(results.entries, []);
    assert_eq!(results.gave_up, Some(Reason::LoadFailed));
    assert!(file_of(&gone.catalogue).is_file());
    assert_eq!(pending(&gone.catalogue), 0, "not tried at every start");
    try_failed_again(&gone.catalogue);
    assert_eq!(pending(&gone.catalogue), 3, "but at the next scan");

    // The same for a single preset that failed.
    move_to(&mut gone, place);
    let mut results = gone.results();
    assert_eq!((results.entries.len(), pending(&gone.catalogue)), (4, 0));
    results.entries[1].outcome = Outcome::NotMeasurable(Reason::Silent);
    results.write(&gone.catalogue).unwrap();
    assert_eq!(pending(&gone.catalogue), 0);
    try_failed_again(&gone.catalogue);
    assert_eq!(pending(&gone.catalogue), 1);
}

/// An instrument without a listed preset is measured as it opens, and a tool gets the audio of
/// its own notes.
#[test]
fn an_empty_catalogue_still_gives_the_plug_in_as_it_opens() {
    let mut setup = setup("empty");
    let lead = setup.sounds.iter().find(|s| s.name == "Good Lead").cloned();
    setup.keep(&[]);
    assert_eq!(pending(&setup.catalogue), 1);
    let run = measure_catalogue(
        &setup.worker,
        &setup.catalogue,
        &setup.temp,
        &LIMITS,
        &|| false,
        &|_, _| {},
    );
    assert_eq!((run.status, run.measured), (MeasureStatus::Done, 2));
    let results = setup.results();
    assert!(
        results
            .default_state()
            .is_some_and(|m| m.measured().is_some())
    );

    // A single saved sound is no plug-in: only it is measured.
    let mut saved = lead.unwrap();
    saved.role = Role::Bass;
    let file = setup.catalogue.with_file_name("saved-1.xml");
    catalogue::write(&file, std::slice::from_ref(&saved), None).unwrap();
    assert_eq!(pending(&file), 1);

    // In this process the preset list comes from a background thread; the next instance has it.
    let mut first = HostedInstrument::open(&setup.plugin, 44_100.0, 512).unwrap();
    let programs = crate::rig::programs_when_ready(first.instance_mut().controller.as_mut());
    assert_eq!(programs.len(), 8, "{programs:?}");
    drop(first);
    let mut instrument = HostedInstrument::open(&setup.plugin, 44_100.0, 512).unwrap();
    let note = PlayedNote {
        start: 1_000,
        length: 10_000,
        key: 69,
        velocity: 1.0,
    };
    let timing = PlayTiming::default();
    let [left, right] = play_notes(&mut instrument, &saved, &[note], 22_050, &timing).unwrap();
    assert_eq!((left.len(), &left), (22_050, &right));
    let highest = |part: &[f32]| part.iter().fold(0.0f32, |h, s| h.max(s.abs()));
    assert!(highest(&left[..800]) < 1e-6);
    assert!((highest(&left[2_000..10_000]) - 0.5).abs() < 0.01);
    assert!(highest(&left[20_000..]) < 0.05, "released");
}

/// A trial with the instruments of this computer: lists the presets of the instruments named in
/// `HYPERION_QA_INSTRUMENTS` (module paths, `;` between them), measures the first
/// `HYPERION_QA_PRESETS` (12) of each, the plug-in as it opens among them, and prints the time
/// per preset. The catalogues go to the test folder, never to the user's profile.
#[test]
#[ignore = "loads third-party plug-ins installed on this machine (hidden test desktop only)"]
fn qa_installed_instruments_are_measured() {
    let list = std::env::var("HYPERION_QA_INSTRUMENTS").expect("HYPERION_QA_INSTRUMENTS");
    let most: usize = std::env::var("HYPERION_QA_PRESETS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(12);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("plugin-host")
        .join("measure")
        .join("installed");
    let _ = std::fs::remove_dir_all(&dir);
    let temp = dir.join("temp");
    std::fs::create_dir_all(&temp).unwrap();
    let folder = catalogue::folder(&dir);
    let worker = crate::rig::examples::executable("scan_worker");
    let mut measured = 0;
    for path in list.split(';').map(Path::new) {
        let clap = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("clap"));
        let entries = if clap {
            ClapFormat::new().catalogue_entries(path)
        } else {
            hyperion_plugin_host::Vst3Format::new().catalogue_entries(path)
        };
        let Some(plugin) = entries
            .unwrap_or_default()
            .into_iter()
            .find(|e| e.instrument)
        else {
            println!("{}: no instrument", path.display());
            continue;
        };
        let t = Instant::now();
        let run = child::discover(&worker, &plugin, &folder, &temp, false, &|| false);
        let found = run.sounds().len();
        println!(
            "{} {}: {found} presets listed in {:.1} s",
            plugin.name,
            plugin.version,
            t.elapsed().as_secs_f64()
        );
        let file = folder.join(catalogue::discovery_file_name(&plugin));
        let sounds: Vec<Sound> = run.sounds().iter().take(most).cloned().collect();
        catalogue::write(&file, &sounds, Some(&plugin)).unwrap();
        let t = Instant::now();
        let done = Cell::new(0);
        let run = measure_catalogue(
            &worker,
            &file,
            &temp,
            &Limits::default(),
            &|| done.get() >= most,
            &|count, _| done.set(count),
        );
        let wall = t.elapsed().as_secs_f64();
        println!("  {run:?} in {wall:.1} s");
        let Some(results) = Measurements::read(&file, &plugin) else {
            continue;
        };
        let count = results.entries.len().max(1) as f64;
        let own: u64 = results.entries.iter().map(|m| u64::from(m.time_ms)).sum();
        println!(
            "  per preset {:.2} s with loading the plug-in, {:.2} s without",
            wall / count,
            own as f64 / 1000.0 / count
        );
        for m in &results.entries {
            match &m.outcome {
                Outcome::Measured(measured) => {
                    let heard: Vec<String> = (measured.notes.iter())
                        .map(|(key, note)| match note {
                            Some(n) => format!("{key}: {:.0} dB, rise {:.2}", n.loud, n.rise),
                            None => format!("{key}: -"),
                        })
                        .collect();
                    let role = m.role.map_or("no role", Role::as_str);
                    println!(
                        "  {} ({role}) | {} ms | {} | chord {:?}",
                        m.name,
                        m.time_ms,
                        heard.join("; "),
                        measured.chord
                    );
                }
                Outcome::NotMeasurable(reason) => {
                    println!("  {} | {} ms | {}", m.name, m.time_ms, reason.as_str());
                }
            }
        }
        measured += usize::from(run.measured > 0);
    }
    assert!(measured >= 3, "{measured} instruments were measured");
}

/// The same for catalogues that exist: `HYPERION_QA_CATALOGUES` is a copy of a plug-in database
/// folder (never the user's own), `HYPERION_QA_FILES` the catalogue files in it to measure, `;`
/// between them. The results stay next to the copy; a second run goes on where the first ended.
#[test]
#[ignore = "loads third-party plug-ins installed on this machine (hidden test desktop only)"]
fn qa_copied_catalogues_are_measured() {
    let copy = std::env::var("HYPERION_QA_CATALOGUES").expect("HYPERION_QA_CATALOGUES");
    let files = std::env::var("HYPERION_QA_FILES").expect("HYPERION_QA_FILES");
    let folder = catalogue::folder(Path::new(&copy));
    let temp = Path::new(&copy).join("temp");
    std::fs::create_dir_all(&temp).unwrap();
    let worker = crate::rig::examples::executable("scan_worker");
    let mut failed = Vec::new();
    for name in files.split(';') {
        let file = folder.join(name);
        let sounds = catalogue::read(&file);
        let Some(plugin) = sounds.first().map(|s| s.plugin.clone()) else {
            println!("{name}: no sounds");
            continue;
        };
        let t = Instant::now();
        let run = measure_catalogue(
            &worker,
            &file,
            &temp,
            &Limits::default(),
            &|| false,
            &|_, _| {},
        );
        let seconds = t.elapsed().as_secs_f64();
        if run.status == MeasureStatus::Failed {
            failed.push(name);
        }
        let Some(results) = Measurements::read(&file, &plugin) else {
            println!(
                "{} | {} sounds | no results | {run:?}",
                plugin.name,
                sounds.len()
            );
            continue;
        };
        let mut reasons = std::collections::BTreeMap::new();
        for entry in &results.entries {
            if let Outcome::NotMeasurable(reason) = entry.outcome {
                *reasons.entry(reason.as_str()).or_insert(0) += 1;
            }
        }
        let measured = results.entries.iter().filter(|m| m.measured().is_some());
        println!(
            "{} | {} sounds | {} measured | not measurable {reasons:?} | gave up {:?} | {seconds:.0} s | {name}",
            plugin.name,
            sounds.len(),
            measured.count(),
            results.gave_up.map(Reason::as_str),
        );
    }
    assert!(failed.is_empty(), "{failed:?}");
}
