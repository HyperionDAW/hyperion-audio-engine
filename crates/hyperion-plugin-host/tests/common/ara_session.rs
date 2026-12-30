//! The `AraSession` scenario shared by the in-process and the sandbox tests: open, add clips (one
//! source shared by three, a copied clip id), move, trim, remove, save, close, reopen with the same
//! persistent ids and restore, poll content changes, close. The fixture's saved document is a log
//! of what the plug-in saw, which is how the tests check what reached it.

use std::sync::Arc;

use hyperion_plugin_host::PluginInstance;
use hyperion_plugin_host::ara::{
    ARCHIVE_VERSION, AraArchiveBytes, AraAudioModification, AraAudioSource, AraAudioSourceInfo,
    AraBackend, AraBarSignature, AraClipAdd, AraClipIds, AraClipPlacement, AraClipSource,
    AraClipTiming, AraContentTarget, AraContentType, AraObjectId, AraSequenceSpec, AraSession,
    AraSessionError, AraTempoEntry, AraTimelineError,
};

use crate::rig::prepare;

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

fn source() -> Option<AraClipSource> {
    Some(AraClipSource {
        name: Some("take".into()),
        sample_count: 192_000,
        sample_rate: 48_000.0,
        channel_count: 2,
        merits_64_bit_samples: false,
        samples: Arc::new(Silence),
    })
}

fn track(key: u64) -> AraSequenceSpec {
    AraSequenceSpec {
        key,
        name: format!("Track {key}"),
        order_index: i32::try_from(key).unwrap(),
    }
}

fn timing(start: f64) -> AraClipTiming {
    AraClipTiming {
        start_in_modification: 0.0,
        duration_in_modification: 1.0,
        start_in_playback: start,
        duration_in_playback: 1.0,
    }
}

fn clip(src: &str, modification: &str, region: &str, track_key: u64, start: f64) -> AraClipAdd {
    AraClipAdd {
        ids: AraClipIds {
            audio_source_id: src.into(),
            audio_modification_id: modification.into(),
            playback_region_id: region.into(),
        },
        source: source(),
        placement: AraClipPlacement {
            sequence: track(track_key),
            timing: timing(start),
            name: Some(region.into()),
            transformation_flags: 0,
        },
    }
}

/// The plug-in's log of the calls it saw (the fixture's document, minus its header line).
fn log(session: &mut AraSession) -> Vec<String> {
    String::from_utf8(session.save().unwrap().data)
        .unwrap()
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect()
}

fn count(log: &[String], prefix: &str) -> usize {
    log.iter().filter(|l| l.starts_with(prefix)).count()
}

fn is_foreign_factory(e: &AraSessionError) -> bool {
    use hyperion_plugin_host::ara::AraDocumentError;
    match e {
        AraSessionError::Document(AraDocumentError::ForeignFactory(_)) => true,
        #[cfg(all(windows, feature = "sandbox"))]
        AraSessionError::Sandbox(
            hyperion_plugin_host::sandbox::wire::AraWireError::ForeignFactory(_),
        ) => true,
        _ => false,
    }
}

/// Opens a session and its instance (in process or in a worker).
pub type Opener<'a> = dyn FnMut() -> (AraSession, PluginInstance) + 'a;

