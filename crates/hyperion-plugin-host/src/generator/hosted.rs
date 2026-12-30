//! A hosted plug-in as the worker's [`SoundInstrument`].

use hyperion_core::{
    AudioBuffer, AudioView, AudioViewMut, BusInfo, BusLayout, Event, EventBuffer, PrepareInfo,
    ProcessContext, ProcessMode, ProcessStatus, TransportInfo,
};

use super::render::SoundInstrument;
use crate::legacy::{CatalogueEntry, format_kind};
use crate::mpe::MpeRoute;
use crate::{
    ClapFormat, InstantiateConfig, PluginError, PluginFormat, PluginFormatKind, PluginInstance,
    PluginState, Vst3Format,
};

/// Room for the events a block may send back (unused by the worker).
const EVENTS_OUT: usize = 1024;

/// An instrument loaded in this process with every output bus enabled (the 1.x
/// multi-output rule), processed offline.
pub struct HostedInstrument {
    instance: PluginInstance,
    format: PluginFormatKind,
    layout: BusLayout,
    programs: Vec<String>,
    accepts_notes: bool,
    main: AudioBuffer,
    aux_in: Vec<AudioBuffer>,
    aux_out: Vec<AudioBuffer>,
    events_out: EventBuffer,
    main_outputs: usize,
    prepared: bool,
}

impl core::fmt::Debug for HostedInstrument {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HostedInstrument")
            .field("format", &self.format)
            .field("layout", &self.layout)
            .field("programs", &self.programs.len())
            .finish_non_exhaustive()
    }
}

impl HostedInstrument {
    /// Loads the plug-in a catalogue entry names (VST3 or CLAP), resolved with the legacy rules
    /// (`descriptor_for_legacy`).
    ///
    /// # Errors
    /// Unknown format, plug-in not found, or instantiation failed.
    pub fn open(
        plugin: &CatalogueEntry,
        sample_rate: f64,
        max_block: u32,
    ) -> Result<Self, PluginError> {
        let mut config = InstantiateConfig::new(sample_rate, max_block);
        config.all_output_buses = true;
        let instance = match format_kind(&plugin.format) {
            Some(PluginFormatKind::Vst3) => {
                let format = Vst3Format::new();
                let descriptor = format.descriptor_for_legacy(plugin)?;
                format.instantiate(&descriptor, &config)?
            }
            Some(PluginFormatKind::Clap) => {
                let format = ClapFormat::new();
                let descriptor = format.descriptor_for_legacy(plugin)?;
                format.instantiate(&descriptor, &config)?
            }
            _ => return Err(PluginError::Unsupported),
        };
        Ok(Self::new(instance))
    }

    /// Wraps an instance (its layout is the negotiated one).
    pub fn new(instance: PluginInstance) -> Self {
        let descriptor = instance.controller.descriptor();
        let format = descriptor.format;
        let layout = descriptor.layout.clone();
        let programs = instance.controller.programs();
        let accepts_notes = instance.controller.mpe_profile().route != MpeRoute::NoMidi;
        let main_outputs = layout.main_output().map_or(0, BusInfo::channels);
        Self {
            main: AudioBuffer::new(layout.main_channels(), 0),
            aux_in: Vec::new(),
            aux_out: Vec::new(),
            events_out: EventBuffer::with_capacity(EVENTS_OUT),
            instance,
            format,
            layout,
            programs,
            accepts_notes,
            main_outputs,
            prepared: false,
        }
    }

    /// The hosted instance.
    pub fn instance_mut(&mut self) -> &mut PluginInstance {
        &mut self.instance
    }

    fn error(error: &PluginError) -> String {
        error.to_string()
    }
}

impl SoundInstrument for HostedInstrument {
    fn program_count(&self) -> usize {
        self.programs.len()
    }

    fn program_name(&self, index: usize) -> String {
        self.programs.get(index).cloned().unwrap_or_default()
    }

