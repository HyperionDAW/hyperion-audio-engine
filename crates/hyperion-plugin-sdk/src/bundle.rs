//! Writes the `.vst3` bundle folder that hosts load, for Windows, macOS and Linux, on any of
//! them.
//!
//! ```text
//! My Gain.vst3/
//!   Contents/
//!     Info.plist                    macOS
//!     PkgInfo                       macOS
//!     MacOS/My Gain                 macOS (Intel, Apple silicon, or both in one file)
//!     x86_64-win/My Gain.vst3       Windows, Intel/AMD
//!     arm64-win/My Gain.vst3        Windows, Arm
//!     x86_64-linux/My Gain.so       Linux, Intel/AMD
//!     aarch64-linux/My Gain.so      Linux, Arm
//!     Resources/moduleinfo.json     the classes, readable without loading the module
//! ```
//!
//! The platform is read from the binary itself, so one bundle can hold several platforms. Two
//! macOS binaries (`x86_64-apple-darwin` and `aarch64-apple-darwin`) become one universal file.
//!
//! ```no_run
//! use hyperion_plugin_sdk::bundle::Bundle;
//!
//! # fn main() -> Result<(), hyperion_plugin_sdk::bundle::BundleError> {
//! let path = Bundle::new("My Gain", "1.0.0")?
//!     .identifier("com.example.my-gain")
//!     .binary_file("target/release/my_gain.dll")?
//!     .write("dist")?;
//! # let _ = path;
//! # Ok(())
//! # }
//! ```
//!
//! # Signing on macOS
//!
//! The Rust linker already gives an Apple silicon binary the ad-hoc signature it needs to run on
//! your own Mac. To seal the whole bundle, run this last (no certificate needed):
//!
//! ```text
//! codesign --force --sign - "My Gain.vst3"
//! ```
//!
//! A Mac that downloads the plug-in from the internet blocks an ad-hoc signature until the user
//! allows it. To avoid that you need an Apple Developer ID certificate and notarization.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::module_info::ModuleRecord;

/// A platform a VST3 bundle has a folder for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Platform {
    /// Windows on Intel/AMD (`x86_64-win`).
    WindowsX64,
    /// Windows on Arm (`arm64-win`).
    WindowsArm64,
    /// macOS (`MacOS`), one file for every architecture.
    MacOs,
    /// Linux on Intel/AMD (`x86_64-linux`).
    LinuxX64,
    /// Linux on Arm (`aarch64-linux`).
    LinuxArm64,
}

impl Platform {
    /// The folder below `Contents`.
    #[must_use]
    pub const fn folder(self) -> &'static str {
        match self {
            Self::WindowsX64 => "x86_64-win",
            Self::WindowsArm64 => "arm64-win",
            Self::MacOs => "MacOS",
            Self::LinuxX64 => "x86_64-linux",
            Self::LinuxArm64 => "aarch64-linux",
        }
    }

    /// The file name of the binary in a bundle called `name`.
    #[must_use]
    pub fn file_name(self, name: &str) -> String {
        match self {
            Self::WindowsX64 | Self::WindowsArm64 => format!("{name}.vst3"),
            Self::MacOs => name.to_owned(),
            Self::LinuxX64 | Self::LinuxArm64 => format!("{name}.so"),
        }
    }

    /// The platform a built library is for, read from its header.
    ///
    /// # Errors
    /// The bytes are not a 64-bit Windows, macOS or Linux library.
    pub fn of(binary: &[u8]) -> Result<Self, BundleError> {
        if binary.starts_with(b"MZ") {
            let pe = u32_at(binary, 0x3C, false).ok_or(BundleError::NotALibrary)? as usize;
            if binary.get(pe..pe.saturating_add(4)) != Some(b"PE\0\0".as_slice()) {
                return Err(BundleError::NotALibrary);
            }
            return match u16_at(binary, pe + 4) {
                Some(0x8664) => Ok(Self::WindowsX64),
                Some(0xAA64) => Ok(Self::WindowsArm64),
                _ => Err(BundleError::UnsupportedArchitecture),
            };
        }
        if binary.starts_with(b"\x7FELF") {
            // Class 2: 64-bit; data 1: little-endian.
            return match (binary.get(4..6), u16_at(binary, 18)) {
                (Some([2, 1]), Some(62)) => Ok(Self::LinuxX64),
                (Some([2, 1]), Some(183)) => Ok(Self::LinuxArm64),
                (_, Some(_)) => Err(BundleError::UnsupportedArchitecture),
                _ => Err(BundleError::NotALibrary),
            };
        }
        mac_slices(binary).map(|_| Self::MacOs)
    }
}

