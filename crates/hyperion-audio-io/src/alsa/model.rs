//! ALSA device and stream model from PCM hints and hardware limits. Platform independent: the
//! Linux layer reads the values (`snd_device_name_hint`, the card list, `snd_pcm_hw_params_*`)
//! and this turns them into a [`DeviceInfo`] and a stream plan, so the rules are tested
//! everywhere. It also holds the stream's pure rules: sample-format order, error classes, which
//! PCMs to link and the poll timeout.

use crate::channel_map::{ChannelSlot, DeviceLayout, channel_infos, map_channels};
use crate::convert::{SampleFormat, SampleType};
use crate::negotiate::{AlsaLimits, AlsaPlan, RateRange, alsa_plan, negotiate_rate, offered_rates};
use crate::{AudioIoError, BackendKind, BufferSizes, DeviceId, DeviceInfo, StreamConfig};

/// Legacy type name in `audio_settings.xml`.
pub const TYPE_NAME: &str = "ALSA";

/// Direction a PCM hint is limited to (`IOID`); `None` in [`PcmHint::direction`] means both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmDirection {
    /// Capture only.
    Input,
    /// Playback only.
    Output,
}

/// One entry of `snd_device_name_hint(-1, "pcm")`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmHint {
    /// `NAME`: what `snd_pcm_open` takes (`hw:CARD=Interface,DEV=0`, `default`, ...).
    pub name: String,
    /// `DESC`: lines of description; the first line is the card, the second the device.
    pub description: String,
    /// `IOID`.
    pub direction: Option<PcmDirection>,
}

impl PcmHint {
    /// `true` for entries worth listing: not the `null` sink and not a plug-in variant that
    /// only re-exposes a hardware device (`surround*`, `iec958`, `dmix`, `dsnoop`, ...). The
    /// `default` PCM stays, it follows the desktop's sound server.
    pub fn is_listed(&self) -> bool {
        const HIDDEN: [&str; 9] = [
            "null",
            "surround",
            "iec958",
            "dmix",
            "dsnoop",
            "front",
            "rear",
            "center_lfe",
            "side",
        ];
        let head = self.name.split(':').next().unwrap_or("");
        !HIDDEN.iter().any(|h| head.starts_with(h))
    }

    /// Display and saved name: the description's lines joined with ", " (card, device), or the
    /// PCM name when there is no description.
    pub fn display_name(&self) -> String {
        let lines: Vec<&str> = self
            .description
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            self.name.clone()
        } else {
            lines.join(", ")
        }
    }

    /// `true` when the hint allows this direction.
    pub fn allows(&self, input: bool) -> bool {
        match self.direction {
            None => true,
            Some(PcmDirection::Input) => input,
            Some(PcmDirection::Output) => !input,
        }
    }
}

/// Hardware limits of one direction of a PCM (read on a briefly opened handle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmCaps {
    /// Fewest channels the PCM opens with.
    pub channels_min: u16,
    /// Most channels.
    pub channels_max: u16,
    /// Rate range (one range for `hw:`; `plughw:`/`default` resample over a wide one).
    pub rates: RateRange,
    /// Period and buffer limits.
    pub limits: AlsaLimits,
}

impl PcmCaps {
    /// Stand-in limits for a PCM another program holds open (`EBUSY` on the probe): stereo at
    /// 44.1 or 48 kHz, so the device stays in the list. Opening it reports
    /// [`AudioIoError::DeviceBusy`] until it is free.
    pub fn busy_placeholder() -> Self {
        Self {
            channels_min: 2,
            channels_max: 2,
            rates: RateRange {
                min: 44_100,
                max: 48_000,
            },
            limits: AlsaLimits {
                period_min: 32,
                period_max: 8_192,
                periods_min: 2,
                periods_max: 32,
                buffer_max: 65_536,
            },
        }
    }
}

/// Result of probing one direction of a PCM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PcmProbe {
    /// The PCM opened; these are its limits.
    Ready(PcmCaps),
    /// Another program holds the PCM (`EBUSY`).
    Busy,
    /// The PCM does not open in this direction.
    Unavailable,
}

