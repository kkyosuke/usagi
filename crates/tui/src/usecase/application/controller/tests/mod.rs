fn commit_note_draft(state: &mut AppState) -> Vec<Effect> {
    notes::key(state, &AppKey::CommitNoteDraft)
}

mod closeup;
mod director;
mod garden;
mod new;
mod pointer;
mod pr;
mod session;

use super::*;
use crate::usecase::application::environment_source::parse_environment_source;
use crate::usecase::application::metrics::ArtifactCount;
use std::collections::VecDeque;

/// effect を実行し、backend event を取り出す TUI-local port。
#[cfg(test)]
trait BackendPort {
    /// reducer が返した effect を 1 件 dispatch する。
    fn dispatch(&mut self, effect: Effect);
    /// 次の projection event。無ければ `None`。
    fn next_event(&mut self) -> Option<BackendEvent>;
}

/// reducer scenario 用の backend。request log と event queue のみを持ち、IO はしない。
#[derive(Debug, Default)]
#[cfg(test)]
struct FakeControllerBackend {
    effects: Vec<Effect>,
    events: VecDeque<BackendEvent>,
}

#[cfg(test)]
impl FakeControllerBackend {
    /// backend から届く event を末尾に積む。
    fn push_event(&mut self, event: BackendEvent) {
        self.events.push_back(event);
    }
    /// dispatch された effect を確認する。
    #[must_use]
    fn effects(&self) -> &[Effect] {
        &self.effects
    }
    /// effect log を取り出し、空にする。
    #[must_use]
    fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }
}

#[cfg(test)]
impl BackendPort for FakeControllerBackend {
    fn dispatch(&mut self, effect: Effect) {
        self.effects.push(effect);
    }
    fn next_event(&mut self) -> Option<BackendEvent> {
        self.events.pop_front()
    }
}

/// event を state へ還元し、必要な外部 effect を返す。
#[cfg(test)]
fn run_fake_cycle(state: &mut AppState, backend: &mut impl BackendPort, effects: Vec<Effect>) {
    for effect in effects {
        backend.dispatch(effect);
    }
    while let Some(event) = backend.next_event() {
        let _ = update(state, AppEvent::Backend(event));
    }
}

use usagi_core::domain::id::{
    AgentRuntimeId, DaemonGeneration, TerminalId, TerminalRef, WorktreeId,
};

fn ids() -> (WorkspaceId, SessionId, SessionId) {
    (WorkspaceId::new(), SessionId::new(), SessionId::new())
}

fn lifecycle(value: SessionLifecycle) -> SessionLifecycleProjection {
    SessionLifecycleProjection {
        lifecycle: value,
        failure_stage: None,
        failure_summary: None,
    }
}

fn sized_home(
    workspace: WorkspaceId,
    sessions: Vec<SessionId>,
    width: u16,
    height: u16,
) -> AppState {
    let mut state = AppState::home(workspace, sessions);
    let _ = update(&mut state, AppEvent::Resize { width, height });
    state
}

fn pointer_event(state: &AppState, column: u16, row: u16, at: std::time::Duration) -> AppEvent {
    use crate::presentation::views::workspace::{
        HomeProjection, ProjectedSession, sidebar_pointer_target,
    };
    use usagi_core::domain::session::{SessionOrigin, SessionRecord};
    let target = state.size().and_then(|(width, height)| {
        let sessions = state
            .sessions()
            .iter()
            .map(|id| {
                ProjectedSession::from_record(
                    *id,
                    &SessionRecord {
                        name: id.to_string(),
                        display_name: None,
                        origin: SessionOrigin::Human,
                        started_from: None,
                        root: std::path::PathBuf::from("."),
                        created_at: chrono::DateTime::default(),
                        last_active: None,
                        notes: usagi_core::domain::note::Scratchpad::default(),
                        prs: vec![],
                    },
                )
            })
            .collect::<Vec<_>>();
        let home = HomeProjection::from_state(state, "test", &sessions).with_artifact_counts(
            std::sync::Arc::new(
                state
                    .sessions()
                    .iter()
                    .map(|id| (*id, ArtifactCount::Ready(1)))
                    .collect(),
            ),
        );
        sidebar_pointer_target(
            usize::from(height),
            usize::from(width),
            &home,
            chrono::Utc::now(),
            column,
            row,
        )
    });
    AppEvent::Pointer { target, at }
}

fn pointer_effects(
    state: &mut AppState,
    column: u16,
    row: u16,
    at: std::time::Duration,
) -> Vec<Effect> {
    let event = pointer_event(state, column, row, at);
    update(state, event)
}

impl AppState {
    fn sidebar_selection_at(&self, column: u16, row: u16) -> Option<Selection> {
        match pointer_event(self, column, row, std::time::Duration::ZERO) {
            AppEvent::Pointer {
                target: Some(SidebarPointerTarget::Row(selection)),
                ..
            } => Some(selection),
            _ => None,
        }
    }
}

fn click_at(state: &mut AppState, column: u16, row: u16, at_ms: u64) -> Selection {
    let _ = pointer_effects(state, column, row, std::time::Duration::from_millis(at_ms));
    state.selected()
}

#[test]
fn role_projection_does_not_change_lifecycle_capabilities() {
    let (workspace, first, _) = ids();
    let mut state = AppState::home(workspace, vec![first]);
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::SessionLifecycles(BTreeMap::from([(
            first,
            lifecycle(SessionLifecycle::Failed),
        )]))),
    );
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::SessionRoles(BTreeMap::from([(
            first,
            SessionRoleProjection {
                director_continuation: None,
                creator_continuation: None,
                role_id: Some(RoleId::new("reviewer").unwrap()),
                role_summary: None,
                parent_session_id: None,
                agent_status: None,
                agent_phase: None,
            },
        )]))),
    );
    assert_eq!(
        state.session_roles()[&first]
            .role_id
            .as_ref()
            .unwrap()
            .as_str(),
        "reviewer"
    );
    assert!(!state.session_can_use(first));
}

#[test]
fn management_classifier_rejects_extra_modifiers_for_ctrl_x() {
    for modifiers in [
        crate::usecase::terminal_input::Modifiers {
            control: true,
            shift: true,
            alt: true,
            ..crate::usecase::terminal_input::Modifiers::default()
        },
        crate::usecase::terminal_input::Modifiers {
            control: true,
            shift: true,
            super_: true,
            ..crate::usecase::terminal_input::Modifiers::default()
        },
        crate::usecase::terminal_input::Modifiers {
            control: true,
            shift: true,
            hyper: true,
            ..crate::usecase::terminal_input::Modifiers::default()
        },
        crate::usecase::terminal_input::Modifiers {
            control: true,
            shift: true,
            meta: true,
            ..crate::usecase::terminal_input::Modifiers::default()
        },
    ] {
        assert_eq!(
            classify_management_input(LiveInput::Key(
                crate::usecase::terminal_input::KeyEvent::new(
                    KeyCode::Char('X'),
                    modifiers,
                    KeyEventKind::Press,
                )
            )),
            None
        );
    }
}

#[test]
fn management_classifier_keeps_navigation_ctrl_a_and_ignores_caret_only_keys() {
    use crate::usecase::terminal_input::Modifiers;
    let key = |code, modifiers| {
        LiveInput::Key(crate::usecase::terminal_input::KeyEvent::new(
            code,
            modifiers,
            KeyEventKind::Press,
        ))
    };
    let plain = Modifiers::default;
    let shift = || Modifiers {
        shift: true,
        ..plain()
    };
    // Home and Ctrl-A remain the `+ new session` action in navigation; this
    // reducer has no byte caret, so the caret-only edits (End / Ctrl-E,
    // Delete, and Shift+motion selection) are inert here and never
    // mis-route into the string-only create form.
    assert_eq!(
        classify_management_input(key(KeyCode::Home, plain())),
        Some(AppKey::CtrlA)
    );
    assert_eq!(
        classify_management_input(key(KeyCode::End, plain())),
        Some(AppKey::End)
    );
    assert_eq!(
        classify_management_input(key(
            KeyCode::Char('e'),
            Modifiers {
                control: true,
                ..plain()
            }
        )),
        None
    );
    assert_eq!(
        classify_management_input(key(KeyCode::Delete, plain())),
        Some(AppKey::Delete)
    );
    assert_eq!(
        classify_management_input(key(KeyCode::BackTab, shift())),
        Some(AppKey::BackTab)
    );
    assert_eq!(
        classify_management_input(key(KeyCode::Home, shift())),
        Some(AppKey::CtrlA),
        "Shift+Home still resolves to the navigation action, not a selection"
    );
}

#[test]
fn management_classifier_covers_non_key_release_navigation_and_text() {
    use crate::usecase::terminal_input::{KeyEvent, Modifiers};
    assert_eq!(classify_management_input(LiveInput::Paste(vec![])), None);
    assert_eq!(
        classify_management_input(LiveInput::Key(KeyEvent::new(
            KeyCode::Enter,
            Modifiers::default(),
            KeyEventKind::Release,
        ))),
        None
    );
    for (code, expected) in [
        (KeyCode::Enter, AppKey::Enter),
        (KeyCode::Tab, AppKey::Tab),
        (KeyCode::Backspace, AppKey::Backspace),
        (KeyCode::Escape, AppKey::Escape),
        (KeyCode::Up, AppKey::Up),
        (KeyCode::Down, AppKey::Down),
        (KeyCode::Left, AppKey::Left),
        (KeyCode::Right, AppKey::Right),
        (KeyCode::Char('x'), AppKey::Char('x')),
        (KeyCode::Char('\u{13}'), AppKey::SaveRoles),
    ] {
        assert_eq!(
            classify_management_input(LiveInput::Key(KeyEvent::new(
                code,
                Modifiers::default(),
                KeyEventKind::Press,
            ))),
            Some(expected)
        );
    }
}

fn clone_form() -> NewForm {
    NewForm {
        repository: " https://example.com/acme/app.git ".to_owned(),
        location: " /work ".to_owned(),
        directory: " app ".to_owned(),
        branch: " main ".to_owned(),
        ..NewForm::default()
    }
}

fn existing_form() -> NewForm {
    NewForm {
        path: " /work/existing ".to_owned(),
        name: " existing ".to_owned(),
        ..NewForm::default()
    }
}

fn runtime(workspace: WorkspaceId, session: SessionId) -> AgentRuntimeRef {
    AgentRuntimeRef::new(
        AgentRuntimeId::new(),
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: WorktreeId::new(),
        },
        Some(session),
    )
    .unwrap()
}

#[test]
fn tick_advances_only_the_mascot_animation_frame() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::Down));
    assert_eq!(state.mascot_tick(), 0);
    let _ = update(&mut state, AppEvent::Tick);
    assert_eq!(state.mascot_tick(), 1);
}

#[test]
fn table_driven_mode_and_overlay_scenarios() {
    struct Case {
        name: &'static str,
        events: Vec<AppEvent>,
        route: Route,
        overlay: Option<Overlay>,
    }
    let (workspace, first, _) = ids();
    let cases = [
        Case {
            name: "switch escape is no-op",
            events: vec![AppEvent::Key(AppKey::Escape)],
            route: Route::Home(HomeMode::Switch),
            overlay: None,
        },
        Case {
            name: "overview returns to switch origin",
            events: vec![
                AppEvent::Key(AppKey::OpenOverview),
                AppEvent::Key(AppKey::Escape),
            ],
            route: Route::Home(HomeMode::Switch),
            overlay: None,
        },
        Case {
            name: "closeup overlay escape returns to closeup",
            events: vec![
                AppEvent::LivePaneAvailability(true),
                AppEvent::Key(AppKey::Enter),
                AppEvent::Key(AppKey::OpenCloseupOverlay),
                AppEvent::Key(AppKey::Escape),
            ],
            route: Route::Home(HomeMode::Closeup),
            overlay: None,
        },
        Case {
            name: "closeup escape is no-op",
            events: vec![
                AppEvent::LivePaneAvailability(true),
                AppEvent::Key(AppKey::Enter),
                AppEvent::Key(AppKey::Escape),
            ],
            route: Route::Home(HomeMode::Closeup),
            overlay: None,
        },
    ];
    for case in cases {
        let mut state = AppState::home(workspace, vec![first]);
        for event in case.events {
            let _ = update(&mut state, event);
        }
        assert_eq!(state.route(), case.route, "{}", case.name);
        assert_eq!(state.overlay(), case.overlay, "{}", case.name);
    }
}

#[test]
fn management_ctrl_q_always_confirms_and_confirmation_can_cancel() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlQ)),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::QuitConfirmation));
    // Opening the prompt focuses Quit by default, so the historical
    // `Ctrl-Q` + `Enter` still ends the process rather than leaving.
    assert_eq!(state.exit_choice(), ExitChoice::Quit);
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('n'))),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), None);

    let _ = update(&mut state, AppEvent::Key(AppKey::OpenQuitConfirmation));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        vec![Effect::Detach]
    );
}

