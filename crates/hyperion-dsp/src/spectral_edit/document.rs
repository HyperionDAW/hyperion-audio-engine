//! The spectral editor's document: immutable audio snapshots and a region-based undo / redo
//! history with a memory limit.
//!
//! An edit replaces a sample range with new audio of any length (a same-length region for
//! spectral edits; other lengths for time edits); the history keeps the replaced and the new
//! region of every edit. An edit of the whole file shares its audio with the document and
//! with its neighbours in the history, so making, undoing and redoing it copies nothing. When
//! the history outgrows its memory limit the oldest entries are dropped (never the current
//! audio, never the newest entry).

use std::sync::Arc;
use std::time::SystemTime;

/// Planar audio: one `Vec<f32>` per channel, all of the same length.
pub type Planar = Vec<Vec<f32>>;

/// Legacy default memory limit of the undo history: 1.5 GiB.
pub const DEFAULT_HISTORY_LIMIT: usize = 1536 << 20;
/// Smallest limit [`SpectralDocument::set_history_memory_limit`] accepts: 64 MiB (legacy).
pub const MIN_HISTORY_LIMIT: usize = 64 << 20;

/// Why an edit was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditError {
    /// The replacement has a different channel count and the edit is not a whole-file edit.
    ChannelCountChange,
    /// Nothing to undo / redo.
    NoHistory,
    /// The result was made from an older state of the document (it changed since the
    /// snapshot the job ran on).
    Stale,
}

impl core::fmt::Display for EditError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::ChannelCountChange => "only a whole-file edit may change the channel count",
            Self::NoHistory => "nothing to undo or redo",
            Self::Stale => "the audio changed while the job ran; run it again",
        })
    }
}

impl std::error::Error for EditError {}

/// One edit of the history.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    /// What the user did ("Attenuate / Gain").
    pub label: String,
    /// First replaced sample.
    pub start: usize,
    /// The replaced region.
    pub before: Arc<Planar>,
    /// The new region.
    pub after: Arc<Planar>,
    /// Sample rate before the edit.
    pub sample_rate_before: f64,
    /// Sample rate after the edit.
    pub sample_rate_after: f64,
    /// When the edit was made.
    pub time: SystemTime,
}

impl HistoryEntry {
    /// Memory both regions take, in bytes.
    pub fn bytes(&self) -> usize {
        planar_bytes(&self.before) + planar_bytes(&self.after)
    }
}

fn planar_bytes(p: &Planar) -> usize {
    p.iter().map(Vec::len).sum::<usize>() * size_of::<f32>()
}

/// Frames of planar audio (length of channel 0).
pub fn planar_len(p: &[Vec<f32>]) -> usize {
    p.first().map_or(0, Vec::len)
}

/// Copies `len` samples from `start` of every channel.
pub fn copy_region(p: &[Vec<f32>], start: usize, len: usize) -> Planar {
    p.iter().map(|c| c[start..start + len].to_vec()).collect()
}

/// A frozen state of a [`SpectralDocument`] for jobs that run off the editor's thread.
#[derive(Debug, Clone)]
pub struct DocumentSnapshot {
    /// The audio.
    pub audio: Arc<Planar>,
    /// Its sample rate.
    pub sample_rate: f64,
    /// [`SpectralDocument::revision`] it was taken at.
    pub revision: u64,
}

impl DocumentSnapshot {
    /// Frames.
    pub fn len(&self) -> usize {
        planar_len(&self.audio)
    }

    /// No audio.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Channels.
    pub fn channels(&self) -> usize {
        self.audio.len()
    }
}

/// Samples that edits replaced since [`SpectralDocument::take_changed`] was last asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangedSamples {
    /// First changed sample.
    pub start: usize,
    /// End of the change; `None` when everything after `start` moved or changed.
    pub end: Option<usize>,
}

impl ChangedSamples {
    fn join(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.zip(other.end).map(|(a, b)| a.max(b)),
        }
    }
}

/// Files longer than this (samples of a channel) are copied with one thread per channel.
const THREADED_COPY: usize = 1 << 20;

