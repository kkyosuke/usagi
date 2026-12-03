//! Cross-process advisory locking for the file-backed stores.
//!
//! The markdown stores are read-modify-write: a mutation reads the directory
//! (e.g. to find stale-named siblings), writes one markdown file, then rebuilds the derived `index.json`
//! / `MEMORY.md` by scanning the whole directory. The per-file write is atomic
//! (temp + rename, see [`super::json_file`]), but the *sequence*
//! is not: multiple MCP server processes can write the same workspace-shared
//! memory root concurrently, so two processes can interleave and lose data
//! (e.g. a stale rebuild wins).
//!
//! [`StoreLock`] serialises those sequences across processes with an exclusive
//! advisory lock (`flock`-style, via the `fs2` crate) held on a per-store
//! `.lock` file. Hold the guard for the *entire* read-modify-write of a mutating
//! operation.
//!
//! The lock file is a dotfile (`.lock`) that lives inside the store directory.
//! The store's directory scans only pick up `*.md` files, so the lock file is
//! never parsed as data.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fs2::FileExt;

/// Name of the per-store lock file placed inside the store directory.
pub const LOCK_FILE_NAME: &str = ".lock";

/// How long [`StoreLock::acquire`] waits for the lock before giving up. A holder
/// normally releases within milliseconds (one read-modify-write of a small
/// directory), so this generously absorbs contention while still turning a stuck
/// holder — a live process wedged mid-operation — into a reported error rather
/// than an indefinitely blocked caller. (A *crashed* holder is not the concern: the
/// OS drops an `flock` when the holding process dies.)
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often [`StoreLock::acquire`] re-tries while waiting for the lock.
const ACQUIRE_POLL: Duration = Duration::from_millis(20);

/// A held exclusive advisory lock on a store directory. The lock is released
/// when this guard is dropped.
#[must_use = "the lock is released as soon as the guard is dropped"]
#[derive(Debug)]
pub struct StoreLock {
    file: File,
}

impl StoreLock {
    /// Acquire the exclusive lock for the store rooted at `dir`, waiting up to
    /// [`ACQUIRE_TIMEOUT`] for it. Creates `dir` and the lock file if they do not
    /// exist.
    ///
    /// The returned guard must be held for the whole read-modify-write so other
    /// processes serialise behind it.
    ///
    /// # Errors
    ///
    /// Returns an error when `dir` cannot be created, the lock file cannot be
    /// opened, is not a regular file, or the lock cannot be taken within the timeout.
    pub fn acquire(dir: &Path) -> Result<Self> {
        Self::acquire_with_timeout(dir, ACQUIRE_TIMEOUT)
    }

    /// Acquire with the same wait budget as [`acquire`](Self::acquire), but stop
    /// waiting when `cancelled` becomes true. The probe runs before filesystem
    /// access and before each non-blocking acquisition attempt.
    ///
    /// # Errors
    /// Returns the same errors as `acquire`, or an error when cancelled.
    pub fn acquire_cancellable(dir: &Path, cancelled: impl Fn() -> bool) -> Result<Self> {
        Self::acquire_with_policy(dir, ACQUIRE_TIMEOUT, cancelled)
    }

    /// [`acquire`](Self::acquire) with an explicit wait budget, so tests can use a
    /// short one. Polls a non-blocking `try_lock` rather than blocking forever, so
    /// a holder wedged mid-operation surfaces as an error the caller can report
    /// instead of hanging the UI.
    fn acquire_with_timeout(dir: &Path, timeout: Duration) -> Result<Self> {
        Self::acquire_with_policy(dir, timeout, || false)
    }

