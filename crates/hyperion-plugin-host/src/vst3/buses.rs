//! Bus enumeration, speaker-arrangement mapping and bus layout negotiation.
//!
//! Negotiation follows the legacy host: candidates are tried in order and the
//! first one the plugin accepts (`setBusArrangements` returns true and `getBusArrangement` reads
//! back the request) wins:
//! 1. instrument: inputs off; effect: every input stereo. Output 0 stereo, other outputs off;
//! 2. effect with more than one input bus: auxiliary inputs mono;
//! 3. auxiliary inputs off;
//! 4. the plugin's own default arrangements and default-active flags.

use hyperion_core::{BusInfo, BusKind, BusLayout, ChannelLayout};
use vst3::ComPtr;
use vst3::Steinberg::Vst::{
    BusDirections_, BusInfo as VstBusInfo, BusInfo_::BusFlags_, BusTypes_, IAudioProcessor,
    IAudioProcessorTrait, IComponent, IComponentTrait, MediaTypes_, SpeakerArr, SpeakerArrangement,
};
use vst3::Steinberg::int32;

use super::util::{ok, tchar_to_string};
use crate::reported;

/// One audio bus of a VST3 component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioBus {
    /// Display name.
    pub name: String,
    /// `kMain` bus type.
    pub main: bool,
    /// `kDefaultActive` flag.
    pub default_active: bool,
    /// Arrangement reported before negotiation.
    pub default_arrangement: SpeakerArrangement,
    /// Negotiated arrangement.
    pub arrangement: SpeakerArrangement,
    /// Negotiated activation state.
    pub active: bool,
}

impl AudioBus {
    /// Channel count of the negotiated arrangement.
    pub(crate) fn channels(&self) -> usize {
        self.arrangement.count_ones() as usize
    }
}

/// All buses of a component plus the negotiation result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct BusSet {
    pub inputs: Vec<AudioBus>,
    pub outputs: Vec<AudioBus>,
    pub event_inputs: usize,
    pub event_outputs: usize,
}

/// VST3 arrangement for a core channel layout.
pub(crate) fn arrangement_for(layout: ChannelLayout) -> SpeakerArrangement {
    match layout {
        ChannelLayout::Mono => SpeakerArr::kMono,
        ChannelLayout::Stereo => SpeakerArr::kStereo,
        ChannelLayout::Lcr => SpeakerArr::k30Cine,
        ChannelLayout::Quad => SpeakerArr::k40Music,
        ChannelLayout::Surround50 => SpeakerArr::k50,
        ChannelLayout::Surround51 => SpeakerArr::k51,
        ChannelLayout::Surround70 => SpeakerArr::k70Music,
        ChannelLayout::Surround71 => SpeakerArr::k71Music,
        ChannelLayout::Surround714 => SpeakerArr::k71_4,
        ChannelLayout::Ambisonics { order: 1 } => SpeakerArr::kAmbi1stOrderACN,
        other => discrete(other.channel_count()),
    }
}

/// Core channel layout for a VST3 arrangement.
pub(crate) fn layout_for(arrangement: SpeakerArrangement) -> ChannelLayout {
    match arrangement {
        SpeakerArr::kMono => ChannelLayout::Mono,
        SpeakerArr::kStereo => ChannelLayout::Stereo,
        SpeakerArr::k30Cine => ChannelLayout::Lcr,
        SpeakerArr::k40Music => ChannelLayout::Quad,
        SpeakerArr::k50 => ChannelLayout::Surround50,
        SpeakerArr::k51 => ChannelLayout::Surround51,
        SpeakerArr::k70Music => ChannelLayout::Surround70,
        SpeakerArr::k71Music => ChannelLayout::Surround71,
        SpeakerArr::k71_4 => ChannelLayout::Surround714,
        SpeakerArr::kAmbi1stOrderACN => ChannelLayout::Ambisonics { order: 1 },
        other => ChannelLayout::Discrete {
            channels: u16::try_from(other.count_ones()).unwrap_or(u16::MAX),
        },
    }
}

/// Arrangement with the `n` lowest speaker bits set (unordered discrete channels).
fn discrete(n: usize) -> SpeakerArrangement {
    match n {
        0 => 0,
        n if n >= 64 => u64::MAX,
        n => (1u64 << n) - 1,
    }
}

