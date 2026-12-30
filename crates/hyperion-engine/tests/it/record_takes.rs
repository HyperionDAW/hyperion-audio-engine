//! Recording end to end: a simulated loopback device feeds the engine's output back into its
//! input after the round-trip latency; the recorded takes must line up with the played timeline.
//! Also: `.part` + atomic commit, failures, punch/pre-roll/loop takes, overflow, MIDI takes.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::unwrap_used,
    reason = "test helpers; signals and positions are small"
)]

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hyperion_core::{AudioBuffer, EventBody, TimeSignature};
use hyperion_engine::TempoMap;
use hyperion_engine::record::{
    AudioArm, InputChannels, LatencyModel, LivePeak, MidiInputFilter, MidiTakeOptions,
    PART_EXTENSION, RecordEvent, RecordedMidiTake, RecordedTake, RecorderConfig, RecorderHandle,
    RecorderRt, recorder,
};
use hyperion_engine::session::TrackId;
use hyperion_engine::transport::{Transport, TransportCommand};

const SR: f64 = 48_000.0;
const AUDIO_TRACK: TrackId = TrackId(7);
const MIDI_TRACK: TrackId = TrackId(9);
/// Arbitrary stream origin: stream positions are not recorder positions.
const STREAM_ORIGIN: u64 = 1_000_003;

/// 120 bpm: 24_000 samples per beat.
fn tempo() -> TempoMap {
    TempoMap::constant(SR, 120.0, TimeSignature::COMMON)
}

/// A distinct non-zero value per timeline sample, so any misalignment shows.
fn source(t: i64) -> f32 {
    (t.rem_euclid(9973) as f32 + 1.0) / 10_000.0
}

/// Test directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "hyperion-record-test-{name}-{}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn files_with(&self, suffix: &str) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().ends_with(suffix))
            .collect();
        v.sort();
        v
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

/// Transport + recorder + loopback device + reference model of what was played.
struct Rig {
    transport: Transport,
    tempo: TempoMap,
    rt: RecorderRt,
    handle: Option<RecorderHandle>,
    delay: VecDeque<f32>,
    /// Per device frame: timeline sample of the rendered output (`None` = not rolling).
    timeline_at: Vec<Option<i64>>,
    /// Per device frame: the transport recorded there.
    recording_at: Vec<bool>,
    /// MIDI input (device position, body), pushed at the start of the period after it happened.
    midi: Vec<(i64, EventBody)>,
    /// Live target track of each `midi` event; missing entries play on [`MIDI_TRACK`].
    midi_tracks: Vec<TrackId>,
    next_midi: usize,
}

impl Rig {
    fn new(config: RecorderConfig, latency: LatencyModel, round_trip: usize) -> Self {
        let (rt, mut handle) = recorder(config).unwrap();
        handle.set_latency(latency).unwrap();
        handle.set_midi_options(MidiTakeOptions::EXACT);
        let mut transport = Transport::new();
        transport.apply(TransportCommand::SetRecord(true), &tempo());
        Self {
            transport,
            tempo: tempo(),
            rt,
            handle: Some(handle),
            delay: std::iter::repeat_n(0.0, round_trip).collect(),
            timeline_at: Vec::new(),
            recording_at: Vec::new(),
            midi: Vec::new(),
            midi_tracks: Vec::new(),
            next_midi: 0,
        }
    }

    fn handle(&mut self) -> &mut RecorderHandle {
        self.handle.as_mut().unwrap()
    }

    fn arm_audio(&mut self, dir: &Path, input: InputChannels) {
        self.handle()
            .arm_audio(
                AUDIO_TRACK,
                AudioArm {
                    input,
                    directory: dir.to_path_buf(),
                    name: "Vox".to_owned(),
                },
            )
            .unwrap();
    }

    fn cmd(&mut self, command: TransportCommand) {
        self.transport.apply(command, &self.tempo);
    }

    fn device(&self) -> i64 {
        self.timeline_at.len() as i64
    }

    /// One device period of `n` frames.
    fn block(&mut self, n: u32) {
        let plan = self.transport.plan_block(n, &self.tempo);
        let mut out = vec![0.0f32; n as usize];
        for s in plan.segments() {
            for k in 0..s.frames {
                if s.is_rolling() {
                    let t = s.start + i64::from(k);
                    out[(s.offset + k) as usize] = source(t);
                    self.timeline_at.push(Some(t));
                } else {
                    self.timeline_at.push(None);
                }
                self.recording_at.push(s.recording);
            }
        }
        // Device: input frame i is the output from `round_trip` frames earlier.
        let mut input = AudioBuffer::new(4, n as usize);
        for (i, o) in out.iter().enumerate() {
            self.delay.push_back(*o);
            let v = self.delay.pop_front().unwrap();
            input.channel_mut(1)[i] = v;
            input.channel_mut(2)[i] = -v;
        }
        let start = self.device() - i64::from(n);
        self.rt.begin_block(STREAM_ORIGIN + start as u64, false);
        while self.next_midi < self.midi.len() && self.midi[self.next_midi].0 < start {
            let (at, body) = self.midi[self.next_midi];
            let track = self
                .midi_tracks
                .get(self.next_midi)
                .copied()
                .unwrap_or(MIDI_TRACK);
            assert!(self.rt.push_midi(STREAM_ORIGIN + at as u64, 0, track, body));
            self.next_midi += 1;
        }
        for s in plan.segments() {
            self.rt.capture(s, &input.view());
        }
    }

    fn run(&mut self, frames: i64, block: u32) {
        let end = self.device() + frames;
        while self.device() < end {
            let n = u32::try_from(end - self.device()).unwrap().min(block);
            self.block(n);
        }
    }

    /// Runs until the audio thread has closed every take, then stops the writer.
    fn finish(&mut self, block: u32) -> Vec<RecordEvent> {
        let mut guard = 0;
        while self.rt.is_capturing() {
            self.block(block);
            guard += 1;
            assert!(guard < 100_000, "takes never closed");
        }
        self.handle.take().unwrap().shutdown(&self.tempo)
    }

    /// Expected runs from the reference model: `(timeline_start, frames)` of every contiguous
    /// stretch the input recorded, captured `compensation` frames after it was played.
    fn expected_runs(&self, compensation: i64) -> Vec<(i64, i64)> {
        let mut runs: Vec<(i64, i64)> = Vec::new();
        let mut prev: Option<i64> = None;
        for d in 0..self.device() {
            let src = d - compensation;
            let t = (src >= 0)
                .then(|| {
                    let i = src as usize;
                    self.timeline_at[i].filter(|_| self.recording_at[i])
                })
                .flatten();
            match (t, prev) {
                (Some(t), Some(p)) if t == p + 1 => {
                    if let Some(last) = runs.last_mut() {
                        last.1 += 1;
                    }
                }
                (Some(t), _) => runs.push((t, 1)),
                (None, _) => {}
            }
            prev = t;
        }
        runs
    }

