//! Warp markers as a time map on the pitch-locked path ([`WarpTimeMap`]): measured against
//! the constant-speed grain path, by onset position, by pitch, inside loop passes.
#![allow(
    clippy::float_cmp,
    clippy::unwrap_used,
    clippy::print_stderr,
    reason = "tests compare measured positions and print what they measured"
)]

use super::*;

const RATE: f64 = 48_000.0;

fn info(frames: usize) -> SourceInfo {
    SourceInfo {
        sample_rate: RATE,
        channels: 1,
        frames: frames as u64,
    }
}

fn params(length_beats: f64) -> AudioClipParams {
    AudioClipParams {
        length_beats,
        ..AudioClipParams::default()
    }
}

fn mono(samples: impl Iterator<Item = f32>, frames: usize) -> Arc<AudioBuffer> {
    let mut buffer = AudioBuffer::new(1, frames);
    for (slot, s) in buffer.channel_mut(0).iter_mut().zip(samples) {
        *slot = s;
    }
    Arc::new(buffer)
}

fn sine(frames: usize, hz: f64) -> Arc<AudioBuffer> {
    mono(
        (0..frames).map(|i| (core::f64::consts::TAU * hz * i as f64 / RATE).sin() as f32),
        frames,
    )
}

/// Silence with a 50 ms decaying 1 kHz burst from frame `at` on.
fn burst(frames: usize, at: usize) -> Arc<AudioBuffer> {
    mono(
        (0..frames).map(|i| {
            if i < at || i >= at + 2_400 {
                return 0.0;
            }
            let t = (i - at) as f64 / RATE;
            ((core::f64::consts::TAU * 1_000.0 * t).sin() * (-t * 60.0).exp()) as f32
        }),
        frames,
    )
}

/// A mixture of tones (no silence): what a constant-speed comparison reads.
fn tones(frames: usize) -> Arc<AudioBuffer> {
    mono(
        (0..frames).map(|i| {
            let t = i as f64 / RATE;
            (0.4 * (core::f64::consts::TAU * 220.0 * t).sin()
                + 0.3 * (core::f64::consts::TAU * 587.0 * t).sin()
                + 0.2 * (core::f64::consts::TAU * 1_330.0 * t).sin()) as f32
        }),
        frames,
    )
}

fn markers(pairs: &[(f64, f64)]) -> Vec<WarpMarker> {
    pairs
        .iter()
        .map(|&(clip_seconds, source_seconds)| WarpMarker {
            clip_seconds,
            source_seconds,
        })
        .collect()
}

fn stretched(warp_markers: Vec<WarpMarker>) -> ClipStretchParams {
    ClipStretchParams {
        use_time_stretch: true,
        warp_markers,
        ..ClipStretchParams::default()
    }
}

fn reader(
    buffer: &Arc<AudioBuffer>,
    params: &AudioClipParams,
    stretch: &ClipStretchParams,
    length: u64,
) -> StretchedSource {
    let plan = StretchPlan::resolve(params, stretch, &info(buffer.frames()), 120.0, RATE, false);
    StretchedSource::new(
        Arc::clone(buffer),
        stretch.warp_markers.clone().into(),
        plan,
        length,
        RATE,
    )
}

fn play(source: &mut StretchedSource, frames: usize, block: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames);
    let mut buffer = AudioBuffer::new(1, block);
    let mut position = 0usize;
    while position < frames {
        let n = block.min(frames - position);
        buffer.set_frames(n);
        source.render(position as i64, 0, &mut buffer.view_mut());
        out.extend_from_slice(&buffer.channel(0)[..n]);
        position += n;
    }
    out
}

/// The first frame of `range` louder than `threshold`.
fn onset(out: &[f32], range: core::ops::Range<usize>, threshold: f32) -> Option<usize> {
    range.into_iter().find(|&i| out[i].abs() > threshold)
}

/// Frequency from the upward zero crossings of `samples` (first to last crossing).
fn frequency(samples: &[f32]) -> f64 {
    let ups: Vec<f64> = samples
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] <= 0.0 && w[1] > 0.0)
        .map(|(i, w)| i as f64 + f64::from(w[0] / (w[0] - w[1])))
        .collect();
    let (Some(first), Some(last)) = (ups.first(), ups.last()) else {
        return 0.0;
    };
    (ups.len() - 1) as f64 * RATE / (last - first)
}

