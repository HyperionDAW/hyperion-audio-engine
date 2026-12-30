//! Audit of Sound Layers on songs whose true stems are known: which layer the sound of every
//! true stem lands in, how close each kind of layer is to the true sound, and whether the
//! layers add up to the song. Nothing is asserted; the rows go to a table for a person or a
//! script of your own to judge.
//!
//! Run with
//! `cargo test --release -p hyperion-dsp --test layer_audit -- --ignored --nocapture`.
//!
//! - `HYP_LAYER_SET`: folder with `layers.tsv` (absolute path).
//! - `HYP_LAYER_OUT`: folder for `layers_dsp.tsv` and `layers_stems.tsv` (absolute path).
//! - `HYP_LAYER_ONLY`: comma list of case ids; the table then holds only these.
//! - `HYP_LAYER_WAV=1`: also writes every layer as
//!   `HYP_LAYER_OUT/wav/<route>/<case>/<nn>_<name>.wav`.
//! - `HYP_LAYER_THREADS`: cases side by side (4). Analysis times are only comparable between
//!   runs with the same number.
//!
//! Rows, tab separated. `index` counts from 0, `rest` is what no layer claims, `stem_no` counts
//! the true stems from 0. Energies are sums of squared samples over all channels.
//!
//! - `H  case  route  seconds  threads`
//! - `L  case  index  kind  instrument  role  voice_type  name  confidence  level_db  pan  active_s`
//! - `E  case  index  stem_no  stem_class  energy`: the part of the true stem in this layer.
//! - `C  case  class  stem_no  stem_class  energy`: the same for the sum of all layers of one
//!   predicted class. Energies of `E` rows must not be added up: two layers that hold half the
//!   amplitude each hold a quarter of the energy each.
//! - `V  case  class  stem_no  stem_class  energy`: where `C` is exact, the least-squares
//!   estimate of the same figure, to see how far that estimate can be trusted.
//! - `A  case  what  energy  unexplained`: energy of a class group, `rest` or `mix` itself, and
//!   the energy in it that is no part of any true stem.
//! - `T  case  stem_no  stem_class  energy`: energy of the true stem.
//! - `G  case  class  sisdr_mix  sisdr_group`
//! - `N  case  null_db  ms  layers`
//!
//! How the part of a stem in a layer is found: a layer that is a mask on the mix treats every
//! sound alike, so the true stem alone is sent through the same masks, which is exact. A layer
//! that is a piece of a separated stem holds that piece whatever goes in; there its sound is
//! fitted, per frequency band and time block, as a sum of the true stems with one gain each
//! ([`estimate`]).
#![allow(
    clippy::print_stdout,
    reason = "messages of the audit go to the console"
)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "test sounds are short and sample positions positive"
)]

use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use hyperion_dsp::spectral::Complex32;
use hyperion_dsp::spectral_edit::layers::{
    LayerAnalysis, LayerKind, LayerOptions, LayerParts, LayerStems, SoundLayer, analyse_layers,
    analyse_layers_from_stems, render_layer_parts,
};
use hyperion_dsp::spectral_edit::{
    EditWindow, Job, OfflineStft, Planar, SpectralError, StftLayout, process_frames,
};

/// Predicted classes, in the order of the rows.
const CLASSES: [&str; 8] = [
    "vocal", "guitar", "drums", "bass", "piano", "melody", "pad", "other",
];

/// The two routes share the processor; one runs after the other so that times mean something.
static TURN: Mutex<()> = Mutex::new(());

/// How the layers are found.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    /// The built-in analysis of the mix.
    Dsp,
    /// The analysis of separated stems ("AI precision").
    Stems,
}

impl Route {
    fn name(self) -> &'static str {
        match self {
            Self::Dsp => "dsp",
            Self::Stems => "stems",
        }
    }
}

/// One line of `layers.tsv`.
struct Case {
    id: String,
    /// `(class, file)`; empty when the truth is not known.
    stems: Vec<(String, PathBuf)>,
    /// Folder with the mix and the separated stems.
    folder: PathBuf,
}

/// What a set of rows is about: some layers together, or what no layer claims.
struct Target {
    /// Row kind, `E` or `C`.
    row: &'static str,
    label: String,
    members: Vec<usize>,
    rest: bool,
}

/// The parts of the true stems in one sound.
struct Share {
    /// Energy of the part of each stem.
    parts: Vec<f64>,
    /// Energy that is no part of any stem.
    unexplained: f64,
}

/// The built-in analysis, as "Analyse song" runs it.
#[test]
#[ignore = "layer audit on the test bench, run in release with --nocapture"]
fn dsp_route() -> Result<(), String> {
    run(Route::Dsp)
}

