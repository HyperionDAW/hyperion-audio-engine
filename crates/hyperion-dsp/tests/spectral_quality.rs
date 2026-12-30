//! Quality bench of the spectral editor: every repair, clean-up, separation and selection tool
//! on synthetic sounds whose clean version is known. Nothing is asserted about quality (only
//! that samples stay finite); the printed figures are compared between two versions.
//!
//! Run with
//! `cargo test --release -p hyperion-dsp --test spectral_quality -- --ignored --nocapture`.
//! With `HYP_SPECTRAL_RENDERS=<dir>` the clean, damaged and processed audio of every case is
//! written there as 32-bit float WAV.
//!
//! The `real_*` benches do the same on real recordings with a known clean version, listed in
//! `repair.tsv` of the folder `HYP_SPECTRAL_SET`; without it they print a warning and end.
//! `HYP_SPECTRAL_FULL=1` runs every combination, `HYP_SPECTRAL_WORKERS` sets how many cases
//! run at once, `HYP_SPECTRAL_TOOLS` names the only tools to run (ids with commas between) and
//! `HYP_SPECTRAL_STEPS=1` also runs each step of Enhance alone. Their areas start with `real-`.
//!
//! One line per case: `Q|area|tool|setting|material|defect|metric=value|...|ms=time`. A tool
//! that refuses prints `error=...` in place of the metrics, one that tells what it did puts
//! `says=...` in front of them. All levels and ratios are in dB and clamped to ±120. `floor_x`
//! is what the 1.x version had to reach for the metric `x`, on the same test sound. Names used
//! by more than one case:
//!
//! - `snr_in`, `snr_out`: clean energy over error energy, before and after. Higher is better.
//!   Every level change counts as an error.
//! - `sisdr_in`, `sisdr_out`: the same with one overall gain taken out (scale-invariant).
//!   Higher is better.
//! - `lsd_in`, `lsd_out`: log-spectral distance to the clean sound. Lower is better.
//! - `level`: level after the tool relative to the clean sound. 0 is best.
//! - `null`: error made on a sound without the defect, relative to that sound. Lower is better.
//! - `outside`: change where nothing should change, relative to the sound. Lower is better.
//! - `edge`, `edge_ref`: largest sample step at the borders over the average step around them,
//!   processed and clean. `edge` should not be above `edge_ref`.
//! - `cut`: how far the added defect went down (error before over error after). Higher is
//!   better; damage to the wanted sound counts against it.
//!
//! More names of the `real_*` benches:
//!
//! - `noise_cut`: drop of the sound in the pauses, where only the fault is heard. Higher is
//!   better. `cut_under`: the same while the wanted sound plays.
//! - `loss`, `loss_low`, `loss_mid`, `loss_high`: energy of the clean sound that went missing
//!   (everything, below 200 Hz, 200 Hz to 4 kHz, above 4 kHz), `low_worst` in the worst
//!   quarter second below 200 Hz. 0 is best.
//! - `dropped`: percentage of the clearly audible tiles of the clean sound that fell by more
//!   than 6 dB. 0 is best.
//! - `musical`: [`cell_kurtosis`] in the pauses over that of the noise before. 1 is best.
//! - `pumping`: movement of the noise in the pauses near the sound, dB. 0 is best.
//! - `attacks`, `attacks_hit`: hits in the clean sound and how many the tool damaged.
//! - `fair`: 0 if the tool is not made for that kind of sound.
//! - `seconds`: length of the sound, to set `ms` against.
//!
//! `enhance_of_sounds` reads a list of any other sounds from `HYP_SPECTRAL_LIST` and prints what
//! Enhance says it repaired in each.
#![allow(
    clippy::print_stdout,
    reason = "the printed figures are the purpose of this bench"
)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "test signals are short and sample positions positive"
)]

use std::f64::consts::{PI, TAU};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

use hyperion_dsp::random::XorShift32;
use hyperion_dsp::spectral::{Complex32, RealFft};
use hyperion_dsp::spectral_edit::assistant::repair_assistant;
use hyperion_dsp::spectral_edit::demo::{DemoParts, demo_band, demo_stems};
use hyperion_dsp::spectral_edit::enhance::EnhanceTool;
use hyperion_dsp::spectral_edit::layers::{
    LayerAnalysis, LayerKind, LayerOptions, analyse_layers, analyse_layers_from_stems,
    render_layer_parts,
};
use hyperion_dsp::spectral_edit::level::loudness_of;
use hyperion_dsp::spectral_edit::smart::{
    HARMONICS_DEFAULT_COUNT, HARMONICS_DEFAULT_WIDTH_SEMITONES, SIMILAR_DEFAULT_SENSITIVITY,
    WAND_DEFAULT_SEARCH_SECONDS, WAND_DEFAULT_TOLERANCE_DB, find_similar, harmonic_select,
    magic_wand,
};
use hyperion_dsp::spectral_edit::utility::{fade_curve, sample_peak, true_peak};
use hyperion_dsp::spectral_edit::{
    DocumentSnapshot, EditWindow, Job, ModuleRegistry, OfflineStft, Params, Planar, Selection,
    SpectralModule, StftLayout, learn_from_selection, render,
};

/// Sample rate of every case but the layer analysis.
const SR: f64 = 48_000.0;

/// Band the log-spectral distance looks at, Hz.
const WIDE: (f64, f64) = (100.0, 16_000.0);

/// A time range (seconds) or a band (Hz).
type Span = (f64, f64);

/// Parameter values set on top of a tool's defaults.
type Set<'a> = &'a [(&'a str, f64)];

/// Named figures of one case.
type Metrics = Vec<(&'static str, f64)>;

// -------------------------------------------------------------------------------- running

/// What a tool listens to before it runs.
enum Learn<'a> {
    /// Nothing.
    None,
    /// A time range of the damaged file.
    Passage(f64, f64),
    /// Another recording.
    From(&'a Planar),
}

/// One tool on one sound.
struct Case<'a> {
    area: &'a str,
    tool: &'a str,
    setting: &'a str,
    material: &'a str,
    defect: &'a str,
    set: Set<'a>,
    sel: Selection,
    learn: Learn<'a>,
    sr: f64,
}

/// A case on the tool's defaults over the whole file at [`SR`].
fn case<'a>(area: &'a str, tool: &'a str, material: &'a str, defect: &'a str) -> Case<'a> {
    Case {
        area,
        tool,
        setting: "default",
        material,
        defect,
        set: &[],
        sel: Selection::default(),
        learn: Learn::None,
        sr: SR,
    }
}

/// The edited file, its sample rate, the render time and what the tool says it did.
struct Out {
    audio: Planar,
    sample_rate: f64,
    ms: f64,
    says: Option<String>,
}

impl Case<'_> {
    fn key(&self) -> [&str; 5] {
        [
            self.area,
            self.tool,
            self.setting,
            self.material,
            self.defect,
        ]
    }

    /// Runs the tool (a fresh one) on `audio` and puts the result back into the file. What
    /// the tool suggests after learning is used unless the case sets it.
    fn process(&self, audio: &Planar) -> Result<Out, String> {
        let registry = ModuleRegistry::with_builtin();
        let module = registry
            .get(self.tool)
            .ok_or_else(|| format!("no tool {}", self.tool))?;
        let specs = module.params();
        let mut params = Params::defaults(specs);
        for &(id, v) in self.set {
            if !params.set(specs, id, v) {
                return Err(format!("no parameter {id}"));
            }
        }
        let snapshot = snapshot_of(audio, self.sr);
        let learned = match &self.learn {
            Learn::None => None,
            Learn::Passage(a, b) => Some(learn_from_selection(
                &snapshot,
                &Selection::time(*a, *b),
                module.as_ref(),
                &params,
                &mut Job::new(),
            )),
            Learn::From(other) => Some(module.learn(other, self.sr, &params, &mut Job::new())),
        };
        if let Some(learned) = learned {
            for (id, v) in learned.map_err(|e| e.to_string())?.suggested {
                if !self.set.iter().any(|(k, _)| *k == id) {
                    params.set(specs, id, v);
                }
            }
        }
        let start = Instant::now();
        let r = render(
            &snapshot,
            &self.sel,
            module.as_ref(),
            &params,
            &mut Job::new(),
        )
        .map_err(|e| e.to_string())?;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let mut out = Planar::with_capacity(r.audio.len());
        for (ch, new) in r.audio.iter().enumerate() {
            let old = audio.get(ch).cloned().unwrap_or_default();
            let mut lane = old[..r.start.min(old.len())].to_vec();
            lane.extend_from_slice(new);
            lane.extend_from_slice(&old[(r.start + r.replaced).min(old.len())..]);
            out.push(lane);
        }
        assert!(
            out.iter().flatten().all(|v| v.is_finite()),
            "{:?}: a sample is not finite",
            self.key()
        );
        let sample_rate = if r.new_sample_rate > 0.0 {
            r.new_sample_rate
        } else {
            self.sr
        };
        Ok(Out {
            audio: out,
            sample_rate,
            ms,
            says: module.result_summary(),
        })
    }

    /// Processes `damaged`, prints the figures `measure` takes from the result and returns
    /// the processed audio. A tool nobody asked for does nothing.
    fn run(
        &self,
        clean: &Planar,
        damaged: &Planar,
        measure: impl FnOnce(&Planar) -> Metrics,
    ) -> Option<Planar> {
        if !asked_for(self.tool) {
            return None;
        }
        match self.process(damaged) {
            Ok(out) => {
                let name = self.key().join("_");
                dump(&name, "clean", clean, self.sr);
                dump(&name, "damaged", damaged, self.sr);
                dump(&name, "processed", &out.audio, out.sample_rate);
                let says = out.says.as_deref().map(|words| ("says", words));
                print_row(self.key(), says.as_slice(), &measure(&out.audio), out.ms);
                Some(out.audio)
            }
            Err(e) => {
                print_row(self.key(), &[("error", &e)], &[], 0.0);
                None
            }
        }
    }

    /// Runs the tool on a sound without the defect: what it does there is damage.
    fn null(&self, clean: &Planar) -> Option<Planar> {
        self.run(clean, clean, |out| null_metrics(clean, out))
    }
}

/// Whether `HYP_SPECTRAL_TOOLS` names `tool`. Without it every tool is asked for.
fn asked_for(tool: &str) -> bool {
    std::env::var("HYP_SPECTRAL_TOOLS")
        .ok()
        .filter(|list| !list.trim().is_empty())
        .is_none_or(|list| list.split(',').any(|id| id.trim() == tool))
}

/// `audio` as a document snapshot.
fn snapshot_of(audio: &Planar, sample_rate: f64) -> DocumentSnapshot {
    DocumentSnapshot {
        audio: Arc::new(audio.clone()),
        sample_rate,
        revision: 0,
    }
}

/// Prints one result line.
fn print_row(key: [&str; 5], texts: &[(&str, &str)], metrics: &[(&str, f64)], ms: f64) {
    let mut line = format!("Q|{}", key.join("|"));
    for (name, text) in texts {
        let text = text.replace(['|', '\n', '\r'], " ");
        line.push_str(&format!("|{name}={text}"));
    }
    for (name, v) in metrics.iter().copied().chain([("ms", ms)]) {
        // No "-0.00", which would differ from "0.00" between two runs.
        let v = if v.abs() < 0.005 { 0.0 } else { v };
        line.push_str(&format!("|{name}={v:.2}"));
    }
    println!("{line}");
}

/// Writes `audio` into the folder of `HYP_SPECTRAL_RENDERS`, if that is set.
fn dump(name: &str, kind: &str, audio: &Planar, sample_rate: f64) {
    let Some(dir) = std::env::var_os("HYP_SPECTRAL_RENDERS").filter(|d| !d.is_empty()) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let file: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = dir.join(format!("{file}_{kind}.wav"));
    let written = std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(&path, wav_bytes(audio, sample_rate)));
    if let Err(e) = written {
        println!("W|cannot write {}: {e}", path.display());
    }
}