#[test]
fn markers_on_a_stretched_clip_make_a_time_map_and_force_the_grain_path() {
    // Four seconds over eight beats at 120 bpm: native speed, so without markers the clip
    // needs no grains.
    let source = info(192_000);
    let plain = StretchPlan::resolve(
        &params(8.0),
        &stretched(Vec::new()),
        &source,
        120.0,
        RATE,
        false,
    );
    assert!(!plain.pitch_locked && !plain.time_mapped);
    let with = stretched(markers(&[(1.5, 1.0)]));
    let plan = StretchPlan::resolve(&params(8.0), &with, &source, 120.0, RATE, false);
    assert!(plan.pitch_locked && plan.time_mapped);
    // Re-timed under a tempo map it stays on the grain path.
    assert!(plan.at_tempo(120.0).pitch_locked);
    let map = WarpTimeMap::build(&with.warp_markers, &plan).unwrap();
    // Pinned at the play start and the source end; unwarped speed outside.
    let anchors: Vec<(f64, f64)> = map.anchors().collect();
    assert_eq!(
        anchors,
        vec![(-1.0, -1.0), (0.0, 0.0), (1.5, 1.0), (4.0, 4.0), (5.0, 5.0)]
    );
    assert!((map.source_seconds(0.75) - 0.5).abs() < 1e-12);
    assert!((map.source_seconds(2.75) - 2.5).abs() < 1e-12);

    // Reversed: markers ignored (as before). Tape: the plain slice warp. Not stretched: the
    // plain slice warp (1.x projects).
    let reversed = AudioClipParams {
        reversed: true,
        ..params(8.0)
    };
    let plan = StretchPlan::resolve(&reversed, &with, &source, 120.0, RATE, false);
    assert!(!plan.time_mapped && !plan.warped);
    assert!(WarpTimeMap::build(&with.warp_markers, &plan).is_none());
    let tape = ClipStretchParams {
        preserve_pitch: false,
        ..with.clone()
    };
    let plan = StretchPlan::resolve(&params(8.0), &tape, &source, 120.0, RATE, false);
    assert!(!plan.time_mapped && plan.warped && !plan.pitch_locked);
    let unstretched = ClipStretchParams {
        use_time_stretch: false,
        ..with
    };
    let plan = StretchPlan::resolve(&params(8.0), &unstretched, &source, 120.0, RATE, false);
    assert!(!plan.time_mapped && plan.warped && !plan.pitch_locked && !plan.is_plain());
}

#[test]
fn close_anchors_merge_and_steep_segments_are_limited() {
    let source = info(192_000);
    let stretch = stretched(markers(&[(0.5, 0.5), (0.505, 0.9), (1.0, 3.5), (2.0, 3.6)]));
    let plan = StretchPlan::resolve(&params(8.0), &stretch, &source, 120.0, RATE, false);
    let map = WarpTimeMap::build(&stretch.warp_markers, &plan).unwrap();
    let anchors: Vec<(f64, f64)> = map.anchors().collect();
    // 0.505 is merged into 0.5; 0.5 -> 1.0 asks for 6x (limited to 4x: source 2.5); 1.0 ->
    // 2.0 then aims at 3.6 again (1.1x); the end pin at 4 s would need 0.2x from there, so it
    // is limited to 0.25x and moves with it (source 4.1); outside it the clip plays unwarped.
    let expected = [
        (-1.0, -1.0),
        (0.0, 0.0),
        (0.5, 0.5),
        (1.0, 2.5),
        (2.0, 3.6),
        (4.0, 4.1),
        (5.0, 5.1),
    ];
    assert_eq!(anchors.len(), expected.len(), "{anchors:?}");
    for (got, want) in anchors.iter().zip(expected) {
        assert!(
            (got.0 - want.0).abs() < 1e-12 && (got.1 - want.1).abs() < 1e-12,
            "{anchors:?}"
        );
    }
    for pair in anchors.windows(2) {
        let slope = (pair[1].1 - pair[0].1) / (pair[1].0 - pair[0].0);
        // Within rounding of the limits (the anchors are sums of limited spans).
        assert!(
            (MIN_VARISPEED - 1e-9..=MAX_VARISPEED + 1e-9).contains(&slope),
            "{slope}"
        );
    }
}

