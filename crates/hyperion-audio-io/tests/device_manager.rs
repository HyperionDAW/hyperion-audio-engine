//! Device manager against fake backends: startup, preflight, output-only and driver-type
//! fallback, settings round trip, driver resets, device removal, watchdog reconnects and the
//! real-time path of the forwarder. Time is a fake clock and devices are manually paced, so the
//! watchdog scenarios are deterministic.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hyperion_audio_io::manager::{ChannelMask, DeviceConfig, DeviceType, ManagerEvent, Notice};
use hyperion_audio_io::{
    AudioIo, AudioIoError, BackendKind, BufferSizes, CallbackFn, DeviceManager, FakeBackend,
    FakeController, OutputMute, Pacing, ShareMode, SimDevice, SimStreamHandle, StreamEvent,
};
use hyperion_rt::HostTime;
use hyperion_testkit::clock::FakeClock;
use hyperion_testkit::rt::GlobalRtWatch;
use hyperion_testkit::timing;

hyperion_testkit::install_rt_guard!();

/// The RT violation counter is process-wide and one test panics on purpose: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// Liveness bound of the waits (not a timing requirement; a loaded machine must not trip it).
const TIMEOUT: Duration = Duration::from_secs(30);

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn fake(kind: BackendKind, devices: Vec<SimDevice>) -> FakeBackend {
    devices.into_iter().fold(
        FakeBackend::new()
            .with_kind(kind)
            .with_pacing(Pacing::Manual),
        FakeBackend::with_device,
    )
}

/// Microphone (default input), speakers (default output), a 4×4 interface.
fn windows_devices() -> Vec<SimDevice> {
    vec![
        SimDevice::new("mic", "Microphone (USB)")
            .with_channels(1, 0)
            .with_default_flags(true, false),
        SimDevice::new("spk", "Speakers")
            .with_channels(0, 2)
            .with_default_flags(false, true),
        SimDevice::new("iface", "Studio Interface")
            .with_channels(4, 4)
            .with_default_flags(false, false),
    ]
}

/// Writes 0.5 on every output sample.
fn tone() -> Box<CallbackFn<impl FnMut(&mut AudioIo<'_>) + Send + 'static>> {
    Box::new(CallbackFn(|io: &mut AudioIo<'_>| io.output.fill(0.5)))
}

struct Rig {
    manager: DeviceManager,
    clock: FakeClock,
    events: Arc<Mutex<Vec<ManagerEvent>>>,
    controllers: Vec<(String, FakeController)>,
}

impl Rig {
    fn new(types: Vec<(&str, FakeBackend, bool)>) -> Self {
        Self::with_callback(types, tone())
    }

    fn with_callback(
        types: Vec<(&str, FakeBackend, bool)>,
        callback: Box<dyn hyperion_audio_io::AudioCallback>,
    ) -> Self {
        let device_types = types
            .into_iter()
            .map(|(name, backend, single)| {
                let controller = backend.controller();
                let ty = DeviceType::new(name, Arc::new(backend));
                (if single { ty.single_device() } else { ty }, controller)
            })
            .collect();
        Self::from_types(device_types, callback)
    }

    fn from_types(
        types: Vec<(DeviceType, FakeController)>,
        callback: Box<dyn hyperion_audio_io::AudioCallback>,
    ) -> Self {
        let clock = FakeClock::new(HostTime::from_nanos(1_000_000_000));
        let controllers = types
            .iter()
            .map(|(ty, controller)| (ty.name().to_owned(), controller.clone()))
            .collect();
        let device_types = types.into_iter().map(|(ty, _)| ty).collect();
        let mut manager =
            DeviceManager::with_clock(device_types, callback, Arc::new(clock.clone()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        manager.set_event_handler(Box::new(move |event| sink.lock().unwrap().push(event)));
        Self {
            manager,
            clock,
            events,
            controllers,
        }
    }

    fn windows() -> Self {
        Self::new(vec![(
            "Windows Audio",
            fake(BackendKind::Wasapi, windows_devices()),
            false,
        )])
    }

    fn controller(&self, ty: &str) -> &FakeController {
        &self
            .controllers
            .iter()
            .find(|(name, _)| name == ty)
            .expect("controller")
            .1
    }

    fn stream(&self) -> Option<SimStreamHandle> {
        let ty = self.manager.current_type_name()?;
        self.controller(ty).last_stream()
    }

    fn notices(&self) -> Vec<Notice> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ManagerEvent::Notice(n) => Some(n.clone()),
                _ => None,
            })
            .collect()
    }

    fn logs(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ManagerEvent::Log(line) => Some(line.clone()),
                _ => None,
            })
            .collect()
    }

    fn has_event(&self, wanted: &ManagerEvent) -> bool {
        self.events.lock().unwrap().contains(wanted)
    }

    /// Simulated time in 500 ms ticks; a running device pulls real time (× `speed`).
    fn run(&mut self, ms: u64, speed: f64) {
        for _ in 0..ms / 500 {
            if let (Some(stream), Some(info)) = (self.stream(), self.manager.stream_info())
                && stream.is_running()
                && !stream.is_invalidated()
                && speed > 0.0
            {
                let periods = (f64::from(info.sample_rate) * 0.5 * speed
                    / f64::from(info.buffer_frames))
                .ceil();
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let periods = periods as u64;
                assert!(stream.step_and_wait(periods, TIMEOUT), "device did not run");
            }
            self.clock.advance(Duration::from_millis(500));
            self.manager.tick();
        }
    }

    /// Ticks without moving the clock until `done` (stream events arrive on another thread).
    fn tick_until(&mut self, mut done: impl FnMut(&Self) -> bool) {
        timing::assert_eventually("manager condition", || {
            self.manager.tick();
            done(self)
        });
    }
}

