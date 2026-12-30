//! Retrospective record on the real-time side: keeping MIDI and audio history neither
//! allocates nor locks, and what was kept comes back intact.

use hyperion_engine::record::retro::{RETRO_PLAYING, RetroAudioRing, RetroMidiRing};
use hyperion_testkit::rt::assert_rt_safe;

#[test]
fn keeping_history_is_real_time_safe() {
    const RATE: f64 = 48_000.0;
    let midi = RetroMidiRing::new();
    let audio = RetroAudioRing::new(2.0, RATE);
    assert!(audio.is_some());
    let left = [0.25f32; 256];
    let right = [-0.25f32; 256];

    // 800 blocks: more than the two second ring holds.
    assert_rt_safe(|| {
        for block in 0..800u32 {
            let note = u8::try_from(block % 128).unwrap_or(0);
            let beat = f64::from(block) * 0.01;
            midi.push(&[0x90, note, 100], beat * 500.0, beat, 120.0, RETRO_PLAYING);
            midi.push(&[0xf8], 0.0, 0.0, 120.0, 0);
            if let Some(audio) = &audio {
                audio.write(&[&left[..], &right[..]], 256, RATE);
            }
            let _ = midi.read(u64::from(block));
        }
    });

    let mut events = Vec::new();
    assert_eq!(midi.collect(0, &mut events), 800);
    assert_eq!(events.len(), 800);
    assert!(
        events
            .iter()
            .all(|e| e.is_note_on() && e.flags == RETRO_PLAYING)
    );
    assert_eq!(events.last().map(|e| e.note()), Some(31));

    let captured = audio.and_then(|ring| ring.capture(0.5)).unwrap_or_default();
    assert_eq!(captured.channels[0].len(), 24_000);
    assert!(captured.channels[0].iter().all(|s| (s - 0.25).abs() < 1e-9));
    assert!(captured.channels[1].iter().all(|s| (s + 0.25).abs() < 1e-9));
}
