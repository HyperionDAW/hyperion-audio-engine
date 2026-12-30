//! Repair assistant: looks over a whole file and lists what could be fixed (clipping, DC
//! offset, hum, background noise, clicks or crackle, limited bandwidth, room reverb, stereo
//! problems, loudness), each with the tool that fixes it and suggested settings.
//!
//! A suggestion names its tool by id. The registry of a caller need not hold every tool, so check
//! it before offering "apply".

use std::sync::Arc;

use super::document::{DocumentSnapshot, Planar, planar_len};
use super::hum::detect_hum;
use super::lpc::{ClickFlavour, ClickOptions, repair_clicks};
use super::module::{ModuleError, ModuleRegistry, Params};
use super::noise::{analyse_frames, analyse_whole_frames};
use super::ops::default_stft_for;
use super::render::{RenderResult, render};
use super::room::estimate_reverb_time;
use super::selection::Selection;
use super::stft::{EditWindow, OfflineStft, StftLayout};
use super::{Job, SpectralError, gain_to_db, power_to_db};
use crate::spectral::Complex32;

/// How much a finding matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Worth knowing.
    Info,
    /// Worth fixing.
    Suggestion,
    /// Clearly audible.
    Problem,
}

/// One thing the assistant found.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    /// How much it matters.
    pub severity: Severity,
    /// Short title ("Clipping").
    pub title: &'static str,
    /// One sentence with the measured values.
    pub detail: String,
    /// Id of the tool that fixes it.
    pub module_id: &'static str,
    /// Parameter values to start the tool with.
    pub suggested: Vec<(&'static str, f64)>,
    /// Whether [`fix_all`] runs it: set on every finding it can fix but the loudness; the user
    /// may change it.
    pub fix: bool,
}

/// The tools [`fix_all`] runs, in this order, with a rough share of the time each takes:
/// damage in the waveform first (the later tools measure levels and spectra), then what lies
/// under the programme, then what is missing, then the channels, and the level last. A tool
/// that is not here (the channel layout changes the channel count) is left to the user.
const FIX_ORDER: [(&str, f64); 11] = [
    ("declip", 1.0),
    ("channel-ops", 0.1),
    ("declick", 1.0),
    ("decrackle", 1.0),
    ("dehum", 1.0),
    ("voice-denoise", 1.0),
    ("dereverb", 1.0),
    ("spectral-recovery", 1.0),
    ("azimuth", 0.5),
    ("phase", 0.2),
    ("loudness", 0.5),
];

impl Finding {
    /// Whether [`fix_all`] can fix it: worth fixing, by a tool that works on its suggested
    /// settings alone and keeps the length, the sample rate and the channels.
    pub fn can_fix(&self) -> bool {
        self.severity != Severity::Info && FIX_ORDER.iter().any(|(id, _)| *id == self.module_id)
    }
}

