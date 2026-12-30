//! Platform-independent WASAPI decisions: modes, candidate formats, channel masks, period lists
//! and time-unit conversions. Compiled on every platform so it is unit-tested everywhere.

use crate::ShareMode;
use crate::convert::{SampleFormat, SampleType};

/// WASAPI stream modes. The names are the legacy device-type names stored in
/// `audio_settings.xml`, so saved settings keep working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WasapiMode {
    /// Shared mode through the system mixer, one engine period per callback, other sample rates
    /// resampled by Windows. Legacy type name "Windows Audio".
    Shared,
    /// Exclusive event-driven mode, period sizes chosen by the application.
    /// Legacy type name "Windows Audio (Exclusive Mode)".
    Exclusive,
    /// Shared mode with `IAudioClient3` engine periods below 10 ms (Windows 10+, needs a driver
    /// that supports it). Legacy type name "Windows Audio (Low Latency Mode)".
    LowLatency,
}

impl WasapiMode {
    /// Every mode, in the legacy device-type order.
    pub const ALL: [Self; 3] = [Self::Shared, Self::Exclusive, Self::LowLatency];

    /// Device-type name as stored in `audio_settings.xml`.
    pub const fn type_name(self) -> &'static str {
        match self {
            Self::Shared => "Windows Audio",
            Self::Exclusive => "Windows Audio (Exclusive Mode)",
            Self::LowLatency => "Windows Audio (Low Latency Mode)",
        }
    }

    /// Parses a stored device-type name.
    pub fn from_type_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.type_name() == name)
    }

    /// Sharing mode a [`crate::StreamConfig`] for this mode carries.
    pub const fn share_mode(self) -> ShareMode {
        match self {
            Self::Exclusive => ShareMode::Exclusive,
            Self::Shared | Self::LowLatency => ShareMode::Shared,
        }
    }

    /// `true` for exclusive mode.
    pub const fn is_exclusive(self) -> bool {
        matches!(self, Self::Exclusive)
    }

    /// `true` when Windows resamples a requested rate that differs from the mix format
    /// (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`; plain shared mode only, as before).
    pub const fn converts_sample_rate(self) -> bool {
        matches!(self, Self::Shared)
    }
}

/// A PCM or IEEE-float wave format, independent of the Windows structures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WaveFormat {
    /// Interleaved channels per frame.
    pub channels: u16,
    /// Frames per second.
    pub sample_rate: u32,
    /// Bits per sample container (`wBitsPerSample`).
    pub container_bits: u16,
    /// Significant bits (`wValidBitsPerSample`), left-justified in the container.
    pub valid_bits: u16,
    /// IEEE float instead of integer PCM.
    pub float: bool,
    /// Speaker positions (`dwChannelMask`), 0 = unspecified.
    pub channel_mask: u32,
}

impl WaveFormat {
    /// Bytes per frame (`nBlockAlign`).
    pub const fn block_align(&self) -> u32 {
        self.channels as u32 * (self.container_bits as u32 / 8)
    }

    /// Bytes per second (`nAvgBytesPerSec`).
    pub const fn bytes_per_second(&self) -> u32 {
        self.sample_rate.saturating_mul(self.block_align())
    }

    /// Whether the format must be described with `WAVEFORMATEXTENSIBLE` rather than a plain
    /// `WAVEFORMATEX` (more than two channels, more than 16 bits, padding bits or float).
    pub const fn needs_extensible(&self) -> bool {
        self.channels > 2
            || self.container_bits > 16
            || self.valid_bits != self.container_bits
            || self.float
    }

    /// The buffer sample format, or `None` when the encoding is not supported. Left-justified
    /// 20/24-in-32 formats decode as 32-bit integers (the device ignores the padding bits), as the
    /// legacy engine did.
    pub const fn sample_format(&self) -> Option<SampleFormat> {
        let sample_type = match (self.float, self.container_bits) {
            (true, 32) => SampleType::F32,
            (true, 64) => SampleType::F64,
            (false, 16) => SampleType::I16,
            (false, 24) => SampleType::I24,
            (false, 32) => SampleType::I32,
            _ => return None,
        };
        if self.valid_bits == 0 || self.valid_bits > self.container_bits {
            return None;
        }
        Some(SampleFormat::le(sample_type))
    }
}

/// One encoding to try when negotiating an exclusive-mode format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleCandidate {
    /// IEEE float.
    pub float: bool,
    /// Significant bits.
    pub valid_bits: u16,
    /// Container bits.
    pub container_bits: u16,
}

