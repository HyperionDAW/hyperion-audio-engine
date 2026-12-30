//! Frozen outputs: bit-exact regression goldens for results that old projects
//! depend on, so a later optimisation cannot change them unnoticed.
//!
//! Each test renders its cases into a plain text report (floats as IEEE bit patterns in hex,
//! bytes in hex, strings in Rust debug quoting) and compares it line by line with
//! `tests/frozen/<name>.txt`.
//!
//! The files were recorded on Windows; elsewhere an `f64` may differ in its last bits, because
//! `powf` and `ln` of other maths libraries round differently.
//!
//! A golden changes only on purpose: run with `HYP_FROZEN_BLESS=1` to rewrite the files, and say
//! in the commit why the old output may change (old projects will read or sound
//! different).
#![allow(clippy::unwrap_used, clippy::cast_precision_loss, missing_docs)]

use std::fmt::Write as _;
use std::path::PathBuf;

use hyperion_audio_file::Dither;
use hyperion_audio_file::quant::Quantizer;
use hyperion_core::param::ParamRange;
use hyperion_dsp::random::{EXPORT_DITHER_SEED, ExportDither, Lcg48};
use hyperion_midi::smf::{Division, Format, MidiFile, Track, TrackEventKind, meta};
use hyperion_midi_io::ids::number_duplicates;

/// Whether two lines differ only in the last bits of `f64` values (16 hex digits).
fn close(want: &str, got: &str) -> bool {
    let number = |s: &str| {
        (s.len() == 16)
            .then(|| u64::from_str_radix(s, 16).ok())
            .flatten()
    };
    want.split(' ').count() == got.split(' ').count()
        && want.split(' ').zip(got.split(' ')).all(|(w, g)| {
            w == g
                || number(w).zip(number(g)).is_some_and(|(w, g)| {
                    let (w, g) = (f64::from_bits(w), f64::from_bits(g));
                    (w - g).abs() <= 1.0e-12 * w.abs().max(1.0)
                })
        })
}

/// Compares `report` with the golden file `name`, or rewrites it under `HYP_FROZEN_BLESS=1`.
fn check(name: &str, report: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("frozen")
        .join(format!("{name}.txt"));
    if std::env::var_os("HYP_FROZEN_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, report).unwrap();
        return;
    }
    let golden = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "missing golden {} ({err}); record it with HYP_FROZEN_BLESS=1",
            path.display()
        )
    });
    let golden = golden.replace("\r\n", "\n");
    if golden == report {
        return;
    }
    let (mut want, mut got) = (golden.lines(), report.lines());
    for line in 1.. {
        match (want.next(), got.next()) {
            (None, None) => return,
            (Some(w), Some(g)) if w == g || (cfg!(not(windows)) && close(w, g)) => {}
            (w, g) => panic!(
                "{name}: output differs from {} at line {line}\n  golden: {w:?}\n  now:    {g:?}",
                path.display()
            ),
        }
    }
}

fn f64_bits(v: f64) -> String {
    format!("{:016x}", v.to_bits())
}

fn f32_bits(v: f32) -> String {
    format!("{:08x}", v.to_bits())
}

// --- (1) ParamRange::Skewed ---------------------------------------------------------------------