/// `audio` as a 32-bit float WAV file.
fn wav_bytes(audio: &Planar, sample_rate: f64) -> Vec<u8> {
    let channels = audio.len().max(1) as u32;
    let frames = audio.iter().map(Vec::len).max().unwrap_or(0);
    let rate = sample_rate.round() as u32;
    let data = frames as u32 * channels * 4;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&(channels as u16).to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * channels * 4).to_le_bytes());
    out.extend_from_slice(&((channels * 4) as u16).to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for i in 0..frames {
        for lane in audio {
            let v = lane.get(i).copied().unwrap_or(0.0);
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

// -------------------------------------------------------------------------------- metrics

/// `a` over `b` (energies) in dB, clamped to ±120; two silences give 0.
fn ratio_db(a: f64, b: f64) -> f64 {
    (10.0 * ((a + 1e-20) / (b + 1e-20)).log10()).clamp(-120.0, 120.0)
}

/// The sample at `seconds`: a time that means a whole sample but lies a rounding error under it
/// (286415.99999999) gives that sample, not the one before.
fn sample_at(seconds: f64) -> usize {
    (seconds.max(0.0) * SR + 1e-4) as usize
}

/// Samples inside any of `spans`, each widened by `margin` seconds, for `n` samples.
fn mask_of(n: usize, spans: &[Span], margin: f64) -> Vec<bool> {
    let mut mask = vec![false; n];
    for &(a, b) in spans {
        let from = sample_at(a - margin);
        let to = sample_at(b + margin).min(n);
        if from < to {
            mask[from..to].fill(true);
        }
    }
    mask
}

/// The samples `mask` leaves out.
fn inverted(mask: &[bool]) -> Vec<bool> {
    mask.iter().map(|m| !m).collect()
}

/// Every sample of `audio`.
fn everywhere(audio: &Planar) -> Vec<bool> {
    vec![true; audio.first().map_or(0, Vec::len)]
}

/// Energy of `reference`, energy of `test` and their dot product where `mask` is set, over
/// the channels of `reference`. Samples `test` does not have count as silence.
fn products(reference: &Planar, test: &Planar, mask: &[bool]) -> (f64, f64, f64) {
    let (mut rr, mut tt, mut rt) = (0.0, 0.0, 0.0);
    for (ch, lane) in reference.iter().enumerate() {
        let other: &[f32] = test.get(ch).map_or(&[], Vec::as_slice);
        for (i, (&r, _)) in lane.iter().zip(mask).enumerate().filter(|(_, (_, m))| **m) {
            let r = f64::from(r);
            let t = f64::from(other.get(i).copied().unwrap_or(0.0));
            rr += r * r;
            tt += t * t;
            rt += r * t;
        }
    }
    (rr, tt, rt)
}

/// Energy of `audio` where `mask` is set.
fn energy(audio: &Planar, mask: &[bool]) -> f64 {
    products(audio, audio, mask).0
}

/// Energy of `test - reference` where `mask` is set.
fn error_energy(reference: &Planar, test: &Planar, mask: &[bool]) -> f64 {
    energy(&difference(reference, test), mask)
}

/// Clean over error energy where `mask` is set, dB. Higher is better.
fn snr(clean: &Planar, test: &Planar, mask: &[bool]) -> f64 {
    ratio_db(energy(clean, mask), error_energy(clean, test, mask))
}

/// Scale-invariant signal-to-distortion ratio where `mask` is set, dB: as [`snr`] after the
/// one gain (over all channels) that fits best. Higher is better.
fn si_sdr(clean: &Planar, test: &Planar, mask: &[bool]) -> f64 {
    let (cc, tt, ct) = products(clean, test, mask);
    let target = ct * ct / cc.max(1e-20);
    ratio_db(target, (tt - target).max(0.0))
}

/// Level of `test` over `clean` where `mask` is set, dB. 0 is best.
fn level_change(clean: &Planar, test: &Planar, mask: &[bool]) -> f64 {
    let (cc, tt, _) = products(clean, test, mask);
    ratio_db(tt, cc)
}

/// `test - reference`, as long as `reference`.
fn difference(reference: &Planar, test: &Planar) -> Planar {
    reference
        .iter()
        .enumerate()
        .map(|(ch, lane)| {
            let other: &[f32] = test.get(ch).map_or(&[], Vec::as_slice);
            lane.iter()
                .enumerate()
                .map(|(i, &r)| other.get(i).copied().unwrap_or(0.0) - r)
                .collect()
        })
        .collect()
}

/// Power spectra (FFT size `2^order`, overlap 4, Hann) of the frames centred inside
/// `spans`, each with its centre in seconds.
fn spectra(x: &[f32], sr: f64, order: u32, spans: &[Span]) -> Vec<(f64, Vec<f32>)> {
    let layout = StftLayout::for_resolution(order, 4, EditWindow::Hann);
    let Ok(mut stft) = OfflineStft::new(layout) else {
        panic!("a power of two is a valid FFT size");
    };
    let mut bins = vec![Complex32::new(0.0, 0.0); layout.bins()];
    let mut out = Vec::new();
    for f in 0..layout.num_frames(x.len()) {
        let t = layout.frame_centre_seconds(f, sr);
        if spans.iter().any(|s| t >= s.0 && t <= s.1) {
            stft.forward(x, layout.frame_start(f), &mut bins);
            out.push((t, bins.iter().map(|b| b.norm_sqr()).collect()));
        }
    }
    out
}

/// Bins of a spectrum of `bins` bins inside `band`.
fn band_bins(bins: usize, sr: f64, band: Span) -> std::ops::Range<usize> {
    let width = sr * 0.5 / (bins - 1) as f64;
    let to = ((band.1 / width).floor() as usize + 1).min(bins);
    let from = ((band.0 / width).ceil() as usize).min(to);
    from..to
}

/// Energy of all channels in a box of time and frequency (2048-point frames centred in
/// `spans`).
fn band_energy(audio: &Planar, spans: &[Span], band: Span) -> f64 {
    let mut sum = 0.0;
    for lane in audio {
        for (_, p) in spectra(lane, SR, 11, spans) {
            sum += p[band_bins(p.len(), SR, band)]
                .iter()
                .map(|&v| f64::from(v))
                .sum::<f64>();
        }
    }
    sum
}

/// Log-spectral distance, dB: the RMS difference of the dB spectra over `band`, averaged
/// over the frames in `spans` and the channels. Both spectra get a floor 80 dB under the
/// loudest clean bin, so differences in silence count for little. Lower is better.
fn lsd(clean: &Planar, test: &Planar, spans: &[Span], band: Span) -> f64 {
    let (mut sum, mut frames) = (0.0, 0usize);
    for (a, b) in clean.iter().zip(test) {
        let (pa, pb) = (spectra(a, SR, 11, spans), spectra(b, SR, 11, spans));
        let top = pa
            .iter()
            .flat_map(|(_, p)| p.iter())
            .fold(1e-6f32, |m, &v| m.max(v));
        let floor = f64::from(top) * 1e-8;
        for ((_, x), (_, y)) in pa.iter().zip(&pb) {
            let bins = band_bins(x.len(), SR, band);
            let count = bins.len().max(1) as f64;
            let square: f64 = x[bins.clone()]
                .iter()
                .zip(&y[bins])
                .map(|(&u, &v)| {
                    let d = 10.0 * ((f64::from(v) + floor) / (f64::from(u) + floor)).log10();
                    d * d
                })
                .sum();
            sum += (square / count).sqrt();
            frames += 1;
        }
    }
    sum / frames.max(1) as f64
}

/// Kurtosis of the power of every cell between 200 Hz and 12 kHz over its bin's average, in
/// the frames of `spans`. Steady noise has about 9; isolated tones that come and go
/// ("musical noise") have far more.
fn cell_kurtosis(audio: &Planar, spans: &[Span]) -> f64 {
    let (mut m2, mut m4, mut cells) = (0.0f64, 0.0f64, 0usize);
    for lane in audio {
        let frames = spectra(lane, SR, 11, spans);
        let Some(first) = frames.first() else {
            continue;
        };
        for b in band_bins(first.1.len(), SR, (200.0, 12_000.0)) {
            let mean =
                frames.iter().map(|(_, p)| f64::from(p[b])).sum::<f64>() / frames.len() as f64;
            if mean < 1e-16 {
                continue;
            }
            for (_, p) in &frames {
                let d = f64::from(p[b]) / mean - 1.0;
                m2 += d * d;
                m4 += d * d * d * d;
                cells += 1;
            }
        }
    }
    if cells == 0 || m2 <= 0.0 {
        return 0.0;
    }
    let n = cells as f64;
    (m4 / n) / (m2 / n).powi(2)
}

/// Largest sample step within 1 ms of any of `borders` over the average step within 20 ms.
/// A click at an edit's border shows as a value above that of the clean sound.
fn edge(audio: &Planar, borders: &[f64]) -> f64 {
    let mut worst = 0.0f64;
    for lane in audio {
        for &t in borders {
            let at = sample_at(t);
            let steps = |reach: f64| {
                let r = (reach * SR) as usize;
                let from = at.saturating_sub(r).min(lane.len());
                let to = (at + r).min(lane.len());
                lane[from..to]
                    .windows(2)
                    .map(|w| f64::from((w[1] - w[0]).abs()))
                    .collect::<Vec<f64>>()
            };
            let around = steps(0.02);
            let mean = around.iter().sum::<f64>() / around.len().max(1) as f64;
            let peak = steps(0.001).into_iter().fold(0.0, f64::max);
            worst = worst.max(peak / mean.max(1e-9));
        }
    }
    worst
}

/// Level of a sine at `hz` within `span` (Hann-windowed correlation), dB; an amplitude of 1
/// gives 0.
fn tone_db(x: &[f32], hz: f64, span: Span) -> f64 {
    let from = ((span.0 * SR) as usize).min(x.len());
    let to = ((span.1 * SR) as usize).clamp(from, x.len());
    let n = (to - from).max(1) as f64;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &v) in x[from..to].iter().enumerate() {
        let w = f64::from(v) * (0.5 - 0.5 * (TAU * i as f64 / n).cos());
        let p = TAU * hz * i as f64 / SR;
        re += w * p.cos();
        im += w * p.sin();
    }
    20.0 * ((4.0 * re.hypot(im) / n).max(1e-6)).log10()
}

/// Average distance of the partial near `hz` from `hz` and its spread over time (standard
/// deviation), both in cents. 0 is best for both.
fn pitch_of(x: &[f32], hz: f64) -> (f64, f64) {
    let end = x.len() as f64 / SR;
    let mut cents = Vec::new();
    for (_, p) in spectra(x, SR, 12, &[(0.3, end - 0.3)]) {
        let width = SR * 0.5 / (p.len() - 1) as f64;
        let bins = band_bins(p.len(), SR, (hz * 0.94, hz * 1.06));
        let Some(k) = bins.max_by(|&a, &b| p[a].total_cmp(&p[b])) else {
            continue;
        };
        let log = |i: usize| f64::from(p[i].max(1e-20)).ln();
        let (a, b, c) = (log(k - 1), log(k), log(k + 1));
        let bend = a - 2.0 * b + c;
        let shift = if bend.abs() > 1e-9 {
            (0.5 * (a - c) / bend).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        cents.push(1200.0 * ((k as f64 + shift) * width / hz).log2());
    }
    let n = cents.len().max(1) as f64;
    let mean = cents.iter().sum::<f64>() / n;
    let spread = (cents.iter().map(|c| (c - mean).powi(2)).sum::<f64>() / n).sqrt();
    (mean, spread)
}

/// The common figures of a clean-up of the whole file.
fn restored(clean: &Planar, damaged: &Planar, out: &Planar) -> Metrics {
    let all = everywhere(clean);
    let whole = [(0.0, 1e9)];
    vec![
        ("snr_in", snr(clean, damaged, &all)),
        ("snr_out", snr(clean, out, &all)),
        ("sisdr_in", si_sdr(clean, damaged, &all)),
        ("sisdr_out", si_sdr(clean, out, &all)),
        ("lsd_in", lsd(clean, damaged, &whole, WIDE)),
        ("lsd_out", lsd(clean, out, &whole, WIDE)),
        ("level", level_change(clean, out, &all)),
    ]
}

/// The common figures of a tool on a sound without its defect.
fn null_metrics(clean: &Planar, out: &Planar) -> Metrics {
    let all = everywhere(clean);
    vec![
        ("null", -snr(clean, out, &all)),
        ("null_si", -si_sdr(clean, out, &all)),
        ("null_lsd", lsd(clean, out, &[(0.0, 1e9)], WIDE)),
        ("level", level_change(clean, out, &all)),
    ]
}

// -------------------------------------------------------------------------------- sounds

/// Uniform value in `0..1`.
fn unit(rng: &mut XorShift32) -> f64 {
    f64::from(rng.next_bipolar()) * 0.5 + 0.5
}

/// Gaussian noise of `n` samples with RMS `rms`.
fn hiss(n: usize, rms: f64, seed: u32) -> Vec<f32> {
    let mut rng = XorShift32::new(seed);
    (0..n)
        .map(|_| {
            let r = (-2.0 * unit(&mut rng).max(1e-9).ln()).sqrt();
            (rms * r * (TAU * unit(&mut rng)).cos()) as f32
        })
        .collect()
}

/// Adds `f(seconds)` to the samples of `x` inside `span`.
fn add(x: &mut [f32], span: Span, mut f: impl FnMut(f64) -> f64) {
    let from = (span.0.max(0.0) * SR) as usize;
    let to = (span.1.max(0.0) * SR) as usize;
    for (i, v) in x.iter_mut().enumerate().take(to).skip(from) {
        *v += f(i as f64 / SR) as f32;
    }
}

/// Smooth fade in at the start and out at the end of `span`, 0..1.
fn fades(t: f64, span: Span, fade_in: f64, fade_out: f64) -> f64 {
    let a = ((t - span.0) / fade_in).clamp(0.0, 1.0);
    let x = a.min(((span.1 - t) / fade_out).clamp(0.0, 1.0));
    x * x * (3.0 - 2.0 * x)
}

/// Scales `x` to the peak `peak`.
fn to_peak(x: &mut [f32], peak: f32) {
    let top = x.iter().fold(1e-9f32, |m, v| m.max(v.abs()));
    for v in x.iter_mut() {
        *v *= peak / top;
    }
}

/// Sum of sounds of the same shape.
fn sum(parts: &[&Planar]) -> Planar {
    let mut out: Planar = parts.first().map(|p| (*p).clone()).unwrap_or_default();
    for p in parts.iter().skip(1) {
        for (o, lane) in out.iter_mut().zip(*p) {
            for (a, b) in o.iter_mut().zip(lane) {
                *a += b;
            }
        }
    }
    out
}

/// `audio` times `gain`.
fn scaled(audio: &Planar, gain: f64) -> Planar {
    audio
        .iter()
        .map(|c| c.iter().map(|&v| (f64::from(v) * gain) as f32).collect())
        .collect()
}

/// One channel: the average of all.
fn mono(audio: &Planar) -> Planar {
    let k = 1.0 / audio.len().max(1) as f32;
    let n = audio.first().map_or(0, Vec::len);
    vec![
        (0..n)
            .map(|i| audio.iter().map(|c| c[i]).sum::<f32>() * k)
            .collect(),
    ]
}

/// `x` in both channels.
fn stereo(x: &[f32]) -> Planar {
    vec![x.to_vec(), x.to_vec()]
}

/// `x` with its spectrum multiplied by `response(hz)`.
fn shaped(x: &[f32], response: impl Fn(f64) -> Complex32) -> Vec<f32> {
    let n = (x.len() + 8192).next_power_of_two();
    let Ok(mut fft) = RealFft::new(n) else {
        panic!("a power of two is a valid FFT size");
    };
    let mut bins = vec![Complex32::new(0.0, 0.0); n / 2 + 1];
    fft.forward(x, &mut bins);
    for (k, b) in bins.iter_mut().enumerate() {
        *b *= response(k as f64 * SR / n as f64);
    }
    let mut out = vec![0.0f32; n];
    fft.inverse(&bins, &mut out);
    out.truncate(x.len());
    out
}

/// A real response of [`shaped`].
fn real(gain: f64) -> Complex32 {
    Complex32::new(gain as f32, 0.0)
}

/// `x` convolved with `ir`, as long as `x`.
fn convolved(x: &[f32], ir: &[f32]) -> Vec<f32> {
    let n = (x.len() + ir.len()).next_power_of_two();
    let Ok(mut fft) = RealFft::new(n) else {
        panic!("a power of two is a valid FFT size");
    };
    let mut a = vec![Complex32::new(0.0, 0.0); n / 2 + 1];
    let mut b = a.clone();
    fft.forward(x, &mut a);
    fft.forward(ir, &mut b);
    for (u, v) in a.iter_mut().zip(&b) {
        *u *= *v;
    }
    let mut out = vec![0.0f32; n];
    fft.inverse(&a, &mut out);
    out.truncate(x.len());
    out
}

/// A held 220 Hz tone of `partials` harmonics with a 5.5 Hz vibrato of ±30 cents.
fn tone(seconds: f64, partials: u32) -> Vec<f32> {
    let mut x = vec![0.0f32; (seconds * SR) as usize];
    let mut phase = 0.0;
    add(&mut x, (0.0, seconds), |t| {
        phase += 220.0 * (30.0 / 1200.0 * (TAU * 5.5 * t).sin()).exp2() / SR;
        let y: f64 = (1..=partials)
            .map(|h| (TAU * f64::from(h) * phase + f64::from(h)).sin() / f64::from(h))
            .sum();
        0.2 * y * fades(t, (0.0, seconds), 0.05, 0.05)
    });
    x
}

/// Plucked chords, a new one every half second; the notes alternate between hard left and
/// hard right.
fn pluck(seconds: f64) -> Planar {
    const CHORDS: [[f64; 4]; 4] = [
        [220.0, 261.63, 329.63, 440.0],
        [174.61, 220.0, 349.23, 523.25],
        [196.0, 246.94, 392.0, 587.33],
        [164.81, 246.94, 329.63, 493.88],
    ];
    let n = (seconds * SR) as usize;
    let mut out = vec![vec![0.0f32; n]; 2];
    for k in 0..(seconds / 0.5) as usize {
        for (j, hz) in CHORDS[k % 4].iter().enumerate() {
            let start = k as f64 * 0.5 + j as f64 * 0.012;
            add(&mut out[j % 2], (start, start + 1.4), |t| {
                let t = t - start;
                let y: f64 = (1..=12)
                    .map(f64::from)
                    .map(|h| {
                        (TAU * hz * h * t + h).sin() * (-t * (1.8 + 0.7 * h)).exp() / h.powf(1.2)
                    })
                    .sum();
                y * fades(t, (0.0, 1.4), 0.002, 0.1)
            });
        }
    }
    let top = f64::from(sample_peak(&out)).max(1e-9);
    scaled(&out, 0.5 / top)
}

/// Kick, snare and hats at 120 beats a minute.
fn drums(seconds: f64) -> Vec<f32> {
    let mut x = vec![0.0f32; (seconds * SR) as usize];
    let mut rng = XorShift32::new(77);
    for k in 0..(seconds / 0.25) as usize {
        let start = k as f64 * 0.25;
        match k % 4 {
            0 => add(&mut x, (start, start + 0.24), |t| {
                let t = t - start;
                let phase = 48.0 * t + 4.0 * (1.0 - (-t * 30.0).exp());
                0.9 * (TAU * phase).sin() * (-t * 14.0).exp()
            }),
            2 => add(&mut x, (start, start + 0.24), |t| {
                let t = t - start;
                let noise = f64::from(rng.next_bipolar()) * (-t * 26.0).exp();
                0.5 * noise + 0.35 * (TAU * 190.0 * t).sin() * (-t * 32.0).exp()
            }),
            _ => {}
        }
        let mut last = 0.0;
        add(&mut x, (start, start + 0.08), |t| {
            let v = f64::from(rng.next_bipolar());
            let high = v - last;
            last = v;
            0.12 * high * (-(t - start) * 70.0).exp()
        });
    }
    to_peak(&mut x, 0.5);
    x
}

/// Speech-like sound and where its parts are.
struct Speech {
    audio: Planar,
    voiced: Vec<Span>,
    fricatives: Vec<Span>,
    pauses: Vec<Span>,
}

impl Speech {
    /// The first voiced syllable that starts at or after `t`.
    fn voiced_after(&self, t: f64) -> Span {
        self.voiced
            .iter()
            .copied()
            .find(|s| s.0 >= t)
            .unwrap_or((t, t + 0.16))
    }

    /// Mask of the voiced syllables.
    fn voiced_mask(&self) -> Vec<bool> {
        mask_of(self.audio[0].len(), &self.voiced, 0.0)
    }
}

/// Syllables of a glottal pulse train through three moving formants, with fricatives before
/// every second one (their level is `sibilance`, 1 for natural) and a pause after every
/// fifth. The first `lead` seconds are silent.
fn speech(seconds: f64, lead: f64, sibilance: f64, seed: u32) -> Speech {
    const VOWELS: [[f64; 3]; 5] = [
        [730.0, 1090.0, 2440.0],
        [530.0, 1840.0, 2480.0],
        [270.0, 2290.0, 3010.0],
        [570.0, 840.0, 2410.0],
        [300.0, 870.0, 2240.0],
    ];
    let n = (seconds * SR) as usize;
    let mut rng = XorShift32::new(seed);
    let mut x = vec![0.0f32; n];
    let (mut voiced, mut fricatives, mut pauses) = (Vec::new(), Vec::new(), Vec::new());
    if lead > 0.0 {
        pauses.push((0.0, lead));
    }
    let mut t = lead;
    let mut k = 0usize;
    while t + 0.45 < seconds {
        if k % 2 == 1 {
            fricatives.push((t, t + 0.09));
            t += 0.09;
        }
        let end = t + 0.16 + 0.12 * unit(&mut rng);
        let pitch = 112.0 + 9.0 * (k % 4) as f64;
        add_syllable(
            &mut x,
            (t, end),
            [VOWELS[k % 5], VOWELS[(3 * k + 2) % 5]],
            pitch,
        );
        voiced.push((t, end));
        t = end + 0.02;
        k += 1;
        if k.is_multiple_of(5) {
            pauses.push((t, (t + 0.35).min(seconds)));
            t += 0.35;
        }
    }
    if t < seconds {
        pauses.push((t, seconds));
    }
    to_peak(&mut x, 0.5);
    let mut noise = vec![0.0f32; n];
    for &span in &fricatives {
        add(&mut noise, span, |t| {
            f64::from(rng.next_bipolar()) * fades(t, span, 0.015, 0.02)
        });
    }
    for (a, b) in x.iter_mut().zip(band_noise(&noise, (3500.0, 11_000.0))) {
        *a += (0.15 * sibilance) as f32 * b;
    }
    Speech {
        audio: vec![x],
        voiced,
        fricatives,
        pauses,
    }
}

/// `noise` between the edges of `band`, with skirts of 24 dB per octave.
fn band_noise(noise: &[f32], band: Span) -> Vec<f32> {
    shaped(noise, |hz| {
        let low = 1.0 / (1.0 + (band.0 / hz.max(1.0)).powi(4));
        real(low / (1.0 + (hz / band.1).powi(4)))
    })
}

/// One syllable: the formants glide from `vowels[0]` to `vowels[1]`.
fn add_syllable(x: &mut [f32], span: Span, vowels: [[f64; 3]; 2], pitch: f64) {
    const WIDTHS: [f64; 3] = [80.0, 100.0, 140.0];
    const GAINS: [f64; 3] = [1.0, 0.7, 0.45];
    let mut state = [[0.0f64; 2]; 3];
    let (mut phase, mut previous) = (0.0f64, 0.0f64);
    add(x, span, |t| {
        let at = (t - span.0) / (span.1 - span.0);
        phase = (phase + pitch * (1.0 + 0.12 * (PI * at).sin() - 0.06 * at) / SR).fract();
        let flow = if phase < 0.6 {
            let p = phase / 0.6;
            6.75 * p * p * (1.0 - p)
        } else {
            0.0
        };
        let drive = (flow - previous) * fades(t, span, 0.015, 0.04);
        previous = flow;
        let mut y = 0.0;
        for (k, s) in state.iter_mut().enumerate() {
            let hz = vowels[0][k] + (vowels[1][k] - vowels[0][k]) * at;
            let r = (-PI * WIDTHS[k] / SR).exp();
            let v = drive * (1.0 - r) + 2.0 * r * (TAU * hz / SR).cos() * s[0] - r * r * s[1];
            s[1] = s[0];
            s[0] = v;
            y += GAINS[k] * v;
        }
        y
    });
}

/// The parts of a dense stereo mix.
struct Stems {
    vocal: Planar,
    bass: Planar,
    drums: Planar,
    other: Planar,
}

impl Stems {
    /// The mix.
    fn mix(&self) -> Planar {
        sum(&[&self.vocal, &self.bass, &self.drums, &self.other])
    }
}

/// Speech, bass and drums in the middle, plucked chords to the sides.
fn stems(seconds: f64) -> Stems {
    let mut bass = vec![0.0f32; (seconds * SR) as usize];
    for k in 0..(seconds / 0.5) as usize {
        let hz = [55.0, 43.65, 49.0, 41.2][k % 4];
        let span = (k as f64 * 0.5, k as f64 * 0.5 + 0.48);
        add(&mut bass, span, |t| {
            let y: f64 = (1..=5)
                .map(f64::from)
                .map(|h| (TAU * hz * h * (t - span.0)).sin() / (h * h))
                .sum();
            0.18 * y * fades(t, span, 0.008, 0.05)
        });
    }
    Stems {
        vocal: stereo(&scaled(&speech(seconds, 0.0, 1.0, 5).audio, 0.6)[0]),
        bass: stereo(&bass),
        drums: scaled(&stereo(&drums(seconds)), 0.45),
        other: scaled(&pluck(seconds), 0.5),
    }
}

/// `clean` plus `extra` in every channel.
fn plus(clean: &Planar, extra: &[f32]) -> Planar {
    clean
        .iter()
        .map(|c| c.iter().zip(extra).map(|(a, b)| a + b).collect())
        .collect()
}

/// A sine of `amp` at `hz` within `span` with 5 ms fades, `n` samples in all.
fn beep(n: usize, hz: f64, amp: f64, span: Span) -> Vec<f32> {
    let mut x = vec![0.0f32; n];
    add(&mut x, span, |t| {
        amp * (TAU * hz * t).sin() * fades(t, span, 0.005, 0.005)
    });
    x
}

/// Steady 440 Hz at `amp`.
fn a440(seconds: f64, amp: f64) -> Planar {
    let mut x = vec![0.0f32; (seconds * SR) as usize];
    add(&mut x, (0.0, seconds), |t| amp * (TAU * 440.0 * t).sin());
    vec![x]
}

// -------------------------------------------------------------------------------- repair

/// A beep over music and speech, and dropouts.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn repair() {
    let music = mono(&pluck(5.0));
    let voice = speech(5.0, 0.2, 1.0, 11);
    let syllable = voice.voiced_after(2.0);
    beeps("repair", "pluck", &music, (2.1, 2.3));
    beeps("repair", "speech", &voice.audio, syllable);
    beep_like_1x();
    let held: Planar = vec![tone(5.0, 12)];
    let mid = 0.5 * (syllable.0 + syllable.1);
    for (material, clean, at) in [
        ("tone", &held, 2.1),
        ("pluck", &music, 2.13),
        ("speech", &voice.audio, mid),
    ] {
        for (defect, seconds) in [("gap5ms", 0.005), ("gap20ms", 0.02), ("gap80ms", 0.08)] {
            dropout(
                material,
                clean,
                defect,
                (at - 0.5 * seconds, at + 0.5 * seconds),
            );
        }
    }
}

/// Every mode of Spectral Repair and Remove Selection on a 2.5 kHz beep over `clean`, and
/// on the same box without the beep. In the box: `cut` as above, `box_err` the error over
/// the wanted sound (lower is better), `box_level` its level (0 is best). The SNR covers all
/// frequencies during the beep.
fn beeps(area: &str, material: &str, clean: &Planar, span: Span) {
    let band = (2200.0, 2800.0);
    let spans = [span];
    let damaged = plus(clean, &beep(clean[0].len(), 2500.0, 0.15, span));
    let sel = Selection::rect(span.0 - 0.015, span.1 + 0.015, band.0, band.1);
    let inside = mask_of(clean[0].len(), &[(sel.t0, sel.t1)], 0.03);
    let outside = inverted(&inside);
    let borders = [sel.t0, sel.t1];
    let tools: [(&str, &str, Set<'_>); 11] = [
        ("spectral-repair", "default", &[]),
        (
            "spectral-repair",
            "attenuate-vertical",
            &[("direction", 1.0)],
        ),
        ("spectral-repair", "attenuate-both", &[("direction", 2.0)]),
        ("spectral-repair", "replace", &[("mode", 1.0)]),
        (
            "spectral-repair",
            "replace-vertical",
            &[("mode", 1.0), ("direction", 1.0)],
        ),
        ("spectral-repair", "pattern", &[("mode", 2.0)]),
        ("spectral-repair", "partials", &[("mode", 3.0)]),
        ("spectral-repair", "remove", &[("mode", 4.0)]),
        ("spectral-remove", "default", &[]),
        ("spectral-remove", "silence", &[("fill", 1.0)]),
        ("spectral-gain", "minus24", &[("gain", -24.0)]),
    ];
    for (tool, setting, set) in tools {
        let c = Case {
            setting,
            set,
            sel: sel.clone(),
            ..case(area, tool, material, "beep")
        };
        c.run(clean, &damaged, |out| {
            let bad = band_energy(&difference(clean, &damaged), &spans, band);
            let left = band_energy(&difference(clean, out), &spans, band);
            let wanted = band_energy(clean, &spans, band);
            vec![
                ("cut", ratio_db(bad, left)),
                ("box_err", ratio_db(left, wanted)),
                (
                    "box_level",
                    ratio_db(band_energy(out, &spans, band), wanted),
                ),
                ("snr_in", snr(clean, &damaged, &inside)),
                ("snr_out", snr(clean, out, &inside)),
                ("lsd_in", lsd(clean, &damaged, &spans, WIDE)),
                ("lsd_out", lsd(clean, out, &spans, WIDE)),
                ("outside", -snr(&damaged, out, &outside)),
                ("edge", edge(out, &borders)),
                ("edge_ref", edge(clean, &borders)),
            ]
        });
        let c = Case {
            defect: "none",
            ..c
        };
        c.run(clean, clean, |out| {
            let left = band_energy(&difference(clean, out), &spans, band);
            vec![
                ("null", -snr(clean, out, &inside)),
                ("box_err", ratio_db(left, band_energy(clean, &spans, band))),
                ("outside", -snr(clean, out, &outside)),
            ]
        });
    }
}

/// The 1.x test sound: a 3 kHz event over 440 Hz and quiet noise.
fn beep_like_1x() {
    let clean = plus(&a440(3.0, 0.2), &hiss((3.0 * SR) as usize, 0.02, 3));
    let damaged = plus(&clean, &beep(clean[0].len(), 3000.0, 0.5, (1.4, 1.48)));
    for (setting, mode) in [
        ("default", 0.0),
        ("replace", 1.0),
        ("pattern", 2.0),
        ("partials", 3.0),
        ("remove", 4.0),
    ] {
        let c = Case {
            setting,
            set: &[("mode", mode)],
            sel: Selection::rect(1.39, 1.49, 2600.0, 3500.0),
            ..case("repair", "spectral-repair", "a440+noise", "event3k")
        };
        c.run(&clean, &damaged, |out| {
            let at = (1.4, 1.48);
            let (was, is) = (
                tone_db(&damaged[0], 3000.0, at),
                tone_db(&out[0], 3000.0, at),
            );
            let around = (1.35, 1.53);
            let keep = tone_db(&out[0], 440.0, around) - tone_db(&clean[0], 440.0, around);
            vec![
                ("event_cut", was - is),
                ("floor_event_cut", 18.0),
                ("keep440", keep.abs()),
                ("floor_keep440", 1.0),
            ]
        });
    }
}

/// `span` of `clean` silenced and filled again. `gap_snr` (higher is better) and `gap_level`
/// (0 is best) look at the gap alone, the distances at the frames around it.
fn dropout(material: &str, clean: &Planar, defect: &str, span: Span) {
    let n = clean[0].len();
    let gap = mask_of(n, &[span], 0.0);
    let outside = inverted(&gap);
    let damaged: Planar = clean
        .iter()
        .map(|c| {
            let keep = |(&v, &g): (&f32, &bool)| if g { 0.0 } else { v };
            c.iter().zip(&gap).map(keep).collect()
        })
        .collect();
    let near = [(span.0 - 0.02, span.1 + 0.02)];
    let tools: [(&str, &str, Set<'_>); 6] = [
        ("interpolate", "default", &[]),
        ("interpolate", "waveform", &[("method", 1.0)]),
        ("interpolate", "spectral", &[("method", 2.0)]),
        ("spectral-repair", "replace", &[("mode", 1.0)]),
        ("spectral-repair", "pattern", &[("mode", 2.0)]),
        ("spectral-repair", "partials", &[("mode", 3.0)]),
    ];
    for (tool, setting, set) in tools {
        let c = Case {
            setting,
            set,
            sel: Selection::time(span.0, span.1),
            ..case("repair", tool, material, defect)
        };
        c.run(clean, &damaged, |out| {
            vec![
                ("gap_snr", snr(clean, out, &gap)),
                ("gap_level", level_change(clean, out, &gap)),
                ("lsd_in", lsd(clean, &damaged, &near, WIDE)),
                ("lsd_out", lsd(clean, out, &near, WIDE)),
                ("outside", -snr(clean, out, &outside)),
                ("edge", edge(out, &[span.0, span.1])),
                ("edge_ref", edge(clean, &[span.0, span.1])),
            ]
        });
    }
}

// ---------------------------------------------------------------------- clicks and clips

/// Clicks of `len` samples about every `every` seconds, their peaks between `amp.0` and
/// `amp.1`: the damaged sound and where they are.
fn clicked(clean: &Planar, len: usize, amp: Span, every: f64, seed: u32) -> (Planar, Vec<Span>) {
    let mut rng = XorShift32::new(seed);
    let mut lane = clean[0].clone();
    let mut spans = Vec::new();
    let mut at = (0.3 * SR) as usize;
    while at + len < lane.len() {
        let level = amp.0 * (amp.1 / amp.0).powf(unit(&mut rng));
        let mut side = if unit(&mut rng) < 0.5 { -1.0 } else { 1.0 };
        for (i, v) in lane[at..at + len].iter_mut().enumerate() {
            let decay = 1.0 - i as f64 / len as f64;
            *v += (side * level * decay * (0.6 + 0.4 * unit(&mut rng))) as f32;
            if unit(&mut rng) < 0.6 {
                side = -side;
            }
        }
        spans.push((at as f64 / SR, (at + len) as f64 / SR));
        at += len + ((0.5 + unit(&mut rng)) * every * SR) as usize;
    }
    (vec![lane], spans)
}

/// Figures of a click repair: at the clicks, over the file, and `missed`, the percentage of
/// clicks that keep more than half of their height (lower is better).
fn click_metrics(clean: &Planar, damaged: &Planar, out: &Planar, spans: &[Span]) -> Metrics {
    let at = mask_of(clean[0].len(), spans, 0.0005);
    let all = everywhere(clean);
    let (before, after) = (difference(clean, damaged), difference(clean, out));
    let missed = spans
        .iter()
        .filter(|s| {
            let range = (s.0 * SR) as usize..((s.1 * SR) as usize + 1).min(clean[0].len());
            let top = |x: &Planar| x[0][range.clone()].iter().fold(0f32, |m, v| m.max(v.abs()));
            top(&after) > 0.5 * top(&before)
        })
        .count();
    vec![
        ("click_snr_in", snr(clean, damaged, &at)),
        ("click_snr_out", snr(clean, out, &at)),
        ("snr_in", snr(clean, damaged, &all)),
        ("snr_out", snr(clean, out, &all)),
        ("missed", 100.0 * missed as f64 / spans.len().max(1) as f64),
        ("outside", -snr(clean, out, &inverted(&at))),
    ]
}

/// De-click, De-crackle, Mouth De-click and De-clip.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn clicks_and_clips() {
    let music = mono(&pluck(5.0));
    let voice = speech(5.0, 0.2, 1.0, 21).audio;
    let beat: Planar = vec![drums(5.0)];
    let mix = mono(&stems(5.0).mix());
    let sounds = [("pluck", &music), ("speech", &voice), ("drums", &beat)];
    for (material, clean) in sounds {
        let nulls: [(&str, &str, Set<'_>); 5] = [
            ("declick", "default", &[]),
            ("declick", "strong", &[("sensitivity", 8.0)]),
            ("decrackle", "default", &[]),
            ("decrackle", "strong", &[("sensitivity", 9.0)]),
            ("mouth-declick", "default", &[]),
        ];
        for (tool, setting, set) in nulls {
            let c = Case {
                setting,
                set,
                ..case("clicks", tool, material, "none")
            };
            c.null(clean);
        }
        for (defect, len) in [
            ("click1", 1),
            ("click5", 5),
            ("click15", 15),
            ("click30", 30),
        ] {
            let (damaged, spans) = clicked(clean, len, (0.06, 0.6), 0.2, 31);
            let settings: [(&str, Set<'_>); 2] =
                [("default", &[]), ("strong", &[("sensitivity", 8.0)])];
            for (setting, set) in settings {
                let c = Case {
                    setting,
                    set,
                    ..case("clicks", "declick", material, defect)
                };
                c.run(clean, &damaged, |out| {
                    click_metrics(clean, &damaged, out, &spans)
                });
            }
        }
        let (damaged, spans) = clicked(clean, 2, (0.01, 0.08), 0.008, 32);
        let settings: [(&str, Set<'_>); 2] =
            [("default", &[]), ("strong", &[("sensitivity", 9.0)])];
        for (setting, set) in settings {
            let c = Case {
                setting,
                set,
                ..case("clicks", "decrackle", material, "crackle")
            };
            c.run(clean, &damaged, |out| {
                click_metrics(clean, &damaged, out, &spans)
            });
        }
    }
    mouth_clicks();
    let clean = a440(3.0, 0.3);
    let (damaged, spans) = clicked(&clean, 2, (0.5, 0.5001), 0.07, 33);
    case("clicks", "declick", "a440", "pairs").run(&clean, &damaged, |out| {
        let mut m = click_metrics(&clean, &damaged, out, &spans);
        m.push(("floor_snr_out", 30.0));
        m
    });
    for (material, clean) in [("speech", &voice), ("pluck", &music), ("mix", &mix)] {
        clips(material, clean);
    }
    clip_like_1x();
}

/// Short ringing clicks of a dry mouth in speech.
fn mouth_clicks() {
    let voice = speech(5.0, 0.2, 1.0, 22);
    let clean = &voice.audio;
    let mut lane = clean[0].clone();
    let mut spans = Vec::new();
    let mut rng = XorShift32::new(34);
    let mut at = 0.35;
    while at < 4.8 {
        let (level, hz) = (
            0.03 + 0.09 * unit(&mut rng),
            2000.0 + 2500.0 * unit(&mut rng),
        );
        add(&mut lane, (at, at + 0.0025), |t| {
            let t = t - at;
            level * (TAU * hz * t).cos() * (-t * 1400.0).exp()
        });
        spans.push((at, at + 0.0025));
        at += 0.08 + 0.1 * unit(&mut rng);
    }
    let damaged: Planar = vec![lane];
    let settings: [(&str, Set<'_>); 2] = [("default", &[]), ("strong", &[("sensitivity", 8.0)])];
    for (setting, set) in settings {
        let c = Case {
            setting,
            set,
            ..case("clicks", "mouth-declick", "speech", "mouth")
        };
        c.run(clean, &damaged, |out| {
            click_metrics(clean, &damaged, out, &spans)
        });
    }
}

/// De-clip at 3, 6 and 10 dB over the clip level of 0.5. By default the tool turns
/// everything down 3 dB; `snr_raw` and `null_raw` are taken as it comes out, the other
/// figures after the 3 dB are put back. `clip_*` count the clipped samples only; `peak` is
/// the rebuilt peak over the original one (0 is best).
fn clips(material: &str, clean: &Planar) {
    let settings: [(&str, Set<'_>, f64); 2] = [
        ("default", &[], 3.0),
        ("best", &[("quality", 2.0), ("makeup", 0.0)], 0.0),
    ];
    for (setting, set, back_db) in settings {
        let back = 10f64.powf(back_db / 20.0);
        for (defect, over) in [("over3dB", 3.0), ("over6dB", 6.0), ("over10dB", 10.0)] {
            let top = f64::from(sample_peak(clean));
            let loud = scaled(clean, 0.5 * 10f64.powf(over / 20.0) / top);
            let hard: Planar = loud
                .iter()
                .map(|c| c.iter().map(|v| v.clamp(-0.5, 0.5)).collect())
                .collect();
            let cut: Vec<bool> = loud[0].iter().map(|v| v.abs() > 0.5).collect();
            let c = Case {
                setting,
                set,
                ..case("clips", "declip", material, defect)
            };
            c.run(&loud, &hard, |out| {
                let level = scaled(out, back);
                let all = everywhere(&loud);
                let peak = f64::from(sample_peak(&loud));
                vec![
                    ("clip_snr_in", snr(&loud, &hard, &cut)),
                    ("clip_snr_out", snr(&loud, &level, &cut)),
                    ("snr_in", snr(&loud, &hard, &all)),
                    ("snr_out", snr(&loud, &level, &all)),
                    ("snr_raw", snr(&loud, out, &all)),
                    ("outside", -snr(&loud, &level, &inverted(&cut))),
                    ("lsd_out", lsd(&loud, &level, &[(0.0, 1e9)], WIDE)),
                    (
                        "peak",
                        20.0 * (f64::from(sample_peak(&level)) / peak).log10(),
                    ),
                ]
            });
        }
        let c = Case {
            setting,
            set,
            ..case("clips", "declip", material, "none")
        };
        c.run(clean, clean, |out| {
            let mut m = null_metrics(clean, &scaled(out, back));
            m.push(("null_raw", -snr(clean, out, &everywhere(clean))));
            m
        });
    }
}

/// The 1.x test sound: a 15-partial voice cut at 60 % of its peak, the threshold set.
fn clip_like_1x() {
    let mut lane = vec![0.0f32; (3.0 * SR) as usize];
    let mut phase = 0.0;
    add(&mut lane, (0.0, 3.0), |t| {
        phase += (180.0 + 40.0 * (TAU * 0.5 * t).sin()) / SR;
        let y: f64 = (1..=15)
            .map(f64::from)
            .map(|h| (TAU * phase * h + h).sin() / h.powf(0.8))
            .sum();
        0.35 * y
    });
    let clean: Planar = vec![lane];
    let level = sample_peak(&clean) * 0.6;
    let hard: Planar = vec![clean[0].iter().map(|v| v.clamp(-level, level)).collect()];
    let threshold = 20.0 * f64::from(level * 0.999).log10();
    let c = Case {
        setting: "threshold-set",
        set: &[("makeup", 0.0), ("auto", 0.0), ("threshold", threshold)],
        ..case("clips", "declip", "voice15", "at60percent")
    };
    c.run(&clean, &hard, |out| {
        let all = everywhere(&clean);
        let (a, b) = (snr(&clean, &hard, &all), snr(&clean, out, &all));
        vec![
            ("snr_in", a),
            ("snr_out", b),
            ("gain", b - a),
            ("floor_gain", 25.0),
        ]
    });
}

// ----------------------------------------------------------------------------------- noise

/// Broadband noise at 10 and 20 dB and mains hum.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn noise() {
    let voice = speech(6.0, 1.0, 1.0, 41);
    let mut music = mono(&pluck(6.0));
    music[0].rotate_right(SR as usize);
    music[0][..SR as usize].fill(0.0);
    let n = music[0].len();
    let sung = voice.voiced_mask();
    let played = mask_of(n, &[(1.0, 5.9)], 0.0);
    for (material, clean, active) in [("speech", &voice.audio, &sung), ("pluck", &music, &played)] {
        for (defect, ratio) in [("hiss20dB", 20.0), ("hiss10dB", 10.0)] {
            let count = active.iter().filter(|a| **a).count().max(1) as f64;
            let rms = (energy(clean, active) / count).sqrt() * 10f64.powf(-ratio / 20.0);
            hiss_case(material, clean, active, defect, &hiss(n, rms, 42));
        }
        let quiet = mask_of(n, &[(0.1, 0.9)], 0.0);
        let steady = |hz: f64| move |_: f64| hz;
        hum_case(
            material,
            clean,
            &quiet,
            "hum50",
            &hum(n, 0.05, steady(50.0)),
        );
        hum_case(
            material,
            clean,
            &quiet,
            "hum60",
            &hum(n, 0.05, steady(60.0)),
        );
        let drifting = |t: f64| 50.0 + 0.2 * (TAU * 0.12 * t).sin();
        hum_case(
            material,
            clean,
            &quiet,
            "hum50drift",
            &hum(n, 0.05, drifting),
        );
        case("noise", "dehum", material, "none").null(clean);
        let c = Case {
            setting: "base50",
            set: &[("base", 1.0)],
            ..case("noise", "dehum", material, "none")
        };
        c.null(clean);
    }
    hum_like_1x();
}

/// The noise reducers on `clean` plus `noise`; the first second of `clean` is silent and
/// the learned ones listen there. `noise_cut` is how far the noise went down in that second
/// (higher is better), `musical` the [`cell_kurtosis`] of what is left there over that of
/// the noise (1 is natural, more is musical noise), `voice` the level of the wanted sound
/// where it plays, `highs` the same from 4 to 10 kHz (0 is best for both).
fn hiss_case(material: &str, clean: &Planar, active: &[bool], defect: &str, noise: &[f32]) {
    let damaged = plus(clean, noise);
    let only: Planar = vec![noise.to_vec()];
    let quiet = [(0.1, 0.9)];
    let silent = mask_of(noise.len(), &quiet, 0.0);
    let tools: [(&str, &str, Set<'_>, bool); 10] = [
        ("spectral-denoise", "default", &[], true),
        ("spectral-denoise", "minus24", &[("reduction", 24.0)], true),
        ("spectral-denoise", "wiener", &[("algorithm", 0.0)], true),
        (
            "spectral-denoise",
            "subtraction",
            &[("algorithm", 2.0)],
            true,
        ),
        ("spectral-denoise", "gate", &[("algorithm", 3.0)], true),
        ("spectral-denoise", "adaptive", &[("mode", 1.0)], false),
        (
            "spectral-denoise",
            "learned+adaptive",
            &[("mode", 2.0)],
            true,
        ),
        ("voice-denoise", "default", &[], false),
        ("voice-denoise", "minus24", &[("reduction", 24.0)], false),
        ("dialogue-isolate", "default", &[], false),
    ];
    for (tool, setting, set, learns) in tools {
        let c = Case {
            setting,
            set,
            learn: if learns {
                Learn::Passage(0.05, 0.95)
            } else {
                Learn::None
            },
            ..case("noise", tool, material, defect)
        };
        c.run(clean, &damaged, |out| {
            let mut m = restored(clean, &damaged, out);
            let whole = [(1.0, 5.9)];
            let highs = |x: &Planar| band_energy(x, &whole, (4000.0, 10_000.0));
            m.extend([
                (
                    "noise_cut",
                    ratio_db(energy(&damaged, &silent), energy(out, &silent)),
                ),
                (
                    "musical",
                    cell_kurtosis(out, &quiet) / cell_kurtosis(&damaged, &quiet).max(1e-9),
                ),
                ("voice", level_change(clean, out, active)),
                ("highs", ratio_db(highs(out), highs(clean))),
            ]);
            if tool == "spectral-denoise" && setting == "minus24" && defect == "hiss10dB" {
                m.push(("floor_noise_cut", 16.0));
            }
            m
        });
        let c = Case {
            defect: if defect == "hiss10dB" {
                "none-learnt10dB"
            } else {
                "none-learnt20dB"
            },
            learn: if learns {
                Learn::From(&only)
            } else {
                Learn::None
            },
            ..c
        };
        // Without learning the clean run is the same for both noise levels.
        if learns || defect == "hiss20dB" {
            c.null(clean);
        }
    }
}

/// Mains hum: ten harmonics falling off as 1/h, the first at `amp`, at the pitch
/// `hz(seconds)`.
fn hum(n: usize, amp: f64, hz: impl Fn(f64) -> f64) -> Vec<f32> {
    let mut x = vec![0.0f32; n];
    let mut phase = 0.0;
    add(&mut x, (0.0, 1e6), |t| {
        phase += hz(t) / SR;
        let y: f64 = (1..=10)
            .map(f64::from)
            .map(|h| (TAU * phase * h + 0.7 * h).sin() / h)
            .sum();
        amp * y
    });
    x
}

/// De-hum on `clean` plus `noise`; `quiet` is where `clean` is silent.
fn hum_case(material: &str, clean: &Planar, quiet: &[bool], defect: &str, noise: &[f32]) {
    let damaged = plus(clean, noise);
    let settings: [(&str, Set<'_>); 3] = [
        ("default", &[]),
        ("untracked", &[("track", 0.0)]),
        ("wide", &[("q", 25.0), ("depth", 60.0)]),
    ];
    for (setting, set) in settings {
        let c = Case {
            setting,
            set,
            ..case("noise", "dehum", material, defect)
        };
        c.run(clean, &damaged, |out| {
            let all = everywhere(clean);
            let mut m = restored(clean, &damaged, out);
            m.extend([
                (
                    "cut",
                    ratio_db(
                        error_energy(clean, &damaged, &all),
                        error_energy(clean, out, &all),
                    ),
                ),
                (
                    "quiet_cut",
                    ratio_db(energy(&damaged, quiet), energy(out, quiet)),
                ),
            ]);
            m
        });
    }
}

/// The 1.x test sound: 440 Hz and six harmonics of 50.3 Hz.
fn hum_like_1x() {
    let clean = a440(3.0, 0.3);
    let mut lane = clean[0].clone();
    add(&mut lane, (0.0, 3.0), |t| {
        (1..=6)
            .map(f64::from)
            .map(|h| 0.05 / h * (TAU * 50.3 * h * t).sin())
            .sum()
    });
    let damaged: Planar = vec![lane];
    case("noise", "dehum", "a440", "hum50.3").run(&clean, &damaged, |out| {
        let at = (0.5, 2.5);
        let cut = tone_db(&damaged[0], 50.3, at) - tone_db(&out[0], 50.3, at);
        let keep = tone_db(&damaged[0], 440.0, at) - tone_db(&out[0], 440.0, at);
        vec![
            ("base_cut", cut),
            ("floor_base_cut", 30.0),
            ("keep440", keep.abs()),
            ("floor_keep440", 0.5),
        ]
    });
}

// -------------------------------------------------------------------------- voice and room

/// Sibilance, plosives, breaths, wind, room, wow and flutter, lost highs, Enhance.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn voice_and_room() {
    let voice = speech(6.0, 0.5, 1.0, 51);
    sibilance(&voice);
    plosives(&voice);
    breaths(&voice);
    wind(&voice);
    room(&voice);
    let clean = &voice.audio;
    for tool in [
        "deess",
        "deplosive",
        "breath-control",
        "dewind",
        "dereverb",
        "voice-denoise",
        "dialogue-isolate",
    ] {
        case("voice", tool, "speech", "none").null(clean);
    }
}

/// De-ess on fricatives 12 dB too loud: their level over the natural one before and after
/// (0 is best) and the change of the voiced syllables.
fn sibilance(voice: &Speech) {
    let harsh = speech(6.0, 0.5, 4.0, 51).audio;
    let band = (4000.0, 11_000.0);
    let voiced = voice.voiced_mask();
    let settings: [(&str, Set<'_>); 2] = [
        ("default", &[]),
        ("strong", &[("threshold", -20.0), ("range", 18.0)]),
    ];
    for (setting, set) in settings {
        let c = Case {
            setting,
            set,
            ..case("voice", "deess", "speech", "sibilance12dB")
        };
        c.run(&voice.audio, &harsh, |out| {
            let spans = &voice.fricatives;
            let wanted = band_energy(&voice.audio, spans, band);
            vec![
                ("sib_in", ratio_db(band_energy(&harsh, spans, band), wanted)),
                ("sib_out", ratio_db(band_energy(out, spans, band), wanted)),
                ("voiced", -snr(&harsh, out, &voiced)),
                ("lsd_in", lsd(&voice.audio, &harsh, &[(0.0, 1e9)], WIDE)),
                ("lsd_out", lsd(&voice.audio, out, &[(0.0, 1e9)], WIDE)),
            ]
        });
    }
}

/// De-plosive on five breath bursts at 55 Hz.
fn plosives(voice: &Speech) {
    let clean = &voice.audio;
    let mut lane = clean[0].clone();
    let spans: Vec<Span> = voice
        .voiced
        .iter()
        .step_by(3)
        .take(5)
        .map(|s| (s.0, s.0 + 0.15))
        .collect();
    for &span in &spans {
        add(&mut lane, span, |t| {
            let u = t - span.0;
            0.5 * (TAU * 55.0 * u).sin() * (-u * 25.0).exp() * fades(t, span, 0.004, 0.04)
        });
    }
    let damaged: Planar = vec![lane];
    let at = mask_of(clean[0].len(), &spans, 0.0);
    let elsewhere = inverted(&mask_of(clean[0].len(), &spans, 0.05));
    let settings: [(&str, Set<'_>); 2] = [
        ("default", &[]),
        ("strong", &[("sensitivity", 8.0), ("strength", 100.0)]),
    ];
    for (setting, set) in settings {
        let c = Case {
            setting,
            set,
            ..case("voice", "deplosive", "speech", "plosive")
        };
        c.run(clean, &damaged, |out| {
            vec![
                (
                    "cut",
                    ratio_db(
                        error_energy(clean, &damaged, &at),
                        error_energy(clean, out, &at),
                    ),
                ),
                ("snr_in", snr(clean, &damaged, &at)),
                ("snr_out", snr(clean, out, &at)),
                ("outside", -snr(&damaged, out, &elsewhere)),
            ]
        });
    }
}

/// Breath Control on breaths in the pauses: `cut` is their level drop (14 dB asked for).
fn breaths(voice: &Speech) {
    let clean = &voice.audio;
    let mut rng = XorShift32::new(52);
    let mut noise = vec![0.0f32; clean[0].len()];
    let spans: Vec<Span> = voice
        .pauses
        .iter()
        .skip(1)
        .filter(|p| p.1 - p.0 > 0.33)
        .map(|p| (p.0 + 0.06, p.0 + 0.29))
        .collect();
    for &span in &spans {
        add(&mut noise, span, |t| {
            f64::from(rng.next_bipolar()) * fades(t, span, 0.07, 0.08)
        });
    }
    let breath: Vec<f32> = band_noise(&noise, (900.0, 6000.0))
        .iter()
        .map(|v| 0.06 * v)
        .collect();
    let damaged = plus(clean, &breath);
    let at = mask_of(clean[0].len(), &spans, 0.0);
    let voiced = voice.voiced_mask();
    let settings: [(&str, Set<'_>); 2] = [
        ("default", &[]),
        ("strong", &[("sensitivity", 8.0), ("gain", -40.0)]),
    ];
    for (setting, set) in settings {
        let c = Case {
            setting,
            set,
            ..case("voice", "breath-control", "speech", "breath")
        };
        c.run(clean, &damaged, |out| {
            vec![
                ("breaths", spans.len() as f64),
                ("cut", ratio_db(energy(&damaged, &at), energy(out, &at))),
                ("voiced", -snr(&damaged, out, &voiced)),
            ]
        });
    }
}

/// De-wind on gusts below 150 Hz.
fn wind(voice: &Speech) {
    let clean = &voice.audio;
    let n = clean[0].len();
    let low = shaped(&hiss(n, 1.0, 53), |hz| {
        real(1.0 / (1.0 + (hz / 70.0).powi(4)))
    });
    let rms = (low.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / n as f64).sqrt();
    let gusts: Vec<f32> = low
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let slow = 0.6 + 0.4 * (TAU * 0.7 * i as f64 / SR).sin();
            (0.1 / rms * slow * f64::from(v)) as f32
        })
        .collect();
    let damaged = plus(clean, &gusts);
    let settings: [(&str, Set<'_>); 2] = [("default", &[]), ("strong", &[("strength", 100.0)])];
    for (setting, set) in settings {
        let c = Case {
            setting,
            set,
            ..case("voice", "dewind", "speech", "wind")
        };
        c.run(clean, &damaged, |out| {
            let whole = [(0.0, 1e9)];
            let change = |band: Span| {
                ratio_db(
                    band_energy(&damaged, &whole, band),
                    band_energy(out, &whole, band),
                )
            };
            let mut m = restored(clean, &damaged, out);
            m.extend([
                ("low_cut", change((20.0, 200.0))),
                ("floor_low_cut", 6.0),
                ("voice_loss", change((900.0, 3000.0))),
                ("floor_voice_loss", 1.5),
            ]);
            m
        });
    }
}

/// `x` in a room: the direct sound, and from 10 ms on noise that falls 60 dB in `t60` s.
fn in_room(x: &[f32], t60: f64) -> Vec<f32> {
    let from = (0.01 * SR) as usize;
    let mut ir = hiss((t60 * SR) as usize, 0.012, 54);
    for (i, v) in ir.iter_mut().enumerate() {
        *v *= if i < from {
            0.0
        } else {
            (-6.9 * i as f64 / (t60 * SR)).exp() as f32
        };
    }
    ir[0] = 1.0;
    convolved(x, &ir)
}

/// De-reverb: `tail_cut` in the pauses (higher is better), `voice` the level change of the
/// syllables from 200 Hz to 4 kHz against the dry sound (0 is best).
fn room(voice: &Speech) {
    let clean = &voice.audio;
    let band = (200.0, 4000.0);
    for (defect, t60) in [("room0.4s", 0.4), ("room0.8s", 0.8), ("room1.6s", 1.6)] {
        let damaged: Planar = vec![in_room(&clean[0], t60)];
        let settings: [(&str, Set<'_>, bool); 3] = [
            ("default", &[], false),
            ("measured", &[], true),
            (
                "measured-strong",
                &[("reduction", 90.0), ("floor", 30.0)],
                true,
            ),
        ];
        for (setting, set, learns) in settings {
            let c = Case {
                setting,
                set,
                learn: if learns {
                    Learn::Passage(0.0, 6.0)
                } else {
                    Learn::None
                },
                ..case("voice", "dereverb", "speech", defect)
            };
            c.run(clean, &damaged, |out| {
                let mut m = restored(clean, &damaged, out);
                let tail = |x: &Planar| band_energy(x, &voice.pauses, band);
                let direct = |x: &Planar| band_energy(x, &voice.voiced, band);
                m.push(("tail_cut", ratio_db(tail(&damaged), tail(out))));
                if setting == "default" && defect == "room0.8s" {
                    m.push(("floor_tail_cut", 3.0));
                }
                m.push(("voice", ratio_db(direct(out), direct(clean))));
                m
            });
        }
    }
}

/// A held chord played at `speed(seconds)`.
fn pad(seconds: f64, speed: impl Fn(f64) -> f64) -> Vec<f32> {
    const NOTES: [(f64, f64); 4] = [(220.0, 0.16), (277.18, 0.1), (329.63, 0.1), (440.0, 0.08)];
    let mut x = vec![0.0f32; (seconds * SR) as usize];
    let mut played = 0.0;
    add(&mut x, (0.0, seconds), |t| {
        played += speed(t) / SR;
        let mut y = 0.0;
        for (hz, amp) in NOTES {
            for h in [1.0, 2.0, 3.0] {
                y += amp / (h * h) * (TAU * hz * h * played + h).sin();
            }
        }
        y * fades(t, (0.0, seconds), 0.05, 0.05)
    });
    x
}

/// Wow & Flutter, Spectral Recovery and Enhance.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn tape_and_highs() {
    let cents = |c: f64| (c / 1200.0).exp2();
    let steady: Planar = vec![pad(8.0, |_| 1.0)];
    for (defect, wow, flutter) in [
        ("none", 0.0, 0.0),
        ("wow25", 25.0, 0.0),
        ("flutter10", 0.0, 10.0),
        ("both", 25.0, 10.0),
    ] {
        let speed =
            |t: f64| cents(wow * (TAU * 0.75 * t).sin()) * cents(flutter * (TAU * 7.0 * t).sin());
        let damaged: Planar = vec![pad(8.0, speed)];
        case("tape", "wow-flutter", "pad", defect).run(&steady, &damaged, |out| {
            let (_, before) = pitch_of(&damaged[0], 220.0);
            let (offset, after) = pitch_of(&out[0], 220.0);
            // 1.x: the spread under 0.35 of what it was; a steady tone within 0.3 Hz.
            let floor = if defect == "none" {
                1.18
            } else {
                0.35 * before
            };
            vec![
                ("spread_in", before),
                ("spread_out", after),
                ("floor_spread_out", floor),
                ("offset", offset),
                ("length", out[0].len() as f64 / steady[0].len() as f64),
            ]
        });
    }
    case("tape", "wow-flutter", "speech", "none").null(&speech(6.0, 0.0, 1.0, 61).audio);
    let mix = mono(&stems(6.0).mix());
    lost_highs(&mix);
    enhance(&mix);
}

/// Spectral Recovery on a mix cut off at 8 and 11 kHz: level and distance of the rebuilt
/// band to the original one, and the change below the cut.
fn lost_highs(clean: &Planar) {
    for (defect, cut) in [("cut8k", 8000.0), ("cut11k", 11_000.0)] {
        let damaged: Planar = vec![shaped(&clean[0], |hz| {
            real(if hz < cut { 1.0 } else { 0.0 })
        })];
        case("highs", "spectral-recovery", "mix", defect).run(clean, &damaged, |out| {
            let whole = [(0.0, 1e9)];
            let high = (cut * 1.05, 18_000.0);
            let low = (50.0, cut * 0.95);
            let level = |x: &Planar| {
                ratio_db(
                    band_energy(x, &whole, high),
                    band_energy(clean, &whole, high),
                )
            };
            vec![
                ("high_in", level(&damaged)),
                ("high_out", level(out)),
                ("lsd_in", lsd(clean, &damaged, &whole, high)),
                ("lsd_out", lsd(clean, out, &whole, high)),
                (
                    "outside",
                    ratio_db(
                        band_energy(&difference(&damaged, out), &whole, low),
                        band_energy(&damaged, &whole, low),
                    ),
                ),
            ]
        });
    }
    case("highs", "spectral-recovery", "mix", "none").null(clean);
}

/// Enhance on dirty speech and on clean sounds. It shapes tone and level on purpose, so
/// only the scale-invariant figure, the loudness (-16 LUFS for speech, -14 for music) and
/// the true peak (at most -1 dB) are compared, and `range_in`, `range_out`: the level of the
/// file over that of its silent first second (higher is better; the mix has no such pause).
fn enhance(mix: &Planar) {
    let voice = speech(8.0, 1.0, 1.0, 62).audio;
    let n = voice[0].len();
    let noisy = plus(&voice, &hiss(n, 0.005, 63));
    let dirty = plus(&noisy, &hum(n, 0.02, |_| 50.0));
    let echo: Planar = vec![in_room(&voice[0], 0.8)];
    for (material, defect, clean, damaged) in [
        ("speech", "none", &voice, &voice),
        ("speech", "hiss", &voice, &noisy),
        ("speech", "hiss+hum", &voice, &dirty),
        ("speech", "room0.8s", &voice, &echo),
        ("mix", "none", mix, mix),
    ] {
        case("enhance", "enhance", material, defect).run(clean, damaged, |out| {
            let all = everywhere(clean);
            let quiet = mask_of(clean[0].len(), &[(0.1, 0.9)], 0.0);
            let level = |x: &Planar| ratio_db(energy(x, &all), energy(x, &quiet));
            let (lufs, peak) = loudness_of(out, SR).unwrap_or((-120.0, -120.0));
            vec![
                ("sisdr_in", si_sdr(clean, damaged, &all)),
                ("sisdr_out", si_sdr(clean, out, &all)),
                ("range_in", level(damaged)),
                ("range_out", level(out)),
                ("lufs", f64::from(lufs)),
                ("true_peak", f64::from(peak)),
            ]
        });
    }
}

// ------------------------------------------------------------------------------ separation

/// Dialogue Isolate, Music Rebalance, Center Extract, Deconstruct and De-bleed.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn separation() {
    let s = stems(6.0);
    let mix = s.mix();
    let middle = sum(&[&s.vocal, &s.bass, &s.drums]);
    solos(
        "music-rebalance",
        "mix",
        &mix,
        &[
            ("vocals", &s.vocal),
            ("bass", &s.bass),
            ("percussion", &s.drums),
            ("other", &s.other),
        ],
    );
    solos(
        "center-extract",
        "mix",
        &mix,
        &[("center", &middle), ("sides", &s.other)],
    );
    let held: Planar = vec![tone(6.0, 12)];
    let air: Planar = vec![hiss(held[0].len(), 0.02, 71)];
    let hits: Planar = vec![drums(6.0)];
    solos(
        "deconstruct",
        "tone+hiss+drums",
        &sum(&[&held, &air, &hits]),
        &[("tonal", &held), ("noise", &air), ("transient", &hits)],
    );
    dialogue(&s);
    bleed();
}

/// Each part of `mix` alone (the others muted) against its original, then the sum of the
/// solos against the mix, and the tool with every part at 0 dB (`null`, lower is better; the
/// 1.x version stayed under -60 dB).
fn solos(tool: &str, material: &str, mix: &Planar, parts: &[(&str, &Planar)]) {
    let all = everywhere(mix);
    let mut found = Vec::new();
    for (solo, clean) in parts {
        let set: Vec<(&str, f64)> = parts
            .iter()
            .map(|(id, _)| (*id, if id == solo { 0.0 } else { -60.0 }))
            .collect();
        let c = Case {
            setting: "solo",
            set: &set,
            ..case("separation", tool, material, solo)
        };
        found.extend(c.run(clean, mix, |out| {
            vec![
                ("sisdr_in", si_sdr(clean, mix, &all)),
                ("sisdr_out", si_sdr(clean, out, &all)),
                ("snr_out", snr(clean, out, &all)),
                ("lsd_out", lsd(clean, out, &[(0.0, 1e9)], WIDE)),
                ("level", level_change(clean, out, &all)),
            ]
        }));
    }
    let total = sum(&found.iter().collect::<Vec<&Planar>>());
    let key = ["separation", tool, "solo", material, "sum"];
    print_row(key, &[], &[("null", -snr(mix, &total, &all))], 0.0);
    let set: Vec<(&str, f64)> = parts.iter().map(|(id, _)| (*id, 0.0)).collect();
    let c = Case {
        setting: "all0dB",
        set: &set,
        ..case("separation", tool, material, "none")
    };
    c.run(mix, mix, |out| {
        vec![("null", -snr(mix, out, &all)), ("floor_null", -60.0)]
    });
}

/// Speech against room noise and against music.
fn dialogue(s: &Stems) {
    let voice = &s.vocal;
    let air = hiss(voice[0].len(), 0.01, 72);
    let noisy = plus(voice, &air);
    let music = sum(&[voice, &s.other]);
    let all = everywhere(voice);
    let cases: [(&str, Set<'_>, &str, &Planar); 4] = [
        ("default", &[], "hiss", &noisy),
        ("mute", &[("background", -60.0)], "hiss", &noisy),
        ("music", &[("background_type", 1.0)], "music", &music),
        (
            "music-mute",
            &[("background_type", 1.0), ("background", -60.0)],
            "music",
            &music,
        ),
    ];
    for (setting, set, defect, damaged) in cases {
        let c = Case {
            setting,
            set,
            ..case("separation", "dialogue-isolate", "speech", defect)
        };
        c.run(voice, damaged, |out| {
            vec![
                ("sisdr_in", si_sdr(voice, damaged, &all)),
                ("sisdr_out", si_sdr(voice, out, &all)),
                ("lsd_in", lsd(voice, damaged, &[(0.0, 1e9)], WIDE)),
                ("lsd_out", lsd(voice, out, &[(0.0, 1e9)], WIDE)),
                ("level", level_change(voice, out, &all)),
            ]
        });
    }
}

/// Drums leaking into speech.
fn bleed() {
    let voice = speech(6.0, 1.2, 1.0, 73);
    let kit = drums(6.0);
    leaked(
        ["separation", "drums+speech", "bleed"],
        [&kit, &voice.audio[0]],
        0.3,
        &voice.pauses,
        (0.0, 1.1),
    );
}

/// The first of `sounds` on the left leaking into the second on the right, `amount` of it.
/// `bleed_cut` is the leak's drop in the `pauses`, `source` the change of the left channel
/// (lower is better). `name` is the area, the material and the defect; `learnt` is where the
/// second sound is silent.
fn leaked(name: [&str; 3], sounds: [&[f32]; 2], amount: f64, pauses: &[Span], learnt: Span) {
    let [kit, voice] = sounds;
    let leak = shaped(kit, |hz| real(amount / (1.0 + (hz / 5000.0).powi(2))));
    let clean: Planar = vec![kit.to_vec(), voice.to_vec()];
    let damaged: Planar = vec![
        kit.to_vec(),
        voice.iter().zip(&leak).map(|(a, b)| a + b).collect(),
    ];
    let quiet = mask_of(leak.len(), pauses, -0.02);
    let all = everywhere(&clean);
    let right = |x: &Planar| -> Planar { vec![x[1].clone()] };
    let left = |x: &Planar| -> Planar { vec![x[0].clone()] };
    for (setting, learn) in [
        ("default", Learn::None),
        ("learned", Learn::Passage(learnt.0, learnt.1)),
    ] {
        let c = Case {
            setting,
            learn,
            ..case(name[0], "debleed", name[1], name[2])
        };
        c.run(&clean, &damaged, |out| {
            let (a, b, o) = (right(&clean), right(&damaged), right(out));
            vec![
                ("sisdr_in", si_sdr(&a, &b, &all)),
                ("sisdr_out", si_sdr(&a, &o, &all)),
                (
                    "bleed_cut",
                    ratio_db(energy(&b, &quiet), energy(&o, &quiet)),
                ),
                ("level", level_change(&a, &o, &all)),
                ("source", -snr(&left(&clean), &left(out), &all)),
            ]
        });
    }
}

// ---------------------------------------------------------------------------------- layers

/// Sound Layers on the demo song at 22.05 kHz (as the crate's own layer tests).
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn layers_22k() {
    layers("22k", 22_050.0, false);
}

/// Sound Layers on the demo song at 44.1 kHz.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn layers_44k() {
    layers("44k", 44_100.0, false);
}

/// Sound Layers of the demo song from given stems.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn layers_from_stems() {
    layers("22k-stems", 22_050.0, true);
}

/// Analyses the demo song and compares its layers with the parts it was made from.
fn layers(setting: &str, sr: f64, from_stems: bool) {
    const SECONDS: f64 = 20.0;
    let (mix, _) = demo_band(sr, DemoParts::ALL, SECONDS);
    let start = Instant::now();
    let options = LayerOptions::default();
    let mut job = Job::new();
    let analysis = if from_stems {
        let stems = demo_stems(sr, SECONDS, false);
        analyse_layers_from_stems(&mix, sr, &stems, &options, &mut job)
    } else {
        analyse_layers(&mix, sr, &options, &mut job)
    };
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    match analysis {
        Ok(a) => layer_rows(setting, sr, SECONDS, &mix, &a, ms),
        Err(e) => {
            let key = ["layers", "analyse", setting, "demo", "all"];
            print_row(key, &[("error", &e.to_string())], &[], ms);
        }
    }
}

/// One line per part of the song: SI-SDR of the mix (`sisdr_in`), of the closest layer
/// (`best`, named in `layer`) and of all layers together that are closest to this part
/// (`group`, of `layers` layers). Then one line for the song: how many layers of each kind
/// (it has 2 voices, 1 repeated tag, 3 drums, 1 bass), the average of `best` and `group`,
/// and `null`, the sum of the layers against the mix (lower is better). Its `ms` is the
/// analysis, that of the other lines is 0.
fn layer_rows(setting: &str, sr: f64, seconds: f64, mix: &Planar, a: &LayerAnalysis, ms: f64) {
    let refs: Vec<(&str, Planar)> = [
        ("kick", DemoParts::KICK),
        ("snare", DemoParts::SNARE),
        ("hats", DemoParts::HATS),
        ("bass", DemoParts::BASS),
        ("pad", DemoParts::PAD),
        ("piano", DemoParts::PIANO),
        ("guitar", DemoParts::GUITAR),
        ("synth", DemoParts::SYNTH),
        ("lead", DemoParts::LEAD),
        ("backing", DemoParts::BACKING),
        ("tag", DemoParts::TAG),
    ]
    .into_iter()
    .map(|(name, part)| (name, demo_band(sr, part, seconds).0))
    .collect();
    let song = ["layers", "analyse", setting, "demo", "all"];
    let parts = match render_layer_parts(mix, 0, a, &mut Job::new()) {
        Ok(p) => p,
        Err(e) => {
            print_row(song, &[("error", &e.to_string())], &[], ms);
            return;
        }
    };
    assert!(
        parts
            .parts
            .iter()
            .flatten()
            .flatten()
            .all(|v| v.is_finite()),
        "a layer is not finite"
    );
    let all = everywhere(mix);
    let table: Vec<Vec<f64>> = parts
        .parts
        .iter()
        .map(|p| refs.iter().map(|(_, r)| si_sdr(r, p, &all)).collect())
        .collect();
    let closest: Vec<Option<usize>> = table
        .iter()
        .map(|row| (0..row.len()).max_by(|&i, &j| row[i].total_cmp(&row[j])))
        .collect();
    let (mut best_sum, mut group_sum) = (0.0, 0.0);
    for (r, (name, reference)) in refs.iter().enumerate() {
        let best = (0..table.len()).max_by(|&i, &j| table[i][r].total_cmp(&table[j][r]));
        let group: Vec<&Planar> = parts
            .parts
            .iter()
            .zip(&closest)
            .filter(|(_, c)| **c == Some(r))
            .map(|(p, _)| p)
            .collect();
        let layer = best.map_or("none", |b| a.layers[b].name.as_str());
        let score = best.map_or(-120.0, |b| table[b][r]);
        let together = if group.is_empty() {
            score
        } else {
            si_sdr(reference, &sum(&group), &all)
        };
        best_sum += score;
        group_sum += together;
        let key = ["layers", "analyse", setting, "demo", *name];
        let metrics = [
            ("sisdr_in", si_sdr(reference, mix, &all)),
            ("best", score),
            ("group", together),
            ("layers", group.len() as f64),
        ];
        print_row(key, &[("layer", layer)], &metrics, 0.0);
    }
    let count = |kind: LayerKind| a.layers.iter().filter(|l| l.kind == kind).count() as f64;
    let mut total = parts.rest.clone();
    for p in &parts.parts {
        total = sum(&[&total, p]);
    }
    let names: Vec<&str> = a.layers.iter().map(|l| l.name.as_str()).collect();
    let n = refs.len() as f64;
    let metrics = [
        ("voices", count(LayerKind::Vocal)),
        ("tags", count(LayerKind::Tag)),
        ("drums", count(LayerKind::Drums)),
        ("bass", count(LayerKind::Bass)),
        ("instruments", count(LayerKind::Instrument)),
        ("best", best_sum / n),
        ("group", group_sum / n),
        ("null", -snr(mix, &total, &all)),
        ("floor_null", -60.0),
    ];
    print_row(song, &[("names", &names.join("+"))], &metrics, ms);
}

// ------------------------------------------------------------------------------- selection

/// Precision, recall and F1 (percent, higher is better) of `sel` against the cells of a
/// 2048-point grid where `event` is louder than `background` and within 50 dB of its own
/// peak, inside `span`; `energy` is the share of the event's energy selected.
fn selection_metrics(sel: &Selection, event: &[f32], background: &[f32], span: Span) -> Metrics {
    let spans = [span];
    let (e, b) = (
        spectra(event, SR, 11, &spans),
        spectra(background, SR, 11, &spans),
    );
    let top = e
        .iter()
        .flat_map(|(_, p)| p.iter())
        .fold(1e-12f32, |m, &v| m.max(v));
    let (mut hit, mut chosen, mut wanted) = (0usize, 0usize, 0usize);
    let (mut inside, mut total) = (0.0f64, 0.0f64);
    for ((t, x), (_, y)) in e.iter().zip(&b) {
        let width = SR * 0.5 / (x.len() - 1) as f64;
        for (k, (&u, &v)) in x.iter().zip(y).enumerate().skip(1) {
            let truth = u > v && u > top * 1e-5;
            let picked = sel.weight(*t, k as f64 * width) > 0.5;
            wanted += usize::from(truth);
            chosen += usize::from(picked);
            hit += usize::from(truth && picked);
            total += f64::from(u);
            if picked {
                inside += f64::from(u);
            }
        }
    }
    let mut m = scores(hit, chosen, wanted);
    m.push(("energy", 100.0 * inside / total.max(1e-20)));
    m
}

/// Precision, recall and F1 in percent.
fn scores(hit: usize, chosen: usize, wanted: usize) -> Metrics {
    let precision = 100.0 * hit as f64 / chosen.max(1) as f64;
    let recall = 100.0 * hit as f64 / wanted.max(1) as f64;
    let f1 = 2.0 * precision * recall / (precision + recall).max(1e-9);
    vec![("precision", precision), ("recall", recall), ("f1", f1)]
}

/// Magic Wand, Harmonics and Find Similar.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn selection() {
    let music = mono(&pluck(5.0));
    let n = music[0].len();
    let air: Planar = vec![hiss(n, 0.005, 81)];
    let beat = scaled(&vec![drums(5.0)], 0.5);
    let span = (2.1, 2.5);
    let whistle = beep(n, 2500.0, 0.15, span);
    let mut chirp = vec![0.0f32; n];
    add(&mut chirp, span, |t| {
        let u = t - span.0;
        0.15 * (TAU * (1800.0 * u + 2000.0 * u * u)).sin() * fades(t, span, 0.01, 0.01)
    });
    let backgrounds = [("pluck", &music), ("hiss", &air), ("drums", &beat)];
    for (material, background) in backgrounds {
        wand(material, background, "beep", &whistle, (2.3, 2500.0));
        // The chirp passes 2.6 kHz in its middle.
        wand(material, background, "chirp", &chirp, (2.3, 2600.0));
        harmonics(material, background);
        similar(material, background);
    }
}

/// The wand clicked at `at` (seconds, Hz) on `event`, and Spectral Repair with what it
/// selected (`cut` and `box_err` over the band of the event).
fn wand(material: &str, background: &Planar, defect: &str, event: &[f32], at: Span) {
    let damaged = plus(background, event);
    let snapshot = snapshot_of(&damaged, SR);
    let reach = (at.0 - 0.6, at.0 + 0.6);
    for (setting, tolerance) in [
        ("default", WAND_DEFAULT_TOLERANCE_DB),
        ("tight", 10.0),
        ("loose", 26.0),
    ] {
        let start = Instant::now();
        let picked = magic_wand(
            &snapshot,
            None,
            at.0,
            at.1,
            tolerance,
            WAND_DEFAULT_SEARCH_SECONDS,
            &Job::new(),
        );
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let key = ["selection", "magic-wand", setting, material, defect];
        let sel = match picked {
            Ok(Some(sel)) => sel,
            Ok(None) => {
                print_row(key, &[("error", "nothing selected")], &[], ms);
                continue;
            }
            Err(e) => {
                print_row(key, &[("error", &e.to_string())], &[], ms);
                continue;
            }
        };
        let metrics = selection_metrics(&sel, event, &background[0], reach);
        print_row(key, &[], &metrics, ms);
        let c = Case {
            setting: if setting == "default" {
                "wand"
            } else if setting == "tight" {
                "wand-tight"
            } else {
                "wand-loose"
            },
            sel,
            ..case("selection", "spectral-repair", material, defect)
        };
        c.run(background, &damaged, |out| {
            let (spans, band) = ([(2.1, 2.5)], (1500.0, 3800.0));
            let bad = band_energy(&difference(background, &damaged), &spans, band);
            let left = band_energy(&difference(background, out), &spans, band);
            vec![
                ("cut", ratio_db(bad, left)),
                (
                    "box_err",
                    ratio_db(left, band_energy(background, &spans, band)),
                ),
            ]
        });
    }
}

/// Eight partials of a tone with vibrato, picked from a box around the first.
fn harmonics(material: &str, background: &Planar) {
    let span = (1.5, 2.5);
    let mut event = vec![0.0f32; background[0].len()];
    let from = (span.0 * SR) as usize;
    for (v, t) in event[from..].iter_mut().zip(tone(span.1 - span.0, 8)) {
        *v = t;
    }
    let damaged = plus(background, &event);
    let snapshot = snapshot_of(&damaged, SR);
    for (setting, width) in [
        ("default", HARMONICS_DEFAULT_WIDTH_SEMITONES),
        ("wide", 1.0),
    ] {
        let start = Instant::now();
        let picked = harmonic_select(
            &snapshot,
            None,
            span.0,
            span.1,
            200.0,
            242.0,
            HARMONICS_DEFAULT_COUNT,
            width,
            &Job::new(),
        );
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let key = ["selection", "harmonics", setting, material, "vibrato-tone"];
        match picked {
            Ok(Some(sel)) => {
                let m = selection_metrics(&sel, &event, &background[0], span);
                print_row(key, &[], &m, ms);
            }
            Ok(None) => print_row(key, &[("error", "nothing selected")], &[], ms),
            Err(e) => print_row(key, &[("error", &e.to_string())], &[], ms),
        }
    }
}

/// Six copies of a sound at different levels, searched from the first. A match counts when
/// it starts within 50 ms of a copy; `late` is the average distance in ms (0 is best).
fn similar(material: &str, background: &Planar) {
    const TIMES: [f64; 6] = [0.33, 1.07, 1.86, 2.71, 3.42, 4.28];
    const LEVELS: [f64; 6] = [1.0, 0.8, 0.6, 1.2, 0.5, 0.9];
    let mut damaged = background.clone();
    for (t0, level) in TIMES.into_iter().zip(LEVELS) {
        let span = (t0, t0 + 0.2);
        add(&mut damaged[0], span, |t| {
            let u = t - t0;
            let y = (TAU * (900.0 * u + 3000.0 * u * u)).sin()
                + 0.6 * (TAU * (2700.0 * u - 1500.0 * u * u)).sin();
            0.12 * level * y * fades(t, span, 0.01, 0.06)
        });
    }
    let snapshot = snapshot_of(&damaged, SR);
    let boxed = Selection::rect(TIMES[0], TIMES[0] + 0.2, 600.0, 3500.0);
    let timed = Selection::time(TIMES[0], TIMES[0] + 0.2);
    for (setting, sel, sensitivity) in [
        ("default", &timed, SIMILAR_DEFAULT_SENSITIVITY),
        ("sensitive", &timed, 8.0),
        ("box", &boxed, SIMILAR_DEFAULT_SENSITIVITY),
    ] {
        let start = Instant::now();
        let found = find_similar(&snapshot, sel, sensitivity, &mut Job::new());
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let key = ["selection", "find-similar", setting, material, "copies"];
        let found = match found {
            Ok(found) => found,
            Err(e) => {
                print_row(key, &[("error", &e.to_string())], &[], ms);
                continue;
            }
        };
        let (mut hits, mut late) = (0usize, 0.0f64);
        for t in &TIMES[1..] {
            let near = found
                .iter()
                .map(|m| (m.t0 - t).abs())
                .fold(f64::INFINITY, f64::min);
            if near < 0.05 {
                hits += 1;
                late += near * 1000.0;
            }
        }
        let mut m = scores(hits, found.len(), TIMES.len() - 1);
        m.push(("late", late / hits.max(1) as f64));
        print_row(key, &[], &m, ms);
    }
}

// ------------------------------------------------------------------------------- assistant

/// The Repair Assistant on clean files and on files with one planted problem each: `hit` is
/// the percentage of the planted problems it names (100 for a clean file), `extra` how many
/// other things it reports (0 is best). "Loudness" is always reported and not counted.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn assistant() {
    let voice = speech(6.0, 1.0, 1.0, 91).audio;
    let music = pluck(6.0);
    let beat: Planar = vec![drums(6.0)];
    let mix = stems(6.0).mix();
    let held: Planar = vec![tone(6.0, 12)];
    let n = voice[0].len();
    for (material, clean) in [
        ("speech", &voice),
        ("pluck", &music),
        ("drums", &beat),
        ("mix", &mix),
        ("tone", &held),
    ] {
        ask(material, "none", clean, &[]);
    }
    let hard = |x: &Planar| -> Planar {
        let top = sample_peak(x);
        x.iter()
            .map(|c| c.iter().map(|v| v.clamp(-0.5 * top, 0.5 * top)).collect())
            .collect()
    };
    let dull = |x: &Planar| -> Planar {
        x.iter()
            .map(|c| shaped(c, |hz| real(if hz < 8000.0 { 1.0 } else { 0.0 })))
            .collect()
    };
    let air = hiss(n, 0.004, 92);
    let buzz = hum(n, 0.02, |_| 50.0);
    for (material, clean) in [("speech", &voice), ("mix", &mix)] {
        ask(material, "clipping", &hard(clean), &["Clipping"]);
        ask(material, "dc", &plus(clean, &vec![0.02; n]), &["DC offset"]);
        ask(material, "hum", &plus(clean, &buzz), &["Hum / buzz"]);
        ask(material, "cut8k", &dull(clean), &["Limited bandwidth"]);
        let silence: Planar = vec![vec![0.0; n]];
        let (clicks, _) = clicked(&silence, 3, (0.2, 0.6), 0.4, 93);
        ask(material, "clicks", &plus(clean, &clicks[0]), &["Clicks"]);
        let (crackle, _) = clicked(&silence, 2, (0.03, 0.1), 0.02, 94);
        ask(material, "crackle", &plus(clean, &crackle[0]), &["Crackle"]);
    }
    ask("speech", "hiss", &plus(&voice, &air), &["Background noise"]);
    let echo: Planar = vec![in_room(&voice[0], 1.5)];
    ask("speech", "room1.5s", &echo, &["Room reverb"]);
    ask("speech", "dual-mono", &stereo(&voice[0]), &["Dual mono"]);
    let late: Planar = vec![mix[0].clone(), delayed(&mix[1], 48)];
    ask("mix", "late-right", &late, &["Channel misalignment"]);
    let flipped: Planar = vec![mix[0].clone(), mix[1].iter().map(|v| -v).collect()];
    ask("mix", "inverted-right", &flipped, &["Out-of-phase stereo"]);
    let several = plus(&plus(&plus(&voice, &air), &buzz), &vec![0.02; n]);
    ask(
        "speech",
        "dc+hum+hiss",
        &several,
        &["DC offset", "Hum / buzz", "Background noise"],
    );
}

/// `x` moved back by `samples`, as long as before.
fn delayed(x: &[f32], samples: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; samples.min(x.len())];
    out.extend_from_slice(&x[..x.len() - out.len()]);
    out
}

/// Asks the assistant about `audio`, in which `planted` should be found.
fn ask(material: &str, defect: &str, audio: &Planar, planted: &[&str]) {
    let snapshot = snapshot_of(audio, SR);
    let start = Instant::now();
    let found = repair_assistant(&snapshot, &mut Job::new());
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let key = ["assistant", "assistant", "default", material, defect];
    match found {
        Ok(found) => {
            let titles: Vec<&str> = found
                .iter()
                .map(|f| f.title)
                .filter(|t| *t != "Loudness")
                .collect();
            let hits = planted.iter().filter(|p| titles.contains(p)).count();
            let extra = titles.iter().filter(|t| !planted.contains(t)).count();
            let share = if planted.is_empty() {
                100.0
            } else {
                100.0 * hits as f64 / planted.len() as f64
            };
            let metrics = [("hit", share), ("extra", extra as f64)];
            print_row(key, &[("found", &titles.join("+"))], &metrics, ms);
        }
        Err(e) => print_row(key, &[("error", &e.to_string())], &[], ms),
    }
}

// ------------------------------------------------------------------------------- exactness

/// Tools with a known right answer: `null` is the distance to it (lower is better), other
/// `*_err` figures should be 0.
#[test]
#[ignore = "quality bench, run in release with --nocapture"]
fn exactness() {
    let mix = stems(5.0).mix();
    let voice = speech(5.0, 0.2, 1.0, 101).audio;
    levels(&mix);
    channels(&mix, &voice);
    band_gain();
    tone_curves(&mix);
    time_and_rate(&mono(&pluck(5.0)));
    odds_and_ends(&voice);
}

/// Runs `c` on `audio` and compares with `expected` away from the ends of the file.
fn compare(c: &Case<'_>, audio: &Planar, expected: &Planar) -> Option<Planar> {
    let n = expected[0].len();
    let middle = mask_of(n, &[(0.1, n as f64 / SR - 0.1)], 0.0);
    let all = everywhere(expected);
    c.run(expected, audio, |out| {
        vec![
            ("null", -snr(expected, out, &middle)),
            ("null_whole", -snr(expected, out, &all)),
            ("length_err", out[0].len() as f64 - n as f64),
        ]
    })
}

/// Gain, Fade, Normalize and Loudness Control.
fn levels(mix: &Planar) {
    let db = |x: f64| 10f64.powf(x / 20.0);
    let c = Case {
        setting: "minus6",
        set: &[("gain", -6.0)],
        ..case("exact", "gain", "mix", "none")
    };
    compare(&c, mix, &scaled(mix, db(-6.0)));
    let n = mix[0].len();
    let faded: Planar = mix
        .iter()
        .map(|c| {
            c.iter()
                .enumerate()
                .map(|(i, v)| v * fade_curve(3, i as f32 / n as f32))
                .collect()
        })
        .collect();
    compare(&case("exact", "fade", "mix", "none"), mix, &faded);
    for (setting, mode) in [("default", 0.0), ("true-peak", 1.0)] {
        let c = Case {
            setting,
            set: &[("mode", mode)],
            ..case("exact", "normalize", "mix", "none")
        };
        c.run(mix, mix, |out| {
            let peak = if setting == "default" {
                sample_peak(out)
            } else {
                true_peak(out)
            };
            vec![
                ("peak_err", 20.0 * f64::from(peak).log10() + 1.0),
                ("null_si", -si_sdr(mix, out, &everywhere(mix))),
            ]
        });
    }
    for (setting, preset, target) in [("default", 1.0, -14.0), ("ebu", 4.0, -23.0)] {
        let c = Case {
            setting,
            set: &[("preset", preset)],
            ..case("exact", "loudness", "mix", "none")
        };
        c.run(mix, mix, |out| {
            let (lufs, peak) = loudness_of(out, SR).unwrap_or((-120.0, -120.0));
            vec![
                ("lufs_err", f64::from(lufs) - target),
                ("true_peak", f64::from(peak)),
                ("null_si", -si_sdr(mix, out, &everywhere(mix))),
            ]
        });
    }
}

/// Phase, Azimuth and Channel Operations.
fn channels(mix: &Planar, voice: &Planar) {
    let quarter = Case {
        setting: "90twice",
        set: &[("auto", 0.0), ("angle", 90.0)],
        ..case("exact", "phase", "mix", "none")
    };
    // Two quarter turns are a change of sign.
    match quarter.process(mix) {
        Ok(once) => {
            compare(&quarter, &once.audio, &scaled(mix, -1.0));
        }
        Err(e) => print_row(quarter.key(), &[("error", &e)], &[], 0.0),
    }
    let c = case("exact", "phase", "speech", "none");
    c.run(voice, voice, |out| {
        let peak = |x: &Planar| 20.0 * f64::from(sample_peak(x)).max(1e-6).log10();
        vec![
            ("peak_change", peak(out) - peak(voice)),
            ("level", level_change(voice, out, &everywhere(voice))),
        ]
    });
    let shift = |x: &[f32], samples: f64, sign: f64| {
        shaped(x, |hz| {
            Complex32::from_polar(1.0, (-TAU * hz * samples / SR) as f32) * sign as f32
        })
    };
    for (material, clean) in [("mix", mix.clone()), ("speech", stereo(&voice[0]))] {
        for (defect, samples, sign) in [
            ("none", 0.0, 1.0),
            ("late24", 24.0, 1.0),
            ("late10.5", 10.5, 1.0),
            ("early40", -40.0, 1.0),
            ("late24inverted", 24.0, -1.0),
        ] {
            let damaged: Planar = vec![clean[0].clone(), shift(&clean[1], samples, sign)];
            compare(
                &case("exact", "azimuth", material, defect),
                &damaged,
                &clean,
            );
        }
    }
    let c = case("exact", "channel-ops", "mix", "dc");
    let shifted = plus(mix, &vec![0.05; mix[0].len()]);
    let centred: Planar = mix
        .iter()
        .map(|c| {
            let mean = c.iter().map(|&v| f64::from(v)).sum::<f64>() / c.len() as f64;
            c.iter().map(|&v| (f64::from(v) - mean) as f32).collect()
        })
        .collect();
    compare(&c, &shifted, &centred);
    let swap = Case {
        setting: "swap",
        set: &[("op", 1.0)],
        ..case("exact", "channel-ops", "mix", "none")
    };
    compare(&swap, mix, &vec![mix[1].clone(), mix[0].clone()]);
}

/// Attenuate and Isolate on 440 Hz and 2 kHz, a box around the second.
fn band_gain() {
    let mut lane = a440(4.0, 0.2)[0].clone();
    add(&mut lane, (0.0, 4.0), |t| 0.2 * (TAU * 2000.0 * t).sin());
    let clean: Planar = vec![lane];
    let away = inverted(&mask_of(clean[0].len(), &[(1.0, 3.0)], 0.02));
    for (tool, moved, floor) in [
        ("spectral-gain", 2000.0, 11.0),
        ("spectral-isolate", 440.0, 40.0),
    ] {
        let c = Case {
            sel: Selection::rect(1.0, 3.0, 1600.0, 2500.0),
            ..case("exact", tool, "440+2000", "none")
        };
        c.run(&clean, &clean, |out| {
            let at = (1.5, 2.5);
            let change = |hz: f64| tone_db(&clean[0], hz, at) - tone_db(&out[0], hz, at);
            let kept = if moved > 1000.0 { 440.0 } else { 2000.0 };
            vec![
                ("tone_cut", change(moved)),
                ("floor_tone_cut", floor),
                ("keep", change(kept).abs()),
                ("outside", -snr(&clean, out, &away)),
            ]
        });
    }
}

/// EQ and EQ Match.
fn tone_curves(mix: &Planar) {
    compare(&case("exact", "eq", "mix", "none"), mix, mix);
    let clean = a440(3.0, 0.2);
    let c = Case {
        setting: "bell6",
        set: &[("freq3", 440.0), ("gain3", 6.0)],
        ..case("exact", "eq", "a440", "none")
    };
    c.run(&clean, &clean, |out| {
        let at = (0.5, 2.5);
        let gain = tone_db(&out[0], 440.0, at) - tone_db(&clean[0], 440.0, at);
        vec![("gain_err", gain - 6.0)]
    });
    let clean = mono(mix);
    let dull: Planar = vec![shaped(&clean[0], |hz| {
        real((hz.clamp(200.0, 12_000.0) / 200.0).powf(-0.5))
    })];
    let settings: [(&str, Set<'_>); 2] = [("default", &[]), ("full", &[("amount", 100.0)])];
    for (setting, set) in settings {
        let c = Case {
            setting,
            set,
            learn: Learn::From(&clean),
            ..case("exact", "eq-match", "mix", "tilt3dB")
        };
        c.run(&clean, &dull, |out| {
            // The level of six bands against the lowest: what is left of the tilt.
            let whole = [(0.0, 1e9)];
            let slope = |x: &Planar| {
                let band = |lo: f64| {
                    ratio_db(
                        band_energy(x, &whole, (lo, 2.0 * lo)),
                        band_energy(&clean, &whole, (lo, 2.0 * lo)),
                    )
                };
                let base = band(150.0);
                let above: f64 = [400.0, 800.0, 1600.0, 3200.0, 6400.0]
                    .into_iter()
                    .map(|lo| (band(lo) - base).abs())
                    .sum();
                above / 5.0
            };
            let (a, b) = (slope(&dull), slope(out));
            vec![
                ("tilt_in", a),
                ("tilt_out", b),
                ("floor_tilt_out", 0.4 * a),
                ("lsd_in", lsd(&clean, &dull, &whole, WIDE)),
                ("lsd_out", lsd(&clean, out, &whole, WIDE)),
            ]
        });
    }
}

/// Time & Pitch and Resample.
fn time_and_rate(music: &Planar) {
    compare(&case("exact", "time-pitch", "pluck", "none"), music, music);
    let clean = a440(3.0, 0.3);
    for (setting, set, seconds, hz) in [
        (
            "length150",
            [("stretch", 150.0), ("semitones", 0.0)],
            4.5,
            440.0,
        ),
        (
            "length80",
            [("stretch", 80.0), ("semitones", 0.0)],
            2.4,
            440.0,
        ),
        (
            "pitch+7",
            [("stretch", 100.0), ("semitones", 7.0)],
            3.0,
            659.255,
        ),
        (
            "pitch-12",
            [("stretch", 100.0), ("semitones", -12.0)],
            3.0,
            220.0,
        ),
    ] {
        let c = Case {
            setting,
            set: &set,
            ..case("exact", "time-pitch", "a440", "none")
        };
        c.run(&clean, &clean, |out| {
            let (offset, spread) = pitch_of(&out[0], hz);
            let level = tone_db(&out[0], hz, (0.5, seconds - 0.5));
            vec![
                ("length_err", out[0].len() as f64 - seconds * SR),
                ("cents_err", offset),
                ("spread", spread),
                ("level", level - tone_db(&clean[0], 440.0, (0.5, 2.5))),
                ("floor_level", 1.5),
            ]
        });
    }
    // There and back: a vocoder cannot keep the waveform, so only the spectrum is compared.
    let longer = Case {
        set: &[("stretch", 125.0)],
        ..case("exact", "time-pitch", "pluck", "none")
    };
    let back = Case {
        setting: "125and80",
        set: &[("stretch", 80.0)],
        ..case("exact", "time-pitch", "pluck", "none")
    };
    match longer.process(music) {
        Ok(long) => {
            back.run(music, &long.audio, |out| {
                vec![
                    ("lsd_out", lsd(music, out, &[(0.1, 4.8)], WIDE)),
                    ("level", level_change(music, out, &everywhere(music))),
                ]
            });
        }
        Err(e) => print_row(back.key(), &[("error", &e)], &[], 0.0),
    }
    for (setting, rate, sr) in [("via44k", 2.0, 44_100.0), ("via96k", 5.0, 96_000.0)] {
        let there = Case {
            setting,
            set: &[("rate", rate)],
            ..case("exact", "resample", "pluck", "none")
        };
        let back = Case {
            setting,
            set: &[("rate", 3.0)],
            sr,
            ..case("exact", "resample", "pluck", "none")
        };
        match there.process(music) {
            Ok(other) => {
                compare(&back, &other.audio, music);
            }
            Err(e) => print_row(there.key(), &[("error", &e)], &[], 0.0),
        }
    }
}

/// Dither, Signal Generator, Leveler and Ambience Match.
fn odds_and_ends(voice: &Planar) {
    let clean = a440(4.0, 0.3);
    let settings: [(&str, Set<'_>); 3] = [
        ("default", &[]),
        ("tpdf", &[("shaping", 1.0)]),
        ("truncate", &[("shaping", 0.0)]),
    ];
    for (setting, set) in settings {
        let c = Case {
            setting,
            set,
            ..case("exact", "dither", "a440", "none")
        };
        c.run(&clean, &clean, |out| {
            let all = everywhere(&clean);
            let noise = error_energy(&clean, out, &all) / all.len() as f64;
            let left = difference(&clean, out);
            // Harmonics in the noise are distortion that dither should have removed.
            let third = tone_db(&left[0], 1320.0, (0.5, 3.5));
            vec![("noise", ratio_db(noise, 1.0)), ("third_harmonic", third)]
        });
    }
    let silent: Planar = vec![vec![0.0; (4.0 * SR) as usize]; 2];
    let c = Case {
        sel: Selection::time(1.0, 2.0),
        ..case("exact", "signal-generator", "silence", "none")
    };
    c.run(&silent, &silent, |out| {
        let away = inverted(&mask_of(out[0].len(), &[(1.0, 2.0)], 0.02));
        vec![
            ("level_err", tone_db(&out[0], 1000.0, (1.2, 1.8)) + 18.0),
            ("outside", ratio_db(energy(out, &away), 1.0)),
        ]
    });
    leveler(voice);
    let n = (5.0 * SR) as usize;
    let air: Planar = vec![hiss(n, 0.01, 102)];
    let gap = mask_of(n, &[(2.5, 3.0)], 0.0);
    let core = mask_of(n, &[(2.55, 2.95)], 0.0);
    let damaged: Planar = vec![
        air[0]
            .iter()
            .zip(&gap)
            .map(|(&v, &g)| if g { 0.0 } else { v })
            .collect(),
    ];
    let c = Case {
        learn: Learn::Passage(0.2, 2.3),
        ..case("exact", "ambience-match", "hiss", "gap500ms")
    };
    c.run(&air, &damaged, |out| {
        vec![
            ("gap_level", level_change(&air, out, &core)),
            ("gap_lsd", lsd(&air, out, &[(2.6, 2.9)], WIDE)),
            ("outside", -snr(&damaged, out, &inverted(&gap))),
        ]
    });
}

/// The Leveler on speech whose middle is 10 dB quieter: `spread` is the standard deviation
/// of the levels of half-second blocks, dB (lower is better).
fn leveler(voice: &Planar) {
    let quiet = mask_of(voice[0].len(), &[(1.7, 3.4)], 0.0);
    let damaged: Planar = vec![
        voice[0]
            .iter()
            .zip(&quiet)
            .map(|(&v, &q)| if q { v * 0.316 } else { v })
            .collect(),
    ];
    let spread = |x: &Planar| {
        let levels: Vec<f64> = x[0]
            .chunks_exact((0.5 * SR) as usize)
            .map(|b| b.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / b.len() as f64)
            .map(|p| ratio_db(p, 1.0))
            .filter(|l| *l > -60.0)
            .collect();
        let n = levels.len().max(1) as f64;
        let mean = levels.iter().sum::<f64>() / n;
        (levels.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / n).sqrt()
    };
    case("exact", "leveler", "speech", "step10dB").run(voice, &damaged, |out| {
        vec![
            ("spread_ref", spread(voice)),
            ("spread_in", spread(&damaged)),
            ("spread_out", spread(out)),
        ]
    });
}

// ------------------------------------------------------------------------ real sound: the set

/// Silence put in front of a recording that does not start with one, seconds.
const LEAD: f64 = 1.5;

/// Longest piece of a recording a case works on, without its silent start, seconds.
const LONGEST: f64 = 6.5;

/// One recording of the set.
struct Real {
    id: String,
    kind: String,
    audio: Planar,
    pauses: Vec<Span>,
    note: String,
}

impl Real {
    /// Whether `word` is a word of the name or the note of the recording.
    fn says(&self, word: &str) -> bool {
        let is_word = |w: &str| w.eq_ignore_ascii_case(word);
        [&self.id, &self.note]
            .iter()
            .any(|t| t.split(|c: char| !c.is_alphanumeric()).any(is_word))
    }
}

/// The recordings of `repair.tsv` in the folder `HYP_SPECTRAL_SET`. Whatever cannot be read is
/// left out and named in a `W|` line.
fn real_set() -> Vec<Real> {
    let Some(dir) = std::env::var_os("HYP_SPECTRAL_SET").filter(|d| !d.is_empty()) else {
        println!("W|HYP_SPECTRAL_SET is not set, there is no real sound to test with");
        return Vec::new();
    };
    let dir = PathBuf::from(dir);
    let table = dir.join("repair.tsv");
    let text = match std::fs::read_to_string(&table) {
        Ok(text) => text,
        Err(e) => {
            println!("W|cannot read {}: {e}", table.display());
            return Vec::new();
        }
    };
    let mut set = Vec::new();
    for line in text.lines().skip(1).filter(|l| !l.trim().is_empty()) {
        let mut cells = line.trim_end_matches('\r').split('\t');
        let mut cell = || cells.next().unwrap_or_default().trim().to_owned();
        let (id, file, kind, pauses, note) = (cell(), cell(), cell(), cell(), cell());
        let sound = std::fs::read(dir.join(&file))
            .ok()
            .and_then(|bytes| read_wav(&bytes));
        match sound {
            Some((audio, rate)) if rate == SR as u32 && audio[0].len() > SR as usize => {
                set.push(Real {
                    id,
                    kind,
                    audio,
                    pauses: pauses.split(',').filter_map(span_of).collect(),
                    note,
                });
            }
            Some((_, rate)) => println!("W|{file}: too short or not at 48 kHz ({rate} Hz)"),
            None => println!("W|{file}: not a readable WAV file"),
        }
    }
    set
}

/// `1.20-3.45` as a time range.
fn span_of(text: &str) -> Option<Span> {
    let (a, b) = text.trim().split_once('-')?;
    let span: Span = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (span.0 < span.1).then_some(span)
}

/// Channels and sample rate of a WAV file (32-bit float, 16 or 24-bit PCM).
fn read_wav(bytes: &[u8]) -> Option<(Planar, u32)> {
    if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WAVE" {
        return None;
    }
    let word = |b: &[u8], at: usize| -> Option<u16> {
        Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
    };
    let long = |b: &[u8], at: usize| -> Option<u32> {
        Some(u32::from(word(b, at)?) | (u32::from(word(b, at + 2)?) << 16))
    };
    let mut format = None;
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let size = long(bytes, at + 4)? as usize;
        let from = at + 8;
        let body = &bytes[from..from.saturating_add(size).min(bytes.len())];
        if bytes[at..].starts_with(b"fmt ") {
            let mut tag = word(body, 0)?;
            if tag == 0xfffe {
                tag = word(body, 24)?;
            }
            let channels = usize::from(word(body, 2)?);
            format = Some((tag, channels, long(body, 4)?, word(body, 14)?));
        } else if bytes[at..].starts_with(b"data") {
            let (tag, channels, rate, bits) = format?;
            let width = usize::from(bits) / 8;
            if channels == 0 || !matches!((tag, bits), (3, 32) | (1, 16 | 24)) {
                return None;
            }
            let mut audio = vec![Vec::with_capacity(body.len() / (width * channels)); channels];
            for frame in body.chunks_exact(width * channels) {
                for (lane, b) in audio.iter_mut().zip(frame.chunks_exact(width)) {
                    lane.push(match width {
                        4 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                        3 => (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
                        _ => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0,
                    });
                }
            }
            return Some((audio, rate));
        }
        at = from.saturating_add(size + size % 2);
    }
    None
}

/// Length in seconds.
fn length_of(audio: &Planar) -> f64 {
    audio.first().map_or(0, Vec::len) as f64 / SR
}

/// The first `seconds` of `audio`.
fn start_of(audio: &Planar, seconds: f64) -> Planar {
    let n = (seconds * SR) as usize;
    audio.iter().map(|c| c[..n.min(c.len())].to_vec()).collect()
}

/// `audio` repeated to `n` samples in `channels` channels. A channel the recording does not
/// have is one it has, half a length later.
fn looped(audio: &Planar, n: usize, channels: usize) -> Planar {
    (0..channels)
        .map(|ch| {
            let lane = &audio[ch % audio.len()];
            let late = if ch < audio.len() { 0 } else { lane.len() / 2 };
            lane.iter().copied().cycle().skip(late).take(n).collect()
        })
        .collect()
}

/// A clean recording ready for the cases: a silent start, then the sound.
struct Sound {
    name: String,
    kind: String,
    audio: Planar,
    /// Where the sound starts, seconds.
    lead: f64,
    /// Every pause, the silent start included.
    pauses: Vec<Span>,
}

impl Sound {
    /// The first seconds of a recording. One without a silent start gets [`LEAD`] seconds of
    /// silence in front and one second at the end.
    fn new(r: &Real) -> Self {
        let name = format!("{}/{}", r.kind, r.id);
        let total = length_of(&r.audio);
        let own = r.pauses.iter().find(|p| p.0 < 0.01 && p.1 >= 1.2);
        let shift = if own.is_some() { 0.0 } else { LEAD };
        let lead = own.map_or(LEAD, |p| p.1);
        let end = if own.is_some() {
            (lead + LONGEST).min(total)
        } else {
            (LONGEST - 1.0).min(total)
        };
        let mut pauses: Vec<Span> = r
            .pauses
            .iter()
            .filter(|p| p.0 < end)
            .map(|p| (p.0 + shift, p.1.min(end) + shift))
            .collect();
        let mut audio = start_of(&r.audio, end);
        if own.is_none() {
            pauses.insert(0, (0.0, LEAD));
            pauses.push((LEAD + end, LEAD + end + 1.0));
            for lane in &mut audio {
                let mut long = vec![0.0f32; (LEAD * SR) as usize];
                let edges = |i: usize| fades(i as f64 / SR, (0.0, end), 0.003, 0.03) as f32;
                long.extend(lane.iter().enumerate().map(|(i, v)| v * edges(i)));
                long.resize(long.len() + SR as usize, 0.0);
                *lane = long;
            }
        }
        Self {
            name,
            kind: r.kind.clone(),
            audio,
            lead,
            pauses,
        }
    }

    fn len(&self) -> usize {
        self.audio.first().map_or(0, Vec::len)
    }

    /// The pauses without their borders.
    fn quiet(&self) -> Vec<Span> {
        self.pauses
            .iter()
            .map(|p| (p.0 + 0.1, p.1 - 0.1))
            .filter(|p| p.1 - p.0 >= 0.15)
            .collect()
    }

    /// The samples outside the pauses.
    fn active(&self) -> Vec<bool> {
        inverted(&mask_of(self.len(), &self.pauses, 0.0))
    }

    /// RMS of the sound where it plays.
    fn rms(&self) -> f64 {
        let active = self.active();
        let count = active.iter().filter(|a| **a).count() * self.audio.len();
        (energy(&self.audio, &active) / count.max(1) as f64).sqrt()
    }

    /// `count` ranges of `len` seconds spread over the sound, each at a fairly loud place of
    /// its part.
    fn loud_places(&self, count: usize, len: f64) -> Vec<Span> {
        let lane = &mono(&self.audio)[0];
        let total = length_of(&self.audio);
        let stop = self
            .pauses
            .last()
            .filter(|p| p.1 > total - 0.05)
            .map_or(total, |p| p.0);
        let step = (stop - self.lead) / count as f64;
        let mut places = Vec::new();
        for part in 0..count {
            let from = self.lead + part as f64 * step + 0.1;
            let steps = ((step - 0.2 - len) / 0.05).max(0.0) as usize;
            let mut found: Vec<(f64, f64)> = (0..steps)
                .map(|k| {
                    let t = from + k as f64 * 0.05;
                    let range = ((t - 0.1) * SR) as usize..((t + len + 0.1) * SR) as usize;
                    let power = |x: &[f32]| x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
                    (lane.get(range).map_or(0.0, power), t)
                })
                .collect();
            found.sort_by(|a, b| b.0.total_cmp(&a.0));
            if let Some(&(_, t)) = found.get(found.len() / 4) {
                places.push((t, t + len));
            }
        }
        places
    }
}

/// The first recordings of each wanted kind, as many as the number says.
fn sounds(set: &[Real], wanted: &[(&str, usize)]) -> Vec<Sound> {
    let mut found = Vec::new();
    for &(kind, count) in wanted {
        let of_kind = set.iter().filter(|r| r.kind == kind);
        let count = if full() { usize::MAX } else { count };
        found.extend(of_kind.take(count).map(Sound::new));
    }
    found
}

/// Whether `HYP_SPECTRAL_FULL` asks for every combination instead of the usual selection.
fn full() -> bool {
    std::env::var_os("HYP_SPECTRAL_FULL").is_some_and(|v| v == "1")
}

// --------------------------------------------------------------------- real sound: running

/// One piece of work of a bench: some cases that print their own lines.
type Task<'a> = Box<dyn Fn() + Send + Sync + 'a>;

/// Cases running now, over all benches of this process.
static BUSY: Mutex<usize> = Mutex::new(0);

/// Tells that a case has ended.
static ENDED: Condvar = Condvar::new();

/// One place among the cases that may run at once.
struct Slot;

impl Slot {
    /// Waits for a free place. `HYP_SPECTRAL_WORKERS` sets how many there are.
    fn take() -> Self {
        let places = std::env::var("HYP_SPECTRAL_WORKERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(|| {
                std::thread::available_parallelism().map_or(4, |n| (n.get() * 5 / 8).min(10))
            })
            .max(1);
        let mut busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        while *busy >= places {
            busy = ENDED.wait(busy).unwrap_or_else(PoisonError::into_inner);
        }
        *busy += 1;
        Self
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        *BUSY.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        ENDED.notify_one();
    }
}

/// Runs `tasks` on up to `threads` threads; the order of the printed lines is free.
fn in_parallel(threads: usize, tasks: &[Task<'_>]) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads.min(tasks.len()) {
            scope.spawn(|| {
                while let Some(task) = tasks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let _slot = Slot::take();
                    task();
                }
            });
        }
    });
}

/// What a tool on real sound listens to before it runs.
#[derive(Clone, Copy)]
enum Hears {
    Nothing,
    /// The silent start of the damaged file.
    Lead,
    /// The whole damaged file.
    Whole,
}

/// A tool and its settings.
#[derive(Clone, Copy)]
struct Tool {
    id: &'static str,
    setting: &'static str,
    set: Set<'static>,
    hears: Hears,
}

/// A tool that learns nothing.
const fn plain(id: &'static str, setting: &'static str, set: Set<'static>) -> Tool {
    Tool {
        id,
        setting,
        set,
        hears: Hears::Nothing,
    }
}

/// A tool that learns on the silent start.
const fn taught(id: &'static str, setting: &'static str, set: Set<'static>) -> Tool {
    Tool {
        id,
        setting,
        set,
        hears: Hears::Lead,
    }
}

/// Whether `tool` is made for this kind of sound: 1 or 0.
fn fair(tool: &str, kind: &str) -> f64 {
    match tool {
        "deess" | "deplosive" | "breath-control" | "mouth-declick" | "voice-denoise"
        | "dialogue-isolate" => f64::from(u8::from(matches!(kind, "voice" | "singing"))),
        _ => 1.0,
    }
}

/// What happens to the level of the output before it is compared with the clean sound.
#[derive(Clone, Copy)]
enum Level {
    /// Nothing.
    Kept,
    /// It is raised by so many dB.
    Raised(f64),
    /// It is set to the level of the wanted sound in it.
    Fitted,
    /// It is set to the level of the damaged copy in it: where a part of the sound is gone for
    /// good, the wanted sound says nothing about the level of the rest.
    Matched,
}

/// A clean sound and a damaged copy, with the figures of the damage.
struct Damage<'a> {
    area: &'a str,
    defect: &'a str,
    sound: &'a Sound,
    clean: &'a Planar,
    damaged: Planar,
    /// SNR, scale-invariant SNR and log-spectral distance of the damaged copy.
    before: [f64; 3],
    tiles: Vec<Tile>,
}

impl<'a> Damage<'a> {
    /// `clean` is the sound of `sound`, maybe at another level.
    fn new(
        area: &'a str,
        defect: &'a str,
        sound: &'a Sound,
        clean: &'a Planar,
        damaged: Planar,
    ) -> Self {
        let all = everywhere(clean);
        let before = [
            snr(clean, &damaged, &all),
            si_sdr(clean, &damaged, &all),
            lsd(clean, &damaged, &[(0.0, 1e9)], WIDE),
        ];
        let tiles = tiles_of(clean, &damaged);
        Self {
            area,
            defect,
            sound,
            clean,
            damaged,
            before,
            tiles,
        }
    }

    /// The case of `t` on the damaged copy.
    fn case_of(&self, t: &Tool) -> Case<'_> {
        Case {
            setting: t.setting,
            set: t.set,
            learn: match t.hears {
                Hears::Nothing => Learn::None,
                Hears::Lead => Learn::Passage(0.05, self.sound.lead - 0.05),
                Hears::Whole => Learn::Passage(0.0, length_of(&self.damaged)),
            },
            ..case(self.area, t.id, &self.sound.name, self.defect)
        }
    }

    /// Runs `c` and prints what `measure` finds in the levelled output.
    fn measured(&self, c: &Case<'_>, level: Level, measure: impl FnOnce(&Planar) -> Metrics) {
        c.run(self.clean, &self.damaged, |out| {
            let fit = |wanted: &Planar| {
                let (ww, _, wt) = products(wanted, out, &everywhere(wanted));
                if wt > 1e-9 * ww { ww / wt } else { 1.0 }
            };
            let gain = match level {
                Level::Kept => 1.0,
                Level::Raised(db) => 10f64.powf(db / 20.0),
                Level::Fitted => fit(self.clean),
                Level::Matched => fit(&self.damaged),
            };
            let mut m = match level {
                Level::Kept => measure(out),
                _ => measure(&scaled(out, gain)),
            };
            m.push(("fair", fair(c.tool, &self.sound.kind)));
            m.push(("seconds", length_of(&self.damaged)));
            m
        });
    }

    /// Runs `t` and prints the figures every repair of real sound has, then `extra`.
    fn row(&self, t: &Tool, level: Level, extra: impl FnOnce(&Planar) -> Metrics) {
        self.measured(&self.case_of(t), level, |out| {
            let all = everywhere(self.clean);
            let [snr_in, sisdr_in, lsd_in] = self.before;
            let mut m = vec![
                ("snr_in", snr_in),
                ("snr_out", snr(self.clean, out, &all)),
                ("sisdr_in", sisdr_in),
                ("sisdr_out", si_sdr(self.clean, out, &all)),
                ("lsd_in", lsd_in),
                ("lsd_out", lsd(self.clean, out, &[(0.0, 1e9)], WIDE)),
                ("level", level_change(self.clean, out, &all)),
            ];
            m.extend(losses(&self.tiles, &tiles_of(self.clean, out)));
            m.extend(self.pause_figures(out));
            m.extend(extra(out));
            m
        });
    }

    /// Runs `c` on the clean sound itself (`damaged` is a copy) and prints what it changed.
    fn untouched(&self, c: &Case<'_>, level: Level, attacks: &[usize]) {
        self.measured(c, level, |out| {
            let mut m = null_metrics(self.clean, out);
            m.extend(losses(&self.tiles, &tiles_of(self.clean, out)));
            m.extend(attacks_hit(self.clean, out, attacks, &[]));
            m
        });
    }

    /// `noise_cut` and `pumping`, if the damage is heard in the pauses.
    fn pause_figures(&self, out: &Planar) -> Metrics {
        let quiet = mask_of(self.sound.len(), &self.sound.quiet(), 0.0);
        let (was, wanted) = (energy(&self.damaged, &quiet), energy(self.clean, &quiet));
        let count = quiet.iter().filter(|q| **q).count();
        if count == 0 || was < 4.0 * wanted + 1e-11 * count as f64 {
            return Vec::new();
        }
        let mut m = vec![("noise_cut", ratio_db(was, energy(out, &quiet)))];
        m.extend(self.pumping(out).map(|v| ("pumping", v)));
        m
    }

    /// Spread (standard deviation, dB) of what the tool does to the noise in the pauses within
    /// 0.6 s of the sound, in steps of 50 ms. What lies 60 dB under the sound counts as silence:
    /// a step that was silent and still is says nothing, one that was silent counts from there.
    fn pumping(&self, out: &Planar) -> Option<f64> {
        let silence = (self.sound.rms() * gain_of(-60.0)).powi(2);
        let end = length_of(&self.damaged);
        let borders: Vec<f64> = self
            .sound
            .pauses
            .iter()
            .flat_map(|p| [p.0, p.1])
            .filter(|t| *t > 0.05 && *t < end - 0.05)
            .collect();
        let mut gains = Vec::new();
        for (from, to) in self.sound.quiet() {
            for k in 0..((to - from) / 0.05) as usize {
                let t = from + k as f64 * 0.05;
                if borders.iter().any(|b| (b - t).abs() < 0.6) {
                    let range = (t * SR) as usize..((t + 0.05) * SR) as usize;
                    let power = |x: &Planar| -> f64 {
                        x.iter()
                            .filter_map(|c| c.get(range.clone()))
                            .flatten()
                            .map(|&v| f64::from(v).powi(2))
                            .sum()
                    };
                    let floor = silence * (range.len() * self.damaged.len()) as f64;
                    let (was, is) = (power(&self.damaged), power(out));
                    if was > floor || is > floor {
                        gains.push(ratio_db(is, was.max(floor)).max(-60.0));
                    }
                }
            }
        }
        (gains.len() >= 4).then(|| spread(&gains))
    }
}

/// Standard deviation.
fn spread(x: &[f64]) -> f64 {
    let n = x.len().max(1) as f64;
    let mean = x.iter().sum::<f64>() / n;
    (x.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt()
}

// --------------------------------------------------------------------- real sound: figures

/// One channel in a quarter of a second and about a third of an octave.
struct Tile {
    /// Counts the quarter seconds over all channels.
    block: usize,
    /// Middle of the band.
    hz: f64,
    /// Energy of the clean sound.
    clean: f64,
    /// Energy of the tested sound.
    test: f64,
    /// Gain of the clean sound inside the tested one (projection).
    gain: f64,
}

impl Tile {
    /// Energy of the clean sound that is still there; more than all of it counts as all.
    fn kept(&self) -> f64 {
        self.clean * self.gain.clamp(0.0, 1.0).powi(2)
    }

    /// Energy of the tested sound that is not the clean sound.
    fn foreign(&self) -> f64 {
        (self.test - self.clean * self.gain * self.gain).max(0.0)
    }
}

/// `clean` and `test` in tiles (4096-point frames, a quarter of that apart).
fn tiles_of(clean: &Planar, test: &Planar) -> Vec<Tile> {
    const FRAMES: usize = 12;
    let layout = StftLayout::for_resolution(12, 4, EditWindow::Hann);
    let bins = layout.bins();
    let width = SR * 0.5 / (bins - 1) as f64;
    let mut edges = vec![1usize, 5, 9, 13, 17];
    let mut last = 17;
    while last < bins {
        last = ((last as f64 * 1.26) as usize).max(last + 4).min(bins);
        edges.push(last);
    }
    let Ok(mut stft) = OfflineStft::new(layout) else {
        panic!("a power of two is a valid FFT size");
    };
    let mut a = vec![Complex32::new(0.0, 0.0); bins];
    let mut b = a.clone();
    let mut tiles = Vec::new();
    let mut block = 0;
    for (ch, lane) in clean.iter().enumerate() {
        let other: &[f32] = test.get(ch).map_or(&[], Vec::as_slice);
        let mut sums = vec![[0.0f64; 3]; edges.len() - 1];
        let frames = layout.num_frames(lane.len());
        for f in 0..frames {
            stft.forward(lane, layout.frame_start(f), &mut a);
            stft.forward(other, layout.frame_start(f), &mut b);
            for (s, e) in sums.iter_mut().zip(edges.windows(2)) {
                for (x, y) in a[e[0]..e[1]].iter().zip(&b[e[0]..e[1]]) {
                    s[0] += f64::from(x.norm_sqr());
                    s[1] += f64::from(y.norm_sqr());
                    s[2] += f64::from(x.re * y.re + x.im * y.im);
                }
            }
            if f % FRAMES == FRAMES - 1 || f + 1 == frames {
                for (s, e) in sums.iter_mut().zip(edges.windows(2)) {
                    tiles.push(Tile {
                        block,
                        hz: 0.5 * (e[0] + e[1] - 1) as f64 * width,
                        clean: s[0],
                        test: s[1],
                        gain: if s[0] > 1e-12 { s[2] / s[0] } else { 0.0 },
                    });
                    *s = [0.0; 3];
                }
                block += 1;
            }
        }
    }
    tiles
}

/// How much more of the clean sound is missing after the tool (`after`) than before it, dB
/// (0 is best): `loss` over all, `loss_low` below 200 Hz, `loss_mid`, `loss_high` above 4 kHz
/// and `low_worst`, the worst quarter second below 200 Hz. `dropped` is the percentage of the
/// tiles within 45 dB of the loudest one that fell by more than 6 dB. `cut_under` is how far
/// everything that is not the clean sound went down while it plays (higher is better).
fn losses(before: &[Tile], after: &[Tile]) -> Metrics {
    let whole: f64 = before.iter().map(|t| t.clean).sum();
    let loudest = before.iter().fold(0.0f64, |m, t| m.max(t.clean));
    let lost = |from: f64, to: f64| {
        let (mut all, mut had, mut has) = (0.0, 0.0, 0.0);
        for (b, a) in before.iter().zip(after) {
            if b.hz >= from && b.hz < to {
                all += b.clean;
                had += b.kept();
                has += a.kept();
            }
        }
        // A band with next to nothing in it has nothing to lose.
        if all > 1e-6 * whole {
            ratio_db(had, has).max(0.0)
        } else {
            0.0
        }
    };
    let mut lows = vec![[0.0f64; 3]; before.last().map_or(0, |t| t.block + 1)];
    let (mut heard, mut fell) = (0usize, 0usize);
    let (mut foreign_in, mut foreign_out) = (0.0, 0.0);
    for (b, a) in before.iter().zip(after) {
        if b.hz < 200.0 {
            let low = &mut lows[b.block];
            low[0] += b.clean;
            low[1] += b.kept();
            low[2] += a.kept();
        }
        if b.clean > loudest * 3e-5 {
            foreign_in += b.foreign();
            foreign_out += a.foreign();
            if b.gain > 0.3 {
                heard += 1;
                fell += usize::from(a.gain < 0.5 * b.gain);
            }
        }
    }
    let loud = lows.iter().fold(1e-6 * whole, |m, l| m.max(l[0]));
    let low_worst = lows
        .iter()
        .filter(|l| l[0] > 0.01 * loud)
        .map(|l| ratio_db(l[1], l[2]))
        .fold(0.0, f64::max);
    let mut m = vec![
        ("loss", lost(0.0, 1e9)),
        ("loss_low", lost(0.0, 200.0)),
        ("loss_mid", lost(200.0, 4000.0)),
        ("loss_high", lost(4000.0, 1e9)),
        ("low_worst", low_worst),
        ("dropped", 100.0 * fell as f64 / heard.max(1) as f64),
    ];
    if foreign_in > 1e-9 * whole {
        m.push(("cut_under", ratio_db(foreign_in, foreign_out)));
    }
    m
}

/// The samples where a hit starts: the 2 ms steps 12 dB over the 20 ms before them.
fn attacks_of(audio: &Planar) -> Vec<usize> {
    const STEP: usize = 96;
    let lane = &mono(audio)[0];
    let steps: Vec<f64> = lane
        .windows(2)
        .collect::<Vec<_>>()
        .chunks(STEP)
        .map(|c| c.iter().map(|w| f64::from(w[1] - w[0]).powi(2)).sum())
        .collect();
    let top = steps.iter().copied().fold(0.0, f64::max);
    let mut found: Vec<usize> = Vec::new();
    for k in 10..steps.len() {
        let around = steps[k - 10..k].iter().sum::<f64>() / 10.0;
        let far = found.last().is_none_or(|&l| k * STEP > l + 30 * STEP);
        if far && steps[k] > 0.0025 * top && steps[k] > 16.0 * around {
            found.push(k * STEP);
        }
    }
    found
}

/// How many attacks there are and how many the tool damaged: those with an SNR under 15 dB
/// from 1 ms before to 8 ms after their start. The samples of `planted` (a fault) do not
/// count.
fn attacks_hit(clean: &Planar, out: &Planar, at: &[usize], planted: &[Span]) -> Metrics {
    let n = clean.first().map_or(0, Vec::len);
    let free = inverted(&mask_of(n, planted, 0.0005));
    let hit = at
        .iter()
        .filter(|&&k| {
            let range = k.saturating_sub(48)..(k + 384).min(n);
            let part = |x: &Planar| -> Planar {
                x.iter()
                    .map(|c| c.get(range.clone()).unwrap_or(&[]).to_vec())
                    .collect()
            };
            snr(&part(clean), &part(out), &free[range.clone()]) < 15.0
        })
        .count();
    vec![("attacks", at.len() as f64), ("attacks_hit", hit as f64)]
}

/// Spread of the playback speed of `test` against `clean` from `from` seconds on, cents: the
/// best delay of 40 ms pieces every 25 ms.
fn speed_spread(clean: &[f32], test: &[f32], from: f64) -> f64 {
    const WINDOW: usize = 1920;
    const HOP: usize = 1200;
    const REACH: i64 = 30;
    let square = |x: &[f32]| x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
    let floor = 0.01 * square(clean) * WINDOW as f64 / clean.len().max(1) as f64;
    let mut at = (from * SR) as usize;
    let mut lag = 0i64;
    let mut last: Option<f64> = None;
    let mut cents = Vec::new();
    while at + WINDOW <= clean.len() {
        let piece = &clean[at..at + WINDOW];
        let power = square(piece);
        let start = at as i64;
        at += HOP;
        if power < floor {
            last = None;
            continue;
        }
        let score = |l: i64| {
            let other = usize::try_from(start + l)
                .ok()
                .and_then(|s| test.get(s..s + WINDOW));
            other.map_or(-1.0, |o| {
                let dot: f64 = piece
                    .iter()
                    .zip(o)
                    .map(|(&a, &b)| f64::from(a) * f64::from(b))
                    .sum();
                dot / (power * square(o) + 1e-20).sqrt()
            })
        };
        let scores: Vec<f64> = (lag - REACH - 1..=lag + REACH + 1).map(score).collect();
        let best = (1..scores.len() - 1)
            .max_by(|&a, &b| scores[a].total_cmp(&scores[b]))
            .unwrap_or(1);
        let (a, b, c) = (scores[best - 1], scores[best], scores[best + 1]);
        let bend = a - 2.0 * b + c;
        let shift = if bend < -1e-9 {
            (0.5 * (a - c) / bend).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        lag += best as i64 - REACH - 1;
        let exact = lag as f64 + shift;
        if let Some(last) = last {
            cents.push(1200.0 * (1.0 + (exact - last) / HOP as f64).max(0.5).log2());
        }
        last = Some(exact);
    }
    spread(&cents)
}

// --------------------------------------------------------------------- real sound: faults

/// `noise` at the RMS `rms`.
fn at_rms(noise: &Planar, rms: f64) -> Planar {
    let count = noise.iter().map(Vec::len).sum::<usize>().max(1) as f64;
    let own = (energy(noise, &everywhere(noise)) / count).sqrt();
    scaled(noise, rms / own.max(1e-12))
}

/// A gain of so many dB.
fn gain_of(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// A broadband noise.
#[derive(Clone, Copy)]
enum Air<'a> {
    White,
    Pink,
    Recorded(&'a Real),
}

impl Air<'_> {
    fn name(&self) -> &str {
        match self {
            Self::White => "white",
            Self::Pink => "pink",
            Self::Recorded(r) => &r.id,
        }
    }

    /// `n` samples in `channels` channels, at any level.
    fn lanes(&self, n: usize, channels: usize) -> Planar {
        let white = |ch: usize| hiss(n, 0.1, 81 + ch as u32);
        match self {
            Self::White => (0..channels).map(white).collect(),
            Self::Pink => (0..channels)
                .map(|ch| shaped(&white(ch), |hz| real(hz.max(20.0).sqrt().recip())))
                .collect(),
            Self::Recorded(r) => looped(&r.audio, n, channels),
        }
    }
}

/// Mains hum in every channel: harmonics falling off as `1/h^slope`, at the pitch
/// `hz(seconds)`, at any level.
fn mains(s: &Sound, harmonics: u32, slope: f64, hz: impl Fn(f64) -> f64) -> Planar {
    let mut x = vec![0.0f32; s.len()];
    let mut phase = 0.0;
    add(&mut x, (0.0, 1e6), |t| {
        phase += hz(t) / SR;
        (1..=harmonics)
            .map(f64::from)
            .map(|h| (TAU * phase * h + 0.7 * h).sin() / h.powf(slope))
            .sum()
    });
    vec![x; s.audio.len()]
}

/// Vinyl crackle for a sound with the peak `peak`: about a hundred ticks of 1 to 3 samples in
/// a second, most of them small, and one ringing pop.
fn crackle(n: usize, peak: f64, seed: u32) -> (Vec<f32>, Vec<Span>) {
    let mut rng = XorShift32::new(seed);
    let mut lane = vec![0.0f32; n];
    let mut spans = Vec::new();
    let mut at = 0.2;
    loop {
        at += -0.01 * unit(&mut rng).max(1e-6).ln();
        let from = (at * SR) as usize;
        let pop = unit(&mut rng) < 0.01;
        let len = if pop {
            60
        } else {
            1 + (3.0 * unit(&mut rng)) as usize
        };
        if from + len >= n {
            return (lane, spans);
        }
        let height = if pop {
            0.5
        } else {
            (0.012 * unit(&mut rng).max(1e-4).powf(-0.6)).min(0.3)
        };
        let side = if unit(&mut rng) < 0.5 { -1.0 } else { 1.0 };
        for (i, v) in lane[from..from + len].iter_mut().enumerate() {
            let u = i as f64;
            let shape = if pop {
                (0.35 * u).cos() * (-u / 15.0).exp()
            } else {
                1.0 - 0.3 * u
            };
            *v += (side * peak * height * shape) as f32;
        }
        spans.push((from as f64 / SR, (from + len) as f64 / SR));
    }
}

/// `clean` with `spans` silenced.
fn silenced(clean: &Planar, spans: &[Span]) -> Planar {
    let gaps = mask_of(clean[0].len(), spans, 0.0);
    clean
        .iter()
        .map(|c| {
            let keep = |(&v, &g): (&f32, &bool)| if g { 0.0 } else { v };
            c.iter().zip(&gaps).map(keep).collect()
        })
        .collect()
}

/// The answer of a room: the direct sound, ten early reflections and a tail that falls 60 dB
/// in `t60` seconds, above 3 kHz in half of that.
fn room_answer(t60: f64, seed: u32) -> Vec<f32> {
    let n = (t60 * SR) as usize;
    let tail = hiss(n, 0.012, seed);
    let dull = shaped(&tail, |hz| real(1.0 / (1.0 + (hz / 3000.0).powi(4))));
    let mut rng = XorShift32::new(seed + 1);
    let mut ir: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f64 / SR;
            let start = ((t - 0.005) / 0.02).clamp(0.0, 1.0);
            let (low, high) = (f64::from(dull[i]), f64::from(tail[i] - dull[i]));
            let fall = (-6.9 * t / t60).exp();
            (start * fall * (low + high * fall)) as f32
        })
        .collect();
    for _ in 0..10 {
        let t = 0.004 + 0.04 * unit(&mut rng);
        let side = if unit(&mut rng) < 0.5 { -1.0 } else { 1.0 };
        ir[(t * SR) as usize] += (side * 0.25 * (-t / 0.03).exp()) as f32;
    }
    ir[0] = 1.0;
    ir
}

/// `audio` in a room, a different answer for every channel.
fn in_real_room(audio: &Planar, t60: f64) -> Planar {
    audio
        .iter()
        .enumerate()
        .map(|(ch, lane)| convolved(lane, &room_answer(t60, 91 + 2 * ch as u32)))
        .collect()
}

/// `x` read at `position(seconds)` (seconds), with a windowed sinc of 32 samples.
fn warped(x: &[f32], position: impl Fn(f64) -> f64) -> Vec<f32> {
    (0..x.len())
        .map(|i| {
            let p = position(i as f64 / SR) * SR;
            let base = p.floor();
            let part = p - base;
            let mut y = 0.0;
            for k in -15i64..=16 {
                let d = part - k as f64;
                let sinc = if d.abs() < 1e-9 {
                    1.0
                } else {
                    (PI * d).sin() / (PI * d)
                };
                let at = usize::try_from(base as i64 + k).ok();
                let v = at.and_then(|at| x.get(at)).copied().unwrap_or(0.0);
                y += f64::from(v) * sinc * (0.5 + 0.5 * (PI * d / 16.5).cos());
            }
            y as f32
        })
        .collect()
}

/// `x` as a poor lossy codec leaves it: in frames of 1024 samples every bin far below its
/// neighbours is gone, and everything above `cut` Hz.
fn coded(x: &[f32], cut: f64) -> Vec<f32> {
    const SIZE: usize = 1024;
    let Ok(mut fft) = RealFft::new(SIZE) else {
        panic!("a power of two is a valid FFT size");
    };
    let window: Vec<f32> = (0..SIZE)
        .map(|i| (PI * (i as f64 + 0.5) / SIZE as f64).sin() as f32)
        .collect();
    let mut bins = vec![Complex32::new(0.0, 0.0); SIZE / 2 + 1];
    let mut back = vec![0.0f32; SIZE];
    let mut out = vec![0.0f32; x.len() + SIZE];
    for start in (0..x.len()).step_by(SIZE / 2) {
        let frame: Vec<f32> = window
            .iter()
            .enumerate()
            .map(|(i, w)| w * x.get(start + i).copied().unwrap_or(0.0))
            .collect();
        fft.forward(&frame, &mut bins);
        let power: Vec<f32> = bins.iter().map(|b| b.norm_sqr()).collect();
        for (k, b) in bins.iter_mut().enumerate() {
            let around = &power[k - k / 8..(k + k / 8 + 1).min(power.len())];
            let mean = around.iter().sum::<f32>() / around.len() as f32;
            if power[k] < 0.3 * mean || k as f64 * SR / SIZE as f64 > cut {
                *b = Complex32::new(0.0, 0.0);
            }
        }
        fft.inverse(&bins, &mut back);
        for (o, (v, w)) in out[start..].iter_mut().zip(back.iter().zip(&window)) {
            *o += v * w;
        }
    }
    out.truncate(x.len());
    out
}

// ---------------------------------------------------------------------- real sound: benches

/// The noise reducers run on every noise.
static NOISE_TOOLS: [Tool; 4] = [
    taught("spectral-denoise", "default", &[]),
    taught("spectral-denoise", "minus24", &[("reduction", 24.0)]),
    plain("spectral-denoise", "adaptive", &[("mode", 1.0)]),
    plain("voice-denoise", "default", &[]),
];

/// The other modes and tools, run on one noise.
static MORE_NOISE_TOOLS: [Tool; 11] = [
    taught("spectral-denoise", "wiener", &[("algorithm", 0.0)]),
    taught("spectral-denoise", "subtraction", &[("algorithm", 2.0)]),
    taught("spectral-denoise", "gate", &[("algorithm", 3.0)]),
    taught("spectral-denoise", "learned+adaptive", &[("mode", 2.0)]),
    taught("spectral-denoise", "resolution0", &[("resolution", 0.0)]),
    taught("spectral-denoise", "resolution2", &[("resolution", 2.0)]),
    plain(
        "spectral-denoise",
        "adaptive-minus24",
        &[("mode", 1.0), ("reduction", 24.0)],
    ),
    plain("voice-denoise", "minus24", &[("reduction", 24.0)]),
    plain("voice-denoise", "singing", &[("optimize", 1.0)]),
    plain("voice-denoise", "podcast", &[("optimize", 2.0)]),
    plain("dialogue-isolate", "default", &[]),
];

/// White, pink and recorded noise at 30, 20 and 10 dB under real sounds: every noise reducer,
/// learned on the silent start or not.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_noise() {
    let set = real_set();
    let wanted = [
        ("voice", 2),
        ("singing", 1),
        ("guitar", 1),
        ("piano", 1),
        ("drums", 1),
        ("mix", 1),
    ];
    let sounds = sounds(&set, &wanted);
    let recorded: Vec<&Real> = set.iter().filter(|r| r.kind == "noise").collect();
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &sounds {
        for air in [Air::White, Air::Pink] {
            for ratio in [30.0, 20.0, 10.0] {
                tasks.push(Box::new(move || {
                    noise_case(s, air, ratio, &NOISE_TOOLS);
                    let middle = matches!(air, Air::White) && f64::abs(ratio - 20.0) < 1.0;
                    if full() || middle {
                        noise_case(s, air, ratio, &MORE_NOISE_TOOLS);
                    }
                }));
            }
        }
        for (k, &r) in recorded.iter().enumerate() {
            // Every recorded noise at 20 dB and at one more level that takes turns.
            let turn = if k.is_multiple_of(2) { 10.0 } else { 30.0 };
            let ratios = if full() {
                vec![30.0, 20.0, 10.0]
            } else {
                vec![20.0, turn]
            };
            for ratio in ratios {
                tasks.push(Box::new(move || {
                    let mut tools = NOISE_TOOLS.to_vec();
                    if r.says("wind") || r.says("traffic") {
                        tools.push(plain("dewind", "default", &[]));
                    }
                    if r.says("hum") {
                        tools.push(plain("dehum", "default", &[]));
                    }
                    if r.says("vinyl") {
                        tools.push(plain("decrackle", "default", &[]));
                        tools.push(plain("declick", "default", &[]));
                    }
                    if full() {
                        tools.extend_from_slice(&MORE_NOISE_TOOLS);
                    }
                    noise_case(s, Air::Recorded(r), ratio, &tools);
                }));
            }
        }
    }
    in_parallel(8, &tasks);
}

/// `s` with `air` so many dB under it (RMS where it plays), cleaned by `tools`.
fn noise_case(s: &Sound, air: Air<'_>, ratio: f64, tools: &[Tool]) {
    let lanes = air.lanes(s.len(), s.audio.len());
    let noise = at_rms(&lanes, s.rms() * gain_of(-ratio));
    let defect = format!("{}-{ratio:.0}dB", air.name());
    let damaged = sum(&[&s.audio, &noise]);
    let d = Damage::new("real-noise", &defect, s, &s.audio, damaged);
    let quiet = s.quiet();
    let natural = cell_kurtosis(&d.damaged, &quiet).max(1e-9);
    for t in tools {
        d.row(t, Level::Kept, |out| {
            vec![("musical", cell_kurtosis(out, &quiet) / natural)]
        });
    }
}

/// Mains hum 15 dB under real sounds: steady at 50 Hz up to 1 kHz, drifting by 0.3 Hz, and a
/// 60 Hz buzz up to 4.8 kHz.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_hum() {
    let set = real_set();
    let wanted = [
        ("bass", 2),
        ("voice", 2),
        ("singing", 1),
        ("guitar", 1),
        ("mix", 1),
    ];
    let sounds = sounds(&set, &wanted);
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &sounds {
        for defect in ["hum50", "hum50drift", "buzz60"] {
            tasks.push(Box::new(move || hummed(s, defect)));
        }
        tasks.push(Box::new(move || {
            let d = Damage::new("real-hum", "none", s, &s.audio, s.audio.clone());
            for t in [
                plain("dehum", "default", &[]),
                plain("dehum", "base50", &[("base", 1.0)]),
                plain("dehum", "base60", &[("base", 2.0)]),
                plain(
                    "dehum",
                    "strong50",
                    &[("base", 1.0), ("depth", 60.0), ("q", 25.0)],
                ),
            ] {
                d.untouched(&d.case_of(&t), Level::Kept, &[]);
            }
        }));
    }
    in_parallel(8, &tasks);
}

/// De-hum on `s` with one kind of hum.
fn hummed(s: &Sound, defect: &str) {
    let drifting = |t: f64| 50.0 + 0.3 * (TAU * 0.1 * t).sin();
    let noise = match defect {
        "hum50" => mains(s, 20, 1.0, |_| 50.0),
        "hum50drift" => mains(s, 20, 1.0, drifting),
        _ => mains(s, 80, 0.6, |_| 60.0),
    };
    let fixed = if defect == "buzz60" {
        plain("dehum", "base60", &[("base", 2.0)])
    } else {
        plain("dehum", "base50", &[("base", 1.0)])
    };
    let noise = at_rms(&noise, s.rms() * gain_of(-15.0));
    let damaged = sum(&[&s.audio, &noise]);
    let d = Damage::new("real-hum", defect, s, &s.audio, damaged);
    for t in [
        plain("dehum", "default", &[]),
        fixed,
        plain("dehum", "untracked", &[("track", 0.0)]),
        plain(
            "dehum",
            "strong",
            &[("harmonics", 40.0), ("depth", 60.0), ("q", 25.0)],
        ),
    ] {
        d.row(&t, Level::Kept, |_| Vec::new());
    }
}

/// Single clicks, vinyl crackle and digital dropouts in real sounds.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_clicks() {
    let set = real_set();
    let wanted = [
        ("drums", 2),
        ("guitar", 1),
        ("voice", 2),
        ("piano", 1),
        ("mix", 1),
    ];
    let sounds = sounds(&set, &wanted);
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &sounds {
        for defect in ["click1", "click5", "click15", "crackle", "dropouts"] {
            tasks.push(Box::new(move || click_case(s, defect)));
        }
    }
    in_parallel(8, &tasks);
}

/// De-click and De-crackle on one kind of click in `s`. `attacks` counts the true hits of the
/// material, `attacks_hit` those the tool damaged.
fn click_case(s: &Sound, defect: &str) {
    let peak = f64::from(sample_peak(&s.audio));
    let silent: Planar = vec![vec![0.0f32; s.len()]];
    let single = |len: usize| {
        let (lane, spans) = clicked(&silent, len, (0.1 * peak, 0.8 * peak), 0.25, 101);
        (lane[0].clone(), spans)
    };
    let (extra, spans) = match defect {
        "click1" => single(1),
        "click5" => single(5),
        "click15" => single(15),
        "crackle" => crackle(s.len(), peak, 102),
        _ => (Vec::new(), dropouts_in(s)),
    };
    let damaged: Planar = if defect == "dropouts" {
        silenced(&s.audio, &spans)
    } else {
        // A scratch is not equally loud in both channels.
        let lanes = s.audio.iter().zip([1.0f32, 0.7]);
        lanes
            .map(|(c, g)| c.iter().zip(&extra).map(|(v, e)| v + g * e).collect())
            .collect()
    };
    let attacks = attacks_of(&s.audio);
    let d = Damage::new("real-clicks", defect, s, &s.audio, damaged);
    let tools = if defect == "crackle" {
        vec![
            plain("decrackle", "default", &[]),
            plain("decrackle", "strong", &[("sensitivity", 9.0)]),
            plain("declick", "default", &[]),
        ]
    } else {
        vec![
            plain("declick", "default", &[]),
            plain("declick", "strong", &[("sensitivity", 8.0)]),
            plain("declick", "best", &[("quality", 2.0)]),
            plain("decrackle", "default", &[]),
        ]
    };
    for t in &tools {
        d.row(t, Level::Kept, |out| {
            let mut m = click_metrics(&s.audio, &d.damaged, out, &spans);
            // The common figures have these already.
            m.retain(|(name, _)| !name.starts_with("snr"));
            m.extend(attacks_hit(&s.audio, out, &attacks, &spans));
            m
        });
    }
}

/// Places of digital dropouts of 16 to 128 samples, two to five in a second.
fn dropouts_in(s: &Sound) -> Vec<Span> {
    let mut rng = XorShift32::new(103);
    let mut spans = Vec::new();
    let mut at = s.lead + 0.1;
    while at < length_of(&s.audio) - 0.05 {
        let len = 16.0 * (3.0 * unit(&mut rng)).exp2();
        spans.push((at, at + len / SR));
        at += 0.2 + 0.3 * unit(&mut rng);
    }
    spans
}

/// De-clip at 3, 6 and 12 dB over the clip level of 0.5, and on soft clipping at 6 dB over.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_clips() {
    let set = real_set();
    let wanted = [
        ("voice", 2),
        ("singing", 1),
        ("guitar", 1),
        ("bass", 1),
        ("drums", 1),
        ("mix", 1),
    ];
    let sounds = sounds(&set, &wanted);
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &sounds {
        for (defect, over) in [
            ("over3dB", 3.0),
            ("over6dB", 6.0),
            ("over12dB", 12.0),
            ("soft6dB", 6.0),
        ] {
            tasks.push(Box::new(move || clip_case(s, defect, over)));
        }
    }
    in_parallel(8, &tasks);
}

/// De-clip on `s` driven `over` dB over the clip level. The 3 dB the tool turns down by default
/// are put back; the names are those of [`clips`], `clipped_percent` the share of clipped
/// samples.
fn clip_case(s: &Sound, defect: &str, over: f64) {
    let top = f64::from(sample_peak(&s.audio)).max(1e-9);
    let loud = scaled(&s.audio, 0.5 * gain_of(over) / top);
    let bent = |v: f32| {
        if defect == "soft6dB" {
            0.5 * (v / 0.5).tanh()
        } else {
            v.clamp(-0.5, 0.5)
        }
    };
    let damaged: Planar = loud
        .iter()
        .map(|c| c.iter().map(|&v| bent(v)).collect())
        .collect();
    // All channels in one, so that each has its own clipped samples.
    let flat = |x: &Planar| -> Planar { vec![x.concat()] };
    let (wanted, bad) = (flat(&loud), flat(&damaged));
    let cut: Vec<bool> = wanted[0].iter().map(|v| v.abs() > 0.5).collect();
    let share = 100.0 * cut.iter().filter(|c| **c).count() as f64 / cut.len().max(1) as f64;
    let d = Damage::new("real-clips", defect, s, &loud, damaged);
    for (t, back) in [
        (plain("declip", "default", &[]), 3.0),
        (
            plain("declip", "best", &[("quality", 2.0), ("makeup", 0.0)]),
            0.0,
        ),
    ] {
        d.row(&t, Level::Raised(back), |out| {
            let got = flat(out);
            let peak = f64::from(sample_peak(out).max(1e-9) / sample_peak(&loud).max(1e-9));
            vec![
                ("clipped_percent", share),
                ("clip_snr_in", snr(&wanted, &bad, &cut)),
                ("clip_snr_out", snr(&wanted, &got, &cut)),
                ("outside", -snr(&wanted, &got, &inverted(&cut))),
                ("peak", 20.0 * peak.log10()),
            ]
        });
    }
}

/// De-reverb in rooms of 0.3, 0.7 and 1.5 s.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_room() {
    const ROOMS: [(&str, f64, Set<'static>); 3] = [
        ("room0.3s", 0.3, &[("t60", 0.3)]),
        ("room0.7s", 0.7, &[("t60", 0.7)]),
        ("room1.5s", 1.5, &[("t60", 1.5)]),
    ];
    let set = real_set();
    let wanted = [
        ("voice", 2),
        ("singing", 1),
        ("guitar", 1),
        ("drums", 1),
        ("mix", 1),
    ];
    let sounds = sounds(&set, &wanted);
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &sounds {
        for (defect, t60, told) in ROOMS {
            tasks.push(Box::new(move || {
                let damaged = in_real_room(&s.audio, t60);
                roomy(s, defect, damaged, plain("dereverb", "told", told));
            }));
        }
    }
    in_parallel(8, &tasks);
}

/// De-reverb on `s` in a room, with the reverb time left alone, told and measured. `tail_cut`
/// is the drop of the room between 200 Hz and 4 kHz in the pauses after the sound has started.
fn roomy(s: &Sound, defect: &str, damaged: Planar, told: Tool) {
    let d = Damage::new("real-room", defect, s, &s.audio, damaged);
    let quiet = s.quiet();
    let tails: Vec<Span> = quiet.into_iter().filter(|p| p.0 > s.lead).collect();
    let strong = plain(
        "dereverb",
        "measured-strong",
        &[("reduction", 90.0), ("floor", 30.0)],
    );
    for t in [
        plain("dereverb", "default", &[]),
        told,
        Tool {
            hears: Hears::Whole,
            ..plain("dereverb", "measured", &[])
        },
        Tool {
            hears: Hears::Whole,
            ..strong
        },
    ] {
        d.row(&t, Level::Kept, |out| {
            let tail = |x: &Planar| band_energy(x, &tails, (200.0, 4000.0));
            if tails.is_empty() {
                Vec::new()
            } else {
                vec![("tail_cut", ratio_db(tail(&d.damaged), tail(out)))]
            }
        });
    }
}

/// Every way to fill a silent gap.
static FILLERS: [Tool; 7] = [
    plain("interpolate", "default", &[]),
    plain("interpolate", "waveform", &[("method", 1.0)]),
    plain("interpolate", "spectral", &[("method", 2.0)]),
    plain("spectral-repair", "replace", &[("mode", 1.0)]),
    plain(
        "spectral-repair",
        "replace-both",
        &[("mode", 1.0), ("direction", 2.0)],
    ),
    plain("spectral-repair", "pattern", &[("mode", 2.0)]),
    plain("spectral-repair", "partials", &[("mode", 3.0)]),
];

/// What else can be done about a short loud noise.
static BURST_TOOLS: [Tool; 6] = [
    plain("spectral-repair", "default", &[]),
    plain("spectral-repair", "attenuate-both", &[("direction", 2.0)]),
    plain("spectral-repair", "remove", &[("mode", 4.0)]),
    plain("spectral-remove", "default", &[]),
    plain("spectral-remove", "silence", &[("fill", 1.0)]),
    plain("spectral-gain", "minus24", &[("gain", -24.0)]),
];

/// Gaps of 5 to 150 ms and a burst of noise in real sounds, filled in every way; the box tools
/// on a beep; Ambience Match on a gap in recorded noise.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_gaps() {
    let set = real_set();
    let wanted = [
        ("voice", 2),
        ("singing", 1),
        ("guitar", 1),
        ("piano", 1),
        ("mix", 1),
    ];
    let sounds = sounds(&set, &wanted);
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &sounds {
        for (defect, len) in [
            ("gap5ms", 0.005),
            ("gap20ms", 0.02),
            ("gap50ms", 0.05),
            ("gap80ms", 0.08),
            ("gap150ms", 0.15),
        ] {
            tasks.push(Box::new(move || {
                let spans = s.loud_places(3, len);
                let damaged = silenced(&s.audio, &spans);
                gap_case(("real-gaps", defect), s, &spans, &damaged, &FILLERS);
            }));
        }
        tasks.push(Box::new(move || {
            let spans = s.loud_places(3, 0.05);
            let mut burst = hiss(s.len(), 2.0 * s.rms(), 111);
            for (v, inside) in burst.iter_mut().zip(mask_of(s.len(), &spans, 0.0)) {
                if !inside {
                    *v = 0.0;
                }
            }
            let damaged = plus(&s.audio, &burst);
            gap_case(("real-gaps", "burst50ms"), s, &spans, &damaged, &FILLERS);
            gap_case(
                ("real-gaps", "burst50ms"),
                s,
                &spans,
                &damaged,
                &BURST_TOOLS,
            );
        }));
        if matches!(s.kind.as_str(), "voice" | "guitar") {
            tasks.push(Box::new(move || {
                if let Some(&span) = s.loud_places(1, 0.2).first() {
                    beeps("real-gaps", &s.name, &s.audio, span);
                }
            }));
        }
    }
    for r in set.iter().filter(|r| r.kind == "noise") {
        tasks.push(Box::new(move || room_tone_gap(r)));
    }
    in_parallel(8, &tasks);
}

