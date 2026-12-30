//! PipeWire device and stream model from registry node properties. Platform independent: the
//! Linux layer reads the registry and metadata and this turns them into a
//! [`DeviceInfo`] and stream settings, so the rules are tested everywhere.

use crate::channel_map::channel_infos;
use crate::negotiate::{
    PW_DEFAULT_QUANTUM, PW_QUANTUM_LIMITS, STANDARD_RATES, node_latency, period_range,
    pipewire_quantum,
};
use crate::{AudioIoError, BackendKind, BufferSizes, DeviceId, DeviceInfo, StreamConfig};

/// Type name (new in the Rust engine; legacy had ALSA only).
pub const TYPE_NAME: &str = "PipeWire";

/// The registry properties of one node.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PwNode {
    /// `node.name`: stable across restarts (the numeric id is not), the saved id.
    pub name: String,
    /// `node.description`: the name shown and saved.
    pub description: String,
    /// `media.class`.
    pub media_class: String,
    /// `audio.channels`.
    pub channels: u16,
    /// `audio.position` entries (`FL`, `FR`, `AUX0`, ...).
    pub positions: Vec<String>,
    /// `audio.rate` (0: follows the graph).
    pub rate: u32,
}

impl PwNode {
    /// `(input, output)` for audio device nodes, `None` for everything else (streams, video).
    pub fn directions(&self) -> Option<(bool, bool)> {
        match self.media_class.as_str() {
            "Audio/Sink" => Some((false, true)),
            "Audio/Source" | "Audio/Source/Virtual" => Some((true, false)),
            "Audio/Duplex" => Some((true, true)),
            _ => None,
        }
    }
}

/// Readable channel name for an `audio.position` entry.
pub fn position_name(position: &str) -> String {
    let name = match position {
        "MONO" => "Mono",
        "FL" => "Front Left",
        "FR" => "Front Right",
        "FC" => "Front Center",
        "LFE" => "LFE",
        "SL" => "Side Left",
        "SR" => "Side Right",
        "RL" => "Rear Left",
        "RR" => "Rear Right",
        "RC" => "Rear Center",
        _ => {
            return match position
                .strip_prefix("AUX")
                .and_then(|n| n.parse::<u32>().ok())
            {
                Some(n) => format!("Aux {}", n + 1),
                None => position.to_owned(),
            };
        }
    };
    name.to_owned()
}

/// The `name` of the `default.audio.sink` / `default.audio.source` metadata value
/// (`{"name":"alsa_output.usb-..."}`).
pub fn default_node_name(metadata_value: &str) -> Option<String> {
    let rest = metadata_value.split_once("\"name\"")?.1;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// The node as the device manager lists it, or `None` for nodes that are not audio devices.
/// PipeWire converts rates and adapts the quantum, so every standard rate from 44.1 kHz up and
/// the graph's quantum range are offered.
pub fn device_info(node: &PwNode, default_sink: &str, default_source: &str) -> Option<DeviceInfo> {
    let (input, output) = node.directions()?;
    let names: Vec<String> = node.positions.iter().map(|p| position_name(p)).collect();
    let channels = usize::from(node.channels);
    let (min, max) = PW_QUANTUM_LIMITS;
    Some(DeviceInfo {
        id: DeviceId(node.name.clone()),
        name: if node.description.trim().is_empty() {
            node.name.clone()
        } else {
            node.description.clone()
        },
        backend: BackendKind::PipeWire,
        inputs: if input {
            channel_infos(channels, &names, true)
        } else {
            Vec::new()
        },
        outputs: if output {
            channel_infos(channels, &names, false)
        } else {
            Vec::new()
        },
        sample_rates: STANDARD_RATES
            .iter()
            .copied()
            .filter(|&r| r >= 44_100)
            .collect(),
        buffer_sizes: period_range(min, max, PW_DEFAULT_QUANTUM)
            .unwrap_or(BufferSizes::List(Vec::new())),
        default_sample_rate: if node.rate > 0 { node.rate } else { 48_000 },
        is_default_input: input && node.name == default_source,
        is_default_output: output && node.name == default_sink,
        supports_exclusive: false,
        has_control_panel: false,
    })
}

/// Properties of the filter node a stream creates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PwStreamProps {
    /// `node.latency`: `"<quantum>/<rate>"`.
    pub node_latency: String,
    /// `node.rate`: `"1/<rate>"`, asks the graph to run at the stream's rate.
    pub node_rate: String,
    /// Quantum requested (the graph may run a smaller one when another client asks).
    pub quantum: u32,
    /// Rate requested.
    pub sample_rate: u32,
}

