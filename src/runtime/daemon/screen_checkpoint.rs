//! Daemon runtime coordinator for durable semantic screen checkpoints.
//!
//! Runs off the PTY output hot path: periodically inspects live terminal
//! output revisions, captures only due semantic screens under a brief owner
//! lock, writes immutable objects to `<data-dir>/daemon/screens/` (C1),
//! commits pointers onto the owning shard records (C2), flushes all live
//! screens before graceful shutdown, and garbage-collects unreferenced objects
//! (C3).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use usagi_core::domain::id::{DaemonGeneration, TerminalId, TerminalRef};
use usagi_core::domain::terminal_launch::ScreenCheckpointRef;
use usagi_core::usecase::vt_screen::ScreenCheckpoint;
use usagi_daemon::infrastructure::screen_checkpoint_store::FsScreenCheckpointStore;
use usagi_daemon::usecase::authority::admission::{AdmissionGate, LeaseClass};
use usagi_daemon::usecase::authority::registry::{GenerationRegistry, RegistryDocument};
use usagi_daemon::usecase::generation::GenerationRole;
use usagi_daemon::usecase::screen_checkpoint::{
    CheckpointThrottle, DEFAULT_CHECKPOINT_MIN_INTERVAL, DEFAULT_CHECKPOINT_QUIESCENCE,
    HistoryCheckpointReader, PersistedScreenCheckpoint, ScreenCheckpointError,
    ScreenCheckpointService,
};
use usagi_daemon::usecase::shutdown::{BackgroundWorker, ShutdownRequest};

use super::{SharedAgentRuntime, SharedTerminalRuntime};

/// Default aggregate byte budget for durable screen checkpoint objects under
/// `<data-dir>/daemon/screens/`.
pub(super) const DEFAULT_SCREEN_CHECKPOINT_BUDGET_BYTES: u64 = 16 * 1024 * 1024;

/// Polling cadence of the background checkpoint persistence worker.
pub(super) const SCREEN_CHECKPOINT_TICK: Duration = Duration::from_secs(2);

/// Daemon-wide coordinator owning the immutable screen checkpoint store and
/// per-terminal throttle state.
pub(super) struct SharedScreenCheckpointRuntime {
    /// Outer gate serializing C1/C2 checkpoint persistence against C3 GC so a
    /// freshly written checkpoint cannot be collected before C2 commits.
    gc_gate: Mutex<()>,
    service: Mutex<ScreenCheckpointService<FsScreenCheckpointStore>>,
    throttle: Mutex<CheckpointThrottle>,
    started_at: Instant,
}

impl SharedScreenCheckpointRuntime {
    /// Open the default checkpoint store rooted at `<data_dir>/daemon/screens`.
    pub(super) fn open(data_dir: &Path) -> Self {
        Self::with_policy(
            data_dir,
            DEFAULT_SCREEN_CHECKPOINT_BUDGET_BYTES,
            DEFAULT_CHECKPOINT_MIN_INTERVAL,
            DEFAULT_CHECKPOINT_QUIESCENCE,
        )
    }

    /// Open a checkpoint store with explicit byte budget and throttle timings.
    pub(super) fn with_policy(
        data_dir: &Path,
        max_total_bytes: u64,
        min_interval: Duration,
        quiescence: Duration,
    ) -> Self {
        Self {
            gc_gate: Mutex::new(()),
            service: Mutex::new(ScreenCheckpointService::new(
                FsScreenCheckpointStore::new(data_dir),
                max_total_bytes,
            )),
            throttle: Mutex::new(CheckpointThrottle::new(min_interval, quiescence)),
            started_at: Instant::now(),
        }
    }

    /// Persist a single captured screen checkpoint using the C1 -> C2 contract
    /// (immutable write first, caller commits shard pointer second).
    pub(super) fn persist_one(
        &self,
        terminal_id: TerminalId,
        revision: u64,
        checkpoint: &ScreenCheckpoint,
    ) -> Result<ScreenCheckpointRef, ScreenCheckpointError> {
        let mut service = self.service.lock().map_err(store_unavailable)?;
        let (reference, _) =
            service.save_checkpoint(terminal_id, revision, Utc::now(), checkpoint)?;
        Ok(reference)
    }

