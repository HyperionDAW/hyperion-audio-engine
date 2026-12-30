//! MIDI input hot-plug policy.
//!
//! The control thread calls [`enable_new_inputs`] whenever the port list may have changed: on a
//! hot-plug event and every [`POLL_INTERVAL`] (notifications can be missed behind drivers and USB
//! hubs). Rules:
//!
//! * A never-seen input opens when "Turn on new MIDI devices" is on (default) — and on the first
//!   run (no `midi_sync.xml` yet) every closed input opens once, because the saved device state
//!   lists only enabled inputs and cannot tell "switched off" from "never enabled" (one-time
//!   migration, [`PolicyOutcome::migrated`]).
//! * Inputs the user switched off are known and stay off.
//! * An input that disappears and comes back while wanted is closed and opened again (the old
//!   handle died with the unplug).
//! * Notices name what happened ([`Notice::text`] is the English text, before
//!   localisation).

use std::collections::HashMap;
use std::time::Duration;

use crate::{MidiDirection, MidiPortInfo};

/// How often the control thread re-checks the port list even without a hot-plug event.
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// What [`InputWatch`] needs from the device layer (a fake in tests).
pub trait InputPorts {
    /// The input is open (enabled).
    fn is_enabled(&self, id: &str) -> bool;
    /// Opens or closes the input.
    fn set_enabled(&mut self, id: &str, on: bool);
}

/// Result of one [`InputWatch::update`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchResult {
    /// Names of never-seen inputs that were opened.
    pub connected: Vec<String>,
    /// Names of inputs that came back and were reopened.
    pub reconnected: Vec<String>,
    /// Names of inputs that disappeared (they stay wanted).
    pub disconnected: Vec<String>,
    /// Names of inputs that appeared but were left off (the user's choice or setting).
    pub ignored: Vec<String>,
    /// The known-input list grew: save the settings.
    pub known_changed: bool,
}

impl WatchResult {
    /// Inputs opened by this update.
    pub fn opened(&self) -> usize {
        self.connected.len() + self.reconnected.len()
    }

    /// The notices to show, in this order (connected, reconnected, ignored, disconnected).
    pub fn notices(&self) -> impl Iterator<Item = (Notice, &str)> {
        fn tag(kind: Notice, names: &[String]) -> impl Iterator<Item = (Notice, &str)> {
            names.iter().map(move |n| (kind, n.as_str()))
        }
        tag(Notice::Connected, &self.connected)
            .chain(tag(Notice::Reconnected, &self.reconnected))
            .chain(tag(Notice::Ignored, &self.ignored))
            .chain(tag(Notice::Disconnected, &self.disconnected))
    }
}

/// Kind of hot-plug notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// A never-seen input was opened.
    Connected,
    /// An input came back and was reopened.
    Reconnected,
    /// An input appeared and was left off.
    Ignored,
    /// An input disappeared.
    Disconnected,
}

impl Notice {
    /// The English text (the localisation key); the device name follows after a space.
    pub const fn text(self) -> &'static str {
        match self {
            Self::Connected => "MIDI device connected and turned on:",
            Self::Reconnected => "MIDI device reconnected:",
            Self::Ignored => "MIDI device connected (off in Audio Settings):",
            Self::Disconnected => "MIDI device disconnected:",
        }
    }

    /// `"<text> <name>"`.
    pub fn format(self, name: &str) -> String {
        format!("{} {name}", self.text())
    }
}

/// Tracks which inputs are present and wanted across updates (control thread).
#[derive(Debug, Clone)]
pub struct InputWatch {
    present: Vec<String>,
    wanted: Vec<String>,
    names: HashMap<String, String>,
    first: bool,
}

impl Default for InputWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl InputWatch {
    /// A watch that has not seen any port list yet (the first update reports nothing).
    pub fn new() -> Self {
        Self {
            present: Vec::new(),
            wanted: Vec::new(),
            names: HashMap::new(),
            first: true,
        }
    }

