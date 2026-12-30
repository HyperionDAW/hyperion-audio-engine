//! Dialogue Isolate: speech against background noise, ambience or music, to turn either down.
//!
//! A soft mask says how much of every spot is voice. The background is the rest, so the two
//! always sum back to the input and neutral levels leave it unchanged.
//!
//! Against noise the mask is the one of the voice de-noise ([`denoise`]).
//!
//! Against music it compares every spot with the music around it, which is read from the
//! moments the voice leaves free ([`MusicReader`]): a band near the quietest level it had in the
//! seconds around holds no voice, and the mean of such moments is the music. A power that a bin
//! keeps through a whole syllable is a held note and counts as music too, up to a limit over
//! that mean, or a sung note would count as well.

use super::document::{Planar, planar_len};
use super::module::{ModuleCategory, ModuleError, ParamSpec, Params, SpectralModule};
use super::noise::{DenoiseOptions, GainRule, NoiseSource, analyse_frames, denoise};
use super::ops::{Region, default_stft_for};
use super::separation::{part, part_gain, running_percentile, separation};
use super::stft::{SpectralBlock, StftLayout, process_blocks};
use super::{Job, SpectralError, db_to_gain};

/// The separation (as a share) at which the background is taken as it is read.
const PLAIN_SEPARATION: f64 = 0.6;
/// Audio around a selection that the readers of the background want, in seconds.
const CONTEXT_SECONDS: f64 = 4.0;
/// Reduction, in dB, that leaves nothing.
const ALL_OF_IT: f32 = 200.0;

/// Time either side in which the quiet moments of a band are looked for, in seconds.
const QUIET_SECONDS: f64 = 4.0;
/// The place in the order of a band's levels that is its quiet level.
const QUIET_PERCENT: usize = 15;
/// How far over its quiet level a band starts to hold voice, and from where on it is all voice
/// (as powers).
const VOICE_OVER: (f32, f32) = (2.0, 5.0);
/// Weight of a moment that is all voice in the mean of the music.
const LEAST_WEIGHT: f32 = 1.0e-4;
/// How much of a digital silence between two sounds tells of the music, next to each of them, in
/// seconds: all of the short pauses of a voice without music, little of a part that was muted.
const PAUSE_SECONDS: f64 = 0.5;
/// Time either side over which the music of the free moments is averaged, in seconds.
const MUSIC_SECONDS: f64 = 3.0;
/// Time either side in which a held note stays, in seconds.
const HELD_SECONDS: f64 = 0.3;
/// The place in the order of the powers of a held note that stands for it, and what makes a
/// mean of it.
const HELD_PERCENT: usize = 20;
const HELD_TO_MEAN: f32 = 1.5;
/// A held note counts as music up to this many times the music of the free moments near it.
const HELD_MOST: f32 = 8.0;
/// How much of the ratio of the last frame goes on in the next one.
const GOES_ON: f32 = 0.9;
/// Mean power of a frame per sample of its length under which it is digital silence (about
/// -120 dBFS).
const SILENT_POWER: f32 = 2.5e-13;
/// Keeps the ratios of silent bins finite.
const TINY_POWER: f32 = 1.0e-20;
/// Widths of the bands: for the level of the voice, and for the limit of held notes.
const VOICE_BANDS: f64 = 1.25;
const NOTE_BANDS: f64 = 1.125;
/// Owned frames per block.
const CHUNK_FRAMES: usize = 512;

/// Dialogue Isolate: separates speech from background noise, ambience or music, to turn
/// either down.
#[derive(Debug, Default)]
pub struct DialogueIsolateTool;

const DIALOGUE_PARAMS: &[ParamSpec] = &[
    part("dialogue", "Dialogue", 0.0),
    part("background", "Background", -18.0),
    separation(60.0),
    ParamSpec::choice(
        "background_type",
        "Background type",
        &["Noise / ambience", "Music"],
        0,
    ),
];

