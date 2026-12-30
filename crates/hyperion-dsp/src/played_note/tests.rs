use std::f64::consts::TAU;

use super::*;

const RATE: f64 = 44_100.0;
const HELD: f64 = 2.0;

/// Three seconds of `sound(second)`, the key held for the first [`HELD`].
fn played(rate: f64, sound: impl Fn(f64) -> f64) -> Vec<f32> {
    (0..(3.0 * rate) as usize)
        .map(|i| i as f64 / rate)
        .map(|t| if t < HELD { sound(t) as f32 } else { 0.0 })
        .collect()
}

fn note(sound: impl Fn(f64) -> f64) -> Option<Note> {
    let audio = played(RATE, sound);
    Meter::new(RATE).unwrap().note(&audio, &audio, 60, HELD)
}

/// Middle C with its first partials, 0.1 loud.
fn voice(t: f64) -> f64 {
    let hz = hertz(60);
    (1..=6_u8)
        .map(f64::from)
        .map(|n| 0.1 / n * (TAU * n * hz * t).sin())
        .sum()
}

#[test]
fn a_plain_held_note_is_all_on_its_key() {
    let n = note(voice).unwrap();
    // 0.1 / n for six partials: -21.3 dB.
    assert!((n.loud + 21.3).abs() < 0.2, "{n:?}");
    assert!(n.early > -0.2 && n.rise < 0.02, "{n:?}");
    assert!(n.sway < 0.2 && n.fall.abs() < 0.2, "{n:?}");
    assert!(n.ring < 0.05 && n.strokes == 0, "{n:?}");
    assert!(n.off.abs() < 1.0 && n.glide.abs() < 1.0, "{n:?}");
    assert!(n.noise < 0.01 && n.low < 0.01, "{n:?}");
    // The first partial has 1 / 1.49 of the power, the second and third 0.36 / 1.49.
    assert!((n.octaves[1] - 0.67).abs() < 0.02, "{n:?}");
    assert!((n.octaves[2] - 0.24).abs() < 0.02, "{n:?}");
    assert!((n.octaves.iter().sum::<f32>() - 1.0).abs() < 0.001, "{n:?}");
    // Both channels alike: nothing on the sides.
    assert!(n.width < -60.0, "{n:?}");
}

#[test]
fn a_note_beside_its_key_is_heard_as_such() {
    let sharp = note(|t| voice(t * cents(40.0))).unwrap();
    assert!((sharp.off - 40.0).abs() < 2.0, "{sharp:?}");
    assert!(sharp.noise < 0.02, "still a clean note: {sharp:?}");
    // It starts 60 cents over the key and comes down in a straight line within 0.2 s.
    let bent = note(|t| {
        let way = if t < 0.2 { t - t * t / 0.4 } else { 0.1 };
        voice(t + (cents(60.0) - 1.0) * way)
    })
    .unwrap();
    assert!(bent.off.abs() < 5.0, "{bent:?}");
    assert!(bent.glide > 15.0, "{bent:?}");
}

#[test]
fn a_slow_start_is_not_a_beating_one() {
    let slow = note(|t| voice(t) * (t / 0.8).min(1.0)).unwrap();
    assert!(slow.early < -15.0, "{slow:?}");
    assert!(slow.rise > 0.4, "{slow:?}");
    // Two voices 4 Hz apart: loud and soft twelve times, there from the first moment on.
    let hz = hertz(60);
    let two = note(|t| 0.1 * (TAU * hz * t).sin() + 0.08 * (TAU * (hz + 4.0) * t).sin()).unwrap();
    assert!(two.early > -3.0, "{two:?}");
    assert!(two.sway > 10.0, "{two:?}");
    assert_eq!(two.strokes, 0, "{two:?}");
}

#[test]
fn a_rhythm_of_its_own_is_counted() {
    let gated = note(|t| {
        if (t * 8.0).fract() < 0.5 {
            voice(t)
        } else {
            0.0
        }
    })
    .unwrap();
    assert!(gated.strokes >= 12, "{gated:?}");
    let struck = note(|t| voice(t) * (-3.0 * t).exp()).unwrap();
    assert_eq!(struck.strokes, 0, "{struck:?}");
    // 3 / s are 26 dB a second.
    assert!((struck.fall - 19.5).abs() < 1.0, "{struck:?}");
}

#[test]
fn a_fast_beat_is_no_rhythm() {
    // Three detuned voices of a lead: every notch is left as fast as it was entered.
    let hz = hertz(84);
    let audio = played(RATE, |t| {
        [0.0, 5.3, 9.1]
            .map(|off| (TAU * (hz + off) * t).sin())
            .iter()
            .sum::<f64>()
            * 0.05
    });
    let lead = Meter::new(RATE)
        .unwrap()
        .note(&audio, &audio, 84, HELD)
        .unwrap();
    assert!(lead.sway > 8.0, "{lead:?}");
    assert_eq!(lead.strokes, 0, "{lead:?}");
    // The single pulses of a low E: 24 ms from one to the next.
    let audio = played(RATE, |t| {
        0.4 * (-(t * hertz(28)).fract() * 12.0).exp() * (TAU * 700.0 * t).sin()
    });
    let bass = Meter::new(RATE)
        .unwrap()
        .note(&audio, &audio, 28, HELD)
        .unwrap();
    assert_eq!(bass.strokes, 0, "{bass:?}");
    // Notes that are cut off 25 ms before the next one starts are strokes all the same.
    let short = note(|t| {
        if (t * 8.0).fract() < 0.8 {
            voice(t)
        } else {
            0.0
        }
    })
    .unwrap();
    assert!(short.strokes >= 12, "{short:?}");
}

