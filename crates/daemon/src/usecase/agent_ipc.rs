//! Daemon-owned Agent launch IPC owner.
//!
//! This module turns a product-neutral [`AgentLaunchIntent`] into a durable
//! launch through [`super::orchestration`] and [`RuntimeCoordinator`], resolving the
//! target checkout only through the injected #268 [`SessionScopeResolver`].  It
//! reuses the shared terminal registry/stream contract owned by the coordinator
//! rather than duplicating the generic terminal (#264) owner loop: agent
//! terminals are attached, streamed and reaped through the same
//! [`TerminalRef`]-fenced vocabulary.
//!
//! A client never supplies a path, name, argv, environment value, or secret;
//! failure, ambiguity, and stale completions surface only safe feedback and
//! never authorize a replacement spawn or a terminal guess.

#![allow(
    clippy::missing_errors_doc,
    clippy::needless_pass_by_value,
    clippy::too_many_arguments
)] // Injected runtime ports make these boundary signatures part of the contract.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use usagi_core::{
    domain::session_lifecycle::AgentPhase,
    domain::{
        agent::{
            AgentCapability, AgentIntegrationDiagnosis, AgentIntegrationRevision, AgentInventory,
            AgentProfileId, AgentResumableInventoryItem, AgentResumeRelation, AgentResumeTarget,
            AgentRuntimeInventoryItem, AgentRuntimeInventoryState, AgentStatus,
            AgentWorkspaceObservation, CallerRef, DaemonRestartAgent, DaemonRestartAgentPlan,
            DispatchBinding, DispatchRun, InboxKind, InboxMessage, LaunchMode, LaunchRequest,
            LaunchScope, ModelSelector, OutdatedAgentRuntime, ProviderCaptureProvenance,
            ProviderKind, ProviderResumePhase, ProviderResumeReason, ProviderResumeRef,
            ProviderResumeStatus, ProviderSessionId, ResumeEvidence, RunStatus, WorkerRef,
            dominant_agent_status,
        },
        id::{
            AgentContinuationRef, AgentId, AgentRuntimeId, AgentRuntimeRef, CompletionFence,
            ConnectionId, DaemonGeneration, OperationId, SessionId, TerminalId, TerminalRef,
            WorkspaceId, WorktreeId,
        },
        terminal_launch::{ScreenCheckpointRef, TerminalLaunchScope},
        user_decision::UserDecisionOwner,
    },
    infrastructure::ipc::{
        AgentLaunchIntent, DispatchAgentIntent, DispatchIntent, ErrorCode, HistorySnapshotReply,
        ProtocolError, TerminalRequest, agent_operation_digest,
    },
    infrastructure::runtime_model::{
        ExecutableLocator, PathExecutableLocator, WorkspaceAgentConfig, supported_agent_runtimes,
    },
    infrastructure::store::dispatch::{
        AgentAdmissionReservation, CredentialProvenance as DispatchCredentialProvenance,
        DispatchStore,
    },
    usecase::agent_phase::agent_phase_aggregation_rank,
    usecase::vt_screen::ScreenCheckpoint,
};

use crate::usecase::{
    terminal_retention_ipc::SharedTerminalRetention,
    terminal_visibility_ipc::SharedTerminalVisibility,
};
use usagi_core::domain::terminal_visibility::VisibilityOutcome;

use super::{
    orchestration::{AdapterRegistry, OrchestrationError, RuntimeAuthorization},
    runtime::{OutputJournal, ProviderResumeWrite, PtySpawner, RuntimeCoordinator, RuntimeError},
    screen_checkpoint::{HistoryCheckpointReader, ScreenCheckpointError},
    terminal::{Geometry, InputRequest, PtyWriter, RegistryError},
    terminal_owner::{
        TerminalOwner as TerminalOwnerPort, TerminalRequestContext, TerminalResponse,
    },
};

/// A daemon-resolved, fully fenced checkout for an available scope (a managed
/// session or the workspace root).
///
/// It is produced only by the injected [`SessionScopeResolver`]; this crate
/// never re-derives it from a client supplied name or path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAgentScope {
    pub worktree_id: WorktreeId,
    pub working_directory: PathBuf,
}

/// Typed, safe scope-resolution failure.  Raw lifecycle detail never crosses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeResolveError {
    /// The stable (workspace, session) identity is not the current available
    /// managed session (creating/deleting/failed/stale/mismatch).
    Unavailable,
    /// Durable lifecycle state could not be read.
    Storage,
}

/// Input port that converts a product-neutral launch scope into a fully fenced
/// available checkout. A
/// `Some` session resolves that managed session's worktree; a `None` session
/// resolves the trusted workspace root. Name/path/argv re-resolution is
/// intentionally impossible at this boundary.
pub trait SessionScopeResolver {
    fn resolve_available_scope(
        &self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
    ) -> Result<ResolvedAgentScope, ScopeResolveError>;

    /// Sessions marked `keep_alive` across adopted workspaces. `None` indicates
    /// the keep-alive state could not be inspected and capacity eviction must
    /// fail closed rather than risking sleeping a protected session.
    fn kept_alive_sessions(&self) -> Option<BTreeSet<SessionId>> {
        Some(BTreeSet::new())
    }
}

/// The safe admission returned for a launched or replayed Agent operation.
///
/// `terminal` is the only reference a TUI pending pane may attach to, and it is
/// fully fenced to the operation's workspace/session/worktree, daemon
/// generation, and terminal incarnation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAdmission {
    pub operation_id: String,
    pub revision: u64,
    /// Exact daemon-owned runtime admitted for this operation. Presentation
    /// layers expose its terminal, while peer collaboration uses the
    /// full fence to bind the root task without inventing provenance.
    pub runtime: AgentRuntimeRef,
    pub terminal: TerminalRef,
    /// Stable public lineage shared by the source and replacement. It is absent
    /// only when replaying a legacy durable record which predates exact resume.
    pub continuation: Option<AgentContinuationRef>,
    /// Explicit relation for a resume replacement; ordinary launches omit it.
    pub resume_relation: Option<AgentResumeRelation>,
    /// Present only after the daemon has observed and durably committed a
    /// successful process exit.  A replay therefore distinguishes an accepted
    /// running operation from its single final success without guessing a
    /// replacement terminal.
    pub completed: bool,
    /// Digest of the canonical semantic intent this operation was admitted for
    /// (#522).  A client correlates a final — direct or replayed — to its own
    /// pending operation only when this digest matches the one it computed for
    /// its request, so a reused identity can never promote another intent's
    /// terminal.  It is absent only for a legacy durable record admitted before
    /// the semantic key was persisted; such a record replays without a digest and
    /// the client refuses the final rather than guessing.
    pub semantic_digest: Option<String>,
}

/// Safe per-session runtime projection captured once for a workspace request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSessionObservation {
    pub phase: AgentPhase,
    pub resumable: bool,
    pub resume_reason: ProviderResumeReason,
    pub status: Option<AgentStatus>,
}

impl Default for AgentSessionObservation {
    fn default() -> Self {
        Self {
            phase: AgentPhase::Absent,
            resumable: false,
            resume_reason: ProviderResumeReason::ProviderMetadataUnavailable,
            status: None,
        }
    }
}

/// Outcome of an authenticated worker report.
///
/// `accepted` distinguishes the first fenced delivery from an idempotent retry.
/// `committed` is always read back from the authoritative inbox, so projection
/// retries cannot introduce a different artifact from a duplicate request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportDelivery {
    pub delivered_to: CallerRef,
    pub worker: WorkerRef,
    pub accepted: bool,
    pub committed: Option<InboxMessage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMode {
    Queue,
    Live,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptDelivery {
    pub delivered_to: &'static str,
    pub queued: bool,
}

/// Trusted launch request context assembled by the daemon boundary. The
/// client-reported surface is evidence, not the source of caller authority.
#[derive(Debug, Clone)]
pub struct AgentLaunchContext {
    pub source: usagi_core::domain::agent::AgentLaunchSource,
    pub entrypoint: usagi_core::domain::agent::AgentLaunchEntry,
    pub caller: Option<CallerRef>,
    pub caller_operation_id: Option<OperationId>,
    pub client: Option<usagi_core::domain::agent::AgentLaunchClient>,
}

impl AgentLaunchContext {
    #[must_use]
    pub fn new(
        source: usagi_core::domain::agent::AgentLaunchSource,
        entrypoint: usagi_core::domain::agent::AgentLaunchEntry,
    ) -> Self {
        Self {
            source,
            entrypoint,
            caller: None,
            caller_operation_id: None,
            client: None,
        }
    }

    fn origin(self, operation: OperationId) -> usagi_core::domain::agent::AgentLaunchOrigin {
        usagi_core::domain::agent::AgentLaunchOrigin {
            source: self.source,
            entrypoint: self.entrypoint,
            caller: self.caller,
            caller_operation_id: self.caller_operation_id,
            client: self.client,
            operation_id: operation,
            at: Utc::now(),
        }
    }
}

/// One process-local Agent operation, replayed identically on resend/reconnect.
/// Only the semantic digest is kept here: the durable runtime/dispatch stores
/// own the canonical intent under their independent byte/count retention.
#[derive(Debug, Clone)]
struct AgentOperation {
    semantic_digest: Option<String>,
    outcome: Result<AgentAdmission, ProtocolError>,
    recorded_at: DateTime<Utc>,
}

impl AgentOperation {
    fn new(
        semantic_key: Option<&str>,
        outcome: Result<AgentAdmission, ProtocolError>,
        recorded_at: DateTime<Utc>,
    ) -> Self {
        Self {
            semantic_digest: semantic_key.map(agent_operation_digest),
            outcome,
            recorded_at,
        }
    }

    fn conflicts_with(&self, semantic_key: &str) -> bool {
        self.semantic_digest
            .as_ref()
            .is_some_and(|digest| digest != &agent_operation_digest(semantic_key))
    }

    fn matches(&self, semantic_key: &str) -> bool {
        self.semantic_digest.as_deref() == Some(agent_operation_digest(semantic_key).as_str())
    }

    fn retained_bytes(&self, operation_id: &str) -> usize {
        let semantic = self.semantic_digest.as_ref().map_or(0, String::capacity);
        let outcome = match &self.outcome {
            Ok(admission) => {
                std::mem::size_of::<AgentAdmission>()
                    + admission.operation_id.capacity()
                    + admission
                        .semantic_digest
                        .as_ref()
                        .map_or(0, String::capacity)
            }
            Err(error) => {
                std::mem::size_of::<ProtocolError>()
                    + error.message.capacity()
                    + error.error_id.capacity()
                    + error
                        .details
                        .as_ref()
                        .map_or(0, |details| details.to_string().len())
            }
        };
        std::mem::size_of::<Self>() + operation_id.len() + semantic + outcome
    }
}

#[derive(Debug, Clone, Copy)]
struct AgentOperationBounds {
    operations: usize,
    bytes: usize,
    age_seconds: i64,
}

impl Default for AgentOperationBounds {
    fn default() -> Self {
        Self {
            operations: 2_048,
            bytes: 2 * 1024 * 1024,
            age_seconds: 24 * 60 * 60,
        }
    }
}

#[derive(Debug, Clone)]
struct McpCaller {
    runtime: AgentRuntimeRef,
    operation: OperationId,
    child: Option<McpChildLease>,
}

/// Exact process and connection currently holding one daemon-minted MCP
/// credential. The process identity survives a transport disconnect so the
/// same child can reconnect; only the connection association is released.
#[derive(Debug, Clone, PartialEq, Eq)]
struct McpChildLease {
    pid: u32,
    process_start_identity: String,
    connection: Option<ConnectionId>,
}

/// Dispatch authority derived from one live daemon-minted MCP credential.
/// Workspace, run, and caller identity are resolved together so a connection
/// bound to another workspace cannot combine independently valid facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedDispatchCaller {
    pub workspace_id: WorkspaceId,
    pub run_id: OperationId,
    /// Safe conversation identity resolved from the authenticated runtime.
    pub continuation: Option<AgentContinuationRef>,
    pub caller: CallerRef,
    pub runtime: AgentRuntimeRef,
    /// Exact terminal scope owned by the authenticated Agent runtime.
    ///
    /// Read-only tools use this daemon-derived fence instead of accepting a
    /// workspace, session, or worktree selector from the MCP caller.
    pub terminal_scope: TerminalLaunchScope,
}

/// Accepts both provider-inherited and provider-isolated MCP process groups.
///
/// Codex starts each managed child as its own process-group leader. The direct
/// parent fence and the one-shot caller slot still distinguish that child from
/// an unrelated process; requiring only the provider's process group would
/// reject the production MCP child before it can receive its credential.
fn mcp_child_process_group_matches(
    provider_process_group: u32,
    child_pid: u32,
    child_process_group: u32,
) -> bool {
    child_process_group == provider_process_group || child_process_group == child_pid
}

/// Verifies that an MCP child belongs to a live Agent runtime either directly
/// or through wrapper processes (such as `codex.js`, `bwrap`, or shell shims)
/// without allowing unrelated process groups to hijack the claim.
///
/// `ancestors` is ordered nearest-first (`[(ppid(child), pgid(child)), ...]`).
/// Every hop from the live Agent down to `child_pid` must either inherit the
/// Agent's process group, inherit an intermediate ancestor's process group, or
/// lead its own process group.
fn mcp_child_matches_process_lineage(
    provider_pid: u32,
    provider_process_group: u32,
    child_pid: u32,
    ancestors: &[(u32, u32)],
) -> bool {
    let Some(anchor) = ancestors
        .iter()
        .position(|&(ancestor_pid, _)| ancestor_pid == provider_pid)
    else {
        return false;
    };
    let mut allowed_groups = vec![provider_process_group];
    for hop in (0..=anchor).rev() {
        let hop_pid = if hop == 0 {
            child_pid
        } else {
            ancestors[hop - 1].0
        };
        let hop_group = ancestors[hop].1;
        if hop_group != hop_pid && !allowed_groups.contains(&hop_group) {
            return false;
        }
        if hop_group == hop_pid {
            allowed_groups.push(hop_pid);
        }
    }
    true
}

