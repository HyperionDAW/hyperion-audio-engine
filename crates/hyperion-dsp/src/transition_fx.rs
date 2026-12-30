//! The sound of the Auto Arrange transition effects (risers, builds, sweeps, reverse cymbals,
//! downlifters, impacts, sub drops): filtered noise and oscillators, seeded so the same clips
//! give the same effects.

use std::f64::consts::TAU;

/// A kind of transition effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FxKind {
    /// Rising pitched noise.
    Riser,
    /// Noise that grows and opens up.
    NoiseBuild,
    /// A short filter sweep upwards.
    Sweep,
    /// A cymbal played backwards: a swell that stops on the beat.
    ReverseCymbal,
    /// Falling pitch and noise after a peak.
    Downlifter,
    /// A low boom with a bright crack.
    Impact,
    /// A sub tone falling away.
    SubDrop,
}

impl FxKind {
    /// The name in clip names ("Auto Arrange Riser 1").
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Riser => "Riser",
            Self::NoiseBuild => "Noise Build",
            Self::Sweep => "Sweep",
            Self::ReverseCymbal => "Reverse Cymbal",
            Self::Downlifter => "Downlifter",
            Self::Impact => "Impact",
            Self::SubDrop => "Sub Drop",
        }
    }

    /// Whether the effect starts loud and dies away (it fades out at its end; the others
    /// fade in at their start).
    #[must_use]
    pub fn falls(self) -> bool {
        matches!(self, Self::Downlifter | Self::Impact | Self::SubDrop)
    }

    /// Whether it is a hit on a section's first beat.
    #[must_use]
    pub fn hits(self) -> bool {
        matches!(self, Self::Impact | Self::SubDrop)
    }

    /// The peak its sound is rendered at ([`render`]), before the transition's own level:
    /// the old Auto Arrange's (behaviour reference only) -4.5 dBFS for hits, -7 dBFS for
    /// builds and -10 dBFS for the quiet layers and falls, so an arranged song keeps room
    /// for them (they used to peak at -0.9 dBFS and pushed the song over full scale).
    #[must_use]
    pub fn peak(self) -> f32 {
        let db: f32 = match self {
            Self::Impact | Self::SubDrop => -4.5,
            Self::Riser | Self::NoiseBuild | Self::Sweep => -7.0,
            Self::ReverseCymbal | Self::Downlifter => -10.0,
        };
        10.0_f32.powf(db / 20.0)
    }
}

/// A small deterministic random source.
#[derive(Clone, Debug)]
pub struct Dice(u64);

impl Dice {
    /// A source from `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    /// The next number, 0..1.
    pub fn unit(&mut self) -> f64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce5_e9b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        #[allow(clippy::cast_precision_loss, reason = "53 bits of a random number")]
        let unit = (z >> 11) as f64 / (1_u64 << 53) as f64;
        unit
    }

    /// One of `choices` by weight (the first when all weigh nothing).
    pub fn pick<T: Copy>(&mut self, choices: &[(T, u32)]) -> T {
        let total: u32 = choices.iter().map(|c| c.1).sum();
        if total == 0 {
            return choices[0].0;
        }
        let mut at = self.unit() * f64::from(total);
        for &(choice, weight) in choices {
            at -= f64::from(weight);
            if at < 0.0 {
                return choice;
            }
        }
        choices[choices.len() - 1].0
    }
}

/// A two-pole state-variable filter (low, band and high outputs).
#[derive(Clone, Copy, Debug, Default)]
struct Svf {
    low: f64,
    band: f64,
}

impl Svf {
    /// Runs one sample at `hz` with damping `q` (0.1 sharp .. 1.4 soft): (low, band, high).
    fn run(&mut self, x: f64, hz: f64, q: f64, rate: f64) -> (f64, f64, f64) {
        let f = (2.0 * (std::f64::consts::PI * hz.min(rate * 0.2) / rate).sin()).min(1.2);
        let high = x - self.low - q * self.band;
        self.band += f * high;
        self.low += f * self.band;
        (self.low, self.band, high)
    }
}

