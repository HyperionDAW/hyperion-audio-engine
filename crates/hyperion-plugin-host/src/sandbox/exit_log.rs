//! Why a sandbox process ended, written to `sandbox.log` in the application's log folder.
//!
//! Every place in the host that kills a sandbox process records its cause first
//! ([`KillCause`], one atomic store: real-time safe, the offline wait of a block records from the
//! audio side). The instance's watchdog thread wakes when the process is gone, reads its exit
//! code and appends one line: killed by the host and why, ended by an exception (its code), or
//! exited by itself with a code. A kill at a time limit also names how long the host waited, the
//! limit and whether the plug-in was loading ([`KillDetail`]). That tells a crash in the plug-in
//! from a kill by the host even when Windows Error Reporting writes no report or dump. A clean
//! close (the instance dropped and the process exiting on request) writes nothing.
//!
//! Nothing is written until the application names its log folder ([`set_exit_log_folder`]).
//! The file is opened, appended to and closed per line, on the watchdog thread only.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// File name of the log inside the log folder.
pub const EXIT_LOG_FILE: &str = "sandbox.log";

static FOLDER: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Names the folder `sandbox.log` is written to (the user root's `Logs` folder); `None` stops
/// writing. Call from the application's start; processes that end later are logged there.
pub fn set_exit_log_folder(folder: Option<PathBuf>) {
    *FOLDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = folder;
}

/// The log file now, when a folder is named.
fn log_file() -> Option<PathBuf> {
    FOLDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_deref()
        .map(|folder| folder.join(EXIT_LOG_FILE))
}

/// Why the host killed a sandbox process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum KillCause {
    /// A control call got no answer within its limit.
    CallTimeout = 1,
    /// The editor stopped answering window messages (`IsHungAppWindow`).
    EditorHung,
    /// A realtime block stayed unanswered for `hang_timeout` with no heartbeat.
    BlockHang,
    /// An offline block got no heartbeat for `offline_heartbeat`.
    OfflineHang,
    /// Asked for (`poison`, `kill_process`).
    Requested,
    /// The instance was dropped and its process did not exit in time after the shutdown
    /// request: killed.
    Closed,
    /// The instance was dropped and its process asked to exit (not a kill: an exit with code 0
    /// after it is a clean close; any other cause recorded later replaces it).
    Closing,
    /// The control pipe broke or carried nonsense while the process was still running.
    ControlLost,
}

impl KillCause {
    const ALL: [Self; 8] = [
        Self::CallTimeout,
        Self::EditorHung,
        Self::BlockHang,
        Self::OfflineHang,
        Self::Requested,
        Self::Closed,
        Self::Closing,
        Self::ControlLost,
    ];

    fn text(self) -> &'static str {
        match self {
            Self::CallTimeout => "a control call got no answer in time",
            Self::EditorHung => "its editor stopped responding",
            Self::BlockHang => "an audio block hung",
            Self::OfflineHang => "an offline block hung",
            Self::Requested => "requested",
            Self::Closed => "the instance was closed",
            Self::Closing => "the instance was closing",
            Self::ControlLost => "its control pipe broke",
        }
    }
}

/// The time limit a kill came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KillDetail {
    /// How long the host had waited.
    pub(super) elapsed: Duration,
    /// How long it was ready to wait.
    pub(super) limit: Duration,
    /// Whether the plug-in was loading (its load window was open during the wait).
    pub(super) loading: bool,
}

/// A recorded kill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Kill {
    pub(super) cause: KillCause,
    /// `None` for a kill that came from no time limit.
    pub(super) detail: Option<KillDetail>,
}

impl std::fmt::Display for Kill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.cause.text())?;
        if let Some(detail) = self.detail {
            write!(
                f,
                ": waited {:.1} s, limit {:.1} s, load window {}",
                detail.elapsed.as_secs_f64(),
                detail.limit.as_secs_f64(),
                if detail.loading { "open" } else { "closed" }
            )?;
        }
        Ok(())
    }
}

/// The first kill of one process (later ones are ignored: the first one explains it), except
/// that a kill replaces [`KillCause::Closing`]. One word, so a reader never sees half of it:
/// the cause in the low byte, then [`Self::DETAIL`], [`Self::LOADING`] and the two times in
/// milliseconds.
#[derive(Debug, Default)]
pub(super) struct KillRecord(AtomicU64);

impl KillRecord {
    const CAUSE: u64 = 0xFF;
    const DETAIL: u64 = 1 << 8;
    const LOADING: u64 = 1 << 9;
    const ELAPSED_SHIFT: u32 = 10;
    const LIMIT_SHIFT: u32 = 37;
    /// Each time's 27 bits: 37 hours.
    const TIME: u64 = (1 << 27) - 1;