pub fn scenario(open: &mut Opener<'_>, expect_sandboxed: bool, factory_id: &str) {
    let (mut s, mut instance) = open();
    assert_eq!(s.is_sandboxed(), expect_sandboxed);
    assert!(s.has_editor_view());
    assert!(!s.renders().unwrap());

    // Three clips: A and B on different tracks share the source; C is a copy of A (the same
    // ids but the region id `<id>:<clip id>`), so it shares the modification as well.
    s.add_clip(clip("src-1", "mod-1", "reg-1", 7, 0.0)).unwrap();
    let mut b = clip("src-1", "mod-2", "reg-2", 8, 2.0);
    b.source = None;
    s.add_clip(b).unwrap();
    let mut c = clip("src-1", "mod-1", "reg-1:9", 7, 4.0);
    c.source = None;
    s.add_clip(c).unwrap();
    assert_eq!(s.clip_ids().count(), 3);
    assert!(s.source_object("src-1").is_some());
    assert_ne!(
        s.modification_object("mod-1"),
        s.modification_object("mod-2")
    );
    assert_ne!(s.region_object("reg-1"), s.region_object("reg-1:9"));
    assert!(s.sequence_object(7).is_some() && s.sequence_object(8).is_some());
    let seen = log(&mut s);
    assert_eq!(count(&seen, "pr+"), 3, "{seen:?}");

    // Refusals leave the session as it was.
    assert_eq!(
        s.add_clip(clip("src-1", "mod-1", "reg-1", 7, 0.0))
            .unwrap_err(),
        AraSessionError::DuplicateClip("reg-1".into())
    );
    let mut no_samples = clip("src-new", "mod-new", "reg-x", 7, 0.0);
    no_samples.source = None;
    assert_eq!(
        s.add_clip(no_samples).unwrap_err(),
        AraSessionError::MissingSource("src-new".into())
    );
    assert!(matches!(
        s.add_clip(clip("src-2", "mod-1", "reg-y", 9, 0.0)),
        Err(AraSessionError::Mismatch(_))
    ));
    assert!(
        s.source_object("src-2").is_none(),
        "the new source was taken back"
    );
    assert!(
        s.sequence_object(9).is_none(),
        "the new sequence was taken back"
    );
    assert_eq!(s.clip_ids().count(), 3);
    assert!(matches!(
        s.move_clip("nope", 1.0, None),
        Err(AraSessionError::UnknownClip(_))
    ));
    assert!(matches!(
        s.remove_clip("nope"),
        Err(AraSessionError::UnknownClip(_))
    ));

    // While the instance renders the playback renderer is fixed: no add, no remove; a move is
    // a model update and goes through.
    prepare(&mut instance);
    assert!(s.renders().unwrap());
    assert_eq!(
        s.add_clip(clip("src-1", "mod-1", "reg-z", 7, 0.0))
            .unwrap_err(),
        AraSessionError::Rendering
    );
    assert_eq!(
        s.remove_clip("reg-2").unwrap_err(),
        AraSessionError::Rendering
    );
    assert_eq!(s.close().unwrap_err(), AraSessionError::Rendering);
    assert!(s.is_open());
    s.move_clip("reg-2", 3.0, None).unwrap();
    instance.processor.release();
    assert!(!s.renders().unwrap());

    // Move B into A's track (its own track's sequence goes), trim A, remove B.
    s.move_clip("reg-2", 5.0, Some(track(7))).unwrap();
    assert!(
        s.sequence_object(8).is_none(),
        "an empty track's sequence is destroyed"
    );
    let trimmed = AraClipTiming {
        start_in_modification: 0.25,
        duration_in_modification: 0.5,
        start_in_playback: 0.5,
        duration_in_playback: 0.5,
    };
    s.trim_clip("reg-1", trimmed).unwrap();
    s.remove_clip("reg-2").unwrap();
    assert!(s.region_object("reg-2").is_none());
    assert!(
        s.modification_object("mod-2").is_none(),
        "its modification went with it"
    );
    assert!(
        s.source_object("src-1").is_some(),
        "the source is still used"
    );
    s.remove_clip("reg-1:9").unwrap();
    assert!(
        s.modification_object("mod-1").is_some(),
        "reg-1 still uses it"
    );
    s.add_clip(clip("src-1", "mod-1", "reg-1:9", 7, 4.0).tap_no_source())
        .unwrap();
    let seen = log(&mut s);
    assert_eq!(count(&seen, "pr+"), 4, "{seen:?}");
    assert_eq!(count(&seen, "pr-"), 2, "{seen:?}");

    // Selection reaches the editor view; hidden tracks too.
    s.set_selection(&["reg-1"], &[7], Some((0.0, 1.0))).unwrap();
    s.set_selection(&[], &[], None).unwrap();
    s.set_hidden_sequences(&[7]).unwrap();
    assert!(matches!(
        s.set_selection(&["nope"], &[], None),
        Err(AraSessionError::UnknownClip(_))
    ));
    let seen = log(&mut s);
    assert_eq!(count(&seen, "sel "), 2, "{seen:?}");
    assert_eq!(count(&seen, "hide "), 1, "{seen:?}");

    // Save, close (renderers, unbind, destroy), then the session refuses.
    let archive = s.save().unwrap();
    assert_eq!(archive.factory_id, factory_id);
    assert_eq!(archive.archive_version, ARCHIVE_VERSION);
    s.close().unwrap();
    assert!(!s.is_open());
    s.close().unwrap();
    assert_eq!(s.save().unwrap_err(), AraSessionError::Closed);
    drop(s);
    drop(instance);

    // The project opens again: the same persistent ids, the archive restored into the graph.
    let (mut s, instance) = open();
    let mut a = clip("src-1", "mod-1", "reg-1", 7, 0.0);
    a.placement.timing = trimmed;
    let mut copy = clip("src-1", "mod-1", "reg-1:9", 7, 4.0);
    copy.source = None;
    // An archive of another plug-in is refused, nothing is left behind.
    let foreign = AraArchiveBytes {
        factory_id: "com.other.plugin".into(),
        ..archive.clone()
    };
    let refused = s
        .restore(Some(&foreign), vec![a.clone(), copy.clone()])
        .unwrap_err();
    assert!(is_foreign_factory(&refused), "{refused:?}");
    assert_eq!(s.clip_ids().count(), 0);
    assert!(s.source_object("src-1").is_none());

    s.restore(Some(&archive), vec![a, copy]).unwrap();
    assert_eq!(s.clip_ids().count(), 2);
    assert_eq!(
        s.restore(None, Vec::new()).unwrap_err(),
        AraSessionError::NotEmpty
    );
    let seen = log(&mut s);
    for want in ["restored src src-1 src-1", "restored mod mod-1 mod-1"] {
        assert!(seen.iter().any(|l| l == want), "{want} in {seen:?}");
    }
    assert_eq!(count(&seen, "pr+"), 2, "{seen:?}");
    assert_eq!(
        s.save().unwrap().archive_id,
        archive.archive_id,
        "the archive id is kept"
    );

    // Content changes the plug-in announces come out of the poll, oldest first.
    assert!(s.poll_content_changes().unwrap().is_empty());
    let src = s.source_object("src-1").unwrap();
    s.rename_document(&format!("ctl:emit src {} 0", src.0))
        .unwrap();
    let changes = s.poll_content_changes().unwrap();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].target, AraContentTarget::AudioSource(src));
    assert!(s.poll_content_changes().unwrap().is_empty());
    assert!(s.poll_analysis_progress().unwrap().is_empty());
    assert!(s.backend_mut().is_some());

    s.close().unwrap();
    drop(s);
    drop(instance);
}

