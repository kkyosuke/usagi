//! Process-level project tabs shown above one active workspace Home.
//!
//! The deck owns workspace membership, ordering, active identity, its two small
//! overlays, and a read-only session snapshot for inactive Garden plots.
//! Mutable session, pane, and Agent state remain owned by the active workspace
//! controller.

mod attention;
mod knowledge_search;
mod multiline_input;
pub(crate) mod output_search;
pub(crate) mod palette;
mod search_input;
mod snippets;
mod unified_search;

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use usagi_core::domain::agent::{AgentStatus, AgentWorkspaceObservation};
use usagi_core::domain::id::{AgentRuntimeId, SessionId, UserDecisionId, WorkspaceId};
use usagi_core::domain::pr_inventory::PrIdentity;
use usagi_core::domain::session_lifecycle::SessionLifecycle;
use usagi_core::domain::settings::IconMode;
use usagi_core::domain::workspace::Workspace;

use crate::presentation::theme::{Role, Style};
use crate::presentation::views::workspace::{ProjectedSession, present_agent_phase};
use crate::presentation::widgets::button::InlineButton;
use crate::presentation::widgets::garden::{GardenAgent, GardenSession};
use crate::presentation::widgets::{self, modal};
use crate::usecase::application::Key;
use crate::usecase::application::WorkspaceSnapshot;
use crate::usecase::application::controller::DecisionSnapshot;
use crate::usecase::fuzzy::fuzzy_score;

const TAB_NAME_WIDTH: usize = 18;
const ADD_LABEL: &str = "+ Open";

/// Stable metadata for one open project tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSlot {
    path: PathBuf,
    workspace_id: WorkspaceId,
    label: String,
    sessions: Vec<CachedGardenSession>,
    /// Last session row focused while this project owned the resident
    /// controller. The controller is intentionally torn down on every project
    /// switch, so the process-level deck carries only this stable identity.
    focused_session: Option<SessionId>,
    manual_session_order: Option<Vec<SessionId>>,
    /// Whether the Garden's cross-project observation lane has seen this
    /// project's daemon Agent inventory since the cache was last rebuilt. An
    /// unobserved slot keeps drawing the read-only `project inactive` plot
    /// instead of claiming that an empty cached list means "no Agents".
    agents_observed: bool,
    attention: Option<usagi_core::domain::attention::WorkspaceAttention>,
    checked_attention: attention::Checkpoint,
    attention_stale: bool,
    attention_observed_at: Option<std::time::Instant>,
    palette_tabs: Vec<palette::CachedTab>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedGardenSession {
    projected: ProjectedSession,
    /// Agent runtimes the observation lane last saw in this session. They are
    /// membership only: the lane observes the daemon inventory, never this
    /// project's controller, so the phases stay the coarse inventory states.
    agents: Vec<GardenAgent>,
    /// Daemon-owned dispatch status observed in the same response as runtime
    /// membership. `None` means this session has no dispatch Agent.
    agent_status: Option<AgentStatus>,
}

impl CachedGardenSession {
    fn from_projected(session: &ProjectedSession) -> Self {
        Self {
            projected: session.clone(),
            agents: Vec::new(),
            agent_status: None,
        }
    }

    /// Project one cached session, carrying the observed Agents when the lane
    /// has seen this project.
    ///
    /// `observed` covers Agent membership only. A cached lifecycle that is not
    /// `Available` describes a transition this deck stopped watching when the
    /// tab went inactive, so it keeps the still read-only plot rather than
    /// being animated as if it were live.
    fn garden_session(&self, observed: bool) -> GardenSession {
        let observed = observed && self.projected.lifecycle == SessionLifecycle::Available;
        GardenSession {
            sidebar: crate::presentation::widgets::garden::sidebar::SessionDetails {
                name: self.projected.label.clone(),
                branch: self.projected.branch.clone(),
                ..Default::default()
            },
            id: self.projected.id,
            label: self.projected.label.clone(),
            lifecycle: self.projected.lifecycle,
            failure_summary: self.projected.failure_summary.clone(),
            agents_observed: observed,
            agents: if observed {
                self.agents.clone()
            } else {
                Vec::new()
            },
            agent_status: observed.then_some(self.agent_status).flatten(),
            pending_decisions: 0,
            pr_merged: false,
        }
    }
}

