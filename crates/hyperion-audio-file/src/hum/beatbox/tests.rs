use super::*;

const RATE: f64 = 44_100.0;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0
    }
}

fn add_kick(x: &mut [f32], at: f64, amp: f32, hz: f32) {
    let s = (at * RATE) as usize;
    for i in 0..(0.18 * RATE) as usize {
        let t = i as f32 / RATE as f32;
        if s + i < x.len() {
            x[s + i] += amp * (std::f32::consts::TAU * hz * t).sin() * (-t * 22.0).exp();
        }
    }
}

fn add_snare(x: &mut [f32], at: f64, amp: f32, rng: &mut Rng) {
    let s = (at * RATE) as usize;
    let mut lp = 0.0f32;
    for i in 0..(0.12 * RATE) as usize {
        let t = i as f32 / RATE as f32;
        let n = rng.next();
        let hp = n - lp;
        lp += 0.3 * (n - lp);
        if s + i < x.len() {
            x[s + i] += amp * hp * (-t * 30.0).exp();
        }
    }
}

fn pattern(bpm: f64) -> (Vec<f32>, Vec<(f64, Hit)>) {
    let beat = 60.0 / bpm;
    let mut x = vec![0.0f32; (RATE * (beat * 9.0 + 1.0)) as usize];
    let mut rng = Rng(7);
    let mut truth = Vec::new();
    for b in 0..8 {
        let t = 0.3 + b as f64 * beat;
        if b % 2 == 0 {
            add_kick(&mut x, t, 0.8, 60.0);
            truth.push((t, Hit::Kick));
        } else {
            add_snare(&mut x, t, 0.7, &mut rng);
            truth.push((t, Hit::Snare));
        }
    }
    (x, truth)
}

#[test]
fn kick_and_snare_pattern_is_classified() {
    let (x, truth) = pattern(100.0);
    let a = analyse(&x, RATE, &Options::default(), None);
    assert_eq!(
        a.events.len(),
        truth.len(),
        "{:?}",
        a.events
            .iter()
            .map(|e| (e.seconds, e.hit))
            .collect::<Vec<_>>()
    );
    for (e, (t, h)) in a.events.iter().zip(&truth) {
        assert!((e.seconds - t).abs() < 0.04, "{} vs {t}", e.seconds);
        assert_eq!(e.hit, *h);
        assert!(e.strength > 0.0 && e.strength <= 1.0);
    }
}

/// With [`Ts::Auto`] one kind of noisy sound is the snare, two clearly different kinds are
/// a snare and a hat.
#[test]
fn hats_need_a_second_clearly_different_sound() {
    use Hit::{Hat, Snare};
    assert_eq!(
        noisy_hits(&[3.0, 2.5, 4.0], Ts::Auto),
        [Snare, Snare, Snare]
    );
    assert_eq!(noisy_hits(&[-3.0, -2.0], Ts::Auto), [Snare, Snare]);
    assert_eq!(
        noisy_hits(&[-1.5, 3.0, -0.2, 0.4], Ts::Auto),
        [Snare, Hat, Snare, Hat]
    );
    assert_eq!(noisy_hits(&[-1.5, 3.0], Ts::Snare), [Snare, Snare]);
    assert_eq!(noisy_hits(&[-1.5, 3.0], Ts::Hat), [Hat, Hat]);
}

#[test]
fn snare_becomes_hat_when_asked() {
    let (x, _) = pattern(100.0);
    let a = analyse(
        &x,
        RATE,
        &Options {
            ts: Ts::Hat,
            known_bpm: 0.0,
        },
        None,
    );
    assert!(a.events.iter().any(|e| e.hit == Hit::Hat));
    assert!(a.events.iter().all(|e| e.hit != Hit::Snare));
}

