//! Director drawer / Director tab の選択と projection。

use super::{
    AgentTabIntent, AgentTabIntentMutation, AppEvent, AppKey, DirectorConversation,
    DirectorDrawerProjection, DirectorNew, DirectorNewProjection, DirectorOrganizationRow,
    DirectorRoute, Effect, HomeProjection, Key, LiveTerminalAction, OperationId, PaneKind, PaneTab,
    PointerEvent, PointerKind, SessionId, TabSelection, Target, TerminalViewProjection,
    WorkspaceDrawerFocus, WorkspaceForegroundInputOwner, WorkspaceIoRuntime, WorkspaceRuntime,
    activate_focused_interrupted_tab, drawer_agent_owns_escape, surface_agent_tab_intent_error,
    workspace_drawer_header_key, workspace_foreground_input_owner,
};

/// Route an input owned by the Director picker. Resize and runtime wake events
/// are not user input and keep flowing so geometry and backend progress cannot
/// stall behind the foreground owner.
pub(super) fn handle_director_picker_input(
    runtime: &mut WorkspaceRuntime,
    key: &Key,
) -> Option<Vec<Effect>> {
    if workspace_foreground_input_owner(runtime) == WorkspaceForegroundInputOwner::DirectorPicker {
        // Organization is management-owned, but its Director selector lives at
        // the pane seam because changing a row also persists exact Agent intent.
        // Let only those navigation keys reach `select_director_tab`; every
        // other non-Console input remains exclusive to the drawer.
        if matches!(runtime.state().director_new(), DirectorNew::Idle)
            && runtime.state().director_launching().is_none()
            && runtime.state().director_route() == DirectorRoute::Organization
        {
            let scroll = match key {
                Key::Live(LiveTerminalAction::ScrollUp) => Some((false, 1)),
                Key::Live(LiveTerminalAction::ScrollDown) => Some((true, 1)),
                Key::Live(LiveTerminalAction::ScrollBottom) => Some((true, usize::MAX)),
                Key::Live(LiveTerminalAction::Wheel {
                    up,
                    column,
                    row,
                    notches,
                }) => {
                    let (width, height) = runtime.state().size().unwrap_or((0, 0));
                    super::director_drawer::terminal_point_at(
                        usize::from(height),
                        usize::from(width),
                        0,
                        0,
                        *column,
                        *row,
                    )
                    .map(|_| (!*up, *notches))
                }
                _ => None,
            };
            if let Some((down, rows)) = scroll {
                runtime.scroll_director_organization(down, rows);
                return Some(Vec::new());
            }
            if matches!(
                key,
                Key::Up
                    | Key::Down
                    | Key::Live(LiveTerminalAction::PreviousTab | LiveTerminalAction::NextTab)
            ) {
                return None;
            }
        }
        return match key {
            Key::Resize | Key::Other => None,
            _ => Some(runtime.handle_key(key.clone())),
        };
    }
    // Console is not exclusive because its selected root Agent owns ordinary
    // terminal input. Its drawer-local open/close operations still precede PTY
    // forwarding and the Home reducer.
    if runtime.state().overlay().is_none()
        && runtime.state().director_drawer_open()
        && (matches!(
            key,
            Key::Live(LiveTerminalAction::Director | LiveTerminalAction::DirectorNew)
        ) || (matches!(key, Key::Escape) && !drawer_agent_owns_escape(runtime)))
    {
        Some(runtime.handle_key(key.clone()))
    } else {
        None
    }
}

/// Project the root pane entry into the frontmost Agent-only drawer.
///
fn selected_interrupted_info(
    tabs: &[PaneTab],
    selected: Option<&TabSelection>,
) -> (Option<String>, bool) {
    tabs.iter()
        .find_map(|tab| match tab {
            PaneTab::Interrupted(interrupted)
                if selected == Some(&TabSelection::Interrupted(interrupted.tab.continuation)) =>
            {
                Some((
                    Some(interrupted.tab.safe_detail().to_owned()),
                    interrupted.tab.resumable(),
                ))
            }
            _ => None,
        })
        .unwrap_or((None, false))
}

