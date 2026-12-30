#![allow(
    clippy::cast_possible_truncation,
    reason = "test signals are generated in f64 and narrowed to f32"
)]
#![allow(
    clippy::needless_range_loop,
    reason = "expectations index several buffers by the same frame"
)]

use std::sync::Arc;

use hyperion_core::AudioBuffer;

use super::*;
use crate::clip::{MemoryClipReader, ReadStatus, SourceInfo};
use crate::fade::{ClipFades, FadeCurve, FadeShape};

const SR: f64 = 48_000.0;

fn buffer_from(channels: &[Vec<f32>]) -> Arc<AudioBuffer> {
    let frames = channels.first().map_or(0, Vec::len);
    let mut buf = AudioBuffer::new(channels.len(), frames);
    for (ch, data) in channels.iter().enumerate() {
        buf.channel_mut(ch).copy_from_slice(data);
    }
    Arc::new(buf)
}

/// Deterministic white noise in `-1..1` (24-bit LCG output, exact in f32).
fn noise(channels: usize, frames: usize, seed: u64) -> Arc<AudioBuffer> {
    let mut state = seed;
    let data: Vec<Vec<f32>> = (0..channels)
        .map(|_| {
            (0..frames)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    (state >> 40) as f32 / 8_388_608.0 - 1.0
                })
                .collect()
        })
        .collect();
    buffer_from(&data)
}

/// Mono ramp: frame `i` holds `i`.
fn ramp(frames: usize) -> Arc<AudioBuffer> {
    buffer_from(&[(0..frames).map(|i| i as f32).collect()])
}

fn clip(start: i64, length: i64, source_end: i64) -> ClipPlayback {
    ClipPlayback {
        start,
        length,
        source_start: 0,
        source_end,
        source_offset: 0.0,
        ratio: 1.0,
        interpolation: Interpolation::Linear,
        reversed: false,
        gain: 1.0,
        pan: 0.0,
        muted: false,
        fades: ClipFades::NONE,
    }
}

fn idx(i: usize) -> i64 {
    i64::try_from(i).unwrap()
}

/// Renders `[range_start, range_start + total)` with blocks cycling through `partition`, into an
/// output prefilled with `fill`.
#[allow(clippy::too_many_arguments, reason = "test harness")]
fn render_range(
    renderer: &mut ClipRenderer,
    clip: &ClipPlayback,
    source: &Arc<AudioBuffer>,
    channels: usize,
    range_start: i64,
    total: usize,
    partition: &[usize],
    fill: f32,
) -> Vec<Vec<f32>> {
    let mut out = AudioBuffer::new(channels, total);
    out.view_mut().fill(fill);
    let mut reader = MemoryClipReader::new(Arc::clone(source), SR);
    let mut pos = 0;
    let mut k = 0;
    while pos < total {
        let n = partition[k % partition.len()].clamp(1, total - pos);
        let mut view = out.view_mut();
        let mut block = view.slice_mut(pos..pos + n);
        renderer.render(clip, &mut reader, range_start + idx(pos), &mut block);
        pos += n;
        k += 1;
    }
    (0..channels).map(|c| out.channel(c).to_vec()).collect()
}

fn render_once(
    clip: &ClipPlayback,
    source: &Arc<AudioBuffer>,
    channels: usize,
    range_start: i64,
    total: usize,
) -> Vec<Vec<f32>> {
    let mut renderer = ClipRenderer::new(channels, 512, ClipRenderer::DEFAULT_MAX_RATIO);
    render_range(
        &mut renderer,
        clip,
        source,
        channels,
        range_start,
        total,
        &[512],
        0.0,
    )
}

fn assert_bits_eq(a: &[Vec<f32>], b: &[Vec<f32>], what: &str) {
    assert_eq!(a.len(), b.len(), "{what}: channel count");
    for (ch, (x, y)) in a.iter().zip(b).enumerate() {
        assert_eq!(x.len(), y.len(), "{what}: frame count");
        for (i, (p, q)) in x.iter().zip(y).enumerate() {
            assert!(
                p.to_bits() == q.to_bits(),
                "{what}: channel {ch} frame {i}: {p} != {q}"
            );
        }
    }
}

fn assert_close(a: f32, b: f32, tol: f32, what: &str) {
    assert!((a - b).abs() <= tol, "{what}: {a} != {b} (tol {tol})");
}

fn curve(shape: FadeShape, tension: f32) -> FadeCurve {
    FadeCurve { shape, tension }
}

