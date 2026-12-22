//! resume の振る舞いを固定するテスト。

use super::*;
use usagi_core::domain::agent::{AgentLaunchEntry, AgentLaunchSource};

#[test]
fn current_adapter_reprovisions_compatible_structured_captures_only() {
    for (provider, mut agent, phase) in [
        ("agy", agy_runtime(), AgentPhase::Running),
        ("codex", codex_runtime(), AgentPhase::Ready),
        ("claude", structured_claude_runtime(), AgentPhase::Ready),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::write(fixture.path().join(provider), "fixture").unwrap();
        agent.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
        let launch = intent(Some(provider));
        let scope = FakeScope(Ok(scope()));
        let initial = agent
            .launch(&OperationId::new().to_string(), &launch, &scope)
            .unwrap();
        let credential = agent.mcp_callers.keys().next().unwrap().clone();
        agent
            .report_agent_phase_with_session(
                &credential,
                phase,
                Some(ProviderSessionId::new("previous-conversation").unwrap()),
            )
            .unwrap();
        agent.exit(&initial.terminal, 0).unwrap();
        let mut snapshot = agent.coordinator.snapshot();
        let record = &mut snapshot.records[0];
        record.launch.plan.profile_revision = 5;
        record.provider_resume.as_mut().unwrap().adapter_revision = 5;
        let current = 8;
        assert_eq!(agent.compatible_resume_revision(record), current);
        record.provider_resume.as_mut().unwrap().provenance =
            ProviderCaptureProvenance::DaemonIssued;
        assert_eq!(agent.compatible_resume_revision(record), 5);
        record.provider_resume.as_mut().unwrap().provenance =
            ProviderCaptureProvenance::ProviderStructured;
        agent.coordinator = RuntimeCoordinator::hydrate(snapshot, 16, 64 * 1024, 64).unwrap();
        let target = agent
            .inventory(launch.workspace)
            .resumable
            .into_iter()
            .find_map(|i| i.target)
            .unwrap();
        assert_eq!(target.adapter_revision, 5);
        let next = agent
            .resume_exact(&OperationId::new().to_string(), &target, &scope)
            .unwrap();
        assert_eq!(initial.continuation, next.continuation);
        let record = agent.coordinator.record_for(&next.runtime).unwrap();
        let capture = record.provider_resume.as_ref().unwrap();
        assert_eq!(capture.adapter_revision, current);
        assert_eq!(
            capture.native_session_id.expose_sensitive(),
            "previous-conversation"
        );
    }
}

