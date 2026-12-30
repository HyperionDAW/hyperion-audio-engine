//! MIDI Time Code: quarter-frame generator and follower, plus full-frame messages.
//!
//! This is new scope (the old app recognised MTC only to swallow it). Behaviour:
//!
//! * [`MtcGenerator`] emits quarter-frame messages (`F1 nd`) at their exact sample offsets, four
//!   per frame. Each 8-message sequence describes the time code of its first message (always an
//!   even frame); receivers add two frames when the sequence completes. A full-frame SysEx is
//!   sent when the transport starts or relocates so a chasing device can jump immediately.
//! * [`MtcFollower`] assembles quarter frames (and full frames) into positions and reports a
//!   stall when the stream stops.
//!
//! Positions are timeline seconds, independent of tempo.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "quarter-frame indices and offsets are small values derived from floored/rounded f64"
)]

use crate::timecode::{FrameRate, Timecode};

/// One message produced by [`MtcGenerator`] (quarter frame: 2 bytes, full frame: 10 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MtcMessage {
    /// Frame offset inside the block.
    pub offset: u32,
    /// Message bytes.
    pub data: [u8; 10],
    /// Valid bytes.
    pub len: u8,
}

impl MtcMessage {
    /// The valid bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.data[..usize::from(self.len)]
    }
}

/// Builds the full-frame SysEx for `timecode`: `F0 7F <device> 01 01 hr mn sc fr F7`.
pub fn full_frame(device_id: u8, timecode: &Timecode) -> [u8; 10] {
    [
        0xF0,
        0x7F,
        device_id & 0x7F,
        0x01,
        0x01,
        (timecode.rate.code() << 5) | (timecode.hours & 0x1F),
        timecode.minutes & 0x3F,
        timecode.seconds & 0x3F,
        timecode.frames & 0x1F,
        0xF7,
    ]
}

/// Parses a full-frame SysEx.
pub fn parse_full_frame(bytes: &[u8]) -> Option<Timecode> {
    if bytes.len() < 10
        || bytes[0] != 0xF0
        || bytes[1] != 0x7F
        || bytes[3] != 0x01
        || bytes[4] != 0x01
    {
        return None;
    }
    Some(Timecode {
        hours: bytes[5] & 0x1F,
        minutes: bytes[6] & 0x3F,
        seconds: bytes[7] & 0x3F,
        frames: bytes[8] & 0x1F,
        rate: FrameRate::from_code(bytes[5] >> 5),
    })
}

/// The quarter-frame data byte (`0nnn dddd`) for `piece` (0..=7) of the sequence describing
/// `timecode`.
pub fn quarter_frame_byte(piece: u8, timecode: &Timecode) -> u8 {
    let nibble = match piece & 7 {
        0 => timecode.frames & 0xF,
        1 => timecode.frames >> 4,
        2 => timecode.seconds & 0xF,
        3 => timecode.seconds >> 4,
        4 => timecode.minutes & 0xF,
        5 => timecode.minutes >> 4,
        6 => timecode.hours & 0xF,
        _ => ((timecode.hours >> 4) & 1) | (timecode.rate.code() << 1),
    };
    ((piece & 7) << 4) | (nibble & 0xF)
}

/// Quarter-frame generator.
#[derive(Debug, Clone)]
pub struct MtcGenerator {
    rate: FrameRate,
    device_id: u8,
    rolling: bool,
    next_quarter: u64,
    expected_seconds: f64,
    last_revision: u64,
}

impl MtcGenerator {
    /// Creates a generator for `rate`; `device_id` is used in full-frame messages
    /// (`0x7F` = all devices).
    pub fn new(rate: FrameRate, device_id: u8) -> Self {
        Self {
            rate,
            device_id,
            rolling: false,
            next_quarter: 0,
            expected_seconds: 0.0,
            last_revision: 0,
        }
    }

