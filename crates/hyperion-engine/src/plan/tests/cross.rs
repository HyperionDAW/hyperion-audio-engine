//! Keys and sends that cross the pattern mixers and the track mixer ([`crate::plan::cross`]),
//! measured in the sound.
//!
//! The scene: pattern 0 plays on track 1, pattern 1 on track 2; each has a constant level on
//! its mixer channels 1 and 2 while a note is held (beats 0 to 3 of its 4). Track 3 plays a
//! constant level, track 4 is a bus.

use super::*;
use crate::console::ConsoleDesc;
use crate::pattern::{
    BuildOptions, LaneDesc, LaneSourceDesc, MixerChannelDesc, NoteDesc, PatternClipRef,
    PatternDesc, PatternSetDesc, PatternSetSnapshot,
};
use crate::session::{
    CrossKeyDesc, CrossSendDesc, KeyTarget, LaneInstrumentDesc, MixPoint, PatternChainDesc,
    PatternChannelRef, PatternConsoleDesc,
};
use crate::transport::PlayMode;

/// The levels of channel 1 and 2 of both patterns.
const LEVELS: [[f32; 2]; 2] = [[0.08, 0.1], [0.12, 0.14]];
/// The level of track 3.
const DC: f32 = 0.16;
/// Hosts of the patterns, the plain track and the bus.
const HOSTS: [u64; 2] = [1, 2];
const PLAIN: u64 = 3;
const BUS: u64 = 4;

/// Plays 1 while a note is held.
struct Held {
    notes: i32,
}

impl Processor for Held {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let mut events = ctx.events_in.iter().peekable();
        for i in 0..ctx.main.frames() {
            while let Some(e) = events.next_if(|e| e.frame as usize <= i) {
                match e.body {
                    EventBody::NoteOn { .. } => self.notes += 1,
                    EventBody::NoteOff { .. } => self.notes = (self.notes - 1).max(0),
                    _ => {}
                }
            }
            for ch in 0..ctx.main.num_channels() {
                ctx.main.channel_mut(ch)[i] = if self.notes > 0 { 1.0 } else { 0.0 };
            }
        }
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        self.notes = 0;
    }
}

fn channel(pattern: u16, channel: u8) -> MixPoint {
    MixPoint::PatternChannel(PatternChannelRef { pattern, channel })
}

fn track(id: u64) -> MixPoint {
    MixPoint::Track(TrackId(id))
}

fn generator(pattern: usize, channel: u16) -> u16 {
    10 * pattern as u16 + channel
}

/// The two patterns, `edit` changes their mixers (pattern, channels).
fn patterns(edit: impl Fn(usize, &mut Vec<MixerChannelDesc>)) -> Arc<PatternSetSnapshot> {
    let pattern = |p: usize| {
        let lane = |c: u16| LaneDesc {
            source: LaneSourceDesc::Plugin {
                generator: generator(p, c),
            },
            mixer_channel: i32::from(c),
            notes: vec![NoteDesc {
                id: 1,
                beat: 0.0,
                length: 3.0,
                ..NoteDesc::default()
            }],
            ..LaneDesc::default()
        };
        // Without the EQ: its flat bands round in the last bits, which hides whether two ways
        // meet at the same sample.
        let mut plain = MixerChannelDesc::default();
        plain.eq.bypass = true;
        let mut mixer = vec![plain; 4];
        edit(p, &mut mixer);
        PatternDesc {
            length_steps: 16,
            lanes: vec![lane(1), lane(2)],
            mixer,
            ..PatternDesc::default()
        }
    };
    let desc = PatternSetDesc {
        patterns: vec![pattern(0), pattern(1)],
    };
    Arc::new(PatternSetSnapshot::build(&desc, &BuildOptions::default()).0)
}

/// Lets `track` play `pattern` from beat 0 on, twice.
fn play(track: &mut TrackDesc, pattern: usize) {
    track.pattern_clips.push(PatternClipRef {
        clip_id: 100 * track.id.0 + pattern as u64,
        pattern: pattern as u8,
        start_beats: 0.0,
        length_beats: 8.0,
        source_offset_beats: 0.0,
        gain: 1.0,
        muted: false,
    });
}

/// The instruments of `pattern` on `track`.
fn instruments(track: &mut TrackDesc, pattern: usize) {
    for c in 1..=2u16 {
        track.lane_instruments.push(LaneInstrumentDesc {
            id: InsertId(1_000 * track.id.0 + u64::from(generator(pattern, c))),
            generator: generator(pattern, c),
            factory: Arc::new(|| Box::new(Held { notes: 0 })),
            instance: None,
            layout: BusLayout::stereo_instrument(),
            gain: LEVELS[pattern][usize::from(c) - 1],
            wake: None,
            mpe: None,
        });
    }
}

/// The scene; only the tracks in `heard` are routed to the master.
fn scene(heard: &[u64]) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    desc.patterns = Some(patterns(|_, _| {}));
    for (pattern, id) in HOSTS.into_iter().enumerate() {
        let mut host = TrackDesc::new(TrackId(id), TrackKind::Audio, format!("P{pattern}"));
        play(&mut host, pattern);
        instruments(&mut host, pattern);
        desc.tracks.push(host);
    }
    desc.tracks.push(audio_track(PLAIN, DC));
    desc.tracks
        .push(TrackDesc::new(TrackId(BUS), TrackKind::Bus, "Bus"));
    desc.routes.extend(heard.iter().map(|id| to_master(*id)));
    desc
}

