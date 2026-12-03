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

#[test]
fn manual_launch_validates_and_forwards_workspace_configured_model() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".usagi")).unwrap();
    std::fs::write(
        dir.path().join(".usagi/config.toml"),
        "[agents.claude]\nmodels = [\"claude-sonnet-4-6\", \"claude-opus-4-6\"]\n",
    )
    .unwrap();

    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = ResolvedAgentScope {
        worktree_id: WorktreeId::new(),
        working_directory: dir.path().to_path_buf(),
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

    // Unlisted model is rejected fail-closed before spawning.
    let err = agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: Some(ModelSelector::new("unlisted-model").unwrap()),
            },
            &FakeScope(Ok(resolved.clone())),
        )
        .expect_err("unlisted model must fail closed");
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("workspace agent configuration"));

    // Explicit allowed model is admitted and forwarded into LaunchRequest.model.
    let admitted = agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: Some(ModelSelector::new("claude-opus-4-6").unwrap()),
            },
            &FakeScope(Ok(resolved.clone())),
        )
        .expect("configured model admitted");
    let records = agent.coordinator.snapshot().records;
    let record = records
        .iter()
        .find(|record| record.runtime.terminal == admitted.terminal)
        .expect("admitted runtime record");
    assert_eq!(
        record.launch.request.model,
        Some(ModelSelector::new("claude-opus-4-6").unwrap())
    );

    // Explicit "default" delegates to the provider CLI's default (LaunchRequest.model == None).
    let default_admitted = agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: Some(ModelSelector::new("default").unwrap()),
            },
            &FakeScope(Ok(resolved)),
        )
        .expect("explicit default admitted");
    let records = agent.coordinator.snapshot().records;
    let default_record = records
        .iter()
        .find(|record| record.runtime.terminal == default_admitted.terminal)
        .expect("default runtime record");
    assert_eq!(default_record.launch.request.model, None);
}
