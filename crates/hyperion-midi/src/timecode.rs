//! SMPTE frame rates and time code arithmetic shared by MMC and MTC.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "time code fields are small, range-limited integers derived from floored f64 values"
)]

/// MTC / MMC frame rate. The two-bit code is the one used on the wire (`rr` in the hours byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameRate {
    /// 24 fps (film).
    Fps24,
    /// 25 fps (PAL).
    Fps25,
    /// 29.97 fps drop frame (NTSC).
    Fps2997Drop,
    /// 30 fps non-drop.
    Fps30,
}

impl FrameRate {
    /// Wire code 0..=3.
    pub const fn code(self) -> u8 {
        match self {
            Self::Fps24 => 0,
            Self::Fps25 => 1,
            Self::Fps2997Drop => 2,
            Self::Fps30 => 3,
        }
    }

    /// From the two-bit wire code (higher bits are ignored).
    pub const fn from_code(code: u8) -> Self {
        match code & 3 {
            0 => Self::Fps24,
            1 => Self::Fps25,
            2 => Self::Fps2997Drop,
            _ => Self::Fps30,
        }
    }

    /// Exact frames per second.
    pub fn fps(self) -> f64 {
        match self {
            Self::Fps24 => 24.0,
            Self::Fps25 => 25.0,
            Self::Fps2997Drop => 30_000.0 / 1001.0,
            Self::Fps30 => 30.0,
        }
    }

    /// Frame numbering base (frames per displayed second).
    pub const fn nominal_fps(self) -> u32 {
        match self {
            Self::Fps24 => 24,
            Self::Fps25 => 25,
            Self::Fps2997Drop | Self::Fps30 => 30,
        }
    }
}

/// A time code value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timecode {
    /// Hours 0..=23.
    pub hours: u8,
    /// Minutes 0..=59.
    pub minutes: u8,
    /// Seconds 0..=59.
    pub seconds: u8,
    /// Frames within the second.
    pub frames: u8,
    /// Frame rate.
    pub rate: FrameRate,
}

impl Timecode {
    /// Time code displayed at `seconds` (floor to the frame). Drop-frame numbering skips frame
    /// numbers 0 and 1 at the start of every minute except every tenth minute.
    pub fn from_seconds(seconds: f64, rate: FrameRate) -> Self {
        let seconds = seconds.max(0.0);
        // Nudge by a tiny epsilon so that exact frame boundaries do not floor to the frame before.
        let total_frames = (seconds * rate.fps() + 1e-6).floor() as u64;
        Self::from_frame_count(total_frames, rate)
    }

    /// Time code of the `total_frames`-th real frame.
    pub fn from_frame_count(total_frames: u64, rate: FrameRate) -> Self {
        let nominal = u64::from(rate.nominal_fps());
        let mut n = total_frames;
        if rate == FrameRate::Fps2997Drop {
            // 17982 real frames per 10 minutes, 1798 per drop minute.
            let d = n / 17_982;
            let m = n % 17_982;
            n += 18 * d + if m > 1 { 2 * ((m - 2) / 1_798) } else { 0 };
        }
        let frames = (n % nominal) as u8;
        let secs = n / nominal;
        Self {
            hours: ((secs / 3600) % 24) as u8,
            minutes: ((secs / 60) % 60) as u8,
            seconds: (secs % 60) as u8,
            frames,
            rate,
        }
    }

    /// Real frame count of this time code (inverse of [`from_frame_count`](Self::from_frame_count)).
    pub fn frame_count(&self) -> u64 {
        let nominal = u64::from(self.rate.nominal_fps());
        let total_minutes = u64::from(self.hours) * 60 + u64::from(self.minutes);
        let mut n =
            ((total_minutes * 60) + u64::from(self.seconds)) * nominal + u64::from(self.frames);
        if self.rate == FrameRate::Fps2997Drop {
            n -= 2 * (total_minutes - total_minutes / 10);
        }
        n
    }

    /// Position in seconds.
    pub fn to_seconds(&self) -> f64 {
        self.frame_count() as f64 / self.rate.fps()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_drop_rates_floor_to_frames() {
        let tc = Timecode::from_seconds(3723.5, FrameRate::Fps25);
        assert_eq!((tc.hours, tc.minutes, tc.seconds, tc.frames), (1, 2, 3, 12));
        assert!((tc.to_seconds() - 3723.48).abs() < 0.04 + 1e-9);
        let tc = Timecode::from_seconds(1.0, FrameRate::Fps30);
        assert_eq!((tc.seconds, tc.frames), (1, 0));
    }

    #[test]
    fn drop_frame_skips_two_frames_each_minute_but_not_every_tenth() {
        // Frame 1800 (real) is the first frame of minute 1: displayed as 00:01:00;02.
        let tc = Timecode::from_frame_count(1800, FrameRate::Fps2997Drop);
        assert_eq!((tc.minutes, tc.seconds, tc.frames), (1, 0, 2));
        // The last frame of minute 0 is 00:00:59;29 (real frame 1799).
        let tc = Timecode::from_frame_count(1799, FrameRate::Fps2997Drop);
        assert_eq!((tc.minutes, tc.seconds, tc.frames), (0, 59, 29));
        // Ten minutes = 17982 real frames: 00:10:00;00 (no drop at the tenth minute).
        let tc = Timecode::from_frame_count(17_982, FrameRate::Fps2997Drop);
        assert_eq!((tc.minutes, tc.seconds, tc.frames), (10, 0, 0));
    }

    #[test]
    fn frame_count_round_trips_for_every_rate() {
        for rate in [
            FrameRate::Fps24,
            FrameRate::Fps25,
            FrameRate::Fps2997Drop,
            FrameRate::Fps30,
        ] {
            for n in (0..400_000u64).step_by(97) {
                assert_eq!(
                    Timecode::from_frame_count(n, rate).frame_count(),
                    n,
                    "{rate:?} {n}"
                );
            }
        }
    }

    #[test]
    fn wire_codes() {
        for c in 0..4 {
            assert_eq!(FrameRate::from_code(c).code(), c);
        }
        assert_eq!(FrameRate::from_code(0b110), FrameRate::Fps2997Drop);
    }
}
