//! director の presentation 振る舞いを固定するテスト。

#![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract

use super::*;
use crate::presentation::{
    DirectorConversation, DirectorDrawerProjection, DirectorOrganizationRow,
    complete_director_launch, widgets,
};

fn launch_fixture(
    failure: Option<AgentTabIntentError>,
) -> (WorkspaceIoRuntime, WorkspaceRuntime, TerminalRef) {
    let workspace = WorkspaceId::new();
    let old = scoped_terminal_ref(workspace, None);
    let mut intent = AgentTabIntent::empty(workspace);
    intent.apply(AgentTabIntentMutation::Upsert {
        session_id: None,
        continuation: AgentContinuationRef::new(),
        terminal: old.clone(),
        select: true,
    });
    let durable = Arc::new(Mutex::new(intent));
    let port: Box<dyn AgentTabIntentPort> = if let Some(error) = failure {
        Box::new(FailingIntentPort {
            state: durable,
            error,
            attempts: Arc::new(AtomicUsize::new(0)),
        })
    } else {
        Box::new(MemoryIntentPort {
            state: durable,
            mutations: Arc::new(Mutex::new(Vec::new())),
        })
    };
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let ui = io_runtime(view, Box::new(UnavailableSessionCommandPort))
        .with_agent_context(workspace, Vec::new(), Box::new(UnavailableAgentCommandPort))
        .with_agent_tab_intent(workspace, BTreeSet::new(), port);
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![crate::presentation::PaneRestoreTarget {
            target: Target::Root(workspace),
            panes: vec![LivePane {
                terminal: old.clone(),
                kind: PaneKind::Agent
            }],
            selected: Some(old.clone()),
            selected_interrupted: None,
            interrupted: Vec::new(),
        }]
    ));
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude]),
        DefaultModel::Claude,
    );
    (ui, runtime, old)
}

fn start_conversation(runtime: &mut WorkspaceRuntime) -> OperationId {
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    let effects = runtime.handle_key(Key::Enter);
    let [effect @ Effect::LaunchAgent { operation_id, .. }] = effects.as_slice() else {
        panic!("launch expected")
    };
    runtime.on_effect(effect);
    *operation_id
}

fn finish_conversation(
    ui: &mut WorkspaceIoRuntime,
    runtime: &mut WorkspaceRuntime,
    operation: OperationId,
    result: Result<AgentPaneAdmission, String>,
) {
    let target = Target::Root(runtime.state().workspace());
    let mut pending = std::collections::HashMap::from([(operation, target)]);
    crate::presentation::apply_agent_launch_completion(
        ui,
        runtime,
        &mut pending,
        operation,
        result,
    );
    assert!(pending.is_empty());
}

fn new_conversation(old: &TerminalRef) -> AgentPaneAdmission {
    AgentPaneAdmission {
        terminal: TerminalRef {
            terminal_id: TerminalId::new(),
            ..old.clone()
        },
        continuation: Some(AgentContinuationRef::new()),
    }
}

#[test]
fn failed_intent_commit_preserves_director_route_and_conversation() {
    for error in [
        AgentTabIntentError::Unavailable,
        AgentTabIntentError::ConcurrentChange,
        AgentTabIntentError::ReadOnlySchema,
        AgentTabIntentError::InvalidMutation,
    ] {
        for route in [DirectorRoute::Organization, DirectorRoute::Console] {
            let (mut ui, mut runtime, old) = launch_fixture(Some(error));
            let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
            if route == DirectorRoute::Console {
                let _ = runtime.handle_key(Key::Enter);
            }
            let before = ui.agent_tab_intent.as_ref().unwrap().state.clone();
            let operation = start_conversation(&mut runtime);
            finish_conversation(&mut ui, &mut runtime, operation, Ok(new_conversation(&old)));
            assert_eq!(runtime.director_terminal(), Some(old));
            assert_eq!(runtime.state().director_launching(), None);
            assert!(runtime.active_pane().error().is_some());
            assert_eq!(runtime.state().director_route(), route);
            assert_eq!(ui.agent_tab_intent.as_ref().unwrap().state, before);
            assert_eq!(runtime.active_pane().tabs().len(), 1);
        }
    }
}

#[test]
fn starting_keys_do_not_prevent_selecting_the_successfully_created_conversation() {
    for key in [
        None,
        Some(Key::Enter),
        Some(Key::Escape),
        Some(Key::Down),
        Some(Key::Up),
        Some(Key::Live(LiveTerminalAction::NextTab)),
        Some(Key::Live(LiveTerminalAction::PreviousTab)),
        Some(Key::Live(LiveTerminalAction::DirectorBack)),
        Some(Key::Live(LiveTerminalAction::DirectorNew)),
    ] {
        let (mut ui, mut runtime, old) = launch_fixture(None);
        let operation = start_conversation(&mut runtime);
        if let Some(key) = key {
            assert_eq!(
                crate::presentation::handle_director_picker_input(&mut runtime, &key),
                Some(Vec::new())
            );
        }
        let admission = new_conversation(&old);
        let new = admission.terminal.clone();
        let continuation = admission.continuation;
        finish_conversation(&mut ui, &mut runtime, operation, Ok(admission));
        assert_eq!(
            ui.agent_tab_intent.as_ref().unwrap().state.targets[0].selected,
            continuation
        );
        assert_eq!(runtime.state().director_route(), DirectorRoute::Console);
        assert_eq!(runtime.director_terminal(), Some(new.clone()));
        assert_eq!(runtime.focused_terminal(), Some(new));
        assert!(runtime.wants_live_input());
        assert_eq!(runtime.active_pane().tabs().len(), 2);
        // Duplicate completion must not add another tab or select a new identity.
        let before = ui.agent_tab_intent.as_ref().unwrap().state.clone();
        crate::presentation::apply_agent_launch_completion(
            &mut ui,
            &mut runtime,
            &mut std::collections::HashMap::new(),
            operation,
            Ok(new_conversation(&old)),
        );
        assert_eq!(ui.agent_tab_intent.as_ref().unwrap().state, before);
        assert_eq!(runtime.active_pane().tabs().len(), 2);
    }
}

#[test]
fn root_conversation_completion_preserves_shell_focus_and_selects_the_new_agent() {
    let (mut ui, mut runtime, old) = launch_fixture(None);
    let target = Target::Root(old.workspace_id);
    let shell_operation = OperationId::new();
    let shell = new_conversation(&old).terminal;
    let _ = runtime.request_pane(target, shell_operation, PaneKind::Terminal);
    let _ = runtime.complete_pane(target, shell_operation, shell.clone());
    let operation = start_conversation(&mut runtime);
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    assert_eq!(runtime.focused_terminal(), Some(shell.clone()));
    let admission = new_conversation(&old);
    let new = admission.terminal.clone();
    finish_conversation(&mut ui, &mut runtime, operation, Ok(admission));
    assert_eq!(runtime.focused_terminal(), Some(shell.clone()));
    assert_eq!(
        runtime.state().workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    assert_eq!(runtime.director_terminal(), Some(new.clone()));
    assert_eq!(runtime.root_terminal(), Some(shell));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    assert_eq!(runtime.focused_terminal(), Some(new));
}

#[test]
fn root_conversation_completion_keeps_the_drawer_closed_until_reopened() {
    let (mut ui, mut runtime, old) = launch_fixture(None);
    let operation = start_conversation(&mut runtime);
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert!(!runtime.state().director_drawer_open());
    let admission = new_conversation(&old);
    let new = admission.terminal.clone();
    finish_conversation(&mut ui, &mut runtime, operation, Ok(admission));
    assert!(!runtime.state().director_drawer_open());
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert_eq!(runtime.director_terminal(), Some(new));
}

#[test]
fn rejected_root_admissions_preserve_route_selection_and_saved_intent() {
    for rejection in 0..5 {
        let (mut ui, mut runtime, old) = launch_fixture(None);
        let operation = start_conversation(&mut runtime);
        let before = ui.agent_tab_intent.as_ref().unwrap().state.clone();
        let mut admission = new_conversation(&old);
        match rejection {
            0 => admission.continuation = None,
            1 => admission.terminal.workspace_id = WorkspaceId::new(),
            2 => admission.terminal.session_id = Some(SessionId::new()),
            3 => {
                let _ = runtime.fail_pane(
                    Target::Root(old.workspace_id),
                    operation,
                    "cancelled".into(),
                );
            }
            _ => {}
        }
        let result = if rejection == 4 {
            Err("launch failed".into())
        } else {
            Ok(admission)
        };
        finish_conversation(&mut ui, &mut runtime, operation, result);
        assert_eq!(
            runtime.state().director_route(),
            DirectorRoute::Organization
        );
        assert_eq!(runtime.state().director_launching(), None);
        assert_eq!(runtime.director_terminal(), Some(old));
        assert_eq!(ui.agent_tab_intent.as_ref().unwrap().state, before);
        assert_eq!(runtime.active_pane().tabs().len(), 1);
    }
}

#[test]
fn organization_status_prioritizes_session_lifecycle_over_agent_activity() {
    use crate::usecase::application::controller::SessionRoleProjection;
    use usagi_core::domain::agent::AgentStatus;
    use usagi_core::domain::session_lifecycle::SessionLifecycle;
    use usagi_core::domain::session_lifecycle::SessionLifecycleProjection;
    let session = SessionId::new();
    let continuation = AgentContinuationRef::new();
    let mut state = state("demo");
    state.sessions.truncate(1);
    let view = WorkspaceView::with_runtime_ids(ws("demo"), state, vec![session]);
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let agents = [
        (None, "ready"),
        (Some(AgentStatus::Starting), "starting"),
        (Some(AgentStatus::Running), "running"),
        (Some(AgentStatus::Idle), "waiting"),
        (Some(AgentStatus::Exited), "stopped"),
        (Some(AgentStatus::Failed), "failed"),
    ];
    for (agent, available_status) in agents {
        for (lifecycle, expected) in [
            (None, available_status),
            (Some(SessionLifecycle::Available), available_status),
            (Some(SessionLifecycle::Failed), "failed"),
            (Some(SessionLifecycle::Deleting), "deleting"),
            (Some(SessionLifecycle::Creating), "creating"),
            (Some(SessionLifecycle::Initializing), "initializing"),
        ] {
            ui.workspace.set_session_roles(BTreeMap::from([(
                session,
                SessionRoleProjection {
                    creator_continuation: Some(continuation),
                    director_continuation: Some(continuation),
                    parent_session_id: None,
                    role_id: None,
                    role_summary: None,
                    agent_status: agent,
                    agent_phase: None,
                },
            )]));
            ui.workspace.set_session_lifecycles(
                lifecycle
                    .map(|lifecycle| {
                        (
                            session,
                            SessionLifecycleProjection {
                                lifecycle,
                                failure_stage: None,
                                failure_summary: None,
                            },
                        )
                    })
                    .into_iter()
                    .collect(),
            );
            let rows = director_organization(&ui, Some(continuation));
            assert_eq!(rows[1].status, expected);
        }
    }
}

#[test]
fn failed_session_is_reported_failed_in_organization() {
    use crate::usecase::application::controller::SessionRoleProjection;
    use usagi_core::domain::session_lifecycle::{
        FailureStage, SessionLifecycle, SessionLifecycleProjection,
    };
    let continuation = AgentContinuationRef::new();
    let session = SessionId::new();
    let mut workspace_state = state("demo");
    workspace_state.sessions.truncate(1);
    workspace_state.sessions[0].name = "failed-worker".into();
    let mut view = WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, vec![session]);
    view.set_session_roles(BTreeMap::from([(
        session,
        SessionRoleProjection {
            creator_continuation: Some(continuation),
            director_continuation: Some(continuation),
            parent_session_id: None,
            role_id: None,
            role_summary: None,
            agent_status: None,
            agent_phase: None,
        },
    )]));
    view.set_session_lifecycles(BTreeMap::from([(
        session,
        SessionLifecycleProjection {
            lifecycle: SessionLifecycle::Failed,
            failure_stage: Some(FailureStage::Initialize),
            failure_summary: Some("setup failed".into()),
        },
    )]));
    let ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let rows = director_organization(&ui, Some(continuation));
    assert_eq!(rows.len(), 2);
    assert!(rows[1].label.contains("failed-worker"));
    assert_eq!(rows[1].status, "failed");
}

#[test]
fn starting_from_organization_consumes_navigation_and_preserves_failure_route() {
    for key in [
        Key::Enter,
        Key::Down,
        Key::Up,
        Key::Live(LiveTerminalAction::NextTab),
        Key::Live(LiveTerminalAction::PreviousTab),
        Key::Live(LiveTerminalAction::ScrollDown),
    ] {
        let workspace = WorkspaceId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        runtime.set_agent_models(
            AvailableModels::new([DefaultModel::Claude]),
            DefaultModel::Claude,
        );
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
        let effects = runtime.handle_key(Key::Enter);
        let [effect @ Effect::LaunchAgent { operation_id, .. }] = effects.as_slice() else {
            panic!("missing launch")
        };
        runtime.on_effect(effect);
        let selection = runtime.director_selection();
        assert_eq!(
            crate::presentation::handle_director_picker_input(&mut runtime, &key),
            Some(Vec::new()),
            "{key:?}"
        );
        assert_eq!(
            runtime.state().director_route(),
            DirectorRoute::Organization
        );
        assert_eq!(runtime.director_selection(), selection);
        let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
        let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
        let _ = crate::presentation::select_director_tab(&key, &mut ui, &mut runtime);
        assert_eq!(runtime.director_selection(), selection);
        complete_director_launch(&mut runtime, Target::Root(workspace), *operation_id, false);
        assert_eq!(
            runtime.state().director_route(),
            DirectorRoute::Organization
        );
    }
}

