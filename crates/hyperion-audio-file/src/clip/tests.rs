#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp
)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hyperion_core::AudioBuffer;

use super::*;
use crate::{
    AudioEncoder, Dither, EncoderConfig, FileFormat, Metadata, SampleEncoding, WavEncoder,
};

pub(super) struct TempWav {
    pub path: PathBuf,
    pub signal: AudioBuffer,
}

impl Drop for TempWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Writes a 24-bit stereo WAV with a position-dependent signal (exactly representable).
pub(super) fn temp_wav(name: &str, frames: usize) -> TempWav {
    let path =
        std::env::temp_dir().join(format!("hyperion_clip_{}_{name}.wav", std::process::id()));
    let mut signal = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, s) in signal.channel_mut(ch).iter_mut().enumerate() {
            *s = ((i * 31 + ch * 7) % 8192) as f32 / 8192.0 - 0.5;
        }
    }
    let cfg = EncoderConfig {
        format: FileFormat::Wav,
        sample_rate: 48_000,
        channels: 2,
        encoding: SampleEncoding::Int { bits: 24 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut enc = WavEncoder::create(&path, &cfg).unwrap();
    enc.write(&signal.view()).unwrap();
    Box::new(enc).finish().unwrap();
    TempWav { path, signal }
}

fn small_cfg() -> StreamerConfig {
    StreamerConfig {
        block_frames: 1024,
        blocks_per_clip: 8,
        resident_max_bytes: 0,
        threads: 2,
        poll_interval: Duration::from_millis(1),
        ..StreamerConfig::default()
    }
}

/// How long tests wait for the disk thread. The deadline is wall-clock time; under Miri the
/// interpreted loader thread is orders of magnitude slower, so a native-sized bound fails
/// without anything being stuck.
const LOAD_TIMEOUT: Duration = Duration::from_secs(if cfg!(miri) { 3_600 } else { 10 });

/// Reads until the data is loaded (test helper; real engines never wait).
pub(super) fn read_blocking(r: &mut ClipReader, pos: i64, buf: &mut AudioBuffer) {
    let deadline = Instant::now() + LOAD_TIMEOUT;
    loop {
        let st = r.read(pos, &mut buf.view_mut());
        if !st.underrun {
            return;
        }
        assert!(Instant::now() < deadline, "block at {pos} never loaded");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn resident_reads_edges_and_channel_mapping() {
    let wav = temp_wav("resident", 5000);
    let streamer = ClipStreamer::new(StreamerConfig::default());
    let mut r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    assert!(r.is_resident());
    assert_eq!(r.frames(), 5000);

    // 3 output channels: the third must be silent; the window straddles both ends.
    let mut buf = AudioBuffer::new(3, 6000);
    buf.view_mut().fill(9.0);
    let st = r.read(-100, &mut buf.view_mut());
    assert_eq!(
        st,
        ReadStatus {
            valid_frames: 6000,
            underrun: false
        }
    );
    assert!(buf.channel(0)[..100].iter().all(|s| *s == 0.0));
    assert_eq!(&buf.channel(0)[100..5100], wav.signal.channel(0));
    assert_eq!(&buf.channel(1)[100..5100], wav.signal.channel(1));
    assert!(buf.channel(0)[5100..].iter().all(|s| *s == 0.0));
    assert!(buf.channel(2).iter().all(|s| *s == 0.0));
    assert_eq!(r.missed_reads(), 0);
}

#[test]
fn resident_decode_is_cached_and_shared() {
    let wav = temp_wav("cache", 2000);
    let streamer = ClipStreamer::new(StreamerConfig::default());
    let a = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    let bytes = streamer.cached_bytes();
    assert_eq!(bytes, 2000 * 2 * 4);
    let b = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    assert_eq!(
        streamer.cached_bytes(),
        bytes,
        "second open reuses the decode"
    );
    drop((a, b));
}

#[test]
fn an_uncached_open_reads_the_same_audio_and_leaves_the_cache_alone() {
    let wav = temp_wav("uncached", 2000);
    let streamer = ClipStreamer::new(StreamerConfig::default());
    let read = |mut reader: ClipReader| {
        let mut buf = AudioBuffer::new(2, 2000);
        let status = reader.read(0, &mut buf.view_mut());
        assert!(status.valid_frames == 2000 && !status.underrun);
        buf
    };
    let fresh = read(streamer.open_uncached(&wav.path).unwrap());
    assert_eq!(streamer.cached_bytes(), 0, "nothing is kept");
    assert_eq!(fresh.channel(0), wav.signal.channel(0));
    assert_eq!(fresh.channel(1), wav.signal.channel(1));
    // A decode the cache has already is shared, not made again.
    let cached = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    let shared = streamer.open_uncached(&wav.path).unwrap();
    assert!(Arc::ptr_eq(
        &cached.resident().unwrap(),
        &shared.resident().unwrap()
    ));
    assert_eq!(streamer.cached_bytes(), 2000 * 2 * 4);
}

#[test]
fn cache_evicts_unused_entries_over_budget() {
    let w1 = temp_wav("evict1", 4000);
    let w2 = temp_wav("evict2", 4000);
    let streamer = ClipStreamer::new(StreamerConfig {
        cache_budget_bytes: 4000 * 2 * 4 + 100,
        ..StreamerConfig::default()
    });
    drop(streamer.open(&w1.path, OpenOptions::default()).unwrap());
    drop(streamer.open(&w2.path, OpenOptions::default()).unwrap());
    assert_eq!(streamer.cached_bytes(), 4000 * 2 * 4);
}

#[test]
fn streamed_sequential_read_is_bit_exact() {
    let wav = temp_wav("seq", 50_000);
    let streamer = ClipStreamer::new(small_cfg());
    let mut r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    assert!(!r.is_resident());
    assert_eq!(r.frames(), 50_000);
    let mut buf = AudioBuffer::new(2, 480);
    let mut pos = 0usize;
    while pos < 50_000 {
        read_blocking(&mut r, pos as i64, &mut buf);
        let n = 480.min(50_000 - pos);
        for ch in 0..2 {
            assert_eq!(
                &buf.channel(ch)[..n],
                &wav.signal.channel(ch)[pos..pos + n],
                "pos {pos}"
            );
        }
        pos += 480;
    }
    assert_eq!(r.decode_errors(), 0);
}

#[test]
fn streamed_random_jumps_are_exact_and_underruns_are_counted() {
    let wav = temp_wav("jump", 80_000);
    let streamer = ClipStreamer::new(small_cfg());
    let mut r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    let mut buf = AudioBuffer::new(2, 512);
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    for _ in 0..60 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let pos = ((seed >> 33) % 79_000) as usize;
        let before = r.missed_reads();
        read_blocking(&mut r, pos as i64, &mut buf);
        assert!(r.missed_reads() >= before);
        for ch in 0..2 {
            assert_eq!(buf.channel(ch), &wav.signal.channel(ch)[pos..pos + 512]);
        }
    }
    // A cold jump must have underrun at least once and been counted.
    assert!(r.missed_reads() > 0);
}

#[test]
fn streamed_silence_outside_file_and_partial_status() {
    let wav = temp_wav("edges", 3000);
    let streamer = ClipStreamer::new(small_cfg());
    let mut r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    let mut buf = AudioBuffer::new(2, 4096);
    read_blocking(&mut r, -500, &mut buf);
    assert!(buf.channel(0)[..500].iter().all(|s| *s == 0.0));
    assert_eq!(&buf.channel(0)[500..3500], wav.signal.channel(0));
    assert!(buf.channel(1)[3500..].iter().all(|s| *s == 0.0));

    // Immediately after a far jump the first call cannot have data: silence + valid_frames 0.
    let st = r.read(2000, &mut buf.view_mut());
    if st.underrun {
        assert!(st.valid_frames < 4096);
        assert!(
            buf.channel(0)[st.valid_frames..st.valid_frames + 1]
                .iter()
                .all(|s| *s == 0.0)
        );
    }
}

#[test]
fn hint_prefetches_before_the_first_read() {
    let wav = temp_wav("hint", 40_000);
    let streamer = ClipStreamer::new(small_cfg());
    let mut r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    r.hint(30_000, 1.0, None);
    hyperion_testkit::timing::assert_eventually("hinted block loaded", || {
        r.range_loaded(30_100, 256)
    });
    let mut buf = AudioBuffer::new(2, 256);
    let st = r.read(30_100, &mut buf.view_mut());
    assert!(!st.underrun, "hinted position should already be loaded");
    assert_eq!(buf.channel(0), &wav.signal.channel(0)[30_100..30_356]);
}

#[test]
fn loop_region_blocks_are_loaded_ahead_of_the_wrap() {
    let wav = temp_wav("loop", 40_000);
    let streamer = ClipStreamer::new(small_cfg());
    let mut r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    let region = LoopRegion {
        start: 1000,
        end: 6000,
    };
    r.hint(5000, 1.0, Some(region));
    hyperion_testkit::timing::assert_eventually("loop start block loaded", || {
        r.range_loaded(1000, 256)
    });
    let mut buf = AudioBuffer::new(2, 256);
    // Reading at the loop start, which is far from the playhead block, must not underrun.
    let st = r.read(1000, &mut buf.view_mut());
    assert!(!st.underrun, "loop start should be prefetched");
    assert_eq!(buf.channel(1), &wav.signal.channel(1)[1000..1256]);
}

#[test]
fn unknown_length_decoders_are_counted_and_streamed() {
    struct NoLen(Box<dyn AudioDecoder>, AudioFileInfo);
    impl AudioDecoder for NoLen {
        fn info(&self) -> &AudioFileInfo {
            &self.1
        }
        fn seek(&mut self, frame: u64) -> Result<(), AudioFileError> {
            self.0.seek(frame)
        }
        fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError> {
            self.0.read(out)
        }
    }
    let wav = temp_wav("nolen", 10_000);
    let inner = crate::open(&wav.path).unwrap();
    let mut info = inner.info().clone();
    info.frames = None;
    let streamer = ClipStreamer::new(small_cfg());
    let mut r = streamer
        .open_decoder(Box::new(NoLen(inner, info)), OpenOptions::default())
        .unwrap();
    assert_eq!(r.frames(), 10_000);
    let mut buf = AudioBuffer::new(2, 100);
    read_blocking(&mut r, 9_950, &mut buf);
    assert_eq!(&buf.channel(0)[..50], &wav.signal.channel(0)[9_950..]);
    assert!(buf.channel(0)[50..].iter().all(|s| *s == 0.0));
}

/// The file of `wav`, opened a second time.
fn reopened(streamer: &ClipStreamer, wav: &TempWav, failures: &Arc<AtomicU64>) -> ClipReader {
    let info = streamer
        .open(&wav.path, OpenOptions::default())
        .unwrap()
        .info()
        .clone();
    streamer.reopen(&wav.path, info, Arc::clone(failures))
}

#[test]
fn a_reopened_clip_plays_the_same_audio_from_where_it_is_asked() {
    let wav = temp_wav("reopen", 60_000);
    let streamer = ClipStreamer::new(small_cfg());
    let failures = Arc::new(AtomicU64::new(0));
    let mut r = reopened(&streamer, &wav, &failures);
    assert_eq!(r.frames(), 60_000);
    assert!(!r.is_resident());
    r.hint(40_000, 1.0, None);
    hyperion_testkit::timing::assert_eventually("the hint alone loads", || {
        r.range_loaded(40_000, 1_024)
    });
    let mut buf = AudioBuffer::new(2, 3_000);
    for pos in [40_000usize, 0, 57_500] {
        read_blocking(&mut r, pos as i64, &mut buf);
        let n = 3_000.min(60_000 - pos);
        for ch in 0..2 {
            assert_eq!(&buf.channel(ch)[..n], &wav.signal.channel(ch)[pos..pos + n]);
            assert!(buf.channel(ch)[n..].iter().all(|s| *s == 0.0));
        }
    }
    assert_eq!(failures.load(Ordering::Relaxed), 0);
    assert_eq!(r.decode_errors(), 0);
}

#[test]
fn a_reopened_clip_nothing_asks_for_loads_its_start_after_a_while() {
    let wav = temp_wav("reopen_idle", 20_000);
    let streamer = ClipStreamer::new(small_cfg());
    let failures = Arc::new(AtomicU64::new(0));
    let r = reopened(&streamer, &wav, &failures);
    hyperion_testkit::timing::assert_eventually("the start is loaded unasked", || {
        r.range_loaded(0, 4_096)
    });
    assert_eq!(failures.load(Ordering::Relaxed), 0);
}

#[test]
fn a_reopened_clip_without_its_file_is_silent_and_counted_once() {
    let wav = temp_wav("reopen_gone", 20_000);
    let streamer = ClipStreamer::new(small_cfg());
    let failures = Arc::new(AtomicU64::new(0));
    let info = streamer
        .open(&wav.path, OpenOptions::default())
        .unwrap()
        .info()
        .clone();
    let mut other = info.clone();
    other.channels = 1;
    // The file is gone, or it is another one by now (two channels, not one).
    let gone = wav.path.with_extension("gone.wav");
    for (n, (path, info)) in [(&gone, info), (&wav.path, other)].into_iter().enumerate() {
        let mut r = streamer.reopen(path, info, Arc::clone(&failures));
        assert_eq!(failures.load(Ordering::Relaxed), n as u64);
        let mut buf = AudioBuffer::new(2, 5_000);
        buf.view_mut().fill(1.0);
        read_blocking(&mut r, 1_000, &mut buf);
        assert!((0..2).all(|ch| buf.channel(ch).iter().all(|s| *s == 0.0)));
        assert_eq!(failures.load(Ordering::Relaxed), n as u64 + 1);
    }
}

#[test]
fn dropping_readers_releases_streams() {
    let wav = temp_wav("drop", 10_000);
    let streamer = ClipStreamer::new(small_cfg());
    for _ in 0..10 {
        let mut r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
        let mut buf = AudioBuffer::new(2, 64);
        r.read(0, &mut buf.view_mut());
    }
    // Workers drop closed streams on their next pass.
    hyperion_testkit::timing::assert_eventually("streams released", || {
        streamer.pool.live_streams() == 0
    });
}

#[test]
fn wait_ready_blocks_until_loaded_and_times_out_cleanly() {
    let wav = temp_wav("wait", 60_000);
    let streamer = ClipStreamer::new(small_cfg());
    let mut r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    assert!(r.wait_ready(40_000, 3_000, LOAD_TIMEOUT));
    let mut buf = AudioBuffer::new(2, 3_000);
    let st = r.read(40_000, &mut buf.view_mut());
    assert!(
        !st.underrun,
        "wait_ready returned true, so the range must be readable"
    );
    assert_eq!(buf.channel(0), &wav.signal.channel(0)[40_000..43_000]);
    // Entirely outside the file counts as loaded; negative starts only wait for the real part.
    assert!(r.wait_ready(70_000, 100, Duration::from_millis(1)));
    assert!(r.wait_ready(-500, 600, LOAD_TIMEOUT));
    // Resident clips are always ready.
    let mut res = streamer
        .open_decoder(
            crate::open(&wav.path).unwrap(),
            OpenOptions {
                residency: Residency::Resident,
            },
        )
        .unwrap();
    assert!(res.wait_ready(0, 1_000_000, Duration::ZERO));
}

#[test]
fn cache_key_detects_a_file_changed_during_decode() {
    let wav = temp_wav("identity", 500);
    let key = CacheKey::of(&wav.path).unwrap();
    assert!(key.still_matches());
    // Rewritten with a different size: the identity no longer matches.
    let mut bytes = std::fs::read(&wav.path).unwrap();
    bytes.extend_from_slice(&[0u8; 16]);
    std::fs::write(&wav.path, bytes).unwrap();
    assert!(!key.still_matches());
    // A removed file does not match either.
    std::fs::remove_file(&wav.path).unwrap();
    assert!(!key.still_matches());
}

#[test]
fn wait_started_returns_once_every_disk_thread_runs() {
    let streamer = ClipStreamer::new(StreamerConfig {
        threads: 3,
        ..small_cfg()
    });
    assert!(streamer.wait_started(LOAD_TIMEOUT));
    let r = streamer.disk_report();
    assert_eq!(r.threads_requested, 3);
    assert_eq!(r.threads.len(), 3);
    assert!(r.spawn_errors.is_empty());
    // Started already: returns at once, even with a zero timeout.
    assert!(streamer.wait_started(Duration::ZERO));
    let mut names: Vec<_> = r.threads.iter().map(|t| t.name.clone()).collect();
    names.sort();
    assert_eq!(
        names,
        ["hyperion-disk-0", "hyperion-disk-1", "hyperion-disk-2"]
    );
}

#[test]
fn is_ready_probes_without_counting_a_miss() {
    let wav = temp_wav("isready", 40_000);
    let streamer = ClipStreamer::new(small_cfg());
    let r = streamer.open(&wav.path, OpenOptions::default()).unwrap();
    // Outside the file and empty ranges are ready.
    assert!(r.is_ready(40_000, 256));
    assert!(r.is_ready(-1000, 500));
    assert!(r.is_ready(100, 0));
    // The probe moves the playhead, so the disk threads load the range.
    hyperion_testkit::timing::assert_eventually("probed range loaded", || r.is_ready(30_100, 256));
    assert!(r.range_loaded(30_100, 256));
    assert_eq!(r.missed_reads(), 0);
    let mut r = r;
    let mut buf = AudioBuffer::new(2, 256);
    assert!(!r.read(30_100, &mut buf.view_mut()).underrun);
    assert_eq!(buf.channel(0), &wav.signal.channel(0)[30_100..30_356]);
}

/// A header that claims more audio than any memory holds: the clip is what really decodes.
#[test]
fn a_length_no_memory_can_hold_does_not_stop_the_decode() {
    struct Claims(AudioFileInfo, usize);
    impl AudioDecoder for Claims {
        fn info(&self) -> &AudioFileInfo {
            &self.0
        }
        fn read(
            &mut self,
            out: &mut hyperion_core::AudioViewMut<'_>,
        ) -> Result<usize, AudioFileError> {
            let n = self.1.min(out.frames());
            for ch in 0..out.num_channels() {
                out.channel_mut(ch)[..n].fill(0.25);
            }
            self.1 -= n;
            Ok(n)
        }
        fn seek(&mut self, _: u64) -> Result<(), AudioFileError> {
            Ok(())
        }
    }
    for frames in [1 << 40, u64::MAX / 8, u64::MAX] {
        let info = AudioFileInfo {
            format: FileFormat::Wav,
            sample_rate: 48_000,
            channels: 2,
            frames: Some(frames),
            encoding: SampleEncoding::Float { bits: 32 },
            metadata: Metadata::default(),
        };
        let audio = ResidentAudio::decode(Box::new(Claims(info, 40_000))).unwrap();
        assert_eq!(audio.frames(), 40_000);
        assert_eq!(audio.info().frames, Some(40_000));
        assert!(audio.channel(1).iter().all(|x| *x == 0.25));
    }
}

/// Planes that do not match the description (fewer channels, unequal lengths) play, with silence
/// where there is no audio.
#[test]
fn uneven_planes_play_as_silence_past_their_end() {
    let wav = temp_wav("uneven", 100);
    let info = crate::open(&wav.path).unwrap().info().clone();
    let one = ResidentAudio::from_planes(info.clone(), vec![vec![0.5; 100]]);
    assert_eq!(one.info().channels, 1);
    let uneven = ResidentAudio::from_planes(info.clone(), vec![vec![0.5; 40], vec![0.25; 100]]);
    assert_eq!(uneven.frames(), 100);
    let none = ResidentAudio::from_planes(info, Vec::new());
    assert_eq!(none.frames(), 0);
    let mut buf = AudioBuffer::new(2, 64);
    for (audio, second) in [(one, None), (uneven, Some(0.25)), (none, None)] {
        let first = if audio.frames() == 0 { 0.0 } else { 0.5 };
        let mut reader = ClipReader::from_resident(Arc::new(audio));
        reader.read(20, &mut buf.view_mut());
        assert_eq!(buf.channel(0)[10], first);
        if let Some(second) = second {
            assert_eq!(buf.channel(0)[30], 0.0);
            assert_eq!(buf.channel(1)[63], second);
        }
    }
}

#[test]
fn from_resident_plays_an_edited_copy_and_shares_the_buffer() {
    let wav = temp_wav("fromres", 5000);
    let streamer = ClipStreamer::new(small_cfg());
    let original = streamer
        .open(
            &wav.path,
            OpenOptions {
                residency: Residency::Resident,
            },
        )
        .unwrap();
    let shared = original.resident().expect("resident clip");
    assert!(Arc::ptr_eq(&shared, &original.resident().unwrap()));
    let streamed = streamer
        .open(
            &wav.path,
            OpenOptions {
                residency: Residency::Streamed,
            },
        )
        .unwrap();
    assert!(streamed.resident().is_none());

    // Edit a copy (reverse polarity) and play it through a new reader.
    let planes: Vec<Vec<f32>> = (0..shared.info().channels as usize)
        .map(|ch| shared.channel(ch).iter().map(|x| -x).collect())
        .collect();
    let edited = Arc::new(ResidentAudio::from_planes(shared.info().clone(), planes));
    let mut reader = ClipReader::from_resident(Arc::clone(&edited));
    assert!(reader.is_resident());
    assert!(reader.is_ready(0, 1 << 20));
    assert_eq!(reader.frames(), 5000);
    let mut buf = AudioBuffer::new(2, 256);
    assert!(!reader.read(1000, &mut buf.view_mut()).underrun);
    let expect: Vec<f32> = wav.signal.channel(1)[1000..1256]
        .iter()
        .map(|x| -x)
        .collect();
    assert_eq!(buf.channel(1), &expect[..]);
    // The original clip still plays the unedited buffer.
    let mut orig = original;
    orig.read(1000, &mut buf.view_mut());
    assert_eq!(buf.channel(1), &wav.signal.channel(1)[1000..1256]);
}

/// The 1.x sample-cache check: a file rewritten in place
/// with the same size and a later modification time is decoded again for a new open, and a clip
/// opened before keeps the audio it had.
#[test]
fn a_same_size_rewrite_is_decoded_again_and_older_clips_keep_their_audio() {
    let wav = temp_wav("same_size_rewrite", 500);
    let streamer = ClipStreamer::new(StreamerConfig::default());
    let before = streamer
        .open(&wav.path, OpenOptions::default())
        .unwrap()
        .resident()
        .unwrap();
    let old_size = std::fs::metadata(&wav.path).unwrap().len();
    let old_time = std::fs::metadata(&wav.path).unwrap().modified().unwrap();

    // The same length and format, another signal, written over the file.
    let mut signal = wav.signal.clone();
    for s in signal.channel_mut(0).iter_mut() {
        *s = -*s;
    }
    let cfg = EncoderConfig {
        format: FileFormat::Wav,
        sample_rate: 48_000,
        channels: 2,
        encoding: SampleEncoding::Int { bits: 24 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut enc = WavEncoder::create(&wav.path, &cfg).unwrap();
    enc.write(&signal.view()).unwrap();
    Box::new(enc).finish().unwrap();
    let file = std::fs::File::options()
        .write(true)
        .open(&wav.path)
        .unwrap();
    file.set_modified(old_time + Duration::from_secs(2))
        .unwrap();
    drop(file);
    assert_eq!(std::fs::metadata(&wav.path).unwrap().len(), old_size);

    let after = streamer
        .open(&wav.path, OpenOptions::default())
        .unwrap()
        .resident()
        .unwrap();
    assert!(!Arc::ptr_eq(&before, &after), "decoded again");
    let i = 10;
    assert_eq!(&after.planes[0][..], signal.channel(0), "the new audio");
    assert_eq!(
        &before.planes[0][..],
        wav.signal.channel(0),
        "the old clip's audio"
    );
    assert!(
        (after.planes[0][i] + before.planes[0][i]).abs() < 1e-6 && before.planes[0][i].abs() > 0.1
    );
}
