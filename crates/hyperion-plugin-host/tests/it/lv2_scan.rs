//! LV2 scanning through the system's `lilv` (Linux, `lv2-lilv` feature) against the project's
//! Turtle-only fixture bundle `tests/fixtures/lv2/hyperion_test.lv2`. A scan reads Turtle and
//! never loads plug-in code, so the bundle has no binary.

use std::path::PathBuf;

use hyperion_core::{BusInfo, ChannelLayout};
use hyperion_plugin_host::lv2::{Lv2Format, is_lv2_identifier, uri_class_uid};
use hyperion_plugin_host::{PluginCategory, PluginFormat, PluginFormatKind};

const GAIN: &str = "https://hyperion.invalid/test/lv2/gain";
const SYNTH: &str = "https://hyperion.invalid/test/lv2/synth";

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lv2")
}

#[test]
fn a_bundle_scan_reads_uris_names_layouts_classes_and_uis() {
    let format = Lv2Format::new();
    let bundle = fixtures().join("hyperion_test.lv2");
    assert!(format.is_plugin_path(&bundle));
    let mut found = format.scan(&bundle).unwrap();
    found.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(found.len(), 2, "{found:#?}");
    let (gain, synth) = (&found[0], &found[1]);

    assert_eq!(gain.format, PluginFormatKind::Lv2);
    assert_eq!(gain.id, GAIN);
    assert!(is_lv2_identifier(&gain.id));
    assert_eq!(gain.name, "Hyperion Test LV2 Gain");
    assert_eq!(gain.vendor, "Hyperion Tests");
    assert_eq!(gain.category, PluginCategory::Effect);
    // The class label comes from the system's lv2core ("Amplifier Plugin" in LV2 1.18).
    assert_eq!(gain.sub_categories.len(), 1);
    assert!(gain.sub_categories[0].starts_with("Amplifier"), "{gain:?}");
    assert!(gain.has_editor, "X11 UI");
    assert_eq!(gain.path, bundle);
    assert_eq!(
        gain.layout.inputs,
        [
            BusInfo::main("Input", ChannelLayout::from_channel_count(2)),
            BusInfo::aux("Sidechain", ChannelLayout::from_channel_count(1)),
        ]
    );
    assert_eq!(
        gain.layout.outputs,
        [BusInfo::main(
            "Output",
            ChannelLayout::from_channel_count(2)
        )]
    );

    assert_eq!(synth.id, SYNTH);
    assert_eq!(synth.name, "Hyperion Test LV2 Synth");
    assert_eq!(synth.category, PluginCategory::Instrument);
    assert_eq!(synth.sub_categories.len(), 1);
    assert!(
        synth.sub_categories[0].starts_with("Instrument"),
        "{synth:?}"
    );
    assert!(!synth.has_editor);
    assert!(synth.layout.inputs.is_empty(), "MIDI is not an audio bus");
    assert_eq!(
        synth.layout.outputs,
        [BusInfo::main(
            "Output",
            ChannelLayout::from_channel_count(2)
        )]
    );

    // The legacy ids of what the scan found (the URI's string hash below `i32::MAX`).
    assert_ne!(uri_class_uid(&gain.id), uri_class_uid(&synth.id));
    assert!(uri_class_uid(&gain.id) >= 0);
}

#[test]
fn candidates_are_the_uris_and_the_worker_resolves_one() {
    use hyperion_plugin_host::legacy::{CatalogueEntry, XmlTag};
    use hyperion_plugin_host::scan::find_candidates;

    let candidates = find_candidates(&[fixtures()], PluginFormatKind::Lv2);
    assert_eq!(candidates, [PathBuf::from(GAIN), PathBuf::from(SYNTH)]);
    assert!(
        candidates
            .iter()
            .all(|c| { hyperion_plugin_host::scan::is_hostable_path(c, PluginFormatKind::Lv2) })
    );

    // The worker, in its own process, resolves the URI among the standard locations
    // (`LV2_PATH` first, as the legacy worker's world did).
    let worker = crate::rig::examples::executable("scan_worker");
    let out = std::env::temp_dir().join(format!("hyp-lv2-worker-{}.xml", std::process::id()));
    let status = std::process::Command::new(&worker)
        .args([hyperion_plugin_host::scan::WORKER_FLAG, "--format", "LV2"])
        .arg("--plugin")
        .arg(SYNTH)
        .arg("--output")
        .arg(&out)
        .env("LV2_PATH", fixtures())
        .status()
        .unwrap();
    let xml = std::fs::read_to_string(&out).unwrap();
    std::fs::remove_file(&out).unwrap();
    assert!(status.success(), "{status:?}: {xml}");
    let root = XmlTag::parse(&xml).unwrap();
    let entries: Vec<_> = root.tags().filter_map(CatalogueEntry::from_xml).collect();
    assert_eq!(entries.len(), 1, "{xml}");
    let synth = &entries[0];
    assert_eq!(synth.location, SYNTH);
    assert_eq!(synth.format, "LV2");
    assert_eq!(synth.name, "Hyperion Test LV2 Synth");
    assert_eq!(synth.vendor, "Hyperion Tests");
    assert!(synth.category.starts_with("Instrument"), "{synth:?}");
    assert!(synth.instrument);
    assert_eq!(synth.class_uid, uri_class_uid(SYNTH));
    assert_eq!(synth.older_uid, synth.class_uid);
    assert_eq!((synth.inputs, synth.outputs), (0, 2));

    // A URI no bundle there declares: no entry, and the worker says so.
    let out = std::env::temp_dir().join(format!("hyp-lv2-miss-{}.xml", std::process::id()));
    let status = std::process::Command::new(&worker)
        .args([hyperion_plugin_host::scan::WORKER_FLAG, "--format", "LV2"])
        .args([
            "--plugin",
            "https://hyperion.invalid/test/lv2/none",
            "--output",
        ])
        .arg(&out)
        .env("LV2_PATH", fixtures())
        .status()
        .unwrap();
    let xml = std::fs::read_to_string(&out).unwrap();
    std::fs::remove_file(&out).unwrap();
    assert!(!status.success());
    assert!(
        XmlTag::parse(&xml)
            .unwrap()
            .attribute(hyperion_plugin_host::scan::ERROR_ATTRIBUTE)
            .is_some(),
        "{xml}"
    );
}

#[test]
fn a_standard_scan_covers_lv2_here() {
    use hyperion_plugin_host::scan::{ScanPlan, default_formats};
    assert!(default_formats().contains(&PluginFormatKind::Lv2));
    assert!(
        ScanPlan::standard(&[])
            .formats
            .contains(&PluginFormatKind::Lv2)
    );
}

#[test]
fn a_folder_scan_finds_the_bundles_inside_it() {
    let format = Lv2Format::new();
    let mut ids: Vec<String> = format
        .scan(&fixtures())
        .unwrap()
        .into_iter()
        .map(|d| d.id)
        .collect();
    ids.sort();
    assert_eq!(ids, [GAIN, SYNTH]);
}
