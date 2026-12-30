//! Smart Match on whole pairs of sound files, run the way the Smart Match window runs it with
//! its default ticks (arrangement, rhythm, pitch and level on, shift left to the key fit), and
//! its analysis on many single sounds. Nothing is asserted: the results are written to disk for
//! a person or a script of your own to judge.
//!
//! Run one of them with
//! `cargo test --release -p hyperion-dsp --test smart_match_pairs -- <name> --exact --ignored --nocapture`.
//!
//! `smart_match_pairs`:
//!
//! - `HYP_SM_SET`: folder with `match.tsv` (tab separated, columns `id`, `ref` and `clip`; the
//!   two files are WAVs relative to that folder or absolute).
//! - `HYP_SM_OUT`: folder for the results.
//! - `HYP_SM_ONLY`: only these ids, comma separated.
//! - `HYP_SM_THREADS`: pairs run side by side (1; more than 1 makes the times unreliable).
//!
//! Per pair it writes
//!
//! - `<id>.wav`: the finished result as 32-bit float (the window writes the same samples as
//!   24 bit).
//! - `<id>.map.tsv`: `out_s`, `clip_s`: which clip second is heard at which output second,
//!   linear between rows, two rows with one `out_s` at a cut, `nan` where the clip is silent.
//! - `<id>.layers.tsv`: the level of each layer from `out_s` on (harmonic low, mid, high, then
//!   percussive low, mid, high; 1 is as the clip plays it).
//! - `<id>.info.tsv`: `name`, `value`: what the analysis found, what was applied, the engine's
//!   own figures (`engine_`), the texts of the window's cards (`message_`) and the times (`ms_`).
//!
//! `analysis_of_sounds`, for rules that are judged on many short or odd sounds:
//!
//! - `HYP_SM_SOUNDS`: a tab separated list without a header: a name, the sample rate, the tempo
//!   hint (0: none) and a file of raw little-endian 32-bit floats, one channel.
//! - `HYP_SM_OUT`: folder for `analysis.tsv`, one row per sound with the columns of its header.
//! - `HYP_SM_THREADS`: as above.
#![allow(
    clippy::print_stdout,
    reason = "one line per pair is the progress report of these benches"
)]

use std::fmt::{Display, Write as _};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use hyperion_dsp::smartwarp::{
    Analysis, MatchOptions, MatchPlan, PitchSkip, Placement, TimeMap, analyse, analyse_mono,
    match_arrangement, quality,
};
use hyperion_testkit::wav::{read_file, write_f32_file};

/// One row of `match.tsv`.
struct Pair {
    id: String,
    reference: PathBuf,
    clip: PathBuf,
}

/// The rows of an `info.tsv`.
#[derive(Default)]
struct Info {
    rows: Vec<(String, String)>,
}

impl Info {
    fn put(&mut self, name: &str, value: impl Display) {
        let value = value.to_string().replace(['\t', '\r', '\n'], " | ");
        self.rows.push((name.to_owned(), value));
    }

    fn number(&mut self, name: &str, value: f64) {
        self.put(name, format!("{value:.6}"));
    }

    fn get(&self, name: &str) -> &str {
        self.rows
            .iter()
            .find(|(n, _)| n == name)
            .map_or("-", |(_, v)| v)
    }

    fn text(&self) -> String {
        let mut text = String::new();
        for (name, value) in &self.rows {
            text.push_str(name);
            text.push('\t');
            text.push_str(value);
            text.push('\n');
        }
        text
    }
}

#[test]
#[ignore = "needs the pairs in HYP_SM_SET and writes to HYP_SM_OUT"]
fn smart_match_pairs() {
    let (set, out) = (path_in("HYP_SM_SET"), path_in("HYP_SM_OUT"));
    fs::create_dir_all(&out).expect("the output folder can be made");
    let mut pairs = read_pairs(&set).expect("match.tsv can be read");
    if let Ok(only) = std::env::var("HYP_SM_ONLY") {
        let wanted: Vec<&str> = only
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .collect();
        if !wanted.is_empty() {
            pairs.retain(|p| wanted.contains(&p.id.as_str()));
        }
    }
    side_by_side(&pairs, |pair| println!("{}", run_pair(pair, &out)));
}

