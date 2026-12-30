//! Device watchdog, deterministic; matches HyperION 1.x behaviour: a stalled device is reopened.
//!
//! Windows drivers rarely tell the application that a stream died: when another program takes
//! the endpoint, a WASAPI stream stops calling back, calls back about once a second (1 s event
//! time-outs) or spins without waiting. The watchdog therefore measures how much audio the device
//! actually pulled against the wall clock and reopens the device when it is clearly stalled or
//! running away, when it stopped on its own, or when the backend reported an error.
//!
//! Rules (all kept from legacy):
//! * checked every [`WATCH_INTERVAL`]; a changed device setup, device type or a new stream start
//!   gets [`SETTLE_GRACE_MS`] of grace (startup prefill bursts) — except when a failed reconnect
//!   only cleared the device names, which must not delay the retries;
//! * a measurement window is at least 1 s; `ratio = frames pulled / (rate × elapsed)`;
//!   `0.25 ≤ ratio ≤ 4` is healthy, and so is a low ratio while our own callback is busy (a
//!   plug-in stuck in processing is not a lost device, and reopening would wait on it);
//! * one bad window can be a scheduling hiccup, the second in a row is an incident;
//! * reconnect attempts back off 0, 2, 4, 8, 15, 15 … s; while recording, the reconnect waits
//!   (one notice) because reopening the device would end the take;
//! * one "busy" notice per incident when a reconnect fails, one "reconnected" (or "resumed" when
//!   it cleared up without a reconnect) when audio flows again;
//! * a device closed on purpose (or a different explicit choice, e.g. "none") ends the incident.

use core::time::Duration;

use super::Notice;
use super::config::DeviceConfig;

/// How often the owner calls [`Watchdog::check`].
pub const WATCH_INTERVAL: Duration = Duration::from_millis(500);
/// Grace after a setup change or a stream start before anything is measured.
pub const SETTLE_GRACE_MS: f64 = 3000.0;
/// Shortest measurement window.
pub const MIN_WINDOW_MS: f64 = 1000.0;
/// Below this real-time ratio the callbacks have stalled.
pub const STALL_RATIO: f64 = 0.25;
/// Above this real-time ratio the callbacks are running away.
pub const RUNAWAY_RATIO: f64 = 4.0;
/// Shortest and longest delay between reconnect attempts after the first one.
pub const BACKOFF_MS: (f64, f64) = (2000.0, 15_000.0);

/// What the device looks like at one check.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeviceState {
    /// No device is open.
    Closed,
    /// A device is open but not running (stopped by the driver, invalidated).
    Stopped,
    /// The device runs; cumulative counters from [`super::CallbackTelemetry`].
    Running {
        /// Frames pulled through the callback.
        samples: u64,
        /// Callback work time in µs.
        work_micros: u64,
        /// A callback is executing right now.
        callback_active: bool,
        /// Running sample rate.
        sample_rate: f64,
    },
}

/// Inputs of one check.
#[derive(Debug, Clone, Copy)]
pub struct Observation<'a> {
    /// Monotonic time in ms.
    pub now_ms: f64,
    /// The setup in use: device names are empty when no device is open.
    pub setup: &'a DeviceConfig,
    /// Increments every time a stream starts.
    pub start_serial: u64,
    /// Device state.
    pub device: DeviceState,
    /// The backend reported an error since the previous check.
    pub driver_error: bool,
    /// The user's explicit choice (output name, input name); `None` = never chosen.
    pub explicit_choice: Option<(&'a str, &'a str)>,
    /// Recording is in progress (reopening the device would end the take).
    pub recording: bool,
}

/// Why the watchdog stepped in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The backend reported an error.
    DriverError,
    /// A reconnect failed and the device could not be opened.
    DeviceUnavailable,
    /// The device stopped on its own.
    StoppedByDriver,
    /// Far less audio than real time.
    CallbacksStalled,
    /// Far more audio than real time.
    CallbacksRunningAway,
}

