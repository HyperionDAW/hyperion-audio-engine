//! The hit check of a drum file: what a hit sounds like, whether it fits its role and how loud
//! its levelled copy should be. It behaves like the check of HyperION 1.x.
//!
//! Not for the audio thread: the analysis allocates.

use crate::meter::{LoudnessMeter, WEIGHTS_STEREO};

/// What the analysis of one hit found.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HitAnalysis {
    /// The absolute sample peak.
    pub peak: f32,
    /// Seconds from the onset until 90 % of the energy has played.
    pub energy90_seconds: f64,
    /// The share of the energy under about 180 Hz.
    pub low_fraction: f64,
    /// Separate strong attacks in the 10 ms envelope (at least one).
    pub strong_attacks: u32,
    /// The share of the energy under about 12 Hz, where nothing is heard: a file that stands
    /// beside zero, or a damaged one.
    pub rumble: f64,
    /// How much of the wave is cut off flat: the share of the samples within 5 % of the top of
    /// their own 20 ms, over the loud part of the hit. A sine has a fifth, a square wave all.
    pub flattened: f64,
    /// False for an empty, non-finite or too weak hit (under -42 dBFS).
    pub valid: bool,
}

/// A role name as the hit check knows it.
#[must_use]
pub fn role_name(role: &str) -> String {
    let role = role.trim().to_lowercase();
    match role.as_str() {
        "hat" | "hh" | "hihat" => "closed hat".to_owned(),
        "bass" | "sub" | "sub bass" => "808".to_owned(),
        "percussion" => "perc".to_owned(),
        "tom" | "middle tom" => "tom mid".to_owned(),
        "crash" => "cymbal".to_owned(),
        _ => role,
    }
}

/// The most a hit may have of its energy under about 12 Hz. Sound one-shots stay under an
/// eighth, deep 808s included; a damaged file has most of it there.
const MOST_RUMBLE: f64 = 0.35;

/// The most of a hit that may be cut off flat. Kicks that are driven on purpose stay under a
/// quarter, a recording clipped through has half of its samples at the top.
const MOST_FLATTENED: f64 = 0.45;

/// Analyses one hit given as planar channels at `rate`.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "frame counts and a 10 ms hop"
)]
pub fn analyse_hit(planes: &[&[f32]], rate: f64) -> HitAnalysis {
    let mut result = HitAnalysis::default();
    let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
    if frames == 0 || rate.is_nan() || rate <= 0.0 {
        return result;
    }
    let mut energy = 0.0_f64;
    for plane in planes {
        for &v in &plane[..frames] {
            if !v.is_finite() {
                return result;
            }
            result.peak = result.peak.max(v.abs());
            energy += f64::from(v) * f64::from(v);
        }
    }
    // Under -42 dBFS: a weak layer or noise.
    if energy <= 1.0e-16 || result.peak < 0.007_943_3 {
        return result;
    }
    let one_pole = |hz: f64| 1.0 - (-std::f64::consts::TAU * hz / rate).exp();
    let (alpha, slowest) = (one_pole(180.0), one_pole(12.0));
    let mut low = vec![0.0_f64; planes.len()];
    let mut under = vec![0.0_f64; planes.len()];
    let hop = ((rate * 0.01).round() as usize).max(1);
    let mut envelope = vec![0.0_f64; frames.div_ceil(hop)];
    let (mut accumulated, mut low_energy, mut under_energy) = (0.0_f64, 0.0_f64, 0.0_f64);
    let (mut onset, mut end90) = (frames, frames);
    let onset_level = f64::from(result.peak) * 0.002;
    for i in 0..frames {
        for (c, plane) in planes.iter().enumerate() {
            let v = f64::from(plane[i]);
            if v.abs() >= onset_level {
                onset = onset.min(i);
            }
            low[c] += alpha * (v - low[c]);
            low_energy += low[c] * low[c];
            under[c] += slowest * (v - under[c]);
            under_energy += under[c] * under[c];
            accumulated += v * v;
            envelope[i / hop] += v * v;
        }
        if accumulated >= energy * 0.9 && end90 == frames {
            end90 = i;
        }
    }
    result.energy90_seconds = end90.saturating_sub(onset) as f64 / rate;
    result.low_fraction = low_energy / energy;
    result.rumble = under_energy / energy;
    result.flattened = flattened(planes, frames, rate, result.peak);
    let mut maximum = 0.0_f64;
    for (frame, e) in envelope.iter_mut().enumerate() {
        let samples = hop.min(frames - frame * hop);
        *e = (*e / (samples * planes.len()) as f64).sqrt();
        maximum = maximum.max(*e);
    }
    let mut last_attack: isize = -6;
    let mut attacks = 0;
    for frame in 0..envelope.len() {
        let level = envelope[frame];
        let before = if frame > 0 { envelope[frame - 1] } else { 0.0 };
        let valley = envelope[frame.saturating_sub(5)..frame]
            .iter()
            .copied()
            .fold(before, f64::min);
        let after = envelope.get(frame + 1).copied().unwrap_or(0.0);
        let frame_i = isize::try_from(frame).unwrap_or(isize::MAX);
        if frame_i - last_attack >= 6
            && level >= maximum * 0.20
            && level >= valley * 2.8
            && level >= before
            && level >= after
        {
            attacks += 1;
            last_attack = frame_i;
        }
    }
    // A fast first transient can come before the first whole envelope frame.
    result.strong_attacks = attacks.max(1);
    result.valid = true;
    result
}