#[test]
fn scratch_is_sized_from_block_and_ratio() {
    let r = ClipRenderer::new(2, 512, 4.0);
    assert_eq!(r.scratch_frames(), 2048 + SCRATCH_MARGIN);
    assert_eq!(r.max_channels(), 2);
    let r = ClipRenderer::new(0, 0, f64::NAN);
    assert_eq!(r.scratch_frames(), SCRATCH_MARGIN);
    assert_eq!(r.max_channels(), 1);
    let r = ClipRenderer::new(1, 100, 0.25);
    assert_eq!(r.scratch_frames(), 100 + SCRATCH_MARGIN);
    // Chunks always fit the scratch.
    for ratio in [0.01, 0.5, 1.0, 1.37, 4.0, 7.3, 1000.0] {
        let n = chunk_frames(r.scratch_frames(), ratio);
        assert!(n >= 1);
        assert!(((n - 1) as f64) * ratio + 5.0 <= r.scratch_frames() as f64);
    }
}

#[test]
fn direct_copy_is_bit_exact_and_accumulates() {
    let source = noise(2, 1_000, 7);
    let mut c = clip(100, 500, 1_000);
    c.source_start = 10;
    c.source_offset = 3.0;
    c.gain = 0.5;
    assert!(c.is_direct_copy());
    let mut renderer = ClipRenderer::new(2, 64, 4.0);
    let out = render_range(&mut renderer, &c, &source, 2, 90, 600, &[64], 0.25);
    for ch in 0..2 {
        let src = source.channel(ch);
        for (i, v) in out[ch].iter().enumerate() {
            let t = 90 + i;
            let expected = if (100..600).contains(&t) {
                0.25 + src[10 + 3 + (t - 100)] * 0.5
            } else {
                0.25
            };
            assert_eq!(v.to_bits(), expected.to_bits(), "ch {ch} t {t}");
        }
    }
}

#[test]
fn direct_copy_applies_fades_and_pan_like_legacy() {
    let source = noise(1, 400, 3);
    let mut c = clip(0, 300, 400);
    c.gain = 0.8;
    c.pan = 0.5;
    c.fades = ClipFades {
        fade_in_curve: curve(FadeShape::Linear, 0.5),
        fade_out_curve: curve(FadeShape::SCurve, 0.7),
        fade_in_len: 40,
        fade_out_len: 50,
    };
    let out = render_once(&c, &source, 2, 0, 300);
    let src = source.channel(0);
    let gains = [0.8 * 0.5, 0.8 * 1.0_f32];
    for (ch, g) in gains.into_iter().enumerate() {
        for (o, v) in out[ch].iter().enumerate() {
            let oi = idx(o);
            let mut expected = src[o] * g;
            if c.fades.is_fading(oi, 300) {
                expected *= c.fades.gain_at(oi, 300);
            }
            // Accumulated into a zeroed output.
            let expected = 0.0 + expected;
            assert_eq!(v.to_bits(), expected.to_bits(), "ch {ch} frame {o}");
        }
    }
    // The fade-in starts from silence.
    assert_eq!(out[1][0].to_bits(), 0.0_f32.to_bits());
}

#[test]
fn linear_interpolation_matches_a_ramp() {
    let source = ramp(2_000);
    let mut c = clip(0, 3_000, 2_000);
    c.ratio = 0.75;
    c.source_offset = 10.5;
    assert!(!c.is_direct_copy());
    let out = render_once(&c, &source, 1, 0, 3_000);
    for (o, v) in out[0].iter().enumerate() {
        let p = 10.5 + o as f64 * 0.75;
        if p < 1_999.0 {
            assert_close(*v, p as f32, 1e-3, &format!("frame {o}"));
        } else if p < 2_000.0 {
            // Right neighbour clamped to the last readable frame (legacy).
            assert_eq!(v.to_bits(), 1_999.0_f32.to_bits(), "frame {o}");
        } else {
            assert_eq!(v.to_bits(), 0, "frame {o} past the source end");
        }
    }
}

#[test]
fn catmull_rom_reproduces_quadratics() {
    let f = |x: f64| ((x - 500.0) / 100.0).powi(2);
    let source = buffer_from(&[(0..1_000).map(|i| f(f64::from(i)) as f32).collect()]);
    let mut c = clip(0, 2_000, 1_000);
    c.ratio = 0.37;
    c.source_offset = 100.25;
    c.interpolation = Interpolation::CatmullRom;
    let out = render_once(&c, &source, 1, 0, 2_000);
    for (o, v) in out[0].iter().enumerate() {
        let p = 100.25 + o as f64 * 0.37;
        assert_close(*v, f(p) as f32, 1e-4, &format!("frame {o}"));
    }
}