    /// Changes the frame rate; takes effect at the next start or relocation.
    pub fn set_rate(&mut self, rate: FrameRate) {
        self.rate = rate;
        self.rolling = false;
    }

    /// Forgets the running state.
    pub fn reset(&mut self) {
        self.rolling = false;
    }

    fn quarter_seconds(&self) -> f64 {
        1.0 / (self.rate.fps() * 4.0)
    }

    /// Processes one block. `start_seconds` is the timeline position of the block's first
    /// sample; `seek_revision` changes on any transport discontinuity. `emit` receives full
    /// frames at start/relocation and quarter frames while `rolling`.
    pub fn process(
        &mut self,
        rolling: bool,
        start_seconds: f64,
        frames: u32,
        sample_rate: f64,
        seek_revision: u64,
        emit: &mut impl FnMut(MtcMessage),
    ) {
        if !rolling || frames == 0 || sample_rate <= 0.0 {
            self.rolling = false;
            return;
        }
        let start = start_seconds.max(0.0);
        let tolerance = 2.0 / sample_rate;
        let relocated = !self.rolling
            || seek_revision != self.last_revision
            || (start - self.expected_seconds).abs() > tolerance;
        let qs = self.quarter_seconds();
        if relocated {
            let tc = Timecode::from_seconds(start, self.rate);
            emit(MtcMessage {
                offset: 0,
                data: full_frame(self.device_id, &tc),
                len: 10,
            });
            self.next_quarter = (start / qs - 1e-9).ceil().max(0.0) as u64;
        }
        loop {
            let t = self.next_quarter as f64 * qs;
            let offset = ((t - start) * sample_rate).round();
            if offset >= f64::from(frames) {
                break;
            }
            let piece = (self.next_quarter % 8) as u8;
            let group_frame = (self.next_quarter / 8) * 2;
            let tc = Timecode::from_frame_count(group_frame, self.rate);
            let mut data = [0u8; 10];
            data[0] = 0xF1;
            data[1] = quarter_frame_byte(piece, &tc);
            emit(MtcMessage {
                offset: offset.max(0.0) as u32,
                data,
                len: 2,
            });
            self.next_quarter += 1;
        }
        self.rolling = true;
        self.expected_seconds = start + f64::from(frames) / sample_rate;
        self.last_revision = seek_revision;
    }
}

/// A position decoded by [`MtcFollower`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MtcPosition {
    /// Decoded time code (for quarter frames: already advanced by the two frames the sequence
    /// is behind).
    pub timecode: Timecode,
    /// Position in seconds.
    pub seconds: f64,
    /// `true` for a full-frame (locate while stopped), `false` for a running quarter-frame
    /// sequence.
    pub full_frame: bool,
}

/// Assembles quarter frames into positions.
#[derive(Debug, Clone, Default)]
pub struct MtcFollower {
    pieces: [u8; 8],
    next_piece: u8,
    collecting: bool,
    last_quarter_ns: u64,
}

impl MtcFollower {
    /// Creates a follower.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets partial sequences.
    pub fn reset(&mut self) {
        self.collecting = false;
        self.next_piece = 0;
    }

    /// `true` if no quarter frame arrived within `timeout_ns` of `now_ns` (the master stopped).
    pub fn stalled(&self, now_ns: u64, timeout_ns: u64) -> bool {
        now_ns.saturating_sub(self.last_quarter_ns) > timeout_ns
    }