/// What the component says about audio bus `index` of direction `dir`: its info (`None` when it
/// gives none) and the arrangement it has now. An arrangement that does not match the channel
/// count of the info is replaced with discrete channels.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "VST3 enum values and speaker counts are small"
)]
fn read_bus(
    component: &ComPtr<IComponent>,
    processor: &ComPtr<IAudioProcessor>,
    dir: int32,
    index: int32,
) -> (Option<VstBusInfo>, SpeakerArrangement) {
    // SAFETY: `BusInfo` is plain data; zero is a valid bit pattern.
    let mut info: VstBusInfo = unsafe { core::mem::zeroed() };
    let audio = MediaTypes_::kAudio as int32;
    // SAFETY: valid out-pointer.
    let have = ok(unsafe { component.getBusInfo(audio, dir, index, &raw mut info) });
    let mut arrangement: SpeakerArrangement = 0;
    // SAFETY: valid out-pointer.
    let have_arr = ok(unsafe { processor.getBusArrangement(dir, index, &raw mut arrangement) });
    if !have_arr || arrangement.count_ones() as i32 != info.channelCount {
        arrangement = discrete(usize::try_from(info.channelCount).unwrap_or(0));
    }
    (have.then_some(info), arrangement)
}

/// Reads the component's buses (main thread).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "bus counts and VST3 enum values are small"
)]
pub(crate) fn query_buses(
    component: &ComPtr<IComponent>,
    processor: &ComPtr<IAudioProcessor>,
) -> BusSet {
    let audio = MediaTypes_::kAudio as int32;
    let event = MediaTypes_::kEvent as int32;
    let read_dir = |dir: int32| -> Vec<AudioBus> {
        // SAFETY: plain query on an initialized component.
        let count = unsafe { component.getBusCount(audio, dir) };
        (0..reported::count(count, reported::MAX_BUSES))
            .map(|index| {
                let (info, arrangement) = read_bus(component, processor, dir, index);
                #[allow(
                    clippy::unnecessary_cast,
                    reason = "the SDK enum is i32 on Windows and u32 elsewhere"
                )]
                let default_active = info
                    .as_ref()
                    .is_some_and(|info| info.flags & BusFlags_::kDefaultActive as u32 != 0);
                AudioBus {
                    name: info.as_ref().map_or_else(
                        || format!("Bus {index}"),
                        |info| tchar_to_string(&info.name),
                    ),
                    main: info
                        .as_ref()
                        .is_none_or(|info| info.busType == BusTypes_::kMain as int32),
                    default_active,
                    default_arrangement: arrangement,
                    arrangement,
                    active: default_active,
                }
            })
            .collect()
    };
    let event_buses = |dir: int32| -> usize {
        // SAFETY: plain query on an initialized component.
        let count = unsafe { component.getBusCount(event, dir) };
        usize::try_from(reported::count(count, reported::MAX_BUSES)).unwrap_or(0)
    };
    BusSet {
        inputs: read_dir(BusDirections_::kInput as int32),
        outputs: read_dir(BusDirections_::kOutput as int32),
        event_inputs: event_buses(BusDirections_::kInput as int32),
        event_outputs: event_buses(BusDirections_::kOutput as int32),
    }
}

/// A requested configuration: per bus, `Some(arrangement)` = active, `None` = inactive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub inputs: Vec<Option<SpeakerArrangement>>,
    pub outputs: Vec<Option<SpeakerArrangement>>,
}

/// The legacy negotiation candidates for `buses`.
pub(crate) fn legacy_candidates(buses: &BusSet, instrument: bool) -> Vec<Candidate> {
    let outputs: Vec<_> = (0..buses.outputs.len())
        .map(|i| (i == 0).then_some(SpeakerArr::kStereo))
        .collect();
    let first_inputs: Vec<_> = (0..buses.inputs.len())
        .map(|_| (!instrument).then_some(SpeakerArr::kStereo))
        .collect();
    let mut candidates = vec![Candidate {
        inputs: first_inputs,
        outputs: outputs.clone(),
    }];
    if !instrument && buses.inputs.len() > 1 {
        candidates.push(Candidate {
            inputs: (0..buses.inputs.len())
                .map(|i| {
                    Some(if i == 0 {
                        SpeakerArr::kStereo
                    } else {
                        SpeakerArr::kMono
                    })
                })
                .collect(),
            outputs: outputs.clone(),
        });
        candidates.push(Candidate {
            inputs: (0..buses.inputs.len())
                .map(|i| (i == 0).then_some(SpeakerArr::kStereo))
                .collect(),
            outputs,
        });
    }
    candidates
}

/// Every bus active at its default arrangement (the 1.x multi-output rule, used for listed
/// instruments and multi-output slots). Buses without channels stay inactive.
pub(crate) fn all_buses_candidate(buses: &BusSet) -> Candidate {
    let all = |list: &[AudioBus]| -> Vec<Option<SpeakerArrangement>> {
        list.iter()
            .map(|b| (b.default_arrangement != 0).then_some(b.default_arrangement))
            .collect()
    };
    Candidate {
        inputs: all(&buses.inputs),
        outputs: all(&buses.outputs),
    }
}