trait NoSource {
    fn tap_no_source(self) -> Self;
}

impl NoSource for AraClipAdd {
    fn tap_no_source(mut self) -> Self {
        self.source = None;
        self
    }
}

fn tempo(time: f64, quarter: f64) -> AraTempoEntry {
    AraTempoEntry {
        time_position: time,
        quarter_position: quarter,
    }
}

fn bar(numerator: i32, denominator: i32, position: f64) -> AraBarSignature {
    AraBarSignature {
        numerator,
        denominator,
        position,
    }
}

/// What the fixture logs for a timeline it read back through the host's content readers
/// (`ctx-content h<ctx> f<flags> all tempog3[t:q;..] barsg3[n/d@p;..]`, grade 3 is Approved;
/// `[-]` for content the host does not offer).
fn expected_read(tempo: &[AraTempoEntry], bars: &[AraBarSignature]) -> String {
    let part = |name: &str, items: Vec<String>| {
        if items.is_empty() {
            format!("{name}[-]")
        } else {
            format!("{name}g3[{}]", items.join(";"))
        }
    };
    let t = tempo
        .iter()
        .map(|e| format!("{}:{}", e.time_position, e.quarter_position))
        .collect();
    let b = bars
        .iter()
        .map(|b| format!("{}/{}@{}", b.numerator, b.denominator, b.position))
        .collect();
    format!("all {} {}", part("tempo", t), part("bars", b))
}

