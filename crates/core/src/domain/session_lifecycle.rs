//! Durable, daemon-owned session lifecycle state.
//!
//! This module deliberately does not extend the legacy `WorkspaceState` record.
//! A legacy state file has neither an incarnation nor a durable-operation fence,
//! so treating it as a managed session would let a late worker mutate a guessed
//! target.  Migration must therefore be explicit (see [`WorkspaceLifecycleState`]).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::id::{
    AgentContinuationRef, AgentId, CompletionFence, DaemonGeneration, OperationId, SessionId,
    WorkspaceId, WorktreeId,
};
use crate::domain::role::RoleId;

/// The physical availability of a managed session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecycle {
    Creating,
    Initializing,
    Available,
    Deleting,
    Failed,
}

/// A runtime's activity; it is intentionally independent of [`SessionLifecycle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    /// No known Agent runtime belongs to the projected scope.
    #[serde(rename = "none")]
    Absent,
    Ready,
    Running,
    Waiting,
    /// The process is live, but the last turn stopped without completing.
    Paused,
    RateLimited,
    AuthFailed,
    TurnFailed,
    /// The provider conversation is retained, but its Agent process and PTY
    /// were intentionally released.
    Sleeping,
    Ended,
    Exited,
    /// Daemon restart reconciliation could not prove the runtime identity.
    Interrupted,
}

/// Process-local ordering evidence for a user submit or an exceptional turn end.
/// Never stored in durable state or projected into inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookTurn {
    pub started_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<[u8; 32]>,
}

/// The documented provider lifecycle hook events usagi wires to a phase report,
/// paired with the phase each event means.
///
/// This table is the single source for both the adapter which injects the hooks
/// into a launched agent and the hook entry which validates one report.  A hook
/// event outside this table has no phase, so a report naming it is refused.
pub const AGENT_PHASE_HOOK_EVENTS: [(&str, AgentPhase); 10] = [
    ("SessionStart", AgentPhase::Ready),
    ("UserPromptSubmit", AgentPhase::Running),
    ("PreToolUse", AgentPhase::Running),
    ("PostToolUse", AgentPhase::Running),
    ("Interrupt", AgentPhase::Paused),
    ("StopFailure", AgentPhase::TurnFailed),
    ("PermissionRequest", AgentPhase::Waiting),
    ("Notification", AgentPhase::Waiting),
    ("Stop", AgentPhase::Ended),
    ("SessionEnd", AgentPhase::Exited),
];

impl AgentPhase {
    /// Every token which may appear in an Agent phase projection.
    pub const ALL: [Self; 12] = [
        Self::Absent,
        Self::Ready,
        Self::Running,
        Self::Waiting,
        Self::Paused,
        Self::RateLimited,
        Self::AuthFailed,
        Self::TurnFailed,
        Self::Sleeping,
        Self::Ended,
        Self::Exited,
        Self::Interrupted,
    ];

    /// Returns the closed, non-sensitive token used for this phase in a hook
    /// argument and in the daemon's phase projection. It equals the wire name.
    #[must_use]
    pub const fn as_token(self) -> &'static str {
        match self {
            Self::Absent => "none",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Paused => "paused",
            Self::RateLimited => "rate_limited",
            Self::AuthFailed => "auth_failed",
            Self::TurnFailed => "turn_failed",
            Self::Sleeping => "sleeping",
            Self::Ended => "ended",
            Self::Exited => "exited",
            Self::Interrupted => "interrupted",
        }
    }

    /// Parses one phase token. An unknown token yields `None` rather than a
    /// default phase, so a caller cannot widen this closed vocabulary.
    #[must_use]
    pub fn parse_token(token: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|phase| phase.as_token() == token)
    }

    /// A stopped turn never authorizes a completion reminder or automatic input.
    #[must_use]
    pub const fn turn_stopped(self) -> bool {
        matches!(
            self,
            Self::Paused | Self::RateLimited | Self::AuthFailed | Self::TurnFailed
        )
    }

    /// Whether this phase may be reported by a wired lifecycle hook.
    ///
    /// `Absent` and `Interrupted` are daemon-owned projection states, not
    /// claims an Agent process may make about itself.
    #[must_use]
    pub const fn is_reportable(self) -> bool {
        !matches!(self, Self::Absent | Self::Sleeping | Self::Interrupted)
    }

    /// Returns the phase usagi wires one documented hook event to, if any.
    #[must_use]
    pub fn for_hook_event(event: &str) -> Option<Self> {
        AGENT_PHASE_HOOK_EVENTS
            .into_iter()
            .find_map(|(wired, phase)| (wired == event).then_some(phase))
    }
}

// いずれも独立した設定で、enum にまとめると組み合わせが表現できなくなる。
#[allow(clippy::struct_excessive_bools)]
/// Permission derived solely from the session lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleCapabilities {
    pub can_use: bool,
    pub can_remove: bool,
    pub can_cancel: bool,
    pub can_recover: bool,
}

impl SessionLifecycle {
    #[must_use]
    pub const fn capabilities(self) -> LifecycleCapabilities {
        match self {
            Self::Creating | Self::Initializing => LifecycleCapabilities {
                can_use: false,
                can_remove: false,
                can_cancel: true,
                can_recover: false,
            },
            Self::Available => LifecycleCapabilities {
                can_use: true,
                can_remove: true,
                can_cancel: false,
                can_recover: false,
            },
            Self::Deleting => LifecycleCapabilities {
                can_use: false,
                can_remove: false,
                can_cancel: false,
                can_recover: false,
            },
            Self::Failed => LifecycleCapabilities {
                can_use: false,
                can_remove: true,
                can_cancel: false,
                can_recover: true,
            },
        }
    }
}

/// A safe, client-facing projection of a managed session's lifecycle: the
/// lifecycle state plus the failure summary a client shows for a `Failed` row.
///
/// Clients derive per-row capabilities from
/// [`lifecycle.capabilities()`](SessionLifecycle::capabilities) rather than the
/// daemon serializing [`LifecycleCapabilities`] onto the wire, so the wire
/// surface stays the lifecycle token that is already published. It is a
/// projection (not a persisted entity), so it deliberately carries no serde.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLifecycleProjection {
    pub lifecycle: SessionLifecycle,
    /// Safe typed stage for a failed row. Clients use this to distinguish a
    /// retryable removal failure from a partially-created reservation without
    /// parsing the display summary.
    pub failure_stage: Option<FailureStage>,
    pub failure_summary: Option<String>,
}

impl SessionLifecycleProjection {
    /// Per-row capabilities for this lifecycle (attach/remove/…), derived on the
    /// client from [`SessionLifecycle::capabilities`].
    #[must_use]
    pub const fn capabilities(&self) -> LifecycleCapabilities {
        self.lifecycle.capabilities()
    }
}

/// Immutable setup input captured before commands begin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupPlan {
    pub commands: Vec<String>,
}
/// Local branch namespace covered by an admitted removal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionBranchScope {
    #[default]
    SessionOnly,
    IncludeTemporary,
}

/// The checkout a removal was admitted for, independent of discard permission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRemovalTarget {
    #[default]
    Managed,
    Orphan,
}

impl SessionRemovalTarget {
    #[must_use]
    pub fn is_managed(&self) -> bool {
        matches!(self, Self::Managed)
    }
}

