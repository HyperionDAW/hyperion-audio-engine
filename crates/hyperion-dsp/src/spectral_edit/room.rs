//! Wind and room: wind rumble suppression (the level between 12 and 60 Hz, where a voice has
//! nothing, gives the wind's level in the bands above it, once it is clear that there is wind)
//! and late-reverb suppression (the reverberant tail predicted from the smoothed power a little
//! earlier, decayed by the room's reverb time, as far as the audio really holds it).

use core::f32::consts::LN_10;

use super::noise::{analyse_frames, percentile};
use super::ops::default_stft_for;
use super::repair::smooth_bins;
use super::stft::{EditWindow, StftLayout, process_frames};
use super::wind_level::{find_wind, partial_power, pitch_bins, voice_pitch};
use super::{Job, SpectralError, db_to_gain, power_to_db, smooth_step};

/// Settings of [`dewind`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DewindOptions {
    /// 0..=1: how much of the wind is removed (scales the reduction in dB).
    pub strength: f32,
    /// Upper edge of the treated band, in Hz (fading out to 1.5 times this).
    pub cutoff_hz: f64,
    /// Keep bins that stand clearly above the wind (voice and instrument partials) at once,
    /// instead of only after they have lasted a few frames, and the low partials of a voice
    /// that the wind hides.
    pub protect_harmonics: bool,
    /// Largest reduction at full strength, in dB.
    pub max_reduction_db: f32,
}

impl Default for DewindOptions {
    fn default() -> Self {
        Self {
            strength: 0.7,
            cutoff_hz: 500.0,
            protect_harmonics: true,
            max_reduction_db: 24.0,
        }
    }
}

/// The weight of a band that is full up to `cutoff` and fades out by 1.5 times it.
fn low_band_edge(hz: f64, cutoff: f64) -> f32 {
    if hz <= cutoff {
        1.0
    } else {
        1.0 - smooth_step(((hz - cutoff) / (0.5 * cutoff)) as f32)
    }
}

/// The first bin of the rumble band (bin 0 holds any DC offset).
const RUMBLE_FIRST: usize = 1;
/// Upper end of the rumble band, in Hz: below any voice's fundamental.
const RUMBLE_HZ: f64 = 60.0;
/// The wind's shape only falls from here upwards, in Hz.
const FALLING_HZ: f64 = 40.0;
/// Power added before a logarithm.
const TINY_POWER: f32 = 1.0e-12;
/// Power of the wind estimate over the measured mean, a margin for its random swings.
const WIND_MARGIN: f32 = 2.0;
/// Share of the last frame's result in the signal-to-wind ratio.
const RATIO_MEMORY: f32 = 0.95;
/// Power over the wind from which a bin counts as a partial at once.
const PARTIAL_POWER: f32 = 6.0;

/// How far the level may stand over the wind found in long frames, in dB.
const LEVEL_MARGIN_DB: f32 = 4.0;
/// Time around a frame, in seconds each way, over which the level of steady wind is averaged.
const STEADY_SECONDS: f64 = 3.0;
/// Variance of the measured level (natural logarithm of power) of a wind that is steady.
const STEADY_VARIANCE: f32 = 0.3;
/// The wind's shape is measured from the quiet end of each bin, at this percentile, ...
const SHAPE_PERCENT: usize = 15;
/// ... which lies this much under the mean (natural logarithm of power).
const SHAPE_RAISE: f32 = 0.6;
/// How far the partials of a voice stand out for its pitch to count: from the first on a
/// little, from the second on fully.
const CLEAR_PITCH: (f32, f32) = (0.5, 1.0);
/// The partials of a voice under this frequency are kept, in Hz.
const LOW_PARTIALS_HZ: f64 = 400.0;
/// Power of those partials against the ones above the wind.
const LOW_PARTIAL_POWER: f32 = 4.0;

/// The wind in one channel, as natural logarithms of power: the wind in bin `b` of frame `k`
/// is `level[k] + shape[b]`.
struct Rumble {
    level: Vec<f32>,
    shape: Vec<f32>,
}

