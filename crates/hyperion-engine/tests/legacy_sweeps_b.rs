//! Legacy sweep B: the audio checks of the HyperION 1.x sample audition, sample
//! modulation and host level suites that belong to the engine, measured through the engine itself.
//!
//! * Preview voice (sample editor audition): a region plays only its part and ends, a loop
//!   keeps its cursor inside the region, a stop silences, a differing source rate and a
//!   44.1 kHz engine keep the file's own duration, the browser time limit counts device time,
//!   a pitch-preserving tempo sync lasts its stretched length without level flutter.
//! * Clip envelope release law (the arrangement's law), and the clip LFO on volume, pan,
//!   cutoff and resonance of an arrangement clip.
//! * Host levels around an insert: a matched effect at half wet/dry keeps the dry level, a
//!   bypassed matched effect is the dry signal, the input trim leaves the sidechain key alone.
//!
//! Legacy region times are fractions of the clip; here they are seconds of the file, which is
//! the same place for the 48 kHz sources used. Every number below is measured on the output.

#![allow(
    clippy::unwrap_used,
    clippy::float_cmp,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test code with small, exact test values"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus,
    Processor, ProcessorError, TimeSignature,
};
use hyperion_engine::clip::{AudioClipParams, ClipModulation};
use hyperion_engine::pattern::{FilterType, LfoShape, LfoTarget};
use hyperion_engine::plan::{HostLevels, PlanConfig};
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    AudioClipDesc, InsertDesc, InsertId, InsertLevelsDesc, MemoryClipSource, RouteDesc, RouteKind,
    SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::{
    AuditionParams, AuditionShaping, AuditionSource, Engine, EngineConfig, EngineHandle,
    PreviewRegion, SessionCompiler, TempoMap,
};

const BLOCK: usize = 256;

// ---------------------------------------------------------------------------------------------
// Preview voice through the engine.

fn engine(rate: f64) -> (Engine, EngineHandle) {
    Engine::new(EngineConfig {
        sample_rate: rate,
        max_block_frames: BLOCK as u32,
        ..EngineConfig::default()
    })
}

/// One device block; returns the left channel.
fn block(engine: &mut Engine) -> Vec<f32> {
    let mut out = AudioBuffer::new(2, BLOCK);
    engine.run_device_block(
        BLOCK as u32,
        AudioView::empty(),
        out.view_mut(),
        StreamTime::default(),
    );
    out.channel(0).to_vec()
}

/// Plays blocks until the preview reports finished (at most `limit` blocks); the left channel.
fn play_out(engine: &mut Engine, handle: &EngineHandle, limit: usize) -> Vec<f32> {
    let mut out = Vec::new();
    for _ in 0..limit {
        out.extend(block(engine));
        if handle.preview_status().finished {
            break;
        }
    }
    out
}

fn source(channels: Vec<Vec<f32>>, rate: f64) -> Arc<AuditionSource> {
    Arc::new(AuditionSource::new(channels, rate).unwrap())
}

/// Index of the last sample louder than `floor`, if any.
fn last_audible(out: &[f32], floor: f32) -> Option<usize> {
    out.iter().rposition(|s| s.abs() > floor)
}

/// A second of the legacy fixture: -0.7, with 0.2 on frames 12 000..24 000 (0.25..0.5 s).
fn isolated_region_source() -> Arc<AuditionSource> {
    let data: Vec<f32> = (0..48_000)
        .map(|i| {
            if (12_000..24_000).contains(&i) {
                0.2
            } else {
                -0.7
            }
        })
        .collect();
    source(vec![data.clone(), data], 48_000.0)
}

fn region(start: f64, end: f64, looping: bool) -> PreviewRegion {
    PreviewRegion {
        start_seconds: start,
        end_seconds: Some(end),
        looping,
        ..PreviewRegion::default()
    }
}

