//! closeup の振る舞いを固定するテスト。

#![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract

use super::*;

#[test]
fn presentation_messages_are_bounded_and_terminal_safe() {
    let raw = format!("  failed\n\t\u{1b}[31m\u{202e}{}", "x".repeat(300));
    let safe = SafeMessage::new(&raw);
    let notice = Notice::new(raw);

    for message in [safe.as_str(), notice.message.as_str()] {
        assert!(presentation_text_is_safe(message));
        assert!(!message.starts_with(' '));
        assert!(message.chars().count() <= MAX_PRESENTATION_MESSAGE_CHARS);
        assert!(message.contains('\u{fffd}'));
        assert!(message.ends_with('…'));
    }

    assert_eq!(SafeMessage::new("  ready\n\t ").as_str(), "ready");
    assert_eq!(Notice::new("\n\t ").message, "");
}

#[test]
fn terminal_arguments_normalize_open_and_reject_untrusted_input() {
    assert_eq!(terminal_arguments("").unwrap(), "open");
    assert_eq!(terminal_arguments(" open ").unwrap(), "open");
    assert_eq!(terminal_arguments("new").unwrap(), "new");
    assert_eq!(
        terminal_arguments("--command sh").unwrap_err().message,
        "terminal accepts only `open` or `new`"
    );
}

#[test]
fn management_classifier_preserves_closeup_control_chords() {
    let ctrl_a = |code| {
        LiveInput::Key(crate::usecase::terminal_input::KeyEvent::new(
            code,
            crate::usecase::terminal_input::Modifiers {
                control: true,
                ..crate::usecase::terminal_input::Modifiers::default()
            },
            KeyEventKind::Press,
        ))
    };
    assert_eq!(
        classify_management_input(ctrl_a(KeyCode::Char('s'))),
        Some(AppKey::SaveRoles)
    );
    assert_eq!(
        classify_management_input(ctrl_a(KeyCode::Char('\u{1}'))),
        Some(AppKey::CtrlA)
    );
    assert_eq!(
        classify_management_input(ctrl_a(KeyCode::Char('a'))),
        Some(AppKey::CtrlA)
    );
    assert_eq!(
        classify_management_input(LiveInput::Key(
            crate::usecase::terminal_input::KeyEvent::new(
                KeyCode::Home,
                crate::usecase::terminal_input::Modifiers::default(),
                KeyEventKind::Press,
            )
        )),
        Some(AppKey::CtrlA)
    );
    for (code, expected) in [
        (KeyCode::PageUp, AppKey::PageUp),
        (KeyCode::PageDown, AppKey::PageDown),
    ] {
        assert_eq!(
            classify_management_input(LiveInput::Key(
                crate::usecase::terminal_input::KeyEvent::new(
                    code,
                    crate::usecase::terminal_input::Modifiers::default(),
                    KeyEventKind::Press,
                ),
            )),
            Some(expected),
        );
    }
    assert_eq!(
        classify_management_input(LiveInput::Key(
            crate::usecase::terminal_input::KeyEvent::new(
                KeyCode::Char('\u{f}'),
                crate::usecase::terminal_input::Modifiers::default(),
                KeyEventKind::Press,
            ),
        )),
        Some(AppKey::CtrlO)
    );
    for code in [KeyCode::Char('\u{f}'), KeyCode::Char('o')] {
        assert_eq!(classify_management_input(ctrl_a(code)), Some(AppKey::CtrlO));
    }
    for code in [KeyCode::Char('\u{e}'), KeyCode::Char('n')] {
        assert_eq!(classify_management_input(ctrl_a(code)), Some(AppKey::CtrlN));
    }
    for code in [KeyCode::Char('\u{10}'), KeyCode::Char('p')] {
        assert_eq!(classify_management_input(ctrl_a(code)), Some(AppKey::CtrlP));
    }
    for code in [KeyCode::Char('\u{18}'), KeyCode::Char('x')] {
        assert_eq!(classify_management_input(ctrl_a(code)), Some(AppKey::CtrlX));
    }
    assert_eq!(
        classify_management_input(LiveInput::Key(
            crate::usecase::terminal_input::KeyEvent::new(
                KeyCode::Char('X'),
                crate::usecase::terminal_input::Modifiers {
                    control: true,
                    shift: true,
                    ..crate::usecase::terminal_input::Modifiers::default()
                },
                KeyEventKind::Press,
            )
        )),
        Some(AppKey::CtrlX)
    );
}