#[test]
fn saved_setup_is_restored() {
    let _g = serial();
    let mut rig = Rig::windows();
    let saved = DeviceConfig {
        device_type: "Windows Audio".into(),
        output_device: "Studio Interface".into(),
        input_device: "Studio Interface".into(),
        sample_rate: 96_000.0,
        buffer_size: 256,
        input_channels: Some(ChannelMask::from_channels([0, 1, 2, 3])),
        output_channels: Some(ChannelMask::from_channels([2, 3])),
        ..DeviceConfig::default()
    };
    assert_eq!(rig.manager.start(Some(saved.clone())).unwrap(), None);
    let info = rig.manager.stream_info().unwrap().clone();
    assert_eq!(
        (info.sample_rate, info.buffer_frames),
        (96_000, 256),
        "rate and size restored"
    );
    assert_eq!(info.input_channels, vec![0, 1, 2, 3]);
    assert_eq!(info.output_channels, vec![2, 3]);
    assert_eq!(rig.manager.state_to_save(), Some(saved));
    assert!(rig.logs().contains(
        &"[AUDIO] Started Windows Audio / Studio Interface at 96000 Hz, 256 samples, 4 in / 2 out"
            .to_owned()
    ));
    assert!(rig.has_event(&ManagerEvent::DeviceStarting(info)));
}

#[test]
fn stale_saved_device_is_dropped_before_opening() {
    let _g = serial();
    let mut rig = Rig::windows();
    let saved = DeviceConfig {
        device_type: "Windows Audio".into(),
        output_device: "Unplugged Headset".into(),
        sample_rate: 44_100.0,
        ..DeviceConfig::default()
    };
    let attempts = rig.controller("Windows Audio").open_attempts();
    assert_eq!(rig.manager.start(Some(saved)).unwrap(), None);
    // The stale device was never tried: one open, on the defaults.
    assert_eq!(
        rig.controller("Windows Audio").open_attempts(),
        attempts + 1
    );
    assert_eq!(
        rig.logs()[0],
        "[AUDIO] Saved startup device unavailable; using the current default device."
    );
    let setup = rig.manager.current_setup();
    assert_eq!(setup.output_device, "Speakers");
    assert_eq!(setup.input_device, "Microphone (USB)");
    let info = rig.manager.stream_info().unwrap();
    assert_eq!((info.sample_rate, info.buffer_frames), (48_000, 512));
    assert_eq!(
        rig.manager.state_to_save(),
        None,
        "fresh install state kept"
    );
}

#[test]
fn direct_sound_settings_migrate_to_windows_audio() {
    let _g = serial();
    let mut rig = Rig::windows();
    let saved = DeviceConfig {
        device_type: "DirectSound".into(),
        output_device: "Primary Sound Driver".into(),
        input_device: "Microphone (USB)".into(),
        sample_rate: 44_100.0,
        buffer_size: 1024,
        ..DeviceConfig::default()
    };
    assert_eq!(rig.manager.start(Some(saved)).unwrap(), None);
    let setup = rig.manager.current_setup().clone();
    assert_eq!(setup.device_type, "Windows Audio");
    assert_eq!(setup.output_device, "Speakers");
    assert_eq!(setup.input_device, "Microphone (USB)");
    assert_eq!((setup.sample_rate, setup.buffer_size), (44_100.0, 1024));
    assert_eq!(
        rig.manager.state_to_save().unwrap().device_type,
        "Windows Audio"
    );
}

#[test]
fn duplex_rate_mismatch_falls_back_to_output_only() {
    let _g = serial();
    let devices = vec![
        SimDevice::new("mic", "Microphone (USB)")
            .with_channels(1, 0)
            .with_sample_rates(&[44_100], 44_100)
            .with_default_flags(true, false),
        SimDevice::new("spk", "Speakers")
            .with_channels(0, 2)
            .with_sample_rates(&[48_000], 48_000)
            .with_default_flags(false, true),
    ];
    let mut rig = Rig::new(vec![(
        "Windows Audio",
        fake(BackendKind::Wasapi, devices),
        false,
    )]);
    let notice = rig.manager.start(None).unwrap().expect("a notice");
    let Notice::InputUnavailable { error } = &notice else {
        panic!("unexpected notice {notice:?}");
    };
    assert!(
        error.contains("runs on only one of the two devices"),
        "{error}"
    );
    assert!(notice.english().contains("Playback uses output only"));
    assert!(
        rig.logs()
            .iter()
            .any(|l| l.starts_with("[AUDIO] Duplex device start failed: "))
    );
    assert!(
        rig.logs()
            .contains(&"[AUDIO] Started output-only on Speakers".to_owned())
    );
    let info = rig.manager.stream_info().unwrap();
    assert!(info.input_channels.is_empty());
    assert_eq!(info.output_channels, vec![0, 1]);
    // The callback reaches the output.
    let stream = rig.stream().unwrap();
    assert!(stream.step_and_wait(10, TIMEOUT));
    assert!(stream.stats().output_peak > 0.1);
}

