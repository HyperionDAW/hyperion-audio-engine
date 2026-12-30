//! Core vocabulary shared by every HyperION engine crate.
//!
//! The crate has no OS dependencies and its
//! hot-path types never allocate.
//!
//! * [`buffer`] — planar `f32` audio storage and zero-copy views.
//! * [`bus`] — channel layouts and bus descriptions.
//! * [`event`] — sample-accurate events (notes, MIDI 1.0/2.0, parameter changes).
//! * [`param`] — parameter ids, metadata and plain/normalized mapping.
//! * [`time`] — timeline and musical time units.
//! * [`transport`] — per-block transport snapshot.
//! * [`processor`] — the [`Processor`] trait every graph node implements.

pub mod buffer;
pub mod bus;
pub mod event;
pub mod param;
pub mod processor;
pub mod time;
pub mod transport;

pub use buffer::{AudioBuffer, AudioView, AudioViewMut};
pub use bus::{BusInfo, BusKind, BusLayout, ChannelLayout};
pub use event::{Event, EventBody, EventBuffer, NoteExpression, NoteId};
pub use param::{ParamFlags, ParamId, ParamInfo, ParamRange};
pub use processor::{
    ContentState, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor,
    ProcessorError, Tail,
};
pub use time::{Beats, SampleTime, Tempo, TimeSignature};
pub use transport::TransportInfo;