#[test]
fn catmull_rom_beats_linear_on_a_sine() {
    let period = 16.0;
    let f = |x: f64| (2.0 * std::f64::consts::PI * x / period).sin();
    let source = buffer_from(&[(0..4_000).map(|i| f(f64::from(i)) as f32).collect()]);
    let mut c = clip(0, 2_000, 4_000);
    c.ratio = 1.618;
    c.source_offset = 20.0;
    let max_error = |interpolation| {
        let mut c = c;
        c.interpolation = interpolation;
        let out = render_once(&c, &source, 1, 0, 2_000);
        out[0]
            .iter()
            .enumerate()
            .map(|(o, v)| (f64::from(*v) - f(20.0 + o as f64 * 1.618)).abs())
            .fold(0.0, f64::max)
    };
    let linear = max_error(Interpolation::Linear);
    let cubic = max_error(Interpolation::CatmullRom);
    assert!(linear < 0.03, "linear error {linear}");
    assert!(
        cubic < linear / 2.0,
        "cubic error {cubic} vs linear {linear}"
    );
}

#[test]
fn catmull_rom_clamps_neighbours_at_the_range_edges() {
    let source = ramp(100);
    let mut c = clip(0, 12, 20);
    c.source_start = 10;
    c.source_offset = 0.5;
    c.interpolation = Interpolation::CatmullRom;
    let out = render_once(&c, &source, 1, 0, 12);
    // Hand-evaluated legacy kernel with clamped neighbours.
    assert_eq!(out[0][0].to_bits(), 10.4375_f32.to_bits());
    assert_eq!(out[0][1].to_bits(), 11.5_f32.to_bits());
    assert_eq!(out[0][8].to_bits(), 18.5625_f32.to_bits());
    assert_eq!(out[0][9].to_bits(), 19.0625_f32.to_bits());
    assert_eq!(out[0][10].to_bits(), 0);
    assert_eq!(out[0][11].to_bits(), 0);

    c.interpolation = Interpolation::Linear;
    let out = render_once(&c, &source, 1, 0, 12);
    assert_eq!(out[0][0].to_bits(), 10.5_f32.to_bits());
    assert_eq!(out[0][9].to_bits(), 19.0_f32.to_bits());
    assert_eq!(out[0][10].to_bits(), 0);
}

#[test]
fn reversed_playback_reads_backwards() {
    let source = ramp(100);
    let mut c = clip(0, 45, 50);
    c.source_start = 10;
    c.reversed = true;
    assert!(!c.is_direct_copy());
    let out = render_once(&c, &source, 1, 0, 45);
    for (o, v) in out[0].iter().enumerate() {
        let expected = if o < 40 { (49 - o) as f32 } else { 0.0 };
        assert_eq!(v.to_bits(), expected.to_bits(), "frame {o}");
    }
    // The file offset moves the reversed start inwards.
    c.source_offset = 2.0;
    let out = render_once(&c, &source, 1, 0, 45);
    assert_eq!(out[0][0].to_bits(), 47.0_f32.to_bits());
    assert_eq!(out[0][37].to_bits(), 10.0_f32.to_bits());
    assert_eq!(out[0][38].to_bits(), 0);
}

#[test]
fn reads_outside_the_source_are_silent() {
    let source = ramp(50);
    // Direct copy starting 5 frames before the source and running past its end.
    let mut c = clip(0, 80, 50);
    c.source_offset = -5.0;
    assert!(c.is_direct_copy());
    let out = render_once(&c, &source, 1, 0, 80);
    for (o, v) in out[0].iter().enumerate() {
        let expected = if (5..55).contains(&o) {
            (o - 5) as f32
        } else {
            0.0
        };
        assert_eq!(v.to_bits(), expected.to_bits(), "frame {o}");
    }
    // Interpolated read before the source start.
    c.source_offset = -5.5;
    c.ratio = 0.5;
    let out = render_once(&c, &source, 1, 0, 80);
    for (o, v) in out[0].iter().enumerate() {
        let p = -5.5 + o as f64 * 0.5;
        if p < 0.0 {
            assert_eq!(v.to_bits(), 0, "frame {o}");
        } else {
            assert_close(*v, p as f32, 1e-6, &format!("frame {o}"));
        }
    }
    // A source range beyond the actual source length is clamped to it.
    let mut c = clip(0, 80, 1_000);
    c.source_offset = 40.0;
    let out = render_once(&c, &source, 1, 0, 80);
    assert_eq!(out[0][9].to_bits(), 49.0_f32.to_bits());
    assert!(out[0][10..].iter().all(|v| v.to_bits() == 0));
}