/// What a stream asks the graph for. The values the graph actually runs at come back in
/// `param_changed` and are what [`crate::StreamInfo`] reports.
pub fn stream_props(config: &StreamConfig) -> Result<PwStreamProps, AudioIoError> {
    if config.input_channels.is_empty() && config.output_channels.is_empty() {
        return Err(AudioIoError::InvalidConfig("no channels".into()));
    }
    let sample_rate = if config.sample_rate > 0 {
        config.sample_rate
    } else {
        48_000
    };
    let quantum = pipewire_quantum(config.buffer_frames, PW_QUANTUM_LIMITS);
    Ok(PwStreamProps {
        node_latency: node_latency(quantum, sample_rate),
        node_rate: format!("1/{sample_rate}"),
        quantum,
        sample_rate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShareMode;

    fn sink() -> PwNode {
        PwNode {
            name: "alsa_output.usb-Vendor_Interface-00.pro-output-0".into(),
            description: "Studio Interface Pro".into(),
            media_class: "Audio/Sink".into(),
            channels: 4,
            positions: vec!["FL".into(), "FR".into(), "AUX2".into(), "XY".into()],
            rate: 0,
        }
    }

    #[test]
    fn only_audio_device_nodes_are_listed() {
        let info = device_info(
            &sink(),
            "alsa_output.usb-Vendor_Interface-00.pro-output-0",
            "",
        )
        .unwrap();
        assert_eq!(info.name, "Studio Interface Pro");
        assert_eq!(info.backend, BackendKind::PipeWire);
        assert!(info.inputs.is_empty());
        let names: Vec<&str> = info.outputs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Front Left", "Front Right", "Aux 3", "XY"]);
        assert!(info.is_default_output);
        assert!(!info.is_default_input);
        assert_eq!(info.default_sample_rate, 48_000);
        assert_eq!(info.sample_rates.first(), Some(&44_100));
        assert!(!info.sample_rates.contains(&32_000));

        let duplex = PwNode {
            media_class: "Audio/Duplex".into(),
            rate: 96_000,
            positions: Vec::new(),
            ..sink()
        };
        let info = device_info(&duplex, "", &duplex.name).unwrap();
        assert_eq!(info.inputs.len(), 4);
        assert_eq!(info.inputs[0].name, "In 1");
        assert!(info.is_default_input);
        assert_eq!(info.default_sample_rate, 96_000);

        let stream = PwNode {
            media_class: "Stream/Output/Audio".into(),
            ..sink()
        };
        assert!(device_info(&stream, "", "").is_none());
        let unnamed = PwNode {
            description: " ".into(),
            ..sink()
        };
        assert_eq!(device_info(&unnamed, "", "").unwrap().name, sink().name);
    }

    #[test]
    fn default_node_comes_from_the_metadata_json() {
        assert_eq!(
            default_node_name(r#"{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}"#),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo".into())
        );
        assert_eq!(default_node_name(r#"{ "name" : "x" }"#), Some("x".into()));
        assert_eq!(default_node_name("{}"), None);
        assert_eq!(default_node_name(r#"{"name": 3}"#), None);
    }

    #[test]
    fn stream_asks_for_the_quantum_and_rate() {
        let config = StreamConfig {
            input_device: None,
            output_device: None,
            sample_rate: 44_100,
            buffer_frames: 128,
            input_channels: Vec::new(),
            output_channels: vec![0, 1],
            share_mode: ShareMode::Shared,
        };
        let props = stream_props(&config).unwrap();
        assert_eq!(props.node_latency, "128/44100");
        assert_eq!(props.node_rate, "1/44100");
        let props = stream_props(&StreamConfig {
            sample_rate: 0,
            buffer_frames: 0,
            ..config.clone()
        })
        .unwrap();
        assert_eq!((props.quantum, props.sample_rate), (1_024, 48_000));
        assert!(
            stream_props(&StreamConfig {
                output_channels: Vec::new(),
                ..config
            })
            .is_err()
        );
    }
}