/// The analysis from separated stems, as "AI precision" runs it after the separation.
#[test]
#[ignore = "layer audit on the test bench, run in release with --nocapture"]
fn stem_route() -> Result<(), String> {
    run(Route::Stems)
}

// ------------------------------------------------------------------------------------ cases

/// A set, non-empty environment variable.
fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Runs every case and writes the table of the route.
fn run(route: Route) -> Result<(), String> {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let (Some(set), Some(out)) = (setting("HYP_LAYER_SET"), setting("HYP_LAYER_OUT")) else {
        println!("M|set HYP_LAYER_SET and HYP_LAYER_OUT to run the layer audit");
        return Ok(());
    };
    let out = PathBuf::from(out);
    let cases = read_cases(Path::new(&set))?;
    if cases.is_empty() {
        return Err("no case to run".into());
    }
    let threads = setting("HYP_LAYER_THREADS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 16)
        .min(cases.len());
    let wav = (setting("HYP_LAYER_WAV").as_deref() == Some("1"))
        .then(|| out.join("wav").join(route.name()));

    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        while let Some(case) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
            done.push((
                case.id.clone(),
                run_case(case, route, threads, wav.as_deref()),
            ));
        }
        done
    };
    let mut done: Vec<(String, Vec<String>)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(work)).collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|panic| resume_unwind(panic)))
            .collect()
    });
    done.sort_by_key(|(id, _)| cases.iter().position(|c| c.id == *id));

    let mut text = String::new();
    for row in done.iter().flat_map(|(_, rows)| rows) {
        text.push_str(row);
        text.push('\n');
    }
    let table = out.join(format!("layers_{}.tsv", route.name()));
    std::fs::create_dir_all(&out)
        .and_then(|()| std::fs::write(&table, text))
        .map_err(|e| format!("{}: {e}", table.display()))?;
    println!(
        "M|{}|{} cases -> {}",
        route.name(),
        done.len(),
        table.display()
    );
    Ok(())
}

/// The rows of one case; a case that fails gets a message and an `N` row without figures.
fn run_case(case: &Case, route: Route, threads: usize, wav: Option<&Path>) -> Vec<String> {
    let result = catch_unwind(AssertUnwindSafe(|| audit(case, route, threads, wav)))
        .unwrap_or_else(|_| Err("the analysis stopped unexpectedly".into()));
    match result {
        Ok(rows) => rows,
        Err(e) => {
            println!("M|{}|{}|{e}", route.name(), case.id);
            vec![format!("N\t{}\tnan\tnan\t0", case.id)]
        }
    }
}

/// The cases of `layers.tsv` in `set`, only those of `HYP_LAYER_ONLY` when that is set.
fn read_cases(set: &Path) -> Result<Vec<Case>, String> {
    let file = set.join("layers.tsv");
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    let header: Vec<&str> = lines
        .next()
        .unwrap_or("")
        .split('\t')
        .map(str::trim)
        .collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .ok_or_else(|| format!("{}: no column {name}", file.display()))
    };
    let (id_at, stems_at) = (column("id")?, column("stems")?);
    let only = setting("HYP_LAYER_ONLY");
    let wanted = |id: &str| {
        only.as_ref()
            .is_none_or(|list| list.split(',').any(|w| w.trim() == id))
    };
    let mut cases = Vec::new();
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let cells: Vec<&str> = line.split('\t').map(str::trim).collect();
        let (Some(&id), Some(&list)) = (cells.get(id_at), cells.get(stems_at)) else {
            return Err(format!("{}: short line: {line}", file.display()));
        };
        if !wanted(id) {
            continue;
        }
        let mut stems = Vec::new();
        for item in list.split(',').map(str::trim) {
            if item.is_empty() || item == "-" {
                continue;
            }
            let (class, path) = item
                .split_once('=')
                .ok_or_else(|| format!("{id}: a stem without a class: {item}"))?;
            stems.push((class.trim().to_lowercase(), set.join(path.trim())));
        }
        cases.push(Case {
            id: id.to_owned(),
            stems,
            folder: set.join("layers").join(id),
        });
    }
    Ok(cases)
}