/// The share of the samples of `planes` within 5 % of the top of their own 20 ms, over the
/// blocks at most 12 dB under `peak`; 0 for a hit without one whole block.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "a 20 ms block and sample counts"
)]
fn flattened(planes: &[&[f32]], frames: usize, rate: f64, peak: f32) -> f64 {
    let block = ((rate * 0.02).round() as usize).max(1);
    let (mut at_the_top, mut all) = (0_usize, 0_usize);
    for plane in planes {
        for part in plane[..frames].chunks_exact(block) {
            let top = part.iter().fold(0.0_f32, |top, v| top.max(v.abs()));
            if top >= peak * 0.25 {
                at_the_top += part.iter().filter(|v| v.abs() >= top * 0.95).count();
                all += block;
            }
        }
    }
    if all == 0 {
        0.0
    } else {
        at_the_top as f64 / all as f64
    }
}

/// The peak a role's levelled copy sits at, as a gain.
#[must_use]
pub fn target_hit_peak(role: &str) -> f32 {
    let db = match role {
        "kick" | "808" => -5.0,
        "snare" | "clap" => -7.0,
        "closed hat" | "shaker" => -14.0,
        "open hat" | "ride" | "cymbal" => -12.0,
        "hand drum muted" | "rim" => -13.0,
        _ => -10.0,
    };
    db_to_gain(db)
}

/// Whether `hit` sounds like `role`: valid, at most 18 dB under the
/// role's peak target, neither damaged nor clipped through, and shaped like the role. An 808 is
/// a tone that is often driven flat on purpose, so its wave is not judged.
#[must_use]
pub fn hit_fits_role(hit: &HitAnalysis, role: &str) -> bool {
    if !hit.valid || target_hit_peak(role) / hit.peak > 7.943_3 {
        return false;
    }
    if hit.rumble > MOST_RUMBLE || (role != "808" && hit.flattened > MOST_FLATTENED) {
        return false;
    }
    match role {
        "kick" | "808" => hit.low_fraction >= 0.08,
        "closed hat" => {
            hit.strong_attacks == 1
                && (0.008..=0.40).contains(&hit.energy90_seconds)
                && hit.low_fraction <= 0.20
        }
        "open hat" | "shaker" | "ride" | "cymbal" => {
            hit.energy90_seconds >= 0.008 && hit.low_fraction <= 0.20
        }
        "snare" | "clap" => hit.energy90_seconds >= 0.008 && hit.low_fraction <= 0.75,
        _ => true,
    }
}

