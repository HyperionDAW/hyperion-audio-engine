//! Min / max peaks of the document for the waveform: a block table so a zoomed-out view does
//! not read every sample on each paint.

/// Samples per block of the table.
pub const BLOCK: usize = 256;

/// Blocks per group of the second table (4096 samples), for zoomed-out views.
const GROUP: usize = 16;

/// Per channel, the lowest and highest sample of each [`BLOCK`], and of each group of
/// [`GROUP`] blocks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Peaks {
    blocks: Vec<Vec<(f32, f32)>>,
    groups: Vec<Vec<(f32, f32)>>,
}

fn fold(it: impl Iterator<Item = (f32, f32)>) -> (f32, f32) {
    it.fold((f32::MAX, f32::MIN), |(lo, hi), (a, b)| {
        (lo.min(a), hi.max(b))
    })
}

/// Lowest and highest sample; NaN counts for nothing. Eight at a time, so the compiler can
/// use vector instructions.
fn fold_samples(samples: &[f32]) -> (f32, f32) {
    let (mut lo, mut hi) = ([f32::MAX; 8], [f32::MIN; 8]);
    let mut eights = samples.chunks_exact(8);
    for eight in &mut eights {
        for ((lo, hi), &s) in lo.iter_mut().zip(&mut hi).zip(eight) {
            *lo = if s < *lo { s } else { *lo };
            *hi = if s > *hi { s } else { *hi };
        }
    }
    let rest = eights.remainder().iter().map(|&s| (s, s));
    fold(lo.into_iter().zip(hi).chain(rest))
}

/// Audio longer than this (samples of a channel) is read with several threads.
const THREADED: usize = 1 << 20;

/// The blocks of `samples`, on up to `threads` threads.
fn read_blocks(samples: &[f32], threads: usize) -> Vec<(f32, f32)> {
    let read = |s: &[f32]| s.chunks(BLOCK).map(fold_samples).collect::<Vec<_>>();
    if threads < 2 || samples.len() <= THREADED {
        return read(samples);
    }
    let part = samples.len().div_ceil(threads).next_multiple_of(BLOCK);
    std::thread::scope(|s| {
        let parts: Vec<_> = samples
            .chunks(part)
            .map(|p| (p, s.spawn(move || read(p))))
            .collect();
        let mut out = Vec::with_capacity(samples.len().div_ceil(BLOCK));
        for (p, h) in parts {
            out.extend(h.join().unwrap_or_else(|_| read(p)));
        }
        out
    })
}

fn read_groups(blocks: &[(f32, f32)]) -> impl Iterator<Item = (f32, f32)> + '_ {
    blocks.chunks(GROUP).map(|g| fold(g.iter().copied()))
}

/// Threads for a table: half the machine's, at most 8 (reading is bound by memory).
fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 8))
}

impl Peaks {
    /// The table of `audio` (planar).
    #[must_use]
    pub fn new(audio: &[Vec<f32>]) -> Self {
        let threads = threads();
        let blocks: Vec<_> = audio.iter().map(|ch| read_blocks(ch, threads)).collect();
        let groups = blocks.iter().map(|b| read_groups(b).collect()).collect();
        Self { blocks, groups }
    }

    /// Brings the table up to date after `audio[start..end]` changed (`end` `None`: to the end
    /// of the audio, whose length may have changed too). The same table as
    /// [`new`](Self::new), without reading the rest again.
    pub fn update(&mut self, audio: &[Vec<f32>], start: usize, end: Option<usize>) {
        let kept = |ch: &Vec<f32>, b: &Vec<(f32, f32)>| {
            let blocks = ch.len().div_ceil(BLOCK);
            match end {
                Some(_) => b.len() == blocks,
                None => b.len().min(blocks) >= start / BLOCK,
            }
        };
        let fits = audio.len() == self.blocks.len()
            && audio.iter().zip(&self.blocks).all(|(ch, b)| kept(ch, b));
        if !fits {
            *self = Self::new(audio);
            return;
        }
        let threads = threads();
        let b0 = start / BLOCK;
        for ((ch, blocks), groups) in audio.iter().zip(&mut self.blocks).zip(&mut self.groups) {
            let s0 = (b0 * BLOCK).min(ch.len());
            let g0 = b0 / GROUP;
            if let Some(end) = end {
                let s1 = end.next_multiple_of(BLOCK).min(ch.len());
                if s0 >= s1 {
                    continue;
                }
                let new = read_blocks(&ch[s0..s1], threads);
                let b1 = b0 + new.len();
                blocks[b0..b1].copy_from_slice(&new);
                let g1 = b1.div_ceil(GROUP);
                let last = (g1 * GROUP).min(blocks.len());
                for (g, v) in groups[g0..g1]
                    .iter_mut()
                    .zip(read_groups(&blocks[g0 * GROUP..last]))
                {
                    *g = v;
                }
            } else {
                blocks.truncate(b0);
                blocks.extend(read_blocks(&ch[s0..], threads));
                groups.truncate(g0);
                let first = (g0 * GROUP).min(blocks.len());
                groups.extend(read_groups(&blocks[first..]));
            }
        }
    }

