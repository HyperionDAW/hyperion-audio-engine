//! Control Room: the Main and Phones monitor routes.
//!
//! The engine renders one stereo master. Main and Phones are two independent hardware
//! destinations for it: each has its own output pair, gain (0..=1.5), mute and enable switch
//! (1.x: behaviour reference only). A route whose pair is missing on the device, disabled or at
//! zero gain is silence; Main is never substituted for Phones. A route with one usable output, or
//! with the same output on both sides, gets the mono fold `(L + R) / 2`. A mute, a new gain and
//! the enable switch fade over [`MONITOR_MUTE_SECONDS`]; a gain that stays is applied as it is.
//! Where both routes use the same output their signals add.
//!
//! The control side writes the settings into [`ControlRoomShared`] (atomics, any thread); the
//! audio thread reads them once per chunk in [`ControlRoom::route`] and publishes which routes
//! reach a device output.
//!
//! Phones can listen to a cue mix instead of the master ([`ControlRoomConfig::phones_cue`],
//! as in 1.x): the engine hands the finished block of that mix to
//! [`ControlRoom::route_with`]; without one (no such mix, mix disabled, no cue block this
//! chunk) Phones carries the master. Main always carries the master.
//!
//! Each route also publishes the peak (L, R) of what it plays, after its gain and mute, until
//! the UI takes it ([`ControlRoomShared::take_main_peak`],
//! [`ControlRoomShared::take_phones_peak`]).
//!
//! The audio thread also publishes that a device with outputs is running; the stream owner
//! calls [`ControlRoomShared::device_stopped`] when the device goes away, which clears that
//! and the route flags.

use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use hyperion_core::{AudioView, AudioViewMut};
use hyperion_rt::AtomicF32;

/// Seconds a monitor mute takes to close or open, and a new gain or the enable switch to arrive.
pub const MONITOR_MUTE_SECONDS: f64 = 0.005;
/// Highest monitor gain (linear).
pub const MONITOR_GAIN_MAX: f32 = 1.5;
/// Gains at or below this are silence.
const SILENT_GAIN: f32 = 0.000_001;

/// Settings of one monitor route.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorRoute {
    /// Device output channel of the left side (`None`: not assigned).
    pub left: Option<u16>,
    /// Device output channel of the right side (`None`: not assigned).
    pub right: Option<u16>,
    /// The route is switched on.
    pub enabled: bool,
    /// Linear monitor gain, limited to `0..=`[`MONITOR_GAIN_MAX`]; not finite means silence.
    pub gain: f32,
    /// Monitor mute.
    pub muted: bool,
}

impl MonitorRoute {
    /// The default Main route: outputs 0 and 1, on, unity gain.
    pub const MAIN: Self = Self {
        left: Some(0),
        right: Some(1),
        enabled: true,
        gain: 1.0,
        muted: false,
    };
    /// The default Phones route: no outputs, off, unity gain.
    pub const OFF: Self = Self {
        left: None,
        right: None,
        enabled: false,
        gain: 1.0,
        muted: false,
    };
}

/// Settings of both monitor routes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControlRoomConfig {
    /// The Main (speaker) route.
    pub main: MonitorRoute,
    /// The Phones route.
    pub phones: MonitorRoute,
    /// The cue mix Phones listens to (index into the session's cue mixes), `None` for the
    /// master (−1 for the master).
    pub phones_cue: Option<u8>,
}

impl Default for ControlRoomConfig {
    fn default() -> Self {
        Self {
            main: MonitorRoute::MAIN,
            phones: MonitorRoute::OFF,
            phones_cue: None,
        }
    }
}

/// One route's settings as atomics.
#[derive(Debug)]
struct RouteShared {
    /// Output channel, −1 for none.
    left: AtomicI32,
    right: AtomicI32,
    enabled: AtomicBool,
    gain: AtomicF32,
    muted: AtomicBool,
    /// Published by the audio thread: the route is on and reaches a device output.
    available: AtomicBool,
    /// Published by the audio thread: the highest sample (L, R) the route played since the
    /// last take.
    peak: [AtomicF32; 2],
}

impl RouteShared {
    fn new(route: MonitorRoute) -> Self {
        Self {
            left: AtomicI32::new(channel_code(route.left)),
            right: AtomicI32::new(channel_code(route.right)),
            enabled: AtomicBool::new(route.enabled),
            gain: AtomicF32::new(route.gain),
            muted: AtomicBool::new(route.muted),
            available: AtomicBool::new(false),
            peak: [AtomicF32::new(0.0), AtomicF32::new(0.0)],
        }
    }