#[test]
fn new_validation_rejects_terminal_and_direction_controls() {
    let clone_cases = [
        ("repository", NewValidationError::RepositoryInvalid),
        ("location", NewValidationError::LocationInvalid),
        ("directory", NewValidationError::DirectoryInvalid),
        ("branch", NewValidationError::BranchInvalid),
    ];
    for (field, expected) in clone_cases {
        let mut form = clone_form();
        match field {
            "repository" => form.repository = "https://example.com/unsafe\nrepo".to_owned(),
            "location" => form.location = "/work\u{7}/child".to_owned(),
            "directory" => form.directory = "app\u{202e}txt".to_owned(),
            "branch" => form.branch = "feature/\u{2066}name".to_owned(),
            _ => unreachable!(),
        }
        assert_eq!(validate_new_form(NewMode::Clone, &form), Err(expected));
    }

    let mut unsafe_path = existing_form();
    unsafe_path.path = "/work\r/existing".to_owned();
    assert_eq!(
        validate_new_form(NewMode::Existing, &unsafe_path),
        Err(NewValidationError::PathInvalid)
    );
    let mut unsafe_name = existing_form();
    unsafe_name.name.push('\u{202e}');
    assert_eq!(
        validate_new_form(NewMode::Existing, &unsafe_name),
        Err(NewValidationError::NameInvalid)
    );

    for (error, message) in [
        (
            NewValidationError::RepositoryInvalid,
            "repository URL must be a single safe line",
        ),
        (
            NewValidationError::LocationInvalid,
            "clone location must be a single safe line",
        ),
        (
            NewValidationError::BranchInvalid,
            "branch name must be a single safe line",
        ),
        (
            NewValidationError::PathInvalid,
            "directory path must be a single safe line",
        ),
        (
            NewValidationError::NameInvalid,
            "workspace name must be a single safe line",
        ),
    ] {
        assert_eq!(error.message(), message);
    }
}

#[test]
fn root_terminal_drawer_opens_root_shell_and_preserves_background_state() {
    let (workspace, first, second) = ids();
    let mut state = AppState::home(workspace, vec![first, second]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Down));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(
        &mut state,
        AppEvent::PaneTabAvailability {
            available: true,
            error: None,
        },
    );
    let background = (
        state.route(),
        state.selected(),
        state.active(),
        state.overlay(),
    );

    let effects = update(&mut state, AppEvent::Key(AppKey::ToggleRootTerminalDrawer));
    assert!(state.root_terminal_drawer_open());
    assert!(!state.root_terminal_full_height());
    assert!(!state.director_drawer_open());
    assert_eq!(
        effects.as_slice(),
        [Effect::OpenTerminal {
            target: Target::Root(workspace),
            operation_id: match &effects[0] {
                Effect::OpenTerminal { operation_id, .. } => *operation_id,
                _ => unreachable!(),
            },
            arguments: "open".to_owned(),
        }]
    );
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::ToggleRootTerminalFullHeight),
    );
    assert_eq!(effects, [] as [Effect; 0]);
    assert!(state.root_terminal_full_height());
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::ToggleRootTerminalFullHeight),
    );
    assert_eq!(effects, [] as [Effect; 0]);
    assert!(!state.root_terminal_full_height());
    for key in [AppKey::Up, AppKey::OpenOverview, AppKey::Escape] {
        assert_eq!(update(&mut state, AppEvent::Key(key)), [] as [Effect; 0]);
        assert!(state.root_terminal_drawer_open());
        assert_eq!(
            (
                state.route(),
                state.selected(),
                state.active(),
                state.overlay()
            ),
            background
        );
    }

    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::ToggleRootTerminalFullHeight),
    );
    assert!(state.root_terminal_full_height());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer)),
        [] as [Effect; 0]
    );
    assert!(!state.root_terminal_full_height());
    assert!(state.root_terminal_drawer_open());
    assert!(state.director_drawer_open());
    assert_eq!(
        state.workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Director)
    );
    assert_eq!(
        (
            state.route(),
            state.selected(),
            state.active(),
            state.overlay()
        ),
        background
    );

    // From Director the Shell toggle closes the open Shell; a second toggle
    // reopens and focuses it.
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::ToggleRootTerminalDrawer)),
        [] as [Effect; 0]
    );
    assert!(!state.root_terminal_drawer_open());
    let _ = update(&mut state, AppEvent::Key(AppKey::ToggleRootTerminalDrawer));
    assert_eq!(
        state.workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::OpenDirectorNew)),
        [] as [Effect; 0]
    );
    assert!(state.root_terminal_drawer_open());
    assert!(state.director_drawer_open());
    assert!(matches!(state.director_new(), DirectorNew::Choosing(_)));
}

