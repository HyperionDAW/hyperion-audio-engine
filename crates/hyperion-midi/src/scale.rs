//! Microtuning scales: the Scala scale file (`.scl`), the Scala keyboard map (`.kbm`) and the
//! table of cents a player adds to each key.
//!
//! Both formats are plain text with `!` comment lines. A scale file has a description line, the
//! number of notes, then one pitch a line: with a `.` it is cents, else a ratio (`3/2`) or a
//! whole number (`2`); text behind the pitch is ignored. The first note of the scale (1/1) is
//! not listed, and the last pitch is the interval at which the scale repeats, which need not be
//! an octave. A keyboard map has the map size, the first and last key it tunes, the middle key
//! (where the scale starts), the reference key, its frequency, the scale degree the map repeats
//! at, then a degree or `x` (no note) for each key of the map. Size 0 puts the scale's degrees
//! on the keys one after another.
//!
//! Without a map the scale starts on key 60 at its usual 261.63 Hz.
//!
//! A bad file gives a [`ScaleError`] with a plain sentence, never a panic. Building allocates;
//! the finished [`TuningTable`] is a plain copy value the audio thread only reads.

use std::fmt;

/// Keys of a MIDI keyboard.
const KEYS: usize = 128;
/// The most notes a scale and keys a map may have.
const MAX_NOTES: usize = 1024;
/// The largest interval a file may give, in cents (over ten times the MIDI key range).
const MAX_CENTS: f64 = 150_000.0;
/// The key the scale starts on, and the reference key, without a map.
const MIDDLE_KEY: i32 = 60;

/// Frequency of `key` in twelve-tone equal temperament at A = 440 Hz.
#[must_use]
pub fn equal_hz(key: f64) -> f64 {
    440.0 * ((key - 69.0) / 12.0).exp2()
}

/// Why a scale or keyboard map file cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleError {
    /// The file ends before all its values; the number of pitches it promised.
    TooShort(usize),
    /// The number of notes is missing or not a number up to 1024.
    BadCount,
    /// This line (from 1) is not a pitch.
    BadPitch(usize),
    /// The last pitch, where the scale repeats, is not above the first note.
    BadPeriod,
    /// This line (from 1) of a keyboard map is not a valid value.
    BadMapLine(usize),
    /// The reference key of the map has no note.
    NoReference,
}

impl ScaleError {
    /// The plain sentence for the user (English; `{number}` stands for
    /// [`Self::number`]).
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::TooShort(_) => "The file ends too early: it should have {number} notes.",
            Self::BadCount => "The file does not say how many notes the scale has.",
            Self::BadPitch(_) => "Line {number} is not a pitch.",
            Self::BadPeriod => "The last note of the scale must be higher than the first.",
            Self::BadMapLine(_) => "Line {number} of the keyboard map cannot be read.",
            Self::NoReference => "The reference key of the keyboard map has no note.",
        }
    }

    /// The number the sentence names.
    #[must_use]
    pub fn number(self) -> Option<usize> {
        match self {
            Self::TooShort(n) | Self::BadPitch(n) | Self::BadMapLine(n) => Some(n),
            Self::BadCount | Self::BadPeriod | Self::NoReference => None,
        }
    }
}

impl fmt::Display for ScaleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.number() {
            Some(n) => f.write_str(&self.message().replace("{number}", &n.to_string())),
            None => f.write_str(self.message()),
        }
    }
}

impl std::error::Error for ScaleError {}

/// The text of a scale file: UTF-8, else read byte by byte as Latin-1 (old files).
#[must_use]
pub fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// The lines that are no comments, each with its number from 1.
fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l.trim()))
        .filter(|(_, l)| !l.starts_with('!'))
}

/// The first word of a line.
fn word(line: &str) -> &str {
    line.split_whitespace().next().unwrap_or("")
}

/// A scale: its name and the cents of every note above the first one.
#[derive(Debug, Clone, PartialEq)]
pub struct Scale {
    /// The description line.
    pub name: String,
    /// Cents of the notes after the first (which is 0); the last is where the scale repeats.
    cents: Vec<f64>,
}

