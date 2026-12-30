//! The redacted scan report, saved as
//! `PluginDatabase\plugin_scan_report.log` after every scan and exported by the scanner window.
//!
//! One record per candidate (a later result for the same identifier replaces the earlier
//! one). Records keep only the file name without extension and a sanitised detail: the user's
//! home folder becomes `<user-home>`, line breaks become spaces, at most 240 characters. The
//! text is a summary of counts followed by the records, slowest first.

use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use super::{ScanOutcome, ScanStatus};

/// File name inside the plug-in database folder.
pub const FILE_NAME: &str = "plugin_scan_report.log";
/// Suggested file name when the user exports the report.
pub const EXPORT_FILE_NAME: &str = "HyperION-plugin-scan-report.txt";
/// Longest detail kept, in characters.
pub const MAX_DETAIL_CHARS: usize = 240;
/// Detail of a candidate skipped because the catalogue already lists it.
pub const DUPLICATE_DETAIL: &str = "Existing verified entry retained";

/// One candidate's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRecord {
    /// The candidate (file path or identifier), as scanned.
    pub identifier: String,
    /// File name without extension, or `<plug-in>`.
    pub display_name: String,
    /// Outcome.
    pub status: ScanStatus,
    /// Sanitised detail (may be empty).
    pub detail: String,
    /// Time spent on the candidate.
    pub duration: Duration,
}

/// The records of one scan session.
#[derive(Debug, Clone)]
pub struct ScanReport {
    records: Vec<ScanRecord>,
    started: Instant,
    home: Option<String>,
}

impl Default for ScanReport {
    fn default() -> Self {
        Self::new()
    }
}

impl ScanReport {
    /// An empty report whose session starts now; details are redacted with the current user's
    /// home folder.
    pub fn new() -> Self {
        Self::with_home(home_folder())
    }

    /// [`ScanReport::new`] with an explicit home folder (`None`: nothing to replace).
    pub fn with_home(home: Option<String>) -> Self {
        Self {
            records: Vec::new(),
            started: Instant::now(),
            home: home.filter(|h| !h.is_empty()),
        }
    }

    /// Starts a new session: clears the records and restarts the elapsed time.
    pub fn begin(&mut self) {
        self.records.clear();
        self.started = Instant::now();
    }

    /// Records a candidate's result, replacing an earlier record of the same identifier.
    pub fn record(
        &mut self,
        identifier: &str,
        status: ScanStatus,
        detail: &str,
        duration: Duration,
    ) {
        let record = ScanRecord {
            identifier: identifier.to_owned(),
            display_name: display_name(identifier),
            status,
            detail: sanitise_detail(detail, self.home.as_deref()),
            duration,
        };
        match self
            .records
            .iter_mut()
            .rev()
            .find(|r| r.identifier == identifier)
        {
            Some(existing) => *existing = record,
            None => self.records.push(record),
        }
    }

    /// Records the result of [`super::IsolatedScanner::scan_file`].
    pub fn record_outcome(&mut self, identifier: &str, outcome: &ScanOutcome) {
        self.record(
            identifier,
            outcome.status,
            &outcome.detail,
            outcome.duration,
        );
    }

    /// The records, in the order they were first recorded.
    pub fn records(&self) -> &[ScanRecord] {
        &self.records
    }

    /// The record of `identifier`, if any.
    pub fn latest(&self, identifier: &str) -> Option<&ScanRecord> {
        self.records
            .iter()
            .rev()
            .find(|r| r.identifier == identifier)
    }

    /// The report text, generated now (UTC timestamp, elapsed time since the session began).
    pub fn render(&self) -> String {
        self.render_at(&iso8601_utc(SystemTime::now()), self.started.elapsed())
    }

