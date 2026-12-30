//! Time / frequency selection of the spectral editor and its feathered weight.
//!
//! Legacy behaviour: time edges ramp
//! with a smoothstep over `feather_ms`, frequency edges over `feather_semitones` on a semitone
//! scale; a free-form shape is a raster over the selection box with linear time columns and
//! `log2(Hz)` rows, sampled bilinearly.

use std::sync::Arc;

use super::smooth_step;

/// A raster mask over a selection's bounding box: columns are linear time from `t0` to `t1`,
/// rows are `log2(Hz)` from `low_log2` (row 0) to `high_log2` (last row).
#[derive(Debug, Clone, PartialEq)]
pub struct MaskRaster {
    width: usize,
    height: usize,
    /// Start of the box in seconds.
    pub t0: f64,
    /// End of the box in seconds.
    pub t1: f64,
    /// `log2(Hz)` of row 0.
    pub low_log2: f64,
    /// `log2(Hz)` of the last row.
    pub high_log2: f64,
    values: Vec<f32>,
}

impl MaskRaster {
    /// A zeroed raster of at least 1 × 1 cells over the given box.
    pub fn new(
        width: usize,
        height: usize,
        t0: f64,
        t1: f64,
        low_log2: f64,
        high_log2: f64,
    ) -> Self {
        let (width, height) = (width.max(1), height.max(1));
        Self {
            width,
            height,
            t0,
            t1,
            low_log2,
            high_log2,
            values: vec![0.0; width * height],
        }
    }

    /// Columns.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Rows.
    pub fn height(&self) -> usize {
        self.height
    }

    /// Cell value (0 outside the raster).
    pub fn at(&self, x: usize, y: usize) -> f32 {
        if x < self.width && y < self.height {
            self.values[y * self.width + x]
        } else {
            0.0
        }
    }

    /// Sets a cell (ignored outside the raster).
    pub fn set(&mut self, x: usize, y: usize, value: f32) {
        if x < self.width && y < self.height {
            self.values[y * self.width + x] = value;
        }
    }

    /// Bilinear sample at time `t` (seconds) and frequency `hz`; 0 outside the raster (half a
    /// cell of tolerance at the edges) and for `hz <= 0`.
    pub fn sample(&self, t: f64, hz: f64) -> f32 {
        if hz <= 0.0 {
            return 0.0;
        }
        let (w, h) = (self.width as f64, self.height as f64);
        let fx = (t - self.t0) / (self.t1 - self.t0).max(1.0e-9) * (w - 1.0);
        let fy =
            (hz.log2() - self.low_log2) / (self.high_log2 - self.low_log2).max(1.0e-9) * (h - 1.0);
        if fx < -0.5 || fy < -0.5 || fx > w - 0.5 || fy > h - 0.5 {
            return 0.0;
        }
        let x0 = (fx.floor().max(0.0) as usize).min(self.width - 1);
        let y0 = (fy.floor().max(0.0) as usize).min(self.height - 1);
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let ax = (fx - x0 as f64).clamp(0.0, 1.0) as f32;
        let ay = (fy - y0 as f64).clamp(0.0, 1.0) as f32;
        let top = self.at(x0, y0) + ax * (self.at(x1, y0) - self.at(x0, y0));
        let bottom = self.at(x0, y1) + ax * (self.at(x1, y1) - self.at(x0, y1));
        top + ay * (bottom - top)
    }

    /// Separable box blur (feathering) with radii in cells: each cell becomes the sum of its
    /// `2r + 1` neighbourhood (clipped at the edges) divided by `2r + 1`.
    pub fn blur(&mut self, rx: usize, ry: usize) {
        self.blur_pass(rx, true);
        self.blur_pass(ry, false);
    }

    fn blur_pass(&mut self, radius: usize, horizontal: bool) {
        if radius == 0 {
            return;
        }
        let (outer, inner) = if horizontal {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let index = |o: usize, i: usize, width: usize| {
            if horizontal {
                o * width + i
            } else {
                i * width + o
            }
        };
        let mut prefix = vec![0.0f64; inner + 1];
        let mut line = vec![0.0f32; inner];
        let span = (2 * radius + 1) as f64;
        for o in 0..outer {
            let mut acc = 0.0;
            for i in 0..inner {
                acc += f64::from(self.values[index(o, i, self.width)]);
                prefix[i + 1] = acc;
            }
            for (i, l) in line.iter_mut().enumerate() {
                let lo = i.saturating_sub(radius);
                let hi = (i + radius).min(inner - 1);
                *l = ((prefix[hi + 1] - prefix[lo]) / span) as f32;
            }
            for (i, &l) in line.iter().enumerate() {
                self.values[index(o, i, self.width)] = l;
            }
        }
    }
}

/// What a selection limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionKind {
    /// Nothing selected.
    #[default]
    None,
    /// A time range, all frequencies.
    Time,
    /// A frequency band over a time range (usually the whole file).
    Frequency,
    /// A time range and a frequency band.
    Rect,
    /// A free-form [`MaskRaster`] over a time range.
    Shape,
}