/// The `ctx-content` lines of the plug-in's log, each as `(flags, what it read)`.
fn context_reads(log: &[String]) -> Vec<(i32, String)> {
    log.iter()
        .filter_map(|l| l.strip_prefix("ctx-content "))
        .map(|rest| {
            let mut words = rest.splitn(3, ' ');
            let _host = words.next().unwrap();
            let flags = words.next().unwrap().strip_prefix('f').unwrap();
            (flags.parse().unwrap(), words.next().unwrap().to_owned())
        })
        .collect()
}

/// Timeline to the plug-in: the host's tempo map and bar signatures reach
/// the plug-in through the content access interface, a change is announced with
/// `updateMusicalContextContent` and the plug-in reads the new content, bad input is refused
/// before the plug-in hears of it, and the session keeps the last timeline across a restore.
pub fn timeline_scenario(open: &mut Opener<'_>) {
    // Everything but the timing scope remains unchanged: signal 1, notes 2, tuning 8, harmonic 16.
    const TIMING_ONLY: i32 = 1 | 2 | 8 | 16;
    let (mut s, instance) = open();
    assert!(s.timeline().is_none());
    assert!(context_reads(&log(&mut s)).is_empty());

    let t1 = [tempo(0.0, 0.0), tempo(2.0, 4.0), tempo(4.0, 6.0)];
    let b1 = [bar(4, 4, 0.0), bar(3, 4, 8.0)];
    s.set_timeline(&t1, &b1).unwrap();
    let reads = context_reads(&log(&mut s));
    assert_eq!(reads, [(TIMING_ONLY, expected_read(&t1, &b1))]);
    assert_eq!(s.timeline(), Some((&t1[..], &b1[..])));

    // Changed: the plug-in is told again and reads the new content.
    let t2 = [tempo(0.0, 0.0), tempo(1.5, 3.0)];
    let b2 = [bar(7, 8, 0.0)];
    s.set_timeline(&t2, &b2).unwrap();
    let reads = context_reads(&log(&mut s));
    assert_eq!(reads.len(), 2, "{reads:?}");
    assert_eq!(reads[1], (TIMING_ONLY, expected_read(&t2, &b2)));
    assert_ne!(reads[0].1, reads[1].1);

    // Tempo without bars is fine; two empty lists take the content away.
    s.set_timeline(&t2, &[]).unwrap();
    s.set_timeline(&[], &[]).unwrap();
    let reads = context_reads(&log(&mut s));
    assert_eq!(reads.len(), 4, "{reads:?}");
    assert_eq!(reads[2].1, expected_read(&t2, &[]));
    assert_eq!(reads[3].1, expected_read(&[], &[]));
    s.set_timeline(&t1, &b1).unwrap();

    // Refusals: typed, nothing reaches the plug-in, the kept timeline stays.
    let refused = |s: &mut AraSession, t: &[AraTempoEntry], b: &[AraBarSignature]| match s
        .set_timeline(t, b)
    {
        Err(AraSessionError::Timeline(e)) => e,
        other => panic!("expected a timeline error, got {other:?}"),
    };
    assert_eq!(
        refused(&mut s, &[tempo(0.0, 0.0)], &[]),
        AraTimelineError::TooFewTempoEntries
    );
    assert_eq!(
        refused(&mut s, &[tempo(0.0, 0.0), tempo(0.0, 1.0)], &[]),
        AraTimelineError::TempoNotIncreasing
    );
    assert_eq!(
        refused(&mut s, &[tempo(0.0, 1.0), tempo(1.0, 1.0)], &[]),
        AraTimelineError::TempoNotIncreasing
    );
    assert_eq!(
        refused(&mut s, &[tempo(0.0, 0.0), tempo(f64::NAN, 1.0)], &[]),
        AraTimelineError::NotFinite
    );
    assert_eq!(
        refused(&mut s, &t1, &[bar(0, 4, 0.0)]),
        AraTimelineError::BadNumerator
    );
    assert_eq!(
        refused(&mut s, &t1, &[bar(4, 3, 0.0)]),
        AraTimelineError::BadDenominator
    );
    assert_eq!(
        refused(&mut s, &t1, &[bar(4, 0, 0.0)]),
        AraTimelineError::BadDenominator
    );
    assert_eq!(
        refused(&mut s, &t1, &[bar(4, 4, 1.0), bar(3, 4, 1.0)]),
        AraTimelineError::BarsNotIncreasing
    );
    assert_eq!(
        refused(&mut s, &[], &b1),
        AraTimelineError::BarsWithoutTempo
    );
    let seen = log(&mut s);
    assert_eq!(context_reads(&seen).len(), 5, "{seen:?}");
    assert_eq!(count(&seen, "ERR"), 0, "{seen:?}");
    assert_eq!(s.timeline(), Some((&t1[..], &b1[..])));

    // A new session of the same project: the timeline is set again, and a restore announces
    // the kept timeline once more (the plug-in reads it after it restored its data).
    let archive = s.save().unwrap();
    s.close().unwrap();
    drop(s);
    drop(instance);
    let (mut s, instance) = open();
    s.set_timeline(&t2, &b2).unwrap();
    s.restore(Some(&archive), Vec::new()).unwrap();
    let reads = context_reads(&log(&mut s));
    assert!(
        reads.len() >= 2 && reads.iter().all(|r| r.1 == expected_read(&t2, &b2)),
        "{reads:?}"
    );
    assert_eq!(s.timeline(), Some((&t2[..], &b2[..])));
    s.close().unwrap();
    drop(s);
    drop(instance);
}

