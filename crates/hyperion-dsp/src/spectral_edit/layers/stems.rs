//! Sound Layers from separated stems: each stem claims its share of every cell (its power
//! over the power of all stems), then the singing, drum and "other" stems are split further
//! by the ordinary layer finder running inside them. No model runs here; the stems come in
//! already separated.
//!
//! A separation always gives all of its stems, also for instruments the mix does not have. What
//! it leaves in those is told from a sound in two steps: a stem that is never heard next to the
//! mix is no layer, and a stem that owns little of what it plays is a shadow of another sound
//! and goes back to it.

use std::sync::Arc;

use super::super::document::Planar;
use super::super::{Job, SpectralError};
use super::poly::track_in;
use super::spectra::row_power;
use super::{
    LAYER_LOW_HZ, LAYER_ROWS, LayerAnalysis, LayerKind, LayerOptions, PolyNoteOptions, SoundLayer,
    add_poly_notes, analyse_layers, grid_layout, pan_text, quantise, summary, total_seconds,
};

/// Separated stems of a mix, by name: "vocals", "drums", "bass", "guitar", "piano", "other",
/// and optionally the kit pieces "kick", "snare", "hihat", "toms", "cymbals". Every stem has
/// the mix's length and sample rate.
///
/// The audio is shared: the analysis keeps the same buffers ([`LayerAnalysis::stems`]) for
/// its gain pass, no copy.
#[derive(Debug, Clone)]
pub struct LayerStems {
    /// `(name, audio)`; names are matched without case.
    pub stems: Vec<(String, Arc<Planar>)>,
    /// Shown in the layer details and the summary, e.g. "AI stems".
    pub engine_name: String,
}

/// The kit pieces that take the place of the drums stem.
const KIT: [&str; 5] = ["kick", "snare", "hihat", "cymbals", "toms"];

impl Default for LayerStems {
    fn default() -> Self {
        Self {
            stems: Vec::new(),
            engine_name: "AI stems".into(),
        }
    }
}

/// Length of the blocks a stem is judged by, seconds.
const BLOCK_SECONDS: f64 = 0.05;

/// Least share of what it plays a stem has to own: a layer with less would hold mostly other
/// sounds.
const LEAST_OWN: f64 = 0.3;

/// Up to this part of what sounds during a line, the rest is the line's own room and ringing,
/// not another instrument under it.
const UNDER_LINE: f32 = 0.3;

/// Mean power of every block of `audio` (every fourth sample of all channels).
fn blocks(audio: &[Vec<f32>], sample_rate: f64) -> Vec<f32> {
    let len = audio.iter().map(Vec::len).min().unwrap_or(0);
    let size = ((BLOCK_SECONDS * sample_rate) as usize).max(4);
    (0..len.div_ceil(size))
        .map(|b| {
            let block = b * size..((b + 1) * size).min(len);
            let (mut e, mut n) = (0f64, 0usize);
            for ch in audio {
                for x in ch[block.clone()].iter().step_by(4) {
                    e += f64::from(*x) * f64::from(*x);
                    n += 1;
                }
            }
            (e / n.max(1) as f64) as f32
        })
        .collect()
}

/// The power loud passages reach: the 95th percentile of what is within 60 dB of the loudest.
fn loud_level(power: &[f32]) -> f32 {
    let top = power.iter().copied().fold(0f32, f32::max);
    let mut heard: Vec<f32> = power.iter().copied().filter(|&p| p > top * 1e-6).collect();
    heard.sort_by(f32::total_cmp);
    heard
        .get(heard.len().saturating_sub(1) * 95 / 100)
        .copied()
        .unwrap_or(0.0)
}

