//! session の presentation 振る舞いを固定するテスト。

#![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract

use super::*;
use crate::presentation::session_commands::{adopt_session_snapshot, sync_overlay_session_roots};

#[test]
#[allow(clippy::too_many_lines)] // Exercise lifecycle refresh through coherent restore with one stable session revision.
fn session_refresh_discovers_an_agent_started_after_its_session_was_observed() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let terminal = scoped_terminal_ref(workspace, Some(session));
    let agent = AgentRuntimeInventoryItem {
        integration: None,
        reported_phase: None,
        operation_id: None,
        agent_id: None,
        launch_provenance: None,
        runtime: AgentRuntimeRef::new(AgentRuntimeId::new(), terminal.clone(), Some(session))
            .unwrap(),
        continuation: AgentContinuationRef::new(),
        state: AgentRuntimeInventoryState::Live,
        resumed_from: None,
    };
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort)).with_agent_tab_intent(
        workspace,
        BTreeSet::new(),
        Box::new(MemoryIntentPort {
            state: Arc::new(Mutex::new(AgentTabIntent::empty(workspace))),
            mutations: Arc::default(),
        }),
    );
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let mut lane = FakeSessionRefreshPort::default();
    let mut retry = crate::presentation::RestoreRetryState::new();
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut worker = SequencedRestorePort {
        terminals: VecDeque::new(),
        agents: VecDeque::new(),
    };
    // MCP publishes the session before starting its Agent. Starting the Agent
    // does not change the session lifecycle revision; later refreshes must still
    // discover it, and a repeated observation must not duplicate its tab.
    for present in [false, true, true] {
        let entries = if present {
            vec![TerminalInventoryEntry {
                terminal: terminal.clone(),
                kind: TerminalKind::Agent,
                live: true,
            }]
        } else {
            Vec::new()
        };
        worker.terminals.extend([Ok(entries.clone()), Ok(entries)]);
        worker.agents.push_back(Ok(AgentInventory {
            workspace_id: workspace,
            runtimes: if present {
                vec![agent.clone()]
            } else {
                Vec::new()
            },
            resumable: Vec::new(),
        }));
    }
    let mut port: Box<dyn AgentCommandPort> = Box::new(worker);
    for (round, expected_agents) in [0, 1, 1].into_iter().enumerate() {
        lane.queued
            .lock()
            .unwrap()
            .push_back(Ok(SessionCommandResult {
                message: "daemon snapshot refreshed".into(),
                sessions: Some(state("demo").sessions),
                session_ids: Some(vec![session]),
                agent_resumes: None,
                session_lifecycles: None,
                session_roles: None,
                root_agent_phase: None,
                session_keep_alives: None,
                revision: Some(7),
                notes_updated_at: None,
                created_session: None,
            }));
        crate::presentation::drain_session_refresh(&mut ui, &mut lane, &mut None);
        let _ = crate::presentation::sync_runtime_sessions(&mut runtime, &ui, &[]);
        ui.set_allowed_agent_sessions([session]);
        let at = std::time::Duration::from_secs(round as u64);
        if ui.take_agent_observation_request() {
            retry.request_observation(at);
        }
        if ui.take_agent_inventory_change_observation_request() {
            retry.request_changed_observation(at);
        }
        assert!(
            retry.begin_if_due(at),
            "refresh {round} must observe external Agents even at the same lifecycle revision"
        );
        let (interaction, revision) = runtime.restore_fence();
        crate::presentation::spawn_restore_job(
            port,
            workspace,
            BTreeSet::from([session]),
            interaction,
            revision,
            sender.clone(),
        );
        let completion = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("restore worker completes before the next refresh");
        let applied = crate::presentation::apply_restore_completion(
            completion,
            &mut ui,
            &mut runtime,
            workspace,
            &BTreeSet::from([session]),
        );
        assert_eq!(
            applied.outcome,
            crate::presentation::RestoreJobOutcome::Applied
        );
        assert!(!retry.complete(at, applied.outcome));
        port = applied.port;
        assert_eq!(ui.last_session_revision, 7);
        assert_eq!(
            ui.agent_inventory().unwrap().runtimes.len(),
            expected_agents
        );
        let pane = runtime.panes().pane(Target::Session(session)).unwrap();
        assert_eq!(pane.tabs().len(), expected_agents);
        if expected_agents == 1 {
            assert!(matches!(&pane.tabs()[0], PaneTab::Live(live) if live.terminal == terminal));
        }
        assert_eq!(runtime.state().workspace(), workspace);
        assert!(
            ui.pane_launches.is_empty(),
            "observation never starts an Agent"
        );
    }
    // Frame drains without a newly published snapshot do not request more IO.
    crate::presentation::drain_session_refresh(&mut ui, &mut lane, &mut None);
    assert!(!ui.take_agent_inventory_change_observation_request());
}

#[test]
fn closeup_live_pr_action_requests_the_active_sessions_prs_without_an_empty_modal() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let target = Target::Session(session);
    let mut state =
        crate::usecase::application::controller::AppState::home(workspace, vec![session]);
    let _ = crate::usecase::application::controller::update(
        &mut state,
        AppEvent::PaneTabAvailability {
            available: true,
            error: None,
        },
    );
    let _ =
        crate::usecase::application::controller::update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.route(), Route::Home(HomeMode::Closeup));
    assert_eq!(state.overlay(), None);

    let event = app_event_from_key(Key::Live(LiveTerminalAction::OpenPullRequests))
        .expect("live PR action maps to a reducer event");
    assert_eq!(
        crate::usecase::application::controller::update(&mut state, event),
        vec![Effect::LoadPullRequests { target }]
    );
    assert_eq!(state.overlay(), None);
    assert!(state.pr_overlay().is_none());
    assert_eq!(state.pr_request(), Some(target));
}

/// tab strip がまだ無い session では、うさぎの click は空の Closeup への
/// 訪問までで止まり、pane を勝手に選ばない。
#[test]
fn a_rabbit_click_on_a_tabless_session_stops_at_its_closeup() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
    let view = WorkspaceView::with_runtime_ids(ws("demo"), state("demo"), vec![session]);
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));

    let _ = runtime.apply_event(AppEvent::IdleElapsed(GARDEN_IDLE_THRESHOLD));
    let click = GardenClick::Visit {
        workspace,
        session,
        agent: Some(AgentRuntimeId::new()),
    };
    // The Garden overlay owns input before the visit reaches Closeup, so a
    // covered pane strip cannot receive the agent click.
    visit_garden_agent(&mut ui, &mut runtime, click);
    assert_eq!(runtime.focused_terminal(), None);
    let _ = runtime.apply_event(AppEvent::GardenClick(click));
    assert_eq!(runtime.state().overlay(), None);
    visit_garden_agent(&mut ui, &mut runtime, click);
    assert_eq!(runtime.focused_terminal(), None);
}

/// #551 acceptance. The frame loop must be "non-blocking drain → projection
/// → draw → input" and nothing else: neither a wake-up tick nor a resize may
/// reach a daemon lane, and no frame may spawn a session worker. Both used
/// to happen on every `Key::Other`, at 62.5Hz.
#[test]
fn ticks_and_resizes_never_reach_a_daemon_lane_or_spawn_a_session_worker() {
    let decision_wakes = Arc::new(AtomicUsize::new(0));
    let decision_polls = Arc::new(AtomicUsize::new(0));
    let lane_wakes = Arc::new(AtomicUsize::new(0));
    let lane_drains = Arc::new(AtomicUsize::new(0));
    let session_calls = Arc::new(Mutex::new(Vec::new()));

    // Forty wake-ups interleaved with forty resizes — the shape of dragging
    // a window edge while nothing else happens — then a modal open/close and
    // quit, all while both lanes stay silent.
    let mut keys = Vec::new();
    for _ in 0..40 {
        keys.push(Key::Other);
        keys.push(Key::Resize);
    }
    keys.extend([
        Key::Char(':'),
        Key::Char('i'),
        Key::Escape,
        Key::CtrlQ,
        Key::Char('y'),
    ]);
    let mut term = FakeTerminal::with_keys(&keys);
    let mut factory = FixedBackendFactory {
        sessions: Some(Box::new(SnapshotSessionPort(Arc::clone(&session_calls)))),
        agent: Some(Box::new(UnavailableAgentCommandPort)),
        launch: None,
        restore: None,
        metrics: Some(Box::new(NoMetrics)),
        browser: Some(Box::new(UnavailableBrowserOpener)),
        session_refresh: Some(Box::new(FakeSessionRefreshPort {
            wakes: Arc::clone(&lane_wakes),
            takes: Arc::clone(&lane_drains),
            queued: Arc::default(),
        })),
        decisions: Some(Box::new(CountingDecisionPort {
            wakes: Arc::clone(&decision_wakes),
            polls: Arc::clone(&decision_polls),
        })),
        session_worktrees: None,
    };

    assert_eq!(
        run_workspace_controller_with_backend(&mut term, snapshot("idle"), &mut factory).unwrap(),
        Exit::Quit
    );

    // One seed wake per lane for the whole run — not one per frame.
    assert_eq!(decision_wakes.load(Ordering::SeqCst), 1);
    assert_eq!(lane_wakes.load(Ordering::SeqCst), 1);
    // The command port, and therefore `std::thread::spawn`, is untouched:
    // the tick no longer runs `SessionCommand::List`.
    assert!(
        session_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );
    // What the loop does do every frame is drain. Since #554 the redraw is
    // gated on the frame's material, so a tick that changes nothing draws
    // nothing — the per-iteration invariant lives in the drain counts, not
    // in the frame count.
    assert!(decision_polls.load(Ordering::SeqCst) >= 80);
    assert!(lane_drains.load(Ordering::SeqCst) >= 80);
    // Draw, modal, and quit all completed with both lanes never answering.
    assert!(
        term.frames
            .iter()
            .any(|frame| frame.join("\n").contains("Overview"))
    );
}

/// The session revision must cross both cache gates in the real composition
/// loop: first rebuild the owned row/path projection, then rebuild and draw
/// the frame that contains it.
#[test]
fn daemon_session_change_invalidates_the_joined_material_and_redraws() {
    reset_projection_build_counts();
    let snapshot = snapshot("session-cache");
    let original = snapshot.session_ids[0];
    let added = SessionId::new();
    let mut added_record = snapshot.state.sessions[0].clone();
    added_record.name = "cache-added".to_owned();
    added_record.root = PathBuf::from("/tmp/session-cache/cache-added");
    let update = SessionCommandResult {
        message: "daemon snapshot changed".to_owned(),
        sessions: Some(vec![snapshot.state.sessions[0].clone(), added_record]),
        session_ids: Some(vec![original, added]),
        agent_resumes: None,
        session_lifecycles: None,
        session_roles: None,
        root_agent_phase: None,
        session_keep_alives: None,
        revision: Some(1),
        notes_updated_at: None,
        created_session: None,
    };
    let mut term = CacheInvalidationTerminal::scripted([
        Key::Other,
        Key::Other,
        Key::Other,
        Key::CtrlQ,
        Key::Char('y'),
    ]);
    let mut factory = FixedBackendFactory {
        sessions: Some(Box::new(UnavailableSessionCommandPort)),
        agent: Some(Box::new(UnavailableAgentCommandPort)),
        launch: None,
        restore: None,
        metrics: Some(Box::new(NoMetrics)),
        browser: Some(Box::new(UnavailableBrowserOpener)),
        session_refresh: Some(Box::new(ScheduledSessionRefreshPort {
            publish_on_take: 3,
            takes: 0,
            update: Some(update),
        })),
        decisions: None,
        session_worktrees: None,
    };

    assert_eq!(
        run_workspace_controller_with_backend(&mut term, snapshot, &mut factory).unwrap(),
        Exit::Quit
    );

    let (session_builds, terminal_builds) = projection_build_counts();
    assert_eq!(session_builds, 2, "the changed session key did not rebuild");
    assert_eq!(terminal_builds, 1, "a session change rebuilt the terminal");
    assert!(
        term.builds_at_draw.contains(&(2, 1)),
        "the frame key did not redraw after the session material rebuild"
    );
    assert!(
        term.frames
            .iter()
            .any(|frame| frame.join("\n").contains("cache-added")),
        "the redrawn frame did not contain the changed session projection"
    );
}

