//! Production executor for the Home controller's [`Effect`] stream.
//!
//! [`DaemonBackend`] is the single place where a reducer-issued [`Effect`] is
//! run against the daemon-owned ports.  It keeps the controller pure: the
//! reducer only *describes* work as an [`Effect`], this executor *performs* it
//! through injected ports, and every asynchronous completion returns to the
//! reducer as an [`AppEvent`].  That closes the one-way loop
//! `effect -> execute -> event -> update()` and removes the legacy habit of
//! mutating view state directly from a command handler.
//!
//! Only the port traits and the routing live here.  The real IO — a daemon IPC
//! client, Agent and terminal launch ports, and the notes/environment store —
//! is supplied by the composition
//! root (`src/runtime/tui.rs`) as concrete port implementations.  Those
//! implementations are the only place a worker thread or a socket is created,
//! so the executor itself stays fully testable with in-memory fakes and no
//! `#[coverage(off)]`.

use std::sync::mpsc::{self, Receiver, Sender};

use usagi_core::domain::agent::AgentProfileId;
use usagi_core::domain::id::{
    AgentContinuationRef, OperationId, RequestId, SessionId, UserDecisionId, WorkspaceId,
};
use usagi_core::domain::note::Scratchpad;
use usagi_core::domain::user_decision::UserDecisionAnswer;
use usagi_core::usecase::env::EnvScope;

use super::controller::{
    AppEvent, ArtifactAction, BackendEvent, DaemonAction, Effect, EnvironmentEntry, PendingToken,
    PreviewFileFilter, RoleEditorScope, SessionCreateIntent, TabDirection, Target,
};
use crate::usecase::overview;

/// Sink a port uses to return an asynchronous completion to the reducer.
///
/// A synchronous fake calls [`emit`](Self::emit) inline, so a unit test drains
/// the event immediately after dispatch.  A real port moves this into its
/// worker thread and emits when the daemon replies; a dropped receiver (the TUI
/// exited) makes the send a harmless no-op.  A fresh sink is handed to each
/// dispatch, so the type is deliberately move-only.
pub struct Completions(Sender<AppEvent>);

impl Completions {
    /// Create a completion sink and its non-blocking receiver. Composition
    /// adapters normally receive a sink from [`DaemonBackend`]; host-level tests
    /// use this constructor to exercise asynchronous completion forwarding.
    #[must_use]
    pub fn channel() -> (Self, Receiver<AppEvent>) {
        let (sender, receiver) = mpsc::channel();
        (Self(sender), receiver)
    }

    /// Return one completion to the reducer.  Delivery order is preserved by the
    /// underlying channel; a closed receiver is ignored.
    pub fn emit(&self, event: AppEvent) {
        let _ = self.0.send(event);
    }
}

/// A validated session-create request derived from [`Effect::CreateSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSessionRequest {
    /// Workspace the session belongs to.
    pub workspace: WorkspaceId,
    /// TUI-local token the reducer matches against the completion.
    pub token: PendingToken,
    /// Durable operation identity that survives acceptance and replay.
    pub operation_id: OperationId,
    /// The product-neutral create parameters.
    pub intent: SessionCreateIntent,
}

/// A session-remove request derived from [`Effect::RemoveSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveSessionRequest {
    /// Workspace the session belongs to.
    pub workspace: WorkspaceId,
    /// Stable identity of the session to remove.
    pub session: SessionId,
    /// Whether the daemon should force removal of a busy session.
    pub force: bool,
    /// Whether a confirmed recovery may discard the session's unmerged branch.
    pub force_delete_branch: bool,
    /// Whether a diagnosed integrity orphan may be discarded.
    pub purge_orphan: bool,
}

/// Display metadata mutation for an exact session incarnation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameSessionRequest {
    pub session: SessionId,
    pub request_id: RequestId,
    pub name: String,
}

/// A non-destructive Agent sleep request for one retained session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SleepSessionRequest {
    pub workspace: WorkspaceId,
    pub session: SessionId,
}

/// A per-session keep-alive toggle request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepAliveSessionRequest {
    pub workspace: WorkspaceId,
    pub session: SessionId,
    pub keep_alive: bool,
}

/// A workspace session-cache dry-run, apply, or status request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCacheRequest {
    pub workspace: WorkspaceId,
    pub apply: bool,
    pub status: bool,
}

/// An Agent-launch request derived from [`Effect::LaunchAgent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchAgentRequest {
    /// Workspace the scope belongs to.
    pub workspace: WorkspaceId,
    /// Stable identity of the session that hosts the Agent pane; absent for a
    /// workspace-root Agent.
    pub session: Option<SessionId>,
    /// Durable operation identity for the launch.
    pub operation_id: OperationId,
    /// Optional Agent profile; `None` uses the daemon default.
    pub profile: Option<AgentProfileId>,
    /// Optional workspace-configured provider model; `None` uses the CLI default.
    pub model: Option<usagi_core::domain::agent::ModelSelector>,
}

/// Explicit provider-native resume request derived from
/// [`Effect::ResumeAgent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeAgentRequest {
    pub workspace: WorkspaceId,
    pub session: SessionId,
    pub operation_id: OperationId,
}

/// Local dismissal-clear request derived from [`Effect::ReopenAgent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReopenAgentRequest {
    pub workspace: WorkspaceId,
    pub continuation: AgentContinuationRef,
}

/// A generic-terminal request derived from [`Effect::OpenTerminal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTerminalRequest {
    /// The stable target whose scope the daemon resolves.
    pub target: Target,
    /// Durable operation identity that makes a repeated delivery harmless.
    pub operation_id: OperationId,
    /// Normalized terminal UX mode: `open` or `new`.
    pub arguments: String,
}

/// Session lifecycle mutations and snapshot refresh.
///
/// Every method runs asynchronously and returns its result through
/// [`Completions`]: a create as [`AppEvent::OperationResult`], a refresh/remove
/// as [`super::controller::BackendEvent::Sessions`].  The reducer stays the
/// authority on how a completion updates the sidebar and pending band.
pub trait SessionLifecyclePort {
    /// Save display metadata asynchronously without changing lifecycle identity.
    fn rename(&mut self, request: RenameSessionRequest, completions: Completions) {
        completions.emit(AppEvent::Backend(
            super::controller::BackendEvent::SessionRenamed {
                session: request.session,
                request_id: request.request_id,
                result: Err("Session rename is unavailable.".to_owned()),
            },
        ));
    }
    /// Create a session and report the completion for its token.
    fn create(&mut self, request: CreateSessionRequest, completions: Completions);
    /// Request a fresh session snapshot for the workspace.
    fn refresh(&mut self, workspace: WorkspaceId, completions: Completions);
    /// Remove a session and report the resulting snapshot.
    fn remove(&mut self, request: RemoveSessionRequest, completions: Completions);
    /// Sleep resumable idle Agents and keep the session/worktree intact.
    fn sleep(&mut self, _request: SleepSessionRequest, _completions: Completions) {}
    /// Sleep resumable idle Agents across all non-keep-alive available sessions.
    fn sleep_all(&mut self, _workspace: WorkspaceId, _completions: Completions) {}
    /// Pin or unpin a session against automatic idle sleep / terminal close.
    fn set_keep_alive(&mut self, _request: KeepAliveSessionRequest, _completions: Completions) {}
    /// Run a session cache dry-run, apply, or status query for the workspace.
    fn session_cache(&mut self, _request: SessionCacheRequest, _completions: Completions) {}
}

