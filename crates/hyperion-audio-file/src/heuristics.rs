//! Import heuristics of HyperION 1.x: source BPM and musical key
//! detection from tags, file and folder names and the factory library index; default clip length
//! in beats with loop-length snapping; one-shot detection and the recommended stretch algorithm.
//!
//! Pure functions over strings and numbers (no I/O except [`FactoryBpmIndex::load`]). Matches
//! HyperION 1.x behaviour: the same file imports with the same tempo, key and length.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// `true` for a usable clip tempo (40..=300 BPM, finite).
pub fn is_valid_clip_tempo(bpm: f64) -> bool {
    bpm.is_finite() && (40.0..=300.0).contains(&bpm)
}

fn parse_leading_f64(s: &str) -> f64 {
    s.parse::<f64>().unwrap_or(0.0)
}

/// First number in `text` that lies in 40..=300 (one decimal point allowed per number), or 0.
pub fn first_reasonable_bpm_number(text: &str) -> f64 {
    let mut current = String::new();
    let mut has_decimal = false;
    let flush = |current: &mut String, has_decimal: &mut bool| -> f64 {
        let value = if current.is_empty() {
            0.0
        } else {
            parse_leading_f64(current)
        };
        current.clear();
        *has_decimal = false;
        if (40.0..=300.0).contains(&value) {
            value
        } else {
            0.0
        }
    };
    for c in text.chars() {
        if c.is_ascii_digit() || (c == '.' && !has_decimal) {
            if c == '.' {
                has_decimal = true;
            }
            current.push(c);
        } else {
            let v = flush(&mut current, &mut has_decimal);
            if v > 0.0 {
                return v;
            }
        }
    }
    flush(&mut current, &mut has_decimal)
}

/// BPM number within -14/+18 characters of a `bpm` (else `tempo`) keyword, or 0.
pub fn bpm_near_keyword(text: &str) -> f64 {
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    let find = |word: &str| -> Option<usize> {
        let w: Vec<char> = word.chars().collect();
        chars.windows(w.len()).position(|win| win == w.as_slice())
    };
    let Some(idx) = find("bpm").or_else(|| find("tempo")) else {
        return 0.0;
    };
    let start = idx.saturating_sub(14);
    let end = chars.len().min(idx + 18);
    first_reasonable_bpm_number(&chars[start..end].iter().collect::<String>())
}

fn stem_and_parent(path: &str) -> String {
    let p = Path::new(path);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let parent = p
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    format!("{stem} {parent}")
}

/// Source BPM of a file: tag keys containing `bpm`/`tempo`/`tbpm` (first number in 40..=300), then
/// a `bpm`/`tempo` keyword near any tag text, then the factory library index, then the file and
/// folder name. 0 when nothing is found.
pub fn detect_source_bpm(
    path: &str,
    metadata: &[(String, String)],
    index: Option<&FactoryBpmIndex>,
) -> f64 {
    for (key, value) in metadata {
        let k = key.to_lowercase();
        if k.contains("bpm") || k.contains("tempo") || k == "tbpm" {
            let bpm = first_reasonable_bpm_number(value);
            if bpm > 0.0 {
                return bpm;
            }
        }
        let bpm = bpm_near_keyword(&format!("{key} {value}"));
        if bpm > 0.0 {
            return bpm;
        }
    }
    if let Some(bpm) = index.and_then(|i| i.lookup(Path::new(path)))
        && bpm > 0.0
    {
        return bpm;
    }
    bpm_near_keyword(&stem_and_parent(path))
}

/// `"c"`, `"C#"`, `"bb"` -> display note (`C`, `C#`, `Bb`), or `None`.
fn display_note(note: &str) -> Option<String> {
    let n: Vec<char> = note.trim().to_uppercase().chars().collect();
    if n.is_empty() || n.len() > 2 || !('A'..='G').contains(&n[0]) {
        return None;
    }
    if n.len() == 2 && n[1] != '#' && n[1] != 'B' {
        return None;
    }
    let mut out = n[0].to_string();
    if n.len() == 2 {
        out.push(if n[1] == 'B' { 'b' } else { '#' });
    }
    Some(out)
}

