//! Straightening a clip onto the bars of a song that has one steady tempo: no other clip is
//! needed as the reference.
//!
//! [`plan_straight`] counts the clip at the tempo that needs the least stretching (a vocal read
//! at 60.5 BPM is 121 in a song at 115), lays the clip's own beats, which may drift, on the even
//! beats of the song and its first bar on the nearest bar line. [`straighten`] renders that
//! plan at the pitch the clip was recorded at.

use std::borrow::Cow;

use super::analysis::{Analysis, tempo_fold_factor, time_at_beat};
use super::level::limit;
use super::plan::{MatchPlan, PlanError, beat_anchors, target_grid};
use super::render::render_matched;

/// Beyond this distance, in octaves, the half and the double of a tempo do not bring it next to
/// the song's: it is counted once more at half or double time first.
const FAR: f64 = 1.5;
/// How far a hit near a sixteenth is moved onto it: 0 leaves every hit where it lies between the
/// clip's own beats, 1 puts it on the sixteenth.
pub const SNAP: f64 = 0.5;
/// The highest sample of the result when the clip itself stays below full scale.
const CEILING: f32 = 0.999;
/// A last bar that is this full, in bars, counts as a whole one.
const NEARLY_WHOLE: f64 = 0.02;

/// Where [`even_beats`] tries to begin: this many places within one beat.
const EVEN_STARTS: u32 = 96;
/// How near a beat a hit counts as on it there, seconds.
const NEAR: f64 = 0.03;
/// The same for a half beat, which is sung less exactly.
const NEAR_HALF: f64 = 0.05;
/// How much a hit on a half beat counts against one on a beat.
const HALF: f64 = 0.5;
/// The half beat of a sung line comes late, the beat does not: that tells one from the other.
/// Beats.
const LATE_HALF: f64 = 0.03;
/// How much the beats the tracker heard count next to the hits, at full confidence.
const TRACKED: f64 = 0.15;
/// The tracker's tempo is the known one (or its half or double) up to this many octaves.
const TRACKED_TEMPO: f64 = 0.03;
/// The hits tell the place of the beat for certain when they fit it better than the next best
/// place by this share of what they fit it better than an average one,
const CLEAR_LEAD: f64 = 0.2;
/// and the tracker, on a scale of 0 to 1, by this much.
const CLEAR_TRACKED: f64 = 0.5;

/// The song a clip is straightened onto, and where the clip lies in it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Song {
    /// Tempo of the song, BPM.
    pub tempo: f64,
    /// Beats (quarters) of one bar.
    pub bar_beats: f64,
    /// Where the clip's first sample lies now, seconds from the start of the song.
    pub clip_start: f64,
    /// How far hits near a sixteenth are moved onto it (0..=1, see [`SNAP`]).
    pub snap: f64,
    /// The clip tells where its bars start, so its bar goes onto a bar line of the song. A lone
    /// voice does not: only its beats go onto the beats, next to where they are heard.
    pub bars: bool,
    /// The clip may not start before the song does: rather than that it moves some bars on.
    pub keep_start: bool,
}

/// Where a straightened clip lies.
#[derive(Debug, Clone, PartialEq)]
pub struct Straight {
    /// The plan of the renderer. [`MatchPlan::new_start_seconds`] is where the result starts.
    pub plan: MatchPlan,
    /// The tempo the clip is counted at, BPM: its own, folded by octaves.
    pub counted_tempo: f64,
    /// The bar line nearest to the first hit of the clip, seconds of the song. What sounds before
    /// it is the pickup.
    pub first_bar: f64,
    /// Whole bars from [`Self::first_bar`] to the end of the clip (at least one).
    pub bars: usize,
    /// Length of the result, seconds.
    pub seconds: f64,
}

impl Straight {
    /// How many times as fast as recorded the clip plays.
    #[must_use]
    pub fn speed(&self) -> f64 {
        self.plan.speed()
    }
}

