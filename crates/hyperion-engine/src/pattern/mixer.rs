//! Pattern mixer: per-pattern bus of up to 64 channels with sanitize, 3-band EQ, swap,
//! gain/pan and sends in the snapshot's topological order, plus the Pattern-mode wrap bridge. A
//! channel's plug-in inserts run in front of its EQ.

use std::f32::consts::PI;

use hyperion_core::TransportInfo;

use super::model::{ChannelParams, EqParams, MIXER_CHANNELS, MixerSnapshot};
use super::player::PlayerStats;

/// Normalised biquad coefficients (RBJ cookbook, `f32` like the legacy EQ).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Coeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Coeffs {
    fn low_shelf(sr: f32, frequency: f32, gain_db: f32, q: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * frequency / sr;
        let alpha = w0.sin() / 2.0 * ((a + 1.0 / a) * (1.0 / q - 1.0) + 2.0).sqrt();
        let cos = w0.cos();
        let sa = a.sqrt();
        let a0 = (a + 1.0) + (a - 1.0) * cos + 2.0 * sa * alpha;
        Self {
            b0: (a * ((a + 1.0) - (a - 1.0) * cos + 2.0 * sa * alpha)) / a0,
            b1: (2.0 * a * ((a - 1.0) - (a + 1.0) * cos)) / a0,
            b2: (a * ((a + 1.0) - (a - 1.0) * cos - 2.0 * sa * alpha)) / a0,
            a1: (-2.0 * ((a - 1.0) + (a + 1.0) * cos)) / a0,
            a2: ((a + 1.0) + (a - 1.0) * cos - 2.0 * sa * alpha) / a0,
        }
    }

    fn high_shelf(sr: f32, frequency: f32, gain_db: f32, q: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * frequency / sr;
        let alpha = w0.sin() / 2.0 * ((a + 1.0 / a) * (1.0 / q - 1.0) + 2.0).sqrt();
        let cos = w0.cos();
        let sa = a.sqrt();
        let a0 = (a + 1.0) - (a - 1.0) * cos + 2.0 * sa * alpha;
        Self {
            b0: (a * ((a + 1.0) + (a - 1.0) * cos + 2.0 * sa * alpha)) / a0,
            b1: (-2.0 * a * ((a - 1.0) + (a + 1.0) * cos)) / a0,
            b2: (a * ((a + 1.0) + (a - 1.0) * cos - 2.0 * sa * alpha)) / a0,
            a1: (2.0 * ((a - 1.0) - (a + 1.0) * cos)) / a0,
            a2: ((a + 1.0) - (a - 1.0) * cos - 2.0 * sa * alpha) / a0,
        }
    }

    fn peaking(sr: f32, frequency: f32, gain_db: f32, q: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * frequency / sr;
        let alpha = w0.sin() / (2.0 * q);
        let cos = w0.cos();
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cos) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha / a) / a0,
        }
    }

    /// The three bands of `eq` (frequencies are also kept below
    /// 0.49 * sr so low sample rates cannot produce an unstable band).
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the legacy EQ computes in f32"
    )]
    pub(crate) fn bands(eq: &EqParams, sample_rate: f64) -> [Self; 3] {
        let sr = sample_rate as f32;
        let nyq = sr * 0.49;
        [
            Self::low_shelf(
                sr,
                eq.low_freq.clamp(20.0, 500.0).min(nyq),
                eq.low_gain_db,
                eq.low_q.clamp(0.3, 2.0),
            ),
            Self::peaking(
                sr,
                eq.mid_freq.clamp(500.0, 5000.0).min(nyq),
                eq.mid_gain_db,
                eq.mid_q.clamp(0.3, 8.0),
            ),
            Self::high_shelf(
                sr,
                eq.high_freq.clamp(5000.0, 20_000.0).min(nyq),
                eq.high_gain_db,
                eq.high_q.clamp(0.3, 2.0),
            ),
        ]
    }
}

/// Direct-form-I state of one biquad.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct BiquadState {
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl BiquadState {
    /// Non-finite and |y| < 1e-15 outputs become 0.
    pub(crate) fn process(&mut self, c: &Coeffs, x: f32) -> f32 {
        let mut y = c.b0 * x + c.b1 * self.x1 + c.b2 * self.x2 - c.a1 * self.y1 - c.a2 * self.y2;
        if !y.is_finite() || y.abs() < 1.0e-15 {
            y = 0.0;
        }
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }

    fn is_zero(&self) -> bool {
        self.x1.to_bits() | self.x2.to_bits() | self.y1.to_bits() | self.y2.to_bits() == 0
    }
}