    /// Decide which `(terminal, revision)` pairs are due according to the
    /// throttle policy and drop tracking state for non-live terminals.
    pub(super) fn select_due(
        &self,
        agent_live: &[(TerminalRef, u64)],
        generic_live: &[(TerminalRef, u64)],
        force_all: bool,
    ) -> (Vec<TerminalRef>, Vec<TerminalRef>, Duration) {
        let now = self.started_at.elapsed();
        let mut throttle = self
            .throttle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut live_ids = BTreeSet::new();
        let mut due_agents = Vec::new();
        for (terminal, revision) in agent_live {
            live_ids.insert(terminal.terminal_id);
            if throttle.should_persist(terminal.terminal_id, *revision, now) || force_all {
                due_agents.push(terminal.clone());
            }
        }
        let mut due_generic = Vec::new();
        for (terminal, revision) in generic_live {
            live_ids.insert(terminal.terminal_id);
            if throttle.should_persist(terminal.terminal_id, *revision, now) || force_all {
                due_generic.push(terminal.clone());
            }
        }
        throttle.retain_live(&live_ids);
        (due_agents, due_generic, now)
    }

    /// Mark one terminal revision as durably persisted at monotonic time `now`.
    pub(super) fn mark_persisted(&self, terminal_id: TerminalId, revision: u64, now: Duration) {
        self.throttle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_persisted(terminal_id, revision, now);
    }

    /// C3: delete stored checkpoint objects absent from `referenced`.
    pub(super) fn gc_referenced(
        &self,
        referenced: &BTreeSet<(TerminalId, String)>,
    ) -> Result<usize, ScreenCheckpointError> {
        self.service
            .lock()
            .map_err(store_unavailable)?
            .gc_unreferenced(referenced)
    }

    /// Persist every live terminal whose throttle or quiescence window is due.
    pub(super) fn persist_due(
        &self,
        agent: &SharedAgentRuntime,
        terminal: &SharedTerminalRuntime,
    ) -> usize {
        self.persist_pass(agent, terminal, false)
    }

    /// Flush every live terminal regardless of throttle window (used on
    /// graceful shutdown so restart always retains the last observed screen).
    pub(super) fn flush_all(
        &self,
        agent: &SharedAgentRuntime,
        terminal: &SharedTerminalRuntime,
    ) -> usize {
        self.persist_pass(agent, terminal, true)
    }

    fn persist_captured(
        &self,
        terminal_id: TerminalId,
        captured: Option<(u64, ScreenCheckpoint)>,
        now: Duration,
        commit: &mut dyn FnMut(ScreenCheckpointRef) -> Option<bool>,
    ) -> bool {
        let Some((revision, checkpoint)) = captured else {
            return false;
        };
        let Ok(reference) = self.persist_one(terminal_id, revision, &checkpoint) else {
            return false;
        };
        let Some(committed) = commit(reference) else {
            return false;
        };
        self.mark_persisted(terminal_id, revision, now);
        committed
    }

    fn persist_pass(
        &self,
        agent: &SharedAgentRuntime,
        terminal: &SharedTerminalRuntime,
        force_all: bool,
    ) -> usize {
        let _gc_guard = self
            .gc_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let agent_live = agent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_screen_revisions();
        let generic_live = terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_screen_revisions();
        let (due_agents, due_generic, now) = self.select_due(&agent_live, &generic_live, force_all);
        let mut persisted = 0;

        for target in due_agents {
            let captured = agent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .capture_screen_checkpoint(&target);
            persisted += usize::from(self.persist_captured(
                target.terminal_id,
                captured,
                now,
                &mut |reference| {
                    agent
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .record_screen_checkpoint(&target, reference)
                        .ok()
                },
            ));
        }

        for target in due_generic {
            let captured = terminal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .capture_screen_checkpoint(&target);
            persisted += usize::from(self.persist_captured(
                target.terminal_id,
                captured,
                now,
                &mut |reference| {
                    terminal
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .record_screen_checkpoint(&target, reference)
                        .ok()
                },
            ));
        }

        persisted
    }