#[test]
fn frozen_param_range_skewed() {
    let centre_skew = ParamRange::exponent_placing_midpoint_at(0.1, 10.0, 1.0);
    // (min, max, skew, symmetric, interval)
    let sets: [(f64, f64, f64, bool, f64); 10] = [
        (0.0, 1.0, 1.0, false, 0.0),
        (20.0, 20000.0, 0.25, false, 0.0),
        (0.1, 10.0, centre_skew, false, 0.0),
        (0.0, 100.0, 0.5, false, 1.0),
        (0.0, 127.0, 3.0, false, 1.0),
        (-24.0, 24.0, 0.5, true, 0.0),
        (-1.0, 1.0, 2.0, true, 0.01),
        (-60.0, 6.0, 0.3, true, 0.0),
        (-12.0, 12.0, 1.0, true, 0.5),
        (-100.0, 100.0, 0.7, false, 0.25),
    ];
    let mut out = String::new();
    writeln!(
        out,
        "exponent_placing_midpoint_at(0.1, 10, 1) {}",
        f64_bits(centre_skew)
    )
    .unwrap();
    for (min, max, skew, symmetric, interval) in sets {
        let range = ParamRange::Skewed {
            min,
            max,
            skew,
            symmetric,
            interval,
        };
        writeln!(
            out,
            "# Skewed min {min} max {max} skew {} symmetric {symmetric} interval {interval}",
            f64_bits(skew)
        )
        .unwrap();
        // to_plain (with snap) over normalized 0..=1 in 64ths and off-grid / out-of-range inputs.
        let mut normals: Vec<f64> = (0..=64).map(|i| f64::from(i) / 64.0).collect();
        normals.extend([
            1.0e-9,
            0.333,
            0.4999,
            0.5001,
            0.999_999,
            -0.1,
            1.1,
            f64::NAN,
        ]);
        for n in normals {
            let plain = range.to_plain(n);
            writeln!(
                out,
                "plain n={} -> {} back {}",
                f64_bits(n),
                f64_bits(plain),
                f64_bits(range.to_normalized(plain))
            )
            .unwrap();
        }
        // to_normalized over the plain range in 64ths and outside it.
        let mut plains: Vec<f64> = (0..=64)
            .map(|i| min + (max - min) * f64::from(i) / 64.0)
            .collect();
        plains.extend([min - 1.0, max + 1.0, (min + max) / 2.0 + 1.0e-7]);
        for p in plains {
            writeln!(
                out,
                "norm p={} -> {}",
                f64_bits(p),
                f64_bits(range.to_normalized(p))
            )
            .unwrap();
        }
    }
    check("param_range_skewed", &out);
}

// --- (2) Standard MIDI File writer ---------------------------------------------------------------

fn midi(status: u8, d1: u8, d2: u8) -> TrackEventKind {
    TrackEventKind::Midi {
        status,
        data1: d1,
        data2: d2,
    }
}

fn hex_lines(out: &mut String, bytes: &[u8]) {
    for chunk in bytes.chunks(32) {
        let line: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        writeln!(out, "{}", line.join(" ")).unwrap();
    }
}

