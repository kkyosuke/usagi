//! dispatch の振る舞いを固定するテスト。

use super::*;
use usagi_core::domain::agent::{AgentLaunchEntry, AgentLaunchSource};

#[test]
fn dispatch_provider_default_omits_model_flags_and_preserves_agent_identity() {
    for (profile, mut runtime) in [
        ("claude", structured_claude_runtime()),
        ("codex", codex_runtime()),
        ("agy", agy_runtime()),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::write(fixture.path().join(profile), "fixture").unwrap();
        runtime.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
        let workspace = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let intent = DispatchIntent {
            workspace: WorkspaceId::new(),
            session_name: "worker".into(),
            caller: CallerRef {
                session_id: Some(SessionId::new()),
                agent_id: AgentId::new(),
            },
            agent: DispatchAgentIntent::New {
                runtime: AgentProfileId::new(profile).unwrap(),
                model: ModelSelector::new("default").unwrap(),
            },
            prompt: "finish the task".into(),
        };
        let admission = runtime
            .dispatch(
                &OperationId::new().to_string(),
                &intent,
                session,
                &FakeScope(Ok(ResolvedAgentScope {
                    worktree_id: WorktreeId::new(),
                    working_directory: workspace.path().to_path_buf(),
                })),
            )
            .unwrap();
        let record = &runtime.coordinator.snapshot().records[0];
        assert!(record.launch.request.model.is_none(), "{profile}");
        assert!(
            record
                .launch
                .plan
                .argv
                .iter()
                .all(|argument| !matches!(argument.as_str(), "--model" | "-m")),
            "{profile}"
        );
        let binding = runtime
            .dispatch
            .binding(OperationId::parse(&admission.operation_id).unwrap())
            .unwrap()
            .unwrap();
        let agent = runtime
            .dispatch
            .agent(binding.worker.agent_id)
            .unwrap()
            .unwrap();
        assert_eq!(agent.model.as_str(), "default");
        assert_eq!(agent.runtime.as_str(), profile);
    }
}

