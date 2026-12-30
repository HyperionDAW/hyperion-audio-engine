//! Writes `../src/wms/bindings.rs` from the Windows MIDI Services SDK metadata
//! (`Windows.Devices.Midi2.winmd` of the `Windows.Devices.Midi2` NuGet package, MIT).
//!
//! Only the types listed in `filter.txt` are generated (one runtime name per line, `#`
//! comments); the list is closed over every Midi2 type the listed ones reference, so the
//! projection needs nothing from the `windows` crate but Foundation, collections and
//! `Devices.Enumeration.DeviceInformation`. Generating the whole namespace would pull in
//! Data.Json, Storage and more.

fn main() {
    let winmd = std::env::args()
        .nth(1)
        .expect("usage: hyperion-midi-io-bindgen <Windows.Devices.Midi2.winmd>");
    let dir = env!("CARGO_MANIFEST_DIR");
    let list = std::fs::read_to_string(format!("{dir}/filter.txt")).expect("filter.txt");
    let filters: Vec<&str> = list
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .collect();
    let out = format!("{dir}/../src/wms/bindings.rs");
    let mut args: Vec<&str> = vec!["--in", "default", &winmd, "--out", &out, "--filter"];
    args.extend(filters.iter().copied());
    args.extend([
        "--no-deps",
        "--reference",
        "windows,skip-root,Windows",
        "--flat",
        "--no-comment",
    ]);
    windows_bindgen::bindgen(args).unwrap();
    let text = std::fs::read_to_string(&out).expect("generated bindings");
    let text = strip_method(&text, "CapabilityInquiry");
    std::fs::write(&out, fix_up(&text)).expect("write bindings");
}

const NL: char = '\n';

/// Removes every `pub fn <name>(` method (up to its closing `    }` line): used for methods
/// whose types are deliberately not generated (`MidiVirtualDevice::CapabilityInquiry` returns
/// the MIDI-CI responder, which would pull in the whole `CapabilityInquiry` namespace).
fn strip_method(text: &str, name: &str) -> String {
    let start_pat = format!("    pub fn {name}(");
    let end_pat = format!("{NL}    }}{NL}");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&start_pat) {
        let end = rest[start..].find(&end_pat).expect("method end") + start + end_pat.len();
        out.push_str(&rest[..start]);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Adapts the generator output to the `windows` 0.62 family:
/// * generic collections live in `windows_collections` (not `windows::Foundation::Collections`);
/// * statics of `[NoException]` methods are emitted returning the bare value from inside the
///   factory-cache closure, which must return a `Result` (activating the factory can fail, for
///   example when `Windows.Devices.Midi2.dll` is missing). They become
///   `-> windows_core::Result<T>` and check the HRESULT.
fn fix_up(text: &str) -> String {
    let text = text.replace("windows::Foundation::Collections::", "windows_collections::");
    let marker = "debug_assert!(hresult__.0 == 0);";
    let fn_start = format!("{NL}    pub fn ");
    let body_open = format!("{{{NL}");
    let closure = "(|this| unsafe {";

    let mut parts = Vec::new();
    let mut rest = text.as_str();
    while let Some(i) = rest[1..].find(&fn_start).map(|i| i + 2) {
        parts.push(&rest[..i]);
        rest = &rest[i..];
    }
    parts.push(rest);

    let mut out = String::with_capacity(text.len() + 4096);
    for part in parts {
        let is_static = part.trim_start().starts_with("pub fn ")
            && part.contains(marker)
            && part
                .split(closure)
                .next()
                .is_some_and(|head| part.contains(closure) && head.contains("Self::I"));
        if !is_static {
            out.push_str(part);
            continue;
        }
        let brace = part.find(&body_open).expect("function body");
        let sig = &part[..brace];
        let arrow = sig.find("->").expect("statics return a value");
        let ret_end = sig[arrow..].find("where").map_or(sig.len(), |w| arrow + w);
        let ret = sig[arrow + 2..ret_end].trim();
        let tail = sig[ret_end..].trim_start();
        out.push_str(&sig[..arrow]);
        out.push_str(&format!("-> windows_core::Result<{ret}>"));
        if tail.is_empty() {
            out.push(' ');
        } else {
            out.push(NL);
            out.push_str("    ");
            out.push_str(tail);
        }
        let body = &part[brace..];
        let at = body.find(marker).expect("marker");
        let after = &body[at + marker.len()..];
        let expr_start = after
            .find(|c: char| !c.is_whitespace())
            .expect("result expression");
        let expr_end = after[expr_start..].find(NL).expect("line end") + expr_start;
        out.push_str(&body[..at]);
        out.push_str("hresult__.ok()?;");
        out.push_str(&after[..expr_start]);
        out.push_str(&format!("Ok({})", &after[expr_start..expr_end]));
        out.push_str(&after[expr_end..]);
    }
    out
}