fn key(source: MixPoint, target: KeyTarget) -> CrossKeyDesc {
    CrossKeyDesc { source, target }
}

fn send(source: MixPoint, destination: MixPoint, gain: f32) -> CrossSendDesc {
    CrossSendDesc {
        source,
        destination,
        gain,
        pan: 0.0,
        point: SendPoint::Post,
        enabled: true,
    }
}

/// An insert that plays its key instead of its input.
fn key_out(id: u64) -> InsertDesc {
    let mut insert = InsertDesc::new(
        InsertId(id),
        Arc::new(|| Box::new(KeyOut)),
        BusLayout::stereo_effect_with_sidechain(),
    );
    insert.idle = crate::session::IdleSkip::NEVER;
    insert
}

fn latency_insert(id: u64, frames: usize) -> InsertDesc {
    let mut insert = InsertDesc::new(
        InsertId(id),
        Arc::new(move || {
            Box::new(LatencyDelay {
                lines: [vec![0.0; frames], vec![0.0; frames]],
                position: 0,
            })
        }),
        BusLayout::stereo_effect(),
    );
    insert.idle = crate::session::IdleSkip::NEVER;
    insert
}

fn chain(pattern: u16, channel: u8, insert: InsertDesc) -> PatternChainDesc {
    PatternChainDesc {
        pattern,
        channel,
        inserts: vec![insert],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
        keys: Vec::new(),
    }
}

fn of(desc: &mut SessionDesc, id: u64) -> &mut TrackDesc {
    desc.tracks
        .iter_mut()
        .find(|t| t.id == TrackId(id))
        .unwrap()
}

/// The left output at `beat` of an offline render of 6 beats.
fn heard(desc: &SessionDesc) -> impl Fn(f64) -> f32 + use<> {
    let out = render(compile(desc, 512), 6 * SPB, 512);
    move |beat: f64| out[0][(beat * SPB as f64) as usize]
}

#[track_caller]
fn assert_level(got: f32, expected: f32, what: &str) {
    assert!(
        (got - expected).abs() < 2e-4,
        "{what}: {got} instead of {expected}"
    );
}

/// The largest difference between two renders, and where it is.
fn difference(a: &[Vec<f32>; 2], b: &[Vec<f32>; 2]) -> (f32, usize) {
    assert_eq!(a[0].len(), b[0].len());
    let mut worst = (0.0f32, 0usize);
    for ch in 0..2 {
        for (i, (x, y)) in a[ch].iter().zip(&b[ch]).enumerate() {
            if (x - y).abs() > worst.0 {
                worst = ((x - y).abs(), i);
            }
        }
    }
    worst
}

fn loudest(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |m, s| m.max(s.abs()))
}

#[test]
fn the_scene_plays_its_levels() {
    let at = heard(&scene(&[1, 2, 3]));
    let all: f32 = LEVELS.iter().flatten().sum();
    assert_level(at(1.0), all + DC, "beat 1");
    assert_level(at(3.5), DC, "the notes are over");
    assert_level(at(5.0), all + DC, "second pass");
}

#[test]
fn a_pattern_channel_keys_a_channel_of_another_pattern() {
    let mut desc = scene(&[2]);
    of(&mut desc, 2)
        .pattern_chains
        .push(chain(1, 1, key_out(50)));
    let silent = heard(&desc);
    assert_level(silent(1.0), LEVELS[1][1], "no key, no sound of the slot");
    let target = KeyTarget::PatternInsert(InsertId(50));
    desc.cross_keys.push(key(channel(0, 1), target));
    let at = heard(&desc);
    assert_level(at(1.0), LEVELS[1][1] + LEVELS[0][0], "one source");
    assert_level(at(3.5), 0.0, "the key's note is over");
    // A second source: the average, a silent one counting too.
    desc.cross_keys.push(key(channel(0, 2), target));
    let mean = (LEVELS[0][0] + LEVELS[0][1]) / 2.0;
    assert_level(heard(&desc)(1.0), LEVELS[1][1] + mean, "two sources");
    desc.cross_keys.push(key(channel(0, 3), target));
    let keyed = LEVELS[1][1] + mean * 2.0 / 3.0;
    assert_level(heard(&desc)(1.0), keyed, "a silent third");
    // The host's mute and another track's solo do not stop a key.
    of(&mut desc, 1).mute = true;
    of(&mut desc, 2).solo = true;
    assert_level(heard(&desc)(1.0), keyed, "muted host");
    // The pattern does not play: silence, still counted.
    of(&mut desc, 1).pattern_clips[0].muted = true;
    assert_level(heard(&desc)(1.0), LEVELS[1][1], "the pattern rests");
}