#[test]
fn failing_driver_type_falls_back_to_the_next_type() {
    let _g = serial();
    let wasapi = fake(
        BackendKind::Wasapi,
        vec![
            SimDevice::new("spk", "Speakers")
                .with_channels(0, 2)
                .with_default_flags(false, true),
        ],
    );
    wasapi.controller().set_open_error(
        "spk",
        Some(AudioIoError::Backend {
            code: 0x8889_0004,
            message: "device invalidated".into(),
        }),
    );
    let jack = fake(
        BackendKind::Jack,
        vec![
            SimDevice::new("gll", "Generic Low Latency Jack Driver")
                .with_default_flags(false, false),
            SimDevice::new("rtk", "Studio Box A"),
        ],
    );
    let mut rig = Rig::new(vec![("Windows Audio", wasapi, false), ("JACK", jack, true)]);
    let notice = rig.manager.start(None).unwrap().expect("a notice");
    assert_eq!(
        notice.english(),
        "The default audio driver could not start (audio backend error 0x88890004: device \
         invalidated). HyperION is using JACK: Studio Box A."
    );
    assert_eq!(rig.manager.current_type_name(), Some("JACK"));
    assert!(
        rig.logs()
            .contains(&"[AUDIO] Started fallback driver JACK / Studio Box A".to_owned())
    );
    // Output only, on the flagged default driver (never the generic one).
    assert!(rig.manager.stream_info().unwrap().input_channels.is_empty());
    assert_eq!(rig.controller("JACK").open_attempts(), 1);
    // Legacy switched the type as a chosen device, so the fallback is what gets saved.
    let saved = rig.manager.state_to_save().unwrap();
    assert_eq!(saved.device_type, "JACK");
    assert_eq!(saved.output_device, "Studio Box A");
}

#[test]
fn nothing_opens_returns_the_error() {
    let _g = serial();
    let wasapi = fake(
        BackendKind::Wasapi,
        vec![
            SimDevice::new("spk", "Speakers")
                .with_channels(0, 2)
                .with_default_flags(false, true),
        ],
    );
    wasapi.controller().set_busy("spk", true);
    let mut rig = Rig::new(vec![("Windows Audio", wasapi, false)]);
    let err = rig.manager.start(None).unwrap_err();
    assert_eq!(err, AudioIoError::DeviceBusy("spk".into()));
    assert!(!rig.manager.is_running());
    assert!(
        rig.logs()
            .iter()
            .any(|l| l.starts_with("[AUDIO] No audio output device could be opened: "))
    );
}

#[test]
fn settings_round_trip_through_the_manager() {
    let _g = serial();
    let mut rig = Rig::windows();
    assert_eq!(rig.manager.start(None).unwrap(), None);
    assert_eq!(
        rig.manager.state_to_save(),
        None,
        "fresh install stores nothing"
    );

    let chosen = DeviceConfig {
        device_type: "Windows Audio".into(),
        output_device: "Studio Interface".into(),
        input_device: "Studio Interface".into(),
        sample_rate: 96_000.0,
        buffer_size: 128,
        input_channels: Some(ChannelMask::from_channels([0, 1, 2, 3])),
        output_channels: None,
        ..DeviceConfig::default()
    };
    rig.manager.set_setup(&chosen).unwrap();
    let stored = rig.manager.state_to_save();
    assert_eq!(stored.as_ref(), Some(&chosen));

    let mut again = Rig::windows();
    assert_eq!(again.manager.start(stored).unwrap(), None);
    let info = again.manager.stream_info().unwrap();
    assert_eq!((info.sample_rate, info.buffer_frames), (96_000, 128));
    assert_eq!(info.input_channels, vec![0, 1, 2, 3]);
    assert_eq!(info.output_channels, vec![0, 1]);
}

#[test]
fn driver_reset_and_rate_change_reopen_silently() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    let opens = rig.controller("Windows Audio").open_count();
    // Inside the start-up grace the watchdog stays out of the way: only the events act.
    rig.stream().unwrap().request_reset();
    rig.tick_until(|r| r.controller("Windows Audio").open_count() == opens + 1);
    assert!(rig.manager.is_running());
    assert!(
        rig.logs()
            .contains(&"[AUDIO] Driver requested a reset; reopening the device".to_owned())
    );

    rig.stream().unwrap().change_sample_rate(44_100);
    rig.tick_until(|r| {
        r.manager
            .stream_info()
            .is_some_and(|i| i.sample_rate == 44_100)
    });
    assert!(rig.manager.is_running());
    assert!(rig.notices().is_empty());

    rig.stream().unwrap().change_buffer_size(256);
    rig.tick_until(|r| {
        r.manager
            .stream_info()
            .is_some_and(|i| i.buffer_frames == 256)
    });
    assert!(rig.notices().is_empty());
}

/// Engine stand-in for device events while playing: writes 0.5 everywhere, counts calls
/// and catches two streams calling it at once.
struct PlayingEngine {
    inside: Arc<std::sync::atomic::AtomicBool>,
    overlaps: Arc<std::sync::atomic::AtomicU64>,
    calls: Arc<std::sync::atomic::AtomicU64>,
}

impl hyperion_audio_io::AudioCallback for PlayingEngine {
    fn process(&mut self, io: &mut AudioIo<'_>) {
        use std::sync::atomic::Ordering;
        if self.inside.swap(true, Ordering::AcqRel) {
            self.overlaps.fetch_add(1, Ordering::Relaxed);
        }
        io.output.fill(0.5);
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inside.store(false, Ordering::Release);
    }
}

