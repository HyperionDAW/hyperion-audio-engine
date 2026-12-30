//! Physical CPU core count, read from the operating system.
//!
//! [`physical_cores`] asks the OS how many real cores the machine has, so a worker count can
//! follow the cores and not the logical processors (a CPU without SMT has as many logical
//! processors as cores; halving them would leave half its cores idle):
//!
//! - Windows: `GetLogicalProcessorInformationEx(RelationProcessorCore)`, one record per core.
//! - macOS: `hw.perflevel0.physicalcpu` (the performance cores of an Apple-silicon chip), else
//!   `hw.physicalcpu`.
//! - Linux: unique `(physical_package_id, core_id)` pairs under
//!   `/sys/devices/system/cpu/cpu*/topology`, else unique `(physical id, core id)` pairs in
//!   `/proc/cpuinfo`.
//!
//! Each OS answer goes through a pure function ([`count_core_records`], [`count_core_pairs`],
//! [`count_cpuinfo_cores`], [`macos_cores`]) so the mapping is tested with fixtures on every
//! platform. `None` means the OS gave no usable answer; the caller picks its own fallback.
//! Control thread only (reads files or calls the OS; allocates).

use std::collections::BTreeSet;

/// `RelationProcessorCore` of the Windows `LOGICAL_PROCESSOR_RELATIONSHIP` enumeration.
pub const WINDOWS_RELATION_PROCESSOR_CORE: u32 = 0;

/// Counts the processor-core records in a buffer filled by Windows
/// `GetLogicalProcessorInformationEx`: a packed list of variable-size records, each starting with
/// `Relationship: u32` and `Size: u32` (the record's byte length, header included), in native
/// byte order. Records of other relationships are skipped. `None` when the list is empty, holds
/// no core record, or a record header is cut off or has a size below 8 (a broken buffer).
#[must_use]
pub fn count_core_records(buf: &[u8]) -> Option<usize> {
    let mut at = 0usize;
    let mut cores = 0usize;
    while at < buf.len() {
        let header = buf.get(at..at.checked_add(8)?)?;
        let relationship = u32::from_ne_bytes([header[0], header[1], header[2], header[3]]);
        let size = u32::from_ne_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if size < 8 {
            return None;
        }
        if relationship == WINDOWS_RELATION_PROCESSOR_CORE {
            cores += 1;
        }
        at = at.checked_add(size)?;
    }
    (cores > 0).then_some(cores)
}

/// Counts the cores in a list of Linux sysfs `(physical_package_id, core_id)` file contents, one
/// pair per logical CPU: two logical CPUs of one core share the pair, two sockets may reuse a
/// core id. Text is trimmed; a pair that does not parse is skipped. `None` when no pair parses.
#[must_use]
pub fn count_core_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Option<usize> {
    let set: BTreeSet<(i64, i64)> = pairs
        .into_iter()
        .filter_map(|(pkg, core)| Some((pkg.trim().parse().ok()?, core.trim().parse().ok()?)))
        .collect();
    (!set.is_empty()).then_some(set.len())
}

/// Counts the cores in Linux `/proc/cpuinfo` text: unique `(physical id, core id)` pairs over the
/// processor blocks (blank-line separated). `None` when no block has both fields (some ARM
/// kernels leave them out).
#[must_use]
pub fn count_cpuinfo_cores(text: &str) -> Option<usize> {
    let mut set = BTreeSet::new();
    for block in text.split("\n\n") {
        let mut pkg = None;
        let mut core = None;
        for line in block.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key.trim() {
                "physical id" => pkg = value.trim().parse::<i64>().ok(),
                "core id" => core = value.trim().parse::<i64>().ok(),
                _ => {}
            }
        }
        if let (Some(p), Some(c)) = (pkg, core) {
            set.insert((p, c));
        }
    }
    (!set.is_empty()).then_some(set.len())
}

/// The core count from the macOS sysctl values: the performance cores
/// (`hw.perflevel0.physicalcpu`) when the machine reports them, else all physical cores
/// (`hw.physicalcpu`). A zero value counts as missing.
#[must_use]
pub fn macos_cores(perflevel0: Option<usize>, physical: Option<usize>) -> Option<usize> {
    perflevel0
        .filter(|&n| n > 0)
        .or_else(|| physical.filter(|&n| n > 0))
}

