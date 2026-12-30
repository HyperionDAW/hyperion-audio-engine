//! Test support: golden reference files.
//!
//! A golden file is a raw little-endian dump (`.f32` or `.f64`) of the output a routine produced
//! for a fixed input, recorded when that output was last accepted. Tests
//! compare the current output against it: bit for bit on Windows, where the files were recorded,
//! and within [`TOLERANCE`] elsewhere, because `sin`, `tan` and `exp` of other systems' maths
//! libraries round the last bit differently. Files live in `tests/golden/`.

#![allow(dead_code)] // shared by the tests of several modules; not every helper is used at any moment

use std::path::PathBuf;

/// Largest difference (relative to the value, absolute below 1) allowed outside Windows.
pub const TOLERANCE: f64 = 1.0e-9;

/// The same for `f32` output: a few roundings of the last bit, 120 dB below full scale.
pub const TOLERANCE_F32: f64 = 1.0e-6;

fn same<T: Copy + Into<f64>>(want: T, got: T) -> bool {
    let tolerance = if size_of::<T>() == 4 {
        TOLERANCE_F32
    } else {
        TOLERANCE
    };
    let (want, got): (f64, f64) = (want.into(), got.into());
    want.to_bits() == got.to_bits()
        || (cfg!(not(windows)) && (want - got).abs() <= tolerance * want.abs().max(1.0))
}

/// Path of a golden file.
pub fn path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(name)
}

/// Deterministic white noise in `-1..1` (xorshift32 from `seed`).
pub fn noise(n: usize, seed: u32) -> Vec<f64> {
    let mut s = seed.max(1);
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            f64::from(s) / f64::from(u32::MAX) * 2.0 - 1.0
        })
        .collect()
}

/// Exponential sine sweep from 20 Hz to 20 kHz over `n` samples at 48 kHz, plus a unit impulse
/// at sample 0.
pub fn sweep(n: usize) -> Vec<f64> {
    let mut phase = 0.0_f64;
    (0..n)
        .map(|i| {
            let f = 20.0 * 1000.0_f64.powf(i as f64 / n as f64);
            phase += core::f64::consts::TAU * f / 48000.0;
            phase.sin() + if i == 0 { 1.0 } else { 0.0 }
        })
        .collect()
}

/// Writes a golden file (used once, from the old implementation, when a rewrite is prepared).
pub fn record_f32(name: &str, data: &[f32]) {
    let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
    let p = path(name);
    std::fs::create_dir_all(p.parent().expect("golden dir")).expect("create golden dir");
    std::fs::write(p, bytes).expect("write golden");
}

/// Writes an `f64` golden file.
pub fn record_f64(name: &str, data: &[f64]) {
    let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
    let p = path(name);
    std::fs::create_dir_all(p.parent().expect("golden dir")).expect("create golden dir");
    std::fs::write(p, bytes).expect("write golden");
}

/// Asserts that `got` equals the `f32` golden file (see the module documentation).
pub fn assert_f32(name: &str, got: &[f32]) {
    let bytes = std::fs::read(path(name)).expect("read golden");
    let want: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert_eq!(want.len(), got.len(), "{name}: length");
    for (i, (w, g)) in want.iter().zip(got).enumerate() {
        assert!(same(*w, *g), "{name}: sample {i}: {w} vs {g}");
    }
}

/// Asserts that `got` equals the `f64` golden file (see the module documentation).
pub fn assert_f64(name: &str, got: &[f64]) {
    let bytes = std::fs::read(path(name)).expect("read golden");
    let want: Vec<f64> = bytes
        .chunks_exact(8)
        .map(|c| f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
        .collect();
    assert_eq!(want.len(), got.len(), "{name}: length");
    for (i, (w, g)) in want.iter().zip(got).enumerate() {
        assert!(same(*w, *g), "{name}: sample {i}: {w} vs {g}");
    }
}

/// Largest absolute difference between `got` and the `f64` golden file (same length asserted).
pub fn max_abs_diff_f64(name: &str, got: &[f64]) -> f64 {
    let bytes = std::fs::read(path(name)).expect("read golden");
    let want: Vec<f64> = bytes
        .chunks_exact(8)
        .map(|c| f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
        .collect();
    assert_eq!(want.len(), got.len(), "{name}: length");
    want.iter()
        .zip(got)
        .map(|(w, g)| (w - g).abs())
        .fold(0.0, f64::max)
}

/// Interleaved before/after timing: runs `old` and `new` alternately `reps` times and prints
/// minimum and median nanoseconds of each (the minimum is the least load-sensitive number).
pub fn compare_ns(label: &str, reps: usize, mut old: impl FnMut(), mut new: impl FnMut()) {
    let mut a = Vec::with_capacity(reps);
    let mut b = Vec::with_capacity(reps);
    for _ in 0..reps {
        let s = std::time::Instant::now();
        old();
        a.push(s.elapsed().as_nanos() as f64);
        let s = std::time::Instant::now();
        new();
        b.push(s.elapsed().as_nanos() as f64);
    }
    let stat = |v: &mut Vec<f64>| {
        v.sort_by(|x, y| x.partial_cmp(y).expect("finite"));
        (v[0], v[v.len() / 2])
    };
    let (amin, amed) = stat(&mut a);
    let (bmin, bmed) = stat(&mut b);
    println!(
        "TIMING {label}: old min {amin:.0} med {amed:.0} ns | new min {bmin:.0} med {bmed:.0} ns | min ratio {:.3} med ratio {:.3}",
        bmin / amin,
        bmed / amed
    );
}
