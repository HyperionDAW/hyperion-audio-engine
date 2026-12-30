//! Pan/gain laws, fader taper and meter scale.
//!
//! Matches HyperION 1.x behaviour (the same formulas, `f32` arithmetic grouped the same way):
//! * Linear **balance** pan law without centre attenuation:
//!   `left = 1` for `pan <= 0` else `1 - pan`; `right = 1` for `pan >= 0` else `1 + pan`.
//!   Channels beyond the second use the right gain; a mono buffer ignores pan.
//! * Route channel gains: same law on channels 0/1, unclamped pan, full gain
//!   on further channels; a mono source feeds every destination channel.
//! * Fader taper: −60 dB floor, unity at 75 % of travel, ceiling gain 1.5
//!   (+3.5218 dB). Meter scale −60…+6 dBFS.

use hyperion_core::AudioViewMut;

/// Lowest fader level in dB (fader position 0 maps to silence below it).
pub const FADER_MIN_DB: f32 = -60.0;
/// Highest fader gain (linear).
pub const FADER_MAX_GAIN: f32 = 1.5;
/// Highest fader level in dB (`20 * log10(1.5)`).
pub const FADER_MAX_DB: f32 = 3.521_825;
/// Fader position (0..1) of unity gain.
pub const FADER_UNITY_POSITION: f32 = 0.75;
/// Bottom of the meter scale in dBFS.
pub const METER_MIN_DB: f32 = -60.0;
/// Top of the meter scale in dBFS.
pub const METER_MAX_DB: f32 = 6.0;

/// Pan clamped to `-1..=1`; NaN is treated as centre (the legacy code would propagate NaN gains).
fn sanitise_pan(pan: f32) -> f32 {
    if pan.is_nan() {
        0.0
    } else {
        pan.clamp(-1.0, 1.0)
    }
}

/// Left gain of the balance law for `pan` in `-1..=1` (clamped).
pub fn balance_left(pan: f32) -> f32 {
    let p = sanitise_pan(pan);
    if p <= 0.0 { 1.0 } else { 1.0 - p }
}

/// Right gain of the balance law for `pan` in `-1..=1` (clamped).
pub fn balance_right(pan: f32) -> f32 {
    let p = sanitise_pan(pan);
    if p >= 0.0 { 1.0 } else { 1.0 + p }
}

/// Per-channel gains of a mixer strip with volume and balance folded together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StereoGain {
    /// Gain of channel 0.
    pub left: f32,
    /// Gain of channel 1 and of every further channel.
    pub right: f32,
}

impl StereoGain {
    /// Legacy strip gains: `volume * balance(pan)` for a buffer with at least two channels;
    /// `volume` on both sides for a mono buffer (pan has no effect on mono).
    pub fn balance(volume: f32, pan: f32, channels: usize) -> Self {
        if channels >= 2 {
            Self {
                left: volume * balance_left(pan),
                right: volume * balance_right(pan),
            }
        } else {
            Self {
                left: volume,
                right: volume,
            }
        }
    }

    /// Gain of `channel` (channel 0 = left, everything else = right).
    pub fn for_channel(self, channel: usize) -> f32 {
        if channel == 0 { self.left } else { self.right }
    }
}

/// Gain of destination `channel` for a mixer route with `gain` and `pan`: channel 0 is attenuated
/// by positive pan, channel 1 by
/// negative pan, other channels get the full gain. Pan is not clamped, as in the legacy code.
pub fn route_channel_gain(gain: f32, pan: f32, channel: usize) -> f32 {
    if channel == 0 && pan > 0.0 {
        return gain * (1.0 - pan);
    }
    if channel == 1 && pan < 0.0 {
        return gain * (1.0 + pan);
    }
    gain
}

/// Source channel that feeds destination channel `destination_channel` of a route, or `None`
/// when that destination channel receives nothing. A mono source feeds **every** destination
/// channel at full gain (before [`route_channel_gain`]); otherwise channel `n` feeds channel `n`
/// for `n < min(source_channels, destination_channels)`.
pub fn route_source_channel(
    source_channels: usize,
    destination_channels: usize,
    destination_channel: usize,
) -> Option<usize> {
    if source_channels == 0 || destination_channel >= destination_channels {
        return None;
    }
    if source_channels == 1 {
        return Some(0);
    }
    (destination_channel < source_channels).then_some(destination_channel)
}