#[test]
fn playing_through_device_events_brings_the_sound_back_each_time() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let _g = serial();
    let overlaps = Arc::new(AtomicU64::new(0));
    let calls = Arc::new(AtomicU64::new(0));
    let engine = Box::new(PlayingEngine {
        inside: Arc::new(AtomicBool::new(false)),
        overlaps: Arc::clone(&overlaps),
        calls: Arc::clone(&calls),
    });
    let mut rig = Rig::with_callback(
        vec![(
            "Windows Audio",
            fake(BackendKind::Wasapi, windows_devices()),
            false,
        )],
        engine,
    );
    let opens = |rig: &Rig| rig.controller("Windows Audio").open_count();
    // The current stream plays: 20 periods reach the callback and the output carries sound.
    let plays = |rig: &mut Rig| {
        let before = calls.load(Ordering::Relaxed);
        let stream = rig.stream().expect("a stream");
        assert!(stream.step_and_wait(20, TIMEOUT), "device did not run");
        assert!(calls.load(Ordering::Relaxed) >= before + 20);
        let stats = stream.stats();
        assert!((stats.output_peak - 0.5).abs() < 1e-6, "{stats:?}");
        assert_eq!(stats.non_finite_samples, 0);
        // Half a second of healthy playing for the watchdog.
        rig.run(500, 1.0);
    };
    let info = |rig: &Rig| {
        let i = rig.manager.stream_info().expect("open");
        (i.sample_rate, i.buffer_frames)
    };

    rig.manager.start(None).unwrap();
    plays(&mut rig);
    rig.run(4_000, 1.0); // past the start-up grace

    // 1. The driver changes the sample rate while playing: one silent reopen at the new rate.
    let n = opens(&rig);
    rig.stream().unwrap().change_sample_rate(44_100);
    rig.tick_until(|r| {
        r.manager
            .stream_info()
            .is_some_and(|i| i.sample_rate == 44_100)
    });
    assert_eq!(opens(&rig), n + 1);
    plays(&mut rig);

    // 2. The driver changes the buffer size.
    let n = opens(&rig);
    rig.stream().unwrap().change_buffer_size(256);
    rig.tick_until(|r| {
        r.manager
            .stream_info()
            .is_some_and(|i| i.buffer_frames == 256)
    });
    assert_eq!(opens(&rig), n + 1);
    assert_eq!(info(&rig), (44_100, 256));
    plays(&mut rig);

    // 3. The driver requests a reset.
    let n = opens(&rig);
    rig.stream().unwrap().request_reset();
    rig.tick_until(|r| opens(r) == n + 1 && r.manager.is_running());
    assert_eq!(info(&rig), (44_100, 256), "a reset keeps the format");
    plays(&mut rig);

    // 4. The user switches to another device, rate and buffer while playing.
    let n = opens(&rig);
    let interface = DeviceConfig {
        device_type: "Windows Audio".into(),
        output_device: "Studio Interface".into(),
        input_device: "Studio Interface".into(),
        sample_rate: 96_000.0,
        buffer_size: 128,
        ..DeviceConfig::default()
    };
    rig.manager.set_setup(&interface).unwrap();
    assert_eq!(opens(&rig), n + 1);
    assert_eq!(info(&rig), (96_000, 128));
    plays(&mut rig);

    // 5. ... and changes only the rate and buffer of that device.
    let n = opens(&rig);
    rig.manager
        .set_setup(&DeviceConfig {
            sample_rate: 48_000.0,
            buffer_size: 64,
            ..interface.clone()
        })
        .unwrap();
    assert_eq!(opens(&rig), n + 1);
    assert_eq!(info(&rig), (48_000, 64));
    plays(&mut rig);

    // 6. The device in use is unplugged: the default device takes over.
    let n = opens(&rig);
    assert!(rig.controller("Windows Audio").remove_device("iface"));
    rig.tick_until(|r| r.manager.current_setup().output_device == "Speakers");
    assert_eq!(opens(&rig), n + 1);
    plays(&mut rig);

    // 7. Plugging it back in does not interrupt the device that plays now.
    let n = opens(&rig);
    rig.controller("Windows Audio").add_device(
        SimDevice::new("iface", "Studio Interface")
            .with_channels(4, 4)
            .with_default_flags(false, false),
    );
    rig.run(2_000, 1.0);
    assert_eq!(opens(&rig), n);
    plays(&mut rig);

    // Each event cost one reopen, nothing called the engine twice at once, nobody was told
    // about a problem and every start was announced after the previous stop.
    assert_eq!(overlaps.load(Ordering::Relaxed), 0);
    assert!(rig.notices().is_empty(), "{:?}", rig.notices());
    let events = rig.events.lock().unwrap();
    let starts = events
        .iter()
        .filter(|e| matches!(e, ManagerEvent::DeviceStarting(_)))
        .count();
    let stops = events
        .iter()
        .filter(|e| matches!(e, ManagerEvent::DeviceStopped))
        .count();
    assert_eq!(starts, 7);
    assert_eq!(stops, 6);
    let mut open = false;
    for event in events.iter() {
        match event {
            ManagerEvent::DeviceStarting(_) => {
                assert!(!open, "started twice without a stop");
                open = true;
            }
            ManagerEvent::DeviceStopped => {
                assert!(open, "stopped without a start");
                open = false;
            }
            _ => {}
        }
    }
}

/// T5: a device that only runs 512 samples. A 256 request opens at 512 and says so, as a
/// notice and as a status the settings page can read; asking for 512 clears it.
#[test]
fn a_buffer_size_the_device_does_not_offer_is_reported() {
    let _g = serial();
    let mut rig = Rig::new(vec![(
        "JACK",
        fake(
            BackendKind::Jack,
            vec![
                SimDevice::new("drv", "Fixed Driver")
                    .with_channels(2, 2)
                    .with_default_flags(true, true)
                    .with_buffer_sizes(BufferSizes::List(vec![512])),
            ],
        ),
        true,
    )]);
    rig.manager.start(None).unwrap();
    assert_eq!(rig.manager.buffer_fallback(), None);
    let mut setup = rig.manager.current_setup().clone();
    setup.buffer_size = 256;
    rig.manager.set_setup(&setup).unwrap();
    assert_eq!(rig.manager.stream_info().unwrap().buffer_frames, 512);
    let fallback = rig
        .manager
        .buffer_fallback()
        .expect("fallback status")
        .clone();
    assert_eq!((fallback.requested, fallback.opened), (256, 512));
    assert_eq!(fallback.offered_text(), "512");
    let wanted = Notice::BufferNotOffered {
        requested: 256,
        opened: 512,
        offered: "512".into(),
    };
    assert_eq!(rig.notices().iter().filter(|n| **n == wanted).count(), 1);
    assert!(
        rig.logs()
            .iter()
            .any(|l| l
                .starts_with("[AUDIO] The audio device does not offer a buffer of 256 samples"))
    );
    setup.buffer_size = 512;
    rig.manager.set_setup(&setup).unwrap();
    assert_eq!(rig.manager.buffer_fallback(), None);
    assert_eq!(rig.notices().iter().filter(|n| **n == wanted).count(), 1);
}

