//! Which buffer each LV2 port is connected to, and the control port values.
//!
//! [`PortPlan`] sorts a plug-in's ports once: main and side-chain audio per direction (in port
//! order, which is the channel order), input controls (the host parameters, in port order),
//! output controls, the MIDI event ports, and the rest (CV and non-MIDI atom ports), which get
//! silent buffers. [`ControlBank`] holds the control values: any thread sets a parameter
//! through an atomic, and the audio thread copies the values into the buffers the plug-in reads
//! right before `run` ([`ControlBank::before_run`]) and its output controls back after it
//! ([`ControlBank::after_run`]). Neither copy allocates or locks.

use core::sync::atomic::Ordering;
use std::sync::Arc;

use hyperion_rt::AtomicF32;

use super::{Lv2Port, Lv2PortKind};

/// One control port.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlPort {
    /// Port index.
    pub index: u32,
    /// `lv2:symbol` (the state and automation key).
    pub symbol: String,
    /// Display name.
    pub name: String,
    /// Lowest value.
    pub min: f32,
    /// Highest value.
    pub max: f32,
    /// Default value.
    pub default: f32,
}

impl ControlPort {
    fn from_port(port: &Lv2Port) -> Self {
        let (min, max, default) = port.range.unwrap_or((0.0, 1.0, 0.0));
        let (min, max) = if min <= max { (min, max) } else { (max, min) };
        Self {
            index: port.index,
            symbol: port.symbol.clone(),
            name: port.name.clone(),
            min,
            max,
            default: default.clamp(min, max),
        }
    }

    /// `value` (plain units) as 0..1 of the range.
    #[must_use]
    pub fn normalise(&self, value: f32) -> f32 {
        if self.max > self.min {
            ((value - self.min) / (self.max - self.min)).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// 0..1 of the range as plain units.
    #[must_use]
    pub fn denormalise(&self, normalised: f32) -> f32 {
        self.min + normalised.clamp(0.0, 1.0) * (self.max - self.min)
    }
}

/// The port connection plan of one plug-in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PortPlan {
    /// Main audio inputs, channel order.
    pub audio_in: Vec<u32>,
    /// Side-chain audio inputs, channel order.
    pub side_chain_in: Vec<u32>,
    /// Main audio outputs, channel order.
    pub audio_out: Vec<u32>,
    /// Side-chain (auxiliary) audio outputs.
    pub side_chain_out: Vec<u32>,
    /// Input controls: the host parameters, parameter index = position here.
    pub parameters: Vec<ControlPort>,
    /// Output controls (meters, latency reports).
    pub outputs: Vec<ControlPort>,
    /// First atom input that carries MIDI.
    pub midi_in: Option<u32>,
    /// First atom output that carries MIDI.
    pub midi_out: Option<u32>,
    /// Ports the host does not feed: CV ports and the other atom ports. Each gets its own
    /// silent buffer (an empty sequence for atom ports).
    pub unused: Vec<(u32, Lv2PortKind, bool)>,
    /// Number of ports (highest index + 1).
    pub port_count: u32,
}

impl PortPlan {
    /// The plan for `ports`.
    #[must_use]
    pub fn new(ports: &[Lv2Port]) -> Self {
        let mut plan = Self::default();
        for port in ports {
            plan.port_count = plan.port_count.max(port.index + 1);
            match (port.kind, port.input) {
                (Lv2PortKind::Audio, true) if port.side_chain => {
                    plan.side_chain_in.push(port.index);
                }
                (Lv2PortKind::Audio, true) => plan.audio_in.push(port.index),
                (Lv2PortKind::Audio, false) if port.side_chain => {
                    plan.side_chain_out.push(port.index);
                }
                (Lv2PortKind::Audio, false) => plan.audio_out.push(port.index),
                (Lv2PortKind::Control, true) => plan.parameters.push(ControlPort::from_port(port)),
                (Lv2PortKind::Control, false) => plan.outputs.push(ControlPort::from_port(port)),
                (Lv2PortKind::Atom, true) if port.midi && plan.midi_in.is_none() => {
                    plan.midi_in = Some(port.index);
                }
                (Lv2PortKind::Atom, false) if port.midi && plan.midi_out.is_none() => {
                    plan.midi_out = Some(port.index);
                }
                (kind, input) => plan.unused.push((port.index, kind, input)),
            }
        }
        plan
    }

