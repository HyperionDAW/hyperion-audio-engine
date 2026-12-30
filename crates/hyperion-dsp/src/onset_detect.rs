//! Hit times of a clip: the onset search behind the arrangement's "Groove >" match (the old
//! Analysis).

/// Hit times (seconds from the first frame) in `channels` at `rate`: an energy envelope in
/// ~5.8 ms hops, the rise in dB over the three hops before (silence before the region), peaks
/// above an adaptive threshold (local mean over ~0.35 s times 1.8 plus 1.5 dB, at least 3 dB),
/// no quieter than 45 dB under the loudest hop, at least 60 ms apart.
#[must_use]
pub fn detect_onsets(channels: &[&[f32]], rate: f64) -> Vec<f64> {
    let frames = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    if frames < 1024 || rate <= 0.0 || channels.is_empty() {
        return Vec::new();
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a hop of a few hundred frames"
    )]
    let hop = ((rate * 0.0058).round() as usize).max(64);
    let energy: Vec<f64> = (0..frames)
        .step_by(hop)
        .map(|first| {
            let last = (first + hop).min(frames);
            let sum: f64 = channels
                .iter()
                .flat_map(|c| &c[first..last])
                .map(|&s| f64::from(s) * f64::from(s))
                .sum();
            #[allow(clippy::cast_precision_loss)]
            let count = ((last - first) * channels.len()).max(1) as f64;
            10.0 * (sum / count + 1.0e-10).log10()
        })
        .collect();
    if energy.len() < 8 {
        return Vec::new();
    }
    let at = |i: usize, back: usize| i.checked_sub(back).map_or(-100.0, |k| energy[k]);
    let flux: Vec<f64> = (0..energy.len())
        .map(|i| (energy[i] - (at(i, 1) + at(i, 2) + at(i, 3)) / 3.0).max(0.0))
        .collect();
    let peak_energy = energy.iter().copied().fold(-100.0, f64::max);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a gap of a few hops"
    )]
    let min_gap = ((0.060 * rate / hop as f64).round() as usize).max(1);
    let mut onsets = Vec::new();
    let mut last: Option<usize> = None;
    for i in 0..flux.len() - 1 {
        let from = i.saturating_sub(30);
        let to = (i + 30).min(flux.len());
        #[allow(clippy::cast_precision_loss)]
        let local = flux[from..to].iter().sum::<f64>() / (to - from).max(1) as f64;
        let peak = (i == 0 || flux[i] >= flux[i - 1]) && flux[i] > flux[i + 1];
        let loud = energy[i] > peak_energy - 45.0;
        let spaced = last.is_none_or(|l| i - l >= min_gap);
        if peak && loud && spaced && flux[i] > (local * 1.8 + 1.5).max(3.0) {
            #[allow(clippy::cast_precision_loss)]
            onsets.push((i * hop) as f64 / rate);
            last = Some(i);
        }
    }
    onsets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks_are_found_where_they_start() {
        let rate = 48_000.0;
        let mut samples = vec![0.0f32; 48_000];
        for start in [4_800usize, 16_800, 28_800] {
            for (k, s) in samples[start..start + 2_000].iter_mut().enumerate() {
                #[allow(clippy::cast_precision_loss)]
                let t = k as f32 / 2_000.0;
                *s = 0.8 * (1.0 - t);
            }
        }
        let onsets = detect_onsets(&[&samples], rate);
        assert_eq!(onsets.len(), 3, "{onsets:?}");
        for (found, want) in onsets.iter().zip([0.1, 0.35, 0.6]) {
            assert!((found - want).abs() < 0.007, "{found} vs {want}");
        }
    }
}
