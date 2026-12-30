//! Master bus stage: glue compressor → width → master fader → true-peak limiter,
//! on the master track only. The DSP is `hyperion_dsp::bus_stage`; this module holds the
//! session description, the live parameters and the running state.
//!
//! `TrackDesc::master_stage` is `None` in every 1.x project: no state and no work, the render
//! stays bit-identical. With a stage whose sections are all off the mix passes unchanged and
//! no latency is added. The limiter's lookahead counts as the master track's latency, so the
//! delay compensation and the transport position stay right; switching the limiter on or off
//! therefore needs a new plan.

use hyperion_dsp::bus_stage::BusStage;
pub use hyperion_dsp::bus_stage::{
    BusStageSettings as MasterStageDesc, GlueSettings, LIMITER_LOOKAHEAD_SECONDS, LimiterSettings,
    WidthSettings,
};

/// One value of the master stage a live change sets
/// ([`TrackChange::MasterStage`](crate::plan::TrackChange::MasterStage)). Switches take 0 or
/// 1 (anything above 0.5 is on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MasterStageParam {
    /// Glue compressor on.
    GlueOn,
    /// Glue threshold, dBFS.
    GlueThresholdDb,
    /// Glue ratio.
    GlueRatio,
    /// Glue attack, ms.
    GlueAttackMs,
    /// Glue release, ms.
    GlueReleaseMs,
    /// Glue programme-dependent release.
    GlueAutoRelease,
    /// Glue makeup, dB.
    GlueMakeupDb,
    /// Glue dry/wet, 0 to 1.
    GlueMix,
    /// Width on.
    WidthOn,
    /// Side gain, 0 to 2.
    WidthAmount,
    /// Limiter on. Changes the latency: build a new plan instead (a live change is refused).
    LimiterOn,
    /// Limiter ceiling, dBTP (0 at most).
    LimiterCeilingDbtp,
    /// Limiter release, ms.
    LimiterReleaseMs,
}

/// Sets one value of `desc`; values are clamped to their ranges. Returns `false` for a value
/// that cannot move live ([`MasterStageParam::LimiterOn`]) or a value that is not finite.
pub fn set_param(desc: &mut MasterStageDesc, param: MasterStageParam, value: f32) -> bool {
    use MasterStageParam as P;
    if !value.is_finite() {
        return false;
    }
    let on = value > 0.5;
    match param {
        P::GlueOn => desc.glue.on = on,
        P::GlueThresholdDb => desc.glue.threshold_db = value.clamp(-60.0, 0.0),
        P::GlueRatio => desc.glue.ratio = value.clamp(1.0, 20.0),
        P::GlueAttackMs => desc.glue.attack_ms = value.clamp(0.0, 300.0),
        P::GlueReleaseMs => desc.glue.release_ms = value.clamp(1.0, 5000.0),
        P::GlueAutoRelease => desc.glue.auto_release = on,
        P::GlueMakeupDb => desc.glue.makeup_db = value.clamp(-24.0, 24.0),
        P::GlueMix => desc.glue.mix = value.clamp(0.0, 1.0),
        P::WidthOn => desc.width.on = on,
        P::WidthAmount => desc.width.amount = value.clamp(0.0, 2.0),
        P::LimiterOn => return false,
        P::LimiterCeilingDbtp => desc.limiter.ceiling_dbtp = value.clamp(-24.0, 0.0),
        P::LimiterReleaseMs => desc.limiter.release_ms = value.clamp(1.0, 5000.0),
    }
    true
}

/// The running stage of the master track.
#[derive(Debug, Clone)]
pub(crate) struct MasterStageRt {
    stage: BusStage,
    sample_rate: f64,
    /// The second channel of a mono master ([`Self::pre_fader_mono`]), `max_block` long: the
    /// stage runs on every master, so the lookahead counted as its latency always applies.
    twin: Vec<f32>,
}

impl MasterStageRt {
    /// A stage for `sample_rate` and blocks of up to `max_block` frames. Allocates.
    pub(crate) fn new(desc: MasterStageDesc, sample_rate: f64, max_block: usize) -> Self {
        Self {
            stage: BusStage::new(sample_rate, desc),
            sample_rate,
            twin: vec![0.0; max_block.max(1)],
        }
    }

    /// Latency in frames (the limiter's lookahead while it is on).
    pub(crate) fn latency(&self) -> u32 {
        u32::try_from(self.stage.latency()).unwrap_or(u32::MAX)
    }

