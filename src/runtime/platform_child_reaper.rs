//! Bounded asynchronous reaping for platform helper processes.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::Duration;

const MAX_TRACKED_CHILDREN: usize = 32;
const REAP_INTERVAL: Duration = Duration::from_millis(20);

struct ReaperQueue {
    children: Vec<TrackedChild>,
    closed: bool,
}

struct ReaperState {
    queue: Mutex<ReaperQueue>,
    wake: Condvar,
}

struct ReaperLifetime {
    state: Arc<ReaperState>,
}

impl Drop for ReaperLifetime {
    fn drop(&mut self) {
        let mut queue = self
            .state
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.closed = true;
        drop(queue);
        self.state.wake.notify_all();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelperExit {
    Success,
    Failure,
    Unconfirmed,
}

fn classify_helper_exit(status: ExitStatus) -> HelperExit {
    if status.success() {
        HelperExit::Success
    } else {
        HelperExit::Failure
    }
}

struct TrackedChild {
    child: Child,
    completion: Option<SyncSender<HelperExit>>,
}

/// Cloneable admission handle for one TUI process's platform helpers.
///
/// Capacity is checked before spawning while holding the child-set lock. The
/// caller never waits for that lock: a busy or full reaper is a safe failure
/// and therefore cannot create an untracked child.
#[derive(Clone)]
pub(crate) struct PlatformChildReaper {
    state: Weak<ReaperState>,
    _lifetime: Option<Arc<ReaperLifetime>>,
}

impl Default for PlatformChildReaper {
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=platform_child_reaper_reaps_short_helpers_around_a_long_lived_child
    fn default() -> Self {
        let state = Arc::new(ReaperState {
            queue: Mutex::new(ReaperQueue {
                children: Vec::with_capacity(MAX_TRACKED_CHILDREN),
                closed: false,
            }),
            wake: Condvar::new(),
        });
        let worker_state = Arc::clone(&state);
        if thread::Builder::new()
            .name("usagi-platform-child-reaper".to_owned())
            .spawn(move || reap_children(&worker_state))
            .is_err()
        {
            return Self {
                state: Weak::new(),
                _lifetime: None,
            };
        }
        let lifetime = Arc::new(ReaperLifetime {
            state: Arc::clone(&state),
        });
        Self {
            state: Arc::downgrade(&state),
            _lifetime: Some(lifetime),
        }
    }
}

impl PlatformChildReaper {
    /// Spawn and admit a helper without ever waiting on the caller's thread.
    pub(crate) fn spawn(&self, command: &mut Command) -> io::Result<()> {
        self.admit(command, None)
    }

    /// Report a helper's exit while retaining the same bounded reaping owner.
    pub(crate) fn spawn_observed(&self, command: &mut Command) -> io::Result<Receiver<HelperExit>> {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.admit(command, Some(sender))?;
        Ok(receiver)
    }

    fn admit(
        &self,
        command: &mut Command,
        completion: Option<SyncSender<HelperExit>>,
    ) -> io::Result<()> {
        let Some(state) = self.state.upgrade() else {
            return Err(io::Error::other("platform child reaper is unavailable"));
        };
        let mut queue = state.queue.try_lock().map_err(|_| {
            io::Error::new(io::ErrorKind::WouldBlock, "platform child reaper is busy")
        })?;
        if queue.children.len() >= MAX_TRACKED_CHILDREN {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "too many platform helpers",
            ));
        }
        queue.children.push(TrackedChild {
            child: command.spawn()?,
            completion,
        });
        drop(queue);
        state.wake.notify_all();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn tracked(&self) -> Option<usize> {
        self.state
            .upgrade()?
            .queue
            .try_lock()
            .ok()
            .map(|queue| queue.children.len())
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=platform_child_reaper_reaps_short_helpers_around_a_long_lived_child
fn reap_children(state: &ReaperState) {
    let mut queue = state
        .queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        let mut index = queue.children.len();
        while index > 0 {
            index -= 1;
            match queue.children[index].child.try_wait() {
                Ok(Some(status)) => {
                    let mut tracked = queue.children.swap_remove(index);
                    let _ = tracked.child.wait();
                    if let Some(sender) = tracked.completion.take() {
                        let _ = sender.send(classify_helper_exit(status));
                    }
                }
                Err(_) => {
                    let mut tracked = queue.children.swap_remove(index);
                    if let Some(sender) = tracked.completion.take() {
                        let _ = sender.send(HelperExit::Unconfirmed);
                    }
                }
                Ok(None) => {}
            }
        }
        if queue.children.is_empty() {
            if queue.closed {
                return;
            }
            queue = state
                .wake
                .wait(queue)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        } else {
            let (guard, _) = state
                .wake
                .wait_timeout(queue, REAP_INTERVAL)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue = guard;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=platform_child_reaper_reaps_short_helpers_around_a_long_lived_child

    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, ExitStatus, Stdio};
    use std::sync::Weak;
    use std::time::{Duration, Instant};

    use super::{HelperExit, MAX_TRACKED_CHILDREN, PlatformChildReaper, classify_helper_exit};

    #[test]
    fn helper_exit_classification_preserves_success_failure_and_signals() {
        for (raw, expected) in [
            (0, HelperExit::Success),
            (7 << 8, HelperExit::Failure),
            (libc::SIGTERM, HelperExit::Failure),
        ] {
            assert_eq!(classify_helper_exit(ExitStatus::from_raw(raw)), expected);
        }
    }

    fn helper(script: &str) -> Command {
        let mut command = Command::new("sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn wait_until(timeout: Duration, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + timeout;
        while !condition() {
            assert!(Instant::now() < deadline, "condition did not become true");
            std::thread::yield_now();
        }
    }

    fn spawn(reaper: &PlatformChildReaper, command: &mut Command) {
        while let Err(error) = reaper.spawn(command) {
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
            std::thread::yield_now();
        }
    }

    fn spawn_err_past_busy(reaper: &PlatformChildReaper, command: &mut Command) -> std::io::Error {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let error = reaper.spawn(command).unwrap_err();
            if error.kind() == std::io::ErrorKind::WouldBlock
                && error.to_string() == "platform child reaper is busy"
            {
                assert!(
                    Instant::now() < deadline,
                    "reaper remained busy past deadline"
                );
                std::thread::yield_now();
            } else {
                return error;
            }
        }
    }

    fn shutdown(reaper: PlatformChildReaper) {
        let state = reaper.state.clone();
        drop(reaper);
        wait_until(Duration::from_secs(5), || state.upgrade().is_none());
    }

    #[test]
    fn platform_child_reaper_reaps_short_helpers_around_a_long_lived_child() {
        let temporary = tempfile::tempdir().unwrap();
        let blocker = temporary.path().join("block");
        std::fs::write(&blocker, "").unwrap();
        let reaper = PlatformChildReaper::default();
        let mut long_lived = helper(&format!(
            "while test -e '{}'; do sleep 0.01; done",
            blocker.display()
        ));
        spawn(&reaper, &mut long_lived);
        for _ in 0..16 {
            spawn(&reaper, &mut helper("exit 0"));
        }

        wait_until(Duration::from_secs(5), || reaper.tracked() == Some(1));
        std::fs::remove_file(blocker).unwrap();
        wait_until(Duration::from_secs(5), || reaper.tracked() == Some(0));
        shutdown(reaper);
    }

    #[test]
    fn platform_child_reaper_rejects_capacity_before_spawning() {
        let temporary = tempfile::tempdir().unwrap();
        let blocker = temporary.path().join("block");
        let overflow_marker = temporary.path().join("overflow");
        std::fs::write(&blocker, "").unwrap();
        let reaper = PlatformChildReaper::default();
        for _ in 0..MAX_TRACKED_CHILDREN {
            let mut command = helper(&format!(
                "while test -e '{}'; do sleep 0.01; done",
                blocker.display()
            ));
            spawn(&reaper, &mut command);
        }
        // The bound covers a loaded machine: this waits for a full capacity of
        // real shell helpers to register, and the instrumented coverage run
        // spawns them an order of magnitude slower than a plain test run.
        wait_until(Duration::from_secs(30), || {
            reaper.tracked() == Some(MAX_TRACKED_CHILDREN)
        });

        let mut overflow = helper(&format!("touch '{}'", overflow_marker.display()));
        let overflow_error = spawn_err_past_busy(&reaper, &mut overflow);
        assert_eq!(overflow_error.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(overflow_error.to_string(), "too many platform helpers");
        assert!(!overflow_marker.exists());

        std::fs::remove_file(blocker).unwrap();
        wait_until(Duration::from_secs(5), || reaper.tracked() == Some(0));
        shutdown(reaper);
    }

    #[test]
    fn platform_child_reaper_does_not_admit_spawn_failures_or_lock_contention() {
        let temporary = tempfile::tempdir().unwrap();
        let marker = temporary.path().join("marker");
        let reaper = PlatformChildReaper::default();
        let mut missing = Command::new(temporary.path().join("missing-helper"));
        // The reaper thread acquires `queue` briefly at startup before parking
        // on `wake`; retry past that transient contention so this checks the
        // spawn failure path rather than startup scheduling.
        assert_eq!(
            spawn_err_past_busy(&reaper, &mut missing).kind(),
            std::io::ErrorKind::NotFound
        );
        // `tracked` reads through a `try_lock`, so it answers `None` while the
        // reaper thread holds the children. A single sample turns that ordinary
        // contention into a failure on a loaded machine (the coverage run is
        // instrumented and slow), so the observation is driven until it lands.
        wait_until(Duration::from_secs(5), || reaper.tracked() == Some(0));

        let unavailable = PlatformChildReaper {
            state: Weak::new(),
            _lifetime: None,
        };
        assert_eq!(
            unavailable.spawn(&mut helper("exit 0")).unwrap_err().kind(),
            std::io::ErrorKind::Other
        );

        let state = reaper.state.upgrade().unwrap();
        let guard = state.queue.lock().unwrap();
        let mut blocked = helper(&format!("touch '{}'", marker.display()));
        assert_eq!(
            reaper.spawn(&mut blocked).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!marker.exists());
        drop(guard);
        drop(state);
        shutdown(reaper);
    }

    #[test]
    fn platform_child_reaper_finishes_reaping_after_admission_closes() {
        let reaper = PlatformChildReaper::default();
        spawn(&reaper, &mut helper("exit 0"));
        shutdown(reaper);
    }
}