/// Why a bundle could not be written.
#[derive(Debug)]
#[non_exhaustive]
pub enum BundleError {
    /// The name is empty or has a character that is not allowed in a file name on every platform.
    BadName(String),
    /// The file is not a Windows, macOS or Linux library.
    NotALibrary,
    /// The library is for a processor other than 64-bit Intel/AMD or Arm.
    UnsupportedArchitecture,
    /// Two binaries for the same platform and processor.
    Duplicate,
    /// No binary was added.
    NoBinary,
    /// A file or folder operation failed.
    Io(PathBuf, std::io::Error),
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadName(name) => write!(f, "{name:?} cannot be a bundle name"),
            Self::NotALibrary => f.write_str("not a Windows, macOS or Linux library"),
            Self::UnsupportedArchitecture => {
                f.write_str("the library is not for 64-bit Intel/AMD or Arm")
            }
            Self::Duplicate => f.write_str("two libraries for the same platform"),
            Self::NoBinary => f.write_str("the bundle has no library"),
            Self::Io(path, e) => write!(f, "{}: {e}", path.display()),
        }
    }
}

impl std::error::Error for BundleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(_, e) => Some(e),
            _ => None,
        }
    }
}

/// A bundle to write: its name, version and binaries.
#[derive(Debug, Clone)]
pub struct Bundle {
    name: String,
    version: String,
    identifier: String,
    binaries: Vec<(Platform, Vec<u8>)>,
    /// The macOS binaries by processor.
    mac: Vec<Slice>,
    module_info: Option<ModuleRecord>,
}

impl Bundle {
    /// An empty bundle. `name` is the folder name without `.vst3`; `version` is numbers with
    /// points (`"1.0.0"`).
    ///
    /// # Errors
    /// [`BundleError::BadName`]: the name is not a file name on every platform.
    pub fn new(name: &str, version: &str) -> Result<Self, BundleError> {
        let bad = |c: char| {
            c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        };
        if name.trim() != name || name.is_empty() || name.ends_with('.') || name.contains(bad) {
            return Err(BundleError::BadName(name.to_owned()));
        }
        let id: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        Ok(Self {
            name: name.to_owned(),
            version: version.to_owned(),
            identifier: format!("vst3.{id}"),
            binaries: Vec::new(),
            mac: Vec::new(),
            module_info: None,
        })
    }

    /// Sets the macOS bundle identifier. Use a name of your own in reverse-domain form
    /// (`"com.example.my-gain"`); the default is `vst3.` and the bundle name.
    #[must_use]
    pub fn identifier(mut self, identifier: &str) -> Self {
        identifier.clone_into(&mut self.identifier);
        self
    }

    /// Sets the content of `moduleinfo.json`. Without it the file is not written, and hosts load
    /// the module to see its classes.
    #[must_use]
    pub fn module_info(mut self, record: ModuleRecord) -> Self {
        self.module_info = Some(record);
        self
    }

    /// Adds a built library; its platform is read from its header.
    ///
    /// # Errors
    /// Not a library, not a supported processor, or a second one for the same platform.
    pub fn binary(mut self, bytes: Vec<u8>) -> Result<Self, BundleError> {
        let platform = Platform::of(&bytes)?;
        if platform == Platform::MacOs {
            for slice in mac_slices(&bytes)? {
                if self.mac.iter().any(|s| s.cpu == slice.cpu) {
                    return Err(BundleError::Duplicate);
                }
                self.mac.push(slice);
            }
        } else if self.binaries.iter().any(|(p, _)| *p == platform) {
            return Err(BundleError::Duplicate);
        } else {
            self.binaries.push((platform, bytes));
        }
        Ok(self)
    }

