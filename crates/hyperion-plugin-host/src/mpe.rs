//! What MPE traffic a hosted instrument can receive.
//!
//! The engine's clip player sends MPE as MIDI 1.0: a lower zone announced with RPN 6, member
//! channels 2..=16 with their own pitch bend (+/-48 semitones, announced with RPN 0), channel
//! pressure and CC 74. A plug-in that hears every MIDI byte follows that by itself. A VST3 only
//! hears the controllers its `IMidiMapping` assigns: one that does not map the RPN controllers
//! (CC 101, 100, 6) on every channel never learns the zone or the bend range, and the engine
//! translates for it (`hyperion_midi::mpe::SlotMpeTranslator`): per member channel at 48
//! semitones when the plug-in bends per channel, otherwise on channel 1 at
//! [`MpeProfile::bend_range_semitones`].
//!
//! [`crate::PluginController::mpe_profile`] returns the profile; it is read once per instance on
//! the main thread (the legacy host probed it when a plug-in was loaded into a slot).

use hyperion_core::{ParamId, ParamInfo};

/// Bend range the host assumes for a plug-in that does not hear RPN 0 (the MIDI default).
pub const COMPAT_BEND_RANGE: f64 = 2.0;

/// Member channels with their own bend parameter that make a VST3 a per-channel (MPE) receiver.
const PER_CHANNEL_BENDS: usize = 8;

/// How MIDI reaches the plug-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpeRoute {
    /// Every MIDI byte arrives (CLAP with the MIDI dialect, LV2, ...).
    RawMidi,
    /// A VST3 whose `IMidiMapping` assigns the RPN controllers on every channel (some plug-in
    /// frameworks map every controller).
    Vst3AllMidi,
    /// A VST3 that maps some controllers only; see the per-channel tables.
    Vst3Mapped,
    /// A CLAP plug-in whose note input speaks the CLAP dialect only: notes and polyphonic
    /// expressions arrive, channel messages (bend, pressure, controllers) do not.
    ClapNotesOnly,
    /// The plug-in has no note or MIDI input.
    NoMidi,
}

/// The MPE profile of a plug-in instance.
#[derive(Debug, Clone, PartialEq)]
pub struct MpeProfile {
    /// How MIDI reaches the plug-in.
    pub route: MpeRoute,
    /// Per MIDI channel (index 0 = channel 1): pitch bend reaches the plug-in.
    pub pitch_bend: [bool; 16],
    /// Per MIDI channel: channel pressure reaches the plug-in.
    pub pressure: [bool; 16],
    /// Per MIDI channel: CC 74 (timbre) reaches the plug-in.
    pub timbre: [bool; 16],
    /// RPN messages (CC 101/100/6) reach the plug-in on every channel, so it follows the zone
    /// announcement and the bend range itself: pass MPE through untranslated.
    pub hears_rpn: bool,
    /// The plug-in bends per member channel (a VST3 with its own bend parameter on most member
    /// channels). The legacy host also counted an instance whose [`MpeProfile::mpe_switch`] is
    /// on as per-channel; that is a live parameter value the caller checks.
    pub per_note: bool,
    /// Bend range of a plug-in that does not hear RPN 0: [`COMPAT_BEND_RANGE`] (no format
    /// reports the real one).
    pub bend_range_semitones: f64,
    /// The plug-in's on/off "MPE" parameter (`MPE`, `MPE Mode`, `MPE Enabled`, ...), switched on
    /// once by the host when the first member-channel note arrives.
    pub mpe_switch: Option<ParamId>,
    /// The plug-in takes per-note tuning natively (VST3 `kTuningTypeID` note expression, CLAP
    /// `CLAP_NOTE_EXPRESSION_TUNING`): the engine sends member-channel bends as tuning
    /// expressions on the held notes instead of MPE channel bends.
    pub native_tuning: bool,
}

impl MpeProfile {
    /// A plug-in that hears every MIDI byte.
    pub fn raw_midi(params: &[ParamInfo]) -> Self {
        Self::with_route(MpeRoute::RawMidi, [true; 16], params)
    }