#[test]
fn blocks_outside_the_clip_are_untouched() {
    let source = noise(2, 100, 1);
    let c = clip(1_000, 100, 100);
    let mut renderer = ClipRenderer::new(2, 64, 4.0);
    let mut reader = MemoryClipReader::new(Arc::clone(&source), SR);
    let mut out = AudioBuffer::new(2, 64);
    out.view_mut().fill(0.5);
    for start in [0, 936, 1_100, 5_000, -64] {
        let status = renderer.render(&c, &mut reader, start, &mut out.view_mut());
        assert_eq!(status, RenderStatus::default());
    }
    assert!(
        out.channel(0)
            .iter()
            .all(|v| v.to_bits() == 0.5_f32.to_bits())
    );
    // The block that touches the clip start by one frame.
    let status = renderer.render(&c, &mut reader, 937, &mut out.view_mut());
    assert_eq!(status.frames, 1);
}

#[test]
fn channel_mapping_and_pan_follow_legacy() {
    let mono = noise(1, 64, 11);
    let stereo = noise(2, 64, 12);
    let mut c = clip(0, 64, 64);
    c.gain = 0.5;
    c.pan = -0.25;

    // Mono source feeds both sides fully, balance applied.
    let out = render_once(&c, &mono, 2, 0, 64);
    for o in 0..64 {
        let s = mono.channel(0)[o];
        assert_eq!(out[0][o].to_bits(), (s * 0.5).to_bits());
        assert_eq!(out[1][o].to_bits(), (s * (0.5 * 0.75)).to_bits());
    }
    // Interpolated path: (sample * gain) * balance.
    let mut ci = c;
    ci.source_offset = 0.0;
    ci.ratio = 0.5;
    let out = render_once(&ci, &mono, 2, 0, 64);
    for o in 0..64 {
        let p = o as f64 * 0.5;
        let i0 = p.floor() as usize;
        let s0 = mono.channel(0)[i0];
        let s1 = mono.channel(0)[(i0 + 1).min(63)];
        let v = s0 + (s1 - s0) * (p - p.floor()) as f32;
        assert_eq!(out[0][o].to_bits(), (v * 0.5).to_bits());
        assert_eq!(out[1][o].to_bits(), ((v * 0.5) * 0.75).to_bits());
    }
    // Stereo source into a mono output: left channel only, no pan.
    let out = render_once(&c, &stereo, 1, 0, 64);
    for o in 0..64 {
        assert_eq!(out[0][o].to_bits(), (stereo.channel(0)[o] * 0.5).to_bits());
    }
    // Extra output channels reuse the last source channel with the right gain.
    let out = render_once(&c, &stereo, 3, 0, 64);
    for o in 0..64 {
        let r = stereo.channel(1)[o] * (0.5 * 0.75);
        assert_eq!(out[1][o].to_bits(), r.to_bits());
        assert_eq!(out[2][o].to_bits(), r.to_bits());
    }
}

#[test]
fn degenerate_clips_render_nothing() {
    let source = noise(2, 100, 5);
    let base = clip(0, 100, 100);
    let cases = [
        ClipPlayback {
            muted: true,
            ..base
        },
        ClipPlayback { length: 0, ..base },
        ClipPlayback {
            ratio: f64::NAN,
            ..base
        },
        ClipPlayback { ratio: 0.0, ..base },
        ClipPlayback {
            ratio: f64::INFINITY,
            ..base
        },
        ClipPlayback {
            source_start: 60,
            source_end: 40,
            ..base
        },
        ClipPlayback {
            source_offset: f64::NAN,
            ..base
        },
    ];
    for c in &cases {
        let out = render_once(c, &source, 2, 0, 100);
        assert!(
            out.iter().flatten().all(|v| v.to_bits() == 0),
            "{c:?} rendered audio"
        );
    }
    // A source without channels.
    let empty = Arc::new(AudioBuffer::new(0, 100));
    let out = render_once(&base, &empty, 2, 0, 100);
    assert!(out.iter().flatten().all(|v| v.to_bits() == 0));
}

