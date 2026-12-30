//! Mackie HUI: input decoding and feedback encoding (all on channel 1 when sending).
//!
//! Input (controllers; channel ignored):
//! * faders: CC `0x00-07` high 7 bits (remembered), then CC `0x20-27` low 7 bits completes the
//!   14-bit position;
//! * V-Pots CC `0x40-47`, jog CC `0x0D`: bit 6 set = clockwise, low 6 bits = ticks;
//! * switches: zone select CC `0x0F <zone>`, then port CC `0x2F <port | 0x40 when down>`.
//!   Zones `0..=7` are the strips (port 0 fader touch, 1 select, 2 mute, 3 solo, 7 arm); zone
//!   `0x0A` bank (ports 0 channel left, 1 bank left, 2 channel right, 3 bank right); zone `0x0E`
//!   transport (1 rewind, 2 fast-forward, 3 stop, 4 play, 5 record); zone `0x0F` port 1 cycle;
//! * `90 00 7F` is the answer to the host's ping `90 00 00` (sent every second).
//!
//! Feedback: faders as CC pairs, LEDs as zone select CC `0x0C` + port CC `0x2C`, V-Pot rings CC
//! `0x10+s`, meters as poly pressure (`A0 strip level`, `A0 strip 0x10|level`), 4-character
//! names via SysEx `00 00 66 05 00 10 <strip> <chars>`.

use super::{STRIPS, StripButton, SurfaceEvent, TransportCommand, strip_index};

/// HUI port number of a strip LED `kind` (0 arm, 1 solo, 2 mute, 3 select).
pub const LED_PORTS: [u8; 4] = [7, 3, 2, 1];
/// Zone of a transport LED (0 play, 1 stop, 2 record, 3 cycle).
pub const TRANSPORT_LED_ZONES: [u8; 4] = [0x0E, 0x0E, 0x0E, 0x0F];
/// Port of a transport LED (0 play, 1 stop, 2 record, 3 cycle).
pub const TRANSPORT_LED_PORTS: [u8; 4] = [4, 3, 5, 1];
/// The host's ping.
pub const PING: [u8; 3] = [0x90, 0x00, 0x00];
/// The surface's answer to a ping.
pub const PING_REPLY: [u8; 3] = [0x90, 0x00, 0x7F];

fn relative_ticks(v: u8) -> i32 {
    let n = i32::from(v & 0x3F);
    if v & 0x40 != 0 { n } else { -n }
}

/// HUI input decoder (keeps the fader high bytes and the selected zone).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HuiDecoder {
    fader_high: [u8; STRIPS],
    zone: u8,
}

impl HuiDecoder {
    /// Fresh state (zone 0, fader high bytes 0).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes one message. RT-safe.
    pub fn decode(&mut self, bytes: &[u8]) -> Option<SurfaceEvent> {
        let [status, d1, d2, ..] = *bytes else {
            return None;
        };
        let (d1, d2) = (d1 & 0x7F, d2 & 0x7F);
        if status & 0xF0 == 0x90 && d1 == 0 && d2 == 127 {
            return Some(SurfaceEvent::PingReply);
        }
        if status & 0xF0 != 0xB0 {
            return None;
        }
        let (cc, v) = (d1, d2);
        match cc {
            0x00..=0x07 => {
                self.fader_high[usize::from(cc)] = v;
                None
            }
            0x20..=0x27 => {
                let s = strip_index(cc, 0x20);
                let high = u16::from(self.fader_high.get(s).copied().unwrap_or(0));
                Some(SurfaceEvent::Fader {
                    strip: s,
                    position: f32::from((high << 7) | u16::from(v)) / 16383.0,
                })
            }
            0x40..=0x47 => Some(SurfaceEvent::VPot {
                strip: strip_index(cc, 0x40),
                ticks: relative_ticks(v),
            }),
            0x0D => Some(SurfaceEvent::Jog {
                ticks: relative_ticks(v),
            }),
            0x0F => {
                self.zone = v;
                None
            }
            0x2F => self.switch(v & 0x0F, v & 0x40 != 0),
            _ => None,
        }
    }