/// A PR belongs to the session that opened it, and sessions are created while
/// the workspace stays open. The lane that observes them is therefore re-aimed
/// from the daemon's own snapshot, not only from the set the workspace was
/// entered with: reducing that snapshot produces the effect, and the frame loop
/// has to dispatch it. While it dropped it, a PR made by a session created
/// after entry reached no surface until the workspace was reopened.
#[test]
fn a_session_created_after_entry_re_aims_the_resident_pr_lane() {
    let snapshot = snapshot("pr-lane");
    let original = snapshot.session_ids[0];
    let original_root = snapshot.state.sessions[0].root.clone();
    let added = SessionId::new();
    let mut added_record = snapshot.state.sessions[0].clone();
    added_record.name = "pr-lane-added".to_owned();
    added_record.root = PathBuf::from("/tmp/pr-lane/pr-lane-added");
    let update = SessionCommandResult {
        message: "daemon snapshot changed".to_owned(),
        sessions: Some(vec![snapshot.state.sessions[0].clone(), added_record]),
        session_ids: Some(vec![original, added]),
        agent_resumes: None,
        session_lifecycles: None,
        session_roles: None,
        root_agent_phase: None,
        session_keep_alives: None,
        revision: Some(1),
        notes_updated_at: None,
        created_session: None,
    };
    let lane = RecordingPrLane::default();
    let mut factory = PrLaneBackendFactory {
        lane: lane.clone(),
        session_refresh: Some(Box::new(ScheduledSessionRefreshPort {
            publish_on_take: 2,
            takes: 0,
            update: Some(update),
        })),
    };
    let mut term = FakeTerminal::with_keys(&[
        Key::Other,
        Key::Other,
        Key::Other,
        Key::Other,
        Key::CtrlQ,
        Key::Char('y'),
    ]);

    assert_eq!(
        run_workspace_controller_with_backend(&mut term, snapshot, &mut factory).unwrap(),
        Exit::Quit
    );

    let observed = lane.observed();
    assert_eq!(
        observed.first().map(Vec::as_slice),
        Some([original].as_slice()),
        "the lane did not start on the sessions the workspace was entered with: {observed:?}"
    );
    assert!(
        observed.iter().any(|targets| targets.contains(&added)),
        "the session created after entry never reached the PR lane: {observed:?}"
    );
    assert_eq!(
        lane.observed_roots(),
        vec![
            vec![(original, original_root.clone())],
            vec![
                (original, original_root),
                (added, PathBuf::from("/tmp/pr-lane/pr-lane-added"))
            ],
        ],
        "the actual frame loop must publish newly observed roots before input"
    );
}

#[test]
fn preview_roots_follow_only_current_snapshots_including_same_named_recreation() {
    let initial = snapshot("preview-roots");
    let old = initial.session_ids[0];
    let original = initial.state.sessions[0].clone();
    let view = WorkspaceView::with_runtime_ids(initial.workspace, initial.state, vec![old]);
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let lane = RecordingPrLane::default();
    let (host, _) = ControllerHost::channel();
    let mut backend = DaemonBackend::new(
        Box::new(host.clone()),
        Box::new(host),
        Box::new(UnavailableBackendPort),
        Box::new(UnavailableBackendPort),
    )
    .with_overlay(Box::new(lane.clone()));
    let mut revision = None;
    sync_overlay_session_roots(&mut backend, &ui, &mut revision);
    sync_overlay_session_roots(&mut backend, &ui, &mut revision);
    assert_eq!(
        lane.observed_roots(),
        vec![vec![(old, original.root.clone())]]
    );

    let changed = |revision, records, ids| SessionCommandResult {
        message: String::new(),
        sessions: Some(records),
        session_ids: Some(ids),
        revision: Some(revision),
        agent_resumes: None,
        session_lifecycles: None,
        session_roles: None,
        root_agent_phase: None,
        session_keep_alives: None,
        notes_updated_at: None,
        created_session: None,
    };
    let fresh = SessionId::new();
    adopt_session_snapshot(&mut ui, changed(2, vec![original.clone()], vec![fresh]));
    sync_overlay_session_roots(&mut backend, &ui, &mut revision);
    assert_eq!(
        lane.observed_roots().last().unwrap(),
        &vec![(fresh, original.root.clone())]
    );
    let count = lane.observed_roots().len();
    adopt_session_snapshot(&mut ui, changed(1, vec![original.clone()], vec![old]));
    sync_overlay_session_roots(&mut backend, &ui, &mut revision);
    assert_eq!(
        lane.observed_roots().len(),
        count,
        "a late snapshot must not restore a removed identity"
    );

    let mut moved = original;
    moved.root = PathBuf::from("/tmp/preview-roots/moved");
    adopt_session_snapshot(&mut ui, changed(3, vec![moved.clone()], vec![fresh]));
    sync_overlay_session_roots(&mut backend, &ui, &mut revision);
    assert_eq!(
        lane.observed_roots().last().unwrap(),
        &vec![(fresh, moved.root)]
    );
    adopt_session_snapshot(&mut ui, changed(4, vec![], vec![]));
    sync_overlay_session_roots(&mut backend, &ui, &mut revision);
    assert_eq!(lane.observed_roots().last().unwrap().as_slice(), []);
}

/// Dispatching a batch of reducer effects is also where a stop takes effect.
/// The loop's teardown *is* returning, so a stop must end the batch at the
/// effect that asked for it instead of being averaged over the rest. No daemon
/// snapshot reduces to one today, which is exactly why the contract is pinned
/// here: the shell-fed dispatcher is shared, and a future event that does ask
/// to leave must not be answered by running the effects behind it first.
#[test]
fn a_stopping_effect_ends_the_dispatched_batch() {
    use crate::presentation::frame_loop::dispatch_reducer_effects;

    let session = SessionId::new();
    let lane = RecordingPrLane::default();
    let (host, _actions) = ControllerHost::channel();
    let mut backend = DaemonBackend::new(
        Box::new(host.clone()),
        Box::new(host),
        Box::new(UnavailableBackendPort),
        Box::new(UnavailableBackendPort),
    )
    .with_overlay(Box::new(lane.clone()));

    assert_eq!(dispatch_reducer_effects(&mut backend, Vec::new()), None);
    assert_eq!(
        dispatch_reducer_effects(
            &mut backend,
            vec![Effect::SyncPullRequestTargets {
                sessions: vec![session],
            }],
        ),
        None
    );
    assert_eq!(
        dispatch_reducer_effects(
            &mut backend,
            vec![
                Effect::Detach,
                Effect::SyncPullRequestTargets {
                    sessions: Vec::new(),
                },
            ],
        ),
        Some(crate::presentation::WorkspaceStep::Quit)
    );
    assert_eq!(
        dispatch_reducer_effects(&mut backend, vec![Effect::LeaveWorkspace]),
        Some(crate::presentation::WorkspaceStep::Back)
    );
    assert_eq!(
        lane.observed(),
        vec![vec![session]],
        "an effect behind the stop still reached its port"
    );
}

#[test]
fn malformed_session_identity_refreshes_clear_rows_ids_and_agent_targets() {
    let workspace = WorkspaceId::new();
    let first = SessionId::new();
    let second = SessionId::new();
    let mut records = state("demo").sessions;
    records.push(SessionRecord {
        name: "second".to_owned(),
        root: "/tmp/demo/.usagi/sessions/second".into(),
        ..records[0].clone()
    });

    for invalid_ids in [None, Some(vec![first]), Some(vec![first, first])] {
        let view = WorkspaceView::with_runtime_ids(
            ws("demo"),
            WorkspaceState {
                sessions: records.clone(),
                ..WorkspaceState::default()
            },
            vec![first, second],
        );
        let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort)).with_agent_context(
            workspace,
            vec![first, second],
            Box::new(UnavailableAgentCommandPort),
        );

        crate::presentation::apply_session_projection(
            &mut ui,
            Some(records.clone()),
            invalid_ids,
            None,
            None,
            None,
            None,
        );

        assert_eq!(ui.workspace.sessions(), []);
        assert_eq!(ui.workspace.session_ids(), []);
        assert_eq!(
            ui.agent.as_ref().unwrap().sessions,
            [] as [usagi_core::domain::id::SessionId; 0]
        );
    }
}

#[test]
fn controller_loop_opens_the_create_form_from_the_new_session_row() {
    // An empty workspace shows only root and `+ new session`, so one Down
    // reaches the create entry deterministically.
    let snapshot = snapshot_with_generated_runtime_ids(
        ws("empty"),
        WorkspaceState {
            sessions: Vec::new(),
            session_notes: std::collections::BTreeMap::new(),
            session_display_names: std::collections::BTreeMap::new(),
            root_notes: Scratchpad::default(),
            updated_at: now(),
        },
    );
    let terminal = TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: snapshot.workspace_id,
        session_id: None,
        worktree_id: WorktreeId::new(),
    };
    // Down → + new session, Enter opens the create form, type a name, Esc
    // closes it, then Ctrl-Q + y detaches.
    let keys = [
        Key::Down,
        Key::Enter,
        Key::Char('a'),
        Key::Char('p'),
        Key::Char('i'),
        Key::Escape,
        Key::CtrlQ,
        Key::Char('y'),
    ];
    let mut term = FakeTerminal::with_keys(&keys);
    let result = run_workspace_controller(
        &mut term,
        snapshot,
        Box::new(UnavailableSessionCommandPort),
        Box::new(SuccessfulAgentPort(terminal.clone())),
        launch_port(Box::new(SuccessfulAgentPort(terminal))),
        Box::new(UnavailableDecisionCommandPort),
        Box::new(UnavailableEnvironmentStore),
        Box::new(NoDesktopNotifications),
        Box::new(NoMetrics),
        Box::new(UnavailableBrowserOpener),
    );

    assert!(matches!(result, Ok(Exit::Quit)));
    // The inline `+ new session` row rendered the typed name, confirming the
    // create-entry seam works through the controller loop. It is inline in the
    // sidebar, not a centered modal, so the old "New session" modal title never
    // appears.
    assert!(
        term.frames
            .iter()
            .any(|frame| frame.join("\n").contains("api"))
    );
    assert!(
        term.frames
            .iter()
            .all(|frame| !frame.join("\n").contains("New session"))
    );
}

#[test]
fn controller_loop_dispatches_each_ctrl_a_representation_once_to_the_session_port() {
    struct SignallingSessionPort {
        calls: Arc<AtomicUsize>,
        create_call: std::sync::mpsc::Sender<String>,
    }

    impl SessionCommandPort for SignallingSessionPort {
        fn execute(
            &self,
            _: &Workspace,
            _: Option<&SessionRecord>,
            command: SessionCommand,
        ) -> Result<SessionCommandResult, String> {
            let SessionCommand::Create { name, .. } = command else {
                return Err("unexpected session command".to_owned());
            };
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.create_call
                .send(name)
                .map_err(|error| error.to_string())?;
            Ok(SessionCommandResult::message("daemon accepted"))
        }
    }

    // The composition adapter normalizes a modified Ctrl+A to LineStart,
    // preserves a raw control byte as U+0001, and carries Home as Home. All
    // three must enter the same controller form and lifecycle dispatch path.
    for create_key in [Key::LineStart, Key::Char('\u{1}'), Key::Home] {
        let snapshot = snapshot_with_generated_runtime_ids(
            ws("empty"),
            WorkspaceState {
                sessions: Vec::new(),
                session_notes: std::collections::BTreeMap::new(),
                session_display_names: std::collections::BTreeMap::new(),
                root_notes: Scratchpad::default(),
                updated_at: now(),
            },
        );
        let terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: snapshot.workspace_id,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let (create_call, observed_create) = std::sync::mpsc::channel();
        let keys = [
            create_key.clone(),
            Key::Char('a'),
            Key::Char('p'),
            Key::Char('i'),
            Key::Enter,
            Key::CtrlQ,
            Key::Char('y'),
        ];
        let mut term = FakeTerminal::with_keys_waiting_for_create(&keys, observed_create);

        let result = run_workspace_controller(
            &mut term,
            snapshot,
            Box::new(SignallingSessionPort {
                calls: calls.clone(),
                create_call,
            }),
            Box::new(SuccessfulAgentPort(terminal.clone())),
            launch_port(Box::new(SuccessfulAgentPort(terminal))),
            Box::new(UnavailableDecisionCommandPort),
            Box::new(UnavailableEnvironmentStore),
            Box::new(NoDesktopNotifications),
            Box::new(NoMetrics),
            Box::new(UnavailableBrowserOpener),
        );

        assert!(matches!(result, Ok(Exit::Quit)), "{create_key:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{create_key:?}");
        assert_eq!(term.observed_creates, ["api"], "{create_key:?}");
    }
}