#[test]
fn daemon_dispatch_store_requires_ownership_without_reparenting() {
    let directory = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(directory.path());
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let worker = Agent {
        agent_id: AgentId::new(),
        session_id: Some(session),
        runtime: AgentProfileId::new("claude").unwrap(),
        model: ModelSelector::new("test").unwrap(),
        status: AgentStatus::Starting,
        current_run: None,
    };
    let admission = |operation, parent| {
        (
            worker.clone(),
            DispatchRun {
                run_id: operation,
                agent_id: worker.agent_id,
                prompt: "dispatch ownership".into(),
                started_at: Utc::now(),
                ended_at: None,
                status: RunStatus::Preparing,
            },
            DispatchBinding {
                run_id: operation,
                caller: CallerRef {
                    session_id: Some(parent),
                    agent_id: AgentId::new(),
                },
                worker: WorkerRef {
                    session_id: Some(session),
                    agent_id: worker.agent_id,
                },
            },
            AgentAdmissionReservation {
                operation_id: operation,
                semantic_key: "dispatch-ownership".into(),
                credential_provenance: DispatchCredentialProvenance::DaemonMintedEphemeral,
            },
        )
    };

    let missing = OperationId::new();
    let (agent, run, binding, reservation) = admission(missing, SessionId::new());
    assert!(
        store
            .reserve_admission(agent, run, binding, reservation)
            .is_err()
    );
    assert!(store.run(missing).unwrap().is_none());

    let initial_parent = SessionId::new();
    store
        .record_session_parent(workspace, session, Some(initial_parent))
        .unwrap();
    let admitted = OperationId::new();
    let (agent, run, binding, reservation) = admission(admitted, SessionId::new());
    store
        .reserve_admission_for_workspace(workspace, agent, run, binding, reservation)
        .unwrap();
    assert_eq!(
        store.workspace_for_agent(worker.agent_id).unwrap(),
        Some(workspace)
    );

    let conflicting = OperationId::new();
    let (agent, run, binding, reservation) = admission(conflicting, SessionId::new());
    store
        .reserve_admission(agent, run, binding, reservation)
        .unwrap();
    assert!(store.run(conflicting).unwrap().is_some());
    assert!(store.admission(conflicting).unwrap().is_some());
    assert_eq!(
        store.session_parent(workspace, session).unwrap(),
        Some(initial_parent)
    );
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
#[test]
fn readiness_admission_covers_launch_exact_resume_repair_and_dispatch() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    let mut runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = scope();
    let launch = AgentLaunchIntent {
        workspace,
        session: Some(session),
        profile: Some(AgentProfileId::new("claude").unwrap()),
        model: None,
    };
    let operation = OperationId::new().to_string();
    let ticket = runtime
        .prepare_launch_readiness(&operation, &launch)
        .unwrap()
        .unwrap();
    assert_eq!(ticket.product(), "claude");
    let manual = |entry| AgentLaunchContext::new(AgentLaunchSource::Manual, entry);
    let admitted = runtime
        .launch_from_after_readiness(
            &operation,
            &launch,
            &FakeScope(Ok(resolved.clone())),
            Some(&ticket),
            manual(AgentLaunchEntry::Agent),
        )
        .unwrap();
    assert!(
        runtime
            .launch_from_after_readiness(
                &operation,
                &launch,
                &FakeScope(Ok(resolved.clone())),
                None,
                manual(AgentLaunchEntry::Agent),
            )
            .is_ok(),
        "a concurrent completed admission replays without a ticket"
    );
    runtime.exit(&admitted.terminal, 0).unwrap();
    let target = runtime.inventory(workspace).resumable[0]
        .target
        .clone()
        .unwrap();
    let resume_operation = OperationId::new().to_string();
    let resume_ticket = runtime
        .prepare_resume_readiness(&resume_operation, &target)
        .unwrap()
        .unwrap();
    let resumed = runtime
        .resume_from_after_readiness(
            &resume_operation,
            &target,
            &FakeScope(Ok(resolved.clone())),
            Some(&resume_ticket),
            manual(AgentLaunchEntry::SessionResume),
        )
        .unwrap();
    runtime.exit(&resumed.terminal, 0).unwrap();
    let repair_target = runtime.inventory(workspace).resumable[0]
        .target
        .clone()
        .unwrap();
    let repair_operation = OperationId::new().to_string();
    let repair_ticket = runtime
        .prepare_current_integration_resume_readiness(&repair_operation, &repair_target, 2)
        .unwrap()
        .unwrap();
    runtime
        .resume_with_current_integration_from_after_readiness(
            &repair_operation,
            &repair_target,
            2,
            &FakeScope(Ok(resolved.clone())),
            Some(&repair_ticket),
            manual(AgentLaunchEntry::IntegrationRepair),
        )
        .unwrap();
    assert_eq!(
        runtime
            .resume_with_current_integration_from_after_readiness(
                "invalid",
                &repair_target,
                2,
                &FakeScope(Ok(resolved)),
                None,
                manual(AgentLaunchEntry::IntegrationRepair),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    let worktree = tempfile::tempdir().unwrap();
    let mut dispatch_runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    let dispatch = DispatchIntent {
        workspace,
        session_name: "worker".into(),
        caller: CallerRef {
            session_id: None,
            agent_id: AgentId::new(),
        },
        agent: DispatchAgentIntent::New {
            runtime: AgentProfileId::new("claude").unwrap(),
            model: ModelSelector::new("test").unwrap(),
        },
        prompt: "work".into(),
    };
    let dispatch_operation = OperationId::new().to_string();
    let dispatch_ticket = dispatch_runtime
        .prepare_dispatch_readiness(&dispatch_operation, &dispatch)
        .unwrap()
        .unwrap();
    let context =
        AgentLaunchContext::new(AgentLaunchSource::Mcp, AgentLaunchEntry::SessionDispatch);
    dispatch_runtime
        .dispatch_from_after_readiness(
            &dispatch_operation,
            &dispatch,
            session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
            Some(&dispatch_ticket),
            None,
            context.clone(),
        )
        .unwrap();

    let planned_session = SessionId::new();
    let planned_operation = OperationId::new().to_string();
    let planned_ticket = dispatch_runtime
        .prepare_dispatch_readiness(&planned_operation, &dispatch)
        .unwrap()
        .unwrap();
    let planned = dispatch_runtime
        .plan_dispatch_worker(workspace, planned_session, &dispatch.agent)
        .unwrap();
    dispatch_runtime
        .dispatch_from_after_readiness(
            &planned_operation,
            &dispatch,
            planned_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
            Some(&planned_ticket),
            Some(&planned),
            context.clone(),
        )
        .unwrap();

    let mut wrong_session = planned.clone();
    wrong_session.session_id = Some(SessionId::new());
    let wrong_session_operation = OperationId::new().to_string();
    let wrong_session_ticket = dispatch_runtime
        .prepare_dispatch_readiness(&wrong_session_operation, &dispatch)
        .unwrap()
        .unwrap();
    assert_eq!(
        dispatch_runtime
            .dispatch_from_after_readiness(
                &wrong_session_operation,
                &dispatch,
                planned_session,
                &FakeScope(Ok(configured_scope(worktree.path()))),
                Some(&wrong_session_ticket),
                Some(&wrong_session),
                context.clone(),
            )
            .unwrap_err()
            .code,
        ErrorCode::RevisionConflict
    );
    let existing_selection = DispatchIntent {
        agent: DispatchAgentIntent::Existing {
            agent_id: planned.agent_id,
        },
        ..dispatch
    };
    let mut wrong_agent = planned.clone();
    wrong_agent.agent_id = AgentId::new();
    let wrong_agent_operation = OperationId::new().to_string();
    let wrong_agent_ticket = dispatch_runtime
        .prepare_dispatch_readiness(&wrong_agent_operation, &existing_selection)
        .unwrap()
        .unwrap();
    assert_eq!(
        dispatch_runtime
            .dispatch_from_after_readiness(
                &wrong_agent_operation,
                &existing_selection,
                planned_session,
                &FakeScope(Ok(configured_scope(worktree.path()))),
                Some(&wrong_agent_ticket),
                Some(&wrong_agent),
                context,
            )
            .unwrap_err()
            .code,
        ErrorCode::RevisionConflict
    );
}

#[test]
#[allow(clippy::too_many_lines)] // One restart scenario keeps the two runtime instances and shared file visibly ordered.
fn restart_hydrates_file_snapshot_before_dispatch_admission_and_preserves_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("agents.json");
    let dispatch_dir = dir.path().join("dispatch");
    let executable_dir = tempfile::tempdir().unwrap();
    std::fs::write(executable_dir.path().join("claude"), "fixture").unwrap();
    let worktree = tempfile::tempdir().unwrap();
    let resolved = configured_scope(worktree.path());
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let caller = CallerRef {
        session_id: Some(SessionId::new()),
        agent_id: usagi_core::domain::id::AgentId::new(),
    };
    let dispatch_intent = |prompt: &str| DispatchIntent {
        workspace,
        session_name: "worker".into(),
        caller: caller.clone(),
        agent: DispatchAgentIntent::New {
            runtime: AgentProfileId::new("claude").unwrap(),
            model: usagi_core::domain::agent::ModelSelector::new("test").unwrap(),
        },
        prompt: prompt.into(),
    };
    let spawns = Arc::new(AtomicU32::new(0));
    let make_fresh = || {
        AgentRuntime::with_dispatch_and_locator(
            DaemonGeneration::new(),
            claude_registry(),
            Store {
                snapshot_path: Some(snapshot_path.clone()),
                ..Store::default()
            },
            Journal::default(),
            Pty {
                spawn_counter: Some(Arc::clone(&spawns)),
                ..Pty::default()
            },
            AgentProfileId::new("claude").unwrap(),
            Geometry { cols: 80, rows: 24 },
            DispatchStore::new(&dispatch_dir),
            FixtureLocator(executable_dir.path().to_path_buf()),
        )
    };
    let mut first = make_fresh();
    let successful = OperationId::new().to_string();
    let success_terminal = first
        .dispatch(
            &successful,
            &dispatch_intent("success"),
            session,
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap()
        .terminal;
    first.exit(&success_terminal, 0).unwrap();
    let unsuccessful = OperationId::new().to_string();
    let failed_terminal = first
        .dispatch(
            &unsuccessful,
            &dispatch_intent("failure"),
            session,
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap()
        .terminal;
    first.exit(&failed_terminal, 17).unwrap();
    let interrupted = OperationId::new().to_string();
    first
        .dispatch(
            &interrupted,
            &dispatch_intent("pending"),
            session,
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap();
    let old_credential = first.mcp_callers.keys().next().unwrap().clone();
    assert_eq!(spawns.load(Ordering::SeqCst), 3);
    drop(first);

    let loaded: RuntimeStoreSnapshot =
        serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
    loaded.validate_schema().unwrap();
    loaded.validate_ownership().unwrap();
    let interrupted_record = loaded
        .records
        .iter()
        .find(|record| record.operation.operation_id.to_string() == interrupted)
        .unwrap()
        .clone();
    let (reconciled, count) = loaded.reconcile_after_daemon_restart();
    assert_eq!(count, 1);
    let reconciled_interrupted = reconciled
        .records
        .iter()
        .find(|record| record.operation.operation_id.to_string() == interrupted)
        .unwrap();
    assert_eq!(
        reconciled_interrupted
            .provider_resume
            .as_ref()
            .unwrap()
            .last_known_status,
        ProviderResumeStatus::Interrupted
    );
    assert_eq!(
        reconciled_interrupted
            .provider_resume
            .as_ref()
            .unwrap()
            .last_known_phase,
        Some(ProviderResumePhase::Interrupted)
    );
    assert!(reconciled.generation.current.is_none());
    assert!(
        reconciled
            .generation
            .records
            .iter()
            .all(|record| { record.role == crate::usecase::generation::GenerationRole::Retired })
    );
    Store {
        snapshot_path: Some(snapshot_path.clone()),
        ..Store::default()
    }
    .save(reconciled.clone())
    .unwrap();
    let mut second = AgentRuntime::hydrate_with_retention(
        DaemonGeneration::new(),
        claude_registry(),
        Store {
            snapshot_path: Some(snapshot_path.clone()),
            ..Store::default()
        },
        Journal::default(),
        Pty {
            spawn_counter: Some(Arc::clone(&spawns)),
            ..Pty::default()
        },
        AgentProfileId::new("claude").unwrap(),
        Geometry { cols: 80, rows: 24 },
        DispatchStore::new(&dispatch_dir),
        FixtureLocator(executable_dir.path().to_path_buf()),
        reconciled,
        SharedTerminalRetention::new(),
    )
    .unwrap();

    // Replay is resolved before current admission checks; the executable
    // disappearing after restart cannot turn a durable final into a new
    // launch failure (or authorize a replacement spawn).
    std::fs::remove_file(executable_dir.path().join("claude")).unwrap();
    let replay = second
        .dispatch(
            &successful,
            &dispatch_intent("success"),
            session,
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap();
    assert!(replay.completed);
    assert_eq!(replay.terminal, success_terminal);
    assert_eq!(
        second
            .dispatch(
                &unsuccessful,
                &dispatch_intent("failure"),
                session,
                &FakeScope(Ok(resolved.clone())),
            )
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    assert_eq!(
        second
            .dispatch(
                &interrupted,
                &dispatch_intent("pending"),
                session,
                &FakeScope(Ok(resolved.clone())),
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    assert_eq!(
        second
            .dispatch(
                &successful,
                &dispatch_intent("different"),
                session,
                &FakeScope(Ok(resolved.clone())),
            )
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(spawns.load(Ordering::SeqCst), 3);
    assert!(second.mcp_caller(&old_credential).is_none());
    assert_eq!(
        second
            .output(&interrupted_record.runtime.terminal, b"late".to_vec())
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    assert_eq!(
        second
            .exit(&interrupted_record.runtime.terminal, 0)
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    let inbox_before = second.dispatch.inbox(&caller).unwrap();
    second
        .report(
            &interrupted_record.runtime,
            &interrupted_record.operation,
            InboxKind::Completed,
            "late completion".into(),
            None,
        )
        .unwrap();
    assert_eq!(second.dispatch.inbox(&caller).unwrap(), inbox_before);
    let inventory =
        second
            .coordinator
            .inventory(&usagi_core::domain::terminal_launch::TerminalLaunchScope {
                workspace_id: workspace,
                session_id: Some(session),
                worktree_id: resolved.worktree_id,
            });
    assert!(inventory.iter().all(|entry| !entry.live));

    second
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: None,
            },
            &FakeScope(Ok(resolved)),
        )
        .unwrap();
    assert_eq!(spawns.load(Ordering::SeqCst), 4);
    let saved: RuntimeStoreSnapshot =
        serde_json::from_slice(&std::fs::read(snapshot_path).unwrap()).unwrap();
    saved.validate_ownership().unwrap();
    assert_eq!(saved.records.len(), 4);
    assert!(saved.generation.current.is_some());
    assert_eq!(
        saved
            .generation
            .records
            .iter()
            .filter(|record| { record.role == crate::usecase::generation::GenerationRole::Active })
            .count(),
        1
    );
    assert!(saved.records.iter().any(|record| {
        record.operation.operation_id.to_string() == successful
            && record.outcome == crate::usecase::runtime::DurableOperationOutcome::Completed
    }));
}

#[test]
fn missing_dispatch_binding_is_a_safe_noop_for_report_and_observer_exit() {
    let mut runtime = runtime();
    let operation = OperationId::new().to_string();
    let launch_intent = intent(None);
    let terminal = runtime
        .launch(&operation, &launch_intent, &FakeScope(Ok(scope())))
        .unwrap()
        .terminal;
    let runtime_ref = runtime.coordinator.runtime_for_terminal(&terminal).unwrap();
    let fence = runtime
        .coordinator
        .record_for(&runtime_ref)
        .unwrap()
        .operation
        .clone();
    runtime.dispatch = DispatchStore::new(tempfile::tempdir().unwrap().keep());
    runtime.mcp_callers.insert(
        "missing-binding".into(),
        McpCaller {
            runtime: runtime_ref.clone(),
            operation: fence.operation_id,
            child: None,
        },
    );
    assert_eq!(
        runtime
            .report_from_mcp(
                "missing-binding",
                None,
                InboxKind::Completed,
                "missing binding".into(),
                None,
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    runtime
        .report_agent_phase("missing-binding", AgentPhase::Ended)
        .unwrap();
    runtime
        .report(
            &runtime_ref,
            &fence,
            InboxKind::Completed,
            "missing binding".into(),
            None,
        )
        .unwrap();
    runtime.exit(&terminal, 0).unwrap();
}

#[test]
#[allow(clippy::too_many_lines)] // One dispatch lifetime exercises claim, reconnect, PID reuse, replay, and exit invalidation.
fn dispatch_launches_once_persists_binding_and_synthesizes_no_report_on_exit() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    let worktree = tempfile::tempdir().unwrap();
    let mut runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let caller = CallerRef {
        session_id: Some(SessionId::new()),
        agent_id: usagi_core::domain::id::AgentId::new(),
    };
    let operation = OperationId::new().to_string();
    let dispatch = DispatchIntent {
        workspace,
        session_name: "worker".into(),
        caller: caller.clone(),
        agent: DispatchAgentIntent::New {
            runtime: AgentProfileId::new("claude").unwrap(),
            model: usagi_core::domain::agent::ModelSelector::new("test").unwrap(),
        },
        prompt: "finish the task".into(),
    };
    let admission = runtime
        .dispatch(
            &operation,
            &dispatch,
            session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let credential = runtime.mcp_callers.keys().next().cloned().unwrap();
    let durable_snapshot = serde_json::to_string(&runtime.coordinator.snapshot()).unwrap();
    assert!(durable_snapshot.contains("daemon_minted_ephemeral"));
    assert!(!durable_snapshot.contains(&credential));
    assert_eq!(
        runtime.mcp_caller(&credential),
        Some(OperationId::parse(&operation).unwrap())
    );
    let process_is_live = |_: u32, _: &str| true;
    let first_connection = ConnectionId::new();
    let second_connection = ConnectionId::new();
    assert!(!runtime.authenticate_mcp_child_connection(
        &credential,
        9001,
        "start-a",
        first_connection
    ));
    assert!(
        runtime
            .claim_mcp_child_with_ancestors(
                9001,
                "start-a",
                &[(9998, 4321)],
                first_connection,
                &process_is_live,
            )
            .is_err()
    );
    let ambiguous = runtime.mcp_callers[&credential].clone();
    runtime
        .mcp_callers
        .insert("ambiguous-runtime".into(), ambiguous);
    assert_eq!(
        runtime
            .claim_mcp_child_with_ancestors(
                9001,
                "start-a",
                &[(4321, 4321)],
                first_connection,
                &process_is_live,
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    runtime.mcp_callers.remove("ambiguous-runtime");
    let workspace = runtime.mcp_callers[&credential]
        .runtime
        .terminal
        .workspace_id;
    assert_eq!(runtime.integration_counts(workspace).mcp, 0);
    assert_eq!(
        runtime
            .claim_mcp_child_with_ancestors(
                9001,
                "start-a",
                &[(4321, 4321)],
                first_connection,
                &process_is_live,
            )
            .unwrap(),
        credential
    );
    assert_eq!(runtime.integration_counts(workspace).mcp, 1);
    assert!(runtime.authenticate_mcp_child_connection(
        &credential,
        9001,
        "start-a",
        second_connection
    ));
    assert!(!runtime.authenticate_mcp_child_connection(
        &credential,
        9002,
        "start-a",
        second_connection
    ));
    assert!(!runtime.authenticate_mcp_child_connection(
        &credential,
        9001,
        "reused-pid",
        second_connection
    ));
    assert!(
        runtime
            .claim_mcp_child_with_ancestors(
                9002,
                "start-b",
                &[(4321, 4321)],
                second_connection,
                &process_is_live,
            )
            .is_err()
    );
    assert!(
        runtime
            .claim_mcp_child_with_ancestors(
                9001,
                "start-a",
                &[(4321, 9999)],
                second_connection,
                &process_is_live,
            )
            .is_err()
    );
    runtime.retain_live_mcp_connections(&BTreeSet::from([second_connection]));
    assert_eq!(
        runtime.mcp_callers[&credential]
            .child
            .as_ref()
            .and_then(|child| child.connection),
        Some(second_connection)
    );
    runtime.retain_live_mcp_connections(&BTreeSet::from([second_connection]));
    assert_eq!(
        runtime.mcp_callers[&credential]
            .child
            .as_ref()
            .and_then(|child| child.connection),
        Some(second_connection)
    );
    runtime.retain_live_mcp_connections(&BTreeSet::new());
    assert_eq!(
        runtime.mcp_callers[&credential]
            .child
            .as_ref()
            .and_then(|child| child.connection),
        None
    );
    let reconnect = ConnectionId::new();
    assert!(runtime.authenticate_mcp_child_connection(&credential, 9001, "start-a", reconnect));
    runtime.retain_live_mcp_connections(&BTreeSet::new());
    assert!(
        runtime
            .claim_mcp_child_with_ancestors(
                9003,
                "start-c",
                &[(4321, 4321)],
                reconnect,
                &process_is_live,
            )
            .is_err(),
        "a live exact-process claim must not be reassigned after disconnect"
    );
    assert!(!runtime.authenticate_mcp_child_connection(&credential, 9003, "start-c", reconnect));
    assert_eq!(
        runtime
            .claim_mcp_child_with_ancestors(
                9003,
                "start-c",
                &[(4321, 4321)],
                reconnect,
                &|pid, identity| {
                    assert_eq!((pid, identity), (9001, "start-a"));
                    false
                },
            )
            .unwrap(),
        credential,
        "a replacement MCP process may claim only after exact death proof"
    );
    assert!(runtime.authenticate_mcp_child_connection(&credential, 9003, "start-c", reconnect));
    assert_eq!(runtime.mcp_caller("forged"), None);
    assert_eq!(runtime.mcp_caller_workspace("forged"), None);
    assert_eq!(
        runtime.mcp_caller_workspace(&credential),
        Some(admission.terminal.workspace_id)
    );
    let run_id = OperationId::parse(&operation).unwrap();
    assert_eq!(
        runtime
            .dispatch_store()
            .binding(run_id)
            .unwrap()
            .unwrap()
            .caller,
        caller
    );
    assert_eq!(runtime.dispatch_store().inbox(&caller).unwrap(), Vec::new());
    assert_eq!(
        runtime
            .dispatch(
                &operation,
                &dispatch,
                session,
                &FakeScope(Ok(configured_scope(worktree.path())))
            )
            .unwrap(),
        admission
    );
    runtime.exit(&admission.terminal, 0).unwrap();
    assert_eq!(runtime.mcp_caller(&credential), None);
    assert_eq!(runtime.mcp_caller_workspace(&credential), None);
    assert!(!runtime.authenticate_mcp_child_connection(&credential, 9003, "start-c", reconnect));
    let inbox = runtime.dispatch_store().inbox(&caller).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].kind, InboxKind::NoReport);
}

#[test]
#[allow(clippy::too_many_lines)] // Related fence and completion branches share one admitted fixture.
fn completed_dispatch_does_not_receive_no_report_and_wrong_fence_is_noop() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    let worktree = tempfile::tempdir().unwrap();
    let mut runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let parent_session = SessionId::new();
    let parent = runtime
        .dispatch
        .upsert_agent_by_runtime_model(
            workspace,
            Some(parent_session),
            AgentProfileId::new("claude").unwrap(),
            ModelSelector::new("manager").unwrap(),
        )
        .unwrap();
    let caller = CallerRef {
        session_id: Some(parent_session),
        agent_id: parent.agent_id,
    };
    let operation = OperationId::new().to_string();
    let dispatch = DispatchIntent {
        workspace,
        session_name: "worker".into(),
        caller: caller.clone(),
        agent: DispatchAgentIntent::New {
            runtime: AgentProfileId::new("claude").unwrap(),
            model: usagi_core::domain::agent::ModelSelector::new("test").unwrap(),
        },
        prompt: "finish".into(),
    };
    let admission = runtime
        .dispatch(
            &operation,
            &dispatch,
            session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let credential = runtime.mcp_callers.keys().next().cloned().unwrap();
    assert_eq!(
        runtime
            .report_from_mcp("forged", None, InboxKind::Completed, "ignored".into(), None)
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    assert_eq!(
        runtime
            .mcp_dispatch_context(&credential)
            .unwrap()
            .caller
            .session_id,
        Some(session)
    );
    let authenticated = runtime.mcp_dispatch_context(&credential).unwrap();
    assert_eq!(authenticated.workspace_id, workspace);
    assert_eq!(authenticated.run_id.to_string(), operation);
    assert_eq!(authenticated.caller.session_id, Some(session));
    assert_eq!(
        authenticated.continuation,
        runtime
            .coordinator
            .record_for(&authenticated.runtime)
            .unwrap()
            .continuation
    );
    assert!(authenticated.continuation.is_some());
    assert_eq!(
        authenticated.terminal_scope,
        TerminalLaunchScope {
            workspace_id: admission.terminal.workspace_id,
            session_id: admission.terminal.session_id,
            worktree_id: admission.terminal.worktree_id,
        }
    );
    assert!(runtime.mcp_dispatch_context("forged").is_none());
    let runtime_ref = runtime
        .coordinator
        .runtime_for_terminal(&admission.terminal)
        .unwrap();
    let fence = runtime
        .coordinator
        .record_for(&runtime_ref)
        .unwrap()
        .operation
        .clone();
    let mut wrong = fence;
    wrong.owner_daemon_generation = DaemonGeneration::new();
    runtime
        .report(
            &runtime_ref,
            &wrong,
            InboxKind::Completed,
            "wrong".into(),
            None,
        )
        .unwrap();
    assert_eq!(
        runtime.dispatch_store().inbox(&caller).unwrap(),
        [] as [usagi_core::domain::agent::InboxMessage; 0]
    );
    assert_eq!(
        runtime
            .report_from_mcp(
                &credential,
                Some(OperationId::new()),
                InboxKind::Completed,
                "wrong run".into(),
                None,
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    let result = usagi_core::domain::agent::StructuredResult {
        artifact: Some("report.md".into()),
        pr: Some("https://github.com/o/r/pull/1".into()),
        commits: vec!["abc".into()],
        ..Default::default()
    };
    runtime
        .report_agent_phase(&credential, AgentPhase::Running)
        .unwrap();
    let delivery = runtime
        .report_from_mcp(
            &credential,
            None,
            InboxKind::Completed,
            "done".into(),
            Some(result.clone()),
        )
        .unwrap();
    assert_eq!(delivery.delivered_to, caller);
    assert_eq!(delivery.worker.session_id, Some(session));
    assert!(delivery.accepted);
    assert_eq!(runtime.session_phase(session), AgentPhase::Running);
    assert_eq!(
        runtime.workspace_agent_statuses(workspace).unwrap()[&session],
        AgentStatus::Running,
        "a completion MCP call does not finish the provider's active turn"
    );
    runtime
        .report_agent_phase(&credential, AgentPhase::Ended)
        .unwrap();
    assert_eq!(
        runtime.workspace_agent_statuses(workspace).unwrap()[&session],
        AgentStatus::Idle,
        "the lifecycle Stop clears its running activity"
    );
    let wake = runtime
        .dispatch_store()
        .queued_prompt(workspace, Some(parent_session))
        .unwrap()
        .expect("a stopped manager must receive a durable wake prompt");
    assert!(wake.prompt.contains("A child report is ready"));
    assert!(wake.prompt.contains("done"));
    assert_eq!(
        delivery
            .committed
            .as_ref()
            .and_then(|message| message.result.as_ref()),
        Some(&result)
    );
    let completed_run = OperationId::parse(&operation).unwrap();
    assert_eq!(
        runtime
            .dispatch_store()
            .session_results(&std::collections::BTreeSet::from([session]))
            .unwrap(),
        [(
            session,
            completed_run,
            usagi_core::domain::attention::PrimaryResult::Artifact("report.md".into())
        )]
    );
    assert_eq!(
        runtime
            .dispatch_store()
            .session_results(&std::collections::BTreeSet::from([parent_session]))
            .unwrap(),
        [] as [(
            usagi_core::domain::id::SessionId,
            usagi_core::domain::id::OperationId,
            usagi_core::domain::attention::PrimaryResult
        ); 0]
    );
    let completed_binding = runtime
        .dispatch_store()
        .binding(completed_run)
        .unwrap()
        .unwrap();
    let completed_at = runtime
        .dispatch_store()
        .run(completed_run)
        .unwrap()
        .unwrap()
        .ended_at;
    runtime
        .reconcile_report_status(&completed_binding, InboxKind::Completed, None)
        .unwrap();
    runtime
        .reconcile_report_status(&completed_binding, InboxKind::NoReport, None)
        .unwrap();
    assert_eq!(
        runtime
            .dispatch_store()
            .run(completed_run)
            .unwrap()
            .unwrap()
            .ended_at,
        completed_at,
        "an already converged retry must preserve its completion time"
    );
    let replacement = usagi_core::domain::agent::StructuredResult {
        artifact: None,
        pr: Some("https://github.com/o/r/pull/2".into()),
        ..Default::default()
    };
    // Model a crash or storage failure after the inbox append committed but
    // before either registry transition became durable.
    runtime
        .dispatch_store()
        .transition_run(completed_run, RunStatus::Running, None)
        .unwrap();
    runtime
        .dispatch_store()
        .transition_agent(
            completed_binding.worker.agent_id,
            AgentStatus::Running,
            Some(completed_run),
        )
        .unwrap();
    runtime
        .report_agent_phase(&credential, AgentPhase::Running)
        .unwrap();
    let duplicate = runtime
        .report_from_mcp(
            &credential,
            None,
            InboxKind::Failed,
            "conflicting retry".into(),
            Some(replacement),
        )
        .unwrap();
    assert!(!duplicate.accepted);
    assert_eq!(
        runtime.workspace_agent_statuses(workspace).unwrap()[&session],
        AgentStatus::Running,
        "replaying an old completion must preserve a newer prompt's activity"
    );
    assert_eq!(
        duplicate
            .committed
            .as_ref()
            .and_then(|message| message.result.as_ref()),
        Some(&result),
        "a retry must expose only the first committed artifact"
    );
    assert_eq!(
        runtime
            .dispatch_store()
            .run(completed_run)
            .unwrap()
            .unwrap()
            .status,
        RunStatus::Completed,
        "the committed outcome repairs a partially persisted run"
    );
    assert_eq!(
        runtime
            .dispatch_store()
            .agent(completed_binding.worker.agent_id)
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Idle,
        "the retry payload cannot reverse the committed outcome"
    );

    let successor_operation = OperationId::new();
    assert_eq!(
        runtime
            .dispatch(
                &successor_operation.to_string(),
                &dispatch,
                session,
                &FakeScope(Ok(configured_scope(worktree.path()))),
            )
            .unwrap_err()
            .code,
        ErrorCode::Unavailable,
        "public dispatch cannot replace a still-live Agent"
    );
    // Retain the late-completion regression for overlaps persisted by old
    // daemons, which allowed a successor before the predecessor PTY exited.
    let worker = runtime
        .dispatch
        .agent(completed_binding.worker.agent_id)
        .unwrap()
        .unwrap();
    let successor = runtime
        .admit_dispatch(
            successor_operation,
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(worker.runtime.clone()),
                model: None,
            },
            &dispatch.prompt,
            &worker,
            &caller,
            &usagi_core::infrastructure::ipc::agent_dispatch_semantic_key(
                &dispatch.session_name,
                worker.agent_id,
                &dispatch.prompt,
            ),
            &FakeScope(Ok(configured_scope(worktree.path()))),
            AgentLaunchContext::new(AgentLaunchSource::Mcp, AgentLaunchEntry::SessionDispatch),
        )
        .unwrap();
    runtime.remember_operation(
        &successor_operation.to_string(),
        None,
        Ok(successor.clone()),
    );
    let successor_binding = runtime
        .dispatch_store()
        .binding(successor_operation)
        .unwrap()
        .unwrap();
    assert_eq!(
        successor_binding.worker.agent_id, completed_binding.worker.agent_id,
        "the runtime/model selector reuses the same stable Agent"
    );
    let late_duplicate = runtime
        .report_from_mcp(
            &credential,
            None,
            InboxKind::Completed,
            "late duplicate".into(),
            None,
        )
        .unwrap();
    assert!(!late_duplicate.accepted);
    let preserved = runtime
        .dispatch_store()
        .agent(successor_binding.worker.agent_id)
        .unwrap()
        .unwrap();
    assert_eq!(preserved.status, AgentStatus::Running);
    assert_eq!(preserved.current_run, Some(successor_operation));

    runtime.exit(&admission.terminal, 0).unwrap();
    let inbox = runtime.dispatch_store().inbox(&caller).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].kind, InboxKind::Completed);
    assert_eq!(inbox[0].result, Some(result));
    runtime.exit(&successor.terminal, 0).unwrap();

    let failed_operation = OperationId::new();
    let failed = runtime
        .dispatch(
            &failed_operation.to_string(),
            &dispatch,
            session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let failed_credential = runtime
        .mcp_callers
        .iter()
        .find(|(_, provenance)| provenance.operation == failed_operation)
        .map(|(credential, _)| credential.clone())
        .unwrap();
    runtime
        .report_from_mcp(
            &failed_credential,
            None,
            InboxKind::Failed,
            "failed".into(),
            None,
        )
        .unwrap();
    let binding = runtime
        .dispatch_store()
        .binding(failed_operation)
        .unwrap()
        .unwrap();
    runtime
        .dispatch_store()
        .transition_run(failed_operation, RunStatus::Running, None)
        .unwrap();
    runtime
        .dispatch_store()
        .transition_agent(
            binding.worker.agent_id,
            AgentStatus::Running,
            Some(failed_operation),
        )
        .unwrap();
    let duplicate = runtime
        .report_from_mcp(
            &failed_credential,
            None,
            InboxKind::Completed,
            "conflicting retry".into(),
            None,
        )
        .unwrap();
    assert!(!duplicate.accepted);
    assert_eq!(duplicate.committed.unwrap().kind, InboxKind::Failed);
    assert_eq!(
        runtime
            .dispatch_store()
            .run(failed_operation)
            .unwrap()
            .unwrap()
            .status,
        RunStatus::Failed
    );
    assert_eq!(
        runtime
            .dispatch_store()
            .agent(binding.worker.agent_id)
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Failed
    );
    runtime.exit(&failed.terminal, 1).unwrap();
}

#[test]
fn dispatch_revalidates_current_allowlist_and_fixture_executable_before_spawn() {
    let fixture = tempfile::tempdir().unwrap();
    let executable = fixture.path().join("claude");
    std::fs::write(&executable, "fixture").unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let session_worktree = tempfile::tempdir().unwrap();
    let root_scope = configured_scope(workspace.path());
    let session_scope = configured_scope(session_worktree.path());
    std::fs::write(
        session_worktree.path().join(".usagi/config.toml"),
        "[agents.claude]\nmodels = [\"session-only\"]\n",
    )
    .unwrap();
    let scope = RootAndSessionScope {
        root: root_scope,
        session: session_scope,
    };
    let mut runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    let session = SessionId::new();
    let dispatch = |model: &str| DispatchIntent {
        workspace: WorkspaceId::new(),
        session_name: "worker".into(),
        caller: CallerRef {
            session_id: Some(SessionId::new()),
            agent_id: usagi_core::domain::id::AgentId::new(),
        },
        agent: DispatchAgentIntent::New {
            runtime: AgentProfileId::new("claude").unwrap(),
            model: usagi_core::domain::agent::ModelSelector::new(model).unwrap(),
        },
        prompt: "finish".into(),
    };
    let accepted = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch("test"),
            session,
            &scope,
        )
        .unwrap();
    assert_eq!(accepted.terminal.session_id, Some(session));
    assert_eq!(runtime.coordinator.occupied_slots(), 1);

    std::fs::remove_file(&executable).unwrap();
    let unavailable = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch("test"),
            session,
            &scope,
        )
        .unwrap_err();
    assert_eq!(unavailable.code, ErrorCode::Unavailable);
    assert_eq!(runtime.coordinator.occupied_slots(), 1);

    std::fs::write(&executable, "fixture").unwrap();
    std::fs::write(
        workspace.path().join(".usagi/config.toml"),
        "[agents.claude]\nmodels = [\"other\"]\n",
    )
    .unwrap();
    let rejected = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch("test"),
            session,
            &scope,
        )
        .unwrap_err();
    assert_eq!(rejected.code, ErrorCode::InvalidArgument);
    assert_eq!(runtime.coordinator.occupied_slots(), 1);
}

/// A delegation has to build a worktree before it can dispatch into it, so
/// every refusal that needs no side effect belongs before the create. The
/// preflight raises the same refusals `dispatch` does, without touching the
/// dispatch store or the coordinator (#611).
#[test]
fn the_dispatch_preflight_refuses_before_anything_is_created() {
    let fixture = tempfile::tempdir().unwrap();
    let executable = fixture.path().join("claude");
    std::fs::write(&executable, "fixture").unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let scope = configured_scope(workspace.path());
    let mut runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    let claude = AgentProfileId::new("claude").unwrap();
    let allowed = ModelSelector::new("test").unwrap();
    let operation = OperationId::new().to_string();
    let preflight = |runtime: &AgentRuntime, operation: &str, prompt: &str, model: &str| {
        runtime.preflight_dispatch(
            operation,
            prompt,
            &claude,
            &ModelSelector::new(model).unwrap(),
            workspace.path(),
        )
    };

    preflight(&runtime, &operation, "finish", "test").unwrap();
    assert_eq!(
        preflight(&runtime, "not-canonical", "finish", "test")
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        preflight(&runtime, &operation, "", "test")
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    // An unknown model is refused with the same message `dispatch` uses.
    let rejected = preflight(&runtime, &operation, "finish", "other").unwrap_err();
    assert_eq!(rejected.code, ErrorCode::InvalidArgument);
    assert!(rejected.message.contains("not allowed"));
    // Nothing above reserved anything: no agent, no run, no occupied slot.
    assert_eq!(
        runtime.dispatch_store().agents().unwrap(),
        [] as [usagi_core::domain::agent::Agent; 0]
    );
    assert_eq!(
        runtime.dispatch_store().runs().unwrap(),
        [] as [usagi_core::domain::agent::DispatchRun; 0]
    );
    assert_eq!(runtime.coordinator.occupied_slots(), 0);

    std::fs::remove_file(&executable).unwrap();
    assert_eq!(
        preflight(&runtime, &operation, "finish", "test")
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    std::fs::write(&executable, "fixture").unwrap();

    // An operation that already owns a durable admission must not create a
    // second session for it: the spawn's outcome is not this daemon's to
    // decide again.
    let session = SessionId::new();
    let admitted = OperationId::new();
    runtime
        .dispatch(
            &admitted.to_string(),
            &DispatchIntent {
                workspace: WorkspaceId::new(),
                session_name: "worker".into(),
                caller: CallerRef {
                    session_id: Some(SessionId::new()),
                    agent_id: usagi_core::domain::id::AgentId::new(),
                },
                agent: DispatchAgentIntent::New {
                    runtime: claude.clone(),
                    model: allowed,
                },
                prompt: "finish".into(),
            },
            session,
            &FakeScope(Ok(scope)),
        )
        .unwrap();
    // This daemon already answered that operation, so a retry replays through
    // `dispatch` and the preflight deliberately admits it.
    preflight(&runtime, &admitted.to_string(), "finish", "test").unwrap();
    // A restart loses the in-memory outcome, and only the durable run is
    // left: that is the reservation the preflight must refuse to redo.
    runtime.operations.clear();
    let incomplete = preflight(&runtime, &admitted.to_string(), "finish", "test").unwrap_err();
    assert_eq!(incomplete.code, ErrorCode::OwnershipUnknown);
    assert!(incomplete.message.contains("cannot be spawned again"));
}

#[test]
fn dispatch_preflight_checks_the_executable_it_launches() {
    let fixture = tempfile::tempdir().unwrap();
    let executable = fixture.path().join("codex");
    std::fs::write(&executable, "fixture").unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace.path().join(".usagi")).unwrap();
    std::fs::write(
        workspace.path().join(".usagi/config.toml"),
        "[agents.codex]\nmodels = [\"fixture\"]\n",
    )
    .unwrap();
    let runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    let operation = OperationId::new().to_string();
    let codex = AgentProfileId::new("codex").unwrap();
    let model = ModelSelector::new("fixture").unwrap();

    runtime
        .preflight_dispatch(&operation, "inspect argv", &codex, &model, workspace.path())
        .unwrap();
    std::fs::remove_file(executable).unwrap();
    assert_eq!(
        runtime
            .preflight_dispatch(&operation, "inspect argv", &codex, &model, workspace.path())
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    assert_eq!(runtime_executable("unknown-runtime"), "unknown-runtime");
}

#[test]
fn dispatch_rejects_invalid_unknown_and_foreign_requests_before_spawn() {
    let mut runtime = runtime();
    let session = SessionId::new();
    let caller = CallerRef {
        session_id: Some(SessionId::new()),
        agent_id: usagi_core::domain::id::AgentId::new(),
    };
    let unknown = DispatchIntent {
        workspace: WorkspaceId::new(),
        session_name: "worker".into(),
        caller,
        agent: DispatchAgentIntent::Existing {
            agent_id: usagi_core::domain::id::AgentId::new(),
        },
        prompt: "work".into(),
    };
    assert_eq!(
        runtime
            .dispatch("invalid", &unknown, session, &FakeScope(Ok(scope())))
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    let mut empty = unknown.clone();
    empty.prompt.clear();
    assert_eq!(
        runtime
            .dispatch(
                &OperationId::new().to_string(),
                &empty,
                session,
                &FakeScope(Ok(scope())),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        runtime
            .dispatch(
                &OperationId::new().to_string(),
                &unknown,
                session,
                &FakeScope(Ok(scope())),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );

    let foreign_session = SessionId::new();
    let foreign = runtime
        .dispatch
        .upsert_agent_by_runtime_model(
            unknown.workspace,
            Some(foreign_session),
            AgentProfileId::new("claude").unwrap(),
            ModelSelector::new("test").unwrap(),
        )
        .unwrap();
    let foreign_intent = DispatchIntent {
        agent: DispatchAgentIntent::Existing {
            agent_id: foreign.agent_id,
        },
        ..unknown
    };
    assert_eq!(
        runtime
            .dispatch(
                &OperationId::new().to_string(),
                &foreign_intent,
                session,
                &FakeScope(Ok(scope())),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        runtime.coordinator.snapshot().records,
        [] as [crate::usecase::runtime::DurableRuntimeRecord; 0]
    );
}

#[test]
#[allow(clippy::too_many_lines)] // The durable admission states intentionally share one replay setup.
fn dispatch_replays_prepared_conflicting_and_legacy_admissions_without_respawn() {
    let temp = tempfile::tempdir().unwrap();
    let dispatch_dir = temp.path().join("dispatch");
    let session = SessionId::new();
    let workspace = WorkspaceId::new();
    let durable = DispatchStore::new(&dispatch_dir);
    let worker = durable
        .upsert_agent_by_runtime_model(
            workspace,
            Some(session),
            AgentProfileId::new("claude").unwrap(),
            ModelSelector::new("test").unwrap(),
        )
        .unwrap();
    let intent = DispatchIntent {
        workspace,
        session_name: "worker".into(),
        caller: CallerRef {
            session_id: Some(SessionId::new()),
            agent_id: usagi_core::domain::id::AgentId::new(),
        },
        agent: DispatchAgentIntent::Existing {
            agent_id: worker.agent_id,
        },
        prompt: "work".into(),
    };
    let operation = OperationId::new();
    let make_runtime = |store| {
        AgentRuntime::with_dispatch(
            DaemonGeneration::new(),
            claude_registry(),
            store,
            Journal::default(),
            Pty::default(),
            AgentProfileId::new("claude").unwrap(),
            Geometry { cols: 80, rows: 24 },
            DispatchStore::new(&dispatch_dir),
        )
    };
    let mut first = make_runtime(Store {
        saves: 0,
        fail_after: Some(0),
        ..Store::default()
    });
    assert_eq!(
        first
            .dispatch(
                &operation.to_string(),
                &intent,
                session,
                &FakeScope(Ok(scope())),
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    for (candidate, code) in [
        (intent.clone(), ErrorCode::OwnershipUnknown),
        (
            DispatchIntent {
                prompt: "different".into(),
                ..intent.clone()
            },
            ErrorCode::IdempotencyConflict,
        ),
    ] {
        assert_eq!(
            make_runtime(Store::default())
                .dispatch(
                    &operation.to_string(),
                    &candidate,
                    session,
                    &FakeScope(Ok(scope())),
                )
                .unwrap_err()
                .code,
            code
        );
    }

    let legacy_dir = temp.path().join("legacy");
    let legacy = DispatchStore::new(&legacy_dir);
    let worker = legacy
        .upsert_agent_by_runtime_model(
            workspace,
            Some(session),
            AgentProfileId::new("claude").unwrap(),
            ModelSelector::new("test").unwrap(),
        )
        .unwrap();
    let legacy_operation = OperationId::new();
    legacy
        .upsert_run(DispatchRun {
            run_id: legacy_operation,
            agent_id: worker.agent_id,
            prompt: "legacy".into(),
            started_at: Utc::now(),
            ended_at: None,
            status: RunStatus::Preparing,
        })
        .unwrap();
    let mut runtime = AgentRuntime::with_dispatch(
        DaemonGeneration::new(),
        claude_registry(),
        Store::default(),
        Journal::default(),
        Pty::default(),
        AgentProfileId::new("claude").unwrap(),
        Geometry { cols: 80, rows: 24 },
        legacy,
    );
    assert_eq!(
        runtime
            .dispatch(
                &legacy_operation.to_string(),
                &DispatchIntent {
                    agent: DispatchAgentIntent::Existing {
                        agent_id: worker.agent_id,
                    },
                    ..intent
                },
                session,
                &FakeScope(Ok(scope())),
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
}

#[test]
fn clean_never_selects_a_live_runtime_even_if_its_dispatch_run_is_failed() {
    let operation = OperationId::new();
    let mut runtime = runtime();
    let admission = runtime
        .launch(
            &operation.to_string(),
            &intent(None),
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    runtime.dispatch.fail_admission(operation).unwrap();

    assert_eq!(
        runtime.failed_reservation_ids().unwrap(),
        [] as [usagi_core::domain::id::AgentRuntimeId; 0]
    );
    assert_eq!(runtime.clean_failed_reservations().unwrap(), 0);
    assert_eq!(
        runtime
            .coordinator
            .record_for(
                &runtime
                    .coordinator
                    .runtime_for_terminal(&admission.terminal)
                    .unwrap()
            )
            .unwrap()
            .state,
        crate::usecase::runtime::RuntimeState::Running
    );
}

#[test]
fn clean_repairs_a_failed_dispatch_reservation_and_hides_ghost_ready() {
    let operation = OperationId::new();
    let mut runtime = runtime();
    let admission = runtime
        .launch(
            &operation.to_string(),
            &intent(None),
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    let session = admission.terminal.session_id.unwrap();
    runtime.dispatch.fail_admission(operation).unwrap();
    let mut snapshot = runtime.coordinator.snapshot();
    snapshot.records[0].state = crate::usecase::runtime::RuntimeState::ReconcileRequired(
        crate::usecase::runtime::ReconcileState::IdentityUnknown,
    );
    snapshot.records[0].process = None;
    snapshot.generation.terminals[0].process = None;
    snapshot.generation.terminals[0].state =
        crate::usecase::generation::TerminalState::IdentityUnknown;
    runtime.coordinator = RuntimeCoordinator::hydrate(snapshot, 16, 1024, 2).unwrap();

    assert_eq!(runtime.failed_reservation_ids().unwrap().len(), 1);
    assert_eq!(runtime.session_phase(session), AgentPhase::Exited);
    assert_eq!(
        runtime.inventory(admission.terminal.workspace_id).runtimes[0].state,
        AgentRuntimeInventoryState::Unavailable
    );
    assert_eq!(runtime.clean_failed_reservations().unwrap(), 1);
    assert_eq!(
        runtime.failed_reservation_ids().unwrap(),
        [] as [usagi_core::domain::id::AgentRuntimeId; 0]
    );
    assert_eq!(
        runtime.coordinator.snapshot().records[0].state,
        crate::usecase::runtime::RuntimeState::SpawnFailed
    );
    assert_eq!(runtime.close_session(session).unwrap(), 1);
    assert_eq!(
        runtime.coordinator.snapshot().records,
        [] as [crate::usecase::runtime::DurableRuntimeRecord; 0]
    );
}

#[test]
fn agent_dispatch_refuses_non_terminal_typed_requests() {
    let mut runtime = runtime();
    let admission = runtime
        .launch(
            &OperationId::new().to_string(),
            &intent(None),
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    let runtime_ref = runtime
        .coordinator
        .runtime_for_terminal(&admission.terminal)
        .unwrap();
    let error = runtime
        .dispatch_terminal(
            TerminalRequestContext {
                connection: ConnectionId::new(),
                client: ClientId::new(),
                request: RequestId::new(),
            },
            TerminalRequest::Inventory {
                scope: usagi_core::domain::terminal_launch::TerminalLaunchScope {
                    workspace_id: WorkspaceId::new(),
                    session_id: None,
                    worktree_id: WorktreeId::new(),
                },
            },
            &runtime_ref,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
}

#[test]
#[allow(clippy::too_many_lines)] // Single end-to-end root Director scenario verifies wake isolation, NoReport self-skip, fresh AgentId, exact resume, and unread-inbox reminder dedupe/retry/prune.
fn root_director_wakes_only_exact_owner_without_crosstalk_or_shared_queue_and_notifies_after_exact_resume()
 {
    let mut runtime = structured_claude_runtime();
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    runtime.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
    let worktree = tempfile::tempdir().unwrap();
    let workspace = WorkspaceId::new();
    let root_scope = ResolvedAgentScope {
        worktree_id: WorktreeId::new(),
        working_directory: worktree.path().to_path_buf(),
    };

    // Launch two concurrent root Directors; each gets a distinct AgentId.
    let dir_a = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope.clone())),
        )
        .unwrap();
    let cred_a = runtime.mcp_callers.keys().next().unwrap().clone();
    runtime
        .report_agent_phase_with_session(
            &cred_a,
            AgentPhase::Ready,
            Some(ProviderSessionId::new("director-a-session").unwrap()),
        )
        .unwrap();
    let ctx_a = runtime.mcp_dispatch_context(&cred_a).unwrap();
    let _dir_b = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope.clone())),
        )
        .unwrap();
    let cred_b = runtime
        .mcp_callers
        .keys()
        .find(|c| *c != &cred_a)
        .unwrap()
        .clone();
    let ctx_b = runtime.mcp_dispatch_context(&cred_b).unwrap();
    assert_ne!(ctx_a.caller.agent_id, ctx_b.caller.agent_id);

    let dispatch_from = |caller: &CallerRef, name: &str| DispatchIntent {
        workspace,
        session_name: name.into(),
        caller: caller.clone(),
        agent: DispatchAgentIntent::New {
            runtime: AgentProfileId::new("claude").unwrap(),
            model: ModelSelector::new("test").unwrap(),
        },
        prompt: format!("run {name}"),
    };

    // Child W1 completes -> wakes ONLY Director A with root-specific wording.
    let s1 = SessionId::new();
    let w1 = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch_from(&ctx_a.caller, "w1"),
            s1,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let cred_w1 = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == w1.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    pty_mut(&mut runtime).writes.clear();
    pty_mut(&mut runtime).selected = None;
    let delivery = runtime
        .report_from_mcp(&cred_w1, None, InboxKind::Completed, "done-w1".into(), None)
        .unwrap();
    assert!(delivery.accepted);
    assert_eq!(pty(&runtime).selected, Some(dir_a.terminal.clone()));
    let wake_text = String::from_utf8_lossy(&pty(&runtime).writes).into_owned();
    assert!(wake_text.contains("agent_inbox"));
    assert!(wake_text.contains("agent_inbox_ack"));
    assert!(wake_text.contains("report to the user"));
    assert!(!wake_text.contains("report only to your caller"));
    assert_eq!(
        runtime.dispatch_store().inbox(&ctx_b.caller).unwrap(),
        [] as [usagi_core::domain::agent::InboxMessage; 0]
    );

    // Child W2 exits without reporting -> synthesizes NoReport AND wakes ONLY Director A.
    let s2 = SessionId::new();
    let w2 = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch_from(&ctx_a.caller, "w2"),
            s2,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    pty_mut(&mut runtime).writes.clear();
    pty_mut(&mut runtime).selected = None;
    runtime.exit(&w2.terminal, 1).unwrap();
    assert_eq!(pty(&runtime).selected, Some(dir_a.terminal.clone()));
    let no_report_text = String::from_utf8_lossy(&pty(&runtime).writes).into_owned();
    assert!(no_report_text.contains("stopped without reporting"));
    assert!(no_report_text.contains("report to the user"));
    assert_eq!(
        runtime.dispatch_store().inbox(&ctx_a.caller).unwrap().len(),
        2
    );

    // Child W3 starts while Director A is live; then Director A exits cleanly.
    // Self-bound Director exit must NOT append a phantom NoReport to Director A's own inbox.
    let s3 = SessionId::new();
    let w3 = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch_from(&ctx_a.caller, "w3"),
            s3,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let cred_w3 = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == w3.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    runtime.exit(&dir_a.terminal, 0).unwrap();
    assert_eq!(
        runtime.dispatch_store().inbox(&ctx_a.caller).unwrap().len(),
        2,
        "self-bound root Director exit must not synthesize a self NoReport"
    );

    // Launching a fresh root Director C after Director A exited must mint a distinct AgentId.
    let dir_c = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope.clone())),
        )
        .unwrap();
    let cred_c = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == dir_c.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let ctx_c = runtime.mcp_dispatch_context(&cred_c).unwrap();
    assert_ne!(ctx_c.caller.agent_id, ctx_a.caller.agent_id);
    assert_ne!(ctx_c.caller.agent_id, ctx_b.caller.agent_id);
    assert_eq!(
        runtime.dispatch_store().inbox(&ctx_c.caller).unwrap(),
        [] as [usagi_core::domain::agent::InboxMessage; 0]
    );

    // While Director A is stopped, W3 completes: must NOT wake Director B/C and
    // must NOT write into the shared `(workspace, None)` next-launch queue.
    pty_mut(&mut runtime).writes.clear();
    pty_mut(&mut runtime).selected = None;
    runtime
        .report_from_mcp(&cred_w3, None, InboxKind::Completed, "done-w3".into(), None)
        .unwrap();
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert!(
        runtime
            .dispatch_store()
            .queued_prompt(workspace, None)
            .unwrap()
            .is_none()
    );

    // Exact-resume Director A: before SessionStart (`Ready`) fires, periodic wake
    // maintenance must NOT blast the booting Claude PTY.
    let target_a = runtime
        .inventory(workspace)
        .resumable
        .into_iter()
        .find(|item| item.available && item.target.is_some())
        .and_then(|item| item.target)
        .expect("stopped Director A must stay exact-resumable");
    let resumed_a = runtime
        .resume_exact(
            &OperationId::new().to_string(),
            &target_a,
            &FakeScope(Ok(root_scope)),
        )
        .unwrap();
    let cred_resumed_a = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == resumed_a.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let t0 = std::time::Instant::now();
    pty_mut(&mut runtime).writes.clear();
    pty_mut(&mut runtime).selected = None;
    // Before the resumed Claude Director signals Ready/Ended (startup or active Running turn),
    // PTY reminders must be skipped so input is not lost during startup or mid-turn.
    let notified_before = runtime.inbox_wake_notified.clone();
    runtime.notify_unread_inbox_reports(t0);
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert_eq!(runtime.inbox_wake_notified, notified_before);
    runtime
        .report_agent_phase(&cred_resumed_a, AgentPhase::Running)
        .unwrap();
    runtime.notify_unread_inbox_reports(t0);
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert_eq!(runtime.inbox_wake_notified, notified_before);

    // Transient PTY write failure on Ready must NOT record notification so the next pass retries immediately.
    pty_mut(&mut runtime).write_failure = true;
    runtime
        .report_agent_phase(&cred_resumed_a, AgentPhase::Ready)
        .unwrap();
    assert_eq!(runtime.inbox_wake_notified, notified_before);
    pty_mut(&mut runtime).write_failure = false;
    runtime.notify_unread_inbox_reports(t0);
    assert_eq!(pty(&runtime).selected, Some(resumed_a.terminal));
    assert!(String::from_utf8_lossy(&pty(&runtime).writes).contains("done-w3"));

    // Transient dispatch inbox read error must preserve `inbox_wake_notified` instead of wiping dedup state.
    let notified_after_delivery = runtime.inbox_wake_notified.clone();
    assert!(!notified_after_delivery.is_empty());
    let blocker = tempfile::NamedTempFile::new().unwrap();
    let saved_dispatch = std::mem::replace(
        &mut runtime.dispatch,
        usagi_core::infrastructure::store::dispatch::DispatchStore::new(blocker.path()),
    );
    pty_mut(&mut runtime).writes.clear();
    runtime.notify_unread_inbox_reports(t0 + std::time::Duration::from_secs(10));
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert_eq!(runtime.inbox_wake_notified, notified_after_delivery);
    runtime.dispatch = saved_dispatch;

    // Within 300s grace window (including exact 299s boundary), reminder is deduplicated.
    pty_mut(&mut runtime).writes.clear();
    runtime.notify_unread_inbox_reports(t0 + std::time::Duration::from_secs(299));
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);

    // At exact 300s boundary (`>= RETRY_AFTER`) without ACK, reminder retries once for the same run.
    runtime.notify_unread_inbox_reports(t0 + std::time::Duration::from_secs(300));
    assert!(
        String::from_utf8_lossy(&pty(&runtime).writes).contains("done-w3"),
        "retry at exact 300s must re-notify done-w3 even when notified_run == current run_id"
    );

    // Once all messages are acknowledged, reminders stop and state is pruned.
    let page = runtime
        .dispatch_store()
        .inbox_page(&ctx_a.caller, None, 10, true, None)
        .unwrap();
    runtime
        .dispatch_store()
        .ack_inbox(&ctx_a.caller, page.next_cursor)
        .unwrap();
    pty_mut(&mut runtime).writes.clear();
    runtime.notify_unread_inbox_reports(t0 + std::time::Duration::from_secs(700));
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert!(runtime.inbox_wake_notified.is_empty());

    // Cover `try_mcp_dispatch_context` / `unread_inbox_for_caller` returning `Ok(None)`
    // for (1) an unbound MCP caller (no binding for its operation) and
    // (2) a caller whose agent workspace disagrees with the runtime workspace.
    let unbound_cred = "unbound-mcp-cred".to_owned();
    let unbound_op = OperationId::new();
    let resumed_runtime = runtime.mcp_callers[&cred_resumed_a].runtime.clone();
    runtime.mcp_callers.insert(
        unbound_cred.clone(),
        McpCaller {
            runtime: resumed_runtime.clone(),
            operation: unbound_op,
            child: None,
        },
    );
    assert_eq!(
        runtime.try_mcp_dispatch_context(&unbound_cred).unwrap(),
        None
    );
    runtime.notify_unread_inbox_reports(t0 + std::time::Duration::from_secs(710));
    runtime.mcp_callers.remove(&unbound_cred);

    let other_ws = WorkspaceId::new();
    let foreign_agent = runtime
        .dispatch
        .upsert_agent_by_runtime_model(
            other_ws,
            None,
            AgentProfileId::new("claude").unwrap(),
            ModelSelector::new("director").unwrap(),
        )
        .unwrap();
    let mismatch_op = OperationId::new();
    runtime
        .dispatch
        .upsert_binding(DispatchBinding {
            run_id: mismatch_op,
            caller: CallerRef {
                session_id: None,
                agent_id: foreign_agent.agent_id,
            },
            worker: WorkerRef {
                session_id: None,
                agent_id: foreign_agent.agent_id,
            },
        })
        .unwrap();
    let mismatch_cred = "mismatch-ws-cred".to_owned();
    runtime.mcp_callers.insert(
        mismatch_cred.clone(),
        McpCaller {
            runtime: resumed_runtime,
            operation: mismatch_op,
            child: None,
        },
    );
    assert_eq!(
        runtime.try_mcp_dispatch_context(&mismatch_cred).unwrap(),
        None
    );
    runtime.mcp_callers.remove(&mismatch_cred);

    // Verify cross-session Manager NoReport notice wording ("report to your caller").
    let mgr_session = SessionId::new();
    let mgr = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch_from(&ctx_b.caller, "mgr"),
            mgr_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let cred_mgr = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == mgr.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let ctx_mgr = runtime.mcp_dispatch_context(&cred_mgr).unwrap();
    let leaf_session = SessionId::new();
    let leaf = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch_from(&ctx_mgr.caller, "leaf"),
            leaf_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    pty_mut(&mut runtime).writes.clear();
    pty_mut(&mut runtime).selected = None;
    runtime.exit(&leaf.terminal, 1).unwrap();
    assert_eq!(pty(&runtime).selected, Some(mgr.terminal));
    let mgr_no_report = String::from_utf8_lossy(&pty(&runtime).writes).into_owned();
    assert!(mgr_no_report.contains("report to your caller"));
}

#[test]
#[allow(clippy::too_many_lines)] // Exercises direct child, duplicate claim, rogue pgid, orphan chain, inherited-pgid grandchild, and self-pgid grandchild against one spawn sequence.
fn claim_mcp_child_with_ancestors_accepts_grandchild_wrapper_and_rejects_rogue_lineage() {
    let mut runtime = runtime();
    pty_mut(&mut runtime).spawn_counter = Some(Arc::new(AtomicU32::new(99))); // pids 100, 101, 102
    let workspace = WorkspaceId::new();
    let root_scope = scope();

    let first = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope.clone())),
        )
        .unwrap();
    let first_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == first.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let first_pid = 100u32;
    let always_live = |_: u32, _: &str| true;
    assert_eq!(
        runtime
            .claim_mcp_child_with_ancestors(
                200,
                "direct-200",
                &[(first_pid, first_pid)],
                ConnectionId::new(),
                &always_live,
            )
            .unwrap(),
        first_cred
    );
    // Duplicate live claim for the same run is rejected.
    assert!(
        runtime
            .claim_mcp_child_with_ancestors(
                201,
                "dup-201",
                &[(first_pid, first_pid)],
                ConnectionId::new(),
                &always_live,
            )
            .is_err()
    );

    // Second agent (pid=101, pgid=101): grandchild behind wrapper (pid=350, pgid=101).
    let second = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope.clone())),
        )
        .unwrap();
    let second_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == second.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let second_pid = 101u32;
    // Rogue pgid on child breaks lineage -> rejected.
    assert!(
        runtime
            .claim_mcp_child_with_ancestors(
                400,
                "rogue-400",
                &[(399, 999), (second_pid, second_pid)],
                ConnectionId::new(),
                &always_live,
            )
            .is_err()
    );
    // Ancestors that never reach the agent pid -> rejected.
    assert!(
        runtime
            .claim_mcp_child_with_ancestors(
                401,
                "orphan-401",
                &[(399, second_pid), (1, 1)],
                ConnectionId::new(),
                &always_live,
            )
            .is_err()
    );
    // Grandchild with inherited pgid lineage -> accepted.
    assert_eq!(
        runtime
            .claim_mcp_child_with_ancestors(
                402,
                "grandchild-402",
                &[(350, second_pid), (second_pid, second_pid)],
                ConnectionId::new(),
                &always_live,
            )
            .unwrap(),
        second_cred
    );

    // Third agent (pid=102, pgid=102): grandchild that became its own process group leader.
    let third = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope)),
        )
        .unwrap();
    let third_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == third.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let third_pid = 102u32;
    assert_eq!(
        runtime
            .claim_mcp_child_with_ancestors(
                502,
                "self-pgid-grandchild-502",
                &[(501, 502), (third_pid, third_pid)],
                ConnectionId::new(),
                &always_live,
            )
            .unwrap(),
        third_cred
    );
}

#[test]
#[allow(clippy::too_many_lines)] // Verifies anchored recovery, all 4 fail-closed anchor checks, and end-to-end exact resume after binding pruning.
fn exact_resume_recovers_pruned_binding_from_daemon_anchors_and_fails_closed_otherwise() {
    let mut runtime = structured_claude_runtime();
    let workspace = WorkspaceId::new();
    let root_scope = scope();
    let dir = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope.clone())),
        )
        .unwrap();
    let dir_cred = runtime.mcp_callers.keys().next().unwrap().clone();
    runtime
        .report_agent_phase_with_session(
            &dir_cred,
            AgentPhase::Ready,
            Some(ProviderSessionId::new("director-pruned-session").unwrap()),
        )
        .unwrap();
    runtime.exit(&dir.terminal, 0).unwrap();
    let rt_ref = runtime
        .coordinator
        .runtime_for_terminal(&dir.terminal)
        .unwrap();
    let record = runtime.coordinator.record_for(&rt_ref).unwrap().clone();
    let orig_op = record.operation.operation_id;

    // Simulate RUN_RETENTION pruning by removing the binding from a synthetic
    // record pointing at an unstored operation_id while preserving valid anchors.
    let mut pruned = record.clone();
    pruned.operation.operation_id = OperationId::new();
    let recovered = runtime
        .source_binding_for_resume(&pruned)
        .unwrap()
        .expect("anchored record must recover DispatchBinding after RUN_RETENTION pruning");
    assert_eq!(recovered.run_id, pruned.operation.operation_id);
    assert_eq!(
        recovered.worker.agent_id,
        record.launch_provenance.as_ref().unwrap().agent_id.unwrap()
    );

    // Fail-closed checks: missing anchors, mismatched workspace/session, unknown agent, mismatched agent session.
    let mut no_owner = pruned.clone();
    no_owner.user_decision_owner = None;
    assert!(
        runtime
            .source_binding_for_resume(&no_owner)
            .unwrap()
            .is_none()
    );

    let mut wrong_ws = pruned.clone();
    wrong_ws.user_decision_owner.as_mut().unwrap().workspace_id = WorkspaceId::new();
    assert!(
        runtime
            .source_binding_for_resume(&wrong_ws)
            .unwrap()
            .is_none()
    );

    let mut wrong_owner_session = pruned.clone();
    wrong_owner_session
        .user_decision_owner
        .as_mut()
        .unwrap()
        .session_id = Some(SessionId::new());
    assert!(
        runtime
            .source_binding_for_resume(&wrong_owner_session)
            .unwrap()
            .is_none()
    );

    let mut unknown_agent = pruned.clone();
    unknown_agent.launch_provenance.as_mut().unwrap().agent_id = Some(AgentId::new());
    assert!(
        runtime
            .source_binding_for_resume(&unknown_agent)
            .unwrap()
            .is_none()
    );

    let session_agent = runtime
        .dispatch
        .upsert_agent_by_runtime_model(
            workspace,
            Some(SessionId::new()),
            AgentProfileId::new("claude").unwrap(),
            ModelSelector::new("default").unwrap(),
        )
        .unwrap();
    let mut wrong_session_agent = pruned.clone();
    wrong_session_agent
        .launch_provenance
        .as_mut()
        .unwrap()
        .agent_id = Some(session_agent.agent_id);
    assert!(
        runtime
            .source_binding_for_resume(&wrong_session_agent)
            .unwrap()
            .is_none()
    );

    // Simulate RUN_RETENTION pruning the finished run's binding while keeping
    // the Agent record durable, and verify `resume_exact` succeeds end-to-end.
    assert!(runtime.dispatch.binding(orig_op).unwrap().is_some());
    forget_dispatch_history(&runtime.dispatch, orig_op);
    assert!(runtime.dispatch.binding(orig_op).unwrap().is_none());
    let target = runtime
        .inventory(workspace)
        .resumable
        .into_iter()
        .find(|item| item.available)
        .and_then(|item| item.target)
        .unwrap();
    let resumed = runtime
        .resume_exact(
            &OperationId::new().to_string(),
            &target,
            &FakeScope(Ok(root_scope)),
        )
        .expect("exact resume must succeed using daemon anchors even after binding pruning");
    assert_eq!(resumed.terminal.workspace_id, workspace);
}

#[test]
fn prompt_with_caller_queues_delegated_prompt_and_live_cross_session_redispatch_guides_to_sleep() {
    let mut runtime = structured_claude_runtime();
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    runtime.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
    let worktree = tempfile::tempdir().unwrap();
    let workspace = WorkspaceId::new();

    let dir = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let dir_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == dir.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let dir_ctx = runtime.mcp_dispatch_context(&dir_cred).unwrap();

    let child_session = SessionId::new();
    let intent = DispatchIntent {
        workspace,
        session_name: "impl".into(),
        caller: dir_ctx.caller.clone(),
        agent: DispatchAgentIntent::New {
            runtime: AgentProfileId::new("claude").unwrap(),
            model: ModelSelector::new("test").unwrap(),
        },
        prompt: "initial".into(),
    };
    let worker = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &intent,
            child_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();

    // Cross-session re-dispatch while live must point to session_prompt / session_sleep.
    let err = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &intent,
            child_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unavailable);
    assert!(err.message.contains("session_prompt"));
    assert!(err.message.contains("session_sleep"));
    assert!(!err.message.contains("agent_message"));

    // Exit the worker so PromptMode::Queue stores a durable follow-up prompt with caller provenance.
    runtime.exit(&worker.terminal, 0).unwrap();

    // Queued prompt with caller records caller and operation_id on the durable prompt.
    let queue_op = OperationId::new();
    let delivery = runtime
        .prompt_with_caller(
            workspace,
            Some(child_session),
            "next-turn",
            PromptMode::Queue,
            Some((dir_ctx.caller.clone(), queue_op)),
        )
        .unwrap();
    assert!(delivery.queued);
    let queued = runtime
        .dispatch_store()
        .queued_prompt(workspace, Some(child_session))
        .unwrap()
        .unwrap();
    assert_eq!(queued.caller, Some(dir_ctx.caller.clone()));
    assert_eq!(
        runtime
            .dispatch_store()
            .reserve_delegation(&dir_ctx.caller, queue_op, 1)
            .unwrap(),
        usagi_core::infrastructure::store::dispatch::DelegationReservationOutcome::AlreadyAdmitted
    );
}

