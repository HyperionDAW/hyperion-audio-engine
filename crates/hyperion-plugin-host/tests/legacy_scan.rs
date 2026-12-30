//! Isolated scanning, the legacy plugin catalogue and legacy data round trips, against our own
//! fixture plugins (`examples/hyperion_test_vst3*`) and scan worker (`examples/scan_worker`).
//! No third-party plugin is ever loaded.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code: exact expected values"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hyperion_core::ParamId;
use hyperion_plugin_host::legacy::known_plugins::backup_path;
use hyperion_plugin_host::legacy::{
    CatalogueEntry, PluginCatalogue, PluginDatabaseStore, Vst3StateBlob,
};
use hyperion_plugin_host::scan::{EXIT_NO_PLUGIN_TYPES, IsolatedScanner, ScanOutcome, ScanStatus};
use hyperion_plugin_host::{
    InstantiateConfig, PluginError, PluginFormat, PluginFormatKind, PluginState, Vst3Format,
};

const FULL: &str = "hyperion_test_vst3";
/// Environment switch understood by the fixture factory (see `examples/hyperion_test_vst3.rs`).
const MISBEHAVE: &str = "HYPERION_TEST_VST3_SCAN";

/// Longest any test of this file may run. Generous: the scan tests wait for real watchdogs on
/// a machine that may be busy.
const TEST_DEADLINE: Duration = Duration::from_secs(300);

/// Where a test is, for the message of a missed deadline.
#[derive(Clone)]
struct Stage(Arc<std::sync::Mutex<&'static str>>);

impl Stage {
    fn set(&self, stage: &'static str) {
        *self.0.lock().unwrap() = stage;
    }
}

/// Runs a test body on its own thread and fails the test when it is not done within
/// [`TEST_DEADLINE`]: a wait that never ends is a red test with the stage it stopped at, not a
/// test binary that hangs. (The stuck thread is left behind; the process ends with the run.)
fn deadline(name: &'static str, body: impl FnOnce(&Stage) + Send + 'static) {
    let stage = Stage(Arc::new(std::sync::Mutex::new("start")));
    let at = stage.clone();
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let thread = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            body(&at);
            let _ = done.send(());
        })
        .unwrap();
    match finished.recv_timeout(TEST_DEADLINE) {
        // Finished, or panicked (the sender is dropped): the join hands the panic on.
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = thread.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!(
            "{name} still running after {TEST_DEADLINE:?}, at stage: {}",
            stage.0.lock().unwrap()
        ),
    }
}

#[path = "common/examples.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod examples;

fn fixture(name: &str) -> PathBuf {
    examples::library(name)
}

fn worker() -> PathBuf {
    examples::executable("scan_worker")
}

fn scratch(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("plugin-scan")
        .join(test);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

/// Installs the CLAP fixture library as the module `target`: a bundle directory on macOS
/// (`Contents/MacOS/<stem>` with its `Info.plist`, as CLAP plug-ins ship there), a single file
/// elsewhere.
fn install_clap(source: &Path, target: &Path) {
    if !cfg!(target_os = "macos") {
        copy_fresh(source, target);
        return;
    }
    if target.is_file() {
        // A single-file module from an earlier run.
        std::fs::remove_file(target).unwrap();
    }
    let stem = target.file_stem().unwrap().to_string_lossy().into_owned();
    let contents = target.join("Contents");
    let macos = contents.join("MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    copy_fresh(source, &macos.join(&stem));
    std::fs::write(
        contents.join("Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<plist version=\"1.0\"><dict>
             <key>CFBundleExecutable</key><string>{stem}</string>
             <key>CFBundleIdentifier</key><string>com.hyperiondaw.test.{stem}</string>
             <key>CFBundlePackageType</key><string>BNDL</string>
</dict></plist>
"
        ),
    )
    .unwrap();
}

/// Copies the full fixture into a bundle `<bundle_name>.vst3/Contents/<arch>/...`.
fn make_bundle(test: &str, bundle_name: &str) -> PathBuf {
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
    let bundle = scratch(test).join(format!("{bundle_name}.vst3"));
    let dir = bundle.join("Contents").join(arch);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join(format!("{bundle_name}{ext}"));
    copy_fresh(&fixture(FULL), &target);
    bundle
}

fn scanner(test: &str) -> IsolatedScanner {
    IsolatedScanner::new(worker()).with_temp_dir(scratch(test))
}

fn scan(scanner: &IsolatedScanner, path: &Path) -> ScanOutcome {
    scanner.scan_file(path, PluginFormatKind::Vst3, &AtomicBool::new(false))
}

fn entry<'a>(types: &'a [CatalogueEntry], name: &str) -> &'a CatalogueEntry {
    types
        .iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("{name} not in {types:?}"))
}

#[test]
fn worker_lists_every_audio_class_in_the_legacy_format() {
    deadline(
        "worker_lists_every_audio_class_in_the_legacy_format",
        |at| {
            at.set("copying the fixture");
            let bundle = make_bundle("worker_lists", "HyperionTest");
            at.set("worker scan");
            let outcome = scan(&scanner("worker_lists"), &bundle);
            at.set("checking the worker's list");
            assert_eq!(outcome.status, ScanStatus::Valid, "{outcome:?}");
            assert!(!outcome.blacklist);
            assert_eq!(outcome.exit_code, Some(0));
            assert_eq!(outcome.detail, "6 VST3 type(s) returned");

            let mut names: Vec<_> = outcome.types.iter().map(|d| d.name.as_str()).collect();
            names.sort_unstable();
            assert_eq!(
                names,
                [
                    "HyperION Test Crash",
                    "HyperION Test Gain",
                    "HyperION Test Inspector",
                    "HyperION Test Latency",
                    "HyperION Test Multi Out",
                    "HyperION Test Sidechain"
                ],
                "one entry per audio class; the separate controller class is not listed"
            );

            at.set("in-process class list");
            let (_, classes) = Vst3Format::new().classes(&bundle).unwrap();
            at.set("comparing");
            let absolute = std::path::absolute(&bundle).unwrap();
            for d in &outcome.types {
                let class = classes.iter().find(|c| c.name == d.name).unwrap();
                assert_eq!(d.class_uid, class.class_uid(), "{}", d.name);
                assert_eq!(d.older_uid, class.older_uid(), "{}", d.name);
                assert_eq!(d.format, "VST3");
                assert_eq!(d.vendor, "HyperION Test");
                assert_eq!(d.version, "1.0.0");
                assert_eq!(d.display_name, d.name);
                assert_eq!(Path::new(&d.location), absolute);
                assert!(d.file_time_ms > 0 && d.scanned_ms > 0);
                assert!(!d.shell && !d.ara);
                assert!(
                    d.slot_identifier()
                        .starts_with(&format!("VST3-{}-", d.name))
                );
            }
            let gain = entry(&outcome.types, "HyperION Test Gain");
            assert_eq!(gain.category, "Fx|Dynamics");
            assert_eq!((gain.inputs, gain.outputs), (2, 2));
            assert!(!gain.instrument);
            let inspector = entry(&outcome.types, "HyperION Test Inspector");
            assert!(inspector.instrument);
            assert_eq!((inspector.inputs, inspector.outputs), (0, 2));
            let sidechain = entry(&outcome.types, "HyperION Test Sidechain");
            assert_eq!(sidechain.inputs, 2, "only default-active buses are counted");
        },
    );
}

#[test]
fn worker_lists_every_clap_plugin_in_the_legacy_format() {
    deadline(
        "worker_lists_every_clap_plugin_in_the_legacy_format",
        |at| {
            at.set("copying the fixture");
            let module = scratch("worker_clap").join("HyperionTest.clap");
            install_clap(&fixture("hyperion_test_clap"), &module);
            at.set("worker scan");
            let outcome = scanner("worker_clap").scan_file(
                &module,
                PluginFormatKind::Clap,
                &AtomicBool::new(false),
            );
            assert_eq!(outcome.status, ScanStatus::Valid, "{outcome:?}");
            assert_eq!(outcome.detail, "6 CLAP type(s) returned");
            let gain = entry(&outcome.types, "HyperION Test CLAP Gain");
            assert_eq!(gain.format, "CLAP");
            assert!(gain.shell);
            assert_eq!(
                gain.class_uid,
                hyperion_plugin_host::clap::meta::unique_id("com.hyperiondaw.test.gain")
            );
            assert_eq!(
                Path::new(&gain.location),
                std::path::absolute(&module).unwrap()
            );
            at.set("in-process descriptions");
            let in_process = hyperion_plugin_host::ClapFormat::new()
                .catalogue_entries(&module)
                .unwrap();
            at.set("comparing");
            for d in &in_process {
                let scanned = entry(&outcome.types, &d.name);
                let mut expected = d.clone();
                expected.scanned_ms = scanned.scanned_ms;
                assert_eq!(scanned, &expected, "worker and in-process scans agree");
            }
        },
    );
}