#[test]
fn director_organization_keeps_orphans_with_saved_root_membership() {
    use crate::usecase::application::controller::SessionRoleProjection;
    let director = AgentContinuationRef::new();
    let worker_conversation = AgentContinuationRef::new();
    let child = SessionId::new();
    let mut workspace_state = state("demo");
    workspace_state.sessions.truncate(1);
    workspace_state.sessions[0].name = "surviving-worker".into();
    let mut view = WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, vec![child]);
    view.set_session_roles(BTreeMap::from([(
        child,
        SessionRoleProjection {
            creator_continuation: Some(worker_conversation),
            director_continuation: Some(director),
            parent_session_id: Some(SessionId::new()),
            role_id: None,
            role_summary: None,
            agent_status: None,
            agent_phase: None,
        },
    )]));
    let ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let rows = director_organization(&ui, Some(director));
    assert_eq!(rows.len(), 2);
    assert!(rows[1].label.contains("surviving-worker"));
    assert_eq!(rows[1].depth, 1);
    assert_eq!(
        director_organization(&ui, Some(AgentContinuationRef::new())).len(),
        1
    );
}

#[test]
fn organization_tree_scroll_reaches_every_row_and_resets_for_other_conversations() {
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let first = interrupted_history(workspace, None, true);
    let second = interrupted_history(workspace, None, true);
    let second_id = second.continuation;
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![PaneRestoreTarget {
            target: Target::Root(workspace),
            panes: Vec::new(),
            selected: None,
            selected_interrupted: Some(first.continuation),
            interrupted: vec![first, second],
        }]
    ));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let mut projection = DirectorDrawerProjection {
        conversations: vec![DirectorConversation {
            label: "Conversation".into(),
            selected: true,
        }],
        organization: (0..=20)
            .map(|i| DirectorOrganizationRow {
                depth: usize::from(i != 0),
                label: format!("worker-{i:02}"),
                status: "running".into(),
                session_id: (i != 0).then(SessionId::new),
            })
            .collect(),
        ..DirectorDrawerProjection::default()
    };
    for height in [13, 24, 40] {
        let _ = runtime.apply_event(AppEvent::Resize { width: 100, height });
        runtime.scroll_director_organization(false, usize::MAX);
        for i in 0..=20 {
            projection.organization_cursor = runtime.director_organization_cursor();
            runtime.set_director_projection(projection.clone());
            let text = widgets::strip_ansi(
                &director_drawer::render_over(usize::from(height), 100, &[], &projection)
                    .join("\n"),
            );
            assert!(text.contains(&format!("worker-{i:02}")), "{height}: {text}");
            assert_eq!(
                crate::presentation::handle_director_picker_input(
                    &mut runtime,
                    &Key::Live(LiveTerminalAction::ScrollDown)
                ),
                Some(Vec::new())
            );
        }
        assert_eq!(runtime.director_organization_cursor(), 20);
    }
    let _ = crate::presentation::handle_director_picker_input(
        &mut runtime,
        &Key::Live(LiveTerminalAction::Wheel {
            up: true,
            column: 90,
            row: 15,
            notches: 4,
        }),
    );
    assert_eq!(runtime.director_organization_cursor(), 16);
    let _ = crate::presentation::handle_director_picker_input(
        &mut runtime,
        &Key::Live(LiveTerminalAction::ScrollUp),
    );
    assert_eq!(runtime.director_organization_cursor(), 15);
    let _ = crate::presentation::handle_director_picker_input(
        &mut runtime,
        &Key::Live(LiveTerminalAction::ScrollBottom),
    );
    assert_eq!(runtime.director_organization_cursor(), 20);
    projection.organization.truncate(3);
    runtime.set_director_projection(projection.clone());
    assert_eq!(runtime.director_organization_cursor(), 2);
    let _ = runtime.select_tab_selection(TabSelection::Interrupted(second_id));
    assert_eq!(runtime.director_organization_cursor(), 0);
    runtime.set_director_projection(projection);
    assert_eq!(runtime.director_organization_cursor(), 0);
}

#[test]
fn organization_wheel_only_scrolls_the_focused_drawer_body_outside_launch_picker() {
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let target = Target::Root(workspace);
    let operation = OperationId::new();
    let _ = runtime.request_pane(target, operation, PaneKind::Agent);
    let _ = runtime.complete_pane(target, operation, scoped_terminal_ref(workspace, None));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.apply_event(AppEvent::Resize {
        width: 100,
        height: 24,
    });
    runtime.set_director_projection(DirectorDrawerProjection {
        organization: vec![
            DirectorOrganizationRow {
                depth: 0,
                label: "row".into(),
                status: "running".into(),
                session_id: None,
            };
            3
        ],
        ..DirectorDrawerProjection::default()
    });
    runtime.scroll_director_organization(true, 1);
    let wheel = |column, row| {
        Key::Live(LiveTerminalAction::Wheel {
            up: false,
            column,
            row,
            notches: 1,
        })
    };
    for (column, row) in [(0, 15), (90, 0), (90, 23), (40, 15)] {
        assert_eq!(
            crate::presentation::handle_director_picker_input(&mut runtime, &wheel(column, row)),
            Some(Vec::new())
        );
        assert_eq!(runtime.director_organization_cursor(), 1);
    }
    let inside = wheel(90, 15);
    assert_eq!(
        crate::presentation::handle_director_picker_input(&mut runtime, &inside),
        Some(Vec::new())
    );
    assert_eq!(runtime.director_organization_cursor(), 2);
    runtime.scroll_director_organization(false, 1);
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude]),
        DefaultModel::Claude,
    );
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    assert!(matches!(
        runtime.state().director_new(),
        DirectorNew::Choosing(_)
    ));
    assert_eq!(
        crate::presentation::handle_director_picker_input(&mut runtime, &inside),
        Some(Vec::new())
    );
    assert_eq!(runtime.director_organization_cursor(), 1);
    let _ = runtime.handle_key(Key::Enter);
    assert!(runtime.state().director_launching().is_some());
    assert_eq!(
        crate::presentation::handle_director_picker_input(&mut runtime, &inside),
        Some(Vec::new())
    );
    assert_eq!(runtime.director_organization_cursor(), 1);
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    assert_eq!(
        runtime.state().workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    assert_eq!(
        crate::presentation::handle_director_picker_input(&mut runtime, &inside),
        None
    );
    assert_eq!(runtime.director_organization_cursor(), 1);
}

#[test]
fn director_organization_is_scoped_to_the_selected_conversation_and_descendants() {
    use crate::usecase::application::controller::SessionRoleProjection;
    let first = AgentContinuationRef::new();
    let second = AgentContinuationRef::new();
    let ids = (0..5).map(|_| SessionId::new()).collect::<Vec<_>>();
    let mut workspace_state = state("demo");
    let template = workspace_state.sessions[0].clone();
    workspace_state.sessions = ["first", "second", "legacy", "grandchild", "child"]
        .into_iter()
        .map(|name| SessionRecord {
            name: name.into(),
            ..template.clone()
        })
        .collect();
    let mut view = WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, ids.clone());
    let role = |creator_continuation, parent_session_id| SessionRoleProjection {
        director_continuation: None,
        creator_continuation,
        parent_session_id,
        role_id: None,
        role_summary: None,
        agent_status: None,
        agent_phase: None,
    };
    view.set_session_roles(BTreeMap::from([
        (ids[0], role(Some(first), None)),
        (ids[1], role(Some(second), None)),
        (ids[2], role(None, None)),
        (ids[3], role(None, Some(ids[4]))),
        (ids[4], role(None, Some(ids[0]))),
    ]));
    let ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let labels = |continuation| {
        director_organization(&ui, continuation)
            .into_iter()
            .map(|row| row.label)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(Some(first)),
        [
            "♛ Director",
            "• Executor · first",
            "• Executor · child",
            "• Executor · grandchild"
        ]
    );
    assert_eq!(labels(Some(second)), ["♛ Director", "• Executor · second"]);
    assert_eq!(labels(None), ["♛ Director"]);
    assert_eq!(labels(Some(AgentContinuationRef::new())), ["♛ Director"]);

    // Restore interrupted conversations, then switch their stable selection.
    // Projection must follow the chosen conversation without launching either.
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, ids);
    let interrupted = [first, second]
        .into_iter()
        .map(|continuation| {
            let mut history = interrupted_history(workspace, None, true);
            history.continuation = continuation;
            history
        })
        .collect();
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![crate::presentation::PaneRestoreTarget {
            target: Target::Root(workspace),
            panes: Vec::new(),
            selected: None,
            selected_interrupted: Some(first),
            interrupted,
        }]
    ));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let projected = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert_eq!(projected.organization.len(), 4);
    assert_eq!(projected.organization[0].status, "interrupted");
    let _ = runtime.select_tab_selection(TabSelection::Interrupted(second));
    let projected = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert_eq!(projected.organization.len(), 2);
    assert_eq!(projected.organization[1].label, "• Executor · second");
}

#[test]
fn background_director_keeps_its_selected_interrupted_conversation_detail() {
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let interrupted = interrupted_history(workspace, None, true);
    let continuation = interrupted.continuation;
    let detail = interrupted.safe_detail().to_owned();
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![crate::presentation::PaneRestoreTarget {
            target: Target::Root(workspace),
            panes: Vec::new(),
            selected: None,
            selected_interrupted: Some(continuation),
            interrupted: vec![interrupted],
        }]
    ));
    let shell = scoped_terminal_ref(workspace, None);
    let operation = OperationId::new();
    let _ = runtime.request_pane(Target::Root(workspace), operation, PaneKind::Terminal);
    let _ = runtime.complete_pane(Target::Root(workspace), operation, shell.clone());
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.handle_key(Key::Enter);
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let before = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert_eq!(before.route, DirectorRoute::Console);
    assert_eq!(before.interrupted_detail.as_deref(), Some(detail.as_str()));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    assert_eq!(runtime.focused_terminal(), Some(shell));
    assert_eq!(
        runtime.director_selection(),
        Some(TabSelection::Interrupted(continuation))
    );
    let background = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert!(!background.focused);
    assert_eq!(background.interrupted_detail, before.interrupted_detail);
    assert_eq!(background.organization, before.organization);
}

#[test]
fn background_director_does_not_steal_shell_tab_navigation() {
    let workspace = WorkspaceId::new();
    let root = Target::Root(workspace);
    let agent = scoped_terminal_ref(workspace, None);
    let shells = [
        scoped_terminal_ref(workspace, None),
        scoped_terminal_ref(workspace, None),
    ];
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    for (terminal, kind) in [
        (agent.clone(), PaneKind::Agent),
        (shells[0].clone(), PaneKind::Terminal),
        (shells[1].clone(), PaneKind::Terminal),
    ] {
        let operation = OperationId::new();
        let _ = runtime.request_pane(root, operation, kind);
        let _ = runtime.complete_pane(root, operation, terminal);
    }
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let shell_geometry = root_terminal_drawer::geometry(24, 100);
    focus_workspace_drawer_from_pointer(
        &mut runtime,
        &Key::Click {
            column: 2,
            row: u16::try_from(shell_geometry.top + 3).unwrap(),
        },
        24,
        100,
    );
    assert_eq!(
        runtime.state().workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    let before = runtime.focused_terminal().unwrap();
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let mut controls = LiveTerminalControls::default();
    let mut term = FakeTerminal::default();
    let mut browser = UnavailableBrowserOpener;
    let mut pending = std::collections::HashMap::new();
    assert!(intercept_live_terminal_control(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
        &mut controls,
        &mut term,
        &mut browser,
        &mut pending,
        24,
        100,
        0,
        0
    ));
    assert_ne!(runtime.focused_terminal(), Some(before));
    assert!(shells.contains(&runtime.focused_terminal().unwrap()));
    assert_eq!(
        runtime.director_selection(),
        Some(TabSelection::Live(agent))
    );
    assert!(!crate::presentation::select_director_tab(
        &Key::Down,
        &mut ui,
        &mut runtime
    ));
    let director = director_drawer::geometry(24, 100);
    focus_workspace_drawer_from_pointer(
        &mut runtime,
        &Key::Click {
            column: u16::try_from(director.left + 2).unwrap(),
            row: u16::try_from(director.top + 4).unwrap(),
        },
        24,
        100,
    );
    assert!(!crate::presentation::select_root_terminal_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut runtime
    ));
}

#[test]
fn session_worktree_names_include_stale_directories_only() {
    let temp = tempdir().unwrap();
    let sessions = temp.path().join(".usagi/sessions");
    std::fs::create_dir_all(sessions.join("stale-session")).unwrap();
    std::fs::write(sessions.join("not-a-worktree"), "marker").unwrap();

    assert_eq!(
        FsSessionWorktreeScanPort.scan(temp.path()),
        vec!["stale-session"]
    );
}