    /// Collect all unreferenced checkpoint objects after consulting both owners.
    ///
    /// Serialized against `persist_pass` via `gc_gate` and gated on sole-active
    /// generation authority (holding an `ActiveControl` lease while checking
    /// `GenerationRegistry`) so a rollover never deletes checkpoints belonging
    /// to another live generation.
    pub(super) fn gc_from_owners(
        &self,
        agent: &SharedAgentRuntime,
        terminal: &SharedTerminalRuntime,
        gate: &AdmissionGate,
        registry: &GenerationRegistry,
    ) -> usize {
        let _gc_guard = self
            .gc_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Ok(_lease) = gate.acquire(LeaseClass::ActiveControl) else {
            return 0;
        };
        let Ok(snapshot) = registry.load() else {
            return 0;
        };
        if !sole_active_for_screen_gc(snapshot.document(), gate.generation()) {
            return 0;
        }
        let mut referenced = agent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .referenced_screen_checkpoints();
        referenced.extend(
            terminal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .referenced_screen_checkpoints(),
        );
        self.gc_referenced(&referenced).unwrap_or(0)
    }
}

fn sole_active_for_screen_gc(
    document: &RegistryDocument,
    own_generation: DaemonGeneration,
) -> bool {
    document.handoff.is_none()
        && document.generations.iter().all(|entry| {
            entry.generation == own_generation || entry.role == GenerationRole::Retired
        })
}

fn store_unavailable<T>(_: T) -> ScreenCheckpointError {
    ScreenCheckpointError::StoreUnavailable
}

impl HistoryCheckpointReader for SharedScreenCheckpointRuntime {
    fn load_verified(
        &self,
        terminal_id: TerminalId,
        reference: &ScreenCheckpointRef,
    ) -> Result<PersistedScreenCheckpoint, ScreenCheckpointError> {
        self.service
            .lock()
            .map_err(store_unavailable)?
            .load_verified(terminal_id, reference)
    }
}

/// Start the daemon background worker that periodically persists due live
/// screens and flushes all live screens once when graceful shutdown begins.
pub(super) fn start_screen_checkpoint_worker(
    checkpoints: Arc<SharedScreenCheckpointRuntime>,
    agent: SharedAgentRuntime,
    terminal: SharedTerminalRuntime,
    shutdown: Arc<ShutdownRequest>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    spawn_screen_checkpoint_worker(
        {
            let checkpoints = Arc::clone(&checkpoints);
            let agent = Arc::clone(&agent);
            let terminal = Arc::clone(&terminal);
            Box::new(move || {
                let _ = checkpoints.persist_due(&agent, &terminal);
            })
        },
        Box::new(move || {
            let _ = checkpoints.flush_all(&agent, &terminal);
        }),
        shutdown,
        SCREEN_CHECKPOINT_TICK,
    )
}