#[test]
fn a_key_from_two_instances_of_a_pattern_is_their_sum() {
    let mut desc = scene(&[2]);
    of(&mut desc, 2)
        .pattern_chains
        .push(chain(1, 1, key_out(50)));
    desc.cross_keys
        .push(key(channel(0, 1), KeyTarget::PatternInsert(InsertId(50))));
    let mut third = TrackDesc::new(TrackId(6), TrackKind::Audio, "Again");
    play(&mut third, 0);
    instruments(&mut third, 0);
    desc.tracks.push(third);
    assert_level(
        heard(&desc)(1.0),
        LEVELS[1][1] + 2.0 * LEVELS[0][0],
        "each instance once",
    );
}

#[test]
fn own_and_foreign_sources_of_a_slot_are_averaged_together() {
    let mut desc = scene(&[2]);
    desc.patterns = Some(patterns(|p, mixer| {
        if p == 1 {
            mixer[1].sidechain_sources = vec![2];
        }
    }));
    let mut own = chain(1, 1, key_out(50));
    own.keys = vec![(InsertId(50), vec![2])];
    of(&mut desc, 2).pattern_chains.push(own);
    let target = KeyTarget::PatternInsert(InsertId(50));
    desc.cross_keys.push(key(channel(0, 1), target));
    desc.cross_keys.push(key(track(PLAIN), target));
    let mean = (LEVELS[1][1] + LEVELS[0][0] + DC) / 3.0;
    let at = heard(&desc);
    assert_level(at(1.0), LEVELS[1][1] + mean, "three sources");
    assert_level(at(3.5), DC / 3.0, "only the track is left");
}

#[test]
fn a_pattern_channel_keys_a_track_and_one_of_its_inserts() {
    // The shared key of the track.
    let mut desc = scene(&[PLAIN]);
    of(&mut desc, PLAIN).inserts.push(key_out(50));
    desc.cross_keys
        .push(key(channel(0, 2), KeyTarget::Track(TrackId(PLAIN))));
    let at = heard(&desc);
    assert_level(at(1.0), LEVELS[0][1], "shared key");
    assert_level(at(3.5), 0.0, "the note is over");
    // Together with a track's route: averaged.
    let mut both = desc.clone();
    both.tracks.push(audio_track(9, 0.3));
    both.routes.push(RouteDesc {
        kind: RouteKind::Sidechain,
        ..RouteDesc::audio(TrackId(9), TrackId(PLAIN))
    });
    let at = heard(&both);
    assert_level(at(1.0), (LEVELS[0][1] + 0.3) / 2.0, "track and channel");
    assert_level(at(3.5), 0.15, "the channel counts as silence");
    // A key of one insert only; the shared key is not its business.
    let mut single = desc.clone();
    single.cross_keys = vec![key(channel(1, 1), KeyTarget::Insert(InsertId(50)))];
    assert_level(heard(&single)(1.0), LEVELS[1][0], "key of the insert");
    // The master is a track here.
    let mut master = scene(&[1, 2, 3]);
    of(&mut master, 0).inserts.push(key_out(60));
    master
        .cross_keys
        .push(key(channel(1, 2), KeyTarget::Track(TrackId(0))));
    assert_level(heard(&master)(1.0), LEVELS[1][1], "key of the master");
}

#[test]
fn a_track_keys_a_pattern_channel() {
    let mut desc = scene(&[1]);
    of(&mut desc, 1)
        .pattern_chains
        .push(chain(0, 1, key_out(50)));
    desc.cross_keys
        .push(key(track(PLAIN), KeyTarget::PatternInsert(InsertId(50))));
    assert_level(heard(&desc)(1.0), LEVELS[0][1] + DC, "keyed by the track");
    // Behind the track's fader and mute.
    of(&mut desc, PLAIN).volume = 0.5;
    assert_level(heard(&desc)(1.0), LEVELS[0][1] + DC / 2.0, "fader");
    of(&mut desc, PLAIN).mute = true;
    assert_level(heard(&desc)(1.0), LEVELS[0][1], "mute");
}

/// A console whose compressor listens to its key: -30 dB, 4:1.
fn keyed_console() -> ConsoleDesc {
    let mut console = ConsoleDesc::default();
    console.dynamics.comp.on = true;
    console.dynamics.comp.keyed = true;
    console.dynamics.comp.threshold_db = -30.0;
    console.dynamics.comp.knee_db = 0.0;
    console.dynamics.comp.attack_ms = 0.1;
    console
}

/// How far [`keyed_console`] turns a channel down whose key has `level`, in dB.
fn reduction_db(level: f32) -> f32 {
    -0.75 * (20.0 * level.log10() + 30.0).max(0.0)
}