    /// The report text with the given timestamp and elapsed time.
    pub fn render_at(&self, generated: &str, elapsed: Duration) -> String {
        let count = |status: ScanStatus| self.records.iter().filter(|r| r.status == status).count();
        let mut text = String::new();
        let _ = write!(
            text,
            "HyperION plug-in scan report\nGenerated: {generated}\nTotal candidates: {}\n\
             Valid: {}\nFailed: {}\nCrashed: {}\nTimed out: {}\n\
             Duplicate/skipped verified: {}\nMissing dependency: {}\nCancelled: {}\n\
             Rejected path/type: {}\nElapsed ms: {}\n\n",
            self.records.len(),
            count(ScanStatus::Valid),
            // The report's summary keeps the legacy lines; "scanner unavailable" is a failure.
            count(ScanStatus::Failed) + count(ScanStatus::WorkerUnavailable),
            count(ScanStatus::Crashed),
            count(ScanStatus::TimedOut),
            count(ScanStatus::Duplicate),
            count(ScanStatus::MissingDependency),
            count(ScanStatus::Cancelled),
            count(ScanStatus::SkippedInvalid),
            elapsed.as_millis(),
        );
        let mut sorted: Vec<&ScanRecord> = self.records.iter().collect();
        sorted.sort_by_key(|r| std::cmp::Reverse(r.duration));
        for record in sorted {
            let _ = write!(
                text,
                "{} | {} | {} ms",
                record.status.label(),
                record.display_name,
                record.duration.as_millis()
            );
            if !record.detail.is_empty() {
                let _ = write!(text, " | {}", record.detail);
            }
            text.push('\n');
        }
        text
    }

    /// Writes [`ScanReport::render`] to `path` (atomic, `\n` line breaks), creating the folder.
    ///
    /// # Errors
    /// The write failed.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        crate::legacy::known_plugins::atomic_replace_data(path, self.render().as_bytes(), false)
    }
}

/// The current user's home folder (`USERPROFILE` on Windows, `HOME` elsewhere).
fn home_folder() -> Option<String> {
    let variable = if cfg!(target_os = "windows") {
        "USERPROFILE"
    } else {
        "HOME"
    };
    std::env::var(variable).ok()
}

/// File name without extension, or `<plug-in>`.
pub fn display_name(identifier: &str) -> String {
    Path::new(identifier)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "<plug-in>".to_owned())
}

/// The legacy detail sanitising: `home` (ASCII case ignored) becomes `<user-home>`, every `\r`
/// and `\n` becomes a space, surrounding white space is trimmed, and at most
/// [`MAX_DETAIL_CHARS`] characters are kept.
pub fn sanitise_detail(detail: &str, home: Option<&str>) -> String {
    let replaced = match home {
        Some(home) if !home.is_empty() => replace_ignoring_ascii_case(detail, home, "<user-home>"),
        _ => detail.to_owned(),
    };
    replaced
        .replace(['\r', '\n'], " ")
        .trim()
        .chars()
        .take(MAX_DETAIL_CHARS)
        .collect()
}

fn replace_ignoring_ascii_case(text: &str, pattern: &str, with: &str) -> String {
    let (bytes, needle) = (text.as_bytes(), pattern.as_bytes());
    let mut out = String::with_capacity(text.len());
    let (mut start, mut i) = (0, 0);
    while i + needle.len() <= bytes.len() {
        if text.is_char_boundary(i) && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            out.push_str(&text[start..i]);
            out.push_str(with);
            i += needle.len();
            start = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[start..]);
    out
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for `time` (UTC; the epoch for times before it).
pub fn iso8601_utc(time: SystemTime) -> String {
    let since = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = since.as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        since.subsec_millis()
    )
}

