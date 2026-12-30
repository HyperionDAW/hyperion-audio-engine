//! ARA content reader checks shared by the in-process tests (VST3 and CLAP) and the sandbox
//! tests: the same expectations against the ARA fixture's fixed content
//! (`examples/common/ara_fixture.rs`), through a small trait over `AraDocument` and
//! `SandboxAra`.

use hyperion_plugin_host::ara::{
    AraAnalysisProgress, AraAnalysisState, AraAudioModification, AraAudioSource,
    AraAudioSourceInfo, AraBarSignature, AraChord, AraContent, AraContentChange, AraContentGrade,
    AraContentRange, AraContentRead, AraContentTarget, AraContentType, AraContentUpdateFlags,
    AraDocument, AraDocumentError, AraKeySignature, AraMusicalContext, AraNote, AraObjectId,
    AraPlaybackRegion, AraRegionSequence, AraTempoEntry, AraTuning, MAX_CONTENT_EVENTS,
};
#[cfg(all(windows, feature = "sandbox"))]
use hyperion_plugin_host::sandbox::wire::AraWireError;

/// Seconds a region's content lies after its modification's (the fixture's `REGION_SHIFT`).
pub const REGION_SHIFT: f64 = 10.0;

/// The objects a check reads from.
pub struct Ids {
    pub source: AraObjectId,
    pub modification: AraObjectId,
    pub region: AraObjectId,
    /// A source whose reader claims `i32::MAX` events.
    pub garbage_source: AraObjectId,
    /// A modification whose reader claims -5 events.
    pub negative_modification: AraObjectId,
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    Unavailable(AraContentType),
    BadValue,
    UnknownObject(usize),
    Other(String),
}

impl From<AraDocumentError> for Failure {
    fn from(e: AraDocumentError) -> Self {
        match e {
            AraDocumentError::ContentUnavailable(t) => Self::Unavailable(t),
            AraDocumentError::BadValue(_) => Self::BadValue,
            AraDocumentError::UnknownObject(id) => Self::UnknownObject(id.0),
            e => Self::Other(e.to_string()),
        }
    }
}

#[cfg(all(windows, feature = "sandbox"))]
impl From<AraWireError> for Failure {
    fn from(e: AraWireError) -> Self {
        match e {
            AraWireError::ContentUnavailable(t) => Self::Unavailable(t),
            AraWireError::BadValue(_) => Self::BadValue,
            AraWireError::UnknownObject(id) => Self::UnknownObject(id),
            e => Self::Other(e.to_string()),
        }
    }
}

pub trait ContentApi {
    fn available(&mut self, t: AraContentTarget, ty: AraContentType) -> Result<bool, Failure>;
    fn grade(
        &mut self,
        t: AraContentTarget,
        ty: AraContentType,
    ) -> Result<AraContentGrade, Failure>;
    fn read(
        &mut self,
        t: AraContentTarget,
        ty: AraContentType,
        range: Option<AraContentRange>,
    ) -> Result<AraContentRead, Failure>;
    /// `rename` (the fixture reads `ctl:` names as commands).
    fn rename(&mut self, name: &str) -> Result<(), Failure>;
    fn notify(&mut self) -> Result<(), Failure>;
    fn changes(&mut self) -> Result<Vec<AraContentChange>, Failure>;
    fn progress(&mut self) -> Result<Vec<AraAnalysisProgress>, Failure>;
}

impl ContentApi for AraDocument {
    fn rename(&mut self, name: &str) -> Result<(), Failure> {
        Ok(AraDocument::rename(self, name)?)
    }
    fn notify(&mut self) -> Result<(), Failure> {
        Ok(self.notify_model_updates()?)
    }
    fn changes(&mut self) -> Result<Vec<AraContentChange>, Failure> {
        Ok(self.take_content_changes())
    }
    fn progress(&mut self) -> Result<Vec<AraAnalysisProgress>, Failure> {
        Ok(self.take_analysis_progress())
    }
    fn available(&mut self, t: AraContentTarget, ty: AraContentType) -> Result<bool, Failure> {
        Ok(self.content_available(t, ty)?)
    }
    fn grade(
        &mut self,
        t: AraContentTarget,
        ty: AraContentType,
    ) -> Result<AraContentGrade, Failure> {
        Ok(self.content_grade(t, ty)?)
    }
    fn read(
        &mut self,
        t: AraContentTarget,
        ty: AraContentType,
        range: Option<AraContentRange>,
    ) -> Result<AraContentRead, Failure> {
        Ok(self.read_content(t, ty, range)?)
    }
}