/// `clip` with twice (`up`) or half as many beats.
fn recounted(clip: &Analysis, up: bool) -> Analysis {
    let mut next = Analysis {
        tempo_bpm: clip.tempo_bpm * if up { 2.0 } else { 0.5 },
        // Told by the hits against the old beats.
        swing: None,
        ..clip.clone()
    };
    let old = clip.downbeat_scores;
    if up {
        next.beats = clip
            .beats
            .windows(2)
            .flat_map(|w| [w[0], 0.5 * (w[0] + w[1])])
            .chain(clip.beats.last().copied())
            .collect();
        next.downbeat_phase = (2 * clip.downbeat_phase) % 4;
        // A beat that was not there before starts no bar.
        let least = old.iter().copied().fold(f64::INFINITY, f64::min) - 2.0;
        next.downbeat_scores = [old[0].max(old[2]), least, old[1].max(old[3]), least];
    } else {
        let first = clip.downbeat_phase % 2;
        next.beats = clip.beats.iter().skip(first).step_by(2).copied().collect();
        next.downbeat_phase = clip.downbeat_phase / 2;
        next.downbeat_scores = [old[first], old[first + 2], old[first], old[first + 2]];
    }
    next
}

/// `clip` counted so that its tempo, its half or its double is the one nearest to `tempo` among
/// all octaves.
fn counted_near(clip: &Analysis, tempo: f64) -> Cow<'_, Analysis> {
    let mut counted = Cow::Borrowed(clip);
    for _ in 0..4 {
        let away = (tempo / counted.tempo_bpm).log2();
        if !away.is_finite() || away.abs() <= FAR || counted.beats.len() < 4 {
            break;
        }
        counted = Cow::Owned(recounted(&counted, away > 0.0));
    }
    counted
}

/// `tempo` folded by octaves to the one nearest to `song`: the count that needs the least
/// stretching. `tempo` itself when either is not a tempo.
#[must_use]
pub fn nearest_octave(tempo: f64, song: f64) -> f64 {
    let known = tempo.is_finite() && song.is_finite() && tempo > 0.0 && song > 0.0;
    if !known {
        return tempo;
    }
    let mut tempo = tempo;
    for _ in 0..16 {
        let factor = tempo_fold_factor(tempo, song);
        if (factor - 1.0).abs() < 1.0e-9 {
            break;
        }
        tempo *= factor;
    }
    tempo
}

/// Plans how `clip` lies on the bars of `song`.
///
/// # Errors
/// [`PlanError::EmptyClip`] when the clip has no length, [`PlanError::NoReferenceBeat`] when the
/// song has no tempo, [`PlanError::ClipTooShort`] when the clip keeps no beat of its own.
pub fn plan_straight(clip: &Analysis, song: &Song) -> Result<Straight, PlanError> {
    if clip.length_seconds <= 0.0 {
        return Err(PlanError::EmptyClip);
    }
    if !(song.tempo.is_finite() && song.tempo > 0.0 && song.bar_beats >= 1.0) {
        return Err(PlanError::NoReferenceBeat);
    }
    if !clip.has_reliable_beats() {
        return Err(PlanError::ClipTooShort);
    }
    let clip = counted_near(clip, song.tempo);
    let beat = 60.0 / song.tempo;
    // The even beats of the song; positions outside of these few are read on from them.
    let beats: Vec<f64> = (0..5).map(|n| f64::from(n) * beat).collect();
    let even = Analysis {
        length_seconds: 4.0 * beat,
        tempo_bpm: song.tempo,
        tempo_confidence: 1.0,
        beats: beats.clone(),
        ..Analysis::default()
    };
    let grid = target_grid(&clip, song.tempo);
    if grid.beats.len() < 2 {
        return Err(PlanError::ClipTooShort);
    }
    let counted_tempo = grid.bpm * grid.factor;
    let speed = song.tempo / counted_tempo;
    // The clip's bar (or beat) goes onto the bar line (or beat) of the song nearest to where it
    // would be heard at the new tempo.
    let guess = song.clip_start + grid.beats[grid.phase] / speed;
    let step = if song.bars { song.bar_beats } else { 1.0 };
    let line = step * (guess / (step * beat)).round();
    let mut anchors = beat_anchors(
        &clip,
        &grid,
        &even,
        &beats,
        grid.phase as f64,
        line,
        song.snap.clamp(0.0, 1.0),
        0.0,
        clip.length_seconds,
        0.0,
    );
    let Some(planned) = anchors.first().map(|a| a.heard) else {
        return Err(PlanError::ClipTooShort);
    };
    for anchor in &mut anchors {
        anchor.heard -= planned;
    }
    let bar = song.bar_beats * beat;
    let late = if song.keep_start && planned < 0.0 {
        bar * (-planned / bar).ceil()
    } else {
        0.0
    };
    let start = planned + late;
    let mut plan = MatchPlan {
        anchors,
        new_start_seconds: start,
        reference_bpm: song.tempo,
        target_bpm: clip.tempo_bpm,
        tempo_factor: grid.factor,
        clip_has_beat: true,
        rhythm_applied: true,
        clip_threes: clip.threes,
        ..MatchPlan::default()
    };
    let map = plan.time_map();
    let seconds = map.heard(clip.length_seconds);
    let end = start + seconds;
    let first_hit = clip.onsets.first().map_or(0.0, |&hit| map.heard(hit));
    let mut first_bar = bar * ((start + first_hit) / bar).round();
    if first_bar < start.max(0.0) - 1.0e-6 {
        first_bar += bar * ((start.max(0.0) - first_bar) / bar).ceil();
    }
    // A clip shorter than its pickup has no bar of its own.
    if first_bar > end - 0.25 * bar {
        first_bar = start.max(0.0);
    }
    let bars = ((end - first_bar) / bar + NEARLY_WHOLE).floor().max(1.0) as usize;
    plan.reference_bars = bars;
    Ok(Straight {
        plan,
        counted_tempo,
        first_bar,
        bars,
        seconds,
    })
}

