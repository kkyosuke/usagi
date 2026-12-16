//! Product-neutral agent launch vocabulary.
//!
//! This module describes a selected agent profile and the immutable intent to
//! launch it. It deliberately does not describe a CLI syntax, shell escaping,
//! PTY/IO, secrets, or provisioning. Those are adapter responsibilities.

pub mod mcp_tools;
pub mod prompt;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use chrono::{DateTime, Utc};

use crate::domain::id::{
    AgentContinuationRef, AgentId, AgentResumeSourceId, AgentRuntimeId, AgentRuntimeRef,
    OperationId, SessionId, TerminalRef, WorkspaceId, WorktreeId,
};

/// A dispatchable agent which outlives any one runtime process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub agent_id: AgentId,
    /// Session owning the agent; absent for a workspace-root agent.
    pub session_id: Option<SessionId>,
    pub runtime: AgentProfileId,
    pub model: ModelSelector,
    pub status: AgentStatus,
    pub current_run: Option<OperationId>,
}

/// The durable availability state of a dispatchable agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,
    Starting,
    Running,
    Exited,
    Failed,
}

/// Returns the status that represents the stronger session-level state.
#[must_use]
pub const fn dominant_agent_status(current: AgentStatus, candidate: AgentStatus) -> AgentStatus {
    if agent_status_rank(current) >= agent_status_rank(candidate) {
        current
    } else {
        candidate
    }
}

const fn agent_status_rank(status: AgentStatus) -> u8 {
    match status {
        AgentStatus::Running => 5,
        AgentStatus::Starting => 4,
        AgentStatus::Failed => 3,
        AgentStatus::Idle => 2,
        AgentStatus::Exited => 1,
    }
}

/// One immediate dispatch execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchRun {
    pub run_id: OperationId,
    pub agent_id: AgentId,
    pub prompt: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
}

/// The durable result state of a dispatch run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Preparing,
    Running,
    Completed,
    Failed,
    NoReport,
}

/// The caller side of a durable dispatch binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerRef {
    /// Caller's session; absent for a workspace-root caller.
    pub session_id: Option<SessionId>,
    pub agent_id: AgentId,
}

/// Daemon-observed launch origin. Credentials and provider IDs never belong in
/// this audit vocabulary; MCP callers are the authenticated public identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentLaunchSource {
    Manual,
    Mcp,
    Daemon,
    /// Legacy or unrecognized classifications carry no inferred authority.
    #[serde(other)]
    Unknown,
}

/// Trusted entry point which requested a runtime, rather than its prompt text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentLaunchEntry {
    LegacyDispatch,
    Agent,
    SessionDispatch,
    AgentHandoff,
    SessionDelegateBrief,
    SessionResume,
    IntegrationRepair,
    DaemonRestart,
    #[serde(other)]
    Unknown,
}

/// The cooperating IPC client reports its presentation surface. This is
/// diagnostic context, never authority for the daemon's launch classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentClientSurface {
    Tui,
    Cli,
    Mcp,
}

/// Connection evidence captured by the daemon when a launch is requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLaunchClient {
    pub surface: Option<AgentClientSurface>,
    pub client_id: String,
    pub connection_id: String,
    pub request_id: String,
    /// Kernel-observed socket peer, rather than a PID supplied in the request.
    pub peer_pid: u32,
}

/// Immutable audit event recorded before spawning an Agent process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLaunchOrigin {
    pub source: AgentLaunchSource,
    pub entrypoint: AgentLaunchEntry,
    pub caller: Option<CallerRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_operation_id: Option<OperationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<AgentLaunchClient>,
    pub operation_id: OperationId,
    pub at: DateTime<Utc>,
}

/// Agent creation and this runtime launch are separate facts. Reusing or
/// resuming a legacy Agent retains an unknown creation origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLaunchProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentId>,
    pub created: Option<AgentLaunchOrigin>,
    pub launched: AgentLaunchOrigin,
}

/// The worker side of a durable dispatch binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRef {
    /// Worker's session; absent for a workspace-root worker.
    pub session_id: Option<SessionId>,
    pub agent_id: AgentId,
}

/// Durable caller-to-worker routing for one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchBinding {
    pub run_id: OperationId,
    pub caller: CallerRef,
    pub worker: WorkerRef,
}

/// A structured completion payload supplied by a worker.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StructuredResult {
    /// First deliverable to open, relative to the session's artifacts directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    pub pr: Option<String>,
    #[serde(default)]
    pub commits: Vec<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
}

/// The kind of a durable inbox delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    Completed,
    Failed,
    NoReport,
}