fn assert_headless_rejects_live_input(agent: &mut AgentRuntime, turn: &AgentAdmission) {
    let operation = OperationId::parse(&turn.operation_id).unwrap();
    assert_eq!(
        agent
            .prompt(
                turn.terminal.workspace_id,
                turn.terminal.session_id,
                "late follow-up",
                PromptMode::Live,
            )
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    assert_eq!(
        agent
            .prompt_run_without_activity(operation, "reminder")
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
}

#[test]
#[allow(clippy::too_many_lines)] // One conversation checks headless admission, replay, capture, and continuation identity together.
fn agy_headless_resume_fences_the_new_turn_and_preserves_capture() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("agy"), "fixture").unwrap();
    let mut runtime = agy_runtime();
    runtime.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
    let launch = intent(Some("agy"));
    let resolved = scope();
    let scope = FakeScope(Ok(resolved));
    let initial = runtime
        .launch(&OperationId::new().to_string(), &launch, &scope)
        .unwrap();
    let credential = runtime.mcp_callers.keys().next().unwrap().clone();
    runtime
        .report_agent_phase_with_session(
            &credential,
            AgentPhase::Running,
            Some(ProviderSessionId::new("agy-private-conversation").unwrap()),
        )
        .unwrap();
    runtime.exit(&initial.terminal, 0).unwrap();
    let target = runtime
        .inventory(launch.workspace)
        .resumable
        .into_iter()
        .find_map(|item| item.target)
        .unwrap();
    let operation = OperationId::new().to_string();
    for prompt in ["", " \n", "invalid\0turn"] {
        assert_eq!(
            runtime
                .prepare_headless_resume_readiness(&operation, &target, prompt)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
    }
    let prompt = "--version\nresume only this turn";
    let ticket = runtime
        .prepare_headless_resume_readiness(&operation, &target, prompt)
        .unwrap();
    let context =
        || AgentLaunchContext::new(AgentLaunchSource::Manual, AgentLaunchEntry::SessionResume);
    let resumed = runtime
        .resume_headless_from_after_readiness(
            &operation,
            &target,
            prompt,
            &scope,
            ticket.as_ref(),
            context(),
        )
        .unwrap();
    assert_headless_rejects_live_input(&mut runtime, &resumed);
    let snapshot = runtime.coordinator.snapshot();
    let record = snapshot
        .records
        .iter()
        .find(|record| record.runtime == resumed.runtime)
        .unwrap();
    assert_eq!(record.launch.request.mode, LaunchMode::Headless);
    assert_eq!(
        record.launch.request.initial_prompt.as_deref(),
        Some(prompt)
    );
    assert_eq!(resumed.continuation, initial.continuation);
    assert_eq!(
        record
            .provider_resume
            .as_ref()
            .unwrap()
            .native_session_id
            .expose_sensitive(),
        "agy-private-conversation"
    );
    assert!(
        !serde_json::to_string(&record.launch)
            .unwrap()
            .contains("agy-private-conversation")
    );
    assert!(
        runtime
            .prepare_headless_resume_readiness(&operation, &target, prompt)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        runtime
            .resume_headless_from_after_readiness(
                &operation,
                &target,
                prompt,
                &scope,
                None,
                context()
            )
            .unwrap(),
        resumed
    );
    assert_eq!(
        runtime
            .prepare_headless_resume_readiness(&operation, &target, "different turn")
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        runtime
            .prepare_resume_readiness(&operation, &target)
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    let duplicate_operation = OperationId::new().to_string();
    let duplicate_ticket = runtime
        .prepare_headless_resume_readiness(&duplicate_operation, &target, prompt)
        .unwrap();
    assert_eq!(
        runtime
            .resume_headless_from_after_readiness(
                &duplicate_operation,
                &target,
                prompt,
                &scope,
                duplicate_ticket.as_ref(),
                context()
            )
            .unwrap(),
        resumed
    );
    let changed_operation = OperationId::new().to_string();
    let changed_ticket = runtime
        .prepare_headless_resume_readiness(&changed_operation, &target, "changed turn")
        .unwrap();
    assert_eq!(
        runtime
            .resume_headless_from_after_readiness(
                &changed_operation,
                &target,
                "changed turn",
                &scope,
                changed_ticket.as_ref(),
                context()
            )
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        runtime
            .resume_exact(&OperationId::new().to_string(), &target, &scope)
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    let credential = runtime.mcp_callers.keys().next().unwrap().clone();
    runtime
        .report_agent_phase_with_session(
            &credential,
            AgentPhase::Running,
            Some(ProviderSessionId::new("agy-refreshed-conversation").unwrap()),
        )
        .unwrap();
    runtime.exit(&resumed.terminal, 0).unwrap();
    let inventory = runtime.inventory(launch.workspace);
    assert!(inventory.resumable.iter().any(|item| {
        item.available
            && item
                .target
                .as_ref()
                .is_some_and(|target| target.runtime_id == resumed.runtime.agent_runtime_id)
    }));
}

#[test]
fn codex_headless_resume_fences_the_id_and_can_resume_the_same_thread_again() {
    const ID: &str = "019a34d2-874a-73d3-a80e-1bea518dc64e";
    let mut agent = codex_runtime();
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("codex"), "fixture").unwrap();
    agent.locator = Box::new(FixtureLocator(fixture.path().to_path_buf()));
    let launch = intent(Some("codex"));
    let scope = FakeScope(Ok(scope()));
    let initial = agent
        .launch(&OperationId::new().to_string(), &launch, &scope)
        .unwrap();
    let credential = agent.mcp_callers.keys().next().unwrap().clone();
    agent
        .report_agent_phase_with_session(
            &credential,
            AgentPhase::Ready,
            Some(ProviderSessionId::new(ID).unwrap()),
        )
        .unwrap();
    agent.exit(&initial.terminal, 0).unwrap();
    let target = agent
        .inventory(launch.workspace)
        .resumable
        .into_iter()
        .find_map(|item| item.target)
        .unwrap();
    let op = OperationId::new().to_string();
    assert_eq!(
        agent
            .prepare_headless_resume_readiness(&op, &target, "-")
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    let prompt = "--literal prompt";
    let ticket = agent
        .prepare_headless_resume_readiness(&op, &target, prompt)
        .unwrap();
    let resumed = agent
        .resume_headless_from_after_readiness(
            &op,
            &target,
            prompt,
            &scope,
            ticket.as_ref(),
            AgentLaunchContext::new(AgentLaunchSource::Manual, AgentLaunchEntry::SessionResume),
        )
        .unwrap();
    assert_headless_rejects_live_input(&mut agent, &resumed);
    let credential = agent.mcp_callers.keys().next().unwrap().clone();
    assert_eq!(
        agent
            .report_agent_phase_with_session(
                &credential,
                AgentPhase::Ready,
                Some(ProviderSessionId::new("other").unwrap())
            )
            .unwrap_err()
            .code,
        ErrorCode::StaleTarget
    );
    agent
        .report_agent_phase_with_session(
            &credential,
            AgentPhase::Ready,
            Some(ProviderSessionId::new(ID).unwrap()),
        )
        .unwrap();
    agent.exit(&resumed.terminal, 0).unwrap();
    let inventory = agent.inventory(launch.workspace);
    assert!(!serde_json::to_string(&inventory).unwrap().contains(ID));
    let target = inventory
        .resumable
        .into_iter()
        .find(|i| i.available)
        .unwrap()
        .target
        .unwrap();
    assert_eq!(target.runtime_id, resumed.runtime.agent_runtime_id);
    let again = agent
        .resume_exact(&OperationId::new().to_string(), &target, &scope)
        .unwrap();
    assert_eq!(again.continuation, initial.continuation);
    let record = agent.coordinator.record_for(&again.runtime).unwrap();
    assert_eq!(
        record
            .provider_resume
            .as_ref()
            .unwrap()
            .native_session_id
            .expose_sensitive(),
        ID
    );
    assert!(record.launch.request.initial_prompt.is_none());
}

#[test]
fn headless_resume_refuses_other_providers_before_spawn() {
    let mut runtime = runtime();
    let launch = intent(None);
    let scope = FakeScope(Ok(scope()));
    let initial = runtime
        .launch(&OperationId::new().to_string(), &launch, &scope)
        .unwrap();
    runtime.exit(&initial.terminal, 0).unwrap();
    let target = runtime
        .inventory(launch.workspace)
        .resumable
        .into_iter()
        .find_map(|item| item.target)
        .unwrap();
    let before = runtime.coordinator.snapshot();
    assert_eq!(
        runtime
            .prepare_headless_resume_readiness(&OperationId::new().to_string(), &target, "next")
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(runtime.coordinator.snapshot(), before);
}

struct KeepAliveScope(Option<std::collections::BTreeSet<SessionId>>);
impl SessionScopeResolver for KeepAliveScope {
    fn resolve_available_scope(
        &self,
        _: WorkspaceId,
        _: Option<SessionId>,
    ) -> Result<ResolvedAgentScope, ScopeResolveError> {
        Ok(scope())
    }
    fn kept_alive_sessions(&self) -> Option<std::collections::BTreeSet<SessionId>> {
        self.0.clone()
    }
}

#[test]
fn completion_report_does_not_make_an_active_turn_safe_to_sleep() {
    for phase in [AgentPhase::Running, AgentPhase::Waiting] {
        let mut agent = runtime();
        let mut one_slot = RuntimeCoordinator::new(1, 64 * 1024, 64);
        one_slot
            .activate_generation(agent.active_generation().unwrap())
            .unwrap();
        agent.coordinator = one_slot;
        agent
            .pty
            .as_any_mut()
            .downcast_mut::<Pty>()
            .unwrap()
            .terminate_success = true;
        let launch_intent = intent(None);
        let session = launch_intent.session.unwrap();
        agent
            .launch(
                &OperationId::new().to_string(),
                &launch_intent,
                &FakeScope(Ok(scope())),
            )
            .unwrap();
        let credential = agent.mcp_callers.keys().next().unwrap().clone();
        agent.report_agent_phase(&credential, phase).unwrap();
        assert!(
            agent
                .report_from_mcp(&credential, None, InboxKind::Completed, "done".into(), None)
                .unwrap()
                .accepted
        );

        // Completion is an MCP tool call inside the provider's active turn.
        // Only its lifecycle Stop report makes that turn safe to sleep.
        let empty = KeepAliveScope(Some(std::collections::BTreeSet::new()));
        assert!(
            empty
                .resolve_available_scope(launch_intent.workspace, Some(session))
                .is_ok()
        );
        assert_eq!(agent.sleep_one_for_capacity(&empty), Ok(false));
        assert_eq!(
            agent.sleep_session(session).unwrap_err().code,
            ErrorCode::Busy
        );
        assert_eq!(agent.session_phase(session), phase);
        assert_eq!(
            agent
                .workspace_agent_statuses(launch_intent.workspace)
                .unwrap()[&session],
            AgentStatus::Running
        );
        assert_eq!(
            agent
                .pty
                .as_any_mut()
                .downcast_mut::<Pty>()
                .unwrap()
                .terminate_calls,
            0
        );

        agent
            .report_agent_phase(&credential, AgentPhase::Ended)
            .unwrap();
        assert_eq!(
            agent
                .workspace_agent_statuses(launch_intent.workspace)
                .unwrap()[&session],
            AgentStatus::Idle
        );
        // Fail closed when keep_alive inspection is unavailable (`None`) or
        // when the session itself is marked `keep_alive`.
        assert_eq!(
            agent.sleep_one_for_capacity(&KeepAliveScope(None)),
            Ok(false)
        );
        let protected = KeepAliveScope(Some(std::collections::BTreeSet::from([session])));
        assert_eq!(agent.sleep_one_for_capacity(&protected), Ok(false));
        assert_eq!(agent.sleep_one_for_capacity(&empty), Ok(true));
    }
}

#[test]
fn saturated_capacity_selection_compares_every_completed_resume_candidate() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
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
    let mut three_slots = RuntimeCoordinator::new(3, 64 * 1024, 64);
    three_slots.activate_generation(generation).unwrap();
    agent.coordinator = three_slots;

    for _ in 0..3 {
        let admission = agent
            .launch(
                &OperationId::new().to_string(),
                &AgentLaunchIntent {
                    workspace,
                    session: Some(session),
                    profile: None,
                    model: None,
                },
                &FakeScope(Ok(scope())),
            )
            .unwrap();
        let runtime = agent
            .coordinator
            .runtime_for_terminal(&admission.terminal)
            .unwrap();
        agent
            .reported_phases
            .insert(runtime.agent_runtime_id, AgentPhase::Ended);
    }

    let mut operations = [OperationId::new(), OperationId::new(), OperationId::new()];
    operations.sort();
    let mut snapshot = agent.coordinator.snapshot();
    // Runtime records are keyed independently of operation age. Arrange
    // their ages so iteration first replaces the candidate, then retains it.
    snapshot.records[0].operation.operation_id = operations[2];
    snapshot.records[1].operation.operation_id = operations[0];
    snapshot.records[2].operation.operation_id = operations[1];
    for record in &mut snapshot.records {
        record.user_decision_owner.as_mut().unwrap().run_id = record.operation.operation_id;
    }
    let oldest = snapshot.records[1].runtime.clone();
    agent.coordinator = RuntimeCoordinator::hydrate(snapshot, 3, 64 * 1024, 64).unwrap();

    assert_eq!(
        agent.sleep_one_for_capacity(&FakeScope(Ok(scope()))),
        Ok(true)
    );
    let records = agent.coordinator.snapshot().records;
    assert_eq!(agent.concurrency().in_use, 2);
    assert!(records.iter().any(|record| {
        record.runtime == oldest && record.state == crate::usecase::runtime::RuntimeState::Sleeping
    }));
    assert_eq!(
        records
            .iter()
            .filter(|record| record.state == crate::usecase::runtime::RuntimeState::Running)
            .count(),
        2
    );
}

#[test]
fn sleep_one_for_capacity_prefers_workers_over_older_roots_in_both_orders() {
    for root_first in [true, false] {
        let workspace = WorkspaceId::new();
        let worker_session = SessionId::new();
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
        let mut two_slots = RuntimeCoordinator::new(2, 64 * 1024, 64);
        two_slots.activate_generation(generation).unwrap();
        agent.coordinator = two_slots;

        let launch_order: [Option<SessionId>; 2] = if root_first {
            [None, Some(worker_session)]
        } else {
            [Some(worker_session), None]
        };
        for session in launch_order {
            let admission = agent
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
            let runtime = agent
                .coordinator
                .runtime_for_terminal(&admission.terminal)
                .unwrap();
            agent
                .reported_phases
                .insert(runtime.agent_runtime_id, AgentPhase::Ended);
        }

        // Make the root Director strictly OLDER than the session worker so ONLY
        // the `session_id.is_none()` priority rule prefers sleeping the worker.
        let mut ops = [OperationId::new(), OperationId::new()];
        ops.sort();
        let mut snapshot = agent.coordinator.snapshot();
        for record in &mut snapshot.records {
            let op = if record.runtime.session_id.is_none() {
                ops[0]
            } else {
                ops[1]
            };
            record.operation.operation_id = op;
            record.user_decision_owner.as_mut().unwrap().run_id = op;
        }
        agent.coordinator = RuntimeCoordinator::hydrate(snapshot, 2, 64 * 1024, 64).unwrap();

        assert_eq!(
            agent.sleep_one_for_capacity(&FakeScope(Ok(scope()))),
            Ok(true)
        );
        let records = agent.coordinator.snapshot().records;
        let root_record = records
            .iter()
            .find(|r| r.runtime.session_id.is_none())
            .unwrap();
        let worker_record = records
            .iter()
            .find(|r| r.runtime.session_id == Some(worker_session))
            .unwrap();
        assert_eq!(
            root_record.state,
            crate::usecase::runtime::RuntimeState::Running,
            "root_first={root_first}: root must stay running when a worker can sleep"
        );
        assert_eq!(
            worker_record.state,
            crate::usecase::runtime::RuntimeState::Sleeping,
            "root_first={root_first}: worker must be slept ahead of older root Director"
        );
    }
}

#[test]
fn sleep_one_for_capacity_protects_active_delegation_parents() {
    let workspace = WorkspaceId::new();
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
    let mut one_slot = RuntimeCoordinator::new(1, 64 * 1024, 64);
    one_slot.activate_generation(generation).unwrap();
    agent.coordinator = one_slot;

    let admission = agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    let root_rt = agent
        .coordinator
        .runtime_for_terminal(&admission.terminal)
        .unwrap();
    let root_record = agent.coordinator.record_for(&root_rt).unwrap().clone();
    let root_agent_id = root_record.launch_provenance.unwrap().agent_id.unwrap();
    agent
        .reported_phases
        .insert(root_rt.agent_runtime_id, AgentPhase::Ended);

    let child_run = OperationId::new();
    let child_agent_id = AgentId::new();
    agent
        .dispatch
        .upsert_run(DispatchRun {
            run_id: child_run,
            agent_id: child_agent_id,
            prompt: "child".into(),
            started_at: chrono::Utc::now(),
            ended_at: None,
            status: RunStatus::Running,
        })
        .unwrap();
    agent
        .dispatch
        .upsert_binding(DispatchBinding {
            run_id: child_run,
            caller: CallerRef {
                session_id: None,
                agent_id: root_agent_id,
            },
            worker: WorkerRef {
                session_id: Some(SessionId::new()),
                agent_id: child_agent_id,
            },
        })
        .unwrap();
    assert_eq!(
        agent.sleep_one_for_capacity(&FakeScope(Ok(scope()))),
        Ok(false)
    );
    agent
        .dispatch
        .transition_run(child_run, RunStatus::Completed, None)
        .unwrap();
    assert_eq!(
        agent.sleep_one_for_capacity(&FakeScope(Ok(scope()))),
        Ok(true)
    );
}

#[test]
fn saturated_launch_refuses_when_no_completed_resume_source_is_safe() {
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

    assert_eq!(
        agent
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
            .unwrap_err()
            .code,
        ErrorCode::ResourceExhausted
    );
    assert_eq!(agent.concurrency().in_use, 1);
    assert_eq!(
        agent
            .coordinator
            .runtime_for_terminal(&first.terminal)
            .unwrap()
            .terminal,
        first.terminal
    );
}

#[test]
fn manual_sleep_requires_an_idle_exact_resume_source_and_retains_the_session() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let mut agent = AgentRuntime::new(
        DaemonGeneration::new(),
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
    assert_eq!(
        agent.sleep_session(session).unwrap_err().code,
        ErrorCode::Unavailable
    );

    let admission = agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: None,
                model: None,
            },
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    let runtime = agent
        .coordinator
        .runtime_for_terminal(&admission.terminal)
        .unwrap();
    assert_eq!(
        agent.sleep_session(session).unwrap_err().code,
        ErrorCode::Busy
    );

    agent
        .reported_phases
        .insert(runtime.agent_runtime_id, AgentPhase::Ready);
    let mut snapshot = agent.coordinator.snapshot();
    let resume = snapshot.records[0].provider_resume.take().unwrap();
    agent.coordinator = RuntimeCoordinator::hydrate(snapshot, 16, 64 * 1024, 64).unwrap();
    assert_eq!(
        agent.sleep_session(session).unwrap_err().code,
        ErrorCode::Busy
    );
    agent
        .coordinator
        .write_provider_resume(
            &runtime,
            resume,
            ProviderResumeWrite::Attach,
            &mut *agent.store,
        )
        .unwrap();

    assert_eq!(agent.sleep_session(session), Ok(1));
    assert_eq!(agent.session_phase(session), AgentPhase::Sleeping);
    assert_eq!(agent.concurrency().in_use, 0);
    assert!(agent.mcp_callers.is_empty());
    assert!(
        !agent
            .reported_phases
            .contains_key(&runtime.agent_runtime_id)
    );
    assert_eq!(
        agent.sleep_session(session).unwrap_err().code,
        ErrorCode::Unavailable
    );
}

#[test]
fn readiness_ticket_is_revalidated_before_launch_effects() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("claude"), "fixture").unwrap();
    let mut runtime = runtime_with_fixture(FixtureLocator(fixture.path().to_path_buf()));
    let intent = intent(Some("claude"));
    let operation = OperationId::new().to_string();
    let ticket = runtime
        .prepare_launch_readiness(&operation, &intent)
        .unwrap()
        .unwrap();

    let stale = AgentReadinessPreflight {
        profile: ticket.profile.clone(),
        profile_revision: ticket.profile_revision + 1,
        capabilities: ticket.capabilities.clone(),
        generation: ticket.generation,
    };
    let context = AgentLaunchContext::new(AgentLaunchSource::Manual, AgentLaunchEntry::Agent);
    let error = runtime
        .launch_from_after_readiness(
            &operation,
            &intent,
            &FakeScope(Ok(ResolvedAgentScope {
                worktree_id: WorktreeId::new(),
                working_directory: PathBuf::from("/worktree"),
            })),
            Some(&stale),
            context.clone(),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RevisionConflict);
    assert_eq!(
        runtime.coordinator.snapshot().records,
        [] as [crate::usecase::runtime::DurableRuntimeRecord; 0]
    );

    std::fs::remove_file(fixture.path().join("claude")).unwrap();
    let error = runtime
        .launch_from_after_readiness(
            &operation,
            &intent,
            &FakeScope(Ok(ResolvedAgentScope {
                worktree_id: WorktreeId::new(),
                working_directory: PathBuf::from("/worktree"),
            })),
            Some(&ticket),
            context,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert_eq!(
        runtime.coordinator.snapshot().records,
        [] as [crate::usecase::runtime::DurableRuntimeRecord; 0]
    );
}

#[test]
#[allow(clippy::too_many_lines)] // One table-like sweep covers every secret-free preflight refusal/replay branch.
fn readiness_preparation_covers_replay_conflict_and_safe_refusals() {
    let mut runtime = runtime();
    let launch = intent(None);
    assert_eq!(
        runtime
            .prepare_launch_readiness(&OperationId::new().to_string(), &launch)
            .unwrap()
            .unwrap()
            .product(),
        "claude"
    );
    assert_eq!(
        runtime
            .prepare_launch_readiness("invalid", &launch)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    let unknown = intent(Some("unknown"));
    assert_eq!(
        runtime
            .prepare_launch_readiness(&OperationId::new().to_string(), &unknown)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    let launch_operation = OperationId::new().to_string();
    runtime.operations.insert(
        launch_operation.clone(),
        AgentOperation::new(
            Some(&semantic_key(&launch)),
            Err(ProtocolError::new(ErrorCode::Unavailable, "fixture")),
            Utc::now(),
        ),
    );
    assert!(
        runtime
            .prepare_launch_readiness(&launch_operation, &launch)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        runtime
            .prepare_launch_readiness(&launch_operation, &intent(Some("claude")))
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );

    let stale_target = AgentResumeTarget {
        continuation: AgentContinuationRef::new(),
        source: AgentResumeSourceId::new(),
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
        runtime_id: AgentRuntimeId::new(),
        adapter_revision: 1,
    };
    assert_eq!(
        runtime
            .prepare_resume_readiness("invalid", &stale_target)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        runtime
            .prepare_resume_readiness(&OperationId::new().to_string(), &stale_target)
            .unwrap_err()
            .code,
        ErrorCode::StaleTarget
    );
    let resume_operation = OperationId::new().to_string();
    runtime.operations.insert(
        resume_operation.clone(),
        AgentOperation::new(
            Some(&resume_semantic_key(&stale_target)),
            Err(ProtocolError::new(ErrorCode::Unavailable, "fixture")),
            Utc::now(),
        ),
    );
    assert!(
        runtime
            .prepare_resume_readiness(&resume_operation, &stale_target)
            .unwrap()
            .is_none()
    );
    let mut conflicting = stale_target;
    conflicting.source = AgentResumeSourceId::new();
    assert_eq!(
        runtime
            .prepare_resume_readiness(&resume_operation, &conflicting)
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );

    let dispatch_operation = OperationId::new().to_string();
    let dispatch = DispatchIntent {
        workspace: WorkspaceId::new(),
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
    assert_eq!(
        runtime
            .prepare_dispatch_readiness("invalid", &dispatch)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert!(
        runtime
            .prepare_dispatch_readiness(&dispatch_operation, &dispatch)
            .unwrap()
            .is_some()
    );
    let existing = runtime
        .dispatch
        .upsert_agent_by_runtime_model(
            dispatch.workspace,
            None,
            AgentProfileId::new("claude").unwrap(),
            ModelSelector::new("test").unwrap(),
        )
        .unwrap();
    let existing_dispatch = DispatchIntent {
        agent: DispatchAgentIntent::Existing {
            agent_id: existing.agent_id,
        },
        ..dispatch.clone()
    };
    assert!(
        runtime
            .prepare_dispatch_readiness(&OperationId::new().to_string(), &existing_dispatch,)
            .unwrap()
            .is_some()
    );
    runtime.operations.insert(
        dispatch_operation.clone(),
        AgentOperation::new(
            None,
            Err(ProtocolError::new(ErrorCode::Unavailable, "fixture")),
            Utc::now(),
        ),
    );
    assert!(
        runtime
            .prepare_dispatch_readiness(&dispatch_operation, &dispatch)
            .unwrap()
            .is_none()
    );
    let missing = DispatchIntent {
        agent: DispatchAgentIntent::Existing {
            agent_id: AgentId::new(),
        },
        ..dispatch
    };
    assert_eq!(
        runtime
            .prepare_dispatch_readiness(&OperationId::new().to_string(), &missing)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
}

#[test]
#[allow(clippy::too_many_lines)] // One end-to-end test keeps capture, exit, resume, replay, and live rejection visibly ordered.
fn structured_codex_identity_enables_one_explicit_new_runtime_resume() {
    let mut runtime = codex_runtime();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = scope();
    let launch_intent = AgentLaunchIntent {
        workspace,
        session: Some(session),
        profile: Some(AgentProfileId::new("codex").unwrap()),
        model: None,
    };
    let initial_operation = OperationId::new();
    let first = runtime
        .launch(
            &initial_operation.to_string(),
            &launch_intent,
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap();
    assert_eq!(
        session_resume_status(&runtime, workspace, session),
        (false, ProviderResumeReason::LiveOrOwnershipUnknown)
    );
    let first_runtime = runtime
        .coordinator
        .runtime_for_terminal(&first.terminal)
        .unwrap();
    let credential = runtime.mcp_callers.keys().next().cloned().unwrap();
    let native_id = ProviderSessionId::new("structured-codex-session").unwrap();
    assert_eq!(
        runtime
            .capture_codex_session(
                "unknown-credential",
                ProviderSessionId::new("ignored-session").unwrap(),
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    assert_eq!(
        runtime
            .capture_structured_provider_session(
                &first_runtime,
                ProviderKind::Claude,
                native_id.clone(),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    runtime
        .capture_codex_session(&credential, native_id.clone())
        .unwrap();
    assert_eq!(
        runtime
            .capture_codex_session(
                &credential,
                ProviderSessionId::new("different-session").unwrap(),
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    let captured = runtime.coordinator.snapshot();
    assert_eq!(
        captured.records[0]
            .provider_resume
            .as_ref()
            .unwrap()
            .provenance,
        ProviderCaptureProvenance::ProviderStructured
    );
    assert!(
        !serde_json::to_string(&captured.records[0].launch)
            .unwrap()
            .contains(native_id.expose_sensitive())
    );

    runtime.exit(&first.terminal, 0).unwrap();
    let target = runtime
        .inventory(workspace)
        .resumable
        .into_iter()
        .find_map(|item| item.target)
        .unwrap();
    let mut wrong_capture_policy = runtime.coordinator.snapshot().records[0].clone();
    wrong_capture_policy
        .provider_resume
        .as_mut()
        .unwrap()
        .provenance = ProviderCaptureProvenance::DaemonIssued;
    assert_eq!(
        runtime.resume_source_availability(&wrong_capture_policy, &[&wrong_capture_policy],),
        (false, ProviderResumeReason::IncompatibleProviderMetadata)
    );
    assert_eq!(
        runtime
            .capture_codex_session(&credential, ProviderSessionId::new("late-session").unwrap(),)
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    assert_eq!(
        runtime
            .resume_exact(
                &initial_operation.to_string(),
                &target,
                &FakeScope(Ok(resolved.clone())),
            )
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        runtime
            .resume_exact(
                "not-an-operation-id",
                &target,
                &FakeScope(Ok(resolved.clone())),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    let before_invalid_repair = runtime.coordinator.snapshot();
    assert_eq!(
        runtime
            .resume_with_current_integration_from(
                "not-an-operation-id",
                &target,
                target.adapter_revision,
                &FakeScope(Ok(resolved.clone())),
                AgentLaunchContext::new(
                    AgentLaunchSource::Manual,
                    AgentLaunchEntry::IntegrationRepair,
                ),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(runtime.coordinator.snapshot(), before_invalid_repair);
    assert_eq!(
        runtime
            .admit_resume_exact(
                initial_operation,
                &target,
                &resume_semantic_key(&target),
                &FakeScope(Ok(resolved.clone())),
                None,
                None,
                None,
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
    assert_eq!(
        session_resume_status(&runtime, workspace, session),
        (true, ProviderResumeReason::ExplicitResumeAvailable)
    );
    let mut ambiguous_snapshot = runtime.coordinator.snapshot();
    let mut ambiguous_record = ambiguous_snapshot.records[0].clone();
    let mut ambiguous_ownership = ambiguous_snapshot
        .generation
        .terminals
        .iter()
        .find(|ownership| {
            ownership
                .terminal
                .fences(&ambiguous_record.runtime.terminal)
        })
        .unwrap()
        .clone();
    ambiguous_record.runtime.agent_runtime_id = AgentRuntimeId::new();
    ambiguous_record.continuation = Some(AgentContinuationRef::new());
    ambiguous_record.resume_source = Some(usagi_core::domain::id::AgentResumeSourceId::new());
    let ambiguous_terminal_id = TerminalId::new();
    ambiguous_record.runtime.terminal.terminal_id = ambiguous_terminal_id;
    ambiguous_ownership.terminal.terminal_id = ambiguous_terminal_id;
    ambiguous_record.operation.operation_id = OperationId::new();
    ambiguous_record
        .user_decision_owner
        .as_mut()
        .unwrap()
        .run_id = ambiguous_record.operation.operation_id;
    ambiguous_record.semantic_key = Some("ambiguous-resume-source".into());
    ambiguous_record
        .provider_resume
        .as_mut()
        .unwrap()
        .native_session_id = ProviderSessionId::new("other-codex-session").unwrap();
    ambiguous_snapshot.records.push(ambiguous_record);
    ambiguous_snapshot
        .generation
        .terminals
        .push(ambiguous_ownership);
    let original_coordinator = std::mem::replace(
        &mut runtime.coordinator,
        RuntimeCoordinator::hydrate(ambiguous_snapshot, 16, 64 * 1024, 64).unwrap(),
    );
    assert_eq!(
        session_resume_status(&runtime, workspace, session),
        (false, ProviderResumeReason::AmbiguousProviderMetadata)
    );
    runtime.coordinator = original_coordinator;

    let original_registry = std::mem::replace(&mut runtime.registry, AdapterRegistry::new());
    assert_eq!(
        session_resume_status(&runtime, workspace, session),
        (false, ProviderResumeReason::IncompatibleProviderMetadata)
    );
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                &target,
                &FakeScope(Ok(resolved.clone())),
            )
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    runtime.registry = original_registry;

    let inner = CodexAdapter::new(FakeAgentCodexProvisioner);
    let mut profile = inner.profile().clone();
    profile.capabilities.remove(&AgentCapability::Resume);
    let mut incompatible_registry = AdapterRegistry::new();
    incompatible_registry
        .register(
            profile.clone(),
            Box::new(ProfileOverrideAdapter { profile, inner }),
        )
        .unwrap();
    let original_registry = std::mem::replace(&mut runtime.registry, incompatible_registry);
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                &target,
                &FakeScope(Ok(resolved.clone())),
            )
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    runtime.registry = original_registry;

    assert_eq!(
        runtime
            .resume_exact(
                "not-an-operation-id",
                &target,
                &FakeScope(Ok(resolved.clone()))
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                &target,
                &FakeScope(Ok(scope())),
            )
            .unwrap_err()
            .code,
        ErrorCode::StaleTarget
    );
    let operation = OperationId::new().to_string();
    let resumed = runtime
        .resume_exact(&operation, &target, &FakeScope(Ok(resolved.clone())))
        .unwrap();
    assert_ne!(resumed.terminal, first.terminal);
    assert_eq!(resumed.continuation, Some(target.continuation));
    assert_eq!(
        resumed.resume_relation.as_ref().unwrap().source,
        target.source
    );
    assert_eq!(
        runtime
            .resume_exact(&operation, &target, &FakeScope(Ok(resolved.clone())))
            .unwrap()
            .terminal,
        resumed.terminal
    );
    let mut conflicting = target.clone();
    conflicting.runtime_id = AgentRuntimeId::new();
    assert_eq!(
        runtime
            .resume_exact(&operation, &conflicting, &FakeScope(Ok(resolved.clone())))
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    let double_click = runtime
        .resume_exact(
            &OperationId::new().to_string(),
            &target,
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap();
    assert_eq!(double_click.terminal, resumed.terminal);
    assert_eq!(double_click.continuation, resumed.continuation);
    assert_eq!(double_click.resume_relation, resumed.resume_relation);
    // The workspace-wide question a retirement asks: this workspace has a
    // running Agent, another workspace does not.
    assert!(runtime.has_running_agent(workspace));
    assert!(!runtime.has_running_agent(WorkspaceId::new()));
    let inventory = runtime.inventory(workspace);
    assert_eq!(inventory.runtimes.len(), 2);
    assert!(
        inventory
            .runtimes
            .iter()
            .all(|item| item.continuation == target.continuation)
    );
    assert_eq!(
        inventory.resumable[0].reason,
        ProviderResumeReason::SourceAlreadySuperseded
    );
    assert_eq!(runtime.coordinator.snapshot().records.len(), 2);

    let mut live_replacement = runtime.coordinator.snapshot();
    for record in &mut live_replacement.records {
        if record.runtime.agent_runtime_id == target.runtime_id {
            record.superseded_by = None;
        }
        if record.resumed_from == Some(target.source) {
            record.resumed_from = None;
            record.user_decision_owner.as_mut().unwrap().run_id = record.operation.operation_id;
            record.user_decision_owner_aliases.clear();
        }
    }
    runtime.coordinator = RuntimeCoordinator::hydrate(live_replacement, 16, 64 * 1024, 64).unwrap();
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                &target,
                &FakeScope(Ok(resolved)),
            )
            .unwrap_err()
            .code,
        ErrorCode::OwnershipUnknown
    );
}

#[test]
fn codex_without_structured_identity_fails_closed_for_resume() {
    let mut runtime = codex_runtime();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = scope();
    let first = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("codex").unwrap()),
                model: None,
            },
            &FakeScope(Ok(resolved)),
        )
        .unwrap();
    runtime.exit(&first.terminal, 0).unwrap();
    assert_eq!(
        session_resume_status(&runtime, workspace, session),
        (false, ProviderResumeReason::ProviderMetadataUnavailable)
    );
    let item = &runtime.inventory(workspace).resumable[0];
    assert!(item.target.is_some());
    assert!(!item.available);
    assert_eq!(
        item.reason,
        ProviderResumeReason::ProviderMetadataUnavailable
    );
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                item.target.as_ref().unwrap(),
                &FakeScope(Ok(scope())),
            )
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
}

#[test]
fn exact_resume_rejects_every_public_fence_before_spawn() {
    let mut runtime = runtime();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = scope();
    let launched = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: None,
            },
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap();
    let live_runtime = runtime
        .coordinator
        .runtime_for_terminal(&launched.terminal)
        .unwrap();
    let live_target =
        resume_target(runtime.coordinator.record_for(&live_runtime).unwrap()).unwrap();
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                &live_target,
                &FakeScope(Ok(resolved.clone())),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    runtime.exit(&launched.terminal, 0).unwrap();
    let target = runtime.inventory(workspace).resumable[0]
        .target
        .clone()
        .unwrap();

    let mut stale_targets = Vec::new();
    let mut stale = target.clone();
    stale.continuation = AgentContinuationRef::new();
    stale_targets.push(stale);
    let mut stale = target.clone();
    stale.source = usagi_core::domain::id::AgentResumeSourceId::new();
    stale_targets.push(stale);
    let mut stale = target.clone();
    stale.workspace_id = WorkspaceId::new();
    stale_targets.push(stale);
    let mut stale = target.clone();
    stale.session_id = None;
    stale_targets.push(stale);
    let mut stale = target.clone();
    stale.worktree_id = WorktreeId::new();
    stale_targets.push(stale);
    let mut stale = target.clone();
    stale.runtime_id = AgentRuntimeId::new();
    stale_targets.push(stale);
    let mut stale = target.clone();
    stale.adapter_revision += 1;
    stale_targets.push(stale);
    for stale in stale_targets {
        assert_eq!(
            runtime
                .resume_exact(
                    &OperationId::new().to_string(),
                    &stale,
                    &FakeScope(Ok(resolved.clone())),
                )
                .unwrap_err()
                .code,
            ErrorCode::StaleTarget
        );
    }
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                &target,
                &FakeScope(Err(ScopeResolveError::Unavailable)),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                &target,
                &FakeScope(Ok(scope())),
            )
            .unwrap_err()
            .code,
        ErrorCode::StaleTarget
    );
    assert_eq!(runtime.coordinator.snapshot().records.len(), 1);
}

#[test]
fn exact_resume_spawn_failure_removes_only_its_ephemeral_credential() {
    let mut runtime = runtime();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = scope();
    let launched = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: None,
            },
            &FakeScope(Ok(resolved.clone())),
        )
        .unwrap();
    runtime.exit(&launched.terminal, 0).unwrap();
    let target = runtime.inventory(workspace).resumable[0]
        .target
        .clone()
        .unwrap();
    let callers_before = runtime.mcp_callers.len();
    pty_mut(&mut runtime).spawn = Some(SpawnFailure::Definite);
    assert_eq!(
        runtime
            .resume_exact(
                &OperationId::new().to_string(),
                &target,
                &FakeScope(Ok(resolved)),
            )
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    assert_eq!(runtime.mcp_callers.len(), callers_before);
}

#[test]
fn schema_v3_runtime_without_public_lineage_loads_as_resume_unavailable() {
    let mut runtime = runtime();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let launched = runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: None,
            },
            &FakeScope(Ok(scope())),
        )
        .unwrap();
    runtime.exit(&launched.terminal, 0).unwrap();
    let mut legacy = runtime.coordinator.snapshot();
    legacy.schema_version = 3;
    let mut partial_lineage = legacy.records[0].clone();
    partial_lineage.continuation = Some(AgentContinuationRef::new());
    partial_lineage.resume_source = None;
    assert!(resume_target(&partial_lineage).is_none());
    legacy.records[0].continuation = None;
    legacy.records[0].resume_source = None;
    runtime.coordinator = RuntimeCoordinator::hydrate(legacy, 16, 64 * 1024, 64).unwrap();

    let inventory = runtime.inventory(workspace);
    assert_eq!(
        inventory.runtimes,
        [] as [usagi_core::domain::agent::AgentRuntimeInventoryItem; 0]
    );
    assert_eq!(
        runtime.search_targets(workspace),
        [] as [usagi_core::domain::id::TerminalRef; 0]
    );
    assert_eq!(inventory.resumable.len(), 1);
    assert!(inventory.resumable[0].target.is_none());
    assert!(!inventory.resumable[0].available);
    assert_eq!(
        inventory.resumable[0].reason,
        ProviderResumeReason::ProviderMetadataUnavailable
    );
}

#[test]
fn agent_resume_reports_exit_for_parity_with_the_generic_terminal() {
    // Regression: an Agent's `Resume` must carry the hosting terminal's
    // `exited` flag (like the generic terminal Resume), so a TUI client's
    // per-frame poll observes the exit and drops the pane tab instead of
    // leaving it stranded until an incidental resync.
    let mut runtime = runtime();
    let fake_scope = FakeScope(Ok(scope()));
    let operation = OperationId::new().to_string();
    let launch_intent = intent(None);
    let terminal = runtime
        .launch(&operation, &launch_intent, &fake_scope)
        .unwrap()
        .terminal;
    runtime.output(&terminal, b"working\n".to_vec()).unwrap();

    let connection = ConnectionId::new();
    let client = ClientId::new();
    let live = handled(runtime.handle_terminal(
        connection,
        client,
        RequestId::new(),
        TerminalAction::Resume,
        TerminalRequest::Resume {
            terminal: terminal.clone(),
            after_offset: 0,
        },
        SnapshotWire::RawTail,
    ));
    assert_eq!(live["exited"], false);

    runtime.exit(&terminal, 0).unwrap();
    assert!(runtime.exit(&terminal, 0).is_err());
    assert_eq!(
        pty(&runtime).released.as_slice(),
        std::slice::from_ref(&terminal)
    );
    let late_resize = runtime.handle_terminal(
        connection,
        client,
        RequestId::new(),
        TerminalAction::Resize,
        TerminalRequest::Resize {
            terminal: terminal.clone(),
            geometry: TerminalGeometry { cols: 80, rows: 24 },
        },
        SnapshotWire::RawTail,
    );
    assert!(matches!(
        late_resize,
        TerminalOutcome::Handled(Err(ProtocolError {
            code: ErrorCode::StaleTarget,
            ..
        }))
    ));
    let exited = handled(runtime.handle_terminal(
        connection,
        client,
        RequestId::new(),
        TerminalAction::Resume,
        TerminalRequest::Resume {
            terminal: terminal.clone(),
            after_offset: 8,
        },
        SnapshotWire::RawTail,
    ));
    assert_eq!(exited["exited"], true);
}

#[test]
#[allow(clippy::too_many_lines)] // Preserve the full launch/resume/exit identity scenario.
fn same_model_launches_and_exact_resume_preserve_each_peer_identity() {
    let mut runtime = runtime();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = FakeScope(Ok(scope()));
    let launch = AgentLaunchIntent {
        workspace,
        session: Some(session),
        profile: Some(AgentProfileId::new("claude").unwrap()),
        model: None,
    };
    let first_operation = OperationId::new();
    let first = runtime
        .launch(&first_operation.to_string(), &launch, &resolved)
        .unwrap();
    let first_agent = runtime
        .dispatch
        .binding(first_operation)
        .unwrap()
        .unwrap()
        .worker
        .agent_id;
    let second_operation = OperationId::new();
    let second = runtime
        .launch(&second_operation.to_string(), &launch, &resolved)
        .unwrap();
    let second_agent = runtime
        .dispatch
        .binding(second_operation)
        .unwrap()
        .unwrap()
        .worker
        .agent_id;
    assert_ne!(first_agent, second_agent);
    assert_eq!(
        runtime
            .dispatch
            .agent(first_agent)
            .unwrap()
            .unwrap()
            .current_run,
        Some(first_operation)
    );
    runtime.exit(&second.terminal, 0).unwrap();
    let target = runtime
        .inventory(workspace)
        .resumable
        .into_iter()
        .find_map(|item| {
            item.target
                .filter(|target| target.runtime_id == second.runtime.agent_runtime_id)
        })
        .unwrap();
    let resumed_operation = OperationId::new();
    let resumed = runtime
        .resume_exact(&resumed_operation.to_string(), &target, &resolved)
        .unwrap();
    assert_eq!(
        runtime
            .dispatch
            .binding(resumed_operation)
            .unwrap()
            .unwrap()
            .worker
            .agent_id,
        second_agent
    );
    assert_eq!(
        runtime
            .dispatch
            .agent(first_agent)
            .unwrap()
            .unwrap()
            .current_run,
        Some(first_operation)
    );
    runtime
        .notify_peer(workspace, session, first_agent)
        .unwrap();
    assert_eq!(pty(&runtime).selected.as_ref(), Some(&first.terminal));
    runtime
        .notify_peer(workspace, session, second_agent)
        .unwrap();
    assert_eq!(pty(&runtime).selected.as_ref(), Some(&resumed.terminal));
}

#[test]
fn exit_and_partial_sleep_clear_mcp_caller_tracking_even_when_persistence_fails() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let resolved = FakeScope(Ok(scope()));
    let generation = DaemonGeneration::new();

    // 1. `exit()` encountering `PersistAfterExit` must still clear live tracking.
    let mut exit_runtime = AgentRuntime::new(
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
    let launched = exit_runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: None,
                model: None,
            },
            &resolved,
        )
        .unwrap();
    let cred = exit_runtime.mcp_callers.keys().next().unwrap().clone();
    exit_runtime
        .report_agent_phase(&cred, AgentPhase::Ready)
        .unwrap();
    let saves = exit_runtime
        .store
        .as_any_mut()
        .downcast_mut::<Store>()
        .unwrap()
        .saves;
    exit_runtime
        .store
        .as_any_mut()
        .downcast_mut::<Store>()
        .unwrap()
        .fail_after = Some(saves);
    assert!(exit_runtime.exit(&launched.terminal, 0).is_err());
    assert!(exit_runtime.mcp_callers.is_empty());
    assert!(exit_runtime.reported_phases.is_empty());
    assert!(exit_runtime.last_activity_ms.is_empty());

    // 2. `sleep_runtime_ids()` failing after transitioning one runtime out of `Running`
    // must still clear tracking for the non-running runtime.
    let mut sleep_runtime = AgentRuntime::new(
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
    let first = sleep_runtime
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: None,
                model: None,
            },
            &resolved,
        )
        .unwrap();
    let first_cred = sleep_runtime.mcp_callers.keys().next().unwrap().clone();
    sleep_runtime
        .report_agent_phase(&first_cred, AgentPhase::Ended)
        .unwrap();
    let sleep_saves = sleep_runtime
        .store
        .as_any_mut()
        .downcast_mut::<Store>()
        .unwrap()
        .saves;
    sleep_runtime
        .store
        .as_any_mut()
        .downcast_mut::<Store>()
        .unwrap()
        .fail_after = Some(sleep_saves);
    let ids = std::collections::BTreeSet::from([first.runtime.agent_runtime_id.as_str()]);
    assert!(sleep_runtime.sleep_runtime_ids(&ids).is_err());
    assert!(sleep_runtime.mcp_callers.is_empty());
    assert!(sleep_runtime.reported_phases.is_empty());
    assert!(sleep_runtime.last_activity_ms.is_empty());
}
