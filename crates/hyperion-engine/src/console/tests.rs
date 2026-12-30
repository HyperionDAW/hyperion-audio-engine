#![allow(
    clippy::unwrap_used,
    clippy::float_cmp,
    clippy::cast_precision_loss,
    reason = "test code"
)]

use super::*;
use hyperion_core::AudioBuffer;

const SR: f64 = 48_000.0;
const BLOCK: usize = 256;

fn sine(hz: f64, frames: usize, level: f32) -> AudioBuffer {
    let mut buffer = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation, reason = "test signal")]
            let v = (core::f64::consts::TAU * hz * i as f64 / SR).sin() as f32;
            *s = v * level;
        }
    }
    buffer
}

/// Runs the stages over `buffer` in blocks of [`BLOCK`]: the input stage, then (the insert
/// chain being empty) the EQ and the dynamics.
fn run(rt: &mut ConsoleRt, buffer: &mut AudioBuffer) {
    let frames = buffer.frames();
    let mut block = AudioBuffer::new(2, BLOCK);
    let mut start = 0;
    while start < frames {
        let n = BLOCK.min(frames - start);
        block.set_frames(n);
        for ch in 0..2 {
            block.channel_mut(ch)[..n].copy_from_slice(&buffer.channel(ch)[start..start + n]);
        }
        rt.input(&mut block.view_mut());
        rt.output(&mut block.view_mut(), None);
        for ch in 0..2 {
            buffer.channel_mut(ch)[start..start + n].copy_from_slice(&block.channel(ch)[..n]);
        }
        start += n;
    }
}

/// RMS of the second half of `samples` in dB (the first half lets filters settle).
fn tail_db(samples: &[f32]) -> f32 {
    let tail = &samples[samples.len() / 2..];
    let power = tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32;
    10.0 * power.max(1e-20).log10()
}

fn input_on() -> ConsoleDesc {
    let mut desc = ConsoleDesc::default();
    desc.input.on = true;
    desc
}

#[test]
fn values_are_clamped_and_bad_ones_change_nothing() {
    let mut desc = ConsoleDesc::default();
    assert!(desc.set(ConsoleParam::TrimDb, 40.0));
    assert_eq!(desc.trim_db, TRIM_DB_MAX);
    assert!(desc.set(ConsoleParam::HpfSlope, 24.0));
    assert_eq!(desc.input.hpf_slope, 24);
    assert!(desc.set(ConsoleParam::Phase, 2.0));
    assert_eq!(desc.input.phase, ConsolePhase::Right);
    assert!(desc.set(ConsoleParam::BandGainDb(3), -30.0));
    assert_eq!(desc.eq.bands[3].gain_db, -18.0);
    assert!(desc.set(ConsoleParam::Order, 1.0));
    assert_eq!(desc.order, ConsoleOrder::DynThenEq);

    let before = desc;
    assert!(!desc.set(ConsoleParam::Drive, f32::NAN));
    assert!(!desc.set(ConsoleParam::BandQ(4), 1.0));
    assert!(!desc.set(ConsoleParam::Phase, 7.0));
    assert!(!desc.set(ConsoleParam::BandKind(0), -1.0));
    assert_eq!(desc, before);
    let mut wild = ConsoleDesc {
        trim_db: f32::INFINITY,
        ..ConsoleDesc::default()
    };
    wild.input.hpf_hz = 5.0;
    wild.input.lpf_slope = 13;
    let fixed = wild.sanitized();
    assert_eq!(fixed.trim_db, 0.0);
    assert_eq!(fixed.input.hpf_hz, 20.0);
    assert_eq!(fixed.input.lpf_slope, 12);
}

#[test]
fn a_strip_at_its_defaults_passes_the_signal_untouched() {
    let mut rt = ConsoleRt::new(ConsoleDesc::default(), SR);
    let original = sine(440.0, 4_000, 0.9);
    let mut buffer = sine(440.0, 4_000, 0.9);
    run(&mut rt, &mut buffer);
    assert_eq!(buffer.channel(0), original.channel(0));
    assert_eq!(buffer.channel(1), original.channel(1));
    assert!(rt.hpf.at_rest() && rt.lpf.at_rest());

    // The input switch off: polarity, filters and drive do nothing, the trim still applies.
    let mut desc = ConsoleDesc::default();
    desc.input.phase = ConsolePhase::Both;
    desc.input.hpf_on = true;
    desc.input.drive = 1.0;
    desc.trim_db = -6.0;
    let mut rt = ConsoleRt::new(desc, SR);
    let mut buffer = sine(440.0, 4_000, 0.5);
    run(&mut rt, &mut buffer);
    let gain = db_to_gain(-6.0);
    for (y, x) in buffer.channel(0).iter().zip(original.channel(0)) {
        assert!((y - x / 0.9 * 0.5 * gain).abs() < 1e-6);
    }
}