/// A report delivered durably to one caller agent's inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxMessage {
    pub run_id: OperationId,
    pub from: WorkerRef,
    pub kind: InboxKind,
    pub summary: String,
    pub result: Option<StructuredResult>,
    pub created_at: DateTime<Utc>,
    pub read: bool,
}

/// Stable, code-defined identity of an agent profile.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct AgentProfileId(String);

impl<'de> Deserialize<'de> for AgentProfileId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl AgentProfileId {
    /// Creates a canonical profile ID.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchValidationError::InvalidProfileId`] for an empty or
    /// non-canonical identifier.
    pub fn new(value: impl Into<String>) -> Result<Self, LaunchValidationError> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if valid {
            Ok(Self(value))
        } else {
            Err(LaunchValidationError::InvalidProfileId)
        }
    }

    /// Returns the stable profile ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AgentProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A closed vocabulary of product-neutral capabilities.
///
/// This is intentionally unrelated to IPC negotiation, terminal
/// authorization, and lifecycle capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCapability {
    Resume,
    InitialPrompt,
    Headless,
    HeadlessResume,
    PhaseReporting,
    McpWiring,
    SystemPrompt,
}

/// A product-neutral launch interaction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    Interactive,
    Headless,
}

/// A code-defined static descriptor for an available agent profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub id: AgentProfileId,
    pub display_name: String,
    pub revision: u32,
    pub capabilities: BTreeSet<AgentCapability>,
    pub allowed_modes: BTreeSet<LaunchMode>,
}

impl AgentProfile {
    /// Constructs static profile metadata without executable or CLI details.
    #[must_use]
    pub fn new(
        id: AgentProfileId,
        display_name: impl Into<String>,
        revision: u32,
        capabilities: impl IntoIterator<Item = AgentCapability>,
        allowed_modes: impl IntoIterator<Item = LaunchMode>,
    ) -> Self {
        Self {
            id,
            display_name: display_name.into(),
            revision,
            capabilities: capabilities.into_iter().collect(),
            allowed_modes: allowed_modes.into_iter().collect(),
        }
    }
}

/// An adapter-opaque, syntactically validated model selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ModelSelector(String);

impl<'de> Deserialize<'de> for ModelSelector {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl ModelSelector {
    /// Creates a selector without imposing an adapter-specific allowlist.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchValidationError::InvalidModelSelector`] when `value` is
    /// empty, too long, option-like, whitespace-padded, or contains control
    /// characters.
    pub fn new(value: impl Into<String>) -> Result<Self, LaunchValidationError> {
        let value = value.into();
        if !value.is_empty()
            && value.len() <= 128
            && !value.starts_with('-')
            && value.trim() == value
            && !value.chars().any(char::is_control)
        {
            Ok(Self(value))
        } else {
            Err(LaunchValidationError::InvalidModelSelector)
        }
    }

    /// Returns the opaque selector text for an adapter.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The workspace/session/worktree incarnation to which a launch belongs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchScope {
    pub workspace_id: WorkspaceId,
    /// Owning session; absent for a workspace-root launch.
    pub session_id: Option<SessionId>,
    pub worktree_id: WorktreeId,
}

/// Provider-owned conversation identity. This is deliberately distinct from
/// usagi's [`SessionId`] and from the PTY identity carried by `TerminalRef`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ProviderSessionId(String);

impl fmt::Debug for ProviderSessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProviderSessionId([REDACTED])")
    }
}

impl<'de> Deserialize<'de> for ProviderSessionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl ProviderSessionId {
    /// Accepts one opaque provider identifier without interpreting its format.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchValidationError::InvalidProviderSessionId`] for empty,
    /// excessively large, option-like, or control-character-containing values.
    pub fn new(value: impl Into<String>) -> Result<Self, LaunchValidationError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 512
            || value.starts_with('-')
            || value.chars().any(char::is_control)
            || value.trim() != value
        {
            Err(LaunchValidationError::InvalidProviderSessionId)
        } else {
            Ok(Self(value))
        }
    }

    /// A name is not sufficient for CLIs which also accept thread names.
    #[must_use]
    pub fn is_canonical_uuid(&self) -> bool {
        uuid::Uuid::parse_str(&self.0).is_ok_and(|id| id.hyphenated().to_string() == self.0)
    }

    /// Returns the opaque provider value. Callers must treat it as sensitive
    /// metadata and avoid logs or user-facing diagnostics.
    #[must_use]
    pub fn expose_sensitive(&self) -> &str {
        &self.0
    }
}

/// Code-defined provider owning a resumable conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Claude,
    Codex,
    Agy,
}