/// Stable identity and selection remain in the pane/intent reducers. This
/// adapter exposes only safe labels and the already-rendered VT rows.
pub(super) fn director_drawer_projection(
    ui: &WorkspaceIoRuntime,
    runtime: &WorkspaceRuntime,
    terminal_view: Option<&TerminalViewProjection>,
) -> DirectorDrawerProjection {
    if !runtime.state().director_drawer_open() {
        return DirectorDrawerProjection::default();
    }
    let pane = runtime.active_pane();
    let selected = runtime.director_selection();
    let mut conversations = Vec::new();
    for tab in pane.tabs() {
        let conversation = match tab {
            PaneTab::Live(live) if live.kind == PaneKind::Agent => Some(DirectorConversation {
                label: AgentTabIntent::safe_label_or_fallback(
                    ui.agent_continuation_for(&live.terminal),
                ),
                selected: matches!(
                    selected.as_ref(),
                    Some(TabSelection::Live(terminal)) if terminal.fences(&live.terminal)
                ),
            }),
            PaneTab::Interrupted(interrupted) => Some(DirectorConversation {
                label: interrupted.tab.safe_label(),
                selected: matches!(
                    selected.as_ref(),
                    Some(TabSelection::Interrupted(continuation))
                        if *continuation == interrupted.tab.continuation
                ),
            }),
            PaneTab::Pending(pending) if pending.kind == PaneKind::Agent => {
                Some(DirectorConversation {
                    label: "Agent (starting)".to_owned(),
                    selected: matches!(
                        selected.as_ref(),
                        Some(TabSelection::Pending(operation)) if *operation == pending.operation
                    ),
                })
            }
            PaneTab::Live(_)
            | PaneTab::Pending(_)
            | PaneTab::Ready(_)
            | PaneTab::InterruptedTerminal(_) => None,
        };
        if let Some(conversation) = conversation {
            conversations.push(conversation);
        }
    }
    let mut terminal_view = terminal_view.cloned();
    if let Some(view) = &mut terminal_view
        && view.feedback.is_none()
    {
        view.feedback = pane.error().map(str::to_owned);
    }
    let (interrupted_detail, interrupted_resumable) = if terminal_view.is_none() {
        selected_interrupted_info(pane.tabs(), selected.as_ref())
    } else {
        (None, false)
    };
    // Management routes do not draw `terminal_view`, but a root launch can
    // fail while an older live Director remains selected. Keep the pane-safe
    // reason at the route level as well as in the Console terminal projection.
    let feedback = pane.error().map(str::to_owned);
    let organization = if conversations
        .iter()
        .any(|conversation| conversation.selected)
    {
        let continuation = match &selected {
            Some(TabSelection::Live(terminal)) => ui.agent_continuation_for(terminal),
            Some(TabSelection::Interrupted(continuation)) => Some(*continuation),
            _ => None,
        };
        let mut rows = director_organization(ui, continuation);
        match selected {
            Some(TabSelection::Interrupted(_)) => "interrupted",
            Some(TabSelection::Pending(_)) => "starting",
            _ => "active",
        }
        .clone_into(&mut rows[0].status);
        rows
    } else {
        Vec::new()
    };
    DirectorDrawerProjection {
        focused: runtime.state().workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Director),
        route: runtime.state().director_route(),
        conversations,
        organization,
        organization_cursor: runtime.director_organization_cursor(),
        terminal_view,
        interrupted_detail,
        interrupted_resumable,
        feedback,
        new: director_new_projection(runtime),
    }
}

pub(super) fn director_new_projection(runtime: &WorkspaceRuntime) -> DirectorNewProjection {
    if runtime.state().director_launching().is_some() {
        return DirectorNewProjection::Launching;
    }
    match runtime.state().director_new() {
        DirectorNew::Idle => DirectorNewProjection::Ready,
        DirectorNew::Empty => DirectorNewProjection::Empty,
        DirectorNew::Choosing(selected) => {
            let targets = crate::usecase::agent_command::launch_targets(
                runtime.state().available_models(),
                runtime.state().configured_agent_models(),
            );
            let candidates = targets
                .iter()
                .map(crate::usecase::agent_command::LaunchTarget::token)
                .collect::<Vec<_>>();
            let selected = targets
                .iter()
                .position(|target| {
                    target.cli == selected
                        && target.model.as_ref() == runtime.state().director_new_model()
                })
                .unwrap_or(0);

            DirectorNewProjection::Choosing {
                candidates,
                selected,
            }
        }
    }
}