    fn switch(&self, port: u8, down: bool) -> Option<SurfaceEvent> {
        let zone = self.zone;
        if zone <= 0x07 {
            let strip = usize::from(zone);
            if port == 0 {
                return Some(SurfaceEvent::Touch { strip, down });
            }
            if !down {
                return None;
            }
            let button = match port {
                1 => StripButton::Select,
                2 => StripButton::Mute,
                3 => StripButton::Solo,
                7 => StripButton::Arm,
                _ => return None,
            };
            return Some(SurfaceEvent::Button { strip, button });
        }
        if !down {
            return None;
        }
        match (zone, port) {
            (0x0A, 0) => Some(SurfaceEvent::Bank { delta: -1 }),
            (0x0A, 1) => Some(SurfaceEvent::Bank { delta: -8 }),
            (0x0A, 2) => Some(SurfaceEvent::Bank { delta: 1 }),
            (0x0A, 3) => Some(SurfaceEvent::Bank { delta: 8 }),
            (0x0E, 1) => Some(SurfaceEvent::NudgeBars { bars: -1 }),
            (0x0E, 2) => Some(SurfaceEvent::NudgeBars { bars: 1 }),
            (0x0E, 3) => Some(SurfaceEvent::Transport(TransportCommand::Stop)),
            (0x0E, 4) => Some(SurfaceEvent::Transport(TransportCommand::Play)),
            (0x0E, 5) => Some(SurfaceEvent::Transport(TransportCommand::Record)),
            (0x0F, 1) => Some(SurfaceEvent::Transport(TransportCommand::ToggleLoop)),
            _ => None,
        }
    }
}

fn u7(v: usize) -> u8 {
    u8::try_from(v & 0x7F).unwrap_or(0)
}

/// Fader `strip` (0..=7) to `value` (0..=16383): CC `strip` high, CC `0x20+strip` low.
#[must_use]
pub fn fader(strip: usize, value: u16) -> [[u8; 3]; 2] {
    let value = usize::from(value.min(16383));
    [
        [0xB0, u7(strip), u7(value >> 7)],
        [0xB0, u7(0x20 + strip), u7(value)],
    ]
}

/// A switch LED: zone select then port (`| 0x40` when on).
#[must_use]
pub fn switch_led(zone: u8, port: u8, on: bool) -> [[u8; 3]; 2] {
    [
        [0xB0, 0x0C, zone & 0x7F],
        [0xB0, 0x2C, (port & 0x0F) | if on { 0x40 } else { 0 }],
    ]
}

/// Strip LED: `kind` 0 arm, 1 solo, 2 mute, 3 select.
#[must_use]
pub fn led(strip: usize, kind: usize, on: bool) -> [[u8; 3]; 2] {
    switch_led(u7(strip), LED_PORTS.get(kind).copied().unwrap_or(1), on)
}

/// Transport LED: `which` 0 play, 1 stop, 2 record, 3 cycle.
#[must_use]
pub fn transport_led(which: usize, on: bool) -> [[u8; 3]; 2] {
    let w = which.min(3);
    switch_led(TRANSPORT_LED_ZONES[w], TRANSPORT_LED_PORTS[w], on)
}

/// V-Pot ring: CC `0x10 + strip`, position 1..=11 or 0 for an empty strip.
#[must_use]
pub fn pan_ring(strip: usize, position: u8) -> [u8; 3] {
    [0xB0, u7(0x10 + strip), position & 0x7F]
}

/// Meter level 0..=12 of `strip`, both sides: `A0 strip level`, `A0 strip 0x10|level`.
#[must_use]
pub fn meter(strip: usize, level: u8) -> [[u8; 3]; 2] {
    let level = level.min(12);
    [[0xA0, u7(strip), level], [0xA0, u7(strip), 0x10 | level]]
}

/// Strip name: SysEx `F0 00 00 66 05 00 10 <strip> <4 chars> F7`.
#[must_use]
pub fn name_sysex(strip: usize, text: &[u8; 4]) -> [u8; 13] {
    let mut out = [0u8; 13];
    out[..7].copy_from_slice(&[0xF0, 0x00, 0x00, 0x66, 0x05, 0x00, 0x10]);
    out[7] = u7(strip);
    out[8..12].copy_from_slice(text);
    out[12] = 0xF7;
    out
}
