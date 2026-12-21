//! Read-only, viewport-bounded projection of the explicit session change scan.

use crate::presentation::widgets::{clip_to_width, display_width, modal};
use crate::usecase::application::controller::{SessionOverviewEntry, SessionOverviewOverlay};

const INNER_WIDTH: usize = 76;
const BODY_HEIGHT: usize = 16;

fn row(entry: &SessionOverviewEntry, selected: bool, width: usize) -> String {
    let marker = modal::selection_marker(selected);
    let content = match entry {
        SessionOverviewEntry::Session {
            name,
            lifecycle,
            phase,
            changed_files,
        } => {
            let count = changed_files.map_or_else(|| "unavailable".to_owned(), |n| n.to_string());
            let lifecycle = format!("{lifecycle:?}").to_ascii_lowercase();
            format!("{count:<13}  {name}  ·  {lifecycle} / {}", phase.as_token())
        }
        SessionOverviewEntry::Overlap { path, owners } => {
            // Leave space for both the path and its owners, even for deep paths.
            let available = width.saturating_sub(4 + "shared  ".len() + 5);
            let path_width = available - display_width(owners).min(available / 2);
            format!("shared  {}  ·  {owners}", clip_to_width(path, path_width))
        }
    };
    modal::content_line(&format!("{marker} {content}"), width)
}

pub(super) fn render_over(
    height: usize,
    width: usize,
    base: &[String],
    overlay: &SessionOverviewOverlay,
) -> Vec<String> {
    let inner = modal::modal_inner_width(width, INNER_WIDTH);
    let capacity = modal::reserved_body_height(height, width, BODY_HEIGHT);
    let mut lines = Vec::new();
    match overlay {
        SessionOverviewOverlay::Loading(_) => {
            lines.push(modal::empty_notice("Scanning session changes…"));
        }
        SessionOverviewOverlay::Unavailable => {
            lines.push(modal::error_line(
                "Session overview unavailable. Try again.",
                inner,
            ));
        }
        SessionOverviewOverlay::Ready { report, cursor } => {
            // Keep at least one row for the selection or the empty notice.
            if capacity >= 2 {
                let shared = report.rows.len().saturating_sub(report.sessions);
                let summary = format!(
                    "Sessions {}   Unavailable {}   Overlapping paths (scanned) {shared}",
                    report.sessions, report.unavailable,
                );
                let summary = if summary.len() + modal::BODY_INDENT_WIDTH <= inner {
                    summary
                } else {
                    format!(
                        "Shared {shared}  Unavailable {}/{}",
                        report.unavailable, report.sessions
                    )
                };
                lines.push(modal::heading(&summary));
            }
            if report.rows.is_empty() {
                lines.push(modal::empty_notice("No managed sessions."));
            } else {
                if capacity >= 4 {
                    lines.push(modal::caption(
                        "  CHANGED PATHS  SESSION  ·  LIFECYCLE / AGENT",
                    ));
                }
                lines.extend(modal::bounded_list_rows_with(
                    report.rows.len(),
                    *cursor,
                    capacity.saturating_sub(lines.len() + 1).max(1),
                    |i| row(&report.rows[i], i == *cursor, inner),
                ));
            }
        }
    }
    lines.push(modal::footer(
        "Esc / q: close   ↑↓: move   PgUp / PgDn: jump   Home / End: first / last",
    ));
    modal::render_body_over(
        height,
        width,
        base,
        "Session overview",
        INNER_WIDTH,
        BODY_HEIGHT,
        lines,
    )
}

#[cfg(test)]
mod tests {
    use crate::infrastructure::daemon_reply::{decode_session_overview, session_overview_request};
    use crate::presentation::app_event_from_key;
    use crate::presentation::views::workspace::{HomeProjection, render_home};
    use crate::presentation::widgets::{display_width, strip_ansi};
    use crate::usecase::application::Key;
    use crate::usecase::application::controller::{
        AppEvent, AppKey, AppState, BackendEvent, Effect, Overlay, SessionOverviewOverlay, update,
    };
    use usagi_core::domain::id::{RequestId, SessionId, WorkspaceId};
    use usagi_core::infrastructure::ipc::{DaemonReply, DaemonRequest, SessionAction};

    fn submit(state: &mut AppState, command: &str) -> Option<RequestId> {
        let _ = update(state, AppEvent::Key(AppKey::OpenOverview));
        let effects = update(state, AppEvent::Key(AppKey::SubmitOverview(command.into())));
        if let [
            Effect::LoadSessionOverview {
                workspace,
                request_id,
            },
        ] = effects.as_slice()
        {
            assert_eq!(*workspace, state.workspace());
            assert_eq!(state.overlay(), Some(Overlay::SessionOverview));
            Some(*request_id)
        } else {
            assert_eq!(
                effects,
                [Effect::RefreshSessions {
                    workspace: state.workspace()
                }]
            );
            assert_eq!(state.overlay(), None);
            None
        }
    }

    fn open(state: &mut AppState) -> RequestId {
        submit(state, "session overview").expect("expected one explicit scan")
    }