/// A time / frequency selection with feathered edges and a channel mask.
#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    /// Kind.
    pub kind: SelectionKind,
    /// Start in seconds.
    pub t0: f64,
    /// End in seconds.
    pub t1: f64,
    /// Lowest frequency in Hz (ignored by [`SelectionKind::Time`]).
    pub f0: f64,
    /// Highest frequency in Hz.
    pub f1: f64,
    /// Mask of a [`SelectionKind::Shape`] selection.
    pub raster: Option<Arc<MaskRaster>>,
    /// Time edge ramp in milliseconds (default 4).
    pub feather_ms: f32,
    /// Frequency edge ramp in semitones (default 0.5).
    pub feather_semitones: f32,
    /// Selected channels (bit per channel; channels 32 and up are always selected).
    pub channel_mask: u32,
    /// Name of the tool that drew a shape ("Lasso", "Brush", "Magic Wand", "Harmonics").
    pub shape_name: String,
}

impl Default for Selection {
    fn default() -> Self {
        Self {
            kind: SelectionKind::None,
            t0: 0.0,
            t1: 0.0,
            f0: 0.0,
            f1: 0.0,
            raster: None,
            feather_ms: 4.0,
            feather_semitones: 0.5,
            channel_mask: u32::MAX,
            shape_name: String::new(),
        }
    }
}

impl Selection {
    /// A time selection between `a` and `b` seconds (either order).
    pub fn time(a: f64, b: f64) -> Self {
        Self {
            kind: SelectionKind::Time,
            t0: a.min(b),
            t1: a.max(b),
            ..Self::default()
        }
    }

    /// A time × frequency rectangle (either order; the low frequency is at least 0).
    pub fn rect(ta: f64, tb: f64, fa: f64, fb: f64) -> Self {
        Self {
            kind: SelectionKind::Rect,
            t0: ta.min(tb),
            t1: ta.max(tb),
            f0: fa.min(fb).max(0.0),
            f1: fa.max(fb),
            ..Self::default()
        }
    }

    /// A frequency band over `0..length_seconds`.
    pub fn frequency(fa: f64, fb: f64, length_seconds: f64) -> Self {
        Self {
            kind: SelectionKind::Frequency,
            ..Self::rect(0.0, length_seconds, fa, fb)
        }
    }

    /// A free-form shape over `t0..t1`.
    pub fn shape(t0: f64, t1: f64, raster: Arc<MaskRaster>, name: &str) -> Self {
        Self {
            kind: SelectionKind::Shape,
            t0: t0.min(t1),
            t1: t0.max(t1),
            raster: Some(raster),
            shape_name: name.to_owned(),
            ..Self::default()
        }
    }

    /// No selection, or an empty time range (one with a limit that is not a number is empty).
    pub fn is_empty(&self) -> bool {
        let has_length = self.t1 > self.t0;
        self.kind == SelectionKind::None || !has_length
    }

    /// The selection limits frequencies (frequency, rect, shape).
    pub fn has_frequency_limit(&self) -> bool {
        matches!(
            self.kind,
            SelectionKind::Rect | SelectionKind::Frequency | SelectionKind::Shape
        )
    }

    /// Whether channel `ch` is selected.
    pub fn includes_channel(&self, ch: usize) -> bool {
        ch >= 32 || (self.channel_mask >> ch) & 1 != 0
    }

    /// Length in seconds.
    pub fn length_seconds(&self) -> f64 {
        (self.t1 - self.t0).max(0.0)
    }

    /// Time weight with feathered edges: 0 outside, 1 more than `feather_ms` inside.
    pub fn time_weight(&self, t: f64) -> f32 {
        if self.is_empty() || t < self.t0 || t > self.t1 {
            return 0.0;
        }
        let feather = (f64::from(self.feather_ms) * 0.001).max(1.0e-6);
        let d = (t - self.t0).min(self.t1 - t);
        if d >= feather {
            1.0
        } else {
            smooth_step((d / feather) as f32)
        }
    }