/// The editor renderer holds the region sequences as well as the regions (the opener binds the
/// instance with the editor renderer role): added with the first clip of a track, taken out and
/// destroyed with its last, and out before the document goes.
pub fn editor_renderer_scenario(open: &mut Opener<'_>) {
    let (mut s, instance) = open();
    assert!(
        s.roles()
            .contains(hyperion_plugin_host::ara::AraRoles::EDITOR_RENDERER)
    );
    let live = |seen: &[String]| count(seen, "es+") - count(seen, "es-");
    let regions = |seen: &[String]| count(seen, "er+") - count(seen, "er-");

    s.add_clip(clip("src-1", "mod-1", "reg-1", 7, 0.0)).unwrap();
    let mut b = clip("src-1", "mod-2", "reg-2", 8, 2.0);
    b.source = None;
    s.add_clip(b).unwrap();
    let mut c = clip("src-1", "mod-1", "reg-1:9", 7, 4.0);
    c.source = None;
    s.add_clip(c).unwrap();
    let seen = log(&mut s);
    assert_eq!(count(&seen, "es+"), 2, "one per track: {seen:?}");
    assert_eq!(regions(&seen), 3, "{seen:?}");
    assert_eq!(count(&seen, "pr+"), 3, "{seen:?}");

    // A clip into a new track brings its sequence; the emptied track's sequence goes.
    s.move_clip("reg-2", 3.0, Some(track(9))).unwrap();
    let seen = log(&mut s);
    assert_eq!(count(&seen, "es+"), 3, "{seen:?}");
    assert_eq!(count(&seen, "es-"), 1, "{seen:?}");
    assert_eq!(live(&seen), 2, "{seen:?}");

    // Removing clips takes the sequence out with the last clip of the track only.
    s.remove_clip("reg-1:9").unwrap();
    assert_eq!(live(&log(&mut s)), 2);
    s.remove_clip("reg-1").unwrap();
    let seen = log(&mut s);
    assert_eq!(live(&seen), 1, "{seen:?}");
    assert_eq!(regions(&seen), 1, "{seen:?}");
    s.remove_clip("reg-2").unwrap();
    let seen = log(&mut s);
    assert_eq!(live(&seen), 0, "{seen:?}");
    assert_eq!(regions(&seen), 0, "{seen:?}");
    assert_eq!(
        count(&seen, "ERR"),
        0,
        "the plug-in saw no broken call: {seen:?}"
    );

    // A sequence that is still added when the session closes is taken out first (the fixture
    // reports destroying one that is in a renderer).
    s.add_clip(clip("src-1", "mod-1", "reg-1", 7, 0.0)).unwrap();
    assert_eq!(live(&log(&mut s)), 1);
    assert!(s.close().is_ok());
    drop(s);
    drop(instance);
}