/// #556: quitting the process and leaving for Welcome are separate answers
/// with separate letters and separate effects, so neither is reachable by
/// mistyping the other.
#[test]
fn exit_prompt_separates_leaving_from_quitting_on_every_route() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());

    // Each letter commits its own answer regardless of the focused button,
    // and every answer closes the prompt.
    for (key, choice, effects) in [
        (
            AppKey::Char('w'),
            ExitChoice::Welcome,
            vec![Effect::LeaveWorkspace],
        ),
        (
            AppKey::Char('W'),
            ExitChoice::Welcome,
            vec![Effect::LeaveWorkspace],
        ),
        (AppKey::Char('q'), ExitChoice::Quit, vec![Effect::Detach]),
        (AppKey::Char('Q'), ExitChoice::Quit, vec![Effect::Detach]),
        (AppKey::Char('y'), ExitChoice::Quit, vec![Effect::Detach]),
        (AppKey::Char('n'), ExitChoice::Stay, Vec::new()),
        (AppKey::Char('N'), ExitChoice::Stay, Vec::new()),
        (AppKey::Escape, ExitChoice::Stay, Vec::new()),
    ] {
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlQ));
        assert_eq!(state.exit_choice(), ExitChoice::Quit, "{key:?}");
        assert_eq!(
            update(&mut state, AppEvent::Key(key.clone())),
            effects,
            "{key:?}"
        );
        assert_eq!(state.exit_choice(), choice, "{key:?}");
        assert_eq!(state.overlay(), None, "{key:?}");
    }

    // Unknown keys neither commit nor close: the prompt is the only way out.
    let _ = update(&mut state, AppEvent::Key(AppKey::CtrlQ));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('z'))),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::QuitConfirmation));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Escape)),
        [] as [Effect; 0]
    );
}

#[test]
fn exit_prompt_focus_wraps_in_both_directions_and_enter_commits_it() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());

    // Right and Tab step forward through welcome → quit → stay, wrapping.
    for forward in [AppKey::Right, AppKey::Tab] {
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlQ));
        for expected in [ExitChoice::Stay, ExitChoice::Welcome, ExitChoice::Quit] {
            assert_eq!(
                update(&mut state, AppEvent::Key(forward.clone())),
                [] as [Effect; 0]
            );
            assert_eq!(state.exit_choice(), expected, "{forward:?}");
            assert_eq!(state.overlay(), Some(Overlay::QuitConfirmation));
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    }

    // Left steps backward through the same ring.
    let _ = update(&mut state, AppEvent::Key(AppKey::CtrlQ));
    for expected in [ExitChoice::Welcome, ExitChoice::Stay, ExitChoice::Quit] {
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::Left)),
            [] as [Effect; 0]
        );
        assert_eq!(state.exit_choice(), expected);
    }

    // Enter commits whichever button is focused: each of the three in turn.
    for (steps, effects) in [
        (0, vec![Effect::Detach]),
        (1, Vec::new()),
        (2, vec![Effect::LeaveWorkspace]),
    ] {
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlQ));
        for _ in 0..steps {
            let _ = update(&mut state, AppEvent::Key(AppKey::Right));
        }
        assert_eq!(update(&mut state, AppEvent::Key(AppKey::Enter)), effects);
        assert_eq!(state.overlay(), None);
    }
}

#[test]
fn exit_choice_order_matches_its_button_indices() {
    for (index, choice) in ExitChoice::ORDER.into_iter().enumerate() {
        assert_eq!(choice.index(), index);
    }
}

#[test]
fn arrow_keys_are_inert_outside_the_quit_confirmation() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let before = state.selected();
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Left)),
        [] as [Effect; 0]
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Right)),
        [] as [Effect; 0]
    );
    assert_eq!(state.selected(), before);
    assert_eq!(state.overlay(), None);
}

#[test]
fn overlay_control_chords_follow_the_input_ownership_table() {
    let (workspace, _, _) = ids();
    // `true` means the overlay remains open after the chord. Every overlay
    // owns both keys; only the documented Ctrl-C close contracts dismiss.
    for (overlay, ctrl_c_stays_open, ctrl_q_stays_open) in [
        (Overlay::Overview, true, true),
        (Overlay::Daemon, true, true),
        (Overlay::Closeup, false, true),
        (Overlay::QuitConfirmation, true, true),
        (Overlay::Notes, true, true),
        (Overlay::Environment, true, true),
        (Overlay::CreateSession, true, true),
        (Overlay::Decisions, true, true),
        (Overlay::Prs, true, true),
        (Overlay::Preview, true, true),
        (Overlay::CreateSessionError, false, true),
        (Overlay::TerminalLaunchError, false, true),
        (Overlay::AgentLaunchError, false, true),
    ] {
        for (key, stays_open) in [
            (AppKey::CtrlC, ctrl_c_stays_open),
            (AppKey::CtrlQ, ctrl_q_stays_open),
        ] {
            let mut state = AppState::home(workspace, Vec::new());
            state.overlay = Some(overlay);

            assert_eq!(
                update(&mut state, AppEvent::Key(key.clone())),
                [] as [Effect; 0]
            );
            assert_eq!(
                state.overlay(),
                stays_open.then_some(overlay),
                "{overlay:?} {key:?}"
            );
            assert_eq!(state.route(), Route::Home(HomeMode::Switch));
        }
    }
}

#[test]
fn cursor_moves_without_changing_active_target() {
    let (workspace, first, second) = ids();
    let mut state = AppState::home(workspace, vec![first, second]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Down));
    assert_eq!(state.selected(), Selection::Target(Target::Session(second)));
    assert_eq!(state.active(), Some(first));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.active(), Some(second));
}

/// Drive a create to a submitted request and return its pending token.
fn submit_create(state: &mut AppState, name: &[char]) -> PendingToken {
    let _ = update(state, AppEvent::Key(AppKey::CtrlA));
    for character in name {
        let _ = update(state, AppEvent::Key(AppKey::Char(*character)));
    }
    let effects = update(state, AppEvent::Key(AppKey::Enter));
    let pending = state.pending().last().expect("submitted create is pending");
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::CreateSession { token, operation_id, .. }]
                if *token == pending.token && *operation_id == pending.operation_id
        ),
        "expected a single create effect for {pending:?}, got {effects:?}"
    );
    pending.token
}

#[test]
fn agent_launch_failure_does_not_replace_an_existing_modal() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    state.overlay = Some(Overlay::Overview);

    let _ = update(
        &mut state,
        AppEvent::AgentLaunchFailed(Notice::new("daemon rejected the Agent")),
    );

    assert_eq!(state.overlay(), Some(Overlay::Overview));
    assert!(state.agent_launch_error().is_none());
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("daemon rejected the Agent")
    );
}

#[test]
fn fake_backend_records_effects_and_replays_events() {
    let (workspace, first, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let mut backend = FakeControllerBackend::default();
    backend.push_event(BackendEvent::Sessions(vec![first]));
    run_fake_cycle(
        &mut state,
        &mut backend,
        vec![Effect::RefreshSessions { workspace }],
    );
    assert_eq!(backend.effects(), &[Effect::RefreshSessions { workspace }]);
    assert_eq!(state.sessions(), &[first]);
    assert_eq!(
        backend.take_effects(),
        vec![Effect::RefreshSessions { workspace }]
    );
    assert_eq!(backend.effects(), []);
}

#[test]
fn future_events_update_only_their_local_state() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(
        &mut state,
        AppEvent::Input(LiveInput::Paste(b"paste".to_vec())),
    );
    let _ = update(
        &mut state,
        AppEvent::Resize {
            width: 100,
            height: 40,
        },
    );
    let _ = update(&mut state, AppEvent::Tick);
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::Notice(Notice::new("connected"))),
    );
    assert_eq!(state.size(), Some((100, 40)));
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("connected")
    );
}

#[test]
fn runtime_stream_converts_to_controller_events() {
    let notice = Notice::new("connected");
    let cases = [
        (
            RuntimeEvent::Input(LiveInput::Paste(b"paste".to_vec())),
            AppEvent::Input(LiveInput::Paste(b"paste".to_vec())),
        ),
        (
            RuntimeEvent::Resize {
                width: 100,
                height: 40,
            },
            AppEvent::Resize {
                width: 100,
                height: 40,
            },
        ),
        (RuntimeEvent::Tick, AppEvent::Tick),
        (
            RuntimeEvent::Backend(BackendEvent::Notice(notice.clone())),
            AppEvent::Backend(BackendEvent::Notice(notice)),
        ),
    ];

    for (runtime, expected) in cases {
        assert_eq!(AppEvent::from(runtime), expected);
    }
}

#[test]
fn phase_projection_isolated_per_runtime_and_uses_the_documented_rank() {
    let (workspace, first, second) = ids();
    let mut state = AppState::home(workspace, vec![first, second]);
    let first_a = runtime(workspace, first);
    let first_b = runtime(workspace, first);
    let second_runtime = runtime(workspace, second);

    for (runtime, phase) in [
        (first_a.clone(), AgentPhase::Running),
        (first_b, AgentPhase::Waiting),
        (second_runtime.clone(), AgentPhase::Ready),
    ] {
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase { runtime, phase }),
        );
    }
    assert_eq!(state.runtimes().len(), 3);
    assert_eq!(
        state.phase_for(Target::Session(first)),
        TargetPhase::Waiting
    );
    assert_eq!(state.phase_for(Target::Session(second)), TargetPhase::Ready);

    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RuntimePhase {
            runtime: first_a,
            phase: AgentPhase::Ended,
        }),
    );
    assert_eq!(state.runtimes().len(), 3);
    assert_eq!(state.phase_for(Target::Session(first)), TargetPhase::Done);

    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RuntimePhase {
            runtime: second_runtime,
            phase: AgentPhase::Exited,
        }),
    );
    assert_eq!(state.phase_for(Target::Session(second)), TargetPhase::Done);
    assert_eq!(
        state.phase_for(Target::Root(workspace)),
        TargetPhase::Absent
    );
}

#[test]
fn feedback_keeps_only_safe_message_and_error_id() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let error = SafeError {
        message: SafeMessage::new("Could not start terminal"),
        error_id: "err-42".to_string(),
    };
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::Feedback(Feedback::TerminalError(
            error.clone(),
        ))),
    );
    assert_eq!(state.feedback(), Some(&Feedback::TerminalError(error)));
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::Feedback(Feedback::Disconnected)),
    );
    assert_eq!(state.feedback(), Some(&Feedback::Disconnected));
}

#[test]
fn navigation_wraps_up_and_ignores_non_command_characters() {
    let (workspace, first, _) = ids();
    let mut state = AppState::home(workspace, vec![first]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Up));
    assert_eq!(state.selected(), Selection::NewSession);
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
    assert_eq!(state.selected(), Selection::NewSession);
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlX)),
        [] as [Effect; 0]
    );
}

#[test]
fn workspace_surfaces_require_reserved_actions_instead_of_plain_letters() {
    let (workspace, session, _) = ids();
    for character in ['p', 'v', 'd'] {
        let mut state = AppState::home(workspace, vec![session]);
        assert!(
            update(&mut state, AppEvent::Key(AppKey::Char(character))).is_empty(),
            "plain {character} must not open a workspace surface"
        );
        assert_eq!(state.overlay(), None);
        assert_eq!(state.pr_overlay(), None);
        assert_eq!(state.preview_overlay(), None);
        assert_eq!(state.decision_overlay(), None);
    }
}

// Removal is never a single unmodified letter. Ctrl-X retries the force
// removal in place; Enter on the failed row still opens the force confirmation.
#[test]
fn failed_delete_ctrl_x_retries_the_force_removal_and_plain_x_is_inert() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::SessionLifecycles(BTreeMap::from([(
            session,
            SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Failed,
                failure_stage: Some(FailureStage::Delete),
                failure_summary: Some("safe detail".to_owned()),
            },
        )]))),
    );

    for key in [AppKey::Char('x'), AppKey::Char('X')] {
        assert_eq!(update(&mut state, AppEvent::Key(key)), [] as [Effect; 0]);
    }
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlX)),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::ForceRemoveConfirmation));
    assert_eq!(state.force_remove_confirmation(), Some((session, false)));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('y'))),
        vec![Effect::RemoveSession {
            workspace,
            session,
            force: true,
            force_delete_branch: true,
            purge_orphan: false,
        }]
    );
    assert_eq!(state.overlay(), None);
    assert_eq!(state.force_remove_confirmation(), None);
    assert_eq!(
        state.selected(),
        Selection::Target(Target::Session(session))
    );
}

#[test]
fn selecting_a_delete_failure_confirms_before_forced_removal() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let failed_delete = SessionLifecycleProjection {
        lifecycle: SessionLifecycle::Failed,
        failure_stage: Some(FailureStage::Delete),
        failure_summary: Some("safe detail".to_owned()),
    };
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::SessionLifecycles(BTreeMap::from([(
            session,
            failed_delete,
        )]))),
    );

    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::ForceRemoveConfirmation));
    assert_eq!(state.force_remove_confirmation(), Some((session, false)));

    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::SessionLifecycles(BTreeMap::new())),
    );
    assert_eq!(state.overlay(), None);
    assert_eq!(state.force_remove_confirmation(), None);
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::SessionLifecycles(BTreeMap::from([(
            session,
            SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Failed,
                failure_stage: Some(FailureStage::Delete),
                failure_summary: Some("safe detail".to_owned()),
            },
        )]))),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.force_remove_confirmation(), Some((session, false)));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), None);

    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::Right));
    assert_eq!(state.force_remove_confirmation(), Some((session, true)));
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab));
    assert_eq!(state.force_remove_confirmation(), Some((session, false)));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('y'))),
        vec![Effect::RemoveSession {
            workspace,
            session,
            force: true,
            force_delete_branch: true,
            purge_orphan: false,
        }]
    );
    assert_eq!(state.overlay(), None);
    assert_eq!(state.force_remove_confirmation(), None);
    assert_eq!(
        state.selected(),
        Selection::Target(Target::Session(session))
    );
}