impl WorkspaceSlot {
    /// Project a freshly attached snapshot into deck metadata.
    #[must_use]
    pub fn from_snapshot(snapshot: &WorkspaceSnapshot) -> Self {
        let sessions = snapshot
            .state
            .sessions
            .iter()
            .zip(&snapshot.session_ids)
            .map(|(record, id)| {
                let projection = snapshot.session_lifecycles.get(id);
                let mut projected = ProjectedSession::from_record(*id, record);
                if let Some(projection) = projection {
                    projected.lifecycle = projection.lifecycle;
                    projected
                        .failure_stage
                        .clone_from(&projection.failure_stage);
                    projected
                        .failure_summary
                        .clone_from(&projection.failure_summary);
                }
                CachedGardenSession {
                    projected,
                    agents: Vec::new(),
                    agent_status: None,
                }
            })
            .collect();
        Self {
            path: snapshot.workspace.path.clone(),
            workspace_id: snapshot.workspace_id,
            label: snapshot.workspace.name.clone(),
            sessions,
            focused_session: None,
            manual_session_order: None,
            agents_observed: false,
            attention: None,
            attention_stale: false,
            checked_attention: attention::Checkpoint::default(),
            attention_observed_at: None,
            palette_tabs: Vec::new(),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub const fn workspace_id(&self) -> WorkspaceId {
        self.workspace_id
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Cached session rows available without reopening this workspace.
    #[must_use]
    pub fn projected_sessions(&self) -> Vec<ProjectedSession> {
        self.sessions
            .iter()
            .map(|session| session.projected.clone())
            .collect()
    }
}

/// Which process-level modal is in front of Home.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeckOverlay {
    Add(AddWorkspace),
    Switcher(ProjectSwitcher),
    Attention(attention::AttentionList),
    Palette(palette::Palette),
    Knowledge(Box<knowledge_search::Search>),
    Snippets(Box<snippets::Snippets>),
    Unified(Box<unified_search::Search>),
    OutputSearch(output_search::Search),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddWorkspaceMode {
    Registered,
    Directory,
}

/// Result of reducing one key while a deck overlay is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayIntent {
    OutputVisit(Box<output_search::Hit>),
    InsertSnippet(String),
    Stay,
    Cancel,
    PaletteVisit {
        path: PathBuf,
        workspace: WorkspaceId,
        action: palette::Action,
    },
    Add(Vec<PathBuf>),
    Activate(PathBuf),
    Visit {
        path: PathBuf,
        workspace: WorkspaceId,
        session: SessionId,
    },
    Close(PathBuf),
    AttentionVisit {
        path: PathBuf,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        destination: AttentionDestination,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttentionDestination {
    Artifact(String),
    ResultPr(PrIdentity),
    Decisions,
    Decision(UserDecisionId),
    PullRequests,
    PullRequest(PrIdentity),
    Session,
}

/// Ordered tabs and the active tab identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDeck {
    slots: Vec<WorkspaceSlot>,
    active: WorkspaceId,
    overlay: Option<DeckOverlay>,
    knowledge_epoch: u64,
    unified_epoch: u64,
    notice: Option<String>,
    pending_garden_visit: Option<(PathBuf, GardenVisit)>,
    pending_closeup_path: Option<PathBuf>,
    /// Global terminal icon preference used by cached transition frames.
    icon_mode: IconMode,
    attention_cache: Option<PathBuf>,
    attention_cursor: usize,
    pending_attention: Option<(PathBuf, Option<SessionId>, AttentionDestination)>,
    pending_palette: Option<(PathBuf, WorkspaceId, palette::Action)>,
    pub(crate) pending_output_hit: Option<output_search::Hit>,
    search_epoch: u64,
    /// Parked only during controller replacement. Shared ownership keeps
    /// loading-frame deck clones from copying question bodies every frame.
    decisions: Option<Arc<DecisionSnapshot>>,
}

/// Stable Garden target carried while the process replaces one workspace
/// controller with another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GardenVisit {
    pub session: SessionId,
    pub agent: Option<AgentRuntimeId>,
}

impl WorkspaceDeck {
    /// Start a deck with one already prepared workspace.
    #[must_use]
    pub fn new(snapshot: &WorkspaceSnapshot) -> Self {
        let slot = WorkspaceSlot::from_snapshot(snapshot);
        Self {
            active: slot.workspace_id,
            slots: vec![slot],
            overlay: None,
            knowledge_epoch: 0,
            unified_epoch: 0,
            notice: None,
            pending_garden_visit: None,
            pending_closeup_path: None,
            icon_mode: IconMode::default(),
            attention_cache: None,
            attention_cursor: 0,
            pending_attention: None,
            pending_palette: None,
            pending_output_hit: None,
            search_epoch: 0,
            decisions: None,
        }
    }

    /// Keep cached project-switch frames in the same icon mode as the active
    /// workspace frame.
    pub fn set_icon_mode(&mut self, icon_mode: IconMode) {
        self.icon_mode = icon_mode;
    }

    #[must_use]
    pub const fn icon_mode(&self) -> IconMode {
        self.icon_mode
    }

    /// Build a multi-project fixture from ordered, non-empty snapshots.
    #[must_use]
    #[cfg(test)]
    pub fn from_snapshots(snapshots: &[WorkspaceSnapshot]) -> Option<Self> {
        let first = snapshots.first()?;
        let mut deck = Self::new(first);
        deck.append_snapshots(&snapshots[1..]);
        Some(deck)
    }

    #[must_use]
    pub fn slots(&self) -> &[WorkspaceSlot] {
        &self.slots
    }

    pub(super) fn remember_decisions(&mut self, snapshot: DecisionSnapshot) {
        self.decisions = Some(Arc::new(snapshot));
    }

    pub(super) fn take_decisions(&mut self) -> Option<DecisionSnapshot> {
        self.decisions.take().map(Arc::unwrap_or_clone)
    }

    /// Source labels for questions displayed while another project is active.
    #[must_use]
    pub fn decision_owner_names(&self) -> crate::presentation::views::decision_modal::OwnerNames {
        crate::presentation::views::decision_modal::OwnerNames {
            workspaces: self
                .slots
                .iter()
                .map(|slot| (slot.workspace_id, slot.label.clone()))
                .collect(),
            sessions: self
                .slots
                .iter()
                .flat_map(|slot| slot.sessions.iter())
                .map(|session| (session.projected.id, session.projected.label.clone()))
                .collect(),
        }
    }

    #[must_use]
    pub fn paths(&self) -> Vec<PathBuf> {
        self.slots.iter().map(|slot| slot.path.clone()).collect()
    }

    #[must_use]
    pub fn active_index(&self) -> usize {
        self.slots
            .iter()
            .position(|slot| slot.workspace_id == self.active)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn active_path(&self) -> &Path {
        self.slots[self.active_index()].path()
    }

    /// Project tab immediately before the active one, wrapping at the start.
    #[must_use]
    pub fn previous_path(&self) -> &Path {
        let index = self
            .active_index()
            .checked_sub(1)
            .unwrap_or(self.slots.len() - 1);
        self.slots[index].path()
    }

    /// Project tab immediately after the active one, wrapping at the end.
    #[must_use]
    pub fn next_path(&self) -> &Path {
        let index = (self.active_index() + 1) % self.slots.len();
        self.slots[index].path()
    }

    #[must_use]
    pub fn path_at(&self, index: usize) -> Option<&Path> {
        self.slots.get(index).map(WorkspaceSlot::path)
    }

    #[must_use]
    pub fn path_for_workspace(&self, workspace: WorkspaceId) -> Option<&Path> {
        self.slots
            .iter()
            .find(|slot| slot.workspace_id == workspace)
            .map(WorkspaceSlot::path)
    }

    #[must_use]
    pub fn contains_path(&self, path: &Path) -> bool {
        self.slots.iter().any(|slot| slot.path == path)
    }

    /// Read the already-open slot for a transition frame without daemon IO.
    #[must_use]
    pub fn slot_for_path(&self, path: &Path) -> Option<&WorkspaceSlot> {
        self.slots.iter().find(|slot| slot.path == path)
    }

    /// Select the already-resolved slot in a presentation-only deck clone.
    pub(super) fn preview_slot(&mut self, slot: &WorkspaceSlot) {
        self.active = slot.workspace_id;
        self.overlay = None;
        self.notice = None;
    }

    /// Append prepared tabs in request order, ignoring duplicate paths.
    pub fn append_snapshots(&mut self, snapshots: &[WorkspaceSnapshot]) {
        for snapshot in snapshots {
            let slot = WorkspaceSlot::from_snapshot(snapshot);
            if !self.contains_path(&slot.path) {
                self.slots.push(slot);
            }
        }
    }

    /// Commit an activation only after the target snapshot was prepared.
    pub fn activate_snapshot(&mut self, snapshot: &WorkspaceSnapshot) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.path == snapshot.workspace.path)
        {
            let focused_session = slot.focused_session;
            if slot.workspace_id != snapshot.workspace_id {
                slot.palette_tabs.clear();
                slot.attention = None;
                slot.attention_observed_at = None;
                slot.attention_stale = false;
            }
            slot.workspace_id = snapshot.workspace_id;
            slot.label.clone_from(&snapshot.workspace.name);
            slot.sessions = WorkspaceSlot::from_snapshot(snapshot).sessions;
            slot.focused_session = focused_session.filter(|focused| {
                slot.sessions
                    .iter()
                    .any(|session| session.projected.id == *focused)
            });
            slot.agents_observed = false;
            self.active = snapshot.workspace_id;
        }
        self.overlay = None;
        self.notice = None;
    }

    /// Open the batch-add overlay over the current Home.
    pub fn open_add(&mut self, registry: &[Workspace]) {
        let open = self.slots.iter().map(|slot| slot.path.clone()).collect();
        self.overlay = Some(DeckOverlay::Add(AddWorkspace::new(registry, open)));
        self.notice = None;
    }

    /// Replace the candidates of an already-open add overlay with a fresh
    /// global registry snapshot. Filter text, directory input, and selections
    /// survive so another usagi process can update the list without disrupting
    /// the current interaction.
    pub fn refresh_add(&mut self, registry: &[Workspace]) {
        if let Some(DeckOverlay::Add(add)) = self.overlay.as_mut() {
            add.refresh(registry);
        }
    }

    #[must_use]
    pub fn add_overlay_open(&self) -> bool {
        matches!(self.overlay, Some(DeckOverlay::Add(_)))
    }

    /// Open the global project/session finder with the active project selected.
    pub fn open_switcher(&mut self) {
        self.overlay = Some(DeckOverlay::Switcher(ProjectSwitcher {
            selected: self.active_index(),
            filter: crate::presentation::widgets::TextInput::new(),
        }));
        self.notice = None;
    }

    #[must_use]
    pub fn overlay_open(&self) -> bool {
        self.overlay.is_some()
    }

    /// Frontmost keyboard-help context owned by the active deck overlay, if any.
    #[must_use]
    pub(super) fn help_context(&self) -> Option<crate::presentation::views::key_help::Context> {
        use crate::presentation::views::key_help::Context;
        match self.overlay.as_ref()? {
            DeckOverlay::Add(_) => Some(Context::AddWorkspace),
            DeckOverlay::Switcher(_) => Some(Context::WorkspaceFinder),
            DeckOverlay::Attention(_) => Some(Context::Attention),
            DeckOverlay::Palette(_) => Some(Context::CommandPalette),
            DeckOverlay::Knowledge(_) => Some(Context::KnowledgeSearch),
            DeckOverlay::Snippets(_) => Some(Context::Snippets),
            DeckOverlay::Unified(_) => Some(Context::UnifiedSearch),
            DeckOverlay::OutputSearch(_) => Some(Context::OutputSearch),
        }
    }

    #[must_use]
    pub(crate) fn overlay_mutation_in_flight(&self) -> bool {
        matches!(&self.overlay, Some(DeckOverlay::Knowledge(search)) if search.is_mutating())
            || matches!(&self.overlay, Some(DeckOverlay::Snippets(snippets)) if snippets.is_mutating())
    }

    #[must_use]
    pub(crate) fn has_unsaved_overlay_draft(&self) -> bool {
        matches!(&self.overlay, Some(DeckOverlay::Knowledge(search)) if search.has_unsaved_draft())
            || matches!(&self.overlay, Some(DeckOverlay::Snippets(snippets)) if snippets.has_unsaved_draft())
    }

    pub fn close_overlay(&mut self) {
        self.overlay = None;
        self.notice = None;
    }

    pub fn set_notice(&mut self, notice: impl Into<String>) {
        self.notice = Some(notice.into());
    }

    #[must_use]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Reduce one overlay key without performing IO.
    pub fn handle_overlay_key(&mut self, key: &Key) -> OverlayIntent {
        let Some(overlay) = self.overlay.as_mut() else {
            return OverlayIntent::Stay;
        };
        if !matches!(key, Key::Other) {
            self.notice = None;
        }
        match overlay {
            DeckOverlay::Add(add) => add.handle(key),
            DeckOverlay::Switcher(switcher) => switcher.handle(key, &self.slots),
            DeckOverlay::Attention(list) => list.handle(key, &self.slots),
            DeckOverlay::Knowledge(search) => search.handle(key),
            DeckOverlay::Snippets(snippets) => snippets::handle(snippets, key),
            DeckOverlay::Unified(search) => search.handle(key, &self.slots),
            DeckOverlay::Palette(palette) => palette.handle(key, &self.slots, 8),
            DeckOverlay::OutputSearch(search) => search.handle(key),
        }
    }

    /// Use the same geometry as the inbox frame for clicks and visible actions.
    /// Other deck overlays retain their existing keyboard reducer.
    pub fn handle_overlay_key_at(
        &mut self,
        key: &Key,
        height: usize,
        width: usize,
    ) -> OverlayIntent {
        if let Some(DeckOverlay::Palette(palette)) = self.overlay.as_mut() {
            return palette.handle(key, &self.slots, palette::page_size(height));
        }
        if let Some(DeckOverlay::Attention(list)) = self.overlay.as_mut() {
            let was_changes = list.showing_changes();
            let intent = attention::handle_input(
                list,
                &self.slots,
                self.notice.as_deref(),
                key,
                height,
                width,
            );
            let entered_changes = !was_changes && list.showing_changes();
            self.notice = None;
            if entered_changes {
                let record = attention::can_record_check(list, &self.slots, height, width);
                self.begin_attention_check(record);
            }
            intent
        } else {
            self.handle_overlay_key(key)
        }
    }

    /// Remove one tab. The caller prepares a replacement before closing an
    /// active tab, so this reducer only commits the already-safe mutation.
    pub fn close_path(&mut self, path: &Path) {
        let Some(index) = self.slots.iter().position(|slot| slot.path == path) else {
            return;
        };
        let was_active = self.slots[index].workspace_id == self.active;
        self.slots.remove(index);
        if was_active && !self.slots.is_empty() {
            let replacement = index.min(self.slots.len() - 1);
            self.active = self.slots[replacement].workspace_id;
        }
        self.overlay = None;
        self.notice = None;
        if self
            .pending_garden_visit
            .as_ref()
            .is_some_and(|(target, _)| target == path)
        {
            self.pending_garden_visit = None;
        }
        if self
            .pending_attention
            .as_ref()
            .is_some_and(|(target, _, _)| target == path)
        {
            self.pending_attention = None;
        }
        if self.pending_closeup_path.as_deref() == Some(path) {
            self.pending_closeup_path = None;
        }
        if self
            .pending_palette
            .as_ref()
            .is_some_and(|(target, _, _)| target == path)
        {
            self.pending_palette = None;
        }
        if self
            .pending_output_hit
            .as_ref()
            .is_some_and(|hit| hit.path == path)
        {
            self.pending_output_hit = None;
        }
    }

    /// Carry one identity-only Garden visit across the workspace composition
    /// teardown. It is consumed only by the prepared target workspace.
    pub fn schedule_garden_visit(
        &mut self,
        path: PathBuf,
        session: SessionId,
        agent: Option<AgentRuntimeId>,
    ) {
        self.pending_garden_visit = Some((path, GardenVisit { session, agent }));
    }

    #[must_use]
    pub fn take_garden_visit(&mut self, active_path: &Path) -> Option<GardenVisit> {
        if self
            .pending_garden_visit
            .as_ref()
            .is_some_and(|(path, _)| path == active_path)
        {
            return self.pending_garden_visit.take().map(|(_, visit)| visit);
        }
        None
    }

    /// Preserve Closeup for one keyboard-driven project transition. The target
    /// controller consumes the intent only after its lifecycle snapshot is in
    /// the reducer, choosing the remembered usable session or the first usable
    /// row when this project has not been visited yet.
    pub fn schedule_closeup(&mut self, path: PathBuf) {
        self.pending_closeup_path = Some(path);
    }

    #[must_use]
    pub fn take_closeup_session(&mut self, active_path: &Path) -> Option<SessionId> {
        if self.pending_closeup_path.as_deref() != Some(active_path) {
            return None;
        }
        self.pending_closeup_path = None;
        let slot = self.slot_for_path(active_path)?;
        if let Some(focused) = slot.focused_session
            && slot.sessions.iter().any(|session| {
                session.projected.id == focused
                    && session.projected.lifecycle.capabilities().can_use
            })
        {
            return Some(focused);
        }
        slot.sessions
            .iter()
            .find(|session| session.projected.lifecycle.capabilities().can_use)
            .map(|session| session.projected.id)
    }

    /// Remember the last stable session row focused by one workspace
    /// controller. Unknown workspaces and stale session identities are ignored.
    pub fn remember_session_focus(&mut self, workspace: WorkspaceId, session: SessionId) {
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.workspace_id == workspace)
        else {
            return;
        };
        if slot
            .sessions
            .iter()
            .any(|cached| cached.projected.id == session)
        {
            slot.focused_session = Some(session);
        }
    }

