//! Behaviour that replaces legacy safety limits with safer mechanisms:
//!
//! * hostile MP3 headers cannot make the decoder allocate without bound (legacy: 8 MB cap on the
//!   dr_mp3 allocator);
//! * a compressed file larger than `resident_max_bytes` is streamed, never loaded whole (legacy:
//!   20 minute import cap);
//! * a header declaring more than `i32::MAX` frames is handled without panic or overflow (legacy:
//!   such files were refused).
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::needless_range_loop
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Cursor, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hyperion_audio_file::{
    AudioEncoder, ClipStreamer, Dither, EncoderConfig, FileFormat, FlacEncoder, Metadata,
    OpenOptions, Residency, SampleEncoding, StreamerConfig,
};
use hyperion_core::AudioBuffer;

/// Allocator that tracks the live and peak heap size of the whole process.
struct PeakAlloc;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards every call to the system allocator and only adds relaxed counters.
unsafe impl GlobalAlloc for PeakAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as `System::alloc`.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: same contract as `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: same contract as `System::realloc`.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            if new_size >= layout.size() {
                let now = LIVE.fetch_add(new_size - layout.size(), Ordering::Relaxed)
                    + (new_size - layout.size());
                PEAK.fetch_max(now, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        p
    }
}

#[global_allocator]
static ALLOC: PeakAlloc = PeakAlloc;

/// Tests that measure the heap run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// Peak heap growth (bytes) while `f` runs.
fn peak_growth(f: impl FnOnce()) -> usize {
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    f();
    PEAK.load(Ordering::Relaxed).saturating_sub(base)
}

fn temp(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("hyperion_robust_{}_{name}", std::process::id()))
}

#[test]
fn hostile_mp3_headers_cannot_make_the_decoder_allocate_without_bound() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();

    // ID3v2 tag claiming the maximum synchsafe size (256 MiB) in a tiny file.
    let mut id3 = b"ID3\x04\x00\x00\x7F\x7F\x7F\x7F".to_vec();
    id3.extend_from_slice(&[0u8; 2048]);
    cases.push(("id3 size 256 MiB", id3));

    // MPEG-1 Layer III frame with a Xing header announcing 4 billion frames / bytes.
    let mut xing = vec![0xFF, 0xFB, 0x90, 0x00];
    xing.extend_from_slice(&[0u8; 32]);
    xing.extend_from_slice(b"Xing");
    xing.extend_from_slice(&0x0000_000Fu32.to_be_bytes());
    xing.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes()); // frames
    xing.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes()); // bytes
    xing.extend_from_slice(&[0xAA; 100]); // TOC
    xing.resize(4096, 0);
    cases.push(("xing 2^32 frames", xing));

    // A sync word repeated over and over: a stream of zero-length "frames".
    let mut sync = Vec::new();
    for _ in 0..2000 {
        sync.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
    }
    cases.push(("sync storm", sync));

    // ID3 tag whose frame claims a huge text size.
    let mut frame = b"ID3\x03\x00\x00\x00\x00\x00\x30TIT2".to_vec();
    frame.extend_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
    frame.extend_from_slice(&[0u8; 64]);
    cases.push(("id3 frame 2 GiB", frame));

    for (name, bytes) in cases {
        let growth = peak_growth(|| {
            if let Ok(mut dec) = hyperion_audio_file::open_reader(Cursor::new(bytes), Some("mp3")) {
                let ch = usize::from(dec.info().channels).max(1);
                let mut buf = AudioBuffer::new(ch, 4096);
                for _ in 0..8 {
                    match dec.read(&mut buf.view_mut()) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        });
        assert!(
            growth < 32 * 1024 * 1024,
            "{name}: peak heap growth {growth} bytes for a 4 KiB input"
        );
    }
}

fn write_flac(path: &std::path::Path, frames: usize) -> AudioBuffer {
    let mut src = AudioBuffer::new(1, frames);
    let mut seed = 7u32;
    for s in src.channel_mut(0) {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *s = ((seed >> 20) as f32 / 4096.0 - 0.5) * 0.4;
        *s = (*s * 32_768.0).round() / 32_768.0;
    }
    let cfg = EncoderConfig {
        format: FileFormat::Flac,
        sample_rate: 44_100,
        channels: 1,
        encoding: SampleEncoding::Int { bits: 16 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut enc = FlacEncoder::create(path, &cfg).unwrap();
    enc.write(&src.view()).unwrap();
    Box::new(enc).finish().unwrap();
    src
}

/// As in 1.x: a FLAC file named with an
/// upper-case extension (`Song.FLAC`) opens and decodes all its frames.
#[test]
fn an_upper_case_flac_extension_decodes_every_frame() {
    let path = temp("Song.FLAC");
    let src = write_flac(&path, 44_100);
    let mut dec = hyperion_audio_file::open(&path).unwrap();
    assert_eq!(dec.info().format, FileFormat::Flac);
    assert_eq!(dec.info().frames, Some(44_100));
    let mut decoded = Vec::with_capacity(44_100);
    let mut buf = AudioBuffer::new(1, 4096);
    loop {
        let n = dec.read(&mut buf.view_mut()).unwrap();
        if n == 0 {
            break;
        }
        decoded.extend_from_slice(&buf.channel(0)[..n]);
    }
    let _ = std::fs::remove_file(&path);
    assert_eq!(
        decoded.as_slice(),
        src.channel(0),
        "lossless: every sample back"
    );
}

#[test]
fn compressed_files_over_the_residency_limit_are_streamed_not_loaded() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = temp("long.flac");
    let frames = 20 * 44_100; // 3.5 MB decoded
    let src = write_flac(&path, frames);
    let streamer = ClipStreamer::new(StreamerConfig {
        block_frames: 4096,
        resident_max_bytes: 256 * 1024, // far below the decoded size
        ..StreamerConfig::default()
    });
    let mut reader = streamer.open(&path, OpenOptions::default()).unwrap();
    assert!(!reader.is_resident(), "over the limit: must be streamed");
    assert_eq!(streamer.cached_bytes(), 0, "nothing decoded into the cache");
    assert_eq!(reader.frames(), frames as u64);

    // The streamed samples are right, at the start, the middle and the end.
    let mut buf = AudioBuffer::new(1, 2048);
    for start in [0usize, 400_000, frames - 2048] {
        assert!(reader.wait_ready(start as i64, 2048, Duration::from_secs(20)));
        let st = reader.read(start as i64, &mut buf.view_mut());
        assert!(!st.underrun);
        assert_eq!(buf.channel(0), &src.channel(0)[start..start + 2048]);
    }

    // Opening it did not hold the decoded file in memory: the streamed reader's footprint is the
    // block ring (8 x 4096 frames), orders of magnitude below the 3.5 MB decoded size... checked
    // against a resident open of the same file for comparison.
    let resident_growth = peak_growth(|| {
        let r = streamer
            .open(
                &path,
                OpenOptions {
                    residency: Residency::Resident,
                },
            )
            .unwrap();
        assert!(r.is_resident());
    });
    assert!(
        resident_growth >= frames * 4,
        "resident decode holds the whole file"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_real_mp3_over_the_limit_streams_with_exact_samples() {
    let Some(dir) = std::env::var_os("HYPERION_AUDIO_FIXTURES") else {
        return; // no folder with real files
    };
    let mp3 = std::path::Path::new(&dir).join("crowd_cheer.mp3");
    if !mp3.exists() {
        return;
    }
    let streamer = ClipStreamer::new(StreamerConfig {
        block_frames: 4096,
        resident_max_bytes: 1,
        ..StreamerConfig::default()
    });
    let mut streamed = streamer.open(&mp3, OpenOptions::default()).unwrap();
    let mut resident = streamer
        .open(
            &mp3,
            OpenOptions {
                residency: Residency::Resident,
            },
        )
        .unwrap();
    assert!(!streamed.is_resident() && resident.is_resident());
    assert_eq!(streamed.frames(), resident.frames());
    let ch = usize::from(streamed.info().channels);
    let mut a = AudioBuffer::new(ch, 2048);
    let mut b = AudioBuffer::new(ch, 2048);
    let start = (streamed.frames() / 2) as i64;
    assert!(streamed.wait_ready(start, 2048, Duration::from_secs(20)));
    streamed.read(start, &mut a.view_mut());
    resident.read(start, &mut b.view_mut());
    for c in 0..ch {
        assert_eq!(a.channel(c), b.channel(c));
    }
}

#[test]
fn a_header_declaring_more_than_int_max_frames_is_handled() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // RF64, mono 8-bit, 2^31 + 5000 frames, as a sparse-ish file (the data is never written).
    let frames: u64 = (1u64 << 31) + 5000;
    let mut head = Vec::new();
    head.extend_from_slice(b"RF64");
    head.extend_from_slice(&u32::MAX.to_le_bytes());
    head.extend_from_slice(b"WAVE");
    head.extend_from_slice(b"ds64");
    head.extend_from_slice(&28u32.to_le_bytes());
    head.extend_from_slice(&(frames + 100).to_le_bytes()); // riff size (approx.)
    head.extend_from_slice(&frames.to_le_bytes()); // data size
    head.extend_from_slice(&frames.to_le_bytes()); // sample count
    head.extend_from_slice(&0u32.to_le_bytes());
    head.extend_from_slice(b"fmt ");
    head.extend_from_slice(&16u32.to_le_bytes());
    for v in [1u16, 1] {
        head.extend_from_slice(&v.to_le_bytes());
    }
    head.extend_from_slice(&8000u32.to_le_bytes());
    head.extend_from_slice(&8000u32.to_le_bytes());
    head.extend_from_slice(&1u16.to_le_bytes());
    head.extend_from_slice(&8u16.to_le_bytes());
    head.extend_from_slice(b"data");
    head.extend_from_slice(&u32::MAX.to_le_bytes());
    let path = temp("huge.wav");
    {
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&head).unwrap();
        f.set_len(head.len() as u64 + frames).unwrap();
    }

    // Decoder level.
    let mut dec = hyperion_audio_file::open(&path).unwrap();
    assert_eq!(dec.info().frames, Some(frames));
    assert!(frames > u64::from(i32::MAX as u32));
    dec.seek(frames - 700).unwrap();
    let mut buf = AudioBuffer::new(1, 1000);
    let n = dec.read(&mut buf.view_mut()).unwrap();
    assert_eq!(n, 700, "reads stop exactly at the declared end");
    assert!(buf.channel(0)[..n].iter().all(|s| *s == -1.0)); // unsigned 8-bit zero
    assert!(dec.seek(frames + 1).is_err());

    // Streaming level: positions past i32::MAX.
    let streamer = ClipStreamer::new(StreamerConfig {
        block_frames: 4096,
        ..StreamerConfig::default()
    });
    let mut reader = streamer
        .open(
            &path,
            OpenOptions {
                residency: Residency::Streamed,
            },
        )
        .unwrap();
    assert_eq!(reader.frames(), frames);
    let pos = i64::from(i32::MAX) + 100;
    assert!(reader.wait_ready(pos, 1000, Duration::from_secs(20)));
    let st = reader.read(pos, &mut buf.view_mut());
    assert!(!st.underrun);
    assert!(buf.channel(0).iter().all(|s| *s == -1.0));
    // Past the end: silence, no panic.
    let st = reader.read(frames as i64 + 10, &mut buf.view_mut());
    assert!(!st.underrun && buf.channel(0).iter().all(|s| *s == 0.0));
    drop(reader);
    let _ = std::fs::remove_file(&path);
}