/// Every output bus of the component in VST3 order, active or not: the negotiated arrangement of an
/// active bus, the default one of an inactive bus. The first bus is `Main` when the plug-in flags it
/// so.
pub(crate) fn declared_outputs(buses: &BusSet) -> Vec<BusInfo> {
    buses
        .outputs
        .iter()
        .enumerate()
        .map(|(i, bus)| {
            let arrangement = if bus.active {
                bus.arrangement
            } else {
                bus.default_arrangement
            };
            BusInfo {
                name: bus.name.clone(),
                layout: layout_for(arrangement),
                kind: if i == 0 && bus.main {
                    BusKind::Main
                } else {
                    BusKind::Aux
                },
                active_by_default: bus.default_active,
            }
        })
        .collect()
}

/// Output buses that are not active after negotiation.
pub(crate) fn disabled_outputs(buses: &BusSet) -> usize {
    buses.outputs.iter().filter(|b| !b.active).count()
}

/// Candidate for an explicitly requested core layout: buses are matched in order (main first);
/// buses not mentioned are inactive.
pub(crate) fn candidate_for_layout(buses: &BusSet, layout: &BusLayout) -> Candidate {
    let map = |count: usize, requested: &[BusInfo]| -> Vec<Option<SpeakerArrangement>> {
        (0..count)
            .map(|i| requested.get(i).map(|b| arrangement_for(b.layout)))
            .collect()
    };
    Candidate {
        inputs: map(buses.inputs.len(), &layout.inputs),
        outputs: map(buses.outputs.len(), &layout.outputs),
    }
}

/// `IAudioProcessor::setBusArrangements`; `true` when the plug-in took them.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "bus counts are small"
)]
fn set_arrangements(
    processor: &ComPtr<IAudioProcessor>,
    ins: &mut [SpeakerArrangement],
    outs: &mut [SpeakerArrangement],
) -> bool {
    let start = |list: &mut [SpeakerArrangement]| {
        if list.is_empty() {
            core::ptr::null_mut()
        } else {
            list.as_mut_ptr()
        }
    };
    // SAFETY: arrays sized to the bus counts the plugin reported.
    ok(unsafe {
        processor.setBusArrangements(
            start(ins),
            ins.len() as int32,
            start(outs),
            outs.len() as int32,
        )
    })
}

/// After a refused layout: sends the arrangements recorded in `buses` again and records what the
/// component then has. A plug-in may refuse a layout and still keep part of it; the host must
/// not process with other channel counts than the plug-in.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "bus counts are small"
)]
pub(crate) fn resettle(
    component: &ComPtr<IComponent>,
    processor: &ComPtr<IAudioProcessor>,
    buses: &mut BusSet,
) {
    let recorded = |list: &[AudioBus]| -> Vec<SpeakerArrangement> {
        list.iter().map(|bus| bus.arrangement).collect()
    };
    let mut ins = recorded(&buses.inputs);
    let mut outs = recorded(&buses.outputs);
    // The answer does not matter: the arrangements read back do.
    let _ = set_arrangements(processor, &mut ins, &mut outs);
    for (dir, list) in [
        (BusDirections_::kInput as int32, &mut buses.inputs),
        (BusDirections_::kOutput as int32, &mut buses.outputs),
    ] {
        for (i, bus) in list.iter_mut().enumerate() {
            if let (Some(_), arrangement) = read_bus(component, processor, dir, i as int32) {
                bus.arrangement = arrangement;
            }
        }
    }
}