/// The routing decision for a terminal request that addresses a `TerminalRef`.
pub enum TerminalOutcome<T = TerminalResponse> {
    /// The Agent owner recognizes the terminal and produced this result.
    Handled(Result<T, ProtocolError>),
    /// The terminal is not an Agent terminal; the caller must try the generic
    /// terminal owner instead.
    NotOwned,
}

/// Terminal-stream surface for Agent terminals, kept behind a trait so a shared
/// owner can compose it with the generic terminal owner without duplicating the
/// ownership loop.
pub trait AgentTerminalActor {
    /// Handles one typed terminal request addressed to an Agent terminal.
    fn handle(
        &mut self,
        context: TerminalRequestContext,
        request: TerminalRequest,
    ) -> TerminalOutcome;
    /// Lists the Agent runtimes this actor holds in the exact requested scope.
    /// `SharedTerminalOwner` merges this with the generic terminal owner so a
    /// client's `Inventory` request sees Agent and generic terminals together.
    fn terminal_inventory(
        &self,
        scope: &usagi_core::domain::terminal_launch::TerminalLaunchScope,
    ) -> Vec<usagi_core::domain::terminal_launch::TerminalInventoryEntry>;
    /// Lists the Agent runtime tombstones this actor holds in the exact
    /// requested scope (#525). `SharedTerminalOwner` merges this with the
    /// generic owner and stamps each entry's authoritative visibility.
    fn completed_inventory(
        &self,
        scope: &usagi_core::domain::terminal_launch::TerminalLaunchScope,
    ) -> Vec<usagi_core::domain::terminal_visibility::CompletedTerminalEntry>;
    /// Durable screen checkpoint reference committed on `terminal`, if owned.
    fn screen_checkpoint_for(&self, _terminal: &TerminalRef) -> Option<ScreenCheckpointRef> {
        None
    }
    fn disconnect(&mut self, connection: ConnectionId);
}

/// The daemon's single Agent owner.  It holds the durable runtime coordinator,
/// adapter registry, runtime store, output journal, and PTY
/// spawner/writer, plus the producer-issued operation ledger for idempotency.
trait RuntimeStorePort: super::runtime::RuntimeStore + Send {
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
}

impl<T: super::runtime::RuntimeStore + Send + 'static> RuntimeStorePort for T {
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

trait OutputJournalPort: OutputJournal + Send {}
impl<T: OutputJournal + Send> OutputJournalPort for T {}

trait AgentPtyPort: PtySpawner + PtyWriter + Send {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any;
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
}

impl<T: PtySpawner + PtyWriter + Send + 'static> AgentPtyPort for T {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

pub struct AgentRuntime {
    coordinator: RuntimeCoordinator,
    registry: AdapterRegistry,
    store: Box<dyn RuntimeStorePort>,
    journal: Box<dyn OutputJournalPort>,
    pty: Box<dyn AgentPtyPort>,
    default_profile: AgentProfileId,
    geometry: Geometry,
    dispatch: DispatchStore,
    locator: Box<dyn ExecutableLocator>,
    operations: BTreeMap<String, AgentOperation>,
    operation_bounds: AgentOperationBounds,
    mcp_callers: BTreeMap<String, McpCaller>,
    /// Last phase each live runtime reported through its own lifecycle hook.
    /// Like the caller credentials, it is in-memory only: a phase report refines
    /// a live runtime's projection and must fail closed across daemon restart.
    reported_phases: BTreeMap<AgentRuntimeId, AgentPhase>,
    submitted_turns: BTreeMap<AgentRuntimeId, usagi_core::domain::session_lifecycle::HookTurn>,
    /// When this daemon last observed activity on a runtime: a phase report, a
    /// client attach, terminal input, or a delivered prompt. It is the idle
    /// clock of the automatic sleep and, like the phases, in-memory only. A
    /// runtime the idle pass meets without an entry starts counting at that
    /// pass, so an unknown history is never read as a long idle time.
    last_activity_ms: BTreeMap<AgentRuntimeId, u64>,
    /// Tracks which unread child report runs have already triggered a live PTY
    /// wake for a specific caller run, avoiding duplicate wake spam while still
    /// delivering once after exact resume or after the retry grace period.
    inbox_wake_notified: BTreeMap<OperationId, (OperationId, std::time::Instant)>,
    /// Tracks delegated runs that already received one live PTY reminder after
    /// ending a turn (`AgentPhase::Ended`) without calling `agent_complete` /
    /// `agent_fail`, so a second unreported turn-end escalates to `NoReport`.
    unreported_end_reminded: BTreeSet<OperationId>,
}

/// A daemon-restart stop that failed, including the exact subset already
/// interrupted before the failure became observable.
#[derive(Debug)]
pub struct DaemonRestartInterruptionError {
    /// The failure returned to the requesting client.
    pub error: ProtocolError,
    /// Sources whose processes were already stopped and must be resumed.
    pub interrupted: DaemonRestartAgentPlan,
}

/// Durable restart policy. `continue_work` becomes the resumed provider's
/// initial prompt, so retries cannot send it twice or race PTY readiness.
#[derive(Debug, Clone, Copy)]
pub struct DaemonRestartResumeOptions {
    pub integration_revision: Option<u32>,
    pub continue_work: bool,
}

#[derive(Clone, Copy)]
enum ResumePrompt<'a> {
    Interactive(&'a str),
    Headless(&'a str),
}

impl DaemonRestartInterruptionError {
    fn before_effect(error: ProtocolError) -> Self {
        Self {
            error,
            interrupted: DaemonRestartAgentPlan { agents: Vec::new() },
        }
    }
}

impl AgentRuntime {
    fn forget_closed_runtimes(
        &mut self,
        closed: &[AgentRuntimeRef],
        owned_operations: Vec<(AgentRuntimeId, String)>,
    ) {
        let runtime_ids = closed
            .iter()
            .map(|runtime| runtime.agent_runtime_id)
            .collect::<BTreeSet<_>>();
        let operation_ids = owned_operations
            .into_iter()
            .filter(|(runtime, _)| runtime_ids.contains(runtime))
            .map(|(_, operation)| operation)
            .collect::<BTreeSet<_>>();
        self.operations
            .retain(|operation, _| !operation_ids.contains(operation));
        for caller in self.mcp_callers.values() {
            if runtime_ids.contains(&caller.runtime.agent_runtime_id) {
                self.unreported_end_reminded.remove(&caller.operation);
            }
        }
        self.mcp_callers
            .retain(|_, caller| !runtime_ids.contains(&caller.runtime.agent_runtime_id));
        self.reported_phases
            .retain(|runtime, _| !runtime_ids.contains(runtime));
        self.submitted_turns
            .retain(|runtime, _| !runtime_ids.contains(runtime));
        self.last_activity_ms
            .retain(|runtime, _| !runtime_ids.contains(runtime));
    }

    #[must_use]
    pub fn new(
        generation: DaemonGeneration,
        registry: AdapterRegistry,
        store: impl super::runtime::RuntimeStore + Send + 'static,
        journal: impl OutputJournal + Send + 'static,
        pty: impl PtySpawner + PtyWriter + Send + 'static,
        default_profile: AgentProfileId,
        geometry: Geometry,
    ) -> Self {
        Self::with_dispatch(
            generation,
            registry,
            store,
            journal,
            pty,
            default_profile,
            geometry,
            DispatchStore::new(
                std::env::temp_dir().join(format!("usagi-dispatch-{}", AgentRuntimeId::new())),
            ),
        )
    }

    #[must_use]
    pub fn with_dispatch(
        generation: DaemonGeneration,
        registry: AdapterRegistry,
        store: impl super::runtime::RuntimeStore + Send + 'static,
        journal: impl OutputJournal + Send + 'static,
        pty: impl PtySpawner + PtyWriter + Send + 'static,
        default_profile: AgentProfileId,
        geometry: Geometry,
        dispatch: DispatchStore,
    ) -> Self {
        Self::with_dispatch_and_locator(
            generation,
            registry,
            store,
            journal,
            pty,
            default_profile,
            geometry,
            dispatch,
            PathExecutableLocator,
        )
    }
}

/// How many Agent runtimes one daemon admits at a time.
///
/// It is also the Agent capacity pool's global limit: the pool is shared by every
/// retained generation and never implicitly summed with the generic terminal pool
/// ([`crate::usecase::resources::allocator::CapacityPolicy`]).
pub const AGENT_RUNTIME_LIMIT: usize = 16;

/// Safe answer when the provider executable cannot be found or started.
pub const AGENT_CLI_NOT_INSTALLED: &str = "agent CLI is not installed; install it, then retry";
/// Safe answer when the provider's status command reports it is not ready,
/// normally because it is signed out.
pub const AGENT_CLI_SIGNED_OUT: &str =
    "agent CLI is not signed in; sign in with the CLI, then retry";
/// Safe answer when the status command did not finish or its output was unusable.
pub const AGENT_CLI_NOT_RESPONDING: &str =
    "agent CLI did not answer its status check; check that the CLI runs, then retry";

/// Immutable facts proved before an Agent readiness command runs outside the
/// owner lock. Admission compares them with current owner state after the probe;
/// the ticket is evidence of a completed check, never authority by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReadinessPreflight {
    profile: AgentProfileId,
    profile_revision: u32,
    capabilities: BTreeSet<AgentCapability>,
    generation: DaemonGeneration,
}

impl AgentReadinessPreflight {
    /// Provider token consumed by the shared readiness-command vocabulary.
    #[must_use]
    pub fn product(&self) -> &str {
        self.profile.as_str()
    }
}

impl AgentRuntime {
    /// Captures readiness facts for a dispatch-selected worker. The dispatch
    /// method still re-resolves the worker, configuration, executable, scope,
    /// and durable operation after the owner-external probe.
    pub fn prepare_dispatch_readiness(
        &self,
        operation_id: &str,
        intent: &DispatchIntent,
    ) -> Result<Option<AgentReadinessPreflight>, ProtocolError> {
        if self.operations.contains_key(operation_id) {
            return Ok(None);
        }
        OperationId::parse(operation_id).map_err(|_| dispatch_operation_id())?;
        let profile = match &intent.agent {
            DispatchAgentIntent::New { runtime, .. } => runtime.clone(),
            DispatchAgentIntent::Existing { agent_id } => {
                self.dispatch
                    .agent_in_workspace(intent.workspace, *agent_id)
                    .map_err(map_dispatch_storage_error)?
                    .ok_or_else(dispatch_agent_not_found)?
                    .runtime
            }
        };
        self.readiness_ticket(profile).map(Some)
    }

    /// Dispatch counterpart of [`Self::launch_after_readiness`].
    pub fn dispatch_after_readiness(
        &mut self,
        operation_id: &str,
        intent: &DispatchIntent,
        session: SessionId,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
    ) -> Result<AgentAdmission, ProtocolError> {
        let current = self.prepare_dispatch_readiness(operation_id, intent)?;
        self.validate_readiness(preflight, current.as_ref())?;
        self.dispatch(operation_id, intent, session, scope)
    }

    /// Dispatches with the exact read-only worker plan already fenced by a
    /// dispatch admission. The worker is persisted atomically with Agent
    /// admission, after readiness and idempotency checks have passed.
    pub fn dispatch_planned_after_readiness(
        &mut self,
        operation_id: &str,
        intent: &DispatchIntent,
        session: SessionId,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
        planned_worker: &usagi_core::domain::agent::Agent,
    ) -> Result<AgentAdmission, ProtocolError> {
        let current = self.prepare_dispatch_readiness(operation_id, intent)?;
        self.validate_readiness(preflight, current.as_ref())?;
        self.dispatch_with_planned_worker(
            operation_id,
            intent,
            session,
            scope,
            Some(planned_worker),
        )
    }

    /// The composition root supplies the actual tool entry point; it is never
    /// accepted from a worker selector or prompt.
    #[allow(clippy::too_many_arguments)] // Preserve readiness and planned worker fences while carrying the trusted audit entry.
    pub fn dispatch_from_after_readiness(
        &mut self,
        operation_id: &str,
        intent: &DispatchIntent,
        session: SessionId,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
        planned_worker: Option<&usagi_core::domain::agent::Agent>,
        context: AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        let current = self.prepare_dispatch_readiness(operation_id, intent)?;
        self.validate_readiness(preflight, current.as_ref())?;
        self.dispatch_with_planned_worker_from(
            operation_id,
            intent,
            session,
            scope,
            planned_worker,
            context,
        )
    }

    fn readiness_ticket(
        &self,
        profile_id: AgentProfileId,
    ) -> Result<AgentReadinessPreflight, ProtocolError> {
        let profile = self
            .registry
            .profile(&profile_id)
            .map_err(|_| ProtocolError::new(ErrorCode::InvalidArgument, "unknown agent profile"))?;
        Ok(AgentReadinessPreflight {
            profile: profile.id,
            profile_revision: profile.revision,
            capabilities: profile.capabilities,
            generation: self.active_generation()?,
        })
    }