impl PcmProbe {
    /// Limits to list the device with: the real ones, or [`PcmCaps::busy_placeholder`].
    pub fn listed_caps(&self) -> Option<PcmCaps> {
        match self {
            Self::Ready(caps) => Some(caps.clone()),
            Self::Busy => Some(PcmCaps::busy_placeholder()),
            Self::Unavailable => None,
        }
    }
}

/// Highest channel count offered, so a PCM that claims thousands (plug-ins) stays usable.
pub const MAX_LISTED_CHANNELS: u16 = 64;

/// The device as the device manager lists it. `input` and `output` are the capabilities of
/// each direction the hint allows and the PCM opened in (`None`: not available).
pub fn device_info(
    hint: &PcmHint,
    input: Option<&PcmCaps>,
    output: Option<&PcmCaps>,
    default_name: &str,
) -> DeviceInfo {
    let input = input.filter(|_| hint.allows(true));
    let output = output.filter(|_| hint.allows(false));
    let channels = |caps: Option<&PcmCaps>| {
        caps.map_or(0, |c| usize::from(c.channels_max.min(MAX_LISTED_CHANNELS)))
    };
    let lead = output.or(input);
    let sample_rates = lead.map_or_else(Vec::new, |c| offered_rates(&[c.rates]));
    let buffer_sizes = lead.map_or(BufferSizes::List(Vec::new()), |c| BufferSizes::Range {
        min: c.limits.period_min,
        max: c.limits.period_max,
        granularity: 1,
        preferred: 512u32.clamp(
            c.limits.period_min,
            c.limits.period_max.max(c.limits.period_min),
        ),
    });
    let default_sample_rate = if sample_rates.contains(&48_000) {
        48_000
    } else {
        sample_rates.first().copied().unwrap_or(0)
    };
    let is_default = hint.name == default_name;
    DeviceInfo {
        id: DeviceId(hint.name.clone()),
        name: hint.display_name(),
        backend: BackendKind::Alsa,
        inputs: channel_infos(channels(input), &[], true),
        outputs: channel_infos(channels(output), &[], false),
        sample_rates,
        buffer_sizes,
        default_sample_rate,
        is_default_input: is_default && input.is_some(),
        is_default_output: is_default && output.is_some(),
        supports_exclusive: false,
        has_control_panel: false,
    }
}

/// Channels to open a PCM with so every active channel exists: one past the highest active
/// channel, at least the PCM's minimum.
pub fn open_channels(active: &[u16], caps: &PcmCaps) -> Result<u16, AudioIoError> {
    let needed = active
        .iter()
        .map(|&c| c.saturating_add(1))
        .max()
        .unwrap_or(0);
    let channels = needed.max(caps.channels_min);
    if channels > caps.channels_max {
        return Err(AudioIoError::InvalidConfig(format!(
            "channel {} is past the PCM's {} channels",
            needed.saturating_sub(1),
            caps.channels_max
        )));
    }
    Ok(channels)
}

/// What to open one direction with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmPlan {
    /// Rate to set.
    pub sample_rate: u32,
    /// Period and ring buffer.
    pub layout: AlsaPlan,
    /// Interleaved channels to open.
    pub channels: u16,
    /// Active channels in callback order.
    pub slots: Vec<ChannelSlot>,
}

/// Plans one direction (`input`: capture) of a stream on a PCM.
pub fn plan_direction(
    config: &StreamConfig,
    caps: &PcmCaps,
    input: bool,
) -> Result<PcmPlan, AudioIoError> {
    let active = if input {
        &config.input_channels
    } else {
        &config.output_channels
    };
    let sample_rate = negotiate_rate(config.sample_rate, &[caps.rates], 48_000)
        .ok_or_else(|| AudioIoError::InvalidConfig("ALSA: no sample rate".into()))?;
    let layout = alsa_plan(config.buffer_frames, &caps.limits)?;
    let channels = open_channels(active, caps)?;
    let slots = map_channels(active, &DeviceLayout::interleaved(channels))?;
    Ok(PcmPlan {
        sample_rate,
        layout,
        channels,
        slots,
    })
}

/// One direction of a stream to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectionPlan {
    /// PCM name to open (the device id).
    pub pcm: String,
    /// Rate, layout and channels.
    pub plan: PcmPlan,
    /// Device channel of each planar callback channel (the active channels in order).
    pub map: Vec<u16>,
}