#[test]
fn what_is_not_on_the_key_is_noise() {
    let mut seed = 1_u32;
    let hiss: Vec<f32> = (0..132_300)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as f32 / 65_536.0 - 0.5
        })
        .collect();
    let mut meter = Meter::new(RATE).unwrap();
    let hiss = meter.note(&hiss, &hiss, 60, HELD).unwrap();
    assert!(hiss.noise > 0.5, "{hiss:?}");
    // A bell whose strongest line rings at 11.44 times the key.
    let hz = hertz(60);
    let bell = note(|t| 0.03 * (TAU * hz * t).sin() + 0.1 * (TAU * 11.44 * hz * t).sin()).unwrap();
    assert!(bell.noise > 0.8, "{bell:?}");
    // The same line at 11 times the key is a bright note.
    let bright = note(|t| 0.03 * (TAU * hz * t).sin() + 0.1 * (TAU * 11.0 * hz * t).sin()).unwrap();
    assert!(bright.noise < 0.01, "{bright:?}");
    // A second voice an octave under the key belongs to it, up to its high partials.
    let organ = note(|t| voice(t) + voice(t / 2.0) + 0.05 * (TAU * 5.5 * hz * t).sin()).unwrap();
    assert!(organ.noise < 0.01, "{organ:?}");
}

#[test]
fn silence_and_broken_audio_have_no_numbers() {
    assert_eq!(note(|_| 0.0), None);
    assert_eq!(note(|t| voice(t) * 0.001), None);
    assert_eq!(note(|t| if t > 1.0 { f64::NAN } else { voice(t) }), None);
    let mut meter = Meter::new(RATE).unwrap();
    assert_eq!(meter.note(&[], &[], 60, HELD), None);
    assert!(Meter::new(0.0).is_none() && Meter::new(f64::NAN).is_none());
}

#[test]
fn a_chord_tells_how_many_keys_a_sound_plays() {
    let keys = [57_u8, 60, 64];
    let chord = |loud: [f64; 3]| {
        let audio = played(RATE, |t| {
            keys.iter()
                .zip(loud)
                .map(|(key, a)| a * voice(t * hertz(*key) / hertz(60)))
                .sum()
        });
        Meter::new(RATE)
            .unwrap()
            .chord(&audio, &audio, &keys, HELD)
            .unwrap()
    };
    assert!(chord([1.0, 1.0, 1.0]) > -3.0);
    assert!(chord([0.0, 0.0, 1.0]) < -40.0);
}

#[test]
fn the_sample_rate_does_not_matter() {
    let slow = |t: f64| voice(t) * (t / 0.3).min(1.0);
    let a = note(slow).unwrap();
    let audio = played(96_000.0, slow);
    let b = Meter::new(96_000.0)
        .unwrap()
        .note(&audio, &audio, 60, HELD)
        .unwrap();
    assert!((a.loud - b.loud).abs() < 0.1, "{a:?} {b:?}");
    assert!((a.early - b.early).abs() < 0.2, "{a:?} {b:?}");
    assert!((a.bright - b.bright).abs() < 0.02, "{a:?} {b:?}");
    assert!((a.noise - b.noise).abs() < 0.01, "{a:?} {b:?}");
}

#[test]
fn a_line_says_what_was_measured() {
    let n = Note {
        loud: -20.04,
        early: -1.5,
        rise: 0.02,
        sway: 1.0,
        fall: 12.5,
        ring: 0.25,
        strokes: 1,
        bright: 1.25,
        noise: 0.08,
        off: -4.0,
        glide: 12.0,
        low: 0.31,
        width: -14.0,
        octaves: [0.01, 0.5, 0.3, 0.1, 0.05, 0.04, 0.0, 0.0, 0.0],
    };
    let line = n.numbers();
    assert_eq!(
        line,
        "-20 -1.5 0.02 1 12.5 0.25 1 1.25 0.08 -4 12 0.31 -14 1 50 30 10 5 4 0 0 0"
    );
    assert_eq!(Note::read(&line), Some(Note { loud: -20.0, ..n }));
    assert_eq!(short(-0.04, 1), "0");
    assert_eq!(short(120.0, 0), "120");
    // What a meter heard comes back within the digits of the line.
    let heard = note(voice).unwrap();
    let read = Note::read(&heard.numbers()).unwrap();
    assert!((read.loud - heard.loud).abs() < 0.051, "{read:?}");
    assert!((read.octaves[1] - heard.octaves[1]).abs() < 0.0051);
    assert_eq!(read.numbers(), heard.numbers());
}

#[test]
fn a_broken_line_is_no_note() {
    let line = note(voice).unwrap().numbers();
    let words: Vec<&str> = line.split(' ').collect();
    assert_eq!(words.len(), 13 + OCTAVES);
    for broken in [
        String::new(),
        "-".to_owned(),
        words[1..].join(" "),
        format!("{line} 3"),
        format!("{line} "),
        format!("NaN {}", words[1..].join(" ")),
        format!("loud {}", words[1..].join(" ")),
    ] {
        assert_eq!(Note::read(&broken), None, "{broken:?}");
    }
}