impl Scale {
    /// Reads a `.scl` text.
    ///
    /// # Errors
    /// [`ScaleError`] with the first fault.
    pub fn parse(text: &str) -> Result<Self, ScaleError> {
        let mut lines = lines(text);
        let name = lines.next().ok_or(ScaleError::BadCount)?.1.to_owned();
        let count: usize = lines
            .by_ref()
            .find(|(_, l)| !l.is_empty())
            .and_then(|(_, l)| word(l).parse().ok())
            .filter(|&n| n <= MAX_NOTES)
            .ok_or(ScaleError::BadCount)?;
        let mut cents = Vec::with_capacity(count);
        for (number, line) in lines.filter(|(_, l)| !l.is_empty()).take(count) {
            cents.push(pitch_cents(line).ok_or(ScaleError::BadPitch(number))?);
        }
        if cents.len() < count {
            return Err(ScaleError::TooShort(count));
        }
        // A scale that repeats at or below its start has no order of keys. No notes at all is
        // the one-note scale the format allows; it repeats at the octave.
        match cents.last() {
            None => cents.push(1200.0),
            Some(&period) if period > 0.0 => {}
            Some(_) => return Err(ScaleError::BadPeriod),
        }
        Ok(Self { name, cents })
    }

    /// How many notes the scale has before it repeats.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cents.len()
    }

    /// Whether the scale has no notes (never for a scale that was read).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cents.is_empty()
    }

    /// The interval at which the scale repeats, in cents.
    #[must_use]
    pub fn period(&self) -> f64 {
        self.cents.last().copied().unwrap_or(1200.0)
    }

    /// Cents of scale degree `degree` above the scale's first note (degree 0); degrees below 0
    /// and past the end go on in further repeats.
    #[must_use]
    pub fn degree_cents(&self, degree: i64) -> f64 {
        let count = i64::try_from(self.cents.len()).unwrap_or(1).max(1);
        let repeats = degree.div_euclid(count);
        let within = usize::try_from(degree.rem_euclid(count)).unwrap_or(0);
        let own = within
            .checked_sub(1)
            .and_then(|i| self.cents.get(i))
            .copied()
            .unwrap_or(0.0);
        #[allow(clippy::cast_precision_loss, reason = "a small count of repeats")]
        let repeats = repeats as f64;
        repeats * self.period() + own
    }
}

/// The cents of one pitch line: `701.955`, `3/2` or `2`.
fn pitch_cents(line: &str) -> Option<f64> {
    let word = word(line);
    let cents = if word.contains('.') {
        word.parse::<f64>().ok()?
    } else {
        // "3 / 2" is written with spaces in some files.
        let (over, under) = match line.split_once('/') {
            Some((a, b)) if a.split_whitespace().count() == 1 => (a.trim(), self::word(b)),
            _ => (word, "1"),
        };
        let (over, under): (u64, u64) = (over.parse().ok()?, under.parse().ok()?);
        if over == 0 || under == 0 {
            return None;
        }
        #[allow(clippy::cast_precision_loss, reason = "a ratio of a scale file")]
        let ratio = over as f64 / under as f64;
        1200.0 * ratio.log2()
    };
    (cents.is_finite() && cents.abs() <= MAX_CENTS).then_some(cents)
}

/// Which scale degree each key plays, and at what frequency the reference key sounds.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyboardMap {
    /// First and last key the scale tunes; the others stay in twelve-tone equal temperament.
    range: (i32, i32),
    /// The key of the map's first entry.
    middle: i32,
    /// The key whose frequency is given.
    reference: i32,
    /// That frequency in Hz.
    reference_hz: f64,
    /// Scale degrees from one repeat of the map to the next (0: where the scale repeats).
    repeat_degree: i64,
    /// Degree of each key, `None` for a key without a note; empty = one degree a key.
    degrees: Vec<Option<i64>>,
}

impl Default for KeyboardMap {
    /// One degree a key, the first on key 60 at its usual frequency.
    fn default() -> Self {
        Self {
            range: (0, 127),
            middle: MIDDLE_KEY,
            reference: MIDDLE_KEY,
            reference_hz: equal_hz(f64::from(MIDDLE_KEY)),
            repeat_degree: 0,
            degrees: Vec::new(),
        }
    }
}