    /// A plug-in without any MIDI input.
    pub fn no_midi() -> Self {
        let mut profile = Self::with_route(MpeRoute::NoMidi, [false; 16], &[]);
        profile.hears_rpn = false;
        profile
    }

    /// A CLAP plug-in whose note input accepts CLAP note events only.
    pub fn clap_notes_only(params: &[ParamInfo]) -> Self {
        let mut profile = Self::with_route(MpeRoute::ClapNotesOnly, [false; 16], params);
        profile.hears_rpn = false;
        profile.native_tuning = true;
        profile
    }

    /// A VST3 from its `IMidiMapping`: `assigned(channel, controller)` is the parameter mapped to
    /// a controller (0..=127, 128 aftertouch, 129 pitch bend) on a channel (0..=15).
    pub fn vst3(params: &[ParamInfo], assigned: impl Fn(u8, u8) -> Option<u32>) -> Self {
        const AFTERTOUCH: u8 = 128;
        const PITCH_BEND: u8 = 129;
        let mut profile = Self::with_route(MpeRoute::Vst3Mapped, [false; 16], params);
        let mut bends = [None; 16];
        let mut rpn = true;
        for channel in 0..16u8 {
            let i = usize::from(channel);
            bends[i] = assigned(channel, PITCH_BEND);
            profile.pitch_bend[i] = bends[i].is_some();
            profile.pressure[i] = assigned(channel, AFTERTOUCH).is_some();
            profile.timbre[i] = assigned(channel, 74).is_some();
            rpn &= [101, 100, 6]
                .iter()
                .all(|&cc| assigned(channel, cc).is_some());
        }
        // A plug-in without MPE maps every channel's bend to one parameter; a per-channel
        // receiver has its own parameter on member channels.
        let mut distinct: Vec<u32> = bends[1..].iter().flatten().copied().collect();
        distinct.sort_unstable();
        distinct.dedup();
        profile.hears_rpn = rpn;
        profile.per_note = distinct.len() >= PER_CHANNEL_BENDS;
        if rpn {
            profile.route = MpeRoute::Vst3AllMidi;
        }
        profile
    }

    fn with_route(route: MpeRoute, hears: [bool; 16], params: &[ParamInfo]) -> Self {
        Self {
            route,
            pitch_bend: hears,
            pressure: hears,
            timbre: hears,
            hears_rpn: true,
            per_note: false,
            bend_range_semitones: COMPAT_BEND_RANGE,
            mpe_switch: find_mpe_switch(params),
            native_tuning: false,
        }
    }

    /// The engine must translate MPE for this plug-in (it does not hear the RPN messages).
    pub fn needs_translation(&self) -> bool {
        !self.hears_rpn
    }
}

