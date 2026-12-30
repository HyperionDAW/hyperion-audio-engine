//! Audio Unit discovery (macOS). Hyperion 1.x never hosted Audio Units, so nothing here has
//! to stay readable for an older catalogue; the scheme is our own:
//!
//! * a component is named by Apple's three four-character codes (type, subtype, manufacturer,
//!   `AudioComponentDescription`). Our identifier writes them as
//!   `au:<type>.<subtype>.<manufacturer>`, each code as four characters, a byte that is not a
//!   plain visible ASCII character (or is `.`, `%` or `:`) written `%XX` in hex
//!   ([`AuComponent::identifier`], [`AuComponent::parse_identifier`]);
//! * the host category comes from the component type code ([`AuComponent::category`]);
//! * the display name and version follow Apple's `AudioComponentCopyName` (`Manufacturer: Name`)
//!   and `AudioComponentGetVersion` (`0xMMMMmmbb`) documentation ([`split_name`],
//!   [`version_text`]).
//!
//! These parts are platform independent and tested everywhere. Listing the installed components
//! ([`AuFormat::installed`], [`AuFormat::scan`]) calls `AudioToolbox` and exists on macOS only;
//! its tests run Apple's own units. Instances ([`AuFormat::instantiate`]) are the host logic of
//! [`instance`] (tested everywhere with a fake unit) over the `AudioToolbox` unit of `toolbox`
//! (macOS; elsewhere [`PluginError::Unsupported`]).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub mod instance;
pub mod pull;
#[cfg(target_os = "macos")]
mod toolbox;
#[cfg(target_os = "macos")]
pub mod view;
mod watch;

use crate::{
    InstantiateConfig, PluginCategory, PluginDescriptor, PluginError, PluginFormat,
    PluginFormatKind, PluginInstance,
};

/// Start of every Audio Unit identifier.
pub const ID_SCHEME: &str = "au:";

/// A four-character code as the big-endian number the system uses.
pub const fn four_cc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

/// Apple type code of an audio effect.
pub const TYPE_EFFECT: u32 = four_cc(b"aufx");
/// Apple type code of an effect that also takes MIDI.
pub const TYPE_MUSIC_EFFECT: u32 = four_cc(b"aumf");
/// Apple type code of an instrument.
pub const TYPE_MUSIC_DEVICE: u32 = four_cc(b"aumu");
/// Apple type code of a MIDI-only processor.
pub const TYPE_MIDI_PROCESSOR: u32 = four_cc(b"aumi");

/// The component types we list, grouped by the mixer slot they go into: insert effects first
/// (the most common case), then instruments, then MIDI processors. Generators, panners, mixers
/// and output units are left out: no Hyperion slot fits their channel shape.
pub const HOSTED_TYPES: [u32; 4] = [
    TYPE_EFFECT,
    TYPE_MUSIC_EFFECT,
    TYPE_MUSIC_DEVICE,
    TYPE_MIDI_PROCESSOR,
];

/// A byte that stands for itself in an identifier.
fn plain(byte: u8) -> bool {
    byte.is_ascii_graphic() && !matches!(byte, b'.' | b'%' | b':')
}

/// Appends the identifier form of one code to `out`.
fn push_code(out: &mut String, code: u32) {
    for byte in code.to_be_bytes() {
        if plain(byte) {
            out.push(char::from(byte));
        } else {
            // Writing to a String cannot fail.
            let _ = write!(out, "%{byte:02X}");
        }
    }
}

/// Reads one identifier code: exactly four bytes after unescaping.
fn read_code(text: &str) -> Option<u32> {
    let mut bytes = [0_u8; 4];
    let mut filled = 0;
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let byte = if first == b'%' {
            let hex = tail.get(..2)?;
            let value = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
            rest = &tail[2..];
            value
        } else if plain(first) {
            rest = tail;
            first
        } else {
            return None;
        };
        *bytes.get_mut(filled)? = byte;
        filled += 1;
    }
    (filled == 4).then(|| u32::from_be_bytes(bytes))
}

/// A code as readable text: its visible ASCII characters, trimmed; empty when there are none.
fn readable(code: u32) -> String {
    let text: String = code
        .to_be_bytes()
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() {
                char::from(b)
            } else {
                ' '
            }
        })
        .collect();
    text.trim().to_owned()
}

/// The three codes that name an Audio Unit component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AuComponent {
    /// Component type ([`TYPE_EFFECT`], ...).
    pub kind: u32,
    /// Component subtype (the plug-in).
    pub subtype: u32,
    /// Manufacturer.
    pub manufacturer: u32,
}

