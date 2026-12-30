//! Shared helpers of the CLAP and stress integration tests: fixture paths, a block runner whose
//! `process` call runs under the testkit's real-time guard, and event shorthands.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use hyperion_core::{
    AudioBuffer, AudioView, AudioViewMut, BusLayout, Event, EventBody, EventBuffer, ParamId,
    PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor, TransportInfo,
};
use hyperion_plugin_host::{HostEvent, ParentWindow, PluginInstance};

pub const RATE: f64 = 48_000.0;
pub const BLOCK: u32 = 64;

#[path = "examples.rs"]
pub mod examples;

/// The built fixture library ([`examples::library`]).
pub fn fixture(name: &str) -> PathBuf {
    examples::library(name)
}

/// A scratch directory for one test.
pub fn scratch(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("plugin-host")
        .join(test);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Copies `source` to `target` unless an identical copy (same size and modification time) is
/// already there: the scratch folders outlive a run, and a copy left by an older fixture build
/// would hide new classes.
pub fn copy_fresh(source: &Path, target: &Path) {
    let stamp = |p: &Path| {
        std::fs::metadata(p)
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    };
    if stamp(target).is_none() || stamp(target) != stamp(source) {
        std::fs::copy(source, target).unwrap();
    }
}

/// Prepares the processor with the instance's own layout.
pub fn prepare(instance: &mut PluginInstance) -> BusLayout {
    let layout = instance.controller.descriptor().layout.clone();
    instance
        .processor
        .prepare(&PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            layout: layout.clone(),
        })
        .unwrap();
    layout
}

/// Buffers and event storage for running blocks.
pub struct Rig {
    pub main: AudioBuffer,
    pub aux_in: Vec<AudioBuffer>,
    pub aux_out: Vec<AudioBuffer>,
    pub events_out: EventBuffer,
    pub transport: TransportInfo,
}

impl Rig {
    pub fn new(layout: &BusLayout) -> Self {
        Self {
            main: AudioBuffer::new(layout.main_channels(), BLOCK as usize),
            aux_in: layout
                .aux_inputs()
                .iter()
                .map(|b| AudioBuffer::new(b.channels(), BLOCK as usize))
                .collect(),
            aux_out: layout
                .aux_outputs()
                .iter()
                .map(|b| AudioBuffer::new(b.channels(), BLOCK as usize))
                .collect(),
            events_out: EventBuffer::with_capacity(4096),
            transport: TransportInfo::default(),
        }
    }

    /// Runs one block; the processor call itself runs under the real-time guard.
    pub fn run(
        &mut self,
        processor: &mut dyn Processor,
        frames: u32,
        events: &[Event],
    ) -> ProcessStatus {
        self.events_out.clear();
        let aux_in: Vec<AudioView<'_>> = self.aux_in.iter().map(AudioBuffer::view).collect();
        let mut aux_out: Vec<AudioViewMut<'_>> =
            self.aux_out.iter_mut().map(AudioBuffer::view_mut).collect();
        self.main.set_frames(frames as usize);
        let mut ctx = ProcessContext {
            frames,
            main: self.main.view_mut(),
            aux_inputs: &aux_in,
            aux_outputs: &mut aux_out,
            events_in: events,
            events_out: &mut self.events_out,
            sysex_in: &[],
            transport: &self.transport,
        };
        hyperion_testkit::rt::assert_rt_safe(|| processor.process(&mut ctx))
    }

    /// Output parameter points `(frame, normalized)` of parameter `id`.
    pub fn params_out(&self, id: u32) -> Vec<(u32, f64)> {
        self.events_out
            .as_slice()
            .iter()
            .filter_map(|e| match e.body {
                EventBody::Param {
                    id: ParamId(i),
                    value,
                } if i == id => Some((e.frame, value)),
                _ => None,
            })
            .collect()
    }

    /// The single output value of parameter `id`.
    pub fn param_out(&self, id: u32) -> f64 {
        let points = self.params_out(id);
        assert_eq!(points.len(), 1, "output param {id}: {points:?}");
        points[0].1
    }
}

/// A parameter automation point.
pub fn param(frame: u32, id: u32, value: f64) -> Event {
    Event::new(
        frame,
        EventBody::Param {
            id: ParamId(id),
            value,
        },
    )
}

/// Collects the host events the controller raises.
pub fn recorder(instance: &mut PluginInstance) -> Rc<RefCell<Vec<HostEvent>>> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    instance
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    events
}

/// A parent handle of this platform's window system (fixture editors only store it).
pub fn native_parent() -> ParentWindow {
    if cfg!(target_os = "windows") {
        ParentWindow::Win32 { hwnd: 0x1000 }
    } else if cfg!(target_os = "macos") {
        ParentWindow::AppKit {
            ns_view: std::ptr::without_provenance_mut(0x1000),
        }
    } else {
        ParentWindow::X11 { window: 0x1000 }
    }
}

/// A parent handle of a window system the fixture editors do not accept.
pub fn foreign_parent() -> ParentWindow {
    if cfg!(target_os = "windows") {
        ParentWindow::X11 { window: 1 }
    } else {
        ParentWindow::Win32 { hwnd: 1 }
    }
}

/// The program names once the list is there: CLAP preset discovery runs in the background, so a
/// first `programs` call may be empty. Pumps `idle` meanwhile.
pub fn programs_when_ready(
    controller: &mut dyn hyperion_plugin_host::PluginController,
) -> Vec<String> {
    let start = std::time::Instant::now();
    loop {
        controller.idle();
        let programs = controller.programs();
        if !programs.is_empty() || start.elapsed() > std::time::Duration::from_secs(20) {
            return programs;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