/// The selected range is audible, isolated (no sample of the
/// negative exterior) and the voice stops at its end.
#[test]
fn a_region_audition_plays_only_its_range_and_ends() {
    let (mut engine, mut handle) = engine(48_000.0);
    handle
        .start_region_preview(
            isolated_region_source(),
            &AuditionParams::default(),
            &region(0.25, 0.5, false),
        )
        .unwrap();
    let mut out = Vec::new();
    for _ in 0..55 {
        out.extend(block(&mut engine));
    }
    let lowest = out.iter().copied().fold(f32::INFINITY, f32::min);
    let peak = out.iter().copied().fold(0.0f32, f32::max);
    assert!(lowest >= -1e-5, "exterior leaked: {lowest}");
    assert!((peak - 0.2).abs() < 1e-6, "peak {peak}");
    // 12 000 frames: 288 frames fade in (6 ms), 2 400 fade out (50 ms), the body is at 0.2.
    let body = &out[288..9_600];
    let rms = (body.iter().map(|s| f64::from(s * s)).sum::<f64>() / body.len() as f64).sqrt();
    assert!((rms - 0.2).abs() < 1e-6, "body RMS {rms}");
    let end = last_audible(&out, 0.0).unwrap();
    assert!((11_990..12_000).contains(&end), "last audible frame {end}");
    let status = handle.preview_status();
    assert!(status.finished);
    assert!((status.position_seconds - 0.5).abs() < 1e-3, "{status:?}");
}

/// A looped region wraps (four times and more) with its cursor
/// inside the region; Stop silences the output (here after the 96-frame stop fade, which
/// legacy did not have) without waiting for the audio thread.
#[test]
fn a_looped_region_keeps_its_cursor_and_stop_silences() {
    let (mut engine, mut handle) = engine(48_000.0);
    handle
        .start_region_preview(
            isolated_region_source(),
            &AuditionParams::default(),
            &region(0.25, 0.5, true),
        )
        .unwrap();
    let mut wraps = 0;
    let mut previous = 0.25;
    let mut lowest = f32::INFINITY;
    for _ in 0..200 {
        let out = block(&mut engine);
        lowest = out.iter().copied().fold(lowest, f32::min);
        let status = handle.preview_status();
        assert!(!status.finished);
        let at = status.position_seconds;
        assert!((0.25..=0.5).contains(&at), "cursor {at}");
        if at < previous {
            wraps += 1;
        }
        previous = at;
    }
    // 51 200 frames over a 12 000-frame loop: four wraps.
    assert_eq!(wraps, 4);
    assert!(lowest >= -1e-5, "exterior leaked: {lowest}");

    // Stop is a queued command: it returns at once even while no block runs.
    let asked = Instant::now();
    handle.stop_audition().unwrap();
    assert!(asked.elapsed() < Duration::from_millis(100));
    let fade = block(&mut engine);
    assert!(fade[0] > 0.0 && fade[96..].iter().all(|s| *s == 0.0));
    let after = block(&mut engine);
    assert!(after.iter().all(|s| *s == 0.0));
    assert!(handle.preview_status().finished);
}

/// A 24 kHz source keeps its duration on a 48 kHz engine
/// (0.25 s of the file lasts 12 000 device frames) and the cursor runs in file seconds.
#[test]
fn a_differing_source_rate_keeps_its_duration_and_file_time_cursor() {
    let (mut engine, mut handle) = engine(48_000.0);
    let source = source(vec![vec![0.3; 48_000]], 24_000.0);
    handle
        .start_region_preview(
            source,
            &AuditionParams::default(),
            &region(0.25, 0.5, false),
        )
        .unwrap();
    let mut out = Vec::new();
    for _ in 0..25 {
        out.extend(block(&mut engine));
    }
    // 6 400 device frames are 0.1333 s of the file.
    let at = handle.preview_status().position_seconds;
    assert!(
        (at - (0.25 + 6_400.0 / 48_000.0)).abs() < 1e-6,
        "cursor {at}"
    );
    out.extend(play_out(&mut engine, &handle, 100));
    let end = last_audible(&out, 0.0).unwrap();
    assert!((11_990..12_000).contains(&end), "last audible frame {end}");
}

/// The browser's time limit counts device time, also for a
/// source at another rate (2.5 s of a 3 s, 24 kHz file end at device frame 120 000).
#[test]
fn the_browser_time_limit_counts_device_time() {
    let (mut engine, mut handle) = engine(48_000.0);
    let source = source(vec![vec![0.1; 72_000]], 24_000.0);
    let params = AuditionParams {
        max_seconds: Some(2.5),
        ..AuditionParams::default()
    };
    handle.start_audition(source, &params).unwrap();
    let out = play_out(&mut engine, &handle, 600);
    let end = last_audible(&out, 0.0).unwrap();
    assert!(
        (119_990..120_000).contains(&end),
        "last audible frame {end}"
    );
    assert!(handle.preview_status().finished);
}