#[test]
fn console_compressors_duck_across_the_mixers() {
    let duck = |desc: &SessionDesc, own: f32, rest: f32, by: f32, what: &str| {
        let got = 20.0 * ((heard(desc)(1.0) - rest) / own).log10();
        let expected = reduction_db(by);
        assert!(
            (got - expected).abs() < 0.3 && expected < -4.0,
            "{what}: {got} dB instead of {expected} dB"
        );
    };
    let on_channel = |source: MixPoint| {
        let mut desc = scene(&[2]);
        of(&mut desc, 2).pattern_consoles.push(PatternConsoleDesc {
            pattern: 1,
            channel: 1,
            console: keyed_console(),
            volume_gate: None,
        });
        assert_level(
            heard(&desc)(1.0),
            LEVELS[1][0] + LEVELS[1][1],
            "a keyed compressor without a key rests",
        );
        let at = PatternChannelRef {
            pattern: 1,
            channel: 1,
        };
        desc.cross_keys
            .push(key(source, KeyTarget::PatternConsole(at)));
        desc
    };
    let (own, rest) = (LEVELS[1][0], LEVELS[1][1]);
    duck(
        &on_channel(channel(0, 2)),
        own,
        rest,
        LEVELS[0][1],
        "pattern to pattern",
    );
    duck(&on_channel(track(PLAIN)), own, rest, DC, "track to pattern");
    // A channel's console may listen to a channel of its own pattern.
    let mut inside = on_channel(channel(1, 2));
    inside.patterns = Some(patterns(|p, mixer| {
        if p == 1 {
            mixer[1].sidechain_sources = vec![2];
        }
    }));
    duck(&inside, own, rest, LEVELS[1][1], "within a pattern");

    let mut desc = scene(&[PLAIN]);
    of(&mut desc, PLAIN).console = Some(keyed_console());
    desc.cross_keys
        .push(key(channel(0, 2), KeyTarget::Track(TrackId(PLAIN))));
    duck(&desc, DC, 0.0, LEVELS[0][1], "pattern to track");
    // A track keys a compressor in front of its own mute, as it does on a track.
    let mut muted = on_channel(track(PLAIN));
    muted.routes.push(to_master(PLAIN));
    of(&mut muted, PLAIN).mute = true;
    duck(&muted, own, rest, DC, "muted key track");
}

#[test]
fn a_pattern_channel_sends_to_a_bus() {
    let mut desc = scene(&[BUS]);
    desc.cross_sends.push(send(channel(0, 1), track(BUS), 0.5));
    let at = heard(&desc);
    assert_level(at(1.0), LEVELS[0][0] / 2.0, "half level");
    assert_level(at(3.5), 0.0, "the note is over");
    // Next to the channel's own way to the master.
    let mut both = desc.clone();
    both.routes.push(to_master(1));
    let direct = LEVELS[0][0] + LEVELS[0][1];
    assert_level(heard(&both)(1.0), direct + LEVELS[0][0] / 2.0, "both ways");
    // Off, muted channel, muted host: silence. Pan turns one side down.
    let mut off = desc.clone();
    off.cross_sends[0].enabled = false;
    assert_level(heard(&off)(1.0), 0.0, "switched off");
    let mut muted = desc.clone();
    of(&mut muted, 1).mute = true;
    assert_level(heard(&muted)(1.0), 0.0, "muted host");
    let mut channel_muted = desc.clone();
    channel_muted.patterns = Some(patterns(|p, mixer| mixer[1].mute = p == 0));
    assert_level(heard(&channel_muted)(1.0), 0.0, "muted channel");
    let mut soloed = desc.clone();
    of(&mut soloed, PLAIN).solo = true;
    assert_level(heard(&soloed)(1.0), 0.0, "another track is soloed");
    let mut panned = desc.clone();
    panned.cross_sends[0].pan = 1.0;
    assert_level(heard(&panned)(1.0), 0.0, "panned right");
    // Two tracks play the pattern: the sum of what plays.
    let mut twice = desc.clone();
    play(of(&mut twice, 2), 0);
    instruments(of(&mut twice, 2), 0);
    assert_level(heard(&twice)(1.0), LEVELS[0][0], "two instances");
}

#[test]
fn a_track_sends_to_a_pattern_channel_and_is_heard_once() {
    let mut desc = scene(&[1, 2]);
    let plain = LEVELS.iter().flatten().sum::<f32>();
    desc.cross_sends
        .push(send(track(PLAIN), channel(0, 1), 0.5));
    let at = heard(&desc);
    assert_level(at(1.0), plain + DC / 2.0, "half level");
    assert_level(at(3.5), DC / 2.0, "the pattern plays on, its note is over");
    // In front of the channel's inserts (this one drops what it gets).
    let mut processed = desc.clone();
    of(&mut processed, 1)
        .pattern_chains
        .push(chain(0, 1, key_out(50)));
    assert_level(heard(&processed)(1.0), plain - LEVELS[0][0], "its inserts");
    // Taken in front of the track's fader, or behind it.
    let mut faded = desc.clone();
    of(&mut faded, PLAIN).volume = 0.5;
    assert_level(heard(&faded)(1.0), plain + DC / 4.0, "behind the fader");
    faded.cross_sends[0].point = SendPoint::Pre;
    assert_level(heard(&faded)(1.0), plain + DC / 2.0, "in front of it");
    // A channel without lanes sounds from the send alone.
    let mut empty = desc.clone();
    empty.cross_sends[0].destination = channel(0, 3);
    assert_level(heard(&empty)(3.5), DC / 2.0, "an empty channel");

    // A second track plays the pattern too: the send stays single, whoever is muted.
    let mut twice = desc.clone();
    play(of(&mut twice, 2), 0);
    instruments(of(&mut twice, 2), 0);
    assert_level(heard(&twice)(3.5), DC / 2.0, "two instances");
    of(&mut twice, 1).mute = true;
    assert_level(heard(&twice)(3.5), DC / 2.0, "the first one muted");
    of(&mut twice, 2).mute = true;
    assert_level(heard(&twice)(3.5), 0.0, "both muted");

    // Nothing is heard while the pattern does not play.
    let mut short = desc.clone();
    of(&mut short, 1).pattern_clips[0].length_beats = 3.5;
    let at = heard(&short);
    assert_level(at(3.25), DC / 2.0, "in the clip");
    assert_level(at(3.75), 0.0, "behind the clip");
}