#[test]
fn misbehaving_plugins_only_take_down_the_worker() {
    deadline("misbehaving_plugins_only_take_down_the_worker", |_at| {
        let bundle = make_bundle("misbehaving", "HyperionTest");
        let base = scanner("misbehaving");

        let crashed = scan(&base.clone().with_env(MISBEHAVE, "crash"), &bundle);
        assert_eq!(crashed.status, ScanStatus::Crashed, "{crashed:?}");
        assert!(
            crashed.blacklist,
            "an ordinary plugin that crashes is quarantined"
        );
        assert_ne!(crashed.exit_code, Some(0));

        let empty = scan(&base.clone().with_env(MISBEHAVE, "empty"), &bundle);
        assert_eq!(empty.status, ScanStatus::MissingDependency, "{empty:?}");
        assert_eq!(empty.exit_code, Some(EXIT_NO_PLUGIN_TYPES));
        assert!(!empty.blacklist);
        assert!(
            empty
                .detail
                .ends_with(": the module lists no audio plug-in type"),
            "the worker reports why: {}",
            empty.detail
        );

        // A module that lists its classes but refuses to make them (a licence or content check
        // that fails): the detail says so, not "no audio type".
        let refused = scan(
            &base.clone().with_env(MISBEHAVE, "refuse-instance"),
            &bundle,
        );
        assert_eq!(refused.status, ScanStatus::MissingDependency, "{refused:?}");
        assert!(!refused.blacklist);
        assert!(
            refused.detail.contains("could not be created"),
            "the worker names the refusal: {}",
            refused.detail
        );

        // What a module does in its exit routine comes after the answer: the answer is used
        // at once and the worker is left to the reaper.
        #[cfg(target_os = "windows")]
        {
            // A module that dies in its exit routine has answered too.
            let dying = scan(&base.clone().with_env(MISBEHAVE, "crash-exit"), &bundle);
            assert_eq!(dying.status, ScanStatus::Valid, "{dying:?}");
            assert!(!dying.types.is_empty());

            use hyperion_plugin_host::scan::TeardownReaper;
            let gone = |reaper: &TeardownReaper, within: Duration| {
                let until = std::time::Instant::now() + within;
                while reaper.lingering() > 0 && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(20));
                }
                reaper.lingering() == 0
            };

            // A slow exit routine runs to its end.
            let mark = scratch("misbehaving").join("exit.mark");
            let _ = std::fs::remove_file(&mark);
            let patient = TeardownReaper::with_limits(Duration::from_secs(60), 4);
            let slow = scan(
                &base
                    .clone()
                    .with_reaper(patient.clone())
                    .with_env(MISBEHAVE, "slow-exit")
                    .with_env("HYPERION_TEST_VST3_EXIT_MARK", &mark),
                &bundle,
            );
            assert_eq!(slow.status, ScanStatus::Valid, "{slow:?}");
            assert!(
                !mark.exists(),
                "the answer came before the exit routine ended"
            );
            assert_eq!(patient.lingering(), 1);
            assert!(gone(&patient, Duration::from_secs(30)));
            assert!(mark.exists(), "the exit routine was not cut");

            // One that never returns is ended at the limit.
            let strict = TeardownReaper::with_limits(Duration::from_millis(1500), 4);
            let stuck = scan(
                &base
                    .clone()
                    .with_reaper(strict.clone())
                    .with_env(MISBEHAVE, "hang-exit"),
                &bundle,
            );
            assert_eq!(stuck.status, ScanStatus::Valid, "{stuck:?}");
            assert!(!stuck.types.is_empty());
            assert_eq!(strict.lingering(), 1);
            assert!(gone(&strict, Duration::from_secs(30)));

            // At the cap, the next scan waits for one of them to go.
            let full = TeardownReaper::with_limits(Duration::from_secs(2), 1);
            let hanging = base
                .clone()
                .with_reaper(full.clone())
                .with_env(MISBEHAVE, "hang-exit");
            let first = scan(&hanging, &bundle);
            assert_eq!(first.status, ScanStatus::Valid, "{first:?}");
            let began = std::time::Instant::now();
            let second = scan(&hanging, &bundle);
            assert_eq!(second.status, ScanStatus::Valid, "{second:?}");
            assert!(
                began.elapsed() >= Duration::from_millis(1500),
                "{:?}",
                began.elapsed()
            );
            assert!(full.lingering() <= 1);
            full.end_all(Duration::ZERO);
            assert_eq!(full.lingering(), 0);
        }

        let quick = Duration::from_millis(1500);
        let hung = scan(
            &base
                .clone()
                .with_env(MISBEHAVE, "hang")
                .with_timeouts(quick, quick),
            &bundle,
        );
        assert_eq!(hung.status, ScanStatus::TimedOut, "{hung:?}");
        assert!(!hung.blacklist, "a slow plugin stays retryable");
        assert!(hung.duration < Duration::from_secs(20));

        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::Release);
        });
        let cancelled = base.clone().with_env(MISBEHAVE, "hang").scan_file(
            &bundle,
            PluginFormatKind::Vst3,
            &cancel,
        );
        canceller.join().unwrap();
        assert_eq!(cancelled.status, ScanStatus::Cancelled, "{cancelled:?}");
        assert!(!cancelled.blacklist);

        // Shell bundles stay retryable even when the worker dies.
        let shell = make_bundle("misbehaving", "HyperionTest Shell");
        let shell_crash = scan(&base.clone().with_env(MISBEHAVE, "crash"), &shell);
        assert_eq!(shell_crash.status, ScanStatus::Crashed);
        assert!(!shell_crash.blacklist);

        // Files that are not hostable VST3 plugins are never handed to a worker.
        let rejected = scan(&base, &fixture(FULL));
        assert_eq!(rejected.status, ScanStatus::SkippedInvalid);
        assert!(!rejected.blacklist);
        assert_eq!(rejected.exit_code, None);
    });
}

/// The watchdog follows the file: an ordinary plug-in gets the short one, a multi-plug-in
/// container (shell) the long one (45 s and 600 s by default, shortened here). Both are killed
/// when it runs out and neither is quarantined.
#[test]
fn container_bundles_get_the_long_watchdog() {
    deadline("container_bundles_get_the_long_watchdog", |_at| {
        let short = Duration::from_millis(300);
        let long = Duration::from_secs(6);
        let scanner = scanner("container-watchdog")
            .with_env(MISBEHAVE, "hang")
            .with_timeouts(short, long);

        let ordinary = scan(&scanner, &make_bundle("container-watchdog", "HyperionTest"));
        assert_eq!(ordinary.status, ScanStatus::TimedOut, "{ordinary:?}");
        assert!(!ordinary.blacklist);
        assert!(ordinary.duration >= short, "{ordinary:?}");
        assert!(
            ordinary.duration < long,
            "the short watchdog ended it: {ordinary:?}"
        );

        let shell = scan(
            &scanner,
            &make_bundle("container-watchdog", "HyperionTest Shell"),
        );
        assert_eq!(shell.status, ScanStatus::TimedOut, "{shell:?}");
        assert!(!shell.blacklist);
        assert!(
            shell.duration >= long,
            "a container is given the long watchdog: {shell:?}"
        );
    });
}

#[test]
fn catalogue_round_trip_through_the_store() {
    deadline("catalogue_round_trip_through_the_store", |_at| {
        let dir = scratch("catalogue");
        let bundle = make_bundle("catalogue", "HyperionTest");
        let outcome = scan(&scanner("catalogue"), &bundle);
        assert_eq!(outcome.status, ScanStatus::Valid, "{outcome:?}");

        let path = dir.join("PluginDatabase").join("plugin_database.xml");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(backup_path(&path));
        let mut list = PluginCatalogue::new();
        for description in outcome.types.iter().cloned() {
            list.upsert(description);
        }
        list.block(r"C:\Plugins\Broken.vst3");
        let mut store = PluginDatabaseStore::new(&path);
        assert!(store.load(|_| true).is_none());
        assert!(store.save(&list).unwrap());
        let written = std::fs::read(&path).unwrap();
        assert_eq!(written, list.to_text().as_bytes());

        // A later session loads the file and saves without changes: the file is untouched.
        let mut later = PluginDatabaseStore::new(&path);
        let loaded = later.load(|_| true).unwrap();
        assert_eq!(loaded.entries().len(), list.entries().len());
        assert_eq!(loaded.blocked(), list.blocked());
        assert!(!later.save(&loaded).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), written);

        // Entries reload with every field intact.
        for description in list.entries() {
            assert!(loaded.entries().contains(description), "{description:?}");
        }
    });
}