    /// Records `cause` unless one is recorded ([`KillCause::Closing`] gives way). Lock-free,
    /// a bounded number of atomic operations (real-time safe).
    pub(super) fn record(&self, cause: KillCause, detail: Option<KillDetail>) {
        let ms = |time: Duration| {
            u64::try_from(time.as_millis())
                .unwrap_or(u64::MAX)
                .min(Self::TIME)
        };
        let word = detail.map_or(0, |d| {
            Self::DETAIL
                | if d.loading { Self::LOADING } else { 0 }
                | ms(d.elapsed) << Self::ELAPSED_SHIFT
                | ms(d.limit) << Self::LIMIT_SHIFT
        }) | u64::from(cause as u8);
        for open in [0, u64::from(KillCause::Closing as u8)] {
            if self
                .0
                .compare_exchange(open, word, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }

    /// The recorded kill.
    pub(super) fn kill(&self) -> Option<Kill> {
        let word = self.0.load(Ordering::Acquire);
        let cause = KillCause::ALL
            .into_iter()
            .find(|c| u64::from(*c as u8) == word & Self::CAUSE)?;
        let time = |shift: u32| Duration::from_millis((word >> shift) & Self::TIME);
        Some(Kill {
            cause,
            detail: (word & Self::DETAIL != 0).then(|| KillDetail {
                elapsed: time(Self::ELAPSED_SHIFT),
                limit: time(Self::LIMIT_SHIFT),
                loading: word & Self::LOADING != 0,
            }),
        })
    }

    /// The recorded cause.
    pub(super) fn cause(&self) -> Option<KillCause> {
        self.kill().map(|kill| kill.cause)
    }
}

/// Names of the exception codes a plug-in process most often ends with.
fn exception_name(code: u32) -> Option<&'static str> {
    Some(match code {
        0x8000_0003 => "breakpoint",
        0xC000_0005 => "access violation",
        0xC000_001D => "illegal instruction",
        0xC000_0094 => "integer division by zero",
        0xC000_00FD => "stack overflow",
        0xC000_0142 => "DLL initialisation failed",
        0xC000_0374 => "heap corruption",
        0xC000_0409 => "fail-fast (stack buffer overrun or abort)",
        0xC000_0602 => "fail-fast",
        0xE06D_7363 => "unhandled C++ exception",
        _ => return None,
    })
}

/// The exit code a kill through the control half leaves (`std::process::Child::kill`).
const CONTROL_KILL_CODE: u32 = 1;

/// How the process ended, from its exit code and the host's recorded cause; `None` for a clean
/// close (nothing to log).
pub(super) fn describe(exit_code: u32, kill: Option<Kill>) -> Option<String> {
    match kill.map(|kill| kill.cause) {
        Some(KillCause::Closing) if exit_code == 0 => None,
        // Ended by itself after the shutdown request, not cleanly.
        Some(KillCause::Closing) => {
            describe(exit_code, None).map(|how| format!("{how} while closing"))
        }
        Some(KillCause::Closed) if exit_code == 0 => None,
        Some(KillCause::Closed) => Some(format!(
            "killed by the host while closing (no clean exit), exit code 0x{exit_code:08X}"
        )),
        // The plug-in process ended by itself before the host's kill reached it.
        Some(KillCause::ControlLost) if exit_code != CONTROL_KILL_CODE => describe(exit_code, None),
        Some(_) => {
            kill.map(|kill| format!("killed by the host ({kill}), exit code 0x{exit_code:08X}"))
        }
        // NTSTATUS error codes: an exception ended the process.
        None if exit_code >= 0xC000_0000
            || exit_code == 0x8000_0003
            || exit_code == 0xE06D_7363 =>
        {
            Some(match exception_name(exit_code) {
                Some(name) => format!("crashed: exception 0x{exit_code:08X} ({name})"),
                None => format!("crashed: exception 0x{exit_code:08X}"),
            })
        }
        None => Some(format!(
            "exited by itself with code {exit_code} (0x{exit_code:08X})"
        )),
    }
}

/// One log line.
pub(super) fn line(
    now: SystemTime,
    pid: u32,
    plugin: &str,
    format: &str,
    alive: Duration,
    how: &str,
) -> String {
    format!(
        "{} sandbox pid {pid} \"{plugin}\" ({format}) ended after {:.1} s: {how}\n",
        utc_stamp(now),
        alive.as_secs_f64()
    )
}

/// Appends `line` to the log, when a folder is named. Failures are ignored: the log is a
/// diagnostic and must not affect the instance.
pub(super) fn append(line: &str) {
    if let Some(file) = log_file() {
        let _ = append_to(&file, line);
    }
}

fn append_to(file: &Path, line: &str) -> std::io::Result<()> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?
        .write_all(line.as_bytes())
}