    /// Feeds the data byte of a quarter-frame message (`F1 <data>`) received at `time_ns`.
    /// Returns the position when a sequence completes.
    pub fn handle_quarter_frame(&mut self, data: u8, time_ns: u64) -> Option<MtcPosition> {
        let piece = (data >> 4) & 7;
        self.last_quarter_ns = time_ns;
        if piece == 0 {
            self.collecting = true;
        } else if !self.collecting || piece != self.next_piece {
            // Out of sequence (dropped message or backwards play): start over.
            self.collecting = false;
            return None;
        }
        self.pieces[usize::from(piece)] = data & 0xF;
        self.next_piece = (piece + 1) & 7;
        if piece != 7 {
            return None;
        }
        self.collecting = false;
        let p = &self.pieces;
        let rate = FrameRate::from_code((p[7] >> 1) & 3);
        let tc = Timecode {
            frames: p[0] | (p[1] << 4),
            seconds: p[2] | (p[3] << 4),
            minutes: p[4] | (p[5] << 4),
            hours: p[6] | ((p[7] & 1) << 4),
            rate,
        };
        // The sequence started two frames ago.
        let advanced = Timecode::from_frame_count(tc.frame_count() + 2, rate);
        Some(MtcPosition {
            timecode: advanced,
            seconds: advanced.to_seconds(),
            full_frame: false,
        })
    }

