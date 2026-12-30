//! Sound Layers: the file split into the sounds it is made of (each singer, the lead
//! melody, kick, snare, hats, percussion, bass, keys, plucked strings, pads, and everything
//! else), each a soft time-frequency mask on one shared log-frequency grid.
//!
//! The masks never add up to more than one, and whatever no layer claims passes untouched,
//! so a gain per layer is a clean rebalance: unity gains give back the input, a gain of 0
//! mutes a layer. [`analyse_layers`] finds the layers; [`apply_layer_gains`] renders a
//! rebalance; [`render_layer_parts`] and [`mix_layer_parts`] render every layer once so
//! gain changes can be heard without a new STFT.
//!
//! How it listens:
//! 1. Level and pan per bin; the same on a 384-row log-frequency grid from 30 Hz.
//! 2. The repeating background (loops and repeated bars) is estimated from frames one loop
//!    period apart, or from the most similar frames; the rest of each cell is foreground.
//! 3. Pitch candidates per frame from harmonic salience on the foreground, joined into
//!    contours; partials mistaken for pitches are removed.
//! 4. Each contour is described (pitch movement, vibrato, tilt, formants, place) and scored
//!    for how voice-like it is; sung contours chain into phrases and phrases into singers.
//! 5. Singers get harmonic-comb masks; a lead melody line gets one from the non-sung
//!    contours; what is left is split into drums, bass and the music bed, and those into
//!    kit pieces and instrument families by non-negative factorisation.

mod edit;
mod instruments;
mod pitch;
mod poly;
mod spectra;
mod stems;
mod tags;
mod voices;

pub use edit::{NoteEdit, edited_curve, render_note_edits};
pub use poly::{PolyNoteOptions, dominant_layer_of, notes_duplicate, track_poly_notes};
pub use stems::{LayerStems, analyse_layers_from_stems};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::document::Planar;
use super::ops::default_stft_for;
use super::stft::{EditWindow, StftLayout, process_frames};
use super::{Job, SpectralError};
use instruments::{Part, drum_parts, music_parts, split_rest};
use pitch::{
    Contour, cents_of, describe, hz_of_cents, pitch_peaks, prune_monophonic, remove_ghosts,
    split_at_pan_jumps, track_contours,
};
use spectra::{FLOOR_DB, Spectra, analyse_spectra, foreground, median_of};
use voices::{
    Voice, add_comb, build_phrases, find_voices, fix_phrase_ghosts, join_segments, smooth_time,
};

/// Rows of the layer grid.
pub const LAYER_ROWS: usize = 384;
/// Lowest frequency of the layer grid, Hz.
pub const LAYER_LOW_HZ: f64 = 30.0;

/// What a layer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayerKind {
    /// A singer.
    Vocal,
    /// A sound dropped in several times (a producer tag).
    Tag,
    /// A drum kit piece.
    Drums,
    /// The bass.
    Bass,
    /// A pitched instrument (melody, keys, guitar, pad).
    Instrument,
    /// Everything else.
    #[default]
    Music,
}

/// One sound of the file and its mask.
#[derive(Debug, Clone, Default)]
pub struct SoundLayer {
    /// Kind.
    pub kind: LayerKind,
    /// Display name, e.g. "Female vocal 1".
    pub name: String,
    /// "Lead", "Backing", "Melody", a drum name, or empty.
    pub role: String,
    /// "Female", "Male" or empty (vocals only).
    pub voice_type: String,
    /// "Kick", "Snare", "Hi-hat", "Percussion", "Bass", "Piano", "Guitar", "Pad", "Melody",
    /// "Other" (what a stem model keeps apart from all of these) or empty.
    pub instrument: String,
    /// One line for the layer list.
    pub detail: String,
    /// How sure the finder is, 0..1.
    pub confidence: f32,
    /// Median pitch, Hz (vocals, melody, bass; 0 otherwise).
    pub median_f0: f32,
    /// Place, -1 left .. 1 right.
    pub pan: f32,
    /// Average level while it sounds, dB (-100 when silent).
    pub level_db: f32,
    /// Total length of its segments, seconds.
    pub active_seconds: f64,
    /// Hits (drums) or copies (repeating sounds).
    pub occurrences: u32,
    /// Where it sounds, `(start, end)` in seconds.
    pub segments: Vec<(f64, f64)>,
    /// Mask, `[frame * rows + row]`, 0..255 for 0..1.
    pub mask: Vec<u8>,
    /// The separated stem the layer is part of ([`LayerAnalysis::stems`]), when the layers
    /// came from stems. Its gain then scales its part of that stem, not a share of the mix:
    /// a share of a cell two sounds fill alike can only remove half of either.
    pub stem: Option<usize>,
    /// Its part of [`Self::stem`], `[frame * rows + row]`, 0..255 for 0..1; empty is the
    /// whole stem. [`Self::mask`] stays its share of the mix, for the view.
    pub stem_mask: Vec<u8>,
}

/// A note of a pitched layer, frame by frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LayerNote {
    /// The layer it belongs to.
    pub layer: Option<usize>,
    /// First analysis frame.
    pub start_frame: usize,
    /// Pitch per frame in cents above 1 Hz; `<= 0` is an unvoiced gap.
    pub cents: Vec<f32>,
    /// Level per frame (loudest of the first four partials), dB.
    pub level_db: Vec<f32>,
    /// Median pitch, cents.
    pub median_cents: f32,
}

impl LayerNote {
    /// One past the last frame.
    pub fn end_frame(&self) -> usize {
        self.start_frame + self.cents.len()
    }
}

/// The layers of a file.
#[derive(Debug, Clone)]
pub struct LayerAnalysis {
    /// Sample rate of the analysed audio.
    pub sample_rate: f64,
    /// Samples analysed.
    pub num_samples: usize,
    /// STFT layout of the grid (and of [`apply_layer_gains`]).
    pub layout: StftLayout,
    /// Frames of the grid.
    pub frames: usize,
    /// Rows of the grid.
    pub rows: usize,
    /// `log2` of the lowest row's frequency.
    pub low_log2: f64,
    /// `log2` of the highest row's frequency.
    pub high_log2: f64,
    /// Layers: voices, then the instruments, then "Everything else".
    pub layers: Vec<SoundLayer>,
    /// Notes of the pitched layers, by start.
    pub notes: Vec<LayerNote>,
    /// "2 voices, 3 drum parts, 2 instruments".
    pub summary: String,
    /// The separated stems layers are part of ([`SoundLayer::stem`]), the whole file long.
    pub stems: Vec<Arc<Planar>>,
}

impl LayerAnalysis {
    fn empty(sample_rate: f64, num_samples: usize, layout: StftLayout) -> Self {
        Self {
            sample_rate,
            num_samples,
            layout,
            frames: 0,
            rows: LAYER_ROWS,
            low_log2: LAYER_LOW_HZ.log2(),
            high_log2: (sample_rate * 0.5).log2(),
            layers: Vec::new(),
            notes: Vec::new(),
            summary: String::new(),
            stems: Vec::new(),
        }
    }

    /// Whether any layer scales its own stem ([`SoundLayer::stem`]).
    #[must_use]
    pub fn uses_stems(&self) -> bool {
        !self.stems.is_empty() || self.layers.iter().any(|l| l.stem.is_some())
    }

    /// Turns the stem pass off: every layer scales its share of the mix ([`SoundLayer::mask`])
    /// again and the stems are let go. For when the mix changed after the analysis: the stems
    /// no longer add up to it, and taking a stem out would subtract sound that is not there.
    pub fn drop_stems(&mut self) {
        for l in &mut self.layers {
            l.stem = None;
            l.stem_mask = Vec::new();
        }
        self.stems = Vec::new();
    }