    fn render(state: &AppState, height: usize, width: usize) -> String {
        let frame = render_home(
            height,
            width,
            &HomeProjection::from_state(state, "work", &[]),
        );
        assert_eq!(frame.len(), height);
        assert!(frame.iter().all(|line| display_width(line) <= width));
        strip_ansi(&frame.join("\n"))
    }

    fn finish(state: &mut AppState, request_id: RequestId, body: serde_json::Value) {
        let workspace = state.workspace();
        let report = decode_session_overview(DaemonReply::Ok(body), workspace);
        assert_eq!(
            update(
                state,
                AppEvent::Backend(BackendEvent::SessionOverviewFinished {
                    workspace,
                    request_id,
                    report,
                })
            ),
            Vec::<Effect>::new()
        );
    }

    #[test]
    fn session_overview_is_scoped_and_distinguishes_empty_and_unavailable() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, vec![]);
        assert!(submit(&mut state, "session list").is_none());
        assert!(matches!(
            session_overview_request(),
            DaemonRequest::Session { action: SessionAction::Overview, payload, .. }
                if payload == serde_json::json!({"change_summary": true})
        ));
        let body = serde_json::json!({
            "workspace_id": workspace, "revision": 7, "sessions": [], "overlaps": {}
        });
        assert!(
            decode_session_overview(DaemonReply::Ok(body.clone()), WorkspaceId::new()).is_none()
        );
        assert!(
            decode_session_overview(
                DaemonReply::Accepted {
                    operation_id: "unexpected".into(),
                    revision: 7,
                    body: body.clone()
                },
                workspace
            )
            .is_none()
        );
        let old = open(&mut state);
        assert!(render(&state, 24, 80).contains("Scanning session changes"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        finish(&mut state, old, body.clone());
        assert!(state.session_overview().is_none());
        let current = open(&mut state);
        finish(&mut state, old, body.clone());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionOverviewFinished {
                workspace: WorkspaceId::new(),
                request_id: current,
                report: None,
            }),
        );
        assert_eq!(
            state.session_overview(),
            Some(&SessionOverviewOverlay::Loading(current))
        );
        finish(&mut state, current, serde_json::json!({"sessions": []}));
        assert!(render(&state, 24, 80).contains("Session overview unavailable"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('q')));
        let current = open(&mut state);
        finish(&mut state, current, body);
        assert!(render(&state, 24, 80).contains("No managed sessions"));
        assert!(render(&state, 7, 32).contains("No managed sessions"));
    }

    #[test]
    fn session_overview_scrolls_safe_counts_and_overlaps_without_replacing_home() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let request = open(&mut state);
        // Normal inventory updates keep flowing while the separate scan runs.
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionKeepAlives([session].into())),
        );
        let mut overlaps = serde_json::Map::new();
        for i in 0..20 {
            overlaps.insert(
                format!("src/path-{i:02}"),
                serde_json::json!(["one", "two"]),
            );
        }
        overlaps.insert(
            "z\n日本語".repeat(24),
            serde_json::json!(["one", "two\u{202e}"]),
        );
        finish(
            &mut state,
            request,
            serde_json::json!({
                "workspace_id": workspace, "revision": 4, "overlaps": overlaps,
                "sessions": [
                    {"name":"one\u{1b}[31m","lifecycle":"available","agent_phase":"running","changed_files":21},
                    {"name":"two","lifecycle":"available","agent_phase":"waiting","changed_files":24},
                    {"name":"three","lifecycle":"failed","agent_phase":"none","changed_files":null},
                    {"name":"four","lifecycle":"available","agent_phase":"ready","changed_files":0}
                ]
            }),
        );
        let first = render(&state, 24, 80);
        for text in [
            "Session overview",
            "Sessions 4",
            "Unavailable 1",
            "Overlapping paths (scanned) 21",
            "CHANGED PATHS",
            "21             one�[31m  ·  available / running",
            "unavailable    three  ·  failed / none",
            "0              four",
            "shared  src/path-00  ·  one, two",
            "more",
            "Esc / q",
        ] {
            assert!(first.contains(text), "missing {text:?} in {first}");
        }
        for (key, expected) in [
            (AppKey::Down, 1),
            (AppKey::PageDown, 11),
            (AppKey::Up, 10),
            (AppKey::PageUp, 0),
            (AppKey::End, 24),
            (AppKey::Enter, 24),
        ] {
            let _ = update(&mut state, AppEvent::Key(key));
            assert!(
                matches!(state.session_overview(), Some(SessionOverviewOverlay::Ready { cursor, .. }) if *cursor == expected)
            );
        }
        let last = render(&state, 12, 48);
        assert!(
            last.contains("shared  z�日本語") && last.contains("…  ·  one, two�"),
            "{last}"
        );
        let short = render(&state, 8, 32);
        assert!(short.contains("Shared 21  Unavailable 1/4"), "{short}");
        assert!(short.contains("shared  z�"), "{short}");
        assert!(render(&state, 7, 48).contains("shared  z�日本語"));
        let _ = update(&mut state, app_event_from_key(Key::Home).unwrap());
        assert_eq!(render(&state, 24, 80), first);
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        assert_eq!(state.overlay(), None);
        assert_eq!(state.sessions(), &[session]);
        assert!(state.is_keep_alive(session));
    }
}