#[test]
fn trim_and_polarity_ramp_over_one_block_then_hold() {
    let mut rt = ConsoleRt::new(input_on(), SR);
    let mut block = AudioBuffer::new(2, BLOCK);
    block.view_mut().fill(0.5);
    rt.input(&mut block.view_mut());
    assert_eq!(block.channel(0)[BLOCK - 1], 0.5);

    assert!(rt.set(ConsoleParam::TrimDb, -6.0));
    assert!(rt.set(ConsoleParam::Phase, 1.0));
    block.view_mut().fill(0.5);
    rt.input(&mut block.view_mut());
    let target = 0.5 * db_to_gain(-6.0);
    // Left moves from +0.5 to -target without a jump; right only to the trim.
    let left = block.channel(0);
    assert!(left.windows(2).all(|w| (w[1] - w[0]).abs() < 0.01));
    assert!((left[BLOCK - 1] + target).abs() < 1e-5);
    assert!((block.channel(1)[BLOCK - 1] - target).abs() < 1e-5);

    block.view_mut().fill(0.5);
    rt.input(&mut block.view_mut());
    assert!(block.channel(0).iter().all(|s| (s + target).abs() < 1e-6));
    assert!(block.channel(1).iter().all(|s| (s - target).abs() < 1e-6));
}

#[test]
fn the_filters_cut_at_their_slope_and_pass_the_band() {
    let mut desc = input_on();
    desc.input.hpf_on = true;
    desc.input.hpf_hz = 200.0;
    desc.input.hpf_slope = 24;
    desc.input.lpf_on = true;
    desc.input.lpf_hz = 4_000.0;
    desc.input.lpf_slope = 12;
    let reference = tail_db(sine(1_000.0, 24_000, 0.5).channel(0));
    let measure = |desc: ConsoleDesc, hz: f64| {
        let mut rt = ConsoleRt::new(desc, SR);
        let mut buffer = sine(hz, 24_000, 0.5);
        run(&mut rt, &mut buffer);
        tail_db(buffer.channel(0)) - reference
    };
    // Two octaves under a 24 dB/octave high-pass: about -48 dB.
    let low = measure(desc, 50.0);
    assert!(low < -40.0, "{low}");
    // An octave and a bit over a 12 dB/octave low-pass.
    let high = measure(desc, 10_000.0);
    assert!(high < -14.0, "{high}");
    let band = measure(desc, 1_000.0);
    assert!(band.abs() < 0.5, "{band}");

    // 12 dB/octave high-pass: about half the cut of the 24 dB one.
    desc.input.hpf_slope = 12;
    let gentle = measure(desc, 50.0);
    assert!(gentle > low + 15.0 && gentle < -18.0, "{gentle}");
}

#[test]
fn a_filter_switched_on_and_off_ramps_and_then_costs_nothing() {
    let mut rt = ConsoleRt::new(input_on(), SR);
    let mut buffer = sine(60.0, 48_000, 0.5);
    // Switched on a few blocks in: no step in the output.
    let mut block = AudioBuffer::new(2, BLOCK);
    let mut previous = 0.0f32;
    let mut largest_step = 0.0f32;
    for (n, chunk) in buffer.channel_mut(0).chunks_mut(BLOCK).enumerate() {
        if n == 8 {
            assert!(rt.set(ConsoleParam::HpfOn, 1.0));
            assert!(rt.set(ConsoleParam::HpfHz, 1_000.0));
        }
        if n == 100 {
            assert!(rt.set(ConsoleParam::HpfOn, 0.0));
        }
        block.set_frames(chunk.len());
        block.channel_mut(0).copy_from_slice(chunk);
        block.channel_mut(1).copy_from_slice(chunk);
        rt.input(&mut block.view_mut());
        for &s in block.channel(0) {
            largest_step = largest_step.max((s - previous).abs());
            previous = s;
        }
    }
    // A 60 Hz sine at 0.5 moves at most 0.004 per sample; the coefficient ramp adds a small
    // transient (0.013 measured), far from the jump of a filter switched in at once.
    assert!(largest_step < 0.02, "{largest_step}");
    // Back to a pass-through at rest: the filter is skipped again.
    assert!(rt.hpf.at_rest());
}

