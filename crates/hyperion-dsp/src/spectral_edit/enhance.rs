//! Enhance: one-click clean-up. It measures the recording (speech or music, an offset,
//! clipping, clicks, wind, mains hum, rumble, noise, room echo, a codec cut, the loudness), then
//! runs the repair tools that apply, in a fixed order, with settings drawn from the measurements
//! and one Amount control. A clean recording only gets its level. Each step that fails is undone
//! and skipped; only cancelling stops the run.

use super::document::{Planar, planar_len};
use super::level::{
    BandShape, EqTool, LevelerOptions, Section, level, loudness_of, true_peak_limit,
};
use super::lpc::{ClickFlavour, ClickOptions, repair_clicks};
use super::module::{ModuleCategory, ModuleError, ParamSpec, ParamUnit, Params, SpectralModule};
use super::noise::{
    DenoiseOptions, GainRule, NoiseSource, analyse_frames, analyse_whole_frames, denoise,
};
use super::ops::{Region, default_stft_for};
use super::readings::{
    busiest_rate, clipped_runs, highs_over_hiss, level_under, phrases, steady_low, steady_offset,
    voice_over_noise,
};
use super::recovery::{SpectralRecoveryTool, detect_bandwidth_cutoff};
use super::restore::{
    DeclipTool, DeessTool, DehumTool, DereverbTool, DewindTool, VoiceDenoiseTool,
};
use super::room::estimate_reverb_time;
use super::selection::Selection;
use super::speech::detect_speech;
use super::stft::{EditWindow, StftLayout};
use super::utility::{Summary, mono_mix, sample_peak};
use super::wind_level::find_wind;
use super::{Job, SpectralError, db_to_gain, power_to_db};
use crate::spectral::{Complex32, RealFft, symmetric_hann};

/// Material Enhance was set to, or detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Material {
    /// Speech or vocals.
    Voice,
    /// Full mixes and instruments.
    Music,
}

fn percentile(v: &mut [f32], q: f64) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let k = ((v.len() - 1) as f64 * q).round() as usize;
    let (_, x, _) = v.select_nth_unstable_by(k, f32::total_cmp);
    *x
}

fn frame_levels(x: &[f32], frame: usize) -> Vec<f32> {
    x.chunks_exact(frame.max(1))
        .map(|c| {
            let ms = c.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / c.len() as f64;
            power_to_db(ms as f32, -160.0)
        })
        .collect()
}

fn filtered(x: &[f32], sr: f64, stages: &[(BandShape, f64)]) -> Vec<f32> {
    let mut y = x.to_vec();
    for &(shape, hz) in stages {
        Section::new(shape, sr, hz, 0.0, 0.71).run(&mut y);
    }
    y
}

fn head(x: &[f32], sr: f64, seconds: f64) -> &[f32] {
    &x[..x.len().min((seconds * sr) as usize)]
}

/// Parts of the band that is searched for hiss, Hz.
const HISS_PARTS: [(f64, f64); 5] = [
    (5000.0, 6000.0),
    (6000.0, 7200.0),
    (7200.0, 8600.0),
    (8600.0, 10_200.0),
    (10_200.0, 12_000.0),
];

/// Whether hiss lies under the music in the first two minutes of `mono`.
///
/// How far the loud frames of 5-12 kHz stand over the quiet ones does not tell: cymbals and
/// bright pads leave no gaps. So the quietest frames must sound like hiss. They come back to
/// one level and stay there (the end of a decay passes every level once), and in most parts of
/// the band the power is spread as evenly as in noise and moves as noise does: less than
/// cymbals, more than a held tone.
///
/// # Errors
/// FFT errors.
pub fn detect_hiss(mono: &[f32], sr: f64) -> Result<bool, SpectralError> {
    let x = head(mono, sr, 120.0);
    let frame = (0.03 * sr) as usize;
    let top = (0.45 * sr).min(12_000.0);
    let band = [
        (BandShape::LowCut, 5000.0),
        (BandShape::LowCut, 5000.0),
        (BandShape::HighCut, top),
        (BandShape::HighCut, top),
    ];
    let levels = frame_levels(&filtered(x, sr, &band), frame);
    // Digital silence is not a floor, and music that is silent a lot has no hiss under it.
    let mut live: Vec<f32> = levels.iter().copied().filter(|&l| l > -110.0).collect();
    if live.len() < 16 || live.len() * 10 <= levels.len() * 9 {
        return Ok(false);
    }
    let floor = percentile(&mut live, 0.02);
    let power = x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / x.len() as f64;
    // Not worth a step when nobody hears it.
    if floor <= -85.0 || power_to_db(power as f32, -160.0) > floor + 50.0 {
        return Ok(false);
    }
    let on_the_floor = floor - 1.0..=floor + 1.5;
    let quiet: Vec<usize> = (1..levels.len())
        .filter(|&i| on_the_floor.contains(&levels[i]))
        .collect();
    let after_quiet = quiet
        .iter()
        .filter(|&&i| levels[i - 1] <= floor + 1.5)
        .count();
    if quiet.len() < 4
        || (quiet.len() as f64) < 0.03 * levels.len() as f64
        || (after_quiet as f64) < 0.4 * quiet.len() as f64
    {
        return Ok(false);
    }

    let mut fft = RealFft::new(frame.next_multiple_of(2))?;
    let bin = sr / fft.len() as f64;
    let mut window = vec![0.0; frame];
    symmetric_hann(&mut window);
    let mut spectrum = vec![Complex32::default(); fft.bins()];
    let mut spectra: Vec<Vec<f64>> = Vec::new();
    for &i in quiet.iter().take(400) {
        let cut: Vec<f32> = x[i * frame..(i + 1) * frame]
            .iter()
            .zip(&window)
            .map(|(v, w)| v * w)
            .collect();
        fft.forward(&cut, &mut spectrum);
        let power = spectrum.iter().map(|v| f64::from(v.norm_sqr()) + 1e-24);
        spectra.push(power.collect());
    }
    let parts: Vec<_> = HISS_PARTS
        .iter()
        .filter(|(_, to)| *to <= 0.46 * sr)
        .collect();
    let like_noise = parts
        .iter()
        .filter(|(from, to)| {
            let (from, to) = ((from / bin).ceil() as usize, (to / bin).ceil() as usize);
            is_like_noise(spectra.iter().map(|s| &s[from..to]))
        })
        .count();
    Ok(like_noise > 0 && like_noise >= parts.len().min(3))
}