/// 220 Hz with four harmonics, two seconds at 48 kHz.
fn harmonic_tone(seconds: f64) -> Vec<f32> {
    (0..(seconds * 48_000.0) as usize)
        .map(|i| {
            (1..=5)
                .map(|k| {
                    0.08 / f64::from(k)
                        * (core::f64::consts::TAU * 220.0 * f64::from(k) * i as f64 / 48_000.0)
                            .sin()
                })
                .sum::<f64>() as f32
        })
        .collect()
}

/// Frames played until the preview reports finished, counted in whole blocks as legacy did.
fn played_frames(engine: &mut Engine, handle: &EngineHandle) -> (usize, Vec<f32>) {
    let out = play_out(engine, handle, 2_000);
    (out.len(), out)
}

/// One second of a 48 kHz file on a 44.1 kHz engine plays
/// 44 100 frames (legacy bound: 44 100 ..= 44 612).
#[test]
fn a_48_khz_second_on_a_44_1_khz_engine_plays_44100_frames() {
    let (mut engine, mut handle) = engine(44_100.0);
    let tone = harmonic_tone(2.0);
    handle
        .start_region_preview(
            source(vec![tone.clone(), tone], 48_000.0),
            &AuditionParams::default(),
            &region(0.0, 1.0, false),
        )
        .unwrap();
    let (frames, out) = played_frames(&mut engine, &handle);
    assert!((44_100..=44_100 + 512).contains(&frames), "{frames} frames");
    let end = last_audible(&out, 0.0).unwrap();
    assert!((44_090..44_100).contains(&end), "last audible frame {end}");
}

/// A 120 -> 100 BPM pitch-preserving sync of one second of
/// a 48 kHz file plays 52 920 frames at 44.1 kHz, and a sustained tone stays steady
/// (10 ms RMS ripple under 1.5 dB from 0.1 s to 1 s).
#[test]
fn a_pitch_preserving_sync_lasts_its_stretched_length_without_ripple() {
    let (mut engine, mut handle) = engine(44_100.0);
    let tone = harmonic_tone(1.0);
    let params = AuditionParams {
        speed: 100.0 / 120.0,
        ..AuditionParams::default()
    };
    handle
        .start_audition_pitch_locked(source(vec![tone.clone(), tone], 48_000.0), &params)
        .unwrap();
    let (frames, out) = played_frames(&mut engine, &handle);
    assert!((52_920..=52_920 + 512).contains(&frames), "{frames} frames");
    let (mut loudest, mut quietest) = (0.0f64, f64::INFINITY);
    let mut window = 4_410;
    while window + 441 <= out.len().min(44_100) {
        let sum: f64 = out[window..window + 441]
            .iter()
            .map(|s| f64::from(s * s))
            .sum();
        let rms = (sum / 441.0).sqrt();
        loudest = loudest.max(rms);
        quietest = quietest.min(rms);
        window += 441;
    }
    let ripple_db = 20.0 * (loudest / quietest).log10();
    assert!(ripple_db < 1.5, "ripple {ripple_db:.2} dB");
}

/// The final release follows the arrangement's duration law
/// (sustain 0.8, release 0.1 s, 25 ms before the end of a one-second clip: 0.8 * 0.25).
#[test]
fn the_clip_release_follows_the_duration_law() {
    let shaped = ClipModulation {
        envelope_enabled: true,
        env_delay: 0.05,
        env_attack: 0.1,
        env_hold: 0.05,
        env_decay: 0.1,
        env_sustain: 0.8,
        env_release: 0.1,
        ..ClipModulation::default()
    };
    assert!((shaped.envelope_gain(0.975, 1.0) - 0.2).abs() < 1e-5);
    // The initial delay is silence and the sustain is reached after delay + A + H + D.
    assert_eq!(shaped.envelope_gain(0.01, 1.0), 0.0);
    assert!((shaped.envelope_gain(0.5, 1.0) - 0.8).abs() < 1e-6);
}

