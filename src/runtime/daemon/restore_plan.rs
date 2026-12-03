//! Read-only workspace restore plan IPC dispatcher.
//!
//! Combines interrupted Agent lineages, interrupted generic terminal lineages,
//! committed screen checkpoint pointers, and currently available managed
//! sessions without ever spawning or mutating any runtime.

use std::collections::BTreeSet;

use usagi_core::domain::id::{SessionId, WorkspaceId};
use usagi_core::domain::restore_plan::WorkspaceRestorePlan;
use usagi_core::domain::session_lifecycle::SessionLifecycle;
use usagi_core::infrastructure::ipc::{
    Envelope, ErrorCode, ProtocolError, RequestId, ResponseOutcome, ServerHello,
};
use usagi_daemon::usecase::restore_plan::build_workspace_restore_plan;

use super::{ConnectionWorkspace, SharedAgentRuntime, SharedTerminalRuntime, envelope};

pub(super) fn dispatch(
    agent: &SharedAgentRuntime,
    terminal: &SharedTerminalRuntime,
    bound: &ConnectionWorkspace,
    workspace: WorkspaceId,
    request_id: RequestId,
    raw: &serde_json::Value,
    hello: &ServerHello,
) -> Envelope {
    let result = if raw.get("caller_context").is_some() || raw.get("_caller_credential").is_some() {
        Err(ProtocolError::new(
            ErrorCode::PermissionDenied,
            "Workspace restore plan is human-only",
        ))
    } else {
        build_plan(agent, terminal, bound, workspace)
            .and_then(|plan| serde_json::to_value(plan).map_err(unavailable))
    };
    match result {
        Ok(body) => envelope(hello, request_id, ResponseOutcome::Ok, body),
        Err(error) => envelope(
            hello,
            request_id,
            ResponseOutcome::Error(error),
            serde_json::Value::Null,
        ),
    }
}

pub(super) fn unavailable<T>(_: T) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        "Workspace restore plan is unavailable",
    )
}

fn build_plan(
    agent: &SharedAgentRuntime,
    terminal: &SharedTerminalRuntime,
    bound: &ConnectionWorkspace,
    workspace: WorkspaceId,
) -> Result<WorkspaceRestorePlan, ProtocolError> {
    let tenant = bound.workspaces.workspace(workspace).ok_or_else(|| {
        ProtocolError::new(ErrorCode::OwnershipUnknown, "Workspace is not adopted")
    })?;
    let runtime = tenant.runtime().lock().map_err(unavailable)?;
    let available_sessions =
        available_session_ids(runtime.session_lifecycles().map_err(unavailable)?);
    drop(runtime);

    let agent_guard = agent.lock().map_err(unavailable)?;
    let agent_inventory = agent_guard.inventory(workspace);
    let agent_checkpoints = agent_guard.screen_checkpoints_in_workspace(workspace);
    drop(agent_guard);

    let terminal_guard = terminal.lock().map_err(unavailable)?;
    let generic_entries = terminal_guard.interrupted_restore_entries(workspace);
    drop(terminal_guard);

    Ok(build_workspace_restore_plan(
        workspace,
        &agent_inventory,
        &agent_checkpoints,
        &generic_entries,
        &available_sessions,
    ))
}

fn available_session_ids(
    sessions: Vec<usagi_core::infrastructure::session_snapshot::SessionListLifecycle>,
) -> BTreeSet<SessionId> {
    sessions
        .into_iter()
        .filter(|session| session.lifecycle == SessionLifecycle::Available)
        .map(|session| session.session_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use usagi_core::domain::id::{SessionId, WorktreeId};
    use usagi_core::domain::session_lifecycle::SessionLifecycle;
    use usagi_core::infrastructure::session_snapshot::SessionListLifecycle;

    use super::available_session_ids;

    #[test]
    fn available_session_ids_retains_only_available_sessions() {
        let available = SessionId::new();
        let creating = SessionId::new();
        let sessions = vec![
            SessionListLifecycle {
                session_id: available,
                worktree_id: WorktreeId::new(),
                name: "avail".to_owned(),
                parent_session_id: None,
                role_id: None,
                lifecycle: SessionLifecycle::Available,
                attempt: 1,
                operation_id: None,
                changed_at: chrono::Utc::now(),
                setup_plan: None,
                delete_plan: None,
                failure: None,
                keep_alive: false,
            },
            SessionListLifecycle {
                session_id: creating,
                worktree_id: WorktreeId::new(),
                name: "creating".to_owned(),
                parent_session_id: None,
                role_id: None,
                lifecycle: SessionLifecycle::Creating,
                attempt: 1,
                operation_id: None,
                changed_at: chrono::Utc::now(),
                setup_plan: None,
                delete_plan: None,
                failure: None,
                keep_alive: false,
            },
        ];
        let ids = available_session_ids(sessions);
        assert!(ids.contains(&available));
        assert!(!ids.contains(&creating));
    }
}