/// Calls the session's document directly (in process or in the worker); the error as text.
macro_rules! raw {
    ($s:expr, |$d:ident| $body:expr) => {
        match $s.backend_mut().expect("an open session") {
            AraBackend::InProcess($d) => ($body).map_err(|e| e.to_string()),
            #[cfg(all(windows, feature = "sandbox"))]
            AraBackend::Sandboxed($d) => ($body).map_err(|e| e.to_string()),
        }
    };
}

/// A silent source the session does not know, made straight in the document.
fn raw_source(s: &mut AraSession, persistent_id: &str) -> Result<AraObjectId, String> {
    let info = AraAudioSourceInfo {
        name: None,
        persistent_id: persistent_id.into(),
        sample_count: 48_000,
        sample_rate: 48_000.0,
        channel_count: 2,
        merits_64_bit_samples: false,
    };
    match s.backend_mut().expect("an open session") {
        AraBackend::InProcess(d) => d
            .create_audio_source(&info, Arc::new(Silence))
            .map_err(|e| e.to_string()),
        #[cfg(all(windows, feature = "sandbox"))]
        AraBackend::Sandboxed(d) => d
            .create_audio_source(
                &info,
                hyperion_plugin_host::sandbox::wire::AraSamples::Silence { channels: 2 },
            )
            .map_err(|e| e.to_string()),
    }
}

fn modification(persistent_id: &str) -> AraAudioModification {
    AraAudioModification {
        name: Some(persistent_id.into()),
        persistent_id: persistent_id.into(),
    }
}

/// The undo-history and clone calls the plug-in saw, as `<call> <0|1>`.
fn undo_calls(seen: &[String]) -> Vec<String> {
    seen.iter()
        .filter(|l| l.starts_with("src-undo") || l.starts_with("mod-undo"))
        .map(|l| {
            let call = l.split(' ').next().unwrap();
            let on = l.rsplit(' ').next().unwrap();
            format!("{call} {on}")
        })
        .collect()
}