impl Problem {
    /// The legacy log wording.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DriverError => "driver error",
            Self::DeviceUnavailable => "device unavailable",
            Self::StoppedByDriver => "stopped by the driver",
            Self::CallbacksStalled => "callbacks stalled",
            Self::CallbacksRunningAway => "callbacks running away",
        }
    }
}

/// What the watchdog asks of its owner.
pub trait WatchdogHost {
    /// Closes the device and reopens `setup` (not as an explicit user choice). Returns `true`
    /// when the device runs again.
    fn restart(&mut self, setup: &DeviceConfig) -> bool;
    /// Shows a notice.
    fn notice(&mut self, notice: Notice);
    /// Writes a log line (legacy `[AUDIO] ...` wording).
    fn log(&mut self, line: &str);
}

#[derive(Debug, Clone, PartialEq)]
struct Watch {
    start_serial: u64,
    window_start_ms: f64,
    window_start_samples: u64,
    window_start_work_micros: u64,
    bad_since_ms: f64,
    next_attempt_ms: f64,
    backoff_ms: f64,
    attempts: u32,
    incident: bool,
    failure_notice_shown: bool,
    recording_notice_shown: bool,
}

impl Watch {
    fn new(start_serial: u64) -> Self {
        Self {
            start_serial,
            window_start_ms: 0.0,
            window_start_samples: 0,
            window_start_work_micros: 0,
            bad_since_ms: -1.0,
            next_attempt_ms: 0.0,
            backoff_ms: 1000.0,
            attempts: 0,
            incident: false,
            failure_notice_shown: false,
            recording_notice_shown: false,
        }
    }

    fn measuring_from(start_serial: u64, now_ms: f64, samples: u64, work_micros: u64) -> Self {
        Self {
            window_start_ms: now_ms,
            window_start_samples: samples,
            window_start_work_micros: work_micros,
            ..Self::new(start_serial)
        }
    }
}

/// The watchdog state machine. Single-threaded: the owner calls [`Watchdog::check`] every
/// [`WATCH_INTERVAL`] on a non-real-time thread.
#[derive(Debug, Clone)]
pub struct Watchdog {
    watch: Watch,
    watched: Option<DeviceConfig>,
    reconnect_setup: DeviceConfig,
    reconnect_choice: Option<(String, String)>,
    grace_until_ms: f64,
    realtime_ratio: f64,
    reconnects: u64,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self::new()
    }
}

fn names_of(setup: &DeviceConfig) -> (&str, &str) {
    (&setup.output_device, &setup.input_device)
}

impl Watchdog {
    /// A watchdog with nothing observed yet.
    pub fn new() -> Self {
        Self {
            watch: Watch::new(0),
            watched: None,
            reconnect_setup: DeviceConfig::default(),
            reconnect_choice: None,
            grace_until_ms: 0.0,
            realtime_ratio: 1.0,
            reconnects: 0,
        }
    }

    /// Real-time ratio of the last completed window (1.0 before the first).
    pub fn realtime_ratio(&self) -> f64 {
        self.realtime_ratio
    }

    /// Reconnect attempts so far.
    pub fn reconnects(&self) -> u64 {
        self.reconnects
    }

    /// `true` during an interruption (until audio flows again or the user picks another device).
    pub fn in_incident(&self) -> bool {
        self.watch.incident
    }

    /// Reconnect attempts in the current incident.
    pub fn attempts(&self) -> u32 {
        self.watch.attempts
    }

