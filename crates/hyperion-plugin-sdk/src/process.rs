//! What a plug-in sees while it processes a block.

/// The processing setup (changes only through [`crate::Plugin::prepare`]).
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Setup {
    /// Frames per second.
    pub sample_rate: f64,
    /// The largest block the host sends.
    pub max_block: u32,
    /// Offline rendering (faster or slower than real time; the plug-in may use heavier modes).
    pub offline: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            max_block: 1024,
            offline: false,
        }
    }
}

/// The host's transport at the start of the block. Fields the host did not send are `None`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub struct Transport {
    /// The transport is running.
    pub playing: bool,
    /// The host is recording.
    pub recording: bool,
    /// Beats per minute.
    pub tempo: Option<f64>,
    /// Numerator and denominator.
    pub time_signature: Option<(i32, i32)>,
    /// The project position in frames.
    pub project_frames: i64,
    /// The project position in quarter notes.
    pub project_quarters: Option<f64>,
    /// The start of the current bar in quarter notes.
    pub bar_start_quarters: Option<f64>,
    /// The loop range in quarter notes while looping is on.
    pub cycle: Option<(f64, f64)>,
    /// A frame counter that runs while the transport is stopped too.
    pub continuous_frames: Option<i64>,
}

/// The values of one parameter during a block, as plain values: the value at the block start
/// and the points the host set inside the block (frame offset, value), in order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Param<'a> {
    pub(crate) start: f64,
    pub(crate) points: &'a [(u32, f64)],
}

impl<'a> Param<'a> {
    /// The value at the first frame of the block.
    #[must_use]
    pub fn start(&self) -> f64 {
        self.start
    }

    /// The value after the last point (the value of the last frame).
    #[must_use]
    pub fn value(&self) -> f64 {
        self.points.last().map_or(self.start, |p| p.1)
    }

    /// The points inside the block.
    #[must_use]
    pub fn points(&self) -> &'a [(u32, f64)] {
        self.points
    }

    /// The value in force at `frame` (a point applies from its own frame on).
    #[must_use]
    pub fn at(&self, frame: u32) -> f64 {
        self.points
            .iter()
            .take_while(|p| p.0 <= frame)
            .last()
            .map_or(self.start, |p| p.1)
    }

    /// The block split into runs of constant value: `(first frame, end frame, value)` covering
    /// `0..frames`.
    pub fn segments(&self, frames: usize) -> impl Iterator<Item = (usize, usize, f64)> + 'a {
        let mut value = self.start;
        let mut from = 0usize;
        let mut points = self.points.iter();
        let mut done = false;
        std::iter::from_fn(move || {
            while !done {
                let Some(&(offset, next)) = points.next() else {
                    done = true;
                    return (from < frames).then_some((from, frames, value));
                };
                let at = (offset as usize).min(frames);
                if at > from {
                    let run = (from, at, value);
                    from = at;
                    value = next;
                    return Some(run);
                }
                value = next;
            }
            None
        })
    }
}

/// The automation lane of one parameter for the current block (wrapper storage).
#[derive(Debug, Clone, Default)]
pub(crate) struct Lane {
    pub(crate) start: f64,
    pub(crate) points: Vec<(u32, f64)>,
}

/// One block: the main channels to process in place (an instrument writes its output into
/// them; they arrive zeroed), side-chain inputs, parameter values, events and the transport.
///
/// Everything except the main channels can be kept while a channel is borrowed.
#[derive(Debug)]
pub struct ProcessContext<'a> {
    pub(crate) frames: usize,
    pub(crate) main: &'a mut [Vec<f32>],
    pub(crate) aux: &'a [Vec<Vec<f32>>],
    pub(crate) lanes: &'a [Lane],
    pub(crate) events: &'a [crate::Event],
    pub(crate) transport: &'a Transport,
    pub(crate) setup: &'a Setup,
}

impl<'a> ProcessContext<'a> {
    /// The frames in this block.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// The number of main channels (the larger of the input and output counts; input channels
    /// arrive in them, output channels are read from them).
    #[must_use]
    pub fn channels(&self) -> usize {
        self.main.len()
    }

    /// Main channel `c` for in-place processing.
    #[must_use]
    pub fn channel_mut(&mut self, c: usize) -> Option<&mut [f32]> {
        let frames = self.frames;
        self.main.get_mut(c).map(|ch| &mut ch[..frames])
    }

    /// Every main channel, in order.
    pub fn channels_mut(&mut self) -> impl Iterator<Item = &mut [f32]> {
        let frames = self.frames;
        self.main.iter_mut().map(move |ch| &mut ch[..frames])
    }

    /// Main channels 0 and 1 together (stereo processing); `None` with fewer than two.
    #[must_use]
    pub fn stereo_mut(&mut self) -> Option<(&mut [f32], &mut [f32])> {
        let frames = self.frames;
        match self.main {
            [l, r, ..] => Some((&mut l[..frames], &mut r[..frames])),
            _ => None,
        }
    }

    /// Channel `c` of side-chain input `bus`.
    #[must_use]
    pub fn aux_input(&self, bus: usize, c: usize) -> Option<&'a [f32]> {
        self.aux
            .get(bus)
            .and_then(|b| b.get(c))
            .map(|ch| &ch[..self.frames])
    }

    /// The values of the parameter at `index` (declaration order of [`crate::Plugin::params`]).
    /// An unknown index reads as a constant 0.
    #[must_use]
    pub fn param(&self, index: usize) -> Param<'a> {
        self.lanes.get(index).map_or(
            Param {
                start: 0.0,
                points: &[],
            },
            |l| Param {
                start: l.start,
                points: &l.points,
            },
        )
    }

    /// The block's note and MIDI events in frame order (instruments; empty without an event
    /// input).
    #[must_use]
    pub fn events(&self) -> &'a [crate::Event] {
        self.events
    }

    /// The host's transport.
    #[must_use]
    pub fn transport(&self) -> &'a Transport {
        self.transport
    }

    /// The processing setup.
    #[must_use]
    pub fn setup(&self) -> &'a Setup {
        self.setup
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, reason = "exact expected values")]
    use super::*;

    #[test]
    fn segments_cover_the_block() {
        let points = [(0, 1.0), (4, 2.0), (4, 3.0), (10, 4.0)];
        let p = Param {
            start: 0.5,
            points: &points,
        };
        let runs: Vec<_> = p.segments(8).collect();
        assert_eq!(runs, [(0, 4, 1.0), (4, 8, 3.0)]);
        assert_eq!((p.at(3), p.at(4), p.value()), (1.0, 3.0, 4.0));
        let flat = Param {
            start: 0.5,
            points: &[],
        };
        assert_eq!(flat.segments(8).collect::<Vec<_>>(), [(0, 8, 0.5)]);
    }
}
