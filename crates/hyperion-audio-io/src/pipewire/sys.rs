//! Linux PipeWire reads (not implemented yet). Until then it lists nothing, so the device manager shows the
//! "PipeWire" type without devices.
//!
//! Planned: [`SystemPipeWire::nodes`] is filled from a registry listener on a `pw_main_loop`
//! (globals of
//! type `PipeWire:Interface:Node` with their `node.name`, `node.description`, `media.class`,
//! `audio.channels`, `audio.position` and `audio.rate` properties) and
//! [`SystemPipeWire::defaults`] from the `default` metadata object (`default.audio.sink` /
//! `default.audio.source`, parsed with [`super::model::default_node_name`]).

use super::PwSystem;
use super::model::PwNode;
use crate::AudioIoError;

/// The PipeWire daemon of the session.
#[derive(Debug, Default)]
pub(super) struct SystemPipeWire {
    _private: (),
}

impl SystemPipeWire {
    pub(super) fn new() -> Self {
        Self::default()
    }
}

impl PwSystem for SystemPipeWire {
    fn nodes(&self) -> Result<Vec<PwNode>, AudioIoError> {
        Err(AudioIoError::Unsupported)
    }
}