/// State of one channel: separate left and right EQ histories, and the gains the last
/// block ended on, so a changed fader, pan or send level ramps over the next block instead of
/// stepping (legacy stepped).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ChannelState {
    eq: [[BiquadState; 3]; 2],
    /// Left and right gain (volume, phase and pan) applied at the end of the last block.
    gain: [f32; 2],
    /// Send level applied at the end of the last block, per destination.
    sends: [f32; MIXER_CHANNELS],
    /// The sends that existed in the last block: a new send starts at its level (connecting
    /// steps, as in legacy).
    send_mask: u64,
    /// `gain` and `sends` hold a block's values (cleared by a reset: the next block starts at
    /// its targets).
    primed: bool,
}

impl Default for ChannelState {
    fn default() -> Self {
        Self {
            eq: [[BiquadState::default(); 3]; 2],
            gain: [0.0; 2],
            sends: [0.0; MIXER_CHANNELS],
            send_mask: 0,
            primed: false,
        }
    }
}

impl ChannelState {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Where the send to `d` starts this block: the level the last block ended on, or `target`
    /// for a send that is new (or after a reset).
    fn send_from(&self, d: usize, target: f32) -> f32 {
        if self.primed && self.send_mask & (1u64 << d) != 0 {
            self.sends[d]
        } else {
            target
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.eq.iter().flatten().all(BiquadState::is_zero)
    }
}

/// Mixer state of one pattern (each pattern has its own).
#[derive(Debug, Clone)]
pub(crate) struct PatternMixerState {
    pub(crate) channels: [ChannelState; MIXER_CHANNELS],
    /// Some EQ still holds signal: keep mixing the pattern until it decays.
    pub(crate) live: bool,
}

impl Default for PatternMixerState {
    #[expect(
        clippy::large_stack_arrays,
        reason = "64 channels (~30 KB); built off the audio thread when a player is made"
    )]
    fn default() -> Self {
        Self {
            channels: [ChannelState::default(); MIXER_CHANNELS],
            live: false,
        }
    }
}

impl PatternMixerState {
    pub(crate) fn reset(&mut self) {
        for c in &mut self.channels {
            c.reset();
        }
        self.live = false;
    }
}

/// The stereo scratch buses (one per channel slot) of one pattern pass.
#[derive(Debug, Clone)]
pub(crate) struct MixScratch {
    bufs: Box<[f32]>,
    max_block: usize,
    /// Something was added into the channel this pass.
    pub(crate) touched: [bool; MIXER_CHANNELS],
    dirty: [bool; MIXER_CHANNELS],
}

impl MixScratch {
    pub(crate) fn new(max_block: usize) -> Self {
        Self {
            bufs: vec![0.0; MIXER_CHANNELS * 2 * max_block].into_boxed_slice(),
            max_block,
            touched: [false; MIXER_CHANNELS],
            dirty: [false; MIXER_CHANNELS],
        }
    }

    /// Zeroes every channel written since the last clear.
    pub(crate) fn clear(&mut self) {
        let mb = self.max_block;
        for c in 0..MIXER_CHANNELS {
            if self.dirty[c] {
                self.bufs[c * 2 * mb..(c + 1) * 2 * mb].fill(0.0);
            }
        }
        self.touched = [false; MIXER_CHANNELS];
        self.dirty = [false; MIXER_CHANNELS];
    }

    /// Left and right of channel `c` for writing.
    pub(crate) fn pair_mut(&mut self, c: usize, n: usize) -> (&mut [f32], &mut [f32]) {
        let mb = self.max_block;
        let n = n.min(mb);
        self.dirty[c] = true;
        let (l, r) = self.bufs[c * 2 * mb..(c + 1) * 2 * mb].split_at_mut(mb);
        (&mut l[..n], &mut r[..n])
    }