/// Loads a case, analyses its mix as the app does and measures the layers.
fn audit(
    case: &Case,
    route: Route,
    threads: usize,
    wav: Option<&Path>,
) -> Result<Vec<String>, String> {
    let (truth, mix, rate) = load(case)?;
    let sr = f64::from(rate);
    // The options the window starts with.
    let options = LayerOptions::default();
    let mut job = Job::new();
    let (analysis, ms) = match route {
        Route::Dsp => {
            let start = Instant::now();
            let a = analyse_layers(&mix, sr, &options, &mut job);
            (a, start.elapsed().as_secs_f64() * 1000.0)
        }
        Route::Stems => {
            let stems = app_stems(case, &mix, rate)?;
            let start = Instant::now();
            let a = analyse_layers_from_stems(&mix, sr, &stems, &options, &mut job);
            (a, start.elapsed().as_secs_f64() * 1000.0)
        }
    };
    let analysis = analysis.map_err(|e| e.to_string())?;
    if analysis.frames == 0 || analysis.layers.is_empty() {
        return Err("the analysis found no layers (the sound is empty or too short)".into());
    }
    let seconds = mix.first().map_or(0, Vec::len) as f64 / sr;
    let mut rows = vec![format!(
        "H\t{}\t{}\t{seconds:.3}\t{threads}",
        case.id,
        route.name()
    )];
    let folder = wav.map(|w| w.join(file_name(&case.id)));
    rows.extend(
        measure(case, &truth, &mix, &analysis, (sr, ms), folder.as_deref())
            .map_err(|e| e.to_string())?,
    );
    Ok(rows)
}

/// True stems by class, as long as the mix.
type Truth = Vec<(String, Planar)>;

/// The true stems, their sum (or the mix file when they are not known) and the sample rate.
fn load(case: &Case) -> Result<(Truth, Planar, u32), String> {
    if case.stems.is_empty() {
        let (mix, rate) = read_wav(&case.folder.join("mix.wav"))?;
        return Ok((Vec::new(), mix, rate));
    }
    let mut truth = Vec::new();
    let mut rate = 0;
    for (class, path) in &case.stems {
        let (audio, r) = read_wav(path)?;
        if rate != 0 && r != rate {
            return Err(format!(
                "{}: {r} Hz, the others have {rate}",
                path.display()
            ));
        }
        rate = r;
        truth.push((class.clone(), audio));
    }
    let channels = truth.iter().map(|(_, a)| a.len()).max().unwrap_or(0);
    let frames = truth
        .iter()
        .flat_map(|(_, a)| a.iter().map(Vec::len))
        .max()
        .unwrap_or(0);
    let mut mix: Planar = vec![vec![0.0; frames]; channels];
    for (_, audio) in &mut truth {
        fit(audio, channels, frames);
        add(&mut mix, audio, 1.0);
    }
    Ok((truth, mix, rate))
}

/// `audio` with `channels` lanes (the last one repeated) of `frames` samples.
fn fit(audio: &mut Planar, channels: usize, frames: usize) {
    audio.truncate(channels);
    while audio.len() < channels {
        audio.push(audio.last().cloned().unwrap_or_default());
    }
    for lane in audio {
        lane.resize(frames, 0.0);
    }
}

// ------------------------------------------------------------------------------ app's stems