/// Evidence by which a provider-native identity entered durable state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCaptureProvenance {
    /// A legacy Claude integration issued the ID before the process was spawned.
    DaemonIssued,
    /// A provider-owned, documented structured channel reported the ID.
    ProviderStructured,
}

/// Safe durable liveness projection for provider-native resume metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderResumeStatus {
    Active,
    Interrupted,
    Exited,
}

/// Closed, non-sensitive phase vocabulary retained with provider metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderResumePhase {
    Starting,
    Running,
    Interrupted,
    Ended,
}

/// Stable, non-sensitive explanation for provider resume availability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderResumeReason {
    ExplicitResumeAvailable,
    LiveOrOwnershipUnknown,
    ProviderMetadataUnavailable,
    AmbiguousProviderMetadata,
    IncompatibleProviderMetadata,
    SourceAlreadySuperseded,
}

/// ID-free provider resume material safe to project across IPC and into UI
/// state. `interrupted` is independent of availability: legacy records can be
/// interrupted while lacking enough metadata to resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderResumeProjection {
    pub interrupted: bool,
    pub resumable: bool,
    pub reason: ProviderResumeReason,
}

/// Client-safe exact source for one provider conversation resume.
///
/// Every field is daemon-issued or already part of the public scope vocabulary.
/// Provider-native IDs, paths, argv, environment, and transcripts never enter
/// this target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentResumeTarget {
    pub continuation: AgentContinuationRef,
    pub source: AgentResumeSourceId,
    pub workspace_id: WorkspaceId,
    /// Owning managed session; absent for a workspace-root Agent.
    pub session_id: Option<SessionId>,
    pub worktree_id: WorktreeId,
    /// Incarnation fence for the interrupted runtime represented by `source`.
    pub runtime_id: AgentRuntimeId,
    pub adapter_revision: u32,
}

/// Safe availability of one exact interrupted runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentResumableInventoryItem {
    pub runtime_id: AgentRuntimeId,
    /// Absent only for a legacy record predating daemon-issued lineage IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<AgentResumeTarget>,
    pub available: bool,
    pub reason: ProviderResumeReason,
    /// Code-defined provider owning the retained conversation. It is display
    /// vocabulary only and is absent when no provider metadata was retained;
    /// the provider-native ID never accompanies it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    /// Last durable non-sensitive phase, when one was retained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_known_phase: Option<ProviderResumePhase>,
}

/// Safe state of one durable Agent runtime in workspace-wide inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntimeInventoryState {
    Reserved,
    Live,
    Sleeping,
    Interrupted,
    Exited,
    Reclaimed,
    Unavailable,
}

/// Evidence from one live runtime. Absence before a first hook or MCP claim
/// means unobserved, never a provider failure. No native IDs cross IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIntegration {
    pub hook_observed: bool,
    pub mcp_observed: bool,
    pub resume: ResumeEvidence,
}

/// A captured reference alone may still fail the managed restart fences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeEvidence {
    Unobserved,
    Captured,
    Ready,
}

/// Aggregates only the running and reserved Agents in one workspace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIntegrationCounts {
    pub live: usize,
    pub hooks: usize,
    pub mcp: usize,
    pub captured: usize,
    pub ready: usize,
}

/// Public Agent runtime projection. It contains complete resource fences but no
/// provider-native identity or process provision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRuntimeInventoryItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<AgentIntegration>,
    /// Last live lifecycle report for this exact runtime. Absent for older
    /// daemons, unobserved hooks and processes which are no longer live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_phase: Option<crate::domain::session_lifecycle::AgentPhase>,
    pub runtime: AgentRuntimeRef,
    /// Known durable operation, independent of optional legacy launch audit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<OperationId>,
    /// Exact Agent identity from a retained binding or launch audit, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentId>,
    pub continuation: AgentContinuationRef,
    pub state: AgentRuntimeInventoryState,
    /// Exact source from which this runtime was resumed, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<AgentResumeSourceId>,
    /// Missing on older records; absence must not be inferred as manual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_provenance: Option<AgentLaunchProvenance>,
}

/// Deterministic workspace-wide inventory for root and managed-session Agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInventory {
    pub workspace_id: WorkspaceId,
    pub runtimes: Vec<AgentRuntimeInventoryItem>,
    pub resumable: Vec<AgentResumableInventoryItem>,
}

/// Cross-project observation used by read-only process-level views. Runtime
/// inventory supplies per-process detail while dispatch status supplies the
/// daemon-authoritative terminal state for each managed session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWorkspaceObservation {
    pub inventory: AgentInventory,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_statuses: BTreeMap<SessionId, AgentStatus>,
}

