//! Controller-driven Home runtime for the real terminal.
//!
//! `WorkspaceRuntime` owns the controller [`AppState`] and the target-scoped
//! [`PaneRegistry`], and is the single source of Home row state, live-pane
//! availability, and the `render_home` frame. It reuses the pure reducers
//! (`controller::update`, `pane::reduce_registry`, `pane::route_tab_command`)
//! so the real-terminal frame loop can delegate state, input, and rendering to
//! it instead of the legacy `Workspace` view.
//!
//! The shell (frame loop) keeps ownership of daemon IO: it launches panes,
//! polls terminals, and executes the returned [`Effect`]s, feeding the results
//! back through the pane-lifecycle methods here. This keeps the runtime pure and
//! unit-testable while the live-terminal machinery stays in the composition
//! shell.

mod palette;

use std::collections::{BTreeMap, BTreeSet};

use usagi_core::domain::agent::{AgentInventory, AgentResumeRelation};
use usagi_core::domain::id::{
    AgentContinuationRef, AgentRuntimeId, OperationId, SessionId, TerminalContinuationRef,
    TerminalRef, WorkspaceId,
};
use usagi_core::domain::restore_plan::WorkspaceRestorePlan;
use usagi_core::domain::settings::{AvailableModels, DefaultModel, ModalSelectionMode};
use usagi_core::domain::terminal_launch::ScreenCheckpointRef;
use usagi_core::infrastructure::ipc::{BuildIdentity, DaemonMetrics, HistorySnapshotReply};

/// Daemon capacity refusal and the action-oriented copy shown in Closeup.
/// The daemon owns the resource fact; the TUI owns the recovery vocabulary.
const AGENT_CAPACITY_EXHAUSTED: &str = "daemon agent runtime capacity is exhausted";
const AGENT_CAPACITY_RECOVERY: &str = "Agent slots full; exit one with Ctrl-D, retry";

use crate::presentation::views::closeup_modal::CloseupModal;
use crate::presentation::views::director_drawer::DirectorDrawerProjection;
use crate::presentation::views::overview_modal::OverviewModal;
use crate::presentation::views::root_terminal_drawer::{
    RootTerminalDrawerProjection, RootTerminalTabProjection,
};
use crate::presentation::views::workspace::{
    HomeProjection, ProjectedSession, TerminalViewProjection, render_home,
};
use crate::usecase::application::Key;
use crate::usecase::application::controller::{
    AppEvent, AppKey, AppState, DirectorNew, DirectorRoute, Effect, HomeMode, Overlay, Route,
    Selection, TabDirection, Target, WorkspaceDrawerFocus, update,
};
use crate::usecase::application::interrupted_tab::{
    InterruptedScreenHistory, InterruptedTab, InterruptedTerminalResumeCommand,
    InterruptedTerminalTab, ResumeCommand, ResumeRejection, ResumeReplacement, accept_replacement,
    decode_history_screen, extract_screen_checkpoints, project_interrupted_terminals,
    resume_command, resume_terminal_command,
};
use crate::usecase::application::metrics::GitDiff;
use crate::usecase::application::pane::{
    InterruptedPane, InterruptedTerminalPane, LivePane, PaneEvent, PaneInputOwner, PaneKind,
    PaneRegistry, PaneRegistryEffect, PaneRegistryEvent, PaneSelection, PaneState, PaneTab,
    PaneTabCommand, TabSelection, reduce_registry, route_tab_command,
};

use super::app_event_from_key;

/// The daemon transport work the shell owes a closed pane tab. A live tab must
/// have its client subscription detached; a still-pending launch must be dropped
/// before it spawns a detached daemon terminal behind the vanished placeholder.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloseOutcome {
    /// The live terminal whose client subscription the shell must release.
    pub detach: Option<TerminalRef>,
    /// The pending launch the shell must cancel before it reaches the daemon.
    pub cancel: Option<OperationId>,
}

/// Destructive confirmation opened when the user activates an interrupted
/// conversation that has no trustworthy exact resume target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedRemovalConfirmation {
    target: Target,
    tab: InterruptedTab,
    confirm_selected: bool,
}

impl InterruptedRemovalConfirmation {
    #[must_use]
    pub const fn target(&self) -> Target {
        self.target
    }

    #[must_use]
    pub const fn tab(&self) -> &InterruptedTab {
        &self.tab
    }

    #[must_use]
    pub const fn is_confirm_selected(&self) -> bool {
        self.confirm_selected
    }
}

/// One target's ordered live panes from a completed restore job, plus the
/// interrupted Agent conversations projected for the same target (#510).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRestoreTarget {
    pub target: Target,
    pub panes: Vec<LivePane>,
    pub selected: Option<TerminalRef>,
    /// Saved interrupted selection for this target. It is applied only after
    /// the interrupted inventory has been restored, and never starts resume.
    pub selected_interrupted: Option<AgentContinuationRef>,
    /// Interrupted conversations of this target, in display order. They stay
    /// inert during restore; explicit selection activates resume or removal.
    pub interrupted: Vec<InterruptedTab>,
}

/// Home runtime backed by the controller reducer and pane registry.
pub struct WorkspaceRuntime {
    state: AppState,
    panes: PaneRegistry,
    /// Persisted input state for the Overview (`:`) command palette. Present only
    /// while the controller's [`Overlay::Overview`] is open, so its caret,
    /// filter, and history survive across frames instead of being rebuilt.
    overview_modal: Option<OverviewModal>,
    /// Persisted input state for the Closeup action modal. Present only while the
    /// controller's [`Overlay::Closeup`] is open.
    closeup_modal: Option<CloseupModal>,
    /// Frontmost prompt for an explicitly selected interrupted conversation
    /// that cannot be resumed. It owns input until the user keeps or removes
    /// the exact lineage.
    interrupted_removal_confirmation: Option<InterruptedRemovalConfirmation>,
    modal_selection_mode: ModalSelectionMode,
    /// User-interaction count captured when each pane launch was requested. A
    /// completion may focus its tab only while the count is unchanged, mirroring
    /// the controller's create-session gate
    /// ([`AppState::interaction_count`]/[`PendingOperation::interaction_at_accept`]).
    /// The entry is dropped when the launch completes, fails, or is cancelled.
    pane_focus_at_request: BTreeMap<OperationId, u64>,
    director_projection: DirectorDrawerProjection,
    director_header_status: crate::presentation::views::workspace::DirectorHeaderStatus,
    director_organization_cursor: (Option<TabSelection>, usize),
    root_agent_selection: Option<TabSelection>,
    root_terminal_selection: Option<TabSelection>,
    material_revision: u64,
    material_size: Option<(u16, u16)>,
    /// The build of this client process, resolved by the composition root. The
    /// Daemon modal compares it with the build the daemon reports; `None` shows
    /// the daemon's build without a comparison.
    client_build: Option<BuildIdentity>,
    /// Committed screen checkpoint pointers reported by the daemon's restore plan.
    screen_checkpoints: BTreeMap<TerminalRef, ScreenCheckpointRef>,
    /// Verified read-only last screens decoded from `HistorySnapshot`.
    interrupted_history: BTreeMap<TerminalRef, InterruptedScreenHistory>,
    /// Interrupted terminals whose read-only snapshot has already been requested.
    interrupted_history_requested: BTreeSet<TerminalRef>,
}

impl WorkspaceRuntime {
    /// Start a Home runtime for `workspace` with the daemon-authoritative
    /// `sessions`. The first managed session is active when present; an empty
    /// snapshot has no active pane target and never falls back to workspace root.
    #[must_use]
    pub fn new(workspace: usagi_core::domain::id::WorkspaceId, sessions: Vec<SessionId>) -> Self {
        Self::with_selection_mode(workspace, sessions, ModalSelectionMode::Action)
    }

    /// Start a Home runtime using the effective settings resolved for this
    /// workspace entry.
    #[must_use]
    pub fn with_selection_mode(
        workspace: usagi_core::domain::id::WorkspaceId,
        sessions: Vec<SessionId>,
        modal_selection_mode: ModalSelectionMode,
    ) -> Self {
        let state = AppState::home(workspace, sessions);
        let panes = PaneRegistry::new(state.active().map(Target::Session));
        Self {
            state,
            panes,
            overview_modal: None,
            closeup_modal: None,
            interrupted_removal_confirmation: None,
            modal_selection_mode,
            pane_focus_at_request: BTreeMap::new(),
            director_projection: DirectorDrawerProjection::default(),
            director_header_status:
                crate::presentation::views::workspace::DirectorHeaderStatus::default(),
            director_organization_cursor: (None, 0),
            root_agent_selection: None,
            root_terminal_selection: None,
            material_revision: 0,
            material_size: None,
            client_build: None,
            screen_checkpoints: BTreeMap::new(),
            interrupted_history: BTreeMap::new(),
            interrupted_history_requested: BTreeSet::new(),
        }
    }

    /// The Overview command palette's persisted input state, if its overlay is
    /// open. The shell renders it instead of rebuilding an empty palette.
    #[must_use]
    pub const fn overview_modal(&self) -> Option<&OverviewModal> {
        self.overview_modal.as_ref()
    }

    /// The Closeup action modal's persisted input state, if its overlay is open.
    #[must_use]
    pub const fn closeup_modal(&self) -> Option<&CloseupModal> {
        self.closeup_modal.as_ref()
    }

    /// The unresumable-history removal prompt, when it owns workspace input.
    #[must_use]
    pub const fn interrupted_removal_confirmation(
        &self,
    ) -> Option<&InterruptedRemovalConfirmation> {
        self.interrupted_removal_confirmation.as_ref()
    }

    /// Open the removal prompt for the currently selected interrupted tab only
    /// when the daemon supplied no trustworthy exact resume target.
    pub fn open_interrupted_removal_confirmation(&mut self) -> bool {
        let Some(target) = self.panes.active() else {
            return false;
        };
        let Some(tab) = self
            .focused_interrupted()
            .filter(|tab| !tab.resumable())
            .cloned()
        else {
            return false;
        };
        self.interrupted_removal_confirmation = Some(InterruptedRemovalConfirmation {
            target,
            tab,
            // Enter must be non-destructive until the user deliberately moves
            // focus to Remove (or uses the explicit `y` shortcut).
            confirm_selected: false,
        });
        self.material_revision = self.material_revision.saturating_add(1);
        true
    }

    /// Move focus between Remove and Keep in the frontmost prompt.
    pub fn toggle_interrupted_removal_choice(&mut self) {
        let Some(confirmation) = self.interrupted_removal_confirmation.as_mut() else {
            return;
        };
        confirmation.confirm_selected = !confirmation.confirm_selected;
        self.material_revision = self.material_revision.saturating_add(1);
    }

    /// Close the prompt and return its exact frozen lineage to the presentation
    /// shell, which durably commits the dismissal before removing the tab.
    pub fn take_interrupted_removal_confirmation(
        &mut self,
    ) -> Option<InterruptedRemovalConfirmation> {
        let confirmation = self.interrupted_removal_confirmation.take();
        if confirmation.is_some() {
            self.material_revision = self.material_revision.saturating_add(1);
        }
        confirmation
    }

    /// The controller state driving Home rows, overlays, and markers.
    #[must_use]
    pub const fn state(&self) -> &AppState {
        &self.state
    }

    /// The active target's pane state, for `HomeProjection::with_pane`.
    #[must_use]
    pub fn active_pane(&self) -> &PaneState {
        self.panes.active_pane()
    }

    /// The managed-session pane projected behind the root drawer.
    ///
    /// Drawer foreground handoff changes the registry's active entry to
    /// `Target::Root`, but it must never make that root entry the Closeup
    /// background material.
    #[must_use]
    pub fn managed_pane(&self) -> &PaneState {
        self.state
            .active()
            .and_then(|session| self.panes.pane(Target::Session(session)))
            .unwrap_or_else(|| self.panes.inactive_pane())
    }

    /// The pane registry, for callers that need per-target tab state.
    #[must_use]
    pub const fn panes(&self) -> &PaneRegistry {
        &self.panes
    }

    /// The session the right pane previews, when it is not the command target.
    ///
    /// Switch owns sidebar navigation, so its right pane follows the row under
    /// the cursor instead of the target Closeup last operated on: moving the
    /// cursor is how the user looks at another session. This stays true while
    /// Director is open because the drawer is a foreground surface and must not
    /// replace the selected session shown behind it. `None` keeps the managed
    /// command target's pane for Closeup and the `+ new session` action row.
    fn preview_session(&self) -> Option<SessionId> {
        if !matches!(self.state.route(), Route::Home(HomeMode::Switch)) {
            return None;
        }
        match self.state.selected() {
            Selection::Target(Target::Session(session)) => Some(session),
            Selection::Idle | Selection::Target(Target::Root(_)) | Selection::NewSession => None,
        }
    }

    /// The pane state the right pane draws this frame.
    ///
    /// Closeup draws the managed target it operates on; Switch draws the hovered
    /// session's pane. A hovered session the registry has never opened has no
    /// entry, so it draws the same inert empty pane as an unopened target.
    #[must_use]
    pub fn preview_pane(&self) -> &PaneState {
        match self.preview_session() {
            Some(session) => self
                .panes
                .pane(Target::Session(session))
                .unwrap_or_else(|| self.panes.inactive_pane()),
            None => self.managed_pane(),
        }
    }

    /// The live terminal the right pane draws and the shell keeps attached.
    ///
    /// This is [`Self::focused_terminal`] except while Switch previews another
    /// session, where it is that session's selected live tab. Live PTY input
    /// stays on [`Self::focused_terminal`]: Switch never routes keystrokes into
    /// a terminal ([`Self::wants_live_input`]), so the preview only moves which
    /// terminal the shell attaches to for output.
    #[must_use]
    pub fn preview_terminal(&self) -> Option<TerminalRef> {
        // The focused workspace drawer remains the foreground terminal even
        // though the dimmed managed pane behind it follows the sidebar cursor.
        if self.state.workspace_drawer_open() {
            return self.focused_terminal();
        }
        let Some(session) = self.preview_session() else {
            return self.focused_terminal();
        };
        match self.panes.pane(Target::Session(session))?.selected() {
            PaneSelection::Tab(TabSelection::Live(terminal)) => Some(terminal.clone()),
            PaneSelection::Tab(
                TabSelection::Pending(_)
                | TabSelection::Ready(_)
                | TabSelection::Interrupted(_)
                | TabSelection::InterruptedTerminal(_),
            )
            | PaneSelection::Target(_)
            | PaneSelection::None => None,
        }
    }

    /// The selected managed-session terminal drawn behind either workspace
    /// drawer. It remains attached for live output but read-only while a root
    /// surface owns foreground input.
    #[must_use]
    pub fn workspace_drawer_background_terminal(&self) -> Option<TerminalRef> {
        if !self.state.workspace_drawer_open() {
            return None;
        }
        match self.preview_pane().selected() {
            PaneSelection::Tab(TabSelection::Live(terminal)) => Some(terminal.clone()),
            PaneSelection::Tab(
                TabSelection::Pending(_)
                | TabSelection::Ready(_)
                | TabSelection::Interrupted(_)
                | TabSelection::InterruptedTerminal(_),
            )
            | PaneSelection::Target(_)
            | PaneSelection::None => None,
        }
    }

    /// Selected live root Agent shown by Director, whether or not Director is
    /// the frontmost of the two concurrently open workspace drawers.
    #[must_use]
    pub fn director_terminal(&self) -> Option<TerminalRef> {
        self.state
            .director_drawer_open()
            .then(|| self.root_surface_terminal(PaneKind::Agent))
            .flatten()
    }

    /// Stable root Agent selection projected in Director's conversation strip.
    #[must_use]
    pub fn director_selection(&self) -> Option<TabSelection> {
        self.state
            .director_drawer_open()
            .then(|| self.root_surface_selection(PaneKind::Agent))
            .flatten()
    }

    /// Selected live root generic terminal shown by the bottom drawer, whether
    /// or not that drawer currently owns input.
    #[must_use]
    pub fn root_terminal(&self) -> Option<TerminalRef> {
        self.state
            .root_terminal_drawer_open()
            .then(|| self.root_surface_terminal(PaneKind::Terminal))
            .flatten()
    }

    /// Bypass runtime admission in tests so presentation tests can prove their
    /// independent Agent-only filter against an impossible registry state.
    #[cfg(test)]
    pub(crate) fn inject_pane_event_for_test(&mut self, target: Target, event: PaneEvent) {
        let _ = reduce_registry(&mut self.panes, PaneRegistryEvent::Pane { target, event });
        self.sync_live_pane();
    }

    /// Apply a newly saved workspace setting to future Overview / Closeup
    /// palettes without rebuilding the workspace runtime or its live panes.
    pub fn set_modal_selection_mode(&mut self, mode: ModalSelectionMode) {
        self.modal_selection_mode = mode;
    }

    /// Record this client's build for the Daemon modal's comparison.
    pub fn set_client_build(&mut self, build: Option<BuildIdentity>) {
        self.client_build = build;
    }

    /// This client's build, when the composition root resolved one.
    #[must_use]
    pub const fn client_build(&self) -> Option<&BuildIdentity> {
        self.client_build.as_ref()
    }

    pub fn set_pr_auto_open(&mut self, mode: usagi_core::domain::settings::PrAutoOpen) {
        self.state.set_pr_auto_open(mode);
    }

    /// Apply the observed Agent CLI availability and the configured default
    /// provider. An open Closeup modal is re-projected so its `agent -m` picker
    /// and completion follow a newly saved setting immediately.
    pub fn set_agent_models(&mut self, available: AvailableModels, default: DefaultModel) {
        self.state.set_agent_models(available, default);
        if let Some(modal) = self.closeup_modal.take() {
            self.closeup_modal = Some(
                modal
                    .with_agent_models(available, default)
                    .with_configured_agent_models(self.state.configured_agent_models().clone()),
            );
        }
    }

    /// Apply workspace-configured provider models loaded from `.usagi/config.toml`.
    pub fn set_configured_agent_models(
        &mut self,
        configured: crate::usecase::agent_command::ConfiguredAgentModels,
    ) {
        self.state.set_configured_agent_models(configured.clone());
        if let Some(modal) = self.closeup_modal.take() {
            self.closeup_modal = Some(modal.with_configured_agent_models(configured));
        }
    }

    /// Capture both fences carried by an off-thread restore dispatch.
    #[must_use]
    pub const fn restore_fence(&self) -> (u64, u64) {
        (self.state.interaction_count(), self.panes.revision())
    }

    /// Replace presentation-only material for the open root Agent drawer.
    pub fn set_director_projection(&mut self, projection: DirectorDrawerProjection) {
        if self.state.director_drawer_open() {
            let selection = self.director_selection();
            let cursor = self
                .director_organization_cursor()
                .min(projection.organization.len().saturating_sub(1));
            self.director_organization_cursor = (selection, cursor);
        }
        self.director_projection = projection;
    }

    #[must_use]
    pub const fn director_projection(&self) -> &DirectorDrawerProjection {
        &self.director_projection
    }

    /// Replace presentation-only activity/attention counts for the Home header
    /// `[ ♛ Director ]` button.
    pub const fn set_director_header_status(
        &mut self,
        status: crate::presentation::views::workspace::DirectorHeaderStatus,
    ) {
        self.director_header_status = status;
    }

    #[must_use]
    pub const fn director_header_status(
        &self,
    ) -> crate::presentation::views::workspace::DirectorHeaderStatus {
        self.director_header_status
    }

    /// The organization viewport follows an anchor belonging to one exact
    /// conversation; changing conversations starts its tree at the top.
    #[must_use]
    pub fn director_organization_cursor(&self) -> usize {
        if self.director_organization_cursor.0 == self.director_selection() {
            self.director_organization_cursor.1
        } else {
            0
        }
    }

    pub fn scroll_director_organization(&mut self, down: bool, rows: usize) {
        let last = self
            .director_projection
            .organization
            .len()
            .saturating_sub(1);
        let current = self.director_organization_cursor().min(last);
        let next = if down {
            current.saturating_add(rows).min(last)
        } else {
            current.saturating_sub(rows)
        };
        self.director_organization_cursor = (self.director_selection(), next);
        self.material_revision = self.material_revision.saturating_add(1);
    }

    /// Cache fence for controller/modal projection inputs. Pane state has its
    /// own registry revision and is intentionally returned separately.
    #[must_use]
    pub const fn material_key(&self) -> (u64, u64) {
        (self.material_revision, self.panes.revision())
    }

    /// Apply one completed inventory projection. Only a result matching both
    /// dispatch fences may change the registry. A late result is rejected in
    /// full so it cannot append a tab or overwrite later UI intent.
    #[must_use]
    pub fn restore_snapshot(
        &mut self,
        dispatched_interaction: u64,
        dispatched_registry_revision: u64,
        targets: Vec<PaneRestoreTarget>,
    ) -> bool {
        self.apply_restore_snapshot(
            dispatched_interaction,
            dispatched_registry_revision,
            targets,
            true,
        )
    }

    /// Append inventory panes under the same interaction/revision fence while
    /// preserving every existing tab, order, and selection. This conservative
    /// path is used only when Agent intent persistence failed: generic panes
    /// remain available without treating uncommitted Agent inventory as UI
    /// intent or destructively applying a partial projection.
    #[must_use]
    pub fn append_restore_snapshot(
        &mut self,
        dispatched_interaction: u64,
        dispatched_registry_revision: u64,
        targets: Vec<PaneRestoreTarget>,
    ) -> bool {
        self.apply_restore_snapshot(
            dispatched_interaction,
            dispatched_registry_revision,
            targets,
            false,
        )
    }

    fn apply_restore_snapshot(
        &mut self,
        dispatched_interaction: u64,
        dispatched_registry_revision: u64,
        targets: Vec<PaneRestoreTarget>,
        replace_order: bool,
    ) -> bool {
        if self.restore_fence() != (dispatched_interaction, dispatched_registry_revision) {
            return false;
        }
        for target in targets {
            let entry = target.target;
            let previous_selection = self.panes.pane(entry).and_then(|pane| {
                if let PaneSelection::Tab(selection) = pane.selected() {
                    Some(selection.clone())
                } else {
                    None
                }
            });
            let root = matches!(entry, Target::Root(_));
            let panes = if root {
                target
                    .panes
                    .into_iter()
                    .filter(|pane| matches!(pane.kind, PaneKind::Agent | PaneKind::Terminal))
                    .collect()
            } else {
                target.panes
            };
            let _ = reduce_registry(
                &mut self.panes,
                PaneRegistryEvent::Pane {
                    target: entry,
                    event: PaneEvent::RestoreBatch {
                        panes,
                        selected: target.selected,
                        replace_order,
                    },
                },
            );
            // The interrupted projection is authoritative for history
            // membership, so it is merged only on the authoritative path and
            // after live membership: a history tab then keeps its slot behind
            // this target's live tabs. The append-only path preserves every
            // existing tab instead, since its observation could not be trusted
            // as display intent.
            if replace_order {
                let _ = reduce_registry(
                    &mut self.panes,
                    PaneRegistryEvent::Pane {
                        target: entry,
                        event: PaneEvent::RestoreInterrupted {
                            tabs: target.interrupted,
                        },
                    },
                );
                if let Some(continuation) = target.selected_interrupted
                    && self.panes.pane(entry).is_some_and(|pane| {
                        pane.tabs().iter().any(|tab| {
                            matches!(
                                tab,
                                PaneTab::Interrupted(interrupted)
                                    if interrupted.tab.continuation == continuation
                            )
                        })
                    })
                {
                    let _ = reduce_registry(
                        &mut self.panes,
                        PaneRegistryEvent::Pane {
                            target: entry,
                            event: PaneEvent::Select(PaneSelection::Tab(
                                TabSelection::Interrupted(continuation),
                            )),
                        },
                    );
                }
            }
            // Repeated inventory observation must not replace a current tab
            // selection with the saved selection or an inventory fallback.
            // Check after both live and interrupted membership reconcile so a
            // removed tab still gets their normal fallback. This also preserves
            // Pending / Ready selections, which inventory cannot describe.
            if let Some(selection) = previous_selection
                && self
                    .panes
                    .pane(entry)
                    .is_some_and(|pane| pane.tabs().iter().any(|tab| tab.selection() == selection))
            {
                let _ = reduce_registry(
                    &mut self.panes,
                    PaneRegistryEvent::Pane {
                        target: entry,
                        event: PaneEvent::Select(PaneSelection::Tab(selection)),
                    },
                );
            }
        }
        self.sync_live_pane();
        true
    }