/// Each of `spans` in `damaged` repaired by itself, one after the other, and the figures of
/// all of them together; the names are those of [`dropout`], `gap_snr_in` is the damage.
/// `name` is the area and the defect.
fn gap_case(name: (&str, &str), s: &Sound, spans: &[Span], damaged: &Planar, tools: &[Tool]) {
    let gaps = mask_of(s.len(), spans, 0.0);
    let outside = inverted(&gaps);
    let near: Vec<Span> = spans.iter().map(|p| (p.0 - 0.02, p.1 + 0.02)).collect();
    let borders: Vec<f64> = spans.iter().flat_map(|p| [p.0, p.1]).collect();
    let clean = &s.audio;
    for t in tools.iter().filter(|t| asked_for(t.id)) {
        let key = [name.0, t.id, t.setting, s.name.as_str(), name.1];
        let mut audio = damaged.clone();
        let mut ms = 0.0;
        let mut failed = None;
        for &(from, to) in spans {
            let c = Case {
                setting: t.setting,
                set: t.set,
                sel: Selection::time(from, to),
                ..case(name.0, t.id, &s.name, name.1)
            };
            match c.process(&audio) {
                Ok(out) => {
                    audio = out.audio;
                    ms += out.ms;
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = failed {
            print_row(key, &[("error", &e)], &[], 0.0);
            continue;
        }
        let file = key.join("_");
        dump(&file, "clean", clean, SR);
        dump(&file, "damaged", damaged, SR);
        dump(&file, "processed", &audio, SR);
        let metrics = [
            ("gap_snr_in", snr(clean, damaged, &gaps)),
            ("gap_snr", snr(clean, &audio, &gaps)),
            ("gap_level", level_change(clean, &audio, &gaps)),
            ("lsd_in", lsd(clean, damaged, &near, WIDE)),
            ("lsd_out", lsd(clean, &audio, &near, WIDE)),
            ("outside", -snr(damaged, &audio, &outside)),
            ("edge", edge(&audio, &borders)),
            ("edge_ref", edge(clean, &borders)),
            ("fair", fair(t.id, &s.kind)),
        ];
        print_row(key, &[], &metrics, ms);
    }
}

/// Ambience Match on half a second of silence in a recorded noise, learned further on.
fn room_tone_gap(r: &Real) {
    let clean = start_of(&r.audio, 8.0);
    let total = length_of(&clean);
    if total < 6.0 {
        return;
    }
    let span = (2.0, 2.5);
    let near = [(1.98, 2.52)];
    let name = format!("noise/{}", r.id);
    let damaged = silenced(&clean, &[span]);
    let gap = mask_of(clean[0].len(), &[span], 0.0);
    for (setting, sel) in [
        ("default", Selection::default()),
        ("selected", Selection::time(1.95, 2.55)),
    ] {
        let c = Case {
            setting,
            sel,
            learn: Learn::Passage(3.0, total - 0.1),
            ..case("real-gaps", "ambience-match", &name, "gap500ms")
        };
        c.run(&clean, &damaged, |out| {
            vec![
                ("gap_level_in", level_change(&clean, &damaged, &gap)),
                ("gap_level", level_change(&clean, out, &gap)),
                ("lsd_in", lsd(&clean, &damaged, &near, WIDE)),
                ("lsd_out", lsd(&clean, out, &near, WIDE)),
                ("outside", -snr(&damaged, out, &inverted(&gap))),
                ("edge", edge(out, &[span.0, span.1])),
                ("edge_ref", edge(&clean, &[span.0, span.1])),
                ("fair", 1.0),
                ("seconds", total),
            ]
        });
    }
}

/// Sibilance, plosives, breaths, mouth clicks, wind and music behind real voices, and drums
/// that leak into one.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_voice() {
    let set = real_set();
    let voices = sounds(&set, &[("voice", 4), ("singing", 1)]);
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &voices {
        tasks.push(Box::new(move || real_sibilance(s)));
        tasks.push(Box::new(move || real_plosives(s)));
        tasks.push(Box::new(move || real_breaths(s)));
        tasks.push(Box::new(move || real_mouth_clicks(s)));
        tasks.push(Box::new(move || real_gusts(s)));
        for kind in ["mix", "guitar", "piano"] {
            if let Some(bed) = set.iter().find(|r| r.kind == kind) {
                tasks.push(Box::new(move || over_music(s, bed)));
            }
        }
        if let Some(kit) = set.iter().find(|r| r.kind == "drums") {
            tasks.push(Box::new(move || {
                let drums = looped(&kit.audio, s.len(), 1);
                let name = format!("drums+{}", s.name);
                let learnt = (0.0, s.lead - 0.05);
                for (defect, amount) in [("bleed", 0.3), ("none", 0.0)] {
                    leaked(
                        ["real-voice", name.as_str(), defect],
                        [drums[0].as_slice(), s.audio[0].as_slice()],
                        amount,
                        &s.quiet(),
                        learnt,
                    );
                }
            }));
        }
    }
    in_parallel(8, &tasks);
}

/// Dialogue Isolate on a voice with music 10 dB under it.
fn over_music(s: &Sound, bed: &Real) {
    let music = looped(&bed.audio, s.len(), s.audio.len());
    let music = at_rms(&music, s.rms() * gain_of(-10.0));
    let defect = format!("{}-10dB", bed.kind);
    let damaged = sum(&[&s.audio, &music]);
    let d = Damage::new("real-voice", &defect, s, &s.audio, damaged);
    for t in [
        plain("dialogue-isolate", "music", &[("background_type", 1.0)]),
        plain(
            "dialogue-isolate",
            "music-mute",
            &[("background_type", 1.0), ("background", -60.0)],
        ),
    ] {
        d.row(&t, Level::Kept, |_| Vec::new());
    }
}

/// The hissing consonants of `lane`: where a large part of the energy is above 4.5 kHz, and
/// everything above 4.5 kHz.
fn sibilants(lane: &[f32]) -> (Vec<Span>, Vec<f32>) {
    const STEP: usize = 480;
    let high = shaped(lane, |hz| {
        real(1.0 / (1.0 + (4500.0 / hz.max(1.0)).powi(8)))
    });
    let power = |x: &[f32]| x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
    let steps: Vec<(f64, f64)> = high
        .chunks(STEP)
        .zip(lane.chunks(STEP))
        .map(|(h, all)| (power(h), power(all)))
        .collect();
    let top = steps.iter().fold(0.0f64, |m, s| m.max(s.0));
    let mut spans = Vec::new();
    let mut run = 0usize;
    for (k, &(h, all)) in steps.iter().enumerate() {
        if h > 0.4 * all && h > 0.01 * top {
            run += 1;
            continue;
        }
        if run >= 4 {
            let time = |step: usize| (step * STEP) as f64 / SR;
            spans.push((time(k - run), time(k)));
        }
        run = 0;
    }
    (spans, high)
}

/// De-ess on the voice's own sibilants made 12 dB louder: their level over the natural one
/// before and after (0 is best).
fn real_sibilance(s: &Sound) {
    let (spans, high) = sibilants(&s.audio[0]);
    if spans.len() < 2 {
        println!("W|{}: no clear sibilants, not used for De-ess", s.name);
        return;
    }
    let mut extra = vec![0.0f32; s.len()];
    for &span in &spans {
        add(&mut extra, span, |t| {
            let v = high.get((t * SR).round() as usize).copied();
            3.0 * f64::from(v.unwrap_or(0.0)) * fades(t, span, 0.008, 0.008)
        });
    }
    let damaged = plus(&s.audio, &extra);
    let d = Damage::new("real-voice", "sibilance12dB", s, &s.audio, damaged);
    let hiss_level = |x: &Planar| band_energy(x, &spans, (4500.0, 12_000.0));
    let wanted = hiss_level(&s.audio);
    for t in [
        plain("deess", "default", &[]),
        plain("deess", "strong", &[("threshold", -20.0), ("range", 18.0)]),
        plain("deess", "whole-band", &[("shape", 1.0)]),
    ] {
        d.row(&t, Level::Kept, |out| {
            vec![
                ("sibilants", spans.len() as f64),
                ("sib_in", ratio_db(hiss_level(&d.damaged), wanted)),
                ("sib_out", ratio_db(hiss_level(out), wanted)),
            ]
        });
    }
}

/// De-plosive on bursts of 55 Hz at the start of syllables.
fn real_plosives(s: &Sound) {
    let mut spans: Vec<Span> = Vec::new();
    for at in attacks_of(&s.audio) {
        let t = at as f64 / SR;
        if spans.len() < 6 && spans.last().is_none_or(|p| t > p.0 + 0.7) {
            spans.push((t, t + 0.15));
        }
    }
    if spans.is_empty() {
        println!("W|{}: no clear syllables, not used for De-plosive", s.name);
        return;
    }
    let peak = f64::from(sample_peak(&s.audio));
    let mut extra = vec![0.0f32; s.len()];
    for &span in &spans {
        add(&mut extra, span, |t| {
            let u = t - span.0;
            let wave = (TAU * 55.0 * u).sin() * (-u * 25.0).exp();
            0.9 * peak * wave * fades(t, span, 0.004, 0.04)
        });
    }
    let damaged = plus(&s.audio, &extra);
    let d = Damage::new("real-voice", "plosive", s, &s.audio, damaged);
    let at = mask_of(s.len(), &spans, 0.0);
    let elsewhere = inverted(&mask_of(s.len(), &spans, 0.05));
    for t in [
        plain("deplosive", "default", &[]),
        plain(
            "deplosive",
            "strong",
            &[("sensitivity", 8.0), ("strength", 100.0)],
        ),
    ] {
        d.row(&t, Level::Kept, |out| {
            let error = |x: &Planar| error_energy(&s.audio, x, &at);
            vec![
                ("cut", ratio_db(error(&d.damaged), error(out))),
                ("outside", -snr(&d.damaged, out, &elsewhere)),
            ]
        });
    }
}

/// Breath Control on breaths 20 dB under the voice in its pauses: `cut` is their level drop
/// (14 dB asked for by default).
fn real_breaths(s: &Sound) {
    let spans: Vec<Span> = s
        .pauses
        .iter()
        .filter(|p| p.1 - p.0 > 0.4)
        .map(|p| {
            if p.0 < 0.01 {
                (p.1 - 0.4, p.1 - 0.12)
            } else {
                (p.0 + 0.08, p.0 + 0.32)
            }
        })
        .collect();
    let mut rng = XorShift32::new(121);
    let mut noise = vec![0.0f32; s.len()];
    for &span in &spans {
        add(&mut noise, span, |t| {
            f64::from(rng.next_bipolar()) * fades(t, span, 0.07, 0.08)
        });
    }
    let at = mask_of(s.len(), &spans, 0.0);
    let breath: Planar = vec![band_noise(&noise, (900.0, 6000.0))];
    let count = at.iter().filter(|a| **a).count().max(1) as f64;
    let own = (energy(&breath, &at) / count).sqrt().max(1e-12);
    let breath = scaled(&breath, 0.1 * s.rms() / own);
    let damaged = plus(&s.audio, &breath[0]);
    let d = Damage::new("real-voice", "breath", s, &s.audio, damaged);
    for t in [
        plain("breath-control", "default", &[]),
        plain(
            "breath-control",
            "strong",
            &[("sensitivity", 8.0), ("gain", -40.0)],
        ),
    ] {
        d.row(&t, Level::Kept, |out| {
            vec![
                ("breaths", spans.len() as f64),
                ("cut", ratio_db(energy(&d.damaged, &at), energy(out, &at))),
            ]
        });
    }
}

/// Mouth De-click on short ringing clicks, quiet against the voice.
fn real_mouth_clicks(s: &Sound) {
    let peak = f64::from(sample_peak(&s.audio));
    let mut rng = XorShift32::new(122);
    let mut lane = vec![0.0f32; s.len()];
    let mut spans = Vec::new();
    let mut at = s.lead - 0.5;
    while at < length_of(&s.audio) - 0.1 {
        let level = peak * (0.03 + 0.09 * unit(&mut rng));
        let hz = 2000.0 + 2500.0 * unit(&mut rng);
        add(&mut lane, (at, at + 0.0025), |t| {
            let u = t - at;
            level * (TAU * hz * u).cos() * (-u * 1400.0).exp()
        });
        spans.push((at, at + 0.0025));
        at += 0.1 + 0.15 * unit(&mut rng);
    }
    let damaged = plus(&s.audio, &lane);
    let d = Damage::new("real-voice", "mouth", s, &s.audio, damaged);
    for t in [
        plain("mouth-declick", "default", &[]),
        plain("mouth-declick", "strong", &[("sensitivity", 8.0)]),
        plain("declick", "default", &[]),
    ] {
        d.row(&t, Level::Kept, |out| {
            let mut m = click_metrics(&s.audio, &d.damaged, out, &spans);
            m.retain(|(name, _)| !name.starts_with("snr"));
            m
        });
    }
}

/// Gusts of wind below 150 Hz, `n` samples at any level.
fn gusts_of(n: usize) -> Vec<f32> {
    let low = shaped(&hiss(n, 1.0, 123), |hz| {
        real(1.0 / (1.0 + (hz / 70.0).powi(4)))
    });
    let slow = |i: usize| 0.6 + 0.4 * (TAU * 0.7 * i as f64 / SR).sin();
    low.iter()
        .enumerate()
        .map(|(i, &v)| (f64::from(v) * slow(i)) as f32)
        .collect()
}

/// De-wind on gusts as loud as the voice.
fn real_gusts(s: &Sound) {
    let gusts = at_rms(&vec![gusts_of(s.len())], s.rms());
    let damaged = plus(&s.audio, &gusts[0]);
    let d = Damage::new("real-voice", "gusts", s, &s.audio, damaged);
    for t in [
        plain("dewind", "default", &[]),
        plain("dewind", "strong", &[("strength", 100.0)]),
    ] {
        d.row(&t, Level::Kept, |_| Vec::new());
    }
}

/// Lost highs, a telephone band and a poor codec for Spectral Recovery; wow and flutter; a
/// late channel; a DC offset; and Enhance on what it is made for.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_recovery() {
    let set = real_set();
    let wanted = [
        ("mix", 1),
        ("guitar", 1),
        ("drums", 1),
        ("voice", 2),
        ("singing", 1),
    ];
    let bright = sounds(&set, &wanted);
    let wanted = [("guitar", 1), ("piano", 1), ("strings", 1), ("singing", 1)];
    let held = sounds(&set, &wanted);
    let dirty = sounds(&set, &[("voice", 2), ("singing", 1), ("mix", 1)]);
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &bright {
        for defect in ["cut8k", "cut11k", "cut16k", "band300-3400", "lossy11k"] {
            tasks.push(Box::new(move || lost_band(s, defect)));
        }
        if s.audio.len() > 1 {
            for late in [10.5, 24.0] {
                tasks.push(Box::new(move || late_channel(s, late)));
            }
        }
        tasks.push(Box::new(move || {
            let damaged = plus(&s.audio, &vec![0.05f32; s.len()]);
            let d = Damage::new("real-recovery", "dc0.05", s, &s.audio, damaged);
            let t = plain("channel-ops", "default", &[]);
            d.row(&t, Level::Kept, |_| Vec::new());
        }));
    }
    for s in &held {
        for (defect, cents, hz) in [("wow25", 25.0, 0.75), ("flutter10", 10.0, 7.0)] {
            tasks.push(Box::new(move || drifting(s, defect, cents, hz)));
        }
    }
    for s in &dirty {
        for defect in ["none", "white-20dB", "hum50", "room0.7s", "over6dB"] {
            tasks.push(Box::new(move || enhanced(s, defect, None)));
        }
    }
    in_parallel(8, &tasks);
}

/// Enhance on more sounds and more faults: light and heavy ones, a wrong tone, an uneven level,
/// several faults at once, and a clean copy that is only quiet.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_enhance() {
    const FAULTS: [&str; 19] = [
        "none-quiet",
        "white-40dB",
        "pink-30dB",
        "hum50-30dB",
        "buzz60",
        "rumble",
        "dc0.05",
        "click5",
        "crackle",
        "over3dB",
        "over12dB",
        "room0.3s",
        "room1.5s",
        "dull",
        "thin",
        "boomy",
        "sharp",
        "uneven",
        "several",
    ];
    let set = real_set();
    let wanted = [
        ("voice", 4),
        ("singing", 2),
        ("mix", 2),
        ("drums", 1),
        ("guitar", 1),
        ("piano", 1),
        ("bass", 1),
    ];
    let sounds = sounds(&set, &wanted);
    let recorded: Vec<&Real> = set.iter().filter(|r| r.kind == "noise").collect();
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for (k, s) in sounds.iter().enumerate() {
        for fault in FAULTS {
            tasks.push(Box::new(move || enhanced(s, fault, None)));
        }
        if s.kind == "voice" {
            tasks.push(Box::new(move || enhanced(s, "gusts", None)));
        }
        // The recorded noises take turns.
        if let Some(&r) = recorded.get(k % recorded.len().max(1)) {
            tasks.push(Box::new(move || {
                enhanced(s, &format!("{}-20dB", r.id), Some(r));
            }));
        }
    }
    in_parallel(8, &tasks);
}