#[test]
fn empty_root_terminal_drawer_closes_without_replaying_the_user_toggle() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);

    let effects = update(&mut state, AppEvent::Key(AppKey::ToggleRootTerminalDrawer));
    assert!(matches!(effects.as_slice(), [Effect::OpenTerminal { .. }]));
    assert_eq!(
        state.workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Terminal)
    );
    assert_eq!(
        update(&mut state, AppEvent::RootTerminalDrawerEmptied),
        [] as [Effect; 0]
    );
    assert!(!state.root_terminal_drawer_open());
    assert_eq!(state.workspace_drawer_focus(), None);

    let _ = update(&mut state, AppEvent::Key(AppKey::ToggleRootTerminalDrawer));
    let _ = update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
    assert_eq!(
        state.workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Director)
    );
    assert_eq!(
        update(&mut state, AppEvent::RootTerminalDrawerEmptied),
        [] as [Effect; 0]
    );
    assert!(!state.root_terminal_drawer_open());
    assert!(state.director_drawer_open());
    assert_eq!(
        state.workspace_drawer_focus(),
        Some(WorkspaceDrawerFocus::Director)
    );
}

#[test]
fn switch_ctrl_c_is_ignored_while_closeup_preserves_existing_quit_behavior() {
    let (workspace, session, _) = ids();
    let mut idle = AppState::home(workspace, Vec::new());
    assert_eq!(
        update(&mut idle, AppEvent::Key(AppKey::CtrlC)),
        [] as [Effect; 0]
    );
    assert_eq!(idle.route(), Route::Home(HomeMode::Switch));
    assert_eq!(idle.overlay(), None);

    let mut live = AppState::home(workspace, vec![session]);
    let _ = update(&mut live, AppEvent::LivePaneAvailability(true));
    let _ = update(&mut live, AppEvent::Key(AppKey::Enter));
    assert_eq!(live.route(), Route::Home(HomeMode::Closeup));
    assert!(live.has_live_pane());
    assert_eq!(
        update(&mut live, AppEvent::Key(AppKey::CtrlC)),
        [] as [Effect; 0]
    );
    assert_eq!(live.overlay(), Some(Overlay::QuitConfirmation));

    // Confirmation is deliberately immune to repeated quit chords.
    for key in [AppKey::CtrlC, AppKey::CtrlQ] {
        assert_eq!(update(&mut live, AppEvent::Key(key)), [] as [Effect; 0]);
        assert_eq!(live.overlay(), Some(Overlay::QuitConfirmation));
    }
    assert_eq!(
        update(&mut live, AppEvent::Key(AppKey::Char('Y'))),
        vec![Effect::Detach]
    );
    assert_eq!(live.overlay(), None);
}

#[test]
fn switch_ctrl_c_never_detaches_after_leaving_a_live_pane() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    let _ = update(&mut state, AppEvent::LivePaneAvailability(false));
    assert!(state.ctrl_c_grace());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlC)),
        [] as [Effect; 0]
    );
    assert!(state.ctrl_c_grace());

    let _ = update(&mut state, AppEvent::Key(AppKey::Down));
    assert!(!state.ctrl_c_grace());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlC)),
        [] as [Effect; 0]
    );
}

#[test]
fn live_pane_availability_reacts_on_the_edge_not_the_level() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    assert!(state.has_live_pane());
    assert_eq!(state.overlay(), None);

    // A quit confirmation over the live pane survives a re-sampled, unchanged
    // live level (the runtime resamples on every event).
    let _ = update(&mut state, AppEvent::Key(AppKey::CtrlC));
    assert_eq!(state.overlay(), Some(Overlay::QuitConfirmation));
    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    assert_eq!(state.overlay(), Some(Overlay::QuitConfirmation));

    // Leaving the pane arms the grace once; a repeated non-live level keeps it.
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('n')));
    let _ = update(&mut state, AppEvent::LivePaneAvailability(false));
    assert!(state.ctrl_c_grace());
    assert_eq!(state.overlay(), None);
    let _ = update(&mut state, AppEvent::LivePaneAvailability(false));
    assert!(state.ctrl_c_grace());
}