#[cfg(all(windows, feature = "sandbox"))]
impl ContentApi for hyperion_plugin_host::sandbox::SandboxAra {
    fn rename(&mut self, name: &str) -> Result<(), Failure> {
        Ok(hyperion_plugin_host::sandbox::SandboxAra::rename(
            self, name,
        )?)
    }
    fn notify(&mut self) -> Result<(), Failure> {
        Ok(self.notify_model_updates()?)
    }
    fn changes(&mut self) -> Result<Vec<AraContentChange>, Failure> {
        Ok(self.take_content_changes()?)
    }
    fn progress(&mut self) -> Result<Vec<AraAnalysisProgress>, Failure> {
        Ok(self.take_analysis_progress()?)
    }
    fn available(&mut self, t: AraContentTarget, ty: AraContentType) -> Result<bool, Failure> {
        Ok(self.content_available(t, ty)?)
    }
    fn grade(
        &mut self,
        t: AraContentTarget,
        ty: AraContentType,
    ) -> Result<AraContentGrade, Failure> {
        Ok(self.content_grade(t, ty)?)
    }
    fn read(
        &mut self,
        t: AraContentTarget,
        ty: AraContentType,
        range: Option<AraContentRange>,
    ) -> Result<AraContentRead, Failure> {
        Ok(self.read_content(t, ty, range)?)
    }
}

pub fn notes(shift: f64) -> Vec<AraNote> {
    vec![
        AraNote {
            frequency: Some(440.0),
            pitch_number: Some(69),
            volume: 0.5,
            start_position: shift,
            attack_duration: 0.01,
            note_duration: 0.5,
            signal_duration: 0.6,
        },
        AraNote {
            frequency: Some(493.88),
            pitch_number: Some(71),
            volume: 0.75,
            start_position: 0.5 + shift,
            attack_duration: 0.02,
            note_duration: 0.4,
            signal_duration: 0.5,
        },
        AraNote {
            frequency: None,
            pitch_number: None,
            volume: 1.0,
            start_position: 1.0 + shift,
            attack_duration: 0.0,
            note_duration: 0.1,
            signal_duration: 0.2,
        },
    ]
}

pub fn tempo(shift: f64) -> Vec<AraTempoEntry> {
    [(0.0, 0.0), (2.0, 4.0), (4.0, 6.0)]
        .into_iter()
        .map(|(t, q)| AraTempoEntry {
            time_position: t + shift,
            quarter_position: q,
        })
        .collect()
}

pub const MAJOR: [u8; 12] = [0xFF, 0, 0xFF, 0, 0xFF, 0xFF, 0, 0xFF, 0, 0xFF, 0, 0xFF];

pub fn chords() -> Vec<AraChord> {
    vec![
        AraChord {
            root: 0,
            bass: 0,
            intervals: [0xFF, 0, 0, 0, 0xFF, 0, 0, 0xFF, 0, 0, 0, 0xFF],
            name: Some("C\u{2206}7".into()),
            position: 0.0,
        },
        AraChord {
            root: -1,
            bass: -1,
            intervals: [1, 0, 0, 0, 3, 0, 0, 5, 0, 0, 0, 0],
            name: None,
            position: 4.0,
        },
    ]
}

/// The fixture's static tuning: Arabian Rast on C (the SDK's example), A = 432 Hz.
pub fn rast() -> AraTuning {
    AraTuning {
        concert_pitch: 432.0,
        root: 0,
        cents: [
            0.0, 0.0, 0.0, 0.0, -50.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -50.0,
        ],
        name: Some("Rast".into()),
    }
}