#[test]
fn modal_registry_dispatches_once_and_rejects_invalid_or_repeated_requests() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);

    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitOverview("clean".to_owned())),
    );
    assert_eq!(
        effects,
        vec![Effect::WorkspaceCommand {
            workspace,
            command: overview::Command::Clean {
                arguments: String::new(),
            },
        }]
    );
    assert_eq!(state.overlay(), None);
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("clean".to_owned())),
        ),
        [] as [Effect; 0]
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("unknown".to_owned())),
        ),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::Overview));

    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitCloseup("close invalid".to_owned())),
        ),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::Closeup));
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("invalid close arguments")
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitCloseup("terminal open".to_owned())),
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::OpenTerminal { target: Target::Session(actual), arguments, .. }]
            if *actual == session && arguments == "open"
    ));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitCloseup("terminal open".to_owned())),
        ),
        [] as [Effect; 0]
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitCloseup("terminal new".to_owned())),
    );
    assert_eq!(
        effects,
        vec![Effect::OpenExternalTerminal {
            target: Target::Session(session),
        }]
    );
    assert_eq!(state.route(), Route::Home(HomeMode::Closeup));
    assert_eq!(state.overlay(), None);
    assert!(!state.closeup_action_forced);
}

#[test]
fn fake_port_keeps_note_and_environment_edits_on_safe_failures() {
    let (workspace, session, _) = ids();
    let target = Target::Session(session);
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    let mut backend = FakeControllerBackend::default();

    let effects = update(&mut state, AppEvent::Key(AppKey::OpenNotes));
    assert_eq!(
        effects,
        vec![Effect::LoadNotes {
            target,
            request_id: state.note_editor().unwrap().request_id()
        }]
    );
    backend.push_event(BackendEvent::NotesLoaded {
        request_id: state.note_editor().unwrap().request_id(),
        target,
        scratchpad: Scratchpad {
            note: Some("before".to_owned()),
            todos: vec![usagi_core::domain::note::SessionTodo::new("test it")],
            decisions: Vec::new(),
        },
    });
    run_fake_cycle(&mut state, &mut backend, effects);
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SelectNoteSection(NoteSection::Todos)),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::ToggleTodo(0)));
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SetNoteDraft("document it".to_owned())),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::CommitNoteDraft));
    let queued_saves = update(&mut state, AppEvent::Key(AppKey::SaveNotes));
    assert!(
        matches!(&queued_saves[..], [Effect::SaveNotes { target: saved_target, scratchpad, .. }] if *saved_target == target && scratchpad.todos.len() == 2 && scratchpad.todos[0].done)
    );
    backend.push_event(BackendEvent::NotesError {
        request_id: state.note_editor().unwrap().request_id(),
        target,
        error: SafeError {
            message: SafeMessage::new("Could not save notes"),
            error_id: "safe-note-1".to_owned(),
        },
    });
    run_fake_cycle(&mut state, &mut backend, queued_saves);
    let note = state.note_editor().unwrap();
    assert_eq!(note.scratchpad().todos[1].text, "document it");
    assert_eq!(
        note.error().unwrap().message.as_str(),
        "Could not save notes"
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('d')));

    let effects = update(&mut state, AppEvent::Key(AppKey::OpenEnvironment));
    assert_eq!(
        effects,
        vec![Effect::LoadEnvironment {
            scope: EnvScope::Workspace
        }]
    );
    backend.push_event(BackendEvent::EnvironmentLoaded {
        scope: EnvScope::Workspace,
        entries: vec![EnvironmentEntry {
            name: "MODE".to_owned(),
            value: "dev".to_owned(),
        }],
        inherited: Vec::new(),
    });
    run_fake_cycle(&mut state, &mut backend, effects);
    let editor = state.environment_editor.as_mut().unwrap();
    editor.source.replace("MODE=test");
    let saves = update(&mut state, AppEvent::Key(AppKey::SaveEnvironment));
    assert_eq!(
        saves,
        vec![Effect::SaveEnvironment {
            scope: EnvScope::Workspace,
            entries: vec![EnvironmentEntry {
                name: "MODE".to_owned(),
                value: "test".to_owned()
            }],
        }]
    );
    backend.push_event(BackendEvent::EnvironmentError {
        scope: EnvScope::Workspace,
        error: SafeError {
            message: SafeMessage::new("Could not save environment"),
            error_id: "safe-env-1".to_owned(),
        },
    });
    run_fake_cycle(&mut state, &mut backend, saves);
    let environment = state.environment_editor().unwrap();
    assert_eq!(environment.entries()[0].value, "test");
    assert_eq!(
        environment.error().unwrap().message.as_str(),
        "Could not save environment"
    );
}

fn entry(name: &str, value: &str) -> EnvironmentEntry {
    EnvironmentEntry {
        name: name.to_owned(),
        value: value.to_owned(),
    }
}

#[test]
fn daemon_modal_runs_one_non_force_action_and_fences_its_completion() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let open_daemon = |state: &mut AppState| {
        state.overlay = Some(Overlay::Overview);
        let _ = update(
            state,
            AppEvent::Key(AppKey::SubmitOverview("daemon".into())),
        );
    };
    open_daemon(&mut state);

    assert_eq!(state.daemon_control().selected(), DaemonAction::Restart);
    let _ = update(&mut state, AppEvent::Key(AppKey::Down));
    assert_eq!(state.daemon_control().selected(), DaemonAction::Stop);
    // Stop opens a safe [no] confirmation instead of stopping immediately.
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(state.daemon_control().confirming_stop(), Some(false));
    let _ = update(&mut state, AppEvent::Key(AppKey::Left));
    assert_eq!(state.daemon_control().confirming_stop(), Some(true));
    let effects = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(
        effects,
        vec![Effect::DaemonControl {
            workspace,
            action: DaemonAction::Stop,
            token: PendingToken(1),
        }]
    );
    assert_eq!(state.daemon_control().pending(), Some(DaemonAction::Stop));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Up)),
        [] as [Effect; 0]
    );
    assert_eq!(state.daemon_control().selected(), DaemonAction::Stop);

    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::DaemonControlFinished {
            workspace,
            action: DaemonAction::Start,
            token: PendingToken(99),
            result: Ok(Notice::new("stale")),
        }),
    );
    assert_eq!(state.daemon_control().pending(), Some(DaemonAction::Stop));

    let refused = SafeError {
        message: SafeMessage::new("Stop failed: live runtimes are active"),
        error_id: "daemon-stop-failed".to_owned(),
    };
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::DaemonControlFinished {
            workspace,
            action: DaemonAction::Stop,
            token: PendingToken(1),
            result: Err(refused.clone()),
        }),
    );
    assert_eq!(state.daemon_control().pending(), None);
    assert_eq!(state.daemon_control().result(), Some(&Err(refused)));
    assert_eq!(state.overlay(), Some(Overlay::Daemon));

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    open_daemon(&mut state);
    assert_eq!(state.daemon_control(), &DaemonControlState::default());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('s'))),
        vec![Effect::DaemonControl {
            workspace,
            action: DaemonAction::Start,
            token: PendingToken(2),
        }]
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    open_daemon(&mut state);
    assert!(matches!(
        update(&mut state, AppEvent::Key(AppKey::Char('s'))).as_slice(),
        [Effect::DaemonControl {
            token: PendingToken(3),
            ..
        }]
    ));
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::DaemonControlFinished {
            workspace,
            action: DaemonAction::Start,
            token: PendingToken(2),
            result: Ok(Notice::new("old completion")),
        }),
    );
    assert_eq!(
        state.daemon_control.pending,
        Some((DaemonAction::Start, PendingToken(3)))
    );
}

#[test]
fn daemon_modal_navigation_wraps_and_stop_shortcut_is_direct() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitOverview("daemon".into())),
    );

    for (key, expected) in [
        (AppKey::Up, DaemonAction::Start),
        (AppKey::Up, DaemonAction::Stop),
        (AppKey::Down, DaemonAction::Start),
        (AppKey::Left, DaemonAction::Stop),
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
        assert_eq!(state.daemon_control().selected(), expected);
    }
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('x'))),
        [] as [Effect; 0]
    );
    assert_eq!(state.daemon_control().confirming_stop(), Some(false));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('y'))),
        vec![Effect::DaemonControl {
            workspace,
            action: DaemonAction::Stop,
            token: PendingToken(1),
        }]
    );
}

/// A Failed checkout is not usable, so the garden's visit refuses to attach
/// it exactly as the sidebar's activation does. The garden adds no target
/// semantics of its own.
#[test]
fn visiting_a_failed_usagi_selects_it_without_attaching_it() {
    let (workspace, session, _) = ids();
    let mut state = sized_home(workspace, vec![session], 100, 30);
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::SessionLifecycles(BTreeMap::from([(
            session,
            lifecycle(SessionLifecycle::Failed),
        )]))),
    );
    state.overlay = Some(Overlay::Garden);

    assert_eq!(
        update(
            &mut state,
            AppEvent::GardenClick(GardenClick::Visit {
                workspace,
                session,
                agent: None,
            })
        ),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), None);
    assert_eq!(
        state.selected(),
        Selection::Target(Target::Session(session))
    );
    assert_eq!(state.route(), Route::Home(HomeMode::Switch));
}

#[test]
fn role_editor_reducer_keeps_invalid_source_and_switches_scopes() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    state.overlay = Some(Overlay::Overview);
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitOverview("roles workspace".into())),
    );
    assert_eq!(
        effects,
        vec![Effect::LoadRoles {
            scope: RoleEditorScope::Workspace
        }]
    );
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Workspace,
            source: "version = 1\n# preserved".into(),
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::Backspace));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
    let saves = update(&mut state, AppEvent::Key(AppKey::SaveRoles));
    assert!(
        matches!(saves.as_slice(), [Effect::SaveRoles { scope: RoleEditorScope::Workspace, source }]
            if source.ends_with('x'))
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    assert!(state.role_editor().unwrap().is_saving());
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesError {
            scope: RoleEditorScope::Workspace,
            error: SafeError {
                message: SafeMessage::new("invalid role catalog"),
                error_id: "roles-invalid".into(),
            },
        }),
    );
    let editor = state.role_editor().unwrap();
    assert!(editor.source().ends_with('x'));
    assert_eq!(
        editor.error().unwrap().message.as_str(),
        "invalid role catalog"
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('y')));
    assert!(state.role_editor().unwrap().source().ends_with("xy"));
    assert!(state.role_editor().unwrap().error().is_none());
    // Dirty scope switch asks Save / Discard / Keep editing first.
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Tab)),
        [] as [Effect; 0]
    );
    assert!(state.role_editor().unwrap().close_confirm().is_some());
    let switched = update(&mut state, AppEvent::Key(AppKey::Char('d')));
    assert_eq!(
        switched,
        vec![Effect::LoadRoles {
            scope: RoleEditorScope::Global
        }]
    );
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Global,
            source: "version = 1\n".into(),
        }),
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::ToggleRoleScope)),
        vec![Effect::LoadRoles {
            scope: RoleEditorScope::Workspace
        }]
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    assert_eq!(state.overlay(), None);

    state.overlay = Some(Overlay::Roles);
    state.role_editor = None;
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), None);

    state.overlay = Some(Overlay::Overview);
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("roles invalid".into()))
        ),
        [] as [Effect; 0]
    );
    assert!(
        state
            .notice()
            .unwrap()
            .message
            .as_str()
            .contains("roles takes")
    );
}

#[test]
fn role_editor_save_keeps_the_caret_and_viewport_in_long_sources() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let scope = RoleEditorScope::Workspace;
    state.overlay = Some(Overlay::Roles);
    state.role_editor = Some(RoleEditor::loading(scope));
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope,
            source: format!("version = 1\n{}", "# role\n".repeat(30)),
        }),
    );
    for key in [
        AppKey::Home,
        AppKey::Down,
        AppKey::Right,
        AppKey::Char('あ'),
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
    }
    let editor = state.role_editor().unwrap();
    let position = (editor.cursor(), editor.scroll_top());
    let source = editor.source().to_owned();
    assert!(editor.is_dirty());
    let _ = update(&mut state, AppEvent::Key(AppKey::SaveRoles));
    for key in [AppKey::Tab, AppKey::Char('x'), AppKey::Escape] {
        assert_eq!(update(&mut state, AppEvent::Key(key)), [] as [Effect; 0]);
    }
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded { scope, source }),
    );
    let editor = state.role_editor().unwrap();
    assert!(!editor.is_dirty());
    assert!(!editor.is_saving());
    assert_eq!((editor.cursor(), editor.scroll_top()), position);
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('い')));
    assert!(state.role_editor().unwrap().source().contains("#あい role"));
}

#[test]
fn role_editor_scrolls_long_sources_and_follows_tail_edits() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    state.overlay = Some(Overlay::Overview);
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitOverview("roles workspace".into())),
    );
    let source = (0..30)
        .map(|line| format!("line-{line:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Workspace,
            source,
        }),
    );

    assert_eq!(state.role_editor().unwrap().scroll_top(), 16);
    // Moving the caret above the viewport top scrolls the viewport to follow it.
    for _ in 0..14 {
        let _ = update(&mut state, AppEvent::Key(AppKey::Up));
    }
    assert_eq!(state.role_editor().unwrap().scroll_top(), 15);
    let _ = update(&mut state, AppEvent::Key(AppKey::PageUp));
    assert_eq!(state.role_editor().unwrap().scroll_top(), 1);
    let _ = update(&mut state, AppEvent::Key(AppKey::PageUp));
    assert_eq!(state.role_editor().unwrap().scroll_top(), 0);
    let _ = update(&mut state, AppEvent::Key(AppKey::Down));
    let _ = update(&mut state, AppEvent::Key(AppKey::PageDown));
    let _ = update(&mut state, AppEvent::Key(AppKey::PageDown));
    assert_eq!(state.role_editor().unwrap().scroll_top(), 16);

    let _ = update(&mut state, AppEvent::Key(AppKey::End));
    let _ = update(&mut state, AppEvent::Key(AppKey::PageUp));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
    assert_eq!(state.role_editor().unwrap().scroll_top(), 17);
    assert!(state.role_editor().unwrap().source().ends_with("\nx"));
}