#[test]
fn legacy_entries_resolve_to_instantiable_classes() {
    deadline("legacy_entries_resolve_to_instantiable_classes", |_at| {
        let bundle = make_bundle("resolve", "HyperionTest");
        let outcome = scan(&scanner("resolve"), &bundle);
        assert_eq!(outcome.status, ScanStatus::Valid, "{outcome:?}");
        let format = Vst3Format::new();
        let config = InstantiateConfig {
            sample_rate: 48_000.0,
            max_block_frames: 64,
            layout: None,
            all_output_buses: false,
        };
        for entry in outcome
            .types
            .iter()
            .filter(|d| d.name != "HyperION Test Crash")
        {
            let descriptor = format.descriptor_for_legacy(entry).unwrap();
            assert_eq!(descriptor.name, entry.name);
            let instance = format.instantiate(&descriptor, &config).unwrap();
            assert_eq!(instance.controller.descriptor().name, entry.name);
        }

        let gain = entry(&outcome.types, "HyperION Test Gain").clone();
        let mut by_deprecated = gain.clone();
        by_deprecated.class_uid = 12_345;
        assert!(format.descriptor_for_legacy(&by_deprecated).is_ok());
        let mut renamed = gain.clone();
        renamed.name = "Something Else".into();
        assert!(matches!(
            format.descriptor_for_legacy(&renamed),
            Err(PluginError::NotFound(_))
        ));
        let mut wrong_ids = gain;
        wrong_ids.class_uid = 1;
        wrong_ids.older_uid = 2;
        assert!(format.descriptor_for_legacy(&wrong_ids).is_err());
    });
}

/// A legacy VST3 state container written out by hand from the documented layout (not by our
/// encoder): gain fixture component state `[0.5, 0.0]` as little-endian `f64`, controller state
/// `"gain-ui"`.
fn legacy_gain_blob() -> Vec<u8> {
    let text = "<?xml version=\"1.0\" encoding=\"UTF-8\"?> <VST3PluginState>\
                <IComponent>16.........f+C...........</IComponent>\
                <IEditController>7.mEVZt0RcoA</IEditController></VST3PluginState>";
    let mut blob = b"VC2!".to_vec();
    blob.extend_from_slice(&u32::try_from(text.len()).unwrap().to_le_bytes());
    blob.extend_from_slice(text.as_bytes());
    blob.push(0);
    blob
}

#[test]
fn legacy_state_blob_loads_and_rewrites_byte_identically() {
    deadline(
        "legacy_state_blob_loads_and_rewrites_byte_identically",
        |_at| {
            let blob = legacy_gain_blob();
            let decoded = Vst3StateBlob::decode(&blob).unwrap();
            let mut component = 0.5f64.to_le_bytes().to_vec();
            component.extend_from_slice(&0.0f64.to_le_bytes());
            assert_eq!(decoded.component.as_deref(), Some(component.as_slice()));
            assert_eq!(decoded.controller.as_deref(), Some(b"gain-ui".as_slice()));
            assert_eq!(decoded.encode(), blob, "codec round trip");

            let format = Vst3Format::new();
            let list = format.scan(&fixture(FULL)).unwrap();
            let gain = list
                .iter()
                .find(|d| d.name == "HyperION Test Gain")
                .unwrap();
            let mut instance = format
                .instantiate(
                    gain,
                    &InstantiateConfig {
                        sample_rate: 48_000.0,
                        max_block_frames: 64,
                        layout: None,
                        all_output_buses: false,
                    },
                )
                .unwrap();
            let state = PluginState {
                format: PluginFormatKind::Vst3,
                data: blob.clone(),
            };
            instance.controller.load_state(&state).unwrap();
            assert_eq!(instance.controller.param_value(ParamId(0)), 0.5);
            let saved = instance.controller.save_state().unwrap();
            assert_eq!(saved.data, blob, "plugin round trip is byte-identical");
        },
    );
}

/// A custom folder from `custom_folders.txt` is searched, its candidates go through the
/// isolated worker, and the redacted report counts and lists them.
#[test]
fn custom_folder_scan_writes_the_report() {
    deadline("custom_folder_scan_writes_the_report", |_at| {
        use hyperion_plugin_host::legacy::custom_folders;
        use hyperion_plugin_host::scan::{self, ScanReport};

        let root = scratch("custom_folder");
        let plugins = root.join("My Plugins");
        let _ = std::fs::remove_dir_all(&plugins);
        let vendor = plugins.join("Vendor");
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::copy(fixture(FULL), vendor.join("Good.vst3")).unwrap();
        install_clap(&fixture("hyperion_test_clap"), &plugins.join("Tools.clap"));
        std::fs::write(plugins.join("Broken.vst3"), b"not a module").unwrap();

        let list = root.join(custom_folders::FILE_NAME);
        let mut folders = Vec::new();
        assert!(custom_folders::add(
            &mut folders,
            &plugins.to_string_lossy()
        ));
        custom_folders::save(&list, &folders).unwrap();
        let folders = custom_folders::load(&list).unwrap();
        let search: Vec<_> = scan::search_folders_with(&[], &folders)
            .into_iter()
            .map(|f| {
                assert!(f.custom);
                f.path
            })
            .collect();
        assert_eq!(search, std::slice::from_ref(&plugins));
        assert!(
            scan::search_folders(&folders)
                .iter()
                .any(|f| f.custom && f.path == plugins),
            "after the default folders"
        );

        let scanner = scanner("custom_folder");
        let mut report = ScanReport::with_home(Some(root.to_string_lossy().into_owned()));
        for format in [PluginFormatKind::Vst3, PluginFormatKind::Clap] {
            for candidate in scan::find_candidates(&search, format) {
                let outcome = scanner.scan_file(&candidate, format, &AtomicBool::new(false));
                report.record_outcome(&candidate.to_string_lossy(), &outcome);
            }
        }
        let status = |name: &str| {
            report
                .records()
                .iter()
                .find(|r| r.display_name == name)
                .unwrap_or_else(|| panic!("{name} not in {:?}", report.records()))
                .status
        };
        assert_eq!(report.records().len(), 3);
        assert_eq!(status("Good"), ScanStatus::Valid);
        assert_eq!(status("Tools"), ScanStatus::Valid);
        assert_ne!(status("Broken"), ScanStatus::Valid);

        let path = root.join(scan::REPORT_FILE_NAME);
        report.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Total candidates: 3\nValid: 2\n"), "{text}");
        assert!(text.contains("VALID | Good | "), "{text}");
        assert!(
            !text.contains(&*root.to_string_lossy()),
            "the scan folder is redacted: {text}"
        );
    });
}

/// Copies of the fixtures as a plug-in folder: a VST3 in a vendor subfolder, a CLAP module and a
/// file that is no module at all.
fn plugin_folder(test: &str) -> PathBuf {
    let plugins = scratch(test).join("Plugins");
    let _ = std::fs::remove_dir_all(&plugins);
    let vendor = plugins.join("Vendor");
    std::fs::create_dir_all(&vendor).unwrap();
    std::fs::copy(fixture(FULL), vendor.join("Good.vst3")).unwrap();
    install_clap(&fixture("hyperion_test_clap"), &plugins.join("Tools.clap"));
    std::fs::write(plugins.join("Broken.vst3"), b"not a module").unwrap();
    plugins
}

/// The detail of a file's final result in a scan summary.
fn outcome_detail<'a>(summary: &'a hyperion_plugin_host::scan::ScanSummary, stem: &str) -> &'a str {
    &summary
        .files
        .iter()
        .find(|f| f.path.file_stem().unwrap() == stem)
        .unwrap()
        .outcome
        .detail
}