#[test]
fn drive_saturates_loud_signals_and_starts_from_the_dry_signal() {
    let mut desc = input_on();
    desc.input.drive = 1.0;
    let mut rt = ConsoleRt::new(desc, SR);
    let mut buffer = sine(200.0, 9_600, 1.0);
    run(&mut rt, &mut buffer);
    let peak = buffer.channel(0).iter().fold(0.0f32, |m, s| m.max(s.abs()));
    // +24 dB into the clipper, half of it back out: the ceiling is a quarter, times the
    // makeup that keeps a -18 dBFS sine at its level.
    let ceiling = 0.25 * super::drive::makeup(ConsoleCharacter::Clean, 1.0);
    assert!(
        peak <= ceiling * 1.01 && peak > ceiling * 0.96,
        "{peak} {ceiling}"
    );

    // A little drive is mostly the dry signal.
    desc.input.drive = 0.01;
    let mut rt = ConsoleRt::new(desc, SR);
    let original = sine(200.0, 9_600, 0.1);
    let mut buffer = sine(200.0, 9_600, 0.1);
    run(&mut rt, &mut buffer);
    let largest = buffer
        .channel(0)
        .iter()
        .zip(original.channel(0))
        .fold(0.0f32, |m, (y, x)| m.max((y - x).abs()));
    assert!(largest < 0.002, "{largest}");
}

#[test]
fn a_console_started_on_a_playing_track_ramps_in_from_a_pass_through() {
    // Every stage busy: trim, high-pass, drive, an EQ boost and the compressor.
    let mut desc = input_on();
    desc.trim_db = 6.0;
    desc.input.hpf_on = true;
    desc.input.drive = 0.2;
    desc.eq.on = true;
    desc.eq.bands[1].gain_db = 6.0;
    desc.dynamics.comp.on = true;
    desc.dynamics.comp.threshold_db = -30.0;
    let level = 0.25;
    let mut started = ConsoleRt::new(desc, SR);
    started.start_from(1.0);
    let mut buffer = sine(200.0, 48_000, level);
    let original = sine(200.0, 48_000, level);
    run(&mut started, &mut buffer);
    // The first samples are the input itself: nothing switched on at once.
    for i in 0..8 {
        assert!(
            (buffer.channel(0)[i] - original.channel(0)[i]).abs() < 5e-3,
            "{i}"
        );
    }
    // Then it settles where a console built at those settings plays.
    let mut settled = ConsoleRt::new(desc, SR);
    let mut reference = sine(200.0, 48_000, level);
    run(&mut settled, &mut reference);
    let tail = 40_000..48_000;
    let difference = buffer.channel(0)[tail.clone()]
        .iter()
        .zip(&reference.channel(0)[tail])
        .fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
    assert!(difference < 1e-3, "{difference}");

    // A start gain is where the trim ramps from: at the trim's own gain nothing moves.
    let flat = ConsoleDesc {
        trim_db: 6.0,
        ..ConsoleDesc::default()
    };
    let mut rt = ConsoleRt::new(flat, SR);
    rt.start_from(db_to_gain(6.0));
    let mut block = AudioBuffer::new(2, BLOCK);
    for _ in 0..8 {
        block.view_mut().fill(0.5);
        rt.input(&mut block.view_mut());
        assert!(
            block
                .channel(0)
                .iter()
                .all(|s| (s - 0.5 * db_to_gain(6.0)).abs() < 1e-5)
        );
    }
}

