#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "test signals are generated from small, known values; exact results (a fixed \
              rate, a folder end, the unrated score) are compared exactly"
)]

use super::*;

const RATE: f64 = 16_000.0;
/// 120 bpm: half a second per beat.
const SPB: f64 = 0.5;

/// The two phrases every test take sings: beats 0..3.5 and 4..7.5 (a 250 ms gap between).
const PHRASES: [(f64, f64); 2] = [(0.0, 3.5), (4.0, 7.5)];

/// How one phrase of a test take is sung.
#[derive(Clone, Copy)]
struct Sung {
    /// Off A3 (220 Hz), cents.
    cents: f64,
    /// Late by, seconds.
    delay: f64,
    /// Gain (a peak above 1 clips: the signal is clamped to ±1).
    gain: f32,
    /// The phrase dies away with this time constant, seconds (0: steady).
    decay: f64,
}

const CLEAN: Sung = Sung {
    cents: 0.0,
    delay: 0.0,
    gain: 0.3,
    decay: 0.0,
};

/// Eight beats of a voice-like tone (four harmonics, 5 ms ramps) singing [`PHRASES`] as
/// `sung`, with white noise of amplitude `noise` throughout.
fn voice(sung: [Sung; 2], noise: f32) -> Vec<f32> {
    let n = (8.0 * SPB * RATE) as usize;
    let mut out = vec![0.0f32; n];
    let mut seed = 0x2545_f491_u32;
    for (sample, value) in out.iter_mut().enumerate() {
        let t = sample as f64 / RATE;
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let white = (f64::from(seed >> 8) / f64::from(1u32 << 24)) * 2.0 - 1.0;
        let mut v = white * f64::from(noise);
        for (&(a, b), s) in PHRASES.iter().zip(sung) {
            let (from, to) = (a * SPB + s.delay, b * SPB + s.delay);
            if t < from || t >= to {
                continue;
            }
            let ramp = ((t - from) / 0.005).min((to - t) / 0.005).min(1.0);
            let f0 = 220.0 * 2f64.powf(s.cents / 1200.0);
            let tone: f64 = (1..=4)
                .map(|h| {
                    (std::f64::consts::TAU * f0 * f64::from(h) * (t - from)).sin() / f64::from(h)
                })
                .sum();
            let envelope = if s.decay > 0.0 {
                (-(t - from) / s.decay).exp()
            } else {
                1.0
            };
            v += tone * 0.5 * f64::from(s.gain) * ramp * envelope;
        }
        *value = (v as f32).clamp(-1.0, 1.0);
    }
    out
}

fn take(id: u64, samples: Vec<f32>) -> AnalysedTake {
    AnalysedTake {
        id,
        samples,
        rate: RATE,
    }
}

fn run(takes: &[AnalysedTake]) -> SmartComp {
    analyse(0.0, 8.0, takes, &Settings::default(), None).unwrap()
}

/// Take `id`'s scores over each phrase of the result.
fn scores_of(result: &SmartComp, id: u64) -> Vec<TakeScore> {
    result
        .phrases
        .iter()
        .map(|p| *p.scores.iter().find(|s| s.take == id).unwrap())
        .collect()
}

#[test]
fn the_units_cut_in_the_gap_and_split_long_phrases_at_bar_lines() {
    // Activity 0..3.5 and 4..7.5 beats (100 frames per beat at 120 bpm): one cut in the
    // middle of the gap, 3.75; no bar split closer than a beat to an edge.
    let frames_per_beat = SPB / FRAME_SECONDS;
    let activity: Vec<f32> = (0..801)
        .map(|k| {
            let beat = k as f64 / frames_per_beat;
            if PHRASES.iter().any(|&(a, b)| beat >= a && beat < b) {
                0.3
            } else {
                0.0
            }
        })
        .collect();
    let units = units_from_activity(&activity, 0.0, frames_per_beat, 8.0, 4);
    assert_eq!(units.len(), 2, "{units:?}");
    assert!((units[0].end_beat - 3.75).abs() < 0.02, "{units:?}");
    assert!(units.iter().all(|u| u.after_gap));
    // One long phrase over twelve beats splits at bar lines 4 and 8, not after a gap.
    let long = vec![0.3f32; 1201];
    let units = units_from_activity(&long, 0.0, frames_per_beat, 12.0, 4);
    let bounds: Vec<(f64, f64, bool)> = units
        .iter()
        .map(|u| (u.start_beat, u.end_beat, u.after_gap))
        .collect();
    assert_eq!(
        bounds,
        [(0.0, 4.0, true), (4.0, 8.0, false), (8.0, 12.0, false)]
    );
}

