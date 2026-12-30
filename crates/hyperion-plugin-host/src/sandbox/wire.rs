//! Wire formats of the sandbox: fixed-size `#[repr(C)]` records for the shared-memory
//! audio path (events, transport) and a small hand-written binary codec for the control pipe.
//!
//! Both processes run the same crate version; the control codec still checks a protocol version
//! at `Open` and every read is bounds-checked (a corrupt pipe is an error, never a panic).

use std::path::PathBuf;

use hyperion_core::{
    BusInfo, BusKind, BusLayout, ChannelLayout, Event, EventBody, NoteExpression, ParamFlags,
    ParamId, ParamInfo, ParamRange, ProcessMode, SampleTime, TimeSignature, TransportInfo,
};

use crate::mpe::{MpeProfile, MpeRoute};
use crate::{
    EditorKey, HostEvent, KeyAnswer, KeyModifiers, OfferedKey, PluginCategory, PluginDescriptor,
    PluginError, PluginFormatKind,
};

/// Control protocol version (checked at `Open`).
///
/// Protocol 23 adds the ARA document messages ([`Request::Ara`], [`Request::AraOpen`]);
/// protocol 24 adds partial and enveloped archive store and restore (`AraRequest::Store` with a
/// filter, `AraRequest::Restore`) and the archive error kinds, and the ARA content readers
/// (`AraRequest::ContentAvailable`, `ContentGrade`, `ReadContent`, `AraReply::Grade` and
/// `Content`, `AraWireError::ContentUnavailable`), the sample bridge for streamed audio sources
/// (`AraSamples::Streamed`, `AraRequest::AttachSampleBridge`, `SetSampleTimeout`, the `bridge`
/// frames) and `AraRequest::Rename`. Protocol 25 adds `AraRequest::UpdatePlaybackRegion` /
/// `UpdateRegionSequence` (clip move and trim). Protocol 26 adds `AraRequest::SetTimeline` (the
/// host's tempo map and bar signatures for a musical context). Protocol 27
/// adds `CloneAudioModification`, `DeactivateForUndo`, `RequestAnalysis` and
/// `AnalysisIncomplete`. Protocol 28 adds the static tuning content type (31) to the content
/// reads (`AraContent::Tuning`). Protocol 29 adds `MpeProfile::native_tuning`.
pub const PROTOCOL_VERSION: u32 = 29;

mod ara;
pub mod bridge;
pub use ara::{AraReply, AraRequest, AraSamples, AraWireError};

// ---------------------------------------------------------------------------------------------
// Shared-memory records
// ---------------------------------------------------------------------------------------------

/// One event in shared memory (40 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WireEvent {
    /// Frame offset.
    pub frame: u32,
    /// Event port.
    pub port: u16,
    /// Variant tag (0 = empty).
    pub tag: u16,
    /// Small fields (channel, key, ...).
    pub b: [u8; 8],
    /// Word fields (ids, MIDI 2.0 values, UMP words).
    pub w: [u32; 4],
    /// Floating-point field (velocity, normalized values).
    pub f: f64,
}

fn expression_code(kind: NoteExpression) -> Option<u8> {
    Some(match kind {
        NoteExpression::Volume => 0,
        NoteExpression::Pan => 1,
        NoteExpression::Tuning => 2,
        NoteExpression::Vibrato => 3,
        NoteExpression::Expression => 4,
        NoteExpression::Brightness => 5,
        NoteExpression::Pressure => 6,
        _ => return None,
    })
}

fn expression_from(code: u8) -> Option<NoteExpression> {
    Some(match code {
        0 => NoteExpression::Volume,
        1 => NoteExpression::Pan,
        2 => NoteExpression::Tuning,
        3 => NoteExpression::Vibrato,
        4 => NoteExpression::Expression,
        5 => NoteExpression::Brightness,
        6 => NoteExpression::Pressure,
        _ => return None,
    })
}

fn id_word(id: i32) -> u32 {
    u32::from_ne_bytes(id.to_ne_bytes())
}

fn word_id(word: u32) -> i32 {
    i32::from_ne_bytes(word.to_ne_bytes())
}

impl WireEvent {
    /// Encodes `event`; `None` for an event kind this protocol version does not carry.
    pub fn encode(event: &Event) -> Option<Self> {
        let mut w = Self {
            frame: event.frame,
            port: event.port,
            ..Self::default()
        };
        match event.body {
            EventBody::NoteOn {
                channel,
                key,
                velocity,
                note_id,
                tuning,
            } => {
                w.tag = 1;
                w.b[..2].copy_from_slice(&[channel, key]);
                w.f = f64::from(velocity);
                w.w[0] = id_word(note_id);
                w.w[1] = tuning.to_bits();
            }
            EventBody::NoteOff {
                channel,
                key,
                velocity,
                note_id,
            } => {
                w.tag = 2;
                w.b[..2].copy_from_slice(&[channel, key]);
                w.f = f64::from(velocity);
                w.w[0] = id_word(note_id);
            }
            EventBody::NoteChoke {
                channel,
                key,
                note_id,
            } => {
                w.tag = 3;
                w.b[..2].copy_from_slice(&[channel, key]);
                w.w[0] = id_word(note_id);
            }
            EventBody::NoteExpression {
                channel,
                key,
                note_id,
                kind,
                value,
            } => {
                w.tag = 4;
                w.b[..3].copy_from_slice(&[channel, key, expression_code(kind)?]);
                w.w[0] = id_word(note_id);
                w.f = value;
            }
            EventBody::PolyPressure {
                channel,
                key,
                value,
            } => {
                w.tag = 5;
                w.b[..2].copy_from_slice(&[channel, key]);
                w.w[0] = value;
            }
            EventBody::ControlChange {
                channel,
                controller,
                value,
            } => {
                w.tag = 6;
                w.b[..2].copy_from_slice(&[channel, controller]);
                w.w[0] = value;
            }
            EventBody::ChannelPressure { channel, value } => {
                w.tag = 7;
                w.b[0] = channel;
                w.w[0] = value;
            }
            EventBody::PitchBend { channel, value } => {
                w.tag = 8;
                w.b[0] = channel;
                w.w[0] = value;
            }
            EventBody::ProgramChange {
                channel,
                program,
                bank,
            } => {
                w.tag = 9;
                let (has, msb, lsb) = bank.map_or((0, 0, 0), |(m, l)| (1, m, l));
                w.b[..5].copy_from_slice(&[channel, program, has, msb, lsb]);
            }
            EventBody::Midi1 { bytes, len } => {
                w.tag = 10;
                w.b[..3].copy_from_slice(&bytes);
                w.b[3] = len;
            }
            EventBody::Ump { words, len } => {
                w.tag = 11;
                w.w = words;
                w.b[0] = len;
            }
            EventBody::SysEx { start, len } => {
                w.tag = 12;
                w.w[..2].copy_from_slice(&[start, len]);
            }
            EventBody::Param { id, value } => {
                w.tag = 13;
                w.w[0] = id.0;
                w.f = value;
            }
            _ => return None,
        }
        Some(w)
    }

    /// Decodes; `None` for an unknown tag.
    pub fn decode(&self) -> Option<Event> {
        let [b0, b1, b2, b3, b4, ..] = self.b;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "velocities were widened from f32 by `encode`"
        )]
        let velocity = self.f as f32;
        let body = match self.tag {
            1 => EventBody::NoteOn {
                channel: b0,
                key: b1,
                velocity,
                note_id: word_id(self.w[0]),
                tuning: f32::from_bits(self.w[1]),
            },
            2 => EventBody::NoteOff {
                channel: b0,
                key: b1,
                velocity,
                note_id: word_id(self.w[0]),
            },
            3 => EventBody::NoteChoke {
                channel: b0,
                key: b1,
                note_id: word_id(self.w[0]),
            },
            4 => EventBody::NoteExpression {
                channel: b0,
                key: b1,
                note_id: word_id(self.w[0]),
                kind: expression_from(b2)?,
                value: self.f,
            },
            5 => EventBody::PolyPressure {
                channel: b0,
                key: b1,
                value: self.w[0],
            },
            6 => EventBody::ControlChange {
                channel: b0,
                controller: b1,
                value: self.w[0],
            },
            7 => EventBody::ChannelPressure {
                channel: b0,
                value: self.w[0],
            },
            8 => EventBody::PitchBend {
                channel: b0,
                value: self.w[0],
            },
            9 => EventBody::ProgramChange {
                channel: b0,
                program: b1,
                bank: (b2 != 0).then_some((b3, b4)),
            },
            10 => EventBody::Midi1 {
                bytes: [b0, b1, b2],
                len: b3,
            },
            11 => EventBody::Ump {
                words: self.w,
                len: b0,
            },
            12 => EventBody::SysEx {
                start: self.w[0],
                len: self.w[1],
            },
            13 => EventBody::Param {
                id: ParamId(self.w[0]),
                value: self.f,
            },
            _ => return None,
        };
        Some(Event {
            frame: self.frame,
            port: self.port,
            body,
        })
    }
}

