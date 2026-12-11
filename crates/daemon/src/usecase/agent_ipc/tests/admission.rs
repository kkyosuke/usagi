//! admission の振る舞いを固定するテスト。

use super::*;

#[test]
fn saturated_launch_sleeps_the_oldest_completed_resumable_agent() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = scope();
    let generation = DaemonGeneration::new();
    let mut agent = AgentRuntime::new(
        generation,
        claude_registry(),
        Store::default(),
        Journal::default(),
        Pty {
            terminate_success: true,
            ..Pty::default()
        },
        AgentProfileId::new("claude").unwrap(),
        Geometry { cols: 80, rows: 24 },
    );
    // A one-slot fixture exercises the shipping 16-slot policy without
    // launching sixteen identical test processes.
    let mut one_slot = RuntimeCoordinator::new(1, 64 * 1024, 64);
    one_slot.activate_generation(generation).unwrap();
    agent.coordinator = one_slot;
    let first = agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: None,
                model: None,
            },
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap();
    let first_runtime = agent
        .coordinator
        .runtime_for_terminal(&first.terminal)
        .unwrap();
    agent
        .reported_phases
        .insert(first_runtime.agent_runtime_id, AgentPhase::Ended);

    let second = agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: None,
                model: None,
            },
            &FakeScope(Ok(resolved)),
        )
        .unwrap();

    let records = agent.coordinator.snapshot().records;
    assert_eq!(agent.concurrency().in_use, 1);
    assert!(records.iter().any(|record| {
        record.runtime.terminal == first.terminal
            && record.state == crate::usecase::runtime::RuntimeState::Sleeping
    }));
    assert!(records.iter().any(|record| {
        record.runtime.terminal == second.terminal
            && record.state == crate::usecase::runtime::RuntimeState::Running
    }));
    assert_eq!(agent.session_phase(session), AgentPhase::Running);
    assert!(agent.inventory(workspace).runtimes.iter().any(|runtime| {
        runtime.runtime.terminal == first.terminal
            && runtime.state == AgentRuntimeInventoryState::Sleeping
    }));
}

#[test]
fn integration_diagnosis_admits_only_resumable_or_ownership_unknown_states() {
    use crate::usecase::runtime::{ReconcileState, RuntimeState};

    for state in [
        RuntimeState::Reserved,
        RuntimeState::Running,
        RuntimeState::Exited,
        RuntimeState::Interrupted,
        RuntimeState::ReconcileRequired(ReconcileState::IdentityUnknown),
    ] {
        assert!(integration_diagnosable_state(state));
    }
    for state in [
        RuntimeState::Reclaimed,
        RuntimeState::SpawnFailed,
        RuntimeState::ReconcileRequired(ReconcileState::SpawnAmbiguous),
        RuntimeState::ReconcileRequired(ReconcileState::OrphanRunning),
    ] {
        assert!(!integration_diagnosable_state(state));
    }
}

struct SplitScope {
    workspace_root: PathBuf,
    session_dir: PathBuf,
    worktree_id: WorktreeId,
}

impl SessionScopeResolver for SplitScope {
    fn resolve_available_scope(
        &self,
        _workspace: WorkspaceId,
        session: Option<SessionId>,
    ) -> Result<ResolvedAgentScope, ScopeResolveError> {
        Ok(ResolvedAgentScope {
            worktree_id: self.worktree_id,
            working_directory: if session.is_some() {
                self.session_dir.clone()
            } else {
                self.workspace_root.clone()
            },
        })
    }
}

fn assert_configured_model_launch(
    agent: &mut AgentRuntime,
    workspace: WorkspaceId,
    session: SessionId,
    scope: &SplitScope,
    requested_model: &str,
    expected_request_model: Option<&str>,
    expected_persisted_model: &str,
) {
    let admitted = agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: Some(ModelSelector::new(requested_model).unwrap()),
            },
            scope,
        )
        .expect("configured model admitted");
    let records = agent.coordinator.snapshot().records;
    let record = records
        .iter()
        .find(|record| record.runtime.terminal == admitted.terminal)
        .expect("admitted runtime record");
    assert_eq!(
        record
            .launch
            .request
            .model
            .as_ref()
            .map(ModelSelector::as_str),
        expected_request_model
    );
    let agent_id = agent
        .inventory(workspace)
        .runtimes
        .iter()
        .find(|item| item.runtime.terminal == admitted.terminal)
        .and_then(|item| item.agent_id)
        .expect("admitted runtime agent_id");
    let persisted = agent
        .dispatch
        .agents()
        .unwrap()
        .into_iter()
        .find(|item| item.agent_id == agent_id)
        .expect("persisted dispatch agent");
    assert_eq!(persisted.model.as_str(), expected_persisted_model);
}

#[test]
fn manual_launch_validates_and_forwards_workspace_configured_model() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    let session_dir = dir.path().join("session-worktree");
    std::fs::create_dir_all(workspace_root.join(".usagi")).unwrap();
    std::fs::create_dir_all(session_dir.join(".usagi")).unwrap();
    // Workspace root allows sonnet/opus; session worktree has a contradictory config
    // to prove admission resolves workspace-level config (`session = None`).
    std::fs::write(
        workspace_root.join(".usagi/config.toml"),
        "[agents.claude]\nmodels = [\"claude-sonnet-4-6\", \"claude-opus-4-6\"]\n",
    )
    .unwrap();
    std::fs::write(
        session_dir.join(".usagi/config.toml"),
        "[agents.claude]\nmodels = [\"session-only-model\"]\n",
    )
    .unwrap();

    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let scope = SplitScope {
        workspace_root,
        session_dir,
        worktree_id: WorktreeId::new(),
    };
    let generation = DaemonGeneration::new();
    let mut agent = AgentRuntime::new(
        generation,
        claude_registry(),
        Store::default(),
        Journal::default(),
        Pty::default(),
        AgentProfileId::new("claude").unwrap(),
        Geometry { cols: 80, rows: 24 },
    );

    // Unlisted model (even if present in session worktree) is rejected fail-closed.
    for rejected in ["unlisted-model", "session-only-model"] {
        let err = agent
            .launch(
                &OperationId::new().to_string(),
                &AgentLaunchIntent {
                    workspace,
                    session: Some(session),
                    profile: Some(AgentProfileId::new("claude").unwrap()),
                    model: Some(ModelSelector::new(rejected).unwrap()),
                },
                &scope,
            )
            .expect_err("unlisted model must fail closed");
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(err.message.contains("workspace agent configuration"));
    }

    // Explicit allowed model is admitted, forwarded, and persisted in DispatchStore.
    assert_configured_model_launch(
        &mut agent,
        workspace,
        session,
        &scope,
        "claude-opus-4-6",
        Some("claude-opus-4-6"),
        "claude-opus-4-6",
    );
    // Explicit "default" delegates to the provider CLI's default and persists "default".
    assert_configured_model_launch(
        &mut agent, workspace, session, &scope, "default", None, "default",
    );
}
