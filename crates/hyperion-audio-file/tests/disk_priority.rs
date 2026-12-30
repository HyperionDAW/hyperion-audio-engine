//! The disk readers must be scheduled above normal threads but never above the device callback:
//! MMCSS "Audio" (disk streaming) versus "Pro Audio" (callbacks and graph workers).
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::print_stderr)]

use hyperion_audio_file::{ClipStreamer, StreamerConfig};
use hyperion_rt::thread::{PromoteOptions, spawn_rt};

#[test]
fn disk_threads_outrank_normal_threads_but_not_the_audio_callback() {
    let streamer = ClipStreamer::new(StreamerConfig::default());
    let want = StreamerConfig::default().threads;
    // The threads register themselves right after they start.
    hyperion_testkit::timing::assert_eventually("disk threads report their scheduling", || {
        streamer.disk_report().threads.len() == want
    });
    let disk = streamer.disk_report();
    eprintln!("disk threads: {disk:?}");

    let callback = spawn_rt("pro-audio-probe", PromoteOptions::default(), |p| {
        p.ok().map(|p| *p.report())
    })
    .unwrap()
    .join()
    .unwrap();
    eprintln!("pro audio callback thread: {callback:?}");
    let (Some(callback), true) = (callback, disk.threads.iter().all(|t| t.mmcss_registered)) else {
        // MMCSS unavailable on this machine (e.g. a service session): the fallback must have
        // lifted the readers anyway.
        assert!(disk.threads.iter().all(|t| t.fallback_applied));
        return;
    };
    let callback_priority = callback.os_priority.unwrap();
    for t in &disk.threads {
        let p = t.os_priority.unwrap();
        assert!(p > 8, "{} runs at normal priority ({p})", t.name);
        assert!(
            p < callback_priority,
            "{} ({p}) must stay below the Pro Audio callback ({callback_priority})",
            t.name
        );
    }
}