// ---------------------------------------------------------------------------------------------
// Clip LFO targets of an arrangement clip, rendered offline. A
// project file cannot select them (1.x saves no LFO target for arrangement clips, only the editor
// sets it), so the clip is described directly.

/// Renders a two-second clip (four beats at 120 bpm) of `data` on both channels with
/// `modulation`; returns left and right of the first 38 400 frames (legacy length).
fn render_modulated(data: &[f32], modulation: ClipModulation) -> (Vec<f32>, Vec<f32>) {
    let mut buffer = AudioBuffer::new(2, data.len());
    buffer.channel_mut(0).copy_from_slice(data);
    buffer.channel_mut(1).copy_from_slice(data);
    let mut track = TrackDesc::new(MAIN, TrackKind::Audio, "Sample");
    track.audio_clips.push(AudioClipDesc {
        params: AudioClipParams {
            start_beat: 0.0,
            length_beats: 4.0,
            modulation,
            ..AudioClipParams::default()
        },
        source: Arc::new(MemoryClipSource::new(Arc::new(buffer), SR)),
    });
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(MAIN, TrackId(0)));
    render_desc(&desc, 38_400)
}

/// RMS of `out[from..from + 4000]` (the legacy windows: 6 000 is in the LFO's first half
/// second, 30 000 in the second half of its second cycle).
fn window_rms(out: &[f32], from: usize) -> f64 {
    let part = &out[from..from + 4_000];
    (part.iter().map(|s| f64::from(s * s)).sum::<f64>() / 4_000.0).sqrt()
}

/// A 1 Hz square at `amount` on `target`.
fn square_lfo(target: LfoTarget, amount: f32) -> ClipModulation {
    ClipModulation {
        lfo_enabled: true,
        lfo_shape: LfoShape::Square,
        lfo_target: target,
        lfo_speed: 1.0,
        lfo_amount: amount,
        lfo_delay: 0.0,
        lfo_attack: 0.0,
        ..ClipModulation::default()
    }
}

/// The volume LFO keeps a boosted and an attenuated half
/// (more than 2.8x apart), the pan LFO moves the balance both ways (each side 2.8x louder in
/// turn).
#[test]
fn the_volume_and_pan_lfos_move_level_and_balance_both_ways() {
    let dc = vec![0.2f32; 96_000];
    let (volume, _) = render_modulated(&dc, square_lfo(LfoTarget::Volume, 0.5));
    let (up, down) = (window_rms(&volume, 6_000), window_rms(&volume, 30_000));
    assert!(up > down * 2.8, "volume LFO {up} / {down}");
    let (left, right) = render_modulated(&dc, square_lfo(LfoTarget::Pan, 0.5));
    let first = (window_rms(&left, 6_000), window_rms(&right, 6_000));
    let second = (window_rms(&left, 30_000), window_rms(&right, 30_000));
    assert!(first.1 > first.0 * 2.8, "first half L/R {first:?}");
    assert!(second.0 > second.1 * 2.8, "second half L/R {second:?}");
}

/// The resonance LFO changes the real filter output (the
/// low-resonance half more than 1.2x louder on DC).
#[test]
fn the_resonance_lfo_changes_the_filter_output() {
    let dc = vec![0.2f32; 96_000];
    let settings = ClipModulation {
        filter_enabled: true,
        filter_type: FilterType::LowPass,
        filter_cutoff: 0.1,
        filter_resonance: 0.5,
        ..square_lfo(LfoTarget::Resonance, 0.8)
    };
    let (out, _) = render_modulated(&dc, settings);
    let (high_q, low_q) = (window_rms(&out, 6_000), window_rms(&out, 30_000));
    assert!(low_q > high_q * 1.2, "resonance LFO {low_q} / {high_q}");
}

/// The cutoff LFO changes the frequency response (a 5 kHz
/// tone more than 3x louder while the cutoff is swept up).
#[test]
fn the_cutoff_lfo_changes_the_frequency_response() {
    let tone: Vec<f32> = (0..96_000)
        .map(|i| (0.15 * (core::f64::consts::TAU * 5_000.0 * f64::from(i) / SR).sin()) as f32)
        .collect();
    let settings = ClipModulation {
        filter_enabled: true,
        filter_type: FilterType::LowPass,
        filter_cutoff: 0.1,
        filter_resonance: 0.0,
        ..square_lfo(LfoTarget::Cutoff, 0.8)
    };
    let (out, _) = render_modulated(&tone, settings);
    let (open, closed) = (window_rms(&out, 6_000), window_rms(&out, 30_000));
    assert!(open > closed * 3.0, "cutoff LFO {open} / {closed}");
}

