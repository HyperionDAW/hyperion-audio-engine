//! Lists the MIDI ports of every hardware backend of this platform (on Windows: WinMM and
//! Windows MIDI Services). Opens no port, sends nothing.
//!
//! `cargo run -p hyperion-midi-io --example list_ports`
//!
//! Set `HYPERION_WMS_SDK` to the Windows MIDI Services SDK runtime directory when Windows has
//! no copy of its own.

#![allow(clippy::print_stdout, reason = "command line example")]

use std::sync::Arc;

use hyperion_midi_io::{
    MidiBackend, MidiBackendMode, MidiPortInfo, SystemClock, open_platform_backend,
};

fn print(backend: &dyn MidiBackend) {
    println!("backend: {:?}", backend.kind());
    match backend.ports() {
        Ok(ports) => {
            for MidiPortInfo {
                id,
                name,
                direction,
                manufacturer,
                supports_midi2,
                is_virtual,
                ..
            } in ports
            {
                println!(
                    "{direction:?}\t{name}\t{}\tmidi2={supports_midi2}\tvirtual={is_virtual}\t{}",
                    manufacturer.unwrap_or_default(),
                    id.0
                );
            }
        }
        Err(e) => println!("error: {e}"),
    }
}

fn main() {
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("HYPERION_WMS_SDK")
        && let Err(e) = hyperion_midi_io::wms::add_sdk_directory(std::path::Path::new(&dir))
    {
        println!("HYPERION_WMS_SDK: {e}");
    }
    for mode in [MidiBackendMode::WinMm, MidiBackendMode::WindowsMidiServices] {
        match open_platform_backend(mode, Arc::new(SystemClock)) {
            Some(chosen) => {
                if let Some(why) = &chosen.fallback {
                    println!("{mode:?} unavailable ({why}), fell back");
                } else {
                    print(chosen.backend.as_ref());
                }
            }
            None => {
                println!("no MIDI backend for this platform yet");
                return;
            }
        }
    }
}