/// The body floor of a role: (momentary LUFS, peak ceiling dBFS).
#[must_use]
pub fn hit_floor(role: &str) -> Option<(f32, f32)> {
    match role {
        "snare" | "clap" => Some((-21.0, -3.0)),
        "cymbal" => Some((-24.0, -4.0)),
        "open hat" | "ride" => Some((-26.0, -6.0)),
        _ => None,
    }
}

/// The loudest momentary (400 ms) loudness of a hit played on both sides with half a second
/// of silence after it; `-inf` for silence.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a 100 ms hop in frames"
)]
#[must_use]
pub fn hit_momentary_lufs(planes: &[&[f32]], rate: f64) -> f32 {
    let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
    if frames == 0 || planes.is_empty() || rate.is_nan() || rate <= 0.0 {
        return f32::NEG_INFINITY;
    }
    let padded = frames + (rate * 0.5) as usize;
    let side = |c: usize| {
        let mut out = planes[c.min(planes.len() - 1)][..frames].to_vec();
        out.resize(padded, 0.0);
        out
    };
    let (left, right) = (side(0), side(1));
    let mut meter = LoudnessMeter::new(rate, &WEIGHTS_STEREO);
    let hop = ((rate * 0.1) as usize).max(1);
    let mut loudest = f32::NEG_INFINITY;
    let mut start = 0;
    while start < padded {
        let end = (start + hop).min(padded);
        meter.process_block(&[&left[start..end], &right[start..end]]);
        let m = meter.momentary();
        if m.is_finite() {
            loudest = loudest.max(m);
        }
        start = end;
    }
    loudest
}