#[test]
fn director_organization_projects_statuses_hierarchy_and_orphans() {
    use crate::usecase::application::controller::SessionRoleProjection;
    use usagi_core::domain::agent::AgentStatus;

    let conversation = AgentContinuationRef::new();
    let empty_ui = io_runtime(
        WorkspaceView::with_runtime_ids(ws("empty"), empty_state("empty"), Vec::new()),
        Box::new(UnavailableSessionCommandPort),
    );
    assert_eq!(
        director_organization(&empty_ui, None)[0].label,
        "♛ Director"
    );

    let ids = [0; 6].map(|_| SessionId::new());
    let [
        director_child,
        manager_child,
        stopped_child,
        running_child,
        failed_child,
        orphan,
    ] = ids;
    let ids = ids.to_vec();
    let mut workspace_state = state("demo");
    let template = workspace_state.sessions[0].clone();
    workspace_state.sessions = [
        "manager", "worker", "stopped", "running", "failed", "orphan",
    ]
    .into_iter()
    .map(|name| SessionRecord {
        name: name.into(),
        root: PathBuf::from(format!("/tmp/demo/{name}")),
        ..template.clone()
    })
    .collect();
    let mut view = WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, ids.clone());
    let role = |parent_session_id, agent_status| SessionRoleProjection {
        director_continuation: None,
        creator_continuation: Some(conversation),
        role_id: None,
        role_summary: None,
        parent_session_id,
        agent_status,
        agent_phase: None,
    };
    let mut roles = BTreeMap::from([
        (director_child, role(None, Some(AgentStatus::Starting))),
        (
            manager_child,
            role(Some(director_child), Some(AgentStatus::Idle)),
        ),
        (
            stopped_child,
            role(Some(manager_child), Some(AgentStatus::Exited)),
        ),
        (running_child, role(None, Some(AgentStatus::Running))),
        (
            failed_child,
            role(Some(running_child), Some(AgentStatus::Failed)),
        ),
        // A corrupt self-cycle is emitted as a root-level orphan and must
        // not increase projection depth or loop forever.
        (orphan, role(Some(orphan), None)),
    ]);
    roles.get_mut(&director_child).unwrap().role_id =
        Some(usagi_core::domain::role::RoleId::new("manager").expect("valid company role"));
    view.set_session_roles(roles);
    let ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));

    let rows = director_organization(&ui, Some(conversation));
    assert_eq!(
        rows.iter()
            .map(|row| (row.depth, row.label.as_str(), row.status.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (0, "♛ Director", "active"),
            (1, "◆ Manager · manager", "starting"),
            (2, "• Executor · worker", "waiting"),
            (3, "• Executor · stopped", "stopped"),
            (1, "• Executor · running", "running"),
            (2, "• Executor · failed", "failed"),
            (1, "• Executor · orphan", "ready"),
        ]
    );

    let mut runtime = WorkspaceRuntime::new(WorkspaceId::new(), ids);
    let _ = crate::presentation::sync_runtime_sessions(&mut runtime, &ui, &[]);
    let projected = crate::presentation::project_controller_sessions(&ui, runtime.state());
    assert_eq!(
        projected
            .iter()
            .map(|session| (session.label.as_str(), session.organization_depth))
            .collect::<Vec<_>>(),
        vec![
            ("manager", 0),
            ("worker", 1),
            ("stopped", 2),
            ("running", 0),
            ("failed", 1),
            ("orphan", 0),
        ]
    );
    assert_eq!(projected[1].parent_session_id, Some(director_child));
}

/// #554 acceptance. A closed create form has no reader for the hint, so the
/// frame budget must not contain a `read_dir` at all — this used to be ~62
/// directory scans per second plus one `stat` per entry, forever.
#[test]
fn a_closed_create_form_never_scans_the_sessions_directory() {
    let scans = Arc::new(AtomicUsize::new(0));
    let mut hint = SessionWorktreeHint::new(counting_scan(&scans));

    for tick in 0..600 {
        assert!(
            hint.names(false, std::path::Path::new("/tmp/demo"), at_tick(tick))
                .is_empty(),
            "a closed form must contribute no hint"
        );
    }

    assert_eq!(scans.load(Ordering::SeqCst), 0);
}

#[test]
#[allow(clippy::too_many_lines)] // One shell matrix fixes drawer mouse and pane ownership.
fn director_drawer_consumes_shell_pane_controls_without_background_mutation() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let terminal = live_terminal_ref(workspace, session);
    let (mut ui, mut runtime) = focused_live_pane(
        workspace,
        session,
        terminal.clone(),
        Box::new(ScriptedAgentPort {
            terminal,
            subscription: 181,
            replay: b"one\ntwo\nthree".to_vec(),
            poll_error: None,
            detaches: Arc::new(Mutex::new(Vec::new())),
        }),
    );
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert!(runtime.state().director_drawer_open());
    assert_eq!(
        runtime.state().director_route(),
        DirectorRoute::Organization
    );
    let tabs_before = runtime.active_pane().tabs().to_vec();
    let mut controls = LiveTerminalControls::default();
    let rows = vec!["one".to_owned(), "two".to_owned(), "three".to_owned()];
    let _ = controls.project(rows.clone(), 1);
    controls.scroll_up();
    let scroll_before = controls.project(rows.clone(), 1).scroll;
    let mut term = FakeTerminal::default();
    let mut browser = RecordingBrowser::default();
    let mut pending = std::collections::HashMap::new();
    let drawer = crate::presentation::director_drawer::geometry(20, 80);
    let new_click = Key::Click {
        column: u16::try_from(drawer.left + drawer.width - 3).unwrap(),
        row: u16::try_from(drawer.top + 2).unwrap(),
    };
    assert!(crate::presentation::is_director_new_click(
        &new_click, &runtime, 20, 80
    ));
    let new_pointer = Key::Pointer(PointerEvent {
        kind: PointerKind::Down,
        column: u16::try_from(drawer.left + drawer.width - 3).unwrap(),
        row: u16::try_from(drawer.top + 2).unwrap(),
    });
    assert!(crate::presentation::is_director_new_click(
        &new_pointer,
        &runtime,
        20,
        80
    ));
    assert!(!intercept_live_terminal_control(
        &new_pointer,
        &mut ui,
        &mut runtime,
        &mut controls,
        &mut term,
        &mut browser,
        &mut pending,
        20,
        80,
        3,
        scroll_before,
    ));
    let managed_before = runtime
        .panes()
        .pane(Target::Session(session))
        .unwrap()
        .tabs()
        .to_vec();
    let launch_effects =
        crate::presentation::open_director_from_new_button(&mut runtime, &new_pointer, 20, 80)
            .expect("the Director New button owns its pointer press");
    assert_eq!(launch_effects, [] as [Effect; 0]);
    assert!(matches!(
        runtime.state().director_new(),
        DirectorNew::Choosing(_)
    ));
    assert_eq!(runtime.panes().active(), Some(Target::Root(workspace)));
    assert_eq!(
        runtime
            .panes()
            .pane(Target::Session(session))
            .unwrap()
            .tabs(),
        managed_before.as_slice()
    );
    assert!(!crate::presentation::is_director_new_click(
        &new_pointer,
        &runtime,
        20,
        80
    ));
    assert!(intercept_live_terminal_control(
        &new_pointer,
        &mut ui,
        &mut runtime,
        &mut controls,
        &mut term,
        &mut browser,
        &mut pending,
        20,
        80,
        3,
        scroll_before,
    ));
    assert_eq!(
        launch_effects
            .iter()
            .filter(|effect| matches!(effect, Effect::LaunchAgent { .. }))
            .count(),
        0
    );
    assert!(intercept_live_terminal_control(
        &Key::Pointer(PointerEvent {
            kind: PointerKind::Up,
            column: u16::try_from(drawer.left + drawer.width - 3).unwrap(),
            row: u16::try_from(drawer.top + 2).unwrap(),
        }),
        &mut ui,
        &mut runtime,
        &mut controls,
        &mut term,
        &mut browser,
        &mut pending,
        20,
        80,
        3,
        scroll_before,
    ));
    assert!(matches!(
        runtime.state().director_new(),
        DirectorNew::Choosing(_)
    ));
    assert_eq!(
        runtime
            .panes()
            .pane(Target::Session(session))
            .unwrap()
            .tabs(),
        managed_before.as_slice()
    );

    for key in [
        Key::Live(LiveTerminalAction::NextTab),
        Key::Live(LiveTerminalAction::ScrollUp),
        Key::Live(LiveTerminalAction::ScrollDown),
        Key::Live(LiveTerminalAction::CloseTab),
        Key::Live(LiveTerminalAction::MoveTabNext),
        Key::Live(LiveTerminalAction::MoveTabPrevious),
        Key::Pointer(PointerEvent {
            kind: PointerKind::Drag,
            column: 41,
            row: 5,
        }),
    ] {
        assert!(intercept_live_terminal_control(
            &key,
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &mut browser,
            &mut pending,
            20,
            80,
            3,
            scroll_before,
        ));
    }
    assert_eq!(controls.project(rows, 1).scroll, scroll_before);
    assert_eq!(runtime.active_pane().tabs(), tabs_before.as_slice());
    assert_eq!(term.copied, [] as [String; 0]);
    assert_eq!(browser.opened, [] as [String; 0]);
}

#[test]
fn drawer_header_buttons_remain_active_while_the_director_picker_owns_input() {
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude, DefaultModel::OpenAi]),
        DefaultModel::Claude,
    );
    assert_eq!(
        runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew)),
        [] as [Effect; 0]
    );
    assert!(runtime.state().director_drawer_open());
    assert!(matches!(
        runtime.state().director_new(),
        DirectorNew::Choosing(_)
    ));

    let home = HomeProjection::from_state(runtime.state(), "demo", &[]);
    let director_click = Key::Click { column: 99, row: 0 };
    assert_eq!(
        workspace_drawer_header_key(
            &Key::Pointer(PointerEvent {
                kind: PointerKind::Down,
                column: 99,
                row: 0,
            }),
            100,
            &home,
        ),
        Some(AppKey::ToggleDirectorDrawer)
    );
    assert_eq!(workspace_drawer_header_key(&Key::Other, 100, &home), None);
    let background_click = Key::Click { column: 0, row: 1 };
    assert_eq!(
        workspace_drawer_header_key(&background_click, 100, &home),
        None
    );
    assert_eq!(
        apply_drawer_header_while_director_open(&mut runtime, &background_click, 24, 100, &home),
        None
    );

    let shell_column = (0..100)
        .find(|column| {
            crate::presentation::home_header_action_at(100, &home, *column, 0)
                == Some(crate::presentation::HomeHeaderAction::RootTerminal)
        })
        .expect("the wide Home header exposes Shell");
    let shell_click = Key::Click {
        column: shell_column,
        row: 0,
    };
    let effects =
        apply_drawer_header_while_director_open(&mut runtime, &shell_click, 24, 100, &home)
            .expect("the Director priority seam must retain the Shell button");
    assert!(matches!(
        effects.as_slice(),
        [Effect::OpenTerminal {
            target: Target::Root(actual),
            arguments,
            ..
        }] if *actual == workspace && arguments == "open"
    ));
    assert!(runtime.state().director_drawer_open());
    assert!(runtime.state().root_terminal_drawer_open());
    assert_eq!(
        runtime.state().workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Terminal)
    );

    // The picker is intentionally exclusive, so the frame loop must resolve
    // the persistent header through this dedicated route first.
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Director,
    ));
    assert_eq!(
        apply_drawer_header_while_director_open(&mut runtime, &director_click, 24, 100, &home),
        Some(Vec::new())
    );
    assert!(!runtime.state().director_drawer_open());

    // Once closed, the same visible button belongs to the ordinary Home
    // route instead of this close-only priority seam.
    let closed = HomeProjection::from_state(runtime.state(), "demo", &[]);
    assert_eq!(
        apply_drawer_header_while_director_open(&mut runtime, &director_click, 24, 100, &closed),
        None
    );
}

