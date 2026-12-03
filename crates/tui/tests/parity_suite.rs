//! Deterministic parity scenarios for the TUI reducers and Home frame.
//!
//! This suite deliberately drives only pure reducers and the fake backend seam.
//! It is safe to run in CI without a PTY, daemon socket, clock, or terminal.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use usagi_core::domain::id::{
    AgentRuntimeId, AgentRuntimeRef, DaemonGeneration, OperationId, SessionId, TerminalId,
    TerminalRef, WorkspaceId, WorktreeId,
};
use usagi_core::domain::session_lifecycle::AgentPhase;
use usagi_tui::presentation::frame::{Frame, FrameRenderer, Span};
use usagi_tui::presentation::views::workspace::{
    HomeProjection, ProjectedSession, TerminalViewProjection, render_home,
};
use usagi_tui::presentation::widgets::display_width;
use usagi_tui::usecase::application::controller::{
    AppEvent, AppKey, AppState, BackendEvent, Effect, Feedback, Overlay, SafeError, SafeMessage,
    TabDirection, Target, TargetPhase, update,
};
use usagi_tui::usecase::application::metrics::{ArtifactCount, GitDiff};
use usagi_tui::usecase::application::pane::{
    PaneEffect, PaneEvent, PaneKind, PaneSelection, PaneState, TabSelection, reduce,
};
use usagi_tui::usecase::application::terminal_screen::TerminalScreen;
use usagi_tui::usecase::application::terminal_selection::{TerminalPoint, TerminalSelection};
use usagi_tui::usecase::application::terminal_session::{
    Geometry, SessionState, TerminalAttach, TerminalChunk, TerminalError, TerminalInputError,
    TerminalInputOutcome, TerminalSession, TerminalStreamPort, TerminalSubscription,
};

#[test]
fn selected_terminal_window_rejects_empty_reversed_and_out_of_bounds_ranges() {
    let mut screen = TerminalScreen::new(2, 8);
    screen.advance(b"one\r\ntwo");
    let mut selection = TerminalSelection::begin(
        screen.cells_with_scrollback(),
        TerminalPoint { row: 0, column: 0 },
    );
    selection.extend(TerminalPoint { row: 1, column: 2 });
    for (start, end) in [(1, 1), (2, 1), (usize::MAX, usize::MAX)] {
        assert_eq!(
            screen.rows_with_scrollback_window_tracked_selection(start, end, &selection),
            [] as [String; 0]
        );
    }
}

fn terminal(workspace: WorkspaceId, session: SessionId) -> TerminalRef {
    TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: workspace,
        session_id: Some(session),
        worktree_id: WorktreeId::new(),
    }
}

fn runtime(workspace: WorkspaceId, session: SessionId) -> AgentRuntimeRef {
    AgentRuntimeRef::new(
        AgentRuntimeId::new(),
        terminal(workspace, session),
        Some(session),
    )
    .expect("fixture terminal belongs to its session")
}

fn session_projection(id: SessionId, label: &str) -> ProjectedSession {
    ProjectedSession {
        branch: format!("usagi/{label}"),
        id,
        label: label.into(),
        detail: "fixture".into(),
        cwd: PathBuf::from(format!("/work/{label}")),
        last_modified: DateTime::parse_from_rfc3339("2026-06-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        has_notes: false,
        memo: None,
        pr_count: 0,
        removing: false,
        agent_resume: None,
        lifecycle: usagi_core::domain::session_lifecycle::SessionLifecycle::Available,
        failure_stage: None,
        failure_summary: None,
        role_id: None,
        parent_session_id: None,
        organization_depth: 0,
        favorite: false,
        keep_alive: false,
    }
}

fn strip_ansi(text: &str) -> String {
    let mut output = String::new();
    let mut chars = text.chars();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            output.push(character);
            continue;
        }
        if chars.next() != Some('[') {
            continue;
        }
        for final_byte in chars.by_ref() {
            if ('\u{40}'..='\u{7e}').contains(&final_byte) {
                break;
            }
        }
    }
    output
}