#[test]
fn tempo_is_estimated_or_known() {
    let (x, _) = pattern(100.0);
    let a = analyse(&x, RATE, &Options::default(), None);
    assert!(a.tempo_estimated);
    assert!(
        (a.bpm - 100.0).abs() < 6.0 || (a.bpm - 200.0).abs() < 8.0 || (a.bpm - 50.0).abs() < 4.0,
        "{}",
        a.bpm
    );
    let k = analyse(
        &x,
        RATE,
        &Options {
            ts: Ts::Snare,
            known_bpm: 90.0,
        },
        None,
    );
    assert!(!k.tempo_estimated);
    assert!((k.bpm - 90.0).abs() < 1e-9);
}

#[test]
fn quiet_room_noise_gives_no_hits_and_silence_none() {
    let mut rng = Rng(3);
    let noise: Vec<f32> = (0..44_100 * 3).map(|_| rng.next() * 0.01).collect();
    assert!(
        analyse(&noise, RATE, &Options::default(), None)
            .events
            .len()
            <= 2
    );
    assert!(
        analyse(&vec![0.0; 44_100], RATE, &Options::default(), None)
            .events
            .is_empty()
    );
    assert!(
        analyse(&[0.0; 10], RATE, &Options::default(), None)
            .events
            .is_empty()
    );
}

#[test]
fn cancel_returns_empty() {
    let (x, _) = pattern(100.0);
    let c = AtomicBool::new(true);
    assert!(
        analyse(&x, RATE, &Options::default(), Some(&c))
            .events
            .is_empty()
    );
}

#[test]
fn hit_helpers() {
    assert!(Hit::TomMid.is_tom() && !Hit::Kick.is_tom());
    assert_eq!(Hit::Kick.gm_note(), 36);
    assert_eq!(Hit::Hat.name(), "Hat");
}

// ---- Accuracy on the synthetic beatboxer of `hyperion-testkit` -----------

mod voiced {
    use std::sync::OnceLock;

    use hyperion_testkit::beatbox::{self, RATE as SYNTH_RATE, Room, Synth};

    use super::*;

    /// One analysed take of the legacy matrix.
    struct Case {
        room: Room,
        voice: f64,
        bpm: f64,
        f1: f64,
        accuracy: f64,
        tempo_error: f64,
        toms: usize,
        early_toms: usize,
    }

    fn class_of(hit: Hit) -> u8 {
        match hit {
            Hit::Kick => beatbox::KICK,
            Hit::Snare => beatbox::SNARE,
            h if h.is_tom() => beatbox::TOM,
            _ => 3,
        }
    }

    const ROOMS: [Room; 3] = [Room::Quiet, Room::Noisy, Room::Reverb];