#[test]
#[allow(clippy::too_many_lines)] // One fixture covers every admitted and refused drawer slot.
fn director_projection_and_tab_cycle_cover_every_agent_only_slot() {
    let workspace = WorkspaceId::new();
    let live = scoped_terminal_ref(workspace, None);
    let live_continuation = AgentContinuationRef::new();
    let interrupted = interrupted_history(workspace, None, true);
    let interrupted_continuation = interrupted.continuation;
    let mut intent = AgentTabIntent::empty(workspace);
    intent.apply(AgentTabIntentMutation::Upsert {
        session_id: None,
        continuation: live_continuation,
        terminal: live.clone(),
        select: true,
    });
    intent.apply(AgentTabIntentMutation::Upsert {
        session_id: None,
        continuation: interrupted_continuation,
        terminal: interrupted.last_terminal.clone(),
        select: false,
    });
    let durable = Arc::new(Mutex::new(intent));
    let mutations = Arc::new(Mutex::new(Vec::new()));
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort))
        .with_agent_context(workspace, Vec::new(), Box::new(UnavailableAgentCommandPort))
        .with_agent_tab_intent(
            workspace,
            BTreeSet::new(),
            Box::new(MemoryIntentPort {
                state: Arc::clone(&durable),
                mutations: Arc::clone(&mutations),
            }),
        );
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
    ));
    let _ = runtime.handle_key(Key::Escape);
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![crate::presentation::PaneRestoreTarget {
            target: Target::Root(workspace),
            panes: vec![LivePane {
                terminal: live.clone(),
                kind: PaneKind::Agent,
            }],
            selected: Some(live.clone()),
            selected_interrupted: None,
            interrupted: vec![interrupted],
        }],
    ));

    // Closed drawers deliberately project nothing.
    assert_eq!(
        crate::presentation::director_drawer_projection(&ui, &runtime, None),
        crate::presentation::DirectorDrawerProjection::default()
    );
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let terminal_view = TerminalViewProjection {
        rows: vec!["retained output".to_owned()],
        row_offset: 0,
        total_rows: 1,
        scroll: 0,
        feedback: Some("reconnecting".to_owned()),
    };
    let projected =
        crate::presentation::director_drawer_projection(&ui, &runtime, Some(&terminal_view));
    assert_eq!(projected.conversations.len(), 2);
    assert!(projected.conversations[0].selected);
    assert_ne!(
        projected.organization,
        [] as [crate::presentation::views::director_drawer::DirectorOrganizationRow; 0]
    );
    assert_eq!(projected.organization[0].label, "♛ Director");
    assert_eq!(projected.terminal_view, Some(terminal_view));
    assert_eq!(projected.interrupted_detail, None);

    // A live projection without control feedback still crosses the seam as
    // a projection; the adapter never converts its rows into drawer lines.
    let quiet_terminal_view = TerminalViewProjection {
        rows: vec!["quiet retained output".to_owned()],
        row_offset: 0,
        total_rows: 1,
        scroll: 0,
        feedback: None,
    };
    assert_eq!(
        crate::presentation::director_drawer_projection(&ui, &runtime, Some(&quiet_terminal_view))
            .terminal_view,
        Some(quiet_terminal_view)
    );

    // Closing the selected live Agent is a no-op. The daemon-owned tab and
    // selection remain intact until the CLI exits.
    let mut pending_targets = std::collections::HashMap::new();
    crate::presentation::close_focused_terminal_pane(&mut ui, &mut runtime, &mut pending_targets);
    let interrupted_projection =
        crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert!(interrupted_projection.conversations[0].selected);
    assert_eq!(interrupted_projection.interrupted_detail, None);
    assert_eq!(interrupted_projection.terminal_view, None);
    runtime.fail_tab_resume_for(
        Target::Root(workspace),
        interrupted_continuation,
        None,
        "safe retry feedback".to_owned(),
    );
    let failed_projection = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert_eq!(failed_projection.interrupted_detail, None);
    assert_eq!(
        failed_projection.feedback.as_deref(),
        Some("safe retry feedback")
    );
    let live_failure_view = TerminalViewProjection {
        rows: vec!["older live Director".to_owned()],
        row_offset: 0,
        total_rows: 1,
        scroll: 0,
        feedback: None,
    };
    let live_failure_projection =
        crate::presentation::director_drawer_projection(&ui, &runtime, Some(&live_failure_view));
    assert_eq!(
        live_failure_projection.feedback.as_deref(),
        Some("safe retry feedback"),
        "management routes keep launch failure feedback beside an older live Director"
    );
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
    ));
    let selected_interrupted = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert!(selected_interrupted.conversations[1].selected);
    assert!(selected_interrupted.interrupted_detail.is_some());
    assert!(crate::presentation::select_director_tab_and_activate(
        &Key::Live(LiveTerminalAction::PreviousTab),
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    assert_eq!(runtime.focused_terminal(), Some(live));
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
    ));
    let pending = OperationId::new();
    let _ = runtime.request_pane(Target::Root(workspace), pending, PaneKind::Agent);
    runtime.inject_pane_event_for_test(
        Target::Root(workspace),
        crate::usecase::application::pane::PaneEvent::Select(
            crate::usecase::application::pane::PaneSelection::Tab(TabSelection::Pending(pending)),
        ),
    );
    let pending_projection = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert!(
        pending_projection
            .conversations
            .iter()
            .any(|conversation| conversation.label == "Agent (starting)" && conversation.selected)
    );
    runtime.inject_pane_event_for_test(
        Target::Root(workspace),
        crate::usecase::application::pane::PaneEvent::Select(
            crate::usecase::application::pane::PaneSelection::Tab(TabSelection::Interrupted(
                interrupted_continuation,
            )),
        ),
    );
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
    ));
    assert_eq!(
        runtime.active_pane().selected(),
        &crate::usecase::application::pane::PaneSelection::Tab(TabSelection::Pending(pending))
    );

    // Bypass runtime admission to prove the projection independently drops
    // every generic/diff shape if an impossible state reaches it.
    let generic = scoped_terminal_ref(workspace, None);
    runtime.inject_pane_event_for_test(
        Target::Root(workspace),
        crate::usecase::application::pane::PaneEvent::Restore(LivePane {
            terminal: generic,
            kind: PaneKind::Terminal,
        }),
    );
    let unobserved_agent = scoped_terminal_ref(workspace, None);
    runtime.inject_pane_event_for_test(
        Target::Root(workspace),
        crate::usecase::application::pane::PaneEvent::Restore(LivePane {
            terminal: unobserved_agent.clone(),
            kind: PaneKind::Agent,
        }),
    );
    runtime.inject_pane_event_for_test(
        Target::Root(workspace),
        crate::usecase::application::pane::PaneEvent::Select(
            crate::usecase::application::pane::PaneSelection::Tab(TabSelection::Live(
                unobserved_agent,
            )),
        ),
    );
    let generic_pending = OperationId::new();
    runtime.inject_pane_event_for_test(
        Target::Root(workspace),
        crate::usecase::application::pane::PaneEvent::Request {
            operation: generic_pending,
            target: Target::Root(workspace),
            kind: PaneKind::Terminal,
        },
    );
    let diff = OperationId::new();
    runtime.inject_pane_event_for_test(
        Target::Root(workspace),
        crate::usecase::application::pane::PaneEvent::Request {
            operation: diff,
            target: Target::Root(workspace),
            kind: PaneKind::Diff,
        },
    );
    runtime.inject_pane_event_for_test(
        Target::Root(workspace),
        crate::usecase::application::pane::PaneEvent::Resolved { operation: diff },
    );
    let filtered = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert_eq!(filtered.conversations.len(), 4);
    assert!(
        filtered
            .conversations
            .iter()
            .any(|conversation| conversation.label == "Agent" && conversation.selected)
    );

    let mut controls = LiveTerminalControls::default();
    let mut term = FakeTerminal::default();
    let mut browser = UnavailableBrowserOpener;
    for action in [
        LiveTerminalAction::MoveTabNext,
        LiveTerminalAction::MoveTabPrevious,
    ] {
        assert!(intercept_live_terminal_control(
            &Key::Live(action),
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &mut browser,
            &mut pending_targets,
            20,
            80,
            0,
            0,
        ));
    }
    assert!(!crate::presentation::select_director_tab(
        &Key::Char('x'),
        &mut ui,
        &mut runtime,
    ));
    assert!(!crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::OpenPullRequests),
        &mut ui,
        &mut runtime,
    ));
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
    ));
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::PreviousTab),
        &mut ui,
        &mut runtime,
    ));
    assert!(crate::presentation::select_director_tab(
        &Key::Down,
        &mut ui,
        &mut runtime,
    ));
    assert!(crate::presentation::select_director_tab(
        &Key::Up,
        &mut ui,
        &mut runtime,
    ));
    assert!(mutations.lock().unwrap().iter().any(|mutation| matches!(
        mutation,
        AgentTabIntentMutation::Select {
            session_id: None,
            ..
        }
    )));
}

#[test]
fn director_projection_covers_picker_empty_and_launching_states() {
    let workspace = WorkspaceId::new();
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude, DefaultModel::Agy]),
        DefaultModel::Agy,
    );
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    assert_eq!(
        crate::presentation::director_drawer_projection(&ui, &runtime, None).new,
        crate::presentation::DirectorNewProjection::Choosing {
            candidates: vec!["claude".to_owned(), "agy".to_owned()],
            selected: 1,
        }
    );

    let _ = runtime.handle_key(Key::Escape);
    runtime.set_agent_models(AvailableModels::default(), DefaultModel::OpenAi);
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    assert_eq!(
        crate::presentation::director_drawer_projection(&ui, &runtime, None).new,
        crate::presentation::DirectorNewProjection::Empty
    );

    let _ = runtime.handle_key(Key::Escape);
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude]),
        DefaultModel::Claude,
    );
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    let effects = runtime.handle_key(Key::Enter);
    assert!(matches!(effects.as_slice(), [Effect::LaunchAgent { .. }]));
    assert_eq!(
        crate::presentation::director_drawer_projection(&ui, &runtime, None).new,
        crate::presentation::DirectorNewProjection::Launching
    );
}

#[test]
fn director_tab_cycle_fails_closed_when_intent_cannot_commit() {
    let workspace = WorkspaceId::new();
    let first = scoped_terminal_ref(workspace, None);
    let second = scoped_terminal_ref(workspace, None);
    let first_continuation = AgentContinuationRef::new();
    let second_continuation = AgentContinuationRef::new();
    let mut intent = AgentTabIntent::empty(workspace);
    for (continuation, terminal, select) in [
        (first_continuation, first.clone(), true),
        (second_continuation, second.clone(), false),
    ] {
        intent.apply(AgentTabIntentMutation::Upsert {
            session_id: None,
            continuation,
            terminal,
            select,
        });
    }
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort))
        .with_agent_context(workspace, Vec::new(), Box::new(UnavailableAgentCommandPort))
        .with_agent_tab_intent(
            workspace,
            BTreeSet::new(),
            Box::new(FailingIntentPort {
                state: Arc::new(Mutex::new(intent)),
                error: AgentTabIntentError::Unavailable,
                attempts: Arc::new(AtomicUsize::new(0)),
            }),
        );
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![crate::presentation::PaneRestoreTarget {
            target: Target::Root(workspace),
            panes: vec![
                LivePane {
                    terminal: first.clone(),
                    kind: PaneKind::Agent,
                },
                LivePane {
                    terminal: second,
                    kind: PaneKind::Agent,
                },
            ],
            selected: Some(first.clone()),
            selected_interrupted: None,
            interrupted: Vec::new(),
        }],
    ));
    assert!(!crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
    ));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
    ));
    assert_eq!(runtime.focused_terminal(), Some(first));
    assert_eq!(
        runtime
            .state()
            .notice()
            .map(|notice| notice.message.as_str()),
        Some(AgentTabIntentError::Unavailable.safe_message())
    );
}

#[test]
fn director_pointer_uses_the_drawer_viewport() {
    let workspace = WorkspaceId::new();
    let terminal = scoped_terminal_ref(workspace, None);
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort)).with_agent_context(
        workspace,
        Vec::new(),
        Box::new(ScriptedAgentPort {
            terminal: terminal.clone(),
            subscription: 919,
            replay: b"drawer output".to_vec(),
            poll_error: None,
            detaches: Arc::new(Mutex::new(Vec::new())),
        }),
    );
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![crate::presentation::PaneRestoreTarget {
            target: Target::Root(workspace),
            panes: vec![LivePane {
                terminal: terminal.clone(),
                kind: PaneKind::Agent,
            }],
            selected: Some(terminal.clone()),
            selected_interrupted: None,
            interrupted: Vec::new(),
        }],
    ));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.handle_key(Key::Enter);
    ui.start_terminal_session(
        terminal,
        foreground_terminal_geometry(
            20,
            80,
            true,
            false,
            false,
            Some(WorkspaceDrawerFocus::Director),
        ),
    );
    let mut controls = LiveTerminalControls::default();
    let mut term = FakeTerminal::default();
    let mut browser = RecordingBrowser::default();

    assert!(handle_terminal_pointer(
        &ui,
        &runtime,
        &mut controls,
        &mut term,
        &mut browser,
        20,
        80,
        1,
        0,
        PointerEvent {
            kind: PointerKind::Down,
            column: 26,
            row: 5,
        },
    ));
}