    /// Translate a terminal [`Key`] into Home input and return the effects the
    /// shell must dispatch. Passthrough/pointer keys yield no effects; the shell
    /// gates live passthrough via [`WorkspaceRuntime::wants_live_input`] before
    /// calling this.
    #[must_use]
    pub fn handle_key(&mut self, key: Key) -> Vec<Effect> {
        // The Overview / Closeup overlays own keyboard input while open: their
        // persisted modal edits its own caret and selection, and the sidebar
        // reducer never sees the key. This is the symmetry the other overlays
        // already have, and it is why an open palette can no longer move the
        // hidden Home cursor.
        if self.state.overlay() == Some(Overlay::Overview) && self.overview_modal.is_some() {
            return self.handle_overview_key(key);
        }
        if self.state.overlay() == Some(Overlay::Closeup) && self.closeup_modal.is_some() {
            return self.handle_closeup_key(key);
        }
        // With no existing modal in front, the drawer owns every Home input.
        // Its local New surface accepts provider selection; everything else is consumed without
        // reaching sidebar, pane, or globals.
        if self.state.workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Director) {
            return match (self.state.director_new(), key) {
                (DirectorNew::Choosing(_) | DirectorNew::Empty, Key::Up) => {
                    self.apply_event(AppEvent::Key(AppKey::Up))
                }
                (DirectorNew::Choosing(_) | DirectorNew::Empty, Key::Down) => {
                    self.apply_event(AppEvent::Key(AppKey::Down))
                }
                (DirectorNew::Choosing(_) | DirectorNew::Empty, Key::Enter) => {
                    self.apply_event(AppEvent::Key(AppKey::Enter))
                }
                (DirectorNew::Choosing(_) | DirectorNew::Empty, Key::Quit) => {
                    self.apply_event(AppEvent::Key(AppKey::CtrlC))
                }
                (_, Key::Live(crate::usecase::terminal_input::LiveTerminalAction::DirectorNew)) => {
                    self.apply_event(AppEvent::Key(AppKey::OpenDirectorNew))
                }
                (_, Key::Escape) => self.apply_event(AppEvent::Key(AppKey::Escape)),
                (_, Key::Live(crate::usecase::terminal_input::LiveTerminalAction::Director)) => {
                    self.apply_event(AppEvent::Key(AppKey::ToggleDirectorDrawer))
                }
                (
                    _,
                    Key::Live(crate::usecase::terminal_input::LiveTerminalAction::DirectorBack),
                ) => self.apply_event(AppEvent::Key(AppKey::DirectorBack)),
                (DirectorNew::Idle, Key::Enter)
                    if self.state.director_route() == DirectorRoute::Organization
                        && self.director_selection().is_some() =>
                {
                    self.apply_event(AppEvent::Key(AppKey::OpenDirectorConsole))
                }
                (
                    _,
                    Key::Live(crate::usecase::terminal_input::LiveTerminalAction::RootTerminal),
                ) => self.apply_event(AppEvent::Key(AppKey::ToggleRootTerminalDrawer)),
                _ => Vec::new(),
            };
        }
        // Failed/deleting sessions are not usable launch scopes, but a daemon
        // runtime they already own must remain reachable so the user can end it
        // and release global Agent capacity. Normal Enter remains controller-
        // gated when this exact target has no retained pane tab.
        if self.state.overlay().is_none()
            && matches!(self.state.route(), Route::Home(HomeMode::Switch))
            && matches!(key, Key::Enter)
            && let Selection::Target(target @ Target::Session(session)) = self.state.selected()
            && !self
                .state
                .session_lifecycles()
                .get(&session)
                .is_none_or(|lifecycle| lifecycle.capabilities().can_use)
            && !self
                .state
                .session_lifecycles()
                .get(&session)
                .is_some_and(|projection| {
                    projection.failure_stage
                        == Some(usagi_core::domain::session_lifecycle::FailureStage::Delete)
                })
            && self.panes.pane(target).is_some_and(PaneState::has_tabs)
        {
            return self.apply_event(AppEvent::RetainedPaneActivated(target));
        }
        match app_event_from_key(key) {
            Some(event) => self.apply_event(event),
            None => Vec::new(),
        }
    }

    /// Drive the Overview palette from one terminal key. Editing keys mutate the
    /// persisted modal in place; Enter submits its resolved command through the
    /// reducer as [`AppKey::SubmitOverview`], and Escape closes the overlay.
    /// Every other key falls through to the reducer so global chords still work.
    fn handle_overview_key(&mut self, key: Key) -> Vec<Effect> {
        if !matches!(key, Key::Other | Key::Resize) {
            self.material_revision = self.material_revision.saturating_add(1);
        }
        let modal = self
            .overview_modal
            .as_mut()
            .expect("overview modal present when Overview overlay is open");
        match key {
            Key::Up => {
                if !modal.recall_previous() {
                    modal.select_prev();
                }
                Vec::new()
            }
            Key::Down => {
                if !modal.recall_next() {
                    modal.select_next();
                }
                Vec::new()
            }
            Key::Left => {
                modal.cursor_left();
                Vec::new()
            }
            Key::Right => {
                modal.cursor_right();
                Vec::new()
            }
            // A focused palette input owns Home/End and emacs Ctrl-A/Ctrl-E as
            // caret motion, so they never reach the reducer's `+ new session`.
            Key::Home | Key::LineStart => {
                modal.cursor_home();
                Vec::new()
            }
            Key::End | Key::LineEnd => {
                modal.cursor_end();
                Vec::new()
            }
            Key::Delete => {
                modal.delete_forward();
                Vec::new()
            }
            Key::SelectLeft => {
                modal.select_left();
                Vec::new()
            }
            Key::SelectRight => {
                modal.select_right();
                Vec::new()
            }
            Key::SelectHome => {
                modal.select_home();
                Vec::new()
            }
            Key::SelectEnd => {
                modal.select_end();
                Vec::new()
            }
            Key::Backspace => {
                modal.backspace();
                Vec::new()
            }
            Key::Tab => {
                modal.complete_selected();
                Vec::new()
            }
            Key::Char(character) => {
                modal.insert_char(character);
                Vec::new()
            }
            Key::Paste(text) => {
                modal.paste(&text);
                Vec::new()
            }
            Key::Enter => {
                let submission = modal.submission();
                modal.record_submission();
                self.apply_event(AppEvent::Key(AppKey::SubmitOverview(submission)))
            }
            Key::Escape => self.apply_event(AppEvent::Key(AppKey::Escape)),
            other => match app_event_from_key(other) {
                Some(event) => self.apply_event(event),
                None => Vec::new(),
            },
        }
    }

    /// Drive the Closeup action modal from one terminal key. Editing keys mutate
    /// the persisted modal; Enter submits the selected action or typed command as
    /// [`AppKey::SubmitCloseup`], and Escape closes the overlay.
    fn handle_closeup_key(&mut self, key: Key) -> Vec<Effect> {
        if !matches!(key, Key::Other | Key::Resize) {
            self.material_revision = self.material_revision.saturating_add(1);
        }
        let modal = self
            .closeup_modal
            .as_mut()
            .expect("closeup modal present when Closeup overlay is open");
        match key {
            Key::Up => {
                modal.select_prev();
                Vec::new()
            }
            Key::Down => {
                modal.select_next();
                Vec::new()
            }
            Key::Left => {
                modal.collapse();
                Vec::new()
            }
            Key::Right => {
                modal.expand_selected();
                Vec::new()
            }
            // Left/Right drive the action picker's collapse/expand here, so the
            // prompt caret uses Home/End and emacs Ctrl-A/Ctrl-E, and selection
            // extends with Shift+arrow / Shift+Home/End.
            Key::Home | Key::LineStart => {
                modal.cursor_home();
                Vec::new()
            }
            Key::End | Key::LineEnd => {
                modal.cursor_end();
                Vec::new()
            }
            Key::Delete => {
                modal.delete_forward();
                Vec::new()
            }
            Key::SelectLeft => {
                modal.select_left();
                Vec::new()
            }
            Key::SelectRight => {
                modal.select_right();
                Vec::new()
            }
            Key::SelectHome => {
                modal.select_home();
                Vec::new()
            }
            Key::SelectEnd => {
                modal.select_end();
                Vec::new()
            }
            Key::Backspace => {
                modal.backspace();
                Vec::new()
            }
            Key::Tab => {
                modal.complete_selected();
                Vec::new()
            }
            Key::Char(character) => {
                modal.insert_char(character);
                Vec::new()
            }
            Key::Paste(text) => {
                modal.paste(&text);
                Vec::new()
            }
            Key::Enter => {
                let submission = modal.submission();
                let effects = self.apply_event(AppEvent::Key(AppKey::SubmitCloseup(submission)));
                // Empty effects can mean a validation refusal or dismissal of a
                // session that can no longer launch. Show feedback only while
                // the reducer keeps the modal open.
                if effects.is_empty() {
                    let message = self.state.notice().map(|notice| notice.message.clone());
                    if let Some(modal) = self.closeup_modal.as_mut() {
                        modal.set_error(message);
                    }
                }
                effects
            }
            Key::Escape => self.apply_event(AppEvent::Key(AppKey::Escape)),
            other => match app_event_from_key(other) {
                Some(event) => self.apply_event(event),
                None => Vec::new(),
            },
        }
    }

    /// Reduce one [`AppEvent`] (key, resize, tick, backend, completion) and
    /// return its effects, keeping the pane registry's active target and the
    /// live-pane flag in sync with the resulting controller state.
    #[must_use]
    pub fn apply_event(&mut self, event: AppEvent) -> Vec<Effect> {
        // Page keys need the same wrapping and focus anchor as the renderer.
        // Resolve them here before the pure reducer stores a content-row offset.
        let event = if matches!(event, AppEvent::Key(AppKey::PageUp | AppKey::PageDown))
            && self.state.overlay() == Some(Overlay::Decisions)
            && let Some(editor) = self
                .state
                .decision_overlay()
                .and_then(|overlay| overlay.editor())
        {
            let (width, height) = self.material_size.unwrap_or((80, 24));
            super::views::decision_modal::page_event(
                editor,
                usize::from(height),
                usize::from(width),
                matches!(event, AppEvent::Key(AppKey::PageDown)),
            )
        } else {
            event
        };
        let previous_drawer_focus = self.state.workspace_drawer_focus();
        let advances_material = match &event {
            AppEvent::Tick => false,
            AppEvent::Resize { width, height } => {
                let size = (*width, *height);
                let changed = self.material_size != Some(size);
                self.material_size = Some(size);
                changed
            }
            _ => true,
        };
        if advances_material {
            self.material_revision = self.material_revision.saturating_add(1);
        }
        let mut effects = update(&mut self.state, event);

        self.remember_root_surface_selection(previous_drawer_focus);
        self.follow_active_target();
        // A restored root terminal already names the exact tab the user last
        // selected. Replaying the controller's generic `open` request would add
        // a selected pending tab and let the daemon inventory's first entry
        // replace that selection when the request completes. Moving focus back
        // to the drawer needs only the normal foreground attach path; retain an
        // `open` effect solely when no live root terminal is known locally.
        if self.root_surface_terminal(PaneKind::Terminal).is_some() {
            effects.retain(|effect| {
                !matches!(
                    effect,
                    Effect::OpenTerminal {
                        target: Target::Root(workspace),
                        arguments,
                        ..
                    } if *workspace == self.state.workspace() && arguments == "open"
                )
            });
        }
        self.sync_overlay_modals();
        effects
    }

    fn remember_root_surface_selection(&mut self, previous: Option<WorkspaceDrawerFocus>) {
        let selection = self
            .panes
            .pane(Target::Root(self.state.workspace()))
            .and_then(|pane| match pane.selected() {
                PaneSelection::Tab(selection) => Some(selection.clone()),
                PaneSelection::Target(_) | PaneSelection::None => None,
            });
        let next = self.state.workspace_drawer_focus();
        if (previous == Some(WorkspaceDrawerFocus::Director)
            || next == Some(WorkspaceDrawerFocus::Terminal))
            && selection
                .as_ref()
                .is_some_and(|selection| self.selection_has_kind(selection, PaneKind::Agent))
        {
            self.root_agent_selection.clone_from(&selection);
        }
        if (previous == Some(WorkspaceDrawerFocus::Terminal)
            || next == Some(WorkspaceDrawerFocus::Director))
            && selection
                .as_ref()
                .is_some_and(|selection| self.selection_has_kind(selection, PaneKind::Terminal))
        {
            self.root_terminal_selection = selection;
        }
    }

    fn selection_has_kind(&self, selection: &TabSelection, kind: PaneKind) -> bool {
        self.panes
            .pane(Target::Root(self.state.workspace()))
            .is_some_and(|pane| {
                pane.tabs().iter().any(|tab| {
                    PaneTab::selection(tab) == *selection
                        && match tab {
                            PaneTab::Pending(pending) | PaneTab::Ready(pending) => {
                                pending.kind == kind
                            }
                            PaneTab::Live(live) => live.kind == kind,
                            PaneTab::Interrupted(_) => kind == PaneKind::Agent,
                            PaneTab::InterruptedTerminal(_) => kind == PaneKind::Terminal,
                        }
                })
            })
    }

    fn open_root_surface_kind(&self) -> Option<PaneKind> {
        match self.state.workspace_drawer_focus() {
            Some(WorkspaceDrawerFocus::Director) => Some(PaneKind::Agent),
            Some(WorkspaceDrawerFocus::Terminal) => Some(PaneKind::Terminal),
            None => None,
        }
    }

    fn root_surface_selection(&self, kind: PaneKind) -> Option<TabSelection> {
        let selected = self
            .panes
            .pane(Target::Root(self.state.workspace()))
            .and_then(|pane| match pane.selected() {
                PaneSelection::Tab(selection) if self.selection_has_kind(selection, kind) => {
                    Some(selection.clone())
                }
                PaneSelection::Tab(_) | PaneSelection::Target(_) | PaneSelection::None => None,
            });
        selected
            .or_else(|| {
                let remembered = if kind == PaneKind::Agent {
                    self.root_agent_selection.clone()
                } else {
                    self.root_terminal_selection.clone()
                };
                remembered.filter(|selection| self.selection_has_kind(selection, kind))
            })
            .or_else(|| self.first_selection_of_kind(kind))
    }

    fn root_surface_terminal(&self, kind: PaneKind) -> Option<TerminalRef> {
        match self.root_surface_selection(kind)? {
            TabSelection::Live(terminal) => Some(terminal),
            TabSelection::Pending(_)
            | TabSelection::Ready(_)
            | TabSelection::Interrupted(_)
            | TabSelection::InterruptedTerminal(_) => None,
        }
    }

    fn selected_root_tab_has_kind(&self, kind: PaneKind) -> bool {
        match self
            .panes
            .pane(Target::Root(self.state.workspace()))
            .map(PaneState::selected)
        {
            Some(PaneSelection::Tab(selection)) => self.selection_has_kind(selection, kind),
            Some(PaneSelection::Target(_) | PaneSelection::None) | None => false,
        }
    }

    fn ensure_open_root_surface_selection(&mut self) {
        let Some(kind) = self.open_root_surface_kind() else {
            return;
        };
        if self.panes.active() != Some(Target::Root(self.state.workspace()))
            || self.selected_root_tab_has_kind(kind)
        {
            return;
        }
        let remembered = if kind == PaneKind::Agent {
            self.root_agent_selection.clone()
        } else {
            self.root_terminal_selection.clone()
        };
        let selection = remembered
            .filter(|selection| self.selection_has_kind(selection, kind))
            .or_else(|| self.first_selection_of_kind(kind));
        if let Some(selection) = selection {
            let _ = reduce_registry(
                &mut self.panes,
                PaneRegistryEvent::Pane {
                    target: Target::Root(self.state.workspace()),
                    event: PaneEvent::Select(PaneSelection::Tab(selection)),
                },
            );
        }
    }

    fn first_selection_of_kind(&self, kind: PaneKind) -> Option<TabSelection> {
        self.panes
            .pane(Target::Root(self.state.workspace()))?
            .tabs()
            .iter()
            .find(|tab| match tab {
                PaneTab::Pending(pending) | PaneTab::Ready(pending) => pending.kind == kind,
                PaneTab::Live(live) => live.kind == kind,
                PaneTab::Interrupted(_) => kind == PaneKind::Agent,
                PaneTab::InterruptedTerminal(_) => kind == PaneKind::Terminal,
            })
            .map(PaneTab::selection)
    }

    /// Keep the persisted Overview / Closeup modals aligned with the controller's
    /// overlay state. Opening an overlay lazily creates its empty modal; closing
    /// it (through submit, Escape, or a live-pane transition) drops the modal so
    /// its caret and filter never leak into the next time it opens.
    fn sync_overlay_modals(&mut self) {
        let (available_models, default_model) =
            (self.state.available_models(), self.state.default_model());
        if self.state.overlay() == Some(Overlay::Overview) {
            self.overview_modal.get_or_insert_with(|| {
                OverviewModal::with_selection_mode(self.modal_selection_mode)
            });
        } else {
            self.overview_modal = None;
        }
        if self.state.overlay() == Some(Overlay::Closeup) {
            let configured_models = self.state.configured_agent_models().clone();
            self.closeup_modal.get_or_insert_with(|| {
                CloseupModal::with_selection_mode(String::new(), self.modal_selection_mode)
                    .with_agent_models(available_models, default_model)
                    .with_configured_agent_models(configured_models)
            });
        } else {
            self.closeup_modal = None;
        }
    }

    /// Whether a live terminal currently owns keyboard input, so the shell
    /// forwards raw passthrough bytes to the PTY instead of the reducer. True
    /// only in Closeup with an available live pane whose tab (not the action
    /// modal) owns input.
    #[must_use]
    pub fn wants_live_input(&self) -> bool {
        let live_surface = if self.state.workspace_drawer_open() {
            self.state.workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Terminal)
                || (self.state.workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Director)
                    && matches!(self.state.director_route(), DirectorRoute::Console)
                    && matches!(self.state.director_new(), DirectorNew::Idle)
                    && self.state.director_launching().is_none())
        } else {
            matches!(self.state.route(), Route::Home(HomeMode::Closeup))
        };
        live_surface
            && self.state.has_live_pane()
            && (!self.state.workspace_drawer_open() || self.focused_terminal().is_some())
            && self.state.overlay().is_none()
            && matches!(self.panes.input_owner(), PaneInputOwner::Tab)
    }

    /// Whether shell-level right-pane controls may mutate their pane state.
    ///
    /// Closeup keeps pending and ready tabs controllable before they own PTY
    /// input. Switch and foreground overlays leave the pane visible but inert.
    #[must_use]
    pub fn wants_pane_control_input(&self) -> bool {
        (matches!(self.state.route(), Route::Home(HomeMode::Closeup))
            || self.state.workspace_drawer_open())
            && self.state.overlay().is_none()
    }

    /// Whether a pointer may select a tab from the managed right-pane strip.
    ///
    /// Director keeps pane controls enabled for its foreground root conversation,
    /// but its drawer covers the managed-session strip rendered behind it. A hit
    /// test against that covered strip must therefore stay inert until Closeup is
    /// the unobscured foreground surface again.
    #[must_use]
    pub fn wants_right_pane_tab_click(&self) -> bool {
        matches!(self.state.route(), Route::Home(HomeMode::Closeup))
            && !self.state.workspace_drawer_open()
            && self.state.overlay().is_none()
    }

    /// The terminal the active pane's selected tab attaches to, if the selection
    /// is a live tab. The shell polls this terminal for the viewport and forwards
    /// passthrough bytes to it.
    #[must_use]
    pub fn focused_terminal(&self) -> Option<TerminalRef> {
        let terminal = match self.panes.active_pane().selected() {
            PaneSelection::Tab(TabSelection::Live(terminal)) => terminal.clone(),
            PaneSelection::Tab(
                TabSelection::Pending(_)
                | TabSelection::Ready(_)
                | TabSelection::Interrupted(_)
                | TabSelection::InterruptedTerminal(_),
            )
            | PaneSelection::Target(_)
            | PaneSelection::None => return None,
        };
        if let Some(kind) = self.open_root_surface_kind()
            && !self.selection_has_kind(&TabSelection::Live(terminal.clone()), kind)
        {
            return None;
        }
        Some(terminal)
    }

    /// The focused live terminal when its tab hosts an Agent conversation.
    ///
    /// Agent tabs remain inventory-owned: the tab close chord exits their CLI
    /// instead of detaching the client subscription like a generic terminal, so
    /// the shell must distinguish the two kinds before handling that chord.
    #[must_use]
    pub fn focused_agent_terminal(&self) -> Option<TerminalRef> {
        let terminal = self.focused_terminal()?;
        self.is_agent_terminal(&terminal).then_some(terminal)
    }

    /// Whether `terminal` belongs to a live Agent tab in its target pane.
    ///
    /// Exit observation names the terminal after it may have moved into the
    /// background, so callers must classify it by stable identity instead of
    /// relying on the current selection.
    #[must_use]
    pub fn is_agent_terminal(&self, terminal: &TerminalRef) -> bool {
        let target = terminal
            .session_id
            .map_or(Target::Root(terminal.workspace_id), Target::Session);
        self.panes.pane(target).is_some_and(|pane| {
            pane.tabs().iter().any(|tab| {
                matches!(
                    tab,
                    PaneTab::Live(live)
                        if live.kind == PaneKind::Agent && live.terminal.fences(terminal)
                )
            })
        })
    }

    /// The live tabs of every target that are **not** the attached foreground
    /// selection. They own no subscription, so their process exiting can only be
    /// observed through the daemon's per-scope terminal inventory.
    #[must_use]
    pub fn background_terminals(&self) -> Vec<TerminalRef> {
        let focused = self.focused_terminal();
        self.panes
            .live_terminals()
            .into_iter()
            .filter(|terminal| {
                focused
                    .as_ref()
                    .is_none_or(|foreground| !foreground.fences(terminal))
            })
            .collect()
    }

    /// Record a pane open request as a pending placeholder for `target`.
    ///
    /// The current interaction count is captured so a later
    /// [`Self::complete_pane_focus_if_uninterrupted`] only steals focus when the
    /// user has not touched the UI since the launch was accepted.
    pub fn request_pane(
        &mut self,
        target: Target,
        operation: OperationId,
        kind: PaneKind,
    ) -> Vec<PaneRegistryEffect> {
        if matches!(target, Target::Root(_)) && kind == PaneKind::Diff {
            return Vec::new();
        }
        let effects = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::Request {
                    operation,
                    target,
                    kind,
                },
            },
        );
        self.pane_focus_at_request
            .insert(operation, self.state.interaction_count());
        if matches!(target, Target::Root(_))
            && kind == PaneKind::Terminal
            && self.state.root_terminal_drawer_open()
        {
            let _ = reduce_registry(
                &mut self.panes,
                PaneRegistryEvent::Pane {
                    target,
                    event: PaneEvent::Select(PaneSelection::Tab(TabSelection::Pending(operation))),
                },
            );
        }
        self.sync_live_pane();
        effects
    }

    /// Promote a pending placeholder to a live tab once the daemon confirms the
    /// terminal identity, then focus it only when no user interaction has
    /// happened since the launch was requested.
    ///
    /// This is the shell's single entry point for a daemon completion: the focus
    /// decision lives here (via the captured interaction count) rather than
    /// leaking a condition into the frame loop, matching the create-session gate.
    /// Completion always promotes the tab; only the focus is gated.
    pub fn complete_pane_focus_if_uninterrupted(
        &mut self,
        target: Target,
        operation: OperationId,
        terminal: TerminalRef,
    ) -> Vec<PaneRegistryEffect> {
        if !terminal_belongs_to_target(&terminal, target, self.state.workspace()) {
            return Vec::new();
        }
        let accepted_at = self.pane_focus_at_request.remove(&operation);
        let mut effects = self.complete_pane(target, operation, terminal.clone());
        if accepted_at == Some(self.state.interaction_count()) {
            effects.extend(self.focus_terminal(target, terminal));
        }
        effects
    }

    /// Validate Agent admission before committing its durable display intent.
    pub(super) fn accepts_agent_completion(
        &self,
        target: Target,
        operation: OperationId,
        terminal: &TerminalRef,
    ) -> bool {
        terminal_belongs_to_target(terminal, target, self.state.workspace())
            && self.panes.pane(target).is_some_and(|pane| {
                pane.tabs().iter().any(|tab| {
                    matches!(tab, PaneTab::Pending(pending)
                        if pending.operation == operation && pending.kind == PaneKind::Agent)
                })
            })
    }

    /// Apply an admitted Agent after its display intent commits. A root launch
    /// selects the new conversation even after consumed Starting keys, while a
    /// foreground Shell keeps its own tab and input focus.
    pub(super) fn complete_agent_pane(
        &mut self,
        target: Target,
        operation: OperationId,
        terminal: TerminalRef,
    ) -> Vec<PaneRegistryEffect> {
        if !matches!(target, Target::Root(_)) {
            return self.complete_pane_focus_if_uninterrupted(target, operation, terminal);
        }
        self.pane_focus_at_request.remove(&operation);
        let mut effects = self.complete_pane(target, operation, terminal.clone());
        self.root_agent_selection = Some(TabSelection::Live(terminal.clone()));
        if self.state.workspace_drawer_focus() != Some(WorkspaceDrawerFocus::Terminal) {
            effects.extend(self.focus_terminal(target, terminal));
        }
        effects
    }

    /// Whether the completion for `operation` is still allowed to select its
    /// pane. Callers use this preview when durable display intent must commit
    /// before the pending tab is promoted into visible runtime state.
    #[must_use]
    pub fn pane_completion_will_focus(&self, operation: OperationId) -> bool {
        self.pane_focus_at_request.get(&operation).copied() == Some(self.state.interaction_count())
    }

    /// Promote a pending placeholder to a live tab once the daemon confirms the
    /// terminal identity.
    pub fn complete_pane(
        &mut self,
        target: Target,
        operation: OperationId,
        terminal: TerminalRef,
    ) -> Vec<PaneRegistryEffect> {
        if !terminal_belongs_to_target(&terminal, target, self.state.workspace()) {
            return Vec::new();
        }
        let effects = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::Succeeded {
                    operation,
                    terminal,
                },
            },
        );
        self.sync_live_pane();
        effects
    }

    /// Drop a pending placeholder and surface a display-safe failure.
    pub fn fail_pane(
        &mut self,
        target: Target,
        operation: OperationId,
        message: String,
    ) -> Vec<PaneRegistryEffect> {
        let message = if message == AGENT_CAPACITY_EXHAUSTED {
            AGENT_CAPACITY_RECOVERY.to_owned()
        } else {
            message
        };
        let effects = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::Failed { operation, message },
            },
        );
        // A dropped placeholder can never complete, so retire its focus gate.
        self.pane_focus_at_request.remove(&operation);
        self.sync_live_pane();
        effects
    }

    /// Surface display-safe feedback for the active pane without changing its
    /// tab membership or selection.
    pub fn surface_focused_pane_feedback(&mut self, message: impl Into<String>) {
        if let Some(target) = self.panes.active() {
            let _ = reduce_registry(
                &mut self.panes,
                PaneRegistryEvent::Pane {
                    target,
                    event: PaneEvent::Feedback {
                        message: message.into(),
                    },
                },
            );
            self.sync_live_pane();
        }
    }

    /// Focus the live tab attached to `terminal` for `target`. The shell calls
    /// this after it opens a pane the user initiated, so the completed tab becomes
    /// the input owner and its viewport renders (completion alone never steals
    /// focus).
    pub fn focus_terminal(
        &mut self,
        target: Target,
        terminal: TerminalRef,
    ) -> Vec<PaneRegistryEffect> {
        let effects = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::Select(PaneSelection::Tab(TabSelection::Live(terminal))),
            },
        );
        self.sync_live_pane();
        effects
    }

    /// Remove a live tab the daemon reports as exited.
    pub fn exit_pane(&mut self, target: Target, terminal: TerminalRef) -> Vec<PaneRegistryEffect> {
        let effects = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::Exited(terminal),
            },
        );
        self.sync_live_pane();
        self.close_empty_root_terminal_drawer();
        effects
    }

    /// Close the focused pane tab (Ctrl-O x / Ctrl-O Ctrl-X). Returns the daemon transport work
    /// the shell must perform for the removed tab: `detach` a live terminal's
    /// client subscription, or `cancel` a still-pending launch before it spawns a
    /// detached daemon terminal. A target selection (no tab) is a no-op. The
    /// registry state and the live-pane flag stay in sync either way.
    pub fn close_focused_pane(&mut self) -> CloseOutcome {
        if let Some(kind) = self.open_root_surface_kind()
            && !self.selected_root_tab_has_kind(kind)
        {
            return CloseOutcome::default();
        }
        let outcome = match self.panes.active_pane().selected() {
            PaneSelection::Tab(TabSelection::Live(terminal)) => CloseOutcome {
                detach: Some(terminal.clone()),
                cancel: None,
            },
            PaneSelection::Tab(
                TabSelection::Pending(operation) | TabSelection::Ready(operation),
            ) => CloseOutcome {
                detach: None,
                cancel: Some(*operation),
            },
            // An interrupted tab owns no daemon transport. Its durable
            // visibility mutation is handled by the caller before this local
            // registry close.
            PaneSelection::Tab(
                TabSelection::Interrupted(_) | TabSelection::InterruptedTerminal(_),
            )
            | PaneSelection::Target(_)
            | PaneSelection::None => CloseOutcome::default(),
        };
        // A cancelled pending launch will never complete, so drop its focus gate
        // before the placeholder leaves the registry.
        if let Some(operation) = outcome.cancel {
            self.pane_focus_at_request.remove(&operation);
        }
        let _ = route_tab_command(&mut self.panes, PaneTabCommand::Close);
        self.sync_live_pane();
        self.close_empty_root_terminal_drawer();
        outcome
    }

    /// Remove one interrupted lineage after its durable dismissal has been
    /// committed. Stable target and continuation identity keep a delayed modal
    /// answer from closing whichever unrelated tab is focused now.
    pub fn dismiss_interrupted_tab(&mut self, target: Target, continuation: AgentContinuationRef) {
        let _ = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::DismissInterrupted { continuation },
            },
        );
        self.sync_live_pane();
        self.close_empty_root_terminal_drawer();
    }

    #[cfg(test)]
    fn has_interactive_root_agent_tabs(&self) -> bool {
        self.panes
            .pane(Target::Root(self.state.workspace()))
            .is_some_and(|pane| {
                pane.tabs().iter().any(|tab| match tab {
                    PaneTab::Pending(pending) | PaneTab::Ready(pending) => {
                        pending.kind == PaneKind::Agent
                    }
                    PaneTab::Live(live) => live.kind == PaneKind::Agent,
                    PaneTab::Interrupted(_) | PaneTab::InterruptedTerminal(_) => false,
                })
            })
    }

    fn close_empty_root_terminal_drawer(&mut self) {
        if self.state.root_terminal_drawer_open() && !self.has_root_terminal_tabs() {
            let effects = self.apply_event(AppEvent::RootTerminalDrawerEmptied);
            debug_assert!(effects.is_empty(), "closing an empty drawer is state-only");
        }
    }

    fn has_root_terminal_tabs(&self) -> bool {
        self.panes
            .pane(Target::Root(self.state.workspace()))
            .is_some_and(|pane| pane.tabs().iter().any(root_tab_is_terminal))
    }

    /// Reconcile interrupted generic terminal tabs and durable screen
    /// checkpoint pointers from a daemon-authoritative [`WorkspaceRestorePlan`].
    pub fn sync_restore_plan(&mut self, plan: &WorkspaceRestorePlan) {
        let workspace = self.state.workspace();
        if plan.workspace_id != workspace {
            return;
        }
        let allowed_sessions: BTreeSet<SessionId> = self.state.sessions().iter().copied().collect();
        let terminals = project_interrupted_terminals(plan, workspace, &allowed_sessions);
        let mut by_target: BTreeMap<Target, Vec<InterruptedTerminalTab>> = BTreeMap::new();
        by_target.insert(Target::Root(workspace), Vec::new());
        for session in &allowed_sessions {
            by_target.insert(Target::Session(*session), Vec::new());
        }
        for tab in terminals {
            let target = match tab.session_id {
                Some(session) => Target::Session(session),
                None => Target::Root(workspace),
            };
            by_target.entry(target).or_default().push(tab);
        }
        for (target, tabs) in by_target {
            let _ = reduce_registry(
                &mut self.panes,
                PaneRegistryEvent::Pane {
                    target,
                    event: PaneEvent::RestoreInterruptedTerminals { tabs },
                },
            );
        }
        self.screen_checkpoints = extract_screen_checkpoints(plan, workspace);
        self.interrupted_history
            .retain(|terminal, _| self.screen_checkpoints.contains_key(terminal));
        self.interrupted_history_requested
            .retain(|terminal| self.screen_checkpoints.contains_key(terminal));
        self.sync_live_pane();
        self.material_revision = self.material_revision.saturating_add(1);
    }

    /// The interrupted generic terminal selected in the active pane, if any.
    #[must_use]
    pub fn focused_interrupted_terminal(&self) -> Option<&InterruptedTerminalTab> {
        self.selected_interrupted_terminal_pane()
            .map(|pane| &pane.tab)
    }

    fn selected_interrupted_terminal_pane(&self) -> Option<&InterruptedTerminalPane> {
        let PaneSelection::Tab(TabSelection::InterruptedTerminal(selected)) =
            self.panes.active_pane().selected()
        else {
            return None;
        };
        self.panes
            .active_pane()
            .tabs()
            .iter()
            .find_map(|tab| match tab {
                PaneTab::InterruptedTerminal(pane) if pane.tab.continuation == *selected => {
                    Some(pane)
                }
                _ => None,
            })
    }

    /// Last dead `TerminalRef` of the focused interrupted tab (Agent or
    /// generic terminal), used solely as a read-only key for `HistorySnapshot`.
    #[must_use]
    pub fn focused_interrupted_terminal_ref(&self) -> Option<TerminalRef> {
        interrupted_terminal_ref_for_pane(self.panes.active_pane())
    }

    /// Returns one read-only `(terminal, checkpoint)` fetch to dispatch when
    /// the focused or previewed interrupted tab has a committed checkpoint not
    /// yet cached.
    pub fn take_pending_history_snapshot(&mut self) -> Option<(TerminalRef, ScreenCheckpointRef)> {
        let terminal = self
            .focused_interrupted_terminal_ref()
            .or_else(|| interrupted_terminal_ref_for_pane(self.preview_pane()))?;
        if self.interrupted_history.contains_key(&terminal)
            || self.interrupted_history_requested.contains(&terminal)
        {
            return None;
        }
        let checkpoint = self.screen_checkpoints.get(&terminal)?.clone();
        self.interrupted_history_requested.insert(terminal.clone());
        Some((terminal, checkpoint))
    }

    /// Record the result of one off-thread `HistorySnapshot` read.
    pub fn record_interrupted_history(
        &mut self,
        terminal: TerminalRef,
        result: Result<HistorySnapshotReply, String>,
    ) {
        if let Ok(reply) = result
            && let Ok(history) = decode_history_screen(&reply)
        {
            self.interrupted_history.insert(terminal, history);
            self.material_revision = self.material_revision.saturating_add(1);
        }
    }

    /// Cached verified read-only screen history for the focused interrupted tab.
    #[must_use]
    pub fn focused_interrupted_history(&self) -> Option<InterruptedScreenHistory> {
        let terminal = self.focused_interrupted_terminal_ref()?;
        self.interrupted_history.get(&terminal).cloned()
    }

    /// Cached verified read-only screen history for the right pane currently
    /// previewed by Home (`preview_pane()`), preventing workspace-drawer
    /// interrupted tabs from leaking into a session's right pane.
    #[must_use]
    pub fn preview_interrupted_history(&self) -> Option<InterruptedScreenHistory> {
        let terminal = interrupted_terminal_ref_for_pane(self.preview_pane())?;
        self.interrupted_history.get(&terminal).cloned()
    }

    /// Cached verified read-only screen history for the selected interrupted
    /// terminal inside the workspace-root terminal drawer.
    #[must_use]
    pub fn root_terminal_interrupted_history(&self) -> Option<InterruptedScreenHistory> {
        let pane = self.panes.pane(Target::Root(self.state.workspace()))?;
        matches!(
            pane.selected(),
            PaneSelection::Tab(TabSelection::InterruptedTerminal(_))
        )
        .then(|| interrupted_terminal_ref_for_pane(pane))
        .flatten()
        .and_then(|terminal| self.interrupted_history.get(&terminal).cloned())
    }

    /// Start an explicit resume of the selected interrupted generic terminal tab.
    ///
    /// # Errors
    ///
    /// Returns [`ResumeRejection`] when no interrupted generic terminal is
    /// selected, it has no exact target, or a resume is already in flight.
    pub fn resume_selected_terminal_tab(
        &mut self,
        operation: OperationId,
    ) -> Result<InterruptedTerminalResumeCommand, ResumeRejection> {
        let Some(target) = self.panes.active() else {
            return Err(ResumeRejection::NotResumable);
        };
        let Some(pane) = self.selected_interrupted_terminal_pane() else {
            return Err(ResumeRejection::NotResumable);
        };
        let continuation = pane.tab.continuation;
        let command = resume_terminal_command(&pane.tab, pane.resuming, operation);
        match command {
            Ok(command) => {
                let _ = reduce_registry(
                    &mut self.panes,
                    PaneRegistryEvent::Pane {
                        target,
                        event: PaneEvent::TerminalResumeStarted {
                            continuation,
                            operation,
                        },
                    },
                );
                Ok(command)
            }
            Err(rejection) => {
                self.fail_terminal_tab_resume_for(
                    target,
                    continuation,
                    None,
                    rejection.safe_message().to_owned(),
                );
                Err(rejection)
            }
        }
    }

    /// Validate and replace one resuming interrupted generic terminal tab with
    /// its live shell, failing closed if the reply does not match the in-flight
    /// operation, target scope, or a fresh non-dead terminal.
    ///
    /// # Errors
    ///
    /// Returns [`ResumeRejection`] when the interrupted tab is absent, not
    /// resuming under `operation`, or `terminal` fails scope/fence validation.
    pub fn complete_terminal_tab_resume_for(
        &mut self,
        target: Target,
        continuation: TerminalContinuationRef,
        operation: OperationId,
        terminal: &TerminalRef,
    ) -> Result<Vec<PaneRegistryEffect>, ResumeRejection> {
        let pane = self
            .panes
            .pane(target)
            .and_then(|state| {
                state.tabs().iter().find_map(|tab| match tab {
                    PaneTab::InterruptedTerminal(pane) if pane.tab.continuation == continuation => {
                        Some(pane)
                    }
                    _ => None,
                })
            })
            .ok_or(ResumeRejection::OperationMismatch)?;
        let in_flight = pane.resuming.ok_or(ResumeRejection::OperationMismatch)?;
        crate::usecase::application::interrupted_tab::accept_terminal_replacement(
            &pane.tab, in_flight, operation, terminal,
        )?;
        let effects = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::TerminalResumeReplaced {
                    continuation,
                    operation,
                    terminal: terminal.clone(),
                },
            },
        );
        self.sync_live_pane();
        self.material_revision = self.material_revision.saturating_add(1);
        Ok(effects)
    }

    /// Record a safe failure for one interrupted generic terminal resume.
    pub fn fail_terminal_tab_resume_for(
        &mut self,
        target: Target,
        continuation: TerminalContinuationRef,
        operation: Option<OperationId>,
        message: String,
    ) {
        let _ = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::TerminalResumeFailed {
                    continuation,
                    operation,
                    message,
                },
            },
        );
        self.material_revision = self.material_revision.saturating_add(1);
    }

    /// The interrupted conversation the active pane's selected tab shows, if the
    /// selection is an interrupted tab. The shell uses it to keep history visible
    /// and to label the explicit Resume action.
    #[must_use]
    pub fn focused_interrupted(&self) -> Option<&InterruptedTab> {
        if self.state.workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Terminal) {
            return None;
        }
        let PaneSelection::Tab(TabSelection::Interrupted(selected)) =
            self.panes.active_pane().selected()
        else {
            return None;
        };
        self.panes
            .active_pane()
            .tabs()
            .iter()
            .find_map(|tab| match tab {
                PaneTab::Interrupted(pane) if pane.tab.continuation == *selected => Some(&pane.tab),
                PaneTab::Interrupted(_)
                | PaneTab::InterruptedTerminal(_)
                | PaneTab::Pending(_)
                | PaneTab::Live(_)
                | PaneTab::Ready(_) => None,
            })
    }

    /// Start the explicit resume of the selected interrupted tab under a fresh
    /// durable `operation`.
    ///
    /// Nothing else can produce this request: inventory refresh, reconnect, and
    /// workspace open never call it. On success exactly that tab becomes pending
    /// and the returned command is the daemon request the shell must send.
    ///
    /// # Errors
    ///
    /// Returns the safe [`ResumeRejection`] when no interrupted tab is selected,
    /// the tab has no trustworthy exact target, or a resume for it is already in
    /// flight. The rejection is also surfaced as the pane's feedback.
    pub fn resume_selected_tab(
        &mut self,
        operation: OperationId,
    ) -> Result<ResumeCommand, ResumeRejection> {
        let Some(target) = self.panes.active() else {
            return Err(ResumeRejection::NotResumable);
        };
        let Some(pane) = self.selected_interrupted_pane() else {
            return Err(ResumeRejection::NotResumable);
        };
        let continuation = pane.tab.continuation;
        let command = resume_command(&pane.tab, pane.resuming, operation);
        match command {
            Ok(command) => {
                let _ = reduce_registry(
                    &mut self.panes,
                    PaneRegistryEvent::Pane {
                        target,
                        event: PaneEvent::ResumeStarted {
                            continuation,
                            operation,
                        },
                    },
                );
                Ok(command)
            }
            Err(rejection) => {
                // A duplicate activation must keep the operation it converged
                // to, so nothing is cleared here.
                self.fail_tab_resume(continuation, None, rejection.safe_message().to_owned());
                Err(rejection)
            }
        }
    }

    /// Complete an exact resume in its owning target even if the drawer was
    /// closed while the daemon request was in flight. A background replacement
    /// updates only that target and produces no attach effect.
    ///
    /// # Errors
    ///
    /// Returns the safe [`ResumeRejection`] when the operation, lineage,
    /// interrupted source, or new terminal fence disagrees ([`accept_replacement`]).
    pub fn complete_tab_resume_for(
        &mut self,
        target: Target,
        continuation: AgentContinuationRef,
        answered: OperationId,
        answered_continuation: Option<AgentContinuationRef>,
        relation: Option<&AgentResumeRelation>,
        terminal: &TerminalRef,
    ) -> Result<Vec<PaneRegistryEffect>, ResumeRejection> {
        let replacement = match self.validate_tab_resume_for(
            target,
            continuation,
            answered,
            answered_continuation,
            relation,
            terminal,
        ) {
            Ok(replacement) => replacement,
            Err(rejection) => {
                let operation = self
                    .interrupted_pane_for(target, continuation)
                    .and_then(|pane| pane.resuming);
                self.fail_tab_resume_for(
                    target,
                    continuation,
                    operation,
                    rejection.safe_message().to_owned(),
                );
                return Err(rejection);
            }
        };
        let effects = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::ResumeReplaced {
                    continuation: replacement.continuation,
                    terminal: replacement.terminal,
                },
            },
        );
        self.sync_live_pane();
        Ok(effects)
    }

    /// Validate an exact resume answer without changing the visible pane.
    ///
    /// # Errors
    ///
    /// Returns the exact operation/source/relation/lineage/scope fence that
    /// rejected the answer.
    pub fn validate_tab_resume_for(
        &self,
        target: Target,
        continuation: AgentContinuationRef,
        answered: OperationId,
        answered_continuation: Option<AgentContinuationRef>,
        relation: Option<&AgentResumeRelation>,
        terminal: &TerminalRef,
    ) -> Result<ResumeReplacement, ResumeRejection> {
        let Some(pane) = self.interrupted_pane_for(target, continuation) else {
            return Err(ResumeRejection::NotResumable);
        };
        let Some(in_flight) = pane.resuming else {
            return Err(ResumeRejection::OperationMismatch);
        };
        accept_replacement(
            &pane.tab,
            in_flight,
            answered,
            answered_continuation,
            relation,
            terminal,
        )
    }

    /// Leave one interrupted tab in place after a refused or failed resume and
    /// show `message`.
    ///
    /// `operation` releases the tab for an explicit retry only when it is the
    /// operation actually in flight; `None` reports feedback without releasing
    /// anything.
    pub fn fail_tab_resume(
        &mut self,
        continuation: AgentContinuationRef,
        operation: Option<OperationId>,
        message: String,
    ) {
        let Some(target) = self.panes.active() else {
            return;
        };
        self.fail_tab_resume_for(target, continuation, operation, message);
    }

    pub fn fail_tab_resume_for(
        &mut self,
        target: Target,
        continuation: AgentContinuationRef,
        operation: Option<OperationId>,
        message: String,
    ) {
        let _ = reduce_registry(
            &mut self.panes,
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::ResumeFailed {
                    continuation,
                    operation,
                    message,
                },
            },
        );
    }

    fn selected_interrupted_pane(&self) -> Option<&InterruptedPane> {
        let PaneSelection::Tab(TabSelection::Interrupted(selected)) =
            self.panes.active_pane().selected()
        else {
            return None;
        };
        let target = self
            .panes
            .active()
            .expect("the selected tab belongs to an active pane");
        self.interrupted_pane_for(target, *selected)
    }

    fn interrupted_pane_for(
        &self,
        target: Target,
        continuation: AgentContinuationRef,
    ) -> Option<&InterruptedPane> {
        self.panes
            .pane(target)?
            .tabs()
            .iter()
            .find_map(|tab| match tab {
                PaneTab::Interrupted(pane) if pane.tab.continuation == continuation => Some(pane),
                PaneTab::Interrupted(_)
                | PaneTab::InterruptedTerminal(_)
                | PaneTab::Pending(_)
                | PaneTab::Live(_)
                | PaneTab::Ready(_) => None,
            })
    }

    /// Cycle the active pane's selected tab for an `Effect::SelectTab`. Only the
    /// tab owner (not the action modal) reacts, matching the reducer contract.
    pub fn select_tab(&mut self, direction: TabDirection) -> Vec<PaneRegistryEffect> {
        let Some(selection) = self.adjacent_tab(direction) else {
            return Vec::new();
        };
        let effects = route_tab_command(&mut self.panes, PaneTabCommand::Select(selection));
        self.sync_live_pane();
        effects
    }

    /// Preview the stable selection produced by a tab cycle.
    #[must_use]
    pub fn selection_after_select(&self, direction: TabDirection) -> Option<TabSelection> {
        self.adjacent_tab(direction)
    }

    /// Preview a Director conversation cycle without admitting root generic
    /// terminal tabs into the Agent-only selector.
    #[must_use]
    pub fn agent_selection_after_select(&self, direction: TabDirection) -> Option<TabSelection> {
        self.adjacent_tab_of_kind(direction, PaneKind::Agent)
    }

    /// Preview a workspace-terminal tab cycle without admitting root Agents.
    #[must_use]
    pub fn root_terminal_selection_after_select(
        &self,
        direction: TabDirection,
    ) -> Option<TabSelection> {
        self.adjacent_tab_of_kind(direction, PaneKind::Terminal)
    }

    /// Stable selection for one displayed root-terminal tab index.
    #[must_use]
    pub fn root_terminal_selection_at(&self, index: usize) -> Option<TabSelection> {
        self.panes
            .pane(Target::Root(self.state.workspace()))?
            .tabs()
            .iter()
            .filter(|tab| root_tab_is_terminal(tab))
            .nth(index)
            .map(PaneTab::selection)
    }

    /// Index of the active pane's tab owning one exact Agent runtime, for the
    /// Garden's rabbit click.
    ///
    /// The join is by stable identity only: the runtime's own `TerminalRef`
    /// incarnation for a live tab, and its conversation lineage for an
    /// interrupted one. `inventory` is the latest coherent Agent inventory, which
    /// is the only place a runtime this TUI never pushed a phase for (an
    /// interrupted lineage from before it started) can be resolved from.
    ///
    /// `None` means the rabbit owns no tab in this pane — a runtime that exited
    /// between the frame and the press, or one whose pane has not been restored
    /// yet. The caller then leaves the plain session activation in place instead
    /// of selecting an unrelated tab by position.
    #[must_use]
    pub fn agent_tab_index(
        &self,
        runtime_id: AgentRuntimeId,
        inventory: Option<&AgentInventory>,
    ) -> Option<usize> {
        let local = self
            .state
            .runtimes()
            .iter()
            .find(|entry| entry.runtime.agent_runtime_id == runtime_id)
            .map(|entry| entry.runtime.terminal.clone());
        let held = inventory.and_then(|inventory| {
            inventory
                .runtimes
                .iter()
                .find(|item| item.runtime.agent_runtime_id == runtime_id)
        });
        let terminal = local.or_else(|| held.map(|item| item.runtime.terminal.clone()))?;
        let continuation = held.map(|item| item.continuation);
        self.panes
            .active_pane()
            .tabs()
            .iter()
            .position(|tab| match tab {
                PaneTab::Live(live) => live.terminal.fences(&terminal),
                PaneTab::Interrupted(pane) => {
                    continuation.is_some_and(|continuation| pane.tab.continuation == continuation)
                }
                PaneTab::Pending(_) | PaneTab::Ready(_) | PaneTab::InterruptedTerminal(_) => false,
            })
    }

    /// Stable selection for one visible tab index. The index comes only from a
    /// frame hit test; callers receive the tab identity and never use its label
    /// as an action key.
    #[must_use]
    pub fn tab_selection_at(&self, index: usize) -> Option<TabSelection> {
        self.panes
            .active_pane()
            .tabs()
            .get(index)
            .map(PaneTab::selection)
    }

    /// Select an exact stable tab identity, used after a pointer hit test.
    pub fn select_tab_selection(&mut self, selection: TabSelection) -> Vec<PaneRegistryEffect> {
        let effects = route_tab_command(&mut self.panes, PaneTabCommand::Select(selection));
        self.sync_live_pane();
        effects
    }

    fn reorder_command(&self, direction: TabDirection) -> PaneTabCommand {
        if let Some(kind) = self.open_root_surface_kind() {
            PaneTabCommand::ReorderOfKind { direction, kind }
        } else {
            PaneTabCommand::Reorder(direction)
        }
    }

    /// Move the selected tab in the active target while retaining its stable
    /// selection identity. The shell persists the resulting Agent order.
    pub fn reorder_tab(&mut self, direction: TabDirection) -> Vec<PaneRegistryEffect> {
        let command = self.reorder_command(direction);
        let effects = route_tab_command(&mut self.panes, command);
        self.sync_live_pane();
        effects
    }

    /// Preview the current and next stable tab identities around a move,
    /// including interrupted lineages used by the root Agent drawer.
    #[must_use]
    pub fn tab_order_after_reorder(
        &self,
        direction: TabDirection,
    ) -> (Vec<TabSelection>, Vec<TabSelection>) {
        let current = self
            .panes
            .active_pane()
            .tabs()
            .iter()
            .map(PaneTab::selection)
            .collect();
        let mut panes = self.panes.clone();
        let _ = route_tab_command(&mut panes, self.reorder_command(direction));
        let next = panes
            .active_pane()
            .tabs()
            .iter()
            .map(PaneTab::selection)
            .collect();
        (current, next)
    }

    /// Mirror a controller [`Effect`]'s pane-visible intent into the registry
    /// before the shell executes the effect against daemon IO. `SelectTab`
    /// cycles the active tab; `OpenTerminal`/`LaunchAgent` record a pending
    /// placeholder keyed by the effect's operation, so the daemon completion the
    /// shell later routes to [`WorkspaceRuntime::complete_pane`] promotes the
    /// matching tab. Effects with no pane surface are ignored here.
    pub fn on_effect(&mut self, effect: &Effect) {
        match effect {
            Effect::SelectTab { direction } => {
                let _ = self.select_tab(*direction);
            }
            // A terminal opens against any target's pane strip, including the
            // workspace root (`Target::Root`); the daemon resolves the root
            // scope to the trusted repository root.
            Effect::OpenTerminal {
                target,
                operation_id,
                ..
            } => {
                let _ = self.request_pane(*target, *operation_id, PaneKind::Terminal);
            }
            Effect::LaunchAgent {
                workspace,
                session,
                operation_id,
                ..
            } => {
                let target = session.map_or(Target::Root(*workspace), Target::Session);
                let _ = self.request_pane(target, *operation_id, PaneKind::Agent);
            }
            _ => {}
        }
    }

    fn adjacent_tab(&self, direction: TabDirection) -> Option<TabSelection> {
        let pane = self.panes.active_pane();
        let tabs = pane.tabs();
        if tabs.is_empty() {
            return None;
        }
        let current = match pane.selected() {
            PaneSelection::Tab(selection) => tabs
                .iter()
                .position(|tab| PaneTab::selection(tab) == *selection),
            PaneSelection::Target(_) | PaneSelection::None => None,
        };
        let index = match (current, direction) {
            (Some(index), TabDirection::Next) => (index + 1) % tabs.len(),
            (Some(index), TabDirection::Previous) => (index + tabs.len() - 1) % tabs.len(),
            (None, TabDirection::Next) => 0,
            (None, TabDirection::Previous) => tabs.len() - 1,
        };
        Some(PaneTab::selection(&tabs[index]))
    }

    fn adjacent_tab_of_kind(
        &self,
        direction: TabDirection,
        kind: PaneKind,
    ) -> Option<TabSelection> {
        let tabs = self
            .panes
            .active_pane()
            .tabs()
            .iter()
            .filter(|tab| match tab {
                PaneTab::Pending(pending) | PaneTab::Ready(pending) => pending.kind == kind,
                PaneTab::Live(live) => live.kind == kind,
                PaneTab::Interrupted(_) => kind == PaneKind::Agent,
                PaneTab::InterruptedTerminal(_) => kind == PaneKind::Terminal,
            })
            .collect::<Vec<_>>();
        if tabs.is_empty() {
            return None;
        }
        let current = match self.panes.active_pane().selected() {
            PaneSelection::Tab(selection) => tabs
                .iter()
                .position(|tab| PaneTab::selection(tab) == *selection),
            PaneSelection::Target(_) | PaneSelection::None => None,
        };
        let index = match (current, direction) {
            (Some(index), TabDirection::Next) => (index + 1) % tabs.len(),
            (Some(index), TabDirection::Previous) => (index + tabs.len() - 1) % tabs.len(),
            (None, TabDirection::Next) => 0,
            (None, TabDirection::Previous) => tabs.len() - 1,
        };
        Some(PaneTab::selection(tabs[index]))
    }

    fn follow_active_target(&mut self) {
        let active = if self.state.workspace_drawer_open() {
            Some(Target::Root(self.state.workspace()))
        } else {
            self.state.active().map(Target::Session)
        };
        if self.panes.active() != active {
            let event = active.map_or(
                PaneRegistryEvent::ClearTarget,
                PaneRegistryEvent::SelectTarget,
            );
            let _ = reduce_registry(&mut self.panes, event);
        }
        self.sync_live_pane();
    }

    /// Sample the active target's live-pane availability into the controller.
    /// This runs after every event and pane transition, so it feeds the reducer
    /// the current *level*; the reducer detects the edge and stays inert on an
    /// unchanged level (see [`AppEvent::LivePaneAvailability`]). That keeps an
    /// overlay opened in the same batch (quit confirmation, PR / Preview) and
    /// the Ctrl-C grace from being clobbered by the next sample.
    fn sync_live_pane(&mut self) {
        self.ensure_open_root_surface_selection();
        self.reconcile_interrupted_removal_confirmation();
        // A target that owns any tab shows its tab strip, so the action
        // launcher steps aside and a non-live tab (an interrupted Agent history)
        // can be selected and resumed. This is sampled *before* the live level so
        // that losing the last live pane can consult a current tab level and keep
        // a surviving history tab's strip in front.
        let _ = update(
            &mut self.state,
            AppEvent::PaneTabAvailability {
                available: self.panes.active_pane().has_tabs(),
                error: self.panes.active_pane().error().map(str::to_owned),
            },
        );
        // Any active target with a live tab — a session or the workspace root —
        // carries the live signal; the pane registry is keyed uniformly.
        let live = if self.state.workspace_drawer_open() {
            self.focused_terminal().is_some()
        } else {
            self.panes
                .active_pane()
                .tabs()
                .iter()
                .any(|tab| matches!(tab, PaneTab::Live(_)))
        };
        let _ = update(&mut self.state, AppEvent::LivePaneAvailability(live));
    }

    fn reconcile_interrupted_removal_confirmation(&mut self) {
        let remains_unresumable =
            self.interrupted_removal_confirmation
                .as_ref()
                .is_some_and(|confirmation| {
                    self.interrupted_pane_for(confirmation.target, confirmation.tab.continuation)
                        .is_some_and(|pane| !pane.tab.resumable())
                });
        if self.interrupted_removal_confirmation.is_some() && !remains_unresumable {
            self.interrupted_removal_confirmation = None;
            self.material_revision = self.material_revision.saturating_add(1);
        }
    }

    // 注入された port をそのまま受け取る composition 境界で、束ねると呼び手が構造体を組むだけになる。
    #[allow(clippy::too_many_arguments)]
    /// Build the Home frame from the controller state, pane strip, and the
    /// per-frame projection material the shell polls (metrics, git diffs, live
    /// terminal viewport). This is the only render path for the controller
    /// runtime.
    #[must_use]
    pub fn render(
        &self,
        height: usize,
        width: usize,
        workspace_name: &str,
        sessions: &[ProjectedSession],
        metrics: Option<DaemonMetrics>,
        git_diffs: &BTreeMap<SessionId, GitDiff>,
        terminal_view: Option<TerminalViewProjection>,
    ) -> Vec<String> {
        let root_terminal_projection = self.root_terminal_projection(terminal_view.as_ref());
        let home_terminal_view = if self.state.root_terminal_drawer_open() {
            None
        } else {
            terminal_view
        };
        let projection = HomeProjection::from_state(&self.state, workspace_name, sessions)
            .with_pane(self.preview_pane())
            .with_interrupted_history(self.preview_interrupted_history())
            .with_metrics(metrics)
            .with_git_diffs(git_diffs)
            .with_terminal_view(home_terminal_view)
            .with_director_drawer(self.director_projection.clone())
            .with_director_header_status(self.director_header_status)
            .with_root_terminal_drawer(root_terminal_projection)
            .with_overlay_modals(self.overview_modal.clone(), self.closeup_modal.clone());
        render_home(height, width, &projection)
    }

    /// Presentation material for the bottom root-terminal drawer.
    #[must_use]
    pub fn root_terminal_projection(
        &self,
        terminal_view: Option<&TerminalViewProjection>,
    ) -> RootTerminalDrawerProjection {
        if !self.state.root_terminal_drawer_open() {
            return RootTerminalDrawerProjection::default();
        }
        let pane = self.panes.pane(Target::Root(self.state.workspace()));
        let mut number = 0usize;
        let tabs = pane
            .into_iter()
            .flat_map(PaneState::tabs)
            .filter(|tab| root_tab_is_terminal(tab))
            .map(|tab| {
                number += 1;
                let label = match tab {
                    PaneTab::InterruptedTerminal(interrupted) => match interrupted.resuming {
                        Some(_) => format!("Terminal {number} (resuming)"),
                        None => format!("Terminal {number} (interrupted)"),
                    },
                    _ => format!("Terminal {number}"),
                };
                RootTerminalTabProjection {
                    label,
                    selected: pane.is_some_and(|pane| {
                        matches!(pane.selected(), PaneSelection::Tab(selected) if PaneTab::selection(tab) == *selected)
                    }),
                    pending: matches!(tab, PaneTab::Pending(_)),
                }
            })
            .collect();
        RootTerminalDrawerProjection {
            focused: self.state.workspace_drawer_focus() == Some(WorkspaceDrawerFocus::Terminal),
            terminal_view: terminal_view.cloned(),
            interrupted_history: self.root_terminal_interrupted_history(),
            tabs,
            pending: pane.is_some_and(|pane| {
                pane.tabs().iter().any(|tab| {
                    matches!(tab, PaneTab::Pending(pending) if pending.kind == PaneKind::Terminal)
                })
            }),
            feedback: pane.and_then(PaneState::error).map(str::to_owned),
            full_height: self.state.root_terminal_full_height(),
        }
    }
}