impl SampleCandidate {
    const fn new(float: bool, valid_bits: u16, container_bits: u16) -> Self {
        Self {
            float,
            valid_bits,
            container_bits,
        }
    }

    /// The encoding of `format`.
    pub const fn of(format: &WaveFormat) -> Self {
        Self::new(format.float, format.valid_bits, format.container_bits)
    }
}

/// The encodings we offer a device in exclusive mode, after the device's own mix format.
///
/// The engine renders 32-bit float, so float needs no conversion and comes first. Next the
/// integer layouts by how much of a float sample they keep: 24 valid bits in a 32-bit container,
/// packed 24-bit, full 32-bit integer, then 16-bit as the layout every device runs.
/// `WAVEFORMATEXTENSIBLE` describes all of them with `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` or
/// `KSDATAFORMAT_SUBTYPE_PCM` (Microsoft, "WAVEFORMATEXTENSIBLE structure"). Rarer layouts (for
/// example 20 valid bits) are tried only when the device's mix format uses them, because
/// [`encodings_to_try`] puts the mix encoding first.
pub const ENCODING_PREFERENCE: [SampleCandidate; 5] = [
    SampleCandidate::new(true, 32, 32),
    SampleCandidate::new(false, 24, 32),
    SampleCandidate::new(false, 24, 24),
    SampleCandidate::new(false, 32, 32),
    SampleCandidate::new(false, 16, 16),
];

/// The encodings to try for exclusive mode: the mix format's own encoding first when the engine
/// can use it (the device is known to run it), then [`ENCODING_PREFERENCE`] without repeats.
pub fn encodings_to_try(mix: &WaveFormat) -> Vec<SampleCandidate> {
    let mut order = Vec::with_capacity(ENCODING_PREFERENCE.len() + 1);
    if mix.sample_format().is_some() {
        order.push(SampleCandidate::of(mix));
    }
    for candidate in ENCODING_PREFERENCE {
        if !order.contains(&candidate) {
            order.push(candidate);
        }
    }
    order
}

/// Mask with the lowest `channels` speaker bits set.
pub const fn lowest_bits_mask(channels: u16) -> u32 {
    if channels >= 32 {
        u32::MAX
    } else {
        (1u32 << channels) - 1
    }
}

/// Speaker positions for `channels` channels: Microsoft's named layouts (`KSAUDIO_SPEAKER_MONO`,
/// `_STEREO`, `_QUAD`, `_5POINT1`, `_7POINT1_SURROUND` in `ksmedia.h`) where one exists for the
/// count, otherwise the first positions of the standard order ([`lowest_bits_mask`]).
pub const fn speaker_mask(channels: u16) -> u32 {
    match channels {
        1 => 0x4,
        2 => 0x3,
        4 => 0x33,
        6 => 0x3F,
        8 => 0x63F,
        _ => lowest_bits_mask(channels),
    }
}

/// Exclusive-mode formats to try, in order, for opening at least `channels` channels at
/// `sample_rate`. The device's own channel count comes first when it is in range (the device is
/// known to run that layout, with the mix format's speaker mask); then the other counts from
/// `channels` up to `max_channels`, each with [`speaker_mask`]. For each count the encodings of
/// [`encodings_to_try`].
pub fn exclusive_candidates(
    channels: u16,
    max_channels: u16,
    sample_rate: u32,
    mix: &WaveFormat,
) -> impl Iterator<Item = WaveFormat> + use<> {
    let encodings = encodings_to_try(mix);
    let (mix_channels, mix_mask) = (mix.channels, mix.channel_mask);
    let range = channels.max(1)..=max_channels.max(channels);
    let mix_first = range.contains(&mix_channels).then_some(mix_channels);
    let counts = mix_first
        .into_iter()
        .chain(range.filter(move |&count| Some(count) != mix_first));
    counts.flat_map(move |count| {
        let channel_mask = if count == mix_channels {
            mix_mask
        } else {
            speaker_mask(count)
        };
        encodings
            .clone()
            .into_iter()
            .map(move |encoding| WaveFormat {
                channels: count,
                sample_rate,
                container_bits: encoding.container_bits,
                valid_bits: encoding.valid_bits,
                float: encoding.float,
                channel_mask,
            })
    })
}