fn organization_status(
    lifecycle: Option<usagi_core::domain::session_lifecycle::SessionLifecycle>,
    agent: Option<usagi_core::domain::agent::AgentStatus>,
    agent_phase: Option<usagi_core::domain::session_lifecycle::AgentPhase>,
) -> &'static str {
    use usagi_core::domain::agent::AgentStatus;
    use usagi_core::domain::session_lifecycle::{AgentPhase, SessionLifecycle};
    match lifecycle {
        Some(SessionLifecycle::Creating) => "creating",
        Some(SessionLifecycle::Initializing) => "initializing",
        Some(SessionLifecycle::Deleting) => "deleting",
        Some(SessionLifecycle::Failed) => "failed",
        Some(SessionLifecycle::Available) | None => match (agent, agent_phase) {
            (_, Some(phase)) if phase.turn_stopped() => super::widgets::agent_status::label(phase),
            (Some(AgentStatus::Failed), _) => "failed",
            (_, Some(AgentPhase::Waiting)) => "waiting",
            (Some(AgentStatus::Starting), _) => "starting",
            (Some(AgentStatus::Running), _) | (_, Some(AgentPhase::Running)) => "running",
            (Some(AgentStatus::Idle), _) => "waiting",
            (Some(AgentStatus::Exited), _) => "stopped",
            (None, _) => "ready",
        },
    }
}

/// Computes compact background-activity and attention counts for the Home
/// header's `[ ♛ Director ]` button from the root Director phase and every
/// session descended from a Director conversation.
pub(super) fn director_header_status(
    ui: &WorkspaceIoRuntime,
    state: &crate::usecase::application::controller::AppState,
) -> super::views::workspace::DirectorHeaderStatus {
    use crate::usecase::application::controller::TargetPhase;
    use usagi_core::domain::agent::AgentStatus;
    use usagi_core::domain::session_lifecycle::{AgentPhase, SessionLifecycle};

    let mut status = super::views::workspace::DirectorHeaderStatus::default();
    let root_state_phase = state.phase_for(Target::Root(state.workspace()));
    let root_daemon_phase = ui.workspace.root_agent_phase();
    if root_daemon_phase.is_some_and(AgentPhase::turn_stopped) {
        status.failed = status.failed.saturating_add(1);
    } else if root_state_phase == TargetPhase::Waiting
        || root_daemon_phase == Some(AgentPhase::Waiting)
    {
        status.waiting = status.waiting.saturating_add(1);
    } else if root_state_phase == TargetPhase::Running
        || root_daemon_phase == Some(AgentPhase::Running)
    {
        status.running = status.running.saturating_add(1);
    }

    let roles = ui.workspace.session_roles();
    let mut included = roles
        .iter()
        .filter_map(|(id, role)| {
            (role.director_continuation.is_some()
                || (role.parent_session_id.is_none() && role.creator_continuation.is_some()))
            .then_some(*id)
        })
        .collect::<std::collections::BTreeSet<_>>();
    loop {
        let before = included.len();
        for (id, role) in roles {
            if role
                .parent_session_id
                .is_some_and(|parent| included.contains(&parent))
            {
                included.insert(*id);
            }
        }
        if included.len() == before {
            break;
        }
    }

    let lifecycles = ui.workspace.session_lifecycles();
    for session_id in ui.workspace.session_ids() {
        if !included.contains(session_id) {
            continue;
        }
        let lifecycle = lifecycles
            .get(session_id)
            .map(|projection| projection.lifecycle);
        if lifecycle == Some(SessionLifecycle::Deleting) {
            continue;
        }
        let role = roles.get(session_id);
        let agent = role.and_then(|role| role.agent_status);
        let role_phase = role.and_then(|role| role.agent_phase);
        let phase = state.phase_for(Target::Session(*session_id));
        if lifecycle == Some(SessionLifecycle::Failed)
            || agent == Some(AgentStatus::Failed)
            || role_phase.is_some_and(AgentPhase::turn_stopped)
        {
            status.failed = status.failed.saturating_add(1);
        } else if matches!(
            lifecycle,
            Some(SessionLifecycle::Creating | SessionLifecycle::Initializing)
        ) {
            status.running = status.running.saturating_add(1);
        } else if phase == TargetPhase::Waiting || role_phase == Some(AgentPhase::Waiting) {
            status.waiting = status.waiting.saturating_add(1);
        } else if phase == TargetPhase::Running
            || role_phase == Some(AgentPhase::Running)
            || matches!(agent, Some(AgentStatus::Starting | AgentStatus::Running))
        {
            status.running = status.running.saturating_add(1);
        }
    }
    status
}

