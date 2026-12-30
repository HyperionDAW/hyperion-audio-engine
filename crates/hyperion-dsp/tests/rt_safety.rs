//! Every audio-thread path of `hyperion-dsp` must run without allocating or freeing (real-time
//! rules). Objects are built outside the guarded region (construction allocates); the processing
//! call inside `assert_rt_safe` must be clean.

#![allow(missing_docs, clippy::unwrap_used)]

use hyperion_dsp::biquad::{
    Biquad, BiquadCoeffs, BiquadShape, FloatBiquad, FloatBiquadCoeffs, RampedBiquad,
};
use hyperion_dsp::convolution::{Convolver, MultiLevelConvolver};
use hyperion_dsp::delay::{DelayInterp, FractionalDelay, ThiranTap};
use hyperion_dsp::hilbert::{HilbertFir, HilbertIir};
use hyperion_dsp::interp::{read_cubic, read_linear};
use hyperion_dsp::linkwitz_riley::{LinkwitzRiley, LrOutput};
use hyperion_dsp::meter::{BlockPeakMeter, LoudnessMeter, TruePeakDetector, rms_level};
use hyperion_dsp::ops;
use hyperion_dsp::oversample::{
    DelayRounding, HalfbandFamily, OversamplePlan, StreamingOversampler4x, TargetSet,
};
use hyperion_dsp::pan::{FaderPan, PanLaw, pan_gains};
use hyperion_dsp::random::{ExportDither, Lcg48, XorShift32};
use hyperion_dsp::reverb::{Freeverb, FreeverbSettings, StockReverb};
use hyperion_dsp::smooth::{GainRamp, GeometricRamp, LinearRamp, OnePoleSmoother};
use hyperion_dsp::spectral::{Complex32, InPlaceFft, SpectrumAnalyzer, Stft};
use hyperion_dsp::svf::{BandSplitter, DcBlocker, SplitTap, Svf};
use hyperion_dsp::translation_check::{Profile, TranslationCheck};
use hyperion_dsp::wsola::{
    AlignCache, LoopReverse, StretchAlgorithm, StretchSource, WsolaConfig, read_stretched,
};
use hyperion_testkit::rt::assert_rt_safe;

hyperion_testkit::install_rt_guard!();

fn noise(n: usize) -> Vec<f32> {
    let mut r = Lcg48::new(42);
    (0..n).map(|_| r.next_float() * 2.0 - 1.0).collect()
}

#[test]
fn block_ops_and_smoothing() {
    ops::init();
    let src = noise(1000);
    let mut dst = noise(1000);
    let mut sm = LinearRamp::at(0.0);
    sm.set_steps(100);
    let mut mul = GeometricRamp::at(1.0);
    mul.set_steps(100);
    let mut op = OnePoleSmoother::new(0.0, 48000.0, 0.01);
    let mut ramp = GainRamp::default();
    let mut fader = FaderPan::default();
    let mut right = noise(1000);
    assert_rt_safe(|| {
        ops::scale(&mut dst, 0.5);
        ops::add_scaled(&mut dst, &src, 0.25);
        ops::copy_scaled(&mut right, &src, 0.5);
        ops::add(&mut dst, &src);
        ops::multiply_each(&mut dst, &src);
        let _ = ops::abs_peak(&dst);
        let _ = ops::min_max(&dst);
        sm.glide(1.0);
        sm.scale(&mut dst);
        mul.glide(2.0);
        mul.scale(&mut dst);
        let _ = op.next(1.0);
        ramp.apply(&mut dst, 0.5);
        ramp.apply(&mut dst, 0.9);
        fader.apply_stereo(&mut dst, &mut right, 0.8, 0.3);
        let _ = pan_gains(PanLaw::ConstantPower, 0.2);
        let _ = pan_gains(PanLaw::LegacyBalance, -0.7);
    });
}