    /// Timeline of a MIDI event played at device frame `d`.
    fn midi_timeline(&self, d: i64, compensation: i64) -> Option<i64> {
        let i = usize::try_from(d - compensation).ok()?;
        self.timeline_at[i].filter(|_| self.recording_at[i])
    }
}

fn audio_takes(events: &[RecordEvent]) -> Vec<RecordedTake> {
    events
        .iter()
        .filter_map(|e| match e {
            RecordEvent::Audio(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

fn midi_takes(events: &[RecordEvent]) -> Vec<RecordedMidiTake> {
    events
        .iter()
        .filter_map(|e| match e {
            RecordEvent::Midi(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

/// Every take's audio equals the source at its timeline position (exactly, both channels).
fn assert_aligned(takes: &[RecordedTake]) {
    for take in takes {
        let wav = hyperion_testkit::wav::read_file(&take.path).unwrap();
        assert_eq!(wav.sample_rate, 48_000);
        assert_eq!(wav.channels.len(), 2);
        for k in 0..take.frames {
            let t = take.timeline_start + k as i64;
            let at = (take.file_offset + k) as usize;
            let (l, r) = (wav.channels[0][at], wav.channels[1][at]);
            assert_eq!(
                l.to_bits(),
                source(t).to_bits(),
                "take pass {} frame {k} (timeline {t}) misaligned",
                take.pass
            );
            assert_eq!(r.to_bits(), (-source(t)).to_bits());
        }
    }
}

fn assert_runs(takes: &[RecordedTake], expected: &[(i64, i64)]) {
    let got: Vec<(i64, i64)> = takes
        .iter()
        .map(|t| (t.timeline_start, t.frames as i64))
        .collect();
    assert_eq!(got, expected);
}

fn config() -> RecorderConfig {
    RecorderConfig {
        midi_guard_frames: 1024,
        ..RecorderConfig::new(SR)
    }
}

#[test]
fn loopback_alignment_across_block_sizes_and_latencies() {
    // (input, output, user offset, true round trip of the simulated device)
    let latencies = [
        (0u32, 0u32, 0i32, 0usize),
        (64, 64, 0, 128),
        (131, 259, 0, 390),
        (1000, 2017, 0, 3017),
        // Device under-reports by 50: calibrated with a negative user offset... and over-reports.
        (100, 100, -50, 150),
        (300, 200, 77, 577),
    ];
    for block in [1u32, 32, 37, 64, 512, 4096] {
        for (i, &(input, output, offset, round_trip)) in latencies.iter().enumerate() {
            let dir = TempDir::new(&format!("loopback-{block}-{i}"));
            let latency = LatencyModel {
                input,
                output,
                midi_input: 0,
                user_offset: offset,
            };
            let mut rig = Rig::new(config(), latency, round_trip);
            rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
            rig.run(500, block);
            rig.cmd(TransportCommand::Locate(10_000));
            rig.cmd(TransportCommand::Play);
            rig.run(9_000, block);
            rig.cmd(TransportCommand::Stop);
            let events = rig.finish(block);
            let takes = audio_takes(&events);
            assert_eq!(takes.len(), 1, "block {block} latency {i}: {events:?}");
            let take = &takes[0];
            let rolled = rig.timeline_at.iter().flatten().count() as u64;
            assert_eq!(take.timeline_start, 10_000, "block {block} latency {i}");
            assert_eq!(take.frames, rolled, "block {block} latency {i}");
            assert_eq!(take.file_offset, 0);
            assert_eq!(take.pass, 0);
            assert!(!take.damaged);
            assert_eq!(take.track, AUDIO_TRACK);
            assert_runs(&takes, &rig.expected_runs(latency.audio_compensation()));
            assert_aligned(&takes);
            // Committed: final file only.
            assert!(dir.files_with(PART_EXTENSION).is_empty());
            assert_eq!(dir.files_with(".wav"), vec![take.path.clone()]);
        }
    }
}

#[test]
fn loop_recording_gives_one_take_per_pass() {
    let dir = TempDir::new("loop");
    let latency = LatencyModel::new(500, 700);
    let mut rig = Rig::new(config(), latency, 1200);
    rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
    rig.cmd(TransportCommand::SetLoop {
        start_beats: 1.0,
        end_beats: 1.5,
    });
    rig.cmd(TransportCommand::SetLoopEnabled(true));
    rig.cmd(TransportCommand::Locate(18_000));
    rig.cmd(TransportCommand::Play);
    // 18_000 to the loop end, then 2.5 passes of 12_000.
    rig.run(18_000 + 30_000, 256);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(256);
    let takes = audio_takes(&events);
    assert_runs(&takes, &rig.expected_runs(1200));
    let passes: Vec<u32> = takes.iter().map(|t| t.pass).collect();
    assert_eq!(passes, vec![0, 1, 2, 3]);
    assert_eq!(takes[0].timeline_start, 18_000);
    assert_eq!(takes[0].frames, 18_000);
    for t in &takes[1..3] {
        assert_eq!((t.timeline_start, t.frames), (24_000, 12_000));
    }
    assert_eq!((takes[3].timeline_start, takes[3].frames), (24_000, 6_000));
    // One file, passes back to back.
    let mut offset = 0;
    for t in &takes {
        assert_eq!(t.path, takes[0].path);
        assert_eq!(t.file_offset, offset);
        offset += t.frames;
    }
    assert_aligned(&takes);
}

#[test]
fn punch_and_pre_roll_are_trimmed_on_compensated_positions() {
    let dir = TempDir::new("punch");
    let latency = LatencyModel::new(300, 700);
    let mut rig = Rig::new(config(), latency, 1000);
    rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
    rig.cmd(TransportCommand::SetPunch {
        in_beats: 2.0,
        out_beats: 3.0,
    });
    rig.cmd(TransportCommand::SetPunchEnabled(true));
    rig.cmd(TransportCommand::SetPreRoll(1.0));
    rig.cmd(TransportCommand::LocateBeats(1.5));
    rig.cmd(TransportCommand::Play);
    rig.run(80_000, 333);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(333);
    let takes = audio_takes(&events);
    assert_runs(&takes, &[(48_000, 24_000)]);
    assert_eq!(rig.expected_runs(1000), vec![(48_000, 24_000)]);
    assert_aligned(&takes);

    // Pre-roll without punch: recording starts exactly at the play position.
    let dir = TempDir::new("preroll");
    let mut rig = Rig::new(config(), latency, 1000);
    rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
    rig.cmd(TransportCommand::SetPreRoll(2.0));
    rig.cmd(TransportCommand::Locate(60_000));
    rig.cmd(TransportCommand::Play);
    rig.run(60_000, 512);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(512);
    let takes = audio_takes(&events);
    assert_eq!(takes.len(), 1);
    assert_eq!(takes[0].timeline_start, 60_000);
    assert_eq!(takes[0].frames, 60_000 - 48_000);
    assert_aligned(&takes);
}

/// Live peaks of the growing clip: one entry per callback over the recorded timeline, without
/// the pre-roll, each the loudest recorded sample of its stretch; a new take starts empty.
#[test]
#[allow(clippy::float_cmp, reason = "each peak is one recorded sample")]
fn live_peaks_follow_the_take_being_recorded() {
    let dir = TempDir::new("peaks");
    let latency = LatencyModel::new(300, 700);
    let mut rig = Rig::new(config(), latency, 1000);
    let mut peaks: Vec<LivePeak> = Vec::new();
    // Never armed: nothing.
    assert!(!rig.handle().copy_live_peaks(AUDIO_TRACK, &mut peaks));
    rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
    assert!(!rig.handle().copy_live_peaks(AUDIO_TRACK, &mut peaks));
    rig.cmd(TransportCommand::SetPreRoll(2.0));
    rig.cmd(TransportCommand::Locate(60_000));
    rig.cmd(TransportCommand::Play);
    rig.run(60_000, 512);
    assert!(rig.handle().copy_live_peaks(AUDIO_TRACK, &mut peaks));
    // Contiguous from the play position (the pre-roll before it is not shown), one entry per
    // 512-frame callback apart from the first and the last one.
    assert_eq!(peaks[0].first_frame, 60_000);
    for pair in peaks.windows(2) {
        assert_eq!(pair[0].end_frame, pair[1].first_frame);
    }
    let inner = &peaks[1..peaks.len() - 1];
    assert!(
        inner.iter().all(|p| p.end_frame - p.first_frame == 512),
        "{peaks:?}"
    );
    let recorded = rig.expected_runs(1000);
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        peaks.last().unwrap().end_frame,
        recorded[0].0 + recorded[0].1
    );
    for p in &peaks {
        let loudest = (p.first_frame..p.end_frame)
            .map(|t| source(t).abs())
            .fold(0.0f32, f32::max);
        assert_eq!(p.peak, loudest, "{p:?}");
    }
    // Another track's lane is its own.
    assert!(!rig.handle().copy_live_peaks(TrackId(1), &mut peaks));
    assert!(peaks.is_empty());

    // Stopped: the last take's peaks stay until the next take starts.
    rig.cmd(TransportCommand::Stop);
    rig.run(4_096, 512);
    assert!(rig.handle().copy_live_peaks(AUDIO_TRACK, &mut peaks));
    let last = peaks.last().unwrap().end_frame;
    rig.cmd(TransportCommand::SetPreRoll(0.0));
    rig.cmd(TransportCommand::Locate(200_000));
    rig.cmd(TransportCommand::Play);
    rig.run(1_024, 512);
    rig.handle().copy_live_peaks(AUDIO_TRACK, &mut peaks);
    assert!(peaks.iter().all(|p| p.first_frame >= 200_000), "{last}");
    rig.run(4_096, 512);
    assert!(rig.handle().copy_live_peaks(AUDIO_TRACK, &mut peaks));
    assert_eq!(peaks[0].first_frame, 200_000);
    rig.cmd(TransportCommand::Stop);
    rig.finish(512);
}

#[test]
fn loop_with_punch_records_each_window() {
    let dir = TempDir::new("looppunch");
    let mut rig = Rig::new(config(), LatencyModel::new(256, 256), 512);
    rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
    rig.cmd(TransportCommand::SetLoop {
        start_beats: 1.0,
        end_beats: 2.0,
    });
    rig.cmd(TransportCommand::SetLoopEnabled(true));
    rig.cmd(TransportCommand::SetPunch {
        in_beats: 1.25,
        out_beats: 1.75,
    });
    rig.cmd(TransportCommand::SetPunchEnabled(true));
    rig.cmd(TransportCommand::LocateBeats(1.0));
    rig.cmd(TransportCommand::Play);
    rig.run(24_000 * 3, 480);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(480);
    let takes = audio_takes(&events);
    assert_runs(&takes, &[(30_000, 12_000); 3]);
    let passes: Vec<u32> = takes.iter().map(|t| t.pass).collect();
    assert_eq!(passes, vec![0, 1, 2]);
    assert_aligned(&takes);
}

/// Waits (bounded) until `f` holds.
fn wait_for(mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

#[test]
fn takes_are_written_to_part_files_and_committed_atomically() {
    let dir = TempDir::new("part");
    let mut rig = Rig::new(config(), LatencyModel::new(64, 64), 128);
    rig.arm_audio(&dir.0, InputChannels::Mono(1));
    rig.cmd(TransportCommand::Play);
    rig.run(4_096, 256);
    // While recording only the part exists.
    assert!(wait_for(|| dir.files_with(PART_EXTENSION).len() == 1));
    assert!(dir.files_with(".wav").is_empty());
    rig.run(4_096, 256);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(256);
    let takes = audio_takes(&events);
    assert_eq!(takes.len(), 1);
    assert_eq!(takes[0].channels, 1);
    assert!(dir.files_with(PART_EXTENSION).is_empty());
    let wavs = dir.files_with(".wav");
    assert_eq!(wavs, vec![dir.0.join("Vox_001.wav")]);
    let wav = hyperion_testkit::wav::read_file(&wavs[0]).unwrap();
    assert_eq!(wav.channels.len(), 1);
    assert_eq!(wav.frames() as u64, takes[0].frames);
    for k in 0..takes[0].frames {
        let t = takes[0].timeline_start + k as i64;
        assert_eq!(wav.channels[0][k as usize].to_bits(), source(t).to_bits());
    }

    // A second recording gets the next number.
    let (rt, mut handle) = recorder(config()).unwrap();
    rig.rt = rt;
    handle.set_latency(LatencyModel::new(64, 64)).unwrap();
    rig.handle = Some(handle);
    rig.arm_audio(&dir.0, InputChannels::Mono(1));
    rig.cmd(TransportCommand::Play);
    rig.run(1_000, 256);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(256);
    assert_eq!(audio_takes(&events)[0].path, dir.0.join("Vox_002.wav"));
}

#[test]
fn a_failed_commit_leaves_no_final_file() {
    let dir = TempDir::new("fail");
    let mut rig = Rig::new(config(), LatencyModel::new(64, 64), 128);
    rig.arm_audio(&dir.0, InputChannels::Mono(1));
    rig.cmd(TransportCommand::Play);
    rig.run(2_048, 256);
    assert!(wait_for(|| dir.files_with(PART_EXTENSION).len() == 1));
    // Something removes the part file while recording (disk ejected, cleaner, ...).
    fs::remove_file(&dir.files_with(PART_EXTENSION)[0]).unwrap();
    rig.run(2_048, 256);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(256);
    assert!(audio_takes(&events).is_empty());
    let failures: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            RecordEvent::Failed(f) => Some(f.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "{events:?}");
    assert_eq!(failures[0].track, AUDIO_TRACK);
    assert!(dir.files_with(".wav").is_empty());

    // Directory that cannot be created: reported, nothing written.
    let blocker = dir.0.join("not-a-dir");
    fs::write(&blocker, b"file").unwrap();
    let mut rig = Rig::new(config(), LatencyModel::new(64, 64), 128);
    rig.arm_audio(&blocker.join("takes"), InputChannels::Mono(1));
    rig.cmd(TransportCommand::Play);
    rig.run(2_048, 256);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(256);
    assert!(matches!(
        events.as_slice(),
        [RecordEvent::Failed(f)] if f.part_path.is_none() && f.track == AUDIO_TRACK
    ));
    assert!(dir.files_with(".wav").is_empty());
    assert!(dir.files_with(PART_EXTENSION).is_empty());
}

/// A take that fails is announced while the recording still runs, once; the other track goes on
/// and is committed.
#[test]
fn a_failure_is_announced_at_once_and_the_other_tracks_go_on() {
    const OTHER: TrackId = TrackId(8);
    let dir = TempDir::new("fail-early");
    let blocker = dir.0.join("not-a-dir");
    fs::write(&blocker, b"file").unwrap();
    let mut rig = Rig::new(config(), LatencyModel::new(64, 64), 128);
    rig.arm_audio(&blocker.join("takes"), InputChannels::Mono(1));
    rig.handle()
        .arm_audio(
            OTHER,
            AudioArm {
                input: InputChannels::Mono(1),
                directory: dir.0.clone(),
                name: "Gtr".to_owned(),
            },
        )
        .unwrap();
    rig.cmd(TransportCommand::Play);
    rig.run(8_192, 256);
    let map = tempo();
    let mut early = Vec::new();
    assert!(
        wait_for(|| {
            early.extend(rig.handle().poll_finished_takes(&map));
            !early.is_empty()
        }),
        "nothing was announced while recording"
    );
    assert!(
        matches!(early.as_slice(), [RecordEvent::Failed(f)] if f.track == AUDIO_TRACK),
        "{early:?}"
    );
    rig.run(8_192, 256);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(256);
    // The failure is not repeated; the other take is whole.
    assert!(
        matches!(events.as_slice(), [RecordEvent::Audio(t)] if t.track == OTHER && !t.damaged),
        "{events:?}"
    );
}

#[test]
fn tiny_takes_are_discarded() {
    let dir = TempDir::new("tiny");
    let mut rig = Rig::new(config(), LatencyModel::default(), 0);
    rig.arm_audio(&dir.0, InputChannels::Mono(1));
    rig.cmd(TransportCommand::Play);
    rig.run(128, 64);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(64);
    assert!(events.is_empty(), "{events:?}");
    assert!(fs::read_dir(&dir.0).unwrap().next().is_none());
}

#[test]
fn overflow_drops_frames_marks_damage_and_keeps_alignment() {
    let dir = TempDir::new("overflow");
    let cfg = RecorderConfig {
        chunk_frames: 64,
        pool_chunks: 2,
        ..config()
    };
    let mut rig = Rig::new(cfg, LatencyModel::default(), 0);
    rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
    rig.cmd(TransportCommand::Locate(1_000));
    rig.cmd(TransportCommand::Play);
    // Every block needs 32 chunks but the pool holds 2; between blocks the writer usually gets
    // time to recycle them, so the take has gaps (padded) as well as a lost tail.
    for _ in 0..4 {
        rig.block(4096);
        std::thread::sleep(Duration::from_millis(20));
    }
    rig.cmd(TransportCommand::Stop);
    let stats = rig.handle().stats();
    let events = rig.finish(4096);
    let takes = audio_takes(&events);
    assert_eq!(takes.len(), 1, "{events:?}");
    let take = &takes[0];
    assert!(take.damaged);
    assert!(take.dropped_frames > 0);
    assert_eq!(stats.dropped_frames, take.dropped_frames);
    // Lost frames inside the take are silence; everything else is aligned.
    let wav = hyperion_testkit::wav::read_file(&take.path).unwrap();
    let mut zeros = 0u64;
    for k in 0..take.frames {
        let t = take.timeline_start + k as i64;
        let v = wav.channels[0][(take.file_offset + k) as usize];
        if v.to_bits() == 0 {
            zeros += 1;
        } else {
            assert_eq!(v.to_bits(), source(t).to_bits());
        }
    }
    let rolled_end = 1_000 + 4096 * 4;
    let lost_head = (take.timeline_start - 1_000) as u64;
    let lost_tail = (rolled_end - (take.timeline_start + take.frames as i64)) as u64;
    assert_eq!(zeros + lost_head + lost_tail, take.dropped_frames);
}

fn note_on(key: u8, velocity: f32) -> EventBody {
    EventBody::NoteOn {
        channel: 0,
        key,
        velocity,
        note_id: -1,
        tuning: 0.0,
    }
}

fn note_off(key: u8) -> EventBody {
    EventBody::NoteOff {
        channel: 0,
        key,
        velocity: 0.0,
        note_id: -1,
    }
}

fn assert_note(
    take: &RecordedMidiTake,
    index: usize,
    tempo: &TempoMap,
    on: i64,
    off: i64,
    key: u8,
) {
    let n = &take.clip.notes[index];
    let start = tempo.samples_to_beats(on) - tempo.samples_to_beats(take.timeline_start);
    let length = tempo.samples_to_beats(off) - tempo.samples_to_beats(on);
    assert_eq!(n.key, key);
    assert!(
        (n.start_beats - start).abs() < 1e-9,
        "note {index}: start {} != {start}",
        n.start_beats
    );
    assert!(
        (n.length_beats - length).abs() < 1e-9,
        "note {index}: length {} != {length}",
        n.length_beats
    );
}

#[test]
fn midi_takes_with_latency_punch_and_hanging_notes() {
    let latency = LatencyModel {
        input: 0,
        output: 300,
        midi_input: 50,
        user_offset: 0,
    };
    let comp = latency.midi_compensation();
    let mut rig = Rig::new(config(), latency, 0);
    rig.handle()
        .arm_midi(MIDI_TRACK, MidiInputFilter::ALL)
        .unwrap();
    rig.cmd(TransportCommand::SetPunch {
        in_beats: 1.0,
        out_beats: 2.0,
    });
    rig.cmd(TransportCommand::SetPunchEnabled(true));
    // Device positions (transport starts at device 0, timeline 0, so timeline = d - comp).
    rig.midi = vec![
        (20_000, note_on(50, 0.5)), // held into the punch window: ignored
        (25_000, note_off(50)),
        (26_000 + comp, note_on(60, 100.0 / 127.0)),
        (30_000 + comp, note_off(60)),
        (40_000 + comp, note_on(62, 1.0)), // hanging at punch-out
        (50_000 + comp, note_on(64, 1.0)), // after punch-out: ignored
        (51_000 + comp, note_off(64)),
    ];
    rig.cmd(TransportCommand::Play);
    rig.run(60_000, 256);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(256);
    let takes = midi_takes(&events);
    assert_eq!(takes.len(), 1, "{events:?}");
    let take = &takes[0];
    assert_eq!(take.track, MIDI_TRACK);
    assert_eq!((take.timeline_start, take.frames), (24_000, 24_000));
    assert_eq!(rig.midi_timeline(26_000 + comp, comp), Some(26_000));
    let tempo = tempo();
    assert!((take.clip.start_beats - 1.0).abs() < 1e-12);
    assert!((take.clip.length_beats - 1.0).abs() < 1e-12);
    assert_eq!(take.clip.notes.len(), 2);
    assert_note(take, 0, &tempo, 26_000, 30_000, 60);
    assert_eq!(take.clip.notes[0].velocity, 100);
    assert_note(take, 1, &tempo, 40_000, 48_000, 62);
    assert!(!take.damaged);
}

/// As in 1.x: recording from beat 8 for one beat, the armed track
/// makes one clip (start 8, length 1) holding note 64 at velocity 100 from 0 for half a beat;
/// a note played at the same time on an unarmed track records nothing.
#[test]
fn only_the_armed_track_records_and_its_clip_holds_the_played_note() {
    const UNARMED: TrackId = TrackId(11);
    let mut rig = Rig::new(config(), LatencyModel::default(), 0);
    let comp = LatencyModel::default().midi_compensation();
    rig.handle()
        .arm_midi(MIDI_TRACK, MidiInputFilter::ALL)
        .unwrap();
    rig.cmd(TransportCommand::LocateBeats(8.0));
    rig.midi = vec![
        (comp, note_on(64, 100.0 / 127.0)),
        (comp, note_on(67, 90.0 / 127.0)),
        (12_000 + comp, note_off(64)),
        (36_000 + comp, note_off(67)),
    ];
    rig.midi_tracks = vec![MIDI_TRACK, UNARMED, MIDI_TRACK, UNARMED];
    rig.cmd(TransportCommand::Play);
    rig.run(24_000, 512);
    rig.cmd(TransportCommand::Stop);
    rig.run(24_000, 512);
    let events = rig.finish(512);
    let takes = midi_takes(&events);
    assert_eq!(takes.len(), 1, "{events:?}");
    let take = &takes[0];
    assert_eq!(take.track, MIDI_TRACK);
    assert!((take.clip.start_beats - 8.0).abs() < 1e-9);
    assert!((take.clip.length_beats - 1.0).abs() < 1e-9);
    assert_eq!(take.clip.notes.len(), 1);
    assert_note(take, 0, &tempo(), 192_000, 204_000, 64);
    assert_eq!(take.clip.notes[0].velocity, 100);
    assert!(takes.iter().all(|t| t.track != UNARMED));
}

#[test]
fn midi_loop_passes_close_notes_at_the_wrap_and_at_stop() {
    let latency = LatencyModel {
        input: 0,
        output: 400,
        midi_input: 0,
        user_offset: 0,
    };
    let comp = latency.midi_compensation();
    let mut rig = Rig::new(config(), latency, 0);
    rig.handle()
        .arm_midi(MIDI_TRACK, MidiInputFilter::ALL)
        .unwrap();
    rig.cmd(TransportCommand::SetLoop {
        start_beats: 1.0,
        end_beats: 2.0,
    });
    rig.cmd(TransportCommand::SetLoopEnabled(true));
    rig.cmd(TransportCommand::LocateBeats(1.0));
    rig.cmd(TransportCommand::Play);
    // Device d plays timeline 24_000 + (d mod 24_000) (loop of 24_000 from device 0).
    rig.midi = vec![
        (2_000 + comp, note_on(60, 1.0)),
        (3_000 + comp, note_off(60)),
        (22_000 + comp, note_on(61, 1.0)), // held across the wrap
        (24_000 + 1_000 + comp, note_off(61)), // off in pass 1: no matching on there
        (24_000 + 5_000 + comp, note_on(62, 1.0)),
        (24_000 + 6_000 + comp, note_off(62)),
        (48_000 + 10_000 + comp, note_on(63, 1.0)), // held at stop
    ];
    rig.run(48_000 + 12_000, 300);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(300);
    let takes = midi_takes(&events);
    let shape: Vec<(u32, i64, u64, usize)> = takes
        .iter()
        .map(|t| (t.pass, t.timeline_start, t.frames, t.clip.notes.len()))
        .collect();
    assert_eq!(
        shape,
        vec![
            (0, 24_000, 24_000, 2),
            (1, 24_000, 24_000, 1),
            (2, 24_000, 12_000, 1)
        ],
        "{events:?}"
    );
    let tempo = tempo();
    assert_note(&takes[0], 0, &tempo, 26_000, 27_000, 60);
    assert_note(&takes[0], 1, &tempo, 46_000, 48_000, 61);
    assert_note(&takes[1], 0, &tempo, 29_000, 30_000, 62);
    assert_note(&takes[2], 0, &tempo, 34_000, 36_000, 63);
    assert!(!rig.rt.is_capturing());
}

fn pressure(value: u8) -> EventBody {
    EventBody::ChannelPressure {
        channel: 0,
        value: hyperion_core::event::scale::up7(value),
    }
}

#[test]
fn midi_takes_keep_the_expression_played_on_held_notes() {
    let latency = LatencyModel {
        input: 0,
        output: 300,
        midi_input: 50,
        user_offset: 0,
    };
    let comp = latency.midi_compensation();
    let mut rig = Rig::new(config(), latency, 0);
    rig.handle()
        .arm_midi(MIDI_TRACK, MidiInputFilter::ALL)
        .unwrap();
    rig.midi = vec![
        // Before the note: where its pressure starts.
        (1_000 + comp, pressure(64)),
        (26_000 + comp, note_on(60, 1.0)),
        // Too small a move to keep.
        (28_000 + comp, pressure(65)),
        (32_000 + comp, pressure(127)),
        (38_000 + comp, note_off(60)),
        // A plain note afterwards, pressure back at rest before it... but the channel still
        // says 127, so it starts from there.
        (40_000 + comp, note_on(62, 1.0)),
        (44_000 + comp, note_off(62)),
    ];
    rig.cmd(TransportCommand::Play);
    rig.run(48_000, 256);
    rig.cmd(TransportCommand::Stop);
    let events = rig.finish(256);
    let takes = midi_takes(&events);
    assert_eq!(takes.len(), 1, "{events:?}");
    let clip = &takes[0].clip;
    assert!(!takes[0].damaged);
    assert_eq!(takes[0].dropped_events, 0);
    assert_eq!(clip.notes.len(), 2);
    assert!(clip.notes.iter().all(|n| n.expressive));
    assert_eq!(clip.expressions.len(), 2);
    let first = &clip.expressions[0];
    assert_eq!((first.note, first.curve_target), (0, 1));
    assert!(first.curves_enabled);
    assert_eq!(first.points.len(), 2, "{:?}", first.points);
    assert!(first.points.iter().all(|p| p.target == 1));
    assert!(first.points[0].time.abs() < 1e-9);
    assert!(first.points[0].value.abs() < 0.02);
    // 32_000 is halfway through the note (26_000..38_000).
    assert!((first.points[1].time - 0.5).abs() < 1e-6);
    assert!((first.points[1].value - 1.0).abs() < 1e-6);
    let second = &clip.expressions[1];
    assert_eq!(second.note, 1);
    assert_eq!(second.points.len(), 1);
    assert!((second.points[0].value - 1.0).abs() < 1e-6);
}

/// With punch on, the pass plays on outside the punch range but only the range is
/// written (a reversed range is swapped).
#[test]
fn punch_writes_only_the_range_while_the_pass_plays_on() {
    let dir = TempDir::new("punchonly");
    let mut rig = Rig::new(config(), LatencyModel::new(0, 0), 0);
    rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
    rig.cmd(TransportCommand::SetPunch {
        in_beats: 3.0,
        out_beats: 2.0,
    });
    rig.cmd(TransportCommand::SetPunchEnabled(true));
    rig.cmd(TransportCommand::LocateBeats(1.0));
    rig.cmd(TransportCommand::Play);
    rig.run(24_000 * 4, 512);
    rig.cmd(TransportCommand::Stop);
    // The whole pass rolled, beats 1 to 5, before, inside and after the range.
    let rolled: Vec<i64> = rig.timeline_at.iter().flatten().copied().collect();
    assert_eq!(rolled, (24_000..24_000 * 5).collect::<Vec<_>>());
    let events = rig.finish(512);
    let takes = audio_takes(&events);
    assert_runs(&takes, &[(48_000, 24_000)]);
    assert_aligned(&takes);
}

/// A punch range that crosses the loop end or the loop start is cut at every wrap:
/// each pass writes only the part of the range inside the loop.
#[test]
fn punch_range_across_the_loop_wrap_is_cut_at_every_pass() {
    // (punch in, punch out) in beats, loop 1..2 beats, expected (start, frames) per pass.
    for (case, (punch_in, punch_out, window)) in
        [(1.5, 2.5, (36_000, 12_000)), (0.5, 1.25, (24_000, 6_000))]
            .into_iter()
            .enumerate()
    {
        let dir = TempDir::new(&format!("punchwrap-{case}"));
        let mut rig = Rig::new(config(), LatencyModel::new(256, 256), 512);
        rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
        rig.cmd(TransportCommand::SetLoop {
            start_beats: 1.0,
            end_beats: 2.0,
        });
        rig.cmd(TransportCommand::SetLoopEnabled(true));
        rig.cmd(TransportCommand::SetPunch {
            in_beats: punch_in,
            out_beats: punch_out,
        });
        rig.cmd(TransportCommand::SetPunchEnabled(true));
        rig.cmd(TransportCommand::LocateBeats(1.0));
        rig.cmd(TransportCommand::Play);
        rig.run(24_000 * 3, 500);
        rig.cmd(TransportCommand::Stop);
        // Three whole passes played.
        let rolled = rig.timeline_at.iter().flatten().count();
        assert_eq!(rolled, 24_000 * 3, "case {case}");
        let events = rig.finish(500);
        let takes = audio_takes(&events);
        assert_runs(&takes, &[window; 3]);
        assert_eq!(rig.expected_runs(512), vec![window; 3], "case {case}");
        let passes: Vec<u32> = takes.iter().map(|t| t.pass).collect();
        assert_eq!(passes, vec![0, 1, 2], "case {case}");
        assert_aligned(&takes);
    }
}

/// Record with pre-roll starts playback that many beats before the playhead and the
/// take starts at the playhead, with and without a count-in (the count-in plays first, from
/// the pre-roll start, the playhead standing still).
#[test]
fn pre_roll_starts_playback_early_and_the_take_at_the_playhead_with_and_without_count_in() {
    // (count-in beats, count-in frames at 120 bpm)
    for (count_in, count_in_frames) in [(0.0, 0usize), (4.0, 96_000)] {
        let dir = TempDir::new(&format!("prerollcount-{count_in_frames}"));
        let mut rig = Rig::new(config(), LatencyModel::new(300, 700), 1000);
        rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
        rig.cmd(TransportCommand::SetCountIn(count_in));
        rig.cmd(TransportCommand::SetPreRoll(2.0));
        rig.cmd(TransportCommand::Locate(60_000));
        rig.cmd(TransportCommand::Play);
        rig.run(count_in_frames as i64 + 60_000, 512);
        rig.cmd(TransportCommand::Stop);
        // Nothing rolls during the count-in; then playback starts two beats early.
        let first = rig.timeline_at.iter().position(Option::is_some).unwrap();
        assert_eq!(first, count_in_frames, "count-in {count_in}");
        assert_eq!(rig.timeline_at[first], Some(12_000), "count-in {count_in}");
        assert!(!rig.recording_at[first], "the pre-roll is not recorded");
        let events = rig.finish(512);
        let takes = audio_takes(&events);
        assert_runs(&takes, &[(60_000, 12_000)]);
        assert_eq!(rig.expected_runs(1000), vec![(60_000, 12_000)]);
        assert_aligned(&takes);
    }
}

/// Pause ends the take as Stop does and keeps the playhead, also with return-to-start
/// on; Play continues from there with a new take; a Stop then returns to the first start.
#[test]
fn pause_ends_the_take_and_play_continues_from_the_playhead() {
    let dir = TempDir::new("pause");
    let mut rig = Rig::new(config(), LatencyModel::new(0, 0), 0);
    rig.arm_audio(&dir.0, InputChannels::Stereo(1, 2));
    rig.cmd(TransportCommand::SetReturnToStart(true));
    rig.cmd(TransportCommand::Locate(24_000));
    rig.cmd(TransportCommand::Play);
    rig.run(30_000, 512);
    rig.cmd(TransportCommand::Pause);
    assert_eq!(rig.transport.position(), 54_000);
    rig.run(4_096, 512);
    let paused_at = rig.timeline_at.len() - 4_096;
    assert!(rig.timeline_at[paused_at..].iter().all(Option::is_none));
    assert_eq!(rig.transport.position(), 54_000);
    rig.cmd(TransportCommand::Play);
    rig.run(10_000, 512);
    rig.cmd(TransportCommand::Stop);
    assert_eq!(
        rig.transport.position(),
        24_000,
        "return-to-start: the first start"
    );
    let rolled: Vec<i64> = rig.timeline_at.iter().flatten().copied().collect();
    assert_eq!(rolled, (24_000..64_000).collect::<Vec<_>>());
    let events = rig.finish(512);
    let takes = audio_takes(&events);
    assert_runs(&takes, &[(24_000, 30_000), (54_000, 10_000)]);
    assert_aligned(&takes);
}

/// MPE takes. `at` is the timeline sample a message was played at.
#[allow(clippy::float_cmp, reason = "the recorder writes one of three ranges")]
mod mpe {
    use super::*;
    use hyperion_core::EventBuffer;
    use hyperion_core::event::scale;
    use hyperion_engine::midi_clip::{
        DEFAULT_PITCH_RANGE_SEMITONES, MidiClipDesc, MidiClipPlayer, compile,
    };
    use hyperion_midi::mpe::{ExpressionTake, expression_of};

    fn on(channel: u8, key: u8) -> EventBody {
        EventBody::NoteOn {
            channel,
            key,
            velocity: 0.8,
            note_id: -1,
            tuning: 0.0,
        }
    }

    fn off(channel: u8, key: u8) -> EventBody {
        EventBody::NoteOff {
            channel,
            key,
            velocity: 0.0,
            note_id: -1,
        }
    }

    /// A bend of `semitones` from a controller whose full wheel is `range`.
    fn bend(channel: u8, semitones: f64, range: f64) -> EventBody {
        let v = (8192.0 + semitones / range * 8192.0).round();
        EventBody::PitchBend {
            channel,
            value: scale::up14(v.clamp(0.0, 16_383.0) as u16),
        }
    }

    fn cc(channel: u8, controller: u8, value: u8) -> EventBody {
        EventBody::ControlChange {
            channel,
            controller,
            value: scale::up7(value),
        }
    }

    fn press(channel: u8, value: u8) -> EventBody {
        EventBody::ChannelPressure {
            channel,
            value: scale::up7(value),
        }
    }

    /// RPN 0: the bend range of `channel`.
    fn range(channel: u8, semitones: u8) -> [EventBody; 3] {
        [
            cc(channel, 101, 0),
            cc(channel, 100, 0),
            cc(channel, 6, semitones),
        ]
    }

    /// Records `events` from timeline 0 to `end` in periods of `block` frames.
    fn record(events: &[(i64, EventBody)], end: i64, block: u32) -> RecordedMidiTake {
        record_after(&[], events, end, block)
    }

    /// [`record`] with `before` (event port, message) sent while nothing is armed.
    fn record_after(
        before: &[(u16, EventBody)],
        events: &[(i64, EventBody)],
        end: i64,
        block: u32,
    ) -> RecordedMidiTake {
        let mut rig = Rig::new(config(), LatencyModel::default(), 0);
        for &(port, body) in before {
            assert!(rig.rt.push_midi(STREAM_ORIGIN, port, MIDI_TRACK, body));
        }
        rig.handle()
            .arm_midi(MIDI_TRACK, MidiInputFilter::ALL)
            .unwrap();
        rig.midi = events.to_vec();
        rig.cmd(TransportCommand::Play);
        rig.run(end, block);
        rig.cmd(TransportCommand::Stop);
        let events = rig.finish(block);
        let mut takes = midi_takes(&events);
        assert_eq!(takes.len(), 1, "{events:?}");
        let take = takes.remove(0);
        assert!(!take.damaged);
        assert_eq!(take.dropped_events, 0);
        take
    }

    /// Every bend the clip player sends on `channel`, in semitones (its wheel is 48 wide).
    fn played(clip: &MidiClipDesc, channel: u8, end: i64) -> Vec<(i64, f64)> {
        let clips = compile(&tempo(), core::slice::from_ref(clip));
        let mut player = MidiClipPlayer::new();
        let mut out = EventBuffer::with_capacity(4096);
        let mut bends = Vec::new();
        let mut at = 0i64;
        while at < end {
            out.clear();
            player.render(&clips, at, 256, 0, at == 0, &mut out);
            for e in out.as_slice() {
                if let EventBody::PitchBend { channel: c, value } = e.body
                    && c == channel
                {
                    let v = (f64::from(scale::down14(value)) - 8192.0) / 8192.0 * 48.0;
                    bends.push((at + i64::from(e.frame), v));
                }
            }
            at += 256;
        }
        bends
    }

    /// The bend heard at `at`: the last one sent.
    fn heard(bends: &[(i64, f64)], at: i64) -> f64 {
        bends
            .iter()
            .take_while(|b| b.0 <= at)
            .last()
            .map_or(0.0, |b| b.1)
    }

    /// Every bend of `sent` is played within 5 cents, at most two expression steps (1.3 ms)
    /// from where it was played.
    fn assert_plays(clip: &MidiClipDesc, channel: u8, sent: &[(i64, f64)], end: i64) {
        let bends = played(clip, channel, end);
        assert!(!bends.is_empty());
        for &(at, semitones) in sent {
            let off = (at - 64..=at + 64)
                .step_by(8)
                .map(|t| (heard(&bends, t) - semitones).abs())
                .fold(f64::INFINITY, f64::min);
            assert!(off <= 0.05, "{off} semitones off at {at} ({semitones})");
        }
    }

    #[test]
    fn a_slide_of_48_semitones_is_kept_and_plays_back() {
        for block in [64, 512] {
            // An MPE controller that announced nothing in this session: it sends bend,
            // pressure and timbre in front of the note.
            let mut events = vec![
                (4_700, bend(1, 0.0, 48.0)),
                (4_700, press(1, 0)),
                (4_700, cc(1, 74, 64)),
                (4_800, on(1, 48)),
            ];
            let mut sent = vec![(4_800, 0.0)];
            for i in 1..=200i64 {
                let semitones = 47.9 * i as f64 / 200.0;
                let at = 9_600 + i * 240;
                events.push((at, bend(1, semitones, 48.0)));
                sent.push((at, semitones));
            }
            sent.push((90_000, 47.9));
            events.push((96_000, off(1, 48)));
            events.push((96_010, bend(1, 0.0, 48.0)));
            let take = record(&events, 120_000, block);
            assert_eq!(take.clip.notes.len(), 1);
            assert_eq!(take.clip.expressions.len(), 1);
            assert_eq!(take.clip.expressions[0].pitch_range_semitones, 48.0);
            assert_plays(&take.clip, 1, &sent, 96_000);
        }
    }

    #[test]
    fn a_long_moving_note_is_followed_to_its_end() {
        // Eight seconds of a deep vibrato with a breathing pressure: far more than 24 points.
        let end = 400_000i64;
        let mut events = vec![(900, cc(2, 74, 64)), (1_000, on(2, 60))];
        let mut sent = Vec::new();
        for i in 1..=780i64 {
            let at = 1_000 + i * 480;
            let semitones = 1.5 * (i as f64 * 0.12).sin();
            events.push((at, bend(2, semitones, 48.0)));
            events.push((at, press(2, (64.0 + 60.0 * (i as f64 * 0.05).sin()) as u8)));
            sent.push((at, semitones));
        }
        events.push((end - 20_000, off(2, 60)));
        let take = record(&events, end, 256);
        let expression = &take.clip.expressions[0];
        assert_eq!(
            expression.pitch_range_semitones, DEFAULT_PITCH_RANGE_SEMITONES,
            "the bend itself fits the 1.x range"
        );
        for target in [0, 1] {
            let last = expression
                .points
                .iter()
                .rfind(|p| p.target == target)
                .unwrap();
            assert!(last.time > 0.95, "target {target} stops at {}", last.time);
        }
        assert!(expression.points.windows(2).all(|p| p[0].time <= p[1].time));
        assert_plays(&take.clip, 2, &sent, end - 20_000);
    }

    #[test]
    fn a_range_the_controller_announced_is_the_one_its_bends_are_read_over() {
        let mut events = vec![(4_800, on(3, 60))];
        let mut sent = vec![(4_800, 0.0)];
        for i in 1..=100i64 {
            let semitones = 12.0 * i as f64 / 100.0;
            events.push((9_600 + i * 240, bend(3, semitones, 24.0)));
            sent.push((9_600 + i * 240, semitones));
        }
        events.push((48_000, off(3, 60)));
        // Announced when it was plugged in, before any track was armed.
        let own = range(3, 24).map(|body| (0, body));
        let take = record_after(&own, &events, 72_000, 256);
        assert_eq!(take.clip.expressions[0].pitch_range_semitones, 24.0);
        assert_plays(&take.clip, 3, &sent, 48_000);
        // A second controller announces another range on the same channel: this one keeps its own.
        let other = range(3, 2).map(|body| (1, body));
        let both = record_after(&[own, other].concat(), &events, 72_000, 256);
        assert_eq!(both.clip.expressions, take.clip.expressions);
        // Only the other one announced: its range says nothing about this controller.
        let alone = record_after(&other, &events, 72_000, 256);
        let silent = record_after(&[], &events, 72_000, 256);
        assert_eq!(alone.clip.expressions, silent.clip.expressions);
    }

    /// The master channel's bend adds to the member's own.
    #[test]
    fn the_masters_bend_is_part_of_what_a_member_note_played() {
        let events = [
            (900, cc(1, 74, 64)),
            (900, press(1, 10)),
            (950, bend(1, 7.0, 48.0)),
            (1_000, on(1, 60)),
            (24_000, bend(0, 1.5, 2.0)),
            (48_000, off(1, 60)),
        ];
        let take = record(&events, 60_000, 256);
        assert_plays(&take.clip, 1, &[(12_000, 7.0), (40_000, 8.5)], 48_000);
    }

    /// The 1.x recorder on the same messages: its 1/128 filter, then its take.
    fn legacy_points(events: &[(i64, EventBody)]) -> Vec<Vec<(f64, u32, u8)>> {
        let tempo = tempo();
        let mut take = ExpressionTake::new();
        let mut kept = [[f32::NAN; 3]; 16];
        let mut notes = Vec::new();
        for (at, body) in events {
            if let Some((channel, target, value)) = expression_of(body) {
                let last = &mut kept[usize::from(channel)][usize::from(target)];
                if (value - *last).abs() < 1.0 / 128.0 {
                    continue;
                }
                *last = value;
            }
            if let Some(note) = take.process(body, tempo.samples_to_beats(*at)) {
                notes.push(note);
            }
        }
        notes
            .iter()
            .map(|n| {
                n.expression
                    .points()
                    .iter()
                    .map(|p| {
                        let time = (f64::from(p.beat) / n.length_beats).clamp(0.0, 1.0);
                        (time, p.value.to_bits(), p.target)
                    })
                    .collect()
            })
            .collect()
    }

    fn assert_as_legacy(events: &[(i64, EventBody)], end: i64) {
        let take = record(events, end, 256);
        let expected = legacy_points(events);
        assert_eq!(take.clip.notes.len(), expected.len());
        let expected: Vec<_> = expected.into_iter().filter(|p| !p.is_empty()).collect();
        assert_eq!(take.clip.expressions.len(), expected.len());
        for (got, expected) in take.clip.expressions.iter().zip(expected) {
            assert_eq!(got.pitch_range_semitones, DEFAULT_PITCH_RANGE_SEMITONES);
            let got: Vec<(f64, u32, u8)> = got
                .points
                .iter()
                .map(|p| (p.time, p.value.to_bits(), p.target))
                .collect();
            assert_eq!(got.len(), expected.len());
            for (g, e) in got.iter().zip(&expected) {
                assert!((g.0 - e.0).abs() < 1e-6, "{g:?} {e:?}");
                assert_eq!((g.1, g.2), (e.1, e.2));
            }
        }
    }

    #[test]
    fn a_take_inside_four_semitones_is_saved_as_before() {
        // Two member notes with small, uneven bends (steps around the filter's 1/128).
        let mut events = vec![(900, cc(1, 74, 70)), (1_000, on(1, 60)), (1_200, on(2, 64))];
        for i in 1..=60i64 {
            let v = 0.017 * i as f64 + 0.05 * (i as f64 * 0.7).sin();
            events.push((1_200 + i * 331, bend(1, v, 48.0)));
            events.push((1_210 + i * 331, press(2, (i * 2) as u8)));
        }
        events.push((30_000, off(1, 60)));
        events.push((36_000, off(2, 64)));
        assert_as_legacy(&events, 48_000);
    }

    /// An ordinary keyboard set to channel 5, with aftertouch: its wheel is not an MPE bend.
    #[test]
    fn an_ordinary_keyboard_on_another_channel_records_as_before() {
        let mut events = vec![
            (1_000, on(4, 60)),
            (1_000, on(4, 64)),
            (2_000, press(4, 40)),
        ];
        for i in 1..=12i64 {
            events.push((4_000 + i * 960, bend(4, 48.0 * i as f64 / 12.0, 48.0)));
        }
        events.push((30_000, off(4, 60)));
        events.push((36_000, off(4, 64)));
        assert_as_legacy(&events, 48_000);
    }
}