fn append_organization_children(
    parent: Option<SessionId>,
    depth: usize,
    members: &[(SessionId, Option<SessionId>, DirectorOrganizationRow)],
    emitted: &mut std::collections::BTreeSet<SessionId>,
    rows: &mut Vec<DirectorOrganizationRow>,
) {
    for (id, member_parent, row) in members {
        if *member_parent == parent && emitted.insert(*id) {
            let mut row = row.clone();
            row.depth = depth;
            rows.push(row);
            append_organization_children(
                Some(*id),
                depth.saturating_add(1),
                members,
                emitted,
                rows,
            );
        }
    }
}

pub(super) fn director_organization(
    ui: &WorkspaceIoRuntime,
    continuation: Option<usagi_core::domain::id::AgentContinuationRef>,
) -> Vec<DirectorOrganizationRow> {
    let roles = ui.workspace.session_roles();
    let mut included = roles
        .iter()
        .filter_map(|(id, role)| {
            (continuation.is_some()
                && (role.director_continuation == continuation
                    || role.creator_continuation == continuation))
                .then_some(*id)
        })
        .collect::<std::collections::BTreeSet<_>>();
    loop {
        let before = included.len();
        for (id, role) in roles {
            if role
                .parent_session_id
                .is_some_and(|parent| included.contains(&parent))
            {
                included.insert(*id);
            }
        }
        if included.len() == before {
            break;
        }
    }
    let mut members = Vec::new();
    for (session_id, session) in ui
        .workspace
        .session_ids()
        .iter()
        .zip(ui.workspace.sessions())
    {
        if !included.contains(session_id) {
            continue;
        }
        let role_identity = roles
            .get(session_id)
            .and_then(|role| role.role_id.as_ref())
            .map_or_else(
                || "• Executor".to_owned(),
                |role| super::views::workspace::role_identity(role.as_str()),
            );
        let status = organization_status(
            ui.workspace
                .session_lifecycles()
                .get(session_id)
                .map(|projection| projection.lifecycle),
            roles.get(session_id).and_then(|role| role.agent_status),
            roles.get(session_id).and_then(|role| role.agent_phase),
        );
        let row = DirectorOrganizationRow {
            depth: 0,
            label: format!(
                "{role_identity} · {}",
                usagi_core::domain::presentation_text::sanitize_presentation_line(
                    session.display_label()
                )
            ),
            status: status.to_owned(),
            session_id: Some(*session_id),
        };
        members.push((
            *session_id,
            roles
                .get(session_id)
                .and_then(|role| role.parent_session_id)
                .filter(|parent| included.contains(parent)),
            row,
        ));
    }
    let mut rows = vec![DirectorOrganizationRow {
        depth: 0,
        label: format!("{} Director", super::director_drawer::DIRECTOR_ICON),
        status: "active".into(),
        session_id: None,
    }];
    let mut emitted = std::collections::BTreeSet::new();
    append_organization_children(None, 1, &members, &mut emitted, &mut rows);
    // Corrupt or retention-truncated parentage is still visible, but never
    // allowed to form an unbounded/cyclic presentation walk.
    for (id, _, row) in members {
        if emitted.insert(id) {
            let mut row = row;
            row.depth = 1;
            rows.push(row);
        }
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DirectorTabSelection {
    Unhandled,
    Handled,
    Selected,
}

pub(super) fn select_director_tab_outcome(
    key: &Key,
    ui: &mut WorkspaceIoRuntime,
    runtime: &mut WorkspaceRuntime,
) -> DirectorTabSelection {
    if runtime.state().workspace_drawer_focus() != Some(WorkspaceDrawerFocus::Director)
        || runtime.state().overlay().is_some()
    {
        return DirectorTabSelection::Unhandled;
    }
    let direction = match key {
        Key::Live(LiveTerminalAction::NextTab) => {
            crate::usecase::application::controller::TabDirection::Next
        }
        Key::Live(LiveTerminalAction::PreviousTab) => {
            crate::usecase::application::controller::TabDirection::Previous
        }
        Key::Down if runtime.state().director_route() == DirectorRoute::Organization => {
            crate::usecase::application::controller::TabDirection::Next
        }
        Key::Up if runtime.state().director_route() == DirectorRoute::Organization => {
            crate::usecase::application::controller::TabDirection::Previous
        }
        _ => return DirectorTabSelection::Unhandled,
    };
    if runtime.state().director_launching().is_some()
        || !matches!(runtime.state().director_new(), DirectorNew::Idle)
    {
        return DirectorTabSelection::Handled;
    }
    let Some(selection) = runtime.agent_selection_after_select(direction) else {
        return DirectorTabSelection::Handled;
    };
    let continuation = match &selection {
        TabSelection::Live(terminal) => ui.agent_continuation_for(terminal),
        TabSelection::Interrupted(continuation) => Some(*continuation),
        TabSelection::Pending(_)
        | TabSelection::Ready(_)
        | TabSelection::InterruptedTerminal(_) => None,
    };
    match ui.mutate_agent_intent(AgentTabIntentMutation::Select {
        session_id: None,
        continuation,
    }) {
        Ok(()) => {
            let _ = runtime.select_tab_selection(selection);
            DirectorTabSelection::Selected
        }
        Err(error) => {
            surface_agent_tab_intent_error(runtime, error);
            DirectorTabSelection::Handled
        }
    }
}

#[cfg(test)]
pub(super) fn select_director_tab(
    key: &Key,
    ui: &mut WorkspaceIoRuntime,
    runtime: &mut WorkspaceRuntime,
) -> bool {
    select_director_tab_outcome(key, ui, runtime) != DirectorTabSelection::Unhandled
}

pub(super) fn select_director_tab_and_activate(
    key: &Key,
    ui: &mut WorkspaceIoRuntime,
    runtime: &mut WorkspaceRuntime,
    pending_targets: &mut std::collections::HashMap<OperationId, Target>,
) -> bool {
    let outcome = select_director_tab_outcome(key, ui, runtime);
    if outcome == DirectorTabSelection::Selected
        && matches!(runtime.state().director_route(), DirectorRoute::Console)
    {
        activate_focused_interrupted_tab(ui, runtime, pending_targets);
    }
    outcome != DirectorTabSelection::Unhandled
}

pub(super) fn is_director_new_click(
    key: &Key,
    runtime: &WorkspaceRuntime,
    height: usize,
    width: usize,
) -> bool {
    let (column, row) = match key {
        Key::Click { column, row }
        | Key::Pointer(PointerEvent {
            kind: PointerKind::Down,
            column,
            row,
        }) => (*column, *row),
        _ => return false,
    };
    let launching = runtime.state().director_launching().is_some();
    runtime.state().overlay().is_none()
        && runtime.state().director_drawer_open()
        && runtime.state().workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Director)
        && matches!(runtime.state().director_new(), DirectorNew::Idle)
        && super::director_drawer::new_button_at(height, width, column, row, launching)
}

/// Resolve the Director's New button before route-local input.
pub(super) fn open_director_from_new_button(
    runtime: &mut WorkspaceRuntime,
    key: &Key,
    height: usize,
    width: usize,
) -> Option<Vec<Effect>> {
    is_director_new_click(key, runtime, height, width)
        .then(|| runtime.apply_event(AppEvent::Key(AppKey::OpenDirectorNew)))
}

/// Resolve a click or Enter press on a child session row inside
/// `Director / Organization` into an immediate Closeup visit.
pub(super) fn open_director_organization_session(
    runtime: &mut WorkspaceRuntime,
    key: &Key,
    height: usize,
    width: usize,
    projection: &DirectorDrawerProjection,
) -> Option<Vec<Effect>> {
    if runtime.state().overlay().is_some()
        || !runtime.state().director_drawer_open()
        || runtime.state().workspace_drawer_focus() != Some(WorkspaceDrawerFocus::Director)
        || runtime.state().director_launching().is_some()
        || !matches!(runtime.state().director_new(), DirectorNew::Idle)
        || runtime.state().director_route() != DirectorRoute::Organization
    {
        return None;
    }
    let session = match key {
        Key::Click { column, row }
        | Key::Pointer(PointerEvent {
            kind: PointerKind::Down,
            column,
            row,
        }) => super::director_drawer::organization_session_at(
            height, width, projection, *column, *row,
        )?,
        Key::Enter => {
            let index = projection
                .organization_cursor
                .min(projection.organization.len().saturating_sub(1));
            projection.organization.get(index)?.session_id?
        }
        _ => return None,
    };
    if !runtime.state().session_can_use(session) {
        return Some(Vec::new());
    }
    let mut effects = runtime.apply_event(AppEvent::Key(AppKey::ToggleDirectorDrawer));
    if runtime.state().root_terminal_drawer_open() {
        effects.extend(runtime.apply_event(AppEvent::Key(AppKey::ToggleRootTerminalDrawer)));
    }
    effects.extend(runtime.apply_event(AppEvent::VisitSession(session)));
    Some(effects)
}

/// Apply a workspace-drawer header button while Director is open, before its
/// exclusive picker consumes the press. Existing modals keep precedence, a
/// full-height workspace terminal occluding the clicked row-0 column owns that
/// border cell instead of the covered header button, and a closed Director
/// continues through the ordinary Home header route.
pub(super) fn apply_drawer_header_while_director_open(
    runtime: &mut WorkspaceRuntime,
    key: &Key,
    height: usize,
    width: usize,
    home: &HomeProjection,
) -> Option<Vec<Effect>> {
    if runtime.state().overlay().is_some() || !runtime.state().director_drawer_open() {
        return None;
    }
    let header_key = workspace_drawer_header_key(key, width, home)?;
    let full_width_shell_in_front = super::director_drawer::geometry(height, width).full_width
        && runtime.state().workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Terminal);
    if full_width_shell_in_front
        && runtime.state().root_terminal_drawer_open()
        && runtime.state().root_terminal_full_height()
    {
        return None;
    }
    Some(runtime.apply_event(AppEvent::Key(header_key)))
}