#[test]
#[allow(clippy::too_many_lines)] // The production route matrix intentionally names every input vocabulary variant.
fn production_route_makes_director_picker_the_exclusive_foreground_owner() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let root_agent = scoped_terminal_ref(workspace, None);
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let view = WorkspaceView::with_runtime_ids(ws("demo"), state("demo"), vec![session]);
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort)).with_agent_context(
        workspace,
        vec![session],
        Box::new(RestoreInventoryPort {
            entries: vec![TerminalInventoryEntry {
                terminal: root_agent,
                kind: TerminalKind::Agent,
                live: true,
            }],
            fail: false,
            inputs: Arc::clone(&inputs),
        }),
    );
    let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude, DefaultModel::OpenAi]),
        DefaultModel::Claude,
    );
    restore_open_panes(&mut ui, &mut runtime, terminal_geometry(20, 80));
    let mut controls = LiveTerminalControls::default();
    let mut term = FakeTerminal::default();
    let open_picker = Key::Live(LiveTerminalAction::DirectorNew);
    assert_eq!(runtime.handle_key(open_picker), [] as [Effect; 0]);

    let inert_inputs = vec![
        Key::Live(LiveTerminalAction::Switch),
        Key::Live(LiveTerminalAction::OpenCloseupModal),
        Key::Live(LiveTerminalAction::NextTab),
        Key::Live(LiveTerminalAction::PreviousTab),
        Key::Live(LiveTerminalAction::MoveTabNext),
        Key::Live(LiveTerminalAction::MoveTabPrevious),
        Key::Live(LiveTerminalAction::Agent),
        Key::Live(LiveTerminalAction::DirectorNew),
        Key::Live(LiveTerminalAction::CloseTab),
        Key::Live(LiveTerminalAction::ResumeTab),
        Key::Live(LiveTerminalAction::QuitConfirmation),
        Key::Live(LiveTerminalAction::ScrollUp),
        Key::Live(LiveTerminalAction::ScrollDown),
        Key::Passthrough(b"raw".to_vec()),
        Key::Paste("paste".to_owned()),
        Key::TerminalCopy {
            fallback: b"copy".to_vec(),
        },
        Key::Pointer(PointerEvent {
            kind: PointerKind::Down,
            column: 40,
            row: 5,
        }),
        Key::Pointer(PointerEvent {
            kind: PointerKind::Drag,
            column: 41,
            row: 5,
        }),
        Key::Pointer(PointerEvent {
            kind: PointerKind::Up,
            column: 41,
            row: 5,
        }),
        Key::Left,
        Key::Right,
        Key::Home,
        Key::End,
        Key::Delete,
        Key::LineStart,
        Key::LineEnd,
        Key::SelectLeft,
        Key::SelectRight,
        Key::SelectHome,
        Key::SelectEnd,
        Key::Backspace,
        Key::Tab,
        Key::CtrlQ,
        Key::CtrlD,
        Key::Char('x'),
        Key::Click { column: 1, row: 1 },
    ];
    let pane_before = runtime.active_pane().clone();
    for key in &inert_inputs {
        assert_eq!(
            route_workspace_input_before_reducer(
                &mut ui,
                &mut runtime,
                &mut controls,
                &mut term,
                key,
            ),
            WorkspaceInputRoute::Drawer(Vec::new()),
            "picker did not own {key:?}"
        );
    }
    assert_eq!(runtime.active_pane(), &pane_before);
    assert!(inputs.lock().unwrap().is_empty());

    // Runtime-only wakeups cross the owner gate. Backend events are drained
    // before this seam by the production loop; Resize/Other are its terminal
    // wake vocabulary and likewise stay downstream.
    for key in [Key::Resize, Key::Other] {
        assert_eq!(
            route_workspace_input_before_reducer(
                &mut ui,
                &mut runtime,
                &mut controls,
                &mut term,
                &key,
            ),
            WorkspaceInputRoute::Unhandled,
        );
    }

    // Ctrl-C cancels Choosing and returns to Organization. Enter explicitly
    // opens the selected Director Console; only that surface forwards Agent
    // PTY input.
    assert_eq!(
        route_workspace_input_before_reducer(
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &Key::Quit,
        ),
        WorkspaceInputRoute::Drawer(Vec::new()),
    );
    assert_eq!(runtime.state().director_new(), DirectorNew::Idle);
    assert_eq!(
        runtime.state().director_route(),
        DirectorRoute::Organization
    );
    assert_eq!(
        route_workspace_input_before_reducer(
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &Key::Enter,
        ),
        WorkspaceInputRoute::Drawer(Vec::new()),
    );
    assert_eq!(
        route_workspace_input_before_reducer(
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &Key::Char('z'),
        ),
        WorkspaceInputRoute::Forwarded,
    );
    assert_eq!(
        inputs
            .lock()
            .unwrap()
            .last()
            .map(|(_, bytes)| bytes.as_slice()),
        Some(b"z".as_slice())
    );
    assert_eq!(
        route_workspace_input_before_reducer(
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &Key::Enter,
        ),
        WorkspaceInputRoute::Forwarded,
    );
    assert_eq!(
        inputs
            .lock()
            .unwrap()
            .last()
            .map(|(_, bytes)| bytes.as_slice()),
        Some(b"\r".as_slice())
    );
    inputs.lock().unwrap().clear();

    // Empty has the same exclusive ownership even though it has no
    // selectable row and Enter cannot launch anything.
    runtime.set_agent_models(AvailableModels::default(), DefaultModel::Claude);
    assert_eq!(
        runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew)),
        [] as [Effect; 0]
    );
    assert_eq!(runtime.state().director_new(), DirectorNew::Empty);
    for key in inert_inputs
        .iter()
        .chain([Key::Up, Key::Down, Key::Enter].iter())
    {
        assert_eq!(
            route_workspace_input_before_reducer(
                &mut ui,
                &mut runtime,
                &mut controls,
                &mut term,
                key,
            ),
            WorkspaceInputRoute::Drawer(Vec::new()),
            "empty projection did not own {key:?}"
        );
    }
    assert!(inputs.lock().unwrap().is_empty());
    assert_eq!(
        route_workspace_input_before_reducer(
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &Key::Escape,
        ),
        WorkspaceInputRoute::Drawer(Vec::new()),
    );
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude, DefaultModel::OpenAi]),
        DefaultModel::Claude,
    );
    assert_eq!(
        runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew)),
        [] as [Effect; 0]
    );

    // Reserved picker operations remain live. Navigation stays local,
    // Enter emits exactly one launch, and launch-pending remains exclusive.
    for key in [Key::Down, Key::Up] {
        assert_eq!(
            route_workspace_input_before_reducer(
                &mut ui,
                &mut runtime,
                &mut controls,
                &mut term,
                &key,
            ),
            WorkspaceInputRoute::Drawer(Vec::new()),
        );
    }
    let WorkspaceInputRoute::Drawer(launch) = route_workspace_input_before_reducer(
        &mut ui,
        &mut runtime,
        &mut controls,
        &mut term,
        &Key::Enter,
    ) else {
        panic!("picker Enter was not owned");
    };
    assert!(matches!(
        launch.as_slice(),
        [Effect::LaunchAgent { session: None, .. }]
    ));
    assert!(runtime.state().director_launching().is_some());
    for key in &inert_inputs {
        assert_eq!(
            route_workspace_input_before_reducer(
                &mut ui,
                &mut runtime,
                &mut controls,
                &mut term,
                key,
            ),
            WorkspaceInputRoute::Drawer(Vec::new()),
            "launching projection did not own {key:?}"
        );
    }
    assert!(inputs.lock().unwrap().is_empty());

    // The Director chord still closes the foreground owner. The immediately
    // following ordinary input uses the restored downstream PTY route.
    assert_eq!(
        route_workspace_input_before_reducer(
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &Key::Live(LiveTerminalAction::Director),
        ),
        WorkspaceInputRoute::Drawer(Vec::new()),
    );
    assert!(!runtime.state().director_drawer_open());
    assert_eq!(
        route_workspace_input_before_reducer(
            &mut ui,
            &mut runtime,
            &mut controls,
            &mut term,
            &Key::Char('z'),
        ),
        WorkspaceInputRoute::Unhandled,
    );
}

#[test]
fn clicking_the_exposed_shell_focuses_it_and_keeps_copy_available_under_director() {
    let workspace = WorkspaceId::new();
    let root = Target::Root(workspace);
    let agent = scoped_terminal_ref(workspace, None);
    let shell = scoped_terminal_ref(workspace, None);
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click { column: 0, row: 0 },
            24,
            100,
        ),
        None
    );
    for (terminal, kind) in [
        (agent, PaneKind::Agent),
        (shell.clone(), PaneKind::Terminal),
    ] {
        let operation = OperationId::new();
        let _ = runtime.request_pane(root, operation, kind);
        let _ = runtime.complete_pane(root, operation, terminal);
    }
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert_eq!(
        runtime.state().workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Director)
    );

    let root_geometry = root_terminal_drawer::geometry(24, 100);
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click {
                column: 2,
                row: u16::try_from(root_geometry.top + 3).unwrap(),
            },
            24,
            100,
        ),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    assert_eq!(runtime.focused_terminal(), Some(shell.clone()));

    let mut controls = LiveTerminalControls::default();
    controls.sync_focus(Some(&shell));
    let mut selection = TerminalSelection::begin(
        vec!["shell output".to_owned()],
        TerminalPoint { row: 0, column: 0 },
    );
    selection.extend(TerminalPoint { row: 0, column: 4 });
    controls.begin_selection(selection);
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let mut term = FakeTerminal::default();
    assert!(forward_live_terminal_input(
        &mut ui,
        &runtime,
        &mut controls,
        &mut term,
        &Key::TerminalCopy {
            fallback: Vec::new(),
        },
    ));
    assert_eq!(term.copied, ["shell".to_owned()]);

    let director = director_drawer::geometry(24, 100);
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click {
                column: u16::try_from(director.left + 2).unwrap(),
                row: u16::try_from(director.top + 4).unwrap(),
            },
            24,
            100,
        ),
        Some(WorkspaceDrawerFocus::Director)
    );
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Pointer(PointerEvent {
                kind: PointerKind::Down,
                column: u16::try_from(director.left + 3).unwrap(),
                row: u16::try_from(director.top + 5).unwrap(),
            }),
            24,
            100,
        ),
        Some(WorkspaceDrawerFocus::Director)
    );
}

#[test]
fn new_form_directory_completion_uses_the_loader_and_tolerates_io_failure() {
    let keys = [Key::Char('e'), Key::Right, Key::Down]
        .into_iter()
        .chain("/tmp/al".chars().map(Key::Char))
        .chain([Key::Tab, Key::Quit])
        .collect::<Vec<_>>();

    let mut term = FakeTerminal::with_keys(&keys);
    let mut loader = FakeLoader {
        directory_entries: vec!["alpine".to_owned(), "alpha".to_owned()],
        ..FakeLoader::default()
    };
    assert_eq!(
        run(&mut term, Vec::new(), Vec::new(), now(), &mut loader).unwrap(),
        Exit::Quit
    );
    assert_eq!(loader.directory_requests, [PathBuf::from("/tmp")]);
    assert!(term.frames.iter().any(|frame| {
        crate::presentation::widgets::strip_ansi(&frame.join("\n")).contains("/tmp/alpha/")
    }));

    let mut term = FakeTerminal::with_keys(&keys);
    let mut loader = FakeLoader {
        directory_error: Some(io::ErrorKind::PermissionDenied),
        ..FakeLoader::default()
    };
    assert_eq!(
        run(&mut term, Vec::new(), Vec::new(), now(), &mut loader).unwrap(),
        Exit::Quit
    );
    assert_eq!(loader.directory_requests, [PathBuf::from("/tmp")]);
    assert!(term.frames.iter().any(|frame| {
        crate::presentation::widgets::strip_ansi(&frame.join("\n")).contains("/tmp/al")
    }));
}

#[test]
fn project_add_accepts_and_opens_an_unregistered_directory_path() {
    let mut term = FakeTerminal::with_keys(&[
        Key::Char('o'),
        Key::Enter,
        Key::Live(LiveTerminalAction::OpenWorkspace),
        Key::Tab,
        Key::Paste("/tmp/external".to_owned()),
        Key::Enter,
        Key::CtrlQ,
        Key::Char('q'),
    ]);
    term.size = Some((24, 80));
    let mut loader = FakeLoader::default();
    let mut settings = WorkspaceBindingSettingsPort::default();
    let mut factory = CountingBackendFactory::new();

    run_screen_graph_with_backend(
        &mut term,
        vec![ws("alpha")],
        Vec::new(),
        now(),
        Start::Welcome,
        &mut loader,
        &mut settings,
        &mut factory,
        AvailableAgentModels::all(),
    )
    .unwrap();

    assert_eq!(
        loader.opened,
        vec![PathBuf::from("/tmp/alpha"), PathBuf::from("/tmp/external")]
    );
    assert!(term.frames.iter().any(|frame| {
        let frame = frame.join("\n");
        frame.contains("Directory") && frame.contains("Tab registered")
    }));
}

#[test]
fn direct_welcome_recent_and_open_entries_share_the_director_drawer_shell() {
    let mut direct = FakeTerminal::with_keys(&[
        Key::Live(LiveTerminalAction::Director),
        Key::Escape,
        Key::CtrlQ,
        Key::Char('q'),
    ]);
    let mut direct_factory = FixedBackendFactory {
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
    assert_eq!(
            run_workspace_controller_with_backend(
                &mut direct,
                snapshot("direct"),
                &mut direct_factory,
            )
            .unwrap(),
            Exit::Quit
        );
    assert!(has_director_drawer(&direct.frames));

    let mut recent_term = FakeTerminal::with_keys(&[
        Key::Char('r'),
        Key::Live(LiveTerminalAction::Director),
        Key::Escape,
        Key::CtrlQ,
        Key::Char('q'),
    ]);
    run(
        &mut recent_term,
        Vec::new(),
        vec![recent("recent")],
        now(),
        &mut FakeLoader::default(),
    )
    .unwrap();
    assert!(has_director_drawer(&recent_term.frames));

    let mut open_term = FakeTerminal::with_keys(&[
        Key::Char('o'),
        Key::Enter,
        Key::Live(LiveTerminalAction::Director),
        Key::Escape,
        Key::CtrlQ,
        Key::Char('q'),
    ]);
    run(
        &mut open_term,
        vec![ws("open")],
        Vec::new(),
        now(),
        &mut FakeLoader::default(),
    )
    .unwrap();
    assert!(has_director_drawer(&open_term.frames));
}

#[test]
fn director_non_console_surfaces_do_not_expose_live_input_over_closeup_background() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude]),
        DefaultModel::Claude,
    );
    // Enter managed Closeup with a live managed agent in the background.
    let _ = runtime.handle_key(Key::Enter);
    let managed_op = OperationId::new();
    let managed_term = scoped_terminal_ref(workspace, Some(session));
    let _ = runtime.request_pane(Target::Session(session), managed_op, PaneKind::Agent);
    let _ = runtime.complete_pane(Target::Session(session), managed_op, managed_term);
    assert!(runtime.wants_live_input());

    // Open Director with a live root conversation: Organization must not
    // advertise live input even though Closeup sits behind the drawer.
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let root_op = OperationId::new();
    let root_term = scoped_terminal_ref(workspace, None);
    let _ = runtime.request_pane(Target::Root(workspace), root_op, PaneKind::Agent);
    let _ = runtime.complete_pane(Target::Root(workspace), root_op, root_term);
    assert_eq!(
        runtime.state().director_route(),
        DirectorRoute::Organization
    );
    assert!(!runtime.wants_live_input());
    assert!(!crate::presentation::drawer_agent_owns_escape(&runtime));

    // Console with Idle + not launching owns live input and Escape.
    let _ = runtime.handle_key(Key::Enter);
    assert_eq!(runtime.state().director_route(), DirectorRoute::Console);
    assert!(runtime.wants_live_input());
    assert!(crate::presentation::drawer_agent_owns_escape(&runtime));

    // Opening New Conversation (Choosing) or Launching over Console revokes
    // live input until the launch completes or is cancelled.
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    assert!(!runtime.wants_live_input());
    let effects = runtime.handle_key(Key::Enter);
    let [Effect::LaunchAgent { operation_id, .. }] = effects.as_slice() else {
        panic!("expected LaunchAgent");
    };
    assert_eq!(runtime.state().director_launching(), Some(*operation_id));
    assert!(!runtime.wants_live_input());

    let _ = runtime.apply_event(AppEvent::DirectorLaunchFinished {
        operation: *operation_id,
        succeeded: false,
    });
    assert!(runtime.wants_live_input());
}

