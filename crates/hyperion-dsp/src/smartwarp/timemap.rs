//! Piecewise-linear source ↔ heard time map used by SmartWarp plans and renders.
//!
//! A map is a list of [`Anchor`]s sorted by both `source` and `heard` time. Between anchors
//! the map is linear; outside the first/last anchor it extrapolates with the edge slope. A
//! single anchor maps with slope 1, an empty list behaves like the single anchor `{0, 0}`,
//! and a zero-length segment uses slope 1 (so the map never divides by zero).

/// One point of a [`TimeMap`]: `source` seconds in the clip play at `heard` seconds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Anchor {
    /// Position in the source audio, seconds.
    pub source: f64,
    /// Position where it is heard after warping, seconds.
    pub heard: f64,
    /// `true` when the anchor sits on a detected onset (renderers keep these sharp).
    pub onset: bool,
}

impl Anchor {
    /// Creates an anchor.
    pub fn new(source: f64, heard: f64, onset: bool) -> Self {
        Self {
            source,
            heard,
            onset,
        }
    }
}

/// Piecewise-linear, invertible source ↔ heard map.
#[derive(Debug, Clone, PartialEq)]
pub struct TimeMap {
    anchors: Vec<Anchor>,
}

impl Default for TimeMap {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl TimeMap {
    /// Builds a map from anchors sorted by time (both axes ascending). An empty list becomes
    /// the identity anchor `{0, 0}`.
    pub fn new(mut anchors: Vec<Anchor>) -> Self {
        if anchors.is_empty() {
            anchors.push(Anchor::default());
        }
        Self { anchors }
    }

    /// The anchors (never empty).
    pub fn anchors(&self) -> &[Anchor] {
        &self.anchors
    }

    /// Heard time of a source time.
    pub fn heard(&self, source: f64) -> f64 {
        self.map(source, true)
    }

    /// Source time heard at `heard` seconds (inverse of [`heard`](Self::heard)).
    pub fn source(&self, heard: f64) -> f64 {
        self.map(heard, false)
    }

    fn map(&self, value: f64, forward: bool) -> f64 {
        let from = |x: &Anchor| if forward { x.source } else { x.heard };
        let to = |x: &Anchor| if forward { x.heard } else { x.source };
        let a = &self.anchors;
        if a.len() == 1 {
            return to(&a[0]) + (value - from(&a[0]));
        }
        let i = if value <= from(&a[0]) {
            0
        } else if value >= from(&a[a.len() - 1]) {
            a.len() - 2
        } else {
            // Last anchor whose `from` is <= value.
            a.partition_point(|x| from(x) <= value)
                .saturating_sub(1)
                .min(a.len() - 2)
        };
        let span = from(&a[i + 1]) - from(&a[i]);
        let slope = if span > 1.0e-12 {
            (to(&a[i + 1]) - to(&a[i])) / span
        } else {
            1.0
        };
        to(&a[i]) + (value - from(&a[i])) * slope
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piecewise_linear_and_invertible() {
        // Legacy regression: {0,0},{1,1.5},{2,2}.
        let map = TimeMap::new(vec![
            Anchor::new(0.0, 0.0, false),
            Anchor::new(1.0, 1.5, true),
            Anchor::new(2.0, 2.0, false),
        ]);
        assert!((map.heard(0.5) - 0.75).abs() < 1e-9);
        assert!((map.source(map.heard(1.7)) - 1.7).abs() < 1e-9);
        assert!((map.heard(1.0) - 1.5).abs() < 1e-12);
        // Edge-slope extrapolation: before 0 slope 1.5, after 2 slope 0.5.
        assert!((map.heard(-1.0) + 1.5).abs() < 1e-12);
        assert!((map.heard(3.0) - 2.5).abs() < 1e-12);
        assert!((map.source(2.5) - 3.0).abs() < 1e-12);
    }

    #[test]
    fn degenerate_maps() {
        let empty = TimeMap::default();
        assert_eq!(empty.anchors().len(), 1);
        assert!((empty.heard(1.25) - 1.25).abs() < 1e-12);
        let single = TimeMap::new(vec![Anchor::new(1.0, 3.0, false)]);
        assert!((single.heard(2.0) - 4.0).abs() < 1e-12);
        assert!((single.source(4.0) - 2.0).abs() < 1e-12);
        // Zero source span: slope 1 instead of a division by zero.
        let flat = TimeMap::new(vec![
            Anchor::new(1.0, 1.0, false),
            Anchor::new(1.0, 2.0, false),
        ]);
        assert!((flat.heard(1.5) - 1.5).abs() < 1e-12);
    }
}