    /// Frequency weight of a band selection with semitone-feathered edges (1 for selections
    /// without a band, including shapes).
    pub fn frequency_weight(&self, hz: f64) -> f32 {
        if !self.has_frequency_limit() || self.kind == SelectionKind::Shape {
            return 1.0;
        }
        if hz <= 0.0 {
            return if self.f0 <= 0.0 { 1.0 } else { 0.0 };
        }
        let st = 12.0 * hz.log2();
        let lo = if self.f0 > 0.0 {
            12.0 * self.f0.log2()
        } else {
            -1.0e9
        };
        let hi = 12.0 * self.f1.max(1.0).log2();
        if st < lo || st > hi {
            return 0.0;
        }
        let feather = f64::from(self.feather_semitones).max(0.01);
        let d = (st - lo).min(hi - st);
        if d >= feather {
            1.0
        } else {
            smooth_step((d / feather) as f32)
        }
    }

    /// Weight of the point `(t, hz)`: time weight times the band weight, or times the raster
    /// for a shape.
    pub fn weight(&self, t: f64, hz: f64) -> f32 {
        let tw = self.time_weight(t);
        if tw <= 0.0 {
            return 0.0;
        }
        if self.kind == SelectionKind::Shape {
            return self
                .raster
                .as_ref()
                .map_or(0.0, |r| tw * r.sample(t, hz).clamp(0.0, 1.0));
        }
        tw * self.frequency_weight(hz)
    }

    /// Frequency weight at time `t` for spectral operations: the raster (sampled at `t`
    /// clamped into the selection) for shapes, the band weight otherwise.
    pub fn frequency_weight_at(&self, t: f64, hz: f64) -> f32 {
        if self.kind == SelectionKind::Shape {
            return self.raster.as_ref().map_or(0.0, |r| {
                r.sample(t.max(self.t0).min(self.t1.max(self.t0)), hz)
                    .clamp(0.0, 1.0)
            });
        }
        self.frequency_weight(hz)
    }