#[test]
fn overview_global_env_keeps_its_scope_and_draft_until_ctrl_s() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitOverview("env global".to_owned())),
    );
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::EnvironmentLoaded {
            scope: EnvScope::Global,
            entries: vec![entry("TOKEN", "secret")],
            inherited: Vec::new(),
        }),
    );

    assert_eq!(state.environment_editor().unwrap().draft(), "TOKEN=secret");
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('2')));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::OpenEnvironment)),
        [] as [Effect; 0]
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Tab)),
        [] as [Effect; 0]
    );
    assert!(state.environment_editor().unwrap().is_save_focused());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::BackTab)),
        [] as [Effect; 0]
    );
    assert!(!state.environment_editor().unwrap().is_save_focused());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::SaveRoles)),
        vec![Effect::SaveEnvironment {
            scope: EnvScope::Global,
            entries: vec![entry("TOKEN", "secret2")],
        }]
    );
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::EnvironmentSaved {
            scope: EnvScope::Global,
            entries: vec![entry("TOKEN", "secret2")],
            inherited: Vec::new(),
        }),
    );
    assert_eq!(state.overlay(), None);
    assert!(state.environment_editor().is_none());
}

#[test]
fn overview_config_targets_the_workspace_and_rejects_extra_arguments() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));

    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("config".to_owned())),
        ),
        vec![Effect::WorkspaceCommand {
            workspace,
            command: overview::Command::Config {
                arguments: String::new(),
            },
        }]
    );
    assert_eq!(state.overlay(), None);

    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("config extra".to_owned())),
        ),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::Overview));
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("config takes no arguments (usage: config)")
    );
}

#[test]
fn overview_clean_requires_explicit_apply_before_force() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("clean --apply".to_owned())),
        ),
        vec![Effect::WorkspaceCommand {
            workspace,
            command: overview::Command::Clean {
                arguments: "--apply".to_owned(),
            },
        }]
    );
    assert_eq!(state.overlay(), None);

    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("clean --force".to_owned())),
        ),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::Overview));
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("invalid clean arguments (usage: clean [--apply [--force]])")
    );
}

fn pending_decision(workspace: WorkspaceId) -> UserDecision {
    UserDecision {
        decision_id: UserDecisionId::new(),
        owner: usagi_core::domain::user_decision::UserDecisionOwner {
            workspace_id: workspace,
            session_id: Some(SessionId::new()),
            caller: usagi_core::domain::agent::CallerRef {
                session_id: Some(SessionId::new()),
                agent_id: usagi_core::domain::id::AgentId::new(),
            },
            run_id: OperationId::new(),
        },
        title: "Choose a path".into(),
        prompt: "Which path?".into(),
        options: vec![usagi_core::domain::user_decision::UserDecisionOption {
            pros: Vec::new(),
            cons: Vec::new(),
            id: "safe".into(),
            label: "Safe".into(),
            description: Some("Keeps current state".into()),
        }],
        allow_freeform: false,
        allow_comment: false,
        require_confirmation: false,
        recommendation: None,
        selection_limits: None,
        selection_mode: UserDecisionSelectionMode::Single,
        context: Vec::new(),
        expires_at: None,
        idempotency_key: None,
        status: UserDecisionStatus::Pending,
        answer: None,
        created_at: chrono::Utc::now(),
        resolved_at: None,
    }
}

#[test]
fn paste_is_inserted_into_every_reducer_owned_home_input() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();

    let mut notes = AppState::home(workspace, vec![session]);
    let _ = update(&mut notes, AppEvent::Key(AppKey::OpenNotes));
    let request_id = notes.note_editor().unwrap().request_id();
    let _ = update(
        &mut notes,
        AppEvent::Backend(BackendEvent::NotesLoaded {
            request_id,
            target: Target::Session(session),
            scratchpad: Scratchpad {
                note: Some("before ".into()),
                ..Scratchpad::default()
            },
        }),
    );
    let _ = update(
        &mut notes,
        AppEvent::Key(AppKey::Paste("貼\n付".to_owned())),
    );
    assert_eq!(notes.note_editor().unwrap().draft(), "before 貼\n付");

    let mut environment = AppState::home(workspace, vec![session]);
    let _ = update(&mut environment, AppEvent::Key(AppKey::OpenEnvironment));
    let _ = update(
        &mut environment,
        AppEvent::Backend(BackendEvent::EnvironmentLoaded {
            scope: EnvScope::Workspace,
            entries: Vec::new(),
            inherited: Vec::new(),
        }),
    );
    let editor = environment.environment_editor.as_mut().unwrap();
    editor.source.replace("TOKEN=");
    let _ = update(
        &mut environment,
        AppEvent::Key(AppKey::Paste("long-value".to_owned())),
    );
    assert_eq!(
        environment.environment_editor().unwrap().draft(),
        "TOKEN=long-value"
    );

    let mut roles = AppState::home(workspace, Vec::new());
    roles.overlay = Some(Overlay::Roles);
    roles.role_editor = Some(RoleEditor::loading(RoleEditorScope::Workspace));
    let _ = update(
        &mut roles,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Workspace,
            source: "version = 1\n".to_owned(),
        }),
    );
    let _ = update(
        &mut roles,
        AppEvent::Key(AppKey::Paste("[roles.dev]\nmodel = \"codex\"\n".to_owned())),
    );
    assert_eq!(
        roles.role_editor().unwrap().source(),
        "version = 1\n[roles.dev]\nmodel = \"codex\"\n"
    );

    let mut create = AppState::home(workspace, vec![session]);
    let _ = update(&mut create, AppEvent::Key(AppKey::CtrlA));
    let _ = update(&mut create, AppEvent::Key(AppKey::Char('a')));
    let _ = update(
        &mut create,
        AppEvent::Key(AppKey::Paste("-pasted".to_owned())),
    );
    assert_eq!(create.create_session_form().unwrap().name(), "a-pasted");

    let mut decision = pending_decision(workspace);
    decision.allow_freeform = true;
    let mut decisions = AppState::home(workspace, Vec::new());
    let _ = update(&mut decisions, AppEvent::Key(AppKey::OpenDecisions));
    let _ = update(
        &mut decisions,
        AppEvent::Backend(BackendEvent::Decisions {
            workspace,
            decisions: vec![decision],
        }),
    );
    let _ = update(&mut decisions, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut decisions, AppEvent::Key(AppKey::Tab));
    let _ = update(
        &mut decisions,
        AppEvent::Key(AppKey::Paste("free form".to_owned())),
    );
    assert_eq!(
        decisions
            .decision_overlay()
            .unwrap()
            .editor()
            .unwrap()
            .freeform(),
        "free form"
    );
}

fn pr_link(number: u32) -> PrEntry {
    let identity = usagi_core::domain::pr_inventory::canonicalize(&format!(
        "https://github.com/o/r/pull/{number}"
    ))
    .unwrap();
    let mut pr = PrEntry::new(identity);
    pr.auto_open = true;
    pr
}

fn merged_pr_link(number: u32) -> PrEntry {
    let mut pr = pr_link(number);
    pr.state = PrState::Merged;
    pr
}

fn observe_prs(state: &mut AppState, session: SessionId, revision: u64, prs: Vec<PrEntry>) {
    let _ = update(
        state,
        AppEvent::Backend(BackendEvent::PullRequestsLoaded {
            target: Target::Session(session),
            revision,
            prs,
        }),
    );
}

#[test]
fn cleanup_queue_serializes_selected_removals_by_stable_identity() {
    let (workspace, first, second) = ids();
    let mut state = AppState::home(workspace, vec![first, second]);
    observe_prs(&mut state, first, 1, vec![merged_pr_link(1)]);
    observe_prs(&mut state, second, 1, vec![merged_pr_link(2)]);
    state.overlay = Some(Overlay::Overview);
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitOverview("session cleanup".to_owned())),
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::Char('a')));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        vec![Effect::RemoveSession {
            workspace,
            session: first,
            force: false,
            force_delete_branch: false,
            purge_orphan: false,
        }]
    );
    assert_eq!(state.cleanup_queue().unwrap().in_flight(), Some(first));

    assert_eq!(
        update(
            &mut state,
            AppEvent::Backend(BackendEvent::Sessions(vec![second]))
        ),
        vec![
            Effect::SyncPullRequestTargets {
                sessions: vec![second]
            },
            Effect::RemoveSession {
                workspace,
                session: second,
                force: false,
                force_delete_branch: false,
                purge_orphan: false,
            },
        ]
    );
    assert_eq!(state.cleanup_queue().unwrap().in_flight(), Some(second));

    assert_eq!(
        update(
            &mut state,
            AppEvent::Backend(BackendEvent::Sessions(Vec::new()))
        ),
        vec![Effect::SyncPullRequestTargets {
            sessions: Vec::new()
        }]
    );
    let queue = state.cleanup_queue().unwrap();
    assert_eq!(queue.candidates(), []);
    assert_eq!(queue.in_flight(), None);
    assert_eq!(queue.feedback().unwrap().message, "cleanup complete");
}

#[test]
fn cleanup_queue_navigation_waiting_and_failed_delete_paths_are_explicit() {
    let (workspace, first, second) = ids();
    let mut state = AppState::home(workspace, vec![first, second]);
    observe_prs(&mut state, first, 1, vec![merged_pr_link(1)]);
    observe_prs(&mut state, second, 1, vec![merged_pr_link(2)]);
    state.overlay = Some(Overlay::Overview);
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitOverview("session cleanup".to_owned())),
    );

    assert_eq!(state.cleanup_queue().unwrap().cursor(), 0);
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(
        state.cleanup_queue().unwrap().feedback().unwrap().message,
        "select sessions with Space"
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::Up));
    assert_eq!(state.cleanup_queue().unwrap().cursor(), 1);
    let _ = update(&mut state, AppEvent::Key(AppKey::Down));
    assert_eq!(state.cleanup_queue().unwrap().cursor(), 0);

    let _ = update(&mut state, AppEvent::Key(AppKey::Char(' ')));
    assert_eq!(
        state.cleanup_queue().unwrap().selected(),
        &BTreeSet::from([first])
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Char(' ')));
    assert!(state.cleanup_queue().unwrap().selected().is_empty());

    let _ = update(&mut state, AppEvent::Key(AppKey::Char('a')));
    assert_eq!(state.cleanup_queue().unwrap().selected().len(), 2);
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('A')));
    assert!(state.cleanup_queue().unwrap().selected().is_empty());
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('a')));
    assert!(matches!(
        update(&mut state, AppEvent::Key(AppKey::Enter)).as_slice(),
        [Effect::RemoveSession { session, .. }] if *session == first
    ));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(
        state.cleanup_queue().unwrap().feedback().unwrap().message,
        "waiting for the current removal"
    );

    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::SessionLifecycles(BTreeMap::from([(
            first,
            SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Failed,
                failure_stage: Some(FailureStage::Delete),
                failure_summary: Some("safe detail".to_owned()),
            },
        )]))),
    );
    let queue = state.cleanup_queue().unwrap();
    assert_eq!(queue.in_flight(), None);
    assert!(!queue.selected().contains(&first));
    assert_eq!(
        queue.feedback().unwrap().message,
        "cleanup paused after removal failed"
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    assert_eq!(state.overlay(), None);
    assert_eq!(state.cleanup_queue(), None);

    state.overlay = Some(Overlay::CleanupQueue);
    assert_eq!(
        update_cleanup_queue(&mut state, &AppKey::Down),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), None);
    assert_eq!(begin_next_cleanup(&mut state, false), [] as [Effect; 0]);

    state.overlay = Some(Overlay::CleanupQueue);
    state.cleanup_queue = Some(CleanupQueueState::new(Vec::new()));
    assert_eq!(
        update_cleanup_queue(&mut state, &AppKey::Char(' ')),
        [] as [Effect; 0]
    );
    assert!(state.cleanup_queue().unwrap().selected().is_empty());
}

fn safe_error(message: &str) -> SafeError {
    SafeError {
        message: SafeMessage::new(message),
        error_id: "overlay".into(),
    }
}

fn preview_loaded(
    state: &AppState,
    target: Target,
    path: Option<&str>,
    files: &[&str],
    lines: &[&str],
) -> AppEvent {
    AppEvent::Backend(BackendEvent::PreviewLoaded {
        purposes: std::collections::BTreeMap::new(),
        target,
        request_id: state.preview_overlay().unwrap().request_id(),
        path: path.map(str::to_owned),
        filter: state.preview_overlay().unwrap().file_filter(),
        files: files.iter().map(ToString::to_string).collect(),
        changed: files.iter().map(ToString::to_string).collect(),
        lines: lines.iter().map(ToString::to_string).collect(),
    })
}