    /// The parameter index of the input control with `symbol`.
    #[must_use]
    pub fn parameter_by_symbol(&self, symbol: &str) -> Option<usize> {
        self.parameters.iter().position(|p| p.symbol == symbol)
    }
}

/// The control values of one instance that any thread reads and sets; shared between the
/// controller and the processor.
#[derive(Debug)]
pub struct ControlValues {
    /// Parameter values, plain units, parameter order.
    parameters: Box<[AtomicF32]>,
    /// Output control values published after each run, output order.
    outputs: Box<[AtomicF32]>,
}

impl ControlValues {
    /// Sets parameter `index` (plain units). Any thread.
    pub fn set(&self, index: usize, value: f32) {
        if let Some(p) = self.parameters.get(index) {
            p.store(value, Ordering::Relaxed);
        }
    }

    /// Parameter `index` (plain units).
    #[must_use]
    pub fn get(&self, index: usize) -> Option<f32> {
        self.parameters
            .get(index)
            .map(|p| p.load(Ordering::Relaxed))
    }

    /// Output control `index` as of the last run.
    #[must_use]
    pub fn output(&self, index: usize) -> Option<f32> {
        self.outputs.get(index).map(|p| p.load(Ordering::Relaxed))
    }
}

/// The control port buffers of one instance, owned by its processor, over shared
/// [`ControlValues`].
#[derive(Debug)]
pub struct ControlBank {
    values: Arc<ControlValues>,
    /// The buffers connected to the ports: parameters first, then outputs. Owned through a raw
    /// pointer (freed in `Drop`): the plug-in keeps pointers into it across calls, so the host
    /// never takes a unique reference to it after handing them out.
    buffers: *mut [f32],
    /// Port index of each buffer.
    ports: Box<[u32]>,
}

impl ControlBank {
    /// Values at the defaults of `plan`.
    #[must_use]
    pub fn new(plan: &PortPlan) -> Self {
        let parameters: Box<[AtomicF32]> = plan
            .parameters
            .iter()
            .map(|p| AtomicF32::new(p.default))
            .collect();
        let outputs: Box<[AtomicF32]> = plan
            .outputs
            .iter()
            .map(|p| AtomicF32::new(p.default))
            .collect();
        let buffers: Box<[f32]> = plan
            .parameters
            .iter()
            .chain(&plan.outputs)
            .map(|p| p.default)
            .collect();
        let ports = plan
            .parameters
            .iter()
            .chain(&plan.outputs)
            .map(|p| p.index)
            .collect();
        Self {
            values: Arc::new(ControlValues {
                parameters,
                outputs,
            }),
            buffers: Box::into_raw(buffers),
            ports,
        }
    }

    /// The shared values.
    #[must_use]
    pub fn values(&self) -> &Arc<ControlValues> {
        &self.values
    }

    /// `(port index, buffer)` for every control port, for `connect_port`. The buffers keep
    /// their addresses while the bank lives.
    pub fn connections(&mut self) -> impl Iterator<Item = (u32, *mut f32)> + '_ {
        let base = self.buffers.cast::<f32>();
        // SAFETY: `i` is below the buffer length (one buffer per port entry).
        self.ports
            .iter()
            .enumerate()
            .map(move |(i, &port)| (port, unsafe { base.add(i) }))
    }

    /// Audio thread, right before `run`: the parameter values into the port buffers.
    pub fn before_run(&mut self) {
        let base = self.buffers.cast::<f32>();
        for (i, value) in self.values.parameters.iter().enumerate() {
            // SAFETY: one buffer per parameter comes first in the allocation; `&mut self`
            // means the plug-in is not running, so nothing else accesses it now.
            unsafe { base.add(i).write(value.load(Ordering::Relaxed)) };
        }
    }

    /// Audio thread, right after `run`: the output port buffers into the published values.
    pub fn after_run(&mut self) {
        let base = self.buffers.cast::<f32>();
        let first = self.values.parameters.len();
        for (i, value) in self.values.outputs.iter().enumerate() {
            // SAFETY: the output buffers follow the parameter buffers; `run` has returned.
            value.store(unsafe { base.add(first + i).read() }, Ordering::Relaxed);
        }
    }
}

