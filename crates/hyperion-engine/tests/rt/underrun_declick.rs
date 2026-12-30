//! Shaping a streaming underrun (decay into the gap, fade-in after it) neither allocates nor
//! locks.

use hyperion_core::AudioBuffer;
use hyperion_engine::clip::{ReadStatus, UNDERRUN_FADE_FRAMES, UnderrunDeclick};
use hyperion_testkit::rt::assert_rt_safe;

#[test]
fn declicking_an_underrun_is_real_time_safe() {
    let mut declick = UnderrunDeclick::new();
    let mut block = AudioBuffer::new(2, 256);
    let mut largest_step = 0.0f32;
    // As if the clip was playing at this level before the first read.
    let mut previous = 0.5f32;
    assert_rt_safe(|| {
        // Audio, a gap starting mid-read, a whole missing read, audio again; twice over.
        let script = [None, Some(100), Some(0), None, None, Some(0), None, None];
        let mut position = 0i64;
        for valid in script {
            for ch in 0..2 {
                let data = block.channel_mut(ch);
                data.fill(0.0);
                data[..valid.unwrap_or(256)].fill(0.5);
            }
            let status = ReadStatus {
                valid_frames: valid.unwrap_or(256),
                underrun: valid.is_some(),
            };
            declick.process(position, &mut block.view_mut(), status);
            for s in block.channel(0) {
                largest_step = largest_step.max((s - previous).abs());
                previous = *s;
            }
            position += 256;
        }
    });
    #[allow(clippy::cast_precision_loss, reason = "a small constant")]
    let ramp_step = 0.5 / UNDERRUN_FADE_FRAMES as f32;
    // Into and out of each gap the signal moves at most one ramp step per sample.
    assert!(largest_step <= ramp_step * 1.001, "{largest_step}");
    assert!(previous > 0.49, "{previous}");
}