// ---------------------------------------------------------------------------------------------
// The sample editor's audition with its envelope, LFO, filter and pan: the preview voice applies
// the clip's own math.

/// One device block; returns left and right.
fn stereo_block(engine: &mut Engine) -> (Vec<f32>, Vec<f32>) {
    let mut out = AudioBuffer::new(2, BLOCK);
    engine.run_device_block(
        BLOCK as u32,
        AudioView::empty(),
        out.view_mut(),
        StreamTime::default(),
    );
    (out.channel(0).to_vec(), out.channel(1).to_vec())
}

/// The legacy audition headroom: the editor plays at half level.
fn half_level(generation: u64) -> AuditionParams {
    AuditionParams {
        gain: 0.5,
        generation,
        ..AuditionParams::default()
    }
}

/// Plays `data` (both channels, 48 kHz) from 0 to 2 s through a shaped preview at half level;
/// left and right of the first 38 400 frames.
fn preview_modulated(data: &[f32], modulation: ClipModulation) -> (Vec<f32>, Vec<f32>) {
    let (mut engine, mut handle) = engine(SR);
    handle
        .start_shaped_region_preview(
            source(vec![data.to_vec(), data.to_vec()], SR),
            &half_level(1),
            &region(0.0, 2.0, false),
            &AuditionShaping {
                modulation,
                pan: 0.0,
            },
        )
        .unwrap();
    let (mut left, mut right) = (Vec::new(), Vec::new());
    while left.len() < 38_400 {
        let (l, r) = stereo_block(&mut engine);
        left.extend(l);
        right.extend(r);
    }
    (left, right)
}

/// Twice the preview is the arrangement clip, sample for
/// sample, in both legacy windows (6 000..10 000 and 30 000..34 000).
fn assert_preview_matches_arrangement(data: &[f32], modulation: ClipModulation, what: &str) {
    let preview = preview_modulated(data, modulation);
    let arrangement = render_modulated(data, modulation);
    for (p, a) in [(&preview.0, &arrangement.0), (&preview.1, &arrangement.1)] {
        for i in (6_000..10_000).chain(30_000..34_000) {
            let error = (p[i] * 2.0 - a[i]).abs();
            assert!(
                error < 1e-5,
                "{what}: frame {i} preview {} arrangement {}",
                p[i],
                a[i]
            );
        }
    }
}

/// The volume, pan, resonance and cutoff LFOs sound the same
/// in the editor's Play as in the arrangement, and each still moves its target there.
#[test]
fn the_editor_preview_lfos_match_the_arrangement() {
    let dc = vec![0.2f32; 96_000];
    let volume = square_lfo(LfoTarget::Volume, 0.5);
    assert_preview_matches_arrangement(&dc, volume, "volume");
    let (out, _) = preview_modulated(&dc, volume);
    assert!(window_rms(&out, 6_000) > window_rms(&out, 30_000) * 2.8);

    let pan = square_lfo(LfoTarget::Pan, 0.5);
    assert_preview_matches_arrangement(&dc, pan, "pan");
    let (left, right) = preview_modulated(&dc, pan);
    assert!(window_rms(&right, 6_000) > window_rms(&left, 6_000) * 2.8);
    assert!(window_rms(&left, 30_000) > window_rms(&right, 30_000) * 2.8);

    let resonance = ClipModulation {
        filter_enabled: true,
        filter_type: FilterType::LowPass,
        filter_cutoff: 0.1,
        filter_resonance: 0.5,
        ..square_lfo(LfoTarget::Resonance, 0.8)
    };
    assert_preview_matches_arrangement(&dc, resonance, "resonance");
    let (out, _) = preview_modulated(&dc, resonance);
    assert!(window_rms(&out, 30_000) > window_rms(&out, 6_000) * 1.2);

    let tone: Vec<f32> = (0..96_000)
        .map(|i| (0.15 * (core::f64::consts::TAU * 5_000.0 * f64::from(i) / SR).sin()) as f32)
        .collect();
    let cutoff = ClipModulation {
        filter_resonance: 0.0,
        ..square_lfo(LfoTarget::Cutoff, 0.8)
    };
    let cutoff = ClipModulation {
        filter_enabled: true,
        filter_type: FilterType::LowPass,
        filter_cutoff: 0.1,
        ..cutoff
    };
    assert_preview_matches_arrangement(&tone, cutoff, "cutoff");
    let (out, _) = preview_modulated(&tone, cutoff);
    assert!(window_rms(&out, 6_000) > window_rms(&out, 30_000) * 3.0);
}