/// Spectral Recovery and Enhance on `s` without its highs. `high_ref` is the level of the lost
/// band in the clean sound over all of it: under -60 dB there was nothing to lose. `high_in`
/// and `high_out` are the band's level against the clean one, `high_lsd_in` and
/// `high_lsd_out` its distance, `outside` is the change below the cut.
fn lost_band(s: &Sound, defect: &str) {
    let (from, cut) = match defect {
        "cut8k" => (0.0, 8000.0),
        "cut16k" => (0.0, 16_000.0),
        "band300-3400" => (300.0, 3400.0),
        _ => (0.0, 11_000.0),
    };
    let band = |hz: f64| real(if hz >= from && hz < cut { 1.0 } else { 0.0 });
    let lossy = defect == "lossy11k";
    let damaged: Planar = s
        .audio
        .iter()
        .map(|lane| {
            if lossy {
                coded(lane, cut)
            } else {
                shaped(lane, band)
            }
        })
        .collect();
    let whole = [(0.0, 1e9)];
    let high = (cut * 1.05, 18_000.0);
    let low = (from.max(50.0) * 1.05, cut * 0.95);
    let wanted = band_energy(&s.audio, &whole, high);
    let all = band_energy(&s.audio, &whole, (20.0, 24_000.0));
    let d = Damage::new("real-recovery", defect, s, &s.audio, damaged);
    let set = [("auto", 0.0), ("cutoff", cut)];
    let manual = Case {
        setting: "manual",
        set: &set,
        ..case("real-recovery", "spectral-recovery", &s.name, defect)
    };
    let default = d.case_of(&plain("spectral-recovery", "default", &[]));
    let mut cases = vec![(default, Level::Kept), (manual, Level::Kept)];
    let enhance = ENHANCE.iter().chain(enhance_alone());
    cases.extend(enhance.map(|t| (d.case_of(t), Level::Matched)));
    for (c, level) in cases {
        d.measured(&c, level, |out| {
            let over = |x: &Planar| ratio_db(band_energy(x, &whole, high), wanted);
            let changed = band_energy(&difference(&d.damaged, out), &whole, low);
            let mut m = vec![
                ("high_ref", ratio_db(wanted, all)),
                ("high_in", over(&d.damaged)),
                ("high_out", over(out)),
                ("high_lsd_in", lsd(&s.audio, &d.damaged, &whole, high)),
                ("high_lsd_out", lsd(&s.audio, out, &whole, high)),
                (
                    "outside",
                    ratio_db(changed, band_energy(&d.damaged, &whole, low)),
                ),
                ("lsd_in", d.before[2]),
                ("lsd_out", lsd(&s.audio, out, &whole, WIDE)),
            ];
            m.extend(losses(&d.tiles, &tiles_of(&s.audio, out)));
            m
        });
    }
}