#[test]
fn a_pane_becoming_live_dismisses_only_the_unforced_closeup_launcher() {
    let (workspace, session, _) = ids();
    for forced in [false, true] {
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        if forced {
            let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
        assert_eq!(state.overlay(), Some(Overlay::Closeup));
        assert_eq!(state.closeup_action_forced, forced);
        if forced {
            // An explicit action over a live pane stays forced even while its
            // pane is interrupted and a replacement is becoming available.
            let _ = update(&mut state, AppEvent::LivePaneAvailability(false));
            assert_eq!(state.overlay(), Some(Overlay::Closeup));
        }

        assert_eq!(
            update(&mut state, AppEvent::LivePaneAvailability(true)),
            [] as [Effect; 0]
        );
        assert!(state.has_live_pane());
        assert_eq!(state.active(), Some(session));
        assert_eq!(state.route(), Route::Home(HomeMode::Closeup));
        assert_eq!(
            state.overlay(),
            forced.then_some(Overlay::Closeup),
            "only the unforced launcher should yield to the live pane"
        );
    }
}

/// Escape and Ctrl-C close only the Closeup action modal and return input to
/// the underlying Closeup, while Ctrl-Q stays inert like every other overlay.
#[test]
fn closeup_action_modal_returns_to_closeup_on_escape_and_ctrl_c() {
    let (workspace, session, _) = ids();
    for exit_key in [AppKey::Escape, AppKey::CtrlC] {
        // Enter Closeup on a session with no live pane, then explicitly
        // open its action modal.
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(state.route(), Route::Home(HomeMode::Closeup));
        assert_eq!(state.overlay(), None);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(state.overlay(), Some(Overlay::Closeup));

        // Ctrl-Q keeps the modal, matching the other overlays' swallow.
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::CtrlQ)),
            [] as [Effect; 0]
        );
        assert_eq!(state.overlay(), Some(Overlay::Closeup));

        // The exit key closes only the modal and lands on Closeup.
        assert_eq!(
            update(&mut state, AppEvent::Key(exit_key.clone())),
            [] as [Effect; 0]
        );
        assert_eq!(
            state.route(),
            Route::Home(HomeMode::Closeup),
            "{exit_key:?}"
        );
        assert_eq!(state.overlay(), None, "{exit_key:?}");
    }
}

#[test]
fn empty_closeup_uses_primary_shortcuts_and_enter_opens_actions() {
    let (workspace, session, _) = ids();
    let closeup = || {
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(state.route(), Route::Home(HomeMode::Closeup));
        assert_eq!(state.overlay(), None);
        state
    };

    let mut agent = closeup();
    assert!(matches!(
        update(&mut agent, AppEvent::Key(AppKey::Char('a'))).as_slice(),
        [Effect::LaunchAgent {
            session: Some(actual),
            ..
        }] if *actual == session
    ));
    assert_eq!(agent.overlay(), None);

    let mut terminal = closeup();
    assert!(matches!(
        update(&mut terminal, AppEvent::Key(AppKey::Char('t'))).as_slice(),
        [Effect::OpenTerminal {
            target: Target::Session(actual),
            arguments,
            ..
        }] if *actual == session && arguments == "open"
    ));
    assert_eq!(terminal.overlay(), None);

    let mut actions = closeup();
    assert_eq!(
        update(&mut actions, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(actions.overlay(), Some(Overlay::Closeup));
}

/// Even when the action modal is forced over a live pane, Escape and Ctrl-C
/// hand input back to that pane, and a trailing live resample does not
/// resurrect the overlay.
#[test]
fn closeup_forced_action_modal_returns_to_the_live_closeup() {
    let (workspace, session, _) = ids();
    for exit_key in [AppKey::Escape, AppKey::CtrlC] {
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        assert!(state.has_live_pane());
        assert_eq!(state.overlay(), None);

        // Force the action modal over the live pane, then exit it.
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
        assert_eq!(state.overlay(), Some(Overlay::Closeup));
        assert_eq!(
            update(&mut state, AppEvent::Key(exit_key.clone())),
            [] as [Effect; 0]
        );
        assert_eq!(
            state.route(),
            Route::Home(HomeMode::Closeup),
            "{exit_key:?}"
        );
        assert_eq!(state.overlay(), None, "{exit_key:?}");

        // A same-level live resample must not re-open the Closeup overlay.
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        assert_eq!(state.overlay(), None, "{exit_key:?}");
    }
}

/// A pane that never went live and loses its only (pending) tab restores the
/// empty Closeup. A failed launch also carries a safe reason there.
#[test]
fn failed_pane_launch_restores_empty_closeup_with_a_notice() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.overlay(), None);

    // The pending tab appears without changing overlay state.
    let _ = update(
        &mut state,
        AppEvent::PaneTabAvailability {
            available: true,
            error: None,
        },
    );
    assert_eq!(state.overlay(), None);

    // The launch failed: the pending tab is gone again, this time with a
    // safe reason attached.
    let _ = update(
        &mut state,
        AppEvent::PaneTabAvailability {
            available: false,
            error: Some("that agent CLI is not installed".to_owned()),
        },
    );
    assert_eq!(state.overlay(), None);
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("that agent CLI is not installed")
    );
}