    /// Block peak (largest |sample|) and sum of squares of the left and of the right side of
    /// channel `c` over the first `n` frames, in one pass (a non-finite sample adds no
    /// energy); both zero for a channel nothing was written to this pass.
    pub(crate) fn peak_energy(&self, c: usize, n: usize) -> ([f32; 2], [f64; 2]) {
        if !(self.touched[c] || self.dirty[c]) {
            return ([0.0; 2], [0.0; 2]);
        }
        let (left, right) = self.pair(c, n);
        let side = |x: &[f32]| {
            x.iter().fold((0.0f32, 0.0f64), |(peak, sum), s| {
                let e = if s.is_finite() {
                    f64::from(*s) * f64::from(*s)
                } else {
                    0.0
                };
                (peak.max(s.abs()), sum + e)
            })
        };
        let (lp, le) = side(left);
        let (rp, re) = side(right);
        ([lp, rp], [le, re])
    }

    /// Left and right of channel `c`.
    pub(crate) fn pair(&self, c: usize, n: usize) -> (&[f32], &[f32]) {
        let mb = self.max_block;
        let n = n.min(mb);
        let (l, r) = self.bufs[c * 2 * mb..(c + 1) * 2 * mb].split_at(mb);
        (&l[..n], &r[..n])
    }

    fn clear_channel(&mut self, c: usize, n: usize) {
        let (l, r) = self.pair_mut(c, n);
        l.fill(0.0);
        r.fill(0.0);
    }

    /// `dst += src * level` on both sides, the level moving linearly from `from_level` to
    /// `to_level` over the `n` frames (reaching `to_level` on the last one); constant when they
    /// are equal.
    fn add_scaled_ramped(
        &mut self,
        src: usize,
        dst: usize,
        from_level: f32,
        to_level: f32,
        n: usize,
    ) {
        if src == dst {
            return;
        }
        let mb = self.max_block;
        let n = n.min(mb);
        self.dirty[dst] = true;
        self.touched[dst] = true;
        for side in 0..2 {
            let s = (src * 2 + side) * mb;
            let d = (dst * 2 + side) * mb;
            let (from, to) = if s < d {
                let (a, b) = self.bufs.split_at_mut(d);
                (&a[s..s + n], &mut b[..n])
            } else {
                let (a, b) = self.bufs.split_at_mut(s);
                (&b[..n], &mut a[d..d + n])
            };
            // Exactly the same level: no ramp.
            if from_level.to_bits() == to_level.to_bits() {
                for (y, x) in to.iter_mut().zip(from) {
                    *y += *x * to_level;
                }
            } else {
                for (i, (y, x)) in to.iter_mut().zip(from).enumerate() {
                    *y += *x * ramp_at(from_level, to_level, i, n);
                }
            }
        }
    }
}

/// Level at frame `i` of a linear ramp from `from` to `to` over `n` frames: `to` on the last.
#[allow(
    clippy::cast_precision_loss,
    reason = "block lengths are far below 2^24"
)]
fn ramp_at(from: f32, to: f32, i: usize, n: usize) -> f32 {
    if i + 1 >= n {
        to
    } else {
        from + (to - from) * ((i + 1) as f32 / n as f32)
    }
}

/// `x *= gain` over the block, the gain moving linearly from `from` to `to`.
fn apply_gain_ramped(x: &mut [f32], from: f32, to: f32) {
    if from.to_bits() == to.to_bits() {
        for v in x.iter_mut() {
            *v *= to;
        }
    } else {
        let n = x.len();
        for (i, v) in x.iter_mut().enumerate() {
            *v *= ramp_at(from, to, i, n);
        }
    }
}

/// The insert effects of the pattern mixer channels: each channel's chain processes the summed
/// audio of everything routed to the channel, in front of its EQ, fader and sends. The engine's
/// plan implements it with the processors it hosts;
/// the player only calls in.
pub trait ChannelInserts {
    /// Runs the chain of `channel` (0 = master) of `pattern` over the block, in place.
    /// Returns `false` when the channel has no chain (nothing was done). Real-time safe.
    fn process(
        &mut self,
        pattern: usize,
        channel: usize,
        left: &mut [f32],
        right: &mut [f32],
        transport: &TransportInfo,
    ) -> bool;

    /// The chain of the channel still sounds without input (an effect tail): the channel is
    /// processed although nothing feeds it.
    fn ringing(&self, pattern: usize, channel: usize) -> bool;

    /// Any chain of `pattern` still sounds.
    fn any_ringing(&self, pattern: usize) -> bool;

    /// The channels of `pattern` that listen to a key whether they sound or not, one bit per
    /// channel: they are processed although nothing feeds them, so a compressor is already down
    /// when their next note starts, at the same sample at every block size. The default has
    /// none. Real-time safe.
    fn listening(&self, pattern: usize) -> u64 {
        let _ = pattern;
        0
    }