    /// Time of the centre of `frame`, seconds.
    pub fn frame_seconds(&self, frame: f64) -> f64 {
        (frame * self.layout.hop() as f64 - self.layout.pad() as f64
            + self.layout.size() as f64 * 0.5)
            / self.sample_rate
    }

    /// Fractional frame whose centre is at `seconds`.
    pub fn seconds_to_frame(&self, seconds: f64) -> f64 {
        (seconds * self.sample_rate + self.layout.pad() as f64 - self.layout.size() as f64 * 0.5)
            / self.layout.hop() as f64
    }

    /// Fractional row of `hz`.
    pub fn row_for_hz(&self, hz: f64) -> f64 {
        spectra::row_of_hz(hz, self.low_log2, self.high_log2, self.rows)
    }

    /// Frequency of a fractional row.
    pub fn hz_for_row(&self, row: f64) -> f64 {
        spectra::hz_of_row(row, self.low_log2, self.high_log2, self.rows)
    }

    /// Mask value of `layer` at a time and frequency (bilinear), 0..1; 0 for a bad index.
    pub fn mask_at(&self, layer: usize, seconds: f64, hz: f64) -> f32 {
        let Some(l) = self.layers.get(layer) else {
            return 0.0;
        };
        if self.frames == 0 || l.mask.len() < self.frames * self.rows {
            return 0.0;
        }
        let f = self
            .seconds_to_frame(seconds)
            .clamp(0.0, (self.frames - 1) as f64);
        let r = self.row_for_hz(hz).clamp(0.0, (self.rows - 1) as f64);
        let (f0, r0) = (f.floor() as usize, r.floor() as usize);
        let (f1, r1) = ((f0 + 1).min(self.frames - 1), (r0 + 1).min(self.rows - 1));
        let (tf, tr) = ((f - f0 as f64) as f32, (r - r0 as f64) as f32);
        let at = |f: usize, r: usize| f32::from(l.mask[f * self.rows + r]);
        let a = at(f0, r0) + (at(f0, r1) - at(f0, r0)) * tr;
        let b = at(f1, r0) + (at(f1, r1) - at(f1, r0)) * tr;
        (a + (b - a) * tf) / 255.0
    }

    /// Gain of a rebalance at a time and frequency: each layer's share times its gain (a
    /// missing gain is 1), plus whatever no layer claims at unity.
    pub fn gain_at(&self, gains: &[f32], seconds: f64, hz: f64) -> f32 {
        if self.frames == 0 {
            return 1.0;
        }
        let (mut sum, mut used) = (0f32, 0f32);
        for l in 0..self.layers.len() {
            let m = self.mask_at(l, seconds, hz);
            sum += m * gains.get(l).copied().unwrap_or(1.0);
            used += m;
        }
        sum + (1.0 - used).max(0.0)
    }
}

/// How [`analyse_layers`] listens.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerOptions {
    /// Look for voices. Without it a line that sounds sung is an instrument's: in a stem the
    /// voice was taken out of, that is a bowed or a blown one.
    pub find_voices: bool,
    /// 0 merges similar voices readily, 1 splits them apart.
    pub voice_split: f32,
    /// Look for repeating sounds (producer tags), in a mix and in an isolated vocal stem
    /// (not in a drum stem, where every hit repeats).
    pub detect_tags: bool,
    /// Mark quieter, off-centre or shorter voices as backing.
    pub detect_backing: bool,
    /// Find the melody, drums, bass and instrument layers.
    pub instrument_layers: bool,
    /// Most voices kept.
    pub max_voices: usize,
    /// The input is one separated part: everything audible is foreground.
    pub isolated_stem: bool,
    /// The input is a separated drum part: everything left is the kit.
    pub drum_stem: bool,
    /// Also track polyphonic notes (chords, bass lines) for the note view.
    pub poly_notes: bool,
}

impl Default for LayerOptions {
    fn default() -> Self {
        Self {
            find_voices: true,
            voice_split: 0.5,
            detect_tags: true,
            detect_backing: true,
            instrument_layers: true,
            max_voices: 6,
            isolated_stem: false,
            drum_stem: false,
            poly_notes: true,
        }
    }
}

