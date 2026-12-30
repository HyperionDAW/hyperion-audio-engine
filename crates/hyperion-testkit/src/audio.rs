//! Golden-audio comparison: maximum absolute difference, dB, null-test residual, and WAV dumps of
//! failing cases.
//!
//! ```
//! use hyperion_testkit::audio::{assert_audio_eq, Tolerance};
//! let expected = [0.0f32, 0.5, -0.5];
//! let actual = [0.0f32, 0.5, -0.500_000_1];
//! assert_audio_eq("doc_example", &[&actual], &[&expected], 48_000, Tolerance::db(-120.0));
//! ```
//!
//! On failure the actual, expected and difference signals are written as 32-bit float WAVs to
//! `$HYPERION_TESTKIT_DUMP_DIR/<name>/` (default: `<temp>/hyperion-testkit/<name>/`) and the
//! panic message names the folder.

use crate::wav;
use hyperion_core::AudioView;
use std::fmt;
use std::path::PathBuf;

/// Linear amplitude → dBFS (`-inf` for 0).
#[inline]
pub fn to_db(linear: f64) -> f64 {
    if linear > 0.0 {
        20.0 * linear.log10()
    } else {
        f64::NEG_INFINITY
    }
}

/// dBFS → linear amplitude.
#[inline]
pub fn from_db(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// Root mean square (computed in f64).
pub fn rms(x: &[f32]) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    let sum: f64 = x.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum / x.len() as f64).sqrt()
}

/// Largest absolute sample.
pub fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

/// Comparison of two multichannel signals.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioDiff {
    /// `(channels, frames)` of the actual signal.
    pub actual_shape: (usize, usize),
    /// `(channels, frames)` of the expected signal.
    pub expected_shape: (usize, usize),
    /// Largest `|actual − expected|` over the overlapping region.
    pub max_abs: f32,
    /// `(channel, frame)` of [`max_abs`](Self::max_abs), `None` if the signals are identical.
    pub max_abs_at: Option<(usize, usize)>,
    /// [`max_abs`](Self::max_abs) in dBFS.
    pub max_abs_db: f64,
    /// Null-test residual: RMS of the difference relative to the RMS of `expected`, in dB
    /// (absolute dBFS when `expected` is silent). `-inf` for identical signals.
    pub residual_db: f64,
    /// Null-test residual in absolute dBFS: RMS of the difference. `-inf` for identical signals.
    pub residual_dbfs: f64,
    /// NaN or infinite samples in `actual`.
    pub non_finite: usize,
}

impl AudioDiff {
    /// `true` when channel and frame counts match.
    pub fn shapes_match(&self) -> bool {
        self.actual_shape == self.expected_shape
    }
}

impl fmt::Display for AudioDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "max |diff| {:.3e} ({:.1} dB)",
            self.max_abs, self.max_abs_db
        )?;
        if let Some((ch, frame)) = self.max_abs_at {
            write!(f, " at channel {ch} frame {frame}")?;
        }
        write!(
            f,
            ", null residual {:.1} dB ({:.1} dBFS)",
            self.residual_db, self.residual_dbfs
        )?;
        if !self.shapes_match() {
            write!(
                f,
                ", shape actual {:?} vs expected {:?} (channels, frames)",
                self.actual_shape, self.expected_shape
            )?;
        }
        if self.non_finite > 0 {
            write!(f, ", {} non-finite samples", self.non_finite)?;
        }
        Ok(())
    }
}

fn shape(channels: &[&[f32]]) -> (usize, usize) {
    (
        channels.len(),
        channels.iter().map(|c| c.len()).max().unwrap_or(0),
    )
}

/// Compares `actual` with `expected` channel by channel.
pub fn diff(actual: &[&[f32]], expected: &[&[f32]]) -> AudioDiff {
    let mut max_abs = 0.0f32;
    let mut max_abs_at = None;
    let mut diff_energy = 0.0f64;
    let mut ref_energy = 0.0f64;
    let mut count = 0usize;
    let mut non_finite = 0usize;
    for ch in actual {
        non_finite += ch.iter().filter(|s| !s.is_finite()).count();
    }
    for (c, (a, e)) in actual.iter().zip(expected).enumerate() {
        for (i, (&x, &y)) in a.iter().zip(e.iter()).enumerate() {
            let d = (x - y).abs();
            if d > max_abs || (d.is_nan() && !max_abs.is_nan()) {
                max_abs = d;
                max_abs_at = Some((c, i));
            }
            diff_energy += f64::from(x - y) * f64::from(x - y);
            ref_energy += f64::from(y) * f64::from(y);
            count += 1;
        }
    }
    let residual_db = if count == 0 || diff_energy == 0.0 {
        f64::NEG_INFINITY
    } else if ref_energy > 0.0 {
        10.0 * (diff_energy / ref_energy).log10()
    } else {
        10.0 * (diff_energy / count as f64).log10()
    };
    let residual_dbfs = if count == 0 || diff_energy == 0.0 {
        f64::NEG_INFINITY
    } else {
        10.0 * (diff_energy / count as f64).log10()
    };
    AudioDiff {
        actual_shape: shape(actual),
        expected_shape: shape(expected),
        max_abs,
        max_abs_at,
        max_abs_db: to_db(f64::from(max_abs)),
        residual_db,
        residual_dbfs,
        non_finite,
    }
}