#[test]
#[ignore = "needs the list of sounds in HYP_SM_SOUNDS and writes to HYP_SM_OUT"]
fn analysis_of_sounds() {
    let (list, out) = (path_in("HYP_SM_SOUNDS"), path_in("HYP_SM_OUT"));
    let list = fs::read_to_string(list).expect("the list of sounds can be read");
    let sounds: Vec<&str> = list.lines().filter(|l| !l.trim().is_empty()).collect();
    let started = Instant::now();
    let rows = side_by_side(&sounds, |line| analysis_row(line));
    println!(
        "{} sounds in {:.1} s",
        rows.len(),
        started.elapsed().as_secs_f64()
    );
    let mut text = String::from(
        "name\tbpm\tconfidence\tdownbeat\tdownbeat_scores\tpercussive_ratio\t\
         tonal_strength\tkey\tms\tbeats\tonsets\tonset_clarity\tno_beat\t\
         onset_strength\tthrees\n",
    );
    for row in rows {
        text.push_str(&row);
        text.push('\n');
    }
    fs::create_dir_all(&out).expect("the output folder can be made");
    fs::write(out.join("analysis.tsv"), text).expect("analysis.tsv can be written");
}

/// What the analysis finds in the sound of one line of the list.
fn analysis_row(line: &str) -> String {
    let cells: Vec<&str> = line.split('\t').map(str::trim).collect();
    let &[name, rate, hint, file] = cells.as_slice() else {
        panic!("a sound needs a name, a rate, a hint and a file: {line}");
    };
    let number = |cell: &str| {
        cell.parse::<f64>()
            .unwrap_or_else(|e| panic!("{line}: {e}"))
    };
    let bytes = fs::read(file).unwrap_or_else(|e| panic!("{file}: {e}"));
    let (samples, _) = bytes.as_chunks::<4>();
    let samples: Vec<f32> = samples.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let started = Instant::now();
    let a = analyse_mono(&samples, number(rate), number(hint));
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let numbers = |of: &[f32]| -> Vec<f64> { of.iter().map(|&v| f64::from(v)).collect() };
    format!(
        "{name}\t{:.6}\t{:.4}\t{}\t{}\t{:.4}\t{:.4}\t{}\t{ms:.1}\t{}\t{}\t{}\t{}\t{}\t{:.4}",
        a.tempo_bpm,
        a.tempo_confidence,
        a.downbeat_phase,
        list(&a.downbeat_scores, 5),
        a.percussive_ratio,
        a.tonal_strength,
        a.key_name(),
        list(&a.beats, 6),
        list(&a.onsets, 6),
        list(&numbers(&a.onset_clarity), 4),
        a.no_beat,
        list(&numbers(&a.onset_strength), 4),
        a.threes.unwrap_or(f64::NAN)
    )
}

/// Numbers with commas between them.
fn list(values: &[f64], digits: usize) -> String {
    let values: Vec<String> = values.iter().map(|v| format!("{v:.digits$}")).collect();
    values.join(",")
}

/// The path in an environment variable that has to be set.
fn path_in(name: &str) -> PathBuf {
    PathBuf::from(std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set")))
}

/// Runs `work` on every item, `HYP_SM_THREADS` side by side; the results in the items' order.
fn side_by_side<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::env::var("HYP_SM_THREADS")
        .ok()
        .and_then(|n| n.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 32);
    let next = AtomicUsize::new(0);
    let worker = || {
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(i) else {
                return done;
            };
            done.push((i, work(item)));
        }
    };
    let mut done: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(worker)).collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_else(|panic| resume_unwind(panic)))
            .collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, result)| result).collect()
}