/// Whether a stem holds a sound of the mix, not what the separation leaves in the stem of an
/// instrument that is not there. A sound is above -80 dBFS and, for a twentieth of the time
/// (0.1 to 0.5 s), within 30 dB of the loud passages of the mix (`loud`), or within 45 dB of
/// them where it is at least a tenth of the mix.
fn is_heard(stem: &[f32], mix: &[f32], loud: f32) -> bool {
    let mean = stem.iter().map(|&p| f64::from(p)).sum::<f64>() / stem.len().max(1) as f64;
    let heard = stem
        .iter()
        .zip(mix)
        .filter(|&(&p, &m)| p >= loud * 1e-3 || (p >= m * 0.1 && p >= loud * 3.2e-5))
        .count() as f64;
    let enough = (0.05 * stem.len() as f64).clamp(0.1 / BLOCK_SECONDS, 0.5 / BLOCK_SECONDS);
    mean > 1e-8 && heard >= enough
}

/// A stem in use.
struct Stem {
    /// In lower case.
    name: String,
    audio: Arc<Planar>,
    /// Its power in every cell.
    power: Vec<f32>,
    /// How much of what it plays is its own, 0..1.
    own: f64,
}

impl Stem {
    /// The stem's share of every cell.
    fn share(&self, total: &[f32]) -> Vec<f32> {
        self.power.iter().zip(total).map(|(p, t)| p / t).collect()
    }

    /// How sure its layers are: a sound that shares its place with others is told apart less
    /// well, and a wrong stem owns less than a right one.
    fn confidence(&self) -> f32 {
        (0.2 + 0.75 * self.own) as f32
    }
}

/// How much of what `power` plays belongs to a stem of power `other` when `total` is the power
/// of all, 0..1. `width` is the width of every row.
fn part_owned(power: &[f32], other: &[f32], total: &[f32], width: &[f32]) -> f64 {
    let rows = width.len();
    let (mut own, mut all) = (0f64, 0f64);
    for ((p, o), t) in power
        .chunks_exact(rows)
        .zip(other.chunks_exact(rows))
        .zip(total.chunks_exact(rows))
    {
        for r in 0..rows {
            let e = p[r] * width[r];
            own += f64::from(e * (o[r] / t[r]));
            all += f64::from(e);
        }
    }
    if all > 0.0 { own / all } else { 0.0 }
}

/// Gives every stem that owns less than [`LEAST_OWN`] of what it plays back to the stem that
/// owns most of it (the weakest first), and tells the others how much they own.
fn return_shadows(
    stems: &mut Vec<Stem>,
    total: &[f32],
    width: &[f32],
    job: &Job<'_>,
) -> Result<(), SpectralError> {
    for s in &mut *stems {
        job.check()?;
        s.own = part_owned(&s.power, &s.power, total, width);
    }
    while stems.len() > 1 {
        let weakest = (0..stems.len())
            .min_by(|&x, &y| stems[x].own.total_cmp(&stems[y].own))
            .filter(|&i| stems[i].own < LEAST_OWN);
        let Some(i) = weakest else {
            break;
        };
        job.check()?;
        let shadow = stems.remove(i);
        let Some(owner) = stems
            .iter_mut()
            .map(|s| (part_owned(&shadow.power, &s.power, total, width), s))
            .max_by(|x, y| x.0.total_cmp(&y.0))
            .map(|x| x.1)
        else {
            break;
        };
        let audio = Arc::make_mut(&mut owner.audio);
        for (into, from) in audio.iter_mut().zip(shadow.audio.iter()) {
            for (a, b) in into.iter_mut().zip(from) {
                *a += b;
            }
        }
        for (a, b) in owner.power.iter_mut().zip(&shadow.power) {
            *a += b;
        }
        owner.own = part_owned(&owner.power, &owner.power, total, width);
    }
    Ok(())
}

struct Builder {
    a: LayerAnalysis,
    masks: Vec<Vec<f32>>,
    engine: String,
    /// Stem names in the order of `a.stems`.
    stem_names: Vec<String>,
    /// How many hertz every row spans, as a ratio.
    width: Vec<f32>,
}