#[test]
fn frozen_smf_writer_bytes() {
    let mut cases: Vec<(&str, MidiFile)> = Vec::new();

    // Format 0 with running status, every channel message kind, metas, SysEx and its own EOT.
    let mut f = MidiFile::new(Format::SingleTrack, Division::Ppq(96));
    let mut t = Track::default();
    t.push(0, TrackEventKind::track_name("Keys"));
    t.push(0, TrackEventKind::tempo(500_000));
    t.push(0, TrackEventKind::time_signature(4, 4));
    t.push(
        0,
        TrackEventKind::Meta {
            kind: meta::KEY_SIGNATURE,
            data: vec![0xFD, 0x01],
        },
    );
    t.push(0, midi(0xC0, 5, 0));
    t.push(0, midi(0x90, 60, 100));
    t.push(0, midi(0x90, 64, 90));
    t.push(0, midi(0x90, 67, 80));
    t.push(48, midi(0x90, 60, 0));
    t.push(48, midi(0x80, 64, 64));
    t.push(48, midi(0x80, 67, 0));
    t.push(96, midi(0xB0, 7, 100));
    t.push(96, midi(0xB0, 10, 64));
    t.push(100, midi(0xE0, 0x00, 0x40));
    t.push(100, midi(0xE0, 0x7F, 0x7F));
    t.push(110, midi(0xD0, 33, 0));
    t.push(110, midi(0xD0, 34, 0));
    t.push(120, midi(0xA0, 60, 12));
    t.push(
        130,
        TrackEventKind::SysEx {
            status: 0xF0,
            data: vec![0x7E, 0x7F, 0x09, 0x01, 0xF7],
        },
    );
    t.push(130, midi(0x90, 72, 1));
    t.push(
        140,
        TrackEventKind::Meta {
            kind: meta::MARKER,
            data: b"Chorus".to_vec(),
        },
    );
    t.push(150, midi(0x90, 72, 0));
    t.push(384, TrackEventKind::end_of_track());
    f.tracks.push(t);
    cases.push(("format0_running_status_meta_sysex", f));

    // No end-of-track event: the writer appends one.
    let mut f = MidiFile::new(Format::SingleTrack, Division::Ppq(480));
    let mut t = Track::default();
    t.push(0, midi(0x91, 36, 127));
    t.push(240, midi(0x81, 36, 0));
    t.push(1000, midi(0x91, 38, 127));
    f.tracks.push(t);
    cases.push(("missing_end_of_track", f));

    // Format 1, conductor track plus two tracks, legacy time signature bytes, port metas,
    // variable-length deltas of 1..4 bytes, a running status broken by a meta.
    let mut f = MidiFile::new(Format::MultiTrack, Division::Ppq(960));
    let mut conductor = Track::default();
    conductor.push(0, TrackEventKind::track_name("Tempo"));
    conductor.push(0, TrackEventKind::tempo(461_538));
    conductor.push(0, TrackEventKind::time_signature_legacy(3, 4));
    conductor.push(3840, TrackEventKind::tempo(600_000));
    conductor.push(3840, TrackEventKind::time_signature_with(7, 8, 12, 8));
    conductor.push(200_000, TrackEventKind::tempo(20_000_000));
    conductor.push(200_000, TrackEventKind::end_of_track());
    let mut a = Track::default();
    a.push(0, TrackEventKind::track_name("Bass"));
    a.push(0, TrackEventKind::port(1));
    a.push(127, midi(0x92, 40, 100));
    a.push(128, midi(0x92, 40, 0));
    a.push(16_383, midi(0x92, 41, 100));
    a.push(
        16_384,
        TrackEventKind::Meta {
            kind: meta::TEXT,
            data: b"cue".to_vec(),
        },
    );
    a.push(16_385, midi(0x92, 41, 0));
    a.push(2_097_151, midi(0x92, 43, 99));
    a.push(2_097_152, midi(0x92, 43, 0));
    let mut b = Track::default();
    b.push(0, TrackEventKind::track_name("Drums \u{e9}"));
    b.push(0, midi(0x99, 36, 120));
    b.push(0, midi(0x99, 42, 80));
    b.push(120, midi(0x89, 36, 0));
    b.push(120, midi(0x89, 42, 0));
    b.push(120, TrackEventKind::end_of_track());
    f.tracks.extend([conductor, a, b, Track::default()]);
    cases.push(("format1_multitrack", f));

    // A gap longer than one variable-length quantity (gap filler), and SMPTE division.
    let mut f = MidiFile::new(
        Format::MultiSong,
        Division::Smpte {
            fps: 25,
            ticks_per_frame: 40,
        },
    );
    let mut t = Track::default();
    t.push(0, midi(0x90, 60, 64));
    t.push(0x0FFF_FFFF + 10, midi(0x90, 60, 0));
    f.tracks.push(t);
    cases.push(("gap_filler_smpte", f));

    let mut out = String::new();
    for (name, file) in &cases {
        let bytes = file.write();
        writeln!(out, "# {name} ({} bytes)", bytes.len()).unwrap();
        hex_lines(&mut out, &bytes);
        let strict = file.try_write().unwrap();
        assert_eq!(strict, bytes, "{name}: try_write differs from write");
    }
    check("smf_writer_bytes", &out);
}

// --- (3) MIDI port id duplicate numbering ---------------------------------------------------------

#[test]
fn frozen_midi_port_duplicate_names() {
    let inputs: [&[&str]; 4] = [
        &["Port", "Port", "Port"],
        &["A", "B", "A", "a", "B", "A", "A-2", "A-2"],
        &["", "", " x", "x", "x "],
        &[
            "USB MIDI \u{e7}",
            "USB MIDI \u{e7}",
            "Loop",
            "USB MIDI \u{e7}",
        ],
    ];
    let mut out = String::new();
    for names in inputs {
        let mut list: Vec<String> = names.iter().map(|s| (*s).to_owned()).collect();
        number_duplicates(&mut list);
        writeln!(out, "{names:?} -> {list:?}").unwrap();
    }
    check("midi_port_duplicate_names", &out);
}