/// The machine's physical core count (performance cores on Apple silicon), or `None` when the
/// OS does not say. Control thread only.
#[must_use]
pub fn physical_cores() -> Option<usize> {
    os::physical_cores()
}

#[cfg(windows)]
mod os {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, RelationProcessorCore,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };

    pub(super) fn physical_cores() -> Option<usize> {
        let mut len: u32 = 0;
        // First call: ask for the byte length (it fails with ERROR_INSUFFICIENT_BUFFER).
        query(&mut [], &mut len);
        if len == 0 {
            return None;
        }
        // u64 words keep the buffer 8-byte aligned, as the record type wants.
        let mut words = vec![0u64; (len as usize).div_ceil(8)];
        if !query(&mut words, &mut len) {
            return None;
        }
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        super::count_core_records(bytes.get(..len as usize)?)
    }

    /// One `GetLogicalProcessorInformationEx(RelationProcessorCore)` call into `words`; `len`
    /// is the buffer's byte capacity in and the bytes written (or needed) out.
    fn query(words: &mut [u64], len: &mut u32) -> bool {
        let cap = u32::try_from(words.len().saturating_mul(8)).unwrap_or(u32::MAX);
        *len = (*len).min(cap);
        let ptr = if words.is_empty() {
            std::ptr::null_mut()
        } else {
            words
                .as_mut_ptr()
                .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()
        };
        // SAFETY: `ptr` is null with `*len == 0` (a length query) or points to `words`, which is
        // writable, 8-byte aligned and at least `*len` bytes long; `len` is a valid `u32` the
        // call writes the byte count to. The call keeps no pointer after it returns.
        let ok = unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, ptr, len) };
        ok != 0
    }
}

#[cfg(target_os = "macos")]
mod os {
    pub(super) fn physical_cores() -> Option<usize> {
        super::macos_cores(
            sysctl_u32(c"hw.perflevel0.physicalcpu"),
            sysctl_u32(c"hw.physicalcpu"),
        )
    }

    /// Reads an integer sysctl by name; `None` when the name does not exist.
    fn sysctl_u32(name: &std::ffi::CStr) -> Option<usize> {
        let mut value: u32 = 0;
        let mut size = std::mem::size_of::<u32>();
        // SAFETY: `name` is NUL-terminated; `value` is a writable `u32` and `size` holds its byte
        // length, so the call writes at most 4 bytes; no new value is set (null, 0).
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut value).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && size == std::mem::size_of::<u32>()).then_some(value as usize)
    }
}

#[cfg(target_os = "linux")]
mod os {
    pub(super) fn physical_cores() -> Option<usize> {
        from_sysfs().or_else(|| {
            let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
            super::count_cpuinfo_cores(&text)
        })
    }

