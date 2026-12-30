//! Format negotiation for the backends whose drivers describe sample rates and period sizes as
//! ranges (Core Audio, ALSA, PipeWire). Platform independent: it turns the driver's description
//! into the lists a [`crate::DeviceInfo`] offers, and a request into the values to ask the
//! driver for. The backends read the raw values on their platform and call these.

use crate::{AudioIoError, BufferSizes};

/// Rates offered from a continuous driver range (Hz).
pub const STANDARD_RATES: [u32; 11] = [
    8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
];

/// A sample-rate range the driver accepts (`min == max`: one discrete rate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateRange {
    /// Lowest rate (Hz).
    pub min: u32,
    /// Highest rate (Hz).
    pub max: u32,
}

impl RateRange {
    /// One discrete rate.
    pub fn exact(rate: u32) -> Self {
        Self {
            min: rate,
            max: rate,
        }
    }

    /// `true` when `rate` is inside the range.
    pub fn contains(&self, rate: u32) -> bool {
        rate >= self.min && rate <= self.max
    }
}

/// Rates to offer for `ranges`: discrete rates as they are, plus the [`STANDARD_RATES`] inside
/// each continuous range. Sorted, without duplicates; zero rates and inverted ranges are dropped.
pub fn offered_rates(ranges: &[RateRange]) -> Vec<u32> {
    let mut rates: Vec<u32> = Vec::new();
    for range in ranges.iter().filter(|r| r.min > 0 && r.min <= r.max) {
        if range.min == range.max {
            rates.push(range.min);
        } else {
            rates.extend(
                STANDARD_RATES
                    .iter()
                    .copied()
                    .filter(|&r| range.contains(r)),
            );
        }
    }
    rates.sort_unstable();
    rates.dedup();
    rates
}

/// Rate to ask the driver for. A request the driver accepts stands; 0 asks for the current rate
/// when the driver accepts it. Otherwise the offered rate closest to the request (or to the
/// current rate) wins, the higher one on a tie. `None` when the driver offers no rate.
pub fn negotiate_rate(requested: u32, ranges: &[RateRange], current: u32) -> Option<u32> {
    let accepts = |rate: u32| rate > 0 && ranges.iter().any(|r| r.contains(rate));
    let target = if requested > 0 { requested } else { current };
    if accepts(target) {
        return Some(target);
    }
    let offered = offered_rates(ranges);
    let target = if target > 0 { target } else { 48_000 };
    offered
        .iter()
        .copied()
        .min_by_key(|&r| (r.abs_diff(target), core::cmp::Reverse(r)))
}

/// Period sizes of a driver that accepts any size between `min` and `max` frames (Core Audio's
/// buffer-frame-size range, PipeWire's quantum limits). `preferred` is clamped into the range.
/// `None` for an empty or inverted range.
pub fn period_range(min: u32, max: u32, preferred: u32) -> Option<BufferSizes> {
    (min > 0 && min <= max).then(|| BufferSizes::Range {
        min,
        max,
        granularity: 1,
        preferred: preferred.clamp(min, max),
    })
}

/// Period to ask for: `requested` rounded up to the next size `sizes` accepts (the largest one
/// when the request is above all of them); 0 asks for the preferred size (a list's smallest
/// entry when there is no preference). `None` when `sizes` is an empty list.
pub fn negotiate_period(requested: u32, sizes: &BufferSizes) -> Option<u32> {
    match sizes {
        BufferSizes::List(list) => {
            let largest = list.iter().copied().max()?;
            if requested == 0 {
                return list.iter().copied().min();
            }
            Some(
                list.iter()
                    .copied()
                    .filter(|&s| s >= requested)
                    .min()
                    .unwrap_or(largest),
            )
        }
        BufferSizes::Range {
            min,
            max,
            granularity,
            preferred,
        } => {
            let (min, max) = (*min, (*max).max(*min));
            if requested == 0 {
                return Some((*preferred).clamp(min, max));
            }
            let want = requested.clamp(min, max);
            let size = match *granularity {
                0 => want.checked_next_power_of_two().unwrap_or(max),
                1 => want,
                step => {
                    let over = (want - min) % step;
                    if over == 0 {
                        want
                    } else {
                        want.saturating_add(step - over)
                    }
                }
            };
            Some(if size > max {
                largest_in(min, max, *granularity)
            } else {
                size
            })
        }
    }
}

fn largest_in(min: u32, max: u32, granularity: u32) -> u32 {
    match granularity {
        0 => {
            let p = if max.is_power_of_two() {
                max
            } else {
                max.checked_next_power_of_two().map_or(1 << 31, |p| p / 2)
            };
            p.max(min)
        }
        1 => max,
        step => max - (max - min) % step,
    }
}

/// Hardware limits an ALSA PCM reports (`snd_pcm_hw_params_get_*_min/max`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlsaLimits {
    /// Smallest period (frames).
    pub period_min: u32,
    /// Largest period (frames).
    pub period_max: u32,
    /// Fewest periods per buffer.
    pub periods_min: u32,
    /// Most periods per buffer.
    pub periods_max: u32,
    /// Largest ring buffer (frames).
    pub buffer_max: u32,
}

