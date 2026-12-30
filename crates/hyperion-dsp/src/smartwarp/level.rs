//! The loudness of a matched clip against the reference, and its peak ceiling.
//!
//! The renderer keeps the clip's own level, so a loud vocal laid over a quiet beat stays 7 dB
//! above it, and the phase vocoder can overshoot the clip's own peak (a result that passed
//! full scale on playback). After the render the result gets one gain:
//!
//! 1. **Loudness.** Both sides are measured as mean square over 100 ms blocks, gated twice (blocks
//!    under -50 dBFS, then blocks more than 15 dB under the mean of the rest) so rests and tails
//!    do not count. The reference is measured over the stretch of its timeline the result
//!    covers. The result is moved to the reference's loudness plus the role offset
//!    ([`role_offset_db`]) plus the user's offset, by at most [`MAX_CUT_DB`] down and
//!    [`MAX_BOOST_DB`] up.
//! 2. **Peak.** The result never ends above [`CEILING`], a *true-peak* ceiling of -1 dBTP: the
//!    peak between the samples counts ([`true_peak_of`], 4x oversampled), because a converter
//!    or an encoder rebuilds it (a result at -0.1 dBFS by its samples read +0.13 dBTP). Where the
//!    gain would push peaks over it, a lookahead peak limiter ([`limit`]) takes them down: transparent for the few
//!    dB a drum hit needs, and no deeper than [`MAX_LIMIT_DB`]; a gain that would need more is
//!    cut back to that ([`MatchPlan::level_limited`] says so, [`MatchPlan::level_limiter_db`]
//!    gives the depth). A piece is not held to its own source peak: a quiet full track would stay
//!    5 dB under its bed that way.
//!
//! One gain, then a limiter that only acts on peaks: the sound is the renderer's.

use super::analysis::Analysis;
use super::plan::{MatchOptions, MatchPlan, Placement};

/// Block length of the level measurement, seconds.
pub const BLOCK_SECONDS: f64 = 0.1;
/// Largest cut, dB.
pub const MAX_CUT_DB: f64 = 18.0;
/// Largest boost, dB.
pub const MAX_BOOST_DB: f64 = 9.0;
/// Highest true peak a result may have: -1 dBTP (the ceiling of the other generators and of
/// streaming masters).
pub const CEILING: f32 = 0.891_25;
/// Deepest gain reduction the peak limiter may take, dB.
pub const MAX_LIMIT_DB: f64 = 6.0;
/// Lookahead of the limiter, seconds: the gain is already down when the peak arrives.
const LOOKAHEAD_SECONDS: f64 = 0.005;
/// Time the limiter takes to come back up after a peak, seconds.
const RELEASE_SECONDS: f64 = 0.12;
/// Blocks under this mean square (-50 dBFS) are rests.
const ABSOLUTE_GATE: f64 = 1.0e-5;
/// Blocks this far under the mean (15 dB) of the blocks above the first gate are tails.
const RELATIVE_GATE: f64 = 0.031_622_776_6;
/// A piece that is mostly drums sits this far under the bed (dB).
const DRUMS_UNDER_BED_DB: f64 = 3.0;
/// Percussive share from which a piece counts as drums.
const DRUMS_SHARE: f32 = 0.8;

/// Mean square per [`BLOCK_SECONDS`] block of the channel mix (each channel counts alike).
#[must_use]
pub fn block_power(channels: &[&[f32]], rate: f64) -> Vec<f32> {
    let len = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    let block = ((BLOCK_SECONDS * rate).round() as usize).max(1);
    if channels.is_empty() || len == 0 || rate <= 0.0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(len / block + 1);
    let mut start = 0;
    while start < len {
        let end = (start + block).min(len);
        let mut sum = 0.0f64;
        for ch in channels {
            sum += ch[start..end]
                .iter()
                .map(|&v| f64::from(v) * f64::from(v))
                .sum::<f64>();
        }
        out.push((sum / (channels.len() * (end - start)) as f64) as f32);
        start = end;
    }
    out
}

/// Gated mean square of `blocks` (0 when everything is a rest).
#[must_use]
pub fn gated_power(blocks: &[f32]) -> f64 {
    let mean_of = |gate: f64| {
        let (mut sum, mut count) = (0.0f64, 0usize);
        for &p in blocks {
            if f64::from(p) > gate {
                sum += f64::from(p);
                count += 1;
            }
        }
        (count > 0).then(|| sum / count as f64)
    };
    let Some(first) = mean_of(ABSOLUTE_GATE) else {
        return 0.0;
    };
    mean_of((first * RELATIVE_GATE).max(ABSOLUTE_GATE)).unwrap_or(first)
}