/// Tries `candidate`; on success records it in `buses`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "bus counts are small"
)]
pub(crate) fn try_apply(
    processor: &ComPtr<IAudioProcessor>,
    buses: &mut BusSet,
    candidate: &Candidate,
) -> bool {
    let resolve =
        |list: &[AudioBus], wanted: &[Option<SpeakerArrangement>]| -> Vec<SpeakerArrangement> {
            list.iter()
                .zip(wanted)
                .map(|(bus, w)| w.unwrap_or(bus.default_arrangement))
                .collect()
        };
    let mut ins = resolve(&buses.inputs, &candidate.inputs);
    let mut outs = resolve(&buses.outputs, &candidate.outputs);
    if !set_arrangements(processor, &mut ins, &mut outs) {
        return false;
    }
    let read_back = |dir: int32, wanted: &[Option<SpeakerArrangement>]| -> bool {
        wanted.iter().enumerate().all(|(i, w)| {
            let Some(w) = w else { return true };
            let mut got: SpeakerArrangement = 0;
            // SAFETY: valid out-pointer.
            ok(unsafe { processor.getBusArrangement(dir, i as int32, &raw mut got) }) && got == *w
        })
    };
    if !read_back(BusDirections_::kInput as int32, &candidate.inputs)
        || !read_back(BusDirections_::kOutput as int32, &candidate.outputs)
    {
        return false;
    }
    for (bus, (arr, wanted)) in buses
        .inputs
        .iter_mut()
        .zip(ins.iter().zip(&candidate.inputs))
    {
        bus.arrangement = *arr;
        bus.active = wanted.is_some();
    }
    for (bus, (arr, wanted)) in buses
        .outputs
        .iter_mut()
        .zip(outs.iter().zip(&candidate.outputs))
    {
        bus.arrangement = *arr;
        bus.active = wanted.is_some();
    }
    true
}

/// Runs the negotiation: `requested` first (if any), then the legacy candidates; falls back to the
/// plugin's defaults ([`resettle`]). Returns `false` when a requested layout could not be
/// applied.
pub(crate) fn negotiate(
    component: &ComPtr<IComponent>,
    processor: &ComPtr<IAudioProcessor>,
    buses: &mut BusSet,
    instrument: bool,
    requested: Option<&BusLayout>,
    all_outputs: bool,
) -> bool {
    if let Some(layout) = requested {
        return try_apply(processor, buses, &candidate_for_layout(buses, layout));
    }
    if all_outputs
        && instrument
        && buses.outputs.len() > 1
        && try_apply(processor, buses, &all_buses_candidate(buses))
    {
        return true;
    }
    for candidate in legacy_candidates(buses, instrument) {
        if try_apply(processor, buses, &candidate) {
            return true;
        }
    }
    for bus in buses.inputs.iter_mut().chain(buses.outputs.iter_mut()) {
        bus.arrangement = bus.default_arrangement;
        bus.active = bus.default_active;
    }
    resettle(component, processor, buses);
    true
}

/// Applies the activation flags of `buses` to the component.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "bus counts are small"
)]
pub(crate) fn activate_buses(component: &ComPtr<IComponent>, buses: &BusSet) {
    let audio = MediaTypes_::kAudio as int32;
    for (dir, list) in [
        (BusDirections_::kInput as int32, &buses.inputs),
        (BusDirections_::kOutput as int32, &buses.outputs),
    ] {
        for (i, bus) in list.iter().enumerate() {
            // SAFETY: index within the reported bus count.
            unsafe {
                component.activateBus(audio, dir, i as int32, u8::from(bus.active));
            }
        }
    }
    let event = MediaTypes_::kEvent as int32;
    for (dir, count) in [
        (BusDirections_::kInput as int32, buses.event_inputs),
        (BusDirections_::kOutput as int32, buses.event_outputs),
    ] {
        for i in 0..count {
            // SAFETY: index within the reported bus count. Event buses are always active (the
            // legacy host did the same for the first event bus of each direction).
            unsafe {
                component.activateBus(event, dir, i as int32, 1);
            }
        }
    }
}

/// Core layout made of the active audio buses (VST3 bus order); returns it together with the VST3
/// bus index of every layout bus.
pub(crate) fn core_layout(buses: &BusSet) -> (BusLayout, Vec<usize>, Vec<usize>) {
    let build = |list: &[AudioBus]| -> (Vec<BusInfo>, Vec<usize>) {
        let mut infos = Vec::new();
        let mut index = Vec::new();
        for (i, bus) in list.iter().enumerate().filter(|(_, b)| b.active) {
            let kind = if infos.is_empty() && bus.main && i == 0 {
                BusKind::Main
            } else {
                BusKind::Aux
            };
            infos.push(BusInfo {
                name: bus.name.clone(),
                layout: layout_for(bus.arrangement),
                kind,
                active_by_default: bus.default_active,
            });
            index.push(i);
        }
        (infos, index)
    };
    let (inputs, in_index) = build(&buses.inputs);
    let (outputs, out_index) = build(&buses.outputs);
    (BusLayout { inputs, outputs }, in_index, out_index)
}