/// A clean pane exit restores the empty Closeup without a synthesized notice.
#[test]
fn clean_pane_exit_restores_empty_closeup_without_a_notice() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(
        &mut state,
        AppEvent::PaneTabAvailability {
            available: true,
            error: None,
        },
    );
    assert_eq!(state.overlay(), None);
    assert!(state.notice().is_none());

    let _ = update(
        &mut state,
        AppEvent::PaneTabAvailability {
            available: false,
            error: None,
        },
    );
    assert_eq!(state.overlay(), None);
    assert!(state.notice().is_none());
}

#[test]
fn terminal_launch_failure_opens_a_dismissible_error_dialog() {
    let (workspace, session, _) = ids();
    for dismiss in [AppKey::Escape, AppKey::Enter, AppKey::CtrlC] {
        let mut state = AppState::home(workspace, vec![session]);
        let effects = update(
            &mut state,
            AppEvent::TerminalLaunchFailed(Notice::new("shell executable was not found")),
        );

        assert_eq!(effects, [] as [Effect; 0]);
        assert_eq!(state.overlay(), Some(Overlay::TerminalLaunchError));
        assert_eq!(
            state
                .terminal_launch_error()
                .map(|notice| notice.message.as_str()),
            Some("shell executable was not found")
        );
        assert_eq!(
            state.notice().map(|notice| notice.message.as_str()),
            Some("shell executable was not found")
        );

        assert_eq!(
            update(&mut state, AppEvent::Key(dismiss)),
            [] as [Effect; 0]
        );
        assert_eq!(state.overlay(), None);
        assert!(state.terminal_launch_error().is_none());
    }
}

#[test]
fn terminal_launch_failure_does_not_replace_an_existing_modal() {
    let (workspace, _, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    state.overlay = Some(Overlay::Overview);

    let _ = update(
        &mut state,
        AppEvent::TerminalLaunchFailed(Notice::new("daemon rejected the terminal")),
    );

    assert_eq!(state.overlay(), Some(Overlay::Overview));
    assert!(state.terminal_launch_error().is_none());
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("daemon rejected the terminal")
    );
}

#[test]
fn empty_home_refuses_root_agent_terminal_and_closeup_actions() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, Vec::new());
    assert_eq!(state.active, None);
    assert_eq!(Target::Root(workspace).session_id(), None);
    assert_eq!(Target::Session(session).session_id(), Some(session));

    // The public entry is inert without an active managed session.
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    assert_eq!(state.overlay(), None);
    state.overlay = Some(Overlay::Closeup);
    let agent = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitCloseup("agent".to_owned())),
    );
    assert_eq!(agent, [] as [Effect; 0]);

    state.overlay = Some(Overlay::Closeup);
    let terminal = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitCloseup("terminal open".to_owned())),
    );
    assert_eq!(terminal, [] as [Effect; 0]);
    assert_eq!(state.route(), Route::Home(HomeMode::Switch));
    assert_eq!(state.selected(), Selection::Idle);

    // Workspace-global surfaces remain independent of managed navigation.
    assert!(matches!(
        update(&mut state, AppEvent::Key(AppKey::OpenEnvironment)).as_slice(),
        [Effect::LoadEnvironment {
            scope: EnvScope::Workspace
        }]
    ));
    state.overlay = None;
    assert!(matches!(
        update(&mut state, AppEvent::Key(AppKey::OpenDecisions)).as_slice(),
        [Effect::RefreshDecisions { workspace: actual }] if *actual == workspace
    ));
}