#[test]
fn linkwitz_riley_crossover() {
    let mut x = noise(512);
    let (mut lo, mut hi) = (vec![0.0_f32; 512], vec![0.0_f32; 512]);
    let mut split = LinkwitzRiley::<f32>::new(LrOutput::Low, 180.0, 48000.0);
    let mut ap = LinkwitzRiley::<f32>::new(LrOutput::AllPass, 4200.0, 48000.0);
    let mut high = LinkwitzRiley::<f32>::new(LrOutput::High, 4200.0, 48000.0);
    assert_rt_safe(|| {
        split.split_block(&x, &mut lo, &mut hi);
        split.set_cutoff(220.0);
        ap.process_block(&mut x);
        for s in x.iter_mut() {
            let (l, h) = split.process_split(*s);
            *s = l + h + high.process(*s);
        }
        split.flush_tiny_state();
        ap.prepare(96000.0);
    });
}

#[test]
fn filters() {
    let mut x = noise(512);
    let mut iir = FloatBiquad::new();
    iir.set_coeffs(FloatBiquadCoeffs::peak(48000.0, 1000.0, 1.0, 2.0));
    let mut bq = Biquad::new(BiquadCoeffs::make(
        48000.0,
        500.0,
        6.0,
        1.0,
        BiquadShape::LowShelf,
    ));
    let mut rb = RampedBiquad::default();
    let mut shine = Svf::default();
    shine.set(2000.0, 0.7, 48000.0);
    let mut lr = BandSplitter::<f32>::new(SplitTap::Low, 2000.0, 48000.0);
    let mut dc = DcBlocker::<f32>::from_hz_linear(5.0, 48000.0);
    let target = BiquadCoeffs::make(48000.0, 2000.0, -4.0, 2.0, BiquadShape::Peak);
    assert_rt_safe(|| {
        iir.process_block(&mut x);
        bq.process_block(&mut x);
        rb.set_target(target, 64);
        for s in x.iter_mut() {
            *s = rb.process(*s);
            shine.tick(*s);
            *s += shine.lp;
            let (lo, hi) = lr.process_split(*s);
            *s = dc.process(lo + hi);
        }
    });
}

#[test]
fn clip_readers() {
    let input = noise(4000);
    assert_rt_safe(|| {
        let _ = read_linear(&input, 100.4, 0, 4000);
        let _ = read_cubic(&input, 100.4, 0, 4000);
    });
}

#[test]
fn reverb_paths() {
    let mut fv = Freeverb::new();
    fv.set_sample_rate(48000.0);
    let mut stock = StockReverb::new(48000.0);
    let mut l = noise(2048);
    let mut r = noise(2048);
    assert_rt_safe(|| {
        fv.set(FreeverbSettings::stock(60.0, 40.0, 100.0, 0.0));
        fv.process_stereo(&mut l, &mut r);
        fv.process_mono(&mut l);
        stock.set_params(70.0, 30.0, 90.0, 1.0);
        stock.process_stereo(&mut l, &mut r);
        stock.process_mono(&mut l);
    });
}

#[test]
fn convolution_and_oversampling() {
    let ir = noise(20000);
    let mut conv = Convolver::new(&ir, 128).unwrap();
    let x = noise(4096);
    let mut y = vec![0.0f32; 4096];
    assert_rt_safe(|| {
        for (xi, yi) in x.chunks(100).zip(y.chunks_mut(100)) {
            conv.process(xi, yi);
        }
    });
    let mut ml = MultiLevelConvolver::new(&ir, 64, 1024).unwrap();
    assert_rt_safe(|| {
        for (xi, yi) in x.chunks(100).zip(y.chunks_mut(100)) {
            ml.process(xi, yi);
        }
    });
    for kind in [HalfbandFamily::MinimumPhase, HalfbandFamily::LinearPhase] {
        let mut os = OversamplePlan {
            doublings: 3,
            family: kind,
            targets: TargetSet::Tight,
            delay: DelayRounding::WholeSamples,
        }
        .build(256);
        let mut out = vec![0.0f32; 256];
        let block = noise(256);
        assert_rt_safe(|| {
            for _ in 0..4 {
                let up = os.upsample(&block);
                for s in up.iter_mut() {
                    *s = s.tanh();
                }
                os.downsample_into(&mut out);
            }
        });
    }
    let mut s4 = StreamingOversampler4x::new();
    assert_rt_safe(|| {
        for v in &x[..512] {
            let _ = s4.process(*v, f32::tanh);
        }
    });
}