/// Azimuth on `s` with its second channel `late` samples late.
fn late_channel(s: &Sound, late: f64) {
    let mut damaged = s.audio.clone();
    damaged[1] = shaped(&s.audio[1], |hz| {
        Complex32::from_polar(1.0, (-TAU * hz * late / SR) as f32)
    });
    let defect = format!("late{late}");
    let d = Damage::new("real-recovery", &defect, s, &s.audio, damaged);
    let t = plain("azimuth", "default", &[]);
    d.row(&t, Level::Kept, |_| Vec::new());
}

/// Wow & Flutter on `s` played at a speed that swings by `cents` at `hz`: `wobble_in`,
/// `wobble_out` are the [`speed_spread`] against the clean sound (lower is better).
fn drifting(s: &Sound, defect: &str, cents: f64, hz: f64) {
    // The position is the integral of the speed.
    let depth = ((cents / 1200.0).exp2() - 1.0) / (TAU * hz);
    let position = |t: f64| t + depth * (1.0 - (TAU * hz * t).cos());
    let damaged: Planar = s.audio.iter().map(|c| warped(c, position)).collect();
    let d = Damage::new("real-recovery", defect, s, &s.audio, damaged);
    let speed = |x: &Planar| speed_spread(&s.audio[0], &x[0], s.lead);
    for t in [
        plain("wow-flutter", "default", &[]),
        plain("wow-flutter", "both", &[("type", 2.0)]),
    ] {
        d.measured(&d.case_of(&t), Level::Kept, |out| {
            vec![
                ("wobble_in", speed(&d.damaged)),
                ("wobble_out", speed(out)),
                ("lsd_in", d.before[2]),
                ("lsd_out", lsd(&s.audio, out, &[(0.0, 1e9)], WIDE)),
            ]
        });
    }
}