/// The separated stems of a case under the names, and with the changes, with which the app
/// hands them to the analysis: made to add up to the mix, and with drum parts (when they are
/// there) in place of the drums stem. The app asks its drum model for kick, snare, hat, clap
/// and percussion; hat is the cymbals above 4.2 kHz, the clap a band of the snare that is
/// added to the snare again, percussion the toms. The folder may hold the drum model's own parts
/// (hat and clap are then made here), the parts the app asks for, or the finished layers, told
/// by a file `hihat`. `HYP_LAYER_KIT` names another folder of the case, whose parts (kick,
/// snare, hihat, cymbals, toms) are used as they are.
fn app_stems(case: &Case, mix: &Planar, rate: u32) -> Result<LayerStems, String> {
    let (channels, frames) = (mix.len(), mix.first().map_or(0, Vec::len));
    let read = |path: &Path| -> Result<Planar, String> {
        let (mut audio, r) = read_wav(path)?;
        if r != rate {
            return Err(format!("{}: {r} Hz, the mix has {rate}", path.display()));
        }
        fit(&mut audio, channels, frames);
        Ok(audio)
    };
    let find = |folder: &str, names: &[&str]| -> Option<PathBuf> {
        names
            .iter()
            .map(|n| case.folder.join(folder).join(format!("{n}.wav")))
            .find(|p| p.is_file())
    };

    let mut stems: Truth = Vec::new();
    for name in ["drums", "bass", "other", "vocals", "guitar", "piano"] {
        match find("demucs", &[name]) {
            Some(path) => stems.push((name.to_owned(), read(&path)?)),
            None => println!("M|stems|{}|no separated stem {name}", case.id),
        }
    }
    if stems.is_empty() {
        return Err("no separated stems".into());
    }
    let mut left = mix.clone();
    for (_, audio) in &stems {
        add(&mut left, audio, -1.0);
    }
    let missed = ratio_db(energy(&left), energy(mix));
    make_consistent(&mut stems, mix);

    // Files with the analysis' own name for the hats are finished layers: nothing to add.
    let finished = find("drumsep", &["hihat"]).is_some();
    let mut kit: Truth = Vec::new();
    if let Some(folder) = setting("HYP_LAYER_KIT") {
        for name in ["kick", "snare", "hihat", "cymbals", "toms"] {
            if let Some(path) = find(&folder, &[name]) {
                kit.push((name.to_owned(), read(&path)?));
            }
        }
    } else {
        if let Some(path) = find("drumsep", &["kick"]) {
            kit.push(("kick".into(), read(&path)?));
        }
        if let Some(path) = find("drumsep", &["snare"]) {
            let mut snare = read(&path)?;
            if !finished {
                let clap = match find("drumsep", &["clap"]) {
                    Some(path) => read(&path)?,
                    None => band(&snare, rate, 900.0, 9000.0)?,
                };
                add(&mut snare, &clap, 1.0);
            }
            kit.push(("snare".into(), snare));
        }
        if let Some(path) = find("drumsep", &["hihat", "hat"]) {
            kit.push(("hihat".into(), read(&path)?));
        } else if let Some(path) = find("drumsep", &["cymbals"]) {
            let hat = band(&read(&path)?, rate, 4200.0, f64::from(rate) * 0.49)?;
            kit.push(("hihat".into(), hat));
        }
        if let Some(path) = find("drumsep", &["percussion", "toms"]) {
            kit.push(("toms".into(), read(&path)?));
        }
    }
    let mut engine_name = String::from("HT-Demucs 6-stem");
    if !kit.is_empty() {
        engine_name.push_str(" + DrumSep");
        stems.retain(|(name, _)| name != "drums");
        stems.extend(kit);
    }
    let names: Vec<&str> = stems.iter().map(|(n, _)| n.as_str()).collect();
    println!(
        "M|stems|{}|{}|the files miss the mix by {missed:.1} dB",
        case.id,
        names.join("+")
    );
    Ok(LayerStems {
        stems: stems.into_iter().map(|(n, a)| (n, Arc::new(a))).collect(),
        engine_name,
    })
}

/// Hands what the stems miss of the mix back to them, by the share each has of the energy
/// around that moment (the app's separator does this; stems that add up stay as they are).
fn make_consistent(stems: &mut Truth, mix: &Planar) {
    const BLOCK: usize = 1024;
    let count = stems.len();
    for (c, lane) in mix.iter().enumerate() {
        let blocks = lane.len().div_ceil(BLOCK);
        let shares: Vec<Vec<f32>> = (0..blocks)
            .map(|b| {
                let range = b * BLOCK..((b + 1) * BLOCK).min(lane.len());
                let each: Vec<f64> = stems
                    .iter()
                    .map(|(_, s)| {
                        s[c][range.clone()]
                            .iter()
                            .map(|v| f64::from(*v).powi(2))
                            .sum()
                    })
                    .collect();
                let all: f64 = each.iter().sum();
                each.iter()
                    .map(|e| {
                        if all > 0.0 {
                            (e / all) as f32
                        } else {
                            1.0 / count as f32
                        }
                    })
                    .collect()
            })
            .collect();
        for (i, &wanted) in lane.iter().enumerate() {
            let pos = i.saturating_sub(BLOCK / 2);
            let b0 = pos / BLOCK;
            let b1 = (b0 + 1).min(blocks - 1);
            let t = if i < BLOCK / 2 || b0 == b1 {
                0.0
            } else {
                (pos - b0 * BLOCK) as f32 / BLOCK as f32
            };
            let left = wanted - stems.iter().map(|(_, s)| s[c][i]).sum::<f32>();
            for (k, (_, s)) in stems.iter_mut().enumerate() {
                s[c][i] += left * (shares[b0][k] * (1.0 - t) + shares[b1][k] * t);
            }
        }
    }
}

/// `audio` with only the spectrum between `low` and `high` Hz kept.
fn band(audio: &Planar, rate: u32, low: f64, high: f64) -> Result<Planar, String> {
    let layout = StftLayout::for_resolution(11, 8, EditWindow::Hann);
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    process_frames(&input, &layout, &mut Job::new(), |_, _, bins| {
        for (k, bin) in bins.iter_mut().enumerate() {
            let hz = layout.bin_hz(k, f64::from(rate));
            if hz < low || hz > high {
                *bin = Complex32::new(0.0, 0.0);
            }
        }
    })
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------------- measure

/// The class a layer says it is.
fn predicted(layer: &SoundLayer) -> &'static str {
    match layer.kind {
        LayerKind::Vocal | LayerKind::Tag => "vocal",
        LayerKind::Drums => "drums",
        LayerKind::Bass => "bass",
        LayerKind::Instrument | LayerKind::Music => match layer.instrument.as_str() {
            "Guitar" => "guitar",
            "Piano" => "piano",
            "Melody" => "melody",
            "Pad" => "pad",
            _ => "other",
        },
    }
}