    fn validate_readiness(
        &self,
        supplied: Option<&AgentReadinessPreflight>,
        current: Option<&AgentReadinessPreflight>,
    ) -> Result<(), ProtocolError> {
        // A concurrent identical admission turns the second caller into a
        // replay; it is safe without consuming its now-redundant ticket.
        if current.is_none() {
            return Ok(());
        }
        if supplied != current {
            return Err(ProtocolError::new(
                ErrorCode::RevisionConflict,
                "agent readiness preflight became stale",
            ));
        }
        let current = current.expect("checked above");
        if !self
            .locator
            .is_available(runtime_executable(current.profile.as_str()))
        {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                AGENT_CLI_NOT_INSTALLED,
            ));
        }
        Ok(())
    }

    /// Constructs an Agent runtime with an injected current executable locator.
    ///
    /// # Panics
    ///
    /// Panics only if a newly allocated generation coordinator rejects its
    /// first production generation, which indicates an internal invariant bug.
    #[must_use]
    pub fn with_dispatch_and_locator(
        generation: DaemonGeneration,
        registry: AdapterRegistry,
        store: impl super::runtime::RuntimeStore + Send + 'static,
        journal: impl OutputJournal + Send + 'static,
        pty: impl PtySpawner + PtyWriter + Send + 'static,
        default_profile: AgentProfileId,
        geometry: Geometry,
        dispatch: DispatchStore,
        locator: impl ExecutableLocator + 'static,
    ) -> Self {
        let mut coordinator = RuntimeCoordinator::new(AGENT_RUNTIME_LIMIT, 64 * 1024, 64);
        coordinator
            .activate_generation(generation)
            .expect("a fresh Agent coordinator accepts its production generation");
        Self {
            coordinator,
            registry,
            store: Box::new(store),
            journal: Box::new(journal),
            pty: Box::new(pty),
            default_profile,
            geometry,
            dispatch,
            locator: Box::new(locator),
            operations: BTreeMap::new(),
            operation_bounds: AgentOperationBounds::default(),
            mcp_callers: BTreeMap::new(),
            reported_phases: BTreeMap::new(),
            submitted_turns: BTreeMap::new(),
            last_activity_ms: BTreeMap::new(),
            inbox_wake_notified: BTreeMap::new(),
            unreported_end_reminded: BTreeSet::new(),
        }
    }

    /// Constructs the runtime only after a reconciled durable snapshot has
    /// been validated and loaded. No admission path is available on failure.
    pub fn hydrate_with_dispatch_and_locator(
        generation: DaemonGeneration,
        registry: AdapterRegistry,
        store: impl super::runtime::RuntimeStore + Send + 'static,
        journal: impl OutputJournal + Send + 'static,
        pty: impl PtySpawner + PtyWriter + Send + 'static,
        default_profile: AgentProfileId,
        geometry: Geometry,
        dispatch: DispatchStore,
        locator: impl ExecutableLocator + 'static,
        snapshot: super::runtime::RuntimeStoreSnapshot,
    ) -> Result<Self, super::runtime::RuntimeSnapshotError> {
        Self::hydrate_with_retention(
            generation,
            registry,
            store,
            journal,
            pty,
            default_profile,
            geometry,
            dispatch,
            locator,
            snapshot,
            SharedTerminalRetention::new(),
        )
    }

    /// Hydrates the owner bound to the daemon-wide retention authority, so
    /// Agent runtimes and generic terminals share one aggregate budget (#526).
    pub fn hydrate_with_retention(
        generation: DaemonGeneration,
        registry: AdapterRegistry,
        mut store: impl super::runtime::RuntimeStore + Send + 'static,
        journal: impl OutputJournal + Send + 'static,
        pty: impl PtySpawner + PtyWriter + Send + 'static,
        default_profile: AgentProfileId,
        geometry: Geometry,
        dispatch: DispatchStore,
        locator: impl ExecutableLocator + 'static,
        snapshot: super::runtime::RuntimeStoreSnapshot,
        retention: SharedTerminalRetention,
    ) -> Result<Self, super::runtime::RuntimeSnapshotError> {
        let mut coordinator = RuntimeCoordinator::hydrate_with_retention(
            snapshot,
            AGENT_RUNTIME_LIMIT,
            64 * 1024,
            64,
            retention,
        )?;
        coordinator.activate_generation(generation)?;
        store
            .save(coordinator.snapshot())
            .map_err(|_| super::runtime::RuntimeSnapshotError::OwnershipPersist)?;
        dispatch
            .reconcile_incomplete_admissions()
            .map_err(|_| super::runtime::RuntimeSnapshotError::DispatchReconcile)?;
        let recorded_at = Utc::now();
        let operations = coordinator
            .records()
            .map(|record| {
                let operation_id = record.operation.operation_id.to_string();
                let outcome = durable_operation_outcome(record);
                (
                    operation_id,
                    AgentOperation::new(record.semantic_key.as_deref(), outcome, recorded_at),
                )
            })
            .collect();
        Ok(Self {
            coordinator,
            registry,
            store: Box::new(store),
            journal: Box::new(journal),
            pty: Box::new(pty),
            default_profile,
            geometry,
            dispatch,
            locator: Box::new(locator),
            operations,
            operation_bounds: AgentOperationBounds::default(),
            // Credentials and reported phases intentionally fail closed across
            // daemon restart.
            mcp_callers: BTreeMap::new(),
            reported_phases: BTreeMap::new(),
            submitted_turns: BTreeMap::new(),
            last_activity_ms: BTreeMap::new(),
            inbox_wake_notified: BTreeMap::new(),
            unreported_end_reminded: BTreeSet::new(),
        })
    }

    fn remember_operation(
        &mut self,
        operation_id: &str,
        semantic_key: Option<&str>,
        outcome: Result<AgentAdmission, ProtocolError>,
    ) {
        let now = Utc::now();
        self.operations.insert(
            operation_id.to_owned(),
            AgentOperation::new(semantic_key, outcome, now),
        );
        self.prune_operations(now);
    }

    fn prune_operations(&mut self, now: DateTime<Utc>) {
        let protected = self
            .coordinator
            .records()
            .map(|record| record.operation.operation_id.to_string())
            .collect::<BTreeSet<_>>();
        let max_age_seconds = self.operation_bounds.age_seconds;
        self.operations.retain(|operation_id, operation| {
            protected.contains(operation_id)
                || now
                    .signed_duration_since(operation.recorded_at)
                    .num_seconds()
                    <= max_age_seconds
        });

        let mut retained_bytes = self
            .operations
            .iter()
            .map(|(operation_id, operation)| operation.retained_bytes(operation_id))
            .sum::<usize>();
        while self.operations.len() > self.operation_bounds.operations
            || retained_bytes > self.operation_bounds.bytes
        {
            let Some((oldest, bytes)) = self
                .operations
                .iter()
                .filter(|(operation_id, _)| !protected.contains(*operation_id))
                .min_by(|(left_id, left), (right_id, right)| {
                    left.recorded_at
                        .cmp(&right.recorded_at)
                        .then_with(|| left_id.cmp(right_id))
                })
                .map(|(operation_id, operation)| {
                    (operation_id.clone(), operation.retained_bytes(operation_id))
                })
            else {
                break;
            };
            self.operations.remove(&oldest);
            retained_bytes = retained_bytes.saturating_sub(bytes);
        }
    }

    #[must_use]
    pub fn dispatch_store(&self) -> &DispatchStore {
        &self.dispatch
    }

    /// Runtime reservations whose matching dispatch admission has already
    /// failed. They cannot be live tabs, but older failure paths may have left
    /// their pre-spawn durable record behind.
    pub fn failed_reservation_ids(&self) -> Result<Vec<AgentRuntimeId>, ProtocolError> {
        let failed = self.failed_dispatch_ids()?;
        Ok(self
            .coordinator
            .records()
            .filter(|record| Self::is_failed_reservation(record, &failed))
            .map(|record| record.runtime.agent_runtime_id)
            .collect())
    }

    fn failed_dispatch_ids(&self) -> Result<BTreeSet<OperationId>, ProtocolError> {
        Ok(self
            .dispatch
            .runs()
            .map_err(map_dispatch_storage_error)?
            .into_iter()
            .filter(|run| run.status == RunStatus::Failed)
            .map(|run| run.run_id)
            .collect())
    }

    fn is_failed_reservation(
        record: &super::runtime::DurableRuntimeRecord,
        failed: &BTreeSet<OperationId>,
    ) -> bool {
        matches!(
            record.state,
            super::runtime::RuntimeState::Reserved
                | super::runtime::RuntimeState::ReconcileRequired(
                    super::runtime::ReconcileState::IdentityUnknown
                )
        ) && record.process.is_none()
            && failed.contains(&record.operation.operation_id)
    }

    /// Explicitly repairs every failed pre-spawn reservation selected by
    /// [`Self::failed_reservation_ids`].
    pub fn clean_failed_reservations(&mut self) -> Result<usize, ProtocolError> {
        let ids = self.failed_reservation_ids()?;
        let runtimes = self
            .coordinator
            .records()
            .filter(|record| ids.contains(&record.runtime.agent_runtime_id))
            .map(|record| record.runtime.clone())
            .collect::<Vec<_>>();
        let mut cleaned = 0;
        for runtime in runtimes {
            cleaned += usize::from(
                self.coordinator
                    .clean_failed_launch(&runtime, &mut *self.store)
                    .map_err(map_runtime_error)?,
            );
        }
        Ok(cleaned)
    }

    fn active_generation(&self) -> Result<DaemonGeneration, ProtocolError> {
        self.coordinator.active_generation().ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "agent generation ownership is unavailable",
            )
        })
    }

    /// Resolves an opaque MCP credential only while its exact runtime is live.
    #[must_use]
    pub fn mcp_caller(&self, credential: &str) -> Option<OperationId> {
        let caller = self.mcp_callers.get(credential)?;
        self.coordinator
            .record_for(&caller.runtime)
            .ok()
            .filter(|record| record.state == super::runtime::RuntimeState::Running)
            .map(|_| caller.operation)
    }

    /// Resolves the canonical workspace ID of a live MCP caller's owning Agent runtime.
    #[must_use]
    pub fn mcp_caller_workspace(&self, credential: &str) -> Option<WorkspaceId> {
        let caller = self.mcp_callers.get(credential)?;
        self.coordinator
            .record_for(&caller.runtime)
            .ok()
            .filter(|record| record.state == super::runtime::RuntimeState::Running)
            .map(|_| caller.runtime.terminal.workspace_id)
    }

    /// Claims the one MCP child slot whose OS parent is the live Agent process
    /// and whose process group is inherited or self-led. The bearer crosses
    /// only this authenticated IPC response and is thereafter fenced to the
    /// claiming process-start identity and its renewable connection lease.
    pub fn claim_mcp_child(
        &mut self,
        child_pid: u32,
        process_start_identity: &str,
        parent_pid: u32,
        process_group: u32,
        connection: ConnectionId,
        existing_process_is_live: &dyn Fn(u32, &str) -> bool,
    ) -> Result<String, ProtocolError> {
        self.claim_mcp_child_with_ancestors(
            child_pid,
            process_start_identity,
            &[(parent_pid, process_group)],
            connection,
            existing_process_is_live,
        )
    }

    /// Claims the one MCP child slot whose verified OS ancestor chain descends
    /// from the live Agent process (directly or through wrapper launchers such
    /// as `codex.js` / `bwrap` / shell shims) with an unbroken process-group
    /// lineage.
    pub fn claim_mcp_child_with_ancestors(
        &mut self,
        child_pid: u32,
        process_start_identity: &str,
        peer_ancestors: &[(u32, u32)],
        connection: ConnectionId,
        existing_process_is_live: &dyn Fn(u32, &str) -> bool,
    ) -> Result<String, ProtocolError> {
        let mut matches = self.mcp_callers.iter_mut().filter(|(_, caller)| {
            caller.child.as_ref().is_none_or(|child| {
                (child.pid == child_pid && child.process_start_identity == process_start_identity)
                    || !existing_process_is_live(child.pid, &child.process_start_identity)
            }) && self
                .coordinator
                .record_for(&caller.runtime)
                .is_ok_and(|record| {
                    record.state == super::runtime::RuntimeState::Running
                        && record.process.as_ref().is_some_and(|process| {
                            mcp_child_matches_process_lineage(
                                process.pid,
                                process.process_group,
                                child_pid,
                                peer_ancestors,
                            )
                        })
                })
        });
        let Some((credential, caller)) = matches.next() else {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "MCP child process does not belong to a live Agent runtime",
            ));
        };
        if matches.next().is_some() {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "MCP child process ownership is ambiguous",
            ));
        }
        caller.child = Some(McpChildLease {
            pid: child_pid,
            process_start_identity: process_start_identity.to_owned(),
            connection: Some(connection),
        });
        Ok(credential.clone())
    }

    #[must_use]
    pub fn authenticate_mcp_child_connection(
        &mut self,
        credential: &str,
        child_pid: u32,
        process_start_identity: &str,
        connection: ConnectionId,
    ) -> bool {
        if self.mcp_caller(credential).is_none() {
            return false;
        }
        let Some(child) = self
            .mcp_callers
            .get_mut(credential)
            .and_then(|caller| caller.child.as_mut())
        else {
            return false;
        };
        if child.pid != child_pid || child.process_start_identity != process_start_identity {
            return false;
        }
        child.connection = Some(connection);
        true
    }

    /// Releases stale transport leases against the daemon's bounded live
    /// connection census while retaining each exact process claim.
    pub fn retain_live_mcp_connections(&mut self, live: &BTreeSet<ConnectionId>) {
        for caller in self.mcp_callers.values_mut() {
            if let Some(child) = caller.child.as_mut()
                && child
                    .connection
                    .is_some_and(|connection| !live.contains(&connection))
            {
                child.connection = None;
            }
        }
    }

    /// Coalesces terminal attachment and input-epoch cleanup against the
    /// daemon's bounded live-connection census.
    pub fn retain_live_connections(&mut self, live: &BTreeSet<ConnectionId>) {
        self.coordinator
            .retain_live_connections(live, &mut *self.pty);
    }

    /// Whether `peer_pid` (or any of its OS ancestor PIDs / process groups)
    /// belongs to a currently running managed Agent runtime.
    #[must_use]
    pub fn is_managed_agent_descendant(&self, peer_pid: u32, ancestors: &[(u32, u32)]) -> bool {
        self.coordinator.records().any(|record| {
            record.state == super::runtime::RuntimeState::Running
                && record.process.as_ref().is_some_and(|process| {
                    process.pid == peer_pid
                        || ancestors.iter().any(|&(ancestor_pid, process_group)| {
                            process.pid == ancestor_pid || process.process_group == process_group
                        })
                })
        })
    }

    /// Refuses unauthenticated privileged IPC requests originating from a
    /// currently running managed Agent runtime, its descendant tree, or any
    /// peer lacking positive host-client authentication (such as a sandboxed
    /// agent child that double-forked / called `setsid()` to shed ancestry).
    pub fn authorize_peer_request(
        &self,
        peer_pid: u32,
        ancestors: &[(u32, u32)],
        human_authenticated: bool,
        body: &serde_json::Value,
    ) -> Result<(), ProtocolError> {
        let kind = body.get("kind").and_then(serde_json::Value::as_str);
        if matches!(
            kind,
            Some("mcp_child_claim" | "codex_session_capture" | "agent_phase_report")
        ) {
            return Ok(());
        }
        let has_credential = match kind {
            Some("session")
                if body.get("caller_context").is_none()
                    && !matches!(
                        body.get("action").and_then(serde_json::Value::as_str),
                        Some("cache" | "clean")
                    ) =>
            {
                body.get("payload")
                    .and_then(|payload| payload.get("_caller_credential"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|credential| !credential.is_empty())
            }
            Some(
                "agent_inventory" | "resume_agent" | "resume_agent_headless" | "dispatch_tool",
            ) => body
                .get("caller_context")
                .and_then(|context| context.get("credential"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|credential| !credential.is_empty()),
            _ => false,
        };
        if has_credential {
            return Ok(());
        }
        if self.is_managed_agent_descendant(peer_pid, ancestors) {
            return Err(ProtocolError::new(
                ErrorCode::PermissionDenied,
                "sandboxed agent processes must authenticate with a daemon-issued MCP credential",
            ));
        }
        if !human_authenticated {
            return Err(ProtocolError::new(
                ErrorCode::PermissionDenied,
                "privileged daemon requests require host client authentication or a daemon-issued MCP credential",
            ));
        }
        Ok(())
    }

    /// Resolves a short-lived provider hook from authenticated OS process identity.
    ///
    /// Claude uses exec-form hooks, so the hook is a direct child of the live
    /// provider and may either inherit its process group or lead its own.
    /// The inherited-group case remains accepted for providers/configurations
    /// which still use a shell-form hook. Hooks receive no bearer and cannot
    /// acquire the MCP child's dispatch scope.
    #[must_use]
    pub fn hook_credential(
        &self,
        hook_pid: u32,
        parent_pid: u32,
        process_group: u32,
    ) -> Option<&str> {
        let mut matches = self.mcp_callers.iter().filter(|(_, caller)| {
            self.coordinator
                .record_for(&caller.runtime)
                .is_ok_and(|record| {
                    record.state == super::runtime::RuntimeState::Running
                        && record.process.as_ref().is_some_and(|process| {
                            process.process_group == process_group
                                || (process.pid == parent_pid
                                    && mcp_child_process_group_matches(
                                        process.process_group,
                                        hook_pid,
                                        process_group,
                                    ))
                        })
                })
        });
        let (credential, _) = matches.next()?;
        matches.next().is_none().then_some(credential.as_str())
    }

    /// Resolves all dispatch provenance from the same live credential and
    /// verifies the durable Agent ownership sidecar before returning it.
    #[must_use]
    pub fn mcp_dispatch_context(&self, credential: &str) -> Option<AuthenticatedDispatchCaller> {
        self.try_mcp_dispatch_context(credential).ok().flatten()
    }

    pub(super) fn try_mcp_dispatch_context(
        &self,
        credential: &str,
    ) -> anyhow::Result<Option<AuthenticatedDispatchCaller>> {
        let Some((mcp, record)) = self.mcp_callers.get(credential).and_then(|mcp| {
            self.coordinator
                .record_for(&mcp.runtime)
                .ok()
                .filter(|record| record.state == super::runtime::RuntimeState::Running)
                .map(|record| (mcp, record))
        }) else {
            return Ok(None);
        };
        let workspace_id = record.runtime.terminal.workspace_id;
        let run_id = mcp.operation;
        let Some(binding) = self.dispatch.binding(run_id)? else {
            return Ok(None);
        };
        let caller = CallerRef {
            session_id: binding.worker.session_id,
            agent_id: binding.worker.agent_id,
        };
        if self.dispatch.workspace_for_agent(caller.agent_id)? != Some(workspace_id) {
            return Ok(None);
        }
        Ok(Some(AuthenticatedDispatchCaller {
            workspace_id,
            run_id,
            continuation: record.continuation,
            caller,
            runtime: mcp.runtime.clone(),
            terminal_scope: TerminalLaunchScope {
                workspace_id,
                session_id: record.runtime.session_id,
                worktree_id: record.runtime.terminal.worktree_id,
            },
        }))
    }
}

impl AgentRuntime {
    /// Sleeps every quiescent, exactly resumable Agent in one managed session.
    /// The session and worktree are never removed. If any live runtime in the
    /// session is running work or lacks resume metadata, the whole request is
    /// refused before signalling a process.
    pub fn sleep_session(&mut self, session: SessionId) -> Result<usize, ProtocolError> {
        let records = self.coordinator.records().collect::<Vec<_>>();
        let live = records
            .iter()
            .filter(|record| {
                record.runtime.session_id == Some(session)
                    && record.state == super::runtime::RuntimeState::Running
            })
            .collect::<Vec<_>>();
        if live.is_empty() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                "session has no live Agent to sleep",
            ));
        }
        if live.iter().any(|record| {
            !matches!(
                self.reported_phases.get(&record.runtime.agent_runtime_id),
                Some(AgentPhase::Ready | AgentPhase::Ended)
            ) || !self.resume_source_availability(record, &records).0
        }) {
            return Err(ProtocolError::new(
                ErrorCode::Busy,
                "session Agent is busy or has no exact provider resume metadata",
            ));
        }
        let runtime_ids = live
            .iter()
            .map(|record| record.runtime.agent_runtime_id.as_str())
            .collect::<BTreeSet<_>>();
        self.sleep_runtime_ids(&runtime_ids)
    }

    pub(super) fn clear_runtime_tracking(&mut self, runtime_ids: &BTreeSet<String>) {
        for caller in self.mcp_callers.values() {
            if runtime_ids.contains(&caller.runtime.agent_runtime_id.as_str()) {
                self.unreported_end_reminded.remove(&caller.operation);
            }
        }
        self.mcp_callers
            .retain(|_, caller| !runtime_ids.contains(&caller.runtime.agent_runtime_id.as_str()));
        self.reported_phases
            .retain(|runtime, _| !runtime_ids.contains(&runtime.as_str()));
        self.submitted_turns
            .retain(|runtime, _| !runtime_ids.contains(&runtime.as_str()));
        self.last_activity_ms
            .retain(|runtime, _| !runtime_ids.contains(&runtime.as_str()));
    }

    fn sleep_runtime_ids(
        &mut self,
        runtime_ids: &BTreeSet<String>,
    ) -> Result<usize, ProtocolError> {
        let result = self
            .coordinator
            .sleep_agents(runtime_ids, &mut *self.store, &mut *self.pty)
            .map_err(map_runtime_error);
        let non_running = runtime_ids
            .iter()
            .filter(|id| {
                self.coordinator.records().all(|record| {
                    record.runtime.agent_runtime_id.as_str() != **id
                        || record.state != super::runtime::RuntimeState::Running
                })
            })
            .cloned()
            .collect::<BTreeSet<_>>();
        self.clear_runtime_tracking(&non_running);
        result
    }

    /// Sleeps every quiescent resumable Agent across `sessions`, skipping any
    /// session without live Agents or whose Agents are busy/unresumable.
    pub fn sleep_sessions(
        &mut self,
        sessions: &[SessionId],
    ) -> Result<(usize, usize, usize), ProtocolError> {
        let mut slept_agents = 0;
        let mut slept_sessions = 0;
        let mut skipped_sessions = 0;
        for &session in sessions {
            match self.sleep_session(session) {
                Ok(count) => {
                    slept_agents += count;
                    slept_sessions += 1;
                }
                Err(error) if matches!(error.code, ErrorCode::Unavailable | ErrorCode::Busy) => {
                    skipped_sessions += 1;
                }
                Err(error) => return Err(error),
            }
        }
        Ok((slept_agents, slept_sessions, skipped_sessions))
    }

    /// Sleeps every Agent that stayed idle for at least `threshold`.
    ///
    /// Idle means the runtime is live, its own last report is `ready` or
    /// `ended`, no activity was observed since, and an exact resume source
    /// exists. Selection is per runtime: a busy peer in the same session keeps
    /// running, and an Agent that cannot be resumed is never stopped.
    pub fn sleep_idle_agents(&mut self, threshold: Duration) -> Result<usize, ProtocolError> {
        self.sleep_idle_agents_excluding(threshold, &BTreeSet::new())
    }

    /// Resolves the stable `AgentId` for a retained runtime record via its
    /// launch provenance or durable dispatch binding.
    pub(super) fn agent_id_for_record(
        &self,
        record: &super::runtime::DurableRuntimeRecord,
    ) -> Option<AgentId> {
        record
            .launch_provenance
            .as_ref()
            .and_then(|provenance| provenance.agent_id)
            .or_else(|| {
                self.dispatch
                    .binding(record.operation.operation_id)
                    .ok()
                    .flatten()
                    .map(|binding| binding.worker.agent_id)
            })
    }

    /// Sleeps every idle resumable Agent except those belonging to a session in
    /// `excluded_sessions` (keep-alive) or awaiting active delegated children.
    pub fn sleep_idle_agents_excluding(
        &mut self,
        threshold: Duration,
        excluded_sessions: &BTreeSet<SessionId>,
    ) -> Result<usize, ProtocolError> {
        let now = self.coordinator.retention().now_ms();
        let threshold_ms = u64::try_from(threshold.as_millis()).unwrap_or(u64::MAX);
        let active_parents = self
            .dispatch
            .active_delegation_parents()
            .map_err(map_dispatch_storage_error)?;
        let reported = &self.reported_phases;
        self.last_activity_ms
            .retain(|runtime, _| reported.contains_key(runtime));
        let records = self.coordinator.records().collect::<Vec<_>>();
        let mut idle = BTreeSet::new();
        for record in &records {
            let runtime = record.runtime.agent_runtime_id;
            if record.state != super::runtime::RuntimeState::Running
                || !matches!(
                    self.reported_phases.get(&runtime),
                    Some(AgentPhase::Ready | AgentPhase::Ended)
                )
            {
                continue;
            }
            if record
                .runtime
                .session_id
                .is_some_and(|session_id| excluded_sessions.contains(&session_id))
                || self
                    .agent_id_for_record(record)
                    .is_some_and(|agent_id| active_parents.contains(&agent_id))
            {
                self.last_activity_ms.insert(runtime, now);
                continue;
            }
            let since = *self.last_activity_ms.entry(runtime).or_insert(now);
            if now.saturating_sub(since) >= threshold_ms
                && self.resume_source_availability(record, &records).0
            {
                idle.insert(runtime.as_str());
            }
        }
        if idle.is_empty() {
            return Ok(0);
        }
        self.sleep_runtime_ids(&idle)
    }

    /// Restarts the idle clock of a runtime this daemon is tracking.
    pub(super) fn note_activity(&mut self, runtime: AgentRuntimeId) {
        let now = self.coordinator.retention().now_ms();
        self.last_activity_ms.insert(runtime, now);
    }

    /// Resolves an authenticated MCP child to its owning managed session.
    #[must_use]
    pub fn caller_session(&self, credential: &str) -> Option<SessionId> {
        let caller = self.mcp_callers.get(credential)?;
        self.coordinator
            .record_for(&caller.runtime)
            .ok()
            .filter(|record| record.state == super::runtime::RuntimeState::Running)
            .and_then(|record| record.runtime.session_id)
    }

    /// Number of process-local MCP caller credentials this daemon has minted.
    ///
    /// An unclaimed credential still belongs to a live Agent and would become
    /// unusable after handing control authority to another process.
    #[must_use]
    pub fn provisioned_mcp_callers(&self) -> usize {
        self.mcp_callers.len()
    }

    /// Captures list/status projections without copying durable runtime payloads
    /// or reading dispatch history separately for every session row.
    pub fn session_observations(
        &self,
        workspace: WorkspaceId,
    ) -> Result<BTreeMap<SessionId, AgentSessionObservation>, ProtocolError> {
        let mut observations = self
            .workspace_agent_statuses(workspace)?
            .into_iter()
            .map(|(session, status)| {
                (
                    session,
                    AgentSessionObservation {
                        status: Some(status),
                        ..AgentSessionObservation::default()
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        // Runtime state remains authoritative if failed-run history becomes
        // unavailable after the workspace status read.
        let failed = self.failed_dispatch_ids().unwrap_or_default();
        let records = self.coordinator.records().collect::<Vec<_>>();
        let mut sessions: BTreeMap<SessionId, Vec<_>> = BTreeMap::new();
        for record in &records {
            if record.runtime.terminal.workspace_id == workspace
                && let Some(session) = record.runtime.session_id
            {
                sessions.entry(session).or_default().push(*record);
            }
        }
        for (session, session_records) in sessions {
            let observation = observations.entry(session).or_default();
            observation.phase = session_records
                .iter()
                .map(|record| self.record_phase(record, &failed))
                .max_by_key(|(priority, _)| *priority)
                .map_or(AgentPhase::Absent, |(_, phase)| phase);
            (observation.resumable, observation.resume_reason) =
                self.session_resume_status_from(&session_records, &records);
        }
        Ok(observations)
    }

    /// Returns the highest-priority live phase across root runtimes in
    /// `workspace`, prioritizing waiting or stopped turns > running > ready > ended
    /// so an active or attention-needing Director conversation is never masked
    /// by an older ended conversation.
    #[must_use]
    pub fn root_phase(&self, workspace: WorkspaceId) -> AgentPhase {
        self.coordinator
            .records()
            .filter(|record| {
                record.runtime.terminal.workspace_id == workspace
                    && record.runtime.session_id.is_none()
                    && record.state == super::runtime::RuntimeState::Running
            })
            .map(|record| {
                let phase = self
                    .reported_phases
                    .get(&record.runtime.agent_runtime_id)
                    .copied()
                    .unwrap_or(AgentPhase::Ready);
                let priority = match phase {
                    AgentPhase::Waiting
                    | AgentPhase::Paused
                    | AgentPhase::RateLimited
                    | AgentPhase::AuthFailed
                    | AgentPhase::TurnFailed => 4u8,
                    AgentPhase::Running => 3,
                    AgentPhase::Ready => 2,
                    AgentPhase::Ended => 1,
                    AgentPhase::Absent
                    | AgentPhase::Sleeping
                    | AgentPhase::Exited
                    | AgentPhase::Interrupted => 0,
                };
                (priority, phase)
            })
            .max_by_key(|(priority, _)| *priority)
            .map_or(AgentPhase::Absent, |(_, phase)| phase)
    }

    fn record_phase(
        &self,
        record: &super::runtime::DurableRuntimeRecord,
        failed: &BTreeSet<OperationId>,
    ) -> (u8, AgentPhase) {
        if Self::is_failed_reservation(record, failed) {
            return runtime_phase(super::runtime::RuntimeState::SpawnFailed);
        }
        if record.state == super::runtime::RuntimeState::Running
            && let Some(phase) = self.reported_phases.get(&record.runtime.agent_runtime_id)
        {
            return reported_phase(*phase);
        }
        runtime_phase(record.state)
    }

    /// Whether this workspace has an Agent runtime that is live or whose
    /// process ownership has not been proved safe to release.
    ///
    /// A retirement asks this before giving the workspace back: its PTY children
    /// belong to that workspace's scopes, and releasing the workspace while one
    /// is alive would hand its worktrees to a second owner.
    #[must_use]
    pub fn has_running_agent(&self, workspace: WorkspaceId) -> bool {
        self.retirement_blocker_count(workspace) != 0
    }

    /// All workspace runtime identities and states, including stopped records,
    /// so cache scans can detect a process starting and exiting during IO.
    #[must_use]
    pub fn cache_cleanup_activity(
        &self,
        workspace: WorkspaceId,
    ) -> Vec<(TerminalRef, super::runtime::RuntimeState)> {
        self.coordinator
            .records()
            .filter(|record| record.runtime.terminal.workspace_id == workspace)
            .map(|record| (record.runtime.terminal.clone(), record.state))
            .collect()
    }

    /// Number of Agent records which may still own a PTY process.
    #[must_use]
    pub fn retirement_blocker_count(&self, workspace: WorkspaceId) -> usize {
        self.coordinator
            .records()
            .filter(|record| {
                record.runtime.terminal.workspace_id == workspace
                    && record.state.requires_termination()
            })
            .count()
    }

    /// Diagnoses launch-time hook/MCP integration revisions without exposing
    /// rendered configuration or provider-native identities.
    pub fn diagnose_integrations(
        &self,
        workspace: WorkspaceId,
        expected: &[AgentIntegrationRevision],
    ) -> Result<AgentIntegrationDiagnosis, ProtocolError> {
        let expected = expected_integration_revisions(expected)?;
        let records = self.coordinator.records().collect::<Vec<_>>();
        let failed = self.failed_dispatch_ids().unwrap_or_default();
        let mut outdated = records
            .iter()
            .filter(|record| record.runtime.terminal.workspace_id == workspace)
            .filter(|record| {
                integration_diagnosable_state(record.state) && record.superseded_by.is_none()
            })
            .filter_map(|record| {
                let expected_revision = expected.get(record.launch.plan.profile_id.as_str())?;
                (record.launch.plan.profile_revision < *expected_revision).then(|| {
                    let resume_available =
                        Self::resume_source_metadata_availability(record, &records).0;
                    OutdatedAgentRuntime {
                        runtime: record.runtime.clone(),
                        continuation: record.continuation,
                        profile_id: record.launch.plan.profile_id.clone(),
                        actual_revision: record.launch.plan.profile_revision,
                        expected_revision: *expected_revision,
                        state: runtime_inventory_state(record.state),
                        phase: if matches!(
                            record.state,
                            super::runtime::RuntimeState::Reserved
                                | super::runtime::RuntimeState::Running
                        ) {
                            self.record_phase(record, &failed).1
                        } else {
                            runtime_phase(record.state).1
                        },
                        resume_available,
                    }
                })
            })
            .collect::<Vec<_>>();
        outdated.sort_by_key(|item| item.runtime.agent_runtime_id.as_str());
        let outdated_mcp_children = self
            .mcp_callers
            .values()
            .filter(|caller| caller.child.is_some())
            .filter(|caller| {
                outdated
                    .iter()
                    .any(|item| item.runtime.agent_runtime_id == caller.runtime.agent_runtime_id)
            })
            .count();
        Ok(AgentIntegrationDiagnosis {
            workspace_id: workspace,
            outdated,
            outdated_mcp_children,
            provisioned_mcp_callers: Some(self.mcp_callers.len()),
        })
    }

    /// Stops only outdated integrations selected by a diagnosis against the
    /// invoking binary. `Running` is fail-closed because it may be inside a
    /// provider tool call; `--force` is the explicit authority to discard it.
    pub fn interrupt_outdated_agents(
        &mut self,
        workspace: WorkspaceId,
        expected: &[AgentIntegrationRevision],
        selected: &[AgentRuntimeRef],
        force: bool,
    ) -> Result<(usize, AgentIntegrationDiagnosis), ProtocolError> {
        let mut diagnosis = self.diagnose_integrations(workspace, expected)?;
        let selected_ids = selected
            .iter()
            .map(|runtime| runtime.agent_runtime_id)
            .collect::<BTreeSet<_>>();
        if selected_ids.len() != selected.len()
            || selected.iter().any(|runtime| {
                !diagnosis
                    .outdated
                    .iter()
                    .any(|candidate| candidate.runtime == *runtime)
            })
        {
            return Err(ProtocolError::new(
                ErrorCode::StaleTarget,
                "outdated Agent selection changed after diagnosis; no Agent was stopped",
            ));
        }
        diagnosis
            .outdated
            .retain(|runtime| selected_ids.contains(&runtime.runtime.agent_runtime_id));
        diagnosis.outdated_mcp_children = self
            .mcp_callers
            .values()
            .filter(|caller| caller.child.is_some())
            .filter(|caller| selected_ids.contains(&caller.runtime.agent_runtime_id))
            .count();
        if diagnosis
            .outdated
            .iter()
            .any(|runtime| !runtime.resume_available)
        {
            return Err(ProtocolError::new(
                ErrorCode::Busy,
                "an outdated Agent has no exact provider resume metadata; no Agent was stopped",
            ));
        }
        if !force
            && diagnosis
                .outdated
                .iter()
                .any(|runtime| runtime.phase == AgentPhase::Running)
        {
            return Err(ProtocolError::new(
                ErrorCode::Busy,
                "an outdated Agent is running a prompt or tool; retry with --force to discard it",
            ));
        }
        let runtime_ids = diagnosis
            .outdated
            .iter()
            .map(|item| item.runtime.agent_runtime_id.as_str())
            .collect();
        let result = self
            .coordinator
            .interrupt_agents(&runtime_ids, &mut *self.store, &mut *self.pty)
            .map_err(map_runtime_error)?;
        self.clear_runtime_tracking(&runtime_ids);
        Ok((result, diagnosis))
    }

    /// Captures an exact Agent screen without attaching or changing its viewport.
    pub fn inspect_terminal(
        &self,
        terminal: &TerminalRef,
    ) -> Result<super::terminal::Snapshot, ProtocolError> {
        let runtime = self
            .coordinator
            .runtime_for_terminal(terminal)
            .ok_or_else(stale_terminal)?;
        self.coordinator
            .terminal_snapshot(&runtime)
            .map_err(map_runtime_error)
    }

    /// Retained Agent terminal identities available to the human search lane.
    #[must_use]
    pub fn search_targets(&self, workspace: WorkspaceId) -> Vec<TerminalRef> {
        self.workspace_records(workspace)
            .into_iter()
            .filter(|record| record.continuation.is_some())
            .map(|record| record.runtime.terminal.clone())
            .collect()
    }

    fn workspace_records(
        &self,
        workspace: WorkspaceId,
    ) -> Vec<&super::runtime::DurableRuntimeRecord> {
        let mut records = self
            .coordinator
            .records()
            .filter(|record| record.runtime.terminal.workspace_id == workspace)
            .collect::<Vec<_>>();
        records.sort_by_key(|record| {
            (
                record.operation.operation_id.to_string(),
                record.runtime.agent_runtime_id.as_str(),
            )
        });
        records
    }

    fn live_integration(
        &self,
        record: &super::runtime::DurableRuntimeRecord,
        records: &[&super::runtime::DurableRuntimeRecord],
    ) -> Option<usagi_core::domain::agent::AgentIntegration> {
        use super::runtime::RuntimeState;
        if !matches!(record.state, RuntimeState::Reserved | RuntimeState::Running)
            || record.superseded_by.is_some()
        {
            return None;
        }
        Some(usagi_core::domain::agent::AgentIntegration {
            hook_observed: self
                .reported_phases
                .contains_key(&record.runtime.agent_runtime_id),
            mcp_observed: self
                .mcp_callers
                .values()
                .any(|caller| caller.runtime == record.runtime && caller.child.is_some()),
            resume: match (
                record.provider_resume.is_some(),
                Self::resume_source_metadata_availability(record, records).0
                    && resume_target(record).is_some(),
            ) {
                (true, true) => ResumeEvidence::Ready,
                (true, false) => ResumeEvidence::Captured,
                (false, _) => ResumeEvidence::Unobserved,
            },
        })
    }

    /// Snapshot the same metadata guard used before a managed restart.
    #[must_use]
    pub fn integration_counts(
        &self,
        workspace: WorkspaceId,
    ) -> usagi_core::domain::agent::AgentIntegrationCounts {
        let records = self.workspace_records(workspace);
        let mut counts = usagi_core::domain::agent::AgentIntegrationCounts::default();
        for record in &records {
            if let Some(status) = self.live_integration(record, &records) {
                counts.live += 1;
                counts.hooks += usize::from(status.hook_observed);
                counts.mcp += usize::from(status.mcp_observed);
                counts.captured += usize::from(status.resume != ResumeEvidence::Unobserved);
                counts.ready += usize::from(status.resume == ResumeEvidence::Ready);
            }
        }
        counts
    }

    /// Returns one deterministic, secret-free inventory for workspace-root and
    /// managed-session Agent runtimes.
    #[must_use]
    pub fn inventory(&self, workspace: WorkspaceId) -> AgentInventory {
        let dispatch = self.dispatch.runtime_projection().unwrap_or_default();
        let records = self.workspace_records(workspace);
        let runtimes = records
            .iter()
            .filter_map(|record| {
                record
                    .continuation
                    .map(|continuation| AgentRuntimeInventoryItem {
                        integration: self.live_integration(record, &records),
                        reported_phase: if record.state == super::runtime::RuntimeState::Running {
                            self.reported_phases
                                .get(&record.runtime.agent_runtime_id)
                                .copied()
                        } else {
                            None
                        },
                        runtime: record.runtime.clone(),
                        operation_id: Some(record.operation.operation_id),
                        agent_id: dispatch
                            .agent_ids_by_run
                            .get(&record.operation.operation_id)
                            .copied()
                            .or_else(|| {
                                record
                                    .launch_provenance
                                    .as_ref()
                                    .and_then(|audit| audit.agent_id)
                            }),
                        continuation,
                        state: if Self::is_failed_reservation(record, &dispatch.failed_runs) {
                            AgentRuntimeInventoryState::Unavailable
                        } else {
                            runtime_inventory_state(record.state)
                        },
                        resumed_from: record.resumed_from,
                        launch_provenance: record.launch_provenance.clone(),
                    })
            })
            .collect();
        let resumable = records
            .iter()
            .filter(|record| is_resume_source_state(record.state))
            .map(|record| {
                let target = resume_target(record);
                let (available, reason) = self.resume_source_availability(record, &records);
                // Only the closed provider/phase vocabulary is projected. The
                // provider-native ID stays inside the durable record.
                AgentResumableInventoryItem {
                    runtime_id: record.runtime.agent_runtime_id,
                    target,
                    available,
                    reason,
                    provider: record
                        .provider_resume
                        .as_ref()
                        .map(|reference| reference.provider),
                    last_known_phase: record
                        .provider_resume
                        .as_ref()
                        .and_then(|reference| reference.last_known_phase),
                }
            })
            .collect();
        AgentInventory {
            workspace_id: workspace,
            runtimes,
            resumable,
        }
    }

    /// Join each Agent's latest dispatch run to its durable runtime audit.
    /// Missing legacy provenance remains unknown rather than falling back to
    /// an older launch under a different creator.
    ///
    /// # Errors
    /// Returns a storage error if dispatch history cannot be read.
    pub fn agent_launch_provenance(
        &self,
        workspace: WorkspaceId,
    ) -> Result<
        BTreeMap<AgentId, Option<usagi_core::domain::agent::AgentLaunchProvenance>>,
        ProtocolError,
    > {
        let origins = self
            .coordinator
            .records()
            .filter(|record| record.runtime.terminal.workspace_id == workspace)
            .map(|record| {
                (
                    record.operation.operation_id,
                    record.launch_provenance.clone(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut latest = BTreeMap::<AgentId, (chrono::DateTime<Utc>, OperationId)>::new();
        for run in self.dispatch.runs().map_err(map_dispatch_storage_error)? {
            latest
                .entry(run.agent_id)
                .and_modify(|previous| *previous = (*previous).max((run.started_at, run.run_id)))
                .or_insert((run.started_at, run.run_id));
        }
        Ok(latest
            .into_iter()
            .map(|(agent, (_, operation))| (agent, origins.get(&operation).cloned().flatten()))
            .collect())
    }

    /// Projects dispatch availability together with activity reported by exact
    /// live runtimes. A new prompt or tool may be running after its previous
    /// dispatch completed, so current activity outranks terminal registry history.
    ///
    /// # Errors
    ///
    /// Returns an unavailable error when dispatch storage cannot be read.
    pub fn workspace_agent_statuses(
        &self,
        workspace: WorkspaceId,
    ) -> Result<BTreeMap<SessionId, AgentStatus>, ProtocolError> {
        let mut selected = BTreeMap::new();
        for agent in self
            .dispatch
            .agents_in_workspace(workspace)
            .map_err(map_dispatch_storage_error)?
        {
            let Some(session) = agent.session_id else {
                continue;
            };
            selected
                .entry(session)
                .and_modify(|current: &mut AgentStatus| {
                    *current = dominant_agent_status(*current, agent.status);
                })
                .or_insert(agent.status);
        }
        for record in self.coordinator.records() {
            if record.runtime.terminal.workspace_id != workspace
                || record.state != super::runtime::RuntimeState::Running
                || !matches!(
                    self.reported_phases.get(&record.runtime.agent_runtime_id),
                    Some(
                        AgentPhase::Running
                            | AgentPhase::Waiting
                            | AgentPhase::Paused
                            | AgentPhase::RateLimited
                            | AgentPhase::AuthFailed
                            | AgentPhase::TurnFailed
                    )
                )
            {
                continue;
            }
            if let Some(session) = record.runtime.session_id {
                selected.insert(session, AgentStatus::Running);
            }
        }
        Ok(selected)
    }

    /// Returns one cross-project observation with both runtime detail and the
    /// activity-aware dispatch state also used by `session list`.
    pub fn workspace_observation(
        &self,
        workspace: WorkspaceId,
    ) -> Result<AgentWorkspaceObservation, ProtocolError> {
        Ok(AgentWorkspaceObservation {
            inventory: self.inventory(workspace),
            session_statuses: self.workspace_agent_statuses(workspace)?,
        })
    }

    /// Resolves one daemon-issued process credential to its exact live Codex
    /// runtime, then forwards the documented `SessionStart` session ID to the
    /// product-neutral structured capture boundary.
    pub fn capture_codex_session(
        &mut self,
        credential: &str,
        native_session_id: ProviderSessionId,
    ) -> Result<(), ProtocolError> {
        let caller = self.mcp_callers.get(credential).cloned().ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "Codex runtime credential is unknown",
            )
        })?;
        if self.mcp_caller(credential).is_none() {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "Codex runtime credential is not live",
            ));
        }
        self.capture_structured_provider_session(
            &caller.runtime,
            ProviderKind::Codex,
            native_session_id,
        )
    }

    /// Accepts only a provider session ID delivered by a documented structured
    /// adapter channel. No filesystem or transcript discovery exists at this
    /// boundary; absence of such a call leaves Codex resume unavailable.
    pub fn capture_structured_provider_session(
        &mut self,
        runtime: &AgentRuntimeRef,
        provider: ProviderKind,
        native_session_id: ProviderSessionId,
    ) -> Result<(), ProtocolError> {
        let record = self
            .coordinator
            .record_for(runtime)
            .map_err(map_runtime_error)?;
        if !provider_matches_profile(provider, &record.launch.plan.profile_id) {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "provider session metadata does not match the runtime profile",
            ));
        }
        // An already-running Codex can still have the pre-v5 dedicated capture
        // hook while the `usagi` executable has been updated in place. The new
        // combined SessionStart hook and that legacy hook may therefore report
        // the same ID in either order. Treat the second report as an idempotent
        // compatibility call instead of letting its older Running projection
        // conflict with the combined hook's Starting projection.
        if record.provider_resume.as_ref().is_some_and(|existing| {
            existing.provider == provider
                && existing.native_session_id == native_session_id
                && existing.adapter_revision == record.launch.plan.profile_revision
                && existing.scope == record.launch.request.scope
                && existing.provenance == ProviderCaptureProvenance::ProviderStructured
        }) {
            return Ok(());
        }
        let reference = ProviderResumeRef {
            provider,
            native_session_id,
            adapter_revision: record.launch.plan.profile_revision,
            scope: record.launch.request.scope.clone(),
            provenance: ProviderCaptureProvenance::ProviderStructured,
            last_known_status: ProviderResumeStatus::Active,
            last_known_phase: Some(ProviderResumePhase::Running),
        };
        self.coordinator
            .write_provider_resume(
                runtime,
                reference,
                ProviderResumeWrite::Attach,
                &mut *self.store,
            )
            .map_err(map_runtime_error)
    }

    /// Refreshes the current conversation from the exact runtime's documented
    /// structured hook. Callers allow replacement on starting hooks and only
    /// backfill absent metadata on later hooks. AGY also captures headless conversations;
    /// Claude and Codex headless runs only report phase.
    fn capture_provider_session_start(
        &mut self,
        runtime: &AgentRuntimeRef,
        native_session_id: ProviderSessionId,
        phase: ProviderResumePhase,
    ) -> Result<bool, ProtocolError> {
        let record = self
            .coordinator
            .record_for(runtime)
            .map_err(map_runtime_error)?;
        if record.launch.request.mode != LaunchMode::Interactive
            && provider_for_profile(&record.launch.plan.profile_id) != Some(ProviderKind::Agy)
        {
            return Ok(false);
        }
        let provider = provider_for_profile(&record.launch.plan.profile_id).ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::InvalidArgument,
                "runtime profile does not support provider session capture",
            )
        })?;
        let reference = ProviderResumeRef {
            provider,
            native_session_id,
            adapter_revision: record.launch.plan.profile_revision,
            scope: record.launch.request.scope.clone(),
            provenance: ProviderCaptureProvenance::ProviderStructured,
            last_known_status: ProviderResumeStatus::Active,
            last_known_phase: Some(phase),
        };
        self.coordinator
            .write_provider_resume(
                runtime,
                reference,
                ProviderResumeWrite::Replace,
                &mut *self.store,
            )
            .map_err(map_runtime_error)?;
        Ok(true)
    }

    /// Journals daemon-owned PTY output before it becomes replayable.  A stale
    /// terminal is a safe no-op error, never a replacement.
    pub fn output(&mut self, terminal: &TerminalRef, bytes: Vec<u8>) -> Result<(), ProtocolError> {
        let runtime = self
            .coordinator
            .runtime_for_terminal(terminal)
            .ok_or_else(stale_terminal)?;
        let (_, replies) = self
            .coordinator
            .append_output_with_replies(&runtime, bytes, &mut *self.journal)
            .map_err(map_runtime_error)?;
        if !replies.is_empty() {
            self.pty.select_terminal(terminal);
            // Output has already committed. A lost terminal reply must not
            // recast that accepted output as a failed observer event.
            let _ = self.pty.write_all(&replies);
        }
        Ok(())
    }

    /// Commits a verified Agent exit after the caller has drained output.
    ///
    /// # Panics
    ///
    /// Panics only if the internal admission ledger invariant is broken: every
    /// launched runtime must retain its operation record until exit.
    pub fn exit(&mut self, terminal: &TerminalRef, status: i32) -> Result<(), ProtocolError> {
        let runtime = self
            .coordinator
            .runtime_for_terminal(terminal)
            .ok_or_else(stale_terminal)?;
        let result = self.coordinator.exit(&runtime, status, &mut *self.store);
        if matches!(
            result,
            Ok(())
                | Err(RuntimeError::ReconcileRequired(
                    super::runtime::ReconcileState::PersistAfterExit
                ))
        ) {
            self.pty.release(terminal);
            self.mcp_callers
                .retain(|_, caller| caller.runtime.agent_runtime_id != runtime.agent_runtime_id);
            self.submitted_turns.remove(&runtime.agent_runtime_id);
            self.reported_phases.remove(&runtime.agent_runtime_id);
            self.last_activity_ms.remove(&runtime.agent_runtime_id);
        }
        result.map_err(map_runtime_error)?;

        // The operation ledger is the only authority for replay.  Update it
        // after the terminal registry and durable runtime record have accepted
        // the exit, so duplicate observer notifications cannot create a second
        // completion.  Non-zero exits deliberately replay a safe failure;
        // neither status text nor private CLI output crosses this boundary.
        let operation = self
            .coordinator
            .record_for(&runtime)
            .map_err(map_runtime_error)?
            .operation
            .operation_id
            .as_str();
        let record = self
            .operations
            .get_mut(&operation)
            .expect("runtime exits retain their admitted operation ledger");
        record.outcome = match &record.outcome {
            Ok(admission) if status == 0 => {
                let mut final_admission = admission.clone();
                final_admission.completed = true;
                Ok(final_admission)
            }
            Ok(_) => Err(ProtocolError::new(
                ErrorCode::Unavailable,
                "agent process ended unsuccessfully; inspect the attached terminal output",
            )),
            Err(error) => Err(error.clone()),
        };
        self.synthesize_no_report(&runtime)?;
        self.prune_operations(Utc::now());
        Ok(())
    }
}