/// Agent / generic-terminal / tab operations for the active workspace panes.
///
/// The real implementation bundles Agent launch, terminal launch, and pane
/// runtime (`SelectTab`) ports. These are synchronous against the pane state; live
/// pane availability reaches the reducer through the runtime loop's poll in a
/// later stage, not through [`Completions`].
pub trait AgentPort {
    /// Start an Agent through the daemon for an existing session.
    fn launch_agent(&mut self, request: LaunchAgentRequest);
    /// Resume one interrupted provider conversation in a new daemon runtime.
    fn resume_agent(&mut self, _request: ResumeAgentRequest) {}
    /// Clear a local Agent-tab dismissal without spawning or resuming.
    fn reopen_agent(&mut self, _request: ReopenAgentRequest) {}
    /// Open or reuse a generic terminal for a stable target.
    fn open_terminal(&mut self, request: OpenTerminalRequest);
    /// Open the target's worktree in the platform terminal without creating a
    /// daemon-owned pane.
    fn open_external_terminal(&mut self, target: Target);
    /// Move the active pane's stable tab selection.
    fn select_tab(&mut self, direction: TabDirection);
}

/// Scratchpad persistence for a stable target, and environment persistence for a
/// settings scope.
///
/// Reads and writes return through [`Completions`] as the matching
/// `BackendEvent` (`NotesLoaded` / `NotesError` / `EnvironmentLoaded` /
/// `EnvironmentSaved` / `EnvironmentError`), so a save failure never discards
/// the editor's values and a save success is distinct from an initial read.
/// A scratchpad belongs to one target (workspace root or session); an
/// environment belongs to one [`EnvScope`] (this workspace, or every workspace).
pub trait TargetStorePort {
    /// Read sidebar preferences independently of session lifecycle state.
    fn load_session_preferences(&mut self, completions: Completions) {
        completions.emit(AppEvent::Backend(
            super::controller::BackendEvent::SessionFavorites(std::collections::BTreeSet::new()),
        ));
    }
    /// Save the sidebar order after an effective manual move.
    fn save_session_order(&mut self, _order: Vec<SessionId>, completions: Completions) {
        unavailable(&completions, "Session order could not be saved.");
    }
    /// Toggle a favorite, reporting a snapshot only after persistence succeeds.
    fn toggle_session_favorite(&mut self, _session: SessionId, completions: Completions) {
        unavailable(&completions, "Session favorites are unavailable.");
    }
    /// Read a target's scratchpad.
    fn load_notes(
        &mut self,
        target: Target,
        request_id: usagi_core::domain::id::RequestId,
        completions: Completions,
    );
    /// Persist only the memo, reporting a conflict if its stored text no longer matches.
    fn save_notes(
        &mut self,
        target: Target,
        expected_note: Option<String>,
        scratchpad: Scratchpad,
        request_id: usagi_core::domain::id::RequestId,
        completions: Completions,
    );
    /// Read one scope's environment bindings, plus what it inherits.
    fn load_environment(&mut self, scope: EnvScope, completions: Completions);
    /// Persist one scope's environment bindings.
    fn save_environment(
        &mut self,
        scope: EnvScope,
        entries: Vec<EnvironmentEntry>,
        completions: Completions,
    );
    fn load_roles(&mut self, scope: RoleEditorScope, completions: Completions) {
        completions.emit(AppEvent::Backend(
            super::controller::BackendEvent::RolesError {
                scope,
                error: super::controller::SafeError {
                    message: super::controller::SafeMessage::new("role editor is unavailable"),
                    error_id: "roles-unavailable".to_owned(),
                },
            },
        ));
    }
    fn save_roles(&mut self, scope: RoleEditorScope, _source: String, completions: Completions) {
        self.load_roles(scope, completions);
    }
}

/// Workspace-scope command execution (the Overview command surface).
pub trait WorkspaceCommandPort {
    /// Run one parsed workspace command and report a safe result.
    fn execute(
        &mut self,
        workspace: WorkspaceId,
        command: overview::Command,
        completions: Completions,
    );

    /// Fetch change counts and shared paths without refreshing the session inventory.
    fn load_session_overview(
        &mut self,
        workspace: WorkspaceId,
        request_id: RequestId,
        completions: Completions,
    ) {
        completions.emit(AppEvent::Backend(BackendEvent::SessionOverviewFinished {
            workspace,
            request_id,
            report: None,
        }));
    }

    /// Fetch the read-only post-restart restore plan for `workspace`.
    fn load_restore_plan(&mut self, workspace: WorkspaceId, completions: Completions) {
        completions.emit(AppEvent::Backend(BackendEvent::RestorePlanError {
            workspace,
            message: "Workspace restore plan is unavailable.".to_owned(),
        }));
    }

    /// Execute one explicitly confirmed restore item under its own durable operation.
    fn execute_restore_item(
        &mut self,
        workspace: WorkspaceId,
        continuation: usagi_core::domain::restore_plan::RestoreContinuationRef,
        _target: usagi_core::domain::restore_plan::RestoreResumeTarget,
        operation_id: OperationId,
        completions: Completions,
    ) {
        completions.emit(AppEvent::Backend(BackendEvent::RestoreItemCompleted {
            workspace,
            continuation,
            operation_id,
            result: Err("Workspace restore execution is unavailable.".to_owned()),
        }));
    }
}

/// Daemon process lifecycle boundary used by the management modal.
///
/// This is separate from daemon IPC ports because it must still be able to
/// start a missing daemon and because stopping the daemon necessarily closes
/// the connection being controlled.
pub trait DaemonControlPort {
    fn execute(
        &mut self,
        workspace: WorkspaceId,
        action: DaemonAction,
        token: PendingToken,
        completions: Completions,
    );
}

struct NoDaemonControl;

impl DaemonControlPort for NoDaemonControl {
    fn execute(
        &mut self,
        workspace: WorkspaceId,
        action: DaemonAction,
        token: PendingToken,
        completions: Completions,
    ) {
        completions.emit(AppEvent::Backend(
            super::controller::BackendEvent::DaemonControlFinished {
                workspace,
                action,
                token,
                result: Err(super::controller::SafeError {
                    message: super::controller::SafeMessage::new("daemon control is unavailable"),
                    error_id: "daemon-control-unavailable".to_owned(),
                }),
            },
        ));
    }
}

/// Daemon-owned durable decision snapshot and resolve boundary.
pub trait DecisionPort {
    /// Non-blocking drain of a resident observation worker, called once per
    /// frame from [`DaemonBackend::drain_events`].
    ///
    /// The production port observes decisions on its own thread at a bounded
    /// cadence (#551) and only publishes what that worker has already
    /// completed, so the render thread never waits on the daemon. Ports without
    /// a worker (tests, embedders) keep the default no-op.
    fn poll(&mut self, _completions: &Completions) {}
    /// Ask for an observation. The production port treats this as an
    /// out-of-cadence wake of its resident worker rather than as a synchronous
    /// request, so a slow daemon cannot stall the caller.
    fn refresh(&mut self, workspace: WorkspaceId, completions: Completions);
    fn resolve(
        &mut self,
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
        answer: UserDecisionAnswer,
        completions: Completions,
    );

    /// Explicit human disposal; embedded ports fail closed unless implemented.
    fn discard(
        &mut self,
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
        completions: Completions,
    ) {
        completions.emit(AppEvent::Backend(
            super::controller::BackendEvent::DecisionError {
                workspace,
                decision_id,
                error: super::controller::SafeError {
                    message: super::controller::SafeMessage::new(
                        "Saved answer disposal is unavailable.",
                    ),
                    error_id: "decision-discard-unavailable".to_owned(),
                },
            },
        ));
    }
}

struct NoDecisions;
impl DecisionPort for NoDecisions {
    fn refresh(&mut self, _: WorkspaceId, completions: Completions) {
        unavailable(&completions, "user decisions are unavailable");
    }
    fn resolve(
        &mut self,
        _: WorkspaceId,
        _: UserDecisionId,
        _: UserDecisionAnswer,
        completions: Completions,
    ) {
        unavailable(&completions, "user decisions are unavailable");
    }
}

