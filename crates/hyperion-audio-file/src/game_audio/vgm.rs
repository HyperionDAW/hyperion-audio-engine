//! VGM 1.50 writer for the SN76489 PSG (three square channels plus noise) and a header probe.
//!
//! Follows the public VGM specification (vgmrips.net): a register log at 44 100 samples per
//! second, a loop offset that restarts at a point where the whole chip state is rewritten, and a
//! GD3 tag. Notes come in seconds; three tone voices take notes in order (the oldest voice is
//! stolen when all are busy) and drums play a short white-noise hit on the noise channel.
//!
//! Differences from the legacy writer, fixed rather
//! than copied: a note-off is matched to its note by identity, not by start sample, so a voice
//! stolen at the same sample its previous note started is not silenced by the old note's off;
//! likewise an earlier drum's off no longer cuts a later overlapping drum.

/// VGM timebase (samples per second).
pub const RATE: u32 = 44_100;
/// NTSC SN76489 clock (Hz).
pub const PSG_CLOCK: u32 = 3_579_545;

const HEADER_SIZE: usize = 0x40;
const DRUM_SECONDS: f64 = 0.06;

/// A note in seconds from the start of the file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Note {
    /// Start (seconds).
    pub start: f64,
    /// End (seconds, exclusive).
    pub end: f64,
    /// MIDI key.
    pub key: u8,
    /// MIDI velocity 1..=127.
    pub velocity: u8,
    /// Drum hit (noise channel) instead of a tone.
    pub drum: bool,
}

/// GD3 tag strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    /// Track title.
    pub title: String,
    /// Game name.
    pub game: String,
    /// System name.
    pub system: String,
    /// Author.
    pub author: String,
    /// Release date (`YYYY-MM-DD`).
    pub date: String,
    /// Free notes.
    pub notes: String,
}

impl Default for Info {
    fn default() -> Self {
        Self {
            title: String::new(),
            game: String::new(),
            system: "Sega Master System".to_owned(),
            author: String::new(),
            date: String::new(),
            notes: String::new(),
        }
    }
}

/// A built VGM file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VgmFile {
    /// File bytes.
    pub bytes: Vec<u8>,
    /// Length in VGM samples.
    pub total_samples: u64,
    /// Loop length in VGM samples (0: no loop).
    pub loop_samples: u64,
    /// Tone notes that stole a busy voice (the chip plays three tones at once).
    pub dropped_notes: usize,
}

/// 10-bit tone period for a MIDI key; keys below the chip's range (about 109 Hz) move up an
/// octave at a time.
#[must_use]
pub fn period_for(key: u8) -> u16 {
    let mut f = 440.0 * 2f64.powf((f64::from(key) - 69.0) / 12.0);
    while f64::from(PSG_CLOCK) / (32.0 * f) > 1023.0 {
        f *= 2.0;
    }
    let p = (f64::from(PSG_CLOCK) / (32.0 * f))
        .round()
        .clamp(1.0, 1023.0);
    // Clamped to 1..=1023 above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let p = p as u16;
    p
}

/// 4-bit attenuation (0 loudest, 13 quietest used) for a MIDI velocity.
#[must_use]
pub fn attenuation_for(velocity: u8) -> u8 {
    let v = f64::from(velocity.clamp(1, 127));
    let a = ((1.0 - v / 127.0) * 12.0).round().clamp(0.0, 13.0);
    // Clamped to 0..=13 above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let a = a as u8;
    a
}

fn sample_at(seconds: f64) -> u64 {
    let s = (seconds.max(0.0) * f64::from(RATE)).round();
    // Non-negative; saturates for absurd lengths.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let s = s as u64;
    s
}

#[derive(Debug, Clone, Copy)]
enum Event {
    ToneOn {
        ch: u8,
        period: u16,
        att: u8,
        id: usize,
    },
    ToneOff {
        ch: u8,
        id: usize,
    },
    DrumOn {
        att: u8,
        id: usize,
    },
    DrumOff {
        id: usize,
    },
}

struct Stream {
    data: Vec<u8>,
}

impl Stream {
    fn wait(&mut self, mut samples: u64) {
        while samples > 0 {
            if samples <= 16 {
                // 0x7n waits n + 1 samples; samples is 1..=16 here.
                #[allow(clippy::cast_possible_truncation)]
                self.data.push(0x70 + (samples - 1) as u8);
                return;
            }
            let step = samples.min(65_535);
            self.data.push(0x61);
            #[allow(clippy::cast_possible_truncation)]
            self.data.extend_from_slice(&(step as u16).to_le_bytes());
            samples -= step;
        }
    }

    fn psg(&mut self, b: u8) {
        self.data.push(0x50);
        self.data.push(b);
    }
}