/// Enhance on one fault of `s`; `air` is a recorded noise to put 20 dB under it. It sets the
/// level on purpose, so the output is compared at the level of the clean sound.
fn enhanced(s: &Sound, defect: &str, air: Option<&Real>) {
    let peak = f64::from(sample_peak(&s.audio)).max(1e-9);
    let driven = |db: f64| 0.5 * gain_of(db) / peak;
    let gain = match defect {
        "over3dB" | "several" => driven(3.0),
        "over6dB" => driven(6.0),
        "over12dB" => driven(12.0),
        "none-quiet" => gain_of(-20.0),
        _ => 1.0,
    };
    let clean = scaled(&s.audio, gain);
    let (n, channels) = (s.len(), s.audio.len());
    let noise = match (air, defect) {
        (Some(r), _) => Some((Air::Recorded(r), -20.0)),
        (_, "white-20dB") => Some((Air::White, -20.0)),
        (_, "white-40dB") => Some((Air::White, -40.0)),
        (_, "pink-30dB") => Some((Air::Pink, -30.0)),
        (_, "several") => Some((Air::White, -30.0)),
        _ => None,
    };
    let (ticks, spans) = match defect {
        "click5" => {
            let silent: Planar = vec![vec![0.0f32; n]];
            let (mut lane, spans) = clicked(&silent, 5, (0.1 * peak, 0.8 * peak), 1.0, 142);
            (lane.remove(0), spans)
        }
        "crackle" => crackle(n, peak, 143),
        _ => (Vec::new(), Vec::new()),
    };
    // `x` with a sound so many dB against the wanted one.
    let with = |x: &Planar, extra: &Planar, db: f64| {
        let extra = at_rms(extra, s.rms() * gain * gain_of(db));
        sum(&[x, &extra])
    };
    let clipped = |x: &Planar| -> Planar {
        x.iter()
            .map(|c| c.iter().map(|v| v.clamp(-0.5, 0.5)).collect())
            .collect()
    };
    let damaged = match defect {
        "hum50" => with(&clean, &mains(s, 20, 1.0, |_| 50.0), -15.0),
        "hum50-30dB" => with(&clean, &mains(s, 20, 1.0, |_| 50.0), -30.0),
        "buzz60" => with(&clean, &mains(s, 80, 0.6, |_| 60.0), -15.0),
        "gusts" => with(&clean, &vec![gusts_of(n); channels], 0.0),
        "rumble" => {
            let low = shaped(&hiss(n, 1.0, 141), |hz| real(hump(hz, 22.0, 0.4)));
            with(&clean, &vec![low; channels], -10.0)
        }
        "dc0.05" => plus(&clean, &vec![0.05f32; n]),
        // A scratch is not equally loud in both channels.
        "click5" | "crackle" => clean
            .iter()
            .zip([1.0f32, 0.7])
            .map(|(c, g)| c.iter().zip(&ticks).map(|(v, e)| v + g * e).collect())
            .collect(),
        "over3dB" | "over6dB" | "over12dB" => clipped(&clean),
        "room0.3s" => in_real_room(&clean, 0.3),
        "room0.7s" => in_real_room(&clean, 0.7),
        "room1.5s" => in_real_room(&clean, 1.5),
        "dull" => toned(&clean, |hz| -12.0 * above(hz, 4000.0)),
        "thin" => toned(&clean, |hz| -12.0 * (1.0 - above(hz, 250.0))),
        "boomy" => toned(&clean, |hz| 9.0 * hump(hz, 180.0, 0.5)),
        "sharp" => toned(&clean, |hz| 9.0 * hump(hz, 6500.0, 0.4)),
        "uneven" => uneven(&clean),
        "several" => {
            let room = in_real_room(&clean, 0.3);
            let hum = with(&room, &mains(s, 20, 1.0, |_| 50.0), -25.0);
            clipped(&with(&hum, &Air::White.lanes(n, channels), -30.0))
        }
        _ => match &noise {
            Some((air, db)) => with(&clean, &air.lanes(n, channels), *db),
            None => clean.clone(),
        },
    };
    let d = Damage::new("real-enhance", defect, s, &clean, damaged);
    let attacks = attacks_of(&clean);
    let quiet = s.quiet();
    for t in ENHANCE.iter().chain(enhance_alone()) {
        if defect.starts_with("none") {
            d.untouched(&d.case_of(t), Level::Fitted, &attacks);
            continue;
        }
        d.row(t, Level::Fitted, |out| {
            if noise.is_some() {
                let natural = cell_kurtosis(&d.damaged, &quiet).max(1e-9);
                return vec![("musical", cell_kurtosis(out, &quiet) / natural)];
            }
            if spans.is_empty() {
                return Vec::new();
            }
            let mut m = click_metrics(&clean, &d.damaged, out, &spans);
            // The common figures have these already.
            m.retain(|(name, _)| !name.starts_with("snr"));
            m.extend(attacks_hit(&clean, out, &attacks, &spans));
            m
        });
    }
}