impl SpectralModule for DialogueIsolateTool {
    fn id(&self) -> &'static str {
        "dialogue-isolate"
    }
    fn name(&self) -> &'static str {
        "Dialogue Isolate"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Separation
    }
    fn params(&self) -> &'static [ParamSpec] {
        DIALOGUE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        CONTEXT_SECONDS
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let sr = region.sample_rate;
        let voice_gain = part_gain(params, "dialogue");
        let rest_gain = part_gain(params, "background");
        // More separation takes more for background, 10 dB from end to end.
        let threshold_db = (10.0 * (params.get("separation") / 100.0 - PLAIN_SEPARATION)) as f32;
        let mut voice = audio.clone();
        if params.choice("background_type") == 1 {
            let threshold = db_to_gain(threshold_db).powi(2);
            keep_over_music(&mut voice, sr, threshold, job)?;
        } else {
            let options = DenoiseOptions {
                source: NoiseSource::Adaptive,
                rule: GainRule::OmLsa,
                reduction_db: ALL_OF_IT,
                threshold_db,
                smoothing: 0.6,
                freq_smoothing: 0.35,
                adaptive_alpha: 0.6,
                ..DenoiseOptions::default()
            };
            denoise(
                &mut voice,
                sr,
                &default_stft_for(sr, 0),
                None,
                &options,
                job,
            )?;
        }
        for (channel, voice) in audio.iter_mut().zip(&voice) {
            for (x, v) in channel.iter_mut().zip(voice) {
                *x = voice_gain * v + rest_gain * (*x - v);
            }
        }
        Ok(())
    }
}

/// Leaves only the voice of `audio`; the music counts `threshold` times (as power).
fn keep_over_music(
    audio: &mut Planar,
    sample_rate: f64,
    threshold: f32,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let layout = default_stft_for(sample_rate, 1);
    let mut reader = job.scoped(0.0, 0.3, |job| {
        MusicReader::new(audio, sample_rate, &layout, job)
    })?;
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    // Ratio of the voice over the music in the last frame, after the gain.
    let mut last = vec![0.0f32; layout.bins()];
    let mut music = vec![0.0f32; layout.bins()];
    let context = reader.context();
    let out = job.scoped(0.3, 1.0, |job| {
        process_blocks(&input, &layout, context, CHUNK_FRAMES, job, |block| {
            reader.read(block);
            for f in block.owned() {
                reader.music(f, &mut music);
                for ((m, last), power) in music.iter_mut().zip(&mut last).zip(reader.power(f)) {
                    let over = power / (*m * threshold).max(TINY_POWER);
                    let ratio = GOES_ON * *last + (1.0 - GOES_ON) * (over - 1.0).max(0.0);
                    let gain = ratio / (1.0 + ratio);
                    *last = gain * gain * over;
                    *m = gain;
                }
                for ch in 0..block.channels() {
                    for (x, gain) in block.frame_mut(ch, f).iter_mut().zip(&music) {
                        *x *= *gain;
                    }
                }
            }
            Ok(())
        })
    })?;
    *audio = out;
    Ok(())
}

/// Bands of the spectrum, each a fixed part of an octave wide, and straight lines between
/// their centres.
struct Bands {
    edges: Vec<usize>,
    /// For every bin the band below it and the share of the next one.
    place: Vec<(usize, f32)>,
}

impl Bands {
    /// Bands of `ratio` and at least four bins from 100 Hz on, and one below.
    fn new(layout: &StftLayout, sample_rate: f64, ratio: f64) -> Self {
        let bins = layout.bins();
        let first = (100.0 * layout.size() as f64 / sample_rate).ceil() as usize;
        let mut edges = vec![0, first.clamp(1, bins - 1)];
        while edges[edges.len() - 1] < bins {
            let from = edges[edges.len() - 1];
            edges.push(((from as f64 * ratio) as usize).max(from + 4).min(bins));
        }
        let centres: Vec<f32> = edges
            .windows(2)
            .map(|e| 0.5 * (e[0] + e[1] - 1) as f32)
            .collect();
        let place = (0..bins)
            .map(|bin| {
                let x = bin as f32;
                let below = centres.partition_point(|c| *c <= x).saturating_sub(1);
                let below = below.min(centres.len() - 2);
                let share = (x - centres[below]) / (centres[below + 1] - centres[below]);
                (below, share.clamp(0.0, 1.0))
            })
            .collect();
        Self { edges, place }
    }

    fn count(&self) -> usize {
        self.edges.len() - 1
    }