/// Device channels a stream has to open for the active channel indices: all channels up to the
/// highest active one (WASAPI streams are interleaved and always start at channel 0).
pub fn channels_to_open(active: &[u16]) -> u16 {
    active
        .iter()
        .max()
        .map_or(0, |&highest| highest.saturating_add(1))
}

/// Sample rates asked of an exclusive-mode device during enumeration, ascending; a rate is listed
/// when the device accepts it (`IsFormatSupported`). Three families of rates that converters and
/// interfaces actually run at:
/// * speech and broadcast: 8 kHz (ITU-T G.711 telephony), 16 kHz (G.722 wideband speech) and
///   32 kHz (DAB, DV and NICAM audio);
/// * the CD family, 44.1 kHz (IEC 60908) halved down to 11.025 kHz and doubled up to 705.6 kHz
///   (88.2 and 176.4 kHz high-resolution masters, 352.8 kHz DXD, 705.6 kHz converters);
/// * the professional family, 48 kHz (AES5) doubled up to 768 kHz (96 and 192 kHz in AES5,
///   384 and 768 kHz on current USB interfaces).
pub const PROBE_SAMPLE_RATES: [u32; 15] = [
    8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
    352_800, 384_000, 705_600, 768_000,
];

/// [`PROBE_SAMPLE_RATES`] as a list.
pub fn probe_sample_rates() -> Vec<u32> {
    PROBE_SAMPLE_RATES.to_vec()
}

/// 100-ns units (`REFERENCE_TIME`) to frames, rounded to nearest.
pub fn hns_to_frames(hns: i64, sample_rate: u32) -> u32 {
    let frames = (hns as f64 * f64::from(sample_rate) * 1e-7).round();
    // Saturating float-to-int conversion; negative durations become 0.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let frames = frames as u32;
    frames
}

/// Frames to 100-ns units, rounded half up (the conversion Microsoft documents for the
/// exclusive-mode buffer alignment flow).
pub fn frames_to_hns(frames: u32, sample_rate: u32) -> i64 {
    if sample_rate == 0 {
        return 0;
    }
    let hns = f64::from(frames) * 10_000_000.0 / f64::from(sample_rate) + 0.5;
    #[allow(clippy::cast_possible_truncation)]
    let hns = hns as i64;
    hns
}

/// Exclusive-mode buffer duration for a requested period: the requested size, but never below
/// the device's minimum period.
pub fn exclusive_period_hns(requested_frames: u32, sample_rate: u32, min_period_hns: i64) -> i64 {
    frames_to_hns(requested_frames, sample_rate).max(min_period_hns)
}

/// How the latency reported for one direction is built from `IAudioClient::GetStreamLatency`.
///
/// What Microsoft documents (learn.microsoft.com, checked 2026-11-15):
/// * `IAudioClient::GetStreamLatency`: "retrieves the maximum latency for the current stream";
///   "The value will not change for the lifetime of the IAudioClient object"; "Rendering clients
///   can use this latency value to compute the minimum amount of data that they can write during
///   any single processing pass."
/// * `IAudioClient::Initialize` remarks: an event-driven exclusive stream gets two buffers of
///   `hnsBufferDuration` each ("ping-ponging"), and "the latency for an event-driven,
///   exclusive-mode stream depends directly on the buffer size". For the other modes, "the
///   latency through the buffer is determined solely by the separation between the client's
///   write pointer and the engine's read pointer" (capture: the engine's write pointer and the
///   client's read pointer).
///
/// Neither page says whether the stream latency includes the client's own period, for shared or
/// for exclusive mode. So the documentation does not settle it, and the default stays the legacy
/// rule. On one tested device an exclusive stream reported a stream latency equal to its period
/// (132 frames at 132, 1024 at 1024), which hints that the period is already inside it; the
/// loopback probe (`latency::ProbeReport::excess_frames_under`, `examples/latency_probe.rs`)
/// decides which rule matches the hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LatencyRule {
    /// Stream latency plus one period of buffering: the legacy rule and the default.
    #[default]
    StreamLatencyPlusPeriod,
    /// Stream latency alone, for drivers whose stream latency already holds the period.
    StreamLatencyOnly,
}

impl LatencyRule {
    /// Both rules, default first.
    pub const ALL: [Self; 2] = [Self::StreamLatencyPlusPeriod, Self::StreamLatencyOnly];

    /// Frames this rule adds on top of the stream latency for a stream with `period_frames`.
    pub const fn period_term(self, period_frames: u32) -> u32 {
        match self {
            Self::StreamLatencyPlusPeriod => period_frames,
            Self::StreamLatencyOnly => 0,
        }
    }