/// A whole stream to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPlan {
    /// Capture side.
    pub input: Option<DirectionPlan>,
    /// Playback side.
    pub output: Option<DirectionPlan>,
    /// Rate both sides run at.
    pub sample_rate: u32,
    /// Try `snd_pcm_link` (both sides on one card).
    pub link: bool,
}

/// The directions a request uses: a device with active channels. Fails for channels without a
/// device and for a request with no active direction.
pub fn active_directions(config: &StreamConfig) -> Result<(bool, bool), AudioIoError> {
    if config.input_device.is_none() && !config.input_channels.is_empty() {
        return Err(AudioIoError::InvalidConfig(
            "input channels selected without an input device".into(),
        ));
    }
    if config.output_device.is_none() && !config.output_channels.is_empty() {
        return Err(AudioIoError::InvalidConfig(
            "output channels selected without an output device".into(),
        ));
    }
    let input = config.input_device.is_some() && !config.input_channels.is_empty();
    let output = config.output_device.is_some() && !config.output_channels.is_empty();
    if !input && !output {
        return Err(AudioIoError::InvalidConfig(
            "no device with active channels".into(),
        ));
    }
    Ok((input, output))
}

/// Plans a stream from the limits of each direction it uses (`None` for an unused one). Both
/// sides must land on the same rate.
pub fn plan_stream(
    config: &StreamConfig,
    input: Option<&PcmCaps>,
    output: Option<&PcmCaps>,
) -> Result<StreamPlan, AudioIoError> {
    let side =
        |device: &Option<DeviceId>, caps: Option<&PcmCaps>, is_input: bool| match (device, caps) {
            (Some(id), Some(caps)) => {
                let plan = plan_direction(config, caps, is_input)?;
                let map = if is_input {
                    config.input_channels.clone()
                } else {
                    config.output_channels.clone()
                };
                Ok(Some(DirectionPlan {
                    pcm: id.0.clone(),
                    plan,
                    map,
                }))
            }
            _ => Ok::<_, AudioIoError>(None),
        };
    let input = side(&config.input_device, input, true)?;
    let output = side(&config.output_device, output, false)?;
    let sample_rate = match (&input, &output) {
        (Some(i), Some(o)) if i.plan.sample_rate != o.plan.sample_rate => {
            return Err(AudioIoError::InvalidConfig(
                "the input and output devices cannot run at the same rate".into(),
            ));
        }
        (_, Some(o)) => o.plan.sample_rate,
        (Some(i), None) => i.plan.sample_rate,
        (None, None) => return Err(AudioIoError::InvalidConfig("no device".into())),
    };
    let link = match (&input, &output) {
        (Some(i), Some(o)) => same_card(&i.pcm, &o.pcm),
        _ => false,
    };
    Ok(StreamPlan {
        input,
        output,
        sample_rate,
        link,
    })
}

/// The card a PCM name points at: `hw:CARD=PCH,DEV=0` → `PCH`, `plughw:1,0` → `1`,
/// `sysdefault:CARD=PCH` → `PCH`. `None` for names without a card (`default`, `pulse`).
pub fn card_of(pcm: &str) -> Option<&str> {
    let (_, args) = pcm.split_once(':')?;
    let first = args.split(',').next()?.trim();
    let card = first.strip_prefix("CARD=").unwrap_or(first);
    let card = card.trim_matches('"');
    (!card.is_empty() && !card.contains('=')).then_some(card)
}

/// `true` when two PCMs sit on the same card, so their streams can be linked (one start, one
/// clock).
pub fn same_card(a: &str, b: &str) -> bool {
    matches!((card_of(a), card_of(b)), (Some(x), Some(y)) if x == y)
}

/// One PCM device of a card (`snd_ctl_pcm_next_device`, `snd_ctl_pcm_info`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardPcm {
    /// Device number.
    pub device: u32,
    /// Device name from `snd_pcm_info_get_name`.
    pub name: String,
    /// Has a playback stream.
    pub playback: bool,
    /// Has a capture stream.
    pub capture: bool,
}

/// A sound card with its PCM devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardEntry {
    /// Card id (`snd_ctl_card_info_get_id`): stable across reboots and re-plugging, unlike the
    /// card index.
    pub id: String,
    /// Card name.
    pub name: String,
    /// PCM devices.
    pub devices: Vec<CardPcm>,
}