#[test]
fn a_new_plan_takes_over_the_running_filters() {
    let mut desc = input_on();
    desc.input.hpf_on = true;
    let mut old = ConsoleRt::new(desc, SR);
    let mut buffer = sine(100.0, 4_096, 0.5);
    run(&mut old, &mut buffer);
    // Same settings in the next plan: the state carries over, so the output goes on as if
    // nothing happened.
    let mut new = ConsoleRt::new(desc, SR);
    new.adopt(&old);
    let mut a = sine(100.0, BLOCK, 0.5);
    let mut b = sine(100.0, BLOCK, 0.5);
    run(&mut old, &mut a);
    run(&mut new, &mut b);
    assert_eq!(a.channel(0), b.channel(0));
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

/// Peak of the last quarter of `samples` in dB (the rest lets envelopes settle).
fn settled_peak_db(samples: &[f32]) -> f32 {
    20.0 * peak(&samples[samples.len() * 3 / 4..]).max(1e-9).log10()
}

fn eq_on() -> ConsoleDesc {
    let mut desc = ConsoleDesc::default();
    desc.eq.on = true;
    desc
}

fn comp(threshold_db: f32, ratio: f32) -> ConsoleDesc {
    let mut desc = ConsoleDesc::default();
    let c = &mut desc.dynamics.comp;
    c.on = true;
    c.threshold_db = threshold_db;
    c.ratio = ratio;
    c.knee_db = 0.0;
    c.attack_ms = 1.0;
    c.release_ms = 100.0;
    desc
}

/// Largest change between neighbouring samples of channel 0 while `buffer` runs block by
/// block, with `change` called before each block (its index given).
fn largest_step(
    rt: &mut ConsoleRt,
    buffer: &AudioBuffer,
    mut change: impl FnMut(&mut ConsoleRt, usize),
) -> f32 {
    let mut block = AudioBuffer::new(2, BLOCK);
    let (mut previous, mut largest) = (0.0f32, 0.0f32);
    for (n, chunk) in buffer.channel(0).chunks(BLOCK).enumerate() {
        change(rt, n);
        block.set_frames(chunk.len());
        block.channel_mut(0).copy_from_slice(chunk);
        block.channel_mut(1).copy_from_slice(chunk);
        rt.input(&mut block.view_mut());
        rt.output(&mut block.view_mut(), None);
        for &s in block.channel(0) {
            largest = largest.max((s - previous).abs());
            previous = s;
        }
    }
    largest
}

#[test]
fn eq_bands_boost_and_cut_around_their_frequency() {
    let mut desc = eq_on();
    // Low shelf at 100 Hz.
    desc.eq.bands[0].gain_db = -6.0;
    desc.eq.bands[2] = ConsoleBand {
        on: true,
        kind: ConsoleBandKind::Bell,
        hz: 2_000.0,
        gain_db: 12.0,
        q: 1.0,
    };
    let measure = |desc: ConsoleDesc, hz: f64| {
        let reference = tail_db(sine(hz, 24_000, 0.1).channel(0));
        let mut rt = ConsoleRt::new(desc, SR);
        let mut buffer = sine(hz, 24_000, 0.1);
        run(&mut rt, &mut buffer);
        tail_db(buffer.channel(0)) - reference
    };
    let bell = measure(desc, 2_000.0);
    assert!((bell - 12.0).abs() < 0.3, "{bell}");
    let shelf = measure(desc, 25.0);
    assert!((shelf + 6.0).abs() < 0.5, "{shelf}");
    let between = measure(desc, 500.0);
    assert!(between.abs() < 2.0, "{between}");

    // The EQ switch off (or the band off): nothing happens.
    let mut off = desc;
    off.eq.on = false;
    assert!(measure(off, 2_000.0).abs() < 1e-3);
    let mut band_off = desc;
    band_off.eq.bands[2].on = false;
    assert!(measure(band_off, 2_000.0).abs() < 0.2);
}

#[test]
fn an_eq_band_moved_live_ramps_and_comes_back_to_rest() {
    let mut rt = ConsoleRt::new(eq_on(), SR);
    let buffer = sine(1_000.0, 48_000, 0.25);
    let step = largest_step(&mut rt, &buffer, |rt, n| {
        if n == 10 {
            assert!(rt.set(ConsoleParam::BandGainDb(1), 18.0));
            assert!(rt.set(ConsoleParam::BandHz(1), 1_000.0));
        }
        if n == 60 {
            assert!(rt.set(ConsoleParam::BandKind(1), 2.0));
        }
        if n == 120 {
            assert!(rt.set(ConsoleParam::BandGainDb(1), 0.0));
        }
    });
    // A 1 kHz sine at 0.25 moves at most 0.033 per sample; +18 dB makes that 0.26. The ramps
    // add no jump on top.
    assert!(step < 0.3, "{step}");
    let mut block = sine(1_000.0, BLOCK, 0.25);
    let original = sine(1_000.0, BLOCK, 0.25);
    run(&mut rt, &mut block);
    assert_eq!(block.channel(0), original.channel(0));
}

#[test]
fn the_compressor_reduces_by_its_ratio_and_adds_makeup() {
    // 0 dBFS peak, threshold -20 dB, ratio 4: 20 dB over becomes 5, a 15 dB reduction.
    let mut rt = ConsoleRt::new(comp(-20.0, 4.0), SR);
    let mut buffer = sine(1_000.0, 24_000, 1.0);
    run(&mut rt, &mut buffer);
    let out = settled_peak_db(buffer.channel(0));
    assert!((out + 15.0).abs() < 0.5, "{out}");
    let (gate, reduction) = rt.reduction();
    assert_eq!(gate, 0.0);
    assert!((reduction - 15.0).abs() < 0.5, "{reduction}");

    // Under the threshold the signal passes as it is.
    let mut rt = ConsoleRt::new(comp(-20.0, 4.0), SR);
    let original = sine(1_000.0, 24_000, 0.05);
    let mut buffer = sine(1_000.0, 24_000, 0.05);
    run(&mut rt, &mut buffer);
    let largest = buffer
        .channel(0)
        .iter()
        .zip(original.channel(0))
        .fold(0.0f32, |m, (y, x)| m.max((y - x).abs()));
    assert!(largest < 1e-6, "{largest}");

    // Makeup lifts the result.
    let mut desc = comp(-20.0, 4.0);
    desc.dynamics.comp.makeup_db = 6.0;
    let mut rt = ConsoleRt::new(desc, SR);
    let mut buffer = sine(1_000.0, 24_000, 1.0);
    run(&mut rt, &mut buffer);
    let out = settled_peak_db(buffer.channel(0));
    assert!((out + 9.0).abs() < 0.5, "{out}");

    // A soft knee reduces a level at the threshold a little; a hard one not at all.
    let mut soft = comp(-20.0, 4.0);
    soft.dynamics.comp.knee_db = 12.0;
    let level = db_to_gain(-20.0);
    for (desc, lo, hi) in [(soft, 0.5, 2.0), (comp(-20.0, 4.0), -0.01, 0.01)] {
        let mut rt = ConsoleRt::new(desc, SR);
        let mut buffer = sine(1_000.0, 24_000, level);
        run(&mut rt, &mut buffer);
        let reduction = -20.0 - settled_peak_db(buffer.channel(0));
        assert!(reduction > lo && reduction < hi, "{reduction}");
    }
}

#[test]
fn the_gate_closes_to_its_range_and_opens_on_a_loud_signal() {
    let mut desc = ConsoleDesc::default();
    let g = &mut desc.dynamics.gate;
    g.on = true;
    g.threshold_db = -40.0;
    g.range_db = -30.0;
    g.attack_ms = 0.1;
    g.release_ms = 20.0;
    // Quiet (-60 dB): closed, 30 dB down.
    let mut rt = ConsoleRt::new(desc, SR);
    let mut buffer = sine(500.0, 24_000, 0.001);
    run(&mut rt, &mut buffer);
    let out = settled_peak_db(buffer.channel(0));
    assert!((out + 90.0).abs() < 0.5, "{out}");
    let (gate, comp) = rt.reduction();
    assert!((gate - 30.0).abs() < 0.5 && comp == 0.0, "{gate} {comp}");

    // Loud (-20 dB) after the quiet part: open again, untouched.
    let mut buffer = sine(500.0, 24_000, 0.1);
    run(&mut rt, &mut buffer);
    let out = settled_peak_db(buffer.channel(0));
    assert!((out + 20.0).abs() < 0.05, "{out}");

    // A low tone just over the threshold does not chatter: once its first quiet samples have
    // passed, the gate stays open.
    let mut rt = ConsoleRt::new(desc, SR);
    let mut buffer = sine(30.0, 48_000, db_to_gain(-38.0));
    run(&mut rt, &mut buffer);
    let settled = rt.reduction().0;
    assert!(settled < 0.01, "{settled}");
}

/// A strip saved with its gate and compressor on starts at its settings: the first samples do
/// not depend on the block length, so an export starts as the playback does.
#[test]
fn a_new_strips_dynamics_start_the_same_at_every_block_length() {
    let mut desc = comp(-30.0, 8.0);
    desc.dynamics.comp.makeup_db = 6.0;
    desc.dynamics.gate.on = true;
    desc.dynamics.gate.threshold_db = -20.0;
    let render = |length: usize| {
        let mut rt = ConsoleRt::new(desc, SR);
        let mut out = sine(440.0, 2_048, 0.5);
        for start in (0..out.frames()).step_by(length) {
            let mut block = AudioBuffer::new(2, length);
            for ch in 0..2 {
                block
                    .channel_mut(ch)
                    .copy_from_slice(&out.channel(ch)[start..start + length]);
            }
            rt.output(&mut block.view_mut(), None);
            for ch in 0..2 {
                out.channel_mut(ch)[start..start + length].copy_from_slice(block.channel(ch));
            }
        }
        out
    };
    let long = render(512);
    for length in [64, 256] {
        let short = render(length);
        assert_eq!(short.channel(0), long.channel(0), "blocks of {length}");
        assert_eq!(short.channel(1), long.channel(1), "blocks of {length}");
    }
}

#[test]
fn dynamics_switched_on_and_off_fade_and_then_pass_the_signal_untouched() {
    let mut desc = comp(-30.0, 10.0);
    desc.dynamics.comp.on = false;
    desc.dynamics.gate.threshold_db = -20.0;
    let mut rt = ConsoleRt::new(desc, SR);
    let buffer = sine(100.0, 48_000, 0.5);
    let step = largest_step(&mut rt, &buffer, |rt, n| {
        if n == 10 {
            assert!(rt.set(ConsoleParam::CompOn, 1.0));
        }
        if n == 60 {
            assert!(rt.set(ConsoleParam::GateOn, 1.0));
        }
        if n == 100 {
            assert!(rt.set(ConsoleParam::CompOn, 0.0));
            assert!(rt.set(ConsoleParam::GateOn, 0.0));
        }
    });
    // A 100 Hz sine at 0.5 moves at most 0.0066 per sample.
    assert!(step < 0.01, "{step}");
    let original = sine(100.0, BLOCK, 0.5);
    let mut block = sine(100.0, BLOCK, 0.5);
    run(&mut rt, &mut block);
    assert_eq!(block.channel(0), original.channel(0));
    assert_eq!(rt.reduction(), (0.0, 0.0));
}

#[test]
fn the_order_switch_cross_fades_to_the_other_order() {
    // EQ +12 dB in front of a compressor is squashed; behind it, it is not.
    let mut desc = comp(-20.0, 20.0);
    desc.eq.on = true;
    desc.eq.bands[1].hz = 1_000.0;
    desc.eq.bands[1].gain_db = 12.0;
    let level = |order| {
        let mut desc = desc;
        desc.order = order;
        let mut rt = ConsoleRt::new(desc, SR);
        let mut buffer = sine(1_000.0, 24_000, 0.5);
        run(&mut rt, &mut buffer);
        settled_peak_db(buffer.channel(0))
    };
    let eq_first = level(ConsoleOrder::EqThenDyn);
    let dyn_first = level(ConsoleOrder::DynThenEq);
    assert!(dyn_first > eq_first + 8.0, "{eq_first} {dyn_first}");

    let mut rt = ConsoleRt::new(desc, SR);
    let buffer = sine(1_000.0, 48_000, 0.5);
    let step = largest_step(&mut rt, &buffer, |rt, n| {
        if n == 60 {
            assert!(rt.set(ConsoleParam::Order, 1.0));
        }
    });
    // The louder order's sine moves at most 0.33 per sample; the switch adds no jump.
    assert!(step < 0.36, "{step}");
    let mut buffer = sine(1_000.0, 24_000, 0.5);
    run(&mut rt, &mut buffer);
    let after = settled_peak_db(buffer.channel(0));
    assert!((after - dyn_first).abs() < 0.2, "{after} {dyn_first}");
}

#[test]
fn a_new_plan_takes_over_the_running_dynamics_and_eq() {
    let mut desc = comp(-30.0, 6.0);
    desc.eq.on = true;
    desc.eq.bands[3].gain_db = 6.0;
    let mut old = ConsoleRt::new(desc, SR);
    let mut buffer = sine(300.0, 9_600, 0.8);
    run(&mut old, &mut buffer);
    let mut new = ConsoleRt::new(desc, SR);
    new.adopt(&old);
    let mut a = sine(300.0, BLOCK, 0.8);
    let mut b = sine(300.0, BLOCK, 0.8);
    run(&mut old, &mut a);
    run(&mut new, &mut b);
    assert_eq!(a.channel(0), b.channel(0));
}

#[test]
fn a_keyed_compressor_follows_its_key_and_rests_without_one() {
    // Quiet programme (-26 dBFS), loud key (0 dBFS), threshold -20 dB, ratio 4: the key is 20 dB
    // over, so the programme drops by 15 dB; on its own signal it would not be touched.
    let mut desc = comp(-20.0, 4.0);
    desc.dynamics.comp.keyed = true;
    let level = db_to_gain(-26.0);
    let run_keyed = |key: Option<&AudioBuffer>| {
        let mut rt = ConsoleRt::new(desc, SR);
        let mut out = Vec::new();
        for _ in 0..(24_000 / BLOCK) {
            let mut block = sine(1_000.0, BLOCK, level);
            rt.output(&mut block.view_mut(), key.map(|k| k.view()).as_ref());
            out.extend_from_slice(block.channel(0));
        }
        (out, rt.reduction().1)
    };
    let key = sine(250.0, BLOCK, 1.0);
    let (out, reduction) = run_keyed(Some(&key));
    let drop = -26.0 - settled_peak_db(&out);
    assert!((drop - 15.0).abs() < 0.7, "{drop}");
    assert!((reduction - 15.0).abs() < 0.7, "{reduction}");

    // No key: silence, so nothing is reduced, although the programme is over this threshold
    // and would be compressed on its own signal.
    let mut loud = desc;
    loud.dynamics.comp.threshold_db = -40.0;
    let mut rt = ConsoleRt::new(loud, SR);
    let mut block = sine(1_000.0, BLOCK, level);
    let original = block.channel(0).to_vec();
    for _ in 0..8 {
        block.channel_mut(0).copy_from_slice(&original);
        rt.output(&mut block.view_mut(), None);
    }
    assert_eq!(rt.reduction(), (0.0, 0.0));
    assert!((block.channel(0)[BLOCK - 1] - original[BLOCK - 1]).abs() < 1e-6);
}

#[test]
fn every_drive_character_saturates_and_a_switch_cross_fades() {
    let characters = [
        ConsoleCharacter::Clean,
        ConsoleCharacter::Tube,
        ConsoleCharacter::Tape,
        ConsoleCharacter::Transformer,
    ];
    for character in characters {
        let mut desc = input_on();
        desc.input.drive = 1.0;
        desc.input.character = character;
        let mut rt = ConsoleRt::new(desc, SR);
        let mut buffer = sine(200.0, 24_000, 1.0);
        run(&mut rt, &mut buffer);
        // +24 dB into a curve that gives 12 dB back: a full-scale sine stays bounded.
        let top = peak(&buffer.channel(0)[12_000..]);
        assert!(top > 0.05 && top < 1.5, "{character:?}: {top}");
    }
    // Switching the character while driving moves without a jump.
    let mut desc = input_on();
    desc.input.drive = 0.6;
    let mut rt = ConsoleRt::new(desc, SR);
    let mut warm = sine(100.0, 4_096, 0.5);
    run(&mut rt, &mut warm);
    for (n, index) in [1u8, 2, 3, 0, 2, 1].into_iter().enumerate() {
        let character = characters[usize::from(index)];
        assert!(rt.set(ConsoleParam::DriveCharacter, f32::from(index)));
        let mut block = AudioBuffer::new(2, BLOCK);
        for ch in 0..2 {
            for (i, s) in block.channel_mut(ch).iter_mut().enumerate() {
                let t = (4_096 + n * BLOCK + i) as f64 / SR;
                #[allow(clippy::cast_possible_truncation, reason = "test signal")]
                let v = (core::f64::consts::TAU * 100.0 * t).sin() as f32;
                *s = 0.5 * v;
            }
        }
        rt.input(&mut block.view_mut());
        let left = block.channel(0);
        let largest = left
            .windows(2)
            .fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(largest < 0.05, "{character:?}: {largest}");
    }
}

#[test]
fn every_modulated_number_reads_back_what_it_was_set_to_and_its_span_round_trips() {
    let params = [
        ConsoleParam::TrimDb,
        ConsoleParam::HpfHz,
        ConsoleParam::LpfHz,
        ConsoleParam::Drive,
        ConsoleParam::BandHz(2),
        ConsoleParam::BandGainDb(1),
        ConsoleParam::BandQ(3),
        ConsoleParam::GateThresholdDb,
        ConsoleParam::GateRangeDb,
        ConsoleParam::GateAttackMs,
        ConsoleParam::GateReleaseMs,
        ConsoleParam::CompThresholdDb,
        ConsoleParam::CompRatio,
        ConsoleParam::CompAttackMs,
        ConsoleParam::CompReleaseMs,
        ConsoleParam::CompKneeDb,
        ConsoleParam::CompMakeupDb,
    ];
    for param in params {
        let range = param.modulation_range().expect("a number");
        let mut desc = ConsoleDesc::default();
        let middle = range.value_at(0.5);
        assert!(desc.set(param, middle), "{param:?}");
        let read = desc.number(param).expect("a number");
        assert!(
            (read - middle).abs() <= middle.abs() * 1.0e-5,
            "{param:?} {read}"
        );
        assert!((range.position(middle) - 0.5).abs() < 1.0e-5, "{param:?}");
        assert!((range.offset(middle, 2.0) - range.max).abs() <= range.max.abs() * 1.0e-5);
        assert!(
            (range.offset(middle, -2.0) - range.min).abs() <= range.min.abs() * 1.0e-5 + 1.0e-6
        );
    }
    // Frequencies move in octaves: half the HPF span from 20 Hz is the geometric middle.
    let hpf = ConsoleParam::HpfHz.modulation_range().unwrap();
    assert!((hpf.offset(20.0, 0.5) - (20.0f32 * 1_000.0).sqrt()).abs() < 0.01);
    for switch in [
        ConsoleParam::InputOn,
        ConsoleParam::Phase,
        ConsoleParam::HpfSlope,
        ConsoleParam::DriveCharacter,
        ConsoleParam::BandKind(0),
        ConsoleParam::CompOn,
        ConsoleParam::Order,
    ] {
        assert!(switch.modulation_range().is_none(), "{switch:?}");
        assert!(
            ConsoleDesc::default().number(switch).is_none(),
            "{switch:?}"
        );
    }
}

#[test]
fn a_modulated_eq_band_glides_each_block_and_the_stored_settings_stay() {
    let mut base = ConsoleDesc::default();
    base.eq.on = true;
    base.eq.bands[1].gain_db = 12.0;
    let mut rt = ConsoleRt::new(base, SR);
    let frames = 256;
    let range = ConsoleParam::BandHz(1).modulation_range().unwrap();
    let mut largest = 0.0f32;
    let mut last = 0.0f32;
    for block in 0..200 {
        // An LFO-like sweep of the band's frequency, one value per block.
        #[allow(clippy::cast_precision_loss, reason = "test")]
        let phase = (block as f32 * 0.2).sin();
        let mut effective = *rt.base();
        assert!(effective.set(ConsoleParam::BandHz(1), range.offset(400.0, 0.2 * phase)));
        rt.modulate(&effective, frames);
        // A 400 Hz sine that continues across the blocks.
        let mut buffer = AudioBuffer::new(2, frames);
        for ch in 0..2 {
            for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
                #[allow(clippy::cast_precision_loss, reason = "test signal")]
                let t = (block * frames + i) as f64 / SR;
                #[allow(clippy::cast_possible_truncation, reason = "test signal")]
                let v = (core::f64::consts::TAU * 400.0 * t).sin() as f32;
                *s = 0.25 * v;
            }
        }
        rt.output(&mut buffer.view_mut(), None);
        for s in buffer.channel(0) {
            largest = largest.max((s - last).abs());
            last = *s;
        }
    }
    // The sine boosted by at most 12 dB (amplitude 1) moves at most 0.053 per sample at
    // 48 kHz; a coefficient jump would step well above that.
    assert!(largest < 0.1, "a step of {largest}");
    assert_eq!(*rt.base(), base.sanitized());
}

