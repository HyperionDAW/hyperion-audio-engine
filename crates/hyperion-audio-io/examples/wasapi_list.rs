//! Lists WASAPI endpoints in every mode: channels, rates, period sizes, defaults. Reads formats
//! and periods only; no stream is opened and nothing is played.
//!
//! ```text
//! cargo run -p hyperion-audio-io --example wasapi_list
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

#[cfg(windows)]
fn main() {
    use hyperion_audio_io::{AudioBackend, BufferSizes, WasapiBackend, WasapiMode};

    for mode in WasapiMode::ALL {
        println!("== {} ==", mode.type_name());
        let backend = match WasapiBackend::new(mode) {
            Ok(backend) => backend,
            Err(err) => {
                eprintln!("  backend error: {err}");
                continue;
            }
        };
        let devices = match backend.devices() {
            Ok(devices) => devices,
            Err(err) => {
                eprintln!("  enumeration error: {err}");
                continue;
            }
        };
        for d in devices {
            let direction = if d.inputs.is_empty() { "out" } else { "in " };
            let channels = d.inputs.len().max(d.outputs.len());
            let default = if d.is_default_input || d.is_default_output {
                " [default]"
            } else {
                ""
            };
            let sizes = match &d.buffer_sizes {
                BufferSizes::List(list) => format!("{list:?}"),
                BufferSizes::Range { min, max, .. } => format!("{min}..={max}"),
            };
            println!(
                "  {direction} {}{default}\n      id {}\n      {channels} ch, default {} Hz, rates {:?}\n      periods {sizes}",
                d.name, d.id.0, d.default_sample_rate, d.sample_rates
            );
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("wasapi_list: Windows only");
}