/// Pull Request list, file preview, and browser-open boundary for the Home
/// PR/preview overlays.
///
/// A load returns through [`Completions`] as the matching `BackendEvent`
/// (`PullRequestsLoaded` / `PullRequestsError` / `PreviewLoaded` /
/// `PreviewError`), so a fetch failure surfaces as a display-safe error inside
/// the open overlay instead of discarding it. Opening a URL is a fire-and-forget
/// side effect; a launch failure reflues as a safe [`BackendEvent::Notice`].
/// Artifact opening returns a request-scoped `ArtifactOpenFinished` result.
pub trait OverlayPort {
    /// Non-blocking drain for resident PR observation workers. Ports without a
    /// worker keep the default no-op.
    fn poll(&mut self, _completions: &Completions) {}
    /// Replace the resident observer's stable session set and wake it. The
    /// default keeps fake/embedded ports inert.
    fn sync_pull_request_targets(&mut self, _sessions: Vec<SessionId>) {}
    /// Replace preview/open roots from the same authoritative snapshot as the
    /// sidebar. Missing IDs are removed; names never recover an old identity.
    fn sync_session_roots(&mut self, _sessions: Vec<(SessionId, std::path::PathBuf)>) {}
    /// Read a target's Pull Request list.
    fn load_pull_requests(&mut self, target: Target, completions: Completions);
    /// List filtered preview candidates (`path: None`) or read one
    /// repository-relative UTF-8 file (`path: Some`).
    fn load_preview(
        &mut self,
        target: Target,
        request_id: RequestId,
        path: Option<String>,
        filter: PreviewFileFilter,
        completions: Completions,
    );
    /// Fence out pending and in-flight preview results when the overlay closes.
    fn cancel_preview(&mut self) {}
    /// Load a bounded Git diff document for `target` in `mode`.
    fn load_diff(
        &mut self,
        target: Target,
        request_id: RequestId,
        _mode: super::controller::DiffMode,
        completions: Completions,
    ) {
        use super::controller::{BackendEvent, SafeError, SafeMessage};
        completions.emit(AppEvent::Backend(BackendEvent::DiffError {
            target,
            request_id,
            error: SafeError {
                message: SafeMessage::new("Git diff viewer is unavailable."),
                error_id: "diff-unavailable".into(),
            },
        }));
    }
    /// Fence out pending and in-flight diff results when the overlay closes.
    fn cancel_diff(&mut self) {}
    /// Open an artifact, save a copy, or copy its path after validating its scope.
    fn artifact_action(
        &mut self,
        _action: ArtifactAction,
        target: Target,
        request_id: RequestId,
        path: String,
        filter: PreviewFileFilter,
        completions: Completions,
    ) {
        use super::controller::{BackendEvent, SafeError, SafeMessage};
        completions.emit(AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
            target,
            request_id,
            path,
            filter,
            result: Err(SafeError {
                message: SafeMessage::new("Artifact viewer is unavailable."),
                error_id: "artifact-unavailable".into(),
            }),
        }));
    }
    /// Open one already-selected Pull Request URL in the browser.
    fn open_pull_request(&mut self, url: String, completions: Completions);
    /// Copy one selected canonical URL.
    fn copy_pull_request(&mut self, _url: String, completions: Completions) {
        unavailable(&completions, "clipboard is unavailable");
    }
    /// Persist one dismissed session PR.
    fn dismiss_pull_request(
        &mut self,
        _session: SessionId,
        _url: String,
        completions: Completions,
    ) {
        unavailable(&completions, "Pull Request dismissal is unavailable");
    }
}

struct NoOverlay;
impl OverlayPort for NoOverlay {
    fn load_pull_requests(&mut self, _: Target, completions: Completions) {
        unavailable(&completions, "Pull Request data is unavailable");
    }
    fn load_preview(
        &mut self,
        _: Target,
        _: RequestId,
        _: Option<String>,
        _: PreviewFileFilter,
        completions: Completions,
    ) {
        unavailable(&completions, "preview is unavailable");
    }
    fn open_pull_request(&mut self, _: String, completions: Completions) {
        unavailable(&completions, "browser opening is unavailable");
    }
    fn copy_pull_request(&mut self, _: String, completions: Completions) {
        unavailable(&completions, "clipboard is unavailable");
    }
    fn dismiss_pull_request(&mut self, _: SessionId, _: String, completions: Completions) {
        unavailable(&completions, "Pull Request dismissal is unavailable");
    }
}

fn unavailable(completions: &Completions, message: &str) {
    use super::controller::{BackendEvent, Notice};
    completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
        message,
    ))));
}

/// Whether the runtime loop should keep running after an effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Continue the frame loop.
    Continue,
    /// Leave the workspace loop and end the TUI; the adapter owns connection
    /// cleanup.
    Exit,
    /// Leave the workspace loop for the Welcome switcher, keeping the process
    /// alive. Cleanup is the same as [`Self::Exit`]: this variant only tells the
    /// shell where to go next (#556).
    Leave,
}

/// Production [`Effect`] executor that binds the reducer to the daemon ports.
///
/// Construct it with the four injected ports; the executor owns the completion
/// channel so a worker started by any port feeds the same [`drain_events`] the
/// frame loop drains at its head.
///
/// [`drain_events`]: Self::drain_events
pub struct DaemonBackend {
    sessions: Box<dyn SessionLifecyclePort>,
    agent: Box<dyn AgentPort>,
    store: Box<dyn TargetStorePort>,
    workspace_commands: Box<dyn WorkspaceCommandPort>,
    daemon_control: Box<dyn DaemonControlPort>,
    decisions: Box<dyn DecisionPort>,
    overlay: Box<dyn OverlayPort>,
    completions_tx: Sender<AppEvent>,
    completions_rx: Receiver<AppEvent>,
}

impl DaemonBackend {
    /// Bundle the daemon ports behind one effect executor.
    #[must_use]
    pub fn new(
        sessions: Box<dyn SessionLifecyclePort>,
        agent: Box<dyn AgentPort>,
        store: Box<dyn TargetStorePort>,
        workspace_commands: Box<dyn WorkspaceCommandPort>,
    ) -> Self {
        let (completions_tx, completions_rx) = mpsc::channel();
        Self {
            sessions,
            agent,
            store,
            workspace_commands,
            daemon_control: Box::new(NoDaemonControl),
            decisions: Box::new(NoDecisions),
            overlay: Box::new(NoOverlay),
            completions_tx,
            completions_rx,
        }
    }

    /// Connect a daemon-wide durable-decision port.
    #[must_use]
    pub fn with_decisions(mut self, decisions: Box<dyn DecisionPort>) -> Self {
        self.decisions = decisions;
        self
    }

    /// Connect the process-lifecycle port used by the daemon modal.
    #[must_use]
    pub fn with_daemon_control(mut self, daemon_control: Box<dyn DaemonControlPort>) -> Self {
        self.daemon_control = daemon_control;
        self
    }

    /// Connect the Pull Request / preview / browser overlay port.
    #[must_use]
    pub fn with_overlay(mut self, overlay: Box<dyn OverlayPort>) -> Self {
        self.overlay = overlay;
        self
    }

    /// Deliver coherent session metadata before dispatching file requests.
    /// This only replaces cached roots; it performs no filesystem or daemon IO.
    pub fn sync_session_roots(&mut self, sessions: Vec<(SessionId, std::path::PathBuf)>) {
        self.overlay.sync_session_roots(sessions);
    }