#[test]
fn drain_session_completions_refluxes_create_failure_with_its_token() {
    let snapshot = snapshot("demo");
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let token = PendingToken::from_raw(41);

    // A create worker returned a display-safe daemon rejection (e.g. a name the
    // daemon refuses). The legacy path used to drop this on the floor; it must
    // now reflux as a controller notice so the user sees the failure.
    let (backend_completions, backend_receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let result = Err("daemon refused the session".to_owned());
    let completion = crate::presentation::SessionBackendCompletion::Create {
        token,
        name: "atlas".to_owned(),
        before: Vec::new(),
        completions: backend_completions,
    };
    crate::presentation::emit_session_command_result(&result, &completion);
    ui.active_session_command = Some(ActiveSessionCommand {
        id: 1,
        inherited: false,
    });
    ui.session_completion_sender
        .send(crate::presentation::SessionCommandCompletion {
            workspace: ui.workspace.record().path.clone(),
            command_id: 1,
            result,
            completion,
        })
        .unwrap();

    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);
    assert!(matches!(
        backend_receiver.recv().unwrap(),
        AppEvent::OperationResult(result)
            if result.token == token
                && !result.succeeded
                && result.created.is_none()
                && result.notice.as_ref().is_some_and(|notice| notice.message == "daemon refused the session")
    ));
}

/// One completion, as the lane would receive it from a worker.
fn lane_completion(
    workspace: &std::path::Path,
    command_id: u64,
    result: Result<SessionCommandResult, String>,
    completion: crate::presentation::SessionBackendCompletion,
) -> crate::presentation::SessionCommandCompletion {
    crate::presentation::SessionCommandCompletion {
        workspace: workspace.to_path_buf(),
        command_id,
        result,
        completion,
    }
}

fn create_completion(before: Vec<SessionId>) -> crate::presentation::SessionBackendCompletion {
    let (completions, receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    // The reducer sink a torn-down composition leaves behind is closed; keeping
    // the receiver alive here would make it look live.
    drop(receiver);
    crate::presentation::SessionBackendCompletion::Create {
        token: PendingToken::from_raw(7),
        name: "atlas".to_owned(),
        before,
        completions,
    }
}

fn created_snapshot(created: SessionId) -> SessionCommandResult {
    SessionCommandResult {
        sessions: Some(snapshot_with_sessions("demo", &["atlas"]).state.sessions),
        session_ids: Some(vec![created]),
        ..SessionCommandResult::message("created")
    }
}

#[test]
fn a_create_that_lands_after_its_project_left_is_carried_to_the_next_composition() {
    // The user started a create, switched projects, and the daemon answered
    // while another project owned the screen. The composition that started it is
    // gone, so the completion matches no admitted command — but its outcome must
    // not vanish with the composition that asked for it (#768).
    let snapshot = snapshot("demo");
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let workspace_path = ui.workspace.record().path.clone();
    let command_id = command_lane
        .admit(&workspace_path, None, None)
        .expect("an idle workspace admits its first command");

    // A torn-down composition leaves no admitted command behind.
    ui.active_session_command = None;
    ui.session_completion_sender
        .send(lane_completion(
            &workspace_path,
            command_id,
            Err("daemon refused the session\ninternal detail".to_owned()),
            create_completion(Vec::new()),
        ))
        .unwrap();
    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);

    // The admission is released and only the safe first line is carried.
    assert_eq!(
        command_lane.take_carried(&workspace_path),
        Some(CarriedOutcome::Create {
            name: "atlas".to_owned(),
            error: Some("daemon refused the session".to_owned()),
        })
    );
    assert!(command_lane.take_carried(&workspace_path).is_none());
}

#[test]
fn a_carried_create_that_returned_no_session_is_a_failure_not_a_silent_success() {
    // `emit_session_command_result` treats a daemon `Ok` with no new session as
    // a failure. The carried path has to agree, or a project switch would turn
    // that failure into "session created" with no row to show for it (#768).
    let snapshot = snapshot("demo");
    let existing = snapshot.session_ids.clone();
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let workspace_path = ui.workspace.record().path.clone();

    for (result, expected) in [
        (
            SessionCommandResult {
                session_ids: Some(existing.clone()),
                ..SessionCommandResult::message("nothing new")
            },
            Some("daemon did not return the created session".to_owned()),
        ),
        (
            SessionCommandResult {
                sessions: Some(
                    snapshot_with_sessions("demo", &["another-client"])
                        .state
                        .sessions,
                ),
                session_ids: Some(vec![SessionId::new()]),
                ..SessionCommandResult::message("someone else created a session")
            },
            Some("daemon did not return the created session".to_owned()),
        ),
        (created_snapshot(SessionId::new()), None),
    ] {
        let command_id = command_lane
            .admit(&workspace_path, Some("atlas".to_owned()), None)
            .expect("the previous command released its admission");
        ui.active_session_command = None;
        ui.session_completion_sender
            .send(lane_completion(
                &workspace_path,
                command_id,
                Ok(result),
                create_completion(existing.clone()),
            ))
            .unwrap();
        crate::presentation::drain_session_completions(&mut ui, &mut command_lane);
        assert_eq!(
            command_lane.take_carried(&workspace_path),
            Some(CarriedOutcome::Create {
                name: "atlas".to_owned(),
                error: expected,
            })
        );
    }
}

#[test]
fn a_remove_that_lands_after_its_project_left_carries_only_its_failure() {
    // A remove leaves no dialog to reopen, but a failure the user never sees is
    // the same silence #768 is about. A success has nothing left to explain.
    let snapshot = snapshot_with_sessions("demo", &["api"]);
    let removed = snapshot.session_ids[0];
    let view = WorkspaceView::with_runtime_ids(
        snapshot.workspace,
        snapshot.state,
        snapshot.session_ids.clone(),
    );
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let workspace_path = ui.workspace.record().path.clone();

    for (result, expected) in [
        (
            Err("daemon refused the removal".to_owned()),
            Some(CarriedOutcome::Failed(
                "daemon refused the removal".to_owned(),
            )),
        ),
        (Ok(SessionCommandResult::message("removed")), None),
    ] {
        let command_id = command_lane
            .admit(&workspace_path, None, Some(removed))
            .expect("the previous command released its admission");
        ui.active_session_command = None;
        let (completions, receiver) =
            crate::usecase::application::daemon_backend::Completions::channel();
        drop(receiver);
        ui.session_completion_sender
            .send(lane_completion(
                &workspace_path,
                command_id,
                result,
                crate::presentation::SessionBackendCompletion::Remove {
                    session: removed,
                    before: Vec::new(),
                    completions,
                },
            ))
            .unwrap();
        crate::presentation::drain_session_completions(&mut ui, &mut command_lane);
        assert_eq!(command_lane.take_carried(&workspace_path), expected);
    }
}

#[test]
fn a_stale_completion_releases_no_admission_its_workspace_does_not_own() {
    // A completion whose identity the workspace no longer owns must not release
    // a newer command's admission.
    let mut command_lane = SessionCommandLane::new();
    let workspace_path = std::path::PathBuf::from("/tmp/demo");
    let newer = command_lane
        .admit(&workspace_path, Some("atlas".to_owned()), None)
        .expect("an idle workspace admits its first command");
    assert!(command_lane.admit(&workspace_path, None, None).is_none());
    assert_eq!(command_lane.in_flight_id(&workspace_path), Some(newer));
}

#[test]
fn a_reopened_project_adopts_its_in_flight_command_and_redraws_its_skeleton() {
    // Coming back to a project must not fence out the command it still has in
    // flight, and the create or remove the user started has to look like it is
    // still running instead of leaving the sidebar with no sign of it (#768).
    let snapshot = snapshot_with_sessions("demo", &["api"]);
    let removed = snapshot.session_ids[0];
    let view = WorkspaceView::with_runtime_ids(
        snapshot.workspace,
        snapshot.state,
        snapshot.session_ids.clone(),
    );
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let workspace_path = ui.workspace.record().path.clone();

    // Nothing in flight: a fresh composition adopts nothing.
    adopt_session_command_lane(&command_lane, &workspace_path, &mut ui);
    assert_eq!(ui.active_session_command, None);
    assert!(ui.creating_session.is_none());
    assert_eq!(ui.removing_session, None);

    let create_id = command_lane
        .admit(&workspace_path, Some("atlas".to_owned()), None)
        .expect("an idle workspace admits its first command");
    adopt_session_command_lane(&command_lane, &workspace_path, &mut ui);
    assert_eq!(
        ui.active_session_command,
        Some(ActiveSessionCommand {
            id: create_id,
            inherited: true,
        })
    );
    assert_eq!(
        ui.creating_session
            .as_ref()
            .map(|create| create.name.as_str()),
        Some("atlas")
    );
    assert_eq!(ui.removing_session, None);

    // A remove redraws its own skeleton and clears the create's.
    let other = std::path::PathBuf::from("/tmp/other");
    let remove_id = command_lane
        .admit(&other, None, Some(removed))
        .expect("a second workspace admits its own command");
    adopt_session_command_lane(&command_lane, &other, &mut ui);
    assert_eq!(
        ui.active_session_command,
        Some(ActiveSessionCommand {
            id: remove_id,
            inherited: true,
        })
    );
    assert!(ui.creating_session.is_none());
    assert_eq!(ui.removing_session, Some(removed));
}

#[test]
fn an_inherited_create_reports_its_outcome_instead_of_clearing_the_skeleton_in_silence() {
    // The skeleton was redrawn from the lane, so this composition owns it — but
    // the reducer sink that would have reported the outcome died with the
    // composition that started the create. Clearing the skeleton without a word
    // is exactly the silence #768 is about.
    let snapshot = snapshot("demo");
    let workspace_id = snapshot.workspace_id;
    let view = WorkspaceView::with_runtime_ids(
        snapshot.workspace,
        snapshot.state,
        snapshot.session_ids.clone(),
    );
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let workspace_path = ui.workspace.record().path.clone();
    let mut runtime = WorkspaceRuntime::new(workspace_id, snapshot.session_ids);
    let command_id = command_lane
        .admit(&workspace_path, None, None)
        .expect("an idle workspace admits its first command");
    adopt_session_command_lane(&command_lane, &workspace_path, &mut ui);

    ui.session_completion_sender
        .send(lane_completion(
            &workspace_path,
            command_id,
            Err("worktree path already exists".to_owned()),
            create_completion(Vec::new()),
        ))
        .unwrap();
    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);

    // The skeleton clears here, and the outcome is handed to the next frame.
    assert!(ui.creating_session.is_none());
    assert_eq!(ui.active_session_command, None);
    deliver_carried_outcome(&mut command_lane, &workspace_path, &mut runtime);
    assert_eq!(runtime.state().overlay(), Some(Overlay::CreateSessionError));
    assert_eq!(
        runtime
            .state()
            .create_session_error()
            .map(|notice| notice.message.as_str()),
        Some("worktree path already exists")
    );
    // Delivered exactly once.
    assert!(command_lane.take_carried(&workspace_path).is_none());
}

#[test]
fn an_inherited_remove_failure_reaches_the_user_as_a_notice() {
    let snapshot = snapshot_with_sessions("demo", &["api"]);
    let workspace_id = snapshot.workspace_id;
    let removed = snapshot.session_ids[0];
    let view = WorkspaceView::with_runtime_ids(
        snapshot.workspace,
        snapshot.state,
        snapshot.session_ids.clone(),
    );
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let workspace_path = ui.workspace.record().path.clone();
    let mut runtime = WorkspaceRuntime::new(workspace_id, snapshot.session_ids);
    let command_id = command_lane
        .admit(&workspace_path, None, None)
        .expect("an idle workspace admits its first command");
    adopt_session_command_lane(&command_lane, &workspace_path, &mut ui);

    let (completions, receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    drop(receiver);
    ui.session_completion_sender
        .send(lane_completion(
            &workspace_path,
            command_id,
            Err("session is busy".to_owned()),
            crate::presentation::SessionBackendCompletion::Remove {
                session: removed,
                before: Vec::new(),
                completions,
            },
        ))
        .unwrap();
    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);

    deliver_carried_outcome(&mut command_lane, &workspace_path, &mut runtime);
    assert_eq!(
        runtime
            .state()
            .notice()
            .map(|notice| notice.message.as_str()),
        Some("session is busy")
    );
    assert_eq!(runtime.state().overlay(), None);
}