/// Transport snapshot in shared memory.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WireTransport {
    sample_rate: f64,
    position: i64,
    position_beats: f64,
    bar_start_beats: f64,
    tempo_bpm: f64,
    loop_start_beats: f64,
    loop_end_beats: f64,
    continuous_frames: u64,
    host_time_ns: u64,
    deadline_ns: u64,
    bar_index: i32,
    numerator: u16,
    denominator: u16,
    flags: u32,
    reserved: u32,
}

const PLAYING: u32 = 1;
const RECORDING: u32 = 2;
const LOOPING: u32 = 4;

impl WireTransport {
    /// Copies `t`.
    pub fn encode(t: &TransportInfo) -> Self {
        Self {
            sample_rate: t.sample_rate,
            position: t.position.0,
            position_beats: t.position_beats,
            bar_start_beats: t.bar_start_beats,
            tempo_bpm: t.tempo_bpm,
            loop_start_beats: t.loop_start_beats,
            loop_end_beats: t.loop_end_beats,
            continuous_frames: t.continuous_frames,
            host_time_ns: t.host_time_ns,
            deadline_ns: t.deadline_ns,
            bar_index: t.bar_index,
            numerator: t.time_signature.numerator,
            denominator: t.time_signature.denominator,
            flags: (u32::from(t.playing) * PLAYING)
                | (u32::from(t.recording) * RECORDING)
                | (u32::from(t.looping) * LOOPING),
            reserved: 0,
        }
    }

    /// The transport it carries.
    pub fn decode(&self) -> TransportInfo {
        TransportInfo {
            sample_rate: self.sample_rate,
            playing: self.flags & PLAYING != 0,
            recording: self.flags & RECORDING != 0,
            looping: self.flags & LOOPING != 0,
            position: SampleTime(self.position),
            position_beats: self.position_beats,
            bar_start_beats: self.bar_start_beats,
            bar_index: self.bar_index,
            tempo_bpm: self.tempo_bpm,
            time_signature: TimeSignature {
                numerator: self.numerator,
                denominator: self.denominator,
            },
            loop_start_beats: self.loop_start_beats,
            loop_end_beats: self.loop_end_beats,
            continuous_frames: self.continuous_frames,
            host_time_ns: self.host_time_ns,
            // Absolute `HostTime` ns: the clock is system-wide, so it means the same instant in
            // the sandbox process.
            deadline_ns: self.deadline_ns,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Control codec
// ---------------------------------------------------------------------------------------------

/// A malformed control message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireError;

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("malformed sandbox control message")
    }
}

/// Message writer.
#[derive(Debug, Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn f64(&mut self, v: f64) -> &mut Self {
        self.u64(v.to_bits())
    }
    fn len(&mut self, n: usize) -> &mut Self {
        self.u32(u32::try_from(n).unwrap_or(u32::MAX))
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.len(v.len());
        self.0.extend_from_slice(v);
        self
    }
    fn str(&mut self, v: &str) -> &mut Self {
        self.bytes(v.as_bytes())
    }
}

/// Message reader.
#[derive(Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Reads `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(n).ok_or(WireError)?;
        let slice = self.data.get(self.pos..end).ok_or(WireError)?;
        self.pos = end;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| WireError)?,
        ))
    }
    fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| WireError)?,
        ))
    }
    fn f64(&mut self) -> Result<f64, WireError> {
        Ok(f64::from_bits(self.u64()?))
    }
    fn len(&mut self) -> Result<usize, WireError> {
        usize::try_from(self.u32()?).map_err(|_| WireError)
    }
    fn bytes(&mut self) -> Result<Vec<u8>, WireError> {
        let n = self.len()?;
        Ok(self.take(n)?.to_vec())
    }
    fn str(&mut self) -> Result<String, WireError> {
        String::from_utf8(self.bytes()?).map_err(|_| WireError)
    }
    /// Every byte was read.
    fn finish(&self) -> Result<(), WireError> {
        (self.pos == self.data.len()).then_some(()).ok_or(WireError)
    }
}

fn format_code(kind: PluginFormatKind) -> u8 {
    match kind {
        PluginFormatKind::Vst3 => 0,
        PluginFormatKind::Clap => 1,
        PluginFormatKind::Lv2 => 2,
        PluginFormatKind::Au => 3,
        _ => 4,
    }
}

fn format_from(code: u8) -> PluginFormatKind {
    match code {
        0 => PluginFormatKind::Vst3,
        1 => PluginFormatKind::Clap,
        2 => PluginFormatKind::Lv2,
        3 => PluginFormatKind::Au,
        _ => PluginFormatKind::Internal,
    }
}

fn mode_code(mode: ProcessMode) -> u8 {
    match mode {
        ProcessMode::Realtime => 0,
        ProcessMode::Prefetch => 1,
        ProcessMode::Offline => 2,
    }
}

fn mode_from(code: u8) -> Result<ProcessMode, WireError> {
    Ok(match code {
        0 => ProcessMode::Realtime,
        1 => ProcessMode::Prefetch,
        2 => ProcessMode::Offline,
        _ => return Err(WireError),
    })
}

/// Requests from the application to the sandbox process.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// Instantiate a plugin.
    Open {
        /// Protocol version of the application.
        version: u32,
        /// Format.
        format: PluginFormatKind,
        /// Bundle or library.
        path: PathBuf,
        /// Format-specific class id.
        id: String,
        /// Sample rate.
        sample_rate: f64,
        /// Maximum block size.
        max_block_frames: u32,
        /// [`crate::InstantiateConfig::all_output_buses`].
        all_output_buses: bool,
    },
    /// Map the shared region (handles already duplicated into the sandbox process).
    Attach {
        /// File mapping handle value in the sandbox process.
        mapping: u64,
        /// Request event handle value.
        request: u64,
        /// Done event handle value.
        done: u64,
        /// Region geometry.
        layout: super::shm::Layout,
    },
    /// Prepare (starts the audio thread).
    Prepare {
        /// Sample rate.
        sample_rate: f64,
        /// Maximum block size.
        max_block_frames: u32,
        /// Process mode.
        mode: ProcessMode,
    },
    /// Release (stops the audio thread).
    Release,
    /// Save the state.
    SaveState,
    /// Load a state.
    LoadState(Vec<u8>),
    /// Set a parameter from the host (normalized).
    SetParam(ParamId, f64),
    /// Display text of a value.
    FormatParam(ParamId, f64),
    /// Pump plugin requests; returns the host events.
    Idle,
    /// Exit.
    Shutdown,
    /// Open the editor as a child of a window of the application process.
    EditorOpen {
        /// Native parent (`HWND` value; window handles are valid across processes).
        parent: u64,
        /// Content scale of the display.
        scale: f64,
    },
    /// [`crate::PluginEditor::set_size`] (logical pixels).
    EditorSetSize(u32, u32),
    /// [`crate::PluginEditor::set_scale`].
    EditorSetScale(f64),
    /// [`crate::PluginEditor::set_focus`].
    EditorSetFocus(bool),
    /// [`crate::PluginEditor::wheel`]; replies with [`Reply::Handled`].
    EditorWheel(f32),
    /// [`crate::PluginEditor::offer_key`]; replies with [`Reply::Key`].
    EditorKey(OfferedKey),
    /// Close the editor.
    EditorClose,
    /// Program names and the current program.
    Programs,
    /// Reads the plugin's parameter list again (after [`HostEvent::ParamsChanged`]).
    Params,
    /// Select a program; replies with the state after it.
    SetProgram(u32),
    /// [`crate::PluginController::load_state_checked`].
    LoadStateChecked(Vec<u8>),
    /// [`crate::PluginController::load_preset_file`]; replies with the state after it.
    LoadPresetFile(PathBuf),
    /// [`crate::PluginController::parse_param`]; replies with [`Reply::Value`] (protocol 21).
    ParseParam(ParamId, String),
    /// [`crate::PluginController::host_edits_in_flight`] of the plug-in in the sandbox;
    /// replies with [`Reply::Handled`] (`true`: edits still wait for a block; protocol 22).
    HostEditsInFlight,
    /// An ARA document message ([`AraRequest`]); replies [`Reply::Ara`] or [`Reply::AraErr`]
    /// (protocol 23).
    Ara(AraRequest),
    /// [`Self::Open`] for an instance bound to the document `AraRequest::CreateDocument` made,
    /// with the roles `roles` (`AraRoles` bits); replies like `Open`, or [`Reply::AraErr`] when
    /// the document or the roles refuse (protocol 23).
    AraOpen {
        /// Protocol version of the application.
        version: u32,
        /// Format.
        format: PluginFormatKind,
        /// Bundle or library.
        path: PathBuf,
        /// Format-specific class id.
        id: String,
        /// Sample rate.
        sample_rate: f64,
        /// Maximum block size.
        max_block_frames: u32,
        /// [`crate::InstantiateConfig::all_output_buses`].
        all_output_buses: bool,
        /// `AraRoles` bits to bind with.
        roles: i32,
    },
}