/// Acceptance limits for [`assert_audio_eq`]. Shapes must always match and samples must be finite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tolerance {
    /// Largest allowed `|actual − expected|`.
    pub max_abs: f32,
    /// Largest allowed null residual in dB (see [`AudioDiff::residual_db`]), if checked.
    pub max_residual_db: Option<f64>,
}

impl Tolerance {
    /// Bit-identical (difference exactly 0).
    pub const EXACT: Self = Self {
        max_abs: 0.0,
        max_residual_db: None,
    };

    /// Absolute sample difference limit.
    pub fn abs(max_abs: f32) -> Self {
        Self {
            max_abs,
            max_residual_db: None,
        }
    }

    /// Absolute sample difference limit given in dBFS (e.g. `-120.0`).
    #[allow(clippy::cast_possible_truncation)] // dB limits are far inside f32 range
    pub fn db(max_db: f64) -> Self {
        Self::abs(from_db(max_db) as f32)
    }

    /// Adds a null-residual limit in dB.
    pub fn with_residual_db(self, max_residual_db: f64) -> Self {
        Self {
            max_residual_db: Some(max_residual_db),
            ..self
        }
    }

    /// `true` when `d` is within these limits.
    pub fn accepts(&self, d: &AudioDiff) -> bool {
        d.shapes_match()
            && d.non_finite == 0
            && d.max_abs <= self.max_abs
            && self
                .max_residual_db
                .is_none_or(|limit| d.residual_db <= limit)
    }
}

/// Folder for failure dumps: `$HYPERION_TESTKIT_DUMP_DIR` or `<temp>/hyperion-testkit`.
pub fn dump_dir() -> PathBuf {
    std::env::var_os("HYPERION_TESTKIT_DUMP_DIR").map_or_else(
        || std::env::temp_dir().join("hyperion-testkit"),
        PathBuf::from,
    )
}

pub(crate) fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Writes `actual.wav`, `expected.wav` and `diff.wav` for `name` into [`dump_dir`]. Returns the
/// folder.
pub fn dump(
    name: &str,
    sample_rate: u32,
    actual: &[&[f32]],
    expected: &[&[f32]],
) -> std::io::Result<PathBuf> {
    let dir = dump_dir().join(sanitize(name));
    std::fs::create_dir_all(&dir)?;
    if !actual.is_empty() {
        wav::write_f32_file(&dir.join("actual.wav"), actual, sample_rate)?;
    }
    if !expected.is_empty() {
        wav::write_f32_file(&dir.join("expected.wav"), expected, sample_rate)?;
    }
    let diff: Vec<Vec<f32>> = actual
        .iter()
        .zip(expected)
        .map(|(a, e)| a.iter().zip(e.iter()).map(|(x, y)| x - y).collect())
        .collect();
    if !diff.is_empty() {
        let slices: Vec<&[f32]> = diff.iter().map(Vec::as_slice).collect();
        wav::write_f32_file(&dir.join("diff.wav"), &slices, sample_rate)?;
    }
    Ok(dir)
}

/// Compares and, on failure, dumps WAVs. `Err` carries the diff and the dump folder.
// A test-only path; the unboxed error keeps the established signature.
#[allow(clippy::result_large_err)]
pub fn check_audio(
    name: &str,
    actual: &[&[f32]],
    expected: &[&[f32]],
    sample_rate: u32,
    tolerance: Tolerance,
) -> Result<AudioDiff, (AudioDiff, Option<PathBuf>)> {
    let d = diff(actual, expected);
    if tolerance.accepts(&d) {
        Ok(d)
    } else {
        let dir = dump(name, sample_rate, actual, expected).ok();
        Err((d, dir))
    }
}

/// Panics (after dumping WAVs) unless `actual` matches `expected` within `tolerance`.
#[track_caller]
pub fn assert_audio_eq(
    name: &str,
    actual: &[&[f32]],
    expected: &[&[f32]],
    sample_rate: u32,
    tolerance: Tolerance,
) -> AudioDiff {
    match check_audio(name, actual, expected, sample_rate, tolerance) {
        Ok(d) => d,
        Err((d, dir)) => {
            let at = dir.map_or_else(
                || "WAV dump failed".to_owned(),
                |p| format!("WAVs in {}", p.display()),
            );
            panic!("audio mismatch in '{name}': {d}; tolerance {tolerance:?}; {at}");
        }
    }
}