fn replace_ci(text: &str, from: &str, to: &str) -> String {
    let lower = text.to_lowercase();
    let mut out = String::new();
    let mut at = 0;
    // Lowercasing can change byte lengths for exotic characters; fall back to the original text.
    if lower.len() != text.len() {
        return text.to_owned();
    }
    while let Some(pos) = lower[at..].find(from) {
        out.push_str(&text[at..at + pos]);
        out.push_str(to);
        at += pos + from.len();
    }
    out.push_str(&text[at..]);
    out
}

/// Musical key found in free text: note names with `maj`/`min`/`m` suffixes (`"F# minor"`,
/// `"Bbm"`, `"A sharp major"`) or a Camelot code (`"8A"`, `"12B"`). Empty if none.
pub fn musical_key_in_text(text: &str) -> String {
    let text = replace_ci(text, "major", " maj");
    let text = replace_ci(&text, "minor", " min");
    let text = replace_ci(&text, "sharp", "#");
    let text = replace_ci(&text, "flat", "b");
    let tokens: Vec<&str> = text
        .split(|c: char| " _-[](){}.,;|/\\\t\r\n".contains(c))
        .filter(|t| !t.is_empty())
        .collect();
    for (i, raw) in tokens.iter().enumerate() {
        let mut token = raw.trim().to_uppercase();
        // Camelot tags are useful when a library stores DJ keys rather than note names.
        if (2..=3).contains(&token.chars().count())
            && (token.ends_with('A') || token.ends_with('B'))
        {
            let number: i32 = token[..token.len() - 1].parse().unwrap_or(0);
            if (1..=12).contains(&number) {
                return token;
            }
        }
        let mut quality = "";
        if token.ends_with("MIN") {
            quality = " min";
            token.truncate(token.len() - 3);
        } else if token.ends_with("MAJ") {
            quality = " maj";
            token.truncate(token.len() - 3);
        } else if token.len() >= 2 && token.ends_with('M') {
            quality = " min";
            token.truncate(token.len() - 1);
        }
        let Some(note) = display_note(&token) else {
            continue;
        };
        if quality.is_empty()
            && let Some(next) = tokens.get(i + 1)
        {
            match next.trim().to_lowercase().as_str() {
                "min" | "minor" => quality = " min",
                "maj" | "major" => quality = " maj",
                _ => {}
            }
        }
        return format!("{note}{quality}");
    }
    String::new()
}

/// Musical key of a file: tag keys named `initialkey` / `musicalkey` / `key` / `tonic`, then the
/// file and folder name. Empty if unknown.
pub fn detect_musical_key(path: &str, metadata: &[(String, String)]) -> String {
    for (key, value) in metadata {
        let k = key.to_lowercase();
        if k.contains("initialkey") || k.contains("musicalkey") || k == "key" || k.contains("tonic")
        {
            let found = musical_key_in_text(value);
            if !found.is_empty() {
                return found;
            }
        }
    }
    musical_key_in_text(&stem_and_parent(path))
}

fn normalised_index_key(text: &str) -> String {
    text.replace('\\', "/").trim().to_lowercase()
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => fields.push(std::mem::take(&mut field)),
            _ => field.push(c),
        }
    }
    fields.push(field);
    fields
}

/// BPM index of the factory sample library (`FactorySamples/_Index/bpm_metadata_resume_report.csv`).
#[derive(Debug, Clone, Default)]
pub struct FactoryBpmIndex {
    root: PathBuf,
    by_key: HashMap<String, f64>,
}