/// Fader position (0..1) for a level in dB.
pub fn db_to_fader(db: f32) -> f32 {
    if !db.is_finite() {
        return if db > 0.0 { 1.0 } else { 0.0 };
    }
    let position = if db <= 0.0 {
        (db - FADER_MIN_DB) / -FADER_MIN_DB * FADER_UNITY_POSITION
    } else {
        FADER_UNITY_POSITION + db / FADER_MAX_DB * (1.0 - FADER_UNITY_POSITION)
    };
    position.clamp(0.0, 1.0)
}

/// Fader position (0..1) for a linear gain.
pub fn gain_to_fader(gain: f32) -> f32 {
    if gain > 0.0 {
        db_to_fader(20.0 * gain.log10())
    } else {
        0.0
    }
}

/// Linear gain for a fader position: 0 at or below position 0, −60 dB
/// just above it, unity at 0.75, 1.5 at the top.
pub fn fader_to_gain(position: f32) -> f32 {
    if !position.is_finite() || position <= 0.0 {
        return 0.0;
    }
    let position = position.min(1.0);
    let db = if position <= FADER_UNITY_POSITION {
        FADER_MIN_DB + position / FADER_UNITY_POSITION * -FADER_MIN_DB
    } else {
        (position - FADER_UNITY_POSITION) / (1.0 - FADER_UNITY_POSITION) * FADER_MAX_DB
    };
    FADER_MAX_GAIN.min(10.0_f32.powf(db / 20.0))
}

/// Meter bar fill (0..1) for a linear peak on the −60…+6 dBFS scale.
pub fn peak_to_meter(gain: f32) -> f32 {
    if !gain.is_finite() || gain <= 0.0 {
        return 0.0;
    }
    ((20.0 * gain.log10() - METER_MIN_DB) / (METER_MAX_DB - METER_MIN_DB)).clamp(0.0, 1.0)
}

/// A control value over a range of frames: one value for the whole range, or one per frame.
#[derive(Debug, Clone, Copy)]
pub enum ControlSignal<'a> {
    /// The same value for every frame.
    Constant(f32),
    /// One value per frame (index 0 = first frame of the view).
    PerFrame(&'a [f32]),
}

impl ControlSignal<'_> {
    /// Number of frames this signal can provide (`usize::MAX` for a constant).
    fn available(&self) -> usize {
        match self {
            Self::Constant(_) => usize::MAX,
            Self::PerFrame(values) => values.len(),
        }
    }
}

/// Multiplies `samples` by `gain`, skipping the exact-unity case (bit-identical either way).
fn scale(samples: &mut [f32], gain: f32) {
    if gain.to_bits() == 1.0_f32.to_bits() {
        return;
    }
    for s in samples {
        *s *= gain;
    }
}

/// Applies volume and balance pan to `view` in place: channel 0 gets
/// `volume * balance_left(pan)`, every further channel `volume * balance_right(pan)`; a mono view
/// gets `volume` only. Per-frame signals are evaluated per frame, so this is the sample-accurate
/// counterpart of the legacy strip gain.
///
/// A per-frame slice shorter than the view limits the processed frames (debug builds assert);
/// the remaining frames are left untouched. Real-time safe.
pub fn apply_volume_pan(
    view: &mut AudioViewMut<'_>,
    volume: ControlSignal<'_>,
    pan: ControlSignal<'_>,
) {
    let channels = view.num_channels();
    let frames = view.frames().min(volume.available()).min(pan.available());
    debug_assert_eq!(
        frames,
        view.frames(),
        "apply_volume_pan: control slice shorter than the view"
    );
    if frames == 0 || channels == 0 {
        return;
    }

    if channels == 1 {
        let samples = &mut view.channel_mut(0)[..frames];
        match volume {
            ControlSignal::Constant(v) => scale(samples, v),
            ControlSignal::PerFrame(values) => {
                for (s, v) in samples.iter_mut().zip(values) {
                    *s *= *v;
                }
            }
        }
        return;
    }

    if let (ControlSignal::Constant(v), ControlSignal::Constant(p)) = (volume, pan) {
        let gain = StereoGain::balance(v, p, channels);
        for (ch, samples) in view.channels_mut().enumerate() {
            scale(&mut samples[..frames], gain.for_channel(ch));
        }
        return;
    }

    for (ch, samples) in view.channels_mut().enumerate() {
        let law: fn(f32) -> f32 = if ch == 0 { balance_left } else { balance_right };
        let samples = &mut samples[..frames];
        match (volume, pan) {
            (ControlSignal::Constant(v), ControlSignal::PerFrame(p)) => {
                for (s, p) in samples.iter_mut().zip(p) {
                    *s *= v * law(*p);
                }
            }
            (ControlSignal::PerFrame(v), ControlSignal::Constant(p)) => {
                let side = law(p);
                for (s, v) in samples.iter_mut().zip(v) {
                    *s *= *v * side;
                }
            }
            (ControlSignal::PerFrame(v), ControlSignal::PerFrame(p)) => {
                for ((s, v), p) in samples.iter_mut().zip(v).zip(p) {
                    *s *= *v * law(*p);
                }
            }
            (ControlSignal::Constant(_), ControlSignal::Constant(_)) => {}
        }
    }
}

