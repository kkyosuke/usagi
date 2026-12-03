//! The `usagi daemon stop` usecase: terminate a running daemon and reclaim its
//! record.
//!
//! Mirrors [`status`](crate::usecase::status), but acts on the state instead of
//! only reporting it. It loads the record, classifies it with the process identity
//! probe, and then:
//!
//! - **running**: asks the process to terminate, then waits until the owner has
//!   retired its endpoint and cleared that exact record. If the owner exits
//!   first, the same command completes the lock-fenced stale cleanup;
//! - **stale**: acquires a scoped singleton fence, retires the stale endpoint,
//!   then conditionally clears that exact leftover record. Both stale reasons
//!   take this path — a vanished owner and a reused PID are equally proven gone,
//!   and neither is signalled;
//! - **unverified**: never signals the recorded PID, but attempts the same
//!   singleton-lock-fenced endpoint and exact-record cleanup as stale state;
//! - **not running**: reports there is nothing to stop.
//!
//! The store's file seam, probe, terminator, and stale cleanup transaction are injected, so this
//! stays pure and fully testable; the synthesis root binds the real filesystem,
//! process probe, signal, and lock-fenced endpoint recovery.

use std::io;

use usagi_core::domain::AppInfo;
use usagi_core::domain::daemon::{DaemonRecord, DaemonState, classify};
use usagi_core::infrastructure::daemon::{
    DaemonRecordStore, LivenessProbe, RecordFile, Sleeper, Terminator,
};

use crate::usecase::serve::DaemonRecordPort;

// `serve` registers its lifecycle record before the synchronous endpoint and
// runtime initialization finishes. A stop delivered in that interval is
// already latched, but cleanup cannot commit until initialization reaches the
// shutdown-aware worker. Keep the wait bounded while allowing roughly five
// seconds with the production 50 ms sleeper on a contended host.
const MAX_CLEANUP_POLLS: usize = 100;

/// Outcome of a lock-fenced lifecycle artifact cleanup attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StaleCleanup {
    /// The stale endpoint was proved absent and the exact record was cleared.
    Cleared,
    /// The record or singleton owner changed before cleanup could be committed.
    Superseded,
}

/// Cleans an unowned endpoint and its exact lifecycle record as one operation.
///
/// Production implementations hold the daemon singleton lock across the exact
/// record recheck, socket-first endpoint retirement, and conditional record
/// clear. The lock is reclaim authority independently of process identity:
/// stale and unverified records enter this transaction, while only an exact
/// process identity may enter the signal path. This closes both the replacement
/// race and the legacy-record wedge without addressing an unrelated PID.
pub trait StaleDaemonCleanup {
    /// Reclaims `expected` only while no active daemon holds the singleton lock
    /// and it remains the exact lifecycle record.
    ///
    /// # Errors
    ///
    /// Returns an error when exclusive ownership or endpoint cleanup cannot be
    /// proved. The implementation must retain the record on every such error.
    fn cleanup_if(
        &self,
        store: &dyn DaemonRecordPort,
        expected: &DaemonRecord,
    ) -> io::Result<StaleCleanup>;
}

trait RecordLoader {
    fn load_record(&self) -> io::Result<Option<DaemonRecord>>;
}

impl<F: RecordFile> RecordLoader for DaemonRecordStore<F> {
    fn load_record(&self) -> io::Result<Option<DaemonRecord>> {
        self.load()
    }
}

