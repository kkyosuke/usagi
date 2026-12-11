//! Daemon-owned, terminal-only launch orchestration.
//!
//! The IPC-facing request selects only a trusted profile. This coordinator
//! never accepts a shell command, argv, or client-provided environment.

#![allow(
    clippy::implicit_clone,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::needless_pass_by_value,
    clippy::similar_names,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::unused_self
)] // Injected daemon ports make these boundary signatures part of the contract.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use usagi_core::domain::{
    id::{
        ClientId, CompletionFence, ConnectionId, OperationId, SessionId, TerminalContinuationRef,
        TerminalId, TerminalRef, TerminalResumeSourceId, WorkspaceId,
    },
    terminal_launch::{
        DurableTerminalLaunchSnapshot, ResolvedTerminalLaunch, ScreenCheckpointRef,
        TerminalInventoryEntry, TerminalKind, TerminalLaunchRequest, TerminalLaunchValidationError,
        TerminalResumeTarget, canonical_launch_digest, canonical_resume_digest,
    },
    terminal_retention::{AdmissionRejection, EvictionReason, FinalLookup, RetainedFinal},
};
use usagi_core::usecase::vt_screen::ScreenCheckpoint;

use super::{
    generation::{ProcessIdentity, ProcessObservation},
    resources::StoreError,
    restore_plan::GenericTerminalRestoreEntry,
    terminal::{
        Attached, Geometry, InputAck, InputRequest, Output, PtyWriter, RegistryError, Snapshot,
        SpawnFailure, TerminalReconcileState, TerminalRegistry, TerminalRuntimeState,
    },
    terminal_retention_ipc::{RESTORED_FINAL_BYTES, SharedTerminalRetention},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableTerminalRecord {
    pub terminal: TerminalRef,
    pub operation: CompletionFence,
    pub launch: DurableTerminalLaunchSnapshot,
    pub state: TerminalRuntimeState,
    pub process: Option<ProcessIdentity>,
    /// Canonical intent digest of the launch this record was created for. It is
    /// what proves a repeated producer `OperationId` carries the *same* request,
    /// so a replay answers with this terminal and a different intent is refused
    /// (#518). Absent on records written before the producer id reached the wire;
    /// such a record can never prove a replay and therefore refuses one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_digest: Option<String>,
    /// Public generic terminal lineage identity across daemon restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<TerminalContinuationRef>,
    /// Opaque public identity of this runtime as a future resume source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_source: Option<TerminalResumeSourceId>,
    /// Source incarnation resumed to produce this runtime, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<TerminalResumeSourceId>,
    /// Replacement terminal that consumed this source, preventing duplicate resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<TerminalRef>,
    /// Latest immutable durable screen checkpoint reference committed for this terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_checkpoint: Option<ScreenCheckpointRef>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalStoreSnapshot {
    #[serde(default = "TerminalStoreSnapshot::current_schema_version")]
    pub schema_version: u16,
    pub records: Vec<DurableTerminalRecord>,
}
impl Default for TerminalStoreSnapshot {
    fn default() -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            records: Vec::new(),
        }
    }
}
impl TerminalStoreSnapshot {
    pub const SCHEMA_VERSION: u16 = 1;

    const fn current_schema_version() -> u16 {
        Self::SCHEMA_VERSION
    }

    /// Validates and projects records whose PTY owner died with the previous daemon.
    pub fn reconcile_after_daemon_restart(mut self) -> Result<(Self, usize), GenericTerminalError> {
        self.validate()?;
        let mut interrupted = 0;
        for record in &mut self.records {
            if record.state == TerminalRuntimeState::Reserved
                || record.state == TerminalRuntimeState::Running
                || matches!(record.state, TerminalRuntimeState::ReconcileRequired(_))
            {
                record.state = TerminalRuntimeState::ReconcileRequired(
                    TerminalReconcileState::IdentityUnknown,
                );
                interrupted += 1;
            }
        }
        Ok((self, interrupted))
    }

    fn validate(&self) -> Result<(), GenericTerminalError> {
        if self.schema_version != Self::SCHEMA_VERSION {
            return Err(GenericTerminalError::InvalidSnapshot);
        }
        let mut keys = std::collections::BTreeSet::new();
        for record in &self.records {
            let terminal = &record.terminal;
            let scope = &record.launch.request.scope;
            if record.launch.schema_version != DurableTerminalLaunchSnapshot::SCHEMA_VERSION
                || !keys.insert(terminal.terminal_id.as_str())
                || terminal.workspace_id != scope.workspace_id
                || terminal.session_id != scope.session_id
                || terminal.worktree_id != scope.worktree_id
                || terminal.workspace_id != record.operation.workspace_id
                || terminal.session_id != record.operation.session_id
                || terminal.daemon_generation != record.operation.owner_daemon_generation
            {
                return Err(GenericTerminalError::InvalidSnapshot);
            }
        }
        Ok(())
    }
}
pub trait TerminalStore {
    fn save(&mut self, snapshot: TerminalStoreSnapshot) -> Result<(), StoreError>;
}
/// Resolves a code-defined profile or trusted local settings once, before spawn.
pub trait TerminalProfileResolver {
    /// Checks code-defined profile metadata without external I/O or resolving
    /// configured environment values. Admission still resolves the profile
    /// immediately before spawn.
    fn validate_request(
        &self,
        _request: &TerminalLaunchRequest,
    ) -> Result<(), TerminalLaunchValidationError> {
        Ok(())
    }

    fn resolve(
        &mut self,
        request: &TerminalLaunchRequest,
    ) -> Result<ResolvedTerminalLaunch, TerminalLaunchValidationError>;
}
pub trait GenericPtySpawner {
    fn spawn(
        &mut self,
        launch: &ResolvedTerminalLaunch,
        terminal: &TerminalRef,
        geometry: Geometry,
    ) -> Result<ProcessIdentity, SpawnFailure>;

    /// Terminate and reap the exact daemon-owned PTY process.
    fn terminate_reap(&mut self, _terminal: &TerminalRef) -> Result<(), GenericTerminateReapError> {
        Err(GenericTerminateReapError)
    }

    /// Whether the shell itself is the PTY's foreground process group, that is,
    /// it sits at its prompt with no foreground job.
    ///
    /// `None` means the adapter cannot tell. The idle pass reads that as a
    /// running job, so an unknown terminal is never closed.
    fn shell_is_foreground(&mut self, _terminal: &TerminalRef) -> Option<bool> {
        None
    }

    /// Whether the shell is the only process attached to its PTY, that is, it
    /// has no background job, no suspended job, and no other process that still
    /// uses the terminal.
    ///
    /// The foreground process group alone cannot see those: a shell that put a
    /// job in the background is back at its prompt. `None` means the adapter
    /// cannot tell, which the idle pass reads as a process that is still there.
    fn shell_is_alone(&mut self, _terminal: &TerminalRef) -> Option<bool> {
        None
    }
}

/// Longest time one idle pass adds to a terminal's idle time.
///
/// The idle pass counts idle time itself, by the time since the pass before
/// it, instead of comparing wall-clock timestamps. The composition root runs it
/// every few minutes, so a longer gap means the daemon was not observing: the
/// machine was suspended, the wall clock was moved, or the automatic close was
/// disabled. Such a gap is counted as this much and no more, so time nobody
/// could have used the shell in never closes it.
pub const IDLE_PASS_MAX_STEP: Duration = Duration::from_mins(15);

/// One generic terminal the idle pass closed, and how long it had been idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleTerminalClose {
    pub terminal: TerminalRef,
    pub idle: Duration,
}

/// The effects of one idle pass over the generic terminals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdleTerminalCloseReport {
    /// Terminals terminated, reaped, and forgotten by this pass.
    pub closed: Vec<IdleTerminalClose>,
    /// Idle terminals left running because their child could not be reaped.
    pub deferred: usize,
}

/// Exact generic-terminal termination or reaping could not be completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenericTerminateReapError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenericTerminalError {
    Launch(TerminalLaunchValidationError),
    TerminalAlreadyExists,
    ScopeMismatch,
    ConcurrencyExhausted,
    Terminal(RegistryError),
    Store,
    /// The durable operation ledger refused a fresh reservation without writing.
    RetentionBackpressure,
    InvalidSnapshot,
    SpawnFailed,
    ReconcileRequired(TerminalReconcileState),
    UnknownTerminal,
    TerminalGenerationMismatch,
    /// The aggregate retention budget cannot reserve this launch's worst-case
    /// final, so the launch is refused before any PTY is spawned (#526).
    RetentionExhausted(AdmissionRejection),
    /// The terminal existed, and its final was collected by aggregate
    /// retention. It is never answered as unknown or with another terminal's
    /// history.
    FinalEvicted(EvictionReason),
    /// A resume target was already consumed, has a live runtime in its lineage,
    /// or is not in an interrupted resumable state.
    ResumeConflict(&'static str),
}

