//! Input route resolution and the monitoring setting. Control-thread data: the audio thread only
//! ever sees the resolved channel numbers.
//!
//! A project names an input by device and port ([`RequestedInputRoute`]); the running device
//! lists the ports it opened in callback order ([`InputDeviceSnapshot`]). [`resolve`] turns the
//! first into positions in the second, which is what
//! [`InputChannels`],
//! [`InputMonitor`] and the input mixer strips take. Resolve
//! again whenever the device changes: a route whose device or port is gone resolves to `None`
//! (unavailable), it is never moved to another port.

use hyperion_audio_io::{DeviceInfo, StreamInfo};

use crate::input::InputStripDesc;
use crate::record::InputChannels;
use crate::session::{InputMonitor, SessionDesc};

/// The device an input route is checked against: the configured input endpoint, or the duplex
/// device name when the backend has no separate input (unified devices).
#[must_use]
pub fn input_device_identity<'a>(configured_input: &'a str, duplex_name: &'a str) -> &'a str {
    if configured_input.is_empty() {
        duplex_name
    } else {
        configured_input
    }
}

/// One device input port.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct InputPortIdentity {
    /// Channel index on the device.
    pub physical_index: u16,
    /// Driver-provided port name.
    pub name: String,
}

/// The running input device.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputDeviceSnapshot {
    /// Driver type name.
    pub driver_type: String,
    /// Device name (see [`input_device_identity`]).
    pub device_name: String,
    /// The open input ports in callback order.
    pub active_ports: Vec<InputPortIdentity>,
}

impl InputDeviceSnapshot {
    /// Snapshot of an open stream: `stream.input_channels` are the open ports in callback
    /// order, their names come from `device`. A port the device does not list keeps an empty
    /// name.
    #[must_use]
    pub fn of_stream(driver_type: &str, device: &DeviceInfo, stream: &StreamInfo) -> Self {
        Self {
            driver_type: driver_type.to_owned(),
            device_name: device.name.clone(),
            active_ports: stream
                .input_channels
                .iter()
                .map(|&index| InputPortIdentity {
                    physical_index: index,
                    name: device
                        .inputs
                        .iter()
                        .find(|c| c.index == index)
                        .map(|c| c.name.clone())
                        .unwrap_or_default(),
                })
                .collect(),
        }
    }
}

/// Channel layout of a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InputFormat {
    /// Left and right port.
    #[default]
    Stereo,
    /// One port; without explicit ports the first open one.
    MonoLeft,
    /// One port; without explicit ports the second open one.
    MonoRight,
}

impl InputFormat {
    /// The legacy project code: 0 stereo, 1 mono left, 2 mono right.
    #[must_use]
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::Stereo),
            1 => Some(Self::MonoLeft),
            2 => Some(Self::MonoRight),
            _ => None,
        }
    }

    /// The legacy project code.
    #[must_use]
    pub fn code(self) -> i32 {
        match self {
            Self::Stereo => 0,
            Self::MonoLeft => 1,
            Self::MonoRight => 2,
        }
    }
}

/// The input a track asks for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequestedInputRoute {
    /// False for old projects: they keep "the first open pair" until a port is chosen.
    pub explicit_ports: bool,
    /// Layout.
    pub format: InputFormat,
    /// Driver type the ports belong to (explicit ports only).
    pub driver_type: String,
    /// Device the ports belong to (explicit ports only).
    pub device_name: String,
    /// Left (or only) port.
    pub left: InputPortIdentity,
    /// Right port of a stereo route.
    pub right: InputPortIdentity,
}

/// A route as positions in the device callback's input channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResolvedInputRoute {
    /// Left channel.
    pub left: u16,
    /// Right channel (the left one again for mono).
    pub right: u16,
    /// 1 or 2.
    pub channels: u8,
}

impl ResolvedInputRoute {
    /// The route as a recording input.
    #[must_use]
    pub fn record_channels(self) -> InputChannels {
        if self.channels == 2 {
            InputChannels::Stereo(self.left, self.right)
        } else {
            InputChannels::Mono(self.left)
        }
    }