/// `true` for the names of an on/off MPE switch. Ranges and amounts ("MPE Bend Range") do not
/// count.
pub fn is_mpe_switch_name(name: &str) -> bool {
    let words: Vec<String> = name
        .trim()
        .to_lowercase()
        .replace(['_', '-', ':'], " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let name = words.join(" ");
    [
        "mpe",
        "mpe on",
        "mpe mode",
        "mpe enabled",
        "mpe enable",
        "enable mpe",
        "mpe active",
        "use mpe",
        "mpe on/off",
        "mpe support",
    ]
    .contains(&name.as_str())
}

/// The first parameter named like an MPE switch with two or three positions.
pub fn find_mpe_switch(params: &[ParamInfo]) -> Option<ParamId> {
    params
        .iter()
        .find(|p| is_mpe_switch_name(&p.name) && (1..=2).contains(&p.range.step_count()))
        .map(|p| p.id)
}

#[cfg(test)]
mod tests {
    use hyperion_core::ParamRange;

    use super::*;

    fn param(id: u32, name: &str, range: ParamRange) -> ParamInfo {
        ParamInfo::new(ParamId(id), name, range, 0.0)
    }

    #[test]
    fn switch_names() {
        for name in [
            "MPE",
            " mpe_mode ",
            "MPE-Enabled",
            "Enable  MPE",
            "mpe:on/off",
        ] {
            assert!(is_mpe_switch_name(name), "{name}");
        }
        for name in ["MPE Bend Range", "MPE Amount", "Mode", ""] {
            assert!(!is_mpe_switch_name(name), "{name}");
        }
        let toggle = ParamRange::Stepped { min: 0, max: 1 };
        let params = [
            param(1, "MPE Bend Range", ParamRange::Stepped { min: 0, max: 96 }),
            param(2, "MPE", ParamRange::Linear { min: 0.0, max: 1.0 }),
            param(3, "MPE Mode", ParamRange::Stepped { min: 0, max: 2 }),
            param(4, "MPE", toggle),
        ];
        assert_eq!(find_mpe_switch(&params), Some(ParamId(3)));
        assert_eq!(
            find_mpe_switch(&params[..2]),
            None,
            "continuous does not count"
        );
    }

    #[test]
    fn raw_midi_and_no_midi() {
        let raw = MpeProfile::raw_midi(&[]);
        assert!(raw.hears_rpn && !raw.needs_translation() && !raw.per_note);
        assert!(raw.pitch_bend.iter().all(|&b| b));
        assert!((raw.bend_range_semitones - COMPAT_BEND_RANGE).abs() < 1e-12);
        let none = MpeProfile::no_midi();
        assert!(none.needs_translation() && none.pitch_bend.iter().all(|&b| !b));
        let notes = MpeProfile::clap_notes_only(&[]);
        assert_eq!(notes.route, MpeRoute::ClapNotesOnly);
        assert!(notes.needs_translation());
    }

    #[test]
    fn vst3_mapping() {
        // Every controller on every channel to its own parameter: hears everything.
        let all = MpeProfile::vst3(&[], |ch, cc| Some(u32::from(ch) * 1000 + u32::from(cc)));
        assert_eq!(all.route, MpeRoute::Vst3AllMidi);
        assert!(all.hears_rpn && all.per_note);

        // One shared bend parameter, no RPN: translate to channel 1.
        let shared = MpeProfile::vst3(&[], |_, cc| (cc == 129 || cc == 74).then_some(7));
        assert_eq!(shared.route, MpeRoute::Vst3Mapped);
        assert!(shared.needs_translation() && !shared.per_note);
        assert!(shared.pitch_bend.iter().all(|&b| b) && shared.timbre.iter().all(|&b| b));
        assert!(shared.pressure.iter().all(|&b| !b));

        // Own bend on member channels 2..=9 (8 of them), no RPN: per-channel translation.
        let per = MpeProfile::vst3(&[], |ch, cc| {
            (cc == 129 && (1..=8).contains(&ch)).then_some(100 + u32::from(ch))
        });
        assert!(per.needs_translation() && per.per_note);
        assert!(per.pitch_bend[1] && !per.pitch_bend[0] && !per.pitch_bend[9]);
        let seven = MpeProfile::vst3(&[], |ch, cc| {
            (cc == 129 && (1..=7).contains(&ch)).then_some(100 + u32::from(ch))
        });
        assert!(!seven.per_note);

        // RPN mapped on all but one channel is not enough.
        let partial = MpeProfile::vst3(&[], |ch, cc| (ch != 15 || cc != 6).then_some(1));
        assert!(partial.needs_translation());

        // A mapping that cannot be read (no `IMidiMapping`: every assignment empty) counts as
        // unknown: no RPN, so the engine translates; the switch is found.
        let switch = [param(9, "MPE", ParamRange::Stepped { min: 0, max: 1 })];
        let unread = MpeProfile::vst3(&switch, |_, _| None);
        assert_eq!(unread.route, MpeRoute::Vst3Mapped);
        assert!(unread.needs_translation() && !unread.per_note);
        assert!(unread.pitch_bend.iter().all(|&b| !b));
        assert!((unread.bend_range_semitones - COMPAT_BEND_RANGE).abs() < 1e-12);
        assert_eq!(unread.mpe_switch, Some(ParamId(9)));
    }
}