    /// One check. Calls `host` for restarts, notices and log lines.
    pub fn check(&mut self, obs: &Observation<'_>, host: &mut dyn WatchdogHost) {
        let now = obs.now_ms;
        let has_device = !obs.setup.output_device.is_empty() || !obs.setup.input_device.is_empty();
        let changed =
            self.watched.as_ref() != Some(obs.setup) || obs.start_serial != self.watch.start_serial;
        if changed {
            // Another device picked (Settings) ends an interruption of the old one.
            if self.watch.incident
                && has_device
                && names_of(obs.setup) != names_of(&self.reconnect_setup)
            {
                self.watch = Watch::new(obs.start_serial);
            }
            self.watched = Some(obs.setup.clone());
            self.watch.start_serial = obs.start_serial;
            // A failed reconnect only cleared the device names: keep retrying without grace.
            if !(self.watch.incident && !has_device) {
                self.grace_until_ms = now + SETTLE_GRACE_MS;
            }
        }
        if now < self.grace_until_ms {
            self.watch.window_start_ms = 0.0;
            self.watch.bad_since_ms = -1.0;
            return;
        }

        let problem = match obs.device {
            _ if obs.driver_error => Problem::DriverError,
            DeviceState::Closed => {
                // Closed on purpose (Settings, shutdown) unless a reconnect failed; a changed
                // explicit choice (Settings > Audio > none) stops the retries.
                let choice = obs
                    .explicit_choice
                    .map(|(o, i)| (o.to_owned(), i.to_owned()));
                if !self.watch.incident || choice != self.reconnect_choice {
                    self.watch = Watch::new(obs.start_serial);
                    return;
                }
                Problem::DeviceUnavailable
            }
            DeviceState::Stopped => Problem::StoppedByDriver,
            DeviceState::Running {
                samples,
                work_micros,
                callback_active,
                sample_rate,
            } => {
                match self.measure(
                    now,
                    samples,
                    work_micros,
                    callback_active,
                    sample_rate,
                    obs,
                    host,
                ) {
                    Some(problem) => problem,
                    None => return,
                }
            }
        };
        self.handle(problem, obs, host);
    }

    #[allow(clippy::too_many_arguments)]
    fn measure(
        &mut self,
        now: f64,
        samples: u64,
        work_micros: u64,
        callback_active: bool,
        sample_rate: f64,
        obs: &Observation<'_>,
        host: &mut dyn WatchdogHost,
    ) -> Option<Problem> {
        let watch = &mut self.watch;
        if watch.window_start_ms <= 0.0 {
            watch.window_start_ms = now;
            watch.window_start_samples = samples;
            watch.window_start_work_micros = work_micros;
            return None;
        }
        // A late or blocked owner thread only lengthens the window; the audio pulled meanwhile is
        // measured over the same span.
        let elapsed_ms = now - watch.window_start_ms;
        if elapsed_ms < MIN_WINDOW_MS {
            return None;
        }
        let expected = sample_rate * elapsed_ms / 1000.0;
        let pulled = samples.saturating_sub(watch.window_start_samples) as f64;
        let ratio = if expected > 0.0 {
            pulled / expected
        } else {
            1.0
        };
        let work_ms = work_micros.saturating_sub(watch.window_start_work_micros) as f64 / 1000.0;
        self.realtime_ratio = ratio;
        watch.window_start_ms = now;
        watch.window_start_samples = samples;
        watch.window_start_work_micros = work_micros;
        let engine_busy = callback_active || work_ms > elapsed_ms * 0.5;
        let healthy =
            (STALL_RATIO..=RUNAWAY_RATIO).contains(&ratio) || (ratio < STALL_RATIO && engine_busy);
        if healthy {
            watch.bad_since_ms = -1.0;
            if watch.incident && ratio >= STALL_RATIO {
                host.log(&format!(
                    "[AUDIO] Device recovered after {} reconnect attempt(s)",
                    watch.attempts
                ));
                // A stall during recording postpones the reconnect; one that cleared up on its
                // own was never reconnected.
                host.notice(if watch.attempts > 0 {
                    Notice::Reconnected
                } else {
                    Notice::Resumed
                });
                *watch = Watch::measuring_from(obs.start_serial, now, samples, work_micros);
            }
            return None;
        }
        // One odd window can be a scheduling hiccup; two in a row are not.
        if watch.bad_since_ms < 0.0 {
            watch.bad_since_ms = now;
            return None;
        }
        Some(if ratio < STALL_RATIO {
            Problem::CallbacksStalled
        } else {
            Problem::CallbacksRunningAway
        })
    }