fn tone_latch(ch: u8, period: u16) -> [u8; 2] {
    // Low nibble in the latch byte, high six bits in the data byte.
    #[allow(clippy::cast_possible_truncation)]
    [
        0x80 | (ch << 5) | (period & 0x0f) as u8,
        ((period >> 4) & 0x3f) as u8,
    ]
}

/// Builds a VGM file from `notes`.
///
/// `length_seconds` ends the file. `loop_start_seconds`: `Some(s)` loops from `s` (clamped into
/// the file) to the end; `None` writes no loop. Notes starting at or after the end, or with
/// `end <= start`, are skipped.
#[must_use]
pub fn build(
    notes: &[Note],
    length_seconds: f64,
    loop_start_seconds: Option<f64>,
    info: &Info,
) -> VgmFile {
    let total = sample_at(length_seconds).max(1);
    let mut sorted: Vec<&Note> = notes.iter().collect();
    sorted.sort_by(|a, b| a.start.total_cmp(&b.start));

    #[derive(Clone, Copy)]
    struct Voice {
        busy_until: f64,
        started_at: f64,
    }
    let mut voices = [Voice {
        busy_until: -1.0,
        started_at: -1.0,
    }; 3];
    let mut events: Vec<(u64, usize, Event)> = Vec::new();
    let mut dropped = 0;
    for (id, n) in sorted.iter().enumerate() {
        if n.start >= length_seconds || n.end <= n.start {
            continue;
        }
        let on = sample_at(n.start);
        let att = attenuation_for(n.velocity);
        let order = events.len();
        if n.drum {
            let off = total.min(on + sample_at(DRUM_SECONDS));
            events.push((on, order, Event::DrumOn { att, id }));
            events.push((off, order + 1, Event::DrumOff { id }));
            continue;
        }
        let v = if let Some(free) = voices.iter().position(|v| v.busy_until <= n.start) {
            free
        } else {
            dropped += 1;
            (0..voices.len())
                .min_by(|&a, &b| voices[a].started_at.total_cmp(&voices[b].started_at))
                .unwrap_or(0)
        };
        voices[v] = Voice {
            busy_until: n.end,
            started_at: n.start,
        };
        // v < 3.
        #[allow(clippy::cast_possible_truncation)]
        let ch = v as u8;
        events.push((
            on,
            order,
            Event::ToneOn {
                ch,
                period: period_for(n.key),
                att,
                id,
            },
        ));
        events.push((
            total.min(sample_at(n.end)),
            order + 1,
            Event::ToneOff { ch, id },
        ));
    }
    events.sort_by_key(|&(at, order, _)| (at, order));

    let mut s = Stream { data: Vec::new() };
    // Chip state, rewritten at the loop point so every pass sounds the same.
    let mut attenuation = [0x0f_u8; 4];
    let mut period = [0_u16; 3];
    let mut owner: [Option<usize>; 3] = [None; 3];
    let mut drum_owner: Option<usize> = None;
    for c in [0x9f, 0xbf, 0xdf, 0xff] {
        s.psg(c);
    }
    let loop_at = loop_start_seconds.map(|l| sample_at(l).min(total - 1));
    let mut now = 0_u64;
    let mut loop_offset: Option<usize> = None;
    let emit_loop = |s: &mut Stream, now: &mut u64, at: u64, period: &[u16; 3], att: &[u8; 4]| {
        s.wait(at - *now);
        *now = at;
        let offset = s.data.len();
        for ch in 0..3_u8 {
            let [a, b] = tone_latch(ch, period[usize::from(ch)]);
            s.psg(a);
            s.psg(b);
            s.psg(0x90 | (ch << 5) | att[usize::from(ch)]);
        }
        s.psg(0xf0 | att[3]);
        offset
    };
    for &(at, _, ev) in &events {
        if let Some(l) = loop_at
            && loop_offset.is_none()
            && at >= l
        {
            loop_offset = Some(emit_loop(&mut s, &mut now, l, &period, &attenuation));
        }
        if at > now {
            s.wait(at - now);
            now = at;
        }
        match ev {
            Event::ToneOn {
                ch,
                period: p,
                att,
                id,
            } => {
                let c = usize::from(ch);
                period[c] = p;
                attenuation[c] = att;
                owner[c] = Some(id);
                let [a, b] = tone_latch(ch, p);
                s.psg(a);
                s.psg(b);
                s.psg(0x90 | (ch << 5) | att);
            }
            Event::ToneOff { ch, id } => {
                let c = usize::from(ch);
                if owner[c] == Some(id) {
                    owner[c] = None;
                    attenuation[c] = 0x0f;
                    s.psg(0x90 | (ch << 5) | 0x0f);
                }
            }
            Event::DrumOn { att, id } => {
                drum_owner = Some(id);
                attenuation[3] = att;
                s.psg(0xe4); // white noise, highest shift rate
                s.psg(0xf0 | att);
            }
            Event::DrumOff { id } => {
                if drum_owner == Some(id) {
                    drum_owner = None;
                    attenuation[3] = 0x0f;
                    s.psg(0xff);
                }
            }
        }
    }
    if let Some(l) = loop_at
        && loop_offset.is_none()
    {
        loop_offset = Some(emit_loop(&mut s, &mut now, l, &period, &attenuation));
    }
    s.wait(total.saturating_sub(now));
    s.data.push(0x66);

    let mut gd3 = Vec::new();
    for text in [
        info.title.as_str(),
        "",
        info.game.as_str(),
        "",
        info.system.as_str(),
        "",
        info.author.as_str(),
        "",
        info.date.as_str(),
        "HyperION DAW",
        info.notes.as_str(),
    ] {
        for u in text.encode_utf16() {
            gd3.extend_from_slice(&u.to_le_bytes());
        }
        gd3.extend_from_slice(&[0, 0]);
    }

    let loop_samples = match (loop_offset, loop_at) {
        (Some(_), Some(l)) => total - l,
        _ => 0,
    };
    let gd3_at = HEADER_SIZE + s.data.len();
    let file_size = gd3_at + 12 + gd3.len();
    let mut out = Vec::with_capacity(file_size);
    let u32le = |out: &mut Vec<u8>, v: u64| {
        // VGM header fields are 32-bit; lengths above 4 GiB / 27 h are out of the format's range.
        #[allow(clippy::cast_possible_truncation)]
        out.extend_from_slice(&(v as u32).to_le_bytes());
    };
    out.extend_from_slice(b"Vgm ");
    u32le(&mut out, (file_size - 4) as u64);
    u32le(&mut out, 0x150);
    u32le(&mut out, u64::from(PSG_CLOCK));
    u32le(&mut out, 0); // YM2413
    u32le(&mut out, (gd3_at - 0x14) as u64);
    u32le(&mut out, total);
    u32le(
        &mut out,
        loop_offset.map_or(0, |o| (HEADER_SIZE + o - 0x1c) as u64),
    );
    u32le(&mut out, loop_samples);
    u32le(&mut out, 60); // rate (NTSC)
    out.extend_from_slice(&0x0009_u16.to_le_bytes()); // SN76489 feedback
    out.push(16); // shift register width
    out.push(0); // flags
    u32le(&mut out, 0); // YM2612
    u32le(&mut out, 0); // YM2151
    u32le(&mut out, (HEADER_SIZE - 0x34) as u64); // data offset
    u32le(&mut out, 0);
    u32le(&mut out, 0);
    debug_assert_eq!(out.len(), HEADER_SIZE);
    out.extend_from_slice(&s.data);
    out.extend_from_slice(b"Gd3 ");
    u32le(&mut out, 0x100);
    u32le(&mut out, gd3.len() as u64);
    out.extend_from_slice(&gd3);
    VgmFile {
        bytes: out,
        total_samples: total,
        loop_samples,
        dropped_notes: dropped,
    }
}