/// Integration revision expected by the invoking `usagi` binary for one
/// code-defined Agent profile. This is public, non-sensitive repair vocabulary;
/// it never contains rendered hooks, MCP configuration, argv, or environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIntegrationRevision {
    pub profile_id: AgentProfileId,
    pub revision: u32,
}

/// One Agent whose launch-time hook/MCP integration differs from the invoking
/// binary. The daemon projects only safe identities and lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutdatedAgentRuntime {
    pub runtime: AgentRuntimeRef,
    pub continuation: Option<AgentContinuationRef>,
    pub profile_id: AgentProfileId,
    pub actual_revision: u32,
    pub expected_revision: u32,
    pub state: AgentRuntimeInventoryState,
    pub phase: crate::domain::session_lifecycle::AgentPhase,
    /// Whether this exact source already has sufficient provider metadata to
    /// survive a stop and revision-migrating resume.
    pub resume_available: bool,
}

/// Deterministic diagnosis of launch-time Agent integrations in one workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIntegrationDiagnosis {
    pub workspace_id: WorkspaceId,
    pub outdated: Vec<OutdatedAgentRuntime>,
    /// Claimed daemon-provisioned MCP child slots belonging to `outdated`.
    pub outdated_mcp_children: usize,
    /// All daemon-provisioned MCP caller credentials held by this daemon.
    ///
    /// `None` means the serving daemon predates this diagnostic field. A newer
    /// client must treat that as unknown rather than assuming that no live
    /// caller would lose its control authority during daemon replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisioned_mcp_callers: Option<usize>,
}

/// One live Agent selected for a daemon restart and its exact continuation.
///
/// The provider-native conversation identity remains daemon-private. The
/// public target is sufficient to fence one post-restart resume without
/// allowing a caller to guess a different conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonRestartAgent {
    pub runtime: AgentRuntimeRef,
    pub target: AgentResumeTarget,
    pub profile_id: AgentProfileId,
    pub expected_revision: u32,
    pub phase: crate::domain::session_lifecycle::AgentPhase,
}

/// Effect-free plan for restarting every live Agent around one daemon handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonRestartAgentPlan {
    pub agents: Vec<DaemonRestartAgent>,
}

/// Explicit source-to-replacement relation returned by a successful resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentResumeRelation {
    pub source: AgentResumeSourceId,
    pub replacement_runtime: AgentRuntimeId,
    pub replacement_terminal: TerminalRef,
}

/// Minimum durable metadata needed to start a new provider process which
/// resumes the same conversation. It never authorizes attachment to an old
/// PTY; the containing runtime record supplies that separate incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderResumeRef {
    pub provider: ProviderKind,
    pub native_session_id: ProviderSessionId,
    pub adapter_revision: u32,
    pub scope: LaunchScope,
    pub provenance: ProviderCaptureProvenance,
    pub last_known_status: ProviderResumeStatus,
    /// Product-neutral, non-sensitive phase vocabulary only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_known_phase: Option<ProviderResumePhase>,
}

/// Immutable, pre-resolution launch intent. It contains no rendered command,
/// adapter-private configuration, or secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRequest {
    pub profile_id: AgentProfileId,
    pub mode: LaunchMode,
    pub model: Option<ModelSelector>,
    pub resume: bool,
    /// Present only when this process has a validated provider-native identity.
    /// Old snapshots omit it and therefore fail closed for explicit resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_resume: Option<ProviderResumeRef>,
    pub initial_prompt: Option<String>,
    pub scope: LaunchScope,
    pub required_capabilities: BTreeSet<AgentCapability>,
}

impl LaunchRequest {
    /// Returns all capabilities implied by this request and explicitly needed
    /// by the caller.
    #[must_use]
    pub fn required_capabilities(&self) -> BTreeSet<AgentCapability> {
        let mut required = self.required_capabilities.clone();
        if self.resume {
            required.insert(AgentCapability::Resume);
        }
        if self.initial_prompt.is_some() {
            required.insert(AgentCapability::InitialPrompt);
        }
        if self.mode == LaunchMode::Headless {
            required.insert(AgentCapability::Headless);
            if self.resume {
                required.insert(AgentCapability::HeadlessResume);
            }
        }
        required
    }
}

/// A public environment-variable name. A plan stores only this allowlist, not
/// values; adapters inject any values after durable resolution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct EnvironmentVariableName(String);