    /// Run one reducer-issued effect against its owning port.
    ///
    /// Returns [`Flow::Exit`] for [`Effect::Detach`] and [`Flow::Leave`] for
    /// [`Effect::LeaveWorkspace`] so the loop leaves; every
    /// other effect returns [`Flow::Continue`]. Workspace entry and creation
    /// are owned by the screen graph through its `WorkspaceLoader` port.
    #[allow(clippy::too_many_lines)] // This exhaustive adapter keeps every controller effect visibly mapped to exactly one port.
    pub fn dispatch(&mut self, effect: Effect) -> Flow {
        match effect {
            Effect::CreateSession {
                workspace,
                token,
                operation_id,
                intent,
            } => self.sessions.create(
                CreateSessionRequest {
                    workspace,
                    token,
                    operation_id,
                    intent,
                },
                self.completions(),
            ),
            Effect::RefreshSessions { workspace } => {
                self.sessions.refresh(workspace, self.completions());
            }
            Effect::RemoveSession {
                workspace,
                session,
                force,
                force_delete_branch,
                purge_orphan,
            } => self.sessions.remove(
                RemoveSessionRequest {
                    workspace,
                    session,
                    force,
                    force_delete_branch,
                    purge_orphan,
                },
                self.completions(),
            ),
            Effect::RenameSession {
                session,
                request_id,
                name,
            } => self.sessions.rename(
                RenameSessionRequest {
                    session,
                    request_id,
                    name,
                },
                self.completions(),
            ),
            Effect::SleepSession { workspace, session } => self.sessions.sleep(
                SleepSessionRequest { workspace, session },
                self.completions(),
            ),
            Effect::SleepAllSessions { workspace } => {
                self.sessions.sleep_all(workspace, self.completions());
            }
            Effect::SetSessionKeepAlive {
                workspace,
                session,
                keep_alive,
            } => self.sessions.set_keep_alive(
                KeepAliveSessionRequest {
                    workspace,
                    session,
                    keep_alive,
                },
                self.completions(),
            ),
            Effect::RunSessionCache {
                workspace,
                apply,
                status,
            } => self.sessions.session_cache(
                SessionCacheRequest {
                    workspace,
                    apply,
                    status,
                },
                self.completions(),
            ),
            Effect::LaunchAgent {
                workspace,
                session,
                operation_id,
                profile,
                model,
            } => self.agent.launch_agent(LaunchAgentRequest {
                workspace,
                session,
                operation_id,
                profile,
                model,
            }),
            Effect::ResumeAgent {
                workspace,
                session,
                operation_id,
            } => self.agent.resume_agent(ResumeAgentRequest {
                workspace,
                session,
                operation_id,
            }),
            Effect::ReopenAgent {
                workspace,
                continuation,
            } => self.agent.reopen_agent(ReopenAgentRequest {
                workspace,
                continuation,
            }),
            Effect::OpenTerminal {
                target,
                operation_id,
                arguments,
            } => self.agent.open_terminal(OpenTerminalRequest {
                target,
                operation_id,
                arguments,
            }),
            Effect::OpenExternalTerminal { target } => self.agent.open_external_terminal(target),
            Effect::SelectTab { direction } => self.agent.select_tab(direction),
            Effect::SaveSessionOrder(order) => {
                self.store.save_session_order(order, self.completions());
            }
            Effect::LoadSessionPreferences => {
                self.store.load_session_preferences(self.completions());
            }
            Effect::ToggleSessionFavorite { session } => {
                self.store
                    .toggle_session_favorite(session, self.completions());
            }
            Effect::LoadNotes { target, request_id } => {
                self.store
                    .load_notes(target, request_id, self.completions());
            }
            Effect::SaveNotes {
                target,
                expected_note,
                scratchpad,
                request_id,
            } => {
                self.store.save_notes(
                    target,
                    expected_note,
                    scratchpad,
                    request_id,
                    self.completions(),
                );
            }
            Effect::LoadEnvironment { scope } => {
                self.store.load_environment(scope, self.completions());
            }
            Effect::SaveEnvironment { scope, entries } => {
                self.store
                    .save_environment(scope, entries, self.completions());
            }
            Effect::LoadRoles { scope } => self.store.load_roles(scope, self.completions()),
            Effect::SaveRoles { scope, source } => {
                self.store.save_roles(scope, source, self.completions());
            }
            Effect::WorkspaceCommand { workspace, command } => {
                self.workspace_commands
                    .execute(workspace, command, self.completions());
            }
            Effect::LoadSessionOverview {
                workspace,
                request_id,
            } => {
                self.workspace_commands.load_session_overview(
                    workspace,
                    request_id,
                    self.completions(),
                );
            }
            Effect::LoadRestorePlan { workspace } => {
                self.workspace_commands
                    .load_restore_plan(workspace, self.completions());
            }
            Effect::ExecuteRestoreItem {
                workspace,
                continuation,
                target,
                operation_id,
            } => {
                self.workspace_commands.execute_restore_item(
                    workspace,
                    continuation,
                    target,
                    operation_id,
                    self.completions(),
                );
            }
            Effect::DaemonControl {
                workspace,
                action,
                token,
            } => {
                self.daemon_control
                    .execute(workspace, action, token, self.completions());
            }
            Effect::RefreshDecisions { workspace } => {
                self.decisions.refresh(workspace, self.completions());
            }
            Effect::ResolveDecision {
                workspace,
                decision_id,
                answer,
            } => self
                .decisions
                .resolve(workspace, decision_id, answer, self.completions()),
            Effect::DiscardDecision {
                workspace,
                decision_id,
            } => self
                .decisions
                .discard(workspace, decision_id, self.completions()),
            Effect::LoadPullRequests { target } => {
                self.overlay.load_pull_requests(target, self.completions());
            }
            Effect::SyncPullRequestTargets { sessions } => {
                self.overlay.sync_pull_request_targets(sessions);
            }
            Effect::LoadPreview {
                target,
                request_id,
                path,
                filter,
            } => {
                self.overlay
                    .load_preview(target, request_id, path, filter, self.completions());
            }
            Effect::CancelPreview => self.overlay.cancel_preview(),
            Effect::LoadDiff {
                target,
                request_id,
                mode,
            } => {
                self.overlay
                    .load_diff(target, request_id, mode, self.completions());
            }
            Effect::CancelDiff => self.overlay.cancel_diff(),
            Effect::Artifact {
                action,
                target,
                request_id,
                path,
                filter,
            } => self.overlay.artifact_action(
                action,
                target,
                request_id,
                path,
                filter,
                self.completions(),
            ),
            Effect::OpenPullRequest { url } => {
                self.overlay.open_pull_request(url, self.completions());
            }
            Effect::CopyPullRequest { url } => {
                self.overlay.copy_pull_request(url, self.completions());
            }
            Effect::DismissPullRequest { session, url } => {
                self.overlay
                    .dismiss_pull_request(session, url, self.completions());
            }
            Effect::Detach => return Flow::Exit,
            Effect::LeaveWorkspace => return Flow::Leave,
        }
        Flow::Continue
    }

    /// Drain every completion that a port has reported since the last call,
    /// without blocking.  The frame loop feeds these to `update()` at its head.
    ///
    /// Resident observation workers publish through the same channel: this
    /// first gives the decision port a non-blocking chance to hand over what its
    /// background lane already fetched (#551), so the frame loop's single drain
    /// covers both effect completions and cadence-driven observations.
    #[must_use]
    pub fn drain_events(&mut self) -> Vec<AppEvent> {
        self.drain_events_bounded(usize::MAX)
    }

    /// Drain at most `limit` completions. Production frame loops use this
    /// bounded form so a producer flood cannot starve input and painting.
    #[must_use]
    pub fn drain_events_bounded(&mut self, limit: usize) -> Vec<AppEvent> {
        let completions = self.completions();
        self.decisions.poll(&completions);
        self.overlay.poll(&completions);
        self.completions_rx.try_iter().take(limit).collect()
    }

