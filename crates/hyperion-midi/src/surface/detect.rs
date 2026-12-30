//! Foreign control-surface detection on ordinary MIDI inputs, and the external note log gate.
//!
//! Matches HyperION 1.x behaviour.
//!
//! With another DAW open, Pattern View could start by itself and never stop: a HUI host pings its surface
//! with `90 00 00` and the surface answers `90 00 7F` (note 0, velocity 127) about once a second.
//! Where the answer reaches an input the DAW plays from, the pair retriggered the selected lane
//! every second. A port is another DAW's control surface once it
//! * sends the Mackie SysEx header `F0 00 00 66` (HUI and Mackie Control), or
//! * answers two pings in a row: `90 00 7F` within 50 ms of `90 00 00`, the pairs 0.3-5 s apart,
//!   or
//! * (only the answers reach us) sends `90 00 7F` twice 20 ms-5 s apart with no release of
//!   note 0 between them; a real pad always sends its note-off before the next hit. That first
//!   answer did play, so the caller must release note 0 ([`Verdict::release_note_zero`]).
//!
//! From then on only its note-offs get through (nothing is left hanging). Until then `90 00 7F`
//! plays like any note, so a C-1 pad at full velocity still sounds; a surface sounds once at
//! most before it is recognised. Timing comes from the message timestamps (milliseconds, any
//! monotonic origin, at least 1 ms resolution).
//!
//! One [`ForeignSurfaceDetector`] per input port (the legacy app kept a map by port id under a
//! lock; here the port's callback owns its detector, so [`ForeignSurfaceDetector::classify`] is
//! lock- and allocation-free). Logging is the caller's: a newly recognised port is reported in
//! [`Verdict::newly_marked`], to be posted to a non-RT thread (see [`surface_log_line`]).

/// Why a port was taken for another DAW's control surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SurfaceReason {
    /// It sent Mackie/HUI SysEx (`F0 00 00 66`).
    MackieSysEx,
    /// It answered two HUI pings.
    AnswersPings,
    /// It repeated the HUI ping answer without releasing note 0.
    RepeatsAnswers,
}

impl SurfaceReason {
    /// The legacy log phrase.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::MackieSysEx => "sends Mackie/HUI SysEx",
            Self::AnswersPings => "answers HUI pings",
            Self::RepeatsAnswers => "repeats HUI ping answers",
        }
    }
}

/// The legacy log line for a newly recognised surface port (not RT-safe: formats a string).
#[must_use]
pub fn surface_log_line(port_id: &str, reason: SurfaceReason) -> String {
    format!(
        "[MIDI] Input {port_id} {} (another DAW's control surface): only its note-offs reach HyperION now",
        reason.text()
    )
}

/// The decision for one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Verdict {
    /// Drop the message: it is control-surface traffic.
    pub drop: bool,
    /// Before dropping, send a note-off for note 0 on channel 1 to the active target: the
    /// surface's first answer played and its note-off never comes.
    pub release_note_zero: bool,
    /// Set once, on the message that got the port recognised.
    pub newly_marked: Option<SurfaceReason>,
}

/// Per-port detector state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ForeignSurfaceDetector {
    last_ping_ms: f64,
    last_pair_ms: f64,
    last_answer_ms: f64,
    ping_pairs: u32,
    surface: bool,
}

impl Default for ForeignSurfaceDetector {
    fn default() -> Self {
        Self::new()
    }
}

/// Window after a ping in which `90 00 7F` counts as its answer.
pub const PING_ANSWER_WINDOW_MS: f64 = 50.0;
/// Shortest spacing of two ping/answer pairs that count as consecutive.
pub const PAIR_MIN_SPACING_MS: f64 = 300.0;
/// Longest spacing of two pairs (and of two answers) that count as consecutive.
pub const PAIR_MAX_SPACING_MS: f64 = 5000.0;
/// Shortest spacing of two unreleased answers that mark the port.
pub const ANSWER_MIN_SPACING_MS: f64 = 20.0;

fn is_note_off(bytes: &[u8]) -> bool {
    match *bytes {
        [s, _, v, ..] => s & 0xF0 == 0x80 || (s & 0xF0 == 0x90 && v == 0),
        _ => false,
    }
}