/// Plans and renders `channels` (the clip as it plays, `clip` its analysis) onto the bars of
/// `song`, at the pitch it has.
///
/// # Errors
/// Those of [`plan_straight`].
pub fn straighten(
    channels: &[&[f32]],
    rate: f64,
    clip: &Analysis,
    song: &Song,
) -> Result<(Straight, Vec<Vec<f32>>), PlanError> {
    let straight = plan_straight(clip, song)?;
    let mut audio = render_matched(channels, rate, clip, &straight.plan, None);
    let highest = |part: &mut dyn Iterator<Item = f32>| part.fold(0.0f32, |m, v| m.max(v.abs()));
    let before = highest(&mut channels.iter().flat_map(|c| c.iter().copied()));
    let after = highest(&mut audio.iter().flat_map(|c| c.iter().copied()));
    if after > 1.0 && before <= 1.0 {
        limit(&mut audio, rate, CEILING);
    }
    Ok((straight, audio))
}

/// `clip` on even beats of `tempo` BPM instead of the beats it was read with, for a clip whose
/// tempo is known but whose beat is not clear, and whether it tells for certain where they lie.
/// They lie where its hits and the beats it was read with fit them best.
#[must_use]
pub fn even_beats(clip: &Analysis, tempo: f64) -> (Analysis, bool) {
    if !(tempo.is_finite() && tempo > 0.0) {
        return (clip.clone(), false);
    }
    let beat = 60.0 / tempo;
    let (first, certain) = beat_place(clip, beat);
    let count = ((clip.length_seconds - first) / beat).floor().max(1.0) as usize + 1;
    let even = Analysis {
        tempo_bpm: tempo,
        beats: (0..count).map(|n| first + n as f64 * beat).collect(),
        no_beat: false,
        downbeat_phase: 0,
        downbeat_scores: [0.0; 4],
        swing: None,
        ..clip.clone()
    };
    (even, certain)
}

/// The first beat of `clip` when its beats are `beat` seconds apart, seconds, and whether the
/// clip tells that place for certain.
fn beat_place(clip: &Analysis, beat: f64) -> (f64, bool) {
    let starts = EVEN_STARTS as usize;
    let place = |n: usize| n as f64 / f64::from(EVEN_STARTS) * beat;
    // 1 for a time a whole number of beats away, 0 for one further than `width` from that.
    let near = |beats: f64, width: f64| (-((beats - beats.round()) * beat / width).powi(2)).exp();
    let all: f64 = clip.onset_strength.iter().map(|s| f64::from(*s)).sum();
    let hits: Vec<f64> = (0..starts)
        .map(|n| {
            let hits = clip.onsets.iter().zip(&clip.onset_strength);
            hits.map(|(at, strength)| {
                let beats = (at - place(n)) / beat;
                let half = HALF * near(beats - 0.5 - LATE_HALF, NEAR_HALF);
                f64::from(*strength) * (near(beats, NEAR) + half)
            })
            .sum::<f64>()
                / all.max(f64::MIN_POSITIVE)
        })
        .collect();
    let octaves = (60.0 / beat / clip.tempo_bpm).log2();
    let same = octaves.is_finite() && (octaves - octaves.round()).abs() <= TRACKED_TEMPO;
    let read = if same { clip.beats.as_slice() } else { &[] };
    let tracked: Vec<f64> = (0..starts)
        .map(|n| {
            let fit = |at: &f64| near((at - place(n)) / beat, NEAR);
            read.iter().map(fit).sum::<f64>() / read.len().max(1) as f64
        })
        .collect();
    let trust = TRACKED * f64::from(clip.tempo_confidence).clamp(0.0, 1.0);
    let fit = |n: usize| hits[n] + trust * tracked[n];
    let best = (0..starts).fold(0, |best, n| if fit(n) > fit(best) { n } else { best });
    // How much better `best` is than any place more than an eighth of a beat away.
    let lead = |fits: &[f64]| {
        let away = |n: usize| n.abs_diff(best).min(starts - n.abs_diff(best));
        let others = (0..starts).filter(|&n| away(n) > starts / 8);
        fits[best] - others.map(|n| fits[n]).fold(0.0, f64::max)
    };
    let mean = hits.iter().sum::<f64>() / starts as f64;
    let certain = lead(&hits) > CLEAR_LEAD * (hits[best] - mean) && lead(&tracked) > CLEAR_TRACKED;
    (place(best), certain)
}