/// Finds the sound layers of `audio` (one or two channels are read; more are ignored).
///
/// # Errors
/// [`SpectralError::Cancelled`] when `job` is cancelled; [`SpectralError::Fft`] if the FFT
/// cannot be planned.
pub fn analyse_layers(
    audio: &[Vec<f32>],
    sample_rate: f64,
    opts: &LayerOptions,
    job: &mut Job<'_>,
) -> Result<LayerAnalysis, SpectralError> {
    let len = audio.iter().take(2).map(Vec::len).min().unwrap_or(0);
    let layout = grid_layout(sample_rate);
    let mut out = LayerAnalysis::empty(sample_rate, len, layout);
    if audio.is_empty() || layout.num_frames(len) < 8 {
        out.summary = "0 voices".into();
        return Ok(out);
    }
    let sp = analyse_spectra(audio, len, sample_rate, &layout, LAYER_ROWS, job)?;
    out.frames = sp.frames;
    let fg = foreground(&sp, opts.isolated_stem, job)?;
    let peaks = pitch_peaks(&sp, &fg, job)?;
    let mut contours = track_contours(&peaks, sp.frame_rate);
    split_at_pan_jumps(&mut contours, &sp);
    remove_ghosts(&mut contours, &sp, opts.isolated_stem);
    describe(&mut contours, &sp, &fg);
    prune_monophonic(&mut contours);
    if !opts.find_voices {
        for c in &mut contours {
            c.vocal = false;
        }
    }
    job.report(0.6)?;
    let found_tags = if opts.detect_tags && !opts.drum_stem {
        let found = tags::find_tags(audio, len, layout, &sp, &fg, opts.isolated_stem)?;
        tags::claim_contours(&found, &mut contours);
        found
    } else {
        Vec::new()
    };
    job.report(0.66)?;

    let mut phrases = build_phrases(&contours, sp.frame_rate);
    fix_phrase_ghosts(&mut phrases, &mut contours, sp.frame_rate);
    let mut voices = find_voices(&phrases, &mut contours, &sp, opts);
    // Nobody sings when even the strongest line is faint and passing: an instrument sounded
    // sung for a moment. Its line goes back to the melody and the music.
    if !opts.isolated_stem && only_passing_voices(&voices, &phrases, audio, len, &sp) {
        for &p in voices.iter().flat_map(|v| &v.phrases) {
            for &c in &phrases[p].contours {
                contours[c].vocal = false;
            }
        }
        voices.clear();
    }
    job.report(0.75)?;

    // Voice masks; together they never claim more than the whole cell.
    let cells = sp.frames * sp.rows;
    let mut voice_masks: Vec<Vec<f32>> = voices
        .iter()
        .map(|v| {
            let mut m = vec![0f32; cells];
            for &p in &v.phrases {
                for &c in &phrases[p].contours {
                    add_comb(&mut m, &contours[c], &sp, &fg, true);
                }
            }
            smooth_time(&mut m, sp.frames, sp.rows);
            m
        })
        .collect();
    // Repeating sounds come first: a voice keeps only what they leave.
    let mut tag_masks: Vec<Vec<f32>> = found_tags.iter().map(|t| tags::tag_mask(t, &sp)).collect();
    let mut rest = vec![1f32; cells];
    let voice_pans: Vec<f32> = voices.iter().map(|v| v.pan(&phrases)).collect();
    for i in 0..cells {
        share_by_pan(&mut voice_masks, &voice_pans, sp.row_pan[i], i);
        let tag_sum: f32 = tag_masks.iter().map(|m| m[i]).sum();
        if tag_sum > 1.0 {
            for m in &mut tag_masks {
                m[i] /= tag_sum;
            }
        }
        let room = 1.0 - tag_sum.min(1.0);
        let sum: f32 = voice_masks.iter().map(|m| m[i]).sum();
        if sum > room {
            let scale = room / sum;
            for m in &mut voice_masks {
                m[i] *= scale;
            }
        }
        rest[i] = (room - sum.min(room)).max(0.0);
    }

    let mut extra: Vec<(SoundLayer, Vec<f32>)> = Vec::new();
    let mut melody_contours = Vec::new();
    if opts.instrument_layers {
        if let Some((layer, mask, used)) = melody_layer(&contours, &voices, &sp, &fg, &rest) {
            for (r, m) in rest.iter_mut().zip(&mask) {
                *r = (*r - m).max(0.0);
            }
            extra.push((layer, mask));
            melody_contours = used;
        }
        job.report(0.72)?;
        let mut split = split_rest(&sp, &rest, opts.drum_stem);
        job.report(0.80)?;
        let drums = drum_parts(&sp, &mut split.drums, &mut split.bass, opts.drum_stem);
        job.report(0.84)?;
        for part in drums {
            extra.push(drum_layer(&sp, part));
        }
        if !opts.drum_stem {
            // A bass layer only for a real low line: its centre below 160 Hz and at least
            // a twentieth of the pitched bed. Otherwise the low cells stay with the music
            // (the low end of a 220 Hz tone is not a bass).
            let bass = std::mem::take(&mut split.bass);
            let (f0, bass_energy) = low_centre(&sp, &bass);
            let (_, music_energy) = low_centre(&sp, &split.music);
            if f0 > 0.0 && f0 < 160.0 && bass_energy >= 0.05 * (bass_energy + music_energy) {
                extra.push(bass_layer(&sp, bass));
            } else {
                for (m, b) in split.music.iter_mut().zip(&bass) {
                    *m += b;
                }
            }
            let music = music_parts(&sp, &split.music);
            job.report(0.93)?;
            for part in music {
                extra.push(music_layer(&sp, part));
            }
        }
    }

    // Order: voices, repeating sounds, the instruments, then everything else.
    let (mut layers, voice_order) = name_voices(&voices, &phrases, &sp, opts);
    for (l, &v) in layers.iter_mut().zip(&voice_order) {
        l.mask = quantise(&voice_masks[v]);
    }
    for (i, (t, m)) in found_tags.iter().zip(&tag_masks).enumerate() {
        layers.push(tag_layer(&sp, t, i, m));
    }
    for (mut l, m) in extra {
        l.mask = quantise(&m);
        l.level_db = mask_level(&sp, &l.mask);
        layers.push(l);
    }
    let mut leftover = vec![255u8; cells];
    for (i, cell) in leftover.iter_mut().enumerate() {
        let used: u32 = layers.iter().map(|l| u32::from(l.mask[i])).sum();
        *cell = 255u32.saturating_sub(used) as u8;
    }
    let mut everything = SoundLayer {
        kind: LayerKind::Music,
        name: "Everything else".into(),
        detail: "Remaining instruments, room and ambience".into(),
        confidence: 1.0,
        segments: vec![(0.0, len as f64 / sample_rate)],
        active_seconds: len as f64 / sample_rate,
        mask: leftover,
        ..SoundLayer::default()
    };
    everything.level_db = mask_level(&sp, &everything.mask);
    everything.pan = mask_pan(&sp, &everything.mask);
    layers.push(everything);

    out.notes = line_notes(
        &voices,
        &voice_order,
        &phrases,
        &contours,
        &melody_contours,
        &layers,
        &sp,
    );
    out.summary = summary(&layers);
    out.layers = layers;
    if opts.poly_notes && !opts.drum_stem {
        let po = PolyNoteOptions {
            max_voices: if opts.isolated_stem && !opts.instrument_layers {
                4
            } else {
                PolyNoteOptions::default().max_voices
            },
            ..PolyNoteOptions::default()
        };
        let poly = poly::track_in(audio, &out, &po, job, 0.97, 1.0)?;
        add_poly_notes(&mut out, poly, None, false);
    }
    job.report(1.0)?;
    Ok(out)
}

/// Gives polyphonic notes their layer and adds those that are new: not on a drum layer, not
/// a copy of a line note already there (`dedupe_all` also checks earlier poly notes), and
/// not a weak share of a voice. `among` limits the layers a note may go to.
fn add_poly_notes(
    a: &mut LayerAnalysis,
    poly: Vec<LayerNote>,
    among: Option<&[usize]>,
    dedupe_all: bool,
) {
    let line = a.notes.len();
    for mut n in poly {
        let (layer, share) = match among {
            Some([only]) => (*only, 1.0),
            _ => match dominant_layer_of(&n, a, among) {
                Some(x) => x,
                None => continue,
            },
        };
        let kind = a.layers[layer].kind;
        if kind == LayerKind::Drums || (kind == LayerKind::Vocal && share < 0.6) {
            continue;
        }
        let against = if dedupe_all { a.notes.len() } else { line };
        let copy = a.notes[..against].iter().any(|m| {
            let octaves = m
                .layer
                .is_some_and(|l| a.layers[l].kind == LayerKind::Vocal);
            notes_duplicate(m, &n, octaves)
        });
        if copy {
            continue;
        }
        n.layer = Some(layer);
        a.notes.push(n);
    }
    a.notes.sort_by_key(|n| n.start_frame);
}

/// STFT of the layer grid: one order above the processing default, overlap 4, Hann.
pub(super) fn grid_layout(sample_rate: f64) -> StftLayout {
    let base = default_stft_for(sample_rate, 0);
    StftLayout::for_resolution(base.order() + 1, 4, EditWindow::Hann)
}