    /// The mean of `row` in every band.
    fn means(&self, row: &[f32], out: &mut Vec<f32>) {
        out.clear();
        out.extend(self.edges.windows(2).map(|e| {
            let band = &row[e[0]..e[1]];
            band.iter().sum::<f32>() / band.len() as f32
        }));
    }

    /// One value per band as a value per bin.
    fn spread<'a>(&'a self, bands: &'a [f32]) -> impl Iterator<Item = f32> + 'a {
        self.place
            .iter()
            .map(|(i, share)| bands[*i] + (bands[i + 1] - bands[*i]) * share)
    }
}

/// Reads the music under a voice, block by block.
struct MusicReader {
    voice_bands: Bands,
    note_bands: Bands,
    /// Weight of every band of every frame of the sound in the mean of the music,
    /// `[frame][band]` flat: nothing deep in a silence, little where the voice is.
    weights: Vec<f32>,
    /// Frames either side for that mean and for a held note.
    around: usize,
    held: usize,
    bins: usize,
    /// Of the block at hand, `[frame][bin]` flat: the power, and the level held around it.
    powers: Vec<f32>,
    holds: Vec<f32>,
    /// `[frame][bin]` flat: the weights of the bins.
    parts: Vec<f32>,
    /// Weighted sum of the powers and sum of the weights around frame `at` of the block.
    sums: Vec<(f64, f64)>,
    at: usize,
    column: Vec<f32>,
    sorted: Vec<f32>,
    levels: Vec<f32>,
}

impl MusicReader {
    /// Finds the moments of `audio` that the voice leaves free.
    fn new(
        audio: &[Vec<f32>],
        sample_rate: f64,
        layout: &StftLayout,
        job: &mut Job<'_>,
    ) -> Result<Self, SpectralError> {
        let frames_in =
            |seconds: f64| (seconds * sample_rate / layout.hop() as f64).round() as usize;
        let voice_bands = Bands::new(layout, sample_rate, VOICE_BANDS);
        let weights = free_moments(
            audio,
            layout,
            &voice_bands,
            frames_in(QUIET_SECONDS).max(8),
            frames_in(PAUSE_SECONDS),
            job,
        )?;
        Ok(Self {
            voice_bands,
            note_bands: Bands::new(layout, sample_rate, NOTE_BANDS),
            weights,
            around: frames_in(MUSIC_SECONDS).max(8),
            held: frames_in(HELD_SECONDS).max(2),
            bins: layout.bins(),
            powers: Vec::new(),
            holds: Vec::new(),
            parts: Vec::new(),
            sums: Vec::new(),
            at: 0,
            column: Vec::new(),
            sorted: Vec::new(),
            levels: Vec::new(),
        })
    }

    /// Frames that [`Self::music`] reads either side of a frame.
    fn context(&self) -> usize {
        self.around.max(self.held + 1)
    }

    /// Takes the powers of `block` in.
    fn read(&mut self, block: &SpectralBlock) {
        let (frames, bins) = (block.frames(), self.bins);
        self.powers.clear();
        self.powers.resize(frames * bins, 0.0);
        self.parts.clear();
        let count = self.voice_bands.count();
        for (f, row) in self.powers.chunks_exact_mut(bins).enumerate() {
            for ch in 0..block.channels() {
                for (p, x) in row.iter_mut().zip(block.frame(ch, f)) {
                    *p += x.norm_sqr();
                }
            }
            let at = (block.first_frame() + f) * count;
            let weights = &self.weights[at..at + count];
            self.parts.extend(self.voice_bands.spread(weights));
        }
        self.read_held(frames);
        // The sums around the first owned frame; the others follow from it.
        self.at = block.owned().start;
        self.sums.clear();
        self.sums.resize(bins, (0.0, 0.0));
        let last = (self.at + self.around).min(frames - 1);
        for f in self.at.saturating_sub(self.around)..=last {
            self.add(f, 1.0);
        }
    }