#[test]
fn yin_finds_the_pitch_of_a_voice_within_a_cent() {
    let mut scratch = Vec::new();
    for f0 in [110.0f64, 220.0, 440.0] {
        let frame: Vec<f32> = (0..1024)
            .map(|k| {
                let t = k as f64 / RATE;
                ((1..=4)
                    .map(|h| (std::f64::consts::TAU * f0 * f64::from(h) * t).sin() / f64::from(h))
                    .sum::<f64>()
                    * 0.3) as f32
            })
            .collect();
        let found = f64::from(yin(&frame, RATE, &mut scratch));
        let cents = 1200.0 * (found / f0).log2();
        assert!(
            cents.abs() < 1.0,
            "{f0} Hz read as {found} Hz ({cents} cents)"
        );
    }
    // Noise is unvoiced.
    let mut seed = 7u32;
    let noise: Vec<f32> = (0..1024)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (f64::from(seed >> 8) / f64::from(1u32 << 24) - 0.5) as f32
        })
        .collect();
    assert_eq!(yin(&noise, RATE, &mut scratch), 0.0);
}

#[test]
fn with_four_takes_a_sharp_take_rates_lowest_on_pitch_and_is_left_out() {
    let sharp = Sung {
        cents: 40.0,
        ..CLEAN
    };
    let takes = [
        take(1, voice([CLEAN; 2], 0.0)),
        take(2, voice([sharp; 2], 0.0)),
        take(3, voice([CLEAN; 2], 0.0)),
        take(4, voice([CLEAN; 2], 0.0)),
    ];
    let result = run(&takes);
    for (phrase, s) in scores_of(&result, 2).iter().enumerate() {
        assert!(s.material);
        // 40 cents from the takes' median pitch: 1 - 40/50.
        assert!((s.pitch - 0.2).abs() < 0.08, "phrase {phrase}: {s:?}");
        for other in [1, 3, 4] {
            let o = scores_of(&result, other)[phrase];
            assert!(o.pitch > 0.9, "take {other}: {o:?}");
            assert!(o.total > s.total + 0.15, "take {other} {o:?} against {s:?}");
        }
    }
    assert!(
        result.comp.iter().all(|seg| seg.take != 2),
        "{:?}",
        result.comp
    );
    // The rest tie: the newest wins, the whole folder on one take.
    assert_eq!(result.comp.len(), 2, "{:?}", result.comp);
    assert!(
        result.comp.iter().all(|seg| seg.take == 4),
        "{:?}",
        result.comp
    );
    let totals: Vec<u64> = result.take_totals.iter().map(|t| t.0).collect();
    assert_eq!(totals, [1, 2, 3, 4]);
}

#[test]
fn with_four_takes_a_late_take_rates_lowest_on_timing() {
    let late = Sung {
        delay: 0.060,
        ..CLEAN
    };
    let takes = [
        take(1, voice([CLEAN; 2], 0.0)),
        take(2, voice([CLEAN; 2], 0.0)),
        take(3, voice([late; 2], 0.0)),
        take(4, voice([CLEAN; 2], 0.0)),
    ];
    let result = run(&takes);
    for (phrase, s) in scores_of(&result, 3).iter().enumerate() {
        // 60 ms behind the median envelope: 0.8 × (1 - 60/80) plus a fifth of the grid score.
        assert!(s.timing < 0.45, "phrase {phrase}: {s:?}");
        for other in [1, 2, 4] {
            let o = scores_of(&result, other)[phrase];
            assert!(o.timing > 0.9, "take {other}: {o:?}");
        }
    }
    assert!(
        result.comp.iter().all(|seg| seg.take != 3),
        "{:?}",
        result.comp
    );
}