/// How far the beats of `clip` lie from the even beats of its own mean tempo, seconds: the
/// largest distance. 0 with fewer than three beats.
#[must_use]
pub fn drift(clip: &Analysis) -> f64 {
    let Some((first, period)) = mean_beat(&clip.beats) else {
        return 0.0;
    };
    clip.beats
        .iter()
        .enumerate()
        .map(|(n, at)| (at - (first + n as f64 * period)).abs())
        .fold(0.0, f64::max)
}

/// The mean tempo of `clip` over all its beats, BPM: the straight line through them, so a long
/// clip is told more finely than from one beat to the next. The tempo as read when the line and
/// it do not agree, 0 without beats.
#[must_use]
pub fn mean_tempo(clip: &Analysis) -> f64 {
    match mean_beat(&clip.beats) {
        Some((_, period)) if (60.0 / period / clip.tempo_bpm - 1.0).abs() < 0.03 => 60.0 / period,
        _ => clip.tempo_bpm,
    }
}

/// The straight line through `beats`: its first beat and the seconds of one, `None` below three.
fn mean_beat(beats: &[f64]) -> Option<(f64, f64)> {
    let count = beats.len();
    if count < 3 {
        return None;
    }
    let middle = 0.5 * (count - 1) as f64;
    let mean = beats.iter().sum::<f64>() / count as f64;
    let (mut with, mut own) = (0.0, 0.0);
    for (n, at) in beats.iter().enumerate() {
        let from = n as f64 - middle;
        with += from * (at - mean);
        own += from * from;
    }
    let period = with / own;
    (period.is_finite() && period > 0.0).then_some((mean - middle * period, period))
}