impl AgentRuntime {
    /// Runs one bounded retention collection pass and applies its decisions to
    /// this owner's records and journals. The composition root drives it
    /// periodically so an idle daemon still ages its finals out of the budget.
    pub fn collect_retention_garbage(&mut self) -> usize {
        self.coordinator.retention().collect();
        let collected = self.coordinator.collect_garbage(&mut *self.store);
        self.prune_operations(Utc::now());
        collected
    }

    /// Closes every Agent runtime belonging to a managed session.
    ///
    /// This is daemon-internal teardown, not a client-selected terminal kill:
    /// the session lifecycle supplies the stable [`SessionId`], and each live
    /// process is terminated only through its daemon-owned fenced terminal.
    pub fn close_session(&mut self, session: SessionId) -> Result<usize, ProtocolError> {
        let owned_operations = self
            .coordinator
            .records()
            .filter(|record| record.runtime.session_id == Some(session))
            .map(|record| {
                (
                    record.runtime.agent_runtime_id,
                    record.operation.operation_id.to_string(),
                )
            })
            .collect::<Vec<_>>();
        let closed = self
            .coordinator
            .close_session(session, &mut *self.store, &mut *self.pty)
            .map_err(map_runtime_error)?;
        self.forget_closed_runtimes(&closed, owned_operations);
        Ok(closed.len())
    }

