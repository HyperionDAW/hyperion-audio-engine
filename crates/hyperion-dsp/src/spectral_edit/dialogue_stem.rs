//! Dialogue Isolate when a stem model has found the voice: the levels and the separation of
//! [`DialogueIsolateTool`](super::dialogue::DialogueIsolateTool) on a voice that the caller
//! brings. Nothing here knows the model.
//!
//! The background is the input less the voice, so the two always sum back to the input, and
//! neutral levels give it back sample for sample.

use super::document::Planar;
use super::module::Params;
use super::ops::default_stft_for;
use super::separation::part_gain;
use super::stft::{DEFAULT_CHUNK_FRAMES, OfflineStft, process_blocks};
use super::{Job, SpectralError, db_to_gain};
use crate::spectral::Complex32;

/// The separation (as a share) at which the voice stays as it was found.
const PLAIN_SEPARATION: f64 = 0.6;
/// A threshold (in dB) under which nothing is shared again.
const LEAST_THRESHOLD: f32 = 0.01;
/// Keeps the shares of silent bins finite.
const TINY_POWER: f32 = 1.0e-20;

/// Sets the levels of `voice` and of the rest of `audio` by `params`, those of Dialogue Isolate.
/// `voice` is what a model took for the voice in `audio`, with the same channels and length.
///
/// # Errors
/// [`SpectralError::ChannelLengthMismatch`] for a voice of another shape, cancellation and the
/// STFT errors; `audio` stays as it was then.
pub fn isolate_with_voice(
    audio: &mut [Vec<f32>],
    voice: &[Vec<f32>],
    sample_rate: f64,
    params: &Params,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let same_shape =
        audio.len() == voice.len() && audio.iter().zip(voice).all(|(a, v)| a.len() == v.len());
    if !same_shape {
        return Err(SpectralError::ChannelLengthMismatch);
    }
    let voice_gain = part_gain(params, "dialogue");
    let rest_gain = part_gain(params, "background");
    // More separation takes more for background, 10 dB from end to end.
    let threshold_db = (10.0 * (params.get("separation") / 100.0 - PLAIN_SEPARATION)) as f32;
    let shared;
    let voice = if threshold_db.abs() < LEAST_THRESHOLD {
        voice
    } else {
        shared = share_again(audio, voice, sample_rate, threshold_db, job)?;
        shared.as_slice()
    };
    job.report(1.0)?;
    for (channel, voice) in audio.iter_mut().zip(voice) {
        for (x, v) in channel.iter_mut().zip(voice) {
            // voice_gain * v + rest_gain * (x - v), in the order that is exact for equal levels.
            *x = rest_gain * *x + (voice_gain - rest_gain) * v;
        }
    }
    Ok(())
}