/// Waits for a scan job. No test's result depends on this bound: a job that waits for a
/// watchdog runs on a [`ScriptedClock`], and the others have nothing to wait for. It only turns
/// a scan that never ends into a failure that says where the scan was.
fn wait_done(job: &hyperion_plugin_host::scan::ScanJob) {
    let start = std::time::Instant::now();
    while !job.is_done() {
        assert!(
            start.elapsed() < Duration::from_secs(280),
            "scan still running after 280 s: {:?}",
            job.progress()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Polls of its worker a hanging file is given before its watchdog runs out (about 250 ms).
const POLLS_BEFORE_EXPIRY: u32 = 10;

/// A watchdog clock that does not follow the machine: time stands still while a healthy file is
/// scanned, so it is never timed out however slow the machine is, and jumps past every watchdog
/// once a file named in `hanging` has been polled [`POLLS_BEFORE_EXPIRY`] times. The scan
/// thread drives all of it (the progress callback and the clock both run there), so there is no
/// race with the test thread.
#[derive(Debug)]
struct ScriptedClock {
    hanging: Vec<&'static str>,
    state: std::sync::Mutex<ClockState>,
}

#[derive(Debug, Default)]
struct ClockState {
    now: Duration,
    /// The file being scanned is one of the hanging ones.
    hanging: bool,
    /// Clock readings since that file's scan started.
    readings: u32,
}

impl ScriptedClock {
    fn new(hanging: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            hanging: hanging.to_vec(),
            state: std::sync::Mutex::default(),
        })
    }

    /// The progress callback of the job: follows which file is scanned.
    fn follow(self: &Arc<Self>) -> hyperion_plugin_host::scan::ProgressCallback {
        let clock = Arc::clone(self);
        Box::new(move |progress| {
            let stem = progress
                .current
                .as_ref()
                .and_then(|p| p.file_stem())
                .map(|s| s.to_string_lossy().into_owned());
            let mut state = clock.state.lock().unwrap();
            state.hanging = stem.is_some_and(|s| clock.hanging.contains(&s.as_str()));
            state.readings = 0;
        })
    }
}

impl hyperion_plugin_host::scan::ScanClock for ScriptedClock {
    fn now(&self) -> Duration {
        let mut state = self.state.lock().unwrap();
        state.readings += 1;
        // The first reading is the start of the file's scan.
        if state.hanging && state.readings > POLLS_BEFORE_EXPIRY + 1 {
            state.now += Duration::from_secs(3600);
        }
        state.now
    }
}

/// The whole scan as a background job: folders are walked, every file goes through the
/// isolated worker, a bad file is skipped and reported, and the progress ends as finished.
#[test]
fn scan_job_finds_plugins_and_skips_bad_files() {
    deadline("scan_job_finds_plugins_and_skips_bad_files", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan, ScanProgress};
        use std::sync::Mutex;

        let plugins = plugin_folder("job_ok");
        let missing = scratch("job_ok").join("Not There");
        let mut plan = ScanPlan::with_folders(vec![missing, plugins.clone()]);
        plan.home = Some(scratch("job_ok").to_string_lossy().into_owned());
        let seen: Arc<Mutex<Vec<ScanProgress>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let job = ScanJob::start(
            scanner("job_ok"),
            plan,
            Some(Box::new(move |p| sink.lock().unwrap().push(p.clone()))),
        )
        .unwrap();
        wait_done(&job);
        let summary = job.join().unwrap();

        let progress = &summary.progress;
        assert_eq!(progress.phase, ScanPhase::Finished);
        assert_eq!((progress.folders, progress.folders_searched), (2, 2));
        assert_eq!(progress.candidates, 3);
        assert_eq!(progress.valid_files, 2);
        assert_eq!(progress.skipped, 1, "the broken file");
        assert!(progress.plugins_found >= 2, "{progress:?}");
        assert_eq!(progress.current, None);
        assert!(progress.status_line().starts_with("Scan finished: "));

        let status = |name: &str| {
            summary
                .files
                .iter()
                .find(|f| f.path.file_stem().unwrap() == name)
                .unwrap()
                .outcome
                .status
        };
        assert_eq!(status("Good"), ScanStatus::Valid);
        assert_eq!(status("Tools"), ScanStatus::Valid);
        assert_ne!(status("Broken"), ScanStatus::Valid);
        assert_eq!(summary.report.records().len(), 3);
        let found: usize = summary.files.iter().map(|f| f.outcome.types.len()).sum();
        assert_eq!(found, progress.plugins_found);

        // The callback saw every phase in order, with counts that only grow.
        let seen = seen.lock().unwrap();
        let phases: Vec<ScanPhase> = seen.iter().map(|p| p.phase).collect();
        assert_eq!(phases.first(), Some(&ScanPhase::Discovering));
        assert_eq!(phases.last(), Some(&ScanPhase::Finished));
        assert!(phases.contains(&ScanPhase::Scanning));
        assert!(!phases.contains(&ScanPhase::Retrying), "nothing timed out");
        assert!(
            seen.windows(2)
                .all(|w| w[0].plugins_found <= w[1].plugins_found
                    && w[0].folders_searched <= w[1].folders_searched)
        );
    });
}

/// Folders without any plug-in: the scan ends and says so; it does not stay in "discovering".
#[test]
fn scan_job_with_nothing_to_find_finishes() {
    deadline("scan_job_with_nothing_to_find_finishes", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};

        let empty = scratch("job_empty").join("Empty");
        std::fs::create_dir_all(&empty).unwrap();
        let missing = scratch("job_empty").join("Not There");
        let job = ScanJob::start(
            scanner("job_empty"),
            ScanPlan::with_folders(vec![empty, missing]),
            None,
        )
        .unwrap();
        wait_done(&job);
        let progress = job.progress();
        assert_eq!(progress.phase, ScanPhase::Finished);
        assert_eq!((progress.candidates, progress.plugins_found), (0, 0));
        assert_eq!(
            progress.status_line(),
            "Scan finished: no plug-ins found in 2 folders"
        );
        assert!(job.join().unwrap().files.is_empty());

        // No folders at all behaves the same.
        let job = ScanJob::start(
            scanner("job_empty"),
            ScanPlan::with_folders(Vec::new()),
            None,
        )
        .unwrap();
        wait_done(&job);
        assert_eq!(job.progress().phase, ScanPhase::Finished);
    });
}

/// A plug-in that hangs in the worker costs its watchdog (twice with the retry) and nothing
/// else: the other plug-ins are found and the hanging one is skipped and stays retryable.
///
/// The watchdogs run on a [`ScriptedClock`]: only the hanging plug-in can miss one, whatever the
/// load on the machine.
#[test]
fn scan_job_times_out_a_hanging_plugin_and_goes_on() {
    deadline("scan_job_times_out_a_hanging_plugin_and_goes_on", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};

        let plugins = plugin_folder("job_hang");
        let mut plan = ScanPlan::with_folders(vec![plugins]);
        // The scripted clock follows one file at a time.
        plan.jobs = 1;
        let first = Duration::from_millis(1000);
        let retry = Duration::from_secs(8);
        plan.retry_timeout = Some(retry);
        let clock = ScriptedClock::new(&["Good"]);
        let hanging = scanner("job_hang")
            .with_env(MISBEHAVE, "hang")
            .with_timeouts(first, first)
            .with_clock(clock.clone());
        let job = ScanJob::start(hanging, plan, Some(clock.follow())).unwrap();
        wait_done(&job);
        let summary = job.join().unwrap();
        assert_eq!(summary.progress.phase, ScanPhase::Finished);
        assert_eq!(
            summary.progress.retries, 1,
            "only the hanging plug-in is retried"
        );
        let good = summary
            .files
            .iter()
            .find(|f| f.path.file_stem().unwrap() == "Good")
            .unwrap();
        assert_eq!(good.outcome.status, ScanStatus::TimedOut);
        assert!(!good.outcome.blacklist, "a timeout is retryable");
        // The kept result is the retry's: it ran under the slow watchdog.
        assert!(
            good.outcome.detail.starts_with("8 second watchdog expired"),
            "retried with the slow watchdog: {}",
            good.outcome.detail
        );
        assert_eq!(summary.progress.valid_files, 1, "the CLAP module");
        assert_eq!(summary.progress.skipped, 2);
        assert!(summary.progress.plugins_found >= 1);
    });
}