#[test]
#[allow(clippy::too_many_lines)] // Exercises 1st reminder + write failure + report clear, 2nd-end NoReport escalation + exit idempotency, and active-Manager deferral in one lifecycle.
fn unreported_delegated_turn_end_reminds_once_escalates_on_second_end_and_skips_active_managers() {
    let mut runtime = structured_claude_runtime();
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    runtime.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
    let worktree = tempfile::tempdir().unwrap();
    let workspace = WorkspaceId::new();
    let root_scope = configured_scope(worktree.path());

    let dir = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope)),
        )
        .unwrap();
    let dir_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == dir.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let dir_ctx = runtime.mcp_dispatch_context(&dir_cred).unwrap();

    // Self-bound Director ending a turn must never trigger a reminder or self NoReport.
    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_agent_phase(&dir_cred, AgentPhase::Ended)
        .unwrap();
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert_eq!(
        runtime.dispatch_store().inbox(&dir_ctx.caller).unwrap(),
        Vec::new()
    );

    let dispatch_from = |caller: &CallerRef, name: &str| DispatchIntent {
        workspace,
        session_name: name.into(),
        caller: caller.clone(),
        agent: DispatchAgentIntent::New {
            runtime: AgentProfileId::new("claude").unwrap(),
            model: ModelSelector::new("test").unwrap(),
        },
        prompt: format!("work-{name}"),
    };

    // 1. Worker A: write failure on 1st Ended must NOT mark reminded; succeeding 1st Ended nudges once;
    // calling agent_complete clears reminder and a post-completion Ended does nothing.
    let reminded_session = SessionId::new();
    let reminded_op = OperationId::new();
    let reminded_worker = runtime
        .dispatch(
            &reminded_op.to_string(),
            &dispatch_from(&dir_ctx.caller, "wa"),
            reminded_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let reminded_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == reminded_worker.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();

    pty_mut(&mut runtime).writes.clear();
    exercise_stopped_turns(&mut runtime, &reminded_cred);
    assert!(!runtime.unreported_end_reminded.contains(&reminded_op));
    assert_eq!(pty(&runtime).writes.len(), 0);
    pty_mut(&mut runtime).write_failure = true;
    runtime
        .report_agent_phase(&reminded_cred, AgentPhase::Ended)
        .unwrap();
    assert!(!runtime.unreported_end_reminded.contains(&reminded_op));
    pty_mut(&mut runtime).write_failure = false;

    runtime
        .report_agent_phase(&reminded_cred, AgentPhase::Ended)
        .unwrap();
    assert!(runtime.unreported_end_reminded.contains(&reminded_op));
    assert_eq!(
        pty(&runtime).selected,
        Some(reminded_worker.terminal.clone())
    );
    let nudge = String::from_utf8_lossy(&pty(&runtime).writes).into_owned();
    assert!(nudge.contains("agent_complete"));
    assert!(nudge.contains("agent_fail"));
    assert_eq!(
        runtime.dispatch_store().inbox(&dir_ctx.caller).unwrap(),
        Vec::new()
    );

    runtime
        .report_from_mcp(
            &reminded_cred,
            None,
            InboxKind::Completed,
            "wa-done".into(),
            None,
        )
        .unwrap();
    assert!(!runtime.unreported_end_reminded.contains(&reminded_op));

    // A later Ended after completion is a no-op.
    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_agent_phase(&reminded_cred, AgentPhase::Ended)
        .unwrap();
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);

    // 2. Worker B: 1st Ended reminds; 2nd unreported Ended commits NoReport, transitions run to NoReport
    // and agent to Idle, wakes Director, and later process exit does NOT duplicate NoReport.
    let silent_session = SessionId::new();
    let silent_op = OperationId::new();
    let silent_worker = runtime
        .dispatch(
            &silent_op.to_string(),
            &dispatch_from(&dir_ctx.caller, "wb"),
            silent_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let silent_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == silent_worker.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let silent_ctx = runtime.mcp_dispatch_context(&silent_cred).unwrap();

    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_agent_phase(&silent_cred, AgentPhase::Ended)
        .unwrap();
    assert!(runtime.unreported_end_reminded.contains(&silent_op));

    pty_mut(&mut runtime).writes.clear();
    pty_mut(&mut runtime).selected = None;
    runtime
        .report_agent_phase(&silent_cred, AgentPhase::Ended)
        .unwrap();
    assert!(!runtime.unreported_end_reminded.contains(&silent_op));
    assert_eq!(
        runtime
            .dispatch_store()
            .run(silent_op)
            .unwrap()
            .unwrap()
            .status,
        RunStatus::NoReport
    );
    assert_eq!(
        runtime
            .dispatch_store()
            .agent_in_workspace(workspace, silent_ctx.caller.agent_id)
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Idle
    );
    let inbox = runtime.dispatch_store().inbox(&dir_ctx.caller).unwrap();
    assert_eq!(inbox.len(), 2);
    assert_eq!(inbox[1].run_id, silent_op);
    assert_eq!(inbox[1].kind, InboxKind::NoReport);
    assert_eq!(
        inbox[1].summary,
        "worker ended its turn without a completion report"
    );
    assert_eq!(pty(&runtime).selected, Some(dir.terminal.clone()));
    assert!(String::from_utf8_lossy(&pty(&runtime).writes).contains("stopped without reporting"));

    // Exiting Worker B later must not append a duplicate NoReport.
    runtime.exit(&silent_worker.terminal, 0).unwrap();
    assert_eq!(
        runtime
            .dispatch_store()
            .inbox(&dir_ctx.caller)
            .unwrap()
            .len(),
        2
    );

    // 3. Hierarchical Manager with an active child OR unread child report must NOT be reminded or escalated.
    let manager_session = SessionId::new();
    let mgr_op = OperationId::new();
    let mgr = runtime
        .dispatch(
            &mgr_op.to_string(),
            &dispatch_from(&dir_ctx.caller, "mgr"),
            manager_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let cred_mgr = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == mgr.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let mgr_ctx = runtime.mcp_dispatch_context(&cred_mgr).unwrap();

    // Manager is mid-turn, delegates a leaf worker, then ends its turn to wait for leaf.
    runtime
        .report_agent_phase(&cred_mgr, AgentPhase::Running)
        .unwrap();
    let leaf_session = SessionId::new();
    let leaf = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &dispatch_from(&mgr_ctx.caller, "leaf"),
            leaf_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let cred_leaf = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == leaf.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();

    // Even if Manager had a stale reminder, active child clears it and suppresses nudging.
    runtime.unreported_end_reminded.insert(mgr_op);
    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_agent_phase(&cred_mgr, AgentPhase::Ended)
        .unwrap();
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert!(!runtime.unreported_end_reminded.contains(&mgr_op));

    // Manager goes Running again; leaf completes while Manager is busy -> deferred in inbox.
    // When Manager ends its turn, unread child report suppresses the unreported-end nudge AND wakes Manager immediately.
    runtime
        .report_agent_phase(&cred_mgr, AgentPhase::Running)
        .unwrap();
    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_from_mcp(
            &cred_leaf,
            None,
            InboxKind::Completed,
            "leaf-ok".into(),
            None,
        )
        .unwrap();
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);

    runtime
        .report_agent_phase(&cred_mgr, AgentPhase::Ended)
        .unwrap();
    assert!(!runtime.unreported_end_reminded.contains(&mgr_op));
    let mgr_wake = String::from_utf8_lossy(&pty(&runtime).writes).into_owned();
    assert!(mgr_wake.contains("leaf-ok"));
    assert!(!mgr_wake.contains("Your turn ended without reporting"));

    // Once Manager acknowledges leaf's report (read=true) with no active children left,
    // ending a turn without reporting to Director must now trigger the 1-shot reminder.
    let mgr_page = runtime
        .dispatch_store()
        .inbox_page(&mgr_ctx.caller, None, 10, true, None)
        .unwrap();
    runtime
        .dispatch_store()
        .ack_inbox(&mgr_ctx.caller, mgr_page.next_cursor)
        .unwrap();
    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_agent_phase(&cred_mgr, AgentPhase::Ended)
        .unwrap();
    assert!(runtime.unreported_end_reminded.contains(&mgr_op));
    assert!(
        String::from_utf8_lossy(&pty(&runtime).writes).contains("agent_complete"),
        "Manager with only read child reports and no active children must be reminded to report"
    );

    // 4. Partial-commit recovery: if an inbox report for `precommitted_op` is already committed while
    // the run record is still Running, `Ended` must NOT remind or append a duplicate NoReport.
    let precommitted_session = SessionId::new();
    let precommitted_op = OperationId::new();
    let precommitted_worker = runtime
        .dispatch(
            &precommitted_op.to_string(),
            &dispatch_from(&dir_ctx.caller, "wc"),
            precommitted_session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let precommitted_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == precommitted_worker.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let precommitted_ctx = runtime.mcp_dispatch_context(&precommitted_cred).unwrap();
    runtime
        .dispatch_store()
        .append_inbox(
            &dir_ctx.caller,
            usagi_core::domain::agent::InboxMessage {
                run_id: precommitted_op,
                from: usagi_core::domain::agent::WorkerRef {
                    session_id: Some(precommitted_session),
                    agent_id: precommitted_ctx.caller.agent_id,
                },
                kind: InboxKind::Completed,
                summary: "pre-committed-before-run-transition".into(),
                result: None,
                created_at: Utc::now(),
                read: false,
            },
        )
        .unwrap();
    runtime.unreported_end_reminded.insert(precommitted_op);
    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_agent_phase(&precommitted_cred, AgentPhase::Ended)
        .unwrap();
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert!(!runtime.unreported_end_reminded.contains(&precommitted_op));
    assert_eq!(
        runtime
            .dispatch_store()
            .run(precommitted_op)
            .unwrap()
            .unwrap()
            .status,
        RunStatus::Completed
    );

    // 5. Closing or sleeping a reminded runtime prunes its stale reminder entry.
    assert!(runtime.unreported_end_reminded.contains(&mgr_op));
    runtime.clear_runtime_tracking(&std::collections::BTreeSet::from([mgr
        .runtime
        .agent_runtime_id
        .as_str()]));
    assert!(!runtime.unreported_end_reminded.contains(&mgr_op));
    pty_mut(&mut runtime).terminate_success = true;
    runtime.unreported_end_reminded.insert(precommitted_op);
    assert_eq!(runtime.close_session(precommitted_session).unwrap(), 1);
    assert!(!runtime.unreported_end_reminded.contains(&precommitted_op));
}

#[test]
fn authenticated_live_prompt_rejects_terminal_delegated_runs_while_allowing_running_and_manual() {
    let mut runtime = structured_claude_runtime();
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    runtime.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
    let worktree = tempfile::tempdir().unwrap();
    let workspace = WorkspaceId::new();

    let dir = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let dir_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == dir.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let dir_ctx = runtime.mcp_dispatch_context(&dir_cred).unwrap();

    let session = SessionId::new();
    let worker = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &DispatchIntent {
                workspace,
                session_name: "impl".into(),
                caller: dir_ctx.caller.clone(),
                agent: DispatchAgentIntent::New {
                    runtime: AgentProfileId::new("claude").unwrap(),
                    model: ModelSelector::new("test").unwrap(),
                },
                prompt: "initial".into(),
            },
            session,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let worker_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == worker.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();

    // Mid-task authenticated live prompt (run still Running) succeeds.
    pty_mut(&mut runtime).writes.clear();
    let mid_task = runtime
        .prompt_with_caller(
            workspace,
            Some(session),
            "also add edge-case tests",
            PromptMode::Live,
            Some((dir_ctx.caller.clone(), OperationId::new())),
        )
        .unwrap();
    assert!(!mid_task.queued);
    assert!(String::from_utf8_lossy(&pty(&runtime).writes).contains("also add edge-case tests"));

    // Worker finishes its delegated run (still live in PTY).
    runtime
        .report_from_mcp(
            &worker_cred,
            None,
            InboxKind::Completed,
            "finished-v1".into(),
            None,
        )
        .unwrap();

    // Authenticated live prompt on the completed delegated run must fail closed with guidance to sleep + dispatch.
    let err = runtime
        .prompt_with_caller(
            workspace,
            Some(session),
            "start second task without sleeping",
            PromptMode::Live,
            Some((dir_ctx.caller.clone(), OperationId::new())),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RevisionConflict);
    assert!(err.message.contains("session_sleep"));
    assert!(err.message.contains("session_dispatch"));

    // Manual operator live prompt (delegation = None) on the same live PTY remains allowed.
    pty_mut(&mut runtime).writes.clear();
    let manual = runtime
        .prompt_with_caller(
            workspace,
            Some(session),
            "manual operator note",
            PromptMode::Live,
            None,
        )
        .unwrap();
    assert!(!manual.queued);
    assert!(String::from_utf8_lossy(&pty(&runtime).writes).contains("manual operator note"));
}

#[test]
#[allow(clippy::too_many_lines)] // Verifies busy/waiting deferral, immediate flush on Ended/Ready, and AGY non-SessionStart compatibility.
fn wake_delivery_defers_while_caller_is_busy_or_booting_and_flushes_on_ended_or_ready() {
    let mut runtime = structured_claude_runtime();
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    runtime.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
    let worktree = tempfile::tempdir().unwrap();
    let workspace = WorkspaceId::new();
    let root_scope = configured_scope(worktree.path());

    let dir = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(root_scope.clone())),
        )
        .unwrap();
    let dir_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == dir.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let dir_ctx = runtime.mcp_dispatch_context(&dir_cred).unwrap();
    let session_id = ProviderSessionId::new("claude-root-phase-gate").unwrap();
    runtime
        .report_agent_phase_with_session(&dir_cred, AgentPhase::Ready, Some(session_id))
        .unwrap();

    // Director enters Running (mid-turn) and delegates child W1.
    runtime
        .report_agent_phase(&dir_cred, AgentPhase::Running)
        .unwrap();
    let s1 = SessionId::new();
    let w1_op = OperationId::new();
    let w1 = runtime
        .dispatch(
            &w1_op.to_string(),
            &DispatchIntent {
                workspace,
                session_name: "w1".into(),
                caller: dir_ctx.caller.clone(),
                agent: DispatchAgentIntent::New {
                    runtime: AgentProfileId::new("claude").unwrap(),
                    model: ModelSelector::new("test").unwrap(),
                },
                prompt: "task-1".into(),
            },
            s1,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let cred_w1 = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == w1.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();

    // W1 finishes while Director is Running -> must defer (no PTY write, not marked notified).
    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_from_mcp(&cred_w1, None, InboxKind::Completed, "done-w1".into(), None)
        .unwrap();
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    assert!(!runtime.inbox_wake_notified.contains_key(&w1_op));

    // Director enters Waiting -> periodic maintenance must STILL defer.
    runtime
        .report_agent_phase(&dir_cred, AgentPhase::Waiting)
        .unwrap();
    runtime.notify_unread_inbox_reports(std::time::Instant::now());
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);

    // Director finishes its turn (Ended) -> unread report flushes immediately.
    runtime
        .report_agent_phase(&dir_cred, AgentPhase::Ended)
        .unwrap();
    assert_eq!(pty(&runtime).selected, Some(dir.terminal.clone()));
    assert!(String::from_utf8_lossy(&pty(&runtime).writes).contains("done-w1"));

    // Ack W1, launch W2, stop & exact-resume Director while W2 is still running, then complete W2 BEFORE Ready.
    let page = runtime
        .dispatch_store()
        .inbox_page(&dir_ctx.caller, None, 10, true, None)
        .unwrap();
    runtime
        .dispatch_store()
        .ack_inbox(&dir_ctx.caller, page.next_cursor)
        .unwrap();
    let s2 = SessionId::new();
    let w2 = runtime
        .dispatch(
            &OperationId::new().to_string(),
            &DispatchIntent {
                workspace,
                session_name: "w2".into(),
                caller: dir_ctx.caller.clone(),
                agent: DispatchAgentIntent::New {
                    runtime: AgentProfileId::new("claude").unwrap(),
                    model: ModelSelector::new("test").unwrap(),
                },
                prompt: "task-2".into(),
            },
            s2,
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let cred_w2 = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == w2.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    runtime.exit(&dir.terminal, 0).unwrap();
    let target = runtime
        .inventory(workspace)
        .resumable
        .into_iter()
        .find(|item| item.available && item.target.is_some())
        .and_then(|item| item.target)
        .unwrap();
    let resumed = runtime
        .resume_exact(
            &OperationId::new().to_string(),
            &target,
            &FakeScope(Ok(root_scope)),
        )
        .unwrap();
    let resumed_cred = runtime
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == resumed.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();

    // W2 completes while resumed Claude Director has not yet reported Ready -> wake_caller_for_report defers cleanly.
    pty_mut(&mut runtime).writes.clear();
    runtime
        .report_from_mcp(&cred_w2, None, InboxKind::Completed, "done-w2".into(), None)
        .unwrap();
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);

    // Ready arrives -> W2's report is immediately delivered to resumed Director.
    runtime
        .report_agent_phase(&resumed_cred, AgentPhase::Ready)
        .unwrap();
    assert_eq!(pty(&runtime).selected, Some(resumed.terminal));
    assert!(String::from_utf8_lossy(&pty(&runtime).writes).contains("done-w2"));

    // AGY has no SessionStart hook (`Ready`): even alongside a live Claude child worker in
    // the same daemon (which DOES report SessionStart), notify_unread_inbox_reports must resolve
    // the exact AGY runtime_id and deliver when phase == None, while deferring during `Running`
    // until `Ended`.
    let mut mixed_registry = claude_registry();
    let agy_adapter = AgyAdapter::new(FakeAgentAgyProvisioner);
    mixed_registry
        .register(agy_adapter.profile().clone(), Box::new(agy_adapter))
        .unwrap();
    let mut agy = AgentRuntime::with_dispatch_and_locator(
        DaemonGeneration::new(),
        mixed_registry,
        Store::default(),
        Journal::default(),
        Pty::default(),
        AgentProfileId::new("agy").unwrap(),
        Geometry { cols: 80, rows: 24 },
        DispatchStore::new(tempfile::tempdir().unwrap().keep()),
        PathExecutableLocator,
    );
    let agy_fixture = tempfile::tempdir().unwrap();
    std::fs::write(agy_fixture.path().join("agy"), "fixture").unwrap();
    std::fs::write(agy_fixture.path().join("claude"), "fixture").unwrap();
    agy.locator = Box::new(FixtureLocator(agy_fixture.path().to_path_buf()));
    let agy_ws = WorkspaceId::new();
    let agy_worktree = tempfile::tempdir().unwrap();
    let agy_scope = || ResolvedAgentScope {
        worktree_id: WorktreeId::new(),
        working_directory: agy_worktree.path().to_path_buf(),
    };
    let agy_dir = agy
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace: agy_ws,
                session: None,
                profile: Some(AgentProfileId::new("agy").unwrap()),
                model: None,
            },
            &FakeScope(Ok(agy_scope())),
        )
        .unwrap();
    let agy_cred = agy
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == agy_dir.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    let agy_ctx = agy.mcp_dispatch_context(&agy_cred).unwrap();
    let agy_child_session = SessionId::new();
    let agy_child = agy
        .dispatch(
            &OperationId::new().to_string(),
            &DispatchIntent {
                workspace: agy_ws,
                session_name: "claude-under-agy".into(),
                caller: agy_ctx.caller.clone(),
                agent: DispatchAgentIntent::New {
                    runtime: AgentProfileId::new("claude").unwrap(),
                    model: ModelSelector::new("default").unwrap(),
                },
                prompt: "mixed-provider-work".into(),
            },
            agy_child_session,
            &FakeScope(Ok(agy_scope())),
        )
        .unwrap();
    let agy_child_cred = agy
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == agy_child.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();

    // Seed an unread report directly while AGY has reported_phases == None (no SessionStart hook):
    // notify_unread_inbox_reports delivers without deadlocking on Ready.
    let synthetic_run = OperationId::new();
    agy.dispatch_store()
        .append_inbox(
            &agy_ctx.caller,
            usagi_core::domain::agent::InboxMessage {
                run_id: synthetic_run,
                from: usagi_core::domain::agent::WorkerRef {
                    session_id: Some(agy_child_session),
                    agent_id: agy
                        .mcp_dispatch_context(&agy_child_cred)
                        .unwrap()
                        .caller
                        .agent_id,
                },
                kind: InboxKind::Completed,
                summary: "agy-without-session-start".into(),
                result: None,
                created_at: Utc::now(),
                read: false,
            },
        )
        .unwrap();
    pty_mut(&mut agy).writes.clear();
    agy.notify_unread_inbox_reports(std::time::Instant::now());
    assert!(String::from_utf8_lossy(&pty(&agy).writes).contains("agy-without-session-start"));

    // When AGY IS mid-turn (`Running`), child completion defers until AGY reports `Ended`.
    agy.report_agent_phase(&agy_cred, AgentPhase::Running)
        .unwrap();
    pty_mut(&mut agy).writes.clear();
    agy.report_from_mcp(
        &agy_child_cred,
        None,
        InboxKind::Completed,
        "agy-deferred".into(),
        None,
    )
    .unwrap();
    assert_eq!(pty(&agy).writes, [] as [u8; 0]);
    agy.report_agent_phase(&agy_cred, AgentPhase::Ended)
        .unwrap();
    assert!(String::from_utf8_lossy(&pty(&agy).writes).contains("agy-deferred"));

    // `live_caller_runtime` matches only the exact (session, agent_id) live runtime.
    assert_eq!(
        agy.live_caller_runtime(agy_ws, None, agy_ctx.caller.agent_id),
        Some((agy_dir.runtime.agent_runtime_id, false))
    );
    assert_eq!(
        agy.live_caller_runtime(agy_ws, Some(agy_child_session), agy_ctx.caller.agent_id),
        None
    );
    assert_eq!(
        agy.live_caller_runtime(agy_ws, None, usagi_core::domain::id::AgentId::new()),
        None
    );
}