    /// The route as a track's monitored input.
    #[must_use]
    pub fn monitor(self) -> InputMonitor {
        InputMonitor {
            left: self.left,
            right: (self.channels == 2).then_some(self.right),
        }
    }
}

/// Resolves `requested` on `device`; `None` when the route is not available there.
///
/// Without explicit ports the route takes the first open pair (or the first / second open port
/// for mono; the second falls back to the first on a one-port device). With explicit ports
/// the driver type and device name must match, and each port is found by channel index and
/// name together.
#[must_use]
pub fn resolve(
    requested: &RequestedInputRoute,
    device: &InputDeviceSnapshot,
) -> Option<ResolvedInputRoute> {
    if device.active_ports.is_empty() {
        return None;
    }
    if !requested.explicit_ports {
        let right = u16::from(device.active_ports.len() > 1);
        return Some(match requested.format {
            InputFormat::Stereo => ResolvedInputRoute {
                left: 0,
                right,
                channels: 2,
            },
            InputFormat::MonoLeft => ResolvedInputRoute {
                left: 0,
                right: 0,
                channels: 1,
            },
            InputFormat::MonoRight => ResolvedInputRoute {
                left: right,
                right,
                channels: 1,
            },
        });
    }
    if requested.driver_type != device.driver_type || requested.device_name != device.device_name {
        return None;
    }
    let position = |port: &InputPortIdentity| {
        device
            .active_ports
            .iter()
            .position(|active| active == port)
            .and_then(|i| u16::try_from(i).ok())
    };
    let left = position(&requested.left)?;
    if requested.format == InputFormat::Stereo {
        Some(ResolvedInputRoute {
            left,
            right: position(&requested.right)?,
            channels: 2,
        })
    } else {
        Some(ResolvedInputRoute {
            left,
            right: left,
            channels: 1,
        })
    }
}

/// Resolves every route against the current device, in order. Call it after each device
/// change and apply the differences (re-arm, set `input_monitor`, rebuild input strips).
#[must_use]
pub fn resolve_all(
    requested: &[RequestedInputRoute],
    device: &InputDeviceSnapshot,
) -> Vec<Option<ResolvedInputRoute>> {
    requested
        .iter()
        .map(|route| resolve(route, device))
        .collect()
}

/// First engine strip id of the automatic input channels: an automatic channel's
/// [`InputStripDesc::id`] is this plus its port's physical index, so it stays the same while
/// the port stays open (other ports opening or closing move its callback position, not its
/// id) and never meets a user channel, whose strip id is its channel index.
pub const AUTOMATIC_STRIP_ID_BASE: u32 = 0x4000_0000;

/// One automatic input channel: a device port no user channel reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomaticInputStrip {
    /// Engine strip id ([`AUTOMATIC_STRIP_ID_BASE`] + physical index): live changes and
    /// meters ([`InputStripChange`](crate::input::InputStripChange),
    /// [`InputMeters`](crate::input::InputMeters)) address the channel by it.
    pub strip_id: u32,
    /// Position of the port in the callback (the strip's `left` channel, mono).
    pub port: u16,
    /// The device port, for a route that is saved once the user edits the channel.
    pub identity: InputPortIdentity,
    /// Display name: the driver's port name, or "In N" (N = physical index + 1) without one.
    pub name: String,
}

impl AutomaticInputStrip {
    /// The engine strip of the channel: neutral and mono on its port (automatic channels have
    /// no saved controls; the first edit makes it a user channel, see
    /// [`saved_route`](Self::saved_route)).
    #[must_use]
    pub fn desc(&self) -> InputStripDesc {
        InputStripDesc::mono(self.strip_id, self.port)
    }

    /// The route the channel is saved with when the user edits it (a mono route on exactly
    /// this port of `device`; the project's `AddInputChannel` takes it). Once added, the port
    /// is taken and the next layout no longer lists the channel.
    #[must_use]
    pub fn saved_route(&self, device: &InputDeviceSnapshot) -> RequestedInputRoute {
        RequestedInputRoute {
            explicit_ports: true,
            format: InputFormat::MonoLeft,
            driver_type: device.driver_type.clone(),
            device_name: device.device_name.clone(),
            left: self.identity.clone(),
            right: self.identity.clone(),
        }
    }
}