/// A plug-in that refuses to make its classes on the first load only (a licence or content check
/// that takes a while to fail while many workers load at once on a cold disk): the scan tries it
/// once more, alone, at the end, and keeps the valid result, so it is not missing after the first
/// scan.
#[test]
fn scan_job_retries_a_plugin_that_was_not_loadable_once() {
    deadline(
        "scan_job_retries_a_plugin_that_was_not_loadable_once",
        |_at| {
            use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};

            let plugins = plugin_folder("job_refuse_once");
            let once = scratch("job_refuse_once").join("refused-once");
            let _ = std::fs::remove_file(&once);
            let mut plan = ScanPlan::with_folders(vec![plugins]);
            plan.jobs = 1;
            let refusing = scanner("job_refuse_once")
                .with_env(MISBEHAVE, "refuse-instance-once:Good")
                .with_env("HYPERION_TEST_VST3_ONCE_FILE", once.as_os_str());
            let job = ScanJob::start(refusing, plan, None).unwrap();
            wait_done(&job);
            let summary = job.join().unwrap();
            assert!(once.exists(), "the first attempt refused");
            assert_eq!(summary.progress.phase, ScanPhase::Finished);
            let good = summary
                .files
                .iter()
                .find(|f| f.path.file_stem().unwrap() == "Good")
                .unwrap();
            assert_eq!(good.outcome.status, ScanStatus::Valid, "{:?}", good.outcome);
            assert_eq!(summary.progress.valid_files, 2, "Good and the CLAP module");
            assert!(
                summary.progress.retries >= 1,
                "Good was retried: {:?}",
                summary.progress
            );
        },
    );
}

/// A plug-in that crashes the worker is quarantined; a quarantined file is not scanned again.
#[test]
fn scan_job_quarantines_a_crashing_plugin() {
    deadline("scan_job_quarantines_a_crashing_plugin", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};

        let plugins = plugin_folder("job_crash");
        let crashing = scanner("job_crash").with_env(MISBEHAVE, "crash");
        // The application keeps the cache beside its plug-in database; a fresh plan per run
        // stands for a restart.
        let database = plugins.with_file_name("job_crash_plugin_database.xml");
        let cache = hyperion_plugin_host::scan::cache_file_beside(&database);
        let _ = std::fs::remove_file(&cache);
        let job = ScanJob::start(
            crashing.clone(),
            ScanPlan::with_folders(vec![plugins.clone()]).cache_beside(&database),
            None,
        )
        .unwrap();
        wait_done(&job);
        let summary = job.join().unwrap();
        assert_eq!(summary.progress.phase, ScanPhase::Finished);
        let good = summary
            .files
            .iter()
            .find(|f| f.path.file_stem().unwrap() == "Good")
            .unwrap();
        assert_eq!(good.outcome.status, ScanStatus::Crashed);
        assert!(good.outcome.blacklist);
        assert_eq!(summary.progress.valid_files, 1);

        // The next scan is told about the quarantine and does not start a worker for the file.
        assert!(cache.is_file(), "the cache was written beside the database");
        let mut plan = ScanPlan::with_folders(vec![plugins]).cache_beside(&database);
        plan.quarantined = vec![good.path.to_string_lossy().to_uppercase()];
        let job = ScanJob::start(crashing, plan, None).unwrap();
        wait_done(&job);
        let again = job.join().unwrap();
        let skipped = again
            .files
            .iter()
            .find(|f| f.path.file_stem().unwrap() == "Good")
            .unwrap();
        assert_eq!(skipped.outcome.status, ScanStatus::Crashed);
        assert_eq!(skipped.outcome.exit_code, None, "no worker ran");
        assert_eq!(skipped.outcome.duration, Duration::ZERO);
        // The reason written by the first run is read back by the second.
        assert!(
            skipped
                .outcome
                .detail
                .starts_with("Quarantined by an earlier scan (")
                && skipped.outcome.detail.contains(&good.outcome.detail),
            "{} / first run: {}",
            skipped.outcome.detail,
            good.outcome.detail
        );
        assert_eq!(again.progress.skipped, 2);

        // A one-file refresh ("Scan again" on another file) writes the cache back with the
        // quarantined file's reason still in it.
        let other = summary
            .files
            .iter()
            .find(|f| f.outcome.status == ScanStatus::Valid)
            .unwrap()
            .clone();
        let mut refresh = ScanPlan::with_folders(Vec::new()).cache_beside(&database);
        refresh.files = vec![(other.path.clone(), other.format)];
        refresh.refresh = true;
        let job = ScanJob::start(scanner("job_crash"), refresh, None).unwrap();
        wait_done(&job);
        let refreshed = job.join().unwrap();
        assert_eq!(refreshed.progress.valid_files, 1);
        let folder = good
            .path
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .to_path_buf();
        let mut plan = ScanPlan::with_folders(vec![folder]).cache_beside(&database);
        plan.quarantined = vec![good.path.to_string_lossy().to_uppercase()];
        let job = ScanJob::start(scanner("job_crash"), plan, None).unwrap();
        wait_done(&job);
        let last = job.join().unwrap();
        let kept = last.files.iter().find(|f| f.path == good.path).unwrap();
        assert!(
            kept.outcome.detail.contains(&good.outcome.detail),
            "the reason survived the refresh: {}",
            kept.outcome.detail
        );
        // The reason says how the worker ended.
        assert!(
            good.outcome.detail.contains("(exit 0x"),
            "{}",
            good.outcome.detail
        );
    });
}

/// Every file's result is handed over while the scan runs: when the plug-in that kills its worker
/// is reported, the file before it has already been delivered, and the file after it follows.
#[test]
fn scan_job_delivers_each_file_as_it_finishes() {
    deadline("scan_job_delivers_each_file_as_it_finishes", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};
        use std::sync::Mutex;

        let plugins = scratch("job_files").join("Plugins");
        let _ = std::fs::remove_dir_all(&plugins);
        std::fs::create_dir_all(&plugins).unwrap();
        for name in ["A Good", "B Crash", "C Good"] {
            std::fs::copy(fixture(FULL), plugins.join(format!("{name}.vst3"))).unwrap();
        }
        let scanner = scanner("job_files").with_env(MISBEHAVE, "crash:B Crash");
        let mut plan = ScanPlan::with_folders(vec![plugins]);
        plan.formats = vec![PluginFormatKind::Vst3];
        // No second pass: every file is delivered exactly once.
        plan.retry_timeout = None;
        plan.sandbox_rescan = false;

        // (file, status, files delivered before it).
        let delivered = Arc::new(Mutex::new(Vec::<(String, ScanStatus, usize)>::new()));
        let sink = Arc::clone(&delivered);
        let job = ScanJob::start_with_files(
            scanner,
            plan,
            None,
            Some(Box::new(move |file| {
                let mut list = sink.lock().unwrap();
                let before = list.len();
                list.push((
                    file.path
                        .file_stem()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    file.outcome.status,
                    before,
                ));
            })),
        )
        .unwrap();
        wait_done(&job);
        let summary = job.join().unwrap();
        assert_eq!(summary.progress.phase, ScanPhase::Finished);

        let delivered = delivered.lock().unwrap();
        let crash = delivered.iter().find(|d| d.0 == "B Crash").unwrap();
        assert_eq!(crash.1, ScanStatus::Crashed, "the worker died on it");
        assert_eq!(
            crash.2, 1,
            "the file before the crash was already delivered"
        );
        assert_eq!(delivered[0].0, "A Good");
        assert_eq!(delivered[0].1, ScanStatus::Valid);
        // The callback saw what the summary has, in the same order.
        let summary_files: Vec<(String, ScanStatus)> = summary
            .files
            .iter()
            .map(|f| {
                (
                    f.path.file_stem().unwrap().to_string_lossy().into_owned(),
                    f.outcome.status,
                )
            })
            .collect();
        let seen: Vec<(String, ScanStatus)> =
            delivered.iter().map(|d| (d.0.clone(), d.1)).collect();
        assert_eq!(seen, summary_files);
        assert_eq!(seen.len(), 3);
    });
}