/// Measures the wind in the frames of `power` (`width` bins each). Its level is that of the
/// rumble band, at most `limit` (one per frame); its shape is the quiet end of each bin's level
/// against it in the frames where `presence` is over 0, so that a voice, which comes and goes,
/// does not count as wind.
///
/// A level that stays about the same is averaged over some seconds, because the level of a
/// steady noise swings by itself in short frames. While a single tone stands in the rumble band
/// (a bass note, which stands out of its neighbours as wind does not) the level comes from the
/// time around it.
fn measure_rumble(
    power: &[f32],
    width: usize,
    bin_hz: f64,
    frame_seconds: f64,
    limit: &[f32],
    presence: &[f32],
    job: &Job<'_>,
) -> Result<Rumble, SpectralError> {
    let frames = power.len() / width.max(1);
    if frames == 0 {
        return Ok(Rumble {
            level: Vec::new(),
            shape: vec![0.0; width],
        });
    }
    let radius = |seconds: f64| ((seconds / frame_seconds).round() as usize).max(1);
    let near = radius(0.085);
    // The smoothed level of one bin over time.
    let track = |b: usize| -> Vec<f32> {
        (0..frames)
            .map(|k| {
                let sum: f32 = (0..=2 * near)
                    .map(|i| power[(k + i).saturating_sub(near).min(frames - 1) * width + b])
                    .sum();
                (sum / (2 * near + 1) as f32 + TINY_POWER).ln()
            })
            .collect()
    };
    let high = ((RUMBLE_HZ / bin_hz) as usize)
        .max(RUMBLE_FIRST + 2)
        .min(width - 1);
    let low: Vec<Vec<f32>> = (RUMBLE_FIRST..=high).map(track).collect();
    let count = low.len().max(1) as f32;
    let place: Vec<f32> = (0..low.len())
        .map(|i| i as f32 - 0.5 * (count - 1.0))
        .collect();
    let lever = place.iter().map(|p| p * p).sum::<f32>().max(1.0e-6);
    let mut level = Vec::with_capacity(frames);
    // 1 where no single tone stands in the band.
    let mut plain = Vec::with_capacity(frames);
    for k in 0..frames {
        let mean = low.iter().map(|l| l[k]).sum::<f32>() / count;
        // How far the band is from smooth: arithmetic over geometric mean, with the fall that
        // wind has towards high frequencies taken out first.
        let slope = (low.iter().zip(&place).map(|(l, p)| l[k] * p).sum::<f32>() / lever).min(0.0);
        let peaky = (low
            .iter()
            .zip(&place)
            .map(|(l, p)| (l[k] - mean - slope * p).exp())
            .sum::<f32>()
            / count)
            .ln();
        plain.push((1.0 - ((peaky - 0.5) / 0.5).clamp(0.0, 1.0)).max(1.0e-3));
        level.push(mean.min(limit[k]));
    }
    let level = steadied(&level, &plain, radius(STEADY_SECONDS));
    let mut windy: Vec<f32> = level
        .iter()
        .zip(presence)
        .filter(|(_, p)| **p > 0.0)
        .map(|(l, _)| *l)
        .collect();
    let least = percentile(&mut windy, 30);
    let mut shape = Vec::with_capacity(width);
    for b in 0..width {
        job.check()?;
        let mut over: Vec<f32> = track(b)
            .iter()
            .zip(level.iter().zip(presence))
            .filter(|(_, (l, p))| **p > 0.0 && **l >= least)
            .map(|(p, (l, _))| p - l)
            .collect();
        shape.push(percentile(&mut over, SHAPE_PERCENT));
    }
    smooth_bins(&mut shape, 1);
    let falling = (FALLING_HZ / bin_hz) as usize;
    for b in 0..width {
        shape[b] = (shape[b] + SHAPE_RAISE).min(1.0);
        if b > falling {
            shape[b] = shape[b].min(shape[b - 1]);
        }
    }
    Ok(Rumble { level, shape })
}

/// `level` drawn to its mean over `reach` frames each way as far as it swings no more than the
/// level of a steady noise does; `weight` says how much each frame counts.
fn steadied(level: &[f32], weight: &[f32], reach: usize) -> Vec<f32> {
    let mut sums = Vec::with_capacity(level.len() + 1);
    let mut sum = [0.0f64; 3];
    sums.push(sum);
    for (l, w) in level.iter().zip(weight) {
        let (l, w) = (f64::from(*l), f64::from(*w));
        sum[0] += w;
        sum[1] += w * l;
        sum[2] += w * l * l;
        sums.push(sum);
    }
    level
        .iter()
        .zip(weight)
        .enumerate()
        .map(|(k, (l, w))| {
            let (a, b) = (
                &sums[k.saturating_sub(reach)],
                &sums[(k + reach + 1).min(level.len())],
            );
            let all = (b[0] - a[0]).max(1.0e-9);
            let mean = (b[1] - a[1]) / all;
            let variance = ((b[2] - a[2]) / all - mean * mean).max(1.0e-9) as f32;
            let mean = mean as f32;
            let mut own = (1.0 - STEADY_VARIANCE / variance).max(0.0);
            if *l > mean {
                own *= w;
            }
            mean + own * (l - mean)
        })
        .collect()
}

/// Raises `gains` at the low partials of a voice: its pitch and strength come from its partials
/// above the wind, and `noise(b)` is the power of the wind in bin `b`. `magnitude` is the
/// spectrum with the gains applied.
fn keep_low_partials(
    gains: &mut [f32],
    magnitude: &[f32],
    bin_hz: f64,
    noise: impl Fn(usize) -> f32,
) {
    let Some((hz, stands)) = voice_pitch(magnitude, bin_hz) else {
        return;
    };
    let (from, to) = CLEAR_PITCH;
    let clear = ((stands - from) / (to - from)).clamp(0.0, 1.0);
    if clear <= 0.0 {
        return;
    }
    let power = clear * LOW_PARTIAL_POWER * partial_power(magnitude, hz, bin_hz);
    let mut partial = hz;
    while partial < LOW_PARTIALS_HZ {
        let at = partial / bin_hz;
        let first = ((at - 1.0).max(1.0)) as usize;
        for b in first..((at + 3.0) as usize).min(gains.len()) {
            let off = (b as f64 - at).abs();
            if off < 2.0 {
                // The main lobe of the window.
                let lobe = (core::f64::consts::FRAC_PI_4 * off).cos().powi(4) as f32;
                let ratio = power * lobe / noise(b).max(TINY_POWER);
                gains[b] = gains[b].max(ratio / (1.0 + ratio));
            }
        }
        partial += hz;
    }
}