    /// Takes over the running state of the stage of the previous plan and moves to this
    /// plan's settings (continuous values glide). A stage built for another sample rate is
    /// not taken over (its buffers are sized for that rate). Real-time safe: swaps and fills
    /// only.
    pub(crate) fn adopt(&mut self, old: &mut Self) {
        #[allow(
            clippy::float_cmp,
            reason = "the same configured rate, not a computed one"
        )]
        let same_rate = old.sample_rate == self.sample_rate;
        if !same_rate {
            return;
        }
        let settings = self.stage.settings();
        core::mem::swap(&mut self.stage, &mut old.stage);
        self.stage.set(settings);
    }

    /// A live change. Real-time safe.
    pub(crate) fn set(&mut self, param: MasterStageParam, value: f32) -> bool {
        let mut settings = self.stage.settings();
        if !set_param(&mut settings, param, value) {
            return false;
        }
        self.stage.set(settings);
        true
    }

    /// Glue and width, before the master fader. Real-time safe.
    pub(crate) fn pre_fader(&mut self, left: &mut [f32], right: &mut [f32]) {
        self.stage.process_pre_fader(left, right);
    }

    /// The limiter, after the master fader. Real-time safe.
    pub(crate) fn post_fader(&mut self, left: &mut [f32], right: &mut [f32]) {
        self.stage.process_post_fader(left, right);
    }

    /// [`Self::pre_fader`] on a one-channel master: the channel runs as both sides. Real-time
    /// safe.
    pub(crate) fn pre_fader_mono(&mut self, channel: &mut [f32]) {
        self.mono(channel, false);
    }

    /// [`Self::post_fader`] on a one-channel master. Real-time safe.
    pub(crate) fn post_fader_mono(&mut self, channel: &mut [f32]) {
        self.mono(channel, true);
    }

    fn mono(&mut self, channel: &mut [f32], post: bool) {
        let Self { stage, twin, .. } = self;
        let room = twin.len();
        for chunk in channel.chunks_mut(room) {
            let Some(side) = twin.get_mut(..chunk.len()) else {
                return;
            };
            side.copy_from_slice(chunk);
            if post {
                stage.process_post_fader(chunk, side);
            } else {
                stage.process_pre_fader(chunk, side);
            }
        }
    }

    /// Deepest glue and limiter reduction (dB, positive) since the last call.
    pub(crate) fn take_reduction_db(&mut self) -> (f32, f32) {
        self.stage.take_reduction_db()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_stage_is_off_with_auto_release_ready() {
        let desc = MasterStageDesc::default();
        assert!(!desc.glue.on && !desc.width.on && !desc.limiter.on);
        assert!(desc.glue.auto_release);
        assert_eq!(MasterStageRt::new(desc, 48_000.0, 64).latency(), 0);
    }

    #[test]
    fn a_mono_master_is_delayed_by_the_latency_it_reports() {
        let mut desc = MasterStageDesc::default();
        desc.limiter.on = true;
        let mut stage = MasterStageRt::new(desc, 48_000.0, 64);
        let latency = stage.latency() as usize;
        assert!(latency > 0);
        // Longer than the scratch side: the channel runs in pieces.
        let mut channel = vec![0.0f32; 300];
        channel[10] = 0.25;
        stage.pre_fader_mono(&mut channel);
        stage.post_fader_mono(&mut channel);
        let at = channel.iter().position(|s| s.abs() > 0.1);
        assert_eq!(
            at,
            Some(10 + latency),
            "the impulse leaves after the lookahead"
        );
    }

    #[test]
    fn live_values_clamp_and_the_limiter_switch_needs_a_plan() {
        let mut desc = MasterStageDesc::default();
        assert!(set_param(&mut desc, MasterStageParam::WidthAmount, 5.0));
        assert!((desc.width.amount - 2.0).abs() < f32::EPSILON);
        assert!(set_param(
            &mut desc,
            MasterStageParam::LimiterCeilingDbtp,
            3.0
        ));
        assert!(desc.limiter.ceiling_dbtp.abs() < f32::EPSILON);
        assert!(set_param(&mut desc, MasterStageParam::GlueOn, 1.0));
        assert!(desc.glue.on);
        assert!(!set_param(&mut desc, MasterStageParam::LimiterOn, 1.0));
        assert!(!set_param(&mut desc, MasterStageParam::GlueRatio, f32::NAN));
    }
}