/// Immutable delete targets captured before deletion begins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletePlan {
    pub targets: Vec<String>,
    pub force: bool,
    /// Whether the session's branch is deleted along with its worktree.
    ///
    /// New removals delete a fully merged branch so the session name is reusable.
    /// Records written before this field existed preserve the branch.
    #[serde(default)]
    pub delete_branch: bool,
    /// Older plans cover only their original session branch targets.
    #[serde(default)]
    pub branch_scope: SessionBranchScope,
    /// Keep orphan identity when a teardown failure replaces the integrity
    /// failure, even when the checkout had no identifiable branch.
    #[serde(default, skip_serializing_if = "SessionRemovalTarget::is_managed")]
    pub target_kind: SessionRemovalTarget,
    /// Exact local branch checked out by an adopted orphan worktree.
    ///
    /// Ordinary managed sessions omit this and derive `usagi/<name>`. An
    /// orphan may have been left at the conventional session path while its
    /// actual branch has another `usagi/` name, so recovery persists the
    /// inspected branch instead of guessing from the directory name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    /// Whether branch deletion may discard unmerged commits.
    ///
    /// Daemon-owned compensation and the explicitly confirmed failed-delete
    /// recovery set this. Ordinary user removal remains on Git's safe `-d` mode.
    #[serde(default)]
    pub force_delete_branch: bool,
    /// Exact PR head GitHub reported as merged. The teardown may force-delete
    /// a squash-merged branch only when its final HEAD still equals this OID.
    ///
    /// A Multi-Repo session has one branch per repository, so this holds every
    /// proven head ([`join_merged_heads`]); a repository's branch qualifies when
    /// its HEAD is one of them ([`merged_heads`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_head_oid: Option<String>,
}

/// Separates the per-repository OIDs of [`DeletePlan::merged_head_oid`]. A
/// comma cannot occur in an object ID, and a plan holding one OID reads the
/// same as it did before plans could hold several.
const MERGED_HEAD_SEPARATOR: char = ',';

/// Encodes the branch heads of a session's repositories as one
/// [`DeletePlan::merged_head_oid`] value. No head is no value.
#[must_use]
pub fn join_merged_heads<'a>(heads: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let joined = heads
        .into_iter()
        .collect::<Vec<_>>()
        .join(&MERGED_HEAD_SEPARATOR.to_string());
    (!joined.is_empty()).then_some(joined)
}

/// The OIDs encoded by [`join_merged_heads`].
pub fn merged_heads(value: &str) -> impl Iterator<Item = &str> {
    value.split(MERGED_HEAD_SEPARATOR)
}
/// A safe failure classification, not raw worker output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Create,
    Initialize,
    Delete,
    Integrity,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub stage: FailureStage,
    pub summary: String,
}

/// One session incarnation and its lifecycle-only data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedSession {
    pub session_id: SessionId,
    /// Physical checkout incarnation.  It is minted with the session reservation
    /// and survives daemon restart; a display name is never used as its key.
    pub worktree_id: WorktreeId,
    pub name: String,
    /// Session whose authenticated Agent created this session. This is fixed at
    /// creation and is never inferred from later dispatch history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<SessionId>,
    /// Exact authenticated Agent that created this session. Together with
    /// `parent_session_id`, this distinguishes a workspace-root Agent's child
    /// from sessions created by a human control plane or another root Agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_agent_id: Option<AgentId>,
    /// Conversation that created this session, fixed at reservation. This
    /// display association survives Agent reuse and runtime history retention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_continuation: Option<AgentContinuationRef>,
    /// Root conversation whose organization owns this session. Unlike the
    /// immediate creator, this association survives removal of an ancestor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub director_continuation: Option<AgentContinuationRef>,
    /// Stable role assignment for this incarnation. Missing on legacy records
    /// and never populated implicitly during migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_id: Option<RoleId>,
    pub lifecycle: SessionLifecycle,
    pub attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<OperationId>,
    pub changed_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_plan: Option<SetupPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_plan: Option<DeletePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    /// When true, automatic daemon idle sleep (Agents) and idle close (Terminals)
    /// skip this session until keep-alive is turned off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_alive: bool,
}

impl ManagedSession {
    #[must_use]
    pub fn new_creating(name: String, operation_id: OperationId, now: DateTime<Utc>) -> Self {
        Self::new_creating_with_role(name, operation_id, now, None)
    }

    #[must_use]
    pub fn new_creating_with_role(
        name: String,
        operation_id: OperationId,
        now: DateTime<Utc>,
        role_id: Option<RoleId>,
    ) -> Self {
        Self::new_creating_with_role_and_parent(name, operation_id, now, role_id, None)
    }

    #[must_use]
    pub fn new_creating_with_role_and_parent(
        name: String,
        operation_id: OperationId,
        now: DateTime<Utc>,
        role_id: Option<RoleId>,
        parent_session_id: Option<SessionId>,
    ) -> Self {
        Self::new_creating_with_role_parent_and_creator(
            name,
            operation_id,
            now,
            role_id,
            parent_session_id,
            None,
        )
    }

    #[must_use]
    pub fn new_creating_with_role_parent_and_creator(
        name: String,
        operation_id: OperationId,
        now: DateTime<Utc>,
        role_id: Option<RoleId>,
        parent_session_id: Option<SessionId>,
        creator_agent_id: Option<AgentId>,
    ) -> Self {
        Self {
            session_id: SessionId::new(),
            worktree_id: WorktreeId::new(),
            name,
            parent_session_id,
            creator_agent_id,
            creator_continuation: None,
            director_continuation: None,
            role_id,
            lifecycle: SessionLifecycle::Creating,
            attempt: 1,
            operation_id: Some(operation_id),
            changed_at: now,
            setup_plan: None,
            delete_plan: None,
            failure: None,
            keep_alive: false,
        }
    }

    /// Adopts a checkout that predates daemon ownership without performing a
    /// worktree effect.  Its identity is minted exactly once when the daemon
    /// lifecycle store is initialized.
    #[must_use]
    pub fn adopt_available(name: String, created_at: DateTime<Utc>) -> Self {
        Self {
            session_id: SessionId::new(),
            worktree_id: WorktreeId::new(),
            name,
            parent_session_id: None,
            creator_agent_id: None,
            creator_continuation: None,
            director_continuation: None,
            role_id: None,
            lifecycle: SessionLifecycle::Available,
            attempt: 1,
            operation_id: None,
            changed_at: created_at,
            setup_plan: None,
            delete_plan: None,
            failure: None,
            keep_alive: false,
        }
    }

    /// Adopts an unmanaged checkout as a non-attachable recovery row.
    ///
    /// The daemon uses this only after finding a physical entry below the
    /// canonical session container which has no lifecycle owner. Keeping it
    /// `Failed` makes the checkout visible and removable without ever granting
    /// it an Agent scope merely because a directory exists.
    #[must_use]
    pub fn adopt_orphan(name: String, failure: Failure, created_at: DateTime<Utc>) -> Self {
        Self {
            session_id: SessionId::new(),
            worktree_id: WorktreeId::new(),
            name,
            parent_session_id: None,
            creator_agent_id: None,
            creator_continuation: None,
            director_continuation: None,
            role_id: None,
            lifecycle: SessionLifecycle::Failed,
            attempt: 1,
            operation_id: None,
            changed_at: created_at,
            setup_plan: None,
            delete_plan: None,
            failure: Some(failure),
            keep_alive: false,
        }
    }
}

/// Durable operation state. Terminal states cannot be restarted under the same ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Accepted,
    Running,
    CancelRequested,
    Succeeded,
    Failed,
    Cancelled,
    Ambiguous,
}
impl OperationStatus {
    #[must_use]
    pub const fn terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Ambiguous
        )
    }
}

/// The journal entry that makes an asynchronous effect durable and fenceable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationJournal {
    pub operation_id: OperationId,
    pub owner_daemon_generation: DaemonGeneration,
    pub status: OperationStatus,
    pub execution_attempt: u64,
    pub progress_revision: u64,
    /// Canonical action and target captured at admission for durable
    /// operation-id idempotency across connection and daemon restart.
    #[serde(default)]
    pub semantic_key: String,
}