    /// The next chunk starts at timeline sample `position` of the arrangement (Song mode while
    /// the arrangement plays), or has no timeline position (`None`: Pattern mode, stopped).
    /// `discontinuity`: the chunk follows a locate or a start. Called before the chunk's
    /// channels are processed; the default ignores it. Real-time safe.
    fn chunk_at(&mut self, position: Option<i64>, discontinuity: bool) {
        let _ = (position, discontinuity);
    }

    /// Pattern mode while it plays: the chunk that [`chunk_at`](Self::chunk_at) announced sits
    /// at sample `position` of the pattern from `frame` on; called in order, once more for every
    /// loop end inside the chunk, before its channels are processed. The default ignores it.
    /// Real-time safe.
    fn stretch_at(&mut self, frame: usize, position: i64) {
        let _ = (frame, position);
    }

    /// The sidechain keys of `channel`'s chain for the block, read from the channels that ran
    /// before it ([`KeySources`]); called right in front of [`process`](Self::process) on the
    /// same channel. The default has no keyed slots. Real-time safe.
    fn keys(&mut self, pattern: usize, channel: usize, sources: &KeySources<'_>) {
        let _ = (pattern, channel, sources);
    }

    /// The next chunk covers `frames` frames from frame `offset` of the render call on (a call
    /// longer than the player's block is split). The default ignores it. Real-time safe.
    fn chunk_frames(&mut self, offset: usize, frames: usize) {
        let _ = (offset, frames);
    }

    /// The channels of `pattern` that hear audio from outside the pattern this chunk (sends of
    /// other tracks and patterns), one bit per channel. The pattern is mixed although nothing in
    /// it plays. The default has none. Real-time safe.
    fn receives(&self, pattern: usize) -> u64 {
        let _ = pattern;
        0
    }

    /// Adds the outside audio of `channel` for the chunk, in front of its chain. Called for the
    /// channels of [`receives`](Self::receives) only. Real-time safe.
    fn receive(&mut self, pattern: usize, channel: usize, left: &mut [f32], right: &mut [f32]) {
        let _ = (pattern, channel, left, right);
    }

    /// The channels of `pattern` whose output somebody outside the pattern hears (keys and
    /// sends), one bit per channel. The default has none. Real-time safe.
    fn tapped(&self, pattern: usize) -> u64 {
        let _ = pattern;
        0
    }

    /// The output of `channel` for the chunk, behind its whole stage (a muted channel gives
    /// silence). Called for the channels of [`tapped`](Self::tapped) only. Real-time safe.
    fn tap(&mut self, pattern: usize, channel: usize, left: &[f32], right: &[f32]) {
        let _ = (pattern, channel, left, right);
    }
}

/// The channel numbers of the set bits of `mask`, ascending.
fn channels_of(mut mask: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let channel = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(channel)
    })
}

/// What a sidechain source channel gives a keyed slot this block ([`KeySources::tap`]).
#[derive(Debug, Clone, Copy)]
pub enum KeyTap<'a> {
    /// Not a source: channel 0, the keyed channel itself or past the last channel. It does
    /// not count.
    None,
    /// An inactive source (disabled, muted, or not soloed while another channel is): it
    /// counts, as silence, so the other sources keep their share.
    Silent,
    /// The source's output this block (behind its inserts, EQ, fader and pan), left and right.
    Audio(&'a [f32], &'a [f32]),
}

/// The pattern mixer channels a keyed slot can read while its channel runs: the sources ran
/// before it (the processing order puts a channel's sidechain sources first), so their
/// buffers hold their output for the block.
#[derive(Debug)]
pub struct KeySources<'a> {
    scratch: &'a MixScratch,
    frames: usize,
    target: usize,
    active: u64,
}

impl<'a> KeySources<'a> {
    /// Frames in the block.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// What `source` (a channel number, `1..MIXER_CHANNELS`) gives the channel being keyed.
    #[must_use]
    pub fn tap(&self, source: u8) -> KeyTap<'a> {
        let s = usize::from(source);
        if s == 0 || s >= MIXER_CHANNELS || s == self.target {
            return KeyTap::None;
        }
        if self.active & (1u64 << s) == 0 {
            return KeyTap::Silent;
        }
        let (l, r) = self.scratch.pair(s, self.frames);
        KeyTap::Audio(l, r)
    }
}

/// A pattern mixer without insert effects.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoInserts;