/// 1 at `at` Hz, falling off over `wide` octaves to both sides.
fn hump(hz: f64, at: f64, wide: f64) -> f64 {
    let away = (hz.max(1.0) / at).log2() / wide;
    (-0.5 * away * away).exp()
}

/// 1 well above `at` Hz, 0 well under it.
fn above(hz: f64, at: f64) -> f64 {
    1.0 / (1.0 + (at / hz.max(1.0)).powi(4))
}

/// `audio` with a gain of `db(hz)`.
fn toned(audio: &Planar, db: impl Fn(f64) -> f64) -> Planar {
    audio
        .iter()
        .map(|c| shaped(c, |hz| real(gain_of(db(hz)))))
        .collect()
}

/// `audio` with another level every two seconds, as from a speaker who moves about; 50 ms from
/// one level to the next.
fn uneven(audio: &Planar) -> Planar {
    const LEVELS: [f64; 4] = [0.0, -9.0, 3.0, -6.0];
    let gain = |i: usize| {
        let t = i as f64 / SR;
        let k = (t / 2.0) as usize;
        let (from, to) = (LEVELS[k.saturating_sub(1) % 4], LEVELS[k % 4]);
        let way = ((t - 2.0 * k as f64) / 0.05).min(1.0);
        gain_of(from + way * (to - from))
    };
    let levelled = |(i, &v): (usize, &f32)| (f64::from(v) * gain(i)) as f32;
    audio
        .iter()
        .map(|c| c.iter().enumerate().map(levelled).collect())
        .collect()
}