pub(super) fn is_director_new_pointer(
    key: &Key,
    runtime: &WorkspaceRuntime,
    height: usize,
    width: usize,
) -> bool {
    let (column, row) = match key {
        Key::Click { column, row } | Key::Pointer(PointerEvent { column, row, .. }) => {
            (*column, *row)
        }
        _ => return false,
    };
    let launching = runtime.state().director_launching().is_some();
    runtime.state().overlay().is_none()
        && runtime.state().director_drawer_open()
        && runtime.state().workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Director)
        && super::director_drawer::new_button_region_at(height, width, column, row, launching)
}

pub(super) fn complete_director_launch(
    runtime: &mut WorkspaceRuntime,
    target: Target,
    operation: OperationId,
    succeeded: bool,
) {
    if matches!(target, Target::Root(_)) {
        let _ = runtime.apply_event(AppEvent::DirectorLaunchFinished {
            operation,
            succeeded,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usagi_core::domain::agent::ModelSelector;
    use usagi_core::domain::id::WorkspaceId;
    use usagi_core::domain::settings::{AvailableModels, DefaultModel};

    #[test]
    fn exceptional_turns_override_the_live_dispatch_label() {
        use usagi_core::domain::{agent::AgentStatus, session_lifecycle::AgentPhase};
        for (phase, label) in [
            (AgentPhase::Paused, "paused"),
            (AgentPhase::AuthFailed, "auth failed"),
            (AgentPhase::RateLimited, "rate limited"),
            (AgentPhase::TurnFailed, "turn failed"),
        ] {
            assert_eq!(
                organization_status(None, Some(AgentStatus::Running), Some(phase)),
                label
            );
        }
    }

    #[test]
    fn director_new_projection_includes_workspace_configured_models() {
        let mut runtime = WorkspaceRuntime::new(WorkspaceId::new(), Vec::new());
        runtime.set_agent_models(
            AvailableModels::new([DefaultModel::Claude]),
            DefaultModel::Claude,
        );
        runtime.set_configured_agent_models(
            crate::usecase::agent_command::ConfiguredAgentModels::new([(
                DefaultModel::Claude,
                vec![ModelSelector::new("claude-opus-4-6").unwrap()],
            )]),
        );
        let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::OpenDirectorNew));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Down));
        assert_eq!(
            director_new_projection(&runtime),
            DirectorNewProjection::Choosing {
                candidates: vec!["claude".to_owned(), "claude:claude-opus-4-6".to_owned()],
                selected: 1,
            }
        );
    }
}
