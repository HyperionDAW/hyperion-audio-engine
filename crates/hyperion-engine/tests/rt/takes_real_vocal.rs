//! The 1.x test on a real recording:
//! a real a cappella vocal, not a test tone. The file is
//! the first 30 s of the CC0 recording the 1.x probe used:
//! `tests/data/takes-live/twinkle_sung_cc0_30s.ogg` (`CREDITS.txt` next to it: "Twinkle
//! Twinkle Little Star - sung with full lyrics" by Dcoetzee, CC0 1.0, Wikimedia Commons). The
//! probe reads 3-27 s and 20-28 s of it.

#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::print_stdout,
    reason = "test signals and frame counts are small, known values"
)]

use std::path::PathBuf;

use hyperion_audio_io::StreamTime;
use hyperion_core::AudioBuffer;
use hyperion_engine::record::smart_comp::{AnalysedTake, Settings, analyse};
use hyperion_engine::{Engine, EngineConfig};
use hyperion_testkit::rt::assert_rt_safe;

/// The probe's rate, tempo and block.
const RATE: f64 = 48_000.0;
const BPM: f64 = 120.0;
const BLOCK: usize = 512;

fn vocal_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/takes-live/twinkle_sung_cc0_30s.ogg")
}

/// `seconds` of the vocal from `start` seconds, mono at 48 kHz, peak 0.5: the probe's
/// `realVocal` (box filter over one output period; the source is 96 kHz).
fn real_vocal(start: f64, seconds: f64) -> Vec<f32> {
    let path = vocal_path();
    assert!(
        path.is_file(),
        "the CC0 vocal is missing: {}",
        path.display()
    );
    let mut decoder = hyperion_audio_file::open(&path).unwrap();
    let source_rate = f64::from(decoder.info().sample_rate);
    let channels = usize::from(decoder.info().channels).max(1);
    let wanted = ((start + seconds) * source_rate) as usize + 4;
    let mut raw = Vec::with_capacity(wanted);
    let mut chunk = AudioBuffer::new(channels, 4096);
    while raw.len() < wanted {
        chunk.set_frames(4096);
        let got = decoder.read(&mut chunk.view_mut()).unwrap();
        if got == 0 {
            break;
        }
        raw.extend_from_slice(&chunk.channel(0)[..got]);
    }
    let first = (start * source_rate) as usize;
    assert!(raw.len() > first, "the vocal is shorter than {start} s");
    let raw = &raw[first..];
    let step = source_rate / RATE;
    let width = step.floor().max(1.0) as usize;
    let frames = (seconds * RATE) as usize;
    let mut out: Vec<f32> = (0..frames)
        .map(|i| {
            let a = (i as f64 * step) as usize;
            (0..width)
                .map(|k| raw[(a + k).min(raw.len() - 1)])
                .sum::<f32>()
                / width as f32
        })
        .collect();
    let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak > 0.0, "the vocal decodes to silence");
    for s in &mut out {
        *s *= 0.5 / peak;
    }
    out
}

/// Probe `smartCompReal`: three passes of the same real performance over six 2-bar lines; in
/// every line one pass is clean and the other two are flawed (detuned +45 cents, 120 ms late,
/// or noise 16 dB under the line). Smart Comp must sit on the clean pass for at least 85 % of
/// the time (0.5 beat away from each line's edges) and avoid every flawed line.
#[test]
fn smart_comp_picks_the_clean_pass_of_a_real_vocal() {
    const LINES: usize = 6;
    const LINE_BEATS: f64 = 8.0;
    const DETUNE: usize = 0;
    const LATE: usize = 1;
    let line_seconds = LINE_BEATS * 60.0 / BPM;
    let source = real_vocal(3.0, LINES as f64 * line_seconds);
    let line_frames = (line_seconds * RATE) as usize;
    let mut passes = [source.clone(), source.clone(), source.clone()];
    let mut clean = [0usize; LINES];
    let mut flaw_of = [[None::<usize>; 3]; LINES];
    let mut seed = 77u32;
    let mut noise = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (f64::from(seed >> 8) / f64::from(1u32 << 24)) as f32 * 2.0 - 1.0
    };
    for line in 0..LINES {
        let c = line % 3;
        clean[line] = c;
        let s0 = line * line_frames;
        let src = &source[s0..s0 + line_frames];
        let rms = (src.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / line_frames as f64)
            .sqrt() as f32;
        for k in 1..=2 {
            let take = (c + k) % 3;
            let flaw = (line + k) % 3;
            flaw_of[line][take] = Some(flaw);
            let d = &mut passes[take][s0..s0 + line_frames];
            match flaw {
                DETUNE => {
                    let ratio = 2f64.powf(45.0 / 1200.0);
                    for (i, out) in d.iter_mut().enumerate() {
                        let p = i as f64 * ratio;
                        let a = p as usize;
                        *out = if a + 1 < line_frames {
                            src[a] + (p - a as f64) as f32 * (src[a + 1] - src[a])
                        } else {
                            0.0
                        };
                    }
                }
                LATE => {
                    let lag = (0.120 * RATE) as usize;
                    for (i, out) in d.iter_mut().enumerate() {
                        *out = if i >= lag { src[i - lag] } else { 0.0 };
                    }
                }
                _ => {
                    let amp = rms * 10f32.powf(-16.0 / 20.0) * 3f32.sqrt();
                    for out in d.iter_mut() {
                        *out += amp * noise();
                    }
                }
            }
        }
    }
    let takes: Vec<AnalysedTake> = passes
        .into_iter()
        .zip(1u64..)
        .map(|(samples, id)| AnalysedTake {
            id,
            samples,
            rate: RATE,
        })
        .collect();
    let settings = Settings {
        bpm: BPM,
        ..Settings::default()
    };
    // The analysis time of the three real takes (wall clock, reported only).
    let take_seconds = takes[0].samples.len() as f64 / RATE;
    let started = std::time::Instant::now();
    let result = analyse(0.0, LINES as f64 * LINE_BEATS, &takes, &settings, None).unwrap();
    let analysis_ms = started.elapsed().as_secs_f64() * 1e3;

    let (mut right, mut total) = (0.0, 0.0);
    let mut flaw_lines = [0u32; 3];
    let mut flaw_caught = [0u32; 3];
    let mut picks = String::new();
    for line in 0..LINES {
        let a = line as f64 * LINE_BEATS + 0.5;
        let b = (line + 1) as f64 * LINE_BEATS - 0.5;
        let mut on = [0.0f64; 3];
        for seg in &result.comp {
            let overlap = b.min(seg.end_beat) - a.max(seg.start_beat);
            if overlap > 0.0 && (1..=3).contains(&seg.take) {
                on[(seg.take - 1) as usize] += overlap;
            }
        }
        right += on[clean[line]];
        total += b - a;
        for take in 0..3 {
            if let Some(flaw) = flaw_of[line][take] {
                flaw_lines[flaw] += 1;
                if on[take] < (b - a) * 0.5 {
                    flaw_caught[flaw] += 1;
                }
            }
        }
        picks.push_str(&format!(
            "{}:{:.2} ",
            clean[line] + 1,
            on[clean[line]] / (b - a)
        ));
    }
    let accuracy = right / total;
    println!(
        "Smart Comp on the real vocal: clean pass {:.1} %, flawed lines avoided {flaw_caught:?} of \
         {flaw_lines:?} (detuned, late, noisy); picks {picks}; analysis of 3 real takes x \
         {take_seconds:.1} s: {analysis_ms:.1} ms",
        accuracy * 100.0
    );
    assert!(
        accuracy >= 0.85,
        "Smart Comp picks the clean pass on a real vocal (>= 85 %): {:.1} %, {picks}",
        accuracy * 100.0
    );
    assert_eq!(
        flaw_caught, flaw_lines,
        "every flawed line (detuned, late, noisy) is avoided"
    );
}