/// Press Esc in the preview overlay.
///
/// Leaving the document fences the previous work and, when the finder still has
/// a cursor, starts reading that row into the side pane again; closing the
/// finder only fences. Both shapes begin with the cancellation.
fn escape_preview(state: &mut AppState) {
    let effects = update(state, AppEvent::Key(AppKey::Escape));
    assert_eq!(effects.first(), Some(&Effect::CancelPreview));
    assert!(effects.len() <= 2, "unexpected effects: {effects:?}");
}

fn assert_preview_load(
    state: &AppState,
    effects: &[Effect],
    target: Target,
    path: Option<&str>,
    filter: PreviewFileFilter,
) {
    assert_eq!(
        effects,
        [Effect::LoadPreview {
            target,
            request_id: state.preview_overlay().unwrap().request_id(),
            path: path.map(str::to_owned),
            filter,
        }]
    );
}

#[test]
fn preview_overlay_resolves_its_target_from_the_home_mode() {
    let (workspace, active, selected) = ids();
    let missing = SessionId::new();
    let mut state = AppState::home(workspace, vec![active, selected]);
    let _ = update(&mut state, AppEvent::Key(AppKey::NextSession));
    assert_eq!(state.active(), Some(active));
    assert_eq!(
        state.selected(),
        Selection::Target(Target::Session(selected))
    );

    let effects = update(&mut state, AppEvent::Key(AppKey::OpenPreview));
    let request_id = state.preview_overlay().unwrap().request_id();
    assert_eq!(
        effects,
        vec![Effect::LoadPreview {
            target: Target::Session(selected),
            request_id,
            path: None,
            filter: PreviewFileFilter::All,
        }]
    );
    assert_eq!(
        state.preview_overlay().map(PreviewOverlay::target),
        Some(Target::Session(selected))
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    state.route = Route::Home(HomeMode::Closeup);
    let effects = update(&mut state, AppEvent::Key(AppKey::OpenPreview));
    let request_id = state.preview_overlay().unwrap().request_id();
    assert_eq!(
        effects,
        vec![Effect::LoadPreview {
            target: Target::Session(active),
            request_id,
            path: None,
            filter: PreviewFileFilter::All,
        }]
    );
    assert_eq!(
        state.preview_overlay().map(PreviewOverlay::target),
        Some(Target::Session(active))
    );

    for selection in [
        Selection::NewSession,
        Selection::Idle,
        Selection::Target(Target::Root(workspace)),
        Selection::Target(Target::Session(missing)),
    ] {
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        state.route = Route::Home(HomeMode::Switch);
        state.selected = selection;
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::OpenPreview)),
            [] as [Effect; 0]
        );
        assert_eq!(state.overlay(), None);
    }

    state.route = Route::Home(HomeMode::Closeup);
    state.active = Some(missing);
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::OpenPreview)),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), None);
    state.active = None;
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::OpenPreview)),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), None);
}

#[test]
fn decision_editor_covers_freeform_navigation_and_invalid_answers() {
    let workspace = WorkspaceId::new();
    let mut decision = pending_decision(workspace);
    decision.options.clear();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenDecisions));
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::Decisions {
            workspace,
            decisions: vec![decision.clone()],
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::SubmitDecision)),
        [] as [Effect; 0]
    );
    assert_eq!(
        state
            .decision_overlay()
            .unwrap()
            .editor()
            .unwrap()
            .error()
            .unwrap()
            .error_id,
        "decision-invalid-answer"
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));

    decision.allow_freeform = true;
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::Decisions {
            workspace,
            decisions: vec![decision.clone()],
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Backspace));
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SetDecisionFreeform(" answer ".to_owned())),
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        vec![Effect::ResolveDecision {
            workspace,
            decision_id: decision.decision_id,
            answer: UserDecisionAnswer::Freeform {
                text: "answer".to_owned(),
            },
        }]
    );
}

#[test]
fn moving_back_to_an_option_submits_that_option_and_retains_the_freeform_draft() {
    let workspace = WorkspaceId::new();
    let mut request = pending_decision(workspace);
    request.allow_freeform = true;
    let mut second = request.options[0].clone();
    second.id = "second".into();
    second.label = "Second".into();
    request.options.push(second);
    let mut editor = DecisionEditor::new(request.clone());
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Char('x'));
    assert!(!editor.input_freeform);
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Tab);
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Char('x'));
    assert!(editor.input_freeform);
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Up);
    assert!(!editor.input_freeform);
    assert_eq!(
        decision::update_decision_editor(workspace, &mut editor, AppKey::Enter),
        vec![Effect::ResolveDecision {
            workspace,
            decision_id: request.decision_id,
            answer: UserDecisionAnswer::Option {
                option_id: request.options[0].id.clone(),
                comment: None,
            },
        }]
    );
    assert_eq!(editor.freeform, "x");
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Tab);
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Char('y'));
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Char('\r'));
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Char('\t'));
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Char('\u{7}'));
    let _ =
        decision::update_decision_editor(workspace, &mut editor, AppKey::Paste("e\u{301}".into()));
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Backspace);
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Backspace);
    let _ = decision::update_decision_editor(workspace, &mut editor, AppKey::Backspace);
    assert_eq!(
        decision::update_decision_editor(workspace, &mut editor, AppKey::Enter),
        vec![Effect::ResolveDecision {
            workspace,
            decision_id: request.decision_id,
            answer: UserDecisionAnswer::Freeform { text: "xy".into() },
        }]
    );
    let _ = decision::update_decision_editor(
        workspace,
        &mut editor,
        AppKey::SetDecisionFreeform("a".repeat(17000)),
    );
    assert_eq!(
        decision::update_decision_editor(workspace, &mut editor, AppKey::Enter),
        Vec::new()
    );
    assert!(
        editor
            .error()
            .unwrap()
            .message
            .as_str()
            .contains("freeform answers must be at most 16384")
    );
}

#[test]
#[allow(clippy::too_many_lines)] // The reducer matrix shares one state and preserves event order.
fn coverage_contract_exercises_reducer_noop_error_and_reconcile_paths() {
    let (workspace, session, _) = ids();
    assert_eq!(TargetPhase::Absent.rank(), 0);
    assert_eq!(
        TargetPhase::from_agent_phase(AgentPhase::Absent),
        TargetPhase::Absent
    );
    assert_eq!(
        NewValidationError::DirectoryInvalid.message(),
        "directory name must be a safe name without path separators"
    );

    let mut state = AppState::home(workspace, vec![session]);
    assert!(!update_editor_backend(
        &mut state,
        &BackendEvent::Decisions {
            workspace,
            decisions: Vec::new(),
        },
    ));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Backend(BackendEvent::DecisionResolved {
                workspace: WorkspaceId::new(),
                decision_id: UserDecisionId::new(),
            })
        ),
        [] as [Effect; 0]
    );
    assert!(state.note_editor().is_none());
    for event in [
        BackendEvent::NotesLoaded {
            request_id: RequestId::new(),
            target: Target::Session(session),
            scratchpad: Scratchpad::default(),
        },
        BackendEvent::NotesError {
            request_id: RequestId::new(),
            target: Target::Session(session),
            error: safe_error("notes"),
        },
        BackendEvent::EnvironmentLoaded {
            scope: EnvScope::Workspace,
            entries: Vec::new(),
            inherited: Vec::new(),
        },
        BackendEvent::EnvironmentError {
            scope: EnvScope::Workspace,
            error: safe_error("env"),
        },
        BackendEvent::PullRequestsLoaded {
            target: Target::Session(session),
            revision: 1,
            prs: Vec::new(),
        },
        BackendEvent::PullRequestsError {
            target: Target::Session(session),
            error: safe_error("prs"),
        },
        BackendEvent::PreviewLoaded {
            purposes: std::collections::BTreeMap::new(),
            target: Target::Session(session),
            request_id: RequestId::new(),
            path: None,
            filter: PreviewFileFilter::All,
            files: Vec::new(),
            changed: Vec::new(),
            lines: Vec::new(),
        },
        BackendEvent::PreviewError {
            target: Target::Session(session),
            request_id: RequestId::new(),
            path: None,
            filter: PreviewFileFilter::All,
            error: safe_error("preview"),
        },
    ] {
        assert_eq!(
            update(&mut state, AppEvent::Backend(event)),
            [] as [Effect; 0]
        );
    }

    state.ctrl_c_grace = true;
    state.route = Route::Home(HomeMode::Closeup);
    assert_eq!(update_key(&mut state, AppKey::CtrlC), [] as [Effect; 0]);
    state.ctrl_c_grace = false;
    assert_eq!(update_key(&mut state, AppKey::CtrlC), [] as [Effect; 0]);
    assert_eq!(state.overlay(), Some(Overlay::QuitConfirmation));

    state.overlay = Some(Overlay::QuitConfirmation);
    let _ = update_overlay(&mut state, Overlay::QuitConfirmation, AppKey::Home);
    let _ = update_overlay(&mut state, Overlay::QuitConfirmation, AppKey::Tab);
    state.overlay = Some(Overlay::CreateSessionError);
    let _ = update_overlay(&mut state, Overlay::CreateSessionError, AppKey::Home);

    state.overlay = Some(Overlay::Prs);
    state.pr_overlay = None;
    assert_eq!(
        pull_requests::update_key(&mut state, &AppKey::Enter),
        [] as [Effect; 0]
    );
    state.overlay = Some(Overlay::Preview);
    state.preview_overlay = None;
    assert_eq!(
        preview::update_preview_overlay(&mut state, &AppKey::Enter),
        vec![Effect::CancelPreview]
    );

    assert_eq!(commit_note_draft(&mut state), [] as [Effect; 0]);
    state.overlay = Some(Overlay::Notes);
    state.note_editor = Some(NoteEditor::loading(Target::Root(workspace)));
    for section in [
        NoteSection::Note,
        NoteSection::Todos,
        NoteSection::Decisions,
    ] {
        let editor = state.note_editor.as_mut().unwrap();
        editor.section = section;
        editor.source.replace("");
        editor.phase = notes::NotePhase::Ready;
        assert_eq!(commit_note_draft(&mut state), [] as [Effect; 0]);
    }

    let decision = pending_decision(workspace);
    state.decisions = vec![decision.clone()];
    state.decision_overlay = Some(DecisionOverlayState {
        show_answers: false,
        selected: 0,
        editor: Some(DecisionEditor::new(decision)),
        requested: None,
        error: None,
        exact: None,
    });
    state.decisions.clear();
    reconcile_decision_overlay(&mut state);
    assert!(state.decision_overlay.as_ref().unwrap().editor.is_none());

    state.overlay = Some(Overlay::CreateSession);
    state.create_session = None;
    assert_eq!(
        update_create_session_form(&mut state, &AppKey::Enter),
        [] as [Effect; 0]
    );
    state.create_session = Some(CreateSessionForm::new(Vec::new()));
    assert_eq!(
        update_create_session_form(&mut state, &AppKey::Backspace),
        [] as [Effect; 0]
    );

    state.overlay = Some(Overlay::Notes);
    state.note_editor = Some(NoteEditor::loading(Target::Root(workspace)));
    let _ = update_overlay(&mut state, Overlay::Notes, AppKey::Escape);
    // Escape also dismisses an overlay whose editor has already gone away.
    for editor in [None, Some(EnvironmentEditor::loading(EnvScope::Workspace))] {
        state.overlay = Some(Overlay::Environment);
        state.environment_editor = editor;
        assert_eq!(
            update_overlay(&mut state, Overlay::Environment, AppKey::Escape),
            [] as [Effect; 0]
        );
        assert_eq!(state.overlay(), None);
        assert!(state.environment_editor().is_none());
    }

    let mut decision = pending_decision(workspace);
    decision.allow_freeform = true;
    state.decisions = vec![decision];
    state.overlay = Some(Overlay::Decisions);
    state.decision_overlay = Some(DecisionOverlayState {
        show_answers: false,
        selected: 0,
        editor: None,
        requested: None,
        error: None,
        exact: None,
    });
    for key in [
        AppKey::Up,
        AppKey::Down,
        AppKey::Home,
        AppKey::Enter,
        AppKey::Up,
        AppKey::Down,
        AppKey::SetDecisionFreeform("answer".into()),
        AppKey::Backspace,
        AppKey::Char('x'),
    ] {
        let _ = update_decisions_overlay(&mut state, key);
    }
    assert!(matches!(
        update_decisions_overlay(&mut state, AppKey::SubmitDecision).as_slice(),
        [Effect::ResolveDecision { .. }]
    ));
    let _ = update_decisions_overlay(&mut state, AppKey::Escape);
    let _ = update_decisions_overlay(&mut state, AppKey::Escape);

    for command in [
        "env extra",
        "session list",
        "session overview",
        "session remove -s",
        "session remove named",
        "diff",
        "diff base",
        "diff invalid",
        "unknown",
    ] {
        state.overlay = Some(Overlay::Overview);
        let _ = submit_overview(&mut state, command);
    }
    for command in [
        "terminal bad",
        "agent too many args",
        "close bad",
        "diff",
        "diff base",
        "diff invalid",
        "unknown",
    ] {
        state.overlay = Some(Overlay::Closeup);
        let _ = submit_closeup(&mut state, command);
    }

    state.overlay = Some(Overlay::Prs);
    state.pr_overlay = Some(PrOverlay::showing(
        Target::Session(session),
        Vec::new(),
        None,
    ));
    for key in [AppKey::Up, AppKey::Down, AppKey::Home] {
        let _ = pull_requests::update_key(&mut state, &key);
    }

    state.decision_overlay = None;
    assert_eq!(
        update_decisions_overlay(&mut state, AppKey::Escape),
        [] as [Effect; 0]
    );
    let mut decision = pending_decision(workspace);
    decision.expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
    state.decisions = vec![decision.clone()];
    state.decision_overlay = Some(DecisionOverlayState {
        show_answers: false,
        selected: 0,
        editor: Some(DecisionEditor::new(decision)),
        requested: None,
        error: None,
        exact: None,
    });
    let _ = update_decisions_overlay(&mut state, AppKey::Enter);
    let _ = update_decisions_overlay(&mut state, AppKey::Home);
    state.decision_overlay.as_mut().unwrap().editor = None;
    let _ = update_decisions_overlay(&mut state, AppKey::Escape);

    let first = pending_decision(workspace);
    let second = pending_decision(workspace);
    state.decisions = vec![first.clone(), second.clone()];
    state.decision_overlay = Some(DecisionOverlayState {
        show_answers: false,
        selected: 1,
        editor: Some(DecisionEditor::new(second.clone())),
        requested: None,
        error: None,
        exact: None,
    });
    reconcile_decision_overlay(&mut state);
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::DecisionResolved {
            workspace,
            decision_id: first.decision_id,
        }),
    );
    assert_eq!(
        state
            .decision_overlay
            .as_ref()
            .and_then(|overlay| overlay.editor.as_ref())
            .map(|editor| editor.decision.decision_id),
        Some(second.decision_id)
    );

    state.overlay = Some(Overlay::Notes);
    state.note_editor = Some(NoteEditor::loading(Target::Root(workspace)));
    assert!(update_editor_key(&mut state, &AppKey::Home).is_none());
    for (section, draft) in [
        (NoteSection::Note, "note"),
        (NoteSection::Todos, "todo"),
        (NoteSection::Decisions, "decision"),
    ] {
        let editor = state.note_editor.as_mut().unwrap();
        editor.section = section;
        editor.source.replace(draft);
        editor.phase = notes::NotePhase::Ready;
        let _ = commit_note_draft(&mut state);
    }
    state.preview_overlay = None;
    let _ = preview::update_preview_overlay(&mut state, &AppKey::Home);
    state.preview_overlay = Some(PreviewOverlay::loading(Target::Root(workspace), Vec::new()));
    let _ = preview::update_preview_overlay(&mut state, &AppKey::Home);

    state.overlay = Some(Overlay::Environment);
    state.environment_editor = Some(EnvironmentEditor {
        scope: EnvScope::Workspace,
        entries: Vec::new(),
        source: EnvironmentSourceEditor::default(),
        initial_source: Some(String::new()),
        saving: false,
        error: None,
        close_confirm: None,
    });
    state.overlay = Some(Overlay::Overview);
    let _ = submit_overview(&mut state, "session create created");
    state.overlay = Some(Overlay::Overview);
    let _ = submit_overview(&mut state, "session create");
    state.overlay = Some(Overlay::Closeup);
    let _ = submit_closeup(&mut state, "diff status");
    state.active = Some(session);
    state.overlay = Some(Overlay::Closeup);
    let _ = submit_closeup(&mut state, "close invalid");
    let request_id = state
        .note_editor()
        .map_or_else(usagi_core::domain::id::RequestId::new, |editor| {
            editor.request_id()
        });
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::NotesLoaded {
            request_id,
            target: Target::Root(WorkspaceId::new()),
            scratchpad: Scratchpad::default(),
        }),
    );
}