/// How the running input device changed between two looks ([`input_device_change`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDeviceChange {
    /// Same driver, device and open ports in the same order.
    Unchanged,
    /// A device runs where none ran.
    Started,
    /// No device runs any more.
    Stopped,
    /// Another driver type or device: no port carries over.
    Replaced,
    /// The same device with other open ports (opened, closed, reordered or renamed).
    PortsChanged,
}

/// Compares the device before and after (`None`: no device runs).
#[must_use]
pub fn input_device_change(
    before: Option<&InputDeviceSnapshot>,
    after: Option<&InputDeviceSnapshot>,
) -> InputDeviceChange {
    match (before, after) {
        (None, None) => InputDeviceChange::Unchanged,
        (None, Some(_)) => InputDeviceChange::Started,
        (Some(_), None) => InputDeviceChange::Stopped,
        (Some(a), Some(b)) if a.driver_type != b.driver_type || a.device_name != b.device_name => {
            InputDeviceChange::Replaced
        }
        (Some(a), Some(b)) if a.active_ports != b.active_ports => InputDeviceChange::PortsChanged,
        (Some(_), Some(_)) => InputDeviceChange::Unchanged,
    }
}

/// What the input mixer does to follow a new automatic layout: the change event of
/// [`InputLayoutWatch::update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputLayoutChange {
    /// How the device changed (`Unchanged` when only the user channels moved).
    pub device: InputDeviceChange,
    /// The whole new layout, in port order: what the strip row shows now.
    pub layout: Vec<AutomaticInputStrip>,
    /// Channels that are new: build their strip ([`AutomaticInputStrip::desc`]).
    pub added: Vec<AutomaticInputStrip>,
    /// Strip ids of channels that are gone: drop their strip and meter.
    pub removed: Vec<u32>,
    /// Channels that kept their strip id with another callback position or name: rebuild
    /// the strip on the new position, keep anything shown for it.
    pub moved: Vec<AutomaticInputStrip>,
}

/// Follows the running device and the user channels and tells when the automatic layout
/// changed (legacy: the input strip bank re-lays itself out on a device change). Keep one,
/// call [`update`](Self::update) after every device publish and every edit of a user
/// channel's route; it allocates only when something changed. Control thread only.
#[derive(Debug, Clone, Default)]
pub struct InputLayoutWatch {
    device: Option<InputDeviceSnapshot>,
    layout: Vec<AutomaticInputStrip>,
}

impl InputLayoutWatch {
    /// The current layout.
    #[must_use]
    pub fn layout(&self) -> &[AutomaticInputStrip] {
        &self.layout
    }

    /// The device seen last.
    #[must_use]
    pub fn device(&self) -> Option<&InputDeviceSnapshot> {
        self.device.as_ref()
    }

    /// Looks at `device` (`None`: no device runs) and the user channels' routes; `None` when
    /// neither the device nor the layout changed. `taken` are the user channels resolved on
    /// `device` ([`resolve_all`]). After a [`InputDeviceChange::Replaced`] every old channel
    /// is removed and every new one added, even where a strip id repeats.
    pub fn update(
        &mut self,
        device: Option<&InputDeviceSnapshot>,
        taken: &[Option<ResolvedInputRoute>],
    ) -> Option<InputLayoutChange> {
        let change = input_device_change(self.device.as_ref(), device);
        let layout = device.map_or_else(Vec::new, |d| automatic_input_layout(d, taken));
        if change == InputDeviceChange::Unchanged && layout == self.layout {
            return None;
        }
        let carried = |s: &AutomaticInputStrip| {
            change != InputDeviceChange::Replaced
                && self
                    .layout
                    .iter()
                    .any(|old| old.strip_id == s.strip_id && old.identity == s.identity)
        };
        let added: Vec<_> = layout.iter().filter(|s| !carried(s)).cloned().collect();
        let moved: Vec<_> = layout
            .iter()
            .filter(|s| carried(s) && !self.layout.contains(s))
            .cloned()
            .collect();
        let removed: Vec<u32> = self
            .layout
            .iter()
            .filter(|old| {
                change == InputDeviceChange::Replaced
                    || !layout
                        .iter()
                        .any(|s| s.strip_id == old.strip_id && s.identity == old.identity)
            })
            .map(|old| old.strip_id)
            .collect();
        self.device = device.cloned();
        self.layout.clone_from(&layout);
        Some(InputLayoutChange {
            device: change,
            layout,
            added,
            removed,
            moved,
        })
    }
}