/// The pairs of `match.tsv` in `set`.
fn read_pairs(set: &Path) -> Result<Vec<Pair>, String> {
    let path = set.join("match.tsv");
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut lines = text.lines();
    let header: Vec<&str> = lines
        .next()
        .unwrap_or_default()
        .split('\t')
        .map(str::trim)
        .collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .ok_or_else(|| format!("match.tsv has no column {name}"))
    };
    let (id, reference, clip) = (column("id")?, column("ref")?, column("clip")?);
    let mut pairs = Vec::new();
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let cells: Vec<&str> = line.split('\t').map(str::trim).collect();
        let cell = |i: usize| {
            cells
                .get(i)
                .copied()
                .filter(|c| !c.is_empty())
                .ok_or_else(|| format!("match.tsv has a row that is too short: {line}"))
        };
        pairs.push(Pair {
            id: cell(id)?.to_owned(),
            reference: set.join(cell(reference)?),
            clip: set.join(cell(clip)?),
        });
    }
    Ok(pairs)
}

/// Runs one pair, writes its files and returns the line to print.
fn run_pair(pair: &Pair, out: &Path) -> String {
    for end in ["wav", "map.tsv", "layers.tsv", "info.tsv"] {
        // A result of an earlier run must not pass for this one.
        let _ = fs::remove_file(out.join(format!("{}.{end}", pair.id)));
    }
    let mut info = Info::default();
    let mut error = catch_unwind(AssertUnwindSafe(|| match_pair(pair, out, &mut info)))
        .unwrap_or_else(|_| Err("the engine panicked".to_owned()))
        .err()
        .unwrap_or_default();
    info.put("error", &error);
    if !error.is_empty() {
        info.put("message_error", &error);
    }
    let path = out.join(format!("{}.info.tsv", pair.id));
    if let Err(e) = fs::write(&path, info.text()) {
        error = format!("{error} {}: {e}", path.display());
    }
    let short = |name: &str| {
        info.get(name)
            .parse::<f64>()
            .map_or_else(|_| "-".to_owned(), |v| format!("{v:.1}"))
    };
    format!(
        "{:<24} bpm {} <- {}  key {} {} <- {} {}  shift {} st {} c {}  cuts {}  ms {}+{}+{}  {}",
        pair.id,
        short("ref_bpm"),
        short("clip_bpm"),
        info.get("ref_key"),
        info.get("ref_mode"),
        info.get("clip_key"),
        info.get("clip_mode"),
        info.get("semitones"),
        short("cents"),
        info.get("pitch_skip"),
        info.get("engine_edits"),
        info.get("ms_analyse_ref"),
        info.get("ms_analyse_clip"),
        info.get("ms_match"),
        error
    )
}