#[test]
fn closeup_agent_selects_an_installed_cli_and_refuses_the_rest() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));

    let launch = |state: &mut AppState, input: &str| {
        let _ = update(state, AppEvent::Key(AppKey::OpenCloseupOverlay));
        update(
            state,
            AppEvent::Key(AppKey::SubmitCloseup(input.to_owned())),
        )
    };
    let profile = |effects: &[Effect]| match effects {
        [Effect::LaunchAgent { profile, .. }] => profile.as_ref().map(|id| id.as_str().to_owned()),
        _ => None,
    };

    // Every selectable CLI maps to its daemon profile.
    for (input, expected) in [
        ("agent -m claude", "claude"),
        ("agent --model codex", "codex"),
        ("agent -m agy", "agy"),
    ] {
        assert_eq!(
            profile(&launch(&mut state, input)),
            Some(expected.to_owned()),
            "{input}"
        );
        assert_eq!(
            state.notice().map(|notice| notice.message.as_str()),
            Some(format!("Requested agent {}", input.split(' ').next_back().unwrap()).as_str())
        );
    }

    // An omitted `-m` resolves the configured default and names it.
    state.set_agent_models(AvailableModels::all(), DefaultModel::Agy);
    assert_eq!(
        profile(&launch(&mut state, "agent")),
        Some("agy".to_owned())
    );
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("Requested agent agy (default)")
    );

    // A CLI outside the vocabulary, and one that is not installed, are
    // refused with safe feedback while the modal stays open.
    state.set_agent_models(AvailableModels::new([DefaultModel::Agy]), DefaultModel::Agy);
    for (input, message) in [
        ("agent -m gemini", "unknown agent CLI"),
        ("agent -m claude", "that agent CLI is not installed"),
        ("agent -x", "unknown agent flag"),
    ] {
        assert!(launch(&mut state, input).is_empty(), "{input}");
        assert_eq!(
            state.notice().map(|notice| notice.message.as_str()),
            Some(message)
        );
        assert_eq!(state.overlay(), Some(Overlay::Closeup));
    }

    // With no CLI installed even the default is refused rather than sent.
    state.set_agent_models(AvailableModels::default(), DefaultModel::OpenAi);
    assert_eq!(launch(&mut state, "agent"), [] as [Effect; 0]);
    assert_eq!(
        state.notice().map(|notice| notice.message.as_str()),
        Some("the configured agent CLI is not installed")
    );
    assert_eq!(state.available_models(), AvailableModels::default());
    assert_eq!(state.default_model(), DefaultModel::OpenAi);
}

#[test]
fn closeup_env_opens_a_workspace_locked_editor_and_rejects_arguments() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));

    // `env` from Closeup opens this workspace's editor and requests a read,
    // replacing the Closeup overlay with the Environment editor.
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitCloseup("env".to_owned())),
    );
    assert_eq!(
        effects,
        vec![Effect::LoadEnvironment {
            scope: EnvScope::Workspace,
        }]
    );
    assert_eq!(state.overlay(), Some(Overlay::Environment));
    let editor = state.environment_editor().unwrap();
    assert_eq!(editor.scope(), EnvScope::Workspace);
    assert!(editor.is_loading());
    assert!(!editor.is_saving());

    // Once the read refluxes, Closeup uses the same multiline source and
    // Save focus interaction as Workspace Config.
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::EnvironmentLoaded {
            scope: EnvScope::Workspace,
            entries: vec![entry("KEEP", "1")],
            inherited: vec![entry("GLOBAL", "hidden")],
        }),
    );
    let editor = state.environment_editor().unwrap();
    assert_eq!(editor.draft(), "KEEP=1");
    assert_eq!(editor.cursor(), "KEEP=1".len());
    assert!(!editor.is_save_focused());
    assert!(!editor.is_loading());
    assert!(!editor.is_saving());

    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::Paste("RUST_LOG=debug\r\nNEXT=2".to_owned())),
        ),
        [] as [Effect; 0]
    );
    assert_eq!(
        state.environment_editor().unwrap().draft(),
        "KEEP=1\nRUST_LOG=debug\nNEXT=2"
    );
    let end = state.environment_editor().unwrap().cursor();
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Up)),
        [] as [Effect; 0]
    );
    assert!(state.environment_editor().unwrap().cursor() < end);
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Down)),
        [] as [Effect; 0]
    );
    assert_eq!(state.environment_editor().unwrap().cursor(), end);
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Tab)),
        [] as [Effect; 0]
    );
    let editor = state.environment_editor().unwrap();
    assert_eq!(editor.scope(), EnvScope::Workspace);
    assert!(editor.is_save_focused());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        vec![Effect::SaveEnvironment {
            scope: EnvScope::Workspace,
            entries: vec![
                entry("KEEP", "1"),
                entry("NEXT", "2"),
                entry("RUST_LOG", "debug")
            ],
        }]
    );
    assert!(state.environment_editor().unwrap().is_saving());

    // Arguments (including `global`) are refused safely: the editor never
    // opens and the Closeup overlay stays up with a usage notice.
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    for input in ["env workspace", "env global", "env extra"] {
        assert_eq!(
            update(
                &mut state,
                AppEvent::Key(AppKey::SubmitCloseup(input.to_owned())),
            ),
            [] as [Effect; 0]
        );
        assert_eq!(state.overlay(), Some(Overlay::Closeup));
        assert!(state.environment_editor().is_none());
        assert_eq!(
            state.notice().map(|notice| notice.message.as_str()),
            Some("env takes no arguments (usage: env)")
        );
    }
}