    /// Lowest and highest sample of `samples[s0..s1]` (channel `ch` of the same audio the
    /// table was built from); `None` for an empty range.
    #[must_use]
    pub fn range(&self, ch: usize, samples: &[f32], s0: usize, s1: usize) -> Option<(f32, f32)> {
        let s1 = s1.min(samples.len());
        if s0 >= s1 {
            return None;
        }
        let blocks = self.blocks.get(ch)?;
        let groups = self.groups.get(ch)?;
        // Whole blocks b0..b1 inside the range; samples before and after them one by one.
        let b0 = s0.div_ceil(BLOCK);
        let b1 = (s1 / BLOCK).min(blocks.len());
        if b0 >= b1 {
            return Some(fold_samples(&samples[s0..s1]));
        }
        let head = fold_samples(&samples[s0..(b0 * BLOCK).min(s1)]);
        let tail = fold_samples(&samples[(b1 * BLOCK).max(s0)..s1]);
        // Whole groups g0..g1 inside the blocks; blocks before and after them one by one.
        let g0 = b0.div_ceil(GROUP);
        let g1 = (b1 / GROUP).min(groups.len());
        let middle = if g0 < g1 {
            fold(
                blocks[b0..g0 * GROUP]
                    .iter()
                    .chain(&groups[g0..g1])
                    .chain(&blocks[g1 * GROUP..b1])
                    .copied(),
            )
        } else {
            fold(blocks[b0..b1].iter().copied())
        };
        Some(fold([head, middle, tail].into_iter()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_match_a_plain_scan() {
        let ch: Vec<f32> = (0..2000)
            .map(|i| ((i * 37) % 101) as f32 / 50.0 - 1.0)
            .collect();
        let peaks = Peaks::new(std::slice::from_ref(&ch));
        for (a, b) in [(0, 2000), (3, 700), (256, 512), (1999, 2000), (100, 101)] {
            let scan = ch[a..b]
                .iter()
                .fold((f32::MAX, f32::MIN), |(l, h), &s| (l.min(s), h.max(s)));
            assert_eq!(peaks.range(0, &ch, a, b), Some(scan), "{a}..{b}");
        }
        assert_eq!(peaks.range(0, &ch, 5, 5), None);
        // Long ranges go through the groups of blocks.
        let long: Vec<f32> = (0..100_000)
            .map(|i| ((i * 7919) % 2003) as f32 / 1000.0 - 1.0)
            .collect();
        let peaks = Peaks::new(std::slice::from_ref(&long));
        for (a, b) in [
            (0, 100_000),
            (1, 99_999),
            (4095, 8193),
            (4096, 8192),
            (300, 4000),
            (5000, 70_001),
            (99_000, 100_500),
        ] {
            let b2 = b.min(long.len());
            let scan = long[a..b2]
                .iter()
                .fold((f32::MAX, f32::MIN), |(l, h), &s| (l.min(s), h.max(s)));
            assert_eq!(peaks.range(0, &long, a, b), Some(scan), "{a}..{b}");
        }
        assert_eq!(peaks.range(1, &ch, 0, 5), None);
    }

    /// An updated table equals a new one: edits inside, at the ends, over block borders, cuts,
    /// insertions and another channel count.
    #[test]
    fn an_update_gives_the_same_table_as_a_new_one() {
        let sample = |i: usize| ((i * 7919) % 2003) as f32 / 1000.0 - 1.0;
        let audio = vec![(0..50_000).map(sample).collect::<Vec<f32>>(); 2];
        for (start, len) in [(0, 1), (255, 2), (256, 256), (20_000, 9000), (49_990, 10)] {
            let mut edited = audio.clone();
            for ch in &mut edited {
                ch[start..start + len].fill(3.0);
            }
            let mut peaks = Peaks::new(&audio);
            peaks.update(&edited, start, Some(start + len));
            assert_eq!(peaks, Peaks::new(&edited), "{start}+{len}");
        }
        for (start, cut, put) in [
            (0, 500, 0),
            (300, 0, 777),
            (49_000, 1000, 1),
            (0, 50_000, 3),
        ] {
            let mut edited = audio.clone();
            for ch in &mut edited {
                ch.splice(start..start + cut, vec![2.0; put]);
            }
            let mut peaks = Peaks::new(&audio);
            peaks.update(&edited, start, None);
            assert_eq!(peaks, Peaks::new(&edited), "{start}-{cut}+{put}");
        }
        let mut peaks = Peaks::new(&audio);
        peaks.update(&audio[..1], 100, None);
        assert_eq!(peaks, Peaks::new(&audio[..1]));
        // Long enough for several threads; NaN counts for nothing.
        let mut long: Vec<f32> = (0..THREADED * 2 + 77).map(sample).collect();
        long[5] = f32::NAN;
        let plain: Vec<_> = long
            .chunks(BLOCK)
            .map(|b| fold(b.iter().map(|&s| (s, s))))
            .collect();
        assert_eq!(Peaks::new(&[long]).blocks[0], plain);
    }

    /// As in HyperION 1.x: a lone transient shows in the extents of its own
    /// channel with its sign, and the other channel stays flat there.
    #[test]
    fn isolated_signed_transients_show_on_their_own_channel() {
        let mut audio = vec![vec![0.0f32; 65_536]; 2];
        audio[1][54_321] = -0.8;
        audio[0][54_299] = 0.4;
        let peaks = Peaks::new(&audio);
        assert_eq!(peaks.range(0, &audio[0], 54_000, 55_000), Some((0.0, 0.4)));
        assert_eq!(peaks.range(1, &audio[1], 54_000, 55_000), Some((-0.8, 0.0)));
        // Through the groups of blocks too, and nothing in a range before the transients.
        assert_eq!(peaks.range(0, &audio[0], 0, 65_536), Some((0.0, 0.4)));
        assert_eq!(peaks.range(1, &audio[1], 0, 65_536), Some((-0.8, 0.0)));
        assert_eq!(peaks.range(1, &audio[1], 0, 54_000), Some((0.0, 0.0)));
    }
}