/// The spectral editor's document.
#[derive(Debug, Clone)]
pub struct SpectralDocument {
    audio: Arc<Planar>,
    sample_rate: f64,
    name: String,
    history: Vec<HistoryEntry>,
    position: usize,
    saved: Option<usize>,
    dropped: usize,
    limit: usize,
    revision: u64,
    changed: Option<ChangedSamples>,
}

impl Default for SpectralDocument {
    fn default() -> Self {
        Self::with_history_limit(DEFAULT_HISTORY_LIMIT)
    }
}

impl SpectralDocument {
    /// An empty stereo document at 48 kHz with the default history limit.
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty document whose history may hold `limit` bytes (taken as given, no minimum).
    pub fn with_history_limit(limit: usize) -> Self {
        Self {
            audio: Arc::new(vec![Vec::new(), Vec::new()]),
            sample_rate: 48_000.0,
            name: String::new(),
            history: Vec::new(),
            position: 0,
            saved: Some(0),
            dropped: 0,
            limit,
            revision: 0,
            changed: None,
        }
    }

    /// Replaces the audio (a newly loaded file): clears the history. A sample rate that is
    /// not positive counts as 48 kHz.
    pub fn set_audio(&mut self, audio: Planar, sample_rate: f64, name: &str) {
        self.audio = Arc::new(audio);
        self.sample_rate = if sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        self.name = name.to_owned();
        self.history.clear();
        self.position = 0;
        self.saved = Some(0);
        self.revision += 1;
        self.changed = Some(ChangedSamples {
            start: 0,
            end: None,
        });
    }

    /// What edits, undo and redo changed since the last call (`None`: nothing), so that a
    /// table over the audio can be brought up to date without reading all of it.
    pub fn take_changed(&mut self) -> Option<ChangedSamples> {
        self.changed.take()
    }

    /// What a background job works on: the current audio, its rate and revision (cheap; the
    /// document can move on while the job runs).
    pub fn snapshot(&self) -> DocumentSnapshot {
        DocumentSnapshot {
            audio: Arc::clone(&self.audio),
            sample_rate: self.sample_rate,
            revision: self.revision,
        }
    }

    /// The current audio snapshot (cheap to clone; jobs read it while the document moves on).
    pub fn audio(&self) -> Arc<Planar> {
        Arc::clone(&self.audio)
    }

    /// Sample rate.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Channels.
    pub fn channels(&self) -> usize {
        self.audio.len()
    }

    /// Frames.
    pub fn len(&self) -> usize {
        planar_len(&self.audio)
    }

    /// No audio.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Length in seconds.
    pub fn length_seconds(&self) -> f64 {
        self.len() as f64 / self.sample_rate
    }

    /// Name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Renames the document.
    pub fn set_name(&mut self, name: &str) {
        name.clone_into(&mut self.name);
    }

    /// Counter that changes with every change of the audio.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The sample nearest to `t` seconds, clamped to the document.
    pub fn seconds_to_sample(&self, t: f64) -> usize {
        (t.clamp(0.0, self.length_seconds()) * self.sample_rate).round() as usize
    }

    /// Replaces `start .. start + replaced` (clamped to the audio) with `replacement` (any
    /// length) and records the edit; `new_sample_rate` 0 keeps the rate. Edits after the current
    /// history position are discarded.
    ///
    /// # Errors
    /// [`EditError::ChannelCountChange`] when a partial edit has another channel count.
    pub fn apply_edit(
        &mut self,
        label: &str,
        start: usize,
        replaced: usize,
        replacement: Planar,
        new_sample_rate: f64,
    ) -> Result<(), EditError> {
        let len = self.len();
        let start = start.min(len);
        let replaced = replaced.min(len - start);
        if replacement.len() != self.channels()
            && planar_len(&replacement) > 0
            && (start != 0 || replaced != len)
        {
            return Err(EditError::ChannelCountChange);
        }
        let whole = start == 0 && replaced == len;
        let entry = HistoryEntry {
            label: label.to_owned(),
            start,
            before: if whole {
                Arc::clone(&self.audio)
            } else {
                Arc::new(copy_region(&self.audio, start, replaced))
            },
            after: Arc::new(replacement),
            sample_rate_before: self.sample_rate,
            sample_rate_after: if new_sample_rate > 0.0 {
                new_sample_rate
            } else {
                self.sample_rate
            },
            time: SystemTime::now(),
        };
        self.splice(
            entry.start,
            planar_len(&entry.before),
            &entry.after,
            entry.sample_rate_after,
        );
        self.history.truncate(self.position);
        if self.saved.is_some_and(|s| s > self.position) {
            self.saved = None;
        }
        self.history.push(entry);
        self.position = self.history.len();
        self.trim_history();
        Ok(())
    }

