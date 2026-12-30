//! Choosing what to open: saved-setup migration and preflight, default devices, sample rate,
//! period size and channels. Pure functions over device lists, so every rule is unit-tested.

use crate::sim::supports_buffer_size;
use crate::{BufferSizes, DeviceInfo};

use super::config::{ChannelMask, DeviceConfig};

/// Legacy DirectSound type name; migrated to [`WINDOWS_AUDIO`].
pub const DIRECT_SOUND: &str = "DirectSound";
/// Legacy WASAPI shared-mode type name.
pub const WINDOWS_AUDIO: &str = "Windows Audio";
/// Channels opened per direction when the setup uses the default channels (legacy: 2 in, 2 out).
pub const DEFAULT_CHANNELS: u16 = 2;

/// The devices one device type offers.
#[derive(Debug, Clone, Copy)]
pub struct TypeListing<'a> {
    /// Type name.
    pub name: &'a str,
    /// Devices of the type.
    pub devices: &'a [DeviceInfo],
    /// One device serves both directions: names are listed for input and output alike,
    /// channel lists may be empty until the driver was loaded, and only the backend's flagged
    /// default is ever chosen automatically (never a risky driver).
    pub single_device: bool,
}

impl<'a> TypeListing<'a> {
    /// A listing of a type with separate input and output devices.
    pub const fn new(name: &'a str, devices: &'a [DeviceInfo]) -> Self {
        Self {
            name,
            devices,
            single_device: false,
        }
    }

    /// A listing of a type whose devices serve both directions.
    pub const fn single_device(name: &'a str, devices: &'a [DeviceInfo]) -> Self {
        Self {
            name,
            devices,
            single_device: true,
        }
    }

    fn offers(&self, device: &DeviceInfo, input: bool) -> bool {
        self.single_device
            || if input {
                !device.inputs.is_empty()
            } else {
                !device.outputs.is_empty()
            }
    }

    /// Finds a device by name in one direction.
    pub fn find(&self, name: &str, input: bool) -> Option<&'a DeviceInfo> {
        self.devices
            .iter()
            .find(|d| d.name == name && self.offers(d, input))
    }

    /// The default device for a direction: the system (or backend) default, else — for types
    /// with separate devices only — the first device with channels in that direction.
    pub fn default_device(&self, input: bool) -> Option<&'a DeviceInfo> {
        let flagged = |d: &&DeviceInfo| {
            if input {
                d.is_default_input
            } else {
                d.is_default_output
            }
        };
        let mut offered = self.devices.iter().filter(|d| self.offers(d, input));
        if self.single_device {
            return offered.find(flagged);
        }
        offered.clone().find(flagged).or_else(|| offered.next())
    }

    /// Default (output, input) pair. Single-device types use their default device both ways.
    /// For separate devices our policy is the system defaults when they can run together, else
    /// the closest pair that can: candidates are tried output-major, each direction's default
    /// first and then the other devices in listing order, and the first pair with a sample rate
    /// in common wins (devices that list no rates are assumed compatible). Without any such pair
    /// the plain defaults are returned and opening falls back to output only.
    pub fn default_pair(&self) -> (Option<&'a DeviceInfo>, Option<&'a DeviceInfo>) {
        let output = self.default_device(false);
        let input = self.default_device(true);
        if self.single_device {
            return (output, output.or(input));
        }
        let candidates = |default: Option<&'a DeviceInfo>, input: bool| {
            let rest = self
                .devices
                .iter()
                .filter(move |d| self.offers(d, input) && Some(*d) != default);
            default.into_iter().chain(rest)
        };
        let compatible = |out: &DeviceInfo, inp: &DeviceInfo| {
            out.sample_rates.is_empty()
                || inp.sample_rates.is_empty()
                || out
                    .sample_rates
                    .iter()
                    .any(|r| inp.sample_rates.contains(r))
        };
        candidates(output, false)
            .flat_map(|out| candidates(input, true).map(move |inp| (out, inp)))
            .find(|(out, inp)| compatible(out, inp))
            .map_or((output, input), |(out, inp)| (Some(out), Some(inp)))
    }
}