/// 0..1 to 0..255.
fn quantise(m: &[f32]) -> Vec<u8> {
    m.iter()
        .map(|&x| (x.clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect()
}

/// Mask-weighted mean level over every second frame and row, dB (-100 when empty).
fn mask_level(sp: &Spectra, mask: &[u8]) -> f32 {
    let (mut e, mut w) = (0f64, 0f64);
    for f in (0..sp.frames).step_by(2) {
        for r in (0..sp.rows).step_by(2) {
            let i = f * sp.rows + r;
            let m = f64::from(mask[i]) / 255.0;
            e += m * f64::from(10f32.powf(sp.row_db[i] / 10.0));
            w += m;
        }
    }
    if w > 0.0 && e > 0.0 {
        (10.0 * (e / w).log10()) as f32
    } else {
        -100.0
    }
}

/// The strongest voice (longest times loudest) is far below the mix while it sounds, and the
/// shorter it is, the less it takes: a singer is nearly always closer to the front. The line
/// between the two comes from songs with their singer, also 6 dB down, and without.
fn only_passing_voices(
    voices: &[Voice],
    phrases: &[voices::Phrase],
    audio: &[Vec<f32>],
    len: usize,
    sp: &Spectra,
) -> bool {
    let lead = voices
        .iter()
        .map(|v| {
            let seconds = total_seconds(&sung_segments(v, phrases, sp));
            (v, v.level(phrases), seconds)
        })
        .max_by(|a, b| {
            let weight = |v: &(&Voice, f32, f64)| v.2 * f64::from(10f32.powf(v.1 / 20.0));
            weight(a).total_cmp(&weight(b))
        });
    lead.is_some_and(|(v, level, seconds)| {
        let share = (seconds / sp.seconds(sp.frames as f64)) as f32;
        level < level_under(v, audio, len, sp) - PASSING_BELOW_DB - PASSING_SLOPE_DB * share
    })
}

/// Where a voice sings, seconds: its phrases, over gaps of up to 0.4 s.
fn sung_segments(v: &Voice, phrases: &[voices::Phrase], sp: &Spectra) -> Vec<(f64, f64)> {
    let spans = v.phrases.iter().map(|&p| {
        let p = &phrases[p];
        (sp.seconds(p.start as f64), sp.seconds(p.end as f64))
    });
    join_segments(spans.collect(), 0.4)
}

/// A voice of a moment this far below the mix is a passing sound of an instrument ...
const PASSING_BELOW_DB: f32 = 15.5;
/// ... and one that lasts may be this much fainter per whole length of the audio.
const PASSING_SLOPE_DB: f32 = 10.0;

/// Level of the audio while `voice` sounds, dB (mean power of the channels).
fn level_under(voice: &Voice, audio: &[Vec<f32>], len: usize, sp: &Spectra) -> f32 {
    let half = sp.sample_rate / sp.frame_rate / 2.0;
    let (mut sum, mut n) = (0f64, 0usize);
    for (f, _) in voice.track.iter().enumerate().filter(|(_, x)| **x > 0.0) {
        let mid = sp.seconds(f as f64) * sp.sample_rate;
        let from = ((mid - half).max(0.0) as usize).min(len);
        let to = ((mid + half) as usize).min(len);
        for c in audio.iter().take(2) {
            sum += c[from..to]
                .iter()
                .map(|&x| f64::from(x) * f64::from(x))
                .sum::<f64>();
            n += to - from;
        }
    }
    (10.0 * (sum / n.max(1) as f64).max(1e-12).log10()) as f32
}

/// Two singers apart in the panorama that both claim a cell (an octave apart, every partial
/// of the higher on one of the lower) share it as its pan says: a cell between their places
/// holds each in proportion, so it is not split down the middle.
fn share_by_pan(masks: &mut [Vec<f32>], pans: &[f32], pan: f32, i: usize) {
    let (mut a, mut b) = (usize::MAX, usize::MAX);
    for (v, m) in masks.iter().enumerate() {
        if m[i] < 0.05 {
            continue;
        }
        if a == usize::MAX || m[i] > masks[a][i] {
            b = a;
            a = v;
        } else if b == usize::MAX || m[i] > masks[b][i] {
            b = v;
        }
    }
    if b == usize::MAX || (pans[a] - pans[b]).abs() < 0.3 {
        return;
    }
    let share = ((pan - pans[b]) / (pans[a] - pans[b])).clamp(0.0, 1.0);
    let (ma, mb) = (masks[a][i], masks[b][i]);
    let (wa, wb) = (ma * share, mb * (1.0 - share));
    if wa + wb <= 0.0 {
        return;
    }
    let sum = ma + mb;
    masks[a][i] = sum * wa / (wa + wb);
    masks[b][i] = sum * wb / (wa + wb);
}

/// Energy-weighted pan of the cells a mask claims (every second frame and row).
fn mask_pan(sp: &Spectra, mask: &[u8]) -> f32 {
    let (mut p, mut w) = (0f64, 0f64);
    for f in (0..sp.frames).step_by(2) {
        for r in (0..sp.rows).step_by(2) {
            let i = f * sp.rows + r;
            let m = f64::from(mask[i]) / 255.0;
            if m < 0.05 {
                continue;
            }
            let e = m * f64::from(10f32.powf(sp.row_db[i] / 10.0));
            p += e * f64::from(sp.row_pan[i]);
            w += e;
        }
    }
    if w > 0.0 { (p / w) as f32 } else { 0.0 }
}

/// "centre", "left 40%" or "right 25%".
fn pan_text(pan: f32) -> String {
    if pan.abs() < 0.12 {
        "centre".into()
    } else if pan < 0.0 {
        format!("left {}%", (-pan * 100.0).round())
    } else {
        format!("right {}%", (pan * 100.0).round())
    }
}

/// When the line sits elsewhere in the stereo field than the held notes around it, the rows
/// near its notes (from a little before the first to a little after the last) that lean to its
/// side belong to it too: the frames the tracker read as another pitch or missed.
fn add_by_place(mask: &mut [f32], contours: &[Contour], kept: &[usize], sp: &Spectra, held: usize) {
    let mean_pan = |cs: &mut dyn Iterator<Item = &Contour>| {
        let (mut sum, mut n) = (0f32, 0f32);
        for c in cs {
            sum += c.pan * c.voiced() as f32;
            n += c.voiced() as f32;
        }
        (n > 0.0).then(|| sum / n)
    };
    let Some(line) = mean_pan(&mut kept.iter().map(|&i| &contours[i])) else {
        return;
    };
    let Some(others) = mean_pan(
        &mut contours
            .iter()
            .enumerate()
            .filter(|(j, c)| !kept.contains(j) && c.cents.len() >= held)
            .map(|(_, c)| c),
    ) else {
        return;
    };
    let gap = (line - others).abs();
    if gap < 0.12 {
        return;
    }
    let reach = sp.frames_in(0.35);
    let (r0, r1) = (sp.row_index(140.0), sp.row_index(10_000.0).min(sp.rows - 1));
    for &i in kept {
        let c = &contours[i];
        for f in c.start.saturating_sub(reach)..(c.end() + reach).min(sp.frames) {
            for r in r0..=r1 {
                let at = f * sp.rows + r;
                if sp.row_db[at] < -80.0 {
                    continue;
                }
                let p = sp.row_pan[at];
                let w = (((p - others).abs() - (p - line).abs()) / gap).clamp(0.0, 1.0);
                mask[at] = mask[at].max(w);
            }
        }
    }
}

fn total_seconds(segments: &[(f64, f64)]) -> f64 {
    segments.iter().map(|s| s.1 - s.0).sum()
}

/// The lead instrument line: non-sung pitched contours that do not shadow a voice, one at a
/// time, when they add up to at least 1.5 s.
fn melody_layer(
    contours: &[Contour],
    voices: &[Voice],
    sp: &Spectra,
    fg: &[f32],
    rest: &[f32],
) -> Option<(SoundLayer, Vec<f32>, Vec<usize>)> {
    let reach = sp.frames_in(0.25);
    let clashes = |c: &Contour| -> bool {
        let mut n = 0;
        let mut voiced = 0;
        for (k, &x) in c.cents.iter().enumerate().step_by(2) {
            if x <= 0.0 {
                continue;
            }
            voiced += 1;
            let f = c.start + k;
            let lo = f.saturating_sub(reach);
            let hi = (f + reach).min(sp.frames - 1);
            let hit = voices.iter().any(|v| {
                (lo..=hi).step_by(3).any(|g| {
                    let vp = v.track[g];
                    if vp <= 0.0 {
                        return false;
                    }
                    let d = x - vp;
                    d.abs() < 300.0
                        || [1200.0, 1902.0, 3086.0]
                            .iter()
                            .any(|&h| (d - h).abs() < 40.0)
                })
            });
            if hit {
                n += 1;
            }
        }
        n * 3 > voiced
    };
    // A held note that starts with another held note at another pitch and ends with one is
    // a chord tone of a pad or of held keys (a tone two chords share runs on), not a line.
    let (held, edge) = (sp.frames_in(1.0), sp.frames_in(0.2));
    let chord_tone = |i: usize| -> bool {
        let c = &contours[i];
        let with = |same: &dyn Fn(&Contour) -> bool| {
            contours.iter().enumerate().any(|(j, o)| {
                j != i
                    && o.cents.len() >= held
                    && (o.median_cents - c.median_cents).abs() > 80.0
                    && same(o)
            })
        };
        c.cents.len() >= held
            && with(&|o| o.start.abs_diff(c.start) <= edge)
            && with(&|o| o.end().abs_diff(c.end()) <= edge)
    };
    // A note that sounds for most of its length inside held notes from the same place in the
    // stereo field, at a simple pitch ratio to them, is a part or a partial of that chord
    // (a pad tone split by the tracker), not a line of its own.
    let simple = |d: f32| {
        (1..=6).any(|n| (1..=6).any(|m| (d - 1200.0 * (n as f32 / m as f32).log2()).abs() < 30.0))
    };
    let in_chord = |i: usize| -> bool {
        let c = &contours[i];
        let held_by: Vec<&Contour> = contours
            .iter()
            .enumerate()
            .filter(|&(j, o)| {
                j != i
                    && o.cents.len() >= held
                    && (o.pan - c.pan).abs() < 0.1
                    && simple(c.median_cents - o.median_cents)
            })
            .map(|(_, o)| o)
            .collect();
        let inside = (c.start..c.end())
            .filter(|&f| held_by.iter().any(|o| (o.start..o.end()).contains(&f)))
            .count();
        2 * inside >= c.cents.len()
    };
    let cands: Vec<usize> = (0..contours.len())
        .filter(|&i| {
            let c = &contours[i];
            let hz = hz_of_cents(c.median_cents);
            !c.vocal
                && !c.in_tag
                && sp.seconds(c.cents.len() as f64) >= 0.12
                && (140.0..=2500.0).contains(&hz)
                && c.foreground >= 0.35
                && c.richness >= 2.5
                && !clashes(c)
                && !chord_tone(i)
                && !in_chord(i)
        })
        .collect();
    // One line at a time: the most salient candidate owns each frame.
    let mut owner = vec![usize::MAX; sp.frames];
    let mut best = vec![0f32; sp.frames];
    for &i in &cands {
        let c = &contours[i];
        for (k, &x) in c.cents.iter().enumerate() {
            let f = c.start + k;
            if x > 0.0 && f < sp.frames && c.salience[k] > best[f] {
                best[f] = c.salience[k];
                owner[f] = i;
            }
        }
    }
    let kept: Vec<usize> = cands
        .into_iter()
        .filter(|&i| {
            let c = &contours[i];
            let owned = (c.start..c.end().min(sp.frames))
                .filter(|&f| owner[f] == i)
                .count();
            2 * owned >= c.voiced()
        })
        .collect();
    let frames: usize = kept.iter().map(|&i| contours[i].voiced()).sum();
    if sp.seconds(frames as f64) < 0.5 {
        return None;
    }
    let mut mask = vec![0f32; sp.frames * sp.rows];
    for &i in &kept {
        add_comb(&mut mask, &contours[i], sp, fg, false);
    }
    add_by_place(&mut mask, contours, &kept, sp, held);
    smooth_time(&mut mask, sp.frames, sp.rows);
    for (m, r) in mask.iter_mut().zip(rest) {
        *m = m.min(*r);
    }
    let pitches: Vec<f32> = kept
        .iter()
        .flat_map(|&i| contours[i].cents.iter().copied().filter(|&x| x > 0.0))
        .collect();
    let f0 = hz_of_cents(median_of(&pitches)) as f32;
    let segments = join_segments(
        kept.iter()
            .map(|&i| {
                (
                    sp.seconds(contours[i].start as f64),
                    sp.seconds(contours[i].end() as f64),
                )
            })
            .collect(),
        0.35,
    );
    let q = quantise(&mask);
    let pan = mask_pan(sp, &q);
    let active = total_seconds(&segments);
    let layer = SoundLayer {
        kind: LayerKind::Instrument,
        name: "Lead melody".into(),
        role: "Melody".into(),
        instrument: "Melody".into(),
        detail: format!(
            "Instrument line - {} Hz - {} - {:.1} s",
            f0.round(),
            pan_text(pan),
            active
        ),
        confidence: (0.55 + 0.05 * kept.len() as f32).clamp(0.5, 0.9),
        median_f0: f0,
        pan,
        active_seconds: active,
        segments,
        ..SoundLayer::default()
    };
    Some((layer, mask, kept))
}

/// The layer of the `index`-th repeating sound ("Repeating sound A", "B", ...).
fn tag_layer(sp: &Spectra, t: &tags::Tag, index: usize, mask: &[f32]) -> SoundLayer {
    let letter = u8::try_from(index).ok().filter(|&i| i < 26).map_or_else(
        || (index + 1).to_string(),
        |i| char::from(b'A' + i).to_string(),
    );
    let segments: Vec<(f64, f64)> = t
        .starts
        .iter()
        .map(|&s| (sp.seconds(s as f64), sp.seconds((s + t.len) as f64)))
        .collect();
    let each = sp.seconds(t.len as f64);
    let copies = t.starts.len();
    let q = quantise(mask);
    SoundLayer {
        kind: LayerKind::Tag,
        name: format!("Repeating sound {letter}"),
        role: "Repeat".into(),
        detail: format!(
            "Repeats x{copies} - {each:.1} s each - first at {}",
            tags::time_text(segments.first().map_or(0.0, |s| s.0))
        ),
        confidence: (0.75 + 0.08 * copies as f32).clamp(0.5, 0.99),
        pan: mask_pan(sp, &q),
        level_db: mask_level(sp, &q),
        occurrences: copies as u32,
        active_seconds: each * copies as f64,
        segments,
        mask: q,
        ..SoundLayer::default()
    }
}

fn drum_layer(sp: &Spectra, part: Part) -> (SoundLayer, Vec<f32>) {
    let (name, instrument) = match part.class {
        0 => ("Kick", "Kick"),
        1 => ("Snare / clap", "Snare"),
        2 => ("Hi-hat & cymbals", "Hi-hat"),
        _ => ("Toms & percussion", "Percussion"),
    };
    let q = quantise(&part.mask);
    let pan = mask_pan(sp, &q);
    let gaps: Vec<f32> = part
        .hits
        .windows(2)
        .map(|w| sp.seconds((w[1].onset - w[0].onset) as f64) as f32)
        .collect();
    let every = median_of(&gaps);
    let mut detail = format!("{} hits", part.hits.len());
    if every > 0.0 {
        detail.push_str(&format!(" - every {every:.2} s"));
    }
    detail.push_str(&format!(" - {}", pan_text(pan)));
    let layer = SoundLayer {
        kind: LayerKind::Drums,
        name: name.into(),
        role: instrument.into(),
        instrument: instrument.into(),
        detail,
        confidence: (0.6 + 0.004 * part.hits.len() as f32).clamp(0.5, 0.92),
        pan,
        occurrences: part.hits.len() as u32,
        active_seconds: total_seconds(&part.segments),
        segments: part.segments,
        ..SoundLayer::default()
    };
    (layer, part.mask)
}

/// Energy-weighted log-mean frequency of `mask` (0 when empty) and its energy, over every
/// third cell.
fn low_centre(sp: &Spectra, mask: &[f32]) -> (f32, f64) {
    let (mut s, mut w) = (0f64, 0f64);
    for i in (0..mask.len()).step_by(3) {
        let e = f64::from(mask[i] * 10f32.powf(sp.row_db[i] / 10.0));
        s += e * sp.hz_of((i % sp.rows) as f64).log2();
        w += e;
    }
    (if w > 0.0 { (s / w).exp2() as f32 } else { 0.0 }, w)
}

fn bass_layer(sp: &Spectra, mask: Vec<f32>) -> (SoundLayer, Vec<f32>) {
    let (f0, _) = low_centre(sp, &mask);
    let mut detail = String::from("Low end");
    if f0 > 0.0 {
        detail.push_str(&format!(" around {} Hz", f0.round()));
    }
    detail.push_str(" - sustained notes");
    let q = quantise(&mask);
    let pan = mask_pan(sp, &q);
    let seconds = sp.seconds(sp.frames as f64);
    let layer = SoundLayer {
        kind: LayerKind::Bass,
        name: "Bass".into(),
        role: "Bass".into(),
        instrument: "Bass".into(),
        detail,
        confidence: 0.8,
        median_f0: f0,
        pan,
        segments: vec![(0.0, seconds)],
        active_seconds: seconds,
        ..SoundLayer::default()
    };
    (layer, mask)
}

fn music_layer(sp: &Spectra, part: Part) -> (SoundLayer, Vec<f32>) {
    let (name, instrument, what) = match part.class {
        0 => ("Piano / keys", "Piano", "Struck notes, long decay"),
        1 => ("Guitar", "Guitar", "Plucked notes, short decay"),
        _ => ("Pad / strings", "Pad", "Held chords and textures"),
    };
    let q = quantise(&part.mask);
    let pan = mask_pan(sp, &q);
    let active = total_seconds(&part.segments);
    let layer = SoundLayer {
        kind: LayerKind::Instrument,
        name: name.into(),
        role: instrument.into(),
        instrument: instrument.into(),
        detail: format!("{what} - {} - {active:.1} s", pan_text(pan)),
        confidence: (0.45 + 0.5 * part.energy_share).clamp(0.4, 0.85),
        pan,
        active_seconds: active,
        segments: part.segments,
        ..SoundLayer::default()
    };
    (layer, part.mask)
}

/// Names the singers: the lead (longest and loudest), voice types from pitch and brightness,
/// and backing voices.
fn name_voices(
    voices: &[Voice],
    phrases: &[voices::Phrase],
    sp: &Spectra,
    opts: &LayerOptions,
) -> (Vec<SoundLayer>, Vec<usize>) {
    struct Info {
        f0: f32,
        level: f32,
        pan: f32,
        seconds: f64,
        centroid: f32,
        segments: Vec<(f64, f64)>,
    }
    let infos: Vec<Info> = voices
        .iter()
        .map(|v| {
            let segments = sung_segments(v, phrases, sp);
            // Brightness: the partial tilt read as a centroid of the first ten partials.
            let tilt = v
                .phrases
                .iter()
                .map(|&p| phrases[p].tilt * phrases[p].weight)
                .sum::<f32>()
                / v.phrases
                    .iter()
                    .map(|&p| phrases[p].weight)
                    .sum::<f32>()
                    .max(1e-9);
            let f0 = hz_of_cents(v.median_cents()) as f32;
            let (mut num, mut den) = (0f32, 0f32);
            for h in 1..=10 {
                let a = 10f32.powf(tilt * (h as f32).log2() / 20.0);
                num += a * f0 * h as f32;
                den += a;
            }
            Info {
                f0,
                level: v.level(phrases),
                pan: v.pan(phrases),
                seconds: total_seconds(&segments),
                centroid: if den > 0.0 { num / den } else { 0.0 },
                segments,
            }
        })
        .collect();
    let lead = infos
        .iter()
        .enumerate()
        .max_by(|a, b| {
            let sa = a.1.seconds * f64::from(10f32.powf(a.1.level / 40.0));
            let sb = b.1.seconds * f64::from(10f32.powf(b.1.level / 40.0));
            sa.total_cmp(&sb)
        })
        .map(|e| e.0);
    let mut order: Vec<usize> = (0..infos.len()).collect();
    order.sort_by(|&a, &b| {
        (Some(b) == lead)
            .cmp(&(Some(a) == lead))
            .then(infos[b].seconds.total_cmp(&infos[a].seconds))
    });
    let mut layers = vec![SoundLayer::default(); infos.len()];
    let (mut n_female, mut n_male, mut n_other) = (0, 0, 0);
    for &i in &order {
        let inf = &infos[i];
        let mut female = ((inf.f0 - 150.0) / 70.0).clamp(0.0, 1.0);
        if (140.0..=230.0).contains(&inf.f0) {
            female = 0.6 * female + 0.4 * ((inf.centroid - 900.0) / 900.0).clamp(0.0, 1.0);
        }
        let voice_type = if female >= 0.55 {
            "Female"
        } else if female <= 0.35 {
            "Male"
        } else {
            ""
        };
        let is_lead = Some(i) == lead;
        let backing = opts.detect_backing
            && !is_lead
            && lead.is_some_and(|l| {
                inf.level < infos[l].level - 5.0
                    || inf.pan.abs() > 0.15
                    || inf.seconds < 0.7 * infos[l].seconds
            });
        let role = if is_lead {
            "Lead"
        } else if backing {
            "Backing"
        } else {
            ""
        };
        let name = match voice_type {
            "Female" => {
                n_female += 1;
                format!("Female vocal {n_female}")
            }
            "Male" => {
                n_male += 1;
                format!("Male vocal {n_male}")
            }
            _ => {
                n_other += 1;
                format!("Vocal {n_other}")
            }
        };
        let mut detail = String::new();
        if !role.is_empty() {
            detail.push_str(role);
            detail.push_str(" - ");
        }
        detail.push_str(&format!(
            "{} Hz - {} - {:.1} s",
            inf.f0.round(),
            pan_text(inf.pan),
            inf.seconds
        ));
        layers[i] = SoundLayer {
            kind: LayerKind::Vocal,
            name,
            role: role.into(),
            voice_type: voice_type.into(),
            detail,
            confidence: (0.55 + 0.4 * 2.0 * (female - 0.5).abs()).clamp(0.3, 0.97),
            median_f0: inf.f0,
            pan: inf.pan,
            level_db: inf.level,
            active_seconds: inf.seconds,
            segments: inf.segments.clone(),
            ..SoundLayer::default()
        };
    }
    // Lead first, then by length.
    let named = order
        .iter()
        .map(|&i| std::mem::take(&mut layers[i]))
        .collect();
    (named, order)
}

/// Notes of the voices and the melody line: each contour smoothed and cut where the pitch
/// moves away for three frames, neighbours of one layer joined, blips dropped.
fn line_notes(
    voices: &[Voice],
    voice_order: &[usize],
    phrases: &[voices::Phrase],
    contours: &[Contour],
    melody: &[usize],
    layers: &[SoundLayer],
    sp: &Spectra,
) -> Vec<LayerNote> {
    let mut notes = Vec::new();
    for (i, v) in voices.iter().enumerate() {
        let layer = voice_order.iter().position(|&o| o == i);
        for &p in &v.phrases {
            for &c in &phrases[p].contours {
                notes_of_contour(&contours[c], layer, sp, &mut notes);
            }
        }
    }
    let melody_layer = layers.iter().position(|l| l.instrument == "Melody");
    for &c in melody {
        notes_of_contour(&contours[c], melody_layer, sp, &mut notes);
    }
    notes.sort_by_key(|n| (n.layer, n.start_frame));
    let mut joined: Vec<LayerNote> = Vec::new();
    for n in notes {
        if let Some(last) = joined.last_mut() {
            let gap = n.start_frame as i64 - last.end_frame() as i64;
            if last.layer == n.layer
                && (-2..=3).contains(&gap)
                && (last.median_cents - n.median_cents).abs() < 60.0
            {
                let skip = usize::try_from(-gap).unwrap_or(0);
                for _ in 0..gap.max(0) {
                    last.cents.push(-1.0);
                    last.level_db.push(FLOOR_DB);
                }
                last.cents.extend(n.cents.iter().skip(skip));
                last.level_db.extend(n.level_db.iter().skip(skip));
                let v: Vec<f32> = last.cents.iter().copied().filter(|&x| x > 0.0).collect();
                last.median_cents = median_of(&v);
                continue;
            }
        }
        joined.push(n);
    }
    let min_frames = sp.frames_in(0.1).max(3);
    joined.retain(|n| n.cents.len() >= min_frames);
    joined.sort_by_key(|n| n.start_frame);
    joined
}

fn notes_of_contour(c: &Contour, layer: Option<usize>, sp: &Spectra, out: &mut Vec<LayerNote>) {
    // Five-frame median over the voiced frames.
    let smooth: Vec<f32> = (0..c.cents.len())
        .map(|k| {
            if c.cents[k] <= 0.0 {
                return -1.0;
            }
            let lo = k.saturating_sub(2);
            let hi = (k + 2).min(c.cents.len() - 1);
            let v: Vec<f32> = c.cents[lo..=hi]
                .iter()
                .copied()
                .filter(|&x| x > 0.0)
                .collect();
            median_of(&v)
        })
        .collect();
    let min_frames = sp.frames_in(0.08);
    let level_at = |f: usize, cents: f32| -> f32 {
        if cents <= 0.0 || f >= sp.frames {
            return FLOOR_DB;
        }
        let f0 = hz_of_cents(cents);
        (1..=4)
            .map(|h| sp.bin_of(f0 * f64::from(h)))
            .filter(|&b| b < sp.bins)
            .map(|b| sp.db(f, b))
            .fold(FLOOR_DB, f32::max)
    };
    let push = |start: usize, end: usize, out: &mut Vec<LayerNote>| {
        let mut e = end;
        while e > start && smooth[e - 1] <= 0.0 {
            e -= 1;
        }
        if e - start < min_frames {
            return;
        }
        let cents = smooth[start..e].to_vec();
        let level_db = (start..e)
            .map(|k| level_at(c.start + k, smooth[k]))
            .collect();
        let v: Vec<f32> = cents.iter().copied().filter(|&x| x > 0.0).collect();
        out.push(LayerNote {
            layer,
            start_frame: c.start + start,
            median_cents: median_of(&v),
            cents,
            level_db,
        });
    };
    let mut start: Option<usize> = None;
    let (mut sum, mut n) = (0f32, 0f32);
    let (mut away, mut gap) = (0usize, 0usize);
    for k in 0..smooth.len() {
        let x = smooth[k];
        if x <= 0.0 {
            gap += 1;
            if gap > 3 {
                if let Some(s) = start.take() {
                    push(s, k + 1 - gap, out);
                }
                sum = 0.0;
                n = 0.0;
                away = 0;
            }
            continue;
        }
        gap = 0;
        let Some(s) = start else {
            start = Some(k);
            sum = x;
            n = 1.0;
            continue;
        };
        if (x - sum / n).abs() > 70.0 {
            away += 1;
            if away >= 3 {
                let cut = k + 1 - away;
                push(s, cut, out);
                start = Some(cut);
                sum = smooth[cut..=k].iter().filter(|&&y| y > 0.0).sum();
                n = smooth[cut..=k].iter().filter(|&&y| y > 0.0).count() as f32;
                away = 0;
            }
        } else {
            away = 0;
            sum += x;
            n += 1.0;
        }
    }
    if let Some(s) = start {
        push(s, smooth.len(), out);
    }
}

/// "2 voices, 3 drum parts, 2 instruments".
fn summary(layers: &[SoundLayer]) -> String {
    let count = |f: &dyn Fn(&SoundLayer) -> bool| layers.iter().filter(|l| f(l)).count();
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let voices = count(&|l| l.kind == LayerKind::Vocal);
    let drums = count(&|l| l.kind == LayerKind::Drums);
    let inst = count(&|l| matches!(l.kind, LayerKind::Instrument | LayerKind::Bass));
    let tags = count(&|l| l.kind == LayerKind::Tag);
    let mut parts = vec![plural(voices, "voice", "voices")];
    if drums > 0 {
        parts.push(plural(drums, "drum part", "drum parts"));
    }
    if inst > 0 {
        parts.push(plural(inst, "instrument", "instruments"));
    }
    if tags > 0 {
        parts.push(plural(tags, "repeating sound", "repeating sounds"));
    }
    parts.join(", ")
}

/// Per-bin gain of one analysis frame: each row's `Σ mask·gain + unclaimed` over the layers
/// of the mix (or, for stem `stem`, `Σ stem_mask·(gain - 1)` over its layers), interpolated
/// between the two nearest analysis frames and onto the FFT bins.
struct GainMap<'a> {
    analysis: &'a LayerAnalysis,
    gains: Vec<f32>,
    stem: Option<usize>,
    /// Fractional row of every FFT bin.
    bin_rows: Vec<f32>,
    rows_a: Vec<f32>,
    rows_b: Vec<f32>,
    bin_gain: Vec<f32>,
    cached: Option<usize>,
}

impl<'a> GainMap<'a> {
    fn new(analysis: &'a LayerAnalysis, gains: &[f32], stem: Option<usize>) -> Self {
        let layout = &analysis.layout;
        let bin_rows = (0..layout.bins())
            .map(|b| {
                let hz = layout.bin_hz(b, analysis.sample_rate);
                analysis
                    .row_for_hz(hz)
                    .clamp(0.0, (analysis.rows - 1) as f64) as f32
            })
            .collect();
        let gains = (0..analysis.layers.len())
            .map(|l| gains.get(l).copied().unwrap_or(1.0))
            .collect();
        Self {
            analysis,
            gains,
            stem,
            bin_rows,
            rows_a: vec![1.0; analysis.rows],
            rows_b: vec![1.0; analysis.rows],
            bin_gain: vec![1.0; layout.bins()],
            cached: None,
        }
    }

    fn row_gains(&self, frame: usize, out: &mut [f32]) {
        let rows = self.analysis.rows;
        for (r, o) in out.iter_mut().enumerate() {
            let c = frame * rows + r;
            let (mut sum, mut used) = (0f32, 0f32);
            for (l, layer) in self.analysis.layers.iter().enumerate() {
                match self.stem {
                    None if layer.stem.is_none() => {
                        let m = f32::from(layer.mask[c]) / 255.0;
                        sum += m * self.gains[l];
                        used += m;
                    }
                    Some(k) if layer.stem == Some(k) => {
                        let m = layer
                            .stem_mask
                            .get(c)
                            .map_or(1.0, |&x| f32::from(x) / 255.0);
                        sum += m * (self.gains[l] - 1.0);
                    }
                    _ => {}
                }
            }
            *o = if self.stem.is_some() {
                sum
            } else {
                sum + (1.0 - used).max(0.0)
            };
        }
    }

    /// Gains for output frame `frame` of a region starting `region_start` samples into the
    /// analysed file.
    fn for_frame(&mut self, region_start: usize, frame: usize) -> &[f32] {
        if self.cached == Some(frame) {
            return &self.bin_gain;
        }
        let a = self.analysis;
        let hop = a.layout.hop() as f64;
        let pos =
            ((region_start as f64 + frame as f64 * hop) / hop).clamp(0.0, (a.frames - 1) as f64);
        let f0 = pos.floor() as usize;
        let f1 = (f0 + 1).min(a.frames - 1);
        let t = (pos - f0 as f64) as f32;
        let mut ra = std::mem::take(&mut self.rows_a);
        let mut rb = std::mem::take(&mut self.rows_b);
        self.row_gains(f0, &mut ra);
        self.row_gains(f1, &mut rb);
        let last = a.rows - 1;
        for (g, &row) in self.bin_gain.iter_mut().zip(&self.bin_rows) {
            let r0 = row.floor() as usize;
            let r1 = (r0 + 1).min(last);
            let tr = row - r0 as f32;
            let ga = ra[r0] + (ra[r1] - ra[r0]) * tr;
            let gb = rb[r0] + (rb[r1] - rb[r0]) * tr;
            *g = ga + (gb - ga) * t;
        }
        self.rows_a = ra;
        self.rows_b = rb;
        self.cached = Some(frame);
        &self.bin_gain
    }
}

/// Renders a rebalance of `audio`, a range that starts `region_start` samples into the
/// analysed file: every layer scaled by its gain (`gains[i]` for layer `i`; missing gains are
/// 1, 0 mutes). Unity gains give back the input.
///
/// # Errors
/// As [`process_frames`].
pub fn apply_layer_gains(
    audio: &[Vec<f32>],
    region_start: usize,
    analysis: &LayerAnalysis,
    gains: &[f32],
    job: &mut Job<'_>,
) -> Result<Planar, SpectralError> {
    if analysis.frames == 0 || analysis.layers.is_empty() {
        return Ok(audio.to_vec());
    }
    let mut map = GainMap::new(analysis, gains, None);
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let mut out = process_frames(&input, &analysis.layout, job, |_, frame, bins| {
        let g = map.for_frame(region_start, frame);
        for (b, &x) in bins.iter_mut().zip(g) {
            *b *= x;
        }
    })?;
    // Layers of a stem: their part of the stem, scaled by `gain - 1`, is added.
    for (k, stem) in analysis.stems.iter().enumerate() {
        let moved = analysis.layers.iter().enumerate().any(|(l, layer)| {
            layer.stem == Some(k) && (gains.get(l).copied().unwrap_or(1.0) - 1.0).abs() > 1e-6
        });
        if !moved || stem.is_empty() {
            continue;
        }
        let pieces: Vec<Vec<f32>> = audio
            .iter()
            .enumerate()
            .map(|(ch, a)| {
                let src = &stem[ch.min(stem.len() - 1)];
                let from = region_start.min(src.len());
                let to = (region_start + a.len()).min(src.len());
                let mut v = src[from..to].to_vec();
                v.resize(a.len(), 0.0);
                v
            })
            .collect();
        let input: Vec<&[f32]> = pieces.iter().map(Vec::as_slice).collect();
        let mut map = GainMap::new(analysis, gains, Some(k));
        let part = process_frames(&input, &analysis.layout, job, |_, frame, bins| {
            let g = map.for_frame(region_start, frame);
            for (b, &x) in bins.iter_mut().zip(g) {
                *b *= x;
            }
        })?;
        for (o, p) in out.iter_mut().zip(&part) {
            for (x, y) in o.iter_mut().zip(p) {
                *x += y;
            }
        }
    }
    Ok(out)
}

/// Every layer rendered once: `rest` (all layers muted) and one part per layer, so that
/// `rest + Σ gainᵢ·partᵢ` equals [`apply_layer_gains`].
#[derive(Debug, Clone, Default)]
pub struct LayerParts {
    /// The input with every layer muted (what no layer claims).
    pub rest: Planar,
    /// Each layer alone (its render minus `rest`).
    pub parts: Vec<Planar>,
}

/// Renders [`LayerParts`] on up to eight threads.
///
/// # Errors
/// [`SpectralError::Cancelled`] when `job` is cancelled; as [`process_frames`] otherwise.
pub fn render_layer_parts(
    audio: &[Vec<f32>],
    region_start: usize,
    analysis: &LayerAnalysis,
    job: &mut Job<'_>,
) -> Result<LayerParts, SpectralError> {
    let n = analysis.layers.len();
    let total = n + 1;
    let gains_for = |item: usize| -> Vec<f32> {
        let mut g = vec![0f32; n];
        if item > 0 {
            g[item - 1] = 1.0;
        }
        g
    };
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let mut results: Vec<Option<Planar>> = vec![None; total];
    let threads = std::thread::available_parallelism()
        .map_or(1, |p| (p.get() / 2).max(1))
        .min(8)
        .min(total);
    let work = |out: &mut Vec<(usize, Planar)>| -> Result<(), SpectralError> {
        let mut j = Job::new().with_cancel(&stop);
        loop {
            let item = next.fetch_add(1, Ordering::Relaxed);
            if item >= total {
                return Ok(());
            }
            let r = apply_layer_gains(audio, region_start, analysis, &gains_for(item), &mut j);
            match r {
                Ok(p) => out.push((item, p)),
                Err(e) => {
                    stop.store(true, Ordering::Relaxed);
                    return Err(e);
                }
            }
        }
    };
    let outcome = std::thread::scope(|s| -> Result<(), SpectralError> {
        let handles: Vec<_> = (1..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    work(&mut out).map(|()| out)
                })
            })
            .collect();
        // This thread works too and reports progress between items.
        let mut mine = Vec::new();
        let mut first_err = None;
        {
            let mut j = Job::new().with_cancel(&stop);
            loop {
                if let Err(e) =
                    job.report(next.load(Ordering::Relaxed).min(total) as f64 / total as f64)
                {
                    stop.store(true, Ordering::Relaxed);
                    first_err = Some(e);
                    break;
                }
                let item = next.fetch_add(1, Ordering::Relaxed);
                if item >= total {
                    break;
                }
                match apply_layer_gains(audio, region_start, analysis, &gains_for(item), &mut j) {
                    Ok(p) => mine.push((item, p)),
                    Err(e) => {
                        stop.store(true, Ordering::Relaxed);
                        first_err = Some(e);
                        break;
                    }
                }
            }
        }
        for h in handles {
            match h.join() {
                Ok(Ok(out)) => mine.extend(out),
                Ok(Err(e)) => {
                    first_err.get_or_insert(e);
                }
                Err(_) => {
                    first_err.get_or_insert(SpectralError::Cancelled);
                }
            }
        }
        for (i, p) in mine {
            results[i] = Some(p);
        }
        first_err.map_or(Ok(()), Err)
    });
    outcome?;
    if job.is_cancelled() {
        return Err(SpectralError::Cancelled);
    }
    let mut it = results.into_iter().map(Option::unwrap_or_default);
    let rest = it.next().unwrap_or_default();
    let parts = it
        .map(|mut p| {
            for (ch, r) in p.iter_mut().zip(&rest) {
                for (x, y) in ch.iter_mut().zip(r) {
                    *x -= y;
                }
            }
            p
        })
        .collect();
    Ok(LayerParts { rest, parts })
}

/// `rest + Σ gainᵢ·partᵢ` (missing gains are 1): a rebalance without a new STFT.
pub fn mix_layer_parts(parts: &LayerParts, gains: &[f32]) -> Planar {
    let mut out = parts.rest.clone();
    for (i, p) in parts.parts.iter().enumerate() {
        let g = gains.get(i).copied().unwrap_or(1.0);
        if g == 0.0 {
            continue;
        }
        for (o, ch) in out.iter_mut().zip(p) {
            for (y, x) in o.iter_mut().zip(ch) {
                *y += g * x;
            }
        }
    }
    out
}

/// Cents above 1 Hz of `hz` (the pitch unit of [`LayerNote`]).
pub fn note_cents(hz: f64) -> f32 {
    cents_of(hz)
}

#[cfg(test)]
mod tests;
