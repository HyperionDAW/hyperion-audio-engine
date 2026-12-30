//! ARA document binding inside the sandbox process (item b, protocol 23):
//! the document controller lives in the worker next to the plug-in, the application drives it
//! with messages (`SandboxAra`). The ARA fixtures are the ones the in-process binding tests
//! use (`hyperion_test_vst3_ara`, `hyperion_test_clap`); their saved document is a log of the
//! calls the plug-in saw, which is how these tests check what reached it.
#![cfg(all(windows, feature = "sandbox"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: exact expected values"
)]

hyperion_testkit::install_rt_guard!();

#[path = "common/rig.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod rig;

#[path = "common/ara_content.rs"]
#[allow(
    dead_code,
    reason = "shared checks; the in-process builder is not used here"
)]
mod ara_content;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyperion_plugin_host::ara::{
    AraAudioModification, AraAudioSourceInfo, AraMusicalContext, AraObjectId, AraPlaybackRegion,
    AraRegionSequence, AraRenderer, AraRoles,
};
use hyperion_plugin_host::sandbox::wire::bridge::MAX_CHUNK_FRAMES;
use hyperion_plugin_host::sandbox::wire::{AraSamples, AraWireError};
use hyperion_plugin_host::sandbox::{
    AraSampleError, AraSampleProvider, SandboxAra, SandboxConfig, SandboxedFormat,
};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginDescriptor, PluginFormat, PluginFormatKind,
    PluginInstance, Vst3Format,
};
use rig::{BLOCK, RATE, fixture, prepare};

#[path = "common/ara_session.rs"]
#[allow(dead_code, reason = "shared scenario; used by the session tests below")]
mod ara_session;

fn worker() -> PathBuf {
    let path = rig::examples::executable("sandbox_worker");
    // `cargo test` does not rebuild the example: a worker older than the crate's sources may
    // speak another protocol and fail every test one by one.
    let built = std::fs::metadata(&path).and_then(|m| m.modified()).unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(source) = newer_source(&root.join("src"), built) {
        panic!(
            "sandbox worker {} is older than {}; rebuild it with `cargo build -p hyperion-plugin-host --features sandbox --example \
             sandbox_worker`",
            path.display(),
            source.display()
        );
    }
    path
}

fn newer_source(path: &std::path::Path, built: std::time::SystemTime) -> Option<PathBuf> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.is_file() {
        return (meta.modified().ok()? > built).then(|| path.to_path_buf());
    }
    std::fs::read_dir(path)
        .ok()?
        .filter_map(Result::ok)
        .find_map(|entry| newer_source(&entry.path(), built))
}

fn sandbox_config() -> SandboxConfig {
    let mut config = SandboxConfig::new(worker());
    // Generous on a loaded test machine.
    config.deadline_fraction = 50.0;
    config.hang_timeout = Duration::from_millis(300);
    config
}

fn config() -> InstantiateConfig {
    InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    }
}

/// An ARA instance in a worker; the harness ends its own worker when the test is over (also
/// when it fails), instead of leaving it to the kill-on-exit job.
struct Session {
    // Declared first: the instance goes before the handle that can kill its process.
    instance: Option<PluginInstance>,
    ara: SandboxAra,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.instance = None;
        self.ara.kill_process();
    }
}

fn open(
    kind: PluginFormatKind,
    descriptor: &PluginDescriptor,
    roles: AraRoles,
) -> Result<Session, AraWireError> {
    SandboxedFormat::new(kind, sandbox_config())
        .instantiate_ara(descriptor, &config(), "Sandboxed", roles)
        .map(|(instance, ara)| Session {
            instance: Some(instance),
            ara,
        })
}

fn vst3_gain() -> PluginDescriptor {
    Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3_ara"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Gain ARA")
        .unwrap()
}