impl Request {
    /// Encodes the message.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Self::Open {
                version,
                format,
                path,
                id,
                sample_rate,
                max_block_frames,
                all_output_buses,
            } => {
                w.u8(1)
                    .u32(*version)
                    .u8(format_code(*format))
                    .str(&path.to_string_lossy())
                    .str(id)
                    .f64(*sample_rate)
                    .u32(*max_block_frames)
                    .u8(u8::from(*all_output_buses));
            }
            Self::Attach {
                mapping,
                request,
                done,
                layout,
            } => {
                w.u8(2).u64(*mapping).u64(*request).u64(*done);
                w.u32(layout.max_frames)
                    .u32(layout.channels)
                    .u32(layout.event_capacity)
                    .u32(layout.param_count)
                    .u32(layout.aux_in)
                    .u32(layout.aux_out);
            }
            Self::Prepare {
                sample_rate,
                max_block_frames,
                mode,
            } => {
                w.u8(3)
                    .f64(*sample_rate)
                    .u32(*max_block_frames)
                    .u8(mode_code(*mode));
            }
            Self::Release => {
                w.u8(4);
            }
            Self::SaveState => {
                w.u8(5);
            }
            Self::LoadState(data) => {
                w.u8(6).bytes(data);
            }
            Self::SetParam(id, value) => {
                w.u8(7).u32(id.0).f64(*value);
            }
            Self::FormatParam(id, value) => {
                w.u8(8).u32(id.0).f64(*value);
            }
            Self::Idle => {
                w.u8(9);
            }
            Self::Shutdown => {
                w.u8(10);
            }
            Self::EditorOpen { parent, scale } => {
                w.u8(11).u64(*parent).f64(*scale);
            }
            Self::EditorSetSize(width, height) => {
                w.u8(12).u32(*width).u32(*height);
            }
            Self::EditorSetScale(scale) => {
                w.u8(13).f64(*scale);
            }
            Self::EditorSetFocus(focused) => {
                w.u8(14).u8(u8::from(*focused));
            }
            Self::EditorClose => {
                w.u8(15);
            }
            Self::Programs => {
                w.u8(16);
            }
            Self::SetProgram(index) => {
                w.u8(17).u32(*index);
            }
            Self::LoadStateChecked(data) => {
                w.u8(18).bytes(data);
            }
            Self::LoadPresetFile(path) => {
                w.u8(19).str(&path.to_string_lossy());
            }
            Self::Params => {
                w.u8(20);
            }
            Self::EditorWheel(distance) => {
                w.u8(21).u32(distance.to_bits());
            }
            Self::EditorKey(key) => {
                let m = key.modifiers;
                w.u8(22)
                    .u32(key.character.map_or(u32::MAX, u32::from))
                    .u8(key.key.map_or(0, EditorKey::code))
                    .u8(u8::from(m.shift)
                        | u8::from(m.alt) << 1
                        | u8::from(m.command) << 2
                        | u8::from(m.control) << 3);
            }
            Self::ParseParam(id, text) => {
                w.u8(23).u32(id.0).str(text);
            }
            Self::HostEditsInFlight => {
                w.u8(24);
            }
            Self::Ara(request) => {
                w.u8(25);
                request.put(&mut w);
            }
            Self::AraOpen {
                version,
                format,
                path,
                id,
                sample_rate,
                max_block_frames,
                all_output_buses,
                roles,
            } => {
                w.u8(26)
                    .u32(*version)
                    .u8(format_code(*format))
                    .str(&path.to_string_lossy())
                    .str(id)
                    .f64(*sample_rate)
                    .u32(*max_block_frames)
                    .u8(u8::from(*all_output_buses))
                    .u32(u32::from_le_bytes(roles.to_le_bytes()));
            }
        }
        w.0
    }

    /// Decodes a message.
    pub fn decode(data: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(data);
        let message = match r.u8()? {
            1 => Self::Open {
                version: r.u32()?,
                format: format_from(r.u8()?),
                path: PathBuf::from(r.str()?),
                id: r.str()?,
                sample_rate: r.f64()?,
                max_block_frames: r.u32()?,
                all_output_buses: r.u8()? != 0,
            },
            2 => Self::Attach {
                mapping: r.u64()?,
                request: r.u64()?,
                done: r.u64()?,
                layout: super::shm::Layout::new(r.u32()?, r.u32()?, r.u32()?, r.u32()?)
                    .with_aux(r.u32()?, r.u32()?),
            },
            3 => Self::Prepare {
                sample_rate: r.f64()?,
                max_block_frames: r.u32()?,
                mode: mode_from(r.u8()?)?,
            },
            4 => Self::Release,
            5 => Self::SaveState,
            6 => Self::LoadState(r.bytes()?),
            7 => Self::SetParam(ParamId(r.u32()?), r.f64()?),
            8 => Self::FormatParam(ParamId(r.u32()?), r.f64()?),
            9 => Self::Idle,
            10 => Self::Shutdown,
            11 => Self::EditorOpen {
                parent: r.u64()?,
                scale: r.f64()?,
            },
            12 => Self::EditorSetSize(r.u32()?, r.u32()?),
            13 => Self::EditorSetScale(r.f64()?),
            14 => Self::EditorSetFocus(r.u8()? != 0),
            15 => Self::EditorClose,
            16 => Self::Programs,
            17 => Self::SetProgram(r.u32()?),
            18 => Self::LoadStateChecked(r.bytes()?),
            19 => Self::LoadPresetFile(PathBuf::from(r.str()?)),
            20 => Self::Params,
            21 => Self::EditorWheel(f32::from_bits(r.u32()?)),
            23 => Self::ParseParam(ParamId(r.u32()?), r.str()?),
            24 => Self::HostEditsInFlight,
            25 => Self::Ara(AraRequest::get(&mut r)?),
            26 => Self::AraOpen {
                version: r.u32()?,
                format: format_from(r.u8()?),
                path: PathBuf::from(r.str()?),
                id: r.str()?,
                sample_rate: r.f64()?,
                max_block_frames: r.u32()?,
                all_output_buses: r.u8()? != 0,
                roles: i32::from_le_bytes(r.u32()?.to_le_bytes()),
            },
            22 => {
                let character = r.u32()?;
                let key = r.u8()?;
                let bits = r.u8()?;
                Self::EditorKey(OfferedKey {
                    character: if character == u32::MAX {
                        None
                    } else {
                        Some(char::from_u32(character).ok_or(WireError)?)
                    },
                    key: if key == 0 {
                        None
                    } else {
                        Some(EditorKey::from_code(key).ok_or(WireError)?)
                    },
                    modifiers: KeyModifiers {
                        shift: bits & 1 != 0,
                        alt: bits & 2 != 0,
                        command: bits & 4 != 0,
                        control: bits & 8 != 0,
                    },
                })
            }
            _ => return Err(WireError),
        };
        r.finish()?;
        Ok(message)
    }
}

/// What `Open` returns.
#[derive(Debug, Clone, PartialEq)]
pub struct Opened {
    /// The plugin's descriptor (as the in-process adapter reports it).
    pub descriptor: PluginDescriptor,
    /// Its parameters.
    pub params: Vec<ParamInfo>,
    /// Current latency.
    pub latency: u32,
    /// [`crate::PluginController::mpe_profile`].
    pub mpe: MpeProfile,
    /// [`crate::PluginController::output_buses`].
    pub outputs: Vec<BusInfo>,
}

/// Geometry of an open editor (reply to the editor requests that change it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorInfo {
    /// [`crate::PluginEditor::size`].
    pub size: (u32, u32),
    /// [`crate::PluginEditor::native_size`].
    pub native_size: (u32, u32),
    /// [`crate::PluginEditor::can_resize`].
    pub can_resize: bool,
}