#[test]
fn with_four_takes_a_noisy_take_rates_lowest_on_noise() {
    let takes = [
        take(1, voice([CLEAN; 2], 0.0005)),
        take(2, voice([CLEAN; 2], 0.03)),
        take(3, voice([CLEAN; 2], 0.0005)),
        take(4, voice([CLEAN; 2], 0.0005)),
    ];
    let result = run(&takes);
    for (phrase, s) in scores_of(&result, 2).iter().enumerate() {
        for other in [1, 3, 4] {
            let o = scores_of(&result, other)[phrase];
            assert!(
                o.noise > s.noise + 0.4,
                "phrase {phrase}: take {other} {o:?} against {s:?}"
            );
        }
    }
    assert!(
        result.comp.iter().all(|seg| seg.take != 2),
        "{:?}",
        result.comp
    );
}

#[test]
fn with_two_takes_the_comp_takes_each_phrase_from_the_take_that_does_not_clip() {
    // No consensus under three takes: pitch from the common tuning (A440 here), onsets
    // against the grid, floor against level, and clipping. Take 1 clips in the second phrase,
    // take 2 in the first: the comp plays 1 then 2, cut in the gap (no switch cost there).
    // A dying voice, so the envelope floor sits below the level (a steady tone scores no
    // floor-against-level noise, and then clipping has nothing to lower).
    let clean = Sung {
        decay: 0.5,
        ..CLEAN
    };
    let clipping = Sung { gain: 3.0, ..clean };
    let takes = [
        take(1, voice([clean, clipping], 0.0)),
        take(2, voice([clipping, clean], 0.0)),
    ];
    let result = run(&takes);
    let comp: Vec<u64> = result.comp.iter().map(|s| s.take).collect();
    assert_eq!(comp, [1, 2], "{:?}", result.comp);
    assert!(
        (result.comp[0].end_beat - 3.75).abs() < 0.05,
        "{:?}",
        result.comp
    );
    assert_eq!(result.comp[1].end_beat, 8.0);
    let first = scores_of(&result, 2)[0];
    let clean = scores_of(&result, 1)[0];
    assert!(
        first.noise <= clean.noise * 0.31,
        "{first:?} against {clean:?}"
    );
}

#[test]
fn a_switch_inside_a_phrase_costs_so_a_small_gain_does_not_change_take() {
    // One phrase over twelve beats (units at the bar lines, no gaps): take 1 is slightly
    // better in the middle bar only; the switch cost (twice) outweighs it.
    let units = vec![
        Unit {
            start_beat: 0.0,
            end_beat: 4.0,
            after_gap: true,
        },
        Unit {
            start_beat: 4.0,
            end_beat: 8.0,
            after_gap: false,
        },
        Unit {
            start_beat: 8.0,
            end_beat: 12.0,
            after_gap: false,
        },
    ];
    let phrase = |a: f64, b: f64, one: f32, two: f32| Phrase {
        start_beat: a,
        end_beat: b,
        best: 0,
        scores: vec![
            TakeScore {
                total: one,
                material: true,
                ..TakeScore::new(1)
            },
            TakeScore {
                total: two,
                material: true,
                ..TakeScore::new(2)
            },
        ],
    };
    let rated = vec![
        phrase(0.0, 4.0, 0.70, 0.80),
        phrase(4.0, 8.0, 0.82, 0.80),
        phrase(8.0, 12.0, 0.70, 0.80),
    ];
    assert_eq!(choose(&rated, &units, 2), [1, 1, 1]);
    // A clear gain in the middle bar (0.2 x 4 beats > two switches) does change take.
    let rated = vec![
        phrase(0.0, 4.0, 0.70, 0.80),
        phrase(4.0, 8.0, 0.95, 0.80),
        phrase(8.0, 12.0, 0.70, 0.80),
    ];
    assert_eq!(choose(&rated, &units, 2), [1, 0, 1]);
}

