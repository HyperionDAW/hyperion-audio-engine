//! The sound cues of the Sounds view (the ones of HyperION 1.x): twenty short
//! synthesized sounds, each a pure function of the time since it started, so a clip of the
//! timeline stores only the cue's number (`soundPreset`, 0..=19) and any renderer draws the same
//! sound again. Numbers 0..=5 are the original catalogue, 6..=13 and 14..=19 were appended;
//! the saved numbers never move.
//!
//! [`sample`] is the one function the preview, the export and the audition use; [`render`] draws
//! a whole cue to two channels at a sample rate.
//!
//! The cues were written from the behaviour of the legacy Hyperion sources.

use std::f64::consts::{PI, TAU};

/// How many cues there are.
pub const COUNT: usize = 20;

/// The names, by number.
const NAMES: [&str; COUNT] = [
    "Whoosh",
    "Impact",
    "Riser",
    "Beep",
    "Click",
    "Shimmer",
    "Reverse Whoosh",
    "Bass Drop",
    "Laser Zap",
    "Notification Duo",
    "Glitch Pulse",
    "Heartbeat",
    "Cymbal Wash",
    "Clock Ticks",
    "Air Sweep",
    "Soft Thump",
    "Metallic Hit",
    "Bubble Pop",
    "Camera Shutter",
    "Rain Bed",
];

/// The lengths in seconds, by number.
const LENGTHS: [f64; COUNT] = [
    1.0, 0.8, 1.5, 0.35, 0.18, 1.2, 1.1, 1.2, 0.55, 0.8, 0.9, 1.1, 1.4, 0.88, 1.4, 0.42, 1.2, 0.24,
    0.28, 5.0,
];

/// Whether `id` is a cue.
#[must_use]
pub fn valid(id: i64) -> bool {
    usize::try_from(id).is_ok_and(|i| i < COUNT)
}

/// The name of cue `id` ("Sound" for a number that is no cue).
#[must_use]
pub fn name(id: usize) -> &'static str {
    NAMES.get(id).copied().unwrap_or("Sound")
}

/// The length of cue `id` in seconds (1 for a number that is no cue).
#[must_use]
pub fn duration(id: usize) -> f64 {
    LENGTHS.get(id).copied().unwrap_or(1.0)
}

/// A hash of the sample at `t` seconds, as a value in -1..=1 (white noise that is the same every
/// time; one value per 48 kHz sample).
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn noise(t: f64) -> f64 {
    // The little added keeps a time that is a whole sample, up to rounding, on that sample.
    let index = (t * 48_000.0 + 1e-4).floor() as i64;
    let mut bits = (index as u32).wrapping_add(0x9e37_79b9);
    bits ^= bits >> 16;
    bits = bits.wrapping_mul(0x7feb_352d);
    bits ^= bits >> 15;
    bits = bits.wrapping_mul(0x846c_a68b);
    bits ^= bits >> 16;
    f64::from(bits & 0xffff) / 32767.5 - 1.0
}

/// `min` of three.
fn min3(a: f64, b: f64, c: f64) -> f64 {
    a.min(b).min(c)
}