    fn handle(&mut self, problem: Problem, obs: &Observation<'_>, host: &mut dyn WatchdogHost) {
        let now = obs.now_ms;
        if !self.watch.incident {
            self.watch.incident = true;
            self.reconnect_setup = obs.setup.clone();
            self.reconnect_choice = obs
                .explicit_choice
                .map(|(o, i)| (o.to_owned(), i.to_owned()));
            host.log(&format!(
                "[AUDIO] Device interrupted ({}, rt={:.2})",
                problem.as_str(),
                self.realtime_ratio
            ));
        }
        // Reopening the device ends the take: while recording, only tell the user; the reconnect
        // follows as soon as the recording has stopped.
        if obs.recording {
            if !self.watch.recording_notice_shown {
                self.watch.recording_notice_shown = true;
                host.log("[AUDIO] Reconnect postponed until recording stops");
                host.notice(Notice::RecordingPostponed);
            }
            return;
        }
        if now < self.watch.next_attempt_ms {
            return;
        }
        self.watch.attempts += 1;
        self.reconnects += 1;
        self.watch.backoff_ms = (self.watch.backoff_ms * 2.0).clamp(BACKOFF_MS.0, BACKOFF_MS.1);
        self.watch.next_attempt_ms = now + self.watch.backoff_ms;
        self.watch.bad_since_ms = -1.0;
        self.watch.window_start_ms = 0.0;
        host.log(&format!(
            "[AUDIO] Reconnecting (attempt {})",
            self.watch.attempts
        ));
        let setup = self.reconnect_setup.clone();
        let running = host.restart(&setup);
        if !running && !self.watch.failure_notice_shown {
            self.watch.failure_notice_shown = true;
            host.log("[AUDIO] Reconnect failed; retrying while the device is busy");
            host.notice(Notice::Busy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Host {
        restarts: Vec<f64>,
        restart_ok: bool,
        notices: Vec<Notice>,
        logs: Vec<String>,
        now: f64,
    }

    impl WatchdogHost for Host {
        fn restart(&mut self, _setup: &DeviceConfig) -> bool {
            self.restarts.push(self.now);
            self.restart_ok
        }
        fn notice(&mut self, notice: Notice) {
            self.notices.push(notice);
        }
        fn log(&mut self, line: &str) {
            self.logs.push(line.to_owned());
        }
    }

    fn setup(output: &str) -> DeviceConfig {
        DeviceConfig {
            device_type: "Windows Audio".into(),
            output_device: output.into(),
            input_device: String::new(),
            sample_rate: 48_000.0,
            buffer_size: 480,
            ..DeviceConfig::default()
        }
    }

    /// Drives a watchdog with a device pulling `speed` × real time.
    struct Rig {
        dog: Watchdog,
        host: Host,
        setup: DeviceConfig,
        closed: DeviceConfig,
        serial: u64,
        samples: f64,
        work_micros: u64,
        now: f64,
        speed: f64,
        state: &'static str,
        recording: bool,
        choice: Option<(String, String)>,
        error: bool,
    }

    impl Rig {
        fn new() -> Self {
            let setup = setup("Speakers");
            let mut closed = setup.clone();
            closed.output_device.clear();
            Self {
                dog: Watchdog::new(),
                host: Host {
                    restart_ok: true,
                    ..Host::default()
                },
                choice: Some(("Speakers".into(), String::new())),
                setup,
                closed,
                serial: 1,
                samples: 0.0,
                work_micros: 0,
                now: 0.0,
                speed: 1.0,
                state: "running",
                recording: false,
                error: false,
            }
        }

        /// Advances by `ms` in 500 ms ticks.
        fn run(&mut self, ms: f64) {
            let end = self.now + ms;
            while self.now < end {
                self.now += 500.0;
                if self.state == "running" {
                    self.samples += 48_000.0 * 0.5 * self.speed;
                }
                self.tick();
            }
        }

        fn tick(&mut self) {
            self.host.now = self.now;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let samples = self.samples as u64;
            let device = match self.state {
                "closed" => DeviceState::Closed,
                "stopped" => DeviceState::Stopped,
                _ => DeviceState::Running {
                    samples,
                    work_micros: self.work_micros,
                    callback_active: false,
                    sample_rate: 48_000.0,
                },
            };
            let setup = if self.state == "closed" {
                &self.closed
            } else {
                &self.setup
            };
            let obs = Observation {
                now_ms: self.now,
                setup,
                start_serial: self.serial,
                device,
                driver_error: std::mem::take(&mut self.error),
                explicit_choice: self.choice.as_ref().map(|(o, i)| (o.as_str(), i.as_str())),
                recording: self.recording,
            };
            let restarts = self.host.restarts.len();
            self.dog.check(&obs, &mut self.host);
            if self.host.restarts.len() > restarts {
                if self.host.restart_ok {
                    self.state = "running";
                    self.speed = 1.0;
                    self.serial += 1;
                } else {
                    self.state = "closed";
                }
            }
        }
    }

    #[test]
    fn healthy_device_is_left_alone() {
        let mut rig = Rig::new();
        rig.run(60_000.0);
        assert!(rig.host.restarts.is_empty());
        assert!(rig.host.notices.is_empty());
        assert!((rig.dog.realtime_ratio() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn startup_burst_and_silence_inside_the_grace_never_reopen() {
        let mut rig = Rig::new();
        // 1 s prefill burst at 5×, then 1.5 s of silence: all inside the 3 s grace.
        rig.speed = 5.0;
        rig.run(1000.0);
        rig.speed = 0.0;
        rig.run(1500.0);
        rig.speed = 1.0;
        rig.run(20_000.0);
        assert!(rig.host.restarts.is_empty());
        assert!(rig.host.notices.is_empty());
    }

    #[test]
    fn stall_is_detected_after_two_bad_windows_and_reconnected() {
        let mut rig = Rig::new();
        // Grace ends at 3.5 s; 1 s windows then close at 4.5, 5.5, 6.5 s …
        rig.run(4500.0);
        rig.speed = 0.0;
        rig.run(1000.0); // window 1 bad
        assert!(rig.host.restarts.is_empty());
        rig.run(1000.0); // window 2 bad → reconnect
        assert_eq!(rig.host.restarts.len(), 1);
        assert_eq!(
            rig.host.logs[0],
            "[AUDIO] Device interrupted (callbacks stalled, rt=0.00)"
        );
        assert_eq!(rig.host.logs[1], "[AUDIO] Reconnecting (attempt 1)");
        // The restarted stream settles (grace) and then reports recovery once.
        rig.run(10_000.0);
        assert_eq!(rig.host.notices, vec![Notice::Reconnected]);
        assert!(!rig.dog.in_incident());
        assert_eq!(rig.dog.reconnects(), 1);
    }

    #[test]
    fn engine_busy_low_ratio_is_not_a_stall() {
        let mut rig = Rig::new();
        rig.run(5000.0);
        rig.speed = 0.1;
        // Our callback used more than half of each window: a plug-in, not the device.
        for _ in 0..20 {
            rig.work_micros += 400_000;
            rig.run(500.0);
        }
        assert!(rig.host.restarts.is_empty());
    }

    #[test]
    fn runaway_device_is_reopened() {
        let mut rig = Rig::new();
        rig.run(4500.0); // aligned with the measurement windows
        rig.speed = 5.0;
        rig.run(2000.0);
        assert_eq!(rig.host.restarts.len(), 1);
        assert!(rig.host.logs[0].contains("callbacks running away"));
    }

    #[test]
    fn driver_stop_and_driver_error_reopen_without_user_action() {
        let mut rig = Rig::new();
        rig.run(5000.0);
        rig.state = "stopped";
        rig.run(500.0);
        assert_eq!(rig.host.restarts.len(), 1);
        assert!(rig.host.logs[0].contains("stopped by the driver"));
        rig.run(10_000.0);
        assert_eq!(rig.host.notices, vec![Notice::Reconnected]);

        rig.error = true;
        rig.run(500.0);
        assert_eq!(rig.host.restarts.len(), 2);
        assert!(rig.host.logs.iter().any(|l| l.contains("driver error")));
    }

    #[test]
    fn busy_device_backs_off_and_shows_one_notice() {
        let mut rig = Rig::new();
        rig.host.restart_ok = false;
        rig.run(5000.0);
        rig.state = "stopped";
        rig.run(30_000.0);
        // Attempts at +0, +2, +4 (6), +8 (14), +15 (29) s after the incident.
        let first = rig.host.restarts[0];
        let offsets: Vec<f64> = rig.host.restarts.iter().map(|t| t - first).collect();
        assert_eq!(offsets, vec![0.0, 2000.0, 6000.0, 14_000.0, 29_000.0]);
        assert_eq!(rig.host.notices, vec![Notice::Busy]);
        // The device is free again: next attempt succeeds, recovery is reported.
        rig.host.restart_ok = true;
        rig.run(30_000.0);
        assert_eq!(rig.host.notices, vec![Notice::Busy, Notice::Reconnected]);
        assert!(!rig.dog.in_incident());
    }

    #[test]
    fn choosing_none_stops_the_retries() {
        let mut rig = Rig::new();
        rig.host.restart_ok = false;
        rig.run(5000.0);
        rig.state = "stopped";
        rig.run(3000.0);
        let attempts = rig.host.restarts.len();
        assert!(attempts >= 1);
        rig.choice = Some((String::new(), String::new()));
        rig.run(60_000.0);
        assert_eq!(rig.host.restarts.len(), attempts);
        assert!(!rig.dog.in_incident());
    }

    #[test]
    fn recording_postpones_the_reconnect_with_one_notice() {
        let mut rig = Rig::new();
        rig.run(5000.0);
        rig.recording = true;
        rig.state = "stopped";
        rig.run(10_000.0);
        assert!(rig.host.restarts.is_empty());
        assert_eq!(rig.host.notices, vec![Notice::RecordingPostponed]);
        assert!(
            rig.host
                .logs
                .contains(&"[AUDIO] Reconnect postponed until recording stops".into())
        );
        rig.recording = false;
        rig.run(500.0);
        assert_eq!(rig.host.restarts.len(), 1);
        rig.run(10_000.0);
        assert_eq!(
            rig.host.notices,
            vec![Notice::RecordingPostponed, Notice::Reconnected]
        );
    }

    #[test]
    fn stall_that_clears_up_during_recording_reports_resumed() {
        let mut rig = Rig::new();
        rig.run(5000.0);
        rig.recording = true;
        rig.speed = 0.0;
        rig.run(3000.0);
        assert_eq!(rig.host.notices, vec![Notice::RecordingPostponed]);
        rig.speed = 1.0;
        rig.run(2000.0);
        assert_eq!(
            rig.host.notices,
            vec![Notice::RecordingPostponed, Notice::Resumed]
        );
        assert!(rig.host.restarts.is_empty());
    }

    #[test]
    fn closed_device_without_incident_is_not_watched() {
        let mut rig = Rig::new();
        rig.state = "closed";
        rig.run(30_000.0);
        assert!(rig.host.restarts.is_empty());
        assert!(rig.host.notices.is_empty());
    }

    #[test]
    fn picking_another_device_ends_the_incident() {
        let mut rig = Rig::new();
        rig.host.restart_ok = false;
        rig.run(5000.0);
        rig.state = "stopped";
        rig.run(1000.0);
        assert!(rig.dog.in_incident());
        // The user opens another device in Settings.
        rig.setup = setup("Headphones");
        rig.choice = Some(("Headphones".into(), String::new()));
        rig.state = "running";
        rig.serial += 1;
        rig.run(500.0);
        assert!(!rig.dog.in_incident());
        let restarts = rig.host.restarts.len();
        rig.run(20_000.0);
        assert_eq!(rig.host.restarts.len(), restarts);
    }
}