impl KeyboardMap {
    /// Reads a `.kbm` text. Entries missing at the end count as keys without a note.
    ///
    /// # Errors
    /// [`ScaleError`] with the first fault.
    pub fn parse(text: &str) -> Result<Self, ScaleError> {
        let mut lines = lines(text).filter(|(_, l)| !l.is_empty());
        let mut last = 0;
        let mut next = || {
            let found = lines.next();
            last = found.map_or(last + 1, |(number, _)| number);
            (last, found.map_or("", |(_, l)| word(l)))
        };
        let mut whole = |low: i64, high: i64| {
            let (number, word) = next();
            word.parse::<i64>()
                .ok()
                .filter(|v| (low..=high).contains(v))
                .ok_or(ScaleError::BadMapLine(number))
        };
        let key = |v: i64| i32::try_from(v).unwrap_or(0);
        let size = usize::try_from(whole(0, 1024)?).unwrap_or(0);
        let first = key(whole(0, 127)?);
        let end = key(whole(0, 127)?);
        let middle = key(whole(0, 127)?);
        let reference = key(whole(0, 127)?);
        let (number, hz) = next();
        let reference_hz = hz
            .parse::<f64>()
            .ok()
            .filter(|hz| (1.0..=100_000.0).contains(hz))
            .ok_or(ScaleError::BadMapLine(number))?;
        let (number, repeat) = next();
        let repeat_degree = match repeat {
            // Old maps of size 0 leave it out.
            "" if size == 0 => 0,
            text => text
                .parse::<i64>()
                .ok()
                .filter(|d| (0..=1024).contains(d))
                .ok_or(ScaleError::BadMapLine(number))?,
        };
        let mut degrees = Vec::with_capacity(size);
        for _ in 0..size {
            let (number, entry) = next();
            degrees.push(match entry {
                "" | "x" | "X" => None,
                text => Some(
                    text.parse::<i64>()
                        .ok()
                        .filter(|d| (-1024..=1024).contains(d))
                        .ok_or(ScaleError::BadMapLine(number))?,
                ),
            });
        }
        Ok(Self {
            range: (first, end),
            middle,
            reference,
            reference_hz,
            repeat_degree,
            degrees,
        })
    }

    /// The scale degree of `key`; `None` for a key without a note.
    fn degree(&self, key: i32, scale: &Scale) -> Option<i64> {
        let steps = i64::from(key) - i64::from(self.middle);
        let Ok(size @ 1..) = i64::try_from(self.degrees.len()) else {
            return Some(steps);
        };
        let entry = usize::try_from(steps.rem_euclid(size)).ok()?;
        let own = self.degrees.get(entry).copied().flatten()?;
        let repeat = if self.repeat_degree == 0 {
            i64::try_from(scale.len()).unwrap_or(1)
        } else {
            self.repeat_degree
        };
        Some(own + steps.div_euclid(size) * repeat)
    }
}

/// What a player adds to each key's pitch, in cents from twelve-tone equal temperament.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TuningTable {
    cents: [f32; KEYS],
    /// Bit `k`: key `k` has a note.
    sounding: u128,
}

impl Default for TuningTable {
    /// Twelve-tone equal temperament: nothing is added.
    fn default() -> Self {
        Self {
            cents: [0.0; KEYS],
            sounding: u128::MAX,
        }
    }
}