    /// Applies the policy to the inputs plugged in now. `devices` may contain output ports;
    /// they are skipped. `known` is every input ever seen (persisted, grows here).
    pub fn update(
        &mut self,
        devices: &[MidiPortInfo],
        known: &mut Vec<String>,
        auto_enable_new: bool,
        ports: &mut impl InputPorts,
    ) -> WatchResult {
        let mut r = WatchResult::default();
        let mut now: Vec<String> = Vec::new();
        for d in devices
            .iter()
            .filter(|d| d.direction == MidiDirection::Input)
        {
            let id = d.id.0.as_str();
            if now.iter().any(|n| n == id) {
                continue;
            }
            now.push(id.to_owned());
            self.names.insert(id.to_owned(), d.name.clone());
            let appeared = !self.present.iter().any(|p| p == id);
            if !known.iter().any(|k| k == id) {
                known.push(id.to_owned());
                r.known_changed = true;
                if auto_enable_new && !ports.is_enabled(id) {
                    ports.set_enabled(id, true);
                    if !self.first {
                        r.connected.push(d.name.clone());
                    }
                } else if !self.first && !ports.is_enabled(id) {
                    r.ignored.push(d.name.clone());
                }
            } else if appeared && !self.first && self.wanted.iter().any(|w| w == id) {
                // The old handle died with the unplug: close and open again.
                ports.set_enabled(id, false);
                ports.set_enabled(id, true);
                r.reconnected.push(d.name.clone());
            } else if appeared && !self.first {
                r.ignored.push(d.name.clone());
            }
            if ports.is_enabled(id) {
                if !self.wanted.iter().any(|w| w == id) {
                    self.wanted.push(id.to_owned());
                }
            } else if !appeared || self.first {
                // Switched off while plugged in.
                self.wanted.retain(|w| w != id);
            }
        }
        for id in &self.present {
            if !now.contains(id) {
                let name = self
                    .names
                    .get(id)
                    .filter(|n| !n.is_empty())
                    .cloned()
                    .unwrap_or_else(|| id.clone());
                r.disconnected.push(name);
            }
        }
        self.present = now;
        self.first = false;
        r
    }

    /// The input is wanted (open, or was open when it disappeared).
    pub fn is_wanted(&self, id: &str) -> bool {
        self.wanted.iter().any(|w| w == id)
    }
}

/// Outcome of [`enable_new_inputs`]: what the caller persists and logs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PolicyOutcome {
    /// What changed.
    pub result: WatchResult,
    /// The one-time first-run migration happened (log [`MIGRATION_LOG`] once).
    pub migrated: bool,
    /// Save `midi_sync.xml` (the known-input list grew).
    pub save_sync_settings: bool,
    /// Save the device state (enabled inputs changed).
    pub save_device_state: bool,
}

/// The log line of the first-run migration.
pub const MIGRATION_LOG: &str = "[MIDI] One-time input migration: closed MIDI inputs opened once; \
from now on only never-seen inputs are opened automatically.";