/// Period and ring-buffer layout to request from ALSA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlsaPlan {
    /// Period (frames): the callback size.
    pub period_frames: u32,
    /// Periods in the ring buffer.
    pub periods: u32,
}

impl AlsaPlan {
    /// Ring buffer size (frames).
    pub fn buffer_frames(&self) -> u32 {
        self.period_frames.saturating_mul(self.periods)
    }

    /// Latency to report: playback waits behind the whole ring buffer, capture one period.
    pub fn latency_frames(&self, output: bool) -> u32 {
        if output {
            self.buffer_frames()
        } else {
            self.period_frames
        }
    }
}

/// Lowest-latency layout ALSA can give for a requested period: the period rounded into the
/// device's range (0: 512 frames), then the fewest periods (at least two, so the ring can be
/// refilled while one period plays) whose ring fits the buffer limit. A period too large for
/// the ring at two periods shrinks until it fits. A smallest period of 0 is an open lower
/// bound (`PERIOD_SIZE: (0 ...]`, the PipeWire and PulseAudio plug-ins) and reads as 1.
pub fn alsa_plan(requested_period: u32, limits: &AlsaLimits) -> Result<AlsaPlan, AudioIoError> {
    let invalid = |what: &str| Err(AudioIoError::InvalidConfig(format!("ALSA limits: {what}")));
    let limits = &AlsaLimits {
        period_min: limits.period_min.max(1),
        ..*limits
    };
    if limits.period_min > limits.period_max {
        return invalid("period range");
    }
    let periods_min = limits.periods_min.max(2);
    if periods_min > limits.periods_max {
        return invalid("period count range");
    }
    let wanted = if requested_period == 0 {
        512
    } else {
        requested_period
    };
    let fits = |period: u32| period.saturating_mul(periods_min) <= limits.buffer_max;
    let mut period = wanted.clamp(limits.period_min, limits.period_max);
    if !fits(period) {
        period = (limits.buffer_max / periods_min).min(limits.period_max);
        if period < limits.period_min {
            return invalid("buffer too small for two periods");
        }
    }
    Ok(AlsaPlan {
        period_frames: period,
        periods: periods_min,
    })
}

/// PipeWire's default quantum limits (`default.clock.min-quantum` / `max-quantum`).
pub const PW_QUANTUM_LIMITS: (u32, u32) = (32, 8_192);
/// PipeWire's default quantum (`default.clock.quantum`), used when the request is 0.
pub const PW_DEFAULT_QUANTUM: u32 = 1_024;

/// Quantum to request from PipeWire: the request (0: the default) inside the graph's limits.
pub fn pipewire_quantum(requested: u32, (min, max): (u32, u32)) -> u32 {
    let wanted = if requested == 0 {
        PW_DEFAULT_QUANTUM
    } else {
        requested
    };
    wanted.clamp(min.max(1), max.max(min).max(1))
}

/// `node.latency` property value: `"<frames>/<rate>"`.
pub fn node_latency(frames: u32, rate: u32) -> String {
    format!("{frames}/{rate}")
}