impl FactoryBpmIndex {
    /// The `FactorySamples` folder containing `file`, found lexically from its path.
    pub fn root_of(file: &Path) -> Option<PathBuf> {
        let normalised = file.to_string_lossy().replace('\\', "/").to_lowercase();
        if !normalised.contains("/factorysamples/") {
            return None;
        }
        let mut dir = file.parent();
        while let Some(d) = dir {
            if d.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("FactorySamples"))
            {
                return Some(d.to_path_buf());
            }
            dir = d.parent();
        }
        None
    }

    /// Reads the index of `root`; an absent or unreadable CSV gives an empty index.
    pub fn load(root: &Path) -> Self {
        let csv = root.join("_Index").join("bpm_metadata_resume_report.csv");
        let text = hyperion_compat::content::read_to_string(&csv).unwrap_or_default();
        Self::from_csv(root, &text)
    }

    /// Builds the index from CSV text (columns: original path, ?, bpm text, new name).
    pub fn from_csv(root: &Path, csv: &str) -> Self {
        let mut by_key = HashMap::new();
        for line in csv.lines().skip(1) {
            let fields = parse_csv_line(line);
            if fields.len() < 4 {
                continue;
            }
            let bpm = first_reasonable_bpm_number(&fields[2]);
            if bpm <= 0.0 {
                continue;
            }
            let original = &fields[0];
            let new_name = if fields[3].is_empty() {
                original.rsplit(['/', '\\']).next().unwrap_or("").to_owned()
            } else {
                fields[3].clone()
            };
            if !new_name.is_empty() {
                by_key.insert(normalised_index_key(&new_name), bpm);
            }
            let original_key = original.replace('\\', "/").trim().to_owned();
            let marker = "hyperion_organized/";
            // ASCII only: a letter such as `İ` grows in lower case and would shift the place.
            if let Some(at) = original_key.to_ascii_lowercase().find(marker) {
                let relative = &original_key[at + marker.len()..];
                if !relative.is_empty() {
                    by_key.insert(normalised_index_key(relative), bpm);
                }
            }
        }
        Self {
            root: root.to_path_buf(),
            by_key,
        }
    }

    /// Indexed BPM of `file` (by path relative to the root, then by file name).
    pub fn lookup(&self, file: &Path) -> Option<f64> {
        let relative = file.strip_prefix(&self.root).ok()?;
        let key = normalised_index_key(&relative.to_string_lossy());
        if let Some(b) = self.by_key.get(&key) {
            return Some(*b);
        }
        let name = file.file_name()?.to_string_lossy();
        self.by_key.get(&normalised_index_key(&name)).copied()
    }

    /// Number of indexed names.
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// `true` when nothing is indexed.
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }
}

/// Loop length in beats for a clip of `raw_beats`: snaps to common loop lengths, then to whole,
/// half, quarter and sixteenth beats when close; at least 0.25.
#[allow(clippy::float_cmp)]
pub fn snap_detected_tempo_length_beats(raw_beats: f64) -> f64 {
    if raw_beats <= 0.0 {
        return 0.25;
    }
    const COMMON: [f64; 15] = [
        0.5, 1.0, 2.0, 3.0, 4.0, 6.0, 8.0, 12.0, 16.0, 24.0, 32.0, 48.0, 64.0, 96.0, 128.0,
    ];
    for candidate in COMMON {
        let tolerance = (candidate * 0.01).clamp(0.04, 0.18);
        if (candidate - raw_beats).abs() <= tolerance {
            return candidate.max(0.25);
        }
    }
    let snap_if_close = |grid: f64, tolerance: f64| -> f64 {
        let snapped = (raw_beats / grid).round() * grid;
        if (snapped - raw_beats).abs() <= tolerance {
            snapped
        } else {
            raw_beats
        }
    };
    for (grid, tol) in [(1.0, 0.12), (0.5, 0.06), (0.25, 0.035), (1.0 / 16.0, 0.018)] {
        let snapped = snap_if_close(grid, tol);
        if snapped != raw_beats {
            return snapped.max(0.25);
        }
    }
    raw_beats.max(0.25)
}