/// Replies from the sandbox process.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Done.
    Ok,
    /// Failed: the plug-in error with its kind, so a crash while loading stays a crash
    /// (protocol 17; before, every error crossed as text and opened as `LoadFailed`).
    Err(PluginError),
    /// `Open` succeeded.
    Opened(Box<Opened>),
    /// `SaveState` result.
    State(Vec<u8>),
    /// `Idle` result: plugin events in order, the latency now, and whether the instance raised
    /// its editor wake since the last idle (protocol 20).
    Events(Vec<HostEvent>, u32, bool),
    /// `FormatParam` result.
    Text(String),
    /// Editor geometry after `EditorOpen`, `EditorSetSize` or `EditorSetScale`.
    Editor(EditorInfo),
    /// `Programs` result: names and the current index.
    Programs(Vec<String>, Option<u32>),
    /// `Params` result: the plugin's current parameter list.
    Params(Vec<ParamInfo>),
    /// `EditorWheel` result: whether the plugin used the wheel turn.
    Handled(bool),
    /// `EditorKey` result.
    Key(KeyAnswer),
    /// Not an answer: during `Open`, the worker starts the named load step
    /// (`crate::load_timing`), this many microseconds after it took the request, by its own
    /// clock. Any number of these may come before the call's answer.
    Progress(String, u64),
    /// Not an answer: the worker took the request and starts handling it. Until this comes,
    /// the worker's thread is still busy with something else (its window messages, idle).
    Taken,
    /// Not an answer: before the answer to `EditorOpen`, the plug-in's open steps as the
    /// worker timed them (protocol 19; [`crate::EditorOpenReport`]).
    EditorSteps(EditorSteps),
    /// `ParseParam` result: the normalized value, `None` when the plug-in did not parse it.
    Value(Option<f64>),
    /// An ARA document message succeeded (protocol 23).
    Ara(AraReply),
    /// An ARA document message failed, with the error kind of the document (protocol 23).
    AraErr(AraWireError),
}

/// The plug-in's editor open steps timed in the sandbox, in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorSteps {
    /// The create step.
    pub create_us: u64,
    /// The attach step.
    pub attach_us: u64,
    /// The first size step.
    pub first_size_us: u64,
    /// The step that failed ([`crate::OpenStep`] wire number), when the open failed.
    pub failed: Option<u8>,
}

/// Wire code and text of a plug-in error.
fn error_parts(error: &PluginError) -> (u8, &str) {
    match error {
        PluginError::LoadFailed(m) => (0, m),
        PluginError::NotFound(m) => (1, m),
        PluginError::Rejected(m) => (2, m),
        PluginError::InvalidState(m) => (3, m),
        PluginError::Unsupported => (4, ""),
        PluginError::Crashed(m) => (5, m),
        PluginError::TimedOut(m) => (6, m),
    }
}

/// The plug-in error of a wire code (an unknown code reads as a load failure).
fn error_from(kind: u8, text: String) -> PluginError {
    match kind {
        1 => PluginError::NotFound(text),
        2 => PluginError::Rejected(text),
        3 => PluginError::InvalidState(text),
        4 => PluginError::Unsupported,
        5 => PluginError::Crashed(text),
        6 => PluginError::TimedOut(text),
        _ => PluginError::LoadFailed(text),
    }
}

fn category_code(c: PluginCategory) -> u8 {
    match c {
        PluginCategory::Instrument => 0,
        PluginCategory::Effect => 1,
        PluginCategory::NoteEffect => 2,
        PluginCategory::Analyzer => 3,
        PluginCategory::Other => 4,
    }
}

fn category_from(code: u8) -> PluginCategory {
    match code {
        0 => PluginCategory::Instrument,
        1 => PluginCategory::Effect,
        2 => PluginCategory::NoteEffect,
        3 => PluginCategory::Analyzer,
        _ => PluginCategory::Other,
    }
}

fn mpe_route_code(route: MpeRoute) -> u8 {
    match route {
        MpeRoute::RawMidi => 0,
        MpeRoute::Vst3AllMidi => 1,
        MpeRoute::Vst3Mapped => 2,
        MpeRoute::ClapNotesOnly => 3,
        MpeRoute::NoMidi => 4,
    }
}

fn channel_mask(channels: &[bool; 16]) -> u32 {
    channels
        .iter()
        .enumerate()
        .filter(|(_, on)| **on)
        .fold(0, |mask, (i, _)| mask | (1 << i))
}

fn mask_channels(mask: u32) -> [bool; 16] {
    core::array::from_fn(|i| mask & (1 << i) != 0)
}

/// MPE profile: route `u8`, bend/pressure/timbre channel masks `u32`, RPN `u8`, per note `u8`,
/// bend range `f64`, switch present `u8` + id `u32`, native tuning `u8`.
fn put_mpe(w: &mut Writer, mpe: &MpeProfile) {
    w.u8(mpe_route_code(mpe.route))
        .u32(channel_mask(&mpe.pitch_bend))
        .u32(channel_mask(&mpe.pressure))
        .u32(channel_mask(&mpe.timbre))
        .u8(u8::from(mpe.hears_rpn))
        .u8(u8::from(mpe.per_note))
        .f64(mpe.bend_range_semitones)
        .u8(u8::from(mpe.mpe_switch.is_some()))
        .u32(mpe.mpe_switch.map_or(0, |id| id.0))
        .u8(u8::from(mpe.native_tuning));
}

fn get_mpe(r: &mut Reader<'_>) -> Result<MpeProfile, WireError> {
    let route = match r.u8()? {
        0 => MpeRoute::RawMidi,
        1 => MpeRoute::Vst3AllMidi,
        2 => MpeRoute::Vst3Mapped,
        3 => MpeRoute::ClapNotesOnly,
        4 => MpeRoute::NoMidi,
        _ => return Err(WireError),
    };
    let pitch_bend = mask_channels(r.u32()?);
    let pressure = mask_channels(r.u32()?);
    let timbre = mask_channels(r.u32()?);
    let hears_rpn = r.u8()? != 0;
    let per_note = r.u8()? != 0;
    let bend_range_semitones = r.f64()?;
    let has_switch = r.u8()? != 0;
    let switch = r.u32()?;
    let native_tuning = r.u8()? != 0;
    Ok(MpeProfile {
        route,
        pitch_bend,
        pressure,
        timbre,
        hears_rpn,
        per_note,
        bend_range_semitones,
        mpe_switch: has_switch.then_some(ParamId(switch)),
        native_tuning,
    })
}

fn put_buses(w: &mut Writer, buses: &[BusInfo]) {
    w.len(buses.len());
    for bus in buses {
        w.str(&bus.name)
            .len(bus.layout.channel_count())
            .u8(u8::from(bus.kind == BusKind::Main))
            .u8(u8::from(bus.active_by_default));
    }
}

fn get_buses(r: &mut Reader<'_>) -> Result<Vec<BusInfo>, WireError> {
    let n = r.len()?;
    let mut buses = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        let name = r.str()?;
        let channels = u16::try_from(r.u32()?).map_err(|_| WireError)?;
        let layout = ChannelLayout::from_channel_count(channels);
        let mut bus = if r.u8()? != 0 {
            BusInfo::main(name, layout)
        } else {
            BusInfo::aux(name, layout)
        };
        bus.active_by_default = r.u8()? != 0;
        buses.push(bus);
    }
    Ok(buses)
}

fn put_range(w: &mut Writer, range: &ParamRange) {
    match *range {
        ParamRange::Skewed {
            min,
            max,
            skew,
            symmetric,
            interval,
        } => {
            w.u8(1)
                .f64(min)
                .f64(max)
                .f64(skew)
                .u8(u8::from(symmetric))
                .f64(interval);
        }
        ParamRange::Stepped { min, max } => {
            w.u8(2)
                .u32(u32::from_ne_bytes(min.to_ne_bytes()))
                .u32(u32::from_ne_bytes(max.to_ne_bytes()));
        }
        ParamRange::Logarithmic { min, max } => {
            w.u8(3).f64(min).f64(max);
        }
        ParamRange::Linear { min, max } => {
            w.u8(0).f64(min).f64(max);
        }
        _ => {
            w.u8(0).f64(0.0).f64(1.0);
        }
    }
}

fn get_range(r: &mut Reader<'_>) -> Result<ParamRange, WireError> {
    Ok(match r.u8()? {
        0 => ParamRange::Linear {
            min: r.f64()?,
            max: r.f64()?,
        },
        1 => ParamRange::Skewed {
            min: r.f64()?,
            max: r.f64()?,
            skew: r.f64()?,
            symmetric: r.u8()? != 0,
            interval: r.f64()?,
        },
        2 => ParamRange::Stepped {
            min: i32::from_ne_bytes(r.u32()?.to_ne_bytes()),
            max: i32::from_ne_bytes(r.u32()?.to_ne_bytes()),
        },
        3 => ParamRange::Logarithmic {
            min: r.f64()?,
            max: r.f64()?,
        },
        _ => return Err(WireError),
    })
}

/// The flags whose bits are set in `bits` (unknown bits are dropped).
fn flags_from(bits: u32) -> ParamFlags {
    [
        ParamFlags::AUTOMATABLE,
        ParamFlags::READ_ONLY,
        ParamFlags::BYPASS,
        ParamFlags::HIDDEN,
        ParamFlags::LIST,
        ParamFlags::MODULATABLE,
        ParamFlags::PROGRAM_CHANGE,
    ]
    .into_iter()
    .filter(|f| bits & f.bits() == f.bits())
    .fold(ParamFlags::NONE, |all, f| all | f)
}

fn put_params(w: &mut Writer, params: &[ParamInfo]) {
    w.len(params.len());
    for p in params {
        w.u32(p.id.0)
            .str(&p.name)
            .str(&p.short_name)
            .str(&p.unit)
            .str(&p.group);
        put_range(w, &p.range);
        w.f64(p.default_normalized).u32(p.flags.bits());
    }
}