/// What [`fix_all`] did.
#[derive(Debug, Clone)]
pub struct FixedAll {
    /// Every fix as one edit of the whole file (`None`: nothing changed).
    pub edit: Option<RenderResult>,
    /// Titles of the findings that were fixed, in the order they ran.
    pub applied: Vec<&'static str>,
    /// Titles of the findings whose tool could not run or changed nothing, and why.
    pub skipped: Vec<(&'static str, String)>,
}

/// The chosen findings [`fix_all`] can fix, in the order it runs them, with their share of the
/// time.
fn fix_plan(findings: &[Finding]) -> Vec<(&Finding, f64)> {
    FIX_ORDER
        .iter()
        .filter_map(|(id, share)| {
            findings
                .iter()
                .find(|f| f.fix && f.can_fix() && f.module_id == *id)
                .map(|f| (f, *share))
        })
        .collect()
}

/// Why one fix gave no audio.
enum NotFixed {
    /// The whole job ends (cancelled).
    Stop(ModuleError),
    /// Only this finding is left as it is.
    Skipped(String),
}

/// Runs the tool of `finding` over all of `snapshot` with its defaults and suggested values.
fn fix_one(
    snapshot: &DocumentSnapshot,
    finding: &Finding,
    registry: &ModuleRegistry,
    job: &mut Job<'_>,
) -> Result<Planar, NotFixed> {
    let skip = |why: &str| Err(NotFixed::Skipped(why.to_owned()));
    let Some(module) = registry.get(finding.module_id) else {
        return skip("the tool is not available");
    };
    let mut params = Params::defaults(module.params());
    for (id, value) in &finding.suggested {
        params.set(module.params(), id, *value);
    }
    if module.needs_learning(&params) {
        return skip("the tool has to learn first");
    }
    let whole = Selection::default();
    let result = match render(snapshot, &whole, module.as_ref(), &params, job) {
        Ok(r) => r,
        Err(e @ ModuleError::Spectral(SpectralError::Cancelled)) => {
            return Err(NotFixed::Stop(e));
        }
        Err(e) => return Err(NotFixed::Skipped(e.to_string())),
    };
    let len = snapshot.len();
    let same_shape = result.new_sample_rate <= 0.0
        && result.audio.len() == snapshot.channels()
        && result.audio.iter().all(|c| c.len() == len)
        && (result.start, result.replaced) == (0, len);
    if !same_shape {
        return skip("the tool changes the length, the sample rate or the channels");
    }
    if result.audio == *snapshot.audio {
        return skip("nothing to change");
    }
    Ok(result.audio)
}

/// Fixes every chosen finding ([`Finding::fix`]) that needs no decision, one tool after the
/// other on a working copy of `snapshot`, and returns them as one edit. `on_step` hears each
/// step as it starts: its number from 1, how many there are, and the finding's title. A tool
/// that refuses the file is skipped with its reason; the rest still runs.
///
/// Pass a registry of its own ([`ModuleRegistry::with_builtin`]) to keep what the user's tools
/// have learned out of the fixes.
///
/// # Errors
/// Cancellation (nothing is applied then) and [`ModuleError::EmptyAudio`].
pub fn fix_all(
    snapshot: &DocumentSnapshot,
    findings: &[Finding],
    registry: &ModuleRegistry,
    on_step: &mut dyn FnMut(usize, usize, &'static str),
    job: &mut Job<'_>,
) -> Result<FixedAll, ModuleError> {
    if planar_len(&snapshot.audio) == 0 {
        return Err(ModuleError::EmptyAudio);
    }
    let plan = fix_plan(findings);
    let total = plan.iter().map(|(_, share)| share).sum::<f64>().max(1e-9);
    let mut work = Arc::clone(&snapshot.audio);
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    let mut done = 0.0;
    for (k, (finding, share)) in plan.iter().enumerate() {
        job.check().map_err(ModuleError::Spectral)?;
        on_step(k + 1, plan.len(), finding.title);
        let step = DocumentSnapshot {
            audio: Arc::clone(&work),
            sample_rate: snapshot.sample_rate,
            revision: snapshot.revision,
        };
        let (from, to) = (done / total, (done + share) / total);
        done += share;
        match job.scoped(from, to, |job| fix_one(&step, finding, registry, job)) {
            Ok(audio) => {
                work = Arc::new(audio);
                applied.push(finding.title);
            }
            Err(NotFixed::Skipped(why)) => skipped.push((finding.title, why)),
            Err(NotFixed::Stop(e)) => return Err(e),
        }
    }
    job.report(1.0).map_err(ModuleError::Spectral)?;
    let edit = (!applied.is_empty()).then(|| RenderResult {
        label: format!(
            "Repair Assistant ({} {})",
            applied.len(),
            if applied.len() == 1 { "fix" } else { "fixes" }
        ),
        start: 0,
        replaced: snapshot.len(),
        audio: Arc::unwrap_or_clone(work),
        new_sample_rate: 0.0,
        revision: snapshot.revision,
    });
    Ok(FixedAll {
        edit,
        applied,
        skipped,
    })
}

/// Seconds of audio the slower checks (clicks, reverb) look at.
const SCAN_SECONDS: f64 = 60.0;

/// Correlation at which both channels carry the same source, so a delay or an inversion between
/// them is a fault.
const SAME_SOURCE: f32 = 0.4;

/// Broadband level a quiet passage must reach before it counts as noisy, dB.
const NOISE_FLOOR_DB: f32 = -62.0;

/// Drop in power from three quarters of a low-pass's frequency to just above it (14 dB). The
/// skirt of an attack loses about 7 dB there.
const CUT_DROP: f64 = 25.0;

/// Power between the partials of a falling sound, as a share of its mean, from which it counts
/// as a room's tail (-25 dB).
const DIFFUSE_SHARE: f64 = 3.0e-3;

/// Clicks per channel the dry run must find before the assistant reports a click rate.
const MIN_CLICKS: f64 = 4.0;

/// Largest step between two samples of a clipped run, as a share of the peak.
const FLAT: f32 = 1.0e-5;

/// The click dry run never looks for residual spikes smaller than this share of the block's
/// RMS. Without it a clean tone, which the predictor follows almost exactly, has a residual
/// scale near rounding noise and every fade corner reads as a click.
pub(crate) const CLICK_RELATIVE_FLOOR: f32 = 0.02;

/// How far a click must stand above the residual around it (see
/// [`ClickOptions::local_contrast`]). A full-scale click of one millisecond stands about 6.3
/// times above its 40 ms neighbourhood, a single-sample one about 44 times; the loudest sample
/// of a noise hit that dies away over 10 ms stands at most about 4.9 times above.
pub(crate) const CLICK_LOCAL_CONTRAST: f32 = 5.5;

/// Fundamentals the hum check accepts: 50 and 60 Hz mains, ±4 %. Anything else with a
/// harmonic comb is more likely the notes of the music than hum.
const MAINS_HZ: [(f64, f64); 2] = [(48.0, 52.0), (57.6, 62.4)];

/// Checks `snapshot` and returns the findings, most severe first (detection order within a
/// severity). Empty for an empty file.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn repair_assistant(
    snapshot: &DocumentSnapshot,
    job: &mut Job<'_>,
) -> Result<Vec<Finding>, SpectralError> {
    let mut out = Vec::new();
    if snapshot.is_empty() {
        return Ok(out);
    }
    let audio = &*snapshot.audio;
    let sr = snapshot.sample_rate;
    let channels = audio.len();
    let n = snapshot.len();
    let head = ((SCAN_SECONDS * sr) as usize).min(n);

    // Clipping: runs of three or more samples held flat at the peak. Flat matters: a clean
    // low tone also spends a few samples within 0.1 % of its peak, but they still move.
    let peak = audio.iter().flatten().fold(0.0f32, |m, v| m.max(v.abs()));
    if peak > 0.05 {
        let mut runs = 0usize;
        for c in audio {
            let mut run = 0;
            let mut held = 0.0f32;
            for v in c {
                let at_peak = v.abs() >= 0.999 * peak;
                run = if at_peak && run > 0 && (*v - held).abs() <= FLAT * peak {
                    run + 1
                } else if at_peak {
                    1
                } else {
                    0
                };
                held = *v;
                if run == 3 {
                    runs += 1;
                }
            }
        }
        if runs > 0 {
            out.push(Finding {
                severity: if runs > 20 {
                    Severity::Problem
                } else {
                    Severity::Suggestion
                },
                title: "Clipping",
                detail: format!(
                    "Clipped runs found at {:.1} dBFS: {runs}.",
                    gain_to_db(peak, -160.0)
                ),
                module_id: "declip",
                suggested: vec![
                    ("auto", 1.0),
                    ("quality", if runs > 200 { 1.0 } else { 2.0 }),
                ],
                fix: false,
            });
        }
    }
    job.report(0.1)?;

    // DC offset.
    let dc = audio
        .iter()
        .map(|c| (c.iter().map(|v| f64::from(*v)).sum::<f64>() / c.len().max(1) as f64).abs())
        .fold(0.0f64, f64::max);
    if dc > 0.002 {
        out.push(Finding {
            severity: Severity::Suggestion,
            title: "DC offset",
            detail: format!("Average offset {:.2}% of full scale.", dc * 100.0),
            module_id: "channel-ops",
            suggested: vec![("op", 0.0)],
            fix: false,
        });
    }

    // Hum.
    let (hum_hz, confidence) = detect_hum(audio, sr, job)?;
    if confidence > 0.3
        && MAINS_HZ
            .iter()
            .any(|(lo, hi)| (*lo..=*hi).contains(&hum_hz))
    {
        let strong = confidence > 0.6;
        out.push(Finding {
            severity: if strong {
                Severity::Problem
            } else {
                Severity::Suggestion
            },
            title: "Hum / buzz",
            detail: format!("Mains hum at {hum_hz:.2} Hz."),
            module_id: "dehum",
            suggested: vec![
                ("base", 3.0),
                ("custom", hum_hz),
                ("harmonics", if strong { 16.0 } else { 8.0 }),
            ],
            fix: false,
        });
    }
    job.report(0.35)?;

    // Clicks and crackle: a dry run of the click repair over the opening minute.
    let mut copy: Vec<Vec<f32>> = audio.iter().map(|c| c[..head].to_vec()).collect();
    let mut o = ClickOptions::for_flavour(ClickFlavour::Click, 1);
    o.sensitivity = 4.0;
    o.max_length_ms = 2.0;
    o.relative_floor = CLICK_RELATIVE_FLOOR;
    o.local_contrast = CLICK_LOCAL_CONTRAST;
    let clicks = repair_clicks(&mut copy, sr, &o, &mut Job::new())?;
    let minutes = head as f64 / sr / 60.0;
    let per_channel = clicks as f64 / channels as f64;
    let rate = per_channel / minutes.max(1e-9);
    // A rate built on one or two detections (a short file, a sharp consonant) says nothing.
    if per_channel < MIN_CLICKS {
    } else if rate > 300.0 {
        out.push(Finding {
            severity: Severity::Problem,
            title: "Crackle",
            detail: format!("About {rate:.0} small clicks per minute."),
            module_id: "decrackle",
            suggested: Vec::new(),
            fix: false,
        });
    } else if rate > 3.0 {
        out.push(Finding {
            severity: if rate > 30.0 {
                Severity::Problem
            } else {
                Severity::Suggestion
            },
            title: "Clicks",
            detail: format!("About {rate:.0} clicks per minute."),
            module_id: "declick",
            suggested: Vec::new(),
            fix: false,
        });
    }
    job.report(0.55)?;

    // Background noise: quiet frames that are not quiet enough.
    let frame = ((0.05 * sr) as usize).max(1);
    let mut levels: Vec<f32> = (0..n / frame)
        .map(|f| {
            let mut sum = 0.0f64;
            for c in audio {
                sum += c[f * frame..(f + 1) * frame]
                    .iter()
                    .map(|v| f64::from(v * v))
                    .sum::<f64>();
            }
            power_to_db((sum / (frame * channels) as f64) as f32, -160.0)
        })
        .collect();
    if levels.len() > 10 {
        levels.sort_by(f32::total_cmp);
        let floor = levels[levels.len() / 10];
        let loud = levels[levels.len() * 9 / 10];
        // A floor within 6 dB of the loud frames is the programme itself (a held tone, a dense
        // mix), not noise between phrases.
        let spread = loud - floor;
        // Noise holds its level; the quiet frames of fades and decays keep falling. Frames of
        // digital silence (below -100 dB) are left out of that check.
        let audible: Vec<f32> = levels.iter().copied().filter(|l| *l > -100.0).collect();
        let steady = audible
            .get(audible.len() / 40)
            .is_some_and(|lowest| floor - lowest < 6.0);
        let suspect =
            floor > NOISE_FLOOR_DB && (6.0..45.0).contains(&spread) && loud > -50.0 && steady;
        // What lies there may still be an offset, hum, crackle or the tail of a chord: only
        // what fills the spectrum counts as noise.
        let hiss = if suspect {
            steady_noise(audio, &copy, sr, job)?
        } else {
            None
        };
        if let Some(floor) = hiss
            && floor > NOISE_FLOOR_DB
        {
            out.push(Finding {
                severity: if floor > -45.0 {
                    Severity::Problem
                } else {
                    Severity::Suggestion
                },
                title: "Background noise",
                detail: format!(
                    "Noise floor about {floor:.0} dB, {:.0} dB below the programme.",
                    loud - floor
                ),
                module_id: "voice-denoise",
                suggested: vec![(
                    "reduction",
                    f64::from((30.0 - 0.4 * (loud - floor)).clamp(6.0, 24.0)),
                )],
                fix: false,
            });
        }
    }
    drop(copy);
    job.report(0.7)?;

    // Limited bandwidth.
    if let Some(cutoff) = bandwidth_cutoff(audio, sr, head, job)?
        && cutoff < 0.42 * sr
        && cutoff < 17_000.0
    {
        out.push(Finding {
            severity: Severity::Suggestion,
            title: "Limited bandwidth",
            detail: format!(
                "Nothing above about {:.1} kHz (lossy codec, phone or old recording).",
                cutoff / 1000.0
            ),
            module_id: "spectral-recovery",
            suggested: Vec::new(),
            fix: false,
        });
    }

    // Room reverb.
    let opening: Vec<Vec<f32>> = audio.iter().map(|c| c[..head].to_vec()).collect();
    if let Some(t60) = estimate_reverb_time(&opening, sr, job)?
        && t60 > 0.7
        && falls_diffusely(&opening, sr, job)?
    {
        out.push(Finding {
            severity: if t60 > 1.4 {
                Severity::Problem
            } else {
                Severity::Suggestion
            },
            title: "Room reverb",
            detail: format!("Reverb time about {t60:.2} s."),
            module_id: "dereverb",
            suggested: vec![("t60", t60)],
            fix: false,
        });
    }
    job.report(0.85)?;

    // Stereo.
    if channels >= 2 {
        let (l, r) = (&audio[0][..head], &audio[1][..head]);
        if l.iter().zip(r).all(|(a, b)| (a - b).abs() <= 1e-5) {
            out.push(Finding {
                severity: Severity::Info,
                title: "Dual mono",
                detail: "Both channels are the same.".to_owned(),
                module_id: "channel-layout",
                suggested: vec![("to", 0.0)],
                fix: false,
            });
        } else if let Some((lag, corr)) = channel_delay(l, r, sr, 2.0) {
            // Two channels with little in common (a wide mix) have no delay to put right: the
            // best match among unrelated sounds sits anywhere. The tool has the last word.
            let shared = |(delay, _): (f64, bool)| delay.abs() > 0.6;
            if lag.abs() > 0.6
                && corr.abs() >= SAME_SOURCE
                && super::utility::channel_delay(audio, sr, 5.0).is_some_and(shared)
            {
                out.push(Finding {
                    severity: Severity::Suggestion,
                    title: "Channel misalignment",
                    detail: format!("The channels are {lag:.1} samples apart."),
                    module_id: "azimuth",
                    suggested: Vec::new(),
                    fix: false,
                });
            } else if lag.abs() <= 0.6 && corr < -0.2 {
                out.push(Finding {
                    // Below that the sides may be out of phase on purpose (a widener).
                    severity: if corr <= -SAME_SOURCE {
                        Severity::Suggestion
                    } else {
                        Severity::Info
                    },
                    title: "Out-of-phase stereo",
                    detail: format!(
                        "Channel correlation {corr:.2}: channel 2 looks inverted, so a mono mix \
                         loses the middle."
                    ),
                    module_id: "phase",
                    suggested: vec![("auto", 0.0), ("angle", 0.0), ("invertR", 1.0)],
                    fix: false,
                });
            }
        }
    }

    // Loudness, always reported.
    let views: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let cancelled = || job.is_cancelled();
    if let Ok(m) = crate::mastering::measure::measure(&views, sr, &cancelled)
        && m.valid
    {
        out.push(Finding {
            severity: if m.true_peak_db > -0.1 {
                Severity::Suggestion
            } else {
                Severity::Info
            },
            title: "Loudness",
            detail: format!(
                "Integrated {:.1} LUFS, true peak {:.1} dBTP.",
                m.integrated_lufs, m.true_peak_db
            ),
            module_id: "loudness",
            suggested: Vec::new(),
            fix: false,
        });
    }
    job.check()?;
    job.report(1.0)?;
    for f in &mut out {
        // The level is a matter of taste, not damage: the user ticks it.
        f.fix = f.can_fix() && f.module_id != "loudness";
    }
    out.sort_by_key(|f| core::cmp::Reverse(f.severity));
    Ok(out)
}

/// The frequency above which the long-term spectrum of the opening `head` samples drops
/// more than 60 dB under its median 200 Hz – 4 kHz level and stays there (a low-pass from a codec,
/// a phone line or an old recording). `None` for full-band audio, for a sound whose partials
/// simply end there, and for silence.
fn bandwidth_cutoff(
    audio: &[Vec<f32>],
    sr: f64,
    head: usize,
    job: &Job<'_>,
) -> Result<Option<f64>, SpectralError> {
    let layout = default_stft_for(sr, 0);
    let mut sum = vec![0.0f64; layout.bins()];
    analyse_whole_frames(audio, head, &layout, job, |_, x| {
        for (s, v) in sum.iter_mut().zip(x) {
            *s += f64::from(v.norm_sqr());
        }
    })?;
    let hz = |b: usize| layout.bin_hz(b, sr);
    let mut body: Vec<f64> = (0..sum.len())
        .filter(|&b| (200.0..4000.0).contains(&hz(b)))
        .map(|b| sum[b])
        .collect();
    if body.is_empty() {
        return Ok(None);
    }
    // The median, so a few strong partials do not set the reference.
    let mid = body.len() / 2;
    let reference = *body.select_nth_unstable_by(mid, f64::total_cmp).1;
    if reference <= 0.0 {
        return Ok(None);
    }
    let floor = reference * 1e-6;
    // Highest bin still above the floor.
    let top = (1..sum.len()).rev().find(|&b| sum[b] > floor);
    // A low-pass cuts through a spectrum that goes on. A sound of separate partials (plucked
    // strings, a flute) just runs out of them: under its top it is mostly empty.
    let filled = top.is_some_and(|b| {
        let mut under = sum[b * 7 / 10..(b * 19 / 20).max(b * 7 / 10 + 1)].to_vec();
        let mean = under.iter().sum::<f64>() / under.len() as f64;
        let quarter = under.len() / 4;
        *under.select_nth_unstable_by(quarter, f64::total_cmp).1 >= 0.1 * mean
    });
    // It also ends there at once. The skirts of plucked attacks fill the spectrum too, but sink
    // through the floor at the same easy slope they had all along.
    let steep = top.is_some_and(|b| {
        let middle = |from: f64, to: f64| {
            let at = |share: f64| ((b as f64 * share) as usize).min(sum.len() - 1);
            let mut span = sum[at(from)..=at(to)].to_vec();
            let half = span.len() / 2;
            *span.select_nth_unstable_by(half, f64::total_cmp).1
        };
        middle(0.7, 0.75) >= CUT_DROP * middle(1.05, 1.1)
    });
    Ok(top
        .filter(|_| filled && steep)
        .map(|b| hz(b + 1))
        .filter(|&f| f < sr * 0.5 - layout.bin_hz(2, sr)))
}

/// Whether the falling passages of `audio` fill the spectrum as the tail of a room does. The
/// strings of a guitar or a piano ring for seconds too, but as a few separate lines; that is the
/// instrument, not a fault.
fn falls_diffusely(audio: &[Vec<f32>], sr: f64, job: &Job<'_>) -> Result<bool, SpectralError> {
    let order = default_stft_for(sr, 2).order();
    let layout = StftLayout::for_resolution(order, 4, EditWindow::BlackmanHarris);
    let band: Vec<usize> = (0..layout.bins())
        .filter(|b| (200.0..4000.0).contains(&layout.bin_hz(*b, sr)))
        .collect();
    let Some((&from, &to)) = band.first().zip(band.last()) else {
        return Ok(false);
    };
    let mut shares: Vec<f64> = Vec::new();
    let (mut last, mut channel) = (0.0f64, usize::MAX);
    analyse_frames(audio, usize::MAX, &layout, job, |ch, x| {
        let mut power: Vec<f64> = x[from..=to]
            .iter()
            .map(|v| f64::from(v.norm_sqr()))
            .collect();
        let mean = power.iter().sum::<f64>() / power.len() as f64;
        // At least 1 dB down from the frame before.
        if ch == channel && mean > 1e-12 && mean < 0.8 * last {
            let quarter = power.len() / 4;
            let low = *power.select_nth_unstable_by(quarter, f64::total_cmp).1;
            shares.push(low / mean);
        }
        (last, channel) = (mean, ch);
    })?;
    if shares.is_empty() {
        return Ok(false);
    }
    let half = shares.len() / 2;
    Ok(*shares.select_nth_unstable_by(half, f64::total_cmp).1 >= DIFFUSE_SHARE)
}

/// Level in dB of the steady noise under the quietest tenth of `audio`, of which `opening` is
/// the start without its clicks. `None` when nothing broadband lies there.
///
/// The power spectrum of those frames is replaced by its lower values around every bin: noise
/// fills the gaps between spectral lines, while an offset, hum and held notes leave them empty.
fn steady_noise(
    audio: &[Vec<f32>],
    opening: &[Vec<f32>],
    sr: f64,
    job: &Job<'_>,
) -> Result<Option<f32>, SpectralError> {
    // Long and with low side lobes, so that hum harmonics 50 Hz apart stay separate lines.
    let order = default_stft_for(sr, 2).order();
    let layout = StftLayout::for_resolution(order, 4, EditWindow::BlackmanHarris);
    let mut stft = OfflineStft::new(layout)?;
    let size = layout.size();
    let n = planar_len(audio);
    let head = planar_len(opening);
    // A frame of channel `c`: from the repaired opening where it reaches that far.
    let frame_of = |c: usize, at: usize| -> &[f32] {
        if at + size <= head {
            &opening[c][at..at + size]
        } else {
            &audio[c][at..at + size]
        }
    };
    let power = |x: &[f32]| x.iter().map(|v| f64::from(v * v)).sum::<f64>();
    let mut quiet: Vec<(f64, usize)> = (0..n.saturating_sub(size - 1))
        .step_by(size / 4)
        .map(|at| {
            let sum: f64 = (0..audio.len()).map(|c| power(frame_of(c, at))).sum();
            (sum / (size * audio.len()) as f64, at)
        })
        // Digital silence says nothing about the noise.
        .filter(|(p, _)| *p > 1e-10)
        .collect();
    if quiet.is_empty() {
        return Ok(None);
    }
    quiet.sort_by(|a, b| a.0.total_cmp(&b.0));
    quiet.truncate((quiet.len() / 10).clamp(4, 200));
    let mut spectrum = vec![0.0f64; layout.bins()];
    let mut bins = vec![Complex32::default(); layout.bins()];
    for &(_, at) in &quiet {
        job.check()?;
        for c in 0..audio.len() {
            stft.forward(frame_of(c, at), 0, &mut bins);
            for (s, v) in spectrum.iter_mut().zip(&bins) {
                *s += f64::from(v.norm_sqr());
            }
        }
    }
    let total: f64 = spectrum.iter().sum();
    if total <= 0.0 {
        return Ok(None);
    }
    let mut noise = 0.0;
    let mut upper = 0.0;
    for b in 0..spectrum.len() {
        let mut around = spectrum[b.saturating_sub(6)..(b + 7).min(spectrum.len())].to_vec();
        let low = around.len() / 5;
        let low = *around.select_nth_unstable_by(low, f64::total_cmp).1;
        noise += low;
        if layout.bin_hz(b, sr) >= 2000.0 {
            upper += low;
        }
    }
    // The skirts of decaying notes fill the gaps too, but only down where the notes are; noise,
    // even pink noise, reaches the upper octaves.
    if noise <= 0.0 || upper < 0.003 * noise {
        return Ok(None);
    }
    let raw = quiet.iter().map(|(p, _)| p).sum::<f64>() / quiet.len() as f64;
    Ok(Some(power_to_db((raw * noise / total) as f32, -160.0)))
}

/// Delay of `r` against `l` in samples (sub-sample, parabolic) within ±`max_ms`, and the
/// normalised correlation at that delay (negative when the channels are inverted). `None`
/// for silent channels.
fn channel_delay(l: &[f32], r: &[f32], sr: f64, max_ms: f64) -> Option<(f64, f32)> {
    let n = l.len().min(r.len()).min((30.0 * sr) as usize);
    let max_lag = ((max_ms * 0.001 * sr) as usize).max(1);
    if n <= 2 * max_lag {
        return None;
    }
    let energy = |x: &[f32]| x.iter().map(|v| f64::from(v * v)).sum::<f64>();
    let norm = (energy(&l[..n]) * energy(&r[..n])).sqrt();
    if norm <= 1e-12 {
        return None;
    }
    let corr_at = |lag: isize| -> f64 {
        let mut s = 0.0;
        for i in max_lag..n - max_lag {
            let j = i as isize + lag;
            s += f64::from(l[i]) * f64::from(r[j as usize]);
        }
        s / norm
    };
    let lags: Vec<(isize, f64)> = (-(max_lag as isize)..=max_lag as isize)
        .map(|k| (k, corr_at(k)))
        .collect();
    let &(best, value) = lags.iter().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))?;
    let at = |k: isize| lags.iter().find(|(l, _)| *l == k).map(|(_, v)| v.abs());
    let delta = match (at(best - 1), at(best + 1)) {
        (Some(a), Some(c)) => {
            let b = value.abs();
            let den = a - 2.0 * b + c;
            if den.abs() > 1e-12 {
                (0.5 * (a - c) / den).clamp(-0.5, 0.5)
            } else {
                0.0
            }
        }
        _ => 0.0,
    };
    Some((best as f64 + delta, value as f32))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::SpectralDocument;
    use core::sync::atomic::{AtomicBool, Ordering};

    const SR: f64 = 48_000.0;

    fn snapshot(channels: Vec<Vec<f32>>) -> DocumentSnapshot {
        DocumentSnapshot {
            audio: Arc::new(channels),
            sample_rate: SR,
            revision: 1,
        }
    }

    fn programme(seconds: f64, seed: u32) -> Vec<f32> {
        // Phrases (a harmonic tone with some breath noise, faded in and out) with silent gaps
        // over a very low noise floor.
        let mut r = XorShift32::new(seed);
        (0..(seconds * SR) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                let phase = t % 1.0;
                let env = if phase < 0.7 {
                    (core::f64::consts::PI * phase / 0.7).sin().powi(2)
                } else {
                    0.0
                };
                let tone: f64 = (1..6)
                    .map(|h| {
                        0.15 / f64::from(h)
                            * (core::f64::consts::TAU * 660.0 * f64::from(h) * t).sin()
                    })
                    .sum();
                let breath = 0.02 * f64::from(r.next_bipolar());
                (env * (tone + breath)) as f32 + 1e-4 * r.next_bipolar()
            })
            .collect()
    }

    fn titles(f: &[Finding]) -> Vec<&'static str> {
        f.iter().map(|x| x.title).collect()
    }

    #[test]
    fn clicks_in_programme_are_reported() {
        let mut x = programme(4.0, 5);
        for k in 0..12 {
            // One-sample spikes inside the phrases.
            let at = (f64::from(k) * 0.33 + 0.2) * SR;
            x[at as usize] += 0.6;
        }
        let snap = snapshot(vec![x.clone(), x]);
        let f = repair_assistant(&snap, &mut Job::new()).unwrap();
        assert!(titles(&f).contains(&"Clicks"), "{f:?}");
    }

    #[test]
    fn a_clean_file_only_reports_its_loudness() {
        let snap = snapshot(vec![programme(4.0, 1), programme(4.0, 2)]);
        let f = repair_assistant(&snap, &mut Job::new()).unwrap();
        assert_eq!(titles(&f), ["Loudness"], "{f:?}");
        assert_eq!(f[0].severity, Severity::Info);
        assert!(
            repair_assistant(&snapshot(vec![Vec::new()]), &mut Job::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn problems_are_found_and_sorted_by_severity() {
        let mut r = XorShift32::new(9);
        let mut x = programme(4.0, 3);
        // Clipping, an offset, background noise and a 50 Hz hum.
        for (i, v) in x.iter_mut().enumerate() {
            let t = i as f64 / SR;
            // Clipped last, so the tops are flat.
            *v = (*v * 3.0
                + 0.01
                + 0.02 * r.next_bipolar()
                + (0.03 * (core::f64::consts::TAU * 50.0 * t).sin()) as f32)
                .clamp(-0.4, 0.4);
        }
        let snap = snapshot(vec![x.clone(), x]);
        let f = repair_assistant(&snap, &mut Job::new()).unwrap();
        let t = titles(&f);
        for want in [
            "Clipping",
            "DC offset",
            "Hum / buzz",
            "Background noise",
            "Dual mono",
            "Loudness",
        ] {
            assert!(t.contains(&want), "{want} missing: {t:?}");
        }
        assert!(f.windows(2).all(|w| w[0].severity >= w[1].severity));
        let hum = f.iter().find(|x| x.title == "Hum / buzz").unwrap();
        assert_eq!(hum.module_id, "dehum");
        assert!(
            (hum.suggested[1].1 - 50.0).abs() < 0.2,
            "{:?}",
            hum.suggested
        );
        let clip = f.iter().find(|x| x.title == "Clipping").unwrap();
        assert_eq!(clip.module_id, "declip");
    }

    fn finding(
        title: &'static str,
        module_id: &'static str,
        suggested: Vec<(&'static str, f64)>,
    ) -> Finding {
        Finding {
            severity: Severity::Problem,
            title,
            detail: String::new(),
            module_id,
            suggested,
            fix: true,
        }
    }

    /// A clipped mono file with an offset and a 50 Hz hum, and findings in a shuffled order:
    /// one that a mono file cannot take, one left out and a note.
    fn damaged() -> (SpectralDocument, Vec<Finding>) {
        let x: Vec<f32> = programme(3.0, 3)
            .into_iter()
            .enumerate()
            .map(|(i, v)| {
                let hum = 0.03 * (core::f64::consts::TAU * 50.0 * i as f64 / SR).sin();
                (v * 3.0 + 0.01 + hum as f32).clamp(-0.4, 0.4)
            })
            .collect();
        let mut doc = SpectralDocument::new();
        doc.set_audio(vec![x], SR, "take");
        let mut left_out = finding("Background noise", "voice-denoise", Vec::new());
        left_out.fix = false;
        let mut note = finding("Dual mono", "channel-layout", vec![("to", 0.0)]);
        note.severity = Severity::Info;
        let findings = vec![
            finding("Loudness", "loudness", Vec::new()),
            finding("Channel misalignment", "azimuth", Vec::new()),
            note,
            finding(
                "Hum / buzz",
                "dehum",
                vec![("base", 3.0), ("custom", 50.0), ("harmonics", 8.0)],
            ),
            left_out,
            finding("DC offset", "channel-ops", vec![("op", 0.0)]),
            finding("Clipping", "declip", vec![("auto", 1.0), ("quality", 1.0)]),
        ];
        (doc, findings)
    }

    #[test]
    fn fix_all_runs_in_order_skips_what_cannot_run_and_is_one_undo_step() {
        let (mut doc, findings) = damaged();
        let before = doc.audio();
        let mut steps = Vec::new();
        let done = fix_all(
            &doc.snapshot(),
            &findings,
            &ModuleRegistry::with_builtin(),
            &mut |k, n, title| steps.push((k, n, title)),
            &mut Job::new(),
        )
        .unwrap();
        assert_eq!(
            steps,
            [
                (1, 5, "Clipping"),
                (2, 5, "DC offset"),
                (3, 5, "Hum / buzz"),
                (4, 5, "Channel misalignment"),
                (5, 5, "Loudness"),
            ]
        );
        assert_eq!(
            done.applied,
            ["Clipping", "DC offset", "Hum / buzz", "Loudness"]
        );
        assert_eq!(done.skipped.len(), 1, "{:?}", done.skipped);
        assert_eq!(done.skipped[0].0, "Channel misalignment");
        assert!(done.skipped[0].1.contains("stereo"), "{:?}", done.skipped);
        done.edit.unwrap().apply(&mut doc).unwrap();
        assert_eq!(doc.undo_label(), Some("Repair Assistant (4 fixes)"));
        assert_ne!(*doc.audio(), *before);
        doc.undo().unwrap();
        assert_eq!(*doc.audio(), *before, "one undo step brings all of it back");
        assert!(!doc.can_undo());
    }

    #[test]
    fn fix_all_stops_on_cancel_and_changes_nothing_without_a_choice() {
        let (doc, mut findings) = damaged();
        let flag = AtomicBool::new(false);
        let stopped = fix_all(
            &doc.snapshot(),
            &findings,
            &ModuleRegistry::with_builtin(),
            &mut |k, _, _| flag.store(k == 2, Ordering::Relaxed),
            &mut Job::new().with_cancel(&flag),
        );
        assert!(matches!(
            stopped,
            Err(ModuleError::Spectral(SpectralError::Cancelled))
        ));
        for f in &mut findings {
            f.fix = false;
        }
        let none = fix_all(
            &doc.snapshot(),
            &findings,
            &ModuleRegistry::with_builtin(),
            &mut |_, _, _| {},
            &mut Job::new(),
        )
        .unwrap();
        assert!(none.edit.is_none() && none.applied.is_empty() && none.skipped.is_empty());
    }

    #[test]
    fn only_findings_worth_fixing_are_chosen() {
        let snap = snapshot(vec![programme(4.0, 1), programme(4.0, 2)]);
        let f = repair_assistant(&snap, &mut Job::new()).unwrap();
        // The loudness of a clean file is a note.
        assert!(f.iter().all(|f| !f.fix && !f.can_fix()), "{f:?}");
        let known = ModuleRegistry::with_builtin();
        for (id, _) in FIX_ORDER {
            assert!(known.get(id).is_some(), "{id}");
            assert!(finding("x", id, Vec::new()).can_fix(), "{id}");
        }
    }

    #[test]
    fn the_channel_delay_is_measured_to_a_fraction_of_a_sample() {
        let mut r = XorShift32::new(4);
        let l: Vec<f32> = (0..48_000).map(|_| r.next_bipolar()).collect();
        let shifted: Vec<f32> = (0..48_000)
            .map(|i| if i >= 3 { l[i - 3] } else { 0.0 })
            .collect();
        let (lag, corr) = channel_delay(&l, &shifted, SR, 2.0).unwrap();
        assert!((lag - 3.0).abs() < 0.1 && corr > 0.9, "{lag} {corr}");
        let inverted: Vec<f32> = l.iter().map(|v| -v).collect();
        let (lag, corr) = channel_delay(&l, &inverted, SR, 2.0).unwrap();
        assert!(lag.abs() < 0.1 && corr < -0.9, "{lag} {corr}");
    }

    /// Decaying harmonic notes, a new one every half second.
    fn plucks(seconds: f64, notes: [f64; 4]) -> Vec<f32> {
        let mut x = vec![0.0f32; (seconds * SR) as usize];
        let step = (0.5 * SR) as usize;
        for (k, start) in (0..x.len()).step_by(step).enumerate() {
            let hz = notes[k % 4];
            for (i, v) in x[start..].iter_mut().take(3 * step).enumerate() {
                let t = i as f64 / SR;
                let y: f64 = (1..=12)
                    .map(f64::from)
                    .map(|h| {
                        (core::f64::consts::TAU * hz * h * t).sin() * (-t * (2.0 + h)).exp() / h
                    })
                    .sum();
                *v += (0.2 * y * (t / 0.002).min(1.0) * ((1.5 - t) / 0.1).clamp(0.0, 1.0)) as f32;
            }
        }
        x
    }

    #[test]
    fn wide_plucked_strings_are_a_clean_file() {
        let l = plucks(6.0, [220.0, 174.61, 196.0, 164.81]);
        let r = plucks(6.0, [329.63, 261.63, 246.94, 415.3]);
        let f = repair_assistant(&snapshot(vec![l, r]), &mut Job::new()).unwrap();
        assert_eq!(titles(&f), ["Loudness"], "{f:?}");
    }

    #[test]
    fn an_offset_or_hum_or_crackle_is_not_background_noise() {
        let clean = programme(6.0, 8);
        let offset: Vec<f32> = clean.iter().map(|v| v + 0.02).collect();
        let hum: Vec<f32> = clean
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let w = core::f64::consts::TAU * 50.0 * i as f64 / SR;
                v + (1..=10)
                    .map(f64::from)
                    .map(|h| 0.02 / h * (h * w).sin())
                    .sum::<f64>() as f32
            })
            .collect();
        let mut crackle = clean.clone();
        for v in crackle.iter_mut().step_by(1123) {
            *v += 0.1;
        }
        for (name, x) in [("offset", offset), ("hum", hum), ("crackle", crackle)] {
            let f = repair_assistant(&snapshot(vec![x]), &mut Job::new()).unwrap();
            assert!(!titles(&f).contains(&"Background noise"), "{name}: {f:?}");
        }
        // Hiss as loud as the partials of that hum is.
        let mut r = XorShift32::new(12);
        let hiss: Vec<f32> = clean.iter().map(|v| v + 0.01 * r.next_bipolar()).collect();
        let f = repair_assistant(&snapshot(vec![hiss]), &mut Job::new()).unwrap();
        assert!(titles(&f).contains(&"Background noise"), "{f:?}");
    }

    #[test]
    fn an_inverted_channel_is_found_and_put_right_exactly() {
        let l = programme(4.0, 1);
        let r: Vec<f32> = l.iter().map(|v| -0.9 * v).collect();
        let mut doc = SpectralDocument::new();
        doc.set_audio(vec![l.clone(), r], SR, "take");
        let f = repair_assistant(&doc.snapshot(), &mut Job::new()).unwrap();
        let card = f.iter().find(|x| x.title == "Out-of-phase stereo").unwrap();
        assert!(card.fix, "{card:?}");
        let done = fix_all(
            &doc.snapshot(),
            &f,
            &ModuleRegistry::with_builtin(),
            &mut |_, _, _| {},
            &mut Job::new(),
        )
        .unwrap();
        assert_eq!(done.applied, ["Out-of-phase stereo"]);
        done.edit.unwrap().apply(&mut doc).unwrap();
        let out = doc.audio();
        assert_eq!(out[0], l);
        assert!(out[1].iter().zip(&l).all(|(a, b)| *a == 0.9 * b));
    }

    #[test]
    fn a_low_passed_file_reports_its_bandwidth() {
        let mut r = XorShift32::new(6);
        // Noise through a steep chain of one-pole low-passes near 5 kHz.
        let mut state = [0.0f32; 8];
        let a = (-core::f64::consts::TAU * 5000.0 / SR).exp() as f32;
        let x: Vec<f32> = (0..96_000)
            .map(|_| {
                let mut v = 0.3 * r.next_bipolar();
                for s in &mut state {
                    *s = a * *s + (1.0 - a) * v;
                    v = *s;
                }
                v
            })
            .collect();
        let cutoff = bandwidth_cutoff(&[x], SR, 96_000, &Job::new())
            .unwrap()
            .unwrap();
        assert!((6_000.0..17_000.0).contains(&cutoff), "{cutoff}");
        let mut r = XorShift32::new(7);
        let white: Vec<f32> = (0..96_000).map(|_| 0.3 * r.next_bipolar()).collect();
        assert_eq!(
            bandwidth_cutoff(&[white], SR, 96_000, &Job::new()).unwrap(),
            None
        );
    }

    /// Eight sine tones one after another, `seconds` each. `fade` is the fade in and out of
    /// each tone in seconds, `gap` the silence between them.
    fn eight_tones(seconds: f64, fade: f64, gap: f64, level: f64) -> Vec<f32> {
        let notes = [261.63, 293.66, 329.63, 349.23, 392.0, 440.0, 493.88, 523.25];
        let mut out = Vec::new();
        for hz in notes {
            let n = (seconds * SR) as usize;
            for i in 0..n {
                let t = i as f64 / SR;
                let edge = if fade > 0.0 {
                    (t / fade).min((seconds - t) / fade).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                out.push((level * edge * (core::f64::consts::TAU * hz * t).sin()) as f32);
            }
            out.extend(std::iter::repeat_n(0.0, (gap * SR) as usize));
        }
        out
    }

    /// A dry drum loop at 120 BPM: kicks (a falling sine), snares (a noise burst with a body
    /// tone) and closed hats, every hit dying in well under a tenth of a second.
    fn dry_drums(seconds: f64) -> Vec<f32> {
        let mut r = XorShift32::new(11);
        let n = (seconds * SR) as usize;
        let eighth = (0.25 * SR) as usize;
        (0..n)
            .map(|i| {
                let step = i / eighth;
                let t = (i % eighth) as f64 / SR;
                let noise = f64::from(r.next_bipolar());
                let kick = if step.is_multiple_of(4) {
                    let phase =
                        core::f64::consts::TAU * (50.0 * t + 40.0 * (1.0 - (-t / 0.03).exp()));
                    0.6 * (-t / 0.05).exp() * phase.sin()
                } else {
                    0.0
                };
                let snare = if step % 4 == 2 {
                    (-t / 0.04).exp()
                        * (0.3 * noise + 0.2 * (core::f64::consts::TAU * 190.0 * t).sin())
                } else {
                    0.0
                };
                let hat = 0.08 * (-t / 0.01).exp() * noise;
                (kick + snare + hat) as f32
            })
            .collect()
    }

    /// The repair cards a clean file must not get.
    const REPAIRS: [&str; 7] = [
        "Clipping",
        "Hum / buzz",
        "Background noise",
        "Clicks",
        "Crackle",
        "Room reverb",
        "DC offset",
    ];

    fn repair_cards(x: Vec<f32>) -> Vec<Finding> {
        let snap = snapshot(vec![x.clone(), x]);
        let f = repair_assistant(&snap, &mut Job::new()).unwrap();
        f.into_iter()
            .filter(|x| REPAIRS.contains(&x.title))
            .collect()
    }

    #[test]
    fn clean_tones_get_no_repair_cards() {
        let sine: Vec<f32> = (0..(5.0 * SR) as usize)
            .map(|i| (0.5 * (core::f64::consts::TAU * 440.0 * i as f64 / SR).sin()) as f32)
            .collect();
        for (name, x) in [
            ("one held sine", sine),
            ("eight tones, 10 ms fades", eight_tones(0.5, 0.01, 0.0, 0.5)),
            ("eight tones with gaps", eight_tones(0.5, 0.01, 0.1, 0.5)),
            ("eight tones, slow fades", eight_tones(1.0, 0.3, 0.0, 0.5)),
            ("eight quiet tones", eight_tones(0.5, 0.01, 0.1, 0.05)),
        ] {
            let cards = repair_cards(x);
            assert!(cards.is_empty(), "{name}: {cards:?}");
        }
    }

    #[test]
    fn a_dry_drum_loop_gets_no_reverb_or_click_cards() {
        let cards = repair_cards(dry_drums(8.0));
        assert!(
            !cards
                .iter()
                .any(|c| matches!(c.title, "Room reverb" | "Clicks" | "Crackle")),
            "{cards:?}"
        );
    }

    #[test]
    fn a_reverberant_file_reports_its_room() {
        // Noise bursts that stop dead and then die away with a 1.2 s reverb time.
        let mut r = XorShift32::new(3);
        let k = 3.0 * core::f64::consts::LN_10 / 1.2;
        let x: Vec<f32> = (0..(6.0 * SR) as usize)
            .map(|i| {
                let t = (i % 72_000) as f64 / SR;
                let level = if t < 0.3 {
                    0.4
                } else {
                    0.4 * (-k * (t - 0.3)).exp()
                };
                (level * f64::from(r.next_bipolar())) as f32
            })
            .collect();
        let cards = repair_cards(x);
        let room = cards.iter().find(|c| c.title == "Room reverb");
        let t60 = room.map(|c| c.suggested[0].1);
        assert!(t60.is_some_and(|t| (t - 1.2).abs() < 0.25), "{cards:?}");
    }
}
