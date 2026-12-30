//! `AraSession` in process: the shared scenario against the VST3 and the
//! CLAP ARA fixtures, opened through the same entry the app calls.

use hyperion_plugin_host::ara::{AraRoles, AraSession, AraSessionOpen};
use hyperion_plugin_host::hosting::{Hosting, HostingPolicy, SandboxSetup};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginDescriptor, PluginFormat, PluginInstance, Vst3Format,
};

use crate::ara_session::{
    editor_renderer_scenario, scenario, session_undo_history_scenario, timeline_scenario,
    undo_clone_analysis_scenario,
};
use crate::rig::{BLOCK, RATE, fixture};

fn config() -> InstantiateConfig {
    InstantiateConfig {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        layout: None,
        all_output_buses: false,
    }
}

fn opener(descriptor: PluginDescriptor) -> impl FnMut() -> (AraSession, PluginInstance) {
    opener_with(descriptor, AraSessionOpen::new("Song").roles)
}

fn opener_with(
    descriptor: PluginDescriptor,
    roles: AraRoles,
) -> impl FnMut() -> (AraSession, PluginInstance) {
    move || {
        let decision =
            HostingPolicy::with_sandbox(false).decide(&descriptor, Some(Hosting::InProcess));
        AraSession::open(
            &descriptor,
            &config(),
            &decision,
            &SandboxSetup::default(),
            &AraSessionOpen {
                roles,
                ..AraSessionOpen::new("Song")
            },
        )
        .unwrap()
    }
}

fn vst3_ara() -> PluginDescriptor {
    Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3_ara"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Gain ARA")
        .unwrap()
}

fn clap_ara() -> PluginDescriptor {
    ClapFormat::new()
        .scan(&fixture("hyperion_test_clap"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test CLAP Gain")
        .unwrap()
}

const EDITOR_ROLES: AraRoles =
    AraRoles(AraRoles::PLAYBACK_RENDERER.0 | AraRoles::EDITOR_RENDERER.0 | AraRoles::EDITOR_VIEW.0);

#[test]
fn a_vst3_ara_session_edits_saves_and_restores_in_process() {
    let descriptor = Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3_ara"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test Gain ARA")
        .unwrap();
    scenario(&mut opener(descriptor), false, "org.hyperion.test.ara");
}

#[test]
fn a_clap_ara_session_edits_saves_and_restores_in_process() {
    let descriptor = ClapFormat::new()
        .scan(&fixture("hyperion_test_clap"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test CLAP Gain")
        .unwrap();
    scenario(&mut opener(descriptor), false, "org.hyperion.test.clap.ara");
}

#[test]
fn a_plug_in_without_ara_does_not_open_as_a_session() {
    let descriptor = Vst3Format::new()
        .scan(&fixture("hyperion_test_vst3"))
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let decision = HostingPolicy::with_sandbox(false).decide(&descriptor, Some(Hosting::InProcess));
    let err = AraSession::open(
        &descriptor,
        &config(),
        &decision,
        &SandboxSetup::default(),
        &AraSessionOpen::new("Song"),
    )
    .unwrap_err();
    assert_eq!(
        err,
        hyperion_plugin_host::ara::AraSessionError::NoAraFactory
    );
}

#[test]
fn a_vst3_ara_session_gives_the_plug_in_the_tempo_map_and_bars_in_process() {
    timeline_scenario(&mut opener(vst3_ara()));
}

#[test]
fn a_clap_ara_session_gives_the_plug_in_the_tempo_map_and_bars_in_process() {
    timeline_scenario(&mut opener(clap_ara()));
}

#[test]
fn a_vst3_ara_session_adds_its_sequences_to_the_editor_renderer_in_process() {
    editor_renderer_scenario(&mut opener_with(vst3_ara(), EDITOR_ROLES));
}

#[test]
fn a_clap_ara_session_adds_its_sequences_to_the_editor_renderer_in_process() {
    editor_renderer_scenario(&mut opener_with(clap_ara(), EDITOR_ROLES));
}

#[test]
fn a_vst3_ara_session_keeps_the_undo_clone_and_analysis_rules_in_process() {
    undo_clone_analysis_scenario(&mut opener(vst3_ara()));
}

#[test]
fn a_clap_ara_session_keeps_the_undo_clone_and_analysis_rules_in_process() {
    undo_clone_analysis_scenario(&mut opener(clap_ara()));
}

#[test]
fn a_vst3_ara_session_keeps_removed_clips_in_its_undo_history_in_process() {
    session_undo_history_scenario(&mut opener(vst3_ara()));
}

#[test]
fn a_clap_ara_session_keeps_removed_clips_in_its_undo_history_in_process() {
    session_undo_history_scenario(&mut opener(clap_ara()));
}
