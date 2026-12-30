//! The main-thread half of an LV2 instance: parameters from the input control ports, values
//! through the shared [`ControlValues`], state through a [`StateIo`] seam (on Linux `lilv`
//! state in the legacy Turtle form, in the tests a fake).
//!
//! Parameter ids are the port indices (stable for a plug-in version, as LV2 port indices are
//! part of its interface); normalised values map linearly onto the port range.
//!
//! The plug-in's own UI comes from a [`UiFactory`] (on Linux the X11 UI of
//! `lv2::x11_ui`). The controller drives it from [`PluginController::idle`]: edits the UI
//! wrote are applied and reported, changed port values (inputs and outputs) are shown, and the
//! UI's own idle runs.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyperion_core::{ParamFlags, ParamId, ParamInfo, ParamRange};

use super::ports::{ControlPort, ControlValues, PortPlan};
use crate::{
    HostEvent, KeyAnswer, OfferedKey, ParentWindow, PluginController, PluginDescriptor,
    PluginEditor, PluginError, PluginFormatKind, PluginState,
};

/// One thing the UI wrote, waiting for the controller's idle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiEdit {
    /// A plain value for the control port `index`.
    Value(u32, f32),
    /// The user grabbed (`true`) or released (`false`) the control of port `index`
    /// (`ui:touch`), reported as a gesture.
    Touch(u32, bool),
}

/// What the UI wrote, in order, waiting for the controller's idle.
pub type UiEdits = Rc<RefCell<Vec<UiEdit>>>;

/// A plug-in UI open inside a host window. The editor half is what the host sizes and closes;
/// the rest is driven by the controller's idle.
pub trait UiDriver: PluginEditor {
    /// Shows `value` on port `index` (an input control the host changed, or an output).
    fn port_event(&mut self, index: u32, value: f32);
    /// Runs the UI's own idle work. `false` once the UI asked to be closed.
    fn idle(&mut self) -> bool;
    /// A size the UI asked its window to take since the last call.
    fn take_resize(&mut self) -> Option<(u32, u32)> {
        None
    }
}

/// Opens the plug-in's UI.
pub trait UiFactory {
    /// The UI inside `parent` for a display with content scale `scale` (1.0 = 96 DPI); it
    /// queues its port writes in `edits`.
    ///
    /// # Errors
    /// The UI could not be loaded or created.
    fn open(
        &mut self,
        parent: ParentWindow,
        scale: f64,
        edits: UiEdits,
    ) -> Result<Box<dyn UiDriver>, PluginError>;
}

/// How often an open UI wants the controller's idle.
const UI_IDLE: Duration = Duration::from_millis(33);

type SharedUi = Rc<RefCell<Box<dyn UiDriver>>>;

/// The controller's view of the open UI: the editor handed to the host holds it.
struct OpenUi {
    driver: Weak<RefCell<Box<dyn UiDriver>>>,
    edits: UiEdits,
    /// Bits of the value last shown per port: parameters, then outputs.
    shown: Vec<Option<u32>>,
    closed: bool,
}

/// The editor the host holds: closing it (dropping) closes the UI.
struct UiEditor(SharedUi);

impl PluginEditor for UiEditor {
    fn size(&self) -> (u32, u32) {
        self.0.borrow().size()
    }

    fn can_resize(&self) -> bool {
        self.0.borrow().can_resize()
    }

    fn set_size(&mut self, width: u32, height: u32) -> (u32, u32) {
        self.0.borrow_mut().set_size(width, height)
    }

    fn set_scale(&mut self, scale: f64) {
        self.0.borrow_mut().set_scale(scale);
    }

    fn native_size(&self) -> (u32, u32) {
        self.0.borrow().native_size()
    }

    fn set_focus(&mut self, focused: bool) {
        self.0.borrow_mut().set_focus(focused);
    }

    fn wheel(&mut self, distance: f32) -> bool {
        self.0.borrow_mut().wheel(distance)
    }

    fn offer_key(&mut self, key: OfferedKey) -> KeyAnswer {
        self.0.borrow_mut().offer_key(key)
    }
}

/// Saving and restoring an instance's full state (control ports and the plug-in's own
/// properties).
pub trait StateIo {
    /// The state as the bytes kept in the project.
    fn save(
        &mut self,
        values: &ControlValues,
        ports: &[ControlPort],
    ) -> Result<Vec<u8>, PluginError>;
    /// Restores `data`; returns the control port values it carries as `(symbol, value)`.
    fn load(&mut self, data: &[u8]) -> Result<Vec<(String, f32)>, PluginError>;
}