/// Undo history (`deactivateAudio*ForUndoHistory`), cloning a modification and asking for an
/// analysis: the SDK's order is kept (regions before their
/// modification, modifications before their source; the other way round to reactivate), a
/// deactivated object is neither changed nor read, and an analysis asks only for types the
/// plug-in can analyse.
pub fn undo_clone_analysis_scenario(open: &mut Opener<'_>) {
    let (mut s, instance) = open();
    s.add_clip(clip("src-1", "mod-1", "reg-1", 7, 0.0)).unwrap();
    let src = s.source_object("src-1").unwrap();
    let m1 = s.modification_object("mod-1").unwrap();

    // A clone is a new modification of the same source; its persistent id must be unique.
    raw!(s, |d| d.begin_editing()).unwrap();
    let copy = raw!(s, |d| d
        .clone_audio_modification(m1, &modification("mod-9")))
    .unwrap();
    assert_ne!(copy, m1);
    assert!(
        raw!(s, |d| d
            .clone_audio_modification(m1, &modification("mod-1")))
        .is_err()
    );
    // A modification with a region, a source with a live modification: refused.
    assert!(raw!(s, |d| d.deactivate_for_undo(m1, true)).is_err());
    assert!(raw!(s, |d| d.deactivate_for_undo(src, true)).is_err());
    raw!(s, |d| d.deactivate_for_undo(copy, true)).unwrap();
    assert!(raw!(s, |d| d.deactivate_for_undo(src, true)).is_err());
    assert!(
        raw!(s, |d| d
            .clone_audio_modification(copy, &modification("mod-10")))
        .is_err(),
        "a deactivated modification is not cloned"
    );
    raw!(s, |d| d.end_editing()).unwrap();
    let gone = AraContentTarget::AudioModification(copy);
    assert!(s.content_available(gone, AraContentType::Notes).is_err());
    assert!(s.read_content(gone, AraContentType::Notes, None).is_err());
    raw!(s, |d| d.begin_editing()).unwrap();
    raw!(s, |d| d.deactivate_for_undo(copy, false)).unwrap();
    raw!(s, |d| d.destroy_object(copy)).unwrap();
    raw!(s, |d| d.end_editing()).unwrap();
    let seen = log(&mut s);
    assert_eq!(count(&seen, "mod*"), 1, "{seen:?}");
    assert_eq!(undo_calls(&seen), ["mod-undo 1", "mod-undo 0"], "{seen:?}");

    // The whole order on a source without regions.
    raw!(s, |d| d.begin_editing()).unwrap();
    let rs = raw_source(&mut s, "src-raw").unwrap();
    let rm = raw!(s, |d| d
        .create_audio_modification(rs, &modification("mod-raw")))
    .unwrap();
    assert!(raw!(s, |d| d.deactivate_for_undo(rs, true)).is_err());
    raw!(s, |d| d.deactivate_for_undo(rm, true)).unwrap();
    raw!(s, |d| d.deactivate_for_undo(rs, true)).unwrap();
    assert!(
        raw!(s, |d| d.deactivate_for_undo(rm, false)).is_err(),
        "the source comes back first"
    );
    assert!(
        raw!(s, |d| d
            .create_audio_modification(rs, &modification("mod-raw2")))
        .is_err()
    );
    raw!(s, |d| d.end_editing()).unwrap();
    assert!(s.request_analysis(rs, &[AraContentType::Notes]).is_err());
    assert!(
        s.read_content(
            AraContentTarget::AudioSource(rs),
            AraContentType::Notes,
            None
        )
        .is_err()
    );
    raw!(s, |d| d.begin_editing()).unwrap();
    raw!(s, |d| d.deactivate_for_undo(rs, false)).unwrap();
    raw!(s, |d| d.deactivate_for_undo(rm, false)).unwrap();
    raw!(s, |d| d.end_editing()).unwrap();
    let seen = log(&mut s);
    assert_eq!(
        undo_calls(&seen),
        [
            "mod-undo 1",
            "mod-undo 0",
            "mod-undo 1",
            "src-undo 1",
            "src-undo 0",
            "mod-undo 0"
        ],
        "{seen:?}"
    );

    // Analysis: a non-empty subset of what the plug-in can analyse (both fixtures: notes).
    assert!(s.request_analysis(rs, &[]).is_err());
    assert!(
        s.request_analysis(rs, &[AraContentType::KeySignatures])
            .is_err()
    );
    assert!(!s.analysis_incomplete(rs, AraContentType::Notes).unwrap());
    s.request_analysis(rs, &[AraContentType::Notes]).unwrap();
    assert!(s.analysis_incomplete(rs, AraContentType::Notes).unwrap());
    s.request_analysis(src, &[AraContentType::Notes]).unwrap();
    let seen = log(&mut s);
    assert_eq!(count(&seen, "analyze"), 2, "{seen:?}");
    assert!(
        seen.iter()
            .filter(|l| l.starts_with("analyze"))
            .all(|l| l.ends_with(" 10"))
    );

    raw!(s, |d| d.begin_editing()).unwrap();
    raw!(s, |d| d.destroy_object(rm)).unwrap();
    raw!(s, |d| d.destroy_object(rs)).unwrap();
    raw!(s, |d| d.end_editing()).unwrap();
    let seen = log(&mut s);
    assert_eq!(
        count(&seen, "ERR"),
        0,
        "the plug-in saw no broken call: {seen:?}"
    );
    assert!(s.close().is_ok());
    drop(s);
    drop(instance);
}

/// The lines whose call is `tag` (`mod-` is a destroy, not `mod-undo`).
fn calls(seen: &[String], tag: &str) -> usize {
    seen.iter()
        .filter(|l| l.split_whitespace().next() == Some(tag))
        .count()
}

fn is_mismatch(r: Result<(), AraSessionError>) -> bool {
    matches!(r, Err(AraSessionError::Mismatch(_)))
}