    fn take_peak(&self) -> [f32; 2] {
        [
            self.peak[0].swap(0.0, Ordering::Relaxed),
            self.peak[1].swap(0.0, Ordering::Relaxed),
        ]
    }

    fn publish_peak(&self, left: f32, right: f32) {
        for (slot, value) in self.peak.iter().zip([left, right]) {
            if value > 0.0 {
                slot.fetch_max(value, Ordering::Relaxed);
            }
        }
    }

    fn set(&self, route: MonitorRoute) {
        self.left.store(channel_code(route.left), Ordering::Relaxed);
        self.right
            .store(channel_code(route.right), Ordering::Relaxed);
        self.enabled.store(route.enabled, Ordering::Relaxed);
        self.gain.store(route.gain, Ordering::Relaxed);
        self.muted.store(route.muted, Ordering::Relaxed);
    }

    fn get(&self) -> MonitorRoute {
        MonitorRoute {
            left: u16::try_from(self.left.load(Ordering::Relaxed)).ok(),
            right: u16::try_from(self.right.load(Ordering::Relaxed)).ok(),
            enabled: self.enabled.load(Ordering::Relaxed),
            gain: self.gain.load(Ordering::Relaxed),
            muted: self.muted.load(Ordering::Relaxed),
        }
    }
}

fn channel_code(channel: Option<u16>) -> i32 {
    channel.map_or(-1, i32::from)
}

/// Monitor settings shared between the control side and the audio thread.
#[derive(Debug)]
pub struct ControlRoomShared {
    main: RouteShared,
    phones: RouteShared,
    share_outputs: AtomicBool,
    /// Cue mix of the Phones route, −1 for the master.
    phones_cue: AtomicI32,
    /// Published by the audio thread: the last chunk went to a device with outputs.
    device_running: AtomicBool,
}

impl Default for ControlRoomShared {
    fn default() -> Self {
        let config = ControlRoomConfig::default();
        Self {
            main: RouteShared::new(config.main),
            phones: RouteShared::new(config.phones),
            share_outputs: AtomicBool::new(false),
            phones_cue: AtomicI32::new(-1),
            device_running: AtomicBool::new(false),
        }
    }
}

impl ControlRoomShared {
    /// Replaces the settings of both routes; heard from the next chunk. Any thread.
    pub fn set(&self, config: ControlRoomConfig) {
        self.main.set(config.main);
        self.phones.set(config.phones);
        self.phones_cue
            .store(config.phones_cue.map_or(-1, i32::from), Ordering::Relaxed);
    }

    /// The current settings.
    pub fn config(&self) -> ControlRoomConfig {
        ControlRoomConfig {
            main: self.main.get(),
            phones: self.phones.get(),
            phones_cue: self.phones_cue().and_then(|cue| u8::try_from(cue).ok()),
        }
    }

    /// The cue mix Phones listens to, `None` for the master. The audio thread reads this
    /// once per chunk to pick the feed it passes to [`ControlRoom::route_with`].
    pub fn phones_cue(&self) -> Option<usize> {
        usize::try_from(self.phones_cue.load(Ordering::Relaxed)).ok()
    }

    /// The last chunk went to a device with at least one output. Stays set until
    /// [`Self::device_stopped`].
    pub fn output_device_running(&self) -> bool {
        self.device_running.load(Ordering::Relaxed)
    }

    /// The device stopped: no output is running and no route reaches one. The settings stay. Any
    /// thread.
    pub fn device_stopped(&self) {
        self.device_running.store(false, Ordering::Relaxed);
        self.main.available.store(false, Ordering::Relaxed);
        self.phones.available.store(false, Ordering::Relaxed);
        self.share_outputs.store(false, Ordering::Relaxed);
        self.main.take_peak();
        self.phones.take_peak();
    }

    /// The Main route is on and reached a device output in the last chunk.
    pub fn main_available(&self) -> bool {
        self.main.available.load(Ordering::Relaxed)
    }

    /// The Phones route is on and reached a device output in the last chunk.
    pub fn phones_available(&self) -> bool {
        self.phones.available.load(Ordering::Relaxed)
    }

    /// Both routes are live and use at least one common device output (their signals add).
    pub fn routes_share_outputs(&self) -> bool {
        self.share_outputs.load(Ordering::Relaxed)
    }