#[test]
fn spectral_paths() {
    let x = noise(8192);
    let mut y = vec![0.0f32; 8192];
    let mut stft = Stft::new(1024, 256).unwrap();
    let mut an = SpectrumAnalyzer::new(2048).unwrap();
    let mut frame = vec![0.0f32; an.bins()];
    let mut packed = InPlaceFft::new(10).unwrap();
    let mut buf = vec![0.0f32; 2048];
    buf[..1024].copy_from_slice(&x[..1024]);
    assert_rt_safe(|| {
        stft.process(&x, &mut y, |bins: &mut [Complex32]| {
            for b in bins.iter_mut().skip(100) {
                *b = Complex32::new(0.0, 0.0);
            }
        });
        an.push(&x[..4096]);
        an.frame_db(&mut frame, -120.0);
        packed.forward_in_place(&mut buf, true);
        packed.inverse_in_place(&mut buf);
    });
}

#[test]
fn metering_paths() {
    let x = noise(48000);
    let mut lm = LoudnessMeter::stereo(48000.0);
    let mut tp = TruePeakDetector::new(48000.0);
    let mut bm = BlockPeakMeter::track_meter();
    assert_rt_safe(|| {
        lm.process_block(&[&x, &x]);
        for v in &x[..2000] {
            let _ = tp.push(*v);
        }
        let _ = bm.process_block(&x);
        let _ = rms_level(&x);
        let _ = lm.integrated();
    });
}

#[test]
fn wsola_and_random() {
    let src = noise(48000 * 2);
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
    let mut rnd = Lcg48::new(1);
    let mut xs = XorShift32::default();
    let mut dith = ExportDither::new(16);
    assert_rt_safe(|| {
        for i in 0..20000 {
            let st = cache.state_for(3, 1, 0.0, cfg.source_hop());
            let _ = read_stretched(
                &cfg,
                Some(st),
                &source,
                &LoopReverse::default(),
                0.0,
                f64::from(i),
                1.0,
                true,
            );
        }
        let _ = rnd.next_float();
        let _ = xs.next_bipolar();
        let _ = dith.quantise(0.3, true);
    });
}

#[test]
fn delay_and_hilbert_paths() {
    let x = noise(2048);
    let mods: Vec<f32> = (0..2048)
        .map(|n| 20.0 + 10.0 * (n as f32 * 0.01).sin())
        .collect();
    let mut y = vec![0.0f32; 2048];
    let mut line = FractionalDelay::with_max_delay(64);
    let mut thiran = ThiranTap::new();
    let mut fir = HilbertFir::new(127).unwrap();
    let mut iir = HilbertIir::new();
    let mut im = vec![0.0f32; 2048];
    assert_rt_safe(|| {
        for interp in [
            DelayInterp::Nearest,
            DelayInterp::Linear,
            DelayInterp::Lagrange3,
            DelayInterp::Hermite,
        ] {
            line.process_modulated(&x, &mods, &mut y, interp);
            line.process_block(&mut y, 12.5, interp);
        }
        for v in &mut y {
            *v = thiran.read(&line, 7.3);
        }
        fir.process_block(&x, &mut y, &mut im);
        fir.envelope(&x, &mut y);
        iir.process_block(&x, &mut y, &mut im);
    });
}

#[test]
fn sinc_resampler_paths() {
    use hyperion_dsp::resample::{SincKernel, SincQuality, SincResampler};
    let x = noise(4096);
    let mut out = vec![0.0f32; 512];
    let mut r = SincResampler::new(SincQuality::HIGH, 4.0);
    let kernel = SincKernel::new(SincQuality::MEDIUM);
    assert_rt_safe(|| {
        let mut fed = 0;
        for step in [0.73, 1.0, 1.5, 3.9] {
            let (c, _) = r.process(&x[fed..], &mut out, step);
            fed += c;
        }
        for (i, v) in out.iter_mut().enumerate() {
            *v = kernel.read(&x, i as f64 * 2.3, 2.3);
        }
        r.reset();
    });
}

#[test]
fn translation_check_monitor() {
    let (mut tc, control) = TranslationCheck::new();
    tc.prepare(48000.0);
    let mut l = noise(512);
    let mut r = noise(512);
    let mut c = noise(512);
    assert_rt_safe(|| {
        for p in Profile::ALL {
            control.set_profile(p);
            for _ in 0..8 {
                tc.process(&mut [&mut l[..], &mut r[..], &mut c[..]]);
            }
        }
        tc.process(&mut [&mut l[..]]);
    });
}
