//! Spectrogram tiles for the editor's view: levels in dB on a grid of time columns and
//! frequency rows, for any zoom, frequency scale and FFT size the view offers.
//!
//! A tile is computed on the caller's thread from a [`DocumentSnapshot`] (the view runs it in
//! the background and can cancel it through the [`Job`]). Colours, range and contrast are the
//! view's business; the tile only holds levels, with 0 dB at the peak of a full-scale sine.
//!
//! Each column analyses the audio around its centre time with a Blackman-Harris window; a
//! column wider than the window takes the loudest of several frames across it, so a zoomed-out
//! view still shows short events. With `adaptive` on, a window four times longer is blended in
//! below about 1 kHz (fully under 700 Hz, gone above 1400 Hz), sharpening bass notes without
//! smearing the highs.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::spectral::Complex32;

use super::document::DocumentSnapshot;
use super::stft::{EditWindow, MAX_ORDER, OfflineStft, StftLayout};
use super::{Job, SpectralError, gain_to_db, hz_to_mel, mel_to_hz, smooth_step};

/// Smallest FFT order a tile uses (512 points).
pub const MIN_TILE_ORDER: u32 = 9;
/// Largest FFT order a tile uses (32768 points).
pub const MAX_TILE_ORDER: u32 = MAX_ORDER;
/// Level of silence in a tile (dB).
pub const TILE_FLOOR_DB: f32 = -160.0;
/// Below this frequency an adaptive tile uses only the long window (Hz).
pub const ADAPTIVE_LOW_HZ: f64 = 700.0;
/// Above this frequency an adaptive tile uses only the normal window (Hz).
pub const ADAPTIVE_HIGH_HZ: f64 = 1400.0;
/// Most frames one column looks at.
const MAX_FRAMES_PER_COLUMN: usize = 32;

/// How the rows of a tile are spaced in frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrequencyScale {
    /// Equal steps in Hz.
    Linear,
    /// Equal steps in octaves (the editor's default).
    #[default]
    Log,
    /// Equal steps in mel.
    Mel,
}

impl FrequencyScale {
    /// Frequency at `fraction` (0 = `f_min`, 1 = `f_max`) of the way up the scale.
    pub fn frequency_at(self, fraction: f64, f_min: f64, f_max: f64) -> f64 {
        let x = fraction.clamp(0.0, 1.0);
        match self {
            Self::Linear => f_min + x * (f_max - f_min),
            Self::Log => {
                let lo = f_min.max(1.0);
                lo * (f_max.max(lo) / lo).powf(x)
            }
            Self::Mel => {
                let (a, b) = (hz_to_mel(f_min.max(0.0)), hz_to_mel(f_max.max(0.0)));
                mel_to_hz(a + x * (b - a))
            }
        }
    }

    /// Where `hz` sits on the scale (0 = `f_min`, 1 = `f_max`; outside the range beyond 0..1).
    pub fn fraction_of(self, hz: f64, f_min: f64, f_max: f64) -> f64 {
        match self {
            Self::Linear => (hz - f_min) / (f_max - f_min).max(1.0e-9),
            Self::Log => {
                let lo = f_min.max(1.0);
                (hz.max(1.0e-9) / lo).ln() / (f_max.max(lo) / lo).ln().max(1.0e-9)
            }
            Self::Mel => {
                let (a, b) = (hz_to_mel(f_min.max(0.0)), hz_to_mel(f_max.max(0.0)));
                (hz_to_mel(hz.max(0.0)) - a) / (b - a).max(1.0e-9)
            }
        }
    }
}

/// What part of the document a tile shows, and how.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileRequest {
    /// Channel to show (`None`: all channels averaged; a missing channel shows silence).
    pub channel: Option<usize>,
    /// Start time of the first column's span (seconds).
    pub t0: f64,
    /// End time of the last column's span (seconds).
    pub t1: f64,
    /// Lowest frequency (bottom edge of row 0, Hz).
    pub f_min: f64,
    /// Highest frequency (top edge of the last row, Hz; clamped to the Nyquist frequency).
    pub f_max: f64,
    /// Columns.
    pub width: usize,
    /// Rows.
    pub height: usize,
    /// Row spacing.
    pub scale: FrequencyScale,
    /// FFT order, clamped to [`MIN_TILE_ORDER`]`..=`[`MAX_TILE_ORDER`] (512..32768 points).
    pub fft_order: u32,
    /// Blend a four times longer window in below about 1 kHz.
    pub adaptive: bool,
}