/// Proleptic Gregorian date of a day count since 1970-01-01.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// A Windows path written as a path of this platform (`/` separators off Windows): plug-in
    /// names and the home folder follow the platform's path rules, as in the legacy scanner.
    fn p(windows: &str) -> String {
        if cfg!(windows) {
            windows.to_owned()
        } else {
            windows.replace('\\', "/")
        }
    }

    #[test]
    fn report_text_matches_the_legacy_layout() {
        let mut report = ScanReport::with_home(Some(p(r"C:\Users\Someone")));
        report.record(&p(r"C:\VST3\Fast.vst3"), ScanStatus::Valid, "", ms(12));
        report.record(
            &p(r"C:\VST3\Slow.vst3"),
            ScanStatus::TimedOut,
            "Watchdog expired",
            ms(45_000),
        );
        report.record(
            &p(r"c:\users\someone\Plugins\Broken.vst3"),
            ScanStatus::Crashed,
            &p("Worker exited abnormally:\r\nC:\\USERS\\SOMEONE\\Plugins\\Broken.vst3"),
            ms(300),
        );
        report.record(
            &p(r"C:\VST3\Known.vst3"),
            ScanStatus::Duplicate,
            DUPLICATE_DETAIL,
            ms(0),
        );
        report.record(
            &p(r"C:\CLAP\x.vst3"),
            ScanStatus::SkippedInvalid,
            "Not a hostable VST3 plug-in",
            ms(0),
        );
        // A retry replaces the first record.
        report.record(&p(r"C:\VST3\Fast.vst3"), ScanStatus::Valid, "", ms(20));

        assert_eq!(report.records().len(), 5);
        assert_eq!(
            report.latest(&p(r"C:\VST3\Fast.vst3")).unwrap().duration,
            ms(20)
        );
        let text = report.render_at("2026-11-14T10:00:00.000Z", ms(46_000));
        assert_eq!(
            text,
            p("HyperION plug-in scan report\n\
             Generated: 2026-11-14T10:00:00.000Z\n\
             Total candidates: 5\n\
             Valid: 1\n\
             Failed: 0\n\
             Crashed: 1\n\
             Timed out: 1\n\
             Duplicate/skipped verified: 1\n\
             Missing dependency: 0\n\
             Cancelled: 0\n\
             Rejected path/type: 1\n\
             Elapsed ms: 46000\n\
             \n\
             TIMED OUT/RETRYABLE | Slow | 45000 ms | Watchdog expired\n\
             CRASHED/QUARANTINED | Broken | 300 ms | Worker exited abnormally:  <user-home>\\Plugins\\Broken.vst3\n\
             VALID | Fast | 20 ms\n\
             DUPLICATE | Known | 0 ms | Existing verified entry retained\n\
             REJECTED | x | 0 ms | Not a hostable VST3 plug-in\n")
        );
        assert!(!text.contains("Someone") && !text.contains("SOMEONE"));

        report.begin();
        assert!(report.records().is_empty());
    }

    #[test]
    fn details_are_sanitised() {
        let long = "x".repeat(300);
        assert_eq!(
            sanitise_detail(&long, None).chars().count(),
            MAX_DETAIL_CHARS
        );
        assert_eq!(sanitise_detail("  a\nb  ", None), "a b");
        assert_eq!(
            sanitise_detail("é /Home/U/x é", Some("/home/u")),
            "é <user-home>/x é"
        );
        assert_eq!(display_name(&p(r"C:\VST3\Gain.vst3")), "Gain");
        assert_eq!(display_name(""), "<plug-in>");
    }

    #[test]
    fn timestamps() {
        let at = |secs: u64, millis: u64| {
            iso8601_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(secs) + ms(millis))
        };
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(951_782_400, 5), "2000-02-29T00:00:00.005Z");
        assert_eq!(at(1_794_652_200, 999), "2026-11-14T10:30:00.999Z");
    }

    #[test]
    fn report_is_saved() {
        let dir = std::env::temp_dir().join(format!("hyp-scan-report-{}", std::process::id()));
        let path = dir.join("db").join(FILE_NAME);
        let mut report = ScanReport::with_home(None);
        report.record(
            "a.vst3",
            ScanStatus::Failed,
            "Worker returned malformed metadata",
            ms(5),
        );
        report.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("HyperION plug-in scan report\nGenerated: "));
        assert!(text.ends_with("FAILED | a | 5 ms | Worker returned malformed metadata\n"));
        assert!(!text.contains('\r'));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