/// Whether a part of the band sounds like noise in the frames on the floor: its level moves,
/// but little, and its power lies evenly over the bins.
fn is_like_noise<'a>(power: impl Iterator<Item = &'a [f64]>) -> bool {
    let (level, mut uneven): (Vec<f64>, Vec<f64>) = power
        .map(|p| {
            let n = p.len() as f64;
            let mean = 10.0 * (p.iter().sum::<f64>() / n).log10();
            let typical = p.iter().map(|v| 10.0 * v.log10()).sum::<f64>() / n;
            (mean, mean - typical)
        })
        .unzip();
    let n = level.len() as f64;
    let mean = level.iter().sum::<f64>() / n;
    let moves = (level.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / n).sqrt();
    let half = uneven.len() / 2;
    let (_, uneven, _) = uneven.select_nth_unstable_by(half, f64::total_cmp);
    (0.3..=1.4).contains(&moves) && *uneven <= 2.7
}

/// Mains hum found by [`detect_mains`] or [`detect_mains_under_music`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MainsHum {
    /// 50 or 60 Hz.
    pub frequency: f64,
    /// Harmonics present (of the first 8).
    pub harmonics: usize,
}

/// Spectra of the first 30 s of `mono` up to 1 kHz, and the width of a bin in Hz: no spectrum
/// when it is shorter than one frame. `whole`: without the frames that reach over an end,
/// when two frames fit in.
fn low_spectra(
    mono: &[f32],
    sr: f64,
    whole: bool,
    job: &Job<'_>,
) -> Result<(Vec<Vec<f32>>, f64), SpectralError> {
    let mut x = head(mono, sr, 30.0).to_vec();
    // A high rate is thinned, so that a frame lasts as long and a line is as narrow.
    let by = ((sr / 48_000.0).round() as usize).max(1);
    if by > 1 {
        let highs = (BandShape::HighCut, 4000.0);
        x = filtered(&x, sr, &[highs, highs]);
        x = x.into_iter().step_by(by).collect();
    }
    let sr = sr / by as f64;
    let layout = StftLayout::for_resolution(15, 2, EditWindow::BlackmanHarris);
    let bw = layout.bin_hz(1, sr);
    let mut frames = Vec::new();
    if x.len() >= layout.size() {
        let keep = ((1000.0 / bw) as usize + 16).min(layout.bins());
        let len = x.len();
        let visit = |_: usize, b: &[Complex32]| {
            frames.push(b[..keep].iter().map(|v| v.norm()).collect::<Vec<f32>>());
        };
        if whole && len >= 2 * layout.size() {
            analyse_whole_frames(&[x], len, &layout, job, visit)?;
        } else {
            analyse_frames(&[x], len, &layout, job, visit)?;
        }
    }
    Ok((frames, bw))
}

/// Mains hum at 50 or 60 Hz under the music in the first 30 s of `mono`: two or more
/// harmonics of one exact frequency close to 50 or 60 Hz that stand still through the notes.
///
/// Notes give themselves away: G1 lies at 49 Hz, B1 at 61.7 Hz, and a plucked bass rises and
/// falls. Hum far under a bass note is not told from it.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn detect_mains_under_music(
    mono: &[f32],
    sr: f64,
    job: &Job<'_>,
) -> Result<Option<MainsHum>, SpectralError> {
    let (frames, bw) = low_spectra(mono, sr, true, job)?;
    let mut over_time = vec![0.0; frames.len()];
    let typical: Vec<f32> = (0..frames.first().map_or(0, Vec::len))
        .map(|k| {
            for (o, f) in over_time.iter_mut().zip(&frames) {
                *o = f[k];
            }
            percentile(&mut over_time, 0.5)
        })
        .collect();
    let mut best: Option<MainsHum> = None;
    for base in [50.0, 60.0] {
        let mut lines: Vec<f64> = (1..=8)
            .map(f64::from)
            .filter_map(|k| Some(steady_line(&frames, &typical, base * k / bw)? * bw / k))
            .filter(|hz| (hz - base).abs() <= 0.45)
            .collect();
        if lines.is_empty() {
            continue;
        }
        lines.sort_by(f64::total_cmp);
        let hz = 0.5 * (lines[(lines.len() - 1) / 2] + lines[lines.len() / 2]);
        let harmonics = lines.iter().filter(|&&l| (l - hz).abs() <= 0.05).count();
        if harmonics >= 2 && best.is_none_or(|b| harmonics > b.harmonics) {
            best = Some(MainsHum {
                frequency: base,
                harmonics,
            });
        }
    }
    Ok(best)
}

/// Exact place, in bins, of a line near bin `at` that stands over its neighbours all the time
/// and hardly moves in level. `typical`: the median of `frames`, bin by bin.
fn steady_line(frames: &[Vec<f32>], typical: &[f32], at: f64) -> Option<f64> {
    let c = at.round() as usize;
    if c < 12 || c + 12 >= typical.len() {
        return None;
    }
    let db = |v: f32| 20.0 * (v + 1e-9).log10();
    let mut level: Vec<f32> = frames
        .iter()
        .map(|f| db(f[c - 1].max(f[c]).max(f[c + 1])))
        .collect();
    let mut over: Vec<f32> = frames
        .iter()
        .zip(&level)
        .map(|(f, line)| {
            let mut near: Vec<f32> = (4..=12).flat_map(|o| [f[c - o], f[c + o]]).collect();
            line - db(percentile(&mut near, 0.5))
        })
        .collect();
    if percentile(&mut over, 0.2) < 3.0
        || percentile(&mut over, 0.5) < 8.0
        || percentile(&mut level, 0.8) - percentile(&mut level, 0.2) > 8.0
    {
        return None;
    }
    let top = (c - 2..=c + 2).max_by(|&a, &b| typical[a].total_cmp(&typical[b]))?;
    let [left, peak, right] = [top - 1, top, top + 1].map(|k| (f64::from(typical[k]) + 1e-12).ln());
    let bend = left - 2.0 * peak + right;
    (bend < -1e-9).then_some(top as f64 + 0.5 * (left - right) / bend)
}

