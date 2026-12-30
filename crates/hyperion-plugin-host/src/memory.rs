//! Per-plug-in memory estimate.
//!
//! Instances are created one at a time on the main thread (construction, `prepare` and state
//! restore run back to back), so the growth of the process' private memory across that window
//! is a good estimate of what the instance itself allocated:
//!
//! ```no_run
//! # use hyperion_plugin_host::{memory, hosting, PluginDescriptor, InstantiateConfig};
//! # fn load(d: &PluginDescriptor, c: &InstantiateConfig) -> Result<(), hyperion_plugin_host::PluginError> {
//! # let mut estimates = memory::MemoryEstimates::new();
//! let start = memory::begin();
//! let instance = hosting::instantiate(d, c, hosting::Hosting::InProcess, &Default::default())?;
//! // ... prepare the processor, restore the saved state ...
//! estimates.finish(&start, instance.controller.as_ref());
//! let hint = estimates.describe(instance.controller.as_ref()); // "~12 MB", "<1 MB" or ""
//! # Ok(()) }
//! ```
//!
//! A sandboxed instance lives in its own process, where the application's growth
//! says nothing; for those [`MemoryEstimates::lookup`] reads the sandbox process' private memory
//! live ([`PluginController::host_process_memory_bytes`]). That figure includes the worker
//! runtime itself, so it reads a little higher than the in-process delta of the same plug-in.
//!
//! Main thread only: the readings are system calls and never belong on the audio thread.

use std::collections::HashMap;

use crate::PluginController;

const BYTES_PER_MB: f64 = 1024.0 * 1024.0;

/// Private (not shared, not file-backed) memory of this process in bytes, or `None` where the
/// platform offers no reading.
///
/// * Windows: the private commit charge (`PrivateUsage`), as the legacy host read it.
/// * Linux: anonymous resident pages plus swap (`RssAnon` + `VmSwap` of `/proc/self/status`),
///   so memory counts once the plug-in touched it.
/// * macOS: the physical footprint of the task (`task_info` `TASK_VM_INFO`, the figure
///   Activity Monitor shows). Compile-checked only so far: not yet run on a Mac.
pub fn process_private_bytes() -> Option<u64> {
    platform::own_private_bytes()
}

/// Physical memory this process uses now (its working set) in bytes, or `None` where the
/// platform offers no reading: Windows `WorkingSetSize`, Linux `VmRSS`, macOS the task's
/// resident size (compile-checked only).
pub fn process_working_set_bytes() -> Option<u64> {
    platform::own_working_set_bytes()
}

/// The plug-in helper processes this application runs now ([`plugin_helpers`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HelperMemory {
    /// How many run, a spare one waiting for its plug-in included.
    pub processes: usize,
    /// Their private memory together, in bytes.
    pub private_bytes: u64,
}

/// Counts the plug-in helper processes (sandboxed hosting) and adds up their private memory,
/// which is not part of [`process_private_bytes`]. None where plug-ins have no helper process.
/// A few system calls per process: any thread but the audio thread.
pub fn plugin_helpers() -> HelperMemory {
    #[cfg(all(windows, feature = "sandbox"))]
    return crate::sandbox::helper_memory();
    #[cfg(not(all(windows, feature = "sandbox")))]
    HelperMemory::default()
}

#[cfg(windows)]
pub(crate) mod platform {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub(crate) fn own_private_bytes() -> Option<u64> {
        // SAFETY: the pseudo handle of the current process is always valid.
        private_bytes_of(unsafe { GetCurrentProcess() })
    }

    pub(crate) fn own_working_set_bytes() -> Option<u64> {
        // SAFETY: the pseudo handle of the current process is always valid.
        let counters = counters_of(unsafe { GetCurrentProcess() })?;
        (counters.WorkingSetSize > 0).then_some(counters.WorkingSetSize as u64)
    }

    /// Private commit charge of `process` (needs `PROCESS_QUERY_LIMITED_INFORMATION`).
    pub(crate) fn private_bytes_of(process: HANDLE) -> Option<u64> {
        let counters = counters_of(process)?;
        (counters.PrivateUsage > 0).then_some(counters.PrivateUsage as u64)
    }