/// The controller of one LV2 instance.
pub struct Lv2Controller {
    descriptor: PluginDescriptor,
    ports: Vec<ControlPort>,
    params: Vec<ParamInfo>,
    outputs: Vec<ControlPort>,
    values: Arc<ControlValues>,
    state: Box<dyn StateIo>,
    handler: Option<Box<dyn FnMut(HostEvent)>>,
    ui: Option<Box<dyn UiFactory>>,
    open_ui: Option<OpenUi>,
}

impl core::fmt::Debug for Lv2Controller {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Lv2Controller")
            .field("descriptor", &self.descriptor.id)
            .field("params", &self.params.len())
            .finish_non_exhaustive()
    }
}

/// The parameter of one input control port.
fn param_info(port: &ControlPort) -> ParamInfo {
    let range = ParamRange::Linear {
        min: f64::from(port.min),
        max: f64::from(port.max),
    };
    let mut info = ParamInfo::new(
        ParamId(port.index),
        if port.name.is_empty() {
            port.symbol.clone()
        } else {
            port.name.clone()
        },
        range,
        f64::from(port.default),
    );
    info.short_name = port.symbol.clone();
    info.flags = ParamFlags::AUTOMATABLE;
    info
}

impl Lv2Controller {
    /// The controller over `values` for the parameters of `plan`.
    #[must_use]
    pub fn new(
        descriptor: PluginDescriptor,
        plan: &PortPlan,
        values: Arc<ControlValues>,
        state: Box<dyn StateIo>,
    ) -> Self {
        Self {
            descriptor,
            params: plan.parameters.iter().map(param_info).collect(),
            ports: plan.parameters.clone(),
            outputs: plan.outputs.clone(),
            values,
            state,
            handler: None,
            ui: None,
            open_ui: None,
        }
    }

    /// The controller with the plug-in's UI.
    #[must_use]
    pub fn with_ui(mut self, ui: Box<dyn UiFactory>) -> Self {
        self.ui = Some(ui);
        self
    }

    /// Applies the UI's edits and reports them; shows changed values; runs the UI's idle.
    fn drive_ui(&mut self) {
        let Some(open) = &mut self.open_ui else {
            return;
        };
        let Some(driver) = open.driver.upgrade() else {
            self.open_ui = None;
            return;
        };
        let edits: Vec<UiEdit> = open.edits.borrow_mut().drain(..).collect();
        for edit in edits {
            let (index, value) = match edit {
                UiEdit::Value(index, value) => (index, value),
                UiEdit::Touch(index, grabbed) => {
                    if self.ports.iter().any(|p| p.index == index)
                        && let Some(handler) = &mut self.handler
                    {
                        handler(if grabbed {
                            HostEvent::GestureBegin(ParamId(index))
                        } else {
                            HostEvent::GestureEnd(ParamId(index))
                        });
                    }
                    continue;
                }
            };
            let Some(i) = self.ports.iter().position(|p| p.index == index) else {
                continue;
            };
            if !value.is_finite() {
                continue;
            }
            let port = &self.ports[i];
            let value = value.clamp(port.min, port.max);
            self.values.set(i, value);
            // The UI already shows what it wrote.
            open.shown[i] = Some(value.to_bits());
            if let Some(handler) = &mut self.handler {
                handler(HostEvent::ParamChanged(
                    ParamId(index),
                    f64::from(port.normalise(value)),
                ));
            }
        }
        let mut driver = driver.borrow_mut();
        let shown_ports = self
            .ports
            .iter()
            .enumerate()
            .filter_map(|(i, port)| Some((i, port.index, self.values.get(i)?)));
        let shown_outputs = self.outputs.iter().enumerate().filter_map(|(j, port)| {
            Some((self.ports.len() + j, port.index, self.values.output(j)?))
        });
        for (slot, index, value) in shown_ports.chain(shown_outputs) {
            if open.shown[slot] != Some(value.to_bits()) {
                open.shown[slot] = Some(value.to_bits());
                driver.port_event(index, value);
            }
        }
        if !open.closed && !driver.idle() {
            open.closed = true;
        }
        let resize = driver.take_resize();
        // The host resizes the window in this call, which reaches the UI again.
        drop(driver);
        if let Some((width, height)) = resize
            && let Some(handler) = &mut self.handler
        {
            handler(HostEvent::ResizeRequested { width, height });
        }
    }

