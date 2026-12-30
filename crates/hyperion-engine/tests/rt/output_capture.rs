//! Development capture of the device output: the file holds the blocks the engine handed to
//! the device, a running capture is readable before it is finished, and a writer that does not
//! keep up costs counted frames, never a wait. The callback runs under the testkit allocation
//! guard.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView};
use hyperion_engine::output_capture::{self, QUEUE_SECONDS};
use hyperion_engine::{AuditionParams, AuditionSource, Engine, EngineConfig};
use hyperion_testkit::rt::assert_rt_safe;
use hyperion_testkit::timing::assert_eventually;

const RATE: f64 = 48_000.0;

struct TempWav(PathBuf);

impl TempWav {
    fn new(name: &str) -> Self {
        Self(std::env::temp_dir().join(format!(
            "hyperion-output-capture-{}-{name}.wav",
            std::process::id()
        )))
    }

    fn info(&self) -> PathBuf {
        PathBuf::from(format!("{}.info", self.0.display()))
    }
}

impl Drop for TempWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.info());
    }
}

/// Channels of a 32-bit float stereo WAV, from the sizes its header states.
#[allow(clippy::unwrap_used, reason = "test helper")]
fn read_stereo(path: &Path) -> [Vec<f32>; 2] {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], b"RIFF");
    let at = bytes.windows(4).position(|w| w == b"data").unwrap();
    let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
    let data = &bytes[at + 8..at + 8 + len];
    let mut channels = [Vec::new(), Vec::new()];
    for frame in data.chunks_exact(8) {
        channels[0].push(f32::from_le_bytes(frame[..4].try_into().unwrap()));
        channels[1].push(f32::from_le_bytes(frame[4..].try_into().unwrap()));
    }
    channels
}

fn info_value(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        .and_then(|value| value.parse().ok())
}

#[test]
#[allow(
    clippy::float_cmp,
    reason = "constant sources: the captured values are exact"
)]
fn the_file_holds_what_the_device_got() {
    let wav = TempWav::new("device");
    let (rt, mut capture) = output_capture::start(&wav.0, RATE).unwrap();
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 512,
        ..EngineConfig::default()
    });
    assert!(engine.attach_output_capture(Some(rt)).is_none());
    // A preview voice: no session is needed for it to reach the device.
    let source =
        Arc::new(AuditionSource::new(vec![vec![0.5; 96_000], vec![-0.25; 96_000]], RATE).unwrap());
    handle
        .start_audition(source, &AuditionParams::default())
        .unwrap();
    let mut out = AudioBuffer::new(2, 512);
    let mut played = [Vec::new(), Vec::new()];
    for _ in 0..30 {
        assert_rt_safe(|| {
            engine.run_device_block(
                512,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        played[0].extend_from_slice(out.channel(0));
        played[1].extend_from_slice(out.channel(1));
    }
    assert_eq!(played[0][1000], 0.5);
    assert_eq!(played[1][1000], -0.25);

    // While the capture runs the file is already a readable WAV (a killed process leaves the
    // last checkpoint behind): a quarter second is in after 12 000 frames.
    let info = wav.info();
    assert_eventually("a checkpoint of the running capture", || {
        std::fs::read_to_string(&info)
            .ok()
            .and_then(|text| info_value(&text, "frames"))
            .is_some_and(|frames| frames >= 12_000)
    });
    let running = read_stereo(&wav.0);
    assert!(running[0].len() >= 12_000);
    assert_eq!(running[0][..12_000], played[0][..12_000]);

    let status = capture.finish();
    assert_eq!(status.frames, 30 * 512);
    assert_eq!(status.dropped_frames, 0);
    assert!(!status.failed);
    let file = read_stereo(&wav.0);
    assert_eq!(file[0], played[0]);
    assert_eq!(file[1], played[1]);
    let text = std::fs::read_to_string(&info).unwrap();
    assert_eq!(info_value(&text, "sample_rate"), Some(48_000));
    assert_eq!(info_value(&text, "frames"), Some(30 * 512));
    assert_eq!(info_value(&text, "dropped_frames"), Some(0));
}

#[test]
fn a_full_queue_drops_whole_blocks_and_counts_them() {
    let wav = TempWav::new("full");
    // A slow "device" keeps the queue small: 1 kHz, so it holds 1000 frames per second.
    let (mut rt, mut capture) = output_capture::start(&wav.0, 1000.0).unwrap();
    // The writer is gone: nothing empties the queue any more.
    let _ = capture.finish();
    let mut block = AudioBuffer::new(1, 512);
    block.channel_mut(0).fill(0.25);
    let capacity = 1000 * QUEUE_SECONDS;
    let fitting = capacity / 512;
    for _ in 0..fitting + 3 {
        assert_rt_safe(|| rt.push(&block.view(), 512));
    }
    let status = capture.status();
    assert_eq!(status.dropped_frames, 3 * 512);
    assert_eq!(status.frames, 0);
}