/// dB of a mean square (-200 for silence).
fn db(power: f64) -> f64 {
    if power > 1.0e-20 {
        10.0 * power.log10()
    } else {
        -200.0
    }
}

/// How far under the bed a piece of this kind sits, dB: drums sit 3 dB under, everything else
/// at the bed's loudness.
#[must_use]
pub fn role_offset_db(target: &Analysis) -> f64 {
    if target.percussive_ratio >= DRUMS_SHARE {
        -DRUMS_UNDER_BED_DB
    } else {
        0.0
    }
}

/// Highest sample peak over the channels.
#[must_use]
pub fn peak_of<S: AsRef<[f32]>>(channels: &[S]) -> f32 {
    channels
        .iter()
        .flat_map(|c| c.as_ref().iter())
        .fold(0.0f32, |m, v| m.max(v.abs()))
}

/// Taps of the oversampling kernel: 8 samples each side.
const TP_TAPS: usize = 16;

/// The kernels that rebuild the points a quarter, a half and three quarters of the way between
/// two samples (windowed sinc), index `phase - 1`.
fn tp_kernels() -> &'static [[f32; TP_TAPS]; 3] {
    static KERNELS: std::sync::OnceLock<[[f32; TP_TAPS]; 3]> = std::sync::OnceLock::new();
    KERNELS.get_or_init(|| {
        let mut k = [[0.0f32; TP_TAPS]; 3];
        for (phase, row) in k.iter_mut().enumerate() {
            let f = (phase + 1) as f64 / 4.0;
            for (i, tap) in row.iter_mut().enumerate() {
                // Tap `i` is the sample at offset `i - 7` from the first of the two.
                let t = i as f64 - 7.0 - f;
                let sinc = if t.abs() < 1.0e-9 {
                    1.0
                } else {
                    (std::f64::consts::PI * t).sin() / (std::f64::consts::PI * t)
                };
                let window = 0.5 + 0.5 * (std::f64::consts::PI * t / 8.5).cos();
                *tap = (sinc * window) as f32;
            }
        }
        k
    })
}

/// The highest value between sample `n` and `n + 1` of `x` (the three points a quarter apart),
/// for every `n` (`0` for the last sample).
fn between_peaks(x: &[f32]) -> Vec<f32> {
    let kernels = tp_kernels();
    let mut out = vec![0.0f32; x.len()];
    for n in 0..x.len().saturating_sub(1) {
        // Nothing near a peak: the rebuilt points cannot reach it (the kernel's gain is < 3).
        let lo = n.saturating_sub(7);
        let hi = (n + 9).min(x.len());
        if x[lo..hi].iter().all(|v| v.abs() < 0.2) {
            continue;
        }
        let mut best = 0.0f32;
        for kernel in kernels {
            let mut sum = 0.0f32;
            for (i, w) in kernel.iter().enumerate() {
                let at = n as i64 + i as i64 - 7;
                if at >= 0 && (at as usize) < x.len() {
                    sum += w * x[at as usize];
                }
            }
            best = best.max(sum.abs());
        }
        out[n] = best;
    }
    out
}

/// The true peak of the channels: the highest sample or inter-sample value of a 4x
/// oversampled signal (a quarter-sample resolution, which finds the peak between samples to
/// within about 0.1 dB).
#[must_use]
pub fn true_peak_of<S: AsRef<[f32]>>(channels: &[S]) -> f32 {
    channels.iter().fold(0.0f32, |m, c| {
        let c = c.as_ref();
        let sample = c.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let between = between_peaks(c).into_iter().fold(0.0f32, f32::max);
        m.max(sample).max(between)
    })
}

/// The reference's gated mean square over the timeline stretch `[from, to)` seconds (the whole
/// clip when the stretch holds only rests).
fn reference_power(reference: &Analysis, place: &Placement, from: f64, to: f64) -> f64 {
    let scale = place.scale();
    let a = ((from - place.start_seconds) / scale).max(0.0);
    let b = ((to - place.start_seconds) / scale).max(a);
    let first = (a / BLOCK_SECONDS).floor() as usize;
    let last = ((b / BLOCK_SECONDS).ceil() as usize).min(reference.power_blocks.len());
    let stretch = reference
        .power_blocks
        .get(first..last.max(first))
        .unwrap_or(&[]);
    let power = gated_power(stretch);
    if power > 0.0 {
        power
    } else {
        gated_power(&reference.power_blocks)
    }
}