    fn position(&self, id: ParamId) -> Option<usize> {
        self.ports.iter().position(|p| p.index == id.0)
    }

    /// Sets the parameter `id` from a normalised value.
    pub fn set_normalized(&mut self, id: ParamId, normalized: f64) {
        if let Some(i) = self.position(id) {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "control ports are f32 by the LV2 specification"
            )]
            let plain = self.ports[i].denormalise(normalized as f32);
            self.values.set(i, plain);
        }
    }
}

impl PluginController for Lv2Controller {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    fn param_value(&self, id: ParamId) -> f64 {
        self.position(id)
            .and_then(|i| Some(self.ports[i].normalise(self.values.get(i)?)))
            .map_or(0.0, f64::from)
    }

    fn format_param(&self, id: ParamId, normalized: f64) -> String {
        let Some(i) = self.position(id) else {
            return String::new();
        };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "control ports are f32 by the LV2 specification"
        )]
        let plain = self.ports[i].denormalise(normalized as f32);
        format!("{plain:.2}")
    }

    fn save_state(&mut self) -> Result<PluginState, PluginError> {
        let data = self.state.save(&self.values, &self.ports)?;
        Ok(PluginState {
            format: PluginFormatKind::Lv2,
            data,
        })
    }

    fn load_state(&mut self, state: &PluginState) -> Result<(), PluginError> {
        if state.format != PluginFormatKind::Lv2 {
            return Err(PluginError::InvalidState(format!(
                "a {:?} state for an LV2 plug-in",
                state.format
            )));
        }
        for (symbol, value) in self.state.load(&state.data)? {
            if let Some(i) = self.ports.iter().position(|p| p.symbol == symbol) {
                self.values
                    .set(i, value.clamp(self.ports[i].min, self.ports[i].max));
            }
        }
        Ok(())
    }

    fn has_editor(&self) -> bool {
        self.ui.is_some()
    }

    fn open_editor(&mut self, parent: ParentWindow) -> Result<Box<dyn PluginEditor>, PluginError> {
        self.open_editor_scaled(parent, 1.0)
    }

    /// The scale reaches the UI when it is created (`ui:scaleFactor`).
    fn open_editor_scaled(
        &mut self,
        parent: ParentWindow,
        scale: f64,
    ) -> Result<Box<dyn PluginEditor>, PluginError> {
        let factory = self.ui.as_mut().ok_or(PluginError::Unsupported)?;
        let edits = UiEdits::default();
        let driver: SharedUi = Rc::new(RefCell::new(factory.open(
            parent,
            scale,
            Rc::clone(&edits),
        )?));
        self.open_ui = Some(OpenUi {
            driver: Rc::downgrade(&driver),
            edits,
            shown: vec![None; self.ports.len() + self.outputs.len()],
            closed: false,
        });
        // The UI starts from the current values.
        self.drive_ui();
        Ok(Box::new(UiEditor(driver)))
    }

    fn idle(&mut self) {
        self.drive_ui();
    }

    fn next_idle_deadline(&self) -> Option<Instant> {
        let open = self.open_ui.as_ref()?;
        (open.driver.strong_count() > 0 && !open.closed).then(|| Instant::now() + UI_IDLE)
    }

    fn set_host_event_handler(&mut self, handler: Box<dyn FnMut(HostEvent)>) {
        self.handler = Some(handler);
    }

    fn set_param_value(&mut self, id: ParamId, normalized: f64) -> Result<(), PluginError> {
        self.set_normalized(id, normalized);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lv2::ports::ControlBank;
    use crate::lv2::{Lv2Port, Lv2PortKind};

    /// Keeps the control values as `symbol=value` lines.
    struct Lines;

    impl StateIo for Lines {
        fn save(
            &mut self,
            values: &ControlValues,
            ports: &[ControlPort],
        ) -> Result<Vec<u8>, PluginError> {
            let mut text = String::new();
            for (i, port) in ports.iter().enumerate() {
                text.push_str(&format!(
                    "{}={}\n",
                    port.symbol,
                    values.get(i).unwrap_or(0.0)
                ));
            }
            Ok(text.into_bytes())
        }

        fn load(&mut self, data: &[u8]) -> Result<Vec<(String, f32)>, PluginError> {
            let text =
                std::str::from_utf8(data).map_err(|e| PluginError::InvalidState(e.to_string()))?;
            Ok(text
                .lines()
                .filter_map(|l| {
                    let (s, v) = l.split_once('=')?;
                    Some((s.to_owned(), v.parse().ok()?))
                })
                .collect())
        }
    }

    fn controller() -> (Lv2Controller, ControlBank) {
        let port = |index, symbol: &str, range| Lv2Port {
            index,
            symbol: symbol.to_owned(),
            name: format!("{symbol} name"),
            kind: Lv2PortKind::Control,
            input: true,
            side_chain: false,
            midi: false,
            range: Some(range),
        };
        let plan = PortPlan::new(&[
            port(3, "gain", (-90.0, 24.0, 0.0)),
            port(7, "mix", (0.0, 1.0, 1.0)),
        ]);
        let bank = ControlBank::new(&plan);
        let descriptor = crate::lv2::descriptor(&crate::lv2::Lv2PluginInfo {
            uri: "urn:test".to_owned(),
            name: "Test".to_owned(),
            vendor: String::new(),
            class_uri: String::new(),
            class_label: String::new(),
            class_parents: Vec::new(),
            bundle: std::path::PathBuf::new(),
            binary: std::path::PathBuf::new(),
            has_ui: false,
            ports: Vec::new(),
        });
        let controller = Lv2Controller::new(
            descriptor,
            &plan,
            Arc::clone(bank.values()),
            Box::new(Lines),
        );
        (controller, bank)
    }

    #[test]
    fn parameters_follow_the_input_control_ports() {
        let (mut c, bank) = controller();
        let ids: Vec<_> = c.params().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![ParamId(3), ParamId(7)]);
        assert_eq!(c.params()[0].name, "gain name");
        assert_eq!(c.params()[0].short_name, "gain");
        assert!((c.param_value(ParamId(7)) - 1.0).abs() < 1e-6);
        c.set_param_value(ParamId(3), 0.5).unwrap();
        assert_eq!(bank.values().get(0), Some(-33.0));
        assert_eq!(c.format_param(ParamId(3), 0.5), "-33.00");
        assert!(c.param_value(ParamId(99)).abs() < 1e-9);
    }

    /// Records what the controller shows; writes what the test queues.
    #[derive(Default)]
    struct FakeUi {
        shown: Rc<RefCell<Vec<(u32, f32)>>>,
        idles: Rc<RefCell<u32>>,
    }

    impl PluginEditor for FakeUi {
        fn size(&self) -> (u32, u32) {
            (320, 200)
        }
        fn can_resize(&self) -> bool {
            false
        }
        fn set_size(&mut self, _width: u32, _height: u32) -> (u32, u32) {
            (320, 200)
        }
        fn set_scale(&mut self, _scale: f64) {}
    }

    impl UiDriver for FakeUi {
        fn port_event(&mut self, index: u32, value: f32) {
            self.shown.borrow_mut().push((index, value));
        }
        fn idle(&mut self) -> bool {
            *self.idles.borrow_mut() += 1;
            true
        }
        fn take_resize(&mut self) -> Option<(u32, u32)> {
            (*self.idles.borrow() == 2).then_some((640, 400))
        }
    }

    struct FakeFactory {
        shown: Rc<RefCell<Vec<(u32, f32)>>>,
        idles: Rc<RefCell<u32>>,
        edits: Rc<RefCell<Option<UiEdits>>>,
    }

    impl UiFactory for FakeFactory {
        fn open(
            &mut self,
            _parent: ParentWindow,
            scale: f64,
            edits: UiEdits,
        ) -> Result<Box<dyn UiDriver>, PluginError> {
            assert!((scale - 1.5).abs() < 1e-9, "the scale reaches the UI");
            *self.edits.borrow_mut() = Some(edits);
            Ok(Box::new(FakeUi {
                shown: Rc::clone(&self.shown),
                idles: Rc::clone(&self.idles),
            }))
        }
    }

    #[test]
    fn the_ui_shows_values_and_its_edits_reach_the_host() {
        let (c, bank) = controller();
        let shown = Rc::new(RefCell::new(Vec::new()));
        let idles = Rc::new(RefCell::new(0));
        let edits = Rc::new(RefCell::new(None));
        let mut c = c.with_ui(Box::new(FakeFactory {
            shown: Rc::clone(&shown),
            idles: Rc::clone(&idles),
            edits: Rc::clone(&edits),
        }));
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&events);
        c.set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
        assert!(c.has_editor());
        assert!(c.next_idle_deadline().is_none());

        let editor = c
            .open_editor_scaled(ParentWindow::X11 { window: 0 }, 1.5)
            .unwrap();
        assert_eq!(editor.size(), (320, 200));
        // Opening shows every current value.
        assert_eq!(*shown.borrow(), vec![(3, 0.0), (7, 1.0)]);
        assert!(c.next_idle_deadline().is_some());

        // Unchanged values are not shown again; a host change is.
        shown.borrow_mut().clear();
        c.set_param_value(ParamId(7), 0.5).unwrap();
        c.idle();
        assert_eq!(*shown.borrow(), vec![(7, 0.5)]);

        // An edit from the UI sets the value, is reported (after the resize the UI asked for
        // on the previous idle), and is not echoed back. Grab and release around it become a
        // gesture in the same order; a touch on a port that is no parameter is dropped.
        shown.borrow_mut().clear();
        edits.borrow().as_ref().unwrap().borrow_mut().extend([
            UiEdit::Touch(3, true),
            UiEdit::Value(3, 100.0),
            UiEdit::Touch(3, false),
            UiEdit::Touch(99, true),
        ]);
        c.idle();
        assert_eq!(bank.values().get(0), Some(24.0));
        assert!(shown.borrow().is_empty());
        let events = events.borrow();
        assert_eq!(events.len(), 4);
        assert!(matches!(events[1], HostEvent::GestureBegin(ParamId(3))));
        assert!(matches!(
            events[2],
            HostEvent::ParamChanged(ParamId(3), v) if (v - 1.0).abs() < 1e-9
        ));
        assert!(matches!(events[3], HostEvent::GestureEnd(ParamId(3))));
        assert!(matches!(
            events[0],
            HostEvent::ResizeRequested {
                width: 640,
                height: 400
            }
        ));
        drop(events);

        // Closing the editor ends the driving.
        drop(editor);
        assert!(c.next_idle_deadline().is_none());
        c.idle();
        assert_eq!(*idles.borrow(), 3);
    }

    /// The window's owner answers the UI's resize by sizing the editor in the same call.
    #[test]
    fn a_resize_the_ui_asks_for_may_size_the_editor_at_once() {
        let (c, bank) = controller();
        let edits = Rc::new(RefCell::new(None));
        let mut c = c.with_ui(Box::new(FakeFactory {
            shown: Rc::default(),
            idles: Rc::default(),
            edits: Rc::clone(&edits),
        }));
        let editor: Rc<RefCell<Option<Box<dyn PluginEditor>>>> = Rc::default();
        let events = Rc::new(RefCell::new(Vec::new()));
        let (window, sink) = (Rc::clone(&editor), Rc::clone(&events));
        c.set_host_event_handler(Box::new(move |e| {
            if let HostEvent::ResizeRequested { width, height } = e {
                let mut window = window.borrow_mut();
                let editor = window.as_mut().expect("the editor is open");
                assert_eq!(editor.set_size(width, height), (320, 200));
            }
            sink.borrow_mut().push(e);
        }));
        *editor.borrow_mut() = Some(
            c.open_editor_scaled(ParentWindow::X11 { window: 0 }, 1.5)
                .unwrap(),
        );
        for _ in 0..3 {
            c.idle();
        }
        assert_eq!(events.borrow().len(), 1, "one resize");

        // A value that is no number is no edit.
        let before = bank.values().get(0);
        edits
            .borrow()
            .as_ref()
            .unwrap()
            .borrow_mut()
            .extend([UiEdit::Value(3, f32::NAN), UiEdit::Value(3, f32::INFINITY)]);
        c.idle();
        assert_eq!(bank.values().get(0), before);
        assert_eq!(events.borrow().len(), 1, "nothing was reported");
    }

    #[test]
    fn state_round_trips_through_the_backend_and_clamps() {
        let (mut c, bank) = controller();
        c.set_param_value(ParamId(7), 0.25).unwrap();
        let saved = c.save_state().unwrap();
        assert_eq!(saved.format, PluginFormatKind::Lv2);
        c.set_param_value(ParamId(7), 1.0).unwrap();
        c.load_state(&saved).unwrap();
        assert_eq!(bank.values().get(1), Some(0.25));
        let wild = PluginState {
            format: PluginFormatKind::Lv2,
            data: b"gain=500\nunknown=1\n".to_vec(),
        };
        c.load_state(&wild).unwrap();
        assert_eq!(bank.values().get(0), Some(24.0));
        let wrong = PluginState {
            format: PluginFormatKind::Vst3,
            data: Vec::new(),
        };
        assert!(c.load_state(&wrong).is_err());
    }
}