    /// Closes every Agent runtime belonging to one retiring workspace.
    pub fn close_workspace(&mut self, workspace: WorkspaceId) -> Result<usize, ProtocolError> {
        let owned_operations = self
            .coordinator
            .records()
            .filter(|record| record.runtime.terminal.workspace_id == workspace)
            .map(|record| {
                (
                    record.runtime.agent_runtime_id,
                    record.operation.operation_id.to_string(),
                )
            })
            .collect::<Vec<_>>();
        let closed = self
            .coordinator
            .close_workspace(workspace, &mut *self.store, &mut *self.pty)
            .map_err(map_runtime_error)?;
        self.forget_closed_runtimes(&closed, owned_operations);
        Ok(closed.len())
    }

    /// Managed-session identities currently retained by the Agent owner.
    #[must_use]
    pub fn managed_session_ids(&self) -> std::collections::BTreeSet<SessionId> {
        self.coordinator
            .records()
            .filter_map(|record| record.runtime.session_id)
            .collect()
    }

    /// The resource ids this owner still answers for.
    ///
    /// Durable state of a generation that is gone may only be collected once
    /// nothing retains its records any more, and this is the live half of that
    /// question ([`crate::usecase::resources::durable::ShardedRuntimeState::collect`]).
    #[must_use]
    pub fn retained_resources(&self) -> std::collections::BTreeSet<String> {
        self.coordinator
            .records()
            .map(|record| record.runtime.terminal.terminal_id.as_str())
            .collect()
    }