/// The sound of `kind`, `seconds` long at `rate`: two channels peaking at [`FxKind::peak`].
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "sample counts"
)]
pub fn render(kind: FxKind, seconds: f64, rate: f64, seed: u64) -> [Vec<f32>; 2] {
    let rate = rate.max(8000.0);
    let n = (seconds.max(0.01) * rate) as usize;
    let mut out = [vec![0.0_f32; n], vec![0.0_f32; n]];
    for (side, channel) in out.iter_mut().enumerate() {
        let mut dice = Dice::new(seed.wrapping_add(side as u64 * 7919));
        let mut filter = Svf::default();
        let mut phase = 0.0_f64;
        let mut sub = 0.0_f64;
        for (i, sample) in channel.iter_mut().enumerate() {
            let t = i as f64 / n as f64; // 0..1 along the effect
            let secs = i as f64 / rate;
            let noise = dice.unit() * 2.0 - 1.0;
            let value = match kind {
                FxKind::Riser => {
                    let hz = 300.0 * 24.0_f64.powf(t);
                    let (_, band, _) = filter.run(noise, hz, 0.25, rate);
                    phase += TAU * (110.0 * 8.0_f64.powf(t)) / rate;
                    let tone = (phase.sin() + 0.5 * (2.0 * phase).sin()) * 0.25;
                    (band * 1.6 + tone) * t.powf(1.6)
                }
                FxKind::NoiseBuild => {
                    let hz = 200.0 * 50.0_f64.powf(t);
                    let (_, _, high) = filter.run(noise, hz, 0.9, rate);
                    high * t.powf(2.2)
                }
                FxKind::Sweep => {
                    let hz = 400.0 * 20.0_f64.powf(t);
                    let (_, band, _) = filter.run(noise, hz, 0.3, rate);
                    band * 1.4 * (TAU * 0.5 * t).sin().max(0.0).sqrt()
                }
                FxKind::ReverseCymbal => {
                    let (_, _, high) = filter.run(noise, 5000.0, 0.7, rate);
                    high * (6.0 * (t - 1.0)).exp()
                }
                FxKind::Downlifter => {
                    let hz = 6000.0 * (1.0 / 30.0_f64).powf(t);
                    let (_, band, _) = filter.run(noise, hz, 0.35, rate);
                    phase += TAU * (440.0 * 0.125_f64.powf(t)) / rate;
                    (band * 1.4 + 0.3 * phase.sin()) * (1.0 - t).powf(1.4)
                }
                FxKind::Impact => {
                    sub += TAU * (40.0 + 80.0 * (-secs * 18.0).exp()) / rate;
                    let boom = sub.sin() * (-secs * 2.2).exp();
                    let (_, _, crack) = filter.run(noise, 2500.0, 0.8, rate);
                    let tail = filter_tail(noise, secs);
                    0.9 * boom + 0.6 * crack * (-secs * 25.0).exp() + tail
                }
                FxKind::SubDrop => {
                    sub += TAU * (30.0 + 60.0 * (-secs * 2.5).exp()) / rate;
                    sub.sin() * (-secs * 1.6).exp()
                }
            };
            *sample = value as f32;
        }
    }
    normalise(&mut out, kind.peak());
    // A few milliseconds of fade at the ends keep the edges from clicking.
    let edge = ((rate * 0.003) as usize).min(n / 2);
    for channel in &mut out {
        for i in 0..edge {
            let g = i as f32 / edge as f32;
            if !kind.falls() {
                channel[i] *= g;
            }
            channel[n - 1 - i] *= g;
        }
    }
    out
}

/// A soft noisy tail under an impact.
fn filter_tail(noise: f64, secs: f64) -> f64 {
    0.12 * noise * (-secs * 1.8).exp()
}

fn normalise(out: &mut [Vec<f32>; 2], peak: f32) {
    let top = out
        .iter()
        .flat_map(|c| c.iter())
        .fold(0.0_f32, |m, s| m.max(s.abs()));
    if top > 1.0e-9 {
        let g = peak / top;
        for c in out.iter_mut() {
            for s in c.iter_mut() {
                *s *= g;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_effect_sounds_and_rises_or_falls_as_named() {
        let level = |c: &[f32]| {
            (c.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / c.len() as f64).sqrt()
        };
        for kind in [
            FxKind::Riser,
            FxKind::NoiseBuild,
            FxKind::Sweep,
            FxKind::ReverseCymbal,
            FxKind::Downlifter,
            FxKind::Impact,
            FxKind::SubDrop,
        ] {
            let [l, r] = render(kind, 2.0, 48_000.0, 5);
            assert_eq!(l.len(), 96_000);
            assert_eq!(r.len(), l.len());
            let peak = l.iter().chain(&r).fold(0.0_f32, |m, s| m.max(s.abs()));
            // At its kind's peak (the edge fades may take a little off one that peaks at an end).
            assert!(
                peak > 0.5 * kind.peak() && peak <= kind.peak() + 1.0e-6,
                "{kind:?} {peak}"
            );
            let quarter = l.len() / 4;
            let (first, last) = (level(&l[..quarter]), level(&l[l.len() - quarter..]));
            if kind.falls() {
                assert!(first > last, "{kind:?}");
            } else if kind != FxKind::Sweep {
                assert!(last > first, "{kind:?}");
            }
            // The channels differ (a stereo spread), apart from the pure tones.
            if kind != FxKind::SubDrop {
                assert_ne!(l, r, "{kind:?}");
            }
        }
        assert_eq!(FxKind::NoiseBuild.name(), "Noise Build");
    }
}
