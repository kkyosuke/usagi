//! 一定時間 idle な Agent の自動 sleep を固定するテスト。時刻は retention の clock を注入する。

use super::*;
use crate::usecase::runtime::RuntimeState;
use crate::usecase::terminal_retention_ipc::SharedTerminalRetention;
use std::sync::atomic::AtomicI64;
use std::time::Duration;
use usagi_core::domain::clock::WallClock;
use usagi_core::domain::terminal_retention::RetentionBudget;

const HOUR_MS: i64 = 3_600_000;
const DAY: Duration = Duration::from_hours(24);

struct FakeClock(Arc<AtomicI64>);

impl WallClock for FakeClock {
    fn now(&self) -> chrono::DateTime<Utc> {
        chrono::DateTime::from_timestamp_millis(self.0.load(Ordering::SeqCst)).unwrap()
    }
}

struct Fixture {
    agent: AgentRuntime,
    now: Arc<AtomicI64>,
    workspace: WorkspaceId,
    session: SessionId,
    scope: ResolvedAgentScope,
}

impl Fixture {
    fn new(pty: Pty) -> Self {
        let now = Arc::new(AtomicI64::new(1_000 * HOUR_MS));
        let generation = DaemonGeneration::new();
        let mut agent = AgentRuntime::new(
            generation,
            claude_registry(),
            Store::default(),
            Journal::default(),
            pty,
            AgentProfileId::new("claude").unwrap(),
            Geometry { cols: 80, rows: 24 },
        );
        let mut coordinator = RuntimeCoordinator::with_retention(
            16,
            64 * 1024,
            64,
            SharedTerminalRetention::with_budget_and_clock(
                RetentionBudget::default(),
                Arc::new(FakeClock(Arc::clone(&now))),
            ),
        );
        coordinator.activate_generation(generation).unwrap();
        agent.coordinator = coordinator;
        Self {
            agent,
            now,
            workspace: WorkspaceId::new(),
            session: SessionId::new(),
            scope: scope(),
        }
    }

    fn reaping() -> Self {
        Self::new(Pty {
            terminate_success: true,
            ..Pty::default()
        })
    }

    fn advance_hours(&self, hours: i64) {
        self.now.fetch_add(hours * HOUR_MS, Ordering::SeqCst);
    }

    /// Launches one Agent in the fixture session and returns its terminal and
    /// the credential its lifecycle hook reports with.
    fn launch(&mut self) -> (TerminalRef, String) {
        let known = self.agent.mcp_callers.keys().cloned().collect::<Vec<_>>();
        let admission = self
            .agent
            .launch(
                &OperationId::new().to_string(),
                &AgentLaunchIntent {
                    workspace: self.workspace,
                    session: Some(self.session),
                    profile: None,
                    model: None,
                },
                &FakeScope(Ok(self.scope.clone())),
            )
            .unwrap();
        let credential = self
            .agent
            .mcp_callers
            .keys()
            .find(|credential| !known.contains(credential))
            .unwrap()
            .clone();
        (admission.terminal, credential)
    }

    fn report(&mut self, credential: &str, phase: AgentPhase) {
        self.agent
            .report_agent_phase_with_session(credential, phase, None)
            .unwrap();
    }

    fn state(&self, terminal: &TerminalRef) -> RuntimeState {
        let runtime = self
            .agent
            .coordinator
            .runtime_for_terminal(terminal)
            .unwrap();
        self.agent.coordinator.record_for(&runtime).unwrap().state
    }
}