#[test]
fn closeup_environment_source_edits_at_the_cursor_and_keeps_validation_errors() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitCloseup("env".to_owned())),
    );
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::EnvironmentLoaded {
            scope: EnvScope::Workspace,
            entries: Vec::new(),
            inherited: Vec::new(),
        }),
    );

    let _ = update(&mut state, AppEvent::Key(AppKey::Char('é')));
    assert_eq!(state.environment_editor().unwrap().cursor(), 2);
    let _ = update(&mut state, AppEvent::Key(AppKey::Left));
    let _ = update(&mut state, AppEvent::Key(AppKey::Backspace));
    assert_eq!(state.environment_editor().unwrap().draft(), "é");
    let _ = update(&mut state, AppEvent::Key(AppKey::Right));
    let _ = update(&mut state, AppEvent::Key(AppKey::Right));
    let _ = update(&mut state, AppEvent::Key(AppKey::Backspace));
    let _ = update(&mut state, AppEvent::Key(AppKey::Backspace));
    assert_eq!(state.environment_editor().unwrap().draft(), "");

    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::Paste("MISSING_EQUALS".to_owned())),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
    let _ = update(&mut state, AppEvent::Key(AppKey::Backspace));
    let _ = update(&mut state, AppEvent::Key(AppKey::Left));
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    assert!(!state.environment_editor().unwrap().is_save_focused());
    let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Enter)),
        [] as [Effect; 0]
    );
    let editor = state.environment_editor().unwrap();
    assert_eq!(editor.draft(), "MISSING_EQUALS");
    assert!(!editor.is_save_focused());
    assert_eq!(
        editor.error().unwrap().message.as_str(),
        "line 1: expected NAME=value"
    );

    let editor = state.environment_editor.as_mut().unwrap();
    editor.source.replace("OK=1");
    editor.error = None;
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::SaveEnvironment)),
        vec![Effect::SaveEnvironment {
            scope: EnvScope::Workspace,
            entries: vec![entry("OK", "1")],
        }]
    );
    assert!(
        update(&mut state, AppEvent::Key(AppKey::SaveEnvironment)).is_empty(),
        "a save in flight must not be submitted twice"
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Tab)),
        [] as [Effect; 0]
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Left)),
        [] as [Effect; 0]
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Up)),
        [] as [Effect; 0]
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Down)),
        [] as [Effect; 0]
    );
}

#[test]
fn closeup_environment_ctrl_s_saves_the_workspace_source() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    let _ = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitCloseup("env".to_owned())),
    );
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::EnvironmentLoaded {
            scope: EnvScope::Workspace,
            entries: vec![entry("RUST_LOG", "debug")],
            inherited: Vec::new(),
        }),
    );

    // A completion not initiated by this editor refreshes its projection
    // without closing the modal. The initiated completion below closes it.
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::EnvironmentSaved {
            scope: EnvScope::Workspace,
            entries: vec![entry("RUST_LOG", "debug")],
            inherited: Vec::new(),
        }),
    );
    assert_eq!(state.overlay(), Some(Overlay::Environment));
    assert!(!state.environment_editor().unwrap().is_saving());

    let save = update(&mut state, AppEvent::Key(AppKey::SaveRoles));
    assert_eq!(
        save,
        vec![Effect::SaveEnvironment {
            scope: EnvScope::Workspace,
            entries: vec![entry("RUST_LOG", "debug")],
        }]
    );
    assert_eq!(state.overlay(), Some(Overlay::Environment));
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::EnvironmentSaved {
            scope: EnvScope::Workspace,
            entries: vec![entry("RUST_LOG", "debug")],
            inherited: Vec::new(),
        }),
    );
    assert_eq!(state.overlay(), None);
    assert!(state.environment_editor().is_none());
}

#[test]
fn closeup_environment_source_reports_each_invalid_line_shape_and_limits() {
    for (source, expected) in [
        ("\nMISSING", "line 2: expected NAME=value"),
        ("1BAD=value", "line 1: invalid variable name"),
        ("EMPTY=", "line 1: remove the line to unset it"),
        ("NUL=a\0b", "line 1: values cannot contain NUL"),
    ] {
        assert_eq!(parse_environment_source(source), Err(expected.to_owned()));
    }

    let over_limit = (0..=usagi_core::domain::settings::MAX_ENV_BINDINGS)
        .map(|index| format!("KEY_{index}=value"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        parse_environment_source(&over_limit)
            .unwrap_err()
            .contains("binding limit")
    );
}

#[test]
fn a_pane_becoming_live_preserves_explicit_preview_and_artifacts() {
    for key in [AppKey::OpenPreview, AppKey::OpenArtifacts] {
        let (workspace, session, _) = ids();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::Key(key));
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('報')));
        let before = state.preview_overlay().cloned().unwrap();
        assert_eq!(
            update(&mut state, AppEvent::LivePaneAvailability(true)),
            [] as [Effect; 0]
        );
        assert_eq!(state.overlay(), Some(Overlay::Preview));
        assert_eq!(state.preview_overlay(), Some(&before));
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('告')));
        assert_eq!(state.preview_overlay().unwrap().filter(), "報告");
    }
}