#[test]
fn a_create_this_composition_started_reports_through_its_own_sink_only() {
    // The composition that started the create still owns a live reducer sink,
    // so nothing is carried and the outcome is not reported twice.
    let snapshot = snapshot("demo");
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let workspace_path = ui.workspace.record().path.clone();
    let command_id = command_lane
        .admit(&workspace_path, None, None)
        .expect("an idle workspace admits its first command");
    ui.active_session_command = Some(ActiveSessionCommand {
        id: command_id,
        inherited: false,
    });

    ui.session_completion_sender
        .send(lane_completion(
            &workspace_path,
            command_id,
            Err("worktree path already exists".to_owned()),
            create_completion(Vec::new()),
        ))
        .unwrap();
    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);

    assert!(command_lane.take_carried(&workspace_path).is_none());
}

#[test]
fn session_commands_reject_the_second_request_as_busy() {
    let snapshot = snapshot("demo");
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let (first_completions, _) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let (second_completions, _) =
        crate::usecase::application::daemon_backend::Completions::channel();

    assert!(crate::presentation::begin_session_command(
        &mut ui,
        &mut command_lane,
        SessionCommand::List,
        crate::presentation::SessionBackendCompletion::Remove {
            session: SessionId::new(),
            before: Vec::new(),
            completions: first_completions,
        },
    ));
    assert!(!crate::presentation::begin_session_command(
        &mut ui,
        &mut command_lane,
        SessionCommand::List,
        crate::presentation::SessionBackendCompletion::Remove {
            session: SessionId::new(),
            before: Vec::new(),
            completions: second_completions,
        },
    ));
}

#[test]
fn stale_session_completion_does_not_replace_a_newer_snapshot() {
    let snapshot = snapshot("demo");
    let original = snapshot.session_ids[0];
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let (newer_completions, _) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let (older_completions, _) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let newer = SessionId::new();
    let mut newer_record = ui.workspace.sessions()[0].clone();
    newer_record.name = "newer".to_owned();

    ui.active_session_command = Some(ActiveSessionCommand {
        id: 2,
        inherited: false,
    });
    ui.session_completion_sender
        .send(crate::presentation::SessionCommandCompletion {
            workspace: ui.workspace.record().path.clone(),
            command_id: 2,
            result: Ok(SessionCommandResult {
                message: "newer".to_owned(),
                sessions: Some(vec![newer_record]),
                session_ids: Some(vec![newer]),
                agent_resumes: None,
                session_lifecycles: None,
                session_roles: None,
                root_agent_phase: None,
                session_keep_alives: None,
                revision: Some(2),
                notes_updated_at: None,
                created_session: None,
            }),
            completion: crate::presentation::SessionBackendCompletion::Remove {
                session: SessionId::new(),
                before: vec![original],
                completions: newer_completions,
            },
        })
        .unwrap();
    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);

    ui.active_session_command = Some(ActiveSessionCommand {
        id: 1,
        inherited: false,
    });
    ui.session_completion_sender
        .send(crate::presentation::SessionCommandCompletion {
            workspace: ui.workspace.record().path.clone(),
            command_id: 1,
            result: Ok(SessionCommandResult {
                message: "older".to_owned(),
                sessions: Some(ui.workspace.sessions().to_vec()),
                session_ids: Some(vec![original]),
                agent_resumes: None,
                session_lifecycles: None,
                session_roles: None,
                root_agent_phase: None,
                session_keep_alives: None,
                revision: Some(1),
                notes_updated_at: None,
                created_session: None,
            }),
            completion: crate::presentation::SessionBackendCompletion::Remove {
                session: SessionId::new(),
                before: vec![newer],
                completions: older_completions,
            },
        })
        .unwrap();

    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);
    assert_eq!(ui.workspace.session_ids(), &[newer]);
    assert_eq!(ui.workspace.sessions()[0].name, "newer");
}

#[test]
fn create_completion_refuses_missing_ambiguous_or_old_requested_identity() {
    let id = SessionId::new();
    let other = SessionId::new();
    let records = |names: &[&str]| Some(snapshot_with_sessions("demo", names).state.sessions);
    for (sessions, ids, before) in [
        (None, Some(vec![id]), vec![]),
        (records(&["atlas"]), None, vec![]),
        (records(&["atlas"]), Some(vec![]), vec![]),
        (records(&["atlas", "other"]), Some(vec![id, id]), vec![]),
        (records(&["other"]), Some(vec![other]), vec![]),
        (records(&["atlas", "atlas"]), Some(vec![id, other]), vec![]),
        (records(&["atlas"]), Some(vec![id]), vec![id]),
    ] {
        let (completions, receiver) =
            crate::usecase::application::daemon_backend::Completions::channel();
        let result = SessionCommandResult {
            sessions,
            session_ids: ids,
            ..SessionCommandResult::message("completed")
        };
        let completion = crate::presentation::SessionBackendCompletion::Create {
            token: PendingToken::from_raw(1),
            name: "atlas".into(),
            before,
            completions,
        };
        crate::presentation::emit_session_command_result(&Ok(result), &completion);
        assert!(
            matches!(receiver.recv().unwrap(), AppEvent::OperationResult(result) if !result.succeeded && result.created.is_none())
        );
    }
}

#[test]
fn drain_session_completions_refluxes_create_success_with_created_identity() {
    let snapshot = snapshot("demo");
    let existing = snapshot.session_ids[0];
    let created = SessionId::new();
    let concurrent = SessionId::new();
    let mut records = snapshot.state.sessions.clone();
    let mut new_record = records[0].clone();
    new_record.name = "atlas".to_owned();
    let mut other_record = new_record.clone();
    other_record.name = "another-client".to_owned();
    records.push(other_record);
    records.push(new_record);
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let token = PendingToken::from_raw(42);
    let (completions, receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let result = Ok(SessionCommandResult {
        message: "created".to_owned(),
        sessions: Some(records),
        session_ids: Some(vec![existing, concurrent, created]),
        agent_resumes: None,
        session_lifecycles: None,
        session_roles: None,
        root_agent_phase: None,
        session_keep_alives: None,
        revision: None,
        notes_updated_at: None,
        created_session: None,
    });
    let completion = crate::presentation::SessionBackendCompletion::Create {
        token,
        name: "atlas".to_owned(),
        before: vec![existing],
        completions,
    };
    crate::presentation::emit_session_command_result(&result, &completion);
    ui.active_session_command = Some(ActiveSessionCommand {
        id: 1,
        inherited: false,
    });

    ui.session_completion_sender
        .send(crate::presentation::SessionCommandCompletion {
            workspace: ui.workspace.record().path.clone(),
            command_id: 1,
            result,
            completion,
        })
        .unwrap();
    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);

    assert!(matches!(
        receiver.recv().unwrap(),
        AppEvent::OperationResult(result)
            if result.token == token && result.succeeded && result.created == Some(created)
    ));
}

