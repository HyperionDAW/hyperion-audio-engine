//! Running a tool on a document: the region it needs (selection plus context), the blend of
//! its output back through the selection, the result as one undoable edit, the removed part
//! ("delta"), and the short previews the editor plays while parameters move.
//!
//! Everything runs on a [`DocumentSnapshot`] on the caller's thread, so the editor can render
//! in the background while the user keeps looking at the document; a result made from an
//! older state is refused when applied ([`EditError::Stale`]).

use super::Job;
use super::document::{
    DocumentSnapshot, EditError, Planar, SpectralDocument, copy_region, planar_len,
};
use super::module::{Learned, ModuleError, Params, SpectralModule};
use super::ops::{Region, blend_with_selection, delta_of};
use super::selection::Selection;

/// Audio around the selection a preview plays (seconds on each side).
pub const PREVIEW_MARGIN_SECONDS: f64 = 0.4;
/// Longest preview (seconds).
pub const PREVIEW_MAX_SECONDS: f64 = 40.0;
/// Length of a preview without a selection, from the cursor (seconds).
pub const PREVIEW_DEFAULT_SECONDS: f64 = 10.0;
/// Edge ramp of a preview without a selection (milliseconds).
pub const PREVIEW_FEATHER_MS: f32 = 20.0;

/// A rendered edit, ready to be applied to the document it was made from.
#[derive(Debug, Clone)]
pub struct RenderResult {
    /// Undo label (the tool's name).
    pub label: String,
    /// First replaced frame.
    pub start: usize,
    /// Frames replaced.
    pub replaced: usize,
    /// The new audio of the range (any length for time edits).
    pub audio: Planar,
    /// Sample rate after the edit (0: unchanged).
    pub new_sample_rate: f64,
    /// Revision of the snapshot it was made from.
    pub revision: u64,
}

impl RenderResult {
    /// Applies the edit as one undo step.
    ///
    /// # Errors
    /// [`EditError::Stale`] when the document changed since the snapshot, and the
    /// [`SpectralDocument::apply_edit`] errors.
    pub fn apply(self, doc: &mut SpectralDocument) -> Result<(), EditError> {
        if doc.revision() != self.revision {
            return Err(EditError::Stale);
        }
        doc.apply_edit(
            &self.label,
            self.start,
            self.replaced,
            self.audio,
            self.new_sample_rate,
        )
    }

    /// What the edit takes away (`before - after` over the range), for "listen to what is
    /// removed"; silence when the edit changes the length.
    pub fn delta(&self, snapshot: &DocumentSnapshot) -> Planar {
        delta_of(&snapshot.audio, self.start, self.replaced, &self.audio)
    }
}

/// Audio of a preview: the same range before and after the tool.
#[derive(Debug, Clone)]
pub struct Preview {
    /// First frame of the range in the document.
    pub start: usize,
    /// Sample rate.
    pub sample_rate: f64,
    /// The range as it is.
    pub original: Planar,
    /// The range after the tool.
    pub processed: Planar,
}

impl Preview {
    /// `original - processed`: what the tool takes away. Silence when the lengths differ.
    pub fn delta(&self) -> Planar {
        delta_of(
            &self.original,
            0,
            planar_len(&self.original),
            &self.processed,
        )
    }
}

fn to_frame(t: f64, sample_rate: f64, len: usize) -> usize {
    ((t.max(0.0) * sample_rate).round() as usize).min(len)
}

/// Runs `module` on `selection` of `snapshot` and returns the edit.
///
/// The range is the selection plus the tool's context on each side (the whole file without
/// a selection). A tool that does not weight its own change by the selection is blended back
/// through it: a time crossfade, or with a frequency limit the masked STFT of the difference;
/// unselected channels keep their audio either way.
///
/// # Errors
/// [`ModuleError::NeedsSelection`], [`ModuleError::EmptyAudio`], cancellation and the tool's
/// own errors.
pub fn render(
    snapshot: &DocumentSnapshot,
    selection: &Selection,
    module: &dyn SpectralModule,
    params: &Params,
    job: &mut Job<'_>,
) -> Result<RenderResult, ModuleError> {
    let len = snapshot.len();
    let sr = snapshot.sample_rate;
    if len == 0 {
        return Err(ModuleError::EmptyAudio);
    }
    if module.requires_stereo() && snapshot.channels() < 2 {
        return Err(ModuleError::Refused("this tool needs a stereo file"));
    }
    let whole = module.whole_file_only();
    let (lo, hi) = if whole {
        (0, len)
    } else if selection.is_empty() {
        if module.needs_selection() {
            return Err(ModuleError::NeedsSelection);
        }
        (0, len)
    } else {
        let context = module.context_seconds(params).max(0.0);
        (
            to_frame(selection.t0 - context, sr, len),
            to_frame(selection.t1 + context, sr, len),
        )
    };
    if hi <= lo {
        return Err(ModuleError::EmptyAudio);
    }
    let original = copy_region(&snapshot.audio, lo, hi - lo);
    let mut work = original.clone();
    let region = Region {
        sample_rate: sr,
        start: lo,
        selection,
    };
    module.process(&mut work, &region, params, job)?;
    let same_length = work.len() == original.len() && planar_len(&work) == planar_len(&original);
    if same_length && !whole {
        if module.applies_mask() {
            for (ch, (w, o)) in work.iter_mut().zip(&original).enumerate() {
                if !selection.includes_channel(ch) {
                    w.copy_from_slice(o);
                }
            }
        } else {
            blend_with_selection(&original, &mut work, &region, job)?;
        }
    }
    Ok(RenderResult {
        label: module.name().to_owned(),
        start: lo,
        replaced: hi - lo,
        audio: work,
        new_sample_rate: module.output_sample_rate(params, sr).unwrap_or(0.0),
        revision: snapshot.revision,
    })
}