    /// What every bin keeps through the moments around each frame.
    fn read_held(&mut self, frames: usize) {
        let bins = self.bins;
        self.holds.clear();
        self.holds.resize(frames * bins, 0.0);
        self.column.resize(frames, 0.0);
        let mut held = vec![0.0f32; frames];
        for bin in 0..bins {
            // Three frames each: a single one of a note moves too much.
            for (f, c) in self.column.iter_mut().enumerate() {
                let (from, to) = (f.saturating_sub(1), (f + 1).min(frames - 1));
                let sum: f32 = (from..=to).map(|t| self.powers[t * bins + bin]).sum();
                *c = sum / (to - from + 1) as f32;
            }
            running_percentile(
                &self.column,
                self.held,
                HELD_PERCENT,
                &mut self.sorted,
                &mut held,
            );
            for (f, h) in held.iter().enumerate() {
                self.holds[f * bins + bin] = HELD_TO_MEAN * h;
            }
        }
    }

    fn add(&mut self, frame: usize, sign: f64) {
        let row = frame * self.bins..(frame + 1) * self.bins;
        let cells = self.powers[row.clone()].iter().zip(&self.parts[row]);
        for ((sum, weight), (p, w)) in self.sums.iter_mut().zip(cells) {
            *sum += sign * f64::from(p * w);
            *weight += sign * f64::from(*w);
        }
    }

    /// Powers of local `frame` of the block, over all channels.
    fn power(&self, frame: usize) -> &[f32] {
        &self.powers[frame * self.bins..(frame + 1) * self.bins]
    }

    /// The music in local `frame` of the block, as power per bin. Frames come in order.
    fn music(&mut self, frame: usize, out: &mut [f32]) {
        let frames = self.powers.len() / self.bins;
        while self.at < frame {
            if self.at + 1 + self.around < frames {
                self.add(self.at + 1 + self.around, 1.0);
            }
            if self.at >= self.around {
                self.add(self.at - self.around, -1.0);
            }
            self.at += 1;
        }
        for (o, (sum, weight)) in out.iter_mut().zip(&self.sums) {
            // Taking frames away again leaves tiny rests.
            *o = if *weight > 0.5 * f64::from(LEAST_WEIGHT) {
                (sum / weight).max(0.0) as f32
            } else {
                0.0
            };
        }
        self.note_bands.means(out, &mut self.levels);
        let holds = &self.holds[frame * self.bins..(frame + 1) * self.bins];
        let limits = self.note_bands.spread(&self.levels);
        for ((o, held), level) in out.iter_mut().zip(holds).zip(limits) {
            *o = o.max(held.min(HELD_MOST * level));
        }
    }
}

/// The frames that tell of the music, by the power that is `sounding` in each: all but the
/// silences at the ends and what lies more than `pause` frames deep in one between two sounds.
fn telling(sounding: &[f32], silent: f32, pause: usize) -> Vec<usize> {
    let mut out = Vec::with_capacity(sounding.len());
    let mut at = 0;
    for run in sounding.chunk_by(|a, b| (*a > silent) == (*b > silent)) {
        let to = at + run.len();
        if run[0] > silent {
            out.extend(at..to);
        } else if at > 0 && to < sounding.len() {
            let first = (at + pause).min(to);
            out.extend(at..first);
            out.extend(first.max(to.saturating_sub(pause))..to);
        }
        at = to;
    }
    out
}

/// How much every band of every frame counts for the music, `[frame][band]` flat. `around`
/// frames either side tell the quiet level of a band; `pause` as in [`telling`], and the
/// frames that do not tell count for nothing.
fn free_moments(
    audio: &[Vec<f32>],
    layout: &StftLayout,
    bands: &Bands,
    around: usize,
    pause: usize,
    job: &mut Job<'_>,
) -> Result<Vec<f32>, SpectralError> {
    let count = bands.count();
    let frames = layout.num_frames(planar_len(audio));
    let mut levels = vec![0.0f32; frames * count];
    let mut sounding = vec![0.0f32; frames];
    let (mut channel, mut frame) = (0, 0);
    let (mut powers, mut means) = (Vec::new(), Vec::new());
    analyse_frames(audio, planar_len(audio), layout, job, |ch, x| {
        if ch != channel {
            (channel, frame) = (ch, 0);
        }
        powers.clear();
        powers.extend(x.iter().map(|v| v.norm_sqr()));
        bands.means(&powers, &mut means);
        for (level, mean) in levels[frame * count..].iter_mut().zip(&means) {
            *level += mean;
        }
        sounding[frame] += powers.iter().sum::<f32>();
        frame += 1;
    })?;
    let cells = layout.bins() * audio.len();
    let silent = SILENT_POWER * (layout.size() * cells) as f32;
    let heard = telling(&sounding, silent, pause);
    let mut out = vec![0.0f32; frames * count];
    let mut quiet = vec![0.0f32; heard.len()];
    let mut sorted = Vec::new();
    for band in 0..count {
        let line: Vec<f32> = heard.iter().map(|f| levels[f * count + band]).collect();
        let line = smooth_line(&smooth_line(&line));
        running_percentile(&line, around, QUIET_PERCENT, &mut sorted, &mut quiet);
        for ((f, level), quiet) in heard.iter().zip(&line).zip(&quiet) {
            let over = (level / quiet.max(TINY_POWER)).max(TINY_POWER);
            let voice = (over / VOICE_OVER.0).ln() / (VOICE_OVER.1 / VOICE_OVER.0).ln();
            let free = 1.0 - voice.clamp(0.0, 1.0);
            out[f * count + band] = free * free + LEAST_WEIGHT;
        }
    }
    Ok(out)
}

