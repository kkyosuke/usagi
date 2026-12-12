//! Persistent error logging with daily rotation and retention.
//!
//! Runtime errors that bubble up to `main` would otherwise only reach stderr
//! and vanish. This module appends them to a per-day file under
//! `<data dir>/logs/` (`error-YYYY-MM-DD.log`) and prunes files older than
//! [`RETENTION_DAYS`], so roughly a month of failures stays inspectable
//! without the directory growing without bound.
//!
//! The markdown stores route their "skipping a corrupt sibling" notices here via
//! [`ErrorLog::record`] so a lenient scan leaves an inspectable trail.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDate};

use crate::infrastructure::paths::data_dir;

/// Whether this process has already pruned old log files. Pruning scans the
/// whole `logs/` directory, so [`ErrorLog::record`] does it once per process
/// rather than on every error — an error burst would otherwise re-scan the
/// directory on each line.
static PRUNED: AtomicBool = AtomicBool::new(false);

/// Subdirectory of the data directory that holds the daily log files.
const LOGS_DIR_NAME: &str = "logs";
const FILE_PREFIX: &str = "error-";
const FILE_SUFFIX: &str = ".log";
const DATE_FORMAT: &str = "%Y-%m-%d";

/// How many days of daily log files are kept; older files are pruned.
pub const RETENTION_DAYS: i64 = 30;

/// Append-only error log rooted at a `logs/` directory.
pub struct ErrorLog {
    dir: PathBuf,
}

impl ErrorLog {
    /// Open the log under the default data directory (`<data dir>/logs/`).
    ///
    /// # Errors
    ///
    /// Returns an error when the data directory cannot be determined.
    pub fn open_default() -> Result<Self> {
        Ok(Self::new(data_dir()?.join(LOGS_DIR_NAME)))
    }

    /// Open the log rooted at an explicit directory (mainly for tests).
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Best-effort: append `message` to today's log file under the default data
    /// directory and, once per process, prune files older than [`RETENTION_DAYS`].
    /// Every failure — including not finding the data directory — is swallowed, so
    /// logging never masks the error it is recording.
    ///
    /// This is the entry point for code paths that cannot surface a `Result` to
    /// `main`, such as the markdown stores' lenient scan skipping a corrupt file:
    /// routing those here keeps every failure inspectable in `<data dir>/logs/`.
    pub fn record(message: &str) {
        Self::record_opened(&Self::open_default(), message);
    }

    /// Best-effort: append `message` to today's log file under
    /// `<data_home>/logs/`, pruning old log files once per process.
    pub fn record_in(data_home: &Path, message: &str) {
        Self::record_opened(&Ok(Self::new(data_home.join(LOGS_DIR_NAME))), message);
    }

    fn record_opened(log: &Result<Self>, message: &str) {
        if let Ok(log) = log {
            let now = Local::now();
            log.prune_once(now.date_naive());
            let _ = log.append(now, message);
        }
    }

    /// Prune old log files at most once per process. Pruning scans the whole
    /// `logs/` directory, so an error burst would otherwise re-scan it on every
    /// line; the first call wins the swap and prunes, later calls skip.
    fn prune_once(&self, today: NaiveDate) {
        if !PRUNED.swap(true, Ordering::Relaxed) {
            let _ = self.prune(today, RETENTION_DAYS);
        }
    }

    fn file_for(&self, date: NaiveDate) -> PathBuf {
        self.dir.join(format!(
            "{FILE_PREFIX}{}{FILE_SUFFIX}",
            date.format(DATE_FORMAT)
        ))
    }