#[test]
fn an_agent_idle_for_the_threshold_sleeps_returns_its_history_and_resumes() {
    let mut fixture = Fixture::reaping();
    let (terminal, credential) = fixture.launch();
    // Enough lines to push history past the 24-row grid.
    fixture
        .agent
        .output(&terminal, "line\r\n".repeat(200).into_bytes())
        .unwrap();
    let grid_cells = 80 * 24;
    assert!(fixture.agent.coordinator.retained_screen_cells() > grid_cells);
    submit_turn(&mut fixture.agent);
    fixture.report(&credential, AgentPhase::Ended);

    fixture.advance_hours(23);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    assert_eq!(fixture.state(&terminal), RuntimeState::Running);
    assert!(fixture.agent.coordinator.retained_screen_cells() > grid_cells);

    fixture.advance_hours(1);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(1));
    assert_eq!(fixture.state(&terminal), RuntimeState::Sleeping);
    assert_eq!(fixture.agent.concurrency().in_use, 0);
    assert_eq!(
        fixture.agent.coordinator.retained_screen_cells(),
        grid_cells
    );
    assert!(fixture.agent.reported_phases.is_empty());
    assert!(fixture.agent.submitted_turns.is_empty());
    assert!(fixture.agent.mcp_callers.is_empty());
    // The last screen stays inspectable while the record is retained.
    assert!(fixture.agent.inspect_terminal(&terminal).is_ok());
    assert_eq!(
        fixture.agent.session_phase(fixture.session),
        AgentPhase::Sleeping
    );
    // A second pass has nothing left to stop.
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    assert!(fixture.agent.last_activity_ms.is_empty());

    let inventory = fixture.agent.inventory(fixture.workspace);
    assert!(inventory.runtimes.iter().any(|runtime| {
        runtime.runtime.terminal == terminal
            && runtime.state == AgentRuntimeInventoryState::Sleeping
    }));
    let target = inventory
        .resumable
        .iter()
        .find(|item| item.available)
        .and_then(|item| item.target.clone())
        .unwrap();
    let resumed = fixture
        .agent
        .resume_exact(
            &OperationId::new().to_string(),
            &target,
            &FakeScope(Ok(fixture.scope.clone())),
        )
        .unwrap();
    assert_eq!(fixture.state(&resumed.terminal), RuntimeState::Running);
    assert_eq!(fixture.agent.concurrency().in_use, 1);
}

#[test]
fn working_unreported_and_unresumable_agents_are_never_slept() {
    let mut fixture = Fixture::reaping();
    let (working, working_credential) = fixture.launch();
    let (waiting, waiting_credential) = fixture.launch();
    let (unreported, _) = fixture.launch();
    let (idle, idle_credential) = fixture.launch();
    fixture.report(&working_credential, AgentPhase::Running);
    fixture.report(&waiting_credential, AgentPhase::Waiting);
    fixture.report(&idle_credential, AgentPhase::Ready);
    fixture.advance_hours(100);

    // Selection is per runtime: busy peers in the same session do not hold
    // the idle one back, and are themselves untouched.
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(1));
    assert_eq!(fixture.state(&idle), RuntimeState::Sleeping);
    for terminal in [&working, &waiting, &unreported] {
        assert_eq!(fixture.state(terminal), RuntimeState::Running);
    }
    assert_eq!(pty(&fixture.agent).terminate_calls, 1);

    // An idle Agent whose profile can no longer resume it keeps running.
    fixture.report(&working_credential, AgentPhase::Ended);
    fixture.advance_hours(100);
    fixture.agent.registry = AdapterRegistry::new();
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    assert_eq!(fixture.state(&working), RuntimeState::Running);
    assert_eq!(pty(&fixture.agent).terminate_calls, 1);
}

#[test]
fn an_unknown_idle_start_counts_from_the_first_pass_that_observes_it() {
    let mut fixture = Fixture::reaping();
    let (terminal, _) = fixture.launch();
    let runtime = fixture
        .agent
        .coordinator
        .runtime_for_terminal(&terminal)
        .unwrap();
    // A phase this daemon holds without knowing when it began.
    fixture
        .agent
        .reported_phases
        .insert(runtime.agent_runtime_id, AgentPhase::Ended);
    fixture.advance_hours(1_000);

    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    fixture.advance_hours(23);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    assert_eq!(fixture.state(&terminal), RuntimeState::Running);
    fixture.advance_hours(1);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(1));
    assert_eq!(fixture.state(&terminal), RuntimeState::Sleeping);
}

#[test]
fn a_restarted_daemon_sleeps_nothing_until_a_phase_is_reported_again() {
    let mut fixture = Fixture::reaping();
    let (terminal, credential) = fixture.launch();
    fixture.report(&credential, AgentPhase::Ended);
    fixture.advance_hours(100);
    // Reported phases and their clocks are process-local: the next daemon
    // generation starts without them.
    fixture.agent.reported_phases.clear();
    fixture.agent.last_activity_ms.clear();

    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    fixture.advance_hours(100);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    assert_eq!(fixture.state(&terminal), RuntimeState::Running);

    fixture.report(&credential, AgentPhase::Ended);
    fixture.advance_hours(23);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    fixture.advance_hours(1);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(1));
}