/// How much work goes into a tile ([`spectrogram_tile_with`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileEffort {
    /// Threads that share the columns (the caller's is one of them). They change the time, not
    /// a single level.
    pub threads: usize,
    /// Most analysis frames a column looks at; fewer frames can miss a short event in a
    /// zoomed-out column.
    pub frames_per_column: usize,
}

impl TileEffort {
    /// Every frame, on the caller's thread.
    pub const FULL: Self = Self {
        threads: 1,
        frames_per_column: MAX_FRAMES_PER_COLUMN,
    };

    /// These settings on `threads` threads.
    #[must_use]
    pub const fn on_threads(self, threads: usize) -> Self {
        Self { threads, ..self }
    }

    /// These settings with at most `frames` frames a column.
    #[must_use]
    pub const fn with_frames(self, frames: usize) -> Self {
        Self {
            frames_per_column: frames,
            ..self
        }
    }
}

/// Levels of a tile.
#[derive(Debug, Clone, PartialEq)]
pub struct SpectrogramTile {
    /// Columns.
    pub width: usize,
    /// Rows.
    pub height: usize,
    /// Levels in dB, row-major; row 0 is the lowest frequency. [`TILE_FLOOR_DB`] for silence.
    pub db: Vec<f32>,
    /// Time span (seconds).
    pub t0: f64,
    /// End of the time span.
    pub t1: f64,
    /// Frequency span after clamping (Hz).
    pub f_min: f64,
    /// Top of the frequency span.
    pub f_max: f64,
    /// Row spacing.
    pub scale: FrequencyScale,
}

impl SpectrogramTile {
    /// Level at column `x`, row `y` ([`TILE_FLOOR_DB`] outside the tile).
    pub fn at(&self, x: usize, y: usize) -> f32 {
        if x < self.width && y < self.height {
            self.db[y * self.width + x]
        } else {
            TILE_FLOOR_DB
        }
    }

    /// Row whose band holds `hz` (`None` outside the tile).
    pub fn row_of(&self, hz: f64) -> Option<usize> {
        let f = self.scale.fraction_of(hz, self.f_min, self.f_max);
        (0.0..1.0)
            .contains(&f)
            .then(|| ((f * self.height as f64) as usize).min(self.height.saturating_sub(1)))
    }
}

/// One analysis window size, ready to run.
struct Analyser {
    stft: OfflineStft,
    bins: Vec<Complex32>,
    /// Linear amplitude per bin, scaled so a full-scale sine peaks at 1.
    amp: Vec<f32>,
    /// Loudest amplitude per bin over the frames of the current column.
    column: Vec<f32>,
    scale: f32,
    size: usize,
}

impl Analyser {
    fn new(order: u32) -> Result<Self, SpectralError> {
        let layout = StftLayout::for_resolution(order, 4, EditWindow::BlackmanHarris);
        let stft = OfflineStft::new(layout)?;
        let sum: f32 = stft.window().iter().sum();
        let bins = layout.bins();
        Ok(Self {
            size: layout.size(),
            scale: if sum > 0.0 { 2.0 / sum } else { 0.0 },
            stft,
            bins: vec![Complex32::new(0.0, 0.0); bins],
            amp: vec![0.0; bins],
            column: vec![0.0; bins],
        })
    }

    /// Loudest bins over `frames` windows spread evenly across `a..b` (sample positions of the
    /// local signal).
    fn analyse_column(&mut self, signal: &[f32], a: f64, b: f64, frames: usize) {
        self.column.fill(0.0);
        for k in 0..frames {
            let centre = a + (b - a) * (k as f64 + 0.5) / frames as f64;
            let start = centre.round() as i64 - (self.size / 2) as i64;
            self.stft.forward(signal, start, &mut self.bins);
            for (a, b) in self.amp.iter_mut().zip(&self.bins) {
                *a = b.norm() * self.scale;
            }
            for (c, &a) in self.column.iter_mut().zip(&self.amp) {
                *c = c.max(a);
            }
        }
    }