impl ChannelInserts for NoInserts {
    fn process(
        &mut self,
        _pattern: usize,
        _channel: usize,
        _left: &mut [f32],
        _right: &mut [f32],
        _transport: &TransportInfo,
    ) -> bool {
        false
    }

    fn ringing(&self, _pattern: usize, _channel: usize) -> bool {
        false
    }

    fn any_ringing(&self, _pattern: usize) -> bool {
        false
    }
}

/// What the insert chains of one pattern's channels need for a block.
pub(crate) struct InsertCall<'a> {
    pub(crate) inserts: &'a mut dyn ChannelInserts,
    pub(crate) pattern: usize,
    pub(crate) transport: &'a TransportInfo,
}

/// Channel stage: sanitize, insert chain, EQ, swap, gain/pan.
#[allow(
    clippy::too_many_arguments,
    reason = "the block context of one channel"
)]
fn channel_stage(
    params: &ChannelParams,
    state: &mut ChannelState,
    scratch: &mut MixScratch,
    c: usize,
    n: usize,
    sample_rate: f64,
    stats: &mut PlayerStats,
    call: &mut InsertCall<'_>,
    active: u64,
) {
    // The keyed slots of the channel's chain read their sources first.
    call.inserts.keys(
        call.pattern,
        c,
        &KeySources {
            scratch,
            frames: n.min(scratch.max_block),
            target: c,
            active,
        },
    );
    let (l, r) = scratch.pair_mut(c, n);
    let mut repaired = false;
    for x in l.iter_mut().chain(r.iter_mut()) {
        if !x.is_finite() {
            *x = 0.0;
            repaired = true;
        }
    }
    if repaired {
        stats.channel_repairs += 1;
        state.reset();
    }
    // The channel's insert chain; what it returns is made safe again (legacy: a chain that
    // produced non-finite samples also resets the EQ).
    if call.inserts.process(call.pattern, c, l, r, call.transport) {
        let mut repaired = false;
        for x in l.iter_mut().chain(r.iter_mut()) {
            if !x.is_finite() {
                *x = 0.0;
                repaired = true;
            }
        }
        if repaired {
            stats.channel_repairs += 1;
            state.reset();
        }
    }
    if !params.eq.bypass {
        let bands = Coeffs::bands(&params.eq, sample_rate);
        let [sl, sr] = &mut state.eq;
        for x in l.iter_mut() {
            let mut y = *x;
            for (b, s) in bands.iter().zip(sl.iter_mut()) {
                y = s.process(b, y);
            }
            *x = y;
        }
        for x in r.iter_mut() {
            let mut y = *x;
            for (b, s) in bands.iter().zip(sr.iter_mut()) {
                y = s.process(b, y);
            }
            *x = y;
        }
    }
    if params.swap {
        for (a, b) in l.iter_mut().zip(r.iter_mut()) {
            std::mem::swap(a, b);
        }
    }
    let vol = if params.phase_invert {
        -params.volume
    } else {
        params.volume
    };
    let p = params.pan.clamp(-1.0, 1.0);
    let gl = if p <= 0.0 { 1.0 } else { 1.0 - p };
    let gr = if p >= 0.0 { 1.0 } else { 1.0 + p };
    let target = [vol * gl, vol * gr];
    let from = if state.primed { state.gain } else { target };
    apply_gain_ramped(l, from[0], target[0]);
    apply_gain_ramped(r, from[1], target[1]);
    state.gain = target;
}

/// Serial mixer pass of one pattern over the first `n` frames of `scratch`; the master
/// result is left in channel 0.
#[cfg(test)]
pub(crate) fn mix_pattern(
    mixer: &MixerSnapshot,
    state: &mut PatternMixerState,
    scratch: &mut MixScratch,
    n: usize,
    sample_rate: f64,
    stats: &mut PlayerStats,
) {
    let mut call = InsertCall {
        inserts: &mut NoInserts,
        pattern: 0,
        transport: &TransportInfo::default(),
    };
    mix_pattern_with(mixer, state, scratch, n, sample_rate, stats, &mut call);
}