#[test]
fn session_snapshot_completion_preserves_fallback_and_reports_failure_once() {
    let existing = SessionId::new();
    let (completions, receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let completion = crate::presentation::SessionBackendCompletion::Remove {
        session: SessionId::new(),
        before: vec![existing],
        completions,
    };
    crate::presentation::emit_session_command_result(
        &Ok(SessionCommandResult::message("legacy snapshot")),
        &completion,
    );
    assert!(matches!(
        receiver.recv().unwrap(),
        AppEvent::Backend(BackendEvent::Sessions(sessions)) if sessions == [existing]
    ));
    assert!(receiver.try_recv().is_err());

    let (completions, receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let completion = crate::presentation::SessionBackendCompletion::Remove {
        session: SessionId::new(),
        before: vec![existing],
        completions,
    };
    crate::presentation::emit_session_command_result(
        &Err("daemon unavailable".to_owned()),
        &completion,
    );
    assert!(matches!(
        receiver.recv().unwrap(),
        AppEvent::Backend(BackendEvent::Notice(notice)) if notice.message == "daemon unavailable"
    ));
    assert!(receiver.try_recv().is_err());

    let (completions, receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let completion = crate::presentation::SessionBackendCompletion::Sleep {
        before: vec![existing],
        completions,
    };
    crate::presentation::emit_session_command_result(
        &Ok(SessionCommandResult::message("slept")),
        &completion,
    );
    assert!(matches!(
        receiver.recv().unwrap(),
        AppEvent::Backend(BackendEvent::Sessions(sessions)) if sessions == [existing]
    ));
    assert!(matches!(
        receiver.recv().unwrap(),
        AppEvent::Backend(BackendEvent::Notice(notice)) if notice.message == "slept"
    ));

    let (completions, receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let completion = crate::presentation::SessionBackendCompletion::Sleep {
        before: vec![existing],
        completions,
    };
    crate::presentation::emit_session_command_result(&Err("sleep refused".to_owned()), &completion);
    assert!(matches!(
        receiver.recv().unwrap(),
        AppEvent::Backend(BackendEvent::Notice(notice)) if notice.message == "sleep refused"
    ));
}

#[test]
fn session_worker_panic_completes_and_returns_the_port() {
    let snapshot = snapshot("demo");
    let workspace = snapshot.workspace_id;
    let session = snapshot.session_ids[0];
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(
        &command_lane,
        view,
        Box::new(PanicOnceSessionPort {
            existing: session,
            created: SessionId::new(),
            panics: AtomicBool::new(true),
        }),
    );
    let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
    let (mut host, actions) = ControllerHost::channel();
    let failed = enqueue_session_request(
        &mut host,
        ConcurrentSessionRequest::Create(1),
        workspace,
        session,
    );
    drain_host_actions(
        &actions,
        &mut ui,
        &mut command_lane,
        &mut runtime,
        &mut std::collections::HashMap::new(),
    );
    assert!(matches!(
        failed
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap(),
        AppEvent::OperationResult(result)
            if !result.succeeded
                && result.notice.as_ref().is_some_and(|notice| notice.message == "session command worker failed")
    ));
    for _ in 0..100 {
        drain_session_completions(&mut ui, &mut command_lane);
        if ui.active_session_command.is_none() {
            break;
        }
        std::thread::yield_now();
    }
    assert!(ui.active_session_command.is_none());

    let recovered = enqueue_session_request(
        &mut host,
        ConcurrentSessionRequest::Create(2),
        workspace,
        session,
    );
    drain_host_actions(
        &actions,
        &mut ui,
        &mut command_lane,
        &mut runtime,
        &mut std::collections::HashMap::new(),
    );
    assert!(matches!(
        recovered
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap(),
        AppEvent::OperationResult(result) if result.succeeded
    ));
}

#[test]
fn closed_session_host_channel_completes_each_effect_once() {
    use crate::usecase::application::daemon_backend::SessionLifecyclePort as _;

    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let (mut host, actions) = ControllerHost::channel();
    drop(actions);

    for request in [
        ConcurrentSessionRequest::Create(1),
        ConcurrentSessionRequest::Remove,
        ConcurrentSessionRequest::Sleep,
    ] {
        let completion = enqueue_session_request(&mut host, request, workspace, session);
        assert!(matches!(
            completion
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap(),
            AppEvent::OperationResult(_) | AppEvent::Backend(BackendEvent::Notice(_))
        ));
        assert!(completion.try_recv().is_err());
    }

    let (completions, completion) =
        crate::usecase::application::daemon_backend::Completions::channel();
    host.refresh(workspace, completions);
    assert!(matches!(
        completion
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap(),
        AppEvent::Backend(BackendEvent::Notice(_))
    ));
    assert!(completion.try_recv().is_err());
}

#[test]
fn out_of_order_session_completion_cannot_release_the_active_port() {
    let snapshot = snapshot("demo");
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    ui.active_session_command = Some(ActiveSessionCommand {
        id: 2,
        inherited: false,
    });
    let result = Ok(SessionCommandResult::message("done"));
    let (completions, _) = crate::usecase::application::daemon_backend::Completions::channel();

    ui.session_completion_sender
        .send(crate::presentation::SessionCommandCompletion {
            workspace: ui.workspace.record().path.clone(),
            command_id: 1,
            result: result.clone(),
            completion: crate::presentation::SessionBackendCompletion::Remove {
                session: SessionId::new(),
                before: Vec::new(),
                completions,
            },
        })
        .unwrap();
    drain_session_completions(&mut ui, &mut command_lane);
    assert_eq!(ui.active_session_command.map(|command| command.id), Some(2));

    let (completions, _) = crate::usecase::application::daemon_backend::Completions::channel();
    ui.session_completion_sender
        .send(crate::presentation::SessionCommandCompletion {
            workspace: ui.workspace.record().path.clone(),
            command_id: 2,
            result,
            completion: crate::presentation::SessionBackendCompletion::Remove {
                session: SessionId::new(),
                before: Vec::new(),
                completions,
            },
        })
        .unwrap();
    drain_session_completions(&mut ui, &mut command_lane);
    assert_eq!(ui.active_session_command, None);
}

#[test]
fn session_snapshot_adapter_preserves_reconciliation_boundary_for_pointer_state() {
    use crate::presentation::workspace_runtime::WorkspaceRuntime;
    use crate::usecase::application::controller::{HomeMode, Route};

    let snapshot = snapshot("demo");
    let workspace_id = snapshot.workspace_id;
    let session = snapshot.session_ids[0];
    let records = snapshot.state.sessions.clone();
    let view =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, snapshot.session_ids);
    let mut command_lane = SessionCommandLane::new();
    let mut ui = io_runtime_on(&command_lane, view, Box::new(UnavailableSessionCommandPort));
    let mut runtime = WorkspaceRuntime::new(workspace_id, vec![session]);
    let _ = runtime.apply_event(AppEvent::Resize {
        width: 100,
        height: 30,
    });
    let _ = runtime.apply_event(AppEvent::Pointer {
        target: Some(
            crate::usecase::application::controller::SidebarPointerTarget::Row(
                crate::usecase::application::controller::Selection::Target(Target::Session(
                    session,
                )),
            ),
        ),
        at: std::time::Duration::from_millis(1_000),
    });

    let (completions, receiver) =
        crate::usecase::application::daemon_backend::Completions::channel();
    let result = Ok(SessionCommandResult {
        message: "same snapshot".to_owned(),
        sessions: Some(records),
        session_ids: Some(vec![session]),
        agent_resumes: None,
        session_lifecycles: None,
        session_roles: None,
        root_agent_phase: None,
        session_keep_alives: None,
        revision: None,
        notes_updated_at: None,
        created_session: None,
    });
    let completion = crate::presentation::SessionBackendCompletion::Remove {
        session: SessionId::new(),
        before: vec![session],
        completions,
    };
    crate::presentation::emit_session_command_result(&result, &completion);
    ui.active_session_command = Some(ActiveSessionCommand {
        id: 1,
        inherited: false,
    });
    ui.session_completion_sender
        .send(crate::presentation::SessionCommandCompletion {
            workspace: ui.workspace.record().path.clone(),
            command_id: 1,
            result,
            completion,
        })
        .unwrap();
    crate::presentation::drain_session_completions(&mut ui, &mut command_lane);
    let _ = runtime.apply_event(receiver.recv().unwrap());
    assert_eq!(runtime.state().sessions(), &[session]);
    let _ = runtime.apply_event(AppEvent::Pointer {
        target: Some(
            crate::usecase::application::controller::SidebarPointerTarget::Row(
                crate::usecase::application::controller::Selection::Target(Target::Session(
                    session,
                )),
            ),
        ),
        at: std::time::Duration::from_millis(1_100),
    });

    let _ = workspace_id;
    assert_eq!(runtime.state().active(), Some(session));
    assert!(matches!(
        runtime.state().route(),
        Route::Home(HomeMode::Switch)
    ));
}

#[test]
#[allow(clippy::too_many_lines)] // Lifecycle cleanup, durable state, and retry admission share one fixture.
fn session_membership_change_requests_one_observation_and_cleans_owned_intent() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let removed_session = SessionId::new();
    let root_open = AgentContinuationRef::new();
    let root_dismissed = AgentContinuationRef::new();
    let removed_selected = AgentContinuationRef::new();
    let removed_dismissed = AgentContinuationRef::new();
    let root_open_terminal = scoped_terminal_ref(workspace, Some(session));
    let root_dismissed_terminal = scoped_terminal_ref(workspace, Some(session));
    let removed_selected_terminal = scoped_terminal_ref(workspace, Some(removed_session));
    let removed_dismissed_terminal = scoped_terminal_ref(workspace, Some(removed_session));
    let mut initial = AgentTabIntent::empty(workspace);
    for (session_id, continuation, terminal, select) in [
        (Some(session), root_open, root_open_terminal.clone(), true),
        (
            Some(session),
            root_dismissed,
            root_dismissed_terminal.clone(),
            false,
        ),
        (
            Some(removed_session),
            removed_selected,
            removed_selected_terminal.clone(),
            true,
        ),
        (
            Some(removed_session),
            removed_dismissed,
            removed_dismissed_terminal.clone(),
            false,
        ),
    ] {
        initial.apply(AgentTabIntentMutation::Upsert {
            session_id,
            continuation,
            terminal,
            select,
        });
    }
    initial.apply(AgentTabIntentMutation::Dismiss {
        continuation: root_dismissed,
    });
    initial.apply(AgentTabIntentMutation::Dismiss {
        continuation: removed_dismissed,
    });
    initial.revision = 9;
    initial.validate(workspace).unwrap();
    let durable = Arc::new(Mutex::new(initial));
    let mutations = Arc::new(Mutex::new(Vec::new()));
    let view = WorkspaceView::with_runtime_ids(ws("demo"), state("demo"), vec![session]);
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort)).with_agent_tab_intent(
        workspace,
        BTreeSet::from([session, removed_session]),
        Box::new(MemoryIntentPort {
            state: Arc::clone(&durable),
            mutations: Arc::clone(&mutations),
        }),
    );
    let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
    let mut retry = crate::presentation::RestoreRetryState::new();
    assert!(retry.begin_if_due(std::time::Duration::ZERO));
    let initial_fence = runtime.restore_fence();
    let initial_pairs = [
        (root_open_terminal.clone(), root_open),
        (root_dismissed_terminal, root_dismissed),
        (removed_selected_terminal, removed_selected),
        (removed_dismissed_terminal, removed_dismissed),
    ];
    let initial_restore = crate::presentation::apply_restore_completion(
        crate::presentation::RestoreCompletion {
            port: Box::new(UnavailableAgentCommandPort),
            dispatched_interaction: initial_fence.0,
            dispatched_registry_revision: initial_fence.1,
            dispatched_allowed_sessions: BTreeSet::from([session, removed_session]),
            terminals: Ok(initial_pairs
                .iter()
                .map(|(terminal, _)| TerminalInventoryEntry {
                    terminal: terminal.clone(),
                    kind: TerminalKind::Agent,
                    live: true,
                })
                .collect()),
            agents: Ok(AgentInventory {
                workspace_id: workspace,
                runtimes: initial_pairs
                    .iter()
                    .map(|(terminal, continuation)| AgentRuntimeInventoryItem {
                        integration: None,
                        reported_phase: None,
                        operation_id: None,
                        agent_id: None,
                        launch_provenance: None,
                        runtime: AgentRuntimeRef::new(
                            AgentRuntimeId::new(),
                            terminal.clone(),
                            terminal.session_id,
                        )
                        .unwrap(),
                        continuation: *continuation,
                        state: AgentRuntimeInventoryState::Live,
                        resumed_from: None,
                    })
                    .collect(),
                resumable: Vec::new(),
            }),
            observation_coherent: true,
        },
        &mut ui,
        &mut runtime,
        workspace,
        &BTreeSet::from([session, removed_session]),
    );
    assert_eq!(
        initial_restore.outcome,
        crate::presentation::RestoreJobOutcome::Applied
    );
    assert!(!retry.complete(std::time::Duration::ZERO, initial_restore.outcome));
    assert_eq!(mutations.lock().unwrap().len(), 1);
    assert!(!ui.take_agent_observation_request());

    ui.set_allowed_agent_sessions(BTreeSet::from([session]));
    assert!(ui.take_agent_observation_request());
    ui.set_allowed_agent_sessions(BTreeSet::from([session]));
    assert!(!ui.take_agent_observation_request());
    let now = std::time::Duration::from_secs(1);
    retry.request_observation(now);
    assert!(retry.begin_if_due(now));
    assert!(!retry.begin_if_due(now));
    let fence = runtime.restore_fence();
    let applied = crate::presentation::apply_restore_completion(
        crate::presentation::RestoreCompletion {
            port: Box::new(UnavailableAgentCommandPort),
            dispatched_interaction: fence.0,
            dispatched_registry_revision: fence.1,
            dispatched_allowed_sessions: BTreeSet::from([session]),
            terminals: Ok(vec![TerminalInventoryEntry {
                terminal: root_open_terminal.clone(),
                kind: TerminalKind::Agent,
                live: true,
            }]),
            agents: Ok(AgentInventory {
                workspace_id: workspace,
                runtimes: vec![AgentRuntimeInventoryItem {
                    integration: None,
                    reported_phase: None,
                    operation_id: None,
                    agent_id: None,
                    launch_provenance: None,
                    runtime: AgentRuntimeRef::new(
                        AgentRuntimeId::new(),
                        root_open_terminal.clone(),
                        Some(session),
                    )
                    .unwrap(),
                    continuation: root_open,
                    state: AgentRuntimeInventoryState::Live,
                    resumed_from: None,
                }],
                resumable: Vec::new(),
            }),
            observation_coherent: true,
        },
        &mut ui,
        &mut runtime,
        workspace,
        &BTreeSet::from([session]),
    );

    assert_eq!(
        applied.outcome,
        crate::presentation::RestoreJobOutcome::Applied
    );
    assert!(!retry.complete(now, applied.outcome));
    let mutations = mutations.lock().unwrap();
    assert_eq!(mutations.len(), 2);
    assert!(matches!(
        mutations.as_slice(),
        [
            AgentTabIntentMutation::Observe {
                allowed_sessions: initial_allowed,
                ..
            },
            AgentTabIntentMutation::Observe {
                allowed_sessions: removed_allowed,
                ..
            }
        ] if *initial_allowed == BTreeSet::from([session, removed_session])
            && *removed_allowed == BTreeSet::from([session])
    ));
    drop(mutations);
    let durable = durable.lock().unwrap();
    durable.validate(workspace).unwrap();
    assert!(
        durable
            .targets
            .iter()
            .all(|target| target.session_id != Some(removed_session))
    );
    assert_eq!(durable.dismissed, BTreeSet::from([root_dismissed]));
    assert!(
        durable.targets[0]
            .tabs
            .iter()
            .any(|slot| slot.continuation == root_open)
    );
    assert!(!durable.dismissed.contains(&removed_dismissed));
    assert_eq!(runtime.focused_terminal(), Some(root_open_terminal));
    assert!(!retry.begin_if_due(now + std::time::Duration::from_secs(60)));
}