#[test]
fn a_send_moves_between_the_tracks_that_play_the_pattern_without_a_gap() {
    // Track 1 plays pattern 0 on beats 0 to 2, track 2 on beats 1 to 4; the sum of the sends is
    // one steady level from beat 0 to 4.
    let mut desc = scene(&[1, 2]);
    let first = of(&mut desc, 1);
    first.pattern_clips[0].length_beats = 2.0;
    first.lane_instruments.clear();
    let second = of(&mut desc, 2);
    second.pattern_clips.clear();
    second.lane_instruments.clear();
    play(second, 0);
    second.pattern_clips[0].start_beats = 1.0;
    second.pattern_clips[0].length_beats = 3.0;
    desc.cross_sends
        .push(send(track(PLAIN), channel(0, 1), 1.0));
    for block in [512u32, 100] {
        let out = render(compile(&desc, 512), 5 * SPB, block);
        let from = (SPB / 10) as usize;
        for (i, s) in out[0][from..4 * SPB as usize].iter().enumerate() {
            assert!(
                (s - DC).abs() < 2e-4,
                "block {block}, frame {}: {s}",
                i + from
            );
        }
        assert_level(out[0][4 * SPB as usize + 100], 0.0, "behind the clips");
    }
}

#[test]
fn a_pattern_channel_sends_to_a_channel_of_another_pattern() {
    let mut desc = scene(&[2]);
    desc.cross_sends
        .push(send(channel(0, 1), channel(1, 1), 0.5));
    let own = LEVELS[1][0] + LEVELS[1][1];
    assert_level(heard(&desc)(1.0), own + LEVELS[0][0] / 2.0, "half level");
}

/// Everything at once: keys and sends in every direction, with latency on the way.
fn busy_scene() -> SessionDesc {
    let mut desc = scene(&[1, 2, 3, 4]);
    let wiggle = || audio_clip(0.0, 8.0, wiggle_source(10 * SPB as usize, SR));
    let plain = of(&mut desc, PLAIN);
    plain.audio_clips = vec![wiggle()];
    plain.inserts.push(latency_insert(72, 64));
    plain.volume = 0.3;
    let mut ducked = TrackDesc::new(TrackId(5), TrackKind::Audio, "Ducked");
    ducked.audio_clips.push(wiggle());
    ducked.console = Some(keyed_console());
    ducked.inserts.push(latency_insert(70, 33));
    ducked.volume = 0.3;
    desc.tracks.push(ducked);
    let mut keyed = TrackDesc::new(TrackId(6), TrackKind::Audio, "Keyed");
    keyed.inserts.push(key_out(71));
    desc.tracks.push(keyed);
    desc.routes.push(to_master(5));
    desc.routes.push(to_master(6));
    of(&mut desc, 1).pattern_consoles.push(PatternConsoleDesc {
        pattern: 0,
        channel: 2,
        console: keyed_console(),
        volume_gate: None,
    });
    of(&mut desc, 2)
        .pattern_chains
        .push(chain(1, 1, key_out(73)));
    let console = PatternChannelRef {
        pattern: 0,
        channel: 2,
    };
    desc.cross_keys = vec![
        key(track(PLAIN), KeyTarget::PatternConsole(console)),
        key(channel(0, 1), KeyTarget::PatternInsert(InsertId(73))),
        key(track(PLAIN), KeyTarget::PatternInsert(InsertId(73))),
        key(channel(1, 1), KeyTarget::Insert(InsertId(71))),
        key(channel(0, 2), KeyTarget::Track(TrackId(5))),
    ];
    desc.cross_sends = vec![
        send(track(PLAIN), channel(0, 1), 0.4),
        send(channel(0, 1), channel(1, 2), 0.3),
        send(channel(1, 2), track(BUS), 0.7),
    ];
    desc
}

#[test]
fn cross_connections_sound_the_same_at_every_block_size() {
    let desc = busy_scene();
    let reference = render(compile(&desc, 4096), 9 * SPB, 4096);
    assert!(loudest(&reference[0]) > 0.1);
    for block in [37u32, 64, 1000] {
        let out = render(compile(&desc, 4096), 9 * SPB, block);
        let (worst, at) = difference(&out, &reference);
        assert!(worst < 1e-6, "block {block}: {worst} at {at}");
    }
    // The same plan twice: the same bits.
    let again = render(compile(&desc, 4096), 9 * SPB, 4096);
    assert_eq!(difference(&again, &reference), (0.0, 0));
}