#[test]
fn latency_change_is_reported() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    rig.stream().unwrap().change_latency(0, 100);
    rig.tick_until(|r| {
        r.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, ManagerEvent::LatencyChanged(info) if info.output_latency_frames == 612))
    });
}

#[test]
fn removed_device_switches_to_the_default() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    assert_eq!(rig.manager.current_setup().output_device, "Speakers");
    assert!(rig.controller("Windows Audio").remove_device("spk"));
    rig.tick_until(|r| r.manager.current_setup().output_device == "Studio Interface");
    assert!(rig.manager.is_running());
    assert!(
        rig.logs().contains(
            &"[AUDIO] Speakers was removed; opening the saved or default device".to_owned()
        )
    );
    rig.run(20_000, 1.0);
    assert!(rig.notices().is_empty(), "{:?}", rig.notices());
}

/// What the user sees around an unplug: the chosen interface goes, the default device plays,
/// the stored choice still names the interface; plugging it back in does not interrupt the
/// running device; the next start opens the interface again.
#[test]
fn unplugged_choice_stays_saved_and_replug_does_not_switch() {
    let _g = serial();
    let chosen = DeviceConfig {
        device_type: "Windows Audio".into(),
        output_device: "Studio Interface".into(),
        sample_rate: 48_000.0,
        buffer_size: 256,
        ..DeviceConfig::default()
    };
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    rig.manager.set_setup(&chosen).unwrap();
    assert_eq!(
        rig.manager.current_setup().output_device,
        "Studio Interface"
    );

    assert!(rig.controller("Windows Audio").remove_device("iface"));
    rig.tick_until(|r| r.manager.current_setup().output_device == "Speakers");
    assert!(rig.manager.is_running());
    let stored = rig.manager.state_to_save();
    assert_eq!(
        stored.as_ref().map(|s| s.output_device.as_str()),
        Some("Studio Interface")
    );

    rig.controller("Windows Audio").add_device(
        SimDevice::new("iface", "Studio Interface")
            .with_channels(4, 4)
            .with_default_flags(false, false),
    );
    rig.run(2_000, 1.0);
    assert_eq!(rig.manager.current_setup().output_device, "Speakers");
    drop(rig);

    let mut again = Rig::windows();
    assert_eq!(again.manager.start(stored).unwrap(), None);
    assert_eq!(
        again.manager.current_setup().output_device,
        "Studio Interface"
    );
}

#[test]
fn xruns_reach_the_telemetry() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    let stream = rig.stream().unwrap();
    stream.inject_xrun();
    assert!(stream.step_and_wait(3, TIMEOUT));
    rig.tick_until(|r| r.manager.telemetry().xruns() >= 1);
    assert_eq!(rig.manager.take_perf_report().xruns, 1);
}

#[test]
fn watchdog_reconnects_a_lost_device() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    rig.run(5_000, 1.0);
    assert!(rig.notices().is_empty());
    let opens = rig.controller("Windows Audio").open_count();
    let stream = rig.stream().unwrap();
    stream.disconnect();
    // The loss reaches the manager on the stream's event thread; the first tick that sees it
    // reconnects (the first attempt has no back-off).
    rig.tick_until(|r| r.controller("Windows Audio").open_count() > opens);
    assert_eq!(rig.controller("Windows Audio").open_count(), opens + 1);
    assert!(rig.manager.is_running());
    rig.run(10_000, 1.0);
    assert_eq!(rig.notices(), vec![Notice::Reconnected]);
    assert_eq!(rig.manager.watchdog().reconnects(), 1);
    assert_eq!(rig.manager.take_perf_report().reconnects, 1);
}

#[test]
fn watchdog_reopens_stalled_and_runaway_devices() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    rig.run(5_000, 1.0);
    // Stall: the device stops pulling audio but stays "running". Two bad 1 s windows.
    rig.run(3_000, 0.0);
    assert_eq!(rig.manager.watchdog().reconnects(), 1);
    assert!(
        rig.logs()
            .iter()
            .any(|l| l.contains("(callbacks stalled, rt=0.00)"))
    );
    rig.run(10_000, 1.0);
    assert_eq!(rig.notices(), vec![Notice::Reconnected]);
    // Runaway: five times real time.
    rig.run(3_000, 5.0);
    assert_eq!(rig.manager.watchdog().reconnects(), 2);
    assert!(
        rig.logs()
            .iter()
            .any(|l| l.contains("callbacks running away"))
    );
}

#[test]
fn busy_device_is_retried_with_backoff_and_one_notice() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    rig.run(5_000, 1.0);
    rig.controller("Windows Audio").set_busy("spk", true);
    rig.run(3_000, 0.0); // stalled → incident → first attempt fails
    rig.run(13_000, 0.0); // attempts at +0, +2, +6 s; the next one is due at +14 s
    assert_eq!(rig.manager.watchdog().reconnects(), 3);
    assert_eq!(rig.notices(), vec![Notice::Busy]);
    assert!(!rig.manager.is_running());
    rig.controller("Windows Audio").set_busy("spk", false);
    rig.run(1_000, 1.0); // attempt 4 succeeds
    assert_eq!(rig.manager.watchdog().reconnects(), 4);
    assert!(rig.manager.is_running());
    rig.run(10_000, 1.0);
    assert_eq!(rig.notices(), vec![Notice::Busy, Notice::Reconnected]);
}