    fn counters_of(process: HANDLE) -> Option<PROCESS_MEMORY_COUNTERS_EX> {
        // SAFETY: plain-old-data struct; all zeroes is a valid value.
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { core::mem::zeroed() };
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>()).ok()?;
        counters.cb = size;
        // SAFETY: `counters` is writable for `size` bytes and the extended struct starts with
        // the basic one; the call fails cleanly on an invalid or dead process handle.
        let ok = unsafe {
            K32GetProcessMemoryInfo(
                process,
                (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        };
        (ok != 0).then_some(counters)
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod platform {
    pub(crate) fn own_private_bytes() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        super::parse_proc_status(&status)
    }

    pub(crate) fn own_working_set_bytes() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        super::parse_proc_rss(&status)
    }
}

#[cfg(target_os = "macos")]
pub(crate) mod platform {
    use core::ffi::c_int;

    /// `task_vm_info` up to revision 1 (`mach/task_info.h`): every field is naturally aligned,
    /// so the header's 4-byte packing does not change the layout.
    #[repr(C)]
    #[derive(Default)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: i32,
        page_size: i32,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        phys_footprint: u64,
    }

    /// `TASK_VM_INFO`.
    const TASK_VM_INFO: u32 = 22;
    /// `TASK_VM_INFO_REV1_COUNT`: the struct size in `natural_t` units.
    const TASK_VM_INFO_REV1_COUNT: u32 = 38;
    const _: () = assert!(size_of::<TaskVmInfo>() == 38 * size_of::<u32>());
    /// `KERN_SUCCESS`.
    const KERN_SUCCESS: c_int = 0;

    unsafe extern "C" {
        /// The task port of this process (what the `mach_task_self()` macro reads).
        static mach_task_self_: u32;
        fn task_info(task: u32, flavor: u32, info: *mut TaskVmInfo, count: *mut u32) -> c_int;
    }

    fn vm_info() -> Option<TaskVmInfo> {
        let mut info = TaskVmInfo::default();
        let mut count = TASK_VM_INFO_REV1_COUNT;
        // SAFETY: `info` is writable for `count` natural-sized words, the kernel writes at most
        // that many, and the task port of the own process is always valid.
        let result =
            unsafe { task_info(mach_task_self_, TASK_VM_INFO, &raw mut info, &raw mut count) };
        (result == KERN_SUCCESS && count >= TASK_VM_INFO_REV1_COUNT).then_some(info)
    }

    pub(crate) fn own_private_bytes() -> Option<u64> {
        let info = vm_info()?;
        (info.phys_footprint > 0).then_some(info.phys_footprint)
    }

    pub(crate) fn own_working_set_bytes() -> Option<u64> {
        let info = vm_info()?;
        (info.resident_size > 0).then_some(info.resident_size)
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) mod platform {
    pub(crate) fn own_private_bytes() -> Option<u64> {
        None
    }

    pub(crate) fn own_working_set_bytes() -> Option<u64> {
        None
    }
}

/// `VmRSS` of a `/proc/<pid>/status` text, in bytes.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_proc_rss(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS"))?;
    let kb = line.trim_start_matches(':').split_whitespace().next()?;
    let bytes = kb.parse::<u64>().ok()?.saturating_mul(1024);
    (bytes > 0).then_some(bytes)
}

/// `RssAnon` + `VmSwap` of a `/proc/<pid>/status` text, in bytes.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_proc_status(status: &str) -> Option<u64> {
    let field = |name: &str| -> Option<u64> {
        let line = status.lines().find_map(|l| l.strip_prefix(name))?;
        let kb = line.trim_start_matches(':').split_whitespace().next()?;
        kb.parse::<u64>().ok()
    };
    let anon = field("RssAnon")?;
    let swap = field("VmSwap").unwrap_or(0);
    let bytes = anon.saturating_add(swap).saturating_mul(1024);
    (bytes > 0).then_some(bytes)
}

/// The private memory of the process when a load started ([`begin`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    start_bytes: Option<u64>,
}

impl Measurement {
    /// `false` when the platform gave no reading; finishing it records nothing.
    pub fn is_valid(&self) -> bool {
        self.start_bytes.is_some()
    }

    /// Growth of the process' private memory since [`begin`]; shrinking counts as zero.
    /// `None` when either reading is unavailable.
    pub fn finish(&self) -> Option<MemoryEstimate> {
        let start = self.start_bytes?;
        let now = process_private_bytes()?;
        Some(MemoryEstimate::from_bytes(now.saturating_sub(start)))
    }
}

