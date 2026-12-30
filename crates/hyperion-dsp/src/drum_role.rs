//! Drum role guess for a sample: from its name, else from its sound. The rules are those of
//! HyperION 1.x.
//!
//! A role is one of [`ROLES`]; [`role_label`] is its display name. Used when a sample lands
//! on a drum lane (step sequencer loads, Sample Flip slices). Not for the audio thread: the
//! sound guess allocates.

/// Roles a guess can give.
pub const ROLES: [&str; 11] = [
    "kick",
    "808",
    "snare",
    "clap",
    "rim",
    "closed hat",
    "open hat",
    "shaker",
    "cymbal",
    "tom",
    "perc",
];

/// A role's display label: "808", "Closed Hat", "Open Hat",
/// "Percussion", else the role capitalised; "None" for a role that is not in [`ROLES`].
#[must_use]
pub fn role_label(role: &str) -> String {
    match role {
        "closed hat" => "Closed Hat".to_owned(),
        "open hat" => "Open Hat".to_owned(),
        "perc" => "Percussion".to_owned(),
        r if ROLES.contains(&r) => {
            let mut c = r.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        }
        _ => "None".to_owned(),
    }
}

/// The lower-case words of a name, space padded ("BD_Kick-02" -> " bd kick 02 ").
fn words(text: &str) -> String {
    let name = text
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(text)
        .to_lowercase();
    let spaced: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    format!(
        " {} ",
        spaced.split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

/// `name` without a trailing " / Ch <n>" (MIDI import lane names; not a closed hat).
fn without_channel_suffix(name: &str) -> &str {
    let Some(slash) = name.rfind('/') else {
        return name;
    };
    let tail = name[slash + 1..].trim().to_lowercase();
    match tail.strip_prefix("ch") {
        Some(n) if !n.trim().is_empty() && n.trim().chars().all(|c| c.is_ascii_digit()) => {
            name[..slash].trim_end()
        }
        _ => name,
    }
}

/// The role a lane or file name states, `None` when it states none.
#[must_use]
pub fn role_from_name(name: &str) -> Option<&'static str> {
    let w = words(without_channel_suffix(name));
    let has = |keys: &[&str]| keys.iter().any(|k| w.contains(k));
    if w.trim().is_empty() {
        return None;
    }
    let role = if has(&[
        "open hat",
        "openhat",
        "open hh",
        "hat open",
        "hihat open",
        " oh ",
        " ohh ",
    ]) {
        "open hat"
    } else if has(&["kick", " bd ", "bdrum", "bassdrum", "bass drum"]) {
        "kick"
    } else if has(&["808", " sub ", "subbass", "sub bass"]) {
        "808"
    } else if has(&["snare", " sd ", " snr "]) {
        "snare"
    } else if has(&["clap", " cp ", "snap"]) {
        "clap"
    } else if has(&[" rim", " rs ", "sidestick", "side stick"]) {
        "rim"
    } else if has(&[" hat", "hat ", "hihat", " hh ", " ch ", " chh "]) {
        "closed hat"
    } else if has(&[" tom"]) {
        "tom"
    } else if has(&["shaker", "shake", "tamb", "maraca", "cabasa"]) {
        "shaker"
    } else if has(&["cymbal", "crash", " ride", "splash", "china"]) {
        "cymbal"
    } else if has(&[
        "perc",
        "conga",
        "bongo",
        "cowbell",
        "clave",
        "block",
        "tumba",
        "quinto",
        "timbal",
        "agogo",
        "triangle",
        "industrial",
        " fx ",
        "sfx",
        "impact",
        "riser",
        "sweep",
        "noise",
        "zap",
        "laser",
        "reverse",
        "vox",
        "chant",
    ]) {
        "perc"
    } else {
        return None;
    };
    Some(role)
}

/// What the role guess measures of a hit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Hit {
    energy90_seconds: f64,
    low_fraction: f64,
    strong_attacks: u32,
}