/// Matches the clip of `pair` onto its reference, writes the result, the time map and the layer
/// levels, and fills `info`.
fn match_pair(pair: &Pair, out: &Path, info: &mut Info) -> Result<(), String> {
    let load = |path: &Path| read_file(path).map_err(|e| format!("{}: {e}", path.display()));
    let (reference, clip) = (load(&pair.reference)?, load(&pair.clip)?);
    let (ref_rate, rate) = (
        f64::from(reference.sample_rate),
        f64::from(clip.sample_rate),
    );
    let (ref_slices, slices) = (reference.as_slices(), clip.as_slices());

    let place = Placement::default();
    let started = Instant::now();
    let ref_analysis = analyse(&ref_slices, ref_rate, 0.0);
    info.put("ms_analyse_ref", started.elapsed().as_millis());
    let started = Instant::now();
    let clip_analysis = analyse(&slices, rate, 0.0);
    info.put("ms_analyse_clip", started.elapsed().as_millis());
    put_analysis(info, "ref", &ref_analysis);
    put_analysis(info, "clip", &clip_analysis);

    let options = MatchOptions {
        rhythm: true,
        pitch: true,
        level: true,
        pitch_manual: None,
        ..MatchOptions::default()
    };
    let started = Instant::now();
    let matched = match_arrangement(
        &ref_slices,
        ref_rate,
        &ref_analysis,
        &place,
        &slices,
        rate,
        &clip_analysis,
        &options,
    )
    .map_err(|e| format!("Smart Match could not finish: {e}"))?;
    info.put("ms_match", started.elapsed().as_millis());

    let audio: Vec<&[f32]> = matched.audio.iter().map(Vec::as_slice).collect();
    let frames = audio.first().map_or(0, |c| c.len());
    if frames == 0 {
        return Err("Smart Match could not finish: the result is empty".to_owned());
    }
    info.put("sample_rate", clip.sample_rate);
    put_plan(info, &matched.plan);
    put_messages(info, &matched.plan);
    if let Some(lines) = quality::BeatLines::of(&ref_analysis) {
        let mut on_beat = |name: &str, channels: &[&[f32]], start: f64| {
            let channels: Vec<Vec<f32>> = channels.iter().map(|c| c.to_vec()).collect();
            let hits: Vec<f64> = quality::hits(&quality::mono(&channels), rate)
                .iter()
                .map(|t| start + t)
                .collect();
            info.number(name, lines.share(&hits).unwrap_or(f64::NAN));
        };
        on_beat("hits_on_beat_reference", &ref_slices, 0.0);
        on_beat("hits_on_beat_before", &slices, 0.0);
        on_beat("hits_on_beat_after", &audio, matched.plan.new_start_seconds);
    }

    let failed = |e: std::io::Error| format!("the result could not be written: {e}");
    let file = |end: &str| out.join(format!("{}.{end}", pair.id));
    write_f32_file(&file("wav"), &audio, clip.sample_rate).map_err(failed)?;
    #[allow(clippy::cast_precision_loss, reason = "a length in samples")]
    let (seconds, clip_seconds) = (frames as f64 / rate, clip.frames() as f64 / rate);
    let mut text = String::from("out_s\tclip_s\n");
    for (out_s, clip_s) in map_rows(&matched.plan, clip_seconds, seconds) {
        if clip_s.is_nan() {
            let _ = writeln!(text, "{out_s:.7}\tnan");
        } else {
            let _ = writeln!(text, "{out_s:.7}\t{clip_s:.7}");
        }
    }
    fs::write(file("map.tsv"), text).map_err(failed)?;
    let mut text = String::from("out_s\th_low\th_mid\th_high\tp_low\tp_mid\tp_high\n");
    for layer in &matched.plan.layers {
        let _ = write!(text, "{:.6}", layer.heard_start);
        for gain in layer.gain {
            let _ = write!(text, "\t{gain:.4}");
        }
        text.push('\n');
    }
    fs::write(file("layers.tsv"), text).map_err(failed)
}

/// The time map of the rendered audio, `seconds` long: `(out_s, clip_s)` in output order.
fn map_rows(plan: &MatchPlan, clip_seconds: f64, seconds: f64) -> Vec<(f64, f64)> {
    let mut rows = Vec::new();
    if plan.pieces.is_empty() {
        add_piece(&mut rows, &plan.time_map(), clip_seconds, 0.0, seconds);
    }
    for (k, piece) in plan.pieces.iter().enumerate() {
        // The renderer runs the first piece from the start and the last one to the end; between
        // two pieces the cross-fade is centred on the start of the later one.
        let from = if k == 0 { 0.0 } else { piece.heard_from };
        let to = plan
            .pieces
            .get(k + 1)
            .map_or(seconds, |later| later.heard_from)
            .min(seconds);
        if piece.silent {
            if to > from {
                add_row(&mut rows, from, f64::NAN);
                add_row(&mut rows, to, f64::NAN);
            }
        } else {
            let map = TimeMap::new(piece.anchors.clone());
            add_piece(&mut rows, &map, clip_seconds, from, to);
        }
    }
    rows
}

