//! Loudness solver.
//!
//! The solver renders the whole programme through a mastering chain and measures the
//! latency-aligned output. It moves the drive by a secant on the measured loudness until the
//! master sits at or just above the target, then trims down after the limiter. That trim is
//! exact and only lowers true peak. One last pass verifies the settings that will be applied.
//!
//! The chain is a [`MasteringChain`]. The application brings its own chain and sets it with
//! [`settings_for`](super::settings_for). All work is offline on the caller's thread. `cancel` is
//! checked before every
//! 512-frame block and between passes, and `progress` reports `0..=1`.

use super::measure::{Measurement, Meter, measure};
use super::plan::{MAX_DRIVE_DB, MAX_INPUT_DRIVE_DB, Plan, plan_for};
use super::{MasteringError, Target};

/// Frames per block a chain is fed (the legacy render block).
pub const BLOCK: usize = 512;

/// Secant passes before giving up on landing inside the target window.
const MAX_ITERATIONS: usize = 6;

/// A stereo mastering chain the solver drives (offline).
pub trait MasteringChain {
    /// Starts a fresh pass with `plan` at `sample_rate`: clears all state, as a newly created
    /// chain would be. Returns the latency in frames that the solver skips from the output.
    fn start(&mut self, sample_rate: f64, plan: &Plan) -> usize;

    /// Processes one block in place; `left` and `right` have the same length, at most [`BLOCK`].
    fn process(&mut self, left: &mut [f32], right: &mut [f32]);
}

/// The outcome of [`solve`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Solution {
    /// The mix as it reaches the chain.
    pub before: Measurement,
    /// The verified master, including the fader after the chain.
    pub after: Measurement,
    /// The settings of the verified pass.
    pub plan: Plan,
    /// The target's integrated loudness, LUFS.
    pub target_lufs: f32,
    /// The target's true-peak ceiling, dBTP.
    pub ceiling_db: f32,
    /// The reference's integrated loudness (`-inf` without a valid reference).
    pub reference_lufs: f32,
    /// The master is within 0.5 LU of the target and at most 0.05 dB over the ceiling.
    pub target_reached: bool,
    /// Rendered passes, including the verification.
    pub passes: usize,
}

/// Renders `input` (one or two channels; mono feeds both chain inputs) through `chain` with
/// `plan`, skips the chain latency and measures the output.
///
/// # Errors
/// [`MasteringError::Cancelled`] when `cancel` returns true before a block;
/// [`MasteringError::Measure`] when the output has no measurable loudness or `input` is empty.
pub fn process_and_measure(
    input: &[&[f32]],
    sample_rate: f64,
    plan: &Plan,
    chain: &mut dyn MasteringChain,
    cancel: &dyn Fn() -> bool,
) -> Result<Measurement, MasteringError> {
    let Some(&first) = input.first() else {
        return Err(MasteringError::Measure);
    };
    let second = input.get(1).copied().unwrap_or(first);
    let total = first.len().min(second.len());
    let latency = chain.start(sample_rate, plan);
    let mut meter = Meter::new(sample_rate, 2);
    let (mut left, mut right) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
    let mut skip = latency;
    let mut position = 0;
    while position < total + latency {
        if cancel() {
            return Err(MasteringError::Cancelled);
        }
        let count = BLOCK.min(total + latency - position);
        let available = total.saturating_sub(position).min(count);
        left[..count].fill(0.0);
        right[..count].fill(0.0);
        if available > 0 {
            left[..available].copy_from_slice(&first[position..position + available]);
            right[..available].copy_from_slice(&second[position..position + available]);
        }
        chain.process(&mut left[..count], &mut right[..count]);
        let offset = skip.min(count);
        skip -= offset;
        if count > offset {
            meter.process(&[&left[offset..count], &right[offset..count]]);
        }
        position += count;
    }
    let measured = meter.finish();
    if measured.valid && measured.integrated_lufs.is_finite() {
        Ok(measured)
    } else {
        Err(MasteringError::Measure)
    }
}