/// Probe `retroReal` (audio half): eight seconds of the real vocal reach the engine through
/// the device input with the retrospective audio record on (15 s). The record gives the vocal
/// back sample for sample: aligned on the first sample above -60 dB, it covers at least
/// 99.9 % of the vocal with at least 90 dB signal to error, and the audio thread neither
/// allocates nor frees doing it. Turning the record into a clip (`captureAudio`'s trim and
/// clip) is the capture command's part (`tests/it`).
#[test]
fn the_retro_record_gives_back_a_real_vocal_sample_for_sample() {
    let vocal = real_vocal(20.0, 8.0);
    let usable = vocal.len() - vocal.len() % BLOCK;
    let vocal = &vocal[..usable];
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    handle.set_retro_audio(15.0).unwrap();
    let mut input = AudioBuffer::new(2, BLOCK);
    let mut output = AudioBuffer::new(2, BLOCK);
    let block = BLOCK as u32;
    let mut position = 0u64;
    let blocks_before = 20;
    let blocks_after = 120;
    assert_rt_safe(|| {
        let mut run = |input: &AudioBuffer, output: &mut AudioBuffer, position: &mut u64| {
            engine.run_device_block(
                block,
                input.view(),
                output.view_mut(),
                StreamTime {
                    sample_position: *position,
                    ..StreamTime::default()
                },
            );
            *position += u64::from(block);
        };
        for _ in 0..blocks_before {
            run(&input, &mut output, &mut position);
        }
        for slice in vocal.chunks_exact(BLOCK) {
            input.channel_mut(0).copy_from_slice(slice);
            input.channel_mut(1).copy_from_slice(slice);
            run(&input, &mut output, &mut position);
        }
        input.channel_mut(0).fill(0.0);
        input.channel_mut(1).fill(0.0);
        for _ in 0..blocks_after {
            run(&input, &mut output, &mut position);
        }
    });
    let written = (blocks_before + blocks_after) * BLOCK + usable;
    let captured = handle
        .capture_retro_audio(written as f64 / RATE)
        .expect("the retro record holds the whole performance");
    assert!((captured.sample_rate - RATE).abs() < 1e-9);

    let first_loud = |b: &[f32]| b.iter().position(|s| s.abs() > 0.001);
    let fs = first_loud(vocal).unwrap();
    let fc = first_loud(&captured.channels[0]).expect("the record holds the vocal");
    let last_loud = vocal.iter().rposition(|s| s.abs() > 0.001).unwrap();
    let (mut signal, mut error, mut compared) = (0.0f64, 0.0f64, 0usize);
    for (i, &sample) in vocal.iter().enumerate().take(last_loud + 1).skip(fs) {
        let j = fc + (i - fs);
        if j >= captured.channels[0].len() {
            break;
        }
        for channel in &captured.channels {
            let x = f64::from(sample);
            let y = f64::from(channel[j]);
            signal += x * x;
            error += (x - y) * (x - y);
        }
        compared += 1;
    }
    let coverage = compared as f64 / (last_loud - fs + 1) as f64;
    let snr = if error > 0.0 {
        10.0 * (signal / error).log10()
    } else {
        200.0
    };
    println!(
        "retro record of the real vocal: coverage {:.3} %, match {:.1} dB",
        coverage * 100.0,
        snr.min(200.0)
    );
    assert!(
        coverage >= 0.999 && snr >= 90.0,
        "the retro record returns the real vocal sample for sample (>= 90 dB, 99.9 %): \
         coverage {coverage}, {snr} dB"
    );
    handle.set_retro_audio(0.0).unwrap();
}
