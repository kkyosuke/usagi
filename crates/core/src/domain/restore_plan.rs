//! Workspace restore plan vocabulary for explicit post-restart recovery.
//!
//! A restore plan lists interrupted Agent and generic terminal lineages within
//! one workspace together with their exact resume targets and optional durable
//! screen checkpoint references. The projection is read-only and never starts
//! processes automatically.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::domain::agent::AgentResumeTarget;
use crate::domain::id::{
    AgentContinuationRef, SessionId, TerminalContinuationRef, TerminalRef, WorkspaceId,
};
use crate::domain::terminal_launch::{ScreenCheckpointRef, TerminalResumeTarget};

/// Whether a restore candidate represents an Agent conversation or a generic terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreItemKind {
    Agent,
    Terminal,
}

/// Public lineage identity shared across Agent and generic terminal tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum RestoreContinuationRef {
    Agent(AgentContinuationRef),
    Terminal(TerminalContinuationRef),
}

impl RestoreContinuationRef {
    /// Canonical lowercase UUID text of the underlying continuation.
    #[must_use]
    pub fn as_str(&self) -> String {
        match self {
            Self::Agent(id) => id.as_str(),
            Self::Terminal(id) => id.as_str(),
        }
    }
}

impl fmt::Display for RestoreContinuationRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}

/// Exact resume target attached to a resumable restore-plan item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreResumeTarget {
    Agent(AgentResumeTarget),
    Terminal(TerminalResumeTarget),
}

/// One candidate returned by a workspace restore plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePlanItem {
    pub kind: RestoreItemKind,
    pub workspace_id: WorkspaceId,
    /// Owning managed session; absent for a workspace-root runtime.
    pub session_id: Option<SessionId>,
    pub continuation: RestoreContinuationRef,
    pub source_terminal: TerminalRef,
    /// Safe display label (provider/profile name), never raw path or command.
    pub label: String,
    pub resumable: bool,
    /// Safe explanation when interrupted or not resumable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Exact resume target when [`Self::resumable`] is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<RestoreResumeTarget>,
    /// Opaque durable screen checkpoint reference for read-only last-screen display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_checkpoint: Option<ScreenCheckpointRef>,
}

/// Deterministic workspace-scoped projection of interrupted Agent and generic
/// terminal runtimes that can be inspected and restored explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRestorePlan {
    pub workspace_id: WorkspaceId,
    pub items: Vec<RestorePlanItem>,
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::{
        RestoreContinuationRef, RestoreItemKind, RestorePlanItem, RestoreResumeTarget,
        WorkspaceRestorePlan,
    };
    use crate::domain::agent::AgentResumeTarget;
    use crate::domain::id::{
        AgentContinuationRef, AgentResumeSourceId, AgentRuntimeId, DaemonGeneration, SessionId,
        TerminalContinuationRef, TerminalId, TerminalRef, TerminalResumeSourceId, WorkspaceId,
        WorktreeId,
    };
    use crate::domain::terminal_launch::{
        ScreenCheckpointRef, TerminalProfileId, TerminalResumeTarget,
    };

    #[test]
    fn restore_plan_types_round_trip_and_format_continuations() {
        let workspace_id = WorkspaceId::new();
        let session_id = Some(SessionId::new());
        let worktree_id = WorktreeId::new();
        let agent_cont = AgentContinuationRef::new();
        let term_cont = TerminalContinuationRef::new();
        let agent_terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id,
            session_id,
            worktree_id,
        };
        let generic_terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id,
            session_id,
            worktree_id,
        };
        let checkpoint = ScreenCheckpointRef::new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            3,
            Utc.with_ymd_and_hms(2026, 8, 19, 12, 0, 0).unwrap(),
        )
        .unwrap();

        let agent_key = RestoreContinuationRef::Agent(agent_cont);
        let term_key = RestoreContinuationRef::Terminal(term_cont);
        assert_eq!(agent_key.to_string(), agent_cont.as_str());
        assert_eq!(term_key.to_string(), term_cont.as_str());
        assert!(RestoreItemKind::Agent < RestoreItemKind::Terminal);
        assert!(agent_key < term_key);

        let plan = WorkspaceRestorePlan {
            workspace_id,
            items: vec![
                RestorePlanItem {
                    kind: RestoreItemKind::Agent,
                    workspace_id,
                    session_id,
                    continuation: agent_key,
                    source_terminal: agent_terminal.clone(),
                    label: "claude".to_owned(),
                    resumable: true,
                    reason: Some("daemon restarted".to_owned()),
                    target: Some(RestoreResumeTarget::Agent(AgentResumeTarget {
                        continuation: agent_cont,
                        source: AgentResumeSourceId::new(),
                        workspace_id,
                        session_id,
                        worktree_id,
                        runtime_id: AgentRuntimeId::new(),
                        adapter_revision: 1,
                    })),
                    screen_checkpoint: Some(checkpoint.clone()),
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id,
                    session_id: None,
                    continuation: term_key,
                    source_terminal: generic_terminal.clone(),
                    label: "login-shell".to_owned(),
                    resumable: true,
                    reason: None,
                    target: Some(RestoreResumeTarget::Terminal(TerminalResumeTarget {
                        workspace_id,
                        session_id: None,
                        worktree_id,
                        profile_id: TerminalProfileId::new("login-shell").unwrap(),
                        profile_revision: 1,
                        continuation: term_cont,
                        source_id: TerminalResumeSourceId::new(),
                        source_terminal: generic_terminal,
                    })),
                    screen_checkpoint: Some(checkpoint),
                },
            ],
        };

        let json = serde_json::to_string(&plan).unwrap();
        let decoded: WorkspaceRestorePlan = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, plan);
    }
}