/// The session's own undo history and "make unique": the last clip of a
/// modification goes, and the modification then its source are deactivated, not destroyed;
/// adding the clip again brings back the same objects (and so the plug-in's edits); a clone
/// is a new modification of a live one; a purge destroys what waits.
pub fn session_undo_history_scenario(open: &mut Opener<'_>) {
    let (mut s, instance) = open();
    s.add_clip(clip("src-1", "mod-1", "reg-1", 7, 0.0)).unwrap();
    let src = s.source_object("src-1").unwrap();
    let m1 = s.modification_object("mod-1").unwrap();
    let base = log(&mut s).len();

    // Removed: the region is destroyed, the modification and the source wait deactivated.
    s.remove_clip("reg-1").unwrap();
    assert_eq!(s.clip_ids().count(), 0);
    assert_eq!(s.undo_history(), (1, 1));
    assert!(s.in_undo_history("mod-1"));
    assert!(s.modification_object("mod-1").is_none());
    assert!(s.source_object("src-1").is_none());
    let seen = log(&mut s);
    let new = &seen[base..];
    assert_eq!(undo_calls(new), ["mod-undo 1", "src-undo 1"], "{new:?}");
    assert_eq!(calls(new, "mod-") + calls(new, "src-"), 0, "{new:?}");
    assert_eq!(calls(new, "pr-"), 1, "{new:?}");

    // Undo: the same ids bring back the same objects, the source first.
    let base = seen.len();
    s.add_clip(clip("src-1", "mod-1", "reg-1", 7, 0.0)).unwrap();
    assert_eq!(s.undo_history(), (0, 0));
    assert_eq!(s.source_object("src-1"), Some(src));
    assert_eq!(s.modification_object("mod-1"), Some(m1));
    let seen = log(&mut s);
    let new = &seen[base..];
    assert_eq!(undo_calls(new), ["src-undo 0", "mod-undo 0"], "{new:?}");
    assert_eq!(calls(new, "src+") + calls(new, "mod+"), 0, "{new:?}");
    assert_eq!(calls(new, "pr+"), 1, "{new:?}");

    // Make unique: a clone of a live modification of the same source, under a new id.
    let base = seen.len();
    let mut b = clip("src-1", "mod-2", "reg-2", 8, 2.0);
    b.source = None;
    s.add_clip_cloned(b, "mod-1").unwrap();
    let m2 = s.modification_object("mod-2").unwrap();
    assert_ne!(m2, m1);
    let seen = log(&mut s);
    assert_eq!(calls(&seen[base..], "mod*"), 1, "{seen:?}");
    let mut dup = clip("src-1", "mod-2", "reg-3", 8, 4.0);
    dup.source = None;
    assert!(
        is_mismatch(s.add_clip_cloned(dup, "mod-1")),
        "the id is live"
    );
    s.remove_clip("reg-2").unwrap();
    assert_eq!(s.undo_history(), (0, 1), "the source is still used");
    let mut again = clip("src-1", "mod-2", "reg-4", 8, 4.0);
    again.source = None;
    assert!(
        is_mismatch(s.add_clip_cloned(again, "mod-1")),
        "the id waits"
    );
    let mut of_parked = clip("src-1", "mod-3", "reg-5", 8, 4.0);
    of_parked.source = None;
    assert!(
        is_mismatch(s.add_clip_cloned(of_parked, "mod-2")),
        "a waiting modification is not cloned"
    );
    let other = clip("src-2", "mod-4", "reg-6", 9, 4.0);
    assert!(
        is_mismatch(s.add_clip_cloned(other, "mod-1")),
        "a clone keeps its source"
    );
    assert_eq!(s.clip_ids().count(), 1);
    assert!(s.source_object("src-2").is_none() && s.sequence_object(9).is_none());

    // Purge (the application cleared its undo history): what waits is destroyed.
    let base = log(&mut s).len();
    s.purge_undo_history().unwrap();
    assert_eq!(s.undo_history(), (0, 0));
    s.remove_clip("reg-1").unwrap();
    assert_eq!(s.undo_history(), (1, 1));
    s.purge_undo_history().unwrap();
    assert_eq!(s.undo_history(), (0, 0));
    s.purge_undo_history().unwrap();
    let seen = log(&mut s);
    let new = &seen[base..];
    assert_eq!(calls(new, "mod-"), 2, "{new:?}");
    assert_eq!(calls(new, "src-"), 1, "{new:?}");
    assert_eq!(
        count(&seen, "ERR"),
        0,
        "the plug-in saw no broken call: {seen:?}"
    );
    assert!(s.close().is_ok());
    drop(s);
    drop(instance);
}
