//! Fractional sample readers of the clip player: [`read_linear`] (two-point linear) and
//! [`read_cubic`] (four-point Catmull-Rom cubic, Catmull and Rom 1974). Matches HyperION 1.x
//! behaviour: the float arithmetic is grouped so that 1.x projects render the same.
//!
//! Outside the readable range the result is `0`; the cubic clamps its neighbours to the range.
//! Sample-rate conversion lives in [`crate::resample`].

/// Clip read with linear interpolation.
///
/// `start..end` is the readable range of `data` (clamped to `data`); outside it the result is
/// `0.0`.
pub fn read_linear(data: &[f32], position: f64, start: i64, end: i64) -> f32 {
    if !(position >= start as f64 && position < end as f64) || data.is_empty() {
        return 0.0;
    }
    let last = (end - 1).clamp(0, data.len() as i64 - 1) as usize;
    let s0 = (position.floor() as i64).clamp(0, last as i64) as usize;
    let s1 = (s0 + 1).min(last);
    let frac = (position - position.floor()) as f32;
    let (a, b) = (data[s0], data[s1]);
    a + (b - a) * frac
}

/// Clip read with 4-point cubic interpolation, neighbours clamped to `start..end`.
pub fn read_cubic(data: &[f32], position: f64, start: i64, end: i64) -> f32 {
    if !(position >= start as f64 && position < end as f64) || data.is_empty() {
        return 0.0;
    }
    let i1 = position.floor() as i64;
    let t = (position - i1 as f64) as f32;
    let at = |i: i64| -> f32 {
        let i = i.clamp(start, end - 1);
        usize::try_from(i)
            .ok()
            .and_then(|i| data.get(i).copied())
            .unwrap_or(0.0)
    };
    let (y0, y1, y2, y3) = (at(i1 - 1), at(i1), at(i1 + 1), at(i1 + 2));
    let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let a2 = -0.5 * y0 + 0.5 * y2;
    ((a0 * t + a1) * t + a2) * t + y1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_readers_zero_outside_and_clamp_edges() {
        let d = [1.0f32, 2.0, 3.0, 4.0];
        assert_eq!(read_linear(&d, -0.1, 0, 4), 0.0);
        assert_eq!(read_linear(&d, 4.0, 0, 4), 0.0);
        assert!((read_linear(&d, 1.5, 0, 4) - 2.5).abs() < 1e-6);
        assert!((read_linear(&d, 3.5, 0, 4) - 4.0).abs() < 1e-6);
        assert_eq!(read_cubic(&d, 4.5, 0, 4), 0.0);
        assert!((read_cubic(&d, 1.0, 0, 4) - 2.0).abs() < 1e-6);
        assert!((read_cubic(&d, 1.5, 0, 4) - 2.5).abs() < 1e-6);
        // Sub-range: neighbours outside it clamp to the range ends.
        assert!((read_cubic(&d, 1.0, 1, 3) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn cubic_passes_through_samples_and_follows_a_parabola() {
        // A Catmull-Rom cubic reproduces any quadratic exactly between its middle points.
        let f = |x: f64| 0.25 * x * x - x + 0.5;
        let d: Vec<f32> = (0..16).map(|i| f(f64::from(i)) as f32).collect();
        for k in 0..100 {
            let pos = 3.0 + f64::from(k) * 0.09;
            assert!(
                (read_cubic(&d, pos, 0, 16) - f(pos) as f32).abs() < 1e-4,
                "{pos}"
            );
        }
        for i in 1..14 {
            assert_eq!(read_cubic(&d, f64::from(i), 0, 16), d[i as usize]);
        }
    }
}