/// Name of the system default PCM.
pub const DEFAULT_PCM: &str = "default";

/// The PCMs to list: `default` first, then the configuration's hints, then a `hw:` and a
/// `plughw:` entry for every card device the hints left out. Card devices are named by card id
/// (`hw:CARD=<id>,DEV=<n>`), so a saved device id survives a change of card order. No name
/// appears twice.
pub fn pcm_list(hints: Vec<PcmHint>, cards: &[CardEntry]) -> Vec<PcmHint> {
    let mut list: Vec<PcmHint> = Vec::with_capacity(hints.len() + 1);
    if !hints.iter().any(|h| h.name == DEFAULT_PCM) {
        list.push(PcmHint {
            name: DEFAULT_PCM.into(),
            description: "Default ALSA device".into(),
            direction: None,
        });
    }
    for hint in hints {
        if !list.iter().any(|h| h.name == hint.name) {
            list.push(hint);
        }
    }
    for card in cards {
        for pcm in &card.devices {
            let direction = match (pcm.playback, pcm.capture) {
                (true, true) => None,
                (true, false) => Some(PcmDirection::Output),
                (false, true) => Some(PcmDirection::Input),
                (false, false) => continue,
            };
            for (prefix, what) in [
                ("hw", "Direct hardware device without any conversions"),
                ("plughw", "Hardware device with all software conversions"),
            ] {
                let name = format!("{prefix}:CARD={},DEV={}", card.id, pcm.device);
                if list.iter().any(|h| h.name == name) {
                    continue;
                }
                list.push(PcmHint {
                    name,
                    description: format!("{}, {}\n{what}", card.name, pcm.name),
                    direction,
                });
            }
        }
    }
    list
}

/// ALSA sample formats a stream can run in, in the order tried (the first the PCM accepts wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmFormat {
    /// `FLOAT_LE`.
    F32Le,
    /// `S32_LE`.
    S32Le,
    /// `S24_3LE` (packed in 3 bytes).
    S24Packed,
    /// `S24_LE` (24 bits right-justified in 4 bytes).
    S24Le,
    /// `S16_LE`.
    S16Le,
}

impl PcmFormat {
    /// Order of preference: float needs no conversion, then the widest integers.
    pub const PREFERENCE: [Self; 5] = [
        Self::F32Le,
        Self::S32Le,
        Self::S24Packed,
        Self::S24Le,
        Self::S16Le,
    ];

    /// The first format in [`Self::PREFERENCE`] that `accepts` takes.
    pub fn pick(mut accepts: impl FnMut(Self) -> bool) -> Option<Self> {
        Self::PREFERENCE.into_iter().find(|&f| accepts(f))
    }

    /// The matching [`crate::convert`] format.
    pub fn sample_format(self) -> SampleFormat {
        SampleFormat::le(match self {
            Self::F32Le => SampleType::F32,
            Self::S32Le => SampleType::I32,
            Self::S24Packed => SampleType::I24,
            Self::S24Le => SampleType::I32Right(24),
            Self::S16Le => SampleType::I16,
        })
    }
}

/// Linux `errno` values the stream tells apart (the generic table shared by x86, Arm and
/// RISC-V).
pub mod errno {
    /// No such file or directory (no PCM of that name).
    pub const ENOENT: i32 = 2;
    /// Interrupted system call.
    pub const EINTR: i32 = 4;
    /// Try again (a non-blocking PCM has no room or no data).
    pub const EAGAIN: i32 = 11;
    /// Device or resource busy.
    pub const EBUSY: i32 = 16;
    /// No such device (unplugged).
    pub const ENODEV: i32 = 19;
    /// Broken pipe: an xrun.
    pub const EPIPE: i32 = 32;
    /// File descriptor in bad state (the PCM was not prepared).
    pub const EBADFD: i32 = 77;
    /// Streams pipe error: the system suspended the PCM.
    pub const ESTRPIPE: i32 = 86;
}

/// What an ALSA error code means to the stream loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Nothing to do now (`EAGAIN`, `EINTR`): try again on the next wake-up.
    Retry,
    /// Under- or overrun (`EPIPE`, `EBADFD`): recover and restart.
    Xrun,
    /// Suspended by the system (`ESTRPIPE`): resume or prepare, then restart.
    Suspended,
    /// The device is gone (`ENODEV`).
    Lost,
    /// Anything else: the stream cannot go on.
    Fatal,
}