#[test]
fn pane_completion_background_exit() {
    let workspace = WorkspaceId::new();
    let first = SessionId::new();
    let second = SessionId::new();
    let first_target = Target::Session(first);
    let second_target = Target::Session(second);
    let mut state = PaneState::new(PaneSelection::Target(first_target));
    let operation = OperationId::new();
    assert_eq!(
        reduce(
            &mut state,
            PaneEvent::Request {
                operation,
                target: first_target,
                kind: PaneKind::Agent
            }
        ),
        [] as [PaneEffect; 0]
    );
    assert_eq!(
        reduce(
            &mut state,
            PaneEvent::Select(PaneSelection::Target(second_target))
        ),
        [] as [PaneEffect; 0]
    );

    let first_terminal = terminal(workspace, first);
    assert_eq!(
        reduce(
            &mut state,
            PaneEvent::Succeeded {
                operation,
                terminal: first_terminal.clone()
            }
        ),
        [] as [PaneEffect; 0]
    );
    assert_eq!(state.tabs().len(), 1);

    let second_terminal = terminal(workspace, second);
    assert_eq!(
        reduce(
            &mut state,
            PaneEvent::Restore(usagi_tui::usecase::application::pane::LivePane {
                terminal: second_terminal.clone(),
                kind: PaneKind::Terminal
            })
        ),
        [] as [PaneEffect; 0]
    );
    assert_eq!(
        reduce(
            &mut state,
            PaneEvent::Select(PaneSelection::Tab(
                usagi_tui::usecase::application::pane::TabSelection::Live(second_terminal.clone())
            ))
        ),
        [] as [PaneEffect; 0]
    );
    assert_eq!(
        reduce(&mut state, PaneEvent::Exited(first_terminal)),
        [] as [PaneEffect; 0]
    );
    assert_eq!(state.tabs().len(), 1);
    assert_eq!(
        reduce(&mut state, PaneEvent::Exited(second_terminal)),
        vec![PaneEffect::ReturnToCloseup]
    );
}

#[test]
fn quit_phase_error_redaction() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let mut state = AppState::home(workspace, vec![session]);
    let runtime = runtime(workspace, session);
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::RuntimePhase {
            runtime,
            phase: AgentPhase::Waiting,
        }),
    );
    assert_eq!(
        state.phase_for(Target::Session(session)),
        TargetPhase::Waiting
    );

    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlC)),
        [] as [Effect; 0]
    );
    assert_eq!(state.overlay(), Some(Overlay::QuitConfirmation));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlC)),
        [] as [Effect; 0]
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::Char('n'))),
        [] as [Effect; 0]
    );
    let _ = update(&mut state, AppEvent::LivePaneAvailability(false));
    assert!(state.ctrl_c_grace());
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlC)),
        [] as [Effect; 0]
    );
    assert!(!state.ctrl_c_grace());

    let safe = SafeError {
        message: SafeMessage::new("terminal unavailable"),
        error_id: "err-fixture-1".into(),
    };
    let _ = update(
        &mut state,
        AppEvent::Backend(BackendEvent::Feedback(Feedback::TerminalError(safe))),
    );
    let _ = update(&mut state, AppEvent::Key(AppKey::CtrlO));
    let projection =
        HomeProjection::from_state(&state, "東京", &[session_projection(session, "開発")]);
    let frame = render_home(10, 160, &projection)
        .into_iter()
        .map(|line| strip_ansi(&line))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        frame.contains("terminal error: terminal unavailable (err-fixture-1)"),
        "{frame}"
    );
    assert!(!frame.contains("secret=do-not-render"));
}

#[test]
fn home_frame_golden_covers_ansi_cjk_wide_and_tiny_geometry() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let mut projected_session = session_projection(session, "開発");
    // `render_home` intentionally renders relative time against the real
    // frame clock. Keep this layout fixture independent of the calendar.
    projected_session.last_modified = Utc::now();
    let mut state = AppState::home(workspace, vec![session]);
    let switch_projection =
        HomeProjection::from_state(&state, "東京", std::slice::from_ref(&projected_session));
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    let projection =
        HomeProjection::from_state(&state, "東京", std::slice::from_ref(&projected_session));

    let lines = render_home(8, 40, &projection);
    assert!(lines.iter().all(|line| display_width(line) <= 40));
    let actual = lines
        .iter()
        .map(|line| strip_ansi(line).trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(actual, include_str!("fixtures/home_cjk.golden").trim_end());

    // Keep the golden layout stable while also fixing its ANSI brightness
    // contract: the pane is dim whenever it owns no input — in Switch, and in
    // Closeup until a live terminal viewport is focused — and active once it does.
    let switch_frame = render_home(8, 40, &switch_projection);
    let switch_right = switch_frame[2].split_once('│').expect("pane divider").1;
    let closeup_right = lines[2].split_once('│').expect("pane divider").1;
    assert!(switch_right.contains("\u{1b}[2m"));
    assert!(switch_right.contains("\u{1b}[0m"));
    assert!(closeup_right.contains("\u{1b}[2m"));
    let live_frame = render_home(
        8,
        40,
        &projection
            .clone()
            .with_terminal_view(Some(TerminalViewProjection {
                total_rows: 1,
                rows: vec!["live row".to_owned()],
                row_offset: 0,
                scroll: 0,
                feedback: None,
            })),
    );
    let live_right = live_frame[2].split_once('│').expect("pane divider").1;
    assert!(live_right.contains("\u{1b}[1;36m"));
    assert!(!live_right.starts_with("\u{1b}[2m"));

    let tiny = render_home(1, 1, &projection);
    assert_eq!(tiny.len(), 1);
    assert!(tiny.iter().all(|line| display_width(line) <= 1));

    let mut renderer = FrameRenderer::new();
    let _ = renderer.render(Frame::from_lines(4, 1, ["a界b"]));
    assert_eq!(
        renderer.render(Frame::from_lines(4, 1, ["a語b"])).spans,
        vec![Span {
            row: 0,
            column: 1,
            text: "\u{1b}[0m語\u{1b}[0m".into()
        }]
    );
}