impl AuComponent {
    /// `au:<type>.<subtype>.<manufacturer>`, see the module notes for the escaping.
    pub fn identifier(self) -> String {
        let mut out = String::from(ID_SCHEME);
        for (i, code) in [self.kind, self.subtype, self.manufacturer]
            .into_iter()
            .enumerate()
        {
            if i > 0 {
                out.push('.');
            }
            push_code(&mut out, code);
        }
        out
    }

    /// Reads an identifier written by [`AuComponent::identifier`]. `None` for anything else (a
    /// file path, another format's id, a malformed code).
    pub fn parse_identifier(identifier: &str) -> Option<Self> {
        let body = identifier.strip_prefix(ID_SCHEME)?;
        let mut parts = body.split('.');
        let kind = read_code(parts.next()?)?;
        let subtype = read_code(parts.next()?)?;
        let manufacturer = read_code(parts.next()?)?;
        parts.next().is_none().then_some(Self {
            kind,
            subtype,
            manufacturer,
        })
    }

    /// The host category of the component type.
    pub fn category(self) -> PluginCategory {
        match self.kind {
            TYPE_MUSIC_DEVICE => PluginCategory::Instrument,
            TYPE_EFFECT | TYPE_MUSIC_EFFECT => PluginCategory::Effect,
            TYPE_MIDI_PROCESSOR => PluginCategory::NoteEffect,
            _ => PluginCategory::Other,
        }
    }
}

/// Splits a registered name into `(vendor, name)`. Apple documents the name as
/// `Manufacturer: Name`; the split is at the first colon and both parts are trimmed. Without a
/// colon the vendor is empty. An empty name is returned empty: [`descriptor`] fills it in.
pub fn split_name(component_name: &str) -> (String, String) {
    match component_name.split_once(':') {
        Some((vendor, name)) => (vendor.trim().to_owned(), name.trim().to_owned()),
        None => (String::new(), component_name.trim().to_owned()),
    }
}

/// Version text of a component version number. Apple packs it as a 16-bit major, an 8-bit minor
/// and an 8-bit bug-fix number (`0xMMMMmmbb`).
pub fn version_text(version: u32) -> String {
    let [major_hi, major_lo, minor, fix] = version.to_be_bytes();
    let major = u16::from_be_bytes([major_hi, major_lo]);
    format!("{major}.{minor}.{fix}")
}

/// What the system says about one installed component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuComponentInfo {
    /// The component codes.
    pub component: AuComponent,
    /// The registered name, usually `Manufacturer: Name`.
    pub component_name: String,
    /// The version number, when the system reports one.
    pub version: Option<u32>,
}

/// The scan-cache descriptor of one component. The bus layout is the format default until an
/// instance reports its own; whether there is an editor is unknown before instantiation.
/// Missing name parts fall back to the codes: the subtype for the name, the manufacturer for
/// the vendor.
pub fn descriptor(info: &AuComponentInfo) -> PluginDescriptor {
    let component = info.component;
    let (vendor, name) = split_name(&info.component_name);
    let identifier = component.identifier();
    let category = component.category();
    PluginDescriptor {
        format: PluginFormatKind::Au,
        id: identifier.clone(),
        name: if name.is_empty() {
            readable(component.subtype)
        } else {
            name
        },
        vendor: if vendor.is_empty() {
            readable(component.manufacturer)
        } else {
            vendor
        },
        version: info.version.map(version_text).unwrap_or_default(),
        category,
        sub_categories: Vec::new(),
        path: PathBuf::from(identifier),
        layout: instance::default_layout(category),
        has_editor: false,
        sdk_version: String::new(),
    }
}

/// The Audio Unit format: discovery and instances (macOS).
#[derive(Debug, Default, Clone, Copy)]
pub struct AuFormat;

impl AuFormat {
    /// The Audio Unit format.
    pub fn new() -> Self {
        Self
    }

    /// Every installed component of the [`HOSTED_TYPES`]. Empty on other platforms. Asking the
    /// system for the list does not load plug-in code.
    pub fn installed(&self) -> Vec<AuComponentInfo> {
        sys::installed()
    }
}

impl PluginFormat for AuFormat {
    fn kind(&self) -> PluginFormatKind {
        PluginFormatKind::Au
    }

    /// Audio Units are registered components: there are no folders to search
    /// ([`AuFormat::installed`] lists them).
    fn default_search_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn is_plugin_path(&self, path: &Path) -> bool {
        cfg!(target_os = "macos")
            && path
                .to_str()
                .is_some_and(|p| AuComponent::parse_identifier(p).is_some())
    }