/// Layout a descriptor shows before the plug-in is negotiated: the active audio buses, plus the
/// first bus of each direction when it is a main bus the plug-in leaves inactive by default.
/// Negotiation activates such a bus, so a class whose main buses are off by default is still
/// described as an audio effect, not as a plug-in without audio.
pub(crate) fn described_layout(buses: &BusSet) -> BusLayout {
    let mut set = buses.clone();
    for list in [&mut set.inputs, &mut set.outputs] {
        if let Some(first) = list.first_mut().filter(|b| b.main) {
            first.active = true;
        }
    }
    core_layout(&set).0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus(main: bool, arr: SpeakerArrangement, active: bool) -> AudioBus {
        AudioBus {
            name: "b".into(),
            main,
            default_active: active,
            default_arrangement: arr,
            arrangement: arr,
            active,
        }
    }

    #[test]
    fn arrangement_mapping_round_trips() {
        for layout in [
            ChannelLayout::Mono,
            ChannelLayout::Stereo,
            ChannelLayout::Lcr,
            ChannelLayout::Quad,
            ChannelLayout::Surround50,
            ChannelLayout::Surround51,
            ChannelLayout::Surround70,
            ChannelLayout::Surround71,
            ChannelLayout::Surround714,
            ChannelLayout::Ambisonics { order: 1 },
        ] {
            let arr = arrangement_for(layout);
            assert_eq!(
                arr.count_ones() as usize,
                layout.channel_count(),
                "{layout:?}"
            );
            assert_eq!(layout_for(arr), layout);
        }
        assert_eq!(
            layout_for(arrangement_for(ChannelLayout::Discrete { channels: 10 })).channel_count(),
            10
        );
    }

    #[test]
    fn legacy_candidates_follow_inventory_order() {
        let set = BusSet {
            inputs: vec![
                bus(true, SpeakerArr::kStereo, true),
                bus(false, SpeakerArr::kStereo, false),
            ],
            outputs: vec![
                bus(true, SpeakerArr::kStereo, true),
                bus(false, SpeakerArr::kStereo, false),
            ],
            event_inputs: 0,
            event_outputs: 0,
        };
        let c = legacy_candidates(&set, false);
        assert_eq!(c.len(), 3);
        assert_eq!(
            c[0].inputs,
            [Some(SpeakerArr::kStereo), Some(SpeakerArr::kStereo)]
        );
        assert_eq!(c[0].outputs, [Some(SpeakerArr::kStereo), None]);
        assert_eq!(
            c[1].inputs,
            [Some(SpeakerArr::kStereo), Some(SpeakerArr::kMono)]
        );
        assert_eq!(c[2].inputs, [Some(SpeakerArr::kStereo), None]);
        let inst = legacy_candidates(&set, true);
        assert_eq!(inst.len(), 1);
        assert_eq!(inst[0].inputs, [None, None]);
        assert_eq!(disabled_outputs(&set), 1);

        let mut all = set.clone();
        all.inputs[0].default_arrangement = 0;
        let c = all_buses_candidate(&all);
        assert_eq!(c.inputs, [None, Some(SpeakerArr::kStereo)]);
        assert_eq!(
            c.outputs,
            [Some(SpeakerArr::kStereo), Some(SpeakerArr::kStereo)]
        );
    }

    #[test]
    fn described_layout_keeps_main_buses_inactive_by_default() {
        let set = BusSet {
            inputs: vec![
                bus(true, SpeakerArr::kStereo, false),
                bus(false, SpeakerArr::kMono, false),
            ],
            outputs: vec![bus(true, SpeakerArr::kStereo, false)],
            event_inputs: 0,
            event_outputs: 0,
        };
        assert!(core_layout(&set).0.inputs.is_empty());
        let layout = described_layout(&set);
        assert_eq!(layout.main_channels(), 2);
        assert_eq!(layout.inputs.len(), 1, "an inactive side bus stays out");
        assert_eq!(layout.outputs.len(), 1);
        assert!(!layout.outputs[0].active_by_default);
    }

    #[test]
    fn core_layout_lists_active_buses() {
        let mut set = BusSet {
            inputs: vec![
                bus(true, SpeakerArr::kStereo, true),
                bus(false, SpeakerArr::kMono, true),
            ],
            outputs: vec![
                bus(true, SpeakerArr::kStereo, true),
                bus(false, SpeakerArr::kStereo, false),
            ],
            event_inputs: 1,
            event_outputs: 0,
        };
        set.inputs[1].name = "Sidechain".into();
        let (layout, ins, outs) = core_layout(&set);
        assert_eq!(layout.main_channels(), 2);
        assert_eq!(layout.aux_inputs().len(), 1);
        assert_eq!(layout.aux_inputs()[0].layout, ChannelLayout::Mono);
        assert!(layout.aux_outputs().is_empty());
        assert_eq!(ins, [0, 1]);
        assert_eq!(outs, [0]);
    }
}