    /// The highest sample (L, R, linear) the Main route played since the last call, after its
    /// gain and mute, then starts again from 0: the Control Room's Main meter, for a UI that
    /// applies its own decay. 0 while the route is off, muted or silent. A mono-folded route
    /// shows the same value on both sides. Any thread.
    pub fn take_main_peak(&self) -> [f32; 2] {
        self.main.take_peak()
    }

    /// [`Self::take_main_peak`] for the Phones route (what it plays: the master or its cue
    /// mix).
    pub fn take_phones_peak(&self) -> [f32; 2] {
        self.phones.take_peak()
    }
}

/// The pair of device channels a route plays on: both sides when both exist, the one usable
/// side twice (mono fold) when only one exists, `None` when neither does.
fn resolve(left: i32, right: i32, outputs: usize) -> Option<(usize, usize)> {
    let valid = |channel: i32| usize::try_from(channel).ok().filter(|c| *c < outputs);
    match (valid(left), valid(right)) {
        (Some(l), Some(r)) => Some((l, r)),
        (Some(c), None) | (None, Some(c)) => Some((c, c)),
        (None, None) => None,
    }
}

/// Audio-thread side of the Control Room.
#[derive(Debug, Clone, Copy)]
pub struct ControlRoom {
    main: RouteFade,
    phones: RouteFade,
    /// Channels of the device in the last block, `None` before the first one.
    outputs: Option<usize>,
}

impl ControlRoom {
    /// A Control Room for a stream at `sample_rate`.
    pub fn new(sample_rate: f64) -> Self {
        let frames = sample_rate * MONITOR_MUTE_SECONDS;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a step in 0..=1 is representable in f32 up to rounding"
        )]
        let step = if frames.is_finite() && frames >= 1.0 {
            (1.0 / frames) as f32
        } else {
            1.0
        };
        Self {
            main: RouteFade::new(step),
            phones: RouteFade::new(step),
            outputs: None,
        }
    }

    /// Writes the stereo `master` to the device `output` through both routes. Every output
    /// channel no route plays on is silence. Real-time safe.
    pub fn route(
        &mut self,
        shared: &ControlRoomShared,
        master: &AudioView<'_>,
        output: &mut AudioViewMut<'_>,
    ) {
        self.route_with(shared, master, None, output);
    }

    /// Like [`Self::route`], with the Phones route playing `phones_feed` instead of the
    /// master when there is one: the finished stereo block (mix gain and mute applied) of the
    /// cue mix [`ControlRoomShared::phones_cue`] names, or `None` when that mix does not
    /// exist, is disabled or has no block in this chunk. Main plays the master either way.
    /// Real-time safe.
    pub fn route_with(
        &mut self,
        shared: &ControlRoomShared,
        master: &AudioView<'_>,
        phones_feed: Option<&AudioView<'_>>,
        output: &mut AudioViewMut<'_>,
    ) {
        output.clear();
        let outputs = output.num_channels();
        shared.device_running.store(outputs > 0, Ordering::Relaxed);
        let pair = |route: &RouteShared| {
            if route.enabled.load(Ordering::Relaxed) {
                resolve(
                    route.left.load(Ordering::Relaxed),
                    route.right.load(Ordering::Relaxed),
                    outputs,
                )
            } else {
                None
            }
        };
        let main = pair(&shared.main);
        let phones = pair(&shared.phones);
        shared
            .main
            .available
            .store(main.is_some(), Ordering::Relaxed);
        shared
            .phones
            .available
            .store(phones.is_some(), Ordering::Relaxed);
        let share = match (main, phones) {
            (Some(m), Some(p)) => m.0 == p.0 || m.0 == p.1 || m.1 == p.0 || m.1 == p.1,
            _ => false,
        };
        shared.share_outputs.store(share, Ordering::Relaxed);

        // The first block, and the first one on a device with other channels, starts at the
        // settings: there is nothing to fade from.
        let start = self.outputs != Some(outputs);
        self.outputs = Some(outputs);
        self.main.follow(&shared.main, main, start);
        self.phones.follow(&shared.phones, phones, start);
        play(&shared.main, &mut self.main, master, output);
        play(
            &shared.phones,
            &mut self.phones,
            phones_feed
                .filter(|feed| feed.num_channels() > 0)
                .unwrap_or(master),
            output,
        );
    }
}