/// The value of cue `id` at `elapsed` seconds of its `length` seconds, for `channel` 0 (left) or
/// 1 (right), in -1..=1. Silence outside `0..length` and for a number that is no cue.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::many_single_char_names)]
pub fn sample(id: usize, elapsed: f64, length: f64, channel: usize) -> f32 {
    if id >= COUNT
        || !elapsed.is_finite()
        || !length.is_finite()
        || length <= 0.0
        || elapsed < 0.0
        || elapsed >= length
    {
        return 0.0;
    }
    let phase = elapsed / length;
    let e = elapsed;
    // The first fourteen cues shade their sides one way, the appended six the other.
    let stereo = if channel == 0 { 1.0 } else { -1.0 };
    let side = -stereo;
    let value = match id {
        // A soft, moving sweep.
        0 => {
            let env = (PI * phase).sin().powf(1.4);
            let chirp = TAU * (180.0 * e + 620.0 * e * e / length);
            env * (0.24 * (chirp + stereo * 0.11).sin()
                + 0.12 * (chirp * 0.49).sin()
                + 0.13 * noise(e + stereo * 0.001))
        }
        // Low thump with a brief bright transient.
        1 => {
            0.55 * (-7.0 * e).exp() * (TAU * (95.0 * e - 28.0 * e * e)).sin()
                + 0.2 * (-35.0 * e).exp() * noise(e + stereo * 0.002)
        }
        // Rising pitch and intensity, with a clean end.
        2 => {
            let env = phase * phase * ((length - e) / 0.04).clamp(0.0, 1.0);
            env * (0.32 * (TAU * (130.0 * e + 580.0 * e * e / length) + stereo * 0.08).sin()
                + 0.07 * noise(e + stereo * 0.001))
        }
        3 => 0.38 * (TAU * 880.0 * e).sin() * min3(1.0, e / 0.008, (length - e) / 0.035),
        4 => {
            0.58 * (-75.0 * e).exp()
                * (0.65 * noise(e + stereo * 0.001) + 0.35 * (TAU * 1250.0 * e).sin())
        }
        5 => {
            (-2.8 * e).exp()
                * (0.14 * (TAU * 523.25 * e + stereo * 0.05).sin()
                    + 0.12 * (TAU * 783.99 * e).sin()
                    + 0.09 * (TAU * 1046.5 * e + stereo * 0.1).sin())
                * (e / 0.015).min(1.0)
                * ((length - e) / 0.05).min(1.0)
        }
        // Noise builds towards a cut.
        6 => {
            let env = phase.powf(1.2) * ((length - e) / 0.025).min(1.0);
            env * (0.36 * noise(e + stereo * 0.001)
                + 0.18 * (TAU * (780.0 * e - 240.0 * e * e / length) + stereo * 0.08).sin())
        }
        // Falling sub tone with a short broad attack.
        7 => {
            0.65 * (-2.4 * e).exp() * (TAU * (180.0 * e - 65.0 * e * e / length)).sin()
                + 0.12 * (-32.0 * e).exp() * noise(e + stereo * 0.001)
        }
        // Fast descending electronic chirp.
        8 => {
            0.42 * (-4.5 * e).exp()
                * (TAU * (1400.0 * e - 550.0 * e * e / length)
                    + 0.35 * (TAU * 33.0 * e).sin()
                    + stereo * 0.04)
                    .sin()
                * (e / 0.004).min(1.0)
        }
        // Two clearly spaced notes, each with its own attack and release.
        9 => {
            let note = |start: f64, end: f64, hz: f64| {
                let t = e - start;
                if t < 0.0 || e >= end {
                    0.0
                } else {
                    0.33 * (TAU * hz * t).sin() * min3(1.0, t / 0.008, (end - e) / 0.055)
                }
            };
            note(0.0, 0.25, 659.25) + note(0.32, 0.65, 987.77)
        }
        // Short digital gates make a rhythmic pulse.
        10 => {
            let local = e % 0.11;
            let gate = if local < 0.075 {
                (PI * local / 0.075).sin()
            } else {
                0.0
            };
            gate * (-0.8 * e).exp()
                * (0.21 * (TAU * (240.0 + 80.0 * (e / 0.11).floor()) * e).sin()
                    + 0.2 * noise(e + stereo * 0.001))
        }
        // Paired low beats with a quiet body between them.
        11 => {
            let beat = |at: f64| {
                let t = e - at;
                if t < 0.0 {
                    0.0
                } else {
                    0.52 * (-19.0 * t).exp() * (TAU * (82.0 * t - 12.0 * t * t)).sin()
                }
            };
            beat(0.0) + 0.78 * beat(0.37)
        }
        // Decaying, wideband metallic wash.
        12 => {
            0.32 * (-3.6 * e).exp()
                * (noise(e + stereo * 0.001) - noise(e + stereo * 0.001 + 0.000_11))
                * (e / 0.004).min(1.0)
                * ((length - e) / 0.04).min(1.0)
        }
        // Four separated mechanical ticks.
        13 => {
            let tick = |at: f64| {
                let t = e - at;
                if t < 0.0 {
                    0.0
                } else {
                    (-65.0 * t).exp()
                        * (0.38 * noise(e + stereo * 0.001 - at) + 0.2 * (TAU * 1750.0 * t).sin())
                }
            };
            tick(0.0) + tick(0.22) + tick(0.44) + tick(0.66)
        }
        // Wider and softer than the original whoosh.
        14 => {
            let envelope = (PI * phase).sin().powf(0.8);
            let wobble = (TAU * (48.0 * e + 96.0 * e * e / length) + side * 0.15).sin();
            envelope
                * (0.15 * wobble
                    + 0.23 * noise(e + side * 0.002 + 0.0003)
                    + 0.08 * noise(e + side * 0.001 - 0.0005))
        }
        // A compact low-frequency impact with no bright click.
        15 => {
            0.72 * (-12.0 * e).exp() * (TAU * (105.0 * e - 48.0 * e * e / length)).sin()
                + 0.04 * (-38.0 * e).exp() * noise(e + side * 0.001)
        }
        // Three inharmonic ringing partials and a short strike.
        16 => {
            let ring = (-3.8 * e).exp();
            ring * (0.26 * (TAU * 735.0 * e + side * 0.05).sin()
                + 0.18 * (TAU * 1129.0 * e).sin()
                + 0.13 * (TAU * 1763.0 * e + side * 0.13).sin())
                + 0.16 * (-42.0 * e).exp() * noise(e + side * 0.0009)
        }
        // A small falling, resonant bubble.
        17 => {
            let attack = (e / 0.004).min(1.0);
            0.43 * attack
                * (-14.0 * e).exp()
                * (TAU * (1020.0 * e - 650.0 * e * e / length) + side * 0.04).sin()
        }
        // Two distinct shutter blades with a mechanical tail.
        18 => {
            let click = |at: f64, gain: f64| {
                let t = e - at;
                if t < 0.0 {
                    0.0
                } else {
                    gain * (-90.0 * t).exp()
                        * (0.7 * noise(e + side * 0.001 - at) + 0.3 * (TAU * 1850.0 * t).sin())
                }
            };
            click(0.0, 0.52) + click(0.09, 0.4) + 0.09 * (-22.0 * e).exp() * noise(e + side * 0.002)
        }
        // Stable broadband ambience with an independent stereo texture.
        _ => {
            let edge = min3(1.0, e / 0.08, (length - e) / 0.12);
            let patter = 0.72 + 0.28 * (TAU * (3.7 * e + side * 0.07)).sin();
            0.19 * edge
                * patter
                * (noise(e + side * 0.011) + 0.48 * noise(e + side * 0.013 + 0.000_17))
        }
    };
    value.clamp(-1.0, 1.0) as f32
}

