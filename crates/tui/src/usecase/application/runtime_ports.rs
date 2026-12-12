//! Runtime boundaries used by the workspace application loop.
//!
//! These contracts describe application effects and observations.  They live
//! beside the controller instead of beside rendering so infrastructure and
//! composition adapters do not depend on a presentation module merely to
//! implement IO.

use std::collections::BTreeMap;
use std::path::Path;

use usagi_core::domain::agent::{AgentWorkspaceObservation, ProviderResumeProjection};
use usagi_core::domain::id::{SessionId, UserDecisionId, WorkspaceId};
use usagi_core::domain::session::SessionRecord;
use usagi_core::domain::session_lifecycle::SessionLifecycleProjection;
use usagi_core::domain::user_decision::UserDecisionAnswer;
use usagi_core::domain::workspace::Workspace;
use usagi_core::usecase::env::EnvScope;

use super::controller::{
    BackendEvent, EnvironmentEntry, SessionBranchCatalog, SessionRoleCatalog, SessionRoleProjection,
};
use crate::usecase::overview::SessionCommand;

/// Platform-native terminal launch boundary.
pub trait ExternalTerminalPort: Send {
    /// Opens a native terminal rooted at `directory`.
    ///
    /// # Errors
    ///
    /// Returns a presentation-safe platform launch failure.
    fn open(&mut self, directory: &Path) -> Result<(), String>;
}

/// Daemon-authoritative durable decision boundary.
pub trait DecisionCommandPort: Send {
    /// Fetches pending questions and answers awaiting agent receipt.
    fn refresh(&mut self, workspace: WorkspaceId) -> BackendEvent;

    /// Submits one already validated answer.
    fn resolve(
        &mut self,
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
        answer: UserDecisionAnswer,
    ) -> BackendEvent;

    /// Discards a saved answer after explicit human confirmation.
    fn discard(&mut self, workspace: WorkspaceId, decision_id: UserDecisionId) -> BackendEvent;
}

/// Durable per-target environment boundary.
pub trait EnvironmentStorePort: Send {
    /// Reads `scope`'s bindings and inherited global bindings.
    fn load(&mut self, scope: EnvScope) -> BackendEvent;

    /// Replaces the complete stored entry set for `scope`.
    fn save(&mut self, scope: EnvScope, entries: Vec<EnvironmentEntry>) -> BackendEvent;
}

/// Best-effort desktop notification boundary.
pub trait DesktopNotificationPort {
    /// Announces a newly observed decision without making delivery required.
    fn notify(&mut self, title: &str, body: &str);
}

/// Read-only daemon lane used to observe other projects in the Garden.
pub trait GardenInventoryPort: Send {
    /// Search retained terminal output without attaching or sending input.
    /// # Errors
    /// Returns feedback when the workspace snapshot cannot be read.
    fn search_terminal_output(
        &mut self,
        _workspace: WorkspaceId,
        _query: &str,
        _session: Option<SessionId>,
    ) -> Result<usagi_core::usecase::terminal_search::WorkspaceOutputSearch, String> {
        Err("Terminal output search is unavailable".into())
    }

    /// Returns the safe Agent observation for `workspace`, with interrupted
    /// history filtered through the saved display intent and tab projection.
    /// Refresh that intent on every observation so another TUI's dismissal or
    /// explicit reopen also updates an inactive project's Garden.
    ///
    /// # Errors
    ///
    /// Returns safe feedback when the daemon is unavailable or refuses the
    /// workspace.
    fn inventory(&mut self, workspace: WorkspaceId) -> Result<AgentWorkspaceObservation, String>;

    /// Human attention across already opened workspaces, without attach or mutation.
    /// # Errors
    /// Returns safe feedback if the daemon cannot provide a complete snapshot.
    fn attention(
        &mut self,
        _workspace: WorkspaceId,
    ) -> Result<usagi_core::domain::attention::WorkspaceAttention, String> {
        Err("Workspace attention is unavailable".into())
    }
}

/// Dedicated restore-client connection lifecycle.
pub trait RestoreConnectionPort: Send {
    /// Drains the newest strictly monotonic reconnect epoch.
    fn take_reconnected_epoch(&mut self) -> Option<u64>;
}

/// Overview session commands owned by the daemon lifecycle runner.
pub trait SessionCommandPort: Send + Sync {
    /// Save a user-facing name after validating the daemon-owned incarnation.
    ///
    /// # Errors
    /// Returns a safe message when validation or persistence fails.
    fn rename(
        &self,
        _workspace: &Workspace,
        _session: SessionId,
        _name: &str,
    ) -> Result<SessionCommandResult, String> {
        Err("Session rename is unavailable.".to_owned())
    }

