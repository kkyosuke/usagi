//! Workspace restore plan overlay reducer.
//!
//! Displays interrupted/sleeping Agents and interrupted generic terminals
//! projected by the daemon's `restore_plan` endpoint. Opening the overlay is
//! strictly read-only: nothing spawns or resumes until the user explicitly
//! confirms with `Enter`. Each selected item runs under its own independent
//! [`OperationId`] so partial successes and individual failures stay visible.

use usagi_core::domain::id::{OperationId, WorkspaceId};
use usagi_core::domain::restore_plan::{
    RestoreContinuationRef, RestorePlanItem, WorkspaceRestorePlan,
};

use super::{AppKey, AppState, Effect, Notice, Overlay};

/// Execution status of one row in the restore plan checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreItemStatus {
    Pending,
    InFlight(OperationId),
    Succeeded,
    Failed(String),
}

/// One row inside [`RestorePlanOverlayState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlanEntry {
    pub item: RestorePlanItem,
    pub selected: bool,
    pub status: RestoreItemStatus,
}

impl RestorePlanEntry {
    /// Whether this row can currently be toggled or included in a restore pass.
    #[must_use]
    pub const fn selectable(&self) -> bool {
        self.item.resumable
            && self.item.target.is_some()
            && matches!(
                self.status,
                RestoreItemStatus::Pending | RestoreItemStatus::Failed(_)
            )
    }
}

/// Pure reducer state for the workspace restore plan overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlanOverlayState {
    pub loading: bool,
    pub error: Option<String>,
    pub entries: Vec<RestorePlanEntry>,
    pub cursor: usize,
    pub feedback: Option<String>,
}

impl RestorePlanOverlayState {
    /// Initial loading state shown while fetching `DaemonRequest::RestorePlan`.
    #[must_use]
    pub const fn loading() -> Self {
        Self {
            loading: true,
            error: None,
            entries: Vec::new(),
            cursor: 0,
            feedback: None,
        }
    }

    /// Construct from a daemon-authoritative [`WorkspaceRestorePlan`].
    /// Resumable items default to checked; non-resumable items stay unchecked
    /// and remain visible with their safe reason.
    #[must_use]
    pub fn from_plan(plan: WorkspaceRestorePlan) -> Self {
        let entries = plan
            .items
            .into_iter()
            .map(|item| {
                let selected = item.resumable && item.target.is_some();
                RestorePlanEntry {
                    item,
                    selected,
                    status: RestoreItemStatus::Pending,
                }
            })
            .collect();
        Self {
            loading: false,
            error: None,
            entries,
            cursor: 0,
            feedback: None,
        }
    }

    /// Number of restore operations currently executing.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.status, RestoreItemStatus::InFlight(_)))
            .count()
    }

    /// Number of checked, selectable entries ready to run on `Enter`.
    #[must_use]
    pub fn selected_runnable_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.selected && entry.selectable())
            .count()
    }

    fn summary_feedback(&self) -> Option<String> {
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut in_flight = 0usize;
        for entry in &self.entries {
            match entry.status {
                RestoreItemStatus::Succeeded => succeeded += 1,
                RestoreItemStatus::Failed(_) => failed += 1,
                RestoreItemStatus::InFlight(_) => in_flight += 1,
                RestoreItemStatus::Pending => {}
            }
        }
        if in_flight > 0 {
            return Some(format!(
                "Restoring ({in_flight} in progress, {succeeded} restored, {failed} failed)…"
            ));
        }
        if succeeded == 0 && failed == 0 {
            return None;
        }
        if failed == 0 {
            Some(format!("Restored {succeeded} item(s)."))
        } else {
            Some(format!(
                "Restored {succeeded} item(s); {failed} failed (press Enter to retry failed items)."
            ))
        }
    }
}

pub(super) fn open_restore_plan(state: &mut AppState, arguments: &str) -> Vec<Effect> {
    if !arguments.trim().is_empty() {
        state.notice = Some(Notice::new("restore takes no arguments (usage: restore)"));
        return Vec::new();
    }
    state.overlay = Some(Overlay::RestorePlan);
    state.restore_plan = Some(RestorePlanOverlayState::loading());
    state.notice = None;
    vec![Effect::LoadRestorePlan {
        workspace: state.workspace,
    }]
}