/// Masters `input` to `target`.
///
/// `input` is what reaches the end of the master chain: the master render divided by the master
/// fader. `fader_db` is the master fader after the chain. `reference` is an optional measured
/// reference track; its band balance and correlation steer the plan.
///
/// The steps follow the legacy solver:
/// 1. Measure the mix. A silent mix stops here.
/// 2. Plan for the target minus the fader, with the ceiling lowered by a positive fader.
/// 3. Start at `target - mix + 0.5` dB of drive. Run up to six secant passes, aiming 0.3 LU above
///    the target, with the slope clamped to `0.15..=1`. Stop once a pass lands 0..1 LU over.
/// 4. If no pass reached the target, run one more at the last drive and keep it.
/// 5. Trim the best pass down to the target, and below `ceiling - 0.02` dB of true peak. Round
///    down to 0.01 dB, within `-18..=0`.
/// 6. Verify with one pass, then add the fader back.
///
/// # Errors
/// [`MasteringError::Silent`] for an unmeasurable mix, [`MasteringError::Measure`] when a pass
/// fails, [`MasteringError::Cancelled`] when `cancel` returns true.
#[allow(clippy::too_many_arguments)]
pub fn solve(
    input: &[&[f32]],
    sample_rate: f64,
    target: &Target,
    fader_db: f32,
    reference: Option<&Measurement>,
    chain: &mut dyn MasteringChain,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(f32),
) -> Result<Solution, MasteringError> {
    let mut report = |value: f32| progress(value.clamp(0.0, 1.0));
    let mix = match measure(input, sample_rate, cancel) {
        Ok(m) => m,
        Err(MasteringError::Measure) => return Err(MasteringError::Silent),
        Err(e) => return Err(e),
    };
    if !mix.valid || !mix.integrated_lufs.is_finite() {
        return Err(MasteringError::Silent);
    }
    report(0.1);
    let reference = reference.filter(|r| r.valid);
    let mut passes = 0;

    let target_lab = target.lufs - fader_db;
    let ceiling_lab = target.ceiling_db - fader_db.max(0.0);
    let mut plan = plan_for(&mix, reference, ceiling_lab);

    let mut drive =
        (target_lab - mix.integrated_lufs + 0.5).clamp(-MAX_INPUT_DRIVE_DB, MAX_DRIVE_DB);
    let mut previous: Option<(f32, f32)> = None;
    let mut best: Option<(Measurement, f32)> = None;
    for iteration in 0..MAX_ITERATIONS {
        plan.set_drive(drive);
        plan.trim_db = 0.0;
        let pass = process_and_measure(input, sample_rate, &plan, chain, cancel)?;
        passes += 1;
        report(0.15 + 0.12 * (iteration + 1) as f32);
        let loudness = pass.integrated_lufs;
        let over = loudness - target_lab;
        if over >= 0.0 && best.is_none_or(|(b, _)| loudness < b.integrated_lufs) {
            best = Some((pass, drive));
        }
        if (0.0..=1.0).contains(&over) {
            break;
        }
        let slope = match previous {
            Some((previous_drive, previous_lufs)) if (drive - previous_drive).abs() > 0.05 => {
                ((loudness - previous_lufs) / (drive - previous_drive)).clamp(0.15, 1.0)
            }
            _ => 1.0,
        };
        previous = Some((drive, loudness));
        let next = (drive + (target_lab + 0.3 - loudness) / slope)
            .clamp(-MAX_INPUT_DRIVE_DB, MAX_DRIVE_DB);
        if (next - drive).abs() < 0.01 {
            break;
        }
        drive = next;
    }
    let (best, best_drive) = if let Some(found) = best {
        found
    } else {
        // The target was not reachable within the full drive: keep the loudest pass.
        plan.set_drive(drive);
        plan.trim_db = 0.0;
        let pass = process_and_measure(input, sample_rate, &plan, chain, cancel)?;
        passes += 1;
        (pass, drive)
    };
    plan.set_drive(best_drive);
    // 0.02 dB under the ceiling (an interpolating meter may still read low), rounded down, so
    // the master never ends above the ceiling.
    let ceiling_safe = ceiling_lab - 0.02;
    let mut trim = (target_lab - best.integrated_lufs).min(0.0);
    if best.true_peak_db.is_finite() && best.true_peak_db + trim > ceiling_safe {
        trim = ceiling_safe - best.true_peak_db;
    }
    plan.trim_db = ((trim * 100.0).floor() / 100.0).clamp(-18.0, 0.0);
    report(0.9);

    let mut after = process_and_measure(input, sample_rate, &plan, chain, cancel)?;
    passes += 1;
    after.integrated_lufs += fader_db;
    after.true_peak_db += fader_db;
    after.sample_peak_db += fader_db;
    after.rms_db += fader_db;
    let target_reached = (after.integrated_lufs - target.lufs).abs() <= 0.5
        && after.true_peak_db <= target.ceiling_db + 0.05;
    report(1.0);
    Ok(Solution {
        before: mix,
        after,
        plan,
        target_lufs: target.lufs,
        ceiling_db: target.ceiling_db,
        reference_lufs: reference.map_or(f32::NEG_INFINITY, |r| r.integrated_lufs),
        target_reached,
        passes,
    })
}

#[cfg(test)]
mod tests {
    use super::super::target;
    use super::*;
    use core::f64::consts::PI;