fn spawn_screen_checkpoint_worker(
    mut persist_tick: Box<dyn FnMut() + Send>,
    flush_on_shutdown: Box<dyn FnOnce() + Send>,
    shutdown: Arc<ShutdownRequest>,
    tick: Duration,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("usagi-screen-checkpoint".to_owned())
        .spawn(move || {
            let worker_health =
                shutdown.monitor_background_worker(BackgroundWorker::ScreenCheckpoint);
            while !shutdown.is_requested() {
                persist_tick();
                if shutdown.wait_for_tick(tick) {
                    break;
                }
            }
            flush_on_shutdown();
            worker_health.finish_planned();
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use usagi_core::domain::id::{
        DaemonGeneration, TerminalId, TerminalRef, WorkspaceId, WorktreeId,
    };
    use usagi_core::usecase::vt_screen::VtScreen;
    use usagi_daemon::usecase::screen_checkpoint::{
        HistoryCheckpointReader, ScreenCheckpointError,
    };
    use usagi_daemon::usecase::shutdown::ShutdownRequest;

    use super::{SharedScreenCheckpointRuntime, spawn_screen_checkpoint_worker, store_unavailable};

    fn terminal_ref() -> TerminalRef {
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: WorkspaceId::new(),
            session_id: None,
            worktree_id: WorktreeId::new(),
        }
    }

    #[test]
    fn runtime_persists_verifies_throttles_and_gcs_screen_checkpoints() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = SharedScreenCheckpointRuntime::open(tmp.path());

        let mut screen = VtScreen::new(4, 24);
        screen.advance(b"build passed\r\n");
        let cp = screen.checkpoint();

        let agent_t = terminal_ref();
        let generic_t = terminal_ref();

        let (due_agents, due_generic, now) =
            runtime.select_due(&[(agent_t.clone(), 12)], &[(generic_t.clone(), 4)], false);
        assert_eq!(due_agents, vec![agent_t.clone()]);
        assert_eq!(due_generic, vec![generic_t.clone()]);

        let agent_ref = runtime.persist_one(agent_t.terminal_id, 12, &cp).unwrap();
        let generic_ref = runtime.persist_one(generic_t.terminal_id, 4, &cp).unwrap();
        runtime.mark_persisted(agent_t.terminal_id, 12, now);
        runtime.mark_persisted(generic_t.terminal_id, 4, now);

        // Immediately checking the same revisions is throttled unless forced.
        let (throttled_agents, throttled_generic, _) =
            runtime.select_due(&[(agent_t.clone(), 12)], &[(generic_t.clone(), 4)], false);
        assert_eq!(throttled_agents, []);
        assert_eq!(throttled_generic, []);
        let (forced_agents, forced_generic, _) =
            runtime.select_due(&[(agent_t.clone(), 12)], &[(generic_t.clone(), 4)], true);
        assert_eq!(forced_agents, vec![agent_t.clone()]);
        assert_eq!(forced_generic, vec![generic_t.clone()]);

        // Verified read returns exact screen.
        let loaded = runtime
            .load_verified(agent_t.terminal_id, &agent_ref)
            .unwrap();
        assert_eq!(loaded.revision, 12);
        assert_eq!(loaded.checkpoint, cp);

        // GC keeps only referenced digest.
        let keep = BTreeSet::from([(agent_t.terminal_id, agent_ref.digest.clone())]);
        assert_eq!(runtime.gc_referenced(&keep).unwrap(), 1);
        assert_eq!(
            runtime.load_verified(generic_t.terminal_id, &generic_ref),
            Err(ScreenCheckpointError::Missing)
        );

        // persist_captured handles missing capture, budget failure, C2 commit failure, and success.
        let mut commit_ok = |_| Some(true);
        assert!(!runtime.persist_captured(agent_t.terminal_id, None, now, &mut commit_ok));
        let zero_budget = SharedScreenCheckpointRuntime::with_policy(
            tmp.path(),
            0,
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert!(!zero_budget.persist_captured(
            agent_t.terminal_id,
            Some((1, cp.clone())),
            now,
            &mut commit_ok,
        ));
        let retry_t = terminal_ref();
        assert!(!runtime.persist_captured(
            retry_t.terminal_id,
            Some((7, cp.clone())),
            now,
            &mut |_| None,
        ));
        // Because C2 commit failed, retry_t is not marked persisted and remains due immediately.
        let (due_retry, _, _) = runtime.select_due(&[(retry_t.clone(), 7)], &[], false);
        assert_eq!(due_retry, vec![retry_t]);
        assert!(runtime.persist_captured(agent_t.terminal_id, Some((13, cp)), now, &mut commit_ok));
        assert_eq!(
            store_unavailable(()),
            ScreenCheckpointError::StoreUnavailable
        );
    }

    #[test]
    fn screen_checkpoint_worker_ticks_and_flushes_once_on_shutdown() {
        let shutdown = Arc::new(ShutdownRequest::new());
        let ticks = Arc::new(AtomicUsize::new(0));
        let flushes = Arc::new(AtomicUsize::new(0));
        let ticks_worker = Arc::clone(&ticks);
        let flushes_worker = Arc::clone(&flushes);
        let shutdown_worker = Arc::clone(&shutdown);

        let handle = spawn_screen_checkpoint_worker(
            Box::new(move || {
                let count = ticks_worker.fetch_add(1, Ordering::SeqCst) + 1;
                if count >= 2 {
                    shutdown_worker.request();
                }
            }),
            Box::new(move || {
                flushes_worker.fetch_add(1, Ordering::SeqCst);
            }),
            Arc::clone(&shutdown),
            Duration::from_millis(2),
        )
        .unwrap();
        handle.join().unwrap();

        assert_eq!(ticks.load(Ordering::SeqCst), 2);
        assert_eq!(flushes.load(Ordering::SeqCst), 1);
    }
}