    /// Same-length region edit.
    ///
    /// # Errors
    /// As [`apply_edit`](Self::apply_edit).
    pub fn apply_region(
        &mut self,
        label: &str,
        start: usize,
        region: Planar,
    ) -> Result<(), EditError> {
        let len = planar_len(&region);
        self.apply_edit(label, start, len, region, 0.0)
    }

    /// Something to undo.
    pub fn can_undo(&self) -> bool {
        self.position > 0
    }

    /// Something to redo.
    pub fn can_redo(&self) -> bool {
        self.position < self.history.len()
    }

    /// Undoes the last edit.
    ///
    /// # Errors
    /// [`EditError::NoHistory`].
    pub fn undo(&mut self) -> Result<(), EditError> {
        if !self.can_undo() {
            return Err(EditError::NoHistory);
        }
        let e = &self.history[self.position - 1];
        let (start, len, rate) = (e.start, planar_len(&e.after), e.sample_rate_before);
        let insert = Arc::clone(&e.before);
        self.splice(start, len, &insert, rate);
        self.position -= 1;
        Ok(())
    }

    /// Redoes the next edit.
    ///
    /// # Errors
    /// [`EditError::NoHistory`].
    pub fn redo(&mut self) -> Result<(), EditError> {
        if !self.can_redo() {
            return Err(EditError::NoHistory);
        }
        let e = &self.history[self.position];
        let (start, len, rate) = (e.start, planar_len(&e.before), e.sample_rate_after);
        let insert = Arc::clone(&e.after);
        self.splice(start, len, &insert, rate);
        self.position += 1;
        Ok(())
    }

    /// Moves to history position `position` (0 = the oldest kept state), clamped.
    pub fn jump_to(&mut self, position: usize) {
        let position = position.min(self.history.len());
        while self.position > position && self.undo().is_ok() {}
        while self.position < position && self.redo().is_ok() {}
    }

    /// Current history position.
    pub fn history_position(&self) -> usize {
        self.position
    }

    /// Kept history entries.
    pub fn history(&self) -> &[HistoryEntry] {
        &self.history
    }

    /// Entries dropped by the memory limit so far.
    pub fn dropped_history(&self) -> usize {
        self.dropped
    }

    /// Label of the edit [`undo`](Self::undo) would revert.
    pub fn undo_label(&self) -> Option<&str> {
        self.can_undo()
            .then(|| self.history[self.position - 1].label.as_str())
    }

    /// Label of the edit [`redo`](Self::redo) would apply.
    pub fn redo_label(&self) -> Option<&str> {
        self.can_redo()
            .then(|| self.history[self.position].label.as_str())
    }

    /// The audio differs from the last saved state.
    pub fn is_modified(&self) -> bool {
        self.saved != Some(self.position)
    }

    /// Marks the current state as saved.
    pub fn mark_saved(&mut self) {
        self.saved = Some(self.position);
    }

    /// History memory limit in bytes.
    pub fn history_memory_limit(&self) -> usize {
        self.limit
    }

    /// Sets the history memory limit (at least [`MIN_HISTORY_LIMIT`], legacy) and trims.
    pub fn set_history_memory_limit(&mut self, bytes: usize) {
        self.limit = bytes.max(MIN_HISTORY_LIMIT);
        self.trim_history();
    }