/// The beats of `song` a straightened clip is heard on, seconds from the clip's own start:
/// `(clip second, heard second)` for every beat of the clip as it was read.
#[must_use]
pub fn beats_heard(clip: &Analysis, straight: &Straight) -> Vec<(f64, f64)> {
    let map = straight.plan.time_map();
    (0..clip.beats.len())
        .map(|n| time_at_beat(&clip.beats, n as f64))
        .filter(|at| (0.0..=clip.length_seconds).contains(at))
        .map(|at| (at, straight.plan.new_start_seconds + map.heard(at)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 44_100.0;

    /// A clip of `count` beats whose times `at` gives, in fours, each with a hit on it.
    fn beaten(count: usize, tempo: f64, at: impl Fn(usize) -> f64) -> Analysis {
        let beats: Vec<f64> = (0..count).map(at).collect();
        Analysis {
            sample_rate: RATE,
            length_seconds: beats[count - 1] + 60.0 / tempo,
            onsets: beats.clone(),
            onset_strength: vec![1.0; count],
            onset_clarity: vec![1.0; count],
            tempo_bpm: tempo,
            tempo_confidence: 1.0,
            beats,
            downbeat_scores: [2.0, 0.0, 0.0, 0.0],
            ..Analysis::default()
        }
    }

    fn song(tempo: f64) -> Song {
        Song {
            tempo,
            bar_beats: 4.0,
            clip_start: 0.0,
            snap: SNAP,
            bars: true,
            keep_start: true,
        }
    }

    #[test]
    fn the_count_with_the_least_stretching_is_taken_for_every_pair_of_tempos() {
        for clip in 55..=180 {
            for project in (80..=175).step_by(5) {
                let (clip, project) = (f64::from(clip), f64::from(project));
                let best = [0.25, 0.5, 1.0, 2.0, 4.0]
                    .iter()
                    .map(|times| clip * times)
                    .min_by(|a, b| {
                        let far = |t: f64| (t / project).log2().abs();
                        far(*a).total_cmp(&far(*b))
                    })
                    .unwrap();
                let told = nearest_octave(clip, project);
                // On the very middle of an octave both are as good.
                let same = |a: f64, b: f64| {
                    ((a / project).log2().abs() - (b / project).log2().abs()).abs() < 1.0e-9
                };
                assert!(same(told, best), "{clip} in {project}: {told}, not {best}");
                let read = beaten(24, clip, |n| n as f64 * 60.0 / clip);
                let straight = plan_straight(&read, &song(project)).unwrap();
                assert!(
                    same(straight.counted_tempo, best),
                    "{clip} in {project}: counted at {}",
                    straight.counted_tempo
                );
            }
        }
        assert!((nearest_octave(60.5, 115.0) - 121.0).abs() < 1.0e-9);
        assert!(nearest_octave(f64::NAN, 115.0).is_nan());
    }

    #[test]
    fn a_slow_vocal_is_counted_double_and_plays_five_percent_slower() {
        let clip = beaten(32, 60.5, |n| n as f64 * 60.0 / 60.5);
        let straight = plan_straight(&clip, &song(115.0)).unwrap();
        assert!((straight.counted_tempo - 121.0).abs() < 1.0e-6);
        assert!((straight.speed() - 115.0 / 121.0).abs() < 1.0e-6);
    }

    #[test]
    fn drifting_beats_land_on_the_beats_of_the_song() {
        // The tempo swells by 4 % and back over sixteen beats.
        let at = |n: usize| {
            let n = n as f64;
            1.0 + 0.6 * n + 0.06 * (std::f64::consts::TAU * n / 16.0).sin()
        };
        let clip = beaten(64, 100.0, at);
        assert!(drift(&clip) > 0.05);
        assert!(
            (mean_tempo(&clip) - 100.0).abs() < 0.2,
            "{}",
            mean_tempo(&clip)
        );
        let straight = plan_straight(&clip, &song(110.0)).unwrap();
        for (at, heard) in beats_heard(&clip, &straight) {
            let beats = heard * 110.0 / 60.0;
            assert!(
                (beats - beats.round()).abs() < 0.002,
                "the beat at {at} s is heard on beat {beats}"
            );
        }
    }

    #[test]
    fn the_pickup_stays_before_the_first_bar_or_the_clip_moves_a_bar_on() {
        // Two beats before the first bar line, one hit on each.
        let mut clip = beaten(34, 120.0, |n| n as f64 * 0.5);
        clip.downbeat_phase = 2;
        clip.downbeat_scores = [0.0, 0.0, 4.0, 0.0];
        let mut song = song(120.0);
        let kept = plan_straight(&clip, &song).unwrap();
        assert!(kept.plan.new_start_seconds >= 0.0);
        assert!((kept.first_bar.rem_euclid(2.0)).min(2.0 - kept.first_bar.rem_euclid(2.0)) < 1e-6);
        // Free to start before the song, and at bar five it stays where it is.
        song.keep_start = false;
        let free = plan_straight(&clip, &song).unwrap();
        assert!(free.plan.new_start_seconds <= 1.0 + 1.0e-6);
        song.clip_start = 7.0;
        song.keep_start = true;
        let later = plan_straight(&clip, &song).unwrap();
        assert!((later.plan.new_start_seconds - 7.0).abs() < 1.0e-6);
        assert!(
            (later.first_bar - 8.0).abs() < 1.0e-6,
            "{}",
            later.first_bar
        );
        assert_eq!(later.bars, 8);
    }

    #[test]
    fn a_lone_voice_stays_on_the_beat_next_to_where_it_was() {
        let mut clip = beaten(34, 120.0, |n| n as f64 * 0.5);
        clip.downbeat_phase = 2;
        clip.downbeat_scores = [0.0, 0.0, 4.0, 0.0];
        let mut song = song(120.0);
        song.clip_start = 8.1;
        song.bars = false;
        let straight = plan_straight(&clip, &song).unwrap();
        assert!((straight.plan.new_start_seconds - 8.0).abs() < 1.0e-6);
        song.bars = true;
        let straight = plan_straight(&clip, &song).unwrap();
        assert!(
            (straight.plan.new_start_seconds - 7.0).abs() < 1.0e-6
                || (straight.plan.new_start_seconds - 9.0).abs() < 1.0e-6
        );
    }

    #[test]
    fn a_song_in_three_gets_its_own_bar_lines() {
        let clip = beaten(30, 90.0, |n| n as f64 * 60.0 / 90.0);
        let mut song = song(90.0);
        song.bar_beats = 3.0;
        song.clip_start = 2.2;
        let straight = plan_straight(&clip, &song).unwrap();
        assert!((straight.plan.new_start_seconds - 2.0).abs() < 1.0e-6);
        assert!((straight.first_bar - 2.0).abs() < 1.0e-6);
    }

    #[test]
    fn a_known_tempo_puts_even_beats_under_the_hits() {
        // Hits on the beats of 121 BPM from 0.2 s on, read as something else.
        let beat = 60.0 / 121.0;
        let mut clip = beaten(32, 90.0, |n| 0.2 + n as f64 * beat);
        clip.beats = (0..20).map(|n| f64::from(n) * 60.0 / 90.0).collect();
        clip.no_beat = true;
        let (even, certain) = even_beats(&clip, 121.0);
        assert!(!certain, "what the tracker heard does not agree");
        assert!(even.has_reliable_beats());
        assert!((even.beats[0] - 0.2).abs() < 0.006, "{}", even.beats[0]);
        assert!(drift(&even) < 1.0e-9);
        let straight = plan_straight(&even, &song(115.0)).unwrap();
        assert!((straight.counted_tempo - 121.0).abs() < 1.0e-6);
        let map = straight.plan.time_map();
        for hit in &clip.onsets {
            let beats = (straight.plan.new_start_seconds + map.heard(*hit)) * 115.0 / 60.0;
            assert!(
                (beats - beats.round()).abs() < 0.02,
                "{hit} s: beat {beats}"
            );
        }
    }

    /// Hits of `(beat position, strength)` in every beat of 120 BPM, the first beat at 0.2 s, read
    /// with beats `tracked` beats beside them.
    fn sung(hits: &[(f64, f32)], tracked: f64) -> Analysis {
        let mut clip = beaten(48, 120.0, |n| 0.2 + (n as f64 + tracked) * 0.5);
        let all = (0..48).flat_map(|n| hits.iter().map(move |&(at, s)| (f64::from(n) + at, s)));
        (clip.onsets, clip.onset_strength) = all.map(|(at, s)| (0.2 + at * 0.5, s)).unzip();
        clip.onset_clarity = vec![1.0; clip.onsets.len()];
        clip
    }

    #[test]
    fn half_beats_sung_late_and_loud_are_not_taken_for_the_beats() {
        let mut clip = sung(&[(0.0, 1.0), (0.58, 1.15)], 0.0);
        clip.beats.clear();
        let (even, _) = even_beats(&clip, 120.0);
        assert!((even.beats[0] - 0.2).abs() < 0.011, "{}", even.beats[0]);
    }

    #[test]
    fn the_place_of_the_beat_is_certain_only_when_hits_and_beats_tell_the_same() {
        // On the beats, a few between.
        let (even, certain) = even_beats(&sung(&[(0.0, 1.0), (0.5, 0.3)], 0.0), 120.0);
        assert!((even.beats[0] - 0.2).abs() < 0.011 && certain);
        // As much on the half beats as on the beats.
        assert!(!even_beats(&sung(&[(0.0, 1.0), (0.5, 1.0)], 0.0), 120.0).1);
        // The beats were heard on the half beats.
        assert!(!even_beats(&sung(&[(0.0, 1.0), (0.5, 0.3)], 0.5), 120.0).1);
        // No hits at all.
        assert!(!even_beats(&sung(&[], 0.0), 120.0).1);
    }

    #[test]
    fn a_clip_without_a_beat_or_a_song_without_a_tempo_is_refused() {
        let mut clip = beaten(16, 100.0, |n| n as f64 * 0.6);
        assert_eq!(
            plan_straight(&clip, &song(0.0)),
            Err(PlanError::NoReferenceBeat)
        );
        clip.no_beat = true;
        assert_eq!(
            plan_straight(&clip, &song(100.0)),
            Err(PlanError::ClipTooShort)
        );
        assert_eq!(
            plan_straight(&Analysis::default(), &song(100.0)),
            Err(PlanError::EmptyClip)
        );
    }
}
