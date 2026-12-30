//! Where a plugin instance runs: in the application process or in its own sandbox process.
//!
//! Rules (in-process by default, as legacy), applied by
//! [`HostingPolicy::decide`] in this order:
//! 1. The user's per-instance choice wins (persisted in the project, see [`Hosting::as_str`]).
//!    Reverting an automatic sandbox is such a choice ([`Hosting::InProcess`]).
//! 2. The user's per-plug-in "run sandboxed" or "run in process" rule ([`SandboxRule`],
//!    persisted by the application in `Settings/plugin_hosting.json`, see [`SandboxRules`]).
//!    The "run in process" rule overrides every automatic sandbox below.
//! 3. A plugin that crashed in this session runs sandboxed on its next load; so does one that
//!    crashed in process in an earlier session ([`SandboxRules::crashed`], persisted), until the
//!    user turns it back.
//! 4. A module the scanner quarantined or classed as failing runs sandboxed; so does a module
//!    listed "sandbox only" (it crashed the scan and was listed from a sandboxed rescan, see
//!    [`crate::scan::ScanOutcome::is_sandbox_only`]).
//! 5. A module whose scan measured a module load of [`SLOW_LOAD_SANDBOX`] or longer runs
//!    sandboxed, so that its load never blocks the application
//!    ([`HostingPolicy::note_scan_cache`]); so does a module whose in-process creation the
//!    application timed at [`SLOW_CREATE_SANDBOX`] or longer, remembered across runs in
//!    [`SLOW_CREATIONS_FILE`] ([`HostingPolicy::note_slow_creations`]).
//! 6. Otherwise in-process.
//!
//! Without the sandbox (feature `sandbox` off, or a platform without it) every decision falls
//! back to in-process and says so ([`HostingDecision::fallback`]).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::legacy::CatalogueEntry;
use crate::scan::{ScanOutcome, ScanStatus};
use crate::{
    ClapFormat, InstantiateConfig, PluginDescriptor, PluginError, PluginFormat, PluginFormatKind,
    PluginInstance, Vst3Format,
};

/// Where an instance runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hosting {
    /// In the application process (default).
    InProcess,
    /// In its own sandbox process; a crash mutes only its node.
    Sandboxed,
}

impl Hosting {
    /// Stable text for project files (`"in-process"`, `"sandboxed"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in-process",
            Self::Sandboxed => "sandboxed",
        }
    }

    /// Parses [`as_str`](Self::as_str) text; unknown text is `None` (the default applies).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "in-process" => Some(Self::InProcess),
            "sandboxed" => Some(Self::Sandboxed),
            _ => None,
        }
    }
}

/// Why [`HostingPolicy::decide`] chose a hosting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostingReason {
    /// No rule applied.
    Default,
    /// The user's per-instance choice.
    UserChoice,
    /// The user's per-plug-in "run sandboxed" rule ([`SandboxRule`]).
    PluginRule,
    /// The plugin crashed earlier in this session (the UI tells the user, who can revert).
    CrashedThisSession,
    /// The plugin crashed in process in an earlier session ([`SandboxRules::crashed`]; the UI
    /// tells the user, who can turn it back).
    CrashedEarlier,
    /// The scanner quarantined the module or classed it as failing.
    ScanFlagged,
    /// The user's per-plug-in "run in process" rule ([`SandboxRules::in_process`]).
    InProcessRule,
    /// The scan measured a module load of [`SLOW_LOAD_SANDBOX`] or longer.
    SlowLoader,
}

impl HostingReason {
    /// Short text for the slot tooltip: why the instance runs where it runs.
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "in process",
            Self::UserChoice => "set on this slot",
            Self::PluginRule => "sandboxed: set for this plug-in",
            Self::CrashedThisSession => "sandboxed: crashed in this session",
            Self::CrashedEarlier => "sandboxed: crashed in an earlier session",
            Self::ScanFlagged => "sandboxed: flagged by the scan",
            Self::InProcessRule => "in process: set for this plug-in",
            Self::SlowLoader => "sandboxed: slow to load",
        }
    }
}

/// A module whose scan measured its load (library load and entry point) at this or longer runs
/// sandboxed unless the user says otherwise: its load then happens in the sandbox worker, in the
/// background with progress, never on the application's threads. A large sampler may take
/// minutes; ordinary modules load in well under a second.
pub const SLOW_LOAD_SANDBOX: Duration = Duration::from_secs(10);

/// An in-process creation the application timed (library, component and controller set-up,
/// which the formats keep on the UI thread) at this or longer moves the module to the sandbox
/// from its next load, where it loads in the background while its slot shows it loading
/// (otherwise opening a project freezes the UI for each such plug-in). The user's "run in process" rule wins.
pub const SLOW_CREATE_SANDBOX: Duration = Duration::from_millis(1500);

/// The file, beside the sandbox rules file, that lists the modules whose timed creation reached
/// [`SLOW_CREATE_SANDBOX`] ([`slow_creations_file`], [`record_slow_creation`]): one line per
/// module, `<milliseconds>\t<module path>`.
pub const SLOW_CREATIONS_FILE: &str = "plugin_slow_creations.txt";

/// The slow-creation list that belongs beside the sandbox rules file `rules_file`.
#[must_use]
pub fn slow_creations_file(rules_file: &Path) -> PathBuf {
    rules_file.with_file_name(SLOW_CREATIONS_FILE)
}

/// The modules listed in the slow-creation list `file` with the time each took, zero where it
/// does not read as a number (none when the file is missing or unreadable).
fn read_slow_creations(file: &Path) -> Vec<(Duration, PathBuf)> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(ms, module)| (ms.trim().parse().unwrap_or(0), module.trim()))
        .filter(|(_, module)| !module.is_empty())
        .map(|(ms, module)| (Duration::from_millis(ms), PathBuf::from(module)))
        .collect()
}

/// How long the creation recorded for `module` in the slow-creation list `file` took (the
/// longest one, should the list name it twice). Reads the file.
#[must_use]
pub fn recorded_creation(file: &Path, module: &Path) -> Option<Duration> {
    let key = module_key(module);
    read_slow_creations(file)
        .into_iter()
        .filter(|(_, listed)| module_key(listed) == key)
        .map(|(took, _)| took)
        .max()
}

/// Adds `module` to the slow-creation list `file` when `took` reached [`SLOW_CREATE_SANDBOX`]
/// and the list does not name it yet (creating the file and its folder). `Ok(true)` when it
/// was added. A small append, once per module: callable on the UI thread.
///
/// # Errors
/// The file could not be written.
pub fn record_slow_creation(file: &Path, module: &Path, took: Duration) -> std::io::Result<bool> {
    use std::io::Write;
    if took < SLOW_CREATE_SANDBOX {
        return Ok(false);
    }
    let key = module_key(module);
    if read_slow_creations(file)
        .iter()
        .any(|(_, listed)| module_key(listed) == key)
    {
        return Ok(false);
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    writeln!(out, "{}\t{}", took.as_millis(), module.display())?;
    Ok(true)
}

/// Result of [`HostingPolicy::decide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostingDecision {
    /// Where the instance runs.
    pub hosting: Hosting,
    /// Which rule chose it.
    pub reason: HostingReason,
    /// The rules asked for the sandbox but it is not available; `hosting` is in-process.
    pub fallback: bool,
    /// The instance runs sandboxed in one-block mode: the sandbox computes each block during
    /// the next period and the node reports one block of extra latency for PDC (the user's
    /// per-plug-in option, [`SandboxRules::one_block`]). Always `false` in process. Pass the
    /// decision to [`instantiate_decided`] / [`begin_sandboxed_decided`].
    pub one_block: bool,
}

/// Identity of a plugin class across loads: format and format-specific id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PluginKey {
    /// Format.
    pub format: PluginFormatKind,
    /// Format-specific id ([`PluginDescriptor::id`]).
    pub id: String,
}