    const RATE: f64 = 48_000.0;

    /// Deterministic test chain: gain `slope * total drive` dB, an optional hard clip, a
    /// latency of `latency` frames, then the trim.
    struct TestChain {
        slope: f32,
        clip: Option<f32>,
        latency: usize,
        gain: f32,
        trim: f32,
        line: Vec<(f32, f32)>,
        write: usize,
        starts: usize,
    }

    impl TestChain {
        fn new(slope: f32, clip: Option<f32>, latency: usize) -> Self {
            Self {
                slope,
                clip,
                latency,
                gain: 1.0,
                trim: 1.0,
                line: vec![(0.0, 0.0); latency.max(1)],
                write: 0,
                starts: 0,
            }
        }
    }

    impl MasteringChain for TestChain {
        fn start(&mut self, _sample_rate: f64, plan: &Plan) -> usize {
            self.starts += 1;
            self.gain = 10f32.powf(self.slope * plan.total_drive_db() / 20.0);
            self.trim = 10f32.powf(plan.trim_db / 20.0);
            self.line.fill((0.0, 0.0));
            self.write = 0;
            self.latency
        }

        fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
            let (gain, clip) = (self.gain, self.clip);
            let shape = |x: f32| {
                let y = x * gain;
                clip.map_or(y, |c| y.clamp(-c, c))
            };
            for (l, r) in left.iter_mut().zip(right.iter_mut()) {
                let now = (shape(*l), shape(*r));
                let out = if self.latency == 0 {
                    now
                } else {
                    let delayed = self.line[self.write];
                    self.line[self.write] = now;
                    self.write = (self.write + 1) % self.latency;
                    delayed
                };
                *l = out.0 * self.trim;
                *r = out.1 * self.trim;
            }
        }
    }

    fn sine(amplitude: f32, seconds: f64) -> Vec<f32> {
        (0..(RATE * seconds) as usize)
            .map(|i| amplitude * (2.0 * PI * 1_000.0 * i as f64 / RATE).sin() as f32)
            .collect()
    }

    fn never() -> bool {
        false
    }

    fn run(
        input: &[&[f32]],
        id: &str,
        fader: f32,
        chain: &mut TestChain,
    ) -> (Result<Solution, MasteringError>, Vec<f32>) {
        let mut steps = Vec::new();
        let result = solve(
            input,
            RATE,
            target(id).unwrap(),
            fader,
            None,
            chain,
            &never,
            &mut |p| steps.push(p),
        );
        (result, steps)
    }

    #[test]
    fn a_linear_chain_lands_in_one_pass_and_trims_to_the_target() {
        // 1 kHz at A = 0.05: about -26 LUFS. Start drive -14 + 26 + 0.5 = 12.5 dB lands 0.5 LU
        // over, inside the window, so the trim is -0.5 dB.
        let x = sine(0.05, 6.0);
        let mut chain = TestChain::new(1.0, None, 37);
        let (result, steps) = run(&[&x, &x], "spotify", 0.0, &mut chain);
        let s = result.unwrap();
        let mix = s.before.integrated_lufs;
        assert!((mix + 26.02).abs() < 0.2, "{mix}");
        assert_eq!(s.passes, 2);
        assert_eq!(chain.starts, 2);
        assert!((s.plan.drive_db - (-14.0 - mix + 0.5)).abs() < 1e-4);
        assert!((s.plan.trim_db + 0.5).abs() <= 0.011, "{}", s.plan.trim_db);
        assert!(
            (s.after.integrated_lufs + 14.0).abs() < 0.02,
            "{}",
            s.after.integrated_lufs
        );
        assert!(s.target_reached);
        assert_eq!(steps.len(), 4);
        assert!((steps[1] - 0.27).abs() < 1e-6);
        assert_eq!((steps[0], steps[2], steps[3]), (0.1, 0.9, 1.0));
        assert_eq!(s.reference_lufs, f32::NEG_INFINITY);
    }

    #[test]
    fn the_secant_follows_a_shallow_slope_into_the_limiter_drive() {
        // Loudness moves half a dB per dB of drive. Pass 1 at 12.5 dB reads -19.75; the
        // unit-slope step goes to 18.55 (-16.725); the measured slope 0.5 then lands near 24.6
        // (-13.7, 0.3 LU over). Beyond +18 dB the drive moves the limiter macro.
        let x = sine(0.05, 6.0);
        let mut chain = TestChain::new(0.5, None, 0);
        let s = run(&[&x, &x], "spotify", 0.0, &mut chain).0.unwrap();
        assert_eq!(s.passes, 4);
        // The aim: mix + 0.5 * drive = -13.7.
        let expected = 2.0 * (-13.7 - s.before.integrated_lufs);
        let total = s.plan.total_drive_db();
        assert!((total - expected).abs() < 0.15, "{total} vs {expected}");
        assert_eq!(s.plan.drive_db, 18.0);
        assert!((s.plan.limiter_drive - (total - 18.0) / 7.0).abs() < 1e-3);
        assert!((s.plan.trim_db + 0.3).abs() <= 0.03, "{}", s.plan.trim_db);
        assert!((s.after.integrated_lufs + 14.0).abs() < 0.05);
        assert!(s.target_reached);
    }

    #[test]
    fn the_trim_keeps_true_peak_under_the_ceiling() {
        // A click 20 dB above the sine: at the target loudness its peak is far over the ceiling,
        // so the trim follows the peak (ceiling - 0.02 dB, rounded down) and the loudness misses.
        let mut x = sine(0.05, 6.0);
        x[100_000] = 0.5;
        let mut chain = TestChain::new(1.0, None, 0);
        let s = run(&[&x, &x], "spotify", 0.0, &mut chain).0.unwrap();
        assert!(
            s.after.true_peak_db <= -1.02 + 1e-3,
            "{}",
            s.after.true_peak_db
        );
        assert!(s.after.true_peak_db > -1.04, "{}", s.after.true_peak_db);
        assert!(s.after.integrated_lufs < -14.5);
        assert!(!s.target_reached);
        // Trim is a multiple of 0.01 dB.
        assert!(((s.plan.trim_db * 100.0).round() - s.plan.trim_db * 100.0).abs() < 1e-3);
    }

    #[test]
    fn an_unreachable_target_keeps_the_last_pass() {
        // The chain clips at -20 dBFS: the loudness can never reach -9 LUFS.
        let x = sine(0.05, 6.0);
        let mut chain = TestChain::new(1.0, Some(0.1), 0);
        let s = run(&[&x, &x], "club", 0.0, &mut chain).0.unwrap();
        assert!(!s.target_reached);
        assert!(s.after.integrated_lufs < -10.0);
        // Secant passes, the fallback pass and the verification.
        assert!(
            s.passes >= 3 && s.passes <= MAX_ITERATIONS + 2,
            "{}",
            s.passes
        );
        assert_eq!(s.plan.trim_db, 0.0);
    }

    #[test]
    fn the_fader_moves_the_lab_target_and_comes_back_in_the_result() {
        // +2 dB fader: the chain aims at -16 LUFS and a -3 dBTP ceiling; the result adds the
        // fader back.
        let x = sine(0.05, 6.0);
        let mut chain = TestChain::new(1.0, None, 0);
        let s = run(&[&x, &x], "spotify", 2.0, &mut chain).0.unwrap();
        assert_eq!(s.plan.ceiling_db, -3.0);
        assert!((s.after.integrated_lufs + 14.0).abs() < 0.02);
        assert!(
            (s.after.integrated_lufs
                - s.before.integrated_lufs
                - (s.plan.total_drive_db() + s.plan.trim_db + 2.0))
                .abs()
                < 0.05
        );
        assert!(s.target_reached);
    }

    #[test]
    fn silence_and_cancel_stop_the_job() {
        let quiet = vec![0.0f32; 48_000];
        let mut chain = TestChain::new(1.0, None, 0);
        assert_eq!(
            run(&[&quiet], "spotify", 0.0, &mut chain).0,
            Err(MasteringError::Silent)
        );
        assert_eq!(chain.starts, 0);
        let x = sine(0.05, 3.0);
        // Cancel inside the first rendered pass (measure checks 36 chunks first).
        let calls = core::cell::Cell::new(0);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 40
        };
        let result = solve(
            &[&x],
            RATE,
            target("apple").unwrap(),
            0.0,
            None,
            &mut chain,
            &cancel,
            &mut |_| {},
        );
        assert_eq!(result, Err(MasteringError::Cancelled));
        assert_eq!(chain.starts, 1);
    }

    #[test]
    fn the_latency_is_skipped_from_the_measured_output() {
        // A click at frame 1000 through a 300-frame chain: the measured pass is as long as the
        // input and still holds the click.
        let mut x = vec![0.0f32; 48_000];
        for (i, v) in x.iter_mut().enumerate() {
            *v = 0.05 * (i as f32 * 0.13).sin();
        }
        x[1_000] = 0.9;
        let plan = Plan::default();
        let mut chain = TestChain::new(1.0, None, 300);
        let m = process_and_measure(&[&x], RATE, &plan, &mut chain, &never).unwrap();
        assert!((m.seconds - 1.0).abs() < 1e-9);
        assert!((m.sample_peak_db - 20.0 * 0.9f32.log10()).abs() < 1e-3);
    }
}