#[test]
fn recording_postpones_the_reconnect() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    rig.run(5_000, 1.0);
    rig.manager.set_recording(true);
    rig.run(10_000, 0.0);
    assert_eq!(rig.manager.watchdog().reconnects(), 0);
    assert_eq!(rig.notices(), vec![Notice::RecordingPostponed]);
    rig.manager.set_recording(false);
    rig.run(1_000, 0.0);
    assert_eq!(rig.manager.watchdog().reconnects(), 1);
    rig.run(10_000, 1.0);
    assert_eq!(
        rig.notices(),
        vec![Notice::RecordingPostponed, Notice::Reconnected]
    );
}

#[test]
fn choosing_none_closes_the_device_for_good() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    rig.run(5_000, 1.0);
    let none = DeviceConfig {
        device_type: "Windows Audio".into(),
        ..DeviceConfig::default()
    };
    rig.manager.set_setup(&none).unwrap();
    assert!(!rig.manager.is_running());
    assert!(rig.has_event(&ManagerEvent::DeviceStopped));
    let opens = rig.controller("Windows Audio").open_attempts();
    rig.run(30_000, 1.0);
    assert_eq!(rig.controller("Windows Audio").open_attempts(), opens);
    let saved = rig.manager.state_to_save().unwrap();
    assert!(saved.output_device.is_empty() && saved.input_device.is_empty());
}

#[test]
fn panicking_callback_closes_the_device_and_stays_closed() {
    let _g = serial();
    let callback = Box::new(CallbackFn(|io: &mut AudioIo<'_>| {
        assert!(io.frames == 0, "engine bug");
    }));
    let mut rig = Rig::with_callback(
        vec![(
            "Windows Audio",
            fake(BackendKind::Wasapi, windows_devices()),
            false,
        )],
        callback,
    );
    rig.manager.start(None).unwrap();
    let stream = rig.stream().unwrap();
    stream.step(1);
    rig.tick_until(|r| r.has_event(&ManagerEvent::CallbackPanicked));
    assert!(!rig.manager.is_running());
    let opens = rig.controller("Windows Audio").open_attempts();
    rig.run(30_000, 1.0);
    assert_eq!(rig.controller("Windows Audio").open_attempts(), opens);
    assert!(rig.notices().is_empty());
}

#[test]
fn forwarder_path_does_not_allocate() {
    let _g = serial();
    let mut rig = Rig::windows();
    rig.manager.start(None).unwrap();
    let stream = rig.stream().unwrap();
    assert!(stream.step_and_wait(5, TIMEOUT)); // warm-up
    // No allocation and no marked blocking call on the forwarder path.
    let watch = GlobalRtWatch::start();
    assert!(stream.step_and_wait(500, TIMEOUT));
    watch.assert_clean();
    assert!(hyperion_testkit::rt::guard_installed());
    let report = rig.manager.take_perf_report();
    assert!((report.period_ms - 512.0 / 48.0).abs() < 1e-9);
    // `report.late` (wall-clock gaps above 1.5 periods) is not checked: the subject is
    // allocation, and one lost time slice of a loaded machine makes a late period.
    assert!(rig.manager.telemetry().samples() >= 505 * 512);
}

#[test]
fn an_output_mute_silences_the_running_device_and_every_later_one() {
    let _g = serial();
    let devices = vec![
        SimDevice::new("spk", "Speakers")
            .with_channels(0, 2)
            .with_default_flags(false, true)
            .with_capture(48_000),
    ];
    let mut rig = Rig::new(vec![(
        "Windows Audio",
        fake(BackendKind::Wasapi, devices),
        false,
    )]);
    let mute = OutputMute::default();
    rig.manager.set_output_mute(mute.clone());
    rig.manager.start(None).unwrap();
    let stream = rig.stream().unwrap();
    let watch = GlobalRtWatch::start();
    assert!(stream.step_and_wait(4, TIMEOUT));
    let before = usize::try_from(stream.stats().frames).unwrap();
    mute.mute();
    assert!(mute.is_muted());
    assert!(stream.step_and_wait(8, TIMEOUT));
    // The test sound comes after the engine and is silenced too.
    assert!(rig.manager.play_test_sound_at(0.5));
    assert!(stream.step_and_wait(8, TIMEOUT));
    watch.assert_clean();
    rig.manager.close();
    let heard = stream.captured_output().expect("the device stopped");
    for channel in 0..2 {
        let samples = heard.channel(channel);
        assert!(samples[..before].iter().all(|s| (*s - 0.5).abs() < 1e-6));
        assert!(
            samples[before + 1024..].iter().all(|s| *s == 0.0),
            "silent 1024 frames after the request"
        );
        let step = samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0f32, f32::max);
        assert!(step < 0.001, "no click: {step}");
    }

    // The device comes back during the shutdown: it starts silent.
    rig.manager.start(None).unwrap();
    let again = rig.stream().unwrap();
    assert!(again.step_and_wait(4, TIMEOUT));
    rig.manager.close();
    let heard = again.captured_output().expect("the device stopped");
    assert!(heard.frames() > 0);
    assert!(heard.channel(0).iter().all(|s| *s == 0.0));
}