impl PluginKey {
    /// The key of `descriptor`.
    pub fn of(descriptor: &PluginDescriptor) -> Self {
        Self {
            format: descriptor.format,
            id: descriptor.id.clone(),
        }
    }
}

/// The user's per-plug-in "run sandboxed" rule. A plug-in is named by format, module file and
/// name: the three are known both from a catalogue entry and from a descriptor (also a
/// provisional one, before anything of the module is loaded), and stay the same across
/// sessions. The module path compares ignoring ASCII case, the name exactly (after trimming).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SandboxRule {
    /// Format.
    pub format: PluginFormatKind,
    /// The module file (VST3 bundle, CLAP file), as the catalogue has it.
    pub path: String,
    /// The plug-in's name.
    pub name: String,
}

impl SandboxRule {
    /// The rule key of `descriptor`.
    pub fn of(descriptor: &PluginDescriptor) -> Self {
        Self {
            format: descriptor.format,
            path: descriptor.path.to_string_lossy().into_owned(),
            name: descriptor.name.trim().to_owned(),
        }
    }

    /// The rule key of a catalogue entry; `None` for a format this host does not know.
    pub fn of_entry(entry: &CatalogueEntry) -> Option<Self> {
        Some(Self {
            format: crate::legacy::format_kind(&entry.format)?,
            path: entry.location.clone(),
            name: entry.name.trim().to_owned(),
        })
    }

    /// `true` when both name the same plug-in (paths compared with [`same_module_path`]).
    pub fn matches(&self, other: &Self) -> bool {
        self.format == other.format
            && self.name == other.name
            && same_module_path(&self.path, &other.path)
    }
}

/// The key of a module in [`HostingPolicy`]'s flag map: on Windows, where paths ignore case,
/// the path lower-cased with `/` as `\`; elsewhere the path as it is.
pub(crate) fn module_key(module: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(module.to_string_lossy().to_lowercase().replace('/', "\\"))
    } else {
        module.to_path_buf()
    }
}

/// `true` when two module paths (or identifiers) name the same file: ASCII case is ignored and,
/// on Windows, `/` and `\` are the same separator (a project may store `C:/X.vst3` where the
/// scan wrote `C:\X.vst3`).
pub fn same_module_path(a: &str, b: &str) -> bool {
    fn fold(c: u8) -> u8 {
        if cfg!(windows) && c == b'\\' {
            b'/'
        } else {
            c.to_ascii_lowercase()
        }
    }
    a.len() == b.len() && a.bytes().zip(b.bytes()).all(|(x, y)| fold(x) == fold(y))
}

/// File name of the persisted rules inside the user's `Settings` folder.
pub const SANDBOX_RULES_FILE: &str = "plugin_hosting.json";

/// The persisted per-plug-in hosting options (`Settings/plugin_hosting.json`):
///
/// ```json
/// { "version": 1,
///   "sandboxed": [ { "format": "VST3", "path": "C:\\...\\X.vst3", "name": "X" } ],
///   "one_block": [ { "format": "VST3", "path": "C:\\...\\Y.vst3", "name": "Y" } ],
///   "crashed": [ { "format": "CLAP", "path": "C:\\...\\Z.clap", "name": "" } ] }
/// ```
///
/// Unknown keys and entries of unknown formats are skipped on reading; a file without
/// `one_block` or `crashed` (written before those existed) has neither for any plug-in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxRules {
    /// The plug-ins that always run sandboxed.
    pub sandboxed: Vec<SandboxRule>,
    /// The plug-ins that, when they run sandboxed (by rule, crash or scan flag), use the
    /// one-block mode: one block of added latency, the plug-in's time off the audio thread.
    pub one_block: Vec<SandboxRule>,
    /// The plug-ins that crashed in process in an earlier session: they run sandboxed until the
    /// user turns them back ([`HostingPolicy::forget_crash`]). An empty name stands for every
    /// plug-in of the module (a crash while the module itself was loading or ending).
    pub crashed: Vec<SandboxRule>,
    /// The plug-ins that always run in process, whatever crash marks, scan flags or load times
    /// say (the user's per-plug-in choice; never on [`SandboxRules::sandboxed`] at once).
    pub in_process: Vec<SandboxRule>,
}