#[test]
fn narrow_pointer_focus_respects_shell_in_front_and_outside_shell_returns_none() {
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    let shell_geometry = root_terminal_drawer::geometry_for_mode(24, 75, 75, false);
    // Click above the Shell drawer (same column, outside vertical bounds) must
    // return None rather than focusing Shell.
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click {
                column: 5,
                row: u16::try_from(shell_geometry.top.saturating_sub(2)).unwrap(),
            },
            24,
            75,
        ),
        None
    );

    // Open Director at narrow width (full-width), then focus Shell in front.
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Terminal,
    ));
    assert!(director_drawer::geometry(24, 75).full_width);
    // Clicking inside the visible lower Shell keeps Terminal focus.
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click {
                column: 5,
                row: u16::try_from(shell_geometry.top + 2).unwrap(),
            },
            24,
            75,
        ),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    // Clicking the visible upper band of full-width Director moves focus back to Director.
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click {
                column: 5,
                row: u16::try_from(shell_geometry.top.saturating_sub(2)).unwrap(),
            },
            24,
            75,
        ),
        Some(WorkspaceDrawerFocus::Director)
    );
    // Now full-width Director covers Shell; clicking the occluded Shell row stays on Director.
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click {
                column: 5,
                row: u16::try_from(shell_geometry.top + 2).unwrap(),
            },
            24,
            75,
        ),
        Some(WorkspaceDrawerFocus::Director)
    );
}

#[test]
fn director_tab_reorder_skips_root_shell_tabs_and_works_while_shell_drawer_is_open() {
    let (mut ui, mut runtime, first) = launch_fixture(None);
    let workspace = first.workspace_id;
    let root = Target::Root(workspace);
    let shell_op = OperationId::new();
    let shell = scoped_terminal_ref(workspace, None);
    let _ = runtime.request_pane(root, shell_op, PaneKind::Terminal);
    let _ = runtime.complete_pane(root, shell_op, shell);

    let second_op = start_conversation(&mut runtime);
    let second_admission = new_conversation(&first);
    let second = second_admission.terminal.clone();
    finish_conversation(&mut ui, &mut runtime, second_op, Ok(second_admission));
    assert_eq!(runtime.director_terminal(), Some(second.clone()));

    let first_cont = ui.agent_continuation_for(&first).unwrap();
    let second_cont = ui.agent_continuation_for(&second).unwrap();
    let order = |ui: &WorkspaceIoRuntime| {
        ui.agent_tab_intent.as_ref().unwrap().state.targets[0]
            .tabs
            .iter()
            .map(|tab| tab.continuation)
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&ui), vec![first_cont, second_cont]);

    let mut controls = LiveTerminalControls::default();
    let mut term = FakeTerminal::default();
    let mut browser = UnavailableBrowserOpener;
    let mut pending = std::collections::HashMap::new();

    // Even with a closed root Shell tab between/beside the two conversations,
    // a single Ctrl-O } immediately swaps the Director conversation order.
    assert!(intercept_live_terminal_control(
        &Key::Live(LiveTerminalAction::MoveTabNext),
        &mut ui,
        &mut runtime,
        &mut controls,
        &mut term,
        &mut browser,
        &mut pending,
        24,
        120,
        0,
        0,
    ));
    assert_eq!(order(&ui), vec![second_cont, first_cont]);

    // Open Shell drawer beside Director, then refocus Director: Ctrl-O { must
    // still reorder Director conversations while Shell is open unfocused.
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Director,
    ));
    assert!(runtime.state().root_terminal_drawer_open());
    assert!(intercept_live_terminal_control(
        &Key::Live(LiveTerminalAction::MoveTabPrevious),
        &mut ui,
        &mut runtime,
        &mut controls,
        &mut term,
        &mut browser,
        &mut pending,
        24,
        120,
        0,
        0,
    ));
    assert_eq!(order(&ui), vec![first_cont, second_cont]);

    // When Shell itself has focus, MoveTabNext is inert on Director intent.
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Terminal,
    ));
    assert!(intercept_live_terminal_control(
        &Key::Live(LiveTerminalAction::MoveTabNext),
        &mut ui,
        &mut runtime,
        &mut controls,
        &mut term,
        &mut browser,
        &mut pending,
        24,
        120,
        0,
        0,
    ));
    assert_eq!(order(&ui), vec![first_cont, second_cont]);
}

#[test]
fn occluded_shell_tab_and_new_button_clicks_respect_focus_and_overlay_guards() {
    let workspace = WorkspaceId::new();
    let root = Target::Root(workspace);
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let mut seed_live = |kind| {
        let op = OperationId::new();
        let term = scoped_terminal_ref(workspace, None);
        let _ = runtime.request_pane(root, op, kind);
        let _ = runtime.complete_pane(root, op, term.clone());
        term
    };
    let _agent = seed_live(PaneKind::Agent);
    let shell_one = seed_live(PaneKind::Terminal);
    let shell_two = seed_live(PaneKind::Terminal);

    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    let _ = runtime.select_tab_selection(TabSelection::Live(shell_two.clone()));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    // Director is focused at narrow width (full-width occluding Shell).
    let shell_geom = root_terminal_drawer::geometry_for_mode(24, 75, 75, false);
    let occluded_tab_click = Key::Click {
        column: 4,
        row: u16::try_from(shell_geom.top + 2).unwrap(),
    };
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let mut controls = LiveTerminalControls::default();
    let mut term = FakeTerminal::default();
    let mut browser = UnavailableBrowserOpener;
    let mut pending = std::collections::HashMap::new();
    let mut intercept = |runtime: &mut WorkspaceRuntime| {
        intercept_live_terminal_control(
            &occluded_tab_click,
            &mut ui,
            runtime,
            &mut controls,
            &mut term,
            &mut browser,
            &mut pending,
            24,
            75,
            0,
            0,
        )
    };
    // On Organization (not live), clicking occluded Shell tab coordinates must not be intercepted.
    assert!(!intercept(&mut runtime));
    // Switching back to Shell confirms Terminal 2 stayed selected; now clicking Terminal 1 works.
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Terminal,
    ));
    assert_eq!(runtime.focused_terminal(), Some(shell_two));
    assert!(intercept(&mut runtime));
    assert_eq!(runtime.focused_terminal(), Some(shell_one));

    // `is_director_new_pointer` is true only when Director is open, focused, and unobscured.
    let drawer = director_drawer::geometry(24, 100);
    let new_click = Key::Click {
        column: u16::try_from(drawer.left + drawer.width - 4).unwrap(),
        row: u16::try_from(drawer.top + 2).unwrap(),
    };
    assert!(!crate::presentation::is_director_new_pointer(
        &new_click, &runtime, 24, 100
    ));
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Director,
    ));
    assert!(crate::presentation::is_director_new_pointer(
        &new_click, &runtime, 24, 100
    ));
    // An async overlay above the drawers disables both Shell tab and Director New clicks.
    let _ = runtime.apply_event(AppEvent::AgentLaunchFailed(
        crate::usecase::application::controller::Notice::new("launch failed"),
    ));
    assert!(runtime.state().overlay().is_some());
    assert!(!crate::presentation::is_director_new_pointer(
        &new_click, &runtime, 24, 100
    ));
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Terminal,
    ));
    assert!(!intercept(&mut runtime));
    let _ = runtime.apply_event(AppEvent::Key(AppKey::Escape));
    assert!(runtime.state().overlay().is_none());
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Director,
    ));
    // Closing Director disables New pointer interception.
    let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleDirectorDrawer));
    assert!(!crate::presentation::is_director_new_pointer(
        &new_click, &runtime, 24, 100
    ));
}