/// What the audio thread keeps of one route between blocks: where its mute and its gain are on
/// their way to the settings. A route that is switched off counts as gain 0 on the pair it had.
#[derive(Debug, Clone, Copy)]
struct RouteFade {
    /// Part of a whole fade per sample.
    step: f32,
    /// Mute level (1 open, 0 muted) and where it goes.
    level: f32,
    muted: bool,
    /// The gain moves from `from` to `to`; `way` is how far it is (1 arrived).
    from: f32,
    to: f32,
    way: f32,
    /// The outputs the route plays on, or played on last.
    pair: Option<(usize, usize)>,
    /// The route is on and has outputs.
    on: bool,
}

impl RouteFade {
    const fn new(step: f32) -> Self {
        Self {
            step,
            level: 1.0,
            muted: false,
            from: 0.0,
            to: 0.0,
            way: 1.0,
            pair: None,
            on: false,
        }
    }

    /// Takes the settings for the next block. `pair` is `None` while the route is off or has no
    /// output; `start` skips the gain fade.
    fn follow(&mut self, route: &RouteShared, pair: Option<(usize, usize)>, start: bool) {
        self.muted = route.muted.load(Ordering::Relaxed);
        let gain = match pair {
            Some(_) => monitor_gain(route.gain.load(Ordering::Relaxed)),
            None => 0.0,
        };
        // A route that plays and gets other outputs plays there at its gain at once; one that
        // was off opens from silence, also when its fade-out was still on other outputs.
        let moved = pair.is_some() && pair != self.pair;
        if start || moved {
            self.pair = pair;
            if !self.on {
                self.arrive(0.0);
            }
        }
        if start || (moved && self.on) || (self.muted && self.level <= 0.0) {
            self.arrive(gain);
        } else if gain.to_bits() != self.to.to_bits() {
            self.from = self.gain();
            self.to = gain;
            self.way = 0.0;
        }
        self.on = pair.is_some();
    }

    fn arrive(&mut self, gain: f32) {
        self.from = gain;
        self.to = gain;
        self.way = 1.0;
    }

    /// The gain now; exactly the setting once the fade has arrived.
    #[inline]
    fn gain(&self) -> f32 {
        if self.way < 1.0 {
            self.from + (self.to - self.from) * self.way
        } else {
            self.to
        }
    }

    /// Nothing of the route is heard in the next block.
    fn is_silent(&self) -> bool {
        let settled = self.level.to_bits() == (if self.muted { 0.0f32 } else { 1.0 }).to_bits();
        let arrived = self.way >= 1.0;
        (settled && (self.muted || (arrived && self.to <= SILENT_GAIN))) || (arrived && !self.on)
    }

    /// Moves both fades by one sample and returns the factor for it.
    #[inline]
    fn advance(&mut self) -> f32 {
        self.level = if self.muted {
            (self.level - self.step).max(0.0)
        } else {
            (self.level + self.step).min(1.0)
        };
        if self.way < 1.0 {
            self.way = (self.way + self.step).min(1.0);
        }
        self.gain() * self.level
    }
}

/// The gain setting as it is played: limited, and not finite is silence.
fn monitor_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, MONITOR_GAIN_MAX)
    } else {
        0.0
    }
}