impl Builder {
    /// Index of `stem` in `a.stems`, shared into it on first use.
    fn stem_index(&mut self, stem: &Stem) -> usize {
        if let Some(i) = self.stem_names.iter().position(|n| *n == stem.name) {
            return i;
        }
        self.stem_names.push(stem.name.clone());
        self.a.stems.push(Arc::clone(&stem.audio));
        self.a.stems.len() - 1
    }

    fn add(&mut self, mut layer: SoundLayer, mask: Vec<f32>) -> usize {
        layer.mask = quantise(&mask);
        self.a.layers.push(layer);
        self.masks.push(mask);
        self.a.layers.len() - 1
    }

    /// Power of every frame of `stem`.
    fn frame_power(&self, stem: &Stem) -> Vec<f32> {
        stem.power
            .chunks_exact(self.a.rows)
            .map(|frame| frame.iter().zip(&self.width).map(|(p, w)| p * w).sum())
            .collect()
    }

    /// Power of every frame of the part of `stem` that `mask` takes, and of the part it leaves.
    fn split_power(&self, stem: &Stem, mask: &[u8]) -> (Vec<f32>, Vec<f32>) {
        let rows = self.a.rows;
        mask.chunks_exact(rows)
            .zip(stem.power.chunks_exact(rows))
            .map(|(mask, power)| {
                let (mut own, mut left) = (0f32, 0f32);
                for ((&m, &p), &w) in mask.iter().zip(power).zip(&self.width) {
                    let m = f32::from(m) / 255.0;
                    own += m * m * p * w;
                    left += (1.0 - m) * (1.0 - m) * p * w;
                }
                (own, left)
            })
            .unzip()
    }

    /// Where a sound with this power per frame is heard: within 30 dB of its own loud passages,
    /// gaps under 0.3 s closed.
    fn active(&self, power: &[f32]) -> Vec<(f64, f64)> {
        let least = loud_level(power) * 1e-3;
        let mut segments: Vec<(f64, f64)> = Vec::new();
        for f in (0..power.len()).filter(|&f| power[f] > 0.0 && power[f] >= least) {
            let (t0, t1) = (
                self.a.frame_seconds(f as f64),
                self.a.frame_seconds(f as f64 + 1.0),
            );
            match segments.last_mut() {
                Some(last) if t0 - last.1 < 0.3 => last.1 = t1,
                _ => segments.push((t0, t1)),
            }
        }
        segments
    }

    /// A layer that is a whole stem.
    fn stem_layer(
        &mut self,
        stem: &Stem,
        share: Vec<f32>,
        kind: LayerKind,
        instrument: &str,
        title: &str,
        text: &str,
    ) -> usize {
        let segments = self.active(&self.frame_power(stem));
        let layer = SoundLayer {
            kind,
            name: title.into(),
            role: instrument.into(),
            instrument: instrument.into(),
            detail: format!("{text} - {}", self.engine),
            confidence: stem.confidence(),
            active_seconds: total_seconds(&segments),
            segments,
            level_db: -100.0,
            stem: Some(self.stem_index(stem)),
            ..SoundLayer::default()
        };
        self.add(layer, share)
    }