#[test]
fn a_linked_pattern_plays_as_it_does_without_the_connection() {
    // The bus the send goes to is not heard: nothing may change, not one bit, for the sound of
    // the lanes, the instruments and the MIDI that reaches the track's inserts.
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = pattern_session(&ons, &offs);
    desc.tracks
        .push(TrackDesc::new(TrackId(BUS), TrackKind::Bus, "Bus"));
    let mut linked = desc.clone();
    linked
        .cross_sends
        .push(send(channel(0, 1), track(BUS), 1.0));
    let counts = || {
        (
            ons.swap(0, Ordering::Relaxed),
            offs.swap(0, Ordering::Relaxed),
        )
    };
    for block in [512u32, 37] {
        let plain = render(compile(&desc, 512), 9 * SPB, block);
        let notes = counts();
        assert!(loudest(&plain[0]) > 0.0 && notes.0 == 8, "{notes:?}");
        let out = render(compile(&linked, 512), 9 * SPB, block);
        assert_eq!(difference(&out, &plain), (0.0, 0), "block {block}");
        assert_eq!(counts(), notes, "MIDI for the insert");
    }
    // Ends that do not exist link nothing.
    let mut stale = desc.clone();
    stale.cross_sends = vec![
        send(channel(0, 1), track(77), 1.0),
        send(channel(99, 1), track(BUS), 1.0),
        send(channel(0, 0), track(BUS), 1.0),
    ];
    stale
        .cross_keys
        .push(key(channel(0, 1), KeyTarget::PatternInsert(InsertId(999))));
    let plan = compile(&stale, 512);
    assert_eq!(plan.owners.len(), stale.tracks.len(), "no parts");
}

#[test]
fn crossing_signals_meet_at_the_same_sample() {
    // The key track plays a moving signal behind 64 frames of plug-in latency; the slot that
    // plays its key and the track itself, polarity reversed, cancel at the master.
    let end = 6 * SPB;
    let mut desc = scene(&[1]);
    desc.routes.push(RouteDesc {
        gain: -1.0,
        ..to_master(PLAIN)
    });
    let host = of(&mut desc, 1);
    // The lane of channel 1 keeps the slot running; what it plays is replaced by the key.
    host.lane_instruments.pop();
    host.pattern_chains.push(chain(0, 1, key_out(50)));
    let plain = of(&mut desc, PLAIN);
    plain.audio_clips = vec![audio_clip(0.0, 8.0, wiggle_source(10 * SPB as usize, SR))];
    plain.inserts.push(latency_insert(51, 64));
    let loud = render(compile(&desc, 512), end, 512);
    assert!(loudest(&loud[0]) > 0.2, "the track is heard");
    let mut keyed = desc.clone();
    keyed
        .cross_keys
        .push(key(track(PLAIN), KeyTarget::PatternInsert(InsertId(50))));
    // The same for a send into the channel (its share opens at once at the start).
    let mut sent = desc.clone();
    of(&mut sent, 1).pattern_chains.clear();
    of(&mut sent, 1).lane_instruments.clear();
    sent.cross_sends
        .push(send(track(PLAIN), channel(0, 1), 1.0));
    // And from the channel to a bus with latency of its own, next to the direct way.
    let mut way_out = scene(&[1, BUS]);
    of(&mut way_out, 1).lane_instruments.pop();
    of(&mut way_out, BUS).inserts.push(latency_insert(52, 90));
    way_out
        .cross_sends
        .push(send(channel(0, 1), track(BUS), -1.0));
    for block in [512u32, 37] {
        for (what, desc) in [("key", &keyed), ("send", &sent), ("bus", &way_out)] {
            let out = render(compile(desc, 512), end, block);
            let silence = [vec![0.0; out[0].len()], vec![0.0; out[1].len()]];
            let (quiet, at) = difference(&out, &silence);
            assert!(quiet < 1e-5, "{what}, block {block}: {quiet} at {at}");
        }
    }
}

#[test]
fn a_connection_that_closes_a_loop_is_refused() {
    let refused = |edit: &dyn Fn(&mut SessionDesc)| {
        let mut desc = scene(&[1, 2, 3, 4]);
        edit(&mut desc);
        SessionCompiler::new()
            .compile(&desc, &tempo(), &plan_config(512, ProcessMode::Offline))
            .err()
    };
    // The track that plays the pattern feeds the bus that is sent into the pattern.
    let through_host = refused(&|desc| {
        desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(BUS)));
        desc.cross_sends.push(send(track(BUS), channel(0, 1), 1.0));
    });
    let Some(CompileError::Cycle(tracks)) = through_host else {
        panic!("{through_host:?}");
    };
    assert!(tracks.contains(&TrackId(1)) && tracks.contains(&TrackId(BUS)));
    // Two patterns that hear each other, one way a key, one way a send.
    let mutual = refused(&|desc| {
        of(desc, 2).pattern_chains.push(chain(1, 1, key_out(50)));
        desc.cross_keys
            .push(key(channel(0, 1), KeyTarget::PatternInsert(InsertId(50))));
        desc.cross_sends
            .push(send(channel(1, 2), channel(0, 2), 1.0));
    });
    assert!(matches!(mutual, Some(CompileError::Cycle(_))), "{mutual:?}");
    // The track that plays the pattern sends into it.
    let own_host = refused(&|desc| {
        desc.cross_sends.push(send(track(1), channel(0, 1), 1.0));
    });
    assert!(
        matches!(own_host, Some(CompileError::Cycle(_))),
        "{own_host:?}"
    );
    // The same bus without the way back is fine.
    let open = refused(&|desc| desc.cross_sends.push(send(track(BUS), channel(0, 1), 1.0)));
    assert!(open.is_none(), "{open:?}");
}