#[test]
fn sanitize_wake_summary_handles_escape_control_whitespace_and_truncation() {
    assert_eq!(AgentRuntime::sanitize_wake_summary("clean ok"), "clean ok");
    assert_eq!(
        AgentRuntime::sanitize_wake_summary(
            "  \x1b[31mred\x1b[0m\t\x1b]0;title\x07\r\nnext\x1b]2;st\x1b\\ \x1bM\x03\x00\x7fline\u{00a0}end\x1b"
        ),
        "red next line end"
    );
    assert_eq!(
        AgentRuntime::sanitize_wake_summary(" \r\n\t\x03\x1b[2J\x1b]0;x\x07\x1b "),
        "(see inbox)"
    );
    let exact_200 = "a".repeat(200);
    assert_eq!(AgentRuntime::sanitize_wake_summary(&exact_200), exact_200);
    let over_200 = "a".repeat(201);
    assert_eq!(
        AgentRuntime::sanitize_wake_summary(&over_200),
        format!("{exact_200}…")
    );
    let space_at_200 = format!("{} b", "a".repeat(199));
    assert_eq!(
        AgentRuntime::sanitize_wake_summary(&space_at_200),
        format!("{}…", "a".repeat(199))
    );
    let fits_with_space = format!("{} b", "a".repeat(198));
    assert_eq!(
        AgentRuntime::sanitize_wake_summary(&fits_with_space),
        fits_with_space
    );
    // Spaces count toward the 200-char limit (kills `count += 1` -> `-=` / `*=` mutants).
    let overflows_after_space = format!("{} bc", "a".repeat(198));
    assert_eq!(
        AgentRuntime::sanitize_wake_summary(&overflows_after_space),
        format!("{} b…", "a".repeat(198))
    );
    // OSC containing literal `\` and non-ST `\x1bX` must not terminate early before `\x1b\\` (kills `&&` -> `||`).
    assert_eq!(
        AgentRuntime::sanitize_wake_summary("pre\x1b]2;dir\\name\x1bXstill-osc\x1b\\post"),
        "prepost"
    );
    // Double-ESC must not disable CSI stripping, and ESC before newline must preserve word separation.
    assert_eq!(
        AgentRuntime::sanitize_wake_summary("\x1b\x1b[31mred\x1b\nnext"),
        "red next"
    );
    // Unterminated CSI/OSC drop safely; C1 controls and BiDi overrides are stripped.
    assert_eq!(AgentRuntime::sanitize_wake_summary("ok\x1b[31"), "ok");
    assert_eq!(AgentRuntime::sanitize_wake_summary("ok\x1b]0;title"), "ok");
    assert_eq!(
        AgentRuntime::sanitize_wake_summary("safe\u{009b}\u{202e}text\u{2066}x\u{2069}"),
        "safetextx"
    );
    // Multibyte UTF-8 truncates cleanly at 200 Unicode scalar boundaries.
    let jp_200 = "あ".repeat(200);
    let jp_201 = "あ".repeat(201);
    assert_eq!(
        AgentRuntime::sanitize_wake_summary(&jp_201),
        format!("{jp_200}…")
    );
}