    /// Runs the layer finder inside a stem and keeps the layers `keep` accepts, each limited
    /// to the stem's share and no surer than the stem itself. Returns how much of each cell the
    /// kept layers claim within the stem (0..1), and the indices they got.
    #[allow(clippy::too_many_arguments)]
    fn inside(
        &mut self,
        stem: &Stem,
        share: &[f32],
        opts: &LayerOptions,
        keep: impl Fn(&SoundLayer) -> bool,
        job: &mut Job<'_>,
        from: f64,
        to: f64,
    ) -> Result<(Vec<f32>, Vec<usize>), SpectralError> {
        let cells = self.a.frames * self.a.rows;
        let mut used = vec![0f32; cells];
        let sr = self.a.sample_rate;
        let sub = job.scoped(from, to, |j| analyse_layers(&stem.audio, sr, opts, j))?;
        if sub.frames != self.a.frames || sub.rows != self.a.rows {
            return Ok((used, Vec::new()));
        }
        let mut map = vec![None; sub.layers.len()];
        let mut added = Vec::new();
        let index = self.stem_index(stem);
        for (i, l) in sub.layers.into_iter().enumerate() {
            if !keep(&l) {
                continue;
            }
            let mut mask = vec![0f32; cells];
            for c in 0..cells {
                let m = f32::from(l.mask[c]) / 255.0;
                mask[c] = share[c] * m;
                used[c] += m;
            }
            let mut layer = l;
            layer.detail = format!("{} - {}", layer.detail, self.engine);
            layer.confidence = layer.confidence.min(stem.confidence());
            layer.stem = Some(index);
            layer.stem_mask = layer.mask.clone();
            let idx = self.add(layer, mask);
            map[i] = Some(idx);
            added.push(idx);
        }
        for mut n in sub.notes {
            if let Some(Some(idx)) = n.layer.map(|l| map.get(l).copied().flatten()) {
                n.layer = Some(idx);
                self.a.notes.push(n);
            }
        }
        Ok((used, added))
    }

    /// The layers of the "other" stem: the line in it and, as one more layer, all else it holds.
    /// A stem without a line, or with nothing to be heard under the line, is a single layer: what
    /// the line finder missed there are notes of the same instrument.
    fn other_layers(
        &mut self,
        stem: &Stem,
        share: Vec<f32>,
        opts: &LayerOptions,
        job: &mut Job<'_>,
    ) -> Result<(), SpectralError> {
        let sr = self.a.sample_rate;
        let mut found = job.scoped(0.7, 0.95, |j| analyse_layers(&stem.audio, sr, opts, j))?;
        if found.frames != self.a.frames || found.rows != self.a.rows {
            found.layers.clear();
        }
        let line = found.layers.iter().position(|l| l.instrument == "Melody");
        // How much of what is no line are held chords, and where it sits.
        let (mut all, mut held, mut side) = (0f64, 0f64, 0f64);
        for (i, l) in found.layers.iter().enumerate() {
            if line == Some(i) {
                continue;
            }
            let power = self.split_power(stem, &l.mask).0;
            let e: f64 = power.iter().map(|&p| f64::from(p)).sum();
            all += e;
            side += e * f64::from(l.pan);
            if l.instrument == "Pad" {
                held += e;
            }
        }
        let (instrument, title, text) = if held > 0.5 * all {
            ("Pad", "Pad / strings", "Held chords and textures")
        } else {
            (
                "Other",
                "Other instruments",
                "Synths, strings, winds and effects",
            )
        };
        let Some(i) = line else {
            self.stem_layer(stem, share, LayerKind::Instrument, instrument, title, text);
            return Ok(());
        };
        let mut melody = std::mem::take(&mut found.layers[i]);
        let (own, left) = self.split_power(stem, &melody.mask);
        let least = 0.1 * loud_level(&own);
        let mut under: Vec<f32> = own
            .iter()
            .zip(&left)
            .filter(|&(&o, _)| o > least)
            .map(|(o, l)| l / (o + l))
            .collect();
        under.sort_by(f32::total_cmp);
        let alone = under.get(under.len() / 2).is_some_and(|&u| u < UNDER_LINE);
        let layer = if alone {
            let text = format!("Instrument line - {} Hz", melody.median_f0.round());
            let layer = self.stem_layer(
                stem,
                share,
                LayerKind::Instrument,
                "Melody",
                "Lead melody",
                &text,
            );
            self.a.layers[layer].median_f0 = melody.median_f0;
            layer
        } else {
            let part = |m: u8| f32::from(m) / 255.0;
            let take = |of: &dyn Fn(u8) -> f32| -> Vec<f32> {
                share
                    .iter()
                    .zip(&melody.mask)
                    .map(|(s, &m)| s * of(m))
                    .collect()
            };
            let mask = take(&part);
            let rest = take(&|m| 1.0 - part(m));
            melody.detail = format!("{} - {}", melody.detail, self.engine);
            melody.confidence = melody.confidence.min(stem.confidence());
            melody.stem = Some(self.stem_index(stem));
            melody.stem_mask = melody.mask.clone();
            let rest_mask: Vec<u8> = melody.mask.iter().map(|m| 255 - m).collect();
            let layer = self.add(melody, mask);
            let other = self.stem_layer(stem, rest, LayerKind::Instrument, instrument, title, text);
            let segments = self.active(&left);
            let other = &mut self.a.layers[other];
            other.active_seconds = total_seconds(&segments);
            other.segments = segments;
            other.stem_mask = rest_mask;
            other.pan = if all > 0.0 { (side / all) as f32 } else { 0.0 };
            layer
        };
        for mut n in found.notes {
            if n.layer == Some(i) {
                n.layer = Some(layer);
                self.a.notes.push(n);
            }
        }
        Ok(())
    }