#[test]
fn coverage_contract_executes_guarded_reducer_success_paths() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    state.select_row(Selection::Target(Target::Session(session)));

    let decision = pending_decision(workspace);
    state.decisions = vec![decision.clone()];
    state.decision_overlay = Some(DecisionOverlayState {
        show_answers: false,
        selected: 0,
        editor: Some(DecisionEditor::new(decision.clone())),
        requested: None,
        error: None,
        exact: None,
    });
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::DecisionError {
            workspace,
            decision_id: decision.decision_id,
            error: safe_error("retry"),
        }),
    );
    let _ = update_decisions_overlay(&mut state, AppKey::SetDecisionFreeform("answer".to_owned()));
    state.decision_overlay.as_mut().unwrap().editor = None;
    let _ = update_decisions_overlay(&mut state, AppKey::Enter);

    state.route = Route::Home(HomeMode::Closeup);
    state.overlay = Some(Overlay::Closeup);
    state.closeup_action_forced = false;
    state.has_live_pane = false;
    let _ = update(
        &mut state,
        AppEvent::PaneTabAvailability {
            available: true,
            error: None,
        },
    );
    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    assert_ne!(
        update_management_key(&mut state, AppKey::CtrlN),
        [] as [Effect; 0]
    );
    assert_ne!(
        update_management_key(&mut state, AppKey::CtrlP),
        [] as [Effect; 0]
    );

    state.route = Route::Home(HomeMode::Switch);
    state.overlay = None;
    state.selected = Selection::Target(Target::Session(session));
    let _ = update_management_key(&mut state, AppKey::Char('x'));

    state.overlay = Some(Overlay::Notes);
    state.note_editor = Some(NoteEditor::loading(Target::Session(session)));
    state.note_editor.as_mut().unwrap().scratchpad.todos =
        vec![usagi_core::domain::note::SessionTodo::new("covered")];
    for key in [
        AppKey::SelectNoteSection(NoteSection::Todos),
        AppKey::SetNoteDraft("draft".to_owned()),
        AppKey::ToggleTodo(0),
    ] {
        let _ = update_editor_key(&mut state, &key);
    }
}

#[test]
fn multiple_decision_checks_survive_snapshots_and_submit_only_the_active_answer_mode() {
    let workspace = WorkspaceId::new();
    let mut request = pending_decision(workspace);
    request.selection_mode = UserDecisionSelectionMode::Multiple;
    request.allow_freeform = true;
    let mut second = request.options[0].clone();
    second.id = "fast".into();
    request.options.push(second);
    let mut state = AppState::home(workspace, Vec::new());
    let snapshot = BackendEvent::Decisions {
        workspace,
        decisions: vec![request.clone()],
    };
    let _ = update(&mut state, AppEvent::Backend(snapshot.clone()));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    for key in [
        AppKey::Char(' '),
        AppKey::Down,
        AppKey::Char(' '),
        AppKey::Char(' '),
        AppKey::Char(' '),
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
    }
    let _ = update(&mut state, AppEvent::Backend(snapshot));
    assert!(
        matches!(update(&mut state, AppEvent::Key(AppKey::Enter)).as_slice(),
        [Effect::ResolveDecision { answer: UserDecisionAnswer::Options { option_ids, .. }, .. }] if option_ids == &["safe", "fast"])
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    for key in [
        AppKey::Char('a'),
        AppKey::Char(' '),
        AppKey::Paste("b".into()),
        AppKey::Backspace,
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
    }
    assert!(
        matches!(update(&mut state, AppEvent::Key(AppKey::Enter)).as_slice(),
        [Effect::ResolveDecision { answer: UserDecisionAnswer::Freeform { text }, .. }] if text == "a")
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    assert!(
        matches!(update(&mut state, AppEvent::Key(AppKey::Enter)).as_slice(),
        [Effect::ResolveDecision { answer: UserDecisionAnswer::Options { option_ids, .. }, .. }] if option_ids.len() == 2)
    );
    for key in [AppKey::Left, AppKey::Right, AppKey::Up, AppKey::Down] {
        let _ = update(&mut state, AppEvent::Key(key));
    }
    let editor = state.decision_overlay().unwrap().editor().unwrap();
    assert_eq!(editor.context_column(), 8);
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::DecisionResolved {
            workspace,
            decision_id: request.decision_id,
        }),
    );
    assert!(state.decision_overlay().is_none());
}

#[test]
fn malformed_multiple_decision_without_options_cannot_toggle_or_submit() {
    // The daemon rejects this request, but the UI must also stay inert if an
    // incomplete or malformed snapshot reaches its projection boundary.
    let workspace = WorkspaceId::new();
    let mut request = pending_decision(workspace);
    request.selection_mode = UserDecisionSelectionMode::Multiple;
    request.options.clear();
    let mut editor = DecisionEditor::new(request);
    assert_eq!(
        update_decision_editor(workspace, &mut editor, AppKey::Char(' ')),
        [] as [Effect; 0]
    );
    assert!(editor.checked_options.is_empty());
    assert_eq!(
        update_decision_editor(workspace, &mut editor, AppKey::Enter),
        [] as [Effect; 0]
    );
    assert!(editor.error().is_some());
}

#[test]
fn decision_confirmation_revalidates_expiry_before_sending() {
    let workspace = WorkspaceId::new();
    let mut request = pending_decision(workspace);
    request.require_confirmation = true;
    let mut editor = DecisionEditor::new(request);
    assert_eq!(
        update_decision_editor(workspace, &mut editor, AppKey::Enter),
        [] as [Effect; 0]
    );
    assert!(editor.confirmation().is_some());
    editor.decision.expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
    assert_eq!(
        update_decision_editor(workspace, &mut editor, AppKey::Enter),
        [] as [Effect; 0]
    );
    assert!(editor.error().is_some());
    assert!(editor.confirmation().is_some());
}

#[test]
fn decision_arrows_traverse_choices_comment_and_freeform_without_losing_drafts() {
    for multiple in [false, true] {
        for comment in [false, true] {
            for freeform in [false, true] {
                let workspace = WorkspaceId::new();
                let mut request = pending_decision(workspace);
                request.allow_comment = comment;
                request.allow_freeform = freeform;
                if multiple {
                    request.selection_mode = UserDecisionSelectionMode::Multiple;
                }
                let mut second = request.options[0].clone();
                second.id = "second".into();
                request.options.push(second);
                let mut editor = DecisionEditor::new(request);
                let key = |editor: &mut DecisionEditor, key| {
                    decision::update_decision_editor(workspace, editor, key)
                };
                key(&mut editor, AppKey::Up);
                assert_eq!(editor.selected_option, 0);
                key(&mut editor, AppKey::Down);
                assert_eq!(editor.selected_option, 1);
                if multiple {
                    key(&mut editor, AppKey::Char(' '));
                }
                if comment {
                    key(&mut editor, AppKey::Down);
                    assert!(editor.input_comment);
                    key(&mut editor, AppKey::Paste("note".into()));
                }
                if freeform {
                    key(&mut editor, AppKey::Down);
                    assert!(editor.input_freeform);
                    key(&mut editor, AppKey::Paste("answer 🐇".into()));
                    assert!(matches!(key(&mut editor, AppKey::Enter).as_slice(),
                        [Effect::ResolveDecision {answer: UserDecisionAnswer::Freeform {text}, ..}] if text == "answer 🐇"));
                }
                key(&mut editor, AppKey::Down);
                assert_eq!(editor.input_freeform, freeform);
                assert_eq!(editor.input_comment, comment && !freeform);
                if freeform {
                    key(&mut editor, AppKey::Up);
                }
                if comment {
                    assert!(editor.input_comment);
                    assert_eq!(editor.comment, "note");
                    key(&mut editor, AppKey::Up);
                }
                assert!(!editor.input_freeform && !editor.input_comment);
                assert_eq!(editor.selected_option, 1);
                assert_eq!(editor.freeform, if freeform { "answer 🐇" } else { "" });
                assert_eq!(editor.option_checked("second"), multiple);
                assert!(
                    matches!(key(&mut editor, AppKey::Enter).as_slice(),
                    [Effect::ResolveDecision {answer: UserDecisionAnswer::Option {option_id, ..}, ..}] if option_id == "second")
                        || multiple
                );
            }
        }
    }
}

#[test]
fn decision_inputs_return_to_each_selected_answer_without_changing_it() {
    for comment in [false, true] {
        for selected in 0..3 {
            let workspace = WorkspaceId::new();
            let mut request = pending_decision(workspace);
            request.allow_comment = comment;
            request.allow_freeform = true;
            request.options = (0..3)
                .map(|index| {
                    let mut option = request.options[0].clone();
                    option.id = format!("answer-{index}");
                    option
                })
                .collect();
            let mut editor = DecisionEditor::new(request);
            editor.selected_option = selected;
            update_decision_editor(workspace, &mut editor, AppKey::Tab);
            update_decision_editor(workspace, &mut editor, AppKey::Paste("draft".into()));
            if comment {
                assert!(
                    matches!(update_decision_editor(workspace, &mut editor, AppKey::Enter).as_slice(),
                    [Effect::ResolveDecision {answer: UserDecisionAnswer::Option {option_id, comment: Some(note)}, ..}]
                    if option_id == &format!("answer-{selected}") && note == "draft")
                );
            }
            update_decision_editor(workspace, &mut editor, AppKey::Up);
            assert_eq!(editor.selected_option, selected);
            assert!(!editor.input_comment && !editor.input_freeform);
            assert!(
                matches!(update_decision_editor(workspace, &mut editor, AppKey::Enter).as_slice(),
                [Effect::ResolveDecision {answer: UserDecisionAnswer::Option {option_id, ..}, ..}]
                if option_id == &format!("answer-{selected}"))
            );
        }
    }
}

mod decision_inbox {
    use super::*;

    fn saved(workspace: WorkspaceId) -> UserDecision {
        let mut answer = pending_decision(workspace);
        answer.status = UserDecisionStatus::Resolved;
        answer.answer = Some(UserDecisionAnswer::Option {
            option_id: answer.options[0].id.clone(),
            comment: Some("Only staging".into()),
        });
        answer
    }