/// Starts a measurement right before an instance is created (main thread).
pub fn begin() -> Measurement {
    Measurement {
        start_bytes: process_private_bytes(),
    }
}

/// Estimated memory of one plug-in instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MemoryEstimate {
    bytes: u64,
}

impl MemoryEstimate {
    /// An estimate of `bytes`.
    pub fn from_bytes(bytes: u64) -> Self {
        Self { bytes }
    }

    /// The estimate in bytes.
    pub fn bytes(self) -> u64 {
        self.bytes
    }

    /// The estimate in MB (1024 * 1024 bytes).
    #[allow(
        clippy::cast_precision_loss,
        reason = "display value; exact below 8 PB"
    )]
    pub fn megabytes(self) -> f64 {
        self.bytes as f64 / BYTES_PER_MB
    }

    /// The legacy hint text: `"<1 MB"` below one MB, one decimal below ten (`"~3.4 MB"`), whole
    /// MB from there (`"~12 MB"`).
    pub fn describe(self) -> String {
        let mb = self.megabytes();
        if mb < 1.0 {
            "<1 MB".to_owned()
        } else if mb < 10.0 {
            format!("~{mb:.1} MB")
        } else {
            format!("~{mb:.0} MB")
        }
    }
}

/// Identity of a live instance in [`MemoryEstimates`]: its address. Addresses are reused after
/// an instance is dropped, which is why every entry also stores the plug-in name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InstanceId(usize);

impl InstanceId {
    /// The id of a hosted instance: the address of its controller (stable while the
    /// `Box<dyn PluginController>` of the [`crate::PluginInstance`] lives, wherever the box
    /// itself moves).
    pub fn of(controller: &dyn PluginController) -> Self {
        Self(core::ptr::from_ref(controller).cast::<()>() as usize)
    }

    /// The id of any other object measured the same way (stock plug-ins), from its address.
    pub fn from_address<T: ?Sized>(object: &T) -> Self {
        Self(core::ptr::from_ref(object).cast::<()>() as usize)
    }
}

#[derive(Debug, Clone)]
struct Entry {
    estimate: MemoryEstimate,
    name: String,
}

/// Estimates of the live instances (main thread; owned by whoever loads plug-ins into slots).
#[derive(Debug, Clone, Default)]
pub struct MemoryEstimates {
    entries: HashMap<InstanceId, Entry>,
}