fn clap_gain() -> PluginDescriptor {
    ClapFormat::new()
        .scan(&fixture("hyperion_test_clap"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test CLAP Gain")
        .unwrap()
}

fn log(ara: &mut SandboxAra) -> Vec<String> {
    let (_, data) = ara.store().unwrap();
    String::from_utf8(data)
        .unwrap()
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect()
}

/// A context, a sequence and a region of a silent stereo source; returns (sequence, region).
fn build_model(ara: &mut SandboxAra) -> (AraObjectId, AraObjectId) {
    ara.begin_editing().unwrap();
    let ctx = ara
        .create_musical_context(&AraMusicalContext {
            name: "Song".into(),
            order_index: 0,
            color: None,
        })
        .unwrap();
    let seq = ara
        .create_region_sequence(&AraRegionSequence {
            name: "Vocals".into(),
            order_index: 0,
            musical_context: ctx,
            color: None,
        })
        .unwrap();
    let src = ara
        .create_audio_source(
            &AraAudioSourceInfo {
                name: None,
                persistent_id: "src-1".into(),
                sample_count: 48_000,
                sample_rate: 48_000.0,
                channel_count: 2,
                merits_64_bit_samples: false,
            },
            AraSamples::Silence { channels: 2 },
        )
        .unwrap();
    let modification = ara
        .create_audio_modification(
            src,
            &AraAudioModification {
                name: None,
                persistent_id: "mod-1".into(),
            },
        )
        .unwrap();
    let region = ara
        .create_playback_region(
            modification,
            &AraPlaybackRegion {
                transformation_flags: 0,
                start_in_modification: 0.0,
                duration_in_modification: 1.0,
                start_in_playback: 0.0,
                duration_in_playback: 1.0,
                region_sequence: seq,
                name: None,
                color: None,
            },
        )
        .unwrap();
    ara.end_editing().unwrap();
    (seq, region)
}

/// The whole flow of the in-process binding test, through the worker: bind with roles, add and
/// remove a region, the refusal while the instance renders, selection, hidden sequences,
/// unbind, destroy; and the refusals with their error kinds.
fn flow(kind: PluginFormatKind, descriptor: &PluginDescriptor) {
    let roles = AraRoles(AraRoles::PLAYBACK_RENDERER.0 | AraRoles::EDITOR_VIEW.0);
    let mut s = open(kind, descriptor, roles).unwrap();
    assert_eq!(s.ara.roles(), roles);
    let (seq, region) = build_model(&mut s.ara);
    let built = log(&mut s.ara).len();
    assert_eq!(log(&mut s.ara)[0], "bind k7 a5");

    s.ara
        .add_to_renderer(AraRenderer::Playback, region)
        .unwrap();
    assert!(!s.ara.binding_renders().unwrap());
    // While the worker's instance renders (is prepared) its playback renderer does not change.
    prepare(s.instance.as_mut().unwrap());
    assert!(s.ara.binding_renders().unwrap());
    assert!(matches!(
        s.ara.remove_from_renderer(AraRenderer::Playback, region),
        Err(AraWireError::BadValue(_))
    ));
    assert!(matches!(s.ara.unbind(), Err(AraWireError::BadValue(_))));
    s.instance.as_mut().unwrap().processor.release();
    assert!(!s.ara.binding_renders().unwrap());

    // Refusals keep the error kind of the in-process document.
    for (result, why) in [
        (
            s.ara.add_to_renderer(AraRenderer::Playback, region),
            "a region is added once",
        ),
        (
            s.ara.add_to_renderer(AraRenderer::Editor, region),
            "the editor renderer role is not assigned",
        ),
        (
            s.ara.add_to_renderer(AraRenderer::Playback, seq),
            "the playback renderer takes regions only",
        ),
    ] {
        assert!(matches!(result, Err(AraWireError::BadValue(_))), "{why}");
    }
    assert_eq!(
        s.ara
            .add_to_renderer(AraRenderer::Playback, AraObjectId(999)),
        Err(AraWireError::UnknownObject(999))
    );
    assert_eq!(
        s.ara.destroy_object(region),
        Err(AraWireError::NotEditing),
        "an edit outside an editing cycle"
    );
    s.ara.begin_editing().unwrap();
    assert_eq!(
        s.ara.destroy_object(region),
        Err(AraWireError::InUse(region.0)),
        "a rendered region stays"
    );
    s.ara.end_editing().unwrap();

    s.ara
        .notify_selection(&[region], &[seq], Some((1.0, 2.0)))
        .unwrap();
    s.ara.notify_selection(&[], &[], None).unwrap();
    assert_eq!(
        s.ara.notify_selection(&[seq], &[], None),
        Err(AraWireError::UnknownObject(seq.0)),
        "a sequence is not a region"
    );
    s.ara.notify_hidden_sequences(&[seq]).unwrap();
    s.ara
        .remove_from_renderer(AraRenderer::Playback, region)
        .unwrap();
    assert!(matches!(
        s.ara.remove_from_renderer(AraRenderer::Playback, region),
        Err(AraWireError::BadValue(_))
    ));
    s.ara
        .add_to_renderer(AraRenderer::Playback, region)
        .unwrap();

    assert_eq!(
        log(&mut s.ara)[built..],
        [
            "pr+ h5",
            "sel r[h5] s[h2] t1+2",
            "sel r[] s[] t-",
            "hide [h2]",
            "pr- h5",
            "pr+ h5",
        ]
    );

    // Unbound (not rendering): the document takes the region back, the instance keeps its
    // plug-in object, and the instance has no binding left.
    assert!(
        !s.ara.unbind().unwrap(),
        "the instance still holds its plug-in object"
    );
    assert!(matches!(
        s.ara.add_to_renderer(AraRenderer::Playback, region),
        Err(AraWireError::BadValue(_))
    ));
    assert!(matches!(s.ara.unbind(), Err(AraWireError::BadValue(_))));
    assert_eq!(log(&mut s.ara).last().map(String::as_str), Some("pr- h5"));

    s.ara.destroy_document().unwrap();
    assert_eq!(s.ara.begin_editing(), Err(AraWireError::NoDocument));
    assert_eq!(s.ara.destroy_document(), Err(AraWireError::NoDocument));
}

#[test]
fn a_vst3_instance_binds_to_its_document_in_the_worker() {
    flow(PluginFormatKind::Vst3, &vst3_gain());
}

#[test]
fn a_clap_instance_binds_to_its_document_in_the_worker() {
    flow(PluginFormatKind::Clap, &clap_gain());
}

/// The editor renderer role: regions and sequences go to it, and the view calls need the view
/// role.
#[test]
fn the_editor_renderer_and_view_roles_are_checked_in_the_worker() {
    let mut s = open(
        PluginFormatKind::Vst3,
        &vst3_gain(),
        AraRoles::EDITOR_RENDERER,
    )
    .unwrap();
    let (seq, region) = build_model(&mut s.ara);
    s.ara.add_to_renderer(AraRenderer::Editor, region).unwrap();
    s.ara.add_to_renderer(AraRenderer::Editor, seq).unwrap();
    assert!(matches!(
        s.ara.add_to_renderer(AraRenderer::Playback, region),
        Err(AraWireError::BadValue(_))
    ));
    assert!(
        matches!(
            s.ara.notify_hidden_sequences(&[seq]),
            Err(AraWireError::BadValue(_))
        ),
        "the editor view role is not assigned"
    );
    assert!(!s.ara.unbind().unwrap());
    let seen = log(&mut s.ara);
    assert!(
        seen.ends_with(&[
            "er+ h5".to_owned(),
            "es+ h2".to_owned(),
            "er- h5".to_owned(),
            "es- h2".to_owned(),
        ]),
        "{seen:?}"
    );
}

/// Roles the SDK does not know are refused by the worker with the document's error kind, and
/// no instance opens; so is a module without an ARA factory.
#[test]
fn the_worker_refuses_wrong_roles_and_modules_without_ara() {
    let refused = open(PluginFormatKind::Vst3, &vst3_gain(), AraRoles(8)).err();
    assert!(
        matches!(refused, Some(AraWireError::BadValue(_))),
        "{refused:?}"
    );
    let plain = Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let refused = open(PluginFormatKind::Vst3, &plain, AraRoles::ALL).err();
    assert_eq!(refused, Some(AraWireError::NoFactory));
    // A descriptor of another format is refused before a process starts.
    let refused = open(PluginFormatKind::Clap, &vst3_gain(), AraRoles::ALL).err();
    assert!(
        matches!(refused, Some(AraWireError::Plugin(_))),
        "{refused:?}"
    );
}

/// A source the plug-in reads: samples cross whole with the creation, a wrong shape is refused.
#[test]
fn audio_source_samples_cross_with_the_source() {
    let mut s = open(PluginFormatKind::Vst3, &vst3_gain(), AraRoles::ALL).unwrap();
    s.ara.begin_editing().unwrap();
    let info = |id: &str| AraAudioSourceInfo {
        name: None,
        persistent_id: id.into(),
        sample_count: 4,
        sample_rate: 48_000.0,
        channel_count: 2,
        merits_64_bit_samples: false,
    };
    let source = s
        .ara
        .create_audio_source(
            &info("pcm"),
            AraSamples::Interleaved {
                channels: 2,
                data: vec![0.0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7],
            },
        )
        .unwrap();
    s.ara
        .enable_audio_source_samples_access(source, true)
        .unwrap();
    assert!(matches!(
        s.ara.create_audio_source(
            &info("odd"),
            AraSamples::Interleaved {
                channels: 2,
                data: vec![0.0; 3],
            },
        ),
        Err(AraWireError::BadValue(_))
    ));
    assert!(matches!(
        s.ara
            .create_audio_source(&info("pcm"), AraSamples::Silence { channels: 2 }),
        Err(AraWireError::BadValue(_)),
    ));
    s.ara.end_editing().unwrap();
}

/// Archive round trip through the worker: store in one worker, restore into
/// the objects of the same persistent ids in another; refusals keep their typed kinds.
fn archive_round_trip(
    kind: PluginFormatKind,
    descriptor: &PluginDescriptor,
    factory_id: &str,
    archive_id: &str,
) {
    use hyperion_plugin_host::ara::{
        ARCHIVE_VERSION, AraArchiveBytes, AraIdMap, AraRestoreFilter, AraStoreFilter,
    };
    let build = |ara: &mut SandboxAra| -> (AraObjectId, AraObjectId) {
        ara.begin_editing().unwrap();
        let source = ara
            .create_audio_source(
                &AraAudioSourceInfo {
                    name: None,
                    persistent_id: "src-a".into(),
                    sample_count: 4,
                    sample_rate: 48_000.0,
                    channel_count: 2,
                    merits_64_bit_samples: false,
                },
                AraSamples::Silence { channels: 2 },
            )
            .unwrap();
        let modification = ara
            .create_audio_modification(
                source,
                &AraAudioModification {
                    name: None,
                    persistent_id: "mod-a".into(),
                },
            )
            .unwrap();
        ara.end_editing().unwrap();
        (source, modification)
    };

    let mut first = open(kind, descriptor, AraRoles::ALL).unwrap();
    let (source, modification) = build(&mut first.ara);
    let archive = first.ara.store_archive().unwrap();
    assert_eq!(archive.factory_id, factory_id);
    assert_eq!(archive.archive_id, archive_id);
    assert_eq!(archive.archive_version, ARCHIVE_VERSION);
    assert_eq!(first.ara.store_archive().unwrap(), archive, "deterministic");
    let part = first
        .ara
        .store_archive_partial(&AraStoreFilter {
            document_data: false,
            audio_sources: vec![source],
            audio_modifications: vec![modification],
        })
        .unwrap();
    assert_eq!(part.data, b"HYPERION-ARA-DOC:\nsrc src-a\nmod mod-a");
    drop(first);

    let mut second = open(kind, descriptor, AraRoles::ALL).unwrap();
    build(&mut second.ara);
    second.ara.restore_archive(&archive).unwrap();
    let restored = log(&mut second.ara);
    for want in ["restored src src-a src-a", "restored mod mod-a mod-a"] {
        assert!(restored.iter().any(|l| l == want), "{want} in {restored:?}");
    }
    second
        .ara
        .restore_archive_partial(
            &part,
            &AraRestoreFilter {
                document_data: false,
                audio_sources: vec![AraIdMap::same("src-a")],
                audio_modifications: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(
        second.ara.restore_archive(&AraArchiveBytes {
            archive_id: "org.other".into(),
            ..archive.clone()
        }),
        Err(AraWireError::ForeignArchive("org.other".into()))
    );
    assert_eq!(
        second.ara.restore_archive(&AraArchiveBytes {
            factory_id: "com.other.plugin".into(),
            ..archive.clone()
        }),
        Err(AraWireError::ForeignFactory("com.other.plugin".into()))
    );
    second
        .ara
        .restore_archive(&AraArchiveBytes {
            archive_id: String::new(),
            ..archive.clone()
        })
        .unwrap();
    assert_eq!(
        second.ara.restore_archive(&AraArchiveBytes {
            archive_version: 9,
            ..archive.clone()
        }),
        Err(AraWireError::ArchiveVersion(9))
    );
    // The worker is still usable after the refusals.
    assert_eq!(
        second.ara.store_archive().unwrap().factory_id,
        archive.factory_id
    );
}

#[test]
fn an_archive_round_trips_between_workers() {
    archive_round_trip(
        PluginFormatKind::Vst3,
        &vst3_gain(),
        "org.hyperion.test.ara",
        "org.hyperion.test.ara.archive.2",
    );
}

/// The CLAP fixture shares the document controller and writes its own archive id.
#[test]
fn a_clap_archive_round_trips_between_workers() {
    archive_round_trip(
        PluginFormatKind::Clap,
        &clap_gain(),
        "org.hyperion.test.clap.ara",
        "org.hyperion.test.clap.ara.archive",
    );
}

/// The graph [`ara_content::check`] reads, built through the worker.
fn build_content_model(ara: &mut SandboxAra) -> ara_content::Ids {
    let source = |pid: &str| AraAudioSourceInfo {
        name: None,
        persistent_id: pid.into(),
        sample_count: 4,
        sample_rate: 48_000.0,
        channel_count: 2,
        merits_64_bit_samples: false,
    };
    let modification = |pid: &str| AraAudioModification {
        name: None,
        persistent_id: pid.into(),
    };
    let silence = || AraSamples::Silence { channels: 2 };
    ara.begin_editing().unwrap();
    let context = ara
        .create_musical_context(&AraMusicalContext {
            name: "Song".into(),
            order_index: 0,
            color: None,
        })
        .unwrap();
    let sequence = ara
        .create_region_sequence(&AraRegionSequence {
            name: "Vocals".into(),
            order_index: 0,
            musical_context: context,
            color: None,
        })
        .unwrap();
    let src = ara
        .create_audio_source(&source("src-1"), silence())
        .unwrap();
    let md = ara
        .create_audio_modification(src, &modification("mod-1"))
        .unwrap();
    let region = ara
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
    let garbage_source = ara
        .create_audio_source(&source("garbage-count"), silence())
        .unwrap();
    let other = ara
        .create_audio_source(&source("src-2"), silence())
        .unwrap();
    let negative_modification = ara
        .create_audio_modification(other, &modification("negative-count"))
        .unwrap();
    ara.end_editing().unwrap();
    ara_content::Ids {
        source: src,
        modification: md,
        region,
        garbage_source,
        negative_modification,
    }
}

fn content_flow(kind: PluginFormatKind, descriptor: &PluginDescriptor) {
    let mut s = open(kind, descriptor, AraRoles::ALL).unwrap();
    let ids = build_content_model(&mut s.ara);
    ara_content::check(&mut s.ara, &ids);
}

/// Content readers through the worker: the events are copied out of the
/// plug-in's reader inside the worker and cross whole.
#[test]
fn a_vst3_worker_serves_content() {
    content_flow(PluginFormatKind::Vst3, &vst3_gain());
}

#[test]
fn a_clap_worker_serves_content() {
    content_flow(PluginFormatKind::Clap, &clap_gain());
}

/// Content change notifications through the worker: the worker queues what the plug-in
/// announces inside `notify_model_updates` and a request drains it.
#[test]
fn a_vst3_worker_reports_content_changes() {
    changes_flow(PluginFormatKind::Vst3, &vst3_gain());
}

#[test]
fn a_clap_worker_reports_content_changes() {
    changes_flow(PluginFormatKind::Clap, &clap_gain());
}

fn changes_flow(kind: PluginFormatKind, descriptor: &PluginDescriptor) {
    let mut s = open(kind, descriptor, AraRoles::ALL).unwrap();
    let ids = build_content_model(&mut s.ara);
    ara_content::check_changes(&mut s.ara, &ids);
}

// ---------------------------------------------------------------------------------------------
// Streamed audio sources: the host serves the samples the plug-in reads.
// ---------------------------------------------------------------------------------------------

/// The deterministic content of the test provider: exact in `f32` and `f64`.
fn ramp(channel: usize, index: i64) -> f32 {
    ((index % 4096) as f32 + channel as f32 * 1000.0) / 4096.0
}

#[derive(Default)]
struct Seen {
    /// (reader, start) of every read, in the order the provider got them.
    reads: Vec<(u64, i64)>,
    opened: Vec<(u64, bool)>,
    closed: Vec<u64>,
}

struct Ramp {
    channels: usize,
    seen: Arc<Mutex<Seen>>,
    /// Reads from this sample on fail.
    fail_from: i64,
    /// While set, a read sleeps this long before it answers.
    stall: Arc<AtomicBool>,
    stall_for: Duration,
    dropped: Arc<AtomicBool>,
}

impl Drop for Ramp {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl AraSampleProvider for Ramp {
    fn read(
        &mut self,
        reader: u64,
        start: i64,
        out: &mut [&mut [f32]],
    ) -> Result<(), AraSampleError> {
        self.seen.lock().unwrap().reads.push((reader, start));
        if self.stall.load(Ordering::SeqCst) {
            std::thread::sleep(self.stall_for);
        }
        if start >= self.fail_from {
            return Err("test failure".into());
        }
        assert_eq!(out.len(), self.channels);
        assert!(out[0].len() <= MAX_CHUNK_FRAMES as usize);
        for (c, channel) in out.iter_mut().enumerate() {
            for (i, v) in channel.iter_mut().enumerate() {
                *v = ramp(c, start + i as i64);
            }
        }
        Ok(())
    }

    fn reader_opened(&mut self, reader: u64, wide: bool) {
        self.seen.lock().unwrap().opened.push((reader, wide));
    }

    fn reader_closed(&mut self, reader: u64) {
        self.seen.lock().unwrap().closed.push(reader);
    }
}

struct Probe {
    seen: Arc<Mutex<Seen>>,
    stall: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

fn provider(channels: usize, fail_from: i64, stall_for: Duration) -> (Box<Ramp>, Probe) {
    let probe = Probe {
        seen: Arc::default(),
        stall: Arc::default(),
        dropped: Arc::default(),
    };
    let p = Box::new(Ramp {
        channels,
        seen: Arc::clone(&probe.seen),
        fail_from,
        stall: Arc::clone(&probe.stall),
        stall_for,
        dropped: Arc::clone(&probe.dropped),
    });
    (p, probe)
}

fn stream_info(id: &str, samples: i64) -> AraAudioSourceInfo {
    AraAudioSourceInfo {
        name: None,
        persistent_id: id.into(),
        sample_count: samples,
        sample_rate: 48_000.0,
        channel_count: 2,
        merits_64_bit_samples: true,
    }
}

/// Makes a streamed stereo source of `samples` frames, sets the fixture's read plan, turns
/// access on (the plug-in reads) and returns the fixture's log lines of the reads.
fn stream_reads(
    s: &mut Session,
    id: &str,
    samples: i64,
    provider: Box<dyn AraSampleProvider>,
    plan: &str,
) -> (AraObjectId, Vec<String>) {
    s.ara.rename(&format!("ctl:read {plan} 2")).unwrap();
    s.ara.begin_editing().unwrap();
    let source = s
        .ara
        .create_audio_source_streamed(&stream_info(id, samples), provider)
        .unwrap();
    s.ara
        .enable_audio_source_samples_access(source, true)
        .unwrap();
    s.ara.end_editing().unwrap();
    let lines = log(&mut s.ara)
        .into_iter()
        .filter(|l| l.starts_with("src read "))
        .collect();
    (source, lines)
}

/// What one fixture thread logs for `reads` reads of `frames` frames from `start`.
fn expected_line(
    host: usize,
    thread: usize,
    ok: bool,
    start: i64,
    frames: usize,
    reads: usize,
) -> String {
    let (mut sum, mut first, mut last) = (0.0f64, 0.0f64, 0.0f64);
    if ok {
        for k in 0..reads {
            for c in 0..2 {
                for f in 0..frames {
                    let v = f64::from(ramp(c, start + (k * frames + f) as i64));
                    sum += v;
                    if k == 0 && c == 0 && f == 0 {
                        first = v;
                    }
                    last = v;
                }
            }
        }
    }
    format!(
        "src read h{host} t{thread} ok{} sum{sum} first{first} last{last}",
        u8::from(ok)
    )
}

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The values the plug-in reads through the bridge are the provider's, in chunks that follow
/// each other on one reader, in both widths.
fn stream_flow(kind: PluginFormatKind, descriptor: &PluginDescriptor) {
    for wide in [0, 1] {
        let mut s = open(kind, descriptor, AraRoles::ALL).unwrap();
        let (p, probe) = provider(2, i64::MAX, Duration::ZERO);
        // 40 000 frames cross as three chunks (16 384, 16 384, 7 232).
        let (source, lines) = stream_reads(
            &mut s,
            "streamed",
            200_000,
            p,
            &format!("100 40000 1 1 {wide}"),
        );
        assert_eq!(lines, [expected_line(source.0, 0, true, 100, 40_000, 1)]);
        let seen = probe.seen.lock().unwrap();
        let starts: Vec<i64> = seen.reads.iter().map(|r| r.1).collect();
        assert_eq!(starts, [100, 100 + 16_384, 100 + 32_768]);
        assert!(seen.reads.iter().all(|r| r.0 == seen.reads[0].0));
        assert_eq!(seen.opened, [(seen.reads[0].0, wide == 1)]);
        drop(seen);
        wait_for("the reader close notice", || {
            probe.seen.lock().unwrap().closed.len() == 1
        });
        // Destroying the source ends its provider.
        s.ara.begin_editing().unwrap();
        s.ara
            .enable_audio_source_samples_access(source, false)
            .unwrap();
        s.ara.end_editing().unwrap();
        s.ara.begin_editing().unwrap();
        s.ara.destroy_object(source).unwrap();
        s.ara.end_editing().unwrap();
        wait_for("the provider to be dropped", || {
            probe.dropped.load(Ordering::SeqCst)
        });
    }
}

#[test]
fn a_vst3_worker_streams_samples_from_the_host() {
    stream_flow(PluginFormatKind::Vst3, &vst3_gain());
}

#[test]
fn a_clap_worker_streams_samples_from_the_host() {
    stream_flow(PluginFormatKind::Clap, &clap_gain());
}

/// Several plug-in threads read one source at once, each with its own reader and several
/// reads; every one sees its own range, and per reader the provider saw the reads in order.
#[test]
fn concurrent_readers_get_their_own_samples_in_order() {
    let mut s = open(PluginFormatKind::Vst3, &vst3_gain(), AraRoles::ALL).unwrap();
    let (p, probe) = provider(2, i64::MAX, Duration::ZERO);
    let (source, lines) = stream_reads(&mut s, "many", 1 << 22, p, "0 20000 4 3 0");
    let want: Vec<String> = (0..4)
        .map(|t| expected_line(source.0, t, true, (t * 3 * 20_000) as i64, 20_000, 3))
        .collect();
    assert_eq!(lines, want);
    let seen = probe.seen.lock().unwrap();
    let mut readers: Vec<u64> = seen.reads.iter().map(|r| r.0).collect();
    readers.sort_unstable();
    readers.dedup();
    assert_eq!(readers.len(), 4);
    for reader in readers {
        let starts: Vec<i64> = seen
            .reads
            .iter()
            .filter(|r| r.0 == reader)
            .map(|r| r.1)
            .collect();
        assert_eq!(starts.len(), 6, "3 reads of 2 chunks");
        assert!(starts.windows(2).all(|w| w[0] < w[1]), "{starts:?}");
    }
}

/// A provider error, a range outside the source and a bad request fail the plug-in's read, with
/// zero samples; a later read works.
#[test]
fn a_provider_error_fails_the_read() {
    let mut s = open(PluginFormatKind::Vst3, &vst3_gain(), AraRoles::ALL).unwrap();
    let (p, probe) = provider(2, 50_000, Duration::ZERO);
    // Chunk 1 (40 000..56 384) is fine, chunk 2 starts at 56 384 and fails: the whole read fails.
    let (source, lines) = stream_reads(&mut s, "fails", 100_000, p, "40000 20000 1 1 0");
    assert_eq!(lines, [expected_line(source.0, 0, false, 0, 0, 0)]);
    assert_eq!(probe.seen.lock().unwrap().reads.len(), 2);
    // Outside the source the application refuses before the provider hears of it.
    s.ara.rename("ctl:read 90000 20000 1 1 0 2").unwrap();
    s.ara.begin_editing().unwrap();
    s.ara
        .enable_audio_source_samples_access(source, true)
        .unwrap();
    s.ara.end_editing().unwrap();
    let last = log(&mut s.ara)
        .into_iter()
        .rfind(|l| l.starts_with("src read "))
        .unwrap();
    assert_eq!(last, expected_line(source.0, 0, false, 0, 0, 0));
    assert_eq!(
        probe.seen.lock().unwrap().reads.len(),
        2,
        "the second chunk is not asked for"
    );
    // A good range still works.
    s.ara.rename("ctl:read 0 1000 1 1 0 2").unwrap();
    s.ara.begin_editing().unwrap();
    s.ara
        .enable_audio_source_samples_access(source, true)
        .unwrap();
    s.ara.end_editing().unwrap();
    let last = log(&mut s.ara)
        .into_iter()
        .rfind(|l| l.starts_with("src read "))
        .unwrap();
    assert_eq!(last, expected_line(source.0, 0, true, 0, 1000, 1));
}

/// A provider that stalls past the timeout fails the read in time, not after the stall; its late
/// answer does not disturb a later read.
#[test]
fn a_stalled_provider_fails_the_read_at_the_timeout() {
    let mut s = open(PluginFormatKind::Vst3, &vst3_gain(), AraRoles::ALL).unwrap();
    s.ara
        .set_sample_read_timeout(Duration::from_millis(300))
        .unwrap();
    let (p, probe) = provider(2, i64::MAX, Duration::from_millis(1500));
    probe.stall.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let (source, lines) = stream_reads(&mut s, "stalls", 100_000, p, "0 1000 1 1 0");
    let took = began.elapsed();
    assert_eq!(lines, [expected_line(source.0, 0, false, 0, 0, 0)]);
    assert!(took >= Duration::from_millis(250), "{took:?}");
    assert!(took < Duration::from_millis(1400), "{took:?}");
    // The provider is free again; the stalled request's answer arrives and is dropped.
    probe.stall.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(1600));
    s.ara.rename("ctl:read 500 1000 1 1 0 2").unwrap();
    s.ara.begin_editing().unwrap();
    s.ara
        .enable_audio_source_samples_access(source, true)
        .unwrap();
    s.ara.end_editing().unwrap();
    let last = log(&mut s.ara)
        .into_iter()
        .rfind(|l| l.starts_with("src read "))
        .unwrap();
    assert_eq!(last, expected_line(source.0, 0, true, 500, 1000, 1));
}

/// Providers go with the sandbox: its death ends the bridge threads and drops them; the document
/// calls fail instead of hanging.
#[test]
fn the_sandbox_ending_drops_the_providers() {
    let mut s = open(PluginFormatKind::Vst3, &vst3_gain(), AraRoles::ALL).unwrap();
    let (p, probe) = provider(2, i64::MAX, Duration::ZERO);
    let (_, lines) = stream_reads(&mut s, "dies", 10_000, p, "0 100 1 1 0");
    assert_eq!(lines.len(), 1);
    s.ara.kill_process();
    assert!(s.ara.begin_editing().is_err());
    drop(s);
    wait_for("the provider to be dropped", || {
        probe.dropped.load(Ordering::SeqCst)
    });
}

#[test]
fn streamed_sources_refuse_bad_shapes() {
    let mut s = open(PluginFormatKind::Vst3, &vst3_gain(), AraRoles::ALL).unwrap();
    s.ara.begin_editing().unwrap();
    let (p, _) = provider(2, i64::MAX, Duration::ZERO);
    let mut info = stream_info("zero", 100);
    info.channel_count = 0;
    assert!(s.ara.create_audio_source_streamed(&info, p).is_err());
    let (p, _) = provider(2, i64::MAX, Duration::ZERO);
    let mut info = stream_info("wide", 100);
    info.channel_count = 65;
    assert!(s.ara.create_audio_source_streamed(&info, p).is_err());
    let (p, _) = provider(2, i64::MAX, Duration::ZERO);
    assert!(
        s.ara
            .create_audio_source_streamed(&stream_info("neg", -1), p)
            .is_err()
    );
    assert!(matches!(
        s.ara.create_audio_source(
            &stream_info("raw", 100),
            AraSamples::Streamed {
                channels: 2,
                stream: 1
            }
        ),
        Err(AraWireError::BadValue(_))
    ));
    s.ara.end_editing().unwrap();
}

// ---- AraSession over the worker ----

fn session_from_handle(
    kind: PluginFormatKind,
    descriptor: &PluginDescriptor,
) -> (hyperion_plugin_host::ara::AraSession, PluginInstance) {
    session_with_roles(
        kind,
        descriptor,
        AraRoles(AraRoles::PLAYBACK_RENDERER.0 | AraRoles::EDITOR_VIEW.0),
    )
}

fn session_with_roles(
    kind: PluginFormatKind,
    descriptor: &PluginDescriptor,
    roles: AraRoles,
) -> (hyperion_plugin_host::ara::AraSession, PluginInstance) {
    let (instance, ara) = SandboxedFormat::new(kind, sandbox_config())
        .instantiate_ara(descriptor, &config(), "Song", roles)
        .unwrap();
    (
        hyperion_plugin_host::ara::AraSession::from_sandbox(ara).unwrap(),
        instance,
    )
}

#[test]
fn a_vst3_ara_session_runs_the_scenario_in_the_worker() {
    let d = vst3_gain();
    ara_session::scenario(
        &mut || session_from_handle(PluginFormatKind::Vst3, &d),
        true,
        "org.hyperion.test.ara",
    );
}

#[test]
fn a_clap_ara_session_runs_the_scenario_in_the_worker() {
    let d = clap_gain();
    ara_session::scenario(
        &mut || session_from_handle(PluginFormatKind::Clap, &d),
        true,
        "org.hyperion.test.clap.ara",
    );
}

#[test]
fn a_vst3_ara_session_gives_the_worker_the_tempo_map_and_bars() {
    let d = vst3_gain();
    ara_session::timeline_scenario(&mut || session_from_handle(PluginFormatKind::Vst3, &d));
}

#[test]
fn a_clap_ara_session_gives_the_worker_the_tempo_map_and_bars() {
    let d = clap_gain();
    ara_session::timeline_scenario(&mut || session_from_handle(PluginFormatKind::Clap, &d));
}

#[test]
fn a_vst3_ara_session_keeps_the_undo_clone_and_analysis_rules_in_the_worker() {
    let d = vst3_gain();
    ara_session::undo_clone_analysis_scenario(&mut || {
        session_from_handle(PluginFormatKind::Vst3, &d)
    });
}

#[test]
fn a_clap_ara_session_keeps_the_undo_clone_and_analysis_rules_in_the_worker() {
    let d = clap_gain();
    ara_session::undo_clone_analysis_scenario(&mut || {
        session_from_handle(PluginFormatKind::Clap, &d)
    });
}

#[test]
fn a_vst3_ara_session_keeps_removed_clips_in_its_undo_history_in_the_worker() {
    let d = vst3_gain();
    ara_session::session_undo_history_scenario(&mut || {
        session_from_handle(PluginFormatKind::Vst3, &d)
    });
}

#[test]
fn a_clap_ara_session_keeps_removed_clips_in_its_undo_history_in_the_worker() {
    let d = clap_gain();
    ara_session::session_undo_history_scenario(&mut || {
        session_from_handle(PluginFormatKind::Clap, &d)
    });
}

fn editor_roles() -> AraRoles {
    AraRoles(AraRoles::PLAYBACK_RENDERER.0 | AraRoles::EDITOR_RENDERER.0 | AraRoles::EDITOR_VIEW.0)
}

#[test]
fn a_vst3_ara_session_adds_its_sequences_to_the_worker_editor_renderer() {
    let d = vst3_gain();
    ara_session::editor_renderer_scenario(&mut || {
        session_with_roles(PluginFormatKind::Vst3, &d, editor_roles())
    });
}

#[test]
fn a_clap_ara_session_adds_its_sequences_to_the_worker_editor_renderer() {
    let d = clap_gain();
    ara_session::editor_renderer_scenario(&mut || {
        session_with_roles(PluginFormatKind::Clap, &d, editor_roles())
    });
}

#[test]
fn a_session_opens_in_the_worker_through_the_hosting_decision() {
    use hyperion_plugin_host::ara::{AraSession, AraSessionOpen};
    use hyperion_plugin_host::hosting::{Hosting, HostingPolicy, SandboxSetup};
    let d = vst3_gain();
    let setup = SandboxSetup {
        worker: Some(worker()),
        slow_creations_file: None,
    };
    ara_session::scenario(
        &mut || {
            let decision = HostingPolicy::with_sandbox(true).decide(&d, Some(Hosting::Sandboxed));
            AraSession::open(
                &d,
                &config(),
                &decision,
                &setup,
                &AraSessionOpen::new("Song"),
            )
            .unwrap()
        },
        true,
        "org.hyperion.test.ara",
    );
}