/// All v2 lifecycle state for a workspace. `state_revision` increases on every accepted reducer event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceLifecycleState {
    pub format: String,
    pub version: LifecycleFormatVersion,
    pub workspace_id: WorkspaceId,
    pub state_revision: u64,
    pub sessions: Vec<ManagedSession>,
    pub operations: Vec<OperationJournal>,
    pub updated_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleFormatVersion {
    pub major: u16,
    pub minor: u16,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleError {
    UnsupportedFormat,
    UnsupportedVersion,
    InvalidSessionName,
    DuplicateSessionName,
    DuplicateSessionId,
    InvalidTransition,
    StaleCompletion,
    MissingSession,
    MissingOperation,
}
impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for LifecycleError {}

impl WorkspaceLifecycleState {
    /// Resolve organization membership using only durable creation facts.
    /// Older records can follow surviving parents; missing or cyclic ancestry
    /// stays unknown and never borrows a later Agent runtime's conversation.
    #[must_use]
    pub fn director_continuation(&self, session_id: SessionId) -> Option<AgentContinuationRef> {
        let mut current = session_id;
        let mut visited = std::collections::BTreeSet::new();
        while visited.insert(current) {
            let session = self
                .sessions
                .iter()
                .find(|session| session.session_id == current)?;
            if let Some(continuation) = session.director_continuation {
                return Some(continuation);
            }
            match session.parent_session_id {
                Some(parent) => current = parent,
                None => return session.creator_continuation,
            }
        }
        None
    }

    pub const FORMAT: &'static str = "usagi-workspace-lifecycle";
    pub const MAJOR: u16 = 2;
    #[must_use]
    pub fn new(workspace_id: WorkspaceId, now: DateTime<Utc>) -> Self {
        Self {
            format: Self::FORMAT.into(),
            version: LifecycleFormatVersion {
                major: Self::MAJOR,
                minor: 0,
            },
            workspace_id,
            state_revision: 0,
            sessions: vec![],
            operations: vec![],
            updated_at: now,
        }
    }
    /// # Errors
    ///
    /// Returns an error when the envelope is not the exact version this reducer understands.
    pub fn validate(&self) -> Result<(), LifecycleError> {
        if self.format != Self::FORMAT {
            return Err(LifecycleError::UnsupportedFormat);
        }
        if self.version.major != Self::MAJOR || self.version.minor != 0 {
            return Err(LifecycleError::UnsupportedVersion);
        }
        let mut names = std::collections::BTreeSet::new();
        let mut ids = std::collections::BTreeSet::new();
        for session in &self.sessions {
            validate_session_name(&session.name)?;
            if !names.insert(&session.name) {
                return Err(LifecycleError::DuplicateSessionName);
            }
            if !ids.insert(session.session_id) {
                return Err(LifecycleError::DuplicateSessionId);
            }
        }
        Ok(())
    }
    /// Repairs snapshots written by the legacy reducer that marked a failed
    /// session's operation as succeeded and detached the operation identity.
    ///
    /// The repair is deliberately fail-closed: the failed session remains
    /// unavailable, and only the operation whose canonical action/target
    /// matches the recorded failure is rewritten as a terminal failure.
    #[must_use]
    pub fn repair_legacy_failed_outcomes(&mut self, now: DateTime<Utc>) -> usize {
        let mut repaired = 0;
        for session_pos in 0..self.sessions.len() {
            let session = &self.sessions[session_pos];
            if session.lifecycle != SessionLifecycle::Failed {
                continue;
            }
            let Some(failure) = &session.failure else {
                continue;
            };
            let action = if failure.stage == FailureStage::Delete {
                "remove"
            } else {
                "create"
            };
            let semantic_key = format!("{action}:{}", session.name);
            let operation_pos = session
                .operation_id
                .and_then(|operation_id| {
                    self.operations.iter().position(|operation| {
                        operation.operation_id == operation_id
                            && operation.semantic_key == semantic_key
                            && operation.status == OperationStatus::Succeeded
                    })
                })
                .or_else(|| {
                    self.operations.iter().rposition(|operation| {
                        operation.semantic_key == semantic_key
                            && operation.status == OperationStatus::Succeeded
                    })
                });
            let Some(operation_pos) = operation_pos else {
                continue;
            };
            let operation = &mut self.operations[operation_pos];
            operation.status = OperationStatus::Failed;
            operation.progress_revision += 1;
            self.sessions[session_pos].operation_id = Some(operation.operation_id);
            repaired += 1;
        }
        if repaired != 0 {
            self.changed(now);
        }
        repaired
    }
    fn changed(&mut self, now: DateTime<Utc>) {
        self.state_revision += 1;
        self.updated_at = now;
    }
}

/// Input to the pure reducer. Only the daemon's command handler may persist its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleEvent {
    /// Adopt a physical session entry which has no durable lifecycle owner.
    AdoptOrphan {
        name: String,
        failure: Failure,
    },
    ReserveCreate {
        name: String,
        role_id: Option<RoleId>,
        parent_session_id: Option<SessionId>,
        creator_agent_id: Option<AgentId>,
        creator_continuation: Option<AgentContinuationRef>,
        operation: OperationJournal,
    },
    CreateCompleted {
        fence: CompletionFence,
        setup_plan: Option<SetupPlan>,
    },
    BeginRemove {
        session_id: SessionId,
        operation: OperationJournal,
        delete_plan: DeletePlan,
    },
    Completed {
        fence: CompletionFence,
    },
    Failed {
        fence: CompletionFence,
        failure: Failure,
    },
    ReconcileInterrupted {
        session_id: SessionId,
        operation_id: OperationId,
        stage: FailureStage,
    },
    RequestCancel {
        operation_id: OperationId,
    },
    SetKeepAlive {
        session_id: SessionId,
        keep_alive: bool,
    },
}

/// Applies one lifecycle event. A stale completion is a no-op error, never a name lookup.
///
/// # Errors
///
/// Returns an error for an invalid transition, unsupported envelope, or stale fence.
pub fn reduce(
    state: &mut WorkspaceLifecycleState,
    event: LifecycleEvent,
    now: DateTime<Utc>,
) -> Result<(), LifecycleError> {
    state.validate()?;
    match event {
        LifecycleEvent::AdoptOrphan { name, failure } => {
            validate_session_name(&name)?;
            if state.sessions.iter().any(|session| session.name == name) {
                return Err(LifecycleError::DuplicateSessionName);
            }
            state
                .sessions
                .push(ManagedSession::adopt_orphan(name, failure, now));
            state.changed(now);
            Ok(())
        }
        LifecycleEvent::ReserveCreate {
            name,
            role_id,
            parent_session_id,
            creator_agent_id,
            creator_continuation,
            operation,
        } => reserve_create(
            state,
            name,
            role_id,
            parent_session_id,
            creator_agent_id,
            creator_continuation,
            operation,
            now,
        ),
        LifecycleEvent::BeginRemove {
            session_id,
            operation,
            delete_plan,
        } => begin_remove(state, session_id, operation, delete_plan, now),
        LifecycleEvent::RequestCancel { operation_id } => {
            let op = state
                .operations
                .iter_mut()
                .find(|o| o.operation_id == operation_id)
                .ok_or(LifecycleError::MissingOperation)?;
            if op.status.terminal() {
                return Err(LifecycleError::InvalidTransition);
            }
            op.status = OperationStatus::CancelRequested;
            op.progress_revision += 1;
            state.changed(now);
            Ok(())
        }
        LifecycleEvent::CreateCompleted { fence, setup_plan } => {
            create_completed(state, &fence, setup_plan, now)
        }
        LifecycleEvent::Completed { fence } => complete(state, &fence, now),
        LifecycleEvent::Failed { fence, failure } => fail(state, &fence, failure, now),
        LifecycleEvent::ReconcileInterrupted {
            session_id,
            operation_id,
            stage,
        } => {
            let operation_pos = state
                .operations
                .iter()
                .position(|operation| operation.operation_id == operation_id);
            if operation_pos.is_some_and(|position| state.operations[position].status.terminal()) {
                return Err(LifecycleError::StaleCompletion);
            }
            let s = state
                .sessions
                .iter_mut()
                .find(|s| s.session_id == session_id && s.operation_id == Some(operation_id))
                .ok_or(LifecycleError::StaleCompletion)?;
            s.lifecycle = SessionLifecycle::Failed;
            s.failure = Some(Failure {
                stage,
                summary: "interrupted; explicit recovery required".into(),
            });
            s.changed_at = now;
            if let Some(operation_pos) = operation_pos {
                let operation = &mut state.operations[operation_pos];
                operation.status = OperationStatus::Failed;
                operation.progress_revision += 1;
            }
            state.changed(now);
            Ok(())
        }
        LifecycleEvent::SetKeepAlive {
            session_id,
            keep_alive,
        } => set_keep_alive(state, session_id, keep_alive, now),
    }
}