fn expect(
    api: &mut dyn ContentApi,
    t: AraContentTarget,
    grade: AraContentGrade,
    content: AraContent,
) {
    let ty = content.content_type();
    assert!(api.available(t, ty).unwrap(), "{t:?} {ty:?}");
    assert_eq!(api.grade(t, ty).unwrap(), grade, "{t:?} {ty:?}");
    let read = api.read(t, ty, None).unwrap();
    assert_eq!(read, AraContentRead { grade, content }, "{t:?} {ty:?}");
}

/// Reads every content type from the source, the modification and the region.
/// Content change notifications: the fixture announces what its document name asks for inside
/// `notify_model_updates`; the host records it and hands it out by polling.
pub fn check_changes(api: &mut dyn ContentApi, ids: &Ids) {
    use AraContentTarget::{AudioModification, AudioSource, PlaybackRegion};
    let (s, m, r) = (ids.source.0, ids.modification.0, ids.region.0);
    let unchanged = AraContentUpdateFlags::NOTES_UNCHANGED
        | AraContentUpdateFlags::SIGNAL_UNCHANGED
        | AraContentUpdateFlags::TUNING_UNCHANGED;

    // Nothing announced yet.
    api.notify().unwrap();
    assert!(api.changes().unwrap().is_empty());
    assert!(api.progress().unwrap().is_empty());

    api.rename(&format!("ctl:emit src {s} 0")).unwrap();
    api.rename(&format!("ctl:emit mod {m} {unchanged}"))
        .unwrap();
    api.rename(&format!("ctl:emit reg {r} {} 1.5 2.5", 0x1f & !2))
        .unwrap();
    // Objects that do not exist, or are of another kind, are dropped.
    api.rename("ctl:emit src 999999 0").unwrap();
    api.rename(&format!("ctl:emit src {r} 0")).unwrap();
    api.rename(&format!("ctl:emit reg {s} 0")).unwrap();
    // A range the SDK cannot mean (negative duration) is taken as the whole object.
    api.rename(&format!("ctl:emit src {s} 31 4 -1")).unwrap();
    api.rename(&format!("ctl:progress {s} 0 0")).unwrap();
    api.rename(&format!("ctl:progress {s} 1 0.5")).unwrap();
    api.rename(&format!("ctl:progress {s} 2 7")).unwrap();
    api.rename(&format!("ctl:progress {r} 1 0.5")).unwrap();
    api.notify().unwrap();

    let changes = api.changes().unwrap();
    assert_eq!(changes.len(), 4, "{changes:?}");
    assert_eq!(changes[0].target, AudioSource(ids.source));
    assert_eq!(changes[0].range, None);
    assert!(changes[0].flags.everything_changed());
    assert!(changes[0].flags.signal_changed() && changes[0].flags.notes_changed());

    assert_eq!(changes[1].target, AudioModification(ids.modification));
    let f = changes[1].flags;
    assert_eq!(f.raw(), unchanged);
    assert!(!f.everything_changed());
    assert!(!f.signal_changed() && !f.notes_changed() && !f.tuning_changed());
    assert!(f.key_signatures_changed() && f.chords_changed());
    assert!(f.tempo_changed() && f.bar_signatures_changed());
    assert!(f.affects(AraContentType::KeySignatures) && !f.affects(AraContentType::Notes));
    assert!(!f.affects(AraContentType::StaticTuning));
    assert!(changes[0].flags.affects(AraContentType::StaticTuning));

    assert_eq!(changes[2].target, PlaybackRegion(ids.region));
    assert_eq!(
        changes[2].range,
        Some(AraContentRange {
            start: 1.5,
            duration: 2.5
        })
    );
    assert!(changes[2].flags.notes_changed());
    assert!(!changes[2].flags.signal_changed());

    assert_eq!(changes[3].target, AudioSource(ids.source));
    assert_eq!(changes[3].range, None);
    assert_eq!(changes[3].flags.raw(), 31);
    assert!(!changes[3].flags.signal_changed());
    assert!(!changes[3].flags.affects(AraContentType::Notes));

    let progress = api.progress().unwrap();
    let expect = [
        (AraAnalysisState::Started, 0.0),
        (AraAnalysisState::Updated, 0.5),
        (AraAnalysisState::Completed, 1.0),
    ];
    assert_eq!(progress.len(), 3, "{progress:?}");
    for (p, (state, value)) in progress.iter().zip(expect) {
        assert_eq!(p.audio_source, ids.source);
        assert_eq!(p.state, state);
        assert_eq!(p.value.to_bits(), f32::to_bits(value));
    }

    // Taking empties the queue.
    assert!(api.changes().unwrap().is_empty());
    assert!(api.progress().unwrap().is_empty());
}