/// Every layer, the rest, and the layers of each predicted class together.
fn targets_of(a: &LayerAnalysis) -> Vec<Target> {
    let mut targets: Vec<Target> = (0..a.layers.len())
        .map(|i| Target {
            row: "E",
            label: i.to_string(),
            members: vec![i],
            rest: false,
        })
        .collect();
    targets.push(Target {
        row: "E",
        label: "rest".into(),
        members: Vec::new(),
        rest: true,
    });
    for class in CLASSES {
        let members: Vec<usize> = (0..a.layers.len())
            .filter(|&i| predicted(&a.layers[i]) == class)
            .collect();
        if !members.is_empty() {
            targets.push(Target {
                row: "C",
                label: class.into(),
                members,
                rest: false,
            });
        }
    }
    targets
}

/// The sound of `target` out of the rendered `parts`.
fn gather(parts: &LayerParts, target: &Target) -> Planar {
    if target.rest {
        return parts.rest.clone();
    }
    let mut members = target.members.iter().map(|&i| &parts.parts[i]);
    let mut out = members.next().cloned().unwrap_or_default();
    for p in members {
        add(&mut out, p, 1.0);
    }
    out
}

/// Whether `target` is nothing but masks on the input, so that a true stem sent through the
/// analysis gives exactly its part. The rest is not once a layer is a piece of a separated
/// stem: such pieces are taken out of the rest whatever the input is.
fn is_mask_of_input(a: &LayerAnalysis, target: &Target) -> bool {
    if target.rest {
        !a.uses_stems()
    } else {
        target.members.iter().all(|&i| a.layers[i].stem.is_none())
    }
}

/// All rows of a case but the first. `rate_ms`: sample rate and analysis time.
fn measure(
    case: &Case,
    truth: &Truth,
    mix: &Planar,
    a: &LayerAnalysis,
    rate_ms: (f64, f64),
    wav: Option<&Path>,
) -> Result<Vec<String>, SpectralError> {
    let id = &case.id;
    let mut rows: Vec<String> = a
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| layer_row(id, i, l))
        .collect();
    let parts = render_layer_parts(mix, 0, a, &mut Job::new())?;
    if let Some(folder) = wav {
        write_layers(folder, a, &parts, rate_ms.0);
    }
    let targets = targets_of(a);
    let sounds: Vec<Planar> = targets.iter().map(|t| gather(&parts, t)).collect();

    // What is left of the mix without the layers and the rest.
    let mut left = mix.clone();
    add(&mut left, &parts.rest, -1.0);
    for p in &parts.parts {
        add(&mut left, p, -1.0);
    }
    let null = ratio_db(energy(&left), energy(mix));
    if !null.is_finite() || sounds.iter().any(|s| !energy(s).is_finite()) {
        println!("M|{id}|a layer has samples that are not numbers");
    }
    drop(parts);

    let stems: Vec<&Planar> = truth.iter().map(|(_, s)| s).collect();
    for (j, (class, stem)) in truth.iter().enumerate() {
        rows.push(format!("T\t{id}\t{j}\t{class}\t{:.6e}", energy(stem)));
    }
    if !truth.is_empty() {
        let exact = through_masks(&stems, a, &targets, &sounds)?;
        let fitted = estimate(&sounds, &stems, rate_ms.0)?;
        for (t, target) in targets.iter().enumerate() {
            let masks = is_mask_of_input(a, target);
            let share = if masks { &exact[t] } else { &fitted[t] };
            for (j, (class, _)) in truth.iter().enumerate() {
                let (row, label) = (target.row, &target.label);
                rows.push(format!(
                    "{row}\t{id}\t{label}\t{j}\t{class}\t{:.6e}",
                    share.parts[j]
                ));
                if masks && row == "C" {
                    rows.push(format!(
                        "V\t{id}\t{label}\t{j}\t{class}\t{:.6e}",
                        fitted[t].parts[j]
                    ));
                }
            }
            if target.rest || target.row == "C" {
                rows.push(format!(
                    "A\t{id}\t{}\t{:.6e}\t{:.6e}",
                    target.label,
                    energy(&sounds[t]),
                    share.unexplained
                ));
            }
        }
    } else {
        for (target, sound) in targets.iter().zip(&sounds) {
            if target.rest || target.row == "C" {
                rows.push(format!(
                    "A\t{id}\t{}\t{:.6e}\tnan",
                    target.label,
                    energy(sound)
                ));
            }
        }
    }
    rows.push(format!("A\t{id}\tmix\t{:.6e}\t0", energy(mix)));
    rows.extend(class_rows(id, truth, mix, &targets, &sounds));
    rows.push(format!(
        "N\t{id}\t{null:.2}\t{:.1}\t{}",
        rate_ms.1,
        a.layers.len()
    ));
    Ok(rows)
}