fn set_keep_alive(
    state: &mut WorkspaceLifecycleState,
    session_id: SessionId,
    keep_alive: bool,
    now: DateTime<Utc>,
) -> Result<(), LifecycleError> {
    let session = state
        .sessions
        .iter_mut()
        .find(|session| session.session_id == session_id)
        .ok_or(LifecycleError::MissingSession)?;
    if session.lifecycle != SessionLifecycle::Available {
        return Err(LifecycleError::InvalidTransition);
    }
    if session.keep_alive != keep_alive {
        session.keep_alive = keep_alive;
        session.changed_at = now;
        state.changed(now);
    }
    Ok(())
}

fn begin_remove(
    state: &mut WorkspaceLifecycleState,
    session_id: SessionId,
    operation: OperationJournal,
    delete_plan: DeletePlan,
    now: DateTime<Utc>,
) -> Result<(), LifecycleError> {
    let session = state
        .sessions
        .iter_mut()
        .find(|session| session.session_id == session_id)
        .ok_or(LifecycleError::MissingSession)?;
    if !matches!(
        session.lifecycle,
        SessionLifecycle::Available | SessionLifecycle::Failed
    ) {
        return Err(LifecycleError::InvalidTransition);
    }
    session.lifecycle = SessionLifecycle::Deleting;
    session.attempt += 1;
    session.operation_id = Some(operation.operation_id);
    session.delete_plan = Some(delete_plan);
    session.setup_plan = None;
    session.failure = None;
    session.changed_at = now;
    state.operations.push(operation);
    state.changed(now);
    Ok(())
}

#[allow(clippy::too_many_arguments)] // Keep the atomic reservation fields together.
fn reserve_create(
    state: &mut WorkspaceLifecycleState,
    name: String,
    role_id: Option<RoleId>,
    parent_session_id: Option<SessionId>,
    creator_agent_id: Option<AgentId>,
    creator_continuation: Option<AgentContinuationRef>,
    operation: OperationJournal,
    now: DateTime<Utc>,
) -> Result<(), LifecycleError> {
    validate_session_name(&name)?;
    if state.sessions.iter().any(|session| session.name == name) {
        return Err(LifecycleError::DuplicateSessionName);
    }
    let id = operation.operation_id;
    let mut session = ManagedSession::new_creating_with_role_parent_and_creator(
        name,
        id,
        now,
        role_id,
        parent_session_id,
        creator_agent_id,
    );
    session.creator_continuation = creator_continuation;
    session.director_continuation = match parent_session_id {
        Some(parent) => state.director_continuation(parent),
        None => creator_continuation,
    };
    state.sessions.push(session);
    state.operations.push(operation);
    state.changed(now);
    Ok(())
}

/// Maximum allowed length (in bytes/ASCII characters) of a canonical session name.
pub const MAX_SESSION_NAME_LEN: usize = 64;

/// Why a name cannot identify a managed session. The input itself stays private.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionNameError {
    Empty,
    InvalidCharacter,
    TooLong,
}

/// Validates the canonical, path-safe spelling used for every managed session.
///
/// The same predicate guards request admission, reducer events, and durable
/// snapshots. A valid name is one non-empty path component and therefore can
/// never be absolute, contain `..`, or introduce a platform separator.
///
/// # Errors
///
/// Returns the specific [`SessionNameError`] for callers providing input feedback.
pub fn validate_session_name_detailed(name: &str) -> Result<(), SessionNameError> {
    if name.is_empty() {
        return Err(SessionNameError::Empty);
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(SessionNameError::InvalidCharacter);
    }
    if name.len() > MAX_SESSION_NAME_LEN {
        return Err(SessionNameError::TooLong);
    }
    Ok(())
}

/// Apply [`validate_session_name_detailed`] with the lifecycle error contract.
///
/// # Errors
///
/// Returns [`LifecycleError::InvalidSessionName`] for a non-canonical name.
pub fn validate_session_name(name: &str) -> Result<(), LifecycleError> {
    validate_session_name_detailed(name).map_err(|_| LifecycleError::InvalidSessionName)
}

fn create_completed(
    state: &mut WorkspaceLifecycleState,
    fence: &CompletionFence,
    setup_plan: Option<SetupPlan>,
    now: DateTime<Utc>,
) -> Result<(), LifecycleError> {
    let (pos, operation_pos) = fenced_session(state, fence)?;
    if state.sessions[pos].lifecycle != SessionLifecycle::Creating {
        return Err(LifecycleError::InvalidTransition);
    }
    state.sessions[pos].lifecycle = if setup_plan.is_some() {
        SessionLifecycle::Initializing
    } else {
        SessionLifecycle::Available
    };
    state.sessions[pos].setup_plan = setup_plan;
    state.sessions[pos].changed_at = now;
    let op = &mut state.operations[operation_pos];
    op.progress_revision += 1;
    if state.sessions[pos].lifecycle == SessionLifecycle::Available {
        op.status = OperationStatus::Succeeded;
        state.sessions[pos].operation_id = None;
    }
    state.changed(now);
    Ok(())
}

fn fenced_session(
    state: &WorkspaceLifecycleState,
    fence: &CompletionFence,
) -> Result<(usize, usize), LifecycleError> {
    if fence.workspace_id != state.workspace_id || fence.expected_revision != state.state_revision {
        return Err(LifecycleError::StaleCompletion);
    }
    let operation_pos = state
        .operations
        .iter()
        .position(|o| o.operation_id == fence.operation_id)
        .ok_or(LifecycleError::StaleCompletion)?;
    let op = &state.operations[operation_pos];
    if op.owner_daemon_generation != fence.owner_daemon_generation
        || op.execution_attempt != fence.execution_attempt
        || op.status.terminal()
    {
        return Err(LifecycleError::StaleCompletion);
    }
    let session_pos = state
        .sessions
        .iter()
        .position(|s| {
            // Managed-session completions always carry a session fence; a
            // workspace-root operation never reaches this session reducer.
            fence.session_id == Some(s.session_id)
                && s.attempt == fence.lifecycle_attempt
                && s.operation_id == Some(fence.operation_id)
        })
        .ok_or(LifecycleError::StaleCompletion)?;
    Ok((session_pos, operation_pos))
}