/// Cue `id` drawn whole at `rate` Hz: the left and the right channel (empty for a number that
/// is no cue or a rate that is no use).
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
pub fn render(id: usize, rate: f64) -> [Vec<f32>; 2] {
    if id >= COUNT || !rate.is_finite() || rate < 8_000.0 {
        return [Vec::new(), Vec::new()];
    }
    let length = duration(id);
    let frames = (length * rate).round() as usize;
    let channel = |c: usize| -> Vec<f32> {
        (0..frames)
            .map(|i| sample(id, i as f64 / rate, length, c))
            .collect()
    };
    [channel(0), channel(1)]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]
    use super::*;

    #[test]
    fn there_are_twenty_named_cues_in_the_saved_order() {
        assert_eq!(COUNT, 20);
        assert_eq!(name(0), "Whoosh");
        assert_eq!(name(5), "Shimmer");
        assert_eq!(name(13), "Clock Ticks");
        assert_eq!(name(14), "Air Sweep");
        assert_eq!(name(19), "Rain Bed");
        assert_eq!(name(20), "Sound");
        assert!((duration(2) - 1.5).abs() < 1e-12 && (duration(19) - 5.0).abs() < 1e-12);
        assert!(valid(0) && valid(19) && !valid(20) && !valid(-1));
    }

    #[test]
    fn every_cue_sounds_stays_in_range_and_ends_in_silence() {
        for id in 0..COUNT {
            let length = duration(id);
            let steps = 4_000;
            let mut peak = 0.0f32;
            for i in 0..steps {
                for c in 0..2 {
                    let v = sample(id, length * f64::from(i) / f64::from(steps), length, c);
                    assert!(v.is_finite() && (-1.0..=1.0).contains(&v), "cue {id}: {v}");
                    peak = peak.max(v.abs());
                }
            }
            assert!(peak > 0.05, "cue {id} is too quiet: {peak}");
            assert_eq!(sample(id, -0.01, length, 0), 0.0, "before the start");
            assert_eq!(sample(id, length, length, 0), 0.0, "at the end");
            assert_eq!(sample(id, length + 1.0, length, 1), 0.0, "after the end");
        }
        assert_eq!(sample(20, 0.1, 1.0, 0), 0.0);
        assert_eq!(sample(0, f64::NAN, 1.0, 0), 0.0);
        assert_eq!(sample(0, 0.1, 0.0, 0), 0.0);
    }

    #[test]
    fn a_cue_is_the_same_every_time() {
        for id in 0..COUNT {
            let a = sample(id, 0.0731, duration(id), 0);
            let b = sample(id, 0.0731, duration(id), 0);
            assert_eq!(a.to_bits(), b.to_bits(), "cue {id}");
        }
    }

    #[test]
    fn the_beep_is_an_880_hertz_sine_with_a_short_attack() {
        // 0.1 s into the 0.35 s cue the envelope is 1: 0.38 * sin(2 pi 880 0.1).
        let want = 0.38 * (TAU * 880.0 * 0.1).sin();
        assert!((f64::from(sample(3, 0.1, 0.35, 0)) - want).abs() < 1e-6);
        // 2 ms in, the attack is a quarter of the way.
        let early = 0.38 * (TAU * 880.0 * 0.002).sin() * 0.25;
        assert!((f64::from(sample(3, 0.002, 0.35, 1)) - early).abs() < 1e-6);
    }

    #[test]
    fn the_noisy_cues_differ_between_the_sides_and_the_pure_ones_do_not() {
        let differs = |id: usize| {
            (0..400).any(|i| {
                let t = duration(id) * f64::from(i) / 400.0;
                (sample(id, t, duration(id), 0) - sample(id, t, duration(id), 1)).abs() > 1e-4
            })
        };
        for id in [0, 1, 14, 19] {
            assert!(differs(id), "cue {id} is the same on both sides");
        }
        assert!(!differs(3), "the beep is mono");
        assert!(!differs(9), "the notification duo is mono");
    }

    #[test]
    fn a_cue_is_drawn_whole_at_a_rate() {
        let [left, right] = render(4, 48_000.0);
        assert_eq!(left.len(), 8_640, "0.18 s at 48 kHz");
        assert_eq!(right.len(), left.len());
        assert!(left.iter().any(|v| v.abs() > 0.1));
        let [l, r] = render(19, 44_100.0);
        assert_eq!(l.len(), 220_500);
        assert_eq!(r.len(), 220_500);
        assert!(render(20, 48_000.0)[0].is_empty());
        assert!(render(0, 0.0)[0].is_empty());
        assert!(render(0, f64::NAN)[0].is_empty());
    }
}