/// Migrates retired type names: "DirectSound" becomes "Windows Audio", with each device name kept
/// when Windows Audio offers it and replaced by the default device otherwise (DirectSound's
/// "Primary Sound Driver" aliases have no Windows Audio counterpart). Returns `true` when the
/// setup changed.
pub fn migrate_setup(setup: &mut DeviceConfig, types: &[TypeListing<'_>]) -> bool {
    if setup.device_type != DIRECT_SOUND {
        return false;
    }
    setup.device_type = WINDOWS_AUDIO.to_owned();
    let listing = types
        .iter()
        .find(|t| t.name == WINDOWS_AUDIO)
        .copied()
        .unwrap_or(TypeListing::new(WINDOWS_AUDIO, &[]));
    for input in [false, true] {
        let name = if input {
            &mut setup.input_device
        } else {
            &mut setup.output_device
        };
        if !name.is_empty() && listing.find(name, input).is_none() {
            *name = listing
                .default_device(input)
                .map(|d| d.name.clone())
                .unwrap_or_default();
        }
    }
    true
}

/// The legacy startup preflight: `true` when the saved type and both saved device names still
/// exist. An empty type matches the first type; empty names are not checked. A stale saved setup
/// is discarded before anything opens (some drivers show their own modal "not found" box).
pub fn preflight(setup: &DeviceConfig, types: &[TypeListing<'_>]) -> bool {
    let listing = if setup.device_type.is_empty() {
        types.first()
    } else {
        types.iter().find(|t| t.name == setup.device_type)
    };
    let Some(listing) = listing else {
        return false;
    };
    let found = |name: &str, input: bool| name.is_empty() || listing.find(name, input).is_some();
    found(&setup.input_device, true) && found(&setup.output_device, false)
}

/// The rate the engine prefers when nothing else decides: 48 kHz, the common rate of current
/// interfaces and video work.
pub const PREFERRED_SAMPLE_RATE: u32 = 48_000;

/// Sample rate to open with. Our policy: the requested rate when the device offers it; else the
/// rate the device runs at now, when offered (no clock change for the user's other software);
/// else the offered rate nearest to [`PREFERRED_SAMPLE_RATE`] (the lower one on a tie). Devices
/// that list no rates get the request, else their current rate.
pub fn choose_sample_rate(requested: f64, rates: &[u32], current: u32) -> u32 {
    let whole_rate = |rate: f64| -> Option<u32> {
        let rounded = rate.round();
        if rate > 0.0 && rounded <= f64::from(u32::MAX) && (rate - rounded).abs() < 1e-6 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rate = rounded as u32;
            Some(rate)
        } else {
            None
        }
    };
    let requested = whole_rate(requested);
    if rates.is_empty() {
        return requested.unwrap_or(current);
    }
    let offered = |rate: &u32| rates.contains(rate);
    requested
        .filter(offered)
        .or(Some(current).filter(|&r| r > 0 && offered(&r)))
        .or_else(|| {
            rates
                .iter()
                .copied()
                .min_by_key(|&r| (r.abs_diff(PREFERRED_SAMPLE_RATE), r))
        })
        .unwrap_or(current)
}

/// Period to open with. Our policy: the requested size when the device offers it; a requested
/// size the device's list does not hold (a setting saved with an older list) opens at the
/// nearest listed size, the larger one on a tie; otherwise 0, which opens the device at its own
/// default period ([`crate::StreamConfig::buffer_frames`]), the size its driver recommends for
/// that rate. An empty list (sizes not known before the driver is loaded) passes the request
/// through to the backend.
pub fn choose_buffer_size(requested: u32, sizes: &BufferSizes) -> u32 {
    let unknown = matches!(sizes, BufferSizes::List(list) if list.is_empty());
    if requested == 0 {
        return 0;
    }
    if unknown || supports_buffer_size(sizes, requested) {
        return requested;
    }
    match sizes {
        BufferSizes::List(list) => list
            .iter()
            .copied()
            .min_by_key(|&size| (size.abs_diff(requested), u32::MAX - size))
            .unwrap_or(0),
        BufferSizes::Range { .. } => 0,
    }
}

/// The next buffer size of the adaptive exclusive-mode fallback: the smallest
/// supported size from twice `from` up to `max`, or `None` when `from` already reached `max` or
/// the device supports nothing larger. An empty list (sizes unknown) accepts the doubled size.
pub fn larger_buffer_size(from: u32, sizes: &BufferSizes, max: u32) -> Option<u32> {
    if from >= max {
        return None;
    }
    let want = from.saturating_mul(2).clamp(1, max);
    if matches!(sizes, BufferSizes::List(list) if list.is_empty()) {
        return Some(want);
    }
    (want..=max).find(|&frames| supports_buffer_size(sizes, frames))
}

/// Active channels: the saved mask limited to the device's channels, or the first `wanted`
/// channels when the setup uses the default channels. `available` is `None` when the channel
/// count is not known yet (driver not loaded).
pub fn choose_channels(
    mask: Option<&ChannelMask>,
    available: Option<usize>,
    wanted: u16,
) -> Vec<u16> {
    let available = available.unwrap_or(usize::MAX);
    match mask {
        Some(mask) => mask
            .channels()
            .iter()
            .copied()
            .filter(|&c| usize::from(c) < available)
            .collect(),
        None => (0..wanted)
            .filter(|&c| usize::from(c) < available)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackendKind, ChannelInfo, DeviceId};

    #[test]
    fn larger_buffer_size_doubles_within_the_device_and_the_cap() {
        let list = BufferSizes::List(vec![128, 256, 441, 882, 1024, 2048]);
        assert_eq!(larger_buffer_size(128, &list, 2048), Some(256));
        // The next supported size at or above twice the current one.
        assert_eq!(larger_buffer_size(256, &list, 2048), Some(882));
        assert_eq!(larger_buffer_size(441, &list, 2048), Some(882));
        assert_eq!(larger_buffer_size(1024, &list, 2048), Some(2048));
        assert_eq!(larger_buffer_size(2048, &list, 2048), None);
        assert_eq!(larger_buffer_size(1024, &list, 1024), None);
        // Doubling past the cap stops at the cap when the device supports it.
        assert_eq!(larger_buffer_size(1500, &list, 2048), Some(2048));
        let small = BufferSizes::List(vec![64, 128]);
        assert_eq!(larger_buffer_size(128, &small, 2048), None);
        let range = BufferSizes::Range {
            min: 32,
            max: 4096,
            granularity: 0,
            preferred: 256,
        };
        assert_eq!(larger_buffer_size(132, &range, 2048), Some(512));
        assert_eq!(larger_buffer_size(0, &range, 2048), Some(32));
        assert_eq!(
            larger_buffer_size(300, &BufferSizes::List(Vec::new()), 2048),
            Some(600)
        );
    }

    fn device(name: &str, ins: u16, outs: u16, default_out: bool) -> DeviceInfo {
        let channels = |n: u16| {
            (0..n)
                .map(|index| ChannelInfo {
                    index,
                    name: format!("ch {index}"),
                })
                .collect()
        };
        DeviceInfo {
            id: DeviceId(name.to_owned()),
            name: name.to_owned(),
            backend: BackendKind::Wasapi,
            inputs: channels(ins),
            outputs: channels(outs),
            sample_rates: vec![44_100, 48_000],
            buffer_sizes: BufferSizes::List(vec![480]),
            default_sample_rate: 48_000,
            is_default_input: ins > 0 && !default_out,
            is_default_output: default_out,
            supports_exclusive: true,
            has_control_panel: false,
        }
    }

    fn windows() -> Vec<DeviceInfo> {
        vec![
            device("Microphone (USB)", 1, 0, false),
            device("Speakers (Realtek(R) Audio)", 0, 2, false),
            device("Headphones (USB)", 0, 2, true),
        ]
    }

    fn names<'a>(
        pair: (Option<&'a DeviceInfo>, Option<&'a DeviceInfo>),
    ) -> (Option<&'a str>, Option<&'a str>) {
        (
            pair.0.map(|d| d.name.as_str()),
            pair.1.map(|d| d.name.as_str()),
        )
    }

    #[test]
    fn defaults_prefer_the_system_default_then_the_first() {
        let list = windows();
        let listing = TypeListing::new(WINDOWS_AUDIO, &list);
        assert_eq!(
            listing.default_device(false).map(|d| d.name.as_str()),
            Some("Headphones (USB)")
        );
        assert_eq!(
            listing.default_device(true).map(|d| d.name.as_str()),
            Some("Microphone (USB)")
        );
        let mut plain = windows();
        for d in &mut plain {
            d.is_default_input = false;
            d.is_default_output = false;
        }
        let listing = TypeListing::new(WINDOWS_AUDIO, &plain);
        assert_eq!(
            listing.default_device(false).map(|d| d.name.as_str()),
            Some("Speakers (Realtek(R) Audio)")
        );
        assert!(
            TypeListing::new(WINDOWS_AUDIO, &[])
                .default_device(false)
                .is_none()
        );
    }

    #[test]
    fn default_pair_needs_a_shared_rate() {
        let mut list = windows();
        list[0].sample_rates = vec![44_100]; // microphone
        list[1].sample_rates = vec![44_100]; // speakers
        list[2].sample_rates = vec![48_000]; // headphones (default output)
        let listing = TypeListing::new(WINDOWS_AUDIO, &list);
        assert_eq!(
            names(listing.default_pair()),
            (
                Some("Speakers (Realtek(R) Audio)"),
                Some("Microphone (USB)")
            )
        );
        list[1].sample_rates = vec![96_000];
        let listing = TypeListing::new(WINDOWS_AUDIO, &list);
        // No pair shares a rate: the defaults; the duplex open then fails over to output only.
        assert_eq!(
            names(listing.default_pair()),
            (Some("Headphones (USB)"), Some("Microphone (USB)"))
        );
    }

    #[test]
    fn single_device_types_never_pick_an_unflagged_driver() {
        let mut drivers = vec![
            device("Generic Low Latency Jack Driver", 0, 0, false),
            device("Studio Box A", 0, 0, false),
        ];
        let listing = TypeListing::single_device("JACK", &drivers);
        assert_eq!(names(listing.default_pair()), (None, None));
        // Unprobed drivers (no channel lists) are still found by name, in both directions.
        assert!(listing.find("Studio Box A", true).is_some());
        assert!(listing.find("Studio Box A", false).is_some());
        drivers[1].is_default_output = true;
        drivers[1].is_default_input = true;
        let listing = TypeListing::single_device("JACK", &drivers);
        assert_eq!(
            names(listing.default_pair()),
            (Some("Studio Box A"), Some("Studio Box A"))
        );
    }

    #[test]
    fn direct_sound_migrates_to_windows_audio() {
        let list = windows();
        let types = [TypeListing::new(WINDOWS_AUDIO, &list)];
        let mut setup = DeviceConfig {
            device_type: DIRECT_SOUND.into(),
            output_device: "Primary Sound Driver".into(),
            input_device: "Microphone (USB)".into(),
            sample_rate: 44_100.0,
            buffer_size: 512,
            ..DeviceConfig::default()
        };
        assert!(migrate_setup(&mut setup, &types));
        assert_eq!(setup.device_type, WINDOWS_AUDIO);
        assert_eq!(setup.output_device, "Headphones (USB)");
        assert_eq!(setup.input_device, "Microphone (USB)");
        assert_eq!(setup.buffer_size, 512);
        assert!(preflight(&setup, &types));
        // Other types are left alone.
        let mut jack = DeviceConfig {
            device_type: "JACK".into(),
            ..DeviceConfig::default()
        };
        assert!(!migrate_setup(&mut jack, &types));
        assert_eq!(jack.device_type, "JACK");
    }

    #[test]
    fn preflight_follows_the_legacy_rules() {
        let list = windows();
        let jack = vec![device("Studio Box A", 2, 2, true)];
        let types = [
            TypeListing::new(WINDOWS_AUDIO, &list),
            TypeListing::single_device("JACK", &jack),
        ];
        let setup = |ty: &str, out: &str, inp: &str| DeviceConfig {
            device_type: ty.into(),
            output_device: out.into(),
            input_device: inp.into(),
            ..DeviceConfig::default()
        };
        assert!(preflight(
            &setup(WINDOWS_AUDIO, "Speakers (Realtek(R) Audio)", ""),
            &types
        ));
        assert!(preflight(
            &setup("JACK", "Studio Box A", "Studio Box A"),
            &types
        ));
        // Empty type: checked against the first type.
        assert!(preflight(
            &setup("", "Headphones (USB)", "Microphone (USB)"),
            &types
        ));
        assert!(!preflight(&setup("", "Studio Box A", ""), &types));
        // Missing type, output or input.
        assert!(!preflight(&setup("CoreAudio", "", ""), &types));
        assert!(!preflight(&setup(WINDOWS_AUDIO, "Gone", ""), &types));
        assert!(!preflight(&setup(WINDOWS_AUDIO, "", "Gone"), &types));
        // An output-only device is not an input.
        assert!(!preflight(
            &setup(WINDOWS_AUDIO, "", "Speakers (Realtek(R) Audio)"),
            &types
        ));
        // Nothing saved but the type: nothing to check.
        assert!(preflight(&setup(WINDOWS_AUDIO, "", ""), &types));
    }

    #[test]
    fn sample_rate_choice_keeps_the_request_then_the_current_rate_then_48k() {
        let rates = [32_000, 44_100, 48_000, 96_000];
        assert_eq!(choose_sample_rate(96_000.0, &rates, 48_000), 96_000);
        assert_eq!(
            choose_sample_rate(88_200.0, &rates, 44_100),
            44_100,
            "current rate"
        );
        assert_eq!(choose_sample_rate(0.0, &rates, 96_000), 96_000);
        assert_eq!(
            choose_sample_rate(88_200.0, &rates, 0),
            48_000,
            "nearest to 48 kHz"
        );
        assert_eq!(choose_sample_rate(0.0, &[8_000, 22_050], 0), 22_050);
        assert_eq!(
            choose_sample_rate(48_000.5, &rates, 0),
            48_000,
            "not a whole rate"
        );
        assert_eq!(choose_sample_rate(0.0, &[96_000, 88_200], 0), 88_200);
        assert_eq!(
            choose_sample_rate(0.0, &[44_100, 51_900], 0),
            44_100,
            "tie: lower"
        );
        assert_eq!(choose_sample_rate(0.0, &[44_100, 51_000], 0), 51_000);
        assert_eq!(choose_sample_rate(44_100.0, &[], 48_000), 44_100);
        assert_eq!(choose_sample_rate(0.0, &[], 48_000), 48_000);
    }

    #[test]
    fn buffer_choice_keeps_offered_sizes_or_takes_the_nearest() {
        let list = BufferSizes::List(vec![64, 128, 256]);
        assert_eq!(choose_buffer_size(128, &list), 128);
        assert_eq!(choose_buffer_size(100, &list), 128, "nearest listed");
        assert_eq!(choose_buffer_size(96, &list), 128, "tie: the larger");
        assert_eq!(choose_buffer_size(70, &list), 64);
        assert_eq!(choose_buffer_size(4096, &list), 256);
        assert_eq!(choose_buffer_size(0, &list), 0);
        // A 1.x exclusive-mode setting that the current list no longer holds.
        let exclusive = BufferSizes::List(crate::wasapi::plan::exclusive_buffer_sizes(480, 144));
        assert_eq!(choose_buffer_size(576, &exclusive), 512);
        assert_eq!(choose_buffer_size(640, &exclusive), 768);
        assert_eq!(choose_buffer_size(1920, &exclusive), 2048);
        let range = BufferSizes::Range {
            min: 32,
            max: 2048,
            granularity: 32,
            preferred: 256,
        };
        assert_eq!(choose_buffer_size(96, &range), 96);
        assert_eq!(choose_buffer_size(100, &range), 0);
        assert_eq!(choose_buffer_size(100, &BufferSizes::List(Vec::new())), 100);
    }

    #[test]
    fn channel_choice_uses_masks_or_the_first_two() {
        assert_eq!(choose_channels(None, Some(8), DEFAULT_CHANNELS), vec![0, 1]);
        assert_eq!(choose_channels(None, Some(1), DEFAULT_CHANNELS), vec![0]);
        assert_eq!(
            choose_channels(None, Some(0), DEFAULT_CHANNELS),
            Vec::<u16>::new()
        );
        assert_eq!(choose_channels(None, None, DEFAULT_CHANNELS), vec![0, 1]);
        let mask = ChannelMask::from_channels([0, 1, 4, 5]);
        assert_eq!(
            choose_channels(Some(&mask), Some(8), DEFAULT_CHANNELS),
            vec![0, 1, 4, 5]
        );
        assert_eq!(
            choose_channels(Some(&mask), Some(4), DEFAULT_CHANNELS),
            vec![0, 1]
        );
        assert_eq!(
            choose_channels(Some(&mask), None, DEFAULT_CHANNELS),
            vec![0, 1, 4, 5]
        );
        let none = ChannelMask::from_channels([]);
        assert_eq!(
            choose_channels(Some(&none), Some(8), DEFAULT_CHANNELS),
            Vec::<u16>::new()
        );
    }
}