/// Lowers wind noise in `audio`: the wind in every bin and frame is estimated from the
/// rumble below any voice, and the bins it covers are turned down by their ratio of signal
/// to wind, smoothed over time (Ephraim and Malah's decision-directed estimate). Audio without
/// wind stays as it is.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn dewind(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    o: &DewindOptions,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let found = find_wind(audio, sample_rate, job)?;
    if !found.any() {
        return job.report(1.0);
    }
    let layout = default_stft_for(sample_rate, 1);
    let bins = layout.bins();
    let bin_hz = layout.bin_hz(1, sample_rate);
    let last = ((o.cutoff_hz * 1.5 / bin_hz).ceil() as usize).clamp(1, bins - 1);
    let width = last + 1;
    let floor_gain = db_to_gain(-o.max_reduction_db);
    let strength = o.strength.clamp(0.0, 1.0);
    let edge: Vec<f32> = (0..width)
        .map(|b| low_band_edge(layout.bin_hz(b, sample_rate), o.cutoff_hz))
        .collect();
    job.report(0.1)?;
    let mut power: Vec<Vec<f32>> = vec![Vec::new(); audio.len()];
    analyse_frames(audio, usize::MAX, &layout, job, |ch, x| {
        power[ch].extend(x[..width].iter().map(|v| v.norm_sqr()));
    })?;
    job.report(0.2)?;
    let frame_seconds = layout.hop() as f64 / sample_rate;
    // From power per sample to the power of a bin, for a Hann window.
    let to_bin = (0.375 * layout.size() as f32).ln() + LEVEL_MARGIN_DB * 0.1 * LN_10;
    let mut wind = Vec::with_capacity(power.len());
    let mut presence = Vec::with_capacity(power.len());
    for (ch, p) in power.iter().enumerate() {
        let frames = p.len() / width;
        let mut limit = found.level_at(ch, &layout, frames);
        for l in &mut limit {
            *l += to_bin;
        }
        let there = found.presence_at(&layout, frames);
        wind.push(measure_rumble(
            p,
            width,
            bin_hz,
            frame_seconds,
            &limit,
            &there,
            job,
        )?);
        presence.push(there);
    }
    drop(power);
    job.report(0.3)?;
    // The power kept in each bin of the frame before, per channel.
    let mut kept = vec![vec![0.0f32; width]; audio.len()];
    let mut gains = vec![1.0f32; width];
    let mut magnitude = vec![0.0f32; pitch_bins(bin_hz, bins)];
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let out = job.scoped(0.3, 1.0, |job| {
        process_frames(&input, &layout, job, |ch, frame, x| {
            let (Some(&level), Some(&there)) = (wind[ch].level.get(frame), presence[ch].get(frame))
            else {
                return;
            };
            let noise = |b: usize| (level + wind[ch].shape[b]).exp();
            for b in 1..width {
                let noise = WIND_MARGIN * noise(b).max(TINY_POWER);
                let p = x[b].norm_sqr();
                let over = p / noise - 1.0;
                let mut ratio =
                    RATIO_MEMORY * kept[ch][b] / noise + (1.0 - RATIO_MEMORY) * over.max(0.0);
                if o.protect_harmonics && over + 1.0 > PARTIAL_POWER {
                    ratio = ratio.max(over);
                }
                let g = ratio / (1.0 + ratio);
                kept[ch][b] = g * g * p;
                gains[b] = g.max(floor_gain);
            }
            gains[0] = gains[1];
            if there <= 0.0 {
                return;
            }
            if o.protect_harmonics {
                for (b, m) in magnitude.iter_mut().enumerate() {
                    *m = x[b].norm() * gains.get(b).copied().unwrap_or(1.0);
                }
                keep_low_partials(&mut gains, &magnitude, bin_hz, noise);
            }
            for ((v, g), e) in x.iter_mut().zip(&gains).zip(&edge) {
                *v *= 1.0 + e * (g.powf(strength * there) - 1.0);
            }
        })
    })?;
    for (dst, src) in audio.iter_mut().zip(out) {
        *dst = src;
    }
    Ok(())
}

/// Settings of [`dereverb`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DereverbOptions {
    /// 0..=1: strength of the suppression (twice the predicted tail at 1).
    pub reduction: f32,
    /// Reverb time (T60), in seconds.
    pub reverb_seconds: f64,
    /// Reflections earlier than this are kept, in ms.
    pub early_ms: f64,
    /// Largest reduction, in dB.
    pub max_reduction_db: f32,
    /// 0..=1: smoothing of the gain over time.
    pub smoothing: f32,
    /// Strength scale below 300 Hz.
    pub low: f32,
    /// Strength scale from 500 Hz to 3 kHz.
    pub mid: f32,
    /// Strength scale above 5 kHz.
    pub high: f32,
}

impl Default for DereverbOptions {
    fn default() -> Self {
        Self {
            reduction: 0.6,
            reverb_seconds: 0.8,
            early_ms: 50.0,
            max_reduction_db: 18.0,
            smoothing: 0.5,
            low: 1.0,
            mid: 1.0,
            high: 1.0,
        }
    }
}

/// The band scale at `hz`: `low` up to 300 Hz, rising to `mid` at 500 Hz, `mid` to 3 kHz,
/// rising to `high` at 5 kHz.
fn band_scale(hz: f64, o: &DereverbOptions) -> f32 {
    let ramp = |a: f32, b: f32, t: f64| a + (b - a) * t as f32;
    match hz {
        h if h < 300.0 => o.low,
        h if h < 500.0 => ramp(o.low, o.mid, (h - 300.0) / 200.0),
        h if h < 3000.0 => o.mid,
        h if h < 5000.0 => ramp(o.mid, o.high, (h - 3000.0) / 2000.0),
        _ => o.high,
    }
}

/// Bands in which the audio is compared with the predicted tail.
const TAIL_BANDS: usize = 15;
/// Frames of decay a band needs before its tail is judged.
const TAIL_MIN_FRAMES: usize = 8;
/// [`tail_present`] looks at the fastest falls of a band: this percentage of its frames.
const FASTEST_FALLS: usize = 2;
/// How far the fastest falls stay above the predicted tail, as a power ratio: a dry band, and
/// a band that holds the whole tail. Dry sound falls by 13 to 15 dB somewhere in 53 ms, a
/// room of half a second by 8 to 11 dB, because its tail swings around the straight line.
const DRY_TO_ROOM: (f32, f32) = (0.11, 0.24);
/// A band counts as held when this part of the predicted fall in dB is missing: the first
/// sign of it, and for certain.
const HELD: (f32, f32) = (0.2, 0.5);
/// Frames until a band that fell counts as held again: a tail swings up for less than that.
const HELD_AGAIN: f32 = 24.0;
/// A band this many times as strong as it was has a new sound in it, which is held at once.
const NEW_SOUND: f32 = 4.0;

