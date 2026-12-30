//! Pins [`ParamRange`]'s plain <-> normalised mapping bit for bit over a grid of linear, skewed
//! (plain and symmetric, snapped and continuous), stepped and logarithmic ranges, 100 000
//! points each way. The hash was recorded before the 2026-11-30 rewrite, and once
//! more on 2026-12-28, when `to_normalized(NaN)` became 0.0; no other value moved with that.

#![allow(missing_docs, clippy::cast_precision_loss)]

use hyperion_core::ParamRange;

const GOLDEN: u64 = 0xd0a4_53e2_f94f_e005;
const POINTS: usize = 100_000;

fn ranges() -> Vec<ParamRange> {
    let mut out = Vec::new();
    for &(min, max) in &[
        (0.0f64, 1.0f64),
        (-24.0, 24.0),
        (20.0, 20_000.0),
        (0.1, 500.0),
        (-100.0, 12.0),
        (1.0, 1.0),
        (5.0, 2.0),
    ] {
        out.push(ParamRange::Linear { min, max });
        out.push(ParamRange::Logarithmic { min, max });
        for &interval in &[0.0f64, 0.001, 0.01, 0.5, 1.0, 3.0] {
            for &skew in &[1.0f64, 0.2, 0.3, 0.5, 0.75, 2.0, 3.5] {
                for symmetric in [false, true] {
                    out.push(ParamRange::Skewed {
                        min,
                        max,
                        skew,
                        symmetric,
                        interval,
                    });
                }
            }
            if max > min {
                let skew =
                    ParamRange::exponent_placing_midpoint_at(min, max, min + (max - min) * 0.2);
                out.push(ParamRange::Skewed {
                    min,
                    max,
                    skew,
                    symmetric: false,
                    interval,
                });
            }
        }
    }
    for &(min, max) in &[(0i32, 1i32), (0, 127), (-12, 12), (3, 3), (5, 2)] {
        out.push(ParamRange::Stepped { min, max });
    }
    out
}

struct Fnv(u64);

impl Fnv {
    fn eat(&mut self, v: f64) {
        for b in v.to_bits().to_le_bytes() {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

// The hash holds for the maths library of Windows; `powf` and `ln` of others differ in the last bit.
// The `frozen_param_range_skewed` test of hyperion-testkit checks the values there.
#[test]
#[cfg_attr(not(windows), ignore = "recorded with the maths library of Windows")]
fn param_range_mapping_is_bit_identical_to_the_recorded_one() {
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    let ranges = ranges();
    for r in &ranges {
        let (lo, hi) = match *r {
            ParamRange::Linear { min, max }
            | ParamRange::Logarithmic { min, max }
            | ParamRange::Skewed { min, max, .. } => (min, max),
            ParamRange::Stepped { min, max } => (f64::from(min), f64::from(max)),
            _ => (0.0, 1.0),
        };
        let span = hi - lo;
        for i in 0..=POINTS {
            let n = i as f64 / POINTS as f64;
            h.eat(r.to_plain(n));
            h.eat(r.to_normalized(lo - 0.05 * span + 1.1 * span * n));
        }
        for odd in [f64::NAN, -1.0, 2.0, f64::INFINITY, f64::NEG_INFINITY] {
            h.eat(r.to_plain(odd));
            h.eat(r.to_normalized(odd));
        }
        h.eat(f64::from(r.step_count()));
    }
    eprintln!(
        "MEASURE core range identity: {} ranges, hash {:#018x}",
        ranges.len(),
        h.0
    );
    assert_eq!(h.0, GOLDEN, "mapping changed");
}