fn get_params(r: &mut Reader<'_>) -> Result<Vec<ParamInfo>, WireError> {
    let n = r.len()?;
    let mut params = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        let id = ParamId(r.u32()?);
        let name = r.str()?;
        let short_name = r.str()?;
        let unit = r.str()?;
        let group = r.str()?;
        let range = get_range(r)?;
        let mut info = ParamInfo::new(id, name, range, 0.0);
        info.short_name = short_name;
        info.unit = unit;
        info.group = group;
        info.default_normalized = r.f64()?;
        info.flags = flags_from(r.u32()?);
        params.push(info);
    }
    Ok(params)
}

fn put_event(w: &mut Writer, e: &HostEvent) {
    match *e {
        HostEvent::LatencyChanged => {
            w.u8(0);
        }
        HostEvent::GestureBegin(id) => {
            w.u8(1).u32(id.0);
        }
        HostEvent::ParamChanged(id, v) => {
            w.u8(2).u32(id.0).f64(v);
        }
        HostEvent::GestureEnd(id) => {
            w.u8(3).u32(id.0);
        }
        HostEvent::RestartRequested => {
            w.u8(4);
        }
        HostEvent::StateDirty => {
            w.u8(5);
        }
        HostEvent::ResizeRequested { width, height } => {
            w.u8(6).u32(width).u32(height);
        }
        HostEvent::Crashed { restartable } => {
            w.u8(7).u8(u8::from(restartable));
        }
        HostEvent::ProgramsChanged => {
            w.u8(8);
        }
        HostEvent::ParamsChanged => {
            w.u8(9);
        }
        HostEvent::ParamValuesChanged => {
            w.u8(10);
        }
    }
}

fn get_event(r: &mut Reader<'_>) -> Result<HostEvent, WireError> {
    Ok(match r.u8()? {
        0 => HostEvent::LatencyChanged,
        1 => HostEvent::GestureBegin(ParamId(r.u32()?)),
        2 => HostEvent::ParamChanged(ParamId(r.u32()?), r.f64()?),
        3 => HostEvent::GestureEnd(ParamId(r.u32()?)),
        4 => HostEvent::RestartRequested,
        5 => HostEvent::StateDirty,
        6 => HostEvent::ResizeRequested {
            width: r.u32()?,
            height: r.u32()?,
        },
        7 => HostEvent::Crashed {
            restartable: r.u8()? != 0,
        },
        8 => HostEvent::ProgramsChanged,
        9 => HostEvent::ParamsChanged,
        10 => HostEvent::ParamValuesChanged,
        _ => return Err(WireError),
    })
}

impl Reply {
    /// Encodes the message.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Self::Ok => {
                w.u8(0);
            }
            Self::Err(error) => {
                let (kind, text) = error_parts(error);
                w.u8(1).u8(kind).str(text);
            }
            Self::Opened(opened) => {
                let d = &opened.descriptor;
                w.u8(2)
                    .u8(format_code(d.format))
                    .str(&d.id)
                    .str(&d.name)
                    .str(&d.vendor)
                    .str(&d.version)
                    .u8(category_code(d.category))
                    .len(d.sub_categories.len());
                for s in &d.sub_categories {
                    w.str(s);
                }
                w.str(&d.path.to_string_lossy());
                put_buses(&mut w, &d.layout.inputs);
                put_buses(&mut w, &d.layout.outputs);
                w.u8(u8::from(d.has_editor)).str(&d.sdk_version);
                put_params(&mut w, &opened.params);
                w.u32(opened.latency);
                put_mpe(&mut w, &opened.mpe);
                put_buses(&mut w, &opened.outputs);
            }
            Self::State(data) => {
                w.u8(3).bytes(data);
            }
            Self::Events(events, latency, wake) => {
                w.u8(4).len(events.len());
                for e in events {
                    put_event(&mut w, e);
                }
                w.u32(*latency).u8(u8::from(*wake));
            }
            Self::Text(text) => {
                w.u8(5).str(text);
            }
            Self::Editor(info) => {
                w.u8(6)
                    .u32(info.size.0)
                    .u32(info.size.1)
                    .u32(info.native_size.0)
                    .u32(info.native_size.1)
                    .u8(u8::from(info.can_resize));
            }
            Self::Programs(names, current) => {
                w.u8(7).len(names.len());
                for name in names {
                    w.str(name);
                }
                w.u32(current.map_or(u32::MAX, |c| c.min(u32::MAX - 1)));
            }
            Self::Params(params) => {
                w.u8(8);
                put_params(&mut w, params);
            }
            Self::Handled(handled) => {
                w.u8(9).u8(u8::from(*handled));
            }
            Self::Key(answer) => {
                w.u8(10).u8(match answer {
                    KeyAnswer::Consumed => 0,
                    KeyAnswer::NotConsumed => 1,
                    KeyAnswer::Unsupported => 2,
                });
            }
            Self::Progress(step, at_us) => {
                w.u8(11).str(step).u64(*at_us);
            }
            Self::Taken => {
                w.u8(12);
            }
            Self::EditorSteps(s) => {
                w.u8(13)
                    .u64(s.create_us)
                    .u64(s.attach_us)
                    .u64(s.first_size_us)
                    .u8(s.failed.unwrap_or(u8::MAX));
            }
            Self::Value(value) => {
                w.u8(14)
                    .u8(u8::from(value.is_some()))
                    .f64(value.unwrap_or(0.0));
            }
            Self::Ara(reply) => {
                w.u8(15);
                reply.put(&mut w);
            }
            Self::AraErr(error) => {
                w.u8(16);
                error.put(&mut w);
            }
        }
        w.0
    }

    /// Decodes a message.
    pub fn decode(data: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(data);
        let message = match r.u8()? {
            0 => Self::Ok,
            1 => {
                let kind = r.u8()?;
                Self::Err(error_from(kind, r.str()?))
            }
            2 => {
                let format = format_from(r.u8()?);
                let id = r.str()?;
                let name = r.str()?;
                let vendor = r.str()?;
                let version = r.str()?;
                let category = category_from(r.u8()?);
                let n = r.len()?;
                let mut sub_categories = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    sub_categories.push(r.str()?);
                }
                let path = PathBuf::from(r.str()?);
                let inputs = get_buses(&mut r)?;
                let outputs = get_buses(&mut r)?;
                let has_editor = r.u8()? != 0;
                let sdk_version = r.str()?;
                let params = get_params(&mut r)?;
                let latency = r.u32()?;
                let mpe = get_mpe(&mut r)?;
                let declared = get_buses(&mut r)?;
                Self::Opened(Box::new(Opened {
                    descriptor: PluginDescriptor {
                        format,
                        id,
                        name,
                        vendor,
                        version,
                        category,
                        sub_categories,
                        path,
                        layout: BusLayout { inputs, outputs },
                        has_editor,
                        sdk_version,
                    },
                    params,
                    latency,
                    mpe,
                    outputs: declared,
                }))
            }
            3 => Self::State(r.bytes()?),
            4 => {
                let n = r.len()?;
                let mut events = Vec::with_capacity(n.min(4096));
                for _ in 0..n {
                    events.push(get_event(&mut r)?);
                }
                let latency = r.u32()?;
                Self::Events(events, latency, r.u8()? != 0)
            }
            5 => Self::Text(r.str()?),
            6 => Self::Editor(EditorInfo {
                size: (r.u32()?, r.u32()?),
                native_size: (r.u32()?, r.u32()?),
                can_resize: r.u8()? != 0,
            }),
            7 => {
                let n = r.len()?;
                let mut names = Vec::with_capacity(n.min(4096));
                for _ in 0..n {
                    names.push(r.str()?);
                }
                let current = r.u32()?;
                Self::Programs(names, (current != u32::MAX).then_some(current))
            }
            8 => Self::Params(get_params(&mut r)?),
            9 => Self::Handled(r.u8()? != 0),
            10 => Self::Key(match r.u8()? {
                0 => KeyAnswer::Consumed,
                1 => KeyAnswer::NotConsumed,
                2 => KeyAnswer::Unsupported,
                _ => return Err(WireError),
            }),
            11 => Self::Progress(r.str()?, r.u64()?),
            12 => Self::Taken,
            13 => Self::EditorSteps(EditorSteps {
                create_us: r.u64()?,
                attach_us: r.u64()?,
                first_size_us: r.u64()?,
                failed: Some(r.u8()?).filter(|&f| f != u8::MAX),
            }),
            14 => {
                let some = r.u8()? != 0;
                let value = r.f64()?;
                Self::Value(some.then_some(value))
            }
            15 => Self::Ara(AraReply::get(&mut r)?),
            16 => Self::AraErr(AraWireError::get(&mut r)?),
            _ => return Err(WireError),
        };
        r.finish()?;
        Ok(message)
    }
}