    fn splice(&mut self, start: usize, remove: usize, insert: &Arc<Planar>, rate: f64) {
        let cur = &self.audio;
        let cur_len = planar_len(cur);
        let insert_len = planar_len(insert);
        let whole = insert_len > 0 && start == 0 && remove == cur_len;
        let channels = if whole { insert.len() } else { cur.len() };
        let same_length = insert_len == remove && channels == cur.len();
        let change = ChangedSamples {
            start,
            end: same_length.then_some(start + remove),
        };
        self.changed = Some(self.changed.map_or(change, |c| c.join(change)));
        // All of the file is new: the document takes the audio as it is.
        if whole {
            self.audio = Arc::clone(insert);
            if rate > 0.0 {
                self.sample_rate = rate;
            }
            self.revision += 1;
            return;
        }
        // Nobody else reads this audio (no job, player, kept original or history entry): the
        // region is written in place instead of copying the whole file.
        if same_length && let Some(audio) = Arc::get_mut(&mut self.audio) {
            if remove > 0 {
                for (ch, out) in audio.iter_mut().enumerate() {
                    out[start..start + remove].copy_from_slice(&insert[ch.min(insert.len() - 1)]);
                }
            }
            if rate > 0.0 {
                self.sample_rate = rate;
            }
            self.revision += 1;
            return;
        }
        let cur = &self.audio;
        let build = |ch: usize| -> Vec<f32> {
            let src = cur.get(ch.min(cur.len().saturating_sub(1)));
            let mut out = Vec::with_capacity(cur_len - remove + insert_len);
            if let Some(src) = src {
                out.extend_from_slice(&src[..start]);
            }
            if insert_len > 0 {
                out.extend_from_slice(&insert[ch.min(insert.len() - 1)]);
            }
            if let Some(src) = src {
                out.extend_from_slice(&src[start + remove..]);
            }
            out
        };
        let next: Planar = if channels > 1 && cur_len > THREADED_COPY {
            let build = &build;
            std::thread::scope(|s| {
                let copies: Vec<_> = (0..channels).map(|ch| s.spawn(move || build(ch))).collect();
                copies
                    .into_iter()
                    .enumerate()
                    // A copy that failed (out of memory) is tried again here.
                    .map(|(ch, h)| h.join().unwrap_or_else(|_| build(ch)))
                    .collect()
            })
        } else {
            (0..channels).map(build).collect()
        };
        self.audio = Arc::new(next);
        if rate > 0.0 {
            self.sample_rate = rate;
        }
        self.revision += 1;
    }