/// Adds `master` to the route's pair with its gain and mute fades.
fn play(
    route: &RouteShared,
    fade: &mut RouteFade,
    master: &AudioView<'_>,
    output: &mut AudioViewMut<'_>,
) {
    let Some((left, right)) = fade.pair else {
        return;
    };
    if master.num_channels() == 0 || fade.is_silent() {
        return;
    }
    let frames = output.frames().min(master.frames());
    let source_left = &master.channel(0)[..frames];
    let source_right = &master.channel(usize::from(master.num_channels() > 1))[..frames];
    // Every channel of the route gets the same curve.
    let start = *fade;
    let mut end = start;
    let mut peaks = [0.0f32; 2];
    if left == right {
        let mut peak = 0.0f32;
        for ((o, a), b) in output.channel_mut(left)[..frames]
            .iter_mut()
            .zip(source_left)
            .zip(source_right)
        {
            let y = (*a + *b) * 0.5 * end.advance();
            peak = peak.max(y.abs());
            *o += y;
        }
        peaks = [peak, peak];
    } else {
        for (side, (channel, source)) in [(left, source_left), (right, source_right)]
            .into_iter()
            .enumerate()
        {
            let mut fade = start;
            let mut peak = 0.0f32;
            for (o, s) in output.channel_mut(channel)[..frames].iter_mut().zip(source) {
                let y = *s * fade.advance();
                peak = peak.max(y.abs());
                *o += y;
            }
            end = fade;
            peaks[side] = peak;
        }
    }
    *fade = end;
    // A route that is off shows nothing, also while its end still fades.
    if end.on {
        route.publish_peak(peaks[0], peaks[1]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    const FRAMES: usize = 64;

    /// A stereo master: left `0.5`, right `-0.25`.
    fn master() -> AudioBuffer {
        let mut buffer = AudioBuffer::new(2, FRAMES);
        buffer.channel_mut(0).fill(0.5);
        buffer.channel_mut(1).fill(-0.25);
        buffer
    }

    /// Routes one block to `outputs` channels pre-filled with garbage.
    fn run(room: &mut ControlRoom, shared: &ControlRoomShared, outputs: usize) -> AudioBuffer {
        let master = master();
        let mut out = AudioBuffer::new(outputs, FRAMES);
        out.view_mut().fill(9.0);
        room.route(shared, &master.view(), &mut out.view_mut());
        out
    }

    fn all(buffer: &AudioBuffer, channel: usize, value: f32) -> bool {
        buffer
            .channel(channel)
            .iter()
            .all(|s| (*s - value).abs() < 1e-7)
    }

    #[test]
    fn the_default_room_plays_the_master_on_the_first_pair() {
        let shared = ControlRoomShared::default();
        let mut room = ControlRoom::new(48_000.0);
        let out = run(&mut room, &shared, 4);
        assert!(all(&out, 0, 0.5) && all(&out, 1, -0.25));
        assert!(all(&out, 2, 0.0) && all(&out, 3, 0.0));
        assert!(shared.main_available() && !shared.phones_available());
        assert!(!shared.routes_share_outputs());
        // A mono device gets the fold; no device channel at all is fine.
        let mono = run(&mut room, &shared, 1);
        assert!(all(&mono, 0, 0.125));
        let none = run(&mut room, &shared, 0);
        assert_eq!(none.num_channels(), 0);
        assert!(!shared.main_available());
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "exact gains")]
    fn each_route_publishes_the_peak_it_played_until_taken() {
        let shared = ControlRoomShared::default();
        let mut room = ControlRoom::new(48_000.0);
        assert_eq!(shared.take_main_peak(), [0.0, 0.0]);
        // Main at half gain on 0/1; Phones mono-folded on output 2 at unity.
        shared.set(ControlRoomConfig {
            main: MonitorRoute {
                gain: 0.5,
                ..MonitorRoute::MAIN
            },
            phones: MonitorRoute {
                left: Some(2),
                right: None,
                enabled: true,
                gain: 1.0,
                muted: false,
            },
            phones_cue: None,
        });
        run(&mut room, &shared, 4);
        assert_eq!(shared.take_main_peak(), [0.25, 0.125]);
        assert_eq!(shared.take_phones_peak(), [0.125, 0.125]);
        // Taken: nothing until the next block.
        assert_eq!(shared.take_main_peak(), [0.0, 0.0]);
        // A route that is off or without outputs plays nothing and shows nothing.
        shared.set(ControlRoomConfig {
            phones: MonitorRoute::OFF,
            ..shared.config()
        });
        run(&mut room, &shared, 4);
        assert_eq!(shared.take_phones_peak(), [0.0, 0.0]);
        assert_eq!(shared.take_main_peak(), [0.25, 0.125]);
        run(&mut room, &shared, 4);
        shared.device_stopped();
        assert_eq!(shared.take_main_peak(), [0.0, 0.0]);
    }

    #[test]
    fn main_and_phones_are_separate_pairs_with_their_own_gain() {
        let shared = ControlRoomShared::default();
        let config = ControlRoomConfig {
            main: MonitorRoute {
                gain: 0.5,
                ..MonitorRoute::MAIN
            },
            phones: MonitorRoute {
                left: Some(2),
                right: Some(3),
                enabled: true,
                gain: 4.0,
                muted: false,
            },
            phones_cue: None,
        };
        shared.set(config);
        assert_eq!(shared.config(), config);
        let mut room = ControlRoom::new(48_000.0);
        let out = run(&mut room, &shared, 4);
        assert!(all(&out, 0, 0.25) && all(&out, 1, -0.125));
        // The gain is limited to 1.5.
        assert!(all(&out, 2, 0.75) && all(&out, 3, -0.375));
        assert!(shared.main_available() && shared.phones_available());
        assert!(!shared.routes_share_outputs());

        // Phones on a pair the device does not have: silence, never Main instead.
        let out = run(&mut room, &shared, 2);
        assert!(all(&out, 0, 0.25) && all(&out, 1, -0.125));
        assert!(!shared.phones_available());

        // Main off: its outputs are silent, Phones still plays.
        shared.set(ControlRoomConfig {
            main: MonitorRoute {
                enabled: false,
                ..config.main
            },
            ..config
        });
        let out = run(&mut room, &shared, 4);
        assert!(all(&out, 0, 0.0) && all(&out, 1, 0.0));
        assert!(all(&out, 2, 0.75));
        assert!(!shared.main_available());
    }

    #[test]
    fn shared_and_single_outputs_add_and_fold() {
        let shared = ControlRoomShared::default();
        shared.set(ControlRoomConfig {
            main: MonitorRoute::MAIN,
            // One usable side (output 7 does not exist): mono fold on output 1.
            phones: MonitorRoute {
                left: Some(7),
                right: Some(1),
                enabled: true,
                gain: 1.0,
                muted: false,
            },
            phones_cue: None,
        });
        let mut room = ControlRoom::new(48_000.0);
        let out = run(&mut room, &shared, 2);
        assert!(all(&out, 0, 0.5));
        assert!(all(&out, 1, -0.25 + 0.125));
        assert!(shared.routes_share_outputs());

        // The same output on both sides is a fold as well; zero and invalid gains are silence.
        shared.set(ControlRoomConfig {
            main: MonitorRoute {
                left: Some(1),
                right: Some(1),
                ..MonitorRoute::MAIN
            },
            phones: MonitorRoute {
                left: Some(0),
                right: None,
                enabled: true,
                gain: f32::NAN,
                muted: false,
            },
            phones_cue: None,
        });
        let out = run(&mut room, &shared, 2);
        assert!(all(&out, 0, 0.0) && all(&out, 1, 0.125));
        assert!(shared.phones_available() && !shared.routes_share_outputs());
    }

    #[test]
    fn a_monitor_mute_fades_over_five_milliseconds() {
        let shared = ControlRoomShared::default();
        // 5 ms at 8 kHz: 40 frames.
        let mut room = ControlRoom::new(8_000.0);
        run(&mut room, &shared, 2);
        let muted = ControlRoomConfig {
            main: MonitorRoute {
                muted: true,
                ..MonitorRoute::MAIN
            },
            ..ControlRoomConfig::default()
        };
        shared.set(muted);
        let down = run(&mut room, &shared, 2);
        let left = down.channel(0);
        assert!(left[0] < 0.5 && left[0] > 0.48);
        assert!((left[19] - 0.25).abs() < 1e-3);
        assert!(left.windows(2).take(39).all(|w| w[1] < w[0]));
        assert!(left[41..].iter().all(|s| *s == 0.0));
        // Both sides share the curve.
        for (l, r) in left.iter().zip(down.channel(1)) {
            assert!((l + 2.0 * r).abs() < 1e-6);
        }
        // Muted stays silent and still counts as a live route.
        let out = run(&mut room, &shared, 2);
        assert!(all(&out, 0, 0.0) && all(&out, 1, 0.0));
        assert!(shared.main_available());
        // Unmuting is the mirror image.
        shared.set(ControlRoomConfig::default());
        let up = run(&mut room, &shared, 2);
        assert!(up.channel(0)[0] > 0.0 && up.channel(0)[0] < 0.02);
        assert!(up.channel(0)[41..].iter().all(|s| (*s - 0.5).abs() < 1e-7));
    }

    /// The largest step between neighbouring samples, the last sample of the block before
    /// included.
    fn largest_step(before: f32, samples: &[f32]) -> f32 {
        let mut last = before;
        samples.iter().fold(0.0f32, |step, s| {
            let now = (s - last).abs();
            last = *s;
            step.max(now)
        })
    }

    /// A steady tone (0.5) while the gain is dragged and the routes are switched: the output
    /// moves by no more per sample than a five-millisecond fade of that change does, in blocks
    /// of any size, and arrives at the exact setting.
    #[test]
    #[allow(clippy::float_cmp, reason = "a settled gain is exact")]
    fn a_new_gain_and_the_enable_switch_fade_over_five_milliseconds() {
        let on = |gain: f32| MonitorRoute {
            gain,
            ..MonitorRoute::MAIN
        };
        let off = |gain: f32| MonitorRoute {
            enabled: false,
            ..on(gain)
        };
        let gone = MonitorRoute {
            left: None,
            right: None,
            ..MonitorRoute::MAIN
        };
        // The settings one after the other and the gain each one ends at.
        let steps = [
            (on(1.0), 1.0f32),
            (on(0.9), 0.9),
            (on(0.2), 0.2),
            (on(1.5), 1.5),
            (off(1.5), 0.0),
            (on(1.5), 1.5),
            (on(0.0), 0.0),
            (on(0.7), 0.7),
            (gone, 0.0),
            (on(1.0), 1.0),
        ];
        for frames in [1usize, 32, 64, 500] {
            let shared = ControlRoomShared::default();
            let mut room = ControlRoom::new(48_000.0);
            let mut master = AudioBuffer::new(2, frames);
            master.channel_mut(0).fill(0.5);
            master.channel_mut(1).fill(-0.25);
            let mut out = AudioBuffer::new(2, frames);
            let mut before = 0.5f32;
            let mut gain_before = 1.0f32;
            for (route, gain) in steps {
                shared.set(ControlRoomConfig {
                    main: route,
                    ..ControlRoomConfig::default()
                });
                // 5 ms at 48 kHz: 240 frames, one more for rounding.
                let allowed = 0.5 * (gain - gain_before).abs() / 240.0 + 1e-6;
                let mut played = 0;
                while played < 241 {
                    room.route(&shared, &master.view(), &mut out.view_mut());
                    let step = largest_step(before, out.channel(0));
                    assert!(step <= allowed, "{step} > {allowed} at {gain}, {frames}");
                    for (l, r) in out.channel(0).iter().zip(out.channel(1)) {
                        assert!((l + 2.0 * r).abs() < 1e-6);
                    }
                    before = out.channel(0)[frames - 1];
                    played += frames;
                }
                room.route(&shared, &master.view(), &mut out.view_mut());
                assert!(out.channel(0).iter().all(|s| *s == 0.5 * gain));
                before = 0.5 * gain;
                gain_before = gain;
            }
        }
    }

    /// Turning the gain on while it still moves goes on from where it is, and turning a route
    /// back on in the middle of its fade-out does not jump either.
    #[test]
    fn a_change_in_the_middle_of_a_fade_goes_on_from_there() {
        let shared = ControlRoomShared::default();
        let mut room = ControlRoom::new(48_000.0);
        run(&mut room, &shared, 2);
        let mut before = 0.5f32;
        for (enabled, gain) in [
            (true, 0.4),
            (true, 0.9),
            (false, 0.9),
            (true, 0.9),
            (true, 0.1),
            (false, 1.0),
            (true, 1.0),
        ] {
            shared.set(ControlRoomConfig {
                main: MonitorRoute {
                    gain,
                    enabled,
                    ..MonitorRoute::MAIN
                },
                ..ControlRoomConfig::default()
            });
            // 64 of the 240 frames of a fade.
            let out = run(&mut room, &shared, 2);
            assert!(largest_step(before, out.channel(0)) <= 0.5 / 240.0 + 1e-6);
            before = out.channel(0)[FRAMES - 1];
        }
    }

    /// The gain changed under a closed mute: opening it is the mute fade at the new gain.
    #[test]
    fn a_gain_set_while_muted_is_there_when_the_mute_opens() {
        let shared = ControlRoomShared::default();
        let mut room = ControlRoom::new(8_000.0);
        let main = |gain: f32, muted: bool| ControlRoomConfig {
            main: MonitorRoute {
                gain,
                muted,
                ..MonitorRoute::MAIN
            },
            ..ControlRoomConfig::default()
        };
        shared.set(main(1.0, true));
        run(&mut room, &shared, 2);
        shared.set(main(0.5, true));
        let out = run(&mut room, &shared, 2);
        assert!(all(&out, 0, 0.0) && all(&out, 1, 0.0));
        shared.set(main(0.5, false));
        let up = run(&mut room, &shared, 2);
        // 40 frames of a straight line to 0.25.
        assert!((up.channel(0)[19] - 0.125).abs() < 1e-3);
        assert!(up.channel(0)[41..].iter().all(|s| (*s - 0.25).abs() < 1e-7));
    }

    /// What an offline render meets: a room nobody has touched. Every sample passes bit for
    /// bit from the first one on, and a steady gain is a plain multiplication.
    #[test]
    fn a_steady_gain_is_a_plain_multiplication_from_the_first_sample() {
        for gain in [1.0f32, 0.3, 1.5] {
            let shared = ControlRoomShared::default();
            shared.set(ControlRoomConfig {
                main: MonitorRoute {
                    gain,
                    ..MonitorRoute::MAIN
                },
                ..ControlRoomConfig::default()
            });
            let mut room = ControlRoom::new(48_000.0);
            let mut x = 0.37f32;
            for _ in 0..8 {
                let mut master = AudioBuffer::new(2, FRAMES);
                for channel in 0..2 {
                    for s in master.channel_mut(channel) {
                        x = 3.9 * x * (1.0 - x);
                        *s = x - 0.5;
                    }
                }
                let mut out = AudioBuffer::new(2, FRAMES);
                room.route(&shared, &master.view(), &mut out.view_mut());
                for channel in 0..2 {
                    for (o, s) in out.channel(channel).iter().zip(master.channel(channel)) {
                        assert_eq!(o.to_bits(), (s * gain).to_bits());
                    }
                }
            }
        }
    }

    /// Main on 0/1, Phones on 2/3, Phones listening to cue mix 1.
    fn phones_on_a_cue() -> ControlRoomShared {
        let shared = ControlRoomShared::default();
        shared.set(ControlRoomConfig {
            phones: MonitorRoute {
                left: Some(2),
                right: Some(3),
                enabled: true,
                gain: 0.5,
                ..MonitorRoute::OFF
            },
            phones_cue: Some(1),
            ..ControlRoomConfig::default()
        });
        shared
    }

    #[test]
    fn phones_play_the_cue_feed_and_main_keeps_the_master() {
        let shared = phones_on_a_cue();
        assert_eq!(shared.phones_cue(), Some(1));
        assert_eq!(shared.config().phones_cue, Some(1));
        let mut room = ControlRoom::new(48_000.0);
        let master = master();
        let mut cue = AudioBuffer::new(2, FRAMES);
        cue.channel_mut(0).fill(0.2);
        cue.channel_mut(1).fill(0.8);
        let mut out = AudioBuffer::new(4, FRAMES);
        room.route_with(
            &shared,
            &master.view(),
            Some(&cue.view()),
            &mut out.view_mut(),
        );
        assert!(all(&out, 0, 0.5) && all(&out, 1, -0.25));
        // The cue block through the Phones gain.
        assert!(all(&out, 2, 0.1) && all(&out, 3, 0.4));
    }

    #[test]
    fn phones_fall_back_to_the_master_without_a_cue_feed() {
        let shared = phones_on_a_cue();
        let mut room = ControlRoom::new(48_000.0);
        let master = master();
        let mut out = AudioBuffer::new(4, FRAMES);
        room.route_with(&shared, &master.view(), None, &mut out.view_mut());
        assert!(all(&out, 2, 0.25) && all(&out, 3, -0.125));
        // `route` is the same thing.
        let mut plain = AudioBuffer::new(4, FRAMES);
        room.route(&shared, &master.view(), &mut plain.view_mut());
        assert!(all(&plain, 2, 0.25) && all(&plain, 3, -0.125));
        // Back to the master by setting.
        shared.set(ControlRoomConfig::default());
        assert_eq!(shared.phones_cue(), None);
        assert_eq!(shared.config().phones_cue, None);
    }

    #[test]
    fn a_stopped_device_clears_the_published_flags_and_keeps_the_settings() {
        let shared = phones_on_a_cue();
        let mut room = ControlRoom::new(48_000.0);
        assert!(!shared.output_device_running());
        let _ = run(&mut room, &shared, 4);
        assert!(shared.output_device_running());
        assert!(shared.main_available() && shared.phones_available());
        let before = shared.config();
        shared.device_stopped();
        assert!(!shared.output_device_running());
        assert!(!shared.main_available() && !shared.phones_available());
        assert!(!shared.routes_share_outputs());
        assert_eq!(shared.config(), before);
        // A device without outputs is not a running output device.
        let _ = run(&mut room, &shared, 0);
        assert!(!shared.output_device_running());
    }
}