    /// Amplitude of the band `lo..hi` Hz around `centre`: the loudest bin when the band spans
    /// several bins, otherwise interpolated between the two nearest bins.
    fn band(&self, centre: f64, lo: f64, hi: f64, bin_hz: f64) -> f32 {
        let last = self.column.len() - 1;
        let k_lo = (lo / bin_hz).ceil().max(0.0) as usize;
        let k_hi = ((hi / bin_hz).floor().max(0.0) as usize).min(last);
        if k_hi > k_lo {
            return self.column[k_lo..=k_hi].iter().copied().fold(0.0, f32::max);
        }
        let x = (centre / bin_hz).clamp(0.0, last as f64);
        let i = (x.floor() as usize).min(last);
        let j = (i + 1).min(last);
        let t = (x - i as f64) as f32;
        self.column[i] + t * (self.column[j] - self.column[i])
    }
}

/// Weight of the long window at `hz` in an adaptive tile.
fn long_window_weight(hz: f64) -> f32 {
    if hz <= ADAPTIVE_LOW_HZ {
        return 1.0;
    }
    if hz >= ADAPTIVE_HIGH_HZ {
        return 0.0;
    }
    let x = (hz / ADAPTIVE_LOW_HZ).ln() / (ADAPTIVE_HIGH_HZ / ADAPTIVE_LOW_HZ).ln();
    1.0 - smooth_step(x as f32)
}

/// The band of one row of a tile.
struct Row {
    centre: f64,
    lo: f64,
    hi: f64,
    /// Weight of the long window.
    long: f32,
}

/// What every column of a tile needs, shared by the threads that compute them.
struct Columns<'a> {
    /// The audio around the tile, one channel.
    signal: Cow<'a, [f32]>,
    rows: Vec<Row>,
    /// Start of column 0 in `signal` (samples).
    origin: f64,
    column_samples: f64,
    sample_rate: f64,
    order: u32,
    long_order: Option<u32>,
    frames_per_column: usize,
}

/// The analysers of one thread.
struct Analysers {
    main: Analyser,
    long: Option<Analyser>,
}

impl Columns<'_> {
    fn analysers(&self) -> Result<Analysers, SpectralError> {
        Ok(Analysers {
            main: Analyser::new(self.order)?,
            long: self.long_order.map(Analyser::new).transpose()?,
        })
    }

    /// The levels of column `x` into `out`, lowest row first.
    fn compute(&self, x: usize, an: &mut Analysers, out: &mut [f32]) {
        let a = self.origin + x as f64 * self.column_samples;
        let b = a + self.column_samples;
        let frames_for = |size: usize| {
            ((self.column_samples / size as f64).ceil() as usize).clamp(1, self.frames_per_column)
        };
        let main_bin = self.sample_rate / an.main.size as f64;
        an.main
            .analyse_column(&self.signal, a, b, frames_for(an.main.size));
        if let Some(l) = an.long.as_mut() {
            l.analyse_column(&self.signal, a, b, frames_for(l.size));
        }
        for (row, out) in self.rows.iter().zip(out) {
            let mut amp = an.main.band(row.centre, row.lo, row.hi, main_bin);
            if let Some(l) = an.long.as_ref()
                && row.long > 0.0
            {
                let long_bin = self.sample_rate / l.size as f64;
                amp += row.long * (l.band(row.centre, row.lo, row.hi, long_bin) - amp);
            }
            *out = gain_to_db(amp, TILE_FLOOR_DB);
        }
    }
}

/// Columns one thread takes at a time (and between two looks at the cancel flag).
const COLUMN_BLOCK: usize = 16;

/// Computes the tile `request` describes from `snapshot`, on the caller's thread.
///
/// # Errors
/// [`SpectralError::Cancelled`] (checked every few columns) and [`SpectralError::Fft`].
pub fn spectrogram_tile(
    snapshot: &DocumentSnapshot,
    request: &TileRequest,
    job: &mut Job<'_>,
) -> Result<SpectrogramTile, SpectralError> {
    spectrogram_tile_with(snapshot, request, TileEffort::FULL, job)
}