/// Plays `desc` in Pattern mode (pattern `active`) and returns `frames` output frames or a few
/// more.
fn pattern_mode(desc: &SessionDesc, active: usize, frames: usize) -> Vec<f32> {
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .send(Command::SetActivePattern(active.try_into().unwrap()))
        .unwrap();
    handle
        .send(Command::SetPlayMode(PlayMode::Pattern))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = Vec::new();
    while out.len() < frames {
        out.extend_from_slice(run(&mut engine, 256).channel(0));
    }
    out
}

#[test]
fn pattern_mode_keys_and_sends_like_song_mode() {
    let beat = SPB as usize;
    let mut desc = scene(&[1, BUS]);
    desc.pattern_target = Some(TrackId(1));
    desc.cross_sends.push(send(channel(0, 1), track(BUS), 0.5));
    let own = LEVELS[0][0] + LEVELS[0][1];
    let out = pattern_mode(&desc, 0, 6 * beat);
    assert_level(out[beat], own + LEVELS[0][0] / 2.0, "a send to a bus");
    assert_level(out[5 * beat], own + LEVELS[0][0] / 2.0, "the second pass");
    // The other pattern is active: pattern 0 is silent, for the bus too.
    let out = pattern_mode(&desc, 1, 2 * beat);
    assert_level(out[beat], 0.0, "pattern 1 has no instruments here");

    // The target plays the pattern in Pattern mode only: a key out of it and a send into it.
    let mut keyed = scene(&[1, PLAIN]);
    keyed.pattern_target = Some(TrackId(1));
    of(&mut keyed, 1).pattern_clips.clear();
    of(&mut keyed, PLAIN).inserts.push(key_out(50));
    keyed.tracks.push(audio_track(9, 0.05));
    keyed
        .cross_keys
        .push(key(channel(0, 2), KeyTarget::Track(TrackId(PLAIN))));
    keyed.cross_sends.push(send(track(9), channel(0, 1), 1.0));
    let out = pattern_mode(&keyed, 0, 2 * beat);
    // Pattern mode holds the song: the clip of track 9 does not play, its send is silent.
    assert_level(out[beat], own + LEVELS[0][1], "a key into a track");

    // The target would hear itself through a send into the pattern it plays in Pattern mode
    // only: the session still compiles, the send is left out there.
    let mut looped = scene(&[1, 2, 3, 4]);
    looped.pattern_target = Some(TrackId(PLAIN));
    looped
        .cross_sends
        .push(send(track(PLAIN), channel(0, 1), 1.0));
    let all: f32 = LEVELS.iter().flatten().sum();
    assert_level(heard(&looped)(1.0), all + 2.0 * DC, "Song mode plays it");
}

#[test]
fn a_live_input_reaches_a_pattern_channel_in_pattern_mode() {
    // A constant generator insert stands for a source that sounds while the song holds.
    let mut desc = scene(&[1]);
    desc.pattern_target = Some(TrackId(1));
    of(&mut desc, 1).pattern_clips.clear();
    let probe = Arc::new(OffsetProbe::default());
    of(&mut desc, PLAIN)
        .inserts
        .push(offset_insert(50, 0.05, &probe));
    desc.cross_sends
        .push(send(track(PLAIN), channel(0, 1), 1.0));
    let beat = SPB as usize;
    let out = pattern_mode(&desc, 0, 4 * beat);
    let own = LEVELS[0][0] + LEVELS[0][1];
    assert_level(out[beat], own + 0.05, "with the lanes");
    assert_level(out[beat * 7 / 2], 0.05, "the send alone");
}

#[test]
fn connecting_a_playing_pattern_does_not_disturb_it() {
    // One engine never connected, one connected and one disconnected while it plays. The bus is
    // not heard, so all play the same.
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut plain = pattern_session(&ons, &offs);
    plain
        .tracks
        .push(TrackDesc::new(TrackId(BUS), TrackKind::Bus, "Bus"));
    let mut linked = plain.clone();
    linked
        .cross_sends
        .push(send(channel(0, 1), track(BUS), 1.0));
    let play = |first: &SessionDesc, second: &SessionDesc| {
        ons.store(0, Ordering::Relaxed);
        offs.store(0, Ordering::Relaxed);
        let (mut engine, mut handle) = live_engine(256);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, first, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        let mut out = Vec::new();
        // Swapped in the middle of a note, and once more in the third one.
        for block in 0..600 {
            if block == 20 || block == 210 {
                let desc = if block == 20 { second } else { first };
                let plan = live_plan(&compiler, desc, &engine);
                handle.send_session(&mut compiler, plan).unwrap();
            }
            out.extend_from_slice(run(&mut engine, 256).channel(0));
            handle.collect_garbage();
        }
        let counts = (ons.load(Ordering::Relaxed), offs.load(Ordering::Relaxed));
        (out, counts)
    };
    let (reference, counts) = play(&plain, &plain);
    assert!(loudest(&reference) > 0.01);
    assert!(counts.0 >= 6 && counts.0 - counts.1 <= 1, "{counts:?}");
    for (what, first, second) in [
        ("connected", &plain, &linked),
        ("disconnected", &linked, &plain),
        ("rebuilt", &linked, &linked),
    ] {
        let (out, played) = play(first, second);
        let (a, b) = ([out, Vec::new()], [reference.clone(), Vec::new()]);
        let (worst, at) = difference(&a, &b);
        assert!(worst < 1e-6, "{what}: {worst} at {at}");
        assert_eq!(played, counts, "{what}: notes of the insert");
    }
}

