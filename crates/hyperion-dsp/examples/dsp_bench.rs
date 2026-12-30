//! Per-kernel cost in nanoseconds per sample.
//!
//! Run (release, one thread):
//! `cargo run --release -p hyperion-dsp --example dsp_bench`
//!
//! Set `HYP_BENCH_FILTER=<substring>` to run only the cases whose name contains it.
//!
//! Numbers depend on the machine and on what else is running; always quote the CPU, the SIMD
//! level printed in the header and the load when you cite them.

#![allow(clippy::print_stdout, clippy::unwrap_used, missing_docs)]

use hyperion_dsp::biquad::{Biquad, BiquadCoeffs, BiquadShape, FloatBiquad, FloatBiquadCoeffs};
use hyperion_dsp::convolution::{Convolver, MultiLevelConvolver};
use hyperion_dsp::meter::{LoudnessMeter, TruePeakDetector};
use hyperion_dsp::ops;
use hyperion_dsp::oversample::{
    DelayRounding, HalfbandFamily, OversamplePlan, StreamingOversampler4x, TargetSet,
};
use hyperion_dsp::random::Lcg48;
use hyperion_dsp::resample::{SincQuality, SincResampler};
use hyperion_dsp::reverb::Freeverb;
use hyperion_dsp::smooth::LinearRamp;
use hyperion_dsp::spectral::{Complex32, RealFft, Stft, bessel_i0};
use hyperion_dsp::svf::{BandSplitter, SplitTap};
use hyperion_dsp::vocoder::PhaseVocoder;
use hyperion_dsp::wsola::{
    AlignCache, LoopReverse, StretchAlgorithm, StretchSource, WsolaConfig, read_stretched,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

const BLOCK: usize = 512;

/// True when `name` passes the optional `HYP_BENCH_FILTER` substring filter.
fn selected(name: &str) -> bool {
    std::env::var("HYP_BENCH_FILTER").map_or(true, |f| name.contains(f.as_str()))
}

/// Reports the best of several short trials: on a shared machine the minimum is the least
/// load-polluted estimate of the true cost.
fn bench(name: &str, samples_per_call: usize, mut f: impl FnMut()) {
    if !selected(name) {
        return;
    }
    for _ in 0..20 {
        f();
    }
    let mut best = f64::MAX;
    for _ in 0..8 {
        let mut calls = 0u64;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(40) {
            f();
            calls += 1;
        }
        let ns = start.elapsed().as_secs_f64() * 1e9 / (calls as f64 * samples_per_call as f64);
        best = best.min(ns);
    }
    println!("{name:<42} {best:>9.3} ns/sample (best of 8 x 40 ms)");
}

/// Like [`bench`], but `f` returns how many samples it produced (variable-rate kernels).
fn bench_n(name: &str, mut f: impl FnMut() -> usize) {
    if !selected(name) {
        return;
    }
    for _ in 0..20 {
        f();
    }
    let mut best = f64::MAX;
    for _ in 0..8 {
        let mut samples = 0u64;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(40) {
            samples += f() as u64;
        }
        best = best.min(start.elapsed().as_secs_f64() * 1e9 / samples.max(1) as f64);
    }
    println!("{name:<42} {best:>9.3} ns/sample (best of 8 x 40 ms)");
}

/// Times every call separately and reports the median, 99th percentile and maximum per call:
/// the cost an audio callback actually sees, including block-boundary peaks. On a loaded
/// machine the tail includes preemption, so compare maxima only between idle runs.
fn peaks(name: &str, calls: usize, mut f: impl FnMut()) {
    if !selected(name) {
        return;
    }
    for _ in 0..calls / 4 {
        f();
    }
    let mut t: Vec<u64> = Vec::with_capacity(calls);
    for _ in 0..calls {
        let start = Instant::now();
        f();
        t.push(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
    }
    t.sort_unstable();
    let us = |i: usize| t[i.min(calls - 1)] as f64 * 1e-3;
    println!(
        "{name:<42} median {:>8.2} us  p99 {:>8.2} us  max {:>8.2} us ({calls} calls)",
        us(calls / 2),
        us(calls * 99 / 100),
        us(calls - 1)
    );
}

/// The original ring-buffer form of the streaming 4x oversampler (one branchy index step per
/// tap), kept as the speed baseline for `StreamingOversampler4x`.
struct RingOs4 {
    h: Vec<f32>,
    inp: [f32; 33],
    out: [f32; 133],
    ip: usize,
    op: usize,
}

impl RingOs4 {
    fn new() -> Self {
        let (cutoff, beta, taps) = (0.23f64, 9.0f64, 129usize);
        let mid = (taps - 1) as f64 * 0.5;
        let raw: Vec<f64> = (0..taps)
            .map(|n| {
                let t = n as f64 - mid;
                let x = std::f64::consts::PI * cutoff * t;
                let sinc = if t.abs() < 1e-9 { 1.0 } else { x.sin() / x };
                let rr = 2.0 * n as f64 / (taps - 1) as f64 - 1.0;
                cutoff * sinc * bessel_i0(beta * (1.0 - rr * rr).max(0.0).sqrt()) / bessel_i0(beta)
            })
            .collect();
        let total: f64 = raw.iter().sum();
        // Filter taps are small normalised values; f32 is the processing precision.
        #[allow(clippy::cast_possible_truncation)]
        let h = raw.iter().map(|v| (v / total) as f32).collect();
        Self {
            h,
            inp: [0.0; 33],
            out: [0.0; 133],
            ip: 0,
            op: 0,
        }
    }

    fn process(&mut self, input: f32, mut f: impl FnMut(f32) -> f32) -> f32 {
        self.inp[self.ip] = input;
        for phase in 0..4 {
            let (mut acc, mut idx, mut k) = (0.0f32, self.ip, phase);
            while k < 129 {
                acc += self.h[k] * self.inp[idx];
                idx = if idx == 0 { 32 } else { idx - 1 };
                k += 4;
            }
            self.out[self.op] = f(acc * 4.0);
            self.op = if self.op + 1 == 133 { 0 } else { self.op + 1 };
        }
        self.ip = if self.ip + 1 == 33 { 0 } else { self.ip + 1 };
        let (mut acc, mut idx) = (0.0f32, (self.op + 133 - 4) % 133);
        for k in 0..129 {
            acc += self.h[k] * self.out[idx];
            idx = if idx == 0 { 132 } else { idx - 1 };
        }
        acc
    }
}

fn noise(n: usize, seed: i64) -> Vec<f32> {
    let mut r = Lcg48::new(seed);
    (0..n).map(|_| r.next_float() * 2.0 - 1.0).collect()
}

fn main() {
    ops::init();
    println!("hyperion-dsp bench, SIMD level: {}", ops::simd_level_name());
    let x = noise(BLOCK, 1);
    let y = noise(BLOCK, 2);

    println!("-- block ops (block {BLOCK})");
    let mut d = x.clone();
    bench("ops::scale (SIMD)", BLOCK, || {
        ops::scale(black_box(&mut d), 0.999);
    });
    bench("ops::scalar::scale", BLOCK, || {
        ops::scalar::scale(black_box(&mut d), 0.999);
    });
    bench("ops::add_scaled (SIMD)", BLOCK, || {
        ops::add_scaled(black_box(&mut d), &y, 0.001);
    });
    bench("ops::scalar::add_scaled", BLOCK, || {
        ops::scalar::add_scaled(black_box(&mut d), &y, 0.001);
    });
    bench("ops::abs_peak (SIMD)", BLOCK, || {
        black_box(ops::abs_peak(black_box(&x)));
    });
    bench("ops::scalar::abs_peak", BLOCK, || {
        black_box(ops::scalar::abs_peak(black_box(&x)));
    });
    let mut sm = LinearRamp::at(0.0);
    sm.set_steps(441);
    let mut flip = 0.0f32;
    bench("LinearRamp::scale (ramping)", BLOCK, || {
        flip = 1.0 - flip;
        sm.glide(flip);
        sm.scale(black_box(&mut d));
    });

    println!("-- filters");
    let mut iir = FloatBiquad::new();
    iir.set_coeffs(FloatBiquadCoeffs::low_pass(48000.0, 1000.0, 0.707));
    bench("FloatBiquad (f32, block)", BLOCK, || {
        iir.process_block(black_box(&mut d));
    });
    let mut bq = Biquad::new(BiquadCoeffs::make(
        48000.0,
        1000.0,
        3.0,
        1.0,
        BiquadShape::Peak,
    ));
    bench("Biquad TDF-II (f64 state)", BLOCK, || {
        bq.process_block(black_box(&mut d));
    });
    let mut lr = BandSplitter::<f32>::new(SplitTap::Low, 2000.0, 48000.0);
    bench("BandSplitter LP4 (f32)", BLOCK, || {
        for s in d.iter_mut() {
            *s = lr.process(*s);
        }
    });

    println!("-- reverb");
    let mut rv = Freeverb::new();
    let mut l = x.clone();
    let mut r = y.clone();
    bench("Freeverb stereo (per frame)", BLOCK, || {
        rv.process_stereo(black_box(&mut l), black_box(&mut r));
    });

    println!("-- convolution (IR 1 s @ 48 kHz)");
    let ir = noise(48000, 4);
    for block in [128usize, 512] {
        let mut c = Convolver::new(&ir, block).unwrap();
        let mut out = vec![0.0f32; BLOCK];
        bench(&format!("Convolver block {block}"), BLOCK, || {
            c.process(black_box(&x), &mut out);
        });
    }
    for (head, max) in [(64usize, 8192usize), (128, 8192)] {
        let mut c = MultiLevelConvolver::new(&ir, head, max).unwrap();
        let mut out = vec![0.0f32; BLOCK];
        bench(&format!("MultiLevel head {head} max {max}"), BLOCK, || {
            c.process(black_box(&x), &mut out);
        });
    }
    println!("-- convolution per-call cost, host chunk 128 (IR 1 s / 8 s)");
    let ir8 = noise(384_000, 5);
    let mut out = vec![0.0f32; 128];
    for block in [128usize, 512] {
        let mut c = Convolver::new(&ir, block).unwrap();
        peaks(&format!("Convolver 1 s block {block}"), 20_000, || {
            c.process(black_box(&x[..128]), &mut out);
        });
    }
    for (name, h) in [("1 s", &ir), ("8 s", &ir8)] {
        let mut c = MultiLevelConvolver::new(h, 128, 16384).unwrap();
        peaks(
            &format!("MultiLevel {name} head 128 max 16384"),
            20_000,
            || {
                c.process(black_box(&x[..128]), &mut out);
            },
        );
    }
    let mut c = Convolver::new(&ir8, 512).unwrap();
    peaks("Convolver 8 s block 512", 20_000, || {
        c.process(black_box(&x[..128]), &mut out);
    });

    println!("-- sinc resampling (per output sample)");
    for (qname, q) in [
        ("FAST", SincQuality::FAST),
        ("HIGH", SincQuality::HIGH),
        ("MAX", SincQuality::MAX),
    ] {
        for step in [44_100.0 / 48_000.0, 2.0] {
            let mut rs = SincResampler::new(q, 4.0);
            let mut out = vec![0.0f32; 2 * BLOCK];
            bench_n(&format!("SincResampler {qname} step {step:.3}"), || {
                let (mut used, mut made) = (0, 0);
                while used < x.len() {
                    let (c, p) = rs.process(black_box(&x[used..]), &mut out, step);
                    used += c;
                    made += p;
                    if c == 0 && p == 0 {
                        break;
                    }
                }
                made
            });
        }
    }

    println!("-- oversampling (per base-rate sample)");
    for (kind, log2) in [
        (HalfbandFamily::MinimumPhase, 1usize),
        (HalfbandFamily::MinimumPhase, 2),
        (HalfbandFamily::LinearPhase, 1),
        (HalfbandFamily::LinearPhase, 2),
    ] {
        let mut os = OversamplePlan {
            doublings: log2,
            family: kind,
            targets: TargetSet::Tight,
            delay: DelayRounding::WholeSamples,
        }
        .build(BLOCK);
        let mut out = vec![0.0f32; BLOCK];
        bench(
            &format!("Oversampler {kind:?} x{}", 1 << log2),
            BLOCK,
            || {
                let up = os.upsample(black_box(&x));
                for s in up.iter_mut() {
                    *s = s.tanh();
                }
                os.downsample_into(&mut out);
            },
        );
    }
    let mut s4 = StreamingOversampler4x::new();
    bench("StreamingOversampler4x (tanh)", BLOCK, || {
        for v in &x {
            black_box(s4.process(*v, f32::tanh));
        }
    });
    let mut ring = RingOs4::new();
    bench("StreamingOversampler4x ring baseline (tanh)", BLOCK, || {
        for v in &x {
            black_box(ring.process(*v, f32::tanh));
        }
    });

    println!("-- spectral");
    let mut fft = RealFft::new(2048).unwrap();
    let frame = noise(2048, 5);
    let mut spec = vec![Complex32::new(0.0, 0.0); fft.bins()];
    bench("RealFft forward 2048 (per sample)", 2048, || {
        fft.forward(black_box(&frame), &mut spec);
    });
    let mut stft = Stft::new(2048, 512).unwrap();
    let mut out = vec![0.0f32; BLOCK];
    bench("Stft 2048/512 identity", BLOCK, || {
        stft.process(black_box(&x), &mut out, |_| {});
    });

    println!("-- metering");
    let mut lm = LoudnessMeter::stereo(48000.0);
    bench("LoudnessMeter stereo (per frame)", BLOCK, || {
        for v in &x {
            lm.push_frame(&[*v, *v]);
        }
    });
    let mut tp = TruePeakDetector::new(48000.0);
    bench("TruePeakDetector x8 (per sample)", BLOCK, || {
        for v in &x {
            black_box(tp.push(*v));
        }
    });

    println!("-- time stretch");
    let src = noise(48000 * 2, 6);
    let cfg = WsolaConfig::new(
        StretchAlgorithm::Polyphonic,
        48000.0,
        48000.0,
        1.0,
        0.8,
        false,
        true,
    );
    let source = StretchSource {
        left: &src,
        right: &src,
        start: 0,
        end: src.len() as i64,
    };
    let mut cache = AlignCache::default();
    let mut t = 0.0f64;
    bench("WSOLA read_stretched (per sample)", BLOCK, || {
        for _ in 0..BLOCK {
            let st = cache.state_for(1, 1, 0.0, cfg.source_hop());
            black_box(read_stretched(
                &cfg,
                Some(st),
                &source,
                &LoopReverse::default(),
                0.0,
                t,
                1.0,
                true,
            ));
            t += 1.0;
            if t > 48000.0 * 2.0 {
                t = 0.0;
            }
        }
    });
    if selected("PhaseVocoder") {
        let mut pv = PhaseVocoder::default_quality().unwrap();
        let pvin = noise(48000, 7);
        let start = Instant::now();
        let out = pv.stretch(&pvin, 1.5);
        let ns = start.elapsed().as_secs_f64() * 1e9 / out.len() as f64;
        println!(
            "{:<42} {ns:>9.3} ns/sample (output)",
            "PhaseVocoder 2048/512 stretch 1.5x"
        );
    }
}
