//! What a mouth sound is like: the shape of the sound in three short windows after its
//! start, read by a small network. The weights in `weights.rs` were fitted on the Amateur
//! Vocal Percussion Dataset (Alejandro Delgado, CC BY 4.0; see `THIRD-PARTY-LICENSES.txt`).

use hyperion_dsp::spectral::InPlaceFft;

#[rustfmt::skip]
#[allow(clippy::unreadable_literal, reason = "generated numbers")]
mod weights;

/// Numbers that describe one sound.
pub const FEATURES: usize = 25;
/// Upper edges of the bands, Hz; the last one runs to the top.
const BANDS: [f64; 7] = [150.0, 300.0, 600.0, 1200.0, 2400.0, 4800.0, 9600.0];

struct Window {
    shares: [f32; 8],
    centroid: f32,
    level: f32,
}

fn window(fft: &mut InPlaceFft, size: usize, x: &[f32], rate: f64, from: f64, to: f64) -> Window {
    let index = |t: f64| ((t.max(0.0) * rate) as usize).min(x.len());
    let part = &x[index(from)..index(to)];
    let part = &part[..part.len().min(size)];
    let n = part.len().max(16);
    let mut buffer = vec![0.0_f32; size * 2];
    for (i, (out, &s)) in buffer.iter_mut().zip(part).enumerate() {
        *out = s * (0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (n - 1) as f32).cos());
    }
    fft.magnitudes_in_place(&mut buffer, true);
    let bin_hz = rate / size as f64;
    let mut bands = [0.0_f64; 8];
    let (mut total, mut weighted) = (1.0e-12_f64, 0.0_f64);
    for (b, &m) in buffer[..size / 2].iter().enumerate() {
        let hz = b as f64 * bin_hz;
        let p = f64::from(m) * f64::from(m);
        total += p;
        weighted += p * hz;
        bands[BANDS.iter().position(|&edge| hz < edge).unwrap_or(7)] += p;
    }
    Window {
        shares: bands.map(|v| (v / total) as f32),
        centroid: (weighted / total).max(50.0).log2() as f32,
        level: (total / n as f64 + 1.0e-12).log10() as f32,
    }
}

/// The description of the sound that starts at `seconds`.
#[must_use]
pub fn features(x: &[f32], rate: f64, seconds: f64) -> [f32; FEATURES] {
    let mut out = [0.0; FEATURES];
    let order: u32 = if rate > 60_000.0 { 13 } else { 12 };
    let Ok(mut fft) = InPlaceFft::new(order) else {
        return out;
    };
    let size = 1_usize << order;
    let mut look =
        |from: f64, to: f64| window(&mut fft, size, x, rate, seconds + from, seconds + to);
    let head = look(-0.005, 0.020);
    let body = look(0.020, 0.060);
    let late = look(0.060, 0.120);
    out[..8].copy_from_slice(&head.shares);
    out[8..16].copy_from_slice(&body.shares);
    out[16] = head.centroid;
    out[17] = body.centroid;
    out[18] = late.centroid;
    out[19] = body.level - head.level;
    out[20] = late.level - head.level;

    let from = ((seconds.max(0.0) * rate) as usize).min(x.len());
    let cut = &x[from..(from + (0.3 * rate) as usize).min(x.len())];
    let step = ((0.005 * rate) as usize).max(1);
    let levels: Vec<f32> = cut
        .chunks_exact(step)
        .map(|c| (c.iter().map(|v| v * v).sum::<f32>() / step as f32).sqrt())
        .collect();
    let (peak, top) =
        levels.iter().enumerate().fold(
            (0, 0.0_f32),
            |best, (i, &v)| if v > best.1 { (i, v) } else { best },
        );
    let tail = levels
        .iter()
        .skip(peak)
        .position(|&v| v < top * 0.2)
        .unwrap_or(levels.len().saturating_sub(peak));
    out[21] = tail as f32 * 0.005;
    out[22] = peak as f32 * 0.005;
    // Sign changes per sample as at 44.1 kHz.
    let crossings = |a: f64, b: f64| {
        let index = |t: f64| ((t * rate) as usize).min(cut.len());
        let part = &cut[index(a)..index(b)];
        let turns = part
            .windows(2)
            .filter(|w| w[0].is_sign_negative() != w[1].is_sign_negative())
            .count();
        (turns as f64 / part.len().max(1) as f64 * rate / 44_100.0) as f32
    };
    out[23] = crossings(0.0, 0.06);
    out[24] = crossings(0.03, 0.09);
    out
}

/// How much a sound with these `features` is a kick, a snare and a hat; the largest wins.
pub(super) fn scores(features: &[f32; FEATURES]) -> [f32; 3] {
    let x: [f32; FEATURES] =
        std::array::from_fn(|i| (features[i] - weights::MEAN[i]) / weights::SCALE[i]);
    let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f32>();
    let hidden: [f32; 16] =
        std::array::from_fn(|n| (dot(&weights::HIDDEN[n], &x) + weights::HIDDEN_BIAS[n]).max(0.0));
    std::array::from_fn(|c| dot(&weights::OUTPUT[c], &hidden) + weights::OUTPUT_BIAS[c])
}