#[test]
fn a_report_an_attach_input_or_a_prompt_restarts_the_idle_clock() {
    let mut fixture = Fixture::reaping();
    let (terminal, credential) = fixture.launch();
    fixture.report(&credential, AgentPhase::Ready);
    let connection = ConnectionId::new();
    let client = ClientId::new();

    fixture.advance_hours(23);
    fixture.report(&credential, AgentPhase::Ready);
    fixture.advance_hours(23);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));

    let attached = handled(fixture.agent.handle_terminal(
        connection,
        client,
        RequestId::new(),
        TerminalAction::Attach,
        TerminalRequest::Attach {
            terminal: terminal.clone(),
            geometry: None,
        },
        SnapshotWire::RawTail,
    ));
    fixture.advance_hours(23);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));

    handled(fixture.agent.handle_terminal(
        connection,
        client,
        RequestId::new(),
        TerminalAction::Input,
        TerminalRequest::Input {
            terminal: terminal.clone(),
            subscription: attached["subscription"].as_u64().unwrap(),
            input_seq: 0,
            input_operation: None,
            bytes: b"x".to_vec(),
        },
        SnapshotWire::RawTail,
    ));
    fixture.advance_hours(23);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));

    // Polling an open pane is not use: only the attach and the keystroke were.
    handled(fixture.agent.handle_terminal(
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
    fixture
        .agent
        .prompt(
            fixture.workspace,
            Some(fixture.session),
            "continue",
            PromptMode::Live,
        )
        .unwrap();
    fixture.advance_hours(23);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    assert_eq!(fixture.state(&terminal), RuntimeState::Running);

    handled(fixture.agent.handle_terminal(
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
    fixture.advance_hours(1);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(1));
    assert_eq!(fixture.state(&terminal), RuntimeState::Sleeping);
}

#[test]
fn a_process_that_cannot_be_reaped_is_reported_instead_of_marked_sleeping() {
    let mut fixture = Fixture::new(Pty::default());
    let (terminal, credential) = fixture.launch();
    fixture.report(&credential, AgentPhase::Ended);
    fixture.advance_hours(24);

    assert!(fixture.agent.sleep_idle_agents(DAY).is_err());
    assert_ne!(fixture.state(&terminal), RuntimeState::Sleeping);
}

#[test]
fn a_clock_that_moved_backwards_reads_as_no_idle_time() {
    let mut fixture = Fixture::reaping();
    let (terminal, credential) = fixture.launch();
    fixture.report(&credential, AgentPhase::Ended);
    fixture.advance_hours(-48);

    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(0));
    assert_eq!(fixture.state(&terminal), RuntimeState::Running);
}

#[test]
fn a_prompt_for_a_terminal_without_a_runtime_records_no_activity() {
    let mut fixture = Fixture::reaping();
    let foreign = TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };

    // The write is the PTY's to accept or refuse; no idle clock starts for a
    // terminal this daemon runs no Agent on.
    let _ = fixture.agent.submit_live_prompt(&foreign, "hello");
    assert!(fixture.agent.last_activity_ms.is_empty());
}

#[test]
fn decision_answer_reminders_do_not_reset_the_idle_sleep_clock() {
    use usagi_core::domain::id::UserDecisionId;

    let mut fixture = Fixture::reaping();
    let (terminal, credential) = fixture.launch();
    fixture.report(&credential, AgentPhase::Ready);
    let owner = fixture.agent.mcp_user_decision_owner(&credential).unwrap();
    let id = UserDecisionId::new();
    let unread = BTreeMap::from([(id, owner)]);
    let mut notified = BTreeMap::new();
    let base = std::time::Instant::now();

    // Repeated automated reminders over 24 hours must not keep an unresponsive
    // agent awake forever.
    for hour in [6, 12, 18, 23] {
        fixture.advance_hours(if hour == 23 { 5 } else { 6 });
        fixture.agent.notify_decision_answers(
            &unread,
            &mut notified,
            base + Duration::from_hours(hour),
        );
        assert_eq!(notified.len(), 1);
    }
    fixture.advance_hours(1);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(1));
    assert_eq!(fixture.state(&terminal), RuntimeState::Sleeping);
    assert!(fixture.agent.last_activity_ms.is_empty());
}

