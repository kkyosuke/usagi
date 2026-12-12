//! 実端末の Home frame loop（drain → poll → render → input → dispatch）と screen graph の起動。

use std::io;
use std::sync::mpsc;

use crate::usecase::application::metrics::ArtifactCount;

use super::{
    AgentTabIntentMutation, AppEvent, AppKey, AppState, Arc, AvailableAgentModels, BTreeMap,
    BTreeSet, BackendEvent, BackendFlow, Color, Completions, Config, ConfigStep, ConfirmationView,
    ControllerBackendFactory, ControllerHost, ControllerHostAction, DaemonBackend, DateTime,
    Effect, EntryForm, Exit, FRAME_EVENT_BUDGET, Feedback, GARDEN_OBSERVATION_BACKOFF,
    GARDEN_OBSERVATION_INTERVAL, GardenClick, GardenInputRoute, GardenObservationCompletion,
    Geometry, GitDiff, HomeFrameMaterial, HomeHeaderAction, HomeMode, HomeProjection, IconMode,
    IdleWatch, Key, LiveTerminalAction, LiveTerminalControls, MetricsBackend, MetricsProjection,
    MissingWorkspacePrompt, New, NewStep, Notice, ObservationLane, Open, OpenStep, OperationId,
    Overlay, OverlayIntent, PROJECT_BAR_ROWS, PaneLaunch, PaneTab, Path, PendingCreate,
    PendingWorkspaceCreate, PointerEvent, PointerKind, PrModalClickRoute, ProjectBarTarget,
    ProjectedSession, REGISTRY_REFRESH_INTERVAL, Receiver, RestoreJobOutcome, RestoreRetryState,
    Route, Screen, SessionBackendCompletion, SessionCommand, SessionCommandLane, SessionId,
    SessionRefreshPort, SessionWorktreeHint, SettingsPort, Start, Style, TabSelection, Target,
    Terminal, TerminalRef, TerminalViewProjection, Utc, Welcome, WelcomeStep, Workspace,
    WorkspaceConfigContext, WorkspaceCreateEffect, WorkspaceCreateToken, WorkspaceDeck,
    WorkspaceDrawerFocus, WorkspaceEntryPolicy, WorkspaceInputRoute, WorkspaceIoRuntime,
    WorkspaceLoader, WorkspaceRuntime, WorkspaceSnapshot, WorkspaceStep, WorkspaceView,
    activate_focused_interrupted_tab, activate_workspace_responsive, adjust_project_bar_pointer,
    adopt_session_command_lane, apply_drawer_header_while_director_open, apply_restore_completion,
    begin_session_command, begin_session_rename, close_exited_panes, closes_workspace_help,
    compose_workspace_shell_frame, controller_terminal_view, deliver_carried_outcome,
    director_drawer_projection, director_header_status, dismiss_pr_modal_on_project_bar_click,
    drain_pane_completions_into_runtime, drain_pane_launches, drain_session_completions,
    drain_session_refresh, enqueue_pane_launch, enter_workspace, enter_workspace_deck,
    entry_help_context, fail_terminal_launch, focus_workspace_drawer_from_pointer,
    foreground_terminal_geometry, garden_fits, garden_shell_owned_wake,
    handle_interrupted_removal_confirmation, home_header_action_at,
    intercept_live_terminal_control, managed_background_terminal,
    managed_background_terminal_geometry, new_project_notice, open_director_from_new_button,
    open_director_organization_session, open_failure_notice, open_from_registry,
    opens_workspace_help, prepare_activation_settings, prepare_batch_settings,
    prepare_deck_workspace, prepare_workspace_deck, project_bar, project_controller_sessions,
    relative_time_clock, remember_registry_workspace, remember_workspace_controller_state,
    remove_registry_paths, render_home, render_home_at, render_missing_workspace_prompt,
    render_open, restore_workspace_closeup, restore_workspace_controller_state,
    retarget_drawer_chords, right_pane_tab_at, route_garden_input, route_pr_modal_click,
    route_workspace_input_before_reducer, run_workspace_config, save_config_responsive,
    save_config_source_responsive, scroll_key_help, select_right_pane_tab, session_name_for,
    sidebar_pointer_event, spawn_garden_observation_job, spawn_restore_job, step_config, step_new,
    step_open, step_welcome, surface_agent_tab_intent_error, sync_overlay_session_roots,
    sync_runtime_sessions, sync_terminal_selection_motions, visit_garden_agent,
    workspace_has_unsaved_surface, workspace_help_context, workspace_navigation_target,
    workspace_terminal_attachments,
};

/// Render a single static Home frame from a workspace snapshot, using the same
/// controller projection as the interactive loop.
///
/// This is the non-interactive `usagi open <path>` fallback (no terminal), so
/// it shows the initial project bar and Home surface: root selected/active, the
/// snapshot's sessions, and the `+ new session` row. The composition root passes
/// the resolved global icon preference just as it does for the interactive loop.
#[must_use]
pub fn render_home_snapshot(
    height: usize,
    width: usize,
    snapshot: &WorkspaceSnapshot,
    icon_mode: IconMode,
) -> Vec<String> {
    let (height, width) = super::widgets::normalize_size(height, width);
    let workspace = WorkspaceView::with_runtime_ids(
        snapshot.workspace.clone(),
        snapshot.state.clone(),
        snapshot.session_ids.clone(),
    );
    let sessions: Vec<ProjectedSession> = workspace
        .sessions()
        .iter()
        .zip(workspace.session_ids())
        .map(|(record, id)| {
            let mut projected = ProjectedSession::from_record(*id, record);
            if let Some(projection) = snapshot.session_lifecycles.get(id) {
                projected.lifecycle = projection.lifecycle;
                projected
                    .failure_stage
                    .clone_from(&projection.failure_stage);
                projected
                    .failure_summary
                    .clone_from(&projection.failure_summary);
            }
            projected
        })
        .collect();
    let state = AppState::home(snapshot.workspace_id, snapshot.session_ids.clone());
    let projection = HomeProjection::from_state(&state, &snapshot.workspace.name, &sessions)
        .with_icon_mode(icon_mode);
    let mut frame = Vec::with_capacity(height);
    frame.push(project_bar(&WorkspaceDeck::new(snapshot), width).line);
    frame.extend(render_home(
        height.saturating_sub(PROJECT_BAR_ROWS),
        width,
        &projection,
    ));
    frame
}

type SessionMaterialKey = (u64, Option<SessionId>, u64, u64, u64, u64, u64);

/// Cheap dependency vector for the owned Home projection. Equality is the
/// admission gate to projection construction; each revision is advanced by its
/// authoritative controller/daemon source, never by this cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FrameMaterialKey {
    pub(super) height: usize,
    pub(super) width: usize,
    pub(super) controller: (u64, u64),
    pub(super) sessions: SessionMaterialKey,
    pub(super) shell: u64,
    pub(super) metrics: u64,
    pub(super) terminal: (u64, u64, u64, u64),
    pub(super) animation: u64,
    pub(super) create_pending: Option<String>,
    /// Rounds of the Garden's cross-project observation that changed a plot.
    /// The other projects' rabbits are draw material this loop owns, so their
    /// change has to reach the key that admits a rebuild.
    pub(super) garden_observations: u64,
    pub(super) leader_pending: bool,
    pub(super) now: DateTime<Utc>,
}

impl FrameMaterialKey {
    /// Only controller admission can conservatively advance for a reducer no-op
    /// (for example Escape on the base route). Every other generation denotes
    /// changed draw material and can bypass an owned-projection equality scan.
    fn differs_only_by_controller(&self, other: &Self) -> bool {
        self.controller != other.controller
            && self.height == other.height
            && self.width == other.width
            && self.sessions == other.sessions
            && self.shell == other.shell
            && self.metrics == other.metrics
            && self.terminal == other.terminal
            && self.animation == other.animation
            && self.create_pending == other.create_pending
            && self.garden_observations == other.garden_observations
            && self.leader_pending == other.leader_pending
            && self.now == other.now
    }
}

#[allow(clippy::too_many_arguments)] // 注入された port をそのまま受け取る composition 境界で、束ねると呼び手が構造体を組むだけになる。
pub(super) fn home_frame_material(
    height: usize,
    width: usize,
    runtime: &WorkspaceRuntime,
    workspace_name: &str,
    sessions: &[ProjectedSession],
    metrics: Option<usagi_core::infrastructure::ipc::DaemonMetrics>,
    health: crate::usecase::application::daemon_health::DaemonHealthTracker,
    git_diffs: &BTreeMap<SessionId, GitDiff>,
    terminal_view: Option<TerminalViewProjection>,
    create_pending: Option<&str>,
    now: DateTime<Utc>,
) -> HomeFrameMaterial {
    let (managed_terminal_view, root_terminal_view) =
        if runtime.state().workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Terminal) {
            (None, terminal_view.map(Arc::new))
        } else {
            (terminal_view.map(Arc::new), None)
        };
    home_frame_material_shared(
        height,
        width,
        runtime,
        workspace_name,
        Arc::from(sessions.to_vec()),
        metrics,
        health,
        Arc::new(git_diffs.clone()),
        Arc::new(BTreeMap::new()),
        managed_terminal_view,
        root_terminal_view.as_deref(),
        create_pending,
        now,
        usagi_core::domain::settings::IconMode::default(),
    )
    .with_garden_animation(
        super::widgets::garden::runtime_tick(runtime.state().mascot_tick()),
        false,
    )
}

#[allow(clippy::too_many_arguments)] // 注入された port をそのまま受け取る composition 境界で、束ねると呼び手が構造体を組むだけになる。
pub(super) fn home_frame_material_shared(
    height: usize,
    width: usize,
    runtime: &WorkspaceRuntime,
    workspace_name: &str,
    sessions: Arc<[ProjectedSession]>,
    metrics: Option<usagi_core::infrastructure::ipc::DaemonMetrics>,
    health: crate::usecase::application::daemon_health::DaemonHealthTracker,
    git_diffs: Arc<BTreeMap<SessionId, GitDiff>>,
    artifact_counts: Arc<BTreeMap<SessionId, ArtifactCount>>,
    managed_terminal_view: Option<Arc<TerminalViewProjection>>,
    root_terminal_view: Option<&TerminalViewProjection>,
    create_pending: Option<&str>,
    now: DateTime<Utc>,
    icon_mode: usagi_core::domain::settings::IconMode,
) -> HomeFrameMaterial {
    let force_remove_confirmation =
        runtime
            .state()
            .force_remove_confirmation()
            .and_then(|(target, confirm)| {
                sessions
                    .iter()
                    .find(|session| session.id == target)
                    .map(|session| (session.label.clone(), confirm))
            });
    let root_terminal_projection = runtime.root_terminal_projection(root_terminal_view);
    let projection = HomeProjection::from_ordered_state(runtime.state(), workspace_name, sessions)
        .with_icon_mode(icon_mode)
        .with_pane(runtime.preview_pane())
        .with_metrics(metrics)
        .with_client_build(runtime.client_build().cloned())
        // Diagnostic-only material. It rides the frame material like every
        // other renderer input, so an idle Home still skips redraws.
        .with_health(health)
        .with_shared_git_diffs(git_diffs)
        .with_artifact_counts(artifact_counts)
        .with_shared_terminal_view(managed_terminal_view)
        .with_interrupted_history(runtime.preview_interrupted_history())
        .with_director_drawer(runtime.director_projection().clone())
        .with_director_header_status(runtime.director_header_status())
        .with_root_terminal_drawer(root_terminal_projection)
        .with_create_pending(create_pending.map(str::to_owned))
        .with_overlay_modals(
            runtime.overview_modal().cloned(),
            runtime.closeup_modal().cloned(),
        )
        // Last, once every surface that reads the animation clock is known.
        .collapse_animation_clock();
    HomeFrameMaterial {
        height,
        width,
        projection,
        interrupted_removal_confirmation: runtime.interrupted_removal_confirmation().map(
            |confirmation| {
                (
                    confirmation.tab().safe_label(),
                    confirmation.tab().safe_detail().to_owned(),
                    confirmation.is_confirm_selected(),
                )
            },
        ),
        quit_confirmation: (runtime.state().overlay() == Some(Overlay::QuitConfirmation))
            .then(|| runtime.state().exit_choice()),
        rename_session: runtime
            .state()
            .rename_session_form()
            .filter(|_| runtime.state().overlay() == Some(Overlay::RenameSession))
            .cloned(),
        create_error: runtime
            .state()
            .create_session_error()
            .map(|error| error.message.clone()),
        terminal_launch_error: runtime
            .state()
            .terminal_launch_error()
            .map(|error| error.message.clone()),
        agent_launch_error: runtime
            .state()
            .agent_launch_error()
            .map(|error| error.message.clone()),
        force_remove_confirmation,
        note_editor: runtime
            .state()
            .note_editor()
            .filter(|_| runtime.state().overlay() == Some(Overlay::Notes))
            .cloned(),
        environment_editor: runtime
            .state()
            .environment_editor()
            .filter(|_| runtime.state().overlay() == Some(Overlay::Environment))
            .cloned(),
        role_editor: runtime
            .state()
            .role_editor()
            .filter(|_| runtime.state().overlay() == Some(Overlay::Roles))
            .cloned(),
        // Garden canonicalization happens only after every composition-owned
        // source (notably Agent inventory and reduced motion) is attached.
        now: relative_time_clock(now),
    }
}