/// The rows of `map` over the output seconds `from..to`; silent before and after the clip.
fn add_piece(rows: &mut Vec<(f64, f64)>, map: &TimeMap, clip_seconds: f64, from: f64, to: f64) {
    if to <= from {
        return;
    }
    let mut points = vec![from, to];
    points.extend(
        map.anchors()
            .iter()
            .map(|a| a.heard)
            .chain([map.heard(0.0), map.heard(clip_seconds)])
            .filter(|h| *h > from && *h < to),
    );
    points.sort_by(f64::total_cmp);
    for ends in points.windows(2) {
        let (a, b) = (ends[0], ends[1]);
        if b <= a {
            continue;
        }
        let sounding = (0.0..=clip_seconds).contains(&map.source(f64::midpoint(a, b)));
        for at in [a, b] {
            let clip_s = if sounding { map.source(at) } else { f64::NAN };
            add_row(rows, at, clip_s);
        }
    }
}

/// Adds a row unless it repeats the last one.
fn add_row(rows: &mut Vec<(f64, f64)>, out_s: f64, clip_s: f64) {
    let repeated = rows.last().is_some_and(|&(o, c)| {
        (o - out_s).abs() < 1.0e-9
            && ((c - clip_s).abs() < 1.0e-9 || (c.is_nan() && clip_s.is_nan()))
    });
    if !repeated {
        rows.push((out_s, clip_s));
    }
}

/// What the analysis of one side found.
fn put_analysis(info: &mut Info, side: &str, a: &Analysis) {
    let mut number = |name: &str, value: f64| info.number(&format!("{side}_{name}"), value);
    number("bpm", a.tempo_bpm);
    number(
        "beat0",
        a.beats.get(a.downbeat_phase).copied().unwrap_or(f64::NAN),
    );
    number("cents", a.tuning_cents);
    info.put(&format!("{side}_key"), a.key_root);
    let mode = match (a.key_root < 0, a.key_minor) {
        (true, _) => "none",
        (false, true) => "min",
        (false, false) => "maj",
    };
    info.put(&format!("{side}_mode"), mode);
    let mut number = |name: &str, value: f64| info.number(&format!("engine_{side}_{name}"), value);
    number("tempo_confidence", f64::from(a.tempo_confidence));
    number("key_confidence", f64::from(a.key_confidence));
    number("tuning_confidence", f64::from(a.tuning_confidence));
    number("tonal_strength", f64::from(a.tonal_strength));
    number("percussive_ratio", f64::from(a.percussive_ratio));
    number("threes", a.threes.unwrap_or(f64::NAN));
    for (i, score) in a.downbeat_scores.iter().enumerate() {
        number(&format!("downbeat_score_{i}"), *score);
    }
    info.put(&format!("engine_{side}_key_used"), a.has_key());
    info.put(&format!("engine_{side}_beats_used"), a.has_reliable_beats());
    info.put(&format!("engine_{side}_onsets"), a.onsets.len());
}

