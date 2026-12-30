//! PitchLab core: offline pitch correction for the HyperTune editor.
//!
//! Matches HyperION 1.x behaviour: written from the documented behaviour of its pitch editor (no
//! code translation). Everything here is offline (it allocates); the renderer computes in `f64`.
//!
//! | module | contents |
//! | --- | --- |
//! | [`track`] | YIN pitch tracker (decimated mono, octave-slip fold, rule-based voicing) |
//! | [`notes`] | note segmentation, scale snapping, MIDI guide export |
//! | [`joint`] | joint-channel phase vocoder: per-sample time map, pitch ratio, formant warp and dry/wet mask |
//! | [`render`] | offline renderer: time map, correction/formant/gain curves, block joins, gain and fades |
//!
//! The legacy analysis is a native YIN (it replaced an external pYIN worker), so [`track`] is
//! YIN as well.

pub mod joint;
pub mod notes;
pub mod render;
pub mod track;