impl<'de> Deserialize<'de> for EnvironmentVariableName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl EnvironmentVariableName {
    /// Creates a portable environment variable name.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchValidationError::InvalidEnvironmentVariableName`] for
    /// invalid names.
    pub fn new(value: impl Into<String>) -> Result<Self, LaunchValidationError> {
        let value = value.into();
        let mut chars = value.bytes();
        let valid = chars
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            && chars.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if valid {
            Ok(Self(value))
        } else {
            Err(LaunchValidationError::InvalidEnvironmentVariableName)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A shell-neutral process launch plan, rendered once by an adapter.
///
/// `argv` is an argument vector, never a shell command string. Its values must
/// be public metadata: secret injection happens outside this core contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchPlan {
    pub profile_id: AgentProfileId,
    pub profile_revision: u32,
    pub program: String,
    pub argv: Vec<String>,
    pub environment_allowlist: BTreeSet<EnvironmentVariableName>,
    pub working_directory: PathBuf,
}

impl LaunchPlan {
    /// Constructs a shell-neutral, non-secret plan.
    ///
    /// # Errors
    ///
    /// Returns a typed error for empty fields, NULs, or secret-like argument
    /// values. Adapters must pass secret values through provisioning, not here.
    pub fn new(
        profile_id: AgentProfileId,
        profile_revision: u32,
        program: impl Into<String>,
        argv: Vec<String>,
        environment_allowlist: impl IntoIterator<Item = EnvironmentVariableName>,
        working_directory: PathBuf,
    ) -> Result<Self, LaunchValidationError> {
        let plan = Self {
            profile_id,
            profile_revision,
            program: program.into(),
            argv,
            environment_allowlist: environment_allowlist.into_iter().collect(),
            working_directory,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// Revalidates every caller- or disk-supplied field of a launch plan.
    ///
    /// # Errors
    ///
    /// Returns a typed error for empty fields, NULs, or secret-like argument
    /// values.
    pub fn validate(&self) -> Result<(), LaunchValidationError> {
        if self.program.is_empty() || self.program.contains('\0') {
            return Err(LaunchValidationError::InvalidProgram);
        }
        if self.working_directory.as_os_str().is_empty() {
            return Err(LaunchValidationError::InvalidWorkingDirectory);
        }
        if self.argv.iter().any(|argument| {
            argument.is_empty() || argument.contains('\0') || contains_secret_marker(argument)
        }) {
            return Err(LaunchValidationError::InvalidArgumentVector);
        }
        Ok(())
    }
}

fn contains_secret_marker(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    ["secret=", "token=", "password=", "api_key=", "api-key="]
        .iter()
        .any(|marker| value.contains(marker))
}

/// A durable, serializable resolved launch boundary. It contains immutable
/// intent and a non-secret plan snapshot, never adapter private configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableLaunchSnapshot {
    pub schema_version: u16,
    pub request: LaunchRequest,
    pub plan: LaunchPlan,
}

impl DurableLaunchSnapshot {
    pub const SCHEMA_VERSION: u16 = 1;

    /// Creates the current-version durable snapshot after validation.
    #[must_use]
    pub fn new(request: LaunchRequest, plan: LaunchPlan) -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            request,
            plan,
        }
    }
}

/// Typed reasons a request or launch boundary is rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchValidationError {
    InvalidProfileId,
    InvalidModelSelector,
    InvalidEnvironmentVariableName,
    InvalidProgram,
    InvalidArgumentVector,
    InvalidWorkingDirectory,
    InvalidProviderSessionId,
    ProviderResumeMismatch,
    EmptyPrompt,
    UnknownProfile { profile_id: AgentProfileId },
    UnsupportedMode { mode: LaunchMode },
    UnsupportedCapability { capability: AgentCapability },
    SnapshotSchemaMismatch { expected: u16, actual: u16 },
    ProfileRevisionMismatch { expected: u32, actual: u32 },
    PlanProvenanceMismatch,
}

impl fmt::Display for LaunchValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProfileId => f.write_str("invalid agent profile ID"),
            Self::InvalidModelSelector => f.write_str("invalid model selector"),
            Self::InvalidEnvironmentVariableName => {
                f.write_str("invalid environment variable name")
            }
            Self::InvalidProgram => f.write_str("invalid launch program"),
            Self::InvalidArgumentVector => f.write_str("invalid or secret launch argument"),
            Self::InvalidWorkingDirectory => f.write_str("invalid launch working directory"),
            Self::InvalidProviderSessionId => f.write_str("invalid provider session ID"),
            Self::ProviderResumeMismatch => {
                f.write_str("provider resume metadata does not match the launch")
            }
            Self::EmptyPrompt => f.write_str("initial prompt must not be empty"),
            Self::UnknownProfile { profile_id } => write!(f, "unknown agent profile: {profile_id}"),
            Self::UnsupportedMode { mode } => write!(f, "unsupported launch mode: {mode:?}"),
            Self::UnsupportedCapability { capability } => {
                write!(f, "unsupported agent capability: {capability:?}")
            }
            Self::SnapshotSchemaMismatch { expected, actual } => {
                write!(
                    f,
                    "launch snapshot schema mismatch: expected {expected}, got {actual}"
                )
            }
            Self::ProfileRevisionMismatch { expected, actual } => {
                write!(
                    f,
                    "agent profile revision mismatch: expected {expected}, got {actual}"
                )
            }
            Self::PlanProvenanceMismatch => {
                f.write_str("launch plan does not match request provenance")
            }
        }
    }
}