/// Test (1): a map of one constant slope plays like the constant-speed grain path.
#[test]
fn a_constant_slope_map_nulls_against_the_speed_ratio_path() {
    let buffer = tones(192_000);
    // Markers on a 0.8 slope up to 3 s heard (the end pin then bends it: compared before).
    let pairs: Vec<(f64, f64)> = (1..=6)
        .map(|i| (f64::from(i) * 0.5, f64::from(i) * 0.4))
        .collect();
    let mut mapped = reader(&buffer, &params(8.0), &stretched(markers(&pairs)), 192_000);
    assert!(mapped.plan().time_mapped && mapped.time_map().is_some());
    // Four seconds over ten beats (five seconds): speed 0.8 by the speed ratio.
    let mut constant = reader(&buffer, &params(10.0), &stretched(Vec::new()), 240_000);
    assert!((constant.plan().speed_ratio - 0.8).abs() < 1e-12);
    assert_eq!(
        constant.plan().grains.search_radius,
        mapped.plan().grains.search_radius
    );
    let frames = 144_000 - 4_096;
    let a = play(&mut mapped, frames, 512);
    let b = play(&mut constant, frames, 512);
    let peak = b.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let worst = a
        .iter()
        .zip(&b)
        .fold(0.0f32, |m, (x, y)| m.max((x - y).abs()));
    eprintln!("constant slope null: max |diff| {worst:e} over {frames} frames (peak {peak})");
    assert!(peak > 0.5);
    assert!(worst < 1.0e-4, "{worst}");
}

/// Test (2): one marker moves the onset under it to its heard time within one grain.
#[test]
fn a_two_segment_map_moves_an_onset_to_its_marker() {
    let buffer = burst(192_000, 48_000);
    let mut unwarped = reader(
        &buffer,
        &params(8.0),
        &stretched(markers(&[(1.0, 1.0)])),
        192_000,
    );
    let mut moved = reader(
        &buffer,
        &params(8.0),
        &stretched(markers(&[(1.5, 1.0)])),
        192_000,
    );
    let mut earlier = reader(
        &buffer,
        &params(8.0),
        &stretched(markers(&[(0.6, 1.0)])),
        192_000,
    );
    let hop = moved.plan().grains.output_hop;
    let at = |source: &mut StretchedSource| {
        let out = play(source, 192_000, 512);
        onset(&out, 0..192_000, 0.05).unwrap()
    };
    let (a, b, c) = (at(&mut unwarped), at(&mut moved), at(&mut earlier));
    eprintln!(
        "onset: unwarped {a}, marker at 1.5 s {b} (want 72000), at 0.6 s {c} (want 28800), hop {hop}"
    );
    assert!((a as f64 - 48_000.0).abs() <= hop, "{a}");
    assert!((b as f64 - 72_000.0).abs() <= hop, "{b}");
    assert!((c as f64 - 28_800.0).abs() <= hop, "{c}");
}

/// Test (3): the pitch stays through a fast (1.5x) and a slow (0.75x) segment.
#[test]
fn a_mapped_clip_keeps_its_pitch_in_fast_and_slow_segments() {
    let buffer = sine(192_000, 440.0);
    // 0..1 s heard reads 0..1.5 s (1.5x), 1..3 s reads 1.5..3 s (0.75x), then 1x.
    let stretch = stretched(markers(&[(1.0, 1.5), (3.0, 3.0)]));
    let mut source = reader(&buffer, &params(8.0), &stretch, 192_000);
    let map = source.time_map().unwrap().clone();
    assert!((map.source_seconds(0.5) - 0.75).abs() < 1e-12);
    assert!((map.source_seconds(2.0) - 2.25).abs() < 1e-12);
    let out = play(&mut source, 192_000, 256);
    let fast = frequency(&out[4_800..43_200]);
    let slow = frequency(&out[52_800..139_200]);
    eprintln!("pitch: 1.5x segment {fast:.2} Hz, 0.75x segment {slow:.2} Hz (source 440)");
    assert!((fast - 440.0).abs() < 440.0 * 0.01, "{fast}");
    assert!((slow - 440.0).abs() < 440.0 * 0.01, "{slow}");
    // The speed really changed: a tape read at 1.5x would be 660 Hz.
    let level = |r: core::ops::Range<usize>| out[r].iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(level(4_800..43_200) > 0.8 && level(52_800..139_200) > 0.8);
}