/// Compose the controller Home frame: [`render_home_at`] plus the shell
/// overlays it does not own (quit confirmation, create-failure dialog).
pub(super) fn render_home_material(material: &HomeFrameMaterial) -> Vec<String> {
    let frame = render_home_at(
        material.height,
        material.width,
        &material.projection,
        material.now,
    );
    // The create form renders inline in the `+ new session` sidebar row (see
    // `render_home`), so no overlay composite is needed here.
    if let Some((label, message, confirm)) = &material.interrupted_removal_confirmation {
        let title = Style::new()
            .fg(Color::White)
            .bold()
            .paint("Remove interrupted Agent");
        let heading = Style::new()
            .fg(Color::White)
            .bold()
            .paint(&format!("Remove {label}?"));
        let mut view = ConfirmationView::confirmation(&title, 60, heading, message);
        view.confirm_label = "remove";
        view.cancel_label = "keep";
        view.hints = "Enter: select   y: remove   Esc/n: keep   ←→/Tab: move";
        return super::widgets::modal::render_confirmation_over(
            material.height,
            material.width,
            &frame,
            super::widgets::modal::ConfirmationModal::from_confirm_selected(*confirm),
            view,
        );
    }
    if let Some(choice) = material.quit_confirmation {
        return super::views::quit_modal::render_over(
            material.height,
            material.width,
            &frame,
            choice,
        );
    }
    if let Some(form) = &material.rename_session {
        return super::views::rename_session_modal::render_over(
            material.height,
            material.width,
            &frame,
            form,
        );
    }
    if let Some(message) = &material.create_error {
        return super::views::create_session_error_modal::render_over(
            material.height,
            material.width,
            &frame,
            message,
        );
    }
    if let Some(message) = &material.terminal_launch_error {
        return super::views::create_session_error_modal::render_titled_over(
            material.height,
            material.width,
            &frame,
            "Terminal failed to open",
            message,
        );
    }
    if let Some(message) = &material.agent_launch_error {
        return super::views::create_session_error_modal::render_titled_over(
            material.height,
            material.width,
            &frame,
            "Agent failed to start",
            message,
        );
    }
    if let Some((label, confirm)) = &material.force_remove_confirmation {
        let title = Style::new().fg(Color::White).bold().paint("Force remove");
        let heading = Style::new()
            .fg(Color::White)
            .bold()
            .paint(&format!("Force remove {label}?"));
        return super::widgets::modal::render_confirmation_over(
            material.height,
            material.width,
            &frame,
            super::widgets::modal::ConfirmationModal::from_confirm_selected(*confirm),
            ConfirmationView::confirmation(
                &title,
                56,
                heading,
                "Uncommitted changes and unmerged commits will be lost.",
            ),
        );
    }
    render_home_editors(material, frame)
}

fn render_home_editors(material: &HomeFrameMaterial, frame: Vec<String>) -> Vec<String> {
    if let Some(editor) = &material.note_editor {
        let label = editor
            .target()
            .session_id()
            .map_or("workspace", |id| material.projection.label_for_session(id));
        if material.projection.mode() == crate::usecase::application::controller::HomeMode::Switch
            && editor.section() == crate::usecase::application::controller::NoteSection::Note
        {
            return super::views::workspace::render_memo_editor_over(
                material.height,
                material.width,
                &frame,
                editor,
                label,
            );
        }
        return super::views::scratchpad_modal::render_notes_for_over(
            material.height,
            material.width,
            &frame,
            editor,
            label,
        );
    }
    if let Some(editor) = &material.environment_editor {
        return super::views::scratchpad_modal::render_environment_over(
            material.height,
            material.width,
            &frame,
            editor,
        );
    }
    if let Some(editor) = &material.role_editor {
        let height = material.height;
        let width = material.width;
        return super::views::scratchpad_modal::render_roles_over(height, width, &frame, editor);
    }
    frame
}

#[allow(clippy::too_many_arguments)] // 注入された port をそのまま受け取る composition 境界で、束ねると呼び手が構造体を組むだけになる。
pub(super) fn render_controller_frame(
    height: usize,
    width: usize,
    runtime: &WorkspaceRuntime,
    workspace_name: &str,
    sessions: &[ProjectedSession],
    metrics: Option<usagi_core::infrastructure::ipc::DaemonMetrics>,
    health: crate::usecase::application::daemon_health::DaemonHealthTracker,
    git_diffs: &BTreeMap<SessionId, GitDiff>,
    terminal_view: Option<TerminalViewProjection>,
    create_pending: Option<&str>,
) -> Vec<String> {
    render_home_material(&home_frame_material(
        height,
        width,
        runtime,
        workspace_name,
        sessions,
        metrics,
        health,
        git_diffs,
        terminal_view,
        create_pending,
        Utc::now(),
    ))
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
/// Apply actions already routed by [`DaemonBackend`] to the stateful terminal
/// host. This layer owns no Effect matching and therefore cannot diverge from
/// the backend's route matrix.
pub(super) fn drain_controller_host_actions(
    actions: &Receiver<ControllerHostAction>,
    ui: &mut WorkspaceIoRuntime,
    lane: &mut SessionCommandLane,
    runtime: &mut WorkspaceRuntime,
    pending_targets: &mut std::collections::HashMap<OperationId, Target>,
    session_refresh: &mut dyn SessionRefreshPort,
    pending_session_refresh: &mut Option<Completions>,
) {
    for action in actions.try_iter().take(FRAME_EVENT_BUDGET) {
        match action {
            ControllerHostAction::Create(request, completions) => {
                let name = request.intent.name;
                let base_ref = request.intent.base_ref;
                let role_id = request.intent.role_id;
                let github_source = request.intent.github_source;
                let pending_label =
                    super::session_commands::pending_create_label(&name, github_source.as_ref());
                let before = ui.workspace.session_ids().to_vec();
                if begin_session_command(
                    ui,
                    lane,
                    SessionCommand::Create {
                        name: name.clone(),
                        role_id,
                        base_ref,
                        github_source,
                    },
                    SessionBackendCompletion::Create {
                        token: request.token,
                        name,
                        before,
                        completions,
                    },
                ) {
                    ui.creating_session = Some(PendingCreate {
                        name: pending_label,
                    });
                }
            }
            ControllerHostAction::Refresh(_, completions) => {
                // A refresh is an observation, not a command: it goes to the
                // resident lane instead of spawning a worker with its own
                // daemon connection (#551). Several requests inside one cadence
                // period coalesce onto the snapshot that lane publishes next.
                session_refresh.wake();
                *pending_session_refresh = Some(completions);
            }
            ControllerHostAction::Remove(request, completions) => {
                if let Some(name) = session_name_for(ui, request.session) {
                    let before = ui.workspace.session_ids().to_vec();
                    if begin_session_command(
                        ui,
                        lane,
                        SessionCommand::Remove {
                            name,
                            force: request.force,
                            force_delete_branch: request.force_delete_branch,
                            purge_orphan: request.purge_orphan,
                        },
                        SessionBackendCompletion::Remove {
                            session: request.session,
                            before,
                            completions,
                        },
                    ) {
                        ui.removing_session = Some(request.session);
                    }
                } else {
                    completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                        "selected session is no longer available",
                    ))));
                }
            }
            ControllerHostAction::Rename(request, completions) => {
                begin_session_rename(ui, lane, request, completions);
            }
            ControllerHostAction::Sleep(request, completions) => {
                if let Some(name) = session_name_for(ui, request.session) {
                    let before = ui.workspace.session_ids().to_vec();
                    begin_session_command(
                        ui,
                        lane,
                        SessionCommand::Sleep { name },
                        SessionBackendCompletion::Sleep {
                            before,
                            completions,
                        },
                    );
                } else {
                    completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                        "selected session is no longer available",
                    ))));
                }
            }
            ControllerHostAction::SleepAll(_, completions) => {
                let before = ui.workspace.session_ids().to_vec();
                begin_session_command(
                    ui,
                    lane,
                    SessionCommand::SleepAll,
                    SessionBackendCompletion::SleepAll {
                        before,
                        completions,
                    },
                );
            }
            ControllerHostAction::KeepAlive(request, completions) => {
                if let Some(name) = session_name_for(ui, request.session) {
                    let before = ui.workspace.session_ids().to_vec();
                    begin_session_command(
                        ui,
                        lane,
                        SessionCommand::KeepAlive {
                            name,
                            keep_alive: request.keep_alive,
                        },
                        SessionBackendCompletion::KeepAlive {
                            before,
                            completions,
                        },
                    );
                } else {
                    completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                        "selected session is no longer available",
                    ))));
                }
            }
            ControllerHostAction::Cache(request, completions) => {
                begin_session_command(
                    ui,
                    lane,
                    SessionCommand::Cache {
                        apply: request.apply,
                        status: request.status,
                    },
                    SessionBackendCompletion::Cache { completions },
                );
            }
            ControllerHostAction::LaunchAgent(request) => {
                let target = request
                    .session
                    .map_or(Target::Root(request.workspace), Target::Session);
                pending_targets.insert(request.operation_id, target);

                runtime.on_effect(&Effect::LaunchAgent {
                    workspace: request.workspace,
                    session: request.session,
                    operation_id: request.operation_id,
                    profile: request.profile.clone(),
                    model: request.model.clone(),
                });

                enqueue_pane_launch(
                    ui,
                    PaneLaunch::Agent {
                        operation: request.operation_id,
                        workspace: request.workspace,
                        session: request.session,
                        profile: request.profile,
                        model: request.model,
                        resume: false,
                    },
                );
            }
            ControllerHostAction::ResumeAgent(request) => {
                let target = Target::Session(request.session);
                pending_targets.insert(request.operation_id, target);
                runtime.on_effect(&Effect::LaunchAgent {
                    workspace: request.workspace,
                    session: Some(request.session),
                    operation_id: request.operation_id,
                    profile: None,
                    model: None,
                });
                enqueue_pane_launch(
                    ui,
                    PaneLaunch::Agent {
                        operation: request.operation_id,
                        workspace: request.workspace,
                        session: Some(request.session),
                        profile: None,
                        model: None,
                        resume: true,
                    },
                );
            }
            ControllerHostAction::ReopenAgent(request) => {
                if ui
                    .agent
                    .as_ref()
                    .is_some_and(|agent| request.workspace == agent.workspace)
                {
                    let reopened = ui.mutate_agent_intent(AgentTabIntentMutation::Reopen {
                        continuation: request.continuation,
                    });
                    match reopened {
                        Ok(()) => {
                            ui.request_agent_observation();
                            let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::Notice(
                                Notice::new(
                                    "Agent reopen was saved; waiting for daemon observation",
                                ),
                            )));
                        }
                        Err(error) => surface_agent_tab_intent_error(runtime, error),
                    }
                }
            }
            ControllerHostAction::OpenTerminal(request) => {
                if let Some(agent) = ui.agent.as_ref() {
                    let workspace = agent.workspace;
                    pending_targets.insert(request.operation_id, request.target);
                    runtime.on_effect(&Effect::OpenTerminal {
                        target: request.target,
                        operation_id: request.operation_id,
                        arguments: request.arguments.clone(),
                    });
                    enqueue_pane_launch(
                        ui,
                        PaneLaunch::Terminal {
                            operation: request.operation_id,
                            workspace,
                            session: request.target.session_id(),
                            arguments: request.arguments,
                        },
                    );
                } else {
                    runtime.on_effect(&Effect::OpenTerminal {
                        target: request.target,
                        operation_id: request.operation_id,
                        arguments: request.arguments,
                    });
                    fail_terminal_launch(
                        runtime,
                        request.target,
                        request.operation_id,
                        "terminal launch is unavailable".to_owned(),
                    );
                }
            }
            ControllerHostAction::OpenExternalTerminal(target) => {
                let path = match target {
                    Target::Root(_) => Some(ui.workspace.path().to_path_buf()),
                    Target::Session(session) => ui
                        .workspace
                        .sessions()
                        .iter()
                        .zip(ui.workspace.session_ids())
                        .find(|(_, id)| **id == session)
                        .map(|(record, _)| record.root.clone()),
                };
                match path {
                    Some(path) => {
                        if let Err(error) = ui.external_terminal.open(&path) {
                            let _ = runtime
                                .apply_event(AppEvent::TerminalLaunchFailed(Notice::new(error)));
                        }
                    }
                    None => {
                        let _ = runtime.apply_event(AppEvent::TerminalLaunchFailed(Notice::new(
                            "selected session is no longer available",
                        )));
                    }
                }
            }
            ControllerHostAction::SelectTab(direction) => {
                let Some(active) = runtime.panes().active() else {
                    continue;
                };
                let Some(selection) = runtime.selection_after_select(direction) else {
                    continue;
                };
                if !ui.has_agent_intent_for(active.session_id()) {
                    runtime.on_effect(&Effect::SelectTab { direction });
                    activate_focused_interrupted_tab(ui, runtime, pending_targets);
                    continue;
                }
                let continuation = match &selection {
                    TabSelection::Live(terminal) => ui.agent_continuation_for(terminal),
                    TabSelection::Interrupted(continuation) => Some(*continuation),
                    TabSelection::Pending(_)
                    | TabSelection::Ready(_)
                    | TabSelection::InterruptedTerminal(_) => None,
                };
                match ui.mutate_agent_intent(AgentTabIntentMutation::Select {
                    session_id: active.session_id(),
                    continuation,
                }) {
                    Ok(()) => {
                        runtime.on_effect(&Effect::SelectTab { direction });
                        activate_focused_interrupted_tab(ui, runtime, pending_targets);
                    }
                    Err(error) => surface_agent_tab_intent_error(runtime, error),
                }
            }
        }
    }
}