#[test]
fn a_silent_folder_plays_the_newest_take_and_rates_nobody() {
    let takes = [take(1, vec![0.0; 64_000]), take(2, vec![0.0; 64_000])];
    let result = run(&takes);
    assert_eq!(result.comp.len(), 1, "{:?}", result.comp);
    assert_eq!(result.comp[0].take, 2);
    assert_eq!(result.comp[0].score, -1.0);
    assert_eq!(result.take_totals, [(1, 0.0), (2, 0.0)]);
    assert_eq!(
        analyse(0.0, 8.0, &[], &Settings::default(), None),
        Some(SmartComp::default())
    );
}

#[test]
fn a_cancelled_analysis_gives_nothing() {
    let cancel = AtomicBool::new(true);
    let takes = [take(1, voice([CLEAN; 2], 0.0))];
    assert_eq!(
        analyse(0.0, 8.0, &takes, &Settings::default(), Some(&cancel)),
        None
    );
}

#[test]
fn take_samples_decimates_to_the_analysis_rate_and_aligns_a_late_take_to_the_folder() {
    // A 48 kHz stereo take starting on beat 1 of a folder from beat 0, its clip 0.25 s into
    // the file: one beat of silence, then the file from 0.25 s, at 16 kHz, mono.
    let left: Vec<f32> = (0..96_000).map(|k| k as f32 / 96_000.0).collect();
    let right = left.clone();
    let channels: [&[f32]; 2] = [&left, &right];
    let audio = TakeAudio {
        channels: &channels,
        rate: 48_000.0,
        file_offset_seconds: 0.25,
        start_beat: 1.0,
        seconds_per_beat: SPB,
    };
    let (samples, rate) = take_samples(&audio, 0.0, 3.0, ANALYSIS_RATE);
    assert_eq!(rate, 16_000.0);
    assert_eq!(samples.len(), 24_000);
    assert!(samples[..8_000].iter().all(|&v| v == 0.0));
    // The first decimated sample after the lead averages file samples 12000..12003.
    let expected = (12_000.0 + 12_001.0 + 12_002.0) / 3.0 / 96_000.0;
    assert!(
        (f64::from(samples[8_000]) - expected).abs() < 1e-6,
        "{}",
        samples[8_000]
    );
    // Past the file's end is silence.
    let (tail, _) = take_samples(&audio, 5.0, 7.0, ANALYSIS_RATE);
    assert_eq!(tail.len(), 16_000);
    assert!(tail.iter().all(|&v| v == 0.0));
}

/// 1.x: three takes, each flawed somewhere else. Take 1 is
/// clean in the first phrase and sharp (+45 cents) and late (60 ms) in the second, take 2 the
/// other way round, take 3 a little late (30 ms) and noisier in both. Each phrase comes from
/// its clean take, and every score lies in `0..=1`.
#[test]
fn with_three_takes_each_phrase_comes_from_its_clean_in_tune_in_time_take() {
    let flawed = Sung {
        cents: 45.0,
        delay: 0.060,
        ..CLEAN
    };
    let slightly_late = Sung {
        delay: 0.030,
        ..CLEAN
    };
    let takes = [
        take(1, voice([CLEAN, flawed], 0.004)),
        take(2, voice([flawed, CLEAN], 0.0)),
        take(3, voice([slightly_late; 2], 0.006)),
    ];
    let result = run(&takes);
    assert_eq!(result.phrases.len(), 2, "{:?}", result.phrases);
    let comp: Vec<u64> = result.comp.iter().map(|s| s.take).collect();
    assert_eq!(comp, [1, 2], "{:?}", result.comp);
    // The cut lies where both chosen takes are quiet: take 1 ends at 3.5, take 2 starts at 4.
    let cut = result.comp[0].end_beat;
    assert!((3.5..=4.0).contains(&cut), "{:?}", result.comp);
    for phrase in &result.phrases {
        for s in &phrase.scores {
            for value in [s.pitch, s.timing, s.noise, s.total] {
                assert!((0.0..=1.0).contains(&value), "{s:?}");
            }
        }
    }
    assert_eq!(result.take_totals.len(), 3);
    assert!(
        result
            .take_totals
            .iter()
            .all(|(_, total)| (0.0..=1.0).contains(total)),
        "{:?}",
        result.take_totals
    );
    for segment in &result.comp {
        assert!((0.0..=1.0).contains(&segment.score), "{segment:?}");
    }
}