/// The `L` row of a layer.
fn layer_row(id: &str, index: usize, l: &SoundLayer) -> String {
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    format!(
        "L\t{id}\t{index}\t{:?}\t{}\t{}\t{}\t{}\t{:.3}\t{:.2}\t{:.3}\t{:.3}",
        l.kind,
        clean(&l.instrument),
        clean(&l.role),
        clean(&l.voice_type),
        clean(&l.name),
        l.confidence,
        l.level_db,
        l.pan,
        l.active_seconds
    )
}

/// The `G` rows: every true class against the raw mix and against the layers called so.
fn class_rows(
    id: &str,
    truth: &Truth,
    mix: &Planar,
    targets: &[Target],
    sounds: &[Planar],
) -> Vec<String> {
    let mut classes: Vec<&str> = Vec::new();
    for (class, _) in truth {
        if !classes.contains(&class.as_str()) {
            classes.push(class);
        }
    }
    classes
        .into_iter()
        .map(|class| {
            let mut own = truth.iter().filter(|(c, _)| c == class).map(|(_, s)| s);
            let mut reference = own.next().cloned().unwrap_or_default();
            for s in own {
                add(&mut reference, s, 1.0);
            }
            let raw = si_sdr(&reference, mix);
            let group = targets
                .iter()
                .zip(sounds)
                .find(|(t, _)| t.row == "C" && t.label == class)
                .map_or_else(
                    || "nan".to_owned(),
                    |(_, sound)| format!("{:.2}", si_sdr(&reference, sound)),
                );
            format!("G\t{id}\t{class}\t{raw:.2}\t{group}")
        })
        .collect()
}

/// Every true stem alone through the masks of the analysis. Exact for the targets that are
/// masks on the input ([`is_mask_of_input`]), without meaning for the others.
fn through_masks(
    stems: &[&Planar],
    a: &LayerAnalysis,
    targets: &[Target],
    sounds: &[Planar],
) -> Result<Vec<Share>, SpectralError> {
    let mut left: Vec<Planar> = sounds.to_vec();
    let mut shares: Vec<Vec<f64>> = vec![Vec::new(); targets.len()];
    for stem in stems {
        let parts = render_layer_parts(stem, 0, a, &mut Job::new())?;
        for ((target, share), rest) in targets.iter().zip(&mut shares).zip(&mut left) {
            let piece = gather(&parts, target);
            share.push(energy(&piece));
            add(rest, &piece, -1.0);
        }
    }
    Ok(shares
        .into_iter()
        .zip(&left)
        .map(|(parts, rest)| Share {
            parts,
            unexplained: energy(rest),
        })
        .collect())
}

/// Frames per block of [`estimate`] (0.37 s at 44.1 kHz).
const FIT_FRAMES: usize = 32;

/// Frequency bands of [`estimate`]: 100 Hz wide, above 500 Hz a fifth of their frequency.
fn fit_bands(layout: &StftLayout, sr: f64) -> Vec<Range<usize>> {
    let mut bands = Vec::new();
    let mut from = 0;
    while from < layout.bins() {
        let low = layout.bin_hz(from, sr);
        let high = low + (0.2 * low).max(100.0);
        let mut to = from + 1;
        while to < layout.bins() && layout.bin_hz(to, sr) < high {
            to += 1;
        }
        bands.push(from..to);
        from = to;
    }
    bands
}

/// Real part of the inner product of two runs of bins.
fn dot(a: &[Complex32], b: &[Complex32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| f64::from(x.re) * f64::from(y.re) + f64::from(x.im) * f64::from(y.im))
        .sum()
}

