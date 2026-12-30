//! Reading a stretched, looped or warped clip neither allocates nor locks (1.x: the grain search is
//! bounded and allocation-free).
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "small test positions"
)]

use std::sync::Arc;

use hyperion_core::AudioBuffer;
use hyperion_engine::clip::{AudioClipParams, ClipReader, SourceInfo};
use hyperion_engine::clip_stretch::{
    ClipStretchParams, StretchMode, StretchPlan, StretchedClipSource, StretchedSource, WarpMarker,
    WarpTimeMap,
};
use hyperion_testkit::rt::assert_rt_safe;

const RATE: f64 = 48_000.0;
const SOURCE_FRAMES: usize = 48_000;

fn source() -> Arc<AudioBuffer> {
    let mut buffer = AudioBuffer::new(2, SOURCE_FRAMES);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            let x = (i * (ch + 3)) as f32;
            *s = (x * 0.011).sin() * 0.3 + (x * 0.0009).cos() * 0.1;
        }
    }
    Arc::new(buffer)
}

fn reader(
    buffer: &Arc<AudioBuffer>,
    params: &AudioClipParams,
    stretch: &ClipStretchParams,
    length: u64,
) -> StretchedSource {
    let info = SourceInfo {
        sample_rate: RATE,
        channels: 2,
        frames: SOURCE_FRAMES as u64,
    };
    let plan = StretchPlan::resolve(params, stretch, &info, 120.0, RATE, false);
    StretchedSource::new(
        Arc::clone(buffer),
        stretch.warp_markers.clone().into(),
        plan,
        length,
        RATE,
    )
}

#[test]
fn reading_stretched_looped_and_warped_clips_is_real_time_safe() {
    let buffer = source();
    let clip = AudioClipParams {
        length_beats: 8.0,
        ..AudioClipParams::default()
    };
    // Pitch-locked (one second over four), with grain alignment.
    let stretched = ClipStretchParams {
        use_time_stretch: true,
        ..ClipStretchParams::default()
    };
    // Pitch-locked and looped with a seam crossfade.
    let looped = ClipStretchParams {
        use_time_stretch: true,
        loop_enabled: true,
        loop_start: 0.25,
        loop_end: 0.5,
        loop_crossfade: 0.1,
        ..ClipStretchParams::default()
    };
    // Plain path with warp markers.
    let warped = ClipStretchParams {
        warp_markers: vec![
            WarpMarker {
                clip_seconds: 0.1,
                source_seconds: 0.15,
            },
            WarpMarker {
                clip_seconds: 0.4,
                source_seconds: 0.35,
            },
        ],
        ..ClipStretchParams::default()
    };
    // Tape (clipStretchMode 2, resample): speed and pitch move together, no grains.
    let tape = ClipStretchParams {
        use_time_stretch: true,
        preserve_pitch: false,
        mode: StretchMode::ResampleTape,
        ..ClipStretchParams::default()
    };
    let mut readers = [
        reader(&buffer, &clip, &stretched, 192_000),
        reader(&buffer, &clip, &looped, 192_000),
        reader(&buffer, &clip, &warped, 48_000),
        reader(&buffer, &clip, &tape, 192_000),
    ];
    assert!(readers[0].plan().pitch_locked && readers[0].plan().grains.search_radius > 0);
    assert!(readers[1].plan().pitch_locked && readers[1].plan().loop_crossfade > 1.0);
    assert!(readers[2].plan().warped);
    assert!(!readers[3].plan().pitch_locked && readers[3].plan().time_warped);
    let other = *reader(
        &buffer,
        &AudioClipParams {
            length_beats: 4.0,
            ..AudioClipParams::default()
        },
        &stretched,
        96_000,
    )
    .plan();

    let mut block = AudioBuffer::new(2, 256);
    let mut heard = [0.0f32; 4];
    assert_rt_safe(|| {
        for (reader, peak) in readers.iter_mut().zip(&mut heard) {
            let mut position = -256i64;
            while position < 40_000 {
                let status = reader.read(position, &mut block.view_mut());
                if status.valid_frames > 0 {
                    for ch in 0..2 {
                        for s in block.channel(ch) {
                            *peak = peak.max(s.abs());
                        }
                    }
                }
                position += 256;
            }
            // A new plan in the middle of playback, and a jump back.
            reader.set_plan(other);
            let _ = reader.render(20_000, 3, &mut block.view_mut());
            let _ = reader.render(0, 0, &mut block.view_mut());
            // Re-timed under a tempo map, with a musical shift.
            reader.follow_tempo(150.0, 17);
            let _ = reader.read(1_000, &mut block.view_mut());
            reader.follow_tempo(90.0, -40);
            let _ = reader.read(1_256, &mut block.view_mut());
        }
    });
    assert!(heard.iter().all(|peak| *peak > 0.1), "{heard:?}");
}

