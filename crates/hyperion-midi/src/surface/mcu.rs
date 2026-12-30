//! Mackie Control Universal: input decoding and feedback encoding.
//!
//! Input (channel ignored except for faders):
//! * faders: pitch bend on channels 1-9 (strip = channel - 1, 9 = master), 14 bit / 16383;
//! * V-Pots: CC `0x10..=0x17`, relative: bit 6 set = counter-clockwise, low 6 bits = ticks;
//!   jog wheel CC `0x3C` (same encoding);
//! * notes (press = note-on with velocity > 0): arm `0x00-07`, solo `0x08-0F`, mute `0x10-17`,
//!   select `0x18-1F`, V-Pot press `0x20-27`, bank -8/+8 `0x2E/0x2F`, channel -1/+1
//!   `0x30/0x31`, rewind/fast-forward `0x5B/0x5C`, stop `0x5D`, play `0x5E`, record `0x5F`,
//!   cycle `0x56`, fader touch `0x68-0x70` (press and release).
//!
//! Feedback: faders as pitch bend, LEDs as note-on `0x7F`/`0x00` on channel 1, V-Pot rings CC
//! `0x30+s`, meters channel pressure `(strip << 4) | level`, scribble strip SysEx
//! `00 00 66 14 12 <pos>` (7 characters per strip on the upper line).

use super::{STRIPS, StripButton, SurfaceEvent, TransportCommand, strip_index};

/// Mackie SysEx header (manufacturer `00 00 66`, MCU model `14`).
pub const SYSEX_HEADER: [u8; 4] = [0x00, 0x00, 0x66, 0x14];

/// Characters of the two LCD lines (2 x 56).
pub const LCD_CHARS: usize = 112;

/// LED note of a transport button: play, stop, record, cycle.
pub const TRANSPORT_LED_NOTES: [u8; 4] = [0x5E, 0x5D, 0x5F, 0x56];

fn relative_ticks(v: u8) -> i32 {
    let n = i32::from(v & 0x3F);
    if v & 0x40 != 0 { -n } else { n }
}

/// Decodes one MCU message (1..=3 bytes). `None` for anything the driver ignores. Stateless.
#[must_use]
pub fn decode(bytes: &[u8]) -> Option<SurfaceEvent> {
    let [status, d1, d2, ..] = *bytes else {
        return None;
    };
    let channel = status & 0x0F;
    let (d1, d2) = (d1 & 0x7F, d2 & 0x7F);
    match status & 0xF0 {
        0xE0 => {
            let strip = usize::from(channel);
            let value = u16::from(d1) | (u16::from(d2) << 7);
            (strip <= STRIPS).then_some(SurfaceEvent::Fader {
                strip,
                position: f32::from(value) / 16383.0,
            })
        }
        0xB0 => match d1 {
            0x10..=0x17 => Some(SurfaceEvent::VPot {
                strip: strip_index(d1, 0x10),
                ticks: relative_ticks(d2),
            }),
            0x3C => Some(SurfaceEvent::Jog {
                ticks: relative_ticks(d2),
            }),
            _ => None,
        },
        0x80 | 0x90 => {
            let down = status & 0xF0 == 0x90 && d2 > 0;
            decode_note(d1, down)
        }
        _ => None,
    }
}

fn decode_note(note: u8, down: bool) -> Option<SurfaceEvent> {
    if (0x68..=0x70).contains(&note) {
        return Some(SurfaceEvent::Touch {
            strip: strip_index(note, 0x68),
            down,
        });
    }
    if !down {
        return None;
    }
    let button = |strip, button| Some(SurfaceEvent::Button { strip, button });
    match note {
        0x00..=0x07 => button(strip_index(note, 0x00), StripButton::Arm),
        0x08..=0x0F => button(strip_index(note, 0x08), StripButton::Solo),
        0x10..=0x17 => button(strip_index(note, 0x10), StripButton::Mute),
        0x18..=0x1F => button(strip_index(note, 0x18), StripButton::Select),
        0x20..=0x27 => button(strip_index(note, 0x20), StripButton::PanCentre),
        0x2E => Some(SurfaceEvent::Bank { delta: -8 }),
        0x2F => Some(SurfaceEvent::Bank { delta: 8 }),
        0x30 => Some(SurfaceEvent::Bank { delta: -1 }),
        0x31 => Some(SurfaceEvent::Bank { delta: 1 }),
        0x5B => Some(SurfaceEvent::NudgeBars { bars: -1 }),
        0x5C => Some(SurfaceEvent::NudgeBars { bars: 1 }),
        0x5D => Some(SurfaceEvent::Transport(TransportCommand::Stop)),
        0x5E => Some(SurfaceEvent::Transport(TransportCommand::Play)),
        0x5F => Some(SurfaceEvent::Transport(TransportCommand::Record)),
        0x56 => Some(SurfaceEvent::Transport(TransportCommand::ToggleLoop)),
        _ => None,
    }
}

fn u7(v: usize) -> u8 {
    u8::try_from(v & 0x7F).unwrap_or(0)
}

/// Motor fader `strip` (0..=8) to `value` (0..=16383): pitch bend on channel `strip + 1`.
#[must_use]
pub fn fader(strip: usize, value: u16) -> [u8; 3] {
    let value = value.min(16383);
    [
        0xE0 | u7(strip.min(15)),
        u7(usize::from(value)),
        u7(usize::from(value >> 7)),
    ]
}

/// Strip LED: `kind` 0 arm, 1 solo, 2 mute, 3 select.
#[must_use]
pub fn led(strip: usize, kind: usize, on: bool) -> [u8; 3] {
    [0x90, u7(kind * 8 + strip), if on { 0x7F } else { 0 }]
}

/// Transport LED: `which` 0 play, 1 stop, 2 record, 3 cycle.
#[must_use]
pub fn transport_led(which: usize, on: bool) -> [u8; 3] {
    let note = TRANSPORT_LED_NOTES.get(which).copied().unwrap_or(0x5E);
    [0x90, note, if on { 0x7F } else { 0 }]
}

/// V-Pot ring: CC `0x30 + strip`, value `0x10 | position` (mode 1, boost/cut from centre) or 0
/// for an empty strip.
#[must_use]
pub fn pan_ring(strip: usize, value: u8) -> [u8; 3] {
    [0xB0, u7(0x30 + strip), value & 0x7F]
}

/// Meter level 0..=12 of `strip`: channel pressure `(strip << 4) | level`.
#[must_use]
pub fn meter(strip: usize, level: u8) -> [u8; 2] {
    [0xD0, u7((strip << 4) | usize::from(level.min(12)))]
}

/// Scribble strip: SysEx `F0 00 00 66 14 12 <strip*7> <7 chars> F7`, `text` is the 6-character
/// ASCII name plus one space.
#[must_use]
pub fn name_sysex(strip: usize, text: &[u8; 7]) -> [u8; 15] {
    let mut out = [0u8; 15];
    out[..6].copy_from_slice(&[0xF0, 0x00, 0x00, 0x66, 0x14, 0x12]);
    out[6] = u7(strip * 7);
    out[7..14].copy_from_slice(text);
    out[14] = 0xF7;
    out
}

/// Reset: clears both LCD lines (`F0 00 00 66 14 12 00` + 112 spaces + `F7`).
#[must_use]
pub fn reset_sysex() -> [u8; 8 + LCD_CHARS] {
    let mut out = [b' '; 8 + LCD_CHARS];
    out[..7].copy_from_slice(&[0xF0, 0x00, 0x00, 0x66, 0x14, 0x12, 0x00]);
    out[7 + LCD_CHARS] = 0xF7;
    out
}