#[test]
fn child_report_wake_sanitizes_pty_notice_while_preserving_verbatim_inbox() {
    let mut rt = structured_claude_runtime();
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    rt.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
    let worktree = tempfile::tempdir().unwrap();
    let ws = WorkspaceId::new();
    let cred_for = |rt: &AgentRuntime, terminal: &TerminalRef| {
        rt.mcp_callers
            .iter()
            .find(|(_, caller)| caller.runtime.terminal == *terminal)
            .map(|(cred, _)| cred.clone())
            .unwrap()
    };
    let root_admit = rt
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace: ws,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(configured_scope(worktree.path()))),
        )
        .unwrap();
    let root_cred = cred_for(&rt, &root_admit.terminal);
    let root_ctx = rt.mcp_dispatch_context(&root_cred).unwrap();
    rt.report_agent_phase(&root_cred, AgentPhase::Ready)
        .unwrap();

    let dispatch_child = |rt: &mut AgentRuntime, name: &str, caller: CallerRef| {
        let admit = rt
            .dispatch(
                &OperationId::new().to_string(),
                &DispatchIntent {
                    workspace: ws,
                    session_name: name.into(),
                    caller,
                    agent: DispatchAgentIntent::New {
                        runtime: AgentProfileId::new("claude").unwrap(),
                        model: ModelSelector::new("test").unwrap(),
                    },
                    prompt: name.into(),
                },
                SessionId::new(),
                &FakeScope(Ok(configured_scope(worktree.path()))),
            )
            .unwrap();
        cred_for(rt, &admit.terminal)
    };
    let mgr_cred = dispatch_child(&mut rt, "mgr", root_ctx.caller.clone());
    let mgr_ctx = rt.mcp_dispatch_context(&mgr_cred).unwrap();
    rt.report_agent_phase(&mgr_cred, AgentPhase::Ready).unwrap();
    let leaf_cred = dispatch_child(&mut rt, "leaf", mgr_ctx.caller.clone());

    let raw_summary = "line1\r\n\x03\x1b[31mline2\x1b[0m\nline3";
    for (child_cred, parent_caller, kind) in [
        (&leaf_cred, &mgr_ctx.caller, InboxKind::Completed),
        (&mgr_cred, &root_ctx.caller, InboxKind::Failed),
    ] {
        pty_mut(&mut rt).writes.clear();
        rt.report_from_mcp(child_cred, None, kind, raw_summary.to_owned(), None)
            .unwrap();
        let wake = String::from_utf8_lossy(&pty(&rt).writes).into_owned();
        assert!(wake.contains("Summary: line1 line2 line3"), "{wake:?}");
        assert!(!wake.contains('\x03'));
        assert!(!wake.contains('\x1b'));
        assert!(!wake.contains('\n'));
        assert_eq!(wake.matches('\r').count(), 1);
        let inbox = rt.dispatch_store().inbox(parent_caller).unwrap();
        assert_eq!(inbox[0].summary, raw_summary);
    }
}