/// Header facts of a VGM file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Header {
    /// The size field matches the data length.
    pub size_ok: bool,
    /// Version (BCD, `0x150`).
    pub version: u32,
    /// SN76489 clock.
    pub psg_clock: u32,
    /// Length in samples.
    pub total_samples: u64,
    /// Loop length in samples.
    pub loop_samples: u64,
    /// Absolute loop offset in the file (0: no loop).
    pub loop_offset: u64,
    /// A GD3 tag is present where the header points.
    pub gd3: bool,
}

/// Reads the header of a VGM file; `None` if it is not one.
#[must_use]
pub fn read_header(bytes: &[u8]) -> Option<Header> {
    if bytes.len() < HEADER_SIZE || &bytes[..4] != b"Vgm " {
        return None;
    }
    let at = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
    let loop_rel = at(0x1c);
    let gd3 = usize::try_from(at(0x14))
        .ok()
        .and_then(|g| g.checked_add(0x14));
    Some(Header {
        size_ok: u64::from(at(0x04)) + 4 == bytes.len() as u64,
        version: at(0x08),
        psg_clock: at(0x0c),
        total_samples: u64::from(at(0x18)),
        loop_samples: u64::from(at(0x20)),
        loop_offset: if loop_rel == 0 {
            0
        } else {
            u64::from(loop_rel) + 0x1c
        },
        gd3: gd3.is_some_and(|g| {
            g.checked_add(12)
                .is_some_and(|e| e <= bytes.len() && &bytes[g..g + 4] == b"Gd3 ")
        }),
    })
}