impl ForeignSurfaceDetector {
    /// A port nothing is known about.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_ping_ms: -1.0,
            last_pair_ms: -1.0,
            last_answer_ms: -1.0,
            ping_pairs: 0,
            surface: false,
        }
    }

    /// `true` once the port was recognised as another DAW's control surface.
    #[must_use]
    pub fn is_surface(&self) -> bool {
        self.surface
    }

    /// Classifies one message (complete MIDI bytes, SysEx with `F0`) received at `timestamp_ms`.
    /// RT-safe.
    pub fn classify(&mut self, bytes: &[u8], timestamp_ms: f64) -> Verdict {
        let mut verdict = Verdict::default();
        let now = timestamp_ms;
        if bytes.len() >= 5 && bytes[0] == 0xF0 && bytes[1..4] == [0x00, 0x00, 0x66] {
            self.mark(&mut verdict, SurfaceReason::MackieSysEx);
        }
        if is_note_off(bytes) {
            if bytes.len() == 3 && bytes[0] == 0x90 && bytes[1] == 0x00 {
                // A HUI ping, or the release of a real C-1: passes either way.
                self.last_ping_ms = now;
            }
            if bytes[0] & 0x0F == 0 && bytes[1] == 0 {
                // Note 0 released: the next 90 00 7F is a new hit.
                self.last_answer_ms = -1.0;
            }
            return verdict;
        }
        if self.surface {
            verdict.drop = true;
            return verdict;
        }
        if bytes == [0x90, 0x00, 0x7F] {
            if self.last_ping_ms >= 0.0 && now - self.last_ping_ms <= PING_ANSWER_WINDOW_MS {
                let since_pair = now - self.last_pair_ms;
                self.ping_pairs = if self.last_pair_ms >= 0.0
                    && (PAIR_MIN_SPACING_MS..=PAIR_MAX_SPACING_MS).contains(&since_pair)
                {
                    self.ping_pairs + 1
                } else {
                    1
                };
                self.last_pair_ms = now;
                self.last_ping_ms = -1.0;
                if self.ping_pairs >= 2 {
                    self.mark(&mut verdict, SurfaceReason::AnswersPings);
                    verdict.drop = true;
                    return verdict;
                }
            }
            let since_answer = now - self.last_answer_ms;
            if self.last_answer_ms >= 0.0
                && (ANSWER_MIN_SPACING_MS..=PAIR_MAX_SPACING_MS).contains(&since_answer)
            {
                self.mark(&mut verdict, SurfaceReason::RepeatsAnswers);
                verdict.release_note_zero = true;
                verdict.drop = true;
                return verdict;
            }
            self.last_answer_ms = now;
        }
        verdict
    }

    fn mark(&mut self, verdict: &mut Verdict, reason: SurfaceReason) {
        if !self.surface {
            self.surface = true;
            verdict.newly_marked = Some(reason);
        }
    }
}

/// Minimum spacing of two external note log lines from one input.
pub const NOTE_LOG_INTERVAL_MS: u32 = 30_000;

/// "Every enabled input plays the selected lane/pads, also while stopped": the app names the
/// input that does it, at most one line per input every 30 s. One gate per input; RT-safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NoteLogGate {
    last_ms: u32,
}

impl NoteLogGate {
    /// A gate that lets the first note through.
    #[must_use]
    pub const fn new() -> Self {
        Self { last_ms: 0 }
    }

    /// `true` when a note-on at `now_ms` (wrapping millisecond counter) should be logged.
    pub fn should_log(&mut self, now_ms: u32) -> bool {
        if self.last_ms != 0 && now_ms.wrapping_sub(self.last_ms) < NOTE_LOG_INTERVAL_MS {
            return false;
        }
        self.last_ms = now_ms;
        true
    }
}

/// The legacy external note log line (not RT-safe: formats a string).
#[must_use]
pub fn external_note_line(
    port_name: &str,
    channel: u8,
    note: u8,
    velocity: u8,
    transport_playing: bool,
) -> String {
    format!(
        "[MIDI] Note-on from \"{port_name}\": ch {channel} note {note} vel {velocity}{}",
        if transport_playing {
            ""
        } else {
            " (transport stopped)"
        }
    )
}