/// Rising zero crossings per second in `data[first..first + count]`.
fn crossing_rate(data: &[f32], first: usize, count: usize) -> f64 {
    let crossings = (first + 1..first + count)
        .filter(|&i| data[i - 1] <= 0.0 && data[i] > 0.0)
        .count();
    crossings as f64 * SR / (count - 1) as f64
}

/// A pitch LFO (2 Hz square, one octave) moves the source
/// speed with its clock in output time: a 1 kHz tone sounds at 2 kHz, then at 500 Hz. A
/// tape-style half-speed preview plays it at 500 Hz.
#[test]
fn the_editor_preview_pitch_lfo_moves_the_read_speed() {
    let tone: Vec<f32> = (0..96_000)
        .map(|i| (0.15 * (core::f64::consts::TAU * 1_000.0 * f64::from(i) / SR).sin()) as f32)
        .collect();
    let pitch = ClipModulation {
        lfo_speed: 2.0,
        ..square_lfo(LfoTarget::Pitch, 1.0)
    };
    let (out, _) = preview_modulated(&tone, pitch);
    let (up, down) = (
        crossing_rate(&out, 5_000, 4_000),
        crossing_rate(&out, 15_000, 4_000),
    );
    assert!((up - 2_000.0).abs() < 25.0, "first half {up} Hz");
    assert!((down - 500.0).abs() < 25.0, "second half {down} Hz");

    let (mut engine, mut handle) = engine(SR);
    let tape = AuditionParams {
        speed: 0.5,
        ..AuditionParams::default()
    };
    handle
        .start_region_preview(
            source(vec![tone.clone(), tone], SR),
            &tape,
            &region(0.0, 2.0, false),
        )
        .unwrap();
    let mut out = Vec::new();
    while out.len() < 10_000 {
        out.extend(block(&mut engine));
    }
    let slow = crossing_rate(&out, 5_000, 4_000);
    assert!((slow - 500.0).abs() < 25.0, "tape {slow} Hz");
}

/// The editor's audition carries the envelope (the delay is
/// silent, the sustain is reached instead of dry audio), live knob changes keep the cursor and
/// reach only the owning audition, and a view that no longer owns the preview can neither
/// reshape nor stop a newer one.
#[test]
fn the_editor_audition_follows_its_envelope_and_its_owner() {
    let (mut engine, mut handle) = engine(SR);
    let constant = source(vec![vec![0.2; 48_000], vec![0.2; 48_000]], SR);
    let mut shaping = AuditionShaping {
        modulation: ClipModulation {
            envelope_enabled: true,
            env_delay: 0.05,
            env_attack: 0.1,
            env_hold: 0.05,
            env_decay: 0.1,
            env_sustain: 0.4,
            env_release: 0.1,
            ..ClipModulation::default()
        },
        pan: 0.0,
    };
    handle
        .start_shaped_region_preview(
            Arc::clone(&constant),
            &half_level(7),
            &region(0.0, 1.0, false),
            &shaping,
        )
        .unwrap();
    let (left, _) = stereo_block(&mut engine);
    assert!(left.iter().all(|s| s.abs() < 1e-7), "the delay is silent");
    let mut left = left;
    for _ in 0..80 {
        left = stereo_block(&mut engine).0;
    }
    assert!((left[128] - 0.04).abs() < 0.001, "sustain {}", left[128]);

    // Live settings: the cursor runs on (one more block), the new sustain and pan sound.
    let before = handle.preview_status().position_seconds;
    shaping.modulation.env_sustain = 0.8;
    shaping.pan = 1.0;
    handle.shape_preview(7, &shaping).unwrap();
    let (left, right) = stereo_block(&mut engine);
    let after = handle.preview_status().position_seconds;
    assert!(
        (after - before - BLOCK as f64 / SR).abs() < 1e-9,
        "{before} -> {after}"
    );
    assert!(left.iter().all(|s| s.abs() < 1e-7), "panned right");
    assert!((right[128] - 0.08).abs() < 0.001, "right {}", right[128]);

    // Another view's settings and stop do not touch this audition.
    let silent = AuditionShaping {
        modulation: ClipModulation {
            env_sustain: 0.0,
            ..shaping.modulation
        },
        ..shaping
    };
    handle.shape_preview(8, &silent).unwrap();
    handle.stop_preview(8).unwrap();
    let (_, right) = stereo_block(&mut engine);
    assert!(
        right.iter().all(|s| *s > 0.07),
        "a stale view changed the audition"
    );
    assert_eq!(handle.audition(), Some(7));

    // The owner stops it: the next block after the stop fade is silent.
    handle.stop_preview(7).unwrap();
    stereo_block(&mut engine);
    let (left, right) = stereo_block(&mut engine);
    assert!(left.iter().chain(&right).all(|s| *s == 0.0));
    assert!(handle.preview_status().finished);

    // A late stop of an old owner cannot stop a newly started audition.
    handle
        .start_shaped_region_preview(constant, &half_level(9), &region(0.0, 1.0, false), &shaping)
        .unwrap();
    stereo_block(&mut engine);
    handle.stop_preview(7).unwrap();
    stereo_block(&mut engine);
    assert_eq!(handle.audition(), Some(9));
}