    fn snapshot(state: &mut AppState, decisions: Vec<UserDecision>) {
        let workspace = state.workspace;
        let _ = update(
            state,
            AppEvent::Backend(BackendEvent::Decisions {
                workspace,
                decisions,
            }),
        );
    }

    #[test]
    fn decision_completion_rejects_old_pending_reads_across_workspace_switches() {
        for switch_workspace in [false, true] {
            let workspace = WorkspaceId::new();
            let question = pending_decision(WorkspaceId::new());
            let owner = question.owner.workspace_id;
            let id = question.decision_id;
            let mut state = AppState::home(workspace, vec![]);
            snapshot(&mut state, vec![question.clone()]);
            let effects = update(&mut state, AppEvent::Key(AppKey::Enter));
            assert!(
                matches!(effects.as_slice(), [Effect::ResolveDecision { workspace, decision_id, .. }]
                if *workspace == owner && *decision_id == id)
            );
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::DecisionResolved {
                    workspace: owner,
                    decision_id: id,
                }),
            );
            assert!(state.overlay().is_none());
            if switch_workspace {
                let retained = state.decision_snapshot();
                state = AppState::home(WorkspaceId::new(), vec![]);
                let _ = update(&mut state, AppEvent::RestoreDecisions(retained));
            }
            // Failure is not evidence that the in-flight pending read is gone.
            let active = state.workspace;
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::DecisionsUnavailable { workspace: active }),
            );
            for _ in 0..3 {
                snapshot(&mut state, vec![question.clone()]);
                assert_eq!(state.decisions(), []);
                assert!(state.unread_decision_ids().is_empty());
                assert!(state.overlay().is_none());
                assert_eq!(state.decision_completions.len(), 1);
            }
            let mut answered = question;
            answered.status = UserDecisionStatus::Resolved;
            answered.answer = Some(UserDecisionAnswer::Option {
                option_id: answered.options[0].id.clone(),
                comment: None,
            });
            snapshot(&mut state, vec![answered.clone()]);
            assert_eq!(state.decision_answers(), std::slice::from_ref(&answered));
            assert!(state.decision_completions.is_empty());
            assert!(state.overlay().is_none());
            snapshot(&mut state, vec![]);
            assert_eq!(state.decision_answers(), []);
            assert!(state.overlay().is_none());
        }
    }

    #[test]
    fn decision_discard_rejects_old_answers_until_the_inbox_confirms_removal() {
        let workspace = WorkspaceId::new();
        let answer = saved(WorkspaceId::new());
        let owner = answer.owner.workspace_id;
        let id = answer.decision_id;
        let mut state = AppState::home(workspace, vec![]);
        snapshot(&mut state, vec![answer.clone()]);
        for key in [AppKey::OpenDecisions, AppKey::Enter, AppKey::Char('d')] {
            let _ = update(&mut state, AppEvent::Key(key));
        }
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::Enter)),
            vec![Effect::DiscardDecision {
                workspace: owner,
                decision_id: id
            }]
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DecisionDiscarded {
                workspace: owner,
                decision_id: id,
            }),
        );
        let retained = state.decision_snapshot();
        state = AppState::home(WorkspaceId::new(), vec![]);
        let _ = update(&mut state, AppEvent::RestoreDecisions(retained));
        for _ in 0..3 {
            snapshot(&mut state, vec![answer.clone()]);
            assert_eq!(state.decision_answers(), []);
            assert!(state.overlay().is_none());
            assert_eq!(state.decision_completions.len(), 1);
        }
        snapshot(&mut state, vec![]);
        assert!(state.decision_completions.is_empty());
        let fresh_answer = saved(owner);
        snapshot(&mut state, vec![fresh_answer.clone()]);
        assert_eq!(
            state.decision_answers(),
            std::slice::from_ref(&fresh_answer)
        );
        assert!(state.overlay().is_none());
    }

    #[test]
    fn decision_completions_require_success_and_leave_new_questions_actionable() {
        let workspace = WorkspaceId::new();
        let question = pending_decision(workspace);
        let id = question.decision_id;
        let fresh = pending_decision(workspace);
        let mut state = AppState::home(workspace, vec![]);
        snapshot(&mut state, vec![question.clone()]);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DecisionResolved {
                workspace: WorkspaceId::new(),
                decision_id: id,
            }),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DecisionError {
                workspace,
                decision_id: id,
                error: SafeError {
                    message: SafeMessage::new("Try again"),
                    error_id: "retry".into(),
                },
            }),
        );
        assert!(state.decision_completions.is_empty());
        snapshot(&mut state, vec![question.clone()]);
        assert_eq!(state.decisions(), std::slice::from_ref(&question));
        assert!(
            matches!(update(&mut state, AppEvent::Key(AppKey::Enter)).as_slice(),
            [Effect::ResolveDecision { decision_id, .. }] if *decision_id == id)
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DecisionResolved {
                workspace,
                decision_id: id,
            }),
        );
        snapshot(&mut state, vec![question, fresh.clone()]);
        assert_eq!(state.decisions(), std::slice::from_ref(&fresh));
        assert_eq!(
            state.unread_decision_ids(),
            &BTreeSet::from([fresh.decision_id])
        );
        assert_eq!(
            state
                .decision_overlay()
                .unwrap()
                .editor()
                .unwrap()
                .decision(),
            &fresh
        );
        assert_eq!(state.decision_completions.len(), 1);
        // A full observation without the settled ID also releases its marker.
        snapshot(&mut state, vec![fresh]);
        assert!(state.decision_completions.is_empty());
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One human interaction covers inspection, cancellation, failure, retry, and confirmed disposal.
    fn decision_inbox_saved_answers_are_quiet_read_only_and_require_explicit_disposal() {
        let workspace = WorkspaceId::new();
        let foreign = WorkspaceId::new();
        let answer = saved(foreign);
        let mut state = AppState::home(workspace, vec![]);
        let mut cancelled = pending_decision(workspace);
        cancelled.status = UserDecisionStatus::Cancelled;
        let mut expired = pending_decision(workspace);
        expired.status = UserDecisionStatus::Expired;
        snapshot(&mut state, vec![answer.clone(), cancelled, expired]);
        assert_eq!(state.decisions(), []);
        assert_eq!(state.decision_answers(), std::slice::from_ref(&answer));
        assert!(state.unread_decisions.is_empty());
        assert!(state.overlay().is_none());
        let retained = state.decision_snapshot();
        let mut restored = AppState::home(WorkspaceId::new(), vec![]);
        let _ = update(&mut restored, AppEvent::RestoreDecisions(retained));
        assert_eq!(restored.decision_answers(), std::slice::from_ref(&answer));

        let _ = open_decisions(&mut state, None);
        assert!(state.decision_overlay().unwrap().editor().is_none());
        assert!(state.decision_overlay().unwrap().show_answers());
        let _ = update_decisions_overlay(&mut state, AppKey::Tab);
        assert!(!state.decision_overlay().unwrap().show_answers());
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Enter),
            [] as [Effect; 0]
        );
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Tab),
            vec![Effect::RefreshDecisions { workspace }]
        );
        assert!(state.decision_overlay().unwrap().show_answers());
        for key in [AppKey::Down, AppKey::Up, AppKey::Enter] {
            assert_eq!(update_decisions_overlay(&mut state, key), [] as [Effect; 0]);
        }
        for key in [
            AppKey::Enter,
            AppKey::SubmitDecision,
            AppKey::Paste("overwrite".into()),
            AppKey::SetDecisionFreeform("overwrite".into()),
            AppKey::Char('x'),
            AppKey::Tab,
        ] {
            assert_eq!(update_decisions_overlay(&mut state, key), [] as [Effect; 0]);
        }
        assert_eq!(
            state
                .decision_overlay()
                .unwrap()
                .editor()
                .unwrap()
                .decision(),
            &answer
        );
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Char('d')),
            [] as [Effect; 0]
        );
        assert!(
            state
                .decision_overlay()
                .unwrap()
                .editor()
                .unwrap()
                .discard_confirmation()
        );
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Escape),
            [] as [Effect; 0]
        );
        assert!(
            !state
                .decision_overlay()
                .unwrap()
                .editor()
                .unwrap()
                .discard_confirmation()
        );
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Enter),
            [] as [Effect; 0]
        );
        let _ = update_decisions_overlay(&mut state, AppKey::Char('d'));
        let expected = vec![Effect::DiscardDecision {
            workspace: foreign,
            decision_id: answer.decision_id,
        }];
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Enter),
            expected
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DecisionError {
                workspace: foreign,
                decision_id: answer.decision_id,
                error: SafeError {
                    message: SafeMessage::new("Try again"),
                    error_id: "retry".into(),
                },
            }),
        );
        snapshot(&mut state, vec![answer.clone()]);
        assert_eq!(state.decision_answers(), std::slice::from_ref(&answer));
        assert!(
            state
                .decision_overlay()
                .unwrap()
                .editor()
                .unwrap()
                .error()
                .is_some()
        );
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Enter),
            expected
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DecisionDiscarded {
                workspace: foreign,
                decision_id: answer.decision_id,
            }),
        );
        assert_eq!(state.decision_answers(), []);
        assert!(state.overlay().is_none());
    }

    #[test]
    fn decision_inbox_tracks_remote_resolution_ack_and_exact_selection() {
        let workspace = WorkspaceId::new();
        let mut question = pending_decision(workspace);
        let id = question.decision_id;
        let mut state = AppState::home(workspace, vec![]);
        snapshot(&mut state, vec![question.clone()]);
        assert!(state.decision_overlay().unwrap().editor().is_some());
        question.status = UserDecisionStatus::Resolved;
        question.answer = saved(workspace).answer;
        snapshot(&mut state, vec![question.clone()]);
        assert!(state.decision_overlay().unwrap().show_answers());
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Enter),
            [] as [Effect; 0]
        );
        assert_eq!(
            state
                .decision_overlay()
                .unwrap()
                .editor()
                .unwrap()
                .decision(),
            &question
        );
        let _ = update_decisions_overlay(&mut state, AppKey::Escape);
        let _ = update_decisions_overlay(&mut state, AppKey::Tab);
        assert!(!state.decision_overlay().unwrap().show_answers());
        let _ = open_decisions(&mut state, Some(id));
        snapshot(&mut state, vec![question]);
        assert!(state.decision_overlay().unwrap().show_answers());
        assert_eq!(
            state
                .decision_overlay()
                .unwrap()
                .editor()
                .unwrap()
                .decision()
                .decision_id,
            id
        );
        snapshot(&mut state, vec![]);
        assert!(state.decision_overlay().unwrap().editor().is_none());
        assert!(state.decision_overlay().unwrap().request_error().is_some());
        assert_eq!(
            update_decisions_overlay(&mut state, AppKey::Char('d')),
            [] as [Effect; 0]
        );
        assert_eq!(state.decision_answers(), []);
    }
}

#[test]
fn editor_completions_after_closing_do_not_reopen_the_editor() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    for event in [
        BackendEvent::EnvironmentLoaded {
            scope: EnvScope::Workspace,
            entries: Vec::new(),
            inherited: Vec::new(),
        },
        BackendEvent::EnvironmentSaved {
            scope: EnvScope::Workspace,
            entries: Vec::new(),
            inherited: Vec::new(),
        },
        BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Workspace,
            source: "version = 1".into(),
        },
        BackendEvent::RolesError {
            scope: RoleEditorScope::Workspace,
            error: SafeError {
                message: SafeMessage::new("roles unavailable"),
                error_id: "test".into(),
            },
        },
    ] {
        assert_eq!(
            update(&mut state, AppEvent::Backend(event)),
            [] as [Effect; 0]
        );
        assert!(state.environment_editor().is_none());
        assert!(state.role_editor().is_none());
        assert_eq!(state.overlay(), None);
    }
}

#[test]
fn environment_loading_and_saving_preserve_the_draft_against_edit_and_open_keys() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenEnvironment));
    for saving in [false, true] {
        if saving {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                    scope: EnvScope::Workspace,
                    entries: vec![EnvironmentEntry {
                        name: "KEY".into(),
                        value: "value".into(),
                    }],
                    inherited: Vec::new(),
                }),
            );
            assert!(matches!(
                update(&mut state, AppEvent::Key(AppKey::SaveEnvironment)).as_slice(),
                [Effect::SaveEnvironment { .. }]
            ));
        }
        let draft = state.environment_editor().unwrap().draft().to_owned();
        for key in [
            AppKey::Char('x'),
            AppKey::Backspace,
            AppKey::Paste("new".into()),
            AppKey::Enter,
            AppKey::OpenEnvironment,
            AppKey::OpenNotes,
        ] {
            assert_eq!(update(&mut state, AppEvent::Key(key)), [] as [Effect; 0]);
            assert_eq!(state.environment_editor().unwrap().draft(), draft);
        }
        assert_eq!(state.environment_editor().unwrap().is_saving(), saving);
        assert_eq!(state.environment_editor().unwrap().is_loading(), !saving);
    }
}

#[test]
fn a_stale_decision_scroll_does_not_move_another_overlay() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    let interactions = state.interaction_count;
    assert_eq!(
        update(
            &mut state,
            AppEvent::DecisionScrolled {
                decision_id: usagi_core::domain::id::UserDecisionId::new(),
                offset: 42,
            }
        ),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::Overview));
    assert_eq!(state.interaction_count, interactions);
}