/// Clip length in beats from a detected tempo (0.25 when the tempo is unusable).
pub fn detected_tempo_length_beats(seconds: f64, source_bpm: f64) -> f64 {
    if seconds <= 0.0 || !is_valid_clip_tempo(source_bpm) {
        return 0.25;
    }
    snap_detected_tempo_length_beats(seconds * source_bpm / 60.0)
}

/// Default length of a freshly imported clip: tempo-snapped when the source BPM is known,
/// otherwise `max(0.25, seconds * 124 / 60)` (the legacy 124 BPM default).
pub fn import_length_beats(seconds: f64, source_bpm: f64) -> f64 {
    if source_bpm > 0.0 {
        snap_detected_tempo_length_beats(seconds * source_bpm / 60.0)
    } else {
        (seconds * 124.0 / 60.0).max(0.25)
    }
}

/// Stretch algorithm suggestion by file/clip name (the values of HyperION 1.x).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StretchHint {
    /// Speech.
    Speech,
    /// Monophonic vocal.
    VocalMonophonic,
    /// Drums / transients.
    DrumsTransient,
    /// Pads, atmospheres, textures.
    Texture,
    /// Everything else.
    Polyphonic,
}

fn identity(path: &str, name: &str) -> String {
    format!("{path} {name}").to_lowercase()
}

/// `true` if the name suggests a one-shot sample rather than a loop.
pub fn is_likely_one_shot(path: &str, name: &str) -> bool {
    let id = identity(path, name);
    let has = |w: &str| id.contains(w);
    if has("loop") || has("acapella") || has("acap") || has("melody") || has("full mix") {
        return false;
    }
    [
        "one shot",
        "one-shot",
        "oneshot",
        "/kicks/",
        "\\kicks\\",
        "/snares/",
        "\\snares\\",
        "/claps/",
        "\\claps\\",
        "/hats/",
        "\\hats\\",
        "/one shots/",
        "\\one shots\\",
        "/oneshots/",
        "\\oneshots\\",
        "kick",
        "snare",
        "clap",
        "closed hat",
        "open hat",
    ]
    .iter()
    .any(|w| has(w))
}

/// Recommended stretch algorithm by file/clip name.
pub fn recommended_algorithm(path: &str, name: &str) -> StretchHint {
    let id = identity(path, name);
    let has = |w: &str| id.contains(w);
    if has("vocal") || has("vox") || has("acapella") || has("acap") {
        return if has("speech") {
            StretchHint::Speech
        } else {
            StretchHint::VocalMonophonic
        };
    }
    if has("drum") || has("perc") || has("kick") || has("snare") || has("clap") || has("hat") {
        return StretchHint::DrumsTransient;
    }
    if has("pad") || has("atmos") || has("texture") {
        return StretchHint::Texture;
    }
    StretchHint::Polyphonic
}

/// What the project tempo rule of HyperION 1.x decides for an imported clip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempoDecision {
    /// Clip length in beats.
    pub length_beats: f64,
    /// Whether the clip follows the project tempo (BPM sync with a stretch algorithm).
    pub bpm_sync: bool,
    /// Algorithm to use when syncing.
    pub algorithm: StretchHint,
}

/// Imported files keep their native timing unless the caller asks for tempo sync; sync applies
/// only to clips with a valid source tempo that do not look like one-shots.
pub fn tempo_policy(
    path: &str,
    name: &str,
    seconds: f64,
    source_bpm: f64,
    project_bpm: f64,
    enable_tempo_sync: bool,
) -> Option<TempoDecision> {
    if seconds <= 0.0 {
        return None;
    }
    let algorithm = recommended_algorithm(path, name);
    if enable_tempo_sync && is_valid_clip_tempo(source_bpm) && !is_likely_one_shot(path, name) {
        return Some(TempoDecision {
            length_beats: snap_detected_tempo_length_beats(seconds * source_bpm / 60.0),
            bpm_sync: true,
            algorithm,
        });
    }
    Some(TempoDecision {
        length_beats: (seconds * project_bpm.max(1.0) / 60.0).max(0.25),
        bpm_sync: false,
        algorithm,
    })
}

#[cfg(test)]
mod tests;