// ---------------------------------------------------------------------------------------------
// Host levels around an insert, rendered offline.

const SR: f64 = 48_000.0;
const MAIN: TrackId = TrackId(10);
const KEY: TrackId = TrackId(11);
/// The clips are four seconds long; the render stops half a second before their end (and its
/// fade). The level match (0.4 s smoothing, 50 ms output glide) has settled long before.
const FRAMES: i64 = 192_000;
const RENDER: i64 = 168_000;

/// Multiplies the main input by four (the legacy gain fixture) and records the last sidechain
/// sample it heard.
struct GainFixture {
    key: Arc<AtomicU32>,
}

impl Processor for GainFixture {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if let Some(key) = ctx.aux_inputs.first()
            && key.frames() > 0
        {
            let last = key.channel(0)[key.frames() - 1];
            self.key.store(last.to_bits(), Ordering::Relaxed);
        }
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s *= 4.0;
            }
        }
        ProcessStatus::Continue
    }
}

fn dc_clip(value: f32) -> AudioClipDesc {
    let mut buffer = AudioBuffer::new(2, FRAMES as usize);
    buffer.channel_mut(0).fill(value);
    buffer.channel_mut(1).fill(value);
    AudioClipDesc {
        params: AudioClipParams {
            start_beat: 0.0,
            length_beats: 8.0,
            ..AudioClipParams::default()
        },
        source: Arc::new(MemoryClipSource::new(Arc::new(buffer), SR)),
    }
}

struct Slot {
    levels: Option<HostLevels>,
    mix: f32,
    bypass: bool,
}

/// A 0.125 DC track (the legacy fixture level) into the master, optionally through the gain
/// fixture; a 0.3 DC key track feeds the fixture's sidechain. Returns the left channel and
/// the last key sample the fixture heard.
fn render_host(slot: Option<Slot>) -> (Vec<f32>, f32) {
    let key_seen = Arc::new(AtomicU32::new(0));
    let mut desc = SessionDesc::with_master();
    let mut main = TrackDesc::new(MAIN, TrackKind::Audio, "Main");
    main.audio_clips.push(dc_clip(0.125));
    if let Some(slot) = slot {
        let seen = Arc::clone(&key_seen);
        let mut insert = InsertDesc::new(
            InsertId(1),
            Arc::new(move || {
                Box::new(GainFixture {
                    key: Arc::clone(&seen),
                })
            }),
            BusLayout::stereo_effect_with_sidechain(),
        );
        insert.mix = slot.mix;
        insert.bypass = slot.bypass;
        main.inserts.push(insert);
        if let Some(levels) = slot.levels {
            main.insert_levels.push(InsertLevelsDesc {
                insert: InsertId(1),
                levels,
            });
        }
    }
    let mut key = TrackDesc::new(KEY, TrackKind::Audio, "Key");
    key.audio_clips.push(dc_clip(0.3));
    desc.tracks.push(main);
    desc.tracks.push(key);
    // The key track only feeds the sidechain: the master hears the main track alone.
    desc.routes.push(RouteDesc::audio(MAIN, TrackId(0)));
    desc.routes.push(RouteDesc {
        kind: RouteKind::Sidechain,
        ..RouteDesc::audio(KEY, MAIN)
    });
    let (left, _) = render_desc(&desc, RENDER);
    (left, f32::from_bits(key_seen.load(Ordering::Relaxed)))
}