/// A slow plug-in never leaves the scan silent: while it lists its classes, the activity
/// callback gets heartbeats with its name, format and growing time; a file after it that
/// finishes first is counted at once; and no count ever goes backwards.
#[test]
fn scan_job_heartbeats_a_slow_plugin_and_counts_in_finishing_order() {
    deadline(
        "scan_job_heartbeats_a_slow_plugin_and_counts_in_finishing_order",
        |_at| {
            use hyperion_plugin_host::scan::{
                ScanActivity, ScanCallbacks, ScanJob, ScanPhase, ScanPlan, ScanProgress, WorkerStep,
            };
            use std::sync::Mutex;

            let plugins = scratch("job_slow").join("Plugins");
            let _ = std::fs::remove_dir_all(&plugins);
            std::fs::create_dir_all(&plugins).unwrap();
            for name in ["A Slow", "B Quick"] {
                std::fs::copy(fixture(FULL), plugins.join(format!("{name}.vst3"))).unwrap();
            }
            let scanner = scanner("job_slow").with_env(MISBEHAVE, "slow:A Slow");
            let mut plan = ScanPlan::with_folders(vec![plugins]);
            plan.formats = vec![PluginFormatKind::Vst3];
            plan.jobs = 2;
            plan.retry_timeout = None;

            let seen: Arc<Mutex<Vec<(ScanProgress, ScanActivity)>>> = Arc::default();
            let sink = Arc::clone(&seen);
            let job = ScanJob::start_watched(
                scanner,
                plan,
                ScanCallbacks {
                    activity: Some(Box::new(move |p, a| {
                        sink.lock().unwrap().push((p.clone(), a.clone()));
                    })),
                    ..ScanCallbacks::default()
                },
            )
            .unwrap();
            wait_done(&job);
            let summary = job.join().unwrap();
            assert_eq!(summary.progress.phase, ScanPhase::Finished);
            assert_eq!(summary.progress.valid_files, 2);

            let seen = seen.lock().unwrap();
            let slow = |a: &ScanActivity| {
                a.in_flight
                    .iter()
                    .find(|f| f.path.file_stem().unwrap() == "A Slow")
                    .cloned()
            };
            // Heartbeats while the slow one runs: its time grows on the running step.
            let beats: Vec<Duration> = seen
                .iter()
                .filter_map(|(_, a)| slow(a))
                .filter(|f| f.step == WorkerStep::Running)
                .map(|f| f.step_elapsed)
                .collect();
            assert!(
                beats
                    .iter()
                    .filter(|e| **e >= Duration::from_millis(500))
                    .count()
                    >= 2,
                "heartbeats of the slow file: {beats:?}"
            );
            assert!(beats.windows(2).all(|w| w[0] <= w[1]), "{beats:?}");
            // The shown file is the slow one, with its format and start time.
            let shown = seen
                .iter()
                .find(|(_, a)| slow(a).is_some_and(|f| f.step_elapsed >= Duration::from_secs(1)))
                .unwrap();
            assert_eq!(
                shown.0.current.as_ref().unwrap().file_stem().unwrap(),
                "A Slow"
            );
            assert_eq!(shown.1.format, Some(PluginFormatKind::Vst3));
            assert!(shown.1.current_started.is_some());
            // The quick file after it was counted while the slow one still ran.
            assert!(
                seen.iter().any(|(p, a)| p.scanned == 1
                    && slow(a).is_some()
                    && a.last_result
                        .as_ref()
                        .is_some_and(|r| r.path.file_stem().unwrap() == "B Quick")),
                "counted in finishing order"
            );
            // Counts never go backwards, and every event is a new one.
            assert!(seen.windows(2).all(|w| {
                let (a, b) = (&w[0].0, &w[1].0);
                a.scanned <= b.scanned
                    && a.plugins_found <= b.plugins_found
                    && a.valid_files <= b.valid_files
                    && a.skipped <= b.skipped
                    && w[0].1.events < w[1].1.events
            }));
            // The summary keeps candidate order.
            let order: Vec<String> = summary
                .files
                .iter()
                .map(|f| f.path.file_stem().unwrap().to_string_lossy().into_owned())
                .collect();
            assert_eq!(order, ["A Slow", "B Quick"]);
            let last = &seen.last().unwrap().1;
            assert!(last.in_flight.is_empty() && last.detail.is_none());
        },
    );
}

/// A plug-in that crashes its scan worker only when a class is made is not lost: the sandboxed
/// metadata-only rescan lists it "sandbox only" (valid, not quarantined), the next scan answers
/// it from the cache as "sandbox only", and the hosting policy sends it to the sandbox.
#[test]
fn a_scan_crasher_is_listed_sandbox_only() {
    deadline("a_scan_crasher_is_listed_sandbox_only", |_at| {
        use hyperion_plugin_host::hosting::{Hosting, HostingPolicy};
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};

        let root = scratch("job_sandbox_only");
        let plugins = root.join("Plugins");
        let _ = std::fs::remove_dir_all(&plugins);
        std::fs::create_dir_all(&plugins).unwrap();
        for name in ["A Crashy", "B Good"] {
            std::fs::copy(fixture(FULL), plugins.join(format!("{name}.vst3"))).unwrap();
        }
        let cache = root.join("plugin_scan_cache.xml");
        let _ = std::fs::remove_file(&cache);
        let scanner = scanner("job_sandbox_only").with_env(MISBEHAVE, "crash-instance:A Crashy");
        let plan = || {
            let mut plan = ScanPlan::with_folders(vec![plugins.clone()]);
            plan.formats = vec![PluginFormatKind::Vst3];
            plan.retry_timeout = None;
            plan.cache = Some(cache.clone());
            plan
        };
        let job = ScanJob::start(scanner.clone(), plan(), None).unwrap();
        wait_done(&job);
        let summary = job.join().unwrap();
        assert_eq!(summary.progress.phase, ScanPhase::Finished);
        assert_eq!(
            summary.progress.retries, 1,
            "only the crasher gets a second look"
        );
        assert_eq!(
            (summary.progress.valid_files, summary.progress.skipped),
            (2, 0)
        );
        let crashy = summary
            .files
            .iter()
            .find(|f| f.path.file_stem().unwrap() == "A Crashy")
            .unwrap();
        assert!(crashy.outcome.is_sandbox_only(), "{:?}", crashy.outcome);
        assert!(!crashy.outcome.blacklist);
        assert!(!crashy.outcome.types.is_empty());
        let good = summary
            .files
            .iter()
            .find(|f| f.path.file_stem().unwrap() == "B Good")
            .unwrap();
        assert!(!good.outcome.is_sandbox_only());

        // The policy sends it to the sandbox.
        let mut policy = HostingPolicy::with_sandbox(true);
        policy.note_scan(&crashy.path, &crashy.outcome);
        let mut descriptor = hyperion_plugin_host::Vst3Format::new()
            .descriptor_for_legacy(&crashy.outcome.types[0])
            .unwrap_or_else(|_| panic!("the probe entry names a class"));
        descriptor.path = crashy.path.clone();
        assert_eq!(policy.decide(&descriptor, None).hosting, Hosting::Sandboxed);

        // The next scan answers it from the cache, still sandbox only, without a worker.
        let job = ScanJob::start(scanner, plan(), None).unwrap();
        wait_done(&job);
        let again = job.join().unwrap();
        assert_eq!(again.progress.retries, 0);
        let crashy = again
            .files
            .iter()
            .find(|f| f.path.file_stem().unwrap() == "A Crashy")
            .unwrap();
        assert!(
            crashy.outcome.is_sandbox_only(),
            "{}",
            crashy.outcome.detail
        );
        assert!(crashy.outcome.detail.contains("kept from the last scan"));
    });
}