    fn from_sysfs() -> Option<usize> {
        let mut pairs = Vec::new();
        for entry in std::fs::read_dir("/sys/devices/system/cpu").ok()?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(rest) = name.strip_prefix("cpu") else {
                continue;
            };
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let topo = entry.path().join("topology");
            let (Ok(pkg), Ok(core)) = (
                std::fs::read_to_string(topo.join("physical_package_id")),
                std::fs::read_to_string(topo.join("core_id")),
            ) else {
                continue;
            };
            pairs.push((pkg, core));
        }
        super::count_core_pairs(pairs.iter().map(|(p, c)| (p.as_str(), c.as_str())))
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod os {
    pub(super) fn physical_cores() -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One Windows record: relationship, size, then `size - 8` filler bytes.
    fn record(relationship: u32, size: u32) -> Vec<u8> {
        let mut r = relationship.to_ne_bytes().to_vec();
        r.extend_from_slice(&size.to_ne_bytes());
        r.resize(size as usize, 0xAB);
        r
    }

    #[test]
    fn windows_records_count_one_per_core() {
        // 8 cores (48-byte records, the size Windows uses for a core).
        let buf: Vec<u8> = (0..8).flat_map(|_| record(0, 48)).collect();
        assert_eq!(count_core_records(&buf), Some(8));
        // Other relationships (cache = 2, package = 3) between the cores are skipped.
        let mut mixed = record(3, 80);
        for _ in 0..6 {
            mixed.extend(record(0, 48));
            mixed.extend(record(2, 56));
        }
        assert_eq!(count_core_records(&mixed), Some(6));
        // Empty, no core record, cut-off header, size below the header: no answer.
        assert_eq!(count_core_records(&[]), None);
        assert_eq!(count_core_records(&record(2, 56)), None);
        let mut cut = record(0, 48);
        cut.extend_from_slice(&[0, 0, 0]);
        assert_eq!(count_core_records(&cut), None);
        let mut short = 0u32.to_ne_bytes().to_vec();
        short.extend_from_slice(&4u32.to_ne_bytes());
        assert_eq!(count_core_records(&short), None);
    }

    #[test]
    fn linux_sysfs_pairs_count_unique_cores() {
        // 4 cores with SMT: 8 logical CPUs, two per (package, core).
        let smt = [
            ("0\n", "0\n"),
            ("0\n", "1\n"),
            ("0\n", "2\n"),
            ("0\n", "3\n"),
            ("0\n", "0\n"),
            ("0\n", "1\n"),
            ("0\n", "2\n"),
            ("0\n", "3\n"),
        ];
        assert_eq!(count_core_pairs(smt), Some(4));
        // 8 cores without SMT.
        let plain: Vec<(&str, String)> = (0..8).map(|c| ("0", c.to_string())).collect();
        assert_eq!(
            count_core_pairs(plain.iter().map(|(p, c)| (*p, c.as_str()))),
            Some(8)
        );
        // Two sockets reuse core ids 0..3: 8 cores.
        let two: Vec<(String, String)> = (0..2)
            .flat_map(|p| (0..4).map(move |c| (p.to_string(), c.to_string())))
            .collect();
        assert_eq!(
            count_core_pairs(two.iter().map(|(p, c)| (p.as_str(), c.as_str()))),
            Some(8)
        );
        assert_eq!(count_core_pairs([("x", "1")]), None);
        assert_eq!(count_core_pairs(std::iter::empty()), None);
    }

    const CPUINFO_SMT: &str = "processor\t: 0\nphysical id\t: 0\ncore id\t\t: 0\n\n\
processor\t: 1\nphysical id\t: 0\ncore id\t\t: 1\n\n\
processor\t: 2\nphysical id\t: 0\ncore id\t\t: 0\n\n\
processor\t: 3\nphysical id\t: 0\ncore id\t\t: 1\n";

    const CPUINFO_TWO_SOCKETS: &str = "processor\t: 0\nphysical id\t: 0\ncore id\t\t: 0\n\n\
processor\t: 1\nphysical id\t: 1\ncore id\t\t: 0\n\n\
processor\t: 2\nphysical id\t: 0\ncore id\t\t: 1\n\n\
processor\t: 3\nphysical id\t: 1\ncore id\t\t: 1\n";

    const CPUINFO_ARM: &str =
        "processor\t: 0\nBogoMIPS\t: 48.00\n\nprocessor\t: 1\nBogoMIPS\t: 48.00\n";

    #[test]
    fn linux_cpuinfo_counts_unique_cores() {
        assert_eq!(count_cpuinfo_cores(CPUINFO_SMT), Some(2));
        assert_eq!(count_cpuinfo_cores(CPUINFO_TWO_SOCKETS), Some(4));
        assert_eq!(count_cpuinfo_cores(CPUINFO_ARM), None);
        assert_eq!(count_cpuinfo_cores(""), None);
    }

    #[test]
    fn macos_prefers_performance_cores() {
        // M2 Pro: 8 P + 4 E cores.
        assert_eq!(macos_cores(Some(8), Some(12)), Some(8));
        // Intel Mac: no perflevel sysctl.
        assert_eq!(macos_cores(None, Some(6)), Some(6));
        assert_eq!(macos_cores(Some(0), Some(6)), Some(6));
        assert_eq!(macos_cores(None, None), None);
    }

    #[test]
    fn this_machine_reports_its_cores() {
        let cores = physical_cores();
        let logical = std::thread::available_parallelism().map_or(1, usize::from);
        // Printed for the record (run with --nocapture).
        println!("physical_cores = {cores:?}, logical = {logical}");
        if cfg!(any(windows, target_os = "macos", target_os = "linux")) {
            let n = cores.expect("the OS reports a core count");
            assert!((1..=logical).contains(&n));
        }
    }
}