/// What the plan applied and what the engine says about its result.
fn put_plan(info: &mut Info, plan: &MatchPlan) {
    info.number("out_start_s", plan.new_start_seconds);
    info.put("semitones", plan.semitones);
    info.number("cents", plan.cents);
    let skip = if plan.pitch_skip == PitchSkip::None {
        String::new()
    } else {
        format!("{:?}", plan.pitch_skip)
    };
    info.put("pitch_skip", skip);
    info.number("gain_db", plan.level_gain_db);
    for (name, value) in [
        ("tempo_factor", plan.tempo_factor),
        ("reference_bpm", plan.reference_bpm),
        ("target_bpm", plan.target_bpm),
        ("residual_before_ms", plan.residual_before_ms),
        ("residual_after_ms", plan.residual_after_ms),
        ("timing_error_before_ms", plan.timing_error_before_ms),
        ("timing_error_after_ms", plan.timing_error_after_ms),
        ("total_cents", plan.total_cents),
        ("harmony_before", plan.harmony_before),
        ("harmony_after", plan.harmony_after),
        ("unit_beats", plan.unit_beats),
        ("level_error_before_db", plan.level_error_before_db),
        ("level_error_after_db", plan.level_error_after_db),
        ("level_reference_db", plan.level_reference_db),
        ("level_result_db", plan.level_result_db),
        ("level_limiter_db", plan.level_limiter_db),
        ("output_seconds", plan.output_seconds),
        ("speed", plan.speed()),
        ("foreign_notes", plan.foreign_notes.unwrap_or(-1.0)),
    ] {
        info.number(&format!("engine_{name}"), value);
    }
    for (name, value) in [
        ("residual_hits", plan.residual_hits),
        ("refine_passes", plan.refine_passes),
        ("matched_hits", plan.matched_hits),
        ("pieces", plan.pieces.len()),
        ("edits", plan.edits),
        ("reference_bars", plan.reference_bars),
        ("target_bars", plan.target_bars),
        ("muted_drum_bars", plan.muted_drum_bars),
        ("muted_music_bars", plan.muted_music_bars),
        ("muted_bass_bars", plan.muted_bass_bars),
        ("layer_changes", plan.layer_changes),
        ("stops", plan.stops),
        ("level_passes", plan.level_passes),
    ] {
        info.put(&format!("engine_{name}"), value);
    }
    info.put("engine_misfits", format!("{:?}", plan.misfits()));
    for (name, value) in [
        ("clip_has_beat", plan.clip_has_beat),
        ("rhythm_applied", plan.rhythm_applied),
        ("pitch_applied", plan.pitch_applied),
        ("arrangement_applied", plan.arrangement_applied),
        ("key_weak", plan.key_weak),
        ("level_limited", plan.level_limited),
    ] {
        info.put(&format!("engine_{name}"), value);
    }
    info.put("engine_pitch_shift", plan.pitch_shift);
    let fit: Vec<String> = plan.pitch_fit.iter().map(|f| format!("{f:.3}")).collect();
    info.put("engine_pitch_fit", fit.join(" "));
}

/// The texts of the window's cards, and what it says about a clip that does not fit.
fn put_messages(info: &mut Info, plan: &MatchPlan) {
    let warnings: Vec<String> = plan.misfits().iter().map(ToString::to_string).collect();
    if !warnings.is_empty() {
        info.put("message_warning", warnings.join("; "));
    }
    let factor = if plan.tempo_factor > 0.0 {
        plan.tempo_factor
    } else {
        1.0
    };
    let mut tempo = format!(
        "{:.1} -> {:.1} BPM",
        plan.target_bpm * factor,
        plan.reference_bpm
    );
    if (factor - 1.0).abs() >= 1.0e-9 {
        let _ = write!(tempo, " (read as {:.1})", plan.target_bpm);
    }
    info.put("message_tempo", tempo);
    if plan.arrangement_applied {
        info.put(
            "message_arrangement",
            format!(
                "{} pieces, {} cuts, {} reference bars",
                plan.pieces.iter().filter(|p| !p.silent).count(),
                plan.edits,
                plan.reference_bars
            ),
        );
    }
    if plan.rhythm_applied {
        info.put(
            "message_hits",
            format!(
                "{:.0} -> {:.0} ms, {} hits",
                plan.timing_error_before_ms, plan.timing_error_after_ms, plan.matched_hits
            ),
        );
    }
    if let Some(card) = plan.pitch_card() {
        info.put("message_pitch", format!("{}, {}", card.value, card.detail));
    }
    if plan.level_gain_db.abs() >= 0.3 {
        let mut level = format!("{:+.1} dB", plan.level_gain_db);
        if plan.level_limited {
            level.push_str(" toward the bed, as far as it goes");
        }
        if plan.level_limiter_db >= 0.05 {
            let _ = write!(
                level,
                ", true peaks limited by {:.1} dB",
                plan.level_limiter_db
            );
        }
        info.put("message_level", level);
    }
}
