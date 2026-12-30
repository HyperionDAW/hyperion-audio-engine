//! Embedded CLAP plugin editors (`clap_plugin_gui`).
//!
//! The editor is created for the native API of the parent window (`win32`, `cocoa` or `x11`),
//! embedded (never floating), scaled, parented and shown (`create`, `set_scale`, `set_parent`,
//! `show`). Dropping the editor hides and destroys the plugin GUI (skipped once the plugin
//! crashed).
//!
//! CLAP sizes are physical pixels on Windows and X11 and logical pixels on macOS, where
//! `set_scale` is never called (as in the legacy host); [`PluginEditor`] works in logical pixels
//! and reports the CLAP unit as its native size.
//!
//! Resize requests from the plugin reach the host as [`crate::HostEvent::ResizeRequested`]
//! through the controller's `idle`. Requests made while the host itself resizes or rescales the
//! GUI raise no event: the caller reads the outcome from the editor.

use core::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clack_extensions::gui::{GuiApiType, GuiConfiguration, GuiSize, PluginGui, Window};
use clack_host::prelude::PluginMainThreadHandle;

use super::instance::ClapCore;
use crate::editor_open::{OpenClock, OpenStep};
use crate::{ParentWindow, PluginEditor, PluginError};

/// `true` where CLAP GUI sizes are physical pixels and the host sets the scale.
const PHYSICAL_PIXELS: bool = !cfg!(target_os = "macos");

fn sane_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to the u32 range and rounded before the cast"
)]
fn scaled(extent: u32, factor: f64) -> u32 {
    (f64::from(extent) * factor)
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32
}

/// CLAP GUI size to logical pixels.
pub(crate) fn logical_size(native: (u32, u32), scale: f64) -> (u32, u32) {
    if PHYSICAL_PIXELS {
        let factor = 1.0 / sane_scale(scale);
        (scaled(native.0, factor), scaled(native.1, factor))
    } else {
        native
    }
}

/// Logical pixels to the CLAP GUI size unit.
fn native_size_of(logical: (u32, u32), scale: f64) -> (u32, u32) {
    if PHYSICAL_PIXELS {
        let factor = sane_scale(scale);
        (scaled(logical.0, factor), scaled(logical.1, factor))
    } else {
        logical
    }
}

/// The GUI API of the current platform.
pub(crate) fn platform_api() -> GuiApiType<'static> {
    if cfg!(target_os = "windows") {
        GuiApiType::WIN32
    } else if cfg!(target_os = "macos") {
        GuiApiType::COCOA
    } else {
        GuiApiType::X11
    }
}

fn embedded(api: GuiApiType<'static>) -> GuiConfiguration<'static> {
    GuiConfiguration {
        api_type: api,
        is_floating: false,
    }
}

/// `true` when the plugin can embed its GUI with the platform API (main thread).
pub(crate) fn supports_embedding(gui: &PluginGui, plugin: &PluginMainThreadHandle<'_>) -> bool {
    gui.is_api_supported(plugin, embedded(platform_api()))
}

/// An open CLAP editor.
pub struct ClapEditor {
    core: Arc<ClapCore>,
    gui: PluginGui,
    /// Last size read from the plugin (CLAP units); reported once the plugin stops answering.
    last: Cell<(u32, u32)>,
    scale: f64,
    resizable: bool,
}

impl core::fmt::Debug for ClapEditor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClapEditor")
            .field("size", &self.last.get())
            .field("scale", &self.scale)
            .field("resizable", &self.resizable)
            .finish_non_exhaustive()
    }
}

