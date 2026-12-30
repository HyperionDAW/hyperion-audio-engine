//! Test processors and a block-by-block render harness shared by the integration tests.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hyperion_core::{
    AudioBuffer, AudioView, AudioViewMut, BusLayout, Event, EventBody, EventBuffer, PrepareInfo,
    ProcessContext, ProcessStatus, Processor, ProcessorError, TransportInfo,
};
use hyperion_graph::{Executor, GraphIo, LatencyCell};

/// Multiplies the main bus.
pub struct Gain(pub f32);

impl Processor for Gain {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ctx.main.scale(self.0);
        ProcessStatus::Continue
    }
}

/// Delays the main bus by exactly `latency` frames and reports that latency.
pub struct Latent {
    latency: usize,
    ring: Vec<Vec<f32>>,
    pos: usize,
}

impl Latent {
    pub fn new(latency: u32, channels: usize) -> Self {
        let latency = latency as usize;
        Self {
            latency,
            ring: vec![vec![0.0; latency.max(1)]; channels],
            pos: 0,
        }
    }
}

impl Processor for Latent {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if self.latency == 0 {
            return ProcessStatus::Continue;
        }
        let frames = ctx.frames as usize;
        let channels = ctx.main.num_channels().min(self.ring.len());
        for ch in 0..channels {
            let ring = &mut self.ring[ch];
            let data = ctx.main.channel_mut(ch);
            let mut p = self.pos;
            for s in data.iter_mut().take(frames) {
                core::mem::swap(&mut ring[p], s);
                p = (p + 1) % self.latency;
            }
        }
        self.pos = (self.pos + frames) % self.latency;
        ProcessStatus::Continue
    }
    fn latency_frames(&self) -> u32 {
        self.latency as u32
    }
}

/// Writes a sine (phase accumulated per sample, so the output does not depend on block sizes)
/// to every channel of its main output.
pub struct Sine {
    phase: f64,
    inc: f64,
}

impl Sine {
    pub fn new(cycles_per_sample: f64) -> Self {
        Self {
            phase: 0.0,
            inc: cycles_per_sample * core::f64::consts::TAU,
        }
    }
}

impl Processor for Sine {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        for i in 0..frames {
            let v = self.phase.sin() as f32;
            self.phase += self.inc;
            if self.phase >= core::f64::consts::TAU {
                self.phase -= core::f64::consts::TAU;
            }
            for ch in 0..ctx.main.num_channels() {
                ctx.main.channel_mut(ch)[i] = v;
            }
        }
        ProcessStatus::Continue
    }
}

/// Delay whose length follows a [`LatencyCell`] (read at every block start, at most 4095).
pub struct VarLatent {
    cell: LatencyCell,
    ring: Vec<Vec<f32>>,
    pos: usize,
}

impl VarLatent {
    pub fn new(cell: LatencyCell, channels: usize) -> Self {
        Self {
            cell,
            ring: vec![vec![0.0; 4096]; channels],
            pos: 0,
        }
    }
}

impl Processor for VarLatent {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        let lat = (self.cell.get() as usize).min(4095);
        let channels = ctx.main.num_channels().min(self.ring.len());
        for ch in 0..channels {
            let ring = &mut self.ring[ch];
            let data = ctx.main.channel_mut(ch);
            let mut w = self.pos;
            for s in data.iter_mut().take(frames) {
                ring[w] = *s;
                *s = ring[(w + 4096 - lat) % 4096];
                w = (w + 1) % 4096;
            }
        }
        self.pos = (self.pos + frames) % 4096;
        ProcessStatus::Continue
    }
    fn latency_frames(&self) -> u32 {
        self.cell.get().min(4095)
    }
}

/// Adds its first sidechain input to the main bus.
pub struct SidechainSum;

impl Processor for SidechainSum {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if let Some(sc) = ctx.aux_inputs.first() {
            ctx.main.mix_from(sc, 1.0);
        }
        ProcessStatus::Continue
    }
}

/// Pass-through that sleeps whenever its input block is silent; counts calls.
pub struct Sleepy {
    pub calls: Arc<AtomicUsize>,
}

impl Processor for Sleepy {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let silent =
            (0..ctx.main.num_channels()).all(|ch| ctx.main.channel(ch).iter().all(|s| *s == 0.0));
        if silent && ctx.events_in.is_empty() {
            ProcessStatus::Sleep
        } else {
            ProcessStatus::Continue
        }
    }
}

/// Writes `+1.0` on every channel at the frame of each incoming note-on.
pub struct NoteToImpulse;

impl Processor for NoteToImpulse {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for ev in ctx.events_in {
            if matches!(ev.body, EventBody::NoteOn { .. }) {
                for ch in 0..ctx.main.num_channels() {
                    ctx.main.channel_mut(ch)[ev.frame as usize] += 1.0;
                }
            }
        }
        ProcessStatus::Continue
    }
}

/// Forwards incoming events (MIDI-effect style) and reports a latency.
pub struct EventThru(pub u32);

impl Processor for EventThru {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for ev in ctx.events_in {
            let _ = ctx.events_out.push(*ev);
        }
        ProcessStatus::Continue
    }
    fn latency_frames(&self) -> u32 {
        self.0
    }
}