#[test]
fn concurrent_drawers_keep_root_surfaces_and_selected_session_agent_visible() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let managed = scoped_terminal_ref(workspace, Some(session));
    let root_agent = scoped_terminal_ref(workspace, None);
    let root_terminal = scoped_terminal_ref(workspace, None);
    let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
    let _ = runtime.handle_key(Key::Enter);
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![
            crate::presentation::PaneRestoreTarget {
                target: Target::Session(session),
                panes: vec![LivePane {
                    terminal: managed.clone(),
                    kind: PaneKind::Agent,
                }],
                selected: Some(managed.clone()),
                selected_interrupted: None,
                interrupted: Vec::new(),
            },
            crate::presentation::PaneRestoreTarget {
                target: Target::Root(workspace),
                panes: vec![
                    LivePane {
                        terminal: root_agent.clone(),
                        kind: PaneKind::Agent,
                    },
                    LivePane {
                        terminal: root_terminal.clone(),
                        kind: PaneKind::Terminal,
                    },
                ],
                selected: Some(root_agent.clone()),
                selected_interrupted: None,
                interrupted: Vec::new(),
            },
        ],
    ));

    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    assert!(runtime.state().director_drawer_open());
    assert!(runtime.state().root_terminal_drawer_open());
    assert_eq!(runtime.focused_terminal(), Some(root_terminal.clone()));
    let visible = crate::presentation::workspace_terminal_attachments(&runtime, 30, 160);
    assert_eq!(
        visible
            .iter()
            .map(|(terminal, _)| terminal)
            .collect::<Vec<_>>(),
        [&root_terminal, &managed, &root_agent]
    );
    assert_eq!(
        visible[1].1,
        terminal_geometry(30, 160),
        "drawers must not shrink the background workspace geometry"
    );
    assert_eq!(
        visible[0].1,
        Geometry { cols: 60, rows: 10 },
        "the root Shell PTY must fit the band left of Director"
    );
    let fully_occluded = crate::presentation::workspace_terminal_attachments(&runtime, 8, 160);
    assert!(
        fully_occluded
            .iter()
            .any(|(terminal, _)| terminal.fences(&managed)),
        "a full-height root overlay must retain its background Agent"
    );
    assert_eq!(
        crate::presentation::views::workspace::root_terminal_available_width(30, 160, true),
        64
    );
    assert_eq!(
        crate::presentation::views::workspace::root_terminal_available_width(30, 79, true),
        79
    );

    // Director is already open, so its toggle would close it; refocus it the
    // way a click on the drawer does.
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Director,
    ));
    assert_eq!(runtime.focused_terminal(), Some(root_agent.clone()));
    let visible = crate::presentation::workspace_terminal_attachments(&runtime, 30, 160)
        .into_iter()
        .map(|(terminal, _)| terminal)
        .collect::<Vec<_>>();
    assert_eq!(visible, [root_agent, managed, root_terminal]);
}

#[test]
fn workspace_switch_keeps_the_project_bar_and_cached_sessions_while_content_loads() {
    let alpha = snapshot("alpha");
    let beta = snapshot("beta");
    let deck = WorkspaceDeck::from_snapshots(&[alpha, beta.clone()]).unwrap();

    let pending = cached_workspace_switch_frame(
        &deck,
        &beta.workspace.path,
        24,
        80,
        0,
        "Opening workspace…",
        false,
    )
    .expect("an already-open project has a local transition projection")
    .join("\n");
    let frame = cached_workspace_switch_frame(
        &deck,
        &beta.workspace.path,
        24,
        80,
        2,
        "Opening workspace…",
        true,
    )
    .expect("an already-open project has a local transition projection")
    .join("\n");

    assert!(frame.contains("1 alpha"));
    assert!(frame.contains("2 beta"));
    assert!(frame.contains("beta-session"));
    assert!(!frame.contains("alpha-session"));
    assert!(frame.contains("Opening workspace…"));
    assert!(pending.contains("beta-session"));
    assert!(!pending.contains("Opening workspace…"));
}

#[test]
fn step_config_routes_workspace_session_setup_editor_input_and_cancel() {
    let mut settings = RecordingSettingsPort::default();
    let mut config =
        Config::load_workspace_with_available_models(&mut settings, AvailableAgentModels::all());
    for _ in 0..3 {
        let _ = step_config(&mut config, Key::Down, &mut settings);
    }
    let _ = step_config(&mut config, Key::Enter, &mut settings);
    assert!(config.is_editing_setup_commands());
    for key in [
        Key::Char('x'),
        Key::Paste("y".to_owned()),
        Key::Backspace,
        Key::Left,
        Key::Delete,
        Key::Paste("one\r\ntwo".to_owned()),
        Key::Up,
        Key::Down,
        Key::Home,
        Key::Right,
        Key::End,
        Key::LineStart,
        Key::LineEnd,
        Key::Enter,
        Key::Paste("three".to_owned()),
        Key::Tab,
        Key::Other,
        Key::Tab,
    ] {
        let _ = step_config(&mut config, key, &mut settings);
    }
    let _ = step_config(&mut config, Key::Escape, &mut settings);
    assert!(config.close_confirm().is_some());
    let _ = step_config(&mut config, Key::Char('d'), &mut settings);
    assert!(!config.is_editing_setup_commands());
    assert_eq!(settings.setup_saves, 0);

    let _ = step_config(&mut config, Key::Enter, &mut settings);
    let _ = step_config(
        &mut config,
        Key::Paste("cargo fetch\ncargo test".to_owned()),
        &mut settings,
    );
    let _ = step_config(
        &mut config,
        Key::Management {
            action: AppKey::SaveRoles,
            passthrough: vec![19],
        },
        &mut settings,
    );
    assert!(!config.is_editing_setup_commands());
    assert_eq!(settings.setup_commands, ["cargo fetch", "cargo test"]);
}

#[test]
fn workspace_config_dispatches_background_session_setup_save() {
    let base = vec!["home".to_owned(); 28];
    let mut settings = RecordingSettingsPort {
        background: true,
        ..RecordingSettingsPort::default()
    };
    let mut term = FakeTerminal::with_keys(&[
        Key::Down,
        Key::Down,
        Key::Down,
        Key::Enter,
        Key::Paste("cargo fetch\ncargo test".to_owned()),
        Key::Tab,
        Key::Enter,
        Key::Escape,
    ]);

    run_workspace_config(
        &mut term,
        &mut settings,
        AvailableAgentModels::all(),
        &[],
        &base,
    )
    .unwrap();

    assert_eq!(settings.setup_saves, 1);
    assert_eq!(settings.setup_commands, ["cargo fetch", "cargo test"]);
    assert!(
        term.frames
            .iter()
            .any(|frame| frame.join("\n").contains("Session setup"))
    );
}

#[test]
fn safe_session_error_collapses_daemon_output_to_one_safe_line() {
    // 空メッセージは汎用の一行へフォールバックする。
    assert_eq!(safe_session_error(""), "session command failed");
    assert_eq!(safe_session_error("   \n  "), "session command failed");
    // 複数行の出力は先頭行だけを trim して残す（後続の内部詳細を漏らさない）。
    let multi = "session name already exists\n  at daemon::lifecycle::create (secret path)";
    assert_eq!(safe_session_error(multi), "session name already exists");
    // 長い先頭行は切り詰めず全文を保つ（dialog が幅に合わせて折り返して全文表示する）。
    let notice = safe_session_error(&"x".repeat(200));
    assert_eq!(notice.chars().count(), 200);
    assert!(!notice.contains('…'));
}

/// Welcome→Open で開いた workspace が、hard-code の `UnavailableSessionCommandPort`
/// ではなく注入 factory から port を取り出すこと（＝本 fix）を固定する。factory が
/// production では daemon port を返すため、これで全経路が実 port を通ることを担保する。
#[test]
fn open_workspace_pulls_the_session_command_port_from_the_factory() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let created = Arc::new(Mutex::new(0usize));
    let mut factory = SnapshotSessionPortFactory {
        calls,
        created: created.clone(),
    };
    let keys = [Key::Char('o'), Key::Enter, Key::CtrlQ, Key::Char('y')];
    let mut term = FakeTerminal::with_keys(&keys);
    let mut loader = FakeLoader::default();
    let mut settings = DefaultSettingsPort;

    assert_eq!(
        run_with_settings(
            &mut term,
            vec![ws("alpha")],
            Vec::new(),
            now(),
            Start::Welcome,
            &mut loader,
            &mut settings,
            &mut factory,
        )
        .unwrap(),
        Exit::Quit
    );

    assert_eq!(loader.opened, vec![PathBuf::from("/tmp/alpha")]);
    assert_eq!(*created.lock().unwrap(), 1);
}

/// Welcome の Recent 経由で開いた workspace も同じ factory から port を取り出す。
#[test]
fn recent_workspace_pulls_the_session_command_port_from_the_factory() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let created = Arc::new(Mutex::new(0usize));
    let mut factory = SnapshotSessionPortFactory {
        calls,
        created: created.clone(),
    };
    let keys = [Key::Char('r'), Key::CtrlQ, Key::Char('y')];
    let mut term = FakeTerminal::with_keys(&keys);
    let mut loader = FakeLoader::default();
    let mut settings = DefaultSettingsPort;

    assert_eq!(
        run_with_settings(
            &mut term,
            Vec::new(),
            vec![recent("home")],
            now(),
            Start::Welcome,
            &mut loader,
            &mut settings,
            &mut factory,
        )
        .unwrap(),
        Exit::Quit
    );

    assert_eq!(loader.opened, vec![PathBuf::from("/tmp/home")]);
    assert_eq!(*created.lock().unwrap(), 1);
}

#[test]
fn session_command_result_message_carries_no_projection() {
    let result = SessionCommandResult::message("daemon accepted");
    assert_eq!(result.message, "daemon accepted");
    assert!(result.sessions.is_none());
    assert!(result.session_ids.is_none());
}

#[test]
fn switch_session_reorder_invalidates_row_cache_and_redraws_immediately() {
    reset_projection_build_counts();
    let mut term = CacheInvalidationTerminal::scripted([
        Key::Char('N'),
        Key::Other,
        Key::CtrlQ,
        Key::Char('y'),
    ]);
    let mut factory = FixedBackendFactory {
        sessions: Some(Box::new(UnavailableSessionCommandPort)),
        agent: Some(Box::new(UnavailableAgentCommandPort)),
        launch: None,
        restore: None,
        metrics: Some(Box::new(NoMetrics)),
        browser: Some(Box::new(UnavailableBrowserOpener)),
        session_refresh: None,
        decisions: None,
        session_worktrees: None,
    };
    let snapshot = snapshot_with_sessions("reorder", &["first-row", "second-row"]);
    assert_eq!(
        run_workspace_controller_with_backend(&mut term, snapshot, &mut factory).unwrap(),
        Exit::Quit
    );
    assert_eq!(projection_build_counts(), (2, 1));
    assert!(term.builds_at_draw.contains(&(2, 1)));
    let frame = strip_ansi(&term.frames[1].join("\n"));
    assert!(frame.find("second-row").unwrap() < frame.find("first-row").unwrap());
}