#[test]
fn controller_closeup_prefix_and_tab_gating_match_live_model() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let mut state = AppState::home(workspace, vec![session]);

    // 1/3: Enter reaches an empty Closeup without opening the action modal.
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(
        state.route(),
        usagi_tui::usecase::application::controller::Route::Home(
            usagi_tui::usecase::application::controller::HomeMode::Closeup
        )
    );
    assert_eq!(state.overlay(), None);
    let projection =
        HomeProjection::from_state(&state, "fixture", &[session_projection(session, "alpha")]);
    let frame = render_home(24, 80, &projection).join("\n");
    assert!(!frame.contains("Closeup: alpha"));
    assert!(frame.contains("a: agent / t: terminal / Enter: actions"));

    // Enter explicitly opens the tab-less action modal.
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    assert_eq!(state.overlay(), Some(Overlay::Closeup));
    let projection =
        HomeProjection::from_state(&state, "fixture", &[session_projection(session, "alpha")]);
    assert!(
        render_home(24, 80, &projection)
            .join("\n")
            .contains("Closeup: alpha")
    );

    // 4: once a pane is available the tab surface is frontmost. The runtime
    // samples the tab level first and the live level second, so mirror that order
    // here: a live pane is itself a tab, and tab controls follow the tab level.
    let _ = update(
        &mut state,
        AppEvent::PaneTabAvailability {
            available: true,
            error: None,
        },
    );
    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    assert_eq!(state.overlay(), None);
    let projection =
        HomeProjection::from_state(&state, "fixture", &[session_projection(session, "alpha")]);
    assert!(
        !render_home(24, 80, &projection)
            .join("\n")
            .contains("Closeup: alpha")
    );

    // 5/6: the forced action surface and prefix tab selection are independent.
    let _ = update(&mut state, AppEvent::Key(AppKey::CtrlA));
    assert_eq!(state.overlay(), Some(Overlay::Closeup));
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlN)),
        vec![Effect::SelectTab {
            direction: TabDirection::Next,
        }]
    );
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlP)),
        vec![Effect::SelectTab {
            direction: TabDirection::Previous,
        }]
    );

    // 2: Ctrl-O clears a forced overlay as well as changing mode.
    assert_eq!(
        update(&mut state, AppEvent::Key(AppKey::CtrlO)),
        [] as [Effect; 0]
    );
    assert_eq!(
        state.route(),
        usagi_tui::usecase::application::controller::Route::Home(
            usagi_tui::usecase::application::controller::HomeMode::Switch
        )
    );
    assert_eq!(state.overlay(), None);
}

struct ResumeFixturePort {
    error: TerminalError,
    attachments: Vec<TerminalRef>,
}

impl TerminalStreamPort for ResumeFixturePort {
    fn attach(
        &mut self,
        terminal: &TerminalRef,
        _: Geometry,
    ) -> Result<TerminalAttach, TerminalError> {
        self.attachments.push(terminal.clone());
        Err(self.error)
    }

    fn poll(&mut self, _: &TerminalRef, _: u64) -> Result<Vec<TerminalChunk>, TerminalError> {
        panic!("a refused attachment cannot poll")
    }

    fn input(
        &mut self,
        _: &TerminalRef,
        _: TerminalSubscription,
        _: u64,
        _: OperationId,
        _: &[u8],
    ) -> Result<TerminalInputOutcome, TerminalError> {
        panic!("a refused attachment cannot send input")
    }