/// Why `payload` cannot go through the pipe (it is larger than [`MAX_FRAME`]); `None` when it can.
/// Both sides ask before they write and answer with this error instead: the other side's reader
/// would give up on such a frame, and with it on the whole sandbox.
pub(crate) fn too_large(payload: &[u8]) -> Option<PluginError> {
    (payload.len() > MAX_FRAME).then(|| {
        PluginError::InvalidState(format!(
            "{} MiB of plug-in data at once, a sandboxed plug-in can exchange {} MiB",
            payload.len().div_ceil(1 << 20),
            MAX_FRAME >> 20
        ))
    })
}

/// Writes one length-prefixed frame. A payload over [`MAX_FRAME`] is an error with nothing
/// written: the reader would refuse it.
pub fn write_frame(out: &mut impl std::io::Write, payload: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|_| payload.len() <= MAX_FRAME)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(payload)?;
    out.flush()
}

/// Largest accepted frame (states of large sample-based plugins fit).
pub const MAX_FRAME: usize = 256 << 20;

/// Reads one length-prefixed frame; `Ok(None)` at a clean end of stream.
pub fn read_frame(input: &mut impl std::io::Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = usize::try_from(u32::from_le_bytes(len)).unwrap_or(usize::MAX);
    if len > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut payload = vec![0u8; len];
    input.read_exact(&mut payload)?;
    Ok(Some(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events() -> Vec<Event> {
        let bodies = [
            EventBody::NoteOn {
                channel: 1,
                key: 60,
                velocity: 0.75,
                note_id: -1,
                tuning: -0.5,
            },
            EventBody::NoteOff {
                channel: 1,
                key: 60,
                velocity: 0.25,
                note_id: 7,
            },
            EventBody::NoteChoke {
                channel: 2,
                key: 61,
                note_id: 8,
            },
            EventBody::NoteExpression {
                channel: 3,
                key: 62,
                note_id: 9,
                kind: NoteExpression::Brightness,
                value: 0.125,
            },
            EventBody::PolyPressure {
                channel: 4,
                key: 63,
                value: u32::MAX,
            },
            EventBody::ControlChange {
                channel: 5,
                controller: 74,
                value: 1 << 31,
            },
            EventBody::ChannelPressure {
                channel: 6,
                value: 12,
            },
            EventBody::PitchBend {
                channel: 7,
                value: 0x8000_0000,
            },
            EventBody::ProgramChange {
                channel: 8,
                program: 3,
                bank: Some((1, 2)),
            },
            EventBody::ProgramChange {
                channel: 8,
                program: 4,
                bank: None,
            },
            EventBody::Midi1 {
                bytes: [0x90, 60, 100],
                len: 3,
            },
            EventBody::Ump {
                words: [1, 2, 3, 4],
                len: 4,
            },
            EventBody::SysEx { start: 5, len: 6 },
            EventBody::Param {
                id: ParamId(1012),
                value: 1.0 / 3.0,
            },
        ];
        bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| Event {
                frame: u32::try_from(i).unwrap(),
                port: u16::try_from(i % 3).unwrap(),
                body,
            })
            .collect()
    }

    /// A frame the other side would refuse is refused before a byte is written: the pipe stays
    /// usable for the next one.
    #[test]
    fn a_frame_over_the_limit_is_not_written() {
        let payload = vec![0u8; MAX_FRAME + 1];
        let mut out = Vec::new();
        assert!(write_frame(&mut out, &payload).is_err());
        assert!(out.is_empty(), "{} bytes written", out.len());
        assert!(matches!(
            too_large(&payload),
            Some(PluginError::InvalidState(_))
        ));
        assert!(too_large(&payload[1..]).is_none());
        write_frame(&mut out, b"next").unwrap();
        assert_eq!(
            read_frame(&mut out.as_slice()).unwrap().as_deref(),
            Some(&b"next"[..])
        );
    }

    #[test]
    fn events_round_trip_losslessly() {
        assert_eq!(size_of::<WireEvent>(), 40);
        for event in events() {
            let wire = WireEvent::encode(&event).unwrap();
            assert_eq!(wire.decode(), Some(event));
        }
        assert_eq!(WireEvent::default().decode(), None);
    }

    #[test]
    fn transport_round_trips() {
        let t = TransportInfo {
            sample_rate: 44_100.0,
            playing: true,
            looping: true,
            position: SampleTime(-5),
            position_beats: 1.5,
            bar_start_beats: 1.0,
            bar_index: 3,
            tempo_bpm: 97.5,
            time_signature: TimeSignature {
                numerator: 7,
                denominator: 8,
            },
            loop_start_beats: 2.0,
            loop_end_beats: 10.0,
            continuous_frames: 123_456,
            host_time_ns: 987_654_321,
            deadline_ns: 987_754_321,
            ..TransportInfo::default()
        };
        assert_eq!(WireTransport::encode(&t).decode(), t);
    }

    #[test]
    fn requests_round_trip() {
        let requests = [
            Request::Open {
                version: PROTOCOL_VERSION,
                format: PluginFormatKind::Clap,
                path: PathBuf::from(r"C:\x\y.clap"),
                id: "com.example.ü".to_owned(),
                sample_rate: 96_000.0,
                max_block_frames: 2048,
                all_output_buses: true,
            },
            Request::Attach {
                mapping: 0x1234,
                request: 0x88,
                done: 0x99,
                layout: super::super::shm::Layout::new(512, 2, 256, 17).with_aux(2, 4),
            },
            Request::Prepare {
                sample_rate: 48_000.0,
                max_block_frames: 64,
                mode: ProcessMode::Offline,
            },
            Request::Release,
            Request::SaveState,
            Request::LoadState(vec![0, 1, 2, 255]),
            Request::SetParam(ParamId(3), 0.5),
            Request::FormatParam(ParamId(4), 0.25),
            Request::Idle,
            Request::Shutdown,
            Request::EditorOpen {
                parent: 0x0001_0203_0405,
                scale: 1.5,
            },
            Request::EditorSetSize(800, 600),
            Request::EditorSetScale(2.0),
            Request::EditorSetFocus(true),
            Request::EditorSetFocus(false),
            Request::EditorWheel(-1.5),
            Request::EditorKey(OfferedKey::default()),
            Request::ParseParam(ParamId(7), "+6.0 dB".to_owned()),
            Request::HostEditsInFlight,
            Request::EditorKey(OfferedKey {
                character: Some('\u{e9}'),
                key: Some(EditorKey::F12),
                modifiers: KeyModifiers {
                    shift: true,
                    alt: false,
                    command: true,
                    control: false,
                },
            }),
            Request::EditorClose,
            Request::Programs,
            Request::SetProgram(7),
            Request::LoadStateChecked(vec![9, 8]),
            Request::LoadPresetFile(PathBuf::from("C:/presets/Init.vstpreset")),
            Request::Params,
        ];
        for request in requests {
            assert_eq!(Request::decode(&request.encode()).unwrap(), request);
        }
        assert_eq!(Request::decode(&[]), Err(WireError));
        assert_eq!(Request::decode(&[9, 0]), Err(WireError), "trailing bytes");
        assert_eq!(Request::decode(&[6, 255, 255, 255, 255]), Err(WireError));
    }

    #[test]
    fn replies_round_trip() {
        let mut gain = ParamInfo::new(
            ParamId(0),
            "Gain",
            ParamRange::Skewed {
                min: 0.0,
                max: 2.0,
                skew: 0.5,
                symmetric: false,
                interval: 0.0,
            },
            1.0,
        );
        gain.unit = "x".to_owned();
        gain.flags = ParamFlags::AUTOMATABLE;
        let steps = ParamInfo::new(
            ParamId(9),
            "Mode",
            ParamRange::Stepped { min: -2, max: 5 },
            0.0,
        );
        let opened = Opened {
            descriptor: PluginDescriptor {
                format: PluginFormatKind::Vst3,
                id: "ABCDEF".to_owned(),
                name: "Gain".to_owned(),
                vendor: "HyperION".to_owned(),
                version: "1.0".to_owned(),
                category: PluginCategory::Effect,
                sub_categories: vec!["Fx".to_owned(), "Dynamics".to_owned()],
                path: PathBuf::from("g.vst3"),
                layout: BusLayout::stereo_effect_with_sidechain(),
                has_editor: true,
                sdk_version: "VST 3.8".to_owned(),
            },
            params: vec![gain, steps],
            latency: 64,
            mpe: crate::mpe::MpeProfile::vst3(&[], |channel, controller| {
                (controller == 129 && channel > 0).then_some(u32::from(channel))
            }),
            outputs: vec![
                BusInfo::main("Output", ChannelLayout::Stereo),
                BusInfo {
                    active_by_default: false,
                    ..BusInfo::aux("Aux 2", ChannelLayout::Mono)
                },
            ],
        };
        let replies = [
            Reply::Ok,
            Reply::Err(PluginError::Rejected("nope".to_owned())),
            Reply::Err(PluginError::Crashed(
                "access violation in IComponent::initialize".to_owned(),
            )),
            Reply::Err(PluginError::NotFound("no class".to_owned())),
            Reply::Err(PluginError::LoadFailed("no module".to_owned())),
            Reply::Err(PluginError::InvalidState("short".to_owned())),
            Reply::Err(PluginError::Unsupported),
            Reply::Err(PluginError::TimedOut("slow".to_owned())),
            Reply::Opened(Box::new(opened)),
            Reply::State(vec![9; 1000]),
            Reply::Events(
                vec![
                    HostEvent::LatencyChanged,
                    HostEvent::GestureBegin(ParamId(1)),
                    HostEvent::ParamChanged(ParamId(1), 0.5),
                    HostEvent::GestureEnd(ParamId(1)),
                    HostEvent::ParamValuesChanged,
                    HostEvent::RestartRequested,
                    HostEvent::StateDirty,
                    HostEvent::ResizeRequested {
                        width: 640,
                        height: 480,
                    },
                    HostEvent::Crashed { restartable: true },
                    HostEvent::ProgramsChanged,
                    HostEvent::ParamsChanged,
                ],
                128,
                true,
            ),
            Reply::Events(Vec::new(), 0, false),
            Reply::Params(vec![ParamInfo::new(
                ParamId(9),
                "Cutoff",
                ParamRange::Stepped { min: 0, max: 4 },
                0.25,
            )]),
            Reply::Params(Vec::new()),
            Reply::Handled(true),
            Reply::Handled(false),
            Reply::Key(KeyAnswer::Consumed),
            Reply::Key(KeyAnswer::NotConsumed),
            Reply::Key(KeyAnswer::Unsupported),
            Reply::Text("-6.0 dB".to_owned()),
            Reply::Editor(EditorInfo {
                size: (400, 300),
                native_size: (600, 450),
                can_resize: true,
            }),
            Reply::Programs(vec!["Init".to_owned(), "Wärm".to_owned()], Some(1)),
            Reply::Programs(Vec::new(), None),
            Reply::Progress("module LoadLibrary".to_owned(), 1_234_567),
            Reply::Taken,
            Reply::EditorSteps(EditorSteps {
                create_us: 1,
                attach_us: 2_000,
                first_size_us: 30,
                failed: None,
            }),
            Reply::EditorSteps(EditorSteps {
                create_us: 0,
                attach_us: 0,
                first_size_us: 0,
                failed: Some(1),
            }),
            Reply::Value(Some(0.625)),
            Reply::Value(None),
        ];
        for reply in replies {
            assert_eq!(Reply::decode(&reply.encode()).unwrap(), reply);
        }
    }

    #[test]
    fn ara_messages_round_trip() {
        use crate::ara::{
            AraAudioModification, AraAudioSourceInfo, AraBarSignature, AraChord, AraColor,
            AraContent, AraContentGrade, AraContentRange, AraContentRead, AraContentTarget,
            AraContentType, AraKeySignature, AraMusicalContext, AraNote, AraObjectId,
            AraPlaybackRegion, AraRegionSequence, AraRenderer, AraTempoEntry,
        };
        let color = Some(AraColor {
            r: 0.25,
            g: 0.5,
            b: 1.0,
        });
        let requests = vec![
            Request::Ara(AraRequest::CreateDocument {
                format: PluginFormatKind::Vst3,
                path: PathBuf::from("C:/plugins/x.vst3"),
                id: "ABCD".to_owned(),
                name: "Song".to_owned(),
            }),
            Request::Ara(AraRequest::BeginEditing),
            Request::Ara(AraRequest::EndEditing),
            Request::Ara(AraRequest::NotifyModelUpdates),
            Request::Ara(AraRequest::CreateMusicalContext(AraMusicalContext {
                name: "Song".to_owned(),
                order_index: -3,
                color,
            })),
            Request::Ara(AraRequest::CreateRegionSequence(AraRegionSequence {
                name: "Vocals".to_owned(),
                order_index: 2,
                musical_context: AraObjectId(5),
                color: None,
            })),
            Request::Ara(AraRequest::CreateAudioSource {
                info: AraAudioSourceInfo {
                    name: Some("take".to_owned()),
                    persistent_id: "src-1".to_owned(),
                    sample_count: 48_000,
                    sample_rate: 48_000.0,
                    channel_count: 2,
                    merits_64_bit_samples: true,
                },
                samples: AraSamples::Interleaved {
                    channels: 2,
                    data: vec![0.5, -0.5, 0.25, 1.0],
                },
            }),
            Request::Ara(AraRequest::CreateAudioSource {
                info: AraAudioSourceInfo {
                    name: None,
                    persistent_id: "src-2".to_owned(),
                    sample_count: 10,
                    sample_rate: 44_100.0,
                    channel_count: 1,
                    merits_64_bit_samples: false,
                },
                samples: AraSamples::Silence { channels: 1 },
            }),
            Request::Ara(AraRequest::CreateAudioSource {
                info: AraAudioSourceInfo {
                    name: None,
                    persistent_id: "src-3".to_owned(),
                    sample_count: 1 << 30,
                    sample_rate: 48_000.0,
                    channel_count: 2,
                    merits_64_bit_samples: false,
                },
                samples: AraSamples::Streamed {
                    channels: 2,
                    stream: 5,
                },
            }),
            Request::Ara(AraRequest::AttachSampleBridge {
                requests: 100,
                replies: 104,
                timeout_ms: 2500,
            }),
            Request::Ara(AraRequest::SetSampleTimeout(300)),
            Request::Ara(AraRequest::Rename("Song".to_owned())),
            Request::Ara(AraRequest::TakeContentChanges),
            Request::Ara(AraRequest::TakeAnalysisProgress),
            Request::Ara(AraRequest::EnableSamplesAccess {
                source: 3,
                enable: true,
            }),
            Request::Ara(AraRequest::CreateAudioModification {
                source: 3,
                modification: AraAudioModification {
                    name: None,
                    persistent_id: "mod-1".to_owned(),
                },
            }),
            Request::Ara(AraRequest::CreatePlaybackRegion {
                modification: 4,
                region: AraPlaybackRegion {
                    transformation_flags: 3,
                    start_in_modification: 0.5,
                    duration_in_modification: 1.0,
                    start_in_playback: 2.0,
                    duration_in_playback: 1.5,
                    region_sequence: AraObjectId(2),
                    name: Some("clip".to_owned()),
                    color,
                },
            }),
            Request::Ara(AraRequest::UpdatePlaybackRegion {
                id: 8,
                region: AraPlaybackRegion {
                    transformation_flags: 1,
                    start_in_modification: 0.25,
                    duration_in_modification: 2.0,
                    start_in_playback: 3.0,
                    duration_in_playback: 2.0,
                    region_sequence: AraObjectId(2),
                    name: None,
                    color,
                },
            }),
            Request::Ara(AraRequest::UpdateRegionSequence {
                id: 2,
                sequence: AraRegionSequence {
                    name: "Lead".to_owned(),
                    order_index: 4,
                    musical_context: AraObjectId(5),
                    color: None,
                },
            }),
            Request::Ara(AraRequest::CloneAudioModification {
                from: 4,
                modification: AraAudioModification {
                    name: Some("Take 2".to_owned()),
                    persistent_id: "mod-2".to_owned(),
                },
            }),
            Request::Ara(AraRequest::DeactivateForUndo {
                id: 4,
                deactivate: true,
            }),
            Request::Ara(AraRequest::RequestAnalysis {
                source: 3,
                types: vec![AraContentType::Notes, AraContentType::TempoEntries],
            }),
            Request::Ara(AraRequest::AnalysisIncomplete {
                source: 3,
                content_type: AraContentType::Notes,
            }),
            Request::Ara(AraRequest::SetTimeline {
                context: 1,
                tempo: vec![
                    AraTempoEntry {
                        time_position: 0.0,
                        quarter_position: 0.0,
                    },
                    AraTempoEntry {
                        time_position: 2.0,
                        quarter_position: 4.0,
                    },
                ],
                bars: vec![AraBarSignature {
                    numerator: 3,
                    denominator: 8,
                    position: 0.0,
                }],
            }),
            Request::Ara(AraRequest::DestroyObject(9)),
            Request::Ara(AraRequest::AddToRenderer(AraRenderer::Playback, 6)),
            Request::Ara(AraRequest::RemoveFromRenderer(AraRenderer::Editor, 6)),
            Request::Ara(AraRequest::BindingRenders),
            Request::Ara(AraRequest::NotifySelection {
                regions: vec![6],
                sequences: vec![2, 7],
                time_range: Some((1.0, 2.0)),
            }),
            Request::Ara(AraRequest::NotifySelection {
                regions: Vec::new(),
                sequences: Vec::new(),
                time_range: None,
            }),
            Request::Ara(AraRequest::NotifyHiddenSequences(vec![2])),
            Request::Ara(AraRequest::Unbind),
            Request::Ara(AraRequest::Store { filter: None }),
            Request::Ara(AraRequest::Store {
                filter: Some(crate::ara::AraStoreFilter {
                    document_data: true,
                    audio_sources: vec![AraObjectId(3)],
                    audio_modifications: vec![AraObjectId(4), AraObjectId(9)],
                }),
            }),
            Request::Ara(AraRequest::Restore {
                archive: crate::ara::AraArchiveBytes {
                    factory_id: "org.x".to_owned(),
                    archive_id: "org.x.archive.2".to_owned(),
                    archive_version: 1,
                    data: vec![0, 1, 2],
                },
                filter: None,
            }),
            Request::Ara(AraRequest::Restore {
                archive: crate::ara::AraArchiveBytes {
                    factory_id: "org.x".to_owned(),
                    archive_id: String::new(),
                    archive_version: 1,
                    data: Vec::new(),
                },
                filter: Some(crate::ara::AraRestoreFilter {
                    document_data: false,
                    audio_sources: vec![crate::ara::AraIdMap {
                        archive_id: "a".to_owned(),
                        current_id: "b".to_owned(),
                    }],
                    audio_modifications: Vec::new(),
                }),
            }),
            Request::Ara(AraRequest::DestroyDocument),
            Request::Ara(AraRequest::ContentAvailable {
                target: AraContentTarget::AudioSource(AraObjectId(3)),
                content_type: AraContentType::Notes,
            }),
            Request::Ara(AraRequest::ContentGrade {
                target: AraContentTarget::AudioModification(AraObjectId(4)),
                content_type: AraContentType::KeySignatures,
            }),
            Request::Ara(AraRequest::ReadContent {
                target: AraContentTarget::PlaybackRegion(AraObjectId(5)),
                content_type: AraContentType::SheetChords,
                range: Some(AraContentRange {
                    start: 1.5,
                    duration: 2.0,
                }),
            }),
            Request::Ara(AraRequest::ReadContent {
                target: AraContentTarget::AudioSource(AraObjectId(3)),
                content_type: AraContentType::TempoEntries,
                range: None,
            }),
            Request::AraOpen {
                version: PROTOCOL_VERSION,
                format: PluginFormatKind::Clap,
                path: PathBuf::from("C:/plugins/x.clap"),
                id: "com.example.x".to_owned(),
                sample_rate: 48_000.0,
                max_block_frames: 64,
                all_output_buses: false,
                roles: 5,
            },
        ];
        for request in requests {
            assert_eq!(Request::decode(&request.encode()).unwrap(), request);
        }
        let errors = [
            AraWireError::Factory("no record".to_owned()),
            AraWireError::Generation,
            AraWireError::MissingEntry("bind".to_owned()),
            AraWireError::BadController("x".to_owned()),
            AraWireError::Crashed("fault".to_owned()),
            AraWireError::Failed("create".to_owned()),
            AraWireError::NotEditing,
            AraWireError::UnknownObject(999),
            AraWireError::InUse(4),
            AraWireError::BadValue("unknown ARA role".to_owned()),
            AraWireError::NoDocument,
            AraWireError::NoFactory,
            AraWireError::Plugin("gone".to_owned()),
            AraWireError::ForeignArchive("org.other".to_owned()),
            AraWireError::ForeignFactory("org.f".to_owned()),
            AraWireError::ArchiveVersion(7),
            AraWireError::ContentUnavailable(AraContentType::BarSignatures),
        ];
        let mut replies: Vec<Reply> = errors.iter().cloned().map(Reply::AraErr).collect();
        replies.extend([
            Reply::Ara(AraReply::Done),
            Reply::Ara(AraReply::Object(12)),
            Reply::Ara(AraReply::Flag(true)),
            Reply::Ara(AraReply::Archive(
                "f".to_owned(),
                "id".to_owned(),
                vec![1, 2, 3],
            )),
        ]);
        for reply in replies {
            assert_eq!(Reply::decode(&reply.encode()).unwrap(), reply);
        }
        let intervals = [0xFF, 0, 1, 0, 3, 0, 0, 5, 0, 0, 0, 7];
        let contents = [
            AraContent::Notes(vec![
                AraNote {
                    frequency: Some(440.0),
                    pitch_number: Some(69),
                    volume: 0.5,
                    start_position: 1.0,
                    attack_duration: 0.01,
                    note_duration: 0.5,
                    signal_duration: 0.6,
                },
                AraNote {
                    frequency: None,
                    pitch_number: None,
                    volume: 1.0,
                    start_position: 2.0,
                    attack_duration: 0.0,
                    note_duration: 0.1,
                    signal_duration: 0.2,
                },
            ]),
            AraContent::TempoEntries(vec![AraTempoEntry {
                time_position: 2.0,
                quarter_position: 4.0,
            }]),
            AraContent::BarSignatures(vec![AraBarSignature {
                numerator: 7,
                denominator: 8,
                position: 8.0,
            }]),
            AraContent::KeySignatures(vec![AraKeySignature {
                root: -2,
                intervals,
                name: Some("B\u{266D} major".to_owned()),
                position: 0.0,
            }]),
            AraContent::Chords(vec![
                AraChord {
                    root: 0,
                    bass: 4,
                    intervals,
                    name: None,
                    position: 1.0,
                },
                AraChord {
                    root: 1,
                    bass: 1,
                    intervals: [0; 12],
                    name: Some("G".to_owned()),
                    position: 2.0,
                },
            ]),
            AraContent::Chords(Vec::new()),
            AraContent::Tuning(vec![crate::ara::AraTuning {
                concert_pitch: 432.0,
                root: 0,
                cents: [
                    0.0, 0.0, 0.0, 0.0, -50.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -50.0,
                ],
                name: Some("Rast".to_owned()),
            }]),
            AraContent::Tuning(Vec::new()),
        ];
        for content in contents {
            let reply = Reply::Ara(AraReply::Content(AraContentRead {
                grade: AraContentGrade::Adjusted,
                content,
            }));
            assert_eq!(Reply::decode(&reply.encode()).unwrap(), reply);
        }
        let changes = Reply::Ara(AraReply::ContentChanges(vec![
            crate::ara::AraContentChange {
                target: AraContentTarget::PlaybackRegion(crate::ara::AraObjectId(9)),
                range: Some(AraContentRange {
                    start: 1.5,
                    duration: 2.0,
                }),
                flags: crate::ara::AraContentUpdateFlags::from_raw(0b1_0110),
            },
            crate::ara::AraContentChange {
                target: AraContentTarget::AudioSource(crate::ara::AraObjectId(2)),
                range: None,
                flags: crate::ara::AraContentUpdateFlags::EVERYTHING_CHANGED,
            },
        ]));
        assert_eq!(Reply::decode(&changes.encode()).unwrap(), changes);
        let progress = Reply::Ara(AraReply::AnalysisProgress(vec![
            crate::ara::AraAnalysisProgress {
                audio_source: crate::ara::AraObjectId(2),
                state: crate::ara::AraAnalysisState::Updated,
                value: 0.25,
            },
        ]));
        assert_eq!(Reply::decode(&progress.encode()).unwrap(), progress);
        for full in [changes.encode(), progress.encode()] {
            for cut in 1..full.len() {
                assert!(Reply::decode(&full[..cut]).is_err(), "cut at {cut}");
            }
        }
        let grade = Reply::Ara(AraReply::Grade(AraContentGrade::Approved));
        assert_eq!(Reply::decode(&grade.encode()).unwrap(), grade);
        // A truncated or out-of-range content reply is an error, never a panic.
        let full = Reply::Ara(AraReply::Content(AraContentRead {
            grade: AraContentGrade::Detected,
            content: AraContent::TempoEntries(vec![AraTempoEntry {
                time_position: 0.0,
                quarter_position: 0.0,
            }]),
        }))
        .encode();
        for cut in 1..full.len() {
            assert!(Reply::decode(&full[..cut]).is_err(), "cut at {cut}");
        }
        // An unknown sub-message is an error, never a panic.
        assert_eq!(Request::decode(&[25, 200]), Err(WireError));
        assert_eq!(Reply::decode(&[16, 200]), Err(WireError));
    }

    #[test]
    fn frames_round_trip_and_end_cleanly() {
        let mut pipe = Vec::new();
        write_frame(&mut pipe, b"hello").unwrap();
        write_frame(&mut pipe, b"").unwrap();
        let mut input = pipe.as_slice();
        assert_eq!(read_frame(&mut input).unwrap().unwrap(), b"hello");
        assert_eq!(read_frame(&mut input).unwrap().unwrap(), b"");
        assert_eq!(read_frame(&mut input).unwrap(), None);
        let huge = u32::MAX.to_le_bytes();
        assert!(read_frame(&mut huge.as_slice()).is_err());
    }
}