/// One check of the port list (module docs). `settings_existed` is whether `midi_sync.xml`
/// existed at start-up; it becomes `true` after the migration. `known` is the persisted list
/// (`SyncSettings::known_midi_inputs`); `auto_enable_new` the "Turn on new MIDI devices" flag.
pub fn enable_new_inputs(
    watch: &mut InputWatch,
    devices: &[MidiPortInfo],
    known: &mut Vec<String>,
    settings_existed: &mut bool,
    auto_enable_new: bool,
    ports: &mut impl InputPorts,
) -> PolicyOutcome {
    let first_run = !*settings_existed;
    let result = watch.update(devices, known, first_run || auto_enable_new, ports);
    let migrated = result.known_changed && first_run;
    if migrated {
        *settings_existed = true;
    }
    PolicyOutcome {
        save_sync_settings: result.known_changed,
        save_device_state: result.known_changed || result.opened() > 0,
        migrated,
        result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MidiBackendKind, MidiPortId};

    #[derive(Default)]
    struct FakePorts {
        enabled: Vec<String>,
        log: Vec<(String, bool)>,
    }

    impl InputPorts for FakePorts {
        fn is_enabled(&self, id: &str) -> bool {
            self.enabled.iter().any(|e| e == id)
        }
        fn set_enabled(&mut self, id: &str, on: bool) {
            self.log.push((id.to_owned(), on));
            self.enabled.retain(|e| e != id);
            if on {
                self.enabled.push(id.to_owned());
            }
        }
    }

    fn input(id: &str) -> MidiPortInfo {
        MidiPortInfo {
            id: MidiPortId(id.into()),
            name: format!("{id} name"),
            direction: MidiDirection::Input,
            backend: MidiBackendKind::Virtual,
            manufacturer: None,
            supports_midi2: false,
            is_virtual: true,
        }
    }

    fn output(id: &str) -> MidiPortInfo {
        MidiPortInfo {
            direction: MidiDirection::Output,
            ..input(id)
        }
    }

    #[test]
    fn first_run_opens_all_once_then_only_new_ones() {
        let mut watch = InputWatch::new();
        let mut ports = FakePorts::default();
        let mut known = Vec::new();
        let mut existed = false;
        let devices = [input("a"), output("a"), input("b")];
        let out = enable_new_inputs(
            &mut watch,
            &devices,
            &mut known,
            &mut existed,
            false,
            &mut ports,
        );
        assert!(out.migrated && existed);
        assert!(out.save_sync_settings && out.save_device_state);
        assert_eq!(known, ["a", "b"]);
        assert_eq!(ports.enabled, ["a", "b"]);
        // First update: no notices.
        assert_eq!(out.result.notices().count(), 0);

        // The user switches b off; a new device c appears with auto-enable off.
        ports.set_enabled("b", false);
        let devices = [input("a"), input("b"), input("c")];
        let out = enable_new_inputs(
            &mut watch,
            &devices,
            &mut known,
            &mut existed,
            false,
            &mut ports,
        );
        assert!(!out.migrated);
        assert_eq!(ports.enabled, ["a"]);
        let notices: Vec<String> = out.result.notices().map(|(k, n)| k.format(n)).collect();
        assert_eq!(
            notices,
            ["MIDI device connected (off in Audio Settings): c name"]
        );
        assert!(out.save_sync_settings && out.save_device_state);
    }

    #[test]
    fn new_device_opens_with_auto_enable() {
        let mut watch = InputWatch::new();
        let mut ports = FakePorts::default();
        let mut known = vec!["a".to_owned()];
        let mut existed = true;
        ports.set_enabled("a", true);
        enable_new_inputs(
            &mut watch,
            &[input("a")],
            &mut known,
            &mut existed,
            true,
            &mut ports,
        );
        let out = enable_new_inputs(
            &mut watch,
            &[input("a"), input("n")],
            &mut known,
            &mut existed,
            true,
            &mut ports,
        );
        assert_eq!(out.result.connected, ["n name"]);
        assert_eq!(
            Notice::Connected.format("n name"),
            "MIDI device connected and turned on: n name"
        );
        assert!(ports.is_enabled("n"));
        assert_eq!(out.result.opened(), 1);
    }

    #[test]
    fn unplug_and_replug_reopens_a_wanted_input_and_off_stays_off() {
        let mut watch = InputWatch::new();
        let mut ports = FakePorts::default();
        let mut known = vec!["a".to_owned(), "b".to_owned()];
        let mut existed = true;
        ports.set_enabled("a", true);
        let both = [input("a"), input("b")];
        enable_new_inputs(
            &mut watch,
            &both,
            &mut known,
            &mut existed,
            true,
            &mut ports,
        );
        assert!(watch.is_wanted("a") && !watch.is_wanted("b"));

        let out = enable_new_inputs(&mut watch, &[], &mut known, &mut existed, true, &mut ports);
        assert_eq!(out.result.disconnected, ["a name", "b name"]);
        assert!(!out.save_device_state);
        assert!(watch.is_wanted("a"));

        ports.log.clear();
        let out = enable_new_inputs(
            &mut watch,
            &both,
            &mut known,
            &mut existed,
            true,
            &mut ports,
        );
        assert_eq!(out.result.reconnected, ["a name"]);
        assert_eq!(out.result.ignored, ["b name"]);
        assert_eq!(ports.log, [("a".to_owned(), false), ("a".to_owned(), true)]);
        assert!(!ports.is_enabled("b"));
        let texts: Vec<String> = out.result.notices().map(|(k, n)| k.format(n)).collect();
        assert_eq!(
            texts,
            [
                "MIDI device reconnected: a name",
                "MIDI device connected (off in Audio Settings): b name"
            ]
        );
        assert!(out.save_device_state);
    }

    #[test]
    fn switching_off_while_plugged_in_drops_wanted() {
        let mut watch = InputWatch::new();
        let mut ports = FakePorts::default();
        let mut known = vec!["a".to_owned()];
        let mut existed = true;
        ports.set_enabled("a", true);
        let a = [input("a")];
        enable_new_inputs(&mut watch, &a, &mut known, &mut existed, true, &mut ports);
        ports.set_enabled("a", false);
        enable_new_inputs(&mut watch, &a, &mut known, &mut existed, true, &mut ports);
        assert!(!watch.is_wanted("a"));
        enable_new_inputs(&mut watch, &[], &mut known, &mut existed, true, &mut ports);
        let out = enable_new_inputs(&mut watch, &a, &mut known, &mut existed, true, &mut ports);
        assert_eq!(out.result.ignored, ["a name"]);
        assert!(!ports.is_enabled("a"));
    }
}