#[test]
fn test_sound_plays_once_over_the_engine_output() {
    let _g = serial();
    let silence = Box::new(CallbackFn(|io: &mut AudioIo<'_>| io.output.clear()));
    let mut rig = Rig::with_callback(
        vec![(
            "Windows Audio",
            fake(BackendKind::Wasapi, windows_devices()),
            false,
        )],
        silence,
    );
    assert!(!rig.manager.play_test_sound(), "no device is open yet");
    rig.manager.start(None).unwrap();
    let stream = rig.stream().unwrap();
    assert!(stream.step_and_wait(5, TIMEOUT));
    assert!(stream.stats().output_peak < f32::EPSILON);

    // Part of the 0.75 s sound at -40 dBFS, the forwarder path still clean.
    let watch = GlobalRtWatch::start();
    assert!(rig.manager.play_test_sound_at(0.01));
    assert!(stream.step_and_wait(50, TIMEOUT));
    watch.assert_clean();
    let peak = stream.stats().output_peak;
    assert!(peak > 0.009 && peak <= 0.01 + 1e-6, "{peak}");
    // The level never goes above the 0.5 ceiling.
    assert!(rig.manager.play_test_sound_at(4.0));
    assert!(stream.step_and_wait(50, TIMEOUT));
    let peak = stream.stats().output_peak;
    assert!(peak > 0.45 && peak <= 0.5 + 1e-6, "{peak}");

    rig.manager.close();
    assert!(!rig.manager.play_test_sound());
}

#[test]
fn hardware_insert_bridge_sends_and_returns_through_the_device() {
    use hyperion_audio_io::SimInput;
    use hyperion_audio_io::hwio::HardwareIo;
    use std::sync::atomic::{AtomicU32, Ordering};

    let _g = serial();
    let bridge = Arc::new(HardwareIo::new());
    let slot = bridge.acquire_slot().unwrap();
    let returned = Arc::new(AtomicU32::new(0));
    // A Hardware Insert inside the engine: sends 0.25 to physical output 1 and listens on
    // physical input 1, wired back by the simulated loopback.
    let engine = {
        let bridge = Arc::clone(&bridge);
        let returned = Arc::clone(&returned);
        let mut back = [0.0f32; 512];
        Box::new(CallbackFn(move |io: &mut AudioIo<'_>| {
            io.output.clear();
            let frames = io.output.frames();
            bridge.set_slot_outputs(slot, Some(1), None);
            // In two parts, as an insert with automation inside the block does.
            let send = [0.25f32; 512];
            let half = frames / 2;
            let first = bridge.write_send(slot, &send[..half], &send[..half]);
            assert_eq!(first, Some(0));
            let second = bridge.write_send(slot, &send[half..frames], &send[half..frames]);
            assert_eq!(second, Some(half));
            if bridge.read_input(1, half, &mut back[half..frames]) {
                let peak = back[..frames].iter().fold(0f32, |m, s| m.max(s.abs()));
                returned.fetch_max(peak.to_bits(), Ordering::Relaxed);
            }
        }))
    };
    let backend = fake(
        BackendKind::Wasapi,
        vec![
            SimDevice::new("iface", "Studio Interface")
                .with_input_signal(SimInput::Loopback { latency: 1_024 }),
        ],
    );
    let mut rig = Rig::with_callback(vec![("Windows Audio", backend, false)], engine);
    rig.manager.set_hardware_io(Some(Arc::clone(&bridge)));
    rig.manager.start(None).unwrap();
    assert_eq!(bridge.output_channel_count(), 2);
    assert_eq!(bridge.input_channel_count(), 2);
    let stream = rig.stream().unwrap();
    assert!(stream.step_and_wait(2, TIMEOUT));
    let watch = GlobalRtWatch::start();
    assert!(stream.step_and_wait(8, TIMEOUT));
    watch.assert_clean();
    assert!((stream.stats().output_peak - 0.25).abs() < 1e-6);
    let back = f32::from_bits(returned.load(Ordering::Relaxed));
    assert!((back - 0.25).abs() < 1e-6, "{back}");
    assert!(!bridge.is_live(), "outside a device block");

    rig.manager.close();
    assert_eq!(bridge.output_channel_count(), 0);
}

#[test]
fn engine_callback_is_dropped_on_the_owner_thread() {
    struct Probe(Arc<Mutex<Option<std::thread::ThreadId>>>);
    impl hyperion_audio_io::AudioCallback for Probe {
        fn process(&mut self, io: &mut AudioIo<'_>) {
            io.output.fill(0.25);
        }
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            *self.0.lock().unwrap() = Some(std::thread::current().id());
        }
    }

    let _g = serial();
    let dropped_on = Arc::new(Mutex::new(None));
    let rig = Rig::with_callback(
        vec![(
            "Windows Audio",
            fake(BackendKind::Wasapi, windows_devices()),
            false,
        )],
        Box::new(Probe(Arc::clone(&dropped_on))),
    );
    let Rig {
        mut manager,
        controllers,
        ..
    } = rig;
    manager.start(None).unwrap();
    // The fake backend's handles keep the stream state, and with it the forwarder, alive.
    let stream = controllers[0].1.last_stream().unwrap();
    assert!(stream.step_and_wait(4, TIMEOUT));
    drop(manager);
    assert_eq!(
        *dropped_on.lock().unwrap(),
        Some(std::thread::current().id()),
        "dropped with the manager, on its thread"
    );
    drop(stream);
}

/// "Windows Audio" (shared) and "Windows Audio (Exclusive Mode)" over the same interface, whose
/// exclusive mode offers 128..2048 frames.
fn exclusive_rig() -> Rig {
    let interface = || {
        SimDevice::new("iface", "Studio Interface")
            .with_buffer_sizes(BufferSizes::List(vec![128, 256, 512, 1024, 2048]))
    };
    let shared = fake(BackendKind::Wasapi, vec![interface()]);
    let exclusive = fake(BackendKind::Wasapi, vec![interface()]);
    let (shared_ctl, exclusive_ctl) = (shared.controller(), exclusive.controller());
    Rig::from_types(
        vec![
            (
                DeviceType::new("Windows Audio", Arc::new(shared)),
                shared_ctl,
            ),
            (
                DeviceType::new("Windows Audio (Exclusive Mode)", Arc::new(exclusive))
                    .with_share_mode(ShareMode::Exclusive),
                exclusive_ctl,
            ),
        ],
        tone(),
    )
}