#[test]
#[allow(clippy::too_many_lines)] // One end-to-end host/worker scenario also verifies the lane is reaped before the test ends.
fn switch_rename_runs_on_session_lane_and_refreshes_display_without_changing_identity() {
    use crate::presentation::{
        SessionBackendCompletion, emit_session_command_result, sync_runtime_sessions,
    };
    use crate::usecase::application::daemon_backend::{RenameSessionRequest, SessionLifecyclePort};
    use std::collections::HashMap;
    use usagi_core::domain::id::RequestId;

    struct RenamePort {
        id: SessionId,
        record: SessionRecord,
    }
    impl SessionCommandPort for RenamePort {
        fn rename(
            &self,
            _workspace: &Workspace,
            session: SessionId,
            name: &str,
        ) -> Result<SessionCommandResult, String> {
            assert_eq!(session, self.id);
            let mut record = self.record.clone();
            record.display_name = Some(name.to_owned());
            Ok(SessionCommandResult {
                sessions: Some(vec![record]),
                session_ids: Some(vec![self.id]),
                ..SessionCommandResult::message("saved")
            })
        }
    }
    let initial = snapshot("demo");
    let workspace = initial.workspace_id;
    let session = initial.session_ids[0];
    assert!(
        SessionCommandPort::rename(
            &UnavailableSessionCommandPort,
            &initial.workspace,
            session,
            "new"
        )
        .is_err()
    );
    let record = initial.state.sessions[0].clone();
    let canonical = record.name.clone();
    let mut lane = SessionCommandLane::new();
    let view =
        WorkspaceView::with_runtime_ids(initial.workspace, initial.state, initial.session_ids);
    let mut ui = io_runtime_on(
        &lane,
        view,
        Box::new(RenamePort {
            id: session,
            record,
        }),
    );
    let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
    let _ = sync_runtime_sessions(&mut runtime, &ui, &[]);
    let _ = runtime.handle_key(Key::Char('r'));
    assert_eq!(
        runtime.state().rename_session_form().unwrap().name,
        canonical
    );
    let frame = home_frame_material(
        24,
        80,
        &runtime,
        "demo",
        &[],
        None,
        DaemonHealthTracker::default(),
        &BTreeMap::new(),
        None,
        None,
        Utc::now(),
    );
    assert!(
        render_home_material(&frame)
            .join("\n")
            .contains("Rename session")
    );
    let (mut host, actions) = ControllerHost::channel();
    let (completions, receiver) = Completions::channel();
    let request_id = RequestId::new();
    host.rename(
        RenameSessionRequest {
            session,
            request_id,
            name: "New display".into(),
        },
        completions,
    );
    drain_host_actions(
        &actions,
        &mut ui,
        &mut lane,
        &mut runtime,
        &mut HashMap::new(),
    );
    assert_eq!(
        receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        AppEvent::Backend(BackendEvent::SessionRenamed {
            session,
            request_id,
            result: Ok(())
        })
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while ui.active_session_command.is_some() {
        drain_session_completions(&mut ui, &mut lane);
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let _ = sync_runtime_sessions(&mut runtime, &ui, &[]);
    assert_eq!(runtime.state().session_labels()[&session], "New display");
    assert_eq!(ui.workspace.sessions()[0].name, canonical);
    assert_eq!(ui.workspace.session_ids(), &[session]);

    let (mut unavailable, actions) = ControllerHost::channel();
    drop(actions);
    let (completions, receiver) = Completions::channel();
    unavailable.rename(
        RenameSessionRequest {
            session,
            request_id,
            name: "new".into(),
        },
        completions,
    );
    assert!(matches!(
        receiver.recv().unwrap(),
        AppEvent::Backend(BackendEvent::SessionRenamed { result: Err(_), .. })
    ));

    let (completions, receiver) = Completions::channel();
    emit_session_command_result(
        &Err("save failed\nprivate details".into()),
        &SessionBackendCompletion::Rename {
            session,
            request_id,
            completions,
        },
    );
    assert_eq!(
        receiver.recv().unwrap(),
        AppEvent::Backend(BackendEvent::SessionRenamed {
            session,
            request_id,
            result: Err("save failed".into())
        })
    );
}

#[test]
fn older_annotation_snapshot_keeps_renamed_label_but_adopts_new_lifecycle_membership() {
    let initial = snapshot("demo");
    let id = initial.session_ids[0];
    let mut record = initial.state.sessions[0].clone();
    let view =
        WorkspaceView::with_runtime_ids(initial.workspace, initial.state, initial.session_ids);
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let before = Utc::now();
    let after = before + chrono::Duration::seconds(1);
    record.display_name = Some("Saved name".into());
    let saved = SessionCommandResult {
        sessions: Some(vec![record.clone()]),
        session_ids: Some(vec![id]),
        revision: Some(1),
        notes_updated_at: Some(after),
        ..SessionCommandResult::message("saved")
    };
    adopt_session_snapshot(&mut ui, saved);
    record.display_name = None;
    let new_id = SessionId::new();
    let stale = SessionCommandResult {
        sessions: Some(vec![record.clone(), record.clone()]),
        session_ids: Some(vec![id, new_id]),
        revision: Some(2),
        notes_updated_at: Some(before),
        ..SessionCommandResult::message("stale annotations, newer lifecycle")
    };
    adopt_session_snapshot(&mut ui, stale);
    assert_eq!(
        ui.workspace.sessions()[0].display_name.as_deref(),
        Some("Saved name")
    );
    assert_eq!(ui.workspace.sessions()[1].display_name, None);
    assert_eq!(ui.workspace.session_ids(), &[id, new_id]);
    assert_eq!(ui.notes_updated_at, Some(before));
    assert_eq!(ui.session_labels_updated_at, Some(after));
    adopt_session_snapshot(
        &mut ui,
        SessionCommandResult {
            revision: Some(2),
            notes_updated_at: Some(before),
            ..SessionCommandResult::message("partial observation")
        },
    );
    assert_eq!(ui.workspace.session_ids(), &[id, new_id]);
    assert_eq!(
        ui.workspace.sessions()[0].display_name.as_deref(),
        Some("Saved name")
    );
    assert_eq!(ui.session_labels_updated_at, Some(after));
    record.display_name = Some("External edit".into());
    adopt_session_snapshot(
        &mut ui,
        SessionCommandResult {
            sessions: Some(vec![record]),
            session_ids: Some(vec![id]),
            revision: Some(2),
            notes_updated_at: Some(after + chrono::Duration::seconds(1)),
            ..SessionCommandResult::message("external rename")
        },
    );
    assert_eq!(
        ui.workspace.sessions()[0].display_name.as_deref(),
        Some("External edit")
    );
}

#[test]
fn auto_named_github_source_create_resolves_unique_new_session_and_short_label() {
    use usagi_core::domain::github_source::{GitHubSourceKind, GitHubSourceRef};

    let snap = snapshot_with_sessions("demo", &["alpha", "pr-42-fix-bug", "other"]);
    let existing = snap.session_ids[0];
    let created_id = snap.session_ids[1];
    let other_id = snap.session_ids[2];
    let result = SessionCommandResult {
        sessions: Some(vec![
            snap.state.sessions[0].clone(),
            snap.state.sessions[1].clone(),
        ]),
        session_ids: Some(vec![existing, created_id]),
        ..SessionCommandResult::message("created")
    };
    let (completions, rx) = crate::usecase::application::daemon_backend::Completions::channel();
    let token = PendingToken::from_raw(7);
    super::super::session_commands::emit_session_command_result(
        &Ok(result),
        &crate::presentation::SessionBackendCompletion::Create {
            token,
            name: String::new(),
            before: vec![existing],
            completions,
        },
    );
    let event = rx.try_recv().expect("create completion event");
    assert!(matches!(
        event,
        AppEvent::OperationResult(crate::usecase::application::controller::OperationResult {
            token: t,
            succeeded: true,
            created: Some(id),
            ..
        }) if t == token && id == created_id
    ));

    // When multiple new sessions appear simultaneously without created_session, fail closed.
    let ambiguous_result = SessionCommandResult {
        sessions: Some(snap.state.sessions.clone()),
        session_ids: Some(vec![existing, created_id, other_id]),
        ..SessionCommandResult::message("created")
    };
    let (completions2, rx2) = crate::usecase::application::daemon_backend::Completions::channel();
    super::super::session_commands::emit_session_command_result(
        &Ok(ambiguous_result.clone()),
        &crate::presentation::SessionBackendCompletion::Create {
            token,
            name: String::new(),
            before: vec![existing],
            completions: completions2,
        },
    );
    let event = rx2.try_recv().expect("ambiguous completion event");
    assert!(matches!(
        event,
        AppEvent::OperationResult(crate::usecase::application::controller::OperationResult {
            succeeded: false,
            created: None,
            ..
        })
    ));

    // When daemon reports created_session, concurrent new sessions are disambiguated deterministically.
    let disambiguated = SessionCommandResult {
        created_session: Some("pr-42-fix-bug".to_owned()),
        ..ambiguous_result
    };
    let (completions3, rx3) = crate::usecase::application::daemon_backend::Completions::channel();
    super::super::session_commands::emit_session_command_result(
        &Ok(disambiguated),
        &crate::presentation::SessionBackendCompletion::Create {
            token,
            name: String::new(),
            before: vec![existing],
            completions: completions3,
        },
    );
    let event = rx3.try_recv().expect("disambiguated completion event");
    assert!(matches!(
        event,
        AppEvent::OperationResult(crate::usecase::application::controller::OperationResult {
            succeeded: true,
            created: Some(id),
            ..
        }) if id == created_id
    ));

    let source = GitHubSourceRef {
        kind: GitHubSourceKind::PullRequest,
        number: 42,
        repository: None,
    };
    assert_eq!(
        super::super::session_commands::pending_create_label("explicit", Some(&source)),
        "explicit"
    );
    assert_eq!(
        super::super::session_commands::pending_create_label("", Some(&source)),
        "pr#42"
    );
    assert_eq!(
        super::super::session_commands::pending_create_label("", None),
        ""
    );
}

#[test]
fn carried_outcome_resolves_auto_named_github_create_and_errors() {
    let snap = snapshot_with_sessions("demo", &["alpha", "pr-42-fix-bug"]);
    let existing = snap.session_ids[0];
    let created_id = snap.session_ids[1];
    let token = PendingToken::from_raw(7);

    // Carried create outcomes resolve the daemon-assigned name when the user
    // left the name blank for a GitHub-seeded create, and preserve errors cleanly.
    let (completions4, _rx4) = crate::usecase::application::daemon_backend::Completions::channel();
    let carried_auto = super::super::session_commands::carried_outcome(
        &super::super::session_commands::SessionCommandCompletion {
            workspace: PathBuf::from("/repo"),
            command_id: 1,
            result: Ok(SessionCommandResult {
                sessions: Some(snap.state.sessions.clone()),
                session_ids: Some(vec![existing, created_id]),
                created_session: Some("pr-42-fix-bug".to_owned()),
                ..SessionCommandResult::message("created")
            }),
            completion: crate::presentation::SessionBackendCompletion::Create {
                token,
                name: String::new(),
                before: vec![existing],
                completions: completions4,
            },
        },
    );
    assert_eq!(
        carried_auto,
        Some(super::super::session_commands::CarriedOutcome::Create {
            name: "pr-42-fix-bug".to_owned(),
            error: None,
        })
    );

    let (completions5, _rx5) = crate::usecase::application::daemon_backend::Completions::channel();
    let carried_auto_err = super::super::session_commands::carried_outcome(
        &super::super::session_commands::SessionCommandCompletion {
            workspace: PathBuf::from("/repo"),
            command_id: 2,
            result: Err("gh lookup failed".to_owned()),
            completion: crate::presentation::SessionBackendCompletion::Create {
                token,
                name: String::new(),
                before: vec![existing],
                completions: completions5,
            },
        },
    );
    assert_eq!(
        carried_auto_err,
        Some(super::super::session_commands::CarriedOutcome::Create {
            name: String::new(),
            error: Some("gh lookup failed".to_owned()),
        })
    );
}

#[test]
fn sleep_all_keep_alive_and_cache_host_actions_and_completions() {
    use crate::usecase::application::daemon_backend::{
        Completions, KeepAliveSessionRequest, SessionCacheRequest, SessionLifecyclePort as _,
    };

    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let (mut host, actions) = crate::presentation::ControllerHost::channel();
    let (c1, rx1) = Completions::channel();
    host.sleep_all(workspace, c1);
    let (c2, rx2) = Completions::channel();
    host.set_keep_alive(
        KeepAliveSessionRequest {
            workspace,
            session,
            keep_alive: true,
        },
        c2,
    );
    let (c3, rx3) = Completions::channel();
    host.session_cache(
        SessionCacheRequest {
            workspace,
            apply: false,
            status: true,
        },
        c3,
    );
    let mut observed = Vec::new();
    while let Ok(action) = actions.try_recv() {
        observed.push(action);
    }
    assert_eq!(observed.len(), 3);

    let result = SessionCommandResult {
        session_ids: Some(vec![session]),
        session_keep_alives: Some(std::collections::BTreeSet::from([session])),
        ..SessionCommandResult::message("Keep-alive enabled for alpha")
    };
    let (comp_a, rx_a) = Completions::channel();
    super::super::session_commands::emit_session_command_result(
        &Ok(result.clone()),
        &crate::presentation::SessionBackendCompletion::KeepAlive {
            before: vec![session],
            completions: comp_a,
        },
    );
    assert!(matches!(
        rx_a.try_recv().unwrap(),
        AppEvent::Backend(BackendEvent::Sessions(ids)) if ids == vec![session]
    ));
    assert!(matches!(
        rx_a.try_recv().unwrap(),
        AppEvent::Backend(BackendEvent::Notice(notice)) if notice.message == "Keep-alive enabled for alpha"
    ));

    let (comp_b, rx_b) = Completions::channel();
    super::super::session_commands::emit_session_command_result(
        &Ok(SessionCommandResult::message("Session cache: idle")),
        &crate::presentation::SessionBackendCompletion::Cache {
            completions: comp_b,
        },
    );
    assert!(matches!(
        rx_b.try_recv().unwrap(),
        AppEvent::Backend(BackendEvent::Notice(notice)) if notice.message == "Session cache: idle"
    ));

    let (comp_err, rx_err) = Completions::channel();
    super::super::session_commands::emit_session_command_result(
        &Err("daemon unavailable".to_owned()),
        &crate::presentation::SessionBackendCompletion::SleepAll {
            before: vec![session],
            completions: comp_err,
        },
    );
    assert!(matches!(
        rx_err.try_recv().unwrap(),
        AppEvent::Backend(BackendEvent::Notice(_))
    ));
    drop((rx1, rx2, rx3));
}

#[test]
fn disconnected_controller_host_emits_unavailable_notices() {
    use crate::usecase::application::daemon_backend::{
        Completions, KeepAliveSessionRequest, SessionCacheRequest, SessionLifecyclePort as _,
    };

    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let (mut disconnected_host, dead_rx) = crate::presentation::ControllerHost::channel();
    drop(dead_rx);
    for make in [
        Box::new(move |h: &mut crate::presentation::ControllerHost, c| h.sleep_all(workspace, c))
            as Box<dyn FnOnce(&mut crate::presentation::ControllerHost, Completions)>,
        Box::new(move |h: &mut crate::presentation::ControllerHost, c| {
            h.set_keep_alive(
                KeepAliveSessionRequest {
                    workspace,
                    session,
                    keep_alive: true,
                },
                c,
            );
        }),
        Box::new(move |h: &mut crate::presentation::ControllerHost, c| {
            h.session_cache(
                SessionCacheRequest {
                    workspace,
                    apply: false,
                    status: true,
                },
                c,
            );
        }),
    ] {
        let (comp, rx) = Completions::channel();
        make(&mut disconnected_host, comp);
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppEvent::Backend(BackendEvent::Notice(notice))
                if notice.message == "session command host is unavailable"
        ));
    }
}