    fn detach(&mut self, _: &TerminalRef, _: TerminalSubscription) {
        panic!("a refused attachment has no subscription to detach")
    }
}

#[test]
fn terminal_resume_preserves_identity_and_refuses_input_for_unavailable_or_stale_targets() {
    let saved = terminal(WorkspaceId::new(), SessionId::new());
    for (error, expected_state, message) in [
        (
            TerminalError::Unavailable,
            SessionState::Reconnecting,
            "daemon unavailable",
        ),
        (
            TerminalError::Stale,
            SessionState::Disconnected,
            "terminal is no longer available",
        ),
    ] {
        let mut port = ResumeFixturePort {
            error,
            attachments: Vec::new(),
        };
        let mut session = TerminalSession::new(saved.clone(), Geometry { cols: 80, rows: 24 });
        session.connect(&mut port);
        assert_eq!(session.state(), expected_state);
        assert!(session.error().unwrap().contains(message));
        assert_eq!(session.terminal(), &saved);
        assert_eq!(port.attachments, vec![saved.clone()]);
        assert_eq!(
            session.send_input(&mut port, b"command\n"),
            Err(TerminalInputError::NotLive(expected_state)),
        );
        assert_eq!(port.attachments.len(), 1);
    }
}

/// Freezes the sidebar Git diff columns projected through `with_git_diffs`.
///
/// The controller path must draw the same commit and changed-line summary the
/// legacy sidebar did, so this golden fixes the ported diff column material.
#[test]
fn home_frame_golden_covers_sidebar_git_diffs() {
    let workspace = WorkspaceId::new();
    let first = SessionId::new();
    let second = SessionId::new();
    let mut alpha = session_projection(first, "alpha");
    let mut beta = session_projection(second, "beta");
    // Relative time renders against the frame clock; keep the layout stable.
    alpha.last_modified = Utc::now();
    beta.last_modified = Utc::now();
    let state = AppState::home(workspace, vec![first, second]);
    let diffs = BTreeMap::from([
        (
            first,
            GitDiff {
                base: "origin/main".into(),
                ahead: 2,
                behind: 0,
                added: 15,
                removed: 3,
            },
        ),
        (
            second,
            GitDiff {
                base: "origin/main".into(),
                ahead: 0,
                behind: 1,
                added: 4,
                removed: 40,
            },
        ),
    ]);
    let home = HomeProjection::from_state(&state, "atlas", &[alpha, beta])
        .with_git_diffs(&diffs)
        .with_artifact_counts(std::sync::Arc::new(BTreeMap::from([(
            first,
            ArtifactCount::Ready(2),
        )])));

    let actual = render_home(14, 60, &home)
        .iter()
        .map(|line| strip_ansi(line).trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        actual,
        include_str!("fixtures/home_git_diffs.golden").trim_end()
    );
}

/// Freezes the right-pane live terminal viewport projected through
/// `with_terminal_view`, including the terminal feedback footer.
#[test]
fn home_frame_golden_covers_live_terminal_viewport() {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let term = terminal(workspace, session);
    let target = Target::Session(session);
    let mut pane = PaneState::new(PaneSelection::Target(target));
    let operation = OperationId::new();
    let _ = reduce(
        &mut pane,
        PaneEvent::Request {
            operation,
            target,
            kind: PaneKind::Terminal,
        },
    );
    let _ = reduce(
        &mut pane,
        PaneEvent::Succeeded {
            operation,
            terminal: term.clone(),
        },
    );
    let _ = reduce(
        &mut pane,
        PaneEvent::Select(PaneSelection::Tab(TabSelection::Live(term))),
    );
    let mut state = AppState::home(workspace, vec![session]);
    let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
    let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
    let view = TerminalViewProjection {
        rows: vec![
            "$ cargo test".into(),
            "running 3 tests".into(),
            "test result: ok".into(),
        ],
        row_offset: 0,
        total_rows: 3,
        scroll: 0,
        feedback: Some("streaming live output".into()),
    };
    let mut builder = session_projection(session, "builder");
    // Relative time renders against the frame clock; keep the layout stable.
    builder.last_modified = Utc::now();
    let home = HomeProjection::from_state(&state, "atlas", &[builder])
        .with_pane(&pane)
        .with_terminal_view(Some(view));

    let actual = render_home(12, 50, &home)
        .iter()
        .map(|line| strip_ansi(line).trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        actual,
        include_str!("fixtures/home_live_terminal.golden").trim_end()
    );
}