/// Parses a PipeWire fraction (`node.latency`, `clock.quantum` reports): `"256/48000"`.
pub fn parse_fraction(text: &str) -> Option<(u32, u32)> {
    let (num, den) = text.trim().split_once('/')?;
    let num = num.trim().parse().ok()?;
    let den: u32 = den.trim().parse().ok()?;
    (den > 0).then_some((num, den))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_come_from_discrete_entries_and_standard_rates_in_ranges() {
        let ranges = [
            RateRange::exact(44_100),
            RateRange::exact(48_000),
            RateRange {
                min: 44_100,
                max: 96_000,
            },
            RateRange { min: 0, max: 0 },
            RateRange {
                min: 96_000,
                max: 48_000,
            },
        ];
        assert_eq!(offered_rates(&ranges), vec![44_100, 48_000, 88_200, 96_000]);
        assert_eq!(offered_rates(&[RateRange::exact(22_050)]), vec![22_050]);
    }

    #[test]
    fn rate_negotiation_keeps_accepted_requests_and_falls_back_to_the_nearest() {
        let usb = [RateRange::exact(44_100), RateRange::exact(48_000)];
        assert_eq!(negotiate_rate(48_000, &usb, 44_100), Some(48_000));
        assert_eq!(negotiate_rate(0, &usb, 44_100), Some(44_100));
        assert_eq!(negotiate_rate(96_000, &usb, 44_100), Some(48_000));
        assert_eq!(negotiate_rate(22_050, &usb, 48_000), Some(44_100));
        // Tie between 44.1 and 48 around 46.05 kHz: the higher one.
        assert_eq!(negotiate_rate(46_050, &usb, 0), Some(48_000));
        // A continuous range accepts any rate inside it.
        let any = [RateRange {
            min: 8_000,
            max: 192_000,
        }];
        assert_eq!(negotiate_rate(50_000, &any, 48_000), Some(50_000));
        assert_eq!(negotiate_rate(0, &[], 48_000), None);
        assert_eq!(negotiate_rate(0, &usb, 0), Some(48_000));
    }

    #[test]
    fn period_negotiation_rounds_up_into_what_the_driver_accepts() {
        let core = period_range(14, 4_096, 512).unwrap();
        assert_eq!(negotiate_period(0, &core), Some(512));
        assert_eq!(negotiate_period(100, &core), Some(100));
        assert_eq!(negotiate_period(8, &core), Some(14));
        assert_eq!(negotiate_period(10_000, &core), Some(4_096));
        assert_eq!(period_range(0, 4_096, 512), None);
        assert_eq!(period_range(512, 256, 512), None);
        assert_eq!(
            period_range(64, 128, 512),
            Some(BufferSizes::Range {
                min: 64,
                max: 128,
                granularity: 1,
                preferred: 128
            })
        );

        let pow2 = BufferSizes::Range {
            min: 32,
            max: 3_000,
            granularity: 0,
            preferred: 256,
        };
        assert_eq!(negotiate_period(100, &pow2), Some(128));
        assert_eq!(negotiate_period(2_500, &pow2), Some(2_048));
        let step = BufferSizes::Range {
            min: 64,
            max: 1_000,
            granularity: 48,
            preferred: 256,
        };
        assert_eq!(negotiate_period(100, &step), Some(112));
        assert_eq!(negotiate_period(990, &step), Some(976));

        let list = BufferSizes::List(vec![256, 64, 1_024]);
        assert_eq!(negotiate_period(0, &list), Some(64));
        assert_eq!(negotiate_period(100, &list), Some(256));
        assert_eq!(negotiate_period(4_096, &list), Some(1_024));
        assert_eq!(negotiate_period(64, &BufferSizes::List(Vec::new())), None);
    }

    #[test]
    fn alsa_plan_uses_two_periods_and_fits_the_ring() {
        let limits = AlsaLimits {
            period_min: 32,
            period_max: 8_192,
            periods_min: 1,
            periods_max: 32,
            buffer_max: 16_384,
        };
        let plan = alsa_plan(128, &limits).unwrap();
        assert_eq!(
            plan,
            AlsaPlan {
                period_frames: 128,
                periods: 2
            }
        );
        assert_eq!(plan.buffer_frames(), 256);
        assert_eq!(plan.latency_frames(true), 256);
        assert_eq!(plan.latency_frames(false), 128);
        assert_eq!(alsa_plan(0, &limits).unwrap().period_frames, 512);
        assert_eq!(alsa_plan(16, &limits).unwrap().period_frames, 32);
        // Too large for the ring at two periods: shrinks to fit.
        assert_eq!(
            alsa_plan(
                8_192,
                &AlsaLimits {
                    buffer_max: 6_000,
                    ..limits
                }
            )
            .unwrap()
            .period_frames,
            3_000
        );
        // A device that needs three periods.
        let three = AlsaLimits {
            periods_min: 3,
            ..limits
        };
        assert_eq!(alsa_plan(256, &three).unwrap().periods, 3);
        assert!(
            alsa_plan(
                64,
                &AlsaLimits {
                    buffer_max: 40,
                    ..limits
                }
            )
            .is_err()
        );
        // An open lower bound (`PERIOD_SIZE: (0 2097152]`, the PipeWire plug-in on Pop!_OS
        // 24.04, read 2026-12-08) is not an error: the request is kept.
        let pipewire = AlsaLimits {
            period_min: 0,
            period_max: 2_097_152,
            periods_min: 2,
            periods_max: 1_024,
            buffer_max: 4_194_304,
        };
        assert_eq!(
            alsa_plan(512, &pipewire).unwrap(),
            AlsaPlan {
                period_frames: 512,
                periods: 2
            }
        );
        assert!(
            alsa_plan(
                64,
                &AlsaLimits {
                    period_min: 100,
                    period_max: 50,
                    ..limits
                }
            )
            .is_err()
        );
        assert!(
            alsa_plan(
                64,
                &AlsaLimits {
                    periods_max: 1,
                    ..limits
                }
            )
            .is_err()
        );
    }

    #[test]
    fn pipewire_quantum_and_latency_property() {
        assert_eq!(pipewire_quantum(0, PW_QUANTUM_LIMITS), 1_024);
        assert_eq!(pipewire_quantum(64, PW_QUANTUM_LIMITS), 64);
        assert_eq!(pipewire_quantum(16, PW_QUANTUM_LIMITS), 32);
        assert_eq!(pipewire_quantum(20_000, PW_QUANTUM_LIMITS), 8_192);
        assert_eq!(node_latency(256, 48_000), "256/48000");
        assert_eq!(parse_fraction(" 256/48000 "), Some((256, 48_000)));
        assert_eq!(parse_fraction("256/0"), None);
        assert_eq!(parse_fraction("256"), None);
        assert_eq!(parse_fraction("a/48000"), None);
    }
}