pub fn check(api: &mut dyn ContentApi, ids: &Ids) {
    use AraContentGrade::{Adjusted, Approved, Detected};
    use AraContentTarget::{AudioModification, AudioSource, PlaybackRegion};

    let key = vec![AraKeySignature {
        root: 0,
        intervals: MAJOR,
        name: Some("C major".into()),
        position: 0.0,
    }];
    let bars = vec![
        AraBarSignature {
            numerator: 4,
            denominator: 4,
            position: 0.0,
        },
        AraBarSignature {
            numerator: 3,
            denominator: 4,
            position: 8.0,
        },
    ];
    for (target, grade) in [
        (AudioSource(ids.source), Detected),
        (AudioModification(ids.modification), Adjusted),
    ] {
        expect(api, target, grade, AraContent::Notes(notes(0.0)));
        expect(api, target, grade, AraContent::TempoEntries(tempo(0.0)));
        expect(api, target, grade, AraContent::BarSignatures(bars.clone()));
        expect(api, target, grade, AraContent::KeySignatures(key.clone()));
        expect(api, target, grade, AraContent::Chords(chords()));
        expect(api, target, grade, AraContent::Tuning(vec![rast()]));
    }
    let tuning = rast();
    assert!(!tuning.is_equal_temperament());
    assert!(
        AraTuning {
            cents: [-0.0; 12],
            ..rast()
        }
        .is_equal_temperament()
    );
    // A region reads transformed content in playback time, and has notes and tempo only.
    let region = PlaybackRegion(ids.region);
    expect(
        api,
        region,
        Approved,
        AraContent::Notes(notes(REGION_SHIFT)),
    );
    expect(
        api,
        region,
        Approved,
        AraContent::TempoEntries(tempo(REGION_SHIFT)),
    );
    for ty in [
        AraContentType::BarSignatures,
        AraContentType::StaticTuning,
        AraContentType::KeySignatures,
        AraContentType::SheetChords,
    ] {
        assert!(!api.available(region, ty).unwrap());
        assert_eq!(
            api.read(region, ty, None),
            Err(Failure::Unavailable(ty)),
            "{ty:?}"
        );
    }

    // Derived values.
    let chords = chords();
    assert_eq!(chords[0].interval_mask(), 0b1000_1001_0001);
    assert!(!chords[0].is_undefined());
    assert_eq!(
        key[0].interval_mask(),
        0b1010_1011_0101,
        "major: 0 2 4 5 7 9 11"
    );

    // A time range is a hint the fixture follows: only the second note intersects it.
    let range = |from: f64| {
        Some(AraContentRange {
            start: from,
            duration: 0.2,
        })
    };
    let one = api
        .read(AudioSource(ids.source), AraContentType::Notes, range(0.7))
        .unwrap();
    assert_eq!(one.content, AraContent::Notes(notes(0.0)[1..2].to_vec()));
    let one = api
        .read(region, AraContentType::Notes, range(0.7 + REGION_SHIFT))
        .unwrap();
    assert_eq!(
        one.content,
        AraContent::Notes(notes(REGION_SHIFT)[1..2].to_vec())
    );
    let none = api
        .read(AudioSource(ids.source), AraContentType::Notes, range(5.0))
        .unwrap();
    assert!(none.content.is_empty());

    // Bad ranges and unknown objects are refused before the plug-in sees them.
    for bad in [
        AraContentRange {
            start: f64::NAN,
            duration: 1.0,
        },
        AraContentRange {
            start: 0.0,
            duration: -1.0,
        },
    ] {
        assert_eq!(
            api.read(AudioSource(ids.source), AraContentType::Notes, Some(bad)),
            Err(Failure::BadValue)
        );
    }
    // The region's id is not a source.
    assert_eq!(
        api.read(AudioSource(ids.region), AraContentType::Notes, None),
        Err(Failure::UnknownObject(ids.region.0))
    );
    assert_eq!(
        api.available(AudioModification(AraObjectId(9_999)), AraContentType::Notes),
        Err(Failure::UnknownObject(9_999))
    );

    // A plug-in that reports a garbage event count is refused, not trusted.
    assert!(MAX_CONTENT_EVENTS < i32::MAX as usize);
    assert_eq!(
        api.read(AudioSource(ids.garbage_source), AraContentType::Notes, None),
        Err(Failure::BadValue)
    );
    assert_eq!(
        api.read(
            AudioModification(ids.negative_modification),
            AraContentType::Notes,
            None
        ),
        Err(Failure::BadValue)
    );
    // ... and the document still works.
    expect(
        api,
        AudioSource(ids.source),
        Detected,
        AraContent::Notes(notes(0.0)),
    );
}