/// Mains hum at 50 or 60 Hz under speech in the first 30 s of `mono`: a harmonic is present
/// when its line stands 2.5× over the neighbouring bins in 70 % of frames, or stays up through
/// the quiet frames. Two of them are hum, or the first one alone in 90 % of the frames; the
/// base with more harmonics present wins.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn detect_mains(
    mono: &[f32],
    sr: f64,
    job: &Job<'_>,
) -> Result<Option<MainsHum>, SpectralError> {
    let (frames, bw) = low_spectra(mono, sr, false, job)?;
    // The hum, how much of the time its harmonics stand out on average, and the first one.
    let mut best: Option<(MainsHum, f64, f64)> = None;
    for base in [50.0, 60.0] {
        let mut present = 0usize;
        let mut cover_sum = 0.0;
        let mut first = 0.0;
        for k in 1..=8 {
            let f = base * f64::from(k);
            if f >= 1000.0 {
                break;
            }
            let c = (f / bw).round() as usize;
            if c < 12 || c + 12 >= frames.first().map_or(0, Vec::len) {
                continue;
            }
            let (mut peaky, mut counted) = (0usize, 0usize);
            let mut lines = Vec::new();
            let mut medians = Vec::new();
            for fr in &frames {
                let line = fr[c - 1].max(fr[c]).max(fr[c + 1]);
                let mut near: Vec<f32> = (4..=12).flat_map(|o| [fr[c - o], fr[c + o]]).collect();
                let median = percentile(&mut near, 0.5);
                if line <= 1e-9 {
                    continue;
                }
                counted += 1;
                if line > 2.5 * median {
                    peaky += 1;
                }
                lines.push(line);
                medians.push(median);
            }
            let cover = if counted > 0 {
                peaky as f64 / counted as f64
            } else {
                0.0
            };
            let quiet = lines.len() >= 3
                && percentile(&mut lines, 0.2) > 2.5 * percentile(&mut medians, 0.2);
            let stored = if quiet { cover.max(0.7) } else { cover };
            if k == 1 {
                first = stored;
            }
            if cover >= 0.7 || quiet {
                present += 1;
                cover_sum += stored;
            }
        }
        if present == 0 {
            continue;
        }
        let coverage = cover_sum / present as f64;
        let hum = MainsHum {
            frequency: base,
            harmonics: present,
        };
        if best.is_none_or(|(b, c, _)| {
            present > b.harmonics || (present == b.harmonics && coverage > c)
        }) {
            best = Some((hum, coverage, first));
        }
    }
    Ok(best
        .filter(|&(hum, _, first)| hum.harmonics >= 2 || first >= 0.9)
        .map(|b| b.0))
}

/// Enhance: measures the audio and runs the clean-up steps that apply.
#[derive(Debug, Default)]
pub struct EnhanceTool {
    summary: Summary,
}

const ENHANCE_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice("target", "Material", &["Auto detect", "Voice", "Music"], 0),
    ParamSpec::range("amount", "Amount", ParamUnit::Percent, 0.0, 100.0, 70.0).with_step(1.0),
    ParamSpec::toggle("declip", "Clipping", true),
    ParamSpec::toggle("declick", "Clicks & crackle", true),
    ParamSpec::toggle("hum", "Hum & buzz", true),
    ParamSpec::toggle("wind", "Wind & rumble", true),
    ParamSpec::toggle("noise", "Noise & hiss", true),
    ParamSpec::toggle("reverb", "Room echo", true),
    ParamSpec::toggle("restore", "Lost highs", true),
    ParamSpec::toggle("tone", "Tone", false),
    ParamSpec::toggle("level", "Level", true),
];

/// One run over the audio.
struct Run<'a, 'j> {
    audio: &'a mut Planar,
    region: Region<'a>,
    params: &'a Params,
    job: &'a mut Job<'j>,
    /// A voice; else music.
    voice: bool,
    /// The Amount control, 0..=1.
    amount: f64,
    /// The part of the progress the present step has.
    part: (f64, f64),
    /// Where the sound was cut, if its highs are worth filling, in Hz.
    cut: Option<f64>,
    /// Whether the lows under the voice or music were cut for rumble.
    lows_cut: bool,
    /// Whether clipped tops were rebuilt.
    declipped: bool,
    /// Labels of the steps done so far.
    done: Vec<String>,
    /// The loudness reached, when it was changed.
    loudness: Option<String>,
}

impl Run<'_, '_> {
    /// Moves on to the step of `toggle`, whose progress goes up to `until`. Answers whether the
    /// step is wanted.
    fn next(&mut self, toggle: &str, until: f64) -> Result<bool, ModuleError> {
        self.part = (self.part.1, until);
        self.job.report(self.part.0)?;
        Ok(self.params.toggle(toggle))
    }