    /// `path` is an identifier; the result is the registered component it names.
    fn scan(&self, path: &Path) -> Result<Vec<PluginDescriptor>, PluginError> {
        let component = path
            .to_str()
            .and_then(AuComponent::parse_identifier)
            .ok_or(PluginError::Unsupported)?;
        sys::find(component).map(|info| vec![descriptor(&info)])
    }

    /// A new instance of the component the descriptor names (its id is the identifier). The
    /// unit is set up by the processor's `prepare`; the descriptor's layout stays the default
    /// stereo one.
    fn instantiate(
        &self,
        descriptor: &PluginDescriptor,
        _config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError> {
        let component = AuComponent::parse_identifier(&descriptor.id)
            .ok_or_else(|| PluginError::NotFound(descriptor.id.clone()))?;
        open(component, descriptor)
    }
}

#[cfg(target_os = "macos")]
fn open(
    component: AuComponent,
    descriptor: &PluginDescriptor,
) -> Result<PluginInstance, PluginError> {
    // Every call into the unit's code runs under the crash shield, its creation too.
    crate::shield::install();
    let unit =
        crate::shield::call(|| toolbox::ToolboxUnit::open(component)).map_err(|fault| {
            PluginError::Crashed(format!("{}: {fault} while loading", descriptor.name))
        })??;
    let (processor, controller) =
        instance::instance(instance::Shielded::new(unit), descriptor.clone());
    Ok(PluginInstance {
        processor: Box::new(processor),
        controller: Box::new(controller),
    })
}

#[cfg(not(target_os = "macos"))]
fn open(
    _component: AuComponent,
    _descriptor: &PluginDescriptor,
) -> Result<PluginInstance, PluginError> {
    Err(PluginError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
mod sys {
    use super::{AuComponent, AuComponentInfo};
    use crate::PluginError;

    pub(super) fn installed() -> Vec<AuComponentInfo> {
        Vec::new()
    }

    pub(super) fn find(_component: AuComponent) -> Result<AuComponentInfo, PluginError> {
        Err(PluginError::Unsupported)
    }
}

/// `AudioToolbox` component registry.
#[cfg(target_os = "macos")]
mod sys {
    use core::ffi::{c_char, c_void};

    use super::{AuComponent, AuComponentInfo, HOSTED_TYPES};
    use crate::PluginError;

    /// `AudioComponentDescription`.
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Description {
        kind: u32,
        subtype: u32,
        manufacturer: u32,
        flags: u32,
        flags_mask: u32,
    }

    pub(super) type Component = *mut c_void;
    type CfString = *const c_void;

    /// `kCFStringEncodingUTF8`.
    const UTF8: u32 = 0x0800_0100;
    /// `noErr`.
    const NO_ERR: i32 = 0;

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioComponentFindNext(after: Component, description: *const Description) -> Component;
        fn AudioComponentCopyName(component: Component, name: *mut CfString) -> i32;
        fn AudioComponentGetDescription(component: Component, out: *mut Description) -> i32;
        fn AudioComponentGetVersion(component: Component, out: *mut u32) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringGetLength(string: CfString) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            string: CfString,
            buffer: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(object: *const c_void);
    }

    /// The text of a `CFString` we own; releases it.
    fn take_string(string: CfString) -> String {
        if string.is_null() {
            return String::new();
        }
        // SAFETY: `string` is a valid CFString owned by the caller (a "Copy" result).
        let size = unsafe { CFStringGetMaximumSizeForEncoding(CFStringGetLength(string), UTF8) };
        let mut buffer = vec![0_u8; usize::try_from(size).unwrap_or(0) + 1];
        // SAFETY: `buffer` is writable for the size passed, which includes the terminator.
        let ok = unsafe {
            CFStringGetCString(
                string,
                buffer.as_mut_ptr().cast::<c_char>(),
                isize::try_from(buffer.len()).unwrap_or(isize::MAX),
                UTF8,
            )
        };
        // SAFETY: releases the reference the "Copy" call handed to us; not used afterwards.
        unsafe { CFRelease(string) };
        if ok == 0 {
            return String::new();
        }
        let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
        String::from_utf8_lossy(&buffer[..end]).into_owned()
    }

    /// What the registry says about `component`.
    fn info(component: Component) -> Option<AuComponentInfo> {
        let mut description = Description::default();
        // SAFETY: `component` came from `AudioComponentFindNext`; `description` is writable.
        if unsafe { AudioComponentGetDescription(component, &raw mut description) } != NO_ERR {
            return None;
        }
        let mut name: CfString = core::ptr::null();
        // SAFETY: as above; on success `name` holds a reference we own.
        let named = unsafe { AudioComponentCopyName(component, &raw mut name) } == NO_ERR;
        let component_name = if named {
            take_string(name)
        } else {
            String::new()
        };
        let mut version = 0_u32;
        // SAFETY: as above; `version` is writable.
        let versioned = unsafe { AudioComponentGetVersion(component, &raw mut version) } == NO_ERR;
        Some(AuComponentInfo {
            component: AuComponent {
                kind: description.kind,
                subtype: description.subtype,
                manufacturer: description.manufacturer,
            },
            component_name,
            version: versioned.then_some(version),
        })
    }

    pub(super) fn installed() -> Vec<AuComponentInfo> {
        let mut out = Vec::new();
        for kind in HOSTED_TYPES {
            let wanted = Description {
                kind,
                ..Description::default()
            };
            let mut component: Component = core::ptr::null_mut();
            loop {
                // SAFETY: `wanted` outlives the call; a null `after` starts the listing and a
                // component from the previous call continues it.
                component = unsafe { AudioComponentFindNext(component, &raw const wanted) };
                if component.is_null() {
                    break;
                }
                out.extend(info(component));
            }
        }
        out
    }

    /// The registered component of `component`, if installed.
    pub(super) fn component(component: AuComponent) -> Option<Component> {
        let wanted = Description {
            kind: component.kind,
            subtype: component.subtype,
            manufacturer: component.manufacturer,
            ..Description::default()
        };
        // SAFETY: `wanted` outlives the call; a null `after` searches from the start.
        let found = unsafe { AudioComponentFindNext(core::ptr::null_mut(), &raw const wanted) };
        (!found.is_null()).then_some(found)
    }

    pub(super) fn find(component: AuComponent) -> Result<AuComponentInfo, PluginError> {
        let wanted = Description {
            kind: component.kind,
            subtype: component.subtype,
            manufacturer: component.manufacturer,
            ..Description::default()
        };
        // SAFETY: `wanted` outlives the call; a null `after` searches from the start.
        let found = unsafe { AudioComponentFindNext(core::ptr::null_mut(), &raw const wanted) };
        let missing = || PluginError::NotFound(component.identifier());
        if found.is_null() {
            return Err(missing());
        }
        info(found).ok_or_else(missing)
    }
}

#[cfg(test)]
mod tests {
    use hyperion_core::BusLayout;

    use super::*;

    const DLS: AuComponent = AuComponent {
        kind: TYPE_MUSIC_DEVICE,
        subtype: four_cc(b"dls "),
        manufacturer: four_cc(b"appl"),
    };

    #[test]
    fn identifiers_use_our_scheme() {
        assert_eq!(four_cc(b"aufx"), 0x6175_6678);
        assert_eq!(DLS.identifier(), "au:aumu.dls%20.appl");
        let reverb = AuComponent {
            kind: TYPE_MUSIC_EFFECT,
            subtype: four_cc(b"Revb"),
            manufacturer: four_cc(b"Acme"),
        };
        assert_eq!(reverb.identifier(), "au:aumf.Revb.Acme");
        let odd = AuComponent {
            kind: TYPE_EFFECT,
            subtype: four_cc(b"a.b%"),
            manufacturer: 0x00E9_3A7F,
        };
        assert_eq!(odd.identifier(), "au:aufx.a%2Eb%25.%00%E9%3A%7F");
        for component in [DLS, reverb, odd] {
            assert_eq!(
                AuComponent::parse_identifier(&component.identifier()),
                Some(component)
            );
        }
        assert_eq!(
            AuComponent::parse_identifier("au:aufx.a%2eb%25.%00%e9%3a%7f"),
            Some(odd),
            "lower-case hex reads the same"
        );
        assert_eq!(
            AuComponent::parse_identifier("au:%61umu.dls%20.appl"),
            Some(DLS),
            "an escaped plain byte reads as itself"
        );
    }

    #[test]
    fn malformed_identifiers_are_rejected() {
        for bad in [
            "",
            "au:",
            "AU:aumu.dls%20.appl",
            "au:aumu.dls%20",
            "au:aumu.dls%20.appl.more",
            "au:aumu.dls .appl",
            "au:aumu.dl.appl",
            "au:aumu.dlsxy.appl",
            "au:aumu.dls%2.appl",
            "au:aumu.dls%zz.appl",
            "AudioUnit:Synths/aumu,dls ,appl",
            "/Library/Audio/Plug-Ins/Components/X.component",
            "vst3:aumu.dls%20.appl",
        ] {
            assert_eq!(AuComponent::parse_identifier(bad), None, "{bad}");
        }
    }

    #[test]
    fn categories_follow_the_apple_type() {
        let of = |kind: u32| AuComponent { kind, ..DLS }.category();
        assert_eq!(of(TYPE_MUSIC_DEVICE), PluginCategory::Instrument);
        assert_eq!(of(TYPE_EFFECT), PluginCategory::Effect);
        assert_eq!(of(TYPE_MUSIC_EFFECT), PluginCategory::Effect);
        assert_eq!(of(TYPE_MIDI_PROCESSOR), PluginCategory::NoteEffect);
        for other in [b"augn", b"aupn", b"aumx", b"auou", b"aufc"] {
            assert_eq!(of(four_cc(other)), PluginCategory::Other);
        }
        for kind in HOSTED_TYPES {
            assert_ne!(
                of(kind),
                PluginCategory::Other,
                "every listed type has a slot"
            );
        }
    }

    #[test]
    fn names_and_versions_follow_apple() {
        assert_eq!(
            split_name("Apple: DLSMusicDevice"),
            ("Apple".to_owned(), "DLSMusicDevice".to_owned())
        );
        assert_eq!(
            split_name(" Acme :  Space: Verb "),
            ("Acme".to_owned(), "Space: Verb".to_owned()),
            "first colon"
        );
        assert_eq!(split_name(" Plain "), (String::new(), "Plain".to_owned()));
        assert_eq!(split_name("Acme:"), ("Acme".to_owned(), String::new()));
        assert_eq!(version_text(0x0001_0203), "1.2.3");
        assert_eq!(version_text(0x0102_FF00), "258.255.0");
    }

    #[test]
    fn descriptors_carry_the_identifier_and_fill_gaps() {
        let d = descriptor(&AuComponentInfo {
            component: DLS,
            component_name: "Apple: DLSMusicDevice".to_owned(),
            version: Some(0x0001_0000),
        });
        assert_eq!(d.format, PluginFormatKind::Au);
        assert_eq!(d.id, "au:aumu.dls%20.appl");
        assert_eq!(d.path, PathBuf::from(&d.id));
        assert_eq!(
            (d.name.as_str(), d.vendor.as_str()),
            ("DLSMusicDevice", "Apple")
        );
        assert_eq!(d.version, "1.0.0");
        assert_eq!(d.category, PluginCategory::Instrument);
        assert!(d.sub_categories.is_empty());
        assert_eq!(d.layout, BusLayout::stereo_instrument());

        let bare = descriptor(&AuComponentInfo {
            component: DLS,
            component_name: String::new(),
            version: None,
        });
        assert_eq!(
            (bare.name.as_str(), bare.vendor.as_str()),
            ("dls", "appl"),
            "codes stand in"
        );
        assert_eq!(bare.version, "");
    }

    #[test]
    fn format_lists_nothing_off_macos() {
        let format = AuFormat::new();
        assert_eq!(format.kind(), PluginFormatKind::Au);
        assert!(format.default_search_paths().is_empty());
        let id = Path::new("au:aumu.dls%20.appl");
        assert_eq!(format.is_plugin_path(id), cfg!(target_os = "macos"));
        assert!(!format.is_plugin_path(Path::new("X.component")));
        if !cfg!(target_os = "macos") {
            assert!(format.installed().is_empty());
            assert!(matches!(format.scan(id), Err(PluginError::Unsupported)));
            let synth = descriptor(&AuComponentInfo {
                component: AuComponent::parse_identifier("au:aumu.dls%20.appl").unwrap(),
                component_name: "Apple: DLSMusicDevice".to_owned(),
                version: None,
            });
            let config = InstantiateConfig::new(48_000.0, 256);
            assert!(matches!(
                format.instantiate(&synth, &config),
                Err(PluginError::Unsupported)
            ));
        }
        let mut stray = descriptor(&AuComponentInfo {
            component: AuComponent::parse_identifier("au:aufx.dely.appl").unwrap(),
            component_name: String::new(),
            version: None,
        });
        stray.id = "not an identifier".to_owned();
        assert!(matches!(
            format.instantiate(&stray, &InstantiateConfig::new(48_000.0, 256)),
            Err(PluginError::NotFound(_))
        ));
        assert!(matches!(
            format.scan(Path::new("X.component")),
            Err(PluginError::Unsupported)
        ));
    }
}