/// Mean over two values either side (fewer at the ends).
fn smooth_line(v: &[f32]) -> Vec<f32> {
    (0..v.len())
        .map(|i| {
            let near = &v[i.saturating_sub(2)..(i + 3).min(v.len())];
            near.iter().sum::<f32>() / near.len() as f32
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::utility::rms;
    use crate::spectral_edit::utility::tests::{SR, run, sine};
    use core::f64::consts::TAU;

    const MUSIC: (&str, f64) = ("background_type", 1.0);

    fn noise(seconds: f64, amp: f32) -> Vec<f32> {
        let mut r = XorShift32::new(4);
        (0..(seconds * SR) as usize)
            .map(|_| amp * r.next_bipolar())
            .collect()
    }

    /// Three syllables a second, half of the time each, with a moving pitch.
    fn voice(seconds: f64) -> Vec<f32> {
        let mut turn = 0.0;
        (0..(seconds * SR) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                turn += (150.0 + 30.0 * (0.7 * TAU * t).sin()) / SR;
                let open = (((3.0 * t) % 1.0 * 2.0 - 0.5).abs() * -25.0 + 12.5).clamp(0.0, 1.0);
                let tone: f64 = (1..13)
                    .map(|h| (TAU * turn * f64::from(h)).sin() / f64::from(h))
                    .sum();
                (0.2 * open * tone) as f32
            })
            .collect()
    }

    fn chord(seconds: f64) -> Vec<f32> {
        let mut out = vec![0.0f32; (seconds * SR) as usize];
        for hz in [220.0, 277.2, 329.6, 440.0, 554.4] {
            for (o, x) in out.iter_mut().zip(sine(hz, 0.03, seconds)) {
                *o += x;
            }
        }
        out
    }

    fn sum(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(a, b)| a + b).collect()
    }

    /// The parts of `x` in the pauses between the syllables (or in them), without the ends.
    fn pick(x: &[f32], words: bool) -> Planar {
        let (from, len) = if words { (0.03, 0.10) } else { (0.23, 0.08) };
        let part = |k: usize| {
            let at = ((k as f64 / 3.0 + from) * SR) as usize;
            x[at..at + (len * SR) as usize].to_vec()
        };
        vec![(3..15).flat_map(part).collect()]
    }

    fn db(a: f32, b: f32) -> f32 {
        20.0 * (a / b).log10()
    }

    #[test]
    fn neutral_levels_leave_the_audio_alone() {
        let x = sum(&voice(2.0), &noise(2.0, 0.05));
        for kind in [0.0, 1.0] {
            let mut a = vec![x.clone(), x.clone()];
            run(
                &DialogueIsolateTool,
                &mut a,
                &[("background", 0.0), ("background_type", kind)],
            )
            .unwrap();
            let most = a[1]
                .iter()
                .zip(&x)
                .map(|(a, x)| (a - x).abs())
                .fold(0.0, f32::max);
            assert!(most < 1e-3, "{most} with type {kind}");
        }
    }

    #[test]
    fn a_voice_alone_stays_as_it_is() {
        let x = voice(6.0);
        for (kind, limit) in [(0.0, -40.0), (1.0, -18.0)] {
            let mut a = vec![x.clone()];
            run(&DialogueIsolateTool, &mut a, &[("background_type", kind)]).unwrap();
            let change: Vec<f32> = a[0].iter().zip(&x).map(|(a, x)| a - x).collect();
            let change = db(rms(&[change]), rms(std::slice::from_ref(&x)));
            assert!(change < limit, "{change} dB with type {kind}");
        }
    }

    #[test]
    fn steady_noise_goes_down_between_words() {
        // Syllable bursts of a voiced tone over steady noise.
        let n = (3.0 * SR) as usize;
        let hiss = noise(3.0, 0.02);
        let x: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                let on = (t * 3.0) % 1.0 < 0.5;
                let v = if on {
                    (0.2 * (TAU * 200.0 * t).sin() + 0.1 * (TAU * 400.0 * t).sin()) as f32
                } else {
                    0.0
                };
                v + hiss[i]
            })
            .collect();
        let mut a = vec![x.clone()];
        run(&DialogueIsolateTool, &mut a, &[]).unwrap();
        // A pause (no voice): mostly noise, now about 18 dB down.
        let pause = |y: &[f32]| {
            rms(&[y[(2.0 * SR) as usize + 9000..(2.0 * SR) as usize + 14_000].to_vec()])
        };
        assert!(
            pause(&a[0]) < 0.4 * pause(&x),
            "{} {}",
            pause(&a[0]),
            pause(&x)
        );
    }

    #[test]
    fn music_goes_down_between_words_and_the_words_get_cleaner() {
        let (voice, chord) = (voice(6.0), chord(6.0));
        let x = sum(&voice, &chord);
        let mut a = vec![x.clone(), x.clone()];
        run(&DialogueIsolateTool, &mut a, &[MUSIC]).unwrap();
        let pauses = db(rms(&pick(&a[0], false)), rms(&pick(&x, false)));
        assert!(pauses < -12.0, "pauses {pauses} dB");
        // What is not the voice, in the words.
        let rest = |y: &[f32]| {
            let rest: Vec<f32> = y.iter().zip(&voice).map(|(y, v)| y - v).collect();
            db(rms(&pick(&rest, true)), rms(&pick(&voice, true)))
        };
        assert!(
            rest(&a[0]) < rest(&x) - 4.0,
            "{} was {}",
            rest(&a[0]),
            rest(&x)
        );
    }

    #[test]
    fn muted_music_stays_out_over_a_silent_start() {
        // Two seconds of digital silence must not pass for the quiet moments of the music.
        let silence = vec![0.0f32; (2.0 * SR) as usize];
        let x = [silence.clone(), sum(&voice(6.0), &chord(6.0))].concat();
        let mut a = vec![x.clone()];
        run(
            &DialogueIsolateTool,
            &mut a,
            &[MUSIC, ("background", -60.0)],
        )
        .unwrap();
        assert!(a[0].iter().all(|v| v.is_finite()));
        let (from, to) = (silence.len(), x.len());
        let pauses = db(
            rms(&pick(&a[0][from..to], false)),
            rms(&pick(&x[from..to], false)),
        );
        assert!(pauses < -20.0, "pauses {pauses} dB");
    }

    #[test]
    fn a_silence_tells_only_near_two_sounds() {
        let row = |lens: &[usize]| -> Vec<f32> {
            let runs = lens.iter().enumerate();
            runs.flat_map(|(i, n)| vec![(i % 2) as f32; *n]).collect()
        };
        // Silence at both ends, one that is longer than two pauses, one that is shorter.
        let x = row(&[3, 2, 6, 1, 3, 1, 4]);
        let told = telling(&x, 0.5, 2);
        assert_eq!(told, [3, 4, 5, 6, 9, 10, 11, 12, 13, 14, 15]);
        assert!(telling(&[0.0; 5], 0.5, 2).is_empty());
        assert!(telling(&[], 0.5, 2).is_empty());
    }

    #[test]
    fn silence_and_very_short_sounds_are_fine() {
        for n in [0usize, 1, 100, 5000] {
            for x in [vec![0.0f32; n], noise(1.0, 0.1)[..n].to_vec()] {
                let mut a = vec![x.clone()];
                run(&DialogueIsolateTool, &mut a, &[MUSIC]).unwrap();
                assert_eq!(a[0].len(), n);
                assert!(a[0].iter().all(|v| v.is_finite()));
            }
        }
    }
}