    fn completions(&self) -> Completions {
        Completions(self.completions_tx.clone())
    }
}

#[cfg(test)]
mod tests {
    #![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract
    use super::*;

    use crate::usecase::application::controller::{
        BackendEvent, Notice, OperationResult, SafeError, SafeMessage,
    };

    #[derive(Default)]
    struct FakeSessions {
        created: Vec<CreateSessionRequest>,
        refreshed: Vec<WorkspaceId>,
        removed: Vec<RemoveSessionRequest>,
        slept: Vec<SleepSessionRequest>,
    }

    impl SessionLifecyclePort for FakeSessions {
        fn create(&mut self, request: CreateSessionRequest, completions: Completions) {
            let token = request.token;
            self.created.push(request);
            completions.emit(AppEvent::OperationResult(OperationResult {
                token,
                succeeded: true,
                created: Some(SessionId::new()),
                notice: Some(Notice::new("session created")),
            }));
        }

        fn refresh(&mut self, workspace: WorkspaceId, completions: Completions) {
            self.refreshed.push(workspace);
            completions.emit(AppEvent::Backend(BackendEvent::Sessions(vec![
                SessionId::new(),
            ])));
        }

        fn remove(&mut self, request: RemoveSessionRequest, completions: Completions) {
            self.removed.push(request);
            completions.emit(AppEvent::Backend(BackendEvent::Sessions(Vec::new())));
        }

        fn sleep(&mut self, request: SleepSessionRequest, completions: Completions) {
            self.slept.push(request);
            completions.emit(AppEvent::Backend(BackendEvent::Sessions(Vec::new())));
        }
    }

    struct DefaultSleepSessions;

    impl SessionLifecyclePort for DefaultSleepSessions {
        fn create(&mut self, _: CreateSessionRequest, _: Completions) {}
        fn refresh(&mut self, _: WorkspaceId, _: Completions) {}
        fn remove(&mut self, _: RemoveSessionRequest, _: Completions) {}
    }

    #[test]
    fn default_session_sleep_is_an_explicit_no_op() {
        let (completions, receiver) = Completions::channel();
        SessionLifecyclePort::sleep(
            &mut DefaultSleepSessions,
            SleepSessionRequest {
                workspace: WorkspaceId::new(),
                session: SessionId::new(),
            },
            completions,
        );
        assert!(receiver.try_recv().is_err());
    }

    #[derive(Default)]
    struct FakeAgent {
        launched: Vec<LaunchAgentRequest>,
        resumed: Vec<ResumeAgentRequest>,
        reopened: Vec<ReopenAgentRequest>,
        opened: Vec<OpenTerminalRequest>,
        external: Vec<Target>,
        tabs: Vec<TabDirection>,
    }

    impl AgentPort for FakeAgent {
        fn launch_agent(&mut self, request: LaunchAgentRequest) {
            self.launched.push(request);
        }

        fn resume_agent(&mut self, request: ResumeAgentRequest) {
            self.resumed.push(request);
        }

        fn reopen_agent(&mut self, request: ReopenAgentRequest) {
            self.reopened.push(request);
        }

        fn open_terminal(&mut self, request: OpenTerminalRequest) {
            self.opened.push(request);
        }

        fn open_external_terminal(&mut self, target: Target) {
            self.external.push(target);
        }

        fn select_tab(&mut self, direction: TabDirection) {
            self.tabs.push(direction);
        }
    }

    struct SharedLaunches(std::sync::Arc<std::sync::Mutex<Vec<LaunchAgentRequest>>>);

    impl AgentPort for SharedLaunches {
        fn launch_agent(&mut self, request: LaunchAgentRequest) {
            self.0.lock().unwrap().push(request);
        }

        fn open_terminal(&mut self, _: OpenTerminalRequest) {}

        fn open_external_terminal(&mut self, _: Target) {}

        fn select_tab(&mut self, _: TabDirection) {}
    }

    struct DefaultResumeAgent;

    impl AgentPort for DefaultResumeAgent {
        fn launch_agent(&mut self, _: LaunchAgentRequest) {}

        fn open_terminal(&mut self, _: OpenTerminalRequest) {}

        fn open_external_terminal(&mut self, _: Target) {}

        fn select_tab(&mut self, _: TabDirection) {}
    }

    #[test]
    fn default_resume_and_reopen_agent_are_explicit_no_ops() {
        AgentPort::resume_agent(
            &mut DefaultResumeAgent,
            ResumeAgentRequest {
                workspace: WorkspaceId::new(),
                session: SessionId::new(),
                operation_id: OperationId::new(),
            },
        );
        AgentPort::reopen_agent(
            &mut DefaultResumeAgent,
            ReopenAgentRequest {
                workspace: WorkspaceId::new(),
                continuation: AgentContinuationRef::new(),
            },
        );
    }

    #[derive(Default)]
    struct FakeStore {
        loaded_notes: Vec<Target>,
        saved_notes: Vec<(Target, Scratchpad)>,
        loaded_env: Vec<EnvScope>,
        saved_env: Vec<(EnvScope, Vec<EnvironmentEntry>)>,
        loaded_roles: Vec<RoleEditorScope>,
        saved_roles: Vec<(RoleEditorScope, String)>,
    }

    impl TargetStorePort for FakeStore {
        fn load_notes(
            &mut self,
            target: Target,
            request_id: usagi_core::domain::id::RequestId,
            completions: Completions,
        ) {
            self.loaded_notes.push(target);
            completions.emit(AppEvent::Backend(BackendEvent::NotesLoaded {
                request_id,
                target,
                scratchpad: Scratchpad::default(),
            }));
        }

        fn save_notes(
            &mut self,
            target: Target,
            _: Option<String>,
            scratchpad: Scratchpad,
            request_id: usagi_core::domain::id::RequestId,
            completions: Completions,
        ) {
            self.saved_notes.push((target, scratchpad));
            completions.emit(AppEvent::Backend(BackendEvent::NotesError {
                request_id,
                target,
                error: SafeError {
                    message: SafeMessage::new("disk full"),
                    error_id: "notes-save".to_owned(),
                },
            }));
        }