/// Null test: `a − b` must be at most `max_residual_db` below `b` (and shapes must match).
#[track_caller]
pub fn assert_null(
    name: &str,
    a: &[&[f32]],
    b: &[&[f32]],
    sample_rate: u32,
    max_residual_db: f64,
) -> AudioDiff {
    assert_audio_eq(
        name,
        a,
        b,
        sample_rate,
        Tolerance::abs(f32::INFINITY).with_residual_db(max_residual_db),
    )
}

/// Channels of an [`AudioView`] as slices.
pub fn channels<'a>(view: &AudioView<'a>) -> Vec<&'a [f32]> {
    view.iter().collect()
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact sample values are what these tests check
mod tests {
    use super::*;

    #[test]
    fn db_helpers() {
        assert!((to_db(1.0)).abs() < 1e-12);
        assert!((to_db(0.5) + 6.020_599_913).abs() < 1e-6);
        assert_eq!(to_db(0.0), f64::NEG_INFINITY);
        assert!((from_db(-20.0) - 0.1).abs() < 1e-12);
        assert!((rms(&[1.0, -1.0]) - 1.0).abs() < 1e-12);
        assert_eq!(rms(&[]), 0.0);
        assert_eq!(peak(&[0.1, -0.7, 0.3]), 0.7);
    }

    #[test]
    fn diff_reports_location_and_residual() {
        let e = [0.0f32, 1.0, 0.0, -1.0];
        let a = [0.0f32, 1.0, 0.001, -1.0];
        let d = diff(&[&a, &e], &[&e, &e]);
        assert!(d.shapes_match());
        assert_eq!(d.max_abs_at, Some((0, 2)));
        assert!((d.max_abs - 0.001).abs() < 1e-9);
        assert!((d.max_abs_db + 60.0).abs() < 0.01);
        // residual: diff energy 1e-6 over ref energy 4 → -66 dB
        assert!((d.residual_db - 10.0 * (1e-6f64 / 4.0).log10()).abs() < 0.01);
        let same = diff(&[&e], &[&e]);
        assert_eq!(same.residual_db, f64::NEG_INFINITY);
        assert_eq!(same.max_abs_at, None);
        assert!(Tolerance::EXACT.accepts(&same));
    }

    #[test]
    fn tolerance_rules() {
        let e = [0.5f32; 8];
        let mut a = e;
        a[3] = 0.5 + 1e-7;
        let d = diff(&[&a], &[&e]);
        assert!(!Tolerance::EXACT.accepts(&d));
        assert!(Tolerance::db(-120.0).accepts(&d));
        assert!(!Tolerance::db(-150.0).accepts(&d));
        assert!(!Tolerance::db(0.0).with_residual_db(-200.0).accepts(&d));
        let short = diff(&[&a[..7]], &[&e]);
        assert!(!short.shapes_match());
        assert!(!Tolerance::abs(1.0).accepts(&short));
        let nan = diff(&[&[f32::NAN]], &[&[0.0]]);
        assert_eq!(nan.non_finite, 1);
        assert!(!Tolerance::abs(f32::INFINITY).accepts(&nan));
        assert!(nan.to_string().contains("non-finite"));
    }

    #[test]
    fn failing_assert_dumps_wavs() {
        let dir =
            std::env::temp_dir().join(format!("hyperion-testkit-dump-{}", std::process::id()));
        let a = [0.0f32, 0.25];
        let e = [0.0f32, 0.0];
        let d = diff(&[&a], &[&e]);
        // Use `dump` directly to avoid touching the process environment from a parallel test.
        let folder = dump("my test::case", 48_000, &[&a], &[&e]).unwrap();
        assert!(folder.ends_with("my_test__case"));
        let back = crate::wav::read_file(&folder.join("diff.wav")).unwrap();
        assert_eq!(back.channels[0], [0.0, 0.25]);
        assert!(d.to_string().contains("channel 0 frame 1"));
        let _ = std::fs::remove_dir_all(folder);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[should_panic(expected = "audio mismatch in 'should_fail'")]
    fn assert_panics_with_context() {
        assert_audio_eq(
            "should_fail",
            &[&[1.0]],
            &[&[0.0]],
            48_000,
            Tolerance::db(-100.0),
        );
    }

    #[test]
    fn null_test_passes_for_tiny_residual() {
        let b: Vec<f32> = (0..480).map(|i| (i as f32 * 0.05).sin()).collect();
        let a: Vec<f32> = b.iter().map(|x| x * (1.0 + 1e-6)).collect();
        let d = assert_null("null_ok", &[&a], &[&b], 48_000, -100.0);
        assert!(d.residual_db < -110.0);
    }

    #[test]
    fn view_channels() {
        let mut buf = hyperion_core::AudioBuffer::new(2, 4);
        buf.set_frames(4);
        buf.channel_mut(1)[2] = 0.5;
        let view = buf.view();
        let ch = channels(&view);
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[1], [0.0, 0.0, 0.5, 0.0]);
    }
}