/// Owns generic shell PTYs. It has no `AgentRuntimeId` or adapter hook path.
#[derive(Debug)]
pub struct GenericTerminalCoordinator {
    limit: usize,
    records: BTreeMap<String, DurableTerminalRecord>,
    terminals: TerminalRegistry,
    retention: SharedTerminalRetention,
    /// How long each running terminal has been idle, as counted by the idle
    /// passes ([`Self::close_idle_terminals`]). It is in-memory only.
    ///
    /// Activity — a launch, a client attach, input written to the terminal, or
    /// output it produced — removes the entry. A pass that meets a terminal
    /// without an entry starts it at zero, so neither an unknown history nor
    /// the time before the activity is ever read as idle time.
    idle_ms: BTreeMap<String, u64>,
    /// Wall-clock time of the last idle pass, or of this owner's creation.
    last_idle_pass_ms: u64,
    /// Terminals a close terminated and reaped, or found already exited
    /// ([`Self::exit_was_observed`]), but did not forget: the save that
    /// publishes their terminal state failed, or another terminal of the same
    /// close could not be reaped. Their records are `Reclaimed` and wait
    /// for [`Self::finish_unsaved_closes`], whichever close they came from.
    unsaved_closes: BTreeSet<String>,
    /// A close forgot its records in memory, but the save that removes them
    /// from the store failed.
    unsaved_forget: bool,
    /// Exited terminals this owner registered in `retention`, so GC still
    /// sweeps them even if their eviction marker aged out of the bounded window.
    retention_finals: BTreeSet<TerminalRef>,
}
impl GenericTerminalCoordinator {
    #[must_use]
    pub fn new(limit: usize, journal_limit: usize, input_cache_limit: usize) -> Self {
        Self::with_retention(
            limit,
            journal_limit,
            input_cache_limit,
            SharedTerminalRetention::new(),
        )
    }
    /// Builds an owner bound to the daemon-wide retention authority so its
    /// finals share one aggregate budget with the Agent owner's (#526).
    #[must_use]
    pub fn with_retention(
        limit: usize,
        journal_limit: usize,
        input_cache_limit: usize,
        retention: SharedTerminalRetention,
    ) -> Self {
        Self {
            limit,
            records: BTreeMap::new(),
            terminals: TerminalRegistry::new(journal_limit, input_cache_limit),
            last_idle_pass_ms: retention.now_ms(),
            retention,
            idle_ms: BTreeMap::new(),
            unsaved_closes: BTreeSet::new(),
            unsaved_forget: false,
            retention_finals: BTreeSet::new(),
        }
    }
    pub fn from_snapshot(
        limit: usize,
        journal_limit: usize,
        input_cache_limit: usize,
        snapshot: TerminalStoreSnapshot,
    ) -> Result<Self, GenericTerminalError> {
        Self::from_snapshot_with_retention(
            limit,
            journal_limit,
            input_cache_limit,
            snapshot,
            SharedTerminalRetention::new(),
        )
    }
    /// Restores durable records and re-imports their finals into the shared
    /// retention accounting, which is derived state a restart rebuilds. Records
    /// that predate the aggregate budget are migrated here and become ordinary
    /// collection candidates.
    pub fn from_snapshot_with_retention(
        limit: usize,
        journal_limit: usize,
        input_cache_limit: usize,
        snapshot: TerminalStoreSnapshot,
        retention: SharedTerminalRetention,
    ) -> Result<Self, GenericTerminalError> {
        snapshot.validate()?;
        if snapshot.records.iter().any(|record| {
            matches!(
                record.state,
                TerminalRuntimeState::Reserved | TerminalRuntimeState::Running
            ) || matches!(
                record.state,
                TerminalRuntimeState::ReconcileRequired(state)
                    if state != TerminalReconcileState::IdentityUnknown
            )
        }) {
            return Err(GenericTerminalError::InvalidSnapshot);
        }
        let records = snapshot
            .records
            .into_iter()
            .map(|record| (record.terminal.terminal_id.as_str(), record))
            .collect::<BTreeMap<_, _>>();
        let restored_at = retention.now();
        let mut retention_finals = BTreeSet::new();
        for record in records.values() {
            if record.state == TerminalRuntimeState::Exited {
                retention.import_existing(RetainedFinal::new(
                    record.terminal.clone(),
                    TerminalKind::Terminal,
                    RESTORED_FINAL_BYTES,
                    restored_at,
                ));
                retention_finals.insert(record.terminal.clone());
            }
        }
        Ok(Self {
            limit,
            records,
            terminals: TerminalRegistry::new(journal_limit, input_cache_limit),
            last_idle_pass_ms: retention.now_ms(),
            retention,
            idle_ms: BTreeMap::new(),
            unsaved_closes: BTreeSet::new(),
            unsaved_forget: false,
            retention_finals,
        })
    }
    pub fn launch(
        &mut self,
        request: &TerminalLaunchRequest,
        terminal: TerminalRef,
        operation: CompletionFence,
        geometry: Geometry,
        resolver: &mut dyn TerminalProfileResolver,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> Result<(), GenericTerminalError> {
        self.validate_scope(request, &terminal, &operation)?;
        let key = terminal.terminal_id.as_str();
        if self.records.contains_key(&key) {
            return Err(GenericTerminalError::TerminalAlreadyExists);
        }
        self.ensure_launch_capacity()?;
        // Reserve the worst-case final this runtime will leave behind before
        // anything is spawned. An exhausted aggregate budget refuses the launch
        // here instead of dropping somebody else's protected final later.
        let reserved_fresh = self
            .retention
            .reserve_fresh(&terminal)
            .map_err(GenericTerminalError::RetentionExhausted)?;
        // Applying the collection the reservation may have triggered keeps the
        // records, the journals, and the accounting converged.
        self.collect_garbage(store);
        let outcome = self.launch_admitted(
            request,
            terminal.clone(),
            operation,
            geometry,
            resolver,
            store,
            spawner,
        );
        if outcome.is_err() && reserved_fresh {
            // No final will ever be committed for a refused or failed launch.
            self.retention.release(&terminal);
        }
        outcome
    }

    /// The record created for one producer launch operation, if this owner still
    /// holds it. It is how a repeated `Launch` is answered without spawning: the
    /// caller compares the recorded canonical digest before replaying (#518).
    #[must_use]
    pub fn launch_by_operation(&self, operation: &OperationId) -> Option<&DurableTerminalRecord> {
        self.records
            .values()
            .find(|record| record.operation.operation_id == *operation)
    }

    /// Resumes an interrupted generic terminal by spawning a fresh PTY inside
    /// the same durable lineage (`continuation`), re-resolving the trusted
    /// profile and scope rather than trusting client cwd/argv/env.
    pub fn resume_terminal(
        &mut self,
        target: &TerminalResumeTarget,
        replacement: TerminalRef,
        operation: CompletionFence,
        geometry: Geometry,
        resolver: &mut dyn TerminalProfileResolver,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> Result<(), GenericTerminalError> {
        if target.validate().is_err() {
            return Err(GenericTerminalError::ScopeMismatch);
        }
        let source_key = target.source_terminal.terminal_id.as_str();
        let source = self
            .records
            .get(&source_key)
            .cloned()
            .ok_or(GenericTerminalError::UnknownTerminal)?;
        if source.terminal != target.source_terminal
            || source.continuation != Some(target.continuation)
            || source.resume_source != Some(target.source_id)
            || source.launch.request.profile_id != target.profile_id
            || source.launch.profile_revision != target.profile_revision
            || source.launch.request.scope != target.scope()
        {
            return Err(GenericTerminalError::ScopeMismatch);
        }
        if source.superseded_by.is_some() {
            return Err(GenericTerminalError::ResumeConflict(
                "generic terminal was already resumed",
            ));
        }
        if self.records.values().any(|record| {
            record.continuation == Some(target.continuation)
                && holds_live_or_unknown_terminal(record.state)
        }) {
            return Err(GenericTerminalError::ResumeConflict(
                "generic terminal lineage already has an active runtime",
            ));
        }
        if !is_generic_resume_source_state(source.state) {
            return Err(GenericTerminalError::ResumeConflict(
                "generic terminal is not in a resumable interrupted state",
            ));
        }
        let request = source.launch.request.clone();
        self.validate_scope(&request, &replacement, &operation)?;
        let key = replacement.terminal_id.as_str();
        if self.records.contains_key(&key) {
            return Err(GenericTerminalError::TerminalAlreadyExists);
        }
        self.ensure_resume_capacity(target)?;
        self.retention
            .reserve(&replacement)
            .map_err(GenericTerminalError::RetentionExhausted)?;
        self.collect_garbage(store);
        let outcome = self.launch_admitted_with_lineage(
            &request,
            replacement.clone(),
            operation,
            geometry,
            canonical_resume_digest(target, geometry.cols, geometry.rows),
            target.continuation,
            Some(target.source_id),
            Some(source_key),
            resolver,
            store,
            spawner,
        );
        if outcome.is_err() {
            self.retention.release(&replacement);
        }
        outcome
    }

    fn launch_admitted(
        &mut self,
        request: &TerminalLaunchRequest,
        terminal: TerminalRef,
        operation: CompletionFence,
        geometry: Geometry,
        resolver: &mut dyn TerminalProfileResolver,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> Result<(), GenericTerminalError> {
        self.launch_admitted_with_lineage(
            request,
            terminal,
            operation,
            geometry,
            canonical_launch_digest(request, geometry.cols, geometry.rows),
            TerminalContinuationRef::new(),
            None,
            None,
            resolver,
            store,
            spawner,
        )
    }

    fn launch_admitted_with_lineage(
        &mut self,
        request: &TerminalLaunchRequest,
        terminal: TerminalRef,
        operation: CompletionFence,
        geometry: Geometry,
        launch_digest: String,
        continuation: TerminalContinuationRef,
        resumed_from: Option<TerminalResumeSourceId>,
        supersede_source_key: Option<String>,
        resolver: &mut dyn TerminalProfileResolver,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> Result<(), GenericTerminalError> {
        let key = terminal.terminal_id.as_str();
        let resolved = resolver
            .resolve(request)
            .map_err(GenericTerminalError::Launch)?;
        if resolved.snapshot.request != *request
            || resolved.snapshot.schema_version != DurableTerminalLaunchSnapshot::SCHEMA_VERSION
        {
            return Err(GenericTerminalError::ScopeMismatch);
        }
        let previous_source = supersede_source_key.as_ref().and_then(|source_key| {
            let record = self.records.get_mut(source_key)?;
            let previous = record.clone();
            record.superseded_by = Some(terminal.clone());
            record.state = TerminalRuntimeState::Reclaimed;
            record.screen_checkpoint = None;
            Some((source_key.clone(), previous))
        });
        self.records.insert(
            key.to_owned(),
            DurableTerminalRecord {
                terminal: terminal.clone(),
                operation,
                launch: resolved.snapshot.clone(),
                state: TerminalRuntimeState::Reserved,
                process: None,
                launch_digest: Some(launch_digest),
                continuation: Some(continuation),
                resume_source: Some(TerminalResumeSourceId::new()),
                resumed_from,
                superseded_by: None,
                screen_checkpoint: None,
            },
        );
        if let Err(error) = self.persist(store) {
            if error == GenericTerminalError::RetentionBackpressure {
                self.records.remove(&key);
                if let Some((source_key, previous)) = previous_source {
                    self.records.insert(source_key, previous);
                }
            }
            return Err(error);
        }
        if let Err(error) = self.terminals.register(terminal.clone(), geometry) {
            // No PTY effect occurred, so this reservation has a definite final
            // state rather than becoming an ambiguous live owner.
            self.persist_spawn_failed(&key, store)?;
            return Err(GenericTerminalError::Terminal(error));
        }
        match spawner.spawn(&resolved, &terminal, geometry) {
            Ok(process) => {
                let record = self.records.get_mut(&key).expect("reserved record");
                record.process = Some(process);
                record.state = TerminalRuntimeState::Running;
                if self.persist(store).is_err() {
                    self.records.get_mut(&key).expect("reserved record").state =
                        TerminalRuntimeState::ReconcileRequired(
                            TerminalReconcileState::PersistAfterSpawn,
                        );
                    return Err(GenericTerminalError::ReconcileRequired(
                        TerminalReconcileState::PersistAfterSpawn,
                    ));
                }
                Ok(())
            }
            Err(SpawnFailure::Definite) => {
                self.terminals.forget(&terminal);
                self.persist_spawn_failed(&key, store)?;
                Err(GenericTerminalError::SpawnFailed)
            }
            Err(SpawnFailure::Ambiguous) => {
                self.records.get_mut(&key).expect("reserved record").state =
                    TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::SpawnAmbiguous);
                self.persist(store)?;
                Err(GenericTerminalError::ReconcileRequired(
                    TerminalReconcileState::SpawnAmbiguous,
                ))
            }
        }
    }

    fn persist_spawn_failed(
        &mut self,
        key: &str,
        store: &mut dyn TerminalStore,
    ) -> Result<(), GenericTerminalError> {
        self.records.get_mut(key).expect("reserved record").state =
            TerminalRuntimeState::SpawnFailed;
        if let Err(persist_err) = self.persist(store) {
            self.records.get_mut(key).expect("reserved record").state =
                TerminalRuntimeState::Reserved;
            return Err(persist_err);
        }
        Ok(())
    }
    /// Detach only removes this connection's subscriptions; the PTY stays alive.
    pub fn disconnect(&mut self, connection: ConnectionId, writer: &mut dyn PtyWriter) {
        self.terminals.disconnect(connection, writer);
        // Finals this connection was draining are no longer pinned.
        self.refresh_exited_retention_pins();
    }

    /// Coalesces cleanup for every connection absent from the daemon's current
    /// live census, without retaining historical disconnect notifications.
    pub fn retain_live_connections(
        &mut self,
        live: &BTreeSet<ConnectionId>,
        writer: &mut dyn PtyWriter,
    ) {
        self.terminals.retain_live_connections(live, writer);
        self.refresh_exited_retention_pins();
    }
    fn refresh_exited_retention_pins(&self) {
        for record in self
            .records
            .values()
            .filter(|record| record.state == TerminalRuntimeState::Exited)
        {
            self.retention.set_pinned(
                &record.terminal,
                self.terminals.is_attached(&record.terminal),
            );
        }
    }

    pub fn terminal_snapshot(
        &self,
        terminal: &TerminalRef,
    ) -> Result<Snapshot, GenericTerminalError> {
        self.record(terminal)?;
        // The registry's typed failure is preserved: a fencing failure and a
        // screen that does not fit one frame are different client contracts.
        self.terminals
            .snapshot(terminal)
            .map_err(GenericTerminalError::Terminal)
    }
    /// The committed exit status without capturing a screen, for the incremental
    /// `Resume` path.
    pub fn terminal_exit_status(
        &self,
        terminal: &TerminalRef,
    ) -> Result<Option<i32>, GenericTerminalError> {
        self.record(terminal)?;
        self.terminals
            .exit_status(terminal)
            .map_err(|_| GenericTerminalError::TerminalGenerationMismatch)
    }
    /// Atomically takes a snapshot and assigns a connection-owned subscription.
    pub fn attach(
        &mut self,
        terminal: &TerminalRef,
        connection: ConnectionId,
    ) -> Result<Attached, GenericTerminalError> {
        self.running(terminal)?;
        self.note_activity(terminal);
        self.terminals
            .attach(terminal, connection)
            .map_err(GenericTerminalError::Terminal)
    }
    /// Atomically attaches and exposes the connection/client input ledger cursor.
    pub fn attach_for_client(
        &mut self,
        terminal: &TerminalRef,
        connection: ConnectionId,
        client: ClientId,
        viewport: Option<Geometry>,
        writer: &mut dyn PtyWriter,
    ) -> Result<Attached, GenericTerminalError> {
        self.running(terminal)?;
        // A person opening the pane is using this shell.
        self.note_activity(terminal);
        self.terminals
            .attach_for_client(terminal, connection, client, viewport, writer)
            .map_err(GenericTerminalError::Terminal)
    }
    /// Removes only the named attachment, never the daemon-owned process.
    pub fn detach(
        &mut self,
        terminal: &TerminalRef,
        subscription: u64,
        connection: ConnectionId,
        writer: &mut dyn PtyWriter,
    ) -> Result<(), GenericTerminalError> {
        self.record(terminal)?;
        let detached = self
            .terminals
            .detach(terminal, subscription, connection, writer)
            .map_err(GenericTerminalError::Terminal);
        // A final nobody is draining any more is an ordinary GC candidate.
        self.retention
            .set_pinned(terminal, self.terminals.is_attached(terminal));
        detached
    }
    /// Applies PTY output to the daemon journal and returns its fenced cursor.
    pub fn output(
        &mut self,
        terminal: &TerminalRef,
        bytes: Vec<u8>,
    ) -> Result<Output, GenericTerminalError> {
        self.output_with_replies(terminal, bytes)
            .map(|(output, _)| output)
    }

    /// Applies PTY output and returns protocol replies for the daemon-owned
    /// endpoint without treating those replies as client input.
    pub fn output_with_replies(
        &mut self,
        terminal: &TerminalRef,
        bytes: Vec<u8>,
    ) -> Result<(Output, Vec<u8>), GenericTerminalError> {
        self.running(terminal)?;
        // A job that is still printing is not forgotten, whoever is watching.
        self.note_activity(terminal);
        self.terminals
            .append_output_with_replies(terminal, bytes)
            .map_err(GenericTerminalError::Terminal)
    }
    pub fn resize(
        &mut self,
        terminal: &TerminalRef,
        geometry: Geometry,
        client: Option<&ClientId>,
        writer: &mut dyn PtyWriter,
    ) -> Result<Snapshot, GenericTerminalError> {
        self.running(terminal)?;
        self.terminals
            .resize(terminal, geometry, client, writer)
            .map_err(GenericTerminalError::Terminal)
    }
    /// Verifies durable ownership before an IPC adapter performs an effect.
    pub fn ensure_running(&self, terminal: &TerminalRef) -> Result<(), GenericTerminalError> {
        self.running(terminal)
    }
    pub fn input(
        &mut self,
        terminal: &TerminalRef,
        input: InputRequest,
        bytes: &[u8],
        writer: &mut dyn PtyWriter,
    ) -> Result<InputAck, GenericTerminalError> {
        // The liveness gate stays on the write path: a *new* operation must
        // never reach a reserved, reconciling, or exited runtime. Resolving an
        // already recorded operation is the read-only `input_outcome` path, which
        // is deliberately not gated this way.
        self.running(terminal)?;
        self.note_activity(terminal);
        let ack = self
            .terminals
            .write_input(terminal, input, bytes, self.retention.now_ms(), writer)
            .map_err(GenericTerminalError::Terminal)?;
        if ack == InputAck::Written && matches!(bytes, [12] | [3, 12]) {
            self.terminals
                .clear_primary_for_user(terminal)
                .map_err(GenericTerminalError::Terminal)?;
        }
        Ok(ack)
    }

    /// Reads the recorded final of one durable input operation. `Ok(None)` is a
    /// typed unknown rather than an error, and never authorizes a rewrite.
    pub fn input_outcome(
        &mut self,
        terminal: &TerminalRef,
        client: ClientId,
        operation: OperationId,
    ) -> Result<Option<InputAck>, GenericTerminalError> {
        let now_ms = self.retention.now_ms();
        self.terminals
            .input_outcome(terminal, client, operation, now_ms)
            .map_err(GenericTerminalError::Terminal)
    }
    pub fn replay_from(
        &self,
        terminal: &TerminalRef,
        offset: u64,
        client: Option<&ClientId>,
    ) -> Result<Vec<Output>, GenericTerminalError> {
        self.replayable(terminal)?;
        self.terminals
            .replay_from(terminal, offset, client)
            .map_err(GenericTerminalError::Terminal)
    }
    pub fn exit(
        &mut self,
        terminal: &TerminalRef,
        status: i32,
        store: &mut dyn TerminalStore,
    ) -> Result<(), GenericTerminalError> {
        self.running(terminal)?;
        self.terminals
            .exited(terminal, status)
            .map_err(GenericTerminalError::Terminal)?;
        self.record_mut(terminal)?.state = TerminalRuntimeState::Exited;
        if self.persist(store).is_err() {
            self.record_mut(terminal)?.state =
                TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::PersistAfterExit);
            // The reservation stays held: the journal still holds these bytes
            // and the record needs reconciliation, so its capacity is not freed.
            return Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::PersistAfterExit,
            ));
        }
        // The exit result is stored into the capacity reserved before spawn, so
        // no cap can drop it. A client still draining this final pins it.
        let bytes = self.terminals.retained_bytes(terminal);
        self.retention
            .commit_final(terminal, TerminalKind::Terminal, bytes);
        self.retention_finals.insert(terminal.clone());
        self.retention
            .set_pinned(terminal, self.terminals.is_attached(terminal));
        self.collect_garbage(store);
        Ok(())
    }