    /// Time weight of an STFT frame centred at `centre` with half window `half_window`
    /// (seconds). In overlap mode every frame whose window touches the selection counts as
    /// inside (so short events are caught), fading frames that only graze an edge.
    pub fn frame_time_weight(&self, centre: f64, half_window: f64, overlap_mode: bool) -> f32 {
        if self.is_empty() {
            return 0.0;
        }
        if !overlap_mode {
            return self.time_weight(centre);
        }
        if centre + half_window < self.t0 || centre - half_window > self.t1 {
            return 0.0;
        }
        let feather = (f64::from(self.feather_ms) * 0.001).max(1.0e-6);
        let half = self.length_seconds() * 0.5;
        let lo = self.t0 + feather.min(half);
        let hi = self.t1 - feather.min(half);
        let inside = centre.clamp(lo, hi.max(lo));
        let outside = if centre < self.t0 {
            self.t0 - centre
        } else if centre > self.t1 {
            centre - self.t1
        } else {
            0.0
        };
        let edge = (1.0 - outside / half_window.max(1.0e-6)).clamp(0.0, 1.0) as f32;
        self.time_weight(inside).max(0.999) * smooth_step(edge)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raster_samples_bilinearly_and_blurs_as_a_box() {
        // 2 × 2 raster over 0..1 s and 100..400 Hz (log2 rows).
        let mut r = MaskRaster::new(2, 2, 0.0, 1.0, 100f64.log2(), 400f64.log2());
        r.set(1, 1, 1.0);
        assert_eq!(r.sample(1.0, 400.0), 1.0);
        assert_eq!(r.sample(0.0, 100.0), 0.0);
        // Centre: a quarter of the corner.
        assert!((r.sample(0.5, 200.0) - 0.25).abs() < 1e-6);
        // Outside by more than half a cell, or no frequency.
        assert_eq!(r.sample(2.0, 400.0), 0.0);
        assert_eq!(r.sample(0.5, 0.0), 0.0);

        let mut b = MaskRaster::new(5, 1, 0.0, 1.0, 0.0, 1.0);
        b.set(2, 0, 1.0);
        b.blur(1, 0);
        let row: Vec<f32> = (0..5).map(|x| b.at(x, 0)).collect();
        let third = 1.0 / 3.0;
        for (got, want) in row.iter().zip([0.0, third, third, third, 0.0]) {
            assert!((got - want).abs() < 1e-6, "{row:?}");
        }
        // Edges divide by the full span (legacy): a constant row darkens at the ends.
        let mut c = MaskRaster::new(3, 1, 0.0, 1.0, 0.0, 1.0);
        (0..3).for_each(|x| c.set(x, 0, 1.0));
        c.blur(1, 0);
        assert!((c.at(0, 0) - 2.0 / 3.0).abs() < 1e-6);
        assert!((c.at(1, 0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn time_and_band_edges_are_feathered() {
        let s = Selection::time(2.0, 1.0);
        assert_eq!((s.t0, s.t1), (1.0, 2.0));
        assert_eq!(s.time_weight(0.99), 0.0);
        assert_eq!(s.time_weight(1.5), 1.0);
        // 2 ms into a 4 ms feather: smoothstep(0.5) = 0.5.
        assert!((s.time_weight(1.002) - 0.5).abs() < 1e-4);
        assert_eq!(
            s.weight(1.5, 50.0),
            1.0,
            "a time selection takes every frequency"
        );

        let r = Selection::rect(0.0, 1.0, 2000.0, 1000.0);
        assert_eq!((r.f0, r.f1), (1000.0, 2000.0));
        assert_eq!(r.frequency_weight(1500.0), 1.0);
        assert_eq!(r.frequency_weight(999.0), 0.0);
        // A quarter semitone above the lower edge, feather 0.5 semitone: smoothstep(0.5).
        let hz = 1000.0 * 2f64.powf(0.25 / 12.0);
        assert!((r.frequency_weight(hz) - 0.5).abs() < 1e-4);
        assert_eq!(r.weight(0.5, 1500.0), 1.0);
        assert_eq!(r.weight(1.5, 1500.0), 0.0);

        let low = Selection::rect(0.0, 1.0, 0.0, 100.0);
        assert_eq!(low.frequency_weight(0.0), 1.0);
        assert_eq!(r.frequency_weight(0.0), 0.0);
        assert!(Selection::default().is_empty());
        assert!(!Selection::time(0.0, 1.0).has_frequency_limit());
    }

    #[test]
    fn shapes_and_channels() {
        let mut m = MaskRaster::new(2, 2, 1.0, 2.0, 10.0, 12.0);
        (0..2).for_each(|x| (0..2).for_each(|y| m.set(x, y, 0.8)));
        let s = Selection::shape(1.0, 2.0, Arc::new(m), "Lasso");
        assert!(s.has_frequency_limit());
        assert!((s.weight(1.5, 2048.0) - 0.8).abs() < 1e-6);
        assert_eq!(s.frequency_weight(2048.0), 1.0);
        // Spectral ops sample the raster at the clamped time.
        assert!((s.frequency_weight_at(0.0, 2048.0) - 0.8).abs() < 1e-6);

        let mut c = Selection::time(0.0, 1.0);
        c.channel_mask = 0b10;
        assert!(!c.includes_channel(0));
        assert!(c.includes_channel(1));
        assert!(c.includes_channel(40));
    }

    #[test]
    fn overlap_mode_catches_frames_touching_the_selection() {
        let s = Selection::time(1.0, 1.001); // 1 ms click
        let half = 1024.0 / 48_000.0;
        // A frame centred on the click counts fully although the click is shorter than the
        // feather.
        assert!(s.frame_time_weight(1.0005, half, true) >= 0.999);
        assert!(s.frame_time_weight(1.0005, half, false) < 0.5);
        // Grazing frames fade with the distance from the edge.
        let near = s.frame_time_weight(1.0 - half * 0.25, half, true);
        let far = s.frame_time_weight(1.0 - half * 0.75, half, true);
        assert!(near > far && far > 0.0, "{near} {far}");
        assert_eq!(s.frame_time_weight(1.0 - half * 1.5, half, true), 0.0);
    }

    #[test]
    fn a_selection_with_a_broken_time_is_empty() {
        let raster = Arc::new(MaskRaster::new(2, 2, 0.0, 1.0, 5.0, 10.0));
        for (t0, t1) in [(f64::NAN, 1.0), (0.0, f64::NAN), (f64::NAN, f64::NAN)] {
            let mut s = Selection::time(0.0, 1.0);
            (s.t0, s.t1) = (t0, t1);
            assert!(s.is_empty(), "{t0} {t1}");
            assert_eq!(s.time_weight(0.5), 0.0);
            assert_eq!(s.frame_time_weight(0.5, 0.02, true), 0.0);
            let mut s = Selection::shape(0.0, 1.0, raster.clone(), "Lasso");
            (s.t0, s.t1) = (t0, t1);
            assert_eq!(s.frequency_weight_at(0.5, 100.0), 0.0);
        }
    }
}