pub fn note_on(frame: u32) -> Event {
    Event::new(
        frame,
        EventBody::NoteOn {
            channel: 0,
            key: 60,
            velocity: 1.0,
            note_id: -1,
            tuning: 0.0,
        },
    )
}

/// Input of one render: per-port audio (per channel sample vectors) and timed events.
#[derive(Default, Clone)]
pub struct Stimulus {
    pub audio: Vec<Vec<Vec<f32>>>,
    /// Per event-input port: (absolute frame, event body).
    pub events: Vec<Vec<(u64, EventBody)>>,
}

/// Output of one render.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Rendered {
    pub audio: Vec<Vec<Vec<f32>>>,
    pub events: Vec<Vec<(u64, EventBody)>>,
}

impl Rendered {
    /// Bit patterns of every sample (bit-exact comparisons).
    pub fn bits(&self) -> Vec<Vec<Vec<u32>>> {
        self.audio
            .iter()
            .map(|p| {
                p.iter()
                    .map(|c| c.iter().map(|s| s.to_bits()).collect())
                    .collect()
            })
            .collect()
    }
}

/// Renders `total` frames through `exec` in blocks taken cyclically from `blocks`.
pub fn render(
    exec: &mut Executor,
    stim: &Stimulus,
    out_channels: &[usize],
    event_outs: usize,
    total: usize,
    blocks: &[usize],
) -> Rendered {
    render_with(
        exec,
        stim,
        out_channels,
        event_outs,
        total,
        blocks,
        |exec, io| exec.process(io),
    )
}

/// Like [`render`] but with a custom per-block driver (live controller, parallel executor).
pub fn render_with<E>(
    exec: &mut E,
    stim: &Stimulus,
    out_channels: &[usize],
    event_outs: usize,
    total: usize,
    blocks: &[usize],
    mut process: impl FnMut(&mut E, &mut GraphIo<'_, '_>),
) -> Rendered {
    let max = *blocks.iter().max().unwrap();
    let mut ins: Vec<AudioBuffer> = stim
        .audio
        .iter()
        .map(|p| AudioBuffer::new(p.len(), max))
        .collect();
    let mut outs: Vec<AudioBuffer> = out_channels
        .iter()
        .map(|&c| AudioBuffer::new(c, max))
        .collect();
    let mut ev_outs: Vec<EventBuffer> = (0..event_outs)
        .map(|_| EventBuffer::with_capacity(1024))
        .collect();
    let mut result = Rendered {
        audio: out_channels
            .iter()
            .map(|&c| vec![Vec::with_capacity(total); c])
            .collect(),
        events: vec![Vec::new(); event_outs],
    };
    let transport = TransportInfo::default();
    let mut t = 0usize;
    let mut bi = 0usize;
    let mut ev_scratch: Vec<Vec<Event>> = vec![Vec::new(); stim.events.len()];
    while t < total {
        let frames = blocks[bi % blocks.len()].min(total - t);
        bi += 1;
        for (port, buf) in ins.iter_mut().enumerate() {
            buf.set_frames(frames);
            for ch in 0..buf.num_channels() {
                let src = &stim.audio[port][ch];
                for (i, s) in buf.channel_mut(ch).iter_mut().enumerate() {
                    *s = src.get(t + i).copied().unwrap_or(0.0);
                }
            }
        }
        for (port, list) in stim.events.iter().enumerate() {
            ev_scratch[port].clear();
            for (at, body) in list {
                let at = *at as usize;
                if at >= t && at < t + frames {
                    ev_scratch[port].push(Event::new((at - t) as u32, *body));
                }
            }
        }
        for o in &mut outs {
            o.set_frames(frames);
        }
        {
            let in_views: Vec<AudioView<'_>> = ins.iter().map(AudioBuffer::view).collect();
            let mut out_views: Vec<AudioViewMut<'_>> =
                outs.iter_mut().map(AudioBuffer::view_mut).collect();
            let ev_in: Vec<&[Event]> = ev_scratch.iter().map(Vec::as_slice).collect();
            let mut io = GraphIo {
                frames: frames as u32,
                audio_in: &in_views,
                audio_out: &mut out_views,
                events_in: &ev_in,
                events_out: &mut ev_outs,
                transport: &transport,
            };
            process(exec, &mut io);
        }
        for (port, o) in outs.iter().enumerate() {
            for ch in 0..o.num_channels() {
                result.audio[port][ch].extend_from_slice(o.channel(ch));
            }
        }
        for (port, e) in ev_outs.iter().enumerate() {
            for ev in e.as_slice() {
                result.events[port].push((t as u64 + u64::from(ev.frame), ev.body));
            }
        }
        t += frames;
    }
    result
}

/// A unit impulse of `len` frames on `channels` channels at frame `at`.
pub fn impulse(channels: usize, len: usize, at: usize) -> Vec<Vec<f32>> {
    let mut v = vec![vec![0.0; len]; channels];
    for c in &mut v {
        c[at] = 1.0;
    }
    v
}

/// Indices and values of non-zero samples.
pub fn nonzero(ch: &[f32]) -> Vec<(usize, f32)> {
    ch.iter()
        .enumerate()
        .filter(|(_, s)| **s != 0.0)
        .map(|(i, s)| (i, *s))
        .collect()
}

pub fn stereo_fx() -> BusLayout {
    BusLayout::stereo_effect()
}