/// A short render to listen to while the parameters move: the selection with
/// [`PREVIEW_MARGIN_SECONDS`] around it, at most [`PREVIEW_MAX_SECONDS`]; without a selection
/// [`PREVIEW_DEFAULT_SECONDS`] from `cursor_seconds` with [`PREVIEW_FEATHER_MS`] edges.
///
/// # Errors
/// As [`render`] (a tool that needs a selection still needs one), and [`ModuleError::Refused`]
/// for a tool that changes the sample rate: a [`Preview`] has the rate of the file.
pub fn render_preview(
    snapshot: &DocumentSnapshot,
    selection: &Selection,
    cursor_seconds: f64,
    module: &dyn SpectralModule,
    params: &Params,
    job: &mut Job<'_>,
) -> Result<Preview, ModuleError> {
    let len = snapshot.len();
    let sr = snapshot.sample_rate;
    if len == 0 {
        return Err(ModuleError::EmptyAudio);
    }
    if module.output_sample_rate(params, sr).is_some() {
        return Err(ModuleError::Refused(
            "this tool changes the sample rate; render it to hear the result",
        ));
    }
    let length = len as f64 / sr;
    let mut sel = if selection.is_empty() {
        if module.needs_selection() {
            return Err(ModuleError::NeedsSelection);
        }
        let t0 = cursor_seconds.clamp(0.0, length);
        let t0 = if length - t0 < 0.05 { 0.0 } else { t0 };
        Selection {
            feather_ms: PREVIEW_FEATHER_MS,
            ..Selection::time(t0, (t0 + PREVIEW_DEFAULT_SECONDS).min(length))
        }
    } else {
        selection.clone()
    };
    let longest = PREVIEW_MAX_SECONDS - 2.0 * PREVIEW_MARGIN_SECONDS;
    if sel.t1 - sel.t0 > longest {
        // A shape keeps its raster box; the time weight cuts it at the new end.
        sel.t1 = sel.t0 + longest;
    }
    let result = render(snapshot, &sel, module, params, job)?;
    let p0 = to_frame(sel.t0 - PREVIEW_MARGIN_SECONDS, sr, len);
    let p1 = to_frame(sel.t1 + PREVIEW_MARGIN_SECONDS, sr, len).max(p0);
    let original = copy_region(&snapshot.audio, p0, p1 - p0);
    let processed = if result.replaced == planar_len(&result.audio) {
        // Same length: the preview range with the rendered part laid over it.
        let mut processed = original.clone();
        let from = result.start.max(p0);
        let to = (result.start + result.replaced).min(p1);
        for (dst, src) in processed.iter_mut().zip(&result.audio) {
            if to > from {
                dst[from - p0..to - p0]
                    .copy_from_slice(&src[from - result.start..to - result.start]);
            }
        }
        processed
    } else {
        result.audio
    };
    Ok(Preview {
        start: p0,
        sample_rate: sr,
        original,
        processed,
    })
}