fn analyse_hit(planes: &[&[f32]], rate: f64) -> Option<Hit> {
    let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
    if frames == 0 || planes.is_empty() || rate <= 0.0 {
        return None;
    }
    let mut peak = 0.0_f32;
    let mut energy = 0.0_f64;
    for p in planes {
        for &v in &p[..frames] {
            if !v.is_finite() {
                return None;
            }
            peak = peak.max(v.abs());
            energy += f64::from(v) * f64::from(v);
        }
    }
    // Below -42 dBFS: a weak layer or noise.
    if energy <= 1.0e-16 || peak < 0.007_943_3 {
        return None;
    }
    let alpha = 1.0 - (-std::f64::consts::TAU * 180.0 / rate).exp();
    let mut low = vec![0.0_f64; planes.len()];
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let hop = ((rate * 0.01).round() as usize).max(1);
    let mut envelope = vec![0.0_f64; frames.div_ceil(hop)];
    let (mut accumulated, mut low_energy) = (0.0, 0.0);
    let (mut onset, mut end90) = (frames, frames);
    for i in 0..frames {
        for (ch, p) in planes.iter().enumerate() {
            let v = f64::from(p[i]);
            if v.abs() >= f64::from(peak) * 0.002 {
                onset = onset.min(i);
            }
            low[ch] += alpha * (v - low[ch]);
            low_energy += low[ch] * low[ch];
            accumulated += v * v;
            envelope[i / hop] += v * v;
        }
        if accumulated >= energy * 0.9 && end90 == frames {
            end90 = i;
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let energy90_seconds = end90.saturating_sub(onset) as f64 / rate;
    let mut max_env = 0.0_f64;
    for (frame, e) in envelope.iter_mut().enumerate() {
        let samples = hop.min(frames - frame * hop);
        #[allow(clippy::cast_precision_loss)]
        let n = (samples * planes.len()) as f64;
        *e = (*e / n).sqrt();
        max_env = max_env.max(*e);
    }
    let mut attacks = 0;
    let mut last: Option<usize> = None;
    for frame in 0..envelope.len() {
        let level = envelope[frame];
        let before = if frame > 0 { envelope[frame - 1] } else { 0.0 };
        let valley = envelope[frame.saturating_sub(5)..frame]
            .iter()
            .fold(before, |m, &e| m.min(e));
        let after = envelope.get(frame + 1).copied().unwrap_or(0.0);
        if last.is_none_or(|l| frame - l >= 6)
            && level >= max_env * 0.20
            && level >= valley * 2.8
            && level >= before
            && level >= after
        {
            attacks += 1;
            last = Some(frame);
        }
    }
    Some(Hit {
        energy90_seconds,
        low_fraction: low_energy / energy,
        strong_attacks: attacks.max(1),
    })
}

/// Energy above ~5 kHz as a share of the whole hit.
fn high_fraction(planes: &[&[f32]], rate: f64) -> f64 {
    if rate <= 0.0 {
        return 0.0;
    }
    let alpha = (-std::f64::consts::TAU * 5000.0 / rate).exp();
    let (mut total, mut high) = (0.0, 0.0);
    for p in planes {
        let mut low_passed = 0.0;
        for &v in *p {
            let v = f64::from(v);
            low_passed = v + alpha * (low_passed - v);
            let hp = v - low_passed;
            total += v * v;
            high += hp * hp;
        }
    }
    if total > 1.0e-16 { high / total } else { 0.0 }
}

/// The role the sound suggests; "perc" when nothing stands out.
#[must_use]
pub fn role_from_sound(planes: &[&[f32]], sample_rate: f64) -> &'static str {
    let Some(hit) = analyse_hit(planes, sample_rate) else {
        return "perc";
    };
    let decay = hit.energy90_seconds;
    let high = high_fraction(planes, sample_rate);
    if hit.low_fraction >= 0.45 {
        return if decay >= 0.35 { "808" } else { "kick" };
    }
    if high >= 0.45 && hit.low_fraction < 0.10 {
        return if decay <= 0.12 {
            "closed hat"
        } else if decay >= 1.2 {
            "cymbal"
        } else if decay >= 0.30 {
            "open hat"
        } else {
            "shaker"
        };
    }
    if decay < 0.05 {
        return "rim";
    }
    if hit.low_fraction >= 0.18 && decay >= 0.15 && high < 0.15 {
        return "tom";
    }
    if hit.strong_attacks >= 2 && decay < 0.35 {
        return "clap";
    }
    if high >= 0.08 || hit.low_fraction < 0.18 {
        "snare"
    } else {
        "perc"
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn names_state_their_roles_like_legacy() {
        for (name, role) in [
            ("BD_Kick-02", Some("kick")),
            ("Open Hat 3", Some("open hat")),
            ("HH closed", Some("closed hat")),
            ("Piano / Ch 1", None),
            ("Snr Tight", Some("snare")),
            ("808 Long", Some("808")),
            ("Riser FX", Some("perc")),
            ("Something", None),
        ] {
            assert_eq!(role_from_name(name), role, "{name}");
        }
        assert!(ROLES.contains(&role_from_name("crash 1").unwrap()));
    }

    #[test]
    fn sounds_fall_back_to_a_role() {
        let rate = 48_000.0;
        // A low, decaying sine: a kick.
        let kick: Vec<f32> = (0..9_600)
            .map(|i| {
                #[allow(clippy::cast_precision_loss)]
                let t = i as f64 / rate;
                #[allow(clippy::cast_possible_truncation)]
                let v = (std::f64::consts::TAU * 55.0 * t).sin() * (-t * 20.0).exp();
                v as f32
            })
            .collect();
        assert_eq!(role_from_sound(&[&kick], rate), "kick");
        assert_eq!(role_from_sound(&[&[0.0; 100]], rate), "perc", "silence");
    }

    #[test]
    fn roles_have_their_legacy_labels() {
        assert_eq!(role_label("808"), "808");
        assert_eq!(role_label("perc"), "Percussion");
        assert_eq!(role_label("closed hat"), "Closed Hat");
        assert_eq!(role_label("kick"), "Kick");
        assert_eq!(role_label(""), "None");
    }
}