    /// A low, a middle and a high voice at 90, 100 and 120 BPM in each room (legacy matrix), the
    /// tempo estimated. Computed once for the tests below.
    fn matrix() -> &'static [Case] {
        static CASES: OnceLock<Vec<Case>> = OnceLock::new();
        CASES.get_or_init(|| {
            let mut cases = Vec::new();
            for (r, room) in ROOMS.into_iter().enumerate() {
                for voice in [95.0, 140.0, 210.0] {
                    for bpm in [90.0, 100.0, 120.0] {
                        let seed = (voice + bpm) as u64 + 1000 * r as u64;
                        let take = Synth::new(seed).pattern(voice, bpm, room, 0.4, 0.012, 0.0);
                        let a = analyse(&take.audio, SYNTH_RATE, &Options::default(), None);
                        let found: Vec<(f64, u8)> = a
                            .events
                            .iter()
                            .map(|e| (e.seconds, class_of(e.hit)))
                            .collect();
                        let score = beatbox::score(&found, &take.truth, 0.03);
                        let toms = a.events.iter().filter(|e| e.hit.is_tom());
                        cases.push(Case {
                            room,
                            voice,
                            bpm,
                            f1: score.f1,
                            accuracy: score.accuracy,
                            tempo_error: (a.bpm - bpm).abs() / bpm,
                            toms: toms.clone().count(),
                            early_toms: toms.filter(|e| e.seconds < take.fill_start - 0.05).count(),
                        });
                    }
                }
            }
            cases
        })
    }

    #[test]
    fn voiced_syllables_score_f1_and_class_accuracy_in_every_room() {
        // Legacy: onset F1 (30 ms) >= 0.90 and class accuracy >= 0.85, per room, 3 voices x 3 tempos.
        for room in ROOMS {
            let cases: Vec<&Case> = matrix().iter().filter(|c| c.room == room).collect();
            assert_eq!(cases.len(), 9);
            let f1 = cases.iter().map(|c| c.f1).sum::<f64>() / 9.0;
            let accuracy = cases.iter().map(|c| c.accuracy).sum::<f64>() / 9.0;
            let per_take: Vec<(f64, f64, f64, f64)> = cases
                .iter()
                .map(|c| (c.voice, c.bpm, c.f1, c.accuracy))
                .collect();
            assert!(
                f1 >= 0.90 && accuracy >= 0.85,
                "{room:?}: F1 {f1:.3}, accuracy {accuracy:.3}; per take (voice, bpm, f1, accuracy) {per_take:?}"
            );
        }
    }

    #[test]
    fn the_dudut_syllables_become_toms_in_bar_four_only() {
        // Legacy: >= 4 toms and none before the fill, in every one of the 27 takes.
        let bad: Vec<(Room, f64, f64, usize, usize)> = matrix()
            .iter()
            .filter(|c| c.toms < 4 || c.early_toms != 0)
            .map(|c| (c.room, c.voice, c.bpm, c.toms, c.early_toms))
            .collect();
        assert!(
            bad.is_empty(),
            "takes without a clean tom fill (room, voice, bpm, toms, early toms): {bad:?}"
        );
    }

    #[test]
    fn the_tempo_is_estimated_within_three_percent() {
        // Legacy: 90, 100 and 120 BPM, worst relative error <= 3 %, no octave alternatives.
        let worst = matrix()
            .iter()
            .max_by(|a, b| a.tempo_error.total_cmp(&b.tempo_error))
            .map(|c| (c.room, c.voice, c.bpm, c.tempo_error))
            .unwrap();
        assert!(
            worst.3 <= 0.03,
            "worst tempo error (room, voice, bpm, err) {worst:?}"
        );
        // The plain kick/snare pulses too, without the octave alternatives of the loose test.
        for bpm in [90.0, 100.0, 120.0] {
            let (x, _) = pattern(bpm);
            let a = analyse(&x, RATE, &Options::default(), None);
            assert!(
                (a.bpm - bpm).abs() / bpm <= 0.03,
                "{bpm} BPM estimated as {}",
                a.bpm
            );
        }
    }

    #[test]
    fn room_tone_alone_makes_at_most_one_hit() {
        // Legacy: eight seconds of fan (pink noise + 50 Hz hum) and of quiet hush together.
        let mut synth = Synth::new(5);
        let fan = analyse(
            &synth.room_tone(8.0, Room::Noisy),
            SYNTH_RATE,
            &Options::default(),
            None,
        );
        let hush = analyse(
            &synth.room_tone(8.0, Room::Quiet),
            SYNTH_RATE,
            &Options::default(),
            None,
        );
        assert!(
            fan.events.len() + hush.events.len() <= 1,
            "fan {:?}, hush {:?}",
            fan.events.iter().map(|e| e.seconds).collect::<Vec<_>>(),
            hush.events.iter().map(|e| e.seconds).collect::<Vec<_>>()
        );
    }

    #[test]
    fn ts_is_hat_turns_every_ts_into_a_closed_hat() {
        // Legacy: with "ts = hat" at least 5 hats and no snare (the take has 6 "ts").
        let take = Synth::new(5).pattern(140.0, 100.0, Room::Quiet, 0.4, 0.012, 0.0);
        let a = analyse(
            &take.audio,
            SYNTH_RATE,
            &Options {
                ts: Ts::Hat,
                known_bpm: 0.0,
            },
            None,
        );
        let hats = a.events.iter().filter(|e| e.hit == Hit::Hat).count();
        let snares = a.events.iter().filter(|e| e.hit == Hit::Snare).count();
        assert!(hats >= 5 && snares == 0, "{hats} hats, {snares} snares");
    }
}