#[test]
fn a_mute_hands_a_send_over_without_a_step() {
    // Both tracks play pattern 0, only the send is heard; muting the first one moves the send
    // to the second.
    let mut desc = scene(&[1, 2]);
    of(&mut desc, 1).lane_instruments.clear();
    let second = of(&mut desc, 2);
    second.lane_instruments.clear();
    second.pattern_clips.clear();
    play(second, 0);
    desc.cross_sends
        .push(send(track(PLAIN), channel(0, 1), 1.0));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..40 {
        run(&mut engine, 256);
    }
    let settled = run(&mut engine, 256).channel(0)[255];
    assert_level(settled, DC, "before");
    let (mut last, mut step) = (settled, 0.0f32);
    for mute in [true, false] {
        handle
            .send(Command::SetTrack {
                track: TrackId(1),
                change: TrackChange::Mute(mute),
            })
            .unwrap();
        for _ in 0..20 {
            for s in run(&mut engine, 256).channel(0) {
                step = step.max((s - last).abs());
                last = *s;
            }
        }
        assert_level(last, DC, "the send is heard once");
    }
    assert!(step < DC / 20.0, "a step of {step}");
}

#[test]
fn stems_of_connected_tracks_add_up_to_the_mix() {
    let mut desc = scene(&[1, 2, 3, 4]);
    desc.cross_sends = vec![
        send(track(PLAIN), channel(0, 1), 0.5),
        send(channel(1, 1), track(BUS), 0.5),
    ];
    let stem = |target: Option<u64>| {
        let mut plan = compile(&desc, 512);
        if let Some(id) = target {
            plan.set_render_target(RenderTarget::Stem(TrackId(id)))
                .unwrap();
        }
        render(plan, 4 * SPB, 512)[0][SPB as usize]
    };
    let own = |p: usize| LEVELS[p].iter().sum::<f32>();
    let to_bus = LEVELS[1][0] / 2.0;
    // What a track sends into a pattern is in the stem of the track that plays the pattern.
    assert_level(stem(Some(1)), own(0) + DC / 2.0, "stem of track 1");
    assert_level(stem(Some(2)), own(1) + to_bus, "stem of track 2");
    assert_level(stem(Some(PLAIN)), DC, "stem of the plain track");
    assert_level(stem(Some(BUS)), to_bus, "stem of the bus");
    assert_level(stem(None), own(0) + own(1) + DC * 1.5 + to_bus, "the mix");
}

#[test]
fn a_track_whose_pattern_is_heard_elsewhere_is_not_to_be_frozen() {
    let breaks = |keys: Vec<CrossKeyDesc>, sends: Vec<CrossSendDesc>| {
        let mut desc = scene(&[1, 2, 3]);
        of(&mut desc, 1)
            .pattern_chains
            .push(chain(0, 1, key_out(50)));
        desc.cross_keys = keys;
        desc.cross_sends = sends;
        let live = desc.freeze_breaks_link(TrackId(1));
        // A muted clip plays nothing anywhere.
        of(&mut desc, 1).pattern_clips[0].muted = true;
        assert!(!desc.freeze_breaks_link(TrackId(1)));
        live
    };
    let slot = KeyTarget::PatternInsert(InsertId(50));
    let plain = KeyTarget::Track(TrackId(PLAIN));
    assert!(!breaks(vec![], vec![]));
    assert!(!breaks(vec![key(track(PLAIN), slot)], vec![]), "keyed only");
    assert!(!breaks(vec![key(channel(0, 2), slot)], vec![]), "inside");
    assert!(breaks(vec![key(channel(0, 2), plain)], vec![]), "keys");
    let out = send(channel(0, 2), track(BUS), 1.0);
    let into = send(track(PLAIN), channel(0, 2), 1.0);
    assert!(breaks(vec![], vec![out]), "sends");
    assert!(breaks(vec![], vec![into]), "receives");
    let off = CrossSendDesc {
        enabled: false,
        ..into
    };
    assert!(!breaks(vec![], vec![off]), "switched off");
    let other = send(channel(1, 2), track(BUS), 1.0);
    assert!(!breaks(vec![], vec![other]), "another pattern");
}

/// The delay of a plug-in on a pattern channel is not evened out inside the pattern mixer (as
/// before); what leaves the channel is exactly that much late, no more.
#[test]
fn a_latent_pattern_plug_in_delays_what_leaves_its_channel_by_its_own_latency() {
    let onset = |latency: usize| {
        let mut desc = scene(&[BUS]);
        if latency > 0 {
            of(&mut desc, 1)
                .pattern_chains
                .push(chain(0, 1, latency_insert(50, latency)));
        }
        desc.cross_sends.push(send(channel(0, 1), track(BUS), 1.0));
        let out = render(compile(&desc, 512), SPB, 512);
        out[0].iter().position(|s| *s > 0.04).unwrap()
    };
    assert_eq!(onset(200) - onset(0), 200);
}