    /// Adds the built library at `path` ([`Bundle::binary`]).
    ///
    /// # Errors
    /// The file cannot be read, or the errors of [`Bundle::binary`].
    pub fn binary_file(self, path: impl AsRef<Path>) -> Result<Self, BundleError> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|e| BundleError::Io(path.to_path_buf(), e))?;
        self.binary(bytes)
    }

    /// Writes `<out>/<name>.vst3` and returns its path. Files with the same names in an older
    /// bundle there are replaced; its other files stay, so a bundle can collect its platforms one
    /// by one.
    ///
    /// # Errors
    /// No binary was added, or a file operation failed.
    pub fn write(&self, out: impl AsRef<Path>) -> Result<PathBuf, BundleError> {
        if self.binaries.is_empty() && self.mac.is_empty() {
            return Err(BundleError::NoBinary);
        }
        let bundle = out.as_ref().join(format!("{}.vst3", self.name));
        let contents = bundle.join("Contents");
        for (platform, bytes) in &self.binaries {
            self.write_binary(&contents, *platform, bytes)?;
        }
        if !self.mac.is_empty() {
            self.write_binary(&contents, Platform::MacOs, &join_slices(&self.mac))?;
            write_file(&contents.join("Info.plist"), self.info_plist().as_bytes())?;
            write_file(&contents.join("PkgInfo"), b"BNDL????")?;
        }
        if let Some(record) = &self.module_info {
            write_file(
                &contents.join("Resources").join("moduleinfo.json"),
                record.to_json().as_bytes(),
            )?;
        }
        Ok(bundle)
    }

    fn write_binary(
        &self,
        contents: &Path,
        platform: Platform,
        bytes: &[u8],
    ) -> Result<(), BundleError> {
        let path = contents
            .join(platform.folder())
            .join(platform.file_name(&self.name));
        write_file(&path, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| BundleError::Io(path, e))?;
        }
        Ok(())
    }

    fn info_plist(&self) -> String {
        let mut o = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n",
        );
        for (key, value) in [
            ("CFBundleDevelopmentRegion", "en"),
            ("CFBundleExecutable", self.name.as_str()),
            ("CFBundleIdentifier", self.identifier.as_str()),
            ("CFBundleInfoDictionaryVersion", "6.0"),
            ("CFBundleName", self.name.as_str()),
            ("CFBundlePackageType", "BNDL"),
            ("CFBundleShortVersionString", self.version.as_str()),
            ("CFBundleSignature", "????"),
            ("CFBundleVersion", self.version.as_str()),
        ] {
            o.push_str("\t<key>");
            o.push_str(key);
            o.push_str("</key>\n\t<string>");
            for c in value.chars() {
                match c {
                    '&' => o.push_str("&amp;"),
                    '<' => o.push_str("&lt;"),
                    '>' => o.push_str("&gt;"),
                    c => o.push(c),
                }
            }
            o.push_str("</string>\n");
        }
        o.push_str("</dict>\n</plist>\n");
        o
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), BundleError> {
    let io = |e| BundleError::Io(path.to_path_buf(), e);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    std::fs::write(path, bytes).map_err(io)
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    let bytes = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(b: &[u8], at: usize, big_endian: bool) -> Option<u32> {
    let bytes = b.get(at..at.checked_add(4)?)?;
    let bytes = [bytes[0], bytes[1], bytes[2], bytes[3]];
    Some(if big_endian {
        u32::from_be_bytes(bytes)
    } else {
        u32::from_le_bytes(bytes)
    })
}

/// One processor's part of a macOS binary.
#[derive(Debug, Clone)]
struct Slice {
    cpu: u32,
    sub_cpu: u32,
    bytes: Vec<u8>,
}

const MACH_O_64: u32 = 0xFEED_FACF;
const UNIVERSAL: u32 = 0xCAFE_BABE;
const CPU_X86_64: u32 = 0x0100_0007;
const CPU_ARM64: u32 = 0x0100_000C;
/// The size of the universal header and of one entry in it.
const UNIVERSAL_HEADER: usize = 8;
const UNIVERSAL_ENTRY: usize = 20;

/// The parts of a macOS binary: itself, or the parts of a universal file.
fn mac_slices(b: &[u8]) -> Result<Vec<Slice>, BundleError> {
    if u32_at(b, 0, false) == Some(MACH_O_64) {
        let (Some(cpu), Some(sub_cpu)) = (u32_at(b, 4, false), u32_at(b, 8, false)) else {
            return Err(BundleError::NotALibrary);
        };
        if cpu != CPU_X86_64 && cpu != CPU_ARM64 {
            return Err(BundleError::UnsupportedArchitecture);
        }
        return Ok(vec![Slice {
            cpu,
            sub_cpu,
            bytes: b.to_vec(),
        }]);
    }
    if u32_at(b, 0, true) != Some(UNIVERSAL) {
        return Err(BundleError::NotALibrary);
    }
    let count = u32_at(b, 4, true).ok_or(BundleError::NotALibrary)? as usize;
    // A Java class file starts with the same number; its next field is far above this.
    if count == 0 || count > 16 {
        return Err(BundleError::NotALibrary);
    }
    let mut slices = Vec::new();
    for i in 0..count {
        let entry = UNIVERSAL_HEADER + i * UNIVERSAL_ENTRY;
        let part = u32_at(b, entry + 8, true)
            .zip(u32_at(b, entry + 12, true))
            .and_then(|(at, len)| b.get(at as usize..(at as usize).checked_add(len as usize)?))
            .ok_or(BundleError::NotALibrary)?;
        // The part has its own header; a universal file inside one is not valid.
        if u32_at(part, 0, false) != Some(MACH_O_64) {
            return Err(BundleError::NotALibrary);
        }
        slices.extend(mac_slices(part)?);
    }
    Ok(slices)
}

/// One file for all `slices`: a single one as it is, several as a universal binary.
fn join_slices(slices: &[Slice]) -> Vec<u8> {
    if let [one] = slices {
        return one.bytes.clone();
    }
    let word = |n: usize| u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes();
    let mut out = Vec::new();
    out.extend_from_slice(&UNIVERSAL.to_be_bytes());
    out.extend_from_slice(&word(slices.len()));
    out.resize(UNIVERSAL_HEADER + slices.len() * UNIVERSAL_ENTRY, 0);
    for (i, s) in slices.iter().enumerate() {
        // Each part starts on a page: 16 KB on Apple silicon, 4 KB on Intel.
        let align: u32 = if s.cpu == CPU_ARM64 { 14 } else { 12 };
        let at = out.len().next_multiple_of(1 << align);
        out.resize(at, 0);
        out.extend_from_slice(&s.bytes);
        let entry = UNIVERSAL_HEADER + i * UNIVERSAL_ENTRY;
        for (field, value) in [
            s.cpu.to_be_bytes(),
            s.sub_cpu.to_be_bytes(),
            word(at),
            word(s.bytes.len()),
            align.to_be_bytes(),
        ]
        .into_iter()
        .enumerate()
        {
            out[entry + field * 4..entry + field * 4 + 4].copy_from_slice(&value);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        reason = "test code: a failure should stop the test"
    )]
    use super::*;

    fn pe(machine: u16) -> Vec<u8> {
        let mut b = vec![0; 0x100];
        b[..2].copy_from_slice(b"MZ");
        b[0x3C] = 0x80;
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        b
    }

    fn elf(machine: u16) -> Vec<u8> {
        let mut b = vec![0; 64];
        b[..6].copy_from_slice(b"\x7FELF\x02\x01");
        b[18..20].copy_from_slice(&machine.to_le_bytes());
        b
    }

    fn mach_o(cpu: u32, len: usize) -> Vec<u8> {
        let mut b = vec![0xEE; len];
        b[..4].copy_from_slice(&MACH_O_64.to_le_bytes());
        b[4..8].copy_from_slice(&cpu.to_le_bytes());
        b[8..12].copy_from_slice(&3u32.to_le_bytes());
        b
    }

    fn scratch(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hyp-sdk-bundle-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn files(dir: &Path) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, root, out);
                } else {
                    let relative = path.strip_prefix(root).unwrap();
                    out.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    #[test]
    fn the_platform_is_read_from_the_header() {
        for (bytes, want) in [
            (pe(0x8664), Platform::WindowsX64),
            (pe(0xAA64), Platform::WindowsArm64),
            (elf(62), Platform::LinuxX64),
            (elf(183), Platform::LinuxArm64),
            (mach_o(CPU_ARM64, 64), Platform::MacOs),
            (mach_o(CPU_X86_64, 64), Platform::MacOs),
        ] {
            assert_eq!(Platform::of(&bytes).unwrap(), want);
        }
        assert!(matches!(
            Platform::of(&pe(0x14C)),
            Err(BundleError::UnsupportedArchitecture)
        ));
        assert!(matches!(
            Platform::of(&elf(3)),
            Err(BundleError::UnsupportedArchitecture)
        ));
        for junk in [
            &b""[..],
            b"MZ",
            b"\x7FELF",
            b"text",
            b"\xCA\xFE\xBA\xBE\0\0\0\x41",
        ] {
            assert!(matches!(Platform::of(junk), Err(BundleError::NotALibrary)));
        }
    }

    #[test]
    fn every_platform_gets_its_folder_and_files() {
        let dir = scratch("all");
        let path = Bundle::new("My Gain", "1.2.0")
            .unwrap()
            .identifier("com.example.my-gain")
            .module_info(ModuleRecord::for_classes("My Gain", "1.2.0", &[]))
            .binary(pe(0x8664))
            .unwrap()
            .binary(elf(62))
            .unwrap()
            .binary(elf(183))
            .unwrap()
            .binary(mach_o(CPU_X86_64, 5000))
            .unwrap()
            .binary(mach_o(CPU_ARM64, 7000))
            .unwrap()
            .write(&dir)
            .unwrap();
        assert_eq!(path, dir.join("My Gain.vst3"));
        assert_eq!(
            files(&path),
            [
                "Contents/Info.plist",
                "Contents/MacOS/My Gain",
                "Contents/PkgInfo",
                "Contents/Resources/moduleinfo.json",
                "Contents/aarch64-linux/My Gain.so",
                "Contents/x86_64-linux/My Gain.so",
                "Contents/x86_64-win/My Gain.vst3",
            ]
        );
        let contents = path.join("Contents");
        assert_eq!(
            std::fs::read(contents.join("PkgInfo")).unwrap(),
            b"BNDL????"
        );
        let plist = std::fs::read_to_string(contents.join("Info.plist")).unwrap();
        for (key, value) in [
            ("CFBundleExecutable", "My Gain"),
            ("CFBundleIdentifier", "com.example.my-gain"),
            ("CFBundlePackageType", "BNDL"),
            ("CFBundleShortVersionString", "1.2.0"),
        ] {
            assert!(
                plist.contains(&format!("<key>{key}</key>\n\t<string>{value}</string>")),
                "{plist}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_windows_or_linux_bundle_has_no_macos_files() {
        let dir = scratch("win");
        let path = Bundle::new("A", "1")
            .unwrap()
            .binary(pe(0xAA64))
            .unwrap()
            .write(&dir)
            .unwrap();
        assert_eq!(files(&path), ["Contents/arm64-win/A.vst3"]);
        // A second run for another platform adds to the bundle.
        Bundle::new("A", "1")
            .unwrap()
            .binary(elf(62))
            .unwrap()
            .write(&dir)
            .unwrap();
        assert_eq!(
            files(&path),
            ["Contents/arm64-win/A.vst3", "Contents/x86_64-linux/A.so"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn two_mac_binaries_become_one_universal_file() {
        let (intel, arm) = (mach_o(CPU_X86_64, 5000), mach_o(CPU_ARM64, 7000));
        let one = Bundle::new("A", "1").unwrap().binary(arm.clone()).unwrap();
        assert_eq!(join_slices(&one.mac), arm, "one processor: unchanged");

        let two = one.binary(intel.clone()).unwrap();
        let fat = join_slices(&two.mac);
        assert_eq!(&fat[..8], b"\xCA\xFE\xBA\xBE\0\0\0\x02");
        assert_eq!(u32_at(&fat, 8, true), Some(CPU_ARM64));
        assert_eq!(u32_at(&fat, 16, true), Some(16_384), "on a 16 KB page");
        assert_eq!(u32_at(&fat, 28 + 8, true).unwrap() % 4096, 0);
        let parts = mac_slices(&fat).unwrap();
        assert_eq!(parts[0].bytes, arm);
        assert_eq!(parts[1].bytes, intel);

        // A universal file can be added as it is, but not next to one of its own processors.
        let again = Bundle::new("A", "1").unwrap().binary(fat.clone()).unwrap();
        assert_eq!(join_slices(&again.mac), fat);
        assert!(matches!(again.binary(intel), Err(BundleError::Duplicate)));
        assert!(matches!(
            mac_slices(&fat[..9000]),
            Err(BundleError::NotALibrary)
        ));
    }

    #[test]
    fn names_and_empty_bundles_are_checked() {
        for bad in ["", " A", "A ", "A.", "a/b", "a\\b", "a:b", "what?", "<A>"] {
            assert!(
                matches!(Bundle::new(bad, "1"), Err(BundleError::BadName(_))),
                "{bad:?}"
            );
        }
        let b = Bundle::new("Tom & Co", "1").unwrap();
        assert!(b.info_plist().contains("<string>Tom &amp; Co</string>"));
        assert!(b.info_plist().contains("<string>vst3.Tom---Co</string>"));
        assert!(matches!(b.write("nowhere"), Err(BundleError::NoBinary)));
        assert!(!Path::new("nowhere").exists());
    }
}