    /// Publishes this owner's Agent concurrency level into `gauge`.
    ///
    /// The composition root binds the gauge the metrics broker reads, so a
    /// display-only observer never takes this runtime's lock to learn how much of
    /// the [`AGENT_RUNTIME_LIMIT`] pool is in use.
    pub fn bind_concurrency_gauge(
        &mut self,
        gauge: crate::usecase::metrics::AgentConcurrencyGauge,
    ) {
        self.coordinator.bind_concurrency_gauge(gauge);
    }

    /// The Agent concurrency this owner admits from, for tests and diagnostics.
    #[must_use]
    pub fn concurrency(&self) -> usagi_core::infrastructure::ipc::AgentConcurrency {
        self.coordinator.concurrency()
    }

    /// Cheap scan of live Agent terminals and their current output revision.
    #[must_use]
    pub fn live_screen_revisions(&self) -> Vec<(TerminalRef, u64)> {
        self.coordinator.live_screen_revisions()
    }

    /// Captures the current semantic screen checkpoint for one live Agent
    /// terminal together with its output revision.
    #[must_use]
    pub fn capture_screen_checkpoint(
        &self,
        terminal: &TerminalRef,
    ) -> Option<(u64, ScreenCheckpoint)> {
        self.coordinator.capture_screen_checkpoint(terminal)
    }

    /// Commits a durable screen checkpoint pointer onto the owning Agent
    /// runtime shard record.
    pub fn record_screen_checkpoint(
        &mut self,
        terminal: &TerminalRef,
        reference: ScreenCheckpointRef,
    ) -> Result<bool, ProtocolError> {
        self.coordinator
            .record_screen_checkpoint(terminal, reference, &mut *self.store)
            .map_err(map_runtime_error)
    }

    /// All `(terminal_id, digest)` screen checkpoint objects still referenced
    /// by retained Agent runtime records.
    #[must_use]
    pub fn referenced_screen_checkpoints(&self) -> BTreeSet<(TerminalId, String)> {
        self.coordinator.referenced_screen_checkpoints()
    }

    /// Map of durable screen checkpoint pointers for all Agent records in
    /// `workspace`.
    #[must_use]
    pub fn screen_checkpoints_in_workspace(
        &self,
        workspace: WorkspaceId,
    ) -> BTreeMap<TerminalRef, ScreenCheckpointRef> {
        self.coordinator.screen_checkpoints_in_workspace(workspace)
    }
}

