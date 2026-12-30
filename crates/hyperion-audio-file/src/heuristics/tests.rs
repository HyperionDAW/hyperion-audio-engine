#![allow(clippy::float_cmp)]

use super::*;

fn tags(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn bpm_numbers_follow_the_legacy_scanner() {
    assert_eq!(first_reasonable_bpm_number("128"), 128.0);
    assert_eq!(first_reasonable_bpm_number("93.5 bpm"), 93.5);
    assert_eq!(first_reasonable_bpm_number("12 then 1000 then 140"), 140.0);
    assert_eq!(first_reasonable_bpm_number("track 07 - 39 - 301"), 0.0);
    // A second '.' ends the number: "120.5.3" reads 120.5.
    assert_eq!(first_reasonable_bpm_number("120.5.3"), 120.5);
    assert_eq!(first_reasonable_bpm_number(""), 0.0);
    assert_eq!(first_reasonable_bpm_number("..."), 0.0);
}

#[test]
fn bpm_near_a_keyword_uses_a_14_18_character_window() {
    assert_eq!(bpm_near_keyword("Funky Loop 128 BPM Cm"), 128.0);
    assert_eq!(bpm_near_keyword("tempo: 90"), 90.0);
    assert_eq!(
        bpm_near_keyword("128 and a lot of other words padding bpm"),
        0.0
    );
    assert_eq!(bpm_near_keyword("no keyword 120"), 0.0);
    // "bpm" wins over "tempo" even when it comes later.
    assert_eq!(bpm_near_keyword("tempo 100 bpm 130"), 100.0);
}

#[test]
fn source_bpm_detection_order() {
    // Tag key first.
    assert_eq!(
        detect_source_bpm("a/b/x.wav", &tags(&[("TBPM", "122")]), None),
        122.0
    );
    assert_eq!(
        detect_source_bpm("x.wav", &tags(&[("comment", "recorded at 99 bpm")]), None),
        99.0
    );
    // A tag key naming bpm wins over the file name.
    assert_eq!(
        detect_source_bpm("pack/loop_140_bpm.wav", &tags(&[("bpm", "100")]), None),
        100.0
    );
    // File + folder name.
    assert_eq!(
        detect_source_bpm("packs/House 124 BPM/kick.wav", &[], None),
        124.0
    );
    assert_eq!(detect_source_bpm("packs/misc/kick.wav", &[], None), 0.0);
}

#[test]
fn factory_index_resolves_by_relative_path_and_name() {
    let csv = "original,x,bpm,new_name\n\
               \"C:\\lib\\HYPERION_ORGANIZED\\Drums\\Loops\\amen.wav\",1,\"136 BPM\",amen_136.wav\n\
               other.wav,1,\"bad\",\n\
               plain.wav,1,98,\n";
    let root = Path::new("/lib/FactorySamples");
    let idx = FactoryBpmIndex::from_csv(root, csv);
    assert_eq!(idx.len(), 3);
    assert_eq!(idx.lookup(&root.join("Drums/Loops/amen.wav")), Some(136.0));
    assert_eq!(idx.lookup(&root.join("Anywhere/AMEN_136.wav")), Some(136.0));
    assert_eq!(idx.lookup(&root.join("x/plain.wav")), Some(98.0));
    assert_eq!(idx.lookup(&root.join("x/unknown.wav")), None);
    assert_eq!(idx.lookup(Path::new("/elsewhere/amen.wav")), None);
    // Used by the detector after the tags and before the names.
    assert_eq!(
        detect_source_bpm(
            &root.join("Drums/Loops/amen.wav").to_string_lossy(),
            &[],
            Some(&idx)
        ),
        136.0
    );
    assert_eq!(
        FactoryBpmIndex::root_of(Path::new("/data/FactorySamples/Drums/a.wav")),
        Some(PathBuf::from("/data/FactorySamples"))
    );
    assert_eq!(
        FactoryBpmIndex::root_of(Path::new("/data/Samples/a.wav")),
        None
    );
}

#[test]
fn factory_index_finds_the_relative_path_after_a_turkish_folder() {
    let csv = "original,x,bpm,new_name\n\
               D:\\Sounds İ\\Hyperion_Organized\\Drums\\amen.wav,1,136,renamed.wav\n";
    let root = Path::new("/lib/FactorySamples");
    let idx = FactoryBpmIndex::from_csv(root, csv);
    assert_eq!(idx.len(), 2);
    assert_eq!(idx.lookup(&root.join("Drums/amen.wav")), Some(136.0));
    assert_eq!(idx.lookup(&root.join("x/renamed.wav")), Some(136.0));
}

#[test]
fn factory_index_reads_a_short_name_after_many_turkish_letters() {
    // More `İ` than the name after the marker has bytes.
    let csv = "original,x,bpm,new_name\n\
               D:/İİİİİİİİ/hyperion_organized/a.wav,1,98,renamed.wav\n";
    let root = Path::new("/lib/FactorySamples");
    let idx = FactoryBpmIndex::from_csv(root, csv);
    assert_eq!(idx.lookup(&root.join("a.wav")), Some(98.0));
}

#[test]
fn factory_index_loads_from_disk_and_tolerates_absence() {
    let dir = std::env::temp_dir().join(format!("hyperion_heur_{}", std::process::id()));
    let root = dir.join("FactorySamples");
    std::fs::create_dir_all(root.join("_Index")).unwrap();
    std::fs::write(
        root.join("_Index/bpm_metadata_resume_report.csv"),
        "a,b,c,d\nx.wav,1,111,x.wav\n",
    )
    .unwrap();
    let idx = FactoryBpmIndex::load(&root);
    assert_eq!(idx.lookup(&root.join("sub/x.wav")), Some(111.0));
    assert!(FactoryBpmIndex::load(&dir.join("nothing")).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn musical_keys_from_text() {
    assert_eq!(musical_key_in_text("Cm"), "C min");
    assert_eq!(musical_key_in_text("F# minor"), "F# min");
    assert_eq!(musical_key_in_text("Bb major"), "Bb maj");
    // Legacy quirk kept on purpose: "sharp"/"flat" become a separate token, so the note alone wins.
    assert_eq!(musical_key_in_text("A sharp minor"), "A");
    assert_eq!(musical_key_in_text("D flat major"), "D");
    assert_eq!(musical_key_in_text("A#m"), "A# min");
    assert_eq!(musical_key_in_text("E min"), "E min");
    assert_eq!(musical_key_in_text("G"), "G");
    assert_eq!(musical_key_in_text("Gmaj"), "G maj");
    assert_eq!(musical_key_in_text("8A"), "8A");
    assert_eq!(musical_key_in_text("loop 12B 128"), "12B");
    assert_eq!(musical_key_in_text("13A"), ""); // not a Camelot number, and "13A" is no note
    assert_eq!(musical_key_in_text("xyz 123 !!"), "");
    // The next token decides the quality when the note stands alone.
    assert_eq!(musical_key_in_text("key_D_minor"), "D min");
}

#[test]
fn key_detection_prefers_tags() {
    assert_eq!(
        detect_musical_key("dir/Cm_loop.wav", &tags(&[("INITIALKEY", "F# min")])),
        "F# min"
    );
    assert_eq!(
        detect_musical_key("dir/Cm_loop.wav", &tags(&[("title", "G")])),
        "C min"
    );
    assert_eq!(detect_musical_key("dir/plain.wav", &[]), "");
}

#[test]
fn loop_lengths_snap_to_common_values_then_grids() {
    // Exactly on a common loop length.
    assert_eq!(snap_detected_tempo_length_beats(8.0), 8.0);
    // Within clamp(1 %, 0.04, 0.18) of a common length: 8 -> tolerance 0.08.
    assert_eq!(snap_detected_tempo_length_beats(7.93), 8.0);
    assert_eq!(snap_detected_tempo_length_beats(8.07), 8.0);
    // 128 -> tolerance clamps at 0.18.
    assert_eq!(snap_detected_tempo_length_beats(128.17), 128.0);
    // Just outside the 0.18 tolerance: the sixteenth grid takes it.
    assert_eq!(snap_detected_tempo_length_beats(128.19), 128.1875);
}

#[test]
fn off_grid_lengths_use_the_beat_grids() {
    // 5.05 is not near a common length; the whole-beat grid takes it (0.05 <= 0.12).
    assert_eq!(snap_detected_tempo_length_beats(5.05), 5.0);
    // 5.45: whole beat would be 5 (0.45 > 0.12); half beat 5.5 (0.05 <= 0.06).
    assert_eq!(snap_detected_tempo_length_beats(5.45), 5.5);
    // 5.27: quarter beat 5.25 (0.02 <= 0.035).
    assert_eq!(snap_detected_tempo_length_beats(5.27), 5.25);
    // 5.07: whole beat 5 (0.07 <= 0.12).
    assert_eq!(snap_detected_tempo_length_beats(5.07), 5.0);
    // 5.19: nothing close enough except the sixteenth grid: 5.1875 (0.0025).
    assert!((snap_detected_tempo_length_beats(5.19) - 5.1875).abs() < 1e-12);
    // 5.155: no grid within tolerance -> unchanged.
    assert_eq!(snap_detected_tempo_length_beats(5.155), 5.155);
    // Never below a sixteenth-note-based floor of 0.25.
    assert_eq!(snap_detected_tempo_length_beats(0.1), 0.25);
    assert_eq!(snap_detected_tempo_length_beats(-3.0), 0.25);
}

#[test]
fn import_lengths() {
    // 4 s at 120 BPM = 8 beats.
    assert_eq!(import_length_beats(4.0, 120.0), 8.0);
    // Unknown tempo: 124 BPM default, floor 0.25.
    assert!((import_length_beats(10.0, 0.0) - 10.0 * 124.0 / 60.0).abs() < 1e-12);
    assert_eq!(import_length_beats(0.01, 0.0), 0.25);
    assert_eq!(detected_tempo_length_beats(4.0, 120.0), 8.0);
    assert_eq!(detected_tempo_length_beats(4.0, 20.0), 0.25); // invalid tempo
    assert_eq!(detected_tempo_length_beats(0.0, 120.0), 0.25);
}

#[test]
fn snapping_is_stable_over_a_table_of_durations() {
    // Idempotent and bounded: snapping a snapped value never moves it, and the result is
    // within the widest tolerance of the input.
    let mut checked = 0;
    for bpm in [60.0, 87.5, 90.0, 100.0, 120.0, 124.0, 128.0, 140.0, 174.0] {
        for tenth_ms in (500..400_000).step_by(1777) {
            let seconds = f64::from(tenth_ms) / 10_000.0;
            let raw = seconds * bpm / 60.0;
            let s = snap_detected_tempo_length_beats(raw);
            assert!(s >= 0.25);
            assert!((s - raw.max(0.25)).abs() <= 0.18 + 1e-9, "{raw} -> {s}");
            assert_eq!(snap_detected_tempo_length_beats(s), s, "{raw} -> {s}");
            checked += 1;
        }
    }
    assert!(checked > 1000);
}

#[test]
fn one_shots_and_algorithms_by_name() {
    assert!(is_likely_one_shot("lib/Kicks/808.wav", "808"));
    assert!(is_likely_one_shot("x/snare_01.wav", "snare_01"));
    assert!(is_likely_one_shot("x/y.wav", "Closed Hat"));
    assert!(!is_likely_one_shot("lib/Kicks/kick_loop.wav", "kick_loop")); // "loop" wins
    assert!(!is_likely_one_shot("x/vocal_acapella.wav", "vocal"));
    assert!(!is_likely_one_shot("x/pad.wav", "pad"));

    assert_eq!(
        recommended_algorithm("x/lead_vox.wav", "lead_vox"),
        StretchHint::VocalMonophonic
    );
    assert_eq!(
        recommended_algorithm("x/speech_vocal.wav", "a"),
        StretchHint::Speech
    );
    assert_eq!(
        recommended_algorithm("x/drum_break.wav", "a"),
        StretchHint::DrumsTransient
    );
    assert_eq!(
        recommended_algorithm("x/warm_pad.wav", "a"),
        StretchHint::Texture
    );
    assert_eq!(
        recommended_algorithm("x/guitar.wav", "a"),
        StretchHint::Polyphonic
    );
}

#[test]
fn tempo_policy_syncs_only_when_asked_and_sensible() {
    let sync = tempo_policy("x/loop.wav", "loop", 4.0, 120.0, 100.0, true).unwrap();
    assert!(sync.bpm_sync);
    assert_eq!(sync.length_beats, 8.0); // measured at the source tempo
    // Not asked: native timing at the project tempo.
    let native = tempo_policy("x/loop.wav", "loop", 4.0, 120.0, 100.0, false).unwrap();
    assert!(!native.bpm_sync);
    assert!((native.length_beats - 4.0 * 100.0 / 60.0).abs() < 1e-12);
    // One-shots and unknown tempo never sync.
    assert!(
        !tempo_policy("x/kick.wav", "kick", 0.5, 120.0, 100.0, true)
            .unwrap()
            .bpm_sync
    );
    assert!(
        !tempo_policy("x/loop.wav", "loop", 4.0, 0.0, 100.0, true)
            .unwrap()
            .bpm_sync
    );
    assert!(tempo_policy("x/loop.wav", "loop", 0.0, 120.0, 100.0, true).is_none());
}