    /// Latency reported for one direction from the stream latency in frames.
    pub const fn total(self, stream_latency_frames: u32, period_frames: u32) -> u32 {
        stream_latency_frames.saturating_add(self.period_term(period_frames))
    }

    /// Short name for tool output.
    pub const fn name(self) -> &'static str {
        match self {
            Self::StreamLatencyPlusPeriod => "stream+period",
            Self::StreamLatencyOnly => "stream only",
        }
    }
}

/// Latency reported for one direction under `rule`: the stream latency the driver reports
/// (100-ns units) converted to frames, plus the rule's period term.
pub fn reported_latency(
    rule: LatencyRule,
    stream_latency_hns: i64,
    sample_rate: u32,
    buffer_frames: u32,
) -> u32 {
    rule.total(
        hns_to_frames(stream_latency_hns, sample_rate),
        buffer_frames,
    )
}

/// Step of the exclusive-mode period list up to [`EXCLUSIVE_STEP_LIMIT`], in frames. Microsoft's
/// exclusive-mode notes (`IAudioClient::Initialize`, `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`) give
/// 128-byte alignment as the HD Audio requirement; 32 frames of a 32-bit sample are 128 bytes per
/// channel, so every stepped size is aligned for 32-bit containers. Other containers are aligned
/// when the stream opens.
pub const EXCLUSIVE_STEP_FRAMES: u32 = 32;
/// Largest size listed in [`EXCLUSIVE_STEP_FRAMES`] steps (about 11 ms at 48 kHz): below it a
/// 32-frame change is a noticeable latency change, above it a coarse choice is enough.
pub const EXCLUSIVE_STEP_LIMIT: u32 = 512;
/// Largest exclusive-mode size listed.
pub const EXCLUSIVE_MAX_FRAMES: u32 = 4096;

/// Exclusive-mode period list from the device's own periods (`IAudioClient::GetDevicePeriod`,
/// converted to frames): the minimum and default periods; every multiple of
/// [`EXCLUSIVE_STEP_FRAMES`] from the minimum up to [`EXCLUSIVE_STEP_LIMIT`]; above that the
/// powers of two and the sizes halfway between them on a log scale (1.5 times a power of two:
/// 768, 1536, 3072) up to [`EXCLUSIVE_MAX_FRAMES`]. Nothing below the minimum period; sorted,
/// without repeats. A saved size that is not listed opens at the nearest listed one
/// (`manager::select::choose_buffer_size`).
pub fn exclusive_buffer_sizes(default_frames: u32, min_frames: u32) -> Vec<u32> {
    let floor = min_frames.max(1);
    let stepped = (floor.div_ceil(EXCLUSIVE_STEP_FRAMES)..)
        .map(|k| k * EXCLUSIVE_STEP_FRAMES)
        .take_while(|&size| size <= EXCLUSIVE_STEP_LIMIT);
    let coarse = (0..u32::BITS)
        .map(|shift| 1u32 << shift)
        .flat_map(|power| [power, power + power / 2])
        .filter(|&size| size > EXCLUSIVE_STEP_LIMIT && size <= EXCLUSIVE_MAX_FRAMES);
    let sizes = [min_frames, default_frames.max(min_frames)]
        .into_iter()
        .chain(stepped)
        .chain(coarse.filter(|&size| size >= floor))
        .collect();
    finish_sizes(sizes)
}

/// Low-latency shared-mode period list from `IAudioClient3::GetSharedModeEnginePeriod`: the
/// default period, the minimum and every minimum + k × fundamental up to the maximum.
pub fn low_latency_buffer_sizes(
    default_frames: u32,
    fundamental_frames: u32,
    min_frames: u32,
    max_frames: u32,
) -> Vec<u32> {
    let mut sizes = vec![default_frames, min_frames];
    if fundamental_frames > 0 {
        let mut size = min_frames;
        while let Some(next) = size.checked_add(fundamental_frames) {
            if next > max_frames {
                break;
            }
            sizes.push(next);
            size = next;
        }
    }
    finish_sizes(sizes)
}

/// `true` when `frames` is a valid low-latency period.
pub fn is_low_latency_period(
    frames: u32,
    fundamental_frames: u32,
    min_frames: u32,
    max_frames: u32,
) -> bool {
    frames >= min_frames
        && frames <= max_frames
        && fundamental_frames > 0
        && (frames - min_frames).is_multiple_of(fundamental_frames)
}