/// Warp markers on a pitch-locked clip (looped or not) as a time map: reading it, and swapping
/// in a new map (a marker drag) during playback, neither allocates nor frees on the audio
/// thread; the old map comes back to the caller.
#[test]
fn reading_and_swapping_a_warp_time_map_is_real_time_safe() {
    let buffer = source();
    let clip = AudioClipParams {
        length_beats: 4.0,
        ..AudioClipParams::default()
    };
    let marked = |clip_seconds: f64, looped: bool| ClipStretchParams {
        use_time_stretch: true,
        loop_enabled: looped,
        loop_start: 0.25,
        loop_end: 0.75,
        warp_markers: vec![
            WarpMarker {
                clip_seconds,
                source_seconds: 0.5,
            },
            WarpMarker {
                clip_seconds: 0.8,
                source_seconds: 0.7,
            },
        ],
        ..ClipStretchParams::default()
    };
    let info = SourceInfo {
        sample_rate: RATE,
        channels: 2,
        frames: SOURCE_FRAMES as u64,
    };
    for looped in [false, true] {
        let mut reader = reader(&buffer, &clip, &marked(0.6, looped), 192_000);
        assert!(reader.plan().pitch_locked && reader.plan().time_mapped);
        assert!(reader.time_map().is_some());
        // The edited map is built off the audio thread.
        let stretch = marked(0.4, looped);
        let plan = StretchPlan::resolve(&clip, &stretch, &info, 120.0, RATE, false);
        let mut edited = WarpTimeMap::build(&stretch.warp_markers, &plan).map(Arc::new);
        assert!(edited.is_some());
        let mut retired = None;
        let mut block = AudioBuffer::new(2, 256);
        let mut peak = 0.0f32;
        assert_rt_safe(|| {
            let mut position = 0i64;
            while position < 150_000 {
                if position == 20_480 {
                    retired = reader.set_time_map(edited.take());
                }
                let _ = reader.read(position, &mut block.view_mut());
                peak = peak.max(block.channel(0).iter().fold(0.0f32, |m, s| m.max(s.abs())));
                position += 256;
            }
            reader.follow_tempo(150.0, 17);
            let _ = reader.read(1_000, &mut block.view_mut());
        });
        assert!(retired.is_some() && peak > 0.1, "{peak}");
        // Retired off the audio thread.
        drop(retired);
    }
}