/// Test (4): a looped clip applies the map inside every pass: the onset sits at the same place
/// of each pass.
#[test]
fn a_looped_clip_with_markers_puts_the_onset_at_the_same_place_in_every_pass() {
    // Two seconds, onset at 1 s, loop 0.5..1.5 s, clip speed 1 (four beats), five seconds.
    let buffer = burst(96_000, 48_000);
    let stretch = ClipStretchParams {
        loop_enabled: true,
        loop_start: 0.25,
        loop_end: 0.75,
        ..stretched(markers(&[(1.2, 1.0)]))
    };
    let mut source = reader(&buffer, &params(4.0), &stretch, 240_000);
    assert!(source.plan().pitch_locked && source.plan().map.looping);
    let anchors: Vec<(f64, f64)> = source.time_map().unwrap().anchors().collect();
    assert_eq!(
        anchors,
        vec![
            (-1.0, -1.0),
            (0.0, 0.0),
            (0.5, 0.5),
            (1.2, 1.0),
            (1.5, 1.5),
            (2.0, 2.0),
            (3.0, 3.0)
        ]
    );
    let hop = source.plan().grains.output_hop;
    let out = play(&mut source, 240_000, 512);
    // Pass 0 runs from the play start to the loop end (1.5 s), then one pass per second.
    let mut places = Vec::new();
    for pass in 0..4usize {
        let start = if pass == 0 {
            0
        } else {
            72_000 + (pass - 1) * 48_000
        };
        let end = 72_000 + pass * 48_000;
        let at = onset(&out, start..end, 0.05).unwrap();
        let expected = 57_600 + pass * 48_000;
        places.push(at as i64 - (pass * 48_000) as i64);
        assert!(
            (at as f64 - expected as f64).abs() <= hop,
            "pass {pass}: {at} (want {expected})"
        );
    }
    let spread = places.iter().max().unwrap() - places.iter().min().unwrap();
    eprintln!(
        "loop passes: onset at {places:?} within the pass (want 57600), spread {spread}, hop {hop}"
    );
    assert!(spread as f64 <= hop / 2.0, "{places:?}");
    // Without markers the onset is at 1 s of every pass.
    let mut unmarked = reader(
        &buffer,
        &params(4.0),
        &ClipStretchParams {
            warp_markers: Vec::new(),
            ..stretch
        },
        240_000,
    );
    let out = play(&mut unmarked, 240_000, 512);
    assert!(onset(&out, 0..72_000, 0.05).unwrap().abs_diff(48_000) <= 64);
}

/// A swap of the time map during playback: the new map plays from the next frame, the old one
/// comes back to the caller.
#[test]
fn a_new_time_map_plays_from_the_swap() {
    let buffer = burst(192_000, 48_000);
    let mut source = reader(
        &buffer,
        &params(8.0),
        &stretched(markers(&[(1.0, 1.0)])),
        192_000,
    );
    let edited = {
        let stretch = stretched(markers(&[(1.5, 1.0)]));
        let plan = StretchPlan::resolve(&params(8.0), &stretch, &info(192_000), 120.0, RATE, false);
        Arc::new(WarpTimeMap::build(&stretch.warp_markers, &plan).unwrap())
    };
    let head = play(&mut source, 24_000, 512);
    assert!(head.iter().all(|s| *s == 0.0));
    let old = source.set_time_map(Some(Arc::clone(&edited)));
    assert!(old.is_some());
    let mut out = vec![0.0f32; 24_000];
    let mut buffer = AudioBuffer::new(1, 512);
    let mut position = 24_000usize;
    while position < 192_000 {
        source.render(position as i64, 0, &mut buffer.view_mut());
        out.extend_from_slice(buffer.channel(0));
        position += 512;
    }
    let at = onset(&out, 0..out.len(), 0.05).unwrap();
    assert!(
        (at as f64 - 72_000.0).abs() <= source.plan().grains.output_hop,
        "{at}"
    );
}