impl MemoryEstimates {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of recorded instances.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` when nothing is recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records the growth since `start` for a hosted instance and returns it; nothing when
    /// unmeasurable. A new measurement for a reused address replaces the old one.
    pub fn finish(
        &mut self,
        start: &Measurement,
        controller: &dyn PluginController,
    ) -> Option<MemoryEstimate> {
        self.finish_keyed(
            start,
            InstanceId::of(controller),
            &controller.descriptor().name,
        )
    }

    /// [`finish`](Self::finish) for an object that is not a hosted controller (stock plug-ins).
    pub fn finish_keyed(
        &mut self,
        start: &Measurement,
        id: InstanceId,
        name: &str,
    ) -> Option<MemoryEstimate> {
        let estimate = start.finish()?;
        self.record(id, name, estimate);
        Some(estimate)
    }

    /// Stores an estimate obtained elsewhere.
    pub fn record(&mut self, id: InstanceId, name: &str, estimate: MemoryEstimate) {
        self.entries.insert(
            id,
            Entry {
                estimate,
                name: name.to_owned(),
            },
        );
    }

    /// Drops the entry of an instance; call when a slot drops its instance.
    pub fn forget(&mut self, id: InstanceId) {
        self.entries.remove(&id);
    }

    /// The estimate of a hosted instance, or `None` when unknown. An instance with its own host
    /// process reports that process' current private memory instead of the recorded growth.
    pub fn lookup(&self, controller: &dyn PluginController) -> Option<MemoryEstimate> {
        if let Some(bytes) = controller.host_process_memory_bytes() {
            return Some(MemoryEstimate::from_bytes(bytes));
        }
        self.lookup_keyed(InstanceId::of(controller), &controller.descriptor().name)
    }

    /// The recorded estimate of `id`, or `None` when unknown. `name` guards against a different
    /// plug-in reusing the address.
    pub fn lookup_keyed(&self, id: InstanceId, name: &str) -> Option<MemoryEstimate> {
        self.entries
            .get(&id)
            .filter(|e| e.name == name)
            .map(|e| e.estimate)
    }

    /// The hint text of a hosted instance (`"~12 MB"`, `"<1 MB"`), empty when unknown.
    pub fn describe(&self, controller: &dyn PluginController) -> String {
        self.lookup(controller)
            .map(MemoryEstimate::describe)
            .unwrap_or_default()
    }

    /// The hint text of `id`, empty when unknown.
    pub fn describe_keyed(&self, id: InstanceId, name: &str) -> String {
        self.lookup_keyed(id, name)
            .map(MemoryEstimate::describe)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    #[test]
    fn hint_text_follows_the_legacy_ranges() {
        let text = |bytes: u64| MemoryEstimate::from_bytes(bytes).describe();
        assert_eq!(text(0), "<1 MB");
        assert_eq!(text(MB - 1), "<1 MB");
        assert_eq!(text(MB), "~1.0 MB");
        assert_eq!(text(MB * 17 / 5), "~3.4 MB");
        assert_eq!(text(10 * MB - 1), "~10.0 MB");
        assert_eq!(text(10 * MB), "~10 MB");
        assert_eq!(text(12 * MB + MB / 4), "~12 MB");
        assert_eq!(text(2048 * MB), "~2048 MB");
    }

    #[test]
    fn entries_are_tied_to_the_measured_plugin() {
        let mut table = MemoryEstimates::new();
        let marker = 0_u8;
        let id = InstanceId::from_address(&marker);
        assert_eq!(table.describe_keyed(id, "Probe"), "");

        table.record(id, "Probe", MemoryEstimate::from_bytes(48 * MB));
        assert_eq!(
            table.lookup_keyed(id, "Probe").map(MemoryEstimate::bytes),
            Some(48 * MB)
        );
        assert_eq!(table.describe_keyed(id, "Probe"), "~48 MB");
        assert_eq!(table.lookup_keyed(id, "Other"), None, "reused address");

        // A new measurement for the same address replaces the old one.
        table.record(id, "Other", MemoryEstimate::from_bytes(MB / 2));
        assert_eq!(table.lookup_keyed(id, "Probe"), None);
        assert_eq!(table.describe_keyed(id, "Other"), "<1 MB");
        assert_eq!(table.len(), 1);

        table.forget(id);
        assert!(table.is_empty());
        assert_eq!(table.lookup_keyed(id, "Other"), None);
    }

    #[test]
    fn invalid_measurement_records_nothing() {
        let start = Measurement { start_bytes: None };
        assert!(!start.is_valid());
        assert_eq!(start.finish(), None);
        let mut table = MemoryEstimates::new();
        let marker = 0_u8;
        let id = InstanceId::from_address(&marker);
        assert_eq!(table.finish_keyed(&start, id, "Probe"), None);
        assert!(table.is_empty());
    }

    #[test]
    fn shrinking_counts_as_zero() {
        let start = Measurement {
            start_bytes: Some(u64::MAX),
        };
        if process_private_bytes().is_some() {
            assert_eq!(start.finish(), Some(MemoryEstimate::from_bytes(0)));
        }
    }

    #[test]
    fn proc_status_fields_are_summed() {
        let status = "Name:\tapp\nVmRSS:\t   9000 kB\nRssAnon:\t    2048 kB\nRssFile:\t 100 kB\nVmSwap:\t     512 kB\n";
        assert_eq!(parse_proc_status(status), Some(2560 * 1024));
        assert_eq!(
            parse_proc_status("RssAnon:\t 4 kB\n"),
            Some(4096),
            "no swap line"
        );
        assert_eq!(parse_proc_status("VmRSS:\t 9000 kB\n"), None);
        assert_eq!(parse_proc_status("RssAnon:\t many kB\n"), None);
    }

    #[test]
    fn proc_status_rss_is_read() {
        let status = "Name:\tapp\nVmRSS:\t   9000 kB\nRssAnon:\t    2048 kB\n";
        assert_eq!(parse_proc_rss(status), Some(9000 * 1024));
        assert_eq!(parse_proc_rss("RssAnon:\t 4 kB\n"), None);
        assert_eq!(parse_proc_rss("VmRSS:\t 0 kB\n"), None);
    }

    #[test]
    fn the_working_set_is_read_where_private_memory_is() {
        if process_private_bytes().is_some() {
            assert!(process_working_set_bytes().is_some_and(|bytes| bytes > 0));
        }
    }
}