/// The automatic channels of the input mixer for `device`: one mono channel per open port that
/// none of `taken` reads, in port order. `taken` are the resolved routes of the user channels
/// (channel 0 first; an unresolved one is `None` and takes no port). Channel 0 on its default
/// route takes ports 1-2, so a six-port device gives four automatic channels on ports 3-6;
/// moving channel 0 to a mono port frees the other one. Call it after each device change and
/// after an edit of a channel's route; automatic channels are not saved in the project until
/// the user edits one. Allocates: not for the audio thread.
#[must_use]
pub fn automatic_input_layout(
    device: &InputDeviceSnapshot,
    taken: &[Option<ResolvedInputRoute>],
) -> Vec<AutomaticInputStrip> {
    let used = |p: u16| {
        taken
            .iter()
            .flatten()
            .any(|r| r.left == p || (r.channels == 2 && r.right == p))
    };
    device
        .active_ports
        .iter()
        .enumerate()
        .filter_map(|(i, identity)| {
            let port = u16::try_from(i).ok()?;
            (!used(port)).then(|| AutomaticInputStrip {
                strip_id: AUTOMATIC_STRIP_ID_BASE + u32::from(identity.physical_index),
                port,
                identity: identity.clone(),
                name: if identity.name.trim().is_empty() {
                    format!("In {}", u32::from(identity.physical_index) + 1)
                } else {
                    identity.name.clone()
                },
            })
        })
        .collect()
}

/// Live input monitoring options (`monitoring.json`, key `reducedLatencyMonitoring`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitoringSettings {
    /// A monitored audio input or an armed instrument track skips the mixer's plug-in delay
    /// compensation, so the performer hears it after the device latency alone.
    pub reduced_latency: bool,
}

impl Default for MonitoringSettings {
    fn default() -> Self {
        Self {
            reduced_latency: true,
        }
    }
}

impl MonitoringSettings {
    /// Key of the setting in the legacy settings file.
    pub const REDUCED_LATENCY_KEY: &'static str = "reducedLatencyMonitoring";

    /// Writes the setting into a session description
    /// ([`SessionDesc::reduced_latency_monitoring`]); the plan compiler applies it to tracks
    /// with an [`input_monitor`](crate::session::TrackDesc::input_monitor) or the
    /// [`monitor_uncompensated`](crate::session::TrackDesc::monitor_uncompensated) flag.
    pub fn apply_to(self, session: &mut SessionDesc) {
        session.reduced_latency_monitoring = self.reduced_latency;
    }

    /// The setting a session description carries.
    #[must_use]
    pub fn of(session: &SessionDesc) -> Self {
        Self {
            reduced_latency: session.reduced_latency_monitoring,
        }
    }