    /// Carry a workspace-local manual order across controller teardown.
    pub fn remember_session_order(&mut self, workspace: WorkspaceId, sessions: &[SessionId]) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.workspace_id == workspace)
        {
            slot.manual_session_order = Some(sessions.to_vec());
        }
    }

    /// Manual order only; untouched projects continue following daemon order.
    #[must_use]
    pub fn session_order_for_path(&self, path: &Path) -> Option<&[SessionId]> {
        self.slot_for_path(path)?.manual_session_order.as_deref()
    }

    /// Last session row focused in an already-open project.
    #[must_use]
    pub fn focused_session_for_path(&self, path: &Path) -> Option<SessionId> {
        self.slot_for_path(path)?.focused_session
    }

    /// Keep the active tab's inactive-Garden fallback current without retaining
    /// its workspace controller or Agent inventory.
    pub fn update_active_sessions(&mut self, sessions: &[ProjectedSession]) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.workspace_id == self.active)
        {
            slot.sessions = sessions
                .iter()
                .map(CachedGardenSession::from_projected)
                .collect();
            slot.focused_session = slot.focused_session.filter(|focused| {
                slot.sessions
                    .iter()
                    .any(|session| session.projected.id == *focused)
            });
            // The active project draws from its controller, so this cache is
            // only what the plot falls back to once the tab goes inactive. It
            // describes no observation until the lane makes one.
            slot.agents_observed = false;
        }
    }

    /// Attach one inactive project's daemon Agent inventory to its cached plots.
    ///
    /// The inventory is membership authority exactly as it is for the active
    /// project's `HomeProjection::with_agent_inventory`: a runtime it does not
    /// hold in a present state draws no rabbit, workspace-root runtimes belong
    /// to no plot, and a runtime naming a session this cache does not know is
    /// dropped rather than inventing a plot for it.
    ///
    /// Returns whether the projection changed, so the shell can redraw a Garden
    /// whose other material (session list, animation tick) stood still.
    pub fn apply_garden_inventory(&mut self, observation: &AgentWorkspaceObservation) -> bool {
        let inventory = &observation.inventory;
        if inventory.workspace_id == self.active {
            return false;
        }
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.workspace_id == inventory.workspace_id)
        else {
            return false;
        };
        let mut observed: BTreeMap<SessionId, Vec<GardenAgent>> = BTreeMap::new();
        for item in &inventory.runtimes {
            let Some(session_id) = item.runtime.session_id else {
                continue;
            };
            let Some(phase) = present_agent_phase(item.state, item.reported_phase) else {
                continue;
            };
            observed.entry(session_id).or_default().push(GardenAgent {
                runtime_id: item.runtime.agent_runtime_id,
                phase,
            });
        }
        let mut changed = !slot.agents_observed;
        slot.agents_observed = true;
        for session in &mut slot.sessions {
            let agents = observed.remove(&session.projected.id).unwrap_or_default();
            if session.agents != agents {
                session.agents = agents;
                changed = true;
            }
            let agent_status = observation
                .session_statuses
                .get(&session.projected.id)
                .copied();
            if session.agent_status != agent_status {
                session.agent_status = agent_status;
                changed = true;
            }
        }
        changed
    }

    /// Flatten every open project's cached sessions for the process-level
    /// Garden. The active project keeps its richer, current Agent projection;
    /// inactive projects remain read-only cached plots until visited.
    #[must_use]
    pub fn garden_projection(
        &self,
        active_sessions: &[GardenSession],
    ) -> (String, Vec<(WorkspaceId, GardenSession)>) {
        let multiple_projects = self.slots.len() > 1;
        let scope = if multiple_projects {
            format!("{} open projects", self.slots.len())
        } else {
            self.slots
                .first()
                .map_or_else(String::new, |slot| slot.label.clone())
        };
        let mut projected = Vec::new();
        for slot in &self.slots {
            if slot.workspace_id == self.active {
                projected.extend(active_sessions.iter().cloned().map(|session| {
                    (
                        slot.workspace_id,
                        project_labeled(session, slot, multiple_projects),
                    )
                }));
            } else {
                projected.extend(slot.sessions.iter().map(|session| {
                    (
                        slot.workspace_id,
                        project_labeled(
                            session.garden_session(slot.agents_observed),
                            slot,
                            multiple_projects,
                        ),
                    )
                }));
            }
        }
        (scope, projected)
    }

    #[must_use]
    pub fn replacement_path_after_close(&self, path: &Path) -> Option<&Path> {
        let index = self.slots.iter().position(|slot| slot.path == path)?;
        if self.slots.len() <= 1 {
            return None;
        }
        let replacement = if index + 1 < self.slots.len() {
            index + 1
        } else {
            index - 1
        };
        self.slots.get(replacement).map(WorkspaceSlot::path)
    }
}