/// Renders `frames` of `desc` offline at 120 bpm in 256-frame blocks; left and right.
fn render_desc(desc: &SessionDesc, frames: i64) -> (Vec<f32>, Vec<f32>) {
    let plan = SessionCompiler::new()
        .compile(
            desc,
            &TempoMap::constant(SR, 120.0, TimeSignature::COMMON),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: BLOCK as u32,
                mode: ProcessMode::Offline,
            },
        )
        .unwrap();
    let options = RenderOptions {
        start: 0,
        end: frames,
        block_frames: BLOCK as u32,
        ..RenderOptions::default()
    };
    let (mut left, mut right) = (Vec::new(), Vec::new());
    render_offline(plan, &options, &RenderProgress::new(), |b| {
        left.extend_from_slice(b.channel(0));
        right.extend_from_slice(b.channel(1));
        Ok::<(), ()>(())
    })
    .unwrap();
    (left, right)
}

fn matched() -> HostLevels {
    HostLevels {
        match_output: true,
        ..HostLevels::default()
    }
}

/// The settled level: the last sample of the render.
fn settled(out: &[f32]) -> f32 {
    *out.last().unwrap()
}

/// A hosted effect is exact by default; with level matching
/// it converges to its dry input, and at half wet/dry it keeps that loudness.
#[test]
fn a_matched_effect_returns_to_the_dry_level_also_half_wet() {
    let (dry, _) = render_host(None);
    let dry = settled(&dry);
    assert!(dry > 0.05, "dry {dry}");
    let (plain, _) = render_host(Some(Slot {
        levels: None,
        mix: 1.0,
        bypass: false,
    }));
    assert!((settled(&plain) - 4.0 * dry).abs() < 1e-6);
    let (full, _) = render_host(Some(Slot {
        levels: Some(matched()),
        mix: 1.0,
        bypass: false,
    }));
    assert!(
        (settled(&full) - dry).abs() < 3e-4 * 4.0,
        "matched {} against dry {dry}",
        settled(&full)
    );
    let (half, _) = render_host(Some(Slot {
        levels: Some(matched()),
        mix: 0.5,
        bypass: false,
    }));
    assert!(
        (settled(&half) - dry).abs() < 3e-4 * 4.0,
        "half wet {} against dry {dry}",
        settled(&half)
    );
}

/// A bypassed matched effect is its dry input, sample for
/// sample.
#[test]
fn a_bypassed_matched_effect_is_the_dry_signal() {
    let (dry, _) = render_host(None);
    let (bypassed, _) = render_host(Some(Slot {
        levels: Some(matched()),
        mix: 1.0,
        bypass: true,
    }));
    assert!(bypassed == dry);
}

/// +6 dB in, -6 dB out around the x4 fixture gives 4x the
/// input once, and the input trim does not touch the sidechain key the fixture hears.
#[test]
fn the_input_trim_leaves_the_sidechain_key_alone() {
    let (dry, _) = render_host(None);
    let (untrimmed, key_plain) = render_host(Some(Slot {
        levels: None,
        mix: 1.0,
        bypass: false,
    }));
    let (trimmed, key_trimmed) = render_host(Some(Slot {
        levels: Some(HostLevels {
            input_db: 6.020_6,
            output_db: -6.020_6,
            ..HostLevels::default()
        }),
        mix: 1.0,
        bypass: false,
    }));
    assert!(key_plain > 0.01, "the fixture heard no key: {key_plain}");
    assert_eq!(key_trimmed, key_plain);
    assert!((settled(&trimmed) - settled(&untrimmed)).abs() < 1e-5);
    assert!((settled(&trimmed) - 4.0 * settled(&dry)).abs() < 1e-5);
}