    fn trim_history(&mut self) {
        // What the oldest entry `k` alone holds: audio its successor starts from stays.
        let held = |k: usize| {
            let entry = &self.history[k];
            let next = self.history.get(k + 1);
            if next.is_some_and(|n| Arc::ptr_eq(&entry.after, &n.before)) {
                planar_bytes(&entry.before)
            } else {
                entry.bytes()
            }
        };
        let mut total: usize = (0..self.history.len()).map(held).sum();
        let mut drop = 0;
        while total > self.limit && self.position - drop > 1 && drop < self.history.len() {
            total -= held(drop);
            drop += 1;
        }
        if drop > 0 {
            self.history.drain(..drop);
            self.position -= drop;
            self.saved = self.saved.and_then(|s| s.checked_sub(drop));
            self.dropped += drop;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(channels: usize, len: usize, offset: f32) -> Planar {
        (0..channels)
            .map(|c| (0..len).map(|i| offset + (c * 1000 + i) as f32).collect())
            .collect()
    }

    #[test]
    fn an_edit_in_place_leaves_every_snapshot_alone_and_names_what_changed() {
        let mut d = SpectralDocument::new();
        d.set_audio(ramp(2, 100, 0.0), 44_100.0, "take");
        let whole = ChangedSamples {
            start: 0,
            end: None,
        };
        assert_eq!(d.take_changed(), Some(whole));
        assert_eq!(d.take_changed(), None);
        let kept = d.audio();
        let before = (*kept).clone();
        // A snapshot is held: the edit makes a new copy.
        d.apply_region("Gain", 10, vec![vec![-1.0; 5]; 2]).unwrap();
        assert_eq!(*kept, before);
        assert!(!Arc::ptr_eq(&kept, &d.audio()));
        // Nobody holds the new copy: the next edit writes into it.
        let at = Arc::as_ptr(&d.audio());
        d.apply_region("Gain", 40, vec![vec![-2.0; 10]; 2]).unwrap();
        assert_eq!(at, Arc::as_ptr(&d.audio()));
        assert_eq!(d.audio()[1][38..42], [1038.0, 1039.0, -2.0, -2.0]);
        let both = ChangedSamples {
            start: 10,
            end: Some(50),
        };
        assert_eq!(d.take_changed(), Some(both));
        d.undo().unwrap();
        d.undo().unwrap();
        assert_eq!(*d.audio(), before);
        assert_eq!(d.take_changed(), Some(both));
        // An edit that moves the rest of the file.
        d.apply_edit("Cut", 60, 4, vec![Vec::new(), Vec::new()], 0.0)
            .unwrap();
        let rest = ChangedSamples {
            start: 60,
            end: None,
        };
        assert_eq!(d.take_changed(), Some(rest));
        assert_eq!(d.len(), 96);
    }

    #[test]
    fn edits_splice_and_undo_redo_restore() {
        let mut d = SpectralDocument::new();
        d.set_audio(ramp(2, 10, 0.0), 44_100.0, "take");
        let original = d.audio();
        assert!(!d.is_modified());

        // Same-length region edit.
        d.apply_region("Gain", 2, vec![vec![-1.0; 3], vec![-2.0; 3]])
            .unwrap();
        assert_eq!(d.audio()[0][..6], [0.0, 1.0, -1.0, -1.0, -1.0, 5.0]);
        assert_eq!(d.audio()[1][4], -2.0);
        assert!(d.is_modified());

        // Length-changing edit: 4 samples replaced by 1, new rate.
        d.apply_edit("Cut", 5, 4, vec![vec![9.0], vec![9.0]], 48_000.0)
            .unwrap();
        assert_eq!(d.len(), 7);
        assert_eq!(d.audio()[0], [0.0, 1.0, -1.0, -1.0, -1.0, 9.0, 9.0]);
        assert_eq!(d.sample_rate(), 48_000.0);
        assert_eq!(d.undo_label(), Some("Cut"));

        d.undo().unwrap();
        assert_eq!(d.len(), 10);
        assert_eq!(d.sample_rate(), 44_100.0);
        d.jump_to(0);
        assert_eq!(*d.audio(), *original);
        assert!(!d.is_modified());
        assert_eq!(d.redo_label(), Some("Gain"));
        d.jump_to(2);
        assert_eq!(d.len(), 7);
        assert_eq!(d.redo(), Err(EditError::NoHistory));

        // A new edit after an undo drops the redo tail.
        d.undo().unwrap();
        d.mark_saved();
        d.undo().unwrap();
        d.apply_region("Other", 0, vec![vec![5.0], vec![5.0]])
            .unwrap();
        assert_eq!(d.history().len(), 1);
        assert!(d.is_modified(), "the saved state is gone");
        assert!(!d.can_redo());
    }

    #[test]
    fn channel_count_changes_only_for_the_whole_file() {
        let mut d = SpectralDocument::new();
        d.set_audio(ramp(2, 8, 0.0), 48_000.0, "x");
        assert_eq!(
            d.apply_edit("Mono", 0, 4, vec![vec![0.0; 4]], 0.0),
            Err(EditError::ChannelCountChange)
        );
        d.apply_edit("Mono", 0, 8, vec![vec![0.5; 8]], 0.0).unwrap();
        assert_eq!(d.channels(), 1);
        d.undo().unwrap();
        assert_eq!(d.channels(), 2);
        assert_eq!(d.audio()[1][3], 1003.0);
    }

    #[test]
    fn an_edit_of_the_whole_file_shares_its_audio_and_copies_nothing() {
        let mut d = SpectralDocument::with_history_limit(40_000);
        d.set_audio(ramp(2, 1000, 0.0), 48_000.0, "x");
        let original = d.audio();
        let tool = |k: usize| ramp(2, 1000, k as f32 * 10_000.0);
        d.apply_edit("one", 0, 1000, tool(1), 0.0).unwrap();
        d.apply_edit("two", 0, 1000, tool(2), 96_000.0).unwrap();
        let (one, two) = (
            Arc::clone(&d.history()[0].after),
            Arc::clone(&d.history()[1].after),
        );
        assert!(Arc::ptr_eq(&d.history()[0].before, &original));
        assert!(Arc::ptr_eq(&d.history()[1].before, &one));
        assert!(Arc::ptr_eq(&d.audio(), &two));
        assert_eq!(d.sample_rate(), 96_000.0);
        d.undo().unwrap();
        assert!(Arc::ptr_eq(&d.audio(), &one));
        assert_eq!(d.sample_rate(), 48_000.0);
        // Writing into the document never writes into the history.
        d.apply_region("bit", 10, vec![vec![-1.0; 5]; 2]).unwrap();
        assert_eq!(
            d.audio()[1][10..16],
            [-1.0, -1.0, -1.0, -1.0, -1.0, 11_015.0]
        );
        assert_eq!((*one).clone(), tool(1));
        d.jump_to(0);
        assert!(Arc::ptr_eq(&d.audio(), &original));
        d.jump_to(2);
        assert_eq!(d.audio()[0][9..11], [10_009.0, -1.0]);

        // Shared audio counts once: five edits hold six files of 8000 bytes, one is dropped.
        d.jump_to(0);
        for k in 0..5 {
            d.apply_edit(&format!("e{k}"), 0, 1000, tool(k + 1), 0.0)
                .unwrap();
        }
        assert_eq!((d.history().len(), d.dropped_history()), (4, 1));
        assert_eq!(d.history()[0].label, "e1");
        d.jump_to(0);
        assert_eq!(*d.audio(), tool(1));
        // All of the file away and back.
        d.apply_edit("nothing", 0, 1000, vec![Vec::new(), Vec::new()], 0.0)
            .unwrap();
        assert_eq!((d.len(), d.channels()), (0, 2));
        d.undo().unwrap();
        assert_eq!(*d.audio(), tool(1));
    }

    #[test]
    fn the_memory_limit_trims_history_not_audio() {
        // Each edit of 1000 stereo samples keeps 2 × 2 × 1000 floats = 16 000 bytes.
        let mut d = SpectralDocument::with_history_limit(40_000);
        d.set_audio(ramp(2, 1001, 0.0), 48_000.0, "x");
        let edited = |d: &SpectralDocument| copy_region(&d.audio(), 0, 1000);
        for k in 0..5 {
            d.apply_region(
                &format!("e{k}"),
                0,
                ramp(2, 1000, (k + 1) as f32 * 10_000.0),
            )
            .unwrap();
        }
        // 5 × 16 000 > 40 000: the two newest stay (32 000), the three oldest are dropped.
        assert_eq!(d.history().len(), 2);
        assert_eq!(d.dropped_history(), 3);
        assert_eq!(d.history_position(), 2);
        assert_eq!(d.history()[0].label, "e3");
        // The audio is the newest edit, untouched by trimming.
        assert_eq!(edited(&d), ramp(2, 1000, 50_000.0));
        // Undo reaches the oldest kept state only.
        d.jump_to(0);
        assert_eq!(edited(&d), ramp(2, 1000, 30_000.0));
        assert!(!d.can_undo());
        assert!(d.is_modified(), "the saved original was trimmed away");

        // An entry larger than the limit alone is still kept (the newest always stays).
        let mut big = SpectralDocument::with_history_limit(1);
        big.set_audio(ramp(1, 100, 0.0), 48_000.0, "b");
        big.apply_region("only", 0, ramp(1, 100, 1.0)).unwrap();
        assert_eq!(big.history().len(), 1);

        // The setter keeps the legacy minimum.
        big.set_history_memory_limit(10);
        assert_eq!(big.history_memory_limit(), MIN_HISTORY_LIMIT);
        assert_eq!(
            SpectralDocument::new().history_memory_limit(),
            DEFAULT_HISTORY_LIMIT
        );
    }

    #[test]
    fn edits_are_clamped_and_times_map_to_samples() {
        let mut d = SpectralDocument::new();
        d.set_audio(ramp(1, 10, 0.0), 10.0, "x");
        d.apply_edit("tail", 8, 100, vec![vec![7.0]], 0.0).unwrap();
        assert_eq!(d.audio()[0], [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 7.0]);
        assert_eq!(d.seconds_to_sample(0.44), 4);
        assert_eq!(d.seconds_to_sample(-1.0), 0);
        assert_eq!(d.seconds_to_sample(99.0), 9);
        let r = d.revision();
        d.undo().unwrap();
        assert!(d.revision() > r);
        d.set_audio(Vec::new(), 0.0, "none");
        assert_eq!(d.sample_rate(), 48_000.0);
        assert!(d.is_empty());
    }
}