#[test]
fn exiting_or_closing_an_agent_prunes_last_activity_immediately() {
    let mut fixture = Fixture::reaping();
    let (terminal, credential) = fixture.launch();
    fixture.report(&credential, AgentPhase::Ready);
    assert_eq!(fixture.agent.last_activity_ms.len(), 1);

    fixture.agent.exit(&terminal, 0).unwrap();
    assert!(fixture.agent.last_activity_ms.is_empty());

    let (_terminal2, credential2) = fixture.launch();
    fixture.report(&credential2, AgentPhase::Ready);
    assert_eq!(fixture.agent.last_activity_ms.len(), 1);

    fixture.agent.close_session(fixture.session).unwrap();
    assert!(fixture.agent.last_activity_ms.is_empty());
}

#[test]
fn sleep_idle_agents_excluding_exempts_kept_alive_sessions() {
    let mut fixture = Fixture::reaping();
    let kept_session = fixture.session;
    let (kept_terminal, kept_cred) = fixture.launch();
    fixture.report(&kept_cred, AgentPhase::Ready);

    let other_session = SessionId::new();
    fixture.session = other_session;
    let (other_terminal, other_cred) = fixture.launch();
    fixture.report(&other_cred, AgentPhase::Ready);

    fixture.advance_hours(25);
    let excluded = BTreeSet::from([kept_session]);
    assert_eq!(
        fixture.agent.sleep_idle_agents_excluding(DAY, &excluded),
        Ok(1)
    );
    assert_eq!(fixture.state(&kept_terminal), RuntimeState::Running);
    assert_eq!(fixture.state(&other_terminal), RuntimeState::Sleeping);

    // Removing keep-alive after a protected pass starts a fresh idle window
    // instead of sleeping immediately on the next pass.
    fixture.advance_hours(1);
    assert_eq!(
        fixture
            .agent
            .sleep_idle_agents_excluding(DAY, &BTreeSet::new()),
        Ok(0)
    );
    assert_eq!(fixture.state(&kept_terminal), RuntimeState::Running);
}

#[test]
fn sleep_sessions_sleeps_idle_skips_busy_or_empty_and_surfaces_reap_failures() {
    let mut fixture = Fixture::reaping();
    let idle_session = fixture.session;
    let (idle_terminal, idle_cred) = fixture.launch();
    fixture.report(&idle_cred, AgentPhase::Ready);

    let busy_session = SessionId::new();
    fixture.session = busy_session;
    let (busy_terminal, busy_cred) = fixture.launch();
    fixture.report(&busy_cred, AgentPhase::Running);

    let empty_session = SessionId::new();

    let (slept_agents, slept_sessions, skipped_sessions) = fixture
        .agent
        .sleep_sessions(&[idle_session, busy_session, empty_session])
        .unwrap();
    assert_eq!((slept_agents, slept_sessions, skipped_sessions), (1, 1, 2));
    assert_eq!(fixture.state(&idle_terminal), RuntimeState::Sleeping);
    assert_eq!(fixture.state(&busy_terminal), RuntimeState::Running);

    // Hard reap failure propagates immediately rather than being counted as skipped.
    let mut failing = Fixture::new(Pty {
        terminate_success: false,
        ..Pty::default()
    });
    let fail_session = failing.session;
    let (_fail_terminal, fail_cred) = failing.launch();
    failing.report(&fail_cred, AgentPhase::Ready);
    assert!(failing.agent.sleep_sessions(&[fail_session]).is_err());
}