impl ClapEditor {
    /// Creates the plugin GUI inside `parent` for a display with content scale `scale` (main
    /// thread).
    pub(crate) fn open(
        core: Arc<ClapCore>,
        parent: ParentWindow,
        scale: f64,
        clock: &mut OpenClock,
    ) -> Result<Self, PluginError> {
        let gui = core.ext.gui.ok_or(PluginError::Unsupported)?;
        let scale = sane_scale(scale);
        let api = match parent {
            ParentWindow::Win32 { .. } => GuiApiType::WIN32,
            ParentWindow::AppKit { .. } => GuiApiType::COCOA,
            ParentWindow::X11 { .. } => GuiApiType::X11,
        };
        let requests = Arc::clone(&core.requests);
        requests
            .gui_scale_bits
            .store(scale.to_bits(), Ordering::Release);
        // Whatever the plugin asks for while it is set up is read back below, not reported.
        requests.host_sizing.store(true, Ordering::Release);
        let opened = core.main(|i| {
            let plugin = i.plugin_handle();
            if !gui.is_api_supported(&plugin, embedded(api)) {
                return Err(PluginError::Rejected(
                    "the plugin GUI does not support this window system".into(),
                ));
            }
            gui.create(&plugin, embedded(api))
                .map_err(|_| PluginError::Rejected("the plugin could not create its GUI".into()))?;
            if PHYSICAL_PIXELS {
                // A plugin that handles DPI itself declines; that is not an error.
                let _ = gui.set_scale(&plugin, scale);
            }
            let window = match parent {
                // SAFETY: the caller hands a live native window of the matching kind.
                ParentWindow::Win32 { hwnd } => unsafe {
                    Window::from_win32_hwnd(hwnd as *mut core::ffi::c_void)
                },
                // SAFETY: as above.
                ParentWindow::AppKit { ns_view } => unsafe { Window::from_cocoa_nsview(ns_view) },
                ParentWindow::X11 { window } => {
                    Window::from_x11_handle(core::ffi::c_ulong::try_from(window).unwrap_or(0))
                }
            };
            clock.enter(OpenStep::Attach);
            // SAFETY: the parent window outlives the editor (it is destroyed before the parent
            // by dropping the editor).
            if unsafe { gui.set_parent(&plugin, window) }.is_err() {
                gui.destroy(&plugin);
                return Err(PluginError::Rejected(
                    "the plugin GUI refused the parent window".into(),
                ));
            }
            clock.enter(OpenStep::FirstSize);
            let size = gui
                .get_size(&plugin)
                .map_or((0, 0), |s| (s.width, s.height));
            let resizable = gui.can_resize(&plugin);
            clock.enter(OpenStep::Attach);
            let _ = gui.show(&plugin);
            Ok((size, resizable))
        });
        requests.host_sizing.store(false, Ordering::Release);
        let (size, resizable) = match opened {
            Some(result) => result?,
            None if core.is_poisoned() => {
                return Err(PluginError::Crashed(
                    core.fault()
                        .map_or_else(|| "plugin fault".to_owned(), |f| f.to_string()),
                ));
            }
            None => {
                return Err(PluginError::Rejected(
                    "editors open on the plugin main thread".into(),
                ));
            }
        };
        Ok(Self {
            core,
            gui,
            last: Cell::new(size),
            scale,
            resizable,
        })
    }

    /// The GUI size in CLAP units, read from the plugin (the last known size once it stopped
    /// answering).
    fn read_size(&self) -> (u32, u32) {
        let gui = self.gui;
        let read = self.core.main(|i| {
            gui.get_size(&i.plugin_handle())
                .map(|s| (s.width, s.height))
        });
        if let Some(Some(size)) = read {
            self.last.set(size);
        }
        self.last.get()
    }

    /// Runs a host-initiated size or scale call: the plugin's resize requests raise no event.
    fn host_sizing(&self, call: impl FnOnce()) {
        let flag = &self.core.requests.host_sizing;
        flag.store(true, Ordering::Release);
        call();
        flag.store(false, Ordering::Release);
    }
}

impl PluginEditor for ClapEditor {
    fn size(&self) -> (u32, u32) {
        logical_size(self.read_size(), self.scale)
    }

    fn native_size(&self) -> (u32, u32) {
        self.read_size()
    }

    fn can_resize(&self) -> bool {
        self.resizable
    }

    fn set_size(&mut self, width: u32, height: u32) -> (u32, u32) {
        let wanted = native_size_of((width, height), self.scale);
        if !self.resizable || self.read_size() == wanted {
            return self.size();
        }
        let gui = self.gui;
        self.host_sizing(|| {
            self.core.main(|i| {
                let plugin = i.plugin_handle();
                let wanted = GuiSize {
                    width: wanted.0,
                    height: wanted.1,
                };
                let size = gui.adjust_size(&plugin, wanted).unwrap_or(wanted);
                let _ = gui.set_size(&plugin, size);
            });
        });
        self.size()
    }

    fn set_scale(&mut self, scale: f64) {
        let scale = sane_scale(scale);
        self.scale = scale;
        self.core
            .requests
            .gui_scale_bits
            .store(scale.to_bits(), Ordering::Release);
        if !PHYSICAL_PIXELS {
            return;
        }
        let gui = self.gui;
        self.host_sizing(|| {
            self.core.main(|i| {
                let _ = gui.set_scale(&i.plugin_handle(), scale);
            });
        });
    }
}

impl Drop for ClapEditor {
    fn drop(&mut self) {
        self.core.check_main_thread("editor close");
        let gui = self.gui;
        self.core.main(|i| {
            let plugin = i.plugin_handle();
            let _ = gui.hide(&plugin);
            gui.destroy(&plugin);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_conversion() {
        assert_eq!(sane_scale(f64::NAN).to_bits(), 1.0f64.to_bits());
        assert_eq!(sane_scale(0.0).to_bits(), 1.0f64.to_bits());
        if PHYSICAL_PIXELS {
            assert_eq!(logical_size((800, 600), 2.0), (400, 300));
            assert_eq!(native_size_of((400, 300), 1.5), (600, 450));
            assert_eq!(logical_size((801, 601), 1.5), (534, 401));
        } else {
            assert_eq!(logical_size((800, 600), 2.0), (800, 600));
            assert_eq!(native_size_of((400, 300), 1.5), (400, 300));
        }
        // A scale that was never set (zero bits) reads as 1.
        assert_eq!(logical_size((640, 480), f64::from_bits(0)), (640, 480));
    }
}