/// The band edges of [`tail_present`]: `TAIL_BANDS + 1` bins, evenly spaced in pitch.
fn tail_edges(bins: usize) -> Vec<usize> {
    let top = (bins - 1) as f64;
    (0..=TAIL_BANDS)
        .map(|i| (4.0 * (top / 4.0).powf(i as f64 / TAIL_BANDS as f64)).round() as usize)
        .collect()
}

/// How much of the predicted tail one band really holds, 0..=1. In a room the level hardly
/// falls faster than the tail; in dry sound it does, wherever a sound ends. So the frames
/// with the least level against the prediction decide, however long the notes are held.
/// `band` is the smoothed power of the band, one value per frame. 1 when the band never gets
/// quiet enough to tell.
fn tail_present(band: &[f32], delay_frames: usize, decay: f32) -> f32 {
    let peak = band.iter().copied().fold(0.0f32, f32::max);
    let floor = percentile(&mut band.to_vec(), 5);
    // Near the noise floor the noise would pass for a tail.
    let gate = (1.0e-5 * peak).max(30.0 * floor);
    let mut share: Vec<f32> = band
        .iter()
        .zip(band.iter().skip(delay_frames))
        .filter(|(before, _)| **before > gate)
        .map(|(before, now)| now / (decay * before).max(1.0e-20))
        .collect();
    if share.len() < TAIL_MIN_FRAMES {
        return 1.0;
    }
    let (dry, room) = DRY_TO_ROOM;
    ((percentile(&mut share, FASTEST_FALLS) - dry) / (room - dry)).clamp(0.0, 1.0)
}

/// Turns the smoothed power of one band, one value per frame, into the part of the predicted
/// tail to take from each frame, 0..=1: nothing while the band is held. A held note is not a
/// tail, however loud it was `delay_frames` ago; it falls slower than the room.
fn open_to_tail(band: &mut [f32], delay_frames: usize, decay: f32) {
    let (from, full) = (decay.powf(-HELD.0), decay.powf(-HELD.1));
    let mut held = 1.0f32;
    let mut before = vec![0.0f32; delay_frames];
    for (f, level) in band.iter_mut().enumerate() {
        let old = core::mem::replace(&mut before[f % delay_frames], *level);
        let over = *level / (decay * old).max(1.0e-20);
        held = if f < delay_frames || over * decay > NEW_SOUND {
            1.0
        } else {
            let now = ((over - from) / (full - from).max(1.0e-6)).clamp(0.0, 1.0);
            now.min(held + 1.0 / HELD_AGAIN)
        };
        *level = 1.0 - held;
    }
}

/// Lowers the late reverberation in `audio`. The predicted tail is scaled by how much of it
/// is really there after the sounds end, so dry sound stays as it is, and held notes keep
/// their level.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn dereverb(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    o: &DereverbOptions,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let layout = default_stft_for(sample_rate, 0);
    let bins = layout.bins();
    let hop = layout.hop() as f64;
    let delay_frames = ((o.early_ms * 0.001 * sample_rate / hop).round() as usize).max(1);
    let rate = 3.0 * core::f64::consts::LN_10 / o.reverb_seconds.max(0.01);
    let decay = (-2.0 * rate * delay_frames as f64 * hop / sample_rate).exp() as f32;
    let beta = 2.0 * o.reduction.clamp(0.0, 1.0);
    let floor_gain = db_to_gain(-o.max_reduction_db);
    let smoothing = o.smoothing.clamp(0.0, 1.0);
    let edges = tail_edges(bins);
    let mut bands = vec![vec![Vec::new(); TAIL_BANDS]; audio.len()];
    let mut smoothed = vec![0.0f32; bins];
    let mut channel = 0;
    analyse_frames(audio, usize::MAX, &layout, job, |ch, x| {
        if ch != channel {
            channel = ch;
            smoothed.fill(0.0);
        }
        for (s, v) in smoothed.iter_mut().zip(x) {
            *s = 0.5 * (*s + v.norm_sqr());
        }
        for (band, e) in bands[ch].iter_mut().zip(edges.windows(2)) {
            let part = &smoothed[e[0]..=e[1]];
            band.push(part.iter().sum::<f32>() / part.len() as f32);
        }
    })?;
    job.report(0.25)?;
    // Values of the bands reach the bins in straight lines between the band centres: for every
    // bin the upper band, and its part.
    let centre = |i: usize| 0.5 * (edges[i] + edges[i + 1]) as f32;
    let between: Vec<(usize, f32)> = (0..bins)
        .map(|b| {
            let x = b as f32;
            let i = (1..TAIL_BANDS - 1)
                .find(|&i| x < centre(i))
                .unwrap_or(TAIL_BANDS - 1);
            let t = (x - centre(i - 1)) / (centre(i) - centre(i - 1)).max(1.0);
            (i, t.clamp(0.0, 1.0))
        })
        .collect();
    let at_bin = |v: &[f32; TAIL_BANDS], (i, t): (usize, f32)| v[i - 1] + t * (v[i] - v[i - 1]);
    // Per channel and bin: the band's setting times the share of the tail that is there.
    let mut scale: Vec<Vec<f32>> = Vec::with_capacity(audio.len());
    for bands in &mut bands {
        let mut there = [0.0f32; TAIL_BANDS];
        for (there, band) in there.iter_mut().zip(bands.iter_mut()) {
            *there = tail_present(band, delay_frames, decay);
            open_to_tail(band, delay_frames, decay);
        }
        scale.push(
            between
                .iter()
                .enumerate()
                .map(|(b, at)| at_bin(&there, *at) * band_scale(layout.bin_hz(b, sample_rate), o))
                .collect(),
        );
    }
    struct State {
        /// Smoothed power `delay_frames` frames ago, one row per frame of delay.
        history: Vec<Vec<f32>>,
        slot: usize,
        smoothed: Vec<f32>,
        gain: Vec<f32>,
    }
    let mut states: Vec<State> = (0..audio.len())
        .map(|_| State {
            history: vec![vec![0.0; bins]; delay_frames],
            slot: 0,
            smoothed: vec![0.0; bins],
            gain: vec![1.0; bins],
        })
        .collect();
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let out = job.scoped(0.25, 1.0, |job| {
        process_frames(&input, &layout, job, |ch, frame, x| {
            let st = &mut states[ch];
            let old = &mut st.history[st.slot];
            let open = core::array::from_fn(|i| bands[ch][i].get(frame).map_or(1.0, |v| *v));
            for b in 0..bins {
                let p = x[b].norm_sqr();
                st.smoothed[b] = 0.5 * (st.smoothed[b] + p);
                let tail = decay * old[b] * scale[ch][b] * at_bin(&open, between[b]);
                let wanted = (1.0 - beta * tail / p.max(1.0e-20)).max(floor_gain);
                let target = wanted.clamp(0.0, 1.0).sqrt();
                let keep = if target < st.gain[b] {
                    0.5 * smoothing
                } else {
                    0.8 * smoothing
                };
                st.gain[b] = st.gain[b] * keep + target * (1.0 - keep);
                old[b] = st.smoothed[b];
                x[b] *= st.gain[b];
            }
            st.slot = (st.slot + 1) % delay_frames;
        })
    })?;
    for (dst, src) in audio.iter_mut().zip(out) {
        *dst = src;
    }
    Ok(())
}