/// The parts of the true `stems` in each of `sounds`, by least squares: in every band and time
/// block a sound is taken as a sum of the stems with one gain each, over both channels. A part
/// is its stem at that gain; what the sum does not reach is unexplained.
///
/// Two stems that move alike inside a block cannot be told apart, and a little of an unrelated
/// error always fits some stem by chance.
fn estimate(sounds: &[Planar], stems: &[&Planar], sr: f64) -> Result<Vec<Share>, SpectralError> {
    let layout = StftLayout::for_resolution(11, 4, EditWindow::Hann);
    let mut stft = OfflineStft::new(layout)?;
    let bands = fit_bands(&layout, sr);
    let (n, m) = (stems.len(), sounds.len());
    let channels = stems.first().map_or(0, |s| s.len());
    let len = stems.first().and_then(|s| s.first()).map_or(0, Vec::len);
    let frames = layout.num_frames(len);
    let all: Vec<&Planar> = stems.iter().copied().chain(sounds).collect();
    let mut spectra = vec![vec![Complex32::new(0.0, 0.0); layout.bins()]; n + m];

    let mut stem_power = vec![0f64; n];
    let mut sound_power = vec![0f64; m];
    let mut found = vec![vec![0f64; n]; m];
    let mut missing = vec![0f64; m];
    for first in (0..frames).step_by(FIT_FRAMES) {
        let mut gram = vec![vec![0f64; n * n]; bands.len()];
        let mut cross = vec![vec![0f64; m * n]; bands.len()];
        let mut power = vec![vec![0f64; m]; bands.len()];
        for frame in first..(first + FIT_FRAMES).min(frames) {
            for ch in 0..channels {
                for (audio, spectrum) in all.iter().zip(&mut spectra) {
                    let lane: &[f32] = audio.get(ch).map_or(&[], Vec::as_slice);
                    stft.forward(lane, layout.frame_start(frame), spectrum);
                }
                let (of_stems, of_sounds) = spectra.split_at(n);
                for (b, bins) in bands.iter().enumerate() {
                    for (j, x) in of_stems.iter().enumerate() {
                        let x = &x[bins.clone()];
                        for (k, y) in of_stems.iter().enumerate() {
                            gram[b][j * n + k] += dot(x, &y[bins.clone()]);
                        }
                        for (t, y) in of_sounds.iter().enumerate() {
                            cross[b][t * n + j] += dot(x, &y[bins.clone()]);
                        }
                    }
                    for (t, y) in of_sounds.iter().enumerate() {
                        let y = &y[bins.clone()];
                        power[b][t] += dot(y, y);
                    }
                }
            }
        }
        for ((g, c), p) in gram.iter().zip(&cross).zip(&power) {
            for (j, total) in stem_power.iter_mut().enumerate() {
                *total += g[j * n + j];
            }
            for (t, &whole) in p.iter().enumerate() {
                let wanted = &c[t * n..(t + 1) * n];
                let gains = fit_gains(g, wanted);
                // |y - sum of parts|^2 = |y|^2 - 2 gains.wanted + gains.G.gains
                let mut miss = whole;
                for (j, (&x, &w)) in gains.iter().zip(wanted).enumerate() {
                    found[t][j] += x * x * g[j * n + j];
                    let reach: f64 = gains.iter().zip(&g[j * n..]).map(|(y, q)| y * q).sum();
                    miss += x * (reach - 2.0 * w);
                }
                missing[t] += miss.max(0.0);
                sound_power[t] += whole;
            }
        }
    }

    // From spectra to samples through the known energy of each sound.
    let level: Vec<f64> = stems
        .iter()
        .zip(&stem_power)
        .map(|(s, &p)| if p > 0.0 { energy(s) / p } else { 0.0 })
        .collect();
    Ok(sounds
        .iter()
        .enumerate()
        .map(|(t, sound)| Share {
            parts: found[t].iter().zip(&level).map(|(e, l)| e * l).collect(),
            unexplained: if sound_power[t] > 0.0 {
                missing[t] / sound_power[t] * energy(sound)
            } else {
                0.0
            },
        })
        .collect())
}

/// Gains `x` that bring `gram * x` closest to `wanted`, each within -2..2 so that a stem that
/// is nearly silent or nearly the copy of another one cannot run away.
fn fit_gains(gram: &[f64], wanted: &[f64]) -> Vec<f64> {
    let n = wanted.len();
    let top = (0..n).map(|j| gram[j * n + j]).fold(0.0, f64::max);
    let mut x = vec![0f64; n];
    for _ in 0..200 {
        let mut moved = 0f64;
        for (j, &w) in wanted.iter().enumerate() {
            let own = gram[j * n + j];
            if own <= 1e-9 * top {
                continue;
            }
            let row = &gram[j * n..(j + 1) * n];
            let reach: f64 = row.iter().zip(&x).map(|(g, y)| g * y).sum();
            let next = ((w - reach + own * x[j]) / (own + 1e-6 * top)).clamp(-2.0, 2.0);
            moved = moved.max((next - x[j]).abs());
            x[j] = next;
        }
        if moved < 1e-4 {
            break;
        }
    }
    x
}

/// `into += gain * from`.
fn add(into: &mut Planar, from: &Planar, gain: f32) {
    for (a, b) in into.iter_mut().zip(from) {
        for (x, y) in a.iter_mut().zip(b) {
            *x += gain * y;
        }
    }
}