/// Stop the recorded daemon and report the outcome.
///
/// # Errors
///
/// Returns the store's load error, the terminator's error when a running daemon
/// cannot be signalled, the stale cleanup transaction's error, or a timeout /
/// incomplete-cleanup error after shutdown was requested. A concurrently
/// installed replacement record and endpoint are preserved.
///
/// # Panics
///
/// Never in practice: the `Alive` arm unwraps the record, and `classify` reports
/// `Alive` only when a record is present.
// Unit tests cover every state and error, and the root composition test covers
// `Superseded` with the exact production record/probe/terminator/sleeper types.
// LLVM still counts each generic production/test instantiation independently.
#[coverage(off)] // coverage: reason=generic_monomorphization owner=daemon expires=2027-01-31 tests=production_stop_preserves_a_superseded_stale_record
pub fn stop<F: RecordFile, P: LivenessProbe, T: Terminator, K: Sleeper>(
    store: &DaemonRecordStore<F>,
    probe: &P,
    terminator: &T,
    sleeper: &K,
    stale_cleanup: &dyn StaleDaemonCleanup,
    info: &AppInfo,
) -> io::Result<String> {
    let record = store.load()?;
    let observation = record.as_ref().map_or(
        usagi_core::domain::daemon::DaemonProcessObservation::Unknown,
        |record| probe.observe(record),
    );
    let describe = info.describe();
    match classify(record.as_ref(), observation) {
        DaemonState::Alive => {
            let record = record
                .as_ref()
                .expect("classify reports Alive only for a present record");
            let pid = record.pid;
            terminator.terminate(record)?;
            if wait_for_owner_cleanup(store, probe, sleeper, record)? == OwnerCleanup::NeedsRecovery
            {
                reclaim_stale(store, stale_cleanup, record)?;
            }
            Ok(format!("{describe}: daemon stopped (pid {pid})"))
        }
        DaemonState::Stale(_) | DaemonState::Unverified => {
            let record = record
                .as_ref()
                .expect("classify reports a reclaim candidate only for a present record");
            reclaim_stale(store, stale_cleanup, record)?;
            Ok(format!("{describe}: cleared stale daemon record"))
        }
        DaemonState::Absent => Ok(format!("{describe}: daemon not running")),
    }
}

fn reclaim_stale(
    store: &dyn DaemonRecordPort,
    stale_cleanup: &dyn StaleDaemonCleanup,
    expected: &DaemonRecord,
) -> io::Result<()> {
    match stale_cleanup.cleanup_if(store, expected)? {
        StaleCleanup::Cleared => Ok(()),
        StaleCleanup::Superseded => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "daemon ownership changed during stale cleanup",
        )),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OwnerCleanup {
    Completed,
    NeedsRecovery,
}