/// Several workers at a time give the same results in the same order, and with a cache file a
/// second scan starts a worker only for the files that changed or failed.
#[test]
fn scan_job_runs_workers_side_by_side_and_keeps_a_cache() {
    deadline(
        "scan_job_runs_workers_side_by_side_and_keeps_a_cache",
        |_at| {
            use hyperion_plugin_host::scan::{MAX_JOBS, ScanJob, ScanPhase, ScanPlan};

            let root = scratch("job_cache");
            let plugins = root.join("Plugins");
            let _ = std::fs::remove_dir_all(&plugins);
            std::fs::create_dir_all(&plugins).unwrap();
            let names = ["A", "B", "C", "D", "E", "F"];
            for name in names {
                std::fs::copy(fixture(FULL), plugins.join(format!("{name}.vst3"))).unwrap();
            }
            std::fs::write(plugins.join("G Broken.vst3"), b"not a module").unwrap();
            let cache = root.join("plugin_scan_cache.xml");
            let _ = std::fs::remove_file(&cache);
            let plan = || {
                let mut plan = ScanPlan::with_folders(vec![plugins.clone()]);
                plan.formats = vec![PluginFormatKind::Vst3];
                plan.retry_timeout = None;
                plan.jobs = MAX_JOBS;
                plan.cache = Some(cache.clone());
                plan
            };
            let run = |scanner: IsolatedScanner, plan: ScanPlan| {
                let job = ScanJob::start(scanner, plan, None).unwrap();
                wait_done(&job);
                let summary = job.join().unwrap();
                assert_eq!(summary.progress.phase, ScanPhase::Finished);
                summary
            };
            let stems = |summary: &hyperion_plugin_host::scan::ScanSummary| -> Vec<String> {
                summary
                    .files
                    .iter()
                    .map(|f| f.path.file_stem().unwrap().to_string_lossy().into_owned())
                    .collect()
            };

            // First scan: every file goes through a worker; the results are in candidate order.
            let first = run(scanner("job_cache"), plan());
            assert_eq!(stems(&first), ["A", "B", "C", "D", "E", "F", "G Broken"]);
            assert_eq!((first.progress.valid_files, first.progress.skipped), (6, 1));
            for name in names {
                assert!(
                    outcome_detail(&first, name).ends_with("type(s) returned"),
                    "{name}: {}",
                    outcome_detail(&first, name)
                );
            }
            assert!(cache.is_file(), "the cache was written");

            // One file changes. Every worker of the second scan would crash: only the files
            // that are not answered by the cache can show it.
            let touched = plugins.join("C.vst3");
            let later = std::time::SystemTime::now() + Duration::from_secs(120);
            std::fs::File::options()
                .write(true)
                .open(&touched)
                .unwrap()
                .set_modified(later)
                .unwrap();
            let second = run(scanner("job_cache").with_env(MISBEHAVE, "crash"), plan());
            assert_eq!(stems(&second), stems(&first));
            assert_eq!(
                (second.progress.valid_files, second.progress.skipped),
                (5, 2)
            );
            for file in &second.files {
                let stem = file.path.file_stem().unwrap().to_string_lossy();
                match &*stem {
                    "C" => assert_eq!(file.outcome.status, ScanStatus::Crashed, "rescanned"),
                    "G Broken" => assert_ne!(file.outcome.status, ScanStatus::Valid),
                    _ => {
                        assert_eq!(file.outcome.status, ScanStatus::Valid, "{stem}");
                        assert!(
                            file.outcome.detail.contains("kept from the last scan"),
                            "{stem}: {}",
                            file.outcome.detail
                        );
                        assert_eq!(
                            file.outcome.types,
                            first
                                .files
                                .iter()
                                .find(|f| f.path == file.path)
                                .unwrap()
                                .outcome
                                .types
                        );
                    }
                }
            }

            // A refresh ignores the cache and fills it again, the failed file included.
            let mut refresh = plan();
            refresh.refresh = true;
            let third = run(scanner("job_cache"), refresh);
            assert_eq!(third.progress.valid_files, 6);
            assert!(outcome_detail(&third, "A").ends_with("type(s) returned"));
            let fourth = run(scanner("job_cache").with_env(MISBEHAVE, "crash"), plan());
            assert_eq!(fourth.progress.valid_files, 6, "all six from the cache");
        },
    );
}

/// Cancelling stops a scan that is waiting on a hanging plug-in.
#[test]
fn scan_job_cancels_promptly() {
    deadline("scan_job_cancels_promptly", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};

        let plugins = plugin_folder("job_cancel");
        let hanging = scanner("job_cancel").with_env(MISBEHAVE, "hang");
        let job = ScanJob::start(hanging, ScanPlan::with_folders(vec![plugins]), None).unwrap();
        let start = std::time::Instant::now();
        while job.progress().phase == ScanPhase::Discovering {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
        }
        job.cancel();
        let cancelled = std::time::Instant::now();
        wait_done(&job);
        assert!(
            cancelled.elapsed() < Duration::from_secs(20),
            "far below the 45 s watchdog: {:?}",
            cancelled.elapsed()
        );
        let summary = job.join().unwrap();
        assert_eq!(summary.progress.phase, ScanPhase::Cancelled);
        assert!(summary.progress.status_line().starts_with("Scan cancelled"));
    });
}

/// Dropping a job that waits on a hanging plug-in leaves no detached thread. The scan
/// thread is joined in the drop or kept and joined once it ends; the callbacks it owned are gone
/// after that.
#[test]
fn a_dropped_scan_job_joins_its_thread() {
    deadline("a_dropped_scan_job_joins_its_thread", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};
        use std::sync::Arc;

        let plugins = plugin_folder("job_drop_join");
        let hanging = scanner("job_drop_join").with_env(MISBEHAVE, "hang");
        let sentinel = Arc::new(());
        let held = Arc::clone(&sentinel);
        let job = ScanJob::start(
            hanging,
            ScanPlan::with_folders(vec![plugins]),
            Some(Box::new(move |_| {
                let _ = &held;
            })),
        )
        .unwrap();
        let start = std::time::Instant::now();
        while job.progress().phase == ScanPhase::Discovering {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!job.is_done(), "the scan waits on the hanging plug-in");
        drop(job);
        let dropped = std::time::Instant::now();
        while ScanJob::late_threads() > 0 || Arc::strong_count(&sentinel) > 1 {
            assert!(
                dropped.elapsed() < Duration::from_secs(30),
                "the scan thread was not joined"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// One folder with good plug-ins and every kind of bad one, bad ones first, through
/// the real worker. The scan ends in bounded time, the good ones are valid and each bad one is
/// in the report with its reason.
#[test]
fn scan_job_survives_a_mixed_batch_with_bad_plugins_first() {
    deadline(
        "scan_job_survives_a_mixed_batch_with_bad_plugins_first",
        |_at| {
            use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};

            let plugins = scratch("job_mixed").join("Plugins");
            let _ = std::fs::remove_dir_all(&plugins);
            std::fs::create_dir_all(&plugins).unwrap();
            for name in ["A Crash", "B Hang", "C Empty", "E Good"] {
                std::fs::copy(fixture(FULL), plugins.join(format!("{name}.vst3"))).unwrap();
            }
            std::fs::write(plugins.join("D Junk.vst3"), b"not a module").unwrap();
            install_clap(&fixture("hyperion_test_clap"), &plugins.join("Tools.clap"));

            // The watchdogs run on a scripted clock: only the plug-in that really hangs misses
            // them (both passes), whatever the load on the machine. That the scan ends at all
            // shows it is bounded by the watchdogs: the hanging plug-in alone would never end.
            let watchdog = Duration::from_millis(1500);
            let retry = Duration::from_secs(10);
            let clock = ScriptedClock::new(&["B Hang"]);
            let scanner = scanner("job_mixed")
                .with_env(MISBEHAVE, "crash:A Crash;hang:B Hang;empty:C Empty")
                .with_timeouts(watchdog, watchdog)
                .with_clock(clock.clone());
            let mut plan = ScanPlan::with_folders(vec![plugins]);
            // The scripted clock follows one file at a time.
            plan.jobs = 1;
            plan.retry_timeout = Some(retry);
            // Only the timeout pass is under test here.
            plan.sandbox_rescan = false;
            let job = ScanJob::start(scanner, plan, Some(clock.follow())).unwrap();
            wait_done(&job);
            let summary = job.join().unwrap();
            assert_eq!(summary.progress.phase, ScanPhase::Finished);
            // The hanging plug-in is retried. The two not-loadable ones (C Empty, D Junk) get a
            // second attempt too when saying so took `NOT_LOADABLE_RETRY_AFTER` of real time
            // (the first load of an unsigned bundle is checked by macOS and can take that
            // long); the crash (no sandbox rescan here) and the good ones never.
            assert!(
                (1..=3).contains(&summary.progress.retries),
                "only the hanging and slow not-loadable plug-ins were retried ({}): {:?}",
                summary.progress.retries,
                summary
                    .files
                    .iter()
                    .map(|f| (&f.path, f.outcome.status, &f.outcome.detail))
                    .collect::<Vec<_>>()
            );
            assert!(
                outcome_detail(&summary, "B Hang").starts_with("10 second watchdog expired"),
                "retried with the slow watchdog"
            );

            let order: Vec<String> = summary
                .files
                .iter()
                .map(|f| f.path.file_stem().unwrap().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                order,
                ["A Crash", "B Hang", "C Empty", "D Junk", "E Good", "Tools"],
                "the bad ones came first"
            );
            let outcome = |name: &str| {
                &summary
                    .files
                    .iter()
                    .find(|f| f.path.file_stem().unwrap() == name)
                    .unwrap()
                    .outcome
            };
            assert_eq!(outcome("A Crash").status, ScanStatus::Crashed);
            assert!(outcome("A Crash").blacklist, "a crash is quarantined");
            assert_eq!(outcome("B Hang").status, ScanStatus::TimedOut);
            assert!(!outcome("B Hang").blacklist);
            assert_eq!(outcome("C Empty").status, ScanStatus::MissingDependency);
            assert!(!outcome("C Empty").blacklist);
            assert_ne!(outcome("D Junk").status, ScanStatus::Valid);
            assert_eq!(outcome("E Good").status, ScanStatus::Valid);
            assert_eq!(outcome("Tools").status, ScanStatus::Valid);
            assert_eq!(summary.progress.valid_files, 2);
            assert_eq!(summary.progress.skipped, 4);

            // Every bad file is in the report with a reason.
            assert_eq!(summary.report.records().len(), 6);
            for name in ["A Crash", "B Hang", "C Empty", "D Junk"] {
                let record = summary
                    .report
                    .records()
                    .iter()
                    .find(|r| r.display_name == name)
                    .unwrap();
                assert_ne!(record.status, ScanStatus::Valid);
                assert!(!record.detail.is_empty(), "{name} has a reason");
            }
        },
    );
}

/// The worker executable is missing. Nothing panics or hangs, the file is not
/// valid, the detail says why, and the plug-in is not quarantined for the host's own fault.
#[test]
fn missing_worker_fails_without_quarantine() {
    deadline("missing_worker_fails_without_quarantine", |_at| {
        let bundle = make_bundle("no_worker", "HyperionTest");
        let scanner = IsolatedScanner::new(scratch("no_worker").join("no-such-scanner.exe"))
            .with_temp_dir(scratch("no_worker"));
        let started = std::time::Instant::now();
        let outcome = scan(&scanner, &bundle);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(outcome.status, ScanStatus::WorkerUnavailable, "{outcome:?}");
        assert!(!outcome.blacklist, "retryable: the plug-in was never run");
        assert!(outcome.types.is_empty());
        assert!(
            outcome
                .detail
                .starts_with("Could not start isolated scan worker "),
            "{}",
            outcome.detail
        );
        assert!(outcome.detail.contains("no-such-scanner"));
    });
}

/// Search folders that do not exist (or are files) give no candidates and no panic.
#[test]
fn missing_search_folders_give_no_candidates() {
    deadline("missing_search_folders_give_no_candidates", |_at| {
        use hyperion_plugin_host::scan;

        let root = scratch("no_folders");
        let missing = root.join("Not There");
        let file = root.join("a-file.txt");
        std::fs::write(&file, b"x").unwrap();
        let folders = scan::search_folders_with(
            std::slice::from_ref(&missing),
            &[file.to_string_lossy().into_owned(), "  ".to_owned()],
        );
        assert_eq!(
            folders.len(),
            2,
            "listed as given; existence is not checked here"
        );
        let paths: Vec<PathBuf> = folders.into_iter().map(|f| f.path).collect();
        for format in [
            PluginFormatKind::Vst3,
            PluginFormatKind::Clap,
            PluginFormatKind::Lv2,
        ] {
            assert!(scan::find_candidates(&paths, format).is_empty());
        }
        assert!(scan::find_candidates(&[], PluginFormatKind::Vst3).is_empty());
    });
}

/// A worker that is there but cannot be started (not a program) stops the scan job at the first
/// file with the reason, instead of failing every plug-in in turn; nothing is quarantined.
#[test]
fn scan_job_stops_when_the_worker_cannot_start() {
    deadline("scan_job_stops_when_the_worker_cannot_start", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPhase, ScanPlan};

        let root = scratch("job_no_worker");
        let plugins = root.join("Plugins");
        let _ = std::fs::remove_dir_all(&plugins);
        std::fs::create_dir_all(&plugins).unwrap();
        for name in ["A", "B", "C"] {
            std::fs::copy(fixture(FULL), plugins.join(format!("{name}.vst3"))).unwrap();
        }
        let worker = root.join("not-a-program.exe");
        std::fs::write(&worker, b"this is not an executable").unwrap();
        let scanner = IsolatedScanner::new(worker).with_temp_dir(root);

        let job = ScanJob::start(scanner, ScanPlan::with_folders(vec![plugins]), None).unwrap();
        wait_done(&job);
        let summary = job.join().unwrap();
        assert_eq!(summary.progress.phase, ScanPhase::Failed);
        let reason = summary.progress.failure.as_deref().unwrap();
        assert!(
            reason.starts_with("Could not start isolated scan worker "),
            "{reason}"
        );
        // The file is recognised as no program; the system is never asked to start it.
        #[cfg(windows)]
        assert!(
            reason.ends_with(": the file is not a Windows executable"),
            "{reason}"
        );
        assert!(
            summary
                .progress
                .status_line()
                .starts_with("Scan stopped: Could not start"),
            "{}",
            summary.progress.status_line()
        );
        assert_eq!(summary.files.len(), 1, "stopped at the first file");
        assert_eq!(
            summary.files[0].outcome.status,
            ScanStatus::WorkerUnavailable
        );
        assert!(!summary.files[0].outcome.blacklist);
        assert_eq!(
            (summary.progress.scanned, summary.progress.skipped),
            (0, 0),
            "no plug-in is blamed"
        );
    });
}