/// [`mix_pattern`] with the channels' insert chains.
pub(crate) fn mix_pattern_with(
    mixer: &MixerSnapshot,
    state: &mut PatternMixerState,
    scratch: &mut MixScratch,
    n: usize,
    sample_rate: f64,
    stats: &mut PlayerStats,
    call: &mut InsertCall<'_>,
) {
    // What other tracks and patterns send into the channels.
    for c in channels_of(call.inserts.receives(call.pattern)) {
        let (left, right) = scratch.pair_mut(c, n);
        call.inserts.receive(call.pattern, c, left, right);
        scratch.touched[c] = true;
    }
    let listening = call.inserts.listening(call.pattern);
    // The channels a sidechain key hears this block.
    let active = (1..MIXER_CHANNELS)
        .filter(|&c| mixer.is_active(c))
        .fold(0u64, |mask, c| mask | 1u64 << c);
    for &c in mixer.order.iter() {
        let c = usize::from(c);
        if !mixer.is_active(c) {
            if scratch.touched[c] || scratch.dirty[c] {
                scratch.clear_channel(c, n);
            }
            continue;
        }
        if !scratch.touched[c]
            && state.channels[c].is_zero()
            && listening & (1u64 << c) == 0
            && !call.inserts.ringing(call.pattern, c)
        {
            // Silence in, silence out: the stage and the sends would only add zeros.
            continue;
        }
        if !scratch.touched[c] {
            // A ringing chain adds its tail to the channel and to its sends; a listening one
            // follows its key.
            scratch.touched[c] = true;
            scratch.dirty[c] = true;
        }
        let params = &mixer.channels[c];
        channel_stage(
            params,
            &mut state.channels[c],
            scratch,
            c,
            n,
            sample_rate,
            stats,
            call,
            active,
        );
        let state = &mut state.channels[c];
        for d in 0..MIXER_CHANNELS {
            if d != c && params.sends_to(d) {
                let to = params.sends[d];
                scratch.add_scaled_ramped(c, d, state.send_from(d, to), to, n);
                state.sends[d] = to;
            }
        }
        state.send_mask = params.send_mask;
        state.primed = true;
    }
    let master = &mixer.channels[0];
    if master.enabled && !master.mute {
        if scratch.touched[0]
            || !state.channels[0].is_zero()
            || listening & 1 != 0
            || call.inserts.ringing(call.pattern, 0)
        {
            scratch.dirty[0] = true;
            channel_stage(
                master,
                &mut state.channels[0],
                scratch,
                0,
                n,
                sample_rate,
                stats,
                call,
                active,
            );
            state.channels[0].primed = true;
        }
    } else if scratch.touched[0] || scratch.dirty[0] {
        scratch.clear_channel(0, n);
    }
    // What other tracks and patterns hear of the channels.
    for c in channels_of(call.inserts.tapped(call.pattern)) {
        let (left, right) = scratch.pair(c, n);
        call.inserts.tap(call.pattern, c, left, right);
    }
    state.live =
        state.channels.iter().any(|c| !c.is_zero()) || call.inserts.any_ringing(call.pattern);
}

/// Pattern-mode wrap bridge: a short linear ramp from the previous output sample at
/// every pattern/selection wrap. The ramp continues into the next call when a wrap lands near a
/// block end (the legacy ramp was cut at the block end).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Bridge {
    anchor: [f32; 2],
    anchor_valid: bool,
    from: [f32; 2],
    pos: usize,
    len: usize,
}

impl Bridge {
    pub(crate) fn invalidate(&mut self) {
        *self = Self::default();
    }