/// Centres of the octaves in which the room is read, in Hz.
const ROOM_OCTAVES: [f64; 4] = [250.0, 500.0, 1000.0, 2000.0];
/// The room is read from the fall of the level between these two times after a frame, in
/// seconds: by the first the sound itself has ended. The second pair is for falls that the
/// noise covers before the end of the first.
const FALLS_FROM_TO: [(f64, f64); 2] = [(0.1, 0.3), (0.08, 0.2)];
/// When the noise covers both, the fall within this time still tells the longest time the room
/// can have, in seconds.
const FIRST_FALL: f64 = 0.04;
/// Falls count that start within this many dB of the loud frames ...
const NEAR_LOUD_DB: f32 = 25.0;
/// ... and this many dB above the quiet ones.
const ABOVE_QUIET_DB: f32 = 20.0;
/// A fall that ends less than this many dB above the quiet frames ends in the noise.
const COVERED_DB: f32 = 8.0;
/// Fewer falls than this say nothing.
const FEWEST_FALLS: usize = 30;

/// Estimates the reverb time (T60, seconds, 0.1..=8) of `audio`. However suddenly a sound
/// stops, in a room its level falls no faster than the room lets it; so the fastest falls
/// tell the room, and notes and syllables that end slowly do not. Dry sound gives about 0.1 s.
/// `None` when the level never falls far enough to say anything (a steady sound, silence).
///
/// # Errors
/// Cancellation and STFT errors.
pub fn estimate_reverb_time(
    audio: &[Vec<f32>],
    sample_rate: f64,
    job: &Job<'_>,
) -> Result<Option<f64>, SpectralError> {
    let (octaves, frame_seconds) = octave_energies(audio, sample_rate, job)?;
    let mut times: Vec<f64> = octaves
        .iter()
        .filter_map(|energy| time_of_falls(energy, frame_seconds))
        .collect();
    times.sort_by(f64::total_cmp);
    let middle = times.len() / 2;
    Ok(match times.len() {
        0 => None,
        n if n.is_multiple_of(2) => Some(f64::midpoint(times[middle - 1], times[middle])),
        _ => Some(times[middle]),
    }
    .map(|t60| t60.clamp(0.1, 8.0)))
}

/// The energy of every short frame of `audio` in each of [`ROOM_OCTAVES`], all channels
/// together, and the time between frames in seconds.
fn octave_energies(
    audio: &[Vec<f32>],
    sample_rate: f64,
    job: &Job<'_>,
) -> Result<([Vec<f64>; 4], f64), SpectralError> {
    // 1,024 samples at 48 kHz, about as long at any other rate.
    let order = (10.0 + (sample_rate / 48_000.0).log2()).round().max(0.0) as u32;
    let layout = StftLayout::for_resolution(order, 4, EditWindow::Hann);
    let bin = |hz: f64| {
        let bin = (hz * layout.size() as f64 / sample_rate).ceil() as usize;
        bin.min(layout.bins())
    };
    let half = core::f64::consts::SQRT_2;
    let bins = ROOM_OCTAVES.map(|centre| bin(centre / half)..bin(centre * half));
    let mut octaves: [Vec<f64>; 4] = Default::default();
    let (mut channel, mut frame) = (usize::MAX, 0usize);
    analyse_frames(audio, usize::MAX, &layout, job, |ch, x| {
        if ch != channel {
            (channel, frame) = (ch, 0);
        }
        for (octave, bins) in octaves.iter_mut().zip(&bins) {
            let energy: f64 = x[bins.clone()]
                .iter()
                .map(|v| f64::from(v.norm_sqr()))
                .sum();
            match octave.get_mut(frame) {
                Some(sum) => *sum += energy,
                None => octave.push(energy),
            }
        }
        frame += 1;
    })?;
    Ok((octaves, layout.hop() as f64 / sample_rate))
}