fn complete(
    state: &mut WorkspaceLifecycleState,
    fence: &CompletionFence,
    now: DateTime<Utc>,
) -> Result<(), LifecycleError> {
    let (pos, operation_pos) = fenced_session(state, fence)?;
    match state.sessions[pos].lifecycle {
        SessionLifecycle::Initializing => {
            let session = &mut state.sessions[pos];
            session.lifecycle = SessionLifecycle::Available;
            session.operation_id = None;
            session.setup_plan = None;
            session.changed_at = now;
        }
        SessionLifecycle::Deleting => {
            // Backfill direct children of pre-field records atomically with
            // removal. Their descendants can still follow these survivors.
            let removed = state.sessions[pos].session_id;
            let continuation = state.director_continuation(removed);
            for child in &mut state.sessions {
                if child.parent_session_id == Some(removed) && child.director_continuation.is_none()
                {
                    child.director_continuation = continuation;
                }
            }
            state.sessions.remove(pos);
        }
        SessionLifecycle::Creating | SessionLifecycle::Available | SessionLifecycle::Failed => {
            return Err(LifecycleError::InvalidTransition);
        }
    }
    let operation = &mut state.operations[operation_pos];
    operation.status = OperationStatus::Succeeded;
    operation.progress_revision += 1;
    state.changed(now);
    Ok(())
}