fn exclusive_setup(buffer_size: u32) -> DeviceConfig {
    DeviceConfig {
        device_type: "Windows Audio (Exclusive Mode)".into(),
        output_device: "Studio Interface".into(),
        input_device: "Studio Interface".into(),
        sample_rate: 48_000.0,
        buffer_size,
        ..DeviceConfig::default()
    }
}

impl Rig {
    /// Posts `count` clock stalls on the running stream (delivered on its event thread).
    fn clock_stalls(&mut self, count: usize) {
        let stream = self.stream().expect("stream");
        for _ in 0..count {
            stream.post_event(StreamEvent::ClockStalled);
        }
    }

    fn buffer(&self) -> Option<u32> {
        self.manager.stream_info().map(|i| i.buffer_frames)
    }
}

#[test]
fn exclusive_clock_stalls_double_the_buffer_then_fall_back_to_shared() {
    let _g = serial();
    let mut rig = exclusive_rig();
    let saved = exclusive_setup(256);
    assert_eq!(rig.manager.start(Some(saved.clone())).unwrap(), None);
    assert_eq!(rig.buffer(), Some(256));

    // Two stalls, then the window passes: no change.
    rig.clock_stalls(2);
    let ty = "Windows Audio (Exclusive Mode)";
    let opens = rig.controller(ty).open_count();
    rig.tick_until(|r| r.manager.recent_clock_stalls() == 2);
    rig.clock.advance(Duration::from_millis(2_500));
    rig.clock_stalls(1);
    rig.tick_until(|r| r.manager.recent_clock_stalls() == 1);
    assert_eq!(rig.controller(ty).open_count(), opens);
    assert_eq!(rig.buffer(), Some(256));

    // Three in the window: 256 -> 512 -> 1024 -> 2048, one notice and one [PERF] line each.
    rig.clock.advance(Duration::from_millis(2_500));
    for (from, to) in [(256, 512), (512, 1024), (1024, 2048)] {
        rig.clock_stalls(3);
        rig.tick_until(|r| r.buffer() == Some(to));
        assert_eq!(rig.manager.current_type_name(), Some(ty));
        assert!(rig.notices().contains(&Notice::BufferIncreased {
            from,
            to,
            reason: "the device clock stalled 3 times in 2 s".into()
        }));
        assert!(rig.logs().contains(&format!(
            "[PERF] Studio Interface: the device clock stalled 3 times in 2 s at {from} samples; \
             reopening with {to} samples"
        )));
        // The saved setup keeps the requested size.
        assert_eq!(rig.manager.state_to_save(), Some(saved.clone()));
    }

    // Three steps used: the next stalls move the device to the shared type of the backend.
    rig.clock_stalls(3);
    rig.tick_until(|r| r.manager.current_type_name() == Some("Windows Audio"));
    assert!(rig.manager.is_running());
    assert!(rig.notices().contains(&Notice::DriverFallback {
        error: "the device clock stalled 3 times in 2 s".into(),
        driver: "Windows Audio".into(),
        device: "Studio Interface".into(),
    }));
    assert!(
        rig.logs().contains(
            &"[PERF] Studio Interface: the device clock stalled 3 times in 2 s at 2048 samples; \
          switching to Windows Audio"
                .to_owned()
        )
    );
    assert_eq!(rig.manager.state_to_save(), Some(saved.clone()));

    // Shared mode ignores clock stalls (the manager sees them but keeps none).
    let shared_opens = rig.controller("Windows Audio").open_count();
    let seen = rig.manager.clock_stalls_seen();
    rig.clock_stalls(5);
    rig.tick_until(|r| r.manager.clock_stalls_seen() == seen + 5);
    assert_eq!(rig.manager.recent_clock_stalls(), 0);
    assert_eq!(rig.controller("Windows Audio").open_count(), shared_opens);

    // "Reset Device" tries the requested type and size again.
    assert!(rig.manager.restart());
    assert_eq!(rig.manager.current_type_name(), Some(ty));
    assert_eq!(rig.buffer(), Some(256));
    assert_eq!(rig.manager.state_to_save(), Some(saved));
}

/// A fresh install (nothing saved) opens at 48 kHz when the device offers it, even if the
/// device runs at another rate now; a device without 48 kHz keeps the rate it runs at.
#[test]
fn a_fresh_install_opens_at_48k_or_the_device_rate() {
    let _g = serial();
    let open = |rates: &[u32], current: u32| {
        let devices = vec![
            SimDevice::new("spk", "Speakers")
                .with_channels(0, 2)
                .with_sample_rates(rates, current)
                .with_default_flags(false, true),
        ];
        let mut rig = Rig::new(vec![(
            "Windows Audio",
            fake(BackendKind::Wasapi, devices),
            false,
        )]);
        rig.manager.start(None).unwrap();
        let rate = rig.manager.stream_info().unwrap().sample_rate;
        assert!(
            rig.manager.state_to_save().is_none(),
            "nothing becomes explicit"
        );
        rate
    };
    assert_eq!(open(&[44_100, 48_000, 96_000], 44_100), 48_000);
    assert_eq!(open(&[44_100, 96_000], 96_000), 96_000);
    assert_eq!(open(&[44_100], 44_100), 44_100);
}