impl TuningTable {
    /// The table of `scale` on the keys of `map`.
    ///
    /// # Errors
    /// [`ScaleError::NoReference`] when the map gives its reference key no note.
    pub fn new(scale: &Scale, map: &KeyboardMap) -> Result<Self, ScaleError> {
        let base = map
            .degree(map.reference, scale)
            .map(|d| scale.degree_cents(d))
            .ok_or(ScaleError::NoReference)?;
        let reference = 1200.0 * (map.reference_hz / equal_hz(0.0)).log2();
        let mut table = Self::default();
        for (key, cents) in (0_i32..).zip(&mut table.cents) {
            if key < map.range.0 || key > map.range.1 {
                continue;
            }
            match map.degree(key, scale) {
                Some(degree) => {
                    let pitch = reference + scale.degree_cents(degree) - base;
                    #[allow(
                        clippy::cast_possible_truncation,
                        reason = "cents within the range a file may give, far below f32's limit"
                    )]
                    let offset = (pitch - f64::from(key) * 100.0) as f32;
                    // Rounding of the logarithm is no retuning.
                    *cents = if offset.abs() < 1.0e-3 { 0.0 } else { offset };
                }
                None => table.sounding &= !(1 << key),
            }
        }
        Ok(table)
    }

    /// The table of a `.scl` text and, when there is one, a `.kbm` text.
    ///
    /// # Errors
    /// [`ScaleError`] with the first fault.
    pub fn from_texts(scl: &str, kbm: Option<&str>) -> Result<Self, ScaleError> {
        let map = kbm.map(KeyboardMap::parse).transpose()?.unwrap_or_default();
        Self::new(&Scale::parse(scl)?, &map)
    }

    /// Cents to add to `key` (0 for a key past 127).
    #[must_use]
    #[inline]
    pub fn cents(&self, key: u8) -> f32 {
        self.cents.get(usize::from(key)).copied().unwrap_or(0.0)
    }

    /// Whether the keyboard map gives `key` a note.
    #[must_use]
    #[inline]
    pub fn sounds(&self, key: u8) -> bool {
        key < 128 && self.sounding >> key & 1 == 1
    }

    /// Whether every key plays its twelve-tone equal pitch.
    #[must_use]
    pub fn is_equal(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;

    const TWELVE: &str = "! 12.scl\n!\nTwelve equal\n 12\n!\n100.0\n200.\n300.0\n400.0\n500.0\n600.0\n700.0\n800.0\n900.0\n1000.0\n1100.0\n2/1\n";

    fn nineteen() -> String {
        let mut text = "19-tone equal\n19\n".to_owned();
        for i in 1..=19 {
            text += &format!("{:.6}\n", 1200.0 * f64::from(i) / 19.0);
        }
        text
    }

    /// The frequency `key` sounds at, in cents above key 0 of equal temperament.
    fn pitch(t: &TuningTable, key: u8) -> f64 {
        f64::from(key) * 100.0 + f64::from(t.cents(key))
    }

    #[test]
    fn twelve_tone_equal_changes_nothing() {
        let t = TuningTable::from_texts(TWELVE, None).unwrap();
        assert!(t.is_equal());
        assert!((0..128).all(|k| t.sounds(k) && t.cents(k) == 0.0));
        assert!(!t.sounds(200));
        assert_eq!(t.cents(200), 0.0);
    }

    #[test]
    fn nineteen_tones_step_evenly_from_key_60() {
        let t = TuningTable::from_texts(&nineteen(), None).unwrap();
        assert_eq!(t.cents(60), 0.0);
        for key in 1..128 {
            let step = pitch(&t, key) - pitch(&t, key - 1);
            assert!((step - 1200.0 / 19.0).abs() < 0.01, "{key}: {step}");
        }
        assert!((pitch(&t, 79) - 7200.0).abs() < 0.01, "19 keys an octave");
    }

    #[test]
    fn a_scale_may_repeat_at_another_interval_than_the_octave() {
        // Three pure steps that repeat at the twelfth (3/1).
        let t = TuningTable::from_texts("Twelfths\n3\n7/5 a comment\n9 / 5\n3\n", None).unwrap();
        let twelfth = 1200.0 * 3.0_f64.log2();
        for (key, cents) in [
            (60, 0.0),
            (61, 1200.0 * (7.0_f64 / 5.0).log2()),
            (62, 1200.0 * (9.0_f64 / 5.0).log2()),
            (63, twelfth),
            (57, -twelfth),
            (59, 1200.0 * (9.0_f64 / 5.0).log2() - twelfth),
        ] {
            let got = pitch(&t, key) - 6000.0;
            assert!((got - cents).abs() < 0.01, "{key}: {got} {cents}");
        }
    }

    #[test]
    fn a_keyboard_map_places_the_scale_and_leaves_keys_out() {
        // The scale's seven notes on the white keys, A = 432 Hz, only keys 21 to 108.
        let just = "Just major\n7\n9/8\n5/4\n4/3\n3/2\n5/3\n15/8\n2/1\n";
        let map =
            "! white keys\n12\n21\n108\n60\n69\n432.0\n7\n0\nx\n1\nx\n2\n3\nx\n4\nx\n5\nx\n6\n";
        let t = TuningTable::from_texts(just, Some(map)).unwrap();
        let a = 1200.0 * (432.0 / equal_hz(0.0)).log2();
        assert!((pitch(&t, 69) - a).abs() < 0.01);
        let c = pitch(&t, 60);
        assert!((a - c - 1200.0 * (5.0_f64 / 3.0).log2()).abs() < 0.01);
        assert!((pitch(&t, 72) - c - 1200.0).abs() < 0.01);
        assert!((pitch(&t, 59) - (c - 1200.0 + 1200.0 * (15.0_f64 / 8.0).log2())).abs() < 0.01);
        assert!(!t.sounds(61) && t.sounds(60));
        assert!(t.sounds(13) && t.cents(12) == 0.0, "outside the range");
        // The reference key must have a note.
        let bad = map.replace("\n69\n", "\n70\n");
        assert_eq!(
            TuningTable::from_texts(just, Some(&bad)),
            Err(ScaleError::NoReference)
        );
    }

    #[test]
    fn a_map_of_size_zero_and_missing_entries_are_read() {
        let zero = KeyboardMap::parse("0\n0\n127\n60\n69\n440.0\n").unwrap();
        let t = TuningTable::new(&Scale::parse(TWELVE).unwrap(), &zero).unwrap();
        assert!(t.is_equal());
        let short = KeyboardMap::parse("3\n0\n127\n60\n60\n261.6\n12\n0\n4\n").unwrap();
        assert_eq!(short.degrees, [Some(0), Some(4), None]);
    }

    #[test]
    fn bad_files_give_a_plain_message() {
        for (text, error) in [
            ("", ScaleError::BadCount),
            ("name only", ScaleError::BadCount),
            ("n\nmany\n", ScaleError::BadCount),
            ("n\n-3\n", ScaleError::BadCount),
            ("n\n99999999999\n", ScaleError::BadCount),
            ("n\n3\n100.0\n200.0\n", ScaleError::TooShort(3)),
            ("n\n2\nabc\n2/1\n", ScaleError::BadPitch(3)),
            ("n\n1\n3/0\n", ScaleError::BadPitch(3)),
            ("n\n1\n-3/2\n", ScaleError::BadPitch(3)),
            ("n\n1\nnan.\n", ScaleError::BadPitch(3)),
            ("n\n1\n9999999.0\n", ScaleError::BadPitch(3)),
            ("n\n2\n100.0\n0.0\n", ScaleError::BadPeriod),
        ] {
            assert_eq!(Scale::parse(text), Err(error), "{text:?}");
        }
        assert_eq!(
            ScaleError::BadPitch(3).to_string(),
            "Line 3 is not a pitch."
        );
        for (text, line) in [
            ("", 1),
            ("12\n0\n200\n", 3),
            ("0\n0\n127\n60\n69\nloud\n", 6),
            ("1\n0\n127\n60\n69\n440\n12\nq\n", 8),
        ] {
            assert_eq!(
                KeyboardMap::parse(text),
                Err(ScaleError::BadMapLine(line)),
                "{text:?}"
            );
        }
    }

    #[test]
    fn old_and_new_text_files_are_decoded() {
        assert_eq!(decode_text(b"\xef\xbb\xbfgr\xc3\xbcn"), "grün");
        assert_eq!(decode_text(b"gr\xfcn"), "grün");
        // One note only: the format allows a scale of no listed notes.
        let one = Scale::parse("\n0\n").unwrap();
        assert_eq!(
            (one.len(), one.period(), one.name.as_str()),
            (1, 1200.0, "")
        );
        assert!(!one.is_empty());
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        for _ in 0..3000 {
            let bytes: Vec<u8> = (0..60)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    b"0123456789./x!\n\n\n -e\xff"[(seed % 21) as usize]
                })
                .collect();
            let text = decode_text(&bytes);
            let _ = TuningTable::from_texts(&text, Some(&text));
            let _ = TuningTable::from_texts(TWELVE, Some(&text));
        }
    }
}
