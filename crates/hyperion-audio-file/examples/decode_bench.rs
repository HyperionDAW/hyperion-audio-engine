//! Decode and peak-build throughput.
//!
//! `cargo run --release -p hyperion-audio-file --example decode_bench [-- <extra files...>]`
//!
//! Writes a 60 s stereo 48 kHz test signal as WAV 16/24/float, AIFF 24 and FLAC 24 into a temp
//! folder, then for each file (and each extra file given on the command line) measures, as the
//! median of 5 runs on one thread: full decode through `open()` and a waveform pyramid build
//! (`peaks::build_from_decoder`, decode included). Prints seconds of audio per second of wall
//! time ("x realtime"). Results depend on the machine and its load; record the conditions with
//! the numbers.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation
)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use hyperion_audio_file::peaks::{BuildControl, build_from_decoder};
use hyperion_audio_file::{
    Dither, EncoderConfig, EncoderOptions, FileFormat, Metadata, SampleEncoding, create_encoder,
    open,
};
use hyperion_core::AudioBuffer;

const RATE: u32 = 48_000;
const SECONDS: usize = 60;
const RUNS: usize = 5;

fn signal() -> AudioBuffer {
    let frames = RATE as usize * SECONDS;
    let mut b = AudioBuffer::new(2, frames);
    let mut seed = 1u32;
    for ch in 0..2 {
        for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
            let t = i as f32 / RATE as f32;
            *s = 0.5 * (std::f32::consts::TAU * (220.0 + 110.0 * ch as f32) * t).sin()
                + 0.05 * noise;
        }
    }
    b
}

fn write(dir: &Path, name: &str, format: FileFormat, encoding: SampleEncoding) -> PathBuf {
    let path = dir.join(name);
    let cfg = EncoderConfig {
        format,
        sample_rate: RATE,
        channels: 2,
        encoding,
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut enc = create_encoder(&path, &cfg, &EncoderOptions::default()).unwrap();
    enc.write(&signal().view()).unwrap();
    enc.finish().unwrap();
    path
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Median decode time, decoded frames, sample rate and the frame count the decoder reported
/// before decoding (`-` when unknown).
fn decode_secs(path: &Path) -> (f64, u64, u32, String) {
    let mut times = Vec::new();
    let mut frames = 0u64;
    let mut rate = 1;
    let mut reported = String::from("-");
    for _ in 0..RUNS {
        let start = Instant::now();
        let mut dec = open(path).unwrap();
        rate = dec.info().sample_rate;
        reported = dec
            .info()
            .frames
            .map_or_else(|| "-".to_owned(), |f| f.to_string());
        let ch = usize::from(dec.info().channels);
        let mut buf = AudioBuffer::new(ch, 16_384);
        frames = 0;
        loop {
            let n = dec.read(&mut buf.view_mut()).unwrap();
            if n == 0 {
                break;
            }
            frames += n as u64;
        }
        times.push(start.elapsed().as_secs_f64());
    }
    (median(times), frames, rate, reported)
}

fn peak_secs(path: &Path) -> f64 {
    let mut times = Vec::new();
    for _ in 0..RUNS {
        let start = Instant::now();
        let mut dec = open(path).unwrap();
        let p = build_from_decoder(dec.as_mut(), &BuildControl::default())
            .unwrap()
            .unwrap();
        std::hint::black_box(p.frames());
        times.push(start.elapsed().as_secs_f64());
    }
    median(times)
}

fn main() {
    let dir = std::env::temp_dir().join(format!("hyperion_decode_bench_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut files = vec![
        write(
            &dir,
            "pcm16.wav",
            FileFormat::Wav,
            SampleEncoding::Int { bits: 16 },
        ),
        write(
            &dir,
            "pcm24.wav",
            FileFormat::Wav,
            SampleEncoding::Int { bits: 24 },
        ),
        write(
            &dir,
            "float.wav",
            FileFormat::Wav,
            SampleEncoding::Float { bits: 32 },
        ),
        write(
            &dir,
            "pcm24.aiff",
            FileFormat::Aiff,
            SampleEncoding::Int { bits: 24 },
        ),
        write(
            &dir,
            "pcm24.flac",
            FileFormat::Flac,
            SampleEncoding::Int { bits: 24 },
        ),
    ];
    files.extend(std::env::args().skip(1).map(PathBuf::from));
    println!(
        "| file | audio (s) | frames reported / decoded | decode (ms) | decode x realtime | peaks (ms) | peaks x realtime |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    for f in &files {
        let (dec, frames, rate, reported) = decode_secs(f);
        let peaks = peak_secs(f);
        let audio = frames as f64 / f64::from(rate);
        let name = f.file_name().unwrap().to_string_lossy();
        println!(
            "| {name} | {audio:.1} | {reported} / {frames} | {:.1} | {:.0} | {:.1} | {:.0} |",
            dec * 1000.0,
            audio / dec,
            peaks * 1000.0,
            audio / peaks
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