fn fail(
    state: &mut WorkspaceLifecycleState,
    fence: &CompletionFence,
    failure: Failure,
    now: DateTime<Utc>,
) -> Result<(), LifecycleError> {
    let (pos, operation_pos) = fenced_session(state, fence)?;
    let session = &mut state.sessions[pos];
    session.lifecycle = SessionLifecycle::Failed;
    session.failure = Some(failure);
    session.changed_at = now;
    let operation = &mut state.operations[operation_pos];
    operation.status = OperationStatus::Failed;
    operation.progress_revision += 1;
    state.changed(now);
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn merged_heads_round_trip_one_oid_per_repository() {
        assert_eq!(super::join_merged_heads([]), None);
        assert_eq!(super::join_merged_heads(["abc"]).as_deref(), Some("abc"));
        let joined = super::join_merged_heads(["abc", "def"]).unwrap();
        assert_eq!(joined, "abc,def");
        assert_eq!(
            super::merged_heads(&joined).collect::<Vec<_>>(),
            ["abc", "def"]
        );
    }

    use super::*;
    use chrono::TimeZone;

    #[test]
    fn organization_resolution_uses_durable_facts_and_bounds_incomplete_ancestry() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let mut root = ManagedSession::adopt_available("root".into(), now());
        let continuation = AgentContinuationRef::new();
        root.creator_continuation = Some(continuation);
        let mut child = ManagedSession::adopt_available("child".into(), now());
        child.parent_session_id = Some(root.session_id);
        child.creator_continuation = Some(AgentContinuationRef::new());
        let child_id = child.session_id;
        state.sessions = vec![root, child];
        assert_eq!(state.director_continuation(child_id), Some(continuation));
        assert_eq!(state.director_continuation(SessionId::new()), None);
        state.sessions[0].creator_continuation = None;
        assert_eq!(state.director_continuation(child_id), None);
        state.sessions[0].parent_session_id = Some(child_id);
        assert_eq!(state.director_continuation(child_id), None);
        state.sessions[1].parent_session_id = Some(SessionId::new());
        assert_eq!(state.director_continuation(child_id), None);
        state.sessions[1].director_continuation = Some(continuation);
        assert_eq!(state.director_continuation(child_id), Some(continuation));
    }

    #[test]
    fn child_membership_is_inherited_and_preserved_when_its_parent_is_removed() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let continuation = AgentContinuationRef::new();
        let saved_continuation = AgentContinuationRef::new();
        let mut root = ManagedSession::adopt_available("root".into(), now());
        root.creator_continuation = Some(continuation);
        let root_id = root.session_id;
        let mut legacy = ManagedSession::adopt_available("legacy".into(), now());
        legacy.parent_session_id = Some(root_id);
        let legacy_id = legacy.session_id;
        let mut saved = ManagedSession::adopt_available("saved".into(), now());
        saved.parent_session_id = Some(root_id);
        saved.director_continuation = Some(saved_continuation);
        let saved_id = saved.session_id;
        let unrelated = ManagedSession::adopt_available("unrelated".into(), now());
        let unrelated_id = unrelated.session_id;
        state.sessions = vec![root, legacy, saved, unrelated];
        let immediate_creator = AgentContinuationRef::new();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "new-child".into(),
                role_id: None,
                parent_session_id: Some(root_id),
                creator_agent_id: Some(AgentId::new()),
                creator_continuation: Some(immediate_creator),
                operation: op(),
            },
            now(),
        )
        .unwrap();
        let new_child = state.sessions.last().unwrap();
        let new_child_id = new_child.session_id;
        assert_eq!(new_child.creator_continuation, Some(immediate_creator));
        assert_eq!(new_child.director_continuation, Some(continuation));
        let operation = op();
        reduce(
            &mut state,
            LifecycleEvent::BeginRemove {
                session_id: root_id,
                operation: operation.clone(),
                delete_plan: DeletePlan {
                    targets: vec!["root".into()],
                    force: false,
                    delete_branch: false,
                    branch_scope: SessionBranchScope::SessionOnly,
                    target_kind: SessionRemovalTarget::Managed,
                    branch_name: None,
                    force_delete_branch: false,
                    merged_head_oid: None,
                },
            },
            now(),
        )
        .unwrap();
        let completion = fence(&state, &state.sessions[0], &operation);
        reduce(
            &mut state,
            LifecycleEvent::Completed { fence: completion },
            now(),
        )
        .unwrap();
        assert_eq!(state.sessions.len(), 4);
        assert_eq!(state.director_continuation(root_id), None);
        assert_eq!(state.sessions[0].director_continuation, Some(continuation));
        assert_eq!(state.director_continuation(legacy_id), Some(continuation));
        assert_eq!(
            state.director_continuation(saved_id),
            Some(saved_continuation)
        );
        assert_eq!(state.director_continuation(unrelated_id), None);
        assert_eq!(
            state.director_continuation(new_child_id),
            Some(continuation)
        );
        assert_eq!(state.operations[1].status, OperationStatus::Succeeded);
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 12, 0, 0, 0).unwrap()
    }
    fn op() -> OperationJournal {
        OperationJournal {
            operation_id: OperationId::new(),
            owner_daemon_generation: DaemonGeneration::new(),
            status: OperationStatus::Running,
            execution_attempt: 1,
            progress_revision: 0,
            semantic_key: "test".into(),
        }
    }
    fn fence(
        s: &WorkspaceLifecycleState,
        session: &ManagedSession,
        op: &OperationJournal,
    ) -> CompletionFence {
        CompletionFence {
            workspace_id: s.workspace_id,
            session_id: Some(session.session_id),
            operation_id: op.operation_id,
            owner_daemon_generation: op.owner_daemon_generation,
            execution_attempt: 1,
            lifecycle_attempt: session.attempt,
            expected_revision: s.state_revision,
        }
    }
    #[test]
    fn lifecycle_axes_and_capabilities_stay_separate() {
        assert!(SessionLifecycle::Available.capabilities().can_use);
        assert_eq!(AgentPhase::Running, AgentPhase::Running);
        let adopted = ManagedSession::adopt_available("legacy".into(), now());
        assert_eq!(adopted.name, "legacy");
        assert_eq!(adopted.lifecycle, SessionLifecycle::Available);
        assert_eq!(adopted.changed_at, now());
        assert!(adopted.operation_id.is_none());
    }
    #[test]
    fn legacy_delete_plan_keeps_its_original_branch_scope() {
        let plan: DeletePlan = serde_json::from_value(serde_json::json!({
            "targets": ["review"], "force": true, "delete_branch": true, "force_delete_branch": true
        }))
        .unwrap();
        assert_eq!(plan.branch_scope, SessionBranchScope::SessionOnly);
        assert_eq!(plan.target_kind, SessionRemovalTarget::Managed);
        assert!(
            serde_json::to_value(plan)
                .unwrap()
                .get("target_kind")
                .is_none()
        );
    }

    #[test]
    fn managed_session_role_is_stable_and_legacy_json_remains_compatible() {
        let legacy = ManagedSession::adopt_available("legacy".into(), now());
        let wire = serde_json::to_value(&legacy).unwrap();
        assert!(wire.get("role_id").is_none());
        assert!(wire.get("creator_agent_id").is_none());
        assert!(wire.get("creator_continuation").is_none());
        let decoded: ManagedSession = serde_json::from_value(wire).unwrap();
        assert!(decoded.role_id.is_none());
        assert!(decoded.creator_agent_id.is_none());
        assert!(decoded.creator_continuation.is_none());

        let assigned = ManagedSession::new_creating_with_role(
            "review".into(),
            OperationId::new(),
            now(),
            Some(crate::domain::role::RoleId::new("reviewer").unwrap()),
        );
        let decoded: ManagedSession =
            serde_json::from_value(serde_json::to_value(&assigned).unwrap()).unwrap();
        assert_eq!(decoded.role_id.unwrap().as_str(), "reviewer");
    }
    #[test]
    fn agent_phase_tokens_and_wired_hook_events_stay_a_closed_vocabulary() {
        for phase in AgentPhase::ALL {
            // The token is the wire name, so one vocabulary covers the hook
            // subset, the IPC request, and the daemon phase projection.
            assert_eq!(
                serde_json::to_value(phase).unwrap(),
                serde_json::json!(phase.as_token())
            );
            assert_eq!(AgentPhase::parse_token(phase.as_token()), Some(phase));
        }
        assert_eq!(
            AgentPhase::parse_token("interrupted"),
            Some(AgentPhase::Interrupted)
        );
        assert_eq!(AgentPhase::parse_token("none"), Some(AgentPhase::Absent));
        assert_eq!(AgentPhase::parse_token(""), None);
        assert!(!AgentPhase::Absent.is_reportable());
        assert!(!AgentPhase::Interrupted.is_reportable());
        assert!(AgentPhase::Waiting.is_reportable());
        assert_eq!(
            AgentPhase::for_hook_event("SessionStart"),
            Some(AgentPhase::Ready)
        );
        assert_eq!(
            AgentPhase::for_hook_event("PreToolUse"),
            Some(AgentPhase::Running)
        );
        assert_eq!(
            AgentPhase::for_hook_event("PostToolUse"),
            Some(AgentPhase::Running)
        );
        assert_eq!(
            AgentPhase::for_hook_event("PermissionRequest"),
            Some(AgentPhase::Waiting)
        );
        assert_eq!(AGENT_PHASE_HOOK_EVENTS.len(), 10);
    }
    #[test]
    fn creation_completion_and_reverse_snapshot_are_fenced() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let operation = op();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "a".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: operation.clone(),
            },
            now(),
        )
        .unwrap();
        let session = state.sessions[0].clone();
        let valid = fence(&state, &session, &operation);
        reduce(
            &mut state,
            LifecycleEvent::CreateCompleted {
                fence: valid.clone(),
                setup_plan: None,
            },
            now(),
        )
        .unwrap();
        assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Available);
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::CreateCompleted {
                    fence: valid,
                    setup_plan: None
                },
                now()
            ),
            Err(LifecycleError::StaleCompletion)
        );
    }

    #[test]
    fn successful_initialization_clears_the_setup_plan_and_completes_creation() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let operation = op();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "configured".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: operation.clone(),
            },
            now(),
        )
        .unwrap();
        let creating = fence(&state, &state.sessions[0], &operation);
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::Completed {
                    fence: creating.clone(),
                },
                now(),
            ),
            Err(LifecycleError::InvalidTransition)
        );
        reduce(
            &mut state,
            LifecycleEvent::CreateCompleted {
                fence: creating,
                setup_plan: Some(SetupPlan {
                    commands: vec!["first".into(), "second".into()],
                }),
            },
            now(),
        )
        .unwrap();
        assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Initializing);
        let initializing = fence(&state, &state.sessions[0], &operation);

        reduce(
            &mut state,
            LifecycleEvent::Completed {
                fence: initializing,
            },
            now(),
        )
        .unwrap();

        assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Available);
        assert!(state.sessions[0].operation_id.is_none());
        assert!(state.sessions[0].setup_plan.is_none());
        assert_eq!(state.operations[0].status, OperationStatus::Succeeded);
    }
    #[test]
    fn delete_recreation_rejects_old_worker() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let create = op();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "x".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: create.clone(),
            },
            now(),
        )
        .unwrap();
        let old = state.sessions[0].clone();
        let cf = fence(&state, &old, &create);
        reduce(
            &mut state,
            LifecycleEvent::CreateCompleted {
                fence: cf,
                setup_plan: None,
            },
            now(),
        )
        .unwrap();
        let del = op();
        reduce(
            &mut state,
            LifecycleEvent::BeginRemove {
                session_id: old.session_id,
                operation: del.clone(),
                delete_plan: DeletePlan {
                    targets: vec!["x".into()],
                    force: false,
                    delete_branch: false,
                    branch_scope: SessionBranchScope::SessionOnly,
                    target_kind: SessionRemovalTarget::Managed,
                    branch_name: None,
                    force_delete_branch: false,
                    merged_head_oid: None,
                },
            },
            now(),
        )
        .unwrap();
        let df = fence(&state, &state.sessions[0].clone(), &del);
        reduce(&mut state, LifecycleEvent::Completed { fence: df }, now()).unwrap();
        let fresh = op();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "x".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: fresh,
            },
            now(),
        )
        .unwrap();
        let old_fence = fence(&state, &old, &create);
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::Failed {
                    fence: old_fence,
                    failure: Failure {
                        stage: FailureStage::Create,
                        summary: "late".into()
                    }
                },
                now()
            ),
            Err(LifecycleError::StaleCompletion)
        );
    }
    #[test]
    fn crash_does_not_replay_setup_and_unknown_format_fails_closed() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let operation = op();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "a".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: operation.clone(),
            },
            now(),
        )
        .unwrap();
        let f = fence(&state, &state.sessions[0].clone(), &operation);
        reduce(
            &mut state,
            LifecycleEvent::CreateCompleted {
                fence: f,
                setup_plan: Some(SetupPlan {
                    commands: vec!["non-idempotent".into()],
                }),
            },
            now(),
        )
        .unwrap();
        let id = state.sessions[0].session_id;
        // Legacy snapshots can retain a session's operation identity without
        // its journal row. Recovery must still fail the interrupted session.
        let mut without_journal = state.clone();
        without_journal.operations.clear();
        reduce(
            &mut without_journal,
            LifecycleEvent::ReconcileInterrupted {
                session_id: id,
                operation_id: operation.operation_id,
                stage: FailureStage::Initialize,
            },
            now(),
        )
        .unwrap();
        assert_eq!(
            without_journal.sessions[0].lifecycle,
            SessionLifecycle::Failed
        );
        assert!(without_journal.sessions[0].failure.is_some());
        assert_eq!(without_journal.operations, [] as [OperationJournal; 0]);
        reduce(
            &mut state,
            LifecycleEvent::ReconcileInterrupted {
                session_id: id,
                operation_id: operation.operation_id,
                stage: FailureStage::Initialize,
            },
            now(),
        )
        .unwrap();
        assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Failed);
        assert_eq!(state.operations[0].status, OperationStatus::Failed);
        state.format = "legacy".into();
        assert_eq!(state.validate(), Err(LifecycleError::UnsupportedFormat));
    }

    #[test]
    fn session_names_accept_ascii_components_through_64_bytes() {
        for name in ["-", "_", "--help", "Ab-09_cd", &"a".repeat(64)] {
            assert_eq!(validate_session_name(name), Ok(()));
        }
        for (name, reason) in [
            ("", SessionNameError::Empty),
            ("../x", SessionNameError::InvalidCharacter),
            ("a\\b", SessionNameError::InvalidCharacter),
            ("a b", SessionNameError::InvalidCharacter),
            ("日本語", SessionNameError::InvalidCharacter),
            (&"a".repeat(65), SessionNameError::TooLong),
        ] {
            assert_eq!(validate_session_name_detailed(name), Err(reason));
            assert_eq!(
                validate_session_name(name),
                Err(LifecycleError::InvalidSessionName)
            );
        }
    }

    #[test]
    fn lifecycle_validation_rejects_noncanonical_and_duplicate_session_names() {
        for name in [
            "",
            "/tmp/victim",
            "../victim",
            "nested/victim",
            "nested\\victim",
        ] {
            let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
            state
                .sessions
                .push(ManagedSession::adopt_available(name.into(), now()));
            assert_eq!(state.validate(), Err(LifecycleError::InvalidSessionName));
        }

        let mut duplicate = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        duplicate
            .sessions
            .push(ManagedSession::adopt_available("same".into(), now()));
        duplicate
            .sessions
            .push(ManagedSession::adopt_available("same".into(), now()));
        assert_eq!(
            duplicate.validate(),
            Err(LifecycleError::DuplicateSessionName)
        );

        let mut duplicate_id = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let first = ManagedSession::adopt_available("first".into(), now());
        let mut second = ManagedSession::adopt_available("second".into(), now());
        second.session_id = first.session_id;
        duplicate_id.sessions.extend([first, second]);
        assert_eq!(
            duplicate_id.validate(),
            Err(LifecycleError::DuplicateSessionId)
        );
    }

    #[test]
    fn orphan_adoption_is_failed_removable_and_never_attachable_by_lifecycle() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        reduce(
            &mut state,
            LifecycleEvent::AdoptOrphan {
                name: "review".into(),
                failure: Failure {
                    stage: FailureStage::Integrity,
                    summary: "branch=usagi/review, dirty=false, unmerged_commits=0".into(),
                },
            },
            now(),
        )
        .unwrap();

        let orphan = &state.sessions[0];
        assert_eq!(orphan.lifecycle, SessionLifecycle::Failed);
        assert_eq!(
            orphan.failure.as_ref().unwrap().stage,
            FailureStage::Integrity
        );
        assert!(orphan.operation_id.is_none());
        let capabilities = orphan.lifecycle.capabilities();
        assert!(!capabilities.can_use);
        assert!(capabilities.can_remove);
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::AdoptOrphan {
                    name: "review".into(),
                    failure: Failure {
                        stage: FailureStage::Integrity,
                        summary: "duplicate".into(),
                    },
                },
                now(),
            ),
            Err(LifecycleError::DuplicateSessionName)
        );
    }

    #[test]
    fn reducer_rejects_noncanonical_names_without_mutating_state() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::ReserveCreate {
                    name: "../victim".into(),
                    role_id: None,
                    parent_session_id: None,
                    creator_agent_id: None,
                    creator_continuation: None,
                    operation: op(),
                },
                now(),
            ),
            Err(LifecycleError::InvalidSessionName)
        );
        assert_eq!(state.sessions, [] as [ManagedSession; 0]);
        assert_eq!(state.operations, [] as [OperationJournal; 0]);
    }

    // 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
    #[allow(clippy::too_many_lines)]
    #[test]
    fn reducer_covers_recovery_cancel_and_transition_failures() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        assert!(SessionLifecycle::Creating.capabilities().can_cancel);
        assert!(SessionLifecycle::Initializing.capabilities().can_cancel);
        assert!(!SessionLifecycle::Deleting.capabilities().can_use);
        assert!(SessionLifecycle::Failed.capabilities().can_recover);
        let failed = SessionLifecycleProjection {
            lifecycle: SessionLifecycle::Failed,
            failure_stage: Some(FailureStage::Create),
            failure_summary: Some("create failed".into()),
        };
        assert!(!failed.capabilities().can_use);
        assert!(failed.capabilities().can_remove);
        assert_eq!(failed.failure_summary.as_deref(), Some("create failed"));
        assert_eq!(
            format!("{}", LifecycleError::MissingOperation),
            "MissingOperation"
        );
        state.version.minor = 1;
        assert_eq!(state.validate(), Err(LifecycleError::UnsupportedVersion));
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::RequestCancel {
                    operation_id: OperationId::new(),
                },
                now(),
            ),
            Err(LifecycleError::UnsupportedVersion)
        );
        state.version.minor = 0;
        let operation = op();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "a".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: operation.clone(),
            },
            now(),
        )
        .unwrap();
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::ReserveCreate {
                    name: "a".into(),
                    role_id: None,
                    parent_session_id: None,
                    creator_agent_id: None,
                    creator_continuation: None,
                    operation: op()
                },
                now()
            ),
            Err(LifecycleError::DuplicateSessionName)
        );
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::RequestCancel {
                    operation_id: OperationId::new()
                },
                now()
            ),
            Err(LifecycleError::MissingOperation)
        );
        reduce(
            &mut state,
            LifecycleEvent::RequestCancel {
                operation_id: operation.operation_id,
            },
            now(),
        )
        .unwrap();
        assert_eq!(state.operations[0].status, OperationStatus::CancelRequested);
        state.operations[0].status = OperationStatus::Succeeded;
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::RequestCancel {
                    operation_id: operation.operation_id
                },
                now()
            ),
            Err(LifecycleError::InvalidTransition)
        );
        let id = state.sessions[0].session_id;
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::BeginRemove {
                    session_id: id,
                    operation: op(),
                    delete_plan: DeletePlan {
                        targets: vec![],
                        force: false,
                        delete_branch: false,
                        branch_scope: SessionBranchScope::SessionOnly,
                        target_kind: SessionRemovalTarget::Managed,
                        branch_name: None,
                        force_delete_branch: false,
                        merged_head_oid: None,
                    }
                },
                now()
            ),
            Err(LifecycleError::InvalidTransition)
        );
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::BeginRemove {
                    session_id: SessionId::new(),
                    operation: op(),
                    delete_plan: DeletePlan {
                        targets: vec![],
                        force: false,
                        delete_branch: false,
                        branch_scope: SessionBranchScope::SessionOnly,
                        target_kind: SessionRemovalTarget::Managed,
                        branch_name: None,
                        force_delete_branch: false,
                        merged_head_oid: None,
                    }
                },
                now()
            ),
            Err(LifecycleError::MissingSession)
        );
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::ReconcileInterrupted {
                    session_id: SessionId::new(),
                    operation_id: OperationId::new(),
                    stage: FailureStage::Create,
                },
                now(),
            ),
            Err(LifecycleError::StaleCompletion)
        );

        let mut available = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let create = op();
        reduce(
            &mut available,
            LifecycleEvent::ReserveCreate {
                name: "b".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: create.clone(),
            },
            now(),
        )
        .unwrap();
        let cf = fence(&available, &available.sessions[0].clone(), &create);
        reduce(
            &mut available,
            LifecycleEvent::CreateCompleted {
                fence: cf,
                setup_plan: None,
            },
            now(),
        )
        .unwrap();
        let stale_create = available.sessions[0].clone();
        let create_again = OperationJournal {
            operation_id: OperationId::new(),
            owner_daemon_generation: DaemonGeneration::new(),
            status: OperationStatus::Running,
            execution_attempt: 1,
            progress_revision: 0,
            semantic_key: "test".into(),
        };
        available.sessions[0].operation_id = Some(create_again.operation_id);
        available.operations.push(create_again.clone());
        let invalid_create = fence(&available, &stale_create, &create_again);
        assert_eq!(
            reduce(
                &mut available,
                LifecycleEvent::CreateCompleted {
                    fence: invalid_create,
                    setup_plan: None
                },
                now()
            ),
            Err(LifecycleError::InvalidTransition)
        );
        available.sessions[0].operation_id = None;
        available.operations.pop();
        let remove = op();
        let sid = available.sessions[0].session_id;
        reduce(
            &mut available,
            LifecycleEvent::BeginRemove {
                session_id: sid,
                operation: remove.clone(),
                delete_plan: DeletePlan {
                    targets: vec![],
                    force: true,
                    delete_branch: false,
                    branch_scope: SessionBranchScope::SessionOnly,
                    target_kind: SessionRemovalTarget::Managed,
                    branch_name: None,
                    force_delete_branch: false,
                    merged_head_oid: None,
                },
            },
            now(),
        )
        .unwrap();
        let bad = fence(&available, &available.sessions[0].clone(), &remove);
        let mut bad_session = available.sessions[0].clone();
        bad_session.lifecycle = SessionLifecycle::Available;
        available.sessions[0] = bad_session;
        assert_eq!(
            reduce(
                &mut available,
                LifecycleEvent::Completed { fence: bad },
                now()
            ),
            Err(LifecycleError::InvalidTransition)
        );
        available.sessions[0].lifecycle = SessionLifecycle::Deleting;
        let ff = fence(&available, &available.sessions[0].clone(), &remove);
        reduce(
            &mut available,
            LifecycleEvent::Failed {
                fence: ff,
                failure: Failure {
                    stage: FailureStage::Delete,
                    summary: "failed".into(),
                },
            },
            now(),
        )
        .unwrap();
        assert_eq!(available.sessions[0].lifecycle, SessionLifecycle::Failed);
        assert_eq!(available.operations[1].status, OperationStatus::Failed);
        assert_eq!(
            available.sessions[0].operation_id,
            Some(remove.operation_id)
        );
    }

    #[test]
    fn legacy_failed_session_repairs_the_matching_succeeded_operation() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let create = op();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "legacy".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: create.clone(),
            },
            now(),
        )
        .unwrap();
        let create_fence = fence(&state, &state.sessions[0].clone(), &create);
        reduce(
            &mut state,
            LifecycleEvent::CreateCompleted {
                fence: create_fence,
                setup_plan: None,
            },
            now(),
        )
        .unwrap();
        let remove = OperationJournal {
            semantic_key: "remove:legacy".into(),
            ..op()
        };
        let session_id = state.sessions[0].session_id;
        reduce(
            &mut state,
            LifecycleEvent::BeginRemove {
                session_id,
                operation: remove.clone(),
                delete_plan: DeletePlan {
                    targets: vec!["legacy".into()],
                    force: false,
                    delete_branch: false,
                    branch_scope: SessionBranchScope::SessionOnly,
                    target_kind: SessionRemovalTarget::Managed,
                    branch_name: None,
                    force_delete_branch: false,
                    merged_head_oid: None,
                },
            },
            now(),
        )
        .unwrap();
        // Recreate the contradictory shape emitted before durable failures:
        // the session failed, while the matching operation said succeeded and
        // the relationship between both records was cleared.
        state.sessions[0].lifecycle = SessionLifecycle::Failed;
        state.sessions[0].failure = Some(Failure {
            stage: FailureStage::Delete,
            summary: "worktree removal failed".into(),
        });
        state.sessions[0].operation_id = None;
        state.operations[1].status = OperationStatus::Succeeded;
        let revision = state.state_revision;

        assert_eq!(state.repair_legacy_failed_outcomes(now()), 1);
        assert_eq!(state.state_revision, revision + 1);
        assert_eq!(state.operations[0].status, OperationStatus::Succeeded);
        assert_eq!(state.operations[1].status, OperationStatus::Failed);
        assert_eq!(state.sessions[0].operation_id, Some(remove.operation_id));
        assert_eq!(state.repair_legacy_failed_outcomes(now()), 0);

        let mut skipped = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        skipped
            .sessions
            .push(ManagedSession::adopt_available("available".into(), now()));
        let mut failed_without_detail = ManagedSession::adopt_available("missing".into(), now());
        failed_without_detail.lifecycle = SessionLifecycle::Failed;
        skipped.sessions.push(failed_without_detail);
        let mut failed_create = ManagedSession::adopt_available("create".into(), now());
        failed_create.lifecycle = SessionLifecycle::Failed;
        failed_create.failure = Some(Failure {
            stage: FailureStage::Create,
            summary: "failed".into(),
        });
        skipped.sessions.push(failed_create);
        assert_eq!(skipped.repair_legacy_failed_outcomes(now()), 0);
    }

    #[test]
    fn reconcile_rejects_a_terminal_operation_as_stale() {
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        let operation = op();
        reduce(
            &mut state,
            LifecycleEvent::ReserveCreate {
                name: "terminal".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: operation.clone(),
            },
            now(),
        )
        .unwrap();
        state.operations[0].status = OperationStatus::Succeeded;
        let session_id = state.sessions[0].session_id;

        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::ReconcileInterrupted {
                    session_id,
                    operation_id: operation.operation_id,
                    stage: FailureStage::Create,
                },
                now(),
            ),
            Err(LifecycleError::StaleCompletion)
        );
    }

    #[test]
    fn set_keep_alive_toggles_available_sessions_and_rejects_non_available_or_missing() {
        let t0 = now();
        let t1 = t0 + chrono::Duration::seconds(10);
        let t2 = t0 + chrono::Duration::seconds(20);
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), t0);
        let avail = ManagedSession::adopt_available("avail".into(), t0);
        let avail_id = avail.session_id;
        let creating = ManagedSession::new_creating("creating".into(), OperationId::new(), t0);
        let creating_id = creating.session_id;
        state.sessions.push(avail);
        state.sessions.push(creating);

        // Default keep_alive=false is omitted in JSON and round-trips to false.
        let json_off = serde_json::to_string(&state.sessions[0]).unwrap();
        assert!(!json_off.contains("keep_alive"));
        let decoded_off: ManagedSession = serde_json::from_str(&json_off).unwrap();
        assert!(!decoded_off.keep_alive);

        // Missing or non-available sessions fail closed.
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::SetKeepAlive {
                    session_id: SessionId::new(),
                    keep_alive: true,
                },
                t1,
            ),
            Err(LifecycleError::MissingSession)
        );
        assert_eq!(
            reduce(
                &mut state,
                LifecycleEvent::SetKeepAlive {
                    session_id: creating_id,
                    keep_alive: true,
                },
                t1,
            ),
            Err(LifecycleError::InvalidTransition)
        );

        // Toggle on -> revision advances, JSON includes keep_alive: true.
        reduce(
            &mut state,
            LifecycleEvent::SetKeepAlive {
                session_id: avail_id,
                keep_alive: true,
            },
            t1,
        )
        .unwrap();
        assert!(state.sessions[0].keep_alive);
        assert_eq!(state.state_revision, 1);
        assert_eq!(state.sessions[0].changed_at, t1);
        let json_on = serde_json::to_string(&state.sessions[0]).unwrap();
        assert!(json_on.contains("\"keep_alive\":true"));

        // Setting the same value again is an idempotent no-op without bumping revision.
        reduce(
            &mut state,
            LifecycleEvent::SetKeepAlive {
                session_id: avail_id,
                keep_alive: true,
            },
            t2,
        )
        .unwrap();
        assert_eq!(state.state_revision, 1);
        assert_eq!(state.sessions[0].changed_at, t1);

        // Toggle back off -> revision advances.
        reduce(
            &mut state,
            LifecycleEvent::SetKeepAlive {
                session_id: avail_id,
                keep_alive: false,
            },
            t2,
        )
        .unwrap();
        assert!(!state.sessions[0].keep_alive);
        assert_eq!(state.state_revision, 2);
        assert_eq!(state.sessions[0].changed_at, t2);
    }
}
