//! Systems of equations whose unknowns touch only their neighbours: a symmetric matrix that is
//! zero farther than `reach` from its diagonal, solved by Cholesky's factors.

use fearless_simd::{Simd, f64x4, prelude::*};

use super::dot;

/// Entries handled together.
const LANES: usize = 4;

/// `y -= by * x`, place by place, for as many as both have.
#[inline(always)]
fn take_off<S: Simd>(simd: S, y: &mut [f64], x: &[f64], by: f64) {
    let count = y.len().min(x.len());
    let mut y = y[..count].chunks_exact_mut(LANES);
    let mut x = x[..count].chunks_exact(LANES);
    let all = f64x4::splat(simd, by);
    for (y, x) in (&mut y).zip(&mut x) {
        (f64x4::from_slice(simd, y) - f64x4::from_slice(simd, x) * all).store_slice(y);
    }
    for (y, x) in y.into_remainder().iter_mut().zip(x.remainder()) {
        *y -= x * by;
    }
}

/// The lower half of the matrix, or of its factor, column by column.
#[derive(Debug, Default)]
pub(super) struct Banded {
    /// Entries of a column below the diagonal.
    reach: usize,
    /// Places of a column: its entries and `LANES - 1` or more zeros, so that whole groups cover
    /// every part of it.
    width: usize,
    /// Row `k + d` of column `k` at `k * width + d`.
    columns: Vec<f64>,
}

impl Banded {
    /// A matrix of zeros.
    pub(super) fn new(rows: usize, reach: usize) -> Self {
        let width = reach + LANES;
        Self {
            reach,
            width,
            columns: vec![0.0; rows * width],
        }
    }

    pub(super) fn rows(&self) -> usize {
        self.columns.len() / self.width.max(1)
    }

    /// The entries of column `k` from the diagonal down.
    #[inline(always)]
    fn column(&self, k: usize) -> &[f64] {
        &self.columns[k * self.width..][..=self.reach]
    }

    /// The entry of column `k` on the diagonal.
    pub(super) fn diagonal(&self, k: usize) -> f64 {
        self.columns[k * self.width]
    }

    /// Writes column `k` from the diagonal down (`reach + 1` entries) and gives it back for
    /// changes.
    #[inline(always)]
    pub(super) fn set(&mut self, k: usize, entries: &[f64]) -> &mut [f64] {
        let from = k * self.width;
        let column = &mut self.columns[from..from + self.width];
        let (own, rest) = column.split_at_mut(self.reach + 1);
        own.copy_from_slice(entries);
        rest.fill(0.0);
        own
    }

    /// Puts the factor `L` of the matrix `L Lᵀ` in its place and returns how many rows of it are
    /// done: all of them when the matrix is positive definite. The factor of the first rows does
    /// not depend on those after them.
    #[inline(always)]
    pub(super) fn factor<S: Simd>(&mut self, simd: S) -> usize {
        let rows = self.rows();
        for k in 0..rows {
            let (now, later) = self.columns[k * self.width..].split_at_mut(self.width);
            let pivot = now[0];
            if pivot <= 0.0 || !pivot.is_finite() {
                return k;
            }
            let root = pivot.sqrt();
            now[0] = root;
            let scale = 1.0 / root;
            for v in &mut now[1..] {
                *v *= scale;
            }
            for (m, column) in later
                .chunks_exact_mut(self.width)
                .take(self.reach)
                .enumerate()
            {
                let below = &now[m + 1..];
                let whole = below.len() / LANES * LANES;
                take_off(simd, column, &below[..whole], below[0]);
            }
        }
        rows
    }

    /// Solves `L z = y` in place, for the first rows as many as `y` has.
    #[inline(always)]
    pub(super) fn forward<S: Simd>(&self, simd: S, y: &mut [f64]) {
        for k in 0..y.len() {
            let column = self.column(k);
            let (done, later) = y.split_at_mut(k + 1);
            let v = done[k] / column[0];
            done[k] = v;
            take_off(simd, later, &column[1..], v);
        }
    }

    /// Solves `Lᵀ x = z` in place, for the first rows as many as `z` has.
    #[inline(always)]
    pub(super) fn backward(&self, z: &mut [f64]) {
        for k in (0..z.len()).rev() {
            let column = self.column(k);
            let count = self.reach.min(z.len() - k - 1);
            let (now, later) = z[k..].split_at_mut(1);
            now[0] = (now[0] - dot(&column[1..=count], &later[..count])) / column[0];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops;
    use fearless_simd::dispatch;

    fn factor(m: &mut Banded) -> usize {
        dispatch!(ops::level(), simd => m.factor(simd))
    }

    /// `y` divided by the matrix whose factor `m` holds.
    fn solve(m: &Banded, y: &[f64]) -> Vec<f64> {
        let mut x = y.to_vec();
        dispatch!(ops::level(), simd => m.forward(simd, &mut x));
        m.backward(&mut x);
        x
    }

    /// Column `k` of a matrix with a strong diagonal and uneven entries beside it.
    fn entries(k: usize, reach: usize) -> Vec<f64> {
        (0..=reach)
            .map(|d| match d {
                0 => 4.0 + reach as f64 + (k % 3) as f64,
                d => ((k * 7 + d * 5) % 11) as f64 / 11.0 - 0.4,
            })
            .collect()
    }

    fn matrix(rows: usize, reach: usize) -> Banded {
        let mut m = Banded::new(rows, reach);
        for k in 0..rows {
            m.set(k, &entries(k, reach));
        }
        m
    }

    #[test]
    fn the_solution_fits_the_system() {
        for (rows, reach) in [(1, 0), (1, 6), (5, 2), (40, 7), (90, 32), (20, 40)] {
            let mut m = matrix(rows, reach);
            let right: Vec<f64> = (0..rows).map(|k| ((k * 13) % 17) as f64 - 8.0).collect();
            assert_eq!(factor(&mut m), rows, "{rows} rows, reach {reach}");
            let x = solve(&m, &right);
            for (i, want) in right.iter().enumerate() {
                let near = i.saturating_sub(reach)..(i + reach + 1).min(rows);
                let got: f64 = near
                    .map(|k| entries(i.min(k), reach)[i.abs_diff(k)] * x[k])
                    .sum();
                assert!((got - want).abs() < 1e-10, "row {i}: {got} for {want}");
            }
        }
    }

    #[test]
    fn a_long_factor_begins_like_a_short_one() {
        let (mut long, mut short) = (matrix(60, 9), matrix(23, 9));
        factor(&mut long);
        factor(&mut short);
        for k in 0..23 {
            // A short system ends inside its last columns.
            let count = 10.min(23 - k);
            assert_eq!(long.column(k)[..count], short.column(k)[..count]);
        }
        let right: Vec<f64> = (0..23).map(|k| (k as f64).sin()).collect();
        assert_eq!(solve(&long, &right), solve(&short, &right));
    }

    #[test]
    fn the_factor_stops_where_the_matrix_is_not_positive_definite() {
        let mut m = matrix(30, 4);
        m.set(12, &[-1.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(factor(&mut m), 12);
        m.set(0, &[f64::NAN, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(factor(&mut m), 0);
    }
}