    /// Executes one parsed command against the selected workspace/session.
    ///
    /// # Errors
    ///
    /// Returns a safe message when the daemon cannot accept the request.
    fn execute(
        &self,
        _workspace: &Workspace,
        _selected: Option<&SessionRecord>,
        _command: SessionCommand,
    ) -> Result<SessionCommandResult, String> {
        Err("session command port is not implemented".to_owned())
    }
}

/// Safe result of one daemon-owned session command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCommandResult {
    /// Message for the Overview modal.
    pub message: String,
    /// Authoritative sidebar rows, when refreshed.
    pub sessions: Option<Vec<SessionRecord>>,
    /// Stable daemon identities aligned with `sessions`.
    pub session_ids: Option<Vec<SessionId>>,
    /// Safe provider resume state keyed by stable session identity.
    pub agent_resumes: Option<BTreeMap<SessionId, ProviderResumeProjection>>,
    /// Safe lifecycle state keyed by stable session identity.
    pub session_lifecycles: Option<BTreeMap<SessionId, SessionLifecycleProjection>>,
    /// Safe role projection keyed by stable session identity.
    pub session_roles: Option<BTreeMap<SessionId, SessionRoleProjection>>,
    /// Monotonic daemon lifecycle revision.
    pub revision: Option<u64>,
    /// Timestamp of the annotation store read with these sidebar rows.
    pub notes_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Daemon-confirmed session name created by `SessionAction::Create`, used
    /// when the client omitted a manual name (for example PR/Issue-seeded sessions).
    pub created_session: Option<String>,
    /// Daemon-authoritative sessions currently pinned with `keep_alive`.
    pub session_keep_alives: Option<std::collections::BTreeSet<SessionId>>,
    /// Highest-priority live phase across root runtimes in this workspace.
    pub root_agent_phase: Option<usagi_core::domain::session_lifecycle::AgentPhase>,
}

impl SessionCommandResult {
    /// Creates a result carrying only a user-facing message.
    #[must_use]
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            sessions: None,
            session_ids: None,
            agent_resumes: None,
            session_lifecycles: None,
            session_roles: None,
            revision: None,
            notes_updated_at: None,
            created_session: None,
            session_keep_alives: None,
            root_agent_phase: None,
        }
    }
}

/// Resident session-inventory observation lane.
pub trait SessionRefreshPort: Send {
    /// Requests an immediate out-of-cadence observation without blocking.
    fn wake(&mut self);

    /// Drains the newest completed snapshot.
    fn take(&mut self) -> Option<Result<SessionCommandResult, String>>;
}

/// Creates a fresh session command port for each workspace launch.
pub trait SessionCommandPortFactory {
    /// Builds a workspace-scoped command port.
    fn create(&mut self) -> Box<dyn SessionCommandPort>;
}

/// Read-only worktree-name scan used by the create-session collision hint.
pub trait SessionWorktreeScanPort {
    /// Returns directory names directly under `<workspace>/.usagi/sessions`.
    fn scan(&mut self, workspace: &Path) -> Vec<String>;
}

/// Worker-local Git-ref discovery for the create-session form.
///
/// Implementations are freshly created by [`SessionCatalogPort`] and may
/// outlive the workspace frame when a Git subprocess stalls. They must not
/// borrow or share workspace-resident connections or other teardown-sensitive
/// resources.
pub trait SessionBranchCatalogPort: Send {
    /// Returns branch choices and the effective default for `workspace`.
    fn branches(&self, workspace: &Path, configured_default: Option<&str>) -> SessionBranchCatalog;
}

/// Workspace-local role and Git-ref discovery for the create-session form.
///
/// The controller consumes typed catalogs while the composition adapter owns
/// filesystem and process IO. Synchronous refreshes stay on this resident port;
/// detached discovery receives a fresh, explicitly worker-local adapter.
pub trait SessionCatalogPort: Send {
    /// Returns the effective session-role choices for `workspace`.
    fn roles(&self, workspace: &Path) -> SessionRoleCatalog;

    /// Returns branch choices and the effective default for `workspace`.
    fn branches(&self, workspace: &Path, configured_default: Option<&str>) -> SessionBranchCatalog;

    /// Creates an adapter owned exclusively by one detached discovery worker.
    fn branch_worker(&self) -> Box<dyn SessionBranchCatalogPort>;
}