/// Classifies an ALSA error code (positive or negative `errno`).
pub fn classify_error(code: i32) -> ErrorClass {
    match code.saturating_abs() {
        errno::EAGAIN | errno::EINTR => ErrorClass::Retry,
        errno::EPIPE | errno::EBADFD => ErrorClass::Xrun,
        errno::ESTRPIPE => ErrorClass::Suspended,
        errno::ENODEV => ErrorClass::Lost,
        _ => ErrorClass::Fatal,
    }
}

/// Poll timeout of the stream loop: two ring buffers' time, between 50 ms and 1 s. A device that
/// stops delivering wakes the loop at that pace so `stop` is never stuck behind it.
pub fn poll_timeout_ms(buffer_frames: u32, sample_rate: u32) -> i32 {
    let ms = u64::from(buffer_frames) * 2_000 / u64::from(sample_rate.max(1));
    i32::try_from(ms.clamp(50, 1_000)).unwrap_or(1_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShareMode;

    fn hint(name: &str, desc: &str, direction: Option<PcmDirection>) -> PcmHint {
        PcmHint {
            name: name.into(),
            description: desc.into(),
            direction,
        }
    }

    fn caps() -> PcmCaps {
        PcmCaps {
            channels_min: 2,
            channels_max: 8,
            rates: RateRange {
                min: 44_100,
                max: 96_000,
            },
            limits: AlsaLimits {
                period_min: 32,
                period_max: 8_192,
                periods_min: 2,
                periods_max: 32,
                buffer_max: 65_536,
            },
        }
    }

    #[test]
    fn hints_are_filtered_and_named_from_their_description() {
        let hw = hint(
            "hw:CARD=Interface,DEV=0",
            "Studio Interface\nUSB Audio",
            None,
        );
        assert!(hw.is_listed());
        assert_eq!(hw.display_name(), "Studio Interface, USB Audio");
        assert!(!hint("null", "Discard all samples", None).is_listed());
        assert!(!hint("surround51:CARD=PCH,DEV=0", "", None).is_listed());
        assert!(!hint("dmix:CARD=PCH,DEV=0", "", None).is_listed());
        assert!(hint("default", "Default ALSA Output", None).is_listed());
        assert_eq!(hint("pulse", "", None).display_name(), "pulse");
        let capture = hint("hw:1", "", Some(PcmDirection::Input));
        assert!(capture.allows(true));
        assert!(!capture.allows(false));
    }

    #[test]
    fn device_info_uses_the_directions_the_hint_allows() {
        let caps = caps();
        let both = hint("default", "Default", None);
        let info = device_info(&both, Some(&caps), Some(&caps), "default");
        assert_eq!(info.id.0, "default");
        assert_eq!(info.inputs.len(), 8);
        assert_eq!(info.outputs.len(), 8);
        assert_eq!(info.sample_rates, vec![44_100, 48_000, 88_200, 96_000]);
        assert_eq!(info.default_sample_rate, 48_000);
        assert!(info.is_default_input && info.is_default_output);
        assert_eq!(
            info.buffer_sizes,
            BufferSizes::Range {
                min: 32,
                max: 8_192,
                granularity: 1,
                preferred: 512
            }
        );

        let playback = hint("hw:0", "Card", Some(PcmDirection::Output));
        let info = device_info(&playback, Some(&caps), Some(&caps), "default");
        assert!(info.inputs.is_empty());
        assert!(!info.is_default_output);

        let huge = PcmCaps {
            channels_max: 10_000,
            ..caps.clone()
        };
        let info = device_info(&both, None, Some(&huge), "default");
        assert_eq!(info.outputs.len(), usize::from(MAX_LISTED_CHANNELS));
        assert!(!info.is_default_input);

        let none = device_info(&both, None, None, "default");
        assert!(none.sample_rates.is_empty());
        assert_eq!(none.default_sample_rate, 0);
    }

    #[test]
    fn a_direction_opens_enough_channels_with_two_periods() {
        let caps = caps();
        let config = StreamConfig {
            input_device: None,
            output_device: None,
            sample_rate: 48_000,
            buffer_frames: 128,
            input_channels: vec![0],
            output_channels: vec![5, 1],
            share_mode: ShareMode::Exclusive,
        };
        let out = plan_direction(&config, &caps, false).unwrap();
        assert_eq!(out.sample_rate, 48_000);
        assert_eq!(out.layout.period_frames, 128);
        assert_eq!(out.layout.periods, 2);
        assert_eq!(out.channels, 6);
        assert_eq!(out.slots[0].offset, 5);
        assert_eq!(out.slots[1].stride, 6);
        // One active capture channel still opens the PCM's minimum of two.
        let inp = plan_direction(&config, &caps, true).unwrap();
        assert_eq!(inp.channels, 2);
        // A rate outside the range snaps to the nearest offered one.
        let fast = StreamConfig {
            sample_rate: 192_000,
            ..config.clone()
        };
        assert_eq!(
            plan_direction(&fast, &caps, false).unwrap().sample_rate,
            96_000
        );
        let wide = StreamConfig {
            output_channels: vec![8],
            ..config
        };
        assert!(plan_direction(&wide, &caps, false).is_err());
    }

    fn duplex(input: &str, output: &str) -> StreamConfig {
        StreamConfig {
            input_device: Some(DeviceId(input.into())),
            output_device: Some(DeviceId(output.into())),
            sample_rate: 48_000,
            buffer_frames: 256,
            input_channels: vec![1],
            output_channels: vec![0, 1],
            share_mode: ShareMode::Shared,
        }
    }

    #[test]
    fn a_stream_plan_links_one_card_and_maps_channels() {
        let caps = caps();
        let config = duplex("hw:CARD=Pro,DEV=0", "plughw:CARD=Pro,DEV=0");
        assert_eq!(active_directions(&config), Ok((true, true)));
        let plan = plan_stream(&config, Some(&caps), Some(&caps)).unwrap();
        assert!(plan.link);
        assert_eq!(plan.sample_rate, 48_000);
        let input = plan.input.unwrap();
        assert_eq!(input.pcm, "hw:CARD=Pro,DEV=0");
        assert_eq!(input.map, [1]);
        assert_eq!(input.plan.channels, 2);
        assert_eq!(plan.output.unwrap().plan.layout.period_frames, 256);

        let apart = plan_stream(
            &duplex("hw:CARD=Usb,DEV=0", "default"),
            Some(&caps),
            Some(&caps),
        )
        .unwrap();
        assert!(!apart.link);

        let only_out = StreamConfig {
            input_device: None,
            input_channels: Vec::new(),
            ..config.clone()
        };
        let plan = plan_stream(&only_out, None, Some(&caps)).unwrap();
        assert!(plan.input.is_none() && !plan.link);

        let slow = PcmCaps {
            rates: RateRange::exact(44_100),
            ..caps.clone()
        };
        assert!(matches!(
            plan_stream(&config, Some(&slow), Some(&caps)),
            Err(AudioIoError::InvalidConfig(_))
        ));
        assert!(plan_stream(&config, None, None).is_err());
    }

    #[test]
    fn active_directions_need_a_device_with_channels() {
        let config = duplex("hw:0", "hw:0");
        let no_input_channels = StreamConfig {
            input_channels: Vec::new(),
            ..config.clone()
        };
        assert_eq!(active_directions(&no_input_channels), Ok((false, true)));
        let stray = StreamConfig {
            output_device: None,
            ..config.clone()
        };
        assert!(active_directions(&stray).is_err());
        let nothing = StreamConfig {
            input_channels: Vec::new(),
            output_channels: Vec::new(),
            ..config
        };
        assert!(active_directions(&nothing).is_err());
    }

    #[test]
    fn cards_are_read_from_pcm_names() {
        assert_eq!(card_of("hw:CARD=PCH,DEV=0"), Some("PCH"));
        assert_eq!(card_of("plughw:1,0"), Some("1"));
        assert_eq!(card_of("sysdefault:CARD=PCH"), Some("PCH"));
        assert_eq!(card_of("hw:\"Pro\",0"), Some("Pro"));
        assert_eq!(card_of("default"), None);
        assert_eq!(card_of("pulse"), None);
        assert_eq!(card_of("hw:DEV=0,CARD=PCH"), None);
        assert!(same_card("hw:CARD=PCH,DEV=0", "plughw:CARD=PCH,DEV=1"));
        assert!(!same_card("hw:CARD=PCH,DEV=0", "hw:CARD=USB,DEV=0"));
        assert!(!same_card("default", "default"));
    }

    #[test]
    fn the_pcm_list_adds_default_and_card_devices_by_card_id() {
        let hints = vec![
            hint("hw:CARD=PCH,DEV=0", "HDA Intel PCH, ALC\nDirect", None),
            hint("pulse", "PulseAudio", None),
            hint("pulse", "again", None),
        ];
        let cards = [
            CardEntry {
                id: "PCH".into(),
                name: "HDA Intel PCH".into(),
                devices: vec![CardPcm {
                    device: 0,
                    name: "ALC".into(),
                    playback: true,
                    capture: true,
                }],
            },
            CardEntry {
                id: "Mic".into(),
                name: "USB Mic".into(),
                devices: vec![
                    CardPcm {
                        device: 0,
                        name: "USB Audio".into(),
                        playback: false,
                        capture: true,
                    },
                    CardPcm {
                        device: 1,
                        name: "nothing".into(),
                        playback: false,
                        capture: false,
                    },
                ],
            },
        ];
        let list = pcm_list(hints, &cards);
        let names: Vec<&str> = list.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "default",
                "hw:CARD=PCH,DEV=0",
                "pulse",
                "plughw:CARD=PCH,DEV=0",
                "hw:CARD=Mic,DEV=0",
                "plughw:CARD=Mic,DEV=0",
            ]
        );
        assert_eq!(list[2].description, "PulseAudio");
        assert_eq!(list[4].direction, Some(PcmDirection::Input));
        assert_eq!(
            list[4].display_name(),
            "USB Mic, USB Audio, Direct hardware device without any conversions"
        );
        // A configuration that lists `default` keeps its own entry.
        let listed = pcm_list(vec![hint("default", "Default", None)], &[]);
        assert_eq!(listed, [hint("default", "Default", None)]);
    }

    #[test]
    fn formats_are_tried_float_first() {
        assert_eq!(PcmFormat::pick(|_| true), Some(PcmFormat::F32Le));
        assert_eq!(
            PcmFormat::pick(|f| matches!(f, PcmFormat::S16Le | PcmFormat::S24Packed)),
            Some(PcmFormat::S24Packed)
        );
        assert_eq!(PcmFormat::pick(|_| false), None);
        assert_eq!(PcmFormat::S24Packed.sample_format().bytes_per_sample(), 3);
        assert_eq!(
            PcmFormat::S24Le.sample_format().sample_type,
            SampleType::I32Right(24)
        );
        for format in PcmFormat::PREFERENCE {
            assert!(
                crate::convert::SampleCodec::new(
                    format.sample_format(),
                    crate::convert::Scaling::Wasapi
                )
                .is_ok()
            );
        }
    }

    #[test]
    fn error_codes_are_classified_either_sign() {
        assert_eq!(classify_error(-errno::EAGAIN), ErrorClass::Retry);
        assert_eq!(classify_error(errno::EINTR), ErrorClass::Retry);
        assert_eq!(classify_error(errno::EPIPE), ErrorClass::Xrun);
        assert_eq!(classify_error(-errno::EBADFD), ErrorClass::Xrun);
        assert_eq!(classify_error(errno::ESTRPIPE), ErrorClass::Suspended);
        assert_eq!(classify_error(-errno::ENODEV), ErrorClass::Lost);
        assert_eq!(classify_error(errno::EBUSY), ErrorClass::Fatal);
        assert_eq!(classify_error(i32::MIN), ErrorClass::Fatal);
    }

    #[test]
    fn busy_pcms_stay_listed_and_poll_timeouts_are_bounded() {
        assert_eq!(
            PcmProbe::Busy.listed_caps(),
            Some(PcmCaps::busy_placeholder())
        );
        assert_eq!(PcmProbe::Unavailable.listed_caps(), None);
        assert_eq!(PcmProbe::Ready(caps()).listed_caps(), Some(caps()));
        assert_eq!(poll_timeout_ms(1_024, 48_000), 50);
        assert_eq!(poll_timeout_ms(16_384, 48_000), 682);
        assert_eq!(poll_timeout_ms(1 << 20, 48_000), 1_000);
        assert_eq!(poll_timeout_ms(512, 0), 1_000);
    }
}