/// Sum of the squared samples of all channels.
fn energy(audio: &Planar) -> f64 {
    audio.iter().flatten().map(|v| f64::from(*v).powi(2)).sum()
}

/// `a` over `b` (energies) in dB, clamped to +-120; two silences give 0.
fn ratio_db(a: f64, b: f64) -> f64 {
    (10.0 * ((a + 1e-20) / (b + 1e-20)).log10()).clamp(-120.0, 120.0)
}

/// Scale-invariant signal-to-distortion ratio with one gain over all channels, dB.
fn si_sdr(clean: &Planar, test: &Planar) -> f64 {
    let (cc, tt) = (energy(clean), energy(test));
    let ct: f64 = clean
        .iter()
        .flatten()
        .zip(test.iter().flatten())
        .map(|(a, b)| f64::from(*a) * f64::from(*b))
        .sum();
    let target = ct * ct / cc.max(1e-20);
    ratio_db(target, (tt - target).max(0.0))
}

// -------------------------------------------------------------------------------- WAV files

/// The planar samples and the sample rate of a WAV file (32-bit float, 16 or 24-bit PCM).
fn read_wav(path: &Path) -> Result<(Planar, u32), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (audio, rate) = parse_wav(&bytes)
        .ok_or_else(|| format!("{}: not a WAV file this test can read", path.display()))?;
    if rate == 0 || audio.first().is_none_or(Vec::is_empty) {
        return Err(format!("{}: no sound in the file", path.display()));
    }
    Ok((audio, rate))
}

fn parse_wav(bytes: &[u8]) -> Option<(Planar, u32)> {
    let u16_at = |at: usize| -> Option<u16> {
        Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
    };
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    if !bytes.starts_with(b"RIFF") || !bytes.get(8..)?.starts_with(b"WAVE") {
        return None;
    }
    let mut at = 12;
    let mut format = None;
    while at + 8 <= bytes.len() {
        let size = u32_at(at + 4)? as usize;
        let body = at + 8;
        if bytes[at..].starts_with(b"fmt ") {
            let mut tag = u16_at(body)?;
            if tag == 0xFFFE {
                // The extensible form keeps the real tag further on.
                tag = u16_at(body + 24)?;
            }
            let channels = usize::from(u16_at(body + 2)?);
            format = Some((tag, channels, u32_at(body + 4)?, u16_at(body + 14)?));
        } else if bytes[at..].starts_with(b"data") {
            let (tag, channels, rate, bits) = format?;
            let data = &bytes[body..(body + size).min(bytes.len())];
            return Some((decode(data, tag, channels, bits)?, rate));
        }
        at = body + size + size % 2;
    }
    None
}

fn decode(data: &[u8], tag: u16, channels: usize, bits: u16) -> Option<Planar> {
    let sample: fn(&[u8]) -> f32 = match (tag, bits) {
        (3, 32) => |b: &[u8]| f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        (1, 16) => |b: &[u8]| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0,
        (1, 24) => |b: &[u8]| {
            // In the upper three bytes, so that the sign is right.
            i32::from_le_bytes([0, b[0], b[1], b[2]]) as f32 / 2_147_483_648.0
        },
        _ => return None,
    };
    if channels == 0 {
        return None;
    }
    let width = usize::from(bits / 8);
    Some(
        (0..channels)
            .map(|c| {
                data.chunks_exact(width * channels)
                    .map(|frame| sample(&frame[c * width..]))
                    .collect()
            })
            .collect(),
    )
}

/// `audio` as a 32-bit float WAV file.
fn wav_bytes(audio: &Planar, sr: f64) -> Vec<u8> {
    let channels = audio.len().max(1) as u32;
    let frames = audio.iter().map(Vec::len).max().unwrap_or(0);
    let rate = sr.round() as u32;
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

/// `name` with only letters, digits and `-` kept, the rest as `_`.
fn file_name(name: &str) -> String {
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

/// Every layer of the mix, and the rest, as a file of its own.
fn write_layers(folder: &Path, a: &LayerAnalysis, parts: &LayerParts, sr: f64) {
    let names = a.layers.iter().map(|l| l.name.as_str());
    let sounds = parts.parts.iter().chain([&parts.rest]);
    for (i, (name, sound)) in names.chain(["rest"]).zip(sounds).enumerate() {
        let path = folder.join(format!("{i:02}_{}.wav", file_name(name)));
        let written = std::fs::create_dir_all(folder)
            .and_then(|()| std::fs::write(&path, wav_bytes(sound, sr)));
        if let Err(e) = written {
            println!("M|cannot write {}: {e}", path.display());
        }
    }
}