/// The voice after sharing every spot again: over 0 dB it gives away what is mostly background,
/// under 0 dB it takes what is mostly voice from the background.
fn share_again(
    audio: &[Vec<f32>],
    voice: &[Vec<f32>],
    sample_rate: f64,
    threshold_db: f32,
    job: &mut Job<'_>,
) -> Result<Planar, SpectralError> {
    let layout = default_stft_for(sample_rate, 1);
    let mut stft = OfflineStft::new(layout)?;
    // How many more times the power of the other part counts.
    let extra = db_to_gain(threshold_db.abs()).powi(2) - 1.0;
    let input: Vec<&[f32]> = voice.iter().map(Vec::as_slice).collect();
    // Of the frame at hand: the background, `[channel][bin]`, and the powers of the voice and
    // of the background over all channels.
    let mut rest = vec![vec![Complex32::new(0.0, 0.0); layout.bins()]; audio.len()];
    let mut powers = vec![(0.0f32, 0.0f32); layout.bins()];
    process_blocks(&input, &layout, 0, DEFAULT_CHUNK_FRAMES, job, |block| {
        for f in block.owned() {
            let start = layout.frame_start(block.first_frame() + f);
            powers.fill((0.0, 0.0));
            for (ch, (rest, audio)) in rest.iter_mut().zip(audio).enumerate() {
                stft.forward(audio, start, rest);
                let bins = rest.iter_mut().zip(block.frame(ch, f));
                for ((r, v), (own, other)) in bins.zip(&mut powers) {
                    *r -= *v;
                    *own += v.norm_sqr();
                    *other += r.norm_sqr();
                }
            }
            for (ch, rest) in rest.iter().enumerate() {
                let bins = block.frame_mut(ch, f).iter_mut().zip(rest);
                for ((v, r), (own, other)) in bins.zip(&powers) {
                    if threshold_db > 0.0 {
                        *v *= own / (own + extra * other + TINY_POWER);
                    } else {
                        *v += *r * (extra * own / (other + extra * own + TINY_POWER));
                    }
                }
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use core::sync::atomic::AtomicBool;

    use super::*;
    use crate::spectral_edit::dialogue::DialogueIsolateTool;
    use crate::spectral_edit::module::SpectralModule;
    use crate::spectral_edit::utility::rms;
    use crate::spectral_edit::utility::tests::{SR, sine};

    /// The tool's parameters with `set` changed.
    fn params(set: &[(&str, f64)]) -> Params {
        let specs = DialogueIsolateTool.params();
        let mut p = Params::defaults(specs);
        for (id, v) in set {
            assert!(p.set(specs, id, *v), "{id}");
        }
        p
    }

    fn sum(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(a, b)| a + b).collect()
    }

    /// A voice and a music, one tone each.
    fn parts() -> (Vec<f32>, Vec<f32>) {
        (sine(440.0, 0.2, 2.0), sine(1_000.0, 0.2, 2.0))
    }

    /// `input` of one channel with the settings `set`, the voice being `voice`.
    fn isolate(input: &[f32], voice: &[f32], set: &[(&str, f64)]) -> Vec<f32> {
        let mut audio = vec![input.to_vec()];
        let (voice, params) = ([voice.to_vec()], params(set));
        isolate_with_voice(&mut audio, &voice, SR, &params, &mut Job::new()).unwrap();
        audio.remove(0)
    }

    #[test]
    fn neutral_levels_give_the_input_back_sample_for_sample() {
        let (voice, music) = parts();
        let x = sum(&voice, &music);
        for separation in [0.0, 60.0, 100.0] {
            let set = [("background", 0.0), ("separation", separation)];
            assert!(isolate(&x, &voice, &set) == x, "separation {separation}");
        }
    }

    #[test]
    fn the_background_is_what_the_voice_leaves() {
        let (voice, music) = parts();
        let x = sum(&voice, &music);
        // Nothing of the background: the voice as it was found.
        assert!(isolate(&x, &voice, &[("background", -60.0)]) == voice);
        let out = isolate(&x, &voice, &[("dialogue", -6.0), ("background", -18.0)]);
        let (voice_gain, music_gain) = (db_to_gain(-6.0), db_to_gain(-18.0));
        for ((o, v), m) in out.iter().zip(&voice).zip(&music) {
            assert!((o - (voice_gain * v + music_gain * m)).abs() < 1e-6);
        }
    }

    #[test]
    fn more_separation_takes_more_for_background() {
        let (voice, music) = parts();
        let x = sum(&voice, &music);
        // A tenth of the music went with the voice.
        let found: Vec<f32> = voice.iter().zip(&music).map(|(v, m)| v + 0.1 * m).collect();
        let left = |separation: f64| {
            let set = [("background", -60.0), ("separation", separation)];
            let out = isolate(&x, &found, &set);
            let rest: Vec<f32> = out.iter().zip(&voice).map(|(o, v)| o - v).collect();
            rms(&[rest[9_600..rest.len() - 9_600].to_vec()])
        };
        let (most, plain, least) = (left(100.0), left(60.0), left(0.0));
        assert!(most < 0.1 * plain, "{most} of {plain}");
        assert!(least > 1.2 * plain, "{least} of {plain}");
    }

    #[test]
    fn a_voice_of_another_shape_and_a_stop_leave_the_sound_alone() {
        let (voice, music) = parts();
        let x = sum(&voice, &music);
        let mut audio = vec![x.clone(), x.clone()];
        for bad in [
            vec![voice.clone()],
            vec![voice.clone(), voice[1..].to_vec()],
        ] {
            let out = isolate_with_voice(&mut audio, &bad, SR, &params(&[]), &mut Job::new());
            assert_eq!(out, Err(SpectralError::ChannelLengthMismatch));
        }
        let stopped = AtomicBool::new(true);
        let found = [voice.clone(), voice];
        for separation in [60.0, 100.0] {
            let p = params(&[("separation", separation)]);
            let mut job = Job::new().with_cancel(&stopped);
            let out = isolate_with_voice(&mut audio, &found, SR, &p, &mut job);
            assert_eq!(out, Err(SpectralError::Cancelled));
        }
        assert!(audio == [x.clone(), x]);
    }

    #[test]
    fn silence_and_very_short_sounds_are_fine() {
        for n in [0usize, 1, 100, 5_000] {
            for x in [vec![0.0f32; n], sine(440.0, 0.2, 1.0)[..n].to_vec()] {
                let voice: Vec<f32> = x.iter().map(|x| 0.5 * x).collect();
                for separation in [0.0, 100.0] {
                    let out = isolate(&x, &voice, &[("separation", separation)]);
                    assert_eq!(out.len(), n);
                    assert!(out.iter().all(|v| v.is_finite()));
                }
            }
        }
    }

    #[test]
    fn the_default_separation_takes_the_voice_as_it_was_found() {
        let default = params(&[]).get("separation");
        assert!((default - 100.0 * PLAIN_SEPARATION).abs() < 1e-9);
    }
}