/// Linear gain of `db` decibels.
#[must_use]
pub fn db_to_gain(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

/// Decibels of a linear `gain` (`-inf` at or below zero).
#[must_use]
pub fn gain_to_db(gain: f32) -> f32 {
    if gain > 0.0 {
        20.0 * gain.log10()
    } else {
        f32::NEG_INFINITY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test signal synthesis from frame indices"
    )]
    fn decaying(freq: f64, seconds: f64, decay: f64, amp: f32, rate: f64) -> Vec<f32> {
        let n = (rate * seconds) as usize;
        (0..n)
            .map(|i| {
                let t = i as f64 / rate;
                amp * ((std::f64::consts::TAU * freq * t).sin() * (-t / decay).exp()) as f32
            })
            .collect()
    }

    #[test]
    fn a_low_thump_is_a_kick_and_not_a_closed_hat_like_legacy() {
        let rate = 44_100.0;
        let kick = decaying(55.0, 0.5, 0.12, 0.8, rate);
        let hit = analyse_hit(&[&kick], rate);
        assert!(hit.valid);
        assert!(hit.low_fraction > 0.5);
        assert!(hit_fits_role(&hit, "kick"));
        assert!(!hit_fits_role(&hit, "closed hat"));
    }

    #[test]
    fn too_weak_hits_are_refused() {
        let rate = 44_100.0;
        let quiet = decaying(55.0, 0.5, 0.12, 0.005, rate);
        assert!(!analyse_hit(&[&quiet], rate).valid);
        // -30 dBFS is valid but more than 18 dB under a kick's -5 dBFS target.
        let soft = decaying(55.0, 0.5, 0.12, 0.031, rate);
        let hit = analyse_hit(&[&soft], rate);
        assert!(hit.valid);
        assert!(!hit_fits_role(&hit, "kick"));
    }

    /// The legacy check's thump: 75 Hz at -20 dBFS, 70 ms decay, half a second at 48 kHz.
    fn legacy_thump() -> Vec<f32> {
        decaying(75.0, 0.5, 0.07, 0.10, 48_000.0)
    }

    #[test]
    fn a_75_hz_decaying_thump_fits_kick_and_not_shaker() {
        let hit = analyse_hit(&[&legacy_thump()], 48_000.0);
        assert!(hit.valid);
        assert!(hit_fits_role(&hit, "kick"));
        assert!(!hit_fits_role(&hit, "shaker"));
    }

    #[test]
    fn a_hit_40_db_under_the_thump_is_refused_as_a_muted_hand_drum() {
        let weak: Vec<f32> = legacy_thump().iter().map(|v| v * 0.01).collect();
        let hit = analyse_hit(&[&weak], 48_000.0);
        // About -60 dBFS: under the -42 dBFS floor, so not amplified into a kit piece.
        assert!(!hit.valid);
        assert!(!hit_fits_role(&hit, "hand drum muted"));
    }

    /// Every role a drum lane, a kit or a pad asks for.
    const ROLES: [&str; 14] = [
        "kick",
        "808",
        "snare",
        "clap",
        "rim",
        "closed hat",
        "open hat",
        "ride",
        "cymbal",
        "shaker",
        "perc",
        "tom low",
        "hand drum low",
        "fx",
    ];

    /// `wave` driven by `gain` into a ceiling of 0.8.
    fn clipped(wave: &[f32], gain: f32) -> Vec<f32> {
        wave.iter().map(|v| (v * gain).clamp(-0.8, 0.8)).collect()
    }

    #[test]
    fn a_damaged_file_is_a_hit_of_no_role() {
        let rate = 44_100.0;
        // Half a second that stands beside zero, falls silent every eight milliseconds and is
        // loudest at its end, as a broken copy of a side stick does.
        let broken: Vec<f32> = decaying(460.0, 0.5, 0.3, 0.4, rate)
            .iter()
            .enumerate()
            .map(|(i, v)| {
                if i % 353 < 120 {
                    0.0
                } else {
                    v + 0.1 + 0.4 * (f32::from(u16::try_from(i / 100).unwrap()) / 220.0)
                }
            })
            .collect();
        let hit = analyse_hit(&[&broken], rate);
        assert!(hit.valid, "it is loud enough");
        assert!(hit.rumble > 0.4, "{hit:?}");
        for role in ROLES {
            assert!(!hit_fits_role(&hit, role), "{role}: {hit:?}");
        }
        // The same strokes as they should be.
        let sound = analyse_hit(&[&decaying(460.0, 0.5, 0.05, 0.4, rate)], rate);
        assert!(sound.rumble < 0.01, "{sound:?}");
        assert!(hit_fits_role(&sound, "rim"));
        assert!(hit_fits_role(&sound, "perc"));
    }

    #[test]
    fn a_hit_clipped_through_fits_no_role_but_an_808() {
        let rate = 44_100.0;
        let thump = decaying(55.0, 0.6, 0.25, 0.8, rate);
        let square = analyse_hit(&[&clipped(&thump, 12.0)], rate);
        assert!(square.flattened > 0.6, "{square:?}");
        for role in ROLES.iter().filter(|role| **role != "808") {
            assert!(!hit_fits_role(&square, role), "{role}: {square:?}");
        }
        assert!(hit_fits_role(&square, "808"));
        // Driven warm, as many kicks are, it stays a kick.
        let warm: Vec<f32> = thump.iter().map(|v| (v * 1.6).tanh() * 0.8).collect();
        let warm = analyse_hit(&[&warm], rate);
        assert!((0.1..0.35).contains(&warm.flattened), "{warm:?}");
        assert!(hit_fits_role(&warm, "kick"));
    }

    #[test]
    fn a_sine_has_a_fifth_of_its_samples_at_the_top() {
        let rate = 48_000.0;
        let steady = decaying(200.0, 0.5, 1.0e9, 0.5, rate);
        let hit = analyse_hit(&[&steady, &steady], rate);
        assert!((hit.flattened - 0.2022).abs() < 0.01, "{hit:?}");
        // Shorter than one block: nothing to say about its wave.
        let click = analyse_hit(&[&steady[..400]], rate);
        assert!(click.valid);
        assert!(click.flattened.abs() < 1.0e-12);
    }

    #[test]
    fn a_one_sample_tick_is_not_a_closed_hat() {
        let mut tick = vec![0.0_f32; 24_000];
        tick[100] = 0.2;
        let hit = analyse_hit(&[&tick], 48_000.0);
        // Loud enough to be a valid hit, but it has no body to ring out.
        assert!(hit.valid);
        assert!(hit.energy90_seconds < 0.008);
        assert!(!hit_fits_role(&hit, "closed hat"));
    }
}