impl AgentTerminalActor for AgentRuntime {
    fn handle(
        &mut self,
        context: TerminalRequestContext,
        request: TerminalRequest,
    ) -> TerminalOutcome {
        let Some(terminal) = terminal_of(&request) else {
            return TerminalOutcome::NotOwned;
        };
        let Some(runtime) = self.coordinator.runtime_for_terminal(terminal) else {
            return TerminalOutcome::NotOwned;
        };
        TerminalOutcome::Handled(self.dispatch_terminal(context, request, &runtime))
    }

    fn terminal_inventory(
        &self,
        scope: &usagi_core::domain::terminal_launch::TerminalLaunchScope,
    ) -> Vec<usagi_core::domain::terminal_launch::TerminalInventoryEntry> {
        self.coordinator.inventory(scope)
    }

    fn completed_inventory(
        &self,
        scope: &usagi_core::domain::terminal_launch::TerminalLaunchScope,
    ) -> Vec<usagi_core::domain::terminal_visibility::CompletedTerminalEntry> {
        self.coordinator.completed_inventory(scope)
    }

    fn screen_checkpoint_for(&self, terminal: &TerminalRef) -> Option<ScreenCheckpointRef> {
        self.coordinator.screen_checkpoint_for(terminal)
    }

    fn disconnect(&mut self, connection: ConnectionId) {
        self.coordinator.disconnect(connection, &mut *self.pty);
    }
}

/// The daemon's sole terminal owner.  Terminal requests are routed to the Agent
/// owner when they address an Agent terminal, and otherwise to the generic
/// terminal owner (#264), so both share one ownership loop and vocabulary.
pub struct SharedTerminalOwner<G, A> {
    agent: A,
    generic: G,
    visibility: SharedTerminalVisibility,
    retention: SharedTerminalRetention,
    checkpoints: Option<Arc<dyn HistoryCheckpointReader>>,
}

impl<G, A> SharedTerminalOwner<G, A> {
    /// Builds an owner over a fresh, connection-local visibility authority.
    /// Production shares one authority across connections via
    /// [`with_visibility`](Self::with_visibility).
    pub fn new(agent: A, generic: G) -> Self {
        Self::with_visibility(agent, generic, SharedTerminalVisibility::new())
    }

    /// Builds an owner bound to a shared visibility authority so every client
    /// connection converges on the same workspace-global tombstone state.
    pub fn with_visibility(agent: A, generic: G, visibility: SharedTerminalVisibility) -> Self {
        Self::with_visibility_and_retention(
            agent,
            generic,
            visibility,
            SharedTerminalRetention::new(),
        )
    }

    /// Builds an owner bound to both daemon-wide authorities. Visibility raises
    /// are mirrored into retention so a dismissed tombstone becomes the first
    /// eviction candidate and an observed one outranks it (#526).
    pub fn with_visibility_and_retention(
        agent: A,
        generic: G,
        visibility: SharedTerminalVisibility,
        retention: SharedTerminalRetention,
    ) -> Self {
        Self {
            agent,
            generic,
            visibility,
            retention,
            checkpoints: None,
        }
    }

    /// Binds a read-only durable screen checkpoint reader used to answer
    /// `TerminalRequest::HistorySnapshot` after verifying the shard pointer.
    #[must_use]
    pub fn with_history_checkpoints(
        mut self,
        checkpoints: Arc<dyn HistoryCheckpointReader>,
    ) -> Self {
        self.checkpoints = Some(checkpoints);
        self
    }
}

fn map_screen_checkpoint_error(error: ScreenCheckpointError) -> ProtocolError {
    match error {
        ScreenCheckpointError::Missing => ProtocolError::new(
            ErrorCode::NotFound,
            "persisted screen checkpoint is missing",
        ),
        ScreenCheckpointError::DigestMismatch
        | ScreenCheckpointError::InvalidFormat
        | ScreenCheckpointError::UnsupportedSchema(_)
        | ScreenCheckpointError::RevisionMismatch
        | ScreenCheckpointError::InvalidCheckpoint => ProtocolError::new(
            ErrorCode::OwnershipUnknown,
            "persisted screen checkpoint failed integrity verification",
        ),
        ScreenCheckpointError::TooLarge | ScreenCheckpointError::BudgetExhausted => {
            ProtocolError::new(
                ErrorCode::ResourceExhausted,
                "persisted screen checkpoint exceeds budget",
            )
        }
        ScreenCheckpointError::StoreUnavailable => ProtocolError::new(
            ErrorCode::Unavailable,
            "screen checkpoint store is unavailable",
        ),
    }
}

/// Encodes a compare-and-swap visibility outcome for the wire. `applied` marks
/// a state raise, `conflict` marks a stale-revision retry that a client merges
/// from `visibility` and re-sends.
fn visibility_response(outcome: VisibilityOutcome) -> TerminalResponse {
    TerminalResponse::Visibility {
        visibility: outcome.snapshot(),
        applied: matches!(outcome, VisibilityOutcome::Applied(_)),
        conflict: !outcome.is_success(),
    }
}

impl<G: TerminalOwnerPort, A: AgentTerminalActor> TerminalOwnerPort for SharedTerminalOwner<G, A> {
    fn handle(
        &mut self,
        context: TerminalRequestContext,
        request: TerminalRequest,
    ) -> Result<TerminalResponse, ProtocolError> {
        // Inventory addresses no single terminal, so it is not routed by
        // `handle_terminal`. Merge both owners' in-scope runtimes here so a
        // restoring client discovers Agent and generic terminals together.
        if let TerminalRequest::Inventory { scope } = &request {
            let mut entries = self.generic.inventory(scope);
            entries.extend(self.agent.terminal_inventory(scope));
            return Ok(TerminalResponse::Inventory(entries));
        }
        // CompletedInventory (like Inventory) addresses no single terminal: it
        // merges both owners' exited tombstones and stamps each with the
        // authoritative workspace-global visibility (#525).
        if let TerminalRequest::CompletedInventory { scope } = &request {
            let mut entries = self.generic.completed_inventory(scope);
            entries.extend(self.agent.completed_inventory(scope));
            self.visibility.stamp(&mut entries);
            return Ok(TerminalResponse::CompletedInventory(entries));
        }
        // Observe / Dismiss mutate only the workspace-global visibility ledger,
        // never the terminal or its process. They are compare-and-swap and
        // return the authoritative snapshot so a client merges monotonically.
        if let TerminalRequest::Observe {
            terminal,
            expected_revision,
        } = &request
        {
            let outcome = self.visibility.observe(terminal, *expected_revision);
            // Retention classes follow the authoritative visibility, so the
            // ledger evicts seen history before unseen history.
            self.retention
                .note_visibility(terminal, outcome.snapshot().state);
            return Ok(visibility_response(outcome));
        }
        if let TerminalRequest::Dismiss {
            terminal,
            expected_revision,
        } = &request
        {
            let outcome = self.visibility.dismiss(terminal, *expected_revision);
            self.retention
                .note_visibility(terminal, outcome.snapshot().state);
            return Ok(visibility_response(outcome));
        }
        if let TerminalRequest::HistorySnapshot {
            terminal,
            checkpoint,
        } = &request
        {
            let recorded = self
                .agent
                .screen_checkpoint_for(terminal)
                .or_else(|| self.generic.screen_checkpoint_for(terminal))
                .ok_or_else(|| {
                    ProtocolError::new(
                        ErrorCode::NotFound,
                        "no screen checkpoint is recorded for this terminal",
                    )
                })?;
            if recorded != *checkpoint {
                return Err(ProtocolError::new(
                    ErrorCode::StaleTarget,
                    "screen checkpoint reference does not match the durable record",
                ));
            }
            let reader = self.checkpoints.as_ref().ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    "screen checkpoint reader is unavailable",
                )
            })?;
            let persisted = reader
                .load_verified(terminal.terminal_id, checkpoint)
                .map_err(map_screen_checkpoint_error)?;
            return Ok(TerminalResponse::HistorySnapshot(Box::new(
                HistorySnapshotReply {
                    terminal: terminal.clone(),
                    observed_at: persisted.observed_at,
                    checkpoint: persisted.checkpoint,
                },
            )));
        }
        let routed = self.agent.handle(context, request.clone());
        match routed {
            TerminalOutcome::Handled(result) => result,
            TerminalOutcome::NotOwned => self.generic.handle(context, request),
        }
    }

    fn disconnect(&mut self, connection: ConnectionId) {
        self.agent.disconnect(connection);
        self.generic.disconnect(connection);
    }
}

fn terminal_of(request: &TerminalRequest) -> Option<&TerminalRef> {
    match request {
        TerminalRequest::Attach { terminal, .. }
        | TerminalRequest::Resume { terminal, .. }
        | TerminalRequest::Resync { terminal }
        | TerminalRequest::Input { terminal, .. }
        | TerminalRequest::InputOutcome { terminal, .. }
        | TerminalRequest::Resize { terminal, .. }
        | TerminalRequest::Detach { terminal, .. } => Some(terminal),
        // Launch and ResumeTerminal mint a fresh terminal; Inventory /
        // CompletedInventory / Observe / Dismiss / HistorySnapshot are
        // intercepted by the shared owner and never routed to a single-terminal
        // live handler.
        TerminalRequest::Launch { .. }
        | TerminalRequest::ResumeTerminal { .. }
        | TerminalRequest::HistorySnapshot { .. }
        | TerminalRequest::Inventory { .. }
        | TerminalRequest::CompletedInventory { .. }
        | TerminalRequest::Observe { .. }
        | TerminalRequest::Dismiss { .. } => None,
    }
}

/// The canonical launch intent. The formatting authority is
/// [`usagi_core::infrastructure::ipc::agent_launch_semantic_key`] so a client can
/// derive the same digest for the final it receives.
/// Stable across readiness retries and daemon restarts before admission has
/// published a binding. These IDs identify a resource, never confer authority.
fn peer_worker_id(operation: OperationId, workspace: WorkspaceId, session: SessionId) -> AgentId {
    let mut digest = Sha256::new();
    digest.update(b"usagi/peer-worker/v1\0");
    digest.update(operation.as_str());
    digest.update(workspace.as_str());
    digest.update(session.as_str());
    let mut bytes: [u8; 16] = digest.finalize()[..16]
        .try_into()
        .expect("SHA256 has 16 bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    AgentId::parse(&format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
    .expect("hash is formatted as a canonical resource UUID")
}

fn semantic_key(intent: &AgentLaunchIntent) -> String {
    usagi_core::infrastructure::ipc::agent_launch_semantic_key(intent)
}

/// The canonical exact-resume intent, shared with clients through
/// [`usagi_core::infrastructure::ipc::agent_resume_semantic_key`].
fn resume_semantic_key(target: &AgentResumeTarget) -> String {
    usagi_core::infrastructure::ipc::agent_resume_semantic_key(target)
}

fn repair_resume_semantic_key(target: &AgentResumeTarget, expected_revision: u32) -> String {
    format!(
        "{}\nrepair_revision={expected_revision}",
        resume_semantic_key(target)
    )
}

fn daemon_restart_resume_semantic_key(
    target: &AgentResumeTarget,
    options: DaemonRestartResumeOptions,
) -> String {
    let semantic = options.integration_revision.map_or_else(
        || resume_semantic_key(target),
        |revision| repair_resume_semantic_key(target, revision),
    );
    if options.continue_work {
        format!("{semantic}\ncontinue=true")
    } else {
        // Existing pending transactions retain their original operation key.
        semantic
    }
}

fn resume_target(record: &super::runtime::DurableRuntimeRecord) -> Option<AgentResumeTarget> {
    Some(AgentResumeTarget {
        continuation: record.continuation?,
        source: record.resume_source?,
        workspace_id: record.runtime.terminal.workspace_id,
        session_id: record.runtime.session_id,
        worktree_id: record.runtime.terminal.worktree_id,
        runtime_id: record.runtime.agent_runtime_id,
        adapter_revision: record.launch.plan.profile_revision,
    })
}

fn expected_integration_revisions(
    expected: &[AgentIntegrationRevision],
) -> Result<BTreeMap<&str, u32>, ProtocolError> {
    let mut revisions = BTreeMap::new();
    for integration in expected {
        if integration.revision == 0
            || revisions
                .insert(integration.profile_id.as_str(), integration.revision)
                .is_some()
        {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "Agent integration revisions must be non-zero and unique by profile",
            ));
        }
    }
    Ok(revisions)
}

const fn integration_diagnosable_state(state: super::runtime::RuntimeState) -> bool {
    matches!(
        state,
        super::runtime::RuntimeState::Reserved
            | super::runtime::RuntimeState::Running
            | super::runtime::RuntimeState::Exited
            | super::runtime::RuntimeState::Interrupted
            | super::runtime::RuntimeState::Sleeping
            | super::runtime::RuntimeState::ReconcileRequired(
                super::runtime::ReconcileState::IdentityUnknown
            )
    )
}

const fn runtime_inventory_state(
    state: super::runtime::RuntimeState,
) -> AgentRuntimeInventoryState {
    match state {
        super::runtime::RuntimeState::Reserved => AgentRuntimeInventoryState::Reserved,
        super::runtime::RuntimeState::Running => AgentRuntimeInventoryState::Live,
        super::runtime::RuntimeState::Sleeping => AgentRuntimeInventoryState::Sleeping,
        super::runtime::RuntimeState::ReconcileRequired(
            super::runtime::ReconcileState::IdentityUnknown,
        )
        | super::runtime::RuntimeState::Interrupted => AgentRuntimeInventoryState::Interrupted,
        super::runtime::RuntimeState::Exited => AgentRuntimeInventoryState::Exited,
        super::runtime::RuntimeState::Reclaimed => AgentRuntimeInventoryState::Reclaimed,
        super::runtime::RuntimeState::SpawnFailed
        | super::runtime::RuntimeState::ReconcileRequired(_) => {
            AgentRuntimeInventoryState::Unavailable
        }
    }
}