/// Dispatch the effects a shell-fed event produced, reporting the stop one of
/// them asked for.
///
/// A daemon snapshot is an event like any other: its reduction owns real work.
/// `Sessions` re-aims the resident PR lane at the current session set and
/// continues the cleanup/remove queue behind a completed member; a closed
/// preview cancels its scan. Dropping those effects left the PR lane observing
/// only the sessions that existed when the workspace was opened, so a PR made
/// by a session created afterwards reached no surface until the workspace was
/// reopened.
#[must_use = "a stop asked for by an effect ends the workspace loop"]
pub(super) fn dispatch_reducer_effects(
    backend: &mut DaemonBackend,
    effects: Vec<Effect>,
) -> Option<WorkspaceStep> {
    for effect in effects {
        match backend.dispatch(effect) {
            BackendFlow::Continue => {}
            BackendFlow::Exit => return Some(WorkspaceStep::Quit),
            BackendFlow::Leave => return Some(WorkspaceStep::Back),
        }
    }
    None
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
// 注入された port をそのまま受け取る composition 境界で、束ねると呼び手が構造体を組むだけになる。
#[allow(clippy::too_many_arguments)]
/// Controller-driven real-terminal frame loop (`drain → poll → render → input →
/// dispatch`). Home row state, live-pane availability, and the Home frame come
/// from [`WorkspaceRuntime`]/`render_home`; [`WorkspaceIoRuntime`] holds only
/// daemon transport coordination (session workers, pane launches, terminal
/// streams, metrics) and owns no route or selection state.
#[coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=screen_graph_production_port_harness
pub(super) fn drive_workspace_controller(
    term: &mut dyn Terminal,
    snapshot: WorkspaceSnapshot,
    deck: &mut WorkspaceDeck,
    lane: &mut SessionCommandLane,
    registry: &[Workspace],
    mut loader: Option<&mut dyn WorkspaceLoader>,
    backend_factory: &mut dyn ControllerBackendFactory,
    modal_selection_mode: usagi_core::domain::settings::ModalSelectionMode,
    pr_auto_open: usagi_core::domain::settings::PrAutoOpen,
    entry_policy: WorkspaceEntryPolicy,
    mut workspace_config: Option<WorkspaceConfigContext<'_>>,
) -> io::Result<WorkspaceStep> {
    let mut registry = registry.to_vec();
    let WorkspaceEntryPolicy {
        available_models,
        default_model,
        default_branch,
        icon_mode,
    } = entry_policy;
    deck.set_icon_mode(icon_mode);
    let workspace_id = snapshot.workspace_id;
    let session_ids = snapshot.session_ids.clone();
    let workspace_name = snapshot.workspace.name.clone();
    let root_cwd = snapshot.workspace.path.clone();
    let agent_resumes = snapshot.agent_resumes.clone();
    let session_lifecycles = snapshot.session_lifecycles.clone();
    let session_keep_alives = snapshot.session_keep_alives.clone();
    let session_roles = snapshot.session_roles.clone();
    let root_agent_phase = snapshot.root_agent_phase;
    let configured_agent_models = snapshot.configured_agent_models.clone();
    let garden_reduced_motion = backend_factory.garden_reduced_motion();
    let (host, host_rx) = ControllerHost::channel();
    let composition = backend_factory.create(&snapshot, host);
    let mut unified_port = Some(backend_factory.unified_search(&root_cwd));
    let (unified_sender, unified_completions) =
        mpsc::channel::<super::unified_search::Completion>();
    let mut unified_job: Option<super::unified_search::Job> = None;
    let mut knowledge_port = Some(backend_factory.knowledge_search(&root_cwd));
    let (knowledge_sender, knowledge_completions) =
        mpsc::channel::<super::knowledge_search::Completion>();
    let mut knowledge_job: Option<super::knowledge_search::Job> = None;
    let mut snippets_port = Some(backend_factory.prompt_snippets(&root_cwd));
    let (snippets_sender, snippets_completions) = mpsc::channel::<super::snippets::Completion>();
    let mut snippets_job: Option<super::snippets::Job> = None;
    let session_catalogs = composition.session_catalogs;
    let mut backend = composition.backend;
    let mut browser = composition.browser;
    let mut restore_commands = Some(composition.restore_commands);
    let mut restore_connection = composition.restore_connection;
    // Cross-project Garden observation. Its dedicated port is parked here while
    // no round is in flight, exactly like the restore lane's.
    let mut garden_inventory = Some(composition.garden_inventory);
    // Resident session-inventory lane. The frame loop only wakes and drains it;
    // the observation itself never runs here (#551).
    let mut session_refresh = composition.session_refresh;
    // The `Effect::RefreshSessions` completion parked until the resident lane
    // publishes its next snapshot. Requests inside one cadence period coalesce
    // onto that one snapshot instead of each issuing a request, and every
    // completion sink of a workspace is a clone of the same channel, so keeping
    // the newest is keeping all of them.
    let mut pending_session_refresh: Option<Completions> = None;
    let mut overlay_session_revision = None;
    let (restore_sender, restore_completions) = mpsc::channel();
    let (garden_sender, garden_completions) = mpsc::channel::<GardenObservationCompletion>();
    let mut _garden_job = None;
    let (output_sender, output_completions) = mpsc::channel::<super::output_search::Completion>();
    let mut output_job: Option<super::output_search::Job> = None;
    let mut workspace =
        WorkspaceView::with_runtime_ids(snapshot.workspace, snapshot.state, session_ids.clone());
    workspace.set_session_lifecycles(session_lifecycles);
    workspace.set_session_roles(session_roles);
    workspace.set_root_agent_phase(root_agent_phase);
    workspace.set_session_keep_alives(session_keep_alives);
    let mut ui = WorkspaceIoRuntime::new(workspace, composition.session_commands, lane.sender())
        .with_agent_resumes(agent_resumes)
        .with_agent_context(
            workspace_id,
            session_ids.clone(),
            composition.agent_commands,
        )
        .with_pane_launch_port(composition.pane_launch_commands)
        .with_agent_tab_intent(
            workspace_id,
            session_ids.iter().copied().collect(),
            composition.agent_tab_intents,
        )
        .with_external_terminal(composition.external_terminal);
    let mut runtime =
        WorkspaceRuntime::with_selection_mode(workspace_id, session_ids, modal_selection_mode);
    runtime.set_configured_agent_models(configured_agent_models);
    adopt_session_command_lane(lane, &root_cwd, &mut ui);
    restore_workspace_controller_state(deck, &root_cwd, &mut runtime);
    let mut pending_garden_visit = deck.take_garden_visit(&root_cwd);
    let mut pending_garden_agent = None;
    let mut pending_palette_visit = deck.take_palette_visit(&root_cwd);
    let mut palette_tab_revision = None;
    runtime.set_pr_auto_open(pr_auto_open);
    let role_catalog = session_catalogs.roles(&root_cwd);
    let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::SessionRoleCatalog(
        role_catalog,
    )));
    // Git ref discovery can be slow on large or remote filesystems. Start Home
    // immediately with the daemon's HEAD default, then reflux the catalog from a
    // one-shot worker without ever holding the render thread.
    let (branch_catalog_sender, branch_catalog_receiver) = mpsc::channel();
    let branch_catalog_root = root_cwd.clone();
    let branch_catalog_default = default_branch;
    let branch_catalogs = session_catalogs.branch_worker();
    let _ = std::thread::Builder::new()
        .name("tui-branch-catalog".to_owned())
        .spawn(move || {
            let _ = branch_catalog_sender.send(
                branch_catalogs.branches(&branch_catalog_root, branch_catalog_default.as_deref()),
            );
        });
    runtime.set_agent_models(available_models, default_model);
    runtime.set_client_build(backend_factory.client_build());
    if let Some(error) = ui.take_agent_tab_intent_load_error() {
        surface_agent_tab_intent_error(&mut runtime, error);
    }
    let mut metrics_backend = MetricsBackend::new(composition.metrics);
    let mut metrics_projection = MetricsProjection::default();
    let mut help_context: Option<super::views::key_help::State> = None;
    let mut pending_targets: std::collections::HashMap<OperationId, Target> =
        std::collections::HashMap::new();
    // The reducer hit-tests sidebar clicks and owns stable-identity double-click
    // state. The shell's clock is reduced to a deterministic elapsed timestamp.
    let pointer_clock = std::time::Instant::now();
    // The screen saver's idle deadline rides the same clock: the shell observes
    // user input and monotonic time, the reducer only sees an injected duration.
    let mut idle_watch = IdleWatch::new(pointer_clock.elapsed());
    // A Garden mouse-down owns the complete drag/release gesture even though
    // the down itself closes the overlay. Later gesture phases must not land on
    // the newly revealed terminal or sidebar.
    let mut garden_pointer_gesture = false;
    // Live-terminal scroll offset, drag selection, and copy feedback the reducer
    // does not own (design §4.2).
    let mut controls = LiveTerminalControls::default();
    let mut decision_selection = super::decision_selection::DecisionTextSelection::default();
    // Seed the daemon-authoritative snapshots before the first frame so a
    // pending decision and another client's sessions are visible without
    // requiring a manual key binding. Both are wakes of a resident lane, not
    // synchronous requests: the frame loop issues no daemon RPC of its own
    // (#551).
    let _ = backend.dispatch(Effect::RefreshDecisions {
        workspace: workspace_id,
    });
    let _ = backend.dispatch(Effect::SyncPullRequestTargets {
        sessions: runtime.state().sessions().to_vec(),
    });
    session_refresh.wake();
    // Start restore after the first frame. The controller owns retry admission
    // and a capped backoff across worker jobs; a frame tick never resets it.
    let restore_clock = std::time::Instant::now();
    let mut restore_retry = RestoreRetryState::new();
    let mut registry_refresh_pending = false;
    let mut registry_refresh_due = std::time::Duration::ZERO;
    let mut garden_observation =
        ObservationLane::new(GARDEN_OBSERVATION_INTERVAL, GARDEN_OBSERVATION_BACKOFF);
    let mut garden_observations = 0_u64;

    // Filesystem hint for the inline create form. It is off the frame budget:
    // no scan happens while the form is closed (#554).
    let mut worktree_hint = SessionWorktreeHint::new(composition.session_worktrees);
    // Material of the frame currently on screen. A tick whose material matches
    // it draws nothing: the frame build and the terminal diff are both skipped.
    // Everything else in this loop — drains, admission, input — runs regardless.
    let mut drawn_material: Option<HomeFrameMaterial> = None;
    // Owned daemon row/path material is rebuilt only when its authoritative
    // inputs change. The cache never feeds commands back into the controller.
    let mut session_material_key: Option<SessionMaterialKey> = None;
    let mut sessions: Arc<[ProjectedSession]> = Arc::from([]);
    let mut metrics_sessions = Vec::new();
    let mut terminal_material_key: Option<(Option<TerminalRef>, u64, u64, Geometry)> = None;
    let mut terminal_view: Option<Arc<TerminalViewProjection>> = None;
    let mut terminal_rows_len = 0;
    let mut terminal_scroll = 0;
    let mut terminal_generation = 0_u64;
    let mut background_terminal_material_key = None;
    let mut background_terminal_view: Option<Arc<TerminalViewProjection>> = None;
    let mut background_terminal_generation = 0_u64;
    let mut director_terminal_material_key = None;
    let mut director_terminal_view: Option<Arc<TerminalViewProjection>> = None;
    let mut director_terminal_generation = 0_u64;
    let mut root_terminal_material_key = None;
    let mut root_terminal_view: Option<Arc<TerminalViewProjection>> = None;
    let mut root_terminal_generation = 0_u64;
    let mut director_material_key = None;
    // The source key remembers the raw Garden cadence so a held pose is
    // canonicalized once. The material key stores only the canonical visible
    // tick and therefore names the frame actually sent to the terminal.
    let mut frame_source_key: Option<FrameMaterialKey> = None;
    let mut frame_material_key: Option<FrameMaterialKey> = None;
    let mut allowed_sessions_revision = u64::MAX;
    let mut current_sessions = BTreeSet::new();
    loop {
        let registry_now = restore_clock.elapsed();
        if deck.add_overlay_open()
            && !registry_refresh_pending
            && registry_now >= registry_refresh_due
            && let Some(loader) = loader.as_mut()
        {
            match (**loader).dispatch_registry_refresh() {
                Ok(true) => registry_refresh_pending = true,
                Ok(false) => {
                    registry_refresh_due = registry_now + REGISTRY_REFRESH_INTERVAL;
                }
                Err(error) => {
                    deck.set_notice(error.to_string());
                    registry_refresh_due = registry_now + REGISTRY_REFRESH_INTERVAL;
                    drawn_material = None;
                    frame_source_key = None;
                    frame_material_key = None;
                }
            }
        }
        if let Some(completion) = loader
            .as_mut()
            .and_then(|loader| (**loader).take_registry_refresh())
        {
            registry_refresh_pending = false;
            registry_refresh_due = registry_now + REGISTRY_REFRESH_INTERVAL;
            match completion {
                Ok(latest) => {
                    registry = latest;
                    if deck.add_overlay_open() {
                        deck.refresh_add(&registry);
                        drawn_material = None;
                        frame_source_key = None;
                        frame_material_key = None;
                    }
                }
                Err(error) if deck.add_overlay_open() => {
                    deck.set_notice(error.to_string());
                    drawn_material = None;
                    frame_source_key = None;
                    frame_material_key = None;
                }
                Err(_) => {}
            }
        }
        if let Ok(catalog) = branch_catalog_receiver.try_recv() {
            let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::SessionBranchCatalog(
                catalog,
            )));
        }
        let mut backend_effects = Vec::new();
        for event in backend.drain_events_bounded(FRAME_EVENT_BUDGET) {
            if matches!(
                event,
                AppEvent::Backend(BackendEvent::RestoreItemCompleted { result: Ok(()), .. })
            ) {
                ui.request_agent_inventory_change_observation();
            }
            if let AppEvent::Backend(BackendEvent::RestorePlanLoaded { ref plan, .. }) = event {
                runtime.sync_restore_plan(plan);
            }
            backend_effects.extend(runtime.apply_event(event));
        }
        if let Some(step) = dispatch_reducer_effects(&mut backend, backend_effects) {
            return Ok(step);
        }
        while let Some(epoch) = restore_connection.take_reconnected_epoch() {
            restore_retry.reconnected(epoch, restore_clock.elapsed());
        }
        drain_controller_host_actions(
            &host_rx,
            &mut ui,
            lane,
            &mut runtime,
            &mut pending_targets,
            session_refresh.as_mut(),
            &mut pending_session_refresh,
        );
        if ui.take_agent_observation_request() {
            restore_retry.request_observation(restore_clock.elapsed());
        }
        if ui.take_agent_inventory_change_observation_request() {
            restore_retry.request_changed_observation(restore_clock.elapsed());
        }
        drain_session_completions(&mut ui, lane);
        drain_session_refresh(
            &mut ui,
            session_refresh.as_mut(),
            &mut pending_session_refresh,
        );
        sync_overlay_session_roots(&mut backend, &ui, &mut overlay_session_revision);
        let worktree_names = worktree_hint.names(
            runtime.state().create_session_form().is_some(),
            ui.workspace.path(),
            restore_clock.elapsed(),
        );
        let session_effects = sync_runtime_sessions(&mut runtime, &ui, worktree_names);
        if let Some(step) = dispatch_reducer_effects(&mut backend, session_effects) {
            return Ok(step);
        }
        restore_workspace_closeup(deck, &root_cwd, &mut runtime);
        if let Some(visit) = pending_garden_visit.take() {
            let _ = runtime.apply_event(AppEvent::VisitSession(visit.session));
            pending_garden_agent = visit.agent.map(|agent| (visit.session, agent));
        }
        if let Some((session, destination)) = deck.take_attention_visit(&root_cwd)
            && session.is_none_or(|id| ui.workspace.session_ids().contains(&id))
        {
            use super::workspace_deck::AttentionDestination;
            if let Some(session) = session {
                let _ = runtime.apply_event(AppEvent::VisitSession(session));
            }
            let key = match destination {
                AttentionDestination::ResultPr(identity) => {
                    if runtime.state().active() == session {
                        let effects = vec![
                            crate::usecase::application::controller::Effect::OpenPullRequest {
                                url: identity.as_url().to_owned(),
                            },
                        ];
                        if let Some(step) = dispatch_reducer_effects(&mut backend, effects) {
                            return Ok(step);
                        }
                    }
                    None
                }
                AttentionDestination::Artifact(path) => {
                    if let Some(id) = session.filter(|_| runtime.state().active() == session) {
                        let effects = runtime.apply_event(AppEvent::OpenArtifact {
                            target: crate::usecase::application::controller::Target::Session(id),
                            path: format!("artifacts/{path}"),
                        });
                        if let Some(step) = dispatch_reducer_effects(&mut backend, effects) {
                            return Ok(step);
                        }
                    }
                    None
                }
                AttentionDestination::Decisions => Some(AppKey::OpenDecisions),
                AttentionDestination::Decision(decision_id) => {
                    Some(AppKey::OpenDecision(decision_id))
                }
                AttentionDestination::PullRequests if runtime.state().active() == session => {
                    Some(AppKey::OpenPrs)
                }
                AttentionDestination::PullRequest(identity)
                    if runtime.state().active() == session =>
                {
                    Some(AppKey::OpenPullRequest(identity))
                }
                AttentionDestination::PullRequests
                | AttentionDestination::PullRequest(_)
                | AttentionDestination::Session => None,
            };
            if let Some(key) = key {
                let effects = runtime.apply_event(AppEvent::Key(key));
                if let Some(step) = dispatch_reducer_effects(&mut backend, effects) {
                    return Ok(step);
                }
            }
        }
        // After the one-shot entry restores above: both apply events that close
        // an overlay, so delivering earlier would dismiss the create-failure
        // dialog on the very frame it opened (#768).
        deliver_carried_outcome(lane, &root_cwd, &mut runtime);
        let workspace_material_revision = ui.workspace.material_revision();
        if allowed_sessions_revision != workspace_material_revision {
            current_sessions = ui.workspace.session_ids().iter().copied().collect();
            ui.set_allowed_agent_sessions(current_sessions.iter().copied());
            allowed_sessions_revision = workspace_material_revision;
        }
        for completion in restore_completions.try_iter().take(FRAME_EVENT_BUDGET) {
            let applied = apply_restore_completion(
                completion,
                &mut ui,
                &mut runtime,
                workspace_id,
                &current_sessions,
            );
            let outcome = applied.outcome;
            let show_notice = restore_retry.complete(restore_clock.elapsed(), outcome);
            restore_commands = Some(applied.port);
            if matches!(outcome, RestoreJobOutcome::Applied)
                && !ui
                    .pane_launches
                    .iter()
                    .any(|launch| matches!(launch, PaneLaunch::RestorePlanSync { .. }))
            {
                enqueue_pane_launch(
                    &mut ui,
                    PaneLaunch::RestorePlanSync {
                        workspace: workspace_id,
                    },
                );
            }
            if show_notice {
                let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                    "daemon restore is unavailable after retries; no Agent was started",
                ))));
            }
            if let RestoreJobOutcome::IntentFailed(error) = outcome {
                surface_agent_tab_intent_error(&mut runtime, error);
            }
        }
        if let Some((workspace, action)) = pending_palette_visit.as_ref() {
            let waiting_for_tabs =
                matches!(action, super::workspace_deck::palette::Action::Tab { .. })
                    && !runtime.palette_action_available(*workspace, action)
                    && (restore_retry.in_flight
                        || (restore_commands.is_some() && restore_retry.next_retry_at.is_some()));
            if !waiting_for_tabs {
                match super::terminal_io::visit_palette_target(
                    &mut ui,
                    &mut runtime,
                    *workspace,
                    action,
                ) {
                    Ok(effects) => {
                        if let Some(step) = dispatch_reducer_effects(&mut backend, effects) {
                            return Ok(step);
                        }
                    }
                    Err(message) => {
                        let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::Notice(
                            Notice::new(message),
                        )));
                    }
                }
                pending_palette_visit = None;
            }
        }
        if let Some((session, agent)) = pending_garden_agent {
            let selected = visit_garden_agent(
                &mut ui,
                &mut runtime,
                GardenClick::Visit {
                    workspace: workspace_id,
                    session,
                    agent: Some(agent),
                },
            );
            if selected {
                activate_focused_interrupted_tab(&mut ui, &mut runtime, &mut pending_targets);
            }
            if selected || ui.agent_inventory().is_some() {
                pending_garden_agent = None;
            }
        }
        if let Some(job) = &unified_job {
            job.cancel_unless_current(deck.unified_search_token());
        }
        for completion in unified_completions.try_iter().take(FRAME_EVENT_BUDGET) {
            if deck.apply_unified_response(completion.token, completion.response) {
                garden_observations = garden_observations.wrapping_add(1);
            }
            unified_port = Some(completion.port);
            unified_job = None;
        }
        if let Some(job) = &knowledge_job {
            job.cancel_unless_current(deck.knowledge_search_token());
        }
        for completion in knowledge_completions.try_iter().take(FRAME_EVENT_BUDGET) {
            if deck.apply_knowledge_response(completion.token, completion.response) {
                garden_observations = garden_observations.wrapping_add(1);
            }
            knowledge_port = Some(completion.port);
            knowledge_job = None;
        }
        if let Some(job) = &snippets_job {
            job.cancel_unless_current(deck.snippets_token());
        }
        for completion in snippets_completions.try_iter().take(FRAME_EVENT_BUDGET) {
            if deck.apply_snippets_response(completion.token, completion.response) {
                garden_observations = garden_observations.wrapping_add(1);
            }
            snippets_port = Some(completion.port);
            snippets_job = None;
        }
        for completion in output_completions.try_iter().take(FRAME_EVENT_BUDGET) {
            if deck.apply_output_search(completion.token, completion.responses) {
                garden_observations = garden_observations.wrapping_add(1);
            }
            garden_inventory = Some(completion.port);
            output_job = None;
        }
        if let Some(job) = &output_job {
            job.cancel_unless_current(deck.output_search_token());
        }
        if deck.expire_attention(std::time::Instant::now()) {
            garden_observations = garden_observations.wrapping_add(1);
        }
        for completion in garden_completions.try_iter().take(FRAME_EVENT_BUDGET) {
            let observed = completion
                .attention
                .iter()
                .any(|(_, result)| result.is_ok());
            let mut changed = false;
            for (workspace, result) in completion.attention {
                changed |= deck.apply_attention(workspace, result);
            }
            for inventory in &completion.inventories {
                changed |= deck.apply_garden_inventory(inventory);
            }
            if changed {
                garden_observations = garden_observations.wrapping_add(1);
            }
            garden_inventory = Some(completion.port);
            garden_observation.complete(restore_clock.elapsed(), observed);
        }

        let (terminal_height, width) = term.size()?;
        let height = terminal_height.saturating_sub(PROJECT_BAR_ROWS);
        ui.set_terminal_size(height, width);
        let _ = runtime.apply_event(AppEvent::Resize {
            width: u16::try_from(width).unwrap_or(u16::MAX),
            height: u16::try_from(height).unwrap_or(u16::MAX),
        });
        let garden_available = garden_fits(height, width);
        if runtime.state().overlay() == Some(Overlay::Garden) && !garden_available {
            let _ = runtime.apply_event(AppEvent::GardenUnavailable);
        }
        let _ = runtime.apply_event(AppEvent::GardenAvailability(garden_available));
        let geometry = foreground_terminal_geometry(
            height,
            width,
            runtime.state().director_drawer_open(),
            runtime.state().root_terminal_drawer_open(),
            runtime.state().root_terminal_full_height(),
            runtime.state().workspace_drawer_focus(),
        );
        drain_pane_completions_into_runtime(&mut ui, &mut runtime, &mut pending_targets, geometry);
        // Keep every terminal in the Home composition attached. Concurrent
        // Director and root-terminal drawers add two root surfaces above the
        // managed-session Agent instead of replacing, resizing, or detaching it.
        let director_terminal = runtime.director_terminal();
        let root_terminal = runtime.root_terminal();
        let terminal_attachments = workspace_terminal_attachments(&runtime, height, width);
        ui.sync_visible_terminals(&terminal_attachments);
        // Polling still runs every tick so output/admission progresses, but row
        // String creation and URL scanning run only behind the projection key.
        close_exited_panes(&mut ui, &mut runtime);
        sync_terminal_selection_motions(&mut ui, &mut controls);
        let focused_terminal = runtime.preview_terminal();
        let mut live_terminals = runtime.background_terminals();
        if let Some(terminal) = &focused_terminal {
            live_terminals.push(terminal.clone());
        }
        controls.retain_terminals(&live_terminals);
        controls.sync_focus(focused_terminal.as_ref());
        if pending_palette_visit.is_none()
            && let Some(message) = super::output_search::focus_match(
                deck,
                &ui,
                &mut controls,
                focused_terminal.as_ref(),
                usize::from(geometry.rows),
            )
        {
            let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                message,
            ))));
        }
        let screen_revision = focused_terminal
            .as_ref()
            .and_then(|terminal| ui.terminal_projection_key(terminal))
            .unwrap_or(0);
        let next_terminal_key = (
            focused_terminal.clone(),
            screen_revision,
            controls.revision(),
            geometry,
        );
        if terminal_material_key.as_ref() != Some(&next_terminal_key) {
            terminal_view =
                controller_terminal_view(&ui, &runtime, &mut controls, usize::from(geometry.rows))
                    .map(Arc::new);
            (terminal_rows_len, terminal_scroll) = match &terminal_view {
                Some(view) => (view.total_rows, controls.scroll()),
                None => (0, 0),
            };
            terminal_material_key = Some(next_terminal_key);
            terminal_generation = terminal_generation.saturating_add(1);
        }
        let background_terminal = managed_background_terminal(&runtime);
        let background_revision = background_terminal
            .as_ref()
            .and_then(|terminal| ui.terminal_projection_key(terminal))
            .unwrap_or(0);
        let background_rows = usize::from(managed_background_terminal_geometry(height, width).rows);
        let next_background_key = (
            background_terminal.clone(),
            background_revision,
            background_rows,
        );
        if background_terminal_material_key.as_ref() != Some(&next_background_key) {
            background_terminal_view = background_terminal
                .as_ref()
                .and_then(|terminal| ui.retained_terminal_view(terminal, background_rows))
                .map(Arc::new);
            background_terminal_material_key = Some(next_background_key);
            background_terminal_generation = background_terminal_generation.saturating_add(1);
        }
        let director_rows = super::director_drawer::terminal_viewport(height, width).rows;
        let director_revision = director_terminal
            .as_ref()
            .and_then(|terminal| ui.terminal_projection_key(terminal))
            .unwrap_or(0);
        let director_focused = director_terminal.as_ref().is_some_and(|director| {
            focused_terminal
                .as_ref()
                .is_some_and(|focused| focused.fences(director))
        });
        let next_director_terminal_key = (
            director_terminal.clone(),
            director_revision,
            director_rows,
            director_focused,
            terminal_generation,
        );
        if director_terminal_material_key.as_ref() != Some(&next_director_terminal_key) {
            director_terminal_view = if director_focused {
                terminal_view.as_ref().map(Arc::clone)
            } else {
                director_terminal
                    .as_ref()
                    .and_then(|terminal| ui.retained_terminal_view(terminal, director_rows))
                    .map(Arc::new)
            };
            director_terminal_material_key = Some(next_director_terminal_key);
            director_terminal_generation = director_terminal_generation.saturating_add(1);
        }
        let root_rows = super::views::root_terminal_drawer::terminal_viewport_for_mode(
            height,
            width,
            super::views::workspace::root_terminal_available_width(
                height,
                width,
                runtime.state().director_drawer_open(),
            ),
            runtime.state().root_terminal_full_height(),
        )
        .rows;
        let root_revision = root_terminal
            .as_ref()
            .and_then(|terminal| ui.terminal_projection_key(terminal))
            .unwrap_or(0);
        let root_focused = root_terminal.as_ref().is_some_and(|root| {
            focused_terminal
                .as_ref()
                .is_some_and(|focused| focused.fences(root))
        });
        let next_root_terminal_key = (
            root_terminal.clone(),
            root_revision,
            root_rows,
            root_focused,
            terminal_generation,
        );
        if root_terminal_material_key.as_ref() != Some(&next_root_terminal_key) {
            root_terminal_view = if root_focused {
                terminal_view.as_ref().map(Arc::clone)
            } else {
                root_terminal
                    .as_ref()
                    .and_then(|terminal| ui.retained_terminal_view(terminal, root_rows))
                    .map(Arc::new)
            };
            root_terminal_material_key = Some(next_root_terminal_key);
            root_terminal_generation = root_terminal_generation.saturating_add(1);
        }
        let next_director_key = (
            runtime.material_key(),
            ui.material_revision,
            ui.workspace.material_revision(),
            director_terminal_generation,
        );
        if director_material_key != Some(next_director_key) {
            let drawer_projection =
                director_drawer_projection(&ui, &runtime, director_terminal_view.as_deref());
            runtime.set_director_projection(drawer_projection);
            runtime.set_director_header_status(director_header_status(&ui, runtime.state()));
            director_material_key = Some(next_director_key);
        }
        if ui.take_terminal_reconnected() {
            // Reconnecting re-aims the observation lanes: what happened while
            // the stream was down is only knowable from a fresh snapshot.
            let reconnect_effects = runtime.apply_event(AppEvent::Backend(BackendEvent::Feedback(
                Feedback::Reconnected,
            )));
            if let Some(step) = dispatch_reducer_effects(&mut backend, reconnect_effects) {
                return Ok(step);
            }
        }
        let next_session_key = (
            ui.workspace.material_revision(),
            ui.removing_session,
            runtime.state().session_pr_revision(),
            runtime.state().session_order_revision(),
            runtime.state().note_revision(),
            runtime.state().session_favorites_revision(),
            runtime.state().session_keep_alives_revision(),
        );
        let sessions_changed = session_material_key != Some(next_session_key);
        if sessions_changed {
            sessions = Arc::from(project_controller_sessions(&ui, runtime.state()));
            deck.update_active_sessions(&sessions);
            metrics_sessions = sessions
                .iter()
                .map(|session| (session.id, session.cwd.clone()))
                .collect();
            session_material_key = Some(next_session_key);
        }
        // Retain only tab metadata for inactive projects; output stays with the
        // resident runtime. Refresh membership before painting or accepting input.
        let tab_revision = runtime.panes().revision();
        let unified_changed = if sessions_changed || palette_tab_revision != Some(tab_revision) {
            deck.update_palette_tabs(&runtime);
            palette_tab_revision = Some(tab_revision);
            deck.refresh_unified_navigation()
        } else {
            false
        };
        if unified_changed || deck.refresh_command_palette_selection() {
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
        }
        // Reflux daemon metrics / git diffs through the backend drain instead of
        // polling the port inline: the shell folds the updates into its own
        // projection cache, so the material does not ride on the IO runtime.
        metrics_backend.poll(sessions_changed.then_some(metrics_sessions.as_slice()));
        for update in metrics_backend.drain_events() {
            metrics_projection.apply(update);
        }
        let now = relative_time_clock(Utc::now());
        let garden_open = runtime.state().overlay() == Some(Overlay::Garden);
        let drives_tick_animation = ui.creating_session.is_some()
            || sessions.iter().any(|session| session.removing)
            || runtime
                .preview_pane()
                .tabs()
                .iter()
                .any(|tab| matches!(tab, PaneTab::Pending(_)));
        let animation = if garden_reduced_motion {
            0
        } else if garden_open {
            super::widgets::garden::runtime_tick(runtime.state().mascot_tick())
        } else if drives_tick_animation {
            runtime.state().mascot_tick()
        } else {
            super::widgets::mascot::canonical_tick(runtime.state().mascot_tick())
        };
        let leader_pending = term.leader_pending();
        let next_source_key = FrameMaterialKey {
            height,
            width,
            controller: runtime.material_key(),
            sessions: next_session_key,
            shell: ui.material_revision,
            metrics: metrics_projection.generation(),
            terminal: (
                terminal_generation,
                background_terminal_generation,
                director_terminal_generation,
                root_terminal_generation,
            ),
            animation,
            create_pending: ui
                .creating_session
                .as_ref()
                .map(|create| create.name.clone()),
            garden_observations,
            leader_pending,
            now,
        };
        if frame_source_key.as_ref() != Some(&next_source_key) {
            let material = home_frame_material_shared(
                height,
                width,
                &runtime,
                &workspace_name,
                Arc::clone(&sessions),
                metrics_projection.metrics(),
                metrics_projection.health(),
                metrics_projection.shared_git_diffs(),
                metrics_projection.shared_artifact_counts(),
                if runtime.state().workspace_drawer_open() {
                    background_terminal_view.as_ref().map(Arc::clone)
                } else {
                    terminal_view.as_ref().map(Arc::clone)
                },
                root_terminal_view.as_deref(),
                ui.creating_session
                    .as_ref()
                    .map(|create| create.name.as_str()),
                now,
                icon_mode,
            )
            .with_agent_inventory(ui.agent_inventory(), runtime.panes())
            .with_workspace_deck(deck)
            .with_garden_animation(animation, garden_reduced_motion)
            .with_leader_pending(leader_pending);
            let mut next_frame_key = next_source_key.clone();
            if garden_open {
                next_frame_key.animation = material
                    .projection
                    .garden_animation_tick()
                    .unwrap_or(animation);
            }
            let frame_changed = frame_material_key.as_ref() != Some(&next_frame_key);
            let controller_may_be_noop = frame_material_key
                .as_ref()
                .is_some_and(|previous| previous.differs_only_by_controller(&next_frame_key));
            // Skip only the drawing. A skipped tick has already run every drain
            // above and still runs restore admission, pane launches, and input
            // below, so nothing that makes progress depends on the redraw.
            if frame_changed
                && (!controller_may_be_noop || drawn_material.as_ref() != Some(&material))
            {
                let mut home = render_home_material(&material);
                decision_selection.sync(
                    &home,
                    height,
                    width,
                    runtime.state().decision_overlay().filter(|_| {
                        runtime.state().overlay() == Some(Overlay::Decisions)
                            && help_context.is_none()
                            && !deck.overlay_open()
                    }),
                );
                decision_selection.paint(&mut home, width);
                let frame = compose_workspace_shell_frame(deck, height, width, &home);
                let frame = match help_context {
                    Some(help) => {
                        super::views::key_help::render_over(terminal_height, width, &frame, help)
                    }
                    None => frame,
                };
                term.draw(&frame)?;
                drawn_material = Some(material);
            }
            frame_source_key = Some(next_source_key);
            frame_material_key = Some(next_frame_key);
        }
        if unified_job.is_none()
            && unified_port.is_some()
            && let Some((token, request)) = deck.take_unified_request()
        {
            unified_job = Some(super::unified_search::spawn(
                unified_port
                    .take()
                    .expect("search admission checked the port"),
                token,
                request,
                unified_sender.clone(),
            ));
        }
        if knowledge_job.is_none()
            && knowledge_port.is_some()
            && let Some((token, request)) =
                deck.take_knowledge_request_due(std::time::Instant::now())
        {
            knowledge_job = Some(super::knowledge_search::spawn(
                knowledge_port
                    .take()
                    .expect("search admission checked the port"),
                token,
                request,
                knowledge_sender.clone(),
            ));
        }
        if snippets_job.is_none()
            && snippets_port.is_some()
            && let Some((token, request)) = deck.take_snippets_request()
        {
            snippets_job = Some(super::snippets::spawn(
                snippets_port
                    .take()
                    .expect("snippet admission checked the port"),
                token,
                request,
                snippets_sender.clone(),
            ));
        }
        // Attention is always observed; detailed Agent inventory is only read
        // while Garden is visible. Both use the same bounded background lane.
        if garden_inventory.is_some()
            && let Some((token, query, workspaces)) = deck.take_output_search()
        {
            let port = garden_inventory
                .take()
                .expect("search admission checked the port");
            output_job = Some(super::output_search::spawn(
                port,
                token,
                query,
                workspaces,
                output_sender.clone(),
            ));
        }
        if garden_inventory.is_some()
            && garden_observation.begin_if_due(true, restore_clock.elapsed())
        {
            let targets = deck.attention_workspaces();
            if targets.is_empty() {
                // The only open project is the one this loop already draws.
                garden_observation.complete(restore_clock.elapsed(), true);
            } else {
                let port = garden_inventory
                    .take()
                    .expect("the Garden observation port was checked above");
                _garden_job = Some(spawn_garden_observation_job(
                    port,
                    targets,
                    garden_open,
                    garden_sender.clone(),
                ));
            }
        }

        if restore_commands.is_some() && restore_retry.begin_if_due(restore_clock.elapsed()) {
            let port = restore_commands
                .take()
                .expect("restore admission checked the dedicated port");
            let (interaction, registry_revision) = runtime.restore_fence();
            spawn_restore_job(
                port,
                workspace_id,
                current_sessions.clone(),
                interaction,
                registry_revision,
                restore_sender.clone(),
            );
        }
        if let Some((terminal, checkpoint)) = runtime.take_pending_history_snapshot() {
            enqueue_pane_launch(
                &mut ui,
                PaneLaunch::HistorySnapshot {
                    terminal,
                    checkpoint,
                },
            );
        }
        drain_pane_launches(&mut ui, geometry);
        // Contextual New is retargeted once here so PTY forwarding, pane
        // controls, and the reducer all see one normalized key.
        let raw_key = retarget_drawer_chords(&runtime, term.read_key()?);
        // A delayed restore must not steal focus after the user starts another action.
        if !matches!(raw_key, Key::Other) && pending_palette_visit.take().is_some() {
            deck.pending_output_hit = None;
        }
        if handle_interrupted_removal_confirmation(&raw_key, &mut ui, &mut runtime) {
            // This prompt is the exclusive frontmost owner. In particular,
            // Ctrl-D and pane-close chords never reach a live tab behind it.
            continue;
        }
        if let Some(help) = help_context.as_mut() {
            if closes_workspace_help(&raw_key, help.context()) {
                help_context = None;
                drawn_material = None;
                frame_source_key = None;
                frame_material_key = None;
            } else if scroll_key_help(help, &raw_key, terminal_height) {
                drawn_material = None;
                frame_source_key = None;
                frame_material_key = None;
            }
            // Help is the exclusive frontmost input owner. Background drains
            // keep running on the next loop, but no command reaches the surface
            // being described.
            continue;
        }
        if opens_workspace_help(&raw_key, deck, &runtime) {
            help_context = Some(super::views::key_help::State::new(workspace_help_context(
                deck, &runtime,
            )));
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if deck.overlay_mutation_in_flight() {
            continue;
        }
        if dismiss_pr_modal_on_project_bar_click(&mut runtime, &raw_key) {
            continue;
        }
        let bar_click = matches!(raw_key, Key::Click { row: 0, .. });
        let bar_target = match &raw_key {
            Key::Click { column, row: 0 } => project_bar(deck, width)
                .target_at(usize::from(*column))
                .cloned(),
            _ => None,
        };
        let key = adjust_project_bar_pointer(raw_key);
        // Process shortcuts and the remaining project-bar clicks win over the
        // unobscured workspace surface, including a focused live PTY. Foreground
        // overlays/drawers retain ownership through the target resolver below.
        // Plain arrows are deliberately local to unobscured Switch mode.
        let workspace_navigation_target = workspace_navigation_target(deck, runtime.state(), &key);
        let direct_target = match (&key, &bar_target) {
            (Key::Live(LiveTerminalAction::ActivateWorkspace(number)), _) => deck
                .path_at(usize::from(number.saturating_sub(1)))
                .map(Path::to_path_buf),
            (_, Some(ProjectBarTarget::Workspace(path))) => Some(path.clone()),
            _ => workspace_navigation_target,
        };
        let opens_add = matches!(key, Key::Live(LiveTerminalAction::OpenWorkspace))
            || matches!(bar_target, Some(ProjectBarTarget::Add));
        let opens_other_overlay = opens_add
            || matches!(
                key,
                Key::Live(
                    LiveTerminalAction::OpenAttention
                        | LiveTerminalAction::OpenUnifiedSearch
                        | LiveTerminalAction::OpenOutputSearch
                        | LiveTerminalAction::OpenCommandPalette
                        | LiveTerminalAction::OpenWorkspaceSwitcher
                )
            )
            || (matches!(key, Key::Live(LiveTerminalAction::OpenKnowledgeSearch))
                && deck.knowledge_search_token().is_none())
            || (matches!(key, Key::Live(LiveTerminalAction::OpenSnippets))
                && deck.snippets_token().is_none())
            || matches!(bar_target, Some(ProjectBarTarget::Attention));
        if opens_other_overlay && deck.has_unsaved_overlay_draft() {
            deck.set_notice("Save or cancel the current draft before switching.");
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if opens_add {
            deck.open_add(&registry);
            registry_refresh_due = std::time::Duration::ZERO;
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if matches!(key, Key::Live(LiveTerminalAction::OpenAttention))
            || matches!(bar_target, Some(ProjectBarTarget::Attention))
        {
            deck.open_attention();
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if matches!(key, Key::Live(LiveTerminalAction::OpenUnifiedSearch)) {
            deck.open_unified_search(
                runtime
                    .state()
                    .file_preview_target()
                    .and_then(Target::session_id),
            );
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if matches!(key, Key::Live(LiveTerminalAction::OpenKnowledgeSearch)) {
            deck.open_knowledge_search();
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if matches!(key, Key::Live(LiveTerminalAction::OpenSnippets)) {
            deck.open_snippets();
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if matches!(key, Key::Live(LiveTerminalAction::OpenOutputSearch)) {
            deck.open_output_search();
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if matches!(key, Key::Live(LiveTerminalAction::OpenCommandPalette)) {
            deck.open_command_palette();
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if matches!(key, Key::Live(LiveTerminalAction::OpenWorkspaceSwitcher)) {
            deck.open_switcher();
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if bar_click && direct_target.is_none() {
            continue;
        }
        if let Some(path) = direct_target {
            if path == deck.active_path() {
                continue;
            }
            if deck.has_unsaved_overlay_draft() {
                deck.set_notice("Save or cancel the current draft before switching.");
                drawn_material = None;
                frame_source_key = None;
                frame_material_key = None;
                continue;
            }
            if workspace_has_unsaved_surface(&runtime) {
                deck.open_switcher();
                deck.set_notice("Save or cancel the current draft before switching.");
                drawn_material = None;
                frame_source_key = None;
                frame_material_key = None;
                continue;
            }
            let preserve_closeup = matches!(
                key,
                Key::Live(
                    LiveTerminalAction::PreviousWorkspace | LiveTerminalAction::NextWorkspace
                )
            ) && runtime.state().route() == Route::Home(HomeMode::Closeup);
            if let Some(prepared) =
                prepare_deck_workspace(term, &mut loader, deck, &path, "Opening workspace…")
                && prepare_activation_settings(
                    &mut workspace_config,
                    &mut loader,
                    deck,
                    &root_cwd,
                    &prepared.workspace.path,
                )
            {
                remember_workspace_controller_state(deck, runtime.state());
                if preserve_closeup {
                    deck.schedule_closeup(prepared.workspace.path.clone());
                }
                return Ok(WorkspaceStep::Activate(Box::new(prepared)));
            }
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if deck.overlay_open() {
            let intent = deck.handle_overlay_key_at(&key, height, width);
            let intent = if let OverlayIntent::OutputVisit(hit) = intent {
                let action = hit.action();
                let path = hit.path.clone();
                let workspace = hit.source.terminal.workspace_id;
                deck.pending_output_hit = Some(*hit);
                OverlayIntent::PaletteVisit {
                    path,
                    workspace,
                    action,
                }
            } else {
                intent
            };
            match intent {
                OverlayIntent::OutputVisit(_) => unreachable!("search visits are normalized above"),
                OverlayIntent::PaletteVisit {
                    path,
                    workspace,
                    action,
                } => {
                    if runtime.palette_navigation_blocked()
                        || workspace_has_unsaved_surface(&runtime)
                    {
                        deck.pending_output_hit = None;
                        deck.set_notice(
                            "Close the palette and finish the current dialog or draft first.",
                        );
                    } else if path == deck.active_path() {
                        match super::terminal_io::visit_palette_target(
                            &mut ui,
                            &mut runtime,
                            workspace,
                            &action,
                        ) {
                            Ok(effects) => {
                                deck.close_overlay();
                                if let Some(step) = dispatch_reducer_effects(&mut backend, effects)
                                {
                                    return Ok(step);
                                }
                            }
                            Err(message) => {
                                deck.pending_output_hit = None;
                                deck.set_notice(message);
                            }
                        }
                    } else if let Some(prepared) =
                        prepare_deck_workspace(term, &mut loader, deck, &path, "Opening workspace…")
                        && prepared.workspace_id == workspace
                        && action
                            .session()
                            .is_none_or(|session| prepared.session_ids.contains(&session))
                        && prepare_activation_settings(
                            &mut workspace_config,
                            &mut loader,
                            deck,
                            &root_cwd,
                            &prepared.workspace.path,
                        )
                    {
                        deck.schedule_palette_visit(path, workspace, action);
                        remember_workspace_controller_state(deck, runtime.state());
                        return Ok(WorkspaceStep::Activate(Box::new(prepared)));
                    } else {
                        super::restore_prepared_workspace(&mut loader, &root_cwd);
                        deck.pending_output_hit = None;
                        deck.set_notice("Target is unavailable; refresh and select again.");
                    }
                }
                OverlayIntent::AttentionVisit {
                    path,
                    workspace,
                    session,
                    destination,
                } => {
                    if workspace_has_unsaved_surface(&runtime) {
                        deck.set_notice("Save or cancel the current draft before switching.");
                    } else if path == deck.active_path() {
                        if workspace == runtime.state().workspace() {
                            deck.close_overlay();
                            deck.schedule_attention_visit(path, session, destination);
                        }
                    } else if let Some(prepared) =
                        prepare_deck_workspace(term, &mut loader, deck, &path, "Opening workspace…")
                        && prepared.workspace_id == workspace
                        && session.is_none_or(|id| prepared.session_ids.contains(&id))
                        && prepare_activation_settings(
                            &mut workspace_config,
                            &mut loader,
                            deck,
                            &root_cwd,
                            &prepared.workspace.path,
                        )
                    {
                        deck.schedule_attention_visit(path, session, destination);
                        remember_workspace_controller_state(deck, runtime.state());
                        return Ok(WorkspaceStep::Activate(Box::new(prepared)));
                    } else {
                        super::restore_prepared_workspace(&mut loader, &root_cwd);
                        deck.pending_output_hit = None;
                        deck.set_notice("Target is unavailable; refresh and select again.");
                    }
                }
                OverlayIntent::Stay => {}
                OverlayIntent::Cancel => deck.close_overlay(),
                OverlayIntent::InsertSnippet(body) => {
                    match super::insert_snippet_into_live_terminal(
                        &mut ui,
                        &runtime,
                        &mut controls,
                        term,
                        body,
                    ) {
                        super::SnippetInsertOutcome::Sent => deck.close_overlay(),
                        super::SnippetInsertOutcome::NoFocusedTerminal => {
                            deck.set_notice(
                                "Focus a live Agent or terminal pane to insert a snippet.",
                            );
                        }
                        super::SnippetInsertOutcome::MultiLineRequiresBracketedPaste => {
                            deck.set_notice(
                                "Multi-line snippets require a terminal with bracketed paste enabled.",
                            );
                        }
                    }
                }
                OverlayIntent::Activate(path) => {
                    if path == deck.active_path() {
                        deck.close_overlay();
                    } else if workspace_has_unsaved_surface(&runtime) {
                        deck.set_notice("Save or cancel the current draft before switching.");
                    } else if let Some(prepared) =
                        prepare_deck_workspace(term, &mut loader, deck, &path, "Opening workspace…")
                        && prepare_activation_settings(
                            &mut workspace_config,
                            &mut loader,
                            deck,
                            &root_cwd,
                            &prepared.workspace.path,
                        )
                    {
                        remember_workspace_controller_state(deck, runtime.state());
                        return Ok(WorkspaceStep::Activate(Box::new(prepared)));
                    }
                }
                OverlayIntent::Visit {
                    path,
                    workspace,
                    session,
                } => {
                    if workspace_has_unsaved_surface(&runtime) {
                        deck.set_notice("Save or cancel the current draft before switching.");
                    } else if path == deck.active_path() {
                        deck.close_overlay();
                        if workspace == runtime.state().workspace() {
                            let _ = runtime.apply_event(AppEvent::VisitSession(session));
                        }
                    } else if let Some(prepared) =
                        prepare_deck_workspace(term, &mut loader, deck, &path, "Opening workspace…")
                        && prepare_activation_settings(
                            &mut workspace_config,
                            &mut loader,
                            deck,
                            &root_cwd,
                            &prepared.workspace.path,
                        )
                    {
                        deck.schedule_garden_visit(prepared.workspace.path.clone(), session, None);
                        remember_workspace_controller_state(deck, runtime.state());
                        return Ok(WorkspaceStep::Activate(Box::new(prepared)));
                    }
                }
                OverlayIntent::Add(paths) => {
                    if !paths.is_empty() {
                        if workspace_has_unsaved_surface(&runtime) {
                            deck.set_notice("Save or cancel the current draft before switching.");
                        } else {
                            let current = deck.active_path().to_path_buf();
                            let mut prepared = Vec::with_capacity(paths.len());
                            let mut failed = false;
                            for (index, path) in paths.iter().enumerate() {
                                let label = super::deck_opening_label(index + 1, paths.len());
                                let Some(snapshot) =
                                    prepare_deck_workspace(term, &mut loader, deck, path, &label)
                                else {
                                    failed = true;
                                    break;
                                };
                                prepared.push(snapshot);
                            }
                            if failed {
                                if let Some(loader) = loader.as_mut() {
                                    let _ = activate_workspace_responsive(
                                        term,
                                        &mut **loader,
                                        &current,
                                        "Restoring current workspace…",
                                    );
                                }
                                prepared.clear();
                            }
                            if let Some(first) = prepared.first().cloned() {
                                if let Some(loader) = loader.as_mut()
                                    && let Err(error) = activate_workspace_responsive(
                                        term,
                                        &mut **loader,
                                        &first.workspace.path,
                                        "Activating workspace…",
                                    )
                                {
                                    deck.set_notice(error.to_string());
                                    drawn_material = None;
                                    frame_source_key = None;
                                    frame_material_key = None;
                                    continue;
                                }
                                if !prepare_batch_settings(
                                    &mut workspace_config,
                                    &mut loader,
                                    deck,
                                    &root_cwd,
                                    &prepared,
                                ) {
                                    drawn_material = None;
                                    frame_source_key = None;
                                    frame_material_key = None;
                                    continue;
                                }
                                // Batch validation leaves the last member selected;
                                // the composition created after this return belongs
                                // to the first newly added tab.
                                if !prepare_activation_settings(
                                    &mut workspace_config,
                                    &mut loader,
                                    deck,
                                    &root_cwd,
                                    &first.workspace.path,
                                ) {
                                    drawn_material = None;
                                    frame_source_key = None;
                                    frame_material_key = None;
                                    continue;
                                }
                                deck.append_snapshots(&prepared);
                                if let Some(loader) = loader.as_mut() {
                                    let _ = (**loader).record_unite(&deck.paths());
                                }
                                remember_workspace_controller_state(deck, runtime.state());
                                return Ok(WorkspaceStep::Activate(Box::new(first)));
                            }
                        }
                    }
                }
                OverlayIntent::Close(path) => {
                    if path == deck.active_path() {
                        if workspace_has_unsaved_surface(&runtime) {
                            deck.set_notice("Save or cancel the current draft before closing.");
                        } else if let Some(replacement) = deck
                            .replacement_path_after_close(&path)
                            .map(Path::to_path_buf)
                        {
                            if let Some(prepared) = prepare_deck_workspace(
                                term,
                                &mut loader,
                                deck,
                                &replacement,
                                "Opening replacement workspace…",
                            ) && prepare_activation_settings(
                                &mut workspace_config,
                                &mut loader,
                                deck,
                                &root_cwd,
                                &prepared.workspace.path,
                            ) {
                                deck.close_path(&path);
                                remember_workspace_controller_state(deck, runtime.state());
                                return Ok(WorkspaceStep::Activate(Box::new(prepared)));
                            }
                        } else {
                            deck.close_path(&path);
                            return Ok(WorkspaceStep::Back);
                        }
                    } else {
                        deck.close_path(&path);
                        if let Some(loader) = loader.as_mut() {
                            super::remember_project_deck(*loader, deck);
                        }
                        if let Some(loader) = loader.as_mut()
                            && let Err(error) = (**loader).record_unite(&deck.paths())
                        {
                            deck.set_notice(error.to_string());
                        }
                    }
                }
            }
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        if garden_pointer_gesture {
            match key {
                Key::Pointer(PointerEvent {
                    kind: PointerKind::Up,
                    ..
                }) => {
                    garden_pointer_gesture = false;
                    continue;
                }
                Key::Pointer(_) => continue,
                _ => garden_pointer_gesture = false,
            }
        }
        // Screen saver admission, before the key is routed anywhere: a wake-up
        // key resets the deadline first, so the frame that wakes the user can
        // never re-open the garden it just closed. A terminal too small to draw
        // a garden emits no idle event at all, leaving its usable Home alone.
        let idle = idle_watch.observe(&key, pointer_clock.elapsed());
        if garden_fits(height, width) {
            let _ = runtime.apply_event(AppEvent::IdleElapsed(idle));
        }
        // Project-bar actions own their row first. Selection/copy is still
        // user activity and must reset the idle deadline before consuming input.
        let selection_revision = decision_selection.revision();
        if decision_selection.handle_input(&key, term) {
            if decision_selection.revision() != selection_revision {
                frame_source_key = None;
                frame_material_key = None;
            }
            continue;
        }
        // The Garden consumes input before the covered pane. List scrolling
        // and clicks need the drawn viewport below; other shell-owned input
        // wakes Home here without reaching its terminal or form.
        if runtime.state().overlay() == Some(Overlay::Garden) {
            if matches!(key, Key::Click { .. }) {
                garden_pointer_gesture = true;
            } else if garden_shell_owned_wake(&key) {
                garden_pointer_gesture = matches!(
                    key,
                    Key::Pointer(PointerEvent {
                        kind: PointerKind::Drag,
                        ..
                    })
                );
                let _ = runtime.apply_event(AppEvent::GardenClick(GardenClick::Dismiss));
                continue;
            }
        }
        // Neither a tick nor a resize refreshes an inventory here any more. Both
        // used to dispatch `RefreshDecisions` + `RefreshSessions`, which ran the
        // daemon round trip on this thread at the 16ms frame cadence; the
        // decision and session lanes are now resident background workers with
        // their own bounded cadence, drained at the head of this loop (#551).
        // A tick and a resize therefore cost exactly one redraw each, and the
        // only wake left is the explicit one a lifecycle action asks for through
        // `ControllerHostAction`.
        let garden_route = route_garden_input(
            &mut ui,
            &mut runtime,
            drawn_material.as_ref(),
            &key,
            &mut garden_pointer_gesture,
        );
        if let Some(GardenInputRoute::Project(visit)) = garden_route {
            let Some(path) = deck
                .path_for_workspace(visit.workspace)
                .map(Path::to_path_buf)
            else {
                deck.open_switcher();
                deck.set_notice("That project is no longer open.");
                garden_pointer_gesture = false;
                drawn_material = None;
                frame_source_key = None;
                frame_material_key = None;
                continue;
            };
            if let Some(prepared) =
                prepare_deck_workspace(term, &mut loader, deck, &path, "Opening workspace…")
                && prepare_activation_settings(
                    &mut workspace_config,
                    &mut loader,
                    deck,
                    &root_cwd,
                    &prepared.workspace.path,
                )
            {
                deck.schedule_garden_visit(
                    prepared.workspace.path.clone(),
                    visit.session,
                    visit.agent,
                );
                remember_workspace_controller_state(deck, runtime.state());
                return Ok(WorkspaceStep::Activate(Box::new(prepared)));
            }
            let notice = deck.notice().map(str::to_owned);
            deck.open_switcher();
            if let Some(notice) = notice {
                deck.set_notice(notice);
            }
            garden_pointer_gesture = false;
            drawn_material = None;
            frame_source_key = None;
            frame_material_key = None;
            continue;
        }
        // The Home header stays above the overlaid Director drawer. Resolve its
        // persistent drawer buttons before the picker gets a chance to consume
        // the click, otherwise an open picker makes the visible buttons inert.
        let pointer_drawer_focus =
            focus_workspace_drawer_from_pointer(&mut runtime, &key, height, width);
        if pointer_drawer_focus.is_some() {
            let focused = runtime.focused_terminal();
            controls.sync_focus(focused.as_ref());
            terminal_rows_len = focused
                .as_ref()
                .and_then(|terminal| ui.terminal_row_extent(terminal, None))
                .map_or(0, |(_, _, total_rows)| total_rows);
            terminal_scroll = controls.scroll();
        }
        let drawer_header_effects = drawn_material.as_ref().and_then(|material| {
            apply_drawer_header_while_director_open(
                &mut runtime,
                &key,
                material.height,
                material.width,
                &material.projection,
            )
        });
        let director_new_effects = drawer_header_effects
            .is_none()
            .then(|| open_director_from_new_button(&mut runtime, &key, height, width))
            .flatten();
        let mut director_org_visit_effects = None;
        if drawer_header_effects.is_none()
            && director_new_effects.is_none()
            && let Some(material) = drawn_material.as_ref()
            && let Some(projection) = material.projection.director_drawer()
        {
            director_org_visit_effects = open_director_organization_session(
                &mut runtime,
                &key,
                material.height,
                material.width,
                projection,
            );
        }
        let input_route = match garden_route {
            Some(GardenInputRoute::Local(effects)) => WorkspaceInputRoute::Garden(effects),
            Some(GardenInputRoute::Agent(effects)) => {
                activate_focused_interrupted_tab(&mut ui, &mut runtime, &mut pending_targets);
                WorkspaceInputRoute::Garden(effects)
            }
            Some(GardenInputRoute::Project(_)) => unreachable!("project visit returned above"),
            None if drawer_header_effects.is_some() => {
                WorkspaceInputRoute::Drawer(drawer_header_effects.expect("matched above"))
            }
            None if director_new_effects.is_some() => WorkspaceInputRoute::Drawer(
                director_new_effects.expect("matched Director New button"),
            ),
            None if director_org_visit_effects.is_some() => WorkspaceInputRoute::Drawer(
                director_org_visit_effects.expect("matched Director Organization session"),
            ),
            None => route_workspace_input_before_reducer(
                &mut ui,
                &mut runtime,
                &mut controls,
                term,
                &key,
            ),
        };
        if input_route == WorkspaceInputRoute::Forwarded {
            continue;
        }
        // Live-terminal view controls the reducer does not own (scroll, tab close,
        // pointer drag / copy — design §4.2) are handled before the key reaches
        // the Home reducer.
        if input_route == WorkspaceInputRoute::Unhandled
            && intercept_live_terminal_control(
                &key,
                &mut ui,
                &mut runtime,
                &mut controls,
                term,
                browser.as_mut(),
                &mut pending_targets,
                height,
                width,
                terminal_rows_len,
                terminal_scroll,
            )
        {
            continue;
        }
        if pointer_drawer_focus.is_some()
            && matches!(key, Key::Click { .. })
            && !matches!(input_route, WorkspaceInputRoute::Drawer(_))
        {
            // Drawer chrome owns its whole rectangle. A click outside the PTY
            // viewport must not activate the Home sidebar hidden underneath.
            continue;
        }
        let daemon_overlay_was_open = runtime.state().overlay() == Some(Overlay::Daemon);
        let effects = if let WorkspaceInputRoute::Drawer(effects)
        | WorkspaceInputRoute::Garden(effects) = input_route
        {
            effects
        } else if let Key::Click { column, row } = key {
            if let Some(route) =
                route_pr_modal_click(runtime.state().overlay(), height, width, column, row)
            {
                if route == PrModalClickRoute::Inside {
                    // The modal owns its whole box; a click there must not
                    // activate a header, pane tab, or sidebar row behind it.
                    Vec::new()
                } else {
                    runtime.apply_event(AppEvent::Key(AppKey::Escape))
                }
            } else {
                // Header rendering and hit-testing share one layout projection, so
                // Notice presence and narrow clipping cannot move an action away
                // from its clickable cells.
                let header_action = drawn_material.as_ref().and_then(|material| {
                    home_header_action_at(width, &material.projection, column, row)
                });
                let pane_tab = runtime
                    .wants_right_pane_tab_click()
                    .then(|| {
                        drawn_material.as_ref().and_then(|material| {
                            right_pane_tab_at(
                                material.height,
                                material.width,
                                &material.projection,
                                column,
                                row,
                            )
                        })
                    })
                    .flatten();
                match (header_action, pane_tab) {
                    (Some(HomeHeaderAction::Director), _) => {
                        runtime.apply_event(AppEvent::Key(AppKey::ToggleDirectorDrawer))
                    }
                    (Some(HomeHeaderAction::RootTerminal), _) => {
                        runtime.apply_event(AppEvent::Key(AppKey::ToggleRootTerminalDrawer))
                    }
                    (Some(HomeHeaderAction::Decisions), _) => {
                        runtime.apply_event(AppEvent::Key(AppKey::OpenDecisions))
                    }
                    (None, Some(index)) => {
                        if select_right_pane_tab(&mut ui, &mut runtime, index) {
                            activate_focused_interrupted_tab(
                                &mut ui,
                                &mut runtime,
                                &mut pending_targets,
                            );
                        }
                        Vec::new()
                    }
                    (None, None) => runtime.apply_event(sidebar_pointer_event(
                        drawn_material.as_ref(),
                        column,
                        row,
                        pointer_clock.elapsed(),
                    )),
                }
            }
        } else {
            runtime.handle_key(key)
        };
        if !daemon_overlay_was_open && runtime.state().overlay() == Some(Overlay::Daemon) {
            ui.refresh_agent_inventory();
        }
        for effect in effects {
            let opens_workspace_config = matches!(
                &effect,
                Effect::WorkspaceCommand {
                    workspace,
                    command: crate::usecase::overview::Command::Config { arguments },
                } if *workspace == workspace_id && arguments.trim().is_empty()
            );
            if opens_workspace_config && let Some(context) = workspace_config.as_mut() {
                // Rebuild after the reducer closed the Overview overlay. The
                // terminal projection is cloned only on this rare Config path;
                // the ordinary frame moved it into `HomeFrameMaterial`.
                let terminal_view = drawn_material
                    .as_ref()
                    .and_then(|material| material.projection.terminal_view().cloned());
                let home = render_controller_frame(
                    height,
                    width,
                    &runtime,
                    &workspace_name,
                    &sessions,
                    metrics_projection.metrics(),
                    metrics_projection.health(),
                    metrics_projection.git_diffs(),
                    terminal_view,
                    ui.creating_session
                        .as_ref()
                        .map(|create| create.name.as_str()),
                );
                // Workspace frames reserve row zero for the project bar. Keep
                // that exact composition behind Config; otherwise the Home
                // projection is drawn one row too high while the modal is open.
                let base = compose_workspace_shell_frame(deck, height, width, &home);
                let branch_catalog = session_catalogs.branches(
                    &root_cwd,
                    usagi_core::usecase::settings::read_for_workspace_entry(context.settings)
                        .default_branch
                        .as_deref(),
                );
                run_workspace_config(
                    term,
                    context.settings,
                    context.available_models,
                    &branch_catalog.branches,
                    &base,
                )?;
                // The modal drew over the frame the gate remembers, so the next
                // tick must redraw even if no material changed underneath it.
                drawn_material = None;
                frame_source_key = None;
                frame_material_key = None;
                let effective =
                    usagi_core::usecase::settings::read_for_workspace_entry(context.settings);
                runtime.set_modal_selection_mode(effective.modal_selection_mode);
                runtime.set_pr_auto_open(effective.pr_auto_open);
                // A newly saved Agent default applies to the next `agent`
                // command without reopening the workspace.
                runtime.set_agent_models(context.available_models, effective.default_model);
                let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::SessionBranchCatalog(
                    session_catalogs.branches(&root_cwd, effective.default_branch.as_deref()),
                )));
                // Team selection changes the effective role catalog immediately
                // for the next session creation or Agent launch.
                let role_catalog = session_catalogs.roles(&root_cwd);
                let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::SessionRoleCatalog(
                    role_catalog,
                )));
                continue;
            }
            // Both stops return from here, which is what performs the teardown:
            // every port, pump, worker, and live-terminal subscription this
            // workspace established is owned by this frame, so returning drops
            // them before the caller can open another workspace (#556).
            match backend.dispatch(effect) {
                BackendFlow::Continue => {}
                BackendFlow::Exit => return Ok(WorkspaceStep::Quit),
                BackendFlow::Leave => return Ok(WorkspaceStep::Back),
            }
        }
    }
}

/// Everything an entry screen's frame is a function of.
///
/// The entry screens have no clock and no background lane: each `render_*` is
/// pure in the terminal size and the form on screen, so comparing this value
/// against the last drawn one is an exact redraw test (#554). The `now` the
/// renderers receive is fixed for the whole run and therefore not material.
///
/// Holding the form by value means cloning it once per tick. That is a handful
/// of short strings and paths, kept deliberately in exchange for the full
/// screen build, ANSI parse and cell diff it lets an idle tick skip.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct EntryFrameMaterial {
    pub(super) height: usize,
    pub(super) width: usize,
    pub(super) form: EntryForm,
    pub(super) missing_workspace: Option<MissingWorkspacePrompt>,
}

impl EntryFrameMaterial {
    fn new(
        height: usize,
        width: usize,
        screen: Screen,
        welcome: &Welcome,
        open: &Open,
        new_form: &New,
        config_form: &Config,
    ) -> Self {
        let form = match screen {
            Screen::Welcome => EntryForm::Welcome(welcome.clone()),
            Screen::Open => EntryForm::Open(open.clone()),
            Screen::New => EntryForm::New(new_form.clone()),
            Screen::Config => EntryForm::Config(Box::new(config_form.clone())),
        };
        Self {
            height,
            width,
            form,
            missing_workspace: None,
        }
    }

    fn with_missing_workspace(mut self, prompt: Option<&MissingWorkspacePrompt>) -> Self {
        self.missing_workspace = prompt.cloned();
        self
    }

    fn render(&self, now: DateTime<Utc>) -> Vec<String> {
        let base = match &self.form {
            EntryForm::Welcome(welcome) => {
                super::views::welcome::render(self.height, self.width, welcome, now)
            }
            EntryForm::Open(open) => render_open(self.height, self.width, open, now),
            EntryForm::New(form) => super::views::new::render(self.height, self.width, form),
            EntryForm::Config(form) => super::views::config::render(self.height, self.width, form),
        };
        match self.missing_workspace.as_ref() {
            Some(prompt) => render_missing_workspace_prompt(self.height, self.width, &base, prompt),
            None => base,
        }
    }
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
// 注入された port をそのまま受け取る composition 境界で、束ねると呼び手が構造体を組むだけになる。
#[allow(clippy::too_many_arguments)]
/// [`run_screen_graph_with_backend`] that opens with `notice` already on the
/// Welcome screen.
///
/// This is what makes an entry that could not open its workspace land *inside*
/// the TUI rather than back at the shell: the composition root turns the failure
/// into the same notice the Recent list would have shown
/// ([`open_failure_notice`]), and the switcher comes up with it. The first frame
/// therefore explains why the requested workspace is not on screen, and the user
/// can pick another one or retry the same one.
///
/// # Errors
///
/// Returns workspace loading, settings, or terminal IO failures.
pub(crate) fn run_screen_graph_with_backend_and_notice(
    term: &mut dyn Terminal,
    projects: super::EntryProjects,
    now: DateTime<Utc>,
    start: Start,
    loader: &mut dyn WorkspaceLoader,
    settings: &mut dyn SettingsPort,
    backend_factory: &mut dyn ControllerBackendFactory,
    available_models: AvailableAgentModels,
    notice: Option<String>,
) -> io::Result<Exit> {
    let mut registry = projects.available;
    let mut welcome = Welcome::new(projects.recent);
    welcome.set_notice(notice);
    match loader.last_projects() {
        Ok(Some(last)) => welcome.set_last_projects(Some(last)),
        Ok(None) => {}
        Err(error) => {
            welcome.set_last_projects(None);
            welcome.set_notice(Some(format!("Could not read last projects: {error}")));
        }
    }
    let mut open = open_from_registry(registry.clone(), welcome.all_recent(), projects.missing);
    let mut new_form = New::default();
    let mut config_form = Config::load_with_available_models(settings, available_models);
    let _theme_guard =
        super::theme::push_appearance(super::theme::resolve_from_env(config_form.settings().theme));
    let mut screen = match start {
        Start::Welcome => Screen::Welcome,
        Start::Config => Screen::Config,
    };
    // Material of the frame currently on screen. Every entry screen renders a
    // pure function of its size and its form — there is no clock and no
    // background lane here — so a tick that leaves both unchanged draws
    // nothing (#554).
    let mut drawn_material: Option<EntryFrameMaterial> = None;
    let mut help_context: Option<super::views::key_help::State> = None;
    let mut next_create_token = 1_u64;
    let mut pending_create: Option<PendingWorkspaceCreate> = None;
    let mut missing_workspace_prompt: Option<MissingWorkspacePrompt> = None;
    loop {
        let mut created_snapshot = None;
        while let Some(completion) = loader.take_create_completion() {
            let Some(pending) = pending_create.take_if(|pending| {
                pending.token == completion.token && pending.request == completion.request
            }) else {
                continue;
            };
            new_form.finish_create();
            if pending.cancelled {
                let notice = match completion.result {
                    Ok(_) => "creation finished after leaving; workspace was not opened".to_owned(),
                    Err(error) => new_project_notice(&error),
                };
                new_form.set_notice(Some(notice));
                continue;
            }
            match completion.result {
                Ok(snapshot) => {
                    new_form.set_notice(None);
                    created_snapshot = Some(snapshot);
                }
                Err(error) => new_form.set_notice(Some(new_project_notice(&error))),
            }
        }
        if let Some(snapshot) = created_snapshot {
            remember_registry_workspace(&mut registry, &snapshot.workspace);
            welcome.record_opened(&snapshot.workspace);
            open.record_opened(&snapshot.workspace);
            if let Some(exit) = enter_workspace(
                term,
                snapshot,
                &registry,
                loader,
                settings,
                backend_factory,
                available_models,
            )? {
                return Ok(exit);
            }
            super::refresh_entry_projects(loader, &mut welcome, &mut open, &mut registry);
            screen = Screen::Welcome;
            drawn_material = None;
            continue;
        }
        let (height, width) = term.size()?;
        let material = EntryFrameMaterial::new(
            height,
            width,
            screen,
            &welcome,
            &open,
            &new_form,
            &config_form,
        )
        .with_missing_workspace(missing_workspace_prompt.as_ref());
        if drawn_material.as_ref() != Some(&material) {
            let frame = material.render(now);
            let frame = match help_context {
                Some(help) => super::views::key_help::render_over(height, width, &frame, help),
                None => frame,
            };
            term.draw(&frame)?;
            drawn_material = Some(material);
        }
        let key = term.read_key()?;
        if let Some(help) = help_context.as_mut() {
            if matches!(key, Key::Help | Key::Escape) {
                help_context = None;
                drawn_material = None;
            } else if scroll_key_help(help, &key, height) {
                drawn_material = None;
            }
            continue;
        }
        if key == Key::Help {
            help_context = Some(super::views::key_help::State::new(entry_help_context(
                screen,
                &open,
                &config_form,
                missing_workspace_prompt.is_some(),
            )));
            drawn_material = None;
            continue;
        }
        let explicit_remove = matches!(&key, Key::Char('y' | 'Y'));
        if let Some(prompt) = missing_workspace_prompt.as_mut() {
            match key {
                Key::Left | Key::Right | Key::Tab | Key::BackTab => {
                    prompt.confirmation.toggle();
                }
                Key::Char('y' | 'Y') | Key::Enter
                    if explicit_remove || prompt.confirmation.is_confirm_selected() =>
                {
                    let paths = prompt.paths.clone();
                    missing_workspace_prompt = None;
                    let notice = match loader.cleanup_missing(Some(&paths)) {
                        Ok(removed) => {
                            open.remove_paths(&removed);
                            welcome.remove_paths(&removed);
                            remove_registry_paths(&mut registry, &removed);
                            match removed.len() {
                                0 => "Workspace changed while confirming; nothing was removed. Try again.".to_owned(),
                                1 => "Workspace registration removed.".to_owned(),
                                count => format!("{count} workspace registrations removed."),
                            }
                        }
                        Err(error) => format!("Could not remove project: {error}"),
                    };
                    if screen == Screen::Welcome {
                        welcome.set_notice(Some(notice));
                    } else {
                        // Missing-workspace prompts are only created by Welcome
                        // and Open actions, so every non-Welcome prompt belongs
                        // to the Open screen.
                        open.set_notice(Some(notice));
                    }
                }
                Key::Char('n' | 'N') | Key::Escape | Key::Enter => {
                    missing_workspace_prompt = None;
                }
                Key::Quit | Key::CtrlQ => return Ok(Exit::Quit),
                _ => {}
            }
            drawn_material = None;
            continue;
        }
        match screen {
            Screen::Welcome => match step_welcome(&mut welcome, key) {
                WelcomeStep::Stay => {}
                WelcomeStep::Quit => return Ok(Exit::Quit),
                WelcomeStep::OpenList => screen = Screen::Open,
                WelcomeStep::NewForm => {
                    if pending_create
                        .as_ref()
                        .is_some_and(|pending| pending.cancelled)
                    {
                        new_form
                            .set_notice(Some("previous creation is still finishing".to_owned()));
                    }
                    screen = Screen::New;
                }
                WelcomeStep::ConfigScreen => {
                    config_form = Config::load_with_available_models(settings, available_models);
                    screen = Screen::Config;
                }
                WelcomeStep::Resume => {
                    // Resume is offered only for a validated, nonempty saved set.
                    let last = welcome
                        .last_projects()
                        .expect("Resume has a saved set")
                        .clone();
                    let paths = last.paths;
                    match loader.missing_paths(&paths) {
                        Ok(missing) if !missing.is_empty() => {
                            missing_workspace_prompt = Some(MissingWorkspacePrompt::new(missing));
                            continue;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            welcome.set_notice(Some(error.to_string()));
                            continue;
                        }
                    }
                    // A workspace this daemon does not serve keeps the switcher on
                    // screen with the reason, so another Recent entry can be tried.
                    let (snapshots, mut snapshot, mut deck) =
                        match prepare_workspace_deck(term, loader, &paths) {
                            Ok(prepared) => prepared,
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                welcome.set_notice(Some(
                                    "Workspace opening was cancelled.".to_owned(),
                                ));
                                continue;
                            }
                            Err(error) => match open_failure_notice(&error) {
                                Some(notice) => {
                                    welcome.set_notice(Some(notice));
                                    continue;
                                }
                                None => return Err(error),
                            },
                        };
                    if let Some(active) = snapshots
                        .iter()
                        .find(|snapshot| snapshot.workspace.path == last.active)
                    {
                        if let Err(error) = activate_workspace_responsive(
                            term,
                            loader,
                            &active.workspace.path,
                            "Activating last project…",
                        ) {
                            welcome.set_notice(Some(error.to_string()));
                            continue;
                        }
                        snapshot = active.clone();
                        deck.activate_snapshot(active);
                    }
                    welcome.set_notice(None);
                    for snapshot in &snapshots {
                        remember_registry_workspace(&mut registry, &snapshot.workspace);
                        welcome.record_opened(&snapshot.workspace);
                        open.record_opened(&snapshot.workspace);
                    }
                    if let Some(exit) = enter_workspace_deck(
                        term,
                        snapshot,
                        deck,
                        &registry,
                        loader,
                        settings,
                        backend_factory,
                        available_models,
                    )? {
                        return Ok(exit);
                    }
                    super::refresh_entry_projects(loader, &mut welcome, &mut open, &mut registry);
                    screen = Screen::Welcome;
                }
            },
            Screen::Open => match step_open(&mut open, key) {
                OpenStep::Stay => {}
                OpenStep::Quit => return Ok(Exit::Quit),
                OpenStep::Back => screen = Screen::Welcome,
                OpenStep::Choose(paths) => {
                    let missing = if open.view() == super::views::open::OpenView::Directory {
                        Ok(Vec::new())
                    } else {
                        loader.missing_paths(&paths)
                    };
                    match missing {
                        Ok(missing) if !missing.is_empty() => {
                            missing_workspace_prompt = Some(MissingWorkspacePrompt::new(missing));
                            continue;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            open.set_notice(Some(error.to_string()));
                            continue;
                        }
                    }
                    // Same contract as Recent: the list stays up with the reason so
                    // the workspace this daemon does serve can be chosen instead.
                    let (snapshots, snapshot, deck) =
                        match prepare_workspace_deck(term, loader, &paths) {
                            Ok(prepared) => prepared,
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                open.set_notice(Some(
                                    "Workspace opening was cancelled.".to_owned(),
                                ));
                                continue;
                            }
                            Err(error) => match open_failure_notice(&error) {
                                Some(notice) => {
                                    open.set_notice(Some(notice));
                                    continue;
                                }
                                None if open.view() == super::views::open::OpenView::Directory => {
                                    open.set_notice(Some(error.to_string()));
                                    continue;
                                }
                                None => return Err(error),
                            },
                        };
                    open.set_notice(None);
                    for snapshot in &snapshots {
                        remember_registry_workspace(&mut registry, &snapshot.workspace);
                        welcome.record_opened(&snapshot.workspace);
                        open.record_opened(&snapshot.workspace);
                    }
                    // Leaving returns to Welcome, not to the list that was used
                    // to get here: all three entries share one way back so the
                    // switcher is always reachable from a workspace.
                    if let Some(exit) = enter_workspace_deck(
                        term,
                        snapshot,
                        deck,
                        &registry,
                        loader,
                        settings,
                        backend_factory,
                        available_models,
                    )? {
                        return Ok(exit);
                    }
                    super::refresh_entry_projects(loader, &mut welcome, &mut open, &mut registry);
                    screen = Screen::Welcome;
                }
                OpenStep::RemoveMissing(path) => {
                    match loader.cleanup_missing(Some(std::slice::from_ref(&path))) {
                        Ok(removed) if removed.is_empty() => {
                            super::refresh_entry_projects(
                                loader,
                                &mut welcome,
                                &mut open,
                                &mut registry,
                            );
                            open.set_notice(Some("Project changed. Nothing was removed.".into()));
                        }
                        Ok(removed) => {
                            open.remove_paths(&removed);
                            welcome.remove_paths(&removed);
                            remove_registry_paths(&mut registry, &removed);
                        }
                        Err(error) => {
                            open.set_notice(Some(format!("Could not remove project: {error}")));
                        }
                    }
                }
                OpenStep::ConfirmCleanup => {
                    open.cancel_cleanup();
                    match loader.cleanup_missing(None) {
                        Ok(removed) => {
                            open.remove_paths(&removed);
                            welcome.remove_paths(&removed);
                            remove_registry_paths(&mut registry, &removed);
                        }
                        Err(error) => {
                            open.set_notice(Some(format!(
                                "Could not clean missing projects: {error}"
                            )));
                        }
                    }
                }
                OpenStep::ConfirmUnregister(path) => {
                    let removed = loader.unregister(&[path])?;
                    open.remove_paths(&removed);
                    welcome.remove_paths(&removed);
                    remove_registry_paths(&mut registry, &removed);
                }
            },
            Screen::New => match step_new(&mut new_form, key) {
                NewStep::Stay => {}
                NewStep::Quit => return Ok(Exit::Quit),
                NewStep::Back => {
                    if let Some(pending) = pending_create.as_mut() {
                        pending.cancelled = true;
                        new_form.finish_create();
                    }
                    if let Ok(Some(last)) = loader.last_projects() {
                        welcome.set_last_projects(Some(last));
                    }
                    screen = Screen::Welcome;
                }
                NewStep::CompleteDirectory(completion) => {
                    let entries = loader
                        .directory_names(completion.parent())
                        .unwrap_or_default();
                    new_form.finish_directory_completion(&completion, entries);
                }
                NewStep::Create(request) => {
                    if pending_create.is_some() {
                        new_form
                            .set_notice(Some("previous creation is still finishing".to_owned()));
                        continue;
                    }
                    let token = WorkspaceCreateToken::new(next_create_token);
                    next_create_token = next_create_token.wrapping_add(1);
                    let effect = WorkspaceCreateEffect {
                        token,
                        request: request.clone(),
                    };
                    match loader.dispatch_create(effect) {
                        Ok(()) => {
                            pending_create = Some(PendingWorkspaceCreate {
                                token,
                                request,
                                cancelled: false,
                            });
                            new_form.begin_create();
                        }
                        Err(error) => {
                            new_form.set_notice(Some(new_project_notice(&error)));
                        }
                    }
                }
            },
            Screen::Config => {
                config_form.set_viewport_width(width);
                match step_config(&mut config_form, key, settings) {
                    ConfigStep::Stay => {}
                    ConfigStep::Quit => return Ok(Exit::Quit),
                    ConfigStep::Back => screen = Screen::Welcome,
                    ConfigStep::Save => {
                        // The save wave and its `done` hold draw straight to the
                        // terminal, so whatever the gate remembers is no longer on
                        // screen and the next tick must redraw unconditionally.
                        drawn_material = None;
                        if save_config_responsive(term, &mut config_form, settings, None)? {
                            let _ = super::theme::set_appearance(super::theme::resolve_from_env(
                                config_form.settings().theme,
                            ));
                            // Hold the `done` confirmation briefly, then return home
                            // with no key press. A failed write skips this and leaves
                            // Config on screen with the error for retry.
                            let (height, width) = term.size()?;
                            term.draw(&super::views::config::render(height, width, &config_form))?;
                            term.wait(super::views::config::DONE_DISPLAY)?;
                            config_form.reset_save();
                            screen = Screen::Welcome;
                        }
                    }
                    ConfigStep::SaveSource => {
                        drawn_material = None;
                        let _ = save_config_source_responsive(term, &mut config_form, settings);
                    }
                }
            }
        }
    }
}