    /// Applies the bridge to `l`/`r`, starting a ramp at every frame in `wraps` (ascending; frame 0
    /// means the wrap fell exactly between the previous call and this one).
    #[allow(
        clippy::cast_precision_loss,
        reason = "ramp lengths are at most 48 samples"
    )]
    pub(crate) fn apply(&mut self, l: &mut [f32], r: &mut [f32], wraps: &[usize], len: usize) {
        let n = l.len().min(r.len());
        let mut next = wraps.iter().copied().peekable();
        for f in 0..n {
            while next.peek().is_some_and(|&w| w < f) {
                next.next();
            }
            if next.peek() == Some(&f) {
                next.next();
                let anchor = if f > 0 {
                    Some([l[f - 1], r[f - 1]])
                } else if self.anchor_valid {
                    Some(self.anchor)
                } else {
                    None
                };
                if let Some(a) = anchor {
                    self.from = a;
                    self.pos = 0;
                    self.len = len.max(1);
                }
            }
            if self.len > 0 {
                let w = (self.pos + 1) as f32 / self.len as f32;
                l[f] = self.from[0] + (l[f] - self.from[0]) * w;
                r[f] = self.from[1] + (r[f] - self.from[1]) * w;
                self.pos += 1;
                if self.pos >= self.len {
                    self.len = 0;
                }
            }
        }
        if n > 0 {
            self.anchor = [l[n - 1], r[n - 1]];
            self.anchor_valid = true;
        }
    }

    pub(crate) fn ramp_pending(&self) -> bool {
        self.len > 0
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact mixer values")]

    use super::*;
    use crate::pattern::model::MixerChannelDesc;

    fn snapshot(descs: &[MixerChannelDesc]) -> MixerSnapshot {
        MixerSnapshot::build(descs)
    }

    fn run(
        m: &MixerSnapshot,
        inputs: &[(usize, f32, f32)],
        n: usize,
    ) -> (Vec<f32>, Vec<f32>, PlayerStats) {
        let mut state = PatternMixerState::default();
        let mut scratch = MixScratch::new(n);
        let mut stats = PlayerStats::default();
        scratch.clear();
        for &(c, l, r) in inputs {
            let (bl, br) = scratch.pair_mut(c, n);
            bl.fill(l);
            br.fill(r);
            scratch.touched[c] = true;
        }
        mix_pattern(m, &mut state, &mut scratch, n, 48_000.0, &mut stats);
        let (l, r) = scratch.pair(0, n);
        (l.to_vec(), r.to_vec(), stats)
    }

    fn flat() -> Vec<MixerChannelDesc> {
        let mut v = vec![MixerChannelDesc::default(); MIXER_CHANNELS];
        for c in &mut v {
            c.eq.bypass = true;
        }
        v
    }

    #[test]
    fn m1_gain_pan_and_phase() {
        let mut d = flat();
        d[1].volume = 0.5;
        d[1].pan = 0.5;
        let (l, r, _) = run(&snapshot(&d), &[(1, 1.0, 1.0)], 4);
        assert_eq!((l[0], r[0]), (0.25, 0.5));
        d[1].phase_invert = true;
        let (l, r, _) = run(&snapshot(&d), &[(1, 1.0, 1.0)], 4);
        assert_eq!((l[0], r[0]), (-0.25, -0.5));
    }

    #[test]
    fn m2_send_chain_reaches_master_once() {
        let mut d = flat();
        d[1].sends = vec![(2, 1.0)];
        d[2].sends = vec![(0, 1.0)];
        d[2].volume = 0.5;
        let (l, _, _) = run(&snapshot(&d), &[(1, 1.0, 1.0)], 4);
        assert_eq!(l[0], 0.5);
    }

    /// Consecutive blocks of one constant input through the mixers in `blocks`, with the state
    /// kept between them; the master's left side of each block.
    fn run_blocks(blocks: Vec<MixerSnapshot>, input: (usize, f32), n: usize) -> Vec<Vec<f32>> {
        let mut state = PatternMixerState::default();
        let mut scratch = MixScratch::new(n);
        let mut stats = PlayerStats::default();
        blocks
            .into_iter()
            .map(|m| {
                scratch.clear();
                let (bl, br) = scratch.pair_mut(input.0, n);
                bl.fill(input.1);
                br.fill(input.1);
                scratch.touched[input.0] = true;
                mix_pattern(&m, &mut state, &mut scratch, n, 48_000.0, &mut stats);
                scratch.pair(0, n).0.to_vec()
            })
            .collect()
    }

    #[test]
    fn m10_fader_and_send_level_steps_ramp_over_one_block_connect_steps() {
        let mut d = flat();
        let first = snapshot(&d);
        d[1].volume = 0.5;
        let quieter = snapshot(&d);
        let out = run_blocks(vec![first.clone(), quieter.clone(), quieter], (1, 1.0), 4);
        assert_eq!(out[0], [1.0; 4]);
        assert_eq!(out[1], [0.875, 0.75, 0.625, 0.5]);
        assert_eq!(out[2], [0.5; 4]);

        // A send level step ramps the same way.
        let mut d = flat();
        d[1].sends = vec![(0, 0.5)];
        let lower = snapshot(&d);
        let out = run_blocks(vec![first, lower], (1, 1.0), 4);
        assert_eq!(out[1], [0.875, 0.75, 0.625, 0.5]);

        // A new send starts at its level (legacy steps a connect).
        let mut d = flat();
        d[1].sends = vec![(2, 1.0)];
        let via_bus = snapshot(&d);
        d[1].sends = vec![(2, 1.0), (0, 0.5)];
        let both = snapshot(&d);
        let out = run_blocks(vec![via_bus, both], (1, 1.0), 4);
        assert_eq!(out[0], [1.0; 4]);
        assert_eq!(out[1], [1.5; 4]);
    }

    #[test]
    fn m4_solo_clears_others() {
        let mut d = flat();
        d[3].solo = true;
        let (l, _, _) = run(
            &snapshot(&d),
            &[(1, 1.0, 1.0), (2, 1.0, 1.0), (3, 0.25, 0.25)],
            4,
        );
        assert_eq!(l[0], 0.25);
    }

    #[test]
    fn m6_flat_eq_is_transparent() {
        let d = vec![MixerChannelDesc::default(); MIXER_CHANNELS];
        let m = snapshot(&d);
        let mut state = PatternMixerState::default();
        let mut scratch = MixScratch::new(64);
        let mut stats = PlayerStats::default();
        let (l, r) = scratch.pair_mut(1, 64);
        for (i, (a, b)) in l.iter_mut().zip(r.iter_mut()).enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "test signal")]
            let x = ((i as f32) * 0.37).sin();
            *a = x;
            *b = -x;
        }
        scratch.touched[1] = true;
        mix_pattern(&m, &mut state, &mut scratch, 64, 48_000.0, &mut stats);
        let (l, r) = scratch.pair(0, 64);
        for (i, (a, b)) in l.iter().zip(r).enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "test signal")]
            let x = ((i as f32) * 0.37).sin();
            assert!(
                (a - x).abs() < 1e-5 && (b + x).abs() < 1e-5,
                "{i}: {a} {b} {x}"
            );
        }
    }

    #[test]
    fn m7_eq_channels_are_independent() {
        let mut d = flat();
        d[1].eq = EqParams {
            low_gain_db: 6.0,
            ..EqParams::default()
        };
        let m = snapshot(&d);
        let n = 256;
        let sig = |i: usize, side: usize| -> f32 {
            #[allow(clippy::cast_precision_loss, reason = "test signal")]
            let t = i as f32;
            if side == 0 {
                (t * 0.05).sin()
            } else {
                (t * 0.011).cos() * 0.5
            }
        };
        // Two calls of 128 so a per-block state copy would show.
        let mut state = PatternMixerState::default();
        let mut scratch = MixScratch::new(128);
        let mut stats = PlayerStats::default();
        let mut right = Vec::new();
        for block in 0..2 {
            scratch.clear();
            let (l, r) = scratch.pair_mut(1, 128);
            for i in 0..128 {
                l[i] = sig(block * 128 + i, 0);
                r[i] = sig(block * 128 + i, 1);
            }
            scratch.touched[1] = true;
            mix_pattern(&m, &mut state, &mut scratch, 128, 48_000.0, &mut stats);
            right.extend_from_slice(scratch.pair(0, 128).1);
        }
        let bands = Coeffs::bands(&d[1].eq, 48_000.0);
        let mut mono = [BiquadState::default(); 3];
        for (i, out) in right.iter().enumerate().take(n) {
            let mut y = sig(i, 1);
            for (b, s) in bands.iter().zip(mono.iter_mut()) {
                y = s.process(b, y);
            }
            assert_eq!(*out, y, "sample {i}");
        }
    }

    #[test]
    fn m8_bridge_ramp() {
        let mut b = Bridge::default();
        let mut l = vec![0.0f32; 64];
        let mut r = vec![0.0f32; 64];
        for (i, x) in l.iter_mut().enumerate() {
            *x = if i < 32 { 1.0 } else { -1.0 };
        }
        r.copy_from_slice(&l);
        b.apply(&mut l, &mut r, &[32], 24);
        for s in 0..24 {
            #[allow(clippy::cast_precision_loss, reason = "small index")]
            let expected = 1.0 + (-1.0 - 1.0) * ((s + 1) as f32 / 24.0);
            assert_eq!(l[32 + s], expected);
        }
        assert_eq!(l[56], -1.0);
    }

    #[test]
    fn m9_nan_is_repaired() {
        let d = vec![MixerChannelDesc::default(); MIXER_CHANNELS];
        let (l, _, stats) = run(&snapshot(&d), &[(1, f32::NAN, 0.0)], 4);
        assert!(l.iter().all(|x| x.is_finite()));
        assert_eq!(stats.channel_repairs, 1);
    }
}