/// Track mono switch: writes `(L + R) * 0.5` to both of the first two channels (legacy
/// `TrackProcessor` stereo-mode handling). Views with fewer than two channels are unchanged.
pub fn mono_sum(view: &mut AudioViewMut<'_>) {
    if view.num_channels() < 2 {
        return;
    }
    let (left, right) = view.channel_pair_mut(0, 1);
    for (l, r) in left.iter_mut().zip(right.iter_mut()) {
        let sum = (*l + *r) * 0.5;
        *l = sum;
        *r = sum;
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "these tests check bit-exact values on purpose"
)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    fn bits(x: f32) -> u32 {
        x.to_bits()
    }

    fn close(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    #[test]
    fn balance_law_matches_legacy() {
        for i in -12..=12 {
            let pan = i as f32 / 10.0;
            let p = pan.clamp(-1.0, 1.0);
            let l = if p <= 0.0 { 1.0 } else { 1.0 - p };
            let r = if p >= 0.0 { 1.0 } else { 1.0 + p };
            assert_eq!(bits(balance_left(pan)), bits(l));
            assert_eq!(bits(balance_right(pan)), bits(r));
        }
        // No centre attenuation.
        assert_eq!(bits(balance_left(0.0)), bits(1.0));
        assert_eq!(bits(balance_right(0.0)), bits(1.0));
        assert!(close(balance_left(f32::NAN), 1.0, 0.0));
    }

    #[test]
    fn stereo_gain_mono_ignores_pan() {
        let g = StereoGain::balance(0.5, 1.0, 1);
        assert_eq!(bits(g.left), bits(0.5));
        assert_eq!(bits(g.right), bits(0.5));
        let s = StereoGain::balance(0.5, 0.5, 2);
        assert_eq!(bits(s.left), bits(0.25));
        assert_eq!(bits(s.right), bits(0.5));
        assert_eq!(bits(s.for_channel(3)), bits(0.5));
    }

    #[test]
    fn route_law_and_mono_fan_out() {
        assert_eq!(bits(route_channel_gain(2.0, 0.25, 0)), bits(1.5));
        assert_eq!(bits(route_channel_gain(2.0, 0.25, 1)), bits(2.0));
        assert_eq!(bits(route_channel_gain(2.0, -0.25, 1)), bits(1.5));
        assert_eq!(bits(route_channel_gain(2.0, -0.25, 2)), bits(2.0));
        assert_eq!(route_source_channel(1, 2, 0), Some(0));
        assert_eq!(route_source_channel(1, 2, 1), Some(0));
        assert_eq!(route_source_channel(2, 2, 1), Some(1));
        assert_eq!(route_source_channel(2, 4, 3), None);
        assert_eq!(route_source_channel(4, 2, 2), None);
        assert_eq!(route_source_channel(0, 2, 0), None);
    }

    #[test]
    fn fader_taper_matches_legacy_formulas() {
        assert!(close(fader_to_gain(0.75), 1.0, 1e-6));
        assert!(close(fader_to_gain(1.0), 1.5, 1e-6));
        assert!(close(fader_to_gain(2.0), 1.5, 1e-6));
        assert!(close(fader_to_gain(0.0), 0.0, 0.0));
        assert!(close(fader_to_gain(-1.0), 0.0, 0.0));
        assert!(close(fader_to_gain(f32::NAN), 0.0, 0.0));
        // Just above zero: -60 dB.
        assert!(close(fader_to_gain(1.0e-6), 0.001, 1e-5));
        assert!(close(db_to_fader(0.0), 0.75, 0.0));
        assert!(close(db_to_fader(-60.0), 0.0, 0.0));
        assert!(close(db_to_fader(-90.0), 0.0, 0.0));
        assert!(close(db_to_fader(FADER_MAX_DB), 1.0, 1e-6));
        assert!(close(db_to_fader(f32::INFINITY), 1.0, 0.0));
        assert!(close(db_to_fader(f32::NEG_INFINITY), 0.0, 0.0));
        assert!(close(db_to_fader(f32::NAN), 0.0, 0.0));
        assert!(close(gain_to_fader(0.0), 0.0, 0.0));
        assert!(close(gain_to_fader(1.0), 0.75, 1e-6));
        // Matches HyperION 1.x behaviour bit for bit (f32 arithmetic grouped the same way).
        for i in 1..=100 {
            let pos = i as f32 / 100.0;
            let db = if pos <= 0.75 {
                -60.0 + pos / 0.75 * 60.0
            } else {
                (pos - 0.75) / (1.0 - 0.75) * 3.521_825
            };
            let legacy = 1.5_f32.min(10.0_f32.powf(db / 20.0));
            assert_eq!(bits(fader_to_gain(pos)), bits(legacy));
            // Round trip.
            assert!(close(gain_to_fader(fader_to_gain(pos)), pos, 1e-4));
        }
    }

    #[test]
    fn meter_scale() {
        assert!(close(peak_to_meter(1.0), 60.0 / 66.0, 1e-6));
        assert!(close(peak_to_meter(0.0), 0.0, 0.0));
        assert!(close(peak_to_meter(f32::NAN), 0.0, 0.0));
        assert!(close(peak_to_meter(10.0), 1.0, 0.0));
        assert!(close(peak_to_meter(1.0e-4), 0.0, 0.0));
    }

    #[test]
    fn apply_volume_pan_constant_and_per_frame_agree() {
        let frames = 37;
        let vol: Vec<f32> = (0..frames).map(|i| 0.1 + i as f32 * 0.02).collect();
        let pan: Vec<f32> = (0..frames).map(|i| -1.0 + i as f32 * 0.055).collect();

        let mut a = AudioBuffer::new(3, frames);
        for ch in 0..3 {
            for (i, s) in a.channel_mut(ch).iter_mut().enumerate() {
                *s = ((i + ch * 7) as f32 * 0.37).sin();
            }
        }
        let original = a.clone();
        apply_volume_pan(
            &mut a.view_mut(),
            ControlSignal::PerFrame(&vol),
            ControlSignal::PerFrame(&pan),
        );
        for ch in 0..3 {
            for i in 0..frames {
                let side = if ch == 0 {
                    balance_left(pan[i])
                } else {
                    balance_right(pan[i])
                };
                let expected = original.channel(ch)[i] * (vol[i] * side);
                assert_eq!(bits(a.channel(ch)[i]), bits(expected));
            }
        }

        // Constants equal the legacy strip gain.
        let mut b = original.clone();
        apply_volume_pan(
            &mut b.view_mut(),
            ControlSignal::Constant(0.8),
            ControlSignal::Constant(-0.3),
        );
        let g = StereoGain::balance(0.8, -0.3, 3);
        for ch in 0..3 {
            for i in 0..frames {
                let expected = original.channel(ch)[i] * g.for_channel(ch);
                assert_eq!(bits(b.channel(ch)[i]), bits(expected));
            }
        }

        // Mixed constant / per-frame equals the all-per-frame path.
        let mut c = original.clone();
        let flat = vec![0.8_f32; frames];
        apply_volume_pan(
            &mut c.view_mut(),
            ControlSignal::Constant(0.8),
            ControlSignal::PerFrame(&pan),
        );
        let mut d = original.clone();
        apply_volume_pan(
            &mut d.view_mut(),
            ControlSignal::PerFrame(&flat),
            ControlSignal::PerFrame(&pan),
        );
        for ch in 0..3 {
            for i in 0..frames {
                assert_eq!(bits(c.channel(ch)[i]), bits(d.channel(ch)[i]));
            }
        }
    }

    #[test]
    fn apply_volume_pan_mono_ignores_pan() {
        let mut buf = AudioBuffer::new(1, 4);
        buf.view_mut().fill(1.0);
        apply_volume_pan(
            &mut buf.view_mut(),
            ControlSignal::Constant(0.5),
            ControlSignal::Constant(1.0),
        );
        assert!(buf.channel(0).iter().all(|s| close(*s, 0.5, 0.0)));
    }

    #[test]
    fn mono_switch_averages_first_pair() {
        let mut buf = AudioBuffer::new(3, 2);
        buf.channel_mut(0).copy_from_slice(&[1.0, -1.0]);
        buf.channel_mut(1).copy_from_slice(&[0.0, 0.5]);
        buf.channel_mut(2).copy_from_slice(&[9.0, 9.0]);
        mono_sum(&mut buf.view_mut());
        assert_eq!(buf.channel(0), &[0.5, -0.25]);
        assert_eq!(buf.channel(1), &[0.5, -0.25]);
        assert_eq!(buf.channel(2), &[9.0, 9.0]);
    }
}