    /// Append an error entry timestamped `now` to that day's log file,
    /// creating the directory and file if needed. Multi-line messages are
    /// indented so each entry stays visually grouped under its timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error when the log directory cannot be created or the day's log
    /// file cannot be opened or appended to.
    pub fn append(&self, now: DateTime<Local>, message: &str) -> Result<()> {
        fs::create_dir_all(&self.dir).context(format!(
            "failed to create log directory {}",
            self.dir.display()
        ))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));
        }
        let path = self.file_for(now.date_naive());
        let mut options = fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options
                .mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
        }
        let mut file = options
            .open(&path)
            .context(format!("failed to open log file {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        let body = message.replace('\n', "\n    ");
        // Build the whole entry (timestamp + body + newline) as one buffer and
        // emit it in a single `write_all`. writeln! on an unbuffered File issues a
        // separate write syscall per format fragment, and O_APPEND only makes each
        // individual write atomic — so a concurrent process appending to the same
        // daily log (the TUI, a `usagi mcp` server) could interleave its fragments
        // inside this entry's line. One write_all keeps each entry on its own line.
        let line = format!("[{}] {body}\n", now.format("%Y-%m-%d %H:%M:%S"));
        file.write_all(line.as_bytes())
            .context(format!("failed to write log file {}", path.display()))?;
        Ok(())
    }

    /// The message of the last entry recorded on `date`, without its timestamp.
    ///
    /// This is how a caller that only observes silence — a `usagi daemon start`
    /// waiting on a detached child whose stderr goes to `/dev/null` — reads back
    /// the reason that child recorded for itself. A missing or unreadable file,
    /// and a file whose last line is not an entry, are all simply "nothing
    /// recorded": this reports a failure, it must never become one.
    #[must_use]
    pub fn last_entry(&self, date: NaiveDate) -> Option<String> {
        const MAX_LAST_ENTRY_READ_BYTES: u64 = 1024 * 1024;
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut file = fs::File::open(self.file_for(date)).ok()?;
        let len = file.metadata().ok()?.len();
        if len > MAX_LAST_ENTRY_READ_BYTES {
            let _ = file.seek(SeekFrom::Start(len - MAX_LAST_ENTRY_READ_BYTES));
        }
        let mut bytes = Vec::new();
        file.take(MAX_LAST_ENTRY_READ_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        let contents = String::from_utf8_lossy(&bytes);
        // Entries are `[YYYY-MM-DD HH:MM:SS] message`. A multi-line entry's
        // continuation lines are indented and carry no timestamp, so scanning
        // back for the last *timestamped* line lands on the entry itself and
        // reports its first line rather than a fragment of its middle.
        contents
            .lines()
            .rev()
            .filter_map(|line| line.strip_prefix('[')?.split_once("] "))
            .map(|(_, message)| message.to_owned())
            .next()
    }

    /// Delete daily log files whose date is older than `retention_days` before
    /// `today`. Returns how many files were removed; a missing directory is
    /// treated as "nothing to prune".
    ///
    /// # Errors
    ///
    /// Returns an error when the log directory exists but cannot be read, or a
    /// stale file cannot be removed.
    pub fn prune(&self, today: NaiveDate, retention_days: i64) -> Result<usize> {
        if !self.dir.exists() {
            return Ok(0);
        }
        let cutoff = today - chrono::Duration::days(retention_days);
        let mut removed = 0;
        let entries = fs::read_dir(&self.dir).context(format!(
            "failed to read log directory {}",
            self.dir.display()
        ))?;
        for entry in entries {
            let entry =
                entry.context(format!("failed to read an entry in {}", self.dir.display()))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(date) = parse_date(&name) else {
                continue;
            };
            if date < cutoff {
                fs::remove_file(entry.path())
                    .context(format!("failed to remove {}", entry.path().display()))?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// Parse the date out of an `error-YYYY-MM-DD.log` file name, ignoring any
/// other file the directory may contain.
fn parse_date(name: &str) -> Option<NaiveDate> {
    let core = name.strip_prefix(FILE_PREFIX)?.strip_suffix(FILE_SUFFIX)?;
    NaiveDate::parse_from_str(core, DATE_FORMAT).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;

    fn at(year: i32, month: u32, day: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, 10, 30, 0)
            .single()
            .expect("valid local timestamp")
    }

    fn temp_log() -> (tempfile::TempDir, ErrorLog) {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let log = ErrorLog::new(dir.path().join("logs"));
        (dir, log)
    }

    #[test]
    fn unavailable_log_destinations_do_not_replace_the_original_failure() {
        ErrorLog::record_opened(
            &Err(anyhow::anyhow!("data directory unavailable")),
            "original",
        );

        let (directory, log) = temp_log();
        std::fs::write(log.dir(), "not a directory").unwrap();
        ErrorLog::record_opened(&Ok(log), "original");
        assert_eq!(
            std::fs::read_to_string(directory.path().join("logs")).unwrap(),
            "not a directory"
        );
    }

    /// A detached daemon writes here and nowhere else, so this reader is the
    /// only way a waiting `start` can say *why* nothing registered.
    #[test]
    fn the_last_entry_is_readable_back_without_its_timestamp() {
        let (_dir, log) = temp_log();
        let day = at(2026, 8, 24);

        // Nothing recorded — a missing directory and a missing file are both
        // "no reason", never an error of their own.
        assert_eq!(log.last_entry(day.date_naive()), None);

        log.append(day, "path must be shorter than SUN_LEN")
            .unwrap();
        log.append(day, "daemon panicked in the accept loop")
            .unwrap();
        assert_eq!(
            log.last_entry(day.date_naive()).as_deref(),
            Some("daemon panicked in the accept loop")
        );
        // A different day has its own file and its own last entry.
        assert_eq!(log.last_entry(at(2026, 8, 25).date_naive()), None);

        // A multi-line entry reports its first line: the continuation lines are
        // indented and carry no timestamp, so they are not entries themselves.
        log.append(day, "outer failure\ncaused by: inner detail")
            .unwrap();
        assert_eq!(
            log.last_entry(day.date_naive()).as_deref(),
            Some("outer failure")
        );

        let path = log.file_for(day.date_naive());
        fs::write(&path, vec![b'\n'; 1024 * 1024 + 64]).unwrap();
        log.append(day, "after large prefix").unwrap();
        assert_eq!(
            log.last_entry(day.date_naive()).as_deref(),
            Some("after large prefix")
        );
    }

    /// A file whose tail is not an entry must read as "nothing recorded" rather
    /// than as a line of garbage presented to the operator as a cause.
    #[test]
    fn a_tail_that_is_not_an_entry_reads_as_nothing_recorded() {
        let (_dir, log) = temp_log();
        let day = at(2026, 8, 24);
        fs::create_dir_all(log.dir()).unwrap();
        fs::write(log.file_for(day.date_naive()), "no timestamp here\n\n").unwrap();
        assert_eq!(log.last_entry(day.date_naive()), None);
    }

    #[test]
    fn append_creates_the_dated_file_and_records_the_message() {
        let (_dir, log) = temp_log();
        log.append(at(2026, 6, 16), "boom").unwrap();

        let path = log.dir().join("error-2026-06-16.log");
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents, "[2026-06-16 10:30:00] boom\n");
    }

    #[test]
    fn append_groups_multi_line_messages_under_one_timestamp() {
        let (_dir, log) = temp_log();
        log.append(at(2026, 6, 16), "boom\ncaused by: io").unwrap();

        let contents = fs::read_to_string(log.dir().join("error-2026-06-16.log")).unwrap();
        assert_eq!(contents, "[2026-06-16 10:30:00] boom\n    caused by: io\n");
    }

    #[test]
    fn append_keeps_adding_entries_to_the_same_day() {
        let (_dir, log) = temp_log();
        log.append(at(2026, 6, 16), "first").unwrap();
        log.append(at(2026, 6, 16), "second").unwrap();

        let contents = fs::read_to_string(log.dir().join("error-2026-06-16.log")).unwrap();
        assert_eq!(contents.lines().count(), 2);
    }

    #[test]
    fn append_reports_an_error_when_the_directory_cannot_be_created() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        // A file where the logs directory should be makes create_dir_all fail.
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let log = ErrorLog::new(blocker.join("logs"));
        assert!(log.append(at(2026, 6, 16), "boom").is_err());
    }

    #[test]
    fn prune_on_a_missing_directory_removes_nothing() {
        let (_dir, log) = temp_log();
        assert_eq!(
            log.prune(at(2026, 6, 16).date_naive(), RETENTION_DAYS)
                .unwrap(),
            0
        );
    }

    #[test]
    fn prune_removes_only_files_older_than_the_retention_window() {
        let (_dir, log) = temp_log();
        let today = at(2026, 6, 16);
        // Old enough to drop, exactly on the cutoff (kept), and current.
        log.append(at(2026, 4, 1), "old").unwrap();
        log.append(at(2026, 5, 17), "edge").unwrap();
        log.append(today, "fresh").unwrap();
        // An unrelated file is ignored rather than removed.
        fs::write(log.dir().join("notes.txt"), "keep me").unwrap();

        let removed = log.prune(today.date_naive(), RETENTION_DAYS).unwrap();
        assert_eq!(removed, 1);
        assert!(!log.dir().join("error-2026-04-01.log").exists());
        assert!(log.dir().join("error-2026-05-17.log").exists());
        assert!(log.dir().join("error-2026-06-16.log").exists());
        assert!(log.dir().join("notes.txt").exists());
    }

    #[test]
    fn prune_reports_an_error_when_the_log_path_is_not_a_directory() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        // A file at the logs path exists() but cannot be read as a directory.
        let path = dir.path().join("logs");
        fs::write(&path, "i am a file").unwrap();
        let log = ErrorLog::new(&path);
        assert!(
            log.prune(at(2026, 6, 16).date_naive(), RETENTION_DAYS)
                .is_err()
        );
    }

    #[test]
    fn parse_date_only_accepts_well_formed_log_names() {
        assert_eq!(
            parse_date("error-2026-06-16.log"),
            Some(NaiveDate::from_ymd_opt(2026, 6, 16).unwrap())
        );
        assert_eq!(parse_date("error-not-a-date.log"), None);
        assert_eq!(parse_date("error-2026-06-16.txt"), None);
        assert_eq!(parse_date("workspaces.json"), None);
    }

    #[test]
    fn record_writes_an_entry_under_the_data_directory() {
        let _guard = crate::test_support::process_env_guard();
        let home = tempfile::tempdir().expect("failed to create temp dir");
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, home.path());
        }

        ErrorLog::record("session create \"c\" failed: boom");

        let logs = crate::infrastructure::paths::data_dir()
            .unwrap()
            .join("logs");
        let entry = fs::read_dir(&logs)
            .expect("logs dir exists")
            .next()
            .expect("a log file was written")
            .expect("readable entry");
        let contents = fs::read_to_string(entry.path()).unwrap();
        assert!(contents.contains("session create \"c\" failed: boom"));

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn open_default_roots_the_log_under_the_data_directory() {
        let _guard = crate::test_support::process_env_guard();
        unsafe {
            std::env::set_var(
                crate::infrastructure::paths::DATA_DIR_ENV,
                "/tmp/usagi-log-home",
            );
        }
        let log = ErrorLog::open_default().unwrap();
        assert_eq!(
            log.dir(),
            crate::infrastructure::paths::data_dir()
                .unwrap()
                .join("logs")
        );
        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn record_in_writes_under_the_explicit_data_home() {
        let home = tempfile::tempdir().expect("failed to create temp dir");
        ErrorLog::record_in(home.path(), "explicit data home diagnostic");
        let logs = home.path().join("logs");
        let entry = fs::read_dir(&logs)
            .expect("logs dir exists")
            .next()
            .expect("a log file was written")
            .expect("readable entry");
        let contents = fs::read_to_string(entry.path()).unwrap();
        assert!(contents.contains("explicit data home diagnostic"));
    }
}