    fn refresh(&mut self, i: usize) {
        self.a.layers[i].mask = quantise(&self.masks[i]);
    }
}

/// Finds the sound layers of `mix` from its separated `stems`: voices and repeating sounds
/// inside the singing, kit pieces inside the drums (or the given kit stems), bass, guitar
/// and keys as whole stems, the line inside "other" and the rest of that stem, and "Everything
/// else". Stems of another length, and those of instruments the mix does not have, are ignored.
///
/// # Errors
/// [`SpectralError::Cancelled`] when `job` is cancelled; [`SpectralError::Fft`] if the FFT
/// cannot be planned.
pub fn analyse_layers_from_stems(
    mix: &[Vec<f32>],
    sample_rate: f64,
    input: &LayerStems,
    opts: &LayerOptions,
    job: &mut Job<'_>,
) -> Result<LayerAnalysis, SpectralError> {
    let len = mix.iter().take(2).map(Vec::len).min().unwrap_or(0);
    let layout = grid_layout(sample_rate);
    let mut a = LayerAnalysis::empty(sample_rate, len, layout);
    let frames = layout.num_frames(len);
    if mix.is_empty() || frames < 8 {
        a.summary = format!("0 voices ({})", input.engine_name);
        return Ok(a);
    }
    a.frames = frames;
    let rows = LAYER_ROWS;
    let cells = frames * rows;

    let mix_blocks = blocks(&mix[..mix.len().min(2)], sample_rate);
    let loud = loud_level(&mix_blocks);
    let mut used: Vec<(String, &Arc<Planar>)> = Vec::new();
    for (name, audio) in &input.stems {
        job.check()?;
        if !audio.is_empty()
            && audio.iter().all(|c| c.len() == len)
            && is_heard(&blocks(audio, sample_rate), &mix_blocks, loud)
        {
            used.push((name.to_lowercase(), audio));
        }
    }
    let kit = used.iter().any(|s| KIT.contains(&s.0.as_str()));
    if kit {
        used.retain(|s| s.0 != "drums");
    }

    // Each stem's share of every cell.
    let mut stems: Vec<Stem> = Vec::with_capacity(used.len());
    let mut total = vec![1e-20f32; cells];
    for (i, (name, audio)) in used.iter().enumerate() {
        job.report(0.25 * i as f64 / used.len() as f64)?;
        let power = row_power(audio, len, sample_rate, &layout, rows, job)?;
        for (t, x) in total.iter_mut().zip(&power) {
            *t += x;
        }
        stems.push(Stem {
            name: name.clone(),
            audio: Arc::clone(audio),
            power,
            own: 1.0,
        });
    }
    // Rows are evenly spaced in pitch, so a row is as wide as it is high.
    let width: Vec<f32> = (0..rows).map(|r| a.hz_for_row(r as f64) as f32).collect();
    return_shadows(&mut stems, &total, &width, job)?;
    let stem_of = |name: &str| stems.iter().find(|s| s.name == name);
    job.report(0.25)?;

    let mut b = Builder {
        a,
        masks: Vec::new(),
        engine: input.engine_name.clone(),
        stem_names: Vec::new(),
        width,
    };

    // Singing: voices and repeating sounds; the rest of the stem goes to the voices by how
    // active each is in that frame.
    if let Some(stem) = stem_of("vocals") {
        let share = stem.share(&total);
        let o = LayerOptions {
            instrument_layers: false,
            isolated_stem: true,
            ..opts.clone()
        };
        let (used, added) = b.inside(
            stem,
            &share,
            &o,
            |l| matches!(l.kind, LayerKind::Vocal | LayerKind::Tag),
            job,
            0.25,
            0.5,
        )?;
        let voices: Vec<usize> = added
            .iter()
            .copied()
            .filter(|&i| b.a.layers[i].kind == LayerKind::Vocal)
            .collect();
        if voices.is_empty() {
            b.stem_layer(
                stem,
                share,
                LayerKind::Vocal,
                "Vocals",
                "Vocals",
                "All singing and speech",
            );
        } else {
            let lead = voices
                .iter()
                .copied()
                .max_by(|&x, &y| {
                    b.a.layers[x]
                        .active_seconds
                        .total_cmp(&b.a.layers[y].active_seconds)
                })
                .unwrap_or(voices[0]);
            let mut act = vec![0f32; voices.len()];
            let mut own: Vec<Vec<f32>> = voices
                .iter()
                .map(|&v| {
                    b.a.layers[v]
                        .stem_mask
                        .iter()
                        .map(|&x| f32::from(x) / 255.0)
                        .collect()
                })
                .collect();
            for f in 0..frames {
                for (k, &v) in voices.iter().enumerate() {
                    act[k] = (0..rows).step_by(2).map(|r| b.masks[v][f * rows + r]).sum();
                }
                let sum: f32 = act.iter().sum();
                for r in 0..rows {
                    let c = f * rows + r;
                    let left = (1.0 - used[c]).max(0.0);
                    let rest = share[c] * left;
                    if rest <= 0.0 {
                        continue;
                    }
                    if sum <= 1e-9 {
                        b.masks[lead][c] += rest;
                        if let Some(k) = voices.iter().position(|&v| v == lead) {
                            own[k][c] += left;
                        }
                    } else {
                        for (k, &v) in voices.iter().enumerate() {
                            b.masks[v][c] += rest * act[k] / sum;
                            own[k][c] += left * act[k] / sum;
                        }
                    }
                }
            }
            for (k, &v) in voices.iter().enumerate() {
                b.refresh(v);
                b.a.layers[v].stem_mask = quantise(&own[k]);
            }
        }
    }

    // Drums: the given kit pieces, or the kit found inside the drum stem.
    if kit {
        // Without hats of their own the cymbals have them.
        let (cymbals, crashes) = if stem_of("hihat").is_some() {
            ("Cymbals", "Crashes and rides")
        } else {
            ("Hi-hat & cymbals", "Hi-hats, crashes and rides")
        };
        for (name, inst, title, text) in [
            ("kick", "Kick", "Kick", "Kick drum"),
            ("snare", "Snare", "Snare / clap", "Snare and claps"),
            ("hihat", "Hi-hat", "Hi-hat", "Hi-hats"),
            ("cymbals", "Hi-hat", cymbals, crashes),
            (
                "toms",
                "Percussion",
                "Toms & percussion",
                "Toms and other hits",
            ),
        ] {
            if let Some(stem) = stem_of(name) {
                b.stem_layer(
                    stem,
                    stem.share(&total),
                    LayerKind::Drums,
                    inst,
                    title,
                    text,
                );
            }
        }
    } else if let Some(stem) = stem_of("drums") {
        let share = stem.share(&total);
        let o = LayerOptions {
            detect_tags: false,
            instrument_layers: true,
            isolated_stem: true,
            drum_stem: true,
            ..opts.clone()
        };
        let (used, added) = b.inside(
            stem,
            &share,
            &o,
            |l| l.kind == LayerKind::Drums,
            job,
            0.5,
            0.7,
        )?;
        if added.is_empty() {
            b.stem_layer(
                stem,
                share,
                LayerKind::Drums,
                "Drums",
                "Drums",
                "Full drum kit",
            );
        } else {
            let rest: Vec<f32> = share
                .iter()
                .zip(&used)
                .map(|(s, u)| s * (1.0 - u).max(0.0))
                .collect();
            let weigh = |m: &[f32]| -> f64 {
                m.iter()
                    .zip(&stem.power)
                    .map(|(x, p)| f64::from(x * p))
                    .sum()
            };
            if weigh(&rest) > 0.15 * (weigh(&share) + 1e-20) {
                let layer = SoundLayer {
                    kind: LayerKind::Drums,
                    name: "Drums (other)".into(),
                    role: "Percussion".into(),
                    instrument: "Percussion".into(),
                    detail: format!("Room, ghost notes and other hits - {}", b.engine),
                    confidence: stem.confidence().min(0.7),
                    level_db: -100.0,
                    stem: Some(b.stem_index(stem)),
                    stem_mask: quantise(&used.iter().map(|u| 1.0 - u).collect::<Vec<_>>()),
                    ..SoundLayer::default()
                };
                b.add(layer, rest);
            }
        }
    }

    // Whole-stem instruments.
    for (name, kind, inst, title, text) in [
        (
            "bass",
            LayerKind::Bass,
            "Bass",
            "Bass",
            "Bass guitar / synth bass",
        ),
        (
            "guitar",
            LayerKind::Instrument,
            "Guitar",
            "Guitar",
            "Electric and acoustic guitars",
        ),
        (
            "piano",
            LayerKind::Instrument,
            "Piano",
            "Piano / keys",
            "Piano, e-piano, keys",
        ),
    ] {
        if let Some(stem) = stem_of(name) {
            b.stem_layer(stem, stem.share(&total), kind, inst, title, text);
        }
    }

    // "Other": the line in it and the rest. The voice has a stem of its own, and a loop in here
    // is an instrument that plays its part again, not a sound dropped in.
    if let Some(stem) = stem_of("other") {
        let o = LayerOptions {
            find_voices: false,
            detect_tags: false,
            instrument_layers: true,
            poly_notes: false,
            ..opts.clone()
        };
        b.other_layers(stem, stem.share(&total), &o, job)?;
    }

    // Unique names, masks capped at the whole cell, then the remainder.
    let mut seen: Vec<(String, usize)> = Vec::new();
    for l in &mut b.a.layers {
        match seen.iter_mut().find(|s| s.0 == l.name) {
            Some(s) => {
                s.1 += 1;
                l.name = format!("{} {}", l.name, s.1);
            }
            None => seen.push((l.name.clone(), 1)),
        }
    }
    for c in 0..cells {
        let sum: u32 = b.a.layers.iter().map(|l| u32::from(l.mask[c])).sum();
        if sum > 255 {
            for l in &mut b.a.layers {
                l.mask[c] = (u32::from(l.mask[c]) * 255 / sum) as u8;
            }
        }
    }
    let leftover: Vec<u8> = (0..cells)
        .map(|c| {
            let used: u32 = b.a.layers.iter().map(|l| u32::from(l.mask[c])).sum();
            255u32.saturating_sub(used) as u8
        })
        .collect();
    let seconds = len as f64 / sample_rate;
    b.a.layers.push(SoundLayer {
        kind: LayerKind::Music,
        name: "Everything else".into(),
        detail: "Remaining instruments, room and ambience".into(),
        confidence: 1.0,
        segments: vec![(0.0, seconds)],
        active_seconds: seconds,
        level_db: -100.0,
        mask: leftover,
        ..SoundLayer::default()
    });
    // Levels of the layers the finder did not measure: mask-weighted power of the stems.
    for l in &mut b.a.layers {
        if l.level_db > -99.0 {
            continue;
        }
        let (mut e, mut w) = (0f64, 0f64);
        for c in 0..cells {
            let m = f64::from(l.mask[c]) / 255.0;
            e += m * f64::from(total[c]);
            w += m;
        }
        l.level_db = if w > 0.0 && e > 0.0 {
            (10.0 * (e / w).log10()) as f32
        } else {
            -100.0
        };
    }

    // Notes of the pitched stems.
    if opts.poly_notes {
        let find =
            |a: &LayerAnalysis, inst: &str| a.layers.iter().position(|l| l.instrument == inst);
        let plans: [(&str, i32, i32, usize, f64, f64); 4] = [
            ("bass", 23, 67, 2, 0.95, 0.96),
            ("guitar", 38, 96, 6, 0.96, 0.97),
            ("piano", 21, 105, 8, 0.97, 0.98),
            ("other", 0, 0, 6, 0.98, 0.995),
        ];
        for (name, lo, hi, voices, from, to) in plans {
            let Some(stem) = stem_of(name) else {
                continue;
            };
            let among: Vec<usize> = match name {
                "bass" => find(&b.a, "Bass").into_iter().collect(),
                "guitar" => find(&b.a, "Guitar").into_iter().collect(),
                "piano" => find(&b.a, "Piano").into_iter().collect(),
                _ => (0..b.a.layers.len())
                    .filter(|&i| {
                        let l = &b.a.layers[i];
                        l.kind == LayerKind::Music
                            || (l.kind == LayerKind::Instrument
                                && matches!(l.instrument.as_str(), "Melody" | "Pad" | "Other"))
                    })
                    .collect(),
            };
            if among.is_empty() {
                continue;
            }
            let mut po = PolyNoteOptions {
                max_voices: voices,
                ..PolyNoteOptions::default()
            };
            if lo > 0 {
                po.low_midi = lo;
                po.high_midi = hi;
            }
            let notes = track_in(&stem.audio, &b.a, &po, job, from, to)?;
            add_poly_notes(&mut b.a, notes, Some(&among), true);
        }
    }

    // Place of the whole-stem instruments.
    for l in &mut b.a.layers {
        let name = match l.instrument.as_str() {
            "Piano" => "piano",
            "Guitar" => "guitar",
            "Bass" => "bass",
            "Melody" | "Pad" | "Other" if l.stem_mask.is_empty() => "other",
            _ => continue,
        };
        if l.kind == LayerKind::Music || l.pan != 0.0 {
            continue;
        }
        let Some(audio) = stem_of(name).map(|s| &s.audio) else {
            continue;
        };
        if audio.len() < 2 {
            continue;
        }
        let sl: f64 = audio[0].iter().step_by(8).map(|x| f64::from(x.abs())).sum();
        let sr: f64 = audio[1].iter().step_by(8).map(|x| f64::from(x.abs())).sum();
        let pan = ((sr - sl) / (sr + sl).max(1e-12)) as f32;
        l.pan = pan;
        if pan.abs() >= 0.12 {
            l.detail = format!("{} - {}", l.detail, pan_text(pan));
        }
    }

    b.a.notes.sort_by_key(|n| n.start_frame);
    b.a.summary = format!("{} ({})", summary(&b.a.layers), b.engine);
    b.a.low_log2 = LAYER_LOW_HZ.log2();
    job.report(1.0)?;
    Ok(b.a)
}