/// Moves `audio` (the rendered result, from `plan.new_start_seconds`) to the reference's
/// loudness and under the peak ceiling, and records what it did in `plan`.
/// Does nothing but the peak ceiling when `options.level` is off or the reference is silent.
pub fn level_result(
    audio: &mut [Vec<f32>],
    rate: f64,
    plan: &mut MatchPlan,
    reference: &Analysis,
    ref_place: &Placement,
    target: &Analysis,
    options: &MatchOptions,
) {
    plan.level_gain_db = 0.0;
    plan.level_limited = false;
    let slices: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let result_power = gated_power(&block_power(&slices, rate));
    let result_db = db(result_power);
    let length = audio.first().map_or(0, Vec::len) as f64 / rate.max(1.0);
    let reference_db = db(reference_power(
        reference,
        ref_place,
        plan.new_start_seconds,
        plan.new_start_seconds + length,
    ));
    plan.level_reference_db = reference_db;
    plan.level_result_db = result_db;
    let mut gain_db = 0.0;
    if options.level && reference_db > -150.0 && result_db > -150.0 {
        gain_db = (reference_db + role_offset_db(target) + options.level_offset_db - result_db)
            .clamp(-MAX_CUT_DB, MAX_BOOST_DB);
        if gain_db.abs() < 0.3 {
            gain_db = 0.0;
        }
    }
    let wanted = 10.0f64.powf(gain_db / 20.0);
    let gain = limit_depth(wanted, true_peak_of(audio));
    plan.level_limited = gain < wanted - 1.0e-9;
    plan.level_gain_db = 20.0 * gain.log10();
    scale(audio, gain as f32);
    plan.level_limiter_db = limit(audio, rate, CEILING);
}

/// `gain`, cut back so that the limiter needs no more than [`MAX_LIMIT_DB`] to bring a `peak`
/// under [`CEILING`].
fn limit_depth(gain: f64, peak: f32) -> f64 {
    if peak <= 0.0 {
        return gain;
    }
    let over_db = 20.0 * (f64::from(peak) * gain / f64::from(CEILING)).log10();
    if over_db > MAX_LIMIT_DB {
        gain * 10.0f64.powf(-(over_db - MAX_LIMIT_DB) / 20.0)
    } else {
        gain
    }
}

/// Re-applies the level of the automatic result (`plan.level_gain_db`) to a hand-edited render,
/// under the same peak ceiling, so an edit never changes the loudness the match chose.
pub fn keep_level(audio: &mut [Vec<f32>], rate: f64, plan: &mut MatchPlan) {
    let gain = limit_depth(10.0f64.powf(plan.level_gain_db / 20.0), true_peak_of(audio));
    scale(audio, gain as f32);
    plan.level_limiter_db = limit(audio, rate, CEILING);
}