fn interrupted_terminal_ref_for_pane(pane: &PaneState) -> Option<TerminalRef> {
    let PaneSelection::Tab(selected) = pane.selected() else {
        return None;
    };
    pane.tabs().iter().find_map(|tab| match (selected, tab) {
        (TabSelection::Interrupted(continuation), PaneTab::Interrupted(interrupted))
            if interrupted.tab.continuation == *continuation =>
        {
            Some(interrupted.tab.last_terminal.clone())
        }
        (
            TabSelection::InterruptedTerminal(continuation),
            PaneTab::InterruptedTerminal(interrupted),
        ) if interrupted.tab.continuation == *continuation => {
            Some(interrupted.tab.last_terminal.clone())
        }
        _ => None,
    })
}

fn root_tab_is_terminal(tab: &PaneTab) -> bool {
    match tab {
        PaneTab::Pending(pending) | PaneTab::Ready(pending) => pending.kind == PaneKind::Terminal,
        PaneTab::Live(live) => live.kind == PaneKind::Terminal,
        PaneTab::InterruptedTerminal(_) => true,
        PaneTab::Interrupted(_) => false,
    }
}

fn terminal_belongs_to_target(
    terminal: &TerminalRef,
    target: Target,
    workspace: WorkspaceId,
) -> bool {
    terminal.workspace_id == workspace && terminal.session_id == target.session_id()
}