#[test]
fn director_tab_selection_and_organization_projection_cover_live_pending_and_console_guards() {
    let (mut ui, mut runtime, first) = launch_fixture(None);
    let workspace = first.workspace_id;
    let first_cont = ui.agent_continuation_for(&first).unwrap();

    // Seed a session owned by the live Director conversation and verify
    // `director_drawer_projection` projects it under the Live selection.
    let session = SessionId::new();
    let mut workspace_state = state("demo");
    workspace_state.sessions.truncate(1);
    workspace_state.sessions[0].name = "owned-worker".into();
    ui.workspace = WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, vec![session]);
    ui.workspace
        .set_session_roles(std::collections::BTreeMap::from([(
            session,
            crate::usecase::application::controller::SessionRoleProjection {
                role_id: Some(usagi_core::domain::role::RoleId::new("worker").unwrap()),
                role_summary: None,
                parent_session_id: None,
                creator_continuation: Some(first_cont),
                director_continuation: Some(first_cont),
                agent_status: Some(usagi_core::domain::agent::AgentStatus::Running),
                agent_phase: None,
            },
        )]));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let live_projection = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert_eq!(live_projection.organization.len(), 2);
    assert_eq!(live_projection.organization[0].status, "active");
    assert!(
        live_projection.organization[1]
            .label
            .contains("owned-worker")
    );

    // Selecting a Pending root Agent tab projects `"starting"` status on the root row.
    let pending_op = OperationId::new();
    let _ = runtime.request_pane(Target::Root(workspace), pending_op, PaneKind::Agent);
    let _ = runtime.select_tab_selection(TabSelection::Pending(pending_op));
    let pending_projection = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    assert_eq!(pending_projection.organization[0].status, "starting");

    // In Console route, Up/Down are unhandled by `select_director_tab_and_activate`;
    // while Choosing or Launching, NextTab is handled without changing selection.
    let _ = runtime.select_tab_selection(TabSelection::Live(first.clone()));
    let _ = runtime.handle_key(Key::Enter);
    assert_eq!(runtime.state().director_route(), DirectorRoute::Console);
    let mut pending_targets = std::collections::HashMap::new();
    assert!(!crate::presentation::select_director_tab_and_activate(
        &Key::Down,
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    assert!(!crate::presentation::select_director_tab_and_activate(
        &Key::Up,
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    assert!(crate::presentation::select_director_tab_and_activate(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    assert_eq!(
        runtime.director_selection(),
        Some(TabSelection::Live(first.clone()))
    );
    let _ = runtime.handle_key(Key::Enter);
    assert!(runtime.state().director_launching().is_some());
    assert!(crate::presentation::select_director_tab_and_activate(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    assert_eq!(
        runtime.director_selection(),
        Some(TabSelection::Live(first))
    );
}

#[test]
fn full_height_shell_occludes_covered_drawer_header_buttons_only() {
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleRootTerminalFullHeight));
    assert!(runtime.state().director_drawer_open());
    assert!(runtime.state().root_terminal_drawer_open());
    assert!(runtime.state().root_terminal_full_height());

    // At narrow width (75x24), full-height Shell paints across all of row 0,
    // covering both [ Shell ] and [ Director ]; clicks on those occluded cells
    // must not toggle either drawer.
    let narrow_home = HomeProjection::from_state(runtime.state(), "demo", &[]);
    let narrow_director_col = (0..75)
        .find(|col| {
            crate::presentation::home_header_action_at(75, &narrow_home, *col, 0)
                == Some(crate::presentation::HomeHeaderAction::Director)
        })
        .expect("narrow header exposes Director");
    let narrow_shell_col = (0..75)
        .find(|col| {
            crate::presentation::home_header_action_at(75, &narrow_home, *col, 0)
                == Some(crate::presentation::HomeHeaderAction::RootTerminal)
        })
        .expect("narrow header exposes Shell");
    for key in [
        Key::Click {
            column: narrow_director_col,
            row: 0,
        },
        Key::Pointer(PointerEvent {
            kind: PointerKind::Down,
            column: narrow_director_col,
            row: 0,
        }),
        Key::Click {
            column: narrow_shell_col,
            row: 0,
        },
    ] {
        assert_eq!(
            apply_drawer_header_while_director_open(&mut runtime, &key, 24, 75, &narrow_home),
            None
        );
    }
    assert!(runtime.state().director_drawer_open());
    assert!(runtime.state().root_terminal_drawer_open());

    // At wide width (100x24), full-height Shell only covers columns 0..40, so
    // the visible [ Director ] button on the right remains clickable.
    let wide_home = HomeProjection::from_state(runtime.state(), "demo", &[]);
    let wide_director_col = (0..100)
        .find(|col| {
            crate::presentation::home_header_action_at(100, &wide_home, *col, 0)
                == Some(crate::presentation::HomeHeaderAction::Director)
        })
        .expect("wide header exposes Director");
    assert_eq!(
        apply_drawer_header_while_director_open(
            &mut runtime,
            &Key::Click {
                column: wide_director_col,
                row: 0,
            },
            24,
            100,
            &wide_home,
        ),
        Some(Vec::new())
    );
    assert!(!runtime.state().director_drawer_open());

    // Exiting full-height restores narrow-width [ Director ] header clicks.
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert!(!runtime.state().root_terminal_full_height());
    let unzoomed_narrow = HomeProjection::from_state(runtime.state(), "demo", &[]);
    assert_eq!(
        apply_drawer_header_while_director_open(
            &mut runtime,
            &Key::Click {
                column: narrow_director_col,
                row: 0,
            },
            24,
            75,
            &unzoomed_narrow,
        ),
        Some(Vec::new())
    );
    assert!(!runtime.state().director_drawer_open());
}

#[test]
fn full_height_shell_breakpoint_and_drawer_focus_boundary_match_geometry() {
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleRootTerminalFullHeight));

    // Width 79 is the widest full-width breakpoint (56 + 24 - 1): full-height Shell
    // covers all 79 columns, so [ Director ] is occluded.
    let home_79 = HomeProjection::from_state(runtime.state(), "demo", &[]);
    let dir_col_79 = (0..79)
        .find(|col| {
            crate::presentation::home_header_action_at(79, &home_79, *col, 0)
                == Some(crate::presentation::HomeHeaderAction::Director)
        })
        .expect("width 79 exposes Director");
    assert_eq!(
        apply_drawer_header_while_director_open(
            &mut runtime,
            &Key::Click {
                column: dir_col_79,
                row: 0,
            },
            24,
            79,
            &home_79,
        ),
        None
    );

    // Width 80 crosses into side-by-side layout (Shell occupies 0..24, Director 24..80):
    // pointer hit-testing splits cleanly at the 1-cell boundary (col 23 vs col 24),
    // and [ Director ] header clicks succeed on both Click and Pointer::Down.
    let boundary = u16::try_from(
        crate::presentation::views::workspace::root_terminal_available_width(24, 80, true),
    )
    .expect("fits in u16");
    assert_eq!(boundary, 24);
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click {
                column: boundary - 1,
                row: 5,
            },
            24,
            80,
        ),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    assert_eq!(
        focus_workspace_drawer_from_pointer(
            &mut runtime,
            &Key::Click {
                column: boundary,
                row: 5,
            },
            24,
            80,
        ),
        Some(WorkspaceDrawerFocus::Director)
    );

    let home_80 = HomeProjection::from_state(runtime.state(), "demo", &[]);
    let dir_col_80 = (0..80)
        .find(|col| {
            crate::presentation::home_header_action_at(80, &home_80, *col, 0)
                == Some(crate::presentation::HomeHeaderAction::Director)
        })
        .expect("width 80 exposes Director");
    assert_eq!(
        apply_drawer_header_while_director_open(
            &mut runtime,
            &Key::Pointer(PointerEvent {
                kind: PointerKind::Down,
                column: dir_col_80,
                row: 0,
            }),
            24,
            80,
            &home_80,
        ),
        Some(Vec::new())
    );
    assert!(!runtime.state().director_drawer_open());
}

#[test]
fn director_tab_activation_resumes_interrupted_only_on_console_selection() {
    let workspace = WorkspaceId::new();
    let first = interrupted_history(workspace, None, true);
    let second = interrupted_history(workspace, None, true);
    let (first_cont, second_cont) = (first.continuation, second.continuation);
    let mut intent = AgentTabIntent::empty(workspace);
    for (tab, select) in [(&first, true), (&second, false)] {
        intent.apply(AgentTabIntentMutation::Upsert {
            session_id: None,
            continuation: tab.continuation,
            terminal: tab.last_terminal.clone(),
            select,
        });
    }
    let durable = Arc::new(Mutex::new(intent));
    let mutations = Arc::new(Mutex::new(Vec::new()));
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort))
        .with_agent_context(workspace, Vec::new(), Box::new(UnavailableAgentCommandPort))
        .with_agent_tab_intent(
            workspace,
            BTreeSet::new(),
            Box::new(MemoryIntentPort {
                state: Arc::clone(&durable),
                mutations: Arc::clone(&mutations),
            }),
        );
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    runtime.set_agent_models(
        AvailableModels::new([DefaultModel::Claude]),
        DefaultModel::Claude,
    );
    let fence = runtime.restore_fence();
    assert!(runtime.restore_snapshot(
        fence.0,
        fence.1,
        vec![crate::presentation::PaneRestoreTarget {
            target: Target::Root(workspace),
            panes: Vec::new(),
            selected: None,
            selected_interrupted: Some(first_cont),
            interrupted: vec![first, second],
        }],
    ));

    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert_eq!(
        runtime.state().director_route(),
        DirectorRoute::Organization
    );
    let mut pending_targets = std::collections::HashMap::new();
    // Selecting another interrupted conversation on Organization stays read-only.
    assert!(crate::presentation::select_director_tab_and_activate(
        &Key::Down,
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    assert_eq!(
        runtime.director_selection(),
        Some(TabSelection::Interrupted(second_cont))
    );
    assert!(pending_targets.is_empty());

    // Enter Console on the interrupted tab: non-selection keys (Unhandled / Handled)
    // must not trigger resume either.
    let _ = runtime.handle_key(Key::Enter);
    assert_eq!(runtime.state().director_route(), DirectorRoute::Console);
    assert!(!crate::presentation::select_director_tab_and_activate(
        &Key::Char('x'),
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    assert!(pending_targets.is_empty());

    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    assert!(crate::presentation::select_director_tab_and_activate(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    assert!(pending_targets.is_empty());
    let _ = runtime.handle_key(Key::Escape);

    // Explicit tab switch inside Console activates the newly selected interrupted tab.
    assert!(crate::presentation::select_director_tab_and_activate(
        &Key::Live(LiveTerminalAction::PreviousTab),
        &mut ui,
        &mut runtime,
        &mut pending_targets,
    ));
    assert_eq!(
        runtime.director_selection(),
        Some(TabSelection::Interrupted(first_cont))
    );
    assert_eq!(pending_targets.len(), 1);
}

#[test]
fn narrow_focused_director_keeps_row_zero_header_visible_and_clickable_over_full_height_shell() {
    let workspace = WorkspaceId::new();
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleRootTerminalFullHeight));
    // Focus Director on top at narrow width (75x24) while full-height Shell stays open behind it.
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Director,
    ));
    let narrow_home = HomeProjection::from_state(runtime.state(), "demo", &[]);
    assert!(narrow_home.director_drawer().is_some());
    let frame = crate::presentation::views::workspace::render_home(24, 75, &narrow_home);
    let row0 = widgets::strip_ansi(&frame[0]);
    assert!(
        row0.contains("Director") && row0.contains("Shell"),
        "narrow focused Director must preserve row 0 header buttons instead of letting hidden full-height Shell overwrite row 0: {row0}"
    );
    let director_col = (0..75)
        .find(|col| {
            crate::presentation::home_header_action_at(75, &narrow_home, *col, 0)
                == Some(crate::presentation::HomeHeaderAction::Director)
        })
        .expect("narrow header exposes Director");
    assert_eq!(
        apply_drawer_header_while_director_open(
            &mut runtime,
            &Key::Click {
                column: director_col,
                row: 0,
            },
            24,
            75,
            &narrow_home,
        ),
        Some(Vec::new())
    );
    assert!(!runtime.state().director_drawer_open());
}

#[test]
fn launching_director_new_pointer_covers_starting_badge_while_click_stays_inert() {
    let (_, mut runtime, _) = launch_fixture(None);
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let _ = start_conversation(&mut runtime);
    assert!(runtime.state().director_launching().is_some());

    let drawer = director_drawer::geometry(24, 100);
    let row = u16::try_from(drawer.top + 2).unwrap();
    let right = drawer.left + drawer.width - 2;
    let starting_left = right - widgets::display_width("[ Starting… ]");
    let starting_col = u16::try_from(starting_left).unwrap();
    let click = Key::Click {
        column: starting_col,
        row,
    };
    assert!(crate::presentation::is_director_new_pointer(
        &click, &runtime, 24, 100
    ));
    assert!(!crate::presentation::is_director_new_click(
        &click, &runtime, 24, 100
    ));
    assert_eq!(
        crate::presentation::open_director_from_new_button(&mut runtime, &click, 24, 100),
        None
    );
}

#[test]
#[allow(clippy::too_many_lines)] // Verifies every input guard (non-pointer, root row, unfocused, Console, Choosing, Overlay, Launching, closed) and successful Closeup jump in one scenario.
fn clicking_child_session_in_organization_visits_session_and_respects_all_guards() {
    let (mut ui, mut runtime, first) = launch_fixture(None);
    let first_cont = ui.agent_continuation_for(&first).unwrap();
    let child_id = SessionId::new();
    let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::Sessions(vec![child_id])));
    let mut workspace_state = state("demo");
    workspace_state.sessions.truncate(1);
    workspace_state.sessions[0].name = "clickable-worker".into();
    ui.workspace = WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, vec![child_id]);
    ui.workspace.set_session_roles(BTreeMap::from([(
        child_id,
        crate::usecase::application::controller::SessionRoleProjection {
            role_id: Some(usagi_core::domain::role::RoleId::new("worker").unwrap()),
            role_summary: None,
            parent_session_id: None,
            creator_continuation: Some(first_cont),
            director_continuation: Some(first_cont),
            agent_status: Some(usagi_core::domain::agent::AgentStatus::Running),
            agent_phase: None,
        },
    )]));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let projection = crate::presentation::director_drawer_projection(&ui, &runtime, None);
    let frame = director_drawer::render_over(24, 100, &[], &projection);
    let plain: Vec<String> = frame.iter().map(|line| widgets::strip_ansi(line)).collect();
    let drawer = director_drawer::geometry(24, 100);
    let col = u16::try_from(drawer.left + 4).unwrap();
    let child_row = u16::try_from(
        plain
            .iter()
            .position(|line| line.contains("clickable-worker"))
            .expect("child row rendered"),
    )
    .unwrap();
    let director_row = u16::try_from(
        plain
            .iter()
            .position(|line| line.contains("Director") && line.contains("active"))
            .expect("director row rendered"),
    )
    .unwrap();

    // Non-pointer key & clicking root Director row do nothing.
    assert_eq!(
        crate::presentation::open_director_organization_session(
            &mut runtime,
            &Key::Char('x'),
            24,
            100,
            &projection,
        ),
        None
    );
    assert_eq!(
        crate::presentation::open_director_organization_session(
            &mut runtime,
            &Key::Click {
                column: col,
                row: director_row,
            },
            24,
            100,
            &projection,
        ),
        None
    );

    // Clicking while unfocused, in Console, in Choosing, or under Overlay does nothing.
    let child_click = Key::Click {
        column: col,
        row: child_row,
    };
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
    assert_eq!(
        runtime.state().workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    assert_eq!(
        crate::presentation::open_director_organization_session(
            &mut runtime,
            &child_click,
            24,
            100,
            &projection,
        ),
        None
    );
    let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
        WorkspaceDrawerFocus::Director,
    ));
    let _ = runtime.handle_key(Key::Enter);
    assert_eq!(
        crate::presentation::open_director_organization_session(
            &mut runtime,
            &child_click,
            24,
            100,
            &projection,
        ),
        None
    );
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorBack));
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
    assert_eq!(
        crate::presentation::open_director_organization_session(
            &mut runtime,
            &child_click,
            24,
            100,
            &projection,
        ),
        None
    );
    let _ = runtime.handle_key(Key::Escape);
    let _ = runtime.apply_event(AppEvent::AgentLaunchFailed(
        crate::usecase::application::controller::Notice::new("blocked"),
    ));
    assert_eq!(
        crate::presentation::open_director_organization_session(
            &mut runtime,
            &child_click,
            24,
            100,
            &projection,
        ),
        None
    );
    let _ = runtime.apply_event(AppEvent::Key(AppKey::Escape));

    // Clicking while launching or with Director closed does nothing.
    let op = start_conversation(&mut runtime);
    assert_eq!(
        crate::presentation::open_director_organization_session(
            &mut runtime,
            &child_click,
            24,
            100,
            &projection,
        ),
        None
    );
    complete_director_launch(&mut runtime, Target::Root(first.workspace_id), op, false);

    // Clicking the child session row in Organization enters Closeup for that session and closes Director + Shell.
    let _effects = crate::presentation::open_director_organization_session(
        &mut runtime,
        &child_click,
        24,
        100,
        &projection,
    )
    .expect("child click should visit session");
    assert!(!runtime.state().director_drawer_open());
    assert!(!runtime.state().root_terminal_drawer_open());
    assert_eq!(runtime.state().active(), Some(child_id));
    assert_eq!(
        runtime.state().route(),
        Route::Home(crate::usecase::application::controller::HomeMode::Closeup)
    );
    // Once Director is closed, clicking the old coordinates is ignored.
    assert_eq!(
        crate::presentation::open_director_organization_session(
            &mut runtime,
            &child_click,
            24,
            100,
            &projection,
        ),
        None
    );
    // Re-opening only Director (Shell closed) and clicking the child row still visits cleanly.
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    assert!(!runtime.state().root_terminal_drawer_open());
    let _effects = crate::presentation::open_director_organization_session(
        &mut runtime,
        &child_click,
        24,
        100,
        &projection,
    )
    .expect("child click without Shell open should also visit session");
    assert!(!runtime.state().director_drawer_open());
    assert_eq!(runtime.state().active(), Some(child_id));
}

#[test]
fn director_organization_terminates_on_parent_cycle_and_complete_launch_ignores_sessions() {
    use crate::usecase::application::controller::SessionRoleProjection;
    let director = AgentContinuationRef::new();
    let other_director = AgentContinuationRef::new();
    let id_a = SessionId::new();
    let id_b = SessionId::new();
    let id_other = SessionId::new();
    let mut workspace_state = state("demo");
    let template = workspace_state.sessions[0].clone();
    workspace_state.sessions = ["cycle-a", "cycle-b", "other"]
        .into_iter()
        .map(|name| SessionRecord {
            name: name.into(),
            ..template.clone()
        })
        .collect();
    let mut view =
        WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, vec![id_a, id_b, id_other]);
    let role = |parent_session_id, director_continuation| SessionRoleProjection {
        creator_continuation: None,
        director_continuation: Some(director_continuation),
        parent_session_id,
        role_id: None,
        role_summary: None,
        agent_status: None,
        agent_phase: None,
    };
    view.set_session_roles(BTreeMap::from([
        (id_a, role(Some(id_b), director)),
        (id_b, role(Some(id_a), director)),
        (id_other, role(None, other_director)),
    ]));
    let ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let rows = director_organization(&ui, Some(director));
    assert_eq!(rows.len(), 3);
    assert!(rows[1].label.contains("cycle-a"));
    assert!(rows[2].label.contains("cycle-b"));
    assert_eq!(rows[1].session_id, Some(id_a));
    assert_eq!(rows[2].session_id, Some(id_b));

    // `complete_director_launch` ignores non-root session targets.
    let (_, mut runtime, _) = launch_fixture(None);
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let op = start_conversation(&mut runtime);
    complete_director_launch(&mut runtime, Target::Session(id_a), op, true);
    assert_eq!(runtime.state().director_launching(), Some(op));
    assert_eq!(
        runtime.state().director_route(),
        DirectorRoute::Organization
    );
}