fn wait_for_owner_cleanup(
    store: &dyn RecordLoader,
    probe: &dyn LivenessProbe,
    sleeper: &dyn Sleeper,
    expected: &DaemonRecord,
) -> io::Result<OwnerCleanup> {
    for poll in 0..=MAX_CLEANUP_POLLS {
        match store.load_record()? {
            Some(current) if current == *expected => {
                if matches!(
                    probe.observe(expected),
                    usagi_core::domain::daemon::DaemonProcessObservation::Gone
                        | usagi_core::domain::daemon::DaemonProcessObservation::IdentityMismatch
                ) {
                    // The owner may retire, clear, and exit between our record
                    // read and process observation. Recheck the completion fence so
                    // a successful cleanup in that window is not reported as
                    // an incomplete shutdown.
                    return match store.load_record()? {
                        Some(current) if current == *expected => Ok(OwnerCleanup::NeedsRecovery),
                        Some(_) | None => Ok(OwnerCleanup::Completed),
                    };
                }
            }
            Some(_) | None => return Ok(OwnerCleanup::Completed),
        }
        if poll < MAX_CLEANUP_POLLS {
            sleeper.sleep();
        }
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "daemon {} did not complete endpoint cleanup within the shutdown window",
            expected.pid
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::{StaleCleanup, StaleDaemonCleanup, stop as stop_with_cleanup};
    use crate::test_support::{
        FixedProbe, InMemoryRecordFile, NoopReady, NoopSleeper, ObservedAs, RecordingTerminator,
    };
    use crate::usecase::serve::DaemonRecordPort;
    use std::cell::Cell;
    use usagi_core::domain::AppInfo;
    use usagi_core::domain::daemon::{DaemonProcessObservation, DaemonRecord};
    use usagi_core::infrastructure::daemon::{
        DaemonRecordStore, LivenessProbe, RecordFile, Sleeper, Terminator,
    };

    struct FailOnceCleanup {
        calls: Cell<u8>,
        saw_expected: Cell<bool>,
        cleared: Cell<bool>,
    }

    impl StaleDaemonCleanup for FailOnceCleanup {
        fn cleanup_if(
            &self,
            store: &dyn DaemonRecordPort,
            expected: &DaemonRecord,
        ) -> std::io::Result<StaleCleanup> {
            self.calls.set(self.calls.get() + 1);
            self.saw_expected.set(
                store
                    .load()
                    .expect("in-memory record load must succeed")
                    .as_ref()
                    == Some(expected),
            );
            if self.calls.get() == 1 {
                return Err(std::io::Error::other("endpoint cleanup failed"));
            }
            self.cleared.set(
                store
                    .clear_if(expected)
                    .expect("in-memory record clear must succeed"),
            );
            Ok(StaleCleanup::Cleared)
        }
    }

    fn stop<F: RecordFile, P: LivenessProbe, T: Terminator, K: Sleeper>(
        store: &DaemonRecordStore<F>,
        probe: &P,
        terminator: &T,
        sleeper: &K,
        info: &AppInfo,
    ) -> std::io::Result<String> {
        stop_with_cleanup(store, probe, terminator, sleeper, &NoopReady, info)
    }

    fn replacement_of(record: &DaemonRecord) -> DaemonRecord {
        DaemonRecord {
            pid: record.pid,
            process_start_identity: record.process_start_identity.clone(),
            started_at: record.started_at + chrono::Duration::nanoseconds(1),
        }
    }

    struct ReplacingProbe<'a> {
        store: &'a DaemonRecordStore<InMemoryRecordFile>,
        replacement: DaemonRecord,
        observation: DaemonProcessObservation,
    }

    impl LivenessProbe for ReplacingProbe<'_> {
        fn observe(&self, _record: &DaemonRecord) -> DaemonProcessObservation {
            self.store.save(&self.replacement).unwrap();
            self.observation
        }
    }

    struct ReplacingTerminator<'a> {
        store: &'a DaemonRecordStore<InMemoryRecordFile>,
        replacement: DaemonRecord,
    }

    impl Terminator for ReplacingTerminator<'_> {
        fn terminate(&self, _record: &DaemonRecord) -> std::io::Result<()> {
            self.store.save(&self.replacement)
        }
    }

    struct OwnerCleanupSleeper<'a> {
        store: &'a DaemonRecordStore<InMemoryRecordFile>,
        expected: &'a DaemonRecord,
        calls: Cell<u8>,
    }

    impl Sleeper for OwnerCleanupSleeper<'_> {
        fn sleep(&self) {
            assert_eq!(self.store.load().unwrap().as_ref(), Some(self.expected));
            assert!(self.store.clear_if(self.expected).unwrap());
            self.calls.set(self.calls.get() + 1);
        }
    }

    struct DelayedOwnerCleanupSleeper<'a> {
        store: &'a DaemonRecordStore<InMemoryRecordFile>,
        expected: &'a DaemonRecord,
        calls: Cell<usize>,
        clear_after: usize,
    }

    impl Sleeper for DelayedOwnerCleanupSleeper<'_> {
        fn sleep(&self) {
            let calls = self.calls.get() + 1;
            self.calls.set(calls);
            if calls == self.clear_after {
                assert!(self.store.clear_if(self.expected).unwrap());
            }
        }
    }

    struct AliveThenGoneProbe {
        calls: Cell<u8>,
    }

    impl LivenessProbe for AliveThenGoneProbe {
        fn observe(
            &self,
            _record: &DaemonRecord,
        ) -> usagi_core::domain::daemon::DaemonProcessObservation {
            let alive = self.calls.get() == 0;
            self.calls.set(self.calls.get() + 1);
            if alive {
                usagi_core::domain::daemon::DaemonProcessObservation::Exact
            } else {
                usagi_core::domain::daemon::DaemonProcessObservation::Gone
            }
        }
    }

    struct CleanupWhileBecomingGoneProbe<'a> {
        store: &'a DaemonRecordStore<InMemoryRecordFile>,
        expected: &'a DaemonRecord,
        calls: Cell<u8>,
    }

    impl LivenessProbe for CleanupWhileBecomingGoneProbe<'_> {
        fn observe(
            &self,
            _record: &DaemonRecord,
        ) -> usagi_core::domain::daemon::DaemonProcessObservation {
            let calls = self.calls.get();
            self.calls.set(calls + 1);
            if calls == 0 {
                usagi_core::domain::daemon::DaemonProcessObservation::Exact
            } else {
                assert!(self.store.clear_if(self.expected).unwrap());
                usagi_core::domain::daemon::DaemonProcessObservation::Gone
            }
        }
    }

    fn info() -> AppInfo {
        AppInfo {
            name: "usagi",
            version: "0.1.0",
        }
    }

    #[test]
    fn reports_not_running_when_no_record() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let terminator = RecordingTerminator::default();
        assert_eq!(
            stop_with_cleanup(
                &store,
                &FixedProbe(false),
                &terminator,
                &NoopSleeper,
                &NoopReady,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: daemon not running"
        );
        assert_eq!(terminator.terminated(), [] as [u32; 0]);
    }

    #[test]
    fn running_stop_keeps_the_record_until_owner_cleanup_completes() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::new(4321);
        store.save(&record).unwrap();
        let terminator = RecordingTerminator::default();
        let cleanup = OwnerCleanupSleeper {
            store: &store,
            expected: &record,
            calls: Cell::new(0),
        };
        assert_eq!(
            stop(&store, &FixedProbe(true), &terminator, &cleanup, &info(),).unwrap(),
            "usagi v0.1.0: daemon stopped (pid 4321)"
        );
        assert_eq!(terminator.terminated(), vec![4321]);
        assert_eq!(cleanup.calls.get(), 1);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn running_stop_observes_owner_cleanup_before_its_first_poll() {
        let record = DaemonRecord::new(4321);
        let contents = serde_json::to_string(&record).unwrap();
        let store = DaemonRecordStore::new(InMemoryRecordFile::clearing_on_read(&contents, 1));
        let terminator = RecordingTerminator::default();

        assert_eq!(
            stop(
                &store,
                &FixedProbe(true),
                &terminator,
                &NoopSleeper,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: daemon stopped (pid 4321)"
        );
        assert_eq!(terminator.terminated(), vec![4321]);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn running_stop_allows_latched_startup_shutdown_to_finish_within_its_bounded_window() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::new(4321);
        store.save(&record).unwrap();
        // This exceeds the former ~2 s / 40-poll budget and models a signal
        // arriving after record registration but during synchronous startup.
        let cleanup = DelayedOwnerCleanupSleeper {
            store: &store,
            expected: &record,
            calls: Cell::new(0),
            clear_after: 60,
        };

        assert_eq!(
            stop(
                &store,
                &FixedProbe(true),
                &RecordingTerminator::default(),
                &cleanup,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: daemon stopped (pid 4321)"
        );
        assert_eq!(cleanup.calls.get(), 60);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn clears_stale_record_without_terminating() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        store.save(&DaemonRecord::new(4321)).unwrap();
        let terminator = RecordingTerminator::default();
        assert_eq!(
            stop_with_cleanup(
                &store,
                &FixedProbe(false),
                &terminator,
                &NoopSleeper,
                &NoopReady,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: cleared stale daemon record"
        );
        assert_eq!(terminator.terminated(), [] as [u32; 0]);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn stale_cleanup_failure_retains_record_until_a_retry_proves_cleanup() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::new(4321);
        store.save(&record).unwrap();
        let cleanup = FailOnceCleanup {
            calls: Cell::new(0),
            saw_expected: Cell::new(false),
            cleared: Cell::new(false),
        };

        let first = stop_with_cleanup(
            &store,
            &FixedProbe(false),
            &RecordingTerminator::default(),
            &NoopSleeper,
            &cleanup,
            &info(),
        )
        .unwrap_err();
        assert_eq!(first.to_string(), "endpoint cleanup failed");
        assert!(cleanup.saw_expected.get());
        assert!(!cleanup.cleared.get());
        assert_eq!(store.load().unwrap(), Some(record));

        assert_eq!(
            stop_with_cleanup(
                &store,
                &FixedProbe(false),
                &RecordingTerminator::default(),
                &NoopSleeper,
                &cleanup,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: cleared stale daemon record"
        );
        assert_eq!(cleanup.calls.get(), 2);
        assert!(cleanup.saw_expected.get());
        assert!(cleanup.cleared.get());
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn unverified_owner_is_reclaimed_without_signalling() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::new(4321);
        store.save(&record).unwrap();
        let terminator = RecordingTerminator::default();
        assert_eq!(
            stop(
                &store,
                &ObservedAs(DaemonProcessObservation::Unknown),
                &terminator,
                &NoopSleeper,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: cleared stale daemon record"
        );
        assert_eq!(terminator.terminated(), [] as [u32; 0]);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn a_reused_pid_is_reclaimed_without_signalling_its_new_occupant() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::identified(4321, "old-incarnation");
        store.save(&record).unwrap();
        let terminator = RecordingTerminator::default();

        // Some unrelated process now holds pid 4321. The record is reclaimable
        // because the owner is proven gone, so the reclaim runs to completion
        // while the signal count stays zero.
        assert_eq!(
            stop(
                &store,
                &ObservedAs(DaemonProcessObservation::IdentityMismatch),
                &terminator,
                &NoopSleeper,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: cleared stale daemon record"
        );
        assert_eq!(terminator.terminated(), [] as [u32; 0]);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn a_reused_pid_whose_cleanup_fails_keeps_its_record_for_a_retry() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::identified(4321, "old-incarnation");
        store.save(&record).unwrap();
        let cleanup = FailOnceCleanup {
            calls: Cell::new(0),
            saw_expected: Cell::new(false),
            cleared: Cell::new(false),
        };

        let error = stop_with_cleanup(
            &store,
            &ObservedAs(DaemonProcessObservation::IdentityMismatch),
            &RecordingTerminator::default(),
            &NoopSleeper,
            &cleanup,
            &info(),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "endpoint cleanup failed");
        assert_eq!(store.load().unwrap(), Some(record));
    }

    #[test]
    fn a_reused_pid_racing_a_replacement_save_preserves_the_replacement() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let old = DaemonRecord::identified(4321, "old-incarnation");
        let replacement = replacement_of(&old);
        store.save(&old).unwrap();

        // The reclaim decision is made before the lock; a replacement saved in
        // that window must survive it, exactly as for a vanished owner.
        let error = stop_with_cleanup(
            &store,
            &ReplacingProbe {
                store: &store,
                replacement: replacement.clone(),
                observation: DaemonProcessObservation::IdentityMismatch,
            },
            &RecordingTerminator::default(),
            &NoopSleeper,
            &NoopReady,
            &info(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(store.load().unwrap(), Some(replacement));
    }

    #[test]
    fn running_stop_resuming_after_replacement_save_preserves_the_replacement() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let old = DaemonRecord::new(4321);
        let replacement = replacement_of(&old);
        store.save(&old).unwrap();

        assert_eq!(
            stop(
                &store,
                &FixedProbe(true),
                &ReplacingTerminator {
                    store: &store,
                    replacement: replacement.clone(),
                },
                &NoopSleeper,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: daemon stopped (pid 4321)"
        );
        assert_eq!(store.load().unwrap(), Some(replacement));
    }

    #[test]
    fn stale_stop_racing_a_replacement_save_preserves_the_replacement() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let old = DaemonRecord::new(4321);
        let replacement = replacement_of(&old);
        store.save(&old).unwrap();

        let error = stop_with_cleanup(
            &store,
            &ReplacingProbe {
                store: &store,
                replacement: replacement.clone(),
                observation: DaemonProcessObservation::Gone,
            },
            &RecordingTerminator::default(),
            &NoopSleeper,
            &NoopReady,
            &info(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(store.load().unwrap(), Some(replacement));
    }

    #[test]
    fn propagates_terminate_error_and_keeps_record() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::new(4321);
        store.save(&record).unwrap();
        let terminator = RecordingTerminator::failing();
        assert!(
            stop(
                &store,
                &FixedProbe(true),
                &terminator,
                &NoopSleeper,
                &info(),
            )
            .is_err()
        );
        // The stop failed before clearing, so the record survives for a retry.
        assert_eq!(store.load().unwrap(), Some(record));
    }

    #[test]
    fn propagates_load_error() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::with("not json"));
        let terminator = RecordingTerminator::default();
        assert!(
            stop(
                &store,
                &FixedProbe(true),
                &terminator,
                &NoopSleeper,
                &info(),
            )
            .is_err()
        );
    }

    #[test]
    fn propagates_stale_record_clear_error_and_preserves_the_record() {
        let record = DaemonRecord::new(4321);
        let contents = serde_json::to_string(&record).unwrap();
        let store = DaemonRecordStore::new(InMemoryRecordFile::failing_remove(&contents));

        let error = stop(
            &store,
            &FixedProbe(false),
            &RecordingTerminator::default(),
            &NoopSleeper,
            &info(),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "remove failed");
        assert_eq!(store.load().unwrap(), Some(record));
    }

    #[test]
    fn propagates_owner_cleanup_load_error_and_preserves_the_record() {
        let record = DaemonRecord::new(4321);
        let contents = serde_json::to_string(&record).unwrap();
        let store = DaemonRecordStore::new(InMemoryRecordFile::failing_read_on(&contents, 1));

        let error = stop(
            &store,
            &FixedProbe(true),
            &RecordingTerminator::default(),
            &NoopSleeper,
            &info(),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "read failed");
        assert_eq!(store.load().unwrap(), Some(record));
    }

    #[test]
    fn propagates_owner_cleanup_recheck_error_and_preserves_the_record() {
        let record = DaemonRecord::new(4321);
        let contents = serde_json::to_string(&record).unwrap();
        let store = DaemonRecordStore::new(InMemoryRecordFile::failing_read_on(&contents, 2));

        let error = stop(
            &store,
            &AliveThenGoneProbe {
                calls: Cell::new(0),
            },
            &RecordingTerminator::default(),
            &NoopSleeper,
            &info(),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "read failed");
        assert_eq!(store.load().unwrap(), Some(record));
    }

    #[test]
    fn owner_exit_before_cleanup_is_recovered_in_the_same_stop() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::new(4321);
        store.save(&record).unwrap();
        let terminator = RecordingTerminator::default();
        assert_eq!(
            stop(
                &store,
                &AliveThenGoneProbe {
                    calls: Cell::new(0),
                },
                &terminator,
                &NoopSleeper,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: daemon stopped (pid 4321)"
        );
        assert_eq!(terminator.terminated(), vec![record.pid]);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn owner_cleanup_between_record_and_process_observation_is_successful() {
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::new(4321);
        store.save(&record).unwrap();
        let probe = CleanupWhileBecomingGoneProbe {
            store: &store,
            expected: &record,
            calls: Cell::new(0),
        };

        assert_eq!(
            stop(
                &store,
                &probe,
                &RecordingTerminator::default(),
                &NoopSleeper,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: daemon stopped (pid 4321)"
        );
        assert_eq!(probe.calls.get(), 2);
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn owner_replaced_between_record_and_gone_observation_completes_without_reclaiming() {
        struct ReplaceWhileBecomingGoneProbe<'a> {
            store: &'a DaemonRecordStore<InMemoryRecordFile>,
            replacement: DaemonRecord,
            calls: Cell<u8>,
        }
        impl LivenessProbe for ReplaceWhileBecomingGoneProbe<'_> {
            fn observe(&self, _record: &DaemonRecord) -> DaemonProcessObservation {
                let calls = self.calls.get();
                self.calls.set(calls + 1);
                if calls == 0 {
                    DaemonProcessObservation::Exact
                } else {
                    self.store.save(&self.replacement).unwrap();
                    DaemonProcessObservation::Gone
                }
            }
        }
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let old = DaemonRecord::new(4321);
        let replacement = replacement_of(&old);
        store.save(&old).unwrap();
        let probe = ReplaceWhileBecomingGoneProbe {
            store: &store,
            replacement: replacement.clone(),
            calls: Cell::new(0),
        };
        assert_eq!(
            stop(
                &store,
                &probe,
                &RecordingTerminator::default(),
                &NoopSleeper,
                &info(),
            )
            .unwrap(),
            "usagi v0.1.0: daemon stopped (pid 4321)"
        );
        assert_eq!(store.load().unwrap(), Some(replacement));
    }

    #[test]
    fn times_out_while_a_signalled_owner_keeps_its_record() {
        struct CountingSleeper(Cell<usize>);
        impl Sleeper for CountingSleeper {
            fn sleep(&self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let store = DaemonRecordStore::new(InMemoryRecordFile::default());
        let record = DaemonRecord::new(4321);
        store.save(&record).unwrap();
        let sleeper = CountingSleeper(Cell::new(0));
        let error = stop(
            &store,
            &FixedProbe(true),
            &RecordingTerminator::default(),
            &sleeper,
            &info(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(sleeper.0.get(), super::MAX_CLEANUP_POLLS);
        assert_eq!(store.load().unwrap(), Some(record));
    }
}