impl Drop for ControlBank {
    fn drop(&mut self) {
        // SAFETY: `buffers` came from `Box::into_raw` in `new` and is freed only here.
        drop(unsafe { Box::from_raw(self.buffers) });
    }
}

// SAFETY: the buffer allocation is owned by the bank and moves with it; the plug-in reaches
// it only during calls the bank's owner makes.
unsafe impl Send for ControlBank {}
// SAFETY: shared access only reads the `Arc` of atomics; the buffers need `&mut self`.
unsafe impl Sync for ControlBank {}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(index: u32, kind: Lv2PortKind, input: bool) -> Lv2Port {
        Lv2Port {
            index,
            symbol: format!("p{index}"),
            name: format!("Port {index}"),
            kind,
            input,
            side_chain: false,
            midi: false,
            range: None,
        }
    }

    fn plugin_ports() -> Vec<Lv2Port> {
        let mut side = port(2, Lv2PortKind::Audio, true);
        side.side_chain = true;
        let mut gain = port(5, Lv2PortKind::Control, true);
        gain.range = Some((-60.0, 12.0, 0.0));
        let mut reversed = port(6, Lv2PortKind::Control, true);
        reversed.range = Some((10.0, 1.0, 20.0));
        let mut midi = port(7, Lv2PortKind::Atom, true);
        midi.midi = true;
        vec![
            port(0, Lv2PortKind::Audio, true),
            port(1, Lv2PortKind::Audio, true),
            side,
            port(3, Lv2PortKind::Audio, false),
            port(4, Lv2PortKind::Audio, false),
            gain,
            reversed,
            midi,
            port(8, Lv2PortKind::Atom, true),
            port(9, Lv2PortKind::Control, false),
            port(10, Lv2PortKind::Cv, true),
        ]
    }

    #[test]
    fn ports_sort_into_buses_parameters_and_events() {
        let plan = PortPlan::new(&plugin_ports());
        assert_eq!(plan.audio_in, vec![0, 1]);
        assert_eq!(plan.side_chain_in, vec![2]);
        assert_eq!(plan.audio_out, vec![3, 4]);
        assert_eq!(plan.midi_in, Some(7));
        assert_eq!(plan.midi_out, None);
        assert_eq!(
            plan.unused,
            vec![(8, Lv2PortKind::Atom, true), (10, Lv2PortKind::Cv, true)]
        );
        assert_eq!(plan.port_count, 11);
        assert_eq!(plan.parameter_by_symbol("p6"), Some(1));
        let gain = &plan.parameters[0];
        assert_eq!((gain.min, gain.max, gain.default), (-60.0, 12.0, 0.0));
        assert!((gain.normalise(-24.0) - 0.5).abs() < 1e-6);
        assert!((gain.denormalise(0.5) + 24.0).abs() < 1e-6);
        // A reversed range is put right, the default clamped into it.
        let reversed = &plan.parameters[1];
        assert_eq!(
            (reversed.min, reversed.max, reversed.default),
            (1.0, 10.0, 10.0)
        );
        assert_eq!(plan.outputs.len(), 1);
    }

    #[test]
    fn controls_reach_the_port_buffers_only_around_run() {
        let plan = PortPlan::new(&plugin_ports());
        let mut bank = ControlBank::new(&plan);
        let connections: Vec<(u32, *mut f32)> = bank.connections().collect();
        assert_eq!(
            connections.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![5, 6, 9]
        );
        bank.values().set(0, -6.0);
        assert_eq!(bank.values().get(0), Some(-6.0));
        // SAFETY: the pointers come from `bank`, which is alive and not borrowed elsewhere;
        // reads and writes stand in for the plug-in during `run`.
        unsafe {
            assert_eq!((*connections[0].1).to_bits(), 0.0f32.to_bits());
            bank.before_run();
            assert_eq!((*connections[0].1).to_bits(), (-6.0f32).to_bits());
            let output = connections[2].1;
            *output = 0.75;
        }
        assert_eq!(bank.values().output(0), Some(0.0));
        bank.after_run();
        assert_eq!(bank.values().output(0), Some(0.75));
        bank.values().set(9, 1.0);
        assert_eq!(bank.values().get(9), None);
    }
}