/// `YYYY-MM-DD hh:mm:ssZ` (UTC).
fn utc_stamp(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rest = secs % 86_400;
    // Civil date from days since 1970-01-01 (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A kill that came from no time limit.
    fn plain(cause: KillCause) -> Option<Kill> {
        Some(Kill {
            cause,
            detail: None,
        })
    }

    #[test]
    fn the_first_cause_is_kept() {
        let record = KillRecord::default();
        assert_eq!(record.cause(), None);
        record.record(KillCause::BlockHang, None);
        record.record(KillCause::Closed, None);
        assert_eq!(record.cause(), Some(KillCause::BlockHang));

        // Closing is not a kill: the kill that follows it is the cause.
        let record = KillRecord::default();
        record.record(KillCause::Closing, None);
        assert_eq!(record.cause(), Some(KillCause::Closing));
        record.record(KillCause::Closed, None);
        record.record(KillCause::Requested, None);
        assert_eq!(record.cause(), Some(KillCause::Closed));
    }

    #[test]
    fn a_time_limit_is_recorded_and_told() {
        let record = KillRecord::default();
        let detail = KillDetail {
            elapsed: Duration::from_millis(31_240),
            limit: Duration::from_secs(30),
            loading: true,
        };
        record.record(KillCause::BlockHang, Some(detail));
        record.record(KillCause::Closed, None);
        let kill = record.kill().unwrap();
        assert_eq!(kill.detail, Some(detail));
        assert_eq!(
            describe(0xDEAD, Some(kill)).unwrap(),
            "killed by the host (an audio block hung: waited 31.2 s, limit 30.0 s, load window \
             open), exit code 0x0000DEAD"
        );
        // A process that crashed while its pipe broke is told as the crash it was.
        let lost = plain(KillCause::ControlLost);
        assert_eq!(
            describe(1, lost).unwrap(),
            "killed by the host (its control pipe broke), exit code 0x00000001"
        );
        assert!(describe(0xC000_0005, lost).unwrap().starts_with("crashed"));

        // The longest times that fit, and longer ones, leave the other fields alone.
        let record = KillRecord::default();
        record.record(
            KillCause::CallTimeout,
            Some(KillDetail {
                elapsed: Duration::MAX,
                limit: Duration::from_secs(60),
                loading: false,
            }),
        );
        let kill = record.kill().unwrap();
        assert_eq!(kill.cause, KillCause::CallTimeout);
        let detail = kill.detail.unwrap();
        assert_eq!(
            (detail.limit, detail.loading),
            (Duration::from_secs(60), false)
        );
    }

    #[test]
    fn a_kill_a_crash_and_an_exit_read_differently() {
        assert_eq!(describe(0, plain(KillCause::Closed)), None);
        assert_eq!(describe(0, plain(KillCause::Closing)), None);
        assert_eq!(
            describe(0xC000_0005, plain(KillCause::Closing)).unwrap(),
            "crashed: exception 0xC0000005 (access violation) while closing"
        );
        assert_eq!(
            describe(0xDEAD, plain(KillCause::EditorHung)).unwrap(),
            "killed by the host (its editor stopped responding), exit code 0x0000DEAD"
        );
        assert_eq!(
            describe(1, plain(KillCause::Closed)).unwrap(),
            "killed by the host while closing (no clean exit), exit code 0x00000001"
        );
        assert_eq!(
            describe(0xC000_0005, None).unwrap(),
            "crashed: exception 0xC0000005 (access violation)"
        );
        assert_eq!(
            describe(0xC000_0420, None).unwrap(),
            "crashed: exception 0xC0000420"
        );
        assert_eq!(
            describe(3, None).unwrap(),
            "exited by itself with code 3 (0x00000003)"
        );
    }

    #[test]
    fn lines_carry_a_utc_stamp_and_append() {
        let at = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        assert_eq!(utc_stamp(at), "2026-11-18 11:06:40Z");
        assert_eq!(utc_stamp(UNIX_EPOCH), "1970-01-01 00:00:00Z");
        assert_eq!(
            utc_stamp(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29 00:00:00Z"
        );
        let text = line(
            at,
            42,
            "Delay",
            "VST3",
            Duration::from_millis(12_340),
            "crashed",
        );
        assert_eq!(
            text,
            "2026-11-18 11:06:40Z sandbox pid 42 \"Delay\" (VST3) ended after 12.3 s: crashed\n"
        );
        let dir = std::env::temp_dir().join(format!("hyp-exit-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(EXIT_LOG_FILE);
        let _ = std::fs::remove_file(&file);
        append_to(&file, "a\n").unwrap();
        append_to(&file, "b\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nb\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