/// A marker edit reaches a playing clip the normal way: a new session plan whose clip source
/// carries the new map; the swap and the playback under it never allocate, the old plan (and
/// its map) is retired off the audio thread.
#[test]
fn a_session_swap_with_a_new_warp_time_map_never_allocates() {
    use hyperion_audio_io::StreamTime;
    use hyperion_engine::plan::PlanConfig;
    use hyperion_engine::session::{
        AudioClipDesc, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
    };
    use hyperion_engine::transport::TransportCommand;
    use hyperion_engine::{Engine, EngineConfig, SessionCompiler};

    let buffer = source();
    let info = SourceInfo {
        sample_rate: RATE,
        channels: 2,
        frames: SOURCE_FRAMES as u64,
    };
    let params = AudioClipParams {
        length_beats: 4.0,
        ..AudioClipParams::default()
    };
    let session = |clip_seconds: f64| {
        let stretch = ClipStretchParams {
            use_time_stretch: true,
            warp_markers: vec![WarpMarker {
                clip_seconds,
                source_seconds: 0.5,
            }],
            ..ClipStretchParams::default()
        };
        let plan = StretchPlan::resolve(&params, &stretch, &info, 120.0, RATE, false);
        let source = StretchedClipSource::new(
            Arc::clone(&buffer),
            stretch.warp_markers.into(),
            plan,
            96_000,
            RATE,
        );
        assert!(source.time_map().is_some());
        let mut desc = SessionDesc::with_master();
        let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Warped");
        track.audio_clips.push(AudioClipDesc {
            params: StretchedClipSource::playback_params(&params),
            source: Arc::new(source),
        });
        desc.tracks.push(track);
        desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
        desc
    };
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let tempo = crate::support::tempo();
    let plan = compiler.compile(&session(0.7), &tempo, &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let input = AudioBuffer::new(2, 256);
    let mut out = AudioBuffer::new(2, 256);
    let mut peak = 0.0f32;
    for round in 0..120 {
        if round % 20 == 10 {
            // A marker drag: a new map, built with the plan off the audio thread.
            let clip_seconds = 0.3 + f64::from(round) * 0.004;
            let plan = compiler
                .compile(&session(clip_seconds), &tempo, &config)
                .unwrap();
            handle.send_session(&mut compiler, plan).unwrap();
        }
        assert_rt_safe(|| {
            engine.run_device_block(
                256,
                input.view(),
                out.view_mut(),
                StreamTime {
                    sample_position: 0,
                    host_time_ns: 0,
                    discontinuity: false,
                },
            );
        });
        peak = peak.max(out.channel(0).iter().fold(0.0f32, |m, s| m.max(s.abs())));
        handle.poll();
    }
    assert!(peak > 0.01, "{peak}");
}

#[test]
#[ignore = "perf: per-clip per-segment cost of following a tempo map; report, no limit"]
#[allow(
    clippy::print_stderr,
    clippy::cast_sign_loss,
    reason = "the measurement is the output"
)]
fn perf_following_a_tempo_map_per_clip_and_segment() {
    use hyperion_core::TimeSignature;
    use hyperion_engine::TempoMap;
    use hyperion_engine::tempo::{TempoPoint, TempoShape};
    use hyperion_testkit::timing::{measure, percentile};

    const CALLS: usize = 1_000;
    let buffer = source();
    let clip = AudioClipParams {
        length_beats: 64.0,
        ..AudioClipParams::default()
    };
    let synced = ClipStretchParams {
        use_time_stretch: true,
        tempo_sync: true,
        source_bpm: 100.0,
        ..ClipStretchParams::default()
    };
    for points in [2usize, 64] {
        // Alternating steps and ramps, `points` of them over 64 beats.
        let tempo: Vec<TempoPoint> = (0..points)
            .map(|i| TempoPoint {
                beat: i as f64 * 64.0 / points as f64,
                bpm: if i % 2 == 0 { 120.0 } else { 150.0 },
                shape: if i % 4 < 2 {
                    TempoShape::Step
                } else {
                    TempoShape::Ramp
                },
            })
            .collect();
        let map = TempoMap::build(RATE, 120.0, TimeSignature::COMMON, &tempo, &[]);
        assert!(map.has_tempo_changes());
        let mut reader = reader(&buffer, &clip, &synced, 1_536_000);
        let mut start = 0i64;
        // One sample: CALLS segments of 256 frames, each doing what the clip loop does for a
        // clip that follows the tempo (tempo lookups, shift, re-timed plan).
        let samples = measure(200, || {
            for _ in 0..CALLS {
                let beats = map.samples_to_beats(start);
                let bpm = map.bpm_at_beats(beats);
                let musical = (beats * RATE * 60.0 / bpm.max(1.0)).round() as i64;
                reader.follow_tempo(bpm, musical - start);
                start = (start + 256) % 1_536_000;
            }
        });
        let ns =
            |p: f64| percentile(&samples, p).map_or(0.0, |d| d.as_secs_f64() * 1e9 / CALLS as f64);
        eprintln!(
            "{points} tempo points ({} profile): per clip per segment p50 {:.0} ns, p99 {:.0} ns",
            if cfg!(debug_assertions) {
                "dev"
            } else {
                "release"
            },
            ns(50.0),
            ns(99.0),
        );
    }
}