#[test]
fn idle_sleep_and_capacity_eviction_protect_active_delegation_parents_and_prefer_workers_over_directors()
 {
    let mut fixture = Fixture::reaping();
    let worktree = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    std::fs::write(bin.path().join("claude"), "fixture").unwrap();
    fixture.agent.locator = Box::new(FixtureLocator(bin.path().to_path_buf()));
    fixture.scope = configured_scope(worktree.path());

    // Launch a root Director (session: None) and mark it idle.
    let dir = fixture
        .agent
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace: fixture.workspace,
                session: None,
                profile: None,
                model: None,
            },
            &FakeScope(Ok(fixture.scope.clone())),
        )
        .unwrap();
    let dir_cred = fixture.agent.mcp_callers.keys().next().unwrap().clone();
    let dir_ctx = fixture.agent.mcp_dispatch_context(&dir_cred).unwrap();
    fixture.report(&dir_cred, AgentPhase::Ready);

    // Delegate an active child worker from the Director.
    let child_session = SessionId::new();
    let child_op = OperationId::new();
    let child = fixture
        .agent
        .dispatch(
            &child_op.to_string(),
            &DispatchIntent {
                workspace: fixture.workspace,
                session_name: "active-child".into(),
                caller: dir_ctx.caller.clone(),
                agent: DispatchAgentIntent::New {
                    runtime: AgentProfileId::new("claude").unwrap(),
                    model: ModelSelector::new("test").unwrap(),
                },
                prompt: "work".into(),
            },
            child_session,
            &FakeScope(Ok(fixture.scope.clone())),
        )
        .unwrap();
    let child_cred = fixture
        .agent
        .mcp_callers
        .iter()
        .find(|(_, caller)| caller.runtime.terminal == child.terminal)
        .map(|(cred, _)| cred.clone())
        .unwrap();
    fixture.report(&child_cred, AgentPhase::Running);

    // Launch a separate idle session worker (self-bound, no active children).
    let idle_session = SessionId::new();
    fixture.session = idle_session;
    let (idle_worker, idle_worker_cred) = fixture.launch();
    fixture.report(&idle_worker_cred, AgentPhase::Ready);

    // Advance 25 hours: idle_worker sleeps, Director is protected by active child run!
    fixture.advance_hours(25);
    assert_eq!(fixture.agent.sleep_idle_agents(DAY), Ok(1));
    assert_eq!(fixture.state(&dir.terminal), RuntimeState::Running);
    assert_eq!(fixture.state(&child.terminal), RuntimeState::Running);
    assert_eq!(fixture.state(&idle_worker), RuntimeState::Sleeping);

    // Finish child run so Director no longer has active children, mark both
    // Director and child Ended + exact-resumable, then verify capacity eviction
    // sleeps the session worker (`child`) BEFORE the root Director (`dir`),
    // even though `dir` is older!
    fixture
        .agent
        .report_from_mcp(&child_cred, None, InboxKind::Completed, "done".into(), None)
        .unwrap();
    fixture.report(&dir_cred, AgentPhase::Ended);
    fixture.report(&child_cred, AgentPhase::Ended);
    fixture.advance_hours(1);

    // Rehydrate coordinator at capacity = 2 (currently holding Director + child)
    // and launch a 3rd agent -> capacity eviction must sleep `child` (session worker),
    // keeping `dir` (root Director) running!
    let snapshot = fixture.agent.coordinator.snapshot();
    fixture.agent.coordinator = RuntimeCoordinator::hydrate_with_retention(
        snapshot,
        2,
        64 * 1024,
        64,
        SharedTerminalRetention::with_budget_and_clock(
            RetentionBudget::default(),
            Arc::new(FakeClock(Arc::clone(&fixture.now))),
        ),
    )
    .unwrap();
    let extra_session = SessionId::new();
    fixture.session = extra_session;
    let (_extra, _extra_cred) = fixture.launch();
    assert_eq!(fixture.state(&dir.terminal), RuntimeState::Running);
    assert_eq!(fixture.state(&child.terminal), RuntimeState::Sleeping);
}

#[test]
fn agent_id_for_record_falls_back_to_dispatch_binding_when_provenance_is_missing() {
    let mut fixture = Fixture::reaping();
    let (terminal, _cred) = fixture.launch();
    let mut record = fixture
        .agent
        .coordinator
        .snapshot()
        .records
        .into_iter()
        .find(|record| record.runtime.terminal == terminal)
        .expect("launched runtime has durable record");
    let expected = record
        .launch_provenance
        .as_ref()
        .and_then(|provenance| provenance.agent_id)
        .expect("launched record has agent_id");
    record.launch_provenance = None;
    assert_eq!(fixture.agent.agent_id_for_record(&record), Some(expected));
}