/// [`spectrogram_tile`] with a chosen `effort`: a quick picture first, or the same picture
/// sooner on several threads.
///
/// # Errors
/// As [`spectrogram_tile`].
pub fn spectrogram_tile_with(
    snapshot: &DocumentSnapshot,
    request: &TileRequest,
    effort: TileEffort,
    job: &mut Job<'_>,
) -> Result<SpectrogramTile, SpectralError> {
    let sr = snapshot.sample_rate;
    let nyquist = sr * 0.5;
    let f_max = request.f_max.min(nyquist).max(0.0);
    let f_min = request.f_min.clamp(0.0, f_max);
    let (width, height) = (request.width, request.height);
    let mut tile = SpectrogramTile {
        width,
        height,
        db: vec![TILE_FLOOR_DB; width * height],
        t0: request.t0,
        t1: request.t1,
        f_min,
        f_max,
        scale: request.scale,
    };
    if width == 0 || height == 0 || request.t1 <= request.t0 || f_max <= f_min {
        job.report(1.0)?;
        return Ok(tile);
    }
    let order = request.fft_order.clamp(MIN_TILE_ORDER, MAX_TILE_ORDER);
    let wide = (order + 2).min(MAX_TILE_ORDER);
    let long_order = (request.adaptive && wide > order && f_min < ADAPTIVE_HIGH_HZ).then_some(wide);
    let reach = (1usize << long_order.unwrap_or(order)) / 2 + 1;

    // The signal the tile needs (its time span plus half the longest window on each side), as
    // one channel: a single channel is read where it is, several are averaged.
    let len = snapshot.len();
    let first = ((request.t0 * sr).floor() as i64 - reach as i64).max(0) as usize;
    let end = (((request.t1 * sr).ceil() as i64 + reach as i64).max(0) as usize).min(len);
    let span = end.saturating_sub(first);
    let signal = match request.channel {
        _ if span == 0 => Cow::Owned(Vec::new()),
        Some(c) => snapshot.audio.get(c).map_or_else(
            || Cow::Owned(vec![0.0; span]),
            |c| Cow::Borrowed(&c[first..end]),
        ),
        None => {
            let mut sum = vec![0.0f32; span];
            let share = 1.0 / snapshot.audio.len().max(1) as f32;
            for c in snapshot.audio.iter() {
                for (s, v) in sum.iter_mut().zip(&c[first..end]) {
                    *s += v * share;
                }
            }
            Cow::Owned(sum)
        }
    };

    let rows = (0..height)
        .map(|y| {
            let at = |k: f64| request.scale.frequency_at(k / height as f64, f_min, f_max);
            let centre = at(y as f64 + 0.5);
            Row {
                centre,
                lo: at(y as f64),
                hi: at(y as f64 + 1.0),
                long: long_window_weight(centre),
            }
        })
        .collect();
    let columns = Columns {
        signal,
        rows,
        origin: request.t0 * sr - first as f64,
        column_samples: (request.t1 - request.t0) * sr / width as f64,
        sample_rate: sr,
        order,
        long_order,
        frames_per_column: effort.frames_per_column.clamp(1, MAX_FRAMES_PER_COLUMN),
    };

    let blocks = width.div_ceil(COLUMN_BLOCK);
    let threads = effort.threads.clamp(1, blocks);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let cancel = job.cancel;
    // Takes blocks until none is left; a block's levels are column after column.
    let work = |before: &mut dyn FnMut(usize) -> Result<(), SpectralError>|
     -> Result<Vec<(usize, Vec<f32>)>, SpectralError> {
        let mut an = columns.analysers()?;
        let mut done = Vec::new();
        loop {
            let block = next.fetch_add(1, Ordering::Relaxed);
            if block >= blocks {
                return Ok(done);
            }
            before(block)?;
            let x0 = block * COLUMN_BLOCK;
            let count = COLUMN_BLOCK.min(width - x0);
            let mut out = vec![0.0f32; count * height];
            for (k, column) in out.chunks_exact_mut(height).enumerate() {
                columns.compute(x0 + k, &mut an, column);
            }
            done.push((x0, out));
        }
    };
    let parts = std::thread::scope(|s| {
        let helpers: Vec<_> = (1..threads)
            .map(|_| {
                s.spawn(|| {
                    work(&mut |_| {
                        let ended = stop.load(Ordering::Relaxed)
                            || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
                        if ended {
                            Err(SpectralError::Cancelled)
                        } else {
                            Ok(())
                        }
                    })
                })
            })
            .collect();
        let mine = work(&mut |block| job.report(block as f64 / blocks as f64));
        if mine.is_err() {
            stop.store(true, Ordering::Relaxed);
        }
        let mut parts = vec![mine];
        for h in helpers {
            parts.push(h.join().unwrap_or(Err(SpectralError::Cancelled)));
        }
        parts
    });
    for part in parts {
        for (x0, levels) in part? {
            for (k, column) in levels.chunks_exact(height).enumerate() {
                for (y, &db) in column.iter().enumerate() {
                    tile.db[y * width + x0 + k] = db;
                }
            }
        }
    }
    job.report(1.0)?;
    Ok(tile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectral_edit::document::SpectralDocument;
    use core::sync::atomic::AtomicBool;

    const SR: f64 = 48_000.0;

    fn sine_doc(freqs: &[(f64, f32)], seconds: f64) -> DocumentSnapshot {
        let len = (seconds * SR) as usize;
        let left: Vec<f32> = (0..len)
            .map(|i| {
                freqs
                    .iter()
                    .map(|&(f, a)| {
                        a * (2.0 * core::f64::consts::PI * f * i as f64 / SR).sin() as f32
                    })
                    .sum()
            })
            .collect();
        let mut d = SpectralDocument::new();
        d.set_audio(vec![left, vec![0.0; len]], SR, "sine");
        d.snapshot()
    }

    fn request(scale: FrequencyScale) -> TileRequest {
        TileRequest {
            channel: Some(0),
            t0: 0.25,
            t1: 0.75,
            f_min: 20.0,
            f_max: 24_000.0,
            width: 32,
            height: 256,
            scale,
            fft_order: 12,
            adaptive: false,
        }
    }

    #[test]
    fn threads_do_not_change_a_level_and_fewer_frames_keep_the_picture() {
        let snap = sine_doc(&[(110.0, 0.4), (3000.0, 0.2)], 4.0);
        for (t0, t1, channel) in [(0.0, 4.0, Some(0)), (-0.1, 0.4, None), (1.0, 1.05, Some(7))] {
            let mut req = request(FrequencyScale::Log);
            (req.t0, req.t1, req.channel) = (t0, t1, channel);
            (req.width, req.height, req.adaptive) = (101, 64, true);
            let one = spectrogram_tile(&snap, &req, &mut Job::new()).unwrap();
            for threads in [2, 5, 64] {
                let effort = TileEffort::FULL.on_threads(threads);
                let many = spectrogram_tile_with(&snap, &req, effort, &mut Job::new()).unwrap();
                assert_eq!(one, many, "{threads} threads, {t0}..{t1}");
            }
            let quick = TileEffort::FULL.with_frames(1);
            let quick = spectrogram_tile_with(&snap, &req, quick, &mut Job::new()).unwrap();
            assert_eq!((quick.width, quick.height), (101, 64));
        }
    }

    #[test]
    fn a_cancelled_tile_stops_every_thread() {
        let snap = sine_doc(&[(110.0, 0.4)], 2.0);
        let flag = AtomicBool::new(true);
        let mut job = Job::new().with_cancel(&flag);
        let effort = TileEffort::FULL.on_threads(4);
        let r = spectrogram_tile_with(&snap, &request(FrequencyScale::Log), effort, &mut job);
        assert_eq!(r.unwrap_err(), SpectralError::Cancelled);
    }

    #[test]
    fn a_sine_reads_its_level_in_its_row_and_nothing_far_away() {
        let snap = sine_doc(&[(1000.0, 0.5)], 1.0);
        for scale in [
            FrequencyScale::Linear,
            FrequencyScale::Log,
            FrequencyScale::Mel,
        ] {
            let tile = spectrogram_tile(&snap, &request(scale), &mut Job::new()).unwrap();
            assert_eq!(tile.db.len(), 32 * 256);
            let row = tile.row_of(1000.0).unwrap();
            let level = tile.at(16, row);
            assert!((level + 6.02).abs() < 0.6, "{scale:?}: {level} dB");
            let far = tile.at(16, tile.row_of(8000.0).unwrap());
            assert!(far < -90.0, "{scale:?}: {far} dB at 8 kHz");
        }
    }

    #[test]
    fn worker_threads_share_one_snapshot() {
        let snap = sine_doc(&[(1000.0, 0.5), (3000.0, 0.25)], 1.0);
        let r = request(FrequencyScale::Log);
        let alone = spectrogram_tile(&snap, &r, &mut Job::new()).unwrap();
        let tiles: Vec<SpectrogramTile> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..4)
                .map(|_| s.spawn(|| spectrogram_tile(&snap, &r, &mut Job::new()).unwrap()))
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        assert!(tiles.iter().all(|t| *t == alone));
    }

    #[test]
    fn channels_are_chosen_or_averaged() {
        let snap = sine_doc(&[(1000.0, 0.5)], 1.0);
        let mut r = request(FrequencyScale::Log);
        r.channel = Some(1);
        let silent = spectrogram_tile(&snap, &r, &mut Job::new()).unwrap();
        assert!(silent.db.iter().all(|v| *v == TILE_FLOOR_DB));
        r.channel = None;
        let mix = spectrogram_tile(&snap, &r, &mut Job::new()).unwrap();
        let level = mix.at(10, mix.row_of(1000.0).unwrap());
        assert!(
            (level + 12.04).abs() < 0.6,
            "average of a sine and silence: {level}"
        );
        r.channel = Some(5);
        let missing = spectrogram_tile(&snap, &r, &mut Job::new()).unwrap();
        assert!(missing.db.iter().all(|v| *v == TILE_FLOOR_DB));
    }

    #[test]
    fn the_scales_map_rows_to_frequencies_and_back() {
        for scale in [
            FrequencyScale::Linear,
            FrequencyScale::Log,
            FrequencyScale::Mel,
        ] {
            for x in [0.0, 0.3, 0.9] {
                let hz = scale.frequency_at(x, 20.0, 20_000.0);
                assert!(
                    (scale.fraction_of(hz, 20.0, 20_000.0) - x).abs() < 1e-9,
                    "{scale:?}"
                );
            }
        }
        // An octave per tenth of a log scale over 10 octaves.
        assert!((FrequencyScale::Log.frequency_at(0.1, 20.0, 20_480.0) - 40.0).abs() < 1e-9);
    }

    #[test]
    fn a_zoomed_out_column_still_shows_a_short_burst() {
        // A 5 ms burst in 10 s of silence; 20 columns of half a second each.
        let len = (10.0 * SR) as usize;
        let mut left = vec![0.0f32; len];
        let at = (3.1 * SR) as usize;
        for i in 0..240 {
            left[at + i] =
                0.5 * (2.0 * core::f64::consts::PI * 2000.0 * i as f64 / SR).sin() as f32;
        }
        let mut d = SpectralDocument::new();
        d.set_audio(vec![left], SR, "burst");
        let mut r = request(FrequencyScale::Log);
        r.t0 = 0.0;
        r.t1 = 10.0;
        r.width = 20;
        r.fft_order = 10;
        let tile = spectrogram_tile(&d.snapshot(), &r, &mut Job::new()).unwrap();
        let row = tile.row_of(2000.0).unwrap();
        assert!(tile.at(6, row) > -60.0, "burst column: {}", tile.at(6, row));
        assert_eq!(tile.at(15, row), TILE_FLOOR_DB);
    }

    #[test]
    fn adaptive_resolution_separates_close_bass_notes() {
        // 100 and 180 Hz: the 1024-point window (47 Hz bins) blurs them together, the long one
        // does not.
        let snap = sine_doc(&[(100.0, 0.5), (180.0, 0.5)], 2.0);
        let mut r = request(FrequencyScale::Linear);
        r.t0 = 0.5;
        r.t1 = 1.5;
        r.f_min = 0.0;
        r.f_max = 400.0;
        r.height = 80;
        r.fft_order = 10;
        let dip = |tile: &SpectrogramTile| {
            let peak = tile.at(16, tile.row_of(100.0).unwrap());
            let between = tile.at(16, tile.row_of(140.0).unwrap());
            peak - between
        };
        let plain = spectrogram_tile(&snap, &r, &mut Job::new()).unwrap();
        r.adaptive = true;
        let adaptive = spectrogram_tile(&snap, &r, &mut Job::new()).unwrap();
        assert!(
            dip(&adaptive) > dip(&plain) + 6.0,
            "{} vs {}",
            dip(&adaptive),
            dip(&plain)
        );
        // Highs are untouched by the blend.
        assert!(long_window_weight(2000.0) == 0.0 && long_window_weight(500.0) == 1.0);
    }

    #[test]
    fn a_cancelled_tile_stops_and_an_empty_request_is_silent() {
        let snap = sine_doc(&[(1000.0, 0.5)], 1.0);
        let flag = AtomicBool::new(true);
        let mut job = Job::new().with_cancel(&flag);
        assert_eq!(
            spectrogram_tile(&snap, &request(FrequencyScale::Log), &mut job),
            Err(SpectralError::Cancelled)
        );
        let mut r = request(FrequencyScale::Log);
        r.width = 0;
        assert!(
            spectrogram_tile(&snap, &r, &mut Job::new())
                .unwrap()
                .db
                .is_empty()
        );
        let mut r = request(FrequencyScale::Log);
        r.f_max = 100_000.0;
        assert_eq!(
            spectrogram_tile(&snap, &r, &mut Job::new()).unwrap().f_max,
            24_000.0
        );
    }
}
