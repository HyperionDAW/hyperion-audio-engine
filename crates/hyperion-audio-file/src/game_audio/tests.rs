#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp
)]

use super::*;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("hyperion_game_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn ramp(channels: usize, frames: usize) -> AudioBuffer {
    let mut b = AudioBuffer::new(channels, frames);
    b.set_frames(frames);
    for ch in 0..channels {
        for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
            *s = ((i % 97) as f32 / 97.0 - 0.5) * (0.4 - 0.1 * ch as f32);
        }
    }
    b
}

fn decode(path: &Path) -> (crate::AudioFileInfo, AudioBuffer) {
    let mut d = crate::open(path).unwrap();
    let info = d.info().clone();
    let frames = info.frames.unwrap() as usize;
    let mut b = AudioBuffer::new(usize::from(info.channels), frames);
    b.set_frames(frames);
    let mut got = 0;
    while got < frames {
        let mut v = b.view_mut();
        let mut part = v.slice_mut(got..frames);
        let n = d.read(&mut part).unwrap();
        assert!(n > 0);
        got += n;
    }
    (info, b)
}

fn wav_only() -> GameExportOptions {
    GameExportOptions {
        title: "Level 1".to_owned(),
        ogg: false,
        bit_depth: 32,
        loop_start_seconds: 0.25,
        loop_end_seconds: 1.0,
        sample_rate: 8_000,
        ..GameExportOptions::default()
    }
}

#[test]
fn identifiers_are_engine_safe() {
    assert_eq!(identifier("My Song!"), "my_song");
    assert_eq!(identifier("  Boss -- Theme  "), "boss_theme");
    assert_eq!(identifier("1st Level"), "loop_1st_level");
    assert_eq!(identifier("Çay__x"), "ay_x");
    assert_eq!(identifier("!!!"), "loop_");
}

#[test]
fn glue_files_match_the_legacy_text() {
    assert_eq!(
        godot_ogg_import(1.5, 128.0, 3),
        "[remap]\n\nimporter=\"oggvorbisstr\"\ntype=\"AudioStreamOggVorbis\"\n\n[params]\n\n\
         loop=true\nloop_offset=1.500000\nbpm=128.000\nbeat_count=0\nbar_beats=3\n"
    );
    let cs = unity_loop_script(12_000, 96_000);
    assert!(cs.contains("    public int loopStartSamples = 12000;\n"));
    assert!(cs.contains("    public int loopEndSamples = 96000;\n"));
    assert!(cs.contains("public class HyperionLoop : MonoBehaviour\n{\n"));
    assert!(cs.ends_with("        last = source.timeSamples;\n    }\n}\n"));
    let gml = game_maker_loop_script("level_1", 0.25, 2.0);
    assert!(gml.contains("function hyperion_loop_level_1(_sound)\n{\n"));
    assert!(gml.contains("    audio_sound_loop_start(_sound, 0.250000);\n"));
    assert!(gml.contains("    audio_sound_loop_end(_sound, 2.000000);\n"));
}

#[test]
fn manifest_escapes_and_lists_loops() {
    let files = [ManifestFile {
        path: "Stems/Bass \"low\".wav".to_owned(),
        role: "stem",
        track: "Bass".to_owned(),
        channels: 2,
        sample_rate: 48_000,
        length_samples: 96_000,
        loop_region: Some(LoopRegion {
            start: 24_000,
            end: 96_000,
        }),
    }];
    let j = manifest_json("A\\B", 120.0, 6, 8, "", &files);
    assert!(j.starts_with(
        "{\"format\":\"hyperion-game-audio/1\",\"generator\":\"HyperION DAW\",\"title\":\"A\\\\B\""
    ));
    assert!(j.contains("\"timeSignature\":[6,8]"));
    assert!(!j.contains("\"key\""));
    assert!(j.contains("\"path\":\"Stems/Bass \\\"low\\\".wav\""));
    assert!(j.contains("\"loop\":{\"startSamples\":24000,\"endSamples\":96000,\"startSeconds\":0.5,\"endSeconds\":2}"));
    assert!(j.ends_with("\"states\":[],\"layers\":[],\"transitions\":[]}"));
}