pub(super) fn update_restore_plan(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    let Some(plan) = state.restore_plan.as_mut() else {
        state.overlay = None;
        return Vec::new();
    };
    match key {
        AppKey::Escape | AppKey::Char('q' | 'Q') => {
            state.restore_plan = None;
            state.overlay = None;
            Vec::new()
        }
        AppKey::Up | AppKey::Char('k') => {
            if !plan.entries.is_empty() {
                plan.cursor = plan.cursor.saturating_sub(1);
            }
            Vec::new()
        }
        AppKey::Down | AppKey::Char('j') => {
            if plan.cursor + 1 < plan.entries.len() {
                plan.cursor += 1;
            }
            Vec::new()
        }
        AppKey::Char(' ') => {
            if let Some(entry) = plan.entries.get_mut(plan.cursor) {
                if entry.selectable() {
                    entry.selected = !entry.selected;
                    plan.feedback = None;
                } else {
                    plan.feedback = Some(
                        entry
                            .item
                            .reason
                            .clone()
                            .unwrap_or_else(|| "This item cannot be resumed.".to_owned()),
                    );
                }
            }
            Vec::new()
        }
        AppKey::Char('a' | 'A') => {
            let all_selected = plan
                .entries
                .iter()
                .filter(|entry| entry.selectable())
                .all(|entry| entry.selected);
            let next = !all_selected;
            for entry in &mut plan.entries {
                if entry.selectable() {
                    entry.selected = next;
                }
            }
            plan.feedback = None;
            Vec::new()
        }
        AppKey::Char('r' | 'R') => {
            if plan.in_flight_count() > 0 {
                plan.feedback = Some("Wait for in-progress restores to finish.".to_owned());
                return Vec::new();
            }
            *plan = RestorePlanOverlayState::loading();
            vec![Effect::LoadRestorePlan {
                workspace: state.workspace,
            }]
        }
        AppKey::Enter => {
            if plan.loading {
                return Vec::new();
            }
            let workspace = state.workspace;
            let mut effects = Vec::new();
            for entry in &mut plan.entries {
                let Some(target) = (entry.selected && entry.selectable())
                    .then(|| entry.item.target.clone())
                    .flatten()
                else {
                    continue;
                };
                let operation_id = OperationId::new();
                entry.status = RestoreItemStatus::InFlight(operation_id);
                effects.push(Effect::ExecuteRestoreItem {
                    workspace,
                    continuation: entry.item.continuation,
                    target,
                    operation_id,
                });
            }
            if effects.is_empty() {
                plan.feedback = Some("No resumable items selected.".to_owned());
            } else {
                plan.feedback = plan.summary_feedback();
            }
            effects
        }
        _ => Vec::new(),
    }
}

pub(super) fn apply_restore_plan_loaded(
    state: &mut AppState,
    workspace: WorkspaceId,
    plan: WorkspaceRestorePlan,
) -> Vec<Effect> {
    if workspace != state.workspace || state.overlay != Some(Overlay::RestorePlan) {
        return Vec::new();
    }
    state.restore_plan = Some(RestorePlanOverlayState::from_plan(plan));
    Vec::new()
}

pub(super) fn apply_restore_plan_error(
    state: &mut AppState,
    workspace: WorkspaceId,
    message: String,
) -> Vec<Effect> {
    if workspace != state.workspace || state.overlay != Some(Overlay::RestorePlan) {
        return Vec::new();
    }
    state.restore_plan = Some(RestorePlanOverlayState {
        loading: false,
        error: Some(message),
        entries: Vec::new(),
        cursor: 0,
        feedback: None,
    });
    Vec::new()
}