fn project_labeled(
    mut session: GardenSession,
    slot: &WorkspaceSlot,
    multiple_projects: bool,
) -> GardenSession {
    session.sidebar.project = Some((slot.workspace_id, slot.label.clone()));
    if multiple_projects {
        session.label = format!("{} / {}", slot.label, session.label);
    }
    session
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AddWorkspace {
    candidates: Vec<Workspace>,
    opened: HashSet<PathBuf>,
    selected: HashSet<PathBuf>,
    cursor: usize,
    filter: crate::presentation::widgets::TextInput,
    directory: crate::presentation::widgets::TextInput,
    mode: AddWorkspaceMode,
}

impl AddWorkspace {
    fn new(registry: &[Workspace], opened: HashSet<PathBuf>) -> Self {
        Self {
            candidates: registry.to_vec(),
            opened,
            selected: HashSet::new(),
            cursor: 0,
            filter: crate::presentation::widgets::TextInput::new(),
            directory: crate::presentation::widgets::TextInput::new(),
            mode: AddWorkspaceMode::Registered,
        }
    }

    fn refresh(&mut self, registry: &[Workspace]) {
        let cursor_path = self
            .visible()
            .get(self.cursor)
            .map(|workspace| workspace.path.clone());
        self.candidates = registry.to_vec();
        let candidates = self
            .candidates
            .iter()
            .map(|workspace| workspace.path.clone())
            .collect::<HashSet<_>>();
        self.selected
            .retain(|path| candidates.contains(path) && !self.opened.contains(path));
        let visible = self.visible();
        self.cursor = cursor_path
            .and_then(|path| visible.iter().position(|workspace| workspace.path == path))
            .unwrap_or_else(|| self.cursor.min(visible.len().saturating_sub(1)));
    }

    fn visible(&self) -> Vec<&Workspace> {
        let filter = self.filter.value().to_lowercase();
        self.candidates
            .iter()
            .filter(|workspace| {
                filter.is_empty() || workspace.name.to_lowercase().contains(&filter)
            })
            .collect()
    }

    fn handle(&mut self, key: &Key) -> OverlayIntent {
        if matches!(key, Key::Tab | Key::BackTab) {
            self.mode = match self.mode {
                AddWorkspaceMode::Registered => AddWorkspaceMode::Directory,
                AddWorkspaceMode::Directory => AddWorkspaceMode::Registered,
            };
            return OverlayIntent::Stay;
        }
        if self.mode == AddWorkspaceMode::Directory {
            return self.handle_directory(key);
        }
        match key {
            Key::Up => self.cursor = self.cursor.saturating_sub(1),
            Key::Down => {
                self.cursor = (self.cursor + 1).min(self.visible().len().saturating_sub(1));
            }
            Key::Char(' ') => {
                let path = self
                    .visible()
                    .get(self.cursor)
                    .map(|workspace| workspace.path.clone());
                if let Some(path) = path.filter(|path| !self.opened.contains(path))
                    && !self.selected.remove(&path)
                {
                    self.selected.insert(path);
                }
            }
            Key::CtrlX => {
                let path = self
                    .visible()
                    .get(self.cursor)
                    .map(|workspace| workspace.path.clone());
                if let Some(path) = path.filter(|path| self.opened.contains(path)) {
                    return OverlayIntent::Close(path);
                }
            }
            Key::Enter => {
                let mut paths = self
                    .candidates
                    .iter()
                    .filter(|workspace| self.selected.contains(&workspace.path))
                    .map(|workspace| workspace.path.clone())
                    .collect::<Vec<_>>();
                if paths.is_empty()
                    && let Some(workspace) = self.visible().get(self.cursor)
                    && !self.opened.contains(&workspace.path)
                {
                    paths.push(workspace.path.clone());
                }
                return OverlayIntent::Add(paths);
            }
            Key::Escape => return OverlayIntent::Cancel,
            _ => {
                if search_input::edit(&mut self.filter, key, 256) {
                    self.cursor = 0;
                }
            }
        }
        OverlayIntent::Stay
    }

    fn handle_directory(&mut self, key: &Key) -> OverlayIntent {
        match key {
            Key::Enter => {
                let directory = self.directory.value().trim();
                if !directory.is_empty() {
                    return OverlayIntent::Add(vec![PathBuf::from(directory)]);
                }
            }
            Key::Escape => return OverlayIntent::Cancel,
            _ => {
                let _ = search_input::edit(&mut self.directory, key, 1024);
            }
        }
        OverlayIntent::Stay
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectSwitcher {
    selected: usize,
    filter: crate::presentation::widgets::TextInput,
}

impl ProjectSwitcher {
    fn visible(&self, slots: &[WorkspaceSlot]) -> Vec<FinderRow> {
        let query = self.filter.value();
        let mut rows = slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                fuzzy_score(&slot.label, query).map(|score| FinderRow {
                    target: FinderTarget::Workspace {
                        path: slot.path.clone(),
                        index,
                    },
                    label: slot.label.clone(),
                    context: None,
                    score,
                    order: index,
                })
            })
            .collect::<Vec<_>>();
        let project_count = slots.len();
        rows.extend(slots.iter().enumerate().flat_map(|(project_index, slot)| {
            slot.sessions
                .iter()
                .enumerate()
                .filter_map(move |(session_index, session)| {
                    let search = format!("{} / {}", slot.label, session.projected.label);
                    fuzzy_score(&search, query).map(|score| FinderRow {
                        target: FinderTarget::Session {
                            path: slot.path.clone(),
                            workspace: slot.workspace_id,
                            session: session.projected.id,
                        },
                        label: session.projected.label.clone(),
                        context: Some(slot.label.clone()),
                        score,
                        order: project_count + project_index * 10_000 + session_index,
                    })
                })
        }));
        if !query.is_empty() {
            rows.sort_by_key(|row| (row.score, row.order));
        }
        rows
    }

    fn handle(&mut self, key: &Key, slots: &[WorkspaceSlot]) -> OverlayIntent {
        match key {
            Key::Up => self.selected = self.selected.saturating_sub(1),
            Key::Down => {
                self.selected =
                    (self.selected + 1).min(self.visible(slots).len().saturating_sub(1));
            }
            Key::Char(digit @ '1'..='9') if self.filter.value().is_empty() => {
                let index = digit.to_digit(10).unwrap_or(1) as usize - 1;
                if let Some(slot) = slots.get(index) {
                    return OverlayIntent::Activate(slot.path.clone());
                }
            }
            Key::Enter => {
                if let Some(row) = self.visible(slots).get(self.selected) {
                    return row.intent();
                }
            }
            Key::CtrlX => {
                if let Some(FinderRow {
                    target: FinderTarget::Workspace { path, .. },
                    ..
                }) = self.visible(slots).get(self.selected)
                {
                    return OverlayIntent::Close(path.clone());
                }
            }
            Key::Escape => return OverlayIntent::Cancel,
            _ => {
                if search_input::edit(&mut self.filter, key, 256) {
                    self.selected = 0;
                }
            }
        }
        OverlayIntent::Stay
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FinderTarget {
    Workspace {
        path: PathBuf,
        index: usize,
    },
    Session {
        path: PathBuf,
        workspace: WorkspaceId,
        session: SessionId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FinderRow {
    target: FinderTarget,
    label: String,
    context: Option<String>,
    score: usize,
    order: usize,
}

impl FinderRow {
    fn intent(&self) -> OverlayIntent {
        match &self.target {
            FinderTarget::Workspace { path, .. } => OverlayIntent::Activate(path.clone()),
            FinderTarget::Session {
                path,
                workspace,
                session,
            } => OverlayIntent::Visit {
                path: path.clone(),
                workspace: *workspace,
                session: *session,
            },
        }
    }
}

/// Identity-bearing target for one cell range in the project bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectBarTarget {
    Workspace(PathBuf),
    Add,
    Attention,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectBarHit {
    columns: Range<usize>,
    target: ProjectBarTarget,
}

/// Rendered bar and the exact hit geometry produced with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectBar {
    pub line: String,
    hits: Vec<ProjectBarHit>,
}

impl ProjectBar {
    #[must_use]
    pub fn target_at(&self, column: usize) -> Option<&ProjectBarTarget> {
        self.hits
            .iter()
            .find(|hit| hit.columns.contains(&column))
            .map(|hit| &hit.target)
    }
}

fn render_project_bar_with_controls(
    deck: &WorkspaceDeck,
    width: usize,
    active: usize,
    labels: &[String],
    add_label: &str,
    attention: Option<(&str, Style)>,
) -> Option<ProjectBar> {
    let add_button = InlineButton::new(add_label);
    let attention_button = attention.map(|(label, style)| (InlineButton::new(label), style));
    // Reserve breathing room between project actions and the right-aligned
    // notification, even when the bar has no spare cells.
    let add_width = add_button.width()
        + attention_button
            .as_ref()
            .map_or(0, |(button, _)| 2 + button.width());

    let mut best = (active, active + 1);
    let mut best_count = 1;
    for start in 0..=active {
        for end in (active + 1)..=labels.len() {
            let used = project_bar_window_width(labels, start, end, add_width);
            let count = end - start;
            if used <= width && count > best_count {
                best = (start, end);
                best_count = count;
            }
        }
    }

    let (start, end) = best;
    let required = project_bar_window_width(labels, start, end, add_width);
    if required > width {
        return None;
    }
    let mut line = String::new();
    let mut hits = Vec::new();
    let mut column = 0;
    if start > 0 {
        let hidden = format!("… +{start} ");
        column += widgets::display_width(&hidden);
        line.push_str(&Style::new().dim().paint(&hidden));
    }
    for (index, label) in labels.iter().enumerate().take(end).skip(start) {
        let available = width.saturating_sub(column + add_width);
        let visible = widgets::clip_to_width(label, available);
        let span = widgets::display_width(&visible);
        line.push_str(&visible);
        hits.push(ProjectBarHit {
            columns: column..column + span,
            target: ProjectBarTarget::Workspace(deck.slots[index].path.clone()),
        });
        column += span;
    }
    if end < labels.len() && column < width.saturating_sub(add_width) {
        let hidden = format!("… +{} ", labels.len() - end);
        let hidden = widgets::clip_to_width(&hidden, width.saturating_sub(column + add_width));
        column += widgets::display_width(&hidden);
        line.push_str(&Style::new().dim().paint(&hidden));
    }
    // The chosen window already reserves space for the action buttons.
    let add = add_button.render(
        width.saturating_sub(column),
        Role::Accent.style().bold().reverse(),
    );
    let span = add.width;
    line.push_str(&add.line);
    hits.push(ProjectBarHit {
        columns: column..column + span,
        target: ProjectBarTarget::Add,
    });
    column += span;
    if let Some((attention_button, attention_style)) = attention_button {
        let gap = width.saturating_sub(column + attention_button.width());
        line.push_str(&" ".repeat(gap));
        column += gap;
        let attention = attention_button.render(width.saturating_sub(column), attention_style);
        line.push_str(&attention.line);
        hits.push(ProjectBarHit {
            columns: column..column + attention.width,
            target: ProjectBarTarget::Attention,
        });
    }
    Some(ProjectBar { line, hits })
}

/// Build a one-row tab bar whose selected tab is always inside the visible
/// contiguous window.
#[must_use]
pub fn project_bar(deck: &WorkspaceDeck, width: usize) -> ProjectBar {
    if width == 0 || deck.slots.is_empty() {
        return ProjectBar {
            line: String::new(),
            hits: Vec::new(),
        };
    }
    let active = deck.active_index();
    let labels = deck
        .slots
        .iter()
        .enumerate()
        .map(|(index, slot)| project_tab_label(index, active, slot))
        .collect::<Vec<_>>();
    let (attention_label, attention_style) = attention::indicator(&deck.slots);
    if let Some(bar) = render_project_bar_with_controls(
        deck,
        width,
        active,
        &labels,
        ADD_LABEL,
        Some((&attention_label, attention_style)),
    ) {
        return bar;
    }
    // Progressive compaction at narrow widths: compact `+ Open` -> `+` and
    // `! Action needed (N)` -> `!N` (dropping quiet "No action needed").
    let compact_attention = attention::compact_indicator(&deck.slots);
    if let Some(bar) = render_project_bar_with_controls(
        deck,
        width,
        active,
        &labels,
        "+",
        compact_attention
            .as_ref()
            .map(|(label, style)| (label.as_str(), *style)),
    ) {
        return bar;
    }
    // Extreme narrow fallback: preserve compact `!N` attention pill on the right
    // whenever pending actions exist, clipping the active project tab to fit.
    if let Some((label, style)) = compact_attention {
        let attention_button = InlineButton::new(&label);
        let attention_width = attention_button.width();
        if width > attention_width + 1 {
            let tab_budget = width - attention_width - 1;
            let visible = widgets::clip_to_width(&labels[active], tab_budget);
            let span = widgets::display_width(&visible);
            let gap = width.saturating_sub(span + attention_width);
            let attention = attention_button.render(attention_width, style);
            let line = format!("{visible}{}{}", " ".repeat(gap), attention.line);
            let start = span + gap;
            return ProjectBar {
                line,
                hits: vec![
                    ProjectBarHit {
                        columns: 0..span,
                        target: ProjectBarTarget::Workspace(deck.slots[active].path.clone()),
                    },
                    ProjectBarHit {
                        columns: start..start + attention.width,
                        target: ProjectBarTarget::Attention,
                    },
                ],
            };
        }
    }
    let visible = widgets::clip_to_width(&labels[active], width);
    let span = widgets::display_width(&visible);
    ProjectBar {
        line: visible,
        hits: vec![ProjectBarHit {
            columns: 0..span,
            target: ProjectBarTarget::Workspace(deck.slots[active].path.clone()),
        }],
    }
}

fn project_tab_label(index: usize, active: usize, slot: &WorkspaceSlot) -> String {
    let name = widgets::clip_to_width(slot.label(), TAB_NAME_WIDTH);
    let style = if index == active {
        Role::Accent.style().bold()
    } else {
        Style::new().dim()
    };
    let badge = attention::badge(slot);
    let badge_style = if badge.contains('!') {
        Role::Warning.style().bold()
    } else {
        style
    };
    format!(
        "{}{} ",
        style.paint(&format!(" {} {name} ({})", index + 1, slot.sessions.len())),
        badge_style.paint(&badge)
    )
}

fn project_bar_window_width(
    labels: &[String],
    start: usize,
    end: usize,
    add_width: usize,
) -> usize {
    let tabs = labels[start..end]
        .iter()
        .map(|label| widgets::display_width(label))
        .sum::<usize>();
    let hidden_left = if start > 0 {
        widgets::display_width(&format!("… +{start} "))
    } else {
        0
    };
    let hidden_right = if end < labels.len() {
        widgets::display_width(&format!("… +{} ", labels.len() - end))
    } else {
        0
    };
    tabs + hidden_left + hidden_right + add_width
}

/// Composite the open deck overlay over a Home frame.
#[must_use]
pub fn render_overlay(
    deck: &WorkspaceDeck,
    height: usize,
    width: usize,
    base: &[String],
) -> Vec<String> {
    match &deck.overlay {
        None => base.to_vec(),
        Some(DeckOverlay::Attention(list)) => attention::render(deck, list, height, width, base),
        Some(DeckOverlay::Knowledge(search)) => {
            knowledge_search::render(deck, search, height, width, base)
        }
        Some(DeckOverlay::Snippets(snippets)) => {
            snippets::render(deck, snippets, height, width, base)
        }
        Some(DeckOverlay::Unified(search)) => {
            unified_search::render(deck, search, height, width, base)
        }
        Some(DeckOverlay::Palette(palette)) => palette::render(deck, palette, height, width, base),
        Some(DeckOverlay::OutputSearch(search)) => {
            output_search::render(deck, search, height, width, base)
        }
        Some(DeckOverlay::Add(add)) => render_add(deck, add, height, width, base),
        Some(DeckOverlay::Switcher(switcher)) => {
            render_switcher(deck, switcher, height, width, base)
        }
    }
}

fn render_add(
    deck: &WorkspaceDeck,
    add: &AddWorkspace,
    height: usize,
    width: usize,
    base: &[String],
) -> Vec<String> {
    let inner = modal::modal_inner_width(width, 60);
    let reserved = modal::reserved_body_height(height, width, 13);
    if add.mode == AddWorkspaceMode::Directory {
        let input_line = if add.directory.is_empty() {
            format!(
                "{}{}",
                modal::filter_line("", 0, None),
                Role::Accent.style().dim().paint("/path/to/directory")
            )
        } else {
            modal::filter_line(
                add.directory.value(),
                add.directory.cursor(),
                add.directory.selection(),
            )
        };
        let mut body = vec![Style::new().dim().paint("  Directory"), input_line];
        let notice_row = deck.notice().map(|notice| modal::error_line(notice, inner));
        if reserved >= body.len() + 3 + usize::from(notice_row.is_some()) {
            body.push(String::new());
            body.push(
                Style::new()
                    .dim()
                    .paint("  Enter an existing directory to register and open it."),
            );
        }
        if let Some(notice) = notice_row {
            body.push(notice);
        }
        body.push(modal::footer("Enter add / Tab registered / Esc cancel"));
        return modal::render_body_over(height, width, base, "Add workspace", inner, 13, body);
    }
    let visible = add.visible();
    let rows = visible
        .iter()
        .enumerate()
        .map(|(index, workspace)| {
            let marker = modal::selection_marker(index == add.cursor);
            let opened = add.opened.contains(&workspace.path);
            let checked = opened || add.selected.contains(&workspace.path);
            let row = format!(
                "  {marker} [{}] {}",
                if opened {
                    '✓'
                } else if checked {
                    'x'
                } else {
                    ' '
                },
                workspace.name
            );
            if opened {
                Style::new().dim().paint(&row)
            } else if index == add.cursor {
                Role::Accent.style().bold().paint(&row)
            } else {
                row
            }
        })
        .collect::<Vec<_>>();
    let mut body = vec![modal::filter_line(
        add.filter.value(),
        add.filter.cursor(),
        add.filter.selection(),
    )];
    let chrome = 2 + usize::from(deck.notice().is_some());
    let list_cap = reserved.saturating_sub(chrome).min(8);
    body.extend(modal::bounded_list_rows(&rows, add.cursor, list_cap));
    if let Some(notice) = deck.notice() {
        body.push(modal::error_line(notice, inner));
    }
    body.push(modal::footer(
        "type filter / Space select / Tab directory / Ctrl-X close / Enter add / Esc",
    ));
    modal::render_body_over(height, width, base, "Add workspace", inner, 13, body)
}

fn render_switcher(
    deck: &WorkspaceDeck,
    switcher: &ProjectSwitcher,
    height: usize,
    width: usize,
    base: &[String],
) -> Vec<String> {
    let inner = modal::modal_inner_width(width, 64);
    let reserved = modal::reserved_body_height(height, width, 14);
    let visible = switcher.visible(&deck.slots);
    let rows = visible
        .iter()
        .enumerate()
        .map(|(row_index, row)| {
            let marker = modal::selection_marker(row_index == switcher.selected);
            let text = match &row.target {
                FinderTarget::Workspace { index, path } => {
                    let active = if path == deck.active_path() {
                        "  active"
                    } else {
                        ""
                    };
                    format!("  {marker} project  {}  {}{active}", index + 1, row.label)
                }
                FinderTarget::Session { .. } => format!(
                    "  {marker} session     {} / {}",
                    row.context.as_deref().unwrap_or_default(),
                    row.label
                ),
            };
            if row_index == switcher.selected {
                Role::Accent.style().bold().paint(&text)
            } else {
                text
            }
        })
        .collect::<Vec<_>>();
    let chrome = 2 + usize::from(deck.notice().is_some());
    let list_cap = reserved.saturating_sub(chrome).min(10);
    let mut body = vec![modal::filter_line(
        switcher.filter.value(),
        switcher.filter.cursor(),
        switcher.filter.selection(),
    )];
    body.extend(modal::bounded_list_rows(&rows, switcher.selected, list_cap));
    if let Some(notice) = deck.notice() {
        body.push(modal::error_line(notice, inner));
    }
    body.push(modal::footer(
        "type fuzzy filter / ↑↓ / Enter open / Ctrl-X close project / Esc",
    ));
    modal::render_body_over(
        height,
        width,
        base,
        "Find project or session",
        inner,
        14,
        body,
    )
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use usagi_core::domain::note::Scratchpad;
    use usagi_core::domain::session::{SessionOrigin, SessionRecord};
    use usagi_core::domain::session_lifecycle::AgentPhase;
    use usagi_core::domain::workspace_state::WorkspaceState;

    use super::*;

    fn snapshot(name: &str, path: &str) -> WorkspaceSnapshot {
        WorkspaceSnapshot::with_runtime_ids(
            Workspace {
                name: name.to_owned(),
                path: PathBuf::from(path),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            WorkspaceState::default(),
            WorkspaceId::new(),
            Vec::new(),
        )
    }

    fn snapshot_with_session(name: &str, path: &str, session: &str) -> WorkspaceSnapshot {
        snapshot_with_sessions(name, path, &[session])
    }

    pub(super) fn snapshot_with_sessions(
        name: &str,
        path: &str,
        sessions: &[&str],
    ) -> WorkspaceSnapshot {
        let state = WorkspaceState {
            sessions: sessions
                .iter()
                .map(|session| SessionRecord {
                    name: (*session).to_owned(),
                    display_name: None,
                    origin: SessionOrigin::Human,
                    started_from: None,
                    root: PathBuf::from(path).join(session),
                    created_at: Utc::now(),
                    last_active: None,
                    notes: Scratchpad::default(),
                    prs: Vec::new(),
                })
                .collect(),
            ..WorkspaceState::default()
        };
        let session_ids = state.sessions.iter().map(|_| SessionId::new()).collect();
        WorkspaceSnapshot::with_runtime_ids(
            Workspace {
                name: name.to_owned(),
                path: PathBuf::from(path),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            state,
            WorkspaceId::new(),
            session_ids,
        )
    }

    #[test]
    fn deck_deduplicates_paths_and_commits_activation_by_identity() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = snapshot("beta", "/beta");
        let duplicate = snapshot("alpha again", "/alpha");
        let mut deck = WorkspaceDeck::new(&alpha);
        deck.append_snapshots(&[beta.clone(), duplicate]);
        assert_eq!(
            deck.paths(),
            vec![PathBuf::from("/alpha"), PathBuf::from("/beta")]
        );
        deck.activate_snapshot(&beta);
        assert_eq!(deck.active_path(), Path::new("/beta"));
        assert_eq!(deck.slots()[1].workspace_id(), beta.workspace_id);
        assert_eq!(deck.path_at(1), Some(Path::new("/beta")));
        assert_eq!(deck.path_at(2), None);
        assert_eq!(WorkspaceDeck::from_snapshots(&[]), None);

        let absent = snapshot("absent", "/absent");
        deck.activate_snapshot(&absent);
        assert_eq!(deck.active_path(), Path::new("/beta"));
    }

    #[test]
    fn adjacent_paths_follow_deck_order_and_wrap() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = snapshot("beta", "/beta");
        let gamma = snapshot("gamma", "/gamma");
        let mut deck =
            WorkspaceDeck::from_snapshots(&[alpha.clone(), beta, gamma.clone()]).unwrap();

        assert_eq!(deck.previous_path(), Path::new("/gamma"));
        assert_eq!(deck.next_path(), Path::new("/beta"));

        deck.activate_snapshot(&gamma);
        assert_eq!(deck.previous_path(), Path::new("/beta"));
        assert_eq!(deck.next_path(), Path::new("/alpha"));

        let single = WorkspaceDeck::new(&alpha);
        assert_eq!(single.previous_path(), Path::new("/alpha"));
        assert_eq!(single.next_path(), Path::new("/alpha"));
    }

    #[test]
    fn deck_keeps_each_projects_last_valid_session_focus() {
        let alpha = snapshot_with_sessions("alpha", "/alpha", &["first", "second"]);
        let beta = snapshot_with_session("beta", "/beta", "other");
        let first = alpha.session_ids[0];
        let second = alpha.session_ids[1];
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha.clone(), beta.clone()]).unwrap();

        assert_eq!(deck.focused_session_for_path(&alpha.workspace.path), None);
        deck.remember_session_focus(alpha.workspace_id, second);
        deck.remember_session_focus(alpha.workspace_id, SessionId::new());
        deck.remember_session_focus(WorkspaceId::new(), first);
        assert_eq!(
            deck.focused_session_for_path(&alpha.workspace.path),
            Some(second)
        );
        assert_eq!(deck.focused_session_for_path(Path::new("/missing")), None);

        deck.activate_snapshot(&beta);
        deck.activate_snapshot(&alpha);
        assert_eq!(
            deck.focused_session_for_path(&alpha.workspace.path),
            Some(second)
        );

        let first_only = vec![ProjectedSession::from_record(
            first,
            &alpha.state.sessions[0],
        )];
        deck.update_active_sessions(&first_only);
        assert_eq!(deck.focused_session_for_path(&alpha.workspace.path), None);

        deck.remember_session_focus(alpha.workspace_id, first);
        let mut without_focused = alpha;
        without_focused.state.sessions.clear();
        without_focused.session_ids.clear();
        deck.activate_snapshot(&without_focused);
        assert_eq!(
            deck.focused_session_for_path(&without_focused.workspace.path),
            None
        );
    }

    #[test]
    fn closeup_transition_prefers_remembered_then_first_usable_session() {
        let alpha = snapshot_with_session("alpha", "/alpha", "alpha-session");
        let mut beta = snapshot_with_sessions("beta", "/beta", &["failed", "first", "remembered"]);
        let failed = beta.session_ids[0];
        let first = beta.session_ids[1];
        let remembered = beta.session_ids[2];
        beta.session_lifecycles.insert(
            failed,
            usagi_core::domain::session_lifecycle::SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Failed,
                failure_stage: None,
                failure_summary: Some("unavailable".to_owned()),
            },
        );
        let mut unavailable = snapshot_with_session("gamma", "/gamma", "failed");
        unavailable.session_lifecycles.insert(
            unavailable.session_ids[0],
            usagi_core::domain::session_lifecycle::SessionLifecycleProjection {
                lifecycle: SessionLifecycle::Failed,
                failure_stage: None,
                failure_summary: Some("unavailable".to_owned()),
            },
        );
        let mut deck =
            WorkspaceDeck::from_snapshots(&[alpha.clone(), beta.clone(), unavailable.clone()])
                .unwrap();

        deck.schedule_closeup(beta.workspace.path.clone());
        assert_eq!(
            deck.take_closeup_session(&alpha.workspace.path),
            None,
            "another controller cannot consume the pending target"
        );
        assert_eq!(deck.take_closeup_session(&beta.workspace.path), Some(first));
        assert_eq!(deck.take_closeup_session(&beta.workspace.path), None);

        deck.schedule_closeup(unavailable.workspace.path.clone());
        assert_eq!(
            deck.take_closeup_session(&unavailable.workspace.path),
            None,
            "a project with no usable session stays in Switch"
        );

        deck.remember_session_focus(beta.workspace_id, remembered);
        deck.schedule_closeup(beta.workspace.path.clone());
        assert_eq!(
            deck.take_closeup_session(&beta.workspace.path),
            Some(remembered)
        );
    }

    #[test]
    fn close_falls_right_then_left_and_last_has_no_replacement() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = snapshot("beta", "/beta");
        let gamma = snapshot("gamma", "/gamma");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha, beta.clone(), gamma]).unwrap();
        deck.activate_snapshot(&beta);
        deck.schedule_closeup(beta.workspace.path.clone());
        assert_eq!(
            deck.replacement_path_after_close(Path::new("/beta")),
            Some(Path::new("/gamma"))
        );
        deck.close_path(Path::new("/beta"));
        assert_eq!(deck.take_closeup_session(Path::new("/beta")), None);
        assert_eq!(deck.active_path(), Path::new("/gamma"));
        assert_eq!(
            deck.replacement_path_after_close(Path::new("/gamma")),
            Some(Path::new("/alpha"))
        );
        deck.close_path(Path::new("/gamma"));
        assert_eq!(deck.active_path(), Path::new("/alpha"));
        assert_eq!(deck.replacement_path_after_close(Path::new("/alpha")), None);
        deck.close_path(Path::new("/missing"));
    }

    #[test]
    fn add_overlay_keeps_registry_order_and_disables_open_paths() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = Workspace::new("beta", "/beta");
        let gamma = Workspace::new("gamma", "/gamma");
        let mut deck = WorkspaceDeck::new(&alpha);
        deck.open_add(&[alpha.workspace, beta, gamma]);
        assert_eq!(
            deck.handle_overlay_key(&Key::Char(' ')),
            OverlayIntent::Stay
        );
        assert_eq!(deck.handle_overlay_key(&Key::Down), OverlayIntent::Stay);
        assert_eq!(
            deck.handle_overlay_key(&Key::Char(' ')),
            OverlayIntent::Stay
        );
        assert_eq!(deck.handle_overlay_key(&Key::Down), OverlayIntent::Stay);
        assert_eq!(
            deck.handle_overlay_key(&Key::Char(' ')),
            OverlayIntent::Stay
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Add(vec![PathBuf::from("/beta"), PathBuf::from("/gamma")])
        );
    }

    #[test]
    fn add_overlay_filters_edits_and_cancels_without_mutating_the_deck() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = Workspace::new("beta", "/beta");
        let mut deck = WorkspaceDeck::new(&alpha);
        assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);

        deck.open_add(&[alpha.workspace, beta]);
        assert_eq!(
            deck.handle_overlay_key(&Key::Char('b')),
            OverlayIntent::Stay
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Paste("et".to_owned())),
            OverlayIntent::Stay
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Backspace),
            OverlayIntent::Stay
        );
        assert_eq!(deck.handle_overlay_key(&Key::Up), OverlayIntent::Stay);
        assert_eq!(deck.handle_overlay_key(&Key::Other), OverlayIntent::Stay);
        assert_eq!(deck.handle_overlay_key(&Key::Tab), OverlayIntent::Stay);
        assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Cancel);
        assert_eq!(deck.paths(), vec![PathBuf::from("/alpha")]);
    }

    #[test]
    fn add_overlay_accepts_an_existing_directory_path() {
        let alpha = snapshot("alpha", "/alpha");
        let mut deck = WorkspaceDeck::new(&alpha);
        deck.open_add(std::slice::from_ref(&alpha.workspace));

        assert_eq!(deck.handle_overlay_key(&Key::Tab), OverlayIntent::Stay);
        assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);
        assert_eq!(
            deck.handle_overlay_key(&Key::Char('x')),
            OverlayIntent::Stay
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Backspace),
            OverlayIntent::Stay
        );
        assert_eq!(deck.handle_overlay_key(&Key::Down), OverlayIntent::Stay);
        assert_eq!(deck.handle_overlay_key(&Key::Tab), OverlayIntent::Stay);
        assert_eq!(deck.handle_overlay_key(&Key::Tab), OverlayIntent::Stay);
        assert_eq!(
            deck.handle_overlay_key(&Key::Paste(" /projects/new workspace ".to_owned())),
            OverlayIntent::Stay
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Add(vec![PathBuf::from("/projects/new workspace")])
        );
    }

    #[test]
    fn add_overlay_refreshes_candidates_without_losing_the_current_interaction() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = Workspace::new("beta", "/beta");
        let gamma = Workspace::new("gamma", "/gamma");
        let mut deck = WorkspaceDeck::new(&alpha);
        deck.open_add(&[alpha.workspace.clone(), beta.clone()]);
        assert!(deck.add_overlay_open());
        let _ = deck.handle_overlay_key(&Key::Down);
        let _ = deck.handle_overlay_key(&Key::Char(' '));

        deck.refresh_add(&[alpha.workspace.clone(), beta, gamma]);
        let _ = deck.handle_overlay_key(&Key::Down);
        let _ = deck.handle_overlay_key(&Key::Char(' '));
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Add(vec![PathBuf::from("/beta"), PathBuf::from("/gamma")])
        );

        deck.refresh_add(std::slice::from_ref(&alpha.workspace));
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Add(Vec::new())
        );

        deck.close_overlay();
        deck.refresh_add(&[]);
        assert!(!deck.add_overlay_open());
    }

    #[test]
    fn add_overlay_closes_only_the_open_workspace_under_its_cursor() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = Workspace::new("beta", "/beta");
        let mut deck = WorkspaceDeck::new(&alpha);
        deck.open_add(&[alpha.workspace, beta]);

        assert_eq!(
            deck.handle_overlay_key(&Key::CtrlX),
            OverlayIntent::Close(PathBuf::from("/alpha"))
        );
        assert_eq!(deck.handle_overlay_key(&Key::Down), OverlayIntent::Stay);
        assert_eq!(deck.handle_overlay_key(&Key::CtrlX), OverlayIntent::Stay);

        // Plain `x` remains filter text; close does not steal a searchable name.
        assert_eq!(
            deck.handle_overlay_key(&Key::Char('x')),
            OverlayIntent::Stay
        );
    }

    #[test]
    fn switcher_reaches_tenth_tab_and_closes_selected_identity() {
        let snapshots = (0..10)
            .map(|index| snapshot(&format!("project-{index}"), &format!("/project-{index}")))
            .collect::<Vec<_>>();
        let mut deck = WorkspaceDeck::from_snapshots(&snapshots).unwrap();
        deck.open_switcher();
        for _ in 0..9 {
            assert_eq!(deck.handle_overlay_key(&Key::Down), OverlayIntent::Stay);
        }
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Activate(PathBuf::from("/project-9"))
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::CtrlX),
            OverlayIntent::Close(PathBuf::from("/project-9"))
        );
    }

    #[test]
    fn switcher_supports_direct_digits_navigation_and_cancel() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = snapshot("beta", "/beta");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha, beta]).unwrap();
        deck.open_switcher();
        assert_eq!(deck.handle_overlay_key(&Key::Up), OverlayIntent::Stay);
        assert_eq!(
            deck.handle_overlay_key(&Key::Char('2')),
            OverlayIntent::Activate(PathBuf::from("/beta"))
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Char('9')),
            OverlayIntent::Stay
        );
        assert_eq!(deck.handle_overlay_key(&Key::Tab), OverlayIntent::Stay);
        assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Cancel);

        let mut empty = ProjectSwitcher {
            selected: 0,
            filter: crate::presentation::widgets::TextInput::new(),
        };
        assert_eq!(empty.handle(&Key::Enter, &[]), OverlayIntent::Stay);
        assert_eq!(empty.handle(&Key::CtrlX, &[]), OverlayIntent::Stay);
    }

    #[test]
    fn finder_fuzzy_filters_sessions_and_returns_stable_identity() {
        let alpha = snapshot_with_session("alpha", "/alpha", "build");
        let beta = snapshot_with_session("beta", "/beta", "Review Queue");
        let expected = OverlayIntent::Visit {
            path: beta.workspace.path.clone(),
            workspace: beta.workspace_id,
            session: beta.session_ids[0],
        };
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha, beta]).unwrap();
        deck.open_switcher();

        assert_eq!(
            deck.handle_overlay_key(&Key::Char('r')),
            OverlayIntent::Stay
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Paste("vw".to_owned())),
            OverlayIntent::Stay
        );
        assert_eq!(deck.handle_overlay_key(&Key::Enter), expected);
        assert_eq!(
            deck.handle_overlay_key(&Key::Backspace),
            OverlayIntent::Stay
        );
        assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Cancel);
    }

    #[test]
    fn finder_ranks_contiguous_matches_before_gapped_matches() {
        assert!(fuzzy_score("Review Queue", "REV").is_some());
        assert!(fuzzy_score("ready event", "rev").is_some());
        assert!(
            fuzzy_score("Review Queue", "rev").unwrap()
                < fuzzy_score("ready event", "rev").unwrap()
        );
        assert_eq!(fuzzy_score("cleanup", "xyz"), None);

        let snapshots = [
            snapshot_with_session("alpha", "/alpha", "ready event"),
            snapshot_with_session("beta", "/beta", "Review Queue"),
        ];
        let deck = WorkspaceDeck::from_snapshots(&snapshots).unwrap();
        let switcher = ProjectSwitcher {
            selected: 0,
            filter: crate::presentation::widgets::TextInput::with_value("rev"),
        };
        let visible = switcher.visible(deck.slots());
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].label, "Review Queue");
        assert_eq!(visible[1].label, "ready event");
    }

    #[test]
    fn project_bar_counts_sessions_per_project_and_refreshes_after_changes() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = snapshot_with_sessions("beta", "/beta", &["build", "review"]);
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha, beta.clone()]).unwrap();
        let bar = project_bar(&deck, 100);
        assert!(bar.line.contains("1 alpha (0)"));
        assert!(bar.line.contains("2 beta (2)"));

        deck.activate_snapshot(&beta);
        let mut sessions = deck.slots()[1].projected_sessions();
        sessions.pop();
        deck.update_active_sessions(&sessions);
        assert!(project_bar(&deck, 100).line.contains("2 beta (1)"));
        deck.update_active_sessions(&[]);
        assert!(project_bar(&deck, 100).line.contains("2 beta (0)"));
        deck.activate_snapshot(&beta);
        assert!(project_bar(&deck, 100).line.contains("2 beta (2)"));
    }

    #[test]
    fn project_bar_count_cells_belong_to_the_project_even_with_cjk_and_multiple_digits() {
        let alpha = snapshot_with_sessions("兎プロジェクトの長い名前", "/alpha", &["session"; 12]);
        let beta = snapshot("beta", "/beta");
        let deck = WorkspaceDeck::from_snapshots(&[alpha, beta]).unwrap();
        for width in [1, 24, 50, 100] {
            let bar = project_bar(&deck, width);
            assert!(widgets::display_width(&bar.line) <= width);
            for hit in &bar.hits {
                for column in hit.columns.clone() {
                    assert_eq!(bar.target_at(column), Some(&hit.target));
                }
            }
        }
        let bar = project_bar(&deck, 100);
        assert!(bar.line.contains(" (12)"));
        let hit = &bar.hits[0];
        assert_eq!(
            hit.target,
            ProjectBarTarget::Workspace(PathBuf::from("/alpha"))
        );
        let name = widgets::clip_to_width(deck.slots()[0].label(), TAB_NAME_WIDTH);
        let count_start = widgets::display_width(&format!(" 1 {name} "));
        for column in count_start..count_start + 4 {
            assert_eq!(bar.target_at(column), Some(&hit.target));
        }
        assert!(bar.line.contains("2 beta (0)"));
    }

    #[test]
    fn narrow_cjk_bar_keeps_active_identity_visible_and_hits_exact_path() {
        let alpha = snapshot("長い兎プロジェクト", "/alpha");
        let beta = snapshot("別の長い名前", "/beta");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha, beta.clone()]).unwrap();
        deck.activate_snapshot(&beta);
        let bar = project_bar(&deck, 24);
        assert!(widgets::display_width(&bar.line) <= 24);
        let hit = bar
            .hits
            .iter()
            .find(|hit| matches!(&hit.target, ProjectBarTarget::Workspace(path) if path == Path::new("/beta")))
            .unwrap();
        assert_eq!(bar.target_at(hit.columns.start), Some(&hit.target));
    }

    #[test]
    fn project_bar_handles_empty_wide_and_both_overflow_directions() {
        let alpha = snapshot("alpha", "/alpha");
        let snapshots = (0..10)
            .map(|index| snapshot(&format!("project-{index}"), &format!("/project-{index}")))
            .collect::<Vec<_>>();
        let mut empty = WorkspaceDeck::new(&alpha);
        empty.close_path(Path::new("/alpha"));
        assert_eq!(project_bar(&empty, 80).line, "");
        assert_eq!(project_bar(&WorkspaceDeck::new(&alpha), 0).line, "");

        let wide = project_bar(&WorkspaceDeck::from_snapshots(&snapshots[..3]).unwrap(), 80);
        assert!(wide.line.contains("project-0"));
        assert!(wide.line.contains("project-1"));
        assert!(
            wide.hits
                .iter()
                .any(|hit| hit.target == ProjectBarTarget::Add)
        );

        let left = WorkspaceDeck::from_snapshots(&snapshots).unwrap();
        let right_overflow = project_bar(&left, 60);
        assert!(right_overflow.line.contains("… +"));

        let mut right = left;
        right.activate_snapshot(&snapshots[9]);
        let left_overflow = project_bar(&right, 60);
        assert!(left_overflow.line.contains("… +"));
    }

    #[test]
    fn add_button_clicks_include_plus_and_both_padding_cells() {
        let deck = WorkspaceDeck::new(&snapshot("alpha", "/alpha"));
        let bar = project_bar(&deck, 80);
        let hit = bar
            .hits
            .iter()
            .find(|hit| hit.target == ProjectBarTarget::Add)
            .expect("the add button is visible");
        assert_eq!(hit.columns.len(), InlineButton::new(ADD_LABEL).width());
        for column in [
            hit.columns.start,
            hit.columns.start + 1,
            hit.columns.end - 1,
        ] {
            assert_eq!(bar.target_at(column), Some(&ProjectBarTarget::Add));
        }
    }

    #[test]
    fn garden_flattens_every_open_project_and_carries_a_visit_across_activation() {
        let alpha = snapshot_with_session("alpha", "/alpha", "build");
        let beta = snapshot_with_session("beta", "/beta", "review");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha.clone(), beta.clone()]).unwrap();
        assert_eq!(
            deck.path_for_workspace(beta.workspace_id),
            Some(beta.workspace.path.as_path())
        );
        assert_eq!(deck.path_for_workspace(WorkspaceId::new()), None);
        let active = vec![GardenSession {
            sidebar: crate::presentation::widgets::garden::sidebar::SessionDetails::default(),
            id: alpha.session_ids[0],
            label: "◆ Manager · build".to_owned(),
            lifecycle: SessionLifecycle::Available,
            failure_summary: None,
            agents_observed: true,
            agents: Vec::new(),
            agent_status: None,
            pending_decisions: 0,
            pr_merged: false,
        }];

        let (scope, sessions) = deck.garden_projection(&active);
        assert_eq!(scope, "2 open projects");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].0, alpha.workspace_id);
        assert_eq!(sessions[0].1.label, "alpha / ◆ Manager · build");
        assert_eq!(sessions[1].0, beta.workspace_id);
        assert_eq!(sessions[1].1.label, "beta / review");

        let agent = AgentRuntimeId::new();
        deck.schedule_garden_visit(
            beta.workspace.path.clone(),
            beta.session_ids[0],
            Some(agent),
        );
        assert_eq!(deck.take_garden_visit(&alpha.workspace.path), None);
        assert_eq!(
            deck.take_garden_visit(&beta.workspace.path),
            Some(GardenVisit {
                session: beta.session_ids[0],
                agent: Some(agent),
            })
        );
        assert_eq!(deck.take_garden_visit(&beta.workspace.path), None);
    }

    #[test]
    fn garden_cache_tracks_active_rows_and_single_project_labels_stay_compact() {
        let alpha = snapshot_with_session("alpha", "/alpha", "old");
        let beta = snapshot_with_session("beta", "/beta", "review");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha.clone(), beta.clone()]).unwrap();
        let fresh = ProjectedSession::from_record(
            alpha.session_ids[0],
            &SessionRecord {
                name: "fresh".to_owned(),
                display_name: None,
                origin: SessionOrigin::Human,
                started_from: None,
                root: PathBuf::from("/alpha/fresh"),
                created_at: Utc::now(),
                last_active: None,
                notes: Scratchpad::default(),
                prs: Vec::new(),
            },
        );
        deck.update_active_sessions(std::slice::from_ref(&fresh));
        deck.activate_snapshot(&beta);
        let active_beta = deck.slots[1].sessions[0].garden_session(false);
        let (_, sessions) = deck.garden_projection(std::slice::from_ref(&active_beta));
        assert_eq!(sessions[0].1.label, "alpha / fresh");

        let single = WorkspaceDeck::new(&alpha);
        let active_alpha = single.slots[0].sessions[0].garden_session(false);
        let (scope, sessions) = single.garden_projection(std::slice::from_ref(&active_alpha));
        assert_eq!(scope, "alpha");
        assert_eq!(sessions[0].1.label, "old");

        let mut empty = single;
        empty.close_path(Path::new("/alpha"));
        empty.update_active_sessions(&[]);
        assert_eq!(empty.garden_projection(&[]), (String::new(), Vec::new()));
    }

    fn runtime_ref(
        workspace: WorkspaceId,
        session: Option<SessionId>,
    ) -> usagi_core::domain::id::AgentRuntimeRef {
        usagi_core::domain::id::AgentRuntimeRef {
            agent_runtime_id: usagi_core::domain::id::AgentRuntimeId::new(),
            terminal: usagi_core::domain::id::TerminalRef {
                daemon_generation: usagi_core::domain::id::DaemonGeneration::new(),
                terminal_id: usagi_core::domain::id::TerminalId::new(),
                workspace_id: workspace,
                session_id: session,
                worktree_id: usagi_core::domain::id::WorktreeId::new(),
            },
            session_id: session,
        }
    }

    /// The plot the deck projects for one open project, of which these
    /// fixtures give every project exactly one.
    fn plot_of(deck: &WorkspaceDeck, workspace: WorkspaceId) -> GardenSession {
        deck.garden_projection(&[])
            .1
            .into_iter()
            .find(|(id, _)| *id == workspace)
            .expect("every open project owns a plot")
            .1
    }

    fn inventory(
        workspace: WorkspaceId,
        runtimes: Vec<(
            usagi_core::domain::id::AgentRuntimeRef,
            usagi_core::domain::agent::AgentRuntimeInventoryState,
        )>,
    ) -> AgentWorkspaceObservation {
        AgentWorkspaceObservation {
            inventory: usagi_core::domain::agent::AgentInventory {
                workspace_id: workspace,
                runtimes: runtimes
                    .into_iter()
                    .map(
                        |(runtime, state)| usagi_core::domain::agent::AgentRuntimeInventoryItem {
                            integration: None,
                            reported_phase: None,
                            operation_id: None,
                            agent_id: None,
                            launch_provenance: None,
                            runtime,
                            continuation: usagi_core::domain::id::AgentContinuationRef::new(),
                            state,
                            resumed_from: None,
                        },
                    )
                    .collect(),
                resumable: Vec::new(),
            },
            session_statuses: BTreeMap::new(),
        }
    }

    fn inventory_with_status(
        workspace: WorkspaceId,
        runtimes: Vec<(
            usagi_core::domain::id::AgentRuntimeRef,
            usagi_core::domain::agent::AgentRuntimeInventoryState,
        )>,
        session: SessionId,
        status: AgentStatus,
    ) -> AgentWorkspaceObservation {
        let mut observation = inventory(workspace, runtimes);
        observation.session_statuses.insert(session, status);
        observation
    }

    /// The Garden draws every open project, so an inactive project's plots take
    /// their rabbits from the daemon inventory observed for *that* workspace.
    #[test]
    fn an_inactive_projects_plot_draws_the_agents_observed_for_its_own_workspace() {
        use usagi_core::domain::agent::AgentRuntimeInventoryState;

        let alpha = snapshot_with_session("alpha", "/alpha", "build");
        let beta = snapshot_with_session("beta", "/beta", "review");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha, beta.clone()]).unwrap();

        // Before any observation the plot stays the read-only one: an empty
        // cached list is not evidence that the project owns no Agents.
        let plot = plot_of(&deck, beta.workspace_id);
        assert!(!plot.agents_observed);
        assert_eq!(
            plot.agents,
            [] as [crate::presentation::widgets::agent_status::AgentStatus; 0]
        );

        let live = runtime_ref(beta.workspace_id, Some(beta.session_ids[0]));
        let closed = runtime_ref(beta.workspace_id, Some(beta.session_ids[0]));
        let root = runtime_ref(beta.workspace_id, None);
        let foreign = runtime_ref(beta.workspace_id, Some(SessionId::new()));
        assert!(deck.apply_garden_inventory(&inventory_with_status(
            beta.workspace_id,
            vec![
                (live.clone(), AgentRuntimeInventoryState::Live),
                (closed, AgentRuntimeInventoryState::Exited),
                (root, AgentRuntimeInventoryState::Live),
                (foreign, AgentRuntimeInventoryState::Live),
            ],
            beta.session_ids[0],
            AgentStatus::Idle,
        )));

        let plot = plot_of(&deck, beta.workspace_id);
        assert!(plot.agents_observed);
        assert_eq!(plot.agent_status, Some(AgentStatus::Idle));
        // Only the runtime that owns a tab in a known session becomes a rabbit.
        assert_eq!(
            plot.agents
                .iter()
                .map(|agent| (agent.runtime_id, agent.phase))
                .collect::<Vec<_>>(),
            vec![(live.agent_runtime_id, AgentPhase::Running)]
        );
        // Re-observing the same inventory changes no draw material.
        assert!(!deck.apply_garden_inventory(&inventory_with_status(
            beta.workspace_id,
            vec![(live.clone(), AgentRuntimeInventoryState::Live)],
            beta.session_ids[0],
            AgentStatus::Idle,
        )));
        let mut stopped = inventory_with_status(
            beta.workspace_id,
            vec![(live, AgentRuntimeInventoryState::Live)],
            beta.session_ids[0],
            AgentStatus::Running,
        );
        stopped.inventory.runtimes[0].reported_phase = Some(AgentPhase::RateLimited);
        assert!(deck.apply_garden_inventory(&stopped));
        assert_eq!(
            plot_of(&deck, beta.workspace_id).agents[0].phase,
            AgentPhase::RateLimited
        );
        // The Agent leaving is membership too: the rabbit goes with it.
        assert!(deck.apply_garden_inventory(&inventory(beta.workspace_id, Vec::new())));
        let plot = plot_of(&deck, beta.workspace_id);
        assert!(plot.agents_observed);
        assert_eq!(
            plot.agents,
            [] as [crate::presentation::widgets::agent_status::AgentStatus; 0]
        );
        assert_eq!(plot.agent_status, None);
    }

    /// The active project's own controller owns its plots, and a cached
    /// lifecycle that is not `Available` describes a transition this deck
    /// stopped watching — neither may be overwritten by an observation.
    #[test]
    fn garden_observation_skips_the_active_project_and_cached_transitions() {
        use usagi_core::domain::agent::AgentRuntimeInventoryState;

        let alpha = snapshot_with_session("alpha", "/alpha", "build");
        let beta = snapshot_with_session("beta", "/beta", "review");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha.clone(), beta.clone()]).unwrap();
        let active_runtime = runtime_ref(alpha.workspace_id, Some(alpha.session_ids[0]));
        assert!(!deck.apply_garden_inventory(&inventory(
            alpha.workspace_id,
            vec![(active_runtime, AgentRuntimeInventoryState::Live)],
        )));
        // A workspace no tab holds is not a plot of this deck either.
        assert!(!deck.apply_garden_inventory(&inventory(WorkspaceId::new(), Vec::new())));

        deck.slots[1].sessions[0].projected.lifecycle = SessionLifecycle::Creating;
        let creating = runtime_ref(beta.workspace_id, Some(beta.session_ids[0]));
        assert!(deck.apply_garden_inventory(&inventory(
            beta.workspace_id,
            vec![(creating, AgentRuntimeInventoryState::Live)],
        )));
        let plot = plot_of(&deck, beta.workspace_id);
        assert!(!plot.agents_observed);
        assert_eq!(
            plot.agents,
            [] as [crate::presentation::widgets::agent_status::AgentStatus; 0]
        );
    }

    /// Rebuilding a slot's cache — the active tab's sessions changing, or a tab
    /// being activated — drops the observation it carried, so a plot never
    /// shows Agents that belong to a session list it no longer describes.
    #[test]
    fn rebuilding_a_slots_cache_forgets_its_garden_observation() {
        use usagi_core::domain::agent::AgentRuntimeInventoryState;

        let alpha = snapshot_with_session("alpha", "/alpha", "build");
        let beta = snapshot_with_session("beta", "/beta", "review");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha.clone(), beta.clone()]).unwrap();
        let runtime = runtime_ref(beta.workspace_id, Some(beta.session_ids[0]));
        assert!(deck.apply_garden_inventory(&inventory(
            beta.workspace_id,
            vec![(runtime, AgentRuntimeInventoryState::Live)],
        )));

        deck.activate_snapshot(&beta);
        assert!(!deck.slots[1].agents_observed);

        // The now-active project's cache is a fallback for when its tab goes
        // inactive again; it claims no observation of its own.
        deck.update_active_sessions(&[ProjectedSession::from_record(
            beta.session_ids[0],
            &beta.state.sessions[0],
        )]);
        assert!(!deck.slots[1].agents_observed);
    }

    #[test]
    fn closing_a_pending_garden_projects_tab_discards_the_visit() {
        use std::sync::Arc;
        use usagi_core::domain::id::{DaemonGeneration, TerminalId, TerminalRef, WorktreeId};
        use usagi_core::usecase::terminal_search::{
            OutputMatch, SearchTerminalKind, TerminalSearchResult,
        };

        let alpha = snapshot("alpha", "/alpha");
        let beta = snapshot("beta", "/beta");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha, beta.clone()]).unwrap();
        let session = SessionId::new();
        deck.schedule_garden_visit(beta.workspace.path.clone(), session, None);
        deck.pending_output_hit = Some(output_search::Hit {
            path: beta.workspace.path.clone(),
            source: Arc::new(TerminalSearchResult::unavailable(
                TerminalRef {
                    daemon_generation: DaemonGeneration::new(),
                    workspace_id: beta.workspace_id,
                    session_id: Some(session),
                    worktree_id: WorktreeId::new(),
                    terminal_id: TerminalId::new(),
                },
                SearchTerminalKind::Agent,
            )),
            found: OutputMatch {
                row: 0,
                column: 0,
                end_column: 3,
                before: String::new(),
                text: "hit".into(),
                after: String::new(),
            },
            query: "hit".into(),
            label: "beta".into(),
        });
        deck.close_path(&beta.workspace.path);
        assert_eq!(deck.take_garden_visit(&beta.workspace.path), None);
        assert!(deck.pending_output_hit.is_none());
    }

    #[test]
    fn overlay_rendering_preserves_frame_size() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = snapshot_with_session("beta", "/beta", "review");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha.clone(), beta]).unwrap();
        deck.open_switcher();
        let initial = render_overlay(&deck, 20, 80, &vec![String::new(); 20]);
        assert!(initial.iter().any(|line| line.contains("beta / review")));
        assert!(!initial.iter().any(|line| line.contains("safe failure")));
        deck.set_notice("safe failure");
        let frame = render_overlay(&deck, 20, 80, &vec![String::new(); 20]);
        assert_eq!(frame.len(), 20);
        assert!(
            frame
                .iter()
                .any(|line| line.contains("Find project or session"))
        );
        assert!(
            frame
                .iter()
                .any(|line| line.contains("session") && line.contains("beta / review"))
        );
        deck.open_add(std::slice::from_ref(&alpha.workspace));
        let add = render_overlay(&deck, 20, 80, &vec![String::new(); 20]);
        assert!(add.iter().any(|line| line.contains("Ctrl-X close")));
        let _ = deck.handle_overlay_key(&Key::Tab);
        deck.set_notice("directory does not exist");
        let directory = render_overlay(&deck, 20, 80, &vec![String::new(); 20]);
        assert!(directory.iter().any(|line| line.contains("Directory")));
        assert!(
            directory
                .iter()
                .any(|line| line.contains("directory does not exist"))
        );
        deck.close_overlay();
        assert!(!deck.overlay_open());
        assert_eq!(render_overlay(&deck, 20, 80, &frame), frame);
    }

    #[test]
    fn deck_help_context_maps_every_deck_overlay_distinctly() {
        use crate::presentation::views::key_help::Context as HelpContext;

        let alpha = snapshot("alpha", "/alpha");
        let mut deck = WorkspaceDeck::new(&alpha);
        assert_eq!(deck.help_context(), None);

        deck.open_add(std::slice::from_ref(&alpha.workspace));
        assert_eq!(deck.help_context(), Some(HelpContext::AddWorkspace));

        deck.open_switcher();
        assert_eq!(deck.help_context(), Some(HelpContext::WorkspaceFinder));

        deck.open_attention();
        assert_eq!(deck.help_context(), Some(HelpContext::Attention));

        deck.open_command_palette();
        assert_eq!(deck.help_context(), Some(HelpContext::CommandPalette));

        deck.open_knowledge_search();
        assert_eq!(deck.help_context(), Some(HelpContext::KnowledgeSearch));

        deck.open_snippets();
        assert_eq!(deck.help_context(), Some(HelpContext::Snippets));

        deck.open_unified_search(None);
        assert_eq!(deck.help_context(), Some(HelpContext::UnifiedSearch));

        deck.open_output_search();
        assert_eq!(deck.help_context(), Some(HelpContext::OutputSearch));

        deck.close_overlay();
        assert_eq!(deck.help_context(), None);
    }

    #[test]
    fn add_overlay_enter_adds_highlighted_unopened_workspace_without_space() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = Workspace::new("beta", "/beta");
        let mut deck = WorkspaceDeck::new(&alpha);
        deck.open_add(&[alpha.workspace, beta]);

        // Highlighting the already-opened alpha still returns an empty batch.
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Add(Vec::new())
        );

        // Moving to unopened beta and pressing Enter directly adds beta.
        assert_eq!(deck.handle_overlay_key(&Key::Down), OverlayIntent::Stay);
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Add(vec![PathBuf::from("/beta")])
        );
    }

    #[test]
    fn switcher_digits_filter_when_query_is_non_empty_and_jump_when_empty() {
        let first = snapshot("app-v2", "/app-v2");
        let second = snapshot("other", "/other");
        let mut deck = WorkspaceDeck::from_snapshots(&[first, second]).unwrap();
        deck.open_switcher();

        // Empty filter: digit '2' jumps directly to the second project tab.
        assert_eq!(
            deck.handle_overlay_key(&Key::Char('2')),
            OverlayIntent::Activate(PathBuf::from("/other"))
        );

        // Non-empty filter: typing 'v' then '2' filters for "app-v2" instead of jumping.
        deck.open_switcher();
        assert_eq!(
            deck.handle_overlay_key(&Key::Char('v')),
            OverlayIntent::Stay
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Char('2')),
            OverlayIntent::Stay
        );
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Activate(PathBuf::from("/app-v2"))
        );
    }

    #[test]
    fn add_workspace_and_switcher_support_text_input_editing_and_backtab() {
        let alpha = snapshot("alpha", "/alpha");
        let beta = snapshot("beta", "/beta").workspace;
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha]).unwrap();
        deck.open_add(&[beta]);

        // BackTab switches to Directory mode, supports caret/delete editing, and BackTab returns.
        assert_eq!(deck.handle_overlay_key(&Key::BackTab), OverlayIntent::Stay);
        deck.handle_overlay_key(&Key::Paste("/tmp/xfoo".into()));
        deck.handle_overlay_key(&Key::Home);
        deck.handle_overlay_key(&Key::Right);
        deck.handle_overlay_key(&Key::Right);
        deck.handle_overlay_key(&Key::Right);
        deck.handle_overlay_key(&Key::Right);
        deck.handle_overlay_key(&Key::Right);
        deck.handle_overlay_key(&Key::Delete); // deletes 'x' -> "/tmp/foo"
        let _ = render_overlay(&deck, 24, 80, &vec![String::new(); 24]);
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Add(vec![PathBuf::from("/tmp/foo")])
        );

        // Registered mode filter also supports caret editing and BackTab.
        deck.handle_overlay_key(&Key::BackTab);
        deck.handle_overlay_key(&Key::Paste("bxta".into()));
        deck.handle_overlay_key(&Key::Left);
        deck.handle_overlay_key(&Key::Left);
        deck.handle_overlay_key(&Key::Backspace);
        deck.handle_overlay_key(&Key::Char('e'));
        let _ = render_overlay(&deck, 24, 80, &vec![String::new(); 24]);
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::Add(vec![PathBuf::from("/beta")])
        );
    }

    #[test]
    fn project_bar_progressively_compacts_controls_and_preserves_action_badge() {
        use crate::presentation::widgets::strip_ansi;
        use usagi_core::domain::attention::{AttentionItem, AttentionKind, WorkspaceAttention};

        let alpha = snapshot("alpha-very-long-workspace-name", "/alpha");
        let beta = snapshot("beta-another-workspace", "/beta");
        let mut deck = WorkspaceDeck::from_snapshots(&[alpha.clone(), beta.clone()]).unwrap();
        let workspace_id = alpha.workspace_id;
        deck.apply_attention(
            workspace_id,
            Ok(WorkspaceAttention {
                workspace: workspace_id,
                items: vec![AttentionItem {
                    key: "decision-1".into(),
                    session: None,
                    label: "alpha".into(),
                    kind: AttentionKind::Decision,
                    reason: "needs choice".into(),
                    target: None,
                    status_unknown: false,
                }],
            }),
        );
        deck.apply_attention(
            beta.workspace_id,
            Ok(WorkspaceAttention {
                workspace: beta.workspace_id,
                items: Vec::new(),
            }),
        );

        // Wide bar shows full "+ Open" and "! Action needed (1)".
        let wide = project_bar(&deck, 100);
        let wide_plain = strip_ansi(&wide.line);
        assert!(wide_plain.contains("+ Open"), "{wide_plain}");
        assert!(wide_plain.contains("Action needed (1)"), "{wide_plain}");

        // Narrower widths compact controls progressively to "+" and "!1" while keeping hit target.
        for width in [56usize, 40, 24, 16, 10] {
            let layout = project_bar(&deck, width);
            let plain = strip_ansi(&layout.line);
            assert!(
                crate::presentation::widgets::display_width(&plain) <= width,
                "width={width}: {plain}"
            );
            if width >= 16 {
                assert!(
                    plain.contains("!1") || plain.contains("Action needed (1)"),
                    "width={width}: {plain}"
                );
                assert!(
                    layout
                        .hits
                        .iter()
                        .any(|hit| hit.target == ProjectBarTarget::Attention),
                    "attention badge stays clickable at width={width}"
                );
            }
        }

        // Quiet attention on narrow widths drops "No action needed" cleanly.
        deck.apply_attention(
            workspace_id,
            Ok(WorkspaceAttention {
                workspace: workspace_id,
                items: Vec::new(),
            }),
        );
        let quiet_narrow = strip_ansi(&project_bar(&deck, 30).line);
        assert!(!quiet_narrow.contains("No action needed"), "{quiet_narrow}");

        // Empty Directory mode shows "/path/to/directory" placeholder; short height keeps footer visible.
        deck.open_add(std::slice::from_ref(&alpha.workspace));
        let _ = deck.handle_overlay_key(&Key::Tab);
        let dir_frame = render_overlay(&deck, 12, 80, &vec![String::new(); 12]).join("\n");
        assert!(strip_ansi(&dir_frame).contains("/path/to/directory"));
        assert!(strip_ansi(&dir_frame).contains("Esc cancel"));
        let tight_dir_frame =
            strip_ansi(&render_overlay(&deck, 10, 80, &vec![String::new(); 10]).join("\n"));
        assert!(tight_dir_frame.contains("/path/to/directory"));
        assert!(!tight_dir_frame.contains("Enter an existing directory"));
        assert!(tight_dir_frame.contains("Esc cancel"));

        deck.open_switcher();
        let short_switch = render_overlay(&deck, 11, 80, &vec![String::new(); 11]).join("\n");
        assert!(strip_ansi(&short_switch).contains("Enter open"));
    }
}