#[test]
fn role_editor_supports_caret_navigation_scrolling_and_escape_close_confirm() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());

    // Guard when overlay is Roles without an active RoleEditor.
    state.overlay = Some(Overlay::Roles);
    state.role_editor = None;
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('a'))),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), None);

    // Open and load multi-line TOML.
    state.overlay = Some(Overlay::Roles);
    state.role_editor = Some(RoleEditor::loading(RoleEditorScope::Global));
    let long_source = (0..20)
        .map(|index| format!("line-{index:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Global,
            source: long_source,
        }),
    );
    assert!(!state.role_editor().unwrap().is_dirty());
    assert!(state.role_editor().unwrap().scroll_top() > 0);

    for key in [
        AppKey::PageUp,
        AppKey::PageUp,
        AppKey::PageDown,
        AppKey::Up,
        AppKey::Down,
        AppKey::Home,
        AppKey::End,
        AppKey::CtrlA,
        AppKey::Right,
        AppKey::Left,
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
    }
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::BackTab)),
        vec![Effect::LoadRoles {
            scope: RoleEditorScope::Workspace,
        }]
    );
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Workspace,
            source: "abc\ndef".into(),
        }),
    );
    for key in [
        AppKey::Home,
        AppKey::Delete,
        AppKey::Char('\0'),
        AppKey::CtrlX,
        AppKey::Char('X'),
        AppKey::Enter,
        AppKey::Paste("😀".into()),
        AppKey::Backspace,
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
    }
    assert!(state.role_editor().unwrap().is_dirty());
    assert!(state.role_editor().unwrap().cursor() > 0);

    // Dirty Escape opens close_confirm; exercise all choice keys and save+close.
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    assert_eq!(
        state.role_editor().unwrap().close_confirm(),
        Some(NoteCloseChoice::KeepEditing)
    );
    for (key, expected) in [
        (AppKey::Left, Some(NoteCloseChoice::Discard)),
        (AppKey::BackTab, Some(NoteCloseChoice::Save)),
        (AppKey::Right, Some(NoteCloseChoice::Discard)),
        (AppKey::Tab, Some(NoteCloseChoice::KeepEditing)),
        (AppKey::PageUp, Some(NoteCloseChoice::KeepEditing)),
        (AppKey::Char('k'), None),
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
        assert_eq!(state.role_editor().unwrap().close_confirm(), expected);
    }

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.role_editor().unwrap().close_confirm(), None);

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let effects = update(&mut state, AppEvent::Key(AppKey::Char('s')));
    assert!(matches!(effects.as_slice(), [Effect::SaveRoles { .. }]));
    assert!(state.role_editor().unwrap().is_saving());
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Workspace,
            source: "saved".into(),
        }),
    );
    assert_eq!(state.overlay(), None);
    assert!(state.role_editor().is_none());
}

#[test]
fn role_editor_scope_switch_confirmation_handles_discard_save_and_error() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());

    // Dirty Tab triggers SwitchScope confirmation: Enter on Discard switches scope.
    state.overlay = Some(Overlay::Roles);
    state.role_editor = Some(RoleEditor::loading(RoleEditorScope::Global));
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Global,
            source: "base".into(),
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('!')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    assert_eq!(
        state.role_editor().unwrap().close_confirm(),
        Some(NoteCloseChoice::KeepEditing)
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Left));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        vec![Effect::LoadRoles {
            scope: RoleEditorScope::Workspace,
        }]
    );

    // Dirty ToggleRoleScope + Enter on Save saves and then loads Global on RolesLoaded.
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Workspace,
            source: "ws".into(),
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('?')));
    let _ = update(&mut state, AppEvent::Key(AppKey::ToggleRoleScope));
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    let effects = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert!(matches!(effects.as_slice(), [Effect::SaveRoles { .. }]));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Backend(BackendEvent::RolesLoaded {
                scope: RoleEditorScope::Workspace,
                source: "ws?".into(),
            }),
        ),
        vec![Effect::LoadRoles {
            scope: RoleEditorScope::Global,
        }]
    );

    // RolesError clears pending_close; dirty Escape + 'd' discards and closes.
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesLoaded {
            scope: RoleEditorScope::Global,
            source: "g".into(),
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('1')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('s')));
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RolesError {
            scope: RoleEditorScope::Global,
            error: SafeError {
                message: SafeMessage::new("invalid"),
                error_id: "err".into(),
            },
        }),
    );
    assert!(state.role_editor().unwrap().error().is_some());
    assert_eq!(state.role_editor().unwrap().close_confirm(), None);
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('d')));
    assert_eq!(state.overlay(), None);
}

#[test]
fn environment_editor_supports_caret_keys_unified_tab_and_close_confirmation() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let load_global = |state: &mut AppState| {
        state.overlay = Some(Overlay::Environment);
        state.environment_editor = Some(EnvironmentEditor::loading(EnvScope::Global));
        for busy_key in [AppKey::Delete, AppKey::Home, AppKey::End] {
            let _ = update(state, AppEvent::Key(busy_key));
        }
        let _ = update(
            state,
            AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                scope: EnvScope::Global,
                entries: vec![EnvironmentEntry {
                    name: "FOO".into(),
                    value: "bar".into(),
                }],
                inherited: Vec::new(),
            }),
        );
    };

    load_global(&mut state);
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    assert_eq!(state.overlay(), None);

    load_global(&mut state);
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    assert!(state.environment_editor().unwrap().is_save_focused());
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab));
    assert!(!state.environment_editor().unwrap().is_save_focused());

    for key in [
        AppKey::Home,
        AppKey::Delete,
        AppKey::Char('F'),
        AppKey::End,
        AppKey::Char('2'),
        AppKey::CtrlA,
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
    }
    assert!(state.environment_editor().unwrap().is_dirty());

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    assert_eq!(
        state.environment_editor().unwrap().close_confirm(),
        Some(NoteCloseChoice::KeepEditing)
    );
    for key in [
        AppKey::Left,
        AppKey::Right,
        AppKey::Tab,
        AppKey::BackTab,
        AppKey::PageUp,
        AppKey::Char('k'),
    ] {
        let _ = update(&mut state, AppEvent::Key(key));
    }
    assert_eq!(state.environment_editor().unwrap().close_confirm(), None);

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.environment_editor().unwrap().close_confirm(), None);

    for save_keys in [vec![AppKey::Char('s')], vec![AppKey::Tab, AppKey::Enter]] {
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let mut effects = Vec::new();
        for key in save_keys {
            effects = update(&mut state, AppEvent::Key(key));
        }
        assert!(matches!(
            effects.as_slice(),
            [Effect::SaveEnvironment { .. }]
        ));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::EnvironmentError {
                scope: EnvScope::Global,
                error: SafeError {
                    message: SafeMessage::new("bad"),
                    error_id: "env-err".into(),
                },
            }),
        );
        assert_eq!(state.environment_editor().unwrap().close_confirm(), None);
    }

    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Left));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.overlay(), None);

    let _ = update(&mut state, AppEvent::Key(AppKey::OpenEnvironment));
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::EnvironmentLoaded {
            scope: EnvScope::Workspace,
            entries: Vec::new(),
            inherited: Vec::new(),
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('A')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('d')));
    assert_eq!(state.overlay(), None);
}

#[test]
fn daemon_stop_confirmation_covers_all_arms() {
    let (workspace, session, _) = ids();
    let mut restart_state = AppState::home(workspace, vec![session]);
    restart_state.overlay = Some(Overlay::Daemon);
    let effects = update(&mut restart_state, AppEvent::Key(AppKey::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::DaemonControl {
            action: DaemonAction::Restart,
            ..
        }]
    ));

    let mut state = AppState::home(workspace, vec![session]);

    // Daemon Stop confirmation via both 'x' and Enter on Stop.
    state.overlay = Some(Overlay::Daemon);
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab)); // Restart -> Start
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab)); // Start -> Stop
    assert_eq!(state.daemon_control().selected(), DaemonAction::Stop);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.daemon_control().confirming_stop(), Some(false));
    let _ = update(&mut state, AppEvent::Key(AppKey::PageUp)); // ignored
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter)); // [ no ] cancels
    assert_eq!(state.daemon_control().confirming_stop(), None);

    let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
    assert_eq!(state.daemon_control().confirming_stop(), Some(false));
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    assert_eq!(state.daemon_control().confirming_stop(), Some(true));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    assert_eq!(state.daemon_control().confirming_stop(), None);

    let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Left));
    let effects = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::DaemonControl {
            action: DaemonAction::Stop,
            ..
        }]
    ));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
}

#[test]
fn decision_close_confirmation_and_reverse_backtab_cover_all_arms() {
    fn editor(state: &AppState) -> &super::DecisionEditor {
        state.decision_overlay().unwrap().editor().unwrap()
    }

    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);

    // Decision editor dirty Esc close confirmation + reverse BackTab / forward Tab cycling.
    let mut decision = pending_decision(workspace);
    decision.allow_comment = true;
    decision.allow_freeform = true;
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::Decisions {
            workspace,
            decisions: vec![decision],
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab)); // Options -> Freeform
    assert!(editor(&state).input_freeform());
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab)); // Freeform -> Comment
    assert!(editor(&state).input_comment());
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab)); // Comment -> Options
    assert!(!editor(&state).input_comment() && !editor(&state).input_freeform());
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab)); // Options -> Comment
    assert!(editor(&state).input_comment());
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('n')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    assert_eq!(
        editor(&state).close_confirm(),
        Some(NoteCloseChoice::KeepEditing)
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Left));
    let _ = update(&mut state, AppEvent::Key(AppKey::Right));
    let _ = update(&mut state, AppEvent::Key(AppKey::PageUp)); // ignored
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('k')));
    assert_eq!(
        state
            .decision_overlay()
            .unwrap()
            .editor()
            .unwrap()
            .close_confirm(),
        None
    );

    // Enter on KeepEditing keeps editor open.
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert!(state.decision_overlay().unwrap().editor().is_some());

    // 's' submits decision.
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let effects = update(&mut state, AppEvent::Key(AppKey::Char('s')));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResolveDecision { .. }]
    ));

    // Enter on Save submits decision.
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab)); // Save
    let effects = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResolveDecision { .. }]
    ));

    // Enter on Discard closes editor back to list; BackTab toggles show_answers.
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Left)); // Discard
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert!(state.decision_overlay().unwrap().editor().is_none());
    let effects = update(&mut state, AppEvent::Key(AppKey::BackTab));
    assert!(matches!(
        effects.as_slice(),
        [Effect::RefreshDecisions { .. }]
    ));

    // Re-open decision editor, type comment, Escape + 'd' discards back to list.
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('d')));
    assert!(state.decision_overlay().unwrap().editor().is_none());
}

#[test]
fn create_session_backtab_live_validation_artifact_preview_and_notes_keys_work() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);

    // CreateSessionForm BackTab reverse role cycle + live invalid PR/Issue validation.
    state.role_catalog = SessionRoleCatalog {
        default: Some(usagi_core::domain::role::RoleId::new("worker").unwrap()),
        roles: vec![
            RoleChoice {
                id: usagi_core::domain::role::RoleId::new("worker").unwrap(),
                summary: "Worker".into(),
            },
            RoleChoice {
                id: usagi_core::domain::role::RoleId::new("reviewer").unwrap(),
                summary: "Reviewer".into(),
            },
            RoleChoice {
                id: usagi_core::domain::role::RoleId::new("manager").unwrap(),
                summary: "Manager".into(),
            },
        ],
    };
    let _ = update(&mut state, AppEvent::Key(AppKey::CtrlA));
    let initial_role = state
        .create_session_form()
        .unwrap()
        .selected_role()
        .map(|choice| choice.id.clone());
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab));
    assert_ne!(
        state
            .create_session_form()
            .unwrap()
            .selected_role()
            .map(|choice| choice.id.clone()),
        initial_role
    );
    for ch in "pr#0".chars() {
        let _ = update(&mut state, AppEvent::Key(AppKey::Char(ch)));
    }
    assert!(state.create_session_form().unwrap().error().is_some());
    let _ = update(&mut state, AppEvent::Key(AppKey::Backspace));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('5')));
    assert!(state.create_session_form().unwrap().error().is_none());
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));

    // open_artifact_path directly opens PreviewOverlay for Root and Session without panic.
    let effects = update(
        &mut state,
        AppEvent::OpenArtifact {
            target: Target::Root(workspace),
            path: "README.md".into(),
        },
    );
    assert!(matches!(effects.as_slice(), [Effect::Artifact { .. }]));
    assert_eq!(state.overlay(), Some(Overlay::Preview));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));

    let effects = update(
        &mut state,
        AppEvent::OpenArtifact {
            target: Target::Session(session),
            path: "notes.md".into(),
        },
    );
    assert!(matches!(effects.as_slice(), [Effect::Artifact { .. }]));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));

    // Notes editor End, Delete, BackTab, and 'k' in confirmation.
    state.selected = Selection::Target(Target::Session(session));
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenNotes));
    let request_id = state.note_editor().unwrap().request_id();
    let scratchpad = Scratchpad {
        note: Some("hello".into()),
        ..Scratchpad::default()
    };
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::NotesLoaded {
            request_id,
            target: Target::Session(session),
            scratchpad,
        }),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Home));
    let _ = update(&mut state, AppEvent::Key(AppKey::Delete));
    let _ = update(&mut state, AppEvent::Key(AppKey::End));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('!')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::BackTab));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('k')));
    assert_eq!(state.overlay(), Some(Overlay::Notes));
}