    /// Runs `edit` with the audio as it was and the audio to change; it answers with its label.
    /// Without one, or after a failure other than cancelling, the audio stays as it was.
    fn attempt(
        &mut self,
        edit: impl FnOnce(&Planar, &mut Planar, &mut Job<'_>) -> Result<Option<String>, ModuleError>,
    ) -> Result<(), ModuleError> {
        let before = self.audio.clone();
        let (from, to) = self.part;
        let audio = &mut *self.audio;
        match self.job.scoped(from, to, |job| edit(&before, audio, job)) {
            Ok(Some(label)) => self.done.push(label),
            Err(ModuleError::Spectral(SpectralError::Cancelled)) => {
                return Err(SpectralError::Cancelled.into());
            }
            Ok(None) | Err(_) => *self.audio = before,
        }
        Ok(())
    }

    /// Runs `tool` with its defaults and `set`.
    fn step(
        &mut self,
        tool: &dyn SpectralModule,
        set: &[(&str, f64)],
        label: String,
    ) -> Result<(), ModuleError> {
        let mut p = Params::defaults(tool.params());
        for &(id, v) in set {
            p.set(tool.params(), id, v);
        }
        let region = self.region;
        self.attempt(|_, audio, job| {
            tool.process(audio, &region, &p, job)?;
            Ok(Some(label))
        })
    }

    /// How strong a step is: 1 at 70 %, the default of the Amount control.
    fn strength(&self) -> f64 {
        0.5 + self.amount * 5.0 / 7.0
    }

    fn offset(&mut self) {
        let mut any = false;
        for x in self.audio.iter_mut() {
            if let Some(offset) = steady_offset(x, self.region.sample_rate) {
                x.iter_mut().for_each(|v| *v -= offset);
                any = true;
            }
        }
        if any {
            self.done.push("DC offset".to_owned());
        }
    }

    fn clipping(&mut self) -> Result<(), ModuleError> {
        /// A limited master may have this many flat tops.
        const USUAL: usize = 8;
        let runs = clipped_runs(self.audio);
        if runs <= USUAL {
            return Ok(());
        }
        let quality = if runs > 400 { 1.0 } else { 2.0 };
        let before = self.done.len();
        self.step(
            &DeclipTool,
            &[("auto", 1.0), ("quality", quality), ("makeup", -3.0)],
            format!("clipping ({runs} runs)"),
        )?;
        self.declipped = self.done.len() > before;
        Ok(())
    }

    fn clicks(&mut self) -> Result<(), ModuleError> {
        let sr = self.region.sample_rate;
        // Places per minute that clean sound may have: lips and plucked strings click as well.
        let usual = if self.voice { 3.0 } else { 20.0 };
        self.attempt(|before, audio, job| {
            let mut o = ClickOptions::for_flavour(ClickFlavour::Click, 1);
            let mut fixed = job.scoped(0.0, 0.5, |job| repair_clicks(audio, sr, &o, job))?;
            let rate = busiest_rate(before, audio, sr);
            if rate <= usual {
                return Ok(None);
            }
            let dense = rate > 300.0;
            if dense {
                audio.clone_from(before);
                o.passes = 2;
                fixed = job.scoped(0.5, 1.0, |job| repair_clicks(audio, sr, &o, job))?;
            }
            let what = if dense { "crackles" } else { "clicks" };
            Ok(Some(format!("{fixed} {what}")))
        })
    }

    fn wind(&mut self) -> Result<(), ModuleError> {
        let wind = find_wind(self.audio, self.region.sample_rate, self.job)?;
        if !wind.any() {
            return Ok(());
        }
        self.step(
            &DewindTool,
            &[
                ("strength", 70.0 * self.strength()),
                ("floor", 24.0 * self.strength()),
            ],
            format!("wind ({:.0}% of the time)", (100.0 * wind.share()).max(1.0)),
        )
    }

    fn hum(&mut self) -> Result<(), ModuleError> {
        let find = if self.voice {
            detect_mains
        } else {
            detect_mains_under_music
        };
        let mono = mono_mix(self.audio);
        let Some(hum) = find(&mono, self.region.sample_rate, self.job)? else {
            return Ok(());
        };
        let harmonics = if hum.harmonics >= 4 { 16.0 } else { 8.0 };
        self.step(
            &DehumTool,
            &[
                ("base", 3.0),
                ("custom", hum.frequency),
                ("harmonics", harmonics),
                ("depth", 30.0 + 30.0 * self.amount),
            ],
            format!("hum {:.1} Hz", hum.frequency),
        )
    }

    /// Steady sound under the lowest note is cut off with everything down there.
    fn rumble(&mut self) -> Result<(), ModuleError> {
        // The lowest note, where the lows are cut, and how loud the steady sound under that note
        // may be against the whole, in dB.
        let (lowest, under, usual) = if self.voice {
            (60.0, 75.0, -19.0)
        } else {
            (28.0, 28.0, -17.0)
        };
        let mono = mono_mix(self.audio);
        if steady_low(&mono, self.region.sample_rate, (5.0, lowest))? <= usual {
            return Ok(());
        }
        self.lows_cut = true;
        self.step(
            &EqTool,
            &[
                ("on3", 0.0),
                ("on1", 1.0),
                ("type1", 0.0),
                ("freq1", under),
                ("q1", 0.85),
            ],
            format!("rumble below {under:.0} Hz"),
        )
    }

    /// Looks for a cut that is worth filling. Later steps take highs away or add some, and
    /// everything before spreads over the cut and hides it.
    fn find_cut(&mut self) -> Result<(), ModuleError> {
        let sr = self.region.sample_rate;
        let Some(cut) = detect_bandwidth_cutoff(self.audio, sr, self.job)? else {
            return Ok(());
        };
        // Speech has little above 6 kHz that is missed. In music there must be enough sound under
        // the cut to tell from it what was above.
        let worth = if self.voice {
            cut < 6000.0
        } else {
            cut < 16_000.0 && level_under(self.audio, sr, cut, self.job)? >= -25.0
        };
        if worth && cut < 0.42 * sr {
            self.cut = Some(cut);
        }
        Ok(())
    }

    fn noise(&mut self) -> Result<(), ModuleError> {
        let Some(over) = voice_over_noise(self.audio, self.region.sample_rate, self.job)? else {
            return Ok(());
        };
        // Nobody hears it that far down.
        if over >= 45.0 {
            return Ok(());
        }
        // The closer the noise, the more of the voice goes with it: 6 dB when it lies 12 dB under
        // the voice, 12 dB from 20 dB on.
        let part = ((f64::from(over) - 12.0) / 8.0).clamp(0.0, 1.0);
        let red = (6.0 + 6.0 * part) * self.strength();
        let sr = self.region.sample_rate;
        let mut p = Params::defaults(VoiceDenoiseTool.params());
        p.set(VoiceDenoiseTool.params(), "reduction", red);
        let (voice, layout) = VoiceDenoiseTool::options(&p, sr);
        // The amount already spares the voice.
        let o = DenoiseOptions {
            keep_quiet: false,
            ..voice
        };
        self.attempt(|_, audio, job| {
            denoise(audio, sr, &layout, None, &o, job)?;
            Ok(Some(format!("noise -{red:.0} dB (SNR {over:.0} dB)")))
        })
    }

    fn hiss(&mut self) -> Result<(), ModuleError> {
        let sr = self.region.sample_rate;
        if !detect_hiss(&mono_mix(self.audio), sr)? {
            return Ok(());
        }
        // Under highs that hardly stand over it, strong de-noising takes them away as well: 4 dB
        // when they stand 2 dB over it, 12 dB from 10 dB on.
        let over = f64::from(highs_over_hiss(self.audio, sr, self.job)?);
        let part = ((over - 2.0) / 8.0).clamp(0.0, 1.0);
        let red = (4.0 + 8.0 * part) * self.strength();
        let o = DenoiseOptions {
            source: NoiseSource::Adaptive,
            rule: GainRule::Wiener,
            reduction_db: red as f32,
            smoothing: 0.55,
            lows_kept_hz: 2000.0,
            ..DenoiseOptions::default()
        };
        self.attempt(|_, audio, job| {
            denoise(audio, sr, &default_stft_for(sr, 1), None, &o, job)?;
            Ok(Some(format!("hiss -{red:.0} dB")))
        })
    }

    fn echo(&mut self) -> Result<(), ModuleError> {
        /// A dry voice without its highs reads up to about 0.7 s.
        const USUAL: f64 = 0.75;
        let sr = self.region.sample_rate;
        let n = planar_len(self.audio).min((60.0 * sr) as usize);
        let probe: Planar = self.audio.iter().map(|c| c[..n].to_vec()).collect();
        let Some(t60) = estimate_reverb_time(&probe, sr, self.job)? else {
            return Ok(());
        };
        if t60 <= USUAL {
            return Ok(());
        }
        self.step(
            &DereverbTool::default(),
            &[
                ("t60", t60.clamp(0.1, 8.0)),
                ("reduction", 40.0 + 50.0 * self.amount),
                ("floor", 10.0 + 14.0 * self.amount),
            ],
            format!("room echo (T60 {t60:.2} s)"),
        )
    }

    fn lost_highs(&mut self) -> Result<(), ModuleError> {
        let Some(cut) = self.cut else {
            return Ok(());
        };
        let top = if self.voice {
            (2.0 * cut).min(16_000.0)
        } else {
            20_000.0
        };
        self.step(
            &SpectralRecoveryTool::default(),
            &[
                ("auto", 0.0),
                ("cutoff", cut.clamp(2000.0, 20_000.0)),
                ("maxFreq", top.min(0.45 * self.region.sample_rate)),
                ("gain", -6.0 + 6.0 * self.amount),
            ],
            format!("lost highs above {:.1} kHz", cut / 1000.0),
        )
    }

    /// The tone of a produced recording. Which tone was meant cannot be read from the sound, so
    /// this step only runs on request.
    fn tone(&mut self) -> Result<(), ModuleError> {
        let mut set: Vec<(&str, f64)> = vec![("on3", 0.0)];
        if !self.lows_cut {
            set.extend([
                ("on1", 1.0),
                ("type1", 0.0),
                ("freq1", if self.voice { 75.0 } else { 25.0 }),
                ("q1", 0.71),
            ]);
        } else if !self.voice {
            return Ok(());
        }
        if !self.voice {
            return self.step(&EqTool, &set, "rumble cut".to_owned());
        }
        set.extend([
            ("on2", 1.0),
            ("type2", 2.0),
            ("freq2", 280.0),
            ("gain2", -2.0 * self.amount),
            ("q2", 0.9),
            ("on3", 1.0),
            ("type3", 2.0),
            ("freq3", 3800.0),
            ("gain3", 2.5 * self.amount),
            ("q3", 0.8),
            ("on4", 1.0),
            ("type4", 3.0),
            ("freq4", 11_000.0),
            ("gain4", 2.0 * self.amount),
            ("q4", 0.71),
        ]);
        self.step(&EqTool, &set, "voice tone".to_owned())?;
        let range = 3.0 + 6.0 * self.amount;
        self.step(&DeessTool, &[("range", range)], "de-ess".to_owned())
    }

    /// Evens out phrases of very different loudness.
    fn even_out(&mut self) -> Result<(), ModuleError> {
        /// How far the loud phrases of plain talk may lie over the quiet ones, dB.
        const USUAL: f32 = 7.0;
        let sr = self.region.sample_rate;
        let Some(talk) = phrases(self.audio, sr) else {
            return Ok(());
        };
        if talk.spread <= USUAL {
            return Ok(());
        }
        let most = (8.0 * self.strength()) as f32;
        let o = LevelerOptions {
            target_db: talk.level,
            max_boost_db: most,
            max_cut_db: most,
            window_ms: 400.0,
            speed_ms: 150.0,
            gate_db: (talk.level - 30.0).max(-60.0),
        };
        self.attempt(|_, audio, _| {
            level(audio, sr, &o);
            Ok(Some("uneven loudness".to_owned()))
        })
    }

    /// Brings the whole to `target` LUFS with one gain, as far as a true peak of -1 dB allows. The
    /// tops that were rebuilt after clipping stand out by more than they did in the recording:
    /// with them it may go 2 dB further, and a limiter holds them. Any other recording keeps its
    /// peaks, because a limiter changes the sound.
    fn loudness(&mut self, target: f32) {
        /// Highest true peak, dB.
        const CEILING: f32 = -1.0;
        let sr = self.region.sample_rate;
        let Some((lufs, true_peak)) = loudness_of(self.audio, sr) else {
            return self.keep_in_range();
        };
        let limited = if self.declipped { 2.0 } else { 0.0 };
        let (want, room) = (target - lufs, CEILING - true_peak + limited);
        let over = sample_peak(self.audio) > 1.0;
        let gain = if want < 0.0 || over {
            want.min(room)
        } else {
            want.min(room.max(0.0))
        };
        if gain.abs() < 0.5 && !over {
            return;
        }
        let by = db_to_gain(gain);
        self.audio.iter_mut().flatten().for_each(|v| *v *= by);
        let mut reached = lufs + gain;
        if true_peak + gain > CEILING + 0.01 {
            true_peak_limit(self.audio, sr, db_to_gain(CEILING), 80.0);
            reached = loudness_of(self.audio, sr).map_or(reached, |l| l.0);
        }
        self.loudness = Some(if (reached - target).abs() < 0.2 {
            format!("{target:.0} LUFS")
        } else {
            format!("{reached:.1} LUFS")
        });
    }

    /// Lowers the whole when it goes over full scale.
    fn keep_in_range(&mut self) {
        let peak = sample_peak(self.audio);
        if peak > 1.0 {
            let by = 0.98 / peak;
            self.audio.iter_mut().flatten().for_each(|v| *v *= by);
        }
    }

    fn all_steps(&mut self) -> Result<(), ModuleError> {
        self.offset();
        if self.next("declip", 0.08)? {
            self.clipping()?;
        }
        if self.next("declick", 0.16)? {
            self.clicks()?;
        }
        if self.next("wind", 0.24)? && self.voice {
            self.wind()?;
        }
        // After wind, which hides the lines of the hum.
        if self.next("hum", 0.30)? {
            self.hum()?;
        }
        if self.next("wind", 0.34)? {
            self.rumble()?;
        }
        if self.next("restore", 0.36)? {
            self.find_cut()?;
        }
        if self.next("noise", 0.58)? {
            if self.voice {
                self.noise()?;
            } else {
                self.hiss()?;
            }
        }
        if self.next("reverb", 0.70)? && self.voice {
            self.echo()?;
        }
        if self.next("restore", 0.80)? {
            self.lost_highs()?;
        }
        if self.next("tone", 0.90)? {
            self.tone()?;
        }
        if self.next("level", 1.0)? {
            if self.voice {
                self.even_out()?;
            }
            self.loudness(if self.voice { -16.0 } else { -14.0 });
        } else {
            self.keep_in_range();
        }
        self.job.report(1.0)?;
        Ok(())
    }
}

impl EnhanceTool {
    fn enhance(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let sample_rate = region.sample_rate;
        if (planar_len(audio) as f64) < 0.1 * sample_rate {
            return Err(ModuleError::Refused("select at least 0.1 s of audio"));
        }
        let material = match params.choice("target") {
            1 => Material::Voice,
            2 => Material::Music,
            _ if detect_speech(&mono_mix(audio), sample_rate) => Material::Voice,
            _ => Material::Music,
        };
        let mut run = Run {
            audio,
            region: Region {
                sample_rate,
                start: region.start,
                selection: &Selection::default(),
            },
            params,
            job,
            voice: material == Material::Voice,
            amount: params.get("amount") / 100.0,
            part: (0.0, 0.0),
            cut: None,
            lows_cut: false,
            declipped: false,
            done: Vec::new(),
            loudness: None,
        };
        run.all_steps()?;

        let what = match material {
            Material::Voice => "Voice",
            Material::Music => "Music",
        };
        let found = if params.choice("target") == 0 {
            " detected"
        } else {
            ""
        };
        let done = match (run.done.is_empty(), run.loudness) {
            (true, None) => "Already clean: nothing to fix".to_owned(),
            (true, Some(level)) => format!("Already clean: only the level was set ({level})"),
            (false, level) => {
                run.done.extend(level);
                format!("Fixed: {}", run.done.join(", "))
            }
        };
        self.summary.set(format!("{what}{found}. {done}."));
        Ok(())
    }
}

impl SpectralModule for EnhanceTool {
    fn id(&self) -> &'static str {
        "enhance"
    }
    fn name(&self) -> &'static str {
        "Enhance"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        ENHANCE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        1.0
    }
    fn result_summary(&self) -> Option<String> {
        self.summary.get()
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        self.summary.clear();
        self.enhance(audio, region, params, job)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::utility::tests::{SR, run};

    /// Syllable-like bursts of a voiced tone with a gliding pitch and pauses, plus noise and
    /// 50 Hz hum.
    fn noisy_talk(seconds: f64) -> Vec<f32> {
        let mut r = XorShift32::new(11);
        let mut turn = 0.0;
        (0..(seconds * SR) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                turn += 180.0 * (1.0 + 0.15 * (core::f64::consts::TAU * 0.7 * t).sin()) / SR;
                let syl = (t * 4.0) % 1.0;
                let phrase = (t % 2.0) < 1.4;
                let env = if phrase && syl < 0.6 {
                    (core::f64::consts::PI * syl / 0.6).sin().powi(2)
                } else {
                    0.0
                };
                let voiced: f64 = (1..8)
                    .map(f64::from)
                    .map(|h| 0.2 / h * (core::f64::consts::TAU * h * turn).sin())
                    .sum();
                let hum = 0.01 * (core::f64::consts::TAU * 50.0 * t).sin()
                    + 0.005 * (core::f64::consts::TAU * 100.0 * t).sin()
                    + 0.004 * (core::f64::consts::TAU * 150.0 * t).sin();
                (env * voiced + hum) as f32 + 0.004 * r.next_bipolar()
            })
            .collect()
    }

    #[test]
    fn talk_is_speech_and_a_steady_chord_is_not() {
        assert!(detect_speech(&noisy_talk(6.0), SR));
        let chord: Vec<f32> = (0..(6.0 * SR) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                (0.2 * (core::f64::consts::TAU * 220.0 * t).sin()
                    + 0.2 * (core::f64::consts::TAU * 277.0 * t).sin()) as f32
            })
            .collect();
        assert!(!detect_speech(&chord, SR));
    }

    #[test]
    fn mains_hum_is_found_at_50_hz() {
        let hum = detect_mains(&noisy_talk(8.0), SR, &Job::new())
            .unwrap()
            .unwrap();
        assert_eq!(hum.frequency, 50.0);
        assert!(hum.harmonics >= 2, "{hum:?}");
    }

    /// The sum of `(Hz, level)` tones at `t` seconds.
    fn tones(of: &[(f64, f64)], t: f64) -> f64 {
        let tone = |&(hz, level): &(f64, f64)| level * (core::f64::consts::TAU * hz * t).sin();
        of.iter().map(tone).sum()
    }

    /// `seconds` of the sound `at` a time.
    fn sound(seconds: f64, sr: f64, mut at: impl FnMut(f64) -> f64) -> Vec<f32> {
        (0..(seconds * sr) as usize)
            .map(|i| at(i as f64 / sr) as f32)
            .collect()
    }

    /// Bass and chord plucked twice a second with a drum, and a hat four times a second that
    /// dies away at `hat_falls`; the bass plays at `bass` Hz.
    fn plucked_loop(bass: f64, hat_falls: f64) -> Vec<f32> {
        let mut r = XorShift32::new(3);
        let chord = [(220.0, 0.1), (277.2, 0.08), (329.6, 0.06)];
        sound(8.0, SR, |t| {
            let at = t % 0.5;
            let notes = tones(&[(bass, 0.25), (2.0 * bass, 0.12)], t) + tones(&chord, t);
            let turn = 50.0 * at + 6.0 * (1.0 - (-30.0 * at).exp());
            let drum = 0.3 * (-12.0 * at).exp() * (core::f64::consts::TAU * turn).sin();
            let hat = 0.05 * (-hat_falls * (t % 0.25)).exp() * f64::from(r.next_bipolar());
            (-3.0 * at).exp() * notes + drum + hat
        })
    }

    fn with_hiss(mut x: Vec<f32>) -> Vec<f32> {
        let mut r = XorShift32::new(9);
        x.iter_mut().for_each(|v| *v += 0.003 * r.next_bipolar());
        x
    }

    #[test]
    fn hiss_is_found_under_music_and_hats_or_pads_are_not_hiss() {
        let hiss = |x: &[f32]| detect_hiss(x, SR).unwrap();
        let clean = plucked_loop(49.0, 60.0);
        assert!(!hiss(&clean), "short hats");
        assert!(hiss(&with_hiss(clean)), "hiss");
        assert!(!hiss(&plucked_loop(49.0, 12.0)), "hats that ring on");
        let pad = sound(4.0, SR, |t| {
            let turn = core::f64::consts::TAU * 110.0 * t;
            let partials = (45..100).map(f64::from).map(|k| (k * turn + k * k).sin());
            0.015 * partials.sum::<f64>()
        });
        assert!(!hiss(&pad), "a bright held pad");
        assert!(!hiss(&vec![0.0; 96_000]), "silence");
        assert!(!hiss(&[]), "nothing");
    }

    #[test]
    fn hum_under_music_is_told_from_bass_notes() {
        let find = |x: &[f32], sr| detect_mains_under_music(x, sr, &Job::new()).unwrap();
        let chord = [(220.0, 0.25), (277.2, 0.2), (329.6, 0.15)];
        let chords = |t: f64| (-3.0 * (t % 0.5)).exp() * tones(&chord, t);
        for (frequency, sr) in [(50.0, SR), (60.0, SR), (50.0, 2.0 * SR)] {
            let lines = [(1.0, 0.01), (2.0, 0.005), (3.0, 0.004)].map(|(k, l)| (k * frequency, l));
            let hum = find(&sound(8.0, sr, |t| chords(t) + tones(&lines, t)), sr).unwrap();
            assert_eq!((hum.frequency, hum.harmonics), (frequency, 3), "at {sr} Hz");
        }
        assert_eq!(find(&sound(8.0, SR, chords), SR), None, "chords");
        // G1 and B1 lie next to the mains, and a drone a little over it stands as still as hum.
        for bass in [49.0, 61.7] {
            assert_eq!(
                find(&plucked_loop(bass, 60.0), SR),
                None,
                "bass at {bass} Hz"
            );
        }
        let drone = sound(8.0, SR, |t| tones(&[(51.9, 0.2), (103.8, 0.1)], t));
        assert_eq!(find(&drone, SR), None, "a drone");
    }

    #[test]
    fn enhance_takes_hiss_from_music_and_leaves_clean_music_its_highs() {
        let tool = EnhanceTool::default();
        let clean = plucked_loop(49.0, 60.0);
        for (x, hiss) in [(with_hiss(clean.clone()), true), (clean, false)] {
            run(&tool, &mut vec![x], &[("target", 2.0)]).unwrap();
            let s = tool.result_summary().unwrap();
            assert_eq!(s.contains("hiss -12 dB"), hiss, "{s}");
            assert!(!s.contains("hum"), "{s}");
        }
    }

    #[test]
    fn enhance_cleans_noisy_talk_and_says_what_it_did() {
        let x = noisy_talk(8.0);
        let mut a = vec![x.clone(), x];
        let tool = EnhanceTool::default();
        run(&tool, &mut a, &[]).unwrap();
        let s = tool.result_summary().unwrap();
        assert!(s.starts_with("Voice detected. Fixed: "), "{s}");
        assert!(s.contains("hum 50.0 Hz"), "{s}");
        assert!(s.contains("-16 LUFS"), "{s}");
        let (lufs, _) = loudness_of(&a, SR).unwrap();
        assert!((lufs + 16.0).abs() < 0.6, "{lufs}");
        let mut short = vec![vec![0.1; 100]];
        assert!(run(&tool, &mut short, &[]).is_err());
    }

    /// Clicks at about the level of the music are found and repaired (the probe used to need
    /// them far above it); a plucked note's onset is left alone.
    #[test]
    fn enhance_repairs_clicks_near_the_music_level() {
        let n = (6.0 * SR) as usize;
        // Clicks between the plucks (0.1 s after each quarter second; a pluck every 0.75 s).
        let click_at: Vec<usize> = (1..23).map(|k| k * n / 24 + (0.1 * SR) as usize).collect();
        let music: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                // A chord at about 0.35 RMS with a new pluck every 0.75 s.
                let pluck = (-(t % 0.75) * 3.0).exp();
                (pluck
                    * (0.3 * (core::f64::consts::TAU * 220.0 * t).sin()
                        + 0.25 * (core::f64::consts::TAU * 277.2 * t).sin()
                        + 0.2 * (core::f64::consts::TAU * 329.6 * t).sin())) as f32
            })
            .collect();
        let mut x = music.clone();
        for &c in &click_at {
            x[c] += 0.4;
            x[c + 1] -= 0.3;
        }
        let only_clicks: Vec<(&str, f64)> = [
            "declip", "hum", "wind", "noise", "reverb", "restore", "tone", "level",
        ]
        .iter()
        .map(|&k| (k, 0.0))
        .chain([("declick", 1.0), ("target", 2.0)])
        .collect();
        let mut a = vec![x.clone()];
        let tool = EnhanceTool::default();
        run(&tool, &mut a, &only_clicks).unwrap();
        let s = tool.result_summary().unwrap();
        assert!(s.contains("clicks"), "{s}");
        // Each click is gone: the repaired samples are close to the music again.
        for &c in &click_at {
            let err = (a[0][c] - music[c])
                .abs()
                .max((a[0][c + 1] - music[c + 1]).abs());
            assert!(err < 0.1, "click at {c}: {err}");
        }
        // The plucks keep their attack.
        let pluck = (0.75 * SR) as usize;
        let peak = |y: &[f32]| {
            y[pluck..pluck + 480]
                .iter()
                .fold(0.0f32, |m, v| m.max(v.abs()))
        };
        assert!(
            peak(&a[0]) > 0.9 * peak(&music),
            "{} vs {}",
            peak(&a[0]),
            peak(&music)
        );
    }

    #[test]
    fn with_every_step_off_enhance_only_removes_an_offset() {
        let off = [
            "declip", "declick", "hum", "wind", "noise", "reverb", "restore", "tone", "level",
        ]
        .map(|k| (k, 0.0));
        let tool = EnhanceTool::default();
        let mut a = vec![vec![0.3f32; 48_000]];
        run(&tool, &mut a, &off).unwrap();
        assert!(a[0].iter().all(|v| v.abs() < 1e-6));
        let s = tool.result_summary().unwrap();
        assert_eq!(s, "Music detected. Fixed: DC offset.");
        // A voice pushes further to one side: its mean is no offset.
        let talk: Vec<f32> = noisy_talk(4.0).iter().map(|v| v + v * v).collect();
        let mut a = vec![talk.clone()];
        run(&tool, &mut a, &off).unwrap();
        assert_eq!(a[0], talk);
        let s = tool.result_summary().unwrap();
        assert_eq!(s, "Voice detected. Already clean: nothing to fix.");
    }

    /// How many dB further than its highest peak allows Enhance turns `x` up.
    fn over_the_peaks(x: &[f32]) -> f32 {
        let enhanced = |level: f64| {
            let mut a = vec![x.to_vec()];
            run(&EnhanceTool::default(), &mut a, &[("level", level)]).unwrap();
            a
        };
        let (repaired, whole) = (enhanced(0.0), enhanced(1.0));
        let (_, peak) = loudness_of(&whole, SR).unwrap();
        assert!(peak < -0.9, "{peak}");
        let (_, peak) = loudness_of(&repaired, SR).unwrap();
        let most = repaired[0]
            .iter()
            .zip(&whole[0])
            .filter(|(r, _)| r.abs() > 0.01)
            .fold(0.0f32, |most, (r, w)| most.max(w / r));
        20.0 * most.log10() - (-1.0 - peak)
    }

    #[test]
    fn only_rebuilt_tops_are_limited() {
        let clean = plucked_loop(49.0, 60.0);
        let with_offset: Vec<f32> = clean.iter().map(|v| v + 0.02).collect();
        for x in [&clean, &with_offset] {
            let over = over_the_peaks(x);
            assert!(over.abs() < 0.05, "{over}");
        }
        let top = 0.5 * sample_peak(std::slice::from_ref(&clean));
        let clipped: Vec<f32> = clean.iter().map(|v| v.clamp(-top, top)).collect();
        let over = over_the_peaks(&clipped);
        assert!((1.0..2.05).contains(&over), "{over}");
    }

    #[test]
    fn clean_music_only_gets_its_level() {
        let tool = EnhanceTool::default();
        let clean = plucked_loop(49.0, 60.0);
        let mut a = vec![clean.clone()];
        run(&tool, &mut a, &[]).unwrap();
        let gain = a[0][5000] / clean[5000];
        for (y, x) in a[0].iter().zip(&clean) {
            assert!((y - gain * x).abs() < 1e-5, "{y} {x}");
        }
        let s = tool.result_summary().unwrap();
        let level = s.strip_prefix("Music detected. Already clean: only the level was set (");
        assert!(level.is_some_and(|l| l.ends_with(" LUFS).")), "{s}");
        assert!(crate::spectral_edit::utility::true_peak(&a) <= 0.892);
        // Once more: it is as loud as it can get.
        run(&tool, &mut a, &[]).unwrap();
        let s = tool.result_summary().unwrap();
        assert_eq!(s, "Music detected. Already clean: nothing to fix.");
    }
}