pub(super) fn apply_restore_item_completed(
    state: &mut AppState,
    workspace: WorkspaceId,
    continuation: RestoreContinuationRef,
    operation_id: OperationId,
    result: Result<(), String>,
) -> Vec<Effect> {
    if workspace != state.workspace {
        return Vec::new();
    }
    let succeeded = result.is_ok();
    if let Some(plan) = state.restore_plan.as_mut()
        && let Some(entry) = plan.entries.iter_mut().find(|entry| {
            entry.item.continuation == continuation
                && entry.status == RestoreItemStatus::InFlight(operation_id)
        })
    {
        match result {
            Ok(()) => {
                entry.status = RestoreItemStatus::Succeeded;
                entry.selected = false;
            }
            Err(message) => {
                entry.status = RestoreItemStatus::Failed(message);
            }
        }
        plan.feedback = plan.summary_feedback();
    }
    if succeeded {
        vec![Effect::RefreshSessions { workspace }]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use usagi_core::domain::agent::AgentResumeTarget;
    use usagi_core::domain::id::{
        AgentContinuationRef, AgentResumeSourceId, AgentRuntimeId, DaemonGeneration, SessionId,
        TerminalContinuationRef, TerminalId, TerminalRef, TerminalResumeSourceId, WorkspaceId,
        WorktreeId,
    };
    use usagi_core::domain::restore_plan::{
        RestoreContinuationRef, RestoreItemKind, RestorePlanItem, RestoreResumeTarget,
        WorkspaceRestorePlan,
    };
    use usagi_core::domain::terminal_launch::{TerminalProfileId, TerminalResumeTarget};

    use super::{
        RestoreItemStatus, RestorePlanOverlayState, apply_restore_item_completed,
        apply_restore_plan_error, apply_restore_plan_loaded, open_restore_plan,
        update_restore_plan,
    };
    use crate::usecase::application::controller::{AppKey, AppState, Effect, Overlay};

    fn term(ws: WorkspaceId, session: Option<SessionId>, wt: WorktreeId) -> TerminalRef {
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: ws,
            session_id: session,
            worktree_id: wt,
        }
    }

    fn sample_plan(ws: WorkspaceId) -> WorkspaceRestorePlan {
        let wt = WorktreeId::new();
        let session = SessionId::new();
        let agent_cont = AgentContinuationRef::new();
        let agent_rt = AgentRuntimeId::new();
        let agent_target = AgentResumeTarget {
            continuation: agent_cont,
            source: AgentResumeSourceId::new(),
            workspace_id: ws,
            session_id: Some(session),
            worktree_id: wt,
            runtime_id: agent_rt,
            adapter_revision: 1,
        };
        let gen_cont = TerminalContinuationRef::new();
        let gen_term = term(ws, None, wt);
        let gen_target = TerminalResumeTarget {
            workspace_id: ws,
            session_id: None,
            worktree_id: wt,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            profile_revision: 1,
            continuation: gen_cont,
            source_id: TerminalResumeSourceId::new(),
            source_terminal: gen_term.clone(),
        };
        WorkspaceRestorePlan {
            workspace_id: ws,
            items: vec![
                RestorePlanItem {
                    kind: RestoreItemKind::Agent,
                    workspace_id: ws,
                    session_id: Some(session),
                    continuation: RestoreContinuationRef::Agent(agent_cont),
                    source_terminal: term(ws, Some(session), wt),
                    label: "claude".to_owned(),
                    resumable: true,
                    reason: Some("interrupted; ready to resume".to_owned()),
                    target: Some(RestoreResumeTarget::Agent(agent_target)),
                    screen_checkpoint: None,
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: ws,
                    session_id: None,
                    continuation: RestoreContinuationRef::Terminal(gen_cont),
                    source_terminal: gen_term,
                    label: "login-shell".to_owned(),
                    resumable: true,
                    reason: Some("interrupted; ready to open replacement shell".to_owned()),
                    target: Some(RestoreResumeTarget::Terminal(gen_target)),
                    screen_checkpoint: None,
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Agent,
                    workspace_id: ws,
                    session_id: Some(session),
                    continuation: RestoreContinuationRef::Agent(AgentContinuationRef::new()),
                    source_terminal: term(ws, Some(session), wt),
                    label: "codex".to_owned(),
                    resumable: false,
                    reason: Some("provider conversation id was not captured".to_owned()),
                    target: None,
                    screen_checkpoint: None,
                },
            ],
        }
    }

    // Single reducer scenario walks open, load error, reload, selection toggles, partial completion, retry, and empty plan handling.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn restore_plan_never_auto_runs_and_tracks_partial_success_and_retry() {
        fn extract_restore_op(
            effect: &Effect,
        ) -> Option<(usagi_core::domain::id::OperationId, RestoreContinuationRef)> {
            match effect {
                Effect::ExecuteRestoreItem {
                    operation_id,
                    continuation,
                    ..
                } => Some((*operation_id, *continuation)),
                _ => None,
            }
        }

        let ws = WorkspaceId::new();
        let mut state = AppState::home(ws, Vec::new());

        // Arguments are rejected with usage feedback.
        let rejected = open_restore_plan(&mut state, "--now");
        assert_eq!(rejected, []);
        assert_eq!(state.overlay(), None);

        // Opening only loads the read-only plan.
        let effects = open_restore_plan(&mut state, "");
        assert_eq!(state.overlay(), Some(Overlay::RestorePlan));
        assert_eq!(effects, vec![Effect::LoadRestorePlan { workspace: ws }]);
        assert!(state.restore_plan().unwrap().loading);
        // Enter while loading does nothing.
        assert_eq!(update_restore_plan(&mut state, &AppKey::Enter), []);

        // Foreign workspace events are ignored.
        assert_eq!(
            apply_restore_plan_loaded(&mut state, WorkspaceId::new(), sample_plan(ws)),
            []
        );
        assert_eq!(
            apply_restore_plan_error(&mut state, WorkspaceId::new(), "boom".to_owned()),
            []
        );

        // Load error populates error banner, `r` reloads.
        assert_eq!(
            apply_restore_plan_error(&mut state, ws, "daemon offline".to_owned()),
            []
        );
        assert_eq!(
            state.restore_plan().unwrap().error.as_deref(),
            Some("daemon offline")
        );
        assert_eq!(
            update_restore_plan(&mut state, &AppKey::Char('r')),
            vec![Effect::LoadRestorePlan { workspace: ws }]
        );

        // Plan loaded: resumable items selected, non-resumable unchecked.
        let plan = sample_plan(ws);
        let cont0 = plan.items[0].continuation;
        let cont1 = plan.items[1].continuation;
        assert_eq!(apply_restore_plan_loaded(&mut state, ws, plan), []);
        let overlay = state.restore_plan().unwrap();
        assert_eq!(overlay.selected_runnable_count(), 2);
        assert!(overlay.entries[0].selected);
        assert!(overlay.entries[1].selected);
        assert!(!overlay.entries[2].selected);

        // Navigate down to non-resumable row and try Space -> surfaces reason.
        assert_eq!(update_restore_plan(&mut state, &AppKey::Down), []);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Down), []);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Down), []); // clamped
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char(' ')), []);
        assert_eq!(
            state.restore_plan().unwrap().feedback.as_deref(),
            Some("provider conversation id was not captured")
        );

        // Navigate up and toggle row 1 off then select-all twice.
        assert_eq!(update_restore_plan(&mut state, &AppKey::Up), []);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char(' ')), []);
        assert!(!state.restore_plan().unwrap().entries[1].selected);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char('a')), []);
        assert_eq!(state.restore_plan().unwrap().selected_runnable_count(), 2);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char('a')), []);
        assert_eq!(state.restore_plan().unwrap().selected_runnable_count(), 0);
        // Enter with none selected warns without spawning.
        assert_eq!(update_restore_plan(&mut state, &AppKey::Enter), []);
        assert_eq!(
            state.restore_plan().unwrap().feedback.as_deref(),
            Some("No resumable items selected.")
        );

        // Select all and confirm with Enter -> emits 2 independent operations.
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char('a')), []);
        let dispatched = update_restore_plan(&mut state, &AppKey::Enter);
        assert_eq!(dispatched.len(), 2);
        assert_eq!(
            extract_restore_op(&Effect::RefreshSessions { workspace: ws }),
            None
        );
        let ops: Vec<_> = dispatched
            .iter()
            .filter_map(extract_restore_op)
            .map(|(op, _)| op)
            .collect();
        assert_eq!(ops.len(), 2);
        let (op0, op1) = (ops[0], ops[1]);
        assert_ne!(op0, op1);

        // Refresh while in-flight is refused cleanly.
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char('r')), []);
        assert!(
            state
                .restore_plan()
                .unwrap()
                .feedback
                .as_deref()
                .unwrap()
                .contains("in-progress")
        );

        // Partial success: item 0 succeeds, item 1 fails; unrelated op/ws ignored.
        assert_eq!(
            apply_restore_item_completed(&mut state, WorkspaceId::new(), cont0, op0, Ok(())),
            []
        );
        assert_eq!(
            apply_restore_item_completed(
                &mut state,
                ws,
                cont0,
                usagi_core::domain::id::OperationId::new(),
                Err("stale".to_owned()),
            ),
            []
        );
        let refresh = apply_restore_item_completed(&mut state, ws, cont0, op0, Ok(()));
        assert_eq!(refresh, vec![Effect::RefreshSessions { workspace: ws }]);
        assert_eq!(
            state.restore_plan().unwrap().entries[0].status,
            RestoreItemStatus::Succeeded
        );
        let fail_effects = apply_restore_item_completed(
            &mut state,
            ws,
            cont1,
            op1,
            Err("scope unavailable".to_owned()),
        );
        assert_eq!(fail_effects, []);
        assert_eq!(
            state.restore_plan().unwrap().entries[1].status,
            RestoreItemStatus::Failed("scope unavailable".to_owned())
        );
        assert!(
            state
                .restore_plan()
                .unwrap()
                .feedback
                .as_deref()
                .unwrap()
                .contains("1 failed")
        );

        // Pressing Enter retries only the failed item with a fresh OperationId.
        let retry = update_restore_plan(&mut state, &AppKey::Enter);
        assert_eq!(retry.len(), 1);
        let retry_ops: Vec<_> = retry.iter().filter_map(extract_restore_op).collect();
        assert_eq!(retry_ops.len(), 1);
        let (op1_retry, retry_cont) = retry_ops[0];
        assert_eq!(retry_cont, cont1);
        assert_ne!(op1_retry, op1);
        assert_eq!(
            apply_restore_item_completed(&mut state, ws, cont1, op1_retry, Ok(())),
            vec![Effect::RefreshSessions { workspace: ws }]
        );
        assert_eq!(
            state.restore_plan().unwrap().feedback.as_deref(),
            Some("Restored 2 item(s).")
        );

        // Unknown key is ignored; Esc closes overlay.
        assert_eq!(update_restore_plan(&mut state, &AppKey::Tab), []);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Escape), []);
        assert_eq!(state.overlay(), None);
        assert!(state.restore_plan().is_none());

        // Completion arriving after overlay closed still refreshes sessions on Ok.
        assert_eq!(
            apply_restore_item_completed(&mut state, ws, cont0, op0, Ok(())),
            vec![Effect::RefreshSessions { workspace: ws }]
        );

        // Defensive: missing overlay state closes cleanly.
        state.overlay = Some(Overlay::RestorePlan);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Down), []);
        assert_eq!(state.overlay(), None);

        // Empty plan navigation, summary_feedback None, and full controller::update dispatch.
        let mut empty_state = AppState::home(ws, Vec::new());
        let empty_plan = WorkspaceRestorePlan {
            workspace_id: ws,
            items: Vec::new(),
        };
        assert_eq!(
            RestorePlanOverlayState::from_plan(empty_plan.clone()).summary_feedback(),
            None
        );
        let _ = crate::usecase::application::controller::update(
            &mut empty_state,
            crate::usecase::application::controller::AppEvent::Key(AppKey::Char(':')),
        );
        let opened = crate::usecase::application::controller::update(
            &mut empty_state,
            crate::usecase::application::controller::AppEvent::Key(AppKey::SubmitOverview(
                "restore".to_owned(),
            )),
        );
        assert_eq!(opened, vec![Effect::LoadRestorePlan { workspace: ws }]);
        assert_eq!(
            crate::usecase::application::controller::update(
                &mut empty_state,
                crate::usecase::application::controller::AppEvent::Backend(
                    crate::usecase::application::controller::BackendEvent::RestorePlanError {
                        workspace: ws,
                        message: "offline".to_owned(),
                    }
                ),
            ),
            []
        );
        assert_eq!(
            crate::usecase::application::controller::update(
                &mut empty_state,
                crate::usecase::application::controller::AppEvent::Backend(
                    crate::usecase::application::controller::BackendEvent::RestorePlanLoaded {
                        workspace: ws,
                        plan: empty_plan,
                    }
                ),
            ),
            []
        );
        assert_eq!(update_restore_plan(&mut empty_state, &AppKey::Up), []);
        assert_eq!(
            update_restore_plan(&mut empty_state, &AppKey::Char(' ')),
            []
        );
        assert_eq!(
            crate::usecase::application::controller::update(
                &mut empty_state,
                crate::usecase::application::controller::AppEvent::Backend(
                    crate::usecase::application::controller::BackendEvent::RestoreItemCompleted {
                        workspace: ws,
                        continuation: cont0,
                        operation_id: op0,
                        result: Err("ignored".to_owned()),
                    }
                ),
            ),
            []
        );
    }

    #[test]
    fn restore_plan_overlay_state_summary_handles_empty_and_non_resumable_fallback() {
        let ws = WorkspaceId::new();
        let mut plan = sample_plan(ws);
        plan.items[2].reason = None;
        let mut state = AppState::home(ws, Vec::new());
        state.overlay = Some(Overlay::RestorePlan);
        state.restore_plan = Some(RestorePlanOverlayState::from_plan(plan));
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char('j')), []);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char('j')), []);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char(' ')), []);
        assert_eq!(
            state.restore_plan().unwrap().feedback.as_deref(),
            Some("This item cannot be resumed.")
        );
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char('k')), []);
        assert_eq!(state.restore_plan().unwrap().cursor, 1);
        assert_eq!(update_restore_plan(&mut state, &AppKey::Char('q')), []);
        assert_eq!(state.overlay(), None);
    }
}