    /// Whether a track is heard without plug-in delay compensation under these settings.
    #[must_use]
    pub fn skips_compensation(self, monitors_input: bool, armed_instrument: bool) -> bool {
        self.reduced_latency && (monitors_input || armed_instrument)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    /// A 1.x project's Windows Audio input route (fields as 1.x saved them: driver, device,
    /// leftIndex/leftName, rightIndex/rightName) is found on the same endpoint, whose ports
    /// carry the Windows Audio channel names.
    #[test]
    fn a_1x_windows_audio_route_resolves_by_its_saved_port_names() {
        let saved = RequestedInputRoute {
            explicit_ports: true,
            format: InputFormat::Stereo,
            driver_type: "Windows Audio".to_owned(),
            device_name: "Microphone Array".to_owned(),
            left: port(0, "Input channel 1"),
            right: port(1, "Input channel 2"),
        };
        let snapshot = InputDeviceSnapshot {
            driver_type: "Windows Audio".to_owned(),
            device_name: "Microphone Array".to_owned(),
            active_ports: (0..2)
                .map(|index| InputPortIdentity {
                    physical_index: index,
                    name: hyperion_audio_io::channel_map::windows_audio_channel(index, true),
                })
                .collect(),
        };
        assert_eq!(
            resolve(&saved, &snapshot),
            Some(ResolvedInputRoute {
                left: 0,
                right: 1,
                channels: 2,
            })
        );
    }

    fn port(index: u16, name: &str) -> InputPortIdentity {
        InputPortIdentity {
            physical_index: index,
            name: name.to_owned(),
        }
    }

    fn device(ports: &[(u16, &str)]) -> InputDeviceSnapshot {
        InputDeviceSnapshot {
            driver_type: "JACK".to_owned(),
            device_name: "Box".to_owned(),
            active_ports: ports.iter().map(|(i, n)| port(*i, n)).collect(),
        }
    }

    fn explicit(format: InputFormat, left: (u16, &str), right: (u16, &str)) -> RequestedInputRoute {
        RequestedInputRoute {
            explicit_ports: true,
            format,
            driver_type: "JACK".to_owned(),
            device_name: "Box".to_owned(),
            left: port(left.0, left.1),
            right: port(right.0, right.1),
        }
    }

    fn route(left: u16, right: u16, channels: u8) -> Option<ResolvedInputRoute> {
        Some(ResolvedInputRoute {
            left,
            right,
            channels,
        })
    }

    /// As in 1.x.
    #[test]
    fn every_port_channel_zero_does_not_read_gets_an_automatic_mono_channel() {
        let six = device(&[
            (0, "In 1"),
            (1, "In 2"),
            (2, ""),
            (3, "In 4"),
            (4, "In 5"),
            (5, "In 6"),
        ]);
        let channel_zero = resolve(&RequestedInputRoute::default(), &six);
        assert_eq!(channel_zero, route(0, 1, 2));
        let auto = automatic_input_layout(&six, &[channel_zero]);
        let ports: Vec<u16> = auto.iter().map(|s| s.port).collect();
        assert_eq!(
            ports,
            [2, 3, 4, 5],
            "one mono channel per remaining port, in order"
        );
        assert_eq!(
            auto[0].name, "In 3",
            "an unnamed port is named after its index"
        );
        assert_eq!(auto[1].name, "In 4");
        assert_eq!(auto[0].identity, port(2, ""));

        // A smaller device re-lays the channels out.
        let mut five = six.clone();
        five.active_ports.pop();
        let channel_zero = resolve(&RequestedInputRoute::default(), &five);
        assert_eq!(automatic_input_layout(&five, &[channel_zero]).len(), 3);

        // Channel 0 moved to mono port 1: port 2 gets its own channel.
        let mono = explicit(InputFormat::MonoLeft, (0, "In 1"), (0, "In 1"));
        let channel_zero = resolve(&mono, &five);
        let ports: Vec<u16> = automatic_input_layout(&five, &[channel_zero])
            .iter()
            .map(|s| s.port)
            .collect();
        assert_eq!(ports, [1, 2, 3, 4]);

        // A user stereo channel on ports 3-4 takes both; an unresolved one takes nothing.
        let user = resolve(&explicit(InputFormat::Stereo, (2, ""), (3, "In 4")), &six);
        let ports: Vec<u16> = automatic_input_layout(
            &six,
            &[resolve(&RequestedInputRoute::default(), &six), user, None],
        )
        .iter()
        .map(|s| s.port)
        .collect();
        assert_eq!(ports, [4, 5]);
        assert!(automatic_input_layout(&device(&[]), &[]).is_empty());
    }

    /// The strip ids stay with their port, the automatic strips run in the
    /// engine's strip bank next to channel 0, and an edited one is saved as a user channel.
    #[test]
    fn automatic_strips_keep_their_id_and_run_in_the_strip_bank() {
        use crate::input::{InputStripChange, input_mixer};
        use hyperion_core::AudioBuffer;

        let four = device(&[(0, "In 1"), (1, "In 2"), (2, ""), (3, "Line 4")]);
        let channel_zero = resolve(&RequestedInputRoute::default(), &four);
        let auto = automatic_input_layout(&four, &[channel_zero]);
        let ids: Vec<u32> = auto.iter().map(|s| s.strip_id).collect();
        assert_eq!(
            ids,
            [AUTOMATIC_STRIP_ID_BASE + 2, AUTOMATIC_STRIP_ID_BASE + 3]
        );
        // Closing port 1 moves port 4 up in the callback; its id stays.
        let three = device(&[(0, "In 1"), (2, ""), (3, "Line 4")]);
        let moved =
            automatic_input_layout(&three, &[resolve(&RequestedInputRoute::default(), &three)]);
        assert_eq!(moved.len(), 1);
        assert_eq!(
            (moved[0].strip_id, moved[0].port),
            (AUTOMATIC_STRIP_ID_BASE + 3, 2)
        );

        // Channel 0 (id 0) and the automatic strips in one bank: each shapes only its port.
        let mut strips = vec![crate::input::InputStripDesc::stereo(0, 0, 1)];
        strips.extend(auto.iter().map(AutomaticInputStrip::desc));
        let (mut mixer, meters) = input_mixer(&strips, 4, 48_000.0, 64);
        assert_eq!(meters.ids(), &[0, ids[0], ids[1]]);
        assert!(mixer.apply(ids[1], InputStripChange::Mute(true)));
        let mut raw = AudioBuffer::new(4, 64);
        raw.set_frames(64);
        for (ch, v) in [0.1, 0.2, 0.3, 0.4].into_iter().enumerate() {
            raw.channel_mut(ch).fill(v);
        }
        for _ in 0..8 {
            mixer.process(&raw.view());
        }
        let out = mixer.monitor();
        assert!(
            (out.channel(2)[63] - 0.3).abs() < 1e-6,
            "neutral automatic strip"
        );
        assert!(out.channel(3)[63].abs() < 1e-9, "muted automatic strip");
        assert!(
            (out.channel(0)[63] - 0.1).abs() < 1e-6,
            "channel 0 untouched"
        );
        assert!((meters.level(ids[0]).unwrap()[0] - 0.3).abs() < 1e-6);

        // The first edit saves the channel on exactly its port; it then leaves the layout.
        let saved = auto[1].saved_route(&four);
        assert_eq!(resolve(&saved, &four), route(3, 3, 1));
        let after_edit = automatic_input_layout(&four, &[channel_zero, resolve(&saved, &four)]);
        assert_eq!(after_edit.iter().map(|s| s.port).collect::<Vec<_>>(), [2]);
    }

    /// The change event: a device change re-lays the strips out (legacy strip bank), a call
    /// with nothing new tells nothing.
    #[test]
    fn the_layout_watch_tells_what_changed() {
        let six = device(&[
            (0, "In 1"),
            (1, "In 2"),
            (2, "In 3"),
            (3, "In 4"),
            (4, "In 5"),
            (5, "In 6"),
        ]);
        let zero = |d: &InputDeviceSnapshot| [resolve(&RequestedInputRoute::default(), d)];
        let id = |i: u32| AUTOMATIC_STRIP_ID_BASE + i;
        let mut watch = InputLayoutWatch::default();
        assert_eq!(watch.update(None, &[]), None, "no device before or after");

        let started = watch.update(Some(&six), &zero(&six)).unwrap();
        assert_eq!(started.device, InputDeviceChange::Started);
        assert_eq!(
            started.added.iter().map(|s| s.strip_id).collect::<Vec<_>>(),
            [id(2), id(3), id(4), id(5)]
        );
        assert!(started.removed.is_empty() && started.moved.is_empty());
        assert_eq!(started.layout, watch.layout());
        assert_eq!(watch.update(Some(&six), &zero(&six)), None, "nothing new");

        // Port 2 closes: its strip goes, the later ones move up, none is rebuilt from zero.
        let mut five = six.clone();
        five.active_ports.remove(1);
        let shrunk = watch.update(Some(&five), &zero(&five)).unwrap();
        assert_eq!(shrunk.device, InputDeviceChange::PortsChanged);
        // Channel 0 now reads ports 1 and 3, so port 3's strip goes too.
        assert_eq!(shrunk.removed, [id(2)]);
        assert!(shrunk.added.is_empty());
        assert_eq!(
            shrunk
                .moved
                .iter()
                .map(|s| (s.strip_id, s.port))
                .collect::<Vec<_>>(),
            [(id(3), 2), (id(4), 3), (id(5), 4)]
        );

        // A user channel takes port 5: only the layout changed.
        let user = resolve(
            &explicit(InputFormat::MonoLeft, (4, "In 5"), (0, "")),
            &five,
        );
        let taken = [zero(&five)[0], user];
        let edited = watch.update(Some(&five), &taken).unwrap();
        assert_eq!(edited.device, InputDeviceChange::Unchanged);
        assert_eq!(edited.removed, [id(4)]);
        assert!(edited.added.is_empty() && edited.moved.is_empty());

        // Another device: every strip is new, even on the same physical indexes.
        let other = InputDeviceSnapshot {
            device_name: "Other".to_owned(),
            ..six.clone()
        };
        let replaced = watch.update(Some(&other), &zero(&other)).unwrap();
        assert_eq!(replaced.device, InputDeviceChange::Replaced);
        assert_eq!(replaced.removed, [id(3), id(5)]);
        assert_eq!(replaced.added.len(), 4);
        assert!(replaced.moved.is_empty());

        // A renamed port keeps nothing of the old strip (index and name are the port).
        let mut renamed = other.clone();
        renamed.active_ports[2].name = "Mic".to_owned();
        let change = watch.update(Some(&renamed), &zero(&renamed)).unwrap();
        assert_eq!(change.device, InputDeviceChange::PortsChanged);
        assert_eq!(change.removed, [id(2)]);
        assert_eq!(change.added.len(), 1);
        assert_eq!(change.added[0].name, "Mic");

        let stopped = watch.update(None, &[]).unwrap();
        assert_eq!(stopped.device, InputDeviceChange::Stopped);
        assert_eq!(stopped.removed.len(), 4);
        assert!(stopped.layout.is_empty() && watch.device().is_none());
    }

    #[test]
    fn old_routes_take_the_first_open_ports() {
        let two = device(&[(4, "In 5"), (5, "In 6")]);
        let one = device(&[(4, "In 5")]);
        let legacy = |format| RequestedInputRoute {
            format,
            ..RequestedInputRoute::default()
        };
        assert_eq!(resolve(&legacy(InputFormat::Stereo), &two), route(0, 1, 2));
        assert_eq!(
            resolve(&legacy(InputFormat::MonoLeft), &two),
            route(0, 0, 1)
        );
        assert_eq!(
            resolve(&legacy(InputFormat::MonoRight), &two),
            route(1, 1, 1)
        );
        // One open port: stereo doubles it, mono right falls back to it.
        assert_eq!(resolve(&legacy(InputFormat::Stereo), &one), route(0, 0, 2));
        assert_eq!(
            resolve(&legacy(InputFormat::MonoRight), &one),
            route(0, 0, 1)
        );
        assert_eq!(resolve(&legacy(InputFormat::Stereo), &device(&[])), None);
    }

    #[test]
    fn explicit_ports_are_found_by_index_and_name() {
        let open = device(&[(0, "Mic 1"), (2, "Line 3"), (3, "Line 4")]);
        let stereo = explicit(InputFormat::Stereo, (2, "Line 3"), (3, "Line 4"));
        assert_eq!(resolve(&stereo, &open), route(1, 2, 2));
        let mono = explicit(InputFormat::MonoLeft, (3, "Line 4"), (0, ""));
        assert_eq!(resolve(&mono, &open), route(2, 2, 1));
        // Mono right with explicit ports still reads the left port (legacy).
        let mono = explicit(InputFormat::MonoRight, (0, "Mic 1"), (3, "Line 4"));
        assert_eq!(resolve(&mono, &open), route(0, 0, 1));
        // The same index under another name, or the same name at another index, is another
        // port.
        let renamed = explicit(InputFormat::MonoLeft, (2, "Line 9"), (0, ""));
        assert_eq!(resolve(&renamed, &open), None);
        let moved = explicit(InputFormat::MonoLeft, (1, "Line 3"), (0, ""));
        assert_eq!(resolve(&moved, &open), None);
        // A stereo route needs both ports.
        let half = explicit(InputFormat::Stereo, (2, "Line 3"), (7, "Line 8"));
        assert_eq!(resolve(&half, &open), None);
    }

    #[test]
    fn a_device_change_is_resolved_again() {
        let stereo = explicit(InputFormat::Stereo, (2, "Line 3"), (3, "Line 4"));
        let mono = explicit(InputFormat::MonoLeft, (0, "Mic 1"), (0, ""));
        let routes = [stereo, mono];
        let before = device(&[(0, "Mic 1"), (2, "Line 3"), (3, "Line 4")]);
        assert_eq!(
            resolve_all(&routes, &before),
            [route(1, 2, 2), route(0, 0, 1)]
        );
        // The mic port was closed: the pair moves up, the mic route is unavailable.
        let after = device(&[(2, "Line 3"), (3, "Line 4")]);
        assert_eq!(resolve_all(&routes, &after), [route(0, 1, 2), None]);
        // Another device or driver: explicit routes are unavailable, they do not jump over.
        let other = InputDeviceSnapshot {
            device_name: "Other".to_owned(),
            ..before.clone()
        };
        assert_eq!(resolve_all(&routes, &other), [None, None]);
        let other = InputDeviceSnapshot {
            driver_type: "WASAPI".to_owned(),
            ..before
        };
        assert_eq!(resolve_all(&routes, &other), [None, None]);
    }

    #[test]
    fn identities_formats_and_conversions() {
        assert_eq!(input_device_identity("Mic", "Duplex"), "Mic");
        assert_eq!(input_device_identity("", "Duplex"), "Duplex");
        for code in 0..3 {
            assert_eq!(
                InputFormat::from_code(code).map(InputFormat::code),
                Some(code)
            );
        }
        assert_eq!(InputFormat::from_code(3), None);
        assert_eq!(InputFormat::from_code(-1), None);
        let stereo = route(1, 2, 2).unwrap();
        assert_eq!(stereo.record_channels(), InputChannels::Stereo(1, 2));
        assert_eq!(
            stereo.monitor(),
            InputMonitor {
                left: 1,
                right: Some(2)
            }
        );
        let mono = route(3, 3, 1).unwrap();
        assert_eq!(mono.record_channels(), InputChannels::Mono(3));
        assert_eq!(
            mono.monitor(),
            InputMonitor {
                left: 3,
                right: None
            }
        );
    }

    #[test]
    fn reduced_latency_is_on_by_default_and_gates_the_flag() {
        let on = MonitoringSettings::default();
        assert!(on.reduced_latency);
        let mut session = SessionDesc::default();
        MonitoringSettings {
            reduced_latency: false,
        }
        .apply_to(&mut session);
        assert!(!session.reduced_latency_monitoring);
        on.apply_to(&mut session);
        assert_eq!(MonitoringSettings::of(&session), on);
        assert!(on.skips_compensation(true, false));
        assert!(!on.skips_compensation(false, false));
        let off = MonitoringSettings {
            reduced_latency: false,
        };
        assert!(!off.skips_compensation(true, true));
    }
}