struct QueueSessionPort(Mutex<std::collections::VecDeque<Result<SessionCommandResult, String>>>);

impl SessionCommandPort for QueueSessionPort {
    fn execute(
        &self,
        _: &Workspace,
        _: Option<&SessionRecord>,
        _: SessionCommand,
    ) -> Result<SessionCommandResult, String> {
        self.0.lock().unwrap().pop_front().expect("queued response")
    }
}

#[test]
fn drain_host_actions_routes_keep_alive_sleep_all_and_cache_and_syncs_runtime() {
    use crate::usecase::application::daemon_backend::{
        Completions, KeepAliveSessionRequest, SessionCacheRequest, SessionLifecyclePort as _,
    };

    let snap = snapshot("demo");
    let (ws, existing) = (snap.workspace_id, snap.session_ids[0]);
    let (mut host, actions) = crate::presentation::ControllerHost::channel();
    let mut lane = SessionCommandLane::new();
    let port = QueueSessionPort(Mutex::new(std::collections::VecDeque::from([
        Ok(SessionCommandResult {
            sessions: Some(snap.state.sessions.clone()),
            session_ids: Some(vec![existing]),
            session_keep_alives: Some(std::collections::BTreeSet::from([existing])),
            ..SessionCommandResult::message("Keep-alive enabled for alpha")
        }),
        Ok(SessionCommandResult {
            sessions: Some(snap.state.sessions.clone()),
            session_ids: Some(vec![existing]),
            ..SessionCommandResult::message("Slept 0 idle Agents")
        }),
        Ok(SessionCommandResult::message("Session cache: idle")),
    ])));
    let view = WorkspaceView::with_runtime_ids(snap.workspace, snap.state, snap.session_ids);
    let mut ui = io_runtime_on(&lane, view, Box::new(port));
    let mut runtime = WorkspaceRuntime::new(ws, vec![existing]);
    let mut pending_targets = std::collections::HashMap::new();
    let timeout = std::time::Duration::from_secs(1);

    // Unknown session KeepAlive emits immediate unavailability notice without queuing a command.
    let (missing_comp, missing_rx) = Completions::channel();
    host.set_keep_alive(
        KeepAliveSessionRequest {
            workspace: ws,
            session: SessionId::new(),
            keep_alive: true,
        },
        missing_comp,
    );
    drain_host_actions(
        &actions,
        &mut ui,
        &mut lane,
        &mut runtime,
        &mut pending_targets,
    );
    assert!(matches!(
        missing_rx.try_recv().unwrap(),
        AppEvent::Backend(BackendEvent::Notice(n)) if n.message == "selected session is no longer available"
    ));

    let mut pump =
        |ui: &mut WorkspaceIoRuntime, lane: &mut SessionCommandLane, rt: &mut WorkspaceRuntime| {
            drain_host_actions(&actions, ui, lane, rt, &mut pending_targets);
            for _ in 0..500 {
                drain_session_completions(ui, lane);
                if ui.active_session_command.is_none() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            panic!("session command did not complete");
        };

    // Known session KeepAlive -> updates ui.workspace.session_keep_alives and syncs runtime state.
    let (ka_comp, ka_rx) = Completions::channel();
    host.set_keep_alive(
        KeepAliveSessionRequest {
            workspace: ws,
            session: existing,
            keep_alive: true,
        },
        ka_comp,
    );
    pump(&mut ui, &mut lane, &mut runtime);
    let _ = super::super::session_commands::sync_runtime_sessions(&mut runtime, &ui, &[]);
    assert!(runtime.state().keep_alive_sessions().contains(&existing));
    assert!(
        matches!(ka_rx.recv_timeout(timeout).unwrap(), AppEvent::Backend(BackendEvent::Sessions(ids)) if ids == vec![existing])
    );
    assert!(
        matches!(ka_rx.recv_timeout(timeout).unwrap(), AppEvent::Backend(BackendEvent::Notice(n)) if n.message == "Keep-alive enabled for alpha")
    );

    // SleepAll through drain_host_actions.
    let (sleep_comp, sleep_rx) = Completions::channel();
    host.sleep_all(ws, sleep_comp);
    pump(&mut ui, &mut lane, &mut runtime);
    assert!(matches!(
        sleep_rx.recv_timeout(timeout).unwrap(),
        AppEvent::Backend(BackendEvent::Sessions(_))
    ));
    assert!(
        matches!(sleep_rx.recv_timeout(timeout).unwrap(), AppEvent::Backend(BackendEvent::Notice(n)) if n.message == "Slept 0 idle Agents")
    );

    // Session cache through drain_host_actions.
    let (cache_comp, cache_rx) = Completions::channel();
    host.session_cache(
        SessionCacheRequest {
            workspace: ws,
            apply: false,
            status: true,
        },
        cache_comp,
    );
    pump(&mut ui, &mut lane, &mut runtime);
    assert!(
        matches!(cache_rx.recv_timeout(timeout).unwrap(), AppEvent::Backend(BackendEvent::Notice(n)) if n.message == "Session cache: idle")
    );
}

#[test]
fn adopt_session_snapshot_updates_root_agent_phase_and_preserves_when_omitted() {
    use crate::presentation::session_commands::adopt_session_snapshot;
    use usagi_core::domain::session_lifecycle::AgentPhase;

    let id = SessionId::new();
    let workspace_view = WorkspaceView::with_runtime_ids(ws("demo"), state("demo"), vec![id]);
    let mut ui = io_runtime(workspace_view, Box::new(UnavailableSessionCommandPort));
    assert_eq!(ui.workspace.root_agent_phase(), None);

    adopt_session_snapshot(
        &mut ui,
        SessionCommandResult {
            message: String::new(),
            sessions: Some(state("demo").sessions),
            session_ids: Some(vec![id]),
            agent_resumes: None,
            session_lifecycles: None,
            session_roles: None,
            root_agent_phase: Some(AgentPhase::Waiting),
            revision: Some(1),
            notes_updated_at: None,
            created_session: None,
            session_keep_alives: None,
        },
    );
    assert_eq!(ui.workspace.root_agent_phase(), Some(AgentPhase::Waiting));

    // A follow-up command result that omits root_agent_phase must not clobber the observed phase.
    adopt_session_snapshot(
        &mut ui,
        SessionCommandResult {
            message: String::new(),
            sessions: Some(state("demo").sessions),
            session_ids: Some(vec![id]),
            agent_resumes: None,
            session_lifecycles: None,
            session_roles: None,
            root_agent_phase: None,
            revision: Some(2),
            notes_updated_at: None,
            created_session: None,
            session_keep_alives: None,
        },
    );
    assert_eq!(ui.workspace.root_agent_phase(), Some(AgentPhase::Waiting));

    // A newer snapshot carrying Running replaces Waiting.
    adopt_session_snapshot(
        &mut ui,
        SessionCommandResult {
            message: String::new(),
            sessions: Some(state("demo").sessions),
            session_ids: Some(vec![id]),
            agent_resumes: None,
            session_lifecycles: None,
            session_roles: None,
            root_agent_phase: Some(AgentPhase::Running),
            revision: Some(3),
            notes_updated_at: None,
            created_session: None,
            session_keep_alives: None,
        },
    );
    assert_eq!(ui.workspace.root_agent_phase(), Some(AgentPhase::Running));
}

#[test]
fn director_organization_enter_opens_usable_child_and_blocks_failed_child() {
    use crate::presentation::director::{
        director_drawer_projection, open_director_organization_session,
    };
    use crate::usecase::application::controller::Selection;
    use usagi_core::domain::session_lifecycle::{
        FailureStage, SessionLifecycle, SessionLifecycleProjection,
    };

    let workspace = WorkspaceId::new();
    let usable = SessionId::new();
    let failed = SessionId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, vec![usable, failed]);
    let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleDirectorDrawer));
    let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::SessionLifecycles(
        BTreeMap::from([(
            failed,
            SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Failed,
                failure_stage: Some(FailureStage::Create),
                failure_summary: Some("failed".into()),
            },
        )]),
    )));

    let projection = crate::presentation::views::director_drawer::DirectorDrawerProjection {
        route: crate::usecase::application::controller::DirectorRoute::Organization,
        organization: vec![
            crate::presentation::views::director_drawer::DirectorOrganizationRow {
                depth: 0,
                label: "Director".into(),
                status: "active".into(),
                session_id: None,
            },
            crate::presentation::views::director_drawer::DirectorOrganizationRow {
                depth: 1,
                label: "◇ Reviewer · alpha".into(),
                status: "running".into(),
                session_id: Some(usable),
            },
            crate::presentation::views::director_drawer::DirectorOrganizationRow {
                depth: 1,
                label: "● Worker · broken".into(),
                status: "failed".into(),
                session_id: Some(failed),
            },
        ],
        organization_cursor: 2,
        ..Default::default()
    };

    // Empty organization list and root Director row (session_id: None) return None on Enter.
    let empty_projection = crate::presentation::views::director_drawer::DirectorDrawerProjection {
        route: crate::usecase::application::controller::DirectorRoute::Organization,
        ..Default::default()
    };
    assert_eq!(
        open_director_organization_session(&mut runtime, &Key::Enter, 24, 100, &empty_projection),
        None
    );
    let mut root_projection = projection.clone();
    root_projection.organization_cursor = 0;
    assert_eq!(
        open_director_organization_session(&mut runtime, &Key::Enter, 24, 100, &root_projection),
        None
    );

    // Unusable failed session returns Some(empty) and keeps the drawer open.
    let blocked =
        open_director_organization_session(&mut runtime, &Key::Enter, 24, 100, &projection);
    assert_eq!(blocked, Some(Vec::new()));
    assert!(runtime.state().director_drawer_open());

    // Usable session opens Closeup and closes the Director drawer.
    let mut usable_projection = projection;
    usable_projection.organization_cursor = 1;
    let opened =
        open_director_organization_session(&mut runtime, &Key::Enter, 24, 100, &usable_projection);
    assert!(opened.is_some());
    assert!(!runtime.state().director_drawer_open());
    assert_eq!(
        runtime.state().selected(),
        Selection::Target(Target::Session(usable))
    );

    let ui = io_runtime(
        WorkspaceView::with_runtime_ids(ws("demo"), state("demo"), vec![usable]),
        Box::new(UnavailableSessionCommandPort),
    );
    let _ = director_drawer_projection(&ui, &runtime, None);
}