    fn select_program(&mut self, index: usize) -> Result<(), String> {
        self.instance
            .controller
            .set_program(index)
            .map(|_| ())
            .map_err(|e| Self::error(&e))
    }

    fn load_state(&mut self, state: &[u8]) -> Result<(), String> {
        let state = PluginState {
            format: self.format,
            data: state.to_vec(),
        };
        self.instance
            .controller
            .load_state(&state)
            .map_err(|e| Self::error(&e))
    }

    fn save_state(&mut self) -> Result<Vec<u8>, String> {
        self.instance
            .controller
            .save_state()
            .map(|s| s.data)
            .map_err(|e| Self::error(&e))
    }

    fn accepts_notes(&self) -> bool {
        self.accepts_notes
    }

    fn input_channels(&self) -> usize {
        self.layout.inputs.iter().map(BusInfo::channels).sum()
    }

    fn output_channels(&self) -> usize {
        self.layout.outputs.iter().map(BusInfo::channels).sum()
    }

    fn main_channels(&self) -> usize {
        self.main_outputs
    }

    fn latency_frames(&self) -> usize {
        self.instance.controller.latency_frames() as usize
    }

    fn prepare(&mut self, sample_rate: f64, max_block: u32) -> Result<(), String> {
        if self.prepared {
            self.release();
        }
        let frames = max_block as usize;
        self.main = AudioBuffer::new(self.layout.main_channels(), frames);
        self.aux_in = self
            .layout
            .aux_inputs()
            .iter()
            .map(|b| AudioBuffer::new(b.channels(), frames))
            .collect();
        self.aux_out = self
            .layout
            .aux_outputs()
            .iter()
            .map(|b| AudioBuffer::new(b.channels(), frames))
            .collect();
        self.instance
            .processor
            .prepare(&PrepareInfo {
                sample_rate,
                max_block_frames: max_block,
                mode: ProcessMode::Offline,
                layout: self.layout.clone(),
            })
            .map_err(|e| e.to_string())?;
        self.prepared = true;
        Ok(())
    }

    fn process(
        &mut self,
        frames: u32,
        events: &[Event],
        transport: &TransportInfo,
    ) -> Result<(), String> {
        if !self.prepared {
            return Err("not prepared".to_owned());
        }
        let count = frames as usize;
        for buffer in core::iter::once(&mut self.main)
            .chain(&mut self.aux_in)
            .chain(&mut self.aux_out)
        {
            buffer.set_frames(count);
            for c in 0..buffer.num_channels() {
                buffer.channel_mut(c).fill(0.0);
            }
        }
        self.events_out.clear();
        let aux_in: Vec<AudioView<'_>> = self.aux_in.iter().map(AudioBuffer::view).collect();
        let mut aux_out: Vec<AudioViewMut<'_>> =
            self.aux_out.iter_mut().map(AudioBuffer::view_mut).collect();
        let mut ctx = ProcessContext {
            frames,
            main: self.main.view_mut(),
            aux_inputs: &aux_in,
            aux_outputs: &mut aux_out,
            events_in: events,
            events_out: &mut self.events_out,
            sysex_in: &[],
            transport,
        };
        let status = self.instance.processor.process(&mut ctx);
        // Main-thread callbacks the plug-in asked for during the block.
        self.instance.controller.idle();
        if status == ProcessStatus::Error {
            Err("plugin-exception".to_owned())
        } else {
            Ok(())
        }
    }

    fn output(&self, channel: usize) -> &[f32] {
        if channel < self.main_outputs {
            return self.main.channel(channel);
        }
        let mut index = channel - self.main_outputs;
        for buffer in &self.aux_out {
            if index < buffer.num_channels() {
                return buffer.channel(index);
            }
            index -= buffer.num_channels();
        }
        &[]
    }

    fn release(&mut self) {
        if self.prepared {
            self.instance.processor.release();
            self.prepared = false;
        }
    }

    fn idle(&mut self) {
        self.instance.controller.idle();
    }
}

impl Drop for HostedInstrument {
    fn drop(&mut self) {
        SoundInstrument::release(self);
    }
}