#[cfg(test)]
mod tests {
    use super::{
        AgentResumeRelation, CloseOutcome, InterruptedTab, PaneEvent, PaneKind, PaneRegistryEffect,
        PaneRestoreTarget, PaneTab, ResumeRejection, RootTerminalDrawerProjection,
        RootTerminalTabProjection, TabSelection, WorkspaceRuntime, root_tab_is_terminal,
    };
    use crate::presentation::views::workspace::TerminalViewProjection;
    use crate::usecase::application::Key;
    use crate::usecase::application::controller::{
        AppEvent, AppKey, BackendEvent, DirectorNew, DirectorRoute, Effect, HomeMode, Overlay,
        Route, Selection, TabDirection, Target, WorkspaceDrawerFocus,
    };
    use crate::usecase::application::pane::{
        InterruptedPane, LivePane, PaneEffect, PaneRegistry, PaneRegistryEvent, PaneSelection,
        PendingPane, reduce_registry,
    };
    use crate::usecase::terminal_input::LiveTerminalAction;
    use chrono::Utc;
    use std::collections::BTreeMap;
    use usagi_core::domain::agent::{
        AgentInventory, AgentRuntimeInventoryItem, AgentRuntimeInventoryState, ProviderResumeReason,
    };
    use usagi_core::domain::id::{
        AgentContinuationRef, AgentRuntimeId, AgentRuntimeRef, DaemonGeneration, OperationId,
        SessionId, TerminalId, TerminalRef, WorkspaceId, WorktreeId,
    };
    use usagi_core::domain::session_lifecycle::{AgentPhase, SessionLifecycle};
    use usagi_core::domain::settings::{AvailableModels, DefaultModel, ModalSelectionMode};

    #[test]
    fn pending_pane_completion_preserves_artifacts_and_their_input_owner() {
        use crate::usecase::application::controller::SidebarPointerTarget;
        use usagi_core::domain::id::{DaemonGeneration, TerminalId, WorktreeId};
        for keyboard in [false, true] {
            let workspace = WorkspaceId::new();
            let session = SessionId::new();
            let target = Target::Session(session);
            let operation = OperationId::new();
            let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
            let _ = runtime.apply_event(AppEvent::Key(AppKey::Enter));
            let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
            let event = if keyboard {
                AppEvent::Key(AppKey::OpenArtifacts)
            } else {
                AppEvent::Pointer {
                    target: Some(SidebarPointerTarget::Artifacts(session)),
                    at: std::time::Duration::ZERO,
                }
            };
            let _ = runtime.apply_event(event);
            assert!(!runtime.pane_completion_will_focus(operation));
            let overlay = runtime.state().preview_overlay().cloned().unwrap();
            let _ = runtime.complete_pane_focus_if_uninterrupted(
                target,
                operation,
                TerminalRef {
                    daemon_generation: DaemonGeneration::new(),
                    terminal_id: TerminalId::new(),
                    workspace_id: workspace,
                    session_id: Some(session),
                    worktree_id: WorktreeId::new(),
                },
            );
            assert_eq!(runtime.state().overlay(), Some(Overlay::Preview));
            assert_eq!(runtime.state().preview_overlay(), Some(&overlay));
            assert!(!runtime.wants_live_input());
            let _ = runtime.apply_event(AppEvent::Key(AppKey::Escape));
            assert!(runtime.wants_live_input());
        }
    }

    #[test]
    fn effective_prompt_mode_is_used_for_both_workspace_modals() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = WorkspaceRuntime::with_selection_mode(
            workspace,
            vec![session],
            ModalSelectionMode::Prompt,
        );