    /// Applies the aggregate retention authority's decisions to this owner:
    /// every exited record whose final the authority collected loses its
    /// durable record and its output journal, and the store is rewritten once.
    ///
    /// A final is swept when the authority holds a typed eviction marker or
    /// when it was registered by this owner and has already aged out of the
    /// bounded marker window, so marker overflow never leaks exited records.
    pub fn collect_garbage(&mut self, store: &mut dyn TerminalStore) -> usize {
        let collected: Vec<TerminalRef> = self
            .records
            .values()
            .filter(|record| record.state == TerminalRuntimeState::Exited)
            .filter(|record| match self.retention.lookup(&record.terminal) {
                FinalLookup::Evicted(_) => true,
                FinalLookup::Unknown => self.retention_finals.contains(&record.terminal),
                FinalLookup::Retained(_) => false,
            })
            .map(|record| record.terminal.clone())
            .collect();
        for terminal in &collected {
            self.records.remove(&terminal.terminal_id.as_str());
            self.retention_finals.remove(terminal);
            self.terminals.forget(terminal);
        }
        if !collected.is_empty() {
            let _ = self.persist(store);
        }
        collected.len()
    }

    /// The aggregate retention authority this owner shares with the Agent owner.
    #[must_use]
    pub fn retention(&self) -> &SharedTerminalRetention {
        &self.retention
    }
    /// Never starts a replacement after an ambiguous outcome.
    pub fn reconcile(
        &mut self,
        terminal: &TerminalRef,
        observation: ProcessObservation,
        store: &mut dyn TerminalStore,
    ) -> Result<(), GenericTerminalError> {
        let record = self.record_mut(terminal)?;
        if record.state == TerminalRuntimeState::Exited {
            return Ok(());
        }
        let previous = record.state;
        let next_state = match observation {
            ProcessObservation::Gone => TerminalRuntimeState::Reclaimed,
            ProcessObservation::VerifiedAlive(actual)
                if record.process.as_ref() == Some(&actual) =>
            {
                TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::OrphanRunning)
            }
            _ => TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::IdentityUnknown),
        };
        record.state = next_state;
        if let Err(error) = self.persist(store) {
            self.record_mut(terminal)
                .expect("validated terminal remains present")
                .state = previous;
            return Err(error);
        }
        if next_state == TerminalRuntimeState::Reclaimed {
            self.terminals.forget(terminal);
            self.retention.forget(terminal);
            self.retention_finals.remove(terminal);
        }
        Ok(())
    }
    /// Borrow authoritative records for projections that do not need a durable snapshot.
    pub(crate) fn records(&self) -> impl Iterator<Item = &DurableTerminalRecord> {
        self.records.values()
    }

    #[must_use]
    pub fn snapshot(&self) -> TerminalStoreSnapshot {
        TerminalStoreSnapshot {
            schema_version: TerminalStoreSnapshot::SCHEMA_VERSION,
            records: self.records.values().cloned().collect(),
        }
    }
    /// All workspace runtime identities and states, including stopped records,
    /// so cache scans can detect a process starting and exiting during IO.
    #[must_use]
    pub fn cache_cleanup_activity(
        &self,
        workspace: usagi_core::domain::id::WorkspaceId,
    ) -> Vec<(usagi_core::domain::id::TerminalRef, TerminalRuntimeState)> {
        self.records
            .values()
            .filter(|record| record.terminal.workspace_id == workspace)
            .map(|record| (record.terminal.clone(), record.state))
            .collect()
    }
    /// Number of PTY records that may still name a live process and therefore
    /// must block an unforced workspace retirement.
    #[must_use]
    pub fn retirement_blocker_count_in_workspace(
        &self,
        workspace: usagi_core::domain::id::WorkspaceId,
    ) -> usize {
        self.records
            .values()
            .filter(|record| {
                record.terminal.workspace_id == workspace && record.state.requires_termination()
            })
            .count()
    }

    /// Terminates and forgets every generic terminal in one workspace.
    pub fn close_workspace(
        &mut self,
        workspace: usagi_core::domain::id::WorkspaceId,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> Result<usize, GenericTerminalError> {
        self.close_matching(
            &|record| record.terminal.workspace_id == workspace,
            store,
            spawner,
        )
    }

    /// Terminates and forgets every generic terminal owned by one managed
    /// session.
    ///
    /// Session teardown calls this beside the Agent close, because a session's
    /// shell terminals hold the same two things an Agent runtime does: a PTY
    /// child rooted in the worktree about to be removed, and a capacity claim in
    /// the shared pool. Leaving them behind keeps the worktree busy and leaks the
    /// slot for as long as the daemon lives.
    pub fn close_session(
        &mut self,
        session: SessionId,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> Result<usize, GenericTerminalError> {
        self.close_matching(
            &|record| record.terminal.session_id == Some(session),
            store,
            spawner,
        )
    }

    fn close_matching(
        &mut self,
        selected: &dyn Fn(&DurableTerminalRecord) -> bool,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> Result<usize, GenericTerminalError> {
        let targets = self
            .records
            .values()
            .filter(|record| selected(record))
            .cloned()
            .collect::<Vec<_>>();
        let mut terminate_failed = false;
        for record in &targets {
            // A child whose exit this process observed is already reaped: its
            // record needs no signal, only the terminal state published below.
            if !self.exit_was_observed(record) {
                if !record.state.requires_termination() {
                    continue;
                }
                if spawner.terminate_reap(&record.terminal).is_err() {
                    terminate_failed = true;
                    continue;
                }
            }
            let retained = self.record_mut(&record.terminal)?;
            retained.state = TerminalRuntimeState::Reclaimed;
            retained.process = None;
            // The child is gone, so nothing but a later save can finish this
            // close. The cleanup pass retries it if this call does not get
            // that far.
            self.unsaved_closes
                .insert(record.terminal.terminal_id.as_str());
        }
        if terminate_failed {
            self.persist(store)?;
            return Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::OrphanRunning,
            ));
        }
        // A `Reserved` record never spawned an OS child (or rolled back after a
        // definite spawn failure whose persist failed), so teardown may safely
        // release its global capacity claim as `Reclaimed`. `ReconcileRequired`
        // records without observed exit must NOT be projected to `Reclaimed` so
        // the durable shard fences them as `OwnershipUnknown` until OS proof.
        for record in &targets {
            let retained = self.record_mut(&record.terminal)?;
            if retained.state == TerminalRuntimeState::Reserved {
                retained.state = TerminalRuntimeState::Reclaimed;
                retained.process = None;
                self.unsaved_closes
                    .insert(record.terminal.terminal_id.as_str());
            }
        }
        // Publish every reaped or exited target's terminal state before removing
        // it from the snapshot, exactly as the Agent close does. The sharded
        // store releases a capacity claim only against a record it is shown as
        // terminated: a record that just disappears while its shard entry is
        // still `Running` is fenced as `OwnershipUnknown`, publishes no exit, and
        // keeps its pool slot until an OS observation proves its child gone.
        //
        // This save is also the crash fence: a retry after it sees only terminal
        // records and converges on the forgetting save below without signalling
        // anything again.
        if !targets.is_empty() {
            self.persist(store)?;
        }
        for record in &targets {
            let key = record.terminal.terminal_id.as_str();
            self.records.remove(&key);
            // Forgotten here, so the retry has nothing left to finish for it.
            // A generation that runs no cleanup pass would otherwise keep one
            // key per closed terminal.
            self.unsaved_closes.remove(&key);
            self.retention_finals.remove(&record.terminal);
            self.terminals.forget(&record.terminal);
            self.retention.forget(&record.terminal);
        }
        self.unsaved_forget = true;
        self.persist(store)?;
        self.unsaved_forget = false;
        Ok(targets.len())
    }

    /// Whether this process itself observed the exit of a record whose exit it
    /// then failed to save.
    ///
    /// [`Self::exit`] leaves such a record `PersistAfterExit` only after the
    /// terminal registry accepted the exit status, and a restart never restores
    /// that state — it becomes `IdentityUnknown`. Both are checked, so the
    /// answer rests on this process's own observation of the child and on
    /// nothing a durable record merely says. Every other reconcile-required
    /// record stays unprovable here.
    fn exit_was_observed(&self, record: &DurableTerminalRecord) -> bool {
        record.state
            == TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::PersistAfterExit)
            && self
                .terminals
                .output_window(&record.terminal)
                .is_ok_and(|window| window.exited.is_some())
    }

    /// Runs one cleanup pass. It first retries the save of every close that
    /// could not be saved ([`Self::finish_unsaved_closes`]). With a `threshold`
    /// it then counts the idle time of every running generic terminal, and
    /// closes at most one that stayed idle for at least `threshold`, through
    /// the same path a session close takes. Without one, the automatic close is
    /// disabled: the pass counts nothing and closes nothing.
    ///
    /// A shell cannot be resumed, so the selection is deliberately narrow. A
    /// terminal is closed only when all of these hold:
    ///
    /// - no input was written to it and it produced no output while the passes
    ///   counted `threshold` of idle time ([`IDLE_PASS_MAX_STEP`]);
    /// - no client is attached to it — a pane open on screen is not forgotten,
    ///   and the time it stays open does not count as idle time;
    /// - the shell is the PTY's foreground process group, so no foreground job
    ///   is running;
    /// - the shell is the only process on its PTY, so no background or
    ///   suspended job is left.
    ///
    /// An adapter that cannot tell is read as a job that is still there, and a
    /// terminal found with a job starts counting again from zero: a shell that
    /// runs something is in use, however quiet it is.
    ///
    /// Closing waits for the child under the owner's lock, so one pass closes
    /// one terminal and leaves the others to the following passes. A child that
    /// cannot be reaped stays running, is retried by the next pass, and does
    /// not hold back the others.
    ///
    /// A close whose child was reaped but whose state could not be saved is
    /// reported as closed, since the shell is gone. Its record stays behind in a
    /// terminal state, and every following pass retries the save until the
    /// record is forgotten.
    pub fn close_idle_terminals(
        &mut self,
        threshold: Option<Duration>,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> IdleTerminalCloseReport {
        self.close_idle_terminals_excluding(threshold, &BTreeSet::new(), store, spawner)
    }

    /// Runs [`Self::close_idle_terminals`] while skipping any terminal whose
    /// owning session is listed in `excluded_sessions` (keep-alive).
    pub fn close_idle_terminals_excluding(
        &mut self,
        threshold: Option<Duration>,
        excluded_sessions: &BTreeSet<SessionId>,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) -> IdleTerminalCloseReport {
        let mut report = IdleTerminalCloseReport::default();
        self.finish_unsaved_closes(store, spawner);
        let Some(threshold) = threshold else {
            return report;
        };
        let threshold_ms = u64::try_from(threshold.as_millis()).unwrap_or(u64::MAX);
        for (terminal, idle_ms) in self.count_idle_time(excluded_sessions) {
            if idle_ms < threshold_ms {
                continue;
            }
            if spawner.shell_is_foreground(&terminal) != Some(true)
                || spawner.shell_is_alone(&terminal) != Some(true)
            {
                self.note_activity(&terminal);
                continue;
            }
            // The record decides the outcome, not the store result. A child that
            // could not be reaped keeps a record that still requires
            // termination. A reaped child whose close could not be saved keeps
            // a terminal record, which the following passes save and forget,
            // or none: that shell is closed and must not be reported as a
            // terminal that is still running.
            let _ = self.close_matching(&|record| record.terminal == terminal, store, spawner);
            let state = self
                .records
                .get(&terminal.terminal_id.as_str())
                .map(|record| record.state);
            if state.is_some_and(TerminalRuntimeState::requires_termination) {
                report.deferred += 1;
                continue;
            }
            report.closed.push(IdleTerminalClose {
                terminal,
                idle: Duration::from_millis(idle_ms),
            });
            break;
        }
        report
    }

    /// Finishes every close that reaped its child but could not be saved,
    /// whether it came from a session close, a workspace close, or an idle
    /// pass.
    ///
    /// The child of such a terminal is already reaped, so this signals nothing
    /// and waits for nothing: it only publishes the `Reclaimed` state, forgets
    /// the record, and saves again. Only a record that is still `Reclaimed` is
    /// finished. One that is gone was forgotten by another close, and one that
    /// left that state needs its owner's attention again, so both are dropped
    /// from the retry instead of being forgotten by it.
    fn finish_unsaved_closes(
        &mut self,
        store: &mut dyn TerminalStore,
        spawner: &mut dyn GenericPtySpawner,
    ) {
        for key in std::mem::take(&mut self.unsaved_closes) {
            let state = self.records.get(&key).map(|record| record.state);
            if state != Some(TerminalRuntimeState::Reclaimed) {
                continue;
            }
            let _ = self.close_matching(
                &|record| {
                    record.terminal.terminal_id.as_str() == key
                        && record.state == TerminalRuntimeState::Reclaimed
                },
                store,
                spawner,
            );
            if self.records.contains_key(&key) {
                self.unsaved_closes.insert(key);
            }
        }
        // The records are already gone from memory; only the store still
        // lists them.
        if self.unsaved_forget && self.persist(store).is_ok() {
            self.unsaved_forget = false;
        }
    }

    /// Adds the time since the last idle pass to every running terminal that
    /// was neither used, open on a client, nor exempted by `keep_alive` since
    /// then, and returns each eligible running terminal with its idle time.
    fn count_idle_time(
        &mut self,
        excluded_sessions: &BTreeSet<SessionId>,
    ) -> Vec<(TerminalRef, u64)> {
        let now = self.retention.now_ms();
        let max_step = u64::try_from(IDLE_PASS_MAX_STEP.as_millis()).unwrap_or(u64::MAX);
        // A wall clock that moved backwards counts as no time at all.
        let step = now.saturating_sub(self.last_idle_pass_ms).min(max_step);
        self.last_idle_pass_ms = now;
        let mut counted = BTreeMap::new();
        let mut unattached = Vec::new();
        for record in self.records.values() {
            if record.state != TerminalRuntimeState::Running
                || self.terminals.is_attached(&record.terminal)
                || record
                    .terminal
                    .session_id
                    .is_some_and(|session_id| excluded_sessions.contains(&session_id))
            {
                continue;
            }
            let key = record.terminal.terminal_id.as_str();
            let idle_ms = self
                .idle_ms
                .get(&key)
                .map_or(0, |idle_ms| idle_ms.saturating_add(step));
            unattached.push((record.terminal.clone(), idle_ms));
            counted.insert(key, idle_ms);
        }
        // Terminals that ended, were closed, are open on a client, or are
        // protected by `keep_alive` drop out unconditionally.
        self.idle_ms = counted;
        unattached
    }

    /// Restarts the idle time of a terminal: the next idle pass starts it at
    /// zero.
    fn note_activity(&mut self, terminal: &TerminalRef) {
        self.idle_ms.remove(&terminal.terminal_id.as_str());
    }

    /// Lists only terminals in the exact requested durable scope. Each entry is
    /// tagged `Terminal` and marked `live` only while the current daemon
    /// generation still owns a running PTY, so a restoring client attaches to
    /// running terminals and never to exited, reclaimed, or reconcile-required
    /// records.
    #[must_use]
    pub fn inventory(
        &self,
        scope: &usagi_core::domain::terminal_launch::TerminalLaunchScope,
    ) -> Vec<TerminalInventoryEntry> {
        self.records
            .values()
            .filter(|record| {
                record.terminal.workspace_id == scope.workspace_id
                    && record.terminal.session_id == scope.session_id
                    && record.terminal.worktree_id == scope.worktree_id
            })
            .map(|record| TerminalInventoryEntry {
                terminal: record.terminal.clone(),
                kind: TerminalKind::Terminal,
                live: matches!(record.state, TerminalRuntimeState::Running),
            })
            .collect()
    }
    /// Lists exited generic-terminal tombstones in the exact requested scope
    /// with their exit status and bounded final-replay locator (#525). The
    /// visibility field is a placeholder; the shared owner overwrites it from
    /// the authoritative workspace-global ledger. Running / reserved /
    /// reconcile-required / reclaimed records are excluded.
    #[must_use]
    pub fn completed_inventory(
        &self,
        scope: &usagi_core::domain::terminal_launch::TerminalLaunchScope,
    ) -> Vec<usagi_core::domain::terminal_visibility::CompletedTerminalEntry> {
        use usagi_core::domain::terminal_visibility::{CompletedTerminalEntry, TerminalVisibility};
        self.records
            .values()
            .filter(|record| {
                record.terminal.workspace_id == scope.workspace_id
                    && record.terminal.session_id == scope.session_id
                    && record.terminal.worktree_id == scope.worktree_id
                    && matches!(record.state, TerminalRuntimeState::Exited)
            })
            .filter_map(|record| {
                // Offsets only: a tombstone listing must not capture one screen
                // per entry (see `TerminalRegistry::output_window`).
                let window = self.terminals.output_window(&record.terminal).ok()?;
                let exit_status = window.exited?;
                Some(CompletedTerminalEntry {
                    terminal: record.terminal.clone(),
                    kind: TerminalKind::Terminal,
                    exit_status,
                    base_offset: window.base_offset,
                    final_output_offset: window.output_offset,
                    visibility: TerminalVisibility::unobserved(),
                })
            })
            .collect()
    }
    #[must_use]
    pub fn occupied_slots(&self) -> usize {
        self.records
            .values()
            .filter(|record| {
                matches!(
                    record.state,
                    TerminalRuntimeState::Reserved
                        | TerminalRuntimeState::Running
                        | TerminalRuntimeState::ReconcileRequired(_)
                )
            })
            .count()
    }

    /// Checks the current PTY ceiling without reserving a slot. A caller that
    /// releases its owner lock must check again when it admits the launch.
    pub fn ensure_launch_capacity(&self) -> Result<(), GenericTerminalError> {
        if self.occupied_slots() >= self.limit {
            Err(GenericTerminalError::ConcurrencyExhausted)
        } else {
            Ok(())
        }
    }

    /// Checks launch capacity for resuming `target`, crediting the slot
    /// released when superseding a `ReconcileRequired(IdentityUnknown)` source.
    pub fn ensure_resume_capacity(
        &self,
        target: &TerminalResumeTarget,
    ) -> Result<(), GenericTerminalError> {
        let released = usize::from(
            self.records
                .get(&target.source_terminal.terminal_id.as_str())
                .is_some_and(|record| {
                    record.terminal.fences(&target.source_terminal)
                        && record.state
                            == TerminalRuntimeState::ReconcileRequired(
                                TerminalReconcileState::IdentityUnknown,
                            )
                }),
        );
        if self.occupied_slots().saturating_sub(released) >= self.limit {
            Err(GenericTerminalError::ConcurrencyExhausted)
        } else {
            Ok(())
        }
    }
    fn persist(&self, store: &mut dyn TerminalStore) -> Result<(), GenericTerminalError> {
        store.save(self.snapshot()).map_err(|error| match error {
            StoreError::Unavailable => GenericTerminalError::Store,
            StoreError::RetentionBackpressure => GenericTerminalError::RetentionBackpressure,
        })
    }
    fn validate_scope(
        &self,
        request: &TerminalLaunchRequest,
        terminal: &TerminalRef,
        operation: &CompletionFence,
    ) -> Result<(), GenericTerminalError> {
        (request.scope.workspace_id == terminal.workspace_id
            && request.scope.session_id == terminal.session_id
            && request.scope.worktree_id == terminal.worktree_id
            && terminal.workspace_id == operation.workspace_id
            && terminal.session_id == operation.session_id
            && terminal.daemon_generation == operation.owner_daemon_generation)
            .then_some(())
            .ok_or(GenericTerminalError::ScopeMismatch)
    }
    fn record(
        &self,
        terminal: &TerminalRef,
    ) -> Result<&DurableTerminalRecord, GenericTerminalError> {
        let missing = self.missing(terminal);
        self.records
            .get(&terminal.terminal_id.as_str())
            .filter(|record| record.terminal.fences(terminal))
            .ok_or(missing)
    }
    fn record_mut(
        &mut self,
        terminal: &TerminalRef,
    ) -> Result<&mut DurableTerminalRecord, GenericTerminalError> {
        let missing = self.missing(terminal);
        self.records
            .get_mut(&terminal.terminal_id.as_str())
            .filter(|record| record.terminal.fences(terminal))
            .ok_or(missing)
    }
    /// Why a terminal is absent: collected by aggregate retention, or never
    /// owned here. A collected final is a typed outcome, never a fallback to
    /// some other history.
    fn missing(&self, terminal: &TerminalRef) -> GenericTerminalError {
        match self.retention.lookup(terminal) {
            FinalLookup::Evicted(marker) => GenericTerminalError::FinalEvicted(marker.reason),
            _ => GenericTerminalError::UnknownTerminal,
        }
    }
    fn running(&self, terminal: &TerminalRef) -> Result<(), GenericTerminalError> {
        match self.record(terminal)?.state {
            TerminalRuntimeState::Running => Ok(()),
            TerminalRuntimeState::Exited | TerminalRuntimeState::Reclaimed => {
                Err(GenericTerminalError::Terminal(RegistryError::Exited))
            }
            _ => Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::IdentityUnknown,
            )),
        }
    }

    /// Retained output remains readable after a terminal exits. Only launches,
    /// input, output, and resize require a running PTY.
    fn replayable(&self, terminal: &TerminalRef) -> Result<(), GenericTerminalError> {
        matches!(
            self.record(terminal)?.state,
            TerminalRuntimeState::Running | TerminalRuntimeState::Exited
        )
        .then_some(())
        .ok_or(GenericTerminalError::ReconcileRequired(
            TerminalReconcileState::IdentityUnknown,
        ))
    }

    /// Cheap scan of live generic terminals and their current output revision
    /// (without capturing any screen grid).
    #[must_use]
    pub fn live_screen_revisions(&self) -> Vec<(TerminalRef, u64)> {
        self.records
            .values()
            .filter(|record| record.state == TerminalRuntimeState::Running)
            .filter_map(|record| {
                let window = self.terminals.output_window(&record.terminal).ok()?;
                Some((record.terminal.clone(), window.output_offset))
            })
            .collect()
    }

    /// Captures the current semantic screen checkpoint for one live generic
    /// terminal together with its output revision.
    #[must_use]
    pub fn capture_screen_checkpoint(
        &self,
        terminal: &TerminalRef,
    ) -> Option<(u64, ScreenCheckpoint)> {
        let record = self.record(terminal).ok()?;
        if record.state != TerminalRuntimeState::Running {
            return None;
        }
        let snapshot = self.terminals.snapshot(terminal).ok()?;
        Some((snapshot.output_offset, *snapshot.screen))
    }

    /// C2: commits the latest verified durable screen checkpoint pointer onto
    /// the terminal's owner record and persists the snapshot.
    ///
    /// # Panics
    ///
    /// Never panics: `terminal` is confirmed present immediately before
    /// updating or rolling back `screen_checkpoint`.
    pub fn record_screen_checkpoint(
        &mut self,
        terminal: &TerminalRef,
        reference: ScreenCheckpointRef,
        store: &mut dyn TerminalStore,
    ) -> Result<bool, GenericTerminalError> {
        let previous = {
            let record = self.record_mut(terminal)?;
            if record.screen_checkpoint.as_ref() == Some(&reference) {
                return Ok(false);
            }
            record.screen_checkpoint.replace(reference)
        };
        if let Err(error) = self.persist(store) {
            self.record_mut(terminal)
                .expect("located terminal record")
                .screen_checkpoint = previous;
            return Err(error);
        }
        Ok(true)
    }

    /// Returns the durable screen checkpoint pointer committed on `terminal`.
    #[must_use]
    pub fn screen_checkpoint_for(&self, terminal: &TerminalRef) -> Option<ScreenCheckpointRef> {
        self.record(terminal)
            .ok()
            .and_then(|record| record.screen_checkpoint.clone())
    }

    /// All `(terminal_id, digest)` screen checkpoint objects still referenced
    /// by retained generic terminal records.
    #[must_use]
    pub fn referenced_screen_checkpoints(&self) -> BTreeSet<(TerminalId, String)> {
        self.records
            .values()
            .filter_map(|record| {
                record
                    .screen_checkpoint
                    .as_ref()
                    .map(|cp| (record.terminal.terminal_id, cp.digest.clone()))
            })
            .collect()
    }

    /// Projects interrupted generic terminal lineages in `workspace` for the
    /// daemon's read-only workspace restore plan.
    #[must_use]
    pub fn interrupted_restore_entries(
        &self,
        workspace: WorkspaceId,
    ) -> Vec<GenericTerminalRestoreEntry> {
        let active_continuations: BTreeSet<TerminalContinuationRef> = self
            .records
            .values()
            .filter(|record| {
                record.terminal.workspace_id == workspace
                    && holds_live_or_unknown_terminal(record.state)
            })
            .filter_map(|record| record.continuation)
            .collect();
        let mut latest_by_continuation: BTreeMap<TerminalContinuationRef, &DurableTerminalRecord> =
            BTreeMap::new();
        for record in self.records.values() {
            if record.terminal.workspace_id != workspace
                || !is_generic_resume_source_state(record.state)
                || record.superseded_by.is_some()
            {
                continue;
            }
            let Some(continuation) = record.continuation else {
                continue;
            };
            if active_continuations.contains(&continuation) {
                continue;
            }
            latest_by_continuation.insert(continuation, record);
        }
        latest_by_continuation
            .into_iter()
            .map(|(continuation, record)| {
                let target = record.resume_source.map(|source_id| TerminalResumeTarget {
                    continuation,
                    source_id,
                    workspace_id: record.terminal.workspace_id,
                    session_id: record.terminal.session_id,
                    worktree_id: record.terminal.worktree_id,
                    source_terminal: record.terminal.clone(),
                    profile_id: record.launch.request.profile_id.clone(),
                    profile_revision: record.launch.profile_revision,
                });
                let resumable = target.is_some();
                let reason = if resumable {
                    Some("interrupted; ready to open replacement shell".to_owned())
                } else {
                    Some("terminal resume source metadata is missing".to_owned())
                };
                GenericTerminalRestoreEntry {
                    workspace_id: workspace,
                    session_id: record.terminal.session_id,
                    source_terminal: record.terminal.clone(),
                    continuation,
                    profile_id: record.launch.request.profile_id.clone(),
                    target,
                    resumable,
                    reason,
                    screen_checkpoint: record.screen_checkpoint.clone(),
                }
            })
            .collect()
    }
}