    fn acquire_with_policy(
        dir: &Path,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self> {
        anyhow::ensure!(!cancelled(), "store lock acquisition cancelled");
        fs::create_dir_all(dir).context(format!("failed to create {}", dir.display()))?;
        let path = Self::path(dir);
        let file = Self::open_lock_file(&path)?;
        let deadline = Instant::now() + timeout;
        loop {
            anyhow::ensure!(!cancelled(), "store lock acquisition cancelled");
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(Self { file }),
                // Held by another process (or, rarely, a transient lock error):
                // keep polling until the deadline, then surface it rather than
                // wait forever.
                Err(e) => {
                    if Instant::now() >= deadline {
                        return Err(anyhow::Error::new(e)).context(format!(
                            "timed out waiting for the store lock {} (another usagi \
                             process may be stuck holding it)",
                            path.display()
                        ));
                    }
                    std::thread::sleep(ACQUIRE_POLL);
                }
            }
        }
    }

    /// Open the lock file for locking, tolerating sandboxes that permit reading
    /// an existing lock file but deny opening it for writing.
    ///
    /// The normal path opens the file `create + read + write`, which is required
    /// the first time the lock file has to be created. Some sandboxes allow
    /// reading a pre-existing lock file yet reject the write open with `EPERM`,
    /// which std maps to [`std::io::ErrorKind::PermissionDenied`]. Because
    /// advisory locks (Unix `flock`, Windows `LockFileEx`) succeed on a read-only
    /// descriptor — `fs2` locks whatever handle it is given — we can retry with a
    /// read-only open when the file already exists. If the file is missing we
    /// cannot fall back (read-only cannot create it), so the original error stands.
    /// On Unix both opens are non-blocking, so a FIFO cannot wait for a writer
    /// before its descriptor is rejected by the regular-file check.
    fn open_lock_file(path: &Path) -> Result<File> {
        match Self::lock_open_options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
        {
            Ok(file) => Self::regular_lock_file(path, file),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink()) =>
            {
                // Advisory locking only needs a valid descriptor, not write
                // access, so a read-only handle is enough to try_lock_exclusive
                // on both Unix (flock) and Windows (LockFileEx, per fs2).
                let file = Self::lock_open_options()
                    .read(true)
                    .open(path)
                    .context(format!("failed to open {} read-only", path.display()))?;
                Self::regular_lock_file(path, file)
            }
            Err(e) => {
                Err(anyhow::Error::new(e)).context(format!("failed to open {}", path.display()))
            }
        }
    }

    fn lock_open_options() -> OpenOptions {
        let mut options = File::options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        options
    }

    fn regular_lock_file(path: &Path, file: File) -> Result<File> {
        anyhow::ensure!(
            file.metadata()?.is_file(),
            "store lock is not a regular file: {}",
            path.display()
        );
        Ok(file)
    }

    /// Path of the lock file for the store rooted at `dir`.
    #[must_use]
    pub fn path(dir: &Path) -> PathBuf {
        dir.join(LOCK_FILE_NAME)
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        // Best-effort: the OS also drops the lock when the fd closes.
        let _ = FileExt::unlock(&self.file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn path_is_a_dotfile_inside_the_dir() {
        assert_eq!(
            StoreLock::path(Path::new("/repo/.usagi/memory")),
            PathBuf::from("/repo/.usagi/memory/.lock")
        );
    }

    #[test]
    fn acquire_creates_the_directory_and_lock_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        let guard = StoreLock::acquire(&dir).unwrap();
        assert!(dir.join(LOCK_FILE_NAME).is_file());
        drop(guard);
    }

    #[test]
    fn cancelled_acquisition_does_not_create_store_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        let error = StoreLock::acquire_cancellable(&dir, || true).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert!(!dir.exists());
    }

    #[test]
    fn cancellation_stops_a_wait_without_releasing_the_other_holder() {
        use std::cell::Cell;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        let held = StoreLock::acquire(&dir).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_waiter = Arc::clone(&cancelled);
        let (started, waiting) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let handle = thread::spawn(move || {
            let probes = Cell::new(0);
            let acquired = StoreLock::acquire_cancellable(&dir, || {
                probes.set(probes.get() + 1);
                if probes.get() == 2 {
                    started.send(()).unwrap();
                }
                cancel_waiter.load(Ordering::Acquire)
            });
            finished.send(acquired.unwrap_err().to_string()).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        cancelled.store(true, Ordering::Release);
        let stopped = result.recv_timeout(Duration::from_secs(1));
        drop(held);
        handle.join().unwrap();
        assert!(stopped.unwrap().contains("cancelled"));
    }

    #[test]
    fn the_lock_is_mutually_exclusive_across_threads() {
        // A second acquisition blocks until the first guard is dropped, proving
        // the lock serialises holders. (Separate processes use separate fds and
        // are excluded the same way by the OS.)
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        fs::create_dir_all(&dir).unwrap();

        let held = StoreLock::acquire(&dir).unwrap();
        let (tx, rx) = mpsc::channel();
        let dir2 = dir;
        let handle = thread::spawn(move || {
            // Use a distinct fd so the OS treats this as a competing holder.
            let path = StoreLock::path(&dir2);
            let file = File::options()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&path)
                .unwrap();
            FileExt::lock_exclusive(&file).unwrap();
            tx.send(()).unwrap();
            FileExt::unlock(&file).unwrap();
        });

        // While we hold the lock the other thread must not acquire it.
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(held);
        // Once released it proceeds.
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn acquire_times_out_when_the_lock_is_held() {
        // While another holder has the lock, an acquire with a short budget gives
        // up with an error instead of blocking forever (exercises the deadline-
        // reached branch).
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        let held = StoreLock::acquire(&dir).unwrap();

        let err = StoreLock::acquire_with_timeout(&dir, Duration::from_millis(50)).unwrap_err();
        assert!(
            err.to_string()
                .contains("timed out waiting for the store lock")
        );
        drop(held);
    }

    #[test]
    fn acquire_succeeds_after_a_holder_releases_mid_wait() {
        // A holder releases shortly after a second acquire starts waiting, so the
        // poll loop (the sleep-and-retry branch) eventually wins the lock rather
        // than timing out.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        fs::create_dir_all(&dir).unwrap();
        let held = StoreLock::acquire(&dir).unwrap();

        let dir2 = dir;
        let handle = thread::spawn(move || {
            // Generous budget: the holder is dropped well within it.
            StoreLock::acquire_with_timeout(&dir2, Duration::from_secs(5)).unwrap()
        });
        thread::sleep(Duration::from_millis(60));
        drop(held);
        let acquired = handle.join().unwrap();
        drop(acquired);
    }

    #[test]
    fn acquire_errors_when_the_dir_path_is_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("not-a-dir");
        fs::write(&path, "x").unwrap();
        // create_dir_all fails because the path is an existing file.
        assert!(StoreLock::acquire(&path).is_err());
    }

    #[cfg(unix)]
    type FifoProbeResult = std::result::Result<(), String>;

    #[cfg(unix)]
    fn complete_fifo_lock_probe(
        path: &Path,
        completed: std::result::Result<FifoProbeResult, mpsc::RecvTimeoutError>,
        received: &mpsc::Receiver<FifoProbeResult>,
        worker: thread::JoinHandle<()>,
    ) -> std::result::Result<FifoProbeResult, mpsc::RecvTimeoutError> {
        use std::os::unix::fs::OpenOptionsExt;

        if completed.is_ok() {
            worker.join().unwrap();
            return completed;
        }
        // Keep both FIFO ends alive until the worker is reaped, including when
        // its completion receive times out.
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        let writer = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap();
        let result = received.recv_timeout(Duration::from_secs(5));
        let joined = worker.join();
        drop(writer);
        joined.unwrap();
        result
    }

    #[cfg(unix)]
    #[test]
    fn fifo_probe_cleanup_unblocks_and_reaps_a_read_only_open() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".lock");
        let native = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(native.as_ptr(), 0o400) }, 0);
        let reader_path = path.clone();
        let (finished, received) = mpsc::channel();
        let reader = thread::spawn(move || {
            let file = File::open(reader_path).unwrap();
            drop(file);
            finished.send(Ok(())).unwrap();
        });
        let result = complete_fifo_lock_probe(
            &path,
            Err(mpsc::RecvTimeoutError::Timeout),
            &received,
            reader,
        );
        assert_eq!(result.unwrap(), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_lock_files_are_rejected_without_blocking_the_read_only_fallback() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        for mode in [0o400, 0o600] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("store");
            fs::create_dir_all(&dir).unwrap();
            let path = StoreLock::path(&dir);
            let native = CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(native.as_ptr(), mode) }, 0);
            let cancelled = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&cancelled);
            let (started, entered) = mpsc::sync_channel(1);
            let (finished, received) = mpsc::channel();
            let worker = thread::spawn(move || {
                let result = StoreLock::acquire_cancellable(&dir, || {
                    let _ = started.try_send(());
                    stop.load(Ordering::Acquire)
                });
                finished
                    .send(result.map(drop).map_err(|error| error.to_string()))
                    .unwrap();
            });
            let entered = entered.recv_timeout(Duration::from_secs(5));
            let completed = received.recv_timeout(Duration::from_secs(1));
            let stalled = completed.is_err();
            cancelled.store(true, Ordering::Release);
            let result = complete_fifo_lock_probe(&path, completed, &received, worker);
            entered.unwrap();
            assert!(
                !stalled,
                "FIFO lock open waited for a writer in mode {mode:o}"
            );
            assert!(
                result.unwrap().unwrap_err().contains("not a regular file"),
                "FIFO lock was accepted in mode {mode:o}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn acquire_falls_back_to_read_only_when_existing_lock_denies_write() {
        // Production saw seatbelt return EPERM for the write-open while still
        // allowing reads of an existing lock file. We cannot reproduce seatbelt
        // EPERM in a portable unit test, so chmod 0444 forces EACCES instead;
        // both map to ErrorKind::PermissionDenied and exercise the same path.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        fs::create_dir_all(&dir).unwrap();
        let path = StoreLock::path(&dir);
        fs::write(&path, b"").unwrap();
        let original = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();

        let acquired = StoreLock::acquire(&dir).unwrap();

        drop(acquired);
        fs::set_permissions(&path, original).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn acquire_does_not_fall_back_when_permission_denied_for_missing_lock_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        fs::create_dir_all(&dir).unwrap();
        let original = fs::metadata(&dir).unwrap().permissions();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();

        let err = StoreLock::acquire_with_timeout(&dir, Duration::from_millis(50)).unwrap_err();

        fs::set_permissions(&dir, original).unwrap();
        assert!(err.to_string().contains("failed to open"));
        assert!(!err.to_string().contains("read-only"));
    }

    #[cfg(unix)]
    #[test]
    fn acquire_rejects_symlink_lock_files_and_sets_cloexec() {
        use std::os::fd::AsRawFd;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        fs::create_dir_all(&dir).unwrap();
        let target = tmp.path().join("outside");
        fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, StoreLock::path(&dir)).unwrap();
        assert!(StoreLock::acquire(&dir).is_err());

        fs::remove_file(StoreLock::path(&dir)).unwrap();
        let guard = StoreLock::acquire(&dir).unwrap();
        let flags = unsafe { libc::fcntl(guard.file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        // Dropping `StoreLock` explicitly calls `unlock` so even a duplicated
        // descriptor does not keep the advisory lock held.
        let dup = guard.file.try_clone().unwrap();
        drop(guard);
        let reacquired = StoreLock::acquire_with_timeout(&dir, Duration::from_millis(50)).unwrap();
        drop(reacquired);
        drop(dup);
    }

    #[cfg(unix)]
    #[test]
    fn acquire_reports_read_only_open_failure_after_permission_denied_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        fs::create_dir_all(&dir).unwrap();
        let path = StoreLock::path(&dir);
        fs::write(&path, b"").unwrap();
        let original = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

        let err = StoreLock::acquire_with_timeout(&dir, Duration::from_millis(50)).unwrap_err();

        fs::set_permissions(&path, original).unwrap();
        assert!(err.to_string().contains("failed to open"));
        assert!(err.to_string().contains("read-only"));
    }
}