#[test]
fn today_is_an_iso_date() {
    let d = today();
    assert_eq!(d.len(), 10);
    assert_eq!(&d[4..5], "-");
    assert_eq!(&d[7..8], "-");
    assert!(d[..4].parse::<u32>().unwrap() >= 2024);
}

#[test]
fn wav_pack_folds_the_tail_and_carries_the_loop() {
    let parent = dir("wav");
    let opts = wav_only();
    // 1.5 s rendered: loop [2000, 8000) plus a 4000-frame tail; mono, so it is duplicated.
    let music = ramp(1, 12_000);
    let report = write_game_pack(
        &parent,
        &opts,
        Some(&music.view()),
        &[],
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(!report.cancelled);
    assert_eq!(report.folder, parent.join("Level 1 - Game Audio"));
    let names: Vec<_> = report
        .files
        .iter()
        .map(|p| {
            p.strip_prefix(&report.folder)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    assert_eq!(
        names,
        [
            "Level 1.wav",
            "Unity/HyperionLoop.cs",
            "GameMaker/hyperion_loops.gml",
            "game_audio.json"
        ]
    );
    let (info, pcm) = decode(&report.folder.join("Level 1.wav"));
    assert_eq!(info.channels, 2);
    assert_eq!(info.sample_rate, 8_000);
    assert_eq!(info.frames, Some(8_000));
    assert_eq!(
        info.metadata.loops,
        [LoopRegion {
            start: 2_000,
            end: 8_000
        }]
    );
    let src = music.channel(0);
    for ch in 0..2 {
        let out = pcm.channel(ch);
        assert_eq!(out[1_999], src[1_999]);
        assert_eq!(out[2_000], src[2_000] + src[8_000]);
        assert_eq!(out[5_999], src[5_999] + src[11_999]);
        assert_eq!(out[6_000], src[6_000]);
    }
    let cs = std::fs::read_to_string(report.folder.join("Unity/HyperionLoop.cs")).unwrap();
    assert!(cs.contains("loopStartSamples = 2000;"));
    let gml = std::fs::read_to_string(report.folder.join("GameMaker/hyperion_loops.gml")).unwrap();
    assert_eq!(gml.matches("function hyperion_loop_level_1(").count(), 1);
    let json = std::fs::read_to_string(report.folder.join("game_audio.json")).unwrap();
    assert!(json.contains("\"path\": \"Level 1.wav\",\r\n      \"role\": \"music\",\r\n      \"channels\": 2,\r\n      \"sampleRate\": 8000.0,\r\n      \"lengthSamples\": 8000"));
    // No temporaries left behind.
    let stray: Vec<_> = std::fs::read_dir(&report.folder)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .collect();
    assert!(stray.is_empty());
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn stems_get_unique_legal_names_and_folders_are_numbered() {
    let parent = dir("stems");
    let opts = GameExportOptions {
        unity: false,
        game_maker: true,
        ..wav_only()
    };
    let a = ramp(2, 9_000);
    let b = ramp(1, 4_000); // shorter than the loop end: padded with silence
    let stems = [
        GameStem {
            name: "Bass",
            audio: a.view(),
        },
        GameStem {
            name: "bass",
            audio: b.view(),
        },
        GameStem {
            name: "Le/ad:",
            audio: a.view(),
        },
        GameStem {
            name: " ",
            audio: a.view(),
        },
    ];
    let mut seen = Vec::new();
    let first = write_game_pack(
        &parent,
        &opts,
        None,
        &stems,
        |p| seen.push(p),
        &AtomicBool::new(false),
    )
    .unwrap();
    for f in [
        "Stems/Bass.wav",
        "Stems/bass 2.wav",
        "Stems/Lead.wav",
        "Stems/Track.wav",
    ] {
        assert!(first.folder.join(f).is_file(), "{f}");
    }
    let (info, pcm) = decode(&first.folder.join("Stems/bass 2.wav"));
    assert_eq!(info.frames, Some(8_000));
    assert!(pcm.channel(1)[4_000..].iter().all(|&s| s == 0.0));
    assert_eq!(seen.last().copied(), Some(1.0));
    assert!(seen.windows(2).all(|w| w[0] <= w[1]));
    let json = std::fs::read_to_string(first.folder.join("game_audio.json")).unwrap();
    assert!(json.contains("\"path\": \"Stems/bass 2.wav\",\r\n      \"role\": \"stem\",\r\n      \"track\": \"bass 2\""));
    let gml = std::fs::read_to_string(first.folder.join("GameMaker/hyperion_loops.gml")).unwrap();
    assert!(gml.contains("hyperion_loop_level_1_bass_2("));
    let second = write_game_pack(
        &parent,
        &opts,
        None,
        &stems[..1],
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(second.folder, parent.join("Level 1 - Game Audio (2)"));
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn bad_settings_fail_before_anything_is_written() {
    let parent = dir("bad");
    let music = ramp(2, 1_000);
    let none = GameExportOptions {
        wav: false,
        ogg: false,
        vgm: false,
        ..wav_only()
    };
    let cancel = AtomicBool::new(false);
    assert!(matches!(
        write_game_pack(&parent, &none, Some(&music.view()), &[], |_| {}, &cancel),
        Err(AudioFileError::InvalidConfig(_))
    ));
    for (start, end) in [
        (1.0, 1.0),
        (2.0, 1.0),
        (-1.0, 1.0),
        (0.0, f64::NAN),
        (0.0, 1.0e9),
    ] {
        let o = GameExportOptions {
            loop_start_seconds: start,
            loop_end_seconds: end,
            ..wav_only()
        };
        assert!(
            matches!(
                write_game_pack(&parent, &o, Some(&music.view()), &[], |_| {}, &cancel),
                Err(AudioFileError::InvalidConfig(_))
            ),
            "{start}..{end}"
        );
    }
    let bits = GameExportOptions {
        bit_depth: 12,
        ..wav_only()
    };
    assert!(matches!(
        write_game_pack(&parent, &bits, Some(&music.view()), &[], |_| {}, &cancel),
        Err(AudioFileError::InvalidConfig(_))
    ));
    // Nothing left: the bit-depth failure removed the folder it had created.
    assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn cancel_removes_the_folder() {
    let parent = dir("cancel");
    let music = ramp(2, 9_000);
    let r = write_game_pack(
        &parent,
        &wav_only(),
        Some(&music.view()),
        &[GameStem {
            name: "A",
            audio: music.view(),
        }],
        |_| {},
        &AtomicBool::new(true),
    )
    .unwrap();
    assert!(r.cancelled);
    assert!(r.files.is_empty());
    assert!(!r.folder.exists());
    let _ = std::fs::remove_dir_all(&parent);
}

#[cfg(not(feature = "vorbis"))]
#[test]
fn ogg_without_the_vorbis_feature_is_reported_and_cleaned_up() {
    let parent = dir("noogg");
    let music = ramp(2, 9_000);
    let o = GameExportOptions {
        ogg: true,
        ..wav_only()
    };
    assert!(matches!(
        write_game_pack(
            &parent,
            &o,
            Some(&music.view()),
            &[],
            |_| {},
            &AtomicBool::new(false)
        ),
        Err(AudioFileError::UnsupportedFormat(_))
    ));
    assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&parent);
}

#[cfg(feature = "vorbis")]
#[test]
fn ogg_pack_has_loop_comments_and_a_godot_import() {
    let parent = dir("ogg");
    let music = ramp(2, 12_000);
    let o = GameExportOptions {
        ogg: true,
        bpm: 90.0,
        numerator: 3,
        ..wav_only()
    };
    let r = write_game_pack(
        &parent,
        &o,
        Some(&music.view()),
        &[],
        |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let import = std::fs::read_to_string(r.folder.join("Level 1.ogg.import")).unwrap();
    assert_eq!(
        import,
        super::legacy_text::crlf(&godot_ogg_import(0.25, 90.0, 3))
    );
    let (info, _) = decode(&r.folder.join("Level 1.ogg"));
    assert_eq!(
        info.metadata.loops,
        [LoopRegion {
            start: 2_000,
            end: 8_000
        }]
    );
    assert!(
        info.metadata
            .tags
            .iter()
            .any(|(k, v)| k == "TITLE" && v == "Level 1")
    );
    let json = std::fs::read_to_string(r.folder.join("game_audio.json")).unwrap();
    let ogg_at = json.find("\"Level 1.ogg\"").unwrap();
    assert!(ogg_at < json.find("\"Level 1.wav\"").unwrap());
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn vgm_only_pack_writes_the_chip_file_and_manifest() {
    let parent = dir("vgm");
    let o = GameExportOptions {
        wav: false,
        ogg: false,
        vgm: true,
        vgm_date: Some("2026-11-15".to_owned()),
        ..wav_only()
    };
    let r = write_game_pack(&parent, &o, None, &[], |_| {}, &AtomicBool::new(false)).unwrap();
    let names: Vec<_> = r
        .files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["Level 1.vgm", "game_audio.json"]);
    assert_eq!(r.warnings.len(), 1, "silent VGM is reported");
    let bytes = std::fs::read(r.folder.join("Level 1.vgm")).unwrap();
    let h = vgm::read_header(&bytes).unwrap();
    assert_eq!(h.total_samples, 44_100);
    assert_eq!(h.loop_samples, 44_100 - 11_025);
    let json = std::fs::read_to_string(r.folder.join("game_audio.json")).unwrap();
    assert!(json.contains("\"role\": \"vgm\",\r\n      \"channels\": 1,\r\n      \"sampleRate\": 44100.0,\r\n      \"lengthSamples\": 44100,\r\n      \"loop\": {\r\n        \"startSamples\": 11025"));
    let _ = std::fs::remove_dir_all(&parent);
}

/// Replays the VGM data stream: per-channel attenuation over time, `(sample, channel, att)`.
fn replay(bytes: &[u8]) -> (Vec<(u64, usize, u8)>, u64) {
    let mut out = Vec::new();
    let mut at = 0x40;
    let mut now = 0_u64;
    loop {
        match bytes[at] {
            0x50 => {
                let b = bytes[at + 1];
                if b & 0x90 == 0x90 {
                    out.push((now, usize::from((b >> 5) & 3), b & 0x0f));
                }
                at += 2;
            }
            0x61 => {
                now += u64::from(u16::from_le_bytes([bytes[at + 1], bytes[at + 2]]));
                at += 3;
            }
            c @ 0x70..=0x7f => {
                now += u64::from(c - 0x6f);
                at += 1;
            }
            0x66 => return (out, now),
            c => panic!("unexpected command {c:#x}"),
        }
    }
}

fn att_at(events: &[(u64, usize, u8)], ch: usize, sample: u64) -> u8 {
    events
        .iter()
        .rfind(|&&(t, c, _)| c == ch && t <= sample)
        .map_or(0x0f, |e| e.2)
}

fn note(start: f64, end: f64, key: u8) -> vgm::Note {
    vgm::Note {
        start,
        end,
        key,
        velocity: 127,
        drum: false,
    }
}

#[test]
fn vgm_header_and_loop_point_are_consistent() {
    let notes = [note(0.0, 0.5, 60), note(0.5, 1.5, 64)];
    let f = vgm::build(&notes, 2.0, Some(1.0), &vgm::Info::default());
    let h = vgm::read_header(&f.bytes).unwrap();
    assert!(h.size_ok && h.gd3);
    assert_eq!(h.version, 0x150);
    assert_eq!(h.psg_clock, vgm::PSG_CLOCK);
    assert_eq!(h.total_samples, 88_200);
    assert_eq!(h.loop_samples, 44_100);
    assert_eq!(
        (f.total_samples, f.loop_samples, f.dropped_notes),
        (88_200, 44_100, 0)
    );
    // The loop starts with a full chip-state rewrite (PSG writes) while note 2 sounds.
    let lo = h.loop_offset as usize;
    assert_eq!(f.bytes[lo], 0x50);
    let (events, end) = replay(&f.bytes);
    assert_eq!(end, 88_200);
    let restored: Vec<_> = events.iter().filter(|e| e.0 == 44_100).collect();
    assert!(
        restored.iter().any(|&&(_, ch, att)| ch == 0 && att == 0),
        "note 2 is restored at the loop point"
    );
    assert_eq!(att_at(&events, 0, 70_000), 0x0f, "note 2 ended at 1.5 s");
    // No loop.
    let plain = vgm::build(&notes, 2.0, None, &vgm::Info::default());
    let ph = vgm::read_header(&plain.bytes).unwrap();
    assert_eq!((ph.loop_offset, ph.loop_samples), (0, 0));
}

#[test]
fn vgm_voice_stealing_keeps_the_newer_note() {
    // Three notes fill the chip; the fourth steals voice 0 at the same sample and lasts longer.
    let notes = [
        note(0.0, 1.0, 60),
        note(0.0, 1.0, 64),
        note(0.0, 1.0, 67),
        note(0.0, 2.0, 72),
    ];
    let f = vgm::build(&notes, 3.0, None, &vgm::Info::default());
    assert_eq!(f.dropped_notes, 1);
    let (events, _) = replay(&f.bytes);
    // The stolen note's off at 1 s must not silence the newer note (it runs until 2 s).
    assert_eq!(att_at(&events, 0, 66_150), 0);
    assert_eq!(att_at(&events, 0, 90_000), 0x0f);
    assert_eq!(att_at(&events, 1, 66_150), 0x0f);
}

#[test]
fn vgm_drums_use_the_noise_channel() {
    let mut d = note(0.5, 0.6, 36);
    d.drum = true;
    let mut d2 = d;
    d2.start = 0.53;
    let f = vgm::build(&[d, d2], 1.0, None, &vgm::Info::default());
    let (events, _) = replay(&f.bytes);
    assert_eq!(att_at(&events, 3, 22_050), 0);
    // The first hit's off (0.56 s) does not cut the second (until 0.59 s).
    assert_eq!(att_at(&events, 3, 25_000), 0);
    assert_eq!(att_at(&events, 3, 26_500), 0x0f);
}

#[test]
fn vgm_tables_follow_the_chip() {
    assert_eq!(vgm::period_for(69), 254); // 3579545 / (32 * 440)
    // Below the chip's range: moved up an octave until the period fits 10 bits.
    assert!(vgm::period_for(0) <= 1023);
    assert!(vgm::period_for(0) > 511);
    assert_eq!(vgm::attenuation_for(127), 0);
    assert_eq!(vgm::attenuation_for(1), 12);
    assert_eq!(vgm::attenuation_for(0), 12);
}

#[test]
fn vgm_header_rejects_garbage() {
    assert!(vgm::read_header(b"").is_none());
    assert!(vgm::read_header(&[0_u8; 0x40]).is_none());
    let f = vgm::build(&[], 0.1, Some(0.0), &vgm::Info::default());
    let mut cut = f.bytes.clone();
    cut.truncate(0x40);
    let h = vgm::read_header(&cut).unwrap();
    assert!(!h.size_ok && !h.gd3);
    // A GD3 pointer far past the end is not followed.
    let mut bad = f.bytes;
    bad[0x14..0x18].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(!vgm::read_header(&bad).unwrap().gd3);
}

// ---- Byte parity with the legacy export --------------------------------------------------------
// `legacy/*.hex`: black-box output of the legacy game export code
// built on Linux; text files are byte for byte as that build wrote them.

fn legacy(hex: &str) -> Vec<u8> {
    let digits: Vec<u8> = hex.bytes().filter(u8::is_ascii_hexdigit).collect();
    digits
        .chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn glue_files_are_saved_byte_identical_to_the_legacy_export() {
    use super::legacy_text::crlf;
    assert_eq!(
        crlf(&unity_loop_script(2_000, 8_000)).into_bytes(),
        legacy(include_str!("legacy/unity.hex"))
    );
    assert_eq!(
        crlf(&godot_ogg_import(0.25, 120.0, 4)).into_bytes(),
        legacy(include_str!("legacy/godot.hex"))
    );
    let gml = format!(
        "{}\n{}\n",
        game_maker_loop_script("level_1", 0.25, 2.0),
        game_maker_loop_script("level_1_bass", 0.0, 1.0 / 3.0)
    );
    assert_eq!(
        crlf(&gml).into_bytes(),
        legacy(include_str!("legacy/gml.hex"))
    );
    assert_eq!(crlf("a\nb\r\nc\rd\n\n"), "a\r\nb\r\nc\rd\r\n\r\n");
}

#[test]
fn the_manifest_is_saved_byte_identical_to_the_legacy_export() {
    let looped = |start, end| Some(LoopRegion { start, end });
    let files = [
        ManifestFile {
            path: "Level 1.wav".to_owned(),
            role: "music",
            track: String::new(),
            channels: 2,
            sample_rate: 48_000,
            length_samples: 96_000,
            loop_region: looped(24_000, 96_000),
        },
        ManifestFile {
            path: "Stems/Bass \"Low\".ogg".to_owned(),
            role: "stem",
            track: "Bass \"Low\"".to_owned(),
            channels: 2,
            sample_rate: 44_100,
            length_samples: 88_200,
            loop_region: looped(0, 88_200),
        },
        ManifestFile {
            path: "Level 1.vgm".to_owned(),
            role: "vgm",
            track: String::new(),
            channels: 1,
            sample_rate: 44_100,
            length_samples: 88_200,
            loop_region: None,
        },
    ];
    let text = manifest_text("Level 1", 128.0, 4, 4, "C minor", &files);
    assert_eq!(
        text.into_bytes(),
        legacy(include_str!("legacy/manifest.hex"))
    );
    let escaped = [ManifestFile {
        path: "Stems/Ünï кл.wav".to_owned(),
        role: "stem",
        track: "Ü\tк/\\\u{1}\n".to_owned(),
        channels: 2,
        sample_rate: 44_100,
        length_samples: 12_345,
        loop_region: looped(1_000, 12_345),
    }];
    let text = manifest_text("Tïtle", 120.25, 7, 8, "F♯ minor", &escaped);
    assert_eq!(
        text.into_bytes(),
        legacy(include_str!("legacy/manifest3.hex"))
    );
}

#[test]
fn json_numbers_follow_the_legacy_writer() {
    use hyperion_compat::json::{JsonLayout, to_string};
    use hyperion_compat::var::Datum;
    let json_double = |v: f64| to_string(&Datum::Double(v), &JsonLayout::one_line(15));
    // (value, legacy text), from the same black-box build.
    for (v, text) in [
        (0.0, "0.0"),
        (48_000.0, "48000.0"),
        (-0.5, "-0.5"),
        (1.0 / 3.0, "0.333333333333333"),
        (2.0 / 3.0, "0.666666666666667"),
        (100.0 / 3.0, "33.333333333333336"),
        (123_456.789_012_345_6, "123456.789012345601805"),
        (0.1 + 0.2, "0.3"),
        (1.0e-5, "1.0e-5"),
        (1.5e-5, "0.000015"),
        (1.0 / 48_000.0, "0.000020833333333"),
        // 9.99 * 10^-7 as the probe computed it (one ulp below the literal 9.99e-7).
        (
            f64::from_bits(0x3eb0_c2ac_1dbb_e3d7),
            "9.989999999999999e-7",
        ),
        (999_000.0, "999000.0"),
        (1.0e6, "1.0e6"),
        (12_345_678.9, "1.23456789e7"),
        (1.0e14 + 0.3, "1.000000000000003e14"),
        (1.0e15 + 0.3, "1.0e15"),
        (1.0e21, "1.0e21"),
    ] {
        assert_eq!(json_double(v), text, "{v:e}");
    }
}

#[test]
fn vgm_files_are_byte_identical_to_the_legacy_writer() {
    let notes = [
        vgm::Note {
            start: 0.0,
            end: 0.5,
            key: 60,
            velocity: 100,
            drum: false,
        },
        vgm::Note {
            start: 0.25,
            end: 1.0,
            key: 64,
            velocity: 80,
            drum: false,
        },
        vgm::Note {
            start: 0.5,
            end: 1.5,
            key: 67,
            velocity: 127,
            drum: false,
        },
        vgm::Note {
            start: 0.75,
            end: 1.25,
            key: 72,
            velocity: 40,
            drum: false,
        },
        vgm::Note {
            start: 1.0,
            end: 1.1,
            key: 36,
            velocity: 100,
            drum: true,
        },
        vgm::Note {
            start: 1.2,
            end: 1.9,
            key: 40,
            velocity: 1,
            drum: false,
        },
    ];
    let info = vgm::Info {
        title: "Level 1".to_owned(),
        game: "Level 1".to_owned(),
        date: "2026-12-06".to_owned(),
        notes: "SN76489 arrangement of the instrument tracks".to_owned(),
        ..vgm::Info::default()
    };
    let looped = vgm::build(&notes, 2.0, Some(0.5), &info);
    assert_eq!(
        (
            looped.total_samples,
            looped.loop_samples,
            looped.dropped_notes
        ),
        (88_200, 66_150, 0)
    );
    assert_eq!(looped.bytes, legacy(include_str!("legacy/vgm_loop.hex")));
    let from_zero = vgm::build(&notes, 2.0, Some(0.0), &info);
    assert_eq!(from_zero.loop_samples, 88_200);
    assert_eq!(from_zero.bytes, legacy(include_str!("legacy/vgm_zero.hex")));
    let silent = vgm::build(&[], 1.0, None, &info);
    assert_eq!((silent.total_samples, silent.loop_samples), (44_100, 0));
    assert_eq!(silent.bytes, legacy(include_str!("legacy/vgm_none.hex")));
}

/// The pack's file names, pinned against the outputs of the function before it called the shared
/// 1.x rule (recorded by compiling the old function on its own). Ordinary names, Windows-reserved
/// characters, control characters, trimming, the empty fallback and unicode come out the same.
#[test]
fn legal_file_names_keep_their_recorded_results() {
    let same = |name: &str, want: &str| assert_eq!(legal_file_name(name, "FB"), want, "{name:?}");
    same("My Song", "My Song");
    same("Track 01 - Drums (live)", "Track 01 - Drums (live)");
    same("a\"b\\c/d:e*f?g<h>i|j", "abcdefghij");
    same("tab\there\nnl\u{7}bell", "tabherenlbell");
    same("  name.  ", "name");
    same("name...", "name");
    same("<>:*", "FB");
    same("", "FB");
    same("   ", "FB");
    same("...", "FB");
    same("a  b", "a  b");
    same("\u{a0}name\u{a0}", "name");
    same(
        "Caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{f1} \u{1f3b5} \u{dc}n\u{ef}code",
        "Caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{f1} \u{1f3b5} \u{dc}n\u{ef}code",
    );
    // Length: 128 characters stay, longer names are cut to 128 (old and new agree).
    same(&"e".repeat(128), &"e".repeat(128));
    same(&"e".repeat(129), &"e".repeat(128));
    same(&"x".repeat(200), &"x".repeat(128));
    same(&"\u{e9}".repeat(150), &"\u{e9}".repeat(128));
    same(&format!("{}.", "z".repeat(127)), &"z".repeat(127));
    // The 128th character is a space, trimmed off.
    same(&format!("{} tail", "q".repeat(127)), &"q".repeat(127));
}

/// The two cases that differ from the function before it used the shared 1.x rule, both in the
/// direction of what 1.x wrote: `# , ; @ ^` are dropped, and a name over 128 characters keeps a
/// short extension.
#[test]
fn legal_file_names_follow_the_shared_1x_rule_where_the_old_copy_differed() {
    // Old result: "a#b,c;d@e^f".
    assert_eq!(legal_file_name("a#b,c;d@e^f", "FB"), "abcdef");
    // Old result: 128 `y` and no extension.
    assert_eq!(
        legal_file_name(&format!("{}.wav", "y".repeat(200)), "FB"),
        format!("{}.wav", "y".repeat(124))
    );
}