#[test]
fn root_phase_prioritizes_live_root_attention_and_ignores_exited_or_foreign_roots() {
    let mut rt = runtime();
    let ws = WorkspaceId::new();
    let other_ws = WorkspaceId::new();
    let launch_cred =
        |rt: &mut AgentRuntime, workspace: WorkspaceId, session: Option<SessionId>| {
            let admit = rt
                .launch(
                    &OperationId::new().to_string(),
                    &AgentLaunchIntent {
                        workspace,
                        session,
                        profile: None,
                        model: None,
                    },
                    &FakeScope(Ok(scope())),
                )
                .unwrap();
            let cred = rt
                .mcp_callers
                .iter()
                .find(|(_, caller)| caller.runtime.terminal == admit.terminal)
                .map(|(cred, _)| cred.clone())
                .unwrap();
            (admit.terminal, cred)
        };

    assert_eq!(rt.root_phase(ws), AgentPhase::Absent);

    let (_, foreign_cred) = launch_cred(&mut rt, other_ws, None);
    rt.report_agent_phase(&foreign_cred, AgentPhase::Waiting)
        .unwrap();
    let (_, session_cred) = launch_cred(&mut rt, ws, Some(SessionId::new()));
    rt.report_agent_phase(&session_cred, AgentPhase::Waiting)
        .unwrap();
    assert_eq!(rt.root_phase(ws), AgentPhase::Absent);

    let (root1_term, cred1) = launch_cred(&mut rt, ws, None);
    assert_eq!(rt.root_phase(ws), AgentPhase::Ready);

    rt.report_agent_phase(&cred1, AgentPhase::Exited).unwrap();
    assert_eq!(rt.root_phase(ws), AgentPhase::Exited);

    let (root2_term, cred2) = launch_cred(&mut rt, ws, None);
    assert_eq!(rt.root_phase(ws), AgentPhase::Ready);
    rt.report_agent_phase(&cred2, AgentPhase::Ended).unwrap();
    assert_eq!(rt.root_phase(ws), AgentPhase::Ended);

    rt.report_agent_phase(&cred1, AgentPhase::Ready).unwrap();
    assert_eq!(rt.root_phase(ws), AgentPhase::Ready);
    rt.report_agent_phase(&cred1, AgentPhase::Running).unwrap();
    assert_eq!(rt.root_phase(ws), AgentPhase::Running);
    rt.report_agent_phase(&cred2, AgentPhase::Waiting).unwrap();
    assert_eq!(rt.root_phase(ws), AgentPhase::Waiting);

    rt.exit(&root2_term, 0).unwrap();
    assert_eq!(rt.root_phase(ws), AgentPhase::Running);
    rt.exit(&root1_term, 0).unwrap();
    assert_eq!(rt.root_phase(ws), AgentPhase::Absent);
}