struct Silence;

impl AraAudioSource for Silence {
    fn channels(&self) -> usize {
        2
    }
    fn read(&self, _: i64, out: &mut [&mut [f32]]) -> bool {
        out.iter_mut().for_each(|c| c.fill(0.0));
        true
    }
}

/// Builds the graph [`check`] reads: a region of `src-1` / `mod-1`, a source `garbage-count`
/// and a modification `negative-count` (the fixture's misbehaving readers).
pub fn build(doc: &mut AraDocument) -> Ids {
    use std::sync::Arc;
    let source = |pid: &str| AraAudioSourceInfo {
        name: None,
        persistent_id: pid.into(),
        sample_count: 480,
        sample_rate: 48_000.0,
        channel_count: 2,
        merits_64_bit_samples: false,
    };
    let modification = |pid: &str| AraAudioModification {
        name: None,
        persistent_id: pid.into(),
    };
    doc.begin_editing().unwrap();
    let context = doc
        .create_musical_context(&AraMusicalContext {
            name: "Song".into(),
            order_index: 0,
            color: None,
        })
        .unwrap();
    let sequence = doc
        .create_region_sequence(&AraRegionSequence {
            name: "Vocals".into(),
            order_index: 0,
            musical_context: context,
            color: None,
        })
        .unwrap();
    let src = doc
        .create_audio_source(&source("src-1"), Arc::new(Silence))
        .unwrap();
    let md = doc
        .create_audio_modification(src, &modification("mod-1"))
        .unwrap();
    let region = doc
        .create_playback_region(
            md,
            &AraPlaybackRegion {
                transformation_flags: 0,
                start_in_modification: 0.0,
                duration_in_modification: 1.0,
                start_in_playback: 0.0,
                duration_in_playback: 1.0,
                region_sequence: sequence,
                name: None,
                color: None,
            },
        )
        .unwrap();
    let garbage_source = doc
        .create_audio_source(&source("garbage-count"), Arc::new(Silence))
        .unwrap();
    let other = doc
        .create_audio_source(&source("src-2"), Arc::new(Silence))
        .unwrap();
    let negative_modification = doc
        .create_audio_modification(other, &modification("negative-count"))
        .unwrap();
    doc.end_editing().unwrap();
    Ids {
        source: src,
        modification: md,
        region,
        garbage_source,
        negative_modification,
    }
}