const fn holds_live_or_unknown_terminal(state: TerminalRuntimeState) -> bool {
    matches!(
        state,
        TerminalRuntimeState::Reserved
            | TerminalRuntimeState::Running
            | TerminalRuntimeState::ReconcileRequired(
                TerminalReconcileState::OrphanRunning
                    | TerminalReconcileState::SpawnAmbiguous
                    | TerminalReconcileState::PersistAfterSpawn
                    | TerminalReconcileState::PersistAfterExit
            )
    )
}

const fn is_generic_resume_source_state(state: TerminalRuntimeState) -> bool {
    matches!(
        state,
        TerminalRuntimeState::Interrupted
            | TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::IdentityUnknown)
    )
}

#[cfg(test)]
mod tests {
    mod exited_close;
    mod idle_close;

    use super::*;
    use std::{collections::BTreeMap, fmt::Write as _, path::PathBuf};
    use usagi_core::domain::{
        agent::EnvironmentVariableName,
        id::{
            DaemonGeneration, OperationId, RequestId, SessionId, TerminalId, WorkspaceId,
            WorktreeId,
        },
        terminal_launch::{TerminalLaunchScope, TerminalProfileId},
    };
    /// A PTY writer that accepts everything: these tests exercise the
    /// coordinator, not the transport.
    #[derive(Default)]
    struct Writer(Vec<u8>);
    impl PtyWriter for Writer {
        fn write_all(
            &mut self,
            bytes: &[u8],
        ) -> Result<(), crate::usecase::terminal::PtyWriteError> {
            self.0.extend_from_slice(bytes);
            Ok(())
        }
    }
    #[derive(Default)]
    struct Store(Vec<TerminalStoreSnapshot>);
    impl TerminalStore for Store {
        fn save(&mut self, snapshot: TerminalStoreSnapshot) -> Result<(), StoreError> {
            self.0.push(snapshot);
            Ok(())
        }
    }
    struct FailingStore;
    impl TerminalStore for FailingStore {
        fn save(&mut self, _: TerminalStoreSnapshot) -> Result<(), StoreError> {
            Err(StoreError::Unavailable)
        }
    }
    struct FailAfter(usize);
    impl TerminalStore for FailAfter {
        fn save(&mut self, _: TerminalStoreSnapshot) -> Result<(), StoreError> {
            self.0 = self.0.saturating_sub(1);
            (self.0 != 0).then_some(()).ok_or(StoreError::Unavailable)
        }
    }
    struct Resolver;
    impl TerminalProfileResolver for Resolver {
        fn resolve(
            &mut self,
            request: &TerminalLaunchRequest,
        ) -> Result<ResolvedTerminalLaunch, TerminalLaunchValidationError> {
            Ok(ResolvedTerminalLaunch::new(
                DurableTerminalLaunchSnapshot::new(
                    request.clone(),
                    1,
                    "/bin/sh",
                    vec![],
                    PathBuf::from("."),
                    [EnvironmentVariableName::new("TERM").unwrap()],
                )
                .expect("the trusted test profile is valid"),
                BTreeMap::from([(
                    EnvironmentVariableName::new("TERM").unwrap(),
                    "xterm-256color".into(),
                )]),
            )
            .expect("the trusted test environment matches its allowlist"))
        }
    }
    struct Spawner(Result<ProcessIdentity, SpawnFailure>);
    impl GenericPtySpawner for Spawner {
        fn spawn(
            &mut self,
            _: &ResolvedTerminalLaunch,
            _: &TerminalRef,
            _: Geometry,
        ) -> Result<ProcessIdentity, SpawnFailure> {
            self.0.clone()
        }
    }
    #[derive(Default)]
    struct RetiringSpawner(Vec<TerminalRef>);
    impl GenericPtySpawner for RetiringSpawner {
        fn spawn(
            &mut self,
            _: &ResolvedTerminalLaunch,
            _: &TerminalRef,
            _: Geometry,
        ) -> Result<ProcessIdentity, SpawnFailure> {
            Ok(process())
        }