    /// Feeds a complete SysEx message; returns a position for MTC full-frame messages.
    pub fn handle_sysex(&mut self, bytes: &[u8]) -> Option<MtcPosition> {
        let tc = parse_full_frame(bytes)?;
        self.reset();
        Some(MtcPosition {
            timecode: tc,
            seconds: tc.to_seconds(),
            full_frame: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        gen_: &mut MtcGenerator,
        rate: FrameRate,
        sr: f64,
        block: u32,
        from: f64,
        seconds: f64,
    ) -> Vec<(u64, MtcMessage)> {
        let _ = rate;
        let mut out = Vec::new();
        let total = (seconds * sr) as u64;
        let first = (from * sr).round() as u64;
        let mut pos = 0u64;
        while pos < total {
            let n = block.min((total - pos) as u32);
            let start = (first + pos) as f64 / sr;
            gen_.process(true, start, n, sr, 1, &mut |m| out.push((first + pos, m)));
            pos += u64::from(n);
        }
        out
    }

    #[test]
    fn quarter_frames_are_spaced_exactly_and_cycle_through_pieces() {
        for rate in [
            FrameRate::Fps24,
            FrameRate::Fps25,
            FrameRate::Fps2997Drop,
            FrameRate::Fps30,
        ] {
            for sr in [44_100.0, 48_000.0] {
                for block in [64u32, 441, 512, 1024] {
                    let mut g = MtcGenerator::new(rate, 0x7F);
                    let msgs = run(&mut g, rate, sr, block, 0.0, 10.0);
                    assert_eq!(msgs[0].1.bytes()[..5], [0xF0, 0x7F, 0x7F, 0x01, 0x01]);
                    let quarters: Vec<(f64, u8)> = msgs
                        .iter()
                        .filter(|(_, m)| m.data[0] == 0xF1)
                        .map(|(base, m)| ((base + u64::from(m.offset)) as f64, m.data[1]))
                        .collect();
                    let qs = sr / (rate.fps() * 4.0);
                    for (i, (pos, byte)) in quarters.iter().enumerate() {
                        assert!(
                            (pos - i as f64 * qs).abs() <= 0.5 + 1e-6,
                            "{rate:?} {sr} {block}: quarter {i} at {pos}, expected {}",
                            i as f64 * qs
                        );
                        assert_eq!(usize::from(byte >> 4), i % 8);
                    }
                    let expected_count = (10.0 * rate.fps() * 4.0) as usize;
                    assert!(quarters.len().abs_diff(expected_count) <= 1);
                }
            }
        }
    }

    #[test]
    fn follower_recovers_the_generated_position() {
        for rate in [
            FrameRate::Fps24,
            FrameRate::Fps25,
            FrameRate::Fps2997Drop,
            FrameRate::Fps30,
        ] {
            let sr = 48_000.0;
            let mut g = MtcGenerator::new(rate, 0x7F);
            let msgs = run(&mut g, rate, sr, 512, 61.3, 20.0);
            let mut f = MtcFollower::new();
            let mut positions = Vec::new();
            for (base, m) in &msgs {
                let t_ns = ((base + u64::from(m.offset)) as f64 / sr * 1e9) as u64;
                match m.data[0] {
                    0xF0 => {
                        let p = f.handle_sysex(m.bytes()).unwrap();
                        assert!(p.full_frame);
                        // Full frame points at the start (61.3 s, floored to the frame).
                        assert!((p.seconds - 61.3).abs() <= 1.0 / rate.fps() + 1e-9);
                    }
                    _ => {
                        if let Some(p) = f.handle_quarter_frame(m.data[1], t_ns) {
                            positions.push((t_ns, p));
                        }
                    }
                }
            }
            assert!(positions.len() > 100);
            for (t_ns, p) in &positions {
                // Position = time of the last piece + one quarter frame, in seconds.
                let seconds_at_piece7 = *t_ns as f64 / 1e9;
                let expected = seconds_at_piece7 + 0.25 / rate.fps();
                assert!(
                    (p.seconds - expected).abs() < 1e-3,
                    "{rate:?}: {} vs {}",
                    p.seconds,
                    expected
                );
            }
        }
    }

    #[test]
    fn follower_resyncs_after_a_dropped_message() {
        let tc = Timecode::from_frame_count(1000, FrameRate::Fps25);
        let mut f = MtcFollower::new();
        let mut got = 0;
        for round in 0..3 {
            for piece in 0..8u8 {
                if round == 1 && piece == 3 {
                    continue; // dropped
                }
                if f.handle_quarter_frame(quarter_frame_byte(piece, &tc), u64::from(piece) * 10)
                    .is_some()
                {
                    got += 1;
                }
            }
        }
        assert_eq!(got, 2, "the damaged sequence is skipped");
        assert!(f.stalled(1_000_000_000, 100_000_000));
        assert!(!f.stalled(100, 100_000_000));
    }

    #[test]
    fn full_frame_round_trip() {
        let tc = Timecode {
            hours: 10,
            minutes: 20,
            seconds: 30,
            frames: 12,
            rate: FrameRate::Fps30,
        };
        let bytes = full_frame(0x7F, &tc);
        assert_eq!(parse_full_frame(&bytes), Some(tc));
        assert_eq!(bytes[5], (3 << 5) | 10);
        assert!(parse_full_frame(&[0xF0, 0x7F, 0x7F, 0x06, 0x01, 0xF7]).is_none());
    }

    #[test]
    fn relocation_sends_a_full_frame_and_stop_is_silent() {
        let mut g = MtcGenerator::new(FrameRate::Fps25, 0x7F);
        let mut out = Vec::new();
        g.process(true, 0.0, 512, 48_000.0, 1, &mut |m| out.push(m));
        let n = out.len();
        g.process(true, 512.0 / 48_000.0, 512, 48_000.0, 1, &mut |m| {
            out.push(m)
        });
        assert!(
            out[n..].iter().all(|m| m.data[0] == 0xF1),
            "no full frame while rolling"
        );
        g.process(true, 100.0, 512, 48_000.0, 2, &mut |m| out.push(m));
        assert!(!out.is_empty());
        assert!(out.iter().filter(|m| m.data[0] == 0xF0).count() == 2);
        let before = out.len();
        g.process(false, 100.0, 512, 48_000.0, 2, &mut |m| out.push(m));
        assert_eq!(out.len(), before);
    }

    #[test]
    fn quarter_frame_bytes_encode_each_field() {
        let tc = Timecode {
            hours: 0b1_0111,
            minutes: 0b10_1101,
            seconds: 0b11_0011,
            frames: 0b1_1001,
            rate: FrameRate::Fps2997Drop,
        };
        let want = [
            0x09, 0x11, 0x23, 0x33, 0x4D, 0x52, 0x67, 0x75, // piece<<4 | nibble
        ];
        for (piece, w) in want.iter().enumerate() {
            assert_eq!(quarter_frame_byte(piece as u8, &tc), *w, "piece {piece}");
        }
    }
}