#[test]
fn director_three_tab_navigation_wraps_in_both_directions() {
    let workspace = WorkspaceId::new();
    let tabs = [
        scoped_terminal_ref(workspace, None),
        scoped_terminal_ref(workspace, None),
        scoped_terminal_ref(workspace, None),
    ];
    let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
    for tab in &tabs {
        let op = OperationId::new();
        let _ = runtime.request_pane(Target::Root(workspace), op, PaneKind::Agent);
        let _ = runtime.complete_pane(Target::Root(workspace), op, tab.clone());
    }
    let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
    let view = WorkspaceView::with_runtime_ids(ws("demo"), empty_state("demo"), Vec::new());
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let _ = runtime.select_tab_selection(TabSelection::Live(tabs[0].clone()));
    assert_eq!(runtime.director_terminal(), Some(tabs[0].clone()));

    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime
    ));
    assert_eq!(runtime.director_terminal(), Some(tabs[1].clone()));
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime
    ));
    assert_eq!(runtime.director_terminal(), Some(tabs[2].clone()));
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::NextTab),
        &mut ui,
        &mut runtime
    ));
    assert_eq!(runtime.director_terminal(), Some(tabs[0].clone()));
    assert!(crate::presentation::select_director_tab(
        &Key::Live(LiveTerminalAction::PreviousTab),
        &mut ui,
        &mut runtime
    ));
    assert_eq!(runtime.director_terminal(), Some(tabs[2].clone()));
}

#[test]
#[allow(clippy::too_many_lines)] // Covers root phases, delegated hierarchy, lifecycle/agent failures, deleting exclusion, human exclusion, and WorkspaceRuntime::render wiring.
fn director_header_status_aggregates_root_and_delegated_hierarchy_without_human_sessions() {
    use crate::presentation::director_header_status;
    use crate::presentation::views::workspace::DirectorHeaderStatus;
    use crate::usecase::application::controller::SessionRoleProjection;
    use usagi_core::domain::agent::AgentStatus;
    use usagi_core::domain::id::AgentRuntimeRef;
    use usagi_core::domain::session_lifecycle::{
        AgentPhase, SessionLifecycle, SessionLifecycleProjection,
    };

    let workspace = WorkspaceId::new();
    let director = AgentContinuationRef::new();
    let human_agent = AgentContinuationRef::new();
    let id_human = SessionId::new();
    let id_human_child = SessionId::new();
    let id_mgr = SessionId::new();
    let id_leaf_wait = SessionId::new();
    let id_creating = SessionId::new();
    let id_starting = SessionId::new();
    let id_phase_run = SessionId::new();
    let id_failed_lc = SessionId::new();
    let id_failed_agent = SessionId::new();
    let id_deleting = SessionId::new();
    let id_idle = SessionId::new();
    let id_idle_2 = SessionId::new();
    let id_great_grandchild = SessionId::new();
    let all_ids = vec![
        id_human,
        id_human_child,
        id_mgr,
        id_leaf_wait,
        id_creating,
        id_starting,
        id_phase_run,
        id_failed_lc,
        id_failed_agent,
        id_deleting,
        id_idle,
        id_idle_2,
        id_great_grandchild,
    ];
    let names = [
        "human",
        "human-child",
        "mgr",
        "leaf-wait",
        "creating",
        "starting",
        "phase-run",
        "failed-lc",
        "failed-agent",
        "deleting",
        "idle",
        "idle-2",
        "great-grandchild",
    ];
    let mut workspace_state = state("demo");
    let template = workspace_state.sessions[0].clone();
    workspace_state.sessions = names
        .iter()
        .map(|name| SessionRecord {
            name: (*name).to_owned(),
            ..template.clone()
        })
        .collect();
    let mut view = WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, all_ids.clone());

    let role = |parent_session_id, director_continuation, creator_continuation, agent_status| {
        SessionRoleProjection {
            creator_continuation,
            director_continuation,
            parent_session_id,
            role_id: None,
            role_summary: None,
            agent_status,
            agent_phase: None,
        }
    };
    view.set_session_roles(BTreeMap::from([
        // Human session with a Running agent must NOT be counted in Director badge.
        (id_human, role(None, None, None, Some(AgentStatus::Running))),
        // Child delegated from a human-created session (has creator_continuation + parent_session_id,
        // but NO director_continuation) must also NOT inflate the Director badge.
        (
            id_human_child,
            role(
                Some(id_human),
                None,
                Some(human_agent),
                Some(AgentStatus::Running),
            ),
        ),
        // Direct Director child (Manager) running via AgentStatus::Running.
        (
            id_mgr,
            role(None, Some(director), None, Some(AgentStatus::Running)),
        ),
        // Grandchild via parent_session_id (no direct director_continuation) waiting on input.
        (
            id_leaf_wait,
            role(Some(id_mgr), None, None, Some(AgentStatus::Idle)),
        ),
        // Great-grandchild (2nd fixed-point hop) running via AgentStatus::Running.
        (
            id_great_grandchild,
            role(Some(id_leaf_wait), None, None, Some(AgentStatus::Running)),
        ),
        // Delegated child via creator_continuation still Creating.
        (id_creating, role(None, None, Some(director), None)),
        // Direct child with AgentStatus::Starting.
        (
            id_starting,
            role(None, Some(director), None, Some(AgentStatus::Starting)),
        ),
        // Direct child running only via live TargetPhase::Running.
        (id_phase_run, role(None, Some(director), None, None)),
        // Direct child whose lifecycle is Failed.
        (
            id_failed_lc,
            role(None, Some(director), None, Some(AgentStatus::Idle)),
        ),
        // Direct child whose agent_status is Failed.
        (
            id_failed_agent,
            role(None, Some(director), None, Some(AgentStatus::Failed)),
        ),
        // Deleting child with stale Running status must be skipped.
        (
            id_deleting,
            role(None, Some(director), None, Some(AgentStatus::Running)),
        ),
        // Two idle/exited children contribute 0 (prevents +1/-1 algebraic cancellation).
        (
            id_idle,
            role(None, Some(director), None, Some(AgentStatus::Exited)),
        ),
        (
            id_idle_2,
            role(None, Some(director), None, Some(AgentStatus::Idle)),
        ),
    ]));
    view.set_session_lifecycles(BTreeMap::from([
        (
            id_creating,
            SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Creating,
                failure_stage: None,
                failure_summary: None,
            },
        ),
        (
            id_failed_lc,
            SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Failed,
                failure_stage: None,
                failure_summary: Some("worktree failed".into()),
            },
        ),
        (
            id_deleting,
            SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Deleting,
                failure_stage: None,
                failure_summary: None,
            },
        ),
    ]));
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));

    let runtime_ref = |session_id: Option<SessionId>| AgentRuntimeRef {
        agent_runtime_id: usagi_core::domain::id::AgentRuntimeId::new(),
        session_id,
        terminal: scoped_terminal_ref(workspace, session_id),
    };
    let mut runtime = WorkspaceRuntime::new(workspace, all_ids);
    let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::RuntimePhase {
        runtime: runtime_ref(Some(id_leaf_wait)),
        phase: AgentPhase::Waiting,
    }));
    let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::RuntimePhase {
        runtime: runtime_ref(Some(id_phase_run)),
        phase: AgentPhase::Running,
    }));

    // Root absent: running = mgr + great_grandchild + creating + starting + phase_run (5), waiting = leaf_wait (1), failed = failed_lc + failed_agent (2).
    assert_eq!(
        director_header_status(&ui, runtime.state()),
        DirectorHeaderStatus {
            running: 5,
            waiting: 1,
            failed: 2,
        }
    );

    ui.workspace
        .set_root_agent_phase(Some(AgentPhase::AuthFailed));
    assert_eq!(director_header_status(&ui, runtime.state()).failed, 3);
    ui.workspace.set_root_agent_phase(None);
    // Root Director Running adds 1 to running.
    let root_rt = runtime_ref(None);
    let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::RuntimePhase {
        runtime: root_rt.clone(),
        phase: AgentPhase::Running,
    }));
    assert_eq!(
        director_header_status(&ui, runtime.state()),
        DirectorHeaderStatus {
            running: 6,
            waiting: 1,
            failed: 2,
        }
    );

    // Root Director Waiting adds 1 to waiting instead of running.
    let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::RuntimePhase {
        runtime: root_rt,
        phase: AgentPhase::Waiting,
    }));
    let status = director_header_status(&ui, runtime.state());
    assert_eq!(
        status,
        DirectorHeaderStatus {
            running: 5,
            waiting: 2,
            failed: 2,
        }
    );

    // Wiring through WorkspaceRuntime::set_director_header_status renders `[ ♛ Director !4 ]` in row 0.
    runtime.set_director_header_status(status);
    assert_eq!(runtime.director_header_status(), status);
    let frame = runtime.render(24, 100, "demo", &[], None, &BTreeMap::new(), None);
    let header = widgets::strip_ansi(&frame[0]);
    assert!(
        header.contains("[ ♛ Director !4 ]"),
        "expected Director attention badge in Home header: {header}"
    );
}

#[test]
fn director_header_and_organization_reflect_daemon_snapshot_agent_phases() {
    use crate::presentation::director::{director_header_status, director_organization};
    use crate::presentation::views::workspace::DirectorHeaderStatus;
    use crate::usecase::application::controller::SessionRoleProjection;
    use usagi_core::domain::agent::AgentStatus;
    use usagi_core::domain::session_lifecycle::AgentPhase;

    let workspace = WorkspaceId::new();
    let director = AgentContinuationRef::new();
    let id_waiting = SessionId::new();
    let id_running = SessionId::new();
    let id_failed = SessionId::new();
    let all_ids = vec![id_waiting, id_running, id_failed];

    let mut workspace_state = state("demo");
    let template = workspace_state.sessions[0].clone();
    workspace_state.sessions = ["wait-child", "run-child", "fail-child"]
        .iter()
        .map(|name| SessionRecord {
            name: (*name).to_owned(),
            ..template.clone()
        })
        .collect();
    let role = |agent_status, agent_phase| SessionRoleProjection {
        director_continuation: Some(director),
        creator_continuation: None,
        role_id: None,
        role_summary: None,
        parent_session_id: None,
        agent_status,
        agent_phase,
    };
    let mut view = WorkspaceView::with_runtime_ids(ws("demo"), workspace_state, all_ids.clone());
    view.set_session_roles(BTreeMap::from([
        // Live child on permission prompt still reports AgentStatus::Running while daemon observes AgentPhase::Waiting.
        (
            id_waiting,
            role(Some(AgentStatus::Running), Some(AgentPhase::Waiting)),
        ),
        (id_running, role(None, Some(AgentPhase::Running))),
        (
            id_failed,
            role(Some(AgentStatus::Failed), Some(AgentPhase::Waiting)),
        ),
    ]));
    view.set_root_agent_phase(Some(AgentPhase::Running));
    let mut ui = io_runtime(view, Box::new(UnavailableSessionCommandPort));
    let runtime = WorkspaceRuntime::new(workspace, all_ids);

    // Zero BackendEvent::RuntimePhase events: snapshot phases alone drive both header badge and org rows.
    assert_eq!(
        director_header_status(&ui, runtime.state()),
        DirectorHeaderStatus {
            running: 2, // root(Running) + id_running(Running)
            waiting: 1, // id_waiting(Waiting overrides AgentStatus::Running)
            failed: 1,  // id_failed(Failed beats AgentPhase::Waiting)
        }
    );

    let org_rows = director_organization(&ui, Some(director));
    let statuses = org_rows
        .iter()
        .skip(1)
        .map(|row| row.status.as_str())
        .collect::<Vec<_>>();
    assert_eq!(statuses, vec!["waiting", "running", "failed"]);

    // Root transitioning to Waiting in the daemon snapshot moves root from running to waiting.
    ui.workspace.set_root_agent_phase(Some(AgentPhase::Waiting));
    assert_eq!(
        director_header_status(&ui, runtime.state()),
        DirectorHeaderStatus {
            running: 1,
            waiting: 2,
            failed: 1,
        }
    );

    // Root transitioning to Ready clears root running/waiting contribution.
    ui.workspace.set_root_agent_phase(Some(AgentPhase::Ready));
    assert_eq!(
        director_header_status(&ui, runtime.state()),
        DirectorHeaderStatus {
            running: 1,
            waiting: 1,
            failed: 1,
        }
    );

    // Creating/Initializing lifecycle takes precedence over AgentPhase::Waiting in both header and org tree.
    ui.workspace.set_session_lifecycles(BTreeMap::from([(
        id_waiting,
        usagi_core::domain::session_lifecycle::SessionLifecycleProjection {
            lifecycle: usagi_core::domain::session_lifecycle::SessionLifecycle::Creating,
            failure_stage: None,
            failure_summary: None,
        },
    )]));
    assert_eq!(
        director_header_status(&ui, runtime.state()),
        DirectorHeaderStatus {
            running: 2,
            waiting: 0,
            failed: 1,
        }
    );
    let org_rows = director_organization(&ui, Some(director));
    let org_statuses = org_rows
        .iter()
        .skip(1)
        .map(|row| row.status.as_str())
        .collect::<Vec<_>>();
    assert_eq!(org_statuses, vec!["creating", "running", "failed"]);
}