/// Cost of one modulated block: every filter on, the HPF, the LPF and all four EQ
/// bands moving each block, against the same strip unmodulated. Run with
/// `cargo test -p hyperion-engine --release --lib -- --ignored measure_modulated_console_cost --nocapture`.
#[test]
#[ignore = "measurement"]
fn measure_modulated_console_cost() {
    let mut base = input_on();
    base.input.hpf_on = true;
    base.input.lpf_on = true;
    base.eq.on = true;
    for band in &mut base.eq.bands {
        band.gain_db = 6.0;
    }
    let frames = 256;
    let blocks = 20_000;
    let moving = [
        ConsoleParam::HpfHz,
        ConsoleParam::LpfHz,
        ConsoleParam::BandHz(0),
        ConsoleParam::BandHz(1),
        ConsoleParam::BandHz(2),
        ConsoleParam::BandHz(3),
    ];
    let mut best = [f64::MAX; 2];
    for _ in 0..5 {
        for (k, modulated) in [false, true].into_iter().enumerate() {
            let mut rt = ConsoleRt::new(base, SR);
            let mut buffer = sine(300.0, frames, 0.25);
            let start = std::time::Instant::now();
            for block in 0..blocks {
                if modulated {
                    let mut effective = *rt.base();
                    #[allow(clippy::cast_precision_loss, reason = "measurement")]
                    let amount = 0.1 * (block as f32 * 0.05).sin();
                    for param in moving {
                        let range = param.modulation_range().unwrap();
                        let from = effective.number(param).unwrap();
                        effective.set(param, range.offset(from, amount));
                    }
                    rt.modulate(&effective, frames);
                }
                rt.input(&mut buffer.view_mut());
                rt.output(&mut buffer.view_mut(), None);
            }
            #[allow(clippy::cast_precision_loss, reason = "measurement")]
            let per_block = start.elapsed().as_secs_f64() * 1.0e6 / blocks as f64;
            best[k] = best[k].min(per_block);
        }
    }
    println!(
        "256-frame stereo block: unmodulated {:.2} us, six filters modulated {:.2} us (+{:.2} us)",
        best[0],
        best[1],
        best[1] - best[0]
    );
}