#[test]
fn mcp_child_matches_process_lineage_verifies_every_intermediate_wrapper_pgid() {
    use super::super::mcp_child_matches_process_lineage;

    // Missing provider anchor is always rejected.
    assert!(!mcp_child_matches_process_lineage(
        100,
        100,
        300,
        &[(200, 100), (1, 1)]
    ));

    // Direct child: inherits provider pgid OR leads its own pgid -> allowed; foreign pgid -> rejected.
    assert!(mcp_child_matches_process_lineage(
        100,
        100,
        300,
        &[(100, 100)]
    ));
    assert!(mcp_child_matches_process_lineage(
        100,
        100,
        300,
        &[(100, 300)]
    ));
    assert!(!mcp_child_matches_process_lineage(
        100,
        100,
        300,
        &[(100, 999)]
    ));

    // 2-hop wrapper (`provider=100(pgid=100) -> wrapper=200(pgid=200) -> child=300(pgid=200)`):
    // wrapper leads its own pgid and child inherits wrapper's pgid -> MUST pass
    // (kills `for hop in 0..=0` and removing `allowed_groups.push(hop_pid)`).
    assert!(mcp_child_matches_process_lineage(
        100,
        100,
        300,
        &[(200, 200), (100, 200)]
    ));

    // 2-hop hijacked wrapper (`provider=100(pgid=100) -> wrapper=200(pgid=999) -> child=300(pgid=300)`):
    // child leads its own pgid, but intermediate wrapper sits in unrelated pgid 999 -> MUST fail
    // (kills `for hop in 0..=0`!).
    assert!(!mcp_child_matches_process_lineage(
        100,
        100,
        300,
        &[(200, 300), (100, 999)]
    ));

    // 3-hop chain (`100(100) -> w1=200(200) -> w2=250(200) -> child=300(200)`): allowed;
    // hijacking w2 to unrelated pgid 777 fails even when w1 and child have valid pgids.
    assert!(mcp_child_matches_process_lineage(
        100,
        100,
        300,
        &[(250, 200), (200, 200), (100, 200)]
    ));
    assert!(!mcp_child_matches_process_lineage(
        100,
        100,
        300,
        &[(250, 300), (200, 777), (100, 200)]
    ));
}