/// The reverb time that the fastest falls of one octave tell, in seconds, or the longest that
/// they allow when they end in the noise.
fn time_of_falls(energy: &[f64], frame_seconds: f64) -> Option<f64> {
    let level: Vec<f32> = (0..energy.len())
        .map(|k| {
            let near = &energy[k.saturating_sub(1)..(k + 2).min(energy.len())];
            let mean = near.iter().sum::<f64>() / near.len() as f64;
            power_to_db(mean as f32, -160.0)
        })
        .collect();
    let mut sorted = level.clone();
    let quiet = percentile(&mut sorted, 3);
    let from = (percentile(&mut sorted, 95) - NEAR_LOUD_DB).max(quiet + ABOVE_QUIET_DB);
    let frames = |seconds: f64| (seconds / frame_seconds).round() as usize;
    // How far the level falls within `after` frames in the fastest falls.
    let fastest = |starts: &[usize], after: usize| {
        let mut falls: Vec<f32> = starts
            .iter()
            .map(|k| level[*k] - level[k + after])
            .collect();
        percentile(&mut falls, 97)
    };
    let mut longest = None;
    for (first, last) in FALLS_FROM_TO {
        let (first, last) = (frames(first), frames(last));
        let starts: Vec<usize> = (0..level.len().saturating_sub(last))
            .filter(|k| level[*k] > from)
            .collect();
        if starts.len() < FEWEST_FALLS {
            return None;
        }
        let (early, late) = (fastest(&starts, first), fastest(&starts, last));
        let mut ends: Vec<f32> = starts
            .iter()
            .filter(|k| level[**k] - level[**k + last] >= late - 3.0)
            .map(|k| level[k + last])
            .collect();
        if percentile(&mut ends, 50) >= quiet + COVERED_DB {
            let speed = f64::from(late - early) / ((last - first) as f64 * frame_seconds);
            return (speed > 3.0).then(|| 60.0 / speed);
        }
        let first = frames(FIRST_FALL).max(1);
        let speed = f64::from(fastest(&starts, first)) / (first as f64 * frame_seconds);
        longest = Some(60.0 / speed.max(1.0));
    }
    longest
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;

    const SR: f64 = 48_000.0;

    fn band_energy(x: &[f32], lo: f64, hi: f64) -> f32 {
        let layout = default_stft_for(SR, 0);
        let mut sum = 0.0f32;
        analyse_frames(&[x.to_vec()], usize::MAX, &layout, &Job::new(), |_, s| {
            for (b, v) in s.iter().enumerate() {
                let f = layout.bin_hz(b, SR);
                if f >= lo && f < hi {
                    sum += v.norm_sqr();
                }
            }
        })
        .unwrap();
        sum
    }

    /// A decaying noise burst every half second, with reverb time `t60`.
    fn reverberant(t60: f64, seconds: f64) -> Vec<f32> {
        let mut r = XorShift32::new(5);
        let n = (seconds * SR) as usize;
        let k = 3.0 * core::f64::consts::LN_10 / t60;
        (0..n)
            .map(|i| {
                let t = (i % (SR as usize)) as f64 / SR;
                (0.5 * (-k * t).exp()) as f32 * r.next_bipolar()
            })
            .collect()
    }

    #[test]
    fn the_reverb_time_of_free_decays_is_measured() {
        let x = reverberant(0.6, 4.0);
        let t = estimate_reverb_time(&[x], SR, &Job::new())
            .unwrap()
            .unwrap();
        assert!((t - 0.6).abs() < 0.12, "{t}");
        let steady = vec![vec![0.1f32; 48_000]];
        assert_eq!(
            estimate_reverb_time(&steady, SR, &Job::new()).unwrap(),
            None
        );
    }

    #[test]
    fn dry_syllables_and_chords_have_next_to_no_room() {
        for (name, dry) in [
            ("syllables", voice()),
            ("chords", dry_chords(0.5, 0.5)),
            ("long chords", dry_chords(0.95, 1.0)),
        ] {
            let t = estimate_reverb_time(&[dry], SR, &Job::new()).unwrap();
            assert!(t.is_none_or(|t| t < 0.25), "{name}: {t:?}");
        }
    }

    #[test]
    fn a_room_is_read_through_noise_and_dry_sound_in_noise_is_still_dry() {
        // Noise 40 dB under the loudest moment.
        let noisy = |mut x: Vec<f32>| {
            let mut r = XorShift32::new(77);
            x.iter_mut().for_each(|v| *v += 0.005 * r.next_bipolar());
            x
        };
        for t60 in [0.5, 1.0, 1.5] {
            let x = noisy(reverberant(t60, 6.0));
            let t = estimate_reverb_time(&[x], SR, &Job::new())
                .unwrap()
                .unwrap();
            assert!((t / t60).ln().abs() < 1.35f64.ln(), "{t60}: {t}");
        }
        let dry = noisy(dry_chords(0.45, 0.5));
        let t = estimate_reverb_time(&[dry], SR, &Job::new()).unwrap();
        assert!(t.is_none_or(|t| t < 0.35), "{t:?}");
    }

    #[test]
    fn the_room_is_the_same_at_every_sample_rate() {
        for rate in [22_050.0, 44_100.0, 96_000.0, 192_000.0] {
            let mut r = XorShift32::new(5);
            let k = 3.0 * core::f64::consts::LN_10 / 0.8;
            let x: Vec<f32> = (0..(4.0 * rate) as usize)
                .map(|i| {
                    let t = (i as f64 / rate).fract();
                    (0.5 * (-k * t).exp()) as f32 * r.next_bipolar()
                })
                .collect();
            let t = estimate_reverb_time(&[x], rate, &Job::new())
                .unwrap()
                .unwrap();
            assert!((t - 0.8).abs() < 0.2, "{rate}: {t}");
        }
    }

    #[test]
    fn the_tail_goes_down_more_than_the_onset() {
        let x = reverberant(1.0, 2.0);
        let mut audio = vec![x.clone()];
        let o = DereverbOptions {
            reverb_seconds: 1.0,
            ..DereverbOptions::default()
        };
        dereverb(&mut audio, SR, &o, &mut Job::new()).unwrap();
        let onset = 48_000..50_400;
        let tail = 62_400..72_000;
        let kept_onset = band_energy(&audio[0][onset.clone()], 0.0, 24_000.0)
            / band_energy(&x[onset], 0.0, 24_000.0);
        let kept_tail = band_energy(&audio[0][tail.clone()], 0.0, 24_000.0)
            / band_energy(&x[tail], 0.0, 24_000.0);
        assert!(
            kept_tail < 0.6 * kept_onset,
            "onset {kept_onset} tail {kept_tail}"
        );
        assert!(kept_onset > 0.5, "{kept_onset}");
    }

    #[test]
    fn wind_rumble_goes_and_a_steady_tone_stays() {
        let mut r = XorShift32::new(9);
        // Gusty low noise: white noise through a one-pole low-pass, level swinging.
        let mut lp = 0.0f32;
        let n = 4 * SR as usize;
        let tone: Vec<f32> = (0..n)
            .map(|i| 0.2 * (core::f64::consts::TAU * 220.0 * i as f64 / SR).sin() as f32)
            .collect();
        let wind: Vec<f32> = (0..n)
            .map(|i| {
                lp += 0.02 * (r.next_bipolar() - lp);
                let gust = 1.0 + 0.9 * (core::f64::consts::TAU * 0.7 * i as f64 / SR).sin() as f32;
                3.0 * lp * gust
            })
            .collect();
        let x: Vec<f32> = tone.iter().zip(&wind).map(|(a, b)| a + b).collect();
        let mut audio = vec![x.clone()];
        dewind(&mut audio, SR, &DewindOptions::default(), &mut Job::new()).unwrap();
        let span = 96_000..192_000;
        let removed: Vec<f32> = x[span.clone()]
            .iter()
            .zip(&audio[0][span.clone()])
            .map(|(a, b)| a - b)
            .collect();
        let wind_energy = band_energy(&wind[span.clone()], 20.0, 150.0);
        let left = band_energy(&audio[0][span.clone()], 20.0, 150.0);
        assert!(left < 0.6 * wind_energy, "{left} of {wind_energy}");
        let tone_before = band_energy(&tone[span.clone()], 210.0, 230.0);
        let tone_after = band_energy(&audio[0][span], 210.0, 230.0);
        assert!(
            tone_after > 0.6 * tone_before,
            "{tone_after} of {tone_before}"
        );
        assert!(removed.iter().any(|v| v.abs() > 1e-3));
    }

    /// Four seconds of a voice-like sound: twelve gliding harmonics of 120 Hz in syllables.
    fn voice() -> Vec<f32> {
        let tau = core::f64::consts::TAU;
        let mut phase = 0.0f64;
        (0..4 * SR as usize)
            .map(|i| {
                let t = i as f64 / SR;
                phase += tau * (120.0 + 6.0 * (tau * 0.8 * t).sin()) / SR;
                let syllable = (tau * 2.0 * t).sin().max(0.0).sqrt();
                let v: f64 = (1..=12)
                    .map(|h| (f64::from(h) * phase).sin() / f64::from(h))
                    .sum();
                (0.15 * syllable * v) as f32
            })
            .collect()
    }

    /// Four seconds of gusty low noise.
    fn gusts() -> Vec<f32> {
        let mut r = XorShift32::new(23);
        let mut lp = 0.0f32;
        (0..4 * SR as usize)
            .map(|i| {
                lp += 0.02 * (r.next_bipolar() - lp);
                let gust = 1.0 + 0.9 * (core::f64::consts::TAU * 0.7 * i as f64 / SR).sin() as f32;
                3.0 * lp * gust
            })
            .collect()
    }

    /// The energy of `got - want` against that of `want`, in dB.
    fn error_db(want: &[f32], got: &[f32]) -> f32 {
        let energy: f32 = want.iter().map(|v| v * v).sum();
        let error: f32 = want.iter().zip(got).map(|(a, b)| (a - b) * (a - b)).sum();
        10.0 * (error / energy + 1.0e-12).log10()
    }

    fn dewound(x: &[f32], o: &DewindOptions) -> Vec<f32> {
        let mut audio = vec![x.to_vec()];
        dewind(&mut audio, SR, o, &mut Job::new()).unwrap();
        audio.remove(0)
    }

    #[test]
    fn a_voice_under_wind_comes_out_closer_to_the_clean_voice() {
        let clean = voice();
        let x: Vec<f32> = clean.iter().zip(gusts()).map(|(a, b)| a + b).collect();
        let before = error_db(&clean, &x);
        let after = error_db(&clean, &dewound(&x, &DewindOptions::default()));
        assert!(after < before - 4.0, "{before} -> {after}");
    }

    #[test]
    fn sound_without_wind_is_left_alone() {
        let strong = DewindOptions {
            strength: 1.0,
            cutoff_hz: 800.0,
            max_reduction_db: 40.0,
            ..DewindOptions::default()
        };
        let clean = voice();
        // A kick drum on every half second: low, but not lasting.
        let kick: Vec<f32> = (0..4 * SR as usize)
            .map(|i| {
                let t = (i % (SR as usize / 2)) as f64 / SR;
                let v = (core::f64::consts::TAU * 55.0 * t).sin() * (-t / 0.08).exp();
                (0.5 * v) as f32
            })
            .collect();
        for o in [DewindOptions::default(), strong] {
            let voice_error = error_db(&clean, &dewound(&clean, &o));
            assert!(voice_error < -30.0, "{voice_error}");
            let kick_error = error_db(&kick, &dewound(&kick, &o));
            assert!(kick_error < -25.0, "{kick_error}");
        }
    }

    /// Four seconds of bass notes, one every half second, with a bass drum on each.
    fn bass_and_drums() -> Vec<f32> {
        let tau = core::f64::consts::TAU;
        (0..4 * SR as usize)
            .map(|i| {
                let t = (i % (SR as usize / 2)) as f64 / SR;
                let hz = [41.2, 55.0, 49.0, 61.7][(i / (SR as usize / 2)) % 4];
                let note: f64 = (1..6)
                    .map(f64::from)
                    .map(|h| (tau * h * hz * t).sin() / h)
                    .sum();
                let drum = (tau * (45.0 * t + 2.0 * (1.0 - (-30.0 * t).exp()))).sin();
                let note = 0.3 * note * (-3.0 * t).exp() * (200.0 * t).min(1.0);
                (note + 0.6 * drum * (-6.0 * t).exp()) as f32
            })
            .collect()
    }

    #[test]
    fn bass_notes_and_long_bass_drums_stay_exactly_as_they_are() {
        let x = bass_and_drums();
        assert!(dewound(&x, &DewindOptions::default()) == x);
    }

    /// How much of `clean` is in `got` between 60 and 290 Hz, as a gain in dB.
    fn low_part_kept_db(clean: &[f32], got: &[f32]) -> f32 {
        let layout = default_stft_for(SR, 1);
        let bins = (60.0 / layout.bin_hz(1, SR)) as usize..(290.0 / layout.bin_hz(1, SR)) as usize;
        let mut spectra = [Vec::new(), Vec::new()];
        let both = [clean.to_vec(), got.to_vec()];
        analyse_frames(&both, usize::MAX, &layout, &Job::new(), |ch, x| {
            spectra[ch].extend_from_slice(&x[bins.clone()]);
        })
        .unwrap();
        let [a, b] = &spectra;
        let shared: f32 = a.iter().zip(b).map(|(a, b)| (b * a.conj()).re).sum();
        let own: f32 = a.iter().map(|v| v.norm_sqr()).sum();
        20.0 * (shared / own).max(1.0e-6).log10()
    }

    #[test]
    fn the_lowest_partials_of_a_voice_stay_when_wind_covers_them() {
        // Sixteen gliding partials of 120 Hz, all equally strong, in syllables.
        let tau = core::f64::consts::TAU;
        let mut phase = 0.0f64;
        let clean: Vec<f32> = (0..4 * SR as usize)
            .map(|i| {
                let t = i as f64 / SR;
                phase += tau * (120.0 + 6.0 * (tau * 0.8 * t).sin()) / SR;
                let syllable = (tau * 2.0 * t).sin().max(0.0).sqrt();
                let v: f64 = (1..=16).map(|h| (f64::from(h) * phase).sin()).sum();
                (0.04 * syllable * v) as f32
            })
            .collect();
        let x: Vec<f32> = clean
            .iter()
            .zip(gusts())
            .map(|(a, b)| a + 0.3 * b)
            .collect();
        let y = dewound(&x, &DewindOptions::default());
        let kept = low_part_kept_db(&clean, &y);
        assert!(kept > -5.0, "{kept}");
        let (before, after) = (error_db(&clean, &x), error_db(&clean, &y));
        assert!(after < before - 5.0, "{before} -> {after}");
    }

    #[test]
    fn silence_and_very_short_audio_pass_through() {
        for x in [Vec::<f32>::new(), vec![0.0; 48_000], vec![0.1; 100]] {
            let y = dewound(&x, &DewindOptions::default());
            assert_eq!(x.len(), y.len());
            assert!(y.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn dry_syllables_are_not_taken_for_reverberation() {
        let x = voice();
        let mut audio = vec![x.clone()];
        dereverb(&mut audio, SR, &DereverbOptions::default(), &mut Job::new()).unwrap();
        let error = error_db(&x, &audio[0]);
        assert!(error < -30.0, "{error}");
    }

    /// Chords of three voices with eight partials each, one every `step` seconds, that stop
    /// within 20 ms after `length` seconds.
    fn dry_chords(length: f64, step: f64) -> Vec<f32> {
        let tau = core::f64::consts::TAU;
        (0..4 * SR as usize)
            .map(|i| {
                let t = i as f64 / SR;
                let chord = (t / step) as usize;
                let at = t - chord as f64 * step;
                let shape = (at / 0.005).min((length - at) / 0.02).clamp(0.0, 1.0);
                let root = [220.0, 277.18, 329.63, 246.94][chord % 4];
                let sum: f64 = [1.0, 1.26, 1.498]
                    .iter()
                    .flat_map(|v| (1..=8).map(move |h| (v * f64::from(h), f64::from(h))))
                    .map(|(ratio, h)| (tau * root * ratio * at).sin() / h)
                    .sum();
                (0.06 * shape * sum) as f32
            })
            .collect()
    }

    #[test]
    fn held_notes_keep_their_level_without_a_room() {
        // Chords with a gap after each, and chords that follow each other without one.
        for (length, step) in [(0.45, 0.5), (0.5, 0.5), (0.95, 1.0)] {
            let x = dry_chords(length, step);
            let mut audio = vec![x.clone()];
            dereverb(&mut audio, SR, &DereverbOptions::default(), &mut Job::new()).unwrap();
            let error = error_db(&x, &audio[0]);
            assert!(error < -20.0, "{length} s every {step} s: {error}");
        }
    }

    #[test]
    fn a_long_room_with_a_jittery_tail_can_be_measured() {
        // Low-passed noise: its level swings by more than a frame of the decay.
        for t60 in [1.2, 1.6] {
            let mut lp = 0.0f32;
            let mut r = XorShift32::new(5);
            let rate = 3.0 * core::f64::consts::LN_10 / t60;
            let x: Vec<f32> = (0..4 * SR as usize)
                .map(|i| {
                    lp += 0.05 * (r.next_bipolar() - lp);
                    let t = (i % (SR as usize)) as f64 / SR;
                    0.5 * lp * (-rate * t).exp() as f32
                })
                .collect();
            let t = estimate_reverb_time(&[x], SR, &Job::new())
                .unwrap()
                .unwrap();
            assert!((t / t60 - 1.0).abs() < 0.2, "{t} for {t60}");
        }
        // Steady sound still has no decay to measure.
        let steady = vec![vec![0.1f32; 48_000]];
        assert_eq!(
            estimate_reverb_time(&steady, SR, &Job::new()).unwrap(),
            None
        );
    }
}