        fn load_environment(&mut self, scope: EnvScope, completions: Completions) {
            self.loaded_env.push(scope);
            completions.emit(AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                scope,
                entries: vec![EnvironmentEntry {
                    name: "KEY".to_owned(),
                    value: "value".to_owned(),
                }],
                inherited: vec![EnvironmentEntry {
                    name: "GLOBAL".to_owned(),
                    value: "inherited".to_owned(),
                }],
            }));
        }

        fn save_environment(
            &mut self,
            scope: EnvScope,
            entries: Vec<EnvironmentEntry>,
            completions: Completions,
        ) {
            self.saved_env.push((scope, entries));
            completions.emit(AppEvent::Backend(BackendEvent::EnvironmentError {
                scope,
                error: SafeError {
                    message: SafeMessage::new("permission denied"),
                    error_id: "env-save".to_owned(),
                },
            }));
        }

        fn load_roles(&mut self, scope: RoleEditorScope, completions: Completions) {
            self.loaded_roles.push(scope);
            completions.emit(AppEvent::Backend(BackendEvent::RolesLoaded {
                scope,
                source: "version = 1\n".to_owned(),
            }));
        }

        fn save_roles(&mut self, scope: RoleEditorScope, source: String, completions: Completions) {
            self.saved_roles.push((scope, source));
            completions.emit(AppEvent::Backend(BackendEvent::RolesError {
                scope,
                error: SafeError {
                    message: SafeMessage::new("invalid catalog"),
                    error_id: "roles-save".to_owned(),
                },
            }));
        }
    }

    #[derive(Default)]
    struct FakeWorkspaceCommands {
        executed: Vec<(WorkspaceId, overview::Command)>,
    }

    impl WorkspaceCommandPort for FakeWorkspaceCommands {
        fn execute(
            &mut self,
            workspace: WorkspaceId,
            command: overview::Command,
            completions: Completions,
        ) {
            self.executed.push((workspace, command));
            completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                "command accepted",
            ))));
        }
    }

    struct FakeDaemonControl;

    impl DaemonControlPort for FakeDaemonControl {
        fn execute(
            &mut self,
            workspace: WorkspaceId,
            action: DaemonAction,
            token: PendingToken,
            completions: Completions,
        ) {
            completions.emit(AppEvent::Backend(BackendEvent::DaemonControlFinished {
                workspace,
                action,
                token,
                result: Ok(Notice::new("lifecycle complete")),
            }));
        }
    }

    #[derive(Default)]
    struct FakeOverlay {
        pull_requests: Vec<Target>,
        previews: Vec<(Target, RequestId, Option<String>, PreviewFileFilter)>,
        opened: Vec<String>,
    }

    impl OverlayPort for FakeOverlay {
        fn load_pull_requests(&mut self, target: Target, completions: Completions) {
            self.pull_requests.push(target);
            completions.emit(AppEvent::Backend(BackendEvent::PullRequestsLoaded {
                target,
                revision: 1,
                prs: vec![usagi_core::domain::pr_inventory::PrEntry::new(
                    usagi_core::domain::pr_inventory::canonicalize("https://github.com/o/r/pull/7")
                        .unwrap(),
                )],
            }));
        }

        fn load_preview(
            &mut self,
            target: Target,
            request_id: RequestId,
            path: Option<String>,
            filter: PreviewFileFilter,
            completions: Completions,
        ) {
            self.previews
                .push((target, request_id, path.clone(), filter));
            completions.emit(AppEvent::Backend(BackendEvent::PreviewError {
                target,
                request_id,
                path,
                filter,
                error: SafeError {
                    message: SafeMessage::new("no preview"),
                    error_id: "preview".to_owned(),
                },
            }));
        }

        fn open_pull_request(&mut self, url: String, completions: Completions) {
            self.opened.push(url);
            completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                "opened",
            ))));
        }
    }

    fn backend() -> DaemonBackend {
        DaemonBackend::new(
            Box::new(FakeSessions::default()),
            Box::new(FakeAgent::default()),
            Box::new(FakeStore::default()),
            Box::new(FakeWorkspaceCommands::default()),
        )
    }

    fn backend_with_overlay() -> DaemonBackend {
        backend().with_overlay(Box::new(FakeOverlay::default()))
    }

    struct ResidentOverlay {
        sessions: Vec<SessionId>,
        published: bool,
    }

    impl OverlayPort for ResidentOverlay {
        fn poll(&mut self, completions: &Completions) {
            if self.published {
                return;
            }
            let Some(session) = self.sessions.first().copied() else {
                return;
            };
            self.published = true;
            completions.emit(AppEvent::Backend(BackendEvent::PullRequestsLoaded {
                target: Target::Session(session),
                revision: 1,
                prs: vec![],
            }));
        }

        fn sync_pull_request_targets(&mut self, sessions: Vec<SessionId>) {
            self.sessions = sessions;
        }

        fn load_pull_requests(&mut self, _: Target, _: Completions) {}
        fn load_preview(
            &mut self,
            _: Target,
            _: RequestId,
            _: Option<String>,
            _: PreviewFileFilter,
            _: Completions,
        ) {
        }
        fn open_pull_request(&mut self, _: String, _: Completions) {}
    }

    fn intent() -> SessionCreateIntent {
        SessionCreateIntent {
            name: "feature".to_owned(),
            base_ref: None,
            profile: None,
            model: None,
            role_id: None,
            github_source: None,
        }
    }

    #[test]
    fn create_session_dispatches_and_refluxes_operation_result() {
        let mut backend = backend();
        let workspace = WorkspaceId::new();
        let flow = backend.dispatch(Effect::CreateSession {
            workspace,
            token: PendingToken::from_raw(7),
            operation_id: OperationId::new(),
            intent: intent(),
        });
        assert_eq!(flow, Flow::Continue);
        let events = backend.drain_events();
        assert!(matches!(
            events.as_slice(),
            [AppEvent::OperationResult(result)]
                if result.token == PendingToken::from_raw(7)
                    && result.succeeded
                    && result.created.is_some()
        ));
    }

    #[test]
    fn refresh_sessions_refluxes_a_snapshot() {
        let mut backend = backend();
        let flow = backend.dispatch(Effect::RefreshSessions {
            workspace: WorkspaceId::new(),
        });
        assert_eq!(flow, Flow::Continue);
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::Sessions(sessions))] if sessions.len() == 1
        ));
    }

    #[test]
    fn reopen_agent_routes_to_the_agent_port_without_a_completion() {
        let mut backend = backend();
        assert_eq!(
            backend.dispatch(Effect::ReopenAgent {
                workspace: WorkspaceId::new(),
                continuation: AgentContinuationRef::new(),
            }),
            Flow::Continue
        );
        assert_eq!(
            backend.drain_events(),
            [] as [crate::usecase::application::controller::AppEvent; 0]
        );
    }

    #[test]
    fn remove_and_sleep_session_reflux_the_emptied_snapshot() {
        let mut backend = backend();
        let flow = backend.dispatch(Effect::RemoveSession {
            workspace: WorkspaceId::new(),
            session: SessionId::new(),
            force: true,
            force_delete_branch: false,
            purge_orphan: false,
        });
        assert_eq!(flow, Flow::Continue);
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::Sessions(sessions))] if sessions.is_empty()
        ));
        assert_eq!(
            backend.dispatch(Effect::SleepSession {
                workspace: WorkspaceId::new(),
                session: SessionId::new(),
            }),
            Flow::Continue
        );
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::Sessions(sessions))] if sessions.is_empty()
        ));
    }

    #[test]
    fn launch_agent_open_terminal_and_select_tab_reach_the_agent_port() {
        let launches = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut backend = DaemonBackend::new(
            Box::new(FakeSessions::default()),
            Box::new(SharedLaunches(std::sync::Arc::clone(&launches))),
            Box::new(FakeStore::default()),
            Box::new(FakeWorkspaceCommands::default()),
        );
        let root_workspace = WorkspaceId::new();
        assert_eq!(
            backend.dispatch(Effect::LaunchAgent {
                workspace: WorkspaceId::new(),
                session: Some(SessionId::new()),
                operation_id: OperationId::new(),
                profile: None,
                model: None,
            }),
            Flow::Continue
        );
        assert_eq!(
            backend.dispatch(Effect::LaunchAgent {
                workspace: root_workspace,
                session: None,
                operation_id: OperationId::new(),
                profile: None,
                model: None,
            }),
            Flow::Continue
        );
        assert_eq!(
            backend.dispatch(Effect::ResumeAgent {
                workspace: WorkspaceId::new(),
                session: SessionId::new(),
                operation_id: OperationId::new(),
            }),
            Flow::Continue
        );
        assert_eq!(
            backend.dispatch(Effect::ReopenAgent {
                workspace: WorkspaceId::new(),
                continuation: AgentContinuationRef::new(),
            }),
            Flow::Continue
        );
        assert_eq!(
            backend.dispatch(Effect::OpenTerminal {
                target: Target::Session(SessionId::new()),
                operation_id: OperationId::new(),
                arguments: "open".to_owned(),
            }),
            Flow::Continue
        );
        assert_eq!(
            backend.dispatch(Effect::SelectTab {
                direction: TabDirection::Next,
            }),
            Flow::Continue
        );
        // Agent effects are synchronous against the pane state; they reflux no
        // completion in this stage.
        assert_eq!(
            backend.drain_events(),
            [] as [crate::usecase::application::controller::AppEvent; 0]
        );
        assert!(matches!(
            launches.lock().unwrap().as_slice(),
            [LaunchAgentRequest { session: Some(_), .. }, LaunchAgentRequest {
                workspace,
                session: None,
                ..
            }] if *workspace == root_workspace
        ));
    }

    #[test]
    fn load_and_save_notes_reflux_backend_events() {
        let mut backend = backend();
        let target = Target::Root(WorkspaceId::new());
        backend.dispatch(Effect::LoadNotes {
            target,
            request_id: usagi_core::domain::id::RequestId::new(),
        });
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::NotesLoaded { target: loaded, .. })]
                if *loaded == target
        ));
        backend.dispatch(Effect::SaveNotes {
            request_id: usagi_core::domain::id::RequestId::new(),
            target,
            expected_note: None,
            scratchpad: Scratchpad::default(),
        });
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::NotesError { target: failed, .. })]
                if *failed == target
        ));
    }

    #[test]
    fn load_and_save_environment_reflux_backend_events() {
        let mut backend = backend();
        backend.dispatch(Effect::LoadEnvironment {
            scope: EnvScope::Workspace,
        });
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                scope,
                entries,
                inherited,
            })] if *scope == EnvScope::Workspace && entries.len() == 1 && inherited.len() == 1
        ));
        backend.dispatch(Effect::SaveEnvironment {
            scope: EnvScope::Global,
            entries: Vec::new(),
        });
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::EnvironmentError { scope: failed, .. })]
                if *failed == EnvScope::Global
        ));
    }

    #[test]
    fn load_and_save_roles_reflux_backend_events() {
        let mut backend = backend();
        backend.dispatch(Effect::LoadRoles {
            scope: RoleEditorScope::Workspace,
        });
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::RolesLoaded { scope, source })]
                if *scope == RoleEditorScope::Workspace && source == "version = 1\n"
        ));
        backend.dispatch(Effect::SaveRoles {
            scope: RoleEditorScope::Global,
            source: "version = 1\n".to_owned(),
        });
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::RolesError { scope, .. })]
                if *scope == RoleEditorScope::Global
        ));
    }

    #[test]
    fn rename_dispatch_reports_an_unavailable_port_to_the_exact_request() {
        let mut backend = backend();
        let session = SessionId::new();
        let request_id = RequestId::new();
        backend.dispatch(Effect::RenameSession {
            session,
            request_id,
            name: "new".into(),
        });
        assert_eq!(
            backend.drain_events(),
            vec![AppEvent::Backend(BackendEvent::SessionRenamed {
                session,
                request_id,
                result: Err("Session rename is unavailable.".into()),
            })]
        );
    }

    #[test]
    fn session_favorites_dispatch_and_unavailable_adapter_are_explicit() {
        let mut backend = backend();
        backend.dispatch(Effect::LoadSessionPreferences);
        assert_eq!(
            backend.drain_events(),
            vec![AppEvent::Backend(BackendEvent::SessionFavorites(
                std::collections::BTreeSet::new()
            ))]
        );
        backend.dispatch(Effect::SaveSessionOrder(vec![SessionId::new()]));
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::Notice(_))]
        ));
        backend.dispatch(Effect::ToggleSessionFavorite {
            session: SessionId::new(),
        });
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::Notice(_))]
        ));
    }

    #[test]
    fn workspace_command_reaches_its_port_and_refluxes_a_notice() {
        let mut backend = backend();
        let flow = backend.dispatch(Effect::WorkspaceCommand {
            workspace: WorkspaceId::new(),
            command: overview::Command::Session {
                arguments: "list".to_owned(),
            },
        });
        assert_eq!(flow, Flow::Continue);
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::Notice(_))]
        ));
    }

    #[test]
    fn daemon_control_reaches_its_port_and_refluxes_the_fenced_result() {
        let workspace = WorkspaceId::new();
        let mut configured = backend().with_daemon_control(Box::new(FakeDaemonControl));
        assert_eq!(
            configured.dispatch(Effect::DaemonControl {
                workspace,
                action: DaemonAction::Restart,
                token: PendingToken::from_raw(7),
            }),
            Flow::Continue
        );
        assert!(matches!(
            configured.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::DaemonControlFinished {
                workspace: completed_workspace,
                action: DaemonAction::Restart,
                token,
                result: Ok(notice),
            })] if *completed_workspace == workspace
                && *token == PendingToken::from_raw(7)
                && notice.message == "lifecycle complete"
        ));

        let mut unavailable = backend();
        let _ = unavailable.dispatch(Effect::DaemonControl {
            workspace,
            action: DaemonAction::Stop,
            token: PendingToken::from_raw(8),
        });
        assert!(matches!(
            unavailable.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::DaemonControlFinished {
                action: DaemonAction::Stop,
                result: Err(error),
                ..
            })] if error.error_id == "daemon-control-unavailable"
        ));
    }

    #[test]
    fn load_pull_requests_and_preview_reflux_overlay_events() {
        let mut backend = backend_with_overlay();
        let target = Target::Session(SessionId::new());
        assert_eq!(
            backend.dispatch(Effect::LoadPullRequests { target }),
            Flow::Continue
        );
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::PullRequestsLoaded { target: loaded, prs, .. })]
                if *loaded == target && prs.len() == 1
        ));
        assert_eq!(
            backend.dispatch(Effect::LoadPreview {
                target,
                request_id: RequestId::new(),
                path: None,
                filter: PreviewFileFilter::All,
            }),
            Flow::Continue
        );
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::PreviewError { target: failed, .. })]
                if *failed == target
        ));
    }

    #[test]
    fn resident_pr_target_sync_is_non_blocking_and_poll_refluxes_snapshot() {
        let session = SessionId::new();
        let mut backend = backend().with_overlay(Box::new(ResidentOverlay {
            sessions: vec![],
            published: false,
        }));
        assert_eq!(
            backend.dispatch(Effect::SyncPullRequestTargets {
                sessions: vec![session]
            }),
            Flow::Continue
        );
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::PullRequestsLoaded {
                target: Target::Session(loaded),
                ..
            })] if *loaded == session
        ));
        assert_eq!(
            backend.drain_events(),
            [] as [crate::usecase::application::controller::AppEvent; 0]
        );
    }

    #[test]
    fn open_pull_request_reaches_the_overlay_port() {
        let mut backend = backend_with_overlay();
        assert_eq!(
            backend.dispatch(Effect::OpenPullRequest {
                url: "https://github.com/o/r/pull/7".to_owned(),
            }),
            Flow::Continue
        );
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::Notice(_))]
        ));
    }

    #[test]
    fn overlay_effects_complete_with_explicit_errors_without_an_overlay_port() {
        let mut backend = backend();
        let session = SessionId::new();
        for effect in [
            Effect::LoadPullRequests {
                target: Target::Root(WorkspaceId::new()),
            },
            Effect::LoadPreview {
                target: Target::Root(WorkspaceId::new()),
                request_id: RequestId::new(),
                path: None,
                filter: PreviewFileFilter::All,
            },
            Effect::CancelPreview,
            Effect::OpenPullRequest {
                url: "https://github.com/o/r/pull/7".to_owned(),
            },
            Effect::CopyPullRequest {
                url: "https://github.com/o/r/pull/7".to_owned(),
            },
            Effect::DismissPullRequest {
                session,
                url: "https://github.com/o/r/pull/7".to_owned(),
            },
        ] {
            assert_eq!(backend.dispatch(effect), Flow::Continue);
        }
        assert_eq!(backend.drain_events().len(), 5);
    }

    #[test]
    fn decision_effects_complete_with_explicit_errors_without_a_decision_port() {
        let mut backend = backend();
        let workspace = WorkspaceId::new();
        for effect in [
            Effect::RefreshDecisions { workspace },
            Effect::DiscardDecision {
                workspace,
                decision_id: UserDecisionId::new(),
            },
            Effect::ResolveDecision {
                workspace,
                decision_id: UserDecisionId::new(),
                answer: UserDecisionAnswer::Option {
                    comment: None,
                    option_id: "safe".to_owned(),
                },
            },
        ] {
            assert_eq!(backend.dispatch(effect), Flow::Continue);
        }
        assert_eq!(backend.drain_events().len(), 3);
    }

    #[test]
    fn detach_leaves_the_loop() {
        let mut backend = backend();
        assert_eq!(backend.dispatch(Effect::Detach), Flow::Exit);
        assert_eq!(
            backend.drain_events(),
            [] as [crate::usecase::application::controller::AppEvent; 0]
        );
    }

    #[test]
    fn drain_returns_queued_completions_in_order_then_empties() {
        let mut backend = backend();
        backend.dispatch(Effect::RefreshSessions {
            workspace: WorkspaceId::new(),
        });
        backend.dispatch(Effect::LoadNotes {
            request_id: usagi_core::domain::id::RequestId::new(),
            target: Target::Root(WorkspaceId::new()),
        });
        let events = backend.drain_events();
        assert!(matches!(
            events.as_slice(),
            [
                AppEvent::Backend(BackendEvent::Sessions(_)),
                AppEvent::Backend(BackendEvent::NotesLoaded { .. }),
            ]
        ));
        assert_eq!(
            backend.drain_events(),
            [] as [crate::usecase::application::controller::AppEvent; 0]
        );
    }

    #[test]
    fn request_structs_round_trip_their_derives() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let operation_id = OperationId::new();

        let create = CreateSessionRequest {
            workspace,
            token: PendingToken::from_raw(3),
            operation_id,
            intent: intent(),
        };
        assert_eq!(create.clone(), create);
        assert!(format!("{create:?}").contains("CreateSessionRequest"));

        let remove = RemoveSessionRequest {
            workspace,
            session,
            force: false,
            force_delete_branch: false,
            purge_orphan: false,
        };
        assert_eq!(remove.clone(), remove);
        assert!(format!("{remove:?}").contains("RemoveSessionRequest"));

        let sleep = SleepSessionRequest { workspace, session };
        assert_eq!(sleep.clone(), sleep);
        assert!(format!("{sleep:?}").contains("SleepSessionRequest"));

        let launch = LaunchAgentRequest {
            workspace,
            session: Some(session),
            operation_id,
            profile: None,
            model: None,
        };
        assert_eq!(launch.clone(), launch);
        assert!(format!("{launch:?}").contains("LaunchAgentRequest"));

        let open = OpenTerminalRequest {
            target: Target::Session(session),
            operation_id,
            arguments: "new".to_owned(),
        };
        assert_eq!(open.clone(), open);
        assert!(format!("{open:?}").contains("OpenTerminalRequest"));
    }
    #[test]
    fn artifacts_external_open_reports_an_unavailable_adapter() {
        let mut backend = backend();
        assert_eq!(
            backend.dispatch(Effect::Artifact {
                action: super::ArtifactAction::Open,
                target: Target::Session(SessionId::new()),
                request_id: RequestId::new(),
                path: "artifacts/report.pdf".to_owned(),
                filter: PreviewFileFilter::Artifacts,
            }),
            Flow::Continue
        );
        assert!(matches!(
            backend.drain_events().as_slice(),
            [AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                result: Err(_),
                ..
            })]
        ));
    }

    #[test]
    fn unavailable_session_overview_port_finishes_the_request() {
        let mut backend = backend();
        let workspace = WorkspaceId::new();
        let request_id = RequestId::new();
        assert_eq!(
            backend.dispatch(Effect::LoadSessionOverview {
                workspace,
                request_id
            }),
            Flow::Continue
        );
        assert_eq!(
            backend.drain_events(),
            [AppEvent::Backend(BackendEvent::SessionOverviewFinished {
                workspace,
                request_id,
                report: None,
            })]
        );
    }

    #[test]
    fn restore_plan_effects_route_through_workspace_command_port_defaults() {
        let mut backend = backend();
        let ws = WorkspaceId::new();
        let wt = usagi_core::domain::id::WorktreeId::new();
        let cont = usagi_core::domain::restore_plan::RestoreContinuationRef::Terminal(
            usagi_core::domain::id::TerminalContinuationRef::new(),
        );
        let term = usagi_core::domain::id::TerminalRef {
            daemon_generation: usagi_core::domain::id::DaemonGeneration::new(),
            terminal_id: usagi_core::domain::id::TerminalId::new(),
            workspace_id: ws,
            session_id: None,
            worktree_id: wt,
        };
        let target = usagi_core::domain::restore_plan::RestoreResumeTarget::Terminal(
            usagi_core::domain::terminal_launch::TerminalResumeTarget {
                workspace_id: ws,
                session_id: None,
                worktree_id: wt,
                profile_id: usagi_core::domain::terminal_launch::TerminalProfileId::new(
                    "login-shell",
                )
                .unwrap(),
                profile_revision: 1,
                continuation: match cont {
                    usagi_core::domain::restore_plan::RestoreContinuationRef::Terminal(c) => c,
                    usagi_core::domain::restore_plan::RestoreContinuationRef::Agent(_) => {
                        unreachable!()
                    }
                },
                source_id: usagi_core::domain::id::TerminalResumeSourceId::new(),
                source_terminal: term,
            },
        );
        let op = OperationId::new();
        assert_eq!(
            backend.dispatch(Effect::LoadRestorePlan { workspace: ws }),
            Flow::Continue
        );
        assert_eq!(
            backend.dispatch(Effect::ExecuteRestoreItem {
                workspace: ws,
                continuation: cont,
                target,
                operation_id: op,
            }),
            Flow::Continue
        );
        let events = backend.drain_events();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            AppEvent::Backend(BackendEvent::RestorePlanError { workspace, .. }) if *workspace == ws
        ));
        assert!(matches!(
            &events[1],
            AppEvent::Backend(BackendEvent::RestoreItemCompleted {
                workspace,
                continuation,
                operation_id,
                result: Err(_),
            }) if *workspace == ws && *continuation == cont && *operation_id == op
        ));
    }

    #[test]
    fn default_overlay_port_rejects_diff_load_and_accepts_cancel() {
        let mut backend = backend();
        let target = Target::Root(WorkspaceId::new());
        let request_id = RequestId::new();
        assert_eq!(
            backend.dispatch(Effect::LoadDiff {
                target,
                request_id,
                mode: crate::usecase::application::controller::DiffMode::WorkingTree,
            }),
            Flow::Continue
        );
        assert_eq!(backend.dispatch(Effect::CancelDiff), Flow::Continue);
        let events = backend.drain_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            AppEvent::Backend(BackendEvent::DiffError {
                target: t,
                request_id: r,
                error,
            }) if *t == target && *r == request_id && error.error_id == "diff-unavailable"
        ));
    }

    #[test]
    fn default_session_port_handles_sleep_all_keep_alive_and_cache_effects() {
        let mut backend = backend();
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        assert_eq!(
            backend.dispatch(Effect::SleepAllSessions { workspace }),
            Flow::Continue
        );
        assert_eq!(
            backend.dispatch(Effect::SetSessionKeepAlive {
                workspace,
                session,
                keep_alive: true,
            }),
            Flow::Continue
        );
        assert_eq!(
            backend.dispatch(Effect::RunSessionCache {
                workspace,
                apply: false,
                status: true,
            }),
            Flow::Continue
        );
        let events = backend.drain_events();
        assert_eq!(events, []);
    }
}