#[test]
fn peer_is_stopped_except_classifies_every_runtime_state_variant() {
    use crate::usecase::generation::TerminalState;
    use crate::usecase::runtime::{ReconcileState, RuntimeState};

    let mut rt = runtime();
    let ws = WorkspaceId::new();
    let session = SessionId::new();
    let admission = rt
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace: ws,
                session: Some(session),
                profile: None,
                model: None,
            },
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    let rt_ref = rt
        .coordinator
        .runtime_for_terminal(&admission.terminal)
        .unwrap();
    let record = rt.coordinator.record_for(&rt_ref).unwrap().clone();
    let agent_id = record.launch_provenance.unwrap().agent_id.unwrap();
    let run_id = record.operation.operation_id;

    for (state, ownership_state, expected_stopped) in [
        (RuntimeState::Running, TerminalState::Available, false),
        (
            RuntimeState::Reserved,
            TerminalState::IdentityUnknown,
            false,
        ),
        (
            RuntimeState::ReconcileRequired(ReconcileState::OrphanRunning),
            TerminalState::OrphanRunning,
            false,
        ),
        (RuntimeState::Exited, TerminalState::Terminated, true),
        (RuntimeState::Sleeping, TerminalState::Terminated, true),
        (
            RuntimeState::Interrupted,
            TerminalState::IdentityUnknown,
            true,
        ),
        (RuntimeState::Reclaimed, TerminalState::Lost, true),
        (RuntimeState::SpawnFailed, TerminalState::Lost, true),
    ] {
        let mut snapshot = rt.coordinator.snapshot();
        snapshot.records[0].state = state;
        snapshot.generation.terminals[0].state = ownership_state;
        rt.coordinator = RuntimeCoordinator::hydrate(snapshot, 8, 64 * 1024, 64).unwrap();
        assert_eq!(
            rt.peer_is_stopped_except(agent_id, None).unwrap(),
            expected_stopped,
            "state={state:?}"
        );
        // Excluding `Some(run_id)` ignores the agent's own source run regardless of state.
        assert!(rt.peer_is_stopped_except(agent_id, Some(run_id)).unwrap());
    }
}

#[test]
fn fresh_root_director_mints_new_agent_id_when_prior_run_or_coordinator_record_exists() {
    let mut rt = runtime();
    let ws = WorkspaceId::new();
    let first = rt
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace: ws,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    let first_ref = rt
        .coordinator
        .runtime_for_terminal(&first.terminal)
        .unwrap();
    let first_agent = rt
        .coordinator
        .record_for(&first_ref)
        .unwrap()
        .launch_provenance
        .as_ref()
        .unwrap()
        .agent_id
        .unwrap();
    rt.exit(&first.terminal, 0).unwrap();

    // Case 1: prior root Director exited (both dispatch run AND coordinator record exist).
    let second = rt
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace: ws,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    let second_ref = rt
        .coordinator
        .runtime_for_terminal(&second.terminal)
        .unwrap();
    let second_agent = rt
        .coordinator
        .record_for(&second_ref)
        .unwrap()
        .launch_provenance
        .as_ref()
        .unwrap()
        .agent_id
        .unwrap();
    assert_ne!(second_agent, first_agent);
    rt.exit(&second.terminal, 0).unwrap();

    // Case 2: after retention only the coordinator can prove that each
    // of the two durable Director identities had a prior conversation.
    for admission in [&first, &second] {
        forget_dispatch_history(
            &rt.dispatch,
            OperationId::parse(&admission.operation_id).unwrap(),
        );
    }
    assert_eq!(rt.dispatch.runs().unwrap(), [] as [DispatchRun; 0]);
    assert_eq!(rt.dispatch.agents_in_workspace(ws).unwrap().len(), 2);

    let third = rt
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace: ws,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    let third_ref = rt
        .coordinator
        .runtime_for_terminal(&third.terminal)
        .unwrap();
    let third_agent = rt
        .coordinator
        .record_for(&third_ref)
        .unwrap()
        .launch_provenance
        .as_ref()
        .unwrap()
        .agent_id
        .unwrap();
    assert_ne!(third_agent, first_agent);
    assert_ne!(third_agent, second_agent);
}

fn exercise_stopped_turns(runtime: &mut AgentRuntime, cred: &str) {
    use usagi_core::domain::session_lifecycle::HookTurn;
    let stamp = |started_us, n| {
        Some(HookTurn {
            started_us,
            fingerprint: Some([n; 32]),
        })
    };
    let id = runtime.mcp_callers[cred].runtime.agent_runtime_id;
    runtime
        .report_hook_phase(cred, AgentPhase::Running, None, stamp(2, 2))
        .unwrap();
    for stale in [stamp(1, 2), stamp(3, 1)] {
        runtime
            .report_hook_phase(cred, AgentPhase::Paused, None, stale)
            .unwrap();
        assert_eq!(runtime.reported_phases[&id], AgentPhase::Running);
    }
    for phase in [
        AgentPhase::Paused,
        AgentPhase::RateLimited,
        AgentPhase::AuthFailed,
        AgentPhase::TurnFailed,
    ] {
        runtime
            .report_hook_phase(cred, phase, None, stamp(4, 2))
            .unwrap();
        assert_eq!(runtime.reported_phases[&id], phase);

        assert_eq!(super::super::reported_phase(phase).0, 6);
    }
    runtime.report_agent_phase(cred, AgentPhase::Ready).unwrap();
    assert!(!runtime.submitted_turns.contains_key(&id));
}

fn compact_acknowledged_reports(store: &DispatchStore, caller: &CallerRef) {
    // Eight individually valid reports plus their metadata exceed the 4 MiB
    // journal limit. ACK the first filler too so compaction can free enough space.
    for i in 0..8 {
        store
            .append_inbox(
                caller,
                InboxMessage {
                    run_id: OperationId::new(),
                    from: WorkerRef {
                        session_id: Some(SessionId::new()),
                        agent_id: AgentId::new(),
                    },
                    kind: InboxKind::Completed,
                    summary: "x".repeat(512 * 1024),
                    result: None,
                    created_at: Utc::now(),
                    read: false,
                },
            )
            .unwrap();
        if i == 0 {
            let page = store.inbox_page(caller, None, 100, true, None).unwrap();
            store.ack_inbox(caller, page.next_cursor).unwrap();
        }
    }
}

#[test]
fn compacted_reports_stay_final_on_retry_and_worker_exit() {
    use usagi_core::domain::agent::StructuredResult;

    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    let mut runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    runtime.dispatch = DispatchStore::new(fixture.path());
    let scope = FakeScope(Ok(configured_scope(fixture.path())));
    let director = root_intent(None);
    runtime
        .launch(&OperationId::new().to_string(), &director, &scope)
        .unwrap();
    let credential = runtime.mcp_callers.keys().next().unwrap().clone();
    runtime
        .report_agent_phase(&credential, AgentPhase::Ready)
        .unwrap();
    let caller = runtime.mcp_dispatch_context(&credential).unwrap().caller;

    let mut workers = Vec::new();
    for (kind, expected) in [
        (InboxKind::Completed, RunStatus::Completed),
        (InboxKind::Failed, RunStatus::Failed),
        (InboxKind::NoReport, RunStatus::NoReport),
    ] {
        let id = OperationId::new();
        let intent = DispatchIntent {
            workspace: director.workspace,
            session_name: format!("worker-{}", workers.len()),
            caller: caller.clone(),
            agent: DispatchAgentIntent::New {
                runtime: AgentProfileId::new("claude").unwrap(),
                model: ModelSelector::new("test").unwrap(),
            },
            prompt: "finish".into(),
        };
        let worker = runtime
            .dispatch(&id.to_string(), &intent, SessionId::new(), &scope)
            .unwrap();
        let credential = runtime
            .mcp_callers
            .iter()
            .find(|(_, worker)| worker.operation == id)
            .unwrap()
            .0
            .clone();
        if kind == InboxKind::NoReport {
            for _ in 0..2 {
                runtime
                    .report_agent_phase(&credential, AgentPhase::Ended)
                    .unwrap();
            }
        } else {
            assert!(
                runtime
                    .report_from_mcp(&credential, Some(id), kind, "first".into(), None)
                    .unwrap()
                    .accepted
            );
        }
        let run = runtime.dispatch_store().run(id).unwrap().unwrap();
        assert_eq!(run.status, expected);
        workers.push((run, credential, worker.terminal));
    }

    compact_acknowledged_reports(runtime.dispatch_store(), &caller);
    let retained = runtime.dispatch_store().inbox(&caller).unwrap();
    pty_mut(&mut runtime).writes.clear();
    for (run, credential, terminal) in workers {
        assert!(retained.iter().all(|msg| msg.run_id != run.run_id));
        assert!(runtime.mcp_dispatch_context(&credential).is_some());
        for kind in [InboxKind::Completed, InboxKind::Failed] {
            let result = (kind == InboxKind::Completed).then(|| StructuredResult {
                pr: Some("https://github.com/fixture/report/pull/2".into()),
                ..Default::default()
            });
            let retry = runtime
                .report_from_mcp(&credential, Some(run.run_id), kind, "retry".into(), result)
                .unwrap();
            assert!(!retry.accepted);
            assert!(retry.committed.is_none());
        }
        runtime.exit(&terminal, 0).unwrap();
        assert_eq!(runtime.dispatch_store().run(run.run_id).unwrap(), Some(run));
    }
    assert_eq!(pty(&runtime).writes, [] as [u8; 0]);
    let after = runtime.dispatch_store().inbox(&caller).unwrap();
    assert_eq!(after.len(), retained.len());
    assert_eq!(after, retained);
}