/// Lets `module` learn from the selected time range of `snapshot` (every channel; the
/// frequency part of the selection is ignored): a noise profile, a room measurement.
///
/// # Errors
/// [`ModuleError::NeedsSelection`] without a selection, [`ModuleError::EmptyAudio`] when
/// the range is empty, and whatever the tool's [`SpectralModule::learn`] returns.
pub fn learn_from_selection(
    snapshot: &DocumentSnapshot,
    selection: &Selection,
    module: &dyn SpectralModule,
    params: &Params,
    job: &mut Job<'_>,
) -> Result<Learned, ModuleError> {
    if selection.is_empty() {
        return Err(ModuleError::NeedsSelection);
    }
    let sr = snapshot.sample_rate;
    let len = snapshot.len();
    let a = to_frame(selection.t0, sr, len);
    let b = to_frame(selection.t1, sr, len);
    if b <= a {
        return Err(ModuleError::EmptyAudio);
    }
    let audio: Planar = snapshot.audio.iter().map(|c| c[a..b].to_vec()).collect();
    module.learn(&audio, sr, params, job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectral_edit::SpectralError;
    use crate::spectral_edit::module::{ModuleCategory, ModuleRegistry, ParamSpec};
    use core::sync::atomic::AtomicBool;

    const SR: f64 = 48_000.0;

    fn doc(channels: usize, seconds: f64, value: f32) -> SpectralDocument {
        let len = (seconds * SR) as usize;
        let mut d = SpectralDocument::new();
        d.set_audio(vec![vec![value; len]; channels], SR, "take");
        d
    }

    /// Sets every sample of its range to zero (no mask of its own).
    struct Zero;

    impl SpectralModule for Zero {
        fn id(&self) -> &'static str {
            "zero"
        }
        fn name(&self) -> &'static str {
            "Zero"
        }
        fn category(&self) -> ModuleCategory {
            ModuleCategory::Utility
        }
        fn params(&self) -> &'static [ParamSpec] {
            &[]
        }
        fn context_seconds(&self, _: &Params) -> f64 {
            0.25
        }
        fn process(
            &self,
            audio: &mut Planar,
            _: &Region<'_>,
            _: &Params,
            job: &mut Job<'_>,
        ) -> Result<(), ModuleError> {
            job.check()?;
            audio.iter_mut().for_each(|c| c.fill(0.0));
            Ok(())
        }
    }

    #[test]
    fn a_time_selection_renders_its_range_with_context_and_crossfades() {
        let d = doc(2, 2.0, 1.0);
        let snap = d.snapshot();
        let mut sel = Selection::time(0.5, 1.0);
        sel.channel_mask = 0b01;
        let r = render(&snap, &sel, &Zero, &Params::default(), &mut Job::new()).unwrap();
        // Context of 0.25 s on each side.
        assert_eq!((r.start, r.replaced), (12_000, 48_000));
        assert_eq!(r.label, "Zero");
        let left = &r.audio[0];
        assert_eq!(left[0], 1.0, "context stays");
        assert_eq!(left[36_000 - 12_000], 0.0, "inside the selection");
        assert_eq!(left[47_999], 1.0);
        // The unselected channel keeps its audio.
        assert!(r.audio[1].iter().all(|v| *v == 1.0));
        // The delta is what went away.
        let delta = r.delta(&snap);
        assert_eq!(delta[0][36_000 - 12_000], 1.0);
        assert_eq!(delta[1][0], 0.0);
    }

    #[test]
    fn a_result_applies_once_and_a_stale_one_is_refused() {
        let mut d = doc(1, 1.0, 0.5);
        let snap = d.snapshot();
        let sel = Selection::time(0.25, 0.5);
        let r = render(&snap, &sel, &Zero, &Params::default(), &mut Job::new()).unwrap();
        let again = r.clone();
        r.apply(&mut d).unwrap();
        assert_eq!(d.undo_label(), Some("Zero"));
        assert_eq!(d.audio()[0][18_000], 0.0);
        assert_eq!(again.apply(&mut d), Err(EditError::Stale));
        d.undo().unwrap();
        assert_eq!(d.audio()[0][18_000], 0.5);
    }

    #[test]
    fn without_a_selection_the_whole_file_renders_unless_the_tool_needs_one() {
        let d = doc(1, 1.0, 0.5);
        let snap = d.snapshot();
        let r = render(
            &snap,
            &Selection::default(),
            &Zero,
            &Params::default(),
            &mut Job::new(),
        )
        .unwrap();
        assert_eq!((r.start, r.replaced), (0, 48_000));
        assert!(r.audio[0].iter().all(|v| *v == 0.0));

        let registry = ModuleRegistry::with_builtin();
        let repair = registry.get("spectral-repair").unwrap();
        let p = Params::defaults(repair.params());
        assert!(matches!(
            render(
                &snap,
                &Selection::default(),
                repair.as_ref(),
                &p,
                &mut Job::new()
            ),
            Err(ModuleError::NeedsSelection)
        ));
        let empty = SpectralDocument::new().snapshot();
        assert!(matches!(
            render(
                &empty,
                &Selection::time(0.0, 1.0),
                &Zero,
                &p,
                &mut Job::new()
            ),
            Err(ModuleError::EmptyAudio)
        ));
    }

    #[test]
    fn a_cancelled_job_stops_the_render() {
        let d = doc(1, 1.0, 0.5);
        let flag = AtomicBool::new(true);
        let mut job = Job::new().with_cancel(&flag);
        assert!(matches!(
            render(
                &d.snapshot(),
                &Selection::time(0.1, 0.2),
                &Zero,
                &Params::default(),
                &mut job
            ),
            Err(ModuleError::Spectral(SpectralError::Cancelled))
        ));
    }

    #[test]
    fn a_registered_tool_renders_through_the_same_path() {
        let d = doc(1, 1.0, 0.5);
        let snap = d.snapshot();
        let registry = ModuleRegistry::with_builtin();
        let gain = registry.get("spectral-gain").unwrap();
        let mut p = Params::defaults(gain.params());
        p.set(gain.params(), "gain", -6.0);
        let r = render(
            &snap,
            &Selection::time(0.25, 0.75),
            gain.as_ref(),
            &p,
            &mut Job::new(),
        )
        .unwrap();
        let mid = 24_000 - r.start;
        assert!(
            (r.audio[0][mid] - 0.5 * 0.501_187).abs() < 1e-4,
            "{}",
            r.audio[0][mid]
        );
        assert_eq!(r.audio[0][0], 0.5);
    }

    #[test]
    fn a_preview_covers_the_selection_with_margins_or_ten_seconds_from_the_cursor() {
        let d = doc(1, 60.0, 1.0);
        let snap = d.snapshot();
        let p = render_preview(
            &snap,
            &Selection::time(2.0, 3.0),
            0.0,
            &Zero,
            &Params::default(),
            &mut Job::new(),
        )
        .unwrap();
        assert_eq!(p.start, ((1.6 * SR).round() as usize));
        assert_eq!(planar_len(&p.original), ((1.8 * SR).round() as usize));
        assert_eq!(p.processed[0][0], 1.0);
        assert_eq!(
            p.processed[0][SR as usize], 0.0,
            "the middle of the selection"
        );
        assert_eq!(p.delta()[0][SR as usize], 1.0);

        // No selection: 10 s from the cursor, 20 ms edges.
        let p = render_preview(
            &snap,
            &Selection::default(),
            5.0,
            &Zero,
            &Params::default(),
            &mut Job::new(),
        )
        .unwrap();
        assert_eq!(p.start, ((4.6 * SR).round() as usize));
        assert_eq!(planar_len(&p.processed), ((10.8 * SR).round() as usize));
        let edge = ((0.4 * SR).round() as usize) + ((0.01 * SR).round() as usize);
        assert!(
            (p.processed[0][edge] - 0.5).abs() < 1e-3,
            "{}",
            p.processed[0][edge]
        );

        // A long selection is cut to the longest preview.
        let p = render_preview(
            &snap,
            &Selection::time(0.0, 59.0),
            0.0,
            &Zero,
            &Params::default(),
            &mut Job::new(),
        )
        .unwrap();
        assert!(
            planar_len(&p.original) as f64
                <= (PREVIEW_MAX_SECONDS - PREVIEW_MARGIN_SECONDS) * SR + 1.0
        );
    }

    #[test]
    fn a_tool_that_changes_the_rate_has_no_preview() {
        let d = doc(1, 2.0, 0.5);
        let snap = d.snapshot();
        let registry = ModuleRegistry::with_builtin();
        let tool = registry.get("resample").unwrap();
        let mut p = Params::defaults(tool.params());
        p.set(tool.params(), "rate", 2.0);
        assert_eq!(tool.output_sample_rate(&p, SR), Some(44_100.0));
        for sel in [Selection::default(), Selection::time(1.0, 1.5)] {
            let r = render_preview(&snap, &sel, 1.0, tool.as_ref(), &p, &mut Job::new());
            let error = r.map(|p| p.start);
            assert!(matches!(error, Err(ModuleError::Refused(_))), "{error:?}");
        }
        // The render itself still works, and so does the preview of a rate that stays.
        let whole = render(
            &snap,
            &Selection::default(),
            tool.as_ref(),
            &p,
            &mut Job::new(),
        );
        assert_eq!(whole.unwrap().new_sample_rate, 44_100.0);
        p.set(tool.params(), "rate", 3.0);
        let same = render_preview(
            &snap,
            &Selection::default(),
            0.0,
            tool.as_ref(),
            &p,
            &mut Job::new(),
        )
        .unwrap();
        assert_eq!(same.processed, same.original);
    }
}