impl std::error::Error for LaunchValidationError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_integration_diagnosis_keeps_mcp_claims_unknown() {
        let workspace = WorkspaceId::new();
        let diagnosis: AgentIntegrationDiagnosis = serde_json::from_value(serde_json::json!({
            "workspace_id": workspace,
            "outdated": [],
            "outdated_mcp_children": 0,
        }))
        .unwrap();

        assert_eq!(diagnosis.workspace_id, workspace);
        assert_eq!(diagnosis.provisioned_mcp_callers, None);
    }

    #[test]
    fn only_canonical_provider_uuids_are_distinct_from_thread_names() {
        for (value, canonical) in [
            ("019a34d2-874a-73d3-a80e-1bea518dc64e", true),
            ("019A34D2-874A-73D3-A80E-1BEA518DC64E", false),
            ("019a34d2874a73d3a80e1bea518dc64e", false),
            ("thread-name", false),
        ] {
            assert_eq!(
                ProviderSessionId::new(value).unwrap().is_canonical_uuid(),
                canonical,
            );
        }
    }

    #[test]
    fn constructors_reject_invalid_public_values() {
        assert_eq!(
            AgentProfileId::new("Claude"),
            Err(LaunchValidationError::InvalidProfileId)
        );
        assert_eq!(
            AgentProfileId::new(String::from("Claude")),
            Err(LaunchValidationError::InvalidProfileId)
        );
        assert_eq!(
            AgentProfileId::new(String::from("test")).unwrap().as_str(),
            "test"
        );
        assert_eq!(
            ModelSelector::new(""),
            Err(LaunchValidationError::InvalidModelSelector)
        );
        assert_eq!(
            EnvironmentVariableName::new("9BAD"),
            Err(LaunchValidationError::InvalidEnvironmentVariableName)
        );
        assert_eq!(
            EnvironmentVariableName::new("A-B"),
            Err(LaunchValidationError::InvalidEnvironmentVariableName)
        );
        assert_eq!(
            EnvironmentVariableName::new(String::from("A-B")),
            Err(LaunchValidationError::InvalidEnvironmentVariableName)
        );
        assert_eq!(
            EnvironmentVariableName::new(String::from("TEST")),
            Ok(EnvironmentVariableName::new("TEST").unwrap())
        );
        assert_eq!(
            EnvironmentVariableName::new("TERM").unwrap().as_str(),
            "TERM"
        );
        assert_eq!(
            ProviderSessionId::new(" provider-id"),
            Err(LaunchValidationError::InvalidProviderSessionId)
        );
        assert_eq!(
            ProviderSessionId::new("--last"),
            Err(LaunchValidationError::InvalidProviderSessionId)
        );
        let provider_id = ProviderSessionId::new("provider-id").unwrap();
        assert_eq!(provider_id.expose_sensitive(), "provider-id");
        assert_eq!(format!("{provider_id:?}"), "ProviderSessionId([REDACTED])");
        assert!(serde_json::from_str::<ProviderSessionId>("\"bad\\nvalue\"").is_err());
        assert_eq!(
            LaunchPlan::new(
                AgentProfileId::new("test").unwrap(),
                1,
                "agent",
                vec!["token=hidden".into()],
                [],
                PathBuf::from("."),
            ),
            Err(LaunchValidationError::InvalidArgumentVector)
        );
        assert!(
            LaunchPlan::new(
                AgentProfileId::new("test").unwrap(),
                1,
                "agent",
                vec![],
                [],
                PathBuf::from("."),
            )
            .is_ok()
        );
    }

    #[test]
    fn request_derives_capabilities_from_its_intent() {
        let request = LaunchRequest {
            profile_id: AgentProfileId::new("test").unwrap(),
            mode: LaunchMode::Headless,
            model: None,
            resume: true,
            provider_resume: None,
            initial_prompt: Some("continue".into()),
            scope: LaunchScope {
                workspace_id: WorkspaceId::new(),
                session_id: Some(SessionId::new()),
                worktree_id: WorktreeId::new(),
            },
            required_capabilities: [AgentCapability::McpWiring].into_iter().collect(),
        };
        assert_eq!(
            request.required_capabilities(),
            [
                AgentCapability::Resume,
                AgentCapability::InitialPrompt,
                AgentCapability::Headless,
                AgentCapability::HeadlessResume,
                AgentCapability::McpWiring
            ]
            .into_iter()
            .collect()
        );
        let no_optional_capabilities = LaunchRequest {
            resume: false,
            initial_prompt: None,
            mode: LaunchMode::Interactive,
            ..request
        };
        assert_eq!(no_optional_capabilities.required_capabilities().len(), 1);
    }

    #[test]
    fn public_values_and_all_validation_errors_are_displayable() {
        let profile_id = AgentProfileId::new("test").unwrap();
        assert_eq!(profile_id.as_str(), "test");
        assert_eq!(profile_id.to_string(), "test");
        assert_eq!(
            serde_json::to_string(&AgentCapability::SystemPrompt).unwrap(),
            "\"system_prompt\""
        );
        assert_eq!(
            ModelSelector::new("adapter/model").unwrap().as_str(),
            "adapter/model"
        );
        assert_eq!(
            LaunchPlan::new(profile_id.clone(), 1, "", vec![], [], PathBuf::from("."),),
            Err(LaunchValidationError::InvalidProgram)
        );
        assert_eq!(
            LaunchPlan::new(profile_id.clone(), 1, "agent", vec![], [], PathBuf::new()),
            Err(LaunchValidationError::InvalidWorkingDirectory)
        );
        let errors = [
            LaunchValidationError::InvalidProfileId,
            LaunchValidationError::InvalidModelSelector,
            LaunchValidationError::InvalidEnvironmentVariableName,
            LaunchValidationError::InvalidProgram,
            LaunchValidationError::InvalidArgumentVector,
            LaunchValidationError::InvalidWorkingDirectory,
            LaunchValidationError::InvalidProviderSessionId,
            LaunchValidationError::ProviderResumeMismatch,
            LaunchValidationError::EmptyPrompt,
            LaunchValidationError::UnknownProfile { profile_id },
            LaunchValidationError::UnsupportedMode {
                mode: LaunchMode::Interactive,
            },
            LaunchValidationError::UnsupportedCapability {
                capability: AgentCapability::PhaseReporting,
            },
            LaunchValidationError::SnapshotSchemaMismatch {
                expected: 1,
                actual: 2,
            },
            LaunchValidationError::ProfileRevisionMismatch {
                expected: 1,
                actual: 2,
            },
            LaunchValidationError::PlanProvenanceMismatch,
        ];
        assert!(errors.iter().all(|error| !error.to_string().is_empty()));
    }

    #[test]
    fn dispatch_domain_values_round_trip_through_json() {
        let session_id = SessionId::new();
        let agent_id = AgentId::new();
        let run_id = OperationId::new();
        let worker = WorkerRef {
            session_id: Some(session_id),
            agent_id,
        };
        let agent = Agent {
            agent_id,
            session_id: Some(session_id),
            runtime: AgentProfileId::new("codex").unwrap(),
            model: ModelSelector::new("gpt-5").unwrap(),
            status: AgentStatus::Running,
            current_run: Some(run_id),
        };
        let run = DispatchRun {
            run_id,
            agent_id,
            prompt: "implement #321".into(),
            started_at: chrono::Utc::now(),
            ended_at: None,
            status: RunStatus::Running,
        };
        let binding = DispatchBinding {
            run_id,
            caller: CallerRef {
                session_id: Some(session_id),
                agent_id,
            },
            worker: worker.clone(),
        };
        let message = InboxMessage {
            run_id,
            from: worker,
            kind: InboxKind::Completed,
            summary: "done".into(),
            result: Some(StructuredResult {
                artifact: None,
                pr: Some("#321".into()),
                commits: vec!["abc".into()],
                changed_files: vec!["crates/core/src/domain/agent/mod.rs".into()],
                verification: Some("cargo test".into()),
            }),
            created_at: chrono::Utc::now(),
            read: false,
        };
        let agent_json = serde_json::to_string(&agent).unwrap();
        assert_eq!(serde_json::from_str::<Agent>(&agent_json).unwrap(), agent);
        let run_json = serde_json::to_string(&run).unwrap();
        assert_eq!(serde_json::from_str::<DispatchRun>(&run_json).unwrap(), run);
        let binding_json = serde_json::to_string(&binding).unwrap();
        assert_eq!(
            serde_json::from_str::<DispatchBinding>(&binding_json).unwrap(),
            binding
        );
        let message_json = serde_json::to_string(&message).unwrap();
        assert_eq!(
            serde_json::from_str::<InboxMessage>(&message_json).unwrap(),
            message
        );
        for status in [
            AgentStatus::Idle,
            AgentStatus::Running,
            AgentStatus::Exited,
            AgentStatus::Failed,
        ] {
            assert_eq!(
                serde_json::from_str::<AgentStatus>(&serde_json::to_string(&status).unwrap())
                    .unwrap(),
                status
            );
        }
        for status in [
            RunStatus::Running,
            RunStatus::Completed,
            RunStatus::Failed,
            RunStatus::NoReport,
        ] {
            assert_eq!(
                serde_json::from_str::<RunStatus>(&serde_json::to_string(&status).unwrap())
                    .unwrap(),
                status
            );
        }
        for kind in [InboxKind::Completed, InboxKind::Failed, InboxKind::NoReport] {
            assert_eq!(
                serde_json::from_str::<InboxKind>(&serde_json::to_string(&kind).unwrap()).unwrap(),
                kind
            );
        }
    }

    #[test]
    fn partial_structured_results_default_only_omitted_collections() {
        for payload in [
            serde_json::json!({}),
            serde_json::json!({"verification": "cargo test"}),
            serde_json::json!({"pr": "#321"}),
            serde_json::json!({"commits": ["abc"]}),
            serde_json::json!({"changed_files": ["fixture.rs"]}),
        ] {
            let result: StructuredResult = serde_json::from_value(payload.clone()).unwrap();
            assert_eq!(
                result.commits,
                if payload.get("commits").is_some() {
                    vec!["abc"]
                } else {
                    vec![]
                }
            );
            assert_eq!(
                result.changed_files,
                if payload.get("changed_files").is_some() {
                    vec!["fixture.rs"]
                } else {
                    vec![]
                }
            );
            assert_eq!(result.pr.as_deref(), payload["pr"].as_str());
            assert_eq!(
                result.verification.as_deref(),
                payload["verification"].as_str()
            );
        }
        for invalid in [
            serde_json::json!({"commits": null}),
            serde_json::json!({"changed_files": "fixture.rs"}),
            serde_json::json!({"commits": [123]}),
        ] {
            assert!(serde_json::from_value::<StructuredResult>(invalid).is_err());
        }
    }

    #[test]
    fn session_agent_status_is_order_independent_and_prefers_live_work() {
        let ordered = [
            AgentStatus::Exited,
            AgentStatus::Idle,
            AgentStatus::Failed,
            AgentStatus::Starting,
            AgentStatus::Running,
        ];
        let reversed = ordered.into_iter().rev();
        assert_eq!(
            ordered.into_iter().reduce(dominant_agent_status),
            Some(AgentStatus::Running)
        );
        assert_eq!(
            reversed.reduce(dominant_agent_status),
            Some(AgentStatus::Running)
        );
        assert_eq!(
            [AgentStatus::Exited, AgentStatus::Idle, AgentStatus::Failed]
                .into_iter()
                .reduce(dominant_agent_status),
            Some(AgentStatus::Failed)
        );
    }

    #[test]
    fn domain_identifiers_and_model_selectors_enforce_invariants_on_deserialize() {
        assert_eq!(
            serde_json::from_str::<AgentProfileId>("\"claude-code\"")
                .unwrap()
                .as_str(),
            "claude-code"
        );
        for bad in ["\"\"", "\"UPPER\"", "\"bad space\""] {
            assert!(serde_json::from_str::<AgentProfileId>(bad).is_err());
        }

        assert_eq!(
            serde_json::from_str::<ModelSelector>("\"gpt-5-codex\"")
                .unwrap()
                .as_str(),
            "gpt-5-codex"
        );
        for bad in ["\"\"", "\"-o=evil\"", "\" padded \"", "\"bad\\nmodel\""] {
            assert!(serde_json::from_str::<ModelSelector>(bad).is_err());
        }
        assert_eq!(
            ModelSelector::new("--dangerously-skip-permissions"),
            Err(LaunchValidationError::InvalidModelSelector)
        );

        assert_eq!(
            serde_json::from_str::<EnvironmentVariableName>("\"OPENAI_API_KEY\"")
                .unwrap()
                .as_str(),
            "OPENAI_API_KEY"
        );
        for bad in ["\"\"", "\"1BAD\"", "\"BAD-NAME\""] {
            assert!(serde_json::from_str::<EnvironmentVariableName>(bad).is_err());
        }
    }
}