/// A lookahead true-peak limiter: no sample of any channel, and no point between samples, ends
/// above `ceiling`. The gain comes down
/// [`LOOKAHEAD_SECONDS`] before a peak (the lowest gain a peak needs over the next
/// lookahead, then averaged over the same span, so it moves smoothly and never overshoots) and
/// comes back over [`RELEASE_SECONDS`]. All channels share one gain. Returns the deepest
/// reduction taken, dB (0 when nothing was over).
pub fn limit(audio: &mut [Vec<f32>], rate: f64, ceiling: f32) -> f64 {
    let n = audio.iter().map(Vec::len).min().unwrap_or(0);
    if n == 0 || ceiling <= 0.0 {
        return 0.0;
    }
    // The gain each sample needs on its own: for the highest of itself and of the points
    // either side of it (the sample's own and its neighbour's gain both cover a point between).
    let between: Vec<Vec<f32>> = audio.iter().map(|c| between_peaks(&c[..n])).collect();
    let mut need = vec![1.0f32; n];
    let mut any = false;
    for (i, g) in need.iter_mut().enumerate() {
        let mut peak = audio.iter().fold(0.0f32, |m, c| m.max(c[i].abs()));
        for b in &between {
            peak = peak.max(b[i]).max(if i > 0 { b[i - 1] } else { 0.0 });
        }
        if peak > ceiling {
            *g = ceiling / peak;
            any = true;
        }
    }
    if !any {
        return 0.0;
    }
    let look = ((LOOKAHEAD_SECONDS * rate).round() as usize).max(1);
    // Lowest need over the next `look` samples (monotonic queue, from the end).
    let mut ahead = vec![1.0f32; n];
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    for i in (0..n).rev() {
        while queue.back().is_some_and(|&j| need[j] >= need[i]) {
            queue.pop_back();
        }
        queue.push_back(i);
        while queue.front().is_some_and(|&j| j >= i + look) {
            queue.pop_front();
        }
        ahead[i] = queue.front().map_or(1.0, |&j| need[j]);
    }
    // Release: down at once, back up slowly.
    let k = (1.0 - (-1.0 / (RELEASE_SECONDS * rate).max(1.0)).exp()) as f32;
    let mut held = vec![1.0f32; n];
    let mut previous = 1.0f32;
    for i in 0..n {
        previous = ahead[i].min(previous + (1.0 - previous) * k);
        held[i] = previous;
    }
    // Average over the lookahead behind each sample: every term is at most this sample's need,
    // so the peak stays under the ceiling, and the gain has no steps.
    let mut prefix = vec![0.0f64; n + 1];
    for i in 0..n {
        prefix[i + 1] = prefix[i] + f64::from(held[i]);
    }
    let mut deepest = 1.0f32;
    for i in 0..n {
        let from = (i + 1).saturating_sub(look);
        let gain = ((prefix[i + 1] - prefix[from]) / (i + 1 - from) as f64) as f32;
        deepest = deepest.min(gain);
        for c in audio.iter_mut() {
            c[i] *= gain;
        }
    }
    -20.0 * f64::from(deepest).log10()
}