/// The core guarantee: the same timeline range rendered with any block partition is
/// bit-identical, with non-integer ratios, fades, pan, reverse and chunked scratch reads.
#[test]
fn block_partition_invariance() {
    let source = noise(2, 20_000, 42);
    let fades = ClipFades {
        fade_in_curve: curve(FadeShape::SCurve, 0.3),
        fade_out_curve: curve(FadeShape::Exponential, 0.8),
        fade_in_len: 700,
        fade_out_len: 900,
    };
    let mut base = clip(1_000, 15_000, 19_000);
    base.source_start = 250;
    base.source_offset = 123.25;
    base.ratio = 0.873_1;
    base.gain = 0.8;
    base.pan = -0.3;
    base.fades = fades;

    let mut cases = vec![("linear", base)];
    let mut cubic = base;
    cubic.interpolation = Interpolation::CatmullRom;
    cases.push(("catmull-rom", cubic));
    let mut reversed = cubic;
    reversed.reversed = true;
    reversed.ratio = 1.37;
    cases.push(("reversed", reversed));
    let mut reversed_linear = base;
    reversed_linear.reversed = true;
    cases.push(("reversed linear", reversed_linear));
    let mut direct = base;
    direct.ratio = 1.0;
    direct.source_offset = 77.0;
    assert!(direct.is_direct_copy());
    cases.push(("direct", direct));
    let mut fast = base;
    fast.ratio = 7.3;
    fast.length = 2_400;
    cases.push(("ratio above the scratch size", fast));

    let partitions: [&[usize]; 7] = [
        &[1],
        &[7],
        &[32],
        &[64],
        &[512],
        &[13, 1, 250, 77, 3, 64],
        &[15_200],
    ];
    let range_start = 900;
    let total = 15_200;
    for (name, c) in cases {
        let mut big = ClipRenderer::new(2, total, 8.0);
        let reference = render_range(&mut big, &c, &source, 2, range_start, total, &[total], 0.0);
        let energy: f32 = reference.iter().flatten().map(|v| v.abs()).sum();
        assert!(energy > 100.0, "{name}: reference is silent");
        for partition in partitions {
            for mut renderer in [
                ClipRenderer::new(2, 64, ClipRenderer::DEFAULT_MAX_RATIO),
                ClipRenderer::new(2, 1, 1.0),
            ] {
                let out = render_range(
                    &mut renderer,
                    &c,
                    &source,
                    2,
                    range_start,
                    total,
                    partition,
                    0.0,
                );
                assert_bits_eq(&out, &reference, &format!("{name} {partition:?}"));
            }
        }
    }
}

/// Reader that never has data: every read is an underrun. Records the last prefetch hint.
struct StarvedReader {
    info: SourceInfo,
    last_hint: Option<(i64, f64)>,
}

impl ClipReader for StarvedReader {
    fn info(&self) -> SourceInfo {
        self.info
    }

    fn read(&mut self, _position: i64, out: &mut AudioViewMut<'_>) -> ReadStatus {
        out.clear();
        ReadStatus {
            valid_frames: 0,
            underrun: true,
        }
    }

    fn hint(&mut self, position: i64, rate: f64, _looping: bool) {
        self.last_hint = Some((position, rate));
    }
}

#[test]
fn underruns_and_hints_reach_the_caller() {
    let mut reader = StarvedReader {
        info: SourceInfo {
            sample_rate: SR,
            channels: 2,
            frames: 10_000,
        },
        last_hint: None,
    };
    let mut renderer = ClipRenderer::new(2, 64, 4.0);
    let mut out = AudioBuffer::new(2, 64);
    let mut c = clip(0, 1_000, 10_000);
    c.ratio = 0.5;
    let status = renderer.render(&c, &mut reader, 0, &mut out.view_mut());
    assert_eq!(
        status,
        RenderStatus {
            frames: 64,
            underrun: true
        }
    );
    assert!(out.channel(0).iter().all(|v| v.to_bits() == 0));
    let (position, rate) = reader.last_hint.unwrap();
    assert_eq!(position, 32);
    assert!((rate - 0.5).abs() < 1e-12);

    // Reverse playback hints backwards.
    c.reversed = true;
    renderer.render(&c, &mut reader, 0, &mut out.view_mut());
    let (position, rate) = reader.last_hint.unwrap();
    assert_eq!(position, 9_999 - 32);
    assert!((rate + 0.5).abs() < 1e-12);

    // Direct copy hints the next integer frame.
    let mut d = clip(0, 1_000, 10_000);
    d.source_offset = 5.0;
    renderer.render(&d, &mut reader, 64, &mut out.view_mut());
    let (position, rate) = reader.last_hint.unwrap();
    assert_eq!(position, 5 + 128);
    assert!((rate - 1.0).abs() < 1e-12);

    // No hint once the block reaches the clip end.
    reader.last_hint = None;
    renderer.render(&d, &mut reader, 960, &mut out.view_mut());
    assert!(reader.last_hint.is_none());
}