/// Parses one list of rules (`key`) of the settings file.
pub(crate) fn rule_list(value: &serde_json::Value, key: &str) -> Vec<SandboxRule> {
    value
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|item| {
                    let field = |key: &str| item.get(key)?.as_str().map(str::to_owned);
                    Some(SandboxRule {
                        format: crate::legacy::format_kind(&field("format")?)?,
                        // "file" is what an earlier settings page wrote.
                        path: field("path")
                            .filter(|p| !p.is_empty())
                            .or_else(|| field("file").filter(|p| !p.is_empty()))?,
                        // A whole-module crash mark has an empty name.
                        name: field("name").unwrap_or_default().trim().to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The JSON form of one list of rules.
pub(crate) fn rule_json(rules: &[SandboxRule]) -> Vec<serde_json::Value> {
    rules
        .iter()
        .map(|rule| {
            serde_json::json!({
                "format": crate::legacy::format_name(rule.format),
                "path": rule.path,
                "name": rule.name,
            })
        })
        .collect()
}

/// Puts `rule` on `list` (`on`) or takes it off; `true` when the list changed.
fn set_in(list: &mut Vec<SandboxRule>, rule: SandboxRule, on: bool) -> bool {
    let at = list.iter().position(|r| r.matches(&rule));
    match (at, on) {
        (None, true) => {
            list.push(rule);
            true
        }
        (Some(at), false) => {
            list.remove(at);
            true
        }
        _ => false,
    }
}

impl SandboxRules {
    /// Reads the JSON text; text that is no such file gives no rules.
    pub fn from_json(text: &str) -> Self {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return Self::default();
        };
        let named = |list: Vec<SandboxRule>| -> Vec<SandboxRule> {
            list.into_iter().filter(|r| !r.name.is_empty()).collect()
        };
        Self {
            sandboxed: named(rule_list(&value, "sandboxed")),
            one_block: named(rule_list(&value, "one_block")),
            crashed: rule_list(&value, "crashed"),
            in_process: named(rule_list(&value, "in_process")),
        }
    }

    /// The JSON text (pretty, stable order).
    pub fn to_json(&self) -> String {
        let value = serde_json::json!({
            "version": 1,
            "sandboxed": rule_json(&self.sandboxed),
            "one_block": rule_json(&self.one_block),
            "crashed": rule_json(&self.crashed),
            "in_process": rule_json(&self.in_process),
        });
        serde_json::to_string_pretty(&value).unwrap_or_default()
    }

    /// Reads the file; a missing or unreadable file gives no rules.
    pub fn load(file: &Path) -> Self {
        std::fs::read_to_string(file)
            .map(|text| Self::from_json(&text))
            .unwrap_or_default()
    }

    /// Writes the file atomically.
    ///
    /// # Errors
    /// The file could not be written.
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        crate::legacy::known_plugins::atomic_replace_text(file, &self.to_json(), false)
    }

    /// `true` when `rule` names a plug-in on the list.
    pub fn contains(&self, rule: &SandboxRule) -> bool {
        self.sandboxed.iter().any(|r| r.matches(rule))
    }

    /// Puts `rule` on the list (`sandboxed`) or takes it off. Returns `true` when the list
    /// changed.
    pub fn set(&mut self, rule: SandboxRule, sandboxed: bool) -> bool {
        let left = sandboxed && set_in(&mut self.in_process, rule.clone(), false);
        set_in(&mut self.sandboxed, rule, sandboxed) || left
    }

    /// `true` when `rule` names a plug-in the user keeps in process.
    pub fn in_process_for(&self, rule: &SandboxRule) -> bool {
        self.in_process.iter().any(|r| r.matches(rule))
    }

    /// Puts `rule` on the "run in process" list (`on`; it leaves the "run sandboxed" list) or
    /// takes it off. Returns `true` when the lists changed.
    pub fn set_in_process(&mut self, rule: SandboxRule, on: bool) -> bool {
        let left = on && set_in(&mut self.sandboxed, rule.clone(), false);
        set_in(&mut self.in_process, rule, on) || left
    }

    /// `true` when `rule` names a plug-in with the one-block option on.
    pub fn one_block_for(&self, rule: &SandboxRule) -> bool {
        self.one_block.iter().any(|r| r.matches(rule))
    }

    /// Turns the one-block option of a plug-in on or off. Returns `true` when the list changed.
    pub fn set_one_block(&mut self, rule: SandboxRule, on: bool) -> bool {
        set_in(&mut self.one_block, rule, on)
    }

    /// `true` when `rule` names a plug-in that crashed in an earlier session: a mark with its
    /// name, or a whole-module mark of its module.
    pub fn crashed_before(&self, rule: &SandboxRule) -> bool {
        self.crashed.iter().any(|r| {
            r.format == rule.format
                && same_module_path(&r.path, &rule.path)
                && (r.name.is_empty() || r.name == rule.name)
        })
    }

    /// Adds a crash mark (`on`) or removes the marks that name `rule`'s plug-in (with its name or
    /// for its whole module). Returns `true` when the list changed.
    pub fn set_crashed(&mut self, rule: SandboxRule, on: bool) -> bool {
        if on {
            if self.crashed_before(&rule) {
                return false;
            }
            self.crashed.push(rule);
            return true;
        }
        let before = self.crashed.len();
        self.crashed.retain(|r| {
            !(r.format == rule.format
                && same_module_path(&r.path, &rule.path)
                && (r.name.is_empty() || r.name == rule.name))
        });
        self.crashed.len() != before
    }
}

/// `true` when this build can host sandboxed instances.
pub const SANDBOX_AVAILABLE: bool = cfg!(all(windows, feature = "sandbox"));

/// Session-wide hosting rules (main thread). Crash marks of this session are kept here; crashes
/// in process are also persisted with the user's rules ([`SandboxRules::crashed`]). Scan flags
/// come from the scanner results or the persisted catalogue each session.
#[derive(Debug, Clone)]
pub struct HostingPolicy {
    sandbox_available: bool,
    crashed: HashSet<PluginKey>,
    /// Flagged modules (keyed by [`module_key`]) and the scan status that flagged them.
    flagged: HashMap<PathBuf, ScanStatus>,
    /// Modules whose scan measured a slow load ([`SLOW_LOAD_SANDBOX`]), keyed by [`module_key`].
    slow: HashSet<PathBuf>,
    /// The user's per-plug-in rules.
    rules: SandboxRules,
}

impl Default for HostingPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl HostingPolicy {
    /// An empty policy for this build ([`SANDBOX_AVAILABLE`]).
    pub fn new() -> Self {
        Self::with_sandbox(SANDBOX_AVAILABLE)
    }

    /// An empty policy with sandbox availability given explicitly (tests, other builds).
    pub fn with_sandbox(sandbox_available: bool) -> Self {
        Self {
            sandbox_available,
            crashed: HashSet::new(),
            flagged: HashMap::new(),
            slow: HashSet::new(),
            rules: SandboxRules::default(),
        }
    }

    /// The same policy with the user's per-plug-in rules (read at start-up from
    /// [`SANDBOX_RULES_FILE`]).
    #[must_use]
    pub fn with_rules(mut self, rules: SandboxRules) -> Self {
        self.rules = rules;
        self
    }

    /// The user's per-plug-in rules (to save them after [`HostingPolicy::set_rule`]).
    pub fn rules(&self) -> &SandboxRules {
        &self.rules
    }

    /// Sets or clears the "run sandboxed" rule of one plug-in; it applies from the next load.
    /// Returns `true` when the rules changed (save them then).
    pub fn set_rule(&mut self, rule: SandboxRule, sandboxed: bool) -> bool {
        self.rules.set(rule, sandboxed)
    }

    /// Sets or clears the "run in process" rule of one plug-in (it then runs in process even
    /// when it crashed, the scan flagged it or it loads slowly); it applies from the next load.
    /// Returns `true` when the rules changed (save them then).
    pub fn set_in_process_rule(&mut self, rule: SandboxRule, on: bool) -> bool {
        self.rules.set_in_process(rule, on)
    }

    /// `true` when the user's rule keeps `descriptor` in process.
    pub fn in_process_rule_applies(&self, descriptor: &PluginDescriptor) -> bool {
        self.rules.in_process_for(&SandboxRule::of(descriptor))
    }

    /// Takes the module load times of the scan cache: every module that loaded in
    /// [`SLOW_LOAD_SANDBOX`] or longer runs sandboxed from its next load. Call it at start-up
    /// and after each scan.
    pub fn note_scan_cache(&mut self, cache: &crate::scan::ScanCache) {
        for (module, _) in cache.slow_loaders(SLOW_LOAD_SANDBOX) {
            self.slow.insert(module_key(Path::new(module)));
        }
    }

    /// Takes one in-process creation the application timed: at [`SLOW_CREATE_SANDBOX`] or
    /// longer the module runs sandboxed from its next load. `true` when that newly marked it
    /// (the caller then records it with [`record_slow_creation`], so the next run knows).
    pub fn note_load_time(&mut self, module: &Path, load: Duration) -> bool {
        load >= SLOW_CREATE_SANDBOX && self.slow.insert(module_key(module))
    }

    /// Takes the slow-creation list `file` ([`SLOW_CREATIONS_FILE`]): every module in it runs
    /// sandboxed. Call it with [`Self::note_scan_cache`] whenever the policy is rebuilt.
    pub fn note_slow_creations(&mut self, file: &Path) {
        for (_, module) in read_slow_creations(file) {
            self.slow.insert(module_key(&module));
        }
    }

    /// `true` when `module` is known to load slowly.
    pub fn slow_loader(&self, module: &Path) -> bool {
        self.slow.contains(&module_key(module))
    }

    /// Sets or clears the one-block option of one plug-in; it applies from the next open of
    /// that plug-in (an open instance keeps its mode). Returns `true` when the rules changed
    /// (save them then).
    pub fn set_one_block_rule(&mut self, rule: SandboxRule, on: bool) -> bool {
        self.rules.set_one_block(rule, on)
    }

    /// `true` when `descriptor` has the one-block option on (used when it runs sandboxed).
    pub fn one_block_applies(&self, descriptor: &PluginDescriptor) -> bool {
        self.rules.one_block_for(&SandboxRule::of(descriptor))
    }

    /// `true` when the user's rule sends `descriptor` to the sandbox.
    pub fn rule_applies(&self, descriptor: &PluginDescriptor) -> bool {
        self.rules.contains(&SandboxRule::of(descriptor))
    }

    /// Takes the catalogue's verdicts at start-up: every quarantined id and every "sandbox
    /// only" module ([`crate::legacy::known_plugins::PluginCatalogue::sandbox_only`]) is
    /// flagged.
    pub fn note_catalogue(&mut self, list: &crate::legacy::known_plugins::PluginCatalogue) {
        for module in list.blocked().iter().chain(list.sandbox_only()) {
            self.flag_quarantined(module.as_str());
        }
    }

    /// Whether sandboxed decisions are honoured.
    pub fn sandbox_available(&self) -> bool {
        self.sandbox_available
    }

    /// Records a crash of `key` (an instance raised [`crate::HostEvent::Crashed`] or reported
    /// `is_crashed`). Returns `true` the first time in this session.
    pub fn mark_crashed(&mut self, key: PluginKey) -> bool {
        self.crashed.insert(key)
    }

    /// `true` when `key` crashed in this session.
    pub fn crashed(&self, key: &PluginKey) -> bool {
        self.crashed.contains(key)
    }

    /// Records a crash of an in-process instance of `descriptor`: for this session
    /// ([`HostingPolicy::mark_crashed`]) and for the next ones ([`SandboxRules::crashed`]).
    /// Returns `true` when the persisted rules changed (save them then).
    pub fn note_crash(&mut self, descriptor: &PluginDescriptor) -> bool {
        self.crashed.insert(PluginKey::of(descriptor));
        self.rules.set_crashed(SandboxRule::of(descriptor), true)
    }

    /// Records crashes found at start-up ([`crate::crash_marker::take_previous`]): each plug-in
    /// (or whole module, empty name) runs sandboxed from now on. Returns `true` when the
    /// persisted rules changed (save them then).
    pub fn note_previous_crashes(&mut self, crashes: &[SandboxRule]) -> bool {
        let mut changed = false;
        for rule in crashes {
            changed |= self.rules.set_crashed(rule.clone(), true);
        }
        changed
    }

    /// `true` when `descriptor` crashed in process in an earlier session.
    pub fn crashed_earlier(&self, descriptor: &PluginDescriptor) -> bool {
        self.rules.crashed_before(&SandboxRule::of(descriptor))
    }

    /// The user turns a plug-in back to in process: its crash marks (this session's and the
    /// persisted ones) go. Returns `true` when the persisted rules changed (save them then).
    pub fn forget_crash(&mut self, descriptor: &PluginDescriptor) -> bool {
        self.crashed.remove(&PluginKey::of(descriptor));
        self.rules.set_crashed(SandboxRule::of(descriptor), false)
    }

    /// Takes the scanner's verdict on `module`: a quarantine (crash) or a failure flags it; a
    /// later valid scan clears a failure flag (a module that was only slow) but not a
    /// quarantine.
    pub fn note_scan(&mut self, module: &Path, outcome: &ScanOutcome) {
        if outcome.is_sandbox_only() {
            // It crashed the scan; the listing came from a sandboxed rescan.
            self.flag_quarantined(module);
            return;
        }
        match outcome.status {
            ScanStatus::Crashed | ScanStatus::Failed | ScanStatus::TimedOut => {
                let status = if outcome.blacklist {
                    ScanStatus::Crashed
                } else {
                    outcome.status
                };
                let entry = self.flagged.entry(module_key(module)).or_insert(status);
                if status == ScanStatus::Crashed {
                    *entry = ScanStatus::Crashed;
                }
            }
            ScanStatus::Valid
                if self
                    .flagged
                    .get(&module_key(module))
                    .is_some_and(|s| *s != ScanStatus::Crashed) =>
            {
                self.flagged.remove(&module_key(module));
            }
            _ => {}
        }
    }

    /// Flags `module` as quarantined (e.g. from the catalogue's blacklist at startup).
    pub fn flag_quarantined(&mut self, module: impl Into<PathBuf>) {
        self.flagged
            .insert(module_key(&module.into()), ScanStatus::Crashed);
    }

    /// The scan status that flagged `module`, if any (the same module however its path is
    /// cased or separated on Windows).
    pub fn flagged(&self, module: &Path) -> Option<ScanStatus> {
        self.flagged.get(&module_key(module)).copied()
    }

    /// Where an instance of `descriptor` runs, given the user's persisted choice for this
    /// instance (`None`: no choice). A provisional descriptor (empty id, nothing of the module
    /// loaded) is enough: the per-plug-in rule and the scan flags go by module path and name.
    pub fn decide(
        &self,
        descriptor: &PluginDescriptor,
        user_choice: Option<Hosting>,
    ) -> HostingDecision {
        let (hosting, reason) = if let Some(choice) = user_choice {
            (choice, HostingReason::UserChoice)
        } else if self.rule_applies(descriptor) {
            (Hosting::Sandboxed, HostingReason::PluginRule)
        } else if self.in_process_rule_applies(descriptor) {
            (Hosting::InProcess, HostingReason::InProcessRule)
        } else if self.crashed(&PluginKey::of(descriptor)) {
            (Hosting::Sandboxed, HostingReason::CrashedThisSession)
        } else if self.crashed_earlier(descriptor) {
            (Hosting::Sandboxed, HostingReason::CrashedEarlier)
        } else if self.flagged(&descriptor.path).is_some() {
            (Hosting::Sandboxed, HostingReason::ScanFlagged)
        } else if self.slow_loader(&descriptor.path) {
            (Hosting::Sandboxed, HostingReason::SlowLoader)
        } else {
            (Hosting::InProcess, HostingReason::Default)
        };
        let fallback = hosting == Hosting::Sandboxed && !self.sandbox_available;
        let hosting = if fallback {
            Hosting::InProcess
        } else {
            hosting
        };
        HostingDecision {
            hosting,
            reason,
            fallback,
            one_block: hosting == Hosting::Sandboxed && self.one_block_applies(descriptor),
        }
    }
}

/// Settings for sandboxed instances.
#[derive(Debug, Clone, Default)]
pub struct SandboxSetup {
    /// The sandbox executable (an application binary that calls `sandbox::run_sandbox` when
    /// started with `sandbox::SANDBOX_FLAG`). `None` disables the sandbox.
    pub worker: Option<PathBuf>,
    /// The list of slow creations ([`slow_creations_file`]): a plug-in listed there gets more
    /// time while it loads ([`crate::load_limits`]). `None`: its module's size alone counts.
    pub slow_creations_file: Option<PathBuf>,
}

/// Names the folder (the user root's `Logs`) where a line is appended to `sandbox.log` each
/// time a sandbox process ends other than by a clean close: killed by the host and why, ended
/// by an exception (its code), or exited with a code. `None` stops it. Nothing happens in a
/// build without the sandbox.
pub fn set_sandbox_exit_log_folder(folder: Option<std::path::PathBuf>) {
    #[cfg(all(windows, feature = "sandbox"))]
    crate::sandbox::set_exit_log_folder(folder);
    #[cfg(not(all(windows, feature = "sandbox")))]
    let _ = folder;
}

/// Ends and joins the crate's process-wide helper threads (CLAP preset discovery, the spare
/// sandbox workers' starters, the sandbox opens and closes still running) and ends every
/// sandbox process left: the spares (also those a project still loading reserved) and any whose
/// close outlived the wait. Call once when the application exits, after the last plug-in
/// instance is gone. Waits at most [`SHUTDOWN_JOIN_LIMIT`] for the sandbox threads; one stuck in
/// a plug-in is left to the process exit. Threads that belong to an instance or a scan are
/// joined by their owners.
pub fn shutdown_background_threads() {
    crate::clap::shutdown_preset_discovery();
    crate::fonts_ahead::stop();
    #[cfg(all(windows, feature = "sandbox"))]
    {
        crate::sandbox::set_spare_workers(0);
        crate::sandbox::join_background_threads(SHUTDOWN_JOIN_LIMIT);
        crate::sandbox::end_all_workers();
    }
}

/// The longest [`shutdown_background_threads`] waits for sandbox opens and closes: a close asks
/// the sandbox to exit and kills it after about 4 s.
pub const SHUTDOWN_JOIN_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Sandbox processes kept started ahead while this lives; see [`reserve_sandbox_workers`].
#[derive(Debug)]
pub struct SandboxWorkers {
    #[cfg(all(windows, feature = "sandbox"))]
    _reservation: Option<crate::sandbox::SpareReservation>,
}

/// Starts up to `count` sandbox processes ahead (at most 4) and keeps that many ready until the
/// returned value is dropped. A project open that will instantiate several sandboxed plug-ins
/// calls this first, with the number of those plug-ins, and drops the value when it is done:
/// each instantiate then takes a waiting process instead of starting its own. Does nothing
/// without a worker or without sandbox support.
#[must_use = "the processes are only kept while the value lives"]
pub fn reserve_sandbox_workers(setup: &SandboxSetup, count: usize) -> SandboxWorkers {
    #[cfg(all(windows, feature = "sandbox"))]
    {
        SandboxWorkers {
            _reservation: setup.worker.as_ref().map(|worker| {
                crate::sandbox::reserve_spare_workers(
                    &crate::sandbox::SandboxConfig::new(worker),
                    count,
                )
            }),
        }
    }
    #[cfg(not(all(windows, feature = "sandbox")))]
    {
        let _ = (setup, count);
        SandboxWorkers {}
    }
}

/// Prefix of a [`legacy_open_id`].
const LEGACY_ID_PREFIX: &str = "legacy:";

/// A descriptor id that names a catalogue or project entry instead of a class: a sandboxed open
/// with it resolves the class inside the sandbox process (VST3 with the rule of
/// [`Vst3Format::descriptor_for_legacy`], CLAP with
/// [`ClapFormat::descriptor_for_legacy`]), so the application process loads nothing of a
/// module whose class it could not name without loading it.
#[must_use]
pub fn legacy_open_id(entry: &CatalogueEntry) -> String {
    format!(
        "{LEGACY_ID_PREFIX}{}:{}:{}",
        entry.class_uid, entry.older_uid, entry.name
    )
}

/// The entry a [`legacy_open_id`] names (name, `uniqueId`, `uid` and `path`), `None`
/// for a class id.
#[cfg(any(test, all(windows, feature = "sandbox")))]
pub(crate) fn parse_legacy_open_id(id: &str, path: &Path) -> Option<CatalogueEntry> {
    let mut parts = id.strip_prefix(LEGACY_ID_PREFIX)?.splitn(3, ':');
    let unique_id = parts.next()?.parse().ok()?;
    let uid = parts.next()?.parse().ok()?;
    let name = parts.next()?.to_owned();
    Some(CatalogueEntry {
        name,
        class_uid: unique_id,
        older_uid: uid,
        location: path.to_string_lossy().into_owned(),
        ..CatalogueEntry::default()
    })
}

/// Instantiates `descriptor` where `hosting` says (main thread). A sandboxed request without a
/// worker or without sandbox support is an error, so callers apply [`HostingPolicy::decide`]
/// (which already falls back) first. In the application process only VST3 and CLAP: an LV2 or AU
/// descriptor answers [`PluginError::Unsupported`], its format type creates it.
pub fn instantiate(
    descriptor: &PluginDescriptor,
    config: &InstantiateConfig,
    hosting: Hosting,
    setup: &SandboxSetup,
) -> Result<PluginInstance, PluginError> {
    match hosting {
        Hosting::InProcess => match descriptor.format {
            PluginFormatKind::Vst3 => Vst3Format::new().instantiate(descriptor, config),
            PluginFormatKind::Clap => ClapFormat::new().instantiate(descriptor, config),
            _ => Err(PluginError::Unsupported),
        },
        Hosting::Sandboxed => instantiate_sandboxed(descriptor, config, setup, false),
    }
}

/// [`instantiate`] where `decision` says, in its latency mode: a sandboxed instance with
/// [`HostingDecision::one_block`] runs in one-block mode and reports one block of extra
/// latency (`Processor::latency_frames`) once prepared for realtime.
///
/// # Errors
/// As [`instantiate`].
pub fn instantiate_decided(
    descriptor: &PluginDescriptor,
    config: &InstantiateConfig,
    decision: &HostingDecision,
    setup: &SandboxSetup,
) -> Result<PluginInstance, PluginError> {
    match decision.hosting {
        Hosting::InProcess => instantiate(descriptor, config, Hosting::InProcess, setup),
        Hosting::Sandboxed => instantiate_sandboxed(descriptor, config, setup, decision.one_block),
    }
}

/// Where a sandboxed open is ([`PendingInstance::progress`]): the sandbox's last reported load
/// step (`None` before the first, e.g. while its process starts) and the times so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenProgress {
    /// The load step in progress (e.g. "component create").
    pub step: Option<String>,
    /// Since the open began.
    pub elapsed: std::time::Duration,
    /// Since the current step began (zero without one).
    pub in_step: std::time::Duration,
}

/// A sandboxed instance being opened off the calling thread ([`begin_sandboxed`]).
#[derive(Debug)]
pub struct PendingInstance {
    #[cfg(all(windows, feature = "sandbox"))]
    open: crate::sandbox::PendingOpen,
}

impl PendingInstance {
    /// The open ended; [`Self::try_finish`] has the instance or the error.
    #[must_use]
    pub fn is_done(&self) -> bool {
        #[cfg(all(windows, feature = "sandbox"))]
        {
            self.open.is_done()
        }
        #[cfg(not(all(windows, feature = "sandbox")))]
        {
            true
        }
    }

    /// Where the open is, for showing it while it lasts (no step without the sandbox).
    #[must_use]
    pub fn progress(&self) -> OpenProgress {
        #[cfg(all(windows, feature = "sandbox"))]
        {
            self.open.progress()
        }
        #[cfg(not(all(windows, feature = "sandbox")))]
        {
            OpenProgress::default()
        }
    }

    /// The instance once the open ended (`None` before). Plug-in main thread.
    pub fn try_finish(&mut self) -> Option<Result<PluginInstance, PluginError>> {
        #[cfg(all(windows, feature = "sandbox"))]
        {
            self.open.try_finish()
        }
        #[cfg(not(all(windows, feature = "sandbox")))]
        {
            Some(Err(PluginError::Unsupported))
        }
    }
}

/// Starts [`instantiate`] with [`Hosting::Sandboxed`] on a background thread: the sandbox
/// process opens the plug-in while the caller goes on, and `on_done` runs (on that thread)
/// when the open ended. Dropping the [`PendingInstance`] first ends a started sandbox.
/// `Unsupported` without the sandbox (feature off, other platforms, no worker).
pub fn begin_sandboxed(
    descriptor: &PluginDescriptor,
    config: &InstantiateConfig,
    setup: &SandboxSetup,
    on_done: Box<dyn FnOnce() + Send>,
) -> Result<PendingInstance, PluginError> {
    begin_sandboxed_mode(descriptor, config, setup, false, on_done)
}

/// [`begin_sandboxed`] in the latency mode of `decision` ([`HostingDecision::one_block`]).
///
/// # Errors
/// As [`begin_sandboxed`].
pub fn begin_sandboxed_decided(
    descriptor: &PluginDescriptor,
    config: &InstantiateConfig,
    decision: &HostingDecision,
    setup: &SandboxSetup,
    on_done: Box<dyn FnOnce() + Send>,
) -> Result<PendingInstance, PluginError> {
    begin_sandboxed_mode(descriptor, config, setup, decision.one_block, on_done)
}

fn begin_sandboxed_mode(
    descriptor: &PluginDescriptor,
    config: &InstantiateConfig,
    setup: &SandboxSetup,
    one_block: bool,
    on_done: Box<dyn FnOnce() + Send>,
) -> Result<PendingInstance, PluginError> {
    #[cfg(all(windows, feature = "sandbox"))]
    {
        let open = crate::sandbox::SandboxedFormat::new(
            descriptor.format,
            sandbox_config(setup, one_block)?,
        )
        .open_in_background(descriptor, config, on_done)?;
        Ok(PendingInstance { open })
    }
    #[cfg(not(all(windows, feature = "sandbox")))]
    {
        let _ = (descriptor, config, setup, one_block, on_done);
        Err(PluginError::Unsupported)
    }
}

/// The sandbox settings of `setup` in the given latency mode: the application's, with more time
/// for a plug-in that loads ([`crate::load_limits`]).
#[cfg(all(windows, feature = "sandbox"))]
pub(crate) fn sandbox_config(
    setup: &SandboxSetup,
    one_block: bool,
) -> Result<crate::sandbox::SandboxConfig, PluginError> {
    let worker = setup.worker.as_ref().ok_or(PluginError::Unsupported)?;
    let mut config = crate::sandbox::SandboxConfig::new(worker);
    config.load_limits = Some(crate::load_limits::LoadLimits {
        slow_creations_file: setup.slow_creations_file.clone(),
        ..crate::load_limits::LoadLimits::default()
    });
    if one_block {
        config.latency = crate::sandbox::SandboxLatency::OneBlock;
    }
    Ok(config)
}

#[cfg(all(windows, feature = "sandbox"))]
fn instantiate_sandboxed(
    descriptor: &PluginDescriptor,
    config: &InstantiateConfig,
    setup: &SandboxSetup,
    one_block: bool,
) -> Result<PluginInstance, PluginError> {
    crate::sandbox::SandboxedFormat::new(descriptor.format, sandbox_config(setup, one_block)?)
        .instantiate(descriptor, config)
}

#[cfg(not(all(windows, feature = "sandbox")))]
fn instantiate_sandboxed(
    _descriptor: &PluginDescriptor,
    _config: &InstantiateConfig,
    _setup: &SandboxSetup,
    _one_block: bool,
) -> Result<PluginInstance, PluginError> {
    Err(PluginError::Unsupported)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hyperion_core::BusLayout;

    use super::*;
    use crate::PluginCategory;

    /// An in-process creation timed at 1.5 s or longer sandboxes its module from the next
    /// load; the list file remembers it for the next run, once per module, and a faster
    /// creation is not listed. The user's "run in process" rule still wins.
    #[test]
    fn a_creation_timed_past_the_limit_is_sandboxed_now_and_in_the_next_run() {
        let dir = std::env::temp_dir().join(format!("hyp-slow-create-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = slow_creations_file(&dir.join("sandbox_rules.json"));
        assert_eq!(file.file_name().unwrap(), SLOW_CREATIONS_FILE);
        let slow = Path::new("C:/VST3/Slow.vst3");
        let quick = Path::new("C:/VST3/Quick.vst3");

        let mut policy = HostingPolicy::with_sandbox(true);
        assert!(!policy.note_load_time(quick, Duration::from_millis(1400)));
        assert!(!policy.slow_loader(quick));
        assert!(policy.note_load_time(slow, Duration::from_millis(1900)));
        assert!(policy.slow_loader(slow));

        assert!(!record_slow_creation(&file, quick, Duration::from_millis(1400)).unwrap());
        assert!(record_slow_creation(&file, slow, Duration::from_millis(1900)).unwrap());
        assert!(!record_slow_creation(&file, slow, Duration::from_millis(2500)).unwrap());
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");

        // The next run: a policy rebuilt from the file sandboxes it before any creation.
        let mut next = HostingPolicy::with_sandbox(true);
        next.note_slow_creations(&file);
        assert!(next.slow_loader(slow));
        assert!(!next.slow_loader(quick));
        // A missing file lists nothing.
        let mut empty = HostingPolicy::with_sandbox(true);
        empty.note_slow_creations(&dir.join("missing.txt"));
        assert!(!empty.slow_loader(slow));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The application's sandboxes give a loading plug-in more time, also with the slow
    /// creations it recorded.
    #[cfg(all(windows, feature = "sandbox"))]
    #[test]
    fn the_applications_sandboxes_wait_for_a_loading_plugin() {
        let setup = SandboxSetup {
            worker: Some("worker.exe".into()),
            slow_creations_file: Some("slow.txt".into()),
        };
        for one_block in [false, true] {
            let limits = sandbox_config(&setup, one_block)
                .unwrap()
                .load_limits
                .unwrap();
            assert_eq!(limits.base, crate::load_limits::LOAD_HANG_BASE);
            assert_eq!(limits.slow_creations_file, setup.slow_creations_file);
        }
    }

    #[test]
    fn a_legacy_open_id_round_trips_the_entry() {
        let entry = CatalogueEntry {
            name: "Name: with colons".into(),
            class_uid: -12,
            older_uid: 34,
            ..CatalogueEntry::default()
        };
        let id = legacy_open_id(&entry);
        let parsed = parse_legacy_open_id(&id, Path::new("C:/x/A.vst3")).unwrap();
        assert_eq!(parsed.name, entry.name);
        assert_eq!((parsed.class_uid, parsed.older_uid), (-12, 34));
        assert_eq!(parsed.location, "C:/x/A.vst3");
        assert!(parse_legacy_open_id("56534558667350736572756D20320000", Path::new("x")).is_none());
        assert!(parse_legacy_open_id("legacy:x:1:n", Path::new("x")).is_none());
    }

    fn descriptor(id: &str, path: &str) -> PluginDescriptor {
        PluginDescriptor {
            format: PluginFormatKind::Clap,
            id: id.to_owned(),
            name: id.to_owned(),
            vendor: String::new(),
            version: String::new(),
            category: PluginCategory::Effect,
            sub_categories: Vec::new(),
            path: PathBuf::from(path),
            layout: BusLayout::stereo_effect(),
            has_editor: false,
            sdk_version: String::new(),
        }
    }

    fn outcome(status: ScanStatus, blacklist: bool) -> ScanOutcome {
        ScanOutcome {
            status,
            types: Vec::new(),
            blacklist,
            detail: String::new(),
            duration: Duration::ZERO,
            exit_code: None,
        }
    }

    fn decide(
        policy: &HostingPolicy,
        d: &PluginDescriptor,
        choice: Option<Hosting>,
    ) -> (Hosting, HostingReason) {
        let decision = policy.decide(d, choice);
        (decision.hosting, decision.reason)
    }

    #[test]
    fn text_round_trips() {
        for h in [Hosting::InProcess, Hosting::Sandboxed] {
            assert_eq!(Hosting::parse(h.as_str()), Some(h));
        }
        assert_eq!(Hosting::parse("elsewhere"), None);
    }

    #[test]
    fn rules_apply_in_k8_order() {
        let mut policy = HostingPolicy::with_sandbox(true);
        let a = descriptor("a", "/m/a.clap");
        assert_eq!(
            decide(&policy, &a, None),
            (Hosting::InProcess, HostingReason::Default)
        );

        policy.note_scan(
            Path::new("/m/a.clap"),
            &outcome(ScanStatus::TimedOut, false),
        );
        assert_eq!(
            decide(&policy, &a, None),
            (Hosting::Sandboxed, HostingReason::ScanFlagged)
        );

        assert!(policy.mark_crashed(PluginKey::of(&a)));
        assert!(!policy.mark_crashed(PluginKey::of(&a)), "reported once");
        assert_eq!(
            decide(&policy, &a, None),
            (Hosting::Sandboxed, HostingReason::CrashedThisSession)
        );

        // Reverting the automatic sandbox is a user choice and wins.
        assert_eq!(
            decide(&policy, &a, Some(Hosting::InProcess)),
            (Hosting::InProcess, HostingReason::UserChoice)
        );
        let b = descriptor("b", "/m/b.clap");
        assert_eq!(
            decide(&policy, &b, Some(Hosting::Sandboxed)),
            (Hosting::Sandboxed, HostingReason::UserChoice)
        );
    }

    #[test]
    fn valid_rescan_clears_a_failure_but_not_a_quarantine() {
        let mut policy = HostingPolicy::with_sandbox(true);
        let slow = Path::new("/m/slow.vst3");
        policy.note_scan(slow, &outcome(ScanStatus::TimedOut, false));
        policy.note_scan(slow, &outcome(ScanStatus::Valid, false));
        assert_eq!(policy.flagged(slow), None, "only slow");

        let bad = Path::new("/m/bad.vst3");
        policy.note_scan(bad, &outcome(ScanStatus::Crashed, true));
        policy.note_scan(bad, &outcome(ScanStatus::Valid, false));
        assert_eq!(policy.flagged(bad), Some(ScanStatus::Crashed));

        let failed = Path::new("/m/failed.vst3");
        policy.note_scan(failed, &outcome(ScanStatus::Failed, false));
        policy.note_scan(failed, &outcome(ScanStatus::Crashed, true));
        assert_eq!(
            policy.flagged(failed),
            Some(ScanStatus::Crashed),
            "escalates"
        );

        // Neither an unloadable module nor a cancelled scan is a sandbox reason.
        let other = Path::new("/m/other.vst3");
        policy.note_scan(other, &outcome(ScanStatus::MissingDependency, false));
        policy.note_scan(other, &outcome(ScanStatus::Cancelled, false));
        assert_eq!(policy.flagged(other), None);

        policy.flag_quarantined("/m/listed.vst3");
        assert_eq!(
            policy.flagged(Path::new("/m/listed.vst3")),
            Some(ScanStatus::Crashed)
        );
    }

    #[test]
    fn a_slow_loader_from_the_scan_cache_runs_sandboxed_unless_the_user_says_otherwise() {
        use crate::scan::{FileStamp, ScanCache};
        let slow = descriptor("k", "C:/VST3/Slow.vst3");
        let fast = descriptor("f", "C:/VST3/Fast.vst3");
        let mut cache = ScanCache::default();
        let stamp = FileStamp {
            size: 1,
            modified_ms: 1,
        };
        for (d, load) in [(&slow, 24_310), (&fast, 9_999)] {
            let entry = CatalogueEntry {
                name: d.name.clone(),
                location: d.path.to_string_lossy().into_owned(),
                format: "VST3".to_owned(),
                ..CatalogueEntry::default()
            };
            cache.store(&d.path, PluginFormatKind::Vst3, stamp, true, &[entry]);
            cache.set_load_time(&d.path, PluginFormatKind::Vst3, Duration::from_millis(load));
        }
        let mut policy = HostingPolicy::with_sandbox(true);
        policy.note_scan_cache(&cache);
        assert_eq!(
            decide(&policy, &slow, None),
            (Hosting::Sandboxed, HostingReason::SlowLoader)
        );
        assert_eq!(HostingReason::SlowLoader.label(), "sandboxed: slow to load");
        assert_eq!(
            decide(&policy, &fast, None),
            (Hosting::InProcess, HostingReason::Default),
            "under the threshold"
        );
        // The slot's own choice (saved with the project) wins.
        assert_eq!(
            decide(&policy, &slow, Some(Hosting::InProcess)),
            (Hosting::InProcess, HostingReason::UserChoice)
        );
        // So does the per-plug-in "run in process" rule, over a crash mark as well.
        let rule = SandboxRule::of(&slow);
        assert!(policy.note_crash(&slow));
        assert!(policy.set_in_process_rule(rule.clone(), true));
        assert_eq!(
            decide(&policy, &slow, None),
            (Hosting::InProcess, HostingReason::InProcessRule)
        );
        // The two per-plug-in rules exclude each other; the latest wins.
        assert!(policy.set_rule(rule.clone(), true));
        assert!(!policy.in_process_rule_applies(&slow));
        assert_eq!(policy.decide(&slow, None).reason, HostingReason::PluginRule);
        assert!(policy.set_in_process_rule(rule.clone(), true));
        assert!(!policy.rule_applies(&slow));
        // The one-block option still applies when it runs sandboxed.
        assert!(policy.set_in_process_rule(rule.clone(), false));
        assert!(policy.forget_crash(&slow));
        assert!(policy.set_one_block_rule(rule, true));
        let decision = policy.decide(&slow, None);
        assert_eq!(decision.reason, HostingReason::SlowLoader);
        assert!(decision.one_block);
        // A load the application timed counts too; the rules survive their file.
        let mut other = HostingPolicy::with_sandbox(true);
        assert!(other.note_load_time(&fast.path, Duration::from_secs(12)));
        assert!(
            !other.note_load_time(&fast.path, Duration::from_secs(12)),
            "marked once"
        );
        assert!(other.slow_loader(&fast.path));
        // Windows paths compare without case.
        #[cfg(windows)]
        assert!(other.slow_loader(Path::new("c:/vst3/fast.vst3")));
        let mut rules = SandboxRules::default();
        rules.set_in_process(SandboxRule::of(&fast), true);
        assert_eq!(SandboxRules::from_json(&rules.to_json()), rules);
    }

    #[test]
    fn the_per_plugin_rule_sits_between_the_instance_choice_and_the_crash_marks() {
        let a = descriptor("a", "C:/M/A.clap");
        let mut policy = HostingPolicy::with_sandbox(true);
        let rule = SandboxRule::of(&a);
        assert!(policy.set_rule(rule.clone(), true));
        assert!(!policy.set_rule(rule.clone(), true), "already there");
        assert!(policy.rule_applies(&a));
        assert_eq!(
            decide(&policy, &a, None),
            (Hosting::Sandboxed, HostingReason::PluginRule)
        );
        // The instance choice still wins.
        assert_eq!(
            decide(&policy, &a, Some(Hosting::InProcess)),
            (Hosting::InProcess, HostingReason::UserChoice)
        );
        // A provisional descriptor (no class id, other path case) matches too.
        let mut provisional = descriptor("", "c:/m/a.clap");
        provisional.name = " a ".to_owned();
        assert!(policy.rule_applies(&provisional));
        // Another plug-in of the same module does not.
        assert!(!policy.rule_applies(&descriptor("b", "C:/M/A.clap")));
        assert!(policy.set_rule(rule, false));
        assert_eq!(
            decide(&policy, &a, None),
            (Hosting::InProcess, HostingReason::Default)
        );
    }

    #[test]
    fn rules_round_trip_through_json_and_skip_what_they_cannot_read() {
        let mut rules = SandboxRules::default();
        rules.set(SandboxRule::of(&descriptor("a", "C:\\M\\A.clap")), true);
        let entry = CatalogueEntry {
            name: "Space".into(),
            format: "VST3".into(),
            location: "C:\\VST3\\Space.vst3".into(),
            ..CatalogueEntry::default()
        };
        rules.set(SandboxRule::of_entry(&entry).unwrap(), true);
        let text = rules.to_json();
        assert_eq!(SandboxRules::from_json(&text), rules);
        assert!(text.contains("\"version\": 1"));
        let odd = r#"{"version":1,"extra":2,"sandboxed":[
            {"format":"VST3","path":"C:/x.vst3","name":"X"},
            {"format":"AU","path":"C:/y","name":"Y"},
            {"format":"CLAP","name":"no path"}]}"#;
        assert_eq!(SandboxRules::from_json(odd).sandboxed.len(), 1);
    }

    #[test]
    fn the_one_block_option_is_off_by_default_and_applies_only_sandboxed() {
        let a = descriptor("a", "C:/M/A.clap");
        // A file written before the option existed: off.
        let old =
            r#"{"version":1,"sandboxed":[{"format":"CLAP","path":"C:/M/A.clap","name":"a"}]}"#;
        let mut policy = HostingPolicy::with_sandbox(true).with_rules(SandboxRules::from_json(old));
        assert!(!policy.one_block_applies(&a));
        assert!(!policy.decide(&a, None).one_block);
        assert!(policy.set_one_block_rule(SandboxRule::of(&a), true));
        assert!(
            !policy.set_one_block_rule(SandboxRule::of(&a), true),
            "already on"
        );
        let decision = policy.decide(&a, None);
        assert_eq!(decision.hosting, Hosting::Sandboxed);
        assert!(decision.one_block);
        // In process (the user's instance choice) there is no one-block mode.
        assert!(!policy.decide(&a, Some(Hosting::InProcess)).one_block);
        // Nor when the sandbox is unavailable and the decision falls back.
        let fallback = HostingPolicy::with_sandbox(false).with_rules(policy.rules().clone());
        let decision = fallback.decide(&a, None);
        assert!(decision.fallback && !decision.one_block);
        // Without a sandbox rule it still applies to a crash-sandboxed instance.
        policy.set_rule(SandboxRule::of(&a), false);
        assert!(!policy.decide(&a, None).one_block);
        policy.mark_crashed(PluginKey::of(&a));
        assert!(policy.decide(&a, None).one_block);
        // The option survives the file.
        let text = policy.rules().to_json();
        assert!(text.contains("\"one_block\""));
        let back = SandboxRules::from_json(&text);
        assert_eq!(&back, policy.rules());
        assert!(back.sandboxed.is_empty() && back.one_block.len() == 1);
        assert!(policy.set_one_block_rule(SandboxRule::of(&a), false));
        assert!(!policy.decide(&a, None).one_block);
    }

    #[test]
    fn flags_find_a_module_however_its_path_is_cased() {
        let mut policy = HostingPolicy::with_sandbox(true);
        policy.flag_quarantined(r"C:\VST3\X.vst3");
        let other = Path::new(r"c:/vst3/x.VST3");
        let expected = cfg!(windows).then_some(ScanStatus::Crashed);
        assert_eq!(policy.flagged(other), expected);
        // A later valid scan under another spelling clears a failure, not a quarantine.
        policy.note_scan(
            Path::new(r"C:\VST3\Y.vst3"),
            &outcome(ScanStatus::Failed, false),
        );
        policy.note_scan(
            Path::new("c:/vst3/y.vst3"),
            &outcome(ScanStatus::Valid, false),
        );
        policy.note_scan(other, &outcome(ScanStatus::Valid, false));
        if cfg!(windows) {
            assert_eq!(policy.flagged(Path::new(r"C:\VST3\Y.vst3")), None);
            assert_eq!(policy.flagged(other), Some(ScanStatus::Crashed));
        }
    }

    #[test]
    fn rules_match_paths_written_with_either_separator() {
        let rule = |path: &str| SandboxRule {
            format: PluginFormatKind::Vst3,
            path: path.to_owned(),
            name: "X".to_owned(),
        };
        let mut rules = SandboxRules::default();
        rules.set(rule(r"C:\Plugins\X.vst3"), true);
        assert!(rules.contains(&rule("c:/plugins/x.vst3")) == cfg!(windows));
        assert!(rules.contains(&rule(r"C:\Plugins\X.vst3")));
        assert!(!rules.contains(&rule("C:/Plugins/Y.vst3")));
        assert!(same_module_path("/m/a.clap", "/M/A.clap"));
        assert!(!same_module_path("/m/a.clap", "/m/a.clap2"));
        let mut list = crate::legacy::known_plugins::PluginCatalogue::default();
        list.set_sandbox_only(r"C:\Plugins\X.vst3", true);
        assert_eq!(list.is_sandbox_only("C:/Plugins/X.vst3"), cfg!(windows));
    }

    #[test]
    fn rules_read_the_file_key_of_the_earlier_settings_page() {
        let text = r#"{"version":1,"sandboxed":[
            {"format":"VST3","file":"C:/old.vst3","name":"Old"},
            {"format":"CLAP","path":"C:/new.clap","file":"C:/ignored.clap","name":"New"},
            {"format":"CLAP","file":"","name":"Empty"}]}"#;
        let rules = SandboxRules::from_json(text);
        let paths: Vec<&str> = rules.sandboxed.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            ["C:/old.vst3", "C:/new.clap"],
            "\"path\" wins over \"file\""
        );
        // Written back with "path" only.
        let written = rules.to_json();
        assert!(written.contains("\"path\"") && !written.contains("\"file\""));
        assert_eq!(SandboxRules::from_json("not json"), SandboxRules::default());

        let file = std::env::temp_dir().join(format!(
            "hyperion-sandbox-rules-{}.json",
            std::process::id()
        ));
        rules.save(&file).unwrap();
        assert_eq!(SandboxRules::load(&file), rules);
        let _ = std::fs::remove_file(&file);
        assert_eq!(SandboxRules::load(&file), SandboxRules::default());
    }

    #[test]
    fn sandbox_only_modules_run_sandboxed() {
        let mut policy = HostingPolicy::with_sandbox(true);
        let a = descriptor("a", "/m/a.clap");
        let mut listed = outcome(ScanStatus::Valid, false);
        listed.detail = format!("{}crashed the scan", crate::scan::SANDBOX_ONLY_PREFIX);
        policy.note_scan(Path::new("/m/a.clap"), &listed);
        assert_eq!(
            decide(&policy, &a, None),
            (Hosting::Sandboxed, HostingReason::ScanFlagged)
        );

        let mut list = crate::legacy::known_plugins::PluginCatalogue::new();
        list.set_sandbox_only("/m/b.clap", true);
        list.block("/m/c.clap");
        let mut policy = HostingPolicy::with_sandbox(true);
        policy.note_catalogue(&list);
        assert_eq!(
            policy.flagged(Path::new("/m/b.clap")),
            Some(ScanStatus::Crashed)
        );
        assert_eq!(
            policy.flagged(Path::new("/m/c.clap")),
            Some(ScanStatus::Crashed)
        );
    }

    #[test]
    fn without_a_sandbox_every_decision_falls_back() {
        let mut policy = HostingPolicy::with_sandbox(false);
        let a = descriptor("a", "/m/a.clap");
        policy.mark_crashed(PluginKey::of(&a));
        let decision = policy.decide(&a, None);
        assert_eq!(decision.hosting, Hosting::InProcess);
        assert_eq!(decision.reason, HostingReason::CrashedThisSession);
        assert!(decision.fallback);
        assert!(!policy.decide(&a, Some(Hosting::InProcess)).fallback);
    }

    #[test]
    fn sandboxed_instantiation_needs_a_worker() {
        let a = descriptor("a", "/m/a.clap");
        let config = InstantiateConfig {
            sample_rate: 48_000.0,
            max_block_frames: 64,
            layout: None,
            all_output_buses: false,
        };
        assert!(matches!(
            instantiate(&a, &config, Hosting::Sandboxed, &SandboxSetup::default()),
            Err(PluginError::Unsupported)
        ));
    }

    /// A crash in process is remembered with the user's rules: the next session (rules read
    /// back from the file) sandboxes the plug-in until the user turns it back. A whole-module mark
    /// (from the start-up marker) covers every plug-in of the module.
    #[test]
    fn a_crash_is_remembered_across_sessions_until_the_user_turns_it_back() {
        let a = descriptor("a", "/m/a.clap");
        let b = descriptor("b", "/m/a.clap");
        let c = descriptor("c", "/m/c.clap");
        let mut policy = HostingPolicy::with_sandbox(true);
        assert!(policy.note_crash(&a), "rules changed");
        assert!(!policy.note_crash(&a), "once");
        assert_eq!(
            decide(&policy, &a, None),
            (Hosting::Sandboxed, HostingReason::CrashedThisSession)
        );

        let saved = policy.rules().to_json();
        let mut next =
            HostingPolicy::with_sandbox(true).with_rules(SandboxRules::from_json(&saved));
        assert_eq!(
            decide(&next, &a, None),
            (Hosting::Sandboxed, HostingReason::CrashedEarlier)
        );
        assert_eq!(
            decide(&next, &b, None),
            (Hosting::InProcess, HostingReason::Default),
            "another plug-in of the module"
        );
        // The user's per-instance choice still wins.
        assert_eq!(
            decide(&next, &a, Some(Hosting::InProcess)),
            (Hosting::InProcess, HostingReason::UserChoice)
        );
        assert!(next.forget_crash(&a));
        assert_eq!(
            decide(&next, &a, None),
            (Hosting::InProcess, HostingReason::Default)
        );

        // The marker found at start-up names the whole module.
        let module = SandboxRule {
            format: PluginFormatKind::Clap,
            path: "/M/A.clap".to_owned(),
            name: String::new(),
        };
        assert!(next.note_previous_crashes(std::slice::from_ref(&module)));
        assert!(!next.note_previous_crashes(&[module]), "already known");
        for plugin in [&a, &b] {
            assert_eq!(
                decide(&next, plugin, None).1,
                HostingReason::CrashedEarlier,
                "{}",
                plugin.name
            );
        }
        assert_eq!(decide(&next, &c, None).1, HostingReason::Default);
        let read = SandboxRules::from_json(&next.rules().to_json());
        assert_eq!(read.crashed.len(), 1);
        assert!(read.crashed[0].name.is_empty());
        // Turning one plug-in back removes the whole-module mark.
        assert!(next.forget_crash(&b));
        assert_eq!(decide(&next, &a, None).1, HostingReason::Default);
    }
}