        fn terminate_reap(
            &mut self,
            terminal: &TerminalRef,
        ) -> Result<(), GenericTerminateReapError> {
            self.0.push(terminal.clone());
            Ok(())
        }
    }
    fn request() -> TerminalLaunchRequest {
        TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope: TerminalLaunchScope {
                workspace_id: WorkspaceId::new(),
                session_id: Some(SessionId::new()),
                worktree_id: WorktreeId::new(),
            },
        }
    }
    fn refs(request: &TerminalLaunchRequest) -> (TerminalRef, CompletionFence) {
        let generation = DaemonGeneration::new();
        let terminal = TerminalRef {
            daemon_generation: generation,
            terminal_id: TerminalId::new(),
            workspace_id: request.scope.workspace_id,
            session_id: request.scope.session_id,
            worktree_id: request.scope.worktree_id,
        };
        let fence = CompletionFence {
            workspace_id: request.scope.workspace_id,
            session_id: request.scope.session_id,
            operation_id: OperationId::new(),
            owner_daemon_generation: generation,
            execution_attempt: 1,
            lifecycle_attempt: 1,
            expected_revision: 1,
        };
        (terminal, fence)
    }
    fn process() -> ProcessIdentity {
        ProcessIdentity {
            pid: 7,
            start_identity: "start".into(),
            process_group: 7,
        }
    }

    #[test]
    fn workspace_close_terminates_and_forgets_only_that_workspaces_terminals() {
        let first_request = request();
        let mut exited_request = request();
        exited_request.scope.workspace_id = first_request.scope.workspace_id;
        let second_request = request();
        let (first, first_fence) = refs(&first_request);
        let (exited, exited_fence) = refs(&exited_request);
        let (second, second_fence) = refs(&second_request);
        let mut coordinator = GenericTerminalCoordinator::new(3, 64, 1);
        let mut store = Store::default();
        let mut spawner = RetiringSpawner::default();
        for (request, terminal, fence) in [
            (&first_request, first.clone(), first_fence),
            (&exited_request, exited.clone(), exited_fence),
            (&second_request, second.clone(), second_fence),
        ] {
            coordinator
                .launch(
                    request,
                    terminal,
                    fence,
                    Geometry { cols: 80, rows: 24 },
                    &mut Resolver,
                    &mut store,
                    &mut spawner,
                )
                .unwrap();
        }
        coordinator.exit(&exited, 0, &mut store).unwrap();

        assert_eq!(
            coordinator.retirement_blocker_count_in_workspace(first.workspace_id),
            1
        );
        assert_eq!(
            coordinator
                .close_workspace(first.workspace_id, &mut store, &mut spawner)
                .unwrap(),
            2
        );
        assert_eq!(spawner.0, vec![first]);
        assert_eq!(coordinator.snapshot().records.len(), 1);
        assert_eq!(coordinator.snapshot().records[0].terminal, second);
    }

    #[test]
    fn session_close_terminates_and_forgets_only_that_sessions_terminals() {
        // Two terminals of the session being removed — one running, one already
        // exited — and one belonging to a sibling session of the same workspace.
        let first_request = request();
        let mut exited_request = request();
        exited_request.scope.workspace_id = first_request.scope.workspace_id;
        exited_request.scope.session_id = first_request.scope.session_id;
        let mut sibling_request = request();
        sibling_request.scope.workspace_id = first_request.scope.workspace_id;
        let (first, first_fence) = refs(&first_request);
        let (exited, exited_fence) = refs(&exited_request);
        let (sibling, sibling_fence) = refs(&sibling_request);
        let mut coordinator = GenericTerminalCoordinator::new(3, 64, 1);
        let mut store = Store::default();
        let mut spawner = RetiringSpawner::default();
        for (request, terminal, fence) in [
            (&first_request, first.clone(), first_fence),
            (&exited_request, exited.clone(), exited_fence),
            (&sibling_request, sibling.clone(), sibling_fence),
        ] {
            coordinator
                .launch(
                    request,
                    terminal,
                    fence,
                    Geometry { cols: 80, rows: 24 },
                    &mut Resolver,
                    &mut store,
                    &mut spawner,
                )
                .unwrap();
        }
        coordinator.exit(&exited, 0, &mut store).unwrap();

        let session = first_request.scope.session_id.unwrap();
        assert_eq!(
            coordinator
                .close_session(session, &mut store, &mut spawner)
                .unwrap(),
            2
        );
        // Only the running one needed reaping, and the sibling session keeps its
        // terminal and its pool slot.
        assert_eq!(spawner.0, vec![first]);
        assert_eq!(coordinator.snapshot().records.len(), 1);
        assert_eq!(coordinator.snapshot().records[0].terminal, sibling);
    }

    /// Closing a running terminal has to publish its terminal state *before* the
    /// record leaves the snapshot. The sharded store releases a capacity claim
    /// only against a record it is shown as terminated; a record that merely
    /// disappears while its shard entry is still `Running` is fenced as
    /// `OwnershipUnknown` and keeps its pool slot for the daemon's lifetime.
    #[test]
    fn closing_a_running_terminal_releases_its_capacity_claim() {
        use crate::usecase::generation::GenerationRole;
        use crate::usecase::resources::allocator::{
            AllocatorDocument, ClaimState, ResourceAllocator, ResourceKind,
        };
        use crate::usecase::resources::durable::{ShardedRuntimeState, ShardedTerminalStore};
        use crate::usecase::resources::fixture::{
            FakeLogicalClock, MemoryArchive, MemoryFile, ObservedChildren, SharedBytes, policy,
        };

        let owner = DaemonGeneration::new();
        let allocator = SharedBytes::default();
        let archive = MemoryArchive::new();
        let mut store = ShardedTerminalStore::new(
            ShardedRuntimeState::new(
                owner,
                GenerationRole::Active,
                // One terminal slot, so a leaked claim refuses the relaunch below.
                ResourceAllocator::new(MemoryFile::new(&allocator), policy(1, 1)),
                Box::new(archive.clone()),
                Box::new(ObservedChildren::new().with(7, "start")),
                Box::new(FakeLogicalClock::at(10)),
            )
            .unwrap(),
        );
        let owned = |request: &TerminalLaunchRequest| {
            let (mut terminal, mut fence) = refs(request);
            terminal.daemon_generation = owner;
            fence.owner_daemon_generation = owner;
            (terminal, fence)
        };
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        let mut spawner = RetiringSpawner::default();
        let first = request();
        let (terminal, fence) = owned(&first);
        coordinator
            .launch(
                &first,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut spawner,
            )
            .unwrap();
        let document =
            || -> AllocatorDocument { serde_json::from_str(&allocator.get().unwrap()).unwrap() };
        assert_eq!(document().claim(&terminal).unwrap().state, ClaimState::Live);

        assert_eq!(
            coordinator
                .close_session(first.scope.session_id.unwrap(), &mut store, &mut spawner)
                .unwrap(),
            1
        );
        assert_eq!(
            document().claim(&terminal).unwrap().state,
            ClaimState::Released
        );
        assert_eq!(document().pool_used(ResourceKind::Terminal), 0);

        // The slot is usable again within the same daemon lifetime.
        let next = request();
        let (next_terminal, next_fence) = owned(&next);
        coordinator
            .launch(
                &next,
                next_terminal,
                next_fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut spawner,
            )
            .unwrap();
        assert_eq!(document().pool_used(ResourceKind::Terminal), 1);
    }

    /// The save that publishes the terminated state is the crash fence of a
    /// close: when it fails nothing is forgotten, and the retry converges on the
    /// same two saves without reaping the child a second time.
    #[test]
    fn a_close_whose_first_save_fails_forgets_nothing_and_converges_on_retry() {
        let request = request();
        let (terminal, fence) = refs(&request);
        let session = request.scope.session_id.unwrap();
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        let mut spawner = RetiringSpawner::default();
        // The launch takes two saves; the third one is the close's first.
        let mut failing = FailAfter(3);
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut failing,
                &mut spawner,
            )
            .unwrap();

        assert_eq!(
            coordinator.close_session(session, &mut failing, &mut spawner),
            Err(GenericTerminalError::Store)
        );
        assert_eq!(
            coordinator.snapshot().records[0].state,
            TerminalRuntimeState::Reclaimed
        );

        let mut store = Store::default();
        assert_eq!(
            coordinator.close_session(session, &mut store, &mut spawner),
            Ok(1)
        );
        assert_eq!(spawner.0, vec![terminal.clone()]);
        assert_eq!(store.0.len(), 2);
        assert_eq!(store.0[0].records[0].terminal, terminal);
        assert_eq!(store.0[0].records[0].state, TerminalRuntimeState::Reclaimed);
        assert_eq!(store.0[1].records, Vec::new());
    }

    #[test]
    fn session_close_keeps_a_live_terminal_when_termination_fails() {
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();

        // A reap that fails leaves the record for the durable teardown worker to
        // retry rather than forgetting a terminal whose child may still be alive.
        assert_eq!(
            coordinator.close_session(
                request.scope.session_id.unwrap(),
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::OrphanRunning
            ))
        );
        assert_eq!(coordinator.snapshot().records[0].terminal, terminal);
    }

    #[test]
    fn session_close_leaves_workspace_root_terminals_alone() {
        let mut request = request();
        request.scope.session_id = None;
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        let mut spawner = RetiringSpawner::default();
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut spawner,
            )
            .unwrap();

        assert_eq!(
            coordinator
                .close_session(SessionId::new(), &mut store, &mut spawner)
                .unwrap(),
            0
        );
        assert_eq!(coordinator.snapshot().records[0].terminal, terminal);
    }

    #[test]
    fn workspace_close_keeps_a_live_terminal_when_termination_fails() {
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();

        assert_eq!(
            coordinator.close_workspace(
                terminal.workspace_id,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::OrphanRunning
            ))
        );
        assert_eq!(coordinator.snapshot().records[0].terminal, terminal);
    }

    #[test]
    fn ambiguous_terminal_blocks_retirement_and_is_not_forgotten() {
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        coordinator
            .records
            .get_mut(&terminal.terminal_id.as_str())
            .unwrap()
            .state =
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::PersistAfterSpawn);

        assert_eq!(
            coordinator.retirement_blocker_count_in_workspace(terminal.workspace_id),
            1
        );
        assert!(
            coordinator
                .close_workspace(
                    terminal.workspace_id,
                    &mut store,
                    &mut Spawner(Ok(process())),
                )
                .is_err()
        );
        assert_eq!(coordinator.snapshot().records[0].terminal, terminal);

        for state in [
            TerminalRuntimeState::Running,
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::SpawnAmbiguous),
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::PersistAfterSpawn),
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::OrphanRunning),
        ] {
            assert!(state.requires_termination());
        }
        for state in [
            TerminalRuntimeState::Reserved,
            TerminalRuntimeState::Interrupted,
            TerminalRuntimeState::Sleeping,
            TerminalRuntimeState::Exited,
            TerminalRuntimeState::Reclaimed,
            TerminalRuntimeState::SpawnFailed,
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::IdentityUnknown),
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::PersistAfterExit),
        ] {
            assert!(!state.requires_termination());
        }
    }
    #[test]
    fn restart_projection_fences_reserved_records_and_rejects_unknown_launch_schema() {
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        coordinator
            .launch(
                &request,
                terminal,
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut Store::default(),
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        let mut reserved = coordinator.snapshot();
        reserved.records[0].state = TerminalRuntimeState::Reserved;
        let (reserved, interrupted) = reserved.reconcile_after_daemon_restart().unwrap();
        assert_eq!(interrupted, 1);
        assert_eq!(
            reserved.records[0].state,
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::IdentityUnknown)
        );

        let mut unknown = coordinator.snapshot();
        unknown.records[0].launch.schema_version += 1;
        assert_eq!(
            unknown.reconcile_after_daemon_restart(),
            Err(GenericTerminalError::InvalidSnapshot)
        );
    }

    #[test]
    fn snapshot_restore_and_capacity_edges_are_total() {
        let legacy: TerminalStoreSnapshot =
            serde_json::from_value(serde_json::json!({"records": []})).unwrap();
        assert_eq!(legacy, TerminalStoreSnapshot::default());

        let request = request();
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence.clone(),
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        assert_eq!(
            coordinator.launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::TerminalAlreadyExists)
        );
        let (other, other_fence) = refs(&request);
        assert_eq!(
            coordinator.launch(
                &request,
                other,
                other_fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::ConcurrencyExhausted)
        );

        let running = coordinator.snapshot();
        let (reconciled, count) = running.clone().reconcile_after_daemon_restart().unwrap();
        assert_eq!(count, 1);
        let (already_reconciling, count) =
            reconciled.clone().reconcile_after_daemon_restart().unwrap();
        assert_eq!(count, 1);
        assert_eq!(already_reconciling, reconciled);
        assert!(GenericTerminalCoordinator::from_snapshot(1, 64, 1, running).is_err());
        assert!(GenericTerminalCoordinator::from_snapshot(1, 64, 1, reconciled.clone()).is_ok());
        let mut wrong_reconcile = reconciled;
        wrong_reconcile.records[0].state =
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::SpawnAmbiguous);
        assert!(GenericTerminalCoordinator::from_snapshot(1, 64, 1, wrong_reconcile).is_err());

        coordinator
            .records
            .get_mut(&terminal.terminal_id.as_str())
            .unwrap()
            .state = TerminalRuntimeState::Reclaimed;
        assert_eq!(
            coordinator.replay_from(&terminal, 0, None),
            Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::IdentityUnknown
            ))
        );
    }
    #[test]
    fn resolve_once_persists_without_env_and_disconnect_keeps_slot() {
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut c = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        c.launch(
            &request,
            terminal.clone(),
            fence,
            Geometry { cols: 80, rows: 24 },
            &mut Resolver,
            &mut store,
            &mut Spawner(Ok(process())),
        )
        .unwrap();
        assert_eq!(store.0.len(), 2);
        let encoded = format!("{:?}", store.0);
        assert!(!encoded.contains("xterm-256color"));
        c.disconnect(ConnectionId::new(), &mut Writer::default());
        assert_eq!(c.occupied_slots(), 1);
        assert_eq!(c.terminal_snapshot(&terminal).unwrap().terminal, terminal);
    }

    #[test]
    fn workspace_root_scope_launches_and_fences_without_a_session() {
        let request = TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope: TerminalLaunchScope {
                workspace_id: WorkspaceId::new(),
                session_id: None,
                worktree_id: WorktreeId::new(),
            },
        };
        let (terminal, fence) = refs(&request);
        assert_eq!(terminal.session_id, None);
        assert_eq!(fence.session_id, None);
        let mut c = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        c.launch(
            &request,
            terminal.clone(),
            fence,
            Geometry { cols: 80, rows: 24 },
            &mut Resolver,
            &mut store,
            &mut Spawner(Ok(process())),
        )
        .unwrap();
        // The root terminal is registered and fenced by its own reference.
        c.output(&terminal, b"root\n".to_vec()).unwrap();
        assert_eq!(c.terminal_snapshot(&terminal).unwrap().terminal, terminal);
    }

    #[test]
    fn exited_terminal_keeps_its_retained_output_available_for_resume() {
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        coordinator.output(&terminal, b"done".to_vec()).unwrap();
        coordinator.exit(&terminal, 0, &mut store).unwrap();

        assert_eq!(
            coordinator.replay_from(&terminal, 0, None).unwrap()[0].data,
            b"done"
        );
    }
    #[test]
    fn completed_inventory_lists_only_exited_in_scope_tombstones() {
        use usagi_core::domain::terminal_launch::TerminalKind;
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(4, 64, 1);
        let mut store = Store::default();
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        // A running terminal is not a completed tombstone.
        assert_eq!(
            coordinator.completed_inventory(&request.scope),
            [] as [usagi_core::domain::terminal_visibility::CompletedTerminalEntry; 0]
        );

        coordinator
            .output(&terminal, b"final output".to_vec())
            .unwrap();
        coordinator.exit(&terminal, 5, &mut store).unwrap();

        let completed = coordinator.completed_inventory(&request.scope);
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].kind, TerminalKind::Terminal);
        assert!(completed[0].terminal.fences(&terminal));
        assert_eq!(completed[0].exit_status, 5);
        assert_eq!(completed[0].base_offset, 0);
        assert_eq!(
            completed[0].final_output_offset,
            "final output".len() as u64
        );

        // Another scope does not see this tombstone.
        let other_scope = usagi_core::domain::terminal_launch::TerminalLaunchScope {
            workspace_id: WorkspaceId::new(),
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        assert_eq!(
            coordinator.completed_inventory(&other_scope),
            [] as [usagi_core::domain::terminal_visibility::CompletedTerminalEntry; 0]
        );
    }

    #[test]
    fn ambiguity_blocks_replacement_until_verified_exit_or_gone() {
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut c = GenericTerminalCoordinator::new(1, 64, 1);
        let mut store = Store::default();
        assert_eq!(
            c.launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Err(SpawnFailure::Ambiguous))
            ),
            Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::SpawnAmbiguous
            ))
        );
        assert_eq!(c.occupied_slots(), 1);
        c.reconcile(&terminal, ProcessObservation::Gone, &mut store)
            .unwrap();
        assert_eq!(c.occupied_slots(), 0);
    }
    #[test]
    fn rejects_scope_mismatch_before_resolve() {
        let request = request();
        let (mut terminal, fence) = refs(&request);
        terminal.daemon_generation = DaemonGeneration::new();
        let mut c = GenericTerminalCoordinator::new(1, 64, 1);
        assert_eq!(
            c.launch(
                &request,
                terminal,
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut Store::default(),
                &mut Spawner(Ok(process()))
            ),
            Err(GenericTerminalError::ScopeMismatch)
        );
    }
    #[test]
    fn failures_and_reconciliation_remain_fenced() {
        struct BadResolver;
        impl TerminalProfileResolver for BadResolver {
            fn resolve(
                &mut self,
                request: &TerminalLaunchRequest,
            ) -> Result<ResolvedTerminalLaunch, TerminalLaunchValidationError> {
                let mut resolved = Resolver.resolve(request)?;
                resolved.snapshot.schema_version = 0;
                Ok(resolved)
            }
        }
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut c = GenericTerminalCoordinator::new(2, 64, 1);
        assert_eq!(
            c.terminal_snapshot(&terminal),
            Err(GenericTerminalError::UnknownTerminal)
        );
        assert_eq!(
            c.launch(
                &request,
                terminal.clone(),
                fence.clone(),
                Geometry { cols: 80, rows: 24 },
                &mut BadResolver,
                &mut Store::default(),
                &mut Spawner(Ok(process()))
            ),
            Err(GenericTerminalError::ScopeMismatch)
        );
        assert_eq!(
            c.launch(
                &request,
                terminal,
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut Store::default(),
                &mut Spawner(Err(SpawnFailure::Definite))
            ),
            Err(GenericTerminalError::SpawnFailed)
        );
        let (live, live_fence) = refs(&request);
        let mut store = Store::default();
        c.launch(
            &request,
            live.clone(),
            live_fence,
            Geometry { cols: 80, rows: 24 },
            &mut Resolver,
            &mut store,
            &mut Spawner(Ok(process())),
        )
        .unwrap();
        c.reconcile(
            &live,
            ProcessObservation::VerifiedAlive(process()),
            &mut store,
        )
        .unwrap();
        assert_eq!(
            c.snapshot()
                .records
                .iter()
                .find(|record| record.terminal == live)
                .unwrap()
                .state,
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::OrphanRunning)
        );
        c.reconcile(&live, ProcessObservation::Unknown, &mut store)
            .unwrap();
        assert_eq!(
            c.snapshot()
                .records
                .iter()
                .find(|record| record.terminal == live)
                .unwrap()
                .state,
            TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::IdentityUnknown)
        );
        let (exiting, exiting_fence) = refs(&request);
        c.launch(
            &request,
            exiting.clone(),
            exiting_fence,
            Geometry { cols: 80, rows: 24 },
            &mut Resolver,
            &mut store,
            &mut Spawner(Ok(process())),
        )
        .unwrap();
        c.exit(&exiting, 0, &mut store).unwrap();
        assert_eq!(c.occupied_slots(), 1);
        let (failing, failing_fence) = refs(&request);
        assert_eq!(
            c.launch(
                &request,
                failing,
                failing_fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut FailingStore,
                &mut Spawner(Ok(process()))
            ),
            Err(GenericTerminalError::Store)
        );
    }
    #[test]
    fn resolver_store_and_terminal_identity_failures_are_typed() {
        struct RejectingResolver;
        impl TerminalProfileResolver for RejectingResolver {
            fn resolve(
                &mut self,
                request: &TerminalLaunchRequest,
            ) -> Result<ResolvedTerminalLaunch, TerminalLaunchValidationError> {
                Err(TerminalLaunchValidationError::UnknownProfile {
                    profile_id: request.profile_id.clone(),
                })
            }
        }
        let request = request();
        let (terminal, fence) = refs(&request);
        let mut coordinator = GenericTerminalCoordinator::new(2, 64, 1);
        assert_eq!(
            coordinator.launch(
                &request,
                terminal,
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut RejectingResolver,
                &mut Store::default(),
                &mut Spawner(Ok(process()))
            ),
            Err(GenericTerminalError::Launch(
                TerminalLaunchValidationError::UnknownProfile {
                    profile_id: request.profile_id.clone()
                }
            ))
        );
        let (persist_after_spawn, spawn_fence) = refs(&request);
        assert_eq!(
            coordinator.launch(
                &request,
                persist_after_spawn,
                spawn_fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut FailAfter(2),
                &mut Spawner(Ok(process()))
            ),
            Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::PersistAfterSpawn
            ))
        );
        let (live, live_fence) = refs(&request);
        let mut store = Store::default();
        coordinator
            .launch(
                &request,
                live.clone(),
                live_fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        let key = live.terminal_id.as_str();
        coordinator
            .records
            .get_mut(&key)
            .unwrap()
            .terminal
            .daemon_generation = DaemonGeneration::new();
        let stale = coordinator.records[&key].terminal.clone();
        assert_eq!(
            coordinator.terminal_snapshot(&stale),
            Err(GenericTerminalError::Terminal(RegistryError::StaleTarget))
        );
        assert_eq!(
            coordinator.terminal_exit_status(&stale),
            Err(GenericTerminalError::TerminalGenerationMismatch)
        );
    }

    /// Launches, drains one output chunk, and exits one generic terminal.
    fn run_terminal(
        coordinator: &mut GenericTerminalCoordinator,
        store: &mut dyn TerminalStore,
        bytes: &[u8],
    ) -> TerminalRef {
        let request = request();
        let (terminal, fence) = refs(&request);
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                store,
                &mut Spawner(Ok(process())),
            )
            .expect("the fixture admits this launch");
        coordinator.output(&terminal, bytes.to_vec()).unwrap();
        coordinator.exit(&terminal, 0, store).unwrap();
        terminal
    }

    #[test]
    fn a_launch_reserves_its_final_and_a_failed_launch_gives_the_capacity_back() {
        let (retention, _clock) = crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut coordinator =
            GenericTerminalCoordinator::with_retention(4, 64, 1, retention.clone());
        let request = request();
        let (terminal, fence) = refs(&request);
        // A definite spawn failure never produces a final, so its reservation
        // must not keep occupying the aggregate budget.
        assert_eq!(
            coordinator.launch(
                &request,
                terminal,
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut Store::default(),
                &mut Spawner(Err(SpawnFailure::Definite)),
            ),
            Err(GenericTerminalError::SpawnFailed)
        );
        assert_eq!(retention.metrics().reserved_finals, 0);
        assert_eq!(retention.metrics().retained_finals, 0);

        // A successful run commits its final into the reserved capacity.
        let mut store = Store::default();
        let terminal = run_terminal(&mut coordinator, &mut store, b"final output");
        let metrics = retention.metrics();
        assert_eq!(metrics.reserved_finals, 0);
        assert_eq!(metrics.retained_finals, 1);
        assert_eq!(metrics.retained_bytes, 12);
        assert!(retention.lookup(&terminal).retained().is_some());
    }

    #[test]
    fn a_screen_budget_refusal_is_persisted_without_spawning_a_pty() {
        let (retention, _clock) = crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut coordinator =
            GenericTerminalCoordinator::with_retention(1, 64, 1, retention.clone());
        coordinator.terminals =
            TerminalRegistry::new(64, 1).with_screen_cell_budgets(1, usize::MAX);
        let request = request();
        let (terminal, fence) = refs(&request);
        let spawns = std::cell::Cell::new(0);
        let mut store = Store::default();

        assert_eq!(
            coordinator.launch(
                &request,
                terminal,
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut CountingSpawner(&spawns),
            ),
            Err(GenericTerminalError::Terminal(
                RegistryError::ScreenBudgetExceeded
            ))
        );
        assert_eq!(spawns.get(), 0);
        assert_eq!(retention.metrics().reserved_finals, 0);
        assert_eq!(
            coordinator.snapshot().records[0].state,
            TerminalRuntimeState::SpawnFailed
        );
        assert_eq!(
            store.0.last().unwrap().records[0].state,
            TerminalRuntimeState::SpawnFailed
        );
    }

    /// Counts spawns so a rejected launch can prove no PTY was started.
    struct CountingSpawner<'a>(&'a std::cell::Cell<usize>);
    impl GenericPtySpawner for CountingSpawner<'_> {
        fn spawn(
            &mut self,
            _: &ResolvedTerminalLaunch,
            _: &TerminalRef,
            _: Geometry,
        ) -> Result<ProcessIdentity, SpawnFailure> {
            self.0.set(self.0.get() + 1);
            Ok(ProcessIdentity {
                pid: 9,
                start_identity: "start".into(),
                process_group: 9,
            })
        }
    }

    #[test]
    fn an_exhausted_retention_budget_refuses_the_launch_before_spawn() {
        let (retention, clock) = crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut coordinator =
            GenericTerminalCoordinator::with_retention(8, 64, 1, retention.clone());
        let mut store = Store::default();
        let mut retained = Vec::new();
        for _ in 0..3 {
            retained.push(run_terminal(&mut coordinator, &mut store, b"x"));
        }
        // All three finals are inside the minimum visibility TTL.
        clock.advance(1);
        let request = request();
        let (terminal, fence) = refs(&request);
        let spawns = std::cell::Cell::new(0);
        let rejected = coordinator.launch(
            &request,
            terminal,
            fence,
            Geometry { cols: 80, rows: 24 },
            &mut Resolver,
            &mut store,
            &mut CountingSpawner(&spawns),
        );
        assert!(matches!(
            rejected,
            Err(GenericTerminalError::RetentionExhausted(_))
        ));
        // Nothing was spawned and no protected final was deleted to make room.
        assert_eq!(spawns.get(), 0);
        assert_eq!(retention.metrics().retained_finals, 3);
        assert_eq!(retention.metrics().evicted_finals, 0);
        for terminal in &retained {
            assert!(coordinator.terminal_exit_status(terminal).is_ok());
        }
        // Past the TTL the same launch admits, because the reserve path
        // collects first.
        clock.advance(30);
        let later = super::tests::request();
        let (terminal, fence) = refs(&later);
        assert!(
            coordinator
                .launch(
                    &later,
                    terminal,
                    fence,
                    Geometry { cols: 80, rows: 24 },
                    &mut Resolver,
                    &mut store,
                    &mut CountingSpawner(&spawns),
                )
                .is_ok()
        );
        // The one spawn belongs to the admitted launch, never to the rejected one.
        assert_eq!(spawns.get(), 1);
        assert!(retention.metrics().evicted_finals >= 1);
    }

    #[test]
    fn a_collected_final_leaves_no_record_journal_or_untyped_query() {
        let (retention, clock) = crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut coordinator =
            GenericTerminalCoordinator::with_retention(4, 64, 1, retention.clone());
        let mut store = Store::default();
        let terminal = run_terminal(&mut coordinator, &mut store, b"bye");
        clock.advance(1000);
        retention.collect();
        assert_eq!(coordinator.collect_garbage(&mut store), 1);
        // The durable record, the journal, and the inventory entry are gone.
        assert_eq!(
            coordinator.snapshot().records,
            [] as [crate::usecase::generic_terminal::DurableTerminalRecord; 0]
        );
        assert_eq!(
            coordinator.completed_inventory(&request().scope),
            [] as [usagi_core::domain::terminal_visibility::CompletedTerminalEntry; 0]
        );
        assert!(
            store
                .0
                .last()
                .is_some_and(|snapshot| snapshot.records.is_empty())
        );
        // The query is typed: expired history, not an unknown terminal and not
        // some other terminal's replay.
        assert_eq!(
            coordinator.terminal_snapshot(&terminal),
            Err(GenericTerminalError::FinalEvicted(
                usagi_core::domain::terminal_retention::EvictionReason::AgeExpired
            ))
        );
        assert_eq!(
            coordinator.replay_from(&terminal, 0, None),
            Err(GenericTerminalError::FinalEvicted(
                usagi_core::domain::terminal_retention::EvictionReason::AgeExpired
            ))
        );
        // A terminal the authority never held stays unknown.
        let (stranger, _) = refs(&request());
        assert_eq!(
            coordinator.terminal_snapshot(&stranger),
            Err(GenericTerminalError::UnknownTerminal)
        );
        // A second pass is idempotent.
        assert_eq!(coordinator.collect_garbage(&mut store), 0);
        assert_eq!(coordinator.retention().metrics().retained_finals, 0);
    }

    #[test]
    fn a_final_a_client_is_still_draining_is_not_collected() {
        let (retention, clock) = crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut coordinator =
            GenericTerminalCoordinator::with_retention(4, 64, 1, retention.clone());
        let mut store = Store::default();
        let request = request();
        let (terminal, fence) = refs(&request);
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        let connection = ConnectionId::new();
        let mut history = String::new();
        for line in 0..30 {
            writeln!(history, "line {line}\r").unwrap();
        }
        let history = history.into_bytes();
        coordinator.output(&terminal, history).unwrap();
        let before = coordinator.terminal_snapshot(&terminal).unwrap();
        assert!(
            usagi_core::usecase::vt_screen::VtScreen::from_checkpoint(&before.screen)
                .unwrap()
                .scrollback_len()
                > 0
        );
        let attached = coordinator.attach(&terminal, connection).unwrap();
        // A live attachment can write, and the bytes reach the PTY writer.
        let mut pty = Writer::default();
        assert_eq!(
            coordinator.input(
                &terminal,
                InputRequest {
                    subscription: attached.subscription,
                    connection,
                    client: ClientId::new(),
                    request: RequestId::new(),
                    input_seq: 0,
                    operation: None,
                },
                b"\x0c",
                &mut pty,
            ),
            Ok(InputAck::Written)
        );
        assert_eq!(pty.0, b"\x0c");
        let cleared = coordinator.terminal_snapshot(&terminal).unwrap();
        assert_eq!(cleared.base_offset, cleared.output_offset);
        let cleared_screen =
            usagi_core::usecase::vt_screen::VtScreen::from_checkpoint(&cleared.screen).unwrap();
        assert_eq!(cleared_screen.scrollback_len(), 0);
        assert_eq!(cleared_screen.cursor(), (0, 0));
        assert!(
            cleared_screen
                .cells()
                .iter()
                .all(|row| row.trim().is_empty())
        );
        coordinator.exit(&terminal, 0, &mut store).unwrap();
        clock.advance(1000);
        retention.collect();
        assert_eq!(coordinator.collect_garbage(&mut store), 0);
        assert!(coordinator.terminal_snapshot(&terminal).is_ok());

        // Detaching releases the protection, and the next pass collects it.
        coordinator
            .detach(
                &terminal,
                attached.subscription,
                connection,
                &mut Writer::default(),
            )
            .unwrap();
        retention.collect();
        assert_eq!(coordinator.collect_garbage(&mut store), 1);
    }

    #[test]
    fn a_live_connection_sweep_releases_every_stale_generic_final() {
        let (retention, clock) = crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut coordinator =
            GenericTerminalCoordinator::with_retention(4, 64, 1, retention.clone());
        let mut store = Store::default();
        let request = request();
        let (terminal, fence) = refs(&request);
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        let connection = ConnectionId::new();
        coordinator.attach(&terminal, connection).unwrap();
        coordinator.exit(&terminal, 0, &mut store).unwrap();
        clock.advance(1000);
        coordinator.retain_live_connections(&BTreeSet::new(), &mut Writer::default());
        // The exact path remains idempotent after a coalesced sweep.
        coordinator.disconnect(connection, &mut Writer::default());
        retention.collect();
        assert_eq!(coordinator.collect_garbage(&mut store), 1);
    }

    #[test]
    fn a_restart_reimports_exited_records_so_the_budget_survives_it() {
        let (retention, clock) = crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut coordinator = GenericTerminalCoordinator::with_retention(4, 64, 1, retention);
        let mut store = Store::default();
        let terminal = run_terminal(&mut coordinator, &mut store, b"gone");
        let snapshot = coordinator.snapshot();
        drop(coordinator);

        // A fresh daemon rebuilds the accounting from the durable records; the
        // reservation of the previous process is not carried over.
        let (restarted_retention, restart_clock) =
            crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut restarted = GenericTerminalCoordinator::from_snapshot_with_retention(
            4,
            64,
            1,
            snapshot,
            restarted_retention.clone(),
        )
        .unwrap();
        let metrics = restarted_retention.metrics();
        assert_eq!(metrics.retained_finals, 1);
        assert_eq!(metrics.reserved_finals, 0);
        assert_eq!(
            metrics.retained_bytes,
            crate::usecase::terminal_retention_ipc::RESTORED_FINAL_BYTES
        );
        // It ages out of the restored budget like any other final.
        restart_clock.advance(1000);
        restarted_retention.collect();
        let mut store = Store::default();
        assert_eq!(restarted.collect_garbage(&mut store), 1);
        assert!(restarted_retention.lookup(&terminal).marker().is_some());
        clock.advance(1);
    }

    #[test]
    fn a_store_failure_during_collection_converges_on_the_next_pass() {
        let (retention, clock) = crate::usecase::terminal_retention_ipc::tests::manual_retention();
        let mut coordinator =
            GenericTerminalCoordinator::with_retention(4, 64, 1, retention.clone());
        let mut store = Store::default();
        let terminal = run_terminal(&mut coordinator, &mut store, b"x");
        clock.advance(1000);
        retention.collect();
        // The store write fails, but the runtime is not resurrected: the record
        // is gone from memory and the query stays typed.
        assert_eq!(coordinator.collect_garbage(&mut FailingStore), 1);
        assert_eq!(
            coordinator.snapshot().records,
            [] as [crate::usecase::generic_terminal::DurableTerminalRecord; 0]
        );
        assert_eq!(
            coordinator.terminal_snapshot(&terminal),
            Err(GenericTerminalError::FinalEvicted(
                usagi_core::domain::terminal_retention::EvictionReason::AgeExpired
            ))
        );
        // A later successful write publishes the same converged snapshot.
        coordinator.persist(&mut store).unwrap();
        assert_eq!(
            store.0.last().unwrap().records,
            [] as [crate::usecase::generic_terminal::DurableTerminalRecord; 0]
        );
    }

    #[test]
    fn marker_overflow_gc_reconcile_close_and_definite_spawn_keep_resources_bounded() {
        struct FailSecondSave(usize);
        impl TerminalStore for FailSecondSave {
            fn save(&mut self, _: TerminalStoreSnapshot) -> Result<(), StoreError> {
                self.0 += 1;
                if self.0 == 2 {
                    Err(StoreError::Unavailable)
                } else {
                    Ok(())
                }
            }
        }

        let mut budget = crate::usecase::terminal_retention_ipc::tests::small_budget();
        budget.max_eviction_markers = 1;
        budget.max_gc_batch = 8;
        let clock = std::sync::Arc::new(
            crate::usecase::terminal_retention_ipc::tests::ManualClock::default(),
        );
        let retention = SharedTerminalRetention::with_budget_and_clock(budget, clock.clone());
        let mut coordinator =
            GenericTerminalCoordinator::with_retention(8, 64, 1, retention.clone());
        let mut store = Store::default();

        // 1. Marker-overflow GC still sweeps exited terminals whose markers aged out.
        let t1 = run_terminal(&mut coordinator, &mut store, b"1");
        clock.advance(1);
        let t2 = run_terminal(&mut coordinator, &mut store, b"2");
        clock.advance(1);
        let t3 = run_terminal(&mut coordinator, &mut store, b"3");
        clock.advance(1000);
        retention.collect();
        assert!(matches!(retention.lookup(&t1), FinalLookup::Unknown));
        assert!(matches!(retention.lookup(&t2), FinalLookup::Unknown));
        assert!(matches!(retention.lookup(&t3), FinalLookup::Evicted(_)));
        assert_eq!(coordinator.collect_garbage(&mut store), 3);
        assert_eq!(
            coordinator.snapshot().records,
            [] as [DurableTerminalRecord; 0]
        );

        // 2. reconcile on Exited is a no-op; reconcile with store error rolls back;
        //    reconcile(Gone) transitions to Reclaimed and forgets screen + retention.
        let exited = run_terminal(&mut coordinator, &mut store, b"done");
        coordinator
            .reconcile(&exited, ProcessObservation::Gone, &mut store)
            .unwrap();
        assert_eq!(
            coordinator.snapshot().records[0].state,
            TerminalRuntimeState::Exited
        );
        let req = request();
        let (live, op) = refs(&req);
        coordinator
            .launch(
                &req,
                live.clone(),
                op,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        // A failed launch for a terminal that already holds a reservation in the
        // shared retention ledger (`reserved_fresh == false`) must not release it.
        let (pre_reserved, pre_op) = refs(&req);
        retention.reserve(&pre_reserved).unwrap();
        assert_eq!(retention.metrics().reserved_finals, 2);
        assert_eq!(
            coordinator.launch(
                &req,
                pre_reserved.clone(),
                pre_op,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut FailingStore,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::Store)
        );
        assert_eq!(retention.metrics().reserved_finals, 2);
        retention.release(&pre_reserved);
        assert_eq!(retention.metrics().reserved_finals, 1);

        assert_eq!(
            coordinator.reconcile(&live, ProcessObservation::Gone, &mut FailingStore),
            Err(GenericTerminalError::Store)
        );
        assert_eq!(
            coordinator
                .snapshot()
                .records
                .iter()
                .find(|record| record.terminal == live)
                .unwrap()
                .state,
            TerminalRuntimeState::Running
        );
        coordinator
            .reconcile(&live, ProcessObservation::Gone, &mut store)
            .unwrap();
        assert_eq!(retention.metrics().reserved_finals, 0);
        assert_eq!(
            coordinator.terminal_snapshot(&live),
            Err(GenericTerminalError::Terminal(RegistryError::StaleTarget))
        );

        // 3. Definite spawn failure forgets screen and rolls back state if persist fails.
        let (fail_save_t, fail_save_op) = refs(&req);
        assert_eq!(
            coordinator.launch(
                &req,
                fail_save_t.clone(),
                fail_save_op,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut FailSecondSave(0),
                &mut Spawner(Err(SpawnFailure::Definite)),
            ),
            Err(GenericTerminalError::Store)
        );
        assert_eq!(
            coordinator
                .snapshot()
                .records
                .iter()
                .find(|record| record.terminal == fail_save_t)
                .unwrap()
                .state,
            TerminalRuntimeState::Reserved
        );
        assert_eq!(
            coordinator.terminal_snapshot(&fail_save_t),
            Err(GenericTerminalError::Terminal(RegistryError::StaleTarget))
        );

        // 4. close_workspace transitions non-live Reserved targets to Reclaimed
        //    before the first crash-fence persist so global claims are released.
        store.0.clear();
        let closed = coordinator
            .close_workspace(
                req.scope.workspace_id,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        assert!(closed >= 1);
        assert_eq!(
            store.0[0]
                .records
                .iter()
                .find(|record| record.terminal == fail_save_t)
                .unwrap()
                .state,
            TerminalRuntimeState::Reclaimed
        );
        assert!(
            store.0[0]
                .records
                .iter()
                .filter(|record| record.terminal.workspace_id == req.scope.workspace_id)
                .all(|record| matches!(
                    record.state,
                    TerminalRuntimeState::Exited | TerminalRuntimeState::Reclaimed
                ))
        );
        assert!(
            store
                .0
                .last()
                .unwrap()
                .records
                .iter()
                .all(|record| record.terminal.workspace_id != req.scope.workspace_id)
        );
    }

    #[test]
    fn screen_checkpoints_and_generic_terminal_resume_enforces_lineage_and_rollback() {
        use usagi_core::domain::terminal_launch::ScreenCheckpointRef;

        struct BackpressureStore;
        impl TerminalStore for BackpressureStore {
            fn save(&mut self, _: TerminalStoreSnapshot) -> Result<(), StoreError> {
                Err(StoreError::RetentionBackpressure)
            }
        }

        let mut coordinator = GenericTerminalCoordinator::new(4, 64, 1);
        let mut store = Store::default();
        let request = request();
        let (terminal, fence) = refs(&request);
        coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        coordinator
            .output(&terminal, b"hello screen\r\n".to_vec())
            .unwrap();

        // Live screen revisions and capture work while Running.
        let revisions = coordinator.live_screen_revisions();
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].0, terminal);
        assert!(revisions[0].1 > 0);
        let (offset, cp) = coordinator
            .capture_screen_checkpoint(&terminal)
            .expect("live terminal captures screen checkpoint");
        assert_eq!(offset, revisions[0].1);
        assert_eq!(cp.geometry.cols, 80);

        let cp_ref = ScreenCheckpointRef::new("a".repeat(64), offset, chrono::Utc::now()).unwrap();
        assert!(
            coordinator
                .record_screen_checkpoint(&terminal, cp_ref.clone(), &mut store)
                .unwrap()
        );
        // Recording the exact same pointer again is an idempotent no-op.
        assert!(
            !coordinator
                .record_screen_checkpoint(&terminal, cp_ref.clone(), &mut store)
                .unwrap()
        );
        assert_eq!(
            coordinator.screen_checkpoint_for(&terminal),
            Some(cp_ref.clone())
        );
        assert_eq!(
            coordinator.referenced_screen_checkpoints(),
            BTreeSet::from([(terminal.terminal_id, "a".repeat(64))])
        );

        // Hydrate as Interrupted after a cold crash.
        let mut snapshot = coordinator.snapshot();
        assert_eq!(snapshot.records.len(), 1);
        snapshot.records[0].state = TerminalRuntimeState::Interrupted;
        let mut interrupted =
            GenericTerminalCoordinator::from_snapshot(4, 64, 1, snapshot).unwrap();
        assert!(interrupted.capture_screen_checkpoint(&terminal).is_none());
        assert_eq!(
            interrupted.output(&terminal, b"x".to_vec()),
            Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::IdentityUnknown
            ))
        );

        // Interrupted restore entries expose the exact target + checkpoint.
        let entries = interrupted.interrupted_restore_entries(terminal.workspace_id);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].resumable);
        assert_eq!(entries[0].screen_checkpoint, Some(cp_ref.clone()));
        assert_eq!(
            interrupted.interrupted_restore_entries(WorkspaceId::new()),
            []
        );
        let target = entries[0].target.clone().expect("resumable target");

        // Invalid target (wrong workspace) fails validation before touching records.
        let mut invalid_target = target.clone();
        invalid_target.workspace_id = WorkspaceId::new();
        let (replacement_bad, fence_bad) = refs(&request);
        assert_eq!(
            interrupted.resume_terminal(
                &invalid_target,
                replacement_bad,
                fence_bad,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::ScopeMismatch)
        );

        // Unknown source terminal fails with UnknownTerminal.
        let mut missing_target = target.clone();
        missing_target.source_terminal.terminal_id = TerminalId::new();
        let (replacement_missing, fence_missing) = refs(&request);
        assert_eq!(
            interrupted.resume_terminal(
                &missing_target,
                replacement_missing,
                fence_missing,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::UnknownTerminal)
        );

        // Mismatched continuation / profile_revision fails with ScopeMismatch.
        let mut mismatched_target = target.clone();
        mismatched_target.profile_revision = 99;
        let (replacement_mismatch, fence_mismatch) = refs(&request);
        assert_eq!(
            interrupted.resume_terminal(
                &mismatched_target,
                replacement_mismatch,
                fence_mismatch,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::ScopeMismatch)
        );

        // Duplicate replacement terminal id fails with TerminalAlreadyExists.
        let (_, mut fence_dup) = refs(&request);
        fence_dup.owner_daemon_generation = terminal.daemon_generation;
        assert_eq!(
            interrupted.resume_terminal(
                &target,
                terminal.clone(),
                fence_dup,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::TerminalAlreadyExists)
        );

        // RetentionBackpressure rolls back source supersession cleanly.
        let (replacement_bp, fence_bp) = refs(&request);
        assert_eq!(
            interrupted.resume_terminal(
                &target,
                replacement_bp,
                fence_bp,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut BackpressureStore,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::RetentionBackpressure)
        );
        assert_eq!(
            interrupted
                .interrupted_restore_entries(terminal.workspace_id)
                .len(),
            1
        );

        // Happy-path resume supersedes the source and starts a fresh live terminal.
        let (replacement, fence_ok) = refs(&request);
        interrupted
            .resume_terminal(
                &target,
                replacement.clone(),
                fence_ok,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        assert_eq!(
            interrupted.interrupted_restore_entries(terminal.workspace_id),
            []
        );

        // Resuming an already-superseded source returns ResumeConflict.
        let (replacement_2, fence_2) = refs(&request);
        assert!(matches!(
            interrupted.resume_terminal(
                &target,
                replacement_2,
                fence_2,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::ResumeConflict(_))
        ));

        // Active lineage conflict & non-interrupted state conflict + missing resume_source entry.
        let live_cont = target.continuation;
        let base_record = interrupted
            .records
            .get(&terminal.terminal_id.as_str())
            .unwrap()
            .clone();
        let mut extra = base_record.clone();
        extra.terminal.terminal_id = TerminalId::new();
        extra.operation.operation_id = OperationId::new();
        extra.state = TerminalRuntimeState::Interrupted;
        extra.superseded_by = None;
        extra.continuation = Some(live_cont);
        let extra_source = extra.resume_source.unwrap();
        let extra_target = TerminalResumeTarget {
            source_id: extra_source,
            source_terminal: extra.terminal.clone(),
            ..target
        };
        let mut no_source = extra.clone();
        no_source.terminal.terminal_id = TerminalId::new();
        no_source.operation.operation_id = OperationId::new();
        no_source.continuation = Some(TerminalContinuationRef::new());
        no_source.resume_source = None;
        let mut no_cont = extra.clone();
        no_cont.terminal.terminal_id = TerminalId::new();
        no_cont.operation.operation_id = OperationId::new();
        no_cont.continuation = None;
        interrupted
            .records
            .insert(extra.terminal.terminal_id.as_str(), extra);
        interrupted
            .records
            .insert(no_source.terminal.terminal_id.as_str(), no_source);
        interrupted
            .records
            .insert(no_cont.terminal.terminal_id.as_str(), no_cont);
        let entries2 = interrupted.interrupted_restore_entries(terminal.workspace_id);
        assert_eq!(entries2.len(), 1);
        assert!(!entries2[0].resumable);
        let (rep_active, fence_active) = refs(&request);
        assert!(matches!(
            interrupted.resume_terminal(
                &extra_target,
                rep_active,
                fence_active,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::ResumeConflict(_))
        ));

        // Non-interrupted state (Exited) fails with ResumeConflict.
        interrupted
            .records
            .get_mut(&replacement.terminal_id.as_str())
            .unwrap()
            .state = TerminalRuntimeState::Exited;
        interrupted
            .records
            .get_mut(&extra_target.source_terminal.terminal_id.as_str())
            .unwrap()
            .state = TerminalRuntimeState::Exited;
        let (rep_exited, fence_exited) = refs(&request);
        assert!(matches!(
            interrupted.resume_terminal(
                &extra_target,
                rep_exited,
                fence_exited,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            ),
            Err(GenericTerminalError::ResumeConflict(_))
        ));
    }

    #[test]
    fn resume_at_capacity_credits_identity_unknown_slot_and_checkpoint_rolls_back_on_store_error() {
        let request = request();
        let (source_terminal, source_fence) = refs(&request);
        let mut store = Store::default();
        let mut live = GenericTerminalCoordinator::new(1, 4096, 8);
        live.launch(
            &request,
            source_terminal.clone(),
            source_fence,
            Geometry { cols: 80, rows: 24 },
            &mut Resolver,
            &mut store,
            &mut Spawner(Ok(process())),
        )
        .unwrap();

        // Persist failure rolls back screen_checkpoint so a retry commits cleanly.
        let cp_ref = usagi_core::domain::terminal_launch::ScreenCheckpointRef::new(
            "c".repeat(64),
            12,
            chrono::Utc::now(),
        )
        .unwrap();
        let mut failing_store = FailAfter(0);
        assert_eq!(
            live.record_screen_checkpoint(&source_terminal, cp_ref.clone(), &mut failing_store),
            Err(GenericTerminalError::Store)
        );
        assert_eq!(live.screen_checkpoint_for(&source_terminal), None);
        assert_eq!(
            live.record_screen_checkpoint(&source_terminal, cp_ref.clone(), &mut store),
            Ok(true)
        );
        assert_eq!(live.screen_checkpoint_for(&source_terminal), Some(cp_ref));

        // After restart, the sole slot is occupied by IdentityUnknown.
        let (snapshot, _) = live.snapshot().reconcile_after_daemon_restart().unwrap();
        let mut restarted =
            GenericTerminalCoordinator::from_snapshot(1, 4096, 8, snapshot).unwrap();
        assert_eq!(restarted.occupied_slots(), 1);
        assert_eq!(
            restarted.ensure_launch_capacity(),
            Err(GenericTerminalError::ConcurrencyExhausted)
        );
        let entry = restarted
            .interrupted_restore_entries(source_terminal.workspace_id)
            .pop()
            .expect("reconciled entry");
        let target = entry.target.expect("resume target");

        // An unknown source does not get slot credit when at capacity.
        let mut foreign_target = target.clone();
        foreign_target.source_terminal.terminal_id = TerminalId::new();
        assert_eq!(
            restarted.ensure_resume_capacity(&foreign_target),
            Err(GenericTerminalError::ConcurrencyExhausted)
        );

        // Resuming the IdentityUnknown source succeeds even at limit == 1,
        // and supersession releases its old checkpoint pointer.
        assert_eq!(restarted.ensure_resume_capacity(&target), Ok(()));
        let (replacement, rep_fence) = refs(&request);
        restarted
            .resume_terminal(
                &target,
                replacement,
                rep_fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut Spawner(Ok(process())),
            )
            .unwrap();
        assert_eq!(restarted.screen_checkpoint_for(&source_terminal), None);
    }
}