fn scale(audio: &mut [Vec<f32>], gain: f32) {
    if (gain - 1.0).abs() < 1.0e-6 {
        return;
    }
    for ch in audio {
        for v in ch {
            *v *= gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The loudness step ticked (it is off by default, as 1.x has none).
    fn leveled() -> MatchOptions {
        MatchOptions {
            level: true,
            ..MatchOptions::default()
        }
    }

    #[test]
    fn the_loudness_step_is_off_by_default_as_in_1x() {
        // 1.x leaves the clip at its own level: a loud piece over a quiet bed is not cut.
        let rate = 8000.0;
        let reference = reference_of(&tone(rate, 4.0, 0.1), rate);
        let source = tone(rate, 3.0, 0.8);
        let mut audio = vec![source.clone()];
        let mut plan = MatchPlan::default();
        assert!(!MatchOptions::default().level);
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &MatchOptions::default(),
        );
        assert_eq!(audio[0], source, "untouched below the peak ceiling");
        assert!(plan.level_gain_db.abs() < 1e-9, "{}", plan.level_gain_db);
    }

    fn tone(rate: f64, seconds: f64, amp: f32) -> Vec<f32> {
        (0..(rate * seconds) as usize)
            .map(|i| amp * (i as f32 * 0.05).sin())
            .collect()
    }

    fn reference_of(samples: &[f32], rate: f64) -> Analysis {
        Analysis {
            length_seconds: samples.len() as f64 / rate,
            power_blocks: block_power(&[samples], rate),
            ..Analysis::default()
        }
    }

    #[test]
    fn rests_do_not_count_in_the_gated_level() {
        let rate = 8000.0;
        let mut x = tone(rate, 2.0, 0.5);
        let loud = gated_power(&block_power(&[&x], rate));
        x.extend(std::iter::repeat_n(0.0, 16_000));
        let with_rest = gated_power(&block_power(&[&x], rate));
        assert!((db(loud) - db(with_rest)).abs() < 0.2);
        assert!(gated_power(&block_power(&[&vec![0.0; 8000][..]], rate)) == 0.0);
    }

    #[test]
    fn a_loud_piece_comes_down_to_the_bed_and_never_passes_its_own_peak() {
        let rate = 8000.0;
        let bed = tone(rate, 4.0, 0.1);
        let reference = reference_of(&bed, rate);
        let source = tone(rate, 3.0, 0.8);
        let mut audio = vec![source.clone()];
        let mut plan = MatchPlan::default();
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &leveled(),
        );
        assert!((plan.level_gain_db + 18.0).abs() < 1.0e-6 || plan.level_gain_db < -17.0);
        assert!(peak_of(&audio) <= peak_of(&[&source[..]]) + 1.0e-6);
        // A bed only 12 dB under: lands within half a dB of it.
        let bed = tone(rate, 4.0, 0.2);
        let reference = reference_of(&bed, rate);
        let mut audio = vec![source.clone()];
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &leveled(),
        );
        let got = db(gated_power(&block_power(&[&audio[0][..]], rate)));
        let want = db(gated_power(&reference.power_blocks));
        assert!((got - want).abs() < 0.5, "got {got} want {want}");
    }

    /// A quiet clip with a few drum-like spikes: `body` tone, a spike of `spike` every 0.25 s.
    fn spiky_clip(rate: f64, seconds: f64, body: f32, spike: f32) -> Vec<f32> {
        let mut x = tone(rate, seconds, body);
        let every = (rate * 0.25) as usize;
        for i in (every / 2..x.len()).step_by(every) {
            x[i] = spike;
        }
        x
    }

    #[test]
    fn a_quiet_piece_is_raised_to_the_bed_not_held_at_its_own_peak() {
        // A full track whose peak sat at -3 dBFS stayed 5 dB under its bed
        // because the boost stopped at the source peak.
        let rate = 8000.0;
        let reference = reference_of(&tone(rate, 4.0, 0.3), rate);
        let mut audio = vec![tone(rate, 3.0, 0.1)];
        let mut plan = MatchPlan::default();
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &leveled(),
        );
        assert!(plan.level_gain_db > 8.99, "{}", plan.level_gain_db);
        assert!(!plan.level_limited && plan.level_limiter_db == 0.0);
        assert!(peak_of(&audio) > 0.25, "went past the source peak of 0.1");
    }

    #[test]
    fn peaks_over_the_ceiling_are_limited_not_clipped_and_the_loudness_still_gets_there() {
        let rate = 8000.0;
        // The source peak is 0.6 (-4.4 dBFS) and the bed is 8 dB louder by loudness: the plain
        // gain would put the spikes at +3.6 dBFS.
        let source = spiky_clip(rate, 3.0, 0.15, 0.6);
        let own = db(gated_power(&block_power(&[&source[..]], rate)));
        let reference = reference_of(&tone(rate, 4.0, 0.15 * 2.5), rate);
        let want = db(gated_power(&reference.power_blocks));
        let mut audio = vec![source];
        let mut plan = MatchPlan::default();
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &leveled(),
        );
        assert!(peak_of(&audio) <= CEILING + 1.0e-6, "{}", peak_of(&audio));
        assert!(plan.level_limiter_db > 1.0, "{}", plan.level_limiter_db);
        assert!(plan.level_limiter_db <= MAX_LIMIT_DB + 1.0e-6);
        let got = db(gated_power(&block_power(&[&audio[0][..]], rate)));
        assert!(got > own + 5.0, "own {own}, got {got}, want {want}");
        assert!((got - want).abs() < 2.0, "got {got} want {want}");
    }

    #[test]
    fn a_boost_that_would_need_more_than_the_limiter_depth_is_cut_back() {
        let rate = 8000.0;
        // Spikes 20 dB over the body: a +9 dB boost would put them 8 dB over the ceiling.
        let source = spiky_clip(rate, 3.0, 0.1, 1.0);
        let reference = reference_of(&tone(rate, 4.0, 0.5), rate);
        let mut audio = vec![source];
        let mut plan = MatchPlan::default();
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &leveled(),
        );
        assert!(plan.level_limited);
        assert!(plan.level_limiter_db <= MAX_LIMIT_DB + 0.2);
        assert!(peak_of(&audio) <= CEILING + 1.0e-6);
    }

    #[test]
    fn the_limiter_never_lets_a_sample_pass_and_leaves_quiet_audio_alone() {
        let rate = 8000.0;
        let quiet = tone(rate, 1.0, 0.5);
        let mut audio = vec![quiet.clone(), quiet.clone()];
        assert_eq!(limit(&mut audio, rate, CEILING), 0.0);
        assert_eq!(audio[0], quiet);
        let mut hot = vec![
            spiky_clip(rate, 2.0, 0.4, 2.0),
            spiky_clip(rate, 2.0, 0.4, 1.5),
        ];
        let depth = limit(&mut hot, rate, CEILING);
        assert!(depth > 5.0, "{depth}");
        assert!(peak_of(&hot) <= CEILING + 1.0e-6);
        // After a single spike the gain comes back: a second and a half later the body is where
        // it was.
        let mut one = tone(rate, 4.0, 0.4);
        let at = (rate * 0.3) as usize;
        one[at] = 2.0;
        let before = one.clone();
        let mut audio = vec![one];
        limit(&mut audio, rate, CEILING);
        let i = (rate * 2.0) as usize;
        assert!(
            (audio[0][i] / before[i] - 1.0).abs() < 0.01,
            "{} {}",
            audio[0][i],
            before[i]
        );
        // And before the spike's lookahead nothing moved.
        assert_eq!(audio[0][0], before[0]);
    }

    /// A sine at a quarter of the rate, 45 degrees off the sample grid: every sample reads 0.707
    /// of the true peak `amp`.
    fn between_the_samples(rate: f64, amp: f32) -> Vec<f32> {
        (0..rate as usize)
            .map(|i| {
                amp * (std::f32::consts::FRAC_PI_2 * i as f32 + std::f32::consts::FRAC_PI_4).sin()
            })
            .collect()
    }

    #[test]
    fn the_true_peak_counts_not_only_the_samples() {
        let rate = 8000.0;
        let x = between_the_samples(rate, 1.0);
        assert!(peak_of(&[&x[..]]) < 0.72, "{}", peak_of(&[&x[..]]));
        let tp = true_peak_of(&[&x[..]]);
        assert!((tp - 1.0).abs() < 0.03, "{tp}");
        // A signal with nothing near a peak reads as its samples.
        let quiet = tone(rate, 0.5, 0.1);
        assert!((true_peak_of(&[&quiet[..]]) - peak_of(&[&quiet[..]])).abs() < 1.0e-6);
        // A limited signal is under the ceiling between its samples too (a result that read
        // -0.1 dBFS by its samples read +0.13 dBTP).
        let mut audio = vec![between_the_samples(rate, 1.3)];
        let depth = limit(&mut audio, rate, CEILING);
        assert!(depth > 3.0 && depth < MAX_LIMIT_DB, "{depth}");
        let after = true_peak_of(&audio);
        assert!(after <= CEILING * 1.02, "{after} against {CEILING}");
        assert!(
            after > CEILING * 0.9,
            "limited no deeper than it had to: {after}"
        );
    }

    #[test]
    fn a_result_is_levelled_to_the_true_peak_ceiling_and_the_card_gets_the_figure() {
        let rate = 8000.0;
        // The bed is 5.6 dB louder than the result; the boost puts the true peak at 0.95.
        let reference = reference_of(&tone(rate, 4.0, 0.95), rate);
        let mut audio = vec![between_the_samples(rate, 0.5)];
        let mut plan = MatchPlan::default();
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &leveled(),
        );
        assert!(plan.level_gain_db > 1.0);
        assert!(plan.level_limiter_db > 0.2, "{}", plan.level_limiter_db);
        assert!(true_peak_of(&audio) <= CEILING * 1.02);
    }

    #[test]
    fn an_overshooting_render_is_brought_under_the_ceiling_even_with_level_off() {
        let rate = 8000.0;
        let reference = reference_of(&tone(rate, 4.0, 0.3), rate);
        let mut audio = vec![tone(rate, 3.0, 1.19)];
        let mut plan = MatchPlan::default();
        let options = MatchOptions {
            level: false,
            ..MatchOptions::default()
        };
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &options,
        );
        assert!(peak_of(&audio) <= CEILING + 1.0e-6);
    }

    #[test]
    fn drums_sit_under_the_bed_and_the_offset_moves_the_target() {
        let rate = 8000.0;
        let reference = reference_of(&tone(rate, 4.0, 0.2), rate);
        let source = tone(rate, 3.0, 0.2);
        let drums = Analysis {
            percussive_ratio: 0.95,
            ..Analysis::default()
        };
        let mut audio = vec![source.clone()];
        let mut plan = MatchPlan::default();
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &drums,
            &leveled(),
        );
        assert!(
            (plan.level_gain_db + 3.0).abs() < 0.1,
            "{}",
            plan.level_gain_db
        );
        let mut audio = vec![source.clone()];
        let louder = MatchOptions {
            level_offset_db: 2.0,
            ..leveled()
        };
        level_result(
            &mut audio,
            rate,
            &mut plan,
            &reference,
            &Placement::default(),
            &Analysis::default(),
            &louder,
        );
        assert!(
            (plan.level_gain_db - 2.0).abs() < 0.1,
            "{}",
            plan.level_gain_db
        );
    }
}