        let _ = runtime.apply_event(AppEvent::Key(AppKey::OpenOverview));
        assert_eq!(
            runtime.overview_modal().unwrap().selection_mode(),
            ModalSelectionMode::Prompt
        );
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Escape));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::OpenCloseupOverlay));
        assert_eq!(
            runtime.closeup_modal().unwrap().selection_mode(),
            ModalSelectionMode::Prompt
        );
    }

    fn terminal_ref(workspace: WorkspaceId, session: SessionId) -> TerminalRef {
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: WorktreeId::new(),
        }
    }

    fn root_terminal_ref(workspace: WorkspaceId) -> TerminalRef {
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        }
    }

    /// Drive the runtime into Closeup with the given session active.
    fn closeup_on(workspace: WorkspaceId, session: SessionId) -> WorkspaceRuntime {
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        // A single session is selected and active from the start; Enter activates
        // it into Closeup.
        let _ = runtime.handle_key(Key::Enter); // activate → Closeup
        assert_eq!(runtime.state().active(), Some(session));
        assert!(matches!(
            runtime.state().route(),
            Route::Home(HomeMode::Closeup)
        ));
        // Modal-focused tests opt in explicitly; entering Closeup itself leaves
        // the empty pane visible.
        let _ = runtime.handle_key(Key::Enter);
        runtime
    }

    /// Open the Overview palette from a fresh runtime and confirm its persisted
    /// modal exists.
    fn overview_on(workspace: WorkspaceId) -> WorkspaceRuntime {
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        let _ = runtime.handle_key(Key::Char(':'));
        assert_eq!(runtime.state().overlay(), Some(Overlay::Overview));
        assert!(runtime.overview_modal().is_some());
        runtime
    }

    #[test]
    fn question_mark_remains_text_inside_an_existing_command_palette() {
        let mut runtime = overview_on(WorkspaceId::new());
        let _ = runtime.handle_key(Key::Char('?'));
        assert_eq!(runtime.state().overlay(), Some(Overlay::Overview));
        assert_eq!(runtime.overview_modal().unwrap().input(), "?");
    }

    #[test]
    fn palette_wakeups_preserve_drafts_selection_and_material_revision() {
        let workspace = WorkspaceId::new();
        for mut runtime in [
            overview_on(workspace),
            closeup_on(workspace, SessionId::new()),
        ] {
            let _ = runtime.handle_key(Key::Paste("agent".to_owned()));
            let _ = runtime.handle_key(Key::SelectHome);
            let overview = runtime.overview_modal().cloned();
            let closeup = runtime.closeup_modal().cloned();
            let selected = runtime.state().selected();
            let overlay = runtime.state().overlay();
            let revision = runtime.material_key();

            for key in [Key::Other, Key::Resize] {
                assert_eq!(runtime.handle_key(key), [] as [Effect; 0]);
                assert_eq!(runtime.overview_modal(), overview.as_ref());
                assert_eq!(runtime.closeup_modal(), closeup.as_ref());
                assert_eq!(runtime.state().selected(), selected);
                assert_eq!(runtime.state().overlay(), overlay);
                assert_eq!(runtime.material_key(), revision);
            }
        }
    }

    fn type_str(runtime: &mut WorkspaceRuntime, text: &str) {
        for character in text.chars() {
            let _ = runtime.handle_key(Key::Char(character));
        }
    }

    #[test]
    fn overview_palette_runs_a_typed_command_through_the_reducer() {
        let workspace = WorkspaceId::new();
        let mut runtime = overview_on(workspace);
        // Typing edits the palette, not the hidden sidebar cursor.
        let before = runtime.state().selected();
        let _ = runtime.handle_key(Key::Down); // candidate move, not sidebar move
        type_str(&mut runtime, "session list");
        assert_eq!(runtime.state().selected(), before);
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::RefreshSessions { .. })),
            "{effects:?}"
        );
        // A submitted command closes the palette and drops its modal.
        assert_eq!(runtime.state().overlay(), None);
        assert!(runtime.overview_modal().is_none());
    }

    #[test]
    fn overview_palette_creates_a_session() {
        let workspace = WorkspaceId::new();
        let mut runtime = overview_on(workspace);
        type_str(&mut runtime, "session create feature-x");
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::CreateSession { .. })),
            "{effects:?}"
        );
    }

    #[test]
    fn overview_editing_keys_move_the_caret_and_filter_without_touching_the_sidebar() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        let _ = runtime.handle_key(Key::Char(':'));
        let before = runtime.state().selected();
        type_str(&mut runtime, "roles");
        let _ = runtime.handle_key(Key::Backspace); // "role"
        let _ = runtime.handle_key(Key::Left); // caret motion
        let _ = runtime.handle_key(Key::Right);
        let _ = runtime.handle_key(Key::Tab); // complete → "roles"
        let _ = runtime.handle_key(Key::Up); // no history yet → candidate move
        let _ = runtime.handle_key(Key::Down);
        assert_eq!(runtime.state().selected(), before);
        assert_eq!(runtime.overview_modal().unwrap().input(), "roles");
    }

    #[test]
    fn overview_palette_selects_and_replaces_with_emacs_and_shift_keys() {
        let workspace = WorkspaceId::new();
        let mut runtime = overview_on(workspace);
        type_str(&mut runtime, "roles");
        // Ctrl-A/Ctrl-E move the caret to the line edges without opening a session.
        let _ = runtime.handle_key(Key::LineStart);
        assert_eq!(runtime.overview_modal().unwrap().cursor(), 0);
        let _ = runtime.handle_key(Key::LineEnd);
        assert_eq!(runtime.overview_modal().unwrap().cursor(), 5);
        // Home/End behave the same inside the focused palette.
        let _ = runtime.handle_key(Key::Home);
        assert_eq!(runtime.overview_modal().unwrap().cursor(), 0);
        let _ = runtime.handle_key(Key::End);
        // Shift+Home selects the whole line; Delete drops the selection.
        let _ = runtime.handle_key(Key::SelectHome);
        assert_eq!(runtime.overview_modal().unwrap().selection(), Some((0, 5)));
        let _ = runtime.handle_key(Key::Delete);
        assert_eq!(runtime.overview_modal().unwrap().input(), "");
        // Shift+arrow / Shift+End extend a fresh selection.
        type_str(&mut runtime, "abc");
        let _ = runtime.handle_key(Key::Home);
        let _ = runtime.handle_key(Key::SelectRight);
        assert_eq!(runtime.overview_modal().unwrap().selection(), Some((0, 1)));
        let _ = runtime.handle_key(Key::SelectEnd);
        assert_eq!(runtime.overview_modal().unwrap().selection(), Some((0, 3)));
        let _ = runtime.handle_key(Key::SelectLeft);
        assert_eq!(runtime.overview_modal().unwrap().selection(), Some((0, 2)));
        // The sidebar never moved while the palette owned every key.
        assert_eq!(runtime.state().overlay(), Some(Overlay::Overview));
    }

    #[test]
    fn overview_paste_replaces_the_selection_at_the_caret() {
        let mut runtime = overview_on(WorkspaceId::new());
        type_str(&mut runtime, "abc");
        let _ = runtime.handle_key(Key::Home);
        let _ = runtime.handle_key(Key::SelectRight);
        let _ = runtime.handle_key(Key::Paste("貼\n付".to_owned()));

        let modal = runtime.overview_modal().unwrap();
        assert_eq!(modal.input(), "貼付bc");
        assert_eq!(modal.cursor(), "貼付".len());
        assert_eq!(modal.selection(), None);
    }

    #[test]
    fn overview_history_recall_survives_an_invalid_submit() {
        let workspace = WorkspaceId::new();
        let mut runtime = overview_on(workspace);
        // An unknown command keeps the palette open and records the submission.
        type_str(&mut runtime, "zzz");
        let _ = runtime.handle_key(Key::Enter);
        assert_eq!(runtime.state().overlay(), Some(Overlay::Overview));
        // Clear the draft, then Up recalls the recorded command.
        for _ in 0..3 {
            let _ = runtime.handle_key(Key::Backspace);
        }
        let _ = runtime.handle_key(Key::Up);
        assert_eq!(runtime.overview_modal().unwrap().input(), "zzz");
        // Down walks history forward again.
        let _ = runtime.handle_key(Key::Down);
    }

    #[test]
    fn overview_escape_closes_the_palette() {
        let workspace = WorkspaceId::new();
        let mut runtime = overview_on(workspace);
        let effects = runtime.handle_key(Key::Escape);
        assert_eq!(effects, [] as [Effect; 0]);
        assert_eq!(runtime.state().overlay(), None);
        assert!(runtime.overview_modal().is_none());
    }

    #[test]
    fn overview_reserved_keys_fall_through_to_the_reducer() {
        let workspace = WorkspaceId::new();
        let mut runtime = overview_on(workspace);
        // Ctrl-C is swallowed by the open overlay; passthrough yields nothing.
        assert_eq!(runtime.handle_key(Key::Quit), [] as [Effect; 0]);
        assert_eq!(
            runtime.handle_key(Key::Passthrough(vec![0x1b])),
            [] as [Effect; 0]
        );
        assert_eq!(runtime.state().overlay(), Some(Overlay::Overview));
    }

    #[test]
    fn closeup_arrows_move_the_selection_and_wrap_in_both_directions() {
        let mut runtime = closeup_on(WorkspaceId::new(), SessionId::new());
        let count = runtime.closeup_modal().unwrap().actions().len();
        assert!(count > 1);
        assert_eq!(runtime.closeup_modal().unwrap().selected(), 0);
        assert_eq!(runtime.handle_key(Key::Up), [] as [Effect; 0]);
        assert_eq!(runtime.closeup_modal().unwrap().selected(), count - 1);
        assert_eq!(runtime.handle_key(Key::Up), [] as [Effect; 0]);
        assert_eq!(runtime.closeup_modal().unwrap().selected(), count - 2);
        assert_eq!(runtime.handle_key(Key::Down), [] as [Effect; 0]);
        assert_eq!(runtime.closeup_modal().unwrap().selected(), count - 1);
        assert_eq!(runtime.handle_key(Key::Down), [] as [Effect; 0]);
        assert_eq!(runtime.closeup_modal().unwrap().selected(), 0);
        assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
    }

    #[test]
    fn closeup_modal_launches_an_agent_by_default() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
        assert!(runtime.closeup_modal().is_some());
        // The default action is `agent`; Enter launches it for the active session.
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::LaunchAgent { .. })),
            "{effects:?}"
        );
        // Submitting closes the action modal; the edge-triggered live-pane level
        // no longer re-opens it while the launched pane is still pending.
        assert_eq!(runtime.state().overlay(), None);
        assert!(runtime.closeup_modal().is_none());
    }

    #[test]
    fn a_refused_closeup_submission_shows_its_reason_in_the_still_open_modal() {
        // A refusal produces no effect and leaves the overlay open. Without the
        // reducer's message reaching the modal, Enter looked like a dead key and
        // the user could only conclude that the Agent would not start.
        let mut runtime = closeup_on(WorkspaceId::new(), SessionId::new());
        runtime.set_agent_models(AvailableModels::default(), DefaultModel::OpenAi);
        assert!(runtime.closeup_modal().unwrap().error().is_none());

        let effects = runtime.handle_key(Key::Enter);
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
        assert_eq!(
            runtime.closeup_modal().unwrap().error(),
            Some("the configured agent CLI is not installed")
        );

        // Editing the input clears the stale reason.
        let _ = runtime.handle_key(Key::Char('c'));
        assert!(runtime.closeup_modal().unwrap().error().is_none());

        // An accepted submission closes the overlay, so no reason can linger.
        runtime.set_agent_models(AvailableModels::all(), DefaultModel::OpenAi);
        let _ = runtime.handle_key(Key::Backspace);
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::LaunchAgent { .. })),
            "{effects:?}"
        );
        assert!(runtime.closeup_modal().is_none());
    }

    #[test]
    fn agent_model_policy_reaches_the_reducer_and_an_open_closeup_modal() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);

        // A policy applied while Closeup is open re-projects the live modal, so
        // its `-m` picker follows a newly saved setting immediately.
        runtime.set_agent_models(AvailableModels::new([DefaultModel::Agy]), DefaultModel::Agy);
        assert_eq!(
            runtime.state().available_models(),
            AvailableModels::new([DefaultModel::Agy])
        );
        assert_eq!(runtime.state().default_model(), DefaultModel::Agy);
        let modal = runtime.closeup_modal().unwrap().clone();
        assert_eq!(
            modal.with_agent_models(AvailableModels::new([DefaultModel::Agy]), DefaultModel::Agy),
            *runtime.closeup_modal().unwrap()
        );

        // Right expands the `agent` row into the single installed choice and
        // Enter launches that profile.
        let _ = runtime.handle_key(Key::Right);
        assert_eq!(
            runtime.closeup_modal().unwrap().submission(),
            "agent -m agy"
        );
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::LaunchAgent { profile: Some(profile), .. }
                    if profile.as_str() == "agy"
            )),
            "{effects:?}"
        );
    }

    #[test]
    fn configured_agent_models_reproject_an_open_closeup_modal() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        runtime.set_agent_models(AvailableModels::new([DefaultModel::Agy]), DefaultModel::Agy);

        let configured = crate::usecase::agent_command::ConfiguredAgentModels::new([(
            DefaultModel::Agy,
            vec![
                usagi_core::domain::agent::ModelSelector::new("gemini-2.5-pro")
                    .expect("valid model selector"),
            ],
        )]);
        runtime.set_configured_agent_models(configured);

        let _ = runtime.handle_key(Key::Right);
        let _ = runtime.handle_key(Key::Down);
        assert_eq!(
            runtime.closeup_modal().unwrap().submission(),
            "agent -m agy:gemini-2.5-pro"
        );
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::LaunchAgent {
                    profile: Some(profile),
                    model: Some(model),
                    ..
                } if profile.as_str() == "agy" && model.as_str() == "gemini-2.5-pro"
            )),
            "{effects:?}"
        );
    }

    #[test]
    fn closeup_modal_opens_a_terminal_and_closes_a_session() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();

        // Select by name so adding a later command cannot change this target.
        let mut runtime = closeup_on(workspace, session);
        type_str(&mut runtime, "terminal");
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::OpenTerminal { .. })),
            "{effects:?}"
        );

        // Select `close` by name, independent of the registry's ordering.
        let mut runtime = closeup_on(workspace, session);
        type_str(&mut runtime, "close");
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::RemoveSession { .. })),
            "{effects:?}"
        );
    }

    #[test]
    fn closeup_editing_keys_drive_the_modal_without_moving_the_sidebar() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        let selected_row = runtime.state().selected();
        // Typing filters the action list; expand/collapse and completion edit the
        // modal in place.
        let _ = runtime.handle_key(Key::Down); // close
        let _ = runtime.handle_key(Key::Right); // expand subcommands
        let _ = runtime.handle_key(Key::Left); // collapse
        type_str(&mut runtime, "ter");
        let _ = runtime.handle_key(Key::Tab); // complete → terminal
        let _ = runtime.handle_key(Key::Backspace);
        assert!(matches!(runtime.state().selected(), Selection::Target(_)));
        assert_eq!(runtime.state().selected(), selected_row);
        // The modal persists across the edits (no live pane keeps it the surface).
        assert!(runtime.closeup_modal().is_some());
        let effects = runtime.handle_key(Key::Escape);
        assert_eq!(effects, [] as [Effect; 0]);
    }

    #[test]
    fn closeup_prompt_caret_uses_home_end_and_shift_selection() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        // Left/Right drive the action picker here, so caret motion is Home/End
        // (and emacs Ctrl-A/Ctrl-E); selection extends with Shift+arrow.
        type_str(&mut runtime, "close");
        let _ = runtime.handle_key(Key::LineStart);
        assert_eq!(runtime.closeup_modal().unwrap().selection(), None);
        let _ = runtime.handle_key(Key::SelectEnd);
        assert_eq!(runtime.closeup_modal().unwrap().selection(), Some((0, 5)));
        let _ = runtime.handle_key(Key::Delete);
        // Home / SelectRight / SelectLeft / LineEnd all reach the prompt input.
        type_str(&mut runtime, "abc");
        let _ = runtime.handle_key(Key::Home);
        let _ = runtime.handle_key(Key::SelectRight);
        assert_eq!(runtime.closeup_modal().unwrap().selection(), Some((0, 1)));
        let _ = runtime.handle_key(Key::End);
        let _ = runtime.handle_key(Key::SelectLeft);
        assert_eq!(runtime.closeup_modal().unwrap().selection(), Some((2, 3)));
        let _ = runtime.handle_key(Key::SelectHome);
        let _ = runtime.handle_key(Key::LineEnd);
        assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
    }

    #[test]
    fn closeup_paste_replaces_the_selection_at_the_caret() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        type_str(&mut runtime, "abc");
        let _ = runtime.handle_key(Key::Home);
        let _ = runtime.handle_key(Key::SelectRight);
        let _ = runtime.handle_key(Key::Paste("貼\n付".to_owned()));

        let modal = runtime.closeup_modal().unwrap();
        assert_eq!(modal.input(), "貼付bc");
        assert_eq!(modal.cursor(), "貼付".len());
        assert_eq!(modal.selection(), None);
    }

    #[test]
    fn closeup_reserved_keys_fall_through_to_the_reducer() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        // Ctrl-Q stays swallowed by the open overlay and raw passthrough is inert;
        // neither leaves the Closeup action modal (unlike Escape / Ctrl-C).
        assert_eq!(runtime.handle_key(Key::CtrlQ), [] as [Effect; 0]);
        assert_eq!(
            runtime.handle_key(Key::Passthrough(vec![0x1b])),
            [] as [Effect; 0]
        );
        assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
    }

    /// The real-loop key translation closes only the Closeup action modal on
    /// Escape and Ctrl-C (`Key::Quit`), dropping the persisted modal so its caret
    /// never leaks into the next open.
    #[test]
    fn closeup_modal_escape_and_ctrl_c_return_to_closeup() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        for exit_key in [Key::Escape, Key::Quit] {
            let mut runtime = closeup_on(workspace, session);
            assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
            assert!(runtime.closeup_modal().is_some());
            let effects = runtime.handle_key(exit_key.clone());
            assert!(effects.is_empty(), "{exit_key:?}");
            assert!(
                matches!(runtime.state().route(), Route::Home(HomeMode::Closeup)),
                "{exit_key:?}"
            );
            assert_eq!(runtime.state().overlay(), None, "{exit_key:?}");
            assert!(runtime.closeup_modal().is_none(), "{exit_key:?}");
        }
    }

    #[test]
    fn environment_draft_survives_the_memo_shortcut_until_discard() {
        use crate::usecase::application::controller::NoteCloseChoice;
        use usagi_core::usecase::env::EnvScope;

        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        type_str(&mut runtime, "env");
        let scope = EnvScope::Workspace;
        assert_eq!(
            runtime.handle_key(Key::Enter),
            [Effect::LoadEnvironment { scope }]
        );
        let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::EnvironmentLoaded {
            scope,
            entries: Vec::new(),
            inherited: Vec::new(),
        }));
        let _ = runtime.handle_key(Key::Paste("RUST_LOG=debug".into()));
        let _ = runtime.handle_key(Key::Left);
        let draft = runtime.state().environment_editor().unwrap().clone();
        assert!(draft.is_dirty());

        let memo = Key::Live(LiveTerminalAction::OpenNotes);
        assert_eq!(runtime.handle_key(memo.clone()), [] as [Effect; 0]);
        assert_eq!(runtime.state().overlay(), Some(Overlay::Environment));
        assert_eq!(runtime.state().environment_editor(), Some(&draft));

        let _ = runtime.handle_key(Key::Escape);
        assert_eq!(runtime.handle_key(memo.clone()), [] as [Effect; 0]);
        let editor = runtime.state().environment_editor().unwrap();
        assert_eq!(editor.close_confirm(), Some(NoteCloseChoice::KeepEditing));
        let _ = runtime.handle_key(Key::Char('d'));
        assert!(matches!(
            runtime.handle_key(memo).as_slice(),
            [Effect::LoadNotes { target: Target::Session(id), .. }] if *id == session
        ));
    }

    #[test]
    fn terminal_new_closes_only_the_action_modal_and_returns_to_closeup() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        type_str(&mut runtime, "terminal new");

        assert_eq!(
            runtime.handle_key(Key::Enter),
            vec![Effect::OpenExternalTerminal {
                target: Target::Session(session),
            }]
        );
        assert_eq!(runtime.state().route(), Route::Home(HomeMode::Closeup));
        assert_eq!(runtime.state().overlay(), None);
        assert!(runtime.closeup_modal().is_none());
        assert_eq!(runtime.active_pane().tabs(), []);
    }

    #[test]
    fn terminal_new_from_a_live_pane_modal_returns_input_to_the_pane() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let operation = OperationId::new();
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, operation, terminal.clone());
        let _ = runtime.focus_terminal(target, terminal);
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::OpenCloseupModal));
        assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
        assert!(!runtime.wants_live_input());
        type_str(&mut runtime, "terminal new");

        assert_eq!(
            runtime.handle_key(Key::Enter),
            vec![Effect::OpenExternalTerminal { target }]
        );
        assert_eq!(runtime.state().route(), Route::Home(HomeMode::Closeup));
        assert_eq!(runtime.state().overlay(), None);
        assert!(runtime.closeup_modal().is_none());
        assert!(runtime.wants_live_input());
    }

    #[test]
    fn open_action_overlay_disarms_live_passthrough() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let operation = OperationId::new();
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, operation, terminal.clone());
        let _ = runtime.focus_terminal(target, terminal);
        // A focused live pane owns input until the action modal opens over it.
        assert!(runtime.wants_live_input());
        assert!(runtime.wants_pane_control_input());
        assert!(runtime.wants_right_pane_tab_click());
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::OpenCloseupModal));
        assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
        assert!(runtime.closeup_modal().is_some());
        assert!(!runtime.wants_live_input());
        assert!(!runtime.wants_pane_control_input());
        assert!(!runtime.wants_right_pane_tab_click());
        // Escape dismisses only the forced modal and hands input back to the
        // underlying live Closeup pane.
        let _ = runtime.handle_key(Key::Escape);
        assert!(matches!(
            runtime.state().route(),
            Route::Home(HomeMode::Closeup)
        ));
        assert_eq!(runtime.state().overlay(), None);
        assert!(runtime.closeup_modal().is_none());
        assert!(runtime.wants_live_input());
        assert!(runtime.wants_pane_control_input());
        assert!(runtime.wants_right_pane_tab_click());
    }

    #[test]
    fn render_draws_the_open_overview_palette() {
        let workspace = WorkspaceId::new();
        let mut runtime = overview_on(workspace);
        type_str(&mut runtime, "session");
        let frame = runtime.render(24, 80, "atlas", &[], None, &BTreeMap::new(), None);
        assert!(frame.join("\n").contains("Overview"));
    }

    #[test]
    fn new_starts_on_the_first_session_with_an_empty_pane() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let runtime = WorkspaceRuntime::new(workspace, vec![session]);
        assert_eq!(runtime.state().active(), Some(session));
        assert_eq!(runtime.panes().active(), Some(Target::Session(session)));
        assert_eq!(runtime.active_pane().tabs(), []);
        assert!(!runtime.state().has_live_pane());
        assert!(!runtime.wants_live_input());
    }

    #[test]
    fn empty_home_has_no_active_pane_target() {
        let workspace = WorkspaceId::new();
        let runtime = WorkspaceRuntime::new(workspace, Vec::new());
        assert_eq!(runtime.state().active(), None);
        assert_eq!(runtime.panes().active(), None);
        assert_eq!(runtime.active_pane().tabs(), []);
        assert!(!runtime.state().has_live_pane());
        assert!(!runtime.wants_live_input());
    }

    #[test]
    fn handle_key_moves_selection_and_ignores_passthrough() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        // With no overlay open, a key the Home reducer never consumes (raw
        // passthrough) is dropped before the reducer, and a key it consumes but
        // ignores here (Left, which only moves the Yes/No quit focus) is inert.
        assert_eq!(
            runtime.handle_key(Key::Passthrough(vec![0x1b])),
            [] as [Effect; 0]
        );
        assert_eq!(runtime.handle_key(Key::Left), [] as [Effect; 0]);
        // The single session is already selected; Enter activates it.
        let effects = runtime.handle_key(Key::Enter);
        assert_eq!(effects, [] as [Effect; 0]);
        assert_eq!(runtime.state().active(), Some(session));
        // Passthrough never reaches the reducer.
        assert_eq!(
            runtime.handle_key(Key::Passthrough(vec![0x1b])),
            [] as [Effect; 0]
        );
    }

    #[test]
    fn new_session_row_enter_emits_create_effect() {
        let workspace = WorkspaceId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        // Enter on an empty workspace is neutral. Explicit navigation selects
        // the action row before Enter opens its form.
        assert_eq!(runtime.handle_key(Key::Enter), [] as [Effect; 0]);
        assert_eq!(runtime.state().selected(), Selection::Idle);
        let _ = runtime.handle_key(Key::Down);
        assert_eq!(runtime.state().selected(), Selection::NewSession);
        let _ = runtime.handle_key(Key::Enter); // open create form
        let _ = runtime.handle_key(Key::Char('a'));
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::CreateSession { .. })),
            "{effects:?}"
        );
    }

    /// Garden の click は羽ごとの stable `AgentRuntimeId` を運ぶので、その runtime を
    /// 持つ tab を identity で引き当てる（並び順や label では引かない）。
    #[test]
    fn a_rabbit_resolves_to_the_tab_its_runtime_owns() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let first = terminal_ref(workspace, session);
        let second = terminal_ref(workspace, session);
        let mut runtime = closeup_on(workspace, session);
        let (interaction, revision) = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            interaction,
            revision,
            vec![PaneRestoreTarget {
                target: Target::Session(session),
                panes: vec![
                    LivePane {
                        terminal: first.clone(),
                        kind: PaneKind::Agent,
                    },
                    LivePane {
                        terminal: second.clone(),
                        kind: PaneKind::Agent,
                    },
                ],
                selected: Some(first.clone()),
                selected_interrupted: None,
                interrupted: Vec::new(),
            }],
        ));

        // 起動待ちの placeholder は runtime identity を持たないので、決して一致しない。
        let _ = runtime.request_pane(
            Target::Session(session),
            OperationId::new(),
            PaneKind::Agent,
        );

        // controller が phase を観測した runtime は inventory 無しでも引ける。
        let second_runtime = AgentRuntimeRef {
            agent_runtime_id: AgentRuntimeId::new(),
            terminal: second,
            session_id: Some(session),
        };
        let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::RuntimePhase {
            runtime: second_runtime.clone(),
            phase: AgentPhase::Running,
        }));
        assert_eq!(
            runtime.agent_tab_index(second_runtime.agent_runtime_id, None),
            Some(1)
        );

        // 観測していない runtime は、最新 coherent inventory からだけ引ける。
        let first_runtime = AgentRuntimeRef {
            agent_runtime_id: AgentRuntimeId::new(),
            terminal: first,
            session_id: Some(session),
        };
        assert_eq!(
            runtime.agent_tab_index(first_runtime.agent_runtime_id, None),
            None
        );
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![AgentRuntimeInventoryItem {
                integration: None,
                reported_phase: None,
                operation_id: None,
                agent_id: None,
                launch_provenance: None,
                runtime: first_runtime.clone(),
                continuation: AgentContinuationRef::new(),
                state: AgentRuntimeInventoryState::Live,
                resumed_from: None,
            }],
            resumable: Vec::new(),
        };
        assert_eq!(
            runtime.agent_tab_index(first_runtime.agent_runtime_id, Some(&inventory)),
            Some(0)
        );

        // どの tab も持たない runtime（押した瞬間に終了していた等）は None で、
        // 位置だけが近い無関係な tab を選ばない。起動待ちの placeholder も
        // runtime identity を持たないので一致しない。
        assert_eq!(runtime.agent_tab_index(AgentRuntimeId::new(), None), None);
        let elsewhere = AgentRuntimeRef {
            agent_runtime_id: AgentRuntimeId::new(),
            terminal: terminal_ref(workspace, session),
            session_id: Some(session),
        };
        let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::RuntimePhase {
            runtime: elsewhere.clone(),
            phase: AgentPhase::Running,
        }));
        assert_eq!(
            runtime.agent_tab_index(elsewhere.agent_runtime_id, None),
            None
        );
    }

    /// 中断された会話は live な incarnation を持たないので、lineage で引き当てる。
    #[test]
    fn an_interrupted_rabbit_resolves_through_its_conversation_lineage() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let terminal = terminal_ref(workspace, session);
        let continuation = AgentContinuationRef::new();
        let mut runtime = closeup_on(workspace, session);
        let (interaction, revision) = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            interaction,
            revision,
            vec![PaneRestoreTarget {
                target: Target::Session(session),
                panes: Vec::new(),
                selected: None,
                selected_interrupted: None,
                interrupted: vec![InterruptedTab {
                    continuation,
                    session_id: Some(session),
                    last_terminal: terminal.clone(),
                    provider: None,
                    last_known_phase: None,
                    reason: ProviderResumeReason::ProviderMetadataUnavailable,
                    target: None,
                }],
            }],
        ));
        let interrupted = AgentRuntimeRef {
            agent_runtime_id: AgentRuntimeId::new(),
            terminal,
            session_id: Some(session),
        };
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![AgentRuntimeInventoryItem {
                integration: None,
                reported_phase: None,
                operation_id: None,
                agent_id: None,
                launch_provenance: None,
                runtime: interrupted.clone(),
                continuation,
                state: AgentRuntimeInventoryState::Interrupted,
                resumed_from: None,
            }],
            resumable: Vec::new(),
        };
        assert_eq!(
            runtime.agent_tab_index(interrupted.agent_runtime_id, Some(&inventory)),
            Some(0)
        );
        // lineage を知らずに（inventory 無しで）中断 tab を引き当てることはない。
        assert_eq!(
            runtime.agent_tab_index(interrupted.agent_runtime_id, None),
            None
        );
    }

    #[test]
    fn follow_active_target_switches_the_registry_entry() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let runtime = closeup_on(workspace, session);
        assert_eq!(runtime.panes().active(), Some(Target::Session(session)));
    }

    #[test]
    fn double_click_switches_to_an_append_restored_session_with_live_input_focus() {
        let workspace = WorkspaceId::new();
        let first_session = SessionId::new();
        let second_session = SessionId::new();
        let first_terminal = terminal_ref(workspace, first_session);
        let second_terminal = terminal_ref(workspace, second_session);
        let mut runtime = WorkspaceRuntime::new(workspace, vec![first_session, second_session]);
        let (interaction, revision) = runtime.restore_fence();

        assert!(runtime.append_restore_snapshot(
            interaction,
            revision,
            vec![
                PaneRestoreTarget {
                    target: Target::Session(first_session),
                    panes: vec![LivePane {
                        terminal: first_terminal,
                        kind: PaneKind::Terminal,
                    }],
                    selected: None,
                    selected_interrupted: None,
                    interrupted: Vec::new(),
                },
                PaneRestoreTarget {
                    target: Target::Session(second_session),
                    panes: vec![LivePane {
                        terminal: second_terminal.clone(),
                        kind: PaneKind::Agent,
                    }],
                    selected: None,
                    selected_interrupted: None,
                    interrupted: Vec::new(),
                },
            ],
        ));
        let _ = runtime.apply_event(AppEvent::Resize {
            width: 100,
            height: 30,
        });
        // chrome 2 行 + 1 件目の session 行 3 行の直後が 2 件目の先頭行になる。
        for at in [1_000, 1_100] {
            let _ = runtime.apply_event(AppEvent::Pointer {
                target: Some(
                    crate::usecase::application::controller::SidebarPointerTarget::Row(
                        crate::usecase::application::controller::Selection::Target(
                            Target::Session(second_session),
                        ),
                    ),
                ),
                at: std::time::Duration::from_millis(at),
            });
        }

        assert_eq!(runtime.state().active(), Some(second_session));
        assert_eq!(
            runtime.panes().active(),
            Some(Target::Session(second_session))
        );
        assert_eq!(runtime.focused_terminal(), Some(second_terminal));
        assert!(runtime.wants_live_input());
        assert_eq!(runtime.state().overlay(), None);
    }

    #[test]
    fn pane_lifecycle_tracks_live_availability() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let operation = OperationId::new();

        // A pending placeholder is not yet a live pane.
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        assert!(matches!(
            runtime.active_pane().tabs().first(),
            Some(PaneTab::Pending(_))
        ));
        assert!(!runtime.state().has_live_pane());

        // Completing it promotes the tab and arms live input.
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.complete_pane(target, operation, terminal.clone());
        assert!(matches!(
            runtime.active_pane().tabs().first(),
            Some(PaneTab::Live(_))
        ));
        assert!(runtime.state().has_live_pane());
        assert!(runtime.wants_live_input());

        // The daemon reporting the terminal exit clears the live pane.
        let _ = runtime.exit_pane(target, terminal);
        assert_eq!(runtime.active_pane().tabs(), []);
        assert!(!runtime.state().has_live_pane());
    }

    #[test]
    fn focused_terminal_follows_the_selected_live_tab() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        assert_eq!(runtime.focused_terminal(), None); // no tabs yet

        let operation = OperationId::new();
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        assert_eq!(runtime.focused_terminal(), None); // pending, not live

        let _ = runtime.complete_pane(target, operation, terminal.clone());
        assert_eq!(runtime.focused_terminal(), None); // promoted, not yet focused

        // Completion promotes the tab but does not steal focus; focusing it does.
        let _ = runtime.focus_terminal(target, terminal.clone());
        assert_eq!(runtime.focused_terminal(), Some(terminal));
    }

    /// Drive two sessions into Switch with a live terminal opened on the first,
    /// leaving the cursor on the first row and `first` both active and hovered.
    fn switch_with_a_live_first_session(
        workspace: WorkspaceId,
        first: SessionId,
        second: SessionId,
    ) -> (WorkspaceRuntime, TerminalRef) {
        let mut runtime = WorkspaceRuntime::new(workspace, vec![first, second]);
        let target = Target::Session(first);
        let _ = runtime.handle_key(Key::Enter); // Closeup on the first session
        let operation = OperationId::new();
        let terminal = terminal_ref(workspace, first);
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, operation, terminal.clone());
        let _ = runtime.focus_terminal(target, terminal.clone());
        let _ = runtime.apply_event(AppEvent::Key(AppKey::CtrlO)); // back to Switch
        assert!(matches!(
            runtime.state().route(),
            Route::Home(HomeMode::Switch)
        ));
        assert_eq!(runtime.state().active(), Some(first));
        (runtime, terminal)
    }

    #[test]
    fn session_favorite_key_targets_hover_while_a_live_pane_is_visible() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let (mut runtime, terminal) = switch_with_a_live_first_session(workspace, first, second);
        let _ = runtime.handle_key(Key::Down);
        assert_eq!(
            runtime.handle_key(Key::Char('f')),
            vec![Effect::ToggleSessionFavorite { session: second }]
        );
        assert_eq!(runtime.state().active(), Some(first));
        assert_eq!(runtime.focused_terminal(), Some(terminal));
    }

    #[test]
    fn switch_previews_the_hovered_session_instead_of_the_command_target() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let (mut runtime, terminal) = switch_with_a_live_first_session(workspace, first, second);

        // The cursor still rests on the active session, so the preview is the
        // pane Closeup would operate on.
        assert_eq!(runtime.preview_terminal(), Some(terminal.clone()));
        assert_eq!(runtime.preview_pane().tabs().len(), 1);

        // Hovering the second session previews that session instead. It has
        // never been opened, so its pane is the inert empty one — while the
        // command target, and therefore live input, stays on the first session.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Down));
        assert_eq!(runtime.preview_pane().tabs(), []);
        assert_eq!(runtime.preview_terminal(), None);
        assert_eq!(runtime.state().active(), Some(first));
        assert_eq!(runtime.focused_terminal(), Some(terminal.clone()));

        // The `+ new session` row names no session, so the preview falls back to
        // the command target rather than blanking the pane.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Down));
        assert_eq!(runtime.preview_pane().tabs().len(), 1);
        assert_eq!(runtime.preview_terminal(), Some(terminal.clone()));

        // Hovering the first session again previews its live tab.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Up));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Up));
        assert_eq!(runtime.preview_terminal(), Some(terminal));
    }

    #[test]
    fn a_hovered_session_without_a_live_tab_previews_no_terminal() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let (mut runtime, _) = switch_with_a_live_first_session(workspace, first, second);

        // Give the second session a pending tab: the registry now has an entry
        // for it, but its selection is not a live tab.
        let target = Target::Session(second);
        let _ = runtime.request_pane(target, OperationId::new(), PaneKind::Agent);
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Down));
        assert_eq!(runtime.preview_pane().tabs().len(), 1);
        assert_eq!(runtime.preview_terminal(), None);
    }

    #[test]
    fn an_open_director_drawer_keeps_the_switch_pane_on_the_hovered_session() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let (mut runtime, _) = switch_with_a_live_first_session(workspace, first, second);
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Down)); // hover the second session
        let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleDirectorDrawer));
        assert!(runtime.state().director_drawer_open());

        // The drawer keeps its root terminal as the foreground viewport, while
        // the Switch pane visible behind it continues to describe the hovered
        // session instead of falling back to the managed command target.
        assert_eq!(runtime.preview_terminal(), runtime.focused_terminal());
        assert_eq!(runtime.preview_pane().tabs(), []);
        assert_ne!(runtime.preview_pane().tabs(), runtime.managed_pane().tabs());
    }

    #[test]
    fn failed_pane_drops_the_placeholder_with_a_safe_message() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let operation = OperationId::new();
        let _ = runtime.request_pane(target, operation, PaneKind::Agent);
        let _ = runtime.fail_pane(target, operation, "safe failure".to_owned());
        assert_eq!(runtime.active_pane().tabs(), []);
        assert_eq!(runtime.active_pane().error(), Some("safe failure"));
    }

    #[test]
    fn select_tab_cycles_between_live_tabs() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);

        let first_op = OperationId::new();
        let first = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, first_op, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, first_op, first.clone());
        let second_op = OperationId::new();
        let second = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, second_op, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, second_op, second.clone());

        // Anchor the selection on the first tab, then Next advances to the second.
        let _ = reduce_registry(
            runtime_panes_mut(&mut runtime),
            PaneRegistryEvent::Pane {
                target,
                event: PaneEvent::Select(PaneSelection::Tab(TabSelection::Live(first.clone()))),
            },
        );
        let _ = runtime.select_tab(TabDirection::Next);
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Live(second.clone()))
        );
        // Next again wraps back to the first; Previous returns to the second.
        let _ = runtime.select_tab(TabDirection::Next);
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Live(first))
        );
        let _ = runtime.select_tab(TabDirection::Previous);
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Live(second))
        );
    }

    #[test]
    fn pointer_index_selects_the_exact_stable_tab_identity() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let first_op = OperationId::new();
        let first = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, first_op, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, first_op, first.clone());
        let second_op = OperationId::new();
        let second = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, second_op, PaneKind::Agent);
        let _ = runtime.complete_pane(target, second_op, second);

        assert_eq!(
            runtime.tab_selection_at(0),
            Some(TabSelection::Live(first.clone()))
        );
        assert_eq!(runtime.tab_selection_at(2), None);
        let _ = runtime.select_tab_selection(TabSelection::Live(first.clone()));
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Live(first.clone()))
        );
        assert_eq!(runtime.focused_terminal(), Some(first));
    }

    #[test]
    fn stable_tab_previews_preserve_pending_and_live_identities() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        assert_eq!(runtime.selection_after_select(TabDirection::Next), None);

        let first_operation = OperationId::new();
        let first = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, first_operation, PaneKind::Agent);
        let _ = runtime.complete_pane(target, first_operation, first.clone());
        let pending = OperationId::new();
        let _ = runtime.request_pane(target, pending, PaneKind::Agent);
        let _ = runtime.focus_terminal(target, first.clone());

        assert_eq!(
            runtime.selection_after_select(TabDirection::Next),
            Some(TabSelection::Pending(pending))
        );
        assert_eq!(
            runtime.tab_order_after_reorder(TabDirection::Next),
            (
                vec![
                    TabSelection::Live(first.clone()),
                    TabSelection::Pending(pending)
                ],
                vec![
                    TabSelection::Pending(pending),
                    TabSelection::Live(first.clone())
                ],
            )
        );

        let second = terminal_ref(workspace, session);
        let _ = runtime.complete_pane(target, pending, second.clone());
        let _ = runtime.focus_terminal(target, second);
        assert_eq!(
            runtime.selection_after_select(TabDirection::Previous),
            Some(TabSelection::Live(first))
        );
    }

    #[test]
    fn closing_a_live_tab_selects_the_next_or_previous_stable_slot() {
        for close_first in [true, false] {
            let workspace = WorkspaceId::new();
            let session = SessionId::new();
            let target = Target::Session(session);
            let mut runtime = closeup_on(workspace, session);
            let first = terminal_ref(workspace, session);
            let second = terminal_ref(workspace, session);
            for terminal in [first.clone(), second.clone()] {
                let operation = OperationId::new();
                let _ = runtime.request_pane(target, operation, PaneKind::Agent);
                let _ = runtime.complete_pane(target, operation, terminal);
            }
            let (selected, successor) = if close_first {
                (first, second)
            } else {
                (second, first)
            };
            let _ = runtime.focus_terminal(target, selected.clone());

            assert_eq!(runtime.close_focused_pane().detach, Some(selected));
            assert_eq!(
                runtime.active_pane().selected(),
                &PaneSelection::Tab(TabSelection::Live(successor.clone()))
            );
            assert_eq!(runtime.focused_terminal(), Some(successor));
        }
    }

    #[test]
    fn reorder_tab_moves_the_selected_stable_identity_without_refocusing() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let first = terminal_ref(workspace, session);
        let second = terminal_ref(workspace, session);
        for terminal in [first.clone(), second.clone()] {
            let operation = OperationId::new();
            let _ = runtime.request_pane(target, operation, PaneKind::Agent);
            let _ = runtime.complete_pane(target, operation, terminal);
        }
        let _ = runtime.focus_terminal(target, first.clone());

        let _ = runtime.reorder_tab(TabDirection::Next);
        assert_eq!(runtime.focused_terminal(), Some(first.clone()));
        assert!(matches!(
            runtime.active_pane().tabs(),
            [PaneTab::Live(left), PaneTab::Live(right)]
                if left.terminal == second && right.terminal == first
        ));
        let _ = runtime.reorder_tab(TabDirection::Previous);
        assert!(matches!(
            runtime.active_pane().tabs(),
            [PaneTab::Live(left), PaneTab::Live(right)]
                if left.terminal == first && right.terminal == second
        ));
    }

    #[test]
    fn delayed_restore_changes_nothing_after_newer_interaction() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let first = terminal_ref(workspace, session);
        let second = terminal_ref(workspace, session);
        let discovered = terminal_ref(workspace, session);
        let mut runtime = closeup_on(workspace, session);
        let (dispatched_interaction, dispatched_revision) = runtime.restore_fence();
        for terminal in [first.clone(), second] {
            let operation = OperationId::new();
            let _ = runtime.request_pane(target, operation, PaneKind::Agent);
            let _ = runtime.complete_pane(target, operation, terminal);
        }
        let _ = runtime.focus_terminal(target, first.clone());
        let _ = runtime.reorder_tab(TabDirection::Next);
        let newer_order = runtime.active_pane().tabs().to_vec();

        let accepted = runtime.restore_snapshot(
            dispatched_interaction,
            dispatched_revision,
            vec![PaneRestoreTarget {
                target,
                panes: vec![
                    LivePane {
                        terminal: first.clone(),
                        kind: PaneKind::Agent,
                    },
                    LivePane {
                        terminal: discovered.clone(),
                        kind: PaneKind::Agent,
                    },
                ],
                selected: Some(discovered),
                selected_interrupted: None,
                interrupted: Vec::new(),
            }],
        );

        assert!(!accepted);
        assert_eq!(runtime.focused_terminal(), Some(first));
        assert_eq!(runtime.active_pane().tabs(), newer_order.as_slice());
    }

    #[test]
    fn select_tab_from_target_selection_picks_the_edge_tab() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let first_op = OperationId::new();
        let first = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, first_op, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, first_op, first.clone());
        let second_op = OperationId::new();
        let second = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, second_op, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, second_op, second.clone());

        let reset_to_target = |runtime: &mut WorkspaceRuntime| {
            let _ = reduce_registry(
                runtime_panes_mut(runtime),
                PaneRegistryEvent::Pane {
                    target,
                    event: PaneEvent::Select(PaneSelection::Target(target)),
                },
            );
        };

        // From a target selection, Next picks the first tab and Previous the last.
        reset_to_target(&mut runtime);
        let _ = runtime.select_tab(TabDirection::Next);
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Live(first))
        );
        reset_to_target(&mut runtime);
        let _ = runtime.select_tab(TabDirection::Previous);
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Live(second))
        );
    }

    #[test]
    fn select_tab_without_tabs_is_a_no_op() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        assert_eq!(
            runtime.select_tab(TabDirection::Next),
            [] as [PaneRegistryEffect; 0]
        );
        assert_eq!(
            runtime.select_tab(TabDirection::Previous),
            [] as [PaneRegistryEffect; 0]
        );
    }

    #[test]
    fn close_focused_pane_on_a_live_tab_detaches_and_drops_it() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let operation = OperationId::new();
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, operation, terminal.clone());
        let _ = runtime.focus_terminal(target, terminal.clone());
        assert!(runtime.state().has_live_pane());

        // Closing the focused live tab tells the shell to detach its subscription
        // and removes the tab so no live pane remains.
        let outcome = runtime.close_focused_pane();
        assert_eq!(
            outcome,
            CloseOutcome {
                detach: Some(terminal),
                cancel: None,
            }
        );
        assert_eq!(runtime.active_pane().tabs(), []);
        assert!(!runtime.state().has_live_pane());
    }

    #[test]
    fn close_focused_pane_on_a_pending_tab_cancels_its_launch() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let operation = OperationId::new();
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        // Select the pending placeholder, then close it.
        let _ = runtime.select_tab(TabDirection::Next);
        let outcome = runtime.close_focused_pane();
        assert_eq!(
            outcome,
            CloseOutcome {
                detach: None,
                cancel: Some(operation),
            }
        );
        assert_eq!(runtime.active_pane().tabs(), []);
    }

    #[test]
    fn close_focused_pane_without_a_selected_tab_is_a_no_op() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        assert_eq!(runtime.close_focused_pane(), CloseOutcome::default());
        assert_eq!(runtime.active_pane().tabs(), []);
    }

    #[test]
    fn feedback_without_an_active_target_does_not_create_a_pane() {
        let mut runtime = WorkspaceRuntime::new(WorkspaceId::new(), Vec::new());
        let revision = runtime.panes().revision();
        runtime.surface_focused_pane_feedback("terminal unavailable");
        assert_eq!(runtime.panes().active(), None);
        assert_eq!(runtime.panes().revision(), revision);
        assert!(runtime.active_pane().error().is_none());
    }

    #[test]
    fn on_effect_records_a_terminal_placeholder_for_the_active_session() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        runtime.on_effect(&Effect::OpenTerminal {
            target: Target::Session(session),
            operation_id: OperationId::new(),
            arguments: String::new(),
        });
        // The active session owns a pane strip: the request records a pending
        // placeholder the daemon completion later promotes.
        assert!(matches!(
            runtime.active_pane().tabs().last(),
            Some(PaneTab::Pending(pending)) if pending.kind == PaneKind::Terminal
        ));
    }

    #[test]
    fn live_action_keys_and_events_reduce_through_the_runtime() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        // A resolved Ctrl-O switch returns Closeup to Switch.
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Switch));
        assert!(matches!(
            runtime.state().route(),
            Route::Home(HomeMode::Switch)
        ));
        // Backend/tick events flow through apply_event.
        let _ = runtime.apply_event(AppEvent::Tick);
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Down));
    }

    #[test]
    fn director_live_action_toggles_from_switch_and_closeup_without_pane_drift() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, vec![first, second]);

        let switch_background = (
            runtime.state().route(),
            runtime.state().selected(),
            runtime.state().active(),
            runtime.active_pane().clone(),
        );
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(runtime.state().director_drawer_open());
        let _ = runtime.handle_key(Key::Down);
        // With no conversation selected, Enter stays on Organization instead of opening a blank Console.
        let _ = runtime.handle_key(Key::Enter);
        assert_eq!(
            runtime.state().director_route(),
            DirectorRoute::Organization
        );
        let root_pending = OperationId::new();
        let _ = runtime.request_pane(Target::Root(workspace), root_pending, PaneKind::Agent);
        let _ = runtime.handle_key(Key::Enter);
        assert_eq!(runtime.state().director_route(), DirectorRoute::Console);
        assert_eq!(
            (
                runtime.state().route(),
                runtime.state().selected(),
                runtime.state().active(),
                runtime.panes().pane(Target::Session(first)).cloned(),
            ),
            (
                switch_background.0,
                switch_background.1,
                switch_background.2,
                Some(switch_background.3),
            )
        );
        assert_eq!(runtime.panes().active(), Some(Target::Root(workspace)));
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(!runtime.state().director_drawer_open());

        let _ = runtime.handle_key(Key::Down);
        let _ = runtime.handle_key(Key::Enter);
        let target = Target::Session(second);
        let first_operation = OperationId::new();
        let second_operation = OperationId::new();
        let _ = runtime.request_pane(target, first_operation, PaneKind::Terminal);
        let _ = runtime.request_pane(target, second_operation, PaneKind::Agent);
        let _ = runtime.select_tab(TabDirection::Previous);
        let closeup_background = (
            runtime.state().route(),
            runtime.state().selected(),
            runtime.state().active(),
            runtime.active_pane().clone(),
        );
        assert!(runtime.wants_right_pane_tab_click());

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(runtime.state().director_drawer_open());
        assert_eq!(runtime.state().overlay(), None);
        assert!(!runtime.wants_live_input());
        assert!(runtime.wants_pane_control_input());
        assert!(!runtime.wants_right_pane_tab_click());
        for key in [
            Key::Live(LiveTerminalAction::NextTab),
            Key::Live(LiveTerminalAction::CloseTab),
            Key::Up,
            Key::CtrlQ,
            Key::Char(':'),
        ] {
            assert_eq!(runtime.handle_key(key), [] as [Effect; 0]);
        }
        assert_eq!(
            (
                runtime.state().route(),
                runtime.state().selected(),
                runtime.state().active(),
                runtime.panes().pane(target).cloned(),
            ),
            (
                closeup_background.0,
                closeup_background.1,
                closeup_background.2,
                Some(closeup_background.3.clone()),
            )
        );
        let _ = runtime.handle_key(Key::Escape);
        assert!(runtime.state().director_drawer_open());
        assert_eq!(
            runtime.state().director_route(),
            DirectorRoute::Organization
        );
        let _ = runtime.handle_key(Key::Escape);
        assert!(!runtime.state().director_drawer_open());
        assert_eq!(runtime.active_pane(), &closeup_background.3);
    }

    #[test]
    fn director_back_cancels_the_picker_then_returns_to_organization() {
        let workspace = WorkspaceId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        runtime.set_agent_models(
            AvailableModels::new([DefaultModel::Claude, DefaultModel::OpenAi]),
            DefaultModel::Claude,
        );
        let background = (runtime.state().route(), runtime.active_pane().clone());
        let back = Key::Live(LiveTerminalAction::DirectorBack);

        assert_eq!(
            runtime.handle_key(Key::Live(LiveTerminalAction::Director)),
            [] as [Effect; 0]
        );
        // Enter on empty Organization stays on Organization.
        assert_eq!(runtime.handle_key(Key::Enter), [] as [Effect; 0]);
        assert_eq!(
            runtime.state().director_route(),
            DirectorRoute::Organization
        );
        let root_pending = OperationId::new();
        let _ = runtime.request_pane(Target::Root(workspace), root_pending, PaneKind::Agent);
        assert_eq!(runtime.handle_key(Key::Enter), [] as [Effect; 0]);
        assert_eq!(runtime.state().director_route(), DirectorRoute::Console);
        assert_eq!(
            runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew)),
            [] as [Effect; 0]
        );
        assert_eq!(
            runtime.state().director_new(),
            DirectorNew::Choosing(DefaultModel::Claude)
        );
        assert_eq!(runtime.handle_key(Key::Down), [] as [Effect; 0]);
        assert_eq!(
            runtime.state().director_new(),
            DirectorNew::Choosing(DefaultModel::OpenAi)
        );
        assert_eq!(runtime.handle_key(Key::Up), [] as [Effect; 0]);
        assert_eq!(
            runtime.state().director_new(),
            DirectorNew::Choosing(DefaultModel::Claude)
        );

        assert_eq!(runtime.handle_key(back.clone()), [] as [Effect; 0]);
        assert!(runtime.state().director_drawer_open());
        assert_eq!(runtime.state().director_new(), DirectorNew::Idle);
        assert_eq!(runtime.state().director_route(), DirectorRoute::Console);

        for _ in 0..2 {
            assert_eq!(runtime.handle_key(back.clone()), [] as [Effect; 0]);
            assert!(runtime.state().director_drawer_open());
            assert_eq!(
                runtime.state().director_route(),
                DirectorRoute::Organization
            );
        }
        assert_eq!(runtime.handle_key(Key::Escape), [] as [Effect; 0]);
        assert!(!runtime.state().director_drawer_open());
        assert_eq!(
            (runtime.state().route(), runtime.active_pane().clone()),
            background
        );
    }

    #[test]
    fn director_drawer_routes_picker_navigation_and_swallows_other_keys() {
        let workspace = WorkspaceId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert_eq!(runtime.handle_key(Key::Up), [] as [Effect; 0]);
        assert_eq!(runtime.handle_key(Key::Char('x')), [] as [Effect; 0]);
        assert!(runtime.state().director_drawer_open());
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::DirectorNew));
        assert!(!matches!(runtime.state().director_new(), DirectorNew::Idle));
        assert_eq!(runtime.handle_key(Key::Quit), [] as [Effect; 0]);
        assert!(matches!(runtime.state().director_new(), DirectorNew::Idle));
        assert!(runtime.state().director_drawer_open());
    }

    #[test]
    fn interactive_agent_detection_covers_live_states() {
        let workspace = WorkspaceId::new();
        let target = Target::Root(workspace);
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        let operation = OperationId::new();
        let _ = runtime.request_pane(target, operation, PaneKind::Agent);
        assert!(runtime.has_interactive_root_agent_tabs());
        let terminal = root_terminal_ref(workspace);
        let _ = runtime.complete_pane(target, operation, terminal);
        assert!(runtime.has_interactive_root_agent_tabs());

        let mut ready_runtime = WorkspaceRuntime::new(workspace, Vec::new());
        let ready_operation = OperationId::new();
        let _ = ready_runtime.request_pane(target, ready_operation, PaneKind::Agent);
        ready_runtime.inject_pane_event_for_test(
            target,
            PaneEvent::Resolved {
                operation: ready_operation,
            },
        );
        assert!(ready_runtime.has_interactive_root_agent_tabs());
    }

    #[test]
    fn director_stays_open_when_the_last_interactive_root_agent_disappears() {
        let workspace = WorkspaceId::new();
        let target = Target::Root(workspace);
        let first = root_terminal_ref(workspace);
        let second = root_terminal_ref(workspace);
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        for terminal in [first.clone(), second.clone()] {
            let operation = OperationId::new();
            let _ = runtime.request_pane(target, operation, PaneKind::Agent);
            let _ = runtime.complete_pane(target, operation, terminal);
        }
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(runtime.state().director_drawer_open());

        let _ = runtime.exit_pane(target, first);
        assert!(runtime.state().director_drawer_open());
        let _ = runtime.exit_pane(target, second);
        assert!(runtime.state().director_drawer_open());

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(!runtime.state().director_drawer_open());
    }

    #[test]
    fn director_drawer_hands_foreground_to_agent_only_root_and_back() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let managed = terminal_ref(workspace, session);
        let root_agent = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let root_generic = TerminalRef {
            terminal_id: TerminalId::new(),
            ..root_agent
        };
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        let fence = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            fence.0,
            fence.1,
            vec![
                PaneRestoreTarget {
                    target: Target::Session(session),
                    panes: vec![LivePane {
                        terminal: managed.clone(),
                        kind: PaneKind::Terminal,
                    }],
                    selected: Some(managed.clone()),
                    selected_interrupted: None,
                    interrupted: Vec::new(),
                },
                PaneRestoreTarget {
                    target: Target::Root(workspace),
                    panes: vec![
                        LivePane {
                            terminal: root_agent.clone(),
                            kind: PaneKind::Agent,
                        },
                        LivePane {
                            terminal: root_generic.clone(),
                            kind: PaneKind::Terminal,
                        },
                    ],
                    selected: Some(root_agent.clone()),
                    selected_interrupted: None,
                    interrupted: Vec::new(),
                },
            ],
        ));
        assert_eq!(runtime.focused_terminal(), Some(managed.clone()));

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert_eq!(runtime.panes().active(), Some(Target::Root(workspace)));
        assert_eq!(runtime.focused_terminal(), Some(root_agent));
        assert!(!runtime.wants_live_input());
        let _ = runtime.handle_key(Key::Enter);
        assert!(runtime.wants_live_input());
        assert!(runtime.active_pane().tabs().iter().any(
            |tab| matches!(tab, PaneTab::Live(live) if live.kind == PaneKind::Terminal && live.terminal == root_generic)
        ));
        let before_terminal = runtime.active_pane().tabs().len();
        let _ = runtime.request_pane(
            Target::Root(workspace),
            OperationId::new(),
            PaneKind::Terminal,
        );
        assert_eq!(runtime.active_pane().tabs().len(), before_terminal + 1);
        let before_diff = runtime.active_pane().tabs().len();
        assert_eq!(
            runtime.request_pane(Target::Root(workspace), OperationId::new(), PaneKind::Diff),
            [] as [PaneRegistryEffect; 0]
        );
        assert_eq!(runtime.active_pane().tabs().len(), before_diff);

        let _ = runtime.handle_key(Key::Escape);
        assert!(runtime.state().director_drawer_open());
        assert_eq!(
            runtime.state().director_route(),
            DirectorRoute::Organization
        );
        let _ = runtime.handle_key(Key::Escape);
        assert!(!runtime.state().director_drawer_open());
        assert_eq!(runtime.panes().active(), Some(Target::Session(session)));
        assert_eq!(runtime.focused_terminal(), Some(managed));
    }

    #[test]
    fn bottom_terminal_drawer_selects_root_generic_and_restores_managed_foreground() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let managed = terminal_ref(workspace, session);
        let root_agent = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let root_terminal = TerminalRef {
            terminal_id: TerminalId::new(),
            ..root_agent
        };
        let first_root_agent = TerminalRef {
            terminal_id: TerminalId::new(),
            ..root_agent
        };
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        let fence = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            fence.0,
            fence.1,
            vec![
                PaneRestoreTarget {
                    target: Target::Session(session),
                    panes: vec![LivePane {
                        terminal: managed.clone(),
                        kind: PaneKind::Terminal,
                    }],
                    selected: Some(managed.clone()),
                    selected_interrupted: None,
                    interrupted: Vec::new(),
                },
                PaneRestoreTarget {
                    target: Target::Root(workspace),
                    panes: vec![
                        LivePane {
                            terminal: first_root_agent,
                            kind: PaneKind::Agent,
                        },
                        LivePane {
                            terminal: root_agent.clone(),
                            kind: PaneKind::Agent,
                        },
                        LivePane {
                            terminal: root_terminal.clone(),
                            kind: PaneKind::Terminal,
                        },
                    ],
                    selected: Some(root_agent.clone()),
                    selected_interrupted: None,
                    interrupted: Vec::new(),
                },
            ],
        ));

        let effects = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        assert!(runtime.state().root_terminal_drawer_open());
        assert_eq!(runtime.focused_terminal(), Some(root_terminal.clone()));
        assert_eq!(effects, [] as [Effect; 0]);

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        assert!(!runtime.state().root_terminal_drawer_open());
        assert_eq!(runtime.focused_terminal(), Some(managed));

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(runtime.state().director_drawer_open());
        assert_eq!(runtime.focused_terminal(), Some(root_agent.clone()));

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        assert!(runtime.state().root_terminal_drawer_open());
        assert!(runtime.state().director_drawer_open());
        assert_eq!(runtime.focused_terminal(), Some(root_terminal.clone()));

        // Each drawer toggles independently: Director closes from the Shell
        // and reopens with focus, without closing the Shell.
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(!runtime.state().director_drawer_open());
        assert!(runtime.state().root_terminal_drawer_open());
        assert_eq!(runtime.focused_terminal(), Some(root_terminal.clone()));
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(runtime.state().director_drawer_open());
        assert!(runtime.state().root_terminal_drawer_open());
        assert_eq!(runtime.focused_terminal(), Some(root_agent.clone()));

        // A background Shell may exit while Director owns focus. Empty-drawer
        // cleanup is an explicit close: it must neither steal focus nor replay
        // the user toggle and request a replacement terminal.
        let _ = runtime.exit_pane(Target::Root(workspace), root_terminal);
        assert!(runtime.state().director_drawer_open());
        assert!(!runtime.state().root_terminal_drawer_open());
        assert_eq!(
            runtime.state().workspace_drawer_focus(),
            Some(WorkspaceDrawerFocus::Director)
        );
        assert_eq!(runtime.focused_terminal(), Some(root_agent));
    }

    #[test]
    fn root_terminal_focus_restores_the_last_selected_terminal() {
        let workspace = WorkspaceId::new();
        let root_agent = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let first_terminal = TerminalRef {
            terminal_id: TerminalId::new(),
            ..root_agent
        };
        let second_terminal = TerminalRef {
            terminal_id: TerminalId::new(),
            ..root_agent
        };
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        let fence = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            fence.0,
            fence.1,
            vec![PaneRestoreTarget {
                target: Target::Root(workspace),
                panes: vec![
                    LivePane {
                        terminal: root_agent.clone(),
                        kind: PaneKind::Agent,
                    },
                    LivePane {
                        terminal: first_terminal,
                        kind: PaneKind::Terminal,
                    },
                    LivePane {
                        terminal: second_terminal.clone(),
                        kind: PaneKind::Terminal,
                    },
                ],
                selected: Some(root_agent.clone()),
                selected_interrupted: None,
                interrupted: Vec::new(),
            }],
        ));

        // Choose the second shell, close its drawer, and reopen it. The restored
        // live tab satisfies `open`, so no pending tab can replace the selection.
        assert_eq!(
            runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal)),
            [] as [Effect; 0]
        );
        let _ = runtime.select_tab_selection(TabSelection::Live(second_terminal.clone()));
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        assert_eq!(
            runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal)),
            [] as [Effect; 0]
        );
        assert_eq!(runtime.focused_terminal(), Some(second_terminal.clone()));

        // The same remembered shell wins when both drawers remain visible and
        // focus moves back from Director.
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert_eq!(runtime.focused_terminal(), Some(root_agent));
        let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
            WorkspaceDrawerFocus::Terminal,
        ));
        assert_eq!(runtime.focused_terminal(), Some(second_terminal));
    }

    #[test]
    fn bottom_terminal_drawer_projects_pending_root_request() {
        let workspace = WorkspaceId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::<SessionId>::new());

        assert_eq!(
            runtime.root_terminal_projection(None),
            RootTerminalDrawerProjection::default()
        );
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        let operation = OperationId::new();
        let _ = runtime.request_pane(Target::Root(workspace), operation, PaneKind::Terminal);
        let terminal_view = TerminalViewProjection {
            rows: vec!["starting".to_owned()],
            row_offset: 0,
            total_rows: 1,
            scroll: 0,
            feedback: None,
        };
        assert_eq!(
            runtime.root_terminal_projection(Some(&terminal_view)),
            RootTerminalDrawerProjection {
                focused: true,
                terminal_view: Some(terminal_view.clone()),
                interrupted_history: None,
                tabs: vec![RootTerminalTabProjection {
                    label: "Terminal 1".to_owned(),
                    selected: true,
                    pending: true,
                }],
                pending: true,
                feedback: None,
                full_height: false,
            }
        );
        let rendered = runtime.render(
            24,
            100,
            "demo",
            &[],
            None,
            &BTreeMap::new(),
            Some(terminal_view),
        );
        assert!(
            rendered
                .iter()
                .any(|row| row.contains("Workspace Terminal"))
        );

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Pending(operation))
        );
    }

    #[test]
    fn bottom_terminal_drawer_opens_new_tabs_cycles_terminals_and_closes_when_empty() {
        let workspace = WorkspaceId::new();
        assert!(!root_tab_is_terminal(&PaneTab::Interrupted(
            InterruptedPane {
                tab: interrupted_tab(workspace, SessionId::new(), true),
                resuming: None,
            }
        )));
        let first = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let second = TerminalRef {
            terminal_id: TerminalId::new(),
            ..first
        };
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());
        let fence = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            fence.0,
            fence.1,
            vec![PaneRestoreTarget {
                target: Target::Root(workspace),
                panes: vec![
                    LivePane {
                        terminal: first.clone(),
                        kind: PaneKind::Terminal,
                    },
                    LivePane {
                        terminal: second.clone(),
                        kind: PaneKind::Terminal,
                    },
                ],
                selected: Some(first.clone()),
                selected_interrupted: None,
                interrupted: Vec::new(),
            }],
        ));

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminalFullHeight));
        assert!(runtime.state().root_terminal_full_height());
        assert!(runtime.root_terminal_projection(None).full_height);
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminalFullHeight));
        assert!(!runtime.state().root_terminal_full_height());
        let effects = runtime.handle_key(Key::Live(LiveTerminalAction::NewRootTerminal));
        assert!(matches!(
            effects.as_slice(),
            [Effect::OpenTerminal { target: Target::Root(actual), arguments, .. }]
                if *actual == workspace && arguments == "new"
        ));
        assert_eq!(
            runtime.root_terminal_selection_after_select(TabDirection::Next),
            Some(TabSelection::Live(second.clone()))
        );
        assert_eq!(
            runtime.root_terminal_selection_at(1),
            Some(TabSelection::Live(second.clone()))
        );
        let _ = runtime.select_tab_selection(TabSelection::Live(second.clone()));
        assert_eq!(runtime.focused_terminal(), Some(second.clone()));

        assert_eq!(runtime.close_focused_pane().detach, Some(second));
        assert!(runtime.state().root_terminal_drawer_open());
        assert_eq!(runtime.close_focused_pane().detach, Some(first));
        assert!(!runtime.state().root_terminal_drawer_open());
    }

    #[test]
    fn bottom_terminal_drawer_never_falls_through_to_a_root_agent() {
        let workspace = WorkspaceId::new();
        let root_agent = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let first_terminal = TerminalRef {
            terminal_id: TerminalId::new(),
            ..root_agent
        };
        let second_terminal = TerminalRef {
            terminal_id: TerminalId::new(),
            ..root_agent
        };
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::<SessionId>::new());
        let fence = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            fence.0,
            fence.1,
            vec![PaneRestoreTarget {
                target: Target::Root(workspace),
                panes: vec![
                    LivePane {
                        terminal: root_agent.clone(),
                        kind: PaneKind::Agent,
                    },
                    LivePane {
                        terminal: first_terminal.clone(),
                        kind: PaneKind::Terminal,
                    },
                    LivePane {
                        terminal: second_terminal.clone(),
                        kind: PaneKind::Terminal,
                    },
                ],
                selected: Some(root_agent.clone()),
                selected_interrupted: None,
                interrupted: Vec::new(),
            }],
        ));

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        assert_eq!(runtime.focused_terminal(), Some(first_terminal.clone()));
        assert!(runtime.focused_interrupted().is_none());
        let _ = runtime.exit_pane(Target::Root(workspace), first_terminal);
        assert_eq!(runtime.focused_terminal(), Some(second_terminal.clone()));
        let _ = runtime.exit_pane(Target::Root(workspace), second_terminal);

        assert_eq!(runtime.focused_terminal(), None);
        assert!(!runtime.state().root_terminal_drawer_open());
        assert!(!runtime.wants_live_input());
        assert_eq!(runtime.close_focused_pane(), CloseOutcome::default());
        assert!(runtime
            .panes()
            .pane(Target::Root(workspace))
            .expect("root Agent remains retained")
            .tabs()
            .iter()
            .any(
            |tab| matches!(tab, PaneTab::Live(live) if live.kind == PaneKind::Agent && live.terminal == root_agent)
        ));
        assert_eq!(
            runtime.root_terminal_projection(None),
            RootTerminalDrawerProjection {
                focused: false,
                terminal_view: None,
                interrupted_history: None,
                tabs: Vec::new(),
                pending: false,
                feedback: None,
                full_height: false,
            }
        );
        let rendered = runtime.render(
            20,
            80,
            "workspace",
            &[],
            None,
            &BTreeMap::new(),
            Some(TerminalViewProjection {
                rows: vec!["shell-only output".to_owned()],
                row_offset: 0,
                total_rows: 1,
                scroll: 0,
                feedback: None,
            }),
        );
        assert_eq!(rendered.join("\n").matches("shell-only output").count(), 0);
    }

    #[test]
    fn agent_only_root_cycle_handles_pending_interrupted_and_empty_selection() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let pending = OperationId::new();
        let mut interrupted = interrupted_tab(workspace, session, true);
        interrupted.session_id = None;
        interrupted.last_terminal.session_id = None;
        let continuation = interrupted.continuation;
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::<SessionId>::new());
        let _ = runtime.request_pane(Target::Root(workspace), pending, PaneKind::Agent);
        let fence = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            fence.0,
            fence.1,
            vec![PaneRestoreTarget {
                target: Target::Root(workspace),
                panes: Vec::new(),
                selected: None,
                selected_interrupted: Some(continuation),
                interrupted: vec![interrupted],
            }],
        ));
        let _ = runtime.request_pane(Target::Root(workspace), pending, PaneKind::Agent);
        let _ = reduce_registry(
            &mut runtime.panes,
            PaneRegistryEvent::SelectTarget(Target::Root(workspace)),
        );
        assert_eq!(
            runtime.agent_selection_after_select(TabDirection::Previous),
            Some(TabSelection::Pending(pending))
        );
        let _ = reduce_registry(
            &mut runtime.panes,
            PaneRegistryEvent::Pane {
                target: Target::Root(workspace),
                event: PaneEvent::Select(PaneSelection::Target(Target::Root(workspace))),
            },
        );
        assert_eq!(
            runtime.agent_selection_after_select(TabDirection::Next),
            Some(TabSelection::Pending(pending))
        );
        assert!(
            runtime
                .agent_selection_after_select(TabDirection::Previous)
                .is_some()
        );
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Pending(pending))
        );

        let pending_only = OperationId::new();
        let mut pending_runtime = WorkspaceRuntime::new(workspace, Vec::<SessionId>::new());
        let _ =
            pending_runtime.request_pane(Target::Root(workspace), pending_only, PaneKind::Agent);
        let _ = reduce_registry(
            &mut pending_runtime.panes,
            PaneRegistryEvent::Pane {
                target: Target::Root(workspace),
                event: PaneEvent::Select(PaneSelection::None),
            },
        );
        let _ = pending_runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert_eq!(
            pending_runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Pending(pending_only))
        );

        let mut interrupted = interrupted_tab(workspace, session, true);
        interrupted.session_id = None;
        interrupted.last_terminal.session_id = None;
        let interrupted_continuation = interrupted.continuation;
        let mut interrupted_runtime = WorkspaceRuntime::new(workspace, Vec::<SessionId>::new());
        let _ = reduce_registry(
            &mut interrupted_runtime.panes,
            PaneRegistryEvent::SelectTarget(Target::Root(workspace)),
        );
        let _ = reduce_registry(
            &mut interrupted_runtime.panes,
            PaneRegistryEvent::Pane {
                target: Target::Root(workspace),
                event: PaneEvent::RestoreInterrupted {
                    tabs: vec![interrupted],
                },
            },
        );
        let _ = reduce_registry(
            &mut interrupted_runtime.panes,
            PaneRegistryEvent::Pane {
                target: Target::Root(workspace),
                event: PaneEvent::Select(PaneSelection::None),
            },
        );
        assert!(!interrupted_runtime.has_interactive_root_agent_tabs());
        let _ = interrupted_runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert_eq!(
            interrupted_runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Interrupted(interrupted_continuation))
        );
    }

    #[test]
    fn director_drawer_keeps_managed_closeup_pane_in_the_background_projection() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let managed = terminal_ref(workspace, session);
        let root_agent = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let mut runtime = closeup_on(workspace, session);
        let fence = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            fence.0,
            fence.1,
            vec![
                PaneRestoreTarget {
                    target: Target::Session(session),
                    panes: vec![LivePane {
                        terminal: managed.clone(),
                        kind: PaneKind::Terminal,
                    }],
                    selected: Some(managed.clone()),
                    selected_interrupted: None,
                    interrupted: Vec::new(),
                },
                PaneRestoreTarget {
                    target: Target::Root(workspace),
                    panes: vec![LivePane {
                        terminal: root_agent.clone(),
                        kind: PaneKind::Agent,
                    }],
                    selected: Some(root_agent),
                    selected_interrupted: None,
                    interrupted: Vec::new(),
                },
            ],
        ));

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert_eq!(runtime.panes().active(), Some(Target::Root(workspace)));
        assert_eq!(
            runtime.workspace_drawer_background_terminal(),
            Some(managed)
        );
        let frame = runtime.render(
            24,
            200,
            "workspace",
            &[],
            None,
            &BTreeMap::new(),
            Some(TerminalViewProjection {
                rows: vec!["managed Agent stays visible".to_owned()],
                row_offset: 0,
                total_rows: 1,
                scroll: 0,
                feedback: None,
            }),
        );
        let text = frame.join("\n");
        assert!(text.contains("Terminal"), "{text}");
        assert!(text.contains("managed Agent stays visible"), "{text}");
    }

    #[test]
    fn repeated_root_new_admission_never_mutates_the_managed_pane_registry() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let managed = terminal_ref(workspace, session);
        let mut runtime = closeup_on(workspace, session);
        let managed_operation = OperationId::new();
        let _ = runtime.request_pane(
            Target::Session(session),
            managed_operation,
            PaneKind::Terminal,
        );
        let _ = runtime.complete_pane(Target::Session(session), managed_operation, managed);
        let managed_before = runtime
            .panes()
            .pane(Target::Session(session))
            .unwrap()
            .tabs()
            .to_vec();

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        for _ in 0..2 {
            let operation = OperationId::new();
            let root = TerminalRef {
                daemon_generation: DaemonGeneration::new(),
                terminal_id: TerminalId::new(),
                workspace_id: workspace,
                session_id: None,
                worktree_id: WorktreeId::new(),
            };
            let _ = runtime.request_pane(Target::Root(workspace), operation, PaneKind::Agent);
            let _ = runtime.complete_pane(Target::Root(workspace), operation, root);
        }

        assert_eq!(
            runtime
                .panes()
                .pane(Target::Session(session))
                .unwrap()
                .tabs(),
            managed_before.as_slice()
        );
        assert_eq!(
            runtime
                .panes()
                .pane(Target::Root(workspace))
                .unwrap()
                .tabs()
                .len(),
            2
        );
    }

    #[test]
    fn mismatched_completion_scope_is_rejected_by_both_runtime_entry_points() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Root(workspace);
        let managed_terminal = terminal_ref(workspace, session);
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);

        let direct_operation = OperationId::new();
        let _ = runtime.request_pane(target, direct_operation, PaneKind::Agent);
        assert_eq!(
            runtime.complete_pane(target, direct_operation, managed_terminal.clone(),),
            [] as [PaneRegistryEffect; 0]
        );

        let focus_operation = OperationId::new();
        let _ = runtime.request_pane(target, focus_operation, PaneKind::Agent);
        assert_eq!(
            runtime.complete_pane_focus_if_uninterrupted(target, focus_operation, managed_terminal),
            [] as [PaneRegistryEffect; 0]
        );

        let root_pane = runtime.panes().pane(target).unwrap();
        assert_eq!(root_pane.tabs().len(), 2);
        assert!(
            root_pane
                .tabs()
                .iter()
                .all(|tab| matches!(tab, PaneTab::Pending(_)))
        );
    }

    #[test]
    fn director_restore_selects_interrupted_root_without_resuming() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut history = interrupted_tab(workspace, session, true);
        history.session_id = None;
        history.last_terminal.session_id = None;
        history.target.as_mut().unwrap().session_id = None;
        let continuation = history.continuation;
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        // The drawer can open before its asynchronous inventory observation
        // arrives. Restoring interrupted-only history must establish the real
        // pane selection without relying on another open transition.
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::Director));
        assert!(runtime.state().director_drawer_open());
        let fence = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            fence.0,
            fence.1,
            vec![PaneRestoreTarget {
                target: Target::Root(workspace),
                panes: Vec::new(),
                selected: None,
                selected_interrupted: None,
                interrupted: vec![history],
            }],
        ));
        assert_eq!(
            runtime
                .panes()
                .pane(Target::Root(workspace))
                .expect("the restored root pane exists")
                .selected(),
            &PaneSelection::Tab(TabSelection::Interrupted(continuation)),
            "root history must not need a live Agent to establish selection"
        );

        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Interrupted(continuation))
        );
        assert_eq!(
            runtime.focused_interrupted().map(|tab| tab.continuation),
            Some(continuation)
        );
        assert!(runtime.focused_terminal().is_none());

        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::RootTerminal));
        assert!(runtime.state().director_drawer_open());
        assert!(runtime.focused_interrupted().is_none());

        let _ = runtime.apply_event(AppEvent::WorkspaceDrawerFocused(
            WorkspaceDrawerFocus::Director,
        ));
        assert!(runtime.state().root_terminal_drawer_open());
        assert_eq!(
            runtime.focused_interrupted().map(|tab| tab.continuation),
            Some(continuation)
        );
    }

    #[test]
    fn on_effect_mirrors_pane_effects_and_ignores_the_rest() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);

        // OpenTerminal / LaunchAgent record pending placeholders for their target.
        runtime.on_effect(&Effect::OpenTerminal {
            target: Target::Session(session),
            operation_id: OperationId::new(),
            arguments: String::new(),
        });
        assert!(matches!(
            runtime.active_pane().tabs().last(),
            Some(PaneTab::Pending(pending)) if pending.kind == PaneKind::Terminal
        ));
        let agent_op = OperationId::new();
        runtime.on_effect(&Effect::LaunchAgent {
            workspace,
            session: Some(session),
            operation_id: agent_op,
            profile: None,
            model: None,
        });
        assert!(matches!(
            runtime.active_pane().tabs().last(),
            Some(PaneTab::Pending(pending)) if pending.kind == PaneKind::Agent
        ));
        // A non-pane effect leaves the tabs untouched.
        let before = runtime.active_pane().tabs().len();
        runtime.on_effect(&Effect::RefreshSessions { workspace });
        assert_eq!(runtime.active_pane().tabs().len(), before);

        // SelectTab routes through the tab cycler.
        runtime.on_effect(&Effect::SelectTab {
            direction: TabDirection::Previous,
        });
    }

    #[test]
    fn render_draws_the_controller_home_frame() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let runtime = WorkspaceRuntime::new(workspace, vec![session]);
        let projected = crate::presentation::views::workspace::ProjectedSession {
            branch: "usagi/alpha".into(),
            id: session,
            label: "alpha".to_owned(),
            detail: "fixture".to_owned(),
            cwd: "/work/alpha".into(),
            last_modified: Utc::now(),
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
        };
        let frame = runtime.render(
            20,
            80,
            "atlas",
            std::slice::from_ref(&projected),
            None,
            &BTreeMap::new(),
            None,
        );
        let text = frame.join("\n");
        assert!(!text.contains("atlas"));
        assert!(text.contains("alpha"));
        assert!(text.contains("+ new session"));
    }

    #[test]
    fn tab_selection_maps_every_tab_kind() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let operation = OperationId::new();
        let pending = PendingPane {
            operation,
            target: Target::Session(session),
            kind: PaneKind::Diff,
        };
        assert_eq!(
            PaneTab::selection(&PaneTab::Pending(pending)),
            TabSelection::Pending(operation)
        );
        assert_eq!(
            PaneTab::selection(&PaneTab::Ready(pending)),
            TabSelection::Ready(operation)
        );
        let terminal = terminal_ref(workspace, session);
        assert_eq!(
            PaneTab::selection(&PaneTab::Live(LivePane {
                terminal: terminal.clone(),
                kind: PaneKind::Terminal,
            })),
            TabSelection::Live(terminal)
        );
    }

    /// #352 regression: a Closeup quit confirmation over a live pane must
    /// survive the same-batch live resample `apply_event` performs, otherwise
    /// the only quit path is switching away.
    #[test]
    fn closeup_live_quit_confirmation_survives_live_resample() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);

        // Arm a live pane so Ctrl-C opens the quit confirmation.
        let operation = OperationId::new();
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, operation, terminal);
        assert!(runtime.state().has_live_pane());
        assert_eq!(runtime.state().overlay(), None);

        // Ctrl-C opens the confirmation and the trailing live resample keeps it.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::CtrlC));
        assert_eq!(runtime.state().overlay(), Some(Overlay::QuitConfirmation));

        // It stays operable: a tick resamples live yet keeps it, then 'n' cancels.
        let _ = runtime.apply_event(AppEvent::Tick);
        assert_eq!(runtime.state().overlay(), Some(Overlay::QuitConfirmation));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Char('n')));
        assert_eq!(runtime.state().overlay(), None);

        // Reopening and confirming quit still reaches Detach.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::CtrlC));
        let effects = runtime.apply_event(AppEvent::Key(AppKey::Enter));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Detach))
        );
    }

    /// #352 regression: PR / Preview overlays opened in a non-live Closeup must
    /// not be overwritten by the same-batch (or a later tick's) live resample,
    /// which previously forced `Overlay::Closeup` and stuck the modal.
    #[test]
    fn nonlive_closeup_pr_and_preview_overlays_open_and_close() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        assert!(!runtime.state().has_live_pane());

        // An empty PR request stays hidden. A returned PR opens the overlay,
        // which then stays open across a resampling tick.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::OpenPrs));
        assert_eq!(runtime.state().overlay(), None);
        let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::PullRequestsLoaded {
            target: Target::Session(session),
            revision: 1,
            prs: vec![usagi_core::domain::pr_inventory::PrEntry::new(
                usagi_core::domain::pr_inventory::canonicalize("https://github.com/o/r/pull/41")
                    .unwrap(),
            )],
        }));
        assert_eq!(runtime.state().overlay(), Some(Overlay::Prs));
        let _ = runtime.apply_event(AppEvent::Tick);
        assert_eq!(runtime.state().overlay(), Some(Overlay::Prs));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Escape));
        assert_eq!(runtime.state().overlay(), None);

        // The Preview overlay behaves the same way.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::OpenPreview));
        assert_eq!(runtime.state().overlay(), Some(Overlay::Preview));
        let _ = runtime.apply_event(AppEvent::Tick);
        assert_eq!(runtime.state().overlay(), Some(Overlay::Preview));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Escape));
        assert_eq!(runtime.state().overlay(), None);
    }

    /// #352 regression: the Ctrl-C grace armed by leaving a live pane must not
    /// be cleared by the next tick's resample of the unchanged non-live level.
    #[test]
    fn ctrl_c_grace_survives_a_tick_resample() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);

        // Establish then drop a live pane: leaving it arms the Ctrl-C grace.
        let operation = OperationId::new();
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, operation, PaneKind::Terminal);
        let _ = runtime.complete_pane(target, operation, terminal.clone());
        assert!(runtime.state().has_live_pane());
        let _ = runtime.exit_pane(target, terminal);
        assert!(!runtime.state().has_live_pane());
        assert!(runtime.state().ctrl_c_grace());

        // A tick resamples the unchanged non-live level and must keep the grace.
        let _ = runtime.apply_event(AppEvent::Tick);
        assert!(runtime.state().ctrl_c_grace());
    }

    fn runtime_panes_mut(runtime: &mut WorkspaceRuntime) -> &mut PaneRegistry {
        &mut runtime.panes
    }

    fn strip(line: &str) -> String {
        let mut out = String::new();
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) && c != '[' {
                        break;
                    }
                }
                continue;
            }
            out.push(ch);
        }
        out
    }

    /// Render one Home frame through the runtime and flatten it to plain text.
    fn joined_frame(runtime: &WorkspaceRuntime) -> String {
        runtime
            .render(24, 100, "work", &[], None, &BTreeMap::new(), None)
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Submit the default `agent` action from an open Closeup modal and mirror
    /// the resulting launch into the pane registry as the shell would, returning
    /// the launch operation id.
    fn submit_agent(runtime: &mut WorkspaceRuntime) -> OperationId {
        assert_eq!(runtime.pane_focus_at_request.len(), 0);
        let effects = runtime.handle_key(Key::Enter);
        assert!(
            matches!(effects.as_slice(), [Effect::LaunchAgent { .. }]),
            "Enter submits one LaunchAgent effect: {effects:?}"
        );
        runtime.on_effect(&effects[0]);
        assert_eq!(runtime.pane_focus_at_request.len(), 1);
        *runtime.pane_focus_at_request.keys().next().unwrap()
    }

    // ── R1: pending must not be re-covered by the action modal ───────────────

    #[test]
    fn pending_agent_launch_is_not_covered_by_the_action_modal() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        // The helper explicitly opens the action modal over the empty Closeup.
        assert!(
            joined_frame(&runtime).contains("Closeup:"),
            "the explicitly opened modal is shown while the pane is empty"
        );

        let _ = submit_agent(&mut runtime);
        // Submitting closes the modal and leaves a pending Agent tab. The action
        // modal must not re-open over it every frame (the R1 regression); the
        // pending tab and its wave own the pane.
        assert_eq!(runtime.state().overlay(), None);
        let frame = joined_frame(&runtime);
        assert!(
            !frame.contains("Closeup:"),
            "the pending wave must not be covered by the action modal: {frame}"
        );
        assert!(frame.contains("Agent"), "the pending Agent tab is listed");
    }

    #[test]
    fn failed_launch_restores_the_empty_closeup() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        let operation = submit_agent(&mut runtime);
        assert!(!joined_frame(&runtime).contains("Closeup:"));
        // A failed launch drops the pending tab and reveals the empty pane.
        let _ = runtime.fail_pane(Target::Session(session), operation, "boom".to_owned());
        assert_eq!(runtime.active_pane().tabs(), []);
        assert!(
            joined_frame(&runtime).contains("a: agent / t: terminal / Enter: actions"),
            "the empty Closeup returns once the pane is empty again"
        );
        // The safe failure reason remains visible on the empty Closeup.
        assert_eq!(
            runtime
                .state()
                .notice()
                .map(|notice| notice.message.as_str()),
            Some("boom")
        );
    }

    #[test]
    fn agent_capacity_failure_points_to_the_closeup_recovery_actions() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        let operation = submit_agent(&mut runtime);

        let _ = runtime.fail_pane(
            Target::Session(session),
            operation,
            super::AGENT_CAPACITY_EXHAUSTED.to_owned(),
        );

        assert_eq!(
            runtime.active_pane().error(),
            Some(super::AGENT_CAPACITY_RECOVERY)
        );
        assert!(joined_frame(&runtime).contains(super::AGENT_CAPACITY_RECOVERY));
    }

    #[test]
    fn agent_capacity_failure_keeps_an_existing_live_agent_focused_for_ctrl_d() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let existing_operation = submit_agent(&mut runtime);
        let existing = terminal_ref(workspace, session);
        let _ = runtime.complete_pane_focus_if_uninterrupted(
            target,
            existing_operation,
            existing.clone(),
        );

        let pending_operation = OperationId::new();
        let _ = runtime.request_pane(target, pending_operation, PaneKind::Agent);
        let _ = runtime.select_tab(TabDirection::Next);

        let _ = runtime.fail_pane(
            target,
            pending_operation,
            super::AGENT_CAPACITY_EXHAUSTED.to_owned(),
        );

        assert_eq!(runtime.focused_terminal(), Some(existing));
        assert!(runtime.wants_live_input());
    }

    #[test]
    fn failed_session_with_a_retained_agent_opens_for_ctrl_d_without_launch_access() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        let operation = OperationId::new();
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.request_pane(target, operation, PaneKind::Agent);
        let _ = runtime.complete_pane(target, operation, terminal.clone());
        let _ = runtime.focus_terminal(target, terminal.clone());

        let _ = runtime.apply_event(AppEvent::Backend(BackendEvent::SessionLifecycles(
            BTreeMap::from([(
                session,
                usagi_core::domain::session_lifecycle::SessionLifecycleProjection {
                    lifecycle: SessionLifecycle::Failed,
                    failure_stage: None,
                    failure_summary: None,
                },
            )]),
        )));
        assert_eq!(runtime.state().active(), None);
        assert!(matches!(
            runtime.state().route(),
            Route::Home(HomeMode::Switch)
        ));

        // Enter belongs to the foreground overview, even above a retained pane.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::OpenOverview));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::SubmitOverview(
            "session overview".into(),
        )));
        assert_eq!(runtime.handle_key(Key::Enter), [] as [Effect; 0]);
        assert_eq!(runtime.state().overlay(), Some(Overlay::SessionOverview));
        assert!(!runtime.wants_live_input());
        let _ = runtime.handle_key(Key::Escape);

        assert_eq!(runtime.handle_key(Key::Enter), [] as [Effect; 0]);
        assert_eq!(runtime.state().active(), Some(session));
        assert_eq!(runtime.focused_terminal(), Some(terminal));
        assert!(runtime.wants_live_input());
        assert_eq!(runtime.state().overlay(), None);
        let _ = runtime.handle_key(Key::Live(LiveTerminalAction::OpenCloseupModal));
        assert_eq!(runtime.state().overlay(), Some(Overlay::Closeup));
        assert_eq!(runtime.handle_key(Key::Enter), [] as [Effect; 0]);
        assert_eq!(runtime.state().overlay(), None);
        assert!(runtime.closeup_modal().is_none());
        assert_eq!(runtime.state().route(), Route::Home(HomeMode::Switch));
    }

    // ── R2: completion focus is gated on no later interaction ────────────────

    #[test]
    fn uninterrupted_completion_focuses_the_new_pane() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let operation = submit_agent(&mut runtime);
        let terminal = terminal_ref(workspace, session);
        // No interaction between request and completion → focus the completed tab.
        let _ = runtime.complete_pane_focus_if_uninterrupted(target, operation, terminal.clone());
        assert_eq!(
            runtime.active_pane().selected(),
            &PaneSelection::Tab(TabSelection::Live(terminal))
        );
        assert!(runtime.state().has_live_pane());
    }

    #[test]
    fn interaction_after_launch_cancels_completion_focus() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut runtime = closeup_on(workspace, session);
        let operation = submit_agent(&mut runtime);
        // The user navigates while the pane loads. A late completion still
        // promotes the tab but must not steal focus into it.
        let _ = runtime.handle_key(Key::Down);
        let terminal = terminal_ref(workspace, session);
        let _ = runtime.complete_pane_focus_if_uninterrupted(target, operation, terminal);
        // The tab is still promoted to live...
        let tabs = runtime.active_pane().tabs();
        assert_eq!(tabs.len(), 1);
        assert!(matches!(tabs[0], PaneTab::Live(_)));
        // ...but the completion did not steal focus into it: the selection stays
        // off the freshly live tab, so no live terminal is focused.
        assert!(runtime.focused_terminal().is_none());
    }

    /// One interrupted lineage of `session` in `workspace`, with a trustworthy
    /// exact target unless `resumable` is false.
    fn interrupted_tab(
        workspace: WorkspaceId,
        session: SessionId,
        resumable: bool,
    ) -> super::InterruptedTab {
        use usagi_core::domain::agent::{
            AgentResumeTarget, ProviderKind, ProviderResumePhase, ProviderResumeReason,
        };
        use usagi_core::domain::id::{AgentResumeSourceId, AgentRuntimeId};

        let terminal = terminal_ref(workspace, session);
        let continuation = usagi_core::domain::id::AgentContinuationRef::new();
        super::InterruptedTab {
            continuation,
            session_id: Some(session),
            provider: Some(ProviderKind::Codex),
            last_known_phase: Some(ProviderResumePhase::Interrupted),
            reason: if resumable {
                ProviderResumeReason::ExplicitResumeAvailable
            } else {
                ProviderResumeReason::ProviderMetadataUnavailable
            },
            target: resumable.then(|| AgentResumeTarget {
                continuation,
                source: AgentResumeSourceId::new(),
                workspace_id: workspace,
                session_id: Some(session),
                worktree_id: terminal.worktree_id,
                runtime_id: AgentRuntimeId::new(),
                adapter_revision: 3,
            }),
            last_terminal: terminal,
        }
    }

    /// The replacement one accepted resume of `tab` would produce.
    fn replacement(tab: &super::InterruptedTab) -> (AgentResumeRelation, TerminalRef) {
        let terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: tab.last_terminal.workspace_id,
            session_id: tab.session_id,
            worktree_id: tab.last_terminal.worktree_id,
        };
        (
            AgentResumeRelation {
                source: tab.target.as_ref().unwrap().source,
                replacement_runtime: usagi_core::domain::id::AgentRuntimeId::new(),
                replacement_terminal: terminal.clone(),
            },
            terminal,
        )
    }

    /// Seed one target's interrupted history through the restore fence. A
    /// coherent observation selects the first restored tab.
    fn with_history(
        runtime: &mut WorkspaceRuntime,
        target: Target,
        tabs: Vec<super::InterruptedTab>,
    ) {
        let (interaction, revision) = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            interaction,
            revision,
            vec![PaneRestoreTarget {
                target,
                panes: Vec::new(),
                selected: None,
                selected_interrupted: None,
                interrupted: tabs,
            }],
        ));
    }

    #[test]
    fn interrupted_closeup_ctrl_c_requires_explicit_quit_confirmation() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        let history = interrupted_tab(workspace, session, true);
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![history.clone()],
        );
        let _ = runtime.handle_key(Key::Enter);
        assert_eq!(runtime.state().route(), Route::Home(HomeMode::Closeup));
        assert!(!runtime.state().has_live_pane());
        assert_eq!(runtime.state().overlay(), None);

        for _ in 0..3 {
            assert_eq!(runtime.handle_key(Key::Quit), [] as [Effect; 0]);
            let _ = runtime.apply_event(AppEvent::Tick);
            assert_eq!(runtime.state().overlay(), Some(Overlay::QuitConfirmation));
        }
        assert_eq!(runtime.handle_key(Key::Char('n')), [] as [Effect; 0]);
        assert_eq!(runtime.state().overlay(), None);
        assert_eq!(
            runtime.focused_interrupted().map(|tab| tab.continuation),
            Some(history.continuation),
        );
        assert_eq!(runtime.handle_key(Key::Quit), [] as [Effect; 0]);
        assert_eq!(runtime.handle_key(Key::Enter), vec![Effect::Detach]);
    }

    /// #544: a target whose only tabs are interrupted history must open Closeup
    /// on its tab strip, not behind the action launcher.
    ///
    /// The restore lands while Home is still in Switch, so activation sees no
    /// availability *edge*. If activation decided the overlay from the live-pane
    /// level alone, the launcher would cover the strip and swallow every
    /// `Ctrl-O` pane control, leaving `Ctrl-O r` unreachable from real keys.
    #[test]
    fn a_history_only_target_activates_onto_its_tab_strip_not_the_action_launcher() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);
        let history = interrupted_tab(workspace, session, true);
        // The managed session is initially selected, so restore its history first
        // and activate afterwards: exactly the cold-restart order the shell observes.
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![history.clone()],
        );
        assert!(matches!(
            runtime.state().route(),
            Route::Home(HomeMode::Switch)
        ));

        let _ = runtime.handle_key(Key::Enter);

        assert!(matches!(
            runtime.state().route(),
            Route::Home(HomeMode::Closeup)
        ));
        assert!(!runtime.state().has_live_pane());
        assert!(
            runtime.wants_pane_control_input(),
            "the launcher must step aside for a target that owns tabs"
        );
        assert_eq!(
            runtime.focused_interrupted().map(|tab| tab.continuation),
            Some(history.continuation),
            "cold restore must focus history without a tab-cycle workaround"
        );
    }

    /// #544: losing the last *live* pane is not an empty Closeup while an
    /// interrupted history tab survives; the strip keeps its pane controls.
    #[test]
    fn closing_the_last_live_pane_keeps_a_surviving_history_tab_in_front() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        let history = interrupted_tab(workspace, session, true);
        let live = terminal_ref(workspace, session);
        let (interaction, revision) = runtime.restore_fence();
        assert!(runtime.restore_snapshot(
            interaction,
            revision,
            vec![PaneRestoreTarget {
                target: Target::Session(session),
                panes: vec![LivePane {
                    terminal: live.clone(),
                    kind: PaneKind::Agent,
                }],
                selected: Some(live),
                selected_interrupted: None,
                interrupted: vec![history.clone()],
            }],
        ));
        assert!(runtime.state().has_live_pane());
        assert!(runtime.wants_pane_control_input());

        let outcome = runtime.close_focused_pane();
        assert!(outcome.detach.is_some());

        assert!(!runtime.state().has_live_pane());
        assert!(
            runtime.wants_pane_control_input(),
            "the surviving history tab keeps the strip in front of the launcher"
        );
        assert_eq!(
            PaneTab::selection(&runtime.active_pane().tabs()[0]),
            TabSelection::Interrupted(history.continuation)
        );
    }

    #[test]
    fn a_restored_history_tab_owns_no_terminal_and_closes_without_daemon_work() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        let history = interrupted_tab(workspace, session, true);
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![history.clone()],
        );

        assert_eq!(
            PaneTab::selection(&runtime.active_pane().tabs()[0]),
            TabSelection::Interrupted(history.continuation)
        );
        // A history tab is not a live pane: nothing to attach, poll, or resize.
        assert!(!runtime.state().has_live_pane());
        assert_eq!(
            runtime.focused_interrupted().map(|tab| tab.continuation),
            Some(history.continuation)
        );
        assert!(runtime.focused_terminal().is_none());
        let selection = TabSelection::Interrupted(history.continuation);
        assert_eq!(
            runtime.selection_after_select(TabDirection::Next),
            Some(selection.clone())
        );
        assert_eq!(
            runtime.tab_order_after_reorder(TabDirection::Next),
            (vec![selection.clone()], vec![selection])
        );

        assert_eq!(runtime.close_focused_pane(), CloseOutcome::default());
        assert!(!runtime.active_pane().has_tabs());
    }

    #[test]
    fn unresumable_removal_prompt_reconciles_empty_resumable_and_refreshed_history() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut empty = WorkspaceRuntime::new(workspace, Vec::new());
        assert!(!empty.open_interrupted_removal_confirmation());
        empty.toggle_interrupted_removal_choice();
        assert!(empty.interrupted_removal_confirmation().is_none());

        let mut runtime = closeup_on(workspace, session);
        let resumable = interrupted_tab(workspace, session, true);
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![resumable.clone()],
        );
        assert!(!runtime.open_interrupted_removal_confirmation());

        let mut unresumable = resumable.clone();
        unresumable.target = None;
        unresumable.reason =
            usagi_core::domain::agent::ProviderResumeReason::ProviderMetadataUnavailable;
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![unresumable.clone()],
        );
        assert!(runtime.open_interrupted_removal_confirmation());

        // An unchanged observation keeps the frozen prompt; learning an exact
        // resume target closes it instead of offering stale deletion.
        with_history(&mut runtime, Target::Session(session), vec![unresumable]);
        assert!(runtime.interrupted_removal_confirmation().is_some());
        with_history(&mut runtime, Target::Session(session), vec![resumable]);
        assert!(runtime.interrupted_removal_confirmation().is_none());
    }

    #[test]
    fn an_explicit_resume_pends_one_tab_and_a_validated_replacement_turns_it_live() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        let resumed = interrupted_tab(workspace, session, true);
        let other = interrupted_tab(workspace, session, true);
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![resumed.clone(), other],
        );

        let command = runtime.resume_selected_tab(OperationId::new()).unwrap();
        assert_eq!(command.target, *resumed.target.as_ref().unwrap());
        // A repeated activation converges to the in-flight operation instead of
        // sending a second request.
        assert_eq!(
            runtime.resume_selected_tab(OperationId::new()),
            Err(ResumeRejection::AlreadyResuming)
        );

        let (relation, terminal) = replacement(&resumed);
        let effects = runtime
            .complete_tab_resume_for(
                Target::Session(session),
                resumed.continuation,
                command.operation,
                Some(resumed.continuation),
                Some(&relation),
                &terminal,
            )
            .unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            PaneRegistryEffect::Pane { effect: PaneEffect::Attach(attached), .. }
                if *attached == terminal
        )));
        assert_eq!(runtime.focused_terminal(), Some(terminal));
        assert!(runtime.state().has_live_pane());
        // The other history tab is untouched.
        assert_eq!(runtime.active_pane().tabs().len(), 2);
    }

    #[test]
    fn resume_refuses_a_tab_without_a_target_a_missing_selection_and_a_stale_answer() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);

        // No interrupted tab is selected at all.
        assert_eq!(
            runtime.resume_selected_tab(OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );

        let unresumable = interrupted_tab(workspace, session, false);
        let resumable = interrupted_tab(workspace, session, true);
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![unresumable, resumable.clone()],
        );
        assert_eq!(
            runtime.resume_selected_tab(OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );
        assert_eq!(
            runtime.active_pane().error(),
            Some(ResumeRejection::NotResumable.safe_message())
        );
        // Selecting the second history skips the first tab while resolving the
        // selection, and finds the resumable lineage.
        let _ = runtime.select_tab(TabDirection::Next);
        assert_eq!(
            runtime.focused_interrupted().map(|tab| tab.continuation),
            Some(resumable.continuation)
        );
        let _ = runtime.select_tab(TabDirection::Previous);

        // An answer for a lineage nobody is resuming is refused, and so is one
        // whose operation does not match the in-flight request.
        let (relation, terminal) = replacement(&resumable);
        assert_eq!(
            runtime.complete_tab_resume_for(
                Target::Session(session),
                usagi_core::domain::id::AgentContinuationRef::new(),
                OperationId::new(),
                Some(resumable.continuation),
                Some(&relation),
                &terminal,
            ),
            Err(ResumeRejection::NotResumable)
        );
        assert_eq!(
            runtime.complete_tab_resume_for(
                Target::Session(session),
                resumable.continuation,
                OperationId::new(),
                Some(resumable.continuation),
                Some(&relation),
                &terminal,
            ),
            Err(ResumeRejection::OperationMismatch)
        );

        let _ = runtime.select_tab(TabDirection::Next);
        let command = runtime.resume_selected_tab(OperationId::new()).unwrap();
        // A daemon answer without the source-to-replacement relation leaves the
        // history tab in place and shows safe feedback.
        assert_eq!(
            runtime.complete_tab_resume_for(
                Target::Session(session),
                resumable.continuation,
                command.operation,
                Some(resumable.continuation),
                None,
                &terminal,
            ),
            Err(ResumeRejection::RelationMissing)
        );
        assert_eq!(
            runtime.active_pane().error(),
            Some(ResumeRejection::RelationMissing.safe_message())
        );
        assert_eq!(runtime.active_pane().tabs().len(), 2);
        assert!(!runtime.state().has_live_pane());

        // The refusal cleared the in-flight marker, so an explicit retry works.
        let retry = runtime.resume_selected_tab(OperationId::new()).unwrap();
        assert_ne!(retry.operation, command.operation);
    }

    #[test]
    fn a_second_session_history_tab_resumes_with_the_same_ux() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        assert_eq!(runtime.panes().active(), Some(Target::Session(session)));

        let history = interrupted_tab(workspace, session, true);
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![history.clone()],
        );
        let _ = runtime.select_tab(TabDirection::Next);

        let command = runtime.resume_selected_tab(OperationId::new()).unwrap();
        let (relation, terminal) = replacement(&history);
        assert!(
            runtime
                .complete_tab_resume_for(
                    Target::Session(session),
                    history.continuation,
                    command.operation,
                    Some(history.continuation),
                    Some(&relation),
                    &terminal,
                )
                .is_ok()
        );
        assert_eq!(runtime.focused_terminal(), Some(terminal));
    }

    #[test]
    fn fail_tab_resume_reports_a_transport_failure_without_touching_other_tabs() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        let history = interrupted_tab(workspace, session, true);
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![history.clone()],
        );
        let _ = runtime.select_tab(TabDirection::Next);
        let command = runtime.resume_selected_tab(OperationId::new()).unwrap();

        runtime.fail_tab_resume(
            history.continuation,
            Some(command.operation),
            "daemon request failed".to_owned(),
        );
        assert_eq!(runtime.active_pane().error(), Some("daemon request failed"));
        assert_eq!(runtime.active_pane().tabs().len(), 1);
        // Resumable again after the failure.
        assert!(runtime.resume_selected_tab(OperationId::new()).is_ok());
    }

    #[test]
    fn an_append_only_restore_preserves_history_tabs_it_cannot_vouch_for() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut runtime = closeup_on(workspace, session);
        let history = interrupted_tab(workspace, session, true);
        with_history(
            &mut runtime,
            Target::Session(session),
            vec![history.clone()],
        );

        // The append path runs when Agent intent persistence failed, so its
        // observation is not display intent: it adds generic panes without
        // dropping the interrupted history it carries no projection for.
        let generic = terminal_ref(workspace, session);
        let (interaction, revision) = runtime.restore_fence();
        assert!(runtime.append_restore_snapshot(
            interaction,
            revision,
            vec![PaneRestoreTarget {
                target: Target::Session(session),
                panes: vec![LivePane {
                    terminal: generic.clone(),
                    kind: PaneKind::Terminal,
                }],
                selected: None,
                selected_interrupted: None,
                interrupted: Vec::new(),
            }],
        ));

        assert!(
            runtime
                .active_pane()
                .tabs()
                .iter()
                .any(|tab| matches!(tab, PaneTab::Interrupted(pane)
                    if pane.tab.continuation == history.continuation))
        );
        assert!(
            runtime
                .active_pane()
                .tabs()
                .iter()
                .any(|tab| matches!(tab, PaneTab::Live(live) if live.terminal == generic))
        );
    }

    #[test]
    fn resume_entry_points_are_inert_without_an_active_managed_target() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let continuation = AgentContinuationRef::new();
        let mut runtime = WorkspaceRuntime::new(workspace, Vec::new());

        assert_eq!(
            runtime.resume_selected_tab(OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );
        assert_eq!(
            runtime.complete_tab_resume_for(
                Target::Session(session),
                continuation,
                OperationId::new(),
                Some(continuation),
                None,
                &terminal_ref(workspace, session),
            ),
            Err(ResumeRejection::NotResumable)
        );
        runtime.fail_tab_resume(continuation, None, "ignored".to_owned());
        assert_eq!(runtime.panes().active(), None);
    }

    // End-to-end runtime scenario tracks plan sync, history caching, tab cycling, explicit resume, and root drawer projection on one state machine.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn sync_restore_plan_projects_interrupted_terminals_caches_history_and_resumes_explicitly() {
        use chrono::{TimeZone, Utc};
        use usagi_core::domain::id::{TerminalContinuationRef, TerminalResumeSourceId, WorktreeId};
        use usagi_core::domain::restore_plan::{
            RestoreContinuationRef, RestoreItemKind, RestorePlanItem, RestoreResumeTarget,
            WorkspaceRestorePlan,
        };
        use usagi_core::domain::terminal_launch::{
            ScreenCheckpointRef, TerminalProfileId, TerminalResumeTarget,
        };
        use usagi_core::infrastructure::ipc::HistorySnapshotReply;
        use usagi_core::usecase::vt_screen::VtScreen;

        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let wt = WorktreeId::new();
        let mut runtime = WorkspaceRuntime::new(workspace, vec![session]);

        // Without active pane or interrupted terminal, resume_selected_terminal_tab is NotResumable.
        assert_eq!(
            runtime.resume_selected_terminal_tab(OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );
        assert_eq!(runtime.take_pending_history_snapshot(), None);
        assert_eq!(runtime.focused_interrupted_history(), None);

        // Empty workspace has no active target -> resume_selected_terminal_tab refuses cleanly.
        let mut empty_rt = WorkspaceRuntime::new(workspace, Vec::new());
        assert_eq!(
            empty_rt.resume_selected_terminal_tab(OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );

        // Enter Closeup on session.
        let _ = runtime.apply_event(AppEvent::Key(AppKey::Enter));
        assert_eq!(
            runtime.resume_selected_terminal_tab(OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );

        let cont_sess = TerminalContinuationRef::new();
        let cont_sess_2 = TerminalContinuationRef::new();
        let cont_root = TerminalContinuationRef::new();
        let cont_root_resumable = TerminalContinuationRef::new();
        let term_sess = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: wt,
        };
        let term_sess_2 = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: wt,
        };
        let term_root = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: wt,
        };
        let term_root_resumable = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: wt,
        };
        let cp_ref = ScreenCheckpointRef::new("a".repeat(64), 4, Utc::now()).unwrap();
        let target_sess = TerminalResumeTarget {
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: wt,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            profile_revision: 1,
            continuation: cont_sess,
            source_id: TerminalResumeSourceId::new(),
            source_terminal: term_sess.clone(),
        };
        let target_root = TerminalResumeTarget {
            workspace_id: workspace,
            session_id: None,
            worktree_id: wt,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            profile_revision: 1,
            continuation: cont_root_resumable,
            source_id: TerminalResumeSourceId::new(),
            source_terminal: term_root_resumable.clone(),
        };
        let plan = WorkspaceRestorePlan {
            workspace_id: workspace,
            items: vec![
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: workspace,
                    session_id: Some(session),
                    continuation: RestoreContinuationRef::Terminal(cont_sess),
                    source_terminal: term_sess.clone(),
                    label: "login-shell".to_owned(),
                    resumable: true,
                    reason: None,
                    target: Some(RestoreResumeTarget::Terminal(target_sess.clone())),
                    screen_checkpoint: Some(cp_ref.clone()),
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: workspace,
                    session_id: Some(session),
                    continuation: RestoreContinuationRef::Terminal(cont_sess_2),
                    source_terminal: term_sess_2,
                    label: "login-shell".to_owned(),
                    resumable: false,
                    reason: Some("extra".to_owned()),
                    target: None,
                    screen_checkpoint: None,
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: workspace,
                    session_id: None,
                    continuation: RestoreContinuationRef::Terminal(cont_root),
                    source_terminal: term_root.clone(),
                    label: "login-shell".to_owned(),
                    resumable: false,
                    reason: Some("no target".to_owned()),
                    target: None,
                    screen_checkpoint: None,
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: workspace,
                    session_id: None,
                    continuation: RestoreContinuationRef::Terminal(cont_root_resumable),
                    source_terminal: term_root_resumable,
                    label: "login-shell".to_owned(),
                    resumable: true,
                    reason: None,
                    target: Some(RestoreResumeTarget::Terminal(target_root)),
                    screen_checkpoint: None,
                },
            ],
        };

        // Syncing a foreign workspace plan is ignored.
        runtime.sync_restore_plan(&WorkspaceRestorePlan {
            workspace_id: WorkspaceId::new(),
            items: Vec::new(),
        });
        assert!(runtime.focused_interrupted_terminal().is_none());

        // Syncing the active workspace plan projects session & root interrupted terminals.
        runtime.sync_restore_plan(&plan);
        assert_eq!(
            runtime
                .focused_interrupted_terminal()
                .map(|t| t.continuation),
            Some(cont_sess)
        );
        // Selecting the second tab exercises the non-matching arm in selected_interrupted_terminal_pane
        // as well as adjacent_tab_of_kind over InterruptedTerminal tabs.
        let next_tab = runtime
            .root_terminal_selection_after_select(
                crate::usecase::application::controller::TabDirection::Next,
            )
            .unwrap();
        assert_eq!(next_tab, TabSelection::InterruptedTerminal(cont_sess_2));
        let _ = runtime.select_tab_selection(next_tab);
        assert_eq!(
            runtime
                .focused_interrupted_terminal()
                .map(|t| t.continuation),
            Some(cont_sess_2)
        );
        let _ = runtime.select_tab_selection(TabSelection::InterruptedTerminal(cont_sess));
        assert_eq!(
            runtime.focused_interrupted_terminal_ref(),
            Some(term_sess.clone())
        );
        assert_eq!(runtime.focused_terminal(), None);

        // Palette exposes the interrupted generic terminal tab.
        assert!(runtime.palette_tabs().iter().any(|tab| {
            matches!(
                &tab.action,
                crate::presentation::workspace_deck::palette::Action::Tab {
                    selection: TabSelection::InterruptedTerminal(c),
                    ..
                } if *c == cont_sess
            )
        }));

        // History snapshot is requested once, then cached when recorded; re-syncing the plan
        // retains active checkpoints in both caches.
        assert_eq!(
            runtime.take_pending_history_snapshot(),
            Some((term_sess.clone(), cp_ref.clone()))
        );
        assert_eq!(runtime.take_pending_history_snapshot(), None);
        let mut vt = VtScreen::new(4, 30);
        vt.advance(b"SAVED-SCREEN");
        let reply = HistorySnapshotReply {
            terminal: term_sess.clone(),
            observed_at: Utc.with_ymd_and_hms(2026, 12, 2, 10, 0, 0).unwrap(),
            checkpoint: vt.checkpoint(),
        };
        runtime.record_interrupted_history(term_sess.clone(), Err("transient".to_owned()));
        assert_eq!(runtime.focused_interrupted_history(), None);
        runtime.record_interrupted_history(term_sess.clone(), Ok(reply));
        let cached = runtime.focused_interrupted_history().unwrap();
        assert!(cached.rows.iter().any(|row| row.contains("SAVED-SCREEN")));
        runtime.sync_restore_plan(&plan);
        assert!(runtime.focused_interrupted_history().is_some());

        // Render with cached history.
        let rendered = runtime.render(24, 100, "repo", &[], None, &BTreeMap::new(), None);
        assert_eq!(rendered.len(), 24);

        // Explicit resume starts once, rejects duplicate, handles failure, enforces
        // operation/fence checks on completion, and replaces on valid completion.
        let op1 = OperationId::new();
        let cmd = runtime.resume_selected_terminal_tab(op1).unwrap();
        assert_eq!(cmd.target, target_sess);
        assert_eq!(
            runtime.resume_selected_terminal_tab(OperationId::new()),
            Err(ResumeRejection::AlreadyResuming)
        );
        runtime.fail_terminal_tab_resume_for(
            Target::Session(session),
            cont_sess,
            Some(op1),
            "daemon refused".to_owned(),
        );
        let live_ref = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: wt,
        };
        // Completing while not resuming or for an unknown continuation fails closed.
        assert_eq!(
            runtime.complete_terminal_tab_resume_for(
                Target::Session(session),
                cont_sess,
                op1,
                &live_ref,
            ),
            Err(ResumeRejection::OperationMismatch)
        );
        assert_eq!(
            runtime.complete_terminal_tab_resume_for(
                Target::Session(session),
                TerminalContinuationRef::new(),
                op1,
                &live_ref,
            ),
            Err(ResumeRejection::OperationMismatch)
        );
        let op2 = OperationId::new();
        let _ = runtime.resume_selected_terminal_tab(op2).unwrap();
        // Mismatched operation or echoed dead terminal fails closed without replacing tab.
        assert_eq!(
            runtime.complete_terminal_tab_resume_for(
                Target::Session(session),
                cont_sess,
                OperationId::new(),
                &live_ref,
            ),
            Err(ResumeRejection::OperationMismatch)
        );
        assert_eq!(
            runtime.complete_terminal_tab_resume_for(
                Target::Session(session),
                cont_sess,
                op2,
                &term_sess,
            ),
            Err(ResumeRejection::ReplacementNotFenced)
        );
        let _ = runtime
            .complete_terminal_tab_resume_for(Target::Session(session), cont_sess, op2, &live_ref)
            .unwrap();
        assert_eq!(runtime.focused_terminal(), Some(live_ref));

        // Cache history for the root interrupted terminal, then open Director + Root Terminal
        // drawers while the Session stays selected: root history projects into the Root Terminal
        // drawer and never leaks into Home's session right pane (`preview_interrupted_history`).
        let mut root_vt = VtScreen::new(4, 30);
        root_vt.advance(b"ROOT-ONLY-HISTORY");
        let root_reply = HistorySnapshotReply {
            terminal: term_root.clone(),
            observed_at: Utc.with_ymd_and_hms(2026, 12, 2, 11, 0, 0).unwrap(),
            checkpoint: root_vt.checkpoint(),
        };
        runtime.record_interrupted_history(term_root, Ok(root_reply));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let _ = runtime.apply_event(AppEvent::Key(AppKey::ToggleRootTerminalDrawer));
        assert_eq!(runtime.preview_interrupted_history(), None);
        let root_proj = runtime.root_terminal_projection(None);
        assert_eq!(root_proj.tabs.len(), 2);
        assert!(root_proj.tabs[0].label.contains("interrupted"));
        assert!(
            root_proj
                .interrupted_history
                .as_ref()
                .expect("root drawer shows root interrupted history")
                .rows
                .iter()
                .any(|row| row.contains("ROOT-ONLY-HISTORY"))
        );
        assert_eq!(
            runtime.resume_selected_terminal_tab(OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );
        let _ =
            runtime.select_tab_selection(TabSelection::InterruptedTerminal(cont_root_resumable));
        let _ = runtime
            .resume_selected_terminal_tab(OperationId::new())
            .unwrap();
        let root_resuming = runtime.root_terminal_projection(None);
        assert!(root_resuming.tabs[1].label.contains("resuming"));
        let _ = runtime.close_focused_pane();
    }
}