// --- (5) Lcg48 and the export TPDF dither ----------------------------------------------------

#[test]
fn frozen_lcg48_draws() {
    let seeds: [i64; 7] = [0, 1, 42, -1, 0x1_2345_6789, EXPORT_DITHER_SEED, i64::MIN];
    let mut out = String::new();
    for seed in seeds {
        writeln!(out, "# seed {seed}").unwrap();
        let mut r = Lcg48::new(seed);
        let ints: Vec<String> = (0..16).map(|_| r.next_int().to_string()).collect();
        writeln!(out, "next_int {}", ints.join(" ")).unwrap();
        let mut r = Lcg48::new(seed);
        let floats: Vec<String> = (0..16).map(|_| f32_bits(r.next_float())).collect();
        writeln!(out, "next_float {}", floats.join(" ")).unwrap();
        let mut r = Lcg48::new(seed);
        let doubles: Vec<String> = (0..8).map(|_| f64_bits(r.next_double())).collect();
        writeln!(out, "next_double {}", doubles.join(" ")).unwrap();
        // Interleaved, as callers mix them on one generator.
        let mut r = Lcg48::new(seed);
        let mixed: Vec<String> = (0..6)
            .map(|_| {
                format!(
                    "{}/{}/{}",
                    r.next_int(),
                    f32_bits(r.next_float()),
                    f64_bits(r.next_double())
                )
            })
            .collect();
        writeln!(out, "mixed {}", mixed.join(" ")).unwrap();
        writeln!(out, "state after {}", r.seed()).unwrap();
    }
    check("lcg48_draws", &out);
}

/// A fixed two-channel block without transcendental functions (exact on every platform): ramps,
/// values near zero and a few past full scale.
fn dither_input(channel: usize, frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|i| {
            let k = (i * 37 + channel * 101) % 2001;
            let v = (k as f32 - 1000.0) / 1000.0 * 0.8;
            match i % 50 {
                7 => 0.0,
                13 => 1.0e-6,
                21 => -1.0e-6,
                33 => 1.25,
                44 => -1.5,
                _ => v,
            }
        })
        .collect()
}

#[test]
fn frozen_tpdf_dither_block() {
    const FRAMES: usize = 300;
    let mut out = String::new();
    for (bits, dither) in [
        (16, Dither::Tpdf),
        (24, Dither::Tpdf),
        (8, Dither::Tpdf),
        (16, Dither::None),
    ] {
        writeln!(
            out,
            "# Quantizer bits {bits} {dither:?}, 2 blocks x 2 channels x {FRAMES}"
        )
        .unwrap();
        let mut q = Quantizer::new(bits, 2, dither);
        for block in 0..2 {
            for channel in 0..2 {
                let input = dither_input(channel + 2 * block, FRAMES);
                let mut samples = vec![0i32; FRAMES];
                let clipped = q.quantize_channel(channel, &input, &mut samples);
                writeln!(out, "block {block} ch {channel} clipped {clipped}").unwrap();
                for chunk in samples.chunks(20) {
                    let line: Vec<String> = chunk.iter().map(i32::to_string).collect();
                    writeln!(out, "{}", line.join(" ")).unwrap();
                }
            }
        }
    }
    // The quantiser itself (left-aligned i32), fixed seed and an explicit one.
    for (label, mut d) in [
        ("ExportDither::new(16)", ExportDither::new(16)),
        (
            "ExportDither::with_seed(24, 7)",
            ExportDither::with_seed(24, 7),
        ),
    ] {
        let input = dither_input(0, 64);
        let values: Vec<String> = input
            .iter()
            .map(|&v| d.quantise(v, true).to_string())
            .collect();
        writeln!(out, "{label} {} clipped {}", values.join(" "), d.clipped).unwrap();
    }
    check("tpdf_dither_block", &out);
}