fn assert_artifact_open(
    state: &AppState,
    effects: &[Effect],
    target: Target,
    path: &str,
    filter: PreviewFileFilter,
) {
    let request = state
        .preview_overlay()
        .unwrap()
        .artifact_open()
        .unwrap()
        .request_id();
    assert!(
        matches!(effects, [Effect::Artifact { action: crate::usecase::application::controller::ArtifactAction::Open, target: actual_target, request_id, path: actual_path, filter: actual_filter }]
        if *actual_target == target && *request_id == request && actual_path == path && *actual_filter == filter)
    );
}

#[test]
fn artifacts_finder_scopes_session_and_workspace_and_opens_selected_artifacts() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    for (arguments, target, filter) in [
        (
            "artifact",
            Target::Session(session),
            PreviewFileFilter::Artifacts,
        ),
        (
            "artifact all",
            Target::Root(workspace),
            PreviewFileFilter::AllArtifacts,
        ),
    ] {
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
        let effects = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitCloseup(arguments.to_owned())),
        );
        let overlay = state.preview_overlay().unwrap();
        let request_id = overlay.request_id();
        assert_eq!(
            effects,
            vec![Effect::LoadPreview {
                target,
                request_id,
                path: None,
                filter
            }]
        );
        assert_eq!(state.overlay(), Some(Overlay::Preview));
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::Tab)),
            [] as [Effect; 0]
        );
        let path = if filter == PreviewFileFilter::Artifacts {
            "artifacts/report.md"
        } else {
            ".usagi/sessions/one/artifacts/report.md"
        }
        .to_owned();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PreviewLoaded {
                purposes: std::collections::BTreeMap::new(),
                target,
                request_id,
                path: None,
                filter,
                files: vec![path.clone()],
                changed: vec![],
                lines: vec![],
            }),
        );
        let native = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_artifact_open(&state, &native, target, &path, filter);
        let preview = update(&mut state, AppEvent::Key(AppKey::Tab));
        assert!(
            matches!(preview.as_slice(), [Effect::LoadPreview { path: Some(selected), .. }] if selected == &path)
        );
        let native = update(&mut state, AppEvent::Key(AppKey::Tab));
        assert_artifact_open(&state, &native, target, &path, filter);
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        for key in [AppKey::Left, AppKey::Right] {
            assert_eq!(update(&mut state, AppEvent::Key(key)), [] as [Effect; 0]);
            assert_eq!(state.preview_overlay().unwrap().file_filter(), filter);
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    }
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitOverview("artifact".to_owned())),
    );
    assert!(
        matches!(effects.as_slice(), [Effect::LoadPreview { target: Target::Root(id), filter: PreviewFileFilter::AllArtifacts, .. }] if *id == workspace)
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitCloseup("artifact bad".to_owned()))
        ),
        [] as [Effect; 0]
    );
    assert_eq!(state.notice().unwrap().message, "usage: artifact [all]");
}

#[test]
fn closeup_agent_command_supports_workspace_configured_model_selector() {
    let (workspace, session, _) = ids();
    let mut state = AppState::home(workspace, vec![session]);
    state.set_agent_models(AvailableModels::all(), DefaultModel::Claude);
    state.set_configured_agent_models(crate::usecase::agent_command::ConfiguredAgentModels::new([
        (
            DefaultModel::Claude,
            vec![ModelSelector::new("claude-opus-4-6").unwrap()],
        ),
    ]));

    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    let effects = update(
        &mut state,
        AppEvent::Key(AppKey::SubmitCloseup(
            "agent -m claude:claude-opus-4-6".to_owned(),
        )),
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::LaunchAgent {
            profile: Some(profile),
            model: Some(model),
            ..
        }] if profile.as_str() == "claude" && model.as_str() == "claude-opus-4-6"
    ));

    let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
    assert_eq!(
        update(
            &mut state,
            AppEvent::Key(AppKey::SubmitCloseup("agent -m claude:unlisted".to_owned())),
        ),
        [] as [Effect; 0]
    );
    assert_eq!(
        state.notice().unwrap().message,
        "that model is not configured for this agent CLI"
    );
}
