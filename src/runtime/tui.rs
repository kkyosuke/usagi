//! TUI 面へ実端末と filesystem を接続する composition adapter。

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{sync::mpsc, thread};

use chrono::Utc;
use crossterm::cursor;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    self, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{execute, queue};
use usagi_core::domain::AppInfo;
use usagi_core::domain::agent::ProviderResumeProjection;
use usagi_core::domain::id::{RequestId, SessionId, UserDecisionId, WorkspaceId};
use usagi_core::domain::note::Scratchpad;
use usagi_core::domain::session::{SessionOrigin, SessionRecord};
use usagi_core::domain::session_lifecycle::{ManagedSession, SessionLifecycleProjection};
use usagi_core::domain::settings::{
    EnvBindings, IconMode, LocalSettings, Settings, valid_bindings,
};
use usagi_core::domain::terminal_launch::{
    TerminalLaunchRequest, TerminalLaunchScope, TerminalProfileId,
};
use usagi_core::domain::user_decision::UserDecisionAnswer;
use usagi_core::domain::workspace::Workspace;
use usagi_core::infrastructure::bounded_process::{ChildObservation, ChildPolicy, observe};
use usagi_core::infrastructure::client::{ClientPolicy, DaemonClient, TerminalLaneBudget};
use usagi_core::infrastructure::error_log::ErrorLog;
use usagi_core::infrastructure::git::{clone as git_clone, diff_status};
use usagi_core::infrastructure::ipc::TerminalInputReplayMode;
#[cfg(test)]
use usagi_core::infrastructure::ipc::TerminalSnapshotMode;
use usagi_core::infrastructure::ipc::{
    AgentLaunchIntent, ClientError, DaemonMetrics, DaemonReply, DaemonRequest, MetricsAction,
    PrBatchRequest, PrDismissRequest, PrSnapshot, SessionAction, TerminalAction, TerminalGeometry,
    TerminalLaunchIntent, TerminalRequest,
};
use usagi_core::infrastructure::role_catalog::{
    CatalogLayer, read_layer_source, write_layer_source,
};
use usagi_core::infrastructure::runtime_model::WorkspaceSessionConfig;
use usagi_core::infrastructure::session_snapshot::SessionListSnapshot;
use usagi_core::infrastructure::store::settings::WorkspaceSettingsStore;
use usagi_core::infrastructure::store::state::WorkspaceStateStore;
use usagi_core::infrastructure::store::workspace::Storage;
use usagi_core::usecase::env::EnvScope;
use usagi_core::usecase::note::{NoteEditOutcome, Target as StoreTarget, save_note_edit};
use usagi_core::usecase::settings::{SettingsPort, SettingsScope};
use usagi_core::usecase::workspace as workspace_usecase;
use usagi_daemon::infrastructure::session_worktree::SystemGit;
use usagi_tui::infrastructure::daemon_reply::{
    PrObservations, agent_inventory_request, agent_launch_request, correlate_agent_launch,
    daemon_error_reason, decode_attach_screen, decode_exact_agent_resume, decode_history_snapshot,
    decode_restore_plan, decode_resume_terminal, decode_session_overview,
    decode_terminal_input_ack, decode_terminal_input_ack_value, decode_terminal_inventory,
    decode_terminal_poll, exact_agent_resume_request, history_snapshot_request, map_terminal_error,
    owner_of_terminal_request, pr_snapshot_events, remove_session_payload, reply_geometry,
    restore_plan_request, resume_terminal_request, session_overview_request,
    terminal_inventory_matches_scope, validate_unique_session_ids,
};
use usagi_tui::infrastructure::live_input::classify_terminal_input;
use usagi_tui::presentation::frame::{Frame, FrameRenderer};
use usagi_tui::presentation::views::config::{self, AvailableAgentModels, Config};
use usagi_tui::presentation::views::welcome::{self, Welcome};
use usagi_tui::presentation::{
    self, BannerScreenRunner, ControllerBackendComposition, ControllerBackendFactory,
    ControllerHost, Exit, Start,
};
use usagi_tui::usecase::application::agent_runtime_ports::{
    AgentCommandPort, AgentPaneAdmission, ExactAgentResume, SerializedPaneLaunchPort,
};
use usagi_tui::usecase::application::agent_tab_intent::{
    AgentTabIntent, AgentTabIntentError, AgentTabIntentMutation, AgentTabIntentPort,
    AgentTabIntentPortCommit,
};
use usagi_tui::usecase::application::controller::{
    AppEvent, ArtifactAction, BackendEvent, DaemonAction, EnvironmentEntry, NewRequest, Notice,
    PendingToken, PreviewFileFilter, RoleEditorScope, SafeError, SafeMessage, SessionBranchCatalog,
    SessionRoleCatalog, SessionRoleProjection, Target,
};
use usagi_tui::usecase::application::daemon_backend::{
    Completions, DaemonBackend, DaemonControlPort as BackendDaemonControlPort,
    DecisionPort as BackendDecisionPort, OverlayPort as BackendOverlayPort,
    TargetStorePort as BackendTargetStorePort, WorkspaceCommandPort as BackendWorkspaceCommandPort,
};
use usagi_tui::usecase::application::metrics::{
    ArtifactCount, GitDiff, MetricsPort, MetricsUpdate,
};
use usagi_tui::usecase::application::pr::BrowserOpener;
use usagi_tui::usecase::application::runtime_ports::{
    DecisionCommandPort, EnvironmentStorePort, ExternalTerminalPort, RestoreConnectionPort,
    SessionBranchCatalogPort, SessionCatalogPort, SessionCommandPort, SessionCommandResult,
    SessionRefreshPort, SessionWorktreeScanPort,
};
use usagi_tui::usecase::application::session_catalog::{
    project_branch_catalog, project_branch_default, project_session_role_catalog,
};
use usagi_tui::usecase::application::terminal_session::Geometry;
use usagi_tui::usecase::application::terminal_session::{
    TerminalAttach, TerminalChunk, TerminalError, TerminalInputOutcome, TerminalInputResolution,
    TerminalSubscription,
};
use usagi_tui::usecase::application::{self, EntryProjects, EntryScreen, Key, Terminal};
use usagi_tui::usecase::application::{
    WorkspaceCreateCompletion, WorkspaceCreateEffect, WorkspaceLoader, WorkspaceSnapshot,
};
use usagi_tui::usecase::doctor::{self, DoctorPort};
use usagi_tui::usecase::overview;
use usagi_tui::usecase::overview::SessionCommand;
use usagi_tui::usecase::terminal_input::{LiveInputClassifier, RuntimeEvent};

use crate::runtime::agent_tab_intent::FileAgentTabIntentStore;
use crate::runtime::clipboard::PlatformClipboard;
use crate::runtime::daemon::LaneClient;
use crate::runtime::diff_pump::{DiffCompletion, DiffPump};
use crate::runtime::diff_viewer::{DiffViewerError, load_diff};
use crate::runtime::file_preview::{FilePreviewError, load_preview};
use crate::runtime::inventory_pump::TerminalInventoryPump;
use crate::runtime::platform_child_reaper::PlatformChildReaper;
use crate::runtime::preview_pump::{PreviewCompletion, PreviewPump};
use crate::runtime::refresh_pump::{RefreshCadence, RefreshPump};
use crate::runtime::terminal_pump::TerminalPollPump;
use crate::tui_input::{CrosstermSource, EventPump, NoBackend};

#[cfg(test)]
use usagi_tui::infrastructure::daemon_reply::{
    AGENT_LAUNCH_UNCORRELATED, MAX_CACHED_INPUT_ACK_DEPTH, decode_agent_admission,
};
#[cfg(test)]
use usagi_tui::infrastructure::live_input::{passthrough_key, terminal_copy_key};
#[cfg(test)]
use usagi_tui::usecase::application::controller::AppKey;
#[cfg(test)]
use usagi_tui::usecase::application::terminal_session::TerminalAttachScreen;

/// Composition adapter for Overview's daemon-owned session lifecycle commands.
#[derive(Default)]
struct DaemonSessionCommandPort;

/// Production bridge for the controller's durable user-decision effects.
/// The daemon remains the authority; this adapter only converts its safe
/// snapshots and confirmations back into reducer events.
struct DaemonDecisionCommandPort;

impl DaemonDecisionCommandPort {
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=decision_port_completion_contract
    fn client() -> Result<impl DaemonClient, String> {
        match crate::runtime::daemon::policy_client(ClientPolicy::tui()) {
            Ok(client) => Ok(client),
            Err(error) => Err(format!("daemon unavailable: {error}")),
        }
    }

    fn safe_error(_error: impl std::fmt::Display) -> SafeError {
        SafeError {
            message: SafeMessage::new("User decisions are unavailable."),
            error_id: "decision-daemon-error".to_owned(),
        }
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=decision_port_completion_contract
impl DecisionCommandPort for DaemonDecisionCommandPort {
    fn discard(&mut self, workspace: WorkspaceId, decision_id: UserDecisionId) -> BackendEvent {
        let result = (|| -> Result<(), String> {
            let mut client = Self::client()?;
            match client.request(DaemonRequest::UserDecision {
                action: usagi_core::infrastructure::ipc::TuiUserDecisionAction::Discard,
                payload: serde_json::json!({"workspace": workspace, "decision_id": decision_id}),
            }).map_err(daemon_error_reason)? {
                DaemonReply::Ok(value)
                    if value.get("discarded") == Some(&serde_json::json!(true))
                        && value.get("decision_id") == Some(&serde_json::json!(decision_id)) => Ok(()),
                _ => Err("daemon did not confirm saved answer disposal".to_owned()),
            }
        })();
        match result {
            Ok(()) => BackendEvent::DecisionDiscarded {
                workspace,
                decision_id,
            },
            Err(error) => BackendEvent::DecisionError {
                workspace,
                decision_id,
                error: Self::safe_error(error),
            },
        }
    }

    fn refresh(&mut self, workspace: WorkspaceId) -> BackendEvent {
        let result =
            (|| -> Result<Vec<usagi_core::domain::user_decision::UserDecision>, String> {
                let mut client = Self::client()?;
                decisions::inbox_snapshot(&mut |request| {
                    client.request(request).map_err(daemon_error_reason)
                })
            })();
        match result {
            Ok(decisions) => BackendEvent::Decisions {
                workspace,
                decisions,
            },
            Err(_) => BackendEvent::DecisionsUnavailable { workspace },
        }
    }

    fn resolve(
        &mut self,
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
        answer: UserDecisionAnswer,
    ) -> BackendEvent {
        let result = (|| -> Result<(), String> {
            let mut client = Self::client()?;
            match client
                .request(DaemonRequest::UserDecision {
                    action: usagi_core::infrastructure::ipc::TuiUserDecisionAction::Resolve,
                    payload: serde_json::json!({"workspace": workspace, "decision_id": decision_id, "answer": answer}),
                })
                .map_err(daemon_error_reason)?
            {
                DaemonReply::Ok(_) => Ok(()),
                DaemonReply::Accepted { .. } => {
                    Err("daemon did not confirm the decision answer".to_owned())
                }
            }
        })();
        match result {
            Ok(()) => BackendEvent::DecisionResolved {
                workspace,
                decision_id,
            },
            Err(error) => BackendEvent::DecisionError {
                workspace,
                decision_id,
                error: Self::safe_error(error),
            },
        }
    }
}

/// Production store for the controller's notes and environment effects.
///
/// Notes stay in the repository's `state.json` (the same store todos/decisions
/// use), keyed by the controller's stable [`Target`] identity. Environment
/// bindings are configuration rather than session state, so they live in the two
/// settings files and are reached through [`SettingsEnvironmentStore`]. Both
/// project each read/write back as a controller [`BackendEvent`].
struct RepoEnvironmentStore {
    store: WorkspaceStateStore,
    environment: SettingsEnvironmentStore,
    role_data_home: PathBuf,
    role_workspace: PathBuf,
    favorites: favorites::SessionFavoritesWorker,
}

impl RepoEnvironmentStore {
    fn new(
        workspace_path: &Path,
        environment: SettingsEnvironmentStore,
        role_data_home: PathBuf,
    ) -> Self {
        Self {
            store: WorkspaceStateStore::new(workspace_path),
            environment,
            role_data_home,
            role_workspace: workspace_path.to_owned(),
            favorites: favorites::SessionFavoritesWorker::new(workspace_path),
        }
    }

    /// Map the controller's stable target directly to the canonical scratchpad.
    fn resolve(target: Target) -> StoreTarget<'static> {
        match target {
            Target::Root(_) => StoreTarget::Root,
            Target::Session(id) => StoreTarget::Managed(id),
        }
    }

    fn safe_error(_reason: impl std::fmt::Display) -> SafeError {
        SafeError {
            message: SafeMessage::new("Workspace data is unavailable."),
            error_id: "target-store-error".to_owned(),
        }
    }

    fn stale_target() -> SafeError {
        SafeError {
            message: SafeMessage::new("This session is no longer available."),
            error_id: "target-store-error".to_owned(),
        }
    }

    fn save_memo(
        &self,
        target: Target,
        expected_note: Option<&str>,
        note: Option<String>,
        request_id: RequestId,
    ) -> BackendEvent {
        let result = save_note_edit(
            &self.store,
            Self::resolve(target),
            expected_note,
            note,
            Utc::now(),
        );
        let error = match result {
            Ok(NoteEditOutcome::Saved {
                scratchpad,
                updated_at,
            }) => {
                return BackendEvent::NotesSaved {
                    request_id,
                    target,
                    scratchpad,
                    updated_at: Some(updated_at),
                };
            }
            Ok(NoteEditOutcome::Conflict { current }) => {
                return BackendEvent::NotesConflict {
                    request_id,
                    target,
                    current,
                };
            }
            Ok(NoteEditOutcome::MissingTarget) => Self::stale_target(),
            Err(error) => Self::safe_error(error),
        };
        BackendEvent::NotesError {
            request_id,
            target,
            error,
        }
    }
}

fn emit_session_favorites(
    result: anyhow::Result<std::collections::BTreeSet<usagi_core::domain::id::SessionId>>,
    completions: &Completions,
) {
    let event = match result {
        Ok(favorites) => BackendEvent::SessionFavorites(favorites),
        Err(_) => BackendEvent::Notice(Notice::new(
            "Session favorites could not be loaded or saved.",
        )),
    };
    completions.emit(AppEvent::Backend(event));
}

fn environment_entries(map: BTreeMap<String, String>) -> Vec<EnvironmentEntry> {
    map.into_iter()
        .map(|(name, value)| EnvironmentEntry { name, value })
        .collect()
}

fn environment_map(entries: Vec<EnvironmentEntry>) -> EnvBindings {
    let bindings = entries
        .into_iter()
        .map(|entry| (entry.name, entry.value))
        .collect();
    // Validate each binding directly so a newline in a value cannot create a key.
    valid_bindings(&bindings)
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// The two settings files that own environment bindings: the per-user
/// `settings.json` in the data directory (every workspace inherits it) and the
/// workspace's own `<workspace>/.usagi/settings.json`.
///
/// A read keeps the edited scope's own bindings separate from what it inherits.
/// A write replaces exactly one scope's bindings under that
/// scope's cross-process lock, leaving the rest of the settings file untouched.
struct SettingsEnvironmentStore {
    global: Storage,
    workspace: WorkspaceSettingsStore,
}

impl SettingsEnvironmentStore {
    fn new(data_dir: PathBuf, workspace_root: &Path) -> Self {
        Self {
            global: Storage::new(data_dir),
            workspace: WorkspaceSettingsStore::new(workspace_root),
        }
    }

    /// `(the scope's own bindings, the bindings it inherits)`.
    fn read(&self, scope: EnvScope) -> anyhow::Result<(EnvBindings, EnvBindings)> {
        let global = self.global.load_settings()?.env;
        Ok(match scope {
            // Global inherits nothing: it *is* what the others inherit.
            EnvScope::Global => (global, EnvBindings::new()),
            EnvScope::Workspace => (self.workspace.load()?.env, global),
        })
    }

    fn write(
        &self,
        scope: EnvScope,
        bindings: EnvBindings,
    ) -> anyhow::Result<(EnvBindings, EnvBindings)> {
        match scope {
            EnvScope::Global => {
                let _lock = self.global.lock()?;
                let mut settings = self.global.load_settings()?;
                settings.env = bindings;
                self.global.save_settings(&settings)?;
                Ok((settings.env, EnvBindings::new()))
            }
            EnvScope::Workspace => {
                // Read everything needed for the reply before committing.
                // A failed global read must leave the workspace file untouched.
                let inherited = self.global.load_settings()?.env;
                let _lock = self.workspace.lock()?;
                let mut local = self.workspace.load()?;
                local.env = bindings;
                self.workspace.save(&local)?;
                Ok((local.env, inherited))
            }
        }
    }

    fn safe_error(_reason: impl std::fmt::Display) -> SafeError {
        SafeError {
            message: SafeMessage::new("Environment settings are unavailable."),
            error_id: "environment-settings-error".to_owned(),
        }
    }

    fn response(
        scope: EnvScope,
        result: anyhow::Result<(EnvBindings, EnvBindings)>,
    ) -> BackendEvent {
        match result {
            Ok((entries, inherited)) => BackendEvent::EnvironmentLoaded {
                scope,
                entries: environment_entries(entries),
                inherited: environment_entries(inherited),
            },
            Err(error) => BackendEvent::EnvironmentError {
                scope,
                error: Self::safe_error(error),
            },
        }
    }
}

impl EnvironmentStorePort for SettingsEnvironmentStore {
    fn load(&mut self, scope: EnvScope) -> BackendEvent {
        Self::response(scope, self.read(scope))
    }

    fn save(&mut self, scope: EnvScope, entries: Vec<EnvironmentEntry>) -> BackendEvent {
        Self::response(scope, self.write(scope, environment_map(entries)))
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=repo_environment_store_persistence_contract
impl BackendTargetStorePort for RepoEnvironmentStore {
    fn load_session_preferences(&mut self, completions: Completions) {
        self.favorites.dispatch(None, completions);
    }

    fn save_session_order(&mut self, order: Vec<SessionId>, completions: Completions) {
        self.favorites.save_order(order, completions);
    }

    fn toggle_session_favorite(
        &mut self,
        session: usagi_core::domain::id::SessionId,
        completions: Completions,
    ) {
        self.favorites.dispatch(Some(session), completions);
    }

    fn load_notes(
        &mut self,
        target: Target,
        request_id: usagi_core::domain::id::RequestId,
        completions: Completions,
    ) {
        let event = match usagi_core::usecase::note::read(&self.store, Self::resolve(target)) {
            Ok(scratchpad) => BackendEvent::NotesLoaded {
                request_id,
                target,
                scratchpad,
            },
            Err(error) => BackendEvent::NotesError {
                request_id,
                target,
                error: Self::safe_error(error),
            },
        };
        completions.emit(usagi_tui::usecase::application::controller::AppEvent::Backend(event));
    }

    fn load_roles(&mut self, scope: RoleEditorScope, completions: Completions) {
        let layer = match scope {
            RoleEditorScope::Global => CatalogLayer::Global,
            RoleEditorScope::Workspace => CatalogLayer::Workspace,
        };
        let event = match read_layer_source(&self.role_data_home, &self.role_workspace, layer) {
            Ok(source) => BackendEvent::RolesLoaded { scope, source },
            Err(error) => BackendEvent::RolesError {
                scope,
                error: Self::safe_error(error),
            },
        };
        completions.emit(AppEvent::Backend(event));
    }

    fn save_roles(&mut self, scope: RoleEditorScope, source: String, completions: Completions) {
        let layer = match scope {
            RoleEditorScope::Global => CatalogLayer::Global,
            RoleEditorScope::Workspace => CatalogLayer::Workspace,
        };
        let mut saved = false;
        let event =
            match write_layer_source(&self.role_data_home, &self.role_workspace, layer, &source) {
                Ok(()) => {
                    saved = true;
                    BackendEvent::RolesLoaded { scope, source }
                }
                Err(error) => BackendEvent::RolesError {
                    scope,
                    error: Self::safe_error(error),
                },
            };
        completions.emit(AppEvent::Backend(event));
        if saved
            && let Ok(catalog) = usagi_core::infrastructure::role_catalog::load_effective(
                &self.role_data_home,
                &self.role_workspace,
            )
        {
            completions.emit(AppEvent::Backend(BackendEvent::SessionRoleCatalog(
                project_session_role_catalog(catalog),
            )));
        }
    }

    fn save_notes(
        &mut self,
        target: Target,
        expected_note: Option<String>,
        scratchpad: Scratchpad,
        request_id: usagi_core::domain::id::RequestId,
        completions: Completions,
    ) {
        let event = self.save_memo(
            target,
            expected_note.as_deref(),
            scratchpad.note,
            request_id,
        );
        completions.emit(usagi_tui::usecase::application::controller::AppEvent::Backend(event));
    }

    fn load_environment(&mut self, scope: EnvScope, completions: Completions) {
        completions.emit(
            usagi_tui::usecase::application::controller::AppEvent::Backend(
                EnvironmentStorePort::load(&mut self.environment, scope),
            ),
        );
    }

    fn save_environment(
        &mut self,
        scope: EnvScope,
        entries: Vec<EnvironmentEntry>,
        completions: Completions,
    ) {
        let event = match EnvironmentStorePort::save(&mut self.environment, scope, entries) {
            BackendEvent::EnvironmentLoaded {
                scope,
                entries,
                inherited,
            } => BackendEvent::EnvironmentSaved {
                scope,
                entries,
                inherited,
            },
            event => event,
        };
        completions.emit(AppEvent::Backend(event));
    }
}

/// Home's durable-decision lane.
///
/// The snapshot used to be fetched inline: every terminal wake-up dispatched
/// `Effect::RefreshDecisions`, and this port ran the whole `bootstrap_client` →
/// request → close round trip on the render thread at the 16ms frame tick
/// (#551). It now owns a [`RefreshPump`] instead: a resident worker observes on
/// its own persistent connection at a bounded cadence and this port only hands
/// the newest snapshot over, so `refresh` is a wake and `poll` is a drain.
///
/// Desktop delivery belongs to the daemon, including while the TUI is closed.
struct ProductionDecisionPort {
    daemon: DaemonDecisionCommandPort,
    /// The workspace every observation of this lane belongs to, fixed when the
    /// composition opened it.
    workspace: WorkspaceId,
    pump: RefreshPump<Vec<usagi_core::domain::user_decision::UserDecision>>,
    /// Whether the current failure streak has already been reported. A lane that
    /// observes twice a second must notice a missing daemon **once**, not twice
    /// a second, so the notice is tied to entering the failure state rather than
    /// to each failed round.
    reported_failure: bool,
}

impl ProductionDecisionPort {
    /// Turn one completed observation into the reducer's event vocabulary,
    /// preserving the TUI banner and modal without sending OS notifications.
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=refresh_pump_lane_contract
    fn publish(
        &mut self,
        result: Result<Vec<usagi_core::domain::user_decision::UserDecision>, String>,
        completions: &Completions,
    ) {
        let event = match result {
            Ok(decisions) => {
                self.reported_failure = false;
                BackendEvent::Decisions {
                    workspace: self.workspace,
                    decisions,
                }
            }
            Err(_) if self.reported_failure => return,
            Err(_) => {
                self.reported_failure = true;
                BackendEvent::DecisionsUnavailable {
                    workspace: self.workspace,
                }
            }
        };
        completions.emit(usagi_tui::usecase::application::controller::AppEvent::Backend(event));
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_backend_factory_effect_matrix
impl BackendDecisionPort for ProductionDecisionPort {
    fn discard(
        &mut self,
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
        completions: Completions,
    ) {
        completions.emit(
            usagi_tui::usecase::application::controller::AppEvent::Backend(
                self.daemon.discard(workspace, decision_id),
            ),
        );
    }

    fn poll(&mut self, completions: &Completions) {
        if let Some(result) = self.pump.take() {
            self.publish(result, completions);
        }
    }

    fn refresh(&mut self, _workspace: WorkspaceId, completions: Completions) {
        // An explicit refresh is an out-of-cadence wake, never a request on this
        // thread — and it is also what starts the lane, so a composition nobody
        // drives never reaches the daemon. Whatever the lane has already observed
        // is handed over now; the wake's own result arrives through `poll` on a
        // later frame.
        self.reported_failure = false;
        self.pump.wake();
        if let Some(result) = self.pump.take() {
            self.publish(result, &completions);
        }
    }

    fn resolve(
        &mut self,
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
        answer: UserDecisionAnswer,
        completions: Completions,
    ) {
        completions.emit(
            usagi_tui::usecase::application::controller::AppEvent::Backend(self.daemon.resolve(
                workspace,
                decision_id,
                answer,
            )),
        );
    }
}

struct ProductionOverlayPort {
    root: PathBuf,
    sessions: preview_access::PreviewRoots,
    pr_sessions: Arc<Mutex<Vec<SessionId>>>,
    pr_pump: RefreshPump<PrObservations>,
    preview_pump: PreviewPump,
    diff_pump: DiffPump,
    artifact_opener: crate::runtime::artifact_opener::ArtifactOpener,
    browser: PlatformBrowserOpener,
    clipboard: PlatformClipboard,
}

#[cfg(test)]
mod artifact_tests;
mod decisions;
mod preview_access;

impl ProductionOverlayPort {
    fn publish_prs(&mut self, result: Result<PrObservations, String>, completions: &Completions) {
        let sessions = lock_pr_sessions(&self.pr_sessions).clone();
        for event in pr_snapshot_events(result, &sessions) {
            completions.emit(event);
        }
    }

    fn target_root(&self, target: Target) -> Result<PathBuf, FilePreviewError> {
        match target {
            Target::Root(_) => Ok(self.root.clone()),
            Target::Session(id) => preview_access::lock_roots(&self.sessions)
                .iter()
                .find(|(known, _)| *known == id)
                .map(|(_, path)| path.clone())
                .ok_or(FilePreviewError::FileUnavailable),
        }
    }

    fn publish_preview(completion: PreviewCompletion, completions: &Completions) {
        let PreviewCompletion {
            target,
            request_id,
            path,
            filter,
            result,
        } = completion;
        let event = match result {
            Ok((files, changed, lines, purposes)) => BackendEvent::PreviewLoaded {
                target,
                request_id,
                path,
                filter,
                files,
                changed,
                purposes,
                lines,
            },
            Err(error) => BackendEvent::PreviewError {
                target,
                request_id,
                path,
                filter,
                error: SafeError {
                    message: SafeMessage::new(error.message()),
                    error_id: error.error_id().to_owned(),
                },
            },
        };
        completions.emit(AppEvent::Backend(event));
    }

    fn publish_diff(completion: DiffCompletion, completions: &Completions) {
        let DiffCompletion {
            target,
            request_id,
            result,
        } = completion;
        let event = match result {
            Ok(document) => BackendEvent::DiffLoaded {
                target,
                request_id,
                document,
            },
            Err(error) => BackendEvent::DiffError {
                target,
                request_id,
                error: SafeError {
                    message: SafeMessage::new(error.message()),
                    error_id: error.error_id().to_owned(),
                },
            },
        };
        completions.emit(AppEvent::Backend(event));
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_backend_factory_effect_matrix
impl BackendOverlayPort for ProductionOverlayPort {
    fn poll(&mut self, completions: &Completions) {
        if let Some(result) = self.pr_pump.take() {
            self.publish_prs(result, completions);
        }
        if let Some(completion) = self.preview_pump.take() {
            Self::publish_preview(completion, completions);
        }
        if let Some(completion) = self.diff_pump.take() {
            Self::publish_diff(completion, completions);
        }
    }

    fn sync_pull_request_targets(&mut self, sessions: Vec<SessionId>) {
        let mut current = lock_pr_sessions(&self.pr_sessions);
        if *current != sessions {
            *current = sessions;
        }
        drop(current);
        self.pr_pump.wake();
    }

    fn sync_session_roots(&mut self, sessions: Vec<(SessionId, PathBuf)>) {
        *preview_access::lock_roots(&self.sessions) = sessions;
    }

    fn load_pull_requests(&mut self, target: Target, completions: Completions) {
        let Target::Session(session) = target else {
            completions.emit(AppEvent::Backend(BackendEvent::PullRequestsLoaded {
                target,
                revision: 0,
                prs: Vec::new(),
            }));
            return;
        };
        remember_pr_target(&self.pr_sessions, session);
        self.pr_pump.wake();
        if let Some(result) = self.pr_pump.take() {
            self.publish_prs(result, &completions);
        }
    }

    fn load_preview(
        &mut self,
        target: Target,
        request_id: RequestId,
        path: Option<String>,
        filter: PreviewFileFilter,
        completions: Completions,
    ) {
        let root = match self.target_root(target) {
            Ok(root) => root,
            Err(error) => {
                Self::publish_preview(
                    PreviewCompletion {
                        target,
                        request_id,
                        path,
                        filter,
                        result: Err(error),
                    },
                    &completions,
                );
                return;
            }
        };
        self.preview_pump
            .request(target, request_id, path, filter, root);
    }

    fn artifact_action(
        &mut self,
        action: ArtifactAction,
        target: Target,
        request_id: RequestId,
        path: String,
        filter: PreviewFileFilter,
        completions: Completions,
    ) {
        match self.target_root(target) {
            Ok(root) => {
                self.artifact_opener
                    .request(crate::runtime::artifact_opener::Request {
                        root,
                        target,
                        id: request_id,
                        path,
                        filter,
                        action,
                        completions,
                    });
            }
            Err(error) => completions.emit(AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                target,
                request_id,
                path,
                filter,
                result: Err(SafeError {
                    message: SafeMessage::new(error.message()),
                    error_id: error.error_id().into(),
                }),
            })),
        }
    }

    fn cancel_preview(&mut self) {
        self.preview_pump.cancel();
    }

    fn load_diff(
        &mut self,
        target: Target,
        request_id: RequestId,
        mode: usagi_tui::usecase::application::controller::DiffMode,
        completions: Completions,
    ) {
        let Ok(root) = self.target_root(target) else {
            Self::publish_diff(
                DiffCompletion {
                    target,
                    request_id,
                    result: Err(DiffViewerError::ScopeUnavailable),
                },
                &completions,
            );
            return;
        };
        self.diff_pump.request(target, request_id, mode, root);
    }

    fn cancel_diff(&mut self) {
        self.diff_pump.cancel();
    }

    fn open_pull_request(&mut self, url: String, completions: Completions) {
        let event = match usagi_tui::usecase::application::pr::canonical_browser_url(&url) {
            Some(url) => self.browser.open(&url).err().map(|_| {
                BackendEvent::Notice(Notice::new("Could not open the Pull Request in a browser."))
            }),
            None => Some(BackendEvent::Notice(Notice::new(
                "Cannot open an invalid PR URL.",
            ))),
        };
        if let Some(event) = event {
            completions.emit(usagi_tui::usecase::application::controller::AppEvent::Backend(event));
        }
    }

    fn copy_pull_request(&mut self, url: String, completions: Completions) {
        use usagi_tui::usecase::application::terminal_selection::ClipboardPort;
        let event = match usagi_tui::usecase::application::pr::canonical_browser_url(&url) {
            Some(url) => match self.clipboard.write_text(&url) {
                Ok(()) => BackendEvent::Notice(Notice::new("PR URL copied.")),
                Err(_) => BackendEvent::Notice(Notice::new("Could not copy the Pull Request URL.")),
            },
            None => BackendEvent::Notice(Notice::new("Cannot copy an invalid PR URL.")),
        };
        completions.emit(AppEvent::Backend(event));
    }

    fn dismiss_pull_request(&mut self, session: SessionId, url: String, completions: Completions) {
        let root = self.root.clone();
        let error_event = move || BackendEvent::PullRequestsError {
            target: Target::Session(session),
            error: SafeError {
                message: SafeMessage::new("Could not dismiss the Pull Request."),
                error_id: "pr-dismiss".to_owned(),
            },
        };
        let completions = std::sync::Arc::new(std::sync::Mutex::new(Some(completions)));
        let worker_completions = std::sync::Arc::clone(&completions);
        if std::thread::Builder::new()
            .name("usagi-pr-dismiss".to_owned())
            .spawn(move || {
                let mut lane = LaneConnection::observing_for(root);
                let event = lane
                    .request(DaemonRequest::PrDismiss {
                        payload: PrDismissRequest {
                            session_id: session,
                            url,
                        },
                    })
                    .and_then(|reply| match reply {
                        DaemonReply::Ok(value) => {
                            usagi_core::infrastructure::ipc::decode_pr_snapshot(value)
                                .map_err(|_| "invalid PR snapshot".to_owned())
                        }
                        DaemonReply::Accepted { .. } => {
                            Err("PR dismissal is unavailable".to_owned())
                        }
                    })
                    .map_or_else(
                        |_| error_event(),
                        |snapshot| BackendEvent::PullRequestsLoaded {
                            target: Target::Session(session),
                            revision: snapshot.revision,
                            prs: snapshot.entries,
                        },
                    );
                if let Ok(mut guard) = worker_completions.lock()
                    && let Some(completions) = guard.take()
                {
                    completions.emit(AppEvent::Backend(event));
                }
            })
            .is_err()
            && let Ok(mut guard) = completions.lock()
            && let Some(completions) = guard.take()
        {
            completions.emit(AppEvent::Backend(error_event()));
        }
    }
}

struct ProductionWorkspaceCommands {
    workspace: WorkspaceId,
    root: PathBuf,
    /// Repeated open/close must not start concurrent scans of the same worktrees.
    overview_worker: Option<thread::JoinHandle<()>>,
}

type OverviewFetch =
    Box<dyn FnOnce(ClientPolicy, &Path, DaemonRequest) -> Result<DaemonReply, ClientError> + Send>;

impl ProductionWorkspaceCommands {
    fn start_overview(
        &mut self,
        workspace: WorkspaceId,
        request_id: RequestId,
        completions: Completions,
        fetch: OverviewFetch,
    ) {
        let completions = Arc::new(completions);
        let started = if workspace == self.workspace
            && self
                .overview_worker
                .as_ref()
                .is_none_or(thread::JoinHandle::is_finished)
        {
            let root = self.root.clone();
            let worker = Arc::clone(&completions);
            self.overview_worker = thread::Builder::new()
                .spawn(move || {
                    // The daemon's full scan may take six seconds. Use one bounded
                    // attempt, independent of both the frame loop and list refresh.
                    let policy = ClientPolicy {
                        timeout_ms: ClientPolicy::cli().timeout_ms,
                        reconnect_attempts: 0,
                        ..ClientPolicy::tui()
                    };
                    let report = fetch(policy, &root, session_overview_request())
                        .ok()
                        .and_then(|reply| decode_session_overview(reply, workspace));
                    worker.emit(AppEvent::Backend(BackendEvent::SessionOverviewFinished {
                        workspace,
                        request_id,
                        report,
                    }));
                })
                .ok();
            self.overview_worker.is_some()
        } else {
            false
        };
        if !started {
            completions.emit(AppEvent::Backend(BackendEvent::SessionOverviewFinished {
                workspace,
                request_id,
                report: None,
            }));
        }
    }
}

struct ProductionDaemonControl {
    workspace: WorkspaceId,
    root: PathBuf,
    run: DaemonCommandRunner,
}

#[derive(Debug)]
struct DaemonCommandOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

type DaemonCommandRunner = fn(&Path, DaemonAction) -> std::io::Result<DaemonCommandOutput>;

fn daemon_control_error(action: DaemonAction, _bytes: &[u8]) -> SafeError {
    SafeError {
        message: SafeMessage::new(format!(
            "Could not {} the daemon; inspect the daemon log for details.",
            action.argument()
        )),
        error_id: format!("daemon-{}-failed", action.argument()),
    }
}

fn daemon_control_result(
    action: DaemonAction,
    output: std::io::Result<DaemonCommandOutput>,
) -> Result<Notice, SafeError> {
    let output =
        output.map_err(|error| daemon_control_error(action, error.to_string().as_bytes()))?;
    if output.success {
        return Ok(Notice::new(format!(
            "Daemon {} completed",
            action.argument()
        )));
    }
    let detail = if output.stderr.is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    Err(daemon_control_error(action, detail))
}

const DAEMON_CONTROL_POLICY: ChildPolicy = ChildPolicy {
    timeout: Duration::from_secs(30),
    terminate_grace: Duration::from_millis(250),
    output_limit: 4 * 1024 * 1024,
};

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_daemon_control_forwards_root_action_token_and_safe_result
fn run_daemon_control_command(
    root: &Path,
    action: DaemonAction,
) -> std::io::Result<DaemonCommandOutput> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .current_dir(root)
        .args(["daemon", action.argument()]);
    let output = match usagi_core::infrastructure::bounded_process::execute_command_output(
        command,
        DAEMON_CONTROL_POLICY,
    ) {
        Ok(output) => output,
        Err(error) => return Err(std::io::Error::other(error.to_string())),
    };
    Ok(DaemonCommandOutput {
        success: output.success,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

impl BackendDaemonControlPort for ProductionDaemonControl {
    fn execute(
        &mut self,
        workspace: WorkspaceId,
        action: DaemonAction,
        token: PendingToken,
        completions: Completions,
    ) {
        if workspace != self.workspace {
            completions.emit(AppEvent::Backend(BackendEvent::DaemonControlFinished {
                workspace,
                action,
                token,
                result: Err(SafeError {
                    message: SafeMessage::new("daemon target is no longer active"),
                    error_id: "daemon-target-stale".to_owned(),
                }),
            }));
            return;
        }
        let root = self.root.clone();
        let run = self.run;
        std::thread::spawn(move || {
            let result = daemon_control_result(action, run(&root, action));
            completions.emit(AppEvent::Backend(BackendEvent::DaemonControlFinished {
                workspace,
                action,
                token,
                result,
            }));
        });
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_backend_factory_effect_matrix
impl BackendWorkspaceCommandPort for ProductionWorkspaceCommands {
    fn execute(
        &mut self,
        workspace: WorkspaceId,
        command: overview::Command,
        completions: Completions,
    ) {
        let overview::Command::Clean { arguments } = command else {
            completions.emit(
                usagi_tui::usecase::application::controller::AppEvent::Backend(
                    BackendEvent::Notice(Notice::new(format!(
                        "{} is not available",
                        command.name()
                    ))),
                ),
            );
            return;
        };
        let Ok(clean) = overview::parse_clean(&arguments) else {
            completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                "invalid clean arguments",
            ))));
            return;
        };
        let expected = self.workspace;
        let root = self.root.clone();
        if workspace != expected {
            completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                "clean target is no longer active",
            ))));
            return;
        }
        std::thread::spawn(move || {
            let result = (|| -> Result<String, String> {
                let mut client = crate::runtime::daemon::policy_client_for_selected_workspace(
                    ClientPolicy::tui(),
                    &root,
                )
                .map_err(|error| format!("daemon unavailable: {error}"))?;
                let reply = client
                    .request(DaemonRequest::Session {
                        action: SessionAction::Clean,
                        operation_id: usagi_core::domain::id::OperationId::new().to_string(),
                        payload: serde_json::json!({
                            "apply": clean.apply,
                            "force": clean.force,
                        }),
                    })
                    .map_err(daemon_error_reason)?;
                let body = match reply {
                    DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
                };
                let candidates = body
                    .get("candidates")
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::len)
                    .ok_or_else(|| "daemon returned an invalid clean result".to_owned())?;
                let removed = body
                    .get("removed")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| "daemon returned an invalid clean result".to_owned())?;
                let protected = body
                    .get("protected")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| "daemon returned an invalid clean result".to_owned())?;
                Ok(if clean.apply {
                    format!("Cleaned {removed} orphan resource(s); {protected} protected")
                } else if candidates == 0 {
                    "No orphan session resources found".to_owned()
                } else {
                    format!(
                        "Found {candidates} orphan resource(s); run clean --apply to remove safe candidates"
                    )
                })
            })();
            completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
                match result {
                    Ok(summary) => summary,
                    Err(error) => {
                        ErrorLog::record(&tui_error_entry("Clean", &error));
                        format!(
                            "Clean failed: {}",
                            usagi_core::domain::presentation_text::sanitize_presentation_line(
                                &error
                            )
                        )
                    }
                },
            ))));
        });
    }

    fn load_session_overview(
        &mut self,
        workspace: WorkspaceId,
        request_id: RequestId,
        completions: Completions,
    ) {
        self.start_overview(
            workspace,
            request_id,
            completions,
            Box::new(|policy, root, request| {
                crate::runtime::daemon::policy_client_for_selected_workspace(policy, root)?
                    .request(request)
            }),
        );
    }

    fn load_restore_plan(&mut self, workspace: WorkspaceId, completions: Completions) {
        if workspace != self.workspace {
            completions.emit(AppEvent::Backend(BackendEvent::RestorePlanError {
                workspace,
                message: "restore target is no longer active".to_owned(),
            }));
            return;
        }
        let root = self.root.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let mut client = crate::runtime::daemon::policy_client_for_selected_workspace(
                    ClientPolicy::tui(),
                    &root,
                )
                .map_err(|error| {
                    ErrorLog::record(&tui_error_entry("Restore plan connect", &error.to_string()));
                    "daemon unavailable; reconnect to continue".to_owned()
                })?;
                let reply = client
                    .request(restore_plan_request(workspace))
                    .map_err(|error| {
                        let reason = daemon_error_reason(error);
                        ErrorLog::record(&tui_error_entry("Restore plan request", &reason));
                        reason
                    })?;
                let body = match reply {
                    DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
                };
                decode_restore_plan(&body, workspace).inspect_err(|reason| {
                    ErrorLog::record(&tui_error_entry("Restore plan response", reason));
                })
            })();
            match result {
                Ok(plan) => {
                    completions.emit(AppEvent::Backend(BackendEvent::RestorePlanLoaded {
                        workspace,
                        plan,
                    }));
                }
                Err(message) => {
                    completions.emit(AppEvent::Backend(BackendEvent::RestorePlanError {
                        workspace,
                        message,
                    }));
                }
            }
        });
    }

    fn execute_restore_item(
        &mut self,
        workspace: WorkspaceId,
        continuation: usagi_core::domain::restore_plan::RestoreContinuationRef,
        target: usagi_core::domain::restore_plan::RestoreResumeTarget,
        operation_id: usagi_core::domain::id::OperationId,
        completions: Completions,
    ) {
        if workspace != self.workspace {
            completions.emit(AppEvent::Backend(BackendEvent::RestoreItemCompleted {
                workspace,
                continuation,
                operation_id,
                result: Err("restore target is no longer active".to_owned()),
            }));
            return;
        }
        let root = self.root.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let mut client = crate::runtime::daemon::policy_client_for_selected_workspace(
                    ClientPolicy::pane_launch(),
                    &root,
                )
                .map_err(|error| {
                    ErrorLog::record(&tui_error_entry("Restore item connect", &error.to_string()));
                    "daemon unavailable; reconnect to continue".to_owned()
                })?;
                match target {
                    usagi_core::domain::restore_plan::RestoreResumeTarget::Agent(agent_target) => {
                        let reply = client
                            .request(exact_agent_resume_request(operation_id, agent_target))
                            .map_err(|error| {
                                let reason = daemon_error_reason(error);
                                ErrorLog::record(&tui_error_entry(
                                    "Restore item Agent resume",
                                    &reason,
                                ));
                                reason
                            })?;
                        let body = match reply {
                            DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
                        };
                        decode_exact_agent_resume(&body)
                            .map(|_| ())
                            .inspect_err(|reason| {
                                ErrorLog::record(&tui_error_entry(
                                    "Restore item Agent response",
                                    reason,
                                ));
                            })
                    }
                    usagi_core::domain::restore_plan::RestoreResumeTarget::Terminal(
                        terminal_target,
                    ) => {
                        let reply = client
                            .request(resume_terminal_request(
                                operation_id,
                                terminal_target,
                                Geometry { cols: 80, rows: 24 },
                            ))
                            .map_err(|error| {
                                let reason = daemon_error_reason(error);
                                ErrorLog::record(&tui_error_entry(
                                    "Restore item terminal resume",
                                    &reason,
                                ));
                                reason
                            })?;
                        let body = match reply {
                            DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
                        };
                        decode_resume_terminal(&body, operation_id)
                            .map(|_| ())
                            .inspect_err(|reason| {
                                ErrorLog::record(&tui_error_entry(
                                    "Restore item terminal response",
                                    reason,
                                ));
                            })
                    }
                }
            })();
            completions.emit(AppEvent::Backend(BackendEvent::RestoreItemCompleted {
                workspace,
                continuation,
                operation_id,
                result,
            }));
        });
    }
}

struct ProductionBackendFactory {
    helper_reaper: PlatformChildReaper,
    garden_reduced_motion: bool,
    workspace_memory: BTreeMap<PathBuf, PathBuf>,
}

/// Filesystem adapter for the inline session-create collision hint.
struct FsSessionWorktreeScanPort;

/// Production adapter for create-session role and Git-ref discovery.
struct ProductionSessionCatalogPort {
    data_home: PathBuf,
}

/// Process-only adapter created for one detached branch-discovery worker.
/// It owns no workspace-resident connection or other teardown-sensitive state.
struct ProductionSessionBranchCatalogPort;

impl SessionBranchCatalogPort for ProductionSessionBranchCatalogPort {
    fn branches(&self, workspace: &Path, configured_default: Option<&str>) -> SessionBranchCatalog {
        discover_branch_catalog(workspace, configured_default)
    }
}

impl SessionCatalogPort for ProductionSessionCatalogPort {
    fn roles(&self, workspace: &Path) -> SessionRoleCatalog {
        usagi_core::infrastructure::role_catalog::load_effective(&self.data_home, workspace)
            .ok()
            .map_or_default(project_session_role_catalog)
    }

    fn branches(&self, workspace: &Path, configured_default: Option<&str>) -> SessionBranchCatalog {
        discover_branch_catalog(workspace, configured_default)
    }

    fn branch_worker(&self) -> Box<dyn SessionBranchCatalogPort> {
        Box::new(ProductionSessionBranchCatalogPort)
    }
}

const BRANCH_DISCOVERY_POLICY: ChildPolicy = ChildPolicy {
    timeout: Duration::from_secs(5),
    terminate_grace: Duration::from_millis(100),
    output_limit: 4 * 1024 * 1024,
};

fn discover_branch_catalog(
    workspace: &Path,
    configured_default: Option<&str>,
) -> SessionBranchCatalog {
    let mut refs_command = usagi_core::infrastructure::git::confined_git_command(workspace);
    refs_command.args([
        "for-each-ref",
        "--format=%(refname) %(symref)",
        "refs/heads",
        "refs/remotes",
    ]);
    let refs = usagi_core::infrastructure::bounded_process::execute_command_output(
        refs_command,
        BRANCH_DISCOVERY_POLICY,
    );
    let refs = match refs {
        Ok(output) if output.success => String::from_utf8_lossy(&output.stdout).into_owned(),
        Ok(_) | Err(_) => return SessionBranchCatalog::default(),
    };
    let mut catalog = project_branch_catalog(&refs, None, configured_default);
    if catalog.default.is_some() {
        return catalog;
    }
    let mut head_command = usagi_core::infrastructure::git::confined_git_command(workspace);
    head_command.args(["symbolic-ref", "--quiet", "HEAD"]);
    let symbolic_head = usagi_core::infrastructure::bounded_process::execute_command_output(
        head_command,
        BRANCH_DISCOVERY_POLICY,
    )
    .ok()
    .filter(|output| output.success)
    .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
    catalog.default = project_branch_default(&catalog.branches, symbolic_head.as_deref());
    catalog
}

fn child_directory_names(parent: &Path) -> std::io::Result<Vec<String>> {
    let mut names = std::fs::read_dir(parent)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(std::fs::FileType::is_dir)
                .and_then(|_| entry.file_name().into_string().ok())
        })
        .collect::<Vec<_>>();
    names.sort();
    Ok(names)
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_backend_factory_effect_matrix
impl SessionWorktreeScanPort for FsSessionWorktreeScanPort {
    fn scan(&mut self, workspace: &Path) -> Vec<String> {
        let sessions = workspace.join(".usagi").join("sessions");
        child_directory_names(&sessions).unwrap_or_default()
    }
}

impl Default for ProductionBackendFactory {
    fn default() -> Self {
        Self {
            helper_reaper: PlatformChildReaper::default(),
            garden_reduced_motion: reduced_motion_from_environment(
                std::env::var_os("USAGI_REDUCE_MOTION").as_deref(),
            ),
            workspace_memory: BTreeMap::new(),
        }
    }
}

impl ProductionBackendFactory {
    fn build_knowledge_search(&self, root: &Path) -> super::knowledge_search::KnowledgeSearch {
        match self.workspace_memory.get(root) {
            Some(primary) => super::knowledge_search::KnowledgeSearch::with_fallback(primary, root),
            None => super::knowledge_search::KnowledgeSearch::new(root),
        }
    }

    fn build_overlay_port(
        &self,
        snapshot: &WorkspaceSnapshot,
        sessions: preview_access::PreviewRoots,
    ) -> ProductionOverlayPort {
        let pr_sessions = Arc::new(Mutex::new(snapshot.session_ids.clone()));
        let pr_pump = spawn_pr_pump(snapshot.workspace.path.clone(), Arc::clone(&pr_sessions));
        ProductionOverlayPort {
            root: snapshot.workspace.path.clone(),
            sessions: Arc::clone(&sessions),
            pr_sessions,
            pr_pump,
            preview_pump: PreviewPump::spawn(
                load_preview,
                Box::new(preview_access::PreviewAccess::new(
                    snapshot.workspace_id,
                    snapshot.workspace.path.clone(),
                    Arc::clone(&sessions),
                )),
            ),
            diff_pump: DiffPump::spawn(
                Box::new(load_diff),
                Box::new(preview_access::PreviewAccess::new(
                    snapshot.workspace_id,
                    snapshot.workspace.path.clone(),
                    Arc::clone(&sessions),
                )),
            ),
            artifact_opener: crate::runtime::artifact_opener::ArtifactOpener::spawn(
                Box::new(
                    crate::runtime::artifact_viewer::PlatformArtifactViewer::new(
                        self.helper_reaper.clone(),
                    ),
                ),
                Box::new(preview_access::PreviewAccess::new(
                    snapshot.workspace_id,
                    snapshot.workspace.path.clone(),
                    sessions,
                )),
            ),
            browser: PlatformBrowserOpener {
                reaper: self.helper_reaper.clone(),
            },
            clipboard: PlatformClipboard,
        }
    }
}

fn reduced_motion_from_environment(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

fn project_backend_session_roots(snapshot: &WorkspaceSnapshot) -> Vec<(SessionId, PathBuf)> {
    snapshot
        .session_ids
        .iter()
        .zip(&snapshot.state.sessions)
        .map(|(id, record)| (*id, record.root.clone()))
        .collect()
}

fn prompt_snippets_for_data_dir(
    data_home: Option<&Path>,
    root: &Path,
) -> Box<dyn usagi_tui::usecase::application::snippets::PromptSnippetPort> {
    match data_home {
        Some(data_home) => Box::new(super::snippets::FsPromptSnippets::new(data_home, root)),
        None => Box::new(usagi_tui::usecase::application::snippets::UnavailablePromptSnippets),
    }
}

impl ControllerBackendFactory for ProductionBackendFactory {
    fn unified_search(
        &self,
        root: &Path,
    ) -> Box<dyn usagi_tui::usecase::application::unified_search::UnifiedSearchPort> {
        Box::new(super::unified_search::UnifiedSearch::with_knowledge(
            self.build_knowledge_search(root),
            Box::new(DaemonGardenInventoryPort),
        ))
    }
    fn knowledge_search(
        &self,
        root: &Path,
    ) -> Box<dyn usagi_tui::usecase::application::knowledge_search::KnowledgeSearchPort> {
        Box::new(self.build_knowledge_search(root))
    }

    fn prompt_snippets(
        &self,
        root: &Path,
    ) -> Box<dyn usagi_tui::usecase::application::snippets::PromptSnippetPort> {
        prompt_snippets_for_data_dir(
            usagi_core::infrastructure::paths::data_dir()
                .ok()
                .as_deref(),
            root,
        )
    }

    fn client_build(&self) -> Option<usagi_core::infrastructure::ipc::BuildIdentity> {
        Some(crate::runtime::daemon::current_build())
    }

    fn garden_reduced_motion(&self) -> bool {
        self.garden_reduced_motion
    }

    fn create(
        &mut self,
        snapshot: &WorkspaceSnapshot,
        host: ControllerHost,
    ) -> ControllerBackendComposition {
        let sessions = Arc::new(Mutex::new(project_backend_session_roots(snapshot)));
        let data_dir = usagi_core::infrastructure::paths::data_dir()
            .expect("workspace launch already resolved the daemon data directory");
        let memory_dir = data_dir
            .join("agent-memory")
            .join(snapshot.workspace_id.to_string());
        self.workspace_memory
            .insert(snapshot.workspace.path.clone(), memory_dir);
        let store = RepoEnvironmentStore::new(
            &snapshot.workspace.path,
            SettingsEnvironmentStore::new(data_dir.clone(), &snapshot.workspace.path),
            data_dir.clone(),
        );
        let mut backend = DaemonBackend::new(
            Box::new(host.clone()),
            Box::new(host),
            Box::new(store),
            Box::new(ProductionWorkspaceCommands {
                workspace: snapshot.workspace_id,
                root: snapshot.workspace.path.clone(),
                overview_worker: None,
            }),
        )
        .with_daemon_control(Box::new(ProductionDaemonControl {
            workspace: snapshot.workspace_id,
            root: snapshot.workspace.path.clone(),
            run: run_daemon_control_command,
        }))
        .with_decisions(Box::new(ProductionDecisionPort {
            daemon: DaemonDecisionCommandPort,
            workspace: snapshot.workspace_id,
            pump: spawn_decision_pump(snapshot.workspace.path.clone()),
            reported_failure: false,
        }))
        .with_overlay(Box::new(self.build_overlay_port(snapshot, sessions)));
        backend
            .dispatch(usagi_tui::usecase::application::controller::Effect::LoadSessionPreferences);
        let (restore_connection, restore_publisher) =
            DaemonRestoreConnectionPort::channel(data_dir.clone());
        ControllerBackendComposition {
            backend,
            session_catalogs: Box::new(ProductionSessionCatalogPort {
                data_home: data_dir,
            }),
            session_commands: Box::new(DaemonSessionCommandPort),
            // The resident session-inventory lane. It is a separate client from
            // `session_commands` on purpose: a user-initiated create/remove and
            // the background observation must not queue behind each other.
            session_refresh: Box::new(DaemonSessionRefreshPort {
                pump: spawn_session_refresh_pump(snapshot.workspace.clone()),
            }),
            agent_commands: Box::new(
                DaemonAgentCommandPort::new(spawn_poll_pump())
                    .with_inventory_pump(spawn_inventory_pump()),
            ),
            // Dedicated launch/restore clients never attach to live terminal
            // streams, so omit the foreground poll pump instead of spawning two
            // permanently idle 250ms worker threads per workspace.
            pane_launch_commands: Box::new(SerializedPaneLaunchPort::new(Box::new(
                DaemonAgentCommandPort::without_poll_pump(),
            ))),
            restore_commands: Box::new(
                DaemonAgentCommandPort::without_poll_pump()
                    .with_restore_connection(restore_publisher),
            ),
            restore_connection: Box::new(restore_connection),
            garden_inventory: Box::new(DaemonGardenInventoryPort),
            agent_tab_intents: Box::new(UserAgentTabIntentPort::new()),
            external_terminal: Box::new(PlatformExternalTerminalPort {
                reaper: self.helper_reaper.clone(),
            }),
            metrics: Box::new(DaemonMetricsPort::new()),
            browser: Box::new(PlatformBrowserOpener {
                reaper: self.helper_reaper.clone(),
            }),
            // Off the frame budget: the inline create form is the only reader,
            // so the scan runs only while that form owns input (#554).
            session_worktrees: Box::new(FsSessionWorktreeScanPort),
        }
    }
}

/// Home's resident session-inventory lane.
///
/// It replaces the per-tick `SessionCommand::List` worker: that spawned one OS
/// thread and one bootstrapped daemon connection for every completed round, at
/// the frame tick's cadence (#551). This port owns neither policy nor IO — the
/// [`RefreshPump`] owns the cadence and the connection, and the frame loop only
/// wakes and drains.
struct DaemonSessionRefreshPort {
    pump: RefreshPump<SessionCommandResult>,
}

#[coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=refresh_pump_lane_contract
impl SessionRefreshPort for DaemonSessionRefreshPort {
    fn wake(&mut self) {
        self.pump.wake();
    }

    fn take(&mut self) -> Option<Result<SessionCommandResult, String>> {
        self.pump.take()
    }
}

struct SessionSidebarObservation {
    session: SessionId,
    git_diff: Option<GitDiff>,
    artifact_count: ArtifactCount,
}

/// Single reusable worker thread that polls per-session Git diff and artifact
/// counts on demand, avoiding per-second OS thread spawning and stopping
/// promptly when the workspace metrics port is dropped.
struct SidebarGitWorker {
    requests: Option<mpsc::SyncSender<Vec<(SessionId, PathBuf)>>>,
    responses: mpsc::Receiver<Option<SessionSidebarObservation>>,
    cancelled: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    in_flight: bool,
}

type SidebarObserveFn = Box<dyn Fn(SessionId, &Path) -> SessionSidebarObservation + Send>;

impl SidebarGitWorker {
    fn spawn_with(observe: SidebarObserveFn) -> Self {
        let (req_tx, req_rx) = mpsc::sync_channel::<Vec<(SessionId, PathBuf)>>(1);
        let (resp_tx, resp_rx) = mpsc::channel::<Option<SessionSidebarObservation>>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker = thread::Builder::new()
            .name("usagi-sidebar-git".into())
            .spawn(move || {
                while let Ok(sessions) = req_rx.recv() {
                    for (id, path) in sessions {
                        if worker_cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        let _ = resp_tx.send(Some(observe(id, &path)));
                    }
                    let _ = resp_tx.send(None);
                }
            })
            .ok();
        Self {
            requests: Some(req_tx),
            responses: resp_rx,
            cancelled,
            worker,
            in_flight: false,
        }
    }

    fn drain(&mut self) -> Vec<SessionSidebarObservation> {
        let mut out = Vec::new();
        loop {
            match self.responses.try_recv() {
                Ok(Some(observation)) => out.push(observation),
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.in_flight = false;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        out
    }

    fn request_if_idle(&mut self, sessions: &[(SessionId, PathBuf)]) -> bool {
        if self.in_flight || sessions.is_empty() {
            return false;
        }
        self.in_flight = self
            .requests
            .as_ref()
            .is_some_and(|tx| tx.try_send(sessions.to_vec()).is_ok());
        self.in_flight
    }
}

impl Drop for SidebarGitWorker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.requests = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The mascot's metrics and the sidebar's Git and artifact observations.
///
/// `latest` used to sample the daemon inline behind a one-second cache, but that
/// one sample per second still opened a fresh bootstrapped connection **on the
/// render thread** (#551). The sampling rate is unchanged; the request now
/// belongs to a resident lane and `poll_updates` drains cached observations.
/// Git diffs reuse a single lazily started worker thread instead of spawning
/// a fresh OS thread every second.
struct DaemonMetricsPort {
    metrics: RefreshPump<Option<DaemonMetrics>>,
    latest: Option<DaemonMetrics>,
    git_diffs: BTreeMap<usagi_core::domain::id::SessionId, GitDiff>,
    artifact_counts: BTreeMap<SessionId, ArtifactCount>,
    git_sessions: Vec<(usagi_core::domain::id::SessionId, PathBuf)>,
    git_worker: Option<SidebarGitWorker>,
    last_git_refresh: Option<Instant>,
}

impl DaemonMetricsPort {
    // Composition-only adapter: it spawns the real daemon lane and uses the
    // monotonic clock. The application `MetricsPort` is covered with fakes.
    #[coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=production_metrics_projection_contract
    fn new() -> Self {
        Self {
            metrics: spawn_metrics_pump(),
            latest: None,
            git_diffs: BTreeMap::new(),
            artifact_counts: BTreeMap::new(),
            git_sessions: Vec::new(),
            git_worker: None,
            last_git_refresh: None,
        }
    }
}
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_metrics_projection_contract
impl MetricsPort for DaemonMetricsPort {
    fn poll_updates(
        &mut self,
        sessions: Option<&[(usagi_core::domain::id::SessionId, PathBuf)]>,
    ) -> Vec<MetricsUpdate> {
        let mut updates = Vec::new();
        // The first frame that wants a sample starts the lane; a composition
        // nobody draws never reaches the daemon.
        self.metrics.activate();
        // A failed observation keeps the previous sample rather than blanking
        // the mascot: the lane's backoff already reports the outage rate, and a
        // momentary daemon hiccup should not flicker the frame.
        if let Some(Ok(sample)) = self.metrics.take()
            && self.latest != sample
        {
            self.latest.clone_from(&sample);
            updates.push(MetricsUpdate::Metrics(sample));
        }
        let mut git_changed = false;
        let mut artifacts_changed = false;
        if let Some(sessions) = sessions {
            self.git_sessions = sessions.to_vec();
            let active_ids = sessions.iter().map(|(id, _)| *id).collect::<HashSet<_>>();
            let before = self.git_diffs.len();
            self.git_diffs.retain(|id, _| active_ids.contains(id));
            git_changed |= self.git_diffs.len() != before;
            let before = self.artifact_counts.len();
            self.artifact_counts.retain(|id, _| active_ids.contains(id));
            artifacts_changed |= self.artifact_counts.len() != before;
        }
        if let Some(worker) = &mut self.git_worker {
            for observation in worker.drain() {
                let id = observation.session;
                if !self.git_sessions.iter().any(|(active, _)| *active == id) {
                    continue;
                }
                if let Some(status) = observation.git_diff {
                    git_changed |= self.git_diffs.get(&id) != Some(&status);
                    self.git_diffs.insert(id, status);
                }
                artifacts_changed |=
                    self.artifact_counts.get(&id) != Some(&observation.artifact_count);
                self.artifact_counts.insert(id, observation.artifact_count);
            }
        }
        if self
            .last_git_refresh
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(1))
            && !self.git_sessions.is_empty()
        {
            let worker = self.git_worker.get_or_insert_with(|| {
                SidebarGitWorker::spawn_with(Box::new(|id, path| {
                    let runner = SystemGit;
                    let artifact_count = usagi_core::infrastructure::artifacts::presented_files(
                        &path.join(usagi_core::infrastructure::artifacts::ARTIFACTS_DIR),
                    )
                    .map_or(ArtifactCount::Unavailable, |files| {
                        ArtifactCount::Ready(files.len())
                    });
                    let git_diff =
                        diff_status(&runner, path)
                            .ok()
                            .flatten()
                            .map(|status| GitDiff {
                                base: status.base,
                                ahead: status.ahead,
                                behind: status.behind,
                                added: status.added,
                                removed: status.removed,
                            });
                    SessionSidebarObservation {
                        session: id,
                        git_diff,
                        artifact_count,
                    }
                }))
            });
            if worker.request_if_idle(&self.git_sessions) {
                self.last_git_refresh = Some(Instant::now());
            }
        }
        if git_changed {
            updates.push(MetricsUpdate::GitDiffs(self.git_diffs.clone()));
        }
        if artifacts_changed {
            updates.push(MetricsUpdate::ArtifactCounts(self.artifact_counts.clone()));
        }
        updates
    }
}

/// Root composition adapter for the only Agent launch authority: the daemon.
///
/// Terminal streaming keeps one persistent daemon connection for its lifetime:
/// the daemon fences a terminal subscription (and therefore input/detach) to the
/// connection that attached it, so attach, poll and input must share it.
/// Native-terminal launcher kept independent from daemon terminal streaming.
///
/// `terminal new` must remain available while an embedded terminal's daemon
/// port is owned by a launch worker.
struct PlatformExternalTerminalPort {
    reaper: PlatformChildReaper,
}

impl ExternalTerminalPort for PlatformExternalTerminalPort {
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=presentation::tests::external_terminal_launch_does_not_require_agent_port
    fn open(&mut self, directory: &Path) -> Result<(), String> {
        let directory = directory.to_string_lossy().into_owned();
        let argv = if cfg!(target_os = "macos") {
            vec!["open", "-a", "Terminal", &directory]
        } else if cfg!(target_os = "windows") {
            vec!["wt", "-d", &directory]
        } else if cfg!(unix) {
            vec!["x-terminal-emulator", "--working-directory", &directory]
        } else {
            return Err(
                "opening an external terminal is not supported on this platform".to_owned(),
            );
        };
        let (command, arguments) = argv
            .split_first()
            .expect("external terminal command is never empty");
        let mut command = Command::new(command);
        command
            .args(arguments)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        self.reaper
            .spawn(&mut command)
            .map_err(|error| format!("failed to open external terminal: {error}"))
    }
}

struct DaemonRestoreConnectionPort {
    epochs: mpsc::Receiver<u64>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone)]
struct DaemonRestoreConnectionPublisher {
    epochs: mpsc::SyncSender<u64>,
    next_epoch: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    data_dir: PathBuf,
}

impl DaemonRestoreConnectionPort {
    fn channel(data_dir: PathBuf) -> (Self, DaemonRestoreConnectionPublisher) {
        let (sender, epochs) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        (
            Self {
                epochs,
                cancelled: Arc::clone(&cancelled),
            },
            DaemonRestoreConnectionPublisher {
                epochs: sender,
                next_epoch: Arc::new(AtomicU64::new(0)),
                cancelled,
                data_dir,
            },
        )
    }
}

impl RestoreConnectionPort for DaemonRestoreConnectionPort {
    fn take_reconnected_epoch(&mut self) -> Option<u64> {
        self.epochs.try_iter().max()
    }
}

impl Drop for DaemonRestoreConnectionPort {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl DaemonRestoreConnectionPublisher {
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=passive_restore_socket_eof_emits_one_reconnect_epoch_and_drop_cancels_watchers
    fn watch(&self, stream: std::os::unix::net::UnixStream) -> Arc<AtomicBool> {
        let connection_cancelled = Arc::new(AtomicBool::new(false));
        let local_cancelled = Arc::clone(&connection_cancelled);
        let publisher = self.clone();
        thread::spawn(move || {
            while !publisher.cancelled.load(Ordering::Acquire)
                && !local_cancelled.load(Ordering::Acquire)
                && !unix_stream_closed(&stream)
            {
                thread::sleep(Duration::from_millis(50));
            }
            if publisher.cancelled.load(Ordering::Acquire)
                || local_cancelled.load(Ordering::Acquire)
            {
                return;
            }
            drop(stream);
            while !publisher.cancelled.load(Ordering::Acquire)
                && !local_cancelled.load(Ordering::Acquire)
            {
                if crate::runtime::daemon::current_daemon_is_reachable(&publisher.data_dir) {
                    let epoch = publisher.next_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                    match publisher.epochs.try_send(epoch) {
                        Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => return,
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
        connection_cancelled
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=passive_restore_socket_eof_emits_one_reconnect_epoch_and_drop_cancels_watchers
fn unix_stream_closed(stream: &std::os::unix::net::UnixStream) -> bool {
    let mut byte = 0_u8;
    // SAFETY: `byte` is valid writable storage for one byte and `stream` owns
    // a live descriptor for the duration of this non-consuming MSG_PEEK call.
    let received = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if received == 0 {
        return true;
    }
    if received > 0 {
        return false;
    }
    let error = std::io::Error::last_os_error();
    !matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
    )
}

struct DaemonAgentCommandPort {
    /// The attach/input lanes, one per owner generation.
    ///
    /// Each lane is deadline-armed like every other lane
    /// ([`crate::runtime::daemon::LaneClient`]) and re-armed per request with
    /// [`TerminalLaneBudget`], so a daemon that stops answering costs the render
    /// thread one action budget instead of freezing the UI.
    ///
    /// The key is the owner named by `TerminalRef.daemon_generation`, so a
    /// terminal is only ever addressed on the connection of the generation that
    /// actually holds its PTY ([4. IPC の owner generation
    /// routing](../../document/04-ipc.md#owner-generation-routing)). Until a
    /// rollover can publish a second generation this map holds exactly one
    /// entry, the active one, which is the single shared lane it has always
    /// been.
    terminals: BTreeMap<usagi_core::domain::id::DaemonGeneration, LaneClient>,
    /// Dedicated connections for the stateless actions — `Resize` and the scope
    /// `Inventory` fan-out — carrying a per-request read deadline, one per
    /// generation they address. Kept separate from `terminals` so a timed-out
    /// read only drops this lane and never disturbs the attach/input
    /// connection's subscription or exactly-once ledger. (`Resume` polling runs
    /// on the background `pump` instead of any render-thread connection.)
    ///
    /// Nothing on these lanes is connection state, which is what lets a
    /// generation that stops answering a scope query be dropped here without
    /// touching any pane's attachment.
    polls: BTreeMap<usagi_core::domain::id::DaemonGeneration, LaneClient>,
    /// Foreground poll pump, present only on the resident stream port of a
    /// workspace. Launch and restore clients never attach to live terminal
    /// streams, so they leave it `None` instead of spawning idle threads.
    pump: Option<TerminalPollPump>,
    /// Background scope-inventory pump, present only on the resident stream port
    /// of a workspace. It observes the exit metadata of **detached** background
    /// tabs through per-scope `Inventory` requests on its own thread and
    /// connection; the launch and restore ports watch nothing, so they leave it
    /// unset rather than spawning an idle thread.
    inventory: Option<TerminalInventoryPump>,
    /// Client-local incarnation of the `terminals` lane set.
    ///
    /// Every subscription this port issues carries the epoch it was taken on.
    /// Dropping the lanes advances the epoch, which is what invalidates all
    /// of the panes' subscriptions at once: the daemon released those
    /// attachments with the connection, so each session must attach again before
    /// its next `Input`. The epoch advances at the drop rather than at the next
    /// open so a subscription is never mistaken for current while the connection
    /// that owned it is already gone.
    ///
    /// It counts the whole set rather than one generation. Over-invalidating
    /// costs a re-attach; under-invalidating would let a subscription taken on a
    /// closed connection fence an input the daemon has already forgotten. With
    /// one published generation the two are the same thing.
    terminal_epoch: u64,
    /// The subscription each attached terminal is currently fenced by, so a
    /// superseded subscription's release cannot revoke the attachment — or the
    /// pump registration — that replaced it.
    attachments: Vec<(usagi_core::domain::id::TerminalRef, TerminalSubscription)>,
    restore_connection: Option<DaemonRestoreConnectionPublisher>,
    terminal_watch_cancelled: Option<Arc<AtomicBool>>,
}

struct UserAgentTabIntentPort {
    store: Option<FileAgentTabIntentStore>,
}

impl UserAgentTabIntentPort {
    fn new() -> Self {
        Self {
            store: FileAgentTabIntentStore::open_default().ok(),
        }
    }
}

impl AgentTabIntentPort for UserAgentTabIntentPort {
    fn load(&mut self, workspace: WorkspaceId) -> Result<AgentTabIntent, AgentTabIntentError> {
        self.store
            .as_mut()
            .ok_or(AgentTabIntentError::Unavailable)?
            .load(workspace)
    }

    fn mutate(
        &mut self,
        workspace: WorkspaceId,
        expected_revision: u64,
        mutation: AgentTabIntentMutation,
    ) -> Result<AgentTabIntentPortCommit, AgentTabIntentError> {
        self.store
            .as_mut()
            .ok_or(AgentTabIntentError::Unavailable)?
            .mutate(workspace, expected_revision, mutation)
    }
}

impl DaemonAgentCommandPort {
    fn new(pump: TerminalPollPump) -> Self {
        Self::with_optional_pump(Some(pump))
    }

    fn without_poll_pump() -> Self {
        Self::with_optional_pump(None)
    }

    fn with_optional_pump(pump: Option<TerminalPollPump>) -> Self {
        Self {
            terminals: BTreeMap::new(),
            polls: BTreeMap::new(),
            pump,
            inventory: None,
            terminal_epoch: 1,
            attachments: Vec::new(),
            restore_connection: None,
            terminal_watch_cancelled: None,
        }
    }

    /// Binds the background scope-inventory lane. Only the workspace's resident
    /// stream port takes one; every other client of this adapter watches no
    /// background tab.
    fn with_inventory_pump(mut self, inventory: TerminalInventoryPump) -> Self {
        self.inventory = Some(inventory);
        self
    }

    fn with_restore_connection(mut self, publisher: DaemonRestoreConnectionPublisher) -> Self {
        self.restore_connection = Some(publisher);
        self
    }

    /// Returns the persistent terminal connection of one owner generation,
    /// opening it on first use.
    ///
    /// An already open lane is returned without resolving anything: the map key
    /// *is* the owner, so a per-request generation-registry read never happens.
    /// Only opening a lane resolves the owner's endpoint, and that resolution is
    /// fail closed — an owner the daemon-written records do not name is a typed
    /// `stale_target` here rather than a connection to the active generation
    /// ([4. IPC](../../document/04-ipc.md#owner-generation-routing)).
    ///
    /// Opening the active generation's lane may have to bootstrap (and
    /// cold-start) a daemon, so the connection is established under the surface
    /// policy budget; each request then re-arms the lane with its own, far
    /// smaller [`TerminalLaneBudget`].
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
    fn terminal_client(
        &mut self,
        owner: usagi_core::domain::id::DaemonGeneration,
    ) -> Result<&mut LaneClient, TerminalError> {
        if !self.terminals.contains_key(&owner) {
            let lane = crate::runtime::daemon::owner_client(
                ClientPolicy::tui(),
                owner,
                TerminalLaneBudget::CONNECT_MS,
            )
            .map_err(|error| map_terminal_error(&error))?;
            // The restore watcher observes the *active* generation's lane: it
            // exists to notice that the daemon serving this workspace went away.
            // A draining generation is expected to go away, so its EOF is not
            // the loss of a restore connection.
            if lane.is_active() {
                if let Some(cancelled) = self.terminal_watch_cancelled.take() {
                    cancelled.store(true, Ordering::Release);
                }
                if let Some(publisher) = &self.restore_connection
                    && let Ok(stream) =
                        crate::runtime::daemon::lane_socket(&lane.client).try_clone()
                {
                    self.terminal_watch_cancelled = Some(publisher.watch(stream));
                }
            }
            self.terminals.insert(owner, lane.client);
        }
        Ok(self
            .terminals
            .get_mut(&owner)
            .expect("terminal client was just set"))
    }

    /// Returns the terminal lane with a fresh end-to-end budget armed for one
    /// `action`. Arming happens per request rather than per connection because
    /// the lane is persistent: it owns every pane's attachment and the
    /// exactly-once input ledger, so it is never silently replaced the way a
    /// reconnecting per-request client would be.
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=an_unanswered_input_returns_within_the_lane_budget_and_advances_the_epoch
    fn armed_terminal_client(
        &mut self,
        owner: usagi_core::domain::id::DaemonGeneration,
        action: TerminalAction,
    ) -> Result<&mut LaneClient, TerminalError> {
        let client = self.terminal_client(owner)?;
        crate::runtime::daemon::rearm_lane(client, TerminalLaneBudget::for_action(action));
        Ok(client)
    }

    /// Whether the daemon generation that owns `terminal` keeps the durable
    /// input operation ledger.
    ///
    /// The capability is the truth source, so a daemon that does not advertise it
    /// is treated as legacy even if it would accept the field: this client then
    /// neither issues an operation identity nor claims a lost acknowledgement is
    /// resolvable (#519). It is asked of the owner's own connection because two
    /// generations are two builds: the one holding this PTY is the only one whose
    /// ledger could answer for it.
    fn terminal_input_is_durable(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
    ) -> Result<bool, TerminalError> {
        Ok(self
            .terminal_client(terminal.daemon_generation)?
            .terminal_input_replay_mode()
            == TerminalInputReplayMode::DurableOperation)
    }

    /// Sends one owner-addressed terminal request over that owner's persistent
    /// connection and returns its success body.
    ///
    /// The destination comes from the typed payload, not from the action: it is
    /// the `TerminalRef` the request carries that names the generation holding
    /// the PTY ([`route_terminal_request`]). Work with no such reference does not
    /// belong on this lane — control work is the active generation's through the
    /// per-request client, and a scope query has more than one answer
    /// ([`Self::merged_inventory`]).
    ///
    /// Only a **transport** failure drops the connection: the stream's position
    /// is then unknown, so it cannot be reused. That now includes an exceeded
    /// [`TerminalLaneBudget`], which is exactly the same condition — a socket
    /// that may hold a partial frame. A fully received protocol error means the
    /// daemon answered on a healthy socket — that request is finished, and one
    /// pane's `resync_required` / `stale_target` must not revoke the attachments
    /// every other pane holds on the same connection.
    ///
    /// [`route_terminal_request`]: usagi_core::infrastructure::owner_routing::route_terminal_request
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
    fn terminal_request(
        &mut self,
        action: TerminalAction,
        request: TerminalRequest,
    ) -> Result<serde_json::Value, TerminalError> {
        let owner = owner_of_terminal_request(&request)?;
        self.terminal_request_to(owner, action, request)
    }

    /// Sends one request to a named generation's persistent connection.
    ///
    /// The owner is explicit here because a scope query does not carry one: it is
    /// asked of each generation in turn, and each answer speaks only for that
    /// generation ([`Self::merged_inventory`]). Everything else derives it from
    /// the payload through [`Self::terminal_request`].
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
    fn terminal_request_to(
        &mut self,
        owner: usagi_core::domain::id::DaemonGeneration,
        action: TerminalAction,
        request: TerminalRequest,
    ) -> Result<serde_json::Value, TerminalError> {
        let payload = serde_json::to_value(request).expect("terminal request is serializable");
        let reply = {
            let client = self.armed_terminal_client(owner, action)?;
            client.request(DaemonRequest::Terminal { action, payload })
        };
        match reply {
            Ok(DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) => Ok(body),
            Err(error) => {
                if error.is_transport_failure() {
                    self.reset_terminal();
                }
                Err(map_terminal_error(&error))
            }
        }
    }

    /// Drops every owner lane and advances the epoch, invalidating every
    /// subscription taken on them. The daemon releases those attachments when the
    /// connection closes, so each session attaches freshly instead of fencing
    /// its next input with an attachment that no longer exists.
    ///
    /// The routing snapshot is deliberately *not* marked stale here. Dropping a
    /// lane says nothing about which generations exist; what does say something
    /// is the attempt to open the next one, and
    /// [`owner_client`](crate::runtime::daemon::owner_client) re-reads the
    /// records there — when the endpoint it resolved cannot be reached, or when
    /// the peer names a different generation than the one that was asked for.
    fn reset_terminal(&mut self) {
        if let Some(cancelled) = self.terminal_watch_cancelled.take() {
            cancelled.store(true, Ordering::Release);
        }
        self.terminals.clear();
        self.terminal_epoch = self
            .terminal_epoch
            .checked_add(1)
            .expect("terminal connection epoch exhausted");
    }

    /// Appends one line per degraded observation lane to the daily error log.
    /// Both lanes run off the render thread, so their failures never reach the
    /// UI; this is what makes a stalled pane inspectable afterwards.
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=terminal_pump_unit_contract
    fn record_lane_degradation(&self) {
        let inventory = self
            .inventory
            .as_ref()
            .and_then(|inventory| inventory.metrics().degradation_summary());
        let poll_summary = self
            .pump
            .as_ref()
            .and_then(|pump| pump.metrics().degradation_summary());
        for summary in poll_summary.into_iter().chain(inventory) {
            ErrorLog::record(&summary);
        }
    }

    /// Records the subscription a fresh attach fenced `terminal` with, replacing
    /// any superseded one.
    fn record_attachment(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        subscription: TerminalSubscription,
    ) {
        self.attachments
            .retain(|(attached, _)| !attached.fences(terminal));
        self.attachments.push((terminal.clone(), subscription));
    }

    /// Whether `subscription` is still the one fencing `terminal`, removing the
    /// record when it is. A superseded subscription is not: a later attach
    /// already replaced it, and releasing it must leave that attachment — and
    /// the pump registration taken with it — in place.
    fn release_attachment(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        subscription: TerminalSubscription,
    ) -> bool {
        let current = self
            .attachments
            .iter()
            .any(|(attached, held)| attached.fences(terminal) && *held == subscription);
        if current {
            self.attachments
                .retain(|(attached, _)| !attached.fences(terminal));
        }
        current
    }

    /// Returns one generation's deadline-bounded poll connection, opening it on
    /// first use. `Resume`/`Resize`/`Inventory` are stateless on the daemon
    /// (keyed only by terminal id and offset, or by scope), so this lane never
    /// attaches, never carries an input subscription, and reports no
    /// `connection_epoch`.
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
    fn poll_client(
        &mut self,
        owner: usagi_core::domain::id::DaemonGeneration,
        action: TerminalAction,
    ) -> Result<&mut LaneClient, TerminalError> {
        let client = match self.polls.entry(owner) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let lane = crate::runtime::daemon::owner_client(
                    ClientPolicy::tui(),
                    owner,
                    TerminalLaneBudget::CONNECT_MS,
                )
                .map_err(|error| map_terminal_error(&error))?;
                entry.insert(lane.client)
            }
        };
        // Bound the whole request so a momentarily busy daemon cannot stall the
        // render thread. A timed-out exchange leaves an unread frame on the
        // socket, so `poll_request` drops the lane on any error.
        crate::runtime::daemon::rearm_lane(client, TerminalLaneBudget::for_action(action));
        Ok(client)
    }

    /// Sends one `Resume`/`Resize` request to the generation that owns the
    /// terminal it names, over that generation's deadline-bounded poll lane.
    /// Any transport failure (including a read timeout) drops that lane only; the
    /// attach/input connection and its exactly-once ledger are untouched.
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
    fn poll_request(
        &mut self,
        action: TerminalAction,
        request: TerminalRequest,
    ) -> Result<serde_json::Value, TerminalError> {
        let owner = owner_of_terminal_request(&request)?;
        let payload = serde_json::to_value(request).expect("terminal request is serializable");
        let reply = {
            let client = self.poll_client(owner, action)?;
            client.request(DaemonRequest::Terminal { action, payload })
        };
        match reply {
            Ok(DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) => Ok(body),
            Err(error) => {
                self.polls.remove(&owner);
                Err(map_terminal_error(&error))
            }
        }
    }

    /// Asks every trusted generation for one scope and merges the answers.
    ///
    /// A scope query is the one request with more than one right answer while a
    /// generation is draining: each generation speaks only for the terminals it
    /// owns, so taking the active one's answer alone would read the draining
    /// generation's terminals as absent — and absence is what collects a tab.
    /// The merge fences every entry against the generation that produced it and
    /// against the requested scope ([`merge_inventory`]).
    ///
    /// A generation that does not answer is *uncertainty*, so its terminals are
    /// simply not listed and stay tracked. Only a round in which nothing at all
    /// answered is a failure: that is an unobserved scope, not an empty one.
    ///
    /// The query travels the attach lanes rather than the stateless ones, which
    /// is where it has always travelled: opening the active generation's attach
    /// lane is also what arms the restore-connection watcher, so listing a scope
    /// keeps being the point at which this client starts noticing that its daemon
    /// went away.
    ///
    /// [`merge_inventory`]: usagi_core::infrastructure::owner_routing::merge_inventory
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
    fn merged_inventory(
        &mut self,
        scope: &usagi_core::domain::terminal_launch::TerminalLaunchScope,
    ) -> Result<Vec<usagi_core::domain::terminal_launch::TerminalInventoryEntry>, TerminalError>
    {
        use usagi_core::infrastructure::owner_routing::{
            GenerationInventory, InventoryOutcome, merge_inventory,
        };

        let endpoints = crate::runtime::daemon::trusted_generations()
            .map_err(|error| map_terminal_error(&error))?;
        // Leaving the trusted set is the verified retirement that lets this
        // client collect a generation's lanes. An owner that is merely
        // unreachable stays in the set and keeps its lane slots.
        let trusted = |generation: &usagi_core::domain::id::DaemonGeneration| {
            endpoints
                .iter()
                .any(|endpoint| endpoint.generation == *generation)
        };
        self.terminals.retain(|generation, _| trusted(generation));
        self.polls.retain(|generation, _| trusted(generation));
        let mut parts = Vec::with_capacity(endpoints.len());
        for endpoint in &endpoints {
            let request = TerminalRequest::Inventory {
                scope: scope.clone(),
            };
            let outcome = match self
                .terminal_request_to(endpoint.generation, TerminalAction::Inventory, request)
                .and_then(|body| decode_terminal_inventory(&body))
            {
                Ok(entries) => InventoryOutcome::Listed(entries),
                Err(_) => InventoryOutcome::Unreachable,
            };
            parts.push(GenerationInventory {
                generation: endpoint.generation,
                outcome,
            });
        }
        let merged = merge_inventory(&parts, scope);
        if !merged.answered_any() {
            return Err(TerminalError::Unavailable);
        }
        Ok(merged.entries().to_vec())
    }
}

impl Drop for DaemonAgentCommandPort {
    /// Release the shared connection, then record the observation lanes'
    /// counters when something actually degraded. A wedged pane leaves no trace
    /// otherwise: the lanes complete off the render thread, so their failures are
    /// invisible to the UI by design.
    fn drop(&mut self) {
        self.reset_terminal();
        self.record_lane_degradation();
    }
}

/// Read one workspace's safe Agent inventory over a per-request daemon client.
///
/// The workspace is the request's own argument rather than the connection's
/// binding: a daemon answers it from the records of whichever workspace was
/// named, which is what lets the Garden observe the *other* open projects
/// without a resident controller for each of them.
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=daemon_terminal_decode_and_reconnect_contract
fn fetch_agent_inventory(
    workspace: WorkspaceId,
) -> Result<usagi_core::domain::agent::AgentInventory, String> {
    let mut client = crate::runtime::daemon::policy_client(
        usagi_core::infrastructure::client::ClientPolicy::tui(),
    )
    .map_err(|_| "daemon unavailable; reconnect to continue".to_owned())?;
    match client
        .request(agent_inventory_request(workspace))
        .map_err(|_| "Agent resume inventory is unavailable".to_owned())?
    {
        DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => serde_json::from_value(body)
            .map_err(|_| "daemon returned an invalid Agent inventory".to_owned()),
    }
}

/// The Garden's read-only lane over the other open projects.
///
/// It holds no connection of its own between rounds: one round is a handful of
/// per-request clients, which is why an observation that finds no daemon costs
/// nothing but the failed connect it already backs off from.
struct DaemonGardenInventoryPort;

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=cli_tui_pty
impl usagi_tui::usecase::application::runtime_ports::GardenInventoryPort
    for DaemonGardenInventoryPort
{
    fn search_terminal_output(
        &mut self,
        workspace: WorkspaceId,
        query: &str,
        session: Option<SessionId>,
    ) -> Result<usagi_core::usecase::terminal_search::WorkspaceOutputSearch, String> {
        let mut client = crate::runtime::daemon::existing_policy_client(
            usagi_core::infrastructure::client::ClientPolicy {
                timeout_ms: 500,
                reconnect_attempts: 0,
                ..usagi_core::infrastructure::client::ClientPolicy::tui()
            },
            usagi_core::infrastructure::ipc::ClientWorkspace::Unbound,
        )
        .map_err(|_| "Terminal output search is unavailable".to_owned())?;
        let reply = client
            .request(
                usagi_core::infrastructure::ipc::DaemonRequest::SearchTerminalOutput {
                    workspace,
                    query: query.to_owned(),
                    session,
                },
            )
            .map_err(|_| "Terminal output search is unavailable".to_owned())?;
        let (DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body)) = reply;
        serde_json::from_value(body).map_err(|_| "Invalid terminal output search".to_owned())
    }

    fn attention(
        &mut self,
        workspace: WorkspaceId,
    ) -> Result<usagi_core::domain::attention::WorkspaceAttention, String> {
        let mut client = crate::runtime::daemon::existing_policy_client(
            usagi_core::infrastructure::client::ClientPolicy {
                timeout_ms: 250,
                reconnect_attempts: 0,
                ..usagi_core::infrastructure::client::ClientPolicy::tui()
            },
            usagi_core::infrastructure::ipc::ClientWorkspace::Unbound,
        )
        .map_err(|_| "Workspace attention is unavailable".to_owned())?;
        let reply = client
            .request(
                usagi_core::infrastructure::ipc::DaemonRequest::WorkspaceAttention {
                    workspace,
                    include_results: true,
                },
            )
            .map_err(|_| "Workspace attention is unavailable".to_owned())?;
        let (DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body)) = reply;
        serde_json::from_value(body).map_err(|_| "Invalid workspace attention".to_owned())
    }

    fn inventory(
        &mut self,
        workspace: WorkspaceId,
    ) -> Result<usagi_core::domain::agent::AgentWorkspaceObservation, String> {
        let mut client = crate::runtime::daemon::existing_policy_client(
            usagi_core::infrastructure::client::ClientPolicy {
                timeout_ms: 250,
                reconnect_attempts: 0,
                ..usagi_core::infrastructure::client::ClientPolicy::tui()
            },
            usagi_core::infrastructure::ipc::ClientWorkspace::Unbound,
        )
        .map_err(|_| "daemon unavailable; reconnect to continue".to_owned())?;
        match client
            .request(
                usagi_core::infrastructure::ipc::DaemonRequest::AgentWorkspaceObservation {
                    workspace,
                },
            )
            .map_err(|_| "Agent workspace observation is unavailable".to_owned())?
        {
            DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => {
                let mut observation: usagi_core::domain::agent::AgentWorkspaceObservation =
                    serde_json::from_value(body).map_err(|_| {
                        "daemon returned an invalid Agent workspace observation".to_owned()
                    })?;
                let intent = UserAgentTabIntentPort::new()
                    .load(workspace)
                    .map_err(|_| "Agent display intent is unavailable".to_owned())?;
                usagi_tui::usecase::application::interrupted_tab::retain_visible_interrupted(
                    &mut observation.inventory,
                    &intent.dismissed,
                );
                Ok(observation)
            }
        }
    }
}

mod favorites;

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=daemon_terminal_decode_and_reconnect_contract
impl AgentCommandPort for DaemonAgentCommandPort {
    fn launch(
        &mut self,
        operation: usagi_core::domain::id::OperationId,
        workspace: WorkspaceId,
        session: Option<usagi_core::domain::id::SessionId>,
        profile: Option<usagi_core::domain::agent::AgentProfileId>,
        model: Option<usagi_core::domain::agent::ModelSelector>,
    ) -> Result<AgentPaneAdmission, String> {
        let mut client = match crate::runtime::daemon::policy_client(
            usagi_core::infrastructure::client::ClientPolicy::pane_launch(),
        ) {
            Ok(client) => client,
            Err(error) => {
                ErrorLog::record(&tui_error_entry("Agent launch connect", &error.to_string()));
                return Err("daemon unavailable; reconnect to continue".to_owned());
            }
        };
        let intent = AgentLaunchIntent {
            workspace,
            session,
            profile,
            model,
        };
        let reply = match client.request(agent_launch_request(operation, intent.clone())) {
            Ok(reply) => reply,
            // Protocol failures already carry a daemon-authored, safe recovery
            // reason (for example a missing Codex login). Preserve it so an
            // explicit `agent -m codex` refusal is not misreported as a broken
            // daemon connection.
            Err(error) => {
                let reason = daemon_error_reason(error);
                ErrorLog::record(&tui_error_entry("Agent launch request", &reason));
                return Err(reason);
            }
        };
        let result = correlate_agent_launch(reply, operation, &intent);
        if let Err(reason) = &result {
            ErrorLog::record(&tui_error_entry("Agent launch response", reason));
        }
        result
    }

    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=structured_codex_identity_enables_one_explicit_new_runtime_resume
    fn resume(
        &mut self,
        workspace: WorkspaceId,
        session: usagi_core::domain::id::SessionId,
        operation_id: usagi_core::domain::id::OperationId,
    ) -> Result<AgentPaneAdmission, String> {
        let inventory = self.resume_inventory(workspace)?;
        let mut targets = inventory.resumable.into_iter().filter_map(|item| {
            item.available
                .then_some(item.target)
                .flatten()
                .filter(|target| target.session_id == Some(session))
        });
        let target = targets
            .next()
            .ok_or_else(|| "no exact Agent resume target is available".to_owned())?;
        if targets.next().is_some() {
            return Err("multiple exact Agent resume targets are available".to_owned());
        }
        let resumed = self.resume_exact(target, operation_id)?;
        Ok(AgentPaneAdmission {
            terminal: resumed.terminal,
            continuation: resumed.continuation,
        })
    }

    fn resume_inventory(
        &mut self,
        workspace: WorkspaceId,
    ) -> Result<usagi_core::domain::agent::AgentInventory, String> {
        let result = fetch_agent_inventory(workspace);
        if let Err(reason) = &result {
            ErrorLog::record(&tui_error_entry("Agent resume inventory", reason));
        }
        result
    }

    fn resume_exact(
        &mut self,
        target: usagi_core::domain::agent::AgentResumeTarget,
        operation_id: usagi_core::domain::id::OperationId,
    ) -> Result<ExactAgentResume, String> {
        let mut client = match crate::runtime::daemon::policy_client(
            usagi_core::infrastructure::client::ClientPolicy::pane_launch(),
        ) {
            Ok(client) => client,
            Err(error) => {
                ErrorLog::record(&tui_error_entry("Agent resume connect", &error.to_string()));
                return Err("daemon unavailable; reconnect to continue".to_owned());
            }
        };
        let reply = match client.request(exact_agent_resume_request(operation_id, target)) {
            Ok(reply) => reply,
            Err(error) => {
                ErrorLog::record(&tui_error_entry("Agent resume request", &error.to_string()));
                return Err(daemon_error_reason(error));
            }
        };
        let result = match reply {
            DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => {
                decode_exact_agent_resume(&body)
            }
        };
        if let Err(reason) = &result {
            ErrorLog::record(&tui_error_entry("Agent resume response", reason));
        }
        result
    }

    fn launch_terminal(
        &mut self,
        workspace: WorkspaceId,
        session: Option<usagi_core::domain::id::SessionId>,
        geometry: usagi_tui::usecase::application::terminal_session::Geometry,
        arguments: &str,
        operation: usagi_core::domain::id::OperationId,
    ) -> Result<usagi_core::domain::id::TerminalRef, String> {
        if !matches!(arguments, "open" | "new") {
            return Err("terminal accepts only `open` or `new`".to_owned());
        }
        if arguments == "open" {
            let terminals = match self.list_terminals() {
                Ok(terminals) => terminals,
                Err(error) => {
                    ErrorLog::record(&tui_error_entry(
                        "terminal inventory",
                        &format!("{error:?}"),
                    ));
                    return Err("daemon unavailable; reconnect to continue".to_owned());
                }
            };
            if let Some(existing) = terminals.into_iter().find(|entry| {
                entry.live
                    && entry.kind == usagi_core::domain::terminal_launch::TerminalKind::Terminal
                    && entry.terminal.workspace_id == workspace
                    && entry.terminal.session_id == session
            }) {
                return Ok(existing.terminal);
            }
        }
        let lifecycle = match request_lifecycle_snapshot(None) {
            Ok(lifecycle) => lifecycle,
            Err(error) => {
                ErrorLog::record(&tui_error_entry("terminal lifecycle", &error.reason()));
                return Err("daemon unavailable; reconnect to continue".to_owned());
            }
        };
        if lifecycle.workspace_id != workspace {
            return Err("workspace is no longer available".to_owned());
        }
        // The client never supplies a path or invents a worktree identity: the
        // worktree ID comes from the daemon snapshot (the session's for a session
        // scope, the published root worktree for the workspace root) and the
        // daemon re-validates it before resolving the trusted checkout path.
        let worktree_id = match session {
            None => lifecycle.root_worktree_id,
            Some(session) => {
                let managed = lifecycle
                    .sessions
                    .iter()
                    .find(|candidate| candidate.session_id == session)
                    .ok_or_else(|| "selected session is no longer available".to_owned())?;
                if managed.lifecycle
                    != usagi_core::domain::session_lifecycle::SessionLifecycle::Available
                {
                    return Err("selected session is not ready for a terminal".to_owned());
                }
                managed.worktree_id
            }
        };
        let intent = TerminalLaunchIntent {
            request: TerminalLaunchRequest {
                profile_id: TerminalProfileId::new("login-shell")
                    .expect("static terminal profile is valid"),
                scope: TerminalLaunchScope {
                    workspace_id: workspace,
                    session_id: session,
                    worktree_id,
                },
            },
            geometry: TerminalGeometry {
                cols: geometry.cols,
                rows: geometry.rows,
            },
            // The controller's durable operation reaches the daemon unchanged, so
            // a lost response or a reconnect replays the same terminal.
            launch_operation: Some(operation),
        };
        let mut client = match crate::runtime::daemon::policy_client(ClientPolicy::pane_launch()) {
            Ok(client) => client,
            Err(error) => {
                ErrorLog::record(&tui_error_entry("terminal connect", &error.to_string()));
                return Err("daemon unavailable; reconnect to continue".to_owned());
            }
        };
        let payload = serde_json::to_value(TerminalRequest::Launch { intent })
            .expect("terminal request is serializable");
        let reply = match client.request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload,
        }) {
            Ok(reply) => reply,
            Err(error) => {
                let reason = daemon_error_reason(error);
                ErrorLog::record(&tui_error_entry("terminal launch request", &reason));
                return Err(reason);
            }
        };
        let result = match reply {
            DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body
                .get("terminal")
                .cloned()
                .ok_or_else(|| "terminal launch was not accepted".to_owned())
                .and_then(|terminal| {
                    serde_json::from_value(terminal)
                        .map_err(|_| "terminal launch returned an invalid terminal".to_owned())
                }),
        };
        if let Err(reason) = &result {
            ErrorLog::record(&tui_error_entry("terminal launch response", reason));
        }
        result
    }

    fn restore_plan(
        &mut self,
        workspace: WorkspaceId,
    ) -> Result<usagi_core::domain::restore_plan::WorkspaceRestorePlan, String> {
        let mut client = match crate::runtime::daemon::policy_client(ClientPolicy::tui()) {
            Ok(client) => client,
            Err(error) => {
                ErrorLog::record(&tui_error_entry("Restore plan connect", &error.to_string()));
                return Err("daemon unavailable; reconnect to continue".to_owned());
            }
        };
        let reply = match client.request(restore_plan_request(workspace)) {
            Ok(reply) => reply,
            Err(error) => {
                let reason = daemon_error_reason(error);
                ErrorLog::record(&tui_error_entry("Restore plan request", &reason));
                return Err(reason);
            }
        };
        let body = match reply {
            DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
        };
        let result = decode_restore_plan(&body, workspace);
        if let Err(reason) = &result {
            ErrorLog::record(&tui_error_entry("Restore plan response", reason));
        }
        result
    }

    fn resume_terminal(
        &mut self,
        target: usagi_core::domain::terminal_launch::TerminalResumeTarget,
        geometry: Geometry,
        operation: usagi_core::domain::id::OperationId,
    ) -> Result<usagi_core::domain::id::TerminalRef, String> {
        let mut client = match crate::runtime::daemon::policy_client(ClientPolicy::pane_launch()) {
            Ok(client) => client,
            Err(error) => {
                ErrorLog::record(&tui_error_entry(
                    "Terminal resume connect",
                    &error.to_string(),
                ));
                return Err("daemon unavailable; reconnect to continue".to_owned());
            }
        };
        let reply = match client.request(resume_terminal_request(operation, target, geometry)) {
            Ok(reply) => reply,
            Err(error) => {
                let reason = daemon_error_reason(error);
                ErrorLog::record(&tui_error_entry("Terminal resume request", &reason));
                return Err(reason);
            }
        };
        let body = match reply {
            DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
        };
        let result = decode_resume_terminal(&body, operation);
        if let Err(reason) = &result {
            ErrorLog::record(&tui_error_entry("Terminal resume response", reason));
        }
        result
    }

    fn history_snapshot(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        checkpoint: &usagi_core::domain::terminal_launch::ScreenCheckpointRef,
    ) -> Result<usagi_core::infrastructure::ipc::HistorySnapshotReply, String> {
        let mut client = match crate::runtime::daemon::policy_client(ClientPolicy::tui()) {
            Ok(client) => client,
            Err(error) => {
                ErrorLog::record(&tui_error_entry(
                    "History snapshot connect",
                    &error.to_string(),
                ));
                return Err("daemon unavailable; reconnect to continue".to_owned());
            }
        };
        let reply = match client.request(history_snapshot_request(
            terminal.clone(),
            checkpoint.clone(),
        )) {
            Ok(reply) => reply,
            Err(error) => {
                let reason = daemon_error_reason(error);
                ErrorLog::record(&tui_error_entry("History snapshot request", &reason));
                return Err(reason);
            }
        };
        let body = match reply {
            DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
        };
        let result = decode_history_snapshot(&body, terminal);
        if let Err(reason) = &result {
            ErrorLog::record(&tui_error_entry("History snapshot response", reason));
        }
        result
    }

    fn list_terminals(
        &mut self,
    ) -> Result<
        Vec<usagi_core::domain::terminal_launch::TerminalInventoryEntry>,
        usagi_tui::usecase::application::terminal_session::TerminalError,
    > {
        use usagi_core::domain::session_lifecycle::SessionLifecycle;
        use usagi_core::domain::terminal_launch::TerminalLaunchScope;
        use usagi_tui::usecase::application::terminal_session::TerminalError;

        let lifecycle = request_lifecycle_snapshot(None).map_err(|_| TerminalError::Unavailable)?;
        // The client never invents a worktree identity: scopes come from the
        // daemon snapshot — the published root worktree and each available
        // session's worktree — and the daemon re-validates them. Sessions the
        // snapshot does not list as available are skipped, so a stale or
        // recreated session's old runtime is never rediscovered.
        let mut launch_scopes = vec![TerminalLaunchScope {
            workspace_id: lifecycle.workspace_id,
            session_id: None,
            worktree_id: lifecycle.root_worktree_id,
        }];
        for managed in &lifecycle.sessions {
            if managed.lifecycle == SessionLifecycle::Available {
                launch_scopes.push(TerminalLaunchScope {
                    workspace_id: lifecycle.workspace_id,
                    session_id: Some(managed.session_id),
                    worktree_id: managed.worktree_id,
                });
            }
        }
        let mut entries = Vec::new();
        for scope in launch_scopes {
            // The merge already drops every entry outside the requested scope and
            // every entry a generation claimed on another's behalf, so a mismatch
            // cannot reach this list. The assertion is kept as a backstop against
            // a decoder that stops applying the fence.
            let scope_entries = self.merged_inventory(&scope)?;
            if !terminal_inventory_matches_scope(&scope_entries, &scope) {
                return Err(TerminalError::Unavailable);
            }
            entries.extend(scope_entries);
        }
        Ok(entries)
    }

    fn attach_terminal(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        geometry: Geometry,
    ) -> Result<TerminalAttach, TerminalError> {
        // The negotiated connection decides the snapshot contract before the
        // request is sent, so a daemon without the checkpoint capability can
        // never have its raw tail decoded into a screen.
        let mode = self
            .terminal_client(terminal.daemon_generation)?
            .terminal_snapshot_mode();
        let body = self.terminal_request(
            TerminalAction::Attach,
            TerminalRequest::Attach {
                terminal: terminal.clone(),
                // The attach states this pane's claim on the shared viewport.
                // A daemon that predates the field ignores it and keeps the
                // geometry its last `Resize` committed.
                geometry: Some(TerminalGeometry {
                    cols: geometry.cols,
                    rows: geometry.rows,
                }),
            },
        )?;
        let subscription = body["subscription"]
            .as_u64()
            .ok_or(TerminalError::Unavailable)?;
        let snapshot = &body["snapshot"];
        let output_offset = snapshot["output_offset"]
            .as_u64()
            .ok_or(TerminalError::Unavailable)?;
        let base_offset = snapshot["base_offset"]
            .as_u64()
            .ok_or(TerminalError::Unavailable)?;
        let revision = snapshot["revision"]
            .as_u64()
            .ok_or(TerminalError::Unavailable)?;
        let next_input_seq = body
            .get("next_input_seq")
            .and_then(serde_json::Value::as_u64);
        let screen = decode_attach_screen(mode, snapshot, base_offset, output_offset)?;
        // `exited` is `Option<i32>`: null while the process is still running.
        let exited = !snapshot["exited"].is_null();
        // The snapshot was served by the connection this port currently holds, so
        // the subscription belongs to its epoch. A transport failure would have
        // advanced the epoch before returning, never after.
        let subscription = TerminalSubscription {
            id: subscription,
            epoch: self.terminal_epoch,
        };
        self.record_attachment(terminal, subscription);
        // Resume polling for this terminal on the foreground pump from the
        // snapshot's output offset, fenced by the epoch this attach was served
        // on. Reattach (after a reconnect/resync) resets the pump to the fresh
        // offset, so an in-flight fetch of the previous registration is dropped
        // instead of rewinding the resynced cursor.
        if let Some(pump) = &self.pump {
            pump.register(terminal, output_offset, self.terminal_epoch);
        }
        Ok(TerminalAttach {
            subscription,
            revision,
            output_offset,
            next_input_seq,
            screen,
            exited,
        })
    }

    fn resize_terminal(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        geometry: Geometry,
    ) -> Result<Geometry, TerminalError> {
        let body = self.poll_request(
            TerminalAction::Resize,
            TerminalRequest::Resize {
                terminal: terminal.clone(),
                geometry: TerminalGeometry {
                    cols: geometry.cols,
                    rows: geometry.rows,
                },
            },
        )?;
        // Only a delivered resize can produce a redraw. Waking before a failed
        // connect made every frame restart the foreground pump while capacity
        // was exhausted, amplifying one outage into a reconnect storm.
        if let Some(pump) = &self.pump {
            pump.wake();
        }
        // The answer is the geometry the terminal now holds, which is the
        // request only while no smaller window shares this terminal. A daemon
        // that omits it left the terminal where the request asked for.
        Ok(reply_geometry(&body).unwrap_or(geometry))
    }

    fn poll_terminal(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        after_offset: u64,
    ) -> Result<Vec<TerminalChunk>, TerminalError> {
        // Non-blocking: drain whatever the background pump has already fetched.
        // The daemon `Resume` IPC happens on the pump thread, so a busy daemon
        // never stalls the render/input loop.
        self.pump
            .as_ref()
            .map_or_else(|| Ok(Vec::new()), |pump| pump.take(terminal, after_offset))
    }

    fn terminal_connection_epoch(&self) -> Option<u64> {
        Some(self.terminal_epoch)
    }

    fn input_terminal(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        subscription: TerminalSubscription,
        input_seq: u64,
        operation: usagi_core::domain::id::OperationId,
        bytes: &[u8],
    ) -> Result<TerminalInputOutcome, TerminalError> {
        // Backstop for the session's own epoch fence: an input fenced by a
        // replaced connection's subscription is refused here rather than written
        // to the current one, where the daemon would reject it as unattached and
        // the keystroke would be spent for nothing. Nothing is sent, so the
        // effect is definitely zero and the session reattaches.
        if subscription.epoch != self.terminal_epoch {
            return Err(TerminalError::Unavailable);
        }
        // The keystroke is about to produce output: restore the interactive
        // fetch cadence so the echo is not delayed by an idle backoff.
        if let Some(pump) = &self.pump {
            pump.wake();
        }
        // The operation identity is sent only to a daemon that advertises the
        // durable ledger. Sending it to a peer that ignores it would let this
        // client believe a lost acknowledgement is resolvable when it is not.
        let durable = self.terminal_input_is_durable(terminal)?;
        let payload = serde_json::to_value(TerminalRequest::Input {
            terminal: terminal.clone(),
            subscription: subscription.id,
            input_seq,
            input_operation: durable.then_some(operation),
            bytes: bytes.to_vec(),
        })
        .expect("terminal request is serializable");
        let reply = {
            // Failure to establish a connection happens before this request is
            // written, so it remains a definite unavailable outcome.
            let client =
                self.armed_terminal_client(terminal.daemon_generation, TerminalAction::Input)?;
            client.request(DaemonRequest::Terminal {
                action: TerminalAction::Input,
                payload,
            })
        };
        // A fully received answer — an `Ok` body this build cannot decode, a
        // non-final `Accepted`, or a protocol error — leaves the stream
        // consistent, so the connection and the daemon's input ledger for it are
        // kept. Only a transport failure drops the connection (and with it every
        // pane's subscription), because only then is the stream's position
        // unknown.
        match reply {
            Ok(DaemonReply::Ok(body)) => decode_terminal_input_ack(&body, bytes.len()),
            // `Accepted` is not a final input ACK. Likewise, once the request
            // write was attempted, an EOF or transport error can equally mean
            // "not sent", "partly sent" or "applied but ACK lost". Never label
            // either path undelivered and never replay it blindly.
            Ok(DaemonReply::Accepted { .. }) => Err(TerminalError::InputEffectUnknown),
            // A lane deadline overrun arrives here as a transport failure. It is
            // deliberately *not* retried: the daemon may already have written
            // the bytes to the PTY, so the keystroke's effect is unknown and the
            // session resolves it with the read-only `InputOutcome` query
            // instead of sending it again (#519).
            Err(
                error @ (ClientError::Unavailable(_)
                | ClientError::Lifecycle(_)
                | ClientError::RolloverRequired(_)
                | ClientError::BuildIdentityUnavailable
                | ClientError::BootstrapContended),
            ) => {
                if error.is_transport_failure() {
                    self.reset_terminal();
                }
                Err(TerminalError::InputEffectUnknown)
            }
            Err(error @ ClientError::Protocol(_)) => {
                if error.side_effect() == usagi_core::infrastructure::ipc::SideEffect::None {
                    Err(map_terminal_error(&error))
                } else {
                    Err(TerminalError::InputEffectUnknown)
                }
            }
        }
    }

    fn terminal_input_outcome(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        operation: usagi_core::domain::id::OperationId,
        input_len: usize,
    ) -> Result<TerminalInputResolution, TerminalError> {
        // A daemon without the ledger cannot answer, and a guess is exactly what
        // must not happen here: the caller keeps its uncertainty latched.
        if !self.terminal_input_is_durable(terminal)? {
            return Ok(TerminalInputResolution::Unknown);
        }
        let body = self.terminal_request(
            TerminalAction::InputOutcome,
            TerminalRequest::InputOutcome {
                terminal: terminal.clone(),
                input_operation: operation,
            },
        )?;
        match body["outcome"].as_str() {
            Some("unknown") => Ok(TerminalInputResolution::Unknown),
            // A recorded final is projected exactly as the lost acknowledgement
            // would have been, success or not, and its applied prefix is bounded
            // by the input it belongs to.
            Some("final") => decode_terminal_input_ack_value(&body["ack"], input_len, 0)
                .map(TerminalInputResolution::Final),
            // An answer this build cannot read is not "nothing happened": it
            // stays an unresolved effect rather than a decoded success.
            _ => Err(TerminalError::InputEffectUnknown),
        }
    }

    fn detach_terminal(
        &mut self,
        terminal: &usagi_core::domain::id::TerminalRef,
        subscription: TerminalSubscription,
    ) {
        // Releasing a superseded subscription must not stop the stream a newer
        // attach established for the same terminal: that attach owns the pump
        // registration now.
        if self.release_attachment(terminal, subscription)
            && let Some(pump) = &self.pump
        {
            pump.unregister(terminal);
        }
        // A subscription from a replaced connection is released locally. The
        // daemon dropped that attachment when the connection closed, so sending
        // the request on the current connection would only ask it to release a
        // subscription it never issued.
        if subscription.epoch == self.terminal_epoch {
            let _ = self.terminal_request(
                TerminalAction::Detach,
                TerminalRequest::Detach {
                    terminal: terminal.clone(),
                    subscription: subscription.id,
                },
            );
        }
    }

    fn watch_background_terminals(&mut self, terminals: &[usagi_core::domain::id::TerminalRef]) {
        // Fenced by the shared connection epoch: when the transport is replaced
        // every pane re-attaches, and the background observation bound applies
        // again from the newly available epoch.
        if let Some(inventory) = &self.inventory {
            inventory.watch(self.terminal_epoch, terminals);
        }
    }

    fn take_exited_background_terminals(
        &mut self,
        limit: usize,
    ) -> Vec<usagi_core::domain::id::TerminalRef> {
        self.inventory
            .as_ref()
            .map_or_default(|inventory| inventory.take_exited(limit))
    }
}

/// How many times a lane that is allowed to cold-start may pay for one, per
/// workspace launch. Cold-start runs a lifecycle subprocess and can sleep out a
/// two-second readiness wait, so an observation lane retrying it every cadence
/// period would keep the shared bootstrap lock hot forever (#551).
const LANE_COLD_START_BUDGET: u32 = 3;

/// One background observation lane's persistent daemon connection.
///
/// The lane opens it once and keeps it for the whole workspace, so the steady
/// state costs one request per cadence period instead of a full
/// `bootstrap_client` (data-dir `flock` ×2, `bootstrap.lock`, `current_exe`,
/// locator read, handshake) per frame tick (#551). A transport failure drops the
/// connection so the next round reconnects; the pump's backoff bounds how often
/// that happens.
///
/// Cold-start authority is a property of the lane, decided once here:
/// [`Self::observing`] never starts a daemon, while [`Self::lifecycle`] may pay
/// for a bounded number of cold starts when — and only when — a plain attach
/// fails.
struct LaneConnection {
    client: Option<Box<dyn DaemonClient + Send>>,
    cold_start_budget: u32,
    workspace_root: Option<PathBuf>,
}

impl LaneConnection {
    /// A display/observation lane: it reports the daemon's absence and never
    /// starts one.
    const fn observing() -> Self {
        Self {
            client: None,
            cold_start_budget: 0,
            workspace_root: None,
        }
    }

    /// A workspace-bound observation lane that pins its target workspace across
    /// reconnects independently of the process-wide `OPENED_WORKSPACE`.
    const fn observing_for(root: PathBuf) -> Self {
        Self {
            client: None,
            cold_start_budget: 0,
            workspace_root: Some(root),
        }
    }

    /// The session-lifecycle lane: the one lane whose data the user acts on, so
    /// it is the one allowed to bring a missing daemon back.
    #[cfg(test)]
    const fn lifecycle() -> Self {
        Self {
            client: None,
            cold_start_budget: LANE_COLD_START_BUDGET,
            workspace_root: None,
        }
    }

    /// A workspace-bound session-lifecycle lane that pins its target workspace
    /// across reconnects independently of the process-wide `OPENED_WORKSPACE`.
    const fn lifecycle_for(root: PathBuf) -> Self {
        Self {
            client: None,
            cold_start_budget: LANE_COLD_START_BUDGET,
            workspace_root: Some(root),
        }
    }

    /// Perform one request on the lane's connection, opening it first when
    /// needed and dropping it on any transport failure.
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=refresh_pump_lane_contract
    fn request(&mut self, request: DaemonRequest) -> Result<DaemonReply, String> {
        if self.client.is_none() {
            self.client = Some(self.connect()?);
        }
        match self
            .client
            .as_mut()
            .expect("the lane connection was just opened")
            .request(request)
        {
            Ok(reply) => Ok(reply),
            Err(error) => {
                self.client = None;
                Err(daemon_error_reason(error))
            }
        }
    }

    /// Attach to a running daemon; only a lane with cold-start budget falls back
    /// to the bootstrapping client, and each fallback spends one unit of it.
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=refresh_pump_lane_contract
    fn connect(&mut self) -> Result<Box<dyn DaemonClient + Send>, String> {
        match crate::runtime::daemon::attached_client(
            ClientPolicy::tui(),
            self.workspace_root.as_deref(),
        ) {
            Ok(client) => Ok(Box::new(client)),
            Err(error) if self.cold_start_budget == 0 => {
                Err(format!("daemon unavailable: {error}"))
            }
            Err(_) => {
                self.cold_start_budget -= 1;
                match self.workspace_root.as_deref() {
                    Some(root) => {
                        match crate::runtime::daemon::policy_client_for_selected_workspace(
                            ClientPolicy::tui(),
                            root,
                        ) {
                            Ok(client) => Ok(Box::new(client)),
                            Err(error) => Err(format!("daemon unavailable: {error}")),
                        }
                    }
                    None => match crate::runtime::daemon::policy_client(ClientPolicy::tui()) {
                        Ok(client) => Ok(Box::new(client)),
                        Err(error) => Err(format!("daemon unavailable: {error}")),
                    },
                }
            }
        }
    }
}

/// Spawns Home's resident durable-decision lane. Observation only: a missing
/// daemon is reported, never started (#551).
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=refresh_pump_lane_contract
fn spawn_decision_pump(
    workspace_root: PathBuf,
) -> RefreshPump<Vec<usagi_core::domain::user_decision::UserDecision>> {
    let mut lane = LaneConnection::observing_for(workspace_root);
    RefreshPump::spawn(decision_cadence(), move || {
        decisions::inbox_snapshot(&mut |request| lane.request(request))
    })
}

/// Spawns Home's resident session-inventory lane on its own connection, so a
/// slow user-initiated create/remove and the background observation never block
/// each other (#551).
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=refresh_pump_lane_contract
fn spawn_session_refresh_pump(workspace: Workspace) -> RefreshPump<SessionCommandResult> {
    let mut lane = LaneConnection::lifecycle_for(workspace.path.clone());
    RefreshPump::spawn(session_cadence(), move || {
        let reply = lane.request(DaemonRequest::Session {
            action: SessionAction::List,
            operation_id: usagi_core::domain::id::OperationId::new().to_string(),
            payload: serde_json::json!({}),
        })?;
        let (DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) = reply;
        let snapshot = lifecycle_snapshot(&body)?;
        // The `state.json` read this performs is workspace-local file IO; it
        // belongs on this thread with the request, not on the render thread.
        session_snapshot_result("daemon snapshot refreshed", &snapshot, &workspace)
    })
}

fn lock_pr_sessions(sessions: &Mutex<Vec<SessionId>>) -> std::sync::MutexGuard<'_, Vec<SessionId>> {
    sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Adds `session` to the resident PR lane's target set, reporting whether it
/// was missing.
///
/// An explicit request must answer for the session it names. The set is
/// otherwise only replaced by lifecycle reconciliation, so a session absent
/// from it would leave the modal waiting on a snapshot the lane never asks
/// for. Reconciliation replaces the whole set, so an addition here cannot
/// outlive the session.
fn remember_pr_target(sessions: &Mutex<Vec<SessionId>>, session: SessionId) -> bool {
    let mut current = lock_pr_sessions(sessions);
    if current.contains(&session) {
        return false;
    }
    current.push(session);
    true
}

/// Spawns the resident PR snapshot lane. It keeps one connection and observes
/// every current stable session identity off the render thread; the shared set
/// is replaced when lifecycle reconciliation adds or removes a session.
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=refresh_pump_lane_contract
fn spawn_pr_pump(
    workspace_root: PathBuf,
    sessions: Arc<Mutex<Vec<SessionId>>>,
) -> RefreshPump<PrObservations> {
    let mut lane = LaneConnection::observing_for(workspace_root);
    RefreshPump::spawn(pr_cadence(), move || {
        let sessions = lock_pr_sessions(&sessions).clone();
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let reply = lane.request(DaemonRequest::PrBatch {
            payload: PrBatchRequest {
                session_ids: sessions.clone(),
            },
        })?;
        let snapshots = match reply {
            DaemonReply::Ok(value) => serde_json::from_value::<Vec<PrSnapshot>>(value)
                .map_err(|_| "invalid PR batch snapshot".to_owned())?,
            DaemonReply::Accepted { .. } => return Err("PR snapshot is unavailable".to_owned()),
        };
        let by_session = snapshots
            .into_iter()
            .map(|snapshot| (snapshot.session_id, snapshot))
            .collect::<BTreeMap<_, _>>();
        Ok(sessions
            .into_iter()
            .map(|session| {
                let snapshot = by_session
                    .get(&session)
                    .cloned()
                    .ok_or_else(|| "PR snapshot is unavailable".to_owned());
                (session, snapshot)
            })
            .collect())
    })
}
/// Cadence of Home's durable-decision lane. A pending decision blocks an agent,
/// so this is the most responsive of the three; the bound is what matters, not
/// the exact value.
fn decision_cadence() -> RefreshCadence {
    RefreshCadence::new(
        Duration::from_millis(500),
        Duration::from_millis(500),
        Duration::from_millis(8_000),
    )
}

/// Cadence of Home's session-inventory lane. It only has to notice lifecycle
/// changes another client made (an MCP server creating a session); anything the
/// user does here is adopted from the command's own result or an explicit wake,
/// so a one-second worst case for a foreign change is the accepted visible cost
/// of coalescing (#551).
fn session_cadence() -> RefreshCadence {
    RefreshCadence::new(
        Duration::from_millis(1_000),
        Duration::from_millis(1_000),
        Duration::from_millis(8_000),
    )
}

/// Cadence of the daemon-authoritative PR projection. The daemon owns remote
/// refresh/backoff; this lane only notices its cheap local revisioned snapshot.
fn pr_cadence() -> RefreshCadence {
    RefreshCadence::new(
        Duration::from_millis(1_000),
        Duration::from_millis(1_000),
        Duration::from_millis(8_000),
    )
}

/// Cadence of the mascot's metrics lane. It matches the one-second throttle the
/// inline port already applied, so the sampling rate is unchanged and only the
/// thread it runs on differs.
fn metrics_cadence() -> RefreshCadence {
    RefreshCadence::new(
        Duration::from_millis(1_000),
        Duration::from_millis(1_000),
        Duration::from_millis(8_000),
    )
}

/// Spawns the mascot's resident metrics lane. Display-only, so it never
/// cold-starts a daemon (#551).
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=refresh_pump_lane_contract
fn spawn_metrics_pump() -> RefreshPump<Option<DaemonMetrics>> {
    let mut lane = LaneConnection::observing();
    RefreshPump::spawn(metrics_cadence(), move || {
        let reply = lane.request(DaemonRequest::Metrics {
            action: MetricsAction::Snapshot,
        })?;
        match reply {
            DaemonReply::Ok(value) => Ok(serde_json::from_value(value).ok()),
            DaemonReply::Accepted { .. } => {
                Err("daemon did not return a metrics snapshot".to_owned())
            }
        }
    })
}

/// Spawns a background poll pump backed by a dedicated, deadline-bounded daemon
/// connection so every `Resume` fetch runs off the render thread.
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
fn spawn_poll_pump() -> TerminalPollPump {
    let lanes: BTreeMap<usagi_core::domain::id::DaemonGeneration, LaneClient> = BTreeMap::new();
    TerminalPollPump::spawn_stateful(
        lanes,
        |lanes, fence| fetch_terminal_output(lanes, &fence.terminal, fence.after_offset),
        |lanes, fence| {
            lanes.remove(&fence.terminal.daemon_generation);
        },
    )
}

/// Spawns the background scope-inventory pump on its own deadline-bounded daemon
/// connection. It is the only observation primitive for detached background
/// tabs: it asks for a scope's inventory and never attaches or resumes one of
/// them (#527).
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=inventory_pump_unit_contract
fn spawn_inventory_pump() -> TerminalInventoryPump {
    let mut lanes: BTreeMap<usagi_core::domain::id::DaemonGeneration, LaneClient> = BTreeMap::new();
    TerminalInventoryPump::spawn(move |job| fetch_scope_inventory(&mut lanes, &job.scope))
}

/// Performs one scope `Inventory` round against every trusted generation on the
/// pump's own connections, reconnecting on any transport error (including a read
/// timeout). Called only by the inventory pump thread, never the render thread.
///
/// The merge is what keeps a draining owner's silence from reading as an exit:
/// an unreachable generation contributes no entries, and the pump keeps every
/// terminal a round did not list. Returning `Err` means *nothing* answered,
/// which backs the scope off instead of collecting its tabs.
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=inventory_pump_unit_contract
fn fetch_scope_inventory(
    lanes: &mut BTreeMap<usagi_core::domain::id::DaemonGeneration, LaneClient>,
    scope: &TerminalLaunchScope,
) -> Result<Vec<usagi_core::domain::terminal_launch::TerminalInventoryEntry>, ()> {
    use usagi_core::infrastructure::owner_routing::{
        GenerationInventory, InventoryOutcome, merge_inventory,
    };

    let endpoints = crate::runtime::daemon::trusted_generations().map_err(|_| ())?;
    // Absence from the trusted set is a verified retirement, and the only thing
    // that collects a generation's lane here.
    lanes.retain(|generation, _| {
        endpoints
            .iter()
            .any(|endpoint| endpoint.generation == *generation)
    });
    let mut parts = Vec::with_capacity(endpoints.len());
    for endpoint in &endpoints {
        let outcome = match fetch_generation_inventory(lanes, endpoint.generation, scope) {
            Ok(entries) => InventoryOutcome::Listed(entries),
            Err(()) => InventoryOutcome::Unreachable,
        };
        parts.push(GenerationInventory {
            generation: endpoint.generation,
            outcome,
        });
    }
    let merged = merge_inventory(&parts, scope);
    if !merged.answered_any() {
        return Err(());
    }
    Ok(merged.entries().to_vec())
}

/// One generation's answer for one scope, on that generation's own lane.
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=inventory_pump_unit_contract
fn fetch_generation_inventory(
    lanes: &mut BTreeMap<usagi_core::domain::id::DaemonGeneration, LaneClient>,
    owner: usagi_core::domain::id::DaemonGeneration,
    scope: &TerminalLaunchScope,
) -> Result<Vec<usagi_core::domain::terminal_launch::TerminalInventoryEntry>, ()> {
    let client = match lanes.entry(owner) {
        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::btree_map::Entry::Vacant(entry) => {
            let lane = crate::runtime::daemon::owner_client(
                ClientPolicy::tui(),
                owner,
                TerminalLaneBudget::CONNECT_MS,
            )
            .map_err(|_| ())?;
            entry.insert(lane.client)
        }
    };
    crate::runtime::daemon::rearm_lane(
        client,
        TerminalLaneBudget::for_action(TerminalAction::Inventory),
    );
    let payload = serde_json::to_value(TerminalRequest::Inventory {
        scope: scope.clone(),
    })
    .expect("terminal request is serializable");
    let reply = client.request(DaemonRequest::Terminal {
        action: TerminalAction::Inventory,
        payload,
    });
    match reply {
        Ok(DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) => {
            decode_terminal_inventory(&body).map_err(|_| ())
        }
        Err(_) => {
            lanes.remove(&owner);
            Err(())
        }
    }
}

/// Performs one `Resume` fetch on the owner generation's own deadline-bounded
/// connection, reconnecting on any transport error (including a read timeout).
/// Called only by the background pump thread, never the render thread.
///
/// Output belongs to the daemon that holds the PTY, so the fetch follows the
/// terminal's own `daemon_generation` rather than whichever generation happens
/// to be current: resuming from the active one would replay a *different*
/// terminal's bytes into this pane.
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
fn fetch_terminal_output(
    lanes: &mut BTreeMap<usagi_core::domain::id::DaemonGeneration, LaneClient>,
    terminal: &usagi_core::domain::id::TerminalRef,
    after_offset: u64,
) -> Result<Vec<TerminalChunk>, TerminalError> {
    let owner = terminal.daemon_generation;
    let client = match lanes.entry(owner) {
        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::btree_map::Entry::Vacant(entry) => {
            let lane = crate::runtime::daemon::owner_client(
                ClientPolicy::tui(),
                owner,
                TerminalLaneBudget::CONNECT_MS,
            )
            .map_err(|error| map_terminal_error(&error))?;
            entry.insert(lane.client)
        }
    };
    crate::runtime::daemon::rearm_lane(
        client,
        TerminalLaneBudget::for_action(TerminalAction::Resume),
    );
    let payload = serde_json::to_value(TerminalRequest::Resume {
        terminal: terminal.clone(),
        after_offset,
    })
    .expect("terminal request is serializable");
    let reply = client.request(DaemonRequest::Terminal {
        action: TerminalAction::Resume,
        payload,
    });
    match reply {
        Ok(DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) => {
            decode_terminal_poll(&body)
        }
        Err(error) => {
            lanes.remove(&owner);
            Err(map_terminal_error(&error))
        }
    }
}

struct LifecycleSnapshot {
    workspace_id: WorkspaceId,
    root_worktree_id: usagi_core::domain::id::WorktreeId,
    revision: u64,
    sessions: Vec<ManagedSession>,
    agent_resumes: BTreeMap<SessionId, ProviderResumeProjection>,
    session_roles: BTreeMap<SessionId, SessionRoleProjection>,
    root_agent_phase: Option<usagi_core::domain::session_lifecycle::AgentPhase>,
}

impl LifecycleSnapshot {
    /// Sessions the sidebar lists: usable `Available` checkouts, `Failed`
    /// reservations, and `Deleting` rows whose teardown is still running. A
    /// `Failed` row still owns its name, so listing it is what lets a client see
    /// and remove it; a `Deleting` row is the visible half of an accepted
    /// removal, which the daemon's teardown worker finishes asynchronously and
    /// which therefore lasts as long as the worktree takes to remove. Capability
    /// gating (attach vs remove) is derived per row from its lifecycle, so
    /// neither row is attachable and a `Deleting` row cannot be removed again.
    /// The reservation states (`Creating` / `Initializing`) stay hidden: they are
    /// bounded by one request and have their own pending-row treatment.
    fn listed_sessions(&self) -> impl Iterator<Item = &ManagedSession> {
        use usagi_core::domain::session_lifecycle::SessionLifecycle;
        self.sessions.iter().filter(|session| {
            matches!(
                session.lifecycle,
                SessionLifecycle::Available | SessionLifecycle::Failed | SessionLifecycle::Deleting
            )
        })
    }

    /// Lifecycle projection for the listed rows, keyed by stable identity. A
    /// `Failed` row carries its safe failure summary; other rows carry `None`.
    fn session_lifecycles(&self) -> BTreeMap<SessionId, SessionLifecycleProjection> {
        self.listed_sessions()
            .map(|session| {
                (
                    session.session_id,
                    SessionLifecycleProjection {
                        lifecycle: session.lifecycle,
                        failure_stage: session
                            .failure
                            .as_ref()
                            .map(|failure| failure.stage.clone()),
                        failure_summary: session
                            .failure
                            .as_ref()
                            .map(|failure| failure.summary.clone()),
                    },
                )
            })
            .collect()
    }

    /// Sessions currently pinned with keep-alive in this lifecycle snapshot.
    fn session_keep_alives(&self) -> std::collections::BTreeSet<SessionId> {
        self.listed_sessions()
            .filter(|session| session.keep_alive)
            .map(|session| session.session_id)
            .collect()
    }

    fn project(
        &self,
        workspace: &Workspace,
        legacy: &usagi_core::domain::workspace_state::WorkspaceState,
    ) -> Vec<SessionRecord> {
        self.listed_sessions()
            .map(|session| {
                // Lifecycle is daemon-authoritative, but `state.json` remains
                // the durable home of UI-only annotations.  Retain a matching
                // record wholesale and only replace its physical identity.
                let mut record = legacy
                    .sessions
                    .iter()
                    .find(|record| record.name == session.name)
                    .cloned()
                    .unwrap_or_else(|| SessionRecord {
                        name: session.name.clone(),
                        display_name: None,
                        origin: SessionOrigin::Unknown,
                        started_from: None,
                        root: workspace
                            .path
                            .join(".usagi")
                            .join("sessions")
                            .join(&session.name),
                        created_at: session.changed_at,
                        last_active: None,
                        notes: Scratchpad::default(),
                        prs: Vec::new(),
                    });
                if let Some(name) = legacy.session_display_names.get(&session.session_id) {
                    record.display_name = Some(name.clone());
                }
                if let Some(notes) = legacy.session_notes.get(&session.session_id) {
                    record.notes.clone_from(notes);
                }
                record.root = workspace
                    .path
                    .join(".usagi")
                    .join("sessions")
                    .join(&session.name);
                record
            })
            .collect()
    }
}

fn lifecycle_snapshot(value: &serde_json::Value) -> Result<LifecycleSnapshot, String> {
    let result = (|| {
        let snapshot = <SessionListSnapshot as serde::Deserialize>::deserialize(value)
            .map_err(|error| format!("invalid daemon session snapshot: {error}"))?;
        let agent_resumes = snapshot
            .sessions
            .iter()
            .filter_map(|item| {
                item.runtime.as_ref().map(|runtime| {
                    (
                        item.session.session_id,
                        runtime.provider_resume_projection(),
                    )
                })
            })
            .collect();
        let session_roles = snapshot
            .sessions
            .iter()
            .map(|item| {
                (
                    item.session.session_id,
                    SessionRoleProjection {
                        director_continuation: item
                            .runtime
                            .as_ref()
                            .and_then(|runtime| runtime.director_continuation),
                        creator_continuation: item
                            .runtime
                            .as_ref()
                            .and_then(|runtime| runtime.creator_continuation),
                        role_id: item.session.role_id.clone(),
                        role_summary: item.role_summary.clone(),
                        parent_session_id: item.session.parent_session_id,
                        agent_status: item
                            .runtime
                            .as_ref()
                            .and_then(|runtime| runtime.agent_status),
                        agent_phase: item.runtime.as_ref().map(|runtime| runtime.agent_phase),
                    },
                )
            })
            .collect();
        let sessions = snapshot
            .sessions
            .into_iter()
            .map(|item| item.session.into())
            .collect::<Vec<_>>();
        validate_unique_session_ids(&sessions)?;
        Ok(LifecycleSnapshot {
            workspace_id: snapshot.workspace_id,
            root_worktree_id: snapshot.root_worktree_id,
            revision: snapshot.revision,
            sessions,
            agent_resumes,
            session_roles,
            root_agent_phase: snapshot.root_agent_phase,
        })
    })();
    record_lifecycle_snapshot_error(&result);
    result
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=lifecycle_parser_projection_and_safe_error_mapping_cover_every_branch
fn record_lifecycle_snapshot_error(result: &Result<LifecycleSnapshot, String>) {
    if let Err(error) = result {
        // The daemon snapshot contains no user-supplied argv or environment.
        // Persist only the schema error, never the raw IPC body.
        ErrorLog::record(&format!("daemon lifecycle snapshot rejected: {error}"));
    }
}

fn create_session_payload(
    name: &str,
    role_id: Option<&usagi_core::domain::role::RoleId>,
    base_ref: Option<&str>,
    github_source: Option<&usagi_core::domain::github_source::GitHubSourceRef>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({"role": role_id});
    if !name.is_empty() {
        payload["name"] = serde_json::json!(name);
    }
    if let Some(base_ref) = base_ref {
        payload["base_ref"] = serde_json::json!(base_ref);
    }
    if let Some(source) = github_source {
        payload[source.kind.as_str()] = serde_json::json!(source.wire_value());
    }
    payload
}

fn extract_created_session(body: &serde_json::Value) -> Option<String> {
    body.get("created_session")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn build_session_command_wire(
    command: SessionCommand,
) -> Result<(SessionAction, serde_json::Value), String> {
    match command {
        SessionCommand::Create {
            name,
            role_id,
            base_ref,
            github_source,
        } => Ok((
            SessionAction::Create,
            create_session_payload(
                &name,
                role_id.as_ref(),
                base_ref.as_deref(),
                github_source.as_ref(),
            ),
        )),
        SessionCommand::List => Ok((SessionAction::List, serde_json::json!({}))),
        // A change summary cannot be decoded as a lifecycle snapshot.
        SessionCommand::Overview => {
            Err("session overview requires the TUI overview port".to_owned())
        }
        SessionCommand::Resume { .. } => {
            // Resume spawns a runtime the caller must attach to. Only the
            // controller's `ResumeAgent` effect owns that pending pane, so
            // this attach-less port refuses instead of spawning blindly.
            Err("session resume must be handled by the TUI".to_owned())
        }
        SessionCommand::Sleep { name } => {
            Ok((SessionAction::Sleep, serde_json::json!({"name": name})))
        }
        SessionCommand::SleepAll => Ok((SessionAction::Sleep, serde_json::json!({"all": true}))),
        SessionCommand::KeepAlive { name, keep_alive } => Ok((
            SessionAction::KeepAlive,
            serde_json::json!({"name": name, "keep_alive": keep_alive}),
        )),
        SessionCommand::Cache { apply, status } => Ok((
            SessionAction::Cache,
            serde_json::json!({"apply": apply, "status": status}),
        )),
        SessionCommand::SelectRemove { .. } => {
            Err("session selection must be handled by the TUI".to_owned())
        }
        SessionCommand::Cleanup => Err("session cleanup must be handled by the TUI".to_owned()),
        SessionCommand::Remove {
            name,
            force,
            force_delete_branch,
            purge_orphan,
        } => Ok((
            SessionAction::Remove,
            remove_session_payload(&name, force, force_delete_branch, purge_orphan),
        )),
    }
}

fn format_session_command_message(
    action: SessionAction,
    operation_id: &str,
    revision: u64,
    body: &serde_json::Value,
) -> String {
    match action {
        SessionAction::KeepAlive => {
            let name = body
                .get("keep_alive_session")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("session");
            let enabled = body
                .get("keep_alive")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if enabled {
                format!("Keep-alive enabled for {name}")
            } else {
                format!("Keep-alive disabled for {name}")
            }
        }
        SessionAction::Sleep => {
            let slept = body
                .get("slept")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let is_all = body
                .get("all")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if is_all {
                let skipped = body
                    .get("skipped_sessions")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if skipped > 0 {
                    format!("Slept {slept} idle Agent(s) ({skipped} session(s) skipped)")
                } else {
                    format!("Slept {slept} idle Agent(s)")
                }
            } else if slept == 0 {
                "No idle Agents to sleep".to_owned()
            } else {
                format!("Slept {slept} idle Agent(s)")
            }
        }
        SessionAction::Cache => format_session_cache_notice(body),
        _ => format!("completed operation {operation_id} (revision {revision})"),
    }
}

fn format_session_cache_notice(body: &serde_json::Value) -> String {
    let state = body.get("state").and_then(serde_json::Value::as_str);
    let mode = if body
        .get("apply")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        "apply"
    } else {
        "dry-run"
    };
    match state {
        Some("idle") => "Session cache: idle".to_owned(),
        Some("queued") => format!("Session cache ({mode}) queued; run `session cache --status`"),
        Some("running") => format!("Session cache ({mode}) running"),
        Some("failed") => {
            let reason = body
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(usagi_core::domain::presentation_text::sanitize_presentation_line)
                .filter(|text| !text.is_empty());
            match reason {
                Some(reason) => format!("Session cache failed: {reason}"),
                None => "Session cache failed".to_owned(),
            }
        }
        Some("completed") => format_completed_cache_result(mode, body.get("result")),
        _ => "Session cache command completed".to_owned(),
    }
}

fn format_completed_cache_result(mode: &str, result: Option<&serde_json::Value>) -> String {
    let Some(result) = result else {
        return format!("Session cache ({mode}) completed");
    };
    match result.get("mode").and_then(serde_json::Value::as_str) {
        Some("apply") => {
            let removed = result
                .get("removed")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let bytes = result
                .get("removed_bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let deferred = result
                .get("deferred")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            format!("Session cache applied: {removed} removed ({bytes} bytes, {deferred} deferred)")
        }
        Some("dry_run") => {
            let enabled = result
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if !enabled {
                return "Session cache dry-run: disabled (configure paths in Workspace Config)"
                    .to_owned();
            }
            let candidates = result
                .get("candidates")
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len);
            let total_bytes = result
                .get("total_bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            format!("Session cache dry-run: {candidates} candidate(s), {total_bytes} bytes")
        }
        _ => format!("Session cache ({mode}) completed"),
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_session_completion_contract
impl SessionCommandPort for DaemonSessionCommandPort {
    fn rename(
        &self,
        workspace: &Workspace,
        session: SessionId,
        name: &str,
    ) -> Result<SessionCommandResult, String> {
        let snapshot = request_lifecycle_snapshot(None).map_err(LifecycleRequestError::reason)?;
        rename_session_display_name(workspace, &snapshot, session, name)?;
        session_snapshot_result("Session renamed.", &snapshot, workspace)
    }

    fn execute(
        &self,
        workspace: &Workspace,
        _selected: Option<&usagi_core::domain::session::SessionRecord>,
        command: SessionCommand,
    ) -> Result<SessionCommandResult, String> {
        let (action, payload) = build_session_command_wire(command)?;
        let operation_id = usagi_core::domain::id::OperationId::new().to_string();
        let mut client = crate::runtime::daemon::policy_client(
            usagi_core::infrastructure::client::ClientPolicy::tui_session(action),
        )
        .map_err(|error| format!("daemon unavailable: {error}"))?;
        let reply = client
            .request(DaemonRequest::Session {
                action,
                operation_id,
                payload,
            })
            .map_err(daemon_error_reason)?;
        match reply {
            DaemonReply::Accepted {
                operation_id,
                revision,
                body,
            } => {
                let message =
                    format_session_command_message(action, &operation_id, revision, &body);
                if action == SessionAction::Cache {
                    return Ok(SessionCommandResult::message(message));
                }
                let snapshot = lifecycle_snapshot(&body)?;
                if action == SessionAction::Create {
                    created_session_hook(&body, &operation_id, revision)?;
                }
                let mut result = session_snapshot_result(message, &snapshot, workspace)?;
                if action == SessionAction::Create {
                    result.created_session = extract_created_session(&body);
                }
                Ok(result)
            }
            DaemonReply::Ok(value) => {
                if action == SessionAction::Cache {
                    return Ok(SessionCommandResult::message(format_session_cache_notice(
                        &value,
                    )));
                }
                let message = match action {
                    SessionAction::KeepAlive | SessionAction::Sleep => {
                        format_session_command_message(action, "", 0, &value)
                    }
                    _ => "daemon snapshot refreshed".to_owned(),
                };
                let snapshot = lifecycle_snapshot(&value)?;
                session_snapshot_result(message, &snapshot, workspace)
            }
        }
    }
}

/// Verify the incarnation against the daemon before changing only UI metadata.
fn rename_session_display_name(
    workspace: &Workspace,
    snapshot: &LifecycleSnapshot,
    session: SessionId,
    name: &str,
) -> Result<(), String> {
    if !snapshot.sessions.iter().any(|candidate| {
        candidate.session_id == session
            && candidate.lifecycle
                == usagi_core::domain::session_lifecycle::SessionLifecycle::Available
    }) {
        return Err("This session is no longer available.".to_owned());
    }
    usagi_tui::usecase::session_rename::save(
        &WorkspaceStateStore::new(&workspace.path),
        session,
        name,
        Utc::now(),
    )
    .map_err(str::to_owned)
}

/// Validate the daemon-owned final hook that ends a `session create` loading
/// wave.  A snapshot by itself is not sufficient here: a delayed or unrelated
/// accepted response must not clear the pending skeleton for this operation.
fn created_session_hook(
    value: &serde_json::Value,
    operation_id: &str,
    revision: u64,
) -> Result<(), String> {
    let hook = value
        .get("hook")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "daemon create completion hook is missing".to_owned())?;
    let kind = hook.get("kind").and_then(serde_json::Value::as_str);
    let hook_operation = hook.get("operation_id").and_then(serde_json::Value::as_str);
    let hook_revision = hook.get("revision").and_then(serde_json::Value::as_u64);
    if kind == Some("session.created")
        && hook_operation == Some(operation_id)
        && hook_revision == Some(revision)
    {
        Ok(())
    } else {
        Err("daemon create completion hook does not match the operation".to_owned())
    }
}

/// Why a lifecycle snapshot could not be read.
///
/// Every surface but one shows a single line ([`LifecycleRequestError::reason`]).
/// Opening a workspace is the exception: it must tell a daemon that refuses the
/// declared workspace apart from a daemon that is merely unavailable, because
/// only the first one is a workspace the user has to switch to.
enum LifecycleRequestError {
    Connect(ClientError),
    Request(ClientError),
    Decode(String),
}

impl LifecycleRequestError {
    fn reason(self) -> String {
        match self {
            Self::Connect(error) => format!("daemon unavailable: {error}"),
            Self::Request(error) => daemon_error_reason(error),
            Self::Decode(reason) => reason,
        }
    }

    /// Whether the daemon could not be reached at all, as opposed to answering.
    ///
    /// Only this case is worth keeping an entry screen open for: the same
    /// workspace becomes openable again once a daemon answers, so the switcher
    /// shows the reason and stays up. A decode failure or a typed error means the
    /// daemon *did* answer, and waiting does not change the outcome.
    fn is_daemon_unreachable(&self) -> bool {
        match self {
            Self::Connect(error) | Self::Request(error) => error.is_transport_failure(),
            Self::Decode(_) => false,
        }
    }

    /// The workspace-fence refusal behind this failure, if the daemon answered
    /// that it does not serve the workspace this client declared.
    fn workspace_refusal(&self) -> Option<&usagi_core::infrastructure::ipc::ProtocolError> {
        let (Self::Connect(ClientError::Protocol(error))
        | Self::Request(ClientError::Protocol(error))) = self
        else {
            return None;
        };
        usagi_core::infrastructure::ipc::is_workspace_mismatch(error).then_some(error)
    }
}

/// Overview の session command port を workspace 起動ごとに新しく作る合成側 factory。
///
/// screen graph（Welcome→Open / Recent）は 1 ループで複数の workspace を順に開くため、
/// daemon の revision state を持ち越さないよう port を都度生成する。
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_session_completion_contract
fn request_lifecycle_snapshot(
    selected_workspace: Option<&Path>,
) -> Result<LifecycleSnapshot, LifecycleRequestError> {
    let mut client: Box<dyn DaemonClient> = match selected_workspace {
        Some(root) => Box::new(
            crate::runtime::daemon::policy_client_for_selected_workspace(
                usagi_core::infrastructure::client::ClientPolicy::tui(),
                root,
            )
            .map_err(LifecycleRequestError::Connect)?,
        ),
        None => Box::new(
            crate::runtime::daemon::policy_client(
                usagi_core::infrastructure::client::ClientPolicy::tui(),
            )
            .map_err(LifecycleRequestError::Connect)?,
        ),
    };
    match client
        .request(DaemonRequest::Session {
            action: SessionAction::List,
            operation_id: usagi_core::domain::id::OperationId::new().to_string(),
            payload: serde_json::json!({}),
        })
        .map_err(LifecycleRequestError::Request)?
    {
        DaemonReply::Ok(value) => lifecycle_snapshot(&value).map_err(LifecycleRequestError::Decode),
        DaemonReply::Accepted { .. } => Err(LifecycleRequestError::Decode(
            "daemon returned an invalid lifecycle snapshot response".to_owned(),
        )),
    }
}

/// The error [`WorkspaceLoader::open`] reports when the daemon cannot describe
/// the workspace being opened.
///
/// A workspace-fence refusal becomes [`std::io::ErrorKind::PermissionDenied`],
/// which is the entry screen's contract for "this daemon does not serve that
/// workspace": it stays on the current screen and shows this message instead of
/// tearing the TUI down. The message keeps the daemon's own wording — it names
/// the workspace that *is* served — and adds the one recovery step, because a
/// data directory has one daemon and that daemon has one workspace.
fn workspace_open_error(error: LifecycleRequestError, opened: &Path) -> std::io::Error {
    if let Some(refusal) = error.workspace_refusal() {
        return std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "cannot open {opened}: {message}. Stop it with `usagi daemon stop`, then start usagi in {opened}.",
                opened = opened.display(),
                message = refusal.message,
            ),
        );
    }
    // An unreachable daemon is tagged so entry screens can keep the TUI up and
    // show the reason instead of collapsing to the shell
    // (`usagi_tui::usecase::application::open_failure_notice`). A daemon that
    // answered — with a decode failure or a typed error — is not this case: the
    // workspace is not openable for a reason waiting will not fix.
    if error.is_daemon_unreachable() {
        return std::io::Error::new(std::io::ErrorKind::NotConnected, error.reason());
    }
    io_error(error.reason())
}

fn tui_error_entry(action: &str, reason: &str) -> String {
    format!("tui failed: action={action} error={reason}")
}

struct CrosstermTerminal {
    out: std::io::Stdout,
    input: EventPump<CrosstermSource, NoBackend<()>>,
    input_started: Instant,
    renderer: FrameRenderer,
    /// live-terminal `Ctrl-O` prefix の SSoT。leader を保持して follow-up を
    /// [`Key::Live`] へ翻訳する。`Ctrl-O` 以外は passthrough として従来の
    /// `Key` マッピングに委ねるため、live terminal への passthrough を壊さない。
    live_input: LiveInputClassifier,
    /// Input observed by an interruptible transition but not owned by it.
    /// `read_key` drains this queue before polling the input pump.
    deferred_input: VecDeque<Key>,
    /// The concrete OS adapter is owned by the composition root. Selection
    /// commands receive it through the TUI clipboard port rather than creating
    /// subprocesses in presentation code.
    clipboard: PlatformClipboard,
}

struct PersistentSettingsPort {
    storage: Storage,
    workspace: Option<WorkspaceSettingsStore>,
}

impl PersistentSettingsPort {
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=global_modal_mode_survives_a_new_tui_settings_port
    fn open() -> std::io::Result<Self> {
        Ok(Self {
            storage: Storage::new(crate::runtime::daemon::prepare_private_data_dir()?),
            workspace: None,
        })
    }

    fn workspace_view(mut global: Settings, mut local: LocalSettings) -> Settings {
        // Only launch merges environment bindings. Config counts and edits
        // the raw workspace bindings before and after a preferences save.
        global.env = std::mem::take(&mut local.env);
        global.with_local(&local)
    }

    fn write_config(
        &self,
        scope: SettingsScope,
        saved: Option<&Settings>,
        draft: &Settings,
    ) -> std::io::Result<Settings> {
        match scope {
            SettingsScope::Global => {
                let _lock = self.storage.lock().map_err(io_error)?;
                let latest = self.storage.load_settings().map_err(io_error)?;
                let merged = latest.with_config_changes(saved, draft);
                self.storage.save_settings(&merged).map_err(io_error)?;
                Ok(merged)
            }
            SettingsScope::Workspace => {
                let workspace = self
                    .workspace
                    .as_ref()
                    .ok_or_else(|| io_error("workspace settings require an opened workspace"))?;
                let _lock = workspace.lock().map_err(io_error)?;
                let global = self.storage.load_settings().map_err(io_error)?;
                let latest = workspace.load().map_err(io_error)?;
                let merged = latest.with_config_changes(saved, draft);
                workspace.save(&merged).map_err(io_error)?;
                Ok(Self::workspace_view(global, merged))
            }
        }
    }
}

impl SettingsPort for PersistentSettingsPort {
    fn background_operations(&self) -> bool {
        true
    }

    fn select_workspace(&mut self, workspace_root: &Path) -> std::io::Result<()> {
        self.workspace = Some(WorkspaceSettingsStore::new(workspace_root));
        Ok(())
    }

    fn read(&mut self, scope: SettingsScope) -> std::io::Result<Settings> {
        Ok(match scope {
            SettingsScope::Global => self.storage.load_settings().map_err(io_error)?,
            SettingsScope::Workspace => {
                let global = self.storage.load_settings().map_err(io_error)?;
                let local = self
                    .workspace
                    .as_ref()
                    .map(WorkspaceSettingsStore::load)
                    .transpose()
                    .map_err(io_error)?
                    .unwrap_or_default();
                Self::workspace_view(global, local)
            }
        })
    }

    fn save(&mut self, scope: SettingsScope, settings: &Settings) -> std::io::Result<()> {
        self.write_config(scope, None, settings).map(drop)
    }

    fn save_config(
        &mut self,
        scope: SettingsScope,
        saved: &Settings,
        draft: &Settings,
    ) -> std::io::Result<Settings> {
        self.write_config(scope, Some(saved), draft)
    }

    fn save_environment(
        &mut self,
        scope: SettingsScope,
        environment: &EnvBindings,
    ) -> std::io::Result<()> {
        match scope {
            SettingsScope::Global => {
                let _lock = self.storage.lock().map_err(io_error)?;
                let mut latest = self.storage.load_settings().map_err(io_error)?;
                latest.env.clone_from(environment);
                self.storage.save_settings(&latest).map_err(io_error)?;
            }
            SettingsScope::Workspace => {
                let workspace = self
                    .workspace
                    .as_ref()
                    .ok_or_else(|| io_error("workspace settings require an opened workspace"))?;
                let _lock = workspace.lock().map_err(io_error)?;
                let mut latest = workspace.load().map_err(io_error)?;
                latest.env.clone_from(environment);
                workspace.save(&latest).map_err(io_error)?;
            }
        }
        Ok(())
    }

    fn read_workspace_setup_commands(&mut self) -> std::io::Result<Vec<String>> {
        let workspace = self
            .workspace
            .as_ref()
            .ok_or_else(|| io_error("session setup requires an opened workspace"))?;
        WorkspaceSessionConfig::load(workspace.workspace_root())
            .map(|config| config.setup_commands().to_vec())
            .map_err(io_error)
    }

    fn save_workspace_setup_commands(&mut self, commands: &[String]) -> std::io::Result<()> {
        let workspace = self
            .workspace
            .as_ref()
            .ok_or_else(|| io_error("session setup requires an opened workspace"))?;
        WorkspaceSessionConfig::save_setup_commands(workspace.workspace_root(), commands)
            .map_err(io_error)
    }

    fn read_workspace_cache_cleanup(
        &mut self,
    ) -> std::io::Result<usagi_core::domain::session_cache::SessionCachePolicy> {
        let workspace = self
            .workspace
            .as_ref()
            .ok_or_else(|| io_error("session cache cleanup requires an opened workspace"))?;
        WorkspaceSessionConfig::load(workspace.workspace_root())
            .map(|config| config.cache_cleanup().clone())
            .map_err(io_error)
    }

    fn save_workspace_cache_cleanup(
        &mut self,
        policy: &usagi_core::domain::session_cache::SessionCachePolicy,
    ) -> std::io::Result<()> {
        let workspace = self
            .workspace
            .as_ref()
            .ok_or_else(|| io_error("session cache cleanup requires an opened workspace"))?;
        WorkspaceSessionConfig::save_cache_cleanup(workspace.workspace_root(), policy)
            .map_err(io_error)
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
impl Terminal for CrosstermTerminal {
    fn size(&mut self) -> std::io::Result<(usize, usize)> {
        let (cols, rows) = terminal::size()?;
        Ok((rows as usize, cols as usize))
    }

    fn draw(&mut self, frame: &[String]) -> std::io::Result<()> {
        let (height, width) = self.size()?;
        let diff = self
            .renderer
            .render(Frame::from_lines(width, height, frame));
        if diff.clear_surface {
            queue!(
                self.out,
                cursor::MoveTo(0, 0),
                terminal::Clear(terminal::ClearType::All)
            )?;
        }
        for span in diff.spans {
            queue!(
                self.out,
                cursor::MoveTo(
                    u16::try_from(span.column).expect("terminal width came from crossterm"),
                    u16::try_from(span.row).expect("terminal height came from crossterm")
                )
            )?;
            write!(self.out, "{}", span.text)?;
        }
        if let Some((row, column)) = diff.input_cursor {
            queue!(
                self.out,
                cursor::MoveTo(
                    u16::try_from(column).expect("terminal width came from crossterm"),
                    u16::try_from(row).expect("terminal height came from crossterm")
                )
            )?;
        }
        self.out.flush()
    }

    fn wait(&mut self, duration: Duration) -> std::io::Result<()> {
        std::thread::sleep(duration);
        Ok(())
    }

    /// Wait out one animation frame on the input pump instead of sleeping, so a
    /// key pressed during the startup splash is observed instead of queued behind
    /// a `thread::sleep` (#556). Wake-up ticks are the pump's own cadence and are
    /// swallowed here; only real input and a resize reach the caller.
    fn wait_for_key(&mut self, duration: Duration) -> std::io::Result<Option<Key>> {
        let deadline = Instant::now() + duration;
        loop {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            match self.input.next(self.input_started.elapsed())? {
                RuntimeEvent::Input(input) => {
                    let now = self.input_started.elapsed();
                    if let Some(key) = classify_terminal_input(&mut self.live_input, now, &input) {
                        return Ok(Some(key));
                    }
                }
                RuntimeEvent::Resize { .. } => {
                    self.renderer.reset_surface();
                    return Ok(Some(Key::Resize));
                }
                RuntimeEvent::Backend(()) | RuntimeEvent::Tick => {}
            }
        }
    }

    fn defer_key(&mut self, key: Key) {
        self.deferred_input.push_back(key);
    }

    fn leader_pending(&self) -> bool {
        self.live_input.leader_pending(self.input_started.elapsed())
    }

    fn read_key(&mut self) -> std::io::Result<Key> {
        if let Some(key) = self.deferred_input.pop_front() {
            return Ok(key);
        }
        loop {
            match self.input.next(self.input_started.elapsed())? {
                RuntimeEvent::Input(input) => {
                    let now = self.input_started.elapsed();
                    let was_pending = self.live_input.leader_pending(now);
                    if let Some(key) = classify_terminal_input(&mut self.live_input, now, &input) {
                        return Ok(key);
                    }
                    // Arming or clearing the `Ctrl-O` leader prefix swallows the
                    // key itself; return a wake-up so the footer badge updates immediately.
                    if self.live_input.leader_pending(now) != was_pending {
                        return Ok(Key::Other);
                    }
                }
                // A resize is reported as itself, not as a generic wake-up. The
                // frame loop used to treat the two identically and fired the
                // decision + session RPCs for both, so dragging a window edge
                // produced one daemon round trip per resize event (#551).
                RuntimeEvent::Resize { .. } => {
                    self.renderer.reset_surface();
                    return Ok(Key::Resize);
                }
                // Tick wakes the TUI while a background session command owns
                // the daemon port, so the pending skeleton can redraw.
                RuntimeEvent::Backend(()) | RuntimeEvent::Tick => return Ok(Key::Other),
            }
        }
    }

    fn copy_text(&mut self, text: &str) -> Result<(), String> {
        use usagi_tui::usecase::application::terminal_selection::ClipboardPort;
        self.clipboard.write_text(text)
    }
}

fn io_error(error: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

pub(crate) fn resolve_workspace_path(path: &Path) -> std::io::Result<PathBuf> {
    let resolved = std::fs::canonicalize(path)?;
    validate_workspace_directory(&resolved)?;
    Ok(resolved)
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=workspace_directory_validation_projects_metadata_errors
fn validate_workspace_directory(path: &Path) -> std::io::Result<()> {
    if !std::fs::metadata(path)?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("workspace path is not a directory: {}", path.display()),
        ));
    }
    Ok(())
}

/// Determine whether a registered workspace directory is absent without
/// turning an unreadable path into cleanup authority.
fn workspace_directory_missing(path: &Path) -> std::io::Result<bool> {
    classify_workspace_directory(std::fs::metadata(path))
}

fn classify_workspace_directory(
    metadata: std::io::Result<std::fs::Metadata>,
) -> std::io::Result<bool> {
    match metadata {
        Ok(metadata) => Ok(!metadata.is_dir()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

/// Filter the picker snapshot without mutating registrations. An inconclusive
/// metadata error leaves the project selectable so opening it can report why.
fn visible_workspaces(storage: &Storage) -> std::io::Result<Vec<Workspace>> {
    Ok(classify_registrations(storage)?.0)
}

fn classify_registrations(storage: &Storage) -> std::io::Result<(Vec<Workspace>, Vec<Workspace>)> {
    Ok(storage
        .load_workspaces()
        .map_err(io_error)?
        .into_iter()
        .partition(|workspace| !workspace_directory_missing(&workspace.path).unwrap_or(false)))
}

/// Classify what currently exists at `path` for New-project pre-validation.
/// Metadata is resolved through symlinks; anything unreadable (including a
/// missing path or a broken link) is treated as [`WorkspaceProbe::Missing`],
/// and the subsequent clone/register would surface any deeper IO failure.
fn probe_path(path: &Path) -> workspace_usecase::WorkspaceProbe {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => workspace_usecase::WorkspaceProbe::Directory,
        Ok(_) => workspace_usecase::WorkspaceProbe::NonDirectory,
        Err(_) => workspace_usecase::WorkspaceProbe::Missing,
    }
}

fn session_snapshot_result(
    message: impl Into<String>,
    snapshot: &LifecycleSnapshot,
    workspace: &Workspace,
) -> Result<SessionCommandResult, String> {
    // Align the identities with the listed rows (`project` lists the same set),
    // so a `Failed` row joins its stable ID and can be removed. Terminal/Agent
    // scopes still filter to `Available` at their own call sites.
    let session_ids = snapshot
        .listed_sessions()
        .map(|session| session.session_id)
        .collect();
    let legacy = match load_workspace_notes(&workspace.path, snapshot) {
        Ok(state) => state,
        Err(error) => return Err(error.to_string()),
    };
    Ok(SessionCommandResult {
        message: message.into(),
        sessions: Some(snapshot.project(workspace, &legacy)),
        session_ids: Some(session_ids),
        agent_resumes: Some(snapshot.agent_resumes.clone()),
        session_lifecycles: Some(snapshot.session_lifecycles()),
        session_roles: Some(snapshot.session_roles.clone()),
        root_agent_phase: snapshot.root_agent_phase,
        revision: Some(snapshot.revision),
        notes_updated_at: Some(legacy.updated_at),
        created_session: None,
        session_keep_alives: Some(snapshot.session_keep_alives()),
    })
}

fn load_workspace_state(
    path: &Path,
) -> std::io::Result<usagi_core::domain::workspace_state::WorkspaceState> {
    WorkspaceStateStore::new(path)
        .load()
        .map_err(io_error)
        .map(Option::unwrap_or_default)
}

/// Read annotations once per snapshot and import old notes only for a newly
/// observed, available session incarnation. The background snapshot pump owns IO.
fn load_workspace_notes(
    root: &Path,
    lifecycle: &LifecycleSnapshot,
) -> std::io::Result<usagi_core::domain::workspace_state::WorkspaceState> {
    let mut state = load_workspace_state(root)?;
    for session in lifecycle.listed_sessions().filter(|session| {
        session.lifecycle == usagi_core::domain::session_lifecycle::SessionLifecycle::Available
    }) {
        if let std::collections::btree_map::Entry::Vacant(entry) =
            state.session_notes.entry(session.session_id)
        {
            let worktree = root.join(".usagi").join("sessions").join(&session.name);
            // A damaged legacy store belongs to this session. Keep its entry
            // uninitialized so saving cannot replace unreadable data, while
            // other sessions and the workspace remain usable.
            if let Ok(notes) = usagi_core::infrastructure::session_notes::load(
                root,
                session.session_id,
                &session.name,
                &worktree,
            ) {
                entry.insert(notes);
            }
        }
    }
    Ok(state)
}

struct FsWorkspaceLoader {
    storage: Storage,
    // The same path can be registered again while an old TUI still holds its deck.
    registration_times: BTreeMap<PathBuf, chrono::DateTime<Utc>>,
    create_completion: Option<mpsc::Receiver<WorkspaceCreateCompletion>>,
    registry_refresh_completion: Option<mpsc::Receiver<std::io::Result<Vec<Workspace>>>>,
}

impl FsWorkspaceLoader {
    fn new(storage: Storage) -> Self {
        Self {
            storage,
            registration_times: BTreeMap::new(),
            create_completion: None,
            registry_refresh_completion: None,
        }
    }

    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=direct_workspace_production_composition_contract
    fn open_default() -> std::io::Result<Self> {
        Ok(Self::new(Storage::open_default().map_err(io_error)?))
    }

    fn verify_workspace(&self, path: &Path) -> std::io::Result<()> {
        use usagi_core::infrastructure::workspace_state;
        workspace_state::recorded(&self.storage.dir().join("daemon"), path)
            .and_then(|record| record.map(|state| state.verify()).transpose())
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::PermissionDenied, error))?;
        if self.registration_times.contains_key(path)
            && !self
                .storage
                .load_workspaces()
                .map_err(io_error)?
                .iter()
                .any(|registered| {
                    registered.path == path && self.is_current_registration(registered)
                })
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Project registration changed. Close the old project tabs and reopen.",
            ));
        }
        Ok(())
    }

    fn is_current_registration(&self, workspace: &Workspace) -> bool {
        self.registration_times.get(&workspace.path) == Some(&workspace.created_at)
    }

    fn remember_open(&mut self, workspace: &Workspace) {
        self.registration_times
            .insert(workspace.path.clone(), workspace.created_at);
    }

    fn forget_registrations(&mut self, removed: &[PathBuf]) {
        // A completed Add refresh from an earlier deck may still be queued.
        self.registry_refresh_completion = None;
        for path in removed {
            self.registration_times.remove(path);
        }
    }

    fn initialize_workspace_settings(&self, path: &Path) -> std::io::Result<()> {
        let defaults = match self.storage.load_settings() {
            Ok(settings) => settings,
            // Let Home use its fallback without pinning it as the local
            // defaults. A later open can initialize from repaired settings.
            Err(error) if error.is::<serde_json::Error>() => return Ok(()),
            Err(error) => return Err(io_error(error)),
        };
        WorkspaceSettingsStore::new(path)
            .initialize(&LocalSettings::from(&defaults))
            .map_err(io_error)
    }

    fn runtime_snapshot(
        workspace: Workspace,
        lifecycle: LifecycleSnapshot,
    ) -> std::io::Result<WorkspaceSnapshot> {
        let mut state = load_workspace_notes(&workspace.path, &lifecycle)?;
        let workspace_id = lifecycle.workspace_id;
        // Identities align with the listed rows (`project` lists the same set),
        // so a `Failed` row shows on the first frame with a removable action.
        let session_ids = lifecycle
            .listed_sessions()
            .map(|session| session.session_id)
            .collect();
        let session_lifecycles = lifecycle.session_lifecycles();
        let session_keep_alives = lifecycle.session_keep_alives();
        let configured_models = load_configured_agent_models(&workspace.path);
        state.sessions = lifecycle.project(&workspace, &state);
        Ok(WorkspaceSnapshot::with_runtime_projection(
            workspace,
            state,
            workspace_id,
            session_ids,
            lifecycle.agent_resumes,
            session_lifecycles,
        )
        .with_session_keep_alives(session_keep_alives)
        .with_session_roles(lifecycle.session_roles)
        .with_root_agent_phase(lifecycle.root_agent_phase)
        .with_configured_agent_models(configured_models))
    }
}

fn load_configured_agent_models(
    workspace_root: &Path,
) -> usagi_tui::usecase::agent_command::ConfiguredAgentModels {
    let config =
        usagi_core::infrastructure::runtime_model::WorkspaceAgentConfig::read(workspace_root);
    let entries = usagi_core::domain::settings::DefaultModel::ALL
        .into_iter()
        .map(|cli| {
            let models = config
                .models(cli.profile_id())
                .iter()
                .filter_map(|raw| usagi_core::domain::agent::ModelSelector::new(raw.clone()).ok())
                .collect();
            (cli, models)
        });
    usagi_tui::usecase::agent_command::ConfiguredAgentModels::new(entries)
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_screen_graph_workspace_loader_contract
impl WorkspaceLoader for FsWorkspaceLoader {
    fn background_operations(&self) -> bool {
        true
    }

    fn directory_names(&mut self, parent: &Path) -> std::io::Result<Vec<String>> {
        child_directory_names(parent)
    }

    fn open(&mut self, path: &Path) -> std::io::Result<WorkspaceSnapshot> {
        let path = resolve_workspace_path(path)?;
        self.verify_workspace(&path)?;
        let previous = crate::runtime::daemon::opened_workspace();
        // Declare the workspace being opened before anything else touches the
        // daemon: a running multi-tenant daemon selects or adopts this exact
        // workspace instead of answering with another tenant's sessions, and a
        // cold start binds the workspace being opened rather than this process's directory.
        // The refusal lands before any registry write or recent-list update, so a
        // workspace that cannot be shown is not recorded as opened either.
        let opened = crate::runtime::daemon::declare_opened_workspace(&path)?;
        let result = (|| {
            let lifecycle = request_lifecycle_snapshot(None)
                .map_err(|error| workspace_open_error(error, &opened))?;
            let workspace =
                workspace_usecase::open(&self.storage, &path, Utc::now()).map_err(io_error)?;
            // New workspaces copy Global's Agent / Memory defaults. For a
            // pre-existing registration from before workspace settings existed,
            // the first open performs the same one-time initialization. The store
            // never overwrites an existing workspace file.
            self.initialize_workspace_settings(&workspace.path)?;
            Self::runtime_snapshot(workspace, lifecycle)
        })();
        if let Ok(snapshot) = &result {
            self.remember_open(&snapshot.workspace);
        } else if let Some(previous) = previous {
            let _ = crate::runtime::daemon::declare_opened_workspace(&previous);
        }
        result
    }

    fn refresh(&mut self, path: &Path) -> std::io::Result<WorkspaceSnapshot> {
        let opened = resolve_workspace_path(path)?;
        self.verify_workspace(&opened)?;
        // Refresh is observational: selecting an inactive Garden cache queries
        // that workspace directly without mutating the process-wide
        // `OPENED_WORKSPACE` that background lanes and production ports observe.
        let lifecycle = request_lifecycle_snapshot(Some(&opened))
            .map_err(|error| workspace_open_error(error, &opened))?;
        let workspace = self
            .storage
            .load_workspaces()
            .map_err(io_error)?
            .into_iter()
            .find(|workspace| workspace.path == path || workspace.path == opened)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("workspace is no longer registered: {}", path.display()),
                )
            })?;
        Self::runtime_snapshot(workspace, lifecycle)
    }

    fn last_projects(
        &mut self,
    ) -> std::io::Result<Option<usagi_core::domain::recent::LastProjectSet>> {
        let mut projects = self.storage.load_last_projects().map_err(io_error)?;
        if let Some(last) = projects.as_mut() {
            let registered = visible_workspaces(&self.storage)?;
            last.retain_paths(|path| registered.iter().any(|workspace| workspace.path == path));
        }
        Ok(projects)
    }

    fn record_last_projects(
        &mut self,
        projects: &usagi_core::domain::recent::LastProjectSet,
    ) -> std::io::Result<()> {
        workspace_usecase::record_last_projects(&self.storage, projects, |w| {
            self.is_current_registration(w)
        })
        .map_err(io_error)
    }

    fn entry_projects(&mut self) -> std::io::Result<EntryProjects> {
        self.registration_times.clear();
        self.registry_refresh_completion = None;
        load_welcome_screen_data(&self.storage)
    }

    fn record_unite(&mut self, paths: &[PathBuf]) -> std::io::Result<()> {
        workspace_usecase::touch_unite(&self.storage, paths, Utc::now(), |w| {
            self.is_current_registration(w)
        })
        .map_err(io_error)
    }

    fn dispatch_registry_refresh(&mut self) -> std::io::Result<bool> {
        if self.registry_refresh_completion.is_some() {
            return Ok(false);
        }
        let storage_dir = self.storage.dir().to_path_buf();
        let (completion_tx, completion_rx) = mpsc::channel();
        thread::Builder::new()
            .name("workspace-registry-refresh".to_owned())
            .spawn(move || {
                let result = visible_workspaces(&Storage::new(storage_dir));
                let _ = completion_tx.send(result);
            })
            .map_err(io_error)?;
        self.registry_refresh_completion = Some(completion_rx);
        Ok(true)
    }

    fn take_registry_refresh(&mut self) -> Option<std::io::Result<Vec<Workspace>>> {
        let receiver = self.registry_refresh_completion.as_ref()?;
        match receiver.try_recv() {
            Ok(completion) => {
                self.registry_refresh_completion = None;
                Some(completion)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.registry_refresh_completion = None;
                Some(Err(io_error(
                    "workspace registry refresh stopped unexpectedly",
                )))
            }
        }
    }

    fn activate_prepared(&mut self, path: &Path) -> std::io::Result<()> {
        self.verify_workspace(path)?;
        crate::runtime::daemon::declare_opened_workspace(path).map(|_| ())
    }

    fn missing_paths(&mut self, paths: &[PathBuf]) -> std::io::Result<Vec<PathBuf>> {
        paths
            .iter()
            .filter_map(|path| match workspace_directory_missing(path) {
                Ok(true) => Some(Ok(path.clone())),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            })
            .collect()
    }

    fn cleanup_missing(&mut self, expected: &[Workspace]) -> std::io::Result<Vec<PathBuf>> {
        let removed =
            crate::runtime::workspace_forget::forget_registered(&self.storage, expected, true)?;
        self.forget_registrations(&removed);
        Ok(removed)
    }

    fn unregister(&mut self, expected: &[Workspace]) -> std::io::Result<Vec<PathBuf>> {
        let removed =
            crate::runtime::workspace_forget::forget_registered(&self.storage, expected, false)?;
        self.forget_registrations(&removed);
        Ok(removed)
    }

    fn dispatch_create(&mut self, effect: WorkspaceCreateEffect) -> std::io::Result<()> {
        if self.create_completion.is_some() {
            return Err(io_error("a workspace creation is already running"));
        }
        let storage_dir = self.storage.dir().to_path_buf();
        let (completion_tx, completion_rx) = mpsc::channel();
        thread::Builder::new()
            .name("workspace-create".to_owned())
            .spawn(move || {
                let mut loader = FsWorkspaceLoader::new(Storage::new(storage_dir));
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // Validate before directory, clone, or registry side effects.
                    let (kind, target): (workspace_usecase::NewWorkspaceKind, &Path) =
                        match &effect.request {
                            NewRequest::Clone { destination, .. } => {
                                (workspace_usecase::NewWorkspaceKind::Clone, destination)
                            }
                            NewRequest::Existing { path, .. } => {
                                (workspace_usecase::NewWorkspaceKind::Existing, path)
                            }
                        };
                    let probe = probe_path(target);
                    let resolved_existing = (kind == workspace_usecase::NewWorkspaceKind::Existing
                        && probe == workspace_usecase::WorkspaceProbe::Directory)
                        .then(|| resolve_workspace_path(target))
                        .transpose()?;
                    let registry_target = resolved_existing.as_deref().unwrap_or(target);
                    let registered = workspace_usecase::is_registered(
                        &loader.storage.load_workspaces().map_err(io_error)?,
                        registry_target,
                    );
                    workspace_usecase::preflight_new_workspace(kind, registered, probe)
                        .map_err(|error| io_error(error.message()))?;

                    let path = match &effect.request {
                        NewRequest::Clone {
                            repository,
                            destination,
                            branch,
                        } => {
                            let parent = destination
                                .parent()
                                .filter(|parent| !parent.as_os_str().is_empty())
                                .unwrap_or_else(|| Path::new("."));
                            let directory = destination
                                .file_name()
                                .and_then(|name| name.to_str())
                                .ok_or_else(|| {
                                    io_error("clone destination is not a valid directory name")
                                })?;
                            std::fs::create_dir_all(parent)?;
                            git_clone(&SystemGit, parent, repository, directory, branch.as_deref())
                                .map_err(io_error)?
                        }
                        NewRequest::Existing { name, .. } => {
                            let path = resolved_existing.ok_or_else(|| {
                                io_error("existing workspace path could not be resolved")
                            })?;
                            workspace_usecase::register(&loader.storage, &path, name, Utc::now())
                                .map_err(io_error)?;
                            path
                        }
                    };
                    // Both modes finish through the same snapshot path as Open.
                    loader.open(&path)
                }))
                .unwrap_or_else(|_| {
                    Err(io_error("workspace creation worker stopped unexpectedly"))
                });
                let _ = completion_tx.send(WorkspaceCreateCompletion {
                    token: effect.token,
                    request: effect.request,
                    result,
                });
            })
            .map_err(io_error)?;
        self.create_completion = Some(completion_rx);
        Ok(())
    }

    fn take_create_completion(&mut self) -> Option<WorkspaceCreateCompletion> {
        let receiver = self.create_completion.as_ref()?;
        match receiver.try_recv() {
            Ok(completion) => {
                self.create_completion = None;
                if let Ok(snapshot) = &completion.result {
                    self.remember_open(&snapshot.workspace);
                }
                Some(completion)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.create_completion = None;
                None
            }
        }
    }
}

fn load_screen_graph_data(storage: &Storage, start: Start) -> std::io::Result<EntryProjects> {
    match start {
        Start::Welcome => load_welcome_screen_data(storage),
        Start::Config => Ok(load_welcome_screen_data(storage).unwrap_or_default()),
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=welcome_start_loads_or_projects_storage_errors
fn load_welcome_screen_data(storage: &Storage) -> std::io::Result<EntryProjects> {
    let (available, missing) = classify_registrations(storage)?;
    let recent = workspace_usecase::recent_for_workspaces(storage, available.clone());
    Ok(EntryProjects {
        available,
        missing,
        recent,
    })
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=real_pty_entry_resize_quit_and_reattach_restore_terminal
fn run_in_terminal(
    run: impl FnOnce(&mut CrosstermTerminal) -> std::io::Result<Exit>,
) -> std::io::Result<Exit> {
    enable_raw_mode()?;
    let keyboard_enhancement = terminal::supports_keyboard_enhancement().unwrap_or(false);
    let mut keyboard_enhancement_pushed = false;
    let mut setup = std::io::stdout();
    let setup_result = (|| {
        // Empty the primary screen before switching away from it. The alternate
        // screen alone does not hide what ran before usagi: terminals keep the
        // primary buffer reachable while an alternate-screen app is on top
        // (Apple documents it as View > Show/Hide Alternate Screen), so the
        // scrollbar, a trackpad gesture, or the keyboard still reveals the
        // pre-launch commands. Mouse reporting only takes the wheel away from
        // the terminal, which is why `EnableMouseCapture` below cannot close
        // those other routes. Clearing the surface and purging its scrollback
        // leaves nothing to scroll back to.
        execute!(
            setup,
            cursor::MoveTo(0, 0),
            terminal::Clear(terminal::ClearType::All),
            terminal::Clear(terminal::ClearType::Purge)
        )?;
        execute!(setup, EnterAlternateScreen)?;
        if keyboard_enhancement {
            // Preserve modifier identity so Ctrl-] and Ctrl-5 remain distinct.
            execute!(
                setup,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
            keyboard_enhancement_pushed = true;
        }
        execute!(
            setup,
            EnableMouseCapture,
            // Capture pastes as a single `Event::Paste` so a multi-line paste reaches
            // the focused pane as one block instead of a key stream whose embedded
            // Enters each submit a line to the agent (see `passthrough_key`).
            EnableBracketedPaste,
            terminal::DisableLineWrap,
            cursor::Hide
        )
    })();
    if let Err(error) = setup_result {
        if keyboard_enhancement_pushed {
            let _ = execute!(setup, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            setup,
            cursor::Show,
            terminal::EnableLineWrap,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
        return Err(error);
    }
    let mut terminal = CrosstermTerminal {
        out: std::io::stdout(),
        input: EventPump::new(
            CrosstermSource::default(),
            NoBackend::default(),
            Duration::from_millis(16),
            Duration::ZERO,
        )
        .with_legacy_unix_control_aliases(cfg!(unix) && !keyboard_enhancement),
        input_started: Instant::now(),
        renderer: FrameRenderer::new(),
        live_input: LiveInputClassifier::default(),
        deferred_input: VecDeque::new(),
        clipboard: PlatformClipboard,
    };
    let result = run(&mut terminal);
    let mut teardown = std::io::stdout();
    if keyboard_enhancement_pushed {
        let _ = execute!(teardown, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        teardown,
        cursor::Show,
        terminal::EnableLineWrap,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
    result
}

#[coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=screen_graph_production_port_harness
fn launch_screen_graph(
    out: &mut dyn Write,
    start: Start,
    notice: Option<String>,
) -> std::io::Result<()> {
    let now = Utc::now();
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        let storage = Storage::open_default().map_err(io_error)?;
        let projects = load_screen_graph_data(&storage, start)?;
        let mut loader = FsWorkspaceLoader::new(storage);
        let mut settings = PersistentSettingsPort::open()?;
        let initial_theme = match settings.read(SettingsScope::Global) {
            Ok(config) => config.theme,
            Err(_) => usagi_core::domain::settings::Theme::default(),
        };
        let _theme_guard = presentation::theme::push_appearance(
            presentation::theme::resolve_from_env(initial_theme),
        );
        // Capture once before raw mode and retain it across Config reopens and
        // workspace leave/entry transitions for this process.
        let available_models = available_agent_models();
        let mut backend_factory = ProductionBackendFactory::default();
        let mut splash = presentation::StartupSplash::new();
        run_in_terminal(|terminal| {
            // A graph opened to carry a notice is already the user's second
            // frame: they asked for a workspace and are being told why it is not
            // on screen, so the splash would only delay that answer.
            if start == Start::Welcome && notice.is_none() {
                splash.play(terminal)?;
            }
            // The graph resolves "leave this workspace" into its own Welcome
            // screen, so it only returns when the process is ending. The
            // splash therefore plays once per launch, not once per Welcome.
            presentation::run_screen_graph(
                terminal,
                presentation::ScreenGraphRun::new(
                    projects,
                    now,
                    start,
                    &mut loader,
                    &mut settings,
                    &mut backend_factory,
                )
                .with_available_models(available_models)
                .with_notice(notice),
            )
        })?;
    } else {
        let frame = match start {
            Start::Welcome => {
                let storage = Storage::open_default().map_err(io_error)?;
                welcome::render(
                    0,
                    0,
                    &Welcome::new(load_welcome_screen_data(&storage)?.recent),
                    now,
                )
            }
            Start::Config => {
                // Only this frame needs settings, so a Welcome printed to a
                // pipe keeps working without preparing the private data dir.
                let mut settings = PersistentSettingsPort::open()?;
                let available_models = available_agent_models();
                config::render(
                    0,
                    0,
                    &Config::load_with_available_models(&mut settings, available_models),
                )
            }
        };
        for line in frame {
            writeln!(out, "{line}")?;
        }
    }
    Ok(())
}

/// Observe every model provider from PATH without executing a provider CLI.
fn available_agent_models() -> AvailableAgentModels {
    usagi_core::infrastructure::runtime_model::observe_available_models(
        &usagi_core::infrastructure::runtime_model::PathExecutableLocator,
    )
}

struct RuntimeDoctorPort {
    data_dir: Option<PathBuf>,
}

const VERSION_PROBE_POLICY: ChildPolicy = ChildPolicy {
    timeout: Duration::from_secs(1),
    terminate_grace: Duration::from_millis(100),
    output_limit: 16 * 1024,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionProbeResult {
    Version(String),
    Unavailable,
    Failed,
    TimedOut,
    InvalidOutput,
    OutputTooLarge,
    EmptyOutput,
}

fn probe_version(executable: &str) -> VersionProbeResult {
    version_result_from_observation(observe(executable, &["--version"], VERSION_PROBE_POLICY))
}

fn version_result_from_observation(observation: ChildObservation) -> VersionProbeResult {
    match observation {
        ChildObservation::Success(version) => VersionProbeResult::Version(version),
        ChildObservation::SpawnFailed => VersionProbeResult::Unavailable,
        ChildObservation::ExitFailure | ChildObservation::ObservationFailed => {
            VersionProbeResult::Failed
        }
        ChildObservation::TimedOut => VersionProbeResult::TimedOut,
        ChildObservation::InvalidOutput => VersionProbeResult::InvalidOutput,
        ChildObservation::OutputTooLarge => VersionProbeResult::OutputTooLarge,
        ChildObservation::EmptyOutput => VersionProbeResult::EmptyOutput,
    }
}

fn version_detail(result: VersionProbeResult) -> Result<String, String> {
    match result {
        VersionProbeResult::Version(version) => Ok(version),
        VersionProbeResult::Unavailable => Err("version command is unavailable".to_owned()),
        VersionProbeResult::Failed => Err("version command failed".to_owned()),
        VersionProbeResult::TimedOut => Err("version probe timed out".to_owned()),
        VersionProbeResult::InvalidOutput => Err("version output is invalid".to_owned()),
        VersionProbeResult::OutputTooLarge => Err("version output is too large".to_owned()),
        VersionProbeResult::EmptyOutput => Err("version output is empty".to_owned()),
    }
}

fn check_doctor_settings_health(data_dir: Option<&Path>) -> Result<String, String> {
    let data_dir = data_dir.ok_or_else(|| "data directory is unavailable".to_owned())?;
    let daemon_dir = data_dir.join("daemon");
    for dir in [data_dir, daemon_dir.as_path()] {
        if let Ok(meta) = std::fs::symlink_metadata(dir) {
            #[cfg(unix)]
            let valid_dir = {
                use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
                // SAFETY: `geteuid` takes no pointers and merely reads the process's effective UID.
                meta.file_type().is_dir()
                    && meta.uid() == unsafe { libc::geteuid() }
                    && meta.permissions().mode() & 0o777 == 0o700
            };
            #[cfg(not(unix))]
            let valid_dir = meta.file_type().is_dir();
            if !valid_dir {
                return Err(format!(
                    "{} must be a private directory owned by the current user (mode 0700)",
                    dir.display()
                ));
            }
        }
    }
    let settings_path = data_dir.join("settings.json");
    if let Ok(meta) = std::fs::symlink_metadata(&settings_path) {
        #[cfg(unix)]
        let valid_file = {
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
            // SAFETY: `geteuid` takes no pointers and merely reads the process's effective UID.
            meta.file_type().is_file()
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.nlink() == 1
                && meta.permissions().mode() & 0o777 == 0o600
        };
        #[cfg(not(unix))]
        let valid_file = meta.file_type().is_file();
        if !valid_file {
            return Err(
                "settings.json must be a private single-link file owned by the current user (mode 0600)"
                    .to_owned(),
            );
        }
    }
    Storage::new(data_dir.to_path_buf())
        .load_settings()
        .map(|_| "settings storage is readable".to_owned())
        .map_err(|error| error.to_string())
}

fn check_agent_options(executable: &str, version: &str, help: &[u8]) -> Result<String, String> {
    let required: &[&str] = match executable {
        "claude" => &[
            "--resume",
            "--settings",
            "--append-system-prompt",
            "--system-prompt-snapshot",
        ],
        "codex" => &[
            "--config",
            "--sandbox",
            "--ask-for-approval",
            "exec",
            "resume",
        ],
        "agy" => &["--conversation", "--print", "--disable-slash-commands"],
        _ => return Ok(version.to_owned()),
    };
    let help = String::from_utf8_lossy(help);
    for option in required {
        if !help.split_ascii_whitespace().any(|word| word == *option) {
            return Err(format!("{version} · launch option unconfirmed ({option})"));
        }
    }
    Ok(format!("{version} · launch options advertised"))
}

fn doctor_agent_detail(inventory: usagi_core::infrastructure::ipc::TenantInventory) -> String {
    let mut total = usagi_core::domain::agent::AgentIntegrationCounts::default();
    for tenant in inventory.tenants {
        let Some(counts) = tenant.agent_integrations else {
            return "daemon is reachable · Agent evidence unavailable".to_owned();
        };
        total.live += counts.live;
        total.hooks += counts.hooks;
        total.mcp += counts.mcp;
        total.captured += counts.captured;
        total.ready += counts.ready;
    }
    format!(
        "daemon is reachable · {} live · observed hooks {} MCP {} IDs {} · resume ready {}/{}",
        total.live, total.hooks, total.mcp, total.captured, total.ready, total.live
    )
}

impl DoctorPort for RuntimeDoctorPort {
    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=doctor_reports_real_diagnostics
    fn tool_version(&mut self, executable: &str) -> Result<String, String> {
        use usagi_core::infrastructure::bounded_process::{
            ChildOutputObservation, observe_command_output,
        };
        let version = version_detail(probe_version(executable))?;
        if executable == "git" {
            return Ok(version);
        }
        let mut command = Command::new(executable);
        command.arg("--help");
        let ChildOutputObservation::Success { stdout, stderr } = observe_command_output(
            command,
            ChildPolicy {
                output_limit: 128 * 1024,
                ..VERSION_PROBE_POLICY
            },
        ) else {
            return Err(format!("{version} · launch options unconfirmed"));
        };
        check_agent_options(
            executable,
            &version,
            if stdout.is_empty() { &stderr } else { &stdout },
        )
    }

    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=doctor_reports_real_diagnostics
    fn settings_health(&mut self) -> Result<String, String> {
        check_doctor_settings_health(self.data_dir.as_deref())
    }

    #[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=doctor_reports_real_diagnostics
    fn daemon_health(&mut self) -> Result<String, String> {
        use usagi_core::infrastructure::ipc::{DaemonRequest, TenantAction};
        let mut client = crate::runtime::daemon::diagnostic_client(ClientPolicy::cli(), true)
            .map_err(|error| error.to_string())?;
        if let Ok(DaemonReply::Ok(body)) = client.request(DaemonRequest::Tenant {
            action: TenantAction::Inventory,
            root: None,
            force: false,
        }) && let Ok(inventory) = serde_json::from_value(body)
        {
            return Ok(doctor_agent_detail(inventory));
        }
        Ok("daemon is reachable · Agent evidence unavailable".to_owned())
    }

    fn repair(&mut self) {
        if let Some(data_dir) = self.data_dir.as_deref() {
            crate::runtime::daemon::repair_non_lifecycle_doctor_state(data_dir);
        }
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=native_viewer_observes_helpers_and_preserves_unconfirmed_launches
pub(super) fn platform_open_command(url: &str) -> Result<Command, String> {
    if url.is_empty() || url.starts_with('-') || url.chars().any(char::is_control) {
        return Err(
            "refusing to open an empty, option-like, or control-character target".to_owned(),
        );
    }
    let mut command = if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.args(["--", url]);
        command
    } else if cfg!(target_os = "linux") {
        // `xdg-open` does not accept a `--` option terminator (`xdg-open:
        // unexpected option '--'`). Option-like targets starting with `-` are
        // already rejected above before constructing `Command`.
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    } else if cfg!(target_os = "windows") {
        // Launch via `rundll32` instead of `cmd /C start` so shell
        // metacharacters valid in HTTP(S) URLs (`&`, `|`, `%`, `^`) are never
        // re-parsed by `cmd.exe`.
        let mut command = Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    } else {
        return Err("browser opening is unsupported on this platform".to_owned());
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    Ok(command)
}

/// OS adapter for the browser effect. `Command` receives separate argv items; no
/// URL is ever interpolated into a shell command.
struct PlatformBrowserOpener {
    reaper: PlatformChildReaper,
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=production_backend_factory_effect_matrix
impl BrowserOpener for PlatformBrowserOpener {
    fn open(&mut self, url: &str) -> Result<(), String> {
        let url = usagi_tui::usecase::application::terminal_link::validate_url(url)
            .map_err(|_| "refusing to open a non-http(s) or invalid URL".to_owned())?;
        let mut command = platform_open_command(url)?;
        self.reaper
            .spawn(&mut command)
            .map_err(|_| "browser launch failed".to_owned())
    }
}

#[coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=direct_workspace_production_composition_contract
fn launch_workspace(out: &mut dyn Write, path: &Path) -> std::io::Result<()> {
    let mut loader = FsWorkspaceLoader::open_default()?;
    let mut settings = PersistentSettingsPort::open()?;
    let initial_theme = match settings.read(SettingsScope::Global) {
        Ok(config) => config.theme,
        Err(_) => usagi_core::domain::settings::Theme::default(),
    };
    let _theme_guard =
        presentation::theme::push_appearance(presentation::theme::resolve_from_env(initial_theme));
    // Direct entry and its later Welcome graph share one immutable snapshot.
    let available_models = available_agent_models();
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if interactive {
        let mut backend_factory = ProductionBackendFactory::default();
        run_in_terminal(|terminal| {
            let snapshot = match presentation::open_workspace_responsive(
                terminal,
                &mut loader,
                path,
                "Opening workspace…",
            ) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        let projects = loader.entry_projects()?;
                        return presentation::run_screen_graph(
                            terminal,
                            presentation::ScreenGraphRun::new(
                                projects,
                                Utc::now(),
                                Start::Welcome,
                                &mut loader,
                                &mut settings,
                                &mut backend_factory,
                            )
                            .with_available_models(available_models)
                            .with_notice(Some("Workspace opening was cancelled.".to_owned())),
                        );
                    }
                    let Some(notice) = application::open_failure_notice(&error) else {
                        return Err(error);
                    };
                    let projects = loader.entry_projects()?;
                    return presentation::run_screen_graph(
                        terminal,
                        presentation::ScreenGraphRun::new(
                            projects,
                            Utc::now(),
                            Start::Welcome,
                            &mut loader,
                            &mut settings,
                            &mut backend_factory,
                        )
                        .with_available_models(available_models)
                        .with_notice(Some(notice)),
                    );
                }
            };
            // `open` may register a directly addressed workspace, so read the
            // deck registry only after that operation has committed.
            let registry = visible_workspaces(&loader.storage)?;
            // A direct workspace entry has no Welcome behind it, so leaving
            // continues into the entry screens in this same process rather
            // than ending it: `usagi open <path>` switches workspaces too (#556).
            // The workspace's ports are already dropped by the time the
            // controller returns, so the switcher starts with no connection
            // to the workspace that was left.
            match presentation::run_workspace_deck(
                terminal,
                presentation::WorkspaceDeckRun::new(
                    snapshot,
                    &registry,
                    &mut loader,
                    &mut backend_factory,
                    &mut settings,
                )
                .with_available_models(available_models),
            )? {
                Exit::Quit => Ok(Exit::Quit),
                Exit::Welcome => {
                    // Read Recent now, not at launch: the workspace that was
                    // just left is the most recent one and belongs at the top.
                    let projects = loader.entry_projects()?;
                    presentation::run_screen_graph(
                        terminal,
                        presentation::ScreenGraphRun::new(
                            projects,
                            Utc::now(),
                            Start::Welcome,
                            &mut loader,
                            &mut settings,
                            &mut backend_factory,
                        )
                        .with_available_models(available_models),
                    )
                }
            }
        })?;
    } else {
        let snapshot = loader.open(path)?;
        let icon_mode = global_icon_mode(settings.read(SettingsScope::Global));
        for line in presentation::render_home_snapshot(0, 0, &snapshot, icon_mode) {
            writeln!(out, "{line}")?;
        }
    }
    Ok(())
}

/// Resolve the non-interactive Home icon preference without allowing a corrupt
/// settings file to prevent a workspace from opening.
fn global_icon_mode(settings: std::io::Result<Settings>) -> IconMode {
    settings.unwrap_or_default().icon_mode
}

/// Opening a workspace is the only entry that needs a daemon before the screen
/// appears, and the declaration has to be in place first so that a cold start
/// binds the workspace being opened.
///
/// Welcome / Open / New read local stores only. Probing daemon readiness there
/// would cold-start a daemon bound to whatever directory the TUI was launched
/// from, and that daemon would then refuse every workspace the switcher can open.
/// The workspace-bound connections those screens make when a workspace is chosen
/// carry their own declaration and bootstrap the daemon there.
#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=doctor_reports_real_diagnostics
fn with_daemon_ready(
    out: &mut dyn Write,
    info: &AppInfo,
    entry: &EntryScreen,
    fix: bool,
) -> std::io::Result<bool> {
    if let EntryScreen::Workspace { path } = entry {
        // A path that cannot be declared is reported by `launch_workspace` as the
        // workspace error it is, not as an unavailable daemon.
        if crate::runtime::daemon::declare_opened_workspace(path).is_ok() {
            // Best effort. Warming a cold start before the screen appears is
            // worth doing, but an unready daemon is not a reason to refuse the
            // entry: `launch_workspace` owns that decision and falls into the
            // switcher carrying the reason, rather than returning the user to
            // the shell. Reporting here as well would only duplicate the notice.
            let _ = crate::runtime::daemon::ensure_ready();
        }
    }
    launch_ready(out, info, entry, fix)
}

fn launch_ready(
    out: &mut dyn Write,
    info: &AppInfo,
    entry: &EntryScreen,
    fix: bool,
) -> std::io::Result<bool> {
    match entry {
        EntryScreen::Welcome => {
            launch_screen_graph(out, Start::Welcome, None)?;
            Ok(true)
        }
        EntryScreen::Config => {
            launch_screen_graph(out, Start::Config, None)?;
            Ok(true)
        }
        EntryScreen::Workspace { path } => {
            launch_workspace(out, path)?;
            Ok(true)
        }
        EntryScreen::Doctor => {
            let mut port = RuntimeDoctorPort {
                data_dir: usagi_core::infrastructure::paths::data_dir().ok(),
            };
            let report = doctor::diagnose_with_fix(&mut port, fix);
            let mut runner = BannerScreenRunner::with_doctor_report(out, info, &report);
            application::run(entry, &mut runner)?;
            Ok(report.is_healthy())
        }
    }
}

#[coverage(off)] // coverage: reason=real_io owner=tui expires=2027-01-31 tests=doctor_reports_real_diagnostics
pub(crate) fn launch(
    out: &mut dyn Write,
    info: &AppInfo,
    entry: &EntryScreen,
    fix: bool,
) -> std::io::Result<bool> {
    match with_daemon_ready(out, info, entry, fix) {
        // Opening a workspace this daemon does not serve is a refusal to present,
        // not a crash: the message already names the workspace that is served and
        // the step that switches to the one that was asked for.
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            writeln!(std::io::stderr(), "{error}")?;
            Ok(false)
        }
        Err(error) => {
            ErrorLog::record(&tui_error_entry("application", &error.to_string()));
            Err(error)
        }
        Ok(healthy) => Ok(healthy),
    }
}

/// Runs Doctor diagnostics without changing daemon or Agent lifecycle state.
#[coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=doctor_reports_real_diagnostics
pub(crate) fn launch_doctor(
    out: &mut dyn Write,
    info: &AppInfo,
    fix: bool,
) -> std::io::Result<bool> {
    launch(out, info, &EntryScreen::Doctor, fix)
}

#[cfg(test)]
mod tests {
    #![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use usagi_core::infrastructure::client::{ClientPolicy, TerminalLaneBudget};
    use usagi_core::infrastructure::ipc::{ClientError, PrSnapshot};

    /// The lane clock counts whole milliseconds, so a deadline armed for `n` ms
    /// can elapse a fraction under `n`. Lane-budget assertions allow that much.
    const CLOCK_GRANULARITY_MS: u64 = 2;

    use super::{
        AGENT_LAUNCH_UNCORRELATED, AgentLaunchIntent, AppEvent, AppKey, BackendDaemonControlPort,
        BackendTargetStorePort, Completions, DaemonAction, DaemonAgentCommandPort,
        DaemonCommandOutput, DaemonDecisionCommandPort, DaemonReply, DaemonRequest,
        DaemonRestoreConnectionPort, EnvScope, EnvironmentStorePort, FsSessionWorktreeScanPort,
        FsWorkspaceLoader, Geometry, LANE_COLD_START_BUDGET, LaneConnection, LifecycleRequestError,
        LifecycleSnapshot, PersistentSettingsPort, ProductionBackendFactory,
        ProductionDaemonControl, ProductionSessionCatalogPort, RepoEnvironmentStore,
        RoleEditorScope, SessionBranchCatalog, SessionRoleCatalog, SettingsEnvironmentStore, Start,
        StoreTarget, TerminalAttachScreen, TerminalChunk, TerminalError, TerminalInputOutcome,
        TerminalSnapshotMode, TerminalSubscription, VersionProbeResult, agent_inventory_request,
        agent_launch_request, child_directory_names, classify_terminal_input,
        classify_workspace_directory, correlate_agent_launch, created_session_hook,
        daemon_control_error, daemon_control_result, daemon_error_reason, decision_cadence,
        decode_agent_admission, decode_attach_screen, decode_exact_agent_resume,
        decode_terminal_input_ack, decode_terminal_inventory, decode_terminal_poll,
        exact_agent_resume_request, global_icon_mode, lifecycle_snapshot, load_screen_graph_data,
        load_workspace_state, lock_pr_sessions, map_terminal_error, metrics_cadence,
        passthrough_key, pr_cadence, pr_snapshot_events, probe_path,
        reduced_motion_from_environment, remember_pr_target, remove_session_payload,
        reply_geometry, resolve_workspace_path, session_cadence, session_snapshot_result,
        terminal_copy_key, terminal_inventory_matches_scope, tui_error_entry,
        validate_workspace_directory, version_detail, version_result_from_observation,
        workspace_directory_missing, workspace_open_error,
    };
    use crate::runtime::refresh_pump::{MAX_INTERVAL, MIN_INTERVAL};
    use crate::runtime::terminal_pump::TerminalPollPump;
    use chrono::Utc;
    use usagi_core::infrastructure::bounded_process::ChildObservation;
    use usagi_tui::usecase::application::runtime_ports::{
        SessionCatalogPort, SessionWorktreeScanPort,
    };

    #[test]
    fn reduced_motion_environment_accepts_only_the_documented_opt_in() {
        use std::ffi::OsStr;

        assert!(reduced_motion_from_environment(Some(OsStr::new("1"))));
        for value in [None, Some(OsStr::new("0")), Some(OsStr::new("true"))] {
            assert!(!reduced_motion_from_environment(value));
        }
    }

    #[test]
    fn daemon_control_errors_hide_raw_process_detail() {
        let long = format!("\nrefused\u{7}: {}\nsecret detail", "x".repeat(300));
        let error = daemon_control_error(DaemonAction::Stop, long.as_bytes());
        assert_eq!(error.error_id, "daemon-stop-failed");
        assert_eq!(
            error.message.as_str(),
            "Could not stop the daemon; inspect the daemon log for details."
        );
        assert!(!error.message.as_str().contains("refused"));
        assert!(!error.message.as_str().contains("secret detail"));

        let empty = daemon_control_error(DaemonAction::Start, b"\n\n");
        assert_eq!(
            empty.message.as_str(),
            "Could not start the daemon; inspect the daemon log for details."
        );

        let stderr = daemon_control_result(
            DaemonAction::Restart,
            Ok(DaemonCommandOutput {
                success: false,
                stdout: b"ignored".to_vec(),
                stderr: b"restart refused".to_vec(),
            }),
        )
        .unwrap_err();
        assert_eq!(
            stderr.message.as_str(),
            "Could not restart the daemon; inspect the daemon log for details."
        );
        let stdout = daemon_control_result(
            DaemonAction::Start,
            Ok(DaemonCommandOutput {
                success: false,
                stdout: b"start refused".to_vec(),
                stderr: Vec::new(),
            }),
        )
        .unwrap_err();
        assert_eq!(
            stdout.message.as_str(),
            "Could not start the daemon; inspect the daemon log for details."
        );
        let io = daemon_control_result(
            DaemonAction::Stop,
            Err(std::io::Error::other("process unavailable")),
        )
        .unwrap_err();
        assert_eq!(
            io.message.as_str(),
            "Could not stop the daemon; inspect the daemon log for details."
        );
    }

    #[allow(clippy::unnecessary_wraps)] // Matches the injected fallible runner signature.
    fn successful_daemon_control(
        root: &std::path::Path,
        action: DaemonAction,
    ) -> std::io::Result<DaemonCommandOutput> {
        assert!(root.ends_with("workspace"));
        assert_eq!(action, DaemonAction::Restart);
        Ok(DaemonCommandOutput {
            success: true,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }

    #[test]
    fn production_daemon_control_forwards_root_action_token_and_safe_result() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("daemon".to_owned())),
        );
        let effects = update(&mut state, AppEvent::Key(AppKey::Char('r')));
        let [
            Effect::DaemonControl {
                workspace: effect_workspace,
                action,
                token,
            },
        ] = effects.as_slice()
        else {
            panic!("daemon action did not produce its typed effect");
        };
        assert_eq!(*effect_workspace, workspace);

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let mut port = ProductionDaemonControl {
            workspace,
            root,
            run: successful_daemon_control,
        };
        let (completions, receiver) = Completions::channel();
        BackendDaemonControlPort::execute(&mut port, workspace, *action, *token, completions);
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            AppEvent::Backend(BackendEvent::DaemonControlFinished {
                workspace: completed_workspace,
                action: DaemonAction::Restart,
                token: completed_token,
                result: Ok(notice),
            }) if completed_workspace == workspace
                && completed_token == *token
                && notice.message == "Daemon restart completed"
        ));

        let stale_workspace = WorkspaceId::new();
        let (completions, receiver) = Completions::channel();
        BackendDaemonControlPort::execute(&mut port, stale_workspace, *action, *token, completions);
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            AppEvent::Backend(BackendEvent::DaemonControlFinished {
                workspace: completed_workspace,
                result: Err(error),
                ..
            }) if completed_workspace == stale_workspace
                && error.error_id == "daemon-target-stale"
        ));
    }

    #[test]
    fn pr_snapshot_events_cover_success_scoped_and_lane_errors() {
        let session = SessionId::new();
        let failed = SessionId::new();
        let mismatched = SessionId::new();
        let events = pr_snapshot_events(
            Ok(vec![
                (
                    session,
                    Ok(PrSnapshot {
                        session_id: session,
                        revision: 7,
                        entries: vec![],
                    }),
                ),
                (failed, Err("invalid snapshot".to_owned())),
                (
                    mismatched,
                    Ok(PrSnapshot {
                        session_id: SessionId::new(),
                        revision: 8,
                        entries: vec![],
                    }),
                ),
            ]),
            &[],
        );
        assert!(matches!(
            events.as_slice(),
            [
                AppEvent::Backend(BackendEvent::PullRequestsLoaded {
                    target: Target::Session(loaded),
                    revision: 7,
                    prs,
                }),
                AppEvent::Backend(BackendEvent::PullRequestsError {
                    target: Target::Session(rejected),
                    ..
                }),
                AppEvent::Backend(BackendEvent::PullRequestsError {
                    target: Target::Session(wrong_identity),
                    ..
                })
            ] if *loaded == session
                && prs.is_empty()
                && *rejected == failed
                && *wrong_identity == mismatched
        ));

        let events = pr_snapshot_events(Err("daemon unavailable".to_owned()), &[session, failed]);
        assert!(matches!(
            events.as_slice(),
            [
                AppEvent::Backend(BackendEvent::PullRequestsError {
                    target: Target::Session(first),
                    ..
                }),
                AppEvent::Backend(BackendEvent::PullRequestsError {
                    target: Target::Session(second),
                    ..
                })
            ] if *first == session && *second == failed
        ));
    }

    /// An explicit request has to answer for the session it names, whatever the
    /// lane was last aimed at: a session missing from the set produces no
    /// snapshot at all, so the modal waiting on it would never open.
    #[test]
    fn an_explicit_request_adds_its_session_to_the_pr_lane_once() {
        let known = SessionId::new();
        let requested = SessionId::new();
        let sessions = std::sync::Mutex::new(vec![known]);

        assert!(remember_pr_target(&sessions, requested));
        assert!(!remember_pr_target(&sessions, requested));
        assert!(!remember_pr_target(&sessions, known));
        assert_eq!(
            lock_pr_sessions(&sessions).as_slice(),
            [known, requested].as_slice()
        );
    }

    #[test]
    fn doctor_distinguishes_advertised_flags_from_observed_live_integrations() {
        for (tool, help) in [
            ("git", ""),
            (
                "claude",
                "--resume --settings --append-system-prompt --system-prompt-snapshot",
            ),
            ("codex", "--config --sandbox --ask-for-approval exec resume"),
            ("agy", "--print --conversation --disable-slash-commands"),
        ] {
            assert!(super::check_agent_options(tool, "v1", help.as_bytes()).is_ok());
        }
        assert_eq!(
            super::check_agent_options("agy", "v1", b"--conversation --print-extra sensitive")
                .unwrap_err(),
            "v1 · launch option unconfirmed (--print)"
        );
        let tenant = serde_json::json!({"root": "private", "sessions": 1, "live_runtimes": 1});
        let detail = |tenants: serde_json::Value| {
            super::doctor_agent_detail(
                serde_json::from_value(serde_json::json!({"tenants": tenants})).unwrap(),
            )
        };
        assert!(detail(serde_json::json!([tenant])).contains("unavailable"));
        let mut current = tenant;
        current["agent_integrations"] =
            serde_json::json!({"live":2,"hooks":2,"mcp":1,"captured":1,"ready":1});
        assert_eq!(
            detail(serde_json::json!([current, current])),
            "daemon is reachable · 4 live · observed hooks 4 MCP 2 IDs 2 · resume ready 2/4"
        );
    }

    #[test]
    fn doctor_version_probe_keeps_failure_states_typed_and_safe() {
        assert_eq!(
            version_result_from_observation(ChildObservation::Success("tool 1.0".to_owned())),
            VersionProbeResult::Version("tool 1.0".to_owned())
        );
        assert_eq!(
            version_result_from_observation(ChildObservation::ExitFailure),
            VersionProbeResult::Failed
        );
        assert_eq!(
            version_result_from_observation(ChildObservation::ObservationFailed),
            VersionProbeResult::Failed
        );
        assert_eq!(
            version_result_from_observation(ChildObservation::SpawnFailed),
            VersionProbeResult::Unavailable
        );
        assert_eq!(
            version_result_from_observation(ChildObservation::TimedOut),
            VersionProbeResult::TimedOut
        );
        assert_eq!(
            version_result_from_observation(ChildObservation::InvalidOutput),
            VersionProbeResult::InvalidOutput
        );
        assert_eq!(
            version_result_from_observation(ChildObservation::OutputTooLarge),
            VersionProbeResult::OutputTooLarge
        );
        assert_eq!(
            version_result_from_observation(ChildObservation::EmptyOutput),
            VersionProbeResult::EmptyOutput
        );
        assert_eq!(
            version_detail(VersionProbeResult::Version("tool 1.0".to_owned())),
            Ok("tool 1.0".to_owned())
        );
        assert_eq!(
            version_detail(VersionProbeResult::Failed),
            Err("version command failed".to_owned())
        );
        assert_eq!(
            version_detail(VersionProbeResult::TimedOut),
            Err("version probe timed out".to_owned())
        );
        assert_eq!(
            version_detail(VersionProbeResult::InvalidOutput),
            Err("version output is invalid".to_owned())
        );
        assert_eq!(
            version_detail(VersionProbeResult::OutputTooLarge),
            Err("version output is too large".to_owned())
        );
        assert_eq!(
            version_detail(VersionProbeResult::Unavailable),
            Err("version command is unavailable".to_owned())
        );
        assert_eq!(
            version_detail(VersionProbeResult::EmptyOutput),
            Err("version output is empty".to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_repair_tightens_private_directory_and_settings_permissions() {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        use usagi_tui::usecase::doctor::DoctorPort as _;

        let mode_of =
            |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let repair_at =
            |p: Option<std::path::PathBuf>| super::RuntimeDoctorPort { data_dir: p }.repair();
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing");
        assert!(super::check_doctor_settings_health(None).is_err());
        assert_eq!(
            super::check_doctor_settings_health(Some(&missing)),
            Ok("settings storage is readable".to_owned())
        );
        assert!(!missing.exists());
        repair_at(None);
        repair_at(Some(missing));

        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::check_doctor_settings_health(Some(dir.path())).is_err());
        repair_at(Some(dir.path().to_path_buf()));
        assert_eq!(mode_of(dir.path()), 0o700);

        let daemon_dir = dir.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        std::fs::set_permissions(&daemon_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::check_doctor_settings_health(Some(dir.path())).is_err());
        let current_locator = daemon_dir.join("current.json");
        std::fs::write(&current_locator, "{}\n").unwrap();
        let settings_path = dir.path().join("settings.json");
        std::fs::write(&settings_path, "{}\n").unwrap();
        std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let bootstrap_lock = daemon_dir.join("bootstrap.lock");
        std::fs::create_dir(&bootstrap_lock).unwrap();
        repair_at(Some(dir.path().to_path_buf()));
        assert!(current_locator.exists());
        std::fs::remove_dir(&bootstrap_lock).unwrap();

        let daemon_lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(daemon_dir.join("daemon.lock"))
            .unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&daemon_lock_file);
        assert_eq!(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) }, 0);
        repair_at(Some(dir.path().to_path_buf()));
        assert!(current_locator.exists());
        drop(daemon_lock_file);

        repair_at(Some(dir.path().to_path_buf()));
        assert!(!current_locator.exists());
        assert_eq!(mode_of(&daemon_dir), 0o700);
        assert_eq!(mode_of(&settings_path), 0o600);
        assert_eq!(
            super::check_doctor_settings_health(Some(dir.path())),
            Ok("settings storage is readable".to_owned())
        );

        std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(super::check_doctor_settings_health(Some(dir.path())).is_err());
        std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&settings_path, "{invalid").unwrap();
        assert!(super::check_doctor_settings_health(Some(dir.path())).is_err());
    }

    #[test]
    fn knowledge_search_factory_scopes_the_reader_to_the_current_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let mut factory = ProductionBackendFactory::default();
        let mut port = factory.knowledge_search(tmp.path());
        assert_eq!(
            port.search("", std::sync::Arc::default()).documents,
            [] as [usagi_tui::usecase::application::knowledge_search::Document; 0]
        );
        let ws_a = tmp.path().join("ws-a");
        let ws_b = tmp.path().join("ws-b");
        let mem_a = tmp.path().join("agent-memory/a");
        let mem_b = tmp.path().join("agent-memory/b");
        std::fs::create_dir_all(mem_a.join(".usagi/memory")).unwrap();
        std::fs::write(
            mem_a.join(".usagi/memory/note-a.md"),
            "---\nname: note-a\ntitle: Workspace A note\ntype: project\ncreated_at: 2026-01-01T00:00:00Z\nupdated_at: 2026-01-01T00:00:00Z\n---\n\nbody a\n",
        )
        .unwrap();
        std::fs::create_dir_all(mem_b.join(".usagi/memory")).unwrap();
        factory.workspace_memory.insert(ws_a.clone(), mem_a);
        factory.workspace_memory.insert(ws_b.clone(), mem_b);
        let mut port_b = factory.knowledge_search(&ws_b);
        assert_eq!(
            port_b.search("", std::sync::Arc::default()).documents.len(),
            0
        );
        // Switching back to workspace A must still resolve workspace A's daemon memory root.
        let mut port_a = factory.knowledge_search(&ws_a);
        assert_eq!(
            port_a.search("", std::sync::Arc::default()).documents.len(),
            1
        );
        let mut no_pump = DaemonAgentCommandPort::without_poll_pump();
        assert_eq!(
            usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort::poll_terminal(
                &mut no_pump,
                &input_terminal_ref(),
                0,
            ),
            Ok(Vec::new())
        );
    }

    #[test]
    fn prompt_snippets_factory_builds_fs_and_unavailable_ports() {
        let tmp = tempfile::tempdir().unwrap();
        let factory = ProductionBackendFactory::default();
        drop(factory.prompt_snippets(tmp.path()));

        let mut fs_port = super::prompt_snippets_for_data_dir(Some(tmp.path()), tmp.path());
        assert_eq!(
            fs_port.load().expect("empty snippet catalog").snippets,
            Vec::new()
        );

        let mut unavailable = super::prompt_snippets_for_data_dir(None, tmp.path());
        assert!(
            unavailable
                .load()
                .expect_err("none data_dir returns unavailable port")
                .contains("unavailable")
        );
    }

    #[test]
    fn unified_search_factory_uses_the_current_workspace_without_connecting_for_empty_query() {
        use usagi_tui::usecase::application::unified_search::{Project, Query, Scope};
        let tmp = tempfile::tempdir().unwrap();
        let factory = ProductionBackendFactory::default();
        let mut port = factory.unified_search(tmp.path());
        let query = Query {
            text: String::new(),
            scope: Scope::Artifact,
            projects: vec![Project {
                workspace: WorkspaceId::new(),
                root: tmp.path().into(),
            }],
            current: None,
        };
        let result = port.search(&query, Arc::default());
        assert!(
            result.artifacts.is_empty() && result.outputs.is_empty() && result.errors.is_empty()
        );
    }

    /// The contract of Home's three background observation lanes.
    ///
    /// Each lane's cadence must sit inside the pump's bounded window — that is
    /// what caps the idle request rate — and cold-start authority must belong to
    /// exactly one lane, so a missing daemon cannot be raced for by three
    /// resident threads.
    #[test]
    fn refresh_pump_lane_contract() {
        for cadence in [
            decision_cadence(),
            session_cadence(),
            pr_cadence(),
            metrics_cadence(),
        ] {
            assert!(cadence.interval >= MIN_INTERVAL);
            assert!(cadence.interval <= MAX_INTERVAL);
            assert!(cadence.backoff_base >= cadence.interval / 2);
            assert!(cadence.backoff_max >= cadence.backoff_base);
        }
        // A pending decision should surface sooner than a foreign lifecycle
        // change, and the metrics sample keeps the rate it always had.
        assert!(decision_cadence().interval < session_cadence().interval);
        assert_eq!(pr_cadence().interval, Duration::from_secs(1));
        assert_eq!(metrics_cadence().interval, Duration::from_secs(1));

        let observing = LaneConnection::observing();
        assert_eq!(observing.cold_start_budget, 0);
        assert!(observing.client.is_none());
        assert!(observing.workspace_root.is_none());
        let observing_for =
            LaneConnection::observing_for(std::path::PathBuf::from("/workspace/target"));
        assert_eq!(observing_for.cold_start_budget, 0);
        assert_eq!(
            observing_for.workspace_root.as_deref(),
            Some(std::path::Path::new("/workspace/target"))
        );
        assert_eq!(
            LaneConnection::lifecycle().cold_start_budget,
            LANE_COLD_START_BUDGET
        );
        let lifecycle_for =
            LaneConnection::lifecycle_for(std::path::PathBuf::from("/workspace/target"));
        assert_eq!(lifecycle_for.cold_start_budget, LANE_COLD_START_BUDGET);
        assert_eq!(
            lifecycle_for.workspace_root.as_deref(),
            Some(std::path::Path::new("/workspace/target"))
        );
    }
    use serde_json::json;
    use usagi_core::domain::id::{
        AgentContinuationRef, DaemonGeneration, OperationId, RequestId, SessionId, TerminalId,
        TerminalRef, WorkspaceId, WorktreeId,
    };
    use usagi_core::domain::note::Scratchpad;
    use usagi_core::domain::session::{SessionOrigin, SessionRecord};
    use usagi_core::domain::session_lifecycle::{ManagedSession, SessionLifecycle};
    use usagi_core::domain::settings::{LocalSettings, ModalSelectionMode, Settings, Theme};
    use usagi_core::domain::terminal_launch::TerminalLaunchScope;
    use usagi_core::domain::workspace::Workspace;
    use usagi_core::domain::workspace_state::WorkspaceState;
    use usagi_core::infrastructure::paths::project_data_dir;
    use usagi_core::infrastructure::store::settings::WorkspaceSettingsStore;
    use usagi_core::infrastructure::store::workspace::Storage;
    use usagi_core::usecase::settings::{SettingsPort, SettingsScope};
    use usagi_tui::presentation::views::workspace::ProjectedSession;
    use usagi_tui::presentation::workspace_runtime::WorkspaceRuntime;
    use usagi_tui::presentation::{ControllerBackendFactory, ControllerHost, ControllerHostAction};
    use usagi_tui::usecase::application::controller::{
        AppState, BackendEvent, Effect, EnvironmentEntry, NewRequest, Overlay, PreviewFileFilter,
        Target, update,
    };
    use usagi_tui::usecase::application::runtime_ports::RestoreConnectionPort;
    use usagi_tui::usecase::application::{
        Key, WorkspaceCreateEffect, WorkspaceCreateToken, WorkspaceLoader, WorkspaceSnapshot,
    };
    use usagi_tui::usecase::terminal_input::{
        KeyCode, KeyEvent, KeyEventKind, LiveInput, Modifiers, PointerEvent, PointerKind,
    };

    /// The workspace root the scripted daemon fixtures own, and the declaration
    /// their clients send so the handshake fence admits them (#548).
    const TEST_WORKSPACE_ROOT: &str = "/workspace/root";

    fn test_client_workspace() -> usagi_core::infrastructure::ipc::ClientWorkspace {
        usagi_core::infrastructure::ipc::ClientWorkspace::Bound {
            root: TEST_WORKSPACE_ROOT.to_owned(),
        }
    }

    /// A pressed [`LiveInput::Key`] with the given code and modifiers.
    fn live_key(code: KeyCode, modifiers: Modifiers) -> LiveInput {
        LiveInput::Key(KeyEvent::new(code, modifiers, KeyEventKind::Press))
    }

    /// The Control-only modifier set.
    fn control() -> Modifiers {
        Modifiers {
            control: true,
            ..Modifiers::default()
        }
    }

    /// The distinguishable Control+Shift modifier set reported by enhanced
    /// keyboard protocols.
    fn control_shift() -> Modifiers {
        Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        }
    }

    #[test]
    fn orphan_purge_payload_keeps_both_destructive_acknowledgements() {
        assert_eq!(
            remove_session_payload("run", true, true, true),
            json!({
                "name": "run",
                "force": true,
                "force_delete_branch": true,
                "purge_orphan": true,
            })
        );
        assert_eq!(
            remove_session_payload("safe", false, false, false),
            json!({
                "name": "safe",
                "force": false,
                "force_delete_branch": false,
                "purge_orphan": false,
            })
        );
    }

    /// The serialized checkpoint a daemon at `rows`×`cols` produces after
    /// receiving `bytes`. Mirrors the daemon's grid authority in one value.
    fn screen_checkpoint_value(bytes: &[u8], rows: usize, cols: usize) -> serde_json::Value {
        use usagi_core::usecase::vt_screen::VtScreen;

        let mut screen = VtScreen::new(rows, cols);
        screen.advance(bytes);
        serde_json::to_value(screen.checkpoint()).expect("checkpoint serializes")
    }

    #[cfg(unix)]
    fn terminal_input_port(
        replies: Vec<(
            usagi_core::infrastructure::ipc::ResponseOutcome,
            serde_json::Value,
        )>,
    ) -> (
        DaemonAgentCommandPort,
        std::thread::JoinHandle<Vec<serde_json::Value>>,
    ) {
        terminal_input_port_with(replies, |_| {})
    }

    /// Same scripted daemon, with `adjust` narrowing what the server advertises
    /// so the client's snapshot negotiation can be exercised against an older
    /// daemon (absent capability, or a lower `max_revision`).
    #[cfg(unix)]
    fn terminal_input_port_with(
        replies: Vec<(
            usagi_core::infrastructure::ipc::ResponseOutcome,
            serde_json::Value,
        )>,
        adjust: impl FnOnce(&mut usagi_core::infrastructure::ipc::ServerProtocol),
    ) -> (
        DaemonAgentCommandPort,
        std::thread::JoinHandle<Vec<serde_json::Value>>,
    ) {
        let (client, server) = scripted_terminal_connection(replies, adjust);
        (
            DaemonAgentCommandPort {
                terminals: scripted_owner_lane(client),
                polls: BTreeMap::new(),
                pump: Some(TerminalPollPump::spawn(|_| Ok(Vec::new()))),
                inventory: None,
                terminal_epoch: 1,
                attachments: Vec::new(),
                restore_connection: None,
                terminal_watch_cancelled: None,
            },
            server,
        )
    }

    /// One scripted daemon connection: it answers `replies` in order, then closes
    /// the socket. A request beyond the script therefore reads EOF, which is the
    /// transport failure a stopped or restarted daemon produces mid-stream. The
    /// joined handle yields the request bodies the connection actually received.
    #[cfg(unix)]
    fn scripted_terminal_connection(
        replies: Vec<(
            usagi_core::infrastructure::ipc::ResponseOutcome,
            serde_json::Value,
        )>,
        adjust: impl FnOnce(&mut usagi_core::infrastructure::ipc::ServerProtocol),
    ) -> (
        super::LaneClient,
        std::thread::JoinHandle<Vec<serde_json::Value>>,
    ) {
        use std::os::unix::net::UnixStream;

        use usagi_core::infrastructure::client::{ClientPolicy, IpcClient};
        use usagi_core::infrastructure::ipc::{
            BuildIdentity, DaemonGeneration, Envelope, EnvelopeKind, read_json_frame,
            write_json_frame,
        };
        use usagi_daemon::presentation::ipc::{handshake, server_protocol};

        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let build = BuildIdentity {
            version: "test".to_owned(),
            commit: "test".to_owned(),
            target: "test".to_owned(),
            artifact: "test-artifact".to_owned(),
        };
        let mut protocol = server_protocol(
            DaemonGeneration("input-ack-test".to_owned()),
            "input-ack-connection".to_owned(),
            build.clone(),
            usagi_core::domain::daemon::DaemonRecord::identified(2, "test-process"),
            TEST_WORKSPACE_ROOT.to_owned(),
        );
        adjust(&mut protocol);
        let server = std::thread::spawn(move || {
            let mut reader = server_stream.try_clone().unwrap();
            let mut writer = server_stream;
            let hello = handshake(&mut reader, &mut writer, &protocol)
                .unwrap()
                .unwrap();
            let mut requests = Vec::with_capacity(replies.len());
            for (outcome, body) in replies {
                let request =
                    read_json_frame::<Envelope>(&mut reader, hello.limits.max_frame_bytes as usize)
                        .unwrap()
                        .expect("scripted terminal input request");
                let EnvelopeKind::Request {
                    request_id,
                    body: request_body,
                    ..
                } = request.kind
                else {
                    panic!("terminal client sent a non-request envelope");
                };
                requests.push(request_body);
                write_json_frame(
                    &mut writer,
                    &Envelope {
                        protocol: hello.protocol,
                        daemon_generation: hello.daemon_generation.clone(),
                        kind: EnvelopeKind::Response {
                            request_id,
                            outcome,
                            body,
                        },
                    },
                    hello.limits.max_frame_bytes as usize,
                )
                .unwrap();
            }
            requests
        });
        // The production lane transport, so every scripted exchange is bounded
        // by the same deadline stream the TUI actually runs over.
        let client = IpcClient::connect(
            crate::runtime::daemon::deadline_transport(
                crate::runtime::daemon::SystemClock::new(),
                client_stream,
                ClientPolicy::tui().timeout_ms,
            ),
            "input-ack-client".to_owned(),
            "input-ack-nonce".to_owned(),
            ClientPolicy::tui(),
            build,
            test_client_workspace(),
        )
        .unwrap();
        (client, server)
    }

    /// A subscription on the scripted fixture's connection epoch.
    #[cfg(unix)]
    fn subscription(id: u64) -> TerminalSubscription {
        TerminalSubscription { id, epoch: 1 }
    }

    /// Installs a scripted connection as the lane of the generation every
    /// terminal in these tests belongs to.
    ///
    /// Lanes are keyed by owner generation in production, so a fixture that
    /// injects a connection has to say which owner it stands for. Every terminal
    /// reference here descends from [`input_terminal_ref`], so they all share one
    /// generation and therefore one lane — exactly the single-generation shape a
    /// build that cannot roll over produces.
    #[cfg(unix)]
    fn scripted_owner_lane(
        client: super::LaneClient,
    ) -> BTreeMap<usagi_core::domain::id::DaemonGeneration, super::LaneClient> {
        BTreeMap::from([(input_terminal_ref().daemon_generation, client)])
    }

    /// Every request that carries a complete `TerminalRef` is delivered to the
    /// generation that reference names, and a request that carries none is
    /// refused rather than sent to whichever lane happens to be open.
    ///
    /// The lane path reads the destination out of the typed payload, so a
    /// scope query (many answers) and control work (the active generation's)
    /// must not resolve to an owner here — they have their own routes
    /// ([4. IPC](../../document/04-ipc.md#owner-generation-routing)).
    #[test]
    fn owner_addressed_requests_route_to_their_reference_and_the_rest_are_refused() {
        use usagi_core::domain::terminal_launch::TerminalLaunchScope;
        use usagi_core::infrastructure::ipc::TerminalRequest;

        let terminal = input_terminal_ref();
        let scope = TerminalLaunchScope {
            workspace_id: terminal.workspace_id,
            session_id: terminal.session_id,
            worktree_id: terminal.worktree_id,
        };
        for request in [
            TerminalRequest::Attach {
                terminal: terminal.clone(),
                geometry: None,
            },
            TerminalRequest::Resume {
                terminal: terminal.clone(),
                after_offset: 0,
            },
            TerminalRequest::Detach {
                terminal: terminal.clone(),
                subscription: 1,
            },
        ] {
            assert_eq!(
                super::owner_of_terminal_request(&request).unwrap(),
                terminal.daemon_generation
            );
        }
        assert_eq!(
            super::owner_of_terminal_request(&TerminalRequest::Inventory {
                scope: scope.clone(),
            }),
            Err(TerminalError::Stale)
        );
        assert_eq!(
            super::owner_of_terminal_request(&TerminalRequest::CompletedInventory { scope }),
            Err(TerminalError::Stale)
        );
    }

    fn input_terminal_ref() -> TerminalRef {
        serde_json::from_value(json!({
            "daemon_generation": "00000000-0000-4000-8000-000000000001",
            "terminal_id": "00000000-0000-4000-8000-000000000002",
            "workspace_id": "00000000-0000-4000-8000-000000000003",
            "session_id": null,
            "worktree_id": "00000000-0000-4000-8000-000000000004"
        }))
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn production_terminal_input_decodes_every_known_ack_outcome() {
        use usagi_core::infrastructure::ipc::ResponseOutcome;
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        let (mut port, server) = terminal_input_port(vec![
            (ResponseOutcome::Ok, json!({ "ack": "Written" })),
            (
                ResponseOutcome::Ok,
                json!({ "ack": { "Cached": { "Cached": "Written" } } }),
            ),
            (ResponseOutcome::Ok, json!({ "ack": "Failed" })),
            (
                ResponseOutcome::Ok,
                json!({ "ack": { "Cached": "Failed" } }),
            ),
            (
                ResponseOutcome::Ok,
                json!({ "ack": { "Ambiguous": { "applied_prefix": 2 } } }),
            ),
            (
                ResponseOutcome::Ok,
                json!({ "ack": { "Cached": { "Ambiguous": { "applied_prefix": 3 } } } }),
            ),
        ]);
        let terminal = input_terminal_ref();

        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 0, OperationId::new(), b"x"),
            Ok(TerminalInputOutcome::Written)
        );
        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 1, OperationId::new(), b"x"),
            Ok(TerminalInputOutcome::Written)
        );
        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 2, OperationId::new(), b"x"),
            Ok(TerminalInputOutcome::Failed)
        );
        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 3, OperationId::new(), b"x"),
            Ok(TerminalInputOutcome::Failed)
        );
        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 4, OperationId::new(), b"abc"),
            Ok(TerminalInputOutcome::Ambiguous { applied_prefix: 2 })
        );
        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 5, OperationId::new(), b"abc"),
            Ok(TerminalInputOutcome::Ambiguous { applied_prefix: 3 })
        );

        drop(port);
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn production_terminal_input_rejects_accepted_as_a_non_final_ack() {
        use usagi_core::infrastructure::ipc::ResponseOutcome;
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        let (mut port, server) = terminal_input_port(vec![(
            ResponseOutcome::Accepted {
                operation_id: usagi_core::infrastructure::ipc::OperationId(
                    OperationId::new().to_string(),
                ),
                operation_revision: 1,
            },
            json!({ "ack": "Written" }),
        )]);

        assert_eq!(
            port.input_terminal(
                &input_terminal_ref(),
                subscription(7),
                0,
                OperationId::new(),
                b"x"
            ),
            Err(TerminalError::InputEffectUnknown)
        );
        // The answer was fully received, so the stream stays consistent: the
        // shared connection — and every peer pane's subscription on it — survives
        // this pane's unknown input effect.
        assert!(!port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(1));
        drop(port);
        server.join().unwrap();
    }

    /// The production wire half of #519: the adapter carries the producer's
    /// operation identity on the input, resolves it with a read-only query, and
    /// never turns an unreadable or absent record into a success.
    #[cfg(unix)]
    #[test]
    fn production_terminal_input_carries_and_resolves_a_durable_operation() {
        use usagi_core::infrastructure::ipc::ResponseOutcome;
        use usagi_core::infrastructure::ipc::{DaemonRequest, TerminalAction, TerminalRequest};
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;
        use usagi_tui::usecase::application::terminal_session::TerminalInputResolution;

        let operation = OperationId::new();
        let (mut port, server) = terminal_input_port(vec![
            (ResponseOutcome::Ok, json!({ "ack": "Written" })),
            (
                ResponseOutcome::Ok,
                json!({ "outcome": "final", "ack": { "Cached": "Written" } }),
            ),
            (ResponseOutcome::Ok, json!({ "outcome": "unknown" })),
            (
                ResponseOutcome::Ok,
                json!({ "outcome": "final", "ack": { "Ambiguous": { "applied_prefix": 9 } } }),
            ),
            (ResponseOutcome::Ok, json!({ "outcome": "sideways" })),
        ]);
        let terminal = input_terminal_ref();

        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 0, operation, b"ab"),
            Ok(TerminalInputOutcome::Written)
        );
        // A cached final normalizes to the outcome it wraps.
        assert_eq!(
            port.terminal_input_outcome(&terminal, operation, 2),
            Ok(TerminalInputResolution::Final(
                TerminalInputOutcome::Written
            ))
        );
        // No record: typed uncertainty, not an error and not a success.
        assert_eq!(
            port.terminal_input_outcome(&terminal, operation, 2),
            Ok(TerminalInputResolution::Unknown)
        );
        // An applied prefix beyond the input it belongs to is fail-closed.
        assert_eq!(
            port.terminal_input_outcome(&terminal, operation, 2),
            Err(TerminalError::InputEffectUnknown)
        );
        // An outcome vocabulary this build cannot read is not "nothing happened".
        assert_eq!(
            port.terminal_input_outcome(&terminal, operation, 2),
            Err(TerminalError::InputEffectUnknown)
        );
        // Every answer was fully received, so the shared connection is intact.
        assert!(!port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(1));
        drop(port);

        let requests = server.join().unwrap();
        let sent: Vec<(TerminalAction, TerminalRequest)> = requests
            .into_iter()
            .filter_map(|body| serde_json::from_value::<DaemonRequest>(body).ok())
            .filter_map(|request| match request {
                DaemonRequest::Terminal { action, payload } => {
                    serde_json::from_value::<TerminalRequest>(payload)
                        .ok()
                        .map(|request| (action, request))
                }
                _ => None,
            })
            .collect();
        assert!(matches!(
            &sent[0],
            (
                TerminalAction::Input,
                TerminalRequest::Input {
                    input_operation: Some(sent),
                    input_seq: 0,
                    ..
                },
            ) if *sent == operation
        ));
        // Each resolution is a read-only query naming the same operation; the
        // bytes are never sent again.
        assert!(sent[1..].iter().all(|entry| matches!(
            entry,
            (
                TerminalAction::InputOutcome,
                TerminalRequest::InputOutcome { input_operation, .. },
            ) if *input_operation == operation
        )));
    }

    /// A daemon without the durable ledger capability is treated as legacy: no
    /// operation identity is put on the wire, and resolution answers unknown
    /// without asking, so the client keeps its uncertainty instead of resending.
    #[cfg(unix)]
    #[test]
    fn a_daemon_without_the_input_operation_capability_fails_closed_to_legacy() {
        use usagi_core::infrastructure::ipc::{DaemonRequest, TerminalRequest};
        use usagi_core::infrastructure::ipc::{
            ResponseOutcome, TERMINAL_INPUT_OPERATION_CAPABILITY,
        };
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;
        use usagi_tui::usecase::application::terminal_session::TerminalInputResolution;

        let (mut port, server) = terminal_input_port_with(
            vec![(ResponseOutcome::Ok, json!({ "ack": "Written" }))],
            |protocol| {
                protocol
                    .capabilities
                    .retain(|capability| capability != TERMINAL_INPUT_OPERATION_CAPABILITY);
            },
        );
        let terminal = input_terminal_ref();
        let operation = OperationId::new();
        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 0, operation, b"ab"),
            Ok(TerminalInputOutcome::Written)
        );
        assert_eq!(
            port.terminal_input_outcome(&terminal, operation, 2),
            Ok(TerminalInputResolution::Unknown)
        );
        drop(port);

        let requests = server.join().unwrap();
        let sent: Vec<TerminalRequest> = requests
            .into_iter()
            .filter_map(|body| serde_json::from_value::<DaemonRequest>(body).ok())
            .filter_map(|request| match request {
                DaemonRequest::Terminal { payload, .. } => {
                    serde_json::from_value::<TerminalRequest>(payload).ok()
                }
                _ => None,
            })
            .collect();
        // Exactly one request: the input, without an operation identity. The
        // resolution never reached the wire.
        assert!(matches!(
            sent.as_slice(),
            [TerminalRequest::Input {
                input_operation: None,
                ..
            }]
        ));
    }

    #[cfg(unix)]
    #[test]
    fn production_terminal_input_protocol_side_effect_controls_unknown_feedback() {
        use usagi_core::infrastructure::ipc::{
            ErrorCode, ProtocolError, ResponseOutcome, SideEffect,
        };
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        for (side_effect, expected) in [
            (SideEffect::None, TerminalError::Unavailable),
            (
                SideEffect::PartialOrUnknown,
                TerminalError::InputEffectUnknown,
            ),
            (SideEffect::Applied, TerminalError::InputEffectUnknown),
            (
                SideEffect::OperationAccepted,
                TerminalError::InputEffectUnknown,
            ),
        ] {
            let mut error = ProtocolError::new(ErrorCode::Unavailable, "scripted input failure");
            error.side_effect = side_effect;
            let (mut port, server) =
                terminal_input_port(vec![(ResponseOutcome::Error(error), json!(null))]);

            assert_eq!(
                port.input_terminal(
                    &input_terminal_ref(),
                    subscription(7),
                    0,
                    OperationId::new(),
                    b"x"
                ),
                Err(expected),
                "side effect {side_effect:?}"
            );
            // A protocol error is a finished request on a healthy socket, whatever
            // its side effect: the shared connection is kept so peer panes keep
            // their attachments.
            assert!(!port.terminals.is_empty(), "side effect {side_effect:?}");
            assert_eq!(port.terminal_connection_epoch(), Some(1));
            drop(port);
            server.join().unwrap();
        }
    }

    /// A second daemon-owned terminal, so two panes share one connection.
    #[cfg(unix)]
    fn peer_terminal_ref() -> TerminalRef {
        let mut terminal = input_terminal_ref();
        terminal.terminal_id = TerminalId::new();
        terminal
    }

    /// The terminal actions one scripted connection received, in order.
    #[cfg(unix)]
    fn terminal_actions(requests: Vec<serde_json::Value>) -> Vec<String> {
        use usagi_core::infrastructure::ipc::{DaemonRequest, TerminalRequest};

        requests
            .into_iter()
            .filter_map(|body| serde_json::from_value::<DaemonRequest>(body).ok())
            .filter_map(|request| match request {
                DaemonRequest::Terminal { action, payload } => {
                    serde_json::from_value::<TerminalRequest>(payload)
                        .ok()
                        .map(|request| (action, request))
                }
                _ => None,
            })
            .map(|(action, request)| match request {
                TerminalRequest::Input {
                    subscription,
                    input_seq,
                    ..
                } => format!("input#{input_seq}@{subscription}"),
                TerminalRequest::Attach { .. } => "attach".to_owned(),
                TerminalRequest::Detach { subscription, .. } => format!("detach@{subscription}"),
                _ => format!("{action:?}").to_lowercase(),
            })
            .collect()
    }

    /// The shared attach / input / detach connection is only replaced by a
    /// transport failure, and that replacement invalidates every pane's
    /// subscription at once.
    ///
    /// This is the production half of the cross-pane contract: a fully received
    /// `resync_required` for one pane keeps the socket its peers are attached on,
    /// while an EOF advances the epoch so no pane can spend a keystroke on an
    /// attachment the daemon released. Releasing a superseded subscription must
    /// leave neither the fresh attachment nor its output registration behind.
    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)] // Two scripted connections are one epoch contract.
    fn production_shared_connection_epoch_survives_protocol_errors_and_invalidates_on_eof() {
        use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        let geometry = Geometry { cols: 20, rows: 3 };
        let attach_body = |subscription: u64| {
            json!({
                "subscription": subscription,
                "snapshot": {
                    "revision": 1,
                    "output_offset": 0,
                    "base_offset": 0,
                    "screen": screen_checkpoint_value(b"", 3, 20),
                    "exited": null
                }
            })
        };
        let agent = input_terminal_ref();
        let generic = peer_terminal_ref();

        // The first connection serves both panes, then stops answering: the ninth
        // request reads EOF, exactly as a restarted daemon leaves it.
        let (client, first) = scripted_terminal_connection(
            vec![
                (ResponseOutcome::Ok, attach_body(11)),
                (ResponseOutcome::Ok, attach_body(12)),
                (ResponseOutcome::Ok, json!({ "ack": "Written" })),
                (ResponseOutcome::Ok, json!({ "ack": "Written" })),
                (
                    ResponseOutcome::Error(ProtocolError::new(
                        ErrorCode::ResyncRequired,
                        "scripted pane-local resync",
                    )),
                    json!(null),
                ),
                (ResponseOutcome::Ok, attach_body(13)),
                (ResponseOutcome::Ok, json!({})),
                (ResponseOutcome::Ok, json!({ "ack": "Written" })),
            ],
            |_| {},
        );
        let mut port = DaemonAgentCommandPort {
            terminals: scripted_owner_lane(client),
            polls: BTreeMap::new(),
            // The pump answers every registered terminal, so a lost registration
            // is observable as output that stops arriving.
            pump: Some(TerminalPollPump::spawn(|fence| {
                Ok(vec![TerminalChunk {
                    start_offset: fence.after_offset,
                    end_offset: fence.after_offset + 2,
                    data: b"hi".to_vec(),
                }])
            })),
            inventory: None,
            terminal_epoch: 1,
            attachments: Vec::new(),
            restore_connection: None,
            terminal_watch_cancelled: None,
        };

        let agent_first = port.attach_terminal(&agent, geometry).unwrap();
        let generic_first = port.attach_terminal(&generic, geometry).unwrap();
        assert_eq!(agent_first.subscription, subscription(11));
        assert_eq!(generic_first.subscription, subscription(12));
        assert_eq!(
            port.input_terminal(
                &agent,
                agent_first.subscription,
                0,
                OperationId::new(),
                b"a"
            ),
            Ok(TerminalInputOutcome::Written)
        );
        assert_eq!(
            port.input_terminal(
                &generic,
                generic_first.subscription,
                0,
                OperationId::new(),
                b"b"
            ),
            Ok(TerminalInputOutcome::Written)
        );

        // One pane's fully received `resync_required` keeps the shared connection,
        // so the peer's subscription and the epoch are untouched.
        assert_eq!(
            port.attach_terminal(&agent, geometry),
            Err(TerminalError::ResyncRequired)
        );
        assert!(!port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(1));

        // That pane resyncs on the same connection and releases its superseded
        // subscription there — without revoking the attachment, or the output
        // registration, that replaced it.
        let agent_resync = port.attach_terminal(&agent, geometry).unwrap();
        assert_eq!(agent_resync.subscription, subscription(13));
        port.detach_terminal(&agent, agent_first.subscription);
        let mut streamed = Vec::new();
        for _ in 0..200 {
            streamed = port.poll_terminal(&agent, 0).unwrap();
            if !streamed.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !streamed.is_empty(),
            "the superseded release unregistered the fresh attachment's output"
        );
        // Same connection, so the daemon's ledger for this client continues.
        assert_eq!(
            port.input_terminal(
                &agent,
                agent_resync.subscription,
                1,
                OperationId::new(),
                b"a2"
            ),
            Ok(TerminalInputOutcome::Written)
        );

        // The next request reads EOF. The connection is dropped and the epoch
        // advances, which invalidates both panes' subscriptions at once.
        assert_eq!(
            port.attach_terminal(&generic, geometry),
            Err(TerminalError::Unavailable)
        );
        assert!(port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(2));

        // A replaced subscription is refused before any connection is opened, so
        // the keystroke is definitely unwritten instead of rejected as unattached.
        assert_eq!(
            port.input_terminal(
                &generic,
                generic_first.subscription,
                1,
                OperationId::new(),
                b"lost"
            ),
            Err(TerminalError::Unavailable)
        );
        // Its release is local too: nothing is sent, and no connection is opened
        // to send it on.
        port.detach_terminal(&generic, generic_first.subscription);
        port.detach_terminal(&agent, agent_resync.subscription);
        assert!(port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(2));

        // The reconnect the next attach performs, with the replacement connection
        // injected in place of the real socket.
        let (replacement, second) = scripted_terminal_connection(
            vec![
                (ResponseOutcome::Ok, attach_body(21)),
                (ResponseOutcome::Ok, json!({ "ack": "Written" })),
            ],
            |_| {},
        );
        port.terminals = scripted_owner_lane(replacement);
        let generic_second = port.attach_terminal(&generic, geometry).unwrap();
        assert_eq!(
            generic_second.subscription,
            TerminalSubscription { id: 21, epoch: 2 }
        );
        // A new connection means a new daemon-side ledger, so the first input on
        // it starts at zero and is written once.
        assert_eq!(
            port.input_terminal(
                &generic,
                generic_second.subscription,
                0,
                OperationId::new(),
                b"k"
            ),
            Ok(TerminalInputOutcome::Written)
        );

        drop(port);
        // Nothing was sent for the replaced subscriptions, and on each connection
        // the attach precedes every input for that pane.
        assert_eq!(
            terminal_actions(first.join().unwrap()),
            vec![
                "attach",
                "attach",
                "input#0@11",
                "input#0@12",
                "attach",
                "attach",
                "detach@11",
                "input#1@13",
            ]
        );
        assert_eq!(
            terminal_actions(second.join().unwrap()),
            vec!["attach", "input#0@21"]
        );
    }

    /// A daemon that stops answering while keeping the socket open — the shape a
    /// hung daemon has, as distinct from the EOF a restarted one leaves.
    ///
    /// It answers `replies` in order, then reads one more request and answers
    /// nothing, holding the connection until the returned server is joined. The
    /// client can therefore only be freed by its own armed lane deadline, which is
    /// exactly what these fixtures need to prove.
    #[cfg(unix)]
    struct HungTerminalServer {
        release: mpsc::Sender<()>,
        handle: std::thread::JoinHandle<Vec<serde_json::Value>>,
    }

    #[cfg(unix)]
    impl HungTerminalServer {
        /// Releases the held connection and yields the request bodies it read.
        fn join(self) -> Vec<serde_json::Value> {
            let _ = self.release.send(());
            self.handle.join().unwrap()
        }
    }

    #[cfg(unix)]
    fn hung_terminal_connection(
        replies: Vec<(
            usagi_core::infrastructure::ipc::ResponseOutcome,
            serde_json::Value,
        )>,
    ) -> (super::LaneClient, HungTerminalServer) {
        use std::os::unix::net::UnixStream;

        use usagi_core::infrastructure::client::{ClientPolicy, IpcClient};
        use usagi_core::infrastructure::ipc::{
            BuildIdentity, DaemonGeneration, Envelope, EnvelopeKind, read_json_frame,
            write_json_frame,
        };
        use usagi_daemon::presentation::ipc::{handshake, server_protocol};

        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let build = BuildIdentity {
            version: "test".to_owned(),
            commit: "test".to_owned(),
            target: "test".to_owned(),
            artifact: "test-artifact".to_owned(),
        };
        let protocol = server_protocol(
            DaemonGeneration("hung-lane-test".to_owned()),
            "hung-lane-connection".to_owned(),
            build.clone(),
            usagi_core::domain::daemon::DaemonRecord::identified(2, "test-process"),
            TEST_WORKSPACE_ROOT.to_owned(),
        );
        let (release, released) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut reader = server_stream.try_clone().unwrap();
            let mut writer = server_stream;
            let hello = handshake(&mut reader, &mut writer, &protocol)
                .unwrap()
                .unwrap();
            let limit = hello.limits.max_frame_bytes as usize;
            let mut requests = Vec::new();
            let mut replies = replies.into_iter();
            while let Ok(Some(request)) = read_json_frame::<Envelope>(&mut reader, limit) {
                let EnvelopeKind::Request {
                    request_id,
                    body: request_body,
                    ..
                } = request.kind
                else {
                    panic!("terminal client sent a non-request envelope");
                };
                requests.push(request_body);
                let Some((outcome, body)) = replies.next() else {
                    // Read but never answered: the daemon may already have applied
                    // this request's effect, so the client must treat it as unknown
                    // rather than undelivered.
                    break;
                };
                write_json_frame(
                    &mut writer,
                    &Envelope {
                        protocol: hello.protocol,
                        daemon_generation: hello.daemon_generation.clone(),
                        kind: EnvelopeKind::Response {
                            request_id,
                            outcome,
                            body,
                        },
                    },
                    limit,
                )
                .unwrap();
            }
            // Hold the socket open so nothing but the client's own deadline can
            // end its wait.
            let _ = released.recv();
            requests
        });
        let client = IpcClient::connect(
            crate::runtime::daemon::deadline_transport(
                crate::runtime::daemon::SystemClock::new(),
                client_stream,
                ClientPolicy::tui().timeout_ms,
            ),
            "hung-lane-client".to_owned(),
            "hung-lane-nonce".to_owned(),
            ClientPolicy::tui(),
            build,
            test_client_workspace(),
        )
        .unwrap();
        (client, HungTerminalServer { release, handle })
    }

    #[cfg(unix)]
    fn lane_port(client: super::LaneClient) -> DaemonAgentCommandPort {
        DaemonAgentCommandPort {
            terminals: scripted_owner_lane(client),
            polls: BTreeMap::new(),
            pump: Some(TerminalPollPump::spawn(|_| Ok(Vec::new()))),
            inventory: None,
            terminal_epoch: 1,
            attachments: Vec::new(),
            restore_connection: None,
            terminal_watch_cancelled: None,
        }
    }

    /// A hung daemon costs one keystroke its lane budget, not the UI.
    ///
    /// The attach/input lane used to be a plain socket with no deadline at all,
    /// so a daemon that read an `Input` and stopped answering froze the render
    /// thread forever (#553). It is now re-armed per request with
    /// [`TerminalLaneBudget`], and the overrun is handled as the ambiguity it is:
    /// the daemon may already have written the bytes to the PTY, so the keystroke
    /// is **never** replayed. It is resolved by the read-only `InputOutcome`
    /// query against the durable operation ledger (#519), which is the only lane
    /// action the retry table lets a fresh connection carry.
    #[cfg(unix)]
    #[test]
    fn a_hung_daemon_bounds_one_keystroke_and_resolves_it_by_ledger_query() {
        use usagi_core::infrastructure::ipc::ResponseOutcome;
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;
        use usagi_tui::usecase::application::terminal_session::TerminalInputResolution;

        let (client, hung) = hung_terminal_connection(Vec::new());
        let mut port = lane_port(client);
        let terminal = input_terminal_ref();
        let operation = OperationId::new();

        let started = Instant::now();
        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 0, operation, b"ab"),
            Err(TerminalError::InputEffectUnknown)
        );
        let elapsed = started.elapsed();

        // The budget plus scheduler slack, and nowhere near the surface policy's
        // two seconds that the lane would otherwise have inherited.
        assert!(
            elapsed >= Duration::from_millis(TerminalLaneBudget::INPUT_MS - CLOCK_GRANULARITY_MS),
            "the deadline was actually reached: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(TerminalLaneBudget::INPUT_MS * 4),
            "one keystroke stayed within its lane budget: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(ClientPolicy::tui().timeout_ms));

        // The socket's position is unknown after the overrun, so the lane is
        // dropped and the epoch advances: every pane re-attaches (#523).
        assert!(port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(2));

        // Exactly one write reached the daemon, and it was never repeated.
        assert_eq!(terminal_actions(hung.join()), vec!["input#0@7"]);

        // Resolution runs on the replacement connection, as a read-only query
        // naming the same operation. The recorded final is projected exactly as
        // the lost acknowledgement would have been.
        let (replacement, ledger) = scripted_terminal_connection(
            vec![(
                ResponseOutcome::Ok,
                json!({ "outcome": "final", "ack": "Written" }),
            )],
            |_| {},
        );
        port.terminals = scripted_owner_lane(replacement);
        assert_eq!(
            port.terminal_input_outcome(&terminal, operation, 2),
            Ok(TerminalInputResolution::Final(
                TerminalInputOutcome::Written
            ))
        );
        drop(port);
        assert_eq!(
            terminal_actions(ledger.join().unwrap()),
            vec!["inputoutcome"]
        );
    }

    /// A keystroke whose request never reached the daemon is still reported as
    /// unknown, and still never resent.
    ///
    /// Once the write was attempted the client cannot distinguish "not sent" from
    /// "applied but the acknowledgement was lost", so it fails closed. What it
    /// must not do is decide the byte is undelivered and send it again: the
    /// resolution is the read-only ledger query. Here the daemon closed before
    /// reading anything, so the true effect count is zero — and the number of
    /// requests it received stays zero, proving no replay was attempted.
    #[cfg(unix)]
    #[test]
    fn a_request_that_never_reached_the_daemon_reports_unknown_without_resending() {
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        // Answers nothing and closes without reading: dispatch never happened.
        let (client, server) = scripted_terminal_connection(Vec::new(), |_| {});
        // The deadline transport still exposes the socket underneath, which is
        // what the restore watcher clones to peek for EOF; arming the lane must
        // not take that away.
        assert!(
            crate::runtime::daemon::lane_socket(&client)
                .try_clone()
                .is_ok()
        );
        let mut port = lane_port(client);

        assert_eq!(
            port.input_terminal(
                &input_terminal_ref(),
                subscription(7),
                0,
                OperationId::new(),
                b"ab"
            ),
            Err(TerminalError::InputEffectUnknown)
        );
        assert!(port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(2));
        drop(port);
        assert_eq!(
            terminal_actions(server.join().unwrap()),
            [] as [std::string::String; 0]
        );
    }

    /// A lane deadline on one pane does not leave the others stranded: it drops
    /// the shared lane, and every pane comes back through the epoch path (#523).
    ///
    /// This is the cross-pane half of the deadline contract. The peer pane's
    /// subscription belongs to the epoch that just ended, so its next keystroke
    /// is refused *locally* — nothing is written, so the effect is definitively
    /// zero — and re-attaching on the fresh epoch restores both panes.
    #[cfg(unix)]
    #[test]
    fn a_lane_deadline_on_one_pane_reattaches_every_pane_through_the_epoch() {
        use usagi_core::infrastructure::ipc::ResponseOutcome;
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        let geometry = Geometry { cols: 20, rows: 3 };
        let attach_body = |subscription: u64| {
            json!({
                "subscription": subscription,
                "snapshot": {
                    "revision": 1,
                    "output_offset": 0,
                    "base_offset": 0,
                    "screen": screen_checkpoint_value(b"", 3, 20),
                    "exited": null
                }
            })
        };
        let agent = input_terminal_ref();
        let peer = peer_terminal_ref();

        // Both panes attach, then the daemon hangs on the agent pane's attach.
        let (client, hung) = hung_terminal_connection(vec![
            (ResponseOutcome::Ok, attach_body(11)),
            (ResponseOutcome::Ok, attach_body(12)),
        ]);
        let mut port = lane_port(client);
        let agent_first = port.attach_terminal(&agent, geometry).unwrap();
        let peer_first = port.attach_terminal(&peer, geometry).unwrap();
        assert_eq!(agent_first.subscription, subscription(11));
        assert_eq!(peer_first.subscription, subscription(12));

        let started = Instant::now();
        assert_eq!(
            port.attach_terminal(&agent, geometry),
            Err(TerminalError::Unavailable)
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed
                >= Duration::from_millis(TerminalLaneBudget::SNAPSHOT_MS - CLOCK_GRANULARITY_MS),
            "the snapshot budget was actually reached: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(TerminalLaneBudget::SNAPSHOT_MS * 4),
            "a tab switch stayed within its lane budget: {elapsed:?}"
        );
        assert!(port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(2));
        assert_eq!(
            terminal_actions(hung.join()),
            vec!["attach", "attach", "attach"]
        );

        // The peer pane never asked for anything, yet its subscription is from the
        // epoch that ended. Its next keystroke is refused before a connection is
        // even opened, so the byte is definitely unwritten rather than rejected as
        // unattached.
        assert_eq!(
            port.input_terminal(&peer, peer_first.subscription, 0, OperationId::new(), b"x"),
            Err(TerminalError::Unavailable)
        );

        // Re-attaching on the fresh epoch restores both panes on the replacement
        // connection, and each one's input sequence starts from that connection's
        // own ledger.
        let (replacement, second) = scripted_terminal_connection(
            vec![
                (ResponseOutcome::Ok, attach_body(21)),
                (ResponseOutcome::Ok, attach_body(22)),
                (ResponseOutcome::Ok, json!({ "ack": "Written" })),
                (ResponseOutcome::Ok, json!({ "ack": "Written" })),
            ],
            |_| {},
        );
        port.terminals = scripted_owner_lane(replacement);
        let agent_second = port.attach_terminal(&agent, geometry).unwrap();
        let peer_second = port.attach_terminal(&peer, geometry).unwrap();
        assert_eq!(
            agent_second.subscription,
            TerminalSubscription { id: 21, epoch: 2 }
        );
        assert_eq!(
            peer_second.subscription,
            TerminalSubscription { id: 22, epoch: 2 }
        );
        for (terminal, attached) in [(&agent, agent_second), (&peer, peer_second)] {
            assert_eq!(
                port.input_terminal(terminal, attached.subscription, 0, OperationId::new(), b"k"),
                Ok(TerminalInputOutcome::Written)
            );
        }
        drop(port);
        assert_eq!(
            terminal_actions(second.join().unwrap()),
            vec!["attach", "attach", "input#0@21", "input#0@22"]
        );
    }

    /// A resize failure drops only its own lane: the shared attach / input
    /// connection, its epoch, and every pane's subscription survive it.
    #[cfg(unix)]
    #[test]
    fn production_resize_lane_failure_keeps_the_shared_connection_and_epoch() {
        use usagi_core::infrastructure::ipc::ResponseOutcome;
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        let geometry = Geometry { cols: 20, rows: 3 };
        let (mut port, server) =
            terminal_input_port(vec![(ResponseOutcome::Ok, json!({ "ack": "Written" }))]);
        // The resize lane answers nothing and closes, which is the read timeout /
        // EOF the deadline-bounded lane is there to contain.
        let (resize_lane, resize_server) = scripted_terminal_connection(Vec::new(), |_| {});
        port.polls = scripted_owner_lane(resize_lane);
        let terminal = input_terminal_ref();

        assert_eq!(
            port.resize_terminal(&terminal, geometry),
            Err(TerminalError::Unavailable)
        );

        assert_eq!(port.pump.as_ref().unwrap().metrics().wakes, 0);
        assert!(port.polls.is_empty());
        assert!(!port.terminals.is_empty());
        assert_eq!(port.terminal_connection_epoch(), Some(1));
        // The subscription taken before the resize is still current, so the pane
        // keeps writing without reattaching.
        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 0, OperationId::new(), b"x"),
            Ok(TerminalInputOutcome::Written)
        );

        drop(port);
        server.join().unwrap();
        resize_server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn production_malformed_attach_on_same_socket_keeps_epoch_and_next_input_sequence() {
        use usagi_core::infrastructure::ipc::ResponseOutcome;
        use usagi_core::infrastructure::ipc::{DaemonRequest, TerminalAction, TerminalRequest};
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        let valid_attach = json!({
            "subscription": 8,
            "snapshot": {
                "revision": 3,
                "output_offset": 0,
                "base_offset": 0,
                "screen": screen_checkpoint_value(b"", 3, 20),
                "exited": null
            }
        });
        let (mut port, server) = terminal_input_port(vec![
            (ResponseOutcome::Ok, json!({ "ack": "Written" })),
            (ResponseOutcome::Ok, json!({ "snapshot": {} })),
            (ResponseOutcome::Ok, valid_attach),
            (ResponseOutcome::Ok, json!({ "ack": "Written" })),
        ]);
        let terminal = input_terminal_ref();

        assert_eq!(
            port.input_terminal(&terminal, subscription(7), 0, OperationId::new(), b"a"),
            Ok(TerminalInputOutcome::Written)
        );
        assert_eq!(
            port.attach_terminal(&terminal, Geometry { cols: 20, rows: 3 }),
            Err(TerminalError::Unavailable)
        );
        assert!(!port.terminals.is_empty());
        let attach = port
            .attach_terminal(&terminal, Geometry { cols: 20, rows: 3 })
            .unwrap();
        assert_eq!(attach.subscription.epoch, 1);
        assert_eq!(
            port.input_terminal(&terminal, attach.subscription, 1, OperationId::new(), b"b"),
            Ok(TerminalInputOutcome::Written)
        );

        drop(port);
        let requests = server.join().unwrap();
        let input_sequences = requests
            .into_iter()
            .filter_map(|body| serde_json::from_value::<DaemonRequest>(body).ok())
            .filter_map(|request| match request {
                DaemonRequest::Terminal {
                    action: TerminalAction::Input,
                    payload,
                } => serde_json::from_value::<TerminalRequest>(payload).ok(),
                _ => None,
            })
            .filter_map(|request| match request {
                TerminalRequest::Input { input_seq, .. } => Some(input_seq),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(input_sequences, vec![0, 1]);
    }

    #[cfg(unix)]
    #[test]
    fn production_attach_uses_checkpoints_and_never_parses_a_legacy_tail() {
        use usagi_core::infrastructure::ipc::{
            ProtocolRange, ResponseOutcome, TERMINAL_SCREEN_CHECKPOINT_CAPABILITY,
            TERMINAL_WIRE_GENERATION,
        };
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        type Adjust = fn(&mut usagi_core::infrastructure::ipc::ServerProtocol);

        // A raw tail cut mid-CSI. Whatever the negotiation outcome, no path may
        // decode these bytes into a screen.
        let truncated_tail = b"\x1b[31mred\x1b[".to_vec();
        let snapshot = |replay: &[u8]| {
            json!({
                "subscription": 4,
                "snapshot": {
                    "revision": 2,
                    "base_offset": 0,
                    "output_offset": 0,
                    "screen": screen_checkpoint_value(b"hi", 3, 20),
                    "replay": replay,
                    "exited": null
                }
            })
        };

        let cases: [(&str, Adjust, bool); 3] = [
            // New client × new daemon: capability present, common revision 2.
            ("checkpoint", |_| {}, true),
            // New client × new-enough revision but no capability advertised:
            // the capability is the truth source, so this stays legacy.
            (
                "capability absent",
                |protocol| {
                    protocol
                        .capabilities
                        .retain(|capability| capability != TERMINAL_SCREEN_CHECKPOINT_CAPABILITY);
                },
                false,
            ),
            // New client × old daemon: the common revision falls back to 1.
            (
                "revision 1 daemon",
                |protocol| {
                    protocol.supported_protocols = vec![ProtocolRange {
                        generation: TERMINAL_WIRE_GENERATION,
                        min_revision: 0,
                        max_revision: 1,
                    }];
                },
                false,
            ),
        ];

        for (name, adjust, expects_checkpoint) in cases {
            let (mut port, server) = terminal_input_port_with(
                vec![(ResponseOutcome::Ok, snapshot(&truncated_tail))],
                adjust,
            );
            let attach = port
                .attach_terminal(&input_terminal_ref(), Geometry { cols: 20, rows: 3 })
                .expect("scripted attach decodes");

            match attach.screen {
                TerminalAttachScreen::Checkpoint(checkpoint) => {
                    assert!(
                        expects_checkpoint,
                        "{name} must not use the checkpoint path"
                    );
                    assert_eq!(checkpoint.geometry.rows, 3);
                    assert_eq!(checkpoint.geometry.cols, 20);
                }
                TerminalAttachScreen::HistoryUnavailable => {
                    assert!(!expects_checkpoint, "{name} must use the checkpoint path");
                }
            }
            assert_eq!(attach.revision, 2, "{name}");
            drop(port);
            server.join().unwrap();
        }
    }

    #[test]
    fn attach_screen_decoder_fails_closed_on_an_unusable_checkpoint_frame() {
        let checkpoint = screen_checkpoint_value(b"ok", 2, 4);
        let frame = |base: u64, screen: serde_json::Value| json!({ "revision": 1, "base_offset": base, "output_offset": 9, "screen": screen });

        // A checkpoint is complete at `output_offset`; a frame that also claims a
        // tail is refused instead of being restored and then double-fed.
        assert_eq!(
            decode_attach_screen(
                TerminalSnapshotMode::Checkpoint,
                &frame(0, checkpoint.clone()),
                0,
                9,
            ),
            Err(TerminalError::Unavailable)
        );
        // A missing or malformed checkpoint is refused rather than approximated.
        for screen in [json!(null), json!({ "schema_version": 1 })] {
            assert_eq!(
                decode_attach_screen(TerminalSnapshotMode::Checkpoint, &frame(9, screen), 9, 9),
                Err(TerminalError::Unavailable)
            );
        }
        assert!(matches!(
            decode_attach_screen(
                TerminalSnapshotMode::Checkpoint,
                &frame(9, checkpoint),
                9,
                9
            ),
            Ok(TerminalAttachScreen::Checkpoint(_))
        ));
        // The legacy path ignores the frame entirely: an offset mismatch or a
        // mid-escape tail can never turn into parsed screen state.
        assert_eq!(
            decode_attach_screen(
                TerminalSnapshotMode::LegacyFailClosed,
                &json!({ "replay": b"\x1b[31m".to_vec() }),
                0,
                9,
            ),
            Ok(TerminalAttachScreen::HistoryUnavailable)
        );
    }

    #[test]
    fn terminal_input_ack_decoder_rejects_malformed_or_unsafe_outcomes() {
        let invalid = [
            json!(null),
            json!({}),
            json!({ "ack": "Unknown" }),
            json!({ "ack": "Written", "extra": true }),
            json!({ "ack": { "Ambiguous": { "applied_prefix": 0 } } }),
            json!({ "ack": { "Ambiguous": { "applied_prefix": 4 } } }),
            json!({ "ack": { "Ambiguous": { "applied_prefix": 1, "extra": true } } }),
            json!({ "ack": { "Cached": { "Other": "Written" } } }),
        ];
        for body in invalid {
            assert_eq!(
                decode_terminal_input_ack(&body, 3),
                Err(TerminalError::InputEffectUnknown)
            );
        }

        let mut too_deep = json!("Written");
        for _ in 0..=super::MAX_CACHED_INPUT_ACK_DEPTH {
            too_deep = json!({ "Cached": too_deep });
        }
        assert_eq!(
            decode_terminal_input_ack(&json!({ "ack": too_deep }), 1),
            Err(TerminalError::InputEffectUnknown)
        );
    }

    #[test]
    fn the_resize_answer_reports_the_shared_viewport_and_ignores_a_malformed_one() {
        // The daemon answers a resize with the terminal as it now stands, which
        // is the viewport every window sharing it decodes at.
        assert_eq!(
            reply_geometry(&json!({ "geometry": { "cols": 40, "rows": 10 } })),
            Some(Geometry { cols: 40, rows: 10 })
        );
        // Anything the daemon could not have produced leaves the caller with the
        // geometry it asked for rather than an invented one.
        for body in [
            json!({}),
            json!({ "geometry": {} }),
            json!({ "geometry": { "cols": 40 } }),
            json!({ "geometry": { "cols": -1, "rows": 10 } }),
            json!({ "geometry": { "cols": 40, "rows": 100_000 } }),
        ] {
            assert_eq!(reply_geometry(&body), None, "{body}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn production_terminal_input_reports_ack_loss_as_unknown_without_resend() {
        use std::os::unix::net::UnixStream;

        use usagi_core::infrastructure::client::{ClientPolicy, IpcClient};
        use usagi_core::infrastructure::ipc::{
            BuildIdentity, DaemonGeneration, Envelope, read_json_frame,
        };
        use usagi_daemon::presentation::ipc::{handshake, server_protocol};
        use usagi_tui::usecase::application::agent_runtime_ports::AgentCommandPort;

        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let build = BuildIdentity {
            version: "test".to_owned(),
            commit: "test".to_owned(),
            target: "test".to_owned(),
            artifact: "test-artifact".to_owned(),
        };
        let protocol = server_protocol(
            DaemonGeneration("input-ack-loss-test".to_owned()),
            "input-ack-loss-connection".to_owned(),
            build.clone(),
            usagi_core::domain::daemon::DaemonRecord::identified(2, "test-process"),
            TEST_WORKSPACE_ROOT.to_owned(),
        );
        let server = std::thread::spawn(move || {
            let mut reader = server_stream.try_clone().unwrap();
            let mut writer = server_stream;
            let hello = handshake(&mut reader, &mut writer, &protocol)
                .unwrap()
                .unwrap();
            let request =
                read_json_frame::<Envelope>(&mut reader, hello.limits.max_frame_bytes as usize)
                    .unwrap();
            assert!(
                request.is_some(),
                "exactly one input request reaches the server"
            );
            // Close after consuming the request but before writing its ACK.
        });
        let client = IpcClient::connect(
            crate::runtime::daemon::deadline_transport(
                crate::runtime::daemon::SystemClock::new(),
                client_stream,
                ClientPolicy::tui().timeout_ms,
            ),
            "input-ack-loss-client".to_owned(),
            "input-ack-loss-nonce".to_owned(),
            ClientPolicy::tui(),
            build,
            test_client_workspace(),
        )
        .unwrap();
        let mut port = DaemonAgentCommandPort {
            terminals: scripted_owner_lane(client),
            polls: BTreeMap::new(),
            pump: Some(TerminalPollPump::spawn(|_| Ok(Vec::new()))),
            inventory: None,
            terminal_epoch: 1,
            attachments: Vec::new(),
            restore_connection: None,
            terminal_watch_cancelled: None,
        };

        assert_eq!(
            port.input_terminal(
                &input_terminal_ref(),
                subscription(7),
                0,
                OperationId::new(),
                b"x"
            ),
            Err(TerminalError::InputEffectUnknown)
        );
        assert!(port.terminals.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn decode_terminal_poll_returns_output_chunks_while_running() {
        let body = json!({
            "output": [{"start_offset": 0, "end_offset": 3, "data": b"abc".to_vec()}],
            "exited": false,
        });
        assert_eq!(
            decode_terminal_poll(&body),
            Ok(vec![TerminalChunk {
                start_offset: 0,
                end_offset: 3,
                data: b"abc".to_vec(),
            }])
        );
    }

    #[test]
    fn decode_terminal_poll_treats_a_missing_exited_flag_as_running() {
        // A daemon reply that omits `exited` (or predates the field) must not be
        // read as an exit, so a live pane tab is never dropped spuriously.
        let body = json!({ "output": [] });
        assert_eq!(decode_terminal_poll(&body), Ok(Vec::new()));
    }

    #[test]
    fn decode_terminal_poll_surfaces_exit_once_output_is_drained() {
        let body = json!({ "output": [], "exited": true });
        assert_eq!(decode_terminal_poll(&body), Err(TerminalError::Exited));
    }

    #[test]
    fn decode_terminal_poll_yields_final_output_before_reporting_exit() {
        // The exit reply may still carry fresh output; it is applied first and the
        // exit is reported on the next (drained) poll, preserving final output.
        let body = json!({
            "output": [{"start_offset": 6, "end_offset": 8, "data": b"hi".to_vec()}],
            "exited": true,
        });
        assert_eq!(
            decode_terminal_poll(&body),
            Ok(vec![TerminalChunk {
                start_offset: 6,
                end_offset: 8,
                data: b"hi".to_vec(),
            }])
        );
    }

    #[test]
    fn decode_terminal_poll_rejects_a_malformed_output_frame() {
        let body = json!({ "output": [{"end_offset": 3, "data": b"abc".to_vec()}] });
        assert_eq!(decode_terminal_poll(&body), Err(TerminalError::Unavailable));
        let body = json!({ "output": [{"start_offset": 0, "data": b"abc".to_vec()}] });
        assert_eq!(decode_terminal_poll(&body), Err(TerminalError::Unavailable));
    }

    #[test]
    fn terminal_inventory_decode_is_all_or_nothing() {
        let terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: WorkspaceId::new(),
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let entry = usagi_core::domain::terminal_launch::TerminalInventoryEntry {
            terminal: terminal.clone(),
            kind: usagi_core::domain::terminal_launch::TerminalKind::Terminal,
            live: true,
        };
        assert_eq!(
            decode_terminal_inventory(&json!({"terminals": [entry]})),
            Ok(vec![entry.clone()])
        );
        assert_eq!(
            decode_terminal_inventory(&json!({"terminals": [{"live": true}]})),
            Err(TerminalError::Unavailable)
        );
        assert_eq!(
            decode_terminal_inventory(&json!({})),
            Err(TerminalError::Unavailable)
        );
        let scope = TerminalLaunchScope {
            workspace_id: terminal.workspace_id,
            session_id: terminal.session_id,
            worktree_id: terminal.worktree_id,
        };
        assert!(terminal_inventory_matches_scope(
            std::slice::from_ref(&entry),
            &scope
        ));
        let mut wrong_worktree = entry;
        wrong_worktree.terminal.worktree_id = WorktreeId::new();
        assert!(!terminal_inventory_matches_scope(&[wrong_worktree], &scope));
    }

    #[test]
    fn passive_restore_socket_eof_emits_one_reconnect_epoch_and_drop_cancels_watchers() {
        use usagi_core::infrastructure::ipc::{
            Bootstrap, DEFAULT_MAX_FRAME_BYTES, ErrorCode, ProtocolError, read_json_frame,
            write_json_frame,
        };
        use usagi_daemon::infrastructure::unix_transport::{SecureUnixListener, connect_current};

        let temporary = tempfile::tempdir().unwrap();
        let listener = SecureUnixListener::bind(
            temporary.path(),
            usagi_core::infrastructure::ipc::DaemonGeneration("restore-watch".to_owned()),
        )
        .unwrap();
        let stream = connect_current(temporary.path()).unwrap();
        let peer = loop {
            match listener.accept() {
                Ok(peer) => break peer,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                }
                Err(error) => panic!("fixture listener failed: {error}"),
            }
        };
        let (mut events, publisher) =
            DaemonRestoreConnectionPort::channel(temporary.path().to_path_buf());
        let _watch = publisher.watch(stream);
        std::thread::sleep(Duration::from_millis(75));
        assert_eq!(events.take_reconnected_epoch(), None);

        drop(peer);
        let responder = std::thread::spawn(move || {
            let mut peer = loop {
                match listener.accept() {
                    Ok(peer) => break peer,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now();
                    }
                    Err(error) => panic!("fixture listener failed: {error}"),
                }
            };
            peer.set_nonblocking(false).unwrap();
            assert!(matches!(
                read_json_frame::<Bootstrap>(&mut peer, DEFAULT_MAX_FRAME_BYTES).unwrap(),
                Some(Bootstrap::ClientHello(_))
            ));
            write_json_frame(
                &mut peer,
                &Bootstrap::Error(ProtocolError::new(
                    ErrorCode::ProtocolMismatch,
                    "probe reached the replacement endpoint",
                )),
                DEFAULT_MAX_FRAME_BYTES,
            )
            .unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let epoch = loop {
            if let Some(epoch) = events.take_reconnected_epoch() {
                break epoch;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "passive EOF watcher did not publish reconnect"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        responder.join().unwrap();
        assert_eq!(epoch, 1);
        assert_eq!(events.take_reconnected_epoch(), None);

        let cancelled = Arc::clone(&publisher.cancelled);
        drop(events);
        assert!(cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn agent_admission_decodes_only_fenced_terminal_and_opaque_continuation() {
        let workspace = WorkspaceId::new();
        let terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let continuation = AgentContinuationRef::new();
        let admission = decode_agent_admission(
            &json!({"terminal": terminal, "continuation": continuation}),
            "agent launch",
        )
        .unwrap();
        assert_eq!(admission.terminal, terminal);
        assert_eq!(admission.continuation, Some(continuation));
        assert_eq!(
            decode_agent_admission(&json!({"terminal": terminal}), "legacy launch")
                .unwrap()
                .continuation,
            None
        );
        assert_eq!(
            decode_agent_admission(&json!({}), "agent launch").unwrap_err(),
            "agent launch returned no terminal"
        );
        assert_eq!(
            decode_agent_admission(
                &json!({"terminal": "bad", "continuation": continuation}),
                "agent launch",
            )
            .unwrap_err(),
            "agent launch returned an invalid terminal"
        );
        assert_eq!(
            decode_agent_admission(
                &json!({"terminal": terminal, "continuation": "provider-native-id"}),
                "agent launch",
            )
            .unwrap_err(),
            "agent launch returned an invalid continuation"
        );
    }

    /// The pending pane's own operation is what reaches the daemon: the adapter
    /// mints no second identity for the same launch (#522).
    #[test]
    fn agent_launch_request_carries_the_callers_operation_unchanged() {
        let operation = OperationId::new();
        let intent = AgentLaunchIntent {
            workspace: WorkspaceId::new(),
            session: Some(usagi_core::domain::id::SessionId::new()),
            profile: None,
            model: None,
        };
        let DaemonRequest::Agent {
            operation_id,
            intent: sent,
        } = agent_launch_request(operation, intent.clone())
        else {
            panic!("a pane launch is an Agent request");
        };
        assert_eq!(operation_id, operation.to_string());
        assert_eq!(sent, intent);
    }

    fn launch_correlation_fixture() -> (OperationId, AgentLaunchIntent, TerminalRef, String, String)
    {
        let operation = OperationId::new();
        let workspace = WorkspaceId::new();
        let session = usagi_core::domain::id::SessionId::new();
        let intent = AgentLaunchIntent {
            workspace,
            session: Some(session),
            profile: None,
            model: None,
        };
        let terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: WorktreeId::new(),
        };
        let digest = usagi_core::infrastructure::ipc::agent_operation_digest(
            &usagi_core::infrastructure::ipc::agent_launch_semantic_key(&intent),
        );
        (operation, intent, terminal, operation.to_string(), digest)
    }

    /// #522: an admission and a durable final are correlated to the pending
    /// operation only when the reply states the same identity and the digest of
    /// the very intent that was requested.
    #[test]
    fn agent_launch_correlates_only_the_matching_admission_and_identity_bearing_final() {
        let (operation, intent, terminal, id, digest) = launch_correlation_fixture();

        let accepted = correlate_agent_launch(
            DaemonReply::Accepted {
                operation_id: id.clone(),
                revision: 1,
                body: json!({
                    "operation_id": id,
                    "semantic_digest": digest,
                    "terminal": terminal,
                    "continuation": null,
                    "resume_relation": null,
                    "completed": false,
                }),
            },
            operation,
            &intent,
        );
        assert_eq!(accepted.unwrap().terminal, terminal);

        // The direct final and the replay a reconnecting client reads are the same
        // body, so one expectation fixes both routes.
        let final_body = json!({
            "operation_id": id,
            "semantic_digest": digest,
            "terminal": terminal,
            "continuation": null,
            "resume_relation": null,
            "completed": true,
        });
        assert_eq!(
            correlate_agent_launch(DaemonReply::Ok(final_body.clone()), operation, &intent)
                .unwrap()
                .terminal,
            terminal
        );
        assert_eq!(
            correlate_agent_launch(DaemonReply::Ok(final_body), operation, &intent)
                .unwrap()
                .terminal,
            terminal,
            "a cached replay is verified exactly like the direct final"
        );
    }

    /// #522: every correlation failure keeps the pending pane unfinished with one
    /// safe message, so no foreign side effect is promoted into it.
    #[test]
    fn agent_launch_refuses_mismatched_identity_digest_target_and_non_final_replies() {
        let (operation, intent, terminal, id, digest) = launch_correlation_fixture();
        let other = OperationId::new().to_string();
        let foreign_terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: WorkspaceId::new(),
            session_id: intent.session,
            worktree_id: WorktreeId::new(),
        };
        let foreign_digest = usagi_core::infrastructure::ipc::agent_operation_digest(
            &usagi_core::infrastructure::ipc::agent_launch_semantic_key(&AgentLaunchIntent {
                workspace: intent.workspace,
                session: None,
                profile: None,
                model: None,
            }),
        );
        let relation = usagi_core::domain::agent::AgentResumeRelation {
            source: usagi_core::domain::id::AgentResumeSourceId::new(),
            replacement_runtime: usagi_core::domain::id::AgentRuntimeId::new(),
            replacement_terminal: terminal.clone(),
        };
        let refused = [
            // The envelope admitted another operation.
            DaemonReply::Accepted {
                operation_id: other.clone(),
                revision: 1,
                body: json!({"operation_id": id, "semantic_digest": digest, "terminal": terminal, "completed": false}),
            },
            // The admission body names another operation than its envelope.
            DaemonReply::Accepted {
                operation_id: id.clone(),
                revision: 1,
                body: json!({"operation_id": other, "semantic_digest": digest, "terminal": terminal, "completed": false}),
            },
            // An admission is not a final.
            DaemonReply::Accepted {
                operation_id: id.clone(),
                revision: 1,
                body: json!({"operation_id": id, "semantic_digest": digest, "terminal": terminal, "completed": true}),
            },
            // A final without any identity cannot be correlated at all.
            DaemonReply::Ok(
                json!({"semantic_digest": digest, "terminal": terminal, "completed": true}),
            ),
            // A final for another operation.
            DaemonReply::Ok(
                json!({"operation_id": other, "semantic_digest": digest, "terminal": terminal, "completed": true}),
            ),
            // The same operation, another intent.
            DaemonReply::Ok(
                json!({"operation_id": id, "semantic_digest": foreign_digest, "terminal": terminal, "completed": true}),
            ),
            // A legacy record replays without a digest.
            DaemonReply::Ok(json!({"operation_id": id, "terminal": terminal, "completed": true})),
            // A running operation offered as the final.
            DaemonReply::Ok(
                json!({"operation_id": id, "semantic_digest": digest, "terminal": terminal, "completed": false}),
            ),
            // A resume replacement is not this launch's answer.
            DaemonReply::Ok(
                json!({"operation_id": id, "semantic_digest": digest, "terminal": terminal, "resume_relation": relation, "completed": true}),
            ),
            // The terminal belongs to another scope than the request.
            DaemonReply::Ok(
                json!({"operation_id": id, "semantic_digest": digest, "terminal": foreign_terminal, "completed": true}),
            ),
        ];
        for reply in refused {
            assert_eq!(
                correlate_agent_launch(reply.clone(), operation, &intent),
                Err(AGENT_LAUNCH_UNCORRELATED.to_owned()),
                "{reply:?}"
            );
        }

        // A correlated answer still has to carry a decodable fenced terminal.
        assert_eq!(
            correlate_agent_launch(
                DaemonReply::Ok(
                    json!({"operation_id": id, "semantic_digest": digest, "completed": true}),
                ),
                operation,
                &intent,
            ),
            Err("agent launch returned no terminal".to_owned())
        );
    }

    /// #510: the exact-target resume answer carries the daemon's own lineage and
    /// source-to-replacement relation, and never infers either.
    #[test]
    fn exact_agent_resume_decodes_the_daemon_relation_or_leaves_it_absent() {
        use usagi_core::domain::agent::AgentResumeRelation;
        use usagi_core::domain::id::{AgentResumeSourceId, AgentRuntimeId};

        let workspace = WorkspaceId::new();
        let terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let continuation = AgentContinuationRef::new();
        let relation = AgentResumeRelation {
            source: AgentResumeSourceId::new(),
            replacement_runtime: AgentRuntimeId::new(),
            replacement_terminal: terminal.clone(),
        };

        let resume = decode_exact_agent_resume(&json!({
            "terminal": terminal,
            "continuation": continuation,
            "resume_relation": relation,
        }))
        .unwrap();
        assert_eq!(resume.terminal, terminal);
        assert_eq!(resume.continuation, Some(continuation));
        assert_eq!(resume.relation, Some(relation));

        // A body without a decodable relation or lineage yields none of either,
        // so the TUI refuses the replacement instead of assuming one.
        let bare = decode_exact_agent_resume(&json!({
            "terminal": terminal,
            "continuation": null,
            "resume_relation": "provider-native-id",
        }))
        .unwrap();
        assert_eq!(bare.continuation, None);
        assert_eq!(bare.relation, None);

        assert_eq!(
            decode_exact_agent_resume(&json!({})).unwrap_err(),
            "provider resume returned no terminal"
        );
        assert_eq!(
            decode_exact_agent_resume(&json!({"terminal": "bad"})).unwrap_err(),
            "provider resume returned an invalid terminal"
        );
    }

    #[test]
    fn lifecycle_snapshot_lists_failed_and_deleting_sessions_with_their_lifecycle_projection() {
        use usagi_core::domain::session_lifecycle::{Failure, FailureStage};
        let workspace = Workspace::new("work", "/tmp/work");
        let mut available =
            ManagedSession::new_creating("available".into(), OperationId::new(), Utc::now());
        available.lifecycle = SessionLifecycle::Available;
        let mut failed =
            ManagedSession::new_creating("failed".into(), OperationId::new(), Utc::now());
        failed.lifecycle = SessionLifecycle::Failed;
        failed.failure = Some(Failure {
            stage: FailureStage::Create,
            summary: "create failed".into(),
        });
        // An accepted removal whose daemon-owned teardown is still running.
        let mut deleting =
            ManagedSession::new_creating("deleting".into(), OperationId::new(), Utc::now());
        deleting.lifecycle = SessionLifecycle::Deleting;
        // A transient reservation is durable but not a sidebar row.
        let creating =
            ManagedSession::new_creating("creating".into(), OperationId::new(), Utc::now());
        let available_id = available.session_id;
        let failed_id = failed.session_id;
        let deleting_id = deleting.session_id;
        let snapshot = LifecycleSnapshot {
            workspace_id: WorkspaceId::new(),
            root_worktree_id: usagi_core::domain::id::WorktreeId::new(),
            revision: 1,
            sessions: vec![available, failed, deleting, creating],
            agent_resumes: std::collections::BTreeMap::new(),
            session_roles: std::collections::BTreeMap::new(),
            root_agent_phase: None,
        };

        // Available, Failed and Deleting are listed; the Creating row is not.
        assert_eq!(
            snapshot
                .listed_sessions()
                .map(|session| session.name.as_str())
                .collect::<Vec<_>>(),
            ["available", "failed", "deleting"]
        );
        // Every listed row is projected, so a Failed row's name is visible and a
        // removal in progress keeps its row until the teardown finishes.
        assert_eq!(
            snapshot
                .project(
                    &workspace,
                    &usagi_core::domain::workspace_state::WorkspaceState::default()
                )
                .iter()
                .map(|record| record.name.clone())
                .collect::<Vec<_>>(),
            ["available", "failed", "deleting"]
        );
        // The lifecycle projection carries each state and the Failed summary.
        let lifecycles = snapshot.session_lifecycles();
        assert_eq!(
            lifecycles.get(&available_id).unwrap().lifecycle,
            SessionLifecycle::Available
        );
        let failed_projection = lifecycles.get(&failed_id).unwrap();
        assert_eq!(failed_projection.lifecycle, SessionLifecycle::Failed);
        assert!(!failed_projection.capabilities().can_use);
        assert!(failed_projection.capabilities().can_remove);
        assert_eq!(
            failed_projection.failure_summary.as_deref(),
            Some("create failed")
        );
        assert_eq!(failed_projection.failure_stage, Some(FailureStage::Create));
        // A Deleting row is neither attachable nor removable again, so listing
        // it cannot produce a second teardown of the same session.
        let deleting_projection = lifecycles.get(&deleting_id).unwrap();
        assert_eq!(deleting_projection.lifecycle, SessionLifecycle::Deleting);
        assert!(!deleting_projection.capabilities().can_use);
        assert!(!deleting_projection.capabilities().can_remove);
        assert_eq!(deleting_projection.failure_summary, None);
    }

    #[test]
    fn tui_agent_resume_helpers_use_the_shared_exact_wire_contract() {
        let workspace = WorkspaceId::new();
        let operation = OperationId::new();
        let target = usagi_core::domain::agent::AgentResumeTarget {
            continuation: usagi_core::domain::id::AgentContinuationRef::new(),
            source: usagi_core::domain::id::AgentResumeSourceId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: usagi_core::domain::id::WorktreeId::new(),
            runtime_id: usagi_core::domain::id::AgentRuntimeId::new(),
            adapter_revision: 1,
        };
        assert_eq!(
            agent_inventory_request(workspace),
            usagi_core::infrastructure::ipc::DaemonRequest::AgentInventory {
                workspace,
                caller_context: None,
            }
        );
        assert_eq!(
            exact_agent_resume_request(operation, target.clone()),
            usagi_core::infrastructure::ipc::DaemonRequest::ResumeAgent {
                operation_id: operation.to_string(),
                target,
                caller_context: None,
            }
        );
    }

    #[test]
    fn lifecycle_parser_projection_and_safe_error_mapping_cover_every_branch() {
        use usagi_core::infrastructure::ipc::ClientError;
        use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};

        let safe = DaemonDecisionCommandPort::safe_error("decision failed");
        assert_eq!(safe.message.as_str(), "User decisions are unavailable.");
        assert_eq!(safe.error_id, "decision-daemon-error");
        assert_eq!(
            tui_error_entry("Agent launch response", "uncorrelated reply"),
            "tui failed: action=Agent launch response error=uncorrelated reply"
        );

        for value in [
            json!(null),
            json!({}),
            json!({"revision": 1}),
            json!({"revision": 1, "workspace_id": "bad"}),
            json!({"revision": 1, "workspace_id": WorkspaceId::new()}),
            json!({
                "revision": 1,
                "workspace_id": WorkspaceId::new(),
                "root_worktree_id": "bad"
            }),
            json!({
                "revision": 1,
                "workspace_id": WorkspaceId::new(),
                "root_worktree_id": usagi_core::domain::id::WorktreeId::new()
            }),
            json!({
                "revision": 1,
                "workspace_id": WorkspaceId::new(),
                "root_worktree_id": usagi_core::domain::id::WorktreeId::new(),
                "sessions": "bad"
            }),
        ] {
            assert!(lifecycle_snapshot(&value).is_err());
        }

        let mut managed =
            ManagedSession::new_creating("fresh".into(), OperationId::new(), Utc::now());
        managed.lifecycle = SessionLifecycle::Available;
        let workspace_id = WorkspaceId::new();
        let worktree_id = usagi_core::domain::id::WorktreeId::new();
        let parsed = lifecycle_snapshot(&json!({
            "revision": 7,
            "workspace_id": workspace_id,
            "root_worktree_id": worktree_id,
            "sessions": [managed]
        }))
        .unwrap();
        assert_eq!(parsed.revision, 7);

        let temporary = tempfile::tempdir().unwrap();
        let workspace = Workspace::new("repo", temporary.path());
        let result = session_snapshot_result("ok", &parsed, &workspace).unwrap();
        assert_eq!(result.message, "ok");
        assert_eq!(result.sessions.unwrap()[0].name, "fresh");
        assert_eq!(result.session_ids.unwrap().len(), 1);

        for (code, expected) in [
            (ErrorCode::ResyncRequired, TerminalError::ResyncRequired),
            (ErrorCode::StaleTarget, TerminalError::Stale),
            (ErrorCode::OwnershipUnknown, TerminalError::Orphaned),
            (
                ErrorCode::IdempotencyExpired,
                TerminalError::OrderingMismatch,
            ),
            (ErrorCode::SequenceGap, TerminalError::OrderingMismatch),
            (ErrorCode::Internal, TerminalError::Unavailable),
        ] {
            let error = ClientError::Protocol(ProtocolError::new(code, "safe"));
            assert_eq!(map_terminal_error(&error), expected);
            assert_eq!(daemon_error_reason(error), "safe");
        }
        assert_eq!(
            daemon_error_reason(ClientError::Unavailable("offline".into())),
            "offline"
        );
        assert_eq!(
            daemon_error_reason(ClientError::Lifecycle("restart".into())),
            "restart"
        );
        // Contention is a "someone else is connecting" notice, not an outage:
        // the surface says it is retrying rather than that the daemon is gone.
        assert_eq!(
            daemon_error_reason(ClientError::BootstrapContended),
            "another usagi process is establishing the daemon connection; retrying"
        );

        let file = temporary.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(matches!(
            probe_path(temporary.path()),
            usagi_core::usecase::workspace::WorkspaceProbe::Directory
        ));
        assert!(matches!(
            probe_path(&file),
            usagi_core::usecase::workspace::WorkspaceProbe::NonDirectory
        ));
        assert!(matches!(
            probe_path(&temporary.path().join("missing")),
            usagi_core::usecase::workspace::WorkspaceProbe::Missing
        ));
    }

    #[test]
    fn lifecycle_parser_rejects_duplicate_session_ids() {
        let mut first =
            ManagedSession::new_creating("first".into(), OperationId::new(), Utc::now());
        first.lifecycle = SessionLifecycle::Available;
        let mut duplicate = first.clone();
        duplicate.name = "duplicate-id".to_owned();
        assert!(
            lifecycle_snapshot(&json!({
                "revision": 1,
                "workspace_id": WorkspaceId::new(),
                "root_worktree_id": usagi_core::domain::id::WorktreeId::new(),
                "sessions": [first, duplicate]
            }))
            .is_err()
        );
    }

    #[test]
    fn lifecycle_snapshot_projects_safe_role_metadata_by_session_id() {
        let mut managed =
            ManagedSession::new_creating("fresh".into(), OperationId::new(), Utc::now());
        managed.lifecycle = SessionLifecycle::Available;
        managed.role_id = Some(usagi_core::domain::role::RoleId::new("coder").unwrap());
        let session_id = managed.session_id;
        let parent_session_id = SessionId::new();
        let mut managed_value = serde_json::to_value(managed).unwrap();
        let managed_object = managed_value.as_object_mut().unwrap();
        managed_object.insert("role_summary".to_owned(), json!("Writes code"));
        managed_object.insert("parent_session_id".to_owned(), json!(parent_session_id));
        managed_object.insert("agent_phase".to_owned(), json!("waiting"));
        managed_object.insert("agent_resumable".to_owned(), json!(false));
        managed_object.insert(
            "agent_resume_reason".to_owned(),
            json!("live_or_ownership_unknown"),
        );
        managed_object.insert("agent_status".to_owned(), json!("running"));
        let creator_continuation = AgentContinuationRef::new();
        let director_continuation = AgentContinuationRef::new();
        managed_object.insert(
            "director_continuation".to_owned(),
            json!(director_continuation),
        );
        managed_object.insert(
            "creator_continuation".to_owned(),
            json!(creator_continuation),
        );
        managed_object.insert("parent_session_name".to_owned(), json!("parent"));
        managed_object.insert("organization_depth".to_owned(), json!(2));
        managed_object.insert(
            "organization_path".to_owned(),
            json!(["Director", "parent", "fresh"]),
        );
        let parsed = lifecycle_snapshot(&json!({
            "revision": 1,
            "workspace_id": WorkspaceId::new(),
            "root_worktree_id": usagi_core::domain::id::WorktreeId::new(),
            "root_agent_phase": "waiting",
            "sessions": [managed_value]
        }))
        .unwrap();

        assert_eq!(
            parsed.root_agent_phase,
            Some(usagi_core::domain::session_lifecycle::AgentPhase::Waiting)
        );
        let role = &parsed.session_roles[&session_id];
        assert_eq!(role.role_id.as_ref().unwrap().as_str(), "coder");
        assert_eq!(role.role_summary.as_deref(), Some("Writes code"));
        assert_eq!(role.parent_session_id, Some(parent_session_id));
        assert_eq!(role.creator_continuation, Some(creator_continuation));
        assert_eq!(role.director_continuation, Some(director_continuation));
        assert_eq!(
            role.agent_status,
            Some(usagi_core::domain::agent::AgentStatus::Running)
        );
        assert_eq!(
            role.agent_phase,
            Some(usagi_core::domain::session_lifecycle::AgentPhase::Waiting)
        );
    }

    #[test]
    fn build_identity_errors_keep_the_old_daemon_in_the_tui_message() {
        use usagi_core::infrastructure::ipc::ClientError;

        let running = usagi_core::infrastructure::ipc::build_identity(
            "1",
            "a",
            "test",
            "debug",
            &"a".repeat(64),
        );
        let expected = usagi_core::infrastructure::ipc::build_identity(
            "1",
            "b",
            "test",
            "debug",
            &"b".repeat(64),
        );
        let trigger = usagi_core::infrastructure::ipc::build_rollover_trigger(
            &running, &expected, "local", false,
        )
        .unwrap();
        assert!(
            daemon_error_reason(ClientError::RolloverRequired(trigger))
                .contains("current daemon remains running")
        );
        assert_eq!(
            daemon_error_reason(ClientError::BuildIdentityUnavailable),
            "exact daemon build identity is unavailable; the current daemon remains running"
        );
    }

    #[test]
    fn session_display_rename_preserves_checkout_identity_and_rejects_stale_targets() {
        use super::{WorkspaceStateStore, rename_session_display_name};
        use usagi_core::domain::session_lifecycle::SessionLifecycle;
        let temporary = tempfile::tempdir().unwrap();
        let workspace = Workspace::new("repo", temporary.path());
        let mut managed =
            ManagedSession::new_creating("canonical".into(), OperationId::new(), Utc::now());
        managed.lifecycle = SessionLifecycle::Available;
        let id = managed.session_id;
        let mut snapshot = LifecycleSnapshot {
            workspace_id: WorkspaceId::new(),
            root_worktree_id: usagi_core::domain::id::WorktreeId::new(),
            revision: 2,
            sessions: vec![managed],
            agent_resumes: BTreeMap::new(),
            session_roles: BTreeMap::new(),
            root_agent_phase: Some(usagi_core::domain::session_lifecycle::AgentPhase::Running),
        };
        rename_session_display_name(&workspace, &snapshot, id, "New name").unwrap();
        let refreshed = session_snapshot_result("ok", &snapshot, &workspace).unwrap();
        assert_eq!(
            refreshed.root_agent_phase,
            Some(usagi_core::domain::session_lifecycle::AgentPhase::Running)
        );
        let records = refreshed.sessions.unwrap();
        assert_eq!(refreshed.session_ids.unwrap(), vec![id]);
        assert_eq!(records[0].name, "canonical");
        assert_eq!(records[0].display_label(), "New name");
        assert_eq!(
            records[0].root,
            temporary.path().join(".usagi/sessions/canonical")
        );
        let store = WorkspaceStateStore::new(temporary.path());
        let saved = store.load().unwrap().unwrap();
        assert!(
            rename_session_display_name(&workspace, &snapshot, SessionId::new(), "wrong").is_err()
        );
        assert!(rename_session_display_name(&workspace, &snapshot, id, "").is_err());
        snapshot.sessions[0].lifecycle = SessionLifecycle::Deleting;
        assert!(rename_session_display_name(&workspace, &snapshot, id, "wrong").is_err());
        assert_eq!(store.load().unwrap().unwrap(), saved);
        snapshot.sessions[0].session_id = SessionId::new();
        snapshot.sessions[0].lifecycle = SessionLifecycle::Available;
        assert_eq!(
            snapshot.project(&workspace, &saved)[0].display_label(),
            "canonical"
        );
    }

    #[test]
    fn daemon_restart_projection_retains_legacy_ui_metadata() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = usagi_core::domain::workspace::Workspace::new("repo", temporary.path());
        let mut available =
            ManagedSession::new_creating("legacy".into(), OperationId::new(), Utc::now());
        available.lifecycle = SessionLifecycle::Available;
        let snapshot = LifecycleSnapshot {
            workspace_id: WorkspaceId::new(),
            root_worktree_id: usagi_core::domain::id::WorktreeId::new(),
            revision: 2,
            sessions: vec![available],
            agent_resumes: std::collections::BTreeMap::new(),
            session_roles: std::collections::BTreeMap::new(),
            root_agent_phase: None,
        };
        let legacy = SessionRecord {
            name: "legacy".into(),
            display_name: Some("Keep me".into()),
            origin: SessionOrigin::Mcp,
            started_from: Some("parent".into()),
            root: temporary.path().join("stale-root"),
            created_at: Utc::now(),
            last_active: Some(Utc::now()),
            notes: Scratchpad {
                note: Some("do not drop".into()),
                ..Default::default()
            },
            prs: Vec::new(),
        };

        let projected = snapshot.project(
            &workspace,
            &usagi_core::domain::workspace_state::WorkspaceState {
                sessions: vec![legacy],
                ..Default::default()
            },
        );
        assert_eq!(projected[0].display_name.as_deref(), Some("Keep me"));
        assert_eq!(projected[0].origin, SessionOrigin::Mcp);
        assert_eq!(projected[0].notes.note.as_deref(), Some("do not drop"));
        assert_eq!(
            projected[0].root,
            temporary.path().join(".usagi/sessions/legacy")
        );
    }

    #[test]
    fn ctrl_a_and_ctrl_e_map_to_semantic_line_edge_keys() {
        // Ctrl-A → LineStart (emacs line-start in a text field; `+ new session`
        // in navigation, resolved downstream). Both the modified `a` and the raw
        // U+0001 decoding reach the same key.
        let ctrl_a = live_key(KeyCode::Char('a'), control());
        assert_eq!(passthrough_key(&ctrl_a, Vec::new()), Key::LineStart);
        let raw_soh = live_key(KeyCode::Char('\u{1}'), Modifiers::default());
        assert_eq!(passthrough_key(&raw_soh, Vec::new()), Key::LineStart);

        // Ctrl-E → LineEnd, from both the modified `e` and raw U+0005.
        let ctrl_e = live_key(KeyCode::Char('e'), control());
        assert_eq!(passthrough_key(&ctrl_e, Vec::new()), Key::LineEnd);
        let raw_enq = live_key(KeyCode::Char('\u{5}'), Modifiers::default());
        assert_eq!(passthrough_key(&raw_enq, Vec::new()), Key::LineEnd);
    }

    #[test]
    fn plain_home_end_and_delete_reach_the_input_as_caret_keys() {
        for (code, expected) in [
            (KeyCode::Up, Key::Up),
            (KeyCode::Down, Key::Down),
            (KeyCode::PageUp, Key::PageUp),
            (KeyCode::PageDown, Key::PageDown),
            (KeyCode::Left, Key::Left),
            (KeyCode::Right, Key::Right),
            (KeyCode::Home, Key::Home),
            (KeyCode::End, Key::End),
            (KeyCode::Delete, Key::Delete),
            (KeyCode::Tab, Key::Tab),
            (KeyCode::Backspace, Key::Backspace),
            (KeyCode::Escape, Key::Escape),
            (KeyCode::Unknown, Key::Other),
        ] {
            assert_eq!(
                passthrough_key(&live_key(code, Modifiers::default()), Vec::new()),
                expected
            );
        }
        assert_eq!(
            passthrough_key(
                &LiveInput::Pointer(usagi_tui::usecase::terminal_input::PointerEvent {
                    kind: usagi_tui::usecase::terminal_input::PointerKind::Up,
                    column: 0,
                    row: 0,
                }),
                Vec::new(),
            ),
            Key::Other
        );
    }

    #[test]
    fn shift_motion_extends_a_selection_without_being_swallowed_as_a_chord() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(
            passthrough_key(&live_key(KeyCode::Left, shift), b"\x1b[1;2D".to_vec()),
            Key::SelectLeft
        );
        assert_eq!(
            passthrough_key(&live_key(KeyCode::Right, shift), b"\x1b[1;2C".to_vec()),
            Key::SelectRight
        );
        assert_eq!(
            passthrough_key(&live_key(KeyCode::Home, shift), b"\x1b[1;2H".to_vec()),
            Key::SelectHome
        );
        assert_eq!(
            passthrough_key(&live_key(KeyCode::End, shift), b"\x1b[1;2F".to_vec()),
            Key::SelectEnd
        );
    }

    #[test]
    fn shifted_x_is_inert_and_ctrl_x_removes_or_purges_the_selected_session() {
        use crossterm::event::{
            KeyCode as CrosstermKeyCode, KeyEvent as CrosstermKeyEvent, KeyModifiers,
        };

        let input = LiveInput::Key(crate::tui_input::adapt_key(CrosstermKeyEvent::new(
            CrosstermKeyCode::Char('x'),
            KeyModifiers::SHIFT,
        )));
        let key = classify_terminal_input(
            &mut usagi_tui::usecase::terminal_input::LiveInputClassifier::default(),
            Duration::ZERO,
            &input,
        )
        .expect("Shift+x is a management key");
        assert_eq!(key, Key::Char('X'));

        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let event = usagi_tui::presentation::app_event_from_key(key)
            .expect("the shifted key reaches the Home reducer");
        assert_eq!(
            update(&mut state, event),
            [] as [usagi_tui::usecase::application::controller::Effect; 0]
        );

        let ctrl_x = classify_terminal_input(
            &mut usagi_tui::usecase::terminal_input::LiveInputClassifier::default(),
            Duration::ZERO,
            &live_key(KeyCode::Char('x'), control()),
        )
        .expect("Ctrl-X is a management key");
        assert_eq!(ctrl_x, Key::CtrlX);
        let event = usagi_tui::presentation::app_event_from_key(ctrl_x)
            .expect("Ctrl-X reaches the Home reducer");
        assert_eq!(update(&mut state, event), [] as [Effect; 0]);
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

        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionLifecycles(BTreeMap::from([(
                session,
                usagi_core::domain::session_lifecycle::SessionLifecycleProjection {
                    lifecycle: SessionLifecycle::Failed,
                    failure_stage: Some(
                        usagi_core::domain::session_lifecycle::FailureStage::Integrity,
                    ),
                    failure_summary: Some("orphan session".to_owned()),
                },
            )]))),
        );
        let ctrl_x = classify_terminal_input(
            &mut usagi_tui::usecase::terminal_input::LiveInputClassifier::default(),
            Duration::ZERO,
            &live_key(KeyCode::Char('x'), control()),
        )
        .expect("Ctrl-X is a management key");
        assert_eq!(ctrl_x, Key::CtrlX);
        let event = usagi_tui::presentation::app_event_from_key(ctrl_x)
            .expect("Ctrl-X reaches the Home reducer");
        assert_eq!(update(&mut state, event), [] as [Effect; 0]);
        assert_eq!(state.overlay(), Some(Overlay::ForceRemoveConfirmation));
        assert_eq!(state.force_remove_confirmation(), Some((session, false)));
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::Char('y'))),
            vec![Effect::RemoveSession {
                workspace,
                session,
                force: true,
                force_delete_branch: true,
                purge_orphan: true,
            }]
        );
    }

    #[test]
    fn terminal_adapter_maps_global_chords_after_classifier_resolution() {
        let cases = [
            (live_key(KeyCode::Char('c'), control()), Key::Quit),
            (LiveInput::Raw(vec![3]), Key::Quit),
            (live_key(KeyCode::Char('q'), control()), Key::CtrlQ),
            (LiveInput::Raw(vec![17]), Key::CtrlQ),
            (live_key(KeyCode::Char('d'), control()), Key::CtrlD),
            (LiveInput::Raw(vec![4]), Key::CtrlD),
            (live_key(KeyCode::Char('x'), control()), Key::CtrlX),
            (LiveInput::Raw(vec![24]), Key::CtrlX),
            (live_key(KeyCode::Char('X'), control_shift()), Key::CtrlX),
            (live_key(KeyCode::Char('/'), control()), Key::Help),
            (LiveInput::Raw(vec![31]), Key::Help),
        ];
        for (input, expected) in cases {
            assert_eq!(
                classify_terminal_input(
                    &mut usagi_tui::usecase::terminal_input::LiveInputClassifier::default(),
                    Duration::ZERO,
                    &input,
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn terminal_adapter_routes_assigned_control_follow_ups_and_resets_the_leader() {
        for follow_up in [
            live_key(KeyCode::Char('c'), control()),
            LiveInput::Raw(vec![3]),
            live_key(KeyCode::Char('q'), control()),
            LiveInput::Raw(vec![17]),
        ] {
            let mut classifier = usagi_tui::usecase::terminal_input::LiveInputClassifier::default();
            assert_eq!(
                classify_terminal_input(
                    &mut classifier,
                    Duration::ZERO,
                    &live_key(KeyCode::Char('o'), control()),
                ),
                None
            );
            assert_eq!(
                classify_terminal_input(&mut classifier, Duration::from_millis(1), &follow_up,),
                None
            );
            assert_eq!(
                classify_terminal_input(
                    &mut classifier,
                    Duration::from_millis(2),
                    &live_key(KeyCode::Char('z'), Modifiers::default()),
                ),
                Some(Key::Char('z'))
            );
        }

        for follow_up in [
            live_key(KeyCode::Char('d'), control()),
            LiveInput::Raw(vec![4]),
        ] {
            let mut classifier = usagi_tui::usecase::terminal_input::LiveInputClassifier::default();
            assert_eq!(
                classify_terminal_input(
                    &mut classifier,
                    Duration::ZERO,
                    &live_key(KeyCode::Char('o'), control()),
                ),
                None
            );
            assert_eq!(
                classify_terminal_input(&mut classifier, Duration::from_millis(1), &follow_up),
                Some(Key::Live(
                    usagi_tui::usecase::terminal_input::LiveTerminalAction::OpenDecisions
                ))
            );
        }
    }

    #[test]
    fn terminal_adapter_projects_resolved_live_and_pointer_inputs() {
        let cases = [
            (
                LiveInput::WheelUp {
                    column: 0,
                    row: 0,
                    notches: 1,
                },
                Key::Live(
                    usagi_tui::usecase::terminal_input::LiveTerminalAction::Wheel {
                        up: true,
                        column: 0,
                        row: 0,
                        notches: 1,
                    },
                ),
            ),
            (
                LiveInput::Pointer(PointerEvent {
                    kind: PointerKind::Drag,
                    column: 7,
                    row: 11,
                }),
                Key::Pointer(PointerEvent {
                    kind: PointerKind::Drag,
                    column: 7,
                    row: 11,
                }),
            ),
            (
                LiveInput::Mouse { column: 5, row: 9 },
                Key::Click { column: 5, row: 9 },
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                classify_terminal_input(
                    &mut usagi_tui::usecase::terminal_input::LiveInputClassifier::default(),
                    Duration::ZERO,
                    &input,
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn terminal_adapter_normalizes_optional_control_on_letter_follow_ups() {
        let classify_follow_up = |follow_up| {
            let mut classifier = usagi_tui::usecase::terminal_input::LiveInputClassifier::default();
            assert_eq!(
                classify_terminal_input(
                    &mut classifier,
                    Duration::ZERO,
                    &live_key(KeyCode::Char('o'), control()),
                ),
                None
            );
            classify_terminal_input(&mut classifier, Duration::from_millis(1), &follow_up)
        };
        assert_eq!(
            classify_follow_up(live_key(KeyCode::Char('n'), Modifiers::default())),
            Some(Key::Live(
                usagi_tui::usecase::terminal_input::LiveTerminalAction::DirectorNew
            ))
        );
        assert_eq!(
            classify_follow_up(live_key(KeyCode::Char('n'), control())),
            Some(Key::Live(
                usagi_tui::usecase::terminal_input::LiveTerminalAction::DirectorNew
            ))
        );
        assert_eq!(
            classify_follow_up(live_key(KeyCode::Char('p'), Modifiers::default())),
            Some(Key::Live(
                usagi_tui::usecase::terminal_input::LiveTerminalAction::OpenPullRequests
            ))
        );
        assert_eq!(
            classify_follow_up(live_key(KeyCode::Char('p'), control())),
            Some(Key::Live(
                usagi_tui::usecase::terminal_input::LiveTerminalAction::OpenPullRequests
            ))
        );
        assert_eq!(
            classify_terminal_input(
                &mut usagi_tui::usecase::terminal_input::LiveInputClassifier::default(),
                Duration::ZERO,
                &live_key(KeyCode::Char('n'), Modifiers::default()),
            ),
            Some(Key::Char('n'))
        );
    }

    #[test]
    fn process_wide_control_brackets_reach_closeup_tab_selection() {
        use usagi_tui::usecase::application::controller::TabDirection;
        use usagi_tui::usecase::terminal_input::LiveTerminalAction;

        for (follow_up, action, direction) in [
            (
                live_key(KeyCode::Char('['), Modifiers::default()),
                LiveTerminalAction::PreviousTab,
                TabDirection::Previous,
            ),
            (
                live_key(KeyCode::Char('['), control()),
                LiveTerminalAction::PreviousTab,
                TabDirection::Previous,
            ),
            (
                LiveInput::Raw(vec![27]),
                LiveTerminalAction::PreviousTab,
                TabDirection::Previous,
            ),
            (
                live_key(KeyCode::Char(']'), Modifiers::default()),
                LiveTerminalAction::NextTab,
                TabDirection::Next,
            ),
            (
                live_key(KeyCode::Char(']'), control()),
                LiveTerminalAction::NextTab,
                TabDirection::Next,
            ),
            (
                LiveInput::Raw(vec![29]),
                LiveTerminalAction::NextTab,
                TabDirection::Next,
            ),
        ] {
            let mut classifier = usagi_tui::usecase::terminal_input::LiveInputClassifier::default();
            assert_eq!(
                classify_terminal_input(
                    &mut classifier,
                    Duration::ZERO,
                    &live_key(KeyCode::Char('o'), control()),
                ),
                None,
            );
            let key =
                classify_terminal_input(&mut classifier, Duration::from_millis(1), &follow_up)
                    .expect("the process-wide leader resolves the follow-up");
            assert_eq!(key, Key::Live(action));

            let workspace = WorkspaceId::new();
            let session = SessionId::new();
            let mut state = AppState::home(workspace, vec![session]);
            assert_eq!(
                update(
                    &mut state,
                    AppEvent::PaneTabAvailability {
                        available: true,
                        error: None,
                    },
                ),
                [] as [usagi_tui::usecase::application::controller::Effect; 0]
            );
            assert_eq!(
                update(&mut state, AppEvent::Key(AppKey::Enter)),
                [] as [usagi_tui::usecase::application::controller::Effect; 0]
            );
            let event = usagi_tui::presentation::app_event_from_key(key)
                .expect("the resolved tab action reaches the Home reducer");
            assert_eq!(
                update(&mut state, event),
                vec![Effect::SelectTab { direction }]
            );
        }
    }

    #[test]
    fn native_terminal_copy_shortcut_is_selection_aware() {
        let modifiers = {
            #[cfg(target_os = "macos")]
            {
                Modifiers {
                    super_: true,
                    ..Modifiers::default()
                }
            }
            #[cfg(target_os = "windows")]
            {
                control()
            }
            #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
            {
                Modifiers {
                    control: true,
                    shift: true,
                    ..Modifiers::default()
                }
            }
        };
        let fallback = {
            #[cfg(target_os = "windows")]
            {
                vec![3]
            }
            #[cfg(not(target_os = "windows"))]
            {
                Vec::new()
            }
        };

        for character in ['c', 'C'] {
            assert_eq!(
                terminal_copy_key(&live_key(KeyCode::Char(character), modifiers)),
                Some(Key::TerminalCopy {
                    fallback: fallback.clone(),
                })
            );
        }
        assert_eq!(terminal_copy_key(&LiveInput::Text("c".into())), None);
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    #[test]
    fn linux_terminal_copy_survives_crossterm_shifted_character_normalization() {
        use crossterm::event::{
            KeyCode as CrosstermKeyCode, KeyEvent as CrosstermKeyEvent, KeyModifiers,
        };

        let input = LiveInput::Key(crate::tui_input::adapt_key(CrosstermKeyEvent::new(
            CrosstermKeyCode::Char('c'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )));

        assert_eq!(
            terminal_copy_key(&input),
            Some(Key::TerminalCopy { fallback: vec![] })
        );
    }

    #[test]
    fn modified_non_leader_keys_keep_their_terminal_bytes() {
        let ctrl_s = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('s'),
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            passthrough_key(&ctrl_s, vec![0x13]),
            Key::Management {
                action: AppKey::SaveRoles,
                passthrough: vec![0x13],
            }
        );

        let ctrl_r = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('r'),
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            passthrough_key(&ctrl_r, vec![0x12]),
            Key::Passthrough(vec![0x12])
        );

        let alt_f = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('f'),
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            passthrough_key(&alt_f, b"\x1bf".to_vec()),
            Key::Passthrough(b"\x1bf".to_vec())
        );
    }

    #[test]
    fn shifted_characters_reach_management_text_inputs() {
        let shifted_uppercase = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('A'),
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            passthrough_key(&shifted_uppercase, b"A".to_vec()),
            Key::Char('A')
        );

        let shifted_enter = LiveInput::Key(KeyEvent::new(
            KeyCode::Enter,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            passthrough_key(&shifted_enter, b"\r".to_vec()),
            Key::Passthrough(b"\r".to_vec())
        );
    }

    #[test]
    fn repeat_enter_reaches_the_closeup_action_handler() {
        let key = LiveInput::Key(KeyEvent::new(
            KeyCode::Enter,
            Modifiers::default(),
            KeyEventKind::Repeat,
        ));

        assert_eq!(passthrough_key(&key, Vec::new()), Key::Enter);
    }

    #[test]
    fn released_enter_does_not_repeat_the_closeup_action() {
        let key = LiveInput::Key(KeyEvent::new(
            KeyCode::Enter,
            Modifiers::default(),
            KeyEventKind::Release,
        ));

        assert_eq!(passthrough_key(&key, Vec::new()), Key::Other);
    }

    #[test]
    fn raw_return_reaches_the_closeup_action_handler() {
        for input in [
            LiveInput::Raw(b"\r".to_vec()),
            LiveInput::Raw(b"\n".to_vec()),
            LiveInput::Text("\n".to_owned()),
        ] {
            assert_eq!(passthrough_key(&input, Vec::new()), Key::Enter);
        }
    }

    #[test]
    fn a_paste_becomes_a_paste_key_while_raw_and_text_stay_passthrough() {
        // A bracketed paste carries its decoded text so the focused pane can wrap
        // it in bracketed-paste markers before forwarding it to the PTY.
        let pasted = "line1\nline2".as_bytes().to_vec();
        assert_eq!(
            passthrough_key(&LiveInput::Paste(pasted.clone()), pasted),
            Key::Paste("line1\nline2".to_owned())
        );
        // Raw and text payloads keep their exact bytes as opaque passthrough.
        let raw = b"\x1b[99~".to_vec();
        assert_eq!(
            passthrough_key(&LiveInput::Raw(raw.clone()), raw.clone()),
            Key::Passthrough(raw)
        );
        let text = "xy".as_bytes().to_vec();
        assert_eq!(
            passthrough_key(&LiveInput::Text("xy".to_owned()), text.clone()),
            Key::Passthrough(text)
        );
    }

    #[test]
    fn create_loading_ends_only_on_the_matching_daemon_hook() {
        let hook = serde_json::json!({
            "hook": {
                "kind": "session.created",
                "operation_id": "op-1",
                "revision": 7,
            },
        });
        assert!(created_session_hook(&hook, "op-1", 7).is_ok());
        assert!(created_session_hook(&hook, "op-2", 7).is_err());
        assert!(created_session_hook(&hook, "op-1", 8).is_err());
        assert!(created_session_hook(&serde_json::json!({}), "op-1", 7).is_err());
    }

    #[test]
    fn welcome_start_loads_or_projects_storage_errors() {
        let healthy = tempfile::tempdir().unwrap();
        let projects =
            load_screen_graph_data(&Storage::new(healthy.path()), Start::Welcome).unwrap();
        assert_eq!(
            projects.available,
            [] as [usagi_core::domain::workspace::Workspace; 0]
        );
        assert_eq!(
            projects.recent,
            [] as [usagi_core::domain::recent::Recent; 0]
        );

        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("workspaces.json"), "{ broken").unwrap();
        let storage = Storage::new(home.path());
        let projects = load_screen_graph_data(&storage, Start::Config).unwrap();
        assert_eq!(
            projects.available,
            [] as [usagi_core::domain::workspace::Workspace; 0]
        );
        assert_eq!(
            projects.recent,
            [] as [usagi_core::domain::recent::Recent; 0]
        );
        assert!(load_screen_graph_data(&storage, Start::Welcome).is_err());
    }

    #[test]
    fn replaced_workspace_is_rejected_before_daemon_startup_with_recovery_advice() {
        use usagi_core::infrastructure::workspace_state;
        let temporary = tempfile::tempdir().unwrap();
        let parent = temporary.path().canonicalize().unwrap();
        let mut loader = FsWorkspaceLoader::new(Storage::new(parent.join("data")));
        let path = parent.join("push");
        std::fs::create_dir(&path).unwrap();
        let original = Workspace::new("push", path.clone());
        loader
            .storage
            .save_workspaces(std::slice::from_ref(&original))
            .unwrap();
        loader.verify_workspace(&path).unwrap();
        workspace_state::resolve(&loader.storage.dir().join("daemon"), &path).unwrap();
        loader.verify_workspace(&path).unwrap();

        std::fs::rename(&path, parent.join("previous")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let error = loader.open(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("Ctrl-X"));
        assert!(loader.refresh(&path).is_err());
        assert!(loader.activate_prepared(&path).is_err());
        assert_eq!(loader.storage.load_workspaces().unwrap(), [original]);
    }

    #[test]
    fn registration_change_invalidates_old_confirmations_refreshes_and_deck_writes() {
        use usagi_core::domain::recent::LastProjectSet;
        let temporary = tempfile::tempdir().unwrap();
        let parent = temporary.path().canonicalize().unwrap();
        let mut loader = FsWorkspaceLoader::new(Storage::new(parent.join("data")));
        let alpha = Workspace::new("alpha", parent.join("alpha"));
        let beta = Workspace::new("beta", parent.join("beta"));
        let deck = LastProjectSet {
            paths: vec![alpha.path.clone(), beta.path.clone()],
            active: alpha.path.clone(),
        };
        for workspace in [&alpha, &beta] {
            std::fs::create_dir(&workspace.path).unwrap();
            loader.remember_open(workspace);
        }
        loader
            .storage
            .save_workspaces(&[alpha.clone(), beta.clone()])
            .unwrap();
        loader.verify_workspace(&alpha.path).unwrap();
        loader.record_last_projects(&deck).unwrap();
        loader.record_unite(&deck.paths).unwrap();
        let mut replacement = alpha.clone();
        replacement.created_at += chrono::Duration::seconds(1);
        loader
            .storage
            .save_workspaces(&[replacement.clone(), beta.clone()])
            .unwrap();
        assert!(loader.verify_workspace(&alpha.path).is_err());
        assert!(loader.record_last_projects(&deck).is_err());
        assert!(loader.record_unite(&deck.paths).is_err());
        assert!(loader.unregister(std::slice::from_ref(&alpha)).is_err());
        std::fs::remove_dir(&alpha.path).unwrap();
        assert!(
            loader
                .cleanup_missing(std::slice::from_ref(&alpha))
                .is_err()
        );
        std::fs::create_dir(&alpha.path).unwrap();
        assert_eq!(
            loader.storage.load_last_projects().unwrap(),
            Some(deck.clone())
        );
        assert_eq!(
            loader.storage.load_workspaces().unwrap(),
            [replacement.clone(), beta.clone()]
        );
        let (sender, receiver) = mpsc::channel();
        sender.send(Ok(vec![replacement.clone()])).unwrap();
        loader.registry_refresh_completion = Some(receiver);
        assert_eq!(
            loader
                .unregister(std::slice::from_ref(&replacement))
                .unwrap(),
            std::slice::from_ref(&replacement.path)
        );
        assert!(loader.take_registry_refresh().is_none());
        assert!(!loader.registration_times.contains_key(&replacement.path));
        assert!(loader.is_current_registration(&beta));
        assert!(loader.record_last_projects(&deck).is_err());
        assert_eq!(
            loader.storage.load_last_projects().unwrap().unwrap().paths,
            [beta.path]
        );
        assert!(replacement.path.is_dir());
    }

    #[test]
    fn missing_projects_stay_hidden_until_restored_or_explicitly_cleaned() {
        use usagi_core::domain::recent::{Recent, Unite};
        let temporary = tempfile::tempdir().unwrap();
        let mut loader = FsWorkspaceLoader::new(Storage::new(temporary.path()));
        let keep = Workspace::new("keep", temporary.path().join("keep"));
        let gone = Workspace::new("gone", temporary.path().join("gone"));
        std::fs::create_dir(&keep.path).unwrap();
        let registered = vec![keep.clone(), gone.clone()];
        loader.storage.save_workspaces(&registered).unwrap();
        let group = Unite::new(
            vec![gone.path.clone(), keep.path.clone()],
            chrono::Utc::now(),
        );
        loader.storage.save_unites(&[group]).unwrap();

        let projects = loader.entry_projects().unwrap();
        assert_eq!(projects.missing, vec![gone.clone()]);
        assert_eq!(projects.available, vec![keep.clone()]);
        assert_eq!(projects.recent.len(), 2);
        for item in projects.recent {
            match item {
                Recent::Workspace(single) => assert_eq!(single.workspace, keep),
                Recent::Unite(group) => {
                    assert_eq!(group.members().len(), 1);
                    assert_eq!(group.members()[0].workspace, keep);
                }
            }
        }
        assert_eq!(loader.storage.load_workspaces().unwrap(), registered);
        std::fs::create_dir(&gone.path).unwrap();
        assert_eq!(loader.entry_projects().unwrap().available, registered);
        assert_eq!(
            loader.cleanup_missing(std::slice::from_ref(&gone)).unwrap(),
            Vec::<std::path::PathBuf>::new()
        );
        std::fs::remove_dir(&gone.path).unwrap();
        assert_eq!(
            loader.cleanup_missing(&registered).unwrap(),
            vec![gone.path]
        );
        // A later cleanup may have no matching group at all.
        let outside = Workspace::new("outside", temporary.path().join("outside"));
        loader
            .storage
            .save_workspaces(&[keep.clone(), outside.clone()])
            .unwrap();
        assert_eq!(
            loader
                .cleanup_missing(std::slice::from_ref(&outside))
                .unwrap(),
            vec![outside.path]
        );
        assert_eq!(
            loader.storage.load_unites().unwrap()[0].paths,
            vec![keep.path.clone()]
        );
        assert_eq!(loader.storage.load_workspaces().unwrap(), vec![keep]);
    }

    #[test]
    fn workspace_directory_validation_projects_metadata_errors() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("workspace");
        std::fs::create_dir(&directory).unwrap();
        assert_eq!(
            resolve_workspace_path(&directory).unwrap(),
            std::fs::canonicalize(&directory).unwrap()
        );
        let missing = temporary.path().join("missing");
        assert_eq!(
            validate_workspace_directory(&missing).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(workspace_directory_missing(&missing).unwrap());
        assert!(!workspace_directory_missing(temporary.path()).unwrap());

        let replacement_file = temporary.path().join("replacement");
        std::fs::write(&replacement_file, "not a directory").unwrap();
        assert!(workspace_directory_missing(&replacement_file).unwrap());
        assert!(workspace_directory_missing(&replacement_file.join("child")).unwrap());
        assert_eq!(
            classify_workspace_directory(Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            )))
            .unwrap_err()
            .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn workspace_registry_refresh_observes_an_external_store_update() {
        let temporary = tempfile::tempdir().unwrap();
        let storage = Storage::new(temporary.path());
        let alpha = Workspace::new("alpha", temporary.path().join("alpha"));
        std::fs::create_dir(&alpha.path).unwrap();
        storage
            .save_workspaces(std::slice::from_ref(&alpha))
            .unwrap();
        let mut loader = FsWorkspaceLoader::new(Storage::new(temporary.path()));

        assert!(loader.dispatch_registry_refresh().unwrap());
        assert!(!loader.dispatch_registry_refresh().unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        let first = loop {
            if let Some(result) = loader.take_registry_refresh() {
                break result.unwrap();
            }
            assert!(Instant::now() < deadline, "registry refresh did not finish");
            std::thread::yield_now();
        };
        assert_eq!(first, vec![alpha.clone()]);

        let beta = Workspace::new("beta", temporary.path().join("beta"));
        std::fs::create_dir(&beta.path).unwrap();
        std::fs::remove_dir(&alpha.path).unwrap();
        storage
            .save_workspaces(&[alpha.clone(), beta.clone()])
            .unwrap();
        assert!(loader.dispatch_registry_refresh().unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        let second = loop {
            if let Some(result) = loader.take_registry_refresh() {
                break result.unwrap();
            }
            assert!(Instant::now() < deadline, "registry refresh did not finish");
            std::thread::yield_now();
        };
        assert_eq!(second, vec![beta]);
    }

    #[test]
    fn saved_project_loader_prunes_unregistered_members_without_rewriting_the_deck() {
        use usagi_core::domain::recent::LastProjectSet;
        use usagi_core::usecase::ports::WorkspaceRepository;

        let temporary = tempfile::tempdir().unwrap();
        let mut loader = FsWorkspaceLoader::new(Storage::new(temporary.path()));
        assert!(loader.last_projects().unwrap().is_none());
        let alpha = Workspace::new("alpha", temporary.path().join("alpha"));
        let deleted = Workspace::new("deleted", temporary.path().join("deleted"));
        std::fs::create_dir(&alpha.path).unwrap();
        let saved = LastProjectSet {
            paths: vec![
                deleted.path.clone(),
                alpha.path.clone(),
                temporary.path().join("unregistered"),
            ],
            active: deleted.path.clone(),
        };
        loader
            .storage
            .transact(|tx| tx.replace_last_projects(Some(&saved)))
            .unwrap();
        loader
            .storage
            .save_workspaces(&[alpha.clone(), deleted])
            .unwrap();
        let retained = loader.last_projects().unwrap().unwrap();
        assert_eq!(retained.paths, vec![alpha.path.clone()]);
        assert_eq!(retained.active, alpha.path);
        assert_eq!(loader.storage.load_last_projects().unwrap(), Some(saved));
        loader.storage.save_workspaces(&[]).unwrap();
        assert_eq!(
            loader.last_projects().unwrap().unwrap().paths,
            [] as [std::path::PathBuf; 0]
        );
        std::fs::write(temporary.path().join("last-projects.json"), "broken").unwrap();
        assert!(loader.last_projects().is_err());
    }

    #[test]
    fn directory_adapters_list_only_sorted_child_directories() {
        let temporary = tempfile::tempdir().unwrap();
        std::fs::create_dir(temporary.path().join("zeta")).unwrap();
        std::fs::create_dir(temporary.path().join("alpha")).unwrap();
        std::fs::write(temporary.path().join("plain-file"), "not a directory").unwrap();

        assert_eq!(
            child_directory_names(temporary.path()).unwrap(),
            vec!["alpha".to_owned(), "zeta".to_owned()]
        );

        let sessions = temporary.path().join(".usagi").join("sessions");
        std::fs::create_dir_all(sessions.join("session-b")).unwrap();
        std::fs::create_dir_all(sessions.join("session-a")).unwrap();
        let mut scan = FsSessionWorktreeScanPort;
        assert_eq!(
            SessionWorktreeScanPort::scan(&mut scan, temporary.path()),
            vec!["session-a".to_owned(), "session-b".to_owned()]
        );
    }

    #[test]
    fn session_catalog_adapter_filters_roles_and_falls_back_on_invalid_source() {
        let temporary = tempfile::tempdir().unwrap();
        let data_home = temporary.path().join("home");
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir_all(&data_home).unwrap();
        let port = ProductionSessionCatalogPort { data_home };
        let builtins = port.roles(&workspace);
        assert!(builtins.default.is_none());
        assert_eq!(
            builtins
                .roles
                .iter()
                .map(|role| role.id.as_str())
                .collect::<Vec<_>>(),
            [
                "implementer",
                "manager",
                "planner",
                "reviewer",
                "tester",
                "worker"
            ]
        );
        std::fs::write(
            port.data_home.join("roles.toml"),
            "version = 1\n[defaults]\nsession = \"coder\"\n[roles.coder]\nsummary = \"Code\"\nscopes = [\"session\"]\ninstructions = \"code\"\n[roles.director]\nsummary = \"Direct\"\nscopes = [\"root\"]\ninstructions = \"direct\"\n",
        )
        .unwrap();
        let catalog = port.roles(&workspace);
        assert_eq!(catalog.default.unwrap().as_str(), "coder");
        assert_eq!(catalog.roles[0].id.as_str(), "coder");
        assert_eq!(catalog.roles[1..], builtins.roles);

        std::fs::write(port.data_home.join("roles.toml"), "version = 99\n").unwrap();
        assert_eq!(port.roles(&workspace), SessionRoleCatalog::default());
    }

    #[test]
    fn session_catalog_adapter_reads_current_and_configured_local_branches() {
        let temporary = tempfile::tempdir().unwrap();
        let git = |arguments: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(temporary.path())
                .args(arguments)
                .status()
                .unwrap()
        };
        assert!(git(&["init", "--initial-branch=main"]).success());
        assert!(git(&["config", "user.name", "fixture"]).success());
        assert!(git(&["config", "user.email", "fixture@example.invalid"]).success());
        std::fs::write(temporary.path().join("tracked"), "base\n").unwrap();
        assert!(git(&["add", "tracked"]).success());
        assert!(git(&["commit", "-m", "base"]).success());
        let port = ProductionSessionCatalogPort {
            data_home: temporary.path().join("home"),
        };

        let catalog = port.branches(temporary.path(), None);
        assert_eq!(catalog.default.as_deref(), Some("refs/heads/main"));
        assert_eq!(catalog.branches.len(), 1);
        assert_eq!(catalog.branches[0].refname, "refs/heads/main");

        assert!(git(&["branch", "feature"]).success());
        assert_eq!(
            port.branches(temporary.path(), Some("refs/heads/feature"))
                .default
                .as_deref(),
            Some("refs/heads/feature")
        );
        assert_eq!(
            port.branches(temporary.path(), Some("refs/heads/missing"))
                .default
                .as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(
            port.branches(&temporary.path().join("missing"), None),
            SessionBranchCatalog::default()
        );
    }

    #[test]
    fn opening_a_workspace_this_daemon_does_not_serve_is_a_presentable_refusal() {
        let opened = std::path::Path::new("/workspace/other");
        let refusal = usagi_core::infrastructure::ipc::workspace_admission(
            Some(
                &usagi_core::infrastructure::ipc::ClientWorkspace::Selected {
                    root: opened.display().to_string(),
                },
            ),
            "/workspace/root",
        )
        .unwrap_err();

        // The handshake refusal arrives while connecting, and it becomes the one
        // error kind the entry screens present in place.
        let error = workspace_open_error(
            LifecycleRequestError::Connect(ClientError::Protocol(refusal.clone())),
            opened,
        );
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let message = error.to_string();
        // The daemon's own wording (which names the workspace that *is* served),
        // the workspace that was asked for, and the one recovery step.
        assert!(message.contains(&refusal.message), "{message}");
        assert!(message.contains("/workspace/root"), "{message}");
        assert!(message.contains("/workspace/other"), "{message}");
        assert!(message.contains("usagi daemon stop"), "{message}");

        // A refusal that arrives on the request instead is the same refusal.
        assert_eq!(
            workspace_open_error(
                LifecycleRequestError::Request(ClientError::Protocol(refusal)),
                opened,
            )
            .kind(),
            std::io::ErrorKind::PermissionDenied
        );

        // Everything else keeps the single-line reason every other surface shows,
        // and must not be mistaken for a workspace the user can switch to.
        for (error, expected) in [
            (
                LifecycleRequestError::Connect(ClientError::Unavailable("offline".into())),
                "daemon unavailable: Unavailable: offline",
            ),
            (
                LifecycleRequestError::Request(ClientError::Protocol(
                    usagi_core::infrastructure::ipc::ProtocolError::new(
                        usagi_core::infrastructure::ipc::ErrorCode::StaleTarget,
                        "workspace is no longer available",
                    ),
                )),
                "workspace is no longer available",
            ),
            (
                LifecycleRequestError::Decode("daemon returned an invalid snapshot".to_owned()),
                "daemon returned an invalid snapshot",
            ),
        ] {
            let error = workspace_open_error(error, opened);
            assert_ne!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn workspace_state_loader_defaults_only_when_state_is_missing() {
        let workspace = tempfile::tempdir().unwrap();

        let state = load_workspace_state(workspace.path()).unwrap();
        assert_eq!(
            state.sessions,
            [] as [usagi_core::domain::session::SessionRecord; 0]
        );
        assert!(state.root_notes.note.is_none());
        assert_eq!(
            state.root_notes.todos,
            [] as [usagi_core::domain::note::SessionTodo; 0]
        );
        assert_eq!(
            state.root_notes.decisions,
            [] as [usagi_core::domain::note::SessionDecision; 0]
        );
    }

    #[test]
    fn workspace_notes_keep_sessions_usable_when_one_legacy_store_is_corrupt() {
        use super::load_workspace_notes;
        use usagi_core::infrastructure::store::state::WorkspaceStateStore;

        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new("repo", directory.path());
        let broken = ManagedSession::adopt_available("broken".into(), Utc::now());
        let healthy = ManagedSession::adopt_available("healthy".into(), Utc::now());
        let canonical = ManagedSession::adopt_available("canonical".into(), Utc::now());
        let broken_id = broken.session_id;
        let healthy_id = healthy.session_id;
        let canonical_id = canonical.session_id;
        let healthy_notes = Scratchpad {
            note: Some("legacy memo".into()),
            ..Default::default()
        };
        let canonical_notes = Scratchpad {
            note: Some("saved memo".into()),
            ..Default::default()
        };
        WorkspaceStateStore::new(directory.path())
            .save(&usagi_core::domain::workspace_state::WorkspaceState {
                session_notes: BTreeMap::from([(canonical_id, canonical_notes.clone())]),
                ..Default::default()
            })
            .unwrap();
        let broken_store =
            WorkspaceStateStore::new(directory.path().join(".usagi/sessions/broken"));
        std::fs::create_dir_all(broken_store.dir()).unwrap();
        std::fs::write(broken_store.state_path(), "malformed").unwrap();
        WorkspaceStateStore::new(directory.path().join(".usagi/sessions/healthy"))
            .save(&usagi_core::domain::workspace_state::WorkspaceState {
                root_notes: healthy_notes.clone(),
                ..Default::default()
            })
            .unwrap();
        let lifecycle = LifecycleSnapshot {
            workspace_id: WorkspaceId::new(),
            root_worktree_id: usagi_core::domain::id::WorktreeId::new(),
            revision: 1,
            sessions: vec![broken, healthy, canonical],
            agent_resumes: BTreeMap::new(),
            session_roles: BTreeMap::new(),
            root_agent_phase: None,
        };

        let notes = load_workspace_notes(directory.path(), &lifecycle).unwrap();
        assert!(!notes.session_notes.contains_key(&broken_id));
        assert_eq!(notes.session_notes[&healthy_id], healthy_notes);
        assert_eq!(notes.session_notes[&canonical_id], canonical_notes);
        // The resident refresh and initial open both keep all lifecycle rows.
        let refreshed = session_snapshot_result("refresh", &lifecycle, &workspace).unwrap();
        assert_eq!(
            refreshed.session_ids.unwrap(),
            [broken_id, healthy_id, canonical_id]
        );
        assert_eq!(refreshed.sessions.unwrap()[1].notes, healthy_notes);
        let opened = FsWorkspaceLoader::runtime_snapshot(workspace, lifecycle).unwrap();
        assert_eq!(opened.state.sessions.len(), 3);
        assert_eq!(opened.state.sessions[2].notes, canonical_notes);
        assert!(
            !usagi_core::usecase::note::set_note(
                &WorkspaceStateStore::new(directory.path()),
                StoreTarget::Managed(broken_id),
                "replacement",
                Utc::now(),
            )
            .unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(broken_store.state_path()).unwrap(),
            "malformed"
        );
    }

    #[test]
    fn session_favorites_adapter_loads_toggles_and_reports_storage_errors() {
        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut store = RepoEnvironmentStore::new(
            workspace.path(),
            SettingsEnvironmentStore::new(data.path().to_path_buf(), workspace.path()),
            data.path().to_path_buf(),
        );
        let (completions, receiver) = Completions::channel();
        BackendTargetStorePort::load_session_preferences(&mut store, completions);
        assert_eq!(
            receiver.recv().unwrap(),
            AppEvent::Backend(BackendEvent::SessionFavorites(
                std::collections::BTreeSet::new()
            ))
        );
        // Sessions created after the initial snapshot also have valid identities.
        let session = usagi_core::domain::id::SessionId::new();
        let (completions, receiver) = Completions::channel();
        BackendTargetStorePort::toggle_session_favorite(&mut store, session, completions);
        let expected = AppEvent::Backend(BackendEvent::SessionFavorites(
            std::collections::BTreeSet::from([session]),
        ));
        assert_eq!(receiver.recv().unwrap(), expected);
        let (completions, receiver) = Completions::channel();
        BackendTargetStorePort::load_session_preferences(&mut store, completions);
        assert_eq!(receiver.recv().unwrap(), expected);
        let path = usagi_core::infrastructure::paths::project_data_dir(workspace.path())
            .join("session-favorites.json");
        std::fs::write(path, "broken").unwrap();
        let (completions, receiver) = Completions::channel();
        BackendTargetStorePort::toggle_session_favorite(&mut store, session, completions);
        assert!(matches!(
            receiver.recv().unwrap(),
            AppEvent::Backend(BackendEvent::Notice(_))
        ));
        let (completions, receiver) = Completions::channel();
        BackendTargetStorePort::load_session_preferences(&mut store, completions);
        assert!(matches!(
            receiver.recv().unwrap(),
            AppEvent::Backend(BackendEvent::Notice(_))
        ));
    }

    #[test]
    fn manual_session_order_survives_immediate_close_and_reopen() {
        use usagi_tui::usecase::application::controller::{AppKey, AppState, Effect, update};

        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let open = || {
            RepoEnvironmentStore::new(
                workspace.path(),
                SettingsEnvironmentStore::new(data.path().to_owned(), workspace.path()),
                data.path().to_owned(),
            )
        };
        let workspace_id = WorkspaceId::new();
        let [a, b, c, new] = std::array::from_fn(|_| SessionId::new());
        let mut state = AppState::home(workspace_id, vec![a, b, c]);
        let mut store = open();
        for _ in 0..2 {
            let effects = update(&mut state, AppEvent::Key(AppKey::Char('N')));
            let [Effect::SaveSessionOrder(order)] = effects.as_slice() else {
                panic!("an effective move must request persistence");
            };
            let (sink, _) = Completions::channel();
            store.save_session_order(order.clone(), sink);
        }
        drop(store);

        let mut store = open();
        let mut reopened = AppState::home(workspace_id, vec![new, a, c]);
        let (sink, events) = Completions::channel();
        store.load_session_preferences(sink);
        for event in events {
            assert_eq!(update(&mut reopened, event), [] as [Effect; 0]);
        }
        assert_eq!(reopened.sessions(), &[c, a, new]);
        // A delayed startup read cannot undo a subsequent manual move.
        let _ = update(&mut reopened, AppEvent::Key(AppKey::Char('P')));
        let after_move = reopened.sessions().to_vec();
        let _ = update(
            &mut reopened,
            AppEvent::RestoreSessionOrder(vec![a, c, new]),
        );
        assert_eq!(reopened.sessions(), after_move);
    }

    #[test]
    fn unreadable_session_order_reports_load_and_save_failures_without_replacing_it() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = usagi_core::infrastructure::paths::project_data_dir(workspace.path());
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session-order.json");
        std::fs::write(&path, "broken").unwrap();
        let worker = super::favorites::SessionFavoritesWorker::new(workspace.path());
        let (sink, events) = Completions::channel();
        worker.dispatch(None, sink);
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            AppEvent::Backend(BackendEvent::SessionFavorites(_))
        ));
        let (sink, write_events) = Completions::channel();
        worker.save_order(vec![SessionId::new()], sink);
        for events in [events, write_events] {
            assert!(matches!(
                events.recv_timeout(Duration::from_secs(5)).unwrap(),
                AppEvent::Backend(BackendEvent::Notice(_))
            ));
        }
        assert_eq!(std::fs::read(path).unwrap(), b"broken");
    }

    #[test]
    fn session_favorite_dispatch_does_not_wait_for_the_store_lock() {
        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut store = RepoEnvironmentStore::new(
            workspace.path(),
            SettingsEnvironmentStore::new(data.path().to_path_buf(), workspace.path()),
            data.path().to_path_buf(),
        );
        let lock = usagi_core::infrastructure::persistence::store_lock::StoreLock::acquire(
            &usagi_core::infrastructure::paths::project_data_dir(workspace.path()),
        )
        .unwrap();
        let session = SessionId::new();
        let (completions, events) = Completions::channel();
        let (admitted, dispatched) = mpsc::channel();
        let caller = std::thread::spawn(move || {
            BackendTargetStorePort::toggle_session_favorite(&mut store, session, completions);
            admitted.send(()).unwrap();
            store
        });
        let admission = dispatched.recv_timeout(Duration::from_secs(1));
        let pending = events.try_recv();
        drop(lock);
        let store = caller.join().unwrap();
        assert!(pending.is_err(), "held storage cannot complete the save");
        assert!(
            admission.is_ok(),
            "frame dispatch waited for the storage lock"
        );
        assert_eq!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            AppEvent::Backend(BackendEvent::SessionFavorites(
                std::collections::BTreeSet::from([session]),
            )),
        );
        drop(store);
    }

    #[test]
    fn repo_store_resolves_targets_and_reports_a_stale_session() {
        let workspace = tempfile::tempdir().unwrap();
        let alpha = SessionId::new();
        let store = RepoEnvironmentStore::new(
            workspace.path(),
            SettingsEnvironmentStore::new(workspace.path().to_path_buf(), workspace.path()),
            workspace.path().to_path_buf(),
        );

        assert!(matches!(
            RepoEnvironmentStore::resolve(Target::Root(WorkspaceId::new())),
            StoreTarget::Root
        ));
        assert!(
            matches!(RepoEnvironmentStore::resolve(Target::Session(alpha)), StoreTarget::Managed(id) if id == alpha)
        );
        // A missing canonical entry refuses writes rather than creating notes
        // under a stale or name-reused session.
        assert!(
            !usagi_core::usecase::note::set_note(
                &store.store,
                StoreTarget::Managed(alpha),
                "stale",
                Utc::now()
            )
            .unwrap()
        );

        let stale = RepoEnvironmentStore::stale_target();
        assert_eq!(stale.error_id, "target-store-error");
        assert!(stale.message.as_str().contains("no longer available"));
        assert!(
            RepoEnvironmentStore::safe_error(anyhow::anyhow!("state.json is unreadable"))
                .message
                .as_str()
                .contains("Workspace data is unavailable")
        );
    }

    #[test]
    fn repo_notes_save_preserves_concurrent_lists_and_returns_fenced_persisted_data() {
        let workspace = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let mut store = RepoEnvironmentStore::new(
            workspace.path(),
            SettingsEnvironmentStore::new(workspace.path().to_path_buf(), workspace.path()),
            workspace.path().to_path_buf(),
        );
        usagi_core::usecase::note::initialize_session(
            &store.store,
            id,
            "memo",
            &Scratchpad::default(),
        )
        .unwrap();
        let scope = StoreTarget::Managed(id);
        let future = chrono::DateTime::<Utc>::MAX_UTC - chrono::Duration::seconds(1);
        usagi_core::usecase::note::add_todo(&store.store, scope, "MCP-added todo", future).unwrap();
        let request_id = RequestId::new();
        let (save, receiver) = Completions::channel();
        BackendTargetStorePort::save_notes(
            &mut store,
            Target::Session(id),
            None,
            Scratchpad {
                note: Some("日本語\n次の行".into()),
                ..Default::default()
            },
            request_id,
            save,
        );
        let AppEvent::Backend(BackendEvent::NotesSaved {
            target,
            request_id: response_id,
            scratchpad,
            updated_at,
        }) = receiver.recv().unwrap()
        else {
            panic!("expected saved notes")
        };
        assert_eq!(target, Target::Session(id));
        assert_eq!(response_id, request_id);
        assert!(updated_at.unwrap() > future);
        assert_eq!(
            updated_at,
            Some(store.store.load().unwrap().unwrap().updated_at)
        );
        assert_eq!(scratchpad.note.as_deref(), Some("日本語\n次の行"));
        assert_eq!(scratchpad.todos[0].text, "MCP-added todo");
        let (load, receiver) = Completions::channel();
        BackendTargetStorePort::load_notes(&mut store, target, request_id, load);
        assert_eq!(
            receiver.recv().unwrap(),
            AppEvent::Backend(BackendEvent::NotesLoaded {
                target,
                request_id,
                scratchpad
            })
        );
        let (save, receiver) = Completions::channel();
        BackendTargetStorePort::save_notes(
            &mut store,
            Target::Session(SessionId::new()),
            None,
            Scratchpad::default(),
            request_id,
            save,
        );
        assert!(
            matches!(receiver.recv().unwrap(), AppEvent::Backend(BackendEvent::NotesError { request_id: response_id, .. }) if response_id == request_id)
        );
    }

    #[test]
    fn repo_notes_overwrite_conflicts_again_when_the_previewed_version_changes() {
        use usagi_core::usecase::note;

        let workspace = tempfile::tempdir().unwrap();
        let store = RepoEnvironmentStore::new(
            workspace.path(),
            SettingsEnvironmentStore::new(workspace.path().to_path_buf(), workspace.path()),
            workspace.path().to_path_buf(),
        );
        let id = SessionId::new();
        let scope = StoreTarget::Managed(id);
        let target = Target::Session(id);
        let request_id = RequestId::new();
        note::initialize_session(&store.store, id, "memo", &Scratchpad::default()).unwrap();
        let save = |expected: Option<&str>| {
            store.save_memo(target, expected, Some("draft".into()), request_id)
        };
        let mut expected = None;
        for text in ["Agent edit", "third writer", ""] {
            assert!(note::set_note(&store.store, scope, text, Utc::now()).unwrap());
            let current = note::note(&store.store, scope).unwrap();
            assert_eq!(
                save(expected.as_deref()),
                BackendEvent::NotesConflict {
                    request_id,
                    target,
                    current: current.clone()
                }
            );
            assert_eq!(note::note(&store.store, scope).unwrap(), current);
            expected = current;
        }
        assert!(matches!(
            save(expected.as_deref()),
            BackendEvent::NotesSaved { .. }
        ));
        assert_eq!(
            note::note(&store.store, scope).unwrap().as_deref(),
            Some("draft")
        );
        std::fs::write(store.store.state_path(), "unreadable").unwrap();
        assert!(matches!(
            save(Some("draft")),
            BackendEvent::NotesError { .. }
        ));
    }

    #[test]
    fn production_role_store_reads_and_atomically_validates_workspace_catalog() {
        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut store = RepoEnvironmentStore::new(
            workspace.path(),
            SettingsEnvironmentStore::new(data.path().to_path_buf(), workspace.path()),
            data.path().to_path_buf(),
        );
        let (completions, receiver) = Completions::channel();
        BackendTargetStorePort::save_roles(
            &mut store,
            RoleEditorScope::Workspace,
            "# exact\nversion = 1\n[defaults]\nsession = \"coder\"\n[roles.coder]\nsummary = \"Code\"\nscopes = [\"session\"]\ninstructions = \"code\"\n".into(),
            completions,
        );
        assert!(matches!(
            receiver.recv().unwrap(),
            AppEvent::Backend(BackendEvent::RolesLoaded { source, .. }) if source.starts_with("# exact")
        ));
        assert!(matches!(
            receiver.recv().unwrap(),
            AppEvent::Backend(BackendEvent::SessionRoleCatalog(SessionRoleCatalog {
                roles,
                default: Some(default),
            })) if default.as_str() == "coder" && roles.iter().any(|role| role.id == default)
        ));
        assert_eq!(
            std::fs::read_to_string(workspace.path().join(".usagi/roles.toml")).unwrap(),
            "# exact\nversion = 1\n[defaults]\nsession = \"coder\"\n[roles.coder]\nsummary = \"Code\"\nscopes = [\"session\"]\ninstructions = \"code\"\n"
        );

        let (load, loaded) = Completions::channel();
        BackendTargetStorePort::load_roles(&mut store, RoleEditorScope::Workspace, load);
        assert!(matches!(
            loaded.recv().unwrap(),
            AppEvent::Backend(BackendEvent::RolesLoaded { scope: RoleEditorScope::Workspace, source })
                if source.starts_with("# exact")
        ));

        let (global, global_events) = Completions::channel();
        BackendTargetStorePort::save_roles(
            &mut store,
            RoleEditorScope::Global,
            "version = 1\n".into(),
            global,
        );
        assert!(matches!(
            global_events.recv().unwrap(),
            AppEvent::Backend(BackendEvent::RolesLoaded {
                scope: RoleEditorScope::Global,
                ..
            })
        ));

        std::fs::write(workspace.path().join(".usagi/roles.toml"), "version = 99\n").unwrap();
        let (bad_load, bad_load_events) = Completions::channel();
        BackendTargetStorePort::load_roles(&mut store, RoleEditorScope::Workspace, bad_load);
        assert!(matches!(
            bad_load_events.recv().unwrap(),
            AppEvent::Backend(BackendEvent::RolesError {
                scope: RoleEditorScope::Workspace,
                ..
            })
        ));

        let (bad_save, bad_save_events) = Completions::channel();
        BackendTargetStorePort::save_roles(
            &mut store,
            RoleEditorScope::Global,
            "version = 99\n".into(),
            bad_save,
        );
        assert!(matches!(
            bad_save_events.recv().unwrap(),
            AppEvent::Backend(BackendEvent::RolesError {
                scope: RoleEditorScope::Global,
                ..
            })
        ));
    }

    #[test]
    fn settings_environment_store_persistence_contract() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut store = SettingsEnvironmentStore::new(data.path().to_path_buf(), workspace.path());

        // Both scopes start empty, and neither inherits anything yet.
        assert!(matches!(
            EnvironmentStorePort::load(&mut store, EnvScope::Workspace),
            BackendEvent::EnvironmentLoaded { entries, inherited, .. }
                if entries.is_empty() && inherited.is_empty()
        ));

        // A global save lands in the per-user settings file.
        assert!(matches!(
            EnvironmentStorePort::save(
                &mut store,
                EnvScope::Global,
                vec![
                    EnvironmentEntry {
                        name: "GH_TOKEN".to_owned(),
                        value: "op://Private/GitHub/token".to_owned(),
                    },
                    // Unusable bindings are dropped rather than stored.
                    EnvironmentEntry {
                        name: "1BAD".to_owned(),
                        value: "x".to_owned(),
                    },
                ],
            ),
            BackendEvent::EnvironmentLoaded { scope, entries, inherited }
                if scope == EnvScope::Global
                    && entries.len() == 1
                    && entries[0].name == "GH_TOKEN"
                    && inherited.is_empty()
        ));

        // The workspace editor only owns its own bindings. Inherited entries
        // stay separate from the source it edits.
        assert!(matches!(
            EnvironmentStorePort::save(
                &mut store,
                EnvScope::Workspace,
                vec![EnvironmentEntry {
                    name: "RUST_LOG".to_owned(),
                    value: "debug".to_owned(),
                }],
            ),
            BackendEvent::EnvironmentLoaded { entries, inherited, .. }
                if entries.len() == 1
                    && entries[0].name == "RUST_LOG"
                    && inherited.len() == 1
                    && inherited[0].name == "GH_TOKEN"
        ));

        assert!(matches!(
            EnvironmentStorePort::load(&mut store, EnvScope::Global),
            BackendEvent::EnvironmentLoaded { scope: EnvScope::Global, entries, inherited }
                if entries.len() == 1
                    && entries[0].name == "GH_TOKEN"
                    && entries[0].value == "op://Private/GitHub/token"
                    && inherited.is_empty()
        ));

        // The writes landed in the two settings files, and the global save left
        // the rest of the settings file intact.
        assert_eq!(
            Storage::new(data.path().to_path_buf())
                .load_settings()
                .unwrap()
                .env
                .get("GH_TOKEN")
                .map(String::as_str),
            Some("op://Private/GitHub/token")
        );
        assert_eq!(
            WorkspaceSettingsStore::new(workspace.path())
                .load()
                .unwrap()
                .env
                .get("RUST_LOG")
                .map(String::as_str),
            Some("debug")
        );

        // An unreadable settings file fails safely: the editor keeps its values.
        std::fs::write(data.path().join("settings.json"), "{ broken").unwrap();
        assert!(matches!(
            EnvironmentStorePort::load(&mut store, EnvScope::Global),
            BackendEvent::EnvironmentError { .. }
        ));
        assert!(matches!(
            EnvironmentStorePort::save(&mut store, EnvScope::Global, Vec::new()),
            BackendEvent::EnvironmentError { .. }
        ));
    }

    #[test]
    fn workspace_state_loader_surfaces_a_malformed_state_file() {
        let workspace = tempfile::tempdir().unwrap();
        let state_dir = project_data_dir(workspace.path());
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("state.json"), "{ broken").unwrap();

        let error = load_workspace_state(workspace.path()).unwrap_err();
        assert!(error.to_string().contains("state.json"));
        let snapshot = LifecycleSnapshot {
            workspace_id: WorkspaceId::new(),
            root_worktree_id: usagi_core::domain::id::WorktreeId::new(),
            revision: 0,
            sessions: Vec::new(),
            agent_resumes: std::collections::BTreeMap::new(),
            session_roles: std::collections::BTreeMap::new(),
            root_agent_phase: None,
        };
        let workspace = Workspace::new("broken", workspace.path());
        assert!(session_snapshot_result("refresh", &snapshot, &workspace).is_err());
    }

    #[test]
    fn global_modal_mode_survives_a_new_tui_settings_port() {
        let temporary = tempfile::tempdir().unwrap();
        let storage = Storage::new(temporary.path());
        let mut first = PersistentSettingsPort {
            storage: Storage::new(temporary.path()),
            workspace: None,
        };
        assert!(first.background_operations());
        let settings = Settings {
            modal_selection_mode: ModalSelectionMode::Prompt,
            pr_auto_open: usagi_core::domain::settings::PrAutoOpen::Always,
            ..Settings::default()
        };
        first.save(SettingsScope::Global, &settings).unwrap();
        let mut restarted = PersistentSettingsPort {
            storage,
            workspace: None,
        };
        assert_eq!(
            restarted
                .read(SettingsScope::Global)
                .unwrap()
                .modal_selection_mode,
            ModalSelectionMode::Prompt
        );
    }

    #[test]
    fn noninteractive_icon_mode_uses_configured_value_or_safe_default() {
        let configured = global_icon_mode(Ok(Settings {
            icon_mode: usagi_core::domain::settings::IconMode::Text,
            ..Settings::default()
        }));
        assert_eq!(configured, usagi_core::domain::settings::IconMode::Text);

        let unreadable = global_icon_mode(Err(std::io::Error::other("broken settings")));
        assert_eq!(unreadable, usagi_core::domain::settings::IconMode::NerdFont);
    }

    #[test]
    fn global_config_save_merges_into_updates_made_after_the_modal_opened() {
        let temporary = tempfile::tempdir().unwrap();
        let storage = Storage::new(temporary.path());
        storage.save_settings(&Settings::default()).unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(temporary.path()),
            workspace: None,
        };

        // This snapshot is the Config draft captured when the modal opens.
        let mut draft = port.read(SettingsScope::Global).unwrap();
        draft.theme = Theme::Dark;
        draft.default_model = usagi_core::domain::settings::DefaultModel::Claude;
        draft.memory_enabled = false;

        // A dedicated settings surface commits after Config opened. It also
        // changes owned fields to pin the documented last-Config-writer-wins
        // policy for same-field conflicts.
        let concurrent = Settings {
            theme: Theme::Light,
            default_model: usagi_core::domain::settings::DefaultModel::Agy,
            env: [(
                "GH_TOKEN".to_owned(),
                "op://Private/GitHub/token".to_owned(),
            )]
            .into_iter()
            .collect(),
            ..Settings::default()
        };
        storage.save_settings(&concurrent).unwrap();

        port.save(SettingsScope::Global, &draft).unwrap();
        let mut reopened = PersistentSettingsPort {
            storage,
            workspace: None,
        };
        let saved = reopened.read(SettingsScope::Global).unwrap();
        assert_eq!(saved.theme, Theme::Dark);
        assert_eq!(
            saved.default_model,
            usagi_core::domain::settings::DefaultModel::Claude
        );
        assert!(!saved.memory_enabled);
        assert_eq!(saved.env, concurrent.env);
    }

    #[test]
    fn settings_scope_routing_projects_global_storage_failures() {
        let temporary = tempfile::tempdir().unwrap();
        let storage_file = temporary.path().join("not-a-directory");
        std::fs::write(&storage_file, "x").unwrap();
        let mut settings = PersistentSettingsPort {
            storage: Storage::new(&storage_file),
            workspace: None,
        };

        assert!(settings.read(SettingsScope::Global).is_err());
        assert!(settings.read_workspace_setup_commands().is_err());
        assert!(
            settings
                .save_workspace_setup_commands(&["cargo test".to_owned()])
                .is_err()
        );
        assert!(
            settings
                .save(SettingsScope::Workspace, &Settings::default())
                .is_err()
        );
        assert!(
            settings
                .save(SettingsScope::Global, &Settings::default())
                .is_err()
        );
    }

    #[test]
    fn workspace_settings_keep_global_ui_values_and_durable_local_tool_values() {
        let temporary = tempfile::tempdir().unwrap();
        let global_dir = temporary.path().join("global");
        let workspace_a = temporary.path().join("a");
        let workspace_b = temporary.path().join("b");
        std::fs::create_dir_all(&workspace_a).unwrap();
        std::fs::create_dir_all(&workspace_b).unwrap();
        let global = Settings {
            theme: Theme::Dark,
            modal_selection_mode: ModalSelectionMode::Action,
            ..Settings::default()
        };
        Storage::new(&global_dir).save_settings(&global).unwrap();

        let mut port = PersistentSettingsPort {
            storage: Storage::new(&global_dir),
            workspace: None,
        };
        port.select_workspace(&workspace_a).unwrap();
        assert_eq!(port.read(SettingsScope::Workspace).unwrap(), global);
        let local_a = Settings {
            theme: Theme::Light,
            modal_selection_mode: ModalSelectionMode::Prompt,
            default_model: usagi_core::domain::settings::DefaultModel::Claude,
            memory_enabled: false,
            ..global.clone()
        };
        port.save(SettingsScope::Workspace, &local_a).unwrap();
        let effective_a = Settings {
            theme: Theme::Dark,
            modal_selection_mode: ModalSelectionMode::Action,
            default_model: usagi_core::domain::settings::DefaultModel::Claude,
            memory_enabled: false,
            ..global
        };

        let mut reopened = PersistentSettingsPort {
            storage: Storage::new(&global_dir),
            workspace: None,
        };
        reopened.select_workspace(&workspace_a).unwrap();
        assert_eq!(
            reopened.read(SettingsScope::Workspace).unwrap(),
            effective_a
        );
        let changed_global = Settings {
            theme: Theme::Light,
            modal_selection_mode: ModalSelectionMode::Prompt,
            ..Settings::default()
        };
        reopened
            .save(SettingsScope::Global, &changed_global)
            .unwrap();
        assert_eq!(
            reopened.read(SettingsScope::Workspace).unwrap(),
            Settings {
                default_model: usagi_core::domain::settings::DefaultModel::Claude,
                memory_enabled: false,
                ..changed_global.clone()
            }
        );
        reopened.select_workspace(&workspace_b).unwrap();
        assert_eq!(
            reopened.read(SettingsScope::Workspace).unwrap(),
            changed_global
        );
    }

    #[test]
    fn workspace_config_save_preserves_the_latest_local_environment_and_reads_back() {
        let temporary = tempfile::tempdir().unwrap();
        let global_dir = temporary.path().join("global");
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let local_store = WorkspaceSettingsStore::new(&workspace);
        let original = LocalSettings {
            default_model: Some(usagi_core::domain::settings::DefaultModel::OpenAi),
            env: [("PROJECT".to_owned(), "usagi".to_owned())]
                .into_iter()
                .collect(),
            ..LocalSettings::default()
        };
        local_store.save(&original).unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(&global_dir),
            workspace: None,
        };
        assert!(
            port.save_environment(
                SettingsScope::Workspace,
                &usagi_core::domain::settings::EnvBindings::new(),
            )
            .is_err()
        );
        port.select_workspace(&workspace).unwrap();

        // Capture the modal's stale effective view, then let the environment
        // editor and another Config writer update the local document.
        let mut draft = port.read(SettingsScope::Workspace).unwrap();
        draft.default_model = usagi_core::domain::settings::DefaultModel::Claude;
        draft.default_branch = Some("refs/remotes/origin/main".to_owned());
        draft.memory_enabled = false;
        let concurrent = LocalSettings {
            default_model: Some(usagi_core::domain::settings::DefaultModel::OpenAi),
            env: [
                ("PROJECT".to_owned(), "usagi".to_owned()),
                ("RUST_LOG".to_owned(), "debug".to_owned()),
            ]
            .into_iter()
            .collect(),
            ..original
        };
        local_store.save(&concurrent).unwrap();

        port.save(SettingsScope::Workspace, &draft).unwrap();
        let raw = local_store.load().unwrap();
        assert_eq!(raw.env, concurrent.env);
        assert_eq!(
            raw.default_model,
            Some(usagi_core::domain::settings::DefaultModel::Claude)
        );
        assert_eq!(raw.memory_enabled, Some(false));
        assert_eq!(
            raw.default_branch.as_deref(),
            Some("refs/remotes/origin/main")
        );

        let mut reopened = PersistentSettingsPort {
            storage: Storage::new(&global_dir),
            workspace: None,
        };
        reopened.select_workspace(&workspace).unwrap();
        let effective = reopened.read(SettingsScope::Workspace).unwrap();
        assert_eq!(
            effective.default_model,
            usagi_core::domain::settings::DefaultModel::Claude
        );
        assert!(!effective.memory_enabled);
        assert_eq!(
            effective.default_branch.as_deref(),
            Some("refs/remotes/origin/main")
        );
        assert_eq!(effective.env, concurrent.env);
    }

    #[test]
    fn global_config_merges_distinct_edits_and_the_last_edit_to_the_same_field_wins() {
        let data = tempfile::tempdir().unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(data.path()),
            workspace: None,
        };
        let mut other = PersistentSettingsPort {
            storage: Storage::new(data.path()),
            workspace: None,
        };
        let mut first = super::Config::load(&mut port);
        let mut second = super::Config::load(&mut other);
        first.cycle_theme(true);
        second.cycle_theme(false);
        second.cycle_agent_idle_sleep(true);
        assert!(second.commit_save(&mut other));
        let env = BTreeMap::from([("GLOBAL".to_owned(), "updated".to_owned())]);
        other.save_environment(SettingsScope::Global, &env).unwrap();

        assert!(first.commit_save(&mut port));
        let stored = other.read(SettingsScope::Global).unwrap();
        assert_eq!(stored.theme, Theme::Dark);
        assert_eq!(
            stored.agent_idle_sleep_hours,
            second.settings().agent_idle_sleep_hours
        );
        assert_eq!(stored.env, env);
        assert_eq!(first.settings(), &stored);
        assert!(!first.is_dirty());
    }

    #[test]
    fn workspace_config_keeps_concurrent_edits_and_missing_overrides_across_saves() {
        use usagi_core::domain::settings::DefaultModel;
        use usagi_tui::usecase::application::controller::BranchChoice;

        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = WorkspaceSettingsStore::new(workspace.path());
        store.save(&LocalSettings::default()).unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(data.path()),
            workspace: Some(WorkspaceSettingsStore::new(workspace.path())),
        };
        let open = |port: &mut PersistentSettingsPort| {
            super::Config::load_workspace_with_available_models_and_branches(
                port,
                super::AvailableAgentModels::all(),
                &[BranchChoice {
                    label: "topic".into(),
                    refname: "refs/heads/topic".into(),
                }],
            )
        };
        let mut memory = open(&mut port);
        let mut branch = open(&mut port);
        memory.cycle_memory_enabled();
        branch.cycle_default_branch(true);
        assert!(branch.commit_save(&mut port));
        let saved = store.load().unwrap();
        assert_eq!(saved.default_branch.as_deref(), Some("refs/heads/topic"));
        assert_eq!(saved.default_model, None);
        assert_eq!(saved.memory_enabled, None);

        let global = Settings {
            default_model: DefaultModel::Agy,
            env: BTreeMap::from([("GLOBAL".into(), "inherited".into())]),
            ..Settings::default()
        };
        port.storage.save_settings(&global).unwrap();
        let env = BTreeMap::from([("LOCAL".to_owned(), "fresh".to_owned())]);
        port.save_environment(SettingsScope::Workspace, &env)
            .unwrap();
        port.save_workspace_setup_commands(&["cargo fetch".into()])
            .unwrap();
        assert!(memory.commit_save(&mut port));
        assert_eq!(memory.settings(), open(&mut port).settings());
        assert_eq!(memory.settings().default_model, DefaultModel::Agy);
        assert_eq!(memory.settings().default_branch, saved.default_branch);
        assert_eq!(memory.settings().env, env);
        assert!(!memory.is_dirty());

        // An explicit switch to current checkout removes the local ref.
        branch.reset_save();
        branch.cycle_default_branch(true);
        assert!(branch.commit_save(&mut port));
        assert_eq!(branch.settings(), open(&mut port).settings());
        assert_eq!(
            store.load().unwrap(),
            LocalSettings {
                memory_enabled: Some(false),
                env,
                ..LocalSettings::default()
            }
        );
        assert_eq!(port.storage.load_settings().unwrap(), global);
        assert_eq!(
            port.read_workspace_setup_commands().unwrap(),
            ["cargo fetch"]
        );
    }

    #[test]
    fn workspace_config_does_not_save_fallback_values_after_global_read_failure() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = WorkspaceSettingsStore::new(workspace.path());
        let local = LocalSettings {
            default_branch: Some("refs/heads/main".to_owned()),
            memory_enabled: Some(false),
            ..LocalSettings::default()
        };
        store.save(&local).unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(data.path()),
            workspace: Some(WorkspaceSettingsStore::new(workspace.path())),
        };
        let broken = data.path().join("settings.json");
        std::fs::write(&broken, "{ broken").unwrap();
        let mut form = super::Config::load_workspace_with_available_models_and_branches(
            &mut port,
            super::AvailableAgentModels::all(),
            &[],
        );
        form.cycle_default_model();
        assert!(!form.commit_save(&mut port));
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "{ broken");
        assert_eq!(store.load().unwrap(), local);
        port.storage.save_settings(&Settings::default()).unwrap();
        assert!(!form.commit_save(&mut port));
        assert_eq!(store.load().unwrap(), local);
    }

    #[test]
    fn workspace_config_environment_keeps_global_bindings_out_of_the_editor_and_file() {
        use usagi_tui::presentation::views::config::{AvailableAgentModels, Config, render};

        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(data.path()),
            workspace: None,
        };
        port.select_workspace(workspace.path()).unwrap();
        let global = Settings {
            theme: Theme::Dark,
            env: BTreeMap::from([
                ("GLOBAL".to_owned(), "inherited".to_owned()),
                ("SHARED".to_owned(), "default".to_owned()),
            ]),
            ..Settings::default()
        };
        port.storage.save_settings(&global).unwrap();
        let store = WorkspaceSettingsStore::new(workspace.path());
        let local = LocalSettings {
            memory_enabled: Some(false),
            env: BTreeMap::from([
                ("PROJECT".to_owned(), "example".to_owned()),
                ("SHARED".to_owned(), "local".to_owned()),
            ]),
            ..LocalSettings::default()
        };
        store.save(&local).unwrap();

        let mut config = Config::load_workspace_with_available_models_and_branches(
            &mut port,
            AvailableAgentModels::all(),
            &[],
        );
        assert_eq!(config.settings().theme, Theme::Dark);
        assert!(!config.settings().memory_enabled);
        assert_eq!(config.settings().env, local.env);
        assert!(
            render(30, 100, &config)
                .join("\n")
                .contains("[ 2 variables ]")
        );
        config.next_field();
        assert!(config.open_environment(&mut port));
        let frame = render(30, 100, &config).join("\n");
        assert!(config.save_environment(&mut port));
        assert_eq!(store.load().unwrap(), local);
        assert_eq!(port.storage.load_settings().unwrap(), global);
        assert!(frame.contains("SHARED=local"));
        assert!(!frame.contains("GLOBAL"));
    }

    #[test]
    fn settings_environment_store_keeps_multiline_values_as_one_binding() {
        use usagi_tui::presentation::views::config::{AvailableAgentModels, Config};

        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut store = SettingsEnvironmentStore::new(data.path().to_owned(), workspace.path());
        let entries = vec![EnvironmentEntry {
            name: "ONE".to_owned(),
            value: "first\nOTHER=second".to_owned(),
        }];
        assert!(matches!(
            EnvironmentStorePort::save(&mut store, EnvScope::Workspace, entries.clone()),
            BackendEvent::EnvironmentLoaded { entries: stored, .. } if stored == entries
        ));

        let mut port = PersistentSettingsPort {
            storage: store.global,
            workspace: Some(store.workspace),
        };
        let mut config = Config::load_workspace_with_available_models_and_branches(
            &mut port,
            AvailableAgentModels::default(),
            &[],
        );
        assert!(config.open_environment(&mut port));
        assert!(!config.is_editing_environment());
        assert!(!config.save_environment(&mut port));
        assert_eq!(
            port.read(SettingsScope::Workspace).unwrap().env,
            BTreeMap::from([("ONE".to_owned(), "first\nOTHER=second".to_owned())])
        );
    }

    #[test]
    fn settings_environment_store_failed_inheritance_read_prevents_a_workspace_write() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut store = SettingsEnvironmentStore::new(data.path().to_owned(), workspace.path());
        let original = LocalSettings {
            memory_enabled: Some(false),
            env: BTreeMap::from([("PROJECT".to_owned(), "original".to_owned())]),
            ..LocalSettings::default()
        };
        store.workspace.save(&original).unwrap();
        let before = std::fs::read(store.workspace.path()).unwrap();
        assert!(matches!(
            store.load(EnvScope::Workspace),
            BackendEvent::EnvironmentLoaded { .. }
        ));
        let draft = vec![EnvironmentEntry {
            name: "PROJECT".to_owned(),
            value: "changed".to_owned(),
        }];
        let path = data.path().join("settings.json");
        std::fs::write(&path, "{ broken").unwrap();
        assert!(matches!(
            store.save(EnvScope::Workspace, draft.clone()),
            BackendEvent::EnvironmentError { .. }
        ));
        assert_eq!(std::fs::read(store.workspace.path()).unwrap(), before);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");

        store.global.save_settings(&Settings::default()).unwrap();
        assert!(matches!(
            store.save(EnvScope::Workspace, draft.clone()),
            BackendEvent::EnvironmentLoaded { entries, inherited, .. }
                if entries == draft && inherited.is_empty()
        ));
        let saved = store.workspace.load().unwrap();
        assert_eq!(saved.memory_enabled, original.memory_enabled);
        assert_eq!(saved.env["PROJECT"], "changed");
    }

    #[test]
    fn settings_environment_store_failed_read_cannot_clear_workspace_bindings() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut store = SettingsEnvironmentStore::new(data.path().to_owned(), workspace.path());
        let local = LocalSettings {
            env: BTreeMap::from([("PROJECT".to_owned(), "local".to_owned())]),
            ..LocalSettings::default()
        };
        store.workspace.save(&local).unwrap();
        std::fs::write(data.path().join("settings.json"), "{ broken").unwrap();

        let mut state = AppState::home(WorkspaceId::new(), Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenEnvironment));
        let load = EnvironmentStorePort::load(&mut store, EnvScope::Workspace);
        assert!(matches!(load, BackendEvent::EnvironmentError { .. }));
        let _ = update(&mut state, AppEvent::Backend(load));
        for key in [AppKey::Paste("NEW=data".to_owned()), AppKey::SaveRoles] {
            assert_eq!(update(&mut state, AppEvent::Key(key)), [] as [Effect; 0]);
        }
        let editor = state.environment_editor().unwrap();
        assert!(editor.error().is_some() && editor.draft().is_empty());
        assert_eq!(store.workspace.load().unwrap(), local);

        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        store.global.save_settings(&Settings::default()).unwrap();
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenEnvironment));
        let load = EnvironmentStorePort::load(&mut store, EnvScope::Workspace);
        let _ = update(&mut state, AppEvent::Backend(load));
        assert_eq!(state.environment_editor().unwrap().draft(), "PROJECT=local");
    }

    #[test]
    fn settings_port_saves_each_environment_scope_without_replacing_other_fields() {
        let temporary = tempfile::tempdir().unwrap();
        let global_dir = temporary.path().join("global");
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let storage = Storage::new(&global_dir);
        storage
            .save_settings(&Settings {
                theme: Theme::Dark,
                ..Settings::default()
            })
            .unwrap();
        WorkspaceSettingsStore::new(&workspace)
            .save(&LocalSettings {
                memory_enabled: Some(false),
                ..LocalSettings::default()
            })
            .unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(&global_dir),
            workspace: None,
        };
        port.select_workspace(&workspace).unwrap();

        let global_env = [("GLOBAL".to_owned(), "1".to_owned())]
            .into_iter()
            .collect();
        port.save_environment(SettingsScope::Global, &global_env)
            .unwrap();
        let workspace_env = [("LOCAL".to_owned(), "2".to_owned())].into_iter().collect();
        port.save_environment(SettingsScope::Workspace, &workspace_env)
            .unwrap();

        let global = Storage::new(&global_dir).load_settings().unwrap();
        assert_eq!(global.theme, Theme::Dark);
        assert_eq!(global.env, global_env);
        let local = WorkspaceSettingsStore::new(&workspace).load().unwrap();
        assert_eq!(local.memory_enabled, Some(false));
        assert_eq!(local.env, workspace_env);
    }

    #[test]
    fn settings_port_round_trips_session_setup_without_replacing_workspace_config() {
        let temporary = tempfile::tempdir().unwrap();
        let global_dir = temporary.path().join("global");
        let workspace = temporary.path().join("workspace");
        let config_dir = workspace.join(".usagi");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("config.toml");
        std::fs::write(
            &config_path,
            "# retained\n[agents.claude]\nmodels = [\"sonnet\"]\n",
        )
        .unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(&global_dir),
            workspace: None,
        };
        assert!(port.read_workspace_setup_commands().is_err());
        assert!(
            port.save_workspace_setup_commands(&["cargo test".to_owned()])
                .is_err()
        );

        port.select_workspace(&workspace).unwrap();
        assert_eq!(
            port.read_workspace_setup_commands().unwrap(),
            [] as [std::string::String; 0]
        );
        port.save_workspace_setup_commands(&["cargo fetch".to_owned(), "cargo test".to_owned()])
            .unwrap();
        assert_eq!(
            port.read_workspace_setup_commands().unwrap(),
            ["cargo fetch", "cargo test"]
        );
        let source = std::fs::read_to_string(config_path).unwrap();
        assert!(source.contains("# retained"));
        assert!(source.contains("models = [\"sonnet\"]"));
    }

    #[test]
    fn workspace_settings_initialization_defers_only_invalid_global_json() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let loader = FsWorkspaceLoader::new(Storage::new(data.path()));
        let store = WorkspaceSettingsStore::new(workspace.path());
        let path = data.path().join("settings.json");
        std::fs::write(&path, "{ broken").unwrap();
        loader
            .initialize_workspace_settings(workspace.path())
            .unwrap();
        assert!(!store.path().exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");

        let repaired = Settings {
            memory_enabled: false,
            ..Settings::default()
        };
        loader.storage.save_settings(&repaired).unwrap();
        loader
            .initialize_workspace_settings(workspace.path())
            .unwrap();
        assert_eq!(store.load().unwrap(), LocalSettings::from(&repaired));
        let before = std::fs::read(store.path()).unwrap();
        std::fs::write(&path, "{ broken").unwrap();
        loader
            .initialize_workspace_settings(workspace.path())
            .unwrap();
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");

        let unreadable = tempfile::tempdir().unwrap();
        std::fs::create_dir(unreadable.path().join("settings.json")).unwrap();
        let loader = FsWorkspaceLoader::new(Storage::new(unreadable.path()));
        assert!(
            loader
                .initialize_workspace_settings(workspace.path())
                .is_err()
        );
    }

    #[test]
    fn new_workspace_settings_copy_global_defaults_once() {
        let temporary = tempfile::tempdir().unwrap();
        let global_dir = temporary.path().join("global");
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let initial = Settings {
            theme: Theme::Dark,
            icon_mode: usagi_core::domain::settings::IconMode::Text,
            modal_selection_mode: ModalSelectionMode::Prompt,
            pr_auto_open: usagi_core::domain::settings::PrAutoOpen::Always,
            terminal_max_concurrent:
                usagi_core::domain::settings::TerminalConcurrencyLimit::default(),
            agent_idle_sleep_hours: usagi_core::domain::settings::AgentIdleSleepHours::default(),
            terminal_idle_close_hours:
                usagi_core::domain::settings::TerminalIdleCloseHours::default(),
            default_model: usagi_core::domain::settings::DefaultModel::Claude,
            default_branch: Some("refs/heads/main".to_owned()),
            memory_enabled: false,
            env: usagi_core::domain::settings::EnvBindings::new(),
        };
        let storage = Storage::new(&global_dir);
        storage.save_settings(&initial).unwrap();
        let loader = FsWorkspaceLoader::new(storage);

        loader.initialize_workspace_settings(&workspace).unwrap();
        let saved = WorkspaceSettingsStore::new(&workspace).load().unwrap();
        assert_eq!(saved, LocalSettings::from(&initial));

        loader.storage.save_settings(&Settings::default()).unwrap();
        loader.initialize_workspace_settings(&workspace).unwrap();
        assert_eq!(
            WorkspaceSettingsStore::new(&workspace).load().unwrap(),
            saved
        );
    }

    #[test]
    fn workspace_loader_admits_one_create_worker_and_refluxes_its_identity() {
        let temporary = tempfile::tempdir().unwrap();
        let mut loader = FsWorkspaceLoader::new(Storage::new(temporary.path().join("global")));
        let request = NewRequest::Existing {
            path: temporary.path().join("missing"),
            name: "missing".to_owned(),
        };
        loader
            .dispatch_create(WorkspaceCreateEffect {
                token: WorkspaceCreateToken::new(7),
                request: request.clone(),
            })
            .unwrap();
        let busy = loader
            .dispatch_create(WorkspaceCreateEffect {
                token: WorkspaceCreateToken::new(8),
                request: request.clone(),
            })
            .unwrap_err();
        assert_eq!(busy.to_string(), "a workspace creation is already running");

        let deadline = Instant::now() + Duration::from_secs(1);
        let completion = loop {
            if let Some(completion) = loader.take_create_completion() {
                break completion;
            }
            assert!(Instant::now() < deadline, "create worker did not complete");
            std::thread::yield_now();
        };
        assert_eq!(completion.token, WorkspaceCreateToken::new(7));
        assert_eq!(completion.request, request);
        assert!(completion.result.is_err());
    }

    #[test]
    fn workspace_settings_unknown_values_defer_and_corrupt_files_error() {
        let temporary = tempfile::tempdir().unwrap();
        let global_dir = temporary.path().join("global");
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let global = Settings {
            theme: Theme::Dark,
            modal_selection_mode: ModalSelectionMode::Prompt,
            ..Settings::default()
        };
        Storage::new(&global_dir).save_settings(&global).unwrap();
        let local_store = WorkspaceSettingsStore::new(&workspace);
        std::fs::create_dir_all(local_store.path().parent().unwrap()).unwrap();
        std::fs::write(
            local_store.path(),
            r#"{"version":1,"theme":"future","modal_selection_mode":"future"}"#,
        )
        .unwrap();
        let mut port = PersistentSettingsPort {
            storage: Storage::new(&global_dir),
            workspace: None,
        };
        port.select_workspace(&workspace).unwrap();
        assert_eq!(port.read(SettingsScope::Workspace).unwrap(), global);

        std::fs::write(local_store.path(), "{ broken").unwrap();
        assert!(port.read(SettingsScope::Workspace).is_err());
        assert_eq!(
            usagi_core::usecase::settings::read_for_workspace_entry(&mut port),
            global
        );
        let local = LocalSettings::default();
        assert_eq!(global.clone().with_local(&local), global);
    }

    // 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
    #[allow(clippy::too_many_lines)]
    #[test]
    fn production_backend_factory_preserves_terminal_arguments_and_completes_store_routes() {
        let temporary = tempfile::tempdir().unwrap();
        let git = usagi_core::infrastructure::git::GitRunner::run(
            &usagi_daemon::infrastructure::session_worktree::SystemGit,
            temporary.path(),
            &["init", "--quiet"],
        )
        .unwrap();
        assert!(git.success);
        std::fs::write(temporary.path().join("README.md"), "preview fixture").unwrap();
        let workspace_id = WorkspaceId::new();
        let session_ids = vec![SessionId::new(), SessionId::new()];
        let session = |name: &str, display_name| SessionRecord {
            name: name.to_owned(),
            display_name,
            origin: SessionOrigin::Human,
            started_from: None,
            root: temporary.path().join(name),
            created_at: Utc::now(),
            last_active: None,
            notes: Scratchpad::default(),
            prs: Vec::new(),
        };
        let snapshot = WorkspaceSnapshot::with_runtime_ids(
            Workspace::new("demo", temporary.path()),
            WorkspaceState {
                sessions: vec![
                    session("alpha", Some("Alpha".to_owned())),
                    session("beta", None),
                ],
                ..Default::default()
            },
            workspace_id,
            session_ids.clone(),
        );
        let (host, actions) = ControllerHost::channel();
        let mut factory = ProductionBackendFactory::default();
        std::fs::write(temporary.path().join(".git/info/exclude"), ".usagi/\n").unwrap();
        usagi_core::infrastructure::store::session_favorites::SessionFavoritesStore::new(
            temporary.path(),
        )
        .toggle(session_ids[0])
        .unwrap();
        let mut composition = factory.create(&snapshot, host);
        let deadline = Instant::now() + Duration::from_secs(5);
        let favorites = loop {
            let events = composition.backend.drain_events();
            if !events.is_empty() {
                break events;
            }
            assert!(
                Instant::now() < deadline,
                "favorites completion did not arrive"
            );
            std::thread::yield_now();
        };
        assert_eq!(
            favorites,
            vec![AppEvent::Backend(BackendEvent::SessionFavorites(
                std::collections::BTreeSet::from([session_ids[0]])
            ))],
            "opening a workspace restores saved favorites through the background lane",
        );
        // The Daemon modal compares the daemon's build with this client's own.
        assert_eq!(
            factory.client_build(),
            Some(crate::runtime::daemon::current_build())
        );
        let operation_id = OperationId::new();

        composition.backend.dispatch(Effect::OpenTerminal {
            target: Target::Root(workspace_id),
            operation_id,
            arguments: "new".to_owned(),
        });
        assert!(matches!(
            actions.recv().unwrap(),
            ControllerHostAction::OpenTerminal(request)
                if request.operation_id == operation_id && request.arguments == "new"
        ));

        composition.backend.dispatch(Effect::LoadNotes {
            request_id: usagi_core::domain::id::RequestId::new(),
            target: Target::Root(workspace_id),
        });
        composition.backend.dispatch(Effect::LoadEnvironment {
            scope: EnvScope::Workspace,
        });
        composition.backend.dispatch(Effect::LoadPreview {
            target: Target::Root(workspace_id),
            request_id: RequestId::new(),
            path: None,
            filter: PreviewFileFilter::All,
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut completions = Vec::new();
        while completions.len() < 3 {
            completions.extend(composition.backend.drain_events());
            assert!(
                Instant::now() < deadline,
                "preview completion did not arrive"
            );
            std::thread::yield_now();
        }
        assert!(matches!(
            completions.as_slice(),
            [
                usagi_tui::usecase::application::controller::AppEvent::Backend(
                    BackendEvent::NotesLoaded { .. }
                ),
                usagi_tui::usecase::application::controller::AppEvent::Backend(
                    BackendEvent::EnvironmentLoaded { .. }
                ),
                usagi_tui::usecase::application::controller::AppEvent::Backend(
                    BackendEvent::PreviewLoaded {
                        path: None,
                        files,
                        lines,
                        ..
                    }
                )
            ] if files == &["README.md"] && lines.is_empty()
        ));

        composition.backend.dispatch(Effect::LoadPreview {
            target: Target::Session(session_ids[0]),
            request_id: RequestId::new(),
            path: None,
            filter: PreviewFileFilter::All,
        });
        // A fresh worker observation may spend the bounded attach deadline
        // before reporting that no daemon is available. Include scheduler slack.
        let deadline = Instant::now()
            + Duration::from_millis(ClientPolicy::tui().timeout_ms)
            + Duration::from_secs(3);
        let preview_error = loop {
            let events = composition.backend.drain_events();
            if !events.is_empty() {
                break events;
            }
            assert!(Instant::now() < deadline, "preview error did not arrive");
            std::thread::yield_now();
        };
        assert!(matches!(
            preview_error.as_slice(),
            [usagi_tui::usecase::application::controller::AppEvent::Backend(
                BackendEvent::PreviewError {
                    target: Target::Session(id),
                    path: None,
                    error,
                    ..
                }
            )] if *id == session_ids[0] && error.error_id == "preview-scope"
        ));

        composition.backend.dispatch(Effect::SaveEnvironment {
            scope: EnvScope::Workspace,
            entries: vec![EnvironmentEntry {
                name: "RUST_LOG".to_owned(),
                value: "debug".to_owned(),
            }],
        });
        assert!(matches!(
            composition.backend.drain_events().as_slice(),
            [usagi_tui::usecase::application::controller::AppEvent::Backend(
                BackendEvent::EnvironmentSaved {
                    scope: EnvScope::Workspace,
                    entries,
                    ..
                }
            )] if entries == &vec![EnvironmentEntry {
                name: "RUST_LOG".to_owned(),
                value: "debug".to_owned(),
            }]
        ));

        // Exercise the real Closeup path end to end: command -> load completion
        // -> Ctrl-S save effect -> production store completion -> modal close.
        let mut state = AppState::home(workspace_id, session_ids);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
        for effect in update(
            &mut state,
            AppEvent::Key(AppKey::SubmitCloseup("env".to_owned())),
        ) {
            composition.backend.dispatch(effect);
        }
        for event in composition.backend.drain_events() {
            let _ = update(&mut state, event);
        }
        assert_eq!(state.overlay(), Some(Overlay::Environment));
        for effect in update(&mut state, AppEvent::Key(AppKey::SaveRoles)) {
            composition.backend.dispatch(effect);
        }
        assert_eq!(state.overlay(), Some(Overlay::Environment));
        let completions = composition.backend.drain_events();
        assert!(matches!(
            completions.as_slice(),
            [AppEvent::Backend(BackendEvent::EnvironmentSaved { .. })]
        ));
        for event in completions {
            let _ = update(&mut state, event);
        }
        assert_eq!(state.overlay(), None);
        assert!(state.environment_editor().is_none());
    }

    #[test]
    fn controller_home_renders_the_session_note_indicator() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let runtime = WorkspaceRuntime::new(workspace, vec![session]);
        let projected = ProjectedSession {
            branch: "usagi/demo".into(),
            id: session,
            label: "demo".to_owned(),
            detail: "human".to_owned(),
            cwd: std::path::PathBuf::from("/tmp/demo"),
            last_modified: Utc::now(),
            has_notes: true,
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
        };
        let frame = runtime.render(
            24,
            80,
            "demo",
            &[projected],
            None,
            &std::collections::BTreeMap::new(),
            None,
        );
        assert!(frame.join("\n").contains('\u{f249}'));
    }

    #[test]
    fn create_session_payload_and_extract_created_session_cover_pr_issue_and_named_paths() {
        use usagi_core::domain::github_source::{GitHubSourceKind, GitHubSourceRef};
        use usagi_core::domain::role::RoleId;

        let role = RoleId::new("worker").unwrap();
        let pr = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "#42").unwrap();
        let pr_payload = super::create_session_payload("", Some(&role), None, Some(&pr));
        assert_eq!(
            pr_payload,
            serde_json::json!({"role": "worker", "pr": "42"})
        );

        let issue = GitHubSourceRef::parse(
            GitHubSourceKind::Issue,
            "https://github.com/kkyosuke/usagi/issues/9",
        )
        .unwrap();
        let issue_payload =
            super::create_session_payload("custom", None, Some("refs/heads/main"), Some(&issue));
        assert_eq!(
            issue_payload,
            serde_json::json!({
                "role": null,
                "name": "custom",
                "base_ref": "refs/heads/main",
                "issue": "https://github.com/kkyosuke/usagi/issues/9",
            })
        );

        assert_eq!(
            super::create_session_payload("plain", None, None, None),
            serde_json::json!({"role": null, "name": "plain"})
        );
        assert_eq!(
            super::extract_created_session(&serde_json::json!({"created_session": "pr-42-fix"})),
            Some("pr-42-fix".to_owned())
        );
        assert_eq!(super::extract_created_session(&serde_json::json!({})), None);
    }

    #[test]
    fn session_overview_limits_background_scans_and_reports_the_exact_request() {
        use super::{
            BackendEvent, BackendWorkspaceCommandPort, ProductionWorkspaceCommands, RequestId,
            SessionAction, WorkspaceId,
        };

        let workspace = WorkspaceId::new();
        let mut port = ProductionWorkspaceCommands {
            root: "/selected".into(),
            workspace,
            overview_worker: None,
        };
        let request_id = RequestId::new();
        let (release, waiting) = mpsc::channel();
        let (worker, result) = Completions::channel();
        let fetch: super::OverviewFetch = Box::new(move |policy, root, request| {
            assert_eq!(root, std::path::Path::new("/selected"));
            assert_eq!(policy.surface, ClientPolicy::tui().surface);
            assert_eq!(policy.reconnect_attempts, 0);
            assert_eq!(policy.timeout_ms, 10_000);
            assert!(
                matches!(request, DaemonRequest::Session {action: SessionAction::Overview, payload, ..} if payload == serde_json::json!({"change_summary": true}))
            );
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(DaemonReply::Ok(serde_json::json!({
                "workspace_id": workspace, "revision": 12, "sessions": [], "overlaps": {}
            })))
        });
        port.start_overview(workspace, request_id, worker, fetch);
        assert!(result.try_recv().is_err());
        for target in [workspace, WorkspaceId::new()] {
            let (sink, events) = Completions::channel();
            let next = RequestId::new();
            port.load_session_overview(target, next, sink);
            assert_eq!(
                events.try_recv().unwrap(),
                AppEvent::Backend(BackendEvent::SessionOverviewFinished {
                    workspace: target,
                    request_id: next,
                    report: None,
                })
            );
        }
        release.send(()).unwrap();
        let response = result.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(response, AppEvent::Backend(BackendEvent::SessionOverviewFinished {
            workspace: ws, request_id: id, report: Some(_),
        }) if ws == workspace && id == request_id)
        );
        port.overview_worker.take().unwrap().join().unwrap();

        let retry = RequestId::new();
        let (sink, events) = Completions::channel();
        port.start_overview(
            workspace,
            retry,
            sink,
            Box::new(|_, _, _| Err(ClientError::Unavailable("offline".into()))),
        );
        port.overview_worker.take().unwrap().join().unwrap();
        assert_eq!(
            events.try_recv().unwrap(),
            AppEvent::Backend(BackendEvent::SessionOverviewFinished {
                workspace,
                request_id: retry,
                report: None,
            })
        );
    }

    #[test]
    fn session_command_wire_and_message_formatters_cover_keep_alive_sleep_and_cache() {
        use usagi_core::domain::github_source::{GitHubSourceKind, GitHubSourceRef};
        use usagi_core::infrastructure::ipc::SessionAction;
        use usagi_tui::usecase::overview::SessionCommand;

        let pr = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "#42").unwrap();
        assert_eq!(
            super::build_session_command_wire(SessionCommand::Create {
                name: "demo".into(),
                role_id: None,
                base_ref: Some("refs/heads/main".into()),
                github_source: Some(pr),
            })
            .unwrap(),
            (
                SessionAction::Create,
                serde_json::json!({
                    "role": null,
                    "name": "demo",
                    "base_ref": "refs/heads/main",
                    "pr": "42",
                })
            )
        );
        assert_eq!(
            super::build_session_command_wire(SessionCommand::Create {
                name: String::new(),
                role_id: None,
                base_ref: None,
                github_source: None,
            })
            .unwrap()
            .1,
            serde_json::json!({"role": null})
        );
        assert_eq!(
            super::build_session_command_wire(SessionCommand::List).unwrap(),
            (SessionAction::List, serde_json::json!({}))
        );
        assert!(super::build_session_command_wire(SessionCommand::Overview).is_err());
        assert!(
            super::build_session_command_wire(SessionCommand::Resume { name: "a".into() }).is_err()
        );
        assert_eq!(
            super::build_session_command_wire(SessionCommand::Sleep { name: "a".into() }).unwrap(),
            (SessionAction::Sleep, serde_json::json!({"name": "a"}))
        );
        assert_eq!(
            super::build_session_command_wire(SessionCommand::SleepAll).unwrap(),
            (SessionAction::Sleep, serde_json::json!({"all": true}))
        );
        assert_eq!(
            super::build_session_command_wire(SessionCommand::KeepAlive {
                name: "a".into(),
                keep_alive: true,
            })
            .unwrap(),
            (
                SessionAction::KeepAlive,
                serde_json::json!({"name": "a", "keep_alive": true})
            )
        );
        assert_eq!(
            super::build_session_command_wire(SessionCommand::Cache {
                apply: true,
                status: false,
            })
            .unwrap(),
            (
                SessionAction::Cache,
                serde_json::json!({"apply": true, "status": false})
            )
        );
        assert!(
            super::build_session_command_wire(SessionCommand::SelectRemove { force: false })
                .is_err()
        );
        assert!(super::build_session_command_wire(SessionCommand::Cleanup).is_err());
        assert_eq!(
            super::build_session_command_wire(SessionCommand::Remove {
                name: "a".into(),
                force: false,
                force_delete_branch: false,
                purge_orphan: false,
            })
            .unwrap()
            .0,
            SessionAction::Remove
        );
    }

    #[test]
    fn format_session_command_message_and_cache_notice_cover_all_states() {
        use usagi_core::infrastructure::ipc::SessionAction;

        assert_eq!(
            super::format_session_command_message(
                SessionAction::KeepAlive,
                "op",
                1,
                &serde_json::json!({"keep_alive_session": "alpha", "keep_alive": true}),
            ),
            "Keep-alive enabled for alpha"
        );
        assert_eq!(
            super::format_session_command_message(
                SessionAction::KeepAlive,
                "op",
                1,
                &serde_json::json!({"keep_alive": false}),
            ),
            "Keep-alive disabled for session"
        );
        assert_eq!(
            super::format_session_command_message(
                SessionAction::Sleep,
                "op",
                1,
                &serde_json::json!({"slept": 0}),
            ),
            "No idle Agents to sleep"
        );
        assert_eq!(
            super::format_session_command_message(
                SessionAction::Sleep,
                "op",
                1,
                &serde_json::json!({"slept": 2}),
            ),
            "Slept 2 idle Agent(s)"
        );
        assert_eq!(
            super::format_session_command_message(
                SessionAction::Sleep,
                "op",
                1,
                &serde_json::json!({"all": true, "slept": 3, "skipped_sessions": 0}),
            ),
            "Slept 3 idle Agent(s)"
        );
        assert_eq!(
            super::format_session_command_message(
                SessionAction::Sleep,
                "op",
                1,
                &serde_json::json!({"all": true, "slept": 1, "skipped_sessions": 2}),
            ),
            "Slept 1 idle Agent(s) (2 session(s) skipped)"
        );
        assert_eq!(
            super::format_session_command_message(
                SessionAction::Create,
                "op-1",
                7,
                &serde_json::json!({}),
            ),
            "completed operation op-1 (revision 7)"
        );
        assert_eq!(
            super::format_session_command_message(
                SessionAction::Cache,
                "op",
                0,
                &serde_json::json!({"state": "idle"}),
            ),
            "Session cache: idle"
        );
    }

    #[test]
    fn format_session_cache_notice_covers_all_job_states() {
        assert_eq!(
            super::format_session_cache_notice(
                &serde_json::json!({"state": "queued", "apply": true})
            ),
            "Session cache (apply) queued; run `session cache --status`"
        );
        assert_eq!(
            super::format_session_cache_notice(
                &serde_json::json!({"state": "running", "apply": false})
            ),
            "Session cache (dry-run) running"
        );
        assert_eq!(
            super::format_session_cache_notice(
                &serde_json::json!({"state": "failed", "error": "bad\nline"})
            ),
            "Session cache failed: bad\u{fffd}line"
        );
        assert_eq!(
            super::format_session_cache_notice(&serde_json::json!({"state": "failed"})),
            "Session cache failed"
        );
        assert_eq!(
            super::format_session_cache_notice(&serde_json::json!({
                "state": "completed",
                "apply": true,
                "result": {"mode": "apply", "removed": 2, "removed_bytes": 4096, "deferred": 1}
            })),
            "Session cache applied: 2 removed (4096 bytes, 1 deferred)"
        );
        assert_eq!(
            super::format_session_cache_notice(&serde_json::json!({
                "state": "completed",
                "result": {"mode": "dry_run", "enabled": false}
            })),
            "Session cache dry-run: disabled (configure paths in Workspace Config)"
        );
        assert_eq!(
            super::format_session_cache_notice(&serde_json::json!({
                "state": "completed",
                "result": {"mode": "dry_run", "enabled": true, "candidates": [{}, {}], "total_bytes": 512}
            })),
            "Session cache dry-run: 2 candidate(s), 512 bytes"
        );
        assert_eq!(
            super::format_session_cache_notice(&serde_json::json!({
                "state": "completed",
                "result": {"mode": "unknown"}
            })),
            "Session cache (dry-run) completed"
        );
        assert_eq!(
            super::format_session_cache_notice(&serde_json::json!({"state": "completed"})),
            "Session cache (dry-run) completed"
        );
        assert_eq!(
            super::format_session_cache_notice(&serde_json::json!({})),
            "Session cache command completed"
        );
    }

    #[test]
    fn persistent_settings_port_reads_and_saves_cache_cleanup() {
        use usagi_core::domain::session_cache::SessionCachePolicy;
        use usagi_core::usecase::settings::SettingsPort as _;

        let data_dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut port = super::PersistentSettingsPort {
            storage: super::Storage::new(data_dir.path()),
            workspace: None,
        };
        assert!(port.read_workspace_cache_cleanup().is_err());
        assert!(
            port.save_workspace_cache_cleanup(&SessionCachePolicy::default())
                .is_err()
        );

        port.select_workspace(workspace.path()).unwrap();
        assert_eq!(
            port.read_workspace_cache_cleanup().unwrap(),
            SessionCachePolicy::default()
        );
        let policy = SessionCachePolicy {
            paths: vec!["target".into()],
            max_age_hours: Some(24),
            max_bytes: Some(1024),
        };
        port.save_workspace_cache_cleanup(&policy).unwrap();
        assert_eq!(port.read_workspace_cache_cleanup().unwrap(), policy);
    }

    #[test]
    fn lifecycle_snapshot_extracts_keep_alive_session_ids() {
        let mut kept = ManagedSession::adopt_available("alpha".into(), chrono::Utc::now());
        kept.keep_alive = true;
        let kept_id = kept.session_id;
        let normal = ManagedSession::adopt_available("beta".into(), chrono::Utc::now());
        let snapshot = super::LifecycleSnapshot {
            workspace_id: WorkspaceId::new(),
            root_worktree_id: usagi_core::domain::id::WorktreeId::new(),
            revision: 1,
            sessions: vec![kept, normal],
            agent_resumes: BTreeMap::new(),
            session_roles: BTreeMap::new(),
            root_agent_phase: None,
        };
        assert_eq!(
            snapshot.session_keep_alives(),
            std::collections::BTreeSet::from([kept_id])
        );
    }

    #[test]
    fn configured_agent_models_reads_workspace_config_and_drops_default() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".usagi")).unwrap();
        std::fs::write(
            dir.path().join(".usagi/config.toml"),
            "[agents.claude]\nmodels = [\"default\", \"claude-opus-4-6\"]\n[agents.codex]\nmodels = [\"gpt-5.4\"]\n",
        )
        .unwrap();
        let configured = super::load_configured_agent_models(dir.path());
        assert_eq!(
            configured.models_for(usagi_core::domain::settings::DefaultModel::Claude),
            &[usagi_core::domain::agent::ModelSelector::new("claude-opus-4-6").unwrap()]
        );
        assert_eq!(
            configured.models_for(usagi_core::domain::settings::DefaultModel::OpenAi),
            &[usagi_core::domain::agent::ModelSelector::new("gpt-5.4").unwrap()]
        );
        assert_eq!(
            configured.models_for(usagi_core::domain::settings::DefaultModel::Agy),
            &[] as &[usagi_core::domain::agent::ModelSelector]
        );
    }

    #[test]
    fn sidebar_git_worker_reuses_thread_drains_observations_and_cancels_on_drop() {
        use std::path::PathBuf;
        use usagi_tui::usecase::application::metrics::ArtifactCount;

        let s1 = SessionId::new();
        let s2 = SessionId::new();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_calls = Arc::clone(&calls);

        let mut worker = super::SidebarGitWorker::spawn_with(Box::new(move |id, _path| {
            let n = worker_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 1 {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            super::SessionSidebarObservation {
                session: id,
                git_diff: None,
                artifact_count: ArtifactCount::Ready(n),
            }
        }));

        // Empty session list and initial empty drain are no-ops.
        assert!(!worker.request_if_idle(&[]));
        assert!(worker.drain().is_empty());

        // Single-session batch completes and clears in_flight.
        assert!(worker.request_if_idle(&[(s1, PathBuf::from("/tmp/a"))]));
        // Duplicate request while in flight is suppressed.
        assert!(!worker.request_if_idle(&[(s1, PathBuf::from("/tmp/a"))]));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut observed = Vec::new();
        while worker.in_flight {
            observed.extend(worker.drain());
            if worker.in_flight {
                assert!(Instant::now() < deadline, "sidebar worker did not finish");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].session, s1);
        assert_eq!(observed[0].artifact_count, ArtifactCount::Ready(0));

        // Second batch blocks on first session; dropping the worker sets cancelled so
        // the second session in the batch is skipped promptly via `worker_cancelled`.
        assert!(
            worker
                .request_if_idle(&[(s1, PathBuf::from("/tmp/a")), (s2, PathBuf::from("/tmp/b")),])
        );
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker entered batch");
        let drop_cancelled = Arc::clone(&worker.cancelled);
        let releaser = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !drop_cancelled.load(std::sync::atomic::Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "drop did not signal cancellation"
                );
                std::thread::yield_now();
            }
            let _ = release_tx.send(());
        });
        drop(worker);
        releaser.join().unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn load_screen_graph_data_handles_welcome_and_config_starts() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path());
        let welcome = load_screen_graph_data(&storage, Start::Welcome).unwrap();
        assert_eq!(welcome.available.len(), 0);
        assert_eq!(welcome.missing.len(), 0);

        let config = load_screen_graph_data(&storage, Start::Config).unwrap();
        assert_eq!(config.available.len(), 0);

        // Corrupt workspaces file makes Welcome fail while Config falls back to defaults.
        std::fs::write(dir.path().join("workspaces.json"), "not-json").unwrap();
        assert!(load_screen_graph_data(&storage, Start::Welcome).is_err());
        let config_fallback = load_screen_graph_data(&storage, Start::Config).unwrap();
        assert_eq!(config_fallback.available.len(), 0);
    }
}