/// What Enhance does to each sound of a list, at its defaults and with only its repairs, one
/// line each: `E|name|setting|change|loudness|true peak|words`. `change` is the error it made
/// over the sound, dB, with one overall gain taken out; the loudness (LUFS) and the peak (dB)
/// are those of its output. In a clean sound every repair is a false alarm. A line of the list
/// `HYP_SPECTRAL_LIST` is the name, the sample rate and the file of a sound (one channel of
/// 32-bit float samples), separated by tabs.
#[test]
#[ignore = "needs HYP_SPECTRAL_LIST, run in release with --nocapture"]
fn enhance_of_sounds() {
    let list = std::env::var("HYP_SPECTRAL_LIST").unwrap_or_default();
    let text = match std::fs::read_to_string(&list) {
        Ok(text) => text,
        Err(e) => {
            println!("W|cannot read the list HYP_SPECTRAL_LIST={list}: {e}");
            return;
        }
    };
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for line in text.lines() {
        let mut cells = line.split('\t').map(str::trim);
        let (Some(name), Some(rate), Some(file)) = (cells.next(), cells.next(), cells.next())
        else {
            continue;
        };
        tasks.push(Box::new(move || {
            let (Ok(sr), Ok(bytes)) = (rate.parse(), std::fs::read(file)) else {
                println!("W|cannot read {name}");
                return;
            };
            let samples = bytes.chunks_exact(4);
            let audio: Planar = vec![
                samples
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .collect(),
            ];
            for t in &ENHANCE {
                println!("E|{name}|{}|{}", t.setting, enhance_says(&audio, sr, t.set));
            }
        }));
    }
    in_parallel(8, &tasks);
}

/// `change|loudness|true peak|words` of Enhance with `set` on `audio`.
fn enhance_says(audio: &Planar, sr: f64, set: Set<'_>) -> String {
    let tool = EnhanceTool::default();
    let mut params = Params::defaults(tool.params());
    for &(id, v) in set {
        params.set(tool.params(), id, v);
    }
    let whole = Selection::default();
    match render(
        &snapshot_of(audio, sr),
        &whole,
        &tool,
        &params,
        &mut Job::new(),
    ) {
        Ok(r) => {
            let (lufs, peak) = loudness_of(&r.audio, sr).unwrap_or((-120.0, -120.0));
            format!(
                "{:.1}|{lufs:.1}|{peak:.1}|{}",
                -si_sdr(audio, &r.audio, &everywhere(audio)),
                tool.result_summary().unwrap_or_default()
            )
        }
        Err(e) => format!("0|0|0|error: {e}"),
    }
}

/// Enhance at its defaults, and only its repairs: tone and level change a sound on purpose.
const ENHANCE: [Tool; 2] = [
    plain("enhance", "default", &[]),
    plain("enhance", "repairs", &[("tone", 0.0), ("level", 0.0)]),
];

/// The steps of Enhance in the order it takes them.
const STEPS: [&str; 9] = [
    "declip", "declick", "hum", "wind", "noise", "reverb", "restore", "tone", "level",
];

/// Settings of Enhance with nothing on but the step `on` of [`STEPS`].
const fn only(on: usize) -> [(&'static str, f64); 9] {
    let mut set = [("", 0.0); 9];
    let mut i = 0;
    while i < set.len() {
        set[i] = (STEPS[i], if i == on { 1.0 } else { 0.0 });
        i += 1;
    }
    set
}

/// One of [`STEPS`] after the other; none of them in the last one.
static ONLY: [[(&str, f64); 9]; 10] = [
    only(0),
    only(1),
    only(2),
    only(3),
    only(4),
    only(5),
    only(6),
    only(7),
    only(8),
    only(9),
];

/// Each step of Enhance alone, and Enhance without any.
static ENHANCE_ALONE: [Tool; 10] = [
    plain("enhance", "only-declip", &ONLY[0]),
    plain("enhance", "only-declick", &ONLY[1]),
    plain("enhance", "only-hum", &ONLY[2]),
    plain("enhance", "only-wind", &ONLY[3]),
    plain("enhance", "only-noise", &ONLY[4]),
    plain("enhance", "only-reverb", &ONLY[5]),
    plain("enhance", "only-restore", &ONLY[6]),
    plain("enhance", "only-tone", &ONLY[7]),
    plain("enhance", "only-level", &ONLY[8]),
    plain("enhance", "nothing", &ONLY[9]),
];

/// [`ENHANCE_ALONE`] if `HYP_SPECTRAL_STEPS=1` asks for it.
fn enhance_alone() -> &'static [Tool] {
    let asked = std::env::var_os("HYP_SPECTRAL_STEPS").is_some_and(|v| v == "1");
    if asked { &ENHANCE_ALONE } else { &[] }
}

/// Every tool that repairs or cleans a whole file, at its defaults, and by how much its output
/// has to be raised before it is compared.
static REPAIRS: [(Tool, Level); 22] = [
    (plain("declick", "default", &[]), Level::Kept),
    (plain("decrackle", "default", &[]), Level::Kept),
    (plain("mouth-declick", "default", &[]), Level::Kept),
    (taught("spectral-denoise", "default", &[]), Level::Kept),
    (
        plain("spectral-denoise", "adaptive", &[("mode", 1.0)]),
        Level::Kept,
    ),
    (plain("voice-denoise", "default", &[]), Level::Kept),
    (plain("dialogue-isolate", "default", &[]), Level::Kept),
    (plain("dehum", "default", &[]), Level::Kept),
    (plain("dehum", "base50", &[("base", 1.0)]), Level::Kept),
    (plain("declip", "default", &[]), Level::Raised(3.0)),
    (plain("deess", "default", &[]), Level::Kept),
    (plain("deplosive", "default", &[]), Level::Kept),
    (plain("dewind", "default", &[]), Level::Kept),
    (plain("dereverb", "default", &[]), Level::Kept),
    (plain("breath-control", "default", &[]), Level::Kept),
    (plain("spectral-recovery", "default", &[]), Level::Kept),
    (plain("wow-flutter", "default", &[]), Level::Kept),
    (plain("azimuth", "default", &[]), Level::Kept),
    (plain("channel-ops", "default", &[]), Level::Kept),
    (plain("ambience-match", "default", &[]), Level::Kept),
    (ENHANCE[0], Level::Fitted),
    (ENHANCE[1], Level::Fitted),
];

/// Tools of the other real benches that need a selection or two related channels.
static OTHER_REPAIRS: [&str; 5] = [
    "interpolate",
    "spectral-repair",
    "spectral-remove",
    "spectral-gain",
    "debleed",
];

/// Tools that repair nothing: they split, shape, measure or make sound. The synthetic benches
/// know their exact answers.
static NOT_REPAIRS: [&str; 17] = [
    "spectral-isolate",
    "music-rebalance",
    "center-extract",
    "deconstruct",
    "gain",
    "normalize",
    "loudness",
    "eq",
    "eq-match",
    "fade",
    "phase",
    "time-pitch",
    "resample",
    "dither",
    "leveler",
    "signal-generator",
    "channel-layout",
];

/// Every repair tool on every clean recording: whatever it changes is damage. The learned
/// noise reducer hears white noise 20 dB under the sound (`none-learnt20dB`), so it takes away
/// a noise that is not there; Ambience Match hears one 50 dB under it.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_clean() {
    for m in ModuleRegistry::with_builtin().iter() {
        let id = m.id();
        let known = REPAIRS.iter().any(|(t, _)| t.id == id)
            || OTHER_REPAIRS.contains(&id)
            || NOT_REPAIRS.contains(&id);
        if !known {
            println!("W|{id}: a tool that no real sound bench knows");
        }
    }
    let set = real_set();
    let clean = set.iter().filter(|r| r.kind != "noise");
    let sounds: Vec<Sound> = clean.map(Sound::new).collect();
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for s in &sounds {
        // Four tasks a sound, so that one recording does not hold up the end.
        for part in 0..4 {
            tasks.push(Box::new(move || {
                let d = Damage::new("real-clean", "none", s, &s.audio, s.audio.clone());
                let attacks = attacks_of(&s.audio);
                for (t, level) in REPAIRS.iter().skip(part).step_by(4) {
                    clean_case(&d, t, *level, &attacks);
                }
                for t in enhance_alone().iter().skip(part).step_by(4) {
                    clean_case(&d, t, Level::Fitted, &attacks);
                }
            }));
        }
        tasks.push(Box::new(move || {
            let spans = s.loud_places(3, 0.05);
            gap_case(("real-clean", "none"), s, &spans, &s.audio, &FILLERS);
            gap_case(("real-clean", "none"), s, &spans, &s.audio, &BURST_TOOLS);
        }));
    }
    in_parallel(8, &tasks);
}

/// `t` on the clean sound of `d`.
fn clean_case(d: &Damage<'_>, t: &Tool, level: Level, attacks: &[usize]) {
    let s = d.sound;
    let (defect, db) = match t.id {
        "azimuth" if s.audio.len() < 2 => return,
        "ambience-match" => ("none-learnt50dB", -50.0),
        _ if matches!(t.hears, Hears::Lead) => ("none-learnt20dB", -20.0),
        _ => {
            d.untouched(&d.case_of(t), level, attacks);
            return;
        }
    };
    let noise = Air::White.lanes(s.len(), s.audio.len());
    let noise = at_rms(&noise, s.rms() * gain_of(db));
    let c = Case {
        defect,
        learn: Learn::From(&noise),
        ..d.case_of(t)
    };
    d.untouched(&c, level, attacks);
}

/// Render time of every repair tool on 5, 20 and 60 s of a stereo mix with hiss, hum and
/// clicks: `per_s5`, `per_s20`, `per_s60` in ms per second of sound, and `growth`, the last
/// over the first (1: the time follows the length). The two tools for a selection work on
/// 50 ms, so their `growth` should be far below 1. Run it alone for true times.
#[test]
#[ignore = "real sound bench, needs HYP_SPECTRAL_SET, run in release with --nocapture"]
fn real_length() {
    let set = real_set();
    let mut kinds = ["mix", "guitar", "piano", "voice"].iter();
    let Some(r) = kinds.find_map(|kind| set.iter().find(|r| r.kind == *kind)) else {
        return;
    };
    let name = format!("{}/{}", r.kind, r.id);
    let long = dirty_minute(r);
    let peak = f64::from(sample_peak(&long));
    let noise: Planar = vec![hiss(SR as usize, 0.003 * peak, 134); 2];
    let cuts: Vec<Planar> = [5.0, 20.0, 60.0]
        .iter()
        .map(|&seconds| start_of(&long, seconds))
        .collect();
    let mut cases: Vec<(Tool, Selection)> = REPAIRS
        .iter()
        .map(|(t, _)| (*t, Selection::default()))
        .collect();
    let spot = Selection::time(2.0, 2.05);
    cases.push((plain("debleed", "default", &[]), Selection::default()));
    cases.push((plain("interpolate", "default", &[]), spot.clone()));
    cases.push((plain("spectral-repair", "default", &[]), spot));
    cases.retain(|(t, _)| asked_for(t.id));
    let mut tasks: Vec<Task<'_>> = Vec::new();
    for (t, sel) in &cases {
        let (name, cuts, noise) = (&name, &cuts, &noise);
        tasks.push(Box::new(move || {
            let c = Case {
                setting: t.setting,
                set: t.set,
                sel: sel.clone(),
                learn: if matches!(t.hears, Hears::Lead) || t.id == "ambience-match" {
                    Learn::From(noise)
                } else {
                    Learn::None
                },
                ..case("real-length", t.id, name, "5-60s")
            };
            let mut times = [0.0f64; 3];
            for (time, cut) in times.iter_mut().zip(cuts) {
                match c.process(cut) {
                    Ok(out) => *time = out.ms,
                    Err(e) => {
                        print_row(c.key(), &[("error", &e)], &[], 0.0);
                        return;
                    }
                }
            }
            let [short, middle, long] = times;
            let metrics = [
                ("per_s5", short / 5.0),
                ("per_s20", middle / 20.0),
                ("per_s60", long / 60.0),
                ("growth", (long / 60.0) / (short / 5.0).max(1e-6)),
                ("seconds", 60.0),
            ];
            print_row(c.key(), &[], &metrics, long);
        }));
    }
    in_parallel(3, &tasks);
}

/// A minute of `r` in stereo with hiss, hum and crackle.
fn dirty_minute(r: &Real) -> Planar {
    let n = (60.0 * SR) as usize;
    let mut long = looped(&r.audio, n, 2);
    let peak = f64::from(sample_peak(&long)).max(1e-9);
    let (ticks, _) = crackle(n, 0.5 * peak, 131);
    let tone = hum(n, 0.02 * peak, |_| 50.0);
    for (ch, lane) in long.iter_mut().enumerate() {
        let air = hiss(n, 0.003 * peak, 132 + ch as u32);
        for (v, ((a, b), c)) in lane.iter_mut().zip(air.iter().zip(&ticks).zip(&tone)) {
            *v += a + b + c;
        }
    }
    long
}