/// A scan that is dropped while workers are still tearing down ends them shortly after; it
/// does not wait for their limit.
#[cfg(target_os = "windows")]
#[test]
fn a_dropped_scan_job_leaves_no_worker_behind() {
    deadline("a_dropped_scan_job_leaves_no_worker_behind", |_at| {
        use hyperion_plugin_host::scan::{ScanJob, ScanPlan, TeardownReaper};

        let plugins = plugin_folder("job_drop");
        std::fs::copy(fixture(FULL), plugins.join("Vendor").join("Other.vst3")).unwrap();
        let mut plan = ScanPlan::with_folders(vec![plugins]);
        plan.jobs = 1;
        // One worker may tear down at a time and none is ended by the limit within the test:
        // the scan stops at the second module, waiting for the first one's worker.
        let reaper = TeardownReaper::with_limits(Duration::from_secs(600), 1);
        let hanging = scanner("job_drop")
            .with_reaper(reaper.clone())
            .with_env(MISBEHAVE, "hang-exit");
        let job = ScanJob::start(hanging, plan, None).unwrap();
        let start = std::time::Instant::now();
        while reaper.lingering() == 0 {
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "no worker answered"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(!job.is_done(), "the scan waits for room");
        drop(job);
        let dropped = std::time::Instant::now();
        while reaper.lingering() > 0 {
            assert!(
                dropped.elapsed() < Duration::from_secs(30),
                "workers left after the drop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// Environment variable that makes [`orphan_helper`] run: the file it names gets the worker's
/// process id.
const ORPHAN_HELPER: &str = "HYPERION_TEST_ORPHAN_HELPER";

/// Not a test of its own: the host process of [`no_worker_outlives_its_host`]. It starts a scan
/// whose worker hangs and waits for it until it is killed.
#[test]
#[ignore = "helper process of no_worker_outlives_its_host"]
fn orphan_helper() {
    let Some(pid_file) = std::env::var_os(ORPHAN_HELPER) else {
        return;
    };
    let bundle = make_bundle("orphan", "HyperionTest");
    let hanging = scanner("orphan")
        .with_env(MISBEHAVE, "hang")
        .with_env("HYPERION_TEST_VST3_PID_FILE", pid_file)
        .with_timeouts(Duration::from_secs(600), Duration::from_secs(600));
    let _ = scan(&hanging, &bundle);
}

/// A host that is killed mid-scan (no destructor, no `end_all`) leaves no worker behind: the
/// job object ends it.
#[cfg(windows)]
#[test]
fn no_worker_outlives_its_host() {
    deadline("no_worker_outlives_its_host", |_at| {
        use std::time::Instant;
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        let alive = |pid: u32| -> bool {
            // SAFETY: plain Win32 queries; the handle is closed before returning.
            unsafe {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if process.is_null() {
                    return false;
                }
                let mut code = 0u32;
                let ok = GetExitCodeProcess(process, &raw mut code);
                CloseHandle(process);
                ok != 0 && code == STILL_ACTIVE.cast_unsigned()
            }
        };

        let pid_file = scratch("orphan_parent").join("worker.pid");
        let _ = std::fs::remove_file(&pid_file);
        let mut host = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["orphan_helper", "--exact", "--ignored", "--test-threads=1"])
            .env(ORPHAN_HELPER, &pid_file)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "the worker never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(alive(pid), "the worker hangs while its host runs");

        // As abrupt as a crash: nothing of the host runs any more.
        host.kill().unwrap();
        host.wait().unwrap();
        let killed = Instant::now();
        while alive(pid) {
            assert!(
                killed.elapsed() < Duration::from_secs(2),
                "the worker outlived its host"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}
