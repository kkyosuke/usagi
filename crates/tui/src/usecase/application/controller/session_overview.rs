//! A one-shot session comparison has no authority to change the Home session list.

use std::sync::Arc;

use super::{
    AgentPhase, AppKey, AppState, Effect, Overlay, RequestId, SessionLifecycle, WorkspaceId,
};

/// Session rows precede the shared paths in the daemon's lexical path order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOverviewEntry {
    Session {
        name: String,
        lifecycle: SessionLifecycle,
        phase: AgentPhase,
        changed_files: Option<usize>,
    },
    Overlap {
        path: String,
        owners: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOverviewReport {
    pub sessions: usize,
    pub unavailable: usize,
    pub rows: Vec<SessionOverviewEntry>,
}

/// Keep the scan shared across frame projections. Only visible rows are formatted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOverviewOverlay {
    Loading(RequestId),
    Unavailable,
    Ready {
        report: Arc<SessionOverviewReport>,
        cursor: usize,
    },
}

pub(super) fn open(state: &mut AppState) -> Vec<Effect> {
    let request_id = RequestId::new();
    state.overlay = Some(Overlay::SessionOverview);
    state.session_overview = Some(SessionOverviewOverlay::Loading(request_id));
    state.notice = None;
    vec![Effect::LoadSessionOverview {
        workspace: state.workspace,
        request_id,
    }]
}

pub(super) fn complete(
    state: &mut AppState,
    workspace: WorkspaceId,
    request_id: RequestId,
    report: Option<SessionOverviewReport>,
) -> Vec<Effect> {
    if state.workspace == workspace
        && state.session_overview == Some(SessionOverviewOverlay::Loading(request_id))
    {
        state.session_overview = Some(match report {
            Some(report) => SessionOverviewOverlay::Ready {
                report: Arc::new(report),
                cursor: 0,
            },
            None => SessionOverviewOverlay::Unavailable,
        });
    }
    Vec::new()
}

pub(super) fn key(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    if matches!(key, AppKey::Escape | AppKey::Char('q')) {
        state.overlay = None;
    } else if let Some(SessionOverviewOverlay::Ready { report, cursor }) =
        &mut state.session_overview
    {
        let last = report.rows.len().saturating_sub(1);
        *cursor = match key {
            AppKey::Down | AppKey::Char('j') => cursor.saturating_add(1).min(last),
            AppKey::Up | AppKey::Char('k') => cursor.saturating_sub(1),
            AppKey::PageDown => cursor.saturating_add(10).min(last),
            AppKey::PageUp => cursor.saturating_sub(10),
            AppKey::Home | AppKey::CtrlA => 0,
            AppKey::End => last,
            _ => *cursor,
        };
    }
    Vec::new()
}