/// The provider metadata a profile's retained conversations carry.
fn provider_matches_profile(provider: ProviderKind, profile: &AgentProfileId) -> bool {
    provider_for_profile(profile) == Some(provider)
}

fn provider_for_profile(profile: &AgentProfileId) -> Option<ProviderKind> {
    match profile.as_str() {
        "claude" => Some(ProviderKind::Claude),
        "codex" => Some(ProviderKind::Codex),
        "agy" => Some(ProviderKind::Agy),
        _ => None,
    }
}

/// Runtime states that still hold the session's Agent slot: a live process or
/// an incarnation whose ownership is not proven safe to replace. The resume
/// projection and the resume admission share this fence so the UI never
/// advertises a resume the daemon would reject.
fn holds_live_or_unknown_agent(state: super::runtime::RuntimeState) -> bool {
    matches!(
        state,
        super::runtime::RuntimeState::Reserved
            | super::runtime::RuntimeState::Running
            | super::runtime::RuntimeState::ReconcileRequired(
                super::runtime::ReconcileState::OrphanRunning
                    | super::runtime::ReconcileState::SpawnAmbiguous
                    | super::runtime::ReconcileState::PersistAfterSpawn
                    | super::runtime::ReconcileState::PersistAfterExit
            )
    )
}

/// Terminal states whose retained provider metadata may seed an explicit
/// resume. Shared by the resume projection and the admission candidate filter.
fn is_resume_source_state(state: super::runtime::RuntimeState) -> bool {
    matches!(
        state,
        super::runtime::RuntimeState::Exited
            | super::runtime::RuntimeState::Reclaimed
            | super::runtime::RuntimeState::Interrupted
            | super::runtime::RuntimeState::Sleeping
            | super::runtime::RuntimeState::ReconcileRequired(
                super::runtime::ReconcileState::IdentityUnknown
            )
    )
}

fn durable_operation_outcome(
    record: &super::runtime::DurableRuntimeRecord,
) -> Result<AgentAdmission, ProtocolError> {
    use super::runtime::DurableOperationOutcome;
    // A hydrated replay carries the same digest as the direct answer, derived from
    // the semantic key the record was admitted with. A legacy record without that
    // key replays without a digest, and the client refuses the final (#522).
    let semantic_digest = record.semantic_key.as_deref().map(agent_operation_digest);
    match record.outcome {
        DurableOperationOutcome::Accepted | DurableOperationOutcome::ResumeSucceeded => {
            Ok(AgentAdmission {
                operation_id: record.operation.operation_id.to_string(),
                revision: 1,
                runtime: record.runtime.clone(),
                terminal: record.runtime.terminal.clone(),
                continuation: record.continuation,
                resume_relation: durable_resume_relation(record),
                completed: false,
                semantic_digest,
            })
        }
        DurableOperationOutcome::Completed => Ok(AgentAdmission {
            operation_id: record.operation.operation_id.to_string(),
            revision: 1,
            runtime: record.runtime.clone(),
            terminal: record.runtime.terminal.clone(),
            continuation: record.continuation,
            resume_relation: durable_resume_relation(record),
            completed: true,
            semantic_digest,
        }),
        DurableOperationOutcome::SpawnUnavailable => Err(ProtocolError::new(
            ErrorCode::Unavailable,
            "agent process could not be started",
        )),
        DurableOperationOutcome::ExitUnavailable => Err(ProtocolError::new(
            ErrorCode::Unavailable,
            "agent process ended unsuccessfully; inspect the attached terminal output",
        )),
        DurableOperationOutcome::OwnershipUnknown => Err(ProtocolError::new(
            ErrorCode::OwnershipUnknown,
            "agent process ownership is unknown after daemon restart",
        )),
    }
}

fn durable_resume_relation(
    record: &super::runtime::DurableRuntimeRecord,
) -> Option<AgentResumeRelation> {
    Some(AgentResumeRelation {
        source: record.resumed_from?,
        replacement_runtime: record.runtime.agent_runtime_id,
        replacement_terminal: record.runtime.terminal.clone(),
    })
}

/// Agent and generic terminals share one geometry contract, including the
/// screen bounds the daemon's grid authority must respect.
fn terminal_geometry(
    geometry: usagi_core::infrastructure::ipc::TerminalGeometry,
) -> Result<Geometry, ProtocolError> {
    super::terminal_ipc::geometry(geometry)
}

fn stale_terminal() -> ProtocolError {
    ProtocolError::new(ErrorCode::StaleTarget, "agent terminal reference is stale")
}

fn map_dispatch_storage_error(error: anyhow::Error) -> ProtocolError {
    let detail = error.to_string();
    let capacity = detail.starts_with("dispatch ") && detail.contains("capacity is exhausted");
    drop(error);
    if capacity {
        ProtocolError::new(
            ErrorCode::ResourceExhausted,
            "daemon dispatch storage capacity is exhausted",
        )
    } else {
        ProtocolError::new(
            ErrorCode::Unavailable,
            "daemon could not persist dispatch state",
        )
    }
}

fn dispatch_agent_not_found() -> ProtocolError {
    ProtocolError::new(ErrorCode::InvalidArgument, "dispatch agent was not found")
}

// The refusals a dispatch preflight and the dispatch itself must word
// identically: a caller that saw one before its session existed and the other
// after must not be told two different things about the same decision.

fn dispatch_operation_id() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::InvalidArgument,
        "dispatch operation id must be canonical",
    )
}

fn dispatch_empty_prompt() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::InvalidArgument,
        "dispatch prompt must not be empty",
    )
}

fn dispatch_runtime_model_not_allowed() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::InvalidArgument,
        "dispatch runtime/model is not allowed by the current workspace configuration",
    )
}

fn dispatch_runtime_unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        "dispatch runtime executable is unavailable",
    )
}

fn runtime_executable(runtime: &str) -> &str {
    supported_agent_runtimes()
        .find(|supported| supported.id == runtime)
        .map_or(runtime, |supported| supported.executable)
}

fn dispatch_admission_incomplete() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::OwnershipUnknown,
        "agent admission is incomplete and cannot be spawned again",
    )
}

fn unknown_caller_provenance() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::OwnershipUnknown,
        "agent caller provenance is unknown",
    )
}

fn dispatch_binding_unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::OwnershipUnknown,
        "dispatch binding is unavailable",
    )
}

const fn runtime_phase(state: super::runtime::RuntimeState) -> (u8, AgentPhase) {
    use super::runtime::RuntimeState;
    match state {
        RuntimeState::Running => (4, AgentPhase::Running),
        RuntimeState::Reserved => (3, AgentPhase::Ready),
        RuntimeState::Interrupted
        | RuntimeState::ReconcileRequired(super::runtime::ReconcileState::IdentityUnknown) => {
            (3, AgentPhase::Interrupted)
        }
        RuntimeState::Sleeping => (3, AgentPhase::Sleeping),
        RuntimeState::SpawnFailed | RuntimeState::ReconcileRequired(_) => (2, AgentPhase::Exited),
        RuntimeState::Exited | RuntimeState::Reclaimed => (1, AgentPhase::Ended),
    }
}

/// Projection weight of a phase an agent reported for a still live runtime.
///
/// A report only refines a `Running` record, so every weight here sits above the
/// coarse live states it replaces.  Their relative order mirrors the Home
/// aggregation (`done > waiting > running > ready`), so the most
/// human-actionable runtime of a session wins the session-wide projection.
const fn reported_phase(phase: AgentPhase) -> (u8, AgentPhase) {
    let aggregation_rank = agent_phase_aggregation_rank(phase);
    let priority = match phase {
        AgentPhase::Absent => 0,
        AgentPhase::Ready => 3,
        AgentPhase::Running
        | AgentPhase::Waiting
        | AgentPhase::Paused
        | AgentPhase::RateLimited
        | AgentPhase::AuthFailed
        | AgentPhase::TurnFailed
        | AgentPhase::Ended => 3 + aggregation_rank,
        AgentPhase::Sleeping | AgentPhase::Interrupted => aggregation_rank,
        AgentPhase::Exited => 4 + aggregation_rank,
    };
    (priority, phase)
}

/// Maps a reported phase onto the durable safe phase of provider resume
/// metadata, or `None` when the report must not touch it.
///
/// `exited` means the agent's own lifecycle ended, which is not proof that the
/// daemon-owned process died: only the observed PTY exit writes that.  Mapping
/// it here would durably record `Ended` for a runtime the daemon still owns, so
/// the durable phase is deliberately left to the exit observation.
const fn durable_provider_phase(phase: AgentPhase) -> Option<ProviderResumePhase> {
    match phase {
        AgentPhase::Ready => Some(ProviderResumePhase::Starting),
        AgentPhase::Running
        | AgentPhase::Waiting
        | AgentPhase::Paused
        | AgentPhase::RateLimited
        | AgentPhase::AuthFailed
        | AgentPhase::TurnFailed
        | AgentPhase::Ended => Some(ProviderResumePhase::Running),
        AgentPhase::Absent
        | AgentPhase::Sleeping
        | AgentPhase::Exited
        | AgentPhase::Interrupted => None,
    }
}

fn map_scope_error(error: ScopeResolveError) -> ProtocolError {
    match error {
        ScopeResolveError::Unavailable => ProtocolError::new(
            ErrorCode::InvalidArgument,
            "requested session scope is not an available managed session",
        ),
        ScopeResolveError::Storage => ProtocolError::new(
            ErrorCode::Unavailable,
            "daemon could not read managed session scope",
        ),
    }
}

fn map_orchestration_error(error: OrchestrationError) -> ProtocolError {
    match error {
        OrchestrationError::Unauthorized => ProtocolError::new(
            ErrorCode::InvalidArgument,
            "agent launch is not authorized for this scope",
        ),
        OrchestrationError::UnknownProfile => {
            ProtocolError::new(ErrorCode::InvalidArgument, "unknown agent profile")
        }
        OrchestrationError::Runtime(runtime) => map_runtime_error(runtime),
    }
}

fn map_runtime_error(error: RuntimeError) -> ProtocolError {
    let (code, message) = match error {
        RuntimeError::Adapter(super::runtime::AdapterError::ExecutableUnavailable) => {
            (ErrorCode::Unavailable, AGENT_CLI_NOT_INSTALLED)
        }
        RuntimeError::Adapter(_) => (
            ErrorCode::Unavailable,
            "agent pre-spawn setup is unavailable; retry after checking agent readiness",
        ),
        RuntimeError::RuntimeAlreadyExists => (
            ErrorCode::RevisionConflict,
            "an agent runtime already exists for this terminal",
        ),
        RuntimeError::ScopeMismatch => (
            ErrorCode::InvalidArgument,
            "agent launch scope did not fence",
        ),
        RuntimeError::ProviderResumeMismatch => (
            ErrorCode::OwnershipUnknown,
            "provider resume metadata did not fence",
        ),
        RuntimeError::ConcurrencyExhausted => (
            ErrorCode::ResourceExhausted,
            "daemon agent runtime capacity is exhausted",
        ),
        // A launch whose worst-case final does not fit the aggregate retention
        // budget is refused before spawn, like any other exhausted capacity.
        RuntimeError::RetentionBackpressure => (
            ErrorCode::ResourceExhausted,
            "daemon operation history retention budget is exhausted",
        ),
        RuntimeError::RetentionExhausted(_) => (
            ErrorCode::ResourceExhausted,
            "daemon retention budget cannot admit another agent runtime",
        ),
        // Retention collected this runtime's final. The client is told the
        // history expired rather than being handed another runtime's.
        RuntimeError::FinalEvicted(_) => (
            ErrorCode::NotFound,
            "agent runtime history was collected by daemon retention",
        ),
        RuntimeError::Terminal(RegistryError::ResyncRequired) => (
            ErrorCode::ResyncRequired,
            "agent terminal output requires resynchronization",
        ),
        RuntimeError::Terminal(RegistryError::PtyResizeFailed) => {
            (ErrorCode::Unavailable, "terminal resize failed")
        }
        // The screen does not fit one frame: no partial screen is emitted and
        // the client keeps its current state until a retry succeeds.
        RuntimeError::Terminal(RegistryError::CheckpointUnavailable) => (
            ErrorCode::ResourceExhausted,
            "agent terminal screen exceeds the snapshot budget",
        ),
        // One durable operation identity presented for different bytes or
        // another terminal: nothing was written and nothing is replayed (#519).
        RuntimeError::Terminal(RegistryError::IdempotencyConflict) => (
            ErrorCode::IdempotencyConflict,
            "terminal input operation identity was reused for different input",
        ),
        RuntimeError::Terminal(RegistryError::IdempotencyExpired) => (
            ErrorCode::IdempotencyExpired,
            "terminal input sequence is behind the daemon ledger",
        ),
        RuntimeError::Terminal(RegistryError::SequenceGap) => (
            ErrorCode::SequenceGap,
            "terminal input sequence is ahead of the daemon ledger",
        ),
        // The new screen's visible grid did not fit even after the registry
        // reclaimed history. Reporting it as a stale reference sent people
        // retrying a launch that could only succeed once something closed.
        RuntimeError::Terminal(RegistryError::ScreenBudgetExceeded) => (
            ErrorCode::ResourceExhausted,
            "daemon terminal screen budget is exhausted; close a finished Agent or Terminal and retry",
        ),
        RuntimeError::Terminal(_)
        | RuntimeError::UnknownRuntime
        | RuntimeError::TerminalGenerationMismatch
        | RuntimeError::Generation(_) => {
            (ErrorCode::StaleTarget, "agent terminal reference is stale")
        }
        RuntimeError::Store | RuntimeError::Journal | RuntimeError::ReconcileRequired(_) => (
            ErrorCode::OwnershipUnknown,
            "agent launch could not be completed safely and must be reconciled",
        ),
        RuntimeError::SpawnFailed => (ErrorCode::Unavailable, "agent process could not be started"),
    };
    ProtocolError::new(code, message)
}

mod admission;

mod delivery;

mod lifecycle;

mod dispatch;

mod decision_owner;

#[cfg(test)]
mod tests;