fn finish_sizes(mut sizes: Vec<u32>) -> Vec<u32> {
    sizes.retain(|&s| s > 0);
    sizes.sort_unstable();
    sizes.dedup();
    sizes
}

/// Ring capacity (frames) between capture packets and callback periods: room for the larger of
/// the device buffer and the period, four times over, so packet and period sizes can disagree
/// without dropping input.
pub fn input_ring_frames(period_frames: u32, device_buffer_frames: u32) -> usize {
    let unit = period_frames.max(device_buffer_frames).max(1) as usize;
    unit.saturating_mul(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_names_round_trip_and_match_the_legacy_strings() {
        assert_eq!(WasapiMode::Shared.type_name(), "Windows Audio");
        assert_eq!(
            WasapiMode::Exclusive.type_name(),
            "Windows Audio (Exclusive Mode)"
        );
        assert_eq!(
            WasapiMode::LowLatency.type_name(),
            "Windows Audio (Low Latency Mode)"
        );
        for mode in WasapiMode::ALL {
            assert_eq!(WasapiMode::from_type_name(mode.type_name()), Some(mode));
        }
        assert_eq!(WasapiMode::from_type_name("DirectSound"), None);
        assert_eq!(WasapiMode::Exclusive.share_mode(), ShareMode::Exclusive);
        assert_eq!(WasapiMode::LowLatency.share_mode(), ShareMode::Shared);
        assert!(WasapiMode::Shared.converts_sample_rate());
        assert!(!WasapiMode::LowLatency.converts_sample_rate());
    }

    #[test]
    fn wave_formats_map_to_codecs() {
        let base = WaveFormat {
            channels: 2,
            sample_rate: 48_000,
            container_bits: 32,
            valid_bits: 32,
            float: true,
            channel_mask: 3,
        };
        assert_eq!(base.block_align(), 8);
        assert_eq!(base.bytes_per_second(), 384_000);
        assert_eq!(
            base.sample_format(),
            Some(SampleFormat::le(SampleType::F32))
        );
        let i24in32 = WaveFormat {
            float: false,
            valid_bits: 24,
            ..base
        };
        assert_eq!(
            i24in32.sample_format(),
            Some(SampleFormat::le(SampleType::I32))
        );
        assert!(i24in32.needs_extensible());
        let packed24 = WaveFormat {
            float: false,
            container_bits: 24,
            valid_bits: 24,
            ..base
        };
        assert_eq!(packed24.block_align(), 6);
        assert_eq!(
            packed24.sample_format(),
            Some(SampleFormat::le(SampleType::I24))
        );
        let i16 = WaveFormat {
            float: false,
            container_bits: 16,
            valid_bits: 16,
            ..base
        };
        assert!(!i16.needs_extensible());
        assert!(WaveFormat { channels: 6, ..i16 }.needs_extensible());
        let i8 = WaveFormat {
            container_bits: 8,
            valid_bits: 8,
            ..i16
        };
        assert_eq!(i8.sample_format(), None);
        let f64 = WaveFormat {
            container_bits: 64,
            valid_bits: 64,
            ..base
        };
        assert_eq!(f64.sample_format(), Some(SampleFormat::le(SampleType::F64)));
    }

    #[test]
    fn exclusive_candidates_put_the_mix_encoding_first() {
        let mix = WaveFormat {
            channels: 2,
            sample_rate: 48_000,
            container_bits: 32,
            valid_bits: 24,
            float: false,
            channel_mask: 0x3,
        };
        let all: Vec<WaveFormat> = exclusive_candidates(2, 4, 96_000, &mix).collect();
        let n = ENCODING_PREFERENCE.len();
        assert_eq!(all.len(), 3 * n, "mix encoding not repeated");
        let encodings: Vec<SampleCandidate> = all[..n].iter().map(SampleCandidate::of).collect();
        assert_eq!(
            encodings,
            [
                SampleCandidate::new(false, 24, 32),
                SampleCandidate::new(true, 32, 32),
                SampleCandidate::new(false, 24, 24),
                SampleCandidate::new(false, 32, 32),
                SampleCandidate::new(false, 16, 16),
            ]
        );
        assert!(all.iter().all(|f| f.sample_rate == 96_000));
        assert_eq!((all[0].channels, all[0].channel_mask), (2, 0x3), "mix mask");
        assert_eq!((all[n].channels, all[n].channel_mask), (3, 0x7));
        assert_eq!(
            (all[2 * n].channels, all[2 * n].channel_mask),
            (4, 0x33),
            "quad"
        );
        assert_eq!(exclusive_candidates(6, 2, 48_000, &mix).count(), n);

        let float_mix = WaveFormat {
            float: true,
            valid_bits: 32,
            ..mix
        };
        let first: Vec<SampleCandidate> = exclusive_candidates(2, 2, 48_000, &float_mix)
            .map(|f| SampleCandidate::of(&f))
            .collect();
        assert_eq!(
            first, ENCODING_PREFERENCE,
            "float mix: the preference order itself"
        );
        let odd_mix = WaveFormat {
            container_bits: 8,
            valid_bits: 8,
            ..mix
        };
        assert_eq!(
            encodings_to_try(&odd_mix),
            ENCODING_PREFERENCE,
            "unusable mix skipped"
        );
    }

    #[test]
    fn exclusive_candidates_try_the_device_channel_count_first() {
        // A 5.1 device asked for at least 2 channels: its own 6 channels (with its own mask)
        // before the smaller counts, then the larger ones.
        let mix = WaveFormat {
            channels: 6,
            sample_rate: 48_000,
            container_bits: 32,
            valid_bits: 32,
            float: true,
            channel_mask: 0x60F,
        };
        let mut counts: Vec<(u16, u32)> = exclusive_candidates(2, 8, 48_000, &mix)
            .map(|f| (f.channels, f.channel_mask))
            .collect();
        counts.dedup();
        assert_eq!(
            counts,
            [
                (6, 0x60F),
                (2, 0x3),
                (3, 0x7),
                (4, 0x33),
                (5, 0x1F),
                (7, 0x7F),
                (8, 0x63F),
            ]
        );
        // Out of range: the device count is not forced in.
        let mono: Vec<u16> = exclusive_candidates(1, 1, 48_000, &mix)
            .map(|f| f.channels)
            .collect();
        assert!(mono.iter().all(|&c| c == 1));
        assert_eq!(speaker_mask(1), 0x4, "mono is front centre");
    }

    #[test]
    fn twenty_bit_layouts_come_only_from_the_mix_format() {
        let mix = WaveFormat {
            channels: 2,
            sample_rate: 48_000,
            container_bits: 32,
            valid_bits: 20,
            float: false,
            channel_mask: 0x3,
        };
        assert_eq!(
            encodings_to_try(&mix)[0],
            SampleCandidate::new(false, 20, 32)
        );
        let float_mix = WaveFormat {
            float: true,
            valid_bits: 32,
            ..mix
        };
        assert!(
            encodings_to_try(&float_mix)
                .iter()
                .all(|e| e.float || e.valid_bits != 20)
        );
    }

    #[test]
    fn channel_helpers() {
        assert_eq!(channels_to_open(&[]), 0);
        assert_eq!(channels_to_open(&[0, 1]), 2);
        assert_eq!(channels_to_open(&[5, 2]), 6);
        assert_eq!(lowest_bits_mask(0), 0);
        assert_eq!(lowest_bits_mask(2), 3);
        assert_eq!(lowest_bits_mask(32), u32::MAX);
    }

    #[test]
    fn probe_rates_are_the_three_documented_families() {
        let rates = probe_sample_rates();
        assert!(rates.windows(2).all(|w| w[0] < w[1]), "ascending");
        let speech = [8_000u32, 16_000, 32_000];
        let cd = |r: u32| {
            [11_025u32, 22_050, 44_100]
                .iter()
                .any(|&b| r.is_multiple_of(b) && (r / b).is_power_of_two())
        };
        let pro = |r: u32| r.is_multiple_of(48_000) && (r / 48_000).is_power_of_two();
        for r in &rates {
            assert!(
                speech.contains(r) || cd(*r) || pro(*r),
                "{r} is in no family"
            );
        }
        for r in [12_000u32, 24_000, 64_000, 128_000, 256_000, 512_000] {
            assert!(
                !rates.contains(&r),
                "{r} is not a device rate family member"
            );
        }
    }

    #[test]
    fn time_conversions() {
        // 10 ms default period at 48 kHz = 480 frames; 3 ms minimum = 144 frames.
        assert_eq!(hns_to_frames(100_000, 48_000), 480);
        assert_eq!(hns_to_frames(30_000, 48_000), 144);
        assert_eq!(hns_to_frames(26_667, 48_000), 128);
        assert_eq!(hns_to_frames(-5, 48_000), 0);
        // Alignment flow: 441 frames at 44.1 kHz = 10 ms exactly; 64 frames at 48 kHz.
        assert_eq!(frames_to_hns(441, 44_100), 100_000);
        assert_eq!(frames_to_hns(64, 48_000), 13_333);
        assert_eq!(frames_to_hns(128, 48_000), 26_667);
        assert_eq!(frames_to_hns(1, 0), 0);
        for frames in [16, 32, 64, 128, 144, 256, 480, 512, 1024, 2048] {
            for rate in [44_100, 48_000, 96_000, 192_000] {
                assert_eq!(hns_to_frames(frames_to_hns(frames, rate), rate), frames);
            }
        }
        assert_eq!(exclusive_period_hns(32, 48_000, 30_000), 30_000);
        assert_eq!(exclusive_period_hns(256, 48_000, 30_000), 53_333);
        // Default rule: stream latency 10 ms + one 480-frame period.
        assert_eq!(
            reported_latency(LatencyRule::default(), 100_000, 48_000, 480),
            960
        );
        assert_eq!(
            reported_latency(LatencyRule::StreamLatencyOnly, 100_000, 48_000, 480),
            480
        );
    }

    #[test]
    fn the_default_latency_rule_is_the_legacy_one() {
        assert_eq!(LatencyRule::default(), LatencyRule::StreamLatencyPlusPeriod);
        assert_eq!(LatencyRule::ALL[0], LatencyRule::default());
        // Measured exclusive stream: GetStreamLatency = one 132-frame period.
        assert_eq!(LatencyRule::StreamLatencyPlusPeriod.total(132, 132), 264);
        assert_eq!(LatencyRule::StreamLatencyOnly.total(132, 132), 132);
        assert_eq!(
            LatencyRule::StreamLatencyPlusPeriod.total(u32::MAX, 1),
            u32::MAX
        );
    }

    #[test]
    fn exclusive_sizes() {
        let sizes = exclusive_buffer_sizes(480, 144);
        assert_eq!(
            sizes,
            [
                144, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 480, 512, 768, 1024, 1536,
                2048, 3072, 4096
            ]
        );
        let at_44k = exclusive_buffer_sizes(441, 132);
        assert_eq!(at_44k[..3], [132, 160, 192]);
        assert!(at_44k.contains(&441), "default period");
        assert_eq!(at_44k.len(), 20);
        for (default, min) in [
            (480, 144),
            (441, 132),
            (1056, 288),
            (64, 64),
            (960, 96),
            (3, 3),
        ] {
            let ours = exclusive_buffer_sizes(default, min);
            assert!(ours.contains(&min) && ours.contains(&default));
            assert!(ours.iter().all(|&s| s >= min), "nothing below the minimum");
            assert!(ours.windows(2).all(|w| w[0] < w[1]), "sorted, no repeats");
        }
        assert_eq!(exclusive_buffer_sizes(100, 3000), [3000, 3072, 4096]);
        assert_eq!(
            exclusive_buffer_sizes(600, 600),
            [600, 768, 1024, 1536, 2048, 3072, 4096]
        );
    }

    #[test]
    fn low_latency_sizes() {
        // Typical: default 480, fundamental 48, min 48, max 480 at 48 kHz.
        let sizes = low_latency_buffer_sizes(480, 48, 48, 480);
        assert_eq!(sizes, (1..=10).map(|k| 48 * k).collect::<Vec<_>>());
        // A fundamental that does not divide the range stops at the maximum.
        let sizes = low_latency_buffer_sizes(480, 100, 128, 480);
        assert_eq!(sizes, [128, 228, 328, 428, 480]);
        assert_eq!(low_latency_buffer_sizes(480, 0, 480, 480), [480]);
        assert!(is_low_latency_period(144, 48, 48, 480));
        assert!(!is_low_latency_period(100, 48, 48, 480));
        assert!(!is_low_latency_period(528, 48, 48, 480));
        assert!(!is_low_latency_period(48, 0, 48, 480));
    }

    #[test]
    fn ring_capacity() {
        assert_eq!(input_ring_frames(64, 480), 1920);
        assert_eq!(input_ring_frames(512, 480), 2048);
        assert_eq!(input_ring_frames(0, 0), 4);
    }
}
